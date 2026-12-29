pub(crate) mod disclosure;
mod lease;
pub(crate) mod taint;

use std::{
    sync::{
        Arc, OnceLock,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use crate::dialect::postgres::{StorePgConnection, StorePgPool};
use cap_fs_ext::MetadataExt;
use notarium_core::{
    DomainError,
    auth::{Space, SpaceKind, SpaceLifecycle},
    epoch::DatabaseWitness,
    error::{PortError, ValidationReason},
    ids::{
        AgentRunId, ContentDigest, FolderId, HistoryIncarnation, InstallationId, LeaseEpoch,
        NoteId, PrincipalId, RevisionId, SpaceId, SpaceSeq,
    },
    model::{FolderRef, HistoryScope, Lifecycle, PathTarget},
    ports::CallBudget,
    value::Timestamp,
};
use notarium_syntax::ability::{
    FolderName, is_reserved_folder, project_slug_key, validate_project_display_name,
};
use sqlx::{Connection, Row, SqlitePool};
use tokio::sync::Mutex;

use crate::{
    blobs::{BlobBackendDriver, s3::S3Transport},
    changes::{BroadcastHub, BroadcastSignal, DEFAULT_BROADCAST_CAPACITY},
    codec::{
        FolderRevisionMetadata, RevisionMetadataEnvelope, RevisionMetadataPayload,
        cancelled_not_committed, deadline_not_committed, decode_timestamp_parts,
        encode_timestamp_parts, i64_to_space_seq, internal_not_committed, lifecycle_to_db,
        new_prefixed_hex_id, new_revision_id, normalize_slug_key, now_utc_timestamp,
        unavailable_retryable,
    },
    config::{BlobBackendConfig, CanonicalConfig, SqlBackendConfig},
    dialect::{
        DataRootOwnerLock, postgres::open_and_bootstrap_postgres, sqlite::open_and_bootstrap_sqlite,
    },
    sql_exec::{BackendConn, PgTransactionLease, WriteTransaction},
    wal::{SqliteWalCoordinator, WalTelemetrySnapshot},
    writer::WriteCoordinator,
};

// Ordinary source snapshots are bounded below 250 ms in both storage profiles.
pub(crate) const PG_READ_SNAPSHOT_LIMIT: Duration = Duration::from_millis(240);

tokio::task_local! {
    // Scoped to import preparation, never to the writer or ZIP producer.
    pub(crate) static IMPORT_BLOCKING: Arc<tokio::sync::Semaphore>;
}

/// Acquire under the preparation deadline and move the permit into the
/// blocking closure. Interactive callers do not share the archive pool.
pub(crate) async fn import_blocking_permit()
-> Result<Option<tokio::sync::OwnedSemaphorePermit>, PortError> {
    let Ok(pool) = IMPORT_BLOCKING.try_with(Arc::clone) else {
        return Ok(None);
    };
    pool.acquire_owned()
        .await
        .map(Some)
        .map_err(|err| internal_not_committed("archive_blocking_pool_closed", err.to_string()))
}

// An arbitrarily long caller budget still permits admission. Keep representable
// instants and leave room for Tokio's millisecond timer rounding.
pub(crate) fn deadline_after(
    now: tokio::time::Instant,
    duration: Duration,
) -> tokio::time::Instant {
    now.checked_add(duration)
        .filter(|at| at.checked_add(Duration::from_millis(1)).is_some())
        .unwrap_or_else(|| tokio::time::sleep(duration).deadline())
}

pub(crate) fn check_restore_remaining(
    budget: (&notarium_core::ports::Cancellation, tokio::time::Instant),
    op: &'static str,
) -> Result<Duration, PortError> {
    let (cancel, ends) = budget;
    if cancel.is_cancelled() {
        return Err(crate::codec::cancelled_not_committed(
            op,
            "restore bootstrap cancelled",
        ));
    }
    let remaining = ends.saturating_duration_since(tokio::time::Instant::now());
    if remaining.is_zero() {
        return Err(crate::codec::deadline_not_committed(
            op,
            "restore bootstrap deadline exceeded",
        ));
    }
    Ok(remaining)
}

pub(crate) async fn bounded_restore_step<
    T,
    F: std::future::Future<Output = Result<T, PortError>>,
>(
    restore_ctx: Option<(&notarium_core::ports::Cancellation, tokio::time::Instant)>,
    op: &'static str,
    effect: notarium_core::error::CommitEffect,
    fut: F,
) -> Result<T, PortError> {
    let Some((cancel, ends)) = restore_ctx else {
        return fut.await;
    };
    check_restore_remaining((cancel, ends), op)?;
    tokio::select! {
        biased;
        () = cancel.cancelled() => Err(crate::codec::cancelled_with_effect(
            op,
            "restore bootstrap cancelled",
            effect,
        )),
        () = tokio::time::sleep_until(ends) => Err(crate::codec::deadline_with_effect(
            op,
            "restore bootstrap deadline exceeded",
            effect,
        )),
        res = fut => res,
    }
}

/// Both database clocks truncate to milliseconds. Starting before the sample
/// round trip gives a conservative local cutoff for a subsequent synchronous effect.
pub(crate) fn database_expiry_deadline(
    sampled_at: tokio::time::Instant,
    now_ms: i64,
    expires_ms: i64,
) -> tokio::time::Instant {
    let millis = if expires_ms > now_ms {
        expires_ms.abs_diff(now_ms).saturating_sub(1)
    } else {
        0
    };
    deadline_after(sampled_at, Duration::from_millis(millis))
}

fn pg_read_caller_deadline(
    pool: &StorePgPool,
    budget: Option<&CallBudget>,
) -> Result<tokio::time::Instant, PortError> {
    if budget.is_some_and(|b| b.cancellation.is_cancelled()) {
        return Err(cancelled_not_committed(
            "pg_read_cancelled_pre_acquire",
            "PostgreSQL read cancelled before pool acquire",
        ));
    }
    let remaining = budget
        .map(|b| b.remaining)
        .unwrap_or_else(|| pool.acquire_timeout());
    if remaining.is_zero() {
        return Err(deadline_not_committed(
            "pg_read_zero_budget",
            "PostgreSQL read call budget expired",
        ));
    }
    Ok(deadline_after(tokio::time::Instant::now(), remaining))
}

pub(crate) fn pg_read_error(stage: &'static str, error: sqlx::Error) -> PortError {
    if error
        .as_database_error()
        .and_then(|db| db.try_downcast_ref::<sqlx::postgres::PgDatabaseError>())
        .is_some_and(|db| db.code() == "57014")
    {
        return deadline_not_committed(stage, "PostgreSQL read statement was canceled");
    }
    crate::codec::sql_not_committed(stage, error)
}

async fn pg_read_cancelled(budget: Option<&CallBudget>) -> PortError {
    match budget {
        Some(budget) => budget.cancellation.cancelled().await,
        None => std::future::pending().await,
    }
    cancelled_not_committed("pg_read_cancelled", "PostgreSQL read cancelled")
}

#[cfg(feature = "test-support")]
use crate::blobs::{
    BlobOwnerKind, BlobReferenceClaim, activate_and_bind_blob_ref_tx, release_owner_blob_refs_tx,
};
#[cfg(feature = "test-support")]
use crate::writer::CommandIdentitySpec;
use crate::writer::{BatchEventDraft, ItemCommitArtifacts, PreparedWriteIntent};
#[cfg(feature = "test-support")]
use notarium_core::{ids::RequestId, ports::Cancellation};

#[cfg(feature = "test-support")]
pub(crate) struct VisibilityCommitPause {
    committed: tokio::sync::oneshot::Sender<()>,
    resume: tokio::sync::oneshot::Receiver<()>,
}

/// Opaque filesystem identity `(device, inode)` for matching a local data root
/// against a co-located archive scratch/object directory.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub struct DirectoryIdentity {
    dev: u64,
    ino: u64,
}

impl DirectoryIdentity {
    pub fn for_path(path: &std::path::Path) -> Result<Self, PortError> {
        let meta = cap_std::fs::Dir::open_ambient_dir(path, cap_std::ambient_authority())
            .and_then(|dir| dir.dir_metadata())
            .map_err(|err| internal_not_committed("directory_identity", err.to_string()))?;
        Ok(Self {
            dev: meta.dev(),
            ino: meta.ino(),
        })
    }
}

#[allow(clippy::large_enum_variant)]
pub(crate) enum SqlDriverState {
    Sqlite {
        root_identity: DirectoryIdentity,
        writer: Arc<Mutex<Option<sqlx::SqliteConnection>>>,
        disclosures: disclosure::DisclosureLocks,
        fast_read_pool: crate::sqlite_fast::SqliteFastReadPool,
        read_pool: SqlitePool,
    },
    Postgres {
        pool: StorePgPool,
        fast_read_conn: std::sync::Mutex<Option<StorePgConnection>>,
        can_cache_fast_conn: bool,
        statement_timeout: Duration,
        hold_for_share_sem: Arc<tokio::sync::Semaphore>,
    },
}

pub(crate) struct CanonicalInner {
    pub config: CanonicalConfig,
    pub witness: DatabaseWitness,
    pub sql: SqlDriverState,
    pub blobs: BlobBackendDriver,
    writer_leases: std::sync::Mutex<WriterLeaseState>,
    #[cfg(feature = "test-support")]
    pending_writer_waiters: std::sync::atomic::AtomicUsize,
    pub chat_run_generation: String,
    pub writer_coord: OnceLock<Arc<WriteCoordinator>>,
    pub wal_coord: OnceLock<Arc<SqliteWalCoordinator>>,
    #[cfg(feature = "test-support")]
    pub(crate) projection_read_metrics: crate::projection_read::ProjectionReadMetrics,
    pub broadcast_hub: BroadcastHub,
    pub live_visibility: crate::projection_fence::LiveLifecycleFence,
    #[cfg(feature = "test-support")]
    visibility_commit_pause: std::sync::Mutex<Option<VisibilityCommitPause>>,
    pub board_provider: std::sync::RwLock<Option<crate::domain::BoardProviderBinding>>,
    pub collab_interceptor: OnceLock<Arc<dyn notarium_core::ports::LiveCollabInterceptor>>,
    pub room_fences: Arc<crate::domain::RoomFenceTable>,
    pub job_reads: crate::peers::JobReadRegistry,
    #[cfg(feature = "test-support")]
    pub export_descriptor_bytes_read: std::sync::atomic::AtomicU64,
    #[cfg(feature = "test-support")]
    pub export_policy_bytes_read: std::sync::atomic::AtomicU64,
    #[cfg(feature = "test-support")]
    pub export_selection_reads: std::sync::atomic::AtomicU64,
    pub backup_shutdown: notarium_core::ports::Cancellation,
    pub backup_executor: tokio::runtime::Handle,
    pub backup_local_holds:
        std::sync::Mutex<std::collections::HashSet<notarium_core::ids::BackupId>>,
    pub backup_spool_override: std::sync::Mutex<Option<std::path::PathBuf>>,
    lease_recoveries: std::sync::Mutex<
        std::collections::HashMap<(HistoryScope, LeaseEpoch), lease::RecoveryWaiters>,
    >,
    pub gc_retirements: Arc<tokio::sync::Semaphore>,
    pub reused_publications: Arc<crate::blobs::ReusedPublications>,
    pub retirement_workers: crate::blobs::retirement_worker::RetirementWorkers,
    pub backup_cleanups: std::sync::Mutex<Vec<tokio::task::JoinHandle<()>>>,
    pub backup_cleanups_closed: AtomicBool,
    pub backup_hold_workers: Arc<tokio::sync::RwLock<()>>,
    pub last_backup_memory_stats:
        std::sync::Mutex<Option<crate::backup::BackupExporterMemoryStats>>,
    #[cfg(feature = "test-support")]
    pub backup_step_delay_us: std::sync::atomic::AtomicU64,
    #[cfg(feature = "test-support")]
    pub max_anc256_spine_rows_override: std::sync::atomic::AtomicI64,
    #[cfg(feature = "test-support")]
    pub downward_compaction_fallback_hits: Arc<std::sync::atomic::AtomicU64>,
    /// Seqlock-style SQLite writer commit generation: even when idle, odd while
    /// a SQLite `COMMIT` is in flight (or a cancelled `sqlx` commit is draining).
    pub sqlite_writer_commit_gen: std::sync::atomic::AtomicU64,
    /// Seqlock-style SQLite commit generation covering mutations that can alter
    /// authorization, ancestry, note lifecycle, or room leases (not bumped by
    /// pure unsequenced room WAL appends).
    pub sqlite_auth_commit_gen: std::sync::atomic::AtomicU64,
    /// Set when a direct SQLite write future is dropped mid-commit, leaving
    /// `sqlite_writer_commit_gen` odd until the next writer lock holder drains
    /// the `sqlx::SqliteConnection` worker FIFO.
    pub sqlite_commit_drain_needed: AtomicBool,
    /// Set alongside `sqlite_commit_drain_needed` when the cancelled commit
    /// also advanced `sqlite_auth_commit_gen`.
    pub sqlite_auth_commit_drain_needed: AtomicBool,
    pub shutting_down: AtomicBool,
    pub local_cas_op_gate: Arc<tokio::sync::RwLock<bool>>,
    pub owner_locks: Mutex<Vec<DataRootOwnerLock>>,
}

/// RAII seqlock guard around every SQLite `COMMIT`.
///
/// Advances `sqlite_writer_commit_gen` (and `sqlite_auth_commit_gen` unless
/// created with `begin_wal_only`) from even to odd strictly BEFORE issuing
/// `COMMIT` and from odd to even strictly AFTER `COMMIT` returns. If dropped
/// before `finish()` (for example, when a caller cancels a direct
/// `with_write_tx` future mid-commit), leaves the counters odd and flags
/// drain state so readers bypass generation caches until the next writer lock
/// holder drains the connection worker FIFO.
pub(crate) struct SqliteCommitSeqGuard<'a> {
    inner: &'a CanonicalInner,
    advance_auth: bool,
    finished: bool,
}

impl<'a> SqliteCommitSeqGuard<'a> {
    pub(crate) fn begin(inner: &'a CanonicalInner) -> Self {
        let prev = inner
            .sqlite_writer_commit_gen
            .fetch_add(1, Ordering::AcqRel);
        debug_assert_eq!(prev & 1, 0, "nested SQLite commit seqlock");
        let auth_prev = inner.sqlite_auth_commit_gen.fetch_add(1, Ordering::AcqRel);
        debug_assert_eq!(auth_prev & 1, 0, "nested SQLite auth commit seqlock");
        Self {
            inner,
            advance_auth: true,
            finished: false,
        }
    }

    pub(crate) fn begin_wal_only(inner: &'a CanonicalInner) -> Self {
        let prev = inner
            .sqlite_writer_commit_gen
            .fetch_add(1, Ordering::AcqRel);
        debug_assert_eq!(prev & 1, 0, "nested SQLite commit seqlock");
        Self {
            inner,
            advance_auth: false,
            finished: false,
        }
    }

    pub(crate) fn finish(mut self) {
        self.finished = true;
        if self.advance_auth {
            let auth_prev = self
                .inner
                .sqlite_auth_commit_gen
                .fetch_add(1, Ordering::Release);
            debug_assert_eq!(auth_prev & 1, 1, "unbalanced SQLite auth commit seqlock");
        }
        let prev = self
            .inner
            .sqlite_writer_commit_gen
            .fetch_add(1, Ordering::Release);
        debug_assert_eq!(prev & 1, 1, "unbalanced SQLite commit seqlock");
    }
}

struct WriterLeaseState {
    granted: std::collections::HashMap<SpaceId, LeaseEpoch>,
    revoked_through: std::collections::HashMap<SpaceId, LeaseEpoch>,
    pending: std::collections::HashMap<SpaceId, Vec<(u64, LeaseEpoch)>>,
    pending_notify: Arc<tokio::sync::Notify>,
    next_pending_id: u64,
}

impl Default for WriterLeaseState {
    fn default() -> Self {
        Self {
            granted: std::collections::HashMap::new(),
            revoked_through: std::collections::HashMap::new(),
            pending: std::collections::HashMap::new(),
            pending_notify: Arc::new(tokio::sync::Notify::new()),
            next_pending_id: 0,
        }
    }
}

impl WriterLeaseState {
    fn begin_pending(
        &mut self,
        space: &SpaceId,
        epoch: LeaseEpoch,
    ) -> (u64, Arc<tokio::sync::Notify>) {
        let notify = Arc::clone(&self.pending_notify);
        self.next_pending_id = self.next_pending_id.wrapping_add(1);
        let token = self.next_pending_id;
        if !self
            .revoked_through
            .get(space)
            .is_some_and(|revoked| epoch <= *revoked)
        {
            self.pending
                .entry(space.clone())
                .or_default()
                .push((token, epoch));
        }
        (token, notify)
    }

    fn grant_pending(&mut self, space: &SpaceId, epoch: LeaseEpoch, token: u64) {
        if !self
            .revoked_through
            .get(space)
            .is_some_and(|revoked| epoch <= *revoked)
        {
            self.granted
                .entry(space.clone())
                .and_modify(|current| *current = (*current).max(epoch))
                .or_insert(epoch);
        }
        self.remove_pending_token(space, token);
    }

    fn remove_pending_token(&mut self, space: &SpaceId, token: u64) {
        if let Some(entries) = self.pending.get_mut(space) {
            entries.retain(|(t, _)| *t != token);
            if entries.is_empty() {
                self.pending.remove(space);
            }
        }
    }

    fn revoke(&mut self, space: &SpaceId, epoch: LeaseEpoch) -> Arc<tokio::sync::Notify> {
        self.revoked_through
            .entry(space.clone())
            .and_modify(|current| *current = (*current).max(epoch))
            .or_insert(epoch);
        if self
            .granted
            .get(space)
            .is_some_and(|current| *current <= epoch)
        {
            self.granted.remove(space);
        }
        if let Some(entries) = self.pending.get_mut(space) {
            entries.retain(|(_, ep)| *ep > epoch);
            if entries.is_empty() {
                self.pending.remove(space);
            }
        }
        Arc::clone(&self.pending_notify)
    }

    fn classify(&self, space: &SpaceId, db_epoch: LeaseEpoch) -> WriterReadGuard {
        match self.granted.get(space).copied() {
            Some(local) if local == db_epoch => WriterReadGuard::Owned,
            Some(local) if local > db_epoch => WriterReadGuard::StaleSnapshot,
            _ => {
                let revoked = self.revoked_through.get(space).copied();
                if self.pending.get(space).is_some_and(|entries| {
                    entries
                        .iter()
                        .any(|(_, ep)| *ep >= db_epoch && !revoked.is_some_and(|r| *ep <= r))
                }) {
                    WriterReadGuard::PendingLocalGrant(Arc::clone(&self.pending_notify))
                } else {
                    WriterReadGuard::NotOwner
                }
            }
        }
    }
}

pub(crate) struct PendingWriterEpochGuard {
    inner: Arc<CanonicalInner>,
    space: SpaceId,
    epoch: LeaseEpoch,
    token: u64,
    notify: Arc<tokio::sync::Notify>,
    finished: bool,
}

impl PendingWriterEpochGuard {
    pub(crate) fn grant_and_finish(mut self) {
        self.finished = true;
        {
            let mut state = self.inner.writer_leases.lock().expect("writer leases");
            if matches!(&self.inner.sql, SqlDriverState::Postgres { .. }) {
                state.grant_pending(&self.space, self.epoch, self.token);
            } else {
                state.remove_pending_token(&self.space, self.token);
            }
        }
        self.notify.notify_waiters();
    }
}

impl Drop for PendingWriterEpochGuard {
    fn drop(&mut self) {
        if self.finished {
            return;
        }
        {
            let mut state = self.inner.writer_leases.lock().expect("writer leases");
            state.remove_pending_token(&self.space, self.token);
        }
        self.notify.notify_waiters();
    }
}

#[cfg(feature = "test-support")]
pub(crate) struct PendingWriterWaiterGuard<'a> {
    inner: &'a CanonicalInner,
}

#[cfg(feature = "test-support")]
impl Drop for PendingWriterWaiterGuard<'_> {
    fn drop(&mut self) {
        self.inner
            .pending_writer_waiters
            .fetch_sub(1, Ordering::AcqRel);
    }
}

#[derive(Debug, Clone)]
pub(crate) enum WriterReadGuard {
    Owned,
    NotOwner,
    StaleSnapshot,
    PendingLocalGrant(Arc<tokio::sync::Notify>),
}

impl Drop for SqliteCommitSeqGuard<'_> {
    fn drop(&mut self) {
        if !self.finished {
            if self.advance_auth {
                self.inner
                    .sqlite_auth_commit_drain_needed
                    .store(true, Ordering::Release);
            }
            self.inner
                .sqlite_commit_drain_needed
                .store(true, Ordering::Release);
        }
    }
}

impl CanonicalInner {
    /// If an earlier direct SQLite write future was cancelled mid-commit, drain
    /// the `sqlx-sqlite` connection worker FIFO before the next write and
    /// restore `sqlite_writer_commit_gen` (and `sqlite_auth_commit_gen` if
    /// needed) from odd back to even.
    pub(crate) async fn drain_pending_sqlite_commit_if_needed(
        &self,
        conn: &mut sqlx::SqliteConnection,
    ) -> Result<(), PortError> {
        if !self.sqlite_commit_drain_needed.load(Ordering::Acquire) {
            return Ok(());
        }
        sqlx::query("SELECT 1").execute(conn).await.map_err(|err| {
            unavailable_retryable(
                "sqlite_writer_commit_drain",
                err.to_string(),
                Duration::from_millis(50),
            )
        })?;
        if self
            .sqlite_auth_commit_drain_needed
            .swap(false, Ordering::AcqRel)
        {
            let auth_prev = self.sqlite_auth_commit_gen.fetch_add(1, Ordering::Release);
            debug_assert_eq!(
                auth_prev & 1,
                1,
                "unbalanced SQLite auth commit seqlock drain"
            );
        }
        if self
            .sqlite_commit_drain_needed
            .swap(false, Ordering::AcqRel)
        {
            let prev = self
                .sqlite_writer_commit_gen
                .fetch_add(1, Ordering::Release);
            debug_assert_eq!(prev & 1, 1, "unbalanced SQLite commit seqlock drain");
        }
        Ok(())
    }

