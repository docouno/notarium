use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{Arc, Weak},
    time::{Duration, Instant},
};

use notarium_canonical::{
    CanonicalStore, LiveReadPermit, ProjectionChatEntryKey, ProjectionChatRef,
    ProjectionChatRefLocator, ProjectionOwnerIdentity,
    codec::{cancelled_not_committed, deadline_not_committed, internal_not_committed},
};
use notarium_core::{
    DomainError,
    auth::{SpaceKind, SpaceLifecycle},
    error::{PortError, ValidationReason},
    ids::{ChatThreadId, NoteId, ProjectionGeneration, SpaceId, SpaceSeq, ThreadEntrySeq},
    model::{HistoryScope, NoteRef, SnapshotCut},
    ports::{
        CallBudget, ChatBacklink, ChatBacklinkCursor, ChatBacklinkPage, MaintenanceContext,
        PageLimit, SpaceContext,
    },
    receipt::CausalBasis,
};

use crate::derived::ProjectedChatRef;

use super::{ProjectionEngine, PublishedCut, events::authorize_entry};

/// Resolves a canonical owner to a local endpoint supplied by trusted composition.
pub trait BacklinkOwnerResolver: Send + Sync {
    fn resolve(&self, owner: &ProjectionOwnerIdentity) -> Option<BacklinkOwnerEndpoint>;
}

/// A local endpoint backed by an actual canonical owner's admission gate.
#[derive(Clone)]
pub struct BacklinkOwnerEndpoint {
    canonical: CanonicalStore,
    projector: Weak<ProjectionEngine>,
}

enum BacklinkOwner {
    Local,
    Peer {
        endpoint: BacklinkOwnerEndpoint,
        identity: ProjectionOwnerIdentity,
    },
}

struct BacklinkOwnerRead {
    canonical: CanonicalStore,
    permit: LiveReadPermit,
}

impl BacklinkOwner {
    async fn admit(
        &self,
        local: &ProjectionEngine,
        scope: &HistoryScope,
        budget: &CallBudget,
    ) -> Result<BacklinkOwnerRead, PortError> {
        let canonical = match self {
            Self::Local => local.canonical(),
            Self::Peer { endpoint, .. } => &endpoint.canonical,
        };
        let fence = canonical.live_visibility_fence();
        let permit = local
            .await_admission(fence.read_verified_for_projection(scope, budget))
            .await?;
        if let Self::Peer { identity, .. } = self {
            let actual = permit.owner_witness();
            if identity.scope() != actual.scope()
                || identity.epoch() != actual.epoch()
                || identity.process() != actual.process()
            {
                return Err(owner_unavailable());
            }
        }
        Ok(BacklinkOwnerRead {
            canonical: canonical.clone(),
            permit,
        })
    }

    async fn wait_for_projected(
        &self,
        local: &ProjectionEngine,
        scope: &HistoryScope,
        seq: SpaceSeq,
        budget: &CallBudget,
    ) -> Result<SnapshotCut, PortError> {
        match self {
            Self::Local => local.wait_for_projected(scope, seq, budget).await,
            Self::Peer { endpoint, .. } => {
                let engine = endpoint.projector.upgrade().ok_or_else(owner_unavailable)?;
                local
                    .await_admission(engine.wait_for_projected(scope, seq, budget))
                    .await
            }
        }
    }
}

struct VerifiedBacklinks {
    visible: Vec<(ProjectedChatRef, ChatBacklink, u32)>,
    permits: BTreeMap<SpaceId, BacklinkOwnerRead>,
}

impl ProjectionEngine {
    /// Exposes this runtime's canonical owner gate and causal projection waiter.
    pub fn backlink_owner_endpoint(self: &Arc<Self>) -> BacklinkOwnerEndpoint {
        BacklinkOwnerEndpoint {
            canonical: self.canonical().clone(),
            projector: Arc::downgrade(self),
        }
    }

    /// Installs local peer routing for backlink reads.
    pub fn set_backlink_owner_resolver(
        &self,
        resolver: Arc<dyn BacklinkOwnerResolver>,
    ) -> Result<(), PortError> {
        self.backlink_owners
            .set(resolver)
            .map_err(|_| DomainError::validation(ValidationReason::InvalidState).into())
    }

