use std::{collections::BTreeMap, future::Future, time::Duration};

use croaring::Bitmap;
use notarium_canonical::{
    LiveNoteStatus, LiveReadPermit,
    codec::{cancelled_not_committed, deadline_not_committed},
};
use notarium_core::{
    DomainError,
    document::MAX_BATCH_METADATA_BYTES,
    error::{PortError, ValidationReason},
    ids::{FolderId, NoteId, SpaceSeq},
    model::LifecycleMask,
    ports::{
        CallBudget, ChatBacklinkCursor, ChatBacklinkPage, GraphQuery, GraphResult, GraphTier,
        LinkReadPort, NoteLink, NoteLinkCursor, NoteLinkDirection, NoteLinkPage, PageLimit,
        PortFuture, SpaceContext,
    },
    receipt::CausalBasis,
};
use notarium_syntax::unicode::lookup_key;

use crate::{
    derived::{LinkAddress, LinkPosition},
    graph::{GraphAdjacency, SettledGraph, plan_graph},
    index::{IndexView, PostingKey},
    query::{exact_filter, structural_universe},
};

use super::{
    ProjectionEngine, PublishedCut, checkpoint_error, graph_settle,
    read::{authorize_space_entry, current_bitmap},
};

const MAX_ROWS: usize = 200;

impl LinkReadPort for ProjectionEngine {
    fn note_links(
        &self,
        ctx: SpaceContext,
        note: NoteId,
        direction: NoteLinkDirection,
        after: Option<NoteLinkCursor>,
        limit: PageLimit,
    ) -> PortFuture<'_, NoteLinkPage> {
        Box::pin(async move {
            ProjectionEngine::note_links(self, ctx, &note, direction, after.as_ref(), limit).await
        })
    }

    fn chat_backlinks_page(
        &self,
        ctx: SpaceContext,
        note: NoteId,
        causal: CausalBasis,
        after: Option<ChatBacklinkCursor>,
        limit: PageLimit,
    ) -> PortFuture<'_, ChatBacklinkPage> {
        Box::pin(async move {
            ProjectionEngine::chat_backlinks_page(self, ctx, &note, causal, after.as_ref(), limit)
                .await
        })
    }
}

impl ProjectionEngine {
    pub(super) async fn run_graph(
        &self,
        ctx: &SpaceContext,
        query: GraphQuery,
    ) -> Result<GraphResult, PortError> {
        let mut attempt = 0u8;
        loop {
            let staged = ctx.with_staged_taint();
            let result = self.graph_at_current_cut(&staged, &query).await;
            match result {
                Ok(graph) => {
                    return super::read::finish_staged_boundary(ctx, &staged, Ok(graph));
                }
                Err(PortError::Domain(DomainError::ValidationFailed { diagnostic }))
                    if diagnostic.reason == ValidationReason::CursorStale && attempt == 0 =>
                {
                    attempt = 1;
                    continue;
                }
                Err(err) => {
                    return super::read::finish_staged_boundary(ctx, &staged, Err(err));
                }
            }
        }
    }