    /// Registers an in-flight local PostgreSQL writer-lease commit before
    /// `tx.commit()` so concurrent reads observing `spaces.active_epoch == epoch`
    /// wait for the local grant instead of misclassifying it as `NotOwner`.
    /// PostgreSQL write authority is granted exclusively via the returned guard.
    pub(crate) fn begin_pending_writer_epoch(
        self: &Arc<Self>,
        space: &SpaceId,
        epoch: LeaseEpoch,
    ) -> PendingWriterEpochGuard {
        let (token, notify) = {
            let mut state = self.writer_leases.lock().expect("writer leases");
            if matches!(&self.sql, SqlDriverState::Postgres { .. }) {
                state.begin_pending(space, epoch)
            } else {
                (0, Arc::clone(&state.pending_notify))
            }
        };
        PendingWriterEpochGuard {
            inner: Arc::clone(self),
            space: space.clone(),
            epoch,
            token,
            notify,
            finished: false,
        }
    }

    pub(crate) fn writer_epoch(&self, space: &SpaceId) -> Result<LeaseEpoch, PortError> {
        self.writer_leases
            .lock()
            .expect("writer leases")
            .granted
            .get(space)
            .copied()
            .ok_or_else(|| DomainError::validation(ValidationReason::InvalidAuthority).into())
    }

    pub(crate) fn revoke_writer_epoch(&self, space: &SpaceId, epoch: LeaseEpoch) {
        let notify = self
            .writer_leases
            .lock()
            .expect("writer leases")
            .revoke(space, epoch);
        notify.notify_waiters();
    }

    pub(crate) fn check_writer_epoch(
        &self,
        space: &SpaceId,
        epoch: LeaseEpoch,
    ) -> Result<(), PortError> {
        if matches!(&self.sql, SqlDriverState::Postgres { .. })
            && self.writer_epoch(space)? != epoch
        {
            return Err(DomainError::validation(ValidationReason::InvalidAuthority).into());
        }
        Ok(())
    }

    pub(crate) fn classify_writer_epoch_for_read(
        &self,
        space: &SpaceId,
        db_epoch: LeaseEpoch,
    ) -> WriterReadGuard {
        if !matches!(&self.sql, SqlDriverState::Postgres { .. }) {
            return WriterReadGuard::Owned;
        }
        self.writer_leases
            .lock()
            .expect("writer leases")
            .classify(space, db_epoch)
    }

    #[cfg(feature = "test-support")]
    pub(crate) fn track_pending_writer_waiter(&self) -> PendingWriterWaiterGuard<'_> {
        self.pending_writer_waiters.fetch_add(1, Ordering::AcqRel);
        PendingWriterWaiterGuard { inner: self }
    }

    pub(crate) fn yield_pg_writer(&self) -> Option<crate::dialect::postgres::WriterSlotWait<'_>> {
        match &self.sql {
            SqlDriverState::Postgres { pool, .. } => Some(pool.yield_writer()),
            SqlDriverState::Sqlite { .. } => None,
        }
    }

    pub(crate) async fn writer_safe_point(
        &self,
    ) -> Result<crate::writer::WriterSafePointGuard, PortError> {
        let _waiting = self.yield_pg_writer();
        Ok(self.writer()?.acquire_safe_point().await)
    }

    pub(crate) fn writer(&self) -> Result<&Arc<WriteCoordinator>, PortError> {
        self.writer_coord.get().ok_or_else(|| {
            internal_not_committed(
                "writer_not_initialized",
                "WriteCoordinator was not initialized",
            )
        })
    }
}

/// Cloneable canonical storage facade. Never exposes raw SQL pools or connections.
#[derive(Clone)]
pub struct CanonicalStore {
    pub(crate) inner: Arc<CanonicalInner>,
}

impl std::fmt::Debug for CanonicalStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CanonicalStore")
            .field("installation_id", &self.inner.config.installation_id)
            .finish_non_exhaustive()
    }
}

/// Lifecycle owner handle for draining and shutting down canonical storage cleanly.
pub struct CanonicalRuntime {
    inner: Arc<CanonicalInner>,
}

enum ShutdownMode {
    Drain,
    Bounded(Duration),
    TruncateSqliteWal,
}

// Until recovery succeeds, the opener owns shutdown on both error and cancellation.
struct OpeningRuntime(Option<CanonicalRuntime>);

impl OpeningRuntime {
    fn stop(
        &mut self,
        mode: ShutdownMode,
    ) -> Option<tokio::task::JoinHandle<Result<(), PortError>>> {
        self.0.take().map(|rt| rt.start_shutdown(mode))
    }
}

impl Drop for OpeningRuntime {
    fn drop(&mut self) {
        // A dropped open cannot await cleanup. Keep DataRoot ownership until the
        // store executor drains the cancelled work and closes the connections.
        drop(self.stop(ShutdownMode::Drain));
    }
}

impl std::fmt::Debug for CanonicalRuntime {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CanonicalRuntime")
            .field("witness", &self.inner.witness)
            .finish_non_exhaustive()
    }
}

#[derive(Clone, Debug)]
pub struct CreateSpaceSpec {
    pub space_id: SpaceId,
    pub incarnation: HistoryIncarnation,
    pub root_folder_id: FolderId,
    pub slug: String,
    pub kind: SpaceKind,
    pub owner: PrincipalId,
    pub active_epoch: LeaseEpoch,
    pub initial_last_seq: SpaceSeq,
    pub created_at: Option<Timestamp>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SpaceRecord {
    pub space: Space,
    pub scope: HistoryScope,
    pub root_folder_id: FolderId,
    pub slug: String,
    pub owner: PrincipalId,
    pub active_epoch: LeaseEpoch,
    pub last_seq: SpaceSeq,
    pub created_at: Timestamp,
}

#[derive(Clone, Debug)]
pub struct CreateFolderSpec {
    pub scope: HistoryScope,
    pub active_epoch: LeaseEpoch,
    pub folder_id: FolderId,
    pub parent: Option<FolderId>,
    pub slug: String,
    pub display_name: String,
    pub is_project: bool,
    pub project_slug: Option<String>,
    pub actor: PrincipalId,
    pub timestamp: Option<Timestamp>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct StoredRevisionRecord {
    pub revision_id: RevisionId,
    pub space_seq: SpaceSeq,
    pub visibility_seq: SpaceSeq,
    pub content_digest: Option<ContentDigest>,
    pub metadata: RevisionMetadataEnvelope,
    pub actor_id: PrincipalId,
    pub agent_run_id: Option<AgentRunId>,
    pub restored_from_rev_id: Option<RevisionId>,
    pub created_at: Timestamp,
}

impl CanonicalRuntime {
    pub async fn open(config: CanonicalConfig) -> Result<(CanonicalStore, Self), PortError> {
        Self::open_with_s3_transport(config, None).await
    }

    pub async fn open_with_s3_transport(
        config: CanonicalConfig,
        custom_s3_transport: Option<Arc<dyn S3Transport>>,
    ) -> Result<(CanonicalStore, Self), PortError> {
        Self::open_internal(config, custom_s3_transport, None).await
    }

    /// Open a PostgreSQL canonical runtime against an unpublished restore
    /// target.
    ///
    /// Caller preconditions:
    /// - Must hold the exclusive PostgreSQL session advisory lock
    ///   (`CLOUD_RESTORE_LOCK`) so live writers and readers cannot open the
    ///   target database concurrently; this skips the shared-lock readiness
    ///   probe performed by [`Self::open`].
    /// - Supports only [`SqlBackendConfig::Postgres`] (local SQLite configs
    ///   fail with [`ValidationReason::ScopeMismatch`]).
    /// - Bounds every bootstrap and recovery phase by `budget` (remaining
    ///   wall-clock time and cancellation) and uses bounded teardown on open
    ///   failure so the caller's restore lock is never pinned indefinitely.
    pub async fn open_for_restore(
        config: CanonicalConfig,
        authority: &notarium_core::ports::ServiceAuthority,
        budget: &CallBudget,
    ) -> Result<(CanonicalStore, Self), PortError> {
        authority.require(notarium_core::ports::ServicePurpose::Restore)?;
        if !matches!(config.sql, SqlBackendConfig::Postgres { .. }) {
            return Err(DomainError::validation(ValidationReason::ScopeMismatch).into());
        }
        Box::pin(Self::open_internal(config, None, Some(budget))).await
    }

    async fn open_internal(
        config: CanonicalConfig,
        custom_s3_transport: Option<Arc<dyn S3Transport>>,
        restore_budget: Option<&CallBudget>,
    ) -> Result<(CanonicalStore, Self), PortError> {
        config.validate_storage_profile()?;
        config.validate_timer_intervals()?;
        let restore_ends =
            restore_budget.map(|b| deadline_after(tokio::time::Instant::now(), b.remaining));
        let restore_ctx = restore_budget
            .zip(restore_ends)
            .map(|(b, ends)| (&b.cancellation, ends));
        if let Some(ctx) = restore_ctx {
            check_restore_remaining(ctx, "restore_open")?;
        }
        let mut locks = Vec::new();
        match (&config.sql, &config.blobs) {
            (
                SqlBackendConfig::Sqlite { data_root, .. },
                BlobBackendConfig::Local {
                    data_root: blob_root,
                },
            ) => {
                // The restore marker is installed before moving v1/ into
                // place. Check again after taking the lock inside v1/ so an
                // intervening publication cannot expose only one component.
                let check_restore =
                    |root: &notarium_core::epoch::DataRoot| match std::fs::symlink_metadata(
                        root.restore_guard(),
                    ) {
                        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
                        _ => Err(DomainError::MigrationInProgress),
                    };
                check_restore(data_root)?;
                if blob_root != data_root {
                    check_restore(blob_root)?;
                }
                locks.push(DataRootOwnerLock::acquire(data_root)?);
                if blob_root != data_root {
                    locks.push(DataRootOwnerLock::acquire(blob_root)?);
                    check_restore(blob_root)?;
                }
                check_restore(data_root)?;
                // The pairing probe can open SQLite and its journal files before bootstrap.
                crate::dialect::sqlite::check_canonical_files(data_root).map_err(|error| {
                    internal_not_committed("sqlite_service_file", error.to_string())
                })?;
                let db_path = data_root.canonical();
                let sqlite_unbootstrapped = match std::fs::metadata(&db_path) {
                    Ok(meta) if meta.len() == 0 => true,
                    Ok(_) => crate::dialect::sqlite::open_rusqlite_readonly_connection(&db_path)
                        .ok()
                        .and_then(|ro| {
                            ro.query_row(
                                "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name NOT LIKE 'sqlite_%'",
                                [],
                                |row| row.get::<_, i64>(0),
                            )
                            .ok()
                        })
                        .is_some_and(|table_count| table_count == 0),
                    Err(err) if err.kind() == std::io::ErrorKind::NotFound => true,
                    Err(_) => false,
                };
                if sqlite_unbootstrapped
                    && crate::blobs::local::LocalBlobStore::has_existing_cas_state(blob_root)?
                {
                    return Err(internal_not_committed(
                        "local_cas_pairing_mismatch",
                        "refusing to bootstrap a fresh SQLite database against a populated local CAS",
                    ));
                }
            }
            (SqlBackendConfig::Postgres { .. }, BlobBackendConfig::S3(_)) => {}
            _ => {
                unreachable!("validated storage profile allows only LocalSqlite or CloudPostgresS3")
            }
        }

        let blobs = bounded_restore_step(
            restore_ctx,
            "restore_open_blobs",
            notarium_core::error::CommitEffect::NotCommitted,
            BlobBackendDriver::open_deferred_staging(&config.blobs, custom_s3_transport),
        )
        .await?;

        let (sql, witness, sqlite_pairing) = match &config.sql {
            SqlBackendConfig::Sqlite {
                data_root,
                read_pool_size,
                ..
            } => {
                let root_identity = DirectoryIdentity::for_path(data_root.root())?;
                let (writer, fast_readers, read_pool, bootstrap) =
                    open_and_bootstrap_sqlite(data_root, &config.installation_id, *read_pool_size)
                        .await?;
                let db_path = data_root.canonical();
                (
                    SqlDriverState::Sqlite {
                        root_identity,
                        disclosures: Default::default(),
                        writer: Arc::new(Mutex::new(Some(writer))),
                        fast_read_pool: crate::sqlite_fast::SqliteFastReadPool::new(
                            db_path,
                            fast_readers,
                        ),
                        read_pool,
                    },
                    bootstrap.witness,
                    Some((bootstrap.pairing, bootstrap.freshly_bootstrapped)),
                )
            }
            SqlBackendConfig::Postgres {
                connect,
                schema,
                pool_size,
                statement_timeout,
            } => {
                let (pool, witness, _validated_schema) = Box::pin(open_and_bootstrap_postgres(
                    connect,
                    schema,
                    &config.installation_id,
                    match &config.blobs {
                        BlobBackendConfig::S3(remote) => {
                            Some(crate::blobs::s3::namespace_fingerprint(remote)?)
                        }
                        BlobBackendConfig::Local { .. } => None,
                    },
                    *pool_size,
                    restore_ctx,
                ))
                .await?;
                (
                    SqlDriverState::Postgres {
                        pool,
                        fast_read_conn: std::sync::Mutex::new(None),
                        can_cache_fast_conn: *pool_size > 2,
                        statement_timeout: *statement_timeout,
                        hold_for_share_sem: Arc::new(tokio::sync::Semaphore::new(
                            ((*pool_size as usize) / 2).max(1),
                        )),
                    },
                    witness,
                    None,
                )
            }
        };

        let local_cas_op_gate = match &blobs {
            BlobBackendDriver::Local(local) => local.op_gate(),
            BlobBackendDriver::S3(_) => Arc::new(tokio::sync::RwLock::new(false)),
        };

        let inner = Arc::new(CanonicalInner {
            config,
            witness,
            sql,
            blobs,
            writer_leases: Default::default(),
            #[cfg(feature = "test-support")]
            pending_writer_waiters: std::sync::atomic::AtomicUsize::new(0),
            chat_run_generation: crate::codec::new_prefixed_hex_id("crg_")?,
            writer_coord: OnceLock::new(),
            wal_coord: OnceLock::new(),
            #[cfg(feature = "test-support")]
            projection_read_metrics: crate::projection_read::ProjectionReadMetrics::default(),
            broadcast_hub: BroadcastHub::new(DEFAULT_BROADCAST_CAPACITY),
            live_visibility: crate::projection_fence::LiveLifecycleFence::new()?,
            #[cfg(feature = "test-support")]
            visibility_commit_pause: Default::default(),
            board_provider: std::sync::RwLock::new(None),
            collab_interceptor: OnceLock::new(),
            room_fences: Arc::new(crate::domain::RoomFenceTable::default()),
            job_reads: crate::peers::JobReadRegistry::default(),
            #[cfg(feature = "test-support")]
            export_descriptor_bytes_read: Default::default(),
            #[cfg(feature = "test-support")]
            export_policy_bytes_read: Default::default(),
            #[cfg(feature = "test-support")]
            export_selection_reads: Default::default(),
            backup_shutdown: Default::default(),
            backup_executor: tokio::runtime::Handle::current(),
            backup_local_holds: Default::default(),
            backup_spool_override: std::sync::Mutex::new(None),
            lease_recoveries: Default::default(),
            gc_retirements: Arc::new(tokio::sync::Semaphore::new(
                crate::blobs::gc::MAX_GC_RETIREMENTS,
            )),
            reused_publications: Default::default(),
            retirement_workers: Default::default(),
            backup_cleanups: std::sync::Mutex::new(Vec::new()),
            backup_cleanups_closed: AtomicBool::new(false),
            backup_hold_workers: Arc::new(tokio::sync::RwLock::new(())),
            last_backup_memory_stats: std::sync::Mutex::new(None),
            #[cfg(feature = "test-support")]
            backup_step_delay_us: std::sync::atomic::AtomicU64::new(0),
            #[cfg(feature = "test-support")]
            max_anc256_spine_rows_override: std::sync::atomic::AtomicI64::new(0),
            #[cfg(feature = "test-support")]
            downward_compaction_fallback_hits: Arc::new(std::sync::atomic::AtomicU64::new(0)),
            sqlite_writer_commit_gen: std::sync::atomic::AtomicU64::new(0),
            sqlite_auth_commit_gen: std::sync::atomic::AtomicU64::new(0),
            sqlite_commit_drain_needed: AtomicBool::new(false),
            sqlite_auth_commit_drain_needed: AtomicBool::new(false),
            shutting_down: AtomicBool::new(false),
            local_cas_op_gate,
            owner_locks: Mutex::new(locks),
        });

        let mut opening = OpeningRuntime(Some(Self {
            inner: inner.clone(),
        }));
        let coord = WriteCoordinator::start(&inner);
        let _ = inner.writer_coord.set(coord);

        if let SqlBackendConfig::Sqlite {
            data_root,
            read_deadline,
            passive_checkpoint_interval,
            wal_soft_watermark_bytes,
            wal_high_watermark_bytes,
            wal_reset_cycle_deadline,
            ..
        } = &inner.config.sql
        {
            let wal = SqliteWalCoordinator::start(
                &inner,
                &data_root.canonical(),
                *read_deadline,
                *passive_checkpoint_interval,
                *wal_soft_watermark_bytes,
                *wal_high_watermark_bytes,
                *wal_reset_cycle_deadline,
            );
            let _ = inner.wal_coord.set(wal);
        }

        let store = CanonicalStore {
            inner: Arc::clone(&inner),
        };
        let recovered = bounded_restore_step(
            restore_ctx,
            "restore_runtime_recovery",
            notarium_core::error::CommitEffect::Unknown,
            Box::pin(async {
                if let Some((pairing, freshly)) = sqlite_pairing {
                    store
                        .verify_or_bind_local_cas_pairing(&pairing, freshly)
                        .await?;
                }
                crate::backup::recover_backup_state(&store).await?;
                crate::peers::reconcile_collab_fences_on_startup(&store).await?;
                crate::domain::purge::resume_pending_purges_on_startup(&store).await?;
                let _ = store.sweep_local_cas_orphans_on_startup().await?;
                if let BlobBackendDriver::Local(local) = &store.inner.blobs {
                    let local = Arc::clone(local);
                    store
                        .run_local_cas_blocking("local_cas_clean_staging_join", move || {
                            local.clean_staging_orphans()
                        })
                        .await??;
                }
                store.rotate_local_open_session_id().await?;
                Ok::<(), PortError>(())
            }),
        )
        .await;
        if let Err(error) = recovered {
            let mode = if restore_ctx.is_some() {
                ShutdownMode::Bounded(Duration::from_millis(500))
            } else {
                ShutdownMode::Drain
            };
            let cleanup = opening.stop(mode).expect("opening runtime owns shutdown");
            if let result @ (Err(_) | Ok(Err(_))) = cleanup.await {
                tracing::error!(
                    ?result,
                    "failed to shut down an unpublished canonical runtime"
                );
            }
            return Err(error);
        }
        Ok((store, opening.0.take().expect("recovered runtime")))
    }

    pub fn witness(&self) -> &DatabaseWitness {
        &self.inner.witness
    }

    pub fn installation_id(&self) -> &InstallationId {
        &self.inner.config.installation_id
    }

    fn start_shutdown(self, mode: ShutdownMode) -> tokio::task::JoinHandle<Result<(), PortError>> {
        self.inner.backup_shutdown.cancel();
        let executor = self.inner.backup_executor.clone();
        executor.spawn(Box::pin(self.drain_shutdown(mode)))
    }

    pub async fn shutdown(self) -> Result<(), PortError> {
        self.await_shutdown(ShutdownMode::Drain).await
    }

    /// Close the local runtime and confirm that the SQLite WAL was truncated.
    /// Call after the host has stopped intake and persisted its final checkpoints.
    /// The runtime releases its connections and ownership even if truncation fails.
    pub async fn shutdown_with_wal_truncate(self) -> Result<(), PortError> {
        self.await_shutdown(ShutdownMode::TruncateSqliteWal).await
    }

    /// Tear down an unpublished PostgreSQL restore runtime with a wall-clock
    /// bound across writer/visibility draining, background cleanup tasks, and
    /// pool closing so `CLOUD_RESTORE_LOCK` is never pinned indefinitely on a
    /// stalled database socket.
    ///
    /// Timed-out background cleanup tasks are aborted and cleanup registration
    /// is atomically closed under the cleanup mutex. On local SQLite backends
    /// the timeout is ignored and this behaves identically to [`Self::shutdown`]
    /// so local `DataRootOwnerLock` exclusivity is always preserved before
    /// release.
    pub async fn shutdown_bounded(self, timeout: Duration) -> Result<(), PortError> {
        self.await_shutdown(ShutdownMode::Bounded(timeout)).await
    }

    async fn await_shutdown(self, mode: ShutdownMode) -> Result<(), PortError> {
        self.start_shutdown(mode)
            .await
            .map_err(|error| internal_not_committed("canonical_shutdown_join", error.to_string()))?
    }