    async fn backlink_owner(
        &self,
        projection: &MaintenanceContext,
        scope: &HistoryScope,
    ) -> Result<BacklinkOwner, PortError> {
        match self.live_handle_async(scope, &projection.budget).await {
            Ok(_) => return Ok(BacklinkOwner::Local),
            Err(error) if error == owner_unavailable() && !self.admissions_permanently_closed() => {
            }
            Err(error) => return Err(error),
        }
        let resolver = self.backlink_owners.get().ok_or_else(owner_unavailable)?;
        let identity = self
            .canonical()
            .projection_read_owner_identity(projection, scope)
            .await?
            .ok_or_else(owner_unavailable)?;
        let endpoint = resolver.resolve(&identity).ok_or_else(owner_unavailable)?;
        Ok(BacklinkOwner::Peer { endpoint, identity })
    }

    pub async fn chat_backlinks_page(
        &self,
        ctx: SpaceContext,
        note: &NoteId,
        causal: CausalBasis,
        after: Option<&ChatBacklinkCursor>,
        limit: PageLimit,
    ) -> Result<ChatBacklinkPage, PortError> {
        let started = Instant::now();
        let scope = ctx.scope();
        if !ctx.auth().spaces().contains_key(&scope.space_id) {
            return Err(DomainError::ResourceNotFound.into());
        }
        let staged = ctx.with_staged_taint();
        {
            let fence = self.canonical.live_visibility_fence();
            let permit = self
                .await_admission(fence.read_verified_for_projection(scope, &staged.budget))
                .await?;
            super::read::can_view_space_entry(&permit, &staged, permit.root_folder_id(), true)?;
            // Phase 0 (zero taint): validate target Space access, cursor scope/note/generation,
            // and target causal incarnation before checking any causal head or staging taint.
            if after.is_some_and(|cursor| {
                cursor.scope != *scope
                    || &cursor.note != note
                    || cursor.generation != self.active_generation()
            }) {
                return Err(DomainError::validation(ValidationReason::CursorStale).into());
            }
            match &causal {
                CausalBasis::Exact(tokens) => {
                    for token in tokens.tokens() {
                        if token.scope().space_id == scope.space_id {
                            scope.check(token.scope())?;
                        }
                    }
                }
                CausalBasis::Await(awaiting) => {
                    for candidate in awaiting.scopes().keys() {
                        if candidate.space_id == scope.space_id {
                            scope.check(candidate)?;
                        }
                    }
                }
            }
        }
        enum BacklinkAttempt {
            Done(Result<ChatBacklinkPage, PortError>),
            RetryAfterErasure,
        }
        let result = loop {
            // Validate all causal watermarks (Phase 0 validates every non-target
            // incarnation with zero taint; Phase 1 stages boundary taint and checks
            // target/foreign causal heads and awaits required cuts BEFORE checking
            // target note existence).
            let cut_res = tokio::select! {
                biased;
                _ = ctx.budget.cancellation.cancelled() => {
                    Err(cancelled_not_committed("chat_backlinks", "caller cancelled"))
                }
                result = tokio::time::timeout(
                    ctx.budget.remaining.saturating_sub(started.elapsed()),
                    self.chat_backlink_cut(&staged, &causal, after, started),
                ) => {
                    result.map_err(|_| deadline_not_committed("chat_backlinks", "causal cut unavailable"))?
                }
            };
            let target_cut = match cut_res {
                Ok(cut) => cut,
                Err(err) => break Err(err),
            };
            let generation = target_cut.cut.generation;
            // Hide raw pagination state, including pages containing only private
            // threads. No source permit is held while scanning derived pages.
            let remaining = ctx
                .budget
                .remaining
                .saturating_sub(started.elapsed())
                .min(Duration::from_millis(240));
            let attempt = tokio::select! {
                biased;
                _ = ctx.budget.cancellation.cancelled() => {
                    BacklinkAttempt::Done(Err(cancelled_not_committed("chat_backlinks", "caller cancelled")))
                }
                result = tokio::time::timeout(remaining, async {
                    let (mut verified, has_more) = match self
                        .visible_backlinks(&staged, note, &target_cut, after, limit)
                        .await
                    {
                        Ok(v) => v,
                        Err(err) => return BacklinkAttempt::Done(Err(err)),
                    };
                    #[cfg(any(test, feature = "test-support"))]
                    super::read::pause_after_read_payload(&target_cut, &staged).await;
                    let _admission = match self.admit_delivery(if after.is_none() {
                        super::DeliveryAdmission::Generation(generation)
                    } else {
                        super::DeliveryAdmission::Continuation
                    }) {
                        Ok(a) => a,
                        Err(err) => return BacklinkAttempt::Done(Err(err)),
                    };
                    // Commit target-Space and delivered source-Space taint strictly
                    // after final admission succeeds right before delivery.
                    let target = match verified
                        .permits
                        .get(&scope.space_id)
                        .ok_or(DomainError::ResourceNotFound)
                    {
                        Ok(entry) => &entry.permit,
                        Err(err) => return BacklinkAttempt::Done(Err(err.into())),
                    };
                    if let Err(err) = authorize_entry(&staged, target) {
                        return BacklinkAttempt::Done(Err(err));
                    }
                    if let Err(err) = super::read::ensure_active(target, &staged, note) {
                        return BacklinkAttempt::Done(Err(err));
                    }
                    // Never deliver a derived cut that predates an erasure floor raised
                    // in the target Space after `target_cut` was chosen.
                    if target_cut.cut.projected_seq < target.required_erasure_seq() {
                        if after.is_some() {
                            return BacklinkAttempt::Done(Err(
                                DomainError::validation(ValidationReason::CursorStale).into(),
                            ));
                        }
                        return BacklinkAttempt::RetryAfterErasure;
                    }
                    apply_delivered_taint(&staged, &verified);
                    verified.visible.truncate(usize::from(limit.get()));
                    BacklinkAttempt::Done(Ok(visible_page(
                        scope,
                        generation,
                        note,
                        has_more,
                        verified,
                    )))
                }) => {
                    match result {
                        Ok(outcome) => outcome,
                        Err(_) => BacklinkAttempt::Done(Err(deadline_not_committed(
                            "chat_backlinks",
                            "source authority verification exceeded deadline",
                        ))),
                    }
                }
            };
            match attempt {
                BacklinkAttempt::Done(res) => break res,
                BacklinkAttempt::RetryAfterErasure => continue,
            }
        };
        super::read::finish_staged_boundary(&ctx, &staged, result)
    }

