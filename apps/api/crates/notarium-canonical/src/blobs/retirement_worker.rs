use super::*;
use notarium_core::error::{CommitEffect, OperationalFailure, RetryAdvice};
use tokio::sync::{oneshot, watch};

type Key = (HistoryScope, LeaseEpoch, String);
pub(crate) type Attempt = watch::Receiver<Option<Result<(), PortError>>>;
pub(crate) type HandoffSender = oneshot::Sender<Vec<Attempt>>;

#[derive(Default)]
pub(crate) struct RetirementWorkers {
    running: std::sync::Mutex<HashMap<Key, Attempt>>,
    pub(super) retries: super::gc_retry::Dispatcher,
}

pub(super) struct Work {
    store: crate::CanonicalStore,
    key: Key,
    outcome: watch::Sender<Option<Result<(), PortError>>>,
}

impl Drop for Work {
    fn drop(&mut self) {
        self.store
            .inner
            .retirement_workers
            .running
            .lock()
            .expect("retirement workers")
            .remove(&self.key);
    }
}

fn stopped() -> PortError {
    unavailable_retryable(
        "gc_worker_stopped",
        "storage closed during GC",
        Duration::from_millis(50),
    )
}

/// Earliest automatic retry allowed by the operation that failed.
pub(crate) fn retry_after(error: &PortError) -> Option<Duration> {
    let failure = match error {
        PortError::Domain(_) => return None,
        PortError::Cancelled(failure)
        | PortError::DeadlineExceeded(failure)
        | PortError::Unavailable(failure)
        | PortError::Internal(failure) => failure,
    };
    match failure.retry() {
        RetryAdvice::Never => None,
        RetryAdvice::RetrySameCommand => Some(Duration::ZERO),
        RetryAdvice::After(delay) => Some(delay),
    }
}

fn is_transient_not_committed(error: &PortError) -> bool {
    matches!(
        error,
        PortError::DeadlineExceeded(failure) | PortError::Unavailable(failure)
            if failure.effect() == CommitEffect::NotCommitted
                && failure.retry() == RetryAdvice::Never
    )
}

/// Retry delay for fixed-epoch background recovery loops. Shared SQL reads and
/// writes report `RetryAdvice::Never` to external callers, whereas idempotent
/// recovery scans over a fixed epoch can safely back off and retry transient
/// non-committed failures.
pub(crate) fn recovery_retry_after(error: &PortError) -> Option<Duration> {
    retry_after(error).or_else(|| is_transient_not_committed(error).then_some(Duration::ZERO))
}

pub(crate) async fn outcome(attempt: &mut Attempt) -> Result<(), PortError> {
    attempt
        .wait_for(Option::is_some)
        .await
        .map_err(|_| stopped())?
        .as_ref()
        .expect("published retirement outcome")
        .clone()
}

pub(crate) async fn handoff_outcome(
    handoff: oneshot::Receiver<Vec<Attempt>>,
) -> Result<(), PortError> {
    for mut attempt in handoff.await.map_err(|_| stopped())? {
        outcome(&mut attempt).await?;
    }
    Ok(())
}

impl crate::CanonicalStore {
    pub(super) fn schedule_drop_retirement(&self, discard: &PublicationDiscard) {
        let (scope, epoch, id) = &discard.pin.key;
        let Ok(slot) = self.inner.gc_retirements.clone().try_acquire_owned() else {
            if !discard.registration_confirmed.load(Ordering::Acquire) {
                self.inner
                    .retirement_workers
                    .retries
                    .registration_in_doubt(&scope.space_id);
            }
            self.wake_gc_retries();
            return;
        };
        self.schedule_retirements_with_slot(scope, *epoch, vec![id.clone()], Some(slot));
    }

    /// Concurrent callers join the durable ID's existing attempt, including its backoff.
    pub(crate) fn schedule_retirements(
        &self,
        scope: &HistoryScope,
        epoch: LeaseEpoch,
        ids: Vec<String>,
    ) -> Vec<Attempt> {
        self.schedule_retirements_with_slot(scope, epoch, ids, None)
    }