    async fn graph_at_current_cut(
        &self,
        ctx: &SpaceContext,
        query: &GraphQuery,
    ) -> Result<GraphResult, PortError> {
        if !ctx.auth().spaces().contains_key(&ctx.scope().space_id) {
            return Err(DomainError::ResourceNotFound.into());
        }
        if requires_full_plain_graph(&query.tier) && !has_full_plain_graph_access(ctx) {
            return Err(DomainError::AccessDenied.into());
        }
        let scope = ctx.scope();
        let pre_permit = self
            .preauthorize_projection_read(ctx, |permit| {
                super::read::can_view_space_entry(permit, ctx, permit.root_folder_id(), true)
            })
            .await?;
        query.validate()?;
        query.filter.validate_declared(&BTreeMap::new())?;
        if let Some(causal) = &query.causal {
            match causal {
                CausalBasis::Await(watermarks) => {
                    watermarks.required(scope)?;
                }
                CausalBasis::Exact(receipts) => {
                    receipts.for_scope(scope)?;
                }
            }
        }
        let mut boundary_staged = false;
        if let Some(permit) = pre_permit {
            ctx.auth()
                .check_space_boundary(permit.space())?
                .commit(ctx.auth());
            boundary_staged = true;
        }
        let cut = if let Some(causal) = &query.causal {
            let grace = (ctx.budget.remaining / 2).min(Duration::from_millis(50));
            let base = match self.published_cut(scope) {
                Ok(cut) => cut,
                Err(PortError::Domain(DomainError::ValidationFailed { diagnostic }))
                    if matches!(
                        diagnostic.reason,
                        ValidationReason::CursorStale
                            | ValidationReason::NotReady
                            | ValidationReason::GenerationMismatch
                    ) =>
                {
                    let wait = match causal {
                        CausalBasis::Exact(_) => ctx.budget.remaining,
                        CausalBasis::Await(_) => grace,
                    };
                    match self
                        .wait_for_cut(scope, SpaceSeq::ZERO, &ctx.budget, wait)
                        .await
                    {
                        Ok(cut) => cut,
                        Err(PortError::DeadlineExceeded(_))
                            if matches!(causal, CausalBasis::Await(_))
                                && !ctx.budget.remaining.is_zero() =>
                        {
                            return Err(super::read::not_ready());
                        }
                        Err(error) => return Err(error),
                    }
                }
                Err(error) => return Err(error),
            };
            match causal {
                CausalBasis::Exact(receipts) => {
                    let target = receipts
                        .for_scope(scope)?
                        .into_iter()
                        .map(|receipt| receipt.seq())
                        .max()
                        .unwrap_or(SpaceSeq::ZERO);
                    if target <= base.cut.projected_seq {
                        base
                    } else {
                        self.wait_for_cut(scope, target, &ctx.budget, ctx.budget.remaining)
                            .await?
                    }
                }
                CausalBasis::Await(watermarks) => {
                    let target = watermarks.required(scope)?;
                    if target <= base.cut.projected_seq {
                        base
                    } else {
                        match self.wait_for_cut(scope, target, &ctx.budget, grace).await {
                            Ok(cut) => cut,
                            Err(PortError::DeadlineExceeded(_))
                                if !ctx.budget.remaining.is_zero() =>
                            {
                                self.published_cut(scope).unwrap_or(base)
                            }
                            Err(error) => return Err(error),
                        }
                    }
                }
            }
        } else {
            self.published_cut(ctx.scope())?
        };
        let index = self.open_index_async(&cut).await?;
        let (head, authorized, lens, lens_tags_need_exact, lens_taint, origins) = {
            let permit = cut.live.try_read()?;
            if !boundary_staged {
                super::read::can_view_space_entry(&permit, ctx, &cut.root_folder_id, true)?;
                ctx.auth()
                    .check_space_boundary(permit.space())?
                    .commit(ctx.auth());
            }
            if cut.cut.projected_seq < permit.required_erasure_seq() {
                return Err(stale());
            }
            can_view_graph_query(&permit, ctx, &cut.root_folder_id, &query.tier)?;
            // Stage cross-Space taint immediately once target visibility succeeds,
            // BEFORE inspecting declared schema, frontmatter filters, or clusters,
            // so negative Neighborhood filter matches and absent Lens clusters
            // (`ResourceNotFound`) cannot act as zero-taint exfiltration oracles.
            authorize_graph_entry(&permit, ctx, &cut)?;
            query.filter.validate_declared(&cut.fields)?;
            let universe = structural_universe(&index, permit.space(), ctx.auth())?;
            let (authorized, permit, origins) = self
                .await_admission(current_bitmap(
                    self,
                    &index,
                    &cut,
                    ctx,
                    permit,
                    universe,
                    LifecycleMask::Active,
                    true,
                ))
                .await?;
            let (lens, tags_exact, lens_taint) =
                lens_scope(&index, ctx, &permit, &query.tier, &authorized)?;
            (
                permit.head(),
                authorized,
                lens,
                tags_exact,
                lens_taint,
                origins,
            )
        };
        let matched = exact_filter(
            &index,
            &cut.store,
            &cut.cut.scope,
            cut.cut.projected_seq,
            &authorized,
            &query.filter.predicate,
        )
        .await?;
        let durable_clusters = match (index.deferred_clusters(), &query.tier) {
            (Some(seq), GraphTier::Superclusters) => Some(
                graph_settle::load_clusters(
                    &cut.store,
                    &cut.cut.scope,
                    seq,
                    index.node_count(),
                    None,
                    &ctx.budget.cancellation,
                )
                .await?,
            ),
            (
                Some(seq),
                GraphTier::Lens {
                    cluster: Some(cluster),
                    ..
                },
            ) => Some(
                graph_settle::load_clusters(
                    &cut.store,
                    &cut.cut.scope,
                    seq,
                    index.node_count(),
                    Some(cluster),
                    &ctx.budget.cancellation,
                )
                .await?,
            ),
            _ => None,
        };
        let mut tier = query.tier.clone();
        let lens = if let GraphTier::Lens {
            project: Some(project),
            ..
        } = &query.tier
            && !super::read::pinned_folder_matches_cut(&cut, ctx, head, project, true).await?
        {
            Some(Bitmap::new())
        } else {
            match (lens, lens_tags_need_exact) {
                (Some(mut scope_bm), Some(req_tags)) => {
                    scope_bm.and_inplace(&matched);
                    // Apply the cluster here once, before reading any tag payloads.
                    // The planner still needs the full authorized set for hidden_count.
                    if let GraphTier::Lens { cluster, .. } = &mut tier
                        && let Some(id) = cluster.take()
                    {
                        let graph = SettledGraph {
                            index: &index,
                            settlement: durable_clusters.as_ref(),
                        };
                        scope_bm.and_inplace(&graph.visible_cluster_members(&id, &authorized)?);
                    }
                    Some(
                        cut.store
                            .verify_bucketed_tags(
                                &cut.cut.scope,
                                cut.cut.projected_seq,
                                &scope_bm,
                                &req_tags,
                                MAX_BATCH_METADATA_BYTES,
                            )
                            .await?,
                    )
                }
                (lens, _) => lens,
            }
        };
        let mut issued_cut = cut.cut.clone();
        issued_cut.canonical_seq = head;
        // A two-hop neighborhood can scan a whole component even when its
        // output is capped. Dropping the receiver also stops an abandoned scan.
        let (reply, result) = tokio::sync::oneshot::channel();
        tokio::task::spawn_blocking(move || {
            let graph = SettledGraph {
                index: &index,
                settlement: durable_clusters.as_ref(),
            };
            let plan = plan_graph(
                &graph,
                issued_cut,
                &tier,
                &authorized,
                &matched,
                lens.as_ref(),
                || reply.is_closed(),
            );
            let _ = reply.send(plan);
        });
        let mut plan = result.await.map_err(checkpoint_error)??;
        let overlay = BTreeMap::new();
        for page in plan.hydration.chunks(MAX_ROWS) {
            let dense: Vec<_> = page.iter().map(|&(_, dense)| dense).collect();
            let cards = self
                .hydrate_cards_at(ctx, &cut, &dense, &overlay, head, &origins)
                .await?;
            if cards.len() != page.len() {
                return Err(DomainError::validation(ValidationReason::InvalidState).into());
            }
            for (&(position, _), card) in page.iter().zip(cards) {
                plan.result.nodes[position].card = Some(card.ok_or_else(stale)?);
            }
        }
        let (permit, _admission) = match self
            .finalize_delivery(
                &cut.live,
                &ctx.budget,
                super::DeliveryAdmission::Generation(cut.cut.generation),
                Some(head),
            )
            .await
        {
            Ok(pair) => pair,
            Err(error) => {
                lens_taint.discard();
                return Err(error);
            }
        };
        authorize_graph_entry(&permit, ctx, &cut)?;
        lens_taint.commit(ctx.auth());
        Ok(plan.result)
    }