    async fn drain_shutdown(self, mode: ShutdownMode) -> Result<(), PortError> {
        let truncate_sqlite_wal = matches!(mode, ShutdownMode::TruncateSqliteWal);
        let deadline = match (&self.inner.sql, mode) {
            (SqlDriverState::Postgres { .. }, ShutdownMode::Bounded(limit)) => {
                Some(deadline_after(tokio::time::Instant::now(), limit))
            }
            _ => None,
        };
        // Phase 1: Stop admission and drain writers, visibility gates, and backup-hold workers.
        let _draining = self.inner.yield_pg_writer();
        if await_bounded(deadline, self.inner.live_visibility.close_and_drain())
            .await
            .is_none()
        {
            tracing::warn!("bounded canonical shutdown timed out draining live visibility gates");
        }
        if let Some(coord) = self.inner.writer_coord.get()
            && !coord.drain_and_shutdown_bounded(deadline).await
        {
            tracing::warn!("bounded canonical shutdown timed out draining writer coordinator");
        }
        let _holds_drained = await_bounded(deadline, self.inner.backup_hold_workers.write()).await;
        if _holds_drained.is_none() {
            tracing::warn!("bounded canonical shutdown timed out draining backup hold workers");
        }

        // Phase 2: Drain all background backup/retirement cleanup tasks and atomically close admission.
        loop {
            let pending = {
                let mut tasks = self
                    .inner
                    .backup_cleanups
                    .lock()
                    .expect("backup cleanups mutex");
                if tasks.is_empty() {
                    self.inner
                        .backup_cleanups_closed
                        .store(true, Ordering::SeqCst);
                    break;
                }
                std::mem::take(&mut *tasks)
            };
            let mut timed_out = false;
            let mut iter = pending.into_iter();
            while let Some(task) = iter.next() {
                match deadline {
                    Some(ends) => {
                        let abort = task.abort_handle();
                        if tokio::time::timeout_at(ends, task).await.is_err() {
                            tracing::warn!(
                                "bounded canonical shutdown timed out waiting for backup cleanup"
                            );
                            abort.abort();
                            for remaining in iter {
                                remaining.abort();
                            }
                            timed_out = true;
                            break;
                        }
                    }
                    None => {
                        let _ = task.await;
                    }
                }
            }
            if timed_out {
                let mut tasks = self
                    .inner
                    .backup_cleanups
                    .lock()
                    .expect("backup cleanups mutex");
                self.inner
                    .backup_cleanups_closed
                    .store(true, Ordering::SeqCst);
                for remaining in tasks.drain(..) {
                    remaining.abort();
                }
                break;
            }
        }

        // Phase 3: Stop WAL maintenance, close SQL pools, and release data-root ownership.
        if let Some(wal) = self.inner.wal_coord.get() {
            let _ = await_bounded(deadline, wal.shutdown()).await;
        }
        self.inner.shutting_down.store(true, Ordering::SeqCst);
        let mut result = Ok(());
        match &self.inner.sql {
            SqlDriverState::Sqlite {
                writer,
                fast_read_pool,
                read_pool,
                disclosures,
                ..
            } => {
                // The next owner may reopen this data root as soon as shutdown
                // returns. Settle existing disclosures before releasing ownership.
                let _disclosures = disclosures.unscoped_mutation().await;
                fast_read_pool.close_all().await;
                read_pool.close().await;
                let mut guard = writer.lock().await;
                if let Some(mut conn) = guard.take() {
                    if truncate_sqlite_wal {
                        result = crate::wal::truncate_drained_wal(&mut conn).await;
                    }
                    let closed = conn.close().await;
                    if truncate_sqlite_wal {
                        result = result.and(closed.map_err(|error| {
                            internal_not_committed(
                                "canonical_shutdown_sqlite_close",
                                error.to_string(),
                            )
                        }));
                    }
                } else if truncate_sqlite_wal {
                    result = Err(internal_not_committed(
                        "canonical_shutdown_sqlite_writer_missing",
                        "SQLite writer unavailable for final WAL checkpoint",
                    ));
                }
            }
            SqlDriverState::Postgres {
                pool,
                fast_read_conn,
                ..
            } => {
                let cached_r = fast_read_conn
                    .lock()
                    .expect("pg fast_read_conn mutex")
                    .take();
                drop(cached_r);
                let _ = await_bounded(deadline, pool.close()).await;
                if truncate_sqlite_wal {
                    result = Err(internal_not_committed(
                        "canonical_shutdown_not_sqlite",
                        "final WAL checkpoint requires SQLite",
                    ));
                }
            }
        }
        // Drain any in-flight local CAS blocking operations (including startup
        // staging/orphan sweeps if `open` was cancelled), permanently close the
        // gate so late callers cannot enter after shutdown, drop cached CAS
        // directory descriptors, and then release the exclusive `DataRootOwnerLock`.
        if let Some(mut cas_closed) =
            await_bounded(deadline, self.inner.local_cas_op_gate.write()).await
        {
            *cas_closed = true;
            if let BlobBackendDriver::Local(local) = &self.inner.blobs {
                local.clear_cached_dirs();
            }
            let mut locks = self.inner.owner_locks.lock().await;
            locks.clear();
            drop(locks);
            drop(cas_closed);
        } else {
            let mut locks = self.inner.owner_locks.lock().await;
            locks.clear();
        }
        result
    }
}

async fn await_bounded<F: std::future::Future>(
    deadline: Option<tokio::time::Instant>,
    fut: F,
) -> Option<F::Output> {
    match deadline {
        Some(ends) => tokio::time::timeout_at(ends, fut).await.ok(),
        None => Some(fut.await),
    }
}

impl CanonicalStore {
    /// Configured S3 request timeout when backed by cloud blobs, or `None` on
    /// local storage.
    pub fn s3_request_timeout(&self) -> Option<Duration> {
        match &self.inner.config.blobs {
            BlobBackendConfig::Local { .. } => None,
            BlobBackendConfig::S3(config) => Some(config.request_timeout),
        }
    }

    /// Local archives belong to the SQLite owner's data root, even if CAS
    /// uses a separate volume. Cloud workers share only the S3 namespace.
    pub fn accepts_archive_namespace(
        &self,
        local_root: DirectoryIdentity,
        archives: Option<&crate::blobs::s3::S3BlobStore>,
    ) -> bool {
        match (&self.inner.sql, &self.inner.blobs, archives) {
            (SqlDriverState::Sqlite { root_identity, .. }, _, None) => *root_identity == local_root,
            (_, BlobBackendDriver::S3(content), Some(archives)) => {
                !content.overlaps_namespace(archives)
            }
            _ => false,
        }
    }

    pub fn installation_id(&self) -> &InstallationId {
        &self.inner.config.installation_id
    }

    #[cfg(feature = "test-support")]
    pub fn set_max_anc256_spine_rows_for_test(&self, limit: Option<i64>) {
        self.inner
            .max_anc256_spine_rows_override
            .store(limit.unwrap_or(0), Ordering::Release);
    }

    #[cfg(feature = "test-support")]
    pub fn downward_compaction_fallback_hits_for_test(&self) -> u64 {
        self.inner
            .downward_compaction_fallback_hits
            .load(Ordering::Acquire)
    }

    #[cfg(feature = "test-support")]
    pub async fn stall_shutdown_gates_for_test(
        &self,
        space: &SpaceId,
    ) -> tokio::sync::oneshot::Receiver<()> {
        let inner = Arc::clone(&self.inner);
        let space = space.clone();
        let (ready_tx, ready_rx) = tokio::sync::oneshot::channel();
        let (aborted_tx, aborted_rx) = tokio::sync::oneshot::channel();
        let task = self.inner.backup_executor.spawn(async move {
            let _aborted_signal = aborted_tx;
            let _vis = inner.live_visibility.for_write(vec![space]).await;
            let _commit_gate = if let Some(writer) = inner.writer_coord.get() {
                Some(writer.acquire_commit_read_guard().await)
            } else {
                None
            };
            let _hold = inner.backup_hold_workers.clone().read_owned().await;
            let _ = ready_tx.send(());
            std::future::pending::<()>().await;
        });
        crate::backup::register_cleanup_task(&self.inner, task);
        ready_rx.await.expect("stalled shutdown gates acquired");
        aborted_rx
    }

    #[cfg(feature = "test-support")]
    pub fn register_delayed_cleanup_for_test(
        &self,
        delay: Duration,
    ) -> (Arc<AtomicBool>, tokio::sync::oneshot::Receiver<()>) {
        let completed = Arc::new(AtomicBool::new(false));
        let completed_bg = Arc::clone(&completed);
        let (dropped_tx, dropped_rx) = tokio::sync::oneshot::channel();
        let task = self.inner.backup_executor.spawn(async move {
            let _dropped = dropped_tx;
            tokio::time::sleep(delay).await;
            completed_bg.store(true, Ordering::Release);
        });
        crate::backup::register_cleanup_task(&self.inner, task);
        (completed, dropped_rx)
    }

    pub(crate) async fn run_local_cas_blocking<T, F>(
        &self,
        join_tag: &'static str,
        f: F,
    ) -> Result<T, PortError>
    where
        T: Send + 'static,
        F: FnOnce() -> T + Send + 'static,
    {
        let guard =
            crate::blobs::acquire_local_cas_read_gate(&self.inner.local_cas_op_gate).await?;
        tokio::task::spawn_blocking(move || {
            let _guard = guard;
            f()
        })
        .await
        .map_err(|err| internal_not_committed(join_tag, err.to_string()))
    }

    pub(crate) fn is_sqlite_local(&self) -> bool {
        matches!(
            (&self.inner.sql, &self.inner.blobs),
            (SqlDriverState::Sqlite { .. }, BlobBackendDriver::Local(_))
        )
    }

    /// Returns `true` when this store uses the single-writer local SQLite
    /// backend rather than a multi-writer PostgreSQL database.
    pub fn is_local_sqlite(&self) -> bool {
        matches!(self.inner.sql, SqlDriverState::Sqlite { .. })
    }

    /// Monotonic SQLite writer commit generation, or `None` on multi-writer
    /// backends or while a SQLite `COMMIT` is in flight (odd seqlock parity).
    pub fn sqlite_commit_generation(&self) -> Option<u64> {
        if !matches!(self.inner.sql, SqlDriverState::Sqlite { .. }) {
            return None;
        }
        let commit_gen = self.inner.sqlite_writer_commit_gen.load(Ordering::Acquire);
        (commit_gen & 1 == 0).then_some(commit_gen)
    }

    /// Monotonic SQLite commit generation covering writes that can alter
    /// authorization, folder ancestry, note lifecycle, or room leases (not
    /// bumped by pure unsequenced room WAL appends), or `None` on multi-writer
    /// backends or while a commit is in flight.
    pub fn sqlite_auth_commit_generation(&self) -> Option<u64> {
        if !matches!(self.inner.sql, SqlDriverState::Sqlite { .. }) {
            return None;
        }
        let commit_gen = self.inner.sqlite_auth_commit_gen.load(Ordering::Acquire);
        (commit_gen & 1 == 0).then_some(commit_gen)
    }

    pub async fn read_space(&self, space_id: &SpaceId) -> Result<SpaceRecord, PortError> {
        let sid = space_id.clone();
        self.with_read_tx(|tx| Box::pin(async move { load_space_record(tx, &sid).await }))
            .await
    }

    pub async fn read_space_with_budget(
        &self,
        space_id: &SpaceId,
        budget: &CallBudget,
    ) -> Result<SpaceRecord, PortError> {
        self.read_space_fast_or_pool(space_id, Some(budget)).await
    }

    pub(crate) async fn read_space_fast_or_pool(
        &self,
        space_id: &SpaceId,
        budget: Option<&CallBudget>,
    ) -> Result<SpaceRecord, PortError> {
        if let SqlDriverState::Sqlite { fast_read_pool, .. } = &self.inner.sql {
            self.ensure_open()?;
            let wal = self.inner.wal_coord.get().ok_or_else(|| {
                internal_not_committed(
                    "sqlite_wal_coord_missing",
                    "SqliteWalCoordinator not initialized",
                )
            })?;
            let sid = space_id.clone();
            return fast_read_pool
                .with_read_conn(wal, budget, move |conn| {
                    crate::sqlite_fast::load_space_record_rusqlite(conn, &sid)
                })
                .await;
        }
        let sid = space_id.clone();
        self.with_read_tx_budget(budget, |tx| {
            Box::pin(async move { load_space_record(tx, &sid).await })
        })
        .await
    }

    /// Commits an explicit CAS reference claim through `WriteBatchActor`, ensuring local directory `fsync`
    /// and atomic `blob_catalog` / `blob_publications` / `blob_references` activation.
    #[cfg(feature = "test-support")]
    pub async fn commit_blob_reference_claim(
        &self,
        scope: &HistoryScope,
        active_epoch: LeaseEpoch,
        claim: BlobReferenceClaim,
        idempotency: Option<CommandIdentitySpec>,
        budget: Option<CallBudget>,
    ) -> Result<SpaceSeq, PortError> {
        self.inner
            .check_writer_epoch(&scope.space_id, active_epoch)?;
        claim.ticket.check_authority(scope, active_epoch)?;
        let (entity_type, entity_id) = match claim.owner_kind {
            BlobOwnerKind::NoteRevision | BlobOwnerKind::CollabSnapshot => {
                ("note", NoteId::parse(&claim.owner_id)?.as_str().to_owned())
            }
            BlobOwnerKind::ChatEntry | BlobOwnerKind::ChatPendingInput => {
                let (thread, _) = claim
                    .owner_id
                    .split_once(':')
                    .ok_or_else(|| DomainError::validation(ValidationReason::InvalidId))?;
                (
                    "thread",
                    notarium_core::ids::ChatThreadId::parse(thread)?
                        .as_str()
                        .to_owned(),
                )
            }
        };
        let mut random_req = [0u8; 16];
        getrandom::fill(&mut random_req)
            .map_err(|err| internal_not_committed("csprng_req_id", err.to_string()))?;
        let eff_budget = budget.unwrap_or(CallBudget {
            request: RequestId::from_bytes(random_req),
            cancellation: Cancellation::default(),
            remaining: Duration::from_secs(30),
        });
        let staged_bytes = claim.ticket.compressed_size;
        let cmd_id = new_prefixed_hex_id("cmd_")?;
        let scope_cl = scope.clone();

        let intent = PreparedWriteIntent {
            scope: scope_cl,
            active_epoch,
            idempotency,
            source_note_ids: Vec::new(),
            staged_bytes,
            required_semantic_cut: None,
            execute: Box::new(move |tx, ctx| {
                Box::pin(async move {
                    let seq = ctx.alloc_next_seq()?;
                    activate_and_bind_blob_ref_tx(tx, &ctx.scope, ctx.active_epoch, &claim, seq)
                        .await?;
                    let ev_rev = new_revision_id()?;
                    ctx.record_staged_ticket(claim.ticket);
                    let resp_bytes = Self::encode_command_outcome(&seq.get())?;
                    Ok(ItemCommitArtifacts {
                        command_id: cmd_id,
                        command_kind: "bind_blob_ref".to_owned(),
                        events: vec![BatchEventDraft {
                            space_seq: seq,
                            entity_type: entity_type.to_owned(),
                            entity_id,
                            op_kind: "edit".to_owned(),
                            rev_id: ev_rev,
                            lifecycle: Lifecycle::Active,
                            doc_class: None,
                            folder_effects: notarium_core::ports::FolderChangeEffects::none(),
                        }],
                        change_payload: None,
                        receipt_detail_blob: None,
                        receipt_sanitized_blob: resp_bytes.clone(),
                        receipt_owner_note_ids: Vec::new(),
                        response_bytes: resp_bytes,
                        receipt_only: false,
                    })
                })
            }),
        };

        let seq_u64: u64 = self.submit_write_command(&eff_budget, intent).await?;
        Ok(SpaceSeq::new(seq_u64)?)
    }

    /// Releases storage ownership without manufacturing a domain mutation or consuming a sequence.
    #[cfg(feature = "test-support")]
    pub async fn release_blob_owner_references(
        &self,
        scope: &HistoryScope,
        active_epoch: LeaseEpoch,
        owner_kind: BlobOwnerKind,
        owner_id: &str,
    ) -> Result<Vec<ContentDigest>, PortError> {
        self.inner
            .check_writer_epoch(&scope.space_id, active_epoch)?;
        let scope = scope.clone();
        let owner_id = owner_id.to_owned();
        let inner = std::sync::Arc::clone(&self.inner);
        self.with_write_tx(|tx| {
            Box::pin(async move {
                crate::blobs::lock_and_check_space_tx(&inner, tx, &scope, active_epoch).await?;
                release_owner_blob_refs_tx(tx, &scope.space_id, owner_kind, &owner_id).await
            })
        })
        .await
    }

    pub(crate) fn ensure_open(&self) -> Result<(), PortError> {
        if self.inner.shutting_down.load(Ordering::SeqCst)
            || self.inner.backup_shutdown.is_cancelled()
        {
            return Err(unavailable_retryable(
                "canonical_shutting_down",
                "canonical runtime is shutting down",
                Duration::from_millis(100),
            ));
        }
        Ok(())
    }

    pub(crate) fn ensure_not_terminating(&self) -> Result<(), PortError> {
        if self.inner.shutting_down.load(Ordering::SeqCst) {
            return Err(unavailable_retryable(
                "canonical_shutting_down",
                "canonical runtime is shutting down",
                Duration::from_millis(100),
            ));
        }
        Ok(())
    }

    pub(crate) async fn with_write_tx<F, T>(&self, op: F) -> Result<T, PortError>
    where
        F: for<'c> FnOnce(&'c mut BackendConn<'_>) -> crate::BoxFuture<'c, Result<T, PortError>>,
    {
        self.with_write_tx_for_space(None, op).await
    }

    /// Global, idempotent cleanup has no single Space queue. Mark the result
    /// unknown if its budget expires after permission to commit was granted.
    pub(crate) async fn with_cleanup_tx<F, T>(
        &self,
        budget: &CallBudget,
        deadline: crate::domain::common::CommandDeadline,
        op: F,
    ) -> Result<T, PortError>
    where
        F: for<'c> FnOnce(&'c mut BackendConn<'_>) -> crate::BoxFuture<'c, Result<T, PortError>>,
        T: Send + 'static,
    {
        let committing = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&committing);
        let worker_budget = budget.clone();
        let run = self.with_write_tx(move |tx| {
            let body = op(tx);
            Box::pin(async move {
                let value = body.await?;
                deadline.remaining(&worker_budget)?;
                flag.store(true, Ordering::Release);
                Ok(value)
            })
        });
        match deadline.wait(budget, || run).await {
            Ok(result) => result,
            Err(error) if committing.load(Ordering::Acquire) => Err(
                crate::codec::unknown_commit_outcome("cleanup_commit_outcome", error.to_string()),
            ),
            Err(error) => Err(error),
        }
    }

    pub(crate) async fn with_write_tx_for_space<F, T>(
        &self,
        space: Option<SpaceId>,
        op: F,
    ) -> Result<T, PortError>
    where
        F: for<'c> FnOnce(&'c mut BackendConn<'_>) -> crate::BoxFuture<'c, Result<T, PortError>>,
    {
        self.with_visibility_write_tx(space, None, op, Ok).await
    }

    pub(crate) async fn with_visibility_write_tx<F, T, R>(
        &self,
        space: Option<SpaceId>,
        visible_space: Option<SpaceId>,
        op: F,
        after_commit: impl FnOnce(T) -> Result<R, PortError>,
    ) -> Result<R, PortError>
    where
        F: for<'c> FnOnce(&'c mut BackendConn<'_>) -> crate::BoxFuture<'c, Result<T, PortError>>,
    {
        self.ensure_open()?;
        // Never hold the writer safe point or a database connection while waiting
        // for a provider that has already pinned this Space.
        let _space;
        let _unscoped;
        if let SqlDriverState::Sqlite { disclosures, .. } = &self.inner.sql {
            match space {
                Some(id) => _space = disclosures.mutation(&id).await,
                None => _unscoped = disclosures.unscoped_mutation().await,
            }
        }
        let _commit_gate = if let Some(writer) = self.inner.writer_coord.get() {
            Some(writer.acquire_commit_read_guard().await)
        } else {
            None
        };
        self.with_write_tx_unfenced(visible_space.map(|space| vec![space]), op, after_commit)
            .await
    }

    pub(crate) async fn with_write_tx_unfenced<F, T, R>(
        &self,
        spaces: Option<Vec<SpaceId>>,
        op: F,
        after_commit: impl FnOnce(T) -> Result<R, PortError>,
    ) -> Result<R, PortError>
    where
        F: for<'c> FnOnce(&'c mut BackendConn<'_>) -> crate::BoxFuture<'c, Result<T, PortError>>,
    {
        self.ensure_open()?;
        let mut visibility = match spaces {
            Some(spaces) => Some(self.inner.live_visibility.for_write(spaces).await),
            None => None,
        };
        let value = match &self.inner.sql {
            SqlDriverState::Sqlite { writer, .. } => {
                let mut guard = writer.lock().await;
                let conn = guard.as_mut().ok_or_else(|| {
                    unavailable_retryable(
                        "sqlite_writer_closed",
                        "SQLite writer connection closed",
                        Duration::from_millis(100),
                    )
                })?;
                self.write_sqlite_transaction(conn, op, || {
                    if let Some(visibility) = visibility.as_mut() {
                        visibility.committing();
                    }
                    Ok(())
                })
                .await?
            }
            SqlDriverState::Postgres { pool, .. } => {
                let mut pooled = pool.acquire().await.map_err(|err| {
                    unavailable_retryable(
                        "pg_acquire_write",
                        err.to_string(),
                        Duration::from_millis(50),
                    )
                })?;
                let mut lease = PgTransactionLease::new(&mut pooled);
                let mut conn = BackendConn::Postgres(lease.conn());
                let mut transaction = WriteTransaction::begin(&mut conn).await?;
                let value = match op(&mut transaction.conn()).await {
                    Ok(value) => value,
                    Err(err) => {
                        if transaction.rollback().await {
                            lease.complete();
                        }
                        return Err(err);
                    }
                };
                if let Some(visibility) = visibility.as_mut() {
                    visibility.committing();
                }
                transaction.commit().await?;
                lease.complete();
                value
            }
        };
        #[cfg(feature = "test-support")]
        if visibility.is_some() {
            self.pause_after_visibility_commit_for_test().await;
        }
        if let Some(visibility) = visibility {
            visibility.published(self, &[]).await;
        }
        after_commit(value)
    }

    pub(crate) async fn write_sqlite_transaction<F, T>(
        &self,
        connection: &mut sqlx::SqliteConnection,
        op: F,
        authorize_commit: impl FnOnce() -> Result<(), PortError>,
    ) -> Result<T, PortError>
    where
        F: for<'c> FnOnce(&'c mut BackendConn<'_>) -> crate::BoxFuture<'c, Result<T, PortError>>,
    {
        self.inner
            .drain_pending_sqlite_commit_if_needed(connection)
            .await?;
        let mut conn = BackendConn::Sqlite(connection);
        let mut transaction = WriteTransaction::begin(&mut conn).await?;
        let value = match op(&mut transaction.conn()).await {
            Ok(value) => value,
            Err(error) => {
                transaction.rollback().await;
                return Err(error);
            }
        };
        if let Err(error) = authorize_commit() {
            if !transaction.rollback().await {
                return Err(internal_not_committed(
                    "sqlite_write_rollback",
                    "SQLite rollback was not acknowledged",
                ));
            }
            return Err(error);
        }
        let commit_seq = SqliteCommitSeqGuard::begin(&self.inner);
        let commit_res = transaction.commit().await;
        commit_seq.finish();
        commit_res?;
        if let Some(wal) = self.inner.wal_coord.get() {
            wal.note_writer_commit();
        }
        Ok(value)
    }

    pub fn wal_telemetry(&self) -> Option<WalTelemetrySnapshot> {
        self.inner.wal_coord.get().map(|w| w.telemetry())
    }

    pub async fn run_wal_maintenance_now(&self, force_reset: bool) {
        if let Some(wal) = self.inner.wal_coord.get() {
            wal.run_requested_tick(&self.inner, force_reset).await;
        }
    }

