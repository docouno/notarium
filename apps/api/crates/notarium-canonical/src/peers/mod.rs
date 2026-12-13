pub mod archive_export;
pub mod archive_import;
pub mod archive_uploads;
mod fence;
mod job_queue;

use job_queue::{RUNNABLE_ARCHIVE_SCOPES, candidate_sql};
mod admission;
#[cfg(test)]
mod job_queue_tests;
mod wal;

pub(crate) use admission::list_fenced_collab_leases_tx;
pub use admission::{
    ActiveRoomFacts, FencedCollabRecovery, NoteCollabAdmission, NoteCollabAdmissionMeta,
};
use archive_import::{ArchiveAdmission, check_admission};
use fence::RoomTransition;
use std::{
    collections::{BTreeSet, VecDeque},
    sync::Mutex as StdMutex,
    time::{Duration, Instant},
};
use wal::{PendingWalBatch, append_collab_updates_impl};

use notarium_core::{
    DomainError,
    auth::{EngineAuthContext, JobDelegation, ResourceFacts, Space, SpaceLifecycle},
    classes::DocClass,
    error::{PortError, ValidationReason},
    ids::{
        ArtifactId, ContentDigest, EffectiveReadId, HistoryIncarnation, JobId, LeaseEpoch,
        LineageEpoch, ModelProfileId, NoteId, PrincipalId, ProjectionGeneration, RevisionId,
        SpaceId, SpaceSeq,
    },
    model::{HistoryScope, Lifecycle, SnapshotCut},
    ports::{
        CallBudget, CancelJob, CommandSeqRange, Committed, ContentJob, ContentJobKind,
        ContentJobPort, ImportDiagnostic, JobQuery, JobState, Mutation, PageLimit, PortFuture,
        ServiceAuthority, ServicePurpose, SpaceContext,
    },
    query::{CursorPage, EffectiveRead, KeysetCursor, ReadRequest, SortCell, SortTuple},
    receipt::{CausalBasis, MutationReceiptToken, ReceiptSet},
    value::{ExactNumber, ScalarValue},
};
use serde::{Deserialize, Serialize};
use sqlx::Row;

use crate::{
    CanonicalStore,
    blobs::{BlobOwnerKind, BlobReferenceClaim, activate_and_bind_blob_ref_tx},
    changes::{
        ChangedNoteSummaryV1, EffectBodyV1, StoredAwaitReasonV1, build_effect_payload_draft,
    },
    codec::{
        MAX_MSGPACK_DECODE_BYTES, NoteRevisionMetadata, RevisionMetadataEnvelope,
        RevisionMetadataPayload, decode_msgpack_bounded, doc_class_to_db, encode_msgpack,
        encode_timestamp_parts, evaluate_fields_with_schema, i64_to_space_seq,
        internal_not_committed, new_prefixed_hex_id, new_revision_id, now_unix_ms,
        now_utc_timestamp, unavailable_retryable,
    },
    domain::{
        common::{
            BatchNoteHead, FolderAncestryCache, NoteHeadRow, build_resource_facts_tx,
            derive_command_identity_spec, load_current_space_schema_tx, load_note_head_row_tx,
            note_rank_version_digest, validate_mutation_identity,
        },
        notes::{
            analyze_and_prepare_carrier_async, changed_revision_fields_tx,
            enforce_room_frontmatter_unchanged_with_header,
        },
    },
    runtime::{
        CanonicalInner, SpaceRecord, insert_revision_row, is_note_purge_fenced_tx,
        load_space_record, load_space_record_for_update_opt,
    },
    sql_exec::BackendConn,
    writer::{BatchEventDraft, ItemCommitArtifacts, PreparedWriteIntent, RoomWalAdmission},
};

const MAX_RETAINED_JOB_READS: usize = 1024;
const JOB_READ_TTL: Duration = Duration::from_secs(300);

#[derive(Clone, Debug)]
struct RetainedJobRead {
    id: EffectiveReadId,
    scope: HistoryScope,
    principal: PrincipalId,
    caller_mask: i32,
    fingerprint: ContentDigest,
    base_cut: SpaceSeq,
    progress_digest: Option<ContentDigest>,
    states: Vec<JobState>,
    limit: PageLimit,
    created_at: Instant,
}

#[derive(Default)]
pub(crate) struct JobReadRegistry {
    entries: StdMutex<VecDeque<RetainedJobRead>>,
}

impl JobReadRegistry {
    fn register(&self, entry: RetainedJobRead) {
        let mut guard = self.entries.lock().expect("job read registry mutex");
        let now = Instant::now();
        while guard
            .front()
            .is_some_and(|front| now.saturating_duration_since(front.created_at) > JOB_READ_TTL)
        {
            guard.pop_front();
        }
        while guard.len() >= MAX_RETAINED_JOB_READS {
            guard.pop_front();
        }
        guard.push_back(entry);
    }

    fn get(&self, id: &EffectiveReadId) -> Option<RetainedJobRead> {
        let mut guard = self.entries.lock().expect("job read registry mutex");
        let now = Instant::now();
        while guard
            .front()
            .is_some_and(|front| now.saturating_duration_since(front.created_at) > JOB_READ_TTL)
        {
            guard.pop_front();
        }
        guard.iter().find(|e| e.id == *id).cloned()
    }

    pub(crate) fn remove_space(&self, space_id: &SpaceId) {
        let mut guard = self.entries.lock().expect("job read registry mutex");
        guard.retain(|e| e.scope.space_id != *space_id);
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "kind", content = "data", rename_all = "snake_case")]
enum StoredJobPayloadV1 {
    Import { artifact: ArtifactId },
    Export { notes: Vec<NoteId>, encrypted: bool },
    ExportSpace { encrypted: bool },
    Backup,
    Restore { artifact: ArtifactId },
    Reindex,
    Reembed { model: ModelProfileId },
}

impl From<ContentJobKind> for StoredJobPayloadV1 {
    fn from(k: ContentJobKind) -> Self {
        match k {
            ContentJobKind::Import { artifact } => Self::Import { artifact },
            ContentJobKind::Export { notes, encrypted } => Self::Export { notes, encrypted },
            ContentJobKind::ExportSpace { encrypted } => Self::ExportSpace { encrypted },
            ContentJobKind::Backup => Self::Backup,
            ContentJobKind::Restore { artifact } => Self::Restore { artifact },
            ContentJobKind::Reindex => Self::Reindex,
            ContentJobKind::Reembed { model } => Self::Reembed { model },
        }
    }
}

impl From<StoredJobPayloadV1> for ContentJobKind {
    fn from(w: StoredJobPayloadV1) -> Self {
        match w {
            StoredJobPayloadV1::Import { artifact } => Self::Import { artifact },
            StoredJobPayloadV1::Export { notes, encrypted } => Self::Export { notes, encrypted },
            StoredJobPayloadV1::ExportSpace { encrypted } => Self::ExportSpace { encrypted },
            StoredJobPayloadV1::Backup => Self::Backup,
            StoredJobPayloadV1::Restore { artifact } => Self::Restore { artifact },
            StoredJobPayloadV1::Reindex => Self::Reindex,
            StoredJobPayloadV1::Reembed { model } => Self::Reembed { model },
        }
    }
}

const DELEGATED_PAYLOAD_TAG: &[u8] = b"NJ2\0";

#[derive(Serialize, Deserialize)]
struct DelegatedJobPayload<T = StoredJobPayloadV1> {
    input: T,
    delegation: JobDelegation,
}

/// SQL read limit including the historical tag before the bounded MessagePack body.
pub const MAX_JOB_WIRE_BYTES: usize = MAX_MSGPACK_DECODE_BYTES + DELEGATED_PAYLOAD_TAG.len();

fn encode_job_payload(value: &impl Serialize) -> Result<Vec<u8>, PortError> {
    crate::codec::encode_msgpack_bounded::<MAX_MSGPACK_DECODE_BYTES>(value, "encode_job_payload")?
        .ok_or_else(|| DomainError::validation(ValidationReason::BudgetExceeded).into())
}

fn decode_job_payload(
    bytes: &[u8],
) -> Result<(StoredJobPayloadV1, Option<JobDelegation>), PortError> {
    if let Some(bytes) = bytes.strip_prefix(DELEGATED_PAYLOAD_TAG) {
        let payload: DelegatedJobPayload = decode_msgpack_bounded(bytes, MAX_MSGPACK_DECODE_BYTES)?;
        Ok((payload.input, Some(payload.delegation)))
    } else {
        Ok((
            decode_msgpack_bounded(bytes, MAX_MSGPACK_DECODE_BYTES)?,
            None,
        ))
    }
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum StoredJobStateV1 {
    Queued,
    Running,
    Succeeded,
    Failed,
    Cancelled,
}

impl From<JobState> for StoredJobStateV1 {
    fn from(s: JobState) -> Self {
        match s {
            JobState::Queued => Self::Queued,
            JobState::Running => Self::Running,
            JobState::Succeeded => Self::Succeeded,
            JobState::Failed => Self::Failed,
            JobState::Cancelled => Self::Cancelled,
        }
    }
}

impl From<StoredJobStateV1> for JobState {
    fn from(s: StoredJobStateV1) -> Self {
        match s {
            StoredJobStateV1::Queued => Self::Queued,
            StoredJobStateV1::Running => Self::Running,
            StoredJobStateV1::Succeeded => Self::Succeeded,
            StoredJobStateV1::Failed => Self::Failed,
            StoredJobStateV1::Cancelled => Self::Cancelled,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct StoredContentJobV1 {
    id: JobId,
    kind: StoredJobPayloadV1,
    state: StoredJobStateV1,
    completed_units: u64,
    total_units: Option<u64>,
    lease: LeaseEpoch,
    artifacts: Vec<ArtifactId>,
}

impl From<&ContentJob> for StoredContentJobV1 {
    fn from(j: &ContentJob) -> Self {
        Self {
            id: j.id.clone(),
            kind: j.kind.clone().into(),
            state: j.state.into(),
            completed_units: j.completed_units,
            total_units: j.total_units,
            lease: j.lease,
            artifacts: j.artifacts.clone(),
        }
    }
}

impl From<StoredContentJobV1> for ContentJob {
    fn from(w: StoredContentJobV1) -> Self {
        Self {
            id: w.id,
            kind: w.kind.into(),
            state: w.state.into(),
            completed_units: w.completed_units,
            total_units: w.total_units,
            lease: w.lease,
            artifacts: w.artifacts,
            import_diagnostic: None,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct StoredCommittedJobV1 {
    value: StoredContentJobV1,
    receipt: MutationReceiptToken,
}

impl StoredCommittedJobV1 {
    fn into_committed(self, replayed: bool) -> Committed<ContentJob> {
        Committed {
            value: self.value.into(),
            receipt: self.receipt,
            replayed,
        }
    }
}

/// Canonical worker lease claim returned by [`CanonicalStore::claim_next_job`].
#[derive(Clone, Debug)]
pub struct ClaimedContentJob {
    pub job: ContentJob,
    pub lease_owner: String,
    pub lease_until_ms: i64,
    pub attempts: u64,
    pub payload_erased_by_purge: bool,
}

/// Archive job classes that the background scheduler can admit independently.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum ArchiveJobClass {
    Import,
    Export,
}

#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub struct ArchiveCleanupCursor {
    time: i64,
    space: String,
    artifact: String,
    skipped: i64,
    // Keep the first page's expiry cutoff or last upload key across slow
    // storage operations, including pages made entirely of unreadable rows.
    through_ms: i64,
    last_upload: Option<(String, String)>,
}

impl ArchiveCleanupCursor {
    fn start(through_ms: i64) -> Self {
        Self {
            time: i64::MIN,
            space: String::new(),
            artifact: String::new(),
            skipped: 0,
            through_ms,
            last_upload: None,
        }
    }

    // Both queues sort by the first three columns. Only offset past unreadable
    // keys since the last usable key. Those rows stay in the journal even when
    // the worker deletes every healthy row on this page.
    fn advance(
        &mut self,
        key: Result<(i64, String, String), sqlx::Error>,
    ) -> Result<(), sqlx::Error> {
        let (time, space, artifact) = key.inspect_err(|_| self.skipped += 1)?;
        self.time = time;
        self.space = space;
        self.artifact = artifact;
        self.skipped = 0;
        Ok(())
    }
}

impl ArchiveJobClass {
    fn as_db(self) -> &'static str {
        match self {
            Self::Import => "import",
            Self::Export => "export",
        }
    }
}

/// Terminal worker job completion outcome passed to [`CanonicalStore::complete_job`].
#[derive(Clone, Debug)]
pub enum JobCompletionOutcome {
    Exported(archive_export::ExportPublication),
    ImportRejected(ImportDiagnostic),
    Succeeded {
        completed_units: u64,
        total_units: Option<u64>,
        artifacts: Vec<ArtifactId>,
        result_msgpack: Option<Vec<u8>>,
    },
    Failed {
        completed_units: u64,
        total_units: Option<u64>,
        error_ref: ContentDigest,
    },
}

enum JobSettlement {
    Ordinary(JobCompletionOutcome),
    Delegated(JobCompletionOutcome, archive_import::ArchiveCommitAuthority),
    RejectedArchive(ContentDigest),
}

/// Persistent collaborative room state stored in `collab_sessions`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CollabRoomState {
    Closed,
    Active,
    Fenced,
}

impl CollabRoomState {
    fn from_db(raw: &str) -> Result<Self, PortError> {
        match raw {
            "closed" => Ok(Self::Closed),
            "active" => Ok(Self::Active),
            "fenced" => Ok(Self::Fenced),
            other => Err(internal_not_committed(
                "corrupt_collab_room_state",
                format!("unknown collab room_state '{other}'"),
            )),
        }
    }

    fn as_db(self) -> &'static str {
        match self {
            Self::Closed => "closed",
            Self::Active => "active",
            Self::Fenced => "fenced",
        }
    }
}

/// Canonical `collab_sessions` row summary.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CollabSessionRecord {
    pub note: NoteId,
    pub lease_epoch: LeaseEpoch,
    pub lineage_epoch: LineageEpoch,
    pub carrier_rev_id: RevisionId,
    pub yrs_snapshot_blob: Option<Vec<u8>>,
    pub yrs_snapshot_digest: Option<ContentDigest>,
    /// Inclusive (lease, update sequence) already represented by the snapshot.
    pub snapshot_coverage: Option<(LeaseEpoch, u64)>,
    /// The canonical carrier still requires reconciliation with collaborative state.
    pub carrier_dirty: bool,
    pub room_state: CollabRoomState,
    pub owner_id: Option<String>,
    pub updated_seq: SpaceSeq,
}

/// Single ordered entry in `collab_update_log`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CollabUpdateEntry {
    pub lease_epoch: LeaseEpoch,
    pub update_seq: u64,
    pub update_bytes: Vec<u8>,
    pub created_at_ms: i64,
}

/// Full persisted snapshot of a note's collaborative session and uncompacted update log.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CollabSessionSnapshot {
    pub session: CollabSessionRecord,
    pub updates: Vec<CollabUpdateEntry>,
}

/// Input specification for opening or recovering a live collaborative session.
#[derive(Clone, Debug)]
pub struct OpenCollabSession {
    pub scope: HistoryScope,
    pub note: NoteId,
    pub owner_id: String,
    pub expected_carrier_rev: RevisionId,
    pub expected_lease: Option<LeaseEpoch>,
    pub expected_lineage: Option<LineageEpoch>,
    pub initial_yrs_snapshot: Option<Vec<u8>>,
    pub allow_fenced_recovery: bool,
}

/// Input specification for appending an incremental Yrs update under an active room lease (test-only seam).
#[cfg(any(test, feature = "test-support"))]
#[derive(Clone, Debug)]
pub struct AppendCollabUpdate {
    pub scope: HistoryScope,
    pub note: NoteId,
    pub owner_id: String,
    pub expected_lease: LeaseEpoch,
    pub expected_lineage: LineageEpoch,
    pub update_seq: u64,
    pub update_bytes: Vec<u8>,
}

/// A peer's newly accepted edit. The authorization context is used in the writer
/// transaction and is never persisted with the WAL row.
#[derive(Clone, Debug)]
pub struct RoomWalEntry {
    pub update_seq: u64,
    pub update_bytes: Vec<u8>,
    pub auth: EngineAuthContext,
}

/// Ordered updates from one room. An exact retry resolves ambiguous commits.
#[derive(Clone, Debug)]
pub struct AppendCollabUpdates {
    pub scope: HistoryScope,
    pub note: NoteId,
    pub owner_id: String,
    pub expected_lease: LeaseEpoch,
    pub expected_lineage: LineageEpoch,
    pub updates: Vec<RoomWalEntry>,
}

/// Revocable writer credentials and service-only recovery of a durable room
/// have separate authority. Recovery is limited to settling accepted edits.
#[derive(Clone, Debug)]
pub enum CollabSettlementActor {
    Writer(Box<EngineAuthContext>),
    Recovery { authority: ServiceAuthority },
}

impl CollabSettlementActor {
    pub fn writer(auth: EngineAuthContext) -> Self {
        Self::Writer(Box::new(auth))
    }
}

/// Optional canonical carrier settlement written during collaborative checkpoint or room close.
#[derive(Clone, Debug)]
pub struct CollabCarrierSettlement {
    pub actor: CollabSettlementActor,
    pub carrier: String,
}

/// Input specification for checkpointing an active collaborative session.
#[derive(Clone, Debug)]
pub struct CheckpointCollabSession {
    pub scope: HistoryScope,
    pub note: NoteId,
    pub owner_id: String,
    pub expected_lease: LeaseEpoch,
    pub expected_lineage: LineageEpoch,
    pub yrs_snapshot: Vec<u8>,
    pub compacted_through_update_seq: Option<u64>,
    pub carrier_settlement: Option<CollabCarrierSettlement>,
    pub unchanged_carrier_digest: Option<ContentDigest>,
}

/// Input specification for closing an active or fenced collaborative session cleanly.
#[derive(Clone, Debug)]
pub struct CloseCollabSession {
    pub scope: HistoryScope,
    pub note: NoteId,
    pub owner_id: Option<String>,
    pub expected_lease: LeaseEpoch,
    pub expected_lineage: LineageEpoch,
    pub final_yrs_snapshot: Option<Vec<u8>>,
    /// Inclusive prefix covered by the supplied final snapshot in this room lease.
    pub compacted_through_update_seq: Option<u64>,
    pub carrier_settlement: Option<CollabCarrierSettlement>,
    pub unchanged_carrier_digest: Option<ContentDigest>,
}

/// Detaches an active owner without changing the durable snapshot or WAL.
#[derive(Clone, Debug)]
pub struct FenceCollabSession {
    pub scope: HistoryScope,
    pub note: NoteId,
    pub owner_id: String,
    pub expected_lease: LeaseEpoch,
    pub expected_lineage: LineageEpoch,
}

impl ContentJobPort for CanonicalStore {
    fn create_job(
        &self,
        ctx: SpaceContext,
        request: Mutation<ContentJobKind>,
    ) -> PortFuture<'_, Committed<ContentJob>> {
        let store = self.clone();
        Box::pin(async move { create_job_impl(&store, ctx, request, None).await })
    }

    fn get_job(&self, ctx: SpaceContext, job: JobId) -> PortFuture<'_, ContentJob> {
        let store = self.clone();
        Box::pin(async move { get_job_impl(&store, ctx, job).await })
    }

    fn list_jobs(
        &self,
        ctx: SpaceContext,
        request: ReadRequest<JobQuery, JobId>,
    ) -> PortFuture<'_, CursorPage<ContentJob, JobId>> {
        let store = self.clone();
        Box::pin(async move { list_jobs_impl(&store, ctx, request).await })
    }

    fn cancel_job(
        &self,
        ctx: SpaceContext,
        request: Mutation<CancelJob>,
    ) -> PortFuture<'_, Committed<ContentJob>> {
        let store = self.clone();
        Box::pin(async move { cancel_job_impl(&store, ctx, request).await })
    }
}

fn archive_scope(space: String, history: Vec<u8>) -> Result<HistoryScope, PortError> {
    let history = history
        .try_into()
        .map_err(|_| internal_not_committed("archive_job_scope", "invalid history incarnation"))?;
    Ok(HistoryScope {
        space_id: SpaceId::parse(&space)?,
        incarnation: HistoryIncarnation::from_bytes(history),
    })
}

pub struct ArchiveScopePage {
    pub scopes: Vec<HistoryScope>,
    pub next: Option<SpaceId>,
}

impl CanonicalStore {
    /// The next bounded page of visited Spaces, with currently runnable scopes.
    pub async fn archive_job_scopes(
        &self,
        budget: &CallBudget,
        class: ArchiveJobClass,
        after: Option<&SpaceId>,
        limit: PageLimit,
    ) -> Result<ArchiveScopePage, PortError> {
        let after = after.map_or("", SpaceId::as_str).to_owned();
        self.with_read_tx_budget(Some(budget), |tx| {
            Box::pin(async move {
                let now = job_clock_ms(tx).await?;
                macro_rules! read {
                    ($conn:expr) => {
                        sqlx::query_as(RUNNABLE_ARCHIVE_SCOPES)
                            .bind(after)
                            .bind(i64::from(limit.get()))
                            .bind(class.as_db())
                            .bind(now)
                            .fetch_all(&mut **$conn)
                            .await
                    };
                }
                let rows: Vec<(String, Option<Vec<u8>>)> = match tx {
                    BackendConn::Sqlite(conn) => read!(conn),
                    BackendConn::Postgres(conn) => read!(conn),
                }
                .map_err(|err| crate::runtime::pg_read_error("archive_job_scopes", err))?;
                let next = if rows.len() == usize::from(limit.get()) {
                    rows.last()
                        .map(|(space, _)| SpaceId::parse(space))
                        .transpose()?
                } else {
                    None
                };
                let scopes = rows
                    .into_iter()
                    .filter_map(|(space, history)| {
                        history.map(|history| archive_scope(space, history))
                    })
                    .collect::<Result<Vec<_>, _>>()?;
                Ok(ArchiveScopePage { scopes, next })
            })
        })
        .await
    }

    /// Archived and closing Spaces can still own outstanding physical retirement work.
    pub async fn archive_gc_scopes(
        &self,
        budget: &CallBudget,
        after: Option<&SpaceId>,
        limit: PageLimit,
    ) -> Result<Vec<HistoryScope>, PortError> {
        let after = after.map_or("", SpaceId::as_str).to_owned();
        self.with_read_tx_budget(Some(budget), |tx| {
            Box::pin(async move {
                const SQL: &str = "SELECT space_id, history_incarnation FROM spaces
                     WHERE space_id>$1 ORDER BY space_id LIMIT $2";
                macro_rules! read {
                    ($conn:expr) => {
                        sqlx::query_as(SQL)
                            .bind(after)
                            .bind(i64::from(limit.get()))
                            .fetch_all(&mut **$conn)
                            .await
                    };
                }
                let rows: Vec<(String, Vec<u8>)> = match tx {
                    BackendConn::Sqlite(conn) => read!(conn),
                    BackendConn::Postgres(conn) => read!(conn),
                }
                .map_err(|err| crate::runtime::pg_read_error("archive_gc_scopes", err))?;
                rows.into_iter()
                    .map(|(space, history)| archive_scope(space, history))
                    .collect()
            })
        })
        .await
    }

    /// Claims the next queued or expired-lease content job in `scope`, advancing `lease_epoch`
    /// and emitting an observable job edit change.
    pub async fn claim_next_job(
        &self,
        budget: &CallBudget,
        scope: &HistoryScope,
        worker_id: &str,
        lease_duration: Duration,
    ) -> Result<Option<ClaimedContentJob>, PortError> {
        claim_next_job_impl(self, budget, scope, worker_id, lease_duration, None).await
    }

    /// Claims a job only for an archive class for which the caller has capacity.
    pub async fn claim_next_archive_job(
        &self,
        budget: &CallBudget,
        scope: &HistoryScope,
        worker_id: &str,
        lease_duration: Duration,
        class: ArchiveJobClass,
    ) -> Result<Option<ClaimedContentJob>, PortError> {
        claim_next_job_impl(self, budget, scope, worker_id, lease_duration, Some(class)).await
    }

    /// Loads persisted credential facts. The caller must revalidate them with
    /// the control authority before any deferred effect or artifact read.
    pub async fn archive_job_delegation(
        &self,
        budget: &CallBudget,
        scope: &HistoryScope,
        id: &JobId,
    ) -> Result<Option<JobDelegation>, PortError> {
        let scope = scope.clone();
        let id = id.clone();
        self.with_read_tx_budget(Some(budget), |tx| {
            Box::pin(async move {
                load_space_record(tx, &scope.space_id)
                    .await?
                    .scope
                    .check(&scope)?;
                let sql = "SELECT payload_msgpack FROM content_jobs
                    WHERE space_id = $1 AND job_id = $2 AND payload_erased_by_purge = 0
                      AND job_kind IN ('import', 'export') AND length(payload_msgpack) <= $3";
                let bytes: Option<Vec<u8>> = match tx {
                    BackendConn::Sqlite(conn) => sqlx::query_scalar(sql)
                        .bind(scope.space_id.as_str())
                        .bind(id.as_str())
                        .bind(MAX_JOB_WIRE_BYTES as i64)
                        .fetch_optional(&mut **conn)
                        .await
                        .map_err(|err| {
                            internal_not_committed("sqlite_archive_job_delegation", err.to_string())
                        })?,
                    BackendConn::Postgres(conn) => sqlx::query_scalar(sql)
                        .bind(scope.space_id.as_str())
                        .bind(id.as_str())
                        .bind(MAX_JOB_WIRE_BYTES as i64)
                        .fetch_optional(&mut **conn)
                        .await
                        .map_err(|err| {
                            crate::runtime::pg_read_error("pg_archive_job_delegation", err)
                        })?,
                }
                .flatten();
                let Some(bytes) = bytes else {
                    return Ok(None);
                };
                let (_, delegation) = decode_job_payload(&bytes)?;
                if let Some(delegation) = &delegation {
                    delegation.scope().check(&scope)?;
                }
                Ok(delegation)
            })
        })
        .await
    }

    /// Observe the current fence before starting another bounded unit of work.
    /// Final effects must also check the fence inside their write transaction.
    pub async fn check_archive_job_lease(
        &self,
        budget: &CallBudget,
        scope: &HistoryScope,
        id: &JobId,
        owner: &str,
        epoch: LeaseEpoch,
    ) -> Result<(), PortError> {
        let scope = scope.clone();
        let id = id.clone();
        let owner = owner.to_owned();
        self.with_read_tx_budget(Some(budget), |tx| {
            Box::pin(async move {
                let space = load_space_record(tx, &scope.space_id).await?;
                space.scope.check(&scope)?;
                let (_, _, erased, _) =
                    require_active_job_lease_tx(tx, &scope, &id, &owner, epoch).await?;
                if erased || space.space.lifecycle != SpaceLifecycle::Active {
                    return Err(DomainError::validation(ValidationReason::InvalidAuthority).into());
                }
                Ok(())
            })
        })
        .await
    }

    /// Renews an active worker lease and updates progress units without advancing `SpaceSeq`.
    #[allow(clippy::too_many_arguments)]
    pub async fn heartbeat_job_lease(
        &self,
        budget: &CallBudget,
        scope: &HistoryScope,
        job: &JobId,
        worker_id: &str,
        expected_lease: LeaseEpoch,
        lease_duration: Duration,
        completed_units: u64,
        total_units: Option<u64>,
    ) -> Result<ContentJob, PortError> {
        heartbeat_job_lease_impl(
            self,
            budget,
            scope,
            job,
            worker_id,
            expected_lease,
            lease_duration,
            completed_units,
            total_units,
            None,
        )
        .await
    }

    /// Archive renewals retain the delegated registration through settlement.
    pub async fn heartbeat_archive_job(
        &self,
        budget: &CallBudget,
        scope: &HistoryScope,
        claim: &ClaimedContentJob,
        lease_duration: Duration,
        progress: (u64, Option<u64>),
        authority: archive_import::ArchiveCommitAuthority,
    ) -> Result<ContentJob, PortError> {
        heartbeat_job_lease_impl(
            self,
            budget,
            scope,
            &claim.job.id,
            &claim.lease_owner,
            claim.job.lease,
            lease_duration,
            progress.0,
            progress.1,
            Some(authority),
        )
        .await
    }