    pub(super) fn schedule_retirements_with_slot(
        &self,
        scope: &HistoryScope,
        epoch: LeaseEpoch,
        ids: Vec<String>,
        sweep_slot: Option<tokio::sync::OwnedSemaphorePermit>,
    ) -> Vec<Attempt> {
        let mut pending = Vec::new();
        let mut attempts = Vec::with_capacity(ids.len());
        for id in ids {
            let (attempt, work) = self.reserve_retirement(scope, epoch, id);
            attempts.push(attempt);
            pending.extend(work);
        }
        if !pending.is_empty() {
            let shutdown = self.inner.backup_shutdown.clone();
            let is_s3 = matches!(self.inner.blobs, BlobBackendDriver::S3(_));
            let _ = crate::backup::spawn_cleanup_task_if_open(&self.inner, async move {
                let run = async {
                    if let Some(slot) = sweep_slot {
                        for work in pending {
                            if shutdown.is_cancelled() {
                                return;
                            }
                            let store = work.store.clone();
                            if work.sweep_attempt().await {
                                store.wake_gc_retries();
                            }
                        }
                        drop(slot);
                    } else {
                        run(pending, shutdown.clone()).await;
                    }
                };
                if is_s3 {
                    let s = shutdown.clone();
                    tokio::select! {
                        biased;
                        () = s.cancelled() => {},
                        () = run => {},
                    }
                } else {
                    run.await;
                }
            });
        }
        attempts
    }

    pub(super) fn reserve_retirement(
        &self,
        scope: &HistoryScope,
        epoch: LeaseEpoch,
        id: String,
    ) -> (Attempt, Option<Work>) {
        let mut running = self
            .inner
            .retirement_workers
            .running
            .lock()
            .expect("retirement workers");
        let key = (scope.clone(), epoch, id);
        if let Some(attempt) = running.get(&key) {
            return (attempt.clone(), None);
        }
        let (outcome, attempt) = watch::channel(None);
        running.insert(key.clone(), attempt.clone());
        (
            attempt,
            Some(Work {
                store: self.clone(),
                key,
                outcome,
            }),
        )
    }

    #[cfg(feature = "test-support")]
    pub async fn hold_sqlite_reader_for_test(&self) -> impl Drop {
        let crate::runtime::SqlDriverState::Sqlite { read_pool, .. } = &self.inner.sql else {
            panic!("expected SQLite");
        };
        read_pool.acquire().await.expect("reserve SQLite reader")
    }

    #[cfg(feature = "test-support")]
    pub fn storage_cleanup_idle_for_test(&self) -> bool {
        self.inner
            .backup_cleanups
            .lock()
            .expect("storage cleanup tasks")
            .iter()
            .all(tokio::task::JoinHandle::is_finished)
    }

    #[cfg(feature = "test-support")]
    pub fn active_retirement_workers_for_test(&self) -> usize {
        self.inner
            .retirement_workers
            .running
            .lock()
            .expect("retirement workers")
            .len()
    }
}

impl Work {
    async fn attempt(&self) -> Result<(), PortError> {
        let (scope, epoch, id) = &self.key;
        match self
            .store
            .drive_retirement_to_completion(scope, *epoch, id)
            .await
        {
            Err(PortError::Domain(DomainError::ResourceNotFound)) => Ok(()),
            // Shared SQL boundaries cannot promise replay of arbitrary
            // commands. These workers have sealed targets and a durable ID.
            Err(error) if is_transient_not_committed(&error) => {
                let failure = match &error {
                    PortError::DeadlineExceeded(failure) | PortError::Unavailable(failure) => {
                        failure
                    }
                    _ => unreachable!(),
                };
                let retry = OperationalFailure::new(
                    failure.diagnostic_ref(),
                    failure.effect(),
                    RetryAdvice::RetrySameCommand,
                    true,
                )
                .expect("retirement retries use a durable ID");
                Err(if matches!(error, PortError::DeadlineExceeded(_)) {
                    PortError::DeadlineExceeded(retry)
                } else {
                    PortError::Unavailable(retry)
                })
            }
            result => result,
        }
    }

