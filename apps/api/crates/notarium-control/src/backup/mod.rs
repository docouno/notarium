//! Control snapshots and bounded stable spools.
mod artifacts;
mod postgres;
mod protocol;
mod session;
mod spool;
mod sqlite;
mod worker;
pub use spool::SpoolReader;

use crate::{
    error::{invalid, unavailable},
    keyring::Keyring,
    store::{
        Backend, ControlStore, Transaction,
        lease::OperationBudget,
        statements::{execute, page_rows},
        target::{ControlOperationsRow, TARGET_SCHEMA_VERSION, TargetTable},
    },
};
use notarium_core::{
    DomainError,
    epoch::DataRoot,
    error::{
        BudgetKind, CommitEffect, OperationalFailure, PortError, RetryAdvice, ValidationReason,
    },
    ids::*,
    ports::*,
    receipt::ChangeCursor,
};
use std::{
    collections::BTreeMap,
    fs::File,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::sync::Semaphore;
fn failure() -> PortError {
    unavailable("control backup operation", CommitEffect::NotCommitted)
}

// A paired restore rotates Space histories. An unfinished operation may still
// need a catalog receipt bound to the old history to finish in Control.
fn pending_space_operation() -> PortError {
    let label = b"control backup pending space operation";
    let digest = ContentDigest::from_bytes(*blake3::hash(label).as_bytes());
    PortError::Unavailable(
        OperationalFailure::new(
            digest,
            CommitEffect::NotCommitted,
            RetryAdvice::After(Duration::from_millis(100)),
            true,
        )
        .expect("a failed pin publishes no snapshot"),
    )
}

/// Operator ceilings. Each coordinator request may lower these limits.
#[derive(Clone, Copy, Debug)]
pub struct BackupConfig {
    pub deadline: Duration,
    pub max_spool_bytes: u64,
    pub max_pinned_wal_bytes: u64,
    pub max_snapshot_age: Duration,
}
impl Default for BackupConfig {
    fn default() -> Self {
        Self {
            deadline: Duration::from_secs(300),
            max_spool_bytes: 10 * 1024 * 1024 * 1024,
            max_pinned_wal_bytes: 256 * 1024 * 1024,
            max_snapshot_age: Duration::from_secs(300),
        }
    }
}
#[derive(Clone, Debug)]
pub struct BackupMetrics {
    pub backup: BackupId,
    pub prepare: Duration,
    /// Conservative admission-to-drain interval, including existing writers.
    pub drain: Duration,
    /// Admission request through the actual writer-resume acknowledgement.
    pub pause: Duration,
    pub spool: Duration,
    pub bytes: u64,
}
#[derive(Clone)]
pub struct ControlBackup {
    store: ControlStore,
    keyring: Keyring,
    data: DataRoot,
    config: BackupConfig,
    metrics: Arc<Mutex<Option<BackupMetrics>>>,
    pub(crate) admission: Arc<Semaphore>,
    artifact_io: Arc<Semaphore>,
}
impl ControlBackup {
    pub fn new(
        store: ControlStore,
        keyring: Keyring,
        data: DataRoot,
        config: BackupConfig,
    ) -> Result<Self, PortError> {
        if matches!(&store.backend,Backend::Sqlite{path,..}if *path!=data.control())
            || config.deadline.is_zero()
            || config.max_spool_bytes == 0
            || config.max_pinned_wal_bytes == 0
            || config.max_snapshot_age.is_zero()
        {
            return Err(invalid(ValidationReason::InvalidLimit));
        }
        Ok(Self {
            store,
            keyring,
            data,
            config,
            metrics: Arc::new(Mutex::new(None)),
            admission: Arc::new(Semaphore::new(1)),
            artifact_io: Arc::new(Semaphore::new(4)),
        })
    }
    pub fn default_budget(&self) -> BackupBudget {
        BackupBudget {
            deadline: self.config.deadline,
            max_spool_bytes: self.config.max_spool_bytes,
            retention: match self.store.backend {
                Backend::Sqlite { .. } => BackupRetentionBudget::SqliteWal {
                    max_pinned_bytes: self.config.max_pinned_wal_bytes,
                },
                Backend::Postgres { .. } => BackupRetentionBudget::PostgresSnapshot {
                    max_age: self.config.max_snapshot_age,
                },
            },
        }
    }
    pub fn last_metrics(&self) -> Option<BackupMetrics> {
        self.metrics.lock().ok().and_then(|value| value.clone())
    }
    fn budget(&self, mut budget: BackupBudget) -> Result<BackupBudget, PortError> {
        budget.deadline = budget.deadline.min(self.config.deadline);
        budget.max_spool_bytes = budget.max_spool_bytes.min(self.config.max_spool_bytes);
        match (&self.store.backend, &mut budget.retention) {
            (Backend::Sqlite { .. }, BackupRetentionBudget::SqliteWal { max_pinned_bytes }) => {
                *max_pinned_bytes = (*max_pinned_bytes).min(self.config.max_pinned_wal_bytes)
            }
            (Backend::Postgres { .. }, BackupRetentionBudget::PostgresSnapshot { max_age }) => {
                *max_age = (*max_age).min(self.config.max_snapshot_age)
            }
            _ => return Err(invalid(ValidationReason::ScopeMismatch)),
        }
        Ok(budget)
    }
    /// Resolve only a participant-owned immutable artifact and verify its complete
    /// file digest. Packaging and upload consume this file without a database cut.
    pub async fn open_artifact(
        &self,
        ctx: MaintenanceContext,
        artifact: ArtifactId,
    ) -> Result<(BackupSpool, File), PortError> {
        ctx.authority.require(ServicePurpose::Backup)?;
        let operation = OperationBudget::new(ctx.budget);
        operation.check(CommitEffect::NotCommitted)?;
        let permit =
            self.artifact_io
                .clone()
                .try_acquire_owned()
                .map_err(|_| DomainError::RateLimited {
                    retry_after_ms: 1000,
                    budget: BudgetKind::Concurrency,
                })?;
        let data = self.data.clone();
        let budget = operation.clone();
        let worker = tokio::task::spawn_blocking(move || {
            let _permit = permit;
            artifacts::open_completed(&data, &artifact, || {
                budget.check(CommitEffect::NotCommitted)
            })
        });
        operation
            .run(
                async { worker.await.map_err(|_| failure())? },
                CommitEffect::NotCommitted,
            )
            .await
    }
}
struct Preparing {
    session: Arc<session::Session>,
    complete: bool,
}
impl Drop for Preparing {
    fn drop(&mut self) {
        if !self.complete {
            self.session.cancel();
        }
    }
}
impl BackupParticipantPort for ControlBackup {
    fn prepare(
        &self,
        ctx: MaintenanceContext,
        backup: BackupId,
        budget: BackupBudget,
    ) -> PortFuture<'_, Box<dyn PreparedBackup>> {
        Box::pin(async move {
            ctx.authority.require(ServicePurpose::Backup)?;
            let budget = self.budget(budget)?;
            let slot = self.admission.clone().try_acquire_owned().map_err(|_| {
                DomainError::RateLimited {
                    retry_after_ms: 1000,
                    budget: BudgetKind::Concurrency,
                }
            })?;
            let wal = match &self.store.backend {
                Backend::Sqlite { path, .. } => {
                    Some(PathBuf::from(format!("{}-wal", path.display())))
                }
                Backend::Postgres { .. } => None,
            };
            let session = session::Session::new(ctx.budget.clone(), budget, wal);
            let mut guard = Preparing {
                session: session.clone(),
                complete: false,
            };
            session.check()?;
            // Inspect/decrypt key canaries before pausing writers. Only validated metadata
            // crosses into the worker; the pinned cut must match this complete key set.
            let mut key_budget = ctx.budget.clone();
            key_budget.remaining = session.remaining();
            let keys = session
                .operation
                .run(self.keyring.inspect(key_budget), CommitEffect::NotCommitted)
                .await?;
            session.check()?;
            // The worker watchdog has not started yet. Observe the caller's
            // cancellation directly while reading the installation witness.
            let mut preparation_budget = ctx.budget;
            preparation_budget.remaining = session.remaining();
            let installation = OperationBudget::new(preparation_budget)
                .run(self.store.installation(), CommitEffect::NotCommitted)
                .await?
                .ok_or_else(|| invalid(ValidationReason::InvalidState))?;
            let witness = BackupWitness {
                installation,
                schema_version: TARGET_SCHEMA_VERSION,
                histories: Vec::new(),
                canaries: keys.iter().map(KeyringWitness::backup_canary).collect(),
            };
            let client = worker::launch(worker::Start {
                store: self.store.clone(),
                data: self.data.clone(),
                backup,
                keys,
                witness: witness.clone(),
                session,
                slot,
                metrics: self.metrics.clone(),
            })
            .await?;
            guard.complete = true;
            Ok(Box::new(protocol::Prepared {
                client,
                witness,
                owns: true,
                hold_acquired: false,
            }) as Box<dyn PreparedBackup>)
        })
    }
    fn restore_cursors(
        &self,
        ctx: MaintenanceContext,
        restored: Vec<ChangeCursor>,
    ) -> PortFuture<'_, ()> {
        Box::pin(async move {
            ctx.authority.require(ServicePurpose::Restore)?;
            let budget = OperationBudget::new(ctx.budget);
            let mut spaces = BTreeMap::new();
            for cursor in &restored {
                budget.check(CommitEffect::NotCommitted)?;
                if spaces
                    .insert(cursor.scope.space_id.as_str(), cursor)
                    .is_some()
                {
                    return Err(invalid(ValidationReason::DuplicateKey));
                }
            }
            let mut tx = self.store.write(budget.clone()).await?;
            budget
                .run(
                    rebind_creation_receipts(tx.inner_mut(), &spaces, &budget),
                    CommitEffect::NotCommitted,
                )
                .await?;
            budget.commit_tx(tx).await
        })
    }
}

