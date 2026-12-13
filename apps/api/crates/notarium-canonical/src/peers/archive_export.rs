use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use notarium_core::{
    DomainError,
    auth::{EngineAuthContext, JobDelegation, SpaceKind},
    classes::DocClass,
    error::{PortError, ValidationReason},
    ids::{
        ArtifactId, BackupId, ChatThreadId, ContentDigest, FolderId, JobId, PrincipalId, SpaceId,
        SpaceSeq,
    },
    model::HistoryScope,
    ports::{BackupHold, CallBudget, ContentJobKind, RevocationLease, SpaceContext},
};
use notarium_syntax::unicode::{PortableFilename, lookup_key};
use serde::{Deserialize, Serialize};

use crate::{
    CanonicalStore, ClaimedContentJob,
    codec::{
        MAX_MSGPACK_DECODE_BYTES, cancelled_not_committed, decode_msgpack_bounded,
        doc_class_from_db, encode_msgpack, ordered_id_16,
    },
    domain::common::CommandDeadline,
    runtime::{SqlDriverState, load_space_record},
    sql_exec::BackendConn,
};

use super::{
    ArchiveCleanupCursor, StoredJobPayloadV1,
    archive_import::{ArchiveObject, ArchiveObjectKind},
    authorize_full_space_export, authorize_job_read_on_space, decode_job_payload, job_clock_ms,
    require_active_job_lease_tx, visit_authorized_export_notes_tx,
};

// The compact and paged cuts read the same fields. The change identifies
// the thread revision for the append, not the current thread head.
macro_rules! chat_rows {
    ($bounds:literal) => {
        concat!(
            "SELECT e.thread_id AS thread,e.entry_seq AS seq,e.parent_seq AS parent,e.kind,
                    e.author_id AS author,e.inline_text,e.payload_blake3,
                    r.created_at_sec AS seconds,r.created_at_nsec AS nanos,
                    e.checkpoint_stale AS stale,e.body_format,e.tool_call_id,e.compacts_through,
                    e.ext_space_tainted
               FROM chat_entries e
               LEFT JOIN change_log l ON l.space_id=e.space_id AND l.space_seq=e.created_space_seq
                  AND l.entity_type='thread' AND l.entity_id=e.thread_id
               LEFT JOIN revisions r ON r.space_id=e.space_id AND r.rev_id=l.rev_id
              WHERE e.space_id=$1 ",
            $bounds
        )
    };
}

mod versioned;
pub use versioned::VersionedChatEntries;

const CUT_LIMIT: Duration = Duration::from_millis(50);
const MAX_EXPORT_ITEMS: i64 = 200_000;
const MAX_EXPORT_METADATA_BYTES: usize = 64 * 1024 * 1024;
// Bound the compact recursive SQL worktable even when every folder has maximum depth.
const MAX_COMPACT_FOLDERS: i64 = 1024;
const COUNT_COMPACT_FOLDERS: &str = "SELECT COUNT(*) FROM (
    SELECT 1 FROM folder_heads WHERE space_id=$1 LIMIT $2
) folders";
const MAX_INLINE_BYTES: u64 = 32 * 1024 * 1024;
const EXPORT_TTL_MS: i64 = 7 * 24 * 60 * 60 * 1_000;
const SCHEMA_PATH: &str = ".notarium/fields/schema.yaml";

type ExportManifest = (SpaceSeq, u64, Vec<ExportEntry>, Duration);

struct ExportHold {
    id: BackupId,
    guard: Box<dyn BackupHold>,
}

impl ExportHold {
    async fn acquire(
        store: &CanonicalStore,
        scope: &HistoryScope,
        budget: ExportBudget<'_>,
    ) -> Result<Self, PortError> {
        let id = BackupId::from_bytes(ordered_id_16()?);
        let remaining = budget.limited(budget.call.remaining)?;
        let guard = store
            .export_cas_hold(scope.clone(), &remaining, id.clone())
            .await?;
        Ok(Self { id, guard })
    }
}

#[derive(Clone, Copy)]
struct ExportBudget<'a> {
    call: &'a CallBudget,
    deadline: CommandDeadline,
    max_files: i64,
}

impl<'a> ExportBudget<'a> {
    fn start(call: &'a CallBudget, operation: &'static str) -> Self {
        Self {
            call,
            deadline: CommandDeadline::start(call, operation),
            max_files: MAX_EXPORT_ITEMS,
        }
    }

    fn limited(self, limit: Duration) -> Result<CallBudget, PortError> {
        Ok(CallBudget {
            remaining: self.deadline.remaining(self.call)?.min(limit),
            ..self.call.clone()
        })
    }
}

pub struct ExportCut {
    pub hold_id: BackupId,
    pub scope: HistoryScope,
    pub seq: SpaceSeq,
    pub generation: u64,
    pub entries: Vec<ExportEntry>,
    pub snapshot_elapsed: Duration,
    hold: Box<dyn BackupHold>,
}

impl ExportCut {
    pub async fn release(self) -> Result<(), PortError> {
        self.hold.release().await
    }
}

pub struct ExportEntry {
    pub path: String,
    pub data: ExportData,
}

pub enum ExportData {
    Blob(ContentDigest),
    Chat(ExportChat),
    PagedChat(ExportChatHeader, VersionedChatEntries),
}

#[derive(Serialize)]
pub struct ExportChatHeader {
    // Preserve the v1 JSONL key order when serializing directly to the ZIP.
    pub head: u64,
    pub kind: String,
    pub owner: PrincipalId,
    pub project: Option<FolderId>,
    pub thread: ChatThreadId,
    pub title: String,
    #[serde(skip)]
    taint_mask: u32,
}

impl ExportChatHeader {
    /// Include header-only threads and preserve the more specific thread
    /// mask when a legacy entry carries just the boolean taint marker.
    pub fn page_taint_mask(&self, entries: &[ExportChatEntry]) -> u32 {
        crate::chats::entry_effective_taint_mask(
            self.taint_mask,
            entries.iter().any(|entry| entry.tainted),
        )
    }
}

pub struct ExportChat {
    pub header: ExportChatHeader,
    pub entries: Vec<ExportChatEntry>,
    next_entry_seq: i64,
}

pub struct ExportChatEntry {
    pub seq: u64,
    pub parent: Option<u64>,
    pub kind: String,
    pub author: PrincipalId,
    pub seconds: i64,
    pub nanos: u32,
    pub body: ExportChatBody,
    pub tool_call_id: Option<String>,
    pub compacts_through: Option<u64>,
    body_format: i32,
    tainted: bool,
}

impl ExportChatEntry {
    /// Decode one verified payload with the same format as a live transcript.
    pub fn decode_body(&self, body: String) -> Result<crate::chats::ModelTurn, PortError> {
        crate::chats::decode_turn(self.body_format, &self.kind, body)
    }
}

pub enum ExportChatBody {
    Inline(String),
    Blob(ContentDigest),
    Redacted,
}

/// The immutable descriptor binds the reader's taint to the exported cut.
/// A descriptor missing the mask cannot authorize a download.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct StoredExport {
    pub object: ArchiveObject,
    pub chat_taint_mask: u32,
}

#[derive(Clone, Debug)]
pub struct ExportPublication {
    pub descriptor: StoredExport,
    pub cut: SpaceSeq,
    pub privacy_generation: u64,
    pub files: u64,
}

/// An opened, immutable publication bound to its two credential ceilings.
pub struct CommittedExport {
    descriptor: StoredExport,
    binding: ExportBinding,
    caller: JobDelegation,
    origin: JobDelegation,
    selection: ExportSelection,
}

#[derive(Clone)]
enum ExportSelection {
    WholeSpace,
    Selected(Arc<SelectedNotes>),
}

struct SelectedNotes {
    count: usize,
    encrypted: bool,
    // This reader has one immutable history and privacy generation. Its
    // canonical visibility facts can be reused only at the same Space sequence.
    visible: Mutex<Option<(SpaceSeq, BTreeSet<DocClass>)>>,
}

struct ExportAccess {
    seq: SpaceSeq,
    caller: EngineAuthContext,
    origin: Option<EngineAuthContext>,
    selection: ExportSelection,
}

#[derive(Clone)]
struct ExportBinding {
    id: ArtifactId,
    job: JobId,
    generation: u64,
    expires: i64,
    namespace: ContentDigest,
}

impl CommittedExport {
    pub fn object(&self) -> &ArchiveObject {
        &self.descriptor.object
    }

    pub fn chat_taint_mask(&self) -> u32 {
        self.descriptor.chat_taint_mask
    }

    pub fn expires_at_ms(&self) -> i64 {
        self.binding.expires
    }

    pub fn caller(&self) -> &JobDelegation {
        &self.caller
    }

    pub fn origin(&self) -> &JobDelegation {
        &self.origin
    }
}

/// Issued after the live visibility check and consumed by one handoff.
pub struct ExportChunkPermit {
    binding: ExportBinding,
    installation: notarium_core::ids::InstallationId,
    scope: HistoryScope,
    access: ExportAccess,
    registration: Box<dyn RevocationLease>,
}

enum ChunkState {
    Pending,
    Delivered,
    Closed,
}

struct ChunkDelivery(Arc<Mutex<ChunkState>>);

impl ChunkDelivery {
    fn settle(&self) -> bool {
        let mut state = self.0.lock().unwrap_or_else(|err| err.into_inner());
        if matches!(*state, ChunkState::Delivered) {
            return true;
        }
        *state = ChunkState::Closed;
        false
    }
}

impl Drop for ChunkDelivery {
    fn drop(&mut self) {
        self.settle();
    }
}

pub type ExpiredExport = (ArchiveCleanupCursor, Result<StoredExport, PortError>);

