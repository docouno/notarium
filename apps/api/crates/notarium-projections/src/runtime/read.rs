mod retention;
mod vocabulary;

use std::{
    collections::{BTreeMap, BTreeSet},
    num::NonZeroUsize,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use croaring::{Bitmap, Portable};
use notarium_canonical::{
    LiveNoteStatus, LiveReadPermit, LiveSpaceHandle,
    codec::{cancelled_not_committed, csprng_16, deadline_not_committed, encode_msgpack},
    domain::common::MAX_FOLDER_DEPTH,
    projection_read::ProjectionOverlaySelection,
};
use notarium_core::{
    DomainError, DomainResult,
    auth::{AuthenticatedCredential, PrincipalKind, ResourceFacts, SpaceLifecycle},
    classes::{ClassEgressFence, ClassifiedMetadata, DocClass},
    document::{MAX_BATCH_METADATA_BYTES, charge_metadata},
    error::{Diagnostic, PortError, ValidationReason},
    ids::*,
    model::{
        DenseNodeId, DenseNodeIter, DenseNodeSet, FolderRef, HistoryScope, Lifecycle,
        LifecycleMask, NoteRef, SnapshotCut,
    },
    ports::*,
    query::{CursorPage, EffectiveRead, FieldFilterAstV1, KeysetCursor, Predicate, ReadRequest},
    receipt::{CausalBasis, MutationEffect, OverlayDecision, ReceiptSet, plan_overlay},
};

use crate::{
    derived::{CardFields, CardFolder, CardRow, ProjectedNote, ProjectedViewRank},
    index::{IndexView, NotePartition, PostingKey},
    nota::{NotaDescriptor, SourceFolder, ViewKind, ViewSource, compile_projected_views},
    query::{self, BoardRank, WindowInput},
};

use super::{ProjectionEngine, PublishedCut, records};

#[derive(Default)]
struct RetainedReadsState {
    closed: bool,
    by_id: BTreeMap<EffectiveReadId, Arc<ReadState>>,
}

pub(super) struct RetainedReads {
    state: Mutex<RetainedReadsState>,
    inserted: tokio::sync::Notify,
    limit: usize,
    lifetime: Duration,
}

impl RetainedReads {
    pub(super) fn new(limit: NonZeroUsize, lifetime: Duration) -> Self {
        Self {
            state: Mutex::default(),
            inserted: tokio::sync::Notify::new(),
            limit: limit.get(),
            lifetime,
        }
    }

    fn insert(&self, state: Arc<ReadState>) -> Result<(), PortError> {
        const TOTAL_BYTE_BUDGET: usize = 64 * 1024 * 1024;
        const PER_SPACE_BYTE_BUDGET: usize = 16 * 1024 * 1024;
        let per_space_limit = (self.limit / 4).max(16).min(self.limit);
        let inserted_id = state.read.id.clone();
        let inserted_space = state.read.cut.scope.space_id.clone();
        let mut guard = self.state.lock().unwrap_or_else(|error| error.into_inner());
        if guard.closed {
            return Err(DomainError::validation(ValidationReason::NotReady).into());
        }
        let entries = &mut guard.by_id;
        entries.retain(|_, entry| entry.expires > Instant::now());
        entries.insert(inserted_id.clone(), state);
        // Enforce a per-Space quota first so one hot tenant cannot evict all
        // retained cursors belonging to other Spaces. Never evict the freshly
        // inserted cursor itself.
        loop {
            let space_count = entries
                .values()
                .filter(|entry| entry.read.cut.scope.space_id == inserted_space)
                .count();
            let space_bytes = retained_bytes(
                entries
                    .values()
                    .filter(|entry| entry.read.cut.scope.space_id == inserted_space)
                    .map(|entry| (&entry.cut, entry.owned_bytes)),
            );
            if space_count <= per_space_limit && space_bytes <= PER_SPACE_BYTE_BUDGET {
                break;
            }
            let Some(victim) = entries
                .values()
                .filter(|entry| {
                    entry.read.cut.scope.space_id == inserted_space && entry.read.id != inserted_id
                })
                .min_by_key(|entry| entry.expires)
                .map(|entry| entry.read.id.clone())
            else {
                break;
            };
            entries.remove(&victim);
        }
        while entries.len() > self.limit
            || retained_bytes(
                entries
                    .values()
                    .map(|entry| (&entry.cut, entry.owned_bytes)),
            ) > TOTAL_BYTE_BUDGET
        {
            let Some(victim) = entries
                .values()
                .filter(|entry| entry.read.id != inserted_id)
                .min_by_key(|entry| entry.expires)
                .map(|entry| entry.read.id.clone())
            else {
                break;
            };
            entries.remove(&victim);
        }
        drop(guard);
        self.inserted.notify_one();
        Ok(())
    }

    fn get(&self, cursor: &KeysetCursor, ctx: &SpaceContext) -> Result<Arc<ReadState>, PortError> {
        ctx.scope().check(&cursor.scope)?;
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if guard.closed {
            return Err(DomainError::validation(ValidationReason::NotReady).into());
        }
        let entries = &mut guard.by_id;
        entries.retain(|_, entry| entry.expires > Instant::now());
        let state = entries
            .get(&cursor.effective_read)
            .cloned()
            .ok_or_else(stale)?;
        cursor.check(&state.read)?;
        if state.authority != authority_fingerprint(ctx)?
            || state.principal_kind != *ctx.auth().kind()
            || state.credential.as_ref() != ctx.auth().credential()
        {
            return Err(DomainError::validation(ValidationReason::CursorScopeMismatch).into());
        }
        Ok(state)
    }

    pub(super) fn invalidate_history(&self, scope: &HistoryScope) {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .by_id
            .retain(|_, read| &read.read.cut.scope != scope);
    }

    pub(super) fn invalidate_history_before(&self, scope: &HistoryScope, through: SpaceSeq) {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .by_id
            .retain(|_, read| {
                &read.read.cut.scope != scope
                    || (read.read.cut.projected_seq >= through
                        && read.cut.cut.projected_seq >= through
                        && read.cut.base.identity().seq >= through)
            });
    }

    #[cfg(test)]
    pub(super) fn contains(&self, id: &EffectiveReadId) -> bool {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .by_id
            .contains_key(id)
    }

    pub(super) async fn expire_on_deadline(&self) {
        loop {
            let deadline = {
                let mut guard = self.state.lock().unwrap_or_else(|error| error.into_inner());
                let reads = &mut guard.by_id;
                let now = Instant::now();
                let previous = reads.len();
                reads.retain(|_, read| read.expires > now);
                if reads.len() < previous {
                    return;
                }
                reads.values().map(|read| read.expires).min()
            };
            if let Some(deadline) = deadline {
                tokio::select! {
                    _ = tokio::time::sleep_until(deadline.into()) => {},
                    _ = self.inserted.notified() => {},
                }
            } else {
                self.inserted.notified().await;
            }
        }
    }

    pub(super) fn close_and_clear(&self) {
        let mut guard = self.state.lock().unwrap_or_else(|error| error.into_inner());
        guard.closed = true;
        guard.by_id.clear();
    }
}

pub(super) fn retained_bytes<'a>(
    reads: impl IntoIterator<Item = (&'a Arc<PublishedCut>, usize)>,
) -> usize {
    let mut cuts = BTreeSet::new();
    let mut fields = BTreeSet::new();
    let mut deltas = BTreeSet::new();
    reads.into_iter().fold(0usize, |bytes, (cut, owned)| {
        let mut bytes = bytes.saturating_add(owned);
        // Cursors on the same publication share its entire cut, including
        // its serialized watermark, parsed schema and in-memory delta.
        if !cuts.insert(Arc::as_ptr(cut)) {
            return bytes;
        }
        bytes = bytes
            .saturating_add(std::mem::size_of::<PublishedCut>())
            .saturating_add(
                cut.watermark
                    .schema
                    .as_ref()
                    .map_or(0, |schema| schema.fields_msgpack.capacity()),
            );
        if fields.insert(Arc::as_ptr(&cut.fields)) {
            bytes = bytes.saturating_add(cut.fields.retained_bytes);
        }
        if deltas.insert(Arc::as_ptr(&cut.delta)) {
            bytes = bytes.saturating_add(cut.delta.approx_bytes());
        }
        bytes
    })
}

#[derive(Clone)]
enum RetainedQuery {
    Notes(NoteQuery),
    View(ViewQuery),
}

struct ReadState {
    read: EffectiveRead,
    cut: Arc<PublishedCut>,
    query: RetainedQuery,
    overlay: BTreeMap<u32, ExactRow>,
    authority: ContentDigest,
    principal_kind: PrincipalKind,
    credential: Option<AuthenticatedCredential>,
    incomplete: bool,
    expires: Instant,
    prepared_view: Option<PreparedView>,
    owned_bytes: usize,
}

struct PreparedView {
    source: ViewSource,
    columns: Vec<GroupKey>,
    board: bool,
    plan: query::ViewPlan,
    folder: Option<FolderId>,
    view_revision: RevisionId,
}

pub(super) struct ExactRow {
    pub(super) note: ProjectedNote,
    pub(super) location: records::FolderLocation,
    ranks: Vec<ProjectedViewRank>,
}

fn authority_fingerprint(ctx: &SpaceContext) -> Result<ContentDigest, PortError> {
    let auth = ctx.auth();
    let grant = auth
        .spaces()
        .get(&ctx.scope().space_id)
        .ok_or(DomainError::ResourceNotFound)?;
    let audience: u8 = match auth.chat_audience() {
        None => 0,
        Some(notarium_core::auth::ChatAudience::Personal) => 1,
        Some(notarium_core::auth::ChatAudience::Shared) => 2,
    };
    let payload = encode_msgpack(&(
        auth.principal(),
        auth.grant(),
        grant.role,
        &grant.read_classes,
        &grant.project_root,
        auth.readonly_abilities(),
        auth.readonly_abilities_in_project_only(),
        auth.keeper_log(),
        audience,
    ))?;
    let mut hasher = blake3::Hasher::new();
    hasher.update(b"notarium-projection-read-authority-v3");
    hasher.update(&payload);
    Ok(ContentDigest::from_bytes(*hasher.finalize().as_bytes()))
}

fn stale() -> PortError {
    DomainError::validation(ValidationReason::CursorStale).into()
}

pub(super) fn not_ready() -> PortError {
    DomainError::validation(ValidationReason::NotReady).into()
}

async fn within_budget<T>(
    ctx: &SpaceContext,
    task: impl std::future::Future<Output = Result<T, PortError>>,
) -> Result<T, PortError> {
    tokio::select! {
        biased;
        _ = ctx.budget.cancellation.cancelled() => Err(cancelled_not_committed("projection_read", "caller cancelled")),
        result = tokio::time::timeout(ctx.budget.remaining, task) => {
            result.map_err(|_| deadline_not_committed("projection_read", "caller deadline exhausted"))?
        }
    }
}

struct ChosenRead {
    cut: Arc<PublishedCut>,
    incomplete: bool,
    selections: Vec<ProjectionOverlaySelection>,
    overlay: BTreeMap<u32, ExactRow>,
}

fn registration_gap(error: &PortError) -> bool {
    matches!(error, PortError::Domain(DomainError::ValidationFailed { diagnostic })
        if matches!(diagnostic.reason, ValidationReason::CursorStale
            | ValidationReason::NotReady | ValidationReason::GenerationMismatch))
}

pub(super) fn finish_staged_boundary<T>(
    ctx: &SpaceContext,
    staged: &SpaceContext,
    result: Result<T, PortError>,
) -> Result<T, PortError> {
    notarium_core::auth::PendingTaint::from_bits(staged.auth().taint().bits())
        .finish_boundary(ctx.auth(), result)
}

impl ProjectionEngine {
    /// Unified pre-projection canonical authorization across projection entrypoints.
    /// Waits within `ctx.budget` across brief writer holds instead of skipping
    /// authorization on `try_read()` contention, and always propagates
    /// `HistoryIncarnationMismatch` instead of masking it.
    pub(super) async fn preauthorize_projection_read(
        &self,
        ctx: &SpaceContext,
        authorize: impl FnOnce(&LiveReadPermit) -> Result<(), PortError>,
    ) -> Result<Option<LiveReadPermit>, PortError> {
        let scope = ctx.scope();
        if !ctx.auth().spaces().contains_key(&scope.space_id) {
            return Err(DomainError::ResourceNotFound.into());
        }
        let fence = self.canonical.live_visibility_fence();
        match self
            .await_admission(fence.read_verified_for_projection(scope, &ctx.budget))
            .await
        {
            Ok(permit) => {
                authorize(&permit)?;
                Ok(Some(permit))
            }
            Err(err) if registration_gap(&err) && !self.admissions_permanently_closed() => Ok(None),
            Err(err) => Err(err),
        }
    }

    async fn choose_read(
        &self,
        ctx: &SpaceContext,
        causal: &CausalBasis,
        query: Option<&RetainedQuery>,
    ) -> Result<ChosenRead, PortError> {
        let scope = ctx.scope();
        let active_only = match query {
            Some(RetainedQuery::Notes(notes)) => matches!(notes.lifecycle, LifecycleMask::Active),
            Some(RetainedQuery::View(_)) | None => true,
        };
        // Phase 0 (zero taint): fail closed on unauthorized Space callers first,
        // then validate pure caller-side query syntax (`filter`, `sort`, `group_by`)
        // and target-Space causal incarnation before crossing the Space boundary.
        let pre_permit = self
            .preauthorize_projection_read(ctx, |permit| {
                can_view_space_entry(permit, ctx, permit.root_folder_id(), active_only)
            })
            .await?;
        let validate_pure_sort = |sort: &notarium_core::query::SortSpec| -> Result<(), PortError> {
            for key in sort.keys() {
                if let notarium_core::query::SortColumn::Field { key, .. } = &key.column
                    && (key.is_empty() || key == "__proto__")
                {
                    return Err(DomainError::validation(ValidationReason::InvalidQuery).into());
                }
            }
            Ok(())
        };
        match query {
            Some(RetainedQuery::Notes(notes)) => {
                notes.filter.validate_declared(&BTreeMap::new())?;
                validate_pure_sort(&notes.sort)?;
            }
            Some(RetainedQuery::View(view)) => {
                view.filter.validate_declared(&BTreeMap::new())?;
                if let Some(sort) = &view.sort {
                    validate_pure_sort(sort)?;
                }
                if view
                    .group_by
                    .as_deref()
                    .is_some_and(|group| group.is_empty() || group == "__proto__")
                {
                    return Err(DomainError::validation(ValidationReason::InvalidQuery).into());
                }
            }
            None => {}
        }
        match causal {
            CausalBasis::Await(watermarks) => {
                watermarks.required(scope)?;
            }
            CausalBasis::Exact(receipts) => {
                receipts.for_scope(scope)?;
            }
        }
        // Phase 1 (boundary taint): stage foreign-Space taint onto the caller's
        // staged context once Phase 0 checks pass.
        let mut boundary_staged = false;
        if let Some(permit) = pre_permit {
            ctx.auth()
                .check_space_boundary(permit.space())?
                .commit(ctx.auth());
            boundary_staged = true;
        }
        let mut apply_overlay = query.is_some();
        loop {
            let erasure_floor = self
                .canonical
                .live_visibility_fence()
                .required_erasure_seq(scope);
            let base = match self.published_cut(scope) {
                Ok(cut) => cut,
                Err(error) if registration_gap(&error) => {
                    self.wait_for_cut(scope, erasure_floor, &ctx.budget, ctx.budget.remaining)
                        .await?
                }
                Err(error) => return Err(error),
            };
            let mut incomplete = false;
            let mut pending = None;
            let cut = match causal {
                CausalBasis::Await(watermarks) => {
                    let target = watermarks.required(scope)?.max(erasure_floor);
                    if target <= base.cut.projected_seq {
                        base
                    } else if query.is_none() {
                        // A structural snapshot has no partial-page flag.
                        self.wait_for_cut(scope, target, &ctx.budget, ctx.budget.remaining)
                            .await?
                    } else {
                        let wait = (ctx.budget.remaining / 2).min(Duration::from_millis(50));
                        match self.wait_for_cut(scope, target, &ctx.budget, wait).await {
                            Ok(cut) => cut,
                            Err(PortError::DeadlineExceeded(_)) => {
                                let cut = self
                                    .wait_for_cut(
                                        scope,
                                        erasure_floor,
                                        &ctx.budget,
                                        ctx.budget.remaining,
                                    )
                                    .await?;
                                incomplete = cut.cut.projected_seq < target;
                                cut
                            }
                            Err(error) => return Err(error),
                        }
                    }
                }
                CausalBasis::Exact(receipts) => {
                    let required = receipts
                        .for_scope(scope)?
                        .into_iter()
                        .map(|receipt| receipt.seq())
                        .max()
                        .unwrap_or(SpaceSeq::ZERO)
                        .max(erasure_floor);
                    if required <= base.cut.projected_seq {
                        base
                    } else if apply_overlay {
                        let wait = (ctx.budget.remaining / 4).min(Duration::from_millis(15));
                        match self.wait_for_cut(scope, required, &ctx.budget, wait).await {
                            Ok(cut) => cut,
                            Err(PortError::DeadlineExceeded(_)) => {
                                let cut = self
                                    .wait_for_cut(
                                        scope,
                                        erasure_floor,
                                        &ctx.budget,
                                        ctx.budget.remaining,
                                    )
                                    .await?;
                                if cut.cut.projected_seq < required {
                                    pending = Some(receipts);
                                }
                                cut
                            }
                            Err(error) => return Err(error),
                        }
                    } else {
                        self.wait_for_cut(scope, required, &ctx.budget, ctx.budget.remaining)
                            .await?
                    }
                }
            };
            if !boundary_staged {
                let permit = cut.live.try_read()?;
                can_view_space_entry(&permit, ctx, &cut.root_folder_id, active_only)?;
                ctx.auth()
                    .check_space_boundary(permit.space())?
                    .commit(ctx.auth());
                boundary_staged = true;
            }
            let (selections, overlay) = if let Some(receipts) = pending {
                match self.try_exact(ctx, &cut, receipts).await {
                    Ok(Some(overlay)) => overlay,
                    Ok(None) => {
                        apply_overlay = false;
                        continue;
                    }
                    Err(error) if registration_gap(&error) => {
                        apply_overlay = false;
                        continue;
                    }
                    Err(error) => return Err(error),
                }
            } else {
                (Vec::new(), BTreeMap::new())
            };
            return Ok(ChosenRead {
                cut,
                incomplete,
                selections,
                overlay,
            });
        }
    }

    async fn try_exact(
        &self,
        ctx: &SpaceContext,
        base: &PublishedCut,
        receipts: &ReceiptSet,
    ) -> Result<Option<(Vec<ProjectionOverlaySelection>, BTreeMap<u32, ExactRow>)>, PortError> {
        let scope = &base.cut.scope;
        let projection = self.projection_context_for(ctx);
        let mut pending = receipts.clone();
        pending.discard_caught_up(scope, base.cut.projected_seq);
        let effects = self
            .canonical
            .resolve_projection_receipt_effects(&projection, scope, &pending)
            .await?;
        let OverlayDecision::Bounded { versions } =
            plan_overlay(scope, base.cut.projected_seq, &pending, &effects, 64 * 1024)?
        else {
            return Ok(None);
        };
        let selections = versions.into_iter().map(|version| {
            let receipt = effects.iter()
                .filter(|fact| matches!(&fact.effect, MutationEffect::Notes { versions, .. } if versions.contains(&version)))
                .max_by_key(|fact| fact.receipt.seq())
                .ok_or_else(not_ready)?.receipt.clone();
            Ok(ProjectionOverlaySelection { version, receipt })
        }).collect::<Result<Vec<_>, PortError>>()?;
        let Some(notes) = self
            .canonical
            .read_projection_overlay_notes(&projection, scope, base.cut.projected_seq, &selections)
            .await?
        else {
            return Ok(None);
        };
        let index = self.open_index_async(base).await?;
        let mut overlays = BTreeMap::new();
        let mut remaining = MAX_BATCH_METADATA_BYTES;
        for (ordinal, note) in notes.into_iter().enumerate() {
            let cutoff = note.receipt.seq();
            let folder = &note.note.metadata.parent_folder_id;
            let Some(location) = self.try_location(base, folder).await? else {
                return Ok(None);
            };
            let dense = index
                .dense_id(&note.note.metadata.note_id)
                .unwrap_or_else(|| u32::MAX - ordinal as u32);
            if dense < index.node_count()
                && index.note_id_str(dense) != Some(note.note.metadata.note_id.as_str())
            {
                return Ok(None);
            }
            let source = self
                .canonical
                .read_projection_note_carrier(&projection, scope, cutoff, &note.note)
                .await?;
            let projected = records::project_note(
                scope,
                note.note,
                dense,
                &location,
                source.as_deref(),
                &base.fields,
            )?;
            charge_card_metadata(&mut remaining, &projected.row, CardFields::List)?;
            let ranks = note
                .ranks
                .into_iter()
                .map(|rank| records::rank_row(scope, rank))
                .collect::<Result<Vec<_>, _>>()?;
            overlays.insert(
                dense,
                ExactRow {
                    note: projected.row,
                    location,
                    ranks,
                },
            );
        }
        Ok(Some((selections, overlays)))
    }

    async fn try_location(
        &self,
        cut: &PublishedCut,
        folder: &FolderId,
    ) -> Result<Option<records::FolderLocation>, PortError> {
        cut.try_location_at(cut.cut.projected_seq, folder).await
    }

    async fn open_read(
        &self,
        ctx: &SpaceContext,
        query: RetainedQuery,
        causal: &CausalBasis,
    ) -> Result<Arc<ReadState>, PortError> {
        let ChosenRead {
            cut,
            incomplete,
            selections,
            overlay,
        } = self.choose_read(ctx, causal, Some(&query)).await?;
        let schema_revision = cut.watermark.schema.as_ref().map(|schema| &schema.revision);
        let (fingerprint, prepared_view) = match &query {
            RetainedQuery::Notes(query) => {
                let permit = cut.live.try_read()?;
                authorize_notes(&permit, ctx, &cut.root_folder_id, query)?;
                (
                    query::plan_notes(query, schema_revision, &cut.fields)?,
                    None,
                )
            }
            RetainedQuery::View(query) => {
                let (row, descriptor) = self.load_view(ctx, &cut, &query.view, &overlay).await?;
                let plan = query::plan_view(
                    &descriptor,
                    query,
                    &row.rev_id,
                    schema_revision,
                    &cut.fields,
                )?;
                let grant = ctx
                    .auth()
                    .spaces()
                    .get(&cut.cut.scope.space_id)
                    .ok_or(DomainError::ResourceNotFound)?;
                if let Some(pin) = query::path_anchor(
                    &descriptor.source,
                    &cut.root_folder_id,
                    grant.project_root.as_ref(),
                ) {
                    let anchor = cut
                        .store
                        .folder_by_id(&cut.cut.scope, cut.cut.projected_seq, pin)
                        .await?
                        .ok_or(DomainError::ResourceNotFound)?;
                    if anchor.parent_folder_id.as_ref() != Some(&cut.root_folder_id) {
                        return Err(DomainError::ResourceNotFound.into());
                    }
                }
                let folder = self
                    .resolve_view_folder(&cut, &row, &descriptor.source)
                    .await?;
                // Resolving a stored path also discloses that the folder
                // existed at the retained cut. A later move cannot grant
                // access to its old name or position.
                if let Some(entry) =
                    query::view_authorization_folder(&descriptor.source, folder.as_ref())
                    && let Some(pin) = &grant.project_root
                {
                    let recorded = cut
                        .store
                        .folder_by_id(&cut.cut.scope, cut.cut.projected_seq, entry)
                        .await?
                        .ok_or(DomainError::ResourceNotFound)?;
                    if recorded.project_folder_id.as_ref() != Some(pin) {
                        return Err(DomainError::ResourceNotFound.into());
                    }
                }
                (
                    plan.fingerprint,
                    Some(PreparedView {
                        source: descriptor.source,
                        board: descriptor.kind == ViewKind::Board,
                        columns: if descriptor.kind == ViewKind::Board
                            && plan.group_by == descriptor.group_by
                        {
                            descriptor.columns
                        } else {
                            Vec::new()
                        },
                        plan,
                        folder,
                        view_revision: row.rev_id,
                    }),
                )
            }
        };
        let owned_bytes = retention::page_bytes(&query, prepared_view.as_ref(), &overlay);
        let mut snapshot = cut.cut.clone();
        snapshot.canonical_seq = cut.live.try_read()?.head();
        Ok(Arc::new(ReadState {
            read: EffectiveRead {
                id: EffectiveReadId::from_bytes(csprng_16()?),
                cut: snapshot,
                fingerprint,
                exact_receipts: match causal {
                    CausalBasis::Await(_) => ReceiptSet::default(),
                    CausalBasis::Exact(receipts) => receipts.clone(),
                },
                overlay: selections
                    .into_iter()
                    .map(|selection| selection.version)
                    .collect(),
            },
            cut,
            query,
            overlay,
            authority: authority_fingerprint(ctx)?,
            principal_kind: ctx.auth().kind().clone(),
            incomplete,
            credential: ctx.auth().credential().cloned(),
            prepared_view,
            owned_bytes,
            expires: Instant::now()
                .checked_add(self.reads.lifetime)
                .ok_or_else(not_ready)?,
        }))
    }

    pub(super) async fn load_view(
        &self,
        ctx: &SpaceContext,
        cut: &PublishedCut,
        view: &ViewRef,
        overlay: &BTreeMap<u32, ExactRow>,
    ) -> Result<(ProjectedNote, NotaDescriptor), PortError> {
        can_view_active(&cut.live.try_read()?, ctx, &view.note)?;
        if let Some(row) = overlay.values().find(|row| row.note.note_id == view.note) {
            self.authorize_recorded_view(ctx, cut, &row.note).await?;
            let blocks = records::decode::<Vec<_>>(&row.note.view_blocks_msgpack)?;
            let compiled = compile_projected_views(&blocks, &cut.fields);
            return Ok((row.note.clone(), compiled.get(&view.key)?.clone()));
        }
        let row = cut
            .store
            .note_by_id(ctx.scope(), cut.cut.projected_seq, &view.note)
            .await?
            .filter(|row| {
                row.doc_class != DocClass::EncryptedNote && row.lifecycle == Lifecycle::Active
            })
            .ok_or(DomainError::ResourceNotFound)?;
        self.authorize_recorded_view(ctx, cut, &row).await?;
        if let Some(descriptor) = cut
            .store
            .view_descriptor(ctx.scope(), cut.cut.projected_seq, view)
            .await?
        {
            if descriptor.view_note_rev_id != row.rev_id {
                return Err(stale());
            }
            if let Some(compiled) = descriptor.compiled_msgpack {
                return Ok((row, records::decode(&compiled)?));
            }
            let diagnostics: Vec<Diagnostic> = records::decode(&descriptor.diagnostics_msgpack)?;
            return Err(DomainError::validation(
                diagnostics
                    .first()
                    .map_or(ValidationReason::InvalidView, |diagnostic| {
                        diagnostic.reason
                    }),
            )
            .into());
        }
        if row.has_pending_nota {
            return Err(DomainError::validation(ValidationReason::PendingView).into());
        }
        if row.has_invalid_nota {
            return Err(DomainError::validation(ValidationReason::InvalidView).into());
        }
        Err(DomainError::ResourceNotFound.into())
    }

    async fn authorize_recorded_view(
        &self,
        ctx: &SpaceContext,
        cut: &PublishedCut,
        row: &ProjectedNote,
    ) -> Result<(), PortError> {
        if row.lifecycle != Lifecycle::Active || row.doc_class == DocClass::EncryptedNote {
            return Err(DomainError::ResourceNotFound.into());
        }
        let location = self
            .try_location(cut, &row.parent_folder_id)
            .await?
            .ok_or(DomainError::ResourceNotFound)?;
        let permit = cut.live.try_read()?;
        if location.trashed || !recorded_visible(&permit, ctx, row, &location) {
            return Err(DomainError::ResourceNotFound.into());
        }
        // Stage taint on authorized view-note access so subsequent view compilation
        // diagnostics or schema-dependent `plan_view` rejections commit taint.
        self.authorize_view_revision(ctx, cut, permit, &row.note_id, &row.rev_id)
            .await
    }

    // An exact overlay may select the current head even when the base
    // revision was superseded. A retained plan may select the old head.
    async fn authorize_view_revision(
        &self,
        ctx: &SpaceContext,
        cut: &PublishedCut,
        mut permit: LiveReadPermit,
        note: &NoteId,
        revision: &RevisionId,
    ) -> Result<(), PortError> {
        if !ctx.auth().can_access_space_wide(&ctx.scope().space_id)
            && !permit.revision_unchanged_since(note, cut.cut.projected_seq)
        {
            let head = permit.head();
            drop(permit);
            Box::pin(self.canonical.get_note_metadata(
                ctx.clone(),
                GetNote {
                    note: note.clone(),
                    revision: Some(revision.clone()),
                    causal: CausalBasis::Await(Default::default()),
                },
            ))
            .await?;
            permit = next_visibility_batch(cut, ctx, head).await?;
        }
        ensure_active(&permit, ctx, note)
    }

    pub(super) async fn resolve_view_folder(
        &self,
        cut: &PublishedCut,
        view: &ProjectedNote,
        source: &ViewSource,
    ) -> Result<Option<FolderId>, PortError> {
        self.resolve_view_folder_at(cut, cut.cut.projected_seq, view, source)
            .await
    }

    pub(super) async fn resolve_view_folder_at(
        &self,
        cut: &PublishedCut,
        seq: SpaceSeq,
        view: &ProjectedNote,
        source: &ViewSource,
    ) -> Result<Option<FolderId>, PortError> {
        let mut requested = None;
        if let Some(SourceFolder::Path(path)) = &source.folder {
            let path = query::normalized_source_path(path);
            requested = cut
                .store
                .folder_by_path(&cut.cut.scope, seq, &path)
                .await?
                .map(|row| row.folder_id);
        }
        let project = if matches!(source.scope, crate::nota::SourceScope::Project) {
            cut.try_location_at(seq, &view.parent_folder_id)
                .await?
                .and_then(|location| {
                    location.note_project(view.doc_class, view.memory_slot.as_ref())
                })
        } else {
            None
        };
        Ok(query::resolve_source_folder(
            source,
            &cut.root_folder_id,
            project.as_ref(),
            |_| requested,
        )?)
    }

    async fn view_page(
        &self,
        ctx: &SpaceContext,
        state: &ReadState,
        request: &ViewQuery,
        after: Option<&KeysetCursor>,
    ) -> Result<ViewResult, PortError> {
        let cut = &state.cut;
        let PreparedView {
            source,
            columns,
            board,
            plan,
            folder,
            view_revision,
        } = state.prepared_view.as_ref().ok_or_else(stale)?;
        let index = self
            .open_index_async(cut)
            .await
            .map_err(|error| if after.is_some() { stale() } else { error })?;
        let scoped_folder =
            folder.is_some() && !ctx.auth().can_access_space_wide(&cut.cut.scope.space_id);
        let (mut candidates, head, origins, source_folder, live_project) = {
            let permit = cut.live.try_read()?;
            let entry = query::view_authorization_folder(source, folder.as_ref());
            let authorized_folder =
                authorize_query(&permit, ctx, &cut.root_folder_id, entry, true)?;
            let live_project = permit
                .active_folder_facts(&authorized_folder, true)
                .ok_or(DomainError::ResourceNotFound)?
                .project
                .clone();
            let mut universe = query::structural_universe(&index, permit.space(), ctx.auth())?;
            if scoped_folder {
                query::exclude_space_service(&index, &mut universe)?;
            }
            let candidates =
                query::view_source_candidates(&index, source, folder.as_ref(), universe)?;
            let (candidates, permit, origins) = self
                .await_admission(current_bitmap(
                    self,
                    &index,
                    cut,
                    ctx,
                    permit,
                    candidates,
                    LifecycleMask::Active,
                    true,
                ))
                .await?;
            let head = permit.head();
            self.authorize_view_revision(ctx, cut, permit, &request.view.note, view_revision)
                .await?;
            (
                candidates,
                head,
                origins,
                FolderRef {
                    space_id: cut.cut.scope.space_id.clone(),
                    folder_id: authorized_folder,
                },
                live_project,
            )
        };
        let source_project = if cut.cut.projected_seq < head {
            match cut
                .store
                .folder_by_id(
                    &cut.cut.scope,
                    cut.cut.projected_seq,
                    &source_folder.folder_id,
                )
                .await?
            {
                Some(recorded) => {
                    if !pinned_recorded_folder_matches_cut(cut, ctx, head, Some(&recorded), true) {
                        return Err(DomainError::ResourceNotFound.into());
                    }
                    recorded.project_folder_id
                }
                None => live_project,
            }
        } else {
            live_project
        };
        let mut exact = BTreeMap::new();
        for (id, row) in &state.overlay {
            let location = &row.location;
            let inline = records::decode::<Vec<String>>(&row.note.tags_msgpack)?;
            let raw = records::note_raw_fields(&row.note)?;
            let tags = records::effective_tags(&inline, raw.as_ref())
                .into_iter()
                .collect();
            let source = query::source_matches(
                source,
                folder.as_ref(),
                &row.note.parent_folder_id,
                &location.ids,
                location
                    .note_project(row.note.doc_class, row.note.memory_slot.as_ref())
                    .as_ref(),
                row.note.doc_class,
                &tags,
            );
            let permit = cut.live.try_read()?;
            let live = matches!(
                permit.classify(ctx, &row.note.note_id, true, Default::default())?,
                LiveNoteStatus::ActiveVisible(_)
            );
            candidates.remove(*id);
            if source
                && (!scoped_folder
                    || location
                        .note_project(row.note.doc_class, row.note.memory_slot.as_ref())
                        .is_some())
                && live
                && row.note.lifecycle == Lifecycle::Active
                && !location.trashed
                && recorded_visible(&permit, ctx, &row.note, location)
                && origins
                    .get(&row.note.rev_id)
                    .is_none_or(|origin| origin_visible(ctx, origin))
            {
                candidates.add(*id);
            }
            exact.insert(*id, row.note.clone());
        }
        let mut ranks = BTreeMap::new();
        if *board && !candidates.is_empty() {
            for (id, row) in &state.overlay {
                if let Some(rank) = row.ranks.iter().find(|rank| {
                    rank.view_note_id == request.view.note && rank.view_key == request.view.key
                }) {
                    ranks.insert(
                        *id,
                        BoardRank {
                            group: rank.group_key()?,
                            rank: rank.sort_rank_lexo.clone(),
                        },
                    );
                }
            }
        }
        let selection = query::select_view_window(
            WindowInput {
                index: &index,
                store: &cut.store,
                scope: ctx.scope(),
                cut: cut.cut.projected_seq,
                candidates: &candidates,
                filter: &plan.filter,
                sort: &plan.sort,
                group_by: plan.group_by.as_deref(),
                columns,
                board: *board,
                ranks: &ranks,
                overlay: &exact,
                after: after.map(|cursor| &cursor.last),
                limit: request.limit,
            },
            (*board).then_some(&request.view),
            index.tags_bucketed().then_some(&source.tags),
        )
        .await?;
        let ids = selection
            .rows
            .iter()
            .map(|row| row.dense_id)
            .collect::<Vec<_>>();
        let cards = self
            .hydrate_cards_at(ctx, cut, &ids, &exact, head, &origins)
            .await?;
        let next = next_cursor(state, selection.has_more, &selection.rows);
        #[cfg(any(test, feature = "test-support"))]
        pause_after_read_payload(cut, ctx).await;
        let permit = cut.live.try_read()?;
        ensure_active_head(&permit, head)?;
        ensure_active(&permit, ctx, &request.view.note)?;
        let rows = cards
            .into_iter()
            .zip(selection.rows)
            .filter_map(|(card, row)| {
                card.map(|card| ViewRow {
                    card,
                    group: row.group,
                    rank: row.rank,
                })
            })
            .collect();
        Ok(ViewResult {
            rows: cursor_page(state, head, rows, next),
            groups: selection.groups,
            effective_read: state.read.id.clone(),
            view_revision: view_revision.clone(),
            source_folder,
            source_project,
        })
    }

    async fn project_counts(
        &self,
        ctx: SpaceContext,
        project: FolderRef,
        causal: CausalBasis,
        expected_folder_cut: Option<SpaceSeq>,
    ) -> Result<ProjectNoteCounts, PortError> {
        const PROJECT_COUNTS_WAIT_CAP: Duration = Duration::from_millis(250);
        if project.space_id != ctx.scope().space_id
            || !ctx
                .auth()
                .can_access_project(&project.space_id, &project.folder_id)
        {
            return Err(DomainError::ResourceNotFound.into());
        }
        within_budget(&ctx, async {
            let pre_permit = self
                .preauthorize_projection_read(&ctx, |permit| {
                    can_view_space_entry(permit, &ctx, permit.root_folder_id(), true)
                })
                .await?;
            let required = match &causal {
                CausalBasis::Await(watermarks) => watermarks.required(ctx.scope())?,
                CausalBasis::Exact(receipts) => receipts
                    .for_scope(ctx.scope())?
                    .into_iter()
                    .map(|receipt| receipt.seq())
                    .max()
                    .unwrap_or(SpaceSeq::ZERO),
            };
            if let Some(permit) = pre_permit
                && required > permit.head()
            {
                let boundary = ctx.auth().check_space_boundary(permit.space())?;
                return boundary.finish_boundary(
                    ctx.auth(),
                    Err(DomainError::validation(ValidationReason::InvalidCutoff).into()),
                );
            }
            let grace_wait = (ctx.budget.remaining / 4).min(PROJECT_COUNTS_WAIT_CAP);
            for attempt in 0..3 {
                let staged = ctx.with_staged_taint();
                let mut folder_cut_changed = false;
                let attempt_result: Result<ProjectNoteCounts, PortError> = async {
                    let initial = match self.published_cut(staged.scope()) {
                        Ok(cut) => cut,
                        Err(error) if registration_gap(&error) => match self
                            .wait_for_cut(
                                staged.scope(),
                                SpaceSeq::ZERO,
                                &staged.budget,
                                grace_wait,
                            )
                            .await
                        {
                            Ok(cut) => cut,
                            Err(PortError::DeadlineExceeded(_)) => return Err(not_ready()),
                            Err(error) => return Err(error),
                        },
                        Err(error) => return Err(error),
                    };
                    let head = {
                        let permit = self
                            .await_admission(initial.live.read(&staged.budget))
                            .await?;
                        can_view_space_entry(&permit, &staged, &initial.root_folder_id, true)?;
                        staged
                            .auth()
                            .check_space_boundary(permit.space())?
                            .commit(staged.auth());
                        let head = permit.head();
                        if required > head {
                            return Err(
                                DomainError::validation(ValidationReason::InvalidCutoff).into()
                            );
                        }
                        head
                    };
                    let target = head.max(required);
                    // Moving a subtree can change thousands of memberships at once. Wait
                    // within a bounded grace window for the current cut, then degrade
                    // promptly to `NotReady` when the projector is lagging.
                    let cut = if initial.cut.projected_seq >= target {
                        initial
                    } else {
                        match self
                            .wait_for_cut(staged.scope(), target, &staged.budget, grace_wait)
                            .await
                        {
                            Ok(cut) => cut,
                            Err(PortError::DeadlineExceeded(_)) => return Err(not_ready()),
                            Err(error) => return Err(error),
                        }
                    };
                    let seq = cut.cut.projected_seq;
                    cut.store
                        .folder_by_id(staged.scope(), seq, &project.folder_id)
                        .await?
                        .filter(|row| {
                            row.is_project
                                && row.lifecycle == Lifecycle::Active
                                && row.norm_path_prefix.is_some()
                        })
                        .ok_or(DomainError::ResourceNotFound)?;
                    {
                        let permit = self.await_admission(cut.live.read(&staged.budget)).await?;
                        can_view_entry(&permit, &staged, &project.folder_id)?;
                    }
                    if let Some(from) = expected_folder_cut
                        && from != seq
                        && let Err(error) = self
                            .canonical
                            .check_project_folder_cut(
                                staged.clone(),
                                project.folder_id.clone(),
                                from,
                                seq,
                            )
                            .await
                    {
                        // Only the caller can retry the complete bootstrap pair.
                        folder_cut_changed = true;
                        return Err(error);
                    }
                    let index = self.open_index_async(&cut).await?;
                    let members = {
                        let permit = self.await_admission(cut.live.read(&staged.budget)).await?;
                        ensure_active_head(&permit, seq)?;
                        can_view_entry(&permit, &staged, &project.folder_id)?;
                        query::project_members(
                            &index,
                            permit.space(),
                            staged.auth(),
                            &project.folder_id,
                        )?
                    };
                    let mut counts = BTreeMap::new();
                    for class in DocClass::all() {
                        let rows = index
                            .posting(&PostingKey::DocClass(class))
                            .map_err(super::checkpoint_error)?;
                        let n = members.and_cardinality(&rows);
                        #[cfg(feature = "test-support")]
                        crate::measurement::class_intersection();
                        if n > 0 {
                            counts.insert(class, n);
                        }
                    }
                    #[cfg(feature = "test-support")]
                    let dictionary = crate::measurement::start_dictionary();
                    let (known_tags, known_categories) =
                        vocabulary::collect(&cut.store, staged.scope(), seq, &index, members)
                            .await?;
                    #[cfg(feature = "test-support")]
                    drop(dictionary);
                    let (permit, _generation) = self
                        .finalize_delivery(
                            &cut.live,
                            &staged.budget,
                            super::DeliveryAdmission::Generation(cut.cut.generation),
                            Some(seq),
                        )
                        .await?;
                    authorize_entry(&permit, &staged, &project.folder_id)?;
                    Ok(ProjectNoteCounts {
                        project: project.clone(),
                        cut: SnapshotCut {
                            canonical_seq: seq,
                            ..cut.cut.clone()
                        },
                        counts,
                        known_tags,
                        known_categories,
                    })
                }
                .await;
                match attempt_result {
                    Err(PortError::Domain(DomainError::ValidationFailed { diagnostic }))
                        if !folder_cut_changed
                            && attempt < 2
                            && matches!(
                                diagnostic.reason,
                                ValidationReason::CursorStale
                                    | ValidationReason::GenerationMismatch
                            ) =>
                    {
                        continue;
                    }
                    result => return finish_staged_boundary(&ctx, &staged, result),
                }
            }
            unreachable!("retry loop always returns on attempt 2")
        })
        .await
    }

    async fn notes_page(
        &self,
        ctx: &SpaceContext,
        state: &ReadState,
        query: &NoteQuery,
        after: Option<&KeysetCursor>,
    ) -> Result<FolderPage, PortError> {
        let cut = &state.cut;
        let index = self
            .open_index_async(cut)
            .await
            .map_err(|error| if after.is_some() { stale() } else { error })?;
        let (mut candidates, head, entry, project_listing, origins) = {
            let permit = cut.live.try_read()?;
            let entry = authorize_notes(&permit, ctx, &cut.root_folder_id, query)?;
            let universe =
                query::note_universe(&index, permit.space(), ctx.auth(), query.lifecycle)?;
            let candidates = query::note_source_candidates(&index, query, &entry, universe)?;
            let (candidates, permit, origins) = self
                .await_admission(current_bitmap(
                    self,
                    &index,
                    cut,
                    ctx,
                    permit,
                    candidates,
                    query.lifecycle,
                    false,
                ))
                .await?;
            // The caller can select a newly marked folder while the published
            // cut still predates its mark. Apply project exclusions before paging.
            let project_listing = query.recursive
                && query.folder.is_some()
                && permit
                    .active_folder_facts(&entry, false)
                    .is_some_and(|facts| facts.project.as_ref() == Some(&entry));
            (candidates, permit.head(), entry, project_listing, origins)
        };
        let recorded_entry = if query.lifecycle.includes(Lifecycle::Active)
            || query.recursive
            || (query.folder.is_some() && cut.cut.projected_seq != head)
        {
            cut.store
                .folder_by_id(ctx.scope(), cut.cut.projected_seq, &entry)
                .await?
        } else {
            None
        };
        let folder_matches_cut = query.folder.is_none()
            || pinned_recorded_folder_matches_cut(
                cut,
                ctx,
                head,
                recorded_entry.as_ref(),
                !query.lifecycle.includes(Lifecycle::Trashed),
            );
        if !folder_matches_cut {
            candidates.clear();
        }
        let entry_folder = if folder_matches_cut {
            recorded_entry.filter(|folder| {
                folder.lifecycle == Lifecycle::Active && folder.norm_path_prefix.is_some()
            })
        } else {
            None
        };
        if project_listing {
            query::exclude_service_and_active_covers(&index, query.lifecycle, &mut candidates)?;
        }
        let cover_note = if query.lifecycle.includes(Lifecycle::Active) {
            let candidate = entry_folder.and_then(|folder| folder.cover_note_id);
            match candidate {
                Some(cover_id) => {
                    let permit = cut.live.try_read()?;
                    if current_facts(&permit, ctx, &cover_id, LifecycleMask::Active, false)?
                        .is_some()
                    {
                        Some(cover_id)
                    } else {
                        None
                    }
                }
                None => None,
            }
        } else {
            None
        };
        if let Some(id) = cover_note.as_ref().and_then(|note| index.dense_id(note)) {
            candidates.remove(id);
        }
        let tags: BTreeSet<_> = query
            .tag
            .iter()
            .map(|tag| notarium_syntax::unicode::lookup_key(tag))
            .collect();
        // Folder mutations (including cover changes) require the full
        // projection cut. Exact text overlays retain its cover bitmap.
        let overlay_covers = (project_listing
            && query.lifecycle.includes(Lifecycle::Active)
            && !state.overlay.is_empty())
        .then(|| index.posting(&PostingKey::CoverNotes))
        .transpose()
        .map_err(super::checkpoint_error)?;
        let mut exact = BTreeMap::new();
        for (id, row) in &state.overlay {
            let location = &row.location;
            let permit = cut.live.try_read()?;
            let live =
                current_facts(&permit, ctx, &row.note.note_id, query.lifecycle, false)?.is_some();
            let effective = if location.trashed {
                Lifecycle::Trashed
            } else {
                row.note.lifecycle
            };
            candidates.remove(*id);
            let folder_match = match &query.folder {
                Some(folder) => {
                    folder == &row.note.parent_folder_id
                        || (query.recursive && location.ids.contains(folder))
                }
                None => query.recursive || entry == row.note.parent_folder_id,
            };
            let listed = if project_listing {
                location.note_partition(row.note.doc_class, row.note.memory_slot.as_ref())
                    != NotePartition::SpaceService
                    && (effective != Lifecycle::Active
                        || overlay_covers
                            .as_ref()
                            .is_none_or(|covers| !covers.contains(*id)))
            } else {
                true
            };
            if folder_matches_cut
                && live
                && listed
                && recorded_visible(&permit, ctx, &row.note, location)
                && origins
                    .get(&row.note.rev_id)
                    .is_none_or(|origin| origin_visible(ctx, origin))
                && query.lifecycle.includes(effective)
                && query.classes.contains(&row.note.doc_class)
                && folder_match
                && Some(&row.note.note_id) != cover_note.as_ref()
                && (tags.is_empty() || tags.is_subset(&row_tags(&row.note)?.into_iter().collect()))
            {
                candidates.add(*id);
            }
            exact.insert(*id, row.note.clone());
        }
        let selection = query::select_view_window(
            WindowInput {
                index: &index,
                store: &cut.store,
                scope: ctx.scope(),
                cut: cut.cut.projected_seq,
                candidates: &candidates,
                filter: &query.filter.predicate,
                sort: &query.sort,
                group_by: None,
                columns: &[],
                board: false,
                ranks: &BTreeMap::new(),
                overlay: &exact,
                after: after.map(|cursor| &cursor.last),
                limit: query.limit,
            },
            None,
            index.tags_bucketed().then_some(&tags),
        )
        .await?;
        let ids = selection
            .rows
            .iter()
            .map(|row| row.dense_id)
            .collect::<Vec<_>>();
        let planned = self
            .hydration_plan(ctx, cut, &ids, &exact, CardFields::List)
            .await?;
        let page = if let Some(cover_id) = cover_note {
            let cover_row = exact.values().find(|row| row.note_id == cover_id).cloned();
            let cover_row = match cover_row {
                Some(row) => Some(row),
                None => {
                    cut.store
                        .note_by_id(ctx.scope(), cut.cut.projected_seq, &cover_id)
                        .await?
                }
            };
            if let Some(row) = cover_row
                .filter(|row| row.lifecycle == Lifecycle::Active && row.parent_folder_id == entry)
            {
                Box::pin(self.folder_cover(ctx, cut, head, row)).await?
            } else {
                None
            }
        } else {
            None
        };
        let next = next_cursor(state, selection.has_more, &selection.rows);
        #[cfg(any(test, feature = "test-support"))]
        if page.is_some() {
            pause_after_read_payload(cut, ctx).await;
        }
        let permit = cut.live.try_read()?;
        ensure_active_head(&permit, head)?;
        let mut rows = Vec::new();
        for planned in planned.into_iter().flatten() {
            if let Some((metadata, row)) =
                planned.admit(&permit, ctx, query.lifecycle, false, &origins)?
                && let Ok(document) = metadata.listing(ctx.auth())
            {
                rows.push(NoteListCard {
                    document,
                    title: row.title,
                    tags: row.tags,
                    view_type: row.view_type,
                    path: row.path,
                });
            }
        }
        Ok(FolderPage {
            folder: FolderRef {
                space_id: ctx.scope().space_id.clone(),
                folder_id: entry,
            },
            page,
            children: cursor_page(state, head, rows, next),
            total: selection.total,
        })
    }

    async fn folder_cover(
        &self,
        ctx: &SpaceContext,
        cut: &PublishedCut,
        head: SpaceSeq,
        row: ProjectedNote,
    ) -> Result<Option<NoteSnapshot>, PortError> {
        // A folder move can change a head's path without changing its revision.
        // On a lagging cut, authorize the same placement as the children before
        // asking canonical for the content and its current/history checks.
        let placement = if cut.cut.projected_seq != head {
            let location = self
                .try_location(cut, &row.parent_folder_id)
                .await?
                .ok_or_else(stale)?;
            let permit = cut.live.try_read()?;
            ensure_active_head(&permit, head)?;
            let facts = recorded_facts(&permit, &row, &location);
            if location.trashed || ctx.auth().can_view_resource(&facts).is_err() {
                return Ok(None);
            }
            let mut path = location.display_path;
            if !path.is_empty() {
                path.push('/');
            }
            path.push_str(&row.slug);
            path.push_str(".md");
            Some((ctx.auth().visible_note_path(&facts, &path)?, facts))
        } else {
            None
        };
        let request = GetNote {
            note: row.note_id,
            revision: Some(row.rev_id),
            causal: CausalBasis::Await(Default::default()),
        };
        let mut snapshot = match self.canonical.get_note(ctx.clone(), request).await {
            Ok(snapshot) => snapshot,
            Err(PortError::Domain(
                DomainError::ResourceNotFound
                | DomainError::AccessDenied
                | DomainError::CrossSpaceTainted,
            )) => return Ok(None),
            Err(error) => return Err(error),
        };
        if let Some((path, facts)) = placement {
            let provenance = snapshot.provenance.as_mut().ok_or_else(stale)?;
            provenance.path = path;
            provenance.project = facts.project.clone();
            provenance.folder_page = true;
            snapshot.document = snapshot
                .document
                .with_projected_placement(facts, row.lifecycle)?;
            snapshot.fields = records::decode(&row.evaluated_fields_msgpack)?;
        }
        Ok(Some(snapshot))
    }

    async fn load_card_folders(
        &self,
        scope: &HistoryScope,
        cut: &PublishedCut,
        mut pending: BTreeSet<FolderId>,
    ) -> Result<BTreeMap<FolderId, CardFolder>, PortError> {
        let mut folders = BTreeMap::new();
        for _ in 0..=MAX_FOLDER_DEPTH {
            if pending.is_empty() {
                break;
            }
            let ids = std::mem::take(&mut pending).into_iter().collect::<Vec<_>>();
            for batch in ids.chunks(200) {
                let loaded = cut
                    .store
                    .card_folders(scope, cut.cut.projected_seq, batch)
                    .await?;
                if loaded.len() != batch.len() {
                    return Err(stale());
                }
                for (id, folder) in loaded {
                    if let Some(parent) = folder
                        .parent_folder_id
                        .as_ref()
                        .filter(|parent| !folders.contains_key(*parent))
                    {
                        pending.insert(parent.clone());
                    }
                    folders.insert(id, folder);
                }
            }
            pending.retain(|id| !folders.contains_key(id));
        }
        Ok(folders)
    }

    async fn hydration_plan(
        &self,
        ctx: &SpaceContext,
        cut: &PublishedCut,
        ids: &[u32],
        overlay: &BTreeMap<u32, ProjectedNote>,
        fields: CardFields,
    ) -> Result<Vec<Option<CardPlan>>, PortError> {
        let scope = ctx.scope();
        let preview = fields == CardFields::Preview;
        let mut remaining = MAX_BATCH_METADATA_BYTES;
        let mut base_ids = Vec::with_capacity(ids.len());
        for dense in ids {
            if let Some(row) = overlay.get(dense) {
                charge_card_metadata(&mut remaining, row, fields)?;
            } else {
                base_ids.push(*dense);
            }
        }
        let mut base = cut
            .store
            .hydrate_card_rows(
                scope,
                cut.cut.projected_seq,
                &base_ids,
                &mut remaining,
                fields,
            )
            .await?
            .into_iter();
        let mut rows = Vec::with_capacity(ids.len());
        for dense in ids {
            if let Some(row) = overlay.get(dense) {
                rows.push(Some(CardRow {
                    space_id: row.space_id.clone(),
                    note_id: row.note_id.clone(),
                    rev_id: row.rev_id.clone(),
                    parent_folder_id: row.parent_folder_id.clone(),
                    doc_class: row.doc_class,
                    memory_slot: row.memory_slot.clone(),
                    lifecycle: row.lifecycle,
                    content_digest: row.content_digest,
                    title: row.title.clone(),
                    slug: row.slug.clone(),
                    tags: if preview { Vec::new() } else { row_tags(row)? },
                    view_type: if preview {
                        None
                    } else {
                        crate::nota::first_view_type(&row.view_blocks_msgpack)?
                    },
                    preview: if preview {
                        row.preview.clone()
                    } else {
                        String::new()
                    },
                    path: String::new(),
                }));
            } else {
                rows.push(base.next().ok_or_else(stale)?);
            }
        }
        let pending = rows
            .iter()
            .flatten()
            .map(|row| row.parent_folder_id.clone())
            .collect::<BTreeSet<_>>();
        let folders = self.load_card_folders(scope, cut, pending).await?;
        rows.into_iter()
            .map(|row| {
                row.map(|row| CardPlan::new(row, &folders, preview, &mut remaining))
                    .transpose()
            })
            .collect()
    }

    pub(super) async fn hydrate_cards_at(
        &self,
        ctx: &SpaceContext,
        cut: &PublishedCut,
        ids: &[u32],
        overlay: &BTreeMap<u32, ProjectedNote>,
        expected_head: SpaceSeq,
        origins: &RevisionOrigins,
    ) -> Result<Vec<Option<NoteCard>>, PortError> {
        let fast_head_match = overlay.is_empty() && expected_head == cut.cut.projected_seq;
        if fast_head_match
            && let Some(cards) = cut
                .store
                .hydrate_current_cards(ctx.scope(), cut.cut.projected_seq, ids)
                .await?
        {
            let permit = self.await_admission(cut.live.read(&ctx.budget)).await?;
            ensure_active_head(&permit, expected_head)?;
            return cards
                .into_iter()
                .map(|card| {
                    let Some(card) = card else {
                        return Ok(None);
                    };
                    let Some(digest) = card.content_digest else {
                        return Ok(None);
                    };
                    let LiveNoteStatus::ActiveVisible(facts) =
                        permit.classify(ctx, &card.note_id, true, Default::default())?
                    else {
                        return Ok(None);
                    };
                    if card.doc_class != facts.class || card.lifecycle != Lifecycle::Active {
                        return Err(stale());
                    }
                    let path = if ctx.auth().can_access_space_wide(&facts.space.id) {
                        card.path
                    } else {
                        ctx.auth().visible_note_path(&facts, &card.path)?
                    };
                    let metadata = ClassifiedMetadata::from_canonical(
                        NoteRef {
                            space_id: ctx.scope().space_id.clone(),
                            note_id: card.note_id,
                        },
                        card.rev_id,
                        facts,
                        Lifecycle::Active,
                        digest,
                    )?;
                    Ok(ClassEgressFence::search_metadata(metadata, ctx.auth())
                        .ok()
                        .map(|document| NoteCard {
                            document,
                            title: card.title,
                            path,
                            preview: card.preview,
                        }))
                })
                .collect();
        }
        let planned = self
            .hydration_plan(ctx, cut, ids, overlay, CardFields::Preview)
            .await?;
        let permit = self.await_admission(cut.live.read(&ctx.budget)).await?;
        ensure_active_head(&permit, expected_head)?;
        planned
            .into_iter()
            .map(|plan| {
                let Some(plan) = plan else {
                    return Ok(None);
                };
                let Some((metadata, row)) =
                    plan.admit(&permit, ctx, LifecycleMask::Active, true, origins)?
                else {
                    return Ok(None);
                };
                Ok(ClassEgressFence::search_metadata(metadata, ctx.auth())
                    .ok()
                    .map(|document| NoteCard {
                        document,
                        title: row.title,
                        path: row.path,
                        preview: row.preview,
                    }))
            })
            .collect()
    }
}

struct CardPlan {
    row: CardRow,
    space_ability: bool,
    ancestors: Vec<FolderId>,
    project: Option<FolderId>,
    trashed: bool,
    write_locked: bool,
}

fn is_space_ability_parent(parent: Option<&FolderId>, slug: &str, root: &FolderId) -> bool {
    parent == Some(root)
        && notarium_syntax::unicode::lookup_key(slug)
            == notarium_syntax::ability::ABILITIES_FOLDER_SLUG
}

impl CardPlan {
    fn new(
        mut row: CardRow,
        folders: &BTreeMap<FolderId, CardFolder>,
        preview: bool,
        remaining: &mut usize,
    ) -> Result<Self, PortError> {
        let mut ancestors = Vec::new();
        let parent_folder = folders.get(&row.parent_folder_id).ok_or_else(stale)?;
        let project = if row.doc_class.is_space_service(
            parent_folder.parent_folder_id.is_none(),
            row.memory_slot
                .as_ref()
                .is_some_and(MemorySlotBinding::is_project),
        ) {
            None
        } else {
            parent_folder.project_folder_id.clone()
        };
        let mut trashed = false;
        let mut write_locked = false;
        let mut path = Vec::new();
        let mut parent = Some(&row.parent_folder_id);
        while let Some(id) = parent {
            if ancestors.len() > MAX_FOLDER_DEPTH || ancestors.contains(id) {
                return Err(DomainError::validation(ValidationReason::InvalidState).into());
            }
            let folder = folders.get(id).ok_or_else(stale)?;
            ancestors.push(id.clone());
            trashed |= folder.lifecycle != Lifecycle::Active;
            write_locked |= folder.write_locked;
            if row.path.is_empty() && folder.parent_folder_id.is_some() {
                path.push(folder.slug.as_str());
            }
            parent = folder.parent_folder_id.as_ref();
        }
        if row.path.is_empty() {
            if preview {
                // Receipt overlays don't have a SQL path prefix. The slug
                // was counted above, leaving the ancestors and ".md".
                let prefix = path.iter().map(|p| p.len() + 1).sum::<usize>();
                charge_metadata(remaining, prefix + 3)?;
            }
            path.reverse();
            path.push(&row.slug);
            row.path = format!("{}.md", path.join("/"));
        }
        Ok(Self {
            space_ability: row.doc_class == DocClass::Skill
                && is_space_ability_parent(
                    parent_folder.parent_folder_id.as_ref(),
                    &parent_folder.slug,
                    ancestors.last().ok_or_else(stale)?,
                ),
            row,
            ancestors,
            project,
            trashed,
            write_locked,
        })
    }

    fn admit(
        mut self,
        permit: &LiveReadPermit,
        ctx: &SpaceContext,
        mask: LifecycleMask,
        plain: bool,
        origins: &RevisionOrigins,
    ) -> Result<Option<(ClassifiedMetadata, CardRow)>, PortError> {
        let Some((current, live_cycle)) =
            current_facts(permit, ctx, &self.row.note_id, mask, plain)?
        else {
            return Ok(None);
        };
        let Some(digest) = self.row.content_digest else {
            return Ok(None);
        };
        let recorded = ResourceFacts {
            space: permit.space().clone(),
            class: self.row.doc_class,
            project: self.project,
            ancestor_folders: self.ancestors,
            space_ability: self.space_ability,
            folder_write_locked: self.write_locked,
            note: Some(self.row.note_id.clone()),
        };
        let lifecycle = if self.trashed {
            Lifecycle::Trashed
        } else {
            self.row.lifecycle
        };
        if !mask.includes(lifecycle) || (plain && recorded.class == DocClass::EncryptedNote) {
            return Ok(None);
        }
        if !ctx.auth().can_access_space_wide(&recorded.space.id) {
            let Ok(path) = ctx.auth().visible_note_path(&recorded, &self.row.path) else {
                return Ok(None);
            };
            self.row.path = path;
        }
        let mut metadata = ClassifiedMetadata::from_canonical(
            NoteRef {
                space_id: self.row.space_id.clone(),
                note_id: self.row.note_id.clone(),
            },
            self.row.rev_id.clone(),
            recorded,
            lifecycle,
            digest,
        )?;
        if let Some((original, lifecycle)) = origins.get(&self.row.rev_id) {
            metadata.bind_original(original.clone(), *lifecycle)?;
        }
        if metadata.bind_current(current, live_cycle).is_err() {
            return Ok(None);
        }
        Ok(Some((metadata, self.row)))
    }
}

#[cfg(any(test, feature = "test-support"))]
pub(super) async fn pause_after_read_payload(cut: &PublishedCut, ctx: &SpaceContext) {
    if let Some(slot) = cut.slot.upgrade() {
        slot.benchmark_pause
            .pause_at(
                super::benchmark::PausePoint::AfterReadPayload,
                None,
                &ctx.budget.cancellation,
            )
            .await;
    }
}

fn current_facts(
    permit: &LiveReadPermit,
    ctx: &SpaceContext,
    note: &NoteId,
    mask: LifecycleMask,
    plain: bool,
) -> Result<Option<(ResourceFacts, Lifecycle)>, PortError> {
    let result = match permit.classify(
        ctx,
        note,
        matches!(mask, LifecycleMask::Active),
        Default::default(),
    )? {
        LiveNoteStatus::ActiveVisible(facts) => Some((facts, Lifecycle::Active)),
        LiveNoteStatus::TrashedVisible(facts) => Some((facts, Lifecycle::Trashed)),
        LiveNoteStatus::EncryptedVisible {
            facts,
            effective_lifecycle,
        } if !plain => Some((facts, effective_lifecycle)),
        _ => None,
    };
    Ok(result.filter(|(_, lifecycle)| mask.includes(*lifecycle)))
}

// Charge receipt overlays for the same columns as derived card hydration.
fn charge_card_metadata(
    remaining: &mut usize,
    row: &ProjectedNote,
    fields: CardFields,
) -> Result<(), PortError> {
    charge_metadata(remaining, row.title.len())?;
    charge_metadata(remaining, row.slug.len())?;
    if let Some(slot) = &row.memory_slot {
        charge_metadata(remaining, encode_msgpack(slot)?.len())?;
    }
    if fields == CardFields::Preview {
        charge_metadata(remaining, row.preview.len())?;
    } else {
        charge_metadata(remaining, row.tags_msgpack.len())?;
        charge_metadata(remaining, row.raw_fields_msgpack.len())?;
        if fields == CardFields::List {
            charge_metadata(remaining, row.view_blocks_msgpack.len())?;
        }
    }
    Ok(())
}

fn row_tags(row: &ProjectedNote) -> Result<Vec<String>, PortError> {
    let inline: Vec<String> = records::decode(&row.tags_msgpack)?;
    let raw = records::note_raw_fields(row)?;
    Ok(records::effective_tags(&inline, raw.as_ref()))
}

fn recorded_facts(
    permit: &LiveReadPermit,
    note: &ProjectedNote,
    location: &records::FolderLocation,
) -> ResourceFacts {
    ResourceFacts {
        space: permit.space().clone(),
        class: note.doc_class,
        project: location.note_project(note.doc_class, note.memory_slot.as_ref()),
        ancestor_folders: location.ids.clone(),
        space_ability: location.space_ability(note.doc_class),
        folder_write_locked: location.write_locked,
        note: Some(note.note_id.clone()),
    }
}

fn recorded_visible(
    permit: &LiveReadPermit,
    ctx: &SpaceContext,
    note: &ProjectedNote,
    location: &records::FolderLocation,
) -> bool {
    ctx.auth()
        .can_view_resource(&recorded_facts(permit, note, location))
        .is_ok()
}

pub(super) fn authorize_entry(
    permit: &LiveReadPermit,
    ctx: &SpaceContext,
    folder: &FolderId,
) -> Result<(), PortError> {
    ctx.check_current(permit.scope())?;
    let facts = permit
        .folder_facts(folder)
        .ok_or(DomainError::ResourceNotFound)?;
    ctx.auth()
        .check_folder_read(permit.space(), facts.project.as_ref())?
        .commit(ctx.auth());
    Ok(())
}

fn can_view_entry(
    permit: &LiveReadPermit,
    ctx: &SpaceContext,
    folder: &FolderId,
) -> Result<(), PortError> {
    ctx.check_current(permit.scope())?;
    let facts = permit
        .folder_facts(folder)
        .ok_or(DomainError::ResourceNotFound)?;
    ctx.auth()
        .can_view_folder(permit.space(), facts.project.as_ref())?;
    Ok(())
}

fn authorize_query(
    permit: &LiveReadPermit,
    ctx: &SpaceContext,
    root: &FolderId,
    requested: Option<&FolderId>,
    active_only: bool,
) -> Result<FolderId, PortError> {
    let grant = ctx
        .auth()
        .spaces()
        .get(&ctx.scope().space_id)
        .ok_or(DomainError::ResourceNotFound)?;
    let entry = query::entry_folder(grant, root, requested).clone();
    ctx.check_current(permit.scope())?;
    let facts = permit
        .active_folder_facts(&entry, active_only)
        .ok_or(DomainError::ResourceNotFound)?;
    ctx.auth()
        .check_folder_read(permit.space(), facts.project.as_ref())?
        .commit(ctx.auth());
    Ok(entry)
}

/// Read-only entry-folder visibility check for probes (`filter_live_visible`).
/// This helper does not mutate taint itself; callers commit boundary taint once
/// the probe result is admitted.
fn can_view_query_entry(
    permit: &LiveReadPermit,
    ctx: &SpaceContext,
    root: &FolderId,
    requested: Option<&FolderId>,
    active_only: bool,
) -> Result<FolderId, PortError> {
    let grant = ctx
        .auth()
        .spaces()
        .get(&ctx.scope().space_id)
        .ok_or(DomainError::ResourceNotFound)?;
    let entry = query::entry_folder(grant, root, requested).clone();
    ctx.check_current(permit.scope())?;
    let facts = permit
        .active_folder_facts(&entry, active_only)
        .ok_or(DomainError::ResourceNotFound)?;
    ctx.auth()
        .can_view_folder(permit.space(), facts.project.as_ref())?;
    Ok(entry)
}

/// On a lagging cut, a folder that is currently inside a pinned project may
/// have belonged to a different project (or been an ancestor above the pinned
/// project) at `cut.cut.projected_seq`. Only admit its projected posting list
/// when its recorded cut state already belonged to the pinned project.
pub(super) fn pinned_recorded_folder_matches_cut(
    cut: &PublishedCut,
    ctx: &SpaceContext,
    head: SpaceSeq,
    recorded: Option<&crate::derived::ProjectedFolder>,
    active_only: bool,
) -> bool {
    if cut.cut.projected_seq == head {
        return true;
    }
    let Some(pin) = ctx
        .auth()
        .spaces()
        .get(&cut.cut.scope.space_id)
        .and_then(|grant| grant.project_root.as_ref())
    else {
        return true;
    };
    let Some(recorded) = recorded else {
        return false;
    };
    if recorded.project_folder_id.as_ref() != Some(pin) {
        return false;
    }
    if active_only && recorded.norm_path_prefix.is_none() {
        return false;
    }
    true
}

pub(super) async fn pinned_folder_matches_cut(
    cut: &PublishedCut,
    ctx: &SpaceContext,
    head: SpaceSeq,
    folder: &FolderId,
    active_only: bool,
) -> Result<bool, PortError> {
    if cut.cut.projected_seq == head {
        return Ok(true);
    }
    let has_pin = ctx
        .auth()
        .spaces()
        .get(&cut.cut.scope.space_id)
        .is_some_and(|grant| grant.project_root.is_some());
    if !has_pin {
        return Ok(true);
    }
    let recorded = cut
        .store
        .folder_by_id(&cut.cut.scope, cut.cut.projected_seq, folder)
        .await?;
    Ok(pinned_recorded_folder_matches_cut(
        cut,
        ctx,
        head,
        recorded.as_ref(),
        active_only,
    ))
}

fn check_space_entry(
    permit: &LiveReadPermit,
    ctx: &SpaceContext,
    root: &FolderId,
    active_only: bool,
    mark_taint: bool,
) -> Result<(), PortError> {
    if mark_taint {
        authorize_query(permit, ctx, root, None, active_only).map(|_| ())
    } else {
        can_view_query_entry(permit, ctx, root, None, active_only).map(|_| ())
    }
}

pub(super) fn authorize_space_entry(
    permit: &LiveReadPermit,
    ctx: &SpaceContext,
    root: &FolderId,
    active_only: bool,
) -> Result<(), PortError> {
    check_space_entry(permit, ctx, root, active_only, true)
}

pub(super) fn can_view_space_entry(
    permit: &LiveReadPermit,
    ctx: &SpaceContext,
    root: &FolderId,
    active_only: bool,
) -> Result<(), PortError> {
    check_space_entry(permit, ctx, root, active_only, false)
}

pub(super) fn can_view_active(
    permit: &LiveReadPermit,
    ctx: &SpaceContext,
    note: &NoteId,
) -> Result<(), PortError> {
    let LiveNoteStatus::ActiveVisible(facts) =
        permit.classify(ctx, note, true, Default::default())?
    else {
        return Err(DomainError::ResourceNotFound.into());
    };
    ctx.auth().can_view_resource(&facts)?;
    Ok(())
}

pub(super) fn ensure_active(
    permit: &LiveReadPermit,
    ctx: &SpaceContext,
    note: &NoteId,
) -> Result<(), PortError> {
    let LiveNoteStatus::ActiveVisible(facts) =
        permit.classify(ctx, note, true, Default::default())?
    else {
        return Err(DomainError::ResourceNotFound.into());
    };
    ctx.auth().check_read(&facts)?.commit(ctx.auth());
    Ok(())
}

fn authorize_notes(
    permit: &LiveReadPermit,
    ctx: &SpaceContext,
    root: &FolderId,
    query: &NoteQuery,
) -> Result<FolderId, PortError> {
    authorize_query(
        permit,
        ctx,
        root,
        query.folder.as_ref(),
        matches!(query.lifecycle, LifecycleMask::Active),
    )
}

fn ensure_active_head(permit: &LiveReadPermit, head: SpaceSeq) -> Result<(), PortError> {
    // Catalog lifecycle transitions preserve the command sequence.
    if permit.space().lifecycle != SpaceLifecycle::Active {
        return Err(DomainError::ResourceNotFound.into());
    }
    if permit.head() != head {
        return Err(stale());
    }
    Ok(())
}

const VISIBILITY_BATCH: usize = 32;

/// A pinned Space skill can move under a different project. Check the pins
/// before both the equal-head and change-journal shortcuts.
async fn verify_keeper_pins(
    index: &IndexView,
    cut: &PublishedCut,
    ctx: &SpaceContext,
    mut permit: LiveReadPermit,
    bitmap: &mut Bitmap,
    lifecycle: LifecycleMask,
) -> Result<LiveReadPermit, PortError> {
    let auth = ctx.auth();
    let space = &ctx.scope().space_id;
    if !matches!(auth.kind(), PrincipalKind::Keeper(_)) || auth.readonly_abilities_in_project_only()
    {
        return Ok(permit);
    }
    let Some(project) = auth
        .spaces()
        .get(space)
        .and_then(|grant| grant.project_root.as_ref())
    else {
        return Ok(permit);
    };
    let head = permit.head();
    let seq = cut.cut.projected_seq;
    let mut pins = auth.readonly_abilities().iter();
    loop {
        let mut parents = Vec::new();
        for pin in pins.by_ref().take(VISIBILITY_BATCH) {
            if &pin.space_id != space {
                continue;
            }
            let Some(dense) = index
                .dense_id(&pin.note_id)
                .filter(|id| bitmap.contains(*id))
            else {
                continue;
            };
            let header = index.note_header(dense).ok_or_else(stale)?;
            if header.doc_class != DocClass::Skill {
                continue;
            }
            if current_facts(&permit, ctx, &pin.note_id, lifecycle, true)?.is_none() {
                bitmap.remove(dense);
            } else if seq != head {
                // A move out of a sibling project must not expose that project's
                // old links while the published cut still precedes the move.
                let id = index
                    .folder_id_str(header.parent_dense_folder_id)
                    .ok_or_else(stale)?;
                parents.push((dense, FolderId::parse(id)?));
            }
        }
        if parents.is_empty() && pins.len() == 0 {
            return Ok(permit);
        }
        drop(permit);
        if !parents.is_empty() {
            let ids = parents.iter().map(|(_, id)| id.clone()).collect::<Vec<_>>();
            let folders = cut.store.card_folders(ctx.scope(), seq, &ids).await?;
            for (dense, id) in parents {
                let folder = folders.get(&id).ok_or_else(stale)?;
                let admitted = match &folder.project_folder_id {
                    Some(owner) => owner == project,
                    None => is_space_ability_parent(
                        folder.parent_folder_id.as_ref(),
                        &folder.slug,
                        &cut.root_folder_id,
                    ),
                };
                if !admitted {
                    bitmap.remove(dense);
                }
            }
        }
        permit = next_visibility_batch(cut, ctx, head).await?;
    }
}

pub(super) type RevisionOrigins = BTreeMap<RevisionId, (ResourceFacts, Lifecycle)>;

fn origin_visible(ctx: &SpaceContext, (facts, lifecycle): &(ResourceFacts, Lifecycle)) -> bool {
    *lifecycle != Lifecycle::Purged && ctx.auth().can_view_resource(facts).is_ok()
}

/// Check historical placements before returning rows or deriving edges.
/// Link pages check live visibility per endpoint and need no full rescan.
pub(super) async fn recorded_bitmap(
    engine: &ProjectionEngine,
    index: &IndexView,
    cut: &PublishedCut,
    ctx: &SpaceContext,
    mut permit: LiveReadPermit,
    mut bitmap: Bitmap,
    lifecycle: LifecycleMask,
) -> Result<(Bitmap, LiveReadPermit, RevisionOrigins), PortError> {
    let head = permit.head();
    let mut origins = RevisionOrigins::new();
    if cut.cut.projected_seq < permit.required_erasure_seq() {
        return Err(stale());
    }
    permit = verify_keeper_pins(index, cut, ctx, permit, &mut bitmap, lifecycle).await?;
    if head == cut.cut.projected_seq || bitmap.is_empty() {
        return Ok((bitmap, permit, origins));
    }
    // An edit after a folder move makes the projected revision historical.
    // Filter before counting, paging or deriving edges. Carry the original
    // assignment into cards for subsequent authorization by a narrower reader.
    let deadline = tokio::time::Instant::now() + ctx.budget.remaining;
    let remaining_projection_ctx = |engine: &ProjectionEngine, ctx: &SpaceContext| {
        let mut projection = engine.projection_context_for(ctx);
        projection.budget.remaining =
            deadline.saturating_duration_since(tokio::time::Instant::now());
        projection
    };
    let mut live = Some(permit);
    let fast_changed = {
        let permit = live.as_ref().expect("live permit held");
        if let Some(revisions) = permit.revisions_since(cut.cut.projected_seq) {
            if bitmap.cardinality() < revisions.len() as u64 {
                // A link page can be much smaller than the pending journal.
                let mut changed = BTreeSet::new();
                for dense in bitmap.iter() {
                    let note = index.note_id(index.dense(dense))?;
                    if !permit.revision_unchanged_since(&note, cut.cut.projected_seq) {
                        changed.insert(note);
                    }
                }
                Some(changed)
            } else {
                Some(
                    revisions
                        .filter(|note| index.dense_id(note).is_some_and(|id| bitmap.contains(id)))
                        .cloned()
                        .collect::<BTreeSet<_>>(),
                )
            }
        } else if bitmap.cardinality() <= 200 {
            // Bounded direct check avoids scanning change_log for small cuts.
            let mut changed = BTreeSet::new();
            for dense in bitmap.iter() {
                changed.insert(index.note_id(index.dense(dense))?);
            }
            Some(changed)
        } else {
            None
        }
    };
    let changed = match fast_changed {
        Some(changed) => changed,
        None => {
            drop(live.take());
            let mut changed = BTreeSet::new();
            let mut after = cut.cut.projected_seq;
            loop {
                if ctx.budget.cancellation.is_cancelled() {
                    return Err(cancelled_not_committed(
                        "recorded_bitmap",
                        "caller cancelled",
                    ));
                }
                let projection = remaining_projection_ctx(engine, ctx);
                if projection.budget.remaining.is_zero() {
                    return Err(deadline_not_committed(
                        "recorded_bitmap",
                        "caller deadline exhausted",
                    ));
                }
                let (page, next) = engine
                    .canonical
                    .read_projection_superseded_notes_page(
                        &projection,
                        ctx.scope(),
                        cut.cut.projected_seq,
                        head,
                        after,
                        4_096,
                    )
                    .await?;
                for note in page {
                    if index.dense_id(&note).is_some_and(|id| bitmap.contains(id)) {
                        changed.insert(note);
                    }
                }
                let Some(next_seq) = next else {
                    break;
                };
                after = next_seq;
            }
            changed
        }
    };
    if !changed.is_empty() {
        drop(live.take());
        // Canonical storage bounds history walks within each request.
        for ids in changed.into_iter().collect::<Vec<_>>().chunks(200) {
            let projection = remaining_projection_ctx(engine, ctx);
            let rows = engine
                .canonical
                .read_projection_revision_origins(
                    &projection,
                    ctx.scope(),
                    cut.cut.projected_seq,
                    ids.to_vec(),
                )
                .await?;
            for (revision, origin) in rows {
                if !origin_visible(ctx, &origin) {
                    let note = origin.0.note.as_ref().ok_or_else(stale)?;
                    bitmap.remove(index.dense_id(note).ok_or_else(stale)?);
                }
                // A rank-only overlay can select this very revision again.
                origins.insert(revision, origin);
            }
        }
    }
    let permit = match live {
        Some(permit) => permit,
        None => next_visibility_batch(cut, ctx, head).await?,
    };
    Ok((bitmap, permit, origins))
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn current_bitmap(
    engine: &ProjectionEngine,
    index: &IndexView,
    cut: &PublishedCut,
    ctx: &SpaceContext,
    permit: LiveReadPermit,
    bitmap: Bitmap,
    lifecycle: LifecycleMask,
    plain_only: bool,
) -> Result<(Bitmap, LiveReadPermit, RevisionOrigins), PortError> {
    let (mut bitmap, mut permit, origins) =
        recorded_bitmap(engine, index, cut, ctx, permit, bitmap, lifecycle).await?;
    let head = permit.head();
    if head == cut.cut.projected_seq || bitmap.is_empty() {
        return Ok((bitmap, permit, origins));
    }
    // Re-seek the bounded journal on each permit. Its range iterator skips
    // the already checked prefix without cloning identities or visiting it.
    let mut offset = 0;
    loop {
        let remaining = {
            let Some(changes) = permit.note_changes_since(cut.cut.projected_seq) else {
                break;
            };
            let remaining = changes.len().saturating_sub(offset);
            for note in changes.skip(offset).take(VISIBILITY_BATCH) {
                if let Some(dense) = index.dense_id(note).filter(|id| bitmap.contains(*id))
                    && current_facts(&permit, ctx, note, lifecycle, plain_only)?.is_none()
                {
                    bitmap.remove(dense);
                }
            }
            remaining
        };
        if remaining <= VISIBILITY_BATCH {
            return Ok((bitmap, permit, origins));
        }
        offset += VISIBILITY_BATCH;
        drop(permit);
        permit = next_visibility_batch(cut, ctx, head).await?;
    }
    let mut allowed = Bitmap::new();
    let mut ids = bitmap_ids(bitmap).peekable();
    loop {
        for dense in ids.by_ref().take(VISIBILITY_BATCH) {
            let note = index.note_id(index.dense(dense))?;
            if current_facts(&permit, ctx, &note, lifecycle, plain_only)?.is_some() {
                allowed.add(dense);
            }
        }
        if ids.peek().is_none() {
            return Ok((allowed, permit, origins));
        }
        drop(permit);
        permit = next_visibility_batch(cut, ctx, head).await?;
    }
}

// Materializing live ancestry is bounded by folder depth per note. No permit
// or borrowed journal iterator remains held while a reader yields to a writer.
async fn next_visibility_batch(
    cut: &PublishedCut,
    ctx: &SpaceContext,
    head: SpaceSeq,
) -> Result<LiveReadPermit, PortError> {
    tokio::task::yield_now().await;
    // The same handle validates its history and lease epoch on each acquisition.
    let permit = cut.live.read(&ctx.budget).await?;
    ctx.check_current(permit.scope())?;
    if permit.space().lifecycle != SpaceLifecycle::Active {
        return Err(DomainError::ResourceNotFound.into());
    }
    if permit.head() != head || cut.cut.projected_seq < permit.required_erasure_seq() {
        return Err(stale());
    }
    Ok(permit)
}

fn cursor_page<T>(
    state: &ReadState,
    canonical_seq: SpaceSeq,
    rows: Vec<T>,
    next: Option<KeysetCursor>,
) -> CursorPage<T> {
    CursorPage {
        items: rows,
        next,
        scope: state.read.cut.scope.clone(),
        canonical_seq,
        projected_seq: state.read.cut.projected_seq,
        incomplete: state.incomplete,
        diagnostics: Vec::new(),
    }
}

fn next_cursor(state: &ReadState, more: bool, rows: &[query::SelectedRow]) -> Option<KeysetCursor> {
    rows.last().filter(|_| more).map(|last| KeysetCursor {
        version: 1,
        scope: state.read.cut.scope.clone(),
        fingerprint: state.read.fingerprint,
        effective_read: state.read.id.clone(),
        generation: state.read.cut.generation,
        base_cut: state.read.cut.projected_seq,
        last: last.tuple.clone(),
    })
}

impl ViewGraphPort for ProjectionEngine {
    fn query_view(
        &self,
        ctx: SpaceContext,
        request: ReadRequest<ViewQuery>,
    ) -> PortFuture<'_, ViewResult> {
        Box::pin(async move {
            within_budget(&ctx, async {
                match request {
                    ReadRequest::Open { query, causal } => {
                        for attempt in 0..3 {
                            let staged = ctx.with_staged_taint();
                            let attempt_result: Result<ViewResult, PortError> = async {
                                let state = self
                                    .open_read(&staged, RetainedQuery::View(query.clone()), &causal)
                                    .await?;
                                let result = self.view_page(&staged, &state, &query, None).await?;
                                let (_live, _admission) = self
                                    .finalize_delivery(
                                        &state.cut.live,
                                        &staged.budget,
                                        super::DeliveryAdmission::Generation(
                                            state.read.cut.generation,
                                        ),
                                        Some(result.rows.canonical_seq),
                                    )
                                    .await?;
                                if result.rows.next.is_some() {
                                    self.reads.insert(state)?;
                                }
                                Ok(result)
                            }
                            .await;
                            match attempt_result {
                                Err(error) if attempt < 2 && registration_gap(&error) => continue,
                                result => return finish_staged_boundary(&ctx, &staged, result),
                            }
                        }
                        unreachable!("retry loop always returns on attempt 2")
                    }
                    ReadRequest::Continue { cursor } => {
                        let pre_permit = self
                            .preauthorize_projection_read(&ctx, |permit| {
                                can_view_space_entry(permit, &ctx, permit.root_folder_id(), true)
                            })
                            .await?;
                        // Phase 0 (zero taint): validate pure caller-side cursor scope/version
                        // before staging Space-boundary taint or probing retained-read state.
                        ctx.scope().check(&cursor.scope)?;
                        if cursor.version != 1 {
                            return Err(DomainError::validation(
                                ValidationReason::CursorScopeMismatch,
                            )
                            .into());
                        }
                        let Some(permit) = pre_permit else {
                            return Err(DomainError::validation(ValidationReason::NotReady).into());
                        };
                        let space = permit.space().clone();
                        drop(permit);
                        let staged = ctx.with_staged_taint();
                        let res: Result<ViewResult, PortError> = async {
                            staged
                                .auth()
                                .check_space_boundary(&space)?
                                .commit(staged.auth());
                            let state = self.reads.get(&cursor, &staged)?;
                            let RetainedQuery::View(query) = &state.query else {
                                return Err(stale());
                            };
                            let result = self
                                .view_page(&staged, &state, query, Some(&cursor))
                                .await?;
                            let (_live, _admission) = self
                                .finalize_delivery(
                                    &state.cut.live,
                                    &staged.budget,
                                    super::DeliveryAdmission::Continuation,
                                    Some(result.rows.canonical_seq),
                                )
                                .await?;
                            Ok(result)
                        }
                        .await;
                        finish_staged_boundary(&ctx, &staged, res)
                    }
                }
            })
            .await
        })
    }

    fn move_board_card(
        &self,
        ctx: SpaceContext,
        request: Mutation<MoveBoardCard>,
    ) -> PortFuture<'_, Committed<BoardMoveResult>> {
        Box::pin(self.canonical.move_board_card(ctx, request))
    }

    fn query_graph(&self, ctx: SpaceContext, request: GraphQuery) -> PortFuture<'_, GraphResult> {
        Box::pin(async move { within_budget(&ctx, self.run_graph(&ctx, request)).await })
    }
}

