use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};

use notarium_core::{error::PortError, ids::SpaceId, ports::CallBudget};
use tokio::task::JoinHandle;

use crate::{
    CanonicalStore,
    codec::{cancelled_not_committed, internal_not_committed, unknown_commit_non_idempotent},
    domain::common::CommandDeadline,
    runtime::SpaceWriteFence,
    sql_exec::BackendConn,
};

#[cfg(feature = "test-support")]
pub(super) struct VisibilityCommitPause {
    committed: tokio::sync::oneshot::Sender<()>,
    resume: tokio::sync::oneshot::Receiver<()>,
}

// Caller cancellation and COMMIT contend for one permission. Once COMMIT owns
// it, the storage executor owns both the SQL result and its local publication.
struct PendingWrite<T> {
    permission: Arc<AtomicBool>,
    task: JoinHandle<Result<T, PortError>>,
    abort_on_revoke: bool,
}

impl<T> PendingWrite<T> {
    fn revoke(&self) -> bool {
        let pending = self.permission.swap(false, Ordering::AcqRel);
        if pending && self.abort_on_revoke {
            self.task.abort();
        }
        pending
    }
}

impl<T> Drop for PendingWrite<T> {
    fn drop(&mut self) {
        self.revoke();
    }
}

impl CanonicalStore {
    #[cfg(feature = "test-support")]
    pub fn pause_next_visibility_commit_for_test(
        &self,
    ) -> (
        tokio::sync::oneshot::Receiver<()>,
        tokio::sync::oneshot::Sender<()>,
    ) {
        let (committed, observed) = tokio::sync::oneshot::channel();
        let (resume, waiting) = tokio::sync::oneshot::channel();
        let previous = self
            .inner
            .visibility_commit_pause
            .lock()
            .expect("visibility test pause")
            .replace(VisibilityCommitPause {
                committed,
                resume: waiting,
            });
        assert!(
            previous.is_none(),
            "one pending visibility commit pause per runtime"
        );
        (observed, resume)
    }

    #[cfg(feature = "test-support")]
    pub(super) async fn pause_after_visibility_commit_for_test(&self) {
        let pause = self
            .inner
            .visibility_commit_pause
            .lock()
            .expect("visibility test pause")
            .take();
        if let Some(pause) = pause {
            let _ = pause.committed.send(());
            let _ = pause.resume.await;
        }
    }

    pub(crate) async fn with_auxiliary_command<T, R, F>(
        &self,
        timing: Option<(&CallBudget, CommandDeadline)>,
        after_commit: impl FnOnce(T) -> Result<R, PortError> + Send + 'static,
        op: F,
    ) -> Result<R, PortError>
    where
        F: for<'c> FnOnce(&'c mut BackendConn<'_>) -> crate::BoxFuture<'c, Result<T, PortError>>
            + Send
            + 'static,
        T: Send + 'static,
        R: Send + 'static,
    {
        self.with_auxiliary_visibility_command(None, timing, after_commit, op)
            .await
    }

    pub(crate) async fn with_auxiliary_visibility_command<T, R, F>(
        &self,
        space: Option<SpaceId>,
        timing: Option<(&CallBudget, CommandDeadline)>,
        after_commit: impl FnOnce(T) -> Result<R, PortError> + Send + 'static,
        op: F,
    ) -> Result<R, PortError>
    where
        F: for<'c> FnOnce(&'c mut BackendConn<'_>) -> crate::BoxFuture<'c, Result<T, PortError>>
            + Send
            + 'static,
        T: Send + 'static,
        R: Send + 'static,
    {
        self.with_auxiliary_fenced_command(
            space.map(SpaceWriteFence::Visibility),
            timing,
            after_commit,
            op,
        )
        .await
    }