impl CanonicalStore {
    /// Returns a bounded worklist. The committed registry doubles as the
    /// cleanup journal until deletion of the exact sealed generation succeeds.
    pub async fn expired_export_objects(
        &self,
        budget: &CallBudget,
        namespace: ContentDigest,
        after: Option<&ArchiveCleanupCursor>,
    ) -> Result<Vec<ExpiredExport>, PortError> {
        use sqlx::Row;
        let after = after.cloned();
        self.with_read_tx_budget(Some(budget), |tx| {
            Box::pin(async move {
                let now = job_clock_ms(tx).await?;
                let mut cursor = after.unwrap_or_else(|| ArchiveCleanupCursor::start(now));
                // A clock rollback must not expose a live export to retirement.
                let cutoff = cursor.through_ms.min(now);
                let sql = "SELECT expires_at_ms,space_id,artifact_id,object_msgpack FROM archive_artifacts
                    WHERE object_namespace=$2 AND expires_at_ms <= $1
                    AND (expires_at_ms,space_id,artifact_id)>($3,$4,$5)
                    ORDER BY expires_at_ms,space_id,artifact_id LIMIT 16 OFFSET $6";
                macro_rules! get {
                    ($conn:expr) => {{
                        let rows = sqlx::query(sql).bind(cutoff).bind(namespace.as_bytes().as_slice())
                            .bind(cursor.time).bind(&cursor.space).bind(&cursor.artifact).bind(cursor.skipped)
                            .fetch_all(&mut **$conn).await.map_err(sql_error)?;
                        rows.into_iter().map(|row| {
                            let bytes = cursor.advance(sqlx::FromRow::from_row(&row))
                                .and_then(|_| row.try_get::<Vec<u8>, _>(3));
                            (cursor.clone(), bytes)
                        }).collect::<Vec<_>>()
                    }};
                }
                let rows = match tx {
                    BackendConn::Sqlite(conn) => get!(conn),
                    BackendConn::Postgres(conn) => get!(conn),
                };
                // Keep the cursor even for an unreadable row. No descriptor may
                // authorize retirement of an object owned by another registry key.
                Ok(rows.into_iter().map(|(cursor, bytes)| {
                    let descriptor = bytes.map_err(sql_error)
                        .and_then(|bytes| decode_msgpack_bounded(&bytes, MAX_MSGPACK_DECODE_BYTES))
                        .and_then(|export: StoredExport| {
                            let object = &export.object;
                            if object.namespace != namespace
                                || object.scope.space_id.as_str() != cursor.space
                                || object.id.as_str() != cursor.artifact
                                || object.kind != ArchiveObjectKind::Export
                            {
                                return Err(invalid(ValidationReason::InvalidDigest));
                            }
                            Ok(export)
                        });
                    (cursor, descriptor)
                }).collect())
            })
        }).await
    }

    pub async fn forget_expired_export(
        &self,
        budget: &CallBudget,
        descriptor: &StoredExport,
    ) -> Result<(), PortError> {
        let space = descriptor.object.scope.space_id.clone();
        let id = descriptor.object.id.clone();
        let exact = encode_msgpack(descriptor)?;
        let deadline = CommandDeadline::start(budget, "forget_expired_export");
        self.with_standalone_command(space.clone(), Some((budget, deadline)), Ok, move |tx| {
            Box::pin(async move {
                let now = job_clock_ms(tx).await?;
                let sql = "DELETE FROM archive_artifacts WHERE space_id=$1 AND artifact_id=$2
                    AND object_msgpack=$3 AND expires_at_ms <= $4";
                match tx {
                    BackendConn::Sqlite(conn) => sqlx::query(sql)
                        .bind(space.as_str())
                        .bind(id.as_str())
                        .bind(exact)
                        .bind(now)
                        .execute(&mut **conn)
                        .await
                        .map(|_| ()),
                    BackendConn::Postgres(conn) => sqlx::query(sql)
                        .bind(space.as_str())
                        .bind(id.as_str())
                        .bind(exact)
                        .bind(now)
                        .execute(&mut **conn)
                        .await
                        .map(|_| ()),
                }
                .map_err(sql_error)
            })
        })
        .await
    }

    pub async fn capture_archive_export(
        &self,
        ctx: &SpaceContext,
        claim: &ClaimedContentJob,
    ) -> Result<ExportCut, PortError> {
        self.capture_with(ctx, |hold, budget| async move {
            let compact = budget.limited(CUT_LIMIT)?;
            let err = match self.capture_compact(ctx, claim, &compact).await {
                Ok(result) => return Ok((hold, result)),
                Err(err) => err,
            };
            let size_limited = matches!(err, PortError::DeadlineExceeded(_))
                || matches!(&err, PortError::Domain(DomainError::ValidationFailed { diagnostic })
                    if diagnostic.reason == ValidationReason::BudgetExceeded);
            if !size_limited {
                return Err(err);
            }
            budget.deadline.remaining(budget.call)?;
            match &claim.job.kind {
                ContentJobKind::ExportSpace { encrypted } => {
                    versioned::capture(
                        self,
                        ctx,
                        claim,
                        hold,
                        *encrypted,
                        budget,
                        std::future::ready(Ok(())),
                    )
                    .await
                }
                ContentJobKind::Export { .. } if compact.remaining == CUT_LIMIT => {
                    Err(invalid(ValidationReason::BudgetExceeded))
                }
                _ => Err(err),
            }
        })
        .await
    }

    #[cfg(feature = "test-support")]
    pub async fn capture_archive_export_paged(
        &self,
        ctx: &SpaceContext,
        claim: &ClaimedContentJob,
        after_registration: impl std::future::Future<Output = Result<(), PortError>>,
    ) -> Result<ExportCut, PortError> {
        self.capture_archive_export_paged_with_limit(
            ctx,
            claim,
            MAX_EXPORT_ITEMS,
            after_registration,
        )
        .await
    }

    #[cfg(feature = "test-support")]
    pub async fn capture_archive_export_paged_with_limit(
        &self,
        ctx: &SpaceContext,
        claim: &ClaimedContentJob,
        max_files: i64,
        after_registration: impl std::future::Future<Output = Result<(), PortError>>,
    ) -> Result<ExportCut, PortError> {
        if !(1..=MAX_EXPORT_ITEMS).contains(&max_files) {
            return Err(invalid(ValidationReason::InvalidLimit));
        }
        let ContentJobKind::ExportSpace { encrypted } = claim.job.kind else {
            return Err(invalid(ValidationReason::InvalidAuthority));
        };
        self.capture_with(ctx, |hold, mut budget| async move {
            budget.max_files = max_files;
            versioned::capture(
                self,
                ctx,
                claim,
                hold,
                encrypted,
                budget,
                after_registration,
            )
            .await
        })
        .await
    }

    async fn capture_with<
        'a,
        F: Future<Output = Result<(ExportHold, ExportManifest), PortError>>,
    >(
        &self,
        ctx: &'a SpaceContext,
        collect: impl FnOnce(ExportHold, ExportBudget<'a>) -> F,
    ) -> Result<ExportCut, PortError> {
        // The hold, compact attempt, all as-of pages and path validation share
        // one caller deadline. The returned cut outlives that operation.
        let budget = ExportBudget::start(&ctx.budget, "capture_archive_export");
        budget
            .deadline
            .prepare(budget.call, || async {
                let hold = ExportHold::acquire(self, ctx.scope(), budget).await?;
                let (hold, (seq, generation, entries, snapshot_elapsed)) =
                    collect(hold, budget).await?;
                tracing::debug!(
                    snapshot_micros = snapshot_elapsed.as_micros() as u64,
                    files = entries.len(),
                    "captured archive export manifest"
                );
                let order = validated_export_order(
                    &entries,
                    &ctx.budget.cancellation,
                    MAX_EXPORT_METADATA_BYTES,
                )
                .await?;
                let mut entries = entries.into_iter().map(Some).collect::<Vec<_>>();
                let entries = order
                    .into_iter()
                    .map(|index| {
                        entries[index]
                            .take()
                            .expect("every path has a unique position")
                    })
                    .collect();
                Ok(ExportCut {
                    hold_id: hold.id,
                    scope: ctx.scope().clone(),
                    seq,
                    generation,
                    entries,
                    snapshot_elapsed,
                    hold: hold.guard,
                })
            })
            .await
    }

    async fn capture_compact(
        &self,
        ctx: &SpaceContext,
        claim: &ClaimedContentJob,
        budget: &CallBudget,
    ) -> Result<ExportManifest, PortError> {
        let scope = ctx.scope();
        let auth = ctx.auth().clone();
        let claimant = claim.clone();
        let started = Instant::now();
        let scoped = scope.clone();
        let native = match (&self.inner.sql, &claim.job.kind) {
            (
                SqlDriverState::Sqlite { fast_read_pool, .. },
                ContentJobKind::ExportSpace { encrypted },
            ) => {
                let wal = self
                    .inner
                    .wal_coord
                    .get()
                    .ok_or_else(|| invalid(ValidationReason::NotReady))?;
                let encrypted = *encrypted;
                let scoped = scope.clone();
                let auth = auth.clone();
                let claimant = claimant.clone();
                Some(
                    fast_read_pool
                        .with_read_conn(wal, Some(budget), move |tx| {
                            capture_full_sqlite(tx, &scoped, &auth, &claimant, encrypted)
                        })
                        .await?,
                )
            }
            _ => None,
        };
        let (seq, generation, entries) = if let Some(native) = native {
            native
        } else {
            self.with_read_tx_budget(Some(budget), |tx| {
                Box::pin(async move {
                    let space = load_space_record(tx, &scoped.space_id).await?;
                    space.scope.check(&scoped)?;
                    authorize_job_write_for_export(&auth, &space)?;
                    let (job, _, erased, _) = require_active_job_lease_tx(
                        tx,
                        &scoped,
                        &claimant.job.id,
                        &claimant.lease_owner,
                        claimant.job.lease,
                    )
                    .await?;
                    if erased {
                        return Err(DomainError::ResourceNotFound.into());
                    }
                    auth.can_view_job_kind(&space.space, &job.kind)?;
                    let generation = privacy_generation_tx(tx, &scoped.space_id).await?;
                    let entries = match job.kind {
                        ContentJobKind::Export { notes, encrypted } => {
                            selected_note_entries(tx, &space.space, &auth, &notes, encrypted)
                                .await?
                        }
                        ContentJobKind::ExportSpace { encrypted } => {
                            authorize_full_space_export(&auth, &space.space)?;
                            let mut remaining = MAX_EXPORT_METADATA_BYTES;
                            let mut files =
                                note_entries(tx, &scoped, encrypted, &mut remaining).await?;
                            add_chat_entries(tx, &space, &auth, &mut files, &mut remaining).await?;
                            files
                        }
                        _ => return Err(invalid(ValidationReason::InvalidAuthority)),
                    };
                    Ok((space.last_seq, generation, entries))
                })
            })
            .await?
        };
        let snapshot_elapsed = started.elapsed();
        if snapshot_elapsed >= CUT_LIMIT {
            return Err(invalid(ValidationReason::BudgetExceeded));
        }
        Ok((seq, generation, entries, snapshot_elapsed))
    }

    pub async fn check_export_generation(
        &self,
        budget: &CallBudget,
        scope: &HistoryScope,
        expected: u64,
    ) -> Result<(), PortError> {
        let scope = scope.clone();
        self.with_read_tx_budget(Some(budget), |tx| {
            Box::pin(async move {
                let live = load_space_record(tx, &scope.space_id).await?;
                live.scope.check(&scope)?;
                if privacy_generation_tx(tx, &scope.space_id).await? != expected {
                    return Err(DomainError::ResourceNotFound.into());
                }
                Ok(())
            })
        })
        .await
    }

    /// Linearize a bounded, already-read chunk against privacy commits. The
    /// handoff is synchronous and must never do I/O or wait on the recipient.
    pub async fn handoff_export_chunk(
        &self,
        budget: &CallBudget,
        permit: ExportChunkPermit,
        handoff: impl FnOnce() -> Result<(), PortError> + Send + 'static,
    ) -> Result<(), PortError> {
        if &permit.installation != self.installation_id() {
            return Err(DomainError::ResourceNotFound.into());
        }
        let ExportChunkPermit {
            binding,
            scope,
            access,
            registration,
            ..
        } = permit;
        let store = self.clone();
        let deadline = CommandDeadline::start(budget, "handoff_archive_chunk");
        let check = budget.clone();
        let delivery = ChunkDelivery(Arc::new(Mutex::new(ChunkState::Pending)));
        let state = delivery.0.clone();
        let result = self
            .with_standalone_command(
                scope.space_id.clone(),
                Some((budget, deadline)),
                Ok,
                move |tx| {
                    Box::pin(async move {
                        // SQLite BEGIN IMMEDIATE owns the database writer. PostgreSQL
                        // privacy triggers take the exclusive half of this Space lock.
                        if let BackendConn::Postgres(conn) = tx {
                            // A revocation in another Space can hold the global fence.
                            // Bound both waits together and take the Space lock first,
                            // in the same order as privacy writes and settlement.
                            let millis = deadline
                                .remaining(&check)?
                                .as_millis()
                                .clamp(1, i32::MAX as u128);
                            sqlx::query("SELECT set_config('statement_timeout', $1, true)")
                                .bind(format!("{millis}ms"))
                                .execute(&mut **conn)
                                .await
                                .map_err(sql_error)?;
                            sqlx::query(
                                "WITH privacy AS MATERIALIZED (
                                    SELECT pg_advisory_xact_lock_shared(
                                        hashtextextended(current_schema() || ':' || $1, 7311231))
                                 )
                                 SELECT pg_advisory_xact_lock_shared($2) FROM privacy",
                            )
                            .bind(scope.space_id.as_str())
                            .bind(notarium_core::ports::ARCHIVE_REVOCATION_FENCE)
                            .execute(&mut **conn)
                            .await
                            .map_err(sql_error)?;
                            deadline.remaining(&check)?;
                        }
                        let live = load_space_record(tx, &scope.space_id).await?;
                        live.scope.check(&scope)?;
                        if live.last_seq != access.seq {
                            store
                                .authorize_export_selection_tx(
                                    tx,
                                    &live,
                                    &binding.job,
                                    &access.selection,
                                    &access.caller,
                                    access.origin.as_ref(),
                                )
                                .await?;
                        }
                        let expires = check_publication_tx(tx, &scope.space_id, &binding).await?;
                        if tx.is_postgres() {
                            // Cross-node revocation notifications may still be in flight.
                            // Re-read authority while its settlement fence is held.
                            registration.revalidate_archive().await?;
                        }
                        // Serialize the synchronous enqueue with revocation of the
                        // caller's wait. An accepted transfer has its own receipt.
                        let mut state = state.lock().unwrap_or_else(|err| err.into_inner());
                        if matches!(*state, ChunkState::Closed) {
                            return Err(cancelled_not_committed(
                                "handoff_archive_chunk",
                                "download closed before handoff",
                            ));
                        }
                        deadline.remaining(&check)?;
                        registration.check()?;
                        deadline.remaining(&check)?;
                        if tokio::time::Instant::now() >= expires {
                            return Err(DomainError::ResourceNotFound.into());
                        }
                        handoff()?;
                        *state = ChunkState::Delivered;
                        Ok(())
                    })
                },
            )
            .await;
        if delivery.settle() { Ok(()) } else { result }
    }