    /// Completes a leased running job (`Succeeded` or `Failed`), advancing `lease_epoch` and `SpaceSeq`.
    pub async fn complete_job(
        &self,
        budget: &CallBudget,
        scope: &HistoryScope,
        job: &JobId,
        worker_id: &str,
        expected_lease: LeaseEpoch,
        outcome: JobCompletionOutcome,
    ) -> Result<Committed<ContentJob>, PortError> {
        complete_job_impl(
            self,
            budget,
            scope,
            (job, worker_id, expected_lease),
            JobSettlement::Ordinary(outcome),
        )
        .await
    }

    /// Complete a delegated archive job while retaining its registration
    /// through the canonical writer's commit, even if the waiter leaves.
    pub async fn complete_archive_job(
        &self,
        budget: &CallBudget,
        scope: &HistoryScope,
        claim: &ClaimedContentJob,
        outcome: JobCompletionOutcome,
        authority: archive_import::ArchiveCommitAuthority,
    ) -> Result<Committed<ContentJob>, PortError> {
        complete_job_impl(
            self,
            budget,
            scope,
            (&claim.job.id, &claim.lease_owner, claim.job.lease),
            JobSettlement::Delegated(outcome, authority),
        )
        .await
    }

    /// Record a sanitized failure for a current archive claim when its delegated
    /// authority cannot be admitted. The durable job retains its progress.
    pub async fn fail_unadmitted_archive_job(
        &self,
        budget: &CallBudget,
        scope: &HistoryScope,
        claim: &ClaimedContentJob,
        error_ref: ContentDigest,
    ) -> Result<(), PortError> {
        complete_job_impl(
            self,
            budget,
            scope,
            (&claim.job.id, &claim.lease_owner, claim.job.lease),
            JobSettlement::RejectedArchive(error_ref),
        )
        .await
        .map(drop)
    }

    /// Reads the persisted collaborative session and ordered `collab_update_log` for `note`.
    pub async fn read_collab_session(
        &self,
        budget: Option<&CallBudget>,
        scope: &HistoryScope,
        note: &NoteId,
    ) -> Result<Option<CollabSessionSnapshot>, PortError> {
        read_collab_session_impl(self, budget, scope, note).await
    }

    /// Waits for a locally pending room transition to settle before reading
    /// durable state. Waiting uses no SQL checkout or writer commit guard.
    pub async fn read_collab_session_after_transition(
        &self,
        budget: &CallBudget,
        scope: &HistoryScope,
        note: &NoteId,
    ) -> Result<Option<CollabSessionSnapshot>, PortError> {
        let deadline =
            crate::domain::common::CommandDeadline::start(budget, "read_room_after_transition");
        if let Some(fence) = self.inner.room_fences.existing_fence(scope, note) {
            drop(deadline.wait(budget, || fence.lock_owned()).await?);
        }
        let mut remaining = budget.clone();
        remaining.remaining = deadline.remaining(budget)?;
        self.read_collab_session(Some(&remaining), scope, note)
            .await
    }

    /// Opens (or takes fenced recovery ownership of) a collaborative session, synchronizing
    /// both `RoomFenceTable` and `collab_sessions` under a single fence lock.
    pub async fn open_collab_session(
        &self,
        budget: &CallBudget,
        spec: OpenCollabSession,
    ) -> Result<CollabSessionRecord, PortError> {
        open_collab_session_impl(self, budget, spec).await
    }

    /// Appends an incremental Yrs update to `collab_update_log` under exact `(lease_epoch, lineage_epoch)`.
    #[cfg(any(test, feature = "test-support"))]
    pub async fn append_collab_update(
        &self,
        budget: &CallBudget,
        spec: AppendCollabUpdate,
    ) -> Result<u64, PortError> {
        append_collab_updates_impl(self, budget, PendingWalBatch::single(spec), None).await
    }

    /// Group commits an authorized batch in the canonical writer. A lost
    /// acknowledgement can be resolved by resubmitting the same batch.
    pub async fn append_collab_updates(
        &self,
        budget: &CallBudget,
        spec: AppendCollabUpdates,
    ) -> Result<u64, PortError> {
        append_collab_updates_impl(self, budget, PendingWalBatch::from(spec), None).await
    }

    /// Admits the group under the authors' live registrations after reserving
    /// writer capacity. The callback must enqueue while those registrations
    /// are held, or return a failure without enqueueing.
    pub async fn append_collab_updates_with_admission(
        &self,
        budget: &CallBudget,
        spec: AppendCollabUpdates,
        admit: &RoomWalAdmission<'_>,
    ) -> Result<u64, PortError> {
        append_collab_updates_impl(self, budget, PendingWalBatch::from(spec), Some(admit)).await
    }

    /// Checkpoints an active collaborative session, compacting `collab_update_log` and optionally
    /// settling a new canonical note carrier revision atomically.
    pub async fn checkpoint_collab_session(
        &self,
        budget: &CallBudget,
        spec: CheckpointCollabSession,
    ) -> Result<CollabSessionRecord, PortError> {
        checkpoint_collab_session_impl(self, budget, spec).await
    }

    /// Closes an active or fenced collaborative session cleanly, optionally settling a final
    /// canonical note carrier revision and synchronizing `RoomFenceTable` to closed.
    pub async fn close_collab_session(
        &self,
        budget: &CallBudget,
        spec: CloseCollabSession,
    ) -> Result<CollabSessionRecord, PortError> {
        close_collab_session_impl(self, budget, spec).await
    }

    /// Fences a room while retaining its last durable state for the next owner.
    pub async fn fence_collab_session(
        &self,
        budget: &CallBudget,
        spec: FenceCollabSession,
    ) -> Result<CollabSessionRecord, PortError> {
        fence_collab_session_impl(self, budget, spec).await
    }
}

pub(crate) const FENCE_ROOMS_ON_TAKEOVER_SQL: &str =
    "UPDATE collab_sessions SET room_state = 'fenced',
           lease_epoch = lease_epoch + 1, owner_id = NULL
           WHERE space_id = $1 AND room_state = 'active' AND room_state <> 'closed'";

pub(crate) const RECONCILE_SQLITE_ACTIVE_COLLAB_SQL: &str = "UPDATE collab_sessions
    SET room_state = 'fenced',
        lease_epoch = lease_epoch + 1,
        owner_id = NULL
    WHERE room_state = 'active' AND room_state <> 'closed'";

/// Fence active rooms when a Space writer changes. Snapshots and uncompacted
/// updates remain available to the new owner for explicit recovery.
pub(crate) async fn fence_rooms_on_takeover_tx(
    tx: &mut BackendConn<'_>,
    scope: &HistoryScope,
) -> Result<(), PortError> {
    match tx {
        BackendConn::Postgres(conn) => sqlx::query(FENCE_ROOMS_ON_TAKEOVER_SQL)
            .bind(scope.space_id.as_str())
            .execute(&mut **conn)
            .await
            .map(|_| ()),
        BackendConn::Sqlite(conn) => sqlx::query(FENCE_ROOMS_ON_TAKEOVER_SQL)
            .bind(scope.space_id.as_str())
            .execute(&mut **conn)
            .await
            .map(|_| ()),
    }
    .map_err(|err| internal_not_committed("fence_takeover_rooms", err.to_string()))
}

/// Startup fenced recovery: on single-writer SQLite, transitions any leftover `'active'`
/// `collab_sessions` from an uncleanly terminated process to `'fenced'` (`lease_epoch += 1`),
/// then seeds `RoomFenceTable` from persisted `collab_sessions` before direct serving begins.
pub(crate) async fn reconcile_collab_fences_on_startup(
    store: &CanonicalStore,
) -> Result<(), PortError> {
    if matches!(
        store.inner.config.sql,
        crate::config::SqlBackendConfig::Sqlite { .. }
    ) {
        store
            .with_write_tx(|tx| {
                Box::pin(async move {
                    if let BackendConn::Sqlite(conn) = tx {
                        sqlx::query(RECONCILE_SQLITE_ACTIVE_COLLAB_SQL)
                            .execute(&mut **conn)
                            .await
                            .map_err(|err| {
                                internal_not_committed(
                                    "sqlite_fence_active_collab",
                                    err.to_string(),
                                )
                            })?;
                    }
                    Ok(())
                })
            })
            .await?;
    }

    let persisted_rows: Vec<(String, Vec<u8>, String, i64, String)> = store
        .with_read_tx(|tx| {
            Box::pin(async move {
                match tx {
                    BackendConn::Sqlite(conn) => {
                        let rows = sqlx::query(
                            "SELECT c.space_id, s.history_incarnation, c.note_id, c.lease_epoch, c.room_state
                             FROM collab_sessions c
                             JOIN spaces s ON s.space_id = c.space_id
                             WHERE c.room_state <> 'closed'",
                        )
                        .fetch_all(&mut **conn)
                        .await
                        .map_err(|err| {
                            internal_not_committed("sqlite_scan_collab_startup", err.to_string())
                        })?;
                        Ok(rows
                            .into_iter()
                            .map(|r| {
                                (
                                    r.get("space_id"),
                                    r.get("history_incarnation"),
                                    r.get("note_id"),
                                    r.get("lease_epoch"),
                                    r.get("room_state"),
                                )
                            })
                            .collect())
                    }
                    BackendConn::Postgres(conn) => {
                        let rows = sqlx::query(
                            "SELECT c.space_id, s.history_incarnation, c.note_id, c.lease_epoch, c.room_state
                             FROM collab_sessions c
                             JOIN spaces s ON s.space_id = c.space_id
                             WHERE c.room_state <> 'closed'",
                        )
                        .fetch_all(&mut **conn)
                        .await
                        .map_err(|err| {
                            crate::runtime::pg_read_error("pg_scan_collab_startup", err)
                        })?;
                        Ok(rows
                            .into_iter()
                            .map(|r| {
                                (
                                    r.get("space_id"),
                                    r.get("history_incarnation"),
                                    r.get("note_id"),
                                    r.get("lease_epoch"),
                                    r.get("room_state"),
                                )
                            })
                            .collect())
                    }
                }
            })
        })
        .await?;

    for (space_raw, inc_bytes, note_raw, lease_raw, state_raw) in persisted_rows {
        let space_id = SpaceId::parse(&space_raw)
            .map_err(|_| internal_not_committed("corrupt_collab_space", "invalid SpaceId"))?;
        let inc_arr: [u8; 16] = inc_bytes.try_into().map_err(|_| {
            internal_not_committed("corrupt_collab_inc", "history_incarnation != 16B")
        })?;
        let note_id = NoteId::parse(&note_raw)
            .map_err(|_| internal_not_committed("corrupt_collab_note", "invalid NoteId"))?;
        let epoch = LeaseEpoch::new(u64::try_from(lease_raw).map_err(|_| {
            internal_not_committed("corrupt_collab_lease", "negative lease_epoch")
        })?)?;
        let scope = HistoryScope {
            space_id,
            incarnation: notarium_core::ids::HistoryIncarnation::from_bytes(inc_arr),
        };
        let state = CollabRoomState::from_db(&state_raw)?;
        store
            .inner
            .room_fences
            .seed_persisted_room(&scope, &note_id, epoch, state == CollabRoomState::Active)
            .await?;
        store.inner.room_fences.set_room_fenced(
            &scope.space_id,
            &note_id,
            state == CollabRoomState::Fenced,
        );
    }

    Ok(())
}

fn job_kind_to_db(kind: &ContentJobKind) -> &'static str {
    match kind {
        ContentJobKind::Import { .. } => "import",
        ContentJobKind::Export { .. } | ContentJobKind::ExportSpace { .. } => "export",
        ContentJobKind::Backup => "backup",
        ContentJobKind::Restore { .. } => "restore",
        ContentJobKind::Reindex => "reindex",
        ContentJobKind::Reembed { .. } => "reembed",
    }
}

fn job_state_to_db(state: JobState) -> &'static str {
    match state {
        JobState::Queued => "queued",
        JobState::Running => "running",
        JobState::Succeeded => "succeeded",
        JobState::Failed => "failed",
        JobState::Cancelled => "cancelled",
    }
}

fn job_state_from_db(raw: &str) -> Result<JobState, PortError> {
    match raw {
        "queued" => Ok(JobState::Queued),
        "running" => Ok(JobState::Running),
        "succeeded" => Ok(JobState::Succeeded),
        "failed" => Ok(JobState::Failed),
        "cancelled" => Ok(JobState::Cancelled),
        other => Err(internal_not_committed(
            "corrupt_job_state",
            format!("unknown content_jobs.state '{other}'"),
        )),
    }
}

fn check_job_read_on_space(
    auth: &EngineAuthContext,
    space: &Space,
) -> Result<notarium_core::auth::PendingTaint, DomainError> {
    auth.check_job_read(space, None)
}

// Export work runs under the fixed, freshly attested Space grant. It may not
// spend a different Space's branch authority to produce a downloadable result.
fn authorize_job_read_on_space(auth: &EngineAuthContext, space: &Space) -> Result<(), DomainError> {
    let pending = check_job_read_on_space(auth, space)?;
    if pending.will_taint() {
        pending.discard();
        return Err(DomainError::AccessDenied);
    }
    pending.discard();
    Ok(())
}

fn authorize_full_space_export(auth: &EngineAuthContext, space: &Space) -> Result<(), PortError> {
    authorize_job_read_on_space(auth, space)?;
    auth.can_view_job_kind(space, &ContentJobKind::ExportSpace { encrypted: true })?;
    Ok(())
}

fn authorize_job_write_on_space(
    auth: &EngineAuthContext,
    space: &Space,
    kind: Option<&ContentJobKind>,
) -> Result<(), DomainError> {
    auth.authorize_job_write(space, kind)
}

fn new_job_id() -> Result<JobId, PortError> {
    let mut bytes = [0u8; 16];
    getrandom::fill(&mut bytes)
        .map_err(|err| internal_not_committed("csprng_job_id", err.to_string()))?;
    Ok(JobId::from_bytes(bytes))
}

fn new_effective_read_id() -> Result<EffectiveReadId, PortError> {
    let mut bytes = [0u8; 16];
    getrandom::fill(&mut bytes)
        .map_err(|err| internal_not_committed("csprng_read_id", err.to_string()))?;
    Ok(EffectiveReadId::from_bytes(bytes))
}

fn sanitize_erased_job_kind(job_kind_raw: &str) -> Result<ContentJobKind, PortError> {
    match job_kind_raw {
        // Fail closed once payload metadata is erased by hard-purge: without the
        // original payload we cannot prove the export excluded encrypted notes.
        "export" => Ok(ContentJobKind::Export {
            notes: Vec::new(),
            encrypted: true,
        }),
        "backup" => Ok(ContentJobKind::Backup),
        "reindex" => Ok(ContentJobKind::Reindex),
        other => Err(internal_not_committed(
            "unexpected_erased_job_kind",
            format!("job_kind '{other}' lacks payload_msgpack"),
        )),
    }
}

#[allow(clippy::too_many_arguments)]
fn decode_content_job_row(
    job_id_raw: String,
    job_kind_raw: String,
    payload_msgpack: Option<Vec<u8>>,
    payload_erased: i64,
    state_raw: String,
    completed_raw: i64,
    total_opt: Option<i64>,
    lease_raw: i64,
    artifacts_json: String,
) -> Result<ContentJob, PortError> {
    let id = JobId::parse(&job_id_raw)
        .map_err(|_| internal_not_committed("corrupt_job_id", "invalid JobId"))?;
    let state = job_state_from_db(&state_raw)?;
    let completed_units = u64::try_from(completed_raw)
        .map_err(|_| internal_not_committed("corrupt_job_completed", "negative completed_units"))?;
    let total_units = match total_opt {
        Some(t) => Some(
            u64::try_from(t)
                .map_err(|_| internal_not_committed("corrupt_job_total", "negative total_units"))?,
        ),
        None => None,
    };
    let lease = LeaseEpoch::new(
        u64::try_from(lease_raw)
            .map_err(|_| internal_not_committed("corrupt_job_lease", "negative lease_epoch"))?,
    )?;

    let (kind, artifacts) = if payload_erased != 0 {
        (sanitize_erased_job_kind(&job_kind_raw)?, Vec::new())
    } else {
        let bytes = payload_msgpack.ok_or_else(|| {
            internal_not_committed("missing_job_payload", "active job lacks payload_msgpack")
        })?;
        let (stored_kind, _) = decode_job_payload(&bytes)?;
        let parsed_artifacts: Vec<ArtifactId> = serde_json::from_str(&artifacts_json)
            .map_err(|err| internal_not_committed("corrupt_job_artifacts", err.to_string()))?;
        (stored_kind.into(), parsed_artifacts)
    };

    Ok(ContentJob {
        id,
        kind,
        state,
        completed_units,
        total_units,
        lease,
        artifacts,
        import_diagnostic: None,
    })
}

pub(crate) const fn doc_class_mask_bit(class: DocClass) -> i32 {
    match class {
        DocClass::UserDoc => 1 << 0,
        DocClass::EncryptedNote => 1 << 1,
        DocClass::AgentMemory => 1 << 2,
        DocClass::Skill => 1 << 3,
        DocClass::Profile => 1 << 4,
    }
}

// These bits follow from the job itself, independently of any selected notes.
fn job_kind_mask(kind: &ContentJobKind) -> i32 {
    match kind {
        ContentJobKind::ExportSpace { .. } => ALL_DOC_CLASSES_MASK,
        ContentJobKind::Export {
            encrypted: true, ..
        } => doc_class_mask_bit(DocClass::EncryptedNote),
        _ => 0,
    }
}

fn caller_readable_classes_mask(auth: &EngineAuthContext, space_id: &SpaceId) -> i32 {
    let Some(grant) = auth.spaces().get(space_id) else {
        return 0;
    };
    grant
        .read_classes
        .iter()
        .fold(0i32, |acc, class| acc | doc_class_mask_bit(*class))
}

struct LoadedJobRow {
    job: ContentJob,
    lease_owner: Option<String>,
    lease_until_ms: Option<i64>,
    attempts: u64,
    payload_erased_by_purge: bool,
    required_classes_mask: i32,
}

// Never copy an oversized selection into the application to classify a row.
fn oversized_export(kind: &str, erased: i64, payload: Option<&[u8]>) -> bool {
    kind == "export"
        && erased == 0
        && payload.is_none_or(|wire| {
            wire.strip_prefix(DELEGATED_PAYLOAD_TAG)
                .unwrap_or(wire)
                .len()
                > MAX_MSGPACK_DECODE_BYTES
        })
}

/// Check the retained input and visibility mask using the change reader's
/// decoder. Return the selected notes that need purge ownership. The caller
/// checks the MessagePack shape before deserialization. Only erased rows and
/// blobs larger than MAX_JOB_WIRE_BYTES may omit the wire bytes.
pub fn verify_retained_job_payload(
    kind: &str,
    erased: bool,
    required_classes_mask: i64,
    payload: Option<&[u8]>,
    check_body: impl FnOnce(&[u8]) -> Result<(), PortError>,
) -> Result<Vec<NoteId>, PortError> {
    let invalid = || DomainError::validation(ValidationReason::InvalidArchive);
    if !(0..=i64::from(ALL_DOC_CLASSES_MASK)).contains(&required_classes_mask) {
        return Err(invalid().into());
    }
    let input = if erased {
        if payload.is_some() {
            return Err(invalid().into());
        }
        sanitize_erased_job_kind(kind).map_err(|_| invalid())?
    } else if oversized_export(kind, 0, payload) {
        // Historical oversized selections are hidden from job lists.
        return Ok(Vec::new());
    } else {
        let wire = payload.ok_or_else(invalid)?;
        check_body(wire.strip_prefix(DELEGATED_PAYLOAD_TAG).unwrap_or(wire))?;
        let (input, _) = decode_job_payload(wire).map_err(|_| invalid())?;
        ContentJobKind::from(input)
    };
    let mandatory = i64::from(job_kind_mask(&input));
    if job_kind_to_db(&input) != kind || (required_classes_mask & mandatory) != mandatory {
        return Err(invalid().into());
    }
    if let ContentJobKind::Export { notes, .. } = input {
        // Every selected note contributed a class at enqueue. Current heads
        // cannot reconstruct that set. Failed oversized jobs keep their mask
        // even after the worker replaces the selection with an empty one.
        if !notes.is_empty() && required_classes_mask == 0 {
            return Err(invalid().into());
        }
        return Ok(notes);
    }
    Ok(Vec::new())
}

async fn load_job_row_opt_tx(
    tx: &mut BackendConn<'_>,
    space_id: &SpaceId,
    job_id: &JobId,
) -> Result<Option<LoadedJobRow>, PortError> {
    #[allow(clippy::type_complexity)]
    let raw: Option<(
        String,
        Option<Vec<u8>>,
        i64,
        i64,
        String,
        Option<String>,
        i64,
        Option<i64>,
        i64,
        i64,
        Option<i64>,
        String,
    )> = match tx {
        BackendConn::Sqlite(conn) => {
            let r = sqlx::query(
                "SELECT job_kind, CASE WHEN length(payload_msgpack) <= $1 THEN payload_msgpack END AS payload_msgpack, payload_erased_by_purge, required_classes_mask,
                        state, lease_owner, lease_epoch, lease_until_ms, attempts,
                        completed_units, total_units, artifacts_json
                 FROM content_jobs
                 WHERE space_id = $2 AND job_id = $3",
            )
            .bind(MAX_JOB_WIRE_BYTES as i64)
            .bind(space_id.as_str())
            .bind(job_id.as_str())
            .fetch_optional(&mut **conn)
            .await
            .map_err(|err| internal_not_committed("sqlite_load_job", err.to_string()))?;
            r.map(|row| {
                (
                    row.get("job_kind"),
                    row.get("payload_msgpack"),
                    row.get("payload_erased_by_purge"),
                    row.get("required_classes_mask"),
                    row.get("state"),
                    row.get("lease_owner"),
                    row.get("lease_epoch"),
                    row.get("lease_until_ms"),
                    row.get("attempts"),
                    row.get("completed_units"),
                    row.get("total_units"),
                    row.get("artifacts_json"),
                )
            })
        }
        BackendConn::Postgres(conn) => {
            let r = sqlx::query(
                "SELECT job_kind, CASE WHEN length(payload_msgpack) <= $1 THEN payload_msgpack END AS payload_msgpack, payload_erased_by_purge::BIGINT AS pe,
                        required_classes_mask::BIGINT AS rcm, state,
                        lease_owner, lease_epoch, lease_until_ms, attempts::BIGINT AS att,
                        completed_units, total_units, artifacts_json
                 FROM content_jobs
                 WHERE space_id = $2 AND job_id = $3",
            )
            .bind(MAX_JOB_WIRE_BYTES as i64)
            .bind(space_id.as_str())
            .bind(job_id.as_str())
            .fetch_optional(&mut **conn)
            .await
            .map_err(|err| crate::runtime::pg_read_error("pg_load_job", err))?;
            r.map(|row| {
                (
                    row.get("job_kind"),
                    row.get("payload_msgpack"),
                    row.get("pe"),
                    row.get("rcm"),
                    row.get("state"),
                    row.get("lease_owner"),
                    row.get("lease_epoch"),
                    row.get("lease_until_ms"),
                    row.get("att"),
                    row.get("completed_units"),
                    row.get("total_units"),
                    row.get("artifacts_json"),
                )
            })
        }
    };

    let Some((
        jkind,
        pmsg,
        perased,
        rcm_raw,
        state_raw,
        lease_owner,
        lepoch,
        lease_until_ms,
        att_raw,
        comp_raw,
        tot_opt,
        art_json,
    )) = raw
    else {
        return Ok(None);
    };

    if oversized_export(&jkind, perased, pmsg.as_deref()) {
        return Err(DomainError::validation(ValidationReason::BudgetExceeded).into());
    }
    let job = decode_content_job_row(
        job_id.as_str().to_owned(),
        jkind,
        pmsg,
        perased,
        state_raw,
        comp_raw,
        tot_opt,
        lepoch,
        art_json,
    )?;
    let attempts = u64::try_from(att_raw)
        .map_err(|_| internal_not_committed("corrupt_job_attempts", "negative attempts"))?;
    let required_classes_mask = i32::try_from(rcm_raw)
        .map_err(|_| internal_not_committed("corrupt_job_mask", "invalid required_classes_mask"))?;
    Ok(Some(LoadedJobRow {
        job,
        lease_owner,
        lease_until_ms,
        attempts,
        payload_erased_by_purge: perased != 0,
        required_classes_mask,
    }))
}

async fn visit_authorized_export_notes_tx(
    tx: &mut BackendConn<'_>,
    space: &Space,
    auth: &EngineAuthContext,
    notes: &[NoteId],
    visit: impl FnMut(&BatchNoteHead, &str) -> Result<(), PortError> + Send,
) -> Result<(), PortError> {
    authorize_job_read_on_space(auth, space)?;
    let (pending, _) = authorize_export_notes_tx(tx, space, auth, notes, None, visit).await?;
    if pending.will_taint() {
        pending.discard();
        return Err(DomainError::AccessDenied.into());
    }
    pending.discard();
    Ok(())
}

async fn authorize_export_notes_tx(
    tx: &mut BackendConn<'_>,
    space: &Space,
    auth: &EngineAuthContext,
    notes: &[NoteId],
    admission: Option<&ArchiveAdmission>,
    mut visit: impl FnMut(&BatchNoteHead, &str) -> Result<(), PortError> + Send,
) -> Result<(notarium_core::auth::PendingTaint, i32), PortError> {
    if notes.is_empty() {
        return Ok((notarium_core::auth::PendingTaint::CLEAN, 0));
    }
    // Keep purge checks ahead of any per-note disclosure or visitor effects.
    let page_size = if admission.is_some() {
        200
    } else {
        notes.len()
    };
    for page in notes.chunks(page_size) {
        check_admission(admission)?;
        if crate::runtime::are_any_notes_purge_fenced_tx(tx, &space.id, page).await? {
            return Err(DomainError::ResourceNotFound.into());
        }
    }
    // Keep the visitor's unique NoteId order without retaining every selected
    // folder's ancestor chain and revision vector for the entire transaction.
    check_admission(admission)?;
    let mut unique = notes.iter().collect::<BTreeSet<_>>().into_iter().cloned();
    let mut pending = notarium_core::auth::PendingTaint::CLEAN;
    let mut classes_mask = 0i32;
    loop {
        check_admission(admission)?;
        let page: Vec<_> = unique.by_ref().take(200).collect();
        if page.is_empty() {
            break;
        }
        let heads = crate::domain::common::load_note_heads_batch_tx(tx, &space.id, &page).await?;
        if heads.len() != page.len() {
            return Err(DomainError::ResourceNotFound.into());
        }
        let seeds: Vec<notarium_core::ids::FolderId> = heads
            .values()
            .map(|head| head.parent_folder_id.clone())
            .collect();
        let mut folders = FolderAncestryCache::default();
        folders.preload_batch_tx(tx, &space.id, &seeds).await?;
        for head in heads.into_values() {
            if head.lifecycle != Lifecycle::Active {
                return Err(DomainError::ResourceNotFound.into());
            }
            let (facts, ancestry) = folders
                .build_resource_facts_tx(
                    tx,
                    space,
                    &head.parent_folder_id,
                    head.doc_class,
                    Some(head.note_id.clone()),
                    true,
                )
                .await?;
            pending.merge(auth.check_read(&facts)?);
            classes_mask |= doc_class_mask_bit(head.doc_class);
            visit(&head, &ancestry.folder_path)?;
        }
    }
    Ok((pending, classes_mask))
}

fn authorize_job_row_access(
    space: &Space,
    auth: &EngineAuthContext,
    row: &LoadedJobRow,
) -> Result<notarium_core::auth::PendingTaint, PortError> {
    auth.can_view_job_kind(space, &row.job.kind)?;
    let caller_mask = caller_readable_classes_mask(auth, &space.id);
    if (row.required_classes_mask & caller_mask) != row.required_classes_mask {
        return Err(DomainError::ResourceNotFound.into());
    }
    Ok(auth.check_job_read(space, Some(&row.job.kind))?)
}

pub(crate) async fn authorize_job_replay_tx(
    tx: &mut BackendConn<'_>,
    space: &Space,
    auth: &EngineAuthContext,
    job: Option<&JobId>,
    notes: &[NoteId],
    kind: Option<&ContentJobKind>,
    admission: Option<&ArchiveAdmission>,
) -> Result<notarium_core::auth::PendingTaint, PortError> {
    authorize_job_write_on_space(auth, space, kind)?;
    let mut pending = notarium_core::auth::PendingTaint::CLEAN;
    if let Some(id) = job {
        let current = load_job_row_opt_tx(tx, &space.id, id)
            .await?
            .ok_or(DomainError::ResourceNotFound)?;
        pending.merge(authorize_job_row_access(space, auth, &current)?);
        authorize_job_write_on_space(auth, space, Some(&current.job.kind))?;
    }
    if !notes.is_empty() {
        let (export_taint, _) =
            authorize_export_notes_tx(tx, space, auth, notes, admission, |_, _| Ok(())).await?;
        pending.merge(export_taint);
    }
    Ok(pending)
}