    /// A keyset page of authored links or backlinks on the current graph cut.
    pub async fn note_links(
        &self,
        ctx: SpaceContext,
        note: &NoteId,
        direction: NoteLinkDirection,
        after: Option<&NoteLinkCursor>,
        limit: PageLimit,
    ) -> Result<NoteLinkPage, PortError> {
        let staged = ctx.with_staged_taint();
        let result = within_budget(
            &staged.budget,
            self.note_links_at_current_cut(&staged, note, direction, after, limit),
        )
        .await;
        super::read::finish_staged_boundary(&ctx, &staged, result)
    }

    async fn note_links_at_current_cut(
        &self,
        ctx: &SpaceContext,
        note: &NoteId,
        direction: NoteLinkDirection,
        after: Option<&NoteLinkCursor>,
        limit: PageLimit,
    ) -> Result<NoteLinkPage, PortError> {
        let pre_permit = self
            .preauthorize_projection_read(ctx, |permit| {
                super::read::can_view_space_entry(permit, ctx, permit.root_folder_id(), true)
            })
            .await?;
        // Phase 0 (zero taint): validate pure caller-side cursor scope/target/direction
        // before staging Space-boundary taint or comparing against live Space sequence state.
        if after.is_some_and(|cursor| {
            cursor.cut.scope != *ctx.scope()
                || cursor.note != *note
                || cursor.direction != direction
        }) {
            return Err(stale());
        }
        let mut boundary_staged = false;
        if let Some(permit) = pre_permit {
            ctx.auth()
                .check_space_boundary(permit.space())?
                .commit(ctx.auth());
            boundary_staged = true;
        }
        let cut = self.published_cut(ctx.scope())?;
        let index = self.open_index_async(&cut).await?;
        // Stage Space-boundary taint BEFORE comparing against live erasure/head cuts
        // so stale-cut probes against foreign Spaces cannot act as zero-taint oracles.
        let (issued_cut, dense, universe) = {
            let permit = self.await_admission(cut.live.read(&ctx.budget)).await?;
            if !boundary_staged {
                super::read::can_view_space_entry(&permit, ctx, &cut.root_folder_id, true)?;
                ctx.auth()
                    .check_space_boundary(permit.space())?
                    .commit(ctx.auth());
            }
            if cut.cut.projected_seq < permit.required_erasure_seq() {
                return Err(stale());
            }
            let mut issued_cut = cut.cut.clone();
            issued_cut.canonical_seq = permit.head();
            if after.is_some_and(|cursor| cursor.cut != issued_cut) {
                return Err(stale());
            }
            authorize_graph_entry(&permit, ctx, &cut)?;
            let dense = index.dense_id(note).ok_or(DomainError::ResourceNotFound)?;
            let universe = structural_universe(&index, permit.space(), ctx.auth())?;
            if !universe.contains(dense) {
                return Err(DomainError::ResourceNotFound.into());
            }
            // Authorize the requested node even when it has no edges. Other
            // endpoints are checked only as their links enter the page.
            let mut requested = Bitmap::new();
            requested.add(dense);
            let (recorded_visible, permit, _) = self
                .await_admission(super::read::recorded_bitmap(
                    self,
                    &index,
                    &cut,
                    ctx,
                    permit,
                    requested,
                    LifecycleMask::Active,
                ))
                .await?;
            if !recorded_visible.contains(dense) {
                return Err(DomainError::ResourceNotFound.into());
            }
            authorize_plain_note(&permit, ctx, note)?;
            (issued_cut, dense, universe)
        };
        let address = match direction {
            NoteLinkDirection::Outgoing => LinkAddress::Source(dense),
            NoteLinkDirection::Incoming => LinkAddress::Target(dense),
        };
        let capacity = usize::from(limit.get());
        let fetch_limit = limit.get().saturating_add(1).min(201);
        let mut cursor_pos = after.map(|c| LinkPosition::from_key(c.src_dense_id, c.link_ord));
        let mut links = Vec::with_capacity(capacity);
        let mut last_returned_key: Option<(u32, u32)> = None;
        let mut more_available = false;

        let _delivery_permit = loop {
            let rows = cut
                .store
                .link_page_at(
                    ctx.scope(),
                    cut.cut.projected_seq,
                    address,
                    cursor_pos.as_ref(),
                    fetch_limit,
                )
                .await?;
            #[cfg(any(test, feature = "test-support"))]
            super::read::pause_after_read_payload(&cut, ctx).await;
            let page_exhausted = rows.len() < usize::from(fetch_limit);
            let last_scanned = rows.last().map(LinkPosition::from);

            let permit = self.await_admission(cut.live.read(&ctx.budget)).await?;
            if cut.cut.projected_seq < permit.required_erasure_seq() {
                return Err(stale());
            }
            authorize_graph_entry(&permit, ctx, &cut)?;
            authorize_plain_note(&permit, ctx, note)?;
            if permit.head() != issued_cut.canonical_seq {
                return Err(stale());
            }
            let mut endpoints = Bitmap::new();
            for row in &rows {
                endpoints.add(row.src_dense_id);
                if let Some(target) = row.resolved_dense_id {
                    endpoints.add(target);
                }
            }
            endpoints.remove(dense);
            endpoints.and_inplace(&universe);
            let (mut recorded_visible, permit, _) = self
                .await_admission(super::read::recorded_bitmap(
                    self,
                    &index,
                    &cut,
                    ctx,
                    permit,
                    endpoints,
                    LifecycleMask::Active,
                ))
                .await?;
            recorded_visible.add(dense);
            for row in rows {
                let Some(source) =
                    visible_note_id(&index, &recorded_visible, &permit, ctx, row.src_dense_id)?
                else {
                    continue;
                };
                let target = match row.resolved_dense_id {
                    Some(dense) => visible_note_id(&index, &recorded_visible, &permit, ctx, dense)?,
                    None => None,
                };
                if direction == NoteLinkDirection::Incoming && target.is_none() {
                    continue;
                }
                if links.len() == capacity {
                    more_available = true;
                    break;
                }
                last_returned_key = Some((row.src_dense_id, row.link_ord));
                links.push(NoteLink {
                    source,
                    ordinal: row.link_ord,
                    raw_target: row.raw_target,
                    resolved_tier: target.as_ref().and(row.resolved_tier),
                    target,
                });
            }
            if more_available || page_exhausted {
                break permit;
            }
            cursor_pos = last_scanned;
        };

        let next = if more_available {
            last_returned_key.map(|(src_dense_id, link_ord)| NoteLinkCursor {
                cut: issued_cut.clone(),
                note: note.clone(),
                direction,
                src_dense_id,
                link_ord,
            })
        } else {
            None
        };
        let _admission =
            self.admit_delivery(super::DeliveryAdmission::Generation(cut.cut.generation))?;
        Ok(NoteLinkPage {
            cut: issued_cut,
            links,
            next,
        })
    }
}