    /// Ask the authentication owner for the original authority after loading
    /// its immutable binding. Release the descriptor only after both authorities
    /// pass visibility checks in a current canonical snapshot.
    pub async fn open_committed_export(
        &self,
        ctx: SpaceContext,
        id: &ArtifactId,
        refresh_origin: impl AsyncFnOnce(&JobDelegation) -> Result<SpaceContext, PortError>,
    ) -> Result<CommittedExport, PortError> {
        let scope = ctx.scope().clone();
        let auth = ctx.auth().clone();
        let id = id.clone();
        let store = self.clone();
        let pointer = self
            .with_read_tx_budget(Some(&ctx.budget), |tx| {
                Box::pin(async move {
                    let live = load_space_record(tx, &scope.space_id).await?;
                    live.scope.check(&scope)?;
                    authorize_job_read_on_space(&auth, &live.space)?;
                    let caller =
                        JobDelegation::capture(&auth, &scope).ok_or(DomainError::AccessDenied)?;
                    let (descriptor, binding) =
                        store.read_pointer_tx(tx, &scope.space_id, &id).await?;
                    let object = &descriptor.object;
                    if object.installation != *store.installation_id()
                        || object.scope != scope
                        || object.kind != ArchiveObjectKind::Export
                        || object.id != id
                    {
                        return Err(DomainError::ResourceNotFound.into());
                    }
                    check_publication_tx(tx, &scope.space_id, &binding).await?;
                    let (origin, selection) =
                        store.read_export_policy_tx(tx, &scope, &binding).await?;
                    if origin.principal() != caller.principal() || origin.scope() != &scope {
                        return Err(DomainError::ResourceNotFound.into());
                    }
                    Ok(CommittedExport {
                        descriptor,
                        binding,
                        caller,
                        origin,
                        selection,
                    })
                })
            })
            .await?;
        let origin = if pointer.caller != pointer.origin {
            Some(refresh_origin(&pointer.origin).await?)
        } else {
            None
        };
        self.revalidate_committed_export(&ctx, origin.as_ref(), &pointer)
            .await?;
        Ok(pointer)
    }

    /// Consume Control's two current contexts and their shared registration.
    pub async fn authorize_export_chunk(
        &self,
        pointer: &CommittedExport,
        readers: (SpaceContext, Option<SpaceContext>, Box<dyn RevocationLease>),
    ) -> Result<ExportChunkPermit, PortError> {
        let (caller, origin, registration) = readers;
        let access = self
            .revalidate_committed_export(&caller, origin.as_ref(), pointer)
            .await?;
        Ok(ExportChunkPermit {
            binding: pointer.binding.clone(),
            installation: self.installation_id().clone(),
            scope: pointer.object().scope.clone(),
            access,
            registration,
        })
    }

    /// Check both live authorities against the same snapshot of the selection.
    async fn revalidate_committed_export(
        &self,
        ctx: &SpaceContext,
        origin: Option<&SpaceContext>,
        pointer: &CommittedExport,
    ) -> Result<ExportAccess, PortError> {
        let scope = ctx.scope().clone();
        pointer.object().scope.check(&scope)?;
        if pointer.object().installation != *self.installation_id() {
            return Err(DomainError::ResourceNotFound.into());
        }
        let caller = pointer.caller.limit(ctx.auth())?;
        let origin = if pointer.origin != pointer.caller {
            let source = origin.ok_or(DomainError::AccessDenied)?;
            scope.check(source.scope())?;
            Some(pointer.origin.limit(source.auth())?)
        } else {
            None
        };
        let binding = pointer.binding.clone();
        let selection = pointer.selection.clone();
        let store = self.clone();
        self.with_read_tx_budget(Some(&ctx.budget), |tx| {
            Box::pin(async move {
                let live = load_space_record(tx, &scope.space_id).await?;
                live.scope.check(&scope)?;
                check_publication_tx(tx, &scope.space_id, &binding).await?;
                store
                    .authorize_export_selection_tx(
                        tx,
                        &live,
                        &binding.job,
                        &selection,
                        &caller,
                        origin.as_ref(),
                    )
                    .await?;
                Ok(ExportAccess {
                    seq: live.last_seq,
                    caller,
                    origin,
                    selection,
                })
            })
        })
        .await
    }

    async fn read_export_policy_tx(
        &self,
        tx: &mut BackendConn<'_>,
        scope: &HistoryScope,
        binding: &ExportBinding,
    ) -> Result<(JobDelegation, ExportSelection), PortError> {
        const SQL: &str = "SELECT payload_msgpack, artifacts_json FROM content_jobs
            WHERE space_id=$1 AND job_id=$2 AND payload_erased_by_purge=0 AND length(payload_msgpack)<=$3";
        macro_rules! policy {
            ($conn:expr) => {
                sqlx::query_as(SQL)
                    .bind(scope.space_id.as_str())
                    .bind(binding.job.as_str())
                    .bind(super::MAX_JOB_WIRE_BYTES as i64)
                    .fetch_optional(&mut **$conn)
                    .await
            };
        }
        let row: Option<(Vec<u8>, String)> = match tx {
            BackendConn::Sqlite(conn) => policy!(conn),
            BackendConn::Postgres(conn) => policy!(conn),
        }
        .map_err(sql_error)?;
        let (bytes, artifacts) = row.ok_or(DomainError::ResourceNotFound)?;
        #[cfg(feature = "test-support")]
        self.inner
            .export_policy_bytes_read
            .fetch_add(bytes.len() as u64, std::sync::atomic::Ordering::Relaxed);
        let ids: Vec<ArtifactId> =
            serde_json::from_str(&artifacts).map_err(|_| DomainError::ResourceNotFound)?;
        if !ids.contains(&binding.id) {
            return Err(DomainError::ResourceNotFound.into());
        }
        let (kind, origin) = decode_job_payload(&bytes)?;
        let selection = match kind {
            StoredJobPayloadV1::ExportSpace { .. } => ExportSelection::WholeSpace,
            StoredJobPayloadV1::Export { notes, encrypted } => {
                let selected: BTreeSet<_> = notes.iter().map(|note| note.as_str()).collect();
                const OWNERS: &str = "SELECT note_id FROM payload_owners WHERE space_id=$1
                    AND payload_kind='content_job' AND payload_id=$2 LIMIT $3";
                macro_rules! owners {
                    ($conn:expr) => {
                        sqlx::query_scalar(OWNERS)
                            .bind(scope.space_id.as_str())
                            .bind(binding.job.as_str())
                            .bind(selected.len() as i64 + 1)
                            .fetch_all(&mut **$conn)
                            .await
                    };
                }
                let owners: Vec<String> = match tx {
                    BackendConn::Sqlite(conn) => owners!(conn),
                    BackendConn::Postgres(conn) => owners!(conn),
                }
                .map_err(sql_error)?;
                if selected.len() != owners.len()
                    || owners.iter().any(|id| !selected.contains(id.as_str()))
                {
                    return Err(DomainError::ResourceNotFound.into());
                }
                ExportSelection::Selected(Arc::new(SelectedNotes {
                    count: selected.len(),
                    encrypted,
                    visible: Mutex::default(),
                }))
            }
            _ => return Err(DomainError::ResourceNotFound.into()),
        };
        Ok((origin.ok_or(DomainError::ResourceNotFound)?, selection))
    }