async fn create_job_impl(
    store: &CanonicalStore,
    ctx: SpaceContext,
    request: Mutation<ContentJobKind>,
    registration: Option<Box<dyn notarium_core::ports::RevocationLease>>,
) -> Result<Committed<ContentJob>, PortError> {
    let deadline = crate::domain::common::CommandDeadline::start(&ctx.budget, "create_job");
    validate_mutation_identity(&ctx, &request.identity)?;
    crate::domain::common::require_empty_preconditions(&request.preconditions)?;
    if matches!(
        &request.input,
        ContentJobKind::Backup | ContentJobKind::Restore { .. }
    ) {
        return Err(DomainError::AccessDenied.into());
    }
    let space_rec = deadline
        .prepare(&ctx.budget, || {
            store.read_space_fast_or_pool(&ctx.scope().space_id, Some(&ctx.budget))
        })
        .await?;
    space_rec.scope.check(ctx.scope())?;

    let payload_wire = StoredJobPayloadV1::from(request.input);
    let delegation = match &payload_wire {
        StoredJobPayloadV1::Import { .. }
        | StoredJobPayloadV1::Export { .. }
        | StoredJobPayloadV1::ExportSpace { .. } => JobDelegation::capture(ctx.auth(), ctx.scope()),
        _ => None,
    };
    // Only the registered path can create a job with executable authority.
    // Low-level callers without credentials can still exercise the job port.
    if registration.is_some() != delegation.is_some() {
        return Err(DomainError::validation(ValidationReason::InvalidAuthority).into());
    }
    let admission = registration.map(|lease| ArchiveAdmission::new(lease, &ctx, deadline));
    check_admission(admission.as_deref())?;
    let identity_payload = encode_job_payload(&payload_wire)?;
    let delegated_bytes = if let Some(delegation) = delegation {
        let body = encode_job_payload(&DelegatedJobPayload {
            input: &payload_wire,
            delegation,
        })?;
        let mut wire = Vec::with_capacity(DELEGATED_PAYLOAD_TAG.len() + body.len());
        wire.extend_from_slice(DELEGATED_PAYLOAD_TAG);
        wire.extend_from_slice(&body);
        Some(wire)
    } else {
        None
    };
    let input = ContentJobKind::from(payload_wire);
    let export_notes = match &input {
        ContentJobKind::Export { notes, .. } => notes.as_slice(),
        _ => &[][..],
    };
    // A receipt without delegation or a pinned source cannot satisfy enqueue.
    let operation = if admission.is_some() {
        "create_archive_job"
    } else {
        "create_job"
    };
    let mut idemp =
        derive_command_identity_spec(&ctx, &request.identity, operation, &identity_payload)
            .for_job(ctx.auth(), None, export_notes, Some(input.clone()));
    idemp.archive_admission = admission.clone();
    let payload_bytes = delegated_bytes.unwrap_or(identity_payload);

    let scope = space_rec.scope.clone();
    let active_epoch = space_rec.active_epoch;
    let auth = ctx.auth().clone();

    let intent = PreparedWriteIntent {
        scope: scope.clone(),
        active_epoch,
        idempotency: Some(idemp),
        source_note_ids: Vec::new(),
        staged_bytes: payload_bytes.len() as u64,
        required_semantic_cut: None,
        execute: Box::new(move |tx, item_ctx| {
            Box::pin(async move {
                let live_space = load_space_record(tx, &scope.space_id).await?;
                authorize_job_write_on_space(&auth, &live_space.space, Some(&input))?;

                let mut owner_notes: Vec<NoteId> = Vec::new();
                let mut total_units: Option<u64> = None;
                let mut required_classes_mask = job_kind_mask(&input);

                if let ContentJobKind::Export { notes, .. } = &input {
                    let (taint, notes_mask) = authorize_export_notes_tx(
                        tx,
                        &live_space.space,
                        &auth,
                        notes,
                        admission.as_deref(),
                        |head, _| {
                            owner_notes.push(head.note_id.clone());
                            Ok(())
                        },
                    )
                    .await?;
                    required_classes_mask |= notes_mask;
                    item_ctx.record_delivery_taint(auth.clone(), taint);
                    total_units = Some(notes.len() as u64);
                }

                check_admission(admission.as_deref())?;
                let seq = item_ctx.alloc_next_seq()?;
                let job_id = new_job_id()?;
                let rev_id = new_revision_id()?;
                let seq_i64 = seq.get() as i64;
                let jkind_str = job_kind_to_db(&input);
                let tot_i64 = total_units.map(|u| u as i64);

                match tx {
                    BackendConn::Sqlite(conn) => {
                        sqlx::query(
                            "INSERT INTO content_jobs (
                                space_id, job_id, job_kind, payload_msgpack, payload_erased_by_purge,
                                required_classes_mask, state, lease_owner, lease_epoch, lease_until_ms,
                                attempts, completed_units, total_units, artifacts_json, result_msgpack,
                                error_ref, created_seq, updated_seq
                             ) VALUES (?, ?, ?, ?, 0, ?, 'queued', NULL, 0, NULL, 0, 0, ?, '[]', NULL, NULL, ?, ?)",
                        )
                        .bind(scope.space_id.as_str())
                        .bind(job_id.as_str())
                        .bind(jkind_str)
                        .bind(&payload_bytes)
                        .bind(required_classes_mask)
                        .bind(tot_i64)
                        .bind(seq_i64)
                        .bind(seq_i64)
                        .execute(&mut **conn)
                        .await
                        .map_err(|err| internal_not_committed("sqlite_create_job", err.to_string()))?;
                    }
                    BackendConn::Postgres(conn) => {
                        sqlx::query(
                            "INSERT INTO content_jobs (
                                space_id, job_id, job_kind, payload_msgpack, payload_erased_by_purge,
                                required_classes_mask, state, lease_owner, lease_epoch, lease_until_ms,
                                attempts, completed_units, total_units, artifacts_json, result_msgpack,
                                error_ref, created_seq, updated_seq
                             ) VALUES ($1, $2, $3, $4, 0, $5, 'queued', NULL, 0, NULL, 0, 0, $6, '[]', NULL, NULL, $7, $7)",
                        )
                        .bind(scope.space_id.as_str())
                        .bind(job_id.as_str())
                        .bind(jkind_str)
                        .bind(&payload_bytes)
                        .bind(required_classes_mask)
                        .bind(tot_i64)
                        .bind(seq_i64)
                        .execute(&mut **conn)
                        .await
                        .map_err(|err| internal_not_committed("pg_create_job", err.to_string()))?;
                    }
                }

                crate::writer::insert_job_owners_tx(
                    tx,
                    &scope.space_id,
                    "content_job",
                    job_id.as_str(),
                    &owner_notes,
                    admission.as_deref(),
                )
                .await?;
                check_admission(admission.as_deref())?;
                if admission.is_some()
                    && let ContentJobKind::Import { artifact } = &input
                {
                    let locator = archive_uploads::attach_archive_source_tx(
                        tx,
                        &scope,
                        artifact,
                        auth.principal(),
                    )
                    .await?;
                    archive_import::persist_import_source_tx(
                        tx, &scope, &job_id, artifact, locator,
                    )
                    .await?;
                }
                let job_val = ContentJob {
                    id: job_id.clone(),
                    kind: input,
                    state: JobState::Queued,
                    completed_units: 0,
                    total_units,
                    lease: LeaseEpoch::ZERO,
                    import_diagnostic: None,
                    artifacts: Vec::new(),
                };
                let receipt = MutationReceiptToken::new(scope.clone(), seq)?;
                let full_resp = StoredCommittedJobV1 {
                    value: (&job_val).into(),
                    receipt: receipt.clone(),
                };
                let full_bytes = CanonicalStore::encode_command_outcome(&full_resp)?;

                let (detail_blob, sanitized_blob) = if !owner_notes.is_empty() {
                    let sanitized_job = ContentJob {
                        id: job_id.clone(),
                        kind: sanitize_erased_job_kind("export")?,
                        state: JobState::Queued,
                        completed_units: 0,
                        total_units,
                        lease: LeaseEpoch::ZERO,
                        import_diagnostic: None,
                        artifacts: Vec::new(),
                    };
                    let san_resp = StoredCommittedJobV1 {
                        value: (&sanitized_job).into(),
                        receipt,
                    };
                    (
                        Some(full_bytes.clone()),
                        CanonicalStore::encode_command_outcome(&san_resp)?,
                    )
                } else {
                    (None, full_bytes.clone())
                };

                let cmd_id = new_prefixed_hex_id("cmd_")?;
                let payload_id = format!("eff:{cmd_id}");
                let range = CommandSeqRange::new(seq, seq)?;
                let cp = build_effect_payload_draft(
                    payload_id,
                    scope,
                    range,
                    "create_job",
                    EffectBodyV1::AwaitProjection {
                        reason: StoredAwaitReasonV1::UnknownEffect,
                    },
                    Vec::new(),
                )?;

                Ok(ItemCommitArtifacts {
                    command_id: cmd_id,
                    command_kind: "create_job".to_owned(),
                    events: vec![BatchEventDraft {
                        space_seq: seq,
                        entity_type: "job".to_owned(),
                        entity_id: job_id.as_str().to_owned(),
                        op_kind: "create".to_owned(),
                        rev_id,
                        lifecycle: Lifecycle::Active,
                        doc_class: None,
                    }],
                    change_payload: Some(cp),
                    receipt_detail_blob: detail_blob,
                    receipt_sanitized_blob: sanitized_blob,
                    receipt_owner_note_ids: owner_notes,
                    response_bytes: full_bytes,
                })
            })
        }),
    };

    let (stored, replayed) = deadline
        .submit_with_replay::<StoredCommittedJobV1>(store, &ctx.budget, intent)
        .await?;
    Ok(stored.into_committed(replayed))
}

pub(crate) async fn read_visible_job_tx(
    tx: &mut BackendConn<'_>,
    space: &Space,
    auth: &EngineAuthContext,
    job: &JobId,
) -> Result<(ContentJob, notarium_core::auth::PendingTaint), PortError> {
    auth.can_view_job_kind(space, &ContentJobKind::Backup)?;

    let found = match load_job_row_opt_tx(tx, &space.id, job).await {
        Ok(Some(found)) => found,
        Ok(None)
        | Err(PortError::Domain(DomainError::ValidationFailed {
            diagnostic:
                notarium_core::error::Diagnostic {
                    reason: ValidationReason::BudgetExceeded,
                    ..
                },
        })) => return Err(DomainError::ResourceNotFound.into()),
        Err(error) => return Err(error),
    };
    let taint = authorize_job_row_access(space, auth, &found)?;
    Ok((found.job, taint))
}

async fn get_job_impl(
    store: &CanonicalStore,
    ctx: SpaceContext,
    job: JobId,
) -> Result<ContentJob, PortError> {
    let scope = ctx.scope().clone();
    let auth = ctx.auth().clone();

    let (tx_result, boundary) = store
        .with_read_tx_budget(Some(&ctx.budget), |tx| {
            Box::pin(async move {
                let srec = load_space_record(tx, &scope.space_id).await?;
                srec.scope.check(&scope)?;
                auth.can_view_job_kind(&srec.space, &ContentJobKind::Backup)?;
                let mut boundary = auth.check_space_boundary(&srec.space)?;
                let inner = match read_visible_job_tx(tx, &srec.space, &auth, &job).await {
                    Ok((mut found, item_taint)) => {
                        boundary.merge(item_taint);
                        if found.state == JobState::Failed
                            && matches!(found.kind, ContentJobKind::Import { .. })
                        {
                            import_diagnostic_tx(tx, &scope, &job, &auth)
                                .await
                                .map(|diag| {
                                    found.import_diagnostic = diag;
                                    found
                                })
                        } else {
                            Ok(found)
                        }
                    }
                    Err(err) => Err(err),
                };
                Ok((inner, boundary))
            })
        })
        .await?;
    boundary.finish_boundary(ctx.auth(), tx_result)
}

// The entry path belongs to the uploader. Keep it out of shared listings,
// change notifications and command receipts, even for readers of this Space.
async fn import_diagnostic_tx(
    tx: &mut BackendConn<'_>,
    scope: &HistoryScope,
    job: &JobId,
    auth: &EngineAuthContext,
) -> Result<Option<ImportDiagnostic>, PortError> {
    let Some(caller) = JobDelegation::capture(auth, scope) else {
        return Ok(None);
    };
    let sql = "SELECT payload_msgpack, result_msgpack FROM content_jobs
               WHERE space_id=$1 AND job_id=$2 AND payload_erased_by_purge=0
                 AND state='failed' AND job_kind='import' AND result_msgpack IS NOT NULL";
    let row: Option<(Vec<u8>, Vec<u8>)> = match tx {
        BackendConn::Sqlite(conn) => {
            sqlx::query_as(sql)
                .bind(scope.space_id.as_str())
                .bind(job.as_str())
                .fetch_optional(&mut **conn)
                .await
        }
        BackendConn::Postgres(conn) => {
            sqlx::query_as(sql)
                .bind(scope.space_id.as_str())
                .bind(job.as_str())
                .fetch_optional(&mut **conn)
                .await
        }
    }
    .map_err(|err| internal_not_committed("read_import_diagnostic", err.to_string()))?;
    let Some((payload, result)) = row else {
        return Ok(None);
    };
    let (_, delegation) = decode_job_payload(&payload)?;
    if delegation.is_some_and(|d| {
        d.scope() == scope
            && d.principal() == caller.principal()
            && d.grant() == caller.grant()
            && d.credential_reference() == caller.credential_reference()
    }) {
        let diagnostic: ImportDiagnostic =
            decode_msgpack_bounded(&result, MAX_MSGPACK_DECODE_BYTES)?;
        validate_import_diagnostic(&diagnostic)?;
        Ok(Some(diagnostic))
    } else {
        Ok(None)
    }
}

fn validate_import_diagnostic(diagnostic: &ImportDiagnostic) -> Result<(), PortError> {
    if let Some(path) = &diagnostic.path
        && notarium_syntax::unicode::portable_archive_path(path, ImportDiagnostic::MAX_PATH_DEPTH)?
            != *path
    {
        return Err(DomainError::validation(ValidationReason::InvalidPathComponent).into());
    }
    Ok(())
}

fn canonicalize_job_states(states: &[JobState]) -> Vec<JobState> {
    let mut order = Vec::new();
    for candidate in [
        JobState::Queued,
        JobState::Running,
        JobState::Succeeded,
        JobState::Failed,
        JobState::Cancelled,
    ] {
        if states.contains(&candidate) {
            order.push(candidate);
        }
    }
    order
}

fn compute_job_query_fingerprint(scope: &HistoryScope, states: &[JobState]) -> ContentDigest {
    let mut h = blake3::Hasher::new();
    h.update(b"notarium-job-query-v1:");
    h.update(scope.space_id.as_str().as_bytes());
    h.update(&[0]);
    h.update(scope.incarnation.as_bytes());
    h.update(&[0]);
    for s in states {
        h.update(job_state_to_db(*s).as_bytes());
        h.update(b",");
    }
    ContentDigest::from_bytes(*h.finalize().as_bytes())
}

async fn list_jobs_impl(
    store: &CanonicalStore,
    ctx: SpaceContext,
    request: ReadRequest<JobQuery, JobId>,
) -> Result<CursorPage<ContentJob, JobId>, PortError> {
    let scope_in = ctx.scope().clone();
    let auth = ctx.auth().clone();
    let inner = std::sync::Arc::clone(&store.inner);

    let (tx_result, boundary) = store
        .with_read_tx_budget(Some(&ctx.budget), |tx| {
            Box::pin(async move {
                let job_reads = &inner.job_reads;
                let srec = load_space_record(tx, &scope_in.space_id).await?;
                srec.scope.check(&scope_in)?;
                let page_taint = check_job_read_on_space(&auth, &srec.space)?;
                if let ReadRequest::Continue { cursor } = &request {
                    if let Err(err) = srec.scope.check(&cursor.scope) {
                        page_taint.discard();
                        return Err(err.into());
                    }
                    if cursor.version != 1 {
                        page_taint.discard();
                        return Err(
                            DomainError::validation(ValidationReason::CursorScopeMismatch).into(),
                        );
                    }
                }
                let caller_mask = caller_readable_classes_mask(&auth, &srec.scope.space_id);
                let inner = async {
                    let (effective_read_id, base_cut, fingerprint, states, limit, after_key_opt) =
                        match request {
                            ReadRequest::Open { query, causal } => {
                                match &causal {
                                    CausalBasis::Exact(receipts) => {
                                        for r in receipts.for_scope(&srec.scope)? {
                                            if r.seq() > srec.last_seq {
                                                return Err(DomainError::validation(
                                                    ValidationReason::InvalidCutoff,
                                                )
                                                .into());
                                            }
                                        }
                                    }
                                    CausalBasis::Await(watermarks) => {
                                        if watermarks.required(&srec.scope)? > srec.last_seq {
                                            return Err(DomainError::validation(
                                                ValidationReason::NotReady,
                                            )
                                            .into());
                                        }
                                    }
                                }
                                let norm_states = canonicalize_job_states(&query.states);
                                let fp = compute_job_query_fingerprint(&srec.scope, &norm_states);
                                let read_id = new_effective_read_id()?;
                                (
                                    read_id,
                                    srec.last_seq,
                                    fp,
                                    norm_states,
                                    query.limit,
                                    None::<(i64, String)>,
                                )
                            }
                            ReadRequest::Continue { cursor } => {
                                let Some(retained) = job_reads.get(&cursor.effective_read) else {
                                    return Err(DomainError::validation(
                                        ValidationReason::CursorStale,
                                    )
                                    .into());
                                };
                                if retained.principal != *auth.principal() {
                                    return Err(DomainError::validation(
                                        ValidationReason::CursorScopeMismatch,
                                    )
                                    .into());
                                }
                                let eff = EffectiveRead {
                                    id: retained.id.clone(),
                                    cut: SnapshotCut {
                                        scope: retained.scope.clone(),
                                        generation: ProjectionGeneration::ZERO,
                                        canonical_seq: retained.base_cut,
                                        projected_seq: retained.base_cut,
                                    },
                                    fingerprint: retained.fingerprint,
                                    exact_receipts: ReceiptSet::default(),
                                    overlay: Vec::new(),
                                };
                                cursor.check(&eff)?;
                                if retained.caller_mask != caller_mask
                                    || retained.base_cut != srec.last_seq
                                    || retained.progress_digest
                                        != job_progress_digest(
                                            tx,
                                            &srec.scope.space_id,
                                            caller_mask,
                                            &retained.states,
                                        )
                                        .await?
                                {
                                    return Err(DomainError::validation(
                                        ValidationReason::CursorStale,
                                    )
                                    .into());
                                }
                                if cursor.last.cells.len() != 1 {
                                    return Err(DomainError::validation(
                                        ValidationReason::CursorScopeMismatch,
                                    )
                                    .into());
                                }
                                let SortCell::Value(ScalarValue::Number(num)) =
                                    &cursor.last.cells[0]
                                else {
                                    return Err(DomainError::validation(
                                        ValidationReason::CursorScopeMismatch,
                                    )
                                    .into());
                                };
                                let last_seq_i64: i64 =
                                    num.as_json().as_i64().ok_or_else(|| {
                                        DomainError::validation(
                                            ValidationReason::CursorScopeMismatch,
                                        )
                                    })?;
                                (
                                    retained.id,
                                    retained.base_cut,
                                    retained.fingerprint,
                                    retained.states,
                                    retained.limit,
                                    Some((last_seq_i64, cursor.last.entity_id.as_str().to_owned())),
                                )
                            }
                        };

                    let fetch_limit = i64::from(limit.get()) + 1;
                    let base_cut_i64 = base_cut.get() as i64;
                    let page_cap = usize::from(limit.get());
                    let mut rows = query_jobs_page_tx(
                        tx,
                        &srec.scope.space_id,
                        base_cut_i64,
                        caller_mask,
                        &states,
                        after_key_opt.as_ref(),
                        fetch_limit,
                    )
                    .await?;
                    let has_more = rows.len() > page_cap;
                    if has_more {
                        rows.truncate(page_cap);
                    }
                    let last_seq_for_cursor = rows.last().map_or(0, |(seq, _)| *seq);
                    let items: Vec<ContentJob> = rows.into_iter().map(|(_, job)| job).collect();

                    let next = if has_more {
                        let last_job = items.last().expect("non-empty page when has_more");
                        if after_key_opt.is_none() {
                            job_reads.register(RetainedJobRead {
                                id: effective_read_id.clone(),
                                scope: srec.scope.clone(),
                                principal: auth.principal().clone(),
                                caller_mask,
                                fingerprint,
                                base_cut,
                                progress_digest: job_progress_digest(
                                    tx,
                                    &srec.scope.space_id,
                                    caller_mask,
                                    &states,
                                )
                                .await?,
                                states,
                                limit,
                                created_at: Instant::now(),
                            });
                        }
                        let seq_num = ExactNumber::from(last_seq_for_cursor);
                        Some(KeysetCursor {
                            version: 1,
                            scope: srec.scope.clone(),
                            fingerprint,
                            effective_read: effective_read_id,
                            generation: ProjectionGeneration::ZERO,
                            base_cut,
                            last: SortTuple {
                                cells: vec![SortCell::Value(ScalarValue::Number(seq_num))],
                                entity_id: last_job.id.clone(),
                            },
                        })
                    } else {
                        None
                    };

                    Ok(CursorPage {
                        items,
                        next,
                        scope: srec.scope,
                        canonical_seq: base_cut,
                        projected_seq: base_cut,
                        incomplete: false,
                        diagnostics: Vec::new(),
                    })
                }
                .await;
                Ok((inner, page_taint))
            })
        })
        .await?;
    boundary.finish_boundary(ctx.auth(), tx_result)
}

const ALL_JOB_STATE_COUNT: usize = 5;

fn unique_job_state_strs(states: &[JobState]) -> Vec<&'static str> {
    let mut out = Vec::with_capacity(states.len().min(ALL_JOB_STATE_COUNT));
    for state in states {
        let db = job_state_to_db(*state);
        if !out.contains(&db) {
            out.push(db);
        }
    }
    out
}

const SQLITE_JOB_PROGRESS_DIGEST_SQL: &str = "SELECT required_classes_mask, progress_version
     FROM space_job_progress_versions
     WHERE space_id = ?1
     ORDER BY required_classes_mask ASC";

const PG_JOB_PROGRESS_DIGEST_SQL: &str = "SELECT required_classes_mask, progress_version
     FROM space_job_progress_versions
     WHERE space_id = $1
     ORDER BY required_classes_mask ASC";

const EXPIRED_LEASE_PROBE_LIMIT: usize = 65;

const SQLITE_CLAIM_QUEUED_SQL: &str = "SELECT job_id, created_seq FROM content_jobs
     WHERE space_id = ?1 AND state = 'queued'
     ORDER BY created_seq ASC, job_id ASC
     LIMIT 1";

const SQLITE_CLAIM_EXPIRED_PROBE_SQL: &str =
    "SELECT job_id, created_seq FROM content_jobs INDEXED BY idx_content_jobs_running_lease
     WHERE space_id = ?1 AND state = 'running'
       AND lease_until_ms IS NOT NULL AND lease_until_ms <= ?2
     ORDER BY lease_until_ms ASC, created_seq ASC, job_id ASC
     LIMIT 65";

const SQLITE_CLAIM_EXPIRED_FIFO_SQL: &str =
    "SELECT job_id, created_seq FROM content_jobs INDEXED BY idx_content_jobs_running_created
     WHERE space_id = ?1 AND state = 'running'
       AND lease_until_ms IS NOT NULL AND lease_until_ms <= ?2
       AND created_seq <= ?3
     ORDER BY created_seq ASC, job_id ASC
     LIMIT 1";

const PG_CLAIM_QUEUED_SQL: &str = "SELECT job_id, created_seq FROM content_jobs
     WHERE space_id = $1 AND state = 'queued'
     ORDER BY created_seq ASC, job_id COLLATE \"C\" ASC
     LIMIT 1";

const PG_CLAIM_EXPIRED_PROBE_SQL: &str = "SELECT job_id, created_seq FROM content_jobs
     WHERE space_id = $1 AND state = 'running'
       AND lease_until_ms IS NOT NULL AND lease_until_ms <= $2
     ORDER BY lease_until_ms ASC, created_seq ASC, job_id COLLATE \"C\" ASC
     LIMIT 65";

const PG_CLAIM_EXPIRED_FIFO_SQL: &str = "SELECT job_id, created_seq FROM content_jobs
     WHERE space_id = $1 AND state = 'running'
       AND lease_until_ms IS NOT NULL AND lease_until_ms <= $2
       AND created_seq <= $3
     ORDER BY created_seq ASC, job_id COLLATE \"C\" ASC
     LIMIT 1";

/// Adaptive O(1) FIFO selection across queued jobs and expired running leases:
/// 1. Seek oldest queued job via `idx_content_jobs_queued`.
/// 2. Probe up to `EXPIRED_LEASE_PROBE_LIMIT` (65) expired running jobs via
///    `idx_content_jobs_running_lease` (`O(1)` when 0..64 leases are expired,
///    regardless of how many live running jobs exist).
/// 3. Only if an outage backlog produces >= 65 expired running jobs, seek the
///    oldest expired job in exact `(created_seq, job_id)` FIFO order via
///    `idx_content_jobs_running_created` bounded by `created_seq <= max_seq`
///    (when no earlier queued job caps `max_seq`, this fallback scans earlier
///    still-active running leases linearly until the first expired lease).
async fn select_claim_next_job_tx(
    tx: &mut BackendConn<'_>,
    space_id: &SpaceId,
    now_ms: i64,
    is_read_probe: bool,
) -> Result<Option<(String, i64)>, PortError> {
    let map_pg = |stage: &'static str, err: sqlx::Error| {
        if is_read_probe {
            crate::runtime::pg_read_error(stage, err)
        } else {
            internal_not_committed(stage, err.to_string())
        }
    };
    let queued: Option<(String, i64)> = match tx {
        BackendConn::Sqlite(conn) => sqlx::query_as(SQLITE_CLAIM_QUEUED_SQL)
            .bind(space_id.as_str())
            .fetch_optional(&mut **conn)
            .await
            .map_err(|err| internal_not_committed("sqlite_claim_queued", err.to_string()))?,
        BackendConn::Postgres(conn) => sqlx::query_as(PG_CLAIM_QUEUED_SQL)
            .bind(space_id.as_str())
            .fetch_optional(&mut **conn)
            .await
            .map_err(|err| map_pg("pg_claim_queued", err))?,
    };
    let expired_probe: Vec<(String, i64)> = match tx {
        BackendConn::Sqlite(conn) => sqlx::query_as(SQLITE_CLAIM_EXPIRED_PROBE_SQL)
            .bind(space_id.as_str())
            .bind(now_ms)
            .fetch_all(&mut **conn)
            .await
            .map_err(|err| internal_not_committed("sqlite_claim_expired_probe", err.to_string()))?,
        BackendConn::Postgres(conn) => sqlx::query_as(PG_CLAIM_EXPIRED_PROBE_SQL)
            .bind(space_id.as_str())
            .bind(now_ms)
            .fetch_all(&mut **conn)
            .await
            .map_err(|err| map_pg("pg_claim_expired_probe", err))?,
    };
    let expired: Option<(String, i64)> = if expired_probe.len() < EXPIRED_LEASE_PROBE_LIMIT {
        expired_probe
            .into_iter()
            .min_by(|(ja, sa), (jb, sb)| sa.cmp(sb).then_with(|| ja.cmp(jb)))
    } else {
        let max_seq = queued.as_ref().map_or(i64::MAX, |(_, seq)| *seq);
        match tx {
            BackendConn::Sqlite(conn) => sqlx::query_as(SQLITE_CLAIM_EXPIRED_FIFO_SQL)
                .bind(space_id.as_str())
                .bind(now_ms)
                .bind(max_seq)
                .fetch_optional(&mut **conn)
                .await
                .map_err(|err| {
                    internal_not_committed("sqlite_claim_expired_fifo", err.to_string())
                })?,
            BackendConn::Postgres(conn) => sqlx::query_as(PG_CLAIM_EXPIRED_FIFO_SQL)
                .bind(space_id.as_str())
                .bind(now_ms)
                .bind(max_seq)
                .fetch_optional(&mut **conn)
                .await
                .map_err(|err| map_pg("pg_claim_expired_fifo", err))?,
        }
    };
    Ok([queued, expired]
        .into_iter()
        .flatten()
        .min_by(|(ja, sa), (jb, sb)| sa.cmp(sb).then_with(|| ja.cmp(jb))))
}