    #[cfg(feature = "test-support")]
    pub async fn execute_diagnostic_read_sql_for_test(
        &self,
        budget: Option<&CallBudget>,
        sql: &str,
    ) -> Result<i64, PortError> {
        let owned = sql.to_owned();
        self.with_read_tx_budget(budget, |tx| {
            Box::pin(async move {
                match tx {
                    BackendConn::Sqlite(conn) => sqlx::query_scalar(sqlx::AssertSqlSafe(owned))
                        .fetch_one(&mut **conn)
                        .await
                        .map_err(|err| internal_not_committed("diag_sqlite_read", err.to_string())),
                    BackendConn::Postgres(conn) => sqlx::query_scalar(sqlx::AssertSqlSafe(owned))
                        .fetch_one(&mut **conn)
                        .await
                        .map_err(|err| pg_read_error("diag_pg_read", err)),
                }
            })
        })
        .await
    }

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
    pub(crate) fn has_pending_visibility_commit_pause_for_test(&self) -> bool {
        self.inner
            .visibility_commit_pause
            .lock()
            .expect("visibility test pause")
            .is_some()
    }

    #[cfg(feature = "test-support")]
    pub(crate) async fn pause_after_visibility_commit_for_test(&self) {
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

    #[cfg(feature = "test-support")]
    pub async fn execute_diagnostic_write_sql_for_test(&self, sql: &str) -> Result<u64, PortError> {
        let owned = sql.to_owned();
        self.with_write_tx(|tx| {
            Box::pin(async move {
                match tx {
                    BackendConn::Sqlite(conn) => sqlx::query(sqlx::AssertSqlSafe(owned))
                        .execute(&mut **conn)
                        .await
                        .map(|r| r.rows_affected())
                        .map_err(|err| {
                            internal_not_committed("diag_sqlite_write", err.to_string())
                        }),
                    BackendConn::Postgres(conn) => sqlx::query(sqlx::AssertSqlSafe(owned))
                        .execute(&mut **conn)
                        .await
                        .map(|r| r.rows_affected())
                        .map_err(|err| internal_not_committed("diag_pg_write", err.to_string())),
                }
            })
        })
        .await
    }

    pub(crate) fn is_postgres(&self) -> bool {
        matches!(&self.inner.sql, SqlDriverState::Postgres { .. })
    }

    pub(crate) async fn run_pg_read_request<T>(
        budget: CallBudget,
        operation: impl Future<Output = Result<T, PortError>>,
    ) -> Result<T, PortError> {
        let deadline = deadline_after(tokio::time::Instant::now(), budget.remaining);
        tokio::select! {
            biased;
            error = pg_read_cancelled(Some(&budget)) => Err(error),
            _ = tokio::time::sleep_until(deadline) => Err(deadline_not_committed(
                "pg_read_request_deadline", "PostgreSQL read exceeded caller deadline")),
            result = operation => result,
        }
    }

    pub(crate) async fn with_pg_autocommit_read_budget<F, T>(
        &self,
        budget: Option<&CallBudget>,
        op: F,
    ) -> Result<T, PortError>
    where
        F: for<'c> FnOnce(&'c mut sqlx::PgConnection) -> crate::BoxFuture<'c, Result<T, PortError>>,
    {
        self.ensure_open()?;
        let SqlDriverState::Postgres {
            pool,
            fast_read_conn,
            can_cache_fast_conn,
            statement_timeout,
            ..
        } = &self.inner.sql
        else {
            return Err(internal_not_committed(
                "pg_autocommit_wrong_backend",
                "expected PostgreSQL backend",
            ));
        };

        let caller_deadline = pg_read_caller_deadline(pool, budget)?;
        if statement_timeout.is_zero() {
            return Err(deadline_not_committed(
                "pg_read_statement_deadline",
                "PostgreSQL read statement exceeded deadline",
            ));
        }
        let statement_limit = (*statement_timeout).min(PG_READ_SNAPSHOT_LIMIT);
        let cached_opt = if *can_cache_fast_conn {
            fast_read_conn
                .lock()
                .expect("pg fast_read_conn mutex")
                .take()
        } else {
            None
        };
        let cancelled = pg_read_cancelled(budget);
        tokio::pin!(cancelled);
        let initialize = cached_opt.is_none();
        let mut pooled = match cached_opt {
            Some(c) => c,
            None => tokio::select! {
                biased;
                error = &mut cancelled => return Err(error),
                res = pool.acquire() => res.map_err(|err| {
                    unavailable_retryable(
                        "pg_acquire_read",
                        err.to_string(),
                        Duration::from_millis(50),
                    )
                })?,
                _ = tokio::time::sleep_until(caller_deadline) => {
                    return Err(deadline_not_committed(
                        "pg_acquire_read_deadline",
                        "deadline exceeded acquiring PostgreSQL read connection",
                    ));
                }
            },
        };

        let mut lease = PgTransactionLease::new(&mut pooled);
        if initialize {
            // A cached reader owns its session settings. An uncached reader resets
            // `statement_timeout` before returning to the shared pool; `after_connect`
            // keeps `client_connection_check_interval = '20ms'` active session-wide.
            // Any interrupted checkout is closed.
            let settings = format!(
                "SET statement_timeout = '{}ms'",
                statement_limit.as_millis().max(1)
            );
            tokio::select! {
                biased;
                error = &mut cancelled => return Err(error),
                _ = tokio::time::sleep_until(caller_deadline) => return Err(deadline_not_committed(
                    "pg_read_setup_deadline", "PostgreSQL read setup exceeded caller deadline")),
                result = sqlx::raw_sql(sqlx::AssertSqlSafe(settings)).execute(lease.conn()) =>
                    result.map_err(|e| internal_not_committed("pg_read_setup",e.to_string()))?,
            };
        }
        let statement_deadline = caller_deadline.min(tokio::time::Instant::now() + statement_limit);
        let op_res = tokio::select! {
            biased;
            error = &mut cancelled => return Err(error),
            _ = tokio::time::sleep_until(statement_deadline) => {
                return Err(deadline_not_committed(
                    "pg_read_statement_deadline",
                    "PostgreSQL read statement exceeded deadline",
                ));
            }
            result = op(lease.conn()) => result,
        };
        // Return healthy connections to the pool on both `Ok` and logical
        // `PortError::Domain(_)` outcomes (e.g. ResourceNotFound/AccessDenied);
        // keep `close_on_drop` strictly for operational/interrupted failures.
        if op_res.is_ok() || matches!(op_res, Err(PortError::Domain(_))) {
            if *can_cache_fast_conn {
                lease.complete();
                // This connection has read-specific session settings. Discard it if its private
                // slot is occupied or the runtime is shutting down.
                pooled.close_on_drop();
                let mut slot = fast_read_conn.lock().expect("pg fast_read_conn mutex");
                if slot.is_none() && !self.inner.shutting_down.load(Ordering::SeqCst) {
                    *slot = Some(pooled);
                }
            } else {
                let reset_res = tokio::select! {
                    biased;
                    error = &mut cancelled => Err(error),
                    _ = tokio::time::sleep_until(caller_deadline) => Err(deadline_not_committed(
                        "pg_read_cleanup_deadline", "PostgreSQL read cleanup exceeded caller deadline")),
                    result = sqlx::raw_sql("RESET statement_timeout").execute(lease.conn()) =>
                        result.map(|_| ()).map_err(|e| internal_not_committed("pg_read_reset", e.to_string())),
                };
                match reset_res {
                    Ok(()) => lease.complete(),
                    Err(reset_err) => {
                        if op_res.is_ok() {
                            return Err(reset_err);
                        }
                    }
                }
            }
        }
        op_res
    }

    /// Executes a single read-only PostgreSQL statement in autocommit mode
    /// (one network round-trip on a single consistent MVCC snapshot) without
    /// mutating connection session settings. On cancellation or deadline
    /// expiry, the underlying connection is closed on drop so PostgreSQL
    /// cancels the in-flight statement via `client_connection_check_interval`.
    pub(crate) async fn with_pg_single_read_stmt<F, T>(
        &self,
        budget: Option<&CallBudget>,
        op: F,
    ) -> Result<T, PortError>
    where
        F: for<'c> FnOnce(&'c mut sqlx::PgConnection) -> crate::BoxFuture<'c, Result<T, PortError>>,
    {
        self.ensure_open()?;
        let SqlDriverState::Postgres {
            pool,
            statement_timeout,
            ..
        } = &self.inner.sql
        else {
            return Err(internal_not_committed(
                "pg_single_read_wrong_backend",
                "expected PostgreSQL backend",
            ));
        };

        let caller_deadline = pg_read_caller_deadline(pool, budget)?;
        if statement_timeout.is_zero() {
            return Err(deadline_not_committed(
                "pg_read_statement_deadline",
                "PostgreSQL read statement exceeded deadline",
            ));
        }
        let cancelled = pg_read_cancelled(budget);
        tokio::pin!(cancelled);

        let mut pooled = tokio::select! {
            biased;
            error = &mut cancelled => return Err(error),
            _ = tokio::time::sleep_until(caller_deadline) => {
                return Err(deadline_not_committed(
                    "pg_acquire_read_deadline",
                    "deadline exceeded acquiring PostgreSQL read connection",
                ));
            }
            res = pool.acquire() => res.map_err(|err| {
                unavailable_retryable(
                    "pg_acquire_read",
                    err.to_string(),
                    Duration::from_millis(50),
                )
            })?,
        };

        let statement_limit = (*statement_timeout).min(PG_READ_SNAPSHOT_LIMIT);
        let statement_deadline = caller_deadline.min(tokio::time::Instant::now() + statement_limit);
        let mut lease = PgTransactionLease::new(&mut pooled);
        let op_res = tokio::select! {
            biased;
            error = &mut cancelled => return Err(error),
            _ = tokio::time::sleep_until(statement_deadline) => {
                return Err(deadline_not_committed(
                    "pg_read_statement_deadline",
                    "PostgreSQL read statement exceeded deadline",
                ));
            }
            result = op(lease.conn()) => result,
        };
        if op_res.is_ok() || matches!(op_res, Err(PortError::Domain(_))) {
            lease.complete();
        }
        op_res
    }

    pub(crate) async fn with_read_tx<F, T>(&self, op: F) -> Result<T, PortError>
    where
        F: for<'c> FnOnce(&'c mut BackendConn<'_>) -> crate::BoxFuture<'c, Result<T, PortError>>,
    {
        self.with_read_tx_budget(None, op).await
    }

    pub(crate) async fn with_read_tx_budget<F, T>(
        &self,
        budget: Option<&CallBudget>,
        op: F,
    ) -> Result<T, PortError>
    where
        F: for<'c> FnOnce(&'c mut BackendConn<'_>) -> crate::BoxFuture<'c, Result<T, PortError>>,
    {
        self.with_read_tx_budget_pg_local_sql(budget, None, op)
            .await
    }

    pub(crate) async fn with_read_tx_budget_pg_local_sql<F, T>(
        &self,
        budget: Option<&CallBudget>,
        extra_pg_sql: Option<&'static str>,
        op: F,
    ) -> Result<T, PortError>
    where
        F: for<'c> FnOnce(&'c mut BackendConn<'_>) -> crate::BoxFuture<'c, Result<T, PortError>>,
    {
        #[cfg(feature = "test-support")]
        {
            // Owner fence pages also use this transaction boundary.
            let mut measurement = self
                .inner
                .projection_read_metrics
                .measure(std::any::type_name::<F>());
            let result = self
                .execute_read_transaction_inner(budget, extra_pg_sql, op)
                .await;
            if let Some(measurement) = &mut measurement {
                measurement.complete(result.as_ref().err().map(PortError::code));
            }
            result
        }
        #[cfg(not(feature = "test-support"))]
        self.execute_read_transaction_inner(budget, extra_pg_sql, op)
            .await
    }

    async fn execute_read_transaction_inner<F, T>(
        &self,
        budget: Option<&CallBudget>,
        extra_pg_sql: Option<&'static str>,
        op: F,
    ) -> Result<T, PortError>
    where
        F: for<'c> FnOnce(&'c mut BackendConn<'_>) -> crate::BoxFuture<'c, Result<T, PortError>>,
    {
        self.ensure_open()?;
        match &self.inner.sql {
            SqlDriverState::Sqlite { read_pool, .. } => {
                let wal = self.inner.wal_coord.get().ok_or_else(|| {
                    internal_not_committed(
                        "sqlite_wal_coord_missing",
                        "SqliteWalCoordinator not initialized",
                    )
                })?;
                wal.with_ordinary_read_tx(read_pool, budget, op).await
            }
            SqlDriverState::Postgres {
                pool,
                statement_timeout,
                ..
            } => {
                let caller_deadline = pg_read_caller_deadline(pool, budget)?;
                if statement_timeout.is_zero() {
                    return Err(deadline_not_committed(
                        "pg_read_statement_deadline",
                        "PostgreSQL read statement exceeded deadline",
                    ));
                }
                let cancelled = pg_read_cancelled(budget);
                tokio::pin!(cancelled);

                let admission_started = tokio::time::Instant::now();
                let mut pooled = tokio::select! {
                    biased;
                    error = &mut cancelled => return Err(error),
                    _ = tokio::time::sleep_until(caller_deadline) => {
                        return Err(deadline_not_committed(
                            "pg_acquire_read_deadline",
                            "deadline exceeded acquiring PostgreSQL read connection",
                        ));
                    }
                    res = pool.acquire() => res.map_err(|err| {
                        unavailable_retryable(
                            "pg_acquire_read",
                            err.to_string(),
                            Duration::from_millis(50),
                        )
                    })?,
                };

                let now = tokio::time::Instant::now();
                let snapshot_deadline = caller_deadline.min(now + PG_READ_SNAPSHOT_LIMIT);
                let timeout_ms = (*statement_timeout)
                    .min(snapshot_deadline.saturating_duration_since(now))
                    .as_millis()
                    .max(1);
                let mut lease = PgTransactionLease::new(&mut pooled);
                let run_res: (Result<T, PortError>, bool) = {
                    let conn = lease.conn();
                    let fut = async {
                        let mut settings = format!(
                            "BEGIN TRANSACTION ISOLATION LEVEL REPEATABLE READ READ ONLY; SET LOCAL statement_timeout = '{timeout_ms}ms'; SET LOCAL client_connection_check_interval = '20ms'"
                        );
                        if let Some(sql) = extra_pg_sql {
                            settings.push_str("; ");
                            settings.push_str(sql);
                        }
                        let mut transaction = match conn
                            .begin_with(sqlx::AssertSqlSafe(settings))
                            .await
                            .map_err(|e| pg_read_error("pg_begin_read", e))
                        {
                            Ok(tx) => tx,
                            Err(err) => return (Err(err), false),
                        };
                        match op(&mut BackendConn::Postgres(&mut transaction)).await {
                            Ok(val) => match transaction
                                .commit()
                                .await
                                .map_err(|e| pg_read_error("pg_commit_read", e))
                            {
                                Ok(()) => (Ok(val), true),
                                Err(err) => (Err(err), false),
                            },
                            Err(err @ PortError::Domain(_)) => {
                                // Cleanly roll back read transaction on logical domain
                                // errors so the healthy pooled connection is reused.
                                let clean = transaction.rollback().await.is_ok();
                                (Err(err), clean)
                            }
                            Err(err) => (Err(err), false),
                        }
                    };
                    tokio::select! {
                        biased;
                        error = &mut cancelled => (Err(error), false),
                        _ = tokio::time::sleep_until(snapshot_deadline) => {
                            tracing::warn!(admission_us = now.duration_since(admission_started).as_micros() as u64,
                                transaction_us = now.elapsed().as_micros() as u64,
                                "PostgreSQL ordinary read reached its transaction deadline");
                            (
                                Err(deadline_not_committed(
                                    "pg_read_tx_deadline",
                                    "PostgreSQL read transaction exceeded deadline",
                                )),
                                false,
                            )
                        }
                        res = fut => res,
                    }
                };

                let (res, clean) = run_res;
                if clean {
                    lease.complete();
                }
                res
            }
        }
    }

    /// Initializes a canonical Space row and its permanent root folder atomically.
    pub async fn create_space(&self, spec: CreateSpaceSpec) -> Result<SpaceRecord, PortError> {
        let inner = Arc::clone(&self.inner);
        let inner_work = Arc::clone(&self.inner);
        self.with_standalone_command(
            spec.space_id.clone(),
            None,
            move |(record, pending_grant): (SpaceRecord, PendingWriterEpochGuard)| {
                pending_grant.grant_and_finish();
                inner
                    .broadcast_hub
                    .publish(BroadcastSignal::CatalogChanged {
                        scope: record.scope.clone(),
                        lifecycle: record.space.lifecycle,
                    });
                Ok(record)
            },
            move |tx| {
                let inner_work = Arc::clone(&inner_work);
                Box::pin(async move {
                    let record = create_space_tx(tx, spec).await?;
                    let pending_grant = inner_work
                        .begin_pending_writer_epoch(&record.space.id, record.active_epoch);
                    Ok((record, pending_grant))
                })
            },
        )
        .await
    }

    pub async fn get_space(&self, space_id: &SpaceId) -> Result<SpaceRecord, PortError> {
        let id = space_id.clone();
        self.with_read_tx(|tx| {
            let id_cl = id.clone();
            Box::pin(async move { load_space_record(tx, &id_cl).await })
        })
        .await
    }

    /// Creates a canonical folder inside `spec.scope` (normalizing `parent = None` to `root_folder_id`).
    pub async fn create_folder(
        &self,
        spec: CreateFolderSpec,
    ) -> Result<(FolderRef, RevisionId, SpaceSeq), PortError> {
        self.create_folder_inner(spec, None).await
    }

    pub(crate) async fn create_folder_import(
        &self,
        spec: CreateFolderSpec,
        budget: &CallBudget,
        deadline: crate::domain::common::CommandDeadline,
        guard: crate::peers::archive_import::ImportFolderCommit,
    ) -> Result<(FolderRef, RevisionId, SpaceSeq), PortError> {
        self.create_folder_inner(spec, Some(((budget, deadline), guard)))
            .await
    }