    async fn authorize_export_selection_tx(
        &self,
        tx: &mut BackendConn<'_>,
        live: &crate::SpaceRecord,
        job: &JobId,
        selection: &ExportSelection,
        caller: &EngineAuthContext,
        origin: Option<&EngineAuthContext>,
    ) -> Result<(), PortError> {
        let accounts = || std::iter::once(caller).chain(origin);
        let ExportSelection::Selected(notes) = selection else {
            for account in accounts() {
                authorize_full_space_export(account, &live.space)?;
            }
            return Ok(());
        };
        for account in accounts() {
            authorize_job_read_on_space(account, &live.space)?;
            // This ceiling belongs to the job even when every selected head
            // happens to be a plain document.
            if notes.encrypted
                && !account.spaces()[&live.space.id]
                    .read_classes
                    .contains(&DocClass::EncryptedNote)
            {
                return Err(DomainError::ResourceNotFound.into());
            }
        }
        let cached = notes
            .visible
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .filter(|(seq, _)| *seq == live.last_seq)
            .map(|(_, classes)| classes.clone());
        let classes = match cached {
            Some(classes) => classes,
            None => {
                let classes = self
                    .live_selected_classes_tx(tx, live, job, notes.count)
                    .await?;
                let mut visible = notes.visible.lock().unwrap_or_else(|e| e.into_inner());
                if visible
                    .as_ref()
                    .is_none_or(|(seq, _)| *seq <= live.last_seq)
                {
                    *visible = Some((live.last_seq, classes.clone()));
                }
                classes
            }
        };
        for account in accounts() {
            if !account.spaces()[&live.space.id]
                .read_classes
                .is_superset(&classes)
            {
                return Err(DomainError::ResourceNotFound.into());
            }
        }
        Ok(())
    }

    async fn live_selected_classes_tx(
        &self,
        tx: &mut BackendConn<'_>,
        live: &crate::SpaceRecord,
        job: &JobId,
        distinct_notes: usize,
    ) -> Result<BTreeSet<DocClass>, PortError> {
        // Owners are inserted with the immutable job payload. Purge erases the
        // job and revokes its generation in the same transaction as owner removal.
        macro_rules! classes {
            ($conn:expr, $sql:expr) => {
                sqlx::query_as($sql)
                    .bind(live.scope.space_id.as_str())
                    .bind(job.as_str())
                    .bind(crate::domain::common::MAX_FOLDER_DEPTH as i64)
                    .bind(live.root_folder_id.as_str())
                    .fetch_all(&mut **$conn)
                    .await
            };
        }
        let rows: Vec<(String, i64)> = match tx {
            BackendConn::Sqlite(conn) => classes!(conn, SQLITE_SELECTED_CLASSES),
            BackendConn::Postgres(conn) => classes!(conn, PG_SELECTED_CLASSES),
        }
        .map_err(sql_error)?;
        #[cfg(feature = "test-support")]
        self.inner
            .export_selection_reads
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        if rows.iter().map(|(_, count)| *count).sum::<i64>() != distinct_notes as i64 {
            return Err(DomainError::ResourceNotFound.into());
        }
        rows.into_iter()
            .map(|(class, _)| doc_class_from_db(&class))
            .collect()
    }
}

// Resolve only the selected active heads and their active ancestor chains.
// Group by document class in SQL so at most one row per class crosses the port.
macro_rules! selected_classes {
    ($heads:literal, $parent:literal, $root_index:literal) => {
        concat!("WITH RECURSIVE heads AS MATERIALIZED (
    SELECT n.parent_folder_id,n.doc_class FROM payload_owners o ", $heads, "
    WHERE o.space_id=$1 AND o.payload_kind='content_job' AND o.payload_id=$2 AND NOT EXISTS (
        SELECT 1 FROM revision_purge_fences p WHERE p.space_id=o.space_id AND p.note_id=o.note_id)
), ancestry(start_id,folder_id,depth) AS (
    SELECT DISTINCT parent_folder_id,parent_folder_id,0 FROM heads
    UNION ALL SELECT a.start_id,f.parent_folder_id,a.depth+1 FROM ancestry a ", $parent, "
    WHERE a.depth<$3
) SELECT h.doc_class,COUNT(*) FROM heads h
    WHERE h.parent_folder_id IN (SELECT start_id FROM ancestry WHERE folder_id=$4)
      AND EXISTS (SELECT 1 FROM folder_heads f ", $root_index, "
        WHERE f.space_id=$1 AND f.folder_id=$4 AND f.is_root=1 AND f.lifecycle_state='active')
    GROUP BY h.doc_class")
    };
}
// Keep lookups driven by owners and ancestors even before planner statistics
// exist. The composite keys make each bounded PostgreSQL lookup unique.
const SQLITE_SELECTED_CLASSES: &str = selected_classes!(
    "CROSS JOIN note_heads n INDEXED BY idx_note_heads_export_access
        ON n.space_id=o.space_id AND n.note_id=o.note_id AND n.lifecycle_state='active'",
    "CROSS JOIN folder_heads f INDEXED BY idx_folder_heads_export_access
        ON f.space_id=$1 AND f.folder_id=a.folder_id AND f.lifecycle_state='active' AND f.is_root=0",
    "INDEXED BY idx_folder_heads_export_access"
);
const PG_SELECTED_CLASSES: &str = selected_classes!(
    "JOIN LATERAL (SELECT parent_folder_id,doc_class,lifecycle_state FROM note_heads
        WHERE space_id=o.space_id AND note_id=o.note_id LIMIT 1) n ON n.lifecycle_state='active'",
    "JOIN LATERAL (SELECT parent_folder_id,lifecycle_state,is_root FROM folder_heads
        WHERE space_id=$1 AND folder_id=a.folder_id LIMIT 1) f ON f.lifecycle_state='active' AND f.is_root=0",
    ""
);

// The (Space, artifact) key is insert-only. The original open bound the job
// and generation to it. Match its complete expiry index key at handoff to
// avoid the overflow pages of the WITHOUT ROWID table's large object value.
macro_rules! check_publication {
    ($artifact:literal, $job:literal) => {
        concat!(
            "SELECT EXISTS(
        SELECT 1 FROM archive_artifacts a ",
            $artifact,
            " JOIN content_jobs j ",
            $job,
            "
          ON j.space_id=a.space_id
        LEFT JOIN archive_privacy p ON p.space_id=a.space_id
        WHERE a.space_id=$1 AND a.artifact_id=$2 AND j.job_id=$3
          AND COALESCE(p.generation,0)=$4 AND a.expires_at_ms=$5 AND a.expires_at_ms>$6
          AND a.object_namespace=$7 AND j.state='succeeded' AND j.job_kind='export'
          AND j.payload_erased_by_purge=0)"
        )
    };
}
const SQLITE_CHECK_PUBLICATION: &str = check_publication!(
    "INDEXED BY idx_archive_artifacts_expiry",
    "INDEXED BY idx_content_jobs_export_access"
);
const PG_CHECK_PUBLICATION: &str = check_publication!("", "");

async fn check_publication_tx(
    tx: &mut BackendConn<'_>,
    space: &SpaceId,
    binding: &ExportBinding,
) -> Result<tokio::time::Instant, PortError> {
    let sampled_at = tokio::time::Instant::now();
    let now = job_clock_ms(tx).await?;
    macro_rules! check {
        ($conn:expr, $sql:expr) => {
            sqlx::query_scalar($sql)
                .bind(space.as_str())
                .bind(binding.id.as_str())
                .bind(binding.job.as_str())
                .bind(binding.generation as i64)
                .bind(binding.expires)
                .bind(now)
                .bind(binding.namespace.as_bytes().as_slice())
                .fetch_one(&mut **$conn)
                .await
        };
    }
    let current: bool = match tx {
        BackendConn::Sqlite(conn) => check!(conn, SQLITE_CHECK_PUBLICATION),
        BackendConn::Postgres(conn) => check!(conn, PG_CHECK_PUBLICATION),
    }
    .map_err(sql_error)?;
    if !current {
        return Err(DomainError::ResourceNotFound.into());
    }
    Ok(crate::runtime::database_expiry_deadline(
        sampled_at,
        now,
        binding.expires,
    ))
}

fn authorize_job_write_for_export(
    auth: &notarium_core::auth::EngineAuthContext,
    space: &crate::SpaceRecord,
) -> Result<(), PortError> {
    super::authorize_job_write_on_space(auth, &space.space, None)?;
    Ok(())
}