    async fn visible_backlinks(
        &self,
        ctx: &SpaceContext,
        note: &NoteId,
        cut: &PublishedCut,
        after: Option<&ChatBacklinkCursor>,
        limit: PageLimit,
    ) -> Result<(VerifiedBacklinks, bool), PortError> {
        let capacity = usize::from(limit.get());
        let want = capacity + 1;
        let scan_size = limit.get().saturating_add(1).clamp(64, 200);
        let scan_limit = PageLimit::new(scan_size).unwrap_or(limit);
        let mut position = after.map(|cursor| cursor.after.clone());
        let mut pending = Vec::with_capacity(want);
        loop {
            let after = position
                .as_ref()
                .map(|(space, thread, entry)| (space, thread, *entry));
            let candidates = cut
                .store
                .chat_ref_page(ctx.scope(), note, after, scan_limit)
                .await?;
            let complete = candidates.len() < usize::from(scan_limit.get());
            let mut verified = self.verify_chat_backlinks(ctx, note, &candidates).await?;
            if pending.is_empty() && (complete || verified.visible.len() >= want) {
                let has_more = verified.visible.len() > capacity;
                // Retain the lookahead witness (`want = capacity + 1`) so
                // `chat_backlinks_page` commits taint across delivered rows AND
                // the `has_more` witness right after final admission succeeds.
                verified.visible.truncate(want);
                return Ok((verified, has_more));
            }
            let room = want - pending.len();
            let VerifiedBacklinks { visible, permits } = verified;
            let truncated = visible.len() > room;
            let mut last_consumed = None;
            for (candidate, _, _) in visible.into_iter().take(room) {
                last_consumed = Some(backlink_position(&candidate));
                pending.push(candidate);
            }
            drop(permits);
            let exhausted = complete && !truncated;
            if exhausted || pending.len() >= want {
                // Earlier pages released their permits. Verify the full
                // result under current owners again before returning it.
                let mut reverified = self.verify_chat_backlinks(ctx, note, &pending).await?;
                if exhausted || reverified.visible.len() >= want {
                    let has_more = reverified.visible.len() > capacity;
                    reverified.visible.truncate(want);
                    return Ok((reverified, has_more));
                }
                // Concurrent redaction or revocation shrank the batch; keep
                // surviving entries and continue scanning instead of truncating.
                pending = reverified
                    .visible
                    .into_iter()
                    .map(|(candidate, _, _)| candidate)
                    .collect();
            }
            position = if truncated {
                last_consumed
            } else {
                candidates.last().map(backlink_position)
            };
        }
    }