    async fn create_folder_inner(
        &self,
        spec: CreateFolderSpec,
        import: Option<(
            (&CallBudget, crate::domain::common::CommandDeadline),
            crate::peers::archive_import::ImportFolderCommit,
        )>,
    ) -> Result<(FolderRef, RevisionId, SpaceSeq), PortError> {
        self.inner
            .check_writer_epoch(&spec.scope.space_id, spec.active_epoch)?;
        let slug_fold = normalize_slug_key(&spec.slug)?;
        validate_project_display_name(&spec.display_name)?;
        if spec.is_project && is_reserved_folder(&slug_fold) {
            return Err(DomainError::validation(ValidationReason::InvalidPathComponent).into());
        }
        let project_slug_fold = match (&spec.is_project, &spec.project_slug) {
            (false, None) => None,
            (true, Some(ps)) => Some(project_slug_key(ps)?),
            _ => return Err(DomainError::validation(ValidationReason::InvalidState).into()),
        };
        let ts = match spec.timestamp {
            Some(ts) => ts,
            None => now_utc_timestamp()?,
        };
        let (sec, nsec) = encode_timestamp_parts(ts);
        let rev_id = new_revision_id()?;
        let cmd_id = new_prefixed_hex_id("cmd_")?;
        let scope = spec.scope.clone();
        let active_epoch = spec.active_epoch;

        let (budget, import_guard) = import.unzip();
        let intent = PreparedWriteIntent {
            scope,
            active_epoch,
            idempotency: None,
            source_note_ids: Vec::new(),
            staged_bytes: 0,
            required_semantic_cut: None,
            execute: Box::new(move |tx, item_ctx| {
                Box::pin(async move {
                    let import_auth = if let Some(guard) = import_guard {
                        guard.fence.scope.check(&spec.scope)?;
                        let record = load_space_record(tx, &spec.scope.space_id).await?;
                        let until = guard.check_tx(tx, &record).await?;
                        item_ctx.guard_archive_commit(Some(guard.authority), until);
                        Some(guard.auth)
                    } else {
                        None
                    };
                    let parent_id = spec
                        .parent
                        .clone()
                        .unwrap_or_else(|| item_ctx.root_folder_id.clone());

                    if parent_id == spec.folder_id {
                        return Err(DomainError::validation(
                            ValidationReason::InvalidPathComponent,
                        )
                        .into());
                    }
                    if parent_id == item_ctx.root_folder_id
                        && matches!(
                            FolderName::classify(&slug_fold),
                            FolderName::ProjectAbilities | FolderName::Notarium
                        )
                    {
                        return Err(DomainError::validation(
                            ValidationReason::InvalidPathComponent,
                        )
                        .into());
                    }

                    // Verify parent exists in THIS Space, is Active, and stays within MAX_FOLDER_DEPTH (256).
                    ensure_active_folder_in_space(tx, &spec.scope.space_id, &parent_id).await?;
                    let parent_anc = crate::domain::common::load_folder_ancestry_tx(
                        tx,
                        &spec.scope.space_id,
                        &parent_id,
                        true,
                    )
                    .await?;
                    if spec.is_project {
                        if parent_anc.write_locked {
                            return Err(DomainError::SpaceReadOnly.into());
                        }
                        if item_ctx.space.kind == SpaceKind::Instance
                            || crate::domain::folders::contains_reserved_folder(
                                &parent_anc.folder_path,
                            )
                        {
                            return Err(
                                DomainError::validation(ValidationReason::InvalidState).into()
                            );
                        }
                    }
                    if parent_anc.ancestors.len() > crate::domain::common::MAX_FOLDER_DEPTH {
                        return Err(DomainError::validation(ValidationReason::InvalidState).into());
                    }

                    // Check folder_id uniqueness and active sibling Unicode NFC+casefold collision.
                    if folder_exists_in_space(tx, &spec.scope.space_id, &spec.folder_id).await?
                        || active_folder_sibling_exists(
                            tx,
                            &spec.scope.space_id,
                            &parent_id,
                            &slug_fold,
                        )
                        .await?
                    {
                        return Err(DomainError::PathConflict {
                            target: PathTarget {
                                space_id: spec.scope.space_id.clone(),
                                parent: Some(parent_id),
                                component: spec.slug.clone(),
                            },
                        }
                        .into());
                    }
                    crate::domain::common::check_folder_portable_note_collision_tx(
                        tx,
                        &item_ctx.space,
                        &item_ctx.root_folder_id,
                        import_auth.as_ref(),
                        &parent_id,
                        &spec.slug,
                        &slug_fold,
                        false,
                    )
                    .await?;

                    if let Some(pf) = &project_slug_fold
                        && active_project_slug_exists(tx, &spec.scope.space_id, pf).await?
                    {
                        return Err(DomainError::PathConflict {
                            target: PathTarget {
                                space_id: spec.scope.space_id.clone(),
                                parent: None,
                                component: spec.project_slug.clone().unwrap_or_default(),
                            },
                        }
                        .into());
                    }

                    let next_seq = item_ctx.alloc_next_seq()?;
                    let next_seq_i64 = next_seq.get() as i64;

                    let meta_bytes = RevisionMetadataEnvelope::v1(RevisionMetadataPayload::Folder(
                        FolderRevisionMetadata {
                            confirmation: None,
                            folder_id: spec.folder_id.clone(),
                            parent_folder_id: Some(parent_id.clone()),
                            is_root: false,
                            slug: spec.slug.clone(),
                            slug_fold: slug_fold.clone(),
                            display_name: spec.display_name.clone(),
                            is_project: spec.is_project,
                            project_slug: spec.project_slug.clone(),
                            project_archived: false,
                            root_project_display_name: None,
                            description: None,
                            cover_note_id: None,
                            write_locked: false,
                            lifecycle: Lifecycle::Active,
                        },
                    ))
                    .encode()?;

                    let is_proj_int: i32 = i32::from(spec.is_project);
                    let project_marked_seq: Option<i64> = spec.is_project.then_some(next_seq_i64);
                    match tx {
                        BackendConn::Sqlite(conn) => {
                            sqlx::query(
                                "INSERT INTO folder_heads (
                                    space_id, folder_id, parent_folder_id, is_root, slug, slug_fold,
                                    display_name, is_project, project_slug, project_slug_fold,
                                    project_marked_seq, description, cover_note_id, write_lock_json, lifecycle_state,
                                    rev_seq, head_rev_id, created_seq, updated_seq,
                                    updated_at_sec, updated_at_nsec
                                ) VALUES (?, ?, ?, 0, ?, ?, ?, ?, ?, ?, ?, NULL, NULL, NULL, 'active', ?, ?, ?, ?, ?, ?)",
                            )
                            .bind(spec.scope.space_id.as_str())
                            .bind(spec.folder_id.as_str())
                            .bind(parent_id.as_str())
                            .bind(&spec.slug)
                            .bind(&slug_fold)
                            .bind(&spec.display_name)
                            .bind(is_proj_int)
                            .bind(spec.project_slug.as_deref())
                            .bind(project_slug_fold.as_deref())
                            .bind(project_marked_seq)
                            .bind(next_seq_i64)
                            .bind(rev_id.as_str())
                            .bind(next_seq_i64)
                            .bind(next_seq_i64)
                            .bind(sec)
                            .bind(nsec)
                            .execute(&mut **conn)
                            .await
                            .map_err(|err| {
                                internal_not_committed("sqlite_insert_folder", err.to_string())
                            })?;
                        }
                        BackendConn::Postgres(conn) => {
                            sqlx::query(
                                "INSERT INTO folder_heads (
                                    space_id, folder_id, parent_folder_id, is_root, slug, slug_fold,
                                    display_name, is_project, project_slug, project_slug_fold,
                                    project_marked_seq, description, cover_note_id, write_lock_json, lifecycle_state,
                                    rev_seq, head_rev_id, created_seq, updated_seq,
                                    updated_at_sec, updated_at_nsec
                                ) VALUES ($1, $2, $3, 0, $4, $5, $6, $7, $8, $9, $10, NULL, NULL, NULL, 'active', $11, $12, $11, $11, $13, $14)",
                            )
                            .bind(spec.scope.space_id.as_str())
                            .bind(spec.folder_id.as_str())
                            .bind(parent_id.as_str())
                            .bind(&spec.slug)
                            .bind(&slug_fold)
                            .bind(&spec.display_name)
                            .bind(is_proj_int)
                            .bind(spec.project_slug.as_deref())
                            .bind(project_slug_fold.as_deref())
                            .bind(project_marked_seq)
                            .bind(next_seq_i64)
                            .bind(rev_id.as_str())
                            .bind(sec)
                            .bind(nsec)
                            .execute(&mut **conn)
                            .await
                            .map_err(|err| {
                                internal_not_committed("pg_insert_folder", err.to_string())
                            })?;
                        }
                    }

                    insert_revision_row(
                        tx,
                        &spec.scope,
                        &rev_id,
                        "folder",
                        spec.folder_id.as_str(),
                        next_seq,
                        next_seq,
                        None,
                        None,
                        None,
                        &meta_bytes,
                        &spec.actor,
                        None,
                        ts,
                    )
                    .await?;

                    let out = (
                        FolderRef {
                            space_id: spec.scope.space_id,
                            folder_id: spec.folder_id.clone(),
                        },
                        rev_id.clone(),
                        next_seq,
                    );
                    let response_bytes = CanonicalStore::encode_command_outcome(&out)?;
                    Ok(ItemCommitArtifacts {
                        command_id: cmd_id,
                        command_kind: "create_folder".to_owned(),
                        events: vec![BatchEventDraft {
                            space_seq: next_seq,
                            entity_type: "folder".to_owned(),
                            entity_id: spec.folder_id.as_str().to_owned(),
                            op_kind: "create".to_owned(),
                            rev_id,
                            lifecycle: Lifecycle::Active,
                            doc_class: None,
                            folder_effects: notarium_core::ports::FolderChangeEffects::none(),
                        }],
                        change_payload: None,
                        receipt_detail_blob: None,
                        receipt_sanitized_blob: response_bytes.clone(),
                        receipt_owner_note_ids: Vec::new(),
                        response_bytes,
                        receipt_only: false,
                    })
                })
            }),
        };
        if let Some((budget, deadline)) = budget {
            return self.submit_archive_command(budget, deadline, intent).await;
        }
        let budget = crate::writer::internal_unbounded_budget();
        let deadline = deadline_after(tokio::time::Instant::now(), budget.remaining);
        self.submit_write_command_until(&budget, deadline, intent, None)
            .await
    }

    /// Sets a non-root folder's lifecycle (`Trash` or `Restore`), preserving active-sibling uniqueness.
    #[allow(clippy::too_many_arguments)]
    pub async fn set_folder_lifecycle(
        &self,
        scope: &HistoryScope,
        active_epoch: LeaseEpoch,
        folder_id: &FolderId,
        expected_revision: &RevisionId,
        target_lifecycle: Lifecycle,
        actor: &PrincipalId,
        timestamp: Option<Timestamp>,
    ) -> Result<(RevisionId, SpaceSeq), PortError> {
        self.inner
            .check_writer_epoch(&scope.space_id, active_epoch)?;
        if target_lifecycle == Lifecycle::Purged {
            return Err(DomainError::validation(ValidationReason::InvalidState).into());
        }
        let ts = match timestamp {
            Some(ts) => ts,
            None => now_utc_timestamp()?,
        };
        let (sec, nsec) = encode_timestamp_parts(ts);
        let new_rev = new_revision_id()?;
        let cmd_id = new_prefixed_hex_id("cmd_")?;
        let scope_cl = scope.clone();
        let folder_cl = folder_id.clone();
        let expected_cl = expected_revision.clone();
        let actor_cl = actor.clone();

        let intent = PreparedWriteIntent {
            scope: scope.clone(),
            active_epoch,
            idempotency: None,
            source_note_ids: Vec::new(),
            staged_bytes: 0,
            required_semantic_cut: None,
            execute: Box::new(move |tx, item_ctx| {
                Box::pin(async move {
                    if folder_cl == item_ctx.root_folder_id {
                        return Err(DomainError::validation(ValidationReason::InvalidState).into());
                    }
                    let folder_row =
                        load_folder_head_row(tx, &scope_cl.space_id, &folder_cl).await?;
                    if folder_row.is_root {
                        return Err(DomainError::validation(ValidationReason::InvalidState).into());
                    }
                    if folder_row.head_rev_id != expected_cl {
                        return Err(DomainError::RevisionConflict {
                            current: folder_row.head_rev_id,
                            lineage: None,
                        }
                        .into());
                    }

                    let parent_id = folder_row.parent_folder_id.clone().ok_or_else(|| {
                        internal_not_committed(
                            "non_root_missing_parent",
                            "non-root folder missing parent",
                        )
                    })?;

                    let op_kind = match (folder_row.lifecycle, target_lifecycle) {
                        (Lifecycle::Active, Lifecycle::Trashed) => {
                            let has_open_room: Option<i32> = match tx {
                                BackendConn::Sqlite(conn) => sqlx::query_scalar(
                                    "WITH RECURSIVE sub(folder_id, depth) AS (
                                         SELECT folder_id, 0 FROM folder_heads
                                          WHERE space_id = ?1 AND folder_id = ?2
                                         UNION ALL
                                         SELECT f.folder_id, s.depth + 1 FROM sub s
                                         CROSS JOIN folder_heads f
                                          WHERE f.space_id = ?1 AND f.parent_folder_id = s.folder_id AND s.depth < 257
                                     )
                                     SELECT 1 FROM sub s
                                     CROSS JOIN note_heads n
                                     CROSS JOIN collab_sessions c
                                     WHERE n.space_id = ?1 AND n.parent_folder_id = s.folder_id
                                       AND c.space_id = ?1 AND c.note_id = n.note_id
                                       AND c.room_state IN ('active', 'fenced')
                                     LIMIT 1",
                                )
                                .bind(scope_cl.space_id.as_str())
                                .bind(folder_cl.as_str())
                                .fetch_optional(&mut **conn)
                                .await
                                .map_err(|err| {
                                    internal_not_committed(
                                        "sqlite_check_folder_rooms",
                                        err.to_string(),
                                    )
                                })?,
                                BackendConn::Postgres(conn) => sqlx::query_scalar(
                                    "WITH RECURSIVE sub(folder_id, depth) AS (
                                         SELECT folder_id, 0 FROM folder_heads
                                          WHERE space_id = $1 AND folder_id = $2
                                         UNION ALL
                                         SELECT f.folder_id, s.depth + 1 FROM folder_heads f
                                         JOIN sub s ON f.parent_folder_id = s.folder_id
                                          WHERE f.space_id = $1 AND s.depth < 257
                                     )
                                     SELECT 1 FROM sub s
                                     JOIN note_heads n
                                       ON n.space_id = $1 AND n.parent_folder_id = s.folder_id
                                     JOIN collab_sessions c
                                       ON c.space_id = $1 AND c.note_id = n.note_id
                                     WHERE c.room_state IN ('active', 'fenced')
                                     LIMIT 1",
                                )
                                .bind(scope_cl.space_id.as_str())
                                .bind(folder_cl.as_str())
                                .fetch_optional(&mut **conn)
                                .await
                                .map_err(|err| {
                                    internal_not_committed(
                                        "pg_check_folder_rooms",
                                        err.to_string(),
                                    )
                                })?,
                            };
                            if has_open_room.is_some() {
                                return Err(unavailable_retryable(
                                    "trash_folder_blocked_by_active_room",
                                    "cannot trash folder while a descendant note has an active or fenced collaboration room",
                                    Duration::from_millis(50),
                                ));
                            }
                            "trash"
                        }
                        (Lifecycle::Trashed, Lifecycle::Active) => {
                            ensure_active_folder_in_space(tx, &scope_cl.space_id, &parent_id)
                                .await?;
                            let parent_anc = crate::domain::common::load_folder_ancestry_tx(
                                tx,
                                &scope_cl.space_id,
                                &parent_id,
                                true,
                            )
                            .await?;
                            let restored_depth = parent_anc.ancestors.len();
                            if restored_depth > crate::domain::common::MAX_FOLDER_DEPTH
                                || crate::domain::folders::subtree_reaches_depth_tx(
                                    tx,
                                    &scope_cl.space_id,
                                    &folder_cl,
                                    crate::domain::common::MAX_FOLDER_DEPTH - restored_depth + 1,
                                )
                                .await?
                            {
                                return Err(DomainError::validation(
                                    ValidationReason::InvalidState,
                                )
                                .into());
                            }
                            if active_folder_sibling_exists(
                                tx,
                                &scope_cl.space_id,
                                &parent_id,
                                &folder_row.slug_fold,
                            )
                            .await?
                            {
                                return Err(DomainError::PathConflict {
                                    target: PathTarget {
                                        space_id: scope_cl.space_id.clone(),
                                        parent: Some(parent_id),
                                        component: folder_row.slug,
                                    },
                                }
                                .into());
                            }
                            crate::domain::common::check_folder_portable_note_collision_tx(
                                tx,
                                &item_ctx.space,
                                &item_ctx.root_folder_id,
                                None,
                                &parent_id,
                                &folder_row.slug,
                                &folder_row.slug_fold,
                                false,
                            )
                            .await?;
                            if let Some(proj_fold) = &folder_row.project_slug_fold
                                && active_project_slug_exists(tx, &scope_cl.space_id, proj_fold)
                                    .await?
                            {
                                return Err(DomainError::PathConflict {
                                    target: PathTarget {
                                        space_id: scope_cl.space_id.clone(),
                                        parent: None,
                                        component: folder_row.project_slug.unwrap_or_default(),
                                    },
                                }
                                .into());
                            }
                            let cap = notarium_core::ports::MAX_ABILITIES_PER_FOLDER;
                            let parent_row =
                                load_folder_head_row(tx, &scope_cl.space_id, &parent_id).await?;
                            let parent_is_root = parent_id == item_ctx.root_folder_id;
                            let restoring_ability_dir = (parent_is_root
                                && folder_row.slug_fold
                                    == notarium_syntax::ability::ABILITIES_FOLDER_SLUG)
                                || (item_ctx.space.kind != SpaceKind::Instance
                                    && parent_row.is_project
                                    && folder_row.slug_fold
                                        == notarium_syntax::ability::project_abilities_folder_slug(
                                            parent_is_root,
                                        ));
                            if restoring_ability_dir
                                && crate::domain::common::count_active_skill_notes_capped_tx(
                                    tx,
                                    &scope_cl.space_id,
                                    &folder_cl,
                                    None,
                                    cap + 1,
                                )
                                .await?
                                    > cap
                            {
                                return Err(DomainError::validation(
                                    ValidationReason::BudgetExceeded,
                                )
                                .into());
                            }
                            if folder_row.is_project && item_ctx.space.kind != SpaceKind::Instance {
                                let ability_dir: Option<String> = match tx {
                                    BackendConn::Sqlite(conn) => sqlx::query_scalar(
                                        "SELECT folder_id FROM folder_heads
                                          WHERE space_id = ?1 AND parent_folder_id = ?2
                                            AND slug_fold = ?3 AND lifecycle_state = 'active'
                                          LIMIT 1",
                                    )
                                    .bind(scope_cl.space_id.as_str())
                                    .bind(folder_cl.as_str())
                                    .bind(notarium_syntax::ability::ABILITIES_FOLDER_SLUG)
                                    .fetch_optional(&mut **conn)
                                    .await
                                    .map_err(|err| {
                                        internal_not_committed(
                                            "sqlite_restore_project_abilities_dir",
                                            err.to_string(),
                                        )
                                    })?,
                                    BackendConn::Postgres(conn) => sqlx::query_scalar(
                                        "SELECT folder_id FROM folder_heads
                                          WHERE space_id = $1 AND parent_folder_id = $2
                                            AND slug_fold = $3 AND lifecycle_state = 'active'
                                          LIMIT 1",
                                    )
                                    .bind(scope_cl.space_id.as_str())
                                    .bind(folder_cl.as_str())
                                    .bind(notarium_syntax::ability::ABILITIES_FOLDER_SLUG)
                                    .fetch_optional(&mut **conn)
                                    .await
                                    .map_err(|err| {
                                        pg_read_error("pg_restore_project_abilities_dir", err)
                                    })?,
                                };
                                if let Some(dir_raw) = ability_dir {
                                    let dir_id = FolderId::parse(&dir_raw)?;
                                    if crate::domain::common::count_active_skill_notes_capped_tx(
                                        tx,
                                        &scope_cl.space_id,
                                        &dir_id,
                                        None,
                                        cap + 1,
                                    )
                                    .await?
                                        > cap
                                    {
                                        return Err(DomainError::validation(
                                            ValidationReason::BudgetExceeded,
                                        )
                                        .into());
                                    }
                                }
                            }
                            "restore"
                        }
                        _ => {
                            return Err(
                                DomainError::validation(ValidationReason::InvalidState).into()
                            );
                        }
                    };

                    let next_seq = item_ctx.alloc_next_seq()?;
                    let next_seq_i64 = next_seq.get() as i64;

                    let lc_str = lifecycle_to_db(target_lifecycle);
                    match tx {
                        BackendConn::Sqlite(conn) => {
                            sqlx::query(
                                "UPDATE folder_heads
                                 SET lifecycle_state = ?, rev_seq = ?, head_rev_id = ?, updated_seq = ?,
                                     updated_at_sec = ?, updated_at_nsec = ?
                                 WHERE space_id = ? AND folder_id = ?",
                            )
                            .bind(lc_str)
                            .bind(next_seq_i64)
                            .bind(new_rev.as_str())
                            .bind(next_seq_i64)
                            .bind(sec)
                            .bind(nsec)
                            .bind(scope_cl.space_id.as_str())
                            .bind(folder_cl.as_str())
                            .execute(&mut **conn)
                            .await
                            .map_err(|err| {
                                internal_not_committed("sqlite_update_folder_lc", err.to_string())
                            })?;
                        }
                        BackendConn::Postgres(conn) => {
                            sqlx::query(
                                "UPDATE folder_heads
                                 SET lifecycle_state = $1, rev_seq = $2, head_rev_id = $3, updated_seq = $2,
                                     updated_at_sec = $4, updated_at_nsec = $5
                                 WHERE space_id = $6 AND folder_id = $7",
                            )
                            .bind(lc_str)
                            .bind(next_seq_i64)
                            .bind(new_rev.as_str())
                            .bind(sec)
                            .bind(nsec)
                            .bind(scope_cl.space_id.as_str())
                            .bind(folder_cl.as_str())
                            .execute(&mut **conn)
                            .await
                            .map_err(|err| {
                                internal_not_committed("pg_update_folder_lc", err.to_string())
                            })?;
                        }
                    }

                    let folder_is_project = folder_row.is_project;
                    let meta_bytes = RevisionMetadataEnvelope::v1(RevisionMetadataPayload::Folder(
                        FolderRevisionMetadata {
                            lifecycle: target_lifecycle,
                            ..folder_row.into()
                        },
                    ))
                    .encode()?;

                    insert_revision_row(
                        tx,
                        &scope_cl,
                        &new_rev,
                        "folder",
                        folder_cl.as_str(),
                        next_seq,
                        next_seq,
                        Some(&expected_cl),
                        None,
                        None,
                        &meta_bytes,
                        &actor_cl,
                        None,
                        ts,
                    )
                    .await?;

                    let out = (new_rev.clone(), next_seq);
                    let response_bytes = CanonicalStore::encode_command_outcome(&out)?;
                    Ok(ItemCommitArtifacts {
                        command_id: cmd_id,
                        command_kind: "set_folder_lifecycle".to_owned(),
                        events: vec![BatchEventDraft {
                            space_seq: next_seq,
                            entity_type: "folder".to_owned(),
                            entity_id: folder_cl.as_str().to_owned(),
                            op_kind: op_kind.to_owned(),
                            rev_id: new_rev,
                            lifecycle: target_lifecycle,
                            doc_class: None,
                            folder_effects: notarium_core::ports::FolderChangeEffects {
                                physical_path_changed: true,
                                project_boundary_changed: folder_is_project,
                                project_metadata_changed: false,
                            },
                        }],
                        change_payload: None,
                        receipt_detail_blob: None,
                        receipt_sanitized_blob: response_bytes.clone(),
                        receipt_owner_note_ids: Vec::new(),
                        response_bytes,
                        receipt_only: false,
                    })
                })
            }),
        };
        let budget = crate::writer::internal_unbounded_budget();
        let deadline = deadline_after(tokio::time::Instant::now(), budget.remaining);
        self.submit_write_command_until(&budget, deadline, intent, None)
            .await
    }

    /// Reads an entity's immutable revision snapshot at a validated command-end cutoff (`visibility_seq <= cutoff`).
    pub async fn read_entity_revision_at_cutoff(
        &self,
        scope: &HistoryScope,
        entity_type: &str,
        entity_key: &str,
        cutoff: Option<SpaceSeq>,
    ) -> Result<Option<StoredRevisionRecord>, PortError> {
        let scope_cl = scope.clone();
        let et_cl = entity_type.to_owned();
        let ek_cl = entity_key.to_owned();
        self.with_read_tx(|tx| {
            Box::pin(async move {
                let valid_cutoff = validate_snapshot_cutoff_tx(tx, &scope_cl, cutoff).await?;
                read_immutable_revision_tx(tx, &scope_cl, &et_cl, &ek_cl, valid_cutoff).await
            })
        })
        .await
    }

    /// Returns the number of tasks currently parked in `PendingLocalGrant` wait loops.
    #[cfg(feature = "test-support")]
    pub fn pending_writer_waiters(&self) -> usize {
        self.inner.pending_writer_waiters.load(Ordering::Acquire)
    }

    /// Returns the SQL query plan for the immutable `visibility_seq <= cutoff` query to certify index selection.
    #[cfg(feature = "test-support")]
    pub async fn explain_immutable_revision_query_plan(
        &self,
        space_id: &SpaceId,
        entity_type: &str,
        entity_key: &str,
        cutoff: SpaceSeq,
    ) -> Result<String, PortError> {
        let sid = space_id.clone();
        let et = entity_type.to_owned();
        let ek = entity_key.to_owned();
        let cut_i64 = cutoff.get() as i64;

        self.with_read_tx(|tx| {
            Box::pin(async move {
                match tx {
                    BackendConn::Sqlite(conn) => {
                        let rows = sqlx::query(
                            "EXPLAIN QUERY PLAN
                             SELECT rev_id, space_seq, visibility_seq, content_blake3, metadata_msgpack,
                                    actor_id, agent_run_id, restored_from_rev_id, created_at_sec, created_at_nsec
                             FROM revisions
                             WHERE space_id = ? AND entity_type = ? AND entity_key = ? AND visibility_seq <= ?
                             ORDER BY visibility_seq DESC, space_seq DESC
                             LIMIT 1",
                        )
                        .bind(sid.as_str())
                        .bind(&et)
                        .bind(&ek)
                        .bind(cut_i64)
                        .fetch_all(&mut **conn)
                        .await
                        .map_err(|err| internal_not_committed("sqlite_explain_plan", err.to_string()))?;

                        let mut lines = Vec::with_capacity(rows.len());
                        for row in rows {
                            let detail: String = row.get("detail");
                            lines.push(detail);
                        }
                        Ok(lines.join("\n"))
                    }
                    BackendConn::Postgres(conn) => {
                        // Disable seqscan on tiny empty/few-row test tables so PG shows its chosen index path.
                        sqlx::query("SET LOCAL enable_seqscan = off")
                            .execute(&mut **conn)
                            .await
                            .map_err(|err| internal_not_committed("pg_disable_seqscan", err.to_string()))?;

                        let rows: Vec<String> = sqlx::query_scalar(
                            "EXPLAIN (COSTS OFF)
                             SELECT rev_id, space_seq, visibility_seq, content_blake3, metadata_msgpack,
                                    actor_id, agent_run_id, restored_from_rev_id, created_at_sec, created_at_nsec
                             FROM revisions
                             WHERE space_id = $1 AND entity_type = $2 AND entity_key = $3 AND visibility_seq <= $4
                             ORDER BY visibility_seq DESC, space_seq DESC
                             LIMIT 1",
                        )
                        .bind(sid.as_str())
                        .bind(&et)
                        .bind(&ek)
                        .bind(cut_i64)
                        .fetch_all(&mut **conn)
                        .await
                        .map_err(|err| internal_not_committed("pg_explain_plan", err.to_string()))?;

                        Ok(rows.join("\n"))
                    }
                }
            })
        })
        .await
    }
}

