use std::{
    collections::{BTreeMap, HashMap, HashSet},
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};

use notarium_core::{
    DomainError,
    classes::DocClass,
    error::{PortError, ValidationReason},
    ids::{
        CommandKey, ContentDigest, FolderId, LeaseEpoch, NoteId, PrincipalId, RevisionId, SpaceId,
        SpaceSeq,
    },
    model::{HistoryScope, Lifecycle},
    ports::{AuthorityGuard, CallBudget, ConfirmedChatStep, FolderChangeEffects},
};
use serde::Serialize;
use sqlx::Row;
use tokio::{
    sync::{Mutex, Notify, OwnedRwLockWriteGuard, RwLock, mpsc, oneshot},
    task::JoinHandle,
};

use crate::{
    BoxFuture,
    blobs::{PendingDirSyncs, StagedBlobTicket},
    codec::{
        cancelled_not_committed, deadline_not_committed, doc_class_to_db, internal_not_committed,
        lifecycle_to_db, now_unix_ms, unavailable_retryable, unknown_commit_non_idempotent,
        unknown_commit_outcome,
    },
    config::WriterConfig,
    peers::archive_import::{ArchiveAdmission, check_admission},
    runtime::{
        CanonicalInner, SpaceRecord, SqlDriverState, are_any_notes_purge_fenced_tx,
        lock_and_load_space_outer_tx,
    },
    sql_exec::{BackendConn, PgTransactionLease, WriteTransaction},
};

pub(crate) mod fingerprint;
pub(crate) mod replay;

#[derive(Clone, Debug)]
pub struct CommandIdentitySpec {
    pub actor: PrincipalId,
    pub command_key: CommandKey,
    pub command_hash: ContentDigest,
    fingerprint_proof: Option<Arc<fingerprint::ConfirmedCommandProof>>,
    pub(crate) archive_admission: Option<Arc<crate::peers::archive_import::ArchiveAdmission>>,
    pub(crate) require_receipt_detail: bool,
    pub(crate) authority: Option<Arc<replay::ReplayAuthority>>,
}
impl CommandIdentitySpec {
    pub fn new(actor: PrincipalId, command_key: CommandKey, command_hash: ContentDigest) -> Self {
        Self {
            actor,
            command_key,
            command_hash,
            authority: None,
            fingerprint_proof: None,
            archive_admission: None,
            require_receipt_detail: false,
        }
    }
    pub(crate) fn confirmed_chat_step(&self) -> Option<&Arc<ConfirmedChatStep>> {
        self.fingerprint_proof.as_deref().map(|proof| &proof.step)
    }

    pub(crate) fn canonical_effect(&self) -> Option<&AuthorityGuard> {
        self.authority.as_deref()?.canonical_effect.as_ref()
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SemanticCutMismatchKind {
    CursorStale,
    CurrentHeadConflict,
}

#[derive(Clone, Debug)]
pub struct BatchEventDraft {
    pub space_seq: SpaceSeq,
    pub entity_type: String,
    pub entity_id: String,
    pub op_kind: String,
    pub rev_id: RevisionId,
    pub lifecycle: Lifecycle,
    pub doc_class: Option<DocClass>,
    pub folder_effects: FolderChangeEffects,
}

#[derive(Clone, Debug)]
pub struct ChangePayloadDraft {
    pub payload_id: String,
    pub codec: String,
    pub effect_msgpack: Vec<u8>,
    pub owner_note_ids: Vec<NoteId>,
}

#[derive(Debug)]
pub struct ItemCommitArtifacts {
    pub command_id: String,
    pub command_kind: String,
    pub events: Vec<BatchEventDraft>,
    pub change_payload: Option<ChangePayloadDraft>,
    pub receipt_detail_blob: Option<Vec<u8>>,
    pub receipt_sanitized_blob: Vec<u8>,
    pub receipt_owner_note_ids: Vec<NoteId>,
    pub response_bytes: Vec<u8>,
    pub receipt_only: bool,
}

pub(crate) enum CommitAction {
    Confirmed(Box<dyn FnOnce() + Send>),
    ConfirmedOrUnknown(Box<dyn FnOnce() + Send>),
}

impl CommitAction {
    pub(crate) fn settle(self, confirmed: bool) {
        match self {
            Self::Confirmed(action) if confirmed => action(),
            Self::ConfirmedOrUnknown(action) => action(),
            Self::Confirmed(_) => {}
        }
    }
}

impl ItemCommitArtifacts {
    pub(crate) fn unsequenced(response_bytes: Vec<u8>) -> Self {
        Self {
            command_id: String::new(),
            command_kind: String::new(),
            events: Vec::new(),
            change_payload: None,
            receipt_detail_blob: None,
            receipt_sanitized_blob: Vec::new(),
            receipt_owner_note_ids: Vec::new(),
            response_bytes,
            receipt_only: false,
        }
    }

    pub(crate) fn no_op_receipt(response_bytes: Vec<u8>, receipt_sanitized_blob: Vec<u8>) -> Self {
        Self {
            command_id: String::new(),
            command_kind: String::new(),
            events: Vec::new(),
            change_payload: None,
            receipt_detail_blob: None,
            receipt_sanitized_blob,
            receipt_owner_note_ids: Vec::new(),
            response_bytes,
            receipt_only: true,
        }
    }
}

pub struct ItemExecCtx {
    before_commit: Option<BeforeCommit>,
    pub scope: HistoryScope,
    pub space: notarium_core::auth::Space,
    pub active_epoch: LeaseEpoch,
    pub root_folder_id: FolderId,
    effective_cut_before: SpaceSeq,
    current_seq: SpaceSeq,
    allocated_count: u64,
    receipt_status: &'static str,
    pending_dir_syncs: PendingDirSyncs,
    retained_tickets: Vec<StagedBlobTicket>,
    retained_guards: Vec<Box<dyn Send>>,
    archive_commit: Option<crate::peers::archive_import::ArchiveCommitGuard>,
    after_commit: Vec<CommitAction>,
    delivery_taint: Option<
        Box<(
            notarium_core::auth::EngineAuthContext,
            notarium_core::auth::PendingTaint,
        )>,
    >,
}

type BeforeCommit = Box<dyn FnOnce() -> Result<(), PortError> + Send>;
pub(crate) type StandaloneCommitCheck = Box<dyn Fn() -> Result<(), PortError> + Send + Sync>;

impl ItemExecCtx {
    /// A filesystem observation must still be current after staging and fsync.
    pub(crate) fn require_before_commit(
        &mut self,
        check: impl FnOnce() -> Result<(), PortError> + Send + 'static,
    ) {
        self.before_commit = Some(Box::new(check));
    }

    pub fn effective_cut_before(&self) -> SpaceSeq {
        self.effective_cut_before
    }

    pub fn current_seq(&self) -> SpaceSeq {
        self.current_seq
    }

    pub fn allocated_count(&self) -> u64 {
        self.allocated_count
    }

    /// Marks this command's initial `command_receipts` row as `'pending_purge'` during Step 1 of D2 Purge/MintAndPurge.
    pub(crate) fn mark_receipt_pending_purge(&mut self) {
        self.receipt_status = "pending_purge";
    }

    /// Validates up front that allocating `count` contiguous sequences will not overflow `SpaceSeq::MAX`,
    /// returning `(first_seq, last_seq)` (`visibility_seq = last_seq`).
    pub fn preview_seq_range(&self, count: u64) -> Result<(SpaceSeq, SpaceSeq), PortError> {
        if count == 0 {
            return Err(internal_not_committed(
                "zero_seq_allocation",
                "atomic command must allocate at least 1 SpaceSeq",
            ));
        }
        let first = self.current_seq.checked_next()?;
        let last_raw = self
            .current_seq
            .get()
            .checked_add(count)
            .ok_or_else(|| DomainError::validation(ValidationReason::SequenceOverflow))?;
        let last = SpaceSeq::new(last_raw)?;
        Ok((first, last))
    }

    pub fn alloc_next_seq(&mut self) -> Result<SpaceSeq, PortError> {
        let next = self.current_seq.checked_next()?;
        self.current_seq = next;
        self.allocated_count += 1;
        Ok(next)
    }

    /// Retains a Phase-1 `StagedBlobTicket` through outer SQL commit/rollback
    /// and merges its directory `fsync` targets into the coalesced batch set.
    pub fn record_staged_ticket(&mut self, ticket: StagedBlobTicket) {
        self.pending_dir_syncs.merge(&ticket.local_pending_dirs);
        self.retained_tickets.push(ticket);
    }

    /// Retains a runtime lock guard (such as `OwnedMutexGuard<RoomFenceState>`) until AFTER
    /// the outer SQL batch transaction commits or rolls back.
    pub fn retain_until_batch_commit<G: Send + 'static>(&mut self, guard: G) {
        self.retained_guards.push(Box::new(guard));
    }

    pub(crate) fn guard_archive_commit(
        &mut self,
        authority: Option<crate::peers::archive_import::ArchiveCommitAuthority>,
        expires: i64,
    ) {
        self.archive_commit = Some(crate::peers::archive_import::ArchiveCommitGuard::new(
            authority, expires,
        ));
    }

    pub(crate) fn on_commit(&mut self, action: impl FnOnce() + Send + 'static) {
        self.after_commit
            .push(CommitAction::Confirmed(Box::new(action)));
    }

    pub(crate) fn on_commit_or_unknown(&mut self, action: impl FnOnce() + Send + 'static) {
        self.after_commit
            .push(CommitAction::ConfirmedOrUnknown(Box::new(action)));
    }

    /// Records caller `BranchTaint` to be committed strictly on the caller side
    /// AFTER reply receipt and full response decoding (never asynchronously from
    /// the writer task after a caller-side timeout or `UnknownCommitOutcome`).
    pub(crate) fn record_delivery_taint(
        &mut self,
        auth: notarium_core::auth::EngineAuthContext,
        taint: notarium_core::auth::PendingTaint,
    ) {
        if !taint.will_taint() {
            taint.discard();
            return;
        }
        match &mut self.delivery_taint {
            Some(existing) => existing.1.merge(taint),
            None => self.delivery_taint = Some(Box::new((auth, taint))),
        }
    }
}

pub type ItemExecuteFn = Box<
    dyn for<'a> FnOnce(
            &'a mut BackendConn<'_>,
            &'a mut ItemExecCtx,
        ) -> BoxFuture<'a, Result<ItemCommitArtifacts, PortError>>
        + Send,
>;

pub struct PreparedWriteIntent {
    pub scope: HistoryScope,
    pub active_epoch: LeaseEpoch,
    pub idempotency: Option<CommandIdentitySpec>,
    pub source_note_ids: Vec<NoteId>,
    pub staged_bytes: u64,
    pub required_semantic_cut: Option<(SpaceSeq, SemanticCutMismatchKind)>,
    pub execute: ItemExecuteFn,
}

struct BatchWriteIntent {
    prepared: PreparedWriteIntent,
    is_purge: bool,
    room_wal: Option<RoomWalMode>,
    canonical_effect: Option<AuthorityGuard>,
}

struct RoomWalMode {
    /// PostgreSQL uses the expected writer lease. SQLite already owns the data root.
    check_space_lease: bool,
    replay_safe: bool,
}

impl From<PreparedWriteIntent> for BatchWriteIntent {
    fn from(prepared: PreparedWriteIntent) -> Self {
        Self {
            prepared,
            is_purge: false,
            room_wal: None,
            canonical_effect: None,
        }
    }
}

impl BatchWriteIntent {
    fn archive_admission(&self) -> Option<&Arc<crate::peers::archive_import::ArchiveAdmission>> {
        self.prepared
            .idempotency
            .as_ref()?
            .archive_admission
            .as_ref()
    }

    fn canonical_effect(&self) -> Option<&AuthorityGuard> {
        self.canonical_effect.as_ref().or_else(|| {
            self.prepared
                .idempotency
                .as_ref()
                .and_then(CommandIdentitySpec::canonical_effect)
        })
    }

    fn expected_epoch(&self) -> Option<LeaseEpoch> {
        match &self.room_wal {
            Some(mode) if !mode.check_space_lease => None,
            _ => Some(self.prepared.active_epoch),
        }
    }

    fn replay_safe(&self) -> bool {
        self.prepared.idempotency.is_some()
            || self.room_wal.as_ref().is_some_and(|mode| mode.replay_safe)
    }
}

pub(crate) struct RawWriteOutcome {
    pub(crate) bytes: Vec<u8>,
    pub(crate) replayed: bool,
    pub(crate) delivery_taint: Option<
        Box<(
            notarium_core::auth::EngineAuthContext,
            notarium_core::auth::PendingTaint,
        )>,
    >,
}

type BatchGroupReply = Result<(Vec<Result<RawWriteOutcome, PortError>>, SpaceSeq), PortError>;
type BoxedAny = Box<dyn std::any::Any + Send>;
type StandaloneOpFn = Box<
    dyn for<'a> FnOnce(
            &'a mut BackendConn<'_>,
            Option<AuthorityGuard>,
        ) -> BoxFuture<'a, Result<BoxedAny, PortError>>
        + Send,
>;
type StandaloneAfterCommitFn = Box<dyn FnOnce(BoxedAny) -> Result<BoxedAny, PortError> + Send>;

struct RevokeStandaloneOnDrop {
    permission: Arc<AtomicBool>,
    cancel_notify: Arc<Notify>,
}

impl RevokeStandaloneOnDrop {
    fn revoke(&self) -> bool {
        let pending = self.permission.swap(false, Ordering::AcqRel);
        if pending {
            self.cancel_notify.notify_waiters();
        }
        pending
    }
}

impl Drop for RevokeStandaloneOnDrop {
    fn drop(&mut self) {
        self.revoke();
    }
}

pub(crate) fn internal_unbounded_budget() -> CallBudget {
    CallBudget {
        request: notarium_core::ids::RequestId::from_bytes([0u8; 16]),
        cancellation: notarium_core::ports::Cancellation::default(),
        remaining: Duration::from_secs(300),
    }
}

struct StandaloneWrite {
    visible_space: Option<SpaceId>,
    timing: Option<(CallBudget, crate::domain::common::CommandDeadline)>,
    registration: Option<AuthorityGuard>,
    before_commit: Option<StandaloneCommitCheck>,
    commit_permission: Arc<AtomicBool>,
    cancel_notify: Arc<Notify>,
    reservation: QueueReservation,
    op: StandaloneOpFn,
    after_commit: StandaloneAfterCommitFn,
    reply_tx: oneshot::Sender<Result<BoxedAny, PortError>>,
}

enum QueuedWriteEntry {
    Single {
        intent: BatchWriteIntent,
        reservation: QueueReservation,
        reply_tx: oneshot::Sender<Result<RawWriteOutcome, PortError>>,
    },
    RoomWal {
        intent: BatchWriteIntent,
        reservation: QueueReservation,
        reply_tx: oneshot::Sender<Result<RawWriteOutcome, PortError>>,
    },
    Group {
        space_id: SpaceId,
        intents: Vec<PreparedWriteIntent>,
        mode: GroupMode,
        reservation: QueueReservation,
        reply_tx: oneshot::Sender<BatchGroupReply>,
    },
    Standalone(Box<StandaloneWrite>),
}

/// Deterministic fault hooks for storage tests.
#[cfg(feature = "test-support")]
#[doc(hidden)]
#[derive(Default)]
pub struct WriterFaultState {
    pub drop_commit_response_once: AtomicBool,
    pub drop_auxiliary_commit_response_once: AtomicBool,
    pub rollback_commit_response_once: AtomicBool,
    pub drop_room_open_response_once: AtomicBool,
    pub room_wal_admission_pause_once: std::sync::Mutex<Option<RoomWalAdmissionPause>>,
    pub guarded_admission_pause_once: std::sync::Mutex<Option<TestPauseGate>>,
    pub single_enqueued_once: std::sync::Mutex<Option<oneshot::Sender<()>>>,
    pub active_sql_pause_once: std::sync::Mutex<Option<ActiveSqlPauseGate>>,
    pub planned_observation_pause_once: std::sync::Mutex<Option<PlannedObservationPause>>,
    pub safe_point_blocked_waiters: AtomicUsize,
    pub safe_point_blocked_notify: Notify,
    pub pre_commit_space_delays: Mutex<HashMap<SpaceId, Duration>>,
    pub archive_ack: Mutex<Option<Arc<ArchiveAckGate>>>,
}

#[cfg(feature = "test-support")]
impl WriterFaultState {
    pub(crate) async fn delay_before_commit(&self, space: &SpaceId) {
        let delay = self
            .pre_commit_space_delays
            .lock()
            .await
            .get(space)
            .copied();
        if let Some(delay) = delay {
            tokio::time::sleep(delay).await;
        }
    }
}

/// Test-only rendezvous after SQL durability and before the caller's reply.
#[cfg(feature = "test-support")]
pub struct ArchiveAckGate {
    remaining: AtomicUsize,
    durable: Notify,
    resume: Notify,
}

#[cfg(feature = "test-support")]
impl ArchiveAckGate {
    pub fn new(items: usize) -> Self {
        assert!(items > 0);
        Self {
            remaining: AtomicUsize::new(items),
            durable: Notify::new(),
            resume: Notify::new(),
        }
    }

    pub async fn wait_until_durable(&self) {
        self.durable.notified().await;
    }

    pub fn resume(&self) {
        self.resume.notify_one();
    }

    async fn after_batch(&self, items: usize) {
        let before = self
            .remaining
            .try_update(Ordering::AcqRel, Ordering::Acquire, |remaining| {
                Some(remaining.saturating_sub(items))
            })
            .expect("the update always succeeds");
        if before > 0 && before <= items {
            self.durable.notify_one();
            self.resume.notified().await;
        }
    }
}

#[cfg(not(feature = "test-support"))]
#[derive(Clone, Default)]
pub(crate) struct WriterFaultState;

#[cfg(feature = "test-support")]
type FaultHandle = Arc<WriterFaultState>;
#[cfg(not(feature = "test-support"))]
type FaultHandle = WriterFaultState;

#[cfg(feature = "test-support")]
pub struct TestPauseGate {
    pub entered: oneshot::Sender<()>,
    pub release: oneshot::Receiver<()>,
}

#[cfg(feature = "test-support")]
pub struct ActiveSqlPauseGate {
    pub entered: oneshot::Sender<notarium_core::ports::Cancellation>,
    pub release: oneshot::Receiver<()>,
}

#[cfg(feature = "test-support")]
async fn maybe_pause_active_sql(faults: &WriterFaultState, guard: Option<&AuthorityGuard>) {
    let Some(guard) = guard else {
        return;
    };
    pause_active_sql(faults, guard.cancellation()).await;
}

#[cfg(feature = "test-support")]
async fn pause_active_sql(
    faults: &WriterFaultState,
    cancellation: &notarium_core::ports::Cancellation,
) {
    let pause = faults
        .active_sql_pause_once
        .lock()
        .expect("active sql pause mutex")
        .take();
    if let Some(pause) = pause {
        let _ = pause.entered.send(cancellation.clone());
        let _ = pause.release.await;
    }
}

#[cfg(feature = "test-support")]
pub type RoomWalAdmissionPause = TestPauseGate;

#[cfg(feature = "test-support")]
pub type PlannedObservationPause = TestPauseGate;

/// Holds the authors' live registrations while invoking the synchronous enqueue.
pub type RoomWalAdmission<'a> = dyn Fn(&mut dyn FnMut()) -> Result<(), PortError> + Sync + 'a;

/// Opt-in Phase-2 batch commit latency recorder (`(duration_ns, logical_items)`).
#[cfg(feature = "test-support")]
#[derive(Default)]
pub struct BatchCommitTelemetry {
    enabled: AtomicBool,
    samples: std::sync::Mutex<Vec<(u64, u32)>>,
}

#[cfg(feature = "test-support")]
impl BatchCommitTelemetry {
    pub fn set_enabled(&self, enabled: bool) {
        self.enabled.store(enabled, Ordering::SeqCst);
        if enabled {
            let mut guard = self.samples.lock().unwrap_or_else(|p| p.into_inner());
            guard.clear();
        }
    }

    pub fn take_samples(&self) -> Vec<(u64, u32)> {
        let mut guard = self.samples.lock().unwrap_or_else(|p| p.into_inner());
        std::mem::take(&mut *guard)
    }

    fn record(&self, duration_ns: u64, items: u32) {
        if self.enabled.load(Ordering::Relaxed) {
            let mut guard = self.samples.lock().unwrap_or_else(|p| p.into_inner());
            guard.push((duration_ns, items));
        }
    }
}

#[cfg(not(feature = "test-support"))]
#[derive(Clone, Default)]
pub(crate) struct BatchCommitTelemetry;

#[cfg(feature = "test-support")]
type TelemetryHandle = Arc<BatchCommitTelemetry>;
#[cfg(not(feature = "test-support"))]
type TelemetryHandle = BatchCommitTelemetry;

struct StagedByteLimiter {
    max_bytes: u64,
    in_flight: AtomicU64,
    notify: Notify,
}

struct QueueReservation {
    _bytes: StagedByteReservation,
    _space: Option<crate::runtime::disclosure::SpaceMutation>,
}

enum GroupMode {
    Shared,
    Isolated,
    ArchiveClaim(Box<ArchiveClaim>),
}

type PendingClaims = std::sync::Mutex<HashSet<(SpaceId, crate::ArchiveJobClass)>>;

// A timed-out poll can still be queued behind a slow writer. Reserve its
// Space and class until the writer settles, including after caller drop.
struct ArchiveClaim {
    key: (SpaceId, crate::ArchiveJobClass),
    deadline: crate::domain::common::CommandDeadline,
    budget: CallBudget,
    pending: Arc<PendingClaims>,
}

impl Drop for ArchiveClaim {
    fn drop(&mut self) {
        self.pending
            .lock()
            .expect("pending claims")
            .remove(&self.key);
    }
}

impl ArchiveClaim {
    fn check(&self, reply: &oneshot::Sender<BatchGroupReply>) -> Result<(), PortError> {
        self.deadline.remaining(&self.budget)?;
        if reply.is_closed() {
            return Err(cancelled_not_committed(
                "archive_claim_abandoned",
                "archive worker stopped waiting for a claim",
            ));
        }
        Ok(())
    }
}

struct StagedByteReservation {
    limiter: Arc<StagedByteLimiter>,
    bytes: u64,
}

impl Drop for StagedByteReservation {
    fn drop(&mut self) {
        if self.bytes != 0 {
            self.limiter
                .in_flight
                .fetch_sub(self.bytes, Ordering::Release);
            self.limiter.notify.notify_waiters();
        }
    }
}

impl StagedByteLimiter {
    fn new(max_bytes: u64) -> Self {
        Self {
            max_bytes,
            in_flight: AtomicU64::new(0),
            notify: Notify::new(),
        }
    }

    async fn acquire(
        self: &Arc<Self>,
        bytes: u64,
        budget: &CallBudget,
        deadline: tokio::time::Instant,
    ) -> Result<StagedByteReservation, PortError> {
        if bytes > self.max_bytes {
            return Err(unavailable_retryable(
                "writer_staged_bytes_exceeds_max",
                format!(
                    "prepared command staged bytes ({bytes}) exceed max_staged_bytes ({})",
                    self.max_bytes
                ),
                Duration::from_millis(50),
            ));
        }

        loop {
            if budget.cancellation.is_cancelled() {
                return Err(cancelled_not_committed(
                    "writer_cancelled_before_admission",
                    "write cancelled while waiting for staged byte budget",
                ));
            }
            let notified = self.notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            let cur = self.in_flight.load(Ordering::Acquire);
            if bytes <= self.max_bytes.saturating_sub(cur) {
                if self
                    .in_flight
                    .compare_exchange_weak(cur, cur + bytes, Ordering::AcqRel, Ordering::Acquire)
                    .is_ok()
                {
                    return Ok(StagedByteReservation {
                        limiter: Arc::clone(self),
                        bytes,
                    });
                }
                continue;
            }

            if tokio::time::Instant::now() >= deadline {
                return Err(deadline_not_committed(
                    "writer_byte_backpressure_deadline",
                    "write deadline exceeded waiting for staged byte budget",
                ));
            }
            tokio::select! {
                _ = budget.cancellation.cancelled() => continue,
                _ = notified => {}
                _ = tokio::time::sleep_until(deadline) => {
                    return Err(deadline_not_committed(
                        "writer_byte_backpressure_deadline",
                        "write deadline exceeded waiting for staged byte budget",
                    ));
                }
            }
        }
    }
}

/// Guard holding all Phase-2 writer commits paused at a clean transaction boundary
/// (used by D1 SQLite WAL `RESTART`/`TRUNCATE` reset and `<1 ms` paired backup pause).
pub struct WriterSafePointGuard {
    _guard: OwnedRwLockWriteGuard<()>,
}

#[derive(Default)]
pub(crate) struct ActiveWriteOpTracker {
    active_ops: AtomicUsize,
    in_phase2_items: AtomicUsize,
    notify: Notify,
    phase1_drained_notify: Notify,
}

pub(crate) struct ActiveWriteOpGuard {
    tracker: Arc<ActiveWriteOpTracker>,
    weight: usize,
    pg_space: Option<(SpaceId, Arc<PgSpaces>)>,
}

impl Drop for ActiveWriteOpGuard {
    fn drop(&mut self) {
        if self.weight > 0 {
            let previous = self
                .tracker
                .active_ops
                .fetch_sub(self.weight, Ordering::AcqRel);
            if previous == self.weight
                && let Some((space_id, spaces)) = &self.pg_space
            {
                let mut map = spaces.lock().expect("pg spaces");
                if map.get(space_id).is_some_and(|s| {
                    s.queue.is_none() && s.tracker.active_ops.load(Ordering::Acquire) == 0
                }) {
                    map.remove(space_id);
                }
            }
            self.tracker.notify.notify_waiters();
        }
    }
}

