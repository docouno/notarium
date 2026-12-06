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
        if let Err(err) = self.check(CommitEffect::NotCommitted) {
            self.rollback_tx(tx).await;
            return Err(err);
        }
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
/// export semaphore permit; explicit `rollback_bounded()` awaits bounded
/// rollback completion strictly before dropping `slot`.
pub(super) struct InFlightLease {
    pub tx: LeasedTransaction,
    slot: Option<OwnedSemaphorePermit>,
}
impl InFlightLease {
    pub async fn rollback_bounded(self) -> Result<(), PortError> {
        let Self { tx, slot } = self;
        let result = tokio::time::timeout(WATCHDOG_ROLLBACK_TIMEOUT, tx.rollback())
            .await
            .unwrap_or_else(|_| {
                Err(crate::error::unavailable(
                    "control lease rollback",
                    CommitEffect::NotCommitted,
                ))
            });
        drop(slot);
        result
    }
    pub fn into_tx(self) -> LeasedTransaction {
        let Self { tx, slot } = self;
        drop(slot);
        tx
    }
}

const WATCHDOG_ROLLBACK_TIMEOUT: Duration = Duration::from_secs(2);

enum LeaseLifecycle {
    Idle {
        tx: LeasedTransaction,
        slot: Option<OwnedSemaphorePermit>,
    },
    InFlight,
    Reaping,
    Closed,
}