    pub(crate) async fn with_auxiliary_fenced_command<T, R, F>(
        &self,
        fence: Option<SpaceWriteFence>,
        timing: Option<(&CallBudget, CommandDeadline)>,
        after_commit: impl FnOnce(T) -> Result<R, PortError> + Send + 'static,
        op: F,
    ) -> Result<R, PortError>
    where
        F: for<'c> FnOnce(&'c mut BackendConn<'_>) -> crate::BoxFuture<'c, Result<T, PortError>>
            + Send
            + 'static,
        T: Send + 'static,
        R: Send + 'static,
    {
        let worker_timing = timing.map(|(budget, deadline)| (budget.clone(), deadline));
        let check = move || -> Result<(), PortError> {
            if let Some((budget, deadline)) = &worker_timing {
                deadline.remaining(budget)?;
            }
            Ok(())
        };
        check()?;
        let store = self.clone();
        let permission = Arc::new(AtomicBool::new(true));
        let commit = Arc::clone(&permission);
        // Local staging can wait for blocking CAS work that survives task
        // abortion. Revoke commit permission but let the owner reach rollback.
        let abort_on_revoke = !matches!(fence.as_ref(), Some(SpaceWriteFence::LocalCas(_)));
        let task = self.inner.backup_executor.spawn(async move {
            check()?;
            #[cfg(feature = "test-support")]
            let faults = store.writer_faults()?;
            store
                .with_scoped_write_tx(
                    fence,
                    move |tx| {
                        Box::pin(async move {
                            check()?;
                            if !commit.load(Ordering::Acquire) {
                                return Err(cancelled_not_committed(
                                    "auxiliary_write_revoked",
                                    "caller left before SQL execution",
                                ));
                            }
                            let result = op(tx).await?;
                            check()?;
                            if !commit.swap(false, Ordering::AcqRel) {
                                return Err(cancelled_not_committed(
                                    "auxiliary_write_revoked",
                                    "caller left before commit",
                                ));
                            }
                            Ok(result)
                        })
                    },
                    move |result| {
                        let published = after_commit(result);
                        #[cfg(feature = "test-support")]
                        if faults
                            .drop_auxiliary_commit_response_once
                            .swap(false, Ordering::AcqRel)
                        {
                            return Err(unknown_commit_non_idempotent(
                                "auxiliary_commit_ack",
                                "injected loss after SQL commit",
                            ));
                        }
                        published
                    },
                )
                .await
        });
        let mut pending = PendingWrite {
            permission,
            task,
            abort_on_revoke,
        };
        let joined = match timing {
            Some((budget, deadline)) => deadline.wait(budget, || &mut pending.task).await,
            None => Ok((&mut pending.task).await),
        };
        let error = match joined {
            Ok(Ok(result)) => {
                return result.map_err(|error| {
                    if !pending.permission.load(Ordering::Acquire) {
                        unknown_commit_non_idempotent("auxiliary_commit_outcome", error.to_string())
                    } else {
                        error
                    }
                });
            }
            Ok(Err(error)) => internal_not_committed("auxiliary_task_join", error.to_string()),
            Err(error) => error,
        };
        if pending.revoke() {
            Err(error)
        } else {
            Err(unknown_commit_non_idempotent(
                "auxiliary_commit_outcome",
                error.to_string(),
            ))
        }
    }
}

#[cfg(test)]
#[tokio::test]
async fn cancelled_local_cas_waiter_keeps_the_writer_until_blocking_work_finishes() {
    use crate::{CanonicalConfig, CanonicalRuntime, runtime::SqlDriverState};
    use notarium_core::{epoch::DataRoot, ids::InstallationId};
    use std::time::Duration;
    use tokio::sync::oneshot;

    let path =
        std::env::temp_dir().join(crate::codec::new_prefixed_hex_id("local-cas-cancel-").unwrap());
    let config =
        CanonicalConfig::local_default(InstallationId::from_bytes([79; 16]), DataRoot::new(&path));
    let (store, runtime) = CanonicalRuntime::open(config).await.unwrap();
    let owner = store.clone();
    let check = store.clone();
    let (started, entered) = oneshot::channel();
    let (resume, paused) = std::sync::mpsc::channel();
    let (finished, done) = oneshot::channel();
    let caller = tokio::spawn(async move {
        owner
            .with_auxiliary_fenced_command(
                Some(SpaceWriteFence::LocalCas(SpaceId::from_bytes([80; 16]))),
                None,
                Ok,
                move |_| {
                    Box::pin(async move {
                        tokio::task::spawn_blocking(move || {
                            started.send(()).unwrap();
                            paused.recv_timeout(Duration::from_secs(5)).unwrap();
                            let SqlDriverState::Sqlite { writer, .. } = &check.inner.sql else {
                                unreachable!()
                            };
                            assert!(writer.try_lock().is_err());
                        })
                        .await
                        .unwrap();
                        finished.send(()).unwrap();
                        Ok(())
                    })
                },
            )
            .await
    });
    tokio::time::timeout(Duration::from_secs(5), entered)
        .await
        .unwrap()
        .unwrap();
    caller.abort();
    assert!(caller.await.unwrap_err().is_cancelled());
    resume.send(()).unwrap();
    tokio::time::timeout(Duration::from_secs(5), done)
        .await
        .unwrap()
        .unwrap();
    store
        .with_write_tx(|_| Box::pin(async { Ok(()) }))
        .await
        .unwrap();
    runtime.shutdown().await.unwrap();
    std::fs::remove_dir_all(path).unwrap();
}
