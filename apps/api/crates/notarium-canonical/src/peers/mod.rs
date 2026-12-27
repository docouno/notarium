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
            BatchNoteHead, FolderAncestryCache, NoteHeadRow, derive_command_identity_spec,
            load_current_space_schema_tx, load_note_head_row_tx, note_rank_version_digest,
            validate_mutation_identity,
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
#[serde(
    tag = "kind",
    content = "data",
    rename_all = "snake_case",
    deny_unknown_fields
)]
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

pub const MAX_JOB_DELEGATION_BYTES: usize = 64 * 1024;

fn encode_job_payload(value: &StoredJobPayloadV1) -> Result<Vec<u8>, PortError> {
    crate::codec::encode_msgpack_bounded::<MAX_MSGPACK_DECODE_BYTES>(value, "encode_job_payload")?
        .ok_or_else(|| DomainError::validation(ValidationReason::BudgetExceeded).into())
}

fn decode_job_payload(bytes: &[u8]) -> Result<StoredJobPayloadV1, PortError> {
    decode_msgpack_bounded(bytes, MAX_MSGPACK_DECODE_BYTES)
}

fn encode_job_delegation(delegation: &JobDelegation) -> Result<Vec<u8>, PortError> {
    crate::codec::encode_msgpack_bounded::<MAX_JOB_DELEGATION_BYTES>(
        delegation,
        "encode_job_delegation",
    )?
    .ok_or_else(|| DomainError::validation(ValidationReason::BudgetExceeded).into())
}

fn decode_job_delegation(bytes: &[u8]) -> Result<JobDelegation, PortError> {
    decode_msgpack_bounded(bytes, MAX_JOB_DELEGATION_BYTES)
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
#[serde(deny_unknown_fields)]
struct StoredContentJobV1 {
    id: JobId,
    kind: StoredJobPayloadV1,
    state: StoredJobStateV1,
    completed_units: u64,
    #[serde(deserialize_with = "notarium_core::ports::control::deserialize_required_option")]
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
#[serde(deny_unknown_fields)]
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

impl crate::writer::replay::VerifyReplayedOutcome for StoredCommittedJobV1 {
    fn verify_replayed(
        &self,
        scope: &HistoryScope,
        canonical_seq: SpaceSeq,
        idemp: &crate::writer::CommandIdentitySpec,
    ) -> Result<(), PortError> {
        crate::writer::replay::verify_receipt_token(&self.receipt, scope, canonical_seq)?;
        if !idemp.matches_job_target(&self.value.id) {
            return Err(crate::writer::replay::corrupt_replayed_target(
                "replayed job receipt does not match target job",
            ));
        }
        Ok(())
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

mod collab;
mod job_lifecycle;
mod jobs;

#[cfg(any(test, feature = "test-support"))]
pub use collab::AppendCollabUpdate;
use collab::*;
pub use collab::{
    AppendCollabUpdates, CheckpointCollabSession, CloseCollabSession, CollabCarrierSettlement,
    CollabRoomState, CollabSessionRecord, CollabSessionSnapshot, CollabSettlementActor,
    CollabUpdateEntry, FenceCollabSession, OpenCollabSession, RoomWalEntry,
};
pub(crate) use collab::{
    RoomCarrierTransition, fence_rooms_on_takeover_tx, reconcile_collab_fences_on_startup,
};
pub(crate) use job_lifecycle::job_clock_ms;
use job_lifecycle::*;
pub use jobs::verify_retained_job_payload;
use jobs::*;
pub(crate) use jobs::{authorize_job_replay_tx, doc_class_mask_bit, read_visible_job_tx};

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
    /// Visit Spaces in database order over the interval `(after, through]`.
    /// Ineligible Spaces count toward the page limit but have no runnable scope.
    pub async fn archive_job_scopes(
        &self,
        budget: &CallBudget,
        class: ArchiveJobClass,
        after: Option<&SpaceId>,
        through: Option<&SpaceId>,
        limit: PageLimit,
    ) -> Result<ArchiveScopePage, PortError> {
        let after = after.map_or("", SpaceId::as_str).to_owned();
        let through = through.map(|space| space.as_str().to_owned());
        self.with_read_tx_budget(Some(budget), |tx| {
            Box::pin(async move {
                let now = job_clock_ms(tx).await?;
                let rows: Vec<(String, Option<Vec<u8>>)> =
                    crate::sql_exec::on_backend!(tx, |conn| {
                        sqlx::query_as(RUNNABLE_ARCHIVE_SCOPES)
                            .bind(after)
                            .bind(i64::from(limit.get()))
                            .bind(class.as_db())
                            .bind(now)
                            .bind(through.as_deref())
                            .fetch_all(&mut **conn)
                            .await
                    })
                    .map_err(|err| crate::runtime::pg_read_error("archive_job_scopes", err))?;
                let next = if rows.len() == usize::from(limit.get()) {
                    rows.last()
                        .filter(|(space, _)| Some(space) != through.as_ref())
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
                let rows: Vec<(String, Vec<u8>)> = crate::sql_exec::on_backend!(tx, |conn| {
                    sqlx::query_as(SQL)
                        .bind(after)
                        .bind(i64::from(limit.get()))
                        .fetch_all(&mut **conn)
                        .await
                })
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
                let sql = "SELECT delegation_msgpack FROM content_jobs
                    WHERE space_id = $1 AND job_id = $2 AND payload_erased_by_purge = 0
                      AND job_kind IN ('import', 'export')";
                let bytes: Option<Vec<u8>> = crate::sql_exec::on_backend!(tx, |conn| {
                    sqlx::query_scalar::<_, Option<Vec<u8>>>(sql)
                        .bind(scope.space_id.as_str())
                        .bind(id.as_str())
                        .fetch_optional(&mut **conn)
                        .await
                })
                .map_err(|err| crate::runtime::pg_read_error("archive_job_delegation", err))?
                .flatten();
                let Some(bytes) = bytes else {
                    return Ok(None);
                };
                let delegation = decode_job_delegation(&bytes)?;
                delegation.scope().check(&scope)?;
                Ok(Some(delegation))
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
        let inner = std::sync::Arc::clone(&self.inner);
        self.with_read_tx_budget(Some(budget), |tx| {
            Box::pin(async move {
                let space = load_space_record(tx, &scope.space_id).await?;
                space.scope.check(&scope)?;
                inner.check_writer_epoch(&scope.space_id, space.active_epoch)?;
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
