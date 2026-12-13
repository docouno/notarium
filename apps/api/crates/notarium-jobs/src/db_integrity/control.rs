//! Control import also checks relationships that have no SQL foreign key.
//! A paired backup has no in-flight Space transitions. An operation may
//! outlive its command, but a retained command still needs its operation.

use super::*;

pub(crate) fn sqlite(db: &Connection) -> Result<(), PortError> {
    let bad: bool = db.query_row(
        "SELECT EXISTS (
            SELECT 1 FROM space_admission a
            WHERE a.state IN ('pending','closing')
               OR (a.state='active'
                   AND NOT EXISTS (SELECT 1 FROM instance_space i WHERE i.space_id=a.space_id)
                   AND NOT EXISTS (SELECT 1 FROM space_members m WHERE m.space_id=a.space_id))
            UNION ALL
            SELECT 1 FROM instance_space i LEFT JOIN space_admission a ON a.space_id=i.space_id
            WHERE a.space_id IS NULL OR a.state<>'active' OR a.revision<>0 OR a.admission_epoch<>0
               OR EXISTS (SELECT 1 FROM space_members m WHERE m.space_id=i.space_id)
               OR EXISTS (SELECT 1 FROM users u WHERE u.personal_space_id=i.space_id)
            UNION ALL
            SELECT 1 FROM control_commands c WHERE c.operation_id IS NOT NULL AND NOT EXISTS (
                SELECT 1 FROM control_operations o WHERE o.operation_id=c.operation_id
                   AND o.kind=CASE c.target WHEN 'change-space-lifecycle' THEN 'lifecycle' ELSE 'create-space' END)
            UNION ALL
            SELECT 1 FROM control_operations o
            WHERE NOT EXISTS (SELECT 1 FROM space_admission a WHERE a.space_id=o.target_space))",
        [],
        |row| row.get(0),
    ).map_err(sql_error)?;
    if bad {
        return Err(invalid(ValidationReason::InvalidArchive));
    }
    Ok(())
}

impl Partition<'_> {
    pub(crate) fn control_links(&mut self, row: &TargetRecord) -> Result<(), PortError> {
        use TargetRecord::*;
        match row {
            SpaceAdmission {
                space_id,
                state,
                revision,
                admission_epoch,
            } => {
                if !matches!(state.as_str(), "active" | "archived") {
                    return Err(invalid(ValidationReason::InvalidArchive));
                }
                self.domain_key("admission", &[space_id], &[], PRESENT);
                if state == "active" {
                    self.domain_key("member_or_instance", &[space_id], &[], REQUIRED);
                    if *revision == 0 && *admission_epoch == 0 {
                        self.domain_key("instance_admission", &[space_id], &[], PRESENT);
                    }
                }
            }
            InstanceSpace { space_id, .. } => {
                self.domain_key("member_or_instance", &[space_id], &[], PRESENT);
                self.domain_key("instance_admission", &[space_id], &[], REQUIRED);
                self.domain_key("non_instance", &[space_id], &[], FORBIDDEN);
            }
            SpaceMembers { space_id, .. } => {
                self.domain_key("member_or_instance", &[space_id], &[], PRESENT);
                self.domain_key("non_instance", &[space_id], &[], PRESENT);
            }
            Users {
                personal_space_id: Some(space_id),
                ..
            } => {
                self.domain_key("non_instance", &[space_id], &[], PRESENT);
            }
            ControlCommands {
                operation_id: Some(id),
                target,
                ..
            } => {
                let kind = if target == "change-space-lifecycle" {
                    "lifecycle"
                } else {
                    "create-space"
                };
                self.domain_key("operation", &[id, kind], &[], REQUIRED);
            }
            ControlOperations {
                operation_id,
                kind,
                target_space,
                ..
            } => {
                self.domain_key("operation", &[operation_id, kind], &[], PRESENT);
                self.domain_key("admission", &[target_space], &[], REQUIRED);
            }
            _ => {}
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retained_commands_require_their_operation_but_may_expire_first() {
        let db = trusted(false).unwrap();
        db.execute_batch(
            "INSERT INTO users (user_id,username,display_name,created_at) VALUES ('owner','owner','owner',0);
             INSERT INTO space_admission VALUES ('s','active',0,0);
             INSERT INTO instance_space VALUES (1,'s');
             INSERT INTO control_operations VALUES
               ('op','op','create-space','s','committed',zeroblob(32),'{}','{}','done',0);
             INSERT INTO control_commands VALUES
               ('owner','owner','k',zeroblob(32),'create-space',0,1,'committed','{}','op',1);"
        ).unwrap();
        let check = |valid| {
            assert_eq!(sqlite(&db).is_ok(), valid);
            let result = Relations::default().verify(&Cancellation::default(), |keys| {
                keys.control_links(&TargetRecord::SpaceAdmission {
                    space_id: "s".into(),
                    state: "active".into(),
                    admission_epoch: 0,
                    revision: 0,
                })?;
                keys.control_links(&TargetRecord::InstanceSpace {
                    singleton: 1,
                    space_id: "s".into(),
                })?;
                for id in db
                    .prepare("SELECT operation_id FROM control_commands")
                    .unwrap()
                    .query_map([], |r| r.get(0))
                    .unwrap()
                {
                    keys.control_links(&TargetRecord::ControlCommands {
                        owner: "owner".into(),
                        actor: "owner".into(),
                        command_key: "k".into(),
                        request_hash: vec![0; 32],
                        target: "create-space".into(),
                        expected: 0,
                        result_revision: Some(1),
                        state: "committed".into(),
                        safe_result: Some("{}".into()),
                        operation_id: id.unwrap(),
                        expires_at: 1,
                    })?;
                }
                for kind in db
                    .prepare("SELECT kind FROM control_operations")
                    .unwrap()
                    .query_map([], |r| r.get(0))
                    .unwrap()
                {
                    keys.control_links(&TargetRecord::ControlOperations {
                        operation_id: "op".into(),
                        command_key: "op".into(),
                        kind: kind.unwrap(),
                        target_space: "s".into(),
                        state: "committed".into(),
                        payload_hash: vec![0; 32],
                        payload: "{}".into(),
                        canonical_receipt: Some("{}".into()),
                        next_action: "done".into(),
                        updated_at: 0,
                    })?;
                }
                Ok(())
            });
            assert_eq!(result.is_ok(), valid);
        };
        check(true);
        db.execute_batch("SAVEPOINT missing; DELETE FROM control_operations")
            .unwrap();
        check(false);
        db.execute_batch("ROLLBACK TO missing; UPDATE control_operations SET kind='lifecycle'")
            .unwrap();
        check(false);
        db.execute_batch("ROLLBACK TO missing; DELETE FROM control_commands")
            .unwrap();
        check(true);
    }
}