impl ProjectionEngine {
    pub fn list_notes(
        &self,
        ctx: SpaceContext,
        request: ReadRequest<NoteQuery>,
    ) -> PortFuture<'_, FolderPage> {
        Box::pin(async move {
            within_budget(&ctx, async {
                match request {
                    ReadRequest::Open { query, causal } => {
                        for attempt in 0..3 {
                            let staged = ctx.with_staged_taint();
                            let attempt_result: Result<FolderPage, PortError> = async {
                                let state = self
                                    .open_read(
                                        &staged,
                                        RetainedQuery::Notes(query.clone()),
                                        &causal,
                                    )
                                    .await?;
                                let result = self.notes_page(&staged, &state, &query, None).await?;
                                let (_live, _admission) = self
                                    .finalize_delivery(
                                        &state.cut.live,
                                        &staged.budget,
                                        super::DeliveryAdmission::Generation(
                                            state.read.cut.generation,
                                        ),
                                        Some(result.children.canonical_seq),
                                    )
                                    .await?;
                                if result.children.next.is_some() {
                                    self.reads.insert(state)?;
                                }
                                Ok(result)
                            }
                            .await;
                            match attempt_result {
                                Err(error) if attempt < 2 && registration_gap(&error) => continue,
                                result => return finish_staged_boundary(&ctx, &staged, result),
                            }
                        }
                        unreachable!("retry loop always returns on attempt 2")
                    }
                    ReadRequest::Continue { cursor } => {
                        let pre_permit = self
                            .preauthorize_projection_read(&ctx, |permit| {
                                can_view_space_entry(permit, &ctx, permit.root_folder_id(), false)
                            })
                            .await?;
                        // Phase 0 (zero taint): validate pure caller-side cursor scope/version
                        // before staging Space-boundary taint or probing retained-read state.
                        ctx.scope().check(&cursor.scope)?;
                        if cursor.version != 1 {
                            return Err(DomainError::validation(
                                ValidationReason::CursorScopeMismatch,
                            )
                            .into());
                        }
                        let Some(permit) = pre_permit else {
                            return Err(DomainError::validation(ValidationReason::NotReady).into());
                        };
                        let space = permit.space().clone();
                        drop(permit);
                        let staged = ctx.with_staged_taint();
                        let res: Result<FolderPage, PortError> = async {
                            staged
                                .auth()
                                .check_space_boundary(&space)?
                                .commit(staged.auth());
                            let state = self.reads.get(&cursor, &staged)?;
                            let RetainedQuery::Notes(query) = &state.query else {
                                return Err(stale());
                            };
                            let result = self
                                .notes_page(&staged, &state, query, Some(&cursor))
                                .await?;
                            let (_live, _admission) = self
                                .finalize_delivery(
                                    &state.cut.live,
                                    &staged.budget,
                                    super::DeliveryAdmission::Continuation,
                                    Some(result.children.canonical_seq),
                                )
                                .await?;
                            Ok(result)
                        }
                        .await;
                        finish_staged_boundary(&ctx, &staged, res)
                    }
                }
            })
            .await
        })
    }
}

