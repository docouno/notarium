use super::{
    ControlStore, EXPORT_PAGE_BYTES, Transaction, encoded_size,
    lease::{LeasedTransaction, OperationBudget, TransactionLease},
    statements::rows,
    target::{ControlCommandsRow, ControlOperationsRow, SpaceAdmissionRow, TargetRecord},
};
use crate::error::{database, invalid};
use futures_util::TryStreamExt;
use notarium_core::{
    error::{CommitEffect, PortError, ValidationReason},
    ids::InstallationId,
    ports::{MaintenanceContext, ServicePurpose},
};
use std::sync::Arc;

// A command and its operation may arrive on different pages in either order.
// Read their payloads together only after the last page, one link at a time.
async fn check_operation_links(
    tx: &mut Transaction,
    budget: &OperationBudget,
) -> Result<(), PortError> {
    #[derive(sqlx::FromRow)]
    struct Link {
        #[sqlx(flatten)]
        command: ControlCommandsRow,
        payload: Option<String>,
    }
    let mut links = match tx {
        Transaction::Sqlite(conn) => sqlx::query_as::<_, Link>(
            "SELECT c.*,o.payload FROM control_commands c
             LEFT JOIN control_operations o ON o.operation_id=c.operation_id
                AND o.kind=CASE c.target WHEN 'change-space-lifecycle' THEN 'lifecycle' ELSE 'create-space' END
             WHERE c.operation_id IS NOT NULL",
        )
        .fetch(&mut **conn),
        Transaction::Postgres(conn) => sqlx::query_as::<_, Link>(
            "SELECT c.*,o.payload FROM v1_control.control_commands c
             LEFT JOIN v1_control.control_operations o ON o.operation_id=c.operation_id
                AND o.kind=CASE c.target WHEN 'change-space-lifecycle' THEN 'lifecycle' ELSE 'create-space' END
             WHERE c.operation_id IS NOT NULL",
        )
        .fetch(&mut **conn),
    };
    while let Some(link) = links.try_next().await.map_err(database)? {
        budget.check(CommitEffect::NotCommitted)?;
        let payload = link
            .payload
            .ok_or_else(|| invalid(ValidationReason::InvalidState))?;
        crate::service::validate_command_operation_ref(&link.command, Some(&payload))?;
    }
    Ok(())
}