enum CoordinatorMode {
    Sqlite {
        tx: std::sync::Mutex<Option<mpsc::Sender<QueuedWriteEntry>>>,
        worker: Mutex<Option<JoinHandle<()>>>,
        tracker: Arc<ActiveWriteOpTracker>,
    },
    Postgres {
        spaces: Arc<PgSpaces>,
    },
}

type PgSpaces = std::sync::Mutex<HashMap<SpaceId, PgSpace>>;

#[derive(Default)]
struct PgSpace {
    tracker: Arc<ActiveWriteOpTracker>,
    queue: Option<SpaceQueueHandle>,
}

struct SpaceQueueHandle {
    tx: mpsc::Sender<QueuedWriteEntry>,
    worker: JoinHandle<()>,
}

pub struct WriteCoordinator {
    cfg: WriterConfig,
    accepting: AtomicBool,
    byte_limiter: Arc<StagedByteLimiter>,
    commit_gate: Arc<RwLock<()>>,
    faults: FaultHandle,
    batch_telemetry: TelemetryHandle,
    mode: CoordinatorMode,
    pending_claims: Arc<PendingClaims>,
}

struct WriterWait<'a> {
    budget: &'a CallBudget,
    deadline: tokio::time::Instant,
    room_wal_admission: Option<&'a RoomWalAdmission<'a>>,
}

impl<'a> WriterWait<'a> {
    fn from_budget(budget: &'a CallBudget) -> Self {
        Self {
            budget,
            deadline: crate::runtime::deadline_after(tokio::time::Instant::now(), budget.remaining),
            room_wal_admission: None,
        }
    }

    #[cfg(feature = "test-support")]
    async fn pause_admission(&self, pause: TestPauseGate) -> Result<(), PortError> {
        let abandoned = || {
            cancelled_not_committed(
                "writer_admission_pause_abandoned",
                "writer admission pause was abandoned before enqueue",
            )
        };
        pause.entered.send(()).map_err(|_| abandoned())?;
        tokio::select! {
            biased;
            _ = self.budget.cancellation.cancelled() => Err(abandoned()),
            _ = tokio::time::sleep_until(self.deadline) => Err(deadline_not_committed(
                "writer_admission_pause_deadline", "writer admission pause expired before enqueue",
            )),
            result = pause.release => result.map_err(|_| abandoned()),
        }
    }

    async fn acknowledgement<T>(&self, reply: oneshot::Receiver<T>) -> Option<T> {
        // The actor owns the admitted work, even after the caller stops waiting.
        tokio::select! {
            biased;
            result = reply => result.ok(),
            _ = self.budget.cancellation.cancelled() => None,
            _ = tokio::time::sleep_until(self.deadline) => None,
        }
    }
}

impl WriteCoordinator {
    pub(crate) fn start(inner: &Arc<CanonicalInner>) -> Arc<Self> {
        let cfg = inner.config.writer;
        let byte_limiter = Arc::new(StagedByteLimiter::new(cfg.staged_byte_limit()));
        let commit_gate = Arc::new(RwLock::new(()));
        let faults = FaultHandle::default();
        let batch_telemetry = TelemetryHandle::default();

        let mode = match &inner.sql {
            SqlDriverState::Sqlite { .. } => {
                let (tx, rx) = mpsc::channel(cfg.mailbox_capacity.max(1));
                let tracker = Arc::new(ActiveWriteOpTracker::default());
                let tracker_cl = Arc::clone(&tracker);
                let inner_weak = Arc::downgrade(inner);
                let gate_cl = Arc::clone(&commit_gate);
                let faults_cl = faults.clone();
                let telem_cl = batch_telemetry.clone();
                let worker = inner.backup_executor.spawn(async move {
                    run_batch_worker_loop(
                        inner_weak, rx, cfg, gate_cl, faults_cl, telem_cl, tracker_cl, None,
                    )
                    .await;
                });
                CoordinatorMode::Sqlite {
                    tx: std::sync::Mutex::new(Some(tx)),
                    worker: Mutex::new(Some(worker)),
                    tracker,
                }
            }
            SqlDriverState::Postgres { .. } => CoordinatorMode::Postgres {
                spaces: Arc::default(),
            },
        };

        Arc::new(Self {
            cfg,
            accepting: AtomicBool::new(true),
            byte_limiter,
            commit_gate,
            faults,
            batch_telemetry,
            mode,
            pending_claims: Arc::default(),
        })
    }

    pub(crate) fn enter_write_op(&self, space_id: &SpaceId, weight: usize) -> ActiveWriteOpGuard {
        let w = weight.max(1);
        let (tracker, pg_space) = match &self.mode {
            CoordinatorMode::Sqlite { tracker, .. } => {
                tracker.active_ops.fetch_add(w, Ordering::AcqRel);
                (Arc::clone(tracker), None)
            }
            CoordinatorMode::Postgres { spaces } => {
                let mut map = spaces.lock().expect("pg spaces");
                let state = map.entry(space_id.clone()).or_default();
                state.tracker.active_ops.fetch_add(w, Ordering::AcqRel);
                (
                    Arc::clone(&state.tracker),
                    Some((space_id.clone(), Arc::clone(spaces))),
                )
            }
        };
        ActiveWriteOpGuard {
            tracker,
            weight: w,
            pg_space,
        }
    }

    #[cfg(feature = "test-support")]
    pub fn faults(&self) -> &Arc<WriterFaultState> {
        &self.faults
    }

    pub(crate) fn has_active_sqlite_ops(&self) -> bool {
        self.active_sqlite_ops_count() > 0
    }

    pub(crate) fn active_sqlite_ops_count(&self) -> usize {
        match &self.mode {
            CoordinatorMode::Sqlite { tracker, .. } => tracker.active_ops.load(Ordering::Relaxed),
            CoordinatorMode::Postgres { .. } => 0,
        }
    }

    pub(crate) async fn yield_during_sqlite_phase1_burst(&self, budget: &CallBudget) {
        let CoordinatorMode::Sqlite { tracker, .. } = &self.mode else {
            return;
        };
        if tracker.active_ops.load(Ordering::Acquire) < 8
            || tracker.in_phase2_items.load(Ordering::Acquire) > 0
        {
            return;
        }
        let notified = tracker.phase1_drained_notify.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        if tracker.active_ops.load(Ordering::Acquire) < 8
            || tracker.in_phase2_items.load(Ordering::Acquire) > 0
        {
            return;
        }
        let cap = budget.remaining.min(Duration::from_millis(4));
        if cap.is_zero() {
            return;
        }
        let _ = tokio::time::timeout(cap, notified).await;
    }

    #[cfg(feature = "test-support")]
    pub fn batch_telemetry(&self) -> &Arc<BatchCommitTelemetry> {
        &self.batch_telemetry
    }

    async fn wait_for_idle_write_ops(&self) {
        loop {
            let active = |tracker: &&Arc<ActiveWriteOpTracker>| {
                tracker.active_ops.load(Ordering::Acquire) > 0
            };
            let tracker = match &self.mode {
                CoordinatorMode::Sqlite { tracker, .. } => Some(tracker).filter(active).cloned(),
                CoordinatorMode::Postgres { spaces } => spaces
                    .lock()
                    .expect("pg spaces")
                    .values()
                    .map(|state| &state.tracker)
                    .find(active)
                    .cloned(),
            };
            let Some(tracker) = tracker else { return };
            let notified = tracker.notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if tracker.active_ops.load(Ordering::Acquire) != 0 {
                notified.await;
            }
            tokio::task::yield_now().await;
        }
    }

    /// Acquires an exclusive writer safe point between Phase-2 batch commits without dropping queued items.
    pub async fn acquire_safe_point(&self) -> WriterSafePointGuard {
        let guard = Arc::clone(&self.commit_gate).write_owned().await;
        WriterSafePointGuard { _guard: guard }
    }

    /// Acquires a shared commit-gate read guard for auxiliary SQL writes that must pause during safe points.
    pub(crate) async fn acquire_commit_read_guard(&self) -> tokio::sync::OwnedRwLockReadGuard<()> {
        self.commit_gate.clone().read_owned().await
    }

    /// Enqueues a prepared write intent into `WriteBatchActor` with bounded backpressure and cancellation semantics.
    #[cfg(test)]
    pub(crate) async fn submit_raw(
        &self,
        inner: &Arc<CanonicalInner>,
        budget: &CallBudget,
        intent: PreparedWriteIntent,
    ) -> Result<Vec<u8>, PortError> {
        self.submit_raw_inner(inner, WriterWait::from_budget(budget), intent.into(), None)
            .await
            .map(|outcome| outcome.bytes)
    }

    async fn submit_raw_inner(
        &self,
        inner: &Arc<CanonicalInner>,
        wait: WriterWait<'_>,
        intent: BatchWriteIntent,
        pretracked_guard: Option<ActiveWriteOpGuard>,
    ) -> Result<RawWriteOutcome, PortError> {
        let space = &intent.prepared.scope.space_id;
        if let Some(expected) = intent.expected_epoch() {
            inner.check_writer_epoch(space, expected)?;
        }
        if let Some(guard) = intent.canonical_effect() {
            guard.check()?;
        }
        #[cfg(feature = "test-support")]
        let guarded = intent.canonical_effect().is_some();
        let _active_guard = match pretracked_guard {
            Some(g) => g,
            None => self.enter_write_op(space, 1),
        };
        let (permit, reserved_bytes) = self
            .reserve_entry(
                inner,
                space,
                wait.budget,
                wait.deadline,
                intent.prepared.staged_bytes,
            )
            .await?;
        #[cfg(feature = "test-support")]
        {
            let gate = if intent.room_wal.is_some() {
                Some(&self.faults.room_wal_admission_pause_once)
            } else if guarded {
                Some(&self.faults.guarded_admission_pause_once)
            } else {
                None
            };
            let pause = gate.and_then(|g| g.lock().expect("writer admission pause mutex").take());
            if let Some(pause) = pause {
                wait.pause_admission(pause).await?;
            }
        }
        if let Some(guard) = intent.canonical_effect() {
            guard.check()?;
        }
        check_admission(intent.archive_admission().map(Arc::as_ref))?;
        let is_idempotent = intent.replay_safe();

        let (reply_tx, reply_rx) = oneshot::channel();
        // After enqueue the writer owns settlement, including any admission checks.
        let entry = if intent.room_wal.is_some() {
            QueuedWriteEntry::RoomWal {
                intent,
                reservation: reserved_bytes,
                reply_tx,
            }
        } else {
            QueuedWriteEntry::Single {
                intent,
                reservation: reserved_bytes,
                reply_tx,
            }
        };
        if let Some(admit) = wait.room_wal_admission {
            let mut pending = Some((permit, entry));
            let result = admit(&mut || {
                if let Some((permit, entry)) = pending.take() {
                    permit.send(entry);
                }
            });
            // The durable writer reply owns the outcome once enqueue succeeds.
            if pending.is_some() {
                result?;
                return Err(internal_not_committed(
                    "writer_room_wal_not_enqueued",
                    "room WAL admission returned without enqueueing",
                ));
            }
        } else {
            permit.send(entry);
        }
        #[cfg(feature = "test-support")]
        if let Some(enqueued) = self
            .faults
            .single_enqueued_once
            .lock()
            .expect("single enqueue notification mutex")
            .take()
        {
            let _ = enqueued.send(());
        }

        match wait.acknowledgement(reply_rx).await {
            Some(outcome) => outcome,
            None => {
                if is_idempotent {
                    Err(unknown_commit_outcome(
                        "writer_worker_dropped_reply",
                        "batch writer reply unavailable after admission",
                    ))
                } else {
                    Err(unknown_commit_non_idempotent(
                        "writer_worker_dropped_reply",
                        "batch writer reply unavailable after admission",
                    ))
                }
            }
        }
    }