#[derive(Clone)]
pub struct ProjectedNoteReadPort(Arc<ProjectionEngine>);

impl ProjectedNoteReadPort {
    pub fn new(engine: Arc<ProjectionEngine>) -> Self {
        Self(engine)
    }
}

impl NoteReadPort for ProjectedNoteReadPort {
    fn resolve_folder_path(
        &self,
        ctx: SpaceContext,
        base: Option<FolderId>,
        path: String,
    ) -> PortFuture<'_, Option<FolderSnapshot>> {
        Box::pin(self.0.canonical.resolve_folder_path(ctx, base, path))
    }

    fn list_child_folders(
        &self,
        ctx: SpaceContext,
        request: notarium_core::ports::ChildFoldersRequest,
    ) -> PortFuture<'_, ChildFolders> {
        Box::pin(self.0.canonical.list_child_folders(ctx, request))
    }

    fn note_claims_authored_link(
        &self,
        ctx: SpaceContext,
        note: NoteId,
        revision: Option<RevisionId>,
        authored_name: String,
    ) -> PortFuture<'_, bool> {
        Box::pin(
            self.0
                .canonical
                .note_claims_authored_link(ctx, note, revision, authored_name),
        )
    }

    fn space_schema_snapshot(
        &self,
        ctx: SpaceContext,
        revision: Option<RevisionId>,
    ) -> PortFuture<'_, SpaceSchemaSnapshot> {
        Box::pin(self.0.canonical.space_schema_snapshot(ctx, revision))
    }

    fn project_bootstrap_snapshot(
        &self,
        ctx: SpaceContext,
        project: FolderRef,
        children_limit: PageLimit,
    ) -> PortFuture<'_, ProjectBootstrapSnapshot> {
        Box::pin(
            self.0
                .canonical
                .project_bootstrap_snapshot(ctx, project, children_limit),
        )
    }

    fn project_note_counts(
        &self,
        ctx: SpaceContext,
        project: FolderRef,
        causal: CausalBasis,
        expected_folder_cut: Option<SpaceSeq>,
    ) -> PortFuture<'_, ProjectNoteCounts> {
        Box::pin(
            self.0
                .project_counts(ctx, project, causal, expected_folder_cut),
        )
    }

    fn get_note(&self, ctx: SpaceContext, request: GetNote) -> PortFuture<'_, NoteSnapshot> {
        Box::pin(self.0.canonical.get_note(ctx, request))
    }
    fn get_note_metadata(
        &self,
        ctx: SpaceContext,
        request: GetNote,
    ) -> PortFuture<'_, NoteMetadataSnapshot> {
        Box::pin(self.0.canonical.get_note_metadata(ctx, request))
    }
    fn get_note_metadata_batch(
        &self,
        ctx: SpaceContext,
        requests: Vec<GetNote>,
    ) -> PortFuture<'_, Vec<Option<ClassifiedMetadata>>> {
        Box::pin(self.0.canonical.get_note_metadata_batch(ctx, requests))
    }
    fn list_notes(
        &self,
        ctx: SpaceContext,
        request: ReadRequest<NoteQuery>,
    ) -> PortFuture<'_, FolderPage> {
        self.0.list_notes(ctx, request)
    }
    fn recent_activity(
        &self,
        ctx: SpaceContext,
        request: ChangeRead,
    ) -> PortFuture<'_, ChangeReadResult> {
        Box::pin(self.0.canonical.recent_activity(ctx, request))
    }
    fn read_changes(
        &self,
        ctx: SpaceContext,
        request: ChangeRead,
    ) -> PortFuture<'_, ChangeReadResult> {
        Box::pin(self.0.canonical.read_changes(ctx, request))
    }
}