struct LeaseSlot {
    lifecycle: LeaseLifecycle,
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
    shutdown: Arc<tokio::sync::Notify>,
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
            lifecycle: LeaseLifecycle::Idle { tx: value, slot },
            closed_reason: None,
        }));
        let shutdown = Arc::new(tokio::sync::Notify::new());
        let watchdog = Self::spawn_watchdog(&state, &shutdown, budget.clone(), retention.clone());
        Self {
            state,
            shutdown,
            budget,
            retention,
            watchdog,
        }
    }

    fn spawn_watchdog(
        state: &Arc<std::sync::Mutex<LeaseSlot>>,
        shutdown: &Arc<tokio::sync::Notify>,
        budget: OperationBudget,
        retention: RetentionCheck,
    ) -> Option<tokio::task::JoinHandle<()>> {
        let Ok(handle) = tokio::runtime::Handle::try_current() else {
            return None;
        };
        let state = Arc::clone(state);
        let shutdown = Arc::clone(shutdown);
        Some(handle.spawn(async move {
            const RETENTION_POLL: Duration = Duration::from_millis(100);
            loop {
                {
                    let guard = state.lock().unwrap_or_else(|e| e.into_inner());
                    if matches!(
                        guard.lifecycle,
                        LeaseLifecycle::Closed | LeaseLifecycle::Reaping
                    ) {
                        return;
                    }
                }
                let err = budget
                    .check(CommitEffect::NotCommitted)
                    .and_then(|()| (retention)())
                    .err();
                if let Some(reason) = err {
                    let taken = {
                        let mut guard = state.lock().unwrap_or_else(|e| e.into_inner());
                        guard.closed_reason.get_or_insert(reason);
                        match std::mem::replace(&mut guard.lifecycle, LeaseLifecycle::Closed) {
                            LeaseLifecycle::Idle { tx, slot } => {
                                guard.lifecycle = LeaseLifecycle::Reaping;
                                Some((tx, slot))
                            }
                            LeaseLifecycle::InFlight => {
                                guard.lifecycle = LeaseLifecycle::InFlight;
                                None
                            }
                            LeaseLifecycle::Reaping => {
                                guard.lifecycle = LeaseLifecycle::Reaping;
                                None
                            }
                            LeaseLifecycle::Closed => None,
                        }
                    };
                    if let Some((tx, slot)) = taken {
                        let _ =
                            tokio::time::timeout(WATCHDOG_ROLLBACK_TIMEOUT, tx.rollback()).await;
                        drop(slot);
                        let mut guard = state.lock().unwrap_or_else(|e| e.into_inner());
                        guard.lifecycle = LeaseLifecycle::Closed;
                    }
                    return;
                }
                let step = budget.remaining_now().min(RETENTION_POLL);
                tokio::select! {
                    biased;
                    () = shutdown.notified() => return,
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
        let taken = {
            let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
            match std::mem::replace(&mut guard.lifecycle, LeaseLifecycle::InFlight) {
                LeaseLifecycle::Idle { tx, slot } => Ok(InFlightLease { tx, slot }),
                other => {
                    guard.lifecycle = other;
                    Err(guard
                        .closed_reason
                        .clone()
                        .unwrap_or_else(|| invalid(ValidationReason::InvalidState)))
                }
            }
        };
        if let Err(err) = taken {
            let _ = self.close().await;
            return Err(err);
        }
        taken
    }
    pub async fn restore(&mut self, active: InFlightLease) -> Result<(), PortError> {
        let closed = {
            let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if matches!(guard.lifecycle, LeaseLifecycle::InFlight) && guard.closed_reason.is_none()
            {
                guard.lifecycle = LeaseLifecycle::Idle {
                    tx: active.tx,
                    slot: active.slot,
                };
                None
            } else {
                guard.lifecycle = LeaseLifecycle::Closed;
                let reason = guard
                    .closed_reason
                    .clone()
                    .unwrap_or_else(|| invalid(ValidationReason::InvalidState));
                Some((active, reason))
            }
        };
        if let Some((active, reason)) = closed {
            self.shutdown.notify_one();
            let _ = active.rollback_bounded().await;
            if let Some(handle) = self.watchdog.as_mut() {
                let _ = handle.await;
                self.watchdog = None;
            }
            return Err(reason);
        }
        Ok(())
    }
    pub fn mark_closed(&mut self) {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if !matches!(guard.lifecycle, LeaseLifecycle::Reaping) {
            guard.lifecycle = LeaseLifecycle::Closed;
        }
        drop(guard);
        self.shutdown.notify_one();
    }
    pub async fn close(&mut self) -> Result<(), PortError> {
        enum Action {
            Rollback(LeasedTransaction, Option<OwnedSemaphorePermit>),
            AwaitReaping,
            Done,
        }
        let action = {
            let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
            match std::mem::replace(&mut guard.lifecycle, LeaseLifecycle::Closed) {
                LeaseLifecycle::Idle { tx, slot } => Action::Rollback(tx, slot),
                LeaseLifecycle::Reaping => {
                    guard.lifecycle = LeaseLifecycle::Reaping;
                    Action::AwaitReaping
                }
                LeaseLifecycle::InFlight | LeaseLifecycle::Closed => Action::Done,
            }
        };
        match action {
            Action::Rollback(tx, slot) => {
                self.shutdown.notify_one();
                let result = tokio::time::timeout(WATCHDOG_ROLLBACK_TIMEOUT, tx.rollback())
                    .await
                    .unwrap_or_else(|_| {
                        Err(crate::error::unavailable(
                            "control lease rollback",
                            CommitEffect::NotCommitted,
                        ))
                    });
                drop(slot);
                if let Some(handle) = self.watchdog.as_mut() {
                    let _ = handle.await;
                    self.watchdog = None;
                }
                result
            }
            Action::AwaitReaping => {
                if let Some(handle) = self.watchdog.as_mut() {
                    let _ = handle.await;
                    self.watchdog = None;
                }
                Ok(())
            }
            Action::Done => {
                self.shutdown.notify_one();
                if let Some(handle) = self.watchdog.as_mut() {
                    let _ = handle.await;
                    self.watchdog = None;
                }
                Ok(())
            }
        }
    }
}
impl Drop for TransactionLease {
    fn drop(&mut self) {
        let taken = {
            let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
            match std::mem::replace(&mut guard.lifecycle, LeaseLifecycle::Closed) {
                LeaseLifecycle::Idle { tx, slot } => Some((tx, slot)),
                LeaseLifecycle::Reaping => {
                    // Let the active bounded watchdog rollback finish cleanly and release `slot`.
                    guard.lifecycle = LeaseLifecycle::Reaping;
                    None
                }
                LeaseLifecycle::InFlight | LeaseLifecycle::Closed => None,
            }
        };
        self.shutdown.notify_one();
        if let Some((tx, slot)) = taken {
            drop(tx);
            drop(slot);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use notarium_core::ids::RequestId;
    use sqlx::sqlite::SqlitePoolOptions;
    use tokio::sync::Semaphore;

    async fn sqlite_read_tx(pool: &sqlx::SqlitePool) -> LeasedTransaction {
        let tx = pool.begin().await.unwrap();
        LeasedTransaction::Read(Transaction::Sqlite(tx))
    }

    fn test_budget(remaining: Duration, cancellation: Cancellation) -> OperationBudget {
        OperationBudget::new(CallBudget {
            request: RequestId::from_bytes([0x51; 16]),
            cancellation,
            remaining,
        })
    }

    #[tokio::test]
    async fn restore_after_inflight_cancellation_fails_rolls_back_and_releases_slot() {
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .unwrap();
        let sem = Arc::new(Semaphore::new(1));
        let slot = sem.clone().acquire_owned().await.unwrap();
        let cancel = Cancellation::default();
        let mut lease = TransactionLease::new(
            sqlite_read_tx(&pool).await,
            test_budget(Duration::from_secs(30), cancel.clone()),
            Arc::new(|| Ok(())),
            Some(slot),
        );

        let active = lease.take_for_operation().await.expect("take in-flight");
        assert_eq!(sem.available_permits(), 0);

        // Cancel while `InFlight`: watchdog records `closed_reason` without touching the active tx.
        cancel.cancel();
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        loop {
            let has_reason = lease
                .state
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .closed_reason
                .is_some();
            if has_reason {
                break;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "watchdog must record closed_reason while InFlight"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }

        // `restore()` must surface the cancellation error, roll back `active`, and release `slot`.
        let err = lease.restore(active).await.unwrap_err();
        assert!(
            matches!(err, PortError::Cancelled(_)),
            "expected Cancelled from restore after in-flight cancellation, got {err:?}"
        );
        assert_eq!(
            sem.available_permits(),
            1,
            "semaphore permit must be released after failed restore"
        );
        // Pool connection must also be returned cleanly.
        let one: i64 = sqlx::query_scalar("SELECT 1")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(one, 1);
    }

    #[tokio::test]
    async fn close_and_drop_racing_with_reaping_state_preserve_slot_release() {
        let pool = SqlitePoolOptions::new()
            .max_connections(2)
            .connect("sqlite::memory:")
            .await
            .unwrap();

        // Case 1: `close()` while `LeaseLifecycle::Reaping` awaits watchdog completion cleanly.
        let sem1 = Arc::new(Semaphore::new(1));
        let slot1 = sem1.clone().acquire_owned().await.unwrap();
        let cancel1 = Cancellation::default();
        let mut lease1 = TransactionLease::new(
            sqlite_read_tx(&pool).await,
            test_budget(Duration::from_secs(30), cancel1.clone()),
            Arc::new(|| Ok(())),
            Some(slot1),
        );
        cancel1.cancel();
        lease1.close().await.expect("close during/after reaping");
        assert_eq!(
            sem1.available_permits(),
            1,
            "close() must wait for reaping rollback and release semaphore permit"
        );

        // Case 2: `Drop` while explicitly in `LeaseLifecycle::Reaping` leaves reaping intact
        // so the background task releases the permit cleanly without panicking.
        let sem2 = Arc::new(Semaphore::new(1));
        let slot2 = sem2.clone().acquire_owned().await.unwrap();
        let state2 = Arc::new(std::sync::Mutex::new(LeaseSlot {
            lifecycle: LeaseLifecycle::Reaping,
            closed_reason: None,
        }));
        let shutdown2 = Arc::new(tokio::sync::Notify::new());
        let state_bg = Arc::clone(&state2);
        let bg = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(25)).await;
            drop(slot2);
            state_bg.lock().unwrap().lifecycle = LeaseLifecycle::Closed;
        });
        let lease2 = TransactionLease {
            state: state2,
            shutdown: shutdown2,
            budget: test_budget(Duration::from_secs(30), Cancellation::default()),
            retention: Arc::new(|| Ok(())),
            watchdog: Some(bg),
        };
        drop(lease2);
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        while sem2.available_permits() == 0 {
            assert!(
                tokio::time::Instant::now() < deadline,
                "reaping task must still release semaphore permit after TransactionLease::drop"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(sem2.available_permits(), 1);
    }
}