    /// Enqueues an ordered group of prepared intents for a single Space (`AcceptBatch` / `LinkMany`)
    /// so all items execute sequentially in input order inside one outer transaction with per-item `SAVEPOINT`s.
    async fn submit_batch_raw(
        &self,
        inner: &Arc<CanonicalInner>,
        budget: &CallBudget,
        space_id: &SpaceId,
        intents: Vec<PreparedWriteIntent>,
        mode: GroupMode,
    ) -> Result<(Vec<Result<RawWriteOutcome, PortError>>, SpaceSeq), PortError> {
        let wait = WriterWait::from_budget(budget);
        for intent in &intents {
            inner.check_writer_epoch(&intent.scope.space_id, intent.active_epoch)?;
            if let Some(guard) = intent
                .idempotency
                .as_ref()
                .and_then(CommandIdentitySpec::canonical_effect)
            {
                guard.check()?;
            }
        }
        let _active_guard = self.enter_write_op(space_id, intents.len().max(1));
        let total_staged = intents
            .iter()
            .fold(0u64, |sum, item| sum.saturating_add(item.staged_bytes));
        let (permit, reserved_bytes) = self
            .reserve_entry(inner, space_id, budget, wait.deadline, total_staged)
            .await?;
        for intent in &intents {
            if let Some(guard) = intent
                .idempotency
                .as_ref()
                .and_then(CommandIdentitySpec::canonical_effect)
            {
                guard.check()?;
            }
        }
        let all_idempotent = intents.iter().all(|i| i.idempotency.is_some());
        let (reply_tx, reply_rx) = oneshot::channel();
        permit.send(QueuedWriteEntry::Group {
            space_id: space_id.clone(),
            intents,
            mode,
            reservation: reserved_bytes,
            reply_tx,
        });

        match wait.acknowledgement(reply_rx).await {
            Some(outcome) => outcome,
            None => {
                if all_idempotent {
                    Err(unknown_commit_outcome(
                        "writer_worker_dropped_batch_reply",
                        "batch writer group reply unavailable after admission",
                    ))
                } else {
                    Err(unknown_commit_non_idempotent(
                        "writer_worker_dropped_batch_reply",
                        "batch writer group reply unavailable after admission",
                    ))
                }
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn submit_standalone(
        &self,
        inner: &Arc<CanonicalInner>,
        space: SpaceId,
        visible_space: Option<SpaceId>,
        timing: Option<(&CallBudget, crate::domain::common::CommandDeadline)>,
        registration: Option<AuthorityGuard>,
        before_commit: Option<StandaloneCommitCheck>,
        after_commit: StandaloneAfterCommitFn,
        op: StandaloneOpFn,
    ) -> Result<BoxedAny, PortError> {
        if let Some((budget, deadline)) = timing {
            deadline.remaining(budget)?;
        }
        if let Some(guard) = &registration {
            guard.check()?;
        }
        let _active_guard = self.enter_write_op(&space, 1);
        let fallback_budget = internal_unbounded_budget();
        let (reserve_budget, reserve_deadline) = match timing {
            Some((budget, deadline)) => (budget, deadline.at),
            None => (
                &fallback_budget,
                crate::runtime::deadline_after(
                    tokio::time::Instant::now(),
                    fallback_budget.remaining,
                ),
            ),
        };
        let (permit, reservation) = self
            .reserve_entry(inner, &space, reserve_budget, reserve_deadline, 0)
            .await?;

        let commit_permission = Arc::new(AtomicBool::new(true));
        let cancel_notify = Arc::new(Notify::new());
        let revoke_guard = RevokeStandaloneOnDrop {
            permission: Arc::clone(&commit_permission),
            cancel_notify: Arc::clone(&cancel_notify),
        };
        let (reply_tx, mut reply_rx) = oneshot::channel();
        permit.send(QueuedWriteEntry::Standalone(Box::new(StandaloneWrite {
            visible_space,
            timing: timing.map(|(budget, deadline)| (budget.clone(), deadline)),
            registration,
            before_commit,
            commit_permission,
            cancel_notify,
            reservation,
            op,
            after_commit,
            reply_tx,
        })));

        let waited = match timing {
            Some((budget, deadline)) => deadline.wait(budget, || &mut reply_rx).await,
            None => Ok((&mut reply_rx).await),
        };
        let error = match waited {
            Ok(Ok(result)) => return result,
            Ok(Err(err)) => internal_not_committed("standalone_reply_dropped", err.to_string()),
            Err(err) => err,
        };
        if revoke_guard.revoke() {
            Err(error)
        } else {
            Err(unknown_commit_non_idempotent(
                "standalone_commit_outcome",
                error.to_string(),
            ))
        }
    }

    async fn reserve_entry(
        &self,
        inner: &Arc<CanonicalInner>,
        space: &SpaceId,
        budget: &CallBudget,
        deadline: tokio::time::Instant,
        bytes: u64,
    ) -> Result<(mpsc::OwnedPermit<QueuedWriteEntry>, QueueReservation), PortError> {
        if !self.accepting.load(Ordering::Acquire) || inner.shutting_down.load(Ordering::Acquire) {
            return Err(unavailable_retryable(
                "writer_shutting_down",
                "canonical writer is draining",
                Duration::from_millis(100),
            ));
        }
        // Admission precedes mailbox and byte reservations. Waiting on a pinned
        // Space must leave both available to commands for unrelated Spaces.
        let space_guard = match &inner.sql {
            SqlDriverState::Sqlite { disclosures, .. } => tokio::select! {
                biased;
                _ = budget.cancellation.cancelled() => return Err(cancelled_not_committed("writer_cancelled_pre_enqueue", "write cancelled before disclosure admission")),
                _ = tokio::time::sleep_until(deadline) => return Err(deadline_not_committed("writer_disclosure_deadline", "deadline waiting for disclosure admission")),
                guard = disclosures.mutation(space) => Some(guard),
            },
            SqlDriverState::Postgres { .. } => None,
        };
        let bytes = self.byte_limiter.acquire(bytes, budget, deadline).await?;
        let sender = self.sender_for_space(inner, space)?;
        let closed = || {
            unavailable_retryable(
                "writer_channel_closed",
                "canonical writer is closed",
                Duration::from_millis(100),
            )
        };
        let permit = match sender.try_reserve_owned() {
            Ok(permit) => permit,
            Err(mpsc::error::TrySendError::Closed(_)) => return Err(closed()),
            Err(mpsc::error::TrySendError::Full(sender)) => tokio::select! {
                result = sender.reserve_owned() => result.map_err(|_| closed())?,
                _ = budget.cancellation.cancelled() => return Err(cancelled_not_committed("writer_cancelled_pre_enqueue", "write cancelled before mailbox admission")),
                _ = tokio::time::sleep_until(deadline) => return Err(deadline_not_committed("writer_mailbox_enqueue_deadline", "deadline while waiting for mailbox admission")),
            },
        };
        if budget.cancellation.is_cancelled() {
            return Err(cancelled_not_committed(
                "writer_cancelled_pre_enqueue",
                "write cancelled before mailbox admission",
            ));
        }
        if tokio::time::Instant::now() >= deadline {
            return Err(deadline_not_committed(
                "writer_mailbox_enqueue_deadline",
                "deadline before mailbox admission",
            ));
        }
        Ok((
            permit,
            QueueReservation {
                _bytes: bytes,
                _space: space_guard,
            },
        ))
    }

    fn sender_for_space(
        &self,
        inner: &Arc<CanonicalInner>,
        space_id: &SpaceId,
    ) -> Result<mpsc::Sender<QueuedWriteEntry>, PortError> {
        match &self.mode {
            CoordinatorMode::Sqlite { tx, .. } => {
                let guard = tx.lock().expect("sqlite writer tx mutex");
                guard.clone().ok_or_else(|| {
                    unavailable_retryable(
                        "sqlite_writer_drained",
                        "SQLite WriteBatchActor has shut down",
                        Duration::from_millis(100),
                    )
                })
            }
            CoordinatorMode::Postgres { spaces } => {
                let mut map = spaces.lock().expect("pg spaces");
                if !self.accepting.load(Ordering::SeqCst) {
                    return Err(unavailable_retryable(
                        "pg_writer_drained",
                        "PostgreSQL WriteBatchActor is shutting down",
                        Duration::from_millis(100),
                    ));
                }
                let state = map.entry(space_id.clone()).or_default();
                if let Some(existing) = &state.queue
                    && !existing.tx.is_closed()
                {
                    return Ok(existing.tx.clone());
                }
                let tracker = Arc::clone(&state.tracker);
                let registration = Some((space_id.clone(), Arc::downgrade(spaces)));
                let (tx, rx) = mpsc::channel(self.cfg.mailbox_capacity.max(1));
                let inner_weak = Arc::downgrade(inner);
                let gate_cl = Arc::clone(&self.commit_gate);
                let faults_cl = self.faults.clone();
                let telem_cl = self.batch_telemetry.clone();
                let cfg = self.cfg;
                let worker = inner.backup_executor.spawn(async move {
                    run_batch_worker_loop(
                        inner_weak,
                        rx,
                        cfg,
                        gate_cl,
                        faults_cl,
                        telem_cl,
                        tracker,
                        registration,
                    )
                    .await;
                });
                state.queue = Some(SpaceQueueHandle {
                    tx: tx.clone(),
                    worker,
                });
                Ok(tx)
            }
        }
    }

    /// Stops new command admission, drains and flushes all accepted items cleanly, and joins workers.
    pub async fn drain_and_shutdown(&self) {
        let _ = self.drain_and_shutdown_bounded(None).await;
    }

    /// Stops new command admission, drains accepted items, and joins workers.
    /// When `deadline` is `Some(ends)`, timed-out PostgreSQL Space writer
    /// workers are aborted rather than detached and `commit_gate.write()` is
    /// bounded by `ends`. Returns `true` if all phases completed before
    /// `deadline`.
    pub(crate) async fn drain_and_shutdown_bounded(
        &self,
        deadline: Option<tokio::time::Instant>,
    ) -> bool {
        self.accepting.store(false, Ordering::SeqCst);
        let mut completed = true;
        match &self.mode {
            CoordinatorMode::Sqlite { tx, worker, .. } => {
                let sender = tx.lock().expect("sqlite writer tx mutex").take();
                drop(sender);
                if let Some(handle) = worker.lock().await.take() {
                    let _ = handle.await;
                }
            }
            CoordinatorMode::Postgres { spaces, .. } => {
                let drained: Vec<SpaceQueueHandle> = {
                    let mut map = spaces.lock().expect("pg spaces");
                    map.drain().filter_map(|(_, v)| v.queue).collect()
                };
                let mut handles = Vec::with_capacity(drained.len());
                for SpaceQueueHandle { tx, worker } in drained {
                    drop(tx);
                    handles.push(worker);
                }
                let mut iter = handles.into_iter();
                while let Some(worker) = iter.next() {
                    match deadline {
                        Some(ends) => {
                            let abort = worker.abort_handle();
                            if tokio::time::timeout_at(ends, worker).await.is_err() {
                                abort.abort();
                                for remaining in iter {
                                    remaining.abort();
                                }
                                completed = false;
                                break;
                            }
                        }
                        None => {
                            let _ = worker.await;
                        }
                    }
                }
            }
        }
        match deadline {
            Some(ends) => {
                if tokio::time::timeout_at(ends, self.commit_gate.write())
                    .await
                    .is_err()
                {
                    completed = false;
                }
            }
            None => {
                let _ = self.commit_gate.write().await;
            }
        }
        completed
    }
}

impl crate::CanonicalStore {
    pub(crate) fn enter_write_op(
        &self,
        space_id: &SpaceId,
    ) -> Result<ActiveWriteOpGuard, PortError> {
        Ok(self.inner.writer()?.enter_write_op(space_id, 1))
    }

    /// Submits a typed idempotent or non-idempotent canonical mutation through `WriteBatchActor`,
    /// automatically handling MessagePack receipt serialization and replay.
    #[cfg(any(test, feature = "test-support"))]
    pub(crate) async fn submit_write_command<R>(
        &self,
        budget: &CallBudget,
        intent: PreparedWriteIntent,
    ) -> Result<R, PortError>
    where
        R: Serialize + serde::de::DeserializeOwned + Send + 'static,
    {
        let deadline =
            crate::runtime::deadline_after(tokio::time::Instant::now(), budget.remaining);
        self.submit_write_command_until(budget, deadline, intent, None)
            .await
    }

    #[cfg(feature = "test-support")]
    pub async fn submit_fixture_write_command(
        &self,
        budget: &CallBudget,
        intent: PreparedWriteIntent,
    ) -> Result<u64, PortError> {
        self.submit_write_command(budget, intent).await
    }

    pub(crate) async fn submit_write_command_until<R>(
        &self,
        budget: &CallBudget,
        deadline: tokio::time::Instant,
        intent: PreparedWriteIntent,
        pretracked_guard: Option<ActiveWriteOpGuard>,
    ) -> Result<R, PortError>
    where
        R: Serialize + serde::de::DeserializeOwned + Send + 'static,
    {
        self.submit_write_command_until_with_effect(
            budget,
            deadline,
            intent,
            None,
            pretracked_guard,
        )
        .await
    }

    pub(crate) async fn submit_write_command_until_with_replay<R>(
        &self,
        budget: &CallBudget,
        deadline: tokio::time::Instant,
        intent: PreparedWriteIntent,
        pretracked_guard: Option<ActiveWriteOpGuard>,
    ) -> Result<(R, bool), PortError>
    where
        R: Serialize + serde::de::DeserializeOwned + Send + 'static,
    {
        self.submit_write_command_until_with_effect_replay(
            budget,
            deadline,
            intent,
            None,
            pretracked_guard,
        )
        .await
    }

    pub(crate) async fn submit_write_command_until_with_effect<R>(
        &self,
        budget: &CallBudget,
        deadline: tokio::time::Instant,
        intent: PreparedWriteIntent,
        canonical_effect: Option<notarium_core::ports::AuthorityGuard>,
        pretracked_guard: Option<ActiveWriteOpGuard>,
    ) -> Result<R, PortError>
    where
        R: Serialize + serde::de::DeserializeOwned + Send + 'static,
    {
        self.submit_write_command_until_with_effect_replay(
            budget,
            deadline,
            intent,
            canonical_effect,
            pretracked_guard,
        )
        .await
        .map(|(value, _)| value)
    }

    pub(crate) async fn submit_write_command_until_with_effect_replay<R>(
        &self,
        budget: &CallBudget,
        deadline: tokio::time::Instant,
        intent: PreparedWriteIntent,
        canonical_effect: Option<notarium_core::ports::AuthorityGuard>,
        pretracked_guard: Option<ActiveWriteOpGuard>,
    ) -> Result<(R, bool), PortError>
    where
        R: Serialize + serde::de::DeserializeOwned + Send + 'static,
    {
        let mut batch_intent: BatchWriteIntent = intent.into();
        batch_intent.canonical_effect = canonical_effect;
        self.submit_single_intent(budget, deadline, batch_intent, pretracked_guard)
            .await
    }

    pub(crate) async fn submit_purge_intent<R>(
        &self,
        budget: &CallBudget,
        deadline: tokio::time::Instant,
        intent: PreparedWriteIntent,
    ) -> Result<(R, bool), PortError>
    where
        R: Serialize + serde::de::DeserializeOwned + Send + 'static,
    {
        let mut batch_intent: BatchWriteIntent = intent.into();
        batch_intent.is_purge = true;
        self.submit_single_intent(budget, deadline, batch_intent, None)
            .await
    }

    async fn submit_single_intent<R>(
        &self,
        budget: &CallBudget,
        deadline: tokio::time::Instant,
        intent: BatchWriteIntent,
        pretracked_guard: Option<ActiveWriteOpGuard>,
    ) -> Result<(R, bool), PortError>
    where
        R: Serialize + serde::de::DeserializeOwned + Send + 'static,
    {
        let is_idempotent = intent.prepared.idempotency.is_some();
        let writer = self.inner.writer()?;
        let outcome = writer
            .submit_raw_inner(
                &self.inner,
                WriterWait {
                    budget,
                    deadline,
                    room_wal_admission: None,
                },
                intent,
                pretracked_guard,
            )
            .await?;
        let decoded: R = match crate::codec::decode_msgpack_bounded(
            &outcome.bytes,
            crate::codec::MAX_COMMAND_OUTCOME_DECODE_BYTES,
        ) {
            Ok(val) => val,
            Err(err) => {
                if let Some(boxed) = outcome.delivery_taint {
                    let (_, pending_taint) = *boxed;
                    pending_taint.discard();
                }
                return Err(if outcome.replayed {
                    internal_not_committed("decode_replayed_receipt", err.to_string())
                } else if is_idempotent {
                    unknown_commit_outcome("decode_writer_command_outcome", err.to_string())
                } else {
                    unknown_commit_non_idempotent("decode_writer_command_outcome", err.to_string())
                });
            }
        };
        if let Some(boxed) = outcome.delivery_taint {
            let (auth, pending_taint) = *boxed;
            pending_taint.commit(&auth);
        }
        Ok((decoded, outcome.replayed))
    }

    pub(crate) async fn submit_room_wal(
        &self,
        budget: &CallBudget,
        deadline: tokio::time::Instant,
        mut intent: PreparedWriteIntent,
        replay_safe: bool,
        room_wal_admission: Option<&RoomWalAdmission<'_>>,
    ) -> Result<u64, PortError> {
        let check_space_lease = matches!(&self.inner.sql, SqlDriverState::Postgres { .. });
        if check_space_lease {
            intent.active_epoch = self.inner.writer_epoch(&intent.scope.space_id)?;
        }
        let raw = self
            .inner
            .writer()?
            .submit_raw_inner(
                &self.inner,
                WriterWait {
                    budget,
                    deadline,
                    room_wal_admission,
                },
                BatchWriteIntent {
                    prepared: intent,
                    is_purge: false,
                    room_wal: Some(RoomWalMode {
                        check_space_lease,
                        replay_safe,
                    }),
                    canonical_effect: None,
                },
                None,
            )
            .await?;
        let decoded = crate::codec::decode_msgpack_bounded(
            &raw.bytes,
            crate::codec::MAX_COMMAND_OUTCOME_DECODE_BYTES,
        )
        .map_err(|error| {
            if replay_safe {
                unknown_commit_outcome("decode_room_wal_outcome", error.to_string())
            } else {
                unknown_commit_non_idempotent("decode_room_wal_outcome", error.to_string())
            }
        })?;
        if let Some(boxed) = raw.delivery_taint {
            let (auth, pending_taint) = *boxed;
            pending_taint.commit(&auth);
        }
        Ok(decoded)
    }

    pub(crate) async fn with_standalone_command<T, R, F>(
        &self,
        space: SpaceId,
        timing: Option<(&CallBudget, crate::domain::common::CommandDeadline)>,
        after_commit: impl FnOnce(T) -> Result<R, PortError> + Send + 'static,
        op: F,
    ) -> Result<R, PortError>
    where
        F: for<'c> FnOnce(&'c mut BackendConn<'_>) -> BoxFuture<'c, Result<T, PortError>>
            + Send
            + 'static,
        T: Send + 'static,
        R: Send + 'static,
    {
        self.with_standalone_visibility_command(space, None, timing, after_commit, op)
            .await
    }

    pub(crate) async fn with_standalone_visibility_command<T, R, F>(
        &self,
        space: SpaceId,
        visible_space: Option<SpaceId>,
        timing: Option<(&CallBudget, crate::domain::common::CommandDeadline)>,
        after_commit: impl FnOnce(T) -> Result<R, PortError> + Send + 'static,
        op: F,
    ) -> Result<R, PortError>
    where
        F: for<'c> FnOnce(&'c mut BackendConn<'_>) -> BoxFuture<'c, Result<T, PortError>>
            + Send
            + 'static,
        T: Send + 'static,
        R: Send + 'static,
    {
        self.with_guarded_standalone_command(
            space,
            visible_space,
            timing,
            None,
            after_commit,
            move |tx, _| op(tx),
        )
        .await
    }

    pub(crate) async fn with_guarded_standalone_command<T, R, F>(
        &self,
        space: SpaceId,
        visible_space: Option<SpaceId>,
        timing: Option<(&CallBudget, crate::domain::common::CommandDeadline)>,
        registration: Option<AuthorityGuard>,
        after_commit: impl FnOnce(T) -> Result<R, PortError> + Send + 'static,
        op: F,
    ) -> Result<R, PortError>
    where
        F: for<'c> FnOnce(
                &'c mut BackendConn<'_>,
                Option<AuthorityGuard>,
            ) -> BoxFuture<'c, Result<T, PortError>>
            + Send
            + 'static,
        T: Send + 'static,
        R: Send + 'static,
    {
        self.with_standalone_commit_check(
            space,
            visible_space,
            timing,
            registration,
            None,
            after_commit,
            op,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn with_standalone_commit_check<T, R, F>(
        &self,
        space: SpaceId,
        visible_space: Option<SpaceId>,
        timing: Option<(&CallBudget, crate::domain::common::CommandDeadline)>,
        registration: Option<AuthorityGuard>,
        before_commit: Option<StandaloneCommitCheck>,
        after_commit: impl FnOnce(T) -> Result<R, PortError> + Send + 'static,
        op: F,
    ) -> Result<R, PortError>
    where
        F: for<'c> FnOnce(
                &'c mut BackendConn<'_>,
                Option<AuthorityGuard>,
            ) -> BoxFuture<'c, Result<T, PortError>>
            + Send
            + 'static,
        T: Send + 'static,
        R: Send + 'static,
    {
        let writer = self.inner.writer()?;
        let boxed = writer
            .submit_standalone(
                &self.inner,
                space,
                visible_space,
                timing,
                registration,
                before_commit,
                Box::new(move |value| {
                    let typed = *value.downcast::<T>().map_err(|_| {
                        internal_not_committed(
                            "standalone_type_mismatch",
                            "standalone command value type mismatch",
                        )
                    })?;
                    let result = after_commit(typed)?;
                    Ok(Box::new(result) as BoxedAny)
                }),
                Box::new(move |tx, effect| {
                    Box::pin(async move {
                        let value = op(tx, effect).await?;
                        Ok(Box::new(value) as BoxedAny)
                    })
                }),
            )
            .await?;
        boxed.downcast::<R>().map(|value| *value).map_err(|_| {
            internal_not_committed(
                "standalone_return_type_mismatch",
                "standalone command return type mismatch",
            )
        })
    }

    /// Submits an ordered group of item intents for a single Space (`AcceptBatch` / `LinkMany`)
    /// so all items run in input order with per-item `SAVEPOINT`s inside one outer transaction.
    pub(crate) async fn submit_write_batch<R>(
        &self,
        budget: &CallBudget,
        space_id: &SpaceId,
        intents: Vec<PreparedWriteIntent>,
    ) -> Result<(Vec<Result<(R, bool), PortError>>, SpaceSeq), PortError>
    where
        R: Serialize + serde::de::DeserializeOwned + Send + 'static,
    {
        self.submit_write_group(budget, space_id, intents, GroupMode::Shared)
            .await
    }

    pub(crate) async fn submit_archive_write_batch<R>(
        &self,
        budget: &CallBudget,
        space_id: &SpaceId,
        intents: Vec<PreparedWriteIntent>,
    ) -> Result<(Vec<Result<(R, bool), PortError>>, SpaceSeq), PortError>
    where
        R: Serialize + serde::de::DeserializeOwned + Send + 'static,
    {
        self.submit_write_group(budget, space_id, intents, GroupMode::Isolated)
            .await
    }

    pub(crate) async fn submit_archive_command<R>(
        &self,
        budget: &CallBudget,
        deadline: crate::domain::common::CommandDeadline,
        intent: PreparedWriteIntent,
    ) -> Result<R, PortError>
    where
        R: Serialize + serde::de::DeserializeOwned + Send + 'static,
    {
        let mut budget = budget.clone();
        budget.remaining = deadline.remaining(&budget)?;
        self.submit_isolated_command(&budget, intent, GroupMode::Isolated)
            .await
    }

    pub(crate) async fn submit_archive_claim<R>(
        &self,
        budget: &CallBudget,
        deadline: crate::domain::common::CommandDeadline,
        class: crate::ArchiveJobClass,
        intent: PreparedWriteIntent,
    ) -> Result<R, PortError>
    where
        R: Serialize + serde::de::DeserializeOwned + Send + 'static,
    {
        let mut budget = budget.clone();
        budget.remaining = deadline.remaining(&budget)?;
        let key = (intent.scope.space_id.clone(), class);
        let pending = Arc::clone(&self.inner.writer()?.pending_claims);
        if !pending.lock().expect("pending claims").insert(key.clone()) {
            return Err(DomainError::validation(ValidationReason::NotReady).into());
        }
        let claim = Box::new(ArchiveClaim {
            key,
            deadline,
            budget: budget.clone(),
            pending,
        });
        self.submit_isolated_command(&budget, intent, GroupMode::ArchiveClaim(claim))
            .await
    }

    async fn submit_isolated_command<R>(
        &self,
        budget: &CallBudget,
        intent: PreparedWriteIntent,
        mode: GroupMode,
    ) -> Result<R, PortError>
    where
        R: Serialize + serde::de::DeserializeOwned + Send + 'static,
    {
        let space = intent.scope.space_id.clone();
        let (mut items, _) = self
            .submit_write_group(budget, &space, vec![intent], mode)
            .await?;
        let (value, _) = items.pop().ok_or_else(|| {
            internal_not_committed("archive_writer_reply", "missing archive writer outcome")
        })??;
        Ok(value)
    }

    async fn submit_write_group<R>(
        &self,
        budget: &CallBudget,
        space_id: &SpaceId,
        intents: Vec<PreparedWriteIntent>,
        mode: GroupMode,
    ) -> Result<(Vec<Result<(R, bool), PortError>>, SpaceSeq), PortError>
    where
        R: Serialize + serde::de::DeserializeOwned + Send + 'static,
    {
        let is_idempotent_flags: Vec<bool> = intents
            .iter()
            .map(|intent| intent.idempotency.is_some())
            .collect();
        let writer = self.inner.writer()?;
        let (raw_items, effective_cut) = writer
            .submit_batch_raw(&self.inner, budget, space_id, intents, mode)
            .await?;
        let mut decoded = Vec::with_capacity(raw_items.len());
        let mut pending_taints: Vec<
            Box<(
                notarium_core::auth::EngineAuthContext,
                notarium_core::auth::PendingTaint,
            )>,
        > = Vec::new();
        let discard_all = |taints: Vec<
            Box<(
                notarium_core::auth::EngineAuthContext,
                notarium_core::auth::PendingTaint,
            )>,
        >| {
            for boxed in taints {
                let (_, pending_taint) = *boxed;
                pending_taint.discard();
            }
        };
        let mut raw_iter = raw_items.into_iter().enumerate();
        while let Some((idx, raw_res)) = raw_iter.next() {
            match raw_res {
                Ok(outcome) => {
                    let val: R = match crate::codec::decode_msgpack_bounded(
                        &outcome.bytes,
                        crate::codec::MAX_COMMAND_OUTCOME_DECODE_BYTES,
                    ) {
                        Ok(val) => val,
                        Err(err) => {
                            if let Some(boxed) = outcome.delivery_taint {
                                let (_, pending_taint) = *boxed;
                                pending_taint.discard();
                            }
                            if outcome.replayed {
                                decoded.push(Err(internal_not_committed(
                                    "decode_replayed_receipt",
                                    err.to_string(),
                                )));
                                continue;
                            }
                            for (_, rest) in raw_iter {
                                if let Ok(RawWriteOutcome {
                                    delivery_taint: Some(boxed),
                                    ..
                                }) = rest
                                {
                                    let (_, pending_taint) = *boxed;
                                    pending_taint.discard();
                                }
                            }
                            discard_all(pending_taints);
                            let is_idempotent =
                                is_idempotent_flags.get(idx).copied().unwrap_or(false);
                            return Err(if is_idempotent {
                                unknown_commit_outcome(
                                    "decode_writer_batch_item_outcome",
                                    err.to_string(),
                                )
                            } else {
                                unknown_commit_non_idempotent(
                                    "decode_writer_batch_item_outcome",
                                    err.to_string(),
                                )
                            });
                        }
                    };
                    if let Some(boxed) = outcome.delivery_taint {
                        pending_taints.push(boxed);
                    }
                    decoded.push(Ok((val, outcome.replayed)));
                }
                Err(err) => decoded.push(Err(err)),
            }
        }
        for boxed in pending_taints {
            let (auth, pending_taint) = *boxed;
            pending_taint.commit(&auth);
        }
        Ok((decoded, effective_cut))
    }

    /// Helper to encode a typed command response into both `receipt_response_blob` and `response_bytes`.
    pub fn encode_command_outcome<R: Serialize>(outcome: &R) -> Result<Vec<u8>, PortError> {
        crate::codec::encode_msgpack_bounded::<{ crate::codec::MAX_COMMAND_OUTCOME_DECODE_BYTES }>(
            outcome,
            "encode_writer_command_outcome",
        )?
        .ok_or_else(|| {
            internal_not_committed(
                "command_outcome_too_large",
                format!(
                    "encoded command outcome exceeds limit ({} bytes)",
                    crate::codec::MAX_COMMAND_OUTCOME_DECODE_BYTES
                ),
            )
        })
    }

    #[cfg(feature = "test-support")]
    pub fn writer_faults(&self) -> Result<Arc<WriterFaultState>, PortError> {
        Ok(Arc::clone(self.inner.writer()?.faults()))
    }

    #[cfg(feature = "test-support")]
    pub fn retained_pg_writer_spaces_for_test(&self) -> Result<usize, PortError> {
        let CoordinatorMode::Postgres { spaces } = &self.inner.writer()?.mode else {
            return Ok(0);
        };
        Ok(spaces.lock().expect("pg spaces").len())
    }

    #[cfg(feature = "test-support")]
    pub fn has_active_sqlite_writes_for_test(&self) -> Result<bool, PortError> {
        Ok(self.inner.writer()?.has_active_sqlite_ops())
    }

    /// Observes admitted writes for up to 20 ms while both writer gates remain open.
    /// This is a scheduling hint. The paired pause still acquires both safe points.
    pub(crate) async fn wait_for_backup_write_gap(
        &self,
        budget: &CallBudget,
    ) -> Result<(), PortError> {
        let started = Instant::now();
        let writer = self.inner.writer()?;
        let wait = Duration::from_millis(20).min(budget.remaining);
        tokio::select! {
            biased;
            () = budget.cancellation.cancelled() => {
                return Err(cancelled_not_committed("backup_writer_wait", "backup stopped before pausing"));
            }
            () = writer.wait_for_idle_write_ops() => {}
            () = tokio::time::sleep(wait) => {}
        }
        if started.elapsed() >= budget.remaining {
            return Err(deadline_not_committed(
                "backup_writer_wait",
                "backup deadline elapsed before pausing",
            ));
        }
        Ok(())
    }

    #[cfg(feature = "test-support")]
    pub async fn acquire_writer_safe_point(&self) -> Result<WriterSafePointGuard, PortError> {
        self.inner.writer_safe_point().await
    }

    /// Enables or resets opt-in Phase-2 batch commit latency collection (`(duration_ns, logical_items)`).
    #[cfg(feature = "test-support")]
    pub fn set_writer_batch_telemetry(&self, enabled: bool) -> Result<(), PortError> {
        self.inner.writer()?.batch_telemetry().set_enabled(enabled);
        Ok(())
    }

    /// Drains collected Phase-2 batch commit samples (`(duration_ns, logical_items)`).
    #[cfg(feature = "test-support")]
    pub fn take_writer_batch_samples(&self) -> Result<Vec<(u64, u32)>, PortError> {
        Ok(self.inner.writer()?.batch_telemetry().take_samples())
    }

    /// Waits until at least one queued command inside `WriteBatchActor` is actively
    /// blocked waiting on an exclusive writer safe point.
    #[cfg(feature = "test-support")]
    pub async fn wait_for_writer_safe_point_block_for_test(&self) -> Result<(), PortError> {
        let faults = Arc::clone(&self.inner.writer()?.faults);
        loop {
            let notified = faults.safe_point_blocked_notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if faults.safe_point_blocked_waiters.load(Ordering::Acquire) > 0 {
                return Ok(());
            }
            notified.await;
        }
    }
}

fn entry_logical_len(entry: &QueuedWriteEntry) -> usize {
    match entry {
        QueuedWriteEntry::Single { .. }
        | QueuedWriteEntry::RoomWal { .. }
        | QueuedWriteEntry::Standalone(_) => 1,
        QueuedWriteEntry::Group { intents, .. } => intents.len().max(1),
    }
}

fn reject_queued_entry(entry: QueuedWriteEntry, err: PortError) {
    match entry {
        QueuedWriteEntry::Single { reply_tx, .. } | QueuedWriteEntry::RoomWal { reply_tx, .. } => {
            let _ = reply_tx.send(Err(err));
        }
        QueuedWriteEntry::Group { reply_tx, .. } => {
            let _ = reply_tx.send(Err(err));
        }
        QueuedWriteEntry::Standalone(standalone) => {
            let _ = standalone.reply_tx.send(Err(err));
        }
    }
}

fn compute_pipelined_batch_target(active_ops: usize, max_items: usize) -> usize {
    active_ops.clamp(1, max_items)
}

fn is_isolated(entry: &QueuedWriteEntry) -> bool {
    if let QueuedWriteEntry::Single { intent, .. } = entry {
        return intent.archive_admission().is_some();
    }
    matches!(
        entry,
        QueuedWriteEntry::Standalone(_)
            | QueuedWriteEntry::Group {
                mode: GroupMode::Isolated | GroupMode::ArchiveClaim(_),
                ..
            }
    )
}

#[allow(clippy::too_many_arguments)]
async fn run_batch_worker_loop(
    inner_weak: std::sync::Weak<CanonicalInner>,
    mut rx: mpsc::Receiver<QueuedWriteEntry>,
    cfg: WriterConfig,
    commit_gate: Arc<RwLock<()>>,
    faults: FaultHandle,
    #[cfg_attr(not(feature = "test-support"), allow(unused_variables))]
    batch_telemetry: TelemetryHandle,
    tracker: Arc<ActiveWriteOpTracker>,
    pg_space: Option<(SpaceId, std::sync::Weak<PgSpaces>)>,
) {
    let max_items = cfg.max_batch_items.max(1);
    let flush_window = cfg.batch_flush_window;
    let mut pending: Option<QueuedWriteEntry> = None;

    loop {
        let next = if let Some(entry) = pending.take() {
            Some(entry)
        } else if let Some((id, registry)) = &pg_space {
            match tokio::time::timeout(Duration::from_millis(50), rx.recv()).await {
                Ok(entry) => entry,
                Err(_) => {
                    let Some(spaces) = registry.upgrade() else {
                        break;
                    };
                    let mut map = spaces.lock().expect("pg spaces");
                    // Admission clones the sender under this mutex. No sender or pending item
                    // may be stranded by retiring the worker.
                    if let Some(state) = map.get_mut(id)
                        && rx.is_empty()
                        && state
                            .queue
                            .as_ref()
                            .is_some_and(|q| q.tx.strong_count() == 1)
                    {
                        state.queue.take();
                        if state.tracker.active_ops.load(Ordering::Acquire) == 0 {
                            map.remove(id);
                        }
                        break;
                    }
                    continue;
                }
            }
        } else {
            rx.recv().await
        };
        let Some(first) = next else {
            break;
        };

        if let QueuedWriteEntry::Standalone(standalone) = first {
            let Some(inner) = inner_weak.upgrade() else {
                reject_queued_entry(
                    QueuedWriteEntry::Standalone(standalone),
                    unavailable_retryable(
                        "canonical_runtime_dropped",
                        "canonical runtime dropped before standalone execution",
                        Duration::from_millis(100),
                    ),
                );
                break;
            };
            if !standalone.commit_permission.load(Ordering::Acquire) {
                let _ = standalone.reply_tx.send(Err(cancelled_not_committed(
                    "standalone_write_revoked",
                    "caller left before SQL execution",
                )));
                continue;
            }
            let _commit_read_guard = match commit_gate.try_read() {
                Ok(g) => Some(g),
                Err(_) => {
                    let _waiting = inner.yield_pg_writer();
                    #[cfg(feature = "test-support")]
                    struct SafePointBlockGuard<'a>(&'a WriterFaultState);
                    #[cfg(feature = "test-support")]
                    impl Drop for SafePointBlockGuard<'_> {
                        fn drop(&mut self) {
                            self.0
                                .safe_point_blocked_waiters
                                .fetch_sub(1, Ordering::AcqRel);
                        }
                    }
                    #[cfg(feature = "test-support")]
                    let _block_guard = {
                        faults
                            .safe_point_blocked_waiters
                            .fetch_add(1, Ordering::AcqRel);
                        faults.safe_point_blocked_notify.notify_waiters();
                        SafePointBlockGuard(&faults)
                    };
                    let cancel_notified = standalone.cancel_notify.notified();
                    tokio::pin!(cancel_notified);
                    cancel_notified.as_mut().enable();
                    if !standalone.commit_permission.load(Ordering::Acquire) {
                        None
                    } else {
                        tokio::select! {
                            biased;
                            _ = cancel_notified => None,
                            g = commit_gate.read() => Some(g),
                        }
                    }
                }
            };
            let Some(_commit_read_guard) = _commit_read_guard else {
                let _ = standalone.reply_tx.send(Err(cancelled_not_committed(
                    "standalone_write_revoked",
                    "caller left before SQL execution",
                )));
                continue;
            };
            flush_standalone_entry(&inner, *standalone, &faults).await;
            drop(_commit_read_guard);
            if pending.is_none() && rx.is_empty() {
                tokio::task::yield_now().await;
            }
            continue;
        }

        let mut item_count = entry_logical_len(&first);
        let mut batch = Vec::with_capacity(max_items.min(64));
        // An archive commit can abort its whole transaction at the lease
        // fence. Keep it separate from ordinary writes in both directions.
        let isolated = is_isolated(&first);
        batch.push(first);

        let initial_target = if isolated {
            item_count
        } else {
            compute_pipelined_batch_target(tracker.active_ops.load(Ordering::Acquire), max_items)
        };

        // Drain up to `initial_target` so high-concurrency writer cohorts naturally split into
        // two double-buffered platoons (zero idle gap between Phase 2 and Phase 1!).
        while item_count < initial_target {
            match rx.try_recv() {
                Ok(entry) if is_isolated(&entry) => {
                    pending = Some(entry);
                    break;
                }
                Ok(entry) => {
                    item_count += entry_logical_len(&entry);
                    batch.push(entry);
                }
                Err(_) => break,
            }
        }

        if pending.is_none() && item_count < initial_target && !flush_window.is_zero() {
            let deadline =
                crate::runtime::deadline_after(tokio::time::Instant::now(), flush_window);
            while pending.is_none() && item_count < max_items {
                let notified = tracker.notify.notified();
                tokio::pin!(notified);
                notified.as_mut().enable();

                let active_target = compute_pipelined_batch_target(
                    tracker.active_ops.load(Ordering::Acquire),
                    max_items,
                );
                while item_count < active_target {
                    match rx.try_recv() {
                        Ok(entry) if is_isolated(&entry) => {
                            pending = Some(entry);
                            break;
                        }
                        Ok(entry) => {
                            item_count += entry_logical_len(&entry);
                            batch.push(entry);
                        }
                        Err(_) => break,
                    }
                }
                if pending.is_some() || item_count >= active_target {
                    break;
                }

                tokio::select! {
                    biased;
                    maybe_entry = rx.recv() => {
                        match maybe_entry {
                            Some(entry) if is_isolated(&entry) => {
                                pending = Some(entry);
                                break;
                            }
                            Some(entry) => {
                                item_count += entry_logical_len(&entry);
                                batch.push(entry);
                            }
                            None => break,
                        }
                    }
                    _ = notified => {}
                    _ = tokio::time::sleep_until(deadline) => break,
                }
            }
        }

        let Some(inner) = inner_weak.upgrade() else {
            for entry in batch {
                reject_queued_entry(
                    entry,
                    unavailable_retryable(
                        "canonical_runtime_dropped",
                        "canonical runtime dropped before batch execution",
                        Duration::from_millis(100),
                    ),
                );
            }
            if let Some(entry) = pending.take() {
                reject_queued_entry(
                    entry,
                    unavailable_retryable(
                        "canonical_runtime_dropped",
                        "canonical runtime dropped before batch execution",
                        Duration::from_millis(100),
                    ),
                );
            }
            break;
        };

        // Respect safe-point pauses (WAL reset / paired backup) cleanly between batches!
        let _commit_read_guard = match commit_gate.try_read() {
            Ok(g) => g,
            Err(_) => {
                let _waiting = inner.yield_pg_writer();
                #[cfg(feature = "test-support")]
                struct BatchSafePointBlockGuard<'a>(&'a WriterFaultState);
                #[cfg(feature = "test-support")]
                impl Drop for BatchSafePointBlockGuard<'_> {
                    fn drop(&mut self) {
                        self.0
                            .safe_point_blocked_waiters
                            .fetch_sub(1, Ordering::AcqRel);
                    }
                }
                #[cfg(feature = "test-support")]
                let _block_guard = {
                    faults
                        .safe_point_blocked_waiters
                        .fetch_add(1, Ordering::AcqRel);
                    faults.safe_point_blocked_notify.notify_waiters();
                    BatchSafePointBlockGuard(&faults)
                };
                commit_gate.read().await
            }
        };
        #[cfg(feature = "test-support")]
        let phase2_start = batch_telemetry
            .enabled
            .load(Ordering::Relaxed)
            .then(std::time::Instant::now);
        #[cfg(feature = "test-support")]
        let logical_items_u32 = u32::try_from(item_count).unwrap_or(u32::MAX);
        tracker.in_phase2_items.store(item_count, Ordering::Release);
        tracker.phase1_drained_notify.notify_waiters();
        flush_single_batch(&inner, batch, cfg, &faults).await;
        tracker.in_phase2_items.store(0, Ordering::Release);
        #[cfg(feature = "test-support")]
        if let Some(t0) = phase2_start {
            let dur_ns = u64::try_from(t0.elapsed().as_nanos()).unwrap_or(u64::MAX);
            batch_telemetry.record(dur_ns, logical_items_u32);
        }
        drop(_commit_read_guard);
        if pending.is_none() && rx.is_empty() {
            tokio::task::yield_now().await;
        }
    }
}