impl PublishedCut {
    pub(super) async fn try_location_at(
        &self,
        seq: SpaceSeq,
        folder: &FolderId,
    ) -> Result<Option<records::FolderLocation>, PortError> {
        let mut folders = records::FolderCatalog::default();
        let mut next = Some(folder.clone());
        while let Some(id) = next {
            if folders.rows.len() > MAX_FOLDER_DEPTH || folders.rows.contains_key(&id) {
                return Ok(None);
            }
            let Some(row) = self.store.folder_by_id(&self.cut.scope, seq, &id).await? else {
                return Ok(None);
            };
            next = row.parent_folder_id.clone();
            folders.rows.insert(id, row);
        }
        folders.location(folder).map(Some)
    }
}

struct FolderScope {
    project: Option<FolderId>,
    descendants: Vec<FolderId>,
}

struct Snapshot {
    cut: SnapshotCut,
    published: Arc<PublishedCut>,
    canonical: notarium_canonical::CanonicalStore,
    authority: ServiceAuthority,
    request_deadline: Instant,
    index: IndexView,
    visible: Bitmap,
    ctx: SpaceContext,
    live: LiveSpaceHandle,
    expires: Instant,
}

impl Snapshot {
    fn project_pin(&self) -> Option<&FolderId> {
        self.ctx
            .auth()
            .spaces()
            .get(&self.cut.scope.space_id)
            .and_then(|grant| grant.project_root.as_ref())
    }