fn capture_full_sqlite(
    tx: &rusqlite::Connection,
    scope: &HistoryScope,
    auth: &notarium_core::auth::EngineAuthContext,
    claim: &ClaimedContentJob,
    encrypted: bool,
) -> Result<(SpaceSeq, u64, Vec<ExportEntry>), PortError> {
    use rusqlite::{OptionalExtension, params};

    let space = crate::sqlite_fast::load_space_record_rusqlite(tx, &scope.space_id)?;
    space.scope.check(scope)?;
    authorize_job_write_for_export(auth, &space)?;
    authorize_full_space_export(auth, &space.space)?;
    let sid = scope.space_id.as_str();
    let payload: Option<Vec<u8>> = tx.query_row(
        "SELECT payload_msgpack FROM content_jobs WHERE space_id=?1 AND job_id=?2 AND job_kind='export'
         AND state='running' AND lease_owner=?3 AND lease_epoch=?4 AND lease_until_ms>?5
         AND claim_space_epoch=?6 AND payload_erased_by_purge=0 AND length(payload_msgpack)<=?7",
        params![sid, claim.job.id.as_str(), &claim.lease_owner, claim.job.lease.get() as i64,
            super::now_unix_ms()?, space.active_epoch.get() as i64, super::MAX_JOB_WIRE_BYTES as i64],
        |row| row.get(0),
    ).optional().map_err(native_error)?;
    let payload = payload.ok_or_else(|| invalid(ValidationReason::InvalidAuthority))?;
    if !matches!(decode_job_payload(&payload)?.0,
        StoredJobPayloadV1::ExportSpace { encrypted: allowed } if allowed == encrypted)
    {
        return Err(invalid(ValidationReason::InvalidAuthority));
    }
    let generation = tx
        .query_row(
            "SELECT generation FROM archive_privacy WHERE space_id=?1",
            [sid],
            |row| row.get(0),
        )
        .optional()
        .map_err(native_error)?
        .unwrap_or(0);
    let folders: i64 = tx
        .query_row(
            COUNT_COMPACT_FOLDERS,
            params![sid, MAX_COMPACT_FOLDERS + 1],
            |row| row.get(0),
        )
        .map_err(native_error)?;
    if folders > MAX_COMPACT_FOLDERS {
        return Err(invalid(ValidationReason::BudgetExceeded));
    }
    let mut notes = tx
        .prepare_cached(SQLITE_SPACE_NOTES)
        .map_err(native_error)?;
    let rows = notes
        .query_map(
            params![
                sid,
                scope.incarnation.as_bytes().as_slice(),
                MAX_EXPORT_ITEMS + 1
            ],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .map_err(native_error)?;
    let mut files = Vec::new();
    let mut remaining = MAX_EXPORT_METADATA_BYTES;
    for row in rows {
        push_note_entry(
            &mut files,
            &mut remaining,
            row.map_err(native_error)?,
            encrypted,
        )?;
    }
    let limit = MAX_EXPORT_ITEMS - files.len() as i64;
    let mut heads = tx.prepare_cached(CHAT_HEADS).map_err(native_error)?;
    let rows = heads
        .query_map(
            params![sid, scope.incarnation.as_bytes().as_slice(), limit + 1],
            |r| {
                Ok((
                    r.get(0)?,
                    r.get(1)?,
                    r.get(2)?,
                    r.get(3)?,
                    r.get(4)?,
                    r.get(5)?,
                    r.get(6)?,
                    r.get(7)?,
                ))
            },
        )
        .map_err(native_error)?;
    let mut chats = BTreeMap::new();
    for row in rows {
        insert_chat_header(
            &space,
            auth,
            limit,
            &mut remaining,
            &mut chats,
            row.map_err(native_error)?,
        )?;
    }
    let mut read = tx.prepare_cached(CHAT_ROWS).map_err(native_error)?;
    let mut rows = read
        .query(params![sid, MAX_EXPORT_ITEMS + 1])
        .map_err(native_error)?;
    let mut counts = (0, 0);
    while let Some(row) = rows.next().map_err(native_error)? {
        let row = (|| -> Result<ChatRow, rusqlite::Error> {
            Ok(ChatRow {
                thread: row.get(0)?,
                seq: row.get(1)?,
                parent: row.get(2)?,
                kind: row.get(3)?,
                author: row.get(4)?,
                inline_text: row.get(5)?,
                payload_blake3: row.get(6)?,
                seconds: row.get(7)?,
                nanos: row.get(8)?,
                stale: row.get(9)?,
                body_format: row.get(10)?,
                tool_call_id: row.get(11)?,
                compacts_through: row.get(12)?,
                ext_space_tainted: row.get(13)?,
            })
        })()
        .map_err(native_error)?;
        insert_chat_row(&mut chats, &mut counts, row, space.space.kind)?;
    }
    append_chats(&mut files, chats);
    Ok((space.last_seq, unsigned(generation)?, files))
}

fn native_error(err: rusqlite::Error) -> PortError {
    crate::sqlite_fast::map_interrupt_or_internal(err, "capture_archive_export")
}

async fn privacy_generation_tx(
    tx: &mut BackendConn<'_>,
    space: &SpaceId,
) -> Result<u64, PortError> {
    const SQL: &str = "SELECT generation FROM archive_privacy WHERE space_id=$1";
    let value: Option<i64> = match tx {
        BackendConn::Sqlite(conn) => {
            sqlx::query_scalar(SQL)
                .bind(space.as_str())
                .fetch_optional(&mut **conn)
                .await
        }
        BackendConn::Postgres(conn) => {
            sqlx::query_scalar(SQL)
                .bind(space.as_str())
                .fetch_optional(&mut **conn)
                .await
        }
    }
    .map_err(sql_error)?;
    u64::try_from(value.unwrap_or(0)).map_err(|_| invalid(ValidationReason::InvalidState))
}

pub(super) async fn insert_export_pointer_tx(
    tx: &mut BackendConn<'_>,
    scope: &HistoryScope,
    job: &JobId,
    now: i64,
    publication: &ExportPublication,
) -> Result<(), PortError> {
    let object = &publication.descriptor.object;
    object.scope.check(scope)?;
    if object.kind != ArchiveObjectKind::Export
        || publication.privacy_generation != privacy_generation_tx(tx, &scope.space_id).await?
    {
        return Err(DomainError::ResourceNotFound.into());
    }
    let encoded = encode_msgpack(&publication.descriptor)?;
    if encoded.len() > MAX_MSGPACK_DECODE_BYTES {
        return Err(invalid(ValidationReason::BudgetExceeded));
    }
    let expires_at = now
        .checked_add(EXPORT_TTL_MS)
        .ok_or_else(|| invalid(ValidationReason::InvalidTimestamp))?;
    const SQL: &str = "INSERT INTO archive_artifacts(space_id, artifact_id, job_id, privacy_generation, expires_at_ms, object_msgpack, object_namespace)
        VALUES($1,$2,$3,$4,$5,$6,$7)";
    match tx {
        BackendConn::Sqlite(conn) => sqlx::query(SQL)
            .bind(scope.space_id.as_str())
            .bind(object.id.as_str())
            .bind(job.as_str())
            .bind(publication.privacy_generation as i64)
            .bind(expires_at)
            .bind(&encoded)
            .bind(object.namespace.as_bytes().as_slice())
            .execute(&mut **conn)
            .await
            .map(|_| ()),
        BackendConn::Postgres(conn) => sqlx::query(SQL)
            .bind(scope.space_id.as_str())
            .bind(object.id.as_str())
            .bind(job.as_str())
            .bind(publication.privacy_generation as i64)
            .bind(expires_at)
            .bind(&encoded)
            .bind(object.namespace.as_bytes().as_slice())
            .execute(&mut **conn)
            .await
            .map(|_| ()),
    }
    .map_err(sql_error)
}

impl CanonicalStore {
    async fn read_pointer_tx(
        &self,
        tx: &mut BackendConn<'_>,
        space: &SpaceId,
        artifact: &ArtifactId,
    ) -> Result<(StoredExport, ExportBinding), PortError> {
        const SQL: &str = "SELECT job_id, privacy_generation, expires_at_ms, object_msgpack
        FROM archive_artifacts WHERE space_id=$1 AND artifact_id=$2 AND length(object_msgpack)<=$3";
        let row: Option<(String, i64, i64, Vec<u8>)> = match tx {
            BackendConn::Sqlite(conn) => {
                sqlx::query_as(SQL)
                    .bind(space.as_str())
                    .bind(artifact.as_str())
                    .bind(MAX_MSGPACK_DECODE_BYTES as i64)
                    .fetch_optional(&mut **conn)
                    .await
            }
            BackendConn::Postgres(conn) => {
                sqlx::query_as(SQL)
                    .bind(space.as_str())
                    .bind(artifact.as_str())
                    .bind(MAX_MSGPACK_DECODE_BYTES as i64)
                    .fetch_optional(&mut **conn)
                    .await
            }
        }
        .map_err(sql_error)?;
        let (job, generation, expires_at_ms, bytes) = row.ok_or(DomainError::ResourceNotFound)?;
        #[cfg(feature = "test-support")]
        self.inner
            .export_descriptor_bytes_read
            .fetch_add(bytes.len() as u64, std::sync::atomic::Ordering::Relaxed);
        let descriptor: StoredExport = decode_msgpack_bounded(&bytes, MAX_MSGPACK_DECODE_BYTES)?;
        let namespace = descriptor.object.namespace;
        Ok((
            descriptor,
            ExportBinding {
                id: artifact.clone(),
                job: JobId::parse(&job)?,
                generation: generation as u64,
                expires: expires_at_ms,
                namespace,
            },
        ))
    }

    #[cfg(feature = "test-support")]
    pub fn export_policy_reads_for_test(&self) -> (u64, u64) {
        use std::sync::atomic::Ordering::Relaxed;
        (
            self.inner.export_policy_bytes_read.load(Relaxed),
            self.inner.export_selection_reads.load(Relaxed),
        )
    }

    #[cfg(feature = "test-support")]
    pub fn export_descriptor_bytes_read_for_test(&self) -> u64 {
        self.inner
            .export_descriptor_bytes_read
            .load(std::sync::atomic::Ordering::Relaxed)
    }
}

async fn selected_note_entries(
    tx: &mut BackendConn<'_>,
    space: &notarium_core::auth::Space,
    auth: &notarium_core::auth::EngineAuthContext,
    notes: &[notarium_core::ids::NoteId],
    encrypted: bool,
) -> Result<Vec<ExportEntry>, PortError> {
    let mut files = Vec::new();
    let mut remaining = MAX_EXPORT_METADATA_BYTES;
    visit_authorized_export_notes_tx(tx, space, auth, notes, |head, folder| {
        if files.len() >= MAX_EXPORT_ITEMS as usize {
            return Err(invalid(ValidationReason::BudgetExceeded));
        }
        if head.doc_class == DocClass::EncryptedNote && !encrypted {
            return Err(invalid(ValidationReason::ClassEgressForbidden));
        }
        let mut path = folder.to_owned();
        if !path.is_empty() {
            path.push('/');
        }
        path.push_str(&head.slug);
        path.push_str(".md");
        charge_path(&mut remaining, &path)?;
        files.push(ExportEntry {
            path,
            data: ExportData::Blob(
                head.content_digest
                    .ok_or_else(|| invalid(ValidationReason::InvalidDigest))?,
            ),
        });
        Ok(())
    })
    .await?;
    Ok(files)
}

async fn note_entries(
    tx: &mut BackendConn<'_>,
    scope: &HistoryScope,
    encrypted: bool,
    remaining: &mut usize,
) -> Result<Vec<ExportEntry>, PortError> {
    use futures_util::TryStreamExt;
    let mut files = Vec::new();
    macro_rules! read {
        ($conn:expr, $query:expr) => {{
            let folders: i64 = sqlx::query_scalar(COUNT_COMPACT_FOLDERS)
                .bind(scope.space_id.as_str())
                .bind(MAX_COMPACT_FOLDERS + 1)
                .fetch_one(&mut **$conn)
                .await
                .map_err(sql_error)?;
            if folders > MAX_COMPACT_FOLDERS {
                return Err(invalid(ValidationReason::BudgetExceeded));
            }
            let mut rows = sqlx::query_as::<_, NoteExportRow>($query)
                .bind(scope.space_id.as_str())
                .bind(scope.incarnation.as_bytes().as_slice())
                .bind(MAX_EXPORT_ITEMS + 1)
                .fetch(&mut **$conn);
            while let Some(row) = rows.try_next().await.map_err(sql_error)? {
                push_note_entry(&mut files, remaining, row, encrypted)?;
            }
        }};
    }
    match tx {
        BackendConn::Sqlite(conn) => read!(conn, SQLITE_SPACE_NOTES),
        BackendConn::Postgres(conn) => read!(conn, PG_SPACE_NOTES),
    }
    Ok(files)
}

// Both cuts seek the one current installation and its immutable revision.
// Decide which note to omit at the cut. A rename changes the head revision
// without changing the digest, and the head can advance again before page one.
// Keep a missing revision visible so it fails digest validation.
macro_rules! schema_carrier {
    () => {
        "SELECT n.note_id AS duplicate_note_id, r.content_blake3 FROM space_field_schemas s
       LEFT JOIN revisions r ON r.space_id=$1 AND r.entity_type='note'
         AND r.entity_key=s.schema_note_id AND r.space_seq=s.created_seq AND r.history_incarnation=$2
       LEFT JOIN note_heads n ON n.space_id=$1 AND n.note_id=s.schema_note_id AND n.head_rev_id=r.rev_id
       WHERE s.space_id=$1 AND s.is_current=1"
    };
}
const SCHEMA_CARRIER: &str = schema_carrier!();

// Drive recursion from each known parent. Reversing this join can scan
// the whole Space at every depth, even after ANALYZE.
macro_rules! space_notes {
    ($children:literal, $note_index:literal) => {
        concat!(
            "WITH RECURSIVE paths(folder_id, name, depth) AS (
      SELECT folder_id, CAST('' AS TEXT), 0 FROM folder_heads
        WHERE space_id=$1 AND is_root=1 AND lifecycle_state='active'
      UNION ALL
      SELECT h.folder_id, p.name || h.slug || '/', p.depth+1
        FROM paths p CROSS JOIN ",
            $children,
            "
        WHERE h.lifecycle_state='active' AND p.depth<256
     ), schema_note AS MATERIALIZED (",
            schema_carrier!(),
            ")
     SELECT p.name || n.slug || '.md', n.doc_class, n.content_blake3
     FROM paths p CROSS JOIN note_heads n ",
            $note_index,
            "
     WHERE n.space_id=$1 AND n.parent_folder_id=p.folder_id AND n.lifecycle_state='active'
       AND NOT EXISTS(SELECT 1 FROM schema_note s WHERE s.duplicate_note_id=n.note_id)
     UNION ALL
     SELECT '.notarium/fields/schema.yaml', 'user-doc', content_blake3 FROM schema_note
     LIMIT $3"
        )
    };
}

const SQLITE_SPACE_NOTES: &str = space_notes!(
    "folder_heads h INDEXED BY idx_folder_heads_parent_lifecycle
     ON h.space_id=$1 AND h.parent_folder_id=p.folder_id",
    "INDEXED BY idx_note_heads_parent_lifecycle"
);
// Keep PostgreSQL's lookup parameterized by both keys before filtering
// active children. The compact cut has already bounded all folder states.
const PG_SPACE_NOTES: &str = space_notes!(
    "LATERAL (SELECT folder_id,slug,lifecycle_state FROM folder_heads
              WHERE space_id=$1 AND parent_folder_id=p.folder_id OFFSET 0) h",
    ""
);

