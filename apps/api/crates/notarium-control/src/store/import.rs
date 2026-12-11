use super::{
    ControlStore, EXPORT_PAGE_BYTES, Transaction, encoded_size,
    lease::{LeasedTransaction, OperationBudget, TransactionLease},
    target::{ControlCommandsRow, TargetRecord},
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
                    super::state_validation::validate_schedule_slots(active.tx.inner()).await?;
                    match active.tx.inner() {
                        Transaction::Sqlite(conn) => sqlx::query_scalar::<_, i64>(
                            "SELECT EXISTS(\
                                SELECT 1 FROM provider_attachments a \
                                JOIN provider_attachments b \
                                  ON a.resource_id=b.resource_id AND a.target_space=b.target_space \
                                WHERE a.target_kind='space' AND a.state<>'revoked' \
                                  AND b.target_kind='project' AND b.state<>'revoked'\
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
                                  AND b.target_kind='project' AND b.state<>'revoked'\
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