    pub(super) async fn retry_if_due(self) -> Result<Option<Duration>, PortError> {
        // The first attempt may have postponed or finished this ID after the scan.
        let (scope, _, id) = &self.key;
        let wait = self.store.gc_retry_wait(&scope.space_id, id).await?;
        if wait == Some(Duration::ZERO) {
            return Ok(self
                .sweep_attempt()
                .await
                .then_some(Duration::from_millis(250)));
        }
        let result = wait.map_or(Ok(()), |delay| {
            Err(unavailable_retryable(
                "gc_retry_delayed",
                "retirement is waiting for its next attempt",
                delay,
            ))
        });
        let outcome = self.outcome.clone();
        drop(self);
        outcome.send_replace(Some(result));
        Ok(wait)
    }

    pub(super) async fn sweep_attempt(self) -> bool {
        let result = self.attempt().await;
        let (scope, epoch, id) = &self.key;
        let mut retry = false;
        if let Err(error) = &result {
            let delay = retry_after(error);
            retry = delay.is_some();
            if !retry {
                tracing::warn!(?error, space = %scope.space_id.as_str(), retirement = id, "durable retirement stopped");
            }
            if !matches!(
                error,
                PortError::Domain(notarium_core::DomainError::ValidationFailed { diagnostic })
                    if diagnostic.reason == notarium_core::error::ValidationReason::InvalidAuthority
            ) && let Err(update) = self.store.defer_gc_retry(scope, *epoch, id, delay).await
            {
                tracing::warn!(?update, "could not update the GC retry schedule");
                retry = true;
            }
        }
        let outcome = self.outcome.clone();
        drop(self);
        outcome.send_replace(Some(result));
        retry
    }
}

async fn run(mut pending: Vec<Work>, shutdown: notarium_core::ports::Cancellation) {
    let mut backoff = Duration::from_millis(25);
    while !pending.is_empty() && !shutdown.is_cancelled() {
        let mut retry = Vec::new();
        let mut delay = backoff;
        for work in pending {
            if shutdown.is_cancelled() {
                return;
            }
            let (scope, _, id) = &work.key;
            let result = work.attempt().await;
            if shutdown.is_cancelled() {
                return;
            }
            if let Some(minimum) = result.as_ref().err().and_then(retry_after) {
                delay = delay.max(minimum);
                work.outcome.send_replace(Some(result));
                retry.push(work);
            } else {
                if let Err(error) = &result {
                    tracing::warn!(?error, space = %scope.space_id.as_str(), retirement = id, "durable retirement stopped");
                }
                // Release the durable ID before a subscriber can explicitly retry.
                let outcome = work.outcome.clone();
                drop(work);
                outcome.send_replace(Some(result));
            }
        }
        pending = retry;
        if !pending.is_empty() {
            tokio::select! {
                biased;
                () = shutdown.cancelled() => return,
                () = tokio::time::sleep(delay) => {}
            }
            backoff = (backoff * 2).min(Duration::from_secs(5));
        }
    }
}