/// Heartbeats can change the visible progress of a running job without a SpaceSeq.
/// Read the O(1) (at most 32 mask buckets) per-Space progress version table and
/// hash only masks satisfied by `caller_mask`, so hidden running jobs never
/// trigger spurious `CursorStale` or linear scans of `content_jobs`.
async fn job_progress_digest(
    tx: &mut BackendConn<'_>,
    space_id: &SpaceId,
    caller_mask: i32,
    states: &[JobState],
) -> Result<Option<ContentDigest>, PortError> {
    if !states.is_empty() && !states.contains(&JobState::Running) {
        return Ok(None);
    }
    type ProgressVersionRow = (i32, i64);
    let rows: Vec<ProgressVersionRow> = match tx {
        BackendConn::Sqlite(conn) => {
            sqlx::query_as::<_, ProgressVersionRow>(SQLITE_JOB_PROGRESS_DIGEST_SQL)
                .bind(space_id.as_str())
                .fetch_all(&mut **conn)
                .await
                .map_err(|err| {
                    internal_not_committed("sqlite_job_progress_digest", err.to_string())
                })?
        }
        BackendConn::Postgres(conn) => {
            sqlx::query_as::<_, ProgressVersionRow>(PG_JOB_PROGRESS_DIGEST_SQL)
                .bind(space_id.as_str())
                .fetch_all(&mut **conn)
                .await
                .map_err(|err| crate::runtime::pg_read_error("job_progress_digest", err))?
        }
    };
    let mut hash = blake3::Hasher::new();
    for (mask, version) in rows {
        if (mask & caller_mask) == mask {
            hash.update(&mask.to_be_bytes());
            hash.update(&version.to_be_bytes());
        }
    }
    Ok(Some(ContentDigest::from_bytes(*hash.finalize().as_bytes())))
}

const ALL_DOC_CLASSES_MASK: i32 = 31;

/// Enumerate every 5-bit `required_classes_mask` value satisfied by `caller_mask`.
/// Returns `None` when the caller holds all five document classes so `list_jobs`
/// can use the mask-free indexes directly without a residual bitmask filter.
fn compatible_job_masks(caller_mask: i32) -> Option<Vec<i32>> {
    let effective = caller_mask & ALL_DOC_CLASSES_MASK;
    if effective == ALL_DOC_CLASSES_MASK {
        return None;
    }
    let mut masks = Vec::with_capacity(1usize << effective.count_ones());
    let mut sub = effective;
    loop {
        masks.push(sub);
        if sub == 0 {
            break;
        }
        sub = (sub - 1) & effective;
    }
    Some(masks)
}

fn jobs_page_arms(
    caller_mask: i32,
    state_strs: &[&'static str],
) -> Vec<(Option<&'static str>, Option<i32>)> {
    let states: Vec<Option<&'static str>> =
        if state_strs.is_empty() || state_strs.len() >= ALL_JOB_STATE_COUNT {
            vec![None]
        } else {
            state_strs.iter().copied().map(Some).collect()
        };
    let masks: Vec<Option<i32>> = match compatible_job_masks(caller_mask) {
        None => vec![None],
        Some(submasks) => submasks.into_iter().map(Some).collect(),
    };
    let mut arms = Vec::with_capacity(states.len() * masks.len());
    for state in states {
        for &mask in &masks {
            arms.push((state, mask));
        }
    }
    arms
}

fn push_sqlite_jobs_arm_sql(
    qb: &mut sqlx::QueryBuilder<sqlx::Sqlite>,
    space_id: &str,
    base_cut_i64: i64,
    arm: (Option<&'static str>, Option<i32>),
    after_key: Option<&(i64, String)>,
    fetch_limit: i64,
    keys_only: bool,
) {
    let (single_state, exact_mask) = arm;
    if keys_only {
        qb.push("SELECT job_id, created_seq FROM content_jobs WHERE space_id = ");
    } else {
        qb.push("SELECT job_id, job_kind, CASE WHEN length(payload_msgpack) <= ");
        qb.push_bind(MAX_JOB_WIRE_BYTES as i64);
        qb.push(
            " THEN payload_msgpack END, payload_erased_by_purge,
                    state, completed_units, total_units, lease_epoch, artifacts_json, created_seq
             FROM content_jobs
             WHERE space_id = ",
        );
    }
    qb.push_bind(space_id);
    if let Some(state) = single_state {
        qb.push(" AND state = ");
        qb.push_bind(state);
    }
    if let Some(mask) = exact_mask {
        qb.push(" AND required_classes_mask = ");
        qb.push_bind(mask);
    }
    if let Some((after_seq, after_id)) = after_key {
        let bound_seq = base_cut_i64.min(*after_seq);
        qb.push(" AND created_seq <= ");
        qb.push_bind(bound_seq);
        qb.push(" AND (created_seq < ");
        qb.push_bind(*after_seq);
        qb.push(" OR (created_seq = ");
        qb.push_bind(*after_seq);
        qb.push(" AND job_id > ");
        qb.push_bind(after_id.as_str());
        qb.push("))");
    } else {
        qb.push(" AND created_seq <= ");
        qb.push_bind(base_cut_i64);
    }
    qb.push(" ORDER BY created_seq DESC, job_id ASC LIMIT ");
    qb.push_bind(fetch_limit);
}

fn push_sqlite_jobs_page_sql(
    qb: &mut sqlx::QueryBuilder<sqlx::Sqlite>,
    space_id: &str,
    base_cut_i64: i64,
    caller_mask: i32,
    state_strs: &[&'static str],
    after_key: Option<&(i64, String)>,
    fetch_limit: i64,
) -> bool {
    let arms = jobs_page_arms(caller_mask, state_strs);
    if arms.len() == 1 {
        push_sqlite_jobs_arm_sql(
            qb,
            space_id,
            base_cut_i64,
            arms[0],
            after_key,
            fetch_limit,
            false,
        );
        true
    } else {
        // Project only covering `(job_id, created_seq)` inside each UNION ALL arm so
        // SQLite never copies `payload_msgpack` BLOBs into temp B-trees, then fetch
        // full rows by PK for at most `fetch_limit` winners.
        qb.push("SELECT cj.job_id, cj.job_kind, CASE WHEN length(cj.payload_msgpack) <= ");
        qb.push_bind(MAX_JOB_WIRE_BYTES as i64);
        qb.push(
            " THEN cj.payload_msgpack END, cj.payload_erased_by_purge,
                    cj.state, cj.completed_units, cj.total_units, cj.lease_epoch,
                    cj.artifacts_json, cj.created_seq
             FROM (
                 SELECT job_id, created_seq FROM (",
        );
        for (idx, arm) in arms.into_iter().enumerate() {
            if idx > 0 {
                qb.push(" UNION ALL ");
            }
            qb.push("SELECT * FROM (");
            push_sqlite_jobs_arm_sql(
                qb,
                space_id,
                base_cut_i64,
                arm,
                after_key,
                fetch_limit,
                true,
            );
            qb.push(")");
        }
        qb.push(") ORDER BY created_seq DESC, job_id ASC LIMIT ");
        qb.push_bind(fetch_limit);
        qb.push(") AS winners CROSS JOIN content_jobs cj ON cj.space_id = ");
        qb.push_bind(space_id);
        qb.push(
            " AND cj.job_id = winners.job_id ORDER BY winners.created_seq DESC, winners.job_id ASC",
        );
        false
    }
}

fn push_pg_jobs_arm_sql(
    qb: &mut sqlx::QueryBuilder<sqlx::Postgres>,
    space_id: &str,
    base_cut_i64: i64,
    arm: (Option<&'static str>, Option<i32>),
    after_key: Option<&(i64, String)>,
    fetch_limit: i64,
    keys_only: bool,
) {
    let (single_state, exact_mask) = arm;
    if keys_only {
        qb.push("SELECT job_id, created_seq FROM content_jobs WHERE space_id = ");
    } else {
        qb.push("SELECT job_id, job_kind, CASE WHEN length(payload_msgpack) <= ");
        qb.push_bind(MAX_JOB_WIRE_BYTES as i64);
        qb.push(
            " THEN payload_msgpack END, payload_erased_by_purge::BIGINT AS pe,
                    state, completed_units, total_units, lease_epoch, artifacts_json, created_seq
             FROM content_jobs
             WHERE space_id = ",
        );
    }
    qb.push_bind(space_id);
    if let Some(state) = single_state {
        qb.push(" AND state = ");
        qb.push_bind(state);
    }
    if let Some(mask) = exact_mask {
        qb.push(" AND required_classes_mask = ");
        qb.push_bind(mask);
    }
    if let Some((after_seq, after_id)) = after_key {
        let bound_seq = base_cut_i64.min(*after_seq);
        qb.push(" AND created_seq <= ");
        qb.push_bind(bound_seq);
        qb.push(" AND (created_seq < ");
        qb.push_bind(*after_seq);
        qb.push(" OR (created_seq = ");
        qb.push_bind(*after_seq);
        qb.push(" AND job_id COLLATE \"C\" > ");
        qb.push_bind(after_id.as_str());
        qb.push("))");
    } else {
        qb.push(" AND created_seq <= ");
        qb.push_bind(base_cut_i64);
    }
    qb.push(" ORDER BY created_seq DESC, job_id COLLATE \"C\" ASC LIMIT ");
    qb.push_bind(fetch_limit);
}

fn push_pg_jobs_page_sql(
    qb: &mut sqlx::QueryBuilder<sqlx::Postgres>,
    space_id: &str,
    base_cut_i64: i64,
    caller_mask: i32,
    state_strs: &[&'static str],
    after_key: Option<&(i64, String)>,
    fetch_limit: i64,
) -> bool {
    let arms = jobs_page_arms(caller_mask, state_strs);
    if arms.len() == 1 {
        push_pg_jobs_arm_sql(
            qb,
            space_id,
            base_cut_i64,
            arms[0],
            after_key,
            fetch_limit,
            false,
        );
        true
    } else {
        // Project only covering `(job_id, created_seq)` inside each UNION ALL arm so
        // PostgreSQL uses Index Only Scans without fetching heap/TOAST BLOBs for
        // discarded rows, materialize the `<= fetch_limit` winners, and drive a
        // LATERAL PK lookup per winner so PG never swaps `content_jobs` to the outer side.
        qb.push(
            "WITH winners AS MATERIALIZED (
                 SELECT job_id, created_seq FROM (",
        );
        for (idx, arm) in arms.into_iter().enumerate() {
            if idx > 0 {
                qb.push(" UNION ALL ");
            }
            qb.push("(");
            push_pg_jobs_arm_sql(
                qb,
                space_id,
                base_cut_i64,
                arm,
                after_key,
                fetch_limit,
                true,
            );
            qb.push(")");
        }
        qb.push(") AS filtered_jobs ORDER BY created_seq DESC, job_id COLLATE \"C\" ASC LIMIT ");
        qb.push_bind(fetch_limit);
        qb.push(") SELECT cj.job_id, cj.job_kind, CASE WHEN length(cj.payload_msgpack) <= ");
        qb.push_bind(MAX_JOB_WIRE_BYTES as i64);
        qb.push(
            " THEN cj.payload_msgpack END, cj.payload_erased_by_purge::BIGINT AS pe,
                     cj.state, cj.completed_units, cj.total_units, cj.lease_epoch,
                     cj.artifacts_json, cj.created_seq
              FROM winners w
              JOIN LATERAL (
                  SELECT cj.job_id, cj.job_kind, cj.payload_msgpack,
                         cj.payload_erased_by_purge, cj.state, cj.completed_units,
                         cj.total_units, cj.lease_epoch, cj.artifacts_json, cj.created_seq
                  FROM content_jobs cj
                  WHERE cj.space_id = ",
        );
        qb.push_bind(space_id);
        qb.push(
            " AND cj.job_id = w.job_id
                  LIMIT 1
              ) cj ON TRUE
              ORDER BY w.created_seq DESC, w.job_id COLLATE \"C\" ASC",
        );
        false
    }
}

#[cfg(any(test, feature = "test-support"))]
impl CanonicalStore {
    /// Returns the joined `EXPLAIN QUERY PLAN` (SQLite) or `EXPLAIN (COSTS OFF)`
    /// (PostgreSQL, with `SET LOCAL enable_seqscan = off`) output for the exact
    /// production `list_jobs` page SQL.
    pub async fn explain_list_jobs_plan_for_test(
        &self,
        space_id: &SpaceId,
        base_cut: SpaceSeq,
        caller_mask: i32,
        states: &[JobState],
        after_key: Option<(SpaceSeq, JobId)>,
        limit: u16,
    ) -> Result<String, PortError> {
        let space_str = space_id.as_str().to_owned();
        let base_cut_i64 = base_cut.get() as i64;
        let states_owned = states.to_vec();
        let after_owned = after_key.map(|(s, id)| (s.get() as i64, id.as_str().to_owned()));
        let fetch_limit = i64::from(limit) + 1;
        self.with_read_tx(|tx| {
            Box::pin(async move {
                let state_strs = unique_job_state_strs(&states_owned);
                match tx {
                    BackendConn::Sqlite(conn) => {
                        let mut qb = sqlx::QueryBuilder::<sqlx::Sqlite>::new("EXPLAIN QUERY PLAN ");
                        push_sqlite_jobs_page_sql(
                            &mut qb,
                            &space_str,
                            base_cut_i64,
                            caller_mask,
                            &state_strs,
                            after_owned.as_ref(),
                            fetch_limit,
                        );
                        let rows: Vec<(i64, i64, i64, String)> = qb
                            .build_query_as()
                            .fetch_all(&mut **conn)
                            .await
                            .map_err(|err| {
                                internal_not_committed("sqlite_explain_list_jobs", err.to_string())
                            })?;
                        Ok(rows
                            .into_iter()
                            .map(|(_, _, _, detail)| detail)
                            .collect::<Vec<_>>()
                            .join("\n"))
                    }
                    BackendConn::Postgres(conn) => {
                        sqlx::query("SET LOCAL enable_seqscan = off")
                            .execute(&mut **conn)
                            .await
                            .map_err(|err| {
                                crate::runtime::pg_read_error("pg_explain_disable_seqscan", err)
                            })?;
                        let mut qb =
                            sqlx::QueryBuilder::<sqlx::Postgres>::new("EXPLAIN (COSTS OFF) ");
                        push_pg_jobs_page_sql(
                            &mut qb,
                            &space_str,
                            base_cut_i64,
                            caller_mask,
                            &state_strs,
                            after_owned.as_ref(),
                            fetch_limit,
                        );
                        let rows: Vec<String> = qb
                            .build_query_scalar()
                            .fetch_all(&mut **conn)
                            .await
                            .map_err(|err| {
                                crate::runtime::pg_read_error("pg_explain_list_jobs", err)
                            })?;
                        Ok(rows.join("\n"))
                    }
                }
            })
        })
        .await
    }

    /// Returns the joined `EXPLAIN QUERY PLAN` (SQLite) or `EXPLAIN (COSTS OFF)`
    /// (PostgreSQL, with `SET LOCAL enable_seqscan = off`) output for the exact
    /// production `job_progress_digest` SQL.
    pub async fn explain_job_progress_digest_plan_for_test(
        &self,
        space_id: &SpaceId,
        _caller_mask: i32,
    ) -> Result<String, PortError> {
        let space_str = space_id.as_str().to_owned();
        self.with_read_tx(|tx| {
            Box::pin(async move {
                match tx {
                    BackendConn::Sqlite(conn) => {
                        let mut qb = sqlx::QueryBuilder::<sqlx::Sqlite>::new("EXPLAIN QUERY PLAN ");
                        qb.push(SQLITE_JOB_PROGRESS_DIGEST_SQL);
                        let rows: Vec<(i64, i64, i64, String)> = qb
                            .build_query_as()
                            .bind(&space_str)
                            .fetch_all(&mut **conn)
                            .await
                            .map_err(|err| {
                                internal_not_committed(
                                    "sqlite_explain_job_progress_digest",
                                    err.to_string(),
                                )
                            })?;
                        Ok(rows
                            .into_iter()
                            .map(|(_, _, _, detail)| detail)
                            .collect::<Vec<_>>()
                            .join("\n"))
                    }
                    BackendConn::Postgres(conn) => {
                        sqlx::query("SET LOCAL enable_seqscan = off")
                            .execute(&mut **conn)
                            .await
                            .map_err(|err| {
                                crate::runtime::pg_read_error("pg_explain_disable_seqscan", err)
                            })?;
                        let mut qb =
                            sqlx::QueryBuilder::<sqlx::Postgres>::new("EXPLAIN (COSTS OFF) ");
                        qb.push(PG_JOB_PROGRESS_DIGEST_SQL);
                        let rows: Vec<String> = qb
                            .build_query_scalar()
                            .bind(&space_str)
                            .fetch_all(&mut **conn)
                            .await
                            .map_err(|err| {
                                crate::runtime::pg_read_error("pg_explain_job_progress_digest", err)
                            })?;
                        Ok(rows.join("\n"))
                    }
                }
            })
        })
        .await
    }

    /// Returns the joined `EXPLAIN QUERY PLAN` (SQLite) or `EXPLAIN (COSTS OFF)`
    /// (PostgreSQL, with `SET LOCAL enable_seqscan = off`) output for the exact
    /// production `claim_next_job` candidate-selection SQL.
    pub async fn explain_claim_next_job_plan_for_test(
        &self,
        space_id: &SpaceId,
        now_ms: i64,
    ) -> Result<String, PortError> {
        let space_str = space_id.as_str().to_owned();
        self.with_read_tx(|tx| {
            Box::pin(async move {
                match tx {
                    BackendConn::Sqlite(conn) => {
                        let mut sections = Vec::with_capacity(3);
                        let q_rows: Vec<(i64, i64, i64, String)> = sqlx::query_as(
                            sqlx::AssertSqlSafe(format!(
                                "EXPLAIN QUERY PLAN {SQLITE_CLAIM_QUEUED_SQL}"
                            )),
                        )
                        .bind(&space_str)
                        .fetch_all(&mut **conn)
                        .await
                        .map_err(|err| {
                            internal_not_committed("sqlite_explain_claim_queued", err.to_string())
                        })?;
                        sections.extend(q_rows.into_iter().map(|(_, _, _, d)| d));

                        let p_rows: Vec<(i64, i64, i64, String)> = sqlx::query_as(
                            sqlx::AssertSqlSafe(format!(
                                "EXPLAIN QUERY PLAN {SQLITE_CLAIM_EXPIRED_PROBE_SQL}"
                            )),
                        )
                        .bind(&space_str)
                        .bind(now_ms)
                        .fetch_all(&mut **conn)
                        .await
                        .map_err(|err| {
                            internal_not_committed("sqlite_explain_claim_probe", err.to_string())
                        })?;
                        sections.extend(p_rows.into_iter().map(|(_, _, _, d)| d));

                        let f_rows: Vec<(i64, i64, i64, String)> =
                            sqlx::query_as(sqlx::AssertSqlSafe(format!(
                                "EXPLAIN QUERY PLAN {SQLITE_CLAIM_EXPIRED_FIFO_SQL}"
                            )))
                            .bind(&space_str)
                            .bind(now_ms)
                            .bind(i64::MAX)
                            .fetch_all(&mut **conn)
                            .await
                            .map_err(|err| {
                                internal_not_committed("sqlite_explain_claim_fifo", err.to_string())
                            })?;
                        sections.extend(f_rows.into_iter().map(|(_, _, _, d)| d));

                        Ok(sections.join("\n"))
                    }
                    BackendConn::Postgres(conn) => {
                        sqlx::query("SET LOCAL enable_seqscan = off")
                            .execute(&mut **conn)
                            .await
                            .map_err(|err| {
                                crate::runtime::pg_read_error("pg_explain_disable_seqscan", err)
                            })?;
                        let mut sections = Vec::with_capacity(3);
                        let q_rows: Vec<String> = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
                            "EXPLAIN (COSTS OFF) {PG_CLAIM_QUEUED_SQL}"
                        )))
                        .bind(&space_str)
                        .fetch_all(&mut **conn)
                        .await
                        .map_err(|err| {
                            crate::runtime::pg_read_error("pg_explain_claim_queued", err)
                        })?;
                        sections.extend(q_rows);

                        let p_rows: Vec<String> = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
                            "EXPLAIN (COSTS OFF) {PG_CLAIM_EXPIRED_PROBE_SQL}"
                        )))
                        .bind(&space_str)
                        .bind(now_ms)
                        .fetch_all(&mut **conn)
                        .await
                        .map_err(|err| {
                            crate::runtime::pg_read_error("pg_explain_claim_probe", err)
                        })?;
                        sections.extend(p_rows);

                        let f_rows: Vec<String> = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
                            "EXPLAIN (COSTS OFF) {PG_CLAIM_EXPIRED_FIFO_SQL}"
                        )))
                        .bind(&space_str)
                        .bind(now_ms)
                        .bind(i64::MAX)
                        .fetch_all(&mut **conn)
                        .await
                        .map_err(|err| {
                            crate::runtime::pg_read_error("pg_explain_claim_fifo", err)
                        })?;
                        sections.extend(f_rows);

                        Ok(sections.join("\n"))
                    }
                }
            })
        })
        .await
    }

    /// Explains the production `collab_sessions` recovery/takeover SQL constants on
    /// SQLite (all 4 queries) or PostgreSQL (all 3 dual-DB queries) so tests assert
    /// `idx_collab_sessions_unclosed` usage against the real SQL strings.
    #[cfg(any(test, feature = "test-support"))]
    pub async fn explain_collab_unclosed_plans_for_test(
        &self,
        space_id: &SpaceId,
    ) -> Result<Vec<(&'static str, String)>, PortError> {
        let space_str = space_id.as_str().to_owned();
        self.with_read_tx(|tx| {
            Box::pin(async move {
                match tx {
                    BackendConn::Sqlite(conn) => {
                        let mut plans = Vec::with_capacity(4);
                        for (label, rows) in [
                            (
                                "LIST_FENCED_COLLAB_LEASES_SQL",
                                sqlx::query_as::<_, (i64, i64, i64, String)>(sqlx::AssertSqlSafe(
                                    format!(
                                        "EXPLAIN QUERY PLAN {}",
                                        admission::LIST_FENCED_COLLAB_LEASES_SQL
                                    ),
                                ))
                                .bind(&space_str)
                                .bind(64i64)
                                .fetch_all(&mut **conn)
                                .await
                                .map_err(|e| internal_not_committed("eqp_fenced", e.to_string()))?,
                            ),
                            (
                                "LIST_OWNED_ACTIVE_COLLAB_SESSIONS_SQL",
                                sqlx::query_as::<_, (i64, i64, i64, String)>(sqlx::AssertSqlSafe(
                                    format!(
                                        "EXPLAIN QUERY PLAN {}",
                                        admission::LIST_OWNED_ACTIVE_COLLAB_SESSIONS_SQL
                                    ),
                                ))
                                .bind(&space_str)
                                .bind("owner-1")
                                .bind(64i64)
                                .fetch_all(&mut **conn)
                                .await
                                .map_err(|e| internal_not_committed("eqp_owned", e.to_string()))?,
                            ),
                            (
                                "FENCE_ROOMS_ON_TAKEOVER_SQL",
                                sqlx::query_as::<_, (i64, i64, i64, String)>(sqlx::AssertSqlSafe(
                                    format!("EXPLAIN QUERY PLAN {FENCE_ROOMS_ON_TAKEOVER_SQL}"),
                                ))
                                .bind(&space_str)
                                .fetch_all(&mut **conn)
                                .await
                                .map_err(|e| {
                                    internal_not_committed("eqp_takeover", e.to_string())
                                })?,
                            ),
                            (
                                "RECONCILE_SQLITE_ACTIVE_COLLAB_SQL",
                                sqlx::query_as::<_, (i64, i64, i64, String)>(sqlx::AssertSqlSafe(
                                    format!(
                                        "EXPLAIN QUERY PLAN {RECONCILE_SQLITE_ACTIVE_COLLAB_SQL}"
                                    ),
                                ))
                                .fetch_all(&mut **conn)
                                .await
                                .map_err(|e| {
                                    internal_not_committed("eqp_reconcile", e.to_string())
                                })?,
                            ),
                        ] {
                            let joined = rows
                                .into_iter()
                                .map(|(_, _, _, detail)| detail)
                                .collect::<Vec<_>>()
                                .join(" | ");
                            plans.push((label, joined));
                        }
                        Ok(plans)
                    }
                    BackendConn::Postgres(conn) => {
                        let mut plans = Vec::with_capacity(3);
                        let p_fenced: Vec<String> =
                            sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
                                "EXPLAIN (COSTS OFF) {}",
                                admission::LIST_FENCED_COLLAB_LEASES_SQL
                            )))
                            .bind(&space_str)
                            .bind(64i64)
                            .fetch_all(&mut **conn)
                            .await
                            .map_err(|e| crate::runtime::pg_read_error("pg_eqp_fenced", e))?;
                        plans.push(("LIST_FENCED_COLLAB_LEASES_SQL", p_fenced.join("\n")));

                        let p_owned: Vec<String> =
                            sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
                                "EXPLAIN (COSTS OFF) {}",
                                admission::LIST_OWNED_ACTIVE_COLLAB_SESSIONS_SQL
                            )))
                            .bind(&space_str)
                            .bind("owner-1")
                            .bind(64i64)
                            .fetch_all(&mut **conn)
                            .await
                            .map_err(|e| crate::runtime::pg_read_error("pg_eqp_owned", e))?;
                        plans.push(("LIST_OWNED_ACTIVE_COLLAB_SESSIONS_SQL", p_owned.join("\n")));

                        let p_takeover: Vec<String> = sqlx::query_scalar(sqlx::AssertSqlSafe(
                            format!("EXPLAIN (COSTS OFF) {FENCE_ROOMS_ON_TAKEOVER_SQL}"),
                        ))
                        .bind(&space_str)
                        .fetch_all(&mut **conn)
                        .await
                        .map_err(|e| crate::runtime::pg_read_error("pg_eqp_takeover", e))?;
                        plans.push(("FENCE_ROOMS_ON_TAKEOVER_SQL", p_takeover.join("\n")));

                        Ok(plans)
                    }
                }
            })
        })
        .await
    }
}

async fn query_jobs_page_tx(
    tx: &mut BackendConn<'_>,
    space_id: &SpaceId,
    base_cut_i64: i64,
    caller_mask: i32,
    states: &[JobState],
    after_key: Option<&(i64, String)>,
    fetch_limit: i64,
) -> Result<Vec<(i64, ContentJob)>, PortError> {
    let state_strs = unique_job_state_strs(states);

    type RawJob = (
        String,
        String,
        Option<Vec<u8>>,
        i64,
        String,
        i64,
        Option<i64>,
        i64,
        String,
        i64,
    );
    let mut out = Vec::with_capacity(fetch_limit as usize);
    let mut after = after_key.cloned();
    // Bound payloads only after the index-only UNION selects its winners.
    // If an oversized row is hidden, seek past it to fill the page and lookahead.
    while (out.len() as i64) < fetch_limit {
        let remaining = fetch_limit - out.len() as i64;
        macro_rules! read {
            ($conn:expr, $dialect:ty, $build:ident) => {{
                let mut qb = sqlx::QueryBuilder::<$dialect>::new("");
                let persistent = $build(
                    &mut qb,
                    space_id.as_str(),
                    base_cut_i64,
                    caller_mask,
                    &state_strs,
                    after.as_ref(),
                    remaining,
                );
                qb.build_query_as::<RawJob>()
                    .persistent(persistent)
                    .fetch_all(&mut **$conn)
                    .await
            }};
        }
        let rows = match tx {
            BackendConn::Sqlite(conn) => read!(conn, sqlx::Sqlite, push_sqlite_jobs_page_sql)
                .map_err(|err| internal_not_committed("sqlite_list_jobs", err.to_string()))?,
            BackendConn::Postgres(conn) => read!(conn, sqlx::Postgres, push_pg_jobs_page_sql)
                .map_err(|err| crate::runtime::pg_read_error("pg_list_jobs", err))?,
        };
        let full = rows.len() as i64 == remaining;
        if full {
            after = rows.last().map(|(id, .., seq)| (*seq, id.clone()));
        }
        for (jid, jk, pmsg, pe, st, comp, tot, le, art, cseq) in rows {
            if oversized_export(&jk, pe, pmsg.as_deref()) {
                continue;
            }
            let job = decode_content_job_row(jid, jk, pmsg, pe, st, comp, tot, le, art)?;
            out.push((cseq, job));
        }
        if !full {
            break;
        }
    }
    Ok(out)
}