// Creation is an account command whose replay returns the stored Space history.
// Lifecycle commands bind the original history in their payload and fingerprint.
async fn rebind_creation_receipts(
    tx: &mut Transaction,
    spaces: &BTreeMap<&str, &ChangeCursor>,
    budget: &OperationBudget,
) -> Result<(), PortError> {
    let mut after = String::new();
    loop {
        let page = page_rows!(
            tx,
            ControlOperationsRow,
            TargetTable::ControlOperations,
            200,
            "SELECT * FROM control_operations WHERE operation_id>$1
             AND kind='create-space' AND state='committed' ORDER BY operation_id LIMIT 201",
            "SELECT * FROM v1_control.control_operations WHERE operation_id>$1
             AND kind='create-space' AND state='committed' ORDER BY operation_id LIMIT 201";
            &after
        )?;
        for row in page.rows {
            budget.check(CommitEffect::NotCommitted)?;
            let cursor = spaces
                .get(row.target_space.as_str())
                .ok_or_else(|| invalid(ValidationReason::InvalidState))?;
            if let Some(receipt) = row.restored_creation_receipt(cursor)? {
                let changed = execute!(
                    tx,
                    "UPDATE control_operations SET canonical_receipt=$1 WHERE operation_id=$2",
                    "UPDATE v1_control.control_operations SET canonical_receipt=$1 WHERE operation_id=$2";
                    &receipt,
                    &row.operation_id
                )?;
                if changed != 1 {
                    return Err(invalid(ValidationReason::InvalidState));
                }
            }
            after = row.operation_id;
        }
        if !page.has_more {
            return Ok(());
        }
    }
}
use crate::keyring::KeyringWitness;
use std::path::PathBuf;

#[cfg(test)]
mod latency_tests;
#[cfg(test)]
mod restore_tests;
#[cfg(test)]
mod tests;