async fn flush_standalone_entry(
    inner: &Arc<CanonicalInner>,
    entry: StandaloneWrite,
    #[cfg_attr(not(feature = "test-support"), allow(unused_variables))] faults: &WriterFaultState,
) {
    let store = crate::CanonicalStore {
        inner: Arc::clone(inner),
    };
    let StandaloneWrite {
        visible_space,
        timing,
        registration,
        before_commit,
        commit_permission,
        cancel_notify,
        reservation,
        op,
        after_commit,
        reply_tx,
    } = entry;

    let check_timing = || -> Result<(), PortError> {
        if let Some((budget, deadline)) = &timing {
            deadline.remaining(budget)?;
        }
        Ok(())
    };
    if let Err(err) = check_timing() {
        let _ = reply_tx.send(Err(err));
        return;
    }
    if !commit_permission.load(Ordering::Acquire) {
        let _ = reply_tx.send(Err(cancelled_not_committed(
            "standalone_write_revoked",
            "caller left before SQL execution",
        )));
        return;
    }

    let mut visibility = if let Some(vs) = visible_space {
        match inner.live_visibility.try_for_write(vec![vs.clone()]) {
            Some(v) => Some(v),
            None => {
                let _waiting = inner.yield_pg_writer();
                let cancel_notified = cancel_notify.notified();
                tokio::pin!(cancel_notified);
                cancel_notified.as_mut().enable();
                if !commit_permission.load(Ordering::Acquire) {
                    let _ = reply_tx.send(Err(cancelled_not_committed(
                        "standalone_write_revoked",
                        "caller left before visibility lock",
                    )));
                    return;
                }
                tokio::select! {
                    biased;
                    _ = cancel_notified => {
                        let _ = reply_tx.send(Err(cancelled_not_committed(
                            "standalone_write_revoked",
                            "caller left before visibility lock",
                        )));
                        return;
                    }
                    v = inner.live_visibility.for_write(vec![vs]) => Some(v),
                }
            }
        }
    } else {
        None
    };

    enum StandaloneSqlOutcome {
        Committed(BoxedAny),
        AbortedBeforeCommit(PortError),
        CommitFailed { error: PortError, value: BoxedAny },
    }

    let check_guard = || -> Result<(), PortError> {
        if let Some(guard) = &registration {
            guard.check()?;
        }
        Ok(())
    };
    let check_before_commit = || {
        check_guard()?;
        if let Some(check) = &before_commit {
            check()?;
        }
        Ok(())
    };
    let mut clean_pg_connection = None;

    let sql_outcome = match &inner.sql {
        SqlDriverState::Sqlite { writer, .. } => {
            let mut guard = {
                let cancel_notified = cancel_notify.notified();
                tokio::pin!(cancel_notified);
                cancel_notified.as_mut().enable();
                if !commit_permission.load(Ordering::Acquire) {
                    None
                } else {
                    tokio::select! {
                        biased;
                        () = cancel_notified => None,
                        g = writer.lock() => Some(g),
                    }
                }
            };
            match guard.as_deref_mut() {
                None => StandaloneSqlOutcome::AbortedBeforeCommit(cancelled_not_committed(
                    "standalone_write_revoked",
                    "caller left before SQL execution",
                )),
                Some(None) => StandaloneSqlOutcome::AbortedBeforeCommit(unavailable_retryable(
                    "sqlite_writer_closed",
                    "SQLite writer connection closed",
                    Duration::from_millis(100),
                )),
                Some(Some(conn)) => {
                    if let Err(err) = inner.drain_pending_sqlite_commit_if_needed(conn).await {
                        StandaloneSqlOutcome::AbortedBeforeCommit(err)
                    } else if let Err(err) = check_timing().and_then(|()| check_guard()) {
                        StandaloneSqlOutcome::AbortedBeforeCommit(err)
                    } else if !commit_permission.load(Ordering::Acquire) {
                        StandaloneSqlOutcome::AbortedBeforeCommit(cancelled_not_committed(
                            "standalone_write_revoked",
                            "caller left before SQL execution",
                        ))
                    } else {
                        let mut backend = BackendConn::Sqlite(conn);
                        match WriteTransaction::begin(&mut backend).await {
                            Err(err) => StandaloneSqlOutcome::AbortedBeforeCommit(err),
                            Ok(mut transaction) => {
                                let op_res =
                                    op(&mut transaction.conn(), registration.clone()).await;
                                match op_res {
                                    Err(err) => {
                                        transaction.rollback().await;
                                        StandaloneSqlOutcome::AbortedBeforeCommit(err)
                                    }
                                    Ok(value) => {
                                        #[cfg(feature = "test-support")]
                                        maybe_pause_active_sql(faults, registration.as_ref()).await;
                                        let pre_commit = check_timing()
                                            .and_then(|()| check_before_commit())
                                            .and_then(|()| {
                                                if commit_permission.swap(false, Ordering::AcqRel) {
                                                    Ok(())
                                                } else {
                                                    Err(cancelled_not_committed(
                                                        "standalone_write_revoked",
                                                        "caller left before commit",
                                                    ))
                                                }
                                            });
                                        if let Err(err) = pre_commit {
                                            transaction.rollback().await;
                                            StandaloneSqlOutcome::AbortedBeforeCommit(err)
                                        } else {
                                            if let Some(v) = visibility.as_mut() {
                                                v.committing();
                                            }
                                            let commit_seq =
                                                crate::runtime::SqliteCommitSeqGuard::begin(inner);
                                            let commit_res = transaction.commit().await;
                                            commit_seq.finish();
                                            match commit_res {
                                                Ok(()) => {
                                                    if let Some(wal) = inner.wal_coord.get() {
                                                        wal.note_writer_commit();
                                                    }
                                                    StandaloneSqlOutcome::Committed(value)
                                                }
                                                Err(error) => StandaloneSqlOutcome::CommitFailed {
                                                    error,
                                                    value,
                                                },
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
        SqlDriverState::Postgres { pool, .. } => {
            let conn_res = match pool.take_idle_writer() {
                Some(c) => Ok(Some(c)),
                None => {
                    let cancel_notified = cancel_notify.notified();
                    tokio::pin!(cancel_notified);
                    cancel_notified.as_mut().enable();
                    if !commit_permission.load(Ordering::Acquire) {
                        Ok(None)
                    } else {
                        tokio::select! {
                            biased;
                            () = cancel_notified => Ok(None),
                            res = pool.acquire() => res.map(Some),
                        }
                    }
                }
            };
            match conn_res {
                Err(err) => StandaloneSqlOutcome::AbortedBeforeCommit(unavailable_retryable(
                    "pg_acquire_standalone_conn",
                    err.to_string(),
                    Duration::from_millis(50),
                )),
                Ok(None) => StandaloneSqlOutcome::AbortedBeforeCommit(cancelled_not_committed(
                    "standalone_write_revoked",
                    "caller left before SQL execution",
                )),
                Ok(Some(mut pooled)) => {
                    if let Err(err) = check_timing().and_then(|()| check_guard()) {
                        clean_pg_connection = Some(pooled);
                        StandaloneSqlOutcome::AbortedBeforeCommit(err)
                    } else if !commit_permission.load(Ordering::Acquire) {
                        clean_pg_connection = Some(pooled);
                        StandaloneSqlOutcome::AbortedBeforeCommit(cancelled_not_committed(
                            "standalone_write_revoked",
                            "caller left before SQL execution",
                        ))
                    } else {
                        let (outcome, conn_clean) = {
                            let mut lease = PgTransactionLease::new(&mut pooled);
                            let (outcome, conn_clean) = {
                                let mut backend = BackendConn::Postgres(lease.conn());
                                let begin_res = {
                                    let cancel_notified = cancel_notify.notified();
                                    tokio::pin!(cancel_notified);
                                    cancel_notified.as_mut().enable();
                                    if !commit_permission.load(Ordering::Acquire) {
                                        Err(cancelled_not_committed(
                                            "standalone_write_revoked",
                                            "caller left before SQL begin",
                                        ))
                                    } else {
                                        tokio::select! {
                                            biased;
                                            () = cancel_notified => Err(cancelled_not_committed(
                                                "standalone_write_revoked",
                                                "caller left before SQL begin",
                                            )),
                                            res = WriteTransaction::begin(&mut backend) => res,
                                        }
                                    }
                                };
                                match begin_res {
                                    Err(err) => {
                                        (StandaloneSqlOutcome::AbortedBeforeCommit(err), false)
                                    }
                                    Ok(mut transaction) => {
                                        let mut op_aborted = false;
                                        let op_res = {
                                            let mut tx_conn = transaction.conn();
                                            let mut op_fut =
                                                Box::pin(op(&mut tx_conn, registration.clone()));
                                            loop {
                                                if !commit_permission.load(Ordering::Acquire) {
                                                    op_aborted = true;
                                                    break Err(cancelled_not_committed(
                                                        "standalone_write_revoked",
                                                        "caller left before SQL commit",
                                                    ));
                                                }
                                                let cancel_notified = cancel_notify.notified();
                                                tokio::pin!(cancel_notified);
                                                cancel_notified.as_mut().enable();
                                                if !commit_permission.load(Ordering::Acquire) {
                                                    continue;
                                                }
                                                tokio::select! {
                                                    biased;
                                                    res = &mut op_fut => break res,
                                                    _ = cancel_notified => {
                                                        op_aborted = true;
                                                        break Err(cancelled_not_committed(
                                                            "standalone_write_revoked",
                                                            "caller left before SQL commit",
                                                        ));
                                                    }
                                                }
                                            }
                                        };
                                        match op_res {
                                            Err(err) => {
                                                let clean =
                                                    !op_aborted && transaction.rollback().await;
                                                (
                                                    StandaloneSqlOutcome::AbortedBeforeCommit(err),
                                                    clean,
                                                )
                                            }
                                            Ok(value) => {
                                                #[cfg(feature = "test-support")]
                                                maybe_pause_active_sql(
                                                    faults,
                                                    registration.as_ref(),
                                                )
                                                .await;
                                                let pre_commit = check_timing()
                                                    .and_then(|()| check_before_commit())
                                                    .and_then(|()| {
                                                        if commit_permission
                                                            .swap(false, Ordering::AcqRel)
                                                        {
                                                            Ok(())
                                                        } else {
                                                            Err(cancelled_not_committed(
                                                                "standalone_write_revoked",
                                                                "caller left before commit",
                                                            ))
                                                        }
                                                    });
                                                if let Err(err) = pre_commit {
                                                    let clean = transaction.rollback().await;
                                                    (
                                                        StandaloneSqlOutcome::AbortedBeforeCommit(
                                                            err,
                                                        ),
                                                        clean,
                                                    )
                                                } else {
                                                    if let Some(v) = visibility.as_mut() {
                                                        v.committing();
                                                    }
                                                    match transaction.commit().await {
                                                        Ok(()) => (
                                                            StandaloneSqlOutcome::Committed(value),
                                                            true,
                                                        ),
                                                        Err(error) => (
                                                            StandaloneSqlOutcome::CommitFailed {
                                                                error,
                                                                value,
                                                            },
                                                            false,
                                                        ),
                                                    }
                                                }
                                            }
                                        }
                                    }
                                }
                            };
                            if conn_clean {
                                lease.complete();
                            }
                            (outcome, conn_clean)
                        };
                        if conn_clean {
                            clean_pg_connection = Some(pooled);
                        }
                        outcome
                    }
                }
            }
        }
    };

    match sql_outcome {
        StandaloneSqlOutcome::AbortedBeforeCommit(err) => {
            if let Some(v) = visibility {
                v.aborted();
            }
            if let Some(connection) = clean_pg_connection
                && let SqlDriverState::Postgres { pool, .. } = &inner.sql
            {
                pool.park_writer(connection);
            }
            drop(reservation);
            let _ = reply_tx.send(Err(err));
        }
        StandaloneSqlOutcome::CommitFailed { error, value } => {
            drop(value);
            if let Some(v) = visibility {
                v.invalidate();
            }
            drop(reservation);
            let _ = reply_tx.send(Err(unknown_commit_non_idempotent(
                "standalone_commit_outcome",
                error.to_string(),
            )));
        }
        StandaloneSqlOutcome::Committed(value) => {
            #[cfg(feature = "test-support")]
            if visibility.is_some() && store.has_pending_visibility_commit_pause_for_test() {
                drop(clean_pg_connection.take());
                store.pause_after_visibility_commit_for_test().await;
            }
            if let Some(v) = visibility {
                if v.needs_storage_read(&[]) {
                    drop(clean_pg_connection.take());
                }
                v.published(&store, &[]).await;
            }
            if let Some(connection) = clean_pg_connection
                && let SqlDriverState::Postgres { pool, .. } = &inner.sql
            {
                pool.park_writer(connection);
            }
            #[cfg(feature = "test-support")]
            if faults
                .drop_auxiliary_commit_response_once
                .swap(false, Ordering::AcqRel)
            {
                let _ = reply_tx.send(Err(unknown_commit_non_idempotent(
                    "standalone_commit_ack",
                    "injected loss after SQL commit",
                )));
                return;
            }
            let final_res = after_commit(value);
            drop(reservation);
            let _ = reply_tx.send(final_res);
        }
    }
}

#[derive(Clone, Debug)]
pub(crate) enum SpaceBatchEntry {
    Missing,
    Loaded {
        record: Box<SpaceRecord>,
        persisted_initial_seq: SpaceSeq,
        effective_cut: SpaceSeq,
        max_purge_seq: Option<SpaceSeq>,
        targets: crate::changes::CommittedTargetAcc,
        changes: crate::projection_fence::VisibilityChanges,
    },
}

pub(crate) enum ItemOutcomeSlot {
    Succeeded {
        response_bytes: Vec<u8>,
        has_idempotency: bool,
        replayed: bool,
        delivery_taint: Option<
            Box<(
                notarium_core::auth::EngineAuthContext,
                notarium_core::auth::PendingTaint,
            )>,
        >,
    },
    Failed(ItemFailure),
}

// Guard failures remain authoritative after the outer transaction rolls back.
pub(crate) enum ItemFailure {
    Guard(PortError),
    Command(PortError),
}

impl From<PortError> for ItemFailure {
    fn from(error: PortError) -> Self {
        Self::Command(error)
    }
}

impl From<DomainError> for ItemFailure {
    fn from(error: DomainError) -> Self {
        Self::Command(error.into())
    }
}

impl ItemFailure {
    fn into_error(self) -> PortError {
        match self {
            Self::Command(error) | Self::Guard(error) => error,
        }
    }
}

enum ReplyTarget {
    Single {
        reply_tx: oneshot::Sender<Result<RawWriteOutcome, PortError>>,
    },
    Group {
        space_id: SpaceId,
        count: usize,
        all_idempotent: bool,
        reply_tx: oneshot::Sender<BatchGroupReply>,
    },
}

async fn flush_single_batch(
    inner: &Arc<CanonicalInner>,
    mut batch: Vec<QueuedWriteEntry>,
    cfg: WriterConfig,
    faults: &WriterFaultState,
) {
    let store = crate::CanonicalStore {
        inner: Arc::clone(inner),
    };

    let mut visibility_spaces = Vec::with_capacity(batch.len());
    for entry in &batch {
        match entry {
            QueuedWriteEntry::Single { intent, .. } => {
                visibility_spaces.push(intent.prepared.scope.space_id.clone());
            }
            QueuedWriteEntry::RoomWal { intent, .. } => {
                visibility_spaces.push(intent.prepared.scope.space_id.clone());
            }
            QueuedWriteEntry::Group {
                space_id, intents, ..
            } => {
                visibility_spaces.push(space_id.clone());
                visibility_spaces
                    .extend(intents.iter().map(|intent| intent.scope.space_id.clone()));
            }
            QueuedWriteEntry::Standalone(_) => {
                unreachable!("standalone writes never coalesce into flush_single_batch")
            }
        }
    }
    let mut visibility = match inner
        .live_visibility
        .try_for_write(visibility_spaces.clone())
    {
        Some(v) => v,
        None => {
            let _waiting = inner.yield_pg_writer();
            inner.live_visibility.for_write(visibility_spaces).await
        }
    };

    let mut reserved_list = Vec::with_capacity(batch.len());
    let mut reply_targets = Vec::with_capacity(batch.len());
    let mut group_spaces = Vec::new();
    let mut claim = None;
    let mut intents: Vec<BatchWriteIntent> = Vec::with_capacity(batch.len());

    // Install purge fences before peer savepoints, preserving FIFO within both sets.
    batch.sort_by_key(
        |entry| !matches!(entry, QueuedWriteEntry::Single { intent, .. } if intent.is_purge),
    );

    // Mailbox admission can precede a local owner drain. This guard keeps the
    // execution-time lease check ordered with revocation through SQL commit.
    for entry in batch {
        match entry {
            QueuedWriteEntry::Single {
                intent,
                reservation,
                reply_tx,
            } => {
                if let Err(error) = inner.check_writer_epoch(
                    &intent.prepared.scope.space_id,
                    intent.prepared.active_epoch,
                ) {
                    let _ = reply_tx.send(Err(error));
                    continue;
                }
                reserved_list.push(reservation);
                reply_targets.push(ReplyTarget::Single { reply_tx });
                intents.push(intent);
            }
            QueuedWriteEntry::RoomWal {
                intent,
                reservation,
                reply_tx,
            } => {
                if let Some(expected) = intent.expected_epoch()
                    && let Err(error) =
                        inner.check_writer_epoch(&intent.prepared.scope.space_id, expected)
                {
                    let _ = reply_tx.send(Err(error));
                    continue;
                }
                reserved_list.push(reservation);
                reply_targets.push(ReplyTarget::Single { reply_tx });
                intents.push(intent);
            }
            QueuedWriteEntry::Group {
                space_id,
                intents: group_intents,
                reservation,
                reply_tx,
                mode,
            } => {
                if let GroupMode::ArchiveClaim(guard) = mode {
                    claim = Some(guard);
                }
                if let Err(error) = group_intents.iter().try_for_each(|intent| {
                    inner.check_writer_epoch(&intent.scope.space_id, intent.active_epoch)
                }) {
                    let _ = reply_tx.send(Err(error));
                    continue;
                }
                let count = group_intents.len();
                let all_idempotent = group_intents.iter().all(|it| it.idempotency.is_some());
                reserved_list.push(reservation);
                group_spaces.push(space_id.clone());
                reply_targets.push(ReplyTarget::Group {
                    space_id,
                    count,
                    all_idempotent,
                    reply_tx,
                });
                intents.extend(group_intents.into_iter().map(BatchWriteIntent::from));
            }
            QueuedWriteEntry::Standalone(_) => {
                unreachable!("standalone writes never coalesce into flush_single_batch")
            }
        }
    }

    if reply_targets.is_empty() {
        return;
    }
    let waiting = claim.as_deref().map(|claim| {
        let [ReplyTarget::Group { reply_tx, .. }] = reply_targets.as_slice() else {
            unreachable!("an archive claim runs alone")
        };
        (claim, reply_tx)
    });
    visibility.committing();
    let mut clean_pg_connection = None;
    let exec_result = match &inner.sql {
        SqlDriverState::Sqlite { writer, .. } => {
            let mut guard = writer.lock().await;
            match guard.as_mut() {
                Some(conn) => {
                    if let Err(err) = store
                        .inner
                        .drain_pending_sqlite_commit_if_needed(conn)
                        .await
                    {
                        BatchExecOutcome::AbortedBeforeCommit(err)
                    } else {
                        let mut backend = BackendConn::Sqlite(conn);
                        execute_batch_on_conn(
                            &store,
                            &mut backend,
                            intents,
                            &group_spaces,
                            waiting,
                            cfg,
                            faults,
                        )
                        .await
                    }
                }
                None => BatchExecOutcome::AbortedBeforeCommit(unavailable_retryable(
                    "sqlite_writer_closed",
                    "SQLite writer connection closed",
                    Duration::from_millis(100),
                )),
            }
        }
        SqlDriverState::Postgres { pool, .. } => {
            let conn_res = match pool.take_idle_writer() {
                Some(c) => Ok(c),
                None => pool.acquire().await,
            };
            match conn_res {
                Ok(mut pooled) => {
                    let mut lease = PgTransactionLease::new(&mut pooled);
                    let conn = lease.conn();
                    let mut backend = BackendConn::Postgres(conn);
                    let out = execute_batch_on_conn(
                        &store,
                        &mut backend,
                        intents,
                        &group_spaces,
                        waiting,
                        cfg,
                        faults,
                    )
                    .await;
                    if matches!(
                        out,
                        BatchExecOutcome::Committed { .. }
                            | BatchExecOutcome::RejectedSlots {
                                conn_clean: true,
                                ..
                            }
                            | BatchExecOutcome::CleanAbort(_)
                    ) {
                        lease.complete();
                        clean_pg_connection = Some(pooled);
                    }
                    out
                }
                Err(err) => BatchExecOutcome::AbortedBeforeCommit(unavailable_retryable(
                    "pg_acquire_batch_conn",
                    err.to_string(),
                    Duration::from_millis(50),
                )),
            }
        }
    };

    match &exec_result {
        BatchExecOutcome::Committed {
            visibility_windows, ..
        } => {
            #[cfg(feature = "test-support")]
            if store.has_pending_visibility_commit_pause_for_test() {
                drop(clean_pg_connection.take());
                store.pause_after_visibility_commit_for_test().await;
            }
            if visibility.needs_storage_read(visibility_windows) {
                // Release any retained writer socket before visibility refreshes
                // so concurrent per-Space workers cannot exhaust the PG pool.
                drop(clean_pg_connection.take());
            }
            visibility.published(&store, visibility_windows).await;
        }
        BatchExecOutcome::RejectedSlots { conn_clean, .. } => {
            if *conn_clean {
                visibility.aborted();
            } else {
                visibility.invalidate();
            }
        }
        BatchExecOutcome::AbortedBeforeCommit(_) | BatchExecOutcome::CleanAbort(_) => {
            visibility.aborted();
        }
        BatchExecOutcome::UnknownCommit { .. } => visibility.invalidate(),
    }
    drop(claim);
    drop(reserved_list);

    match exec_result {
        BatchExecOutcome::Committed {
            slots,
            space_effective_cuts,
            ..
        }
        | BatchExecOutcome::RejectedSlots {
            slots,
            space_effective_cuts,
            ..
        } => {
            if let Some(connection) = clean_pg_connection
                && let SqlDriverState::Postgres { pool, .. } = &inner.sql
            {
                pool.park_writer(connection);
            }
            let mut slot_iter = slots.into_iter();
            for target in reply_targets {
                match target {
                    ReplyTarget::Single { reply_tx } => {
                        if let Some(slot) = slot_iter.next() {
                            let res = match slot {
                                ItemOutcomeSlot::Succeeded {
                                    response_bytes,
                                    replayed,
                                    delivery_taint,
                                    ..
                                } => Ok(RawWriteOutcome {
                                    bytes: response_bytes,
                                    replayed,
                                    delivery_taint,
                                }),
                                ItemOutcomeSlot::Failed(failure) => Err(failure.into_error()),
                            };
                            let _ = reply_tx.send(res);
                        }
                    }
                    ReplyTarget::Group {
                        space_id,
                        count,
                        reply_tx,
                        ..
                    } => {
                        match space_effective_cuts.get(&space_id).copied() {
                            Some(cut) => {
                                let mut group_res = Vec::with_capacity(count);
                                for _ in 0..count {
                                    if let Some(slot) = slot_iter.next() {
                                        let res = match slot {
                                            ItemOutcomeSlot::Succeeded {
                                                response_bytes,
                                                replayed,
                                                delivery_taint,
                                                ..
                                            } => Ok(RawWriteOutcome {
                                                bytes: response_bytes,
                                                replayed,
                                                delivery_taint,
                                            }),
                                            ItemOutcomeSlot::Failed(failure) => {
                                                Err(failure.into_error())
                                            }
                                        };
                                        group_res.push(res);
                                    }
                                }
                                let _ = reply_tx.send(Ok((group_res, cut)));
                            }
                            None => {
                                // Space does not exist! Drain group slots and fail closed.
                                for _ in 0..count {
                                    let _ = slot_iter.next();
                                }
                                let _ = reply_tx.send(Err(DomainError::ResourceNotFound.into()));
                            }
                        }
                    }
                }
            }
        }
        BatchExecOutcome::UnknownCommit {
            slots, diag_reason, ..
        } => {
            let mut slot_iter = slots.into_iter();
            let mut prior_success = false;
            for target in reply_targets {
                match target {
                    ReplyTarget::Single { reply_tx } => {
                        if let Some(slot) = slot_iter.next() {
                            let res = match slot {
                                ItemOutcomeSlot::Succeeded {
                                    has_idempotency, ..
                                } => {
                                    prior_success = true;
                                    if has_idempotency {
                                        Err(unknown_commit_outcome(
                                            "batch_commit_unknown",
                                            &diag_reason,
                                        ))
                                    } else {
                                        Err(unknown_commit_non_idempotent(
                                            "batch_commit_unknown_non_idemp",
                                            &diag_reason,
                                        ))
                                    }
                                }
                                // The failed savepoint had no effect, but its
                                // error could describe an uncommitted peer.
                                ItemOutcomeSlot::Failed(ItemFailure::Command(_))
                                    if prior_success =>
                                {
                                    Err(unavailable_retryable(
                                        "batch_commit_unknown_peer",
                                        &diag_reason,
                                        Duration::from_millis(25),
                                    ))
                                }
                                ItemOutcomeSlot::Failed(failure) => Err(failure.into_error()),
                            };
                            let _ = reply_tx.send(res);
                        }
                    }
                    ReplyTarget::Group {
                        count,
                        all_idempotent,
                        reply_tx,
                        ..
                    } => {
                        let mut any_succeeded = false;
                        for _ in 0..count {
                            if let Some(ItemOutcomeSlot::Succeeded { .. }) = slot_iter.next() {
                                any_succeeded = true;
                            }
                        }
                        prior_success |= any_succeeded;
                        if !any_succeeded {
                            // Zero items succeeded in the group -> zero durable effects!
                            let _ = reply_tx.send(Err(unavailable_retryable(
                                "batch_commit_aborted_zero_group_effects",
                                &diag_reason,
                                Duration::from_millis(25),
                            )));
                        } else if all_idempotent {
                            let _ = reply_tx.send(Err(unknown_commit_outcome(
                                "batch_commit_unknown",
                                &diag_reason,
                            )));
                        } else {
                            let _ = reply_tx.send(Err(unknown_commit_non_idempotent(
                                "batch_commit_unknown_non_idemp",
                                &diag_reason,
                            )));
                        }
                    }
                }
            }
        }
        BatchExecOutcome::AbortedBeforeCommit(err) | BatchExecOutcome::CleanAbort(err) => {
            for target in reply_targets {
                match target {
                    ReplyTarget::Single { reply_tx } => {
                        let _ = reply_tx.send(Err(err.clone()));
                    }
                    ReplyTarget::Group { reply_tx, .. } => {
                        let _ = reply_tx.send(Err(err.clone()));
                    }
                }
            }
        }
    }
}

pub(crate) enum BatchExecOutcome {
    Committed {
        slots: Vec<ItemOutcomeSlot>,
        space_effective_cuts: BTreeMap<SpaceId, SpaceSeq>,
        visibility_windows: Vec<crate::projection_fence::VisibilityWindow>,
    },
    RejectedSlots {
        slots: Vec<ItemOutcomeSlot>,
        space_effective_cuts: BTreeMap<SpaceId, SpaceSeq>,
        conn_clean: bool,
    },
    UnknownCommit {
        slots: Vec<ItemOutcomeSlot>,
        diag_reason: String,
    },
    AbortedBeforeCommit(PortError),
    CleanAbort(PortError),
}

pub(crate) fn visibility_windows(
    _store: &crate::CanonicalStore,
    states: &BTreeMap<SpaceId, SpaceBatchEntry>,
) -> Vec<crate::projection_fence::VisibilityWindow> {
    states
        .values()
        .filter_map(|entry| match entry {
            SpaceBatchEntry::Loaded {
                record,
                persisted_initial_seq,
                effective_cut,
                max_purge_seq,
                changes,
                ..
            } => Some(crate::projection_fence::VisibilityWindow {
                scope: record.scope.clone(),
                active_epoch: record.active_epoch,
                max_purge_seq: *max_purge_seq,
                after: *persisted_initial_seq,
                through: *effective_cut,
                changes: if persisted_initial_seq < effective_cut {
                    changes.clone()
                } else {
                    crate::projection_fence::VisibilityChanges::default()
                },
            }),
            _ => None,
        })
        .collect()
}

async fn execute_batch_on_conn(
    store: &crate::CanonicalStore,
    tx: &mut BackendConn<'_>,
    intents: Vec<BatchWriteIntent>,
    group_spaces: &[SpaceId],
    claim: Option<(&ArchiveClaim, &oneshot::Sender<BatchGroupReply>)>,
    cfg: WriterConfig,
    faults: &WriterFaultState,
) -> BatchExecOutcome {
    if let Some((claim, reply)) = claim
        && let Err(error) = claim.check(reply)
    {
        return BatchExecOutcome::CleanAbort(error);
    }
    // The isolated command may have waited for a safe point or a connection.
    if let [intent] = intents.as_slice()
        && let Err(error) = check_admission(intent.archive_admission().map(Arc::as_ref))
    {
        return BatchExecOutcome::CleanAbort(error);
    }
    let is_sqlite = matches!(tx, BackendConn::Sqlite(_));
    let mut transaction = match WriteTransaction::begin(tx).await {
        Ok(transaction) => transaction,
        Err(err) => return BatchExecOutcome::AbortedBeforeCommit(err),
    };
    let tx = &mut transaction.conn();

    let mut space_states: BTreeMap<SpaceId, SpaceBatchEntry> = BTreeMap::new();
    let mut batch_dir_syncs = PendingDirSyncs::default();
    let mut after_commit = Vec::new();
    // Retain all StagedBlobTickets and runtime lock guards until AFTER outer COMMIT/ROLLBACK!
    let mut batch_retained_tickets: Vec<StagedBlobTicket> = Vec::new();
    let mut batch_retained_guards: Vec<Box<dyn Send>> = Vec::new();
    let mut before_commit: Vec<(usize, BeforeCommit)> = Vec::new();
    let mut archive_commits = Vec::new();
    let mut archive_admission = None;
    let mut batch_authority_guards: Vec<(usize, AuthorityGuard)> = Vec::new();
    let mut slots: Vec<ItemOutcomeSlot> = Vec::with_capacity(intents.len());

    let committed_at_ms = match now_unix_ms() {
        Ok(ms) => ms,
        Err(err) => {
            transaction.rollback().await;
            return BatchExecOutcome::AbortedBeforeCommit(err);
        }
    };
    let receipt_ttl_ms = i64::try_from(cfg.receipt_ttl.as_millis()).unwrap_or(86_400_000);
    let expires_at_ms = committed_at_ms.saturating_add(receipt_ttl_ms);

    for gspace in group_spaces {
        if !space_states.contains_key(gspace) {
            match lock_and_load_space_outer_tx(tx, gspace, claim.is_some()).await {
                Ok(Some(rec)) => {
                    let init_seq = rec.last_seq;
                    space_states.insert(
                        gspace.clone(),
                        SpaceBatchEntry::Loaded {
                            record: Box::new(rec),
                            persisted_initial_seq: init_seq,
                            effective_cut: init_seq,
                            max_purge_seq: None,
                            targets: crate::changes::CommittedTargetAcc::default(),
                            changes: crate::projection_fence::VisibilityChanges::default(),
                        },
                    );
                }
                Ok(None) if claim.is_some() && tx.is_postgres() => {
                    // SKIP LOCKED returns no row for either a busy or a missing Space.
                    let error = match crate::runtime::load_space_record(tx, gspace).await {
                        Ok(_) => DomainError::validation(ValidationReason::NotReady).into(),
                        Err(error) => error,
                    };
                    return if transaction.rollback().await {
                        BatchExecOutcome::CleanAbort(error)
                    } else {
                        BatchExecOutcome::AbortedBeforeCommit(error)
                    };
                }
                Ok(None) => {
                    space_states.insert(gspace.clone(), SpaceBatchEntry::Missing);
                }
                Err(err) => {
                    transaction.rollback().await;
                    return BatchExecOutcome::AbortedBeforeCommit(err);
                }
            }
        }
    }

    let wal_only = !intents.is_empty() && intents.iter().all(|it| it.room_wal.is_some());
    let use_savepoints = intents.len() > 1;

    for intent in intents {
        // Keep this registration through rollback too. Receipt replays skip
        // the domain closure that would normally install a commit guard.
        if let Some(admission) = intent.archive_admission() {
            if use_savepoints {
                transaction.rollback().await;
                return BatchExecOutcome::AbortedBeforeCommit(internal_not_committed(
                    "archive_admission",
                    "archive enqueue must be isolated",
                ));
            }
            archive_admission = Some(Arc::clone(admission));
        }
        let space_id = intent.prepared.scope.space_id.clone();

        // Lock Space row OUTSIDE item savepoint on first encounter in this batch so a rolled-back
        // item savepoint on PostgreSQL never drops the batch's `SELECT ... FOR UPDATE` row lock!
        if !space_states.contains_key(&space_id) {
            match lock_and_load_space_outer_tx(tx, &space_id, false).await {
                Ok(Some(rec)) => {
                    let init_seq = rec.last_seq;
                    space_states.insert(
                        space_id.clone(),
                        SpaceBatchEntry::Loaded {
                            record: Box::new(rec),
                            persisted_initial_seq: init_seq,
                            effective_cut: init_seq,
                            max_purge_seq: None,
                            targets: crate::changes::CommittedTargetAcc::default(),
                            changes: crate::projection_fence::VisibilityChanges::default(),
                        },
                    );
                }
                Ok(None) => {
                    space_states.insert(space_id.clone(), SpaceBatchEntry::Missing);
                }
                Err(err) => {
                    transaction.rollback().await;
                    return BatchExecOutcome::AbortedBeforeCommit(err);
                }
            }
        }

        if use_savepoints && let Err(err) = tx.savepoint().await {
            transaction.rollback().await;
            return BatchExecOutcome::AbortedBeforeCommit(err);
        }

        let has_idemp = intent.replay_safe();
        let item_res = execute_single_item_in_savepoint(
            tx,
            space_states.get(&space_id).expect("space entry populated"),
            intent,
            committed_at_ms,
            expires_at_ms,
            faults,
        )
        .await;

        match item_res {
            Ok(SingleItemSuccess {
                response_bytes,
                replayed,
                delivery_taint,
                new_effective_cut,
                item_purge_seq,
                committed_events,
                item_changes,
                dir_syncs,
                retained_tickets,
                retained_guards,
                before_commit: item_check,
                archive_commit,
                authority_guard,
                after_commit: item_after_commit,
            }) => {
                if use_savepoints && let Err(err) = tx.release_savepoint().await {
                    transaction.rollback().await;
                    return BatchExecOutcome::AbortedBeforeCommit(err);
                }
                if let Some(SpaceBatchEntry::Loaded {
                    effective_cut,
                    max_purge_seq,
                    targets,
                    changes,
                    ..
                }) = space_states.get_mut(&space_id)
                {
                    *effective_cut = new_effective_cut;
                    if let Some(pseq) = item_purge_seq {
                        *max_purge_seq = Some(max_purge_seq.map_or(pseq, |prev| prev.max(pseq)));
                    }
                    targets.record_events(&committed_events);
                    changes.merge(item_changes);
                }
                batch_dir_syncs.merge(&dir_syncs);
                batch_retained_tickets.extend(retained_tickets);
                batch_retained_guards.extend(retained_guards);
                archive_commits.extend(archive_commit);
                after_commit.extend(item_after_commit);
                let slot_idx = slots.len();
                if let Some(check) = item_check {
                    before_commit.push((slot_idx, check));
                }
                if let Some(guard) = authority_guard {
                    batch_authority_guards.push((slot_idx, guard));
                }
                slots.push(ItemOutcomeSlot::Succeeded {
                    response_bytes,
                    has_idempotency: has_idemp,
                    replayed,
                    delivery_taint,
                });
            }
            Err(item_err) => {
                if !use_savepoints {
                    let conn_clean = transaction.rollback().await;
                    let mut space_effective_cuts = BTreeMap::new();
                    for (sid, entry) in &space_states {
                        if let SpaceBatchEntry::Loaded { effective_cut, .. } = entry {
                            space_effective_cuts.insert(sid.clone(), *effective_cut);
                        }
                    }
                    return BatchExecOutcome::RejectedSlots {
                        slots: vec![ItemOutcomeSlot::Failed(item_err)],
                        space_effective_cuts,
                        conn_clean,
                    };
                }
                // Rollback ONLY this item's savepoint; virtual `effective_cut` stays unchanged!
                if let Err(rb_err) = tx.rollback_to_savepoint().await {
                    transaction.rollback().await;
                    return BatchExecOutcome::AbortedBeforeCommit(rb_err);
                }
                slots.push(ItemOutcomeSlot::Failed(item_err));
            }
        }
    }

    #[cfg(feature = "test-support")]
    if faults
        .rollback_commit_response_once
        .swap(false, Ordering::SeqCst)
    {
        transaction.rollback().await;
        return BatchExecOutcome::UnknownCommit {
            slots,
            diag_reason: "fault_injected_commit_rollback".to_owned(),
        };
    }
    // Optional test-only per-Space pre-commit delay (proves Space B progresses while Space A is slow,
    // and allows deterministic epoch takeover right before Space A's coalesced `spaces.last_seq` bump).
    #[cfg(feature = "test-support")]
    for space_id in space_states.keys() {
        faults.delay_before_commit(space_id).await;
    }

    // Coalesced per-Space `spaces.last_seq` bump checking `history_incarnation`, `active_epoch`, and `last_seq`.
    for entry in space_states.values() {
        if let SpaceBatchEntry::Loaded {
            record,
            persisted_initial_seq,
            effective_cut,
            changes,
            ..
        } = entry
            && *effective_cut > *persisted_initial_seq
        {
            let delta = effective_cut.get() - persisted_initial_seq.get();
            if let Err(bump_err) = bump_space_seq_exact_tx(
                tx,
                &record.scope,
                record.active_epoch,
                delta,
                *persisted_initial_seq,
                changes.erasures(),
            )
            .await
            {
                // Epoch fence or concurrent modification invalidated the Space batch: rollback ALL mutations!
                transaction.rollback().await;
                drop(batch_retained_tickets);
                drop(batch_retained_guards);
                return BatchExecOutcome::AbortedBeforeCommit(bump_err);
            }
        }
    }

    let mut committed_local_markers: Vec<(SpaceId, String)> = Vec::new();
    let mut seen_markers = std::collections::HashSet::new();
    for ticket in &batch_retained_tickets {
        if !ticket.is_local_reused()
            && ticket.codec == crate::blobs::BlobCodecTag::LocalZstdV1
            && seen_markers.insert((ticket.space_id.clone(), ticket.publication_id.clone()))
        {
            committed_local_markers.push((ticket.space_id.clone(), ticket.publication_id.clone()));
        }
    }
    // Wave A publishes without replacing existing files. Rollback owns only
    // the paths actually created by this batch, including deduplicated tickets.
    let newly_published_local = match store
        .publish_deferred_local_tickets_async(&batch_retained_tickets)
        .await
    {
        Ok((extra_dirs, published)) => {
            batch_dir_syncs.merge(&extra_dirs);
            published
        }
        Err(pub_err) => {
            transaction.rollback().await;
            drop(batch_retained_tickets);
            drop(batch_retained_guards);
            return BatchExecOutcome::AbortedBeforeCommit(pub_err);
        }
    };

    // Coalesced Wave B: local CAS directory fsync BEFORE SQL COMMIT!
    if let Err(sync_err) = store.flush_pending_local_dirs_async(&batch_dir_syncs).await {
        if transaction.rollback().await {
            store
                .unlink_uncommitted_local_publications_async(newly_published_local)
                .await;
        }
        drop(batch_retained_tickets);
        drop(batch_retained_guards);
        drop(batch_authority_guards);
        return BatchExecOutcome::AbortedBeforeCommit(sync_err);
    }

    #[cfg(feature = "test-support")]
    if let Some(admission) = &archive_admission {
        pause_active_sql(faults, admission.cancellation()).await;
    }
    let settlement = match &archive_admission {
        Some(admission) => admission.settle(tx).await,
        None => {
            crate::peers::archive_import::ArchiveCommitGuard::settle(tx, &archive_commits).await
        }
    };
    if let Err(err) = settlement {
        if transaction.rollback().await {
            store
                .unlink_uncommitted_local_publications_async(newly_published_local)
                .await;
        }
        return BatchExecOutcome::AbortedBeforeCommit(err);
    }

    // Re-check retained authority and item commit guards after the last SQL queries and CAS fsync.
    let mut rejected_slots = HashMap::new();
    for (slot_idx, guard) in &batch_authority_guards {
        if let Err(err) = guard.check() {
            rejected_slots.insert(*slot_idx, err);
        }
    }
    for (slot_idx, check) in before_commit {
        if !rejected_slots.contains_key(&slot_idx)
            && let Err(err) = check()
        {
            rejected_slots.insert(slot_idx, err);
        }
    }
    if !rejected_slots.is_empty() {
        let conn_clean = transaction.rollback().await;
        drop(after_commit);
        if conn_clean {
            store
                .unlink_uncommitted_local_publications_async(newly_published_local)
                .await;
        }
        drop(batch_retained_tickets);
        drop(batch_retained_guards);
        drop(batch_authority_guards);
        return rejected_batch_outcome(slots, rejected_slots, &space_states, conn_clean);
    }

    // An isolated claim has no staged publications. Unlike an admitted
    // content mutation, it is useful only while the worker is still waiting.
    if let Some((claim, reply)) = claim
        && let Err(error) = claim.check(reply)
    {
        return if transaction.rollback().await {
            BatchExecOutcome::CleanAbort(error)
        } else {
            BatchExecOutcome::AbortedBeforeCommit(error)
        };
    }

    // Commit outer SQL transaction bracketed by SQLite's seqlock commit
    // generation (even->odd before COMMIT, odd->even strictly after COMMIT and
    // BEFORE releasing fence guards or publishing broadcasts) so linearizable
    // generation caches never observe pre-commit authorization.
    let commit_seq = is_sqlite.then(|| {
        if wal_only {
            crate::runtime::SqliteCommitSeqGuard::begin_wal_only(&store.inner)
        } else {
            crate::runtime::SqliteCommitSeqGuard::begin(&store.inner)
        }
    });
    let commit_res = transaction.commit().await;
    if let Some(seq) = commit_seq {
        seq.finish();
    }
    match commit_res {
        Ok(()) => {
            if store.uses_s3_blobs() {
                for ticket in &batch_retained_tickets {
                    ticket.confirm_publication();
                }
            }
            store
                .clear_local_inflight_markers_async(committed_local_markers)
                .await;
            #[cfg(feature = "test-support")]
            if !archive_commits.is_empty() {
                let gate = faults.archive_ack.lock().await.clone();
                if let Some(gate) = gate {
                    gate.after_batch(archive_commits.len()).await;
                }
            }
            for action in after_commit {
                action.settle(true);
            }
            if let Some(wal) = store.inner.wal_coord.get() {
                wal.note_writer_commit();
            }
            drop(batch_retained_tickets);
            drop(batch_retained_guards);
            drop(batch_authority_guards);
            let mut space_effective_cuts = BTreeMap::new();
            // Publish broadcast hints strictly AFTER confirmed SQL durability!
            for (sid, entry) in &space_states {
                if let SpaceBatchEntry::Loaded {
                    record,
                    persisted_initial_seq,
                    effective_cut,
                    max_purge_seq,
                    targets,
                    ..
                } = entry
                {
                    space_effective_cuts.insert(sid.clone(), *effective_cut);
                    if *effective_cut > *persisted_initial_seq {
                        if let Some(pseq) = max_purge_seq {
                            store.inner.broadcast_hub.publish(
                                crate::changes::BroadcastSignal::Purged {
                                    scope: record.scope.clone(),
                                    purged_through_seq: *pseq,
                                    current_safe_cut: *effective_cut,
                                },
                            );
                        }
                        store.inner.broadcast_hub.publish(
                            crate::changes::BroadcastSignal::Committed {
                                scope: record.scope.clone(),
                                new_last_seq: *effective_cut,
                                targets: targets.to_targets(),
                            },
                        );
                    }
                }
            }
            #[cfg(feature = "test-support")]
            if faults
                .drop_commit_response_once
                .swap(false, Ordering::SeqCst)
            {
                return BatchExecOutcome::UnknownCommit {
                    slots,
                    diag_reason: "fault_injected_commit_response_loss".to_owned(),
                };
            }
            BatchExecOutcome::Committed {
                slots,
                space_effective_cuts,
                visibility_windows: visibility_windows(store, &space_states),
            }
        }
        Err(commit_err) => {
            for action in after_commit {
                action.settle(false);
            }
            drop(batch_retained_tickets);
            drop(batch_retained_guards);
            drop(batch_authority_guards);
            BatchExecOutcome::UnknownCommit {
                slots,
                diag_reason: format!("{commit_err:?}"),
            }
        }
    }
}

fn rejected_batch_outcome(
    mut slots: Vec<ItemOutcomeSlot>,
    mut rejected_slots: HashMap<usize, PortError>,
    space_states: &BTreeMap<SpaceId, SpaceBatchEntry>,
    conn_clean: bool,
) -> BatchExecOutcome {
    // Even a failed peer may have seen a revision discarded by the outer rollback.
    for (idx, slot) in slots.iter_mut().enumerate() {
        if let Some(err) = rejected_slots.remove(&idx) {
            *slot = ItemOutcomeSlot::Failed(ItemFailure::Guard(err));
        } else if !matches!(slot, ItemOutcomeSlot::Failed(ItemFailure::Guard(_))) {
            *slot = ItemOutcomeSlot::Failed(ItemFailure::Command(unavailable_retryable(
                "batch_aborted_peer_rejected",
                "coalesced batch rolled back before commit because a peer slot failed a commit check",
                Duration::from_millis(5),
            )));
        }
    }
    let mut space_effective_cuts = BTreeMap::new();
    for (sid, entry) in space_states {
        if let SpaceBatchEntry::Loaded {
            persisted_initial_seq,
            ..
        } = entry
        {
            space_effective_cuts.insert(sid.clone(), *persisted_initial_seq);
        }
    }
    BatchExecOutcome::RejectedSlots {
        slots,
        space_effective_cuts,
        conn_clean,
    }
}

struct SingleItemSuccess {
    before_commit: Option<BeforeCommit>,
    response_bytes: Vec<u8>,
    replayed: bool,
    delivery_taint: Option<
        Box<(
            notarium_core::auth::EngineAuthContext,
            notarium_core::auth::PendingTaint,
        )>,
    >,
    new_effective_cut: SpaceSeq,
    item_purge_seq: Option<SpaceSeq>,
    committed_events: Vec<BatchEventDraft>,
    item_changes: crate::projection_fence::VisibilityChanges,
    dir_syncs: PendingDirSyncs,
    retained_tickets: Vec<StagedBlobTicket>,
    retained_guards: Vec<Box<dyn Send>>,
    archive_commit: Option<crate::peers::archive_import::ArchiveCommitGuard>,
    authority_guard: Option<AuthorityGuard>,
    after_commit: Vec<CommitAction>,
}

async fn execute_single_item_in_savepoint(
    tx: &mut BackendConn<'_>,
    space_entry: &SpaceBatchEntry,
    intent: BatchWriteIntent,
    committed_at_ms: i64,
    expires_at_ms: i64,
    #[cfg_attr(not(feature = "test-support"), allow(unused_variables))] faults: &WriterFaultState,
) -> Result<SingleItemSuccess, ItemFailure> {
    // Check again after taking the Space lock, including on receipt replay.
    check_admission(intent.archive_admission().map(Arc::as_ref))?;
    let (space_rec, current_effective_cut) = match space_entry {
        SpaceBatchEntry::Missing => return Err(DomainError::ResourceNotFound.into()),
        SpaceBatchEntry::Loaded {
            record,
            effective_cut,
            ..
        } => (record, *effective_cut),
    };

    // 1. HistoryIncarnation + LeaseEpoch authority check BEFORE receipt lookup and head CAS!
    let expected_active_epoch = intent.expected_epoch();
    let BatchWriteIntent {
        prepared: intent,
        room_wal,
        canonical_effect,
        ..
    } = intent;
    space_rec.scope.check(&intent.scope)?;
    if expected_active_epoch.is_some_and(|epoch| epoch != space_rec.active_epoch) {
        return Err(DomainError::validation(ValidationReason::InvalidAuthority).into());
    }
    let effective_epoch = space_rec.active_epoch;

    let item_guard = intent
        .idempotency
        .as_ref()
        .and_then(CommandIdentitySpec::canonical_effect)
        .or(canonical_effect.as_ref())
        .cloned();
    if let Some(guard) = &item_guard {
        guard.check().map_err(ItemFailure::Guard)?;
    }
    // 2. Idempotent command receipt lookup (`command_receipts`) with Phase 1 pre-lookup
    //    authority gate BEFORE purge fence and stale head CAS so idempotent retries of
    //    Purge / MintAndPurge replay their sanitized receipt while unauthorized callers
    //    never probe `command_receipts` or `revision_purge_fences`.
    if let Some(idemp) = &intent.idempotency
        && let Some(existing) =
            lookup_active_command_receipt_tx(tx, &intent.scope, idemp, true).await?
    {
        #[cfg(feature = "test-support")]
        maybe_pause_active_sql(faults, item_guard.as_ref()).await;
        if let Some(guard) = &item_guard
            && let Err(err) = guard.check()
        {
            existing.pending_taint.discard();
            return Err(ItemFailure::Guard(err));
        }
        return match existing.status.as_str() {
            "completed" => {
                // Deliver replay taint with the reply so it only mutates the
                // caller's live taint latch after the caller receives and
                // decodes the replay (never after a caller-side timeout).
                let delivery_taint = if existing.pending_taint.will_taint()
                    && let Some(auth) = idemp.authority_auth().cloned()
                {
                    Some(Box::new((auth, existing.pending_taint)))
                } else {
                    existing.pending_taint.discard();
                    None
                };
                Ok(SingleItemSuccess {
                    response_bytes: existing.response_blob,
                    replayed: true,
                    delivery_taint,
                    // Replay consumes ZERO new sequence numbers!
                    new_effective_cut: current_effective_cut,
                    item_purge_seq: None,
                    committed_events: Vec::new(),
                    dir_syncs: PendingDirSyncs::default(),
                    retained_tickets: Vec::new(),
                    retained_guards: Vec::new(),
                    before_commit: None,
                    archive_commit: None,
                    authority_guard: item_guard,
                    after_commit: Vec::new(),
                    item_changes: crate::projection_fence::VisibilityChanges::default(),
                })
            }
            _ => {
                existing.pending_taint.discard();
                Err(unavailable_retryable(
                    "command_receipt_pending",
                    "idempotent command is currently pending crash recovery",
                    Duration::from_millis(25),
                )
                .into())
            }
        };
    }

    // 3. Purge-fence gate (Phase 1 space-level write authorization already ran
    //    inside `lookup_active_command_receipt_tx` when `idempotency` is present).
    if are_any_notes_purge_fenced_tx(tx, &intent.scope.space_id, &intent.source_note_ids).await? {
        return Err(DomainError::ResourceNotFound.into());
    }

    // 4. Intra-batch semantic snapshot cut check against `current_effective_cut` (NOT stale pre-batch `last_seq`!).
    if let Some((expected_cut, mismatch_kind)) = intent.required_semantic_cut
        && expected_cut != current_effective_cut
    {
        return match mismatch_kind {
            SemanticCutMismatchKind::CursorStale => {
                Err(DomainError::validation(ValidationReason::CursorStale).into())
            }
            SemanticCutMismatchKind::CurrentHeadConflict => {
                Err(DomainError::validation(ValidationReason::CursorStale).into())
            }
        };
    }

    // 5. Execute item domain mutation inside savepoint!
    let mut item_ctx = ItemExecCtx {
        scope: intent.scope.clone(),
        space: space_rec.space.clone(),
        active_epoch: effective_epoch,
        root_folder_id: space_rec.root_folder_id.clone(),
        effective_cut_before: current_effective_cut,
        current_seq: current_effective_cut,
        allocated_count: 0,
        receipt_status: "completed",
        pending_dir_syncs: PendingDirSyncs::default(),
        retained_tickets: Vec::new(),
        retained_guards: Vec::new(),
        before_commit: None,
        archive_commit: None,
        after_commit: Vec::new(),
        delivery_taint: None,
    };

    let artifacts = (intent.execute)(tx, &mut item_ctx).await?;

    // A no-op idempotent command records only its durable receipt at the
    // current cut without allocating SpaceSeq values or emitting change events.
    if artifacts.receipt_only {
        let Some(idemp) = intent.idempotency.as_ref() else {
            return Err(ItemFailure::Command(internal_not_committed(
                "writer_noop_receipt_missing_idempotency",
                "receipt-only item requires command idempotency",
            )));
        };
        if room_wal.is_some()
            || !artifacts.command_id.is_empty()
            || item_ctx.allocated_count != 0
            || !artifacts.events.is_empty()
            || artifacts.change_payload.is_some()
            || artifacts.receipt_detail_blob.is_some()
            || !artifacts.receipt_owner_note_ids.is_empty()
            || artifacts.receipt_sanitized_blob.is_empty()
        {
            return Err(ItemFailure::Command(internal_not_committed(
                "writer_noop_receipt_invalid_effects",
                "receipt-only item cannot allocate sequence numbers or publish change events",
            )));
        }
        insert_receipt_only_tx(
            tx,
            &intent.scope,
            idemp,
            item_ctx.receipt_status,
            &artifacts.receipt_sanitized_blob,
            current_effective_cut,
            expires_at_ms,
        )
        .await?;
        #[cfg(feature = "test-support")]
        maybe_pause_active_sql(faults, item_guard.as_ref()).await;
        if let Some(guard) = &item_guard {
            guard.check().map_err(ItemFailure::Guard)?;
        }
        return Ok(SingleItemSuccess {
            response_bytes: artifacts.response_bytes,
            replayed: false,
            delivery_taint: item_ctx.delivery_taint,
            new_effective_cut: current_effective_cut,
            item_purge_seq: None,
            committed_events: Vec::new(),
            item_changes: Default::default(),
            dir_syncs: item_ctx.pending_dir_syncs,
            retained_tickets: item_ctx.retained_tickets,
            retained_guards: item_ctx.retained_guards,
            before_commit: item_ctx.before_commit,
            archive_commit: item_ctx.archive_commit,
            authority_guard: item_guard,
            after_commit: item_ctx.after_commit,
        });
    }

    // An idempotency-free lookup can discover the existing resource inside
    // the writer transaction. It returns an unsequenced reply like room WAL.
    if room_wal.is_some() || artifacts.command_id.is_empty() {
        if item_ctx.allocated_count != 0
            || !artifacts.events.is_empty()
            || artifacts.change_payload.is_some()
            || intent.idempotency.is_some()
        {
            return Err(ItemFailure::Command(internal_not_committed(
                "writer_unsequenced_item_effects",
                "unsequenced item cannot allocate sequence numbers or publish change events",
            )));
        }
        return Ok(SingleItemSuccess {
            response_bytes: artifacts.response_bytes,
            replayed: false,
            delivery_taint: item_ctx.delivery_taint,
            new_effective_cut: current_effective_cut,
            item_purge_seq: None,
            committed_events: Vec::new(),
            item_changes: Default::default(),
            dir_syncs: item_ctx.pending_dir_syncs,
            retained_tickets: item_ctx.retained_tickets,
            retained_guards: item_ctx.retained_guards,
            before_commit: item_ctx.before_commit,
            archive_commit: item_ctx.archive_commit,
            authority_guard: item_guard,
            after_commit: item_ctx.after_commit,
        });
    }

    if item_ctx.allocated_count == 0 || artifacts.events.is_empty() {
        return Err(ItemFailure::Command(internal_not_committed(
            "writer_item_zero_events",
            "successful mutation item must allocate >= 1 SpaceSeq and emit >= 1 event",
        )));
    }

    let first_seq = SpaceSeq::new(current_effective_cut.get() + 1)?;
    let last_seq = item_ctx.current_seq;

    // Verify event sequences cover `[first_seq..=last_seq]` in strictly ascending contiguous order.
    if artifacts.events.len() as u64 != item_ctx.allocated_count {
        return Err(ItemFailure::Command(internal_not_committed(
            "writer_event_count_mismatch",
            format!(
                "allocated {} SpaceSeq values but emitted {} events",
                item_ctx.allocated_count,
                artifacts.events.len()
            ),
        )));
    }
    for (offset, ev) in artifacts.events.iter().enumerate() {
        let expected_s = current_effective_cut.get() + 1 + (offset as u64);
        if ev.space_seq.get() != expected_s {
            return Err(ItemFailure::Command(internal_not_committed(
                "writer_event_seq_noncontiguous",
                format!(
                    "expected event seq {expected_s}, got {}",
                    ev.space_seq.get()
                ),
            )));
        }
        if ev.entity_type != "folder" && !ev.folder_effects.is_empty() {
            return Err(ItemFailure::Command(internal_not_committed(
                "writer_non_folder_effects",
                format!(
                    "non-folder event '{}' cannot carry folder_effects",
                    ev.entity_type
                ),
            )));
        }
    }

    // 6. Persist `change_payloads` (if any), `change_commands`, `change_log`, and `command_receipts`.
    let payload_id_opt = artifacts
        .change_payload
        .as_ref()
        .map(|p| p.payload_id.as_str());

    persist_payloads_command_events_and_receipt_tx(
        tx,
        &intent.scope,
        artifacts.change_payload.as_ref(),
        &artifacts.command_id,
        &artifacts.command_kind,
        first_seq,
        last_seq,
        payload_id_opt,
        &artifacts.events,
        committed_at_ms,
        intent.idempotency.as_ref(),
        item_ctx.receipt_status,
        artifacts.receipt_detail_blob.as_deref(),
        &artifacts.receipt_sanitized_blob,
        &artifacts.receipt_owner_note_ids,
        expires_at_ms,
    )
    .await?;

    let item_purge_seq = artifacts
        .events
        .iter()
        .filter(|ev| ev.op_kind == "purge")
        .map(|ev| ev.space_seq)
        .max();
    let item_changes = crate::projection_fence::VisibilityChanges::from_events(&artifacts.events);
    #[cfg(feature = "test-support")]
    maybe_pause_active_sql(faults, item_guard.as_ref()).await;
    if let Some(guard) = &item_guard {
        guard.check().map_err(ItemFailure::Guard)?;
    }

    Ok(SingleItemSuccess {
        response_bytes: artifacts.response_bytes,
        replayed: false,
        delivery_taint: item_ctx.delivery_taint,
        new_effective_cut: last_seq,
        item_purge_seq,
        committed_events: artifacts.events,
        item_changes,
        dir_syncs: item_ctx.pending_dir_syncs,
        retained_tickets: item_ctx.retained_tickets,
        retained_guards: item_ctx.retained_guards,
        before_commit: item_ctx.before_commit,
        archive_commit: item_ctx.archive_commit,
        authority_guard: item_guard,
        after_commit: item_ctx.after_commit,
    })
}

pub(crate) struct StoredReceiptRow {
    pub status: String,
    pub canonical_seq: SpaceSeq,
    pub response_blob: Vec<u8>,
    pub pending_taint: notarium_core::auth::PendingTaint,
}

type MatchedReceiptRow = (SpaceRecord, String, Option<String>, Vec<u8>, SpaceSeq);
type RawReceiptRow = (Vec<u8>, String, i64, Option<String>, Vec<u8>, i64);

pub(crate) async fn lookup_command_receipt_tx(
    #[cfg_attr(not(feature = "test-support"), allow(unused_variables))] inner: &CanonicalInner,
    tx: &mut BackendConn<'_>,
    scope: &HistoryScope,
    idemp: &CommandIdentitySpec,
) -> Result<Option<StoredReceiptRow>, PortError> {
    if let Some(guard) = idemp.canonical_effect() {
        guard.check()?;
    }
    let receipt = lookup_active_command_receipt_tx(tx, scope, idemp, false).await?;
    #[cfg(feature = "test-support")]
    if receipt.is_some()
        && let Some(writer) = inner.writer_coord.get()
    {
        maybe_pause_active_sql(&writer.faults, idemp.canonical_effect()).await;
    }
    if let Some(guard) = idemp.canonical_effect() {
        guard.check()?;
    }
    Ok(receipt)
}

async fn lookup_matching_command_receipt_tx(
    tx: &mut BackendConn<'_>,
    scope: &HistoryScope,
    idemp: &CommandIdentitySpec,
    committing: bool,
) -> Result<Option<MatchedReceiptRow>, PortError> {
    let srec = idemp.authorize_pre_lookup_tx(tx, scope, committing).await?;
    let raw: Option<RawReceiptRow> = match tx {
        BackendConn::Sqlite(conn) => {
            let row = sqlx::query(
                "SELECT command_hash, status, envelope_version, response_payload_id, sanitized_envelope_msgpack, canonical_seq
                 FROM command_receipts
                 WHERE space_id = ? AND history_incarnation = ? AND actor_id = ? AND idempotency_key = ?",
            )
            .bind(scope.space_id.as_str())
            .bind(scope.incarnation.as_bytes().as_slice())
            .bind(idemp.actor.as_str())
            .bind(idemp.command_key.as_str())
            .fetch_optional(&mut **conn)
            .await
            .map_err(|err| internal_not_committed("sqlite_lookup_receipt", err.to_string()))?;
            row.map(|r| {
                (
                    r.get("command_hash"),
                    r.get("status"),
                    r.get::<i64, _>("envelope_version"),
                    r.get("response_payload_id"),
                    r.get("sanitized_envelope_msgpack"),
                    r.get("canonical_seq"),
                )
            })
        }
        BackendConn::Postgres(conn) => {
            let row = sqlx::query(
                "SELECT command_hash, status, envelope_version, response_payload_id, sanitized_envelope_msgpack, canonical_seq
                 FROM command_receipts
                 WHERE space_id = $1 AND history_incarnation = $2 AND actor_id = $3 AND idempotency_key = $4",
            )
            .bind(scope.space_id.as_str())
            .bind(scope.incarnation.as_bytes().as_slice())
            .bind(idemp.actor.as_str())
            .bind(idemp.command_key.as_str())
            .fetch_optional(&mut **conn)
            .await
            .map_err(|err| crate::runtime::pg_read_error("pg_lookup_receipt", err))?;
            row.map(|r| {
                (
                    r.get("command_hash"),
                    r.get("status"),
                    i64::from(r.get::<i32, _>("envelope_version")),
                    r.get("response_payload_id"),
                    r.get("sanitized_envelope_msgpack"),
                    r.get("canonical_seq"),
                )
            })
        }
    };

    let Some((
        hash_bytes,
        status,
        envelope_version,
        resp_payload_id,
        sanitized_blob,
        canonical_seq_raw,
    )) = raw
    else {
        return Ok(None);
    };
    if envelope_version != 1 {
        return Err(internal_not_committed(
            "unsupported_receipt_envelope",
            format!("unsupported command_receipts.envelope_version {envelope_version}"),
        ));
    }
    let canonical_seq = u64::try_from(canonical_seq_raw)
        .ok()
        .and_then(|seq| SpaceSeq::new(seq).ok())
        .ok_or_else(|| {
            internal_not_committed("corrupt_receipt_seq", "invalid command_receipts seq")
        })?;
    let arr: [u8; 32] = hash_bytes
        .try_into()
        .map_err(|_| internal_not_committed("corrupt_receipt_hash", "command_hash != 32B"))?;

    let hash = ContentDigest::from_bytes(arr);
    if idemp.command_hash != hash {
        idemp.authorize_replay_mismatch_tx(tx, &srec).await?;
        return Err(DomainError::IdempotencyKeyReused.into());
    }
    Ok(Some((
        srec,
        status,
        resp_payload_id,
        sanitized_blob,
        canonical_seq,
    )))
}

async fn lookup_active_command_receipt_tx(
    tx: &mut BackendConn<'_>,
    scope: &HistoryScope,
    idemp: &CommandIdentitySpec,
    committing: bool,
) -> Result<Option<StoredReceiptRow>, PortError> {
    let Some((srec, status, resp_payload_id, sanitized_blob, canonical_seq)) =
        lookup_matching_command_receipt_tx(tx, scope, idemp, committing).await?
    else {
        return Ok(None);
    };
    let mut pending_taint = idemp.authorize_replay_match_tx(tx, &srec).await?;
    let require_detail = idemp.require_receipt_detail;
    let effective_blob = if let Some(pid) = resp_payload_id {
        let detail_opt: Option<(i64, String, Option<Vec<u8>>, i64)> = match tx {
            BackendConn::Sqlite(conn) => {
                let r = sqlx::query(
                    "SELECT erased_by_purge, codec, effect_msgpack, created_seq FROM change_payloads
                     WHERE space_id = ? AND payload_id = ?",
                )
                .bind(scope.space_id.as_str())
                .bind(&pid)
                .fetch_optional(&mut **conn)
                .await
                .map_err(|err| internal_not_committed("sqlite_lookup_rcpt_pay", err.to_string()))?;
                r.map(|row| {
                    (
                        row.get::<i64, _>("erased_by_purge"),
                        row.get("codec"),
                        row.get("effect_msgpack"),
                        row.get("created_seq"),
                    )
                })
            }
            BackendConn::Postgres(conn) => {
                let r = sqlx::query(
                    "SELECT erased_by_purge, codec, effect_msgpack, created_seq FROM change_payloads
                     WHERE space_id = $1 AND payload_id = $2",
                )
                .bind(scope.space_id.as_str())
                .bind(&pid)
                .fetch_optional(&mut **conn)
                .await
                .map_err(|err| crate::runtime::pg_read_error("pg_lookup_rcpt_pay", err))?;
                r.map(|row| {
                    (
                        i64::from(row.get::<i32, _>("erased_by_purge")),
                        row.get("codec"),
                        row.get("effect_msgpack"),
                        row.get("created_seq"),
                    )
                })
            }
        };
        match detail_opt {
            Some((_, codec, _, _)) if codec != "receipt_detail_v1" => {
                pending_taint.discard();
                return Err(internal_not_committed(
                    "corrupt_receipt_detail_codec",
                    format!("unexpected receipt detail codec {codec}"),
                ));
            }
            Some((_, _, _, created_seq)) if created_seq != canonical_seq.get() as i64 => {
                pending_taint.discard();
                return Err(internal_not_committed(
                    "corrupt_receipt_detail_seq",
                    format!(
                        "receipt detail created_seq {created_seq} != canonical_seq {}",
                        canonical_seq.get()
                    ),
                ));
            }
            Some((0, _, Some(detail), _)) => detail,
            Some((0, _, None, _)) => {
                pending_taint.discard();
                return Err(internal_not_committed(
                    "corrupt_receipt_detail",
                    "non-erased receipt detail missing payload",
                ));
            }
            Some((1, _, Some(_), _)) => {
                pending_taint.discard();
                return Err(internal_not_committed(
                    "corrupt_receipt_detail",
                    "erased receipt detail still carries payload",
                ));
            }
            Some((1, _, None, _)) if require_detail => {
                pending_taint.discard();
                return Err(DomainError::ResourceNotFound.into());
            }
            Some((1, _, None, _)) => sanitized_blob,
            Some((erased, _, _, _)) => {
                pending_taint.discard();
                return Err(internal_not_committed(
                    "corrupt_receipt_detail",
                    format!("invalid change_payloads.erased_by_purge {erased}"),
                ));
            }
            None if require_detail => {
                pending_taint.discard();
                return Err(DomainError::ResourceNotFound.into());
            }
            None => sanitized_blob,
        }
    } else if require_detail {
        pending_taint.discard();
        return Err(DomainError::ResourceNotFound.into());
    } else {
        sanitized_blob
    };

    if let Err(err) = idemp
        .authorize_replayed_outcome(tx, scope, canonical_seq, &status, &effective_blob)
        .await
    {
        pending_taint.discard();
        return Err(err);
    }

    let mut receipt = StoredReceiptRow {
        status,
        canonical_seq,
        response_blob: effective_blob,
        pending_taint: notarium_core::auth::PendingTaint::CLEAN,
    };
    let rollback_taint = match idemp
        .authorize_rollback_disclosures(tx, scope, &receipt)
        .await
    {
        Ok(taint) => taint,
        Err(err) => {
            pending_taint.discard();
            return Err(err);
        }
    };
    pending_taint.merge(rollback_taint);
    receipt.pending_taint = pending_taint;
    Ok(Some(receipt))
}

/// A selection can own thousands of notes through both the job and its
/// receipt. Bound each SQL statement and recheck admission between pages.
pub(crate) async fn insert_job_owners_tx(
    tx: &mut BackendConn<'_>,
    space: &SpaceId,
    kind: &str,
    id: &str,
    notes: &[NoteId],
    admission: Option<&ArchiveAdmission>,
) -> Result<(), PortError> {
    let page_size = if tx.is_postgres() { 1024 } else { 200 };
    for page in notes.chunks(page_size) {
        check_admission(admission)?;
        match tx {
            BackendConn::Sqlite(conn) => {
                let mut qb = sqlx::QueryBuilder::<sqlx::Sqlite>::new(
                    "INSERT OR IGNORE INTO payload_owners (space_id,payload_kind,payload_id,note_id) ",
                );
                qb.push_values(page, |mut b, note| {
                    b.push_bind(space.as_str())
                        .push_bind(kind)
                        .push_bind(id)
                        .push_bind(note.as_str());
                });
                qb.build().execute(&mut **conn).await.map_err(|err| {
                    internal_not_committed("sqlite_job_payload_owner", err.to_string())
                })?;
            }
            BackendConn::Postgres(conn) => {
                let note_ids: Vec<_> = page.iter().map(NoteId::as_str).collect();
                sqlx::query(
                    "INSERT INTO payload_owners (space_id,payload_kind,payload_id,note_id)
                     SELECT $1,$2,$3,note_id FROM UNNEST($4::text[]) AS note_id
                     ON CONFLICT DO NOTHING",
                )
                .bind(space.as_str())
                .bind(kind)
                .bind(id)
                .bind(&note_ids[..])
                .execute(&mut **conn)
                .await
                .map_err(|err| internal_not_committed("pg_job_payload_owner", err.to_string()))?;
            }
        }
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn persist_payloads_command_events_and_receipt_tx(
    tx: &mut BackendConn<'_>,
    scope: &HistoryScope,
    cp_opt: Option<&ChangePayloadDraft>,
    command_id: &str,
    command_kind: &str,
    first_seq: SpaceSeq,
    last_seq: SpaceSeq,
    payload_id_opt: Option<&str>,
    events: &[BatchEventDraft],
    committed_at_ms: i64,
    idemp_opt: Option<&CommandIdentitySpec>,
    receipt_status: &str,
    receipt_detail_blob: Option<&[u8]>,
    receipt_sanitized_blob: &[u8],
    receipt_owner_note_ids: &[NoteId],
    expires_at_ms: i64,
) -> Result<(), PortError> {
    let admission = idemp_opt.and_then(|identity| identity.archive_admission.as_deref());
    check_admission(admission)?;
    let seq_i64 = last_seq.get() as i64;
    let rcpt_meta = idemp_opt.map(|idemp| {
        let owner_key = format!("{}:{}", idemp.actor.as_str(), idemp.command_key.as_str());
        let resp_pid = receipt_detail_blob.map(|_| format!("rcpt_pay:{owner_key}"));
        (idemp, owner_key, resp_pid)
    });

    let mut payloads: Vec<(&str, &str, &[u8])> = Vec::with_capacity(2);
    if let Some(cp) = cp_opt {
        payloads.push((&cp.payload_id, &cp.codec, &cp.effect_msgpack));
    }
    if let (Some((_, _, Some(rpid))), Some(detail)) = (&rcpt_meta, receipt_detail_blob) {
        payloads.push((rpid.as_str(), "receipt_detail_v1", detail));
    }

    let mut all_owners: Vec<(&str, &str, &str)> = Vec::new();
    if let Some(cp) = cp_opt {
        for nid in &cp.owner_note_ids {
            all_owners.push(("change_payload", cp.payload_id.as_str(), nid.as_str()));
        }
    }
    if let Some((_, ref owner_key, Some(_))) = rcpt_meta {
        if admission.is_some() {
            insert_job_owners_tx(
                tx,
                &scope.space_id,
                "command_receipt",
                owner_key,
                receipt_owner_note_ids,
                admission,
            )
            .await?;
            check_admission(admission)?;
        } else {
            for nid in receipt_owner_note_ids {
                all_owners.push(("command_receipt", owner_key.as_str(), nid.as_str()));
            }
        }
    }
    all_owners.sort_unstable_by_key(|&(pkind, pid, nid)| (nid, pkind, pid));
    all_owners.dedup();

    // On PostgreSQL, none of `change_payloads`, `change_commands`, `change_log`,
    // `command_receipts`, or `payload_owners` have cross-table foreign keys (each only
    // references `spaces(space_id)`). Persist all 5 tables in 1 single Data-Modifying CTE!
    if let BackendConn::Postgres(conn) = tx {
        let first_i64 = first_seq.get() as i64;
        let pay_pids: Vec<&str> = payloads.iter().map(|(pid, _, _)| *pid).collect();
        let pay_codecs: Vec<&str> = payloads.iter().map(|(_, c, _)| *c).collect();
        let pay_blobs: Vec<&[u8]> = payloads.iter().map(|(_, _, b)| *b).collect();

        let mut ev_seqs: Vec<i64> = Vec::with_capacity(events.len());
        let mut ev_etypes: Vec<&str> = Vec::with_capacity(events.len());
        let mut ev_eids: Vec<&str> = Vec::with_capacity(events.len());
        let mut ev_op_kinds: Vec<&str> = Vec::with_capacity(events.len());
        let mut ev_rev_ids: Vec<&str> = Vec::with_capacity(events.len());
        let mut ev_lcs: Vec<&str> = Vec::with_capacity(events.len());
        let mut ev_dclasses: Vec<Option<&str>> = Vec::with_capacity(events.len());
        let mut ev_folder_effects: Vec<i32> = Vec::with_capacity(events.len());
        for ev in events {
            ev_seqs.push(ev.space_seq.get() as i64);
            ev_etypes.push(&ev.entity_type);
            ev_eids.push(&ev.entity_id);
            ev_op_kinds.push(&ev.op_kind);
            ev_rev_ids.push(ev.rev_id.as_str());
            ev_lcs.push(lifecycle_to_db(ev.lifecycle));
            ev_dclasses.push(ev.doc_class.map(doc_class_to_db));
            ev_folder_effects.push(i32::from(ev.folder_effects.to_bits()));
        }

        let zero_hash = [0u8; 32];
        let (has_rcpt, rcpt_actor, rcpt_key, rcpt_hash, rcpt_resp_pid) = match &rcpt_meta {
            Some((idemp, _, resp_pid)) => (
                true,
                idemp.actor.as_str(),
                idemp.command_key.as_str(),
                idemp.command_hash.as_bytes().as_slice(),
                resp_pid.as_deref(),
            ),
            None => (false, "", "", zero_hash.as_slice(), None),
        };

        let own_pkinds: Vec<&str> = all_owners.iter().map(|(k, _, _)| *k).collect();
        let own_pids: Vec<&str> = all_owners.iter().map(|(_, p, _)| *p).collect();
        let own_nids: Vec<&str> = all_owners.iter().map(|(_, _, n)| *n).collect();

        sqlx::query(
            "WITH ins_pay AS (
                INSERT INTO change_payloads (
                    space_id, payload_id, codec, erased_by_purge, effect_msgpack, created_seq
                )
                SELECT $1, u.pid, u.codec, 0, u.blob, $5
                FROM UNNEST($7::TEXT[], $8::TEXT[], $9::BYTEA[]) AS u(pid, codec, blob)
            ),
            ins_cmd AS (
                INSERT INTO change_commands (
                    space_id, history_incarnation, command_id, first_seq, last_seq,
                    command_kind, payload_id, committed_at_ms
                )
                VALUES ($1, $2, $3, $4, $5, $10, $11, $6)
            ),
            ins_log AS (
                INSERT INTO change_log (
                    space_id, space_seq, history_incarnation, command_id,
                    command_first_seq, command_last_seq, entity_type, entity_id,
                    op_kind, rev_id, lifecycle_state, doc_class, payload_id, committed_at_ms,
                    folder_effects
                )
                SELECT
                    $1, u.seq, $2, $3,
                    $4, $5, u.etype, u.eid,
                    u.op_kind, u.rev_id, u.lc, u.dclass, $11, $6,
                    u.feffects
                FROM UNNEST(
                    $12::BIGINT[], $13::TEXT[], $14::TEXT[], $15::TEXT[],
                    $16::TEXT[], $17::TEXT[], $18::TEXT[], $30::INTEGER[]
                ) AS u(seq, etype, eid, op_kind, rev_id, lc, dclass, feffects)
            ),
            ins_rcpt AS (
                INSERT INTO command_receipts (
                    space_id, history_incarnation, actor_id, idempotency_key, command_hash,
                    status, envelope_version, response_payload_id, sanitized_envelope_msgpack,
                    canonical_seq, expires_at_ms
                )
                SELECT $1, $2, $20, $21, $22, $23, 1, $24, $25, $5, $26
                WHERE $19::BOOLEAN
            )
            INSERT INTO payload_owners (space_id, payload_kind, payload_id, note_id)
            SELECT $1, u.pkind, u.pid, u.nid
            FROM UNNEST($27::TEXT[], $28::TEXT[], $29::TEXT[]) AS u(pkind, pid, nid)",
        )
        .bind(scope.space_id.as_str())
        .bind(scope.incarnation.as_bytes().as_slice())
        .bind(command_id)
        .bind(first_i64)
        .bind(seq_i64)
        .bind(committed_at_ms)
        .bind(pay_pids)
        .bind(pay_codecs)
        .bind(pay_blobs)
        .bind(command_kind)
        .bind(payload_id_opt)
        .bind(ev_seqs)
        .bind(ev_etypes)
        .bind(ev_eids)
        .bind(ev_op_kinds)
        .bind(ev_rev_ids)
        .bind(ev_lcs)
        .bind(ev_dclasses)
        .bind(has_rcpt)
        .bind(rcpt_actor)
        .bind(rcpt_key)
        .bind(rcpt_hash)
        .bind(receipt_status)
        .bind(rcpt_resp_pid)
        .bind(receipt_sanitized_blob)
        .bind(expires_at_ms)
        .bind(own_pkinds)
        .bind(own_pids)
        .bind(own_nids)
        .bind(ev_folder_effects)
        .execute(&mut **conn)
        .await
        .map_err(|err| internal_not_committed("pg_persist_cmd_cte", err.to_string()))?;

        return Ok(());
    }

    if !payloads.is_empty()
        && let BackendConn::Sqlite(conn) = tx
    {
        let mut qb = sqlx::QueryBuilder::<sqlx::Sqlite>::new(
            "INSERT INTO change_payloads (space_id, payload_id, codec, erased_by_purge, effect_msgpack, created_seq) ",
        );
        qb.push_values(&payloads, |mut b, (pid, codec, blob)| {
            b.push_bind(scope.space_id.as_str())
                .push_bind(*pid)
                .push_bind(*codec)
                .push_bind(0_i64)
                .push_bind(*blob)
                .push_bind(seq_i64);
        });
        qb.build().execute(&mut **conn).await.map_err(|err| {
            internal_not_committed("sqlite_insert_change_payloads", err.to_string())
        })?;
    }

    // 2. Insert `change_commands` + `change_log`.
    insert_change_command_and_events_tx(
        tx,
        scope,
        command_id,
        command_kind,
        first_seq,
        last_seq,
        payload_id_opt,
        events,
        committed_at_ms,
    )
    .await?;

    // 3. Insert `command_receipts` (if idempotent).
    if let (Some((idemp, _, resp_payload_id)), BackendConn::Sqlite(conn)) = (&rcpt_meta, &mut *tx) {
        sqlx::query(
            "INSERT INTO command_receipts (
                space_id, history_incarnation, actor_id, idempotency_key, command_hash,
                status, envelope_version, response_payload_id, sanitized_envelope_msgpack,
                canonical_seq, expires_at_ms
            ) VALUES (?, ?, ?, ?, ?, ?, 1, ?, ?, ?, ?)",
        )
        .bind(scope.space_id.as_str())
        .bind(scope.incarnation.as_bytes().as_slice())
        .bind(idemp.actor.as_str())
        .bind(idemp.command_key.as_str())
        .bind(idemp.command_hash.as_bytes().as_slice())
        .bind(receipt_status)
        .bind(resp_payload_id)
        .bind(receipt_sanitized_blob)
        .bind(seq_i64)
        .bind(expires_at_ms)
        .execute(&mut **conn)
        .await
        .map_err(|err| internal_not_committed("sqlite_insert_receipt", err.to_string()))?;
    }

    // 4. Coalesce ALL `payload_owners` rows (`change_payload` + `rcpt_pay` + `command_receipt`) into 1 batch!
    if !all_owners.is_empty()
        && let BackendConn::Sqlite(conn) = tx
    {
        for chunk in all_owners.chunks(200) {
            let mut qb = sqlx::QueryBuilder::<sqlx::Sqlite>::new(
                "INSERT OR IGNORE INTO payload_owners (space_id, payload_kind, payload_id, note_id) ",
            );
            qb.push_values(chunk, |mut b, (pkind, pid, nid)| {
                b.push_bind(scope.space_id.as_str())
                    .push_bind(*pkind)
                    .push_bind(*pid)
                    .push_bind(*nid);
            });
            qb.build().execute(&mut **conn).await.map_err(|err| {
                internal_not_committed("sqlite_batch_insert_owners", err.to_string())
            })?;
        }
    }

    Ok(())
}

async fn insert_receipt_only_tx(
    tx: &mut BackendConn<'_>,
    scope: &HistoryScope,
    idemp: &CommandIdentitySpec,
    receipt_status: &str,
    receipt_sanitized_blob: &[u8],
    canonical_seq: SpaceSeq,
    expires_at_ms: i64,
) -> Result<(), PortError> {
    let seq_i64 = canonical_seq.get() as i64;
    match tx {
        BackendConn::Sqlite(conn) => {
            sqlx::query(
                "INSERT INTO command_receipts (
                    space_id, history_incarnation, actor_id, idempotency_key, command_hash,
                    status, envelope_version, response_payload_id, sanitized_envelope_msgpack,
                    canonical_seq, expires_at_ms
                ) VALUES (?, ?, ?, ?, ?, ?, 1, NULL, ?, ?, ?)",
            )
            .bind(scope.space_id.as_str())
            .bind(scope.incarnation.as_bytes().as_slice())
            .bind(idemp.actor.as_str())
            .bind(idemp.command_key.as_str())
            .bind(idemp.command_hash.as_bytes().as_slice())
            .bind(receipt_status)
            .bind(receipt_sanitized_blob)
            .bind(seq_i64)
            .bind(expires_at_ms)
            .execute(&mut **conn)
            .await
            .map_err(|err| internal_not_committed("sqlite_insert_noop_receipt", err.to_string()))?;
        }
        BackendConn::Postgres(conn) => {
            sqlx::query(
                "INSERT INTO command_receipts (
                    space_id, history_incarnation, actor_id, idempotency_key, command_hash,
                    status, envelope_version, response_payload_id, sanitized_envelope_msgpack,
                    canonical_seq, expires_at_ms
                ) VALUES ($1, $2, $3, $4, $5, $6, 1, NULL, $7, $8, $9)",
            )
            .bind(scope.space_id.as_str())
            .bind(scope.incarnation.as_bytes().as_slice())
            .bind(idemp.actor.as_str())
            .bind(idemp.command_key.as_str())
            .bind(idemp.command_hash.as_bytes().as_slice())
            .bind(receipt_status)
            .bind(receipt_sanitized_blob)
            .bind(seq_i64)
            .bind(expires_at_ms)
            .execute(&mut **conn)
            .await
            .map_err(|err| internal_not_committed("pg_insert_noop_receipt", err.to_string()))?;
        }
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn insert_change_command_and_events_tx(
    tx: &mut BackendConn<'_>,
    scope: &HistoryScope,
    command_id: &str,
    command_kind: &str,
    first_seq: SpaceSeq,
    last_seq: SpaceSeq,
    payload_id: Option<&str>,
    events: &[BatchEventDraft],
    committed_at_ms: i64,
) -> Result<(), PortError> {
    let first_i64 = first_seq.get() as i64;
    let last_i64 = last_seq.get() as i64;

    match tx {
        BackendConn::Sqlite(conn) => {
            sqlx::query(
                "INSERT INTO change_commands (
                    space_id, history_incarnation, command_id, first_seq, last_seq,
                    command_kind, payload_id, committed_at_ms
                ) VALUES (?, ?, ?, ?, ?, ?, ?, ?)",
            )
            .bind(scope.space_id.as_str())
            .bind(scope.incarnation.as_bytes().as_slice())
            .bind(command_id)
            .bind(first_i64)
            .bind(last_i64)
            .bind(command_kind)
            .bind(payload_id)
            .bind(committed_at_ms)
            .execute(&mut **conn)
            .await
            .map_err(|err| internal_not_committed("sqlite_batch_insert_cmd", err.to_string()))?;

            for chunk in events.chunks(60) {
                let mut qb = sqlx::QueryBuilder::<sqlx::Sqlite>::new(
                    "INSERT INTO change_log (
                        space_id, space_seq, history_incarnation, command_id,
                        command_first_seq, command_last_seq, entity_type, entity_id,
                        op_kind, rev_id, lifecycle_state, doc_class, payload_id, committed_at_ms,
                        folder_effects
                    ) ",
                );
                qb.push_values(chunk, |mut b, ev| {
                    b.push_bind(scope.space_id.as_str())
                        .push_bind(ev.space_seq.get() as i64)
                        .push_bind(scope.incarnation.as_bytes().as_slice())
                        .push_bind(command_id)
                        .push_bind(first_i64)
                        .push_bind(last_i64)
                        .push_bind(&ev.entity_type)
                        .push_bind(&ev.entity_id)
                        .push_bind(&ev.op_kind)
                        .push_bind(ev.rev_id.as_str())
                        .push_bind(lifecycle_to_db(ev.lifecycle))
                        .push_bind(ev.doc_class.map(doc_class_to_db))
                        .push_bind(payload_id)
                        .push_bind(committed_at_ms)
                        .push_bind(i64::from(ev.folder_effects.to_bits()));
                });
                qb.build().execute(&mut **conn).await.map_err(|err| {
                    internal_not_committed("sqlite_batch_insert_ev", err.to_string())
                })?;
            }
        }
        BackendConn::Postgres(conn) => {
            sqlx::query(
                "INSERT INTO change_commands (
                    space_id, history_incarnation, command_id, first_seq, last_seq,
                    command_kind, payload_id, committed_at_ms
                ) VALUES ($1, $2, $3, $4, $5, $6, $7, $8)",
            )
            .bind(scope.space_id.as_str())
            .bind(scope.incarnation.as_bytes().as_slice())
            .bind(command_id)
            .bind(first_i64)
            .bind(last_i64)
            .bind(command_kind)
            .bind(payload_id)
            .bind(committed_at_ms)
            .execute(&mut **conn)
            .await
            .map_err(|err| internal_not_committed("pg_batch_insert_cmd", err.to_string()))?;

            let mut seqs: Vec<i64> = Vec::with_capacity(events.len());
            let mut etypes: Vec<&str> = Vec::with_capacity(events.len());
            let mut eids: Vec<&str> = Vec::with_capacity(events.len());
            let mut op_kinds: Vec<&str> = Vec::with_capacity(events.len());
            let mut rev_ids: Vec<&str> = Vec::with_capacity(events.len());
            let mut lcs: Vec<&str> = Vec::with_capacity(events.len());
            let mut dclasses: Vec<Option<&str>> = Vec::with_capacity(events.len());
            let mut feffects: Vec<i32> = Vec::with_capacity(events.len());

            for ev in events {
                seqs.push(ev.space_seq.get() as i64);
                etypes.push(&ev.entity_type);
                eids.push(&ev.entity_id);
                op_kinds.push(&ev.op_kind);
                rev_ids.push(ev.rev_id.as_str());
                lcs.push(lifecycle_to_db(ev.lifecycle));
                dclasses.push(ev.doc_class.map(doc_class_to_db));
                feffects.push(i32::from(ev.folder_effects.to_bits()));
            }

            sqlx::query(
                "INSERT INTO change_log (
                    space_id, space_seq, history_incarnation, command_id,
                    command_first_seq, command_last_seq, entity_type, entity_id,
                    op_kind, rev_id, lifecycle_state, doc_class, payload_id, committed_at_ms,
                    folder_effects
                )
                SELECT
                    $1, u.seq, $2, $3,
                    $4, $5, u.etype, u.eid,
                    u.op_kind, u.rev_id, u.lc, u.dclass, $6, $7,
                    u.feffects
                FROM UNNEST(
                    $8::BIGINT[], $9::TEXT[], $10::TEXT[], $11::TEXT[],
                    $12::TEXT[], $13::TEXT[], $14::TEXT[], $15::INTEGER[]
                ) AS u(seq, etype, eid, op_kind, rev_id, lc, dclass, feffects)",
            )
            .bind(scope.space_id.as_str())
            .bind(scope.incarnation.as_bytes().as_slice())
            .bind(command_id)
            .bind(first_i64)
            .bind(last_i64)
            .bind(payload_id)
            .bind(committed_at_ms)
            .bind(seqs)
            .bind(etypes)
            .bind(eids)
            .bind(op_kinds)
            .bind(rev_ids)
            .bind(lcs)
            .bind(dclasses)
            .bind(feffects)
            .execute(&mut **conn)
            .await
            .map_err(|err| internal_not_committed("pg_batch_insert_ev", err.to_string()))?;
        }
    }
    Ok(())
}

async fn bump_space_seq_exact_tx(
    tx: &mut BackendConn<'_>,
    scope: &HistoryScope,
    active_epoch: LeaseEpoch,
    delta: u64,
    expected_before: SpaceSeq,
    has_erasure: bool,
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
    let before_i64 = expected_before.get() as i64;
    let max_allowed_before = (SpaceSeq::MAX.get() - delta) as i64;
    // The erasure marker retires old checkpoints. Delivery waits for the
    // batch tail, which must survive a drain or restart as well as a live commit.
    let erasure_batch_seq = has_erasure.then_some(new_last.get() as i64);

    let affected = match tx {
        BackendConn::Sqlite(conn) => sqlx::query(
            "UPDATE spaces
             SET last_seq = last_seq + ?, erasure_batch_seq = COALESCE(?, erasure_batch_seq)
             WHERE space_id = ? AND history_incarnation = ? AND active_epoch = ?
               AND last_seq = ? AND last_seq <= ?",
        )
        .bind(delta_i64)
        .bind(erasure_batch_seq)
        .bind(scope.space_id.as_str())
        .bind(scope.incarnation.as_bytes().as_slice())
        .bind(epoch_i64)
        .bind(before_i64)
        .bind(max_allowed_before)
        .execute(&mut **conn)
        .await
        .map_err(|err| internal_not_committed("sqlite_batch_bump_seq", err.to_string()))?
        .rows_affected(),
        BackendConn::Postgres(conn) => sqlx::query(
            "UPDATE spaces
             SET last_seq = last_seq + $1, erasure_batch_seq = COALESCE($2, erasure_batch_seq)
             WHERE space_id = $3 AND history_incarnation = $4 AND active_epoch = $5
               AND last_seq = $6 AND last_seq <= $7",
        )
        .bind(delta_i64)
        .bind(erasure_batch_seq)
        .bind(scope.space_id.as_str())
        .bind(scope.incarnation.as_bytes().as_slice())
        .bind(epoch_i64)
        .bind(before_i64)
        .bind(max_allowed_before)
        .execute(&mut **conn)
        .await
        .map_err(|err| internal_not_committed("pg_batch_bump_seq", err.to_string()))?
        .rows_affected(),
    };

    if affected != 1 {
        return Err(DomainError::validation(ValidationReason::InvalidAuthority).into());
    }
    Ok(new_last)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{CanonicalConfig, CanonicalRuntime, CanonicalStore};
    use notarium_core::{
        epoch::DataRoot,
        ids::{HistoryIncarnation, InstallationId, RequestId},
        ports::Cancellation,
    };

    #[tokio::test]
    async fn backup_write_wait_keeps_admission_open_and_observes_release() {
        let root = std::env::temp_dir()
            .join(crate::codec::new_prefixed_hex_id("backup-writers-test-").unwrap());
        std::fs::create_dir_all(&root).unwrap();
        let config = CanonicalConfig::local_default(
            InstallationId::from_bytes([1; 16]),
            DataRoot::new(&root),
        );
        let (store, runtime) = CanonicalRuntime::open(config).await.unwrap();
        let writer = store.inner.writer().unwrap();
        let space = SpaceId::from_bytes([2; 16]);
        let budget = CallBudget {
            request: RequestId::from_bytes([3; 16]),
            remaining: Duration::from_secs(5),
            cancellation: Cancellation::default(),
        };

        let write = writer.enter_write_op(&space, 1);
        let mut wait = Box::pin(store.wait_for_backup_write_gap(&budget));
        assert!(futures_util::poll!(&mut wait).is_pending());
        assert!(writer.commit_gate.try_write().is_ok());
        drop(write);
        wait.await.unwrap();

        let write = writer.enter_write_op(&space, 1);
        tokio::time::timeout(
            Duration::from_secs(1),
            store.wait_for_backup_write_gap(&budget),
        )
        .await
        .expect("continuous activity must not prevent a backup attempt")
        .unwrap();

        let mut wait = Box::pin(store.wait_for_backup_write_gap(&budget));
        assert!(futures_util::poll!(&mut wait).is_pending());
        budget.cancellation.cancel();
        assert!(matches!(wait.await, Err(PortError::Cancelled(_))));
        drop(write);
        drop(store);
        runtime.shutdown().await.unwrap();
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn abandoned_admission_and_auxiliary_transactions_release_their_resources() {
        let root =
            std::env::temp_dir().join(crate::codec::new_prefixed_hex_id("writer-test-").unwrap());
        std::fs::create_dir_all(&root).unwrap();
        let mut config = CanonicalConfig::local_default(
            InstallationId::from_bytes([1; 16]),
            DataRoot::new(&root),
        );
        config.writer.mailbox_capacity = 1;
        config.writer.max_staged_bytes = 1024;
        let (store, runtime) = CanonicalRuntime::open(config).await.unwrap();
        let writer = store.inner.writer().unwrap();
        let scope = HistoryScope {
            space_id: SpaceId::from_bytes([2; 16]),
            incarnation: HistoryIncarnation::from_bytes([3; 16]),
        };
        let budget = CallBudget {
            request: RequestId::from_bytes([4; 16]),
            remaining: Duration::from_secs(5),
            cancellation: Cancellation::default(),
        };
        let occupied = writer
            .sender_for_space(&store.inner, &scope.space_id)
            .unwrap()
            .reserve_owned()
            .await
            .unwrap();
        let intent = || PreparedWriteIntent {
            scope: scope.clone(),
            active_epoch: LeaseEpoch::ZERO,
            idempotency: None,
            source_note_ids: Vec::new(),
            staged_bytes: 1024,
            required_semantic_cut: None,
            execute: Box::new(|_, _| Box::pin(async { panic!("unadmitted item executed") })),
        };
        {
            let mut single = Box::pin(writer.submit_raw(&store.inner, &budget, intent()));
            assert!(futures_util::poll!(&mut single).is_pending());
            assert_eq!(writer.byte_limiter.in_flight.load(Ordering::Acquire), 1024);
        }
        assert_eq!(writer.byte_limiter.in_flight.load(Ordering::Acquire), 0);
        {
            let mut group = Box::pin(writer.submit_batch_raw(
                &store.inner,
                &budget,
                &scope.space_id,
                vec![intent()],
                GroupMode::Shared,
            ));
            assert!(futures_util::poll!(&mut group).is_pending());
            assert_eq!(writer.byte_limiter.in_flight.load(Ordering::Acquire), 1024);
        }
        assert_eq!(writer.byte_limiter.in_flight.load(Ordering::Acquire), 0);
        drop(occupied);

        async fn setup(store: &CanonicalStore) -> Result<(), PortError> {
            store.with_write_tx(|tx| Box::pin(async move {
                let BackendConn::Sqlite(conn) = tx else { unreachable!() };
                sqlx::raw_sql("CREATE TEMP TABLE parent (id INTEGER PRIMARY KEY);
                    CREATE TEMP TABLE child (id INTEGER REFERENCES parent(id) DEFERRABLE INITIALLY DEFERRED)")
                    .execute(&mut **conn).await.unwrap();
                Ok(())
            })).await
        }
        setup(&store).await.unwrap();
        let (sent, ack) = oneshot::channel();
        let partial = store.with_write_tx(|tx| {
            Box::pin(async move {
                let BackendConn::Sqlite(conn) = tx else {
                    unreachable!()
                };
                sqlx::query("INSERT INTO parent VALUES (1)")
                    .execute(&mut **conn)
                    .await
                    .unwrap();
                sent.send(()).unwrap();
                std::future::pending::<Result<(), PortError>>().await
            })
        });
        {
            tokio::pin!(partial);
            tokio::select! { _ = ack => {}, _ = &mut partial => panic!("partial write completed") }
        }
        let failed = store
            .with_write_tx(|tx| {
                Box::pin(async move {
                    let BackendConn::Sqlite(conn) = tx else {
                        unreachable!()
                    };
                    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM parent")
                        .fetch_one(&mut **conn)
                        .await
                        .unwrap();
                    assert_eq!(
                        count, 0,
                        "cancelled operation must roll back before the next writer"
                    );
                    sqlx::query("INSERT INTO child VALUES (7)")
                        .execute(&mut **conn)
                        .await
                        .unwrap();
                    Ok(())
                })
            })
            .await;
        assert!(failed.is_err(), "deferred foreign key must fail at commit");
        store
            .with_write_tx(|tx| {
                Box::pin(async move {
                    let BackendConn::Sqlite(conn) = tx else {
                        unreachable!()
                    };
                    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM child")
                        .fetch_one(&mut **conn)
                        .await
                        .unwrap();
                    assert_eq!(count, 0);
                    Ok(())
                })
            })
            .await
            .unwrap();
        drop(store);
        runtime.shutdown().await.unwrap();
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn expired_archive_group_cannot_roll_back_neighboring_interactive_writes() {
        let root = std::env::temp_dir()
            .join(crate::codec::new_prefixed_hex_id("archive-isolation-").unwrap());
        let cfg = CanonicalConfig::local_default(
            InstallationId::from_bytes([1; 16]),
            DataRoot::new(&root),
        );
        let (store, runtime) = CanonicalRuntime::open(cfg).await.unwrap();
        let rec = store
            .create_space(crate::CreateSpaceSpec {
                space_id: SpaceId::from_bytes([2; 16]),
                incarnation: HistoryIncarnation::from_bytes([3; 16]),
                root_folder_id: FolderId::from_bytes([4; 16]),
                slug: "archive-isolation".into(),
                kind: notarium_core::auth::SpaceKind::Shared,
                owner: PrincipalId::from_bytes([5; 16]),
                active_epoch: LeaseEpoch::new(1).unwrap(),
                initial_last_seq: SpaceSeq::ZERO,
                created_at: None,
            })
            .await
            .unwrap();

        let payload =
            crate::blobs::PreparedBlobSource::prepare(b"expired-import", store.blob_codec())
                .unwrap();
        let ticket = store
            .stage_blob_for_batch(&rec.scope, rec.active_epoch, &payload, None)
            .await
            .unwrap();
        let path = DataRoot::new(&root).blob(&rec.scope.space_id, ticket.publication_id());
        let intent = |tag: u8, archive: Option<StagedBlobTicket>| PreparedWriteIntent {
            scope: rec.scope.clone(),
            active_epoch: rec.active_epoch,
            idempotency: None,
            source_note_ids: Vec::new(),
            staged_bytes: archive.as_ref().map_or(0, |ticket| ticket.compressed_size),
            required_semantic_cut: None,
            execute: Box::new(move |_, ctx| {
                Box::pin(async move {
                    if let Some(ticket) = archive {
                        ctx.record_staged_ticket(ticket);
                        ctx.guard_archive_commit(None, 0);
                    }
                    Ok(ItemCommitArtifacts {
                        command_id: format!("cmd_{tag}"),
                        command_kind: "isolation_probe".into(),
                        events: vec![BatchEventDraft {
                            space_seq: ctx.alloc_next_seq()?,
                            entity_type: "note".into(),
                            entity_id: NoteId::from_bytes([tag; 16]).to_string(),
                            op_kind: "edit".into(),
                            rev_id: RevisionId::from_bytes([tag; 16]),
                            lifecycle: Lifecycle::Active,
                            doc_class: Some(DocClass::UserDoc),
                            folder_effects: notarium_core::ports::FolderChangeEffects::none(),
                        }],
                        ..ItemCommitArtifacts::unsequenced(vec![tag])
                    })
                })
            }),
        };
        // Poll all three submissions in order on one runtime thread before the writer runs.
        let budget = internal_unbounded_budget();
        let deadline = crate::domain::common::CommandDeadline::start(&budget, "archive_command");
        let (first, failed, last) = tokio::join!(
            biased;
            store.submit_write_command::<u8>(&budget, intent(1, None)),
            store.submit_archive_command::<u8>(&budget, deadline, intent(2, Some(ticket.clone()))),
            store.submit_write_command::<u8>(&budget, intent(3, None)),
        );
        assert_eq!(first.unwrap(), 1);
        assert!(
            matches!(failed, Err(PortError::Domain(DomainError::ValidationFailed { diagnostic }))
            if diagnostic.reason == ValidationReason::InvalidAuthority)
        );
        assert_eq!(last.unwrap(), 3);
        assert!(
            ticket.take_deferred_local_staging().is_none(),
            "publication attempted"
        );
        assert!(
            !path.try_exists().unwrap(),
            "expired import left a CAS orphan"
        );
        assert_eq!(
            store
                .read_space(&rec.scope.space_id)
                .await
                .unwrap()
                .last_seq
                .get(),
            rec.last_seq.get() + 2
        );
        runtime.shutdown().await.unwrap();
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn revoked_batch_slot_rolls_back_its_savepoint_without_disturbing_valid_peers() {
        use notarium_core::{
            auth::{
                AuthenticatedCredential, EngineAuthContext, SpaceGrant, SpaceRole, VerifiedHuman,
            },
            ids::{AuthSessionId, GrantId, PrincipalId},
            ports::{
                AccountContext, AuthorityGuard, CallBudget, Cancellation, RevocationLease,
                SpaceContext,
            },
        };
        use std::sync::atomic::{AtomicBool, Ordering as AtomicOrdering};

        struct ToggleLease(Arc<AtomicBool>);
        impl RevocationLease for ToggleLease {
            fn check(&self) -> Result<(), PortError> {
                if self.0.load(AtomicOrdering::SeqCst) {
                    Err(DomainError::AccessDenied.into())
                } else {
                    Ok(())
                }
            }
        }

        let mut id = [0u8; 16];
        getrandom::fill(&mut id).unwrap();
        let root =
            std::env::temp_dir().join(format!("notarium-writer-peer-revoke-{}", hex::encode(id)));
        let cfg =
            CanonicalConfig::local_default(InstallationId::from_bytes(id), DataRoot::new(&root));
        let (store, runtime) = CanonicalRuntime::open(cfg).await.unwrap();
        let space_id = SpaceId::from_bytes([0xE1; 16]);
        let owner = PrincipalId::from_bytes([0xE2; 16]);
        let epoch = LeaseEpoch::new(1).unwrap();
        let rec = store
            .create_space(crate::CreateSpaceSpec {
                space_id: space_id.clone(),
                incarnation: HistoryIncarnation::from_bytes([0xE3; 16]),
                root_folder_id: FolderId::from_bytes([0xE4; 16]),
                slug: "peer-revoke".into(),
                kind: notarium_core::auth::SpaceKind::Shared,
                owner: owner.clone(),
                active_epoch: epoch,
                initial_last_seq: SpaceSeq::ZERO,
                created_at: None,
            })
            .await
            .unwrap();
        store
            .with_write_tx(|tx| {
                Box::pin(async move {
                    let BackendConn::Sqlite(conn) = tx else {
                        unreachable!()
                    };
                    sqlx::query("CREATE TABLE batch_probe (v INTEGER NOT NULL)")
                        .execute(&mut **conn)
                        .await
                        .unwrap();
                    Ok(())
                })
            })
            .await
            .unwrap();

        let revoked = Arc::new(AtomicBool::new(false));
        let auth = EngineAuthContext::for_human(
            VerifiedHuman::attest(
                owner,
                GrantId::from_bytes([0xE5; 16]),
                BTreeMap::from([(
                    space_id.clone(),
                    SpaceGrant {
                        role: SpaceRole::Owner,
                        read_classes: DocClass::all(),
                        write_classes: DocClass::all(),
                        project_root: None,
                    },
                )]),
                false,
            )
            .with_credential(AuthenticatedCredential::Session(
                AuthSessionId::from_bytes([0xE9; 16]),
            )),
        );
        let budget = CallBudget {
            request: RequestId::from_bytes([0xE6; 16]),
            cancellation: Cancellation::default(),
            remaining: Duration::from_secs(5),
        };
        let account = AccountContext::new(auth.clone(), budget.clone());
        let guard = AuthorityGuard::new(
            budget.cancellation.clone(),
            None,
            Arc::new(ToggleLease(Arc::clone(&revoked))),
        );
        let fenced = SpaceContext::new(auth, rec.scope.clone(), budget)
            .unwrap()
            .with_canonical_effect(&account, guard)
            .unwrap();
        let effect = fenced.canonical_effect().cloned();

        // Slot 0: valid write persisting `v = 10`.
        let slot0 = BatchWriteIntent::from(PreparedWriteIntent {
            scope: rec.scope.clone(),
            active_epoch: epoch,
            idempotency: None,
            source_note_ids: Vec::new(),
            staged_bytes: 0,
            required_semantic_cut: None,
            execute: Box::new(|tx, item_ctx| {
                Box::pin(async move {
                    let BackendConn::Sqlite(conn) = tx else {
                        unreachable!()
                    };
                    sqlx::query("INSERT INTO batch_probe(v) VALUES (10)")
                        .execute(&mut **conn)
                        .await
                        .unwrap();
                    let seq = item_ctx.alloc_next_seq()?;
                    Ok(ItemCommitArtifacts {
                        command_id: "cmd_peer_ok_0".into(),
                        command_kind: "test_peer_ok".into(),
                        events: vec![BatchEventDraft {
                            space_seq: seq,
                            entity_type: "note".into(),
                            entity_id: NoteId::from_bytes([0xE7; 16]).to_string(),
                            op_kind: "edit".into(),
                            rev_id: RevisionId::from_bytes([0xE7; 16]),
                            lifecycle: Lifecycle::Active,
                            doc_class: Some(DocClass::UserDoc),
                            folder_effects: notarium_core::ports::FolderChangeEffects::none(),
                        }],
                        change_payload: None,
                        receipt_detail_blob: None,
                        receipt_sanitized_blob: Vec::new(),
                        receipt_owner_note_ids: Vec::new(),
                        response_bytes: vec![10],
                        receipt_only: false,
                    })
                })
            }),
        });
        // Slot 1: guarded write whose authority is revoked during its own savepoint.
        let staged_payload =
            crate::blobs::PreparedBlobSource::prepare(b"revoked-blob-payload", store.blob_codec())
                .unwrap();
        let staged_ticket = store
            .stage_blob_for_batch(&rec.scope, epoch, &staged_payload, None)
            .await
            .unwrap();
        let staged_pub_id = staged_ticket.publication_id().to_owned();
        let revoked_flip = Arc::clone(&revoked);
        let slot1 = BatchWriteIntent {
            prepared: PreparedWriteIntent {
                scope: rec.scope.clone(),
                active_epoch: epoch,
                idempotency: None,
                source_note_ids: Vec::new(),
                staged_bytes: staged_payload.raw_size,
                required_semantic_cut: None,
                execute: Box::new(move |tx, item_ctx| {
                    Box::pin(async move {
                        let BackendConn::Sqlite(conn) = tx else {
                            unreachable!()
                        };
                        sqlx::query("INSERT INTO batch_probe(v) VALUES (42)")
                            .execute(&mut **conn)
                            .await
                            .unwrap();
                        item_ctx.record_staged_ticket(staged_ticket);
                        revoked_flip.store(true, AtomicOrdering::SeqCst);
                        let seq = item_ctx.alloc_next_seq()?;
                        Ok(ItemCommitArtifacts {
                            command_id: "cmd_peer_revoke".into(),
                            command_kind: "test_peer_revoke".into(),
                            events: vec![BatchEventDraft {
                                space_seq: seq,
                                entity_type: "note".into(),
                                entity_id: NoteId::from_bytes([0xE8; 16]).to_string(),
                                op_kind: "edit".into(),
                                rev_id: RevisionId::from_bytes([0xE8; 16]),
                                lifecycle: Lifecycle::Active,
                                doc_class: Some(DocClass::UserDoc),
                                folder_effects: notarium_core::ports::FolderChangeEffects::none(),
                            }],
                            change_payload: None,
                            receipt_detail_blob: None,
                            receipt_sanitized_blob: Vec::new(),
                            receipt_owner_note_ids: Vec::new(),
                            response_bytes: vec![1],
                            receipt_only: false,
                        })
                    })
                }),
            },
            is_purge: false,
            room_wal: None,
            canonical_effect: effect,
        };
        // Slot 2: valid peer write that must NOT see slot 1's rolled-back row.
        let slot2 = BatchWriteIntent::from(PreparedWriteIntent {
            scope: rec.scope.clone(),
            active_epoch: epoch,
            idempotency: None,
            source_note_ids: Vec::new(),
            staged_bytes: 0,
            required_semantic_cut: None,
            execute: Box::new(move |tx, item_ctx| {
                Box::pin(async move {
                    let BackendConn::Sqlite(conn) = tx else {
                        unreachable!()
                    };
                    let seen: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM batch_probe")
                        .fetch_one(&mut **conn)
                        .await
                        .unwrap();
                    assert_eq!(
                        seen, 1,
                        "slot 2 must see only slot 0 after slot 1 savepoint rollback"
                    );
                    sqlx::query("INSERT INTO batch_probe(v) VALUES (20)")
                        .execute(&mut **conn)
                        .await
                        .unwrap();
                    let seq = item_ctx.alloc_next_seq()?;
                    Ok(ItemCommitArtifacts {
                        command_id: "cmd_peer_ok_2".into(),
                        command_kind: "test_peer_ok".into(),
                        events: vec![BatchEventDraft {
                            space_seq: seq,
                            entity_type: "note".into(),
                            entity_id: NoteId::from_bytes([0xEA; 16]).to_string(),
                            op_kind: "edit".into(),
                            rev_id: RevisionId::from_bytes([0xEA; 16]),
                            lifecycle: Lifecycle::Active,
                            doc_class: Some(DocClass::UserDoc),
                            folder_effects: notarium_core::ports::FolderChangeEffects::none(),
                        }],
                        change_payload: None,
                        receipt_detail_blob: None,
                        receipt_sanitized_blob: Vec::new(),
                        receipt_owner_note_ids: Vec::new(),
                        response_bytes: vec![20],
                        receipt_only: false,
                    })
                })
            }),
        });

        let outcome = {
            let mut guard = match &store.inner.sql {
                SqlDriverState::Sqlite { writer, .. } => writer.lock().await,
                SqlDriverState::Postgres { .. } => unreachable!(),
            };
            let conn = guard.as_mut().expect("open sqlite writer");
            let mut backend = BackendConn::Sqlite(conn);
            execute_batch_on_conn(
                &store,
                &mut backend,
                vec![slot0, slot1, slot2],
                &[],
                None,
                WriterConfig::default(),
                &WriterFaultState::default(),
            )
            .await
        };

        let BatchExecOutcome::Committed { slots, .. } = outcome else {
            panic!("expected Committed outcome with isolated savepoint rollback for revoked slot");
        };
        assert_eq!(slots.len(), 3);
        assert!(matches!(
            &slots[0],
            ItemOutcomeSlot::Succeeded { response_bytes, .. } if response_bytes == &[10]
        ));
        assert!(matches!(
            &slots[1],
            ItemOutcomeSlot::Failed(ItemFailure::Guard(PortError::Domain(
                DomainError::AccessDenied
            )))
        ));
        assert!(matches!(
            &slots[2],
            ItemOutcomeSlot::Succeeded { response_bytes, .. } if response_bytes == &[20]
        ));
        let values: Vec<i64> = store
            .with_write_tx(|tx| {
                Box::pin(async move {
                    let BackendConn::Sqlite(conn) = tx else {
                        unreachable!()
                    };
                    Ok(sqlx::query_scalar("SELECT v FROM batch_probe ORDER BY v")
                        .fetch_all(&mut **conn)
                        .await
                        .unwrap())
                })
            })
            .await
            .unwrap();
        assert_eq!(values, vec![10, 20]);
        let leaked_blob_path = DataRoot::new(&root).blob(&space_id, &staged_pub_id);
        assert!(
            !leaked_blob_path.exists(),
            "revoked savepoint must not publish local CAS file at {}",
            leaked_blob_path.display()
        );

        // Startup orphan sweep MUST preserve live committed `<pub_id>.zst` files and unlink
        // uncommitted orphan `<pub_id>.zst` files without blocking on concurrent tickets.
        let live_payload =
            crate::blobs::PreparedBlobSource::prepare(b"revoked-blob-payload", store.blob_codec())
                .unwrap();
        let live_ticket = store
            .stage_blob_for_batch(&rec.scope, epoch, &live_payload, None)
            .await
            .unwrap();
        let live_pub_id = live_ticket.publication_id().to_owned();
        let live_blob_path = DataRoot::new(&root).blob(&space_id, &live_pub_id);
        let live_claim = crate::blobs::BlobReferenceClaim {
            ticket: live_ticket.clone(),
            owner_kind: crate::blobs::BlobOwnerKind::NoteRevision,
            owner_id: "note-live-cas-guard".to_owned(),
            owner_rev_id: "rev-live-cas-guard".to_owned(),
            resource_key: "note-live-cas-guard".to_owned(),
        };
        let scope_live = rec.scope.clone();
        store
            .with_write_tx(|tx| {
                Box::pin(async move {
                    crate::blobs::activate_and_bind_blob_ref_tx(
                        tx,
                        &scope_live,
                        epoch,
                        &live_claim,
                        SpaceSeq::new(3).unwrap(),
                    )
                    .await
                })
            })
            .await
            .unwrap();
        let (live_dirs, _) = store
            .publish_deferred_local_tickets_async(std::slice::from_ref(&live_ticket))
            .await
            .unwrap();
        store
            .flush_pending_local_dirs_async(&live_dirs)
            .await
            .unwrap();
        drop(live_ticket);
        assert!(
            live_blob_path.exists(),
            "committed live blob must exist at {}",
            live_blob_path.display()
        );

        let orphan_payload = crate::blobs::PreparedBlobSource::prepare(
            b"concurrent-orphan-blob",
            store.blob_codec(),
        )
        .unwrap();
        let orphan_ticket = store
            .stage_blob_for_batch(&rec.scope, epoch, &orphan_payload, None)
            .await
            .unwrap();
        let orphan_pub_id = orphan_ticket.publication_id().to_owned();
        let orphan_blob_path = DataRoot::new(&root).blob(&space_id, &orphan_pub_id);
        let (orphan_dirs, _) = store
            .publish_deferred_local_tickets_async(std::slice::from_ref(&orphan_ticket))
            .await
            .unwrap();
        store
            .flush_pending_local_dirs_async(&orphan_dirs)
            .await
            .unwrap();
        assert!(orphan_blob_path.exists());
        let removed = store.sweep_local_cas_orphans_on_startup().await.unwrap();
        assert_eq!(removed, 1);
        assert!(
            live_blob_path.exists(),
            "startup orphan sweep must preserve live committed local CAS blob at {}",
            live_blob_path.display()
        );
        assert!(
            !orphan_blob_path.exists(),
            "startup orphan sweep must unlink uncatalogued orphan blob at {}",
            orphan_blob_path.display()
        );
        drop(orphan_ticket);

        // Late revocation arriving AFTER slot 0 completes its savepoint (during
        // a peer slot before outer COMMIT) must roll back the entire batch and
        // never commit the revoked slot.
        let late_revoked = Arc::new(AtomicBool::new(false));
        let late_guard = AuthorityGuard::new(
            Cancellation::default(),
            None,
            Arc::new(ToggleLease(Arc::clone(&late_revoked))),
        );
        let guarded_write = || BatchWriteIntent {
            prepared: PreparedWriteIntent {
                scope: rec.scope.clone(),
                active_epoch: epoch,
                idempotency: None,
                source_note_ids: Vec::new(),
                staged_bytes: 0,
                required_semantic_cut: None,
                execute: Box::new(|tx, item_ctx| {
                    Box::pin(async move {
                        let BackendConn::Sqlite(conn) = tx else {
                            unreachable!()
                        };
                        sqlx::query("INSERT INTO batch_probe(v) VALUES (30)")
                            .execute(&mut **conn)
                            .await
                            .unwrap();
                        let seq = item_ctx.alloc_next_seq()?;
                        Ok(ItemCommitArtifacts {
                            command_id: "cmd_late_revoked_0".into(),
                            command_kind: "test_late_revoked".into(),
                            events: vec![BatchEventDraft {
                                space_seq: seq,
                                entity_type: "note".into(),
                                entity_id: NoteId::from_bytes([0xEB; 16]).to_string(),
                                op_kind: "edit".into(),
                                rev_id: RevisionId::from_bytes([0xEB; 16]),
                                lifecycle: Lifecycle::Active,
                                doc_class: Some(DocClass::UserDoc),
                                folder_effects: notarium_core::ports::FolderChangeEffects::none(),
                            }],
                            change_payload: None,
                            receipt_detail_blob: None,
                            receipt_sanitized_blob: Vec::new(),
                            receipt_owner_note_ids: Vec::new(),
                            response_bytes: vec![30],
                            receipt_only: false,
                        })
                    })
                }),
            },
            is_purge: false,
            room_wal: None,
            canonical_effect: Some(late_guard.clone()),
        };
        let late_revoked_trigger = Arc::clone(&late_revoked);
        let late_slot1 = BatchWriteIntent::from(PreparedWriteIntent {
            scope: rec.scope.clone(),
            active_epoch: epoch,
            idempotency: None,
            source_note_ids: Vec::new(),
            staged_bytes: 0,
            required_semantic_cut: None,
            execute: Box::new(move |tx, item_ctx| {
                Box::pin(async move {
                    // Simulate slot 0 losing authority while a peer runs.
                    late_revoked_trigger.store(true, Ordering::SeqCst);
                    let BackendConn::Sqlite(conn) = tx else {
                        unreachable!()
                    };
                    sqlx::query("INSERT INTO batch_probe(v) VALUES (40)")
                        .execute(&mut **conn)
                        .await
                        .unwrap();
                    let seq = item_ctx.alloc_next_seq()?;
                    Ok(ItemCommitArtifacts {
                        command_id: "cmd_late_peer_1".into(),
                        command_kind: "test_late_peer".into(),
                        events: vec![BatchEventDraft {
                            space_seq: seq,
                            entity_type: "note".into(),
                            entity_id: NoteId::from_bytes([0xEC; 16]).to_string(),
                            op_kind: "edit".into(),
                            rev_id: RevisionId::from_bytes([0xEC; 16]),
                            lifecycle: Lifecycle::Active,
                            doc_class: Some(DocClass::UserDoc),
                            folder_effects: notarium_core::ports::FolderChangeEffects::none(),
                        }],
                        change_payload: None,
                        receipt_detail_blob: None,
                        receipt_sanitized_blob: Vec::new(),
                        receipt_owner_note_ids: Vec::new(),
                        response_bytes: vec![40],
                        receipt_only: false,
                    })
                })
            }),
        });
        // A conflict observed inside the batch can name a revision that
        // disappears along with the revoked write.
        let conflicting_write = || {
            BatchWriteIntent::from(PreparedWriteIntent {
                scope: rec.scope.clone(),
                active_epoch: epoch,
                idempotency: None,
                source_note_ids: Vec::new(),
                staged_bytes: 0,
                required_semantic_cut: None,
                execute: Box::new(|tx, _| {
                    Box::pin(async move {
                        let BackendConn::Sqlite(conn) = tx else {
                            unreachable!()
                        };
                        let seen: i64 =
                            sqlx::query_scalar("SELECT v FROM batch_probe WHERE v = 30")
                                .fetch_one(&mut **conn)
                                .await
                                .unwrap();
                        assert_eq!(seen, 30);
                        Err(DomainError::RevisionConflict {
                            current: RevisionId::from_bytes([0xEB; 16]),
                            lineage: None,
                        }
                        .into())
                    })
                }),
            })
        };
        let single = |intent| {
            let (reply_tx, reply_rx) = oneshot::channel();
            let reservation = QueueReservation {
                _bytes: StagedByteReservation {
                    limiter: Arc::clone(&store.inner.writer().unwrap().byte_limiter),
                    bytes: 0,
                },
                _space: None,
            };
            (
                QueuedWriteEntry::Single {
                    intent,
                    reservation,
                    reply_tx,
                },
                reply_rx,
            )
        };
        // Lose the commit response after an actual rollback. Only the slot
        // whose savepoint succeeded can have an unknown effect.
        let faults = WriterFaultState::default();
        faults
            .rollback_commit_response_once
            .store(true, Ordering::SeqCst);
        let (first, original) = single(guarded_write());
        let (second, conflict) = single(conflicting_write());
        flush_single_batch(
            &store.inner,
            vec![first, second],
            WriterConfig::default(),
            &faults,
        )
        .await;
        assert!(matches!(
            original.await.unwrap(),
            Err(PortError::Internal(f)) if f.effect() == notarium_core::error::CommitEffect::Unknown
        ));
        let unknown_peer = conflict.await.unwrap().err().unwrap();

        // The last slot observes the shared revocation before the outer
        // commit check catches the first slot. Both have their own refusal.
        let (first, late) = single(guarded_write());
        let (second, conflict) = single(conflicting_write());
        let (third, peer) = single(late_slot1);
        let (fourth, early) = single(guarded_write());
        flush_single_batch(
            &store.inner,
            vec![first, second, third, fourth],
            WriterConfig::default(),
            &faults,
        )
        .await;
        let early = early.await.unwrap().err().unwrap();
        assert_eq!(
            (unknown_peer.code(), early.code()),
            ("unavailable", DomainError::AccessDenied.code())
        );
        assert_eq!(early, PortError::Domain(DomainError::AccessDenied));
        assert_eq!(late.await.unwrap().err().unwrap(), early);
        for error in [
            unknown_peer,
            conflict.await.unwrap().err().unwrap(),
            peer.await.unwrap().err().unwrap(),
        ] {
            assert!(matches!(
                error,
                PortError::Unavailable(failure)
                    if failure.effect() == notarium_core::error::CommitEffect::NotCommitted
                        && matches!(failure.retry(), notarium_core::error::RetryAdvice::After(_))
            ));
        }
        let values_after_late: Vec<i64> = store
            .with_write_tx(|tx| {
                Box::pin(async move {
                    let BackendConn::Sqlite(conn) = tx else {
                        unreachable!()
                    };
                    Ok(sqlx::query_scalar("SELECT v FROM batch_probe ORDER BY v")
                        .fetch_all(&mut **conn)
                        .await
                        .unwrap())
                })
            })
            .await
            .unwrap();
        assert_eq!(
            values_after_late,
            vec![10, 20],
            "late pre-commit revocation must roll back all writes"
        );

        drop(store);
        runtime.shutdown().await.unwrap();
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn rejected_batch_outcome_returns_rejected_slots_preserving_conn_clean() {
        for expected_clean in [true, false] {
            let slots = vec![
                ItemOutcomeSlot::Succeeded {
                    response_bytes: vec![1],
                    has_idempotency: true,
                    replayed: false,
                    delivery_taint: None,
                },
                ItemOutcomeSlot::Succeeded {
                    response_bytes: vec![2],
                    has_idempotency: true,
                    replayed: false,
                    delivery_taint: None,
                },
            ];
            let rejected = HashMap::from([(
                0usize,
                DomainError::validation(ValidationReason::CursorStale).into(),
            )]);
            let outcome = rejected_batch_outcome(slots, rejected, &BTreeMap::new(), expected_clean);
            let BatchExecOutcome::RejectedSlots {
                slots,
                space_effective_cuts,
                conn_clean,
            } = outcome
            else {
                panic!("expected RejectedSlots outcome for rolled-back batch");
            };
            assert_eq!(conn_clean, expected_clean);
            assert!(space_effective_cuts.is_empty());
            assert_eq!(slots.len(), 2);
            assert!(matches!(
                &slots[0],
                ItemOutcomeSlot::Failed(ItemFailure::Guard(PortError::Domain(
                    DomainError::ValidationFailed { diagnostic }
                ))) if diagnostic.reason == ValidationReason::CursorStale
            ));
            assert!(matches!(
                &slots[1],
                ItemOutcomeSlot::Failed(ItemFailure::Command(PortError::Unavailable(failure)))
                    if failure.effect() == notarium_core::error::CommitEffect::NotCommitted
                        && matches!(failure.retry(), notarium_core::error::RetryAdvice::After(_))
            ));
        }
    }
}