    fn check_entry(&self, permit: &LiveReadPermit, folder: &FolderId) -> Result<(), PortError> {
        authorize_entry(permit, &self.ctx, folder)
    }

    fn remaining(&self) -> Result<Duration, PortError> {
        let now = Instant::now();
        if self.expires <= now {
            return Err(stale());
        }
        let remaining = self
            .request_deadline
            .min(self.expires)
            .saturating_duration_since(now);
        if self.ctx.budget.cancellation.is_cancelled() {
            return Err(cancelled_not_committed(
                "structural_snapshot",
                "caller cancelled",
            ));
        }
        if remaining.is_zero() {
            return Err(deadline_not_committed(
                "structural_snapshot",
                "caller deadline exhausted",
            ));
        }
        Ok(remaining)
    }

    async fn within_request<T>(
        &self,
        task: impl std::future::Future<Output = Result<T, PortError>>,
    ) -> Result<T, PortError> {
        let mut ctx = self.ctx.clone();
        ctx.budget.remaining = self.remaining()?;
        let result = within_budget(&ctx, task).await?;
        self.remaining()?;
        Ok(result)
    }

    fn budget(&self) -> Result<CallBudget, PortError> {
        let mut budget = self.ctx.budget.clone();
        budget.remaining = self.remaining()?;
        Ok(budget)
    }