type NoteExportRow = (String, String, Option<Vec<u8>>);

fn push_note_entry(
    files: &mut Vec<ExportEntry>,
    remaining: &mut usize,
    (path, class, bytes): NoteExportRow,
    encrypted: bool,
) -> Result<(), PortError> {
    if files.len() >= MAX_EXPORT_ITEMS as usize {
        return Err(invalid(ValidationReason::BudgetExceeded));
    }
    if doc_class_from_db(&class)? == DocClass::EncryptedNote && !encrypted {
        return Err(invalid(ValidationReason::ClassEgressForbidden));
    }
    charge_path(remaining, &path)?;
    files.push(ExportEntry {
        path,
        data: ExportData::Blob(digest(
            bytes.ok_or_else(|| invalid(ValidationReason::InvalidDigest))?,
        )?),
    });
    Ok(())
}

async fn add_chat_entries(
    tx: &mut BackendConn<'_>,
    space: &crate::SpaceRecord,
    auth: &notarium_core::auth::EngineAuthContext,
    entries: &mut Vec<ExportEntry>,
    remaining: &mut usize,
) -> Result<(), PortError> {
    use futures_util::TryStreamExt;
    let limit = MAX_EXPORT_ITEMS - entries.len() as i64;
    let mut chats = BTreeMap::new();
    macro_rules! read {
        ($conn:expr) => {{
            let mut rows = sqlx::query_as::<_, ChatExportHead>(CHAT_HEADS)
                .bind(space.scope.space_id.as_str())
                .bind(space.scope.incarnation.as_bytes().as_slice())
                .bind(limit + 1)
                .fetch(&mut **$conn);
            while let Some(row) = rows.try_next().await.map_err(sql_error)? {
                insert_chat_header(space, auth, limit, remaining, &mut chats, row)?;
            }
        }};
    }
    match tx {
        BackendConn::Sqlite(conn) => read!(conn),
        BackendConn::Postgres(conn) => read!(conn),
    }
    load_chat_entries(tx, space, &mut chats).await?;
    append_chats(entries, chats);
    Ok(())
}

const CHAT_HEADS: &str = "SELECT thread_id, owner_id, kind,title,project_folder_id,
    CAST(ext_space_tainted_mask AS BIGINT),head_leaf_seq,next_entry_seq FROM chat_threads
    WHERE space_id=$1 AND history_incarnation=$2 ORDER BY thread_id LIMIT $3";
const CHAT_ROWS: &str = chat_rows!("ORDER BY e.thread_id,e.entry_seq LIMIT $2");
type ChatExportHead = (
    String,
    String,
    String,
    String,
    Option<String>,
    i64,
    i64,
    i64,
);

fn insert_chat_header(
    space: &crate::SpaceRecord,
    auth: &notarium_core::auth::EngineAuthContext,
    limit: i64,
    remaining: &mut usize,
    chats: &mut BTreeMap<String, ExportChat>,
    (thread, owner, kind, title, project, tainted, head, next_entry_seq): ChatExportHead,
) -> Result<(), PortError> {
    if chats.len() as i64 >= limit {
        return Err(invalid(ValidationReason::BudgetExceeded));
    }
    charge_metadata(remaining, title.len())?;
    let project = project.as_deref().map(FolderId::parse).transpose()?;
    let owner = PrincipalId::parse(&owner)?;
    let id = ChatThreadId::parse(&thread)?;
    let pending = auth.check_chat_thread_read_mask(
        &space.space,
        &id,
        crate::codec::chat_thread_kind_from_db(&kind)?,
        &owner,
        project.as_ref(),
        crate::chats::decode_chat_taint_mask(tainted),
    )?;
    let taint_mask = pending.bits();
    pending.discard();
    chats.insert(
        thread,
        ExportChat {
            header: ExportChatHeader {
                thread: id,
                owner,
                kind,
                title,
                project,
                head: unsigned(head)?,
                taint_mask,
            },
            entries: Vec::new(),
            next_entry_seq,
        },
    );
    Ok(())
}

fn append_chats(entries: &mut Vec<ExportEntry>, chats: BTreeMap<String, ExportChat>) {
    entries.extend(chats.into_iter().map(|(thread, chat)| ExportEntry {
        path: format!("chats/{thread}.jsonl"),
        data: ExportData::Chat(chat),
    }));
}

async fn load_chat_entries(
    tx: &mut BackendConn<'_>,
    space: &crate::SpaceRecord,
    chats: &mut BTreeMap<String, ExportChat>,
) -> Result<(), PortError> {
    use futures_util::TryStreamExt;
    let mut cargo = (0, 0);
    macro_rules! read_rows {
        ($conn:expr) => {{
            let mut rows = sqlx::query_as::<_, ChatRow>(CHAT_ROWS)
                .bind(space.scope.space_id.as_str())
                .bind(MAX_EXPORT_ITEMS + 1)
                .fetch(&mut **$conn);
            while let Some(row) = rows.try_next().await.map_err(sql_error)? {
                insert_chat_row(chats, &mut cargo, row, space.space.kind)?;
            }
        }};
    }
    match tx {
        BackendConn::Sqlite(conn) => read_rows!(conn),
        BackendConn::Postgres(conn) => read_rows!(conn),
    }
    Ok(())
}

#[derive(sqlx::FromRow)]
struct ChatRow {
    thread: String,
    seq: i64,
    parent: Option<i64>,
    kind: String,
    author: String,
    inline_text: Option<String>,
    payload_blake3: Option<Vec<u8>>,
    seconds: i64,
    nanos: i32,
    stale: i32,
    body_format: i32,
    tool_call_id: Option<String>,
    compacts_through: Option<i64>,
    ext_space_tainted: i32,
}

fn insert_chat_row(
    chats: &mut BTreeMap<String, ExportChat>,
    counts: &mut (i64, u64),
    row: ChatRow,
    space_kind: SpaceKind,
) -> Result<(), PortError> {
    counts.0 += 1;
    counts.1 += row
        .inline_text
        .as_ref()
        .map_or(0, |inline| inline.len() as u64);
    if counts.0 > MAX_EXPORT_ITEMS || counts.1 > MAX_INLINE_BYTES {
        return Err(invalid(ValidationReason::BudgetExceeded));
    }
    let Some(chat) = chats.get_mut(&row.thread) else {
        return Err(invalid(ValidationReason::InvalidState));
    };
    chat.entries.push(chat_entry(row, space_kind)?);
    Ok(())
}