#[derive(Clone, Debug)]
pub(crate) struct FolderHeadRow {
    pub folder_id: FolderId,
    pub parent_folder_id: Option<FolderId>,
    pub is_root: bool,
    pub slug: String,
    pub slug_fold: String,
    pub display_name: String,
    pub is_project: bool,
    pub project_slug: Option<String>,
    pub project_slug_fold: Option<String>,
    pub project_archived: bool,
    pub root_project_display_name: Option<String>,
    pub description: Option<String>,
    pub cover_note_id: Option<NoteId>,
    pub write_locked: bool,
    pub lifecycle: Lifecycle,
    pub head_rev_id: RevisionId,
    pub updated_seq: Option<SpaceSeq>,
}

/// Every edit starts with the complete current metadata, including project
/// state when changing unrelated fields such as the cover or write lock.
impl From<FolderHeadRow> for FolderRevisionMetadata {
    fn from(row: FolderHeadRow) -> Self {
        Self {
            confirmation: None,
            folder_id: row.folder_id,
            parent_folder_id: row.parent_folder_id,
            is_root: row.is_root,
            slug: row.slug,
            slug_fold: row.slug_fold,
            display_name: row.display_name,
            is_project: row.is_project,
            project_slug: row.project_slug,
            project_archived: row.project_archived,
            root_project_display_name: row.root_project_display_name,
            description: row.description,
            cover_note_id: row.cover_note_id,
            write_locked: row.write_locked,
            lifecycle: row.lifecycle,
        }
    }
}

async fn fetch_space_by_id_or_slug(
    tx: &mut BackendConn<'_>,
    space_id: &SpaceId,
    slug_fold: &str,
) -> Result<bool, PortError> {
    let exists: Option<i64> =
        match tx {
            BackendConn::Sqlite(conn) => sqlx::query_scalar(
                "SELECT 1 FROM spaces WHERE space_id = ? OR slug_fold = ? LIMIT 1",
            )
            .bind(space_id.as_str())
            .bind(slug_fold)
            .fetch_optional(&mut **conn)
            .await
            .map_err(|err| internal_not_committed("sqlite_check_space_exists", err.to_string()))?,
            BackendConn::Postgres(conn) => sqlx::query_scalar(
                "SELECT 1::BIGINT FROM spaces WHERE space_id = $1 OR slug_fold = $2 LIMIT 1",
            )
            .bind(space_id.as_str())
            .bind(slug_fold)
            .fetch_optional(&mut **conn)
            .await
            .map_err(|err| internal_not_committed("pg_check_space_exists", err.to_string()))?,
        };
    Ok(exists.is_some())
}

pub(crate) async fn create_space_tx(
    tx: &mut BackendConn<'_>,
    spec: CreateSpaceSpec,
) -> Result<SpaceRecord, PortError> {
    let slug_fold = normalize_slug_key(&spec.slug)?;
    let created_at = match spec.created_at {
        Some(ts) => ts,
        None => now_utc_timestamp()?,
    };
    let (sec, nsec) = encode_timestamp_parts(created_at);
    let root_rev_id = new_revision_id()?;
    let root_meta =
        RevisionMetadataEnvelope::v1(RevisionMetadataPayload::Folder(FolderRevisionMetadata {
            confirmation: None,
            folder_id: spec.root_folder_id.clone(),
            parent_folder_id: None,
            is_root: true,
            slug: "root".to_owned(),
            slug_fold: "root".to_owned(),
            display_name: "/".to_owned(),
            is_project: false,
            project_slug: None,
            project_archived: false,
            root_project_display_name: None,
            description: None,
            cover_note_id: None,
            write_locked: false,
            lifecycle: Lifecycle::Active,
        }))
        .encode()?;

    let kind_str = match spec.kind {
        SpaceKind::Personal => "personal",
        SpaceKind::Shared => "shared",
        SpaceKind::Instance => "instance",
    };
    let active_epoch_i64 = spec.active_epoch.get() as i64;
    let last_seq_i64 = spec.initial_last_seq.get() as i64;

    if let BackendConn::Postgres(conn) = tx {
        // A new Space has no row to lock yet. Lock identity before slug in
        // both creation paths so conflicting inserts report PathConflict.
        sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 2831101))")
            .bind(spec.space_id.as_str())
            .execute(&mut **conn)
            .await
            .map_err(|e| internal_not_committed("lock_space_id", e.to_string()))?;
        sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 2831102))")
            .bind(&slug_fold)
            .execute(&mut **conn)
            .await
            .map_err(|e| internal_not_committed("lock_space_slug", e.to_string()))?;
    }
    let existing = fetch_space_by_id_or_slug(tx, &spec.space_id, &slug_fold).await?;
    if existing {
        return Err(DomainError::PathConflict {
            target: PathTarget {
                space_id: spec.space_id.clone(),
                parent: None,
                component: spec.slug.clone(),
            },
        }
        .into());
    }

    match tx {
        BackendConn::Sqlite(conn) => {
            sqlx::query(
                "INSERT INTO spaces (
                        space_id, history_incarnation, root_folder_id, slug, slug_fold,
                        space_kind, owner_id, lifecycle_state, active_epoch, last_seq,
                        settings_json, created_at_sec, created_at_nsec
                    ) VALUES (?, ?, ?, ?, ?, ?, ?, 'active', ?, ?, '{}', ?, ?)",
            )
            .bind(spec.space_id.as_str())
            .bind(spec.incarnation.as_bytes().as_slice())
            .bind(spec.root_folder_id.as_str())
            .bind(&spec.slug)
            .bind(&slug_fold)
            .bind(kind_str)
            .bind(spec.owner.as_str())
            .bind(active_epoch_i64)
            .bind(last_seq_i64)
            .bind(sec)
            .bind(nsec)
            .execute(&mut **conn)
            .await
            .map_err(|err| internal_not_committed("sqlite_insert_space", err.to_string()))?;

            sqlx::query(
                    "INSERT INTO folder_heads (
                        space_id, folder_id, parent_folder_id, is_root, slug, slug_fold,
                        display_name, is_project, project_slug, project_slug_fold,
                        description, cover_note_id, write_lock_json, lifecycle_state,
                        rev_seq, head_rev_id, created_seq, updated_seq,
                        updated_at_sec, updated_at_nsec
                    ) VALUES (?, ?, NULL, 1, 'root', 'root', '/', 0, NULL, NULL, NULL, NULL, NULL, 'active', 0, ?, 0, 0, ?, ?)",
                )
                .bind(spec.space_id.as_str())
                .bind(spec.root_folder_id.as_str())
                .bind(root_rev_id.as_str())
                .bind(sec)
                .bind(nsec)
                .execute(&mut **conn)
                .await
                .map_err(|err| internal_not_committed("sqlite_insert_root_folder", err.to_string()))?;

            sqlx::query(
                    "INSERT INTO revisions (
                        space_id, history_incarnation, rev_id, entity_type, entity_key,
                        space_seq, visibility_seq, parent_rev_id, their_rev_id,
                        restored_from_rev_id, content_blake3, metadata_msgpack,
                        patch_meta_json, actor_id, session_id, agent_run_id,
                        quarantine_reason, created_at_sec, created_at_nsec
                    ) VALUES (?, ?, ?, 'folder', ?, 0, 0, NULL, NULL, NULL, NULL, ?, NULL, ?, NULL, NULL, NULL, ?, ?)",
                )
                .bind(spec.space_id.as_str())
                .bind(spec.incarnation.as_bytes().as_slice())
                .bind(root_rev_id.as_str())
                .bind(spec.root_folder_id.as_str())
                .bind(&root_meta)
                .bind(spec.owner.as_str())
                .bind(sec)
                .bind(nsec)
                .execute(&mut **conn)
                .await
                .map_err(|err| internal_not_committed("sqlite_insert_root_rev", err.to_string()))?;
        }
        BackendConn::Postgres(conn) => {
            sqlx::query(
                "INSERT INTO spaces (
                        space_id, history_incarnation, root_folder_id, slug, slug_fold,
                        space_kind, owner_id, lifecycle_state, active_epoch, last_seq,
                        settings_json, created_at_sec, created_at_nsec
                    ) VALUES ($1, $2, $3, $4, $5, $6, $7, 'active', $8, $9, '{}', $10, $11)",
            )
            .bind(spec.space_id.as_str())
            .bind(spec.incarnation.as_bytes().as_slice())
            .bind(spec.root_folder_id.as_str())
            .bind(&spec.slug)
            .bind(&slug_fold)
            .bind(kind_str)
            .bind(spec.owner.as_str())
            .bind(active_epoch_i64)
            .bind(last_seq_i64)
            .bind(sec)
            .bind(nsec)
            .execute(&mut **conn)
            .await
            .map_err(|err| internal_not_committed("pg_insert_space", err.to_string()))?;

            sqlx::query(
                    "INSERT INTO folder_heads (
                        space_id, folder_id, parent_folder_id, is_root, slug, slug_fold,
                        display_name, is_project, project_slug, project_slug_fold,
                        description, cover_note_id, write_lock_json, lifecycle_state,
                        rev_seq, head_rev_id, created_seq, updated_seq,
                        updated_at_sec, updated_at_nsec
                    ) VALUES ($1, $2, NULL, 1, 'root', 'root', '/', 0, NULL, NULL, NULL, NULL, NULL, 'active', 0, $3, 0, 0, $4, $5)",
                )
                .bind(spec.space_id.as_str())
                .bind(spec.root_folder_id.as_str())
                .bind(root_rev_id.as_str())
                .bind(sec)
                .bind(nsec)
                .execute(&mut **conn)
                .await
                .map_err(|err| internal_not_committed("pg_insert_root_folder", err.to_string()))?;

            sqlx::query(
                    "INSERT INTO revisions (
                        space_id, history_incarnation, rev_id, entity_type, entity_key,
                        space_seq, visibility_seq, parent_rev_id, their_rev_id,
                        restored_from_rev_id, content_blake3, metadata_msgpack,
                        patch_meta_json, actor_id, session_id, agent_run_id,
                        quarantine_reason, created_at_sec, created_at_nsec
                    ) VALUES ($1, $2, $3, 'folder', $4, 0, 0, NULL, NULL, NULL, NULL, $5, NULL, $6, NULL, NULL, NULL, $7, $8)",
                )
                .bind(spec.space_id.as_str())
                .bind(spec.incarnation.as_bytes().as_slice())
                .bind(root_rev_id.as_str())
                .bind(spec.root_folder_id.as_str())
                .bind(&root_meta)
                .bind(spec.owner.as_str())
                .bind(sec)
                .bind(nsec)
                .execute(&mut **conn)
                .await
                .map_err(|err| internal_not_committed("pg_insert_root_rev", err.to_string()))?;
        }
    }

    Ok(SpaceRecord {
        space: Space {
            id: spec.space_id.clone(),
            lifecycle: SpaceLifecycle::Active,
            kind: spec.kind,
        },
        scope: HistoryScope {
            space_id: spec.space_id,
            incarnation: spec.incarnation,
        },
        root_folder_id: spec.root_folder_id,
        slug: spec.slug,
        owner: spec.owner,
        active_epoch: spec.active_epoch,
        last_seq: spec.initial_last_seq,
        created_at,
    })
}

pub(crate) async fn load_space_record(
    tx: &mut BackendConn<'_>,
    space_id: &SpaceId,
) -> Result<SpaceRecord, PortError> {
    let (
        inc_bytes,
        root_raw,
        slug,
        kind_raw,
        owner_raw,
        lc_raw,
        active_epoch_raw,
        last_seq_raw,
        sec,
        nsec,
    ): (
        Vec<u8>,
        String,
        String,
        String,
        String,
        String,
        i64,
        i64,
        i64,
        i32,
    ) = match tx {
        BackendConn::Sqlite(conn) => {
            let row = sqlx::query(
                "SELECT history_incarnation, root_folder_id, slug, space_kind, owner_id,
                        lifecycle_state, active_epoch, last_seq, created_at_sec, created_at_nsec
                 FROM spaces WHERE space_id = ?",
            )
            .bind(space_id.as_str())
            .fetch_optional(&mut **conn)
            .await
            .map_err(|err| crate::codec::sql_not_committed("sqlite_load_space", err))?
            .ok_or(DomainError::ResourceNotFound)?;
            (
                row.get("history_incarnation"),
                row.get("root_folder_id"),
                row.get("slug"),
                row.get("space_kind"),
                row.get("owner_id"),
                row.get("lifecycle_state"),
                row.get("active_epoch"),
                row.get("last_seq"),
                row.get("created_at_sec"),
                row.get::<i64, _>("created_at_nsec") as i32,
            )
        }
        BackendConn::Postgres(conn) => {
            let row = sqlx::query(
                "SELECT history_incarnation, root_folder_id, slug, space_kind, owner_id,
                        lifecycle_state, active_epoch, last_seq, created_at_sec, created_at_nsec
                 FROM spaces WHERE space_id = $1",
            )
            .bind(space_id.as_str())
            .fetch_optional(&mut **conn)
            .await
            .map_err(|err| pg_read_error("pg_load_space", err))?
            .ok_or(DomainError::ResourceNotFound)?;
            (
                row.get("history_incarnation"),
                row.get("root_folder_id"),
                row.get("slug"),
                row.get("space_kind"),
                row.get("owner_id"),
                row.get("lifecycle_state"),
                row.get("active_epoch"),
                row.get("last_seq"),
                row.get("created_at_sec"),
                row.get("created_at_nsec"),
            )
        }
    };

    let inc_arr: [u8; 16] = inc_bytes
        .try_into()
        .map_err(|_| internal_not_committed("corrupt_incarnation", "incarnation not 16 bytes"))?;
    let incarnation = HistoryIncarnation::from_bytes(inc_arr);
    let root_folder_id = FolderId::parse(&root_raw)
        .map_err(|_| internal_not_committed("corrupt_root_folder", "invalid root_folder_id"))?;
    let owner = PrincipalId::parse(&owner_raw)
        .map_err(|_| internal_not_committed("corrupt_owner_id", "invalid owner_id"))?;
    let kind = match kind_raw.as_str() {
        "personal" => SpaceKind::Personal,
        "shared" => SpaceKind::Shared,
        "instance" => SpaceKind::Instance,
        other => {
            return Err(internal_not_committed(
                "corrupt_space_kind",
                format!("unexpected space_kind '{other}'"),
            ));
        }
    };
    let lifecycle = match lc_raw.as_str() {
        "active" => SpaceLifecycle::Active,
        "closing" => SpaceLifecycle::Closing,
        "archived" => SpaceLifecycle::Archived,
        other => {
            return Err(internal_not_committed(
                "corrupt_space_lifecycle",
                format!("unexpected space lifecycle '{other}'"),
            ));
        }
    };
    let active_epoch = LeaseEpoch::new(
        u64::try_from(active_epoch_raw)
            .map_err(|_| internal_not_committed("corrupt_epoch", "negative active_epoch"))?,
    )?;
    let last_seq = i64_to_space_seq(last_seq_raw)?;
    let created_at = decode_timestamp_parts(sec, nsec)?;

    Ok(SpaceRecord {
        space: Space {
            id: space_id.clone(),
            lifecycle,
            kind,
        },
        scope: HistoryScope {
            space_id: space_id.clone(),
            incarnation,
        },
        root_folder_id,
        slug,
        owner,
        active_epoch,
        last_seq,
        created_at,
    })
}

pub(crate) async fn load_space_record_for_update_opt(
    tx: &mut BackendConn<'_>,
    space_id: &SpaceId,
) -> Result<Option<SpaceRecord>, PortError> {
    lock_and_load_space_outer_tx(tx, space_id, false).await
}

pub(crate) async fn lock_and_load_space_outer_tx(
    tx: &mut BackendConn<'_>,
    space_id: &SpaceId,
    skip_locked: bool,
) -> Result<Option<SpaceRecord>, PortError> {
    match tx {
        BackendConn::Sqlite(_) => match load_space_record(tx, space_id).await {
            Ok(rec) => Ok(Some(rec)),
            Err(PortError::Domain(DomainError::ResourceNotFound)) => Ok(None),
            Err(other) => Err(other),
        },
        BackendConn::Postgres(conn) => {
            let row_opt = sqlx::query(if skip_locked {
                "SELECT history_incarnation, root_folder_id, slug, space_kind, owner_id,
                        lifecycle_state, active_epoch, last_seq, created_at_sec, created_at_nsec
                 FROM spaces WHERE space_id = $1 FOR NO KEY UPDATE SKIP LOCKED"
            } else {
                "SELECT history_incarnation, root_folder_id, slug, space_kind, owner_id,
                        lifecycle_state, active_epoch, last_seq, created_at_sec, created_at_nsec
                 FROM spaces WHERE space_id = $1 FOR NO KEY UPDATE"
            })
            .bind(space_id.as_str())
            .fetch_optional(&mut **conn)
            .await
            .map_err(|err| internal_not_committed("pg_lock_and_load_space", err.to_string()))?;

            let Some(row) = row_opt else {
                return Ok(None);
            };
            let inc_bytes: Vec<u8> = row.get("history_incarnation");
            let root_raw: String = row.get("root_folder_id");
            let slug: String = row.get("slug");
            let kind_raw: String = row.get("space_kind");
            let owner_raw: String = row.get("owner_id");
            let lc_raw: String = row.get("lifecycle_state");
            let active_epoch_raw: i64 = row.get("active_epoch");
            let last_seq_raw: i64 = row.get("last_seq");
            let sec: i64 = row.get("created_at_sec");
            let nsec: i32 = row.get("created_at_nsec");

            let inc_arr: [u8; 16] = inc_bytes.try_into().map_err(|_| {
                internal_not_committed("corrupt_incarnation", "incarnation not 16 bytes")
            })?;
            let incarnation = HistoryIncarnation::from_bytes(inc_arr);
            let root_folder_id = FolderId::parse(&root_raw).map_err(|_| {
                internal_not_committed("corrupt_root_folder", "invalid root_folder_id")
            })?;
            let owner = PrincipalId::parse(&owner_raw)
                .map_err(|_| internal_not_committed("corrupt_owner_id", "invalid owner_id"))?;
            let kind = match kind_raw.as_str() {
                "personal" => SpaceKind::Personal,
                "shared" => SpaceKind::Shared,
                "instance" => SpaceKind::Instance,
                other => {
                    return Err(internal_not_committed(
                        "corrupt_space_kind",
                        format!("unexpected space_kind '{other}'"),
                    ));
                }
            };
            let lifecycle = match lc_raw.as_str() {
                "active" => SpaceLifecycle::Active,
                "closing" => SpaceLifecycle::Closing,
                "archived" => SpaceLifecycle::Archived,
                other => {
                    return Err(internal_not_committed(
                        "corrupt_space_lifecycle",
                        format!("unexpected space lifecycle '{other}'"),
                    ));
                }
            };
            let active_epoch =
                LeaseEpoch::new(u64::try_from(active_epoch_raw).map_err(|_| {
                    internal_not_committed("corrupt_epoch", "negative active_epoch")
                })?)?;
            let last_seq = i64_to_space_seq(last_seq_raw)?;
            let created_at = decode_timestamp_parts(sec, nsec)?;

            Ok(Some(SpaceRecord {
                space: Space {
                    id: space_id.clone(),
                    lifecycle,
                    kind,
                },
                scope: HistoryScope {
                    space_id: space_id.clone(),
                    incarnation,
                },
                root_folder_id,
                slug,
                owner,
                active_epoch,
                last_seq,
                created_at,
            }))
        }
    }
}

#[cfg(any(test, feature = "test-support"))]
pub(crate) async fn bump_space_seq_checked(
    tx: &mut BackendConn<'_>,
    scope: &HistoryScope,
    active_epoch: LeaseEpoch,
    delta: u64,
    expected_before: SpaceSeq,
) -> Result<SpaceSeq, PortError> {
    if delta == 0 {
        return Ok(expected_before);
    }
    let next_u64 = expected_before
        .get()
        .checked_add(delta)
        .ok_or_else(|| DomainError::validation(ValidationReason::SequenceOverflow))?;
    let new_last = SpaceSeq::new(next_u64)?;
    let delta_i64 = i64::try_from(delta)
        .map_err(|_| DomainError::validation(ValidationReason::SequenceOverflow))?;
    let epoch_i64 = active_epoch.get() as i64;
    let max_allowed_before = (SpaceSeq::MAX.get() - delta) as i64;

    match tx {
        BackendConn::Sqlite(conn) => {
            let affected = sqlx::query(
                "UPDATE spaces
                 SET last_seq = last_seq + ?
                 WHERE space_id = ? AND history_incarnation = ? AND active_epoch = ? AND last_seq <= ?",
            )
            .bind(delta_i64)
            .bind(scope.space_id.as_str())
            .bind(scope.incarnation.as_bytes().as_slice())
            .bind(epoch_i64)
            .bind(max_allowed_before)
            .execute(&mut **conn)
            .await
            .map_err(|err| internal_not_committed("sqlite_bump_seq", err.to_string()))?
            .rows_affected();
            if affected != 1 {
                return Err(DomainError::validation(ValidationReason::InvalidAuthority).into());
            }
        }
        BackendConn::Postgres(conn) => {
            let affected = sqlx::query(
                "UPDATE spaces
                 SET last_seq = last_seq + $1
                 WHERE space_id = $2 AND history_incarnation = $3 AND active_epoch = $4 AND last_seq <= $5",
            )
            .bind(delta_i64)
            .bind(scope.space_id.as_str())
            .bind(scope.incarnation.as_bytes().as_slice())
            .bind(epoch_i64)
            .bind(max_allowed_before)
            .execute(&mut **conn)
            .await
            .map_err(|err| internal_not_committed("pg_bump_seq", err.to_string()))?
            .rows_affected();
            if affected != 1 {
                return Err(DomainError::validation(ValidationReason::InvalidAuthority).into());
            }
        }
    }
    Ok(new_last)
}

