//! History-pinned metadata and carrier access for rebuildable projections.

use std::{
    collections::{BTreeMap, HashMap, HashSet},
    time::Duration,
};

use notarium_core::{
    DomainError,
    auth::{Space, SpaceKind, SpaceLifecycle},
    classes::DocClass,
    error::{Diagnostic, PortError, ValidationReason},
    ids::{
        ContentDigest, FolderId, HistoryIncarnation, NoteId, PrincipalId, RevisionId, SpaceId,
        SpaceSeq,
    },
    model::{HistoryScope, Lifecycle},
    ports::{MaintenanceContext, PageLimit, ServicePurpose},
    query::FieldSchema,
    value::Timestamp,
};
use notarium_syntax::ability::FolderName;

use crate::{
    BoxFuture, CanonicalStore,
    codec::{
        FolderRevisionMetadata, NoteRevisionMetadata, RevisionMetadataEnvelope,
        RevisionMetadataPayload, decode_schema_descriptor, decode_timestamp_parts,
        i64_to_space_seq, internal_not_committed,
    },
    domain::common::{CommandDeadline, note_rank_version_digest},
    runtime::{
        SpaceRecord, is_note_purge_fenced_tx, load_space_record, pg_read_error,
        purge_fenced_note_ids_tx, require_command_end_tx,
    },
    sql_exec::BackendConn,
};

/// Both drivers accept numbered SQL parameters. Cast INTEGER columns to BIGINT
/// where the shared row also needs to decode a PostgreSQL integer as i64.
macro_rules! read_rows {
    ($tx:expr, $method:ident, $kind:literal, $ty:ty, $sql:expr $(, $arg:expr)* $(,)?) => {{
        match $tx {
            BackendConn::Sqlite(conn) => sqlx::query_as::<_, $ty>($sql)
                $(.bind($arg))*
                .$method(&mut **conn)
                .await
                .map_err(|err| internal_not_committed(concat!("sqlite_", $kind), err.to_string())),
            BackendConn::Postgres(conn) => sqlx::query_as::<_, $ty>($sql)
                $(.bind($arg))*
                .$method(&mut **conn)
                .await
                .map_err(|err| pg_read_error(concat!("pg_", $kind), err)),
        }
    }};
}

// Both reads share a snapshot and the same ordered keyset. Probe only lengths,
// including one lookahead row, so a large payload never crosses the driver
// boundary merely to discover the next cursor. Always admit the first row.
macro_rules! read_sized_page {
    ($tx:expr, $kind:literal, $ty:ty, $payload:literal, $columns:expr, $keyset:expr,
        $limit:expr, $($arg:expr),+ $(,)?) => {{
        const SEED_PAGE_BYTES: i64 = 4 * 1024 * 1024;
        let sizes = read_rows!(
            $tx,
            fetch_all,
            $kind,
            (i64,),
            concat!("SELECT CAST(COALESCE(octet_length(", $payload, "), 0) AS BIGINT) ", $keyset),
            $($arg,)+
            i64::from($limit.get()) + 1,
        )?;
        let mut bytes = 0;
        let mut count = 0;
        for &(size,) in sizes.iter().take(usize::from($limit.get())) {
            bytes += size;
            if count > 0 && bytes > SEED_PAGE_BYTES {
                break;
            }
            count += 1;
        }
        let rows = if count == 0 {
            Vec::new()
        } else {
            read_rows!(
                $tx,
                fetch_all,
                $kind,
                $ty,
                concat!("SELECT ", $columns, " ", $keyset),
                $($arg,)+
                count as i64,
            )?
        };
        (rows, count < sizes.len())
    }};
}

mod aliases;
mod children;
mod delta;
mod exact;
mod ranks;

pub use aliases::{
    ProjectionAlias, ProjectionAliasCursor, ProjectionFolderAlias, ProjectionNoteAlias,
};
pub use delta::ProjectionDelta;
pub(crate) use exact::structural_overlay_supported;
pub use exact::{ProjectionOverlayNote, ProjectionOverlaySelection};
#[cfg(feature = "test-support")]
pub use ranks::{PROJECTION_RANKS_BATCH_PG_SQL, PROJECTION_RANKS_BATCH_SQLITE_SQL};
pub use ranks::{ProjectionRank, ProjectionRankKey};

const PROJECTION_READ_LIMIT: Duration = Duration::from_millis(240);

#[cfg(feature = "test-support")]
mod metrics {
    use std::{
        sync::atomic::{AtomicBool, AtomicU64, Ordering},
        time::{Duration, Instant},
    };

    /// Canonical read transactions on the measured store, including admission and cleanup.
    #[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
    pub struct ProjectionReadMetricsSnapshot {
        pub transactions: u64,
        pub max_elapsed_ns: u64,
        pub non_successful_reads: u64,
    }

    #[derive(Default)]
    pub(crate) struct ProjectionReadMetrics {
        enabled: AtomicBool,
        count: AtomicU64,
        max_ns: AtomicU64,
        failures: AtomicU64,
    }