async fn load_job_owner_notes_tx(
    tx: &mut BackendConn<'_>,
    space_id: &SpaceId,
    job_id: &JobId,
) -> Result<Vec<NoteId>, PortError> {
    let raw: Vec<String> = match tx {
        BackendConn::Sqlite(conn) => {
            let rows = sqlx::query(
                "SELECT note_id FROM payload_owners
                 WHERE space_id = ? AND payload_kind = 'content_job' AND payload_id = ?",
            )
            .bind(space_id.as_str())
            .bind(job_id.as_str())
            .fetch_all(&mut **conn)
            .await
            .map_err(|err| internal_not_committed("sqlite_load_job_owners", err.to_string()))?;
            rows.into_iter().map(|r| r.get("note_id")).collect()
        }
        BackendConn::Postgres(conn) => {
            let rows = sqlx::query(
                "SELECT note_id FROM payload_owners
                 WHERE space_id = $1 AND payload_kind = 'content_job' AND payload_id = $2",
            )
            .bind(space_id.as_str())
            .bind(job_id.as_str())
            .fetch_all(&mut **conn)
            .await
            .map_err(|err| internal_not_committed("pg_load_job_owners", err.to_string()))?;
            rows.into_iter().map(|r| r.get("note_id")).collect()
        }
    };
    let mut notes = Vec::with_capacity(raw.len());
    for s in raw {
        if let Ok(nid) = NoteId::parse(&s) {
            notes.push(nid);
        }
    }
    Ok(notes)
}

async fn cancel_job_impl(
    store: &CanonicalStore,
    ctx: SpaceContext,
    request: Mutation<CancelJob>,
) -> Result<Committed<ContentJob>, PortError> {
    let deadline = crate::domain::common::CommandDeadline::start(&ctx.budget, "cancel_job");
    validate_mutation_identity(&ctx, &request.identity)?;
    crate::domain::common::require_empty_preconditions(&request.preconditions)?;
    let space_rec = deadline
        .prepare(&ctx.budget, || {
            store.read_space_fast_or_pool(&ctx.scope().space_id, Some(&ctx.budget))
        })
        .await?;
    space_rec.scope.check(ctx.scope())?;

    let fp = format!(
        "job={};expected_lease={}",
        request.input.job.as_str(),
        request.input.expected_lease.get()
    );
    let idemp = derive_command_identity_spec(&ctx, &request.identity, "cancel_job", fp.as_bytes())
        .for_job(ctx.auth(), Some(&request.input.job), &[], None);

    let scope = space_rec.scope.clone();
    let active_epoch = space_rec.active_epoch;
    let auth = ctx.auth().clone();
    let input = request.input;

    let intent = PreparedWriteIntent {
        scope: scope.clone(),
        active_epoch,
        idempotency: Some(idemp),
        source_note_ids: Vec::new(),
        staged_bytes: 0,
        required_semantic_cut: None,
        execute: Box::new(move |tx, item_ctx| {
            Box::pin(async move {
                let live_space = load_space_record(tx, &scope.space_id).await?;
                authorize_job_write_on_space(&auth, &live_space.space, None)?;

                let Some(loaded) = load_job_row_opt_tx(tx, &scope.space_id, &input.job).await?
                else {
                    return Err(DomainError::ResourceNotFound.into());
                };

                let taint = authorize_job_row_access(&live_space.space, &auth, &loaded)?;
                item_ctx.record_delivery_taint(auth.clone(), taint);
                let mut cur_job = loaded.job;
                authorize_job_write_on_space(&auth, &live_space.space, Some(&cur_job.kind))?;

                if cur_job.lease != input.expected_lease {
                    return Err(DomainError::validation(ValidationReason::InvalidAuthority).into());
                }
                if !matches!(cur_job.state, JobState::Queued | JobState::Running) {
                    return Err(DomainError::validation(ValidationReason::InvalidState).into());
                }

                let new_lease = cur_job.lease.checked_next()?;
                let seq = item_ctx.alloc_next_seq()?;
                let rev_id = new_revision_id()?;
                let seq_i64 = seq.get() as i64;
                let lease_i64 = new_lease.get() as i64;

                match tx {
                    BackendConn::Sqlite(conn) => {
                        sqlx::query(
                            "UPDATE content_jobs
                             SET state = 'cancelled',
                                 lease_owner = NULL,
                                 lease_until_ms = NULL,
                                 claim_space_epoch = NULL,
                                 lease_epoch = ?,
                                 updated_seq = ?
                             WHERE space_id = ? AND job_id = ?",
                        )
                        .bind(lease_i64)
                        .bind(seq_i64)
                        .bind(scope.space_id.as_str())
                        .bind(input.job.as_str())
                        .execute(&mut **conn)
                        .await
                        .map_err(|err| {
                            internal_not_committed("sqlite_cancel_job", err.to_string())
                        })?;
                    }
                    BackendConn::Postgres(conn) => {
                        sqlx::query(
                            "UPDATE content_jobs
                             SET state = 'cancelled',
                                 lease_owner = NULL,
                                 lease_until_ms = NULL,
                                 claim_space_epoch = NULL,
                                 lease_epoch = $1,
                                 updated_seq = $2
                             WHERE space_id = $3 AND job_id = $4",
                        )
                        .bind(lease_i64)
                        .bind(seq_i64)
                        .bind(scope.space_id.as_str())
                        .bind(input.job.as_str())
                        .execute(&mut **conn)
                        .await
                        .map_err(|err| internal_not_committed("pg_cancel_job", err.to_string()))?;
                    }
                }

                if matches!(cur_job.kind, ContentJobKind::Import { .. }) {
                    archive_import::release_import_source_tx(tx, &scope, &input.job).await?;
                }
                cur_job.state = JobState::Cancelled;
                cur_job.lease = new_lease;

                let owner_notes = load_job_owner_notes_tx(tx, &scope.space_id, &input.job).await?;
                let receipt = MutationReceiptToken::new(scope.clone(), seq)?;
                let full_resp = StoredCommittedJobV1 {
                    value: (&cur_job).into(),
                    receipt: receipt.clone(),
                };
                let full_bytes = CanonicalStore::encode_command_outcome(&full_resp)?;
                let (detail_blob, sanitized_blob) = if !owner_notes.is_empty() {
                    let mut san_job = cur_job.clone();
                    if matches!(san_job.kind, ContentJobKind::Export { .. }) {
                        san_job.kind = sanitize_erased_job_kind("export")?;
                        san_job.artifacts.clear();
                    }
                    let san_resp = StoredCommittedJobV1 {
                        value: (&san_job).into(),
                        receipt,
                    };
                    (
                        Some(full_bytes.clone()),
                        CanonicalStore::encode_command_outcome(&san_resp)?,
                    )
                } else {
                    (None, full_bytes.clone())
                };

                let cmd_id = new_prefixed_hex_id("cmd_")?;
                let payload_id = format!("eff:{cmd_id}");
                let range = CommandSeqRange::new(seq, seq)?;
                let cp = build_effect_payload_draft(
                    payload_id,
                    scope,
                    range,
                    "cancel_job",
                    EffectBodyV1::AwaitProjection {
                        reason: StoredAwaitReasonV1::UnknownEffect,
                    },
                    Vec::new(),
                )?;

                Ok(ItemCommitArtifacts {
                    command_id: cmd_id,
                    command_kind: "cancel_job".to_owned(),
                    events: vec![BatchEventDraft {
                        space_seq: seq,
                        entity_type: "job".to_owned(),
                        entity_id: input.job.as_str().to_owned(),
                        op_kind: "edit".to_owned(),
                        rev_id,
                        lifecycle: Lifecycle::Active,
                        doc_class: None,
                    }],
                    change_payload: Some(cp),
                    receipt_detail_blob: detail_blob,
                    receipt_sanitized_blob: sanitized_blob,
                    receipt_owner_note_ids: owner_notes,
                    response_bytes: full_bytes,
                })
            })
        }),
    };

    let (stored, replayed) = deadline
        .submit_with_replay::<StoredCommittedJobV1>(store, &ctx.budget, intent)
        .await?;
    Ok(stored.into_committed(replayed))
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct StoredClaimedJobV1 {
    job: StoredContentJobV1,
    lease_owner: String,
    lease_until_ms: i64,
    attempts: u64,
    payload_erased_by_purge: bool,
}

pub(crate) async fn job_clock_ms(tx: &mut BackendConn<'_>) -> Result<i64, PortError> {
    match tx {
        BackendConn::Sqlite(_) => now_unix_ms(),
        BackendConn::Postgres(conn) => {
            sqlx::query_scalar("SELECT floor(extract(epoch from clock_timestamp()) * 1000)::BIGINT")
                .fetch_one(&mut **conn)
                .await
                .map_err(|err| crate::runtime::pg_read_error("pg_job_clock", err))
        }
    }
}

async fn next_claimable_job(
    tx: &mut BackendConn<'_>,
    scope: &HistoryScope,
    active_epoch: LeaseEpoch,
    class: Option<ArchiveJobClass>,
    lock: bool,
) -> Result<Option<JobId>, PortError> {
    let now = job_clock_ms(tx).await?;
    let epoch = active_epoch.get() as i64;
    let mut after = (0_i64, String::new());
    loop {
        macro_rules! head {
            ($conn:expr, $sqlite:expr) => {
                sqlx::query_as::<_, (String, i64)>(candidate_sql(class, $sqlite, lock))
                    .bind(scope.space_id.as_str())
                    .bind(now)
                    .bind(after.0)
                    .bind(&after.1)
                    .bind(epoch)
                    .fetch_optional(&mut **$conn)
                    .await
            };
        }
        let head = if class.is_none() && after.0 == 0 {
            // Keep the generic adaptive FIFO path for backlog recovery.
            // A lease from another Space epoch can also be reclaimed before its deadline.
            let ordinary = select_claim_next_job_tx(tx, &scope.space_id, now, !lock).await?;
            let stale = match tx {
                BackendConn::Sqlite(conn) => {
                    sqlx::query_as(job_queue::stale_epoch_sql(true))
                        .bind(scope.space_id.as_str())
                        .bind(epoch)
                        .fetch_optional(&mut **conn)
                        .await
                }
                BackendConn::Postgres(conn) => {
                    sqlx::query_as(job_queue::stale_epoch_sql(false))
                        .bind(scope.space_id.as_str())
                        .bind(epoch)
                        .fetch_optional(&mut **conn)
                        .await
                }
            }
            .map_err(|err| crate::runtime::pg_read_error("job_epoch_probe", err))?;
            [ordinary, stale]
                .into_iter()
                .flatten()
                .min_by(|(ja, sa), (jb, sb)| sa.cmp(sb).then_with(|| ja.cmp(jb)))
        } else {
            match tx {
                BackendConn::Sqlite(conn) => head!(conn, true).map_err(|e| {
                    internal_not_committed("sqlite_select_claim_job", e.to_string())
                })?,
                BackendConn::Postgres(conn) => head!(conn, false)
                    .map_err(|e| crate::runtime::pg_read_error("pg_select_claim_job", e))?,
            }
        };
        let Some((id, seq)) = head else {
            return Ok(None);
        };
        // Generic claims still lock only the FIFO winner. Archive claims lock
        // each range head during selection and skip locked rows in index order.
        if lock
            && class.is_none()
            && let BackendConn::Postgres(conn) = tx
        {
            let locked = sqlx::query_scalar::<_, i32>(
                "SELECT 1 FROM content_jobs WHERE space_id=$1 AND job_id=$2
                 AND (state='queued' OR (state='running' AND
                      (lease_until_ms<=$3 OR claim_space_epoch IS DISTINCT FROM $4)))
                 FOR UPDATE SKIP LOCKED",
            )
            .bind(scope.space_id.as_str())
            .bind(&id)
            .bind(now)
            .bind(epoch)
            .fetch_optional(&mut **conn)
            .await
            .map_err(|e| crate::runtime::pg_read_error("pg_lock_claim_job", e))?;
            if locked.is_none() {
                after = (seq, id);
                continue;
            }
        }
        return JobId::parse(&id)
            .map(Some)
            .map_err(|_| internal_not_committed("corrupt_claim_id", "invalid JobId"));
    }
}

fn lease_duration_ms(duration: Duration) -> Result<i64, PortError> {
    i64::try_from(duration.as_millis())
        .ok()
        .filter(|&millis| millis > 0)
        .ok_or_else(|| DomainError::validation(ValidationReason::InvalidRange).into())
}

fn checked_lease_end(now: i64, duration_ms: i64) -> Result<i64, PortError> {
    now.checked_add(duration_ms)
        .ok_or_else(|| DomainError::validation(ValidationReason::InvalidRange).into())
}

async fn require_active_job_lease_tx(
    tx: &mut BackendConn<'_>,
    scope: &HistoryScope,
    id: &JobId,
    owner: &str,
    epoch: LeaseEpoch,
) -> Result<(ContentJob, i64, bool, i64), PortError> {
    let LoadedJobRow {
        job,
        lease_owner: current_owner,
        lease_until_ms: until,
        payload_erased_by_purge: erased,
        ..
    } = load_job_row_opt_tx(tx, &scope.space_id, id)
        .await?
        .ok_or(DomainError::ResourceNotFound)?;
    if job.state != JobState::Running {
        return Err(DomainError::validation(ValidationReason::InvalidState).into());
    }
    let now = job_clock_ms(tx).await?;
    let until = until
        .filter(|until| *until > now)
        .ok_or_else(|| DomainError::validation(ValidationReason::InvalidAuthority))?;
    if job.lease != epoch || current_owner.as_deref() != Some(owner) {
        return Err(DomainError::validation(ValidationReason::InvalidAuthority).into());
    }
    const LIVE_SPACE: &str = "SELECT EXISTS(
        SELECT 1 FROM content_jobs j JOIN spaces s ON s.space_id=j.space_id
        WHERE j.space_id=$1 AND j.job_id=$2 AND j.claim_space_epoch=s.active_epoch
    )";
    macro_rules! current {
        ($conn:expr) => {
            sqlx::query_scalar::<_, bool>(LIVE_SPACE)
                .bind(scope.space_id.as_str())
                .bind(id.as_str())
                .fetch_one(&mut **$conn)
                .await
        };
    }
    let same_space_epoch = match tx {
        BackendConn::Sqlite(conn) => current!(conn),
        BackendConn::Postgres(conn) => current!(conn),
    }
    .map_err(|err| crate::runtime::pg_read_error("check_job_space_epoch", err))?;
    if !same_space_epoch {
        return Err(DomainError::validation(ValidationReason::InvalidAuthority).into());
    }
    Ok((job, now, erased, until))
}

// Old writers could persist a selected export that its worker could never decode.
// Finish only this locked candidate; a database or transport failure still rolls back.
async fn fail_oversized_export_tx(
    tx: &mut BackendConn<'_>,
    scope: &HistoryScope,
    id: &JobId,
    seq: SpaceSeq,
) -> Result<(), PortError> {
    let payload = encode_job_payload(&StoredJobPayloadV1::Export {
        notes: Vec::new(),
        encrypted: false,
    })?;
    let error = crate::codec::diagnostic_digest("claim_export", "payload_size_limit");
    const FAIL: &str = "UPDATE content_jobs SET state='failed', payload_msgpack=$1, error_ref=$2,
        lease_epoch=lease_epoch+1, lease_owner=NULL, lease_until_ms=NULL, claim_space_epoch=NULL,
        completed_units=0, total_units=NULL, artifacts_json='[]', result_msgpack=NULL, updated_seq=$3
        WHERE space_id=$4 AND job_id=$5 AND job_kind='export' AND payload_erased_by_purge=0
          AND (length(payload_msgpack)>$6 OR (length(payload_msgpack)>$7 AND substr(payload_msgpack,1,4)<>$8))";
    macro_rules! fail {
        ($conn:expr) => {
            sqlx::query(FAIL)
                .bind(payload.as_slice())
                .bind(error.as_bytes().as_slice())
                .bind(seq.get() as i64)
                .bind(scope.space_id.as_str())
                .bind(id.as_str())
                .bind(MAX_JOB_WIRE_BYTES as i64)
                .bind(MAX_MSGPACK_DECODE_BYTES as i64)
                .bind(DELEGATED_PAYLOAD_TAG)
                .execute(&mut **$conn)
                .await
                .map(|result| result.rows_affected())
        };
    }
    let affected = match tx {
        BackendConn::Sqlite(conn) => fail!(conn),
        BackendConn::Postgres(conn) => fail!(conn),
    }
    .map_err(|e| crate::runtime::pg_read_error("fail_oversized_export", e))?;
    if affected != 1 {
        return Err(internal_not_committed(
            "fail_oversized_export",
            "locked candidate did not match",
        ));
    }
    Ok(())
}

fn claim_artifacts(
    id: &JobId,
    seq: SpaceSeq,
    claim: Option<StoredClaimedJobV1>,
) -> Result<ItemCommitArtifacts, PortError> {
    let response_bytes = CanonicalStore::encode_command_outcome(&claim)?;
    Ok(ItemCommitArtifacts {
        command_id: new_prefixed_hex_id("cmd_")?,
        command_kind: "claim_job".to_owned(),
        events: vec![BatchEventDraft {
            space_seq: seq,
            entity_type: "job".to_owned(),
            entity_id: id.as_str().to_owned(),
            op_kind: "edit".to_owned(),
            rev_id: new_revision_id()?,
            lifecycle: Lifecycle::Active,
            doc_class: None,
        }],
        change_payload: None,
        receipt_detail_blob: None,
        receipt_sanitized_blob: Vec::new(),
        receipt_owner_note_ids: Vec::new(),
        response_bytes,
    })
}

async fn claim_next_job_impl(
    store: &CanonicalStore,
    budget: &CallBudget,
    scope: &HistoryScope,
    worker_id: &str,
    lease_duration: Duration,
    class: Option<ArchiveJobClass>,
) -> Result<Option<ClaimedContentJob>, PortError> {
    let deadline = crate::domain::common::CommandDeadline::start(budget, "claim_next_job");
    if worker_id.trim().is_empty() || worker_id.len() > 128 {
        return Err(DomainError::validation(ValidationReason::InvalidRange).into());
    }
    let duration_ms = lease_duration_ms(lease_duration)?;
    let scope_read = scope.clone();

    // Quick read precheck so empty queues do not allocate sequence numbers or write transactions.
    let candidate_opt: Option<JobId> = deadline
        .prepare(budget, || {
            store.with_read_tx_budget(Some(budget), |tx| {
                Box::pin(async move {
                    let srec = load_space_record(tx, &scope_read.space_id).await?;
                    srec.scope.check(&scope_read)?;
                    if srec.space.lifecycle != SpaceLifecycle::Active {
                        return Err(DomainError::ResourceNotFound.into());
                    }
                    next_claimable_job(tx, &scope_read, srec.active_epoch, class, false).await
                })
            })
        })
        .await?;

    if candidate_opt.is_none() {
        return Ok(None);
    }

    let space_rec = deadline
        .prepare(budget, || {
            store.read_space_fast_or_pool(&scope.space_id, Some(budget))
        })
        .await?;
    space_rec.scope.check(scope)?;
    if space_rec.space.lifecycle != SpaceLifecycle::Active {
        return Err(DomainError::ResourceNotFound.into());
    }
    let scope_cl = space_rec.scope.clone();
    let worker_owned = worker_id.to_owned();

    let intent = PreparedWriteIntent {
        scope: scope_cl.clone(),
        active_epoch: space_rec.active_epoch,
        idempotency: None,
        source_note_ids: Vec::new(),
        staged_bytes: 0,
        required_semantic_cut: None,
        execute: Box::new(move |tx, item_ctx| {
            Box::pin(async move {
                if item_ctx.space.lifecycle != SpaceLifecycle::Active {
                    return Err(DomainError::ResourceNotFound.into());
                }
                let Some(jid) =
                    next_claimable_job(tx, &scope_cl, item_ctx.active_epoch, class, true).await?
                else {
                    return Err(DomainError::validation(ValidationReason::NotReady).into());
                };
                let seq = item_ctx.alloc_next_seq()?;
                let LoadedJobRow {
                    mut job,
                    attempts: prev_attempts,
                    payload_erased_by_purge: erased,
                    ..
                } = match load_job_row_opt_tx(tx, &scope_cl.space_id, &jid).await {
                    Ok(Some(row)) => row,
                    Ok(None) => return Err(DomainError::ResourceNotFound.into()),
                    Err(PortError::Domain(DomainError::ValidationFailed { diagnostic }))
                        if diagnostic.reason == ValidationReason::BudgetExceeded =>
                    {
                        fail_oversized_export_tx(tx, &scope_cl, &jid, seq).await?;
                        return claim_artifacts(&jid, seq, None);
                    }
                    Err(error) => return Err(error),
                };

                let new_lease = job.lease.checked_next()?;
                let new_attempts = prev_attempts.saturating_add(1);
                let lease_until_ms = checked_lease_end(job_clock_ms(tx).await?, duration_ms)?;

                match tx {
                    BackendConn::Sqlite(conn) => {
                        sqlx::query(
                            "UPDATE content_jobs
                             SET state = 'running',
                                 lease_owner = ?,
                                 lease_epoch = ?,
                                 lease_until_ms = ?,
                                 attempts = ?,
                                 updated_seq = ?,
                                 claim_space_epoch = ?
                             WHERE space_id = ? AND job_id = ?",
                        )
                        .bind(&worker_owned)
                        .bind(new_lease.get() as i64)
                        .bind(lease_until_ms)
                        .bind(new_attempts as i64)
                        .bind(seq.get() as i64)
                        .bind(item_ctx.active_epoch.get() as i64)
                        .bind(scope_cl.space_id.as_str())
                        .bind(jid.as_str())
                        .execute(&mut **conn)
                        .await
                        .map_err(|err| {
                            internal_not_committed("sqlite_claim_job", err.to_string())
                        })?;
                    }
                    BackendConn::Postgres(conn) => {
                        sqlx::query(
                            "UPDATE content_jobs
                             SET state = 'running',
                                 lease_owner = $1,
                                 lease_epoch = $2,
                                 lease_until_ms = $3,
                                 attempts = $4,
                                 updated_seq = $5,
                                 claim_space_epoch = $6
                             WHERE space_id = $7 AND job_id = $8",
                        )
                        .bind(&worker_owned)
                        .bind(new_lease.get() as i64)
                        .bind(lease_until_ms)
                        .bind(i32::try_from(new_attempts).unwrap_or(i32::MAX))
                        .bind(seq.get() as i64)
                        .bind(item_ctx.active_epoch.get() as i64)
                        .bind(scope_cl.space_id.as_str())
                        .bind(jid.as_str())
                        .execute(&mut **conn)
                        .await
                        .map_err(|err| internal_not_committed("pg_claim_job", err.to_string()))?;
                    }
                }

                job.state = JobState::Running;
                job.lease = new_lease;

                let wire = StoredClaimedJobV1 {
                    job: (&job).into(),
                    lease_owner: worker_owned,
                    lease_until_ms,
                    attempts: new_attempts,
                    payload_erased_by_purge: erased,
                };
                claim_artifacts(&jid, seq, Some(wire))
            })
        }),
    };

    let result: Result<Option<StoredClaimedJobV1>, _> = if let Some(class) = class {
        store
            .submit_archive_claim(budget, deadline, class, intent)
            .await
    } else {
        deadline.submit(store, budget, intent).await
    };
    match result {
        Ok(None) => Ok(None),
        Ok(Some(claimed)) => Ok(Some(ClaimedContentJob {
            job: claimed.job.into(),
            lease_owner: claimed.lease_owner,
            lease_until_ms: claimed.lease_until_ms,
            attempts: claimed.attempts,
            payload_erased_by_purge: claimed.payload_erased_by_purge,
        })),
        Err(PortError::Domain(DomainError::ValidationFailed { diagnostic }))
            if diagnostic.reason == ValidationReason::NotReady =>
        {
            Ok(None)
        }
        Err(other) => Err(other),
    }
}

fn checked_job_progress(
    completed: u64,
    total: Option<u64>,
) -> Result<(i64, Option<i64>), PortError> {
    let invalid = || DomainError::validation(ValidationReason::InvalidRange);
    if total.is_some_and(|units| completed > units) {
        return Err(invalid().into());
    }
    Ok((
        i64::try_from(completed).map_err(|_| invalid())?,
        total
            .map(i64::try_from)
            .transpose()
            .map_err(|_| invalid())?,
    ))
}

// Standalone writes that change visible progress without a SpaceSeq must
// invalidate retained cursors for readers of this mask in the same commit.
async fn bump_job_progress_tx(
    tx: &mut BackendConn<'_>,
    space: &SpaceId,
    mask: i32,
) -> Result<(), PortError> {
    const SQL: &str = "INSERT INTO space_job_progress_versions
        (space_id, required_classes_mask, progress_version) VALUES ($1, $2, 1)
        ON CONFLICT (space_id, required_classes_mask)
        DO UPDATE SET progress_version = space_job_progress_versions.progress_version + 1";
    macro_rules! bump {
        ($conn:expr) => {
            sqlx::query(SQL)
                .bind(space.as_str())
                .bind(mask)
                .execute(&mut **$conn)
                .await
                .map(drop)
        };
    }
    match tx {
        BackendConn::Sqlite(conn) => bump!(conn),
        BackendConn::Postgres(conn) => bump!(conn),
    }
    .map_err(|err| internal_not_committed("bump_job_progress_version", err.to_string()))
}

#[allow(clippy::too_many_arguments)]
async fn heartbeat_job_lease_impl(
    store: &CanonicalStore,
    budget: &CallBudget,
    scope: &HistoryScope,
    job_id: &JobId,
    worker_id: &str,
    expected_lease: LeaseEpoch,
    lease_duration: Duration,
    completed_units: u64,
    total_units: Option<u64>,
    authority: Option<archive_import::ArchiveCommitAuthority>,
) -> Result<ContentJob, PortError> {
    let deadline = crate::domain::common::CommandDeadline::start(budget, "heartbeat_job_lease");
    if worker_id.trim().is_empty() {
        return Err(DomainError::validation(ValidationReason::InvalidRange).into());
    }
    let duration_ms = lease_duration_ms(lease_duration)?;
    let (comp_i64, tot_i64) = checked_job_progress(completed_units, total_units)?;
    let scope = scope.clone();
    let jid = job_id.clone();
    let worker_owned = worker_id.to_owned();
    let inner = std::sync::Arc::clone(&store.inner);
    let retained = authority.clone();
    #[cfg(feature = "test-support")]
    let faults = store.writer_faults()?;
    store
        .with_standalone_command(scope.space_id.clone(), Some((budget, deadline)), move |job| {
            drop(retained);
            Ok(job)
        }, move |tx| {
            Box::pin(async move {
                let srec = lock_peer_space(tx, &inner, &scope).await?;
                if srec.space.lifecycle != SpaceLifecycle::Active {
                    return Err(DomainError::ResourceNotFound.into());
                }
                if let Some(authority) = &authority {
                    authority.check()?;
                }
                let (mut cur_job, now, erased, until) =
                    require_active_job_lease_tx(tx, &scope, &jid, &worker_owned, expected_lease)
                        .await?;
                if erased {
                    return Err(DomainError::validation(ValidationReason::InvalidAuthority).into());
                }
                let new_until = checked_lease_end(now, duration_ms)?;
                // A pinned import advances only in the transaction of the
                // corresponding plan item. Return the actual committed values.
                const RENEW: &str = "UPDATE content_jobs SET lease_until_ms=$1,
                    completed_units=CASE WHEN job_kind='import' AND result_msgpack IS NOT NULL
                        THEN completed_units WHEN completed_units>$2 THEN completed_units ELSE $2 END,
                    total_units=CASE WHEN job_kind='import' AND result_msgpack IS NOT NULL
                        THEN total_units ELSE coalesce($3, total_units) END
                    WHERE space_id=$4 AND job_id=$5 AND lease_epoch=$6
                    RETURNING completed_units, total_units, required_classes_mask";
                macro_rules! renew {
                    ($conn:expr) => {
                        sqlx::query_as::<_, (i64, Option<i64>, i32)>(RENEW)
                            .bind(new_until)
                            .bind(comp_i64)
                            .bind(tot_i64)
                            .bind(scope.space_id.as_str())
                            .bind(jid.as_str())
                            .bind(expected_lease.get() as i64)
                            .fetch_one(&mut **$conn)
                            .await
                    };
                }
                let (completed, total, mask) = match tx {
                    BackendConn::Sqlite(conn) => renew!(conn),
                    BackendConn::Postgres(conn) => renew!(conn),
                }
                .map_err(|err| internal_not_committed("heartbeat_job", err.to_string()))?;
                if total.is_some_and(|units| completed > units) {
                    return Err(DomainError::validation(ValidationReason::InvalidRange).into());
                }
                if completed != cur_job.completed_units as i64 || total != cur_job.total_units.map(|n| n as i64) {
                    bump_job_progress_tx(tx, &scope.space_id, mask).await?;
                    cur_job.completed_units = completed as u64;
                    cur_job.total_units = total.map(|n| n as u64);
                }
                // Standalone writes already have a private transaction. Check the
                // original lease after the UPDATE, even for an ordinary renewal.
                #[cfg(feature = "test-support")]
                faults.delay_before_commit(&scope.space_id).await;
                let guard = archive_import::ArchiveCommitGuard::new(authority, until);
                archive_import::ArchiveCommitGuard::settle(tx, &[guard]).await?;
                Ok(cur_job)
            })
        })
        .await
}