fn chat_entry(row: ChatRow, space_kind: SpaceKind) -> Result<ExportChatEntry, PortError> {
    if row.ext_space_tainted != 0 && space_kind == SpaceKind::Shared {
        return Err(DomainError::CrossSpaceTainted.into());
    }
    let redacted = row.kind == "redacted" || row.stale != 0;
    let body = match (row.inline_text, row.payload_blake3) {
        _ if redacted => ExportChatBody::Redacted,
        (Some(text), None) => ExportChatBody::Inline(text),
        (None, Some(bytes)) => ExportChatBody::Blob(digest(bytes)?),
        _ => return Err(invalid(ValidationReason::InvalidState)),
    };
    Ok(ExportChatEntry {
        seq: unsigned(row.seq)?,
        parent: row.parent.map(unsigned).transpose()?,
        kind: if redacted {
            "redacted".into()
        } else {
            row.kind
        },
        tool_call_id: if redacted { None } else { row.tool_call_id },
        compacts_through: if redacted {
            None
        } else {
            row.compacts_through.map(unsigned).transpose()?
        },
        body_format: row.body_format,
        tainted: row.ext_space_tainted != 0,
        author: PrincipalId::parse(&row.author)?,
        seconds: row.seconds,
        nanos: u32::try_from(row.nanos).map_err(|_| invalid(ValidationReason::InvalidTimestamp))?,
        body,
    })
}

// Charge rendered paths as rows arrive. Even ZIP64 stores the path's byte
// length in a 16-bit field, and a deep prefix repeats for every sibling.
fn charge_path(remaining: &mut usize, path: &str) -> Result<(), PortError> {
    if path.len() > usize::from(u16::MAX) {
        return Err(invalid(ValidationReason::BudgetExceeded));
    }
    charge_metadata(remaining, path.len())
}

fn charge_metadata(remaining: &mut usize, bytes: usize) -> Result<(), PortError> {
    *remaining = remaining
        .checked_sub(bytes)
        .ok_or_else(|| invalid(ValidationReason::BudgetExceeded))?;
    Ok(())
}

async fn validated_export_order(
    entries: &[ExportEntry],
    cancellation: &notarium_core::ports::Cancellation,
    metadata_limit: usize,
) -> Result<Vec<usize>, PortError> {
    if entries.len() > MAX_EXPORT_ITEMS as usize {
        return Err(invalid(ValidationReason::BudgetExceeded));
    }
    // Include synthetic chat and schema paths in the final accounting.
    let mut remaining = metadata_limit;
    let mut normalized = metadata_limit;
    let mut files = BTreeMap::new();
    let mut directories = BTreeMap::new();
    for (index, entry) in entries.iter().enumerate() {
        if index % 64 == 0 {
            tokio::task::yield_now().await;
            if cancellation.is_cancelled() {
                return Err(cancelled_not_committed(
                    "archive_export_paths",
                    "path validation cancelled",
                ));
            }
        }
        charge_path(&mut remaining, &entry.path)?;
        match &entry.data {
            ExportData::Blob(_) => {}
            ExportData::Chat(chat) => charge_metadata(&mut remaining, chat.header.title.len())?,
            ExportData::PagedChat(header, _) => {
                charge_metadata(&mut remaining, header.title.len())?
            }
        }
        for component in entry.path.split('/') {
            PortableFilename::parse(component)?;
        }
        let key = lookup_key(&entry.path);
        // The ZIP length field only stores the original spelling. Folded
        // keys can expand and share a separate in-memory byte budget.
        charge_metadata(&mut normalized, key.len())?;
        if directories.contains_key(&key) {
            return Err(invalid(ValidationReason::ArchivePathConflict));
        }
        // Folding preserves separators but may change byte offsets. Walk the
        // paired prefixes once, stopping at an already validated ancestor.
        for ((raw_end, _), (key_end, _)) in
            entry.path.rmatch_indices('/').zip(key.rmatch_indices('/'))
        {
            let path = &entry.path[..raw_end];
            let prefix = &key[..key_end];
            if let Some(previous) = directories.get(prefix) {
                if *previous != path {
                    return Err(invalid(ValidationReason::ArchivePathConflict));
                }
                break;
            }
            if files.contains_key(prefix) {
                return Err(invalid(ValidationReason::ArchivePathConflict));
            }
            charge_metadata(&mut normalized, prefix.len())?;
            directories.insert(prefix.to_owned(), path);
        }
        if files.insert(key, index).is_some() {
            return Err(invalid(ValidationReason::ArchivePathConflict));
        }
    }
    Ok(files.into_values().collect())
}

fn digest(bytes: Vec<u8>) -> Result<ContentDigest, PortError> {
    Ok(ContentDigest::from_bytes(
        bytes
            .try_into()
            .map_err(|_| invalid(ValidationReason::InvalidDigest))?,
    ))
}

fn unsigned(value: i64) -> Result<u64, PortError> {
    u64::try_from(value).map_err(|_| invalid(ValidationReason::InvalidState))
}

fn sql_error(err: sqlx::Error) -> PortError {
    crate::runtime::pg_read_error("capture_archive_export", err)
}

fn invalid(reason: ValidationReason) -> PortError {
    DomainError::validation(reason).into()
}

#[cfg(test)]
mod tests {
    use super::{
        ChatRow, ExportChatBody, PrincipalId, SQLITE_CHECK_PUBLICATION, SQLITE_SELECTED_CLASSES,
        SQLITE_SPACE_NOTES, SpaceKind, chat_entry,
    };
    use rusqlite::{
        Connection,
        hooks::{AuthAction, AuthContext, Authorization},
        params,
    };

    #[test]
    fn zip_paths_and_chat_titles_share_the_raw_metadata_budget() {
        let mut remaining = 5 + super::MAX_MSGPACK_DECODE_BYTES;
        super::charge_metadata(&mut remaining, super::MAX_MSGPACK_DECODE_BYTES).unwrap();
        super::charge_path(&mut remaining, "é.md").unwrap();
        assert!(super::charge_path(&mut remaining, "a").is_err());
        let mut remaining = super::MAX_EXPORT_METADATA_BYTES;
        super::charge_path(&mut remaining, &"a".repeat(65_535)).unwrap();
        assert!(super::charge_path(&mut remaining, &"a".repeat(65_536)).is_err());
    }

    #[tokio::test]
    async fn folded_export_keys_can_exceed_the_zip_name_field_within_their_budget() {
        use super::{
            ContentDigest, DomainError, ExportData, ExportEntry, PortError, ValidationReason,
        };

        let folder = format!("{}/", "İ".repeat(125));
        let path = format!("{}x.md", folder.repeat(180));
        let key = super::lookup_key(&path);
        assert_eq!(path.len(), 45_184);
        assert_eq!(key.len(), 67_684);
        let bytes = key.len() + key.match_indices('/').map(|(end, _)| end).sum::<usize>();
        assert!(bytes < super::MAX_EXPORT_METADATA_BYTES);
        let entries = [ExportEntry {
            path,
            data: ExportData::Blob(ContentDigest::from_bytes([0; 32])),
        }];
        let cancellation = notarium_core::ports::Cancellation::default();
        assert_eq!(
            super::validated_export_order(&entries, &cancellation, bytes)
                .await
                .unwrap(),
            [0]
        );
        assert!(matches!(
            super::validated_export_order(&entries, &cancellation, bytes - 1).await,
            Err(PortError::Domain(DomainError::ValidationFailed { diagnostic }))
                if diagnostic.reason == ValidationReason::BudgetExceeded
        ));
    }

    #[tokio::test]
    async fn export_path_order_reuses_ancestors_and_preserves_collisions() {
        use super::{
            ContentDigest, DomainError, ExportData, ExportEntry, PortError, ValidationReason,
            validated_export_order,
        };

        let entry = |path: &str| ExportEntry {
            path: path.into(),
            data: ExportData::Blob(ContentDigest::from_bytes([0; 32])),
        };
        let mut paths = vec![
            entry("Common/Shared/z.md"),
            entry("Common/Shared/A.md"),
            entry("Common/Sibling.md"),
            entry("Common/Shared-b.md"),
        ];
        let cancellation = notarium_core::ports::Cancellation::default();
        let limit = super::MAX_EXPORT_METADATA_BYTES;
        assert_eq!(
            validated_export_order(&paths, &cancellation, limit)
                .await
                .unwrap(),
            [3, 1, 0, 2]
        );
        for conflicting in [
            "common/Shared/third.md",
            "Common/Shared",
            "Common/Shared/a.md",
        ] {
            paths.push(entry(conflicting));
            assert!(matches!(
                validated_export_order(&paths, &cancellation, limit).await,
                Err(PortError::Domain(DomainError::ValidationFailed { diagnostic }))
                    if diagnostic.reason == ValidationReason::ArchivePathConflict
            ));
            paths.pop();
        }
        let paths = [entry("Å.md"), entry("å.md-b.md"), entry("A\u{30a}.md/x.md")];
        assert!(
            validated_export_order(&paths, &cancellation, limit)
                .await
                .is_err()
        );
        cancellation.cancel();
        assert!(
            validated_export_order(&paths[..1], &cancellation, limit)
                .await
                .is_err()
        );
    }

    #[test]
    fn archive_chat_uses_transcript_format_and_hides_invalidated_payloads() {
        let row = || ChatRow {
            thread: String::new(),
            seq: 4,
            parent: Some(3),
            kind: "model".into(),
            author: PrincipalId::from_bytes([1; 16]).as_str().to_owned(),
            inline_text: Some(
                r#"{"text":"answer","tool_calls":[{"id":"a","name":"read","arguments":{}}]}"#
                    .into(),
            ),
            payload_blake3: None,
            seconds: 123,
            nanos: 0,
            stale: 0,
            body_format: 1,
            tool_call_id: None,
            compacts_through: None,
            ext_space_tainted: 0,
        };
        let entry = chat_entry(row(), SpaceKind::Personal).unwrap();
        let ExportChatBody::Inline(raw) = &entry.body else {
            panic!("missing inline model message");
        };
        let turn = entry.decode_body(raw.clone()).unwrap();
        assert_eq!(turn.text, "answer");
        assert_eq!(turn.tool_calls[0].id.as_str(), "a");

        let mut stale = row();
        stale.kind = "compaction".into();
        stale.body_format = 0;
        stale.compacts_through = Some(2);
        stale.stale = 1;
        let hidden = chat_entry(stale, SpaceKind::Personal).unwrap();
        assert!(matches!(hidden.body, ExportChatBody::Redacted));
        assert_eq!(hidden.kind, "redacted");
        assert_eq!(hidden.compacts_through, None);

        let mut foreign = row();
        foreign.ext_space_tainted = 1;
        assert!(chat_entry(foreign, SpaceKind::Shared).is_err());
    }