    async fn chat_backlink_cut(
        &self,
        ctx: &SpaceContext,
        causal: &CausalBasis,
        after: Option<&ChatBacklinkCursor>,
        started: Instant,
    ) -> Result<Arc<PublishedCut>, PortError> {
        let target = ctx.scope();
        let mut target_required = SpaceSeq::ZERO;
        let mut foreign_watermarks: BTreeMap<SpaceId, (HistoryScope, SpaceSeq)> = BTreeMap::new();
        let mut add = |scope: &HistoryScope, required: SpaceSeq| -> Result<(), PortError> {
            if scope.space_id == target.space_id {
                target.check(scope)?;
                target_required = target_required.max(required);
                return Ok(());
            }
            if !can_probe_foreign_backlink_space(ctx.auth(), &scope.space_id) {
                return Ok(());
            }
            match foreign_watermarks.entry(scope.space_id.clone()) {
                std::collections::btree_map::Entry::Vacant(slot) => {
                    slot.insert((scope.clone(), required));
                }
                std::collections::btree_map::Entry::Occupied(mut slot) => {
                    slot.get().0.check(scope)?;
                    let seq = &mut slot.get_mut().1;
                    *seq = (*seq).max(required);
                }
            }
            Ok(())
        };
        match causal {
            CausalBasis::Exact(tokens) => {
                for token in tokens.tokens() {
                    add(token.scope(), token.seq())?;
                }
            }
            CausalBasis::Await(awaiting) => {
                for (scope, seq) in awaiting.scopes() {
                    add(scope, *seq)?;
                }
            }
        }
        // Phase 1: Validate every non-target Space's live owner and incarnation
        // BEFORE checking any target/foreign causal head or staging foreign
        // taint, so an interleaved `HistoryIncarnationMismatch` on a later
        // watermark cannot discard earlier foreign-Space causal observations.
        let mut validated_foreign = Vec::with_capacity(foreign_watermarks.len());
        for (_, (scope, seq)) in foreign_watermarks {
            let mut projection = self.projection_context_for(ctx);
            projection.budget.remaining = ctx.budget.remaining.saturating_sub(started.elapsed());
            let owner = self.backlink_owner(&projection, &scope).await?;
            let read = owner.admit(self, &scope, &projection.budget).await?;
            if matches!(
                ctx.auth().kind(),
                notarium_core::auth::PrincipalKind::SearchIndexing
            ) || read.permit.space().kind == SpaceKind::Instance
                || read.permit.space().lifecycle != SpaceLifecycle::Active
            {
                continue;
            }
            let Ok(source_ctx) =
                SpaceContext::new(ctx.auth().clone(), scope.clone(), ctx.budget.clone())
            else {
                continue;
            };
            if super::read::can_view_space_entry(
                &read.permit,
                &source_ctx,
                read.permit.root_folder_id(),
                true,
            )
            .is_err()
            {
                continue;
            }
            drop(read);
            validated_foreign.push((scope, seq, owner));
        }
        let required = {
            let fence = self.canonical.live_visibility_fence();
            let permit = self
                .await_admission(fence.read_verified_for_projection(target, &ctx.budget))
                .await?;
            super::read::can_view_space_entry(&permit, ctx, permit.root_folder_id(), true)?;
            ctx.auth()
                .check_space_boundary(permit.space())?
                .commit(ctx.auth());
            check_causal_head(&permit, target_required)?;
            target_required.max(permit.required_erasure_seq())
        };
        let remaining = ctx.budget.remaining.saturating_sub(started.elapsed());
        let target_cut = self
            .wait_for_cut(target, required, &ctx.budget, remaining)
            .await?;
        if after.is_some_and(|cursor| cursor.generation != target_cut.cut.generation) {
            return Err(DomainError::validation(ValidationReason::CursorStale).into());
        }
        // Phase 2: Enforce causal cutoffs and await source cuts across all
        // incarnation-validated foreign Spaces.
        for (scope, seq, owner) in validated_foreign {
            let source_required = {
                let mut admit_budget = ctx.budget.clone();
                admit_budget.remaining = ctx.budget.remaining.saturating_sub(started.elapsed());
                let read = owner.admit(self, &scope, &admit_budget).await?;
                if matches!(
                    ctx.auth().kind(),
                    notarium_core::auth::PrincipalKind::SearchIndexing
                ) || read.permit.space().kind == SpaceKind::Instance
                    || read.permit.space().lifecycle != SpaceLifecycle::Active
                {
                    continue;
                }
                let Ok(source_ctx) =
                    SpaceContext::new(ctx.auth().clone(), scope.clone(), ctx.budget.clone())
                else {
                    continue;
                };
                if super::read::can_view_space_entry(
                    &read.permit,
                    &source_ctx,
                    read.permit.root_folder_id(),
                    true,
                )
                .is_err()
                {
                    continue;
                }
                // Stage taint on observing a foreign Space's causal state so
                // `InvalidCutoff`, negative target lookup, or final delivery
                // commits it while cancelled waits leave live taint untouched.
                let _ = authorize_entry(&source_ctx, &read.permit);
                check_causal_head(&read.permit, seq)?;
                seq.max(read.permit.required_erasure_seq())
            };
            // A shared generation may already contain the required source cut,
            // including when the peer projector is stopped.
            if target_cut
                .store
                .watermarks(&scope.space_id)
                .await?
                .is_some_and(|row| {
                    row.scope == scope
                        && !row.seed_in_progress
                        && row.projected_seq >= source_required
                })
            {
                continue;
            }
            let mut projection = self.projection_context_for(ctx);
            projection.budget.remaining = ctx.budget.remaining.saturating_sub(started.elapsed());
            let source = owner
                .wait_for_projected(self, &scope, source_required, &projection.budget)
                .await?;
            if source.generation != target_cut.cut.generation {
                return Err(owner_unavailable());
            }
        }
        Ok(target_cut)
    }

