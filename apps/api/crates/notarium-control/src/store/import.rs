use super::{
    ControlStore, EXPORT_PAGE_BYTES, Transaction, encoded_size,
    lease::{LeasedTransaction, OperationBudget, TransactionLease},
    target::TargetRecord,
};
use crate::error::{database, invalid};
use notarium_core::{
    error::{CommitEffect, PortError, ValidationReason},
    ids::InstallationId,
    ports::{MaintenanceContext, ServicePurpose},
};
use std::sync::Arc;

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
        if result.is_err() {
            let _ = active.rollback().await;
        } else {
            self.has_epoch = true;
            self.lease.restore(active);
        }
        result
    }
    pub async fn finish(mut self) -> Result<(), PortError> {
        let active = self.lease.take_for_operation().await?;
        if !self.has_epoch {
            let _ = active.rollback().await;
            return Err(invalid(ValidationReason::InvalidState));
        }
        let LeasedTransaction::Write(tx) = active.into_tx() else {
            return Err(invalid(ValidationReason::InvalidState));
        };
        self.lease.budget.commit_tx(tx).await
    }
}