// Startup resumes every unfinished operation, including bootstrap operations
// without commands. Only one operation can own a Space's current transition.
async fn check_space_admissions(
    tx: &mut Transaction,
    budget: &OperationBudget,
) -> Result<(), PortError> {
    #[derive(sqlx::FromRow)]
    struct Operation {
        #[sqlx(flatten)]
        operation: ControlOperationsRow,
        admission_state: Option<String>,
        revision: Option<i64>,
        admission_epoch: Option<i64>,
        instance: bool,
        personal_owner: Option<String>,
        member: Option<String>,
        initial_owner: bool,
    }
    // Include retained operations against the singleton and creations without
    // a command (bootstrap). check_operation_links already ruled out Instance
    // for every linked command. Only pending creations need a membership join.
    let mut operations = match tx {
        Transaction::Sqlite(conn) => sqlx::query_as::<_, Operation>(
            "SELECT o.*,a.state AS admission_state,a.revision,a.admission_epoch,
                    i.space_id IS NOT NULL AS instance,p.user_id AS personal_owner,m.user_id AS member,
                    coalesce(m.role='owner' AND m.admission='pending' AND m.revision=0,false) AS initial_owner
             FROM control_operations o
             LEFT JOIN space_admission a ON a.space_id=o.target_space
             LEFT JOIN instance_space i ON i.space_id=o.target_space
             LEFT JOIN users p ON p.personal_space_id=o.target_space
             LEFT JOIN space_members m ON m.space_id=o.target_space AND o.kind='create-space' AND o.state<>'committed'
             WHERE o.state IN ('pending','canonical') OR i.space_id IS NOT NULL
                OR (o.kind='create-space' AND NOT EXISTS (
                    SELECT 1 FROM control_commands c WHERE c.operation_id=o.operation_id))
             ORDER BY o.target_space",
        )
        .fetch(&mut **conn),
        Transaction::Postgres(conn) => sqlx::query_as::<_, Operation>(
            "SELECT o.*,a.state AS admission_state,a.revision,a.admission_epoch,
                    i.space_id IS NOT NULL AS instance,p.user_id AS personal_owner,m.user_id AS member,
                    coalesce(m.role='owner' AND m.admission='pending' AND m.revision=0,false) AS initial_owner
             FROM v1_control.control_operations o
             LEFT JOIN v1_control.space_admission a ON a.space_id=o.target_space
             LEFT JOIN v1_control.instance_space i ON i.space_id=o.target_space
             LEFT JOIN v1_control.users p ON p.personal_space_id=o.target_space
             LEFT JOIN v1_control.space_members m ON m.space_id=o.target_space AND o.kind='create-space' AND o.state<>'committed'
             WHERE o.state IN ('pending','canonical') OR i.space_id IS NOT NULL
                OR (o.kind='create-space' AND NOT EXISTS (
                    SELECT 1 FROM v1_control.control_commands c WHERE c.operation_id=o.operation_id))
             ORDER BY o.target_space",
        )
        .fetch(&mut **conn),
    };
    let invalid_state = || invalid(ValidationReason::InvalidState);
    let mut previous = None;
    let mut transitions = 0_i64;
    let mut committed_instance = false;
    while let Some(row) = operations.try_next().await.map_err(database)? {
        budget.check(CommitEffect::NotCommitted)?;
        if row.operation.state == "committed" {
            if row.operation.creates_instance()? != row.instance
                || (row.instance
                    && (committed_instance || row.admission_state.as_deref() != Some("active")))
            {
                return Err(invalid_state());
            }
            committed_instance |= row.instance;
            continue;
        }
        if previous.as_ref() == Some(&row.operation.target_space)
            || (row.member.is_some() && !row.initial_owner)
        {
            return Err(invalid_state());
        }
        let admission = SpaceAdmissionRow {
            space_id: row.operation.target_space.clone(),
            state: row.admission_state.ok_or_else(invalid_state)?,
            revision: row.revision.ok_or_else(invalid_state)?,
            admission_epoch: row.admission_epoch.ok_or_else(invalid_state)?,
        };
        row.operation.check_pending_transition(
            &admission,
            row.instance,
            row.personal_owner.as_deref(),
            row.member.as_deref(),
        )?;
        previous = Some(admission.space_id);
        transitions += 1;
    }
    drop(operations);
    // Each operation matched a distinct transition. Equal cardinality rules
    // out the reverse orphan without a per-Space probe of control_operations.
    // The creation receipt can expire. The singleton must remain independent
    // of personal Spaces and memberships even after retention removes it.
    let (admissions, invalid_instance) = rows!(
        tx, (i64, bool), fetch_one,
        "SELECT count(*), EXISTS (
             SELECT 1 FROM instance_space i
             LEFT JOIN space_admission a ON a.space_id=i.space_id
             WHERE a.space_id IS NULL OR a.state NOT IN ('active','pending')
                OR a.revision<>0 OR a.admission_epoch<>0
                OR EXISTS (SELECT 1 FROM users p WHERE p.personal_space_id=i.space_id)
                OR EXISTS (SELECT 1 FROM space_members m WHERE m.space_id=i.space_id))
             OR EXISTS (SELECT 1 FROM space_admission a
                WHERE a.state='active'
                  AND NOT EXISTS (SELECT 1 FROM instance_space i WHERE i.space_id=a.space_id)
                  AND NOT EXISTS (SELECT 1 FROM space_members m WHERE m.space_id=a.space_id))
         FROM space_admission WHERE state IN ('pending','closing')",
        "SELECT count(*), EXISTS (
             SELECT 1 FROM v1_control.instance_space i
             LEFT JOIN v1_control.space_admission a ON a.space_id=i.space_id
             WHERE a.space_id IS NULL OR a.state NOT IN ('active','pending')
                OR a.revision<>0 OR a.admission_epoch<>0
                OR EXISTS (SELECT 1 FROM v1_control.users p WHERE p.personal_space_id=i.space_id)
                OR EXISTS (SELECT 1 FROM v1_control.space_members m WHERE m.space_id=i.space_id))
             OR EXISTS (SELECT 1 FROM v1_control.space_admission a
                WHERE a.state='active'
                  AND NOT EXISTS (SELECT 1 FROM v1_control.instance_space i WHERE i.space_id=a.space_id)
                  AND NOT EXISTS (SELECT 1 FROM v1_control.space_members m WHERE m.space_id=a.space_id))
         FROM v1_control.space_admission WHERE state IN ('pending','closing')";
    )?;
    if transitions != admissions || invalid_instance {
        return Err(invalid_state());
    }
    Ok(())
}