#[cfg(all(test, feature = "test-support"))]
#[tokio::test]
async fn dropped_publications_share_gc_capacity_and_retry_failed_markers() {
    use super::gc::MAX_GC_RETIREMENTS;
    use super::s3::{ReqwestS3Transport, S3RawRequest, S3RawResponse, admin_ensure_bucket};
    use crate::{CanonicalRuntime, CreateSpaceSpec, S3BucketModePolicy, support};
    use notarium_core::auth::SpaceKind;

    #[derive(Debug)]
    struct MarkerFault {
        origin: ReqwestS3Transport,
        blocked: AtomicBool,
    }

    impl S3Transport for MarkerFault {
        fn send<'a>(
            &'a self,
            request: S3RawRequest,
        ) -> futures_util::future::BoxFuture<'a, Result<S3RawResponse, PortError>> {
            if self.blocked.load(Ordering::Acquire)
                && request.method == reqwest::Method::PUT
                && TerminalMarkerMeta::is_terminal_marker(&request.body)
            {
                return Box::pin(async {
                    Ok(S3RawResponse {
                        status: 503,
                        headers: Default::default(),
                        body: Default::default(),
                    })
                });
            }
            self.origin.send(request)
        }
    }

    let fixtures = support::StorageTestFixtures::load_required();
    let schema = fixtures.fresh_pg_schema();
    let s3 = fixtures.s3_config(
        fixtures.fresh_s3_bucket("drop-retry"),
        S3BucketModePolicy::ExplicitNeverVersioned,
    );
    admin_ensure_bucket(&s3, None).await.unwrap();
    let fault = Arc::new(MarkerFault {
        origin: ReqwestS3Transport::new(&s3).unwrap(),
        blocked: AtomicBool::new(false),
    });
    let config = fixtures.pg_s3_config(support::sample_installation_id(76), &schema, s3);
    let (store, runtime) = CanonicalRuntime::open_with_s3_transport(config, Some(fault.clone()))
        .await
        .unwrap();
    let epoch = LeaseEpoch::new(1).unwrap();
    let scope = store
        .create_space(CreateSpaceSpec {
            space_id: support::sample_space_id(76),
            incarnation: support::sample_incarnation(76),
            root_folder_id: support::sample_folder_id(76),
            slug: "drop-retry".into(),
            kind: SpaceKind::Personal,
            owner: support::sample_principal_id(76),
            active_epoch: epoch,
            initial_last_seq: SpaceSeq::ZERO,
            created_at: None,
        })
        .await
        .unwrap()
        .scope;
    let mut tickets = Vec::new();
    for i in 0..=32u8 {
        let prepared = store.prepare_blob(&[i]).unwrap();
        let ticket = store.stage_blob(&scope, epoch, &prepared).await.unwrap();
        assert!(ticket.discard_armed_for_test());
        tickets.push(ticket);
    }
    let live = tickets.pop().unwrap();
    fault.blocked.store(true, Ordering::Release);
    drop(tickets);
    // On the current-thread runtime no worker has polled yet.
    assert_eq!(
        store.active_retirement_workers_for_test(),
        MAX_GC_RETIREMENTS
    );
    assert_eq!(store.inner.gc_retirements.available_permits(), 0);
    let count = async |sql: &str| {
        store
            .execute_diagnostic_read_sql_for_test(None, sql)
            .await
            .unwrap()
    };
    tokio::time::timeout(Duration::from_secs(15), async {
        while count("SELECT COUNT(*) FROM blob_gc_retries WHERE backoff_ms > 250").await != 32 {
            assert!(store.active_retirement_workers_for_test() <= MAX_GC_RETIREMENTS);
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(
            count("SELECT COUNT(*) FROM blob_publications WHERE state='staging'").await,
            1
        );
        fault.blocked.store(false, Ordering::Release);
        while count("SELECT COUNT(*) FROM blob_retirements WHERE status='completed'").await != 32 {
            assert!(store.active_retirement_workers_for_test() <= MAX_GC_RETIREMENTS);
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        drop(live);
        while !store.storage_cleanup_idle_for_test() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("all discarded uploads must drain without a new sweep or lease change");
    assert_eq!(count("SELECT COUNT(*) FROM blob_gc_retries").await, 0);
    assert_eq!(
        count("SELECT COUNT(*) FROM blob_retirements WHERE status='completed'").await,
        33
    );
    assert_eq!(
        store.inner.gc_retirements.available_permits(),
        MAX_GC_RETIREMENTS
    );
    runtime.shutdown().await.unwrap();
    fixtures.drop_pg_schema(&schema).await;
}