    async fn verify_chat_backlinks(
        &self,
        ctx: &SpaceContext,
        note: &NoteId,
        candidates: &[ProjectedChatRef],
    ) -> Result<VerifiedBacklinks, PortError> {
        let started = Instant::now();
        let scope = ctx.scope();
        let mut scopes = BTreeMap::from([(scope.space_id.clone(), Some(scope.clone()))]);
        for row in candidates {
            if scopes.contains_key(&row.thread_space_id)
                || !can_probe_foreign_backlink_space(ctx.auth(), &row.thread_space_id)
            {
                continue;
            }
            let current = match self.canonical().read_space(&row.thread_space_id).await {
                Ok(record)
                    if record.space.lifecycle == SpaceLifecycle::Active
                        && record.space.kind != SpaceKind::Instance =>
                {
                    Some(record.scope)
                }
                Ok(_) | Err(PortError::Domain(DomainError::ResourceNotFound)) => None,
                Err(error) => return Err(error),
            };
            scopes.insert(row.thread_space_id.clone(), current);
        }

        let mut projection = self.projection_context_for(ctx);
        let mut routes = BTreeMap::new();
        for (id, current) in scopes {
            if let Some(current) = current {
                if id == scope.space_id {
                    routes.insert(id, (current, BacklinkOwner::Local));
                } else if candidates.iter().any(|row| {
                    row.thread_space_id == id && row.source_incarnation == current.incarnation
                }) {
                    projection.budget.remaining =
                        ctx.budget.remaining.saturating_sub(started.elapsed());
                    let owner = self.backlink_owner(&projection, &current).await?;
                    routes.insert(id, (current, owner));
                }
            }
        }

        // Resolve routes before taking any gates. Never hold `LiveReadPermit`
        // across canonical DB `.await` calls so writers and concurrent readers
        // are never stalled while verifying backlinks: capture `(scope, head)`
        // under short permits (acquired in deterministic `SpaceId` order),
        // release them, query canonical storage, then re-acquire permits
        // briefly to verify every checked Space stayed at its verified head.
        const MAX_VERIFY_ATTEMPTS: usize = 8;
        for attempt in 0..MAX_VERIFY_ATTEMPTS {
            let mut admit_budget = ctx.budget.clone();
            admit_budget.remaining = ctx.budget.remaining.saturating_sub(started.elapsed());
            let captured: BTreeMap<
                SpaceId,
                (
                    CanonicalStore,
                    HistoryScope,
                    SpaceSeq,
                    notarium_core::auth::Space,
                ),
            > = {
                let mut permits = BTreeMap::new();
                for (id, (current, owner)) in &routes {
                    admit_budget.remaining = ctx.budget.remaining.saturating_sub(started.elapsed());
                    permits.insert(id.clone(), owner.admit(self, current, &admit_budget).await?);
                }
                let target = &permits
                    .get(&scope.space_id)
                    .ok_or(DomainError::ResourceNotFound)?
                    .permit;
                super::read::can_view_space_entry(target, ctx, target.root_folder_id(), true)?;
                super::read::can_view_active(target, ctx, note)?;
                permits
                    .into_iter()
                    .map(|(id, read)| {
                        (
                            id,
                            (
                                read.canonical,
                                read.permit.scope().clone(),
                                read.permit.head(),
                                read.permit.space().clone(),
                            ),
                        )
                    })
                    .collect()
            };

            let mut by_space: BTreeMap<SpaceId, Vec<usize>> = BTreeMap::new();
            for (idx, row) in candidates.iter().enumerate() {
                let Some((_, source_scope, _, _)) = captured.get(&row.thread_space_id) else {
                    continue;
                };
                if source_scope.incarnation != row.source_incarnation
                    || row.target_incarnation != scope.incarnation
                {
                    continue;
                }
                by_space
                    .entry(row.thread_space_id.clone())
                    .or_default()
                    .push(idx);
            }

            let mut verified_by_index = BTreeMap::new();
            for (space_id, indices) in by_space {
                let Some((source_canonical, source_scope, source_head, source_space)) =
                    captured.get(&space_id)
                else {
                    continue;
                };
                let unique_threads: Vec<ChatThreadId> = indices
                    .iter()
                    .map(|&idx| candidates[idx].thread_id.clone())
                    .collect::<BTreeSet<_>>()
                    .into_iter()
                    .collect();
                let heads = source_canonical
                    .read_projection_chat_heads(
                        &projection,
                        source_scope,
                        Some(*source_head),
                        &unique_threads,
                    )
                    .await?;
                let visible_heads: BTreeMap<ChatThreadId, _> = heads
                    .into_iter()
                    .filter(|(thread_id, head)| {
                        let thread = &head.thread;
                        ctx.auth()
                            .can_view_chat_thread(
                                source_space,
                                thread_id,
                                thread.kind,
                                &thread.owner,
                                thread.project_folder.as_ref(),
                                thread.tainted,
                            )
                            .is_ok()
                    })
                    .collect();

                let mut check_indices = Vec::new();
                let mut occurrences = Vec::new();
                for idx in indices {
                    let row = &candidates[idx];
                    if !visible_heads.contains_key(&row.thread_id) {
                        continue;
                    }
                    let ref_ordinal = u32::try_from(row.ref_ordinal).map_err(|_| {
                        internal_not_committed(
                            "chat_backlinks",
                            "invalid derived reference ordinal",
                        )
                    })?;
                    check_indices.push(idx);
                    occurrences.push(ProjectionChatRef {
                        locator: ProjectionChatRefLocator {
                            source: source_scope.clone(),
                            entry: ProjectionChatEntryKey {
                                thread: row.thread_id.clone(),
                                seq: row.entry_seq,
                            },
                            revision: row.source_revision.clone(),
                            ref_ordinal,
                        },
                        target: NoteRef {
                            space_id: scope.space_id.clone(),
                            note_id: note.clone(),
                        },
                        target_scope: scope.clone(),
                    });
                }
                if occurrences.is_empty() {
                    continue;
                }
                let verified = source_canonical
                    .verify_projection_chat_refs(&projection, &occurrences)
                    .await?;
                for (idx, ok) in check_indices.into_iter().zip(verified) {
                    if !ok {
                        continue;
                    }
                    let row = &candidates[idx];
                    if let Some(head) = visible_heads.get(&row.thread_id) {
                        verified_by_index.insert(
                            idx,
                            (
                                row.clone(),
                                ChatBacklink {
                                    thread: head.thread.clone(),
                                    title: Arc::clone(&head.title),
                                    entry: row.entry_seq,
                                },
                                head.taint_mask,
                            ),
                        );
                    }
                }
            }

            let mut permits = BTreeMap::new();
            for (id, (current, owner)) in &routes {
                admit_budget.remaining = ctx.budget.remaining.saturating_sub(started.elapsed());
                permits.insert(id.clone(), owner.admit(self, current, &admit_budget).await?);
            }
            let target = &permits
                .get(&scope.space_id)
                .ok_or(DomainError::ResourceNotFound)?
                .permit;
            super::read::can_view_space_entry(target, ctx, target.root_folder_id(), true)?;
            super::read::can_view_active(target, ctx, note)?;
            let unchanged = captured
                .iter()
                .all(|(id, (_, cap_scope, cap_head, cap_space))| {
                    permits.get(id).is_some_and(|live| {
                        live.permit.scope() == cap_scope
                            && live.permit.head() == *cap_head
                            && live.permit.space() == cap_space
                    })
                });
            if unchanged {
                let links = verified_by_index.into_values().collect();
                return Ok(VerifiedBacklinks {
                    visible: links,
                    permits,
                });
            }
            drop(permits);
            if attempt + 1 == MAX_VERIFY_ATTEMPTS {
                return Err(owner_unavailable());
            }
            let left = ctx.budget.remaining.saturating_sub(started.elapsed());
            if ctx.budget.cancellation.is_cancelled() {
                return Err(cancelled_not_committed(
                    "chat_backlinks",
                    "chat backlink verification cancelled",
                ));
            }
            if left.is_zero() {
                return Err(deadline_not_committed(
                    "chat_backlinks",
                    "chat backlink verification budget expired",
                ));
            }
            tokio::select! {
                biased;
                () = ctx.budget.cancellation.cancelled() => {
                    return Err(cancelled_not_committed(
                        "chat_backlinks",
                        "chat backlink verification cancelled",
                    ));
                }
                () = tokio::time::sleep(left.min(Duration::from_millis(2 * (attempt as u64 + 1)))) => {}
            }
        }
        Err(owner_unavailable())
    }
}