async fn complete_job_impl(
    store: &CanonicalStore,
    budget: &CallBudget,
    scope: &HistoryScope,
    claim: (&JobId, &str, LeaseEpoch),
    settlement: JobSettlement,
) -> Result<Committed<ContentJob>, PortError> {
    let (job_id, worker_id, expected_lease) = claim;
    let deadline = crate::domain::common::CommandDeadline::start(budget, "complete_job");
    if worker_id.trim().is_empty() {
        return Err(DomainError::validation(ValidationReason::InvalidRange).into());
    }
    let space_rec = deadline
        .prepare(budget, || {
            store.read_space_fast_or_pool(&scope.space_id, Some(budget))
        })
        .await?;
    space_rec.scope.check(scope)?;
    if space_rec.space.lifecycle != SpaceLifecycle::Active {
        return Err(DomainError::ResourceNotFound.into());
    }

    let scope_cl = space_rec.scope.clone();
    let jid = job_id.clone();
    let worker_owned = worker_id.to_owned();
    let installation = store.installation_id().clone();

    let delegated = matches!(&settlement, JobSettlement::Delegated(..));
    let intent = PreparedWriteIntent {
        scope: scope_cl.clone(),
        active_epoch: space_rec.active_epoch,
        idempotency: None,
        source_note_ids: Vec::new(),
        staged_bytes: 0,
        required_semantic_cut: None,
        execute: Box::new(move |tx, item_ctx| {
            Box::pin(async move {
                if item_ctx.space.lifecycle != SpaceLifecycle::Active {
                    return Err(DomainError::ResourceNotFound.into());
                }
                if matches!(
                    &settlement,
                    JobSettlement::Ordinary(JobCompletionOutcome::Exported(_))
                ) {
                    return Err(DomainError::validation(ValidationReason::InvalidAuthority).into());
                }
                let (mut cur_job, now, erased, until) =
                    require_active_job_lease_tx(tx, &scope_cl, &jid, &worker_owned, expected_lease)
                        .await?;
                let outcome = match settlement {
                    JobSettlement::Ordinary(outcome) => {
                        item_ctx.guard_archive_commit(None, until);
                        outcome
                    }
                    JobSettlement::Delegated(outcome, authority) => {
                        authority.check()?;
                        item_ctx.guard_archive_commit(Some(authority), until);
                        outcome
                    }
                    JobSettlement::RejectedArchive(error_ref) => {
                        if !matches!(
                            &cur_job.kind,
                            ContentJobKind::Import { .. }
                                | ContentJobKind::Export { .. }
                                | ContentJobKind::ExportSpace { .. }
                        ) {
                            return Err(DomainError::validation(
                                ValidationReason::InvalidAuthority,
                            )
                            .into());
                        }
                        item_ctx.guard_archive_commit(None, until);
                        JobCompletionOutcome::Failed {
                            completed_units: cur_job.completed_units,
                            total_units: cur_job.total_units,
                            error_ref,
                        }
                    }
                };

                let new_lease = cur_job.lease.checked_next()?;
                let seq = item_ctx.alloc_next_seq()?;
                let rev_id = new_revision_id()?;

                let (new_state, mut comp_u64, mut tot_opt, final_artifacts, res_msgpack, err_ref) =
                    match outcome {
                        JobCompletionOutcome::Exported(publication) => {
                            if erased
                                || !matches!(
                                    cur_job.kind,
                                    ContentJobKind::Export { .. }
                                        | ContentJobKind::ExportSpace { .. }
                                )
                                || publication.descriptor.object.installation != installation
                                || publication.cut > item_ctx.effective_cut_before()
                            {
                                return Err(DomainError::validation(
                                    ValidationReason::InvalidAuthority,
                                )
                                .into());
                            }
                            archive_export::insert_export_pointer_tx(
                                tx,
                                &scope_cl,
                                &jid,
                                now,
                                &publication,
                            )
                            .await?;
                            archive_uploads::consume_archive_upload_tx(
                                tx,
                                &publication.descriptor.object,
                                &jid,
                                expected_lease,
                            )
                            .await?;
                            (
                                JobState::Succeeded,
                                publication.files,
                                Some(publication.files),
                                vec![publication.descriptor.object.id],
                                Some(encode_msgpack(&publication.cut)?),
                                None,
                            )
                        }
                        JobCompletionOutcome::Succeeded {
                            completed_units,
                            total_units,
                            artifacts,
                            result_msgpack,
                        } => {
                            let eff_art = if erased { Vec::new() } else { artifacts };
                            let eff_res = if erased { None } else { result_msgpack };
                            (
                                JobState::Succeeded,
                                completed_units,
                                total_units,
                                eff_art,
                                eff_res,
                                None::<ContentDigest>,
                            )
                        }
                        JobCompletionOutcome::ImportRejected(diagnostic) => {
                            if !delegated
                                || erased
                                || !matches!(cur_job.kind, ContentJobKind::Import { .. })
                                || cur_job.completed_units != 0
                                || cur_job.total_units.is_some()
                            {
                                return Err(DomainError::validation(
                                    ValidationReason::InvalidState,
                                )
                                .into());
                            }
                            validate_import_diagnostic(&diagnostic)?;
                            let error_ref = crate::codec::diagnostic_digest(
                                "archive_preflight",
                                &format!("{:?}", diagnostic.reason),
                            );
                            (
                                JobState::Failed,
                                0,
                                None,
                                Vec::new(),
                                Some(encode_msgpack(&diagnostic)?),
                                Some(error_ref),
                            )
                        }
                        JobCompletionOutcome::Failed {
                            completed_units,
                            total_units,
                            error_ref,
                        } => (
                            JobState::Failed,
                            completed_units,
                            total_units,
                            Vec::new(),
                            None,
                            Some(error_ref),
                        ),
                    };

                if matches!(cur_job.kind, ContentJobKind::Import { .. })
                    && archive_import::has_pinned_plan_tx(tx, &scope_cl, &jid).await?
                {
                    comp_u64 = cur_job.completed_units;
                    tot_opt = cur_job.total_units;
                    if new_state == JobState::Succeeded && tot_opt != Some(comp_u64) {
                        return Err(DomainError::validation(ValidationReason::InvalidState).into());
                    }
                }

                let (comp_i64, tot_i64) = checked_job_progress(comp_u64, tot_opt)?;
                let art_json = serde_json::to_string(&final_artifacts).map_err(|err| {
                    internal_not_committed("encode_job_artifacts", err.to_string())
                })?;
                let state_str = job_state_to_db(new_state);
                let err_slice = err_ref.as_ref().map(|d| d.as_bytes().as_slice());

                match tx {
                    BackendConn::Sqlite(conn) => {
                        sqlx::query(
                            "UPDATE content_jobs
                             SET state = ?,
                                 lease_owner = NULL,
                                 lease_until_ms = NULL,
                                 claim_space_epoch = NULL,
                                 lease_epoch = ?,
                                 completed_units = ?,
                                 total_units = ?,
                                 artifacts_json = ?,
                                 result_msgpack = ?,
                                 error_ref = ?,
                                 updated_seq = ?
                             WHERE space_id = ? AND job_id = ?",
                        )
                        .bind(state_str)
                        .bind(new_lease.get() as i64)
                        .bind(comp_i64)
                        .bind(tot_i64)
                        .bind(&art_json)
                        .bind(res_msgpack.as_deref())
                        .bind(err_slice)
                        .bind(seq.get() as i64)
                        .bind(scope_cl.space_id.as_str())
                        .bind(jid.as_str())
                        .execute(&mut **conn)
                        .await
                        .map_err(|err| {
                            internal_not_committed("sqlite_complete_job", err.to_string())
                        })?;
                    }
                    BackendConn::Postgres(conn) => {
                        sqlx::query(
                            "UPDATE content_jobs
                             SET state = $1,
                                 lease_owner = NULL,
                                 lease_until_ms = NULL,
                                 claim_space_epoch = NULL,
                                 lease_epoch = $2,
                                 completed_units = $3,
                                 total_units = $4,
                                 artifacts_json = $5,
                                 result_msgpack = $6,
                                 error_ref = $7,
                                 updated_seq = $8
                             WHERE space_id = $9 AND job_id = $10",
                        )
                        .bind(state_str)
                        .bind(new_lease.get() as i64)
                        .bind(comp_i64)
                        .bind(tot_i64)
                        .bind(&art_json)
                        .bind(res_msgpack.as_deref())
                        .bind(err_slice)
                        .bind(seq.get() as i64)
                        .bind(scope_cl.space_id.as_str())
                        .bind(jid.as_str())
                        .execute(&mut **conn)
                        .await
                        .map_err(|err| {
                            internal_not_committed("pg_complete_job", err.to_string())
                        })?;
                    }
                }

                if matches!(cur_job.kind, ContentJobKind::Import { .. }) {
                    archive_import::release_import_source_tx(tx, &scope_cl, &jid).await?;
                }
                cur_job.state = new_state;
                cur_job.lease = new_lease;
                cur_job.completed_units = comp_u64;
                cur_job.total_units = tot_opt;
                cur_job.artifacts = final_artifacts;

                let receipt = MutationReceiptToken::new(scope_cl, seq)?;
                let stored = StoredCommittedJobV1 {
                    value: (&cur_job).into(),
                    receipt,
                };
                let resp_bytes = CanonicalStore::encode_command_outcome(&stored)?;
                let cmd_id = new_prefixed_hex_id("cmd_")?;

                Ok(ItemCommitArtifacts {
                    command_id: cmd_id,
                    command_kind: "complete_job".to_owned(),
                    events: vec![BatchEventDraft {
                        space_seq: seq,
                        entity_type: "job".to_owned(),
                        entity_id: jid.as_str().to_owned(),
                        op_kind: "edit".to_owned(),
                        rev_id,
                        lifecycle: Lifecycle::Active,
                        doc_class: None,
                    }],
                    change_payload: None,
                    receipt_detail_blob: None,
                    receipt_sanitized_blob: resp_bytes.clone(),
                    receipt_owner_note_ids: Vec::new(),
                    response_bytes: resp_bytes,
                })
            })
        }),
    };

    // Every completion can lose its lease at commit. A rollback must not
    // abort unrelated commands batched by the writer.
    let mut budget = budget.clone();
    budget.remaining = deadline.remaining(&budget)?;
    let stored: StoredCommittedJobV1 = store.submit_archive_command(&budget, intent).await?;
    Ok(stored.into_committed(false))
}

async fn load_collab_session_opt_tx(
    tx: &mut BackendConn<'_>,
    space_id: &SpaceId,
    note_id: &NoteId,
) -> Result<Option<CollabSessionRecord>, PortError> {
    #[allow(clippy::type_complexity)]
    let raw: Option<(
        i64,
        i64,
        String,
        Option<Vec<u8>>,
        Option<Vec<u8>>,
        String,
        Option<String>,
        i64,
        i64,
        i64,
        i64,
    )> = match tx {
        BackendConn::Sqlite(conn) => {
            let r = sqlx::query(
                "SELECT lease_epoch, lineage_epoch, carrier_rev_id, yrs_snapshot_blob,
                        yrs_snapshot_blake3, room_state, owner_id, updated_seq,
                        COALESCE(snapshot_lease_epoch, 0) AS snapshot_lease_epoch,
                        COALESCE(snapshot_update_seq, 0) AS snapshot_update_seq,
                        COALESCE(carrier_dirty, 0) AS carrier_dirty
                 FROM collab_sessions LEFT JOIN collab_checkpoints USING (space_id, note_id)
                 WHERE space_id = ? AND note_id = ?",
            )
            .bind(space_id.as_str())
            .bind(note_id.as_str())
            .fetch_optional(&mut **conn)
            .await
            .map_err(|err| internal_not_committed("sqlite_load_collab_sess", err.to_string()))?;
            r.map(|row| {
                (
                    row.get("lease_epoch"),
                    row.get("lineage_epoch"),
                    row.get("carrier_rev_id"),
                    row.get("yrs_snapshot_blob"),
                    row.get("yrs_snapshot_blake3"),
                    row.get("room_state"),
                    row.get("owner_id"),
                    row.get("updated_seq"),
                    row.get("snapshot_lease_epoch"),
                    row.get("snapshot_update_seq"),
                    row.get("carrier_dirty"),
                )
            })
        }
        BackendConn::Postgres(conn) => {
            let r = sqlx::query(
                "SELECT lease_epoch, lineage_epoch, carrier_rev_id, yrs_snapshot_blob,
                        yrs_snapshot_blake3, room_state, owner_id, updated_seq,
                        COALESCE(snapshot_lease_epoch, 0) AS snapshot_lease_epoch,
                        COALESCE(snapshot_update_seq, 0) AS snapshot_update_seq,
                        COALESCE(carrier_dirty, 0) AS carrier_dirty
                 FROM collab_sessions LEFT JOIN collab_checkpoints USING (space_id, note_id)
                 WHERE space_id = $1 AND note_id = $2",
            )
            .bind(space_id.as_str())
            .bind(note_id.as_str())
            .fetch_optional(&mut **conn)
            .await
            .map_err(|err| crate::runtime::pg_read_error("pg_load_collab_sess", err))?;
            r.map(|row| {
                (
                    row.get("lease_epoch"),
                    row.get("lineage_epoch"),
                    row.get("carrier_rev_id"),
                    row.get("yrs_snapshot_blob"),
                    row.get("yrs_snapshot_blake3"),
                    row.get("room_state"),
                    row.get("owner_id"),
                    row.get("updated_seq"),
                    row.get("snapshot_lease_epoch"),
                    row.get("snapshot_update_seq"),
                    row.get("carrier_dirty"),
                )
            })
        }
    };

    let Some((
        le_raw,
        li_raw,
        crev_raw,
        yrs_blob,
        yrs_hash,
        rstate_raw,
        owner_opt,
        useq_raw,
        covered_lease,
        covered_seq,
        dirty,
    )) = raw
    else {
        return Ok(None);
    };
    let lease_epoch = LeaseEpoch::new(
        u64::try_from(le_raw)
            .map_err(|_| internal_not_committed("corrupt_collab_le", "negative lease_epoch"))?,
    )?;
    let lineage_epoch = LineageEpoch::new(
        u64::try_from(li_raw)
            .map_err(|_| internal_not_committed("corrupt_collab_li", "negative lineage_epoch"))?,
    )?;
    let carrier_rev_id = RevisionId::parse(&crev_raw)
        .map_err(|_| internal_not_committed("corrupt_collab_crev", "invalid carrier_rev_id"))?;
    let yrs_snapshot_digest = match yrs_hash {
        Some(b) => {
            let arr: [u8; 32] = b.try_into().map_err(|_| {
                internal_not_committed("corrupt_collab_digest", "yrs_snapshot_blake3 != 32B")
            })?;
            Some(ContentDigest::from_bytes(arr))
        }
        None => None,
    };
    let room_state = CollabRoomState::from_db(&rstate_raw)?;
    let updated_seq = i64_to_space_seq(useq_raw)?;

    let snapshot_coverage = if covered_lease == 0 {
        None
    } else {
        Some((LeaseEpoch::new(covered_lease as u64)?, covered_seq as u64))
    };

    Ok(Some(CollabSessionRecord {
        note: note_id.clone(),
        lease_epoch,
        lineage_epoch,
        carrier_rev_id,
        yrs_snapshot_blob: yrs_blob,
        yrs_snapshot_digest,
        snapshot_coverage,
        carrier_dirty: dirty != 0,
        room_state,
        owner_id: owner_opt,
        updated_seq,
    }))
}

async fn read_collab_session_impl(
    store: &CanonicalStore,
    budget: Option<&CallBudget>,
    scope: &HistoryScope,
    note: &NoteId,
) -> Result<Option<CollabSessionSnapshot>, PortError> {
    let scope_cl = scope.clone();
    let nid = note.clone();

    store
        .with_read_tx_budget(budget, |tx| {
            Box::pin(async move {
                let srec = load_space_record(tx, &scope_cl.space_id).await?;
                srec.scope.check(&scope_cl)?;
                if is_note_purge_fenced_tx(tx, &scope_cl.space_id, nid.as_str()).await? {
                    return Ok(None);
                }
                load_collab_snapshot_tx(tx, &scope_cl, &nid).await
            })
        })
        .await
}

async fn load_collab_snapshot_tx(
    tx: &mut BackendConn<'_>,
    scope_cl: &HistoryScope,
    nid: &NoteId,
) -> Result<Option<CollabSessionSnapshot>, PortError> {
    let Some(session) = load_collab_session_opt_tx(tx, &scope_cl.space_id, nid).await? else {
        return Ok(None);
    };
    let raw_updates: Vec<(i64, i64, Vec<u8>, i64)> = match tx {
        BackendConn::Sqlite(conn) => {
            let rows = sqlx::query(
                "SELECT lease_epoch, update_seq, update_bytes, created_at_ms
                             FROM collab_update_log
                             WHERE space_id = ? AND note_id = ?
                             ORDER BY lease_epoch ASC, update_seq ASC",
            )
            .bind(scope_cl.space_id.as_str())
            .bind(nid.as_str())
            .fetch_all(&mut **conn)
            .await
            .map_err(|err| internal_not_committed("sqlite_load_collab_updates", err.to_string()))?;
            rows.into_iter()
                .map(|r| {
                    (
                        r.get("lease_epoch"),
                        r.get("update_seq"),
                        r.get("update_bytes"),
                        r.get("created_at_ms"),
                    )
                })
                .collect()
        }
        BackendConn::Postgres(conn) => {
            let rows = sqlx::query(
                "SELECT lease_epoch, update_seq, update_bytes, created_at_ms
                             FROM collab_update_log
                             WHERE space_id = $1 AND note_id = $2
                             ORDER BY lease_epoch ASC, update_seq ASC",
            )
            .bind(scope_cl.space_id.as_str())
            .bind(nid.as_str())
            .fetch_all(&mut **conn)
            .await
            .map_err(|err| crate::runtime::pg_read_error("pg_load_collab_updates", err))?;
            rows.into_iter()
                .map(|r| {
                    (
                        r.get("lease_epoch"),
                        r.get("update_seq"),
                        r.get("update_bytes"),
                        r.get("created_at_ms"),
                    )
                })
                .collect()
        }
    };

    let mut updates = Vec::with_capacity(raw_updates.len());
    for (le, useq, bytes, ts_ms) in raw_updates {
        let lease_epoch =
            LeaseEpoch::new(u64::try_from(le).map_err(|_| {
                internal_not_committed("corrupt_upd_lease", "negative lease_epoch")
            })?)?;
        let update_seq = u64::try_from(useq)
            .map_err(|_| internal_not_committed("corrupt_upd_seq", "negative update_seq"))?;
        updates.push(CollabUpdateEntry {
            lease_epoch,
            update_seq,
            update_bytes: bytes,
            created_at_ms: ts_ms,
        });
    }

    Ok(Some(CollabSessionSnapshot { session, updates }))
}

/// Serialize auxiliary writes with the batch writer and with other database clients.
async fn lock_peer_space(
    tx: &mut BackendConn<'_>,
    inner: &CanonicalInner,
    scope: &HistoryScope,
) -> Result<SpaceRecord, PortError> {
    let space = load_space_record_for_update_opt(tx, &scope.space_id)
        .await?
        .ok_or(DomainError::ResourceNotFound)?;
    space.scope.check(scope)?;
    inner.check_writer_epoch(&scope.space_id, space.active_epoch)?;
    Ok(space)
}

async fn open_collab_session_impl(
    store: &CanonicalStore,
    budget: &CallBudget,
    spec: OpenCollabSession,
) -> Result<CollabSessionRecord, PortError> {
    let deadline = crate::domain::common::CommandDeadline::start(budget, "open_collab_session");
    if spec.owner_id.trim().is_empty() {
        return Err(DomainError::validation(ValidationReason::InvalidAuthority).into());
    }

    let inner = std::sync::Arc::clone(&store.inner);
    let room_store = store.clone();
    let timing = Some((budget, deadline));
    let space = spec.scope.space_id.clone();
    #[cfg(feature = "test-support")]
    let faults = store.writer_faults()?;
    store
        .with_standalone_command(space, timing, move |transition| {
            #[cfg(feature = "test-support")]
            if faults.drop_room_open_response_once.swap(false, std::sync::atomic::Ordering::SeqCst) {
                // COMMIT succeeded. Dropping the unpublished transition keeps
                // its fence held until the durable outcome has been resolved.
                drop(transition);
                return Err(crate::codec::unknown_commit_non_idempotent(
                    "room_open_response_lost", "injected loss of a room open response",
                ));
            }
            RoomTransition::confirmed(transition)
        }, move |tx| {
            let spec_cl = spec;
            Box::pin(async move {
                let srec = lock_peer_space(tx, &inner, &spec_cl.scope).await?;
                let fence_guard = inner.room_fences.lock_for_write(&spec_cl.scope, &spec_cl.note)?;
                if srec.space.lifecycle != SpaceLifecycle::Active
                    || is_note_purge_fenced_tx(tx, &srec.scope.space_id, spec_cl.note.as_str()).await?
                {
                    return Err(DomainError::ResourceNotFound.into());
                }

                let head = load_note_head_row_tx(tx, &srec.scope.space_id, &spec_cl.note).await?;
                if head.lifecycle != Lifecycle::Active {
                    return Err(DomainError::ResourceNotFound.into());
                }
                let existing =
                    load_collab_session_opt_tx(tx, &srec.scope.space_id, &spec_cl.note).await?;
                let is_fenced_recovery = spec_cl.allow_fenced_recovery
                    && matches!(
                        existing,
                        Some(ref cur) if cur.room_state == CollabRoomState::Fenced
                    );
                crate::domain::common::load_folder_ancestry_tx(
                    tx,
                    &srec.scope.space_id,
                    &head.parent_folder_id,
                    !is_fenced_recovery,
                )
                .await?;
                if head.doc_class == DocClass::EncryptedNote {
                    return Err(DomainError::UnsafePlaintextOutsideAgeFence.into());
                }
                if head.doc_class != DocClass::UserDoc {
                    return Err(DomainError::validation(ValidationReason::ClassMismatch).into());
                }
                if head.head_rev_id != spec_cl.expected_carrier_rev {
                    return Err(DomainError::RevisionConflict {
                        current: head.head_rev_id,
                        lineage: None,
                    }
                    .into());
                }
                let (base_lease, lineage, preserved_snapshot, preserved_digest, coverage, dirty) = match existing {
                    None => {
                        if let Some(exp_le) = spec_cl.expected_lease
                            && exp_le != LeaseEpoch::ZERO
                        {
                            return Err(
                                DomainError::validation(ValidationReason::InvalidAuthority).into()
                            );
                        }
                        if let Some(exp_li) = spec_cl.expected_lineage
                            && exp_li != LineageEpoch::ZERO
                        {
                            return Err(
                                DomainError::validation(ValidationReason::SourceMismatch).into()
                            );
                        }
                        (LeaseEpoch::ZERO, LineageEpoch::ZERO, None, None, None, false)
                    }
                    Some(cur) => {
                        match cur.room_state {
                            CollabRoomState::Active => {
                                return Err(DomainError::validation(
                                    ValidationReason::InvalidState,
                                )
                                .into());
                            }
                            CollabRoomState::Fenced if !spec_cl.allow_fenced_recovery => {
                                return Err(unavailable_retryable(
                                    "collab_session_fenced",
                                    "collab session is fenced awaiting explicit recovery",
                                    Duration::from_millis(50),
                                ));
                            }
                            CollabRoomState::Closed | CollabRoomState::Fenced => {}
                        }
                        if let Some(exp_le) = spec_cl.expected_lease
                            && exp_le != cur.lease_epoch
                        {
                            return Err(
                                DomainError::validation(ValidationReason::InvalidAuthority).into()
                            );
                        }
                        if let Some(exp_li) = spec_cl.expected_lineage
                            && exp_li != cur.lineage_epoch
                        {
                            return Err(
                                DomainError::validation(ValidationReason::SourceMismatch).into()
                            );
                        }
                        (
                            cur.lease_epoch,
                            cur.lineage_epoch,
                            cur.yrs_snapshot_blob,
                            cur.yrs_snapshot_digest,
                            cur.snapshot_coverage,
                            cur.carrier_dirty,
                        )
                    }
                };

                let new_lease = base_lease.max(fence_guard.epoch()).checked_next()?;
                let installs_snapshot = spec_cl.initial_yrs_snapshot.is_some() && preserved_snapshot.is_none();
                if let (Some(current), Some(initial)) = (&preserved_snapshot, &spec_cl.initial_yrs_snapshot)
                    && current != initial
                {
                    return Err(DomainError::validation(ValidationReason::SourceMismatch).into());
                }
                let (yrs_blob, yrs_digest) = match spec_cl.initial_yrs_snapshot {
                    Some(bytes) => {
                        let d = ContentDigest::from_bytes(*blake3::hash(&bytes).as_bytes());
                        (Some(bytes), Some(d))
                    }
                    None => (preserved_snapshot, preserved_digest),
                };
                let updated_seq = if srec.last_seq == SpaceSeq::ZERO {
                    SpaceSeq::new(1)?
                } else {
                    srec.last_seq
                };
                let useq_i64 = updated_seq.get() as i64;
                let digest_slice = yrs_digest.as_ref().map(|d| d.as_bytes().as_slice());

                match tx {
                    BackendConn::Sqlite(conn) => {
                        sqlx::query(
                            "INSERT INTO collab_sessions (
                                space_id, note_id, lease_epoch, lineage_epoch, carrier_rev_id,
                                yrs_snapshot_blob, yrs_snapshot_blake3, room_state, owner_id, updated_seq
                             ) VALUES (?, ?, ?, ?, ?, ?, ?, 'active', ?, ?)
                             ON CONFLICT (space_id, note_id) DO UPDATE SET
                                lease_epoch = excluded.lease_epoch,
                                lineage_epoch = excluded.lineage_epoch,
                                carrier_rev_id = excluded.carrier_rev_id,
                                yrs_snapshot_blob = excluded.yrs_snapshot_blob,
                                yrs_snapshot_blake3 = excluded.yrs_snapshot_blake3,
                                room_state = 'active',
                                owner_id = excluded.owner_id,
                                updated_seq = excluded.updated_seq",
                        )
                        .bind(srec.scope.space_id.as_str())
                        .bind(spec_cl.note.as_str())
                        .bind(new_lease.get() as i64)
                        .bind(lineage.get() as i64)
                        .bind(head.head_rev_id.as_str())
                        .bind(yrs_blob.as_deref())
                        .bind(digest_slice)
                        .bind(&spec_cl.owner_id)
                        .bind(useq_i64)
                        .execute(&mut **conn)
                        .await
                        .map_err(|err| internal_not_committed("sqlite_open_collab", err.to_string()))?;
                    }
                    BackendConn::Postgres(conn) => {
                        sqlx::query(
                            "INSERT INTO collab_sessions (
                                space_id, note_id, lease_epoch, lineage_epoch, carrier_rev_id,
                                yrs_snapshot_blob, yrs_snapshot_blake3, room_state, owner_id, updated_seq
                             ) VALUES ($1, $2, $3, $4, $5, $6, $7, 'active', $8, $9)
                             ON CONFLICT (space_id, note_id) DO UPDATE SET
                                lease_epoch = EXCLUDED.lease_epoch,
                                lineage_epoch = EXCLUDED.lineage_epoch,
                                carrier_rev_id = EXCLUDED.carrier_rev_id,
                                yrs_snapshot_blob = EXCLUDED.yrs_snapshot_blob,
                                yrs_snapshot_blake3 = EXCLUDED.yrs_snapshot_blake3,
                                room_state = 'active',
                                owner_id = EXCLUDED.owner_id,
                                updated_seq = EXCLUDED.updated_seq",
                        )
                        .bind(srec.scope.space_id.as_str())
                        .bind(spec_cl.note.as_str())
                        .bind(new_lease.get() as i64)
                        .bind(lineage.get() as i64)
                        .bind(head.head_rev_id.as_str())
                        .bind(yrs_blob.as_deref())
                        .bind(digest_slice)
                        .bind(&spec_cl.owner_id)
                        .bind(useq_i64)
                        .execute(&mut **conn)
                        .await
                        .map_err(|err| internal_not_committed("pg_open_collab", err.to_string()))?;
                    }
                }

                if installs_snapshot {
                    write_collab_checkpoint_state_tx(tx, &spec_cl.scope.space_id, &spec_cl.note, coverage, true).await?;
                }
                let record = CollabSessionRecord {
                    note: spec_cl.note,
                    lease_epoch: new_lease,
                    lineage_epoch: lineage,
                    carrier_rev_id: head.head_rev_id,
                    yrs_snapshot_blob: yrs_blob,
                    yrs_snapshot_digest: yrs_digest,
                    snapshot_coverage: coverage,
                    carrier_dirty: dirty || installs_snapshot,
                    room_state: CollabRoomState::Active,
                    owner_id: Some(spec_cl.owner_id),
                    updated_seq,
                };
                RoomTransition::prepare(room_store, &spec_cl.scope, fence_guard, record)
            })
        })
        .await
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct StoredCollabSessionV1 {
    note: NoteId,
    lease_epoch: LeaseEpoch,
    lineage_epoch: LineageEpoch,
    carrier_rev_id: RevisionId,
    yrs_snapshot_blob: Option<Vec<u8>>,
    yrs_snapshot_digest: Option<ContentDigest>,
    room_state: String,
    owner_id: Option<String>,
    updated_seq: SpaceSeq,
    #[serde(default)]
    snapshot_coverage: Option<(LeaseEpoch, u64)>,
    #[serde(default)]
    carrier_dirty: bool,
}