pub(crate) async fn ensure_active_folder_in_space(
    tx: &mut BackendConn<'_>,
    space_id: &SpaceId,
    folder_id: &FolderId,
) -> Result<(), PortError> {
    let lc: Option<String> = match tx {
        BackendConn::Sqlite(conn) => sqlx::query_scalar(
            "SELECT lifecycle_state FROM folder_heads WHERE space_id = ? AND folder_id = ?",
        )
        .bind(space_id.as_str())
        .bind(folder_id.as_str())
        .fetch_optional(&mut **conn)
        .await
        .map_err(|err| internal_not_committed("sqlite_check_folder", err.to_string()))?,
        BackendConn::Postgres(conn) => sqlx::query_scalar(
            "SELECT lifecycle_state FROM folder_heads WHERE space_id = $1 AND folder_id = $2",
        )
        .bind(space_id.as_str())
        .bind(folder_id.as_str())
        .fetch_optional(&mut **conn)
        .await
        .map_err(|err| internal_not_committed("pg_check_folder", err.to_string()))?,
    };
    match lc.as_deref() {
        Some("active") => Ok(()),
        _ => Err(DomainError::ResourceNotFound.into()),
    }
}

pub(crate) async fn folder_exists_in_space(
    tx: &mut BackendConn<'_>,
    space_id: &SpaceId,
    folder_id: &FolderId,
) -> Result<bool, PortError> {
    let exists: Option<i64> = match tx {
        BackendConn::Sqlite(conn) => {
            sqlx::query_scalar("SELECT 1 FROM folder_heads WHERE space_id = ? AND folder_id = ?")
                .bind(space_id.as_str())
                .bind(folder_id.as_str())
                .fetch_optional(&mut **conn)
                .await
                .map_err(|err| internal_not_committed("sqlite_folder_exists", err.to_string()))?
        }
        BackendConn::Postgres(conn) => sqlx::query_scalar(
            "SELECT 1::BIGINT FROM folder_heads WHERE space_id = $1 AND folder_id = $2",
        )
        .bind(space_id.as_str())
        .bind(folder_id.as_str())
        .fetch_optional(&mut **conn)
        .await
        .map_err(|err| internal_not_committed("pg_folder_exists", err.to_string()))?,
    };
    Ok(exists.is_some())
}

pub(crate) async fn active_folder_sibling_exists(
    tx: &mut BackendConn<'_>,
    space_id: &SpaceId,
    parent_folder_id: &FolderId,
    slug_fold: &str,
) -> Result<bool, PortError> {
    Ok(
        active_folder_sibling_info(tx, space_id, parent_folder_id, slug_fold)
            .await?
            .is_some(),
    )
}

pub(crate) async fn active_folder_sibling_info(
    tx: &mut BackendConn<'_>,
    space_id: &SpaceId,
    parent_folder_id: &FolderId,
    slug_fold: &str,
) -> Result<Option<(FolderId, bool)>, PortError> {
    let sql = "SELECT folder_id, is_project FROM folder_heads
               WHERE space_id = $1 AND parent_folder_id = $2 AND slug_fold = $3
                 AND lifecycle_state = 'active' AND is_root = 0
               LIMIT 1";
    let row: Option<(String, i32)> = crate::sql_exec::on_backend!(tx, |conn| sqlx::query_as(sql)
        .bind(space_id.as_str())
        .bind(parent_folder_id.as_str())
        .bind(slug_fold)
        .fetch_optional(&mut **conn)
        .await)
    .map_err(|err| pg_read_error("folder_sibling", err))?;
    row.map(|(id, project)| {
        let id = FolderId::parse(&id)
            .map_err(|_| internal_not_committed("folder_sibling", "invalid folder_id"))?;
        Ok((id, project != 0))
    })
    .transpose()
}

pub(crate) async fn active_project_slug_exists(
    tx: &mut BackendConn<'_>,
    space_id: &SpaceId,
    project_slug_fold: &str,
) -> Result<bool, PortError> {
    let exists: Option<i64> = match tx {
        BackendConn::Sqlite(conn) => sqlx::query_scalar(
            "SELECT 1 FROM folder_heads
             WHERE space_id = ? AND project_slug_fold = ?
               AND lifecycle_state = 'active' AND is_project = 1
             LIMIT 1",
        )
        .bind(space_id.as_str())
        .bind(project_slug_fold)
        .fetch_optional(&mut **conn)
        .await
        .map_err(|err| internal_not_committed("sqlite_proj_slug", err.to_string()))?,
        BackendConn::Postgres(conn) => sqlx::query_scalar(
            "SELECT 1::BIGINT FROM folder_heads
             WHERE space_id = $1 AND project_slug_fold = $2
               AND lifecycle_state = 'active' AND is_project = 1
             LIMIT 1",
        )
        .bind(space_id.as_str())
        .bind(project_slug_fold)
        .fetch_optional(&mut **conn)
        .await
        .map_err(|err| internal_not_committed("pg_proj_slug", err.to_string()))?,
    };
    Ok(exists.is_some())
}

pub(crate) async fn load_folder_head_row(
    tx: &mut BackendConn<'_>,
    space_id: &SpaceId,
    folder_id: &FolderId,
) -> Result<FolderHeadRow, PortError> {
    let select = "SELECT folder_id, parent_folder_id, is_root, slug, slug_fold, display_name,
                         is_project, project_slug, project_slug_fold, project_archived,
                         root_project_display_name, description, cover_note_id, write_lock_json,
                         lifecycle_state, head_rev_id, updated_seq
                  FROM folder_heads WHERE space_id = $1 AND folder_id = $2";
    crate::sql_exec::on_backend!(tx, |conn| sqlx::query_as::<
        _,
        crate::domain::common::RawFolderHead,
    >(select)
    .bind(space_id.as_str())
    .bind(folder_id.as_str())
    .fetch_optional(&mut **conn)
    .await)
    .map_err(|err| pg_read_error("load_folder_head", err))?
    .ok_or(DomainError::ResourceNotFound)?
    .decode()
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn insert_revision_row(
    tx: &mut BackendConn<'_>,
    scope: &HistoryScope,
    rev_id: &RevisionId,
    entity_type: &str,
    entity_key: &str,
    space_seq: SpaceSeq,
    visibility_seq: SpaceSeq,
    parent_rev_id: Option<&RevisionId>,
    restored_from_rev_id: Option<&RevisionId>,
    content_blake3: Option<ContentDigest>,
    metadata_msgpack: &[u8],
    actor_id: &PrincipalId,
    agent_run_id: Option<&AgentRunId>,
    created_at: Timestamp,
) -> Result<(), PortError> {
    let (sec, nsec) = encode_timestamp_parts(created_at);
    let s_seq = space_seq.get() as i64;
    let v_seq = visibility_seq.get() as i64;
    let digest_slice = content_blake3.as_ref().map(|d| d.as_bytes().as_slice());

    match tx {
        BackendConn::Sqlite(conn) => {
            sqlx::query(
                "INSERT INTO revisions (
                    space_id, history_incarnation, rev_id, entity_type, entity_key,
                    space_seq, visibility_seq, parent_rev_id, their_rev_id,
                    restored_from_rev_id, content_blake3, metadata_msgpack,
                    patch_meta_json, actor_id, session_id, agent_run_id,
                    quarantine_reason, created_at_sec, created_at_nsec
                ) VALUES (?, ?, ?, ?, ?, ?, ?, ?, NULL, ?, ?, ?, NULL, ?, NULL, ?, NULL, ?, ?)",
            )
            .bind(scope.space_id.as_str())
            .bind(scope.incarnation.as_bytes().as_slice())
            .bind(rev_id.as_str())
            .bind(entity_type)
            .bind(entity_key)
            .bind(s_seq)
            .bind(v_seq)
            .bind(parent_rev_id.map(RevisionId::as_str))
            .bind(restored_from_rev_id.map(RevisionId::as_str))
            .bind(digest_slice)
            .bind(metadata_msgpack)
            .bind(actor_id.as_str())
            .bind(agent_run_id.map(AgentRunId::as_str))
            .bind(sec)
            .bind(nsec)
            .execute(&mut **conn)
            .await
            .map_err(|err| internal_not_committed("sqlite_insert_revision", err.to_string()))?;
        }
        BackendConn::Postgres(conn) => {
            sqlx::query(
                "INSERT INTO revisions (
                    space_id, history_incarnation, rev_id, entity_type, entity_key,
                    space_seq, visibility_seq, parent_rev_id, their_rev_id,
                    restored_from_rev_id, content_blake3, metadata_msgpack,
                    patch_meta_json, actor_id, session_id, agent_run_id,
                    quarantine_reason, created_at_sec, created_at_nsec
                ) VALUES ($1, $2, $3, $4, $5, $6, $7, $8, NULL, $9, $10, $11, NULL, $12, NULL, $13, NULL, $14, $15)",
            )
            .bind(scope.space_id.as_str())
            .bind(scope.incarnation.as_bytes().as_slice())
            .bind(rev_id.as_str())
            .bind(entity_type)
            .bind(entity_key)
            .bind(s_seq)
            .bind(v_seq)
            .bind(parent_rev_id.map(RevisionId::as_str))
            .bind(restored_from_rev_id.map(RevisionId::as_str))
            .bind(digest_slice)
            .bind(metadata_msgpack)
            .bind(actor_id.as_str())
            .bind(agent_run_id.map(AgentRunId::as_str))
            .bind(sec)
            .bind(nsec)
            .execute(&mut **conn)
            .await
            .map_err(|err| internal_not_committed("pg_insert_revision", err.to_string()))?;
        }
    }
    Ok(())
}

pub(crate) struct RevisionInsertItem<'a> {
    pub rev_id: &'a RevisionId,
    pub entity_type: &'a str,
    pub entity_key: &'a str,
    pub space_seq: SpaceSeq,
    pub visibility_seq: SpaceSeq,
    pub parent_rev_id: Option<&'a RevisionId>,
    pub restored_from_rev_id: Option<&'a RevisionId>,
    pub content_blake3: Option<ContentDigest>,
    pub metadata_msgpack: &'a [u8],
    pub actor_id: &'a PrincipalId,
    pub agent_run_id: Option<&'a AgentRunId>,
    pub created_at: Timestamp,
}

pub(crate) async fn insert_revision_rows_batch_tx(
    tx: &mut BackendConn<'_>,
    scope: &HistoryScope,
    items: &[RevisionInsertItem<'_>],
) -> Result<(), PortError> {
    if items.is_empty() {
        return Ok(());
    }
    match tx {
        BackendConn::Sqlite(conn) => {
            for chunk in items.chunks(50) {
                let mut qb = sqlx::QueryBuilder::<sqlx::Sqlite>::new(
                    "INSERT INTO revisions (
                        space_id, history_incarnation, rev_id, entity_type, entity_key,
                        space_seq, visibility_seq, parent_rev_id, their_rev_id,
                        restored_from_rev_id, content_blake3, metadata_msgpack,
                        patch_meta_json, actor_id, session_id, agent_run_id,
                        quarantine_reason, created_at_sec, created_at_nsec
                    ) ",
                );
                qb.push_values(chunk, |mut b, it| {
                    let (sec, nsec) = encode_timestamp_parts(it.created_at);
                    b.push_bind(scope.space_id.as_str())
                        .push_bind(scope.incarnation.as_bytes().as_slice())
                        .push_bind(it.rev_id.as_str())
                        .push_bind(it.entity_type)
                        .push_bind(it.entity_key)
                        .push_bind(it.space_seq.get() as i64)
                        .push_bind(it.visibility_seq.get() as i64)
                        .push_bind(it.parent_rev_id.map(RevisionId::as_str))
                        .push("NULL")
                        .push_bind(it.restored_from_rev_id.map(RevisionId::as_str))
                        .push_bind(it.content_blake3.as_ref().map(|d| d.as_bytes().as_slice()))
                        .push_bind(it.metadata_msgpack)
                        .push("NULL")
                        .push_bind(it.actor_id.as_str())
                        .push("NULL")
                        .push_bind(it.agent_run_id.map(AgentRunId::as_str))
                        .push("NULL")
                        .push_bind(sec)
                        .push_bind(nsec);
                });
                qb.build().execute(&mut **conn).await.map_err(|err| {
                    internal_not_committed("sqlite_insert_revisions_batch", err.to_string())
                })?;
            }
        }
        BackendConn::Postgres(conn) => {
            let mut rev_ids: Vec<&str> = Vec::with_capacity(items.len());
            let mut entity_types: Vec<&str> = Vec::with_capacity(items.len());
            let mut entity_keys: Vec<&str> = Vec::with_capacity(items.len());
            let mut space_seqs: Vec<i64> = Vec::with_capacity(items.len());
            let mut vis_seqs: Vec<i64> = Vec::with_capacity(items.len());
            let mut parent_revs: Vec<Option<&str>> = Vec::with_capacity(items.len());
            let mut restored_revs: Vec<Option<&str>> = Vec::with_capacity(items.len());
            let mut digests: Vec<Option<&[u8]>> = Vec::with_capacity(items.len());
            let mut metas: Vec<&[u8]> = Vec::with_capacity(items.len());
            let mut actors: Vec<&str> = Vec::with_capacity(items.len());
            let mut runs: Vec<Option<&str>> = Vec::with_capacity(items.len());
            let mut secs: Vec<i64> = Vec::with_capacity(items.len());
            let mut nsecs: Vec<i32> = Vec::with_capacity(items.len());

            for it in items {
                let (sec, nsec) = encode_timestamp_parts(it.created_at);
                rev_ids.push(it.rev_id.as_str());
                entity_types.push(it.entity_type);
                entity_keys.push(it.entity_key);
                space_seqs.push(it.space_seq.get() as i64);
                vis_seqs.push(it.visibility_seq.get() as i64);
                parent_revs.push(it.parent_rev_id.map(RevisionId::as_str));
                restored_revs.push(it.restored_from_rev_id.map(RevisionId::as_str));
                digests.push(match &it.content_blake3 {
                    Some(d) => Some(d.as_bytes().as_slice()),
                    None => None,
                });
                metas.push(it.metadata_msgpack);
                actors.push(it.actor_id.as_str());
                runs.push(it.agent_run_id.map(AgentRunId::as_str));
                secs.push(sec);
                nsecs.push(nsec);
            }

            sqlx::query(
                "INSERT INTO revisions (
                    space_id, history_incarnation, rev_id, entity_type, entity_key,
                    space_seq, visibility_seq, parent_rev_id, their_rev_id,
                    restored_from_rev_id, content_blake3, metadata_msgpack,
                    patch_meta_json, actor_id, session_id, agent_run_id,
                    quarantine_reason, created_at_sec, created_at_nsec
                )
                SELECT
                    $1, $2, u.rev_id, u.entity_type, u.entity_key,
                    u.space_seq, u.vis_seq, u.parent_rev_id, NULL,
                    u.restored_rev_id, u.content_blake3, u.metadata_msgpack,
                    NULL, u.actor_id, NULL, u.agent_run_id,
                    NULL, u.sec, u.nsec
                FROM UNNEST(
                    $3::TEXT[], $4::TEXT[], $5::TEXT[], $6::BIGINT[], $7::BIGINT[],
                    $8::TEXT[], $9::TEXT[], $10::BYTEA[], $11::BYTEA[], $12::TEXT[],
                    $13::TEXT[], $14::BIGINT[], $15::INT4[]
                ) AS u(
                    rev_id, entity_type, entity_key, space_seq, vis_seq,
                    parent_rev_id, restored_rev_id, content_blake3, metadata_msgpack,
                    actor_id, agent_run_id, sec, nsec
                )",
            )
            .bind(scope.space_id.as_str())
            .bind(scope.incarnation.as_bytes().as_slice())
            .bind(rev_ids)
            .bind(entity_types)
            .bind(entity_keys)
            .bind(space_seqs)
            .bind(vis_seqs)
            .bind(parent_revs)
            .bind(restored_revs)
            .bind(digests)
            .bind(metas)
            .bind(actors)
            .bind(runs)
            .bind(secs)
            .bind(nsecs)
            .execute(&mut **conn)
            .await
            .map_err(|err| internal_not_committed("pg_insert_revisions_batch", err.to_string()))?;
        }
    }
    Ok(())
}

/// Validates that `cutoff` is either `None` (resolves to `spaces.last_seq`), `0`, or
/// an exact `change_commands.last_seq` in `scope`. Mid-command cutoffs return `InvalidCutoff`.
pub(crate) async fn validate_snapshot_cutoff_tx(
    tx: &mut BackendConn<'_>,
    scope: &HistoryScope,
    cutoff: Option<SpaceSeq>,
) -> Result<SpaceSeq, PortError> {
    let space_rec = load_space_record(tx, &scope.space_id).await?;
    space_rec.scope.check(scope)?;

    let Some(requested) = cutoff else {
        return Ok(space_rec.last_seq);
    };
    if requested == SpaceSeq::ZERO {
        return Ok(SpaceSeq::ZERO);
    }
    if requested > space_rec.last_seq {
        return Err(DomainError::validation(ValidationReason::InvalidCutoff).into());
    }
    require_command_end_tx(tx, scope, requested).await?;
    Ok(requested)
}

/// Zero is the initial boundary; every nonzero cursor must end a durable command.
pub(crate) async fn require_command_end_tx(
    tx: &mut BackendConn<'_>,
    scope: &HistoryScope,
    requested: SpaceSeq,
) -> Result<(), PortError> {
    if requested == SpaceSeq::ZERO {
        return Ok(());
    }
    let req_i64 = requested.get() as i64;
    let found_end: Option<i64> = match tx {
        BackendConn::Sqlite(conn) => sqlx::query_scalar(
            "SELECT 1 FROM change_commands
             WHERE space_id = ? AND history_incarnation = ? AND last_seq = ?
             LIMIT 1",
        )
        .bind(scope.space_id.as_str())
        .bind(scope.incarnation.as_bytes().as_slice())
        .bind(req_i64)
        .fetch_optional(&mut **conn)
        .await
        .map_err(|err| internal_not_committed("sqlite_check_cutoff", err.to_string()))?,
        BackendConn::Postgres(conn) => sqlx::query_scalar(
            "SELECT 1::BIGINT FROM change_commands
             WHERE space_id = $1 AND history_incarnation = $2 AND last_seq = $3
             LIMIT 1",
        )
        .bind(scope.space_id.as_str())
        .bind(scope.incarnation.as_bytes().as_slice())
        .bind(req_i64)
        .fetch_optional(&mut **conn)
        .await
        .map_err(|err| pg_read_error("pg_check_cutoff", err))?,
    };
    if found_end.is_none() {
        return Err(DomainError::validation(ValidationReason::InvalidCutoff).into());
    }
    Ok(())
}

/// Validates a set of nonzero `change_commands.last_seq` boundaries in one batched query
/// (chunked on SQLite, single `ANY($3)` on PostgreSQL).
pub(crate) async fn require_command_ends_batch_tx(
    tx: &mut BackendConn<'_>,
    space_rec: &SpaceRecord,
    scope: &HistoryScope,
    seqs: &std::collections::BTreeSet<SpaceSeq>,
) -> Result<(), PortError> {
    let mut nonzero: Vec<i64> = Vec::with_capacity(seqs.len());
    for &seq in seqs {
        if seq == SpaceSeq::ZERO {
            continue;
        }
        if seq > space_rec.last_seq {
            return Err(DomainError::validation(ValidationReason::InvalidCutoff).into());
        }
        nonzero.push(seq.get() as i64);
    }
    if nonzero.is_empty() {
        return Ok(());
    }
    match tx {
        BackendConn::Sqlite(conn) => {
            const CHUNK: usize = 500;
            for chunk in nonzero.chunks(CHUNK) {
                let mut qb = sqlx::QueryBuilder::new(
                    "SELECT COUNT(*) FROM change_commands WHERE space_id = ",
                );
                qb.push_bind(scope.space_id.as_str());
                qb.push(" AND history_incarnation = ");
                qb.push_bind(scope.incarnation.as_bytes().as_slice());
                qb.push(" AND last_seq IN (");
                let mut sep = qb.separated(", ");
                for &seq in chunk {
                    sep.push_bind(seq);
                }
                qb.push(")");
                let count: i64 = qb
                    .build_query_scalar()
                    .fetch_one(&mut **conn)
                    .await
                    .map_err(|err| {
                        internal_not_committed("sqlite_check_cutoffs_batch", err.to_string())
                    })?;
                if count as usize != chunk.len() {
                    return Err(DomainError::validation(ValidationReason::InvalidCutoff).into());
                }
            }
        }
        BackendConn::Postgres(conn) => {
            let count: i64 = sqlx::query_scalar(
                "SELECT COUNT(*) FROM change_commands
                 WHERE space_id = $1 AND history_incarnation = $2 AND last_seq = ANY($3)",
            )
            .bind(scope.space_id.as_str())
            .bind(scope.incarnation.as_bytes().as_slice())
            .bind(&nonzero)
            .fetch_one(&mut **conn)
            .await
            .map_err(|err| pg_read_error("pg_check_cutoffs_batch", err))?;
            if count as usize != nonzero.len() {
                return Err(DomainError::validation(ValidationReason::InvalidCutoff).into());
            }
        }
    }
    Ok(())
}

pub(crate) async fn is_note_purge_fenced_tx(
    tx: &mut BackendConn<'_>,
    space_id: &SpaceId,
    note_id: &str,
) -> Result<bool, PortError> {
    let exists: Option<i64> = match tx {
        BackendConn::Sqlite(conn) => sqlx::query_scalar(
            "SELECT 1 FROM revision_purge_fences WHERE space_id = ? AND note_id = ? LIMIT 1",
        )
        .bind(space_id.as_str())
        .bind(note_id)
        .fetch_optional(&mut **conn)
        .await
        .map_err(|err| internal_not_committed("sqlite_check_purge_fence", err.to_string()))?,
        BackendConn::Postgres(conn) => sqlx::query_scalar(
            "SELECT 1::BIGINT FROM revision_purge_fences WHERE space_id = $1 AND note_id = $2 LIMIT 1",
        )
        .bind(space_id.as_str())
        .bind(note_id)
        .fetch_optional(&mut **conn)
        .await
        .map_err(|err| pg_read_error("pg_check_purge_fence", err))?,
    };
    Ok(exists.is_some())
}