    async fn read_live(&self) -> Result<LiveReadPermit, PortError> {
        let permit = self.live.read(&self.budget()?).await?;
        if self.cut.projected_seq < permit.required_erasure_seq() {
            return Err(stale());
        }
        Ok(permit)
    }

    fn maintenance(&self) -> Result<MaintenanceContext, PortError> {
        Ok(MaintenanceContext {
            authority: self.authority.clone(),
            budget: self.budget()?,
        })
    }

    async fn historical_descendants(
        &self,
        folder: &FolderId,
        pinned: bool,
    ) -> Result<Vec<FolderId>, PortError> {
        let mut frontier = vec![folder.clone()];
        let mut descendants = BTreeSet::new();
        while !frontier.is_empty() {
            let mut children = Vec::new();
            for parents in frontier.chunks(200) {
                let rows = self
                    .canonical
                    .read_projection_folder_children_at_cut(
                        &self.maintenance()?,
                        &self.cut.scope,
                        self.cut.projected_seq,
                        parents,
                        pinned.then_some(&self.published.root_folder_id),
                    )
                    .await?;
                for child in rows {
                    if &child == folder || !descendants.insert(child.clone()) {
                        return Err(DomainError::validation(ValidationReason::InvalidState).into());
                    }
                    children.push(child);
                }
            }
            frontier = children;
        }
        Ok(descendants.into_iter().collect())
    }

    async fn folder_scope(
        &self,
        folder: &FolderId,
        include_children: bool,
    ) -> Result<FolderScope, PortError> {
        let space = {
            let permit = self.read_live().await?;
            self.check_entry(&permit, folder)?;
            permit.space().clone()
        };
        if self.index.dense_folder_id(folder).is_none() {
            return Err(DomainError::ResourceNotFound.into());
        }
        let pin = self.project_pin();
        let scope = {
            let derived = async {
                let location = self
                    .published
                    .try_location_at(self.cut.projected_seq, folder)
                    .await?
                    .filter(|location| !location.trashed)
                    .ok_or(DomainError::ResourceNotFound)?;
                self.ctx
                    .auth()
                    .can_view_folder(&space, location.project.as_ref())?;
                let descendants = if include_children {
                    self.published
                        .store
                        .active_descendants(
                            &self.cut.scope,
                            self.cut.projected_seq,
                            folder,
                            &location.norm_path,
                            pin,
                        )
                        .await?
                } else {
                    Vec::new()
                };
                Ok(FolderScope {
                    project: location.project,
                    descendants,
                })
            }
            .await;
            match derived {
                Err(PortError::Domain(DomainError::ValidationFailed { diagnostic }))
                    if diagnostic.reason == ValidationReason::CursorStale =>
                {
                    let (_, project) = self
                        .canonical
                        .read_projection_folder_ancestry_at_cut(
                            &self.maintenance()?,
                            &self.cut.scope,
                            self.cut.projected_seq,
                            folder,
                        )
                        .await?
                        .ok_or(DomainError::ResourceNotFound)?;
                    self.ctx.auth().can_view_folder(&space, project.as_ref())?;
                    let descendants = if include_children {
                        self.historical_descendants(folder, pin.is_some()).await?
                    } else {
                        Vec::new()
                    };
                    FolderScope {
                        project,
                        descendants,
                    }
                }
                result => result?,
            }
        };
        let permit = self.read_live().await?;
        self.check_entry(&permit, folder)?;
        Ok(scope)
    }

    async fn verify_filter_page(
        &self,
        page: Vec<u32>,
        predicate: &Predicate,
    ) -> Result<Bitmap, PortError> {
        let derived = self
            .published
            .store
            .hydrate_query_rows(&self.cut.scope, self.cut.projected_seq, &page)
            .await;
        match derived {
            Ok(rows) if rows.len() == page.len() => {
                let mut matches = Bitmap::new();
                let mut complete = true;
                for (row, expected) in rows.into_iter().zip(&page) {
                    let Some(row) = row.filter(|row| row.dense_id == *expected) else {
                        complete = false;
                        break;
                    };
                    if predicate.matches(&row.evaluated_fields()?) {
                        matches.add(row.dense_id);
                    }
                }
                if complete {
                    return Ok(matches);
                }
            }
            Err(PortError::Domain(DomainError::ValidationFailed { diagnostic }))
                if diagnostic.reason == ValidationReason::CursorStale => {}
            Err(error) => return Err(error),
            Ok(_) => {}
        }
        let notes = page
            .iter()
            .copied()
            .map(|dense| self.index.note_id(self.index.dense(dense)))
            .collect::<DomainResult<Vec<_>>>()?;
        let rows = self
            .canonical
            .read_projection_note_metadata_batch(
                &self.maintenance()?,
                &self.cut.scope,
                self.cut.projected_seq,
                notes,
            )
            .await?;
        let mut matches = Bitmap::new();
        for (note, row) in rows {
            if predicate.matches(&records::field_observations(&row, &self.published.fields)) {
                matches.add(self.index.dense_id(&note).ok_or_else(stale)?);
            }
        }
        Ok(matches)
    }

    fn live_permit(&self) -> DomainResult<LiveReadPermit> {
        let permit = self.live.try_read().map_err(|error| match error {
            PortError::Domain(domain) => domain,
            _ => DomainError::validation(ValidationReason::NotReady),
        })?;
        if self.cut.projected_seq < permit.required_erasure_seq() {
            return Err(DomainError::validation(ValidationReason::CursorStale));
        }
        Ok(permit)
    }

    fn live_node(&self, id: u32) -> DomainResult<bool> {
        let permit = self.live_permit()?;
        Ok(self.visible_under(&permit, id))
    }

