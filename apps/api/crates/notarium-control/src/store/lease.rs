//! Bounded operation budgets and single-owner transaction leases.
use super::{Transaction, WriteTransaction};
use crate::error::{database, database_not_committed, invalid};
use notarium_core::{
    error::{CommitEffect, OperationalFailure, PortError, RetryAdvice, ValidationReason},
    ids::ContentDigest,
    ports::{CallBudget, Cancellation},
};
use std::{
    future::Future,
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::sync::OwnedSemaphorePermit;

fn budget_failure(effect: CommitEffect) -> OperationalFailure {
    OperationalFailure::new(
        ContentDigest::from_bytes(*blake3::hash(b"control operation budget").as_bytes()),
        effect,
        RetryAdvice::Never,
        false,
    )
    .expect("non-retryable failure is valid")
}

#[derive(Clone)]
pub(crate) struct OperationBudget {
    pub started: Instant,
    remaining: Duration,
    cancellation: Cancellation,
}
impl OperationBudget {
    pub fn context(&self, request: notarium_core::ids::RequestId) -> CallBudget {
        CallBudget {
            request,
            cancellation: self.cancellation.clone(),
            remaining: self.remaining.saturating_sub(self.started.elapsed()),
        }
    }
    pub fn new(budget: CallBudget) -> Self {
        Self {
            started: Instant::now(),
            remaining: budget.remaining,
            cancellation: budget.cancellation,
        }
    }
    pub fn cancellation(&self) -> &Cancellation {
        &self.cancellation
    }
    pub fn remaining_now(&self) -> Duration {
        self.remaining.saturating_sub(self.started.elapsed())
    }
    pub fn check(&self, effect: CommitEffect) -> Result<(), PortError> {
        if self.cancellation.is_cancelled() {
            return Err(PortError::Cancelled(budget_failure(effect)));
        }
        if self.started.elapsed() >= self.remaining {
            return Err(PortError::DeadlineExceeded(budget_failure(effect)));
        }
        Ok(())
    }
    pub async fn run<T>(
        &self,
        operation: impl Future<Output = Result<T, PortError>>,
        effect: CommitEffect,
    ) -> Result<T, PortError> {
        self.check(effect)?;
        let sleep_for = self.remaining_now();
        tokio::select! {
            biased;
            () = self.cancellation.cancelled() => Err(PortError::Cancelled(budget_failure(effect))),
            () = tokio::time::sleep(sleep_for) => Err(PortError::DeadlineExceeded(budget_failure(effect))),
            result = operation => result,
        }
    }
    /// Commits a write transaction under the operation budget. If the budget is
    /// already cancelled or expired before `COMMIT`, the transaction rolls back
    /// on drop with `CommitEffect::NotCommitted`; once `COMMIT` begins,
    /// cancellation or timeout reports `CommitEffect::Unknown`. Ordinary writes
    /// run inline; transactions carrying revocation fences or schedule pins keep
    /// their leases held through DB completion.
    pub async fn commit_tx(&self, tx: WriteTransaction) -> Result<(), PortError> {
        self.check(CommitEffect::NotCommitted)?;
        if tx.has_attached_leases() {
            let handle = tx.spawn_commit();
            return self.await_spawned(handle, "control commit worker").await;
        }
        self.run(tx.commit(), CommitEffect::Unknown).await
    }
    /// Rolls back `tx` within a bounded window so healthy pooled PostgreSQL
    /// connections are reused on domain errors and any attached `HoldForShare`
    /// pin closes strictly after DB rollback completes.
    pub async fn rollback_tx(&self, tx: WriteTransaction) {
        let wait = self
            .remaining_now()
            .clamp(Duration::from_millis(25), Duration::from_millis(500));
        if tx.has_attached_leases() {
            let handle = tx.spawn_rollback();
            let _ = tokio::time::timeout(wait, handle).await;
        } else {
            let _ = tokio::time::timeout(wait, tx.rollback()).await;
        }
    }
    pub async fn await_spawned<T>(
        &self,
        handle: tokio::task::JoinHandle<Result<T, PortError>>,
        worker: &'static str,
    ) -> Result<T, PortError> {
        let sleep_for = self.remaining_now();
        tokio::select! {
            biased;
            () = self.cancellation.cancelled() => Err(PortError::Cancelled(budget_failure(CommitEffect::Unknown))),
            () = tokio::time::sleep(sleep_for) => Err(PortError::DeadlineExceeded(budget_failure(CommitEffect::Unknown))),
            result = handle => result.map_err(|_| crate::error::unavailable(worker, CommitEffect::Unknown))?,
        }
    }
    pub async fn configure(&self, tx: &mut Transaction) -> Result<(), PortError> {
        // Override pool-default 250ms statement_timeout as well as idle timeout
        // so bounded cuts/imports/exports honour their explicit operation budget.
        if let Transaction::Postgres(tx) = tx {
            let millis = self
                .remaining
                .saturating_sub(self.started.elapsed())
                .saturating_add(Duration::from_secs(1))
                .as_millis()
                .clamp(1, i32::MAX as u128);
            let setting = format!("{millis}ms");
            sqlx::query(
                "SELECT set_config('statement_timeout',$1,true), set_config('idle_in_transaction_session_timeout',$1,true)",
            )
            .bind(&setting)
            .execute(&mut **tx)
            .await
            .map_err(database_not_committed)?;
        }
        Ok(())
    }
}

pub(super) enum LeasedTransaction {
    Read(Transaction),
    Write(WriteTransaction),
}
impl LeasedTransaction {
    pub fn inner(&mut self) -> &mut Transaction {
        match self {
            Self::Read(tx) => tx,
            Self::Write(tx) => tx.inner_mut(),
        }
    }
    pub async fn rollback(self) -> Result<(), PortError> {
        match self {
            Self::Read(Transaction::Sqlite(tx)) => tx.rollback().await.map_err(database),
            Self::Read(Transaction::Postgres(tx)) => tx.rollback().await.map_err(database),
            Self::Write(tx) => tx.rollback().await,
        }
    }
}
type RetentionCheck = Arc<dyn Fn() -> Result<(), PortError> + Send + Sync>;

#[derive(Clone)]
pub(super) struct LeaseCheck {
    budget: OperationBudget,
    retention: RetentionCheck,
}
impl LeaseCheck {
    pub fn check(&self) -> Result<(), PortError> {
        self.budget.check(CommitEffect::NotCommitted)?;
        (self.retention)()
    }
}

/// Active in-flight operation ownership moved out of `TransactionLease`.
/// Field drop order is significant: `tx` drops before `slot` so a dropped
/// future begins rolling back its transaction and immediately releases any
/// export semaphore permit; explicit `rollback()` awaits rollback completion
/// strictly before dropping `slot`.
pub(super) struct InFlightLease {
    pub tx: LeasedTransaction,
    slot: Option<OwnedSemaphorePermit>,
}
impl InFlightLease {
    pub async fn rollback(self) -> Result<(), PortError> {
        let Self { tx, slot } = self;
        let result = tx.rollback().await;
        drop(slot);
        result
    }
    pub fn into_tx(self) -> LeasedTransaction {
        let Self { tx, slot } = self;
        drop(slot);
        tx
    }
}

struct LeaseSlot {
    tx: Option<LeasedTransaction>,
    slot: Option<OwnedSemaphorePermit>,
    closed_reason: Option<PortError>,
}

/// Single-owner transaction lease for multi-page export/import cuts. Taking the
/// transaction and slot together for an in-flight operation guarantees that
/// dropping that future immediately rolls back the database transaction,
/// releases any export slot, and poisons the handle so subsequent calls cannot
/// continue or commit a partial cut. A lightweight background watchdog also
/// reaps idle handles when cancelled, expired, or past retention limits so
/// export slots and SQLite write locks are never stranded between pages.
pub(super) struct TransactionLease {
    state: Arc<std::sync::Mutex<LeaseSlot>>,
    pub budget: OperationBudget,
    retention: RetentionCheck,
    watchdog: Option<tokio::task::JoinHandle<()>>,
}
impl TransactionLease {
    pub fn new(
        value: LeasedTransaction,
        budget: OperationBudget,
        retention: RetentionCheck,
        slot: Option<OwnedSemaphorePermit>,
    ) -> Self {
        let state = Arc::new(std::sync::Mutex::new(LeaseSlot {
            tx: Some(value),
            slot,
            closed_reason: None,
        }));
        let watchdog = Self::spawn_watchdog(&state, budget.clone(), retention.clone());
        Self {
            state,
            budget,
            retention,
            watchdog,
        }
    }

    fn spawn_watchdog(
        state: &Arc<std::sync::Mutex<LeaseSlot>>,
        budget: OperationBudget,
        retention: RetentionCheck,
    ) -> Option<tokio::task::JoinHandle<()>> {
        let Ok(handle) = tokio::runtime::Handle::try_current() else {
            return None;
        };
        let state = Arc::clone(state);
        Some(handle.spawn(async move {
            const RETENTION_POLL: Duration = Duration::from_millis(100);
            loop {
                let err = budget
                    .check(CommitEffect::NotCommitted)
                    .and_then(|()| (retention)())
                    .err();
                if let Some(reason) = err {
                    let taken = {
                        let mut guard = state.lock().unwrap_or_else(|e| e.into_inner());
                        guard.closed_reason.get_or_insert(reason);
                        (guard.tx.take(), guard.slot.take())
                    };
                    if let Some(tx) = taken.0 {
                        let _ = tx.rollback().await;
                    }
                    drop(taken.1);
                    return;
                }
                let step = budget.remaining_now().min(RETENTION_POLL);
                tokio::select! {
                    biased;
                    () = budget.cancellation().cancelled() => {}
                    () = tokio::time::sleep(step) => {}
                }
            }
        }))
    }

    pub fn checker(&self) -> LeaseCheck {
        LeaseCheck {
            budget: self.budget.clone(),
            retention: self.retention.clone(),
        }
    }
    pub fn check(&self) -> Result<(), PortError> {
        self.budget.check(CommitEffect::NotCommitted)?;
        (self.retention)()
    }
    pub async fn take_for_operation(&mut self) -> Result<InFlightLease, PortError> {
        if let Err(err) = self.check() {
            let _ = self.close().await;
            return Err(err);
        }
        let (tx, slot, closed_reason) = {
            let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
            (
                guard.tx.take(),
                guard.slot.take(),
                guard.closed_reason.clone(),
            )
        };
        match tx {
            Some(tx) => Ok(InFlightLease { tx, slot }),
            None => {
                drop(slot);
                Err(closed_reason.unwrap_or_else(|| invalid(ValidationReason::InvalidState)))
            }
        }
    }
    pub fn restore(&mut self, active: InFlightLease) {
        let expired = {
            let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if guard.closed_reason.is_some() {
                true
            } else {
                guard.tx = Some(active.tx);
                guard.slot = active.slot;
                return;
            }
        };
        if expired {
            if let Ok(handle) = tokio::runtime::Handle::try_current() {
                handle.spawn(async move {
                    let _ = active.rollback().await;
                });
            } else {
                drop(active);
            }
        }
    }
    pub async fn close(&mut self) -> Result<(), PortError> {
        if let Some(handle) = self.watchdog.take() {
            handle.abort();
        }
        let (tx, slot) = {
            let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
            (guard.tx.take(), guard.slot.take())
        };
        let result = if let Some(tx) = tx {
            tx.rollback().await
        } else {
            Ok(())
        };
        drop(slot);
        result
    }
}
impl Drop for TransactionLease {
    fn drop(&mut self) {
        if let Some(handle) = self.watchdog.take() {
            handle.abort();
        }
        let (tx, slot) = {
            let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
            (guard.tx.take(), guard.slot.take())
        };
        drop(tx);
        drop(slot);
    }
}