pub(crate) async fn are_any_notes_purge_fenced_tx(
    tx: &mut BackendConn<'_>,
    space_id: &SpaceId,
    note_ids: &[NoteId],
) -> Result<bool, PortError> {
    if note_ids.is_empty() {
        return Ok(false);
    }
    if note_ids.len() == 1 {
        return is_note_purge_fenced_tx(tx, space_id, note_ids[0].as_str()).await;
    }
    match tx {
        BackendConn::Sqlite(conn) => {
            for chunk in note_ids.chunks(200) {
                let mut qb = sqlx::QueryBuilder::<sqlx::Sqlite>::new(
                    "SELECT 1 FROM revision_purge_fences WHERE space_id = ",
                );
                qb.push_bind(space_id.as_str()).push(" AND note_id IN (");
                let mut sep = qb.separated(", ");
                for nid in chunk {
                    sep.push_bind(nid.as_str());
                }
                sep.push_unseparated(") LIMIT 1");
                let row: Option<i64> = qb
                    .build_query_scalar()
                    .fetch_optional(&mut **conn)
                    .await
                    .map_err(|err| {
                        internal_not_committed("sqlite_check_purge_fence_batch", err.to_string())
                    })?;
                if row.is_some() {
                    return Ok(true);
                }
            }
            Ok(false)
        }
        BackendConn::Postgres(conn) => {
            let ids: Vec<&str> = note_ids.iter().map(NoteId::as_str).collect();
            let row: Option<i64> = sqlx::query_scalar(
                "SELECT 1::BIGINT FROM revision_purge_fences WHERE space_id = $1 AND note_id = ANY($2) LIMIT 1",
            )
            .bind(space_id.as_str())
            .bind(&ids)
            .fetch_optional(&mut **conn)
            .await
            .map_err(|err| pg_read_error("pg_check_purge_fence_batch", err))?;
            Ok(row.is_some())
        }
    }
}

pub(crate) async fn purge_fenced_note_ids_tx(
    tx: &mut BackendConn<'_>,
    space_id: &SpaceId,
    note_ids: &[NoteId],
) -> Result<std::collections::HashSet<NoteId>, PortError> {
    let mut out = std::collections::HashSet::new();
    if note_ids.is_empty() {
        return Ok(out);
    }
    match tx {
        BackendConn::Sqlite(conn) => {
            for chunk in note_ids.chunks(200) {
                let mut qb = sqlx::QueryBuilder::<sqlx::Sqlite>::new(
                    "SELECT note_id FROM revision_purge_fences WHERE space_id = ",
                );
                qb.push_bind(space_id.as_str()).push(" AND note_id IN (");
                let mut sep = qb.separated(", ");
                for nid in chunk {
                    sep.push_bind(nid.as_str());
                }
                sep.push_unseparated(")");
                let rows: Vec<String> = qb
                    .build_query_scalar()
                    .fetch_all(&mut **conn)
                    .await
                    .map_err(|err| {
                        internal_not_committed("sqlite_purge_fence_ids_batch", err.to_string())
                    })?;
                for raw in rows {
                    out.insert(NoteId::parse(&raw)?);
                }
            }
        }
        BackendConn::Postgres(conn) => {
            let ids: Vec<&str> = note_ids.iter().map(NoteId::as_str).collect();
            let rows: Vec<String> = sqlx::query_scalar(
                "SELECT note_id FROM revision_purge_fences WHERE space_id = $1 AND note_id = ANY($2)",
            )
            .bind(space_id.as_str())
            .bind(&ids)
            .fetch_all(&mut **conn)
            .await
            .map_err(|err| pg_read_error("pg_purge_fence_ids_batch", err))?;
            for raw in rows {
                out.insert(NoteId::parse(&raw)?);
            }
        }
    }
    Ok(out)
}

pub(crate) async fn read_immutable_revision_tx(
    tx: &mut BackendConn<'_>,
    scope: &HistoryScope,
    entity_type: &str,
    entity_key: &str,
    valid_cutoff: SpaceSeq,
) -> Result<Option<StoredRevisionRecord>, PortError> {
    Ok(
        read_immutable_revision_with_size_tx(tx, scope, entity_type, entity_key, valid_cutoff)
            .await?
            .map(|(record, _)| record),
    )
}

/// Return the stored envelope size without re-encoding a decoded revision.
#[allow(clippy::type_complexity)]
pub(crate) async fn read_immutable_revision_with_size_tx(
    tx: &mut BackendConn<'_>,
    scope: &HistoryScope,
    entity_type: &str,
    entity_key: &str,
    valid_cutoff: SpaceSeq,
) -> Result<Option<(StoredRevisionRecord, usize)>, PortError> {
    if entity_type == "note" && is_note_purge_fenced_tx(tx, &scope.space_id, entity_key).await? {
        return Err(DomainError::ResourceNotFound.into());
    }

    let cut_i64 = valid_cutoff.get() as i64;
    let raw_row: Option<(
        String,
        i64,
        i64,
        Option<Vec<u8>>,
        Vec<u8>,
        String,
        Option<String>,
        Option<String>,
        i64,
        i32,
    )> = match tx {
        BackendConn::Sqlite(conn) => {
            let row = sqlx::query(
                "SELECT rev_id, space_seq, visibility_seq, content_blake3, metadata_msgpack,
                        actor_id, agent_run_id, restored_from_rev_id, created_at_sec, created_at_nsec
                 FROM revisions
                 WHERE space_id = ? AND entity_type = ? AND entity_key = ? AND visibility_seq <= ?
                 ORDER BY visibility_seq DESC, space_seq DESC
                 LIMIT 1",
            )
            .bind(scope.space_id.as_str())
            .bind(entity_type)
            .bind(entity_key)
            .bind(cut_i64)
            .fetch_optional(&mut **conn)
            .await
            .map_err(|err| internal_not_committed("sqlite_read_immutable_rev", err.to_string()))?;

            row.map(|r| {
                (
                    r.get("rev_id"),
                    r.get("space_seq"),
                    r.get("visibility_seq"),
                    r.get("content_blake3"),
                    r.get("metadata_msgpack"),
                    r.get("actor_id"),
                    r.get("agent_run_id"),
                    r.get("restored_from_rev_id"),
                    r.get("created_at_sec"),
                    r.get::<i64, _>("created_at_nsec") as i32,
                )
            })
        }
        BackendConn::Postgres(conn) => {
            let row = sqlx::query(
                "SELECT rev_id, space_seq, visibility_seq, content_blake3, metadata_msgpack,
                        actor_id, agent_run_id, restored_from_rev_id, created_at_sec, created_at_nsec
                 FROM revisions
                 WHERE space_id = $1 AND entity_type = $2 AND entity_key = $3 AND visibility_seq <= $4
                 ORDER BY visibility_seq DESC, space_seq DESC
                 LIMIT 1",
            )
            .bind(scope.space_id.as_str())
            .bind(entity_type)
            .bind(entity_key)
            .bind(cut_i64)
            .fetch_optional(&mut **conn)
            .await
            .map_err(|err| pg_read_error("pg_read_immutable_rev", err))?;

            row.map(|r| {
                (
                    r.get("rev_id"),
                    r.get("space_seq"),
                    r.get("visibility_seq"),
                    r.get("content_blake3"),
                    r.get("metadata_msgpack"),
                    r.get("actor_id"),
                    r.get("agent_run_id"),
                    r.get("restored_from_rev_id"),
                    r.get("created_at_sec"),
                    r.get("created_at_nsec"),
                )
            })
        }
    };

    let Some((
        rev_raw,
        s_seq_raw,
        v_seq_raw,
        digest_opt,
        meta_bytes,
        actor_raw,
        run_opt,
        restored_opt,
        sec,
        nsec,
    )) = raw_row
    else {
        return Ok(None);
    };

    let record = decode_stored_revision_row(
        &rev_raw,
        s_seq_raw,
        v_seq_raw,
        digest_opt,
        &meta_bytes,
        &actor_raw,
        run_opt.as_deref(),
        restored_opt.as_deref(),
        sec,
        nsec,
    )?;
    Ok(Some((record, meta_bytes.len())))
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn decode_stored_revision_row(
    rev_raw: &str,
    s_seq_raw: i64,
    v_seq_raw: i64,
    digest_opt: Option<Vec<u8>>,
    meta_bytes: &[u8],
    actor_raw: &str,
    run_opt: Option<&str>,
    restored_opt: Option<&str>,
    sec: i64,
    nsec: i32,
) -> Result<StoredRevisionRecord, PortError> {
    let revision_id = RevisionId::parse(rev_raw)
        .map_err(|_| internal_not_committed("corrupt_rev_id", "invalid rev_id"))?;
    let space_seq = i64_to_space_seq(s_seq_raw)?;
    let visibility_seq = i64_to_space_seq(v_seq_raw)?;
    let content_digest = match digest_opt {
        Some(bytes) => {
            let arr: [u8; 32] = bytes
                .try_into()
                .map_err(|_| internal_not_committed("corrupt_rev_digest", "digest not 32 bytes"))?;
            Some(ContentDigest::from_bytes(arr))
        }
        None => None,
    };
    let metadata = RevisionMetadataEnvelope::decode(meta_bytes)?;
    let actor_id = PrincipalId::parse(actor_raw)
        .map_err(|_| internal_not_committed("corrupt_rev_actor", "invalid actor_id"))?;
    let agent_run_id = match run_opt {
        Some(s) => Some(
            AgentRunId::parse(s)
                .map_err(|_| internal_not_committed("corrupt_rev_run", "invalid agent_run_id"))?,
        ),
        None => None,
    };
    let restored_from_rev_id = match restored_opt {
        Some(s) => Some(RevisionId::parse(s).map_err(|_| {
            internal_not_committed("corrupt_restored_rev", "invalid restored_from_rev_id")
        })?),
        None => None,
    };
    let created_at = decode_timestamp_parts(sec, nsec)?;

    Ok(StoredRevisionRecord {
        revision_id,
        space_seq,
        visibility_seq,
        content_digest,
        metadata,
        actor_id,
        agent_run_id,
        restored_from_rev_id,
        created_at,
    })
}

#[cfg(test)]
mod seqlock_tests {
    use super::*;

    struct TestDir(std::path::PathBuf);
    impl TestDir {
        fn new(tag: &str) -> Self {
            let mut rnd = [0u8; 8];
            let _ = getrandom::fill(&mut rnd);
            let path = std::env::temp_dir()
                .join(format!("notarium-{tag}-{:016x}", u64::from_le_bytes(rnd)));
            std::fs::create_dir_all(&path).unwrap();
            Self(path)
        }
    }
    impl Drop for TestDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    async fn prepare_large_note(
        codec: crate::blobs::BlobCodecTag,
        cancellation: notarium_core::ports::Cancellation,
    ) -> Result<(), PortError> {
        use crate::domain::{common::CommandDeadline, notes::analyze_and_prepare_carrier_async};
        use notarium_core::{classes::DocClass, ids::RequestId};

        let budget = CallBudget {
            request: RequestId::from_bytes([1; 16]),
            cancellation,
            remaining: Duration::from_secs(5),
        };
        analyze_and_prepare_carrier_async(
            CommandDeadline::start(&budget, "prepare"),
            &budget,
            &"x".repeat(64 * 1024 + 1),
            DocClass::UserDoc,
            "note",
            codec,
            None,
        )
        .await
        .map(drop)
    }

    #[test]
    fn cancelled_import_keeps_its_slot_until_the_running_encoder_exits() {
        use crate::blobs::{BEFORE_ZSTD_ENCODE, BlobCodecTag};
        use notarium_core::ports::Cancellation;
        use tokio::sync::{Semaphore, oneshot};

        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .max_blocking_threads(1)
            .build()
            .unwrap();
        runtime.block_on(async {
            // Pause only this runtime's blocking thread inside the encoder.
            let (started, running) = oneshot::channel();
            let (finish, release) = oneshot::channel();
            tokio::task::spawn_blocking(move || {
                BEFORE_ZSTD_ENCODE.set(Some(Box::new(move || {
                    started.send(()).unwrap();
                    let _ = release.blocking_recv();
                })));
            })
            .await
            .unwrap();
            let pool = Arc::new(Semaphore::new(1));
            let cancel = Cancellation::default();
            let prepare = IMPORT_BLOCKING.scope(
                pool.clone(),
                prepare_large_note(BlobCodecTag::LocalZstdV1, cancel.clone()),
            );
            tokio::pin!(prepare);
            tokio::select! {
                result = &mut prepare => panic!("encoder exited before release: {result:?}"),
                entered = running => entered.unwrap(),
            }
            assert_eq!(pool.available_permits(), 0);
            cancel.cancel();
            assert!(matches!(prepare.await, Err(PortError::Cancelled(_))));
            assert_eq!(pool.available_permits(), 0);
            finish.send(()).unwrap();
            let _recovered = tokio::time::timeout(Duration::from_secs(5), pool.acquire())
                .await
                .unwrap()
                .unwrap();
        });
    }

    #[tokio::test]
    async fn cancelled_import_before_admission_owns_no_staging_files_at_high_load() {
        use crate::blobs::BlobCodecTag;
        use futures_util::FutureExt;
        use notarium_core::{epoch::DataRoot, ports::Cancellation};
        use tokio::sync::Semaphore;

        let dir = TestDir::new("import-slots");
        let (store, runtime) = CanonicalRuntime::open(CanonicalConfig::local_default(
            InstallationId::from_bytes([82; 16]),
            DataRoot::new(&dir.0),
        ))
        .await
        .unwrap();
        let scope = HistoryScope {
            space_id: SpaceId::from_bytes([83; 16]),
            incarnation: HistoryIncarnation::from_bytes([84; 16]),
        };
        let epoch = LeaseEpoch::new(1).unwrap();
        let pressure = store
            .inner
            .writer()
            .unwrap()
            .enter_write_op(&scope.space_id, 32);
        let first = store.prepare_blob(b"small").unwrap();
        let stage = || store.stage_blob_for_batch(&scope, epoch, &first, None);
        let staging_count = || {
            std::fs::read_dir(dir.0.join("blobs/.staging"))
                .unwrap()
                .count()
        };
        let interactive = stage().await.unwrap();
        assert_eq!(staging_count(), 1, "interactive writes still presync");

        let pool = Arc::new(Semaphore::new(1));
        let occupied = pool.try_acquire().unwrap();
        let pending = IMPORT_BLOCKING
            .scope(pool.clone(), stage())
            .now_or_never()
            .expect("local import staging must only retain the compressed frame")
            .unwrap();
        assert_eq!(staging_count(), 1);

        // Cancel while preparing the next item, before handing the first to the writer.
        let cancel = Cancellation::default();
        let local = IMPORT_BLOCKING.scope(pool.clone(), async {
            let _first = pending;
            prepare_large_note(BlobCodecTag::LocalZstdV1, cancel.clone()).await
        });
        let cloud = IMPORT_BLOCKING.scope(
            pool.clone(),
            prepare_large_note(BlobCodecTag::S3ChunkedV1, Cancellation::default()),
        );
        tokio::pin!(local, cloud);
        tokio::select! {
            biased;
            _ = &mut local => panic!("Local preparation bypassed the slot"),
            _ = &mut cloud => panic!("Cloud preparation bypassed the slot"),
            result = prepare_large_note(BlobCodecTag::LocalZstdV1, Cancellation::default()) => {
                result.expect("interactive work must remain independent");
            }
        }
        cancel.cancel();
        assert!(matches!(local.await, Err(PortError::Cancelled(_))));
        assert_eq!(staging_count(), 1);
        drop(occupied);
        cloud.await.unwrap();
        assert_eq!(pool.available_permits(), 1);
        drop(interactive);
        assert_eq!(staging_count(), 0);
        drop(pressure);
        runtime.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn sqlite_pairing_probe_rejects_an_aliased_shm_before_reading_the_database() {
        let dir = TestDir::new("aliased-shm");
        let config = CanonicalConfig::local_default(
            InstallationId::from_bytes([88; 16]),
            notarium_core::epoch::DataRoot::new(&dir.0),
        );
        let (_, runtime) = CanonicalRuntime::open(config.clone()).await.unwrap();
        runtime.shutdown_with_wal_truncate().await.unwrap();

        // Even a read-only SQLite query can initialize the shared-memory file.
        let sentinel = dir.0.join("sentinel");
        std::fs::write(&sentinel, b"unchanged").unwrap();
        std::fs::hard_link(&sentinel, dir.0.join("v1/canonical.sqlite-shm")).unwrap();
        assert!(CanonicalRuntime::open(config).await.is_err());
        assert_eq!(std::fs::read(sentinel).unwrap(), b"unchanged");
    }

    #[tokio::test]
    async fn an_incomplete_restore_blocks_both_local_storage_roots() {
        use notarium_core::epoch::DataRoot;

        let sql = TestDir::new("restore-sql");
        let cas = TestDir::new("restore-cas");
        for blocked in [&sql.0, &cas.0] {
            let marker = DataRoot::new(blocked).restore_guard();
            std::fs::write(&marker, b"restoring").unwrap();
            let mut config = CanonicalConfig::local_default(
                InstallationId::from_bytes([88; 16]),
                DataRoot::new(&sql.0),
            );
            config.blobs = BlobBackendConfig::Local {
                data_root: DataRoot::new(&cas.0),
            };
            assert!(matches!(
                CanonicalRuntime::open(config).await,
                Err(PortError::Domain(DomainError::MigrationInProgress))
            ));
            assert!(!sql.0.join("v1").exists());
            assert!(!cas.0.join("v1").exists());
            std::fs::remove_file(marker).unwrap();
        }
    }

    #[tokio::test]
    async fn sqlite_commit_seqlock_brackets_commit_and_drains_on_drop() {
        let dir = TestDir::new("seqlock");
        let (store, runtime) = CanonicalRuntime::open(CanonicalConfig::local_default(
            InstallationId::from_bytes([88; 16]),
            notarium_core::epoch::DataRoot::new(&dir.0),
        ))
        .await
        .unwrap();

        let g0 = store.sqlite_commit_generation().expect("even idle gen");
        assert_eq!(g0 & 1, 0);

        // Normal bracket: even -> None (odd) -> even (+2).
        let guard = SqliteCommitSeqGuard::begin(&store.inner);
        assert_eq!(store.sqlite_commit_generation(), None);
        guard.finish();
        let g1 = store
            .sqlite_commit_generation()
            .expect("even gen after finish");
        assert_eq!(g1, g0 + 2);

        // Dropped mid-commit: stays odd (None) and sets drain flag until next
        // writer transaction drains `sqlx_conn` FIFO and commits.
        {
            let _dropped = SqliteCommitSeqGuard::begin(&store.inner);
            assert_eq!(store.sqlite_commit_generation(), None);
        }
        assert_eq!(store.sqlite_commit_generation(), None);
        assert!(
            store
                .inner
                .sqlite_commit_drain_needed
                .load(Ordering::Acquire)
        );

        store
            .with_write_tx(|_tx| Box::pin(async { Ok(()) }))
            .await
            .unwrap();
        assert!(
            !store
                .inner
                .sqlite_commit_drain_needed
                .load(Ordering::Acquire)
        );
        let g2 = store
            .sqlite_commit_generation()
            .expect("even gen restored after drain + commit");
        // +1 from drain (odd->even) and +2 from the write tx commit bracket.
        assert_eq!(g2, g1 + 4);

        runtime.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn writer_lease_state_replacement_notify_and_revocation_floor() {
        let state = Arc::new(std::sync::Mutex::new(WriterLeaseState::default()));
        let space = SpaceId::from_bytes([0x71; 16]);
        let e4 = LeaseEpoch::new(4).unwrap();
        let e5 = LeaseEpoch::new(5).unwrap();

        // 1. Replacement guard: attempt 1 drops and attempt 2 takes over before the
        //    reader enables `notified()`. Because both share `pending_notify`, the
        //    reader wakes cleanly when attempt 2 grants (never deadlocks on an
        //    orphaned Notify).
        let (tok1, notify1) = state.lock().unwrap().begin_pending(&space, e4);
        let WriterReadGuard::PendingLocalGrant(reader_notify) =
            state.lock().unwrap().classify(&space, e4)
        else {
            panic!("expected PendingLocalGrant for attempt 1");
        };
        assert!(Arc::ptr_eq(&notify1, &reader_notify));

        // Attempt 1 aborts and signals before reader enables; attempt 2 registers.
        state.lock().unwrap().remove_pending_token(&space, tok1);
        notify1.notify_waiters();
        let (tok2, notify2) = state.lock().unwrap().begin_pending(&space, e4);
        assert!(Arc::ptr_eq(&reader_notify, &notify2));

        let state_bg = Arc::clone(&state);
        let space_bg = space.clone();
        let waiter = tokio::spawn(async move {
            loop {
                let notified = reader_notify.notified();
                tokio::pin!(notified);
                notified.as_mut().enable();
                if !matches!(
                    state_bg.lock().unwrap().classify(&space_bg, e4),
                    WriterReadGuard::PendingLocalGrant(_)
                ) {
                    return;
                }
                notified.await;
            }
        });
        tokio::task::yield_now().await;
        assert!(
            !waiter.is_finished(),
            "waiter must stay parked for attempt 2"
        );
        state.lock().unwrap().grant_pending(&space, e4, tok2);
        notify2.notify_waiters();
        tokio::time::timeout(Duration::from_secs(2), waiter)
            .await
            .expect("replacement grant must wake waiter without deadlock")
            .unwrap();
        assert!(matches!(
            state.lock().unwrap().classify(&space, e4),
            WriterReadGuard::Owned
        ));

        // 2. Revocation floor: revoking epoch 4 clears granted & pending <= 4 and
        //    prevents a stale guard from resurrecting epoch 4, while permitting a
        //    subsequent epoch 5 grant.
        let (stale_tok, stale_notify) = state.lock().unwrap().begin_pending(&space, e4);
        let rev_notify = state.lock().unwrap().revoke(&space, e4);
        rev_notify.notify_waiters();
        assert!(matches!(
            state.lock().unwrap().classify(&space, e4),
            WriterReadGuard::NotOwner
        ));
        state.lock().unwrap().grant_pending(&space, e4, stale_tok);
        stale_notify.notify_waiters();
        assert!(
            matches!(
                state.lock().unwrap().classify(&space, e4),
                WriterReadGuard::NotOwner
            ),
            "stale guard for <= revoked_through must not resurrect revoked epoch"
        );

        let (tok5, notify5) = state.lock().unwrap().begin_pending(&space, e5);
        assert!(matches!(
            state.lock().unwrap().classify(&space, e5),
            WriterReadGuard::PendingLocalGrant(_)
        ));
        state.lock().unwrap().grant_pending(&space, e5, tok5);
        notify5.notify_waiters();
        assert!(matches!(
            state.lock().unwrap().classify(&space, e5),
            WriterReadGuard::Owned
        ));
    }
}