fn requires_full_plain_graph(tier: &GraphTier) -> bool {
    matches!(
        tier,
        GraphTier::Superclusters
            | GraphTier::Lens {
                cluster: Some(_),
                ..
            }
    )
}

fn can_view_graph_query(
    permit: &LiveReadPermit,
    ctx: &SpaceContext,
    root_folder_id: &FolderId,
    tier: &GraphTier,
) -> Result<(), PortError> {
    super::read::can_view_space_entry(permit, ctx, root_folder_id, true)?;
    if requires_full_plain_graph(tier) && !has_full_plain_graph_access(ctx) {
        return Err(DomainError::AccessDenied.into());
    }
    if let GraphTier::Lens {
        project: Some(project),
        ..
    } = tier
    {
        let facts = permit
            .active_folder_facts(project, true)
            .ok_or(DomainError::ResourceNotFound)?;
        ctx.auth()
            .can_view_folder(&facts.space, facts.project.as_ref())?;
    }
    if let GraphTier::Neighborhood { note, .. } = tier {
        let LiveNoteStatus::ActiveVisible(facts) =
            permit.classify(ctx, note, true, Default::default())?
        else {
            return Err(DomainError::ResourceNotFound.into());
        };
        ctx.auth().can_view_resource(&facts)?;
    }
    Ok(())
}