impl From<&CollabSessionRecord> for StoredCollabSessionV1 {
    fn from(r: &CollabSessionRecord) -> Self {
        Self {
            note: r.note.clone(),
            lease_epoch: r.lease_epoch,
            lineage_epoch: r.lineage_epoch,
            carrier_rev_id: r.carrier_rev_id.clone(),
            yrs_snapshot_blob: r.yrs_snapshot_blob.clone(),
            yrs_snapshot_digest: r.yrs_snapshot_digest,
            room_state: r.room_state.as_db().to_owned(),
            owner_id: r.owner_id.clone(),
            updated_seq: r.updated_seq,
            snapshot_coverage: r.snapshot_coverage,
            carrier_dirty: r.carrier_dirty,
        }
    }
}

impl TryFrom<StoredCollabSessionV1> for CollabSessionRecord {
    type Error = PortError;
    fn try_from(w: StoredCollabSessionV1) -> Result<Self, Self::Error> {
        Ok(Self {
            note: w.note,
            lease_epoch: w.lease_epoch,
            lineage_epoch: w.lineage_epoch,
            carrier_rev_id: w.carrier_rev_id,
            yrs_snapshot_blob: w.yrs_snapshot_blob,
            yrs_snapshot_digest: w.yrs_snapshot_digest,
            room_state: CollabRoomState::from_db(&w.room_state)?,
            owner_id: w.owner_id,
            updated_seq: w.updated_seq,
            snapshot_coverage: w.snapshot_coverage,
            carrier_dirty: w.carrier_dirty,
        })
    }
}

async fn write_collab_checkpoint_state_tx(
    tx: &mut BackendConn<'_>,
    space: &SpaceId,
    note: &NoteId,
    coverage: Option<(LeaseEpoch, u64)>,
    dirty: bool,
) -> Result<(), PortError> {
    let (lease, seq) = coverage.unwrap_or((LeaseEpoch::ZERO, 0));
    match tx {
        BackendConn::Sqlite(conn) => sqlx::query(
            "INSERT INTO collab_checkpoints (space_id, note_id, snapshot_lease_epoch, snapshot_update_seq, carrier_dirty)
             VALUES (?, ?, ?, ?, ?) ON CONFLICT(space_id, note_id) DO UPDATE SET
             snapshot_lease_epoch = excluded.snapshot_lease_epoch, snapshot_update_seq = excluded.snapshot_update_seq,
             carrier_dirty = excluded.carrier_dirty",
        )
            .bind(space.as_str())
            .bind(note.as_str())
            .bind(lease.get() as i64)
            .bind(seq as i64)
            .bind(i64::from(dirty))
            .execute(&mut **conn)
            .await
            .map(|_| ()),
        BackendConn::Postgres(conn) => sqlx::query(
            "INSERT INTO collab_checkpoints (space_id, note_id, snapshot_lease_epoch, snapshot_update_seq, carrier_dirty)
             VALUES ($1, $2, $3, $4, $5) ON CONFLICT(space_id, note_id) DO UPDATE SET
             snapshot_lease_epoch = excluded.snapshot_lease_epoch, snapshot_update_seq = excluded.snapshot_update_seq,
             carrier_dirty = excluded.carrier_dirty",
        )
            .bind(space.as_str())
            .bind(note.as_str())
            .bind(lease.get() as i64)
            .bind(seq as i64)
            .bind(i64::from(dirty))
            .execute(&mut **conn)
            .await
            .map(|_| ()),
    }
        .map_err(|err| internal_not_committed("write_collab_checkpoint", err.to_string()))
}

async fn advance_collab_snapshot_tx(
    tx: &mut BackendConn<'_>,
    scope: &HistoryScope,
    cur: &mut CollabSessionRecord,
    snapshot: Option<&[u8]>,
    through: Option<u64>,
    settling: bool,
    replace_at_same_prefix: bool,
) -> Result<(), PortError> {
    let changed = snapshot.is_some_and(|s| cur.yrs_snapshot_blob.as_deref() != Some(s));
    let mut coverage = cur.snapshot_coverage;
    if let Some(through) = through {
        let next = (cur.lease_epoch, through);
        if coverage
            .is_some_and(|old| next < old || (next == old && changed && !replace_at_same_prefix))
        {
            return Err(DomainError::validation(ValidationReason::SourceMismatch).into());
        }
        // Only acknowledged updates in this lease can advance its watermark. Zero
        // covers prior leases after recovery, before the first update of this lease.
        let acknowledged: i64 = match tx {
            BackendConn::Sqlite(conn) => sqlx::query_scalar(
                "SELECT COALESCE(MAX(update_seq), 0) FROM collab_update_log WHERE space_id = ? AND note_id = ? AND lease_epoch = ?",
            )
            .bind(scope.space_id.as_str())
            .bind(cur.note.as_str())
            .bind(cur.lease_epoch.get() as i64)
            .fetch_one(&mut **conn)
            .await,
            BackendConn::Postgres(conn) => sqlx::query_scalar(
                "SELECT COALESCE(MAX(update_seq), 0) FROM collab_update_log WHERE space_id = $1 AND note_id = $2 AND lease_epoch = $3",
            )
            .bind(scope.space_id.as_str())
            .bind(cur.note.as_str())
            .bind(cur.lease_epoch.get() as i64)
            .fetch_one(&mut **conn)
            .await,
        }
        .map_err(|err| internal_not_committed("collab_accepted_prefix", err.to_string()))?;
        let already_covered = coverage
            .filter(|(lease, _)| *lease == cur.lease_epoch)
            .map_or(0, |(_, seq)| seq);
        if through > already_covered.max(acknowledged as u64) {
            return Err(DomainError::validation(ValidationReason::InvalidRange).into());
        }
        if Some(next) != coverage {
            compact_collab_prefix(tx, scope, &cur.note, cur.lease_epoch, through).await?;
        }
        coverage = Some(next);
    } else if changed && cur.yrs_snapshot_blob.is_some() && !replace_at_same_prefix {
        return Err(DomainError::validation(ValidationReason::SourceMismatch).into());
    }
    let mut dirty = cur.carrier_dirty || changed;
    if settling && snapshot.is_some() {
        dirty = has_uncompacted_updates_tx(tx, scope, &cur.note).await?;
    }
    if dirty != cur.carrier_dirty || coverage != cur.snapshot_coverage {
        write_collab_checkpoint_state_tx(tx, &scope.space_id, &cur.note, coverage, dirty).await?;
    }
    cur.carrier_dirty = dirty;
    cur.snapshot_coverage = coverage;
    Ok(())
}

async fn has_uncompacted_updates_tx(
    tx: &mut BackendConn<'_>,
    scope: &HistoryScope,
    note: &NoteId,
) -> Result<bool, PortError> {
    const SQL: &str =
        "SELECT EXISTS(SELECT 1 FROM collab_update_log WHERE space_id = $1 AND note_id = $2)";
    match tx {
        BackendConn::Sqlite(conn) => {
            sqlx::query_scalar(SQL)
                .bind(scope.space_id.as_str())
                .bind(note.as_str())
                .fetch_one(&mut **conn)
                .await
        }
        BackendConn::Postgres(conn) => {
            sqlx::query_scalar(SQL)
                .bind(scope.space_id.as_str())
                .bind(note.as_str())
                .fetch_one(&mut **conn)
                .await
        }
    }
    .map_err(|err| internal_not_committed("collab_pending_updates", err.to_string()))
}

async fn verify_unchanged_carrier_tx(
    tx: &mut BackendConn<'_>,
    scope: &HistoryScope,
    session: &CollabSessionRecord,
    digest: Option<ContentDigest>,
) -> Result<bool, PortError> {
    let Some(digest) = digest else {
        return Ok(false);
    };
    let head = load_note_head_row_tx(tx, &scope.space_id, &session.note).await?;
    if head.lifecycle != Lifecycle::Active
        || head.doc_class != DocClass::UserDoc
        || head.head_rev_id != session.carrier_rev_id
        || head.content_digest != Some(digest)
    {
        return Err(DomainError::validation(ValidationReason::SourceMismatch).into());
    }
    Ok(true)
}

async fn compact_collab_prefix(
    tx: &mut BackendConn<'_>,
    scope: &HistoryScope,
    note: &NoteId,
    lease: LeaseEpoch,
    through: u64,
) -> Result<(), PortError> {
    let through = i64::try_from(through)
        .map_err(|_| DomainError::validation(ValidationReason::InvalidRange))?;
    match tx {
        BackendConn::Sqlite(conn) => sqlx::query(
            "DELETE FROM collab_update_log WHERE space_id = ? AND note_id = ?
             AND (lease_epoch < ? OR (lease_epoch = ? AND update_seq <= ?))",
        )
        .bind(scope.space_id.as_str())
        .bind(note.as_str())
        .bind(lease.get() as i64)
        .bind(lease.get() as i64)
        .bind(through)
        .execute(&mut **conn)
        .await
        .map(|_| ()),
        BackendConn::Postgres(conn) => sqlx::query(
            "DELETE FROM collab_update_log WHERE space_id = $1 AND note_id = $2
             AND (lease_epoch < $3 OR (lease_epoch = $3 AND update_seq <= $4))",
        )
        .bind(scope.space_id.as_str())
        .bind(note.as_str())
        .bind(lease.get() as i64)
        .bind(through)
        .execute(&mut **conn)
        .await
        .map(|_| ()),
    }
    .map_err(|err| internal_not_committed("compact_collab_log", err.to_string()))
}

async fn checkpoint_collab_session_impl(
    store: &CanonicalStore,
    budget: &CallBudget,
    mut spec: CheckpointCollabSession,
) -> Result<CollabSessionRecord, PortError> {
    let deadline =
        crate::domain::common::CommandDeadline::start(budget, "checkpoint_collab_session");
    if let Some(settlement) = spec.carrier_settlement.take() {
        if spec.unchanged_carrier_digest.is_some() {
            return Err(DomainError::validation(ValidationReason::InvalidState).into());
        }
        return settle_and_update_collab_session(
            store,
            budget,
            deadline,
            spec.scope,
            spec.note,
            Some(spec.owner_id),
            spec.expected_lease,
            spec.expected_lineage,
            Some(spec.yrs_snapshot),
            spec.compacted_through_update_seq,
            settlement,
            false,
        )
        .await;
    }
    checkpoint_collab_snapshot_impl(store, budget, deadline, spec).await
}

async fn checkpoint_collab_snapshot_impl(
    store: &CanonicalStore,
    budget: &CallBudget,
    deadline: crate::domain::common::CommandDeadline,
    spec: CheckpointCollabSession,
) -> Result<CollabSessionRecord, PortError> {
    let inner = std::sync::Arc::clone(&store.inner);
    let space = spec.scope.space_id.clone();
    let timing = Some((budget, deadline));
    store
        .with_standalone_command(space, timing, Ok, move |tx| {
            Box::pin(async move {
                let srec = lock_peer_space(tx, &inner, &spec.scope).await?;
                if srec.space.lifecycle != SpaceLifecycle::Active {
                    return Err(DomainError::ResourceNotFound.into());
                }
                if is_note_purge_fenced_tx(tx, &srec.scope.space_id, spec.note.as_str()).await? {
                    return Err(DomainError::ResourceNotFound.into());
                }

                let Some(mut cur) =
                    load_collab_session_opt_tx(tx, &srec.scope.space_id, &spec.note).await?
                else {
                    return Err(DomainError::ResourceNotFound.into());
                };
                if cur.room_state != CollabRoomState::Active {
                    return Err(DomainError::validation(ValidationReason::InvalidState).into());
                }
                if cur.lease_epoch != spec.expected_lease
                    || cur.owner_id.as_deref() != Some(spec.owner_id.as_str())
                {
                    return Err(DomainError::validation(ValidationReason::InvalidAuthority).into());
                }
                if cur.lineage_epoch != spec.expected_lineage {
                    return Err(DomainError::validation(ValidationReason::SourceMismatch).into());
                }

                let yrs_digest =
                    ContentDigest::from_bytes(*blake3::hash(&spec.yrs_snapshot).as_bytes());
                let settling = verify_unchanged_carrier_tx(
                    tx,
                    &spec.scope,
                    &cur,
                    spec.unchanged_carrier_digest,
                )
                .await?;
                advance_collab_snapshot_tx(
                    tx,
                    &spec.scope,
                    &mut cur,
                    Some(&spec.yrs_snapshot),
                    spec.compacted_through_update_seq,
                    settling,
                    false,
                )
                .await?;

                let snapshot_changed = cur.yrs_snapshot_digest != Some(yrs_digest);
                if snapshot_changed {
                    match tx {
                        BackendConn::Sqlite(conn) => {
                            sqlx::query(
                                "UPDATE collab_sessions
                                 SET yrs_snapshot_blob = ?, yrs_snapshot_blake3 = ?
                                 WHERE space_id = ? AND note_id = ? AND lease_epoch = ?",
                            )
                            .bind(&spec.yrs_snapshot)
                            .bind(yrs_digest.as_bytes().as_slice())
                            .bind(srec.scope.space_id.as_str())
                            .bind(spec.note.as_str())
                            .bind(spec.expected_lease.get() as i64)
                            .execute(&mut **conn)
                            .await
                            .map_err(|err| {
                                internal_not_committed("sqlite_ckpt_collab", err.to_string())
                            })?;
                        }
                        BackendConn::Postgres(conn) => {
                            sqlx::query(
                                "UPDATE collab_sessions
                                 SET yrs_snapshot_blob = $1, yrs_snapshot_blake3 = $2
                                 WHERE space_id = $3 AND note_id = $4 AND lease_epoch = $5",
                            )
                            .bind(&spec.yrs_snapshot)
                            .bind(yrs_digest.as_bytes().as_slice())
                            .bind(srec.scope.space_id.as_str())
                            .bind(spec.note.as_str())
                            .bind(spec.expected_lease.get() as i64)
                            .execute(&mut **conn)
                            .await
                            .map_err(|err| {
                                internal_not_committed("pg_ckpt_collab", err.to_string())
                            })?;
                        }
                    }

                    cur.yrs_snapshot_blob = Some(spec.yrs_snapshot);
                    cur.yrs_snapshot_digest = Some(yrs_digest);
                }
                Ok(cur)
            })
        })
        .await
}

async fn close_collab_session_impl(
    store: &CanonicalStore,
    budget: &CallBudget,
    mut spec: CloseCollabSession,
) -> Result<CollabSessionRecord, PortError> {
    let deadline = crate::domain::common::CommandDeadline::start(budget, "close_collab_session");
    if spec.final_yrs_snapshot.is_none()
        && (spec.compacted_through_update_seq.is_some() || spec.unchanged_carrier_digest.is_some())
    {
        return Err(DomainError::validation(ValidationReason::InvalidState).into());
    }
    if let Some(settlement) = spec.carrier_settlement.take() {
        if spec.unchanged_carrier_digest.is_some() {
            return Err(DomainError::validation(ValidationReason::InvalidState).into());
        }
        return settle_and_update_collab_session(
            store,
            budget,
            deadline,
            spec.scope,
            spec.note,
            spec.owner_id,
            spec.expected_lease,
            spec.expected_lineage,
            spec.final_yrs_snapshot,
            spec.compacted_through_update_seq,
            settlement,
            true,
        )
        .await;
    }
    close_collab_snapshot_impl(store, budget, deadline, spec).await
}

async fn close_collab_snapshot_impl(
    store: &CanonicalStore,
    budget: &CallBudget,
    deadline: crate::domain::common::CommandDeadline,
    spec: CloseCollabSession,
) -> Result<CollabSessionRecord, PortError> {
    let inner = std::sync::Arc::clone(&store.inner);
    let room_store = store.clone();
    let timing = Some((budget, deadline));
    let space = spec.scope.space_id.clone();
    store
        .with_standalone_command(space, timing, RoomTransition::confirmed, move |tx| {
            let spec_cl = spec;
            Box::pin(async move {
                let srec = lock_peer_space(tx, &inner, &spec_cl.scope).await?;
                if srec.space.lifecycle != SpaceLifecycle::Active {
                    return Err(DomainError::ResourceNotFound.into());
                }
                if is_note_purge_fenced_tx(tx, &srec.scope.space_id, spec_cl.note.as_str()).await? {
                    return Err(DomainError::ResourceNotFound.into());
                }
                let fence_guard = inner
                    .room_fences
                    .lock_for_write(&spec_cl.scope, &spec_cl.note)?;

                let Some(mut cur) =
                    load_collab_session_opt_tx(tx, &srec.scope.space_id, &spec_cl.note).await?
                else {
                    return Err(DomainError::ResourceNotFound.into());
                };
                if cur.room_state == CollabRoomState::Closed {
                    return Err(DomainError::validation(ValidationReason::InvalidState).into());
                }
                if cur.lease_epoch != spec_cl.expected_lease {
                    return Err(DomainError::validation(ValidationReason::InvalidAuthority).into());
                }
                if cur.room_state == CollabRoomState::Active && cur.owner_id != spec_cl.owner_id {
                    return Err(DomainError::validation(ValidationReason::InvalidAuthority).into());
                }
                if cur.lineage_epoch != spec_cl.expected_lineage {
                    return Err(DomainError::validation(ValidationReason::SourceMismatch).into());
                }

                let settling = verify_unchanged_carrier_tx(
                    tx,
                    &spec_cl.scope,
                    &cur,
                    spec_cl.unchanged_carrier_digest,
                )
                .await?;
                advance_collab_snapshot_tx(
                    tx,
                    &spec_cl.scope,
                    &mut cur,
                    spec_cl.final_yrs_snapshot.as_deref(),
                    spec_cl.compacted_through_update_seq,
                    settling,
                    false,
                )
                .await?;
                let new_lease = cur.lease_epoch.max(fence_guard.epoch()).checked_next()?;
                let (yrs_blob, yrs_digest, snapshot_changed) = match spec_cl.final_yrs_snapshot {
                    Some(bytes) => {
                        let d = ContentDigest::from_bytes(*blake3::hash(&bytes).as_bytes());
                        let changed = cur.yrs_snapshot_digest != Some(d);
                        (Some(bytes), Some(d), changed)
                    }
                    None => (cur.yrs_snapshot_blob, cur.yrs_snapshot_digest, false),
                };
                let digest_slice = yrs_digest.as_ref().map(|d| d.as_bytes().as_slice());

                match (tx, snapshot_changed) {
                    (BackendConn::Sqlite(conn), true) => {
                        sqlx::query(
                            "UPDATE collab_sessions
                             SET room_state = 'closed',
                                 owner_id = NULL,
                                 lease_epoch = ?,
                                 yrs_snapshot_blob = ?,
                                 yrs_snapshot_blake3 = ?
                             WHERE space_id = ? AND note_id = ?",
                        )
                        .bind(new_lease.get() as i64)
                        .bind(yrs_blob.as_deref())
                        .bind(digest_slice)
                        .bind(srec.scope.space_id.as_str())
                        .bind(spec_cl.note.as_str())
                        .execute(&mut **conn)
                        .await
                        .map_err(|err| {
                            internal_not_committed("sqlite_close_collab", err.to_string())
                        })?;
                    }
                    (BackendConn::Sqlite(conn), false) => {
                        sqlx::query(
                            "UPDATE collab_sessions
                             SET room_state = 'closed',
                                 owner_id = NULL,
                                 lease_epoch = ?
                             WHERE space_id = ? AND note_id = ?",
                        )
                        .bind(new_lease.get() as i64)
                        .bind(srec.scope.space_id.as_str())
                        .bind(spec_cl.note.as_str())
                        .execute(&mut **conn)
                        .await
                        .map_err(|err| {
                            internal_not_committed("sqlite_close_collab", err.to_string())
                        })?;
                    }
                    (BackendConn::Postgres(conn), true) => {
                        sqlx::query(
                            "UPDATE collab_sessions
                             SET room_state = 'closed',
                                 owner_id = NULL,
                                 lease_epoch = $1,
                                 yrs_snapshot_blob = $2,
                                 yrs_snapshot_blake3 = $3
                             WHERE space_id = $4 AND note_id = $5",
                        )
                        .bind(new_lease.get() as i64)
                        .bind(yrs_blob.as_deref())
                        .bind(digest_slice)
                        .bind(srec.scope.space_id.as_str())
                        .bind(spec_cl.note.as_str())
                        .execute(&mut **conn)
                        .await
                        .map_err(|err| {
                            internal_not_committed("pg_close_collab", err.to_string())
                        })?;
                    }
                    (BackendConn::Postgres(conn), false) => {
                        sqlx::query(
                            "UPDATE collab_sessions
                             SET room_state = 'closed',
                                 owner_id = NULL,
                                 lease_epoch = $1
                             WHERE space_id = $2 AND note_id = $3",
                        )
                        .bind(new_lease.get() as i64)
                        .bind(srec.scope.space_id.as_str())
                        .bind(spec_cl.note.as_str())
                        .execute(&mut **conn)
                        .await
                        .map_err(|err| {
                            internal_not_committed("pg_close_collab", err.to_string())
                        })?;
                    }
                }

                cur.room_state = CollabRoomState::Closed;
                cur.owner_id = None;
                cur.lease_epoch = new_lease;
                cur.yrs_snapshot_blob = yrs_blob;
                cur.yrs_snapshot_digest = yrs_digest;
                RoomTransition::prepare(room_store, &spec_cl.scope, fence_guard, cur)
            })
        })
        .await
}

async fn fence_collab_session_impl(
    store: &CanonicalStore,
    budget: &CallBudget,
    spec: FenceCollabSession,
) -> Result<CollabSessionRecord, PortError> {
    let deadline = crate::domain::common::CommandDeadline::start(budget, "fence_collab_session");
    let room_store = store.clone();
    store
        .with_standalone_command(
            spec.scope.space_id.clone(),
            Some((budget, deadline)),
            RoomTransition::confirmed,
            move |tx| {
                Box::pin(async move {
                    let space = lock_peer_space(tx, &room_store.inner, &spec.scope).await?;
                    if space.space.lifecycle != SpaceLifecycle::Active {
                        return Err(DomainError::ResourceNotFound.into());
                    }
                    if is_note_purge_fenced_tx(tx, &space.scope.space_id, spec.note.as_str())
                        .await?
                    {
                        return Err(DomainError::ResourceNotFound.into());
                    }
                    let guard = room_store
                        .inner
                        .room_fences
                        .lock_for_write(&spec.scope, &spec.note)?;
                    let mut room =
                        load_collab_session_opt_tx(tx, &space.scope.space_id, &spec.note)
                            .await?
                            .ok_or(DomainError::ResourceNotFound)?;
                    validate_settlement_room(
                        &room,
                        &room.carrier_rev_id,
                        Some(&spec.owner_id),
                        spec.expected_lease,
                        spec.expected_lineage,
                        false,
                    )?;
                    let new_lease = room.lease_epoch.max(guard.epoch()).checked_next()?;
                    const SQL: &str = "UPDATE collab_sessions
                    SET room_state = 'fenced', owner_id = NULL, lease_epoch = $1
                    WHERE space_id = $2 AND note_id = $3 AND lease_epoch = $4
                        AND lineage_epoch = $5 AND room_state = 'active' AND owner_id = $6
                    RETURNING lease_epoch";
                    let lease: Option<i64> = match tx {
                        BackendConn::Sqlite(conn) => {
                            sqlx::query_scalar(SQL)
                                .bind(new_lease.get() as i64)
                                .bind(spec.scope.space_id.as_str())
                                .bind(spec.note.as_str())
                                .bind(spec.expected_lease.get() as i64)
                                .bind(spec.expected_lineage.get() as i64)
                                .bind(&spec.owner_id)
                                .fetch_optional(&mut **conn)
                                .await
                        }
                        BackendConn::Postgres(conn) => {
                            sqlx::query_scalar(SQL)
                                .bind(new_lease.get() as i64)
                                .bind(spec.scope.space_id.as_str())
                                .bind(spec.note.as_str())
                                .bind(spec.expected_lease.get() as i64)
                                .bind(spec.expected_lineage.get() as i64)
                                .bind(&spec.owner_id)
                                .fetch_optional(&mut **conn)
                                .await
                        }
                    }
                    .map_err(|error| {
                        internal_not_committed("fence_collab_room", error.to_string())
                    })?;
                    if lease.is_none() {
                        return Err(
                            DomainError::validation(ValidationReason::InvalidAuthority).into()
                        );
                    }
                    room.lease_epoch = new_lease;
                    room.room_state = CollabRoomState::Fenced;
                    room.owner_id = None;
                    RoomTransition::prepare(room_store, &spec.scope, guard, room)
                })
            },
        )
        .await
}

fn validate_settlement_room(
    room: &CollabSessionRecord,
    carrier: &RevisionId,
    owner: Option<&str>,
    lease: LeaseEpoch,
    lineage: LineageEpoch,
    closing: bool,
) -> Result<(), PortError> {
    match room.room_state {
        CollabRoomState::Active if room.owner_id.as_deref() != owner => {
            return Err(DomainError::validation(ValidationReason::InvalidAuthority).into());
        }
        CollabRoomState::Active => {}
        CollabRoomState::Fenced if closing => {}
        _ => return Err(DomainError::validation(ValidationReason::InvalidState).into()),
    }
    if room.lease_epoch != lease {
        return Err(DomainError::validation(ValidationReason::InvalidAuthority).into());
    }
    if room.lineage_epoch != lineage || &room.carrier_rev_id != carrier {
        return Err(DomainError::validation(ValidationReason::SourceMismatch).into());
    }
    Ok(())
}

impl CollabSettlementActor {
    fn authorize_space(&self, space: &Space) -> Result<(), PortError> {
        match self {
            Self::Writer(auth) => {
                auth.authorize_space_write(space)?;
            }
            Self::Recovery { authority } => {
                authority.require(ServicePurpose::CollabRecovery)?;
                if space.lifecycle != SpaceLifecycle::Active {
                    return Err(DomainError::ResourceNotFound.into());
                }
            }
        }
        Ok(())
    }