    fn space_with_many_sibling_folders() -> Connection {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch(crate::schema::SQLITE_BASELINE_DDL)
            .unwrap();
        db.execute_batch(
            "INSERT INTO spaces VALUES('space',zeroblob(16),'root','space','space','personal','owner','active',1,0,0,'{}',0,0);
             INSERT INTO folder_heads(space_id,folder_id,is_root,slug,slug_fold,display_name,is_project,lifecycle_state,
                 rev_seq,head_rev_id,created_seq,updated_seq,updated_at_sec,updated_at_nsec)
             VALUES('space','root',1,'','','',0,'active',0,'rev',0,0,0,0);
             WITH RECURSIVE seq(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM seq WHERE i<10000)
             INSERT INTO folder_heads(space_id,folder_id,parent_folder_id,is_root,slug,slug_fold,display_name,is_project,lifecycle_state,
                 rev_seq,head_rev_id,created_seq,updated_seq,updated_at_sec,updated_at_nsec)
             SELECT 'space',printf('f%d',i),'root',0,printf('f%d',i),printf('f%d',i),'',0,'active',0,'rev',0,0,0,0 FROM seq;
             INSERT INTO note_heads(space_id,note_id,parent_folder_id,slug,slug_fold,title,title_fold,doc_class,head_rev_id,
                 content_blake3,byte_size,lifecycle_state,created_seq,updated_seq,created_at_sec,created_at_nsec,updated_at_sec,updated_at_nsec,last_actor_id)
             SELECT 'space',folder_id,folder_id,'n','n','','','user-doc','r',zeroblob(32),1,'active',1,1,0,0,0,0,'actor'
             FROM folder_heads WHERE is_root=0;
             INSERT INTO payload_owners(space_id,note_id,payload_kind,payload_id) VALUES('space','f1','content_job','job');"
        ).unwrap();
        db
    }

    #[test]
    fn schema_cut_seeks_the_installed_revision_in_a_long_history() {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch(crate::schema::SQLITE_BASELINE_DDL)
            .unwrap();
        db.execute_batch(
            "INSERT INTO spaces VALUES('space',zeroblob(16),'root','space','space','personal','owner','active',1,0,0,'{}',0,0);
             INSERT INTO folder_heads(space_id,folder_id,is_root,slug,slug_fold,display_name,is_project,lifecycle_state,
                 rev_seq,head_rev_id,created_seq,updated_seq,updated_at_sec,updated_at_nsec)
             VALUES('space','root',1,'','','',0,'active',0,'rev',0,0,0,0);
             INSERT INTO note_heads(space_id,note_id,parent_folder_id,slug,slug_fold,title,title_fold,doc_class,head_rev_id,
                 content_blake3,byte_size,lifecycle_state,created_seq,updated_seq,created_at_sec,created_at_nsec,updated_at_sec,updated_at_nsec,last_actor_id)
             VALUES('space','carrier','root','s','s','','','user-doc','r4000',zeroblob(32),1,'active',1,4000,0,0,0,0,'actor');
             WITH RECURSIVE seq(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM seq WHERE i<2000)
             INSERT INTO space_field_schemas
             SELECT 'space',printf('s%d',i),'carrier',i=2000,x'00',zeroblob(32),i,i,0,0 FROM seq;
             WITH RECURSIVE seq(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM seq WHERE i<4000)
             INSERT INTO revisions(space_id,history_incarnation,rev_id,entity_type,entity_key,space_seq,visibility_seq,content_blake3,
                 metadata_msgpack,actor_id,created_at_sec,created_at_nsec)
             SELECT 'space',zeroblob(16),printf('r%d',i),'note','carrier',i,i,
                 CASE WHEN i IN (2000,4000) THEN zeroblob(32) ELSE randomblob(32) END,x'00','actor',0,0 FROM seq;"
        ).unwrap();
        let history = &[0_u8; 16][..];
        for analyzed in [false, true] {
            if analyzed {
                db.execute_batch("ANALYZE").unwrap();
            }
            let mut compact = db.prepare(SQLITE_SPACE_NOTES).unwrap();
            let files = compact
                .query_map(params!["space", history, 10_001], |row| {
                    Ok((row.get::<_, String>(0)?, row.get::<_, Vec<u8>>(2)?))
                })
                .unwrap()
                .collect::<Result<Vec<_>, _>>()
                .unwrap();
            assert_eq!(files.len(), 2);
            assert!(files.contains(&(super::SCHEMA_PATH.to_string(), vec![0; 32])));
            assert!(files.contains(&("s.md".to_string(), vec![0; 32])));
            let mut page = db.prepare(super::SCHEMA_CARRIER).unwrap();
            let carrier: (Option<String>, Vec<u8>) = page
                .query_row(params!["space", history], |row| {
                    Ok((row.get(0)?, row.get(1)?))
                })
                .unwrap();
            assert_eq!(carrier, (None, vec![0; 32]));
            for query in [compact, page] {
                let steps = query.get_status(rusqlite::StatementStatus::VmStep);
                assert!(steps < 2_000, "{steps} steps with analyzed={analyzed}");
            }
        }
    }

    #[test]
    fn compact_cut_does_not_rescan_siblings_per_folder() {
        let db = space_with_many_sibling_folders();
        let limit = super::MAX_COMPACT_FOLDERS + 1;
        let folders: i64 = db
            .query_row(
                super::COUNT_COMPACT_FOLDERS,
                params!["space", limit],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(folders, limit);
        for analyzed in [false, true] {
            if analyzed {
                db.execute_batch("ANALYZE").unwrap();
            }
            let mut query = db.prepare(SQLITE_SPACE_NOTES).unwrap();
            let count = query
                .query_map(params!["space", &[0_u8; 16][..], 10_001], |_| Ok(()))
                .unwrap()
                .try_fold(0, |n, row| row.map(|()| n + 1))
                .unwrap();
            assert_eq!(count, 10_000);
            let steps = query.get_status(rusqlite::StatementStatus::VmStep);
            assert!(steps < 2_000_000, "{steps} steps with analyzed={analyzed}");
        }
    }

    #[test]
    fn selected_range_reads_one_class_through_its_own_active_ancestry() {
        let db = space_with_many_sibling_folders();
        let title = format!("b{}aa", "漢".repeat(1_397_971));
        db.execute(
            "UPDATE note_heads SET title=?1,title_fold=?1 WHERE note_id='f1'",
            [&title],
        )
        .unwrap();
        let read = || {
            let mut query = db.prepare(SQLITE_SELECTED_CLASSES).unwrap();
            let rows = query
                .query_map(params!["space", "job", 256, "root"], |row| {
                    Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
                })
                .unwrap()
                .collect::<Result<Vec<_>, _>>()
                .unwrap();
            assert!(query.get_status(rusqlite::StatementStatus::VmStep) < 2_000);
            rows
        };
        for analyzed in [false, true] {
            if analyzed {
                db.execute_batch("ANALYZE").unwrap();
            }
            db.authorizer(Some(|event: AuthContext<'_>| match event.action {
                AuthAction::Read {
                    table_name: "note_heads",
                    column_name: "title" | "title_fold" | "content_blake3",
                }
                | AuthAction::Read {
                    table_name: "folder_heads",
                    column_name: "display_name" | "description",
                }
                | AuthAction::Read {
                    table_name: "content_jobs" | "archive_artifacts",
                    ..
                } => Authorization::Deny,
                _ => Authorization::Allow,
            }))
            .unwrap();
            assert_eq!(read(), vec![("user-doc".into(), 1)]);
            db.authorizer(None::<fn(AuthContext<'_>) -> Authorization>)
                .unwrap();
        }
        db.execute(
            "UPDATE note_heads SET doc_class='agent-memory' WHERE note_id='f1'",
            [],
        )
        .unwrap();
        assert_eq!(read(), vec![("agent-memory".into(), 1)]);
        db.execute(
            "UPDATE folder_heads SET lifecycle_state='trashed' WHERE folder_id='f1'",
            [],
        )
        .unwrap();
        assert!(read().is_empty());
        db.execute(
            "UPDATE note_heads SET parent_folder_id='root' WHERE note_id='f1'",
            [],
        )
        .unwrap();
        assert_eq!(read(), vec![("agent-memory".into(), 1)]);
        db.execute("INSERT INTO revision_purge_fences VALUES('space',zeroblob(16),'f1',2,'active',NULL,0,0)", []).unwrap();
        assert!(read().is_empty());
    }

    #[test]
    fn range_fence_checks_a_large_publication_without_reading_its_descriptor() {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch(crate::schema::SQLITE_BASELINE_DDL)
            .unwrap();
        db.execute_batch(
            "INSERT INTO spaces VALUES('space',zeroblob(16),'root','space','space','personal','owner','active',1,0,0,'{}',0,0);
             INSERT INTO content_jobs(space_id,job_id,job_kind,payload_msgpack,state,lease_epoch,artifacts_json,created_seq,updated_seq)
               VALUES('space','job','export',zeroblob(4000000),'succeeded',1,'[]',1,2);
             INSERT INTO archive_artifacts(space_id,artifact_id,job_id,privacy_generation,expires_at_ms,object_msgpack,object_namespace)
               VALUES('space','artifact','job',0,1000,zeroblob(647498),zeroblob(32));"
        ).unwrap();
        db.authorizer(Some(|event: AuthContext<'_>| match event.action {
            AuthAction::Read {
                table_name: "archive_artifacts",
                column_name: "object_msgpack",
            }
            | AuthAction::Read {
                table_name: "content_jobs",
                column_name: "payload_msgpack",
            } => Authorization::Deny,
            _ => Authorization::Allow,
        }))
        .unwrap();
        let active = |now| {
            db.query_row(
                SQLITE_CHECK_PUBLICATION,
                params!["space", "artifact", "job", 0, 1000, now, [0u8; 32]],
                |row| row.get::<_, bool>(0),
            )
            .unwrap()
        };
        assert!(active(999));
        assert!(!active(1000));
        db.execute("UPDATE content_jobs SET payload_erased_by_purge=1", [])
            .unwrap();
        assert!(!active(999));
    }
}