fn authorize_graph_entry(
    permit: &LiveReadPermit,
    ctx: &SpaceContext,
    cut: &PublishedCut,
) -> Result<(), PortError> {
    authorize_space_entry(permit, ctx, &cut.root_folder_id, true)
}

fn has_full_plain_graph_access(ctx: &SpaceContext) -> bool {
    use notarium_core::{auth::PrincipalKind, classes::DocClass};
    if matches!(ctx.auth().kind(), PrincipalKind::Keeper(_)) {
        return false;
    }
    let Some(grant) = ctx.auth().spaces().get(&ctx.scope().space_id) else {
        return false;
    };
    const PLAIN_CLASSES: [DocClass; 4] = [
        DocClass::UserDoc,
        DocClass::AgentMemory,
        DocClass::Skill,
        DocClass::Profile,
    ];
    grant.project_root.is_none()
        && PLAIN_CLASSES
            .iter()
            .all(|class| grant.read_classes.contains(class))
}

type LensScope = (
    Option<Bitmap>,
    Option<std::collections::BTreeSet<String>>,
    notarium_core::auth::PendingTaint,
);

fn lens_scope(
    index: &IndexView,
    ctx: &SpaceContext,
    permit: &LiveReadPermit,
    tier: &GraphTier,
    universe: &Bitmap,
) -> Result<LensScope, PortError> {
    let GraphTier::Lens { project, tags, .. } = tier else {
        return Ok((None, None, notarium_core::auth::PendingTaint::CLEAN));
    };
    let mut scope = universe.clone();
    let mut pending_taint = notarium_core::auth::PendingTaint::CLEAN;
    if let Some(project) = project {
        let facts = permit
            .active_folder_facts(project, true)
            .ok_or(DomainError::ResourceNotFound)?;
        let folder_taint = ctx
            .auth()
            .check_folder_read(&facts.space, facts.project.as_ref())?;
        pending_taint.merge(folder_taint);
        scope.and_inplace(&crate::query::folder_notes(index, project, true)?);
        crate::query::exclude_space_service(index, &mut scope)?;
    }
    let mut exact_tags = None;
    if !tags.is_empty() {
        let normalized: std::collections::BTreeSet<String> =
            tags.iter().map(|tag| lookup_key(tag)).collect();
        if index.tags_bucketed() {
            for tag in &normalized {
                let hits = index
                    .tag_candidates(tag, &scope)
                    .map_err(checkpoint_error)?;
                scope = hits.into_possible();
            }
            exact_tags = Some(normalized);
        } else {
            for tag in &normalized {
                index
                    .and_posting_inplace(&mut scope, &PostingKey::Tag(tag.clone()))
                    .map_err(checkpoint_error)?;
            }
        }
    }
    Ok((Some(scope), exact_tags, pending_taint))
}