    fn authorize_resource(&self, facts: &ResourceFacts) -> Result<(), PortError> {
        match self {
            Self::Writer(auth) => {
                auth.authorize_direct_write(facts, facts)?;
            }
            Self::Recovery { authority } => {
                authority.require(ServicePurpose::CollabRecovery)?;
                if facts.class != DocClass::UserDoc
                    || facts.space.lifecycle != SpaceLifecycle::Active
                {
                    return Err(DomainError::ResourceNotFound.into());
                }
            }
        }
        Ok(())
    }

    async fn authorize_pending(
        &self,
        tx: &mut BackendConn<'_>,
        scope: &HistoryScope,
        room: &CollabSessionRecord,
    ) -> Result<(), PortError> {
        if matches!(self, Self::Recovery { .. })
            && !room.carrier_dirty
            && !has_uncompacted_updates_tx(tx, scope, &room.note).await?
        {
            return Err(DomainError::validation(ValidationReason::InvalidState).into());
        }
        Ok(())
    }

    fn principal<'a>(&'a self, head: &'a NoteHeadRow) -> &'a PrincipalId {
        match self {
            Self::Writer(auth) => auth.principal(),
            Self::Recovery { .. } => &head.last_actor_id,
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn settle_and_update_collab_session(
    store: &CanonicalStore,
    budget: &CallBudget,
    deadline: crate::domain::common::CommandDeadline,
    scope: HistoryScope,
    note: NoteId,
    expected_owner: Option<String>,
    expected_lease: LeaseEpoch,
    expected_lineage: LineageEpoch,
    yrs_snapshot: Option<Vec<u8>>,
    compacted_through: Option<u64>,
    settlement: CollabCarrierSettlement,
    close_room: bool,
) -> Result<CollabSessionRecord, PortError> {
    deadline
        .prepare(budget, || store.ensure_blob_backend_ready())
        .await?;
    let transition = RoomCarrierTransition {
        expected_owner,
        expected_lease,
        expected_lineage,
        yrs_snapshot,
        compacted_through,
        close_room,
        client_command: false,
        replace_at_same_prefix: false,
    };
    let (space_rec, base_head) = deadline
        .prepare(budget, || {
            transition.check_before_staging_for_actor(
                store,
                budget,
                &scope,
                &note,
                settlement.actor.clone(),
                None,
            )
        })
        .await?;

    if base_head.doc_class == DocClass::EncryptedNote {
        return Err(DomainError::UnsafePlaintextOutsideAgeFence.into());
    }
    let digest = base_head.content_digest.ok_or_else(|| {
        internal_not_committed(
            "settlement_missing_digest",
            "active note lacks content_blake3",
        )
    })?;
    let bytes = deadline
        .prepare(budget, || {
            store.read_verified_blob(&space_rec.scope, digest)
        })
        .await?;
    let previous = std::str::from_utf8(&bytes).map_err(|_| {
        internal_not_committed(
            "corrupt_note_utf8",
            "canonical note carrier is not valid UTF-8",
        )
    })?;
    if previous == settlement.carrier {
        if close_room {
            return close_collab_snapshot_impl(
                store,
                budget,
                deadline,
                CloseCollabSession {
                    scope,
                    note,
                    owner_id: transition.expected_owner,
                    expected_lease,
                    expected_lineage,
                    final_yrs_snapshot: transition.yrs_snapshot,
                    compacted_through_update_seq: compacted_through,
                    carrier_settlement: None,
                    unchanged_carrier_digest: Some(digest),
                },
            )
            .await;
        }
        let owner_id = transition
            .expected_owner
            .ok_or_else(|| DomainError::validation(ValidationReason::InvalidAuthority))?;
        let yrs_snapshot = transition
            .yrs_snapshot
            .ok_or_else(|| DomainError::validation(ValidationReason::InvalidState))?;
        return checkpoint_collab_snapshot_impl(
            store,
            budget,
            deadline,
            CheckpointCollabSession {
                scope,
                note,
                owner_id,
                expected_lease,
                expected_lineage,
                yrs_snapshot,
                compacted_through_update_seq: compacted_through,
                carrier_settlement: None,
                unchanged_carrier_digest: Some(digest),
            },
        )
        .await;
    }
    let header = enforce_room_frontmatter_unchanged_with_header(
        previous,
        &settlement.carrier,
        base_head.doc_class,
    )?;
    let info = analyze_and_prepare_carrier_async(
        deadline,
        budget,
        &settlement.carrier,
        base_head.doc_class,
        &base_head.slug,
        store.blob_codec(),
        header,
    )
    .await?;
    let ticket = deadline
        .prepare(budget, || {
            store.stage_blob_for_batch(
                &space_rec.scope,
                space_rec.active_epoch,
                &info.prepared_blob,
            )
        })
        .await?;
    let staged_bytes = ticket.compressed_size;
    let room_store = store.clone();
    let scope_cl = space_rec.scope.clone();

    let intent = PreparedWriteIntent {
        scope: space_rec.scope.clone(),
        active_epoch: space_rec.active_epoch,
        idempotency: None,
        source_note_ids: vec![note.clone()],
        staged_bytes,
        required_semantic_cut: None,
        execute: Box::new(move |tx, item_ctx| {
            Box::pin(async move {
                settlement.actor.authorize_space(&item_ctx.space)?;
                let head = load_note_head_row_tx(tx, &scope_cl.space_id, &note).await?;
                if head.lifecycle != Lifecycle::Active {
                    return Err(DomainError::ResourceNotFound.into());
                }

                let require_active_folders =
                    !matches!(settlement.actor, CollabSettlementActor::Recovery { .. });
                let (facts, anc) = build_resource_facts_tx(
                    tx,
                    &item_ctx.space,
                    &head.parent_folder_id,
                    head.doc_class,
                    Some(head.note_id.clone()),
                    require_active_folders,
                )
                .await?;
                settlement.actor.authorize_resource(&facts)?;
                if head.head_rev_id != base_head.head_rev_id {
                    return Err(DomainError::RevisionConflict {
                        current: head.head_rev_id,
                        lineage: None,
                    }
                    .into());
                }
                let room = load_collab_session_opt_tx(tx, &scope_cl.space_id, &note)
                    .await?
                    .ok_or(DomainError::ResourceNotFound)?;
                validate_settlement_room(
                    &room,
                    &base_head.head_rev_id,
                    transition.expected_owner.as_deref(),
                    transition.expected_lease,
                    transition.expected_lineage,
                    transition.close_room,
                )?;
                settlement
                    .actor
                    .authorize_pending(tx, &scope_cl, &room)
                    .await?;
                let actor_id = settlement.actor.principal(&head).clone();

                let seq = item_ctx.alloc_next_seq()?;
                let new_rev = new_revision_id()?;
                let now_ts = now_utc_timestamp()?;
                let (sec, nsec) = encode_timestamp_parts(now_ts);
                let seq_i64 = seq.get() as i64;
                let digest = info.prepared_blob.digest;

                item_ctx.record_staged_ticket(ticket.clone());
                activate_and_bind_blob_ref_tx(
                    tx,
                    &item_ctx.scope,
                    item_ctx.active_epoch,
                    &BlobReferenceClaim {
                        ticket,
                        owner_kind: BlobOwnerKind::NoteRevision,
                        owner_id: note.as_str().to_owned(),
                        owner_rev_id: new_rev.as_str().to_owned(),
                        resource_key: "carrier".to_owned(),
                    },
                    seq,
                )
                .await?;

                let class_str = doc_class_to_db(head.doc_class);
                match tx {
                    BackendConn::Sqlite(conn) => {
                        sqlx::query(
                            "UPDATE note_heads
                             SET title = ?, title_fold = ?, doc_class = ?, head_rev_id = ?,
                                 content_blake3 = ?, byte_size = ?, updated_seq = ?,
                                 updated_at_sec = ?, updated_at_nsec = ?, last_actor_id = ?
                             WHERE space_id = ? AND note_id = ?",
                        )
                        .bind(&info.title)
                        .bind(&info.title_fold)
                        .bind(class_str)
                        .bind(new_rev.as_str())
                        .bind(digest.as_bytes().as_slice())
                        .bind(info.byte_size as i64)
                        .bind(seq_i64)
                        .bind(sec)
                        .bind(nsec)
                        .bind(actor_id.as_str())
                        .bind(scope_cl.space_id.as_str())
                        .bind(note.as_str())
                        .execute(&mut **conn)
                        .await
                        .map_err(|err| {
                            internal_not_committed("sqlite_settle_collab_head", err.to_string())
                        })?;
                    }
                    BackendConn::Postgres(conn) => {
                        sqlx::query(
                            "UPDATE note_heads
                             SET title = $1, title_fold = $2, doc_class = $3, head_rev_id = $4,
                                 content_blake3 = $5, byte_size = $6, updated_seq = $7,
                                 updated_at_sec = $8, updated_at_nsec = $9, last_actor_id = $10
                             WHERE space_id = $11 AND note_id = $12",
                        )
                        .bind(&info.title)
                        .bind(&info.title_fold)
                        .bind(class_str)
                        .bind(new_rev.as_str())
                        .bind(digest.as_bytes().as_slice())
                        .bind(info.byte_size as i64)
                        .bind(seq_i64)
                        .bind(sec)
                        .bind(nsec)
                        .bind(actor_id.as_str())
                        .bind(scope_cl.space_id.as_str())
                        .bind(note.as_str())
                        .execute(&mut **conn)
                        .await
                        .map_err(|err| {
                            internal_not_committed("pg_settle_collab_head", err.to_string())
                        })?;
                    }
                }

                if info.title_fold != head.title_fold {
                    crate::domain::common::insert_note_alias_tx(
                        tx,
                        &scope_cl.space_id,
                        &head.parent_folder_id,
                        &head.slug_fold,
                        &head.title_fold,
                        &note,
                        seq,
                    )
                    .await?;
                }

                let current_schema = load_current_space_schema_tx(tx, &scope_cl.space_id).await?;
                let eval_fields = evaluate_fields_with_schema(
                    info.raw_fields.as_ref(),
                    info.diagnostics.first(),
                    current_schema.as_ref().map(|s| &s.fields),
                );
                let changed_fields =
                    changed_revision_fields_tx(tx, &scope_cl, &head.head_rev_id, &eval_fields)
                        .await?;
                let meta = RevisionMetadataEnvelope::v1(RevisionMetadataPayload::Note(
                    NoteRevisionMetadata {
                        folder_page: anc.cover_note.as_ref() == Some(&note),
                        note_id: note.clone(),
                        parent_folder_id: head.parent_folder_id.clone(),
                        is_root_child: anc.is_root_child,
                        slug: head.slug,
                        slug_fold: head.slug_fold,
                        title: info.title,
                        doc_class: head.doc_class,
                        lifecycle: Lifecycle::Active,
                        visibility_mask: head.visibility_mask,
                        byte_size: info.byte_size,
                        content_digest: Some(digest),
                        schema_revision: current_schema.map(|s| s.schema_revision),
                        raw_fields: info.raw_fields,
                        evaluated_fields: eval_fields,
                        diagnostics: info.diagnostics,
                        logical_updated_at: None,
                    },
                ))
                .encode()?;

                insert_revision_row(
                    tx,
                    &scope_cl,
                    &new_rev,
                    "note",
                    note.as_str(),
                    seq,
                    seq,
                    Some(&head.head_rev_id),
                    None,
                    Some(digest),
                    &meta,
                    &actor_id,
                    None,
                    now_ts,
                )
                .await?;

                let out_rec = transition
                    .commit_revision(
                        tx,
                        item_ctx,
                        &room_store,
                        &note,
                        &base_head.head_rev_id,
                        &new_rev,
                        seq,
                    )
                    .await?;
                let stored_wire = StoredCollabSessionV1::from(&out_rec);
                let resp_bytes = CanonicalStore::encode_command_outcome(&stored_wire)?;

                let cmd_id = new_prefixed_hex_id("cmd_")?;
                let payload_id = format!("eff:{cmd_id}");
                let range = CommandSeqRange::new(seq, seq)?;
                let cp = build_effect_payload_draft(
                    payload_id,
                    scope_cl,
                    range,
                    "collab_settlement",
                    EffectBodyV1::Notes {
                        notes: vec![ChangedNoteSummaryV1 {
                            note_id: note.clone(),
                            revision: new_rev.clone(),
                            rank_version: note_rank_version_digest(&new_rev, None),
                            lifecycle: Lifecycle::Active,
                            doc_class: head.doc_class,
                            changed_fields,
                        }],
                    },
                    vec![note.clone()],
                )?;

                Ok(ItemCommitArtifacts {
                    command_id: cmd_id,
                    command_kind: "collab_settlement".to_owned(),
                    events: vec![BatchEventDraft {
                        space_seq: seq,
                        entity_type: "note".to_owned(),
                        entity_id: note.as_str().to_owned(),
                        op_kind: "edit".to_owned(),
                        rev_id: new_rev,
                        lifecycle: Lifecycle::Active,
                        doc_class: Some(head.doc_class),
                    }],
                    change_payload: Some(cp),
                    receipt_detail_blob: None,
                    receipt_sanitized_blob: resp_bytes.clone(),
                    receipt_owner_note_ids: vec![note],
                    response_bytes: resp_bytes,
                })
            })
        }),
    };

    let stored: StoredCollabSessionV1 = deadline.submit(store, budget, intent).await?;
    stored.try_into()
}

/// Updates the collaborative state in the transaction that owns the carrier revision.
pub(crate) struct RoomCarrierTransition {
    expected_owner: Option<String>,
    expected_lease: LeaseEpoch,
    expected_lineage: LineageEpoch,
    yrs_snapshot: Option<Vec<u8>>,
    compacted_through: Option<u64>,
    close_room: bool,
    client_command: bool,
    replace_at_same_prefix: bool,
}

impl RoomCarrierTransition {
    /// A room-owned command can add CRDT changes in the same transaction as
    /// its canonical revision while preserving the accepted peer WAL prefix.
    pub(crate) fn for_room_command(
        owner_id: String,
        expected_lease: LeaseEpoch,
        expected_lineage: LineageEpoch,
        yrs_snapshot: Vec<u8>,
        compacted_through: Option<u64>,
    ) -> Self {
        Self {
            expected_owner: Some(owner_id),
            expected_lease,
            expected_lineage,
            yrs_snapshot: Some(yrs_snapshot),
            compacted_through,
            close_room: false,
            client_command: true,
            replace_at_same_prefix: true,
        }
    }

    pub(crate) async fn check_before_staging(
        &self,
        store: &CanonicalStore,
        budget: &CallBudget,
        scope: &HistoryScope,
        note: &NoteId,
        auth: &EngineAuthContext,
        base: Option<&RevisionId>,
    ) -> Result<(SpaceRecord, crate::domain::common::NoteHeadRow), PortError> {
        self.check_before_staging_for_actor(
            store,
            budget,
            scope,
            note,
            CollabSettlementActor::writer(auth.clone()),
            base,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn check_before_staging_for_actor(
        &self,
        store: &CanonicalStore,
        budget: &CallBudget,
        scope: &HistoryScope,
        note: &NoteId,
        actor: CollabSettlementActor,
        base: Option<&RevisionId>,
    ) -> Result<(SpaceRecord, NoteHeadRow), PortError> {
        if self.yrs_snapshot.is_none() && self.compacted_through.is_some() {
            return Err(DomainError::validation(ValidationReason::InvalidState).into());
        }
        let scope = scope.clone();
        let note = note.clone();
        let base = base.cloned();
        let owner = self.expected_owner.clone();
        let lease = self.expected_lease;
        let lineage = self.expected_lineage;
        let allow_fenced = self.close_room && !self.client_command;
        let needs_empty_snapshot = self.client_command && self.yrs_snapshot.is_none();
        store
            .with_read_tx_budget(Some(budget), |tx| {
                Box::pin(async move {
                    let srec = load_space_record(tx, &scope.space_id).await?;
                    srec.scope.check(&scope)?;
                    actor.authorize_space(&srec.space)?;
                    let head = load_note_head_row_tx(tx, &scope.space_id, &note).await?;
                    if head.lifecycle != Lifecycle::Active
                        || is_note_purge_fenced_tx(tx, &scope.space_id, note.as_str()).await?
                    {
                        return Err(DomainError::ResourceNotFound.into());
                    }
                    let require_active_folders =
                        !matches!(actor, CollabSettlementActor::Recovery { .. });
                    let (facts, _) = build_resource_facts_tx(
                        tx,
                        &srec.space,
                        &head.parent_folder_id,
                        head.doc_class,
                        Some(head.note_id.clone()),
                        require_active_folders,
                    )
                    .await?;
                    actor.authorize_resource(&facts)?;
                    if base.is_some_and(|expected| head.head_rev_id != expected) {
                        return Err(DomainError::RevisionConflict {
                            current: head.head_rev_id,
                            lineage: None,
                        }
                        .into());
                    }
                    let room = load_collab_session_opt_tx(tx, &scope.space_id, &note)
                        .await?
                        .ok_or(DomainError::ResourceNotFound)?;
                    validate_settlement_room(
                        &room,
                        &head.head_rev_id,
                        owner.as_deref(),
                        lease,
                        lineage,
                        allow_fenced,
                    )?;
                    actor.authorize_pending(tx, &scope, &room).await?;
                    if needs_empty_snapshot
                        && (room.yrs_snapshot_blob.is_some() || room.carrier_dirty)
                    {
                        return Err(DomainError::validation(ValidationReason::InvalidState).into());
                    }
                    Ok((srec, head))
                })
            })
            .await
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn commit_revision(
        self,
        tx: &mut BackendConn<'_>,
        item_ctx: &mut crate::writer::ItemExecCtx,
        store: &CanonicalStore,
        note: &NoteId,
        base_revision: &RevisionId,
        new_rev: &RevisionId,
        seq: SpaceSeq,
    ) -> Result<CollabSessionRecord, PortError> {
        let Self {
            expected_owner,
            expected_lease,
            expected_lineage,
            yrs_snapshot,
            compacted_through,
            close_room,
            client_command,
            replace_at_same_prefix,
        } = self;
        if yrs_snapshot.is_none() && compacted_through.is_some() {
            return Err(DomainError::validation(ValidationReason::InvalidState).into());
        }
        let scope_cl = item_ctx.scope.clone();
        let seq_i64 = seq.get() as i64;
        let fence_guard = if close_room {
            Some(store.inner.room_fences.lock_for_write(&scope_cl, note)?)
        } else {
            None
        };

        let Some(mut cur) = load_collab_session_opt_tx(tx, &scope_cl.space_id, note).await? else {
            return Err(DomainError::ResourceNotFound.into());
        };
        validate_settlement_room(
            &cur,
            base_revision,
            expected_owner.as_deref(),
            expected_lease,
            expected_lineage,
            close_room && !client_command,
        )?;

        if client_command && yrs_snapshot.is_none() && cur.yrs_snapshot_blob.is_some() {
            return Err(DomainError::validation(ValidationReason::InvalidState).into());
        }
        let recovering_fenced = cur.room_state == CollabRoomState::Fenced;
        advance_collab_snapshot_tx(
            tx,
            &scope_cl,
            &mut cur,
            yrs_snapshot.as_deref(),
            compacted_through,
            true,
            replace_at_same_prefix,
        )
        .await?;
        if client_command && cur.carrier_dirty {
            return Err(DomainError::validation(ValidationReason::InvalidState).into());
        }
        let new_lease = if let Some(guard) = &fence_guard {
            cur.lease_epoch.max(guard.epoch()).checked_next()?
        } else {
            cur.lease_epoch
        };
        let new_state = if close_room {
            CollabRoomState::Closed
        } else {
            CollabRoomState::Active
        };
        let new_owner = if close_room { None } else { cur.owner_id };
        let (final_yrs, final_yrs_digest) = match yrs_snapshot {
            Some(b) => {
                let d = ContentDigest::from_bytes(*blake3::hash(&b).as_bytes());
                (Some(b), Some(d))
            }
            None => (cur.yrs_snapshot_blob, cur.yrs_snapshot_digest),
        };
        let digest_slice = final_yrs_digest.as_ref().map(|d| d.as_bytes().as_slice());

        match tx {
            BackendConn::Sqlite(conn) => {
                sqlx::query(
                    "UPDATE collab_sessions
                     SET lease_epoch = ?,
                         carrier_rev_id = ?,
                         yrs_snapshot_blob = ?,
                         yrs_snapshot_blake3 = ?,
                         room_state = ?,
                         owner_id = ?,
                         updated_seq = ?
                     WHERE space_id = ? AND note_id = ?",
                )
                .bind(new_lease.get() as i64)
                .bind(new_rev.as_str())
                .bind(final_yrs.as_deref())
                .bind(digest_slice)
                .bind(new_state.as_db())
                .bind(new_owner.as_deref())
                .bind(seq_i64)
                .bind(scope_cl.space_id.as_str())
                .bind(note.as_str())
                .execute(&mut **conn)
                .await
                .map_err(|err| {
                    internal_not_committed("sqlite_settle_collab_sess", err.to_string())
                })?;
            }
            BackendConn::Postgres(conn) => {
                sqlx::query(
                    "UPDATE collab_sessions
                     SET lease_epoch = $1,
                         carrier_rev_id = $2,
                         yrs_snapshot_blob = $3,
                         yrs_snapshot_blake3 = $4,
                         room_state = $5,
                         owner_id = $6,
                         updated_seq = $7
                     WHERE space_id = $8 AND note_id = $9",
                )
                .bind(new_lease.get() as i64)
                .bind(new_rev.as_str())
                .bind(final_yrs.as_deref())
                .bind(digest_slice)
                .bind(new_state.as_db())
                .bind(new_owner.as_deref())
                .bind(seq_i64)
                .bind(scope_cl.space_id.as_str())
                .bind(note.as_str())
                .execute(&mut **conn)
                .await
                .map_err(|err| internal_not_committed("pg_settle_collab_sess", err.to_string()))?;
            }
        }

        let out_rec = CollabSessionRecord {
            note: note.clone(),
            lease_epoch: new_lease,
            lineage_epoch: cur.lineage_epoch,
            carrier_rev_id: new_rev.clone(),
            yrs_snapshot_blob: final_yrs,
            yrs_snapshot_digest: final_yrs_digest,
            snapshot_coverage: cur.snapshot_coverage,
            carrier_dirty: cur.carrier_dirty,
            room_state: new_state,
            owner_id: new_owner,
            updated_seq: seq,
        };
        if let Some(guard) = fence_guard {
            let mut transition = RoomTransition::new(store.clone(), &scope_cl, guard, &out_rec)?;
            if recovering_fenced && base_revision != new_rev {
                transition.record_recovery(base_revision.clone(), new_rev.clone());
            }
            item_ctx.on_commit(move || transition.publish());
        }
        Ok(out_rec)
    }
}

#[cfg(test)]
mod tests {
    use super::{
        FENCE_ROOMS_ON_TAKEOVER_SQL, RECONCILE_SQLITE_ACTIVE_COLLAB_SQL,
        admission::{LIST_FENCED_COLLAB_LEASES_SQL, LIST_OWNED_ACTIVE_COLLAB_SESSIONS_SQL},
    };
    use crate::config::CanonicalConfig;
    use crate::runtime::{CanonicalRuntime, CreateSpaceSpec};
    use notarium_core::{
        auth::SpaceKind,
        epoch::DataRoot,
        ids::{
            FolderId, HistoryIncarnation, InstallationId, LeaseEpoch, PrincipalId, SpaceId,
            SpaceSeq,
        },
    };
    use sqlx::{Connection, Row};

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

    #[tokio::test]
    async fn sqlite_collab_unclosed_partial_index_used_by_production_queries() {
        let dir = TestDir::new("collab-unclosed-plan");
        let data_root = DataRoot::new(&dir.0);
        let db_path = data_root.canonical();
        let (store, runtime) = CanonicalRuntime::open(CanonicalConfig::local_default(
            InstallationId::from_bytes([0x61; 16]),
            data_root,
        ))
        .await
        .unwrap();
        let space = SpaceId::from_bytes([0x62; 16]);
        let root = FolderId::from_bytes([0x63; 16]);
        store
            .create_space(CreateSpaceSpec {
                space_id: space.clone(),
                incarnation: HistoryIncarnation::from_bytes([0x64; 16]),
                slug: "plan-test".into(),
                root_folder_id: root.clone(),
                kind: SpaceKind::Shared,
                owner: PrincipalId::from_bytes([0x65; 16]),
                active_epoch: LeaseEpoch::new(1).unwrap(),
                initial_last_seq: SpaceSeq::ZERO,
                created_at: None,
            })
            .await
            .unwrap();
        runtime.shutdown().await.unwrap();

        let mut raw = sqlx::SqliteConnection::connect(&format!("sqlite://{}", db_path.display()))
            .await
            .unwrap();
        for i in 0..200_u32 {
            let note_id = format!("note_{i:032x}");
            let state = match i {
                0 => "active",
                1 => "fenced",
                _ => "closed",
            };
            let owner = (state == "active").then_some("owner-1");
            sqlx::query(
                "INSERT INTO note_heads(
                    space_id, note_id, parent_folder_id, slug, slug_fold, title, title_fold,
                    doc_class, head_rev_id, content_blake3, byte_size, lifecycle_state,
                    visibility_mask, settlement_successor_id, created_seq, updated_seq,
                    created_at_sec, created_at_nsec, updated_at_sec, updated_at_nsec, last_actor_id
                 ) VALUES (?, ?, ?, ?, ?, 'T', 't', 'user-doc', 'rev1', zeroblob(32), 1, 'active', 1, NULL, 1, 1, 0, 0, 0, 0, 'owner')",
            )
            .bind(space.as_str())
            .bind(&note_id)
            .bind(root.as_str())
            .bind(format!("n-{i}"))
            .bind(format!("n-{i}"))
            .execute(&mut raw)
            .await
            .unwrap();
            sqlx::query(
                "INSERT INTO collab_sessions(
                    space_id, note_id, lease_epoch, lineage_epoch, carrier_rev_id,
                    yrs_snapshot_blake3, room_state, owner_id, updated_seq, yrs_snapshot_blob
                 ) VALUES (?, ?, 1, 1, 'rev1', NULL, ?, ?, 1, NULL)",
            )
            .bind(space.as_str())
            .bind(&note_id)
            .bind(state)
            .bind(owner)
            .execute(&mut raw)
            .await
            .unwrap();
        }
        sqlx::raw_sql("ANALYZE").execute(&mut raw).await.unwrap();

        let plan_fenced = sqlx::query(sqlx::AssertSqlSafe(format!(
            "EXPLAIN QUERY PLAN {LIST_FENCED_COLLAB_LEASES_SQL}"
        )))
        .bind(space.as_str())
        .bind(64i64)
        .fetch_all(&mut raw)
        .await
        .unwrap();
        let plan_owned = sqlx::query(sqlx::AssertSqlSafe(format!(
            "EXPLAIN QUERY PLAN {LIST_OWNED_ACTIVE_COLLAB_SESSIONS_SQL}"
        )))
        .bind(space.as_str())
        .bind("owner-1")
        .bind(64i64)
        .fetch_all(&mut raw)
        .await
        .unwrap();
        let plan_takeover = sqlx::query(sqlx::AssertSqlSafe(format!(
            "EXPLAIN QUERY PLAN {FENCE_ROOMS_ON_TAKEOVER_SQL}"
        )))
        .bind(space.as_str())
        .fetch_all(&mut raw)
        .await
        .unwrap();
        let plan_startup = sqlx::query(sqlx::AssertSqlSafe(format!(
            "EXPLAIN QUERY PLAN {RECONCILE_SQLITE_ACTIVE_COLLAB_SQL}"
        )))
        .fetch_all(&mut raw)
        .await
        .unwrap();

        for (label, rows) in [
            ("LIST_FENCED_COLLAB_LEASES_SQL", plan_fenced),
            ("LIST_OWNED_ACTIVE_COLLAB_SESSIONS_SQL", plan_owned),
            ("FENCE_ROOMS_ON_TAKEOVER_SQL", plan_takeover),
            ("RECONCILE_SQLITE_ACTIVE_COLLAB_SQL", plan_startup),
        ] {
            let joined = rows
                .into_iter()
                .map(|r| r.get::<String, _>("detail"))
                .collect::<Vec<_>>()
                .join(" | ");
            assert!(
                joined.contains("idx_collab_sessions_unclosed"),
                "{label} must use idx_collab_sessions_unclosed on SQLite, got plan: {joined}"
            );
            assert!(
                !joined.contains("USE TEMP B-TREE"),
                "{label} must not build a temp B-tree, got plan: {joined}"
            );
        }
        let _ = raw.close().await;
    }
}