    impl ProjectionReadMetrics {
        pub(crate) fn measure(&self, operation: &'static str) -> Option<ReadMeasurement<'_>> {
            self.enabled
                .load(Ordering::Acquire)
                .then(|| ReadMeasurement {
                    metrics: self,
                    started: Instant::now(),
                    operation,
                    error: Some("abandoned"),
                })
        }

        fn record(&self, elapsed: Duration, success: bool) {
            self.count.fetch_add(1, Ordering::Relaxed);
            self.max_ns.fetch_max(
                u64::try_from(elapsed.as_nanos()).unwrap_or(u64::MAX),
                Ordering::Relaxed,
            );
            if !success {
                self.failures.fetch_add(1, Ordering::Relaxed);
            }
        }

        pub(super) fn snapshot(&self) -> ProjectionReadMetricsSnapshot {
            ProjectionReadMetricsSnapshot {
                transactions: self.count.load(Ordering::Relaxed),
                max_elapsed_ns: self.max_ns.load(Ordering::Relaxed),
                non_successful_reads: self.failures.load(Ordering::Relaxed),
            }
        }

        pub(super) fn reset(&self) {
            self.count.store(0, Ordering::Relaxed);
            self.max_ns.store(0, Ordering::Relaxed);
            self.failures.store(0, Ordering::Relaxed);
            self.enabled.store(true, Ordering::Release);
        }
    }

    pub(crate) struct ReadMeasurement<'a> {
        metrics: &'a ProjectionReadMetrics,
        started: Instant,
        operation: &'static str,
        error: Option<&'static str>,
    }

    impl ReadMeasurement<'_> {
        pub(crate) fn complete(&mut self, error: Option<&'static str>) {
            self.error = error;
        }
    }

    impl Drop for ReadMeasurement<'_> {
        fn drop(&mut self) {
            let elapsed = self.started.elapsed();
            self.metrics.record(elapsed, self.error.is_none());
            if let Some(code) = self.error {
                tracing::warn!(
                    read = self.operation,
                    elapsed_ms = elapsed.as_secs_f64() * 1000.0,
                    code,
                    "measured canonical read did not complete successfully"
                );
            }
        }
    }
}

#[cfg(feature = "test-support")]
pub(crate) use metrics::ProjectionReadMetrics;
#[cfg(feature = "test-support")]
pub use metrics::ProjectionReadMetricsSnapshot;