fn authorize_plain_note(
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

fn visible_note_id(
    index: &IndexView,
    recorded_visible: &Bitmap,
    permit: &LiveReadPermit,
    ctx: &SpaceContext,
    dense: u32,
) -> Result<Option<NoteId>, PortError> {
    if !recorded_visible.contains(dense) {
        return Ok(None);
    }
    let note = match index.note_id(index.dense(dense)) {
        Ok(note) => note,
        Err(DomainError::ResourceNotFound) => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    match authorize_plain_note(permit, ctx, &note) {
        Ok(()) => Ok(Some(note)),
        Err(PortError::Domain(DomainError::ResourceNotFound)) => Ok(None),
        Err(error) => Err(error),
    }
}

async fn within_budget<T>(
    budget: &CallBudget,
    operation: impl Future<Output = Result<T, PortError>>,
) -> Result<T, PortError> {
    if budget.remaining.is_zero() {
        return Err(deadline_not_committed(
            "projection_graph",
            "read deadline exhausted",
        ));
    }
    tokio::select! {
        biased;
        _ = budget.cancellation.cancelled() => Err(cancelled_not_committed("projection_graph", "read cancelled")),
        result = tokio::time::timeout(budget.remaining, operation) => {
            result.map_err(|_| deadline_not_committed("projection_graph", "read deadline exhausted"))?
        }
    }
}

fn stale() -> PortError {
    DomainError::validation(ValidationReason::CursorStale).into()
}
