use std::{
    collections::VecDeque,
    future::Future,
    panic::{AssertUnwindSafe, catch_unwind},
    sync::{Arc, Condvar, Mutex, OnceLock},
    thread,
};

use notarium_canonical::codec;
use notarium_core::{
    error::{CommitEffect, PortError, ValidationReason},
    ports::{Cancellation, MaintenanceContext},
};
use tokio::{
    sync::{Semaphore, oneshot},
    time::Instant,
};

use crate::{backup_format::invalid, import::check_cancelled};

const SOURCE_WORKERS: usize = 4;
static SOURCE_SLOTS: Semaphore = Semaphore::const_new(SOURCE_WORKERS);

type SourceTask = Box<dyn FnOnce() + Send>;

struct SourceWorkerPool {
    queue: Mutex<VecDeque<SourceTask>>,
    ready: Condvar,
}

impl SourceWorkerPool {
    fn global() -> &'static Arc<Self> {
        static POOL: OnceLock<Arc<SourceWorkerPool>> = OnceLock::new();
        POOL.get_or_init(|| {
            let pool = Arc::new(SourceWorkerPool {
                queue: Mutex::new(VecDeque::new()),
                ready: Condvar::new(),
            });
            for index in 0..SOURCE_WORKERS {
                let worker_pool = Arc::clone(&pool);
                thread::Builder::new()
                    .name(format!("notarium-archive-src-{index}"))
                    .spawn(move || worker_pool.worker_loop())
                    .expect("spawn archive source worker");
            }
            pool
        })
    }

    fn worker_loop(&self) {
        loop {
            let task = {
                let mut queue = self.queue.lock().unwrap_or_else(|e| e.into_inner());
                loop {
                    if let Some(task) = queue.pop_front() {
                        break task;
                    }
                    queue = self.ready.wait(queue).unwrap_or_else(|e| e.into_inner());
                }
            };
            let _ = catch_unwind(AssertUnwindSafe(task));
        }
    }

    fn submit(&self, task: SourceTask) {
        let mut queue = self.queue.lock().unwrap_or_else(|e| e.into_inner());
        queue.push_back(task);
        self.ready.notify_one();
    }
}

/// Run a potentially stalled external archive source read on a dedicated,
/// reusable worker pool isolated from Tokio's blocking pool so cancellation
/// returns promptly while keeping admission bounded until the read exits.
pub(crate) async fn read_source<T: Send + 'static>(
    cancellation: &Cancellation,
    work: impl FnOnce() -> Result<T, PortError> + Send + 'static,
) -> Result<T, PortError> {
    if cancellation.is_cancelled() {
        return Err(source_cancelled());
    }
    let permit = tokio::select! {
        biased;
        () = cancellation.cancelled() => return Err(source_cancelled()),
        permit = SOURCE_SLOTS.acquire() => permit.expect("archive source slot semaphore is never closed"),
    };
    if cancellation.is_cancelled() {
        return Err(source_cancelled());
    }
    let (tx, rx) = oneshot::channel();
    SourceWorkerPool::global().submit(Box::new(move || {
        let _permit = permit;
        let result = match catch_unwind(AssertUnwindSafe(work)) {
            Ok(outcome) => outcome,
            Err(_) => Err(codec::internal_not_committed(
                "read_archive_source",
                "archive source reader panicked",
            )),
        };
        let _ = tx.send(result);
    }));
    wait_for_io(cancellation, async move {
        rx.await.map_err(|_| {
            codec::internal_not_committed(
                "read_archive_source",
                "archive source worker dropped reply",
            )
        })?
    })
    .await
}

struct CancelOnDrop(Cancellation);

pub(crate) async fn wait_for_io<T>(
    cancellation: &Cancellation,
    work: impl Future<Output = Result<T, PortError>>,
) -> Result<T, PortError> {
    tokio::select! {
        biased;
        () = cancellation.cancelled() => Err(source_cancelled()),
        result = work => result,
    }
}

fn source_cancelled() -> PortError {
    codec::cancelled_not_committed("read_archive_source", "archive source read cancelled")
}

impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        self.0.cancel();
    }
}

#[derive(Clone, Copy)]
pub(crate) struct MaintenanceDeadline {
    operation: &'static str,
    ends: Instant,
}

impl MaintenanceDeadline {
    pub(crate) fn remaining(self) -> std::time::Duration {
        self.ends.saturating_duration_since(Instant::now())
    }

    fn expired(self) -> PortError {
        codec::deadline_not_committed(self.operation, "maintenance deadline exceeded")
    }

    // A synchronous publication can run in the same poll that completed the
    // previous phase, before the coordinator gets to poll its timer again.
    pub(crate) fn check(self, cancellation: &Cancellation) -> Result<(), PortError> {
        check_cancelled(cancellation)?;
        if self.remaining().is_zero() {
            return Err(self.expired());
        }
        Ok(())
    }
}