/// A page advances by key, including when some records were filtered.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ProjectionPage<T, K> {
    pub rows: Vec<T>,
    pub next: Option<K>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ProjectionSpaceHeader {
    pub space: Space,
    pub scope: HistoryScope,
    pub root_folder_id: FolderId,
    pub cutoff: SpaceSeq,
    pub schema: Option<ProjectedSchemaSnapshot>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ProjectedSchemaSnapshot {
    pub schema_rev_id: RevisionId,
    pub schema_note_id: NoteId,
    pub descriptor_fingerprint: ContentDigest,
    pub fields: BTreeMap<String, FieldSchema>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ProjectionFolder {
    pub metadata: FolderRevisionMetadata,
    pub revision_id: RevisionId,
    pub visibility_seq: SpaceSeq,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ProjectionNote {
    pub(crate) revision_actor: PrincipalId,
    pub metadata: NoteRevisionMetadata,
    pub revision_id: RevisionId,
    pub visibility_seq: SpaceSeq,
    pub created_at: Timestamp,
    pub updated_at: Timestamp,
    pub rank_version: ContentDigest,
    pub header_diagnostic: Option<Diagnostic>,
    carrier: CarrierWitness,
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct CarrierWitness {
    scope: HistoryScope,
    cutoff: SpaceSeq,
    note_id: NoteId,
    digest: Option<ContentDigest>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ProjectionPurgeFence {
    pub note_id: NoteId,
    pub purge_seq: SpaceSeq,
}

impl CanonicalStore {
    /// Lists the canonical installation's Spaces for projection discovery.
    pub async fn list_spaces(
        &self,
        ctx: &MaintenanceContext,
    ) -> Result<Vec<(Space, HistoryScope, FolderId, SpaceSeq)>, PortError> {
        self.with_projection_read(ctx, |tx| {
            Box::pin(async move {
                const SPACES: &str = "SELECT space_id, history_incarnation, root_folder_id,
                        space_kind, lifecycle_state, last_seq FROM spaces ORDER BY space_id";
                type Row = (String, Vec<u8>, String, String, String, i64);
                let rows = read_rows!(tx, fetch_all, "projection_list_spaces", Row, SPACES)?;
                rows.into_iter()
                    .map(|(id, incarnation, root, kind, lifecycle, seq)| {
                        let id = SpaceId::parse(&id)?;
                        let scope = HistoryScope {
                            space_id: id.clone(),
                            incarnation: HistoryIncarnation::from_bytes(
                                incarnation
                                    .try_into()
                                    .map_err(|_| corrupt("invalid Space incarnation"))?,
                            ),
                        };
                        let kind = match kind.as_str() {
                            "personal" => SpaceKind::Personal,
                            "shared" => SpaceKind::Shared,
                            "instance" => SpaceKind::Instance,
                            _ => return Err(corrupt("invalid Space kind")),
                        };
                        let lifecycle = match lifecycle.as_str() {
                            "active" => SpaceLifecycle::Active,
                            "closing" => SpaceLifecycle::Closing,
                            "archived" => SpaceLifecycle::Archived,
                            _ => return Err(corrupt("invalid Space lifecycle")),
                        };
                        Ok((
                            Space {
                                id,
                                kind,
                                lifecycle,
                            },
                            scope,
                            FolderId::parse(&root)?,
                            i64_to_space_seq(seq)?,
                        ))
                    })
                    .collect()
            })
        })
        .await
    }

    /// Opens metadata on a command-end boundary (or the current head).
    pub async fn read_projection_space_header(
        &self,
        ctx: &MaintenanceContext,
        space_id: &SpaceId,
        cutoff: Option<SpaceSeq>,
    ) -> Result<ProjectionSpaceHeader, PortError> {
        let space_id = space_id.clone();
        self.with_projection_read(ctx, |tx| {
            Box::pin(async move {
                let record = load_space_record(tx, &space_id).await?;
                let cutoff = cutoff.unwrap_or(record.last_seq);
                validate_cut(tx, &record, cutoff).await?;
                let schema = schema_at(tx, &record.scope, cutoff).await?;
                Ok(ProjectionSpaceHeader {
                    space: record.space,
                    scope: record.scope,
                    root_folder_id: record.root_folder_id,
                    cutoff,
                    schema,
                })
            })
        })
        .await
    }

    pub async fn read_projection_folders_page(
        &self,
        ctx: &MaintenanceContext,
        scope: &HistoryScope,
        cutoff: SpaceSeq,
        after: Option<FolderId>,
        limit: PageLimit,
    ) -> Result<ProjectionPage<ProjectionFolder, FolderId>, PortError> {
        let scope = scope.clone();
        self.with_projection_read(ctx, |tx| {
            Box::pin(async move {
                checked_cut(tx, &scope, cutoff).await?;
                let mut records = read_rows!(
                    tx,
                    fetch_all,
                    "projection_folders_page",
                    FolderRow,
                    concat!(
                        "SELECT h.folder_id, r.rev_id, r.visibility_seq, r.metadata_msgpack ",
                        folder_snapshot_sql!(),
                        " h.folder_id > $4 ORDER BY h.folder_id LIMIT $5"
                    ),
                    scope.space_id.as_str(),
                    scope.incarnation.as_bytes().as_slice(),
                    cutoff.get() as i64,
                    after.as_ref().map_or("", FolderId::as_str),
                    usize::from(limit.get()) as i64 + 1,
                )?;
                let more = truncate_page(&mut records, limit);
                let rows = folders_from_rows_batch(tx, &scope, records).await?;
                Ok(ProjectionPage {
                    next: page_next(&rows, more, |row| row.metadata.folder_id.clone()),
                    rows,
                })
            })
        })
        .await
    }

    pub async fn read_projection_notes_page(
        &self,
        ctx: &MaintenanceContext,
        scope: &HistoryScope,
        cutoff: SpaceSeq,
        after: Option<NoteId>,
        limit: PageLimit,
    ) -> Result<ProjectionPage<ProjectionNote, NoteId>, PortError> {
        let scope_for_read = scope.clone();
        let (records, more) = self
            .with_projection_read(ctx, |tx| {
                Box::pin(async move {
                    let scope = scope_for_read;
                    checked_cut(tx, &scope, cutoff).await?;
                    let (records, more) = read_sized_page!(
                        tx,
                        "projection_notes_page",
                        NoteRow,
                        "r.metadata_msgpack",
                        note_snapshot_columns!(),
                        concat!(
                            note_snapshot_from!("h.created_seq"),
                            " h.note_id > $4 ORDER BY h.note_id LIMIT $5"
                        ),
                        limit,
                        scope.space_id.as_str(),
                        scope.incarnation.as_bytes().as_slice(),
                        cutoff.get() as i64,
                        after.as_ref().map_or("", NoteId::as_str),
                    );
                    Ok((records, more))
                })
            })
            .await?;
        let rows = records
            .into_iter()
            .map(|record| note_from_row(scope, cutoff, record))
            .collect::<Result<Vec<_>, _>>()?;
        Ok(ProjectionPage {
            next: page_next(&rows, more, |row| row.metadata.note_id.clone()),
            rows,
        })
    }

    /// Reads a specific note at the same command cut used by seed and delta pages.
    pub async fn read_projection_note(
        &self,
        ctx: &MaintenanceContext,
        scope: &HistoryScope,
        cutoff: SpaceSeq,
        id: &NoteId,
    ) -> Result<Option<ProjectionNote>, PortError> {
        let scope = scope.clone();
        let id = id.clone();
        self.with_projection_read(ctx, |tx| {
            Box::pin(async move {
                checked_cut(tx, &scope, cutoff).await?;
                note_at(tx, &scope, cutoff, &id).await
            })
        })
        .await
    }

    /// Walks a single folder's active ancestor chain at a retained command cut (`O(depth)`).
    /// Returns `Ok(None)` if the folder or any ancestor is absent or not `Lifecycle::Active`.
    pub async fn read_projection_folder_ancestry_at_cut(
        &self,
        ctx: &MaintenanceContext,
        scope: &HistoryScope,
        cutoff: SpaceSeq,
        folder: &FolderId,
    ) -> Result<Option<(Vec<FolderId>, Option<FolderId>)>, PortError> {
        let scope = scope.clone();
        let folder = folder.clone();
        self.with_projection_read(ctx, |tx| {
            Box::pin(async move {
                checked_cut(tx, &scope, cutoff).await?;
                let mut ancestors = Vec::new();
                let mut visited = HashSet::new();
                let mut project = None;
                let mut child_name = FolderName::Ordinary;
                let mut current = Some(folder);
                while let Some(id) = current {
                    if ancestors.len() > crate::domain::common::MAX_FOLDER_DEPTH
                        || !visited.insert(id.clone())
                    {
                        return Err(corrupt("folder ancestry exceeds depth bound or cycles"));
                    }
                    let mut rows =
                        folders_at_batch(tx, &scope, cutoff, std::slice::from_ref(&id)).await?;
                    let Some(row) = rows.remove(&id) else {
                        return Ok(None);
                    };
                    if row.metadata.lifecycle != Lifecycle::Active {
                        return Ok(None);
                    }
                    if row.metadata.is_root && child_name == FolderName::Abilities {
                        project = None;
                    } else if project.is_none() && row.metadata.is_project {
                        project = Some(id.clone());
                    }
                    child_name = FolderName::classify(&row.metadata.slug_fold);
                    ancestors.push(id);
                    current = row.metadata.parent_folder_id;
                }
                Ok(Some((ancestors, project)))
            })
        })
        .await
    }

    /// Lists notes with non-create events in `(after_seq.max(cutoff)..=head]`
    /// relative to a retained command `cutoff`. Used when the bounded live
    /// revision journal has a gap (e.g., after restart or bulk edits).
    pub async fn read_projection_superseded_notes_page(
        &self,
        ctx: &MaintenanceContext,
        scope: &HistoryScope,
        cutoff: SpaceSeq,
        head: SpaceSeq,
        after_seq: SpaceSeq,
        limit: u32,
    ) -> Result<(Vec<NoteId>, Option<SpaceSeq>), PortError> {
        let limit = limit.clamp(1, 4_096);
        let floor = after_seq.max(cutoff);
        if floor >= head {
            return Ok((Vec::new(), None));
        }
        let scope = scope.clone();
        self.with_projection_read(ctx, |tx| {
            Box::pin(async move {
                let space = load_space_record(tx, &scope.space_id).await?;
                space.scope.check(&scope)?;
                validate_cut(tx, &space, cutoff).await?;
                if head > space.last_seq {
                    return Err(stale());
                }
                let rows: Vec<(i64, String)> = read_rows!(
                    tx,
                    fetch_all,
                    "projection_superseded_notes",
                    (i64, String),
                    "SELECT CAST(space_seq AS BIGINT), entity_id
                     FROM change_log
                     WHERE space_id = $1
                       AND history_incarnation = $2
                       AND space_seq > $3
                       AND space_seq <= $4
                       AND entity_type = 'note'
                       AND op_kind <> 'create'
                     ORDER BY space_seq ASC
                     LIMIT $5",
                    scope.space_id.as_str(),
                    scope.incarnation.as_bytes().as_slice(),
                    floor.get() as i64,
                    head.get() as i64,
                    i64::from(limit),
                )?;
                let more = rows.len() == limit as usize;
                let mut last_seq = None;
                let mut ids = Vec::with_capacity(rows.len());
                for (seq, id) in rows {
                    let seq = i64_to_space_seq(seq)?;
                    last_seq = Some(seq);
                    ids.push(NoteId::parse(&id)?);
                }
                let next = more.then_some(last_seq).flatten().filter(|seq| *seq < head);
                Ok((ids, next))
            })
        })
        .await
    }

    /// Reconstruct write-time placement only for notes superseded after
    /// the published cut. No current rows, titles or bodies leave this read.
    pub async fn read_projection_revision_origins(
        &self,
        ctx: &MaintenanceContext,
        scope: &HistoryScope,
        cutoff: SpaceSeq,
        ids: Vec<NoteId>,
    ) -> Result<BTreeMap<RevisionId, (notarium_core::auth::ResourceFacts, Lifecycle)>, PortError>
    {
        use crate::domain::common::{
            FolderAncestryCache, HistoricalFolderCache, combine_lifecycle,
        };
        crate::domain::common::read_placement_batches(&ctx.budget, &ids, |ids, budget| {
            let scope = scope.clone();
            let mut attempt = ctx.clone();
            attempt.budget = budget;
            async move {
                self.with_projection_read(&attempt, |tx| {
                    Box::pin(async move {
                        let space = load_space_record(tx, &scope.space_id).await?;
                        space.scope.check(&scope)?;
                        validate_cut(tx, &space, cutoff).await?;
                        let mut rows = map_notes_at_batch(tx, &scope, cutoff, &ids, |r| {
                            let meta = r.metadata;
                            (
                                r.revision_id,
                                r.visibility_seq,
                                meta.parent_folder_id,
                                meta.doc_class,
                                meta.memory_slot,
                                meta.lifecycle,
                            )
                        })
                        .await?;
                        // Publication can stop between commands in a coalesced writer
                        // batch. Its journal is a superset, not proof of supersession.
                        rows.retain(|_, (_, seq, ..)| *seq != cutoff);
                        if rows.is_empty() {
                            return Ok(BTreeMap::new());
                        }
                        let keys = rows.keys().cloned().collect::<Vec<_>>();
                        let heads = crate::domain::common::load_note_heads_batch_tx(
                            tx,
                            &scope.space_id,
                            &keys,
                        )
                        .await?;
                        rows.retain(|id, (rev, ..)| {
                            heads.get(id).is_none_or(|head| head.head_rev_id != *rev)
                        });
                        let parents = rows
                            .values()
                            .map(|(_, _, parent, ..)| parent.clone())
                            .collect::<Vec<_>>();
                        let mut folders = FolderAncestryCache::default();
                        folders
                            .preload_batch_tx(tx, &scope.space_id, &parents)
                            .await?;
                        let mut history = HistoricalFolderCache::default();
                        let mut origins = BTreeMap::new();
                        for (id, (revision, seq, parent, class, slot, lifecycle)) in rows {
                            let (facts, ancestry) = history
                                .build_resource_facts_at_cut_tx(
                                    tx,
                                    &scope,
                                    &space.space,
                                    seq,
                                    &folders,
                                    &parent,
                                    class,
                                    slot.as_ref(),
                                    Some(id),
                                    false,
                                )
                                .await?;
                            origins.insert(
                                revision,
                                (
                                    facts,
                                    combine_lifecycle(lifecycle, ancestry.folder_lifecycle),
                                ),
                            );
                        }
                        Ok(origins)
                    })
                })
                .await
            }
        })
        .await
    }

    /// Reads only metadata for a bounded set of notes at a retained command cut.
    pub async fn read_projection_note_metadata_batch(
        &self,
        ctx: &MaintenanceContext,
        scope: &HistoryScope,
        cutoff: SpaceSeq,
        ids: Vec<NoteId>,
    ) -> Result<HashMap<NoteId, ProjectionNote>, PortError> {
        if ids.len() > 200 {
            return Err(DomainError::validation(ValidationReason::InvalidLimit).into());
        }
        let scope = scope.clone();
        self.with_projection_read(ctx, |tx| {
            Box::pin(async move {
                checked_cut(tx, &scope, cutoff).await?;
                notes_at_batch(tx, &scope, cutoff, &ids).await
            })
        })
        .await
    }

    /// Opens the canonical carrier admitted with this exact metadata record.
    /// Encrypted notes never admit a digest for carrier I/O.
    pub async fn read_projection_note_carrier(
        &self,
        ctx: &MaintenanceContext,
        scope: &HistoryScope,
        cutoff: SpaceSeq,
        note: &ProjectionNote,
    ) -> Result<Option<String>, PortError> {
        ctx.authority.require(ServicePurpose::Projection)?;
        let witness = &note.carrier;
        scope.check(&witness.scope)?;
        if witness.cutoff != cutoff {
            return Err(DomainError::validation(ValidationReason::InvalidCutoff).into());
        }
        let Some(digest) = witness.digest else {
            return Ok(None);
        };
        let deadline = CommandDeadline::start(&ctx.budget, "read_projection_carrier");
        // A short carrier snapshot can expire during a large rebuild. Reopen
        // the same witness once, including its incarnation and purge checks.
        let bytes = deadline
            .prepare_read(&ctx.budget, || async {
                let mut attempt = ctx.clone();
                attempt.budget.remaining =
                    deadline.remaining(&ctx.budget)?.min(PROJECTION_READ_LIMIT);
                let bytes = self
                    .read_verified_blob_with_budget(scope, digest, Some(&attempt.budget))
                    .await
                    .map_err(|error| match error {
                        PortError::Domain(DomainError::ResourceNotFound) => stale(),
                        other => other,
                    })?;
                let scope = scope.clone();
                let note_id = witness.note_id.clone();
                attempt.budget.remaining = deadline.remaining(&ctx.budget)?;
                self.with_projection_read(&attempt, |tx| {
                    Box::pin(async move {
                        let record = load_space_record(tx, &scope.space_id).await?;
                        record.scope.check(&scope)?;
                        if is_note_purge_fenced_tx(tx, &scope.space_id, note_id.as_str()).await? {
                            return Err(stale());
                        }
                        Ok(())
                    })
                })
                .await?;
                Ok(bytes)
            })
            .await?;
        Ok(Some(
            String::from_utf8(bytes).map_err(|_| corrupt("note carrier is not UTF-8"))?,
        ))
    }

    /// Returns purge identities retained by canonical for derived-data cleanup.
    pub async fn read_projection_purge_fences_page(
        &self,
        ctx: &MaintenanceContext,
        scope: &HistoryScope,
        after: Option<NoteId>,
        limit: PageLimit,
    ) -> Result<ProjectionPage<ProjectionPurgeFence, NoteId>, PortError> {
        let scope = scope.clone();
        self.with_projection_read(ctx, |tx| {
            Box::pin(async move {
                let record = load_space_record(tx, &scope.space_id).await?;
                record.scope.check(&scope)?;
                const PAGE: &str = "SELECT note_id, purge_seq FROM revision_purge_fences
                    WHERE space_id = $1 AND history_incarnation = $2 AND note_id > $3
                    ORDER BY note_id LIMIT $4";
                let mut records = read_rows!(
                    tx,
                    fetch_all,
                    "projection_purge_fences",
                    (String, i64),
                    PAGE,
                    scope.space_id.as_str(),
                    scope.incarnation.as_bytes().as_slice(),
                    after.as_ref().map_or("", NoteId::as_str),
                    usize::from(limit.get()) as i64 + 1,
                )?;
                let more = truncate_page(&mut records, limit);
                let rows = records
                    .into_iter()
                    .map(|(id, seq)| {
                        Ok(ProjectionPurgeFence {
                            note_id: NoteId::parse(&id)?,
                            purge_seq: i64_to_space_seq(seq)?,
                        })
                    })
                    .collect::<Result<Vec<_>, PortError>>()?;
                Ok(ProjectionPage {
                    next: page_next(&rows, more, |row| row.note_id.clone()),
                    rows,
                })
            })
        })
        .await
    }

    pub(crate) async fn with_projection_read<F, T>(
        &self,
        ctx: &MaintenanceContext,
        f: F,
    ) -> Result<T, PortError>
    where
        F: for<'c> FnOnce(&'c mut BackendConn<'_>) -> BoxFuture<'c, Result<T, PortError>>,
    {
        ctx.authority.require(ServicePurpose::Projection)?;
        let mut budget = ctx.budget.clone();
        budget.remaining = budget.remaining.min(PROJECTION_READ_LIMIT);
        self.with_read_tx_budget(Some(&budget), f).await
    }

    #[cfg(feature = "test-support")]
    pub fn reset_projection_read_metrics_for_test(&self) {
        self.inner.projection_read_metrics.reset();
    }

    #[cfg(feature = "test-support")]
    pub fn projection_read_metrics_for_test(&self) -> ProjectionReadMetricsSnapshot {
        self.inner.projection_read_metrics.snapshot()
    }
}

fn corrupt(detail: &'static str) -> PortError {
    internal_not_committed("corrupt_projection_source", detail)
}

fn stale() -> PortError {
    DomainError::validation(ValidationReason::CursorStale).into()
}

fn truncate_page<T>(rows: &mut Vec<T>, limit: PageLimit) -> bool {
    let limit = usize::from(limit.get());
    let more = rows.len() > limit;
    rows.truncate(limit);
    more
}

fn page_next<T, K>(rows: &[T], more: bool, key: impl FnOnce(&T) -> K) -> Option<K> {
    if more { rows.last().map(key) } else { None }
}

async fn validate_cut(
    tx: &mut BackendConn<'_>,
    record: &SpaceRecord,
    cutoff: SpaceSeq,
) -> Result<(), PortError> {
    if cutoff > record.last_seq {
        return Err(DomainError::validation(ValidationReason::InvalidCutoff).into());
    }
    require_command_end_tx(tx, &record.scope, cutoff).await?;
    if crate::changes::has_post_cutoff_purge_of_prior_note_tx(
        tx,
        &record.scope,
        cutoff,
        record.last_seq,
    )
    .await?
    {
        return Err(stale());
    }
    Ok(())
}

async fn checked_cut(
    tx: &mut BackendConn<'_>,
    scope: &HistoryScope,
    cutoff: SpaceSeq,
) -> Result<(), PortError> {
    let record = load_space_record(tx, &scope.space_id).await?;
    record.scope.check(scope)?;
    validate_cut(tx, &record, cutoff).await
}

pub(crate) async fn schema_at(
    tx: &mut BackendConn<'_>,
    scope: &HistoryScope,
    cut: SpaceSeq,
) -> Result<Option<ProjectedSchemaSnapshot>, PortError> {
    const QUERY: &str = "SELECT s.schema_rev_id, s.schema_note_id,
            s.descriptor_fingerprint, s.descriptor_msgpack
        FROM space_field_schemas s
        WHERE s.space_id = $1
          AND s.visibility_seq <= $2
          AND s.visibility_seq > COALESCE(
              (SELECT MAX(c.clear_seq)
               FROM space_schema_clears c
               WHERE c.space_id = $1
                 AND c.history_incarnation = $3
                 AND c.clear_seq <= $2),
              0
          )
        ORDER BY s.visibility_seq DESC, s.schema_rev_id DESC LIMIT 1";
    read_rows!(
        tx,
        fetch_optional,
        "projection_schema_at",
        (String, String, Vec<u8>, Vec<u8>),
        QUERY,
        scope.space_id.as_str(),
        cut.get() as i64,
        scope.incarnation.as_bytes().as_slice(),
    )?
    .map(|(rev, note, fingerprint, descriptor)| {
        let (fields, descriptor_fingerprint) = decode_schema_descriptor(&descriptor, &fingerprint)?;
        Ok(ProjectedSchemaSnapshot {
            schema_rev_id: RevisionId::parse(&rev)?,
            schema_note_id: NoteId::parse(&note)?,
            descriptor_fingerprint,
            fields,
        })
    })
    .transpose()
}

// The correlated probes use canonical's entity/cut indexes. The head maps
// stable key and creation witnesses while the revisions supply content as of
// the cut. Ability publishers can change attachment without a note revision.
macro_rules! note_snapshot_columns {
    () => {
        "h.note_id, h.created_at_sec, CAST(h.created_at_nsec AS BIGINT),
            r.rev_id, r.visibility_seq, r.created_at_sec, CAST(r.created_at_nsec AS BIGINT),
            r.content_blake3, r.metadata_msgpack, r.actor_id"
    };
}

macro_rules! note_snapshot_from {
    ($created_seq:literal) => {
        concat!("FROM note_heads h
         LEFT JOIN revisions r ON r.space_id = h.space_id AND r.rev_id = (
            SELECT x.rev_id FROM revisions x
            WHERE x.space_id = h.space_id AND x.entity_type = 'note'
              AND x.entity_key = h.note_id AND x.visibility_seq <= $3 AND x.history_incarnation = $2
            ORDER BY x.visibility_seq DESC, x.space_seq DESC LIMIT 1
         )
         WHERE h.space_id = $1 AND ", $created_seq, " <= $3 AND NOT EXISTS (
            SELECT 1 FROM revision_purge_fences p
            WHERE p.space_id = h.space_id AND p.note_id = h.note_id
         ) AND ")
    };
}

macro_rules! note_snapshot_sql {
    () => {
        note_snapshot_sql!("h.created_seq")
    };
    ($created_seq:literal) => {
        concat!(
            "SELECT ",
            note_snapshot_columns!(),
            " ",
            note_snapshot_from!($created_seq)
        )
    };
}

macro_rules! folder_snapshot_sql {
    () => {
        "FROM folder_heads h
         LEFT JOIN revisions r ON r.space_id = h.space_id AND r.rev_id = (
            SELECT x.rev_id FROM revisions x
            WHERE x.space_id = h.space_id AND x.entity_type = 'folder'
              AND x.entity_key = h.folder_id AND x.visibility_seq <= $3 AND x.history_incarnation = $2
            ORDER BY x.visibility_seq DESC, x.space_seq DESC LIMIT 1
         )
         WHERE h.space_id = $1 AND h.created_seq <= $3 AND "
    };
}

use folder_snapshot_sql;
use note_snapshot_columns;
use note_snapshot_from;

type NoteRow = (
    String,
    i64,
    i64,
    Option<String>,
    Option<i64>,
    Option<i64>,
    Option<i64>,
    Option<Vec<u8>>,
    Option<Vec<u8>>,
    Option<String>,
);
type FolderRow = (String, Option<String>, Option<i64>, Option<Vec<u8>>);

pub(crate) async fn note_at(
    tx: &mut BackendConn<'_>,
    scope: &HistoryScope,
    cutoff: SpaceSeq,
    id: &NoteId,
) -> Result<Option<ProjectionNote>, PortError> {
    read_rows!(
        tx,
        fetch_optional,
        "projection_note_at",
        NoteRow,
        concat!(note_snapshot_sql!(), " h.note_id = $4"),
        scope.space_id.as_str(),
        scope.incarnation.as_bytes().as_slice(),
        cutoff.get() as i64,
        id.as_str(),
    )?
    .map(|record| note_from_row(scope, cutoff, record))
    .transpose()
}

fn note_from_row(
    scope: &HistoryScope,
    cutoff: SpaceSeq,
    (
        id,
        created_sec,
        created_nsec,
        rev,
        visible,
        updated_sec,
        updated_nsec,
        digest,
        meta,
        actor,
    ): NoteRow,
) -> Result<ProjectionNote, PortError> {
    let (Some(rev), Some(visible), Some(updated_sec), Some(updated_nsec), Some(meta)) =
        (rev, visible, updated_sec, updated_nsec, meta)
    else {
        return Err(stale());
    };
    let revision_id = RevisionId::parse(&rev)?;
    let RevisionMetadataPayload::Note(mut metadata) =
        RevisionMetadataEnvelope::decode(&meta)?.payload
    else {
        return Err(corrupt("expected a note revision"));
    };
    if metadata.note_id.as_str() != id || metadata.lifecycle == Lifecycle::Purged {
        return Err(corrupt("note revision identity does not match its head"));
    }
    let rank_version = note_rank_version_digest(&revision_id, None);
    let (carrier_digest, header_diagnostic) = if metadata.doc_class == DocClass::EncryptedNote {
        metadata.raw_fields = None;
        metadata.evaluated_fields.clear();
        metadata.diagnostics.clear();
        (None, None)
    } else {
        let digest = ContentDigest::from_bytes(
            digest
                .ok_or_else(stale)?
                .try_into()
                .map_err(|_| corrupt("invalid carrier digest"))?,
        );
        if metadata.content_digest != Some(digest) {
            return Err(corrupt("carrier digest does not match revision metadata"));
        }
        let header_diagnostic = metadata
            .raw_fields
            .is_none()
            .then(|| metadata.diagnostics.first().cloned())
            .flatten();
        (Some(digest), header_diagnostic)
    };
    let carrier = CarrierWitness {
        scope: scope.clone(),
        cutoff,
        note_id: metadata.note_id.clone(),
        digest: carrier_digest,
    };
    let updated_at = metadata
        .logical_updated_at
        .unwrap_or(timestamp(updated_sec, updated_nsec)?);
    Ok(ProjectionNote {
        revision_actor: PrincipalId::parse(&actor.ok_or_else(stale)?)?,
        metadata,
        revision_id,
        visibility_seq: i64_to_space_seq(visible)?,
        created_at: timestamp(created_sec, created_nsec)?,
        updated_at,
        rank_version,
        header_diagnostic,
        carrier,
    })
}

fn timestamp(seconds: i64, nanos: i64) -> Result<Timestamp, PortError> {
    let nanos = i32::try_from(nanos).map_err(|_| corrupt("invalid timestamp nanos"))?;
    Ok(decode_timestamp_parts(seconds, nanos)?)
}

pub(crate) async fn notes_at_batch(
    tx: &mut BackendConn<'_>,
    scope: &HistoryScope,
    cutoff: SpaceSeq,
    ids: &[NoteId],
) -> Result<HashMap<NoteId, ProjectionNote>, PortError> {
    map_notes_at_batch(tx, scope, cutoff, ids, std::convert::identity).await
}

/// Validate each snapshot before reducing it, so callers that only need
/// historical facts never accumulate the full encoded or decoded batch.
pub(crate) async fn map_notes_at_batch<T>(
    tx: &mut BackendConn<'_>,
    scope: &HistoryScope,
    cutoff: SpaceSeq,
    ids: &[NoteId],
    mut project: impl FnMut(ProjectionNote) -> T,
) -> Result<HashMap<NoteId, T>, PortError> {
    use futures_util::TryStreamExt;

    let space = scope.space_id.as_str();
    let incarnation = scope.incarnation.as_bytes().as_slice();
    let cut = cutoff.get() as i64;
    let postgres = tx.is_postgres();
    let mut out = HashMap::with_capacity(ids.len());
    for chunk in ids.chunks(200) {
        let mut rows = match &mut *tx {
            BackendConn::Postgres(conn) => {
                let id_strs: Vec<&str> = chunk.iter().map(NoteId::as_str).collect();
                sqlx::query_as::<_, NoteRow>(concat!(note_snapshot_sql!(), " h.note_id = ANY($4)"))
                    .bind(space)
                    .bind(incarnation)
                    .bind(cut)
                    .bind(id_strs)
                    .fetch(&mut **conn)
            }
            BackendConn::Sqlite(conn) => {
                let sql = sqlite_selected_note_sql(chunk.len());
                let mut query = sqlx::query_as::<_, NoteRow>(sqlx::AssertSqlSafe(sql))
                    .bind(space)
                    .bind(incarnation)
                    .bind(cut);
                for id in chunk {
                    query = query.bind(id.as_str());
                }
                query.fetch(&mut **conn)
            }
        };
        while let Some(record) = rows.try_next().await.map_err(|err| {
            if postgres {
                pg_read_error("pg_projection_notes_batch", err)
            } else {
                internal_not_committed("sqlite_projection_notes_batch", err.to_string())
            }
        })? {
            let note = note_from_row(scope, cutoff, record)?;
            out.insert(note.metadata.note_id.clone(), project(note));
        }
    }
    Ok(out)
}

fn sqlite_selected_note_sql(count: usize) -> String {
    // Both operands are integers. Unary + keeps the cutoff check but prevents
    // SQLite from scanning every earlier head instead of seeking the given IDs.
    let mut sql = String::from(note_snapshot_sql!("+h.created_seq"));
    sql.push_str(" h.note_id IN (");
    for i in 0..count {
        if i > 0 {
            sql.push_str(", ");
        }
        use std::fmt::Write;
        let _ = write!(sql, "${}", i + 4);
    }
    sql.push(')');
    sql
}

#[test]
fn sqlite_selected_notes_seek_the_requested_ids() {
    let db = rusqlite::Connection::open_in_memory().unwrap();
    db.execute_batch(crate::schema::SQLITE_BASELINE_DDL)
        .unwrap();
    let sql = format!("EXPLAIN QUERY PLAN {}", sqlite_selected_note_sql(50));
    let mut statement = db.prepare(&sql).unwrap();
    let mut rows = statement.raw_query();
    let mut plan = Vec::new();
    while let Some(row) = rows.next().unwrap() {
        plan.push(row.get::<_, String>(3).unwrap());
    }
    assert!(
        plan.iter()
            .any(|step| step.contains("SEARCH h ") && step.contains("(space_id=? AND note_id=?)")),
        "{plan:?}"
    );
}

pub(super) async fn folders_at_batch(
    tx: &mut BackendConn<'_>,
    scope: &HistoryScope,
    cutoff: SpaceSeq,
    ids: &[FolderId],
) -> Result<HashMap<FolderId, ProjectionFolder>, PortError> {
    if ids.is_empty() {
        return Ok(HashMap::new());
    }
    let space = scope.space_id.as_str();
    let incarnation = scope.incarnation.as_bytes().as_slice();
    let cut = cutoff.get() as i64;
    let records: Vec<FolderRow> = match tx {
        BackendConn::Postgres(conn) => {
            let id_strs: Vec<&str> = ids.iter().map(FolderId::as_str).collect();
            sqlx::query_as::<_, FolderRow>(concat!(
                "SELECT h.folder_id, r.rev_id, r.visibility_seq, r.metadata_msgpack ",
                folder_snapshot_sql!(),
                " h.folder_id = ANY($4)"
            ))
            .bind(space)
            .bind(incarnation)
            .bind(cut)
            .bind(&id_strs)
            .fetch_all(&mut **conn)
            .await
            .map_err(|err| pg_read_error("pg_projection_folders_batch", err))?
        }
        BackendConn::Sqlite(conn) => {
            let mut acc = Vec::with_capacity(ids.len());
            for chunk in ids.chunks(200) {
                let mut sql = String::from(concat!(
                    "SELECT h.folder_id, r.rev_id, r.visibility_seq, r.metadata_msgpack ",
                    folder_snapshot_sql!(),
                    " h.folder_id IN ("
                ));
                for i in 0..chunk.len() {
                    if i > 0 {
                        sql.push_str(", ");
                    }
                    use std::fmt::Write;
                    let _ = write!(sql, "${}", i + 4);
                }
                sql.push(')');
                let mut query = sqlx::query_as::<_, FolderRow>(sqlx::AssertSqlSafe(sql))
                    .bind(space)
                    .bind(incarnation)
                    .bind(cut);
                for id in chunk {
                    query = query.bind(id.as_str());
                }
                let part = query.fetch_all(&mut **conn).await.map_err(|err| {
                    internal_not_committed("sqlite_projection_folders_batch", err.to_string())
                })?;
                acc.extend(part);
            }
            acc
        }
    };
    let rows = folders_from_rows_batch(tx, scope, records).await?;
    let mut out = HashMap::with_capacity(rows.len());
    for folder in rows {
        out.insert(folder.metadata.folder_id.clone(), folder);
    }
    Ok(out)
}

async fn folders_from_rows_batch(
    tx: &mut BackendConn<'_>,
    scope: &HistoryScope,
    records: Vec<FolderRow>,
) -> Result<Vec<ProjectionFolder>, PortError> {
    let mut folders = Vec::with_capacity(records.len());
    let mut cover_notes = HashSet::new();
    for (id, rev, visible, meta) in records {
        let (Some(rev), Some(visible), Some(meta)) = (rev, visible, meta) else {
            return Err(stale());
        };
        let RevisionMetadataPayload::Folder(metadata) =
            RevisionMetadataEnvelope::decode(&meta)?.payload
        else {
            return Err(corrupt("expected a folder revision"));
        };
        if metadata.folder_id.as_str() != id {
            return Err(corrupt("folder revision identity does not match its head"));
        }
        if let Some(cover) = &metadata.cover_note_id {
            cover_notes.insert(cover.clone());
        }
        folders.push(ProjectionFolder {
            metadata,
            revision_id: RevisionId::parse(&rev)?,
            visibility_seq: i64_to_space_seq(visible)?,
        });
    }
    if !cover_notes.is_empty() {
        let cover_vec: Vec<NoteId> = cover_notes.into_iter().collect();
        let fenced = purge_fenced_note_ids_tx(tx, &scope.space_id, &cover_vec).await?;
        for folder in &mut folders {
            if folder
                .metadata
                .cover_note_id
                .as_ref()
                .is_some_and(|cover| fenced.contains(cover))
            {
                folder.metadata.cover_note_id = None;
            }
        }
    }
    Ok(folders)
}