/// An offline import transaction. Append bounded pages, then finish once all
/// referenced rows are present. Dropping or abandoning it aborts the whole cut.
pub struct TargetImport {
    lease: TransactionLease,
    has_epoch: bool,
}
impl ControlStore {
    pub async fn begin_target_import(
        &self,
        ctx: MaintenanceContext,
    ) -> Result<TargetImport, PortError> {
        ctx.authority.require(ServicePurpose::Restore)?;
        let budget = OperationBudget::new(ctx.budget);
        let mut tx = self.write(budget.clone()).await?;
        let epoch = budget
            .run(
                async {
                    match tx.inner_mut() {
                        Transaction::Sqlite(tx) => sqlx::query_as::<_, (i64, String)>(
                            "SELECT epoch_version,state FROM v1_storage_epoch WHERE singleton=1",
                        )
                        .fetch_optional(&mut **tx)
                        .await
                        .map_err(database),
                        Transaction::Postgres(tx) => sqlx::query_as::<_, (i64, String)>(
                            "SELECT epoch_version,state FROM v1_control.v1_storage_epoch WHERE singleton=1 FOR UPDATE",
                        )
                        .fetch_optional(&mut **tx)
                        .await
                        .map_err(database),
                    }
                },
                CommitEffect::NotCommitted,
            )
            .await?;
        if epoch
            .as_ref()
            .is_some_and(|(version, state)| *version != 1 || state != "migrating")
        {
            return Err(invalid(ValidationReason::InvalidState));
        }
        budget.check(CommitEffect::NotCommitted)?;
        Ok(TargetImport {
            has_epoch: epoch.is_some(),
            lease: TransactionLease::new(
                LeasedTransaction::Write(tx),
                budget,
                Arc::new(|| Ok(())),
                None,
            ),
        })
    }
    /// Convenience for a complete cut fitting in one page. Cross-page foreign
    /// keys require begin_target_import/append/finish around all pages.
    pub async fn import_target_batch(
        &self,
        ctx: MaintenanceContext,
        records: &[TargetRecord],
    ) -> Result<(), PortError> {
        let mut import = self.begin_target_import(ctx).await?;
        import.append(records).await?;
        import.finish().await
    }
}
impl TargetImport {
    pub async fn append(&mut self, records: &[TargetRecord]) -> Result<(), PortError> {
        let mut active = self.lease.take_for_operation().await?;
        let budget = self.lease.budget.clone();
        let checker = self.lease.checker();
        let has_epoch = self.has_epoch;
        let result = budget
            .run(
                async {
                    if records.is_empty() || records.len() > 200 {
                        return Err(invalid(ValidationReason::InvalidLimit));
                    }
                    let mut bytes = 0usize;
                    for record in records {
                        record.validate()?;
                        bytes = bytes.saturating_add(encoded_size(record)?);
                        if bytes > EXPORT_PAGE_BYTES {
                            return Err(invalid(ValidationReason::InvalidLimit));
                        }
                        if let TargetRecord::V1StorageEpoch {
                            epoch_version,
                            state,
                            installation_id,
                            ..
                        } = record
                        {
                            if *epoch_version != 1 || state != "migrating" {
                                return Err(invalid(ValidationReason::InvalidState));
                            }
                            InstallationId::parse(installation_id)?;
                        }
                    }
                    if !has_epoch
                        && !matches!(records.first(), Some(TargetRecord::V1StorageEpoch { .. }))
                    {
                        return Err(invalid(ValidationReason::InvalidState));
                    }
                    for record in records {
                        checker.check()?;
                        record.insert(active.tx.inner()).await?;
                    }
                    checker.check()
                },
                CommitEffect::NotCommitted,
            )
            .await;
        match result {
            Ok(()) => {
                self.lease.restore(active).await?;
                self.has_epoch = true;
                Ok(())
            }
            Err(err) => {
                self.lease.mark_closed();
                let _ = active.rollback_bounded().await;
                Err(err)
            }
        }
    }
    pub async fn finish(mut self) -> Result<(), PortError> {
        let mut active = self.lease.take_for_operation().await?;
        self.lease.mark_closed();
        if !self.has_epoch {
            let _ = active.rollback_bounded().await;
            return Err(invalid(ValidationReason::InvalidState));
        }
        let conflict = self
            .lease
            .budget
            .run(
                async {
                    check_operation_links(active.tx.inner(), &self.lease.budget).await?;
                    check_space_admissions(active.tx.inner(), &self.lease.budget).await?;
                    super::state_validation::validate_schedule_slots(active.tx.inner()).await?;
                    // Foreign keys establish existence. Check the owning scope
                    // on both telemetry links, including across page boundaries.
                    match active.tx.inner() {
                        Transaction::Sqlite(conn) => sqlx::query_scalar::<_, i64>(
                            "SELECT EXISTS(\
                                SELECT 1 FROM provider_attachments a \
                                JOIN provider_attachments b \
                                  ON a.resource_id=b.resource_id AND a.target_space=b.target_space \
                                WHERE a.target_kind='space' AND a.state<>'revoked' \
                                  AND b.target_kind='project' AND b.state<>'revoked' \
                                UNION ALL SELECT 1 FROM agent_calls c \
                                JOIN agent_sessions s ON s.session_id=c.episode_id \
                                WHERE c.owner_id<>s.owner_id \
                                UNION ALL SELECT 1 FROM agent_retrievals r \
                                JOIN agent_calls c ON c.call_id=r.call_id \
                                WHERE r.owner_id<>c.owner_id\
                            )",
                        )
                        .fetch_one(&mut **conn)
                        .await
                        .map_err(database),
                        Transaction::Postgres(conn) => sqlx::query_scalar::<_, bool>(
                            "SELECT EXISTS(\
                                SELECT 1 FROM v1_control.provider_attachments a \
                                JOIN v1_control.provider_attachments b \
                                  ON a.resource_id=b.resource_id AND a.target_space=b.target_space \
                                WHERE a.target_kind='space' AND a.state<>'revoked' \
                                  AND b.target_kind='project' AND b.state<>'revoked' \
                                UNION ALL SELECT 1 FROM v1_control.agent_calls c \
                                JOIN v1_control.agent_sessions s ON s.session_id=c.episode_id \
                                WHERE c.owner_id<>s.owner_id \
                                UNION ALL SELECT 1 FROM v1_control.agent_retrievals r \
                                JOIN v1_control.agent_calls c ON c.call_id=r.call_id \
                                WHERE r.owner_id<>c.owner_id\
                            )",
                        )
                        .fetch_one(&mut **conn)
                        .await
                        .map(i64::from)
                        .map_err(database),
                    }
                },
                CommitEffect::NotCommitted,
            )
            .await;
        match conflict {
            Ok(0) => {}
            Ok(_) => {
                let _ = active.rollback_bounded().await;
                return Err(invalid(ValidationReason::ScopeMismatch));
            }
            Err(error) => {
                let _ = active.rollback_bounded().await;
                return Err(error);
            }
        }
        let LeasedTransaction::Write(tx) = active.into_tx() else {
            return Err(invalid(ValidationReason::InvalidState));
        };
        self.lease.budget.commit_tx(tx).await
    }
}