    fn visible_under(&self, permit: &LiveReadPermit, id: u32) -> bool {
        if self.expires <= Instant::now()
            || permit.space().lifecycle != SpaceLifecycle::Active
            || !self.visible.contains(id)
        {
            return false;
        }
        // `self.visible` was verified against `self.cut.canonical_seq`; while
        // the Space head has not moved, membership is already authoritative.
        if permit.head() == self.cut.canonical_seq {
            return true;
        }
        self.index
            .note_id(self.index.dense(id))
            .ok()
            .is_some_and(|note| {
                // A retained synchronous snapshot cannot fetch a newly
                // historical placement. Reopen to admit that revision.
                (self
                    .ctx
                    .auth()
                    .can_access_space_wide(&self.cut.scope.space_id)
                    || permit.revision_unchanged_since(&note, self.cut.canonical_seq))
                    && ensure_active(permit, &self.ctx, &note).is_ok()
            })
    }

    fn live_edges<'a>(
        &'a self,
        id: u32,
        edges: impl Iterator<Item = u32> + Send + 'a,
    ) -> DomainResult<DenseNodeIter<'a>> {
        let permit = self.live_permit()?;
        if !self.visible_under(&permit, id) {
            return Err(DomainError::ResourceNotFound);
        }
        let verified_head = permit.head();
        if verified_head == self.cut.canonical_seq {
            drop(permit);
            return Ok(DenseNodeIter::from_iter(
                self.cut.generation,
                edges.filter(move |neighbor| {
                    self.visible.contains(*neighbor)
                        && self.live_edge_after_commit(id, *neighbor, verified_head)
                }),
            ));
        }
        let neighbors: Vec<u32> = edges
            .filter(|&neighbor| self.visible_under(&permit, neighbor))
            .collect();
        drop(permit);
        // Neighbors are verified eagerly under `live_permit()?` so write-lock
        // contention propagates `NotReady` instead of silently dropping edges.
        // Keep a fail-closed check on iteration so an iterator retained across
        // a subsequent trash mutation stops yielding edges.
        Ok(DenseNodeIter::from_iter(
            self.cut.generation,
            neighbors
                .into_iter()
                .filter(move |&neighbor| self.live_edge_after_commit(id, neighbor, verified_head)),
        ))
    }

    fn live_edge_after_commit(&self, focal: u32, adjacent: u32, verified_head: SpaceSeq) -> bool {
        if self.expires <= Instant::now() {
            return false;
        }
        self.live.try_read().is_ok_and(|permit| {
            permit.space().lifecycle == SpaceLifecycle::Active
                && self.cut.projected_seq >= permit.required_erasure_seq()
                && (permit.head() == verified_head
                    || (self.visible_under(&permit, focal)
                        && self.visible_under(&permit, adjacent)))
        })
    }

    fn live_bitmap_iter<'a>(
        &'a self,
        verified: Bitmap,
        verified_head: SpaceSeq,
        entry_folder: Option<FolderId>,
    ) -> DenseNodeIter<'a> {
        DenseNodeIter::from_iter(
            self.cut.generation,
            bitmap_ids(verified).filter(move |&id| {
                self.live_bitmap_item_after_commit(id, verified_head, entry_folder.as_ref())
            }),
        )
    }

    fn live_bitmap_item_after_commit(
        &self,
        id: u32,
        verified_head: SpaceSeq,
        entry_folder: Option<&FolderId>,
    ) -> bool {
        if self.expires <= Instant::now() {
            return false;
        }
        self.live.try_read().is_ok_and(|permit| {
            if self.cut.projected_seq < permit.required_erasure_seq()
                || permit.space().lifecycle != SpaceLifecycle::Active
            {
                return false;
            }
            if permit.head() == verified_head {
                return true;
            }
            if let Some(folder) = entry_folder
                && self.check_entry(&permit, folder).is_err()
            {
                return false;
            }
            self.visible_under(&permit, id)
        })
    }

    /// Filter a dense bitmap against the current live fence in bounded batches,
    /// waiting for brief writer holds instead of dropping hits under `try_read()`.
    async fn filter_bitmap_live(
        &self,
        mut rows: Bitmap,
        entry_folder: Option<&FolderId>,
    ) -> Result<(Bitmap, SpaceSeq), PortError> {
        const LIVE_BITMAP_BATCH: usize = 64;
        rows.and_inplace(&self.visible);
        'verify: loop {
            self.remaining()?;
            let mut permit = self.read_live().await?;
            if let Some(folder) = entry_folder {
                self.check_entry(&permit, folder)?;
            } else if permit.space().lifecycle != SpaceLifecycle::Active {
                return Err(DomainError::ResourceNotFound.into());
            }
            let head = permit.head();
            if head == self.cut.canonical_seq {
                return Ok((rows, head));
            }
            // In a retained project snapshot, suppress newly historical
            // entries once per batch instead of scanning the journal per ID.
            let scoped = !self
                .ctx
                .auth()
                .can_access_space_wide(&self.cut.scope.space_id);
            if scoped {
                let Some(changes) = permit.revisions_since(self.cut.canonical_seq) else {
                    return Err(stale());
                };
                for note in changes {
                    if let Some(id) = self.index.dense_id(note) {
                        rows.remove(id);
                    }
                }
                if permit.note_changes_since(self.cut.canonical_seq).is_some() {
                    return Ok((rows, head));
                }
            }
            // Fast path: when the bounded live change journal covers
            // `(self.cut.canonical_seq..=head]`, check only the changed notes in
            // `VISIBILITY_BATCH` slices instead of rescanning the full bitmap.
            if permit.note_changes_since(self.cut.canonical_seq).is_some() {
                let mut delta_verified = rows.clone();
                let mut offset = 0usize;
                let mut delta_completed = false;
                loop {
                    let remaining = {
                        let Some(changes) = permit.note_changes_since(self.cut.canonical_seq)
                        else {
                            break;
                        };
                        let remaining = changes.len().saturating_sub(offset);
                        for note in changes.skip(offset).take(VISIBILITY_BATCH) {
                            if let Some(dense) = self
                                .index
                                .dense_id(note)
                                .filter(|id| delta_verified.contains(*id))
                                && !self.visible_under(&permit, dense)
                            {
                                delta_verified.remove(dense);
                            }
                        }
                        remaining
                    };
                    if remaining <= VISIBILITY_BATCH {
                        delta_completed = true;
                        break;
                    }
                    offset += VISIBILITY_BATCH;
                    drop(permit);
                    tokio::task::yield_now().await;
                    self.remaining()?;
                    permit = self.read_live().await?;
                    if let Some(folder) = entry_folder {
                        self.check_entry(&permit, folder)?;
                    } else if permit.space().lifecycle != SpaceLifecycle::Active {
                        return Err(DomainError::ResourceNotFound.into());
                    }
                    if permit.head() != head {
                        continue 'verify;
                    }
                }
                if delta_completed {
                    return Ok((delta_verified, head));
                }
            }
            let mut verified = Bitmap::new();
            let mut next = Some(0u32);
            let mut batch_index = 0usize;
            while let Some(start) = next.take() {
                if batch_index > 0 {
                    drop(permit);
                    tokio::task::yield_now().await;
                    self.remaining()?;
                    permit = self.read_live().await?;
                    if let Some(folder) = entry_folder {
                        self.check_entry(&permit, folder)?;
                    } else if permit.space().lifecycle != SpaceLifecycle::Active {
                        return Err(DomainError::ResourceNotFound.into());
                    }
                    if permit.head() != head {
                        continue 'verify;
                    }
                }
                batch_index += 1;
                let mut raw = [0u32; LIVE_BITMAP_BATCH];
                let mut iter = rows.iter();
                iter.reset_at_or_after(start);
                let count = iter.next_many(&mut raw);
                if count == 0 {
                    break;
                }
                next = raw[count - 1].checked_add(1);
                for &id in &raw[..count] {
                    let note = self.index.note_id(self.index.dense(id))?;
                    if ensure_active(&permit, &self.ctx, &note).is_ok() {
                        verified.add(id);
                    }
                }
            }
            return Ok((verified, head));
        }
    }

    async fn validate_filter_live(&self, filter: &FieldFilterAstV1) -> Result<(), PortError> {
        let permit = self.read_live().await?;
        can_view_space_entry(&permit, &self.ctx, &self.published.root_folder_id, true)?;
        // Validate pure caller-side filter syntax before inspecting Space schema.
        filter.validate_declared(&BTreeMap::new())?;
        if let Err(err) = filter.validate_declared(&self.published.fields) {
            // Schema-disclosing `InvalidQuery` on a foreign Space must taint
            // the caller even when this snapshot is running in preflight mode.
            authorize_space_entry(&permit, &self.ctx, &self.published.root_folder_id, true)?;
            return Err(err.into());
        }
        Ok(())
    }

    async fn filter_notes_bitmap(
        &self,
        filter: &FieldFilterAstV1,
        exclude_space_service: bool,
    ) -> Result<Option<(Bitmap, SpaceSeq)>, PortError> {
        self.validate_filter_live(filter).await?;
        let all = matches!(&filter.predicate, Predicate::All(terms) if terms.is_empty());
        if all && !exclude_space_service {
            return Ok(None);
        }
        // Bound exact field verification to the requested population.
        let mut visible = std::borrow::Cow::Borrowed(&self.visible);
        if exclude_space_service {
            query::exclude_space_service(&self.index, visible.to_mut())?;
        }
        let matches = if all {
            visible.into_owned()
        } else {
            query::exact_filter_pages(&self.index, &visible, &filter.predicate, |page| {
                self.verify_filter_page(page, &filter.predicate)
            })
            .await?
        };
        Ok(Some(self.filter_bitmap_live(matches, None).await?))
    }

    async fn folder_subtree_bitmap(
        &self,
        folder: &FolderId,
    ) -> Result<(Bitmap, SpaceSeq), PortError> {
        let permit = self.read_live().await?;
        self.check_entry(&permit, folder)?;
        let lagged = permit.head() != self.cut.projected_seq;
        drop(permit);
        if lagged && self.project_pin().is_some() {
            self.folder_scope(folder, false).await?;
        }
        let id = self
            .index
            .dense_folder_id(folder)
            .ok_or(DomainError::ResourceNotFound)?;
        let mut rows = self
            .index
            .posting(&PostingKey::FolderSubtree(id))
            .map_err(|_| DomainError::ResourceNotFound)?;
        rows.and_inplace(&self.visible);
        // A Keeper may read individual Space skills outside its project.
        // A scoped folder query must never include those extra pins.
        if matches!(self.ctx.auth().kind(), PrincipalKind::Keeper(_))
            && let Some(pin) = self.project_pin()
        {
            rows.and_inplace(&query::project_notes(&self.index, pin)?);
        }
        self.filter_bitmap_live(rows, Some(folder)).await
    }
}

/// Stop at the visible limit or exhaustion. Otherwise release the live permit
/// before examining another batch of potentially hidden neighbors.
fn collect_neighbor_batch(
    edges: &mut impl Iterator<Item = u32>,
    found: &mut Vec<DenseNodeId>,
    end: usize,
    mut visible: impl FnMut(u32) -> Option<DenseNodeId>,
) -> bool {
    for _ in 0..VISIBILITY_BATCH {
        let Some(id) = edges.next() else { return true };
        if let Some(node) = visible(id) {
            found.push(node);
            if found.len() == end {
                return true;
            }
        }
    }
    false
}

#[test]
fn bounded_neighbor_pages_do_not_expand_the_rest_of_a_hub() {
    let generation = ProjectionGeneration::new(1).unwrap();
    let mut edges = 0..100_000;
    let mut found = Vec::new();
    while !collect_neighbor_batch(&mut edges, &mut found, 64, |id| {
        (id % 2 == 0).then(|| DenseNodeId::new(generation, id))
    }) {}
    assert_eq!(found.len(), 64);
    assert_eq!(edges.next(), Some(127));
}

/// Own the compressed posting while the consumer is suspended. Re-seek once
/// per small batch so that abandoning an iterator never expands its tail.
fn bitmap_ids(rows: Bitmap) -> impl Iterator<Item = u32> + Send {
    let mut next = Some(0);
    let mut buffer = [0; 64];
    let mut offset = 0;
    let mut count = 0;
    std::iter::from_fn(move || {
        if offset == count {
            let start = next.take()?;
            let mut iter = rows.iter();
            iter.reset_at_or_after(start);
            offset = 0;
            count = iter.next_many(&mut buffer);
            if count == 0 {
                return None;
            }
            next = buffer[count - 1].checked_add(1);
        }
        let id = buffer[offset];
        offset += 1;
        Some(id)
    })
}

impl StructuralSnapshot for Snapshot {
    fn cut(&self) -> &SnapshotCut {
        &self.cut
    }

    fn lookup(&self, note: &NoteId) -> DomainResult<Option<DenseNodeId>> {
        // Check the live fence and required_erasure_seq BEFORE inspecting the
        // shared Space-wide dense index so stale snapshots never distinguish
        // unauthorized or purged NoteIds from nonexistent ones.
        let permit = self.live_permit()?;
        let Some(id) = self.index.dense_id(note) else {
            return Ok(None);
        };
        Ok(self
            .visible_under(&permit, id)
            .then(|| self.index.dense(id)))
    }

    fn note_id(&self, node: DenseNodeId) -> DomainResult<NoteId> {
        if !self.live_node(node.index(self.cut.generation)?)? {
            return Err(DomainError::ResourceNotFound);
        }
        self.index.note_id(node)
    }

    fn doc_class(&self, node: DenseNodeId) -> DomainResult<DocClass> {
        let index = node.index(self.cut.generation)?;
        if !self.live_node(index)? {
            return Err(DomainError::ResourceNotFound);
        }
        self.index
            .note_header(index)
            .map(|header| header.doc_class)
            .ok_or(DomainError::ResourceNotFound)
    }

    fn folder_descendants<'a>(&'a self, folder: &'a FolderId) -> PortFuture<'a, Vec<FolderId>> {
        Box::pin(async move {
            self.within_request(async {
                let descendants = self.folder_scope(folder, true).await?.descendants;
                // Yield the live fence between batches. If a writer changes it,
                // revalidate the prefix under the new head before returning IDs.
                'verify: loop {
                    self.remaining()?;
                    let mut permit = self.read_live().await?;
                    self.check_entry(&permit, folder)?;
                    let head = permit.head();
                    let mut result = Vec::with_capacity(1 + descendants.len());
                    result.push(folder.clone());
                    // Both SQL and historical traversal already restrict
                    // children to the actor's project at the snapshot cut.
                    if head == self.cut.projected_seq {
                        result.extend(descendants);
                        return Ok(result);
                    }
                    for (i, batch) in descendants.chunks(VISIBILITY_BATCH).enumerate() {
                        if i > 0 {
                            drop(permit);
                            tokio::task::yield_now().await;
                            permit = self.read_live().await?;
                            self.check_entry(&permit, folder)?;
                            if permit.head() != head {
                                continue 'verify;
                            }
                        }
                        for child in batch {
                            if let Some(facts) = permit.folder_facts(child)
                                && self
                                    .ctx
                                    .auth()
                                    .can_view_folder(permit.space(), facts.project.as_ref())
                                    .is_ok()
                            {
                                result.push(child.clone());
                            }
                        }
                    }
                    return Ok(result);
                }
            })
            .await
        })
    }

    fn enclosing_project<'a>(&'a self, folder: &'a FolderId) -> PortFuture<'a, Option<FolderId>> {
        Box::pin(async move {
            self.within_request(async {
                let location = self.folder_scope(folder, false).await?;
                if let Some(project) = &location.project {
                    self.check_entry(&self.read_live().await?, project)?;
                }
                Ok(location.project)
            })
            .await
        })
    }

    fn filter_notes<'a>(
        &'a self,
        filter: &'a FieldFilterAstV1,
    ) -> PortFuture<'a, Option<DenseNodeIter<'a>>> {
        Box::pin(async move {
            self.within_request(async {
                let Some((verified, verified_head)) =
                    self.filter_notes_bitmap(filter, false).await?
                else {
                    return Ok(None);
                };
                Ok(Some(self.live_bitmap_iter(verified, verified_head, None)))
            })
            .await
        })
    }

    fn validate_filter<'a>(&'a self, filter: &'a FieldFilterAstV1) -> PortFuture<'a, ()> {
        Box::pin(async move { self.within_request(self.validate_filter_live(filter)).await })
    }

    fn folder_subtree<'a>(&'a self, folder: &'a FolderId) -> PortFuture<'a, DenseNodeIter<'a>> {
        Box::pin(async move {
            self.within_request(async {
                let (verified, verified_head) = self.folder_subtree_bitmap(folder).await?;
                Ok(self.live_bitmap_iter(verified, verified_head, Some(folder.clone())))
            })
            .await
        })
    }

    fn filter_note_set<'a>(
        &'a self,
        filter: &'a FieldFilterAstV1,
        exclude_space_service: bool,
    ) -> PortFuture<'a, Option<DenseNodeSet>> {
        Box::pin(async move {
            self.within_request(async {
                let Some((verified, _)) = self
                    .filter_notes_bitmap(filter, exclude_space_service)
                    .await?
                else {
                    return Ok(None);
                };
                Ok(Some(DenseNodeSet::PortableRoaring {
                    generation: self.cut.generation,
                    bytes: verified.serialize::<Portable>(),
                }))
            })
            .await
        })
    }

    fn folder_subtree_set<'a>(&'a self, folder: &'a FolderId) -> PortFuture<'a, DenseNodeSet> {
        Box::pin(async move {
            self.within_request(async {
                let (verified, _) = self.folder_subtree_bitmap(folder).await?;
                Ok(DenseNodeSet::PortableRoaring {
                    generation: self.cut.generation,
                    bytes: verified.serialize::<Portable>(),
                })
            })
            .await
        })
    }

    fn neighbor_page(
        &self,
        node: DenseNodeId,
        per_direction: PageLimit,
    ) -> PortFuture<'_, Vec<DenseNodeId>> {
        Box::pin(async move {
            self.within_request(async {
                let focal = node.index(self.cut.generation)?;
                let limit = usize::from(per_direction.get());
                'verify: loop {
                    let mut permit = self.read_live().await?;
                    if !self.visible_under(&permit, focal) {
                        return Err(DomainError::ResourceNotFound.into());
                    }
                    let head = permit.head();
                    let mut found = Vec::with_capacity(limit * 2);
                    for incoming in [false, true] {
                        let end = found.len() + limit;
                        let mut neighbors = self.index.neighbors(focal, incoming);
                        while !collect_neighbor_batch(&mut neighbors, &mut found, end, |id| {
                            self.visible_under(&permit, id)
                                .then(|| self.index.dense(id))
                        }) {
                            drop(permit);
                            tokio::task::yield_now().await;
                            permit = self.read_live().await?;
                            if permit.head() != head {
                                continue 'verify;
                            }
                            if !self.visible_under(&permit, focal) {
                                return Err(DomainError::ResourceNotFound.into());
                            }
                        }
                    }
                    return Ok(found);
                }
            })
            .await
        })
    }

    fn wait_ready(&self) -> PortFuture<'_, ()> {
        Box::pin(async move {
            self.within_request(async {
                let _permit = self.read_live().await?;
                Ok(())
            })
            .await
        })
    }

    fn outgoing(&self, node: DenseNodeId) -> DomainResult<DenseNodeIter<'_>> {
        let id = node.index(self.cut.generation)?;
        self.live_edges(id, self.index.outgoing(id))
    }

    fn incoming(&self, node: DenseNodeId) -> DomainResult<DenseNodeIter<'_>> {
        let id = node.index(self.cut.generation)?;
        self.live_edges(id, self.index.incoming(id))
    }
}

