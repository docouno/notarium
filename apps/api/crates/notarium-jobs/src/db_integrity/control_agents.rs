//! Control import checks scopes in addition to the ordinary foreign keys.

use super::*;
use notarium_control::store::ScheduleRunGuard;

#[derive(Default)]
pub(super) struct AgentLinks {
    schedules: BTreeMap<[u8; 32], ScheduleRunGuard>,
}

impl AgentLinks {
    pub(super) fn len(&self) -> usize {
        self.schedules.len()
    }
}

impl Partition<'_> {
    pub(super) fn control_agents(&mut self, row: &TargetRecord) -> Result<(), PortError> {
        use TargetRecord::*;
        match row {
            ProviderAttachments {
                resource_id,
                target_kind,
                target_space,
                state,
                ..
            } if state != "revoked" => {
                // Multiple projects may coexist until a Space-wide attachment exists.
                let flag = match target_kind.as_str() {
                    "space" => PRESENT,
                    "project" => FORBIDDEN,
                    _ => return Ok(()),
                };
                self.domain_key("space_attachment", &[resource_id, target_space], &[], flag);
            }
            AgentSessions {
                session_id,
                owner_id,
                ..
            } => self.domain_key("session_owner", &[session_id, owner_id], &[], PRESENT),
            AgentCalls {
                call_id,
                owner_id,
                episode_id,
                ..
            } => {
                if let Some(episode) = episode_id {
                    self.domain_key("session_owner", &[episode, owner_id], &[], REQUIRED);
                }
                self.domain_key("call_owner", &[call_id, owner_id], &[], PRESENT);
            }
            AgentRetrievals {
                call_id: Some(call_id),
                owner_id,
                ..
            } => self.domain_key("call_owner", &[call_id, owner_id], &[], REQUIRED),
            // TargetTable::ALL visits schedules before their runs on both backends.
            AgentSchedules { schedule_id, .. } => {
                let key = blake3::hash(schedule_id.as_bytes());
                if self.includes(key.as_bytes()) {
                    self.agents
                        .schedules
                        .insert(*key.as_bytes(), ScheduleRunGuard::from_schedule(row)?);
                }
            }
            AgentScheduleRuns {
                schedule_id,
                slot_utc_ms,
                history_scope,
                keeper_log_id,
                keeper_project_folder_id,
                ..
            } => {
                let key = blake3::hash(schedule_id.as_bytes());
                if self.includes(key.as_bytes()) {
                    self.agents
                        .schedules
                        .get(key.as_bytes())
                        .ok_or_else(|| invalid(ValidationReason::InvalidArchive))?
                        .check_run(
                            schedule_id,
                            *slot_utc_ms,
                            history_scope,
                            keeper_log_id,
                            keeper_project_folder_id.as_deref(),
                        )
                        .map_err(|_| invalid(ValidationReason::InvalidArchive))?;
                }
            }
            _ => {}
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use notarium_control::store::TargetTable;
    use notarium_core::ids::{ChatThreadId, ContentDigest, ProviderResourceId, RequestId};

    fn fixture() -> Connection {
        let db = trusted(false).unwrap();
        db.execute_batch(
            "PRAGMA foreign_keys=ON;
             INSERT INTO users (user_id,username,display_name,created_at) VALUES
               ('principal_00000000000000000000000000000001','one','one',0),('principal_00000000000000000000000000000002','two','two',0);",
        )
        .unwrap();
        db
    }

    fn check_changes(db: &Connection, changes: &[(&str, bool)]) {
        let cancellation = Cancellation::default();
        let relations = Relations::new(false).unwrap();
        let mut checks = PgRowChecks::new(false).unwrap();
        for &(change, valid) in changes {
            db.execute_batch("SAVEPOINT change").unwrap();
            db.execute_batch(change).unwrap();
            let local = crate::fsck::verify_sqlite_operations(
                db,
                &[],
                &mut SpaceIdentities::default(),
                &cancellation,
            );
            assert_eq!(local.is_ok(), valid, "SQLite {change}: {local:?}");

            // Replay logical records through both single-row and PostgreSQL
            // relational checks with a forced partition split.
            let mut rows = Vec::new();
            let row_check = TargetTable::ALL.iter().try_for_each(|&table| {
                table.visit_sqlite_snapshot(db, |record| {
                    checks.check_control(&record, None)?;
                    rows.push(serde_json::to_vec(&record).unwrap());
                    Ok(())
                })
            });
            let cloud = row_check.and_then(|()| {
                relations.verify(&cancellation, |keys| {
                    if keys.bits == 0 {
                        keys.full = true;
                        return Ok(());
                    }
                    for bytes in &rows {
                        let row = serde_json::from_slice(bytes).unwrap();
                        checks.check_control(&row, Some(keys))?;
                        keys.control(&row)?;
                        keys.control_links(row, &[], &mut SpaceIdentities::default())?;
                    }
                    Ok(())
                })
            });
            assert_eq!(cloud.is_ok(), valid, "PostgreSQL {change}");
            db.execute_batch("ROLLBACK TO change; RELEASE change")
                .unwrap();
        }
    }

    #[test]
    fn telemetry_links_are_optional_but_must_preserve_the_owner() {
        let db = fixture();
        let call_id = RequestId::from_bytes([1; 16]);
        let req_id = RequestId::from_bytes([2; 16]);
        let retr_id = RequestId::from_bytes([3; 16]);
        db.execute(
            "INSERT INTO agent_sessions VALUES ('ses_00000000000000000000000000000001','principal_00000000000000000000000000000001',NULL,NULL,NULL,0)",
            [],
        )
        .unwrap();
        db.execute(
            "INSERT INTO agent_calls VALUES
               (?1,'principal_00000000000000000000000000000001','principal_00000000000000000000000000000001',NULL,'internal',?2,
                'ses_00000000000000000000000000000001','search','read','control',0,NULL,NULL,NULL,NULL,0,NULL,'null',
                zeroblob(32),1,1,0,0)",
            [call_id.as_str(), req_id.as_str()],
        )
        .unwrap();
        db.execute(
            "INSERT INTO agent_retrievals VALUES
               (?1,'principal_00000000000000000000000000000001','principal_00000000000000000000000000000001',NULL,?2,'search',
                '\"exact\"',?3,'[]',0,NULL,1)",
            [
                retr_id.as_str(),
                call_id.as_str(),
                &serde_json::to_string(&ContentDigest::from_bytes([0; 32])).unwrap(),
            ],
        )
        .unwrap();
        check_changes(
            &db,
            &[
                ("", true),
                (
                    "UPDATE agent_sessions SET owner_id='principal_00000000000000000000000000000002'",
                    false,
                ),
                (
                    "UPDATE agent_retrievals SET owner_id='principal_00000000000000000000000000000002',principal='principal_00000000000000000000000000000002'",
                    false,
                ),
                (
                    "UPDATE agent_calls SET episode_id=NULL; UPDATE agent_retrievals SET call_id=NULL",
                    true,
                ),
            ],
        );
    }

    #[test]
    fn non_revoked_space_and_project_attachments_cannot_overlap() {
        let db = fixture();
        let res_id = ProviderResourceId::from_bytes([1; 16]);
        let att_space = RequestId::from_bytes([1; 16]);
        let att_project = RequestId::from_bytes([2; 16]);
        db.execute(
            r#"INSERT INTO provider_resources VALUES
                 (?1,'principal_00000000000000000000000000000001','provider','openai-compatible','https://provider.example/v1',
                  '{}',NULL,1,1,NULL,'{"version":1,"total_ms":30000}',NULL,NULL,NULL,1)"#,
            [res_id.as_str()],
        )
        .unwrap();
        db.execute(
            r#"INSERT INTO provider_attachments VALUES
                 (?1,?2,'space',NULL,'sp_00000000000000000000000000000001',NULL,
                  1,NULL,'revoked','{"classes":["user-doc"]}',NULL,1)"#,
            [att_space.as_str(), res_id.as_str()],
        )
        .unwrap();
        db.execute(
            r#"INSERT INTO provider_attachments VALUES
                 (?1,?2,'project',NULL,'sp_00000000000000000000000000000001','fld_00000000000000000000000000000011',
                  1,NULL,'approved','{"classes":["user-doc"]}',NULL,1)"#,
            [att_project.as_str(), res_id.as_str()],
        )
        .unwrap();
        check_changes(
            &db,
            &[
                ("", true),
                (
                    "UPDATE provider_attachments SET state='pending' WHERE target_kind='space'",
                    false,
                ),
                (
                    "UPDATE provider_attachments SET state='approved',target_space='sp_00000000000000000000000000000002' WHERE target_kind='space'",
                    true,
                ),
                (
                    "UPDATE provider_attachments SET state=CASE target_kind WHEN 'project' THEN 'revoked' ELSE 'approved' END",
                    true,
                ),
            ],
        );
    }

    #[test]
    fn schedule_slots_and_historical_keeper_projects_survive_partitioning() {
        let db = fixture();
        // The schedule moved to a different project after issuing this run.
        let digest = blake3::derive_key(
            "notarium-v1-keeper-log-scope",
            b"sch_00000000000000000000000000000001\0principal_00000000000000000000000000000001\0sp_00000000000000000000000000000001\x01fld_00000000000000000000000000000011",
        );
        let log = ChatThreadId::from_bytes(digest[..16].try_into().unwrap());
        db.execute_batch(
            r#"INSERT INTO agent_schedules VALUES
                ('sch_00000000000000000000000000000001','principal_00000000000000000000000000000001','sp_00000000000000000000000000000001','fld_00000000000000000000000000000012','title','prompt','0 * * * * *','UTC',
                 '{"identity":{"kind":"system","name":"audit"},"scope":"System","revision":"rev_00000000000000000000000000000001"}',
                 '[]','manual',1,'{"max_steps":25,"max_tokens":100000,"timeout_ms":300000}',
                 'coalesce_latest',1767225660000,NULL,0,1,0,1767225600000);"#,
        ).unwrap();
        db.execute(
            r#"INSERT INTO agent_schedule_runs VALUES
                ('run_00000000000000000000000000000001','sch_00000000000000000000000000000001',1767225600000,1,zeroblob(32),0,NULL,'[]',?1,'fld_00000000000000000000000000000011',
                 'claimed',0,NULL,NULL,0,0,0,'{"space_id":"sp_00000000000000000000000000000001","incarnation":[0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0]}',300000)"#,
            [log.as_str()],
        ).unwrap();
        check_changes(
            &db,
            &[
                ("", true),
                ("UPDATE agent_schedules SET revision=config_revision", false),
                ("UPDATE agent_schedules SET updated_at=updated_at-1", false),
                (
                    "UPDATE agent_schedules SET next_slot_utc_ms=updated_at",
                    false,
                ),
                ("UPDATE agent_schedules SET next_slot_utc_ms=NULL", true),
                (
                    "UPDATE agent_schedule_runs SET keeper_log_id='thr_00000000000000000000000000000002'",
                    false,
                ),
                (
                    r#"UPDATE agent_schedule_runs SET history_scope='{"space_id":"sp_00000000000000000000000000000002","incarnation":[0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0]}'"#,
                    false,
                ),
                (
                    "UPDATE agent_schedules SET title='',init_prompt='',deleted_at=updated_at,revision=config_revision",
                    true,
                ),
                (
                    "UPDATE agent_schedules SET title='',init_prompt='',deleted_at=updated_at;
              UPDATE agent_schedule_runs SET keeper_project_folder_id='fld_00000000000000000000000000000012'",
                    false,
                ),
            ],
        );
    }

    #[test]
    fn schedule_run_guard_rejects_mismatched_space_log_and_project() {
        let schedule = TargetRecord::AgentSchedules {
            schedule_id: "sch_00000000000000000000000000000001".into(),
            owner_id: "principal_00000000000000000000000000000001".into(),
            space_id: "sp_00000000000000000000000000000001".into(),
            project_folder_id: Some("fld_00000000000000000000000000000012".into()),
            title: "title".into(),
            init_prompt: "prompt".into(),
            cron_expr: "0 * * * * *".into(),
            timezone: "UTC".into(),
            approved_role: r#"{"identity":{"kind":"system","name":"audit"},"scope":"System","revision":"rev_00000000000000000000000000000001"}"#.into(),
            approved_skills: "[]".into(),
            paused_reason: Some("manual".into()),
            write_class_mask: 1,
            budgets: r#"{"max_steps":25,"max_tokens":100000,"timeout_ms":300000}"#.into(),
            misfire_policy: "coalesce_latest".into(),
            next_slot_utc_ms: Some(1_767_225_660_000),
            deleted_at: None,
            config_revision: 0,
            revision: 1,
            created_at: 0,
            updated_at: 1_767_225_600_000,
        };
        let guard = ScheduleRunGuard::from_schedule(&schedule).unwrap();
        let digest = blake3::derive_key(
            "notarium-v1-keeper-log-scope",
            b"sch_00000000000000000000000000000001\0principal_00000000000000000000000000000001\0sp_00000000000000000000000000000001\x01fld_00000000000000000000000000000011",
        );
        let valid_log = ChatThreadId::from_bytes(digest[..16].try_into().unwrap());
        let valid_history = r#"{"space_id":"sp_00000000000000000000000000000001","incarnation":[0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0]}"#;
        let wrong_space_history = r#"{"space_id":"sp_00000000000000000000000000000002","incarnation":[0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0]}"#;

        guard
            .check_run(
                "sch_00000000000000000000000000000001",
                1_767_225_600_000,
                valid_history,
                valid_log.as_str(),
                Some("fld_00000000000000000000000000000011"),
            )
            .expect("matching schedule, history space, project and log must pass");
        assert!(
            guard
                .check_run(
                    "sch_00000000000000000000000000000001",
                    1_767_225_600_000,
                    wrong_space_history,
                    valid_log.as_str(),
                    Some("fld_00000000000000000000000000000011"),
                )
                .is_err(),
            "run history_scope from another Space must be rejected"
        );
        assert!(
            guard
                .check_run(
                    "sch_00000000000000000000000000000001",
                    1_767_225_600_000,
                    valid_history,
                    "thr_00000000000000000000000000000002",
                    Some("fld_00000000000000000000000000000011"),
                )
                .is_err(),
            "mismatched keeper_log_id must be rejected"
        );
        assert!(
            guard
                .check_run(
                    "sch_00000000000000000000000000000001",
                    1_767_225_600_000,
                    valid_history,
                    valid_log.as_str(),
                    Some("fld_00000000000000000000000000000012"),
                )
                .is_err(),
            "mismatched keeper_project_folder_id must be rejected"
        );
        assert!(
            guard
                .check_run(
                    "sch_00000000000000000000000000000001",
                    1_767_225_600_000,
                    valid_history,
                    valid_log.as_str(),
                    None,
                )
                .is_err(),
            "dropping keeper_project_folder_id with project-derived log must be rejected"
        );
    }
}