/// One wall-clock deadline for verification, materialization and publication.
/// On a signalled cancellation, let bounded work observe it and drain before
/// returning. An abandoned outer future still revokes the child operation.
pub(crate) async fn bounded<T, F: Future<Output = Result<T, PortError>>>(
    mut ctx: MaintenanceContext,
    operation: &'static str,
    work: impl FnOnce(MaintenanceContext, MaintenanceDeadline) -> F,
) -> Result<T, PortError> {
    let deadline = MaintenanceDeadline {
        operation,
        ends: Instant::now()
            .checked_add(ctx.budget.remaining)
            .ok_or_else(|| invalid(ValidationReason::InvalidRange))?,
    };
    deadline.check(&ctx.budget.cancellation)?;
    let cancellation = ctx.budget.cancellation.child();
    let external = std::mem::replace(&mut ctx.budget.cancellation, cancellation.clone());
    let _cancel_on_drop = CancelOnDrop(cancellation.clone());
    // Keep the storage pipeline out of its caller's future. A single
    // allocation per maintenance operation covers all phases and retries.
    let mut work = Box::pin(work(ctx, deadline));
    let stopped = tokio::select! {
        biased;
        () = external.cancelled() => codec::cancelled_not_committed(operation, "maintenance cancelled"),
        () = tokio::time::sleep_until(deadline.ends) => deadline.expired(),
        result = &mut work => return result,
    };
    cancellation.cancel();
    // A commit already in flight must report its actual outcome.
    work.await.map_err(|error| match error {
        PortError::Cancelled(failure) if failure.effect() == CommitEffect::NotCommitted => stopped,
        other => other,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use notarium_core::{
        ids::RequestId,
        ports::{CallBudget, ServiceAuthority, ServicePurpose},
    };
    use std::time::Duration;

    fn context(remaining: Duration) -> MaintenanceContext {
        MaintenanceContext {
            authority: ServiceAuthority::admit(ServicePurpose::Backup),
            budget: CallBudget {
                request: RequestId::from_bytes([1; 16]),
                cancellation: Cancellation::default(),
                remaining,
            },
        }
    }

    #[tokio::test]
    async fn cancellation_reaches_publication_in_the_same_poll() {
        let ctx = context(Duration::from_secs(30));
        let caller = ctx.budget.cancellation.clone();
        let result: Result<(), _> = bounded(ctx, "backup", |ctx, deadline| async move {
            caller.cancel();
            deadline.check(&ctx.budget.cancellation)?;
            panic!("published after caller cancellation")
        })
        .await;
        assert!(matches!(
            result,
            Err(PortError::Cancelled(failure)) if failure.effect() == CommitEffect::NotCommitted
        ));
    }

    #[tokio::test]
    async fn synchronous_work_cannot_publish_after_the_absolute_deadline() {
        let ctx = context(Duration::from_millis(10));
        let caller = ctx.budget.cancellation.clone();
        let result: Result<(), _> = bounded(ctx, "backup", |ctx, deadline| async move {
            std::thread::sleep(deadline.remaining());
            deadline.check(&ctx.budget.cancellation)?;
            panic!("published after the deadline")
        })
        .await;
        assert!(matches!(
            result,
            Err(PortError::DeadlineExceeded(failure)) if failure.effect() == CommitEffect::NotCommitted
        ));
        assert!(!caller.is_cancelled());
    }

    #[tokio::test]
    async fn cancellation_during_commit_preserves_the_acknowledgement() {
        for outcome in [
            Ok(()),
            Err(codec::unknown_commit_non_idempotent(
                "publish",
                "lost reply",
            )),
        ] {
            let ctx = context(Duration::from_secs(30));
            let caller = ctx.budget.cancellation.clone();
            let reply = outcome.clone();
            let result = bounded(ctx, "backup", |ctx, deadline| async move {
                deadline.check(&ctx.budget.cancellation)?;
                caller.cancel();
                tokio::task::yield_now().await;
                reply
            })
            .await;
            assert_eq!(result, outcome);
        }
    }

    #[tokio::test]
    async fn a_panicking_source_returns_an_internal_failure() {
        let result = read_source::<()>(&Cancellation::default(), || panic!("source failed")).await;
        assert!(matches!(
            result,
            Err(PortError::Internal(failure)) if failure.effect() == CommitEffect::NotCommitted
        ));
    }

    #[tokio::test]
    async fn caller_can_cancel_before_a_blocking_source_returns() {
        let cancelled = Cancellation::default();
        let worker_cancel = cancelled.clone();
        let (started, observed) = tokio::sync::oneshot::channel();
        let (release, gate) = std::sync::mpsc::channel();
        let waiter = tokio::spawn(async move {
            read_source(&worker_cancel, move || {
                started.send(()).unwrap();
                let _ = gate.recv();
                Ok(())
            })
            .await
        });
        observed.await.unwrap();
        cancelled.cancel();
        assert!(matches!(
            tokio::time::timeout(std::time::Duration::from_secs(2), waiter)
                .await
                .expect("caller stopped waiting")
                .unwrap(),
            Err(PortError::Cancelled(failure)) if failure.effect() == CommitEffect::NotCommitted
        ));
        release.send(()).unwrap();
    }
}