fn can_probe_foreign_backlink_space(
    auth: &notarium_core::auth::EngineAuthContext,
    space_id: &SpaceId,
) -> bool {
    if matches!(
        auth.kind(),
        notarium_core::auth::PrincipalKind::SearchIndexing
    ) || auth.is_instance_space(space_id)
    {
        return false;
    }
    auth.spaces()
        .get(space_id)
        .is_some_and(|grant| !grant.read_classes.is_empty())
}

fn apply_delivered_taint(ctx: &SpaceContext, verified: &VerifiedBacklinks) {
    for (row, _, taint_mask) in &verified.visible {
        if let Some(source) = verified.permits.get(&row.thread_space_id) {
            ctx.auth()
                .mark_chat_read_taint_mask(source.permit.space(), *taint_mask);
        }
    }
}

fn owner_unavailable() -> PortError {
    DomainError::validation(ValidationReason::NotReady).into()
}

fn check_causal_head(permit: &LiveReadPermit, required: SpaceSeq) -> Result<(), PortError> {
    if required > permit.head() {
        return Err(DomainError::validation(ValidationReason::InvalidCutoff).into());
    }
    Ok(())
}

fn backlink_position(row: &ProjectedChatRef) -> (SpaceId, ChatThreadId, ThreadEntrySeq) {
    (
        row.thread_space_id.clone(),
        row.thread_id.clone(),
        row.entry_seq,
    )
}

fn visible_page(
    scope: &HistoryScope,
    generation: ProjectionGeneration,
    note: &NoteId,
    has_more: bool,
    verified: VerifiedBacklinks,
) -> ChatBacklinkPage {
    let VerifiedBacklinks {
        visible,
        permits: _,
    } = verified;
    let next = visible
        .last()
        .filter(|_| has_more)
        .map(|(row, _, _)| ChatBacklinkCursor {
            scope: scope.clone(),
            generation,
            note: note.clone(),
            after: backlink_position(row),
        });
    ChatBacklinkPage {
        links: visible.into_iter().map(|(_, link, _)| link).collect(),
        next,
    }
}
