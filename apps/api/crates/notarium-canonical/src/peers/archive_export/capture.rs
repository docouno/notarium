use std::{
    collections::BTreeMap,
    time::{Duration, Instant},
};

use futures_util::TryStreamExt;
use notarium_core::{
    DomainError,
    auth::{EngineAuthContext, SpaceKind},
    classes::DocClass,
    error::{PortError, ValidationReason},
    ids::{BackupId, ChatThreadId, ContentDigest, FolderId, PrincipalId, SpaceSeq},
    model::HistoryScope,
    ports::{BackupHold, CallBudget, ContentJobKind, SpaceContext},
};
use notarium_syntax::unicode::{PortableFilename, lookup_key};
use serde::Serialize;

use crate::{
    CanonicalStore, ClaimedContentJob,
    codec::{cancelled_not_committed, doc_class_from_db},
    runtime::load_space_record,
    sql_exec::{BackendConn, on_backend, on_backend_sql},
};

use super::{
    CUT_LIMIT, ExportBudget, ExportHold, ExportManifest, MAX_EXPORT_ITEMS,
    MAX_EXPORT_METADATA_BYTES, authorize_job_write_for_export, digest, invalid,
    privacy_generation_tx, sql_error, unsigned, versioned,
};
use crate::peers::{
    authorize_full_space_export, require_active_job_lease_tx, visit_authorized_export_notes_tx,
};

// Bound the compact recursive SQL worktable even when every folder has maximum depth.
const MAX_COMPACT_FOLDERS: i64 = 1024;
const COUNT_COMPACT_FOLDERS: &str = "SELECT COUNT(*) FROM (
    SELECT 1 FROM folder_heads WHERE space_id=$1 LIMIT $2
) folders";
const MAX_INLINE_BYTES: u64 = 32 * 1024 * 1024;

// The compact and paged cuts read the same fields. The change identifies
// the thread revision for the append, not the current thread head.
macro_rules! chat_rows_select {
    ($from:literal, $where_and_tail:literal) => {
        concat!(
            "SELECT e.thread_id AS thread,e.entry_seq AS seq,e.parent_seq AS parent,e.kind,
                    e.author_id AS author,e.inline_text,e.payload_blake3,
                    r.created_at_sec AS seconds,r.created_at_nsec AS nanos,
                    e.checkpoint_stale AS stale,e.body_format,e.tool_call_id,e.compacts_through,
                    e.ext_space_tainted
               FROM chat_entries e ",
            $from,
            " LEFT JOIN change_log l ON l.space_id=e.space_id AND l.space_seq=e.created_space_seq
                  AND l.entity_type='thread' AND l.entity_id=e.thread_id
               LEFT JOIN revisions r ON r.space_id=e.space_id AND r.rev_id=l.rev_id
              WHERE e.space_id=$1 ",
            $where_and_tail
        )
    };
}
pub(super) use chat_rows_select;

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
    PagedChat(ExportChatHeader, versioned::VersionedChatEntries),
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
    /// Thread-level taint mask captured at the export cut.
    pub fn taint_mask(&self) -> u32 {
        self.taint_mask
    }
}