// A structural hydration may span several SQL or canonical pages. Keep
// a single result budget across the pages, including repeated positions.
fn append_cards(
    cards: &mut Vec<Option<NoteCard>>,
    batch: Vec<Option<NoteCard>>,
    remaining: &mut usize,
) -> Result<(), PortError> {
    for card in batch.iter().flatten() {
        charge_metadata(remaining, card.title.len())?;
        charge_metadata(remaining, card.path.len())?;
        charge_metadata(remaining, card.preview.len())?;
    }
    cards.extend(batch);
    Ok(())
}

impl StructuralReadPort for ProjectionEngine {
    fn acquire_snapshot(
        &self,
        ctx: SpaceContext,
        causal: CausalBasis,
    ) -> PortFuture<'_, Box<dyn StructuralSnapshot>> {
        Box::pin(async move {
            within_budget(&ctx, async {
                let staged = ctx.with_staged_taint();
                let res: Result<Box<dyn StructuralSnapshot>, PortError> = async {
                    let request_deadline = Instant::now()
                        .checked_add(staged.budget.remaining)
                        .ok_or_else(not_ready)?;
                    let cut = self.choose_read(&staged, &causal, None).await?.cut;
                    let index = self.open_index_async(&cut).await?;
                    let permit = self.await_admission(cut.live.read(&staged.budget)).await?;
                    can_view_space_entry(&permit, &staged, &cut.root_folder_id, true)?;
                    staged
                        .auth()
                        .check_space_boundary(permit.space())?
                        .commit(staged.auth());
                    let universe =
                        query::structural_universe(&index, permit.space(), staged.auth())?;
                    let (visible, permit, _) = self
                        .await_admission(current_bitmap(
                            self,
                            &index,
                            &cut,
                            &staged,
                            permit,
                            universe,
                            LifecycleMask::Active,
                            true,
                        ))
                        .await?;
                    let _admission = self
                        .admit_delivery(super::DeliveryAdmission::Generation(cut.cut.generation))?;
                    let mut snapshot_cut = cut.cut.clone();
                    snapshot_cut.canonical_seq = permit.head();
                    let expires = Instant::now()
                        .checked_add(self.reads.lifetime)
                        .ok_or_else(not_ready)?;
                    authorize_space_entry(&permit, &staged, &cut.root_folder_id, true)?;
                    let live = cut.live.clone();
                    let snapshot: Box<dyn StructuralSnapshot> = Box::new(Snapshot {
                        cut: snapshot_cut,
                        published: cut,
                        canonical: self.canonical.clone(),
                        authority: self.projection_context.authority.clone(),
                        request_deadline,
                        index,
                        visible,
                        ctx: ctx.clone(),
                        live,
                        expires,
                    });
                    Ok(snapshot)
                }
                .await;
                finish_staged_boundary(&ctx, &staged, res)
            })
            .await
        })
    }

    fn filter_live_visible<'a>(
        &'a self,
        ctx: &'a SpaceContext,
        notes: &'a [NoteId],
        placement: notarium_core::ports::NotePlacementFilter<'a>,
    ) -> PortFuture<'a, Vec<bool>> {
        Box::pin(async move {
            within_budget(ctx, async {
                if !ctx.auth().spaces().contains_key(&ctx.scope().space_id) {
                    return Err(DomainError::ResourceNotFound.into());
                }
                drop(self.admit_delivery(super::DeliveryAdmission::Current)?);
                let handle = self.live_handle_async(ctx.scope(), &ctx.budget).await?;
                let mut results = Vec::with_capacity(notes.len());
                let mut checked_head = None;
                let mut taint = notarium_core::auth::TaintScope::new(ctx.auth());
                loop {
                    {
                        let (permit, _admission) = self
                            .finalize_delivery(
                                &handle,
                                &ctx.budget,
                                super::DeliveryAdmission::Current,
                                None,
                            )
                            .await?;
                        can_view_space_entry(&permit, ctx, permit.root_folder_id(), true)?;
                        let boundary = ctx.auth().check_space_boundary(permit.space())?;
                        if checked_head != Some(permit.head()) {
                            results.clear();
                            taint = notarium_core::auth::TaintScope::new(ctx.auth());
                            checked_head = Some(permit.head());
                        }
                        taint.stage(boundary);
                        let Some(verified_placement) =
                            permit.prepare_placement_filter(ctx, placement, true)?
                        else {
                            return taint.finish(Ok(vec![false; notes.len()]));
                        };
                        for note in notes[results.len()..].iter().take(VISIBILITY_BATCH) {
                            match verified_placement.classify(note)? {
                                LiveNoteStatus::ActiveVisible(facts) => {
                                    taint.stage(ctx.auth().check_read(&facts)?);
                                    results.push(true);
                                }
                                _ => results.push(false),
                            }
                        }
                        if results.len() == notes.len() {
                            return taint.finish(Ok(results));
                        }
                    }
                    tokio::task::yield_now().await;
                }
            })
            .await
        })
    }

    fn hydrate(
        &self,
        ctx: SpaceContext,
        snapshot: SnapshotCut,
        notes: Vec<NoteId>,
    ) -> PortFuture<'_, Vec<Option<NoteCard>>> {
        Box::pin(async move {
            within_budget(&ctx, async {
                let started = Instant::now();
                if !ctx.auth().spaces().contains_key(&ctx.scope().space_id) {
                    return Err(DomainError::ResourceNotFound.into());
                }
                ctx.check_current(&snapshot.scope)?;
                drop(self.admit_delivery(super::DeliveryAdmission::Current)?);
                let staged = ctx.with_staged_taint();
                let res: Result<Vec<Option<NoteCard>>, PortError> = async {
                    // A retained cut can use canonical hydration while this
                    // Space is still binding the newly selected generation.
                    let fence = self.canonical.live_visibility_fence();
                    let live = self
                        .await_admission(fence.read_space(staged.scope(), &staged.budget))
                        .await?;
                    let head = {
                        let permit = self.await_admission(live.read(&staged.budget)).await?;
                        can_view_space_entry(&permit, &staged, permit.root_folder_id(), true)?;
                        // Stage Space-boundary taint immediately after Space admission and
                        // BEFORE comparing `snapshot.projected_seq` against `required_erasure_seq()`,
                        // so erasure-fence and canonical-fallback rejections cannot act as
                        // zero-taint oracles.
                        staged
                            .auth()
                            .check_space_boundary(permit.space())?
                            .commit(staged.auth());
                        if snapshot.projected_seq < permit.required_erasure_seq() {
                            return Err(stale());
                        }
                        if snapshot.projected_seq > permit.head() {
                            return Err(
                                DomainError::validation(ValidationReason::InvalidCutoff).into()
                            );
                        }
                        permit.head()
                    };
                    if let Ok(current) = self.published_cut(staged.scope())
                        && current.cut.generation == snapshot.generation
                        && current.cut.projected_seq == snapshot.projected_seq
                        && snapshot.projected_seq == head
                    {
                        let fast_staged = ctx.with_staged_taint();
                        let hydrated = async {
                            let index = self.open_index_async(&current).await?;
                            let slots = notes
                                .iter()
                                .map(|note| index.dense_id(note))
                                .collect::<Vec<_>>();
                            let keys = slots.iter().filter_map(|slot| *slot).collect::<Vec<_>>();
                            let mut cards = Vec::with_capacity(keys.len());
                            let mut remaining = MAX_BATCH_METADATA_BYTES;
                            for batch in keys.chunks(200) {
                                let page = self.hydrate_cards_at(
                                    &fast_staged, &current, batch, &BTreeMap::new(), head, &RevisionOrigins::new(),
                                ).await;
                                // This estimate precedes admission. Canonical can
                                // skip hidden titles before charging visible slots.
                                if matches!(&page, Err(PortError::Domain(DomainError::ValidationFailed { diagnostic }))
                                    if diagnostic.reason == ValidationReason::BudgetExceeded)
                                {
                                    return Ok(None);
                                }
                                append_cards(&mut cards, page?, &mut remaining)?;
                                #[cfg(any(test, feature = "test-support"))]
                                pause_after_read_payload(&current, &fast_staged).await;
                            }
                            let mut cards = cards.into_iter();
                            let result: Vec<Option<NoteCard>> = slots
                                .into_iter()
                                .map(|slot| slot.and_then(|_| cards.next().flatten()))
                                .collect();
                            let (permit, _admission) = self
                                .finalize_delivery(
                                    &live,
                                    &fast_staged.budget,
                                    super::DeliveryAdmission::Generation(current.cut.generation),
                                    None,
                                )
                                .await?;
                            if permit.space().lifecycle != SpaceLifecycle::Active {
                                return Err(DomainError::ResourceNotFound.into());
                            }
                            if current.cut.projected_seq < permit.required_erasure_seq() {
                                return Err(stale());
                            }
                            authorize_space_entry(
                                &permit,
                                &fast_staged,
                                permit.root_folder_id(),
                                true,
                            )?;
                            // A superseded revision may need its original project.
                            // Canonical hydration resolves that additional boundary.
                            if permit.head() != head {
                                return Ok(None);
                            }
                            Ok::<_, PortError>(Some(result))
                        }
                        .await;
                        match hydrated {
                            Ok(None) => {}
                            Ok(Some(cards)) => {
                                staged.commit_staged_taint(&fast_staged);
                                return Ok(cards);
                            }
                            Err(PortError::Domain(DomainError::ValidationFailed {
                                diagnostic,
                            })) if diagnostic.reason == ValidationReason::CursorStale => {
                            }
                            Err(error) => {
                                staged.commit_staged_taint(&fast_staged);
                                return Err(error);
                            }
                        }
                        // Never fall back to canonical hydration if the snapshot cut
                        // predates a hard-purge erasure fence.
                        let permit =
                            self.await_admission(live.read(&staged.budget)).await?;
                        if snapshot.projected_seq < permit.required_erasure_seq() {
                            return Err(stale());
                        }
                    }
                    // The fallback reads the projected command cut. The current
                    // admission and erasure fence are rechecked after the canonical call returns.
                    let mut historical = snapshot;
                    historical.canonical_seq = historical.projected_seq;
                    let mut cards = Vec::with_capacity(notes.len());
                    let mut remaining = MAX_BATCH_METADATA_BYTES;
                    // Unrelated changes can force even a current page through
                    // historical paths. A moved chain may need the whole read
                    // window. Start with the full batch when budget allows and
                    // step down only the unfinished suffix on snapshot timeout.
                    const FALLBACK_FULL_BATCH_BUDGET: Duration = Duration::from_millis(480);
                    let remaining_budget = || {
                        let rem = staged.budget.remaining.saturating_sub(started.elapsed());
                        if rem.is_zero() {
                            Err(deadline_not_committed(
                                "projection_hydrate",
                                "caller deadline exhausted",
                            ))
                        } else {
                            Ok(rem)
                        }
                    };
                    let mut pending = notes.as_slice();
                    let mut limit = if remaining_budget()? >= FALLBACK_FULL_BATCH_BUDGET {
                        notes.len().clamp(1, 200)
                    } else {
                        8
                    };
                    while !pending.is_empty() {
                        let (batch, rest) = pending.split_at(limit.min(pending.len()));
                        let mut attempt = staged.clone();
                        attempt.budget.remaining = remaining_budget()?;
                        let page = self
                            .canonical
                            .hydrate_cards(attempt, historical.clone(), batch.to_vec())
                            .await;
                        if matches!(page, Err(PortError::DeadlineExceeded(_))) && batch.len() > 1 {
                            let _ = remaining_budget()?;
                            limit = if limit > 8 { 8 } else { 1 };
                            continue;
                        }
                        append_cards(&mut cards, page?, &mut remaining)?;
                        pending = rest;
                    }
                    let (permit, _admission) = self
                        .finalize_delivery(
                            &live,
                            &staged.budget,
                            super::DeliveryAdmission::Current,
                            None,
                        )
                        .await?;
                    if permit.space().lifecycle != SpaceLifecycle::Active {
                        return Err(DomainError::ResourceNotFound.into());
                    }
                    if historical.projected_seq < permit.required_erasure_seq() {
                        return Err(stale());
                    }
                    authorize_space_entry(&permit, &staged, permit.root_folder_id(), true)?;
                    for (card, id) in cards.iter_mut().zip(&notes) {
                        if card.is_some() && ensure_active(&permit, &staged, id).is_err() {
                            *card = None;
                        }
                    }
                    if permit.head() != head {
                        // Only delivered cards can expose an earlier page's stale revision.
                        // Missing cards let search retry selection under live authority.
                        let surviving: BTreeSet<_> = cards
                            .iter()
                            .zip(&notes)
                            .filter_map(|(card, id)| card.as_ref().map(|_| id))
                            .collect();
                        if !surviving.is_empty()
                            && permit
                                .revisions_since(head)
                                .ok_or_else(stale)?
                                .any(|id| surviving.contains(id))
                        {
                            return Err(stale());
                        }
                    }
                    Ok(cards)
                }
                .await;
                finish_staged_boundary(&ctx, &staged, res)
            })
            .await
        })
    }
}

#[cfg(test)]
mod subtree_tests {
    use super::*;

    #[test]
    fn owned_bitmap_iterator_stays_exhausted_after_any_final_batch() {
        for len in [0, 1, 40, 64, 65, 128] {
            for last_is_max in [false, true] {
                let mut rows = Bitmap::new();
                rows.add_range(0..len);
                if last_is_max {
                    rows.add(u32::MAX);
                }
                let expected = rows.to_vec();
                let mut ids = bitmap_ids(rows);
                assert_eq!(ids.by_ref().collect::<Vec<_>>(), expected);
                assert_eq!(ids.next(), None);
                assert_eq!(ids.next(), None);
            }
        }
    }

    #[test]
    fn owned_subtree_iterator_starts_with_a_bounded_batch_and_crosses_batch_boundaries() {
        let mut bitmap = Bitmap::new();
        bitmap.add_range(0..1_000_000);
        bitmap.add(u32::MAX);
        let mut early = bitmap_ids(bitmap.clone());
        assert_eq!(early.next(), Some(0));
        drop(early);
        let mut sparse = Bitmap::new();
        sparse.add_range(5..69);
        sparse.add_range(10_000..10_069);
        sparse.add(u32::MAX);
        assert_eq!(
            bitmap_ids(sparse.clone()).collect::<Vec<_>>(),
            sparse.to_vec()
        );
    }
}