pub struct ExportChat {
    pub header: ExportChatHeader,
    pub entries: Vec<ExportChatEntry>,
    pub(super) next_entry_seq: i64,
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

impl CanonicalStore {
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
        let scoped = ctx.scope().clone();
        let auth = ctx.auth().clone();
        let claimant = claim.clone();
        let started = Instant::now();
        let (seq, generation, entries) = self
            .with_read_tx_budget(Some(budget), |tx| {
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
            .await?;
        let snapshot_elapsed = started.elapsed();
        if snapshot_elapsed >= CUT_LIMIT {
            return Err(invalid(ValidationReason::BudgetExceeded));
        }
        Ok((seq, generation, entries, snapshot_elapsed))
    }
}

async fn selected_note_entries(
    tx: &mut BackendConn<'_>,
    space: &notarium_core::auth::Space,
    auth: &EngineAuthContext,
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
    let mut files = Vec::new();
    on_backend_sql!(
        tx,
        sqlite: SQLITE_SPACE_NOTES,
        postgres: PG_SPACE_NOTES,
        |conn, query| {
            let folders: i64 = sqlx::query_scalar(COUNT_COMPACT_FOLDERS)
                .bind(scope.space_id.as_str())
                .bind(MAX_COMPACT_FOLDERS + 1)
                .fetch_one(&mut **conn)
                .await
                .map_err(sql_error)?;
            if folders > MAX_COMPACT_FOLDERS {
                return Err(invalid(ValidationReason::BudgetExceeded));
            }
            let mut rows = sqlx::query_as::<_, NoteExportRow>(query)
                .bind(scope.space_id.as_str())
                .bind(scope.incarnation.as_bytes().as_slice())
                .bind(MAX_EXPORT_ITEMS + 1)
                .fetch(&mut **conn);
            while let Some(row) = rows.try_next().await.map_err(sql_error)? {
                push_note_entry(&mut files, remaining, row, encrypted)?;
            }
        }
    );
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
pub(super) const SCHEMA_CARRIER: &str = schema_carrier!();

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

// ExportSpace exports threads visible to the authenticated human principal:
// shared SpaceGroup threads and threads owned by the caller. Other members'
// private threads and Keeper logs owned by another principal are excluded
// before charging item or metadata budgets.
const CHAT_HEADS: &str = "SELECT thread_id, owner_id, kind, title, project_folder_id,
    CAST(ext_space_tainted_mask AS BIGINT), head_leaf_seq, next_entry_seq
    FROM chat_threads
    WHERE space_id=$1 AND history_incarnation=$2
      AND (kind = 'space_group' OR owner_id = $3)
    ORDER BY thread_id LIMIT $4";
const CHAT_ROWS: &str = chat_rows_select!(
    "JOIN chat_threads t ON t.space_id=e.space_id AND t.thread_id=e.thread_id",
    "AND t.history_incarnation=$2 AND (t.kind = 'space_group' OR t.owner_id = $3)
     ORDER BY e.thread_id, e.entry_seq LIMIT $4"
);

pub(super) type ChatExportHead = (
    String,
    String,
    String,
    String,
    Option<String>,
    i64,
    i64,
    i64,
);

async fn add_chat_entries(
    tx: &mut BackendConn<'_>,
    space: &crate::SpaceRecord,
    auth: &EngineAuthContext,
    entries: &mut Vec<ExportEntry>,
    remaining: &mut usize,
) -> Result<(), PortError> {
    let limit = MAX_EXPORT_ITEMS - entries.len() as i64;
    let caller = auth.principal().as_str();
    let mut chats = BTreeMap::new();
    on_backend!(tx, |conn| {
        let mut rows = sqlx::query_as::<_, ChatExportHead>(CHAT_HEADS)
            .bind(space.scope.space_id.as_str())
            .bind(space.scope.incarnation.as_bytes().as_slice())
            .bind(caller)
            .bind(limit + 1)
            .fetch(&mut **conn);
        while let Some(row) = rows.try_next().await.map_err(sql_error)? {
            insert_chat_header(space, auth, limit, remaining, &mut chats, row)?;
        }
    });
    load_chat_entries(tx, space, caller, &mut chats).await?;
    entries.extend(chats.into_iter().map(|(thread, chat)| ExportEntry {
        path: format!("chats/{thread}.jsonl"),
        data: ExportData::Chat(chat),
    }));
    Ok(())
}

pub(super) fn insert_chat_header(
    space: &crate::SpaceRecord,
    auth: &EngineAuthContext,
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

async fn load_chat_entries(
    tx: &mut BackendConn<'_>,
    space: &crate::SpaceRecord,
    caller: &str,
    chats: &mut BTreeMap<String, ExportChat>,
) -> Result<(), PortError> {
    let mut cargo = (0, 0);
    on_backend!(tx, |conn| {
        let mut rows = sqlx::query_as::<_, ChatRow>(CHAT_ROWS)
            .bind(space.scope.space_id.as_str())
            .bind(space.scope.incarnation.as_bytes().as_slice())
            .bind(caller)
            .bind(MAX_EXPORT_ITEMS + 1)
            .fetch(&mut **conn);
        while let Some(row) = rows.try_next().await.map_err(sql_error)? {
            insert_chat_row(chats, &mut cargo, row, space.space.kind)?;
        }
    });
    Ok(())
}

#[derive(sqlx::FromRow)]
pub(super) struct ChatRow {
    pub(super) thread: String,
    pub(super) seq: i64,
    pub(super) parent: Option<i64>,
    pub(super) kind: String,
    pub(super) author: String,
    pub(super) inline_text: Option<String>,
    pub(super) payload_blake3: Option<Vec<u8>>,
    pub(super) seconds: i64,
    pub(super) nanos: i32,
    pub(super) stale: i32,
    pub(super) body_format: i32,
    pub(super) tool_call_id: Option<String>,
    pub(super) compacts_through: Option<i64>,
    pub(super) ext_space_tainted: i32,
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

pub(super) fn chat_entry(
    row: ChatRow,
    space_kind: SpaceKind,
) -> Result<ExportChatEntry, PortError> {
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
        author: PrincipalId::parse(&row.author)?,
        seconds: row.seconds,
        nanos: u32::try_from(row.nanos).map_err(|_| invalid(ValidationReason::InvalidTimestamp))?,
        body,
    })
}

// Charge rendered paths as rows arrive. Even ZIP64 stores the path's byte
// length in a 16-bit field, and a deep prefix repeats for every sibling.
pub(super) fn charge_path(remaining: &mut usize, path: &str) -> Result<(), PortError> {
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

#[cfg(test)]
pub(super) mod tests {
    use super::{
        COUNT_COMPACT_FOLDERS, ChatRow, ExportChatBody, MAX_COMPACT_FOLDERS,
        MAX_EXPORT_METADATA_BYTES, PrincipalId, SCHEMA_CARRIER, SQLITE_SPACE_NOTES, SpaceKind,
        charge_metadata, charge_path, chat_entry, lookup_key, validated_export_order,
    };
    use crate::codec::MAX_MSGPACK_DECODE_BYTES;
    use notarium_core::{
        DomainError,
        error::{PortError, ValidationReason},
        ids::ContentDigest,
    };
    use rusqlite::{Connection, params};

    #[test]
    fn zip_paths_and_chat_titles_share_the_raw_metadata_budget() {
        let mut remaining = 5 + MAX_MSGPACK_DECODE_BYTES;
        charge_metadata(&mut remaining, MAX_MSGPACK_DECODE_BYTES).unwrap();
        charge_path(&mut remaining, "é.md").unwrap();
        assert!(charge_path(&mut remaining, "a").is_err());
        let mut remaining = MAX_EXPORT_METADATA_BYTES;
        charge_path(&mut remaining, &"a".repeat(65_535)).unwrap();
        assert!(charge_path(&mut remaining, &"a".repeat(65_536)).is_err());
    }

    #[tokio::test]
    async fn folded_export_keys_can_exceed_the_zip_name_field_within_their_budget() {
        use super::{ExportData, ExportEntry};

        let folder = format!("{}/", "İ".repeat(125));
        let path = format!("{}x.md", folder.repeat(180));
        let key = lookup_key(&path);
        assert_eq!(path.len(), 45_184);
        assert_eq!(key.len(), 67_684);
        let bytes = key.len() + key.match_indices('/').map(|(end, _)| end).sum::<usize>();
        assert!(bytes < MAX_EXPORT_METADATA_BYTES);
        let entries = [ExportEntry {
            path,
            data: ExportData::Blob(ContentDigest::from_bytes([0; 32])),
        }];
        let cancellation = notarium_core::ports::Cancellation::default();
        assert_eq!(
            validated_export_order(&entries, &cancellation, bytes)
                .await
                .unwrap(),
            [0]
        );
        assert!(matches!(
            validated_export_order(&entries, &cancellation, bytes - 1).await,
            Err(PortError::Domain(DomainError::ValidationFailed { diagnostic }))
                if diagnostic.reason == ValidationReason::BudgetExceeded
        ));
    }

    #[tokio::test]
    async fn export_path_order_reuses_ancestors_and_preserves_collisions() {
        use super::{ExportData, ExportEntry};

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
        let limit = MAX_EXPORT_METADATA_BYTES;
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
        let row = || {
            ChatRow {
            thread: String::new(),
            seq: 4,
            parent: Some(3),
            kind: "model".into(),
            author: PrincipalId::from_bytes([1; 16]).as_str().to_owned(),
            inline_text: Some(
                r#"{"text":"answer","interruption":null,"tool_calls":[{"id":"cmd_01010101010101010101010101010101","name":"read","arguments":{}}]}"#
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
        }
        };
        let entry = chat_entry(row(), SpaceKind::Personal).unwrap();
        let ExportChatBody::Inline(raw) = &entry.body else {
            panic!("missing inline model message");
        };
        let turn = entry.decode_body(raw.clone()).unwrap();
        assert_eq!(turn.text, "answer");
        assert_eq!(
            turn.tool_calls[0].id.as_str(),
            "cmd_01010101010101010101010101010101"
        );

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

    pub(in super::super) fn space_with_many_sibling_folders() -> Connection {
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
            assert!(files.contains(&(super::super::SCHEMA_PATH.to_string(), vec![0; 32])));
            assert!(files.contains(&("s.md".to_string(), vec![0; 32])));
            let mut page = db.prepare(SCHEMA_CARRIER).unwrap();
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
        let limit = MAX_COMPACT_FOLDERS + 1;
        let folders: i64 = db
            .query_row(COUNT_COMPACT_FOLDERS, params!["space", limit], |row| {
                row.get(0)
            })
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
}
