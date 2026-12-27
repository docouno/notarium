use notarium_core::ports::ChatProposalWitness;

use crate::mcp::EgressTarget;

use super::*;

type Source = (HistoryScope, NoteId);

#[derive(Clone, Deserialize, Serialize)]
#[serde(tag = "status", rename_all = "snake_case", deny_unknown_fields)]
pub(in crate::mcp) enum ProposalLink {
    Ready(Box<LinkPlan>),
    Rejected { error: String },
}

impl ProposalLink {
    pub(in crate::mcp) fn target_space(&self) -> Option<&notarium_core::ids::SpaceId> {
        match self {
            Self::Ready(plan) => Some(&plan.scope.space_id),
            Self::Rejected { .. } => None,
        }
    }
}

fn human(call: &ToolCallContext<'_>) -> Result<(), PortError> {
    call.auth.authorize_human_management()?;
    if call.auth.taint().is_tainted() {
        return Err(DomainError::CrossSpaceTainted.into());
    }
    if !matches!(call.target, EgressTarget::ExternalMcp) {
        return Err(DomainError::AccessDenied.into());
    }
    Ok(())
}

fn validate_single_link_input(input: &LinkInput) -> Result<(), PortError> {
    let source = NoteId::parse(&input.source)?;
    super::validate_single_link(&source, &input.edge)
}

pub(in crate::mcp) fn is_valid_link_item(item: &Value) -> bool {
    decode::<LinkInput>(item.clone())
        .and_then(|parsed| validate_single_link_input(&parsed))
        .is_ok()
}

pub(in crate::mcp) fn validate_link_proposal_input(
    name: ToolName,
    args: &Value,
) -> Result<(), PortError> {
    match name {
        ToolName::Link => {
            let input: LinkInput = decode(args.clone())?;
            validate_single_link_input(&input)
        }
        ToolName::LinkMany => {
            let input: LinkManyInput = decode(args.clone())?;
            if input.links.is_empty() || input.links.len() > 100 {
                return Err(invalid(ValidationReason::InvalidLimit));
            }
            let any_valid = input
                .links
                .iter()
                .any(|item| validate_single_link_input(item).is_ok());
            if !any_valid {
                return Err(invalid(ValidationReason::InvalidQuery));
            }
            Ok(())
        }
        _ => Err(invalid(ValidationReason::InvalidQuery)),
    }
}

/// Authorize a confirmed link step while letting canonical `engine.link`
/// distinguish fresh commits against trashed targets (rejected) from
/// exact-key idempotent replays after a previously linked target was trashed.
async fn authorize_confirmed_link(
    call: &ToolCallContext<'_>,
    scope: &SpaceContext,
    plan: &LinkPlan,
) -> Result<Option<ContentDigest>, PortError> {
    match corpus::note_in_space_preflight(call, scope, &plan.source).await {
        Ok(source) => {
            corpus::admit_note_write(call, scope, &source).await?;
            super::super::super::note_tools::authorize_proposal_note_class(source.facts.class)?;
            super::super::super::note_tools::authorize_note_write(scope, &source.facts)?;
        }
        Err(PortError::Domain(DomainError::ResourceNotFound)) => {
            let (class, _) = authorize_trashed_replay_source(
                call,
                scope,
                &plan.source,
                None,
                corpus::ReadOnlyReconfinement::Immediate,
            )
            .await?;
            super::super::super::note_tools::authorize_proposal_note_class(class)?;
        }
        Err(error) => return Err(error),
    };
    if let Target::Stable { note, alias, .. } = &plan.target {
        if let Some(alias) = alias {
            let digest = notarium_syntax::content_digest(&alias.title);
            if resolve_link_label(call, scope, note, alias.revision.clone(), digest, true)
                .await?
                .is_none()
            {
                return Ok(Some(digest));
            }
        } else {
            metadata_snapshot(call, scope, note, None, ReceiptSet::default(), true).await?;
        }
    }
    Ok(None)
}

pub(in crate::mcp) struct LinkProposalContext<'a> {
    pub trigger_foreign_spaces:
        &'a std::collections::BTreeMap<SpaceId, super::super::super::ForeignSpaceWitnessKind>,
    pub trigger_histories: &'a std::collections::BTreeSet<HistoryScope>,
}

pub(in crate::mcp) async fn plan_links(
    call: &ToolCallContext<'_>,
    provider: &ToolCallContext<'_>,
    args: Value,
    note_scope: Option<notarium_core::model::HistoryScope>,
    ctx: LinkProposalContext<'_>,
    observed_histories_out: &mut std::collections::BTreeSet<HistoryScope>,
    already_settled: &mut bool,
) -> Result<
    (
        Vec<ProposalLink>,
        std::collections::BTreeMap<SpaceId, super::super::super::ForeignSpaceWitnessKind>,
    ),
    PortError,
> {
    let LinkProposalContext {
        trigger_foreign_spaces,
        trigger_histories,
    } = ctx;
    human(call)?;
    let name = provider.tool;
    let links = match name {
        ToolName::Link => vec![decode(args)?],
        ToolName::LinkMany => decode::<LinkManyInput>(args)?.links,
        _ => return Err(invalid(ValidationReason::InvalidQuery)),
    };
    if links.is_empty() || links.len() > 100 {
        return Err(invalid(ValidationReason::InvalidLimit));
    }
    let mut observed_non_primary_spaces =
        std::collections::BTreeMap::<SpaceId, super::super::super::ForeignSpaceWitnessKind>::new();
    let mut invalidated_spaces = std::collections::HashSet::<SpaceId>::new();
    let mut observed = BTreeMap::<Source, (RevisionId, Option<FolderId>)>::new();
    type CachedPreflight = (
        corpus::PreflightNoteLocation,
        Option<std::sync::Arc<crate::mcp::SharedCollisionEgress>>,
    );
    let mut source_preflight_cache =
        BTreeMap::<NoteId, Option<std::sync::Arc<CachedPreflight>>>::new();
    let mut planned = Vec::with_capacity(links.len());
    let batch_checkpoint = provider.egress_checkpoint();
    let mut rejected_deltas = Vec::<crate::mcp::RejectedProposalDelta>::new();
    let reconfinement = if name == ToolName::LinkMany {
        corpus::ReadOnlyReconfinement::DeferredToBatchCut
    } else {
        corpus::ReadOnlyReconfinement::Immediate
    };
    for link in links {
        let item_checkpoint = provider.egress_checkpoint();
        let mut item_non_primary_space: Option<(
            SpaceId,
            super::super::super::ForeignSpaceWitnessKind,
        )> = None;
        let mut item_shared_collision: Option<std::sync::Arc<crate::mcp::SharedCollisionEgress>> =
            None;
        let item_extra_foreign = std::collections::BTreeMap::<
            SpaceId,
            super::super::super::ForeignSpaceWitnessKind,
        >::new();
        let mut item_required_scopes: Vec<(
            notarium_core::model::HistoryScope,
            DocClass,
            Option<FolderId>,
        )> = Vec::new();
        let mut item_known_notes: Option<
            std::sync::Arc<
                [(
                    notarium_core::model::HistoryScope,
                    notarium_core::auth::ResourceFacts,
                )],
            >,
        > = None;
        let mut item_observed_histories: std::sync::Arc<[HistoryScope]> = std::sync::Arc::from([]);
        let attempted = async {
            let source = NoteId::parse(&link.source)?;
            super::validate_single_link(&source, &link.edge)?;
            let (provider_scope, provider_note) = if name == ToolName::Link {
                let target_scope = note_scope
                    .as_ref()
                    .ok_or_else(|| invalid(ValidationReason::InvalidState))?;
                observed_histories_out.insert(target_scope.clone());
                item_observed_histories = std::sync::Arc::from([target_scope.clone()]);
                let provider_scope = provider.confined_space(target_scope.clone()).await?;
                let provider_note =
                    corpus::note_in_space_preflight(provider, &provider_scope, &source)
                        .await
                        .map_err(|err| provider.collapse_hidden(err))?;
                (provider_scope, provider_note)
            } else {
                let cached = if let Some(entry) = source_preflight_cache.get(&source) {
                    entry.as_ref()
                } else {
                    let collision_cp = provider.egress_checkpoint();
                    let located = match corpus::locate_note_preflight_deferred(provider, &source)
                        .await
                        .map_err(|err| provider.collapse_hidden(err))
                    {
                        Ok(found) => {
                            let shared_collision = match &found {
                                corpus::PreflightNoteLocation::Single(single) => {
                                    observed_histories_out.insert(single.0.scope().clone());
                                    None
                                }
                                corpus::PreflightNoteLocation::Collision(collision) => {
                                    observed_histories_out
                                        .extend(collision.observed_histories.iter().cloned());
                                    let delta = provider.take_egress_since(collision_cp);
                                    Some(std::sync::Arc::new(crate::mcp::SharedCollisionEgress {
                                        delta,
                                        foreign: std::sync::Arc::clone(&collision.foreign),
                                    }))
                                }
                            };
                            Some(std::sync::Arc::new((found, shared_collision)))
                        }
                        Err(err) if corpus::hidden(&err) => None,
                        Err(err) => return Err(err),
                    };
                    source_preflight_cache
                        .entry(source.clone())
                        .or_insert(located)
                        .as_ref()
                };
                match cached.map(std::sync::Arc::as_ref) {
                    Some((corpus::PreflightNoteLocation::Single(found), _)) => {
                        item_observed_histories = std::sync::Arc::from([found.0.scope().clone()]);
                        (found.0.clone(), found.1.clone())
                    }
                    Some((corpus::PreflightNoteLocation::Collision(collision), shared)) => {
                        item_shared_collision = shared.clone();
                        item_observed_histories =
                            std::sync::Arc::clone(&collision.observed_histories);
                        item_known_notes = Some(std::sync::Arc::clone(&collision.known_notes));
                        return Err(collision.error.clone());
                    }
                    None => return Err(DomainError::ResourceNotFound.into()),
                }
            };
            let is_non_primary_space_wide = provider
                .auth
                .pinned_write_space()
                .is_some_and(|pin| pin != &provider_scope.scope().space_id)
                && provider_scope
                    .auth()
                    .can_access_space_wide(&provider_scope.scope().space_id);
            if is_non_primary_space_wide {
                item_non_primary_space = Some((
                    provider_scope.scope().space_id.clone(),
                    super::super::super::ForeignSpaceWitnessKind::Metadata,
                ));
            }
            corpus::admit_provider_note_read(provider, &provider_scope, &provider_note)
                .await
                .map_err(|err| provider.collapse_hidden(err))?;
            item_required_scopes.push((
                provider_scope.scope().clone(),
                provider_note.facts.class,
                provider_note.facts.project.clone(),
            ));
            if is_non_primary_space_wide && provider_note.facts.class == DocClass::Skill {
                item_non_primary_space = Some((
                    provider_scope.scope().space_id.clone(),
                    super::super::super::ForeignSpaceWitnessKind::Skill,
                ));
            }
            let scope = call.confined_space(provider_scope.scope().clone()).await?;
            let source_note = corpus::note_in_space(call, &scope, &source).await?;
            if provider.is_in_app()
                && invalidated_spaces.insert(provider_scope.scope().space_id.clone())
            {
                provider.invalidate_provider_selection(&provider_scope.scope().space_id);
            }
            let provider_scope = provider
                .confine_scope(provider_scope)
                .await
                .map_err(|err| provider.collapse_hidden(err))?;
            corpus::admit_provider_note_read(provider, &provider_scope, &source_note)
                .await
                .map_err(|err| provider.collapse_hidden(err))?;
            item_required_scopes.push((
                provider_scope.scope().clone(),
                source_note.facts.class,
                source_note.facts.project.clone(),
            ));
            if is_non_primary_space_wide && source_note.facts.class == DocClass::Skill {
                item_non_primary_space = Some((
                    provider_scope.scope().space_id.clone(),
                    super::super::super::ForeignSpaceWitnessKind::Skill,
                ));
            }
            let mut target_scopes = std::collections::BTreeSet::new();
            let plan_res = plan_link_located(
                call,
                Some((provider, &provider_scope)),
                scope,
                source_note,
                &link.edge,
                true,
                None,
                &mut target_scopes,
                reconfinement,
            )
            .await;
            for (target_project, target_class) in target_scopes {
                item_required_scopes.push((
                    provider_scope.scope().clone(),
                    target_class,
                    target_project,
                ));
                if is_non_primary_space_wide && target_class == DocClass::Skill {
                    item_non_primary_space = Some((
                        provider_scope.scope().space_id.clone(),
                        super::super::super::ForeignSpaceWitnessKind::Skill,
                    ));
                }
            }
            let plan = plan_res?;
            let revision = plan
                .expected_revision
                .clone()
                .ok_or_else(|| invalid(ValidationReason::InvalidState))?;
            let source = (plan.scope.clone(), plan.source.clone());
            match observed.entry(source) {
                std::collections::btree_map::Entry::Occupied(earlier)
                    if earlier.get().0 != revision =>
                {
                    return Err(DomainError::RevisionConflict {
                        current: revision,
                        lineage: None,
                    }
                    .into());
                }
                std::collections::btree_map::Entry::Occupied(earlier)
                    if earlier.get().1 != plan.source_project =>
                {
                    return Err(invalid(ValidationReason::ScopeMismatch));
                }
                std::collections::btree_map::Entry::Vacant(entry) => {
                    entry.insert((revision, plan.source_project.clone()));
                }
                std::collections::btree_map::Entry::Occupied(_) => (),
            }
            Ok::<_, PortError>(plan)
        }
        .await;
        match attempted {
            Ok(plan) => {
                if let Some((space_id, kind)) = item_non_primary_space {
                    super::super::super::merge_foreign_space(
                        &mut observed_non_primary_spaces,
                        space_id,
                        kind,
                    );
                }
                planned.push(ProposalLink::Ready(Box::new(plan)));
            }
            Err(PortError::Domain(error))
                if name == ToolName::LinkMany
                    && !provider.egress_overflowed()
                    && notarium_core::auth::PendingTaint::commits_on_error(&PortError::Domain(
                        error.clone(),
                    )) =>
            {
                let delta = provider.take_egress_since(item_checkpoint);
                let mut foreign = item_extra_foreign;
                if let Some((id, kind)) = item_non_primary_space {
                    super::super::super::merge_foreign_space(&mut foreign, id, kind);
                }
                let hidden = corpus::provider_hidden(&PortError::Domain(error.clone()));
                let required_scopes = if hidden {
                    Vec::new()
                } else {
                    item_required_scopes
                };
                let known_notes = if hidden {
                    None
                } else {
                    item_known_notes.filter(|notes| !notes.is_empty())
                };
                let observed_histories = if known_notes.is_some() {
                    std::sync::Arc::from([])
                } else {
                    item_observed_histories
                };
                let index = planned.len();
                if provider.is_in_app()
                    && (!delta.is_empty()
                        || !foreign.is_empty()
                        || item_shared_collision.is_some()
                        || !required_scopes.is_empty()
                        || known_notes.is_some()
                        || !observed_histories.is_empty())
                {
                    rejected_deltas.push(crate::mcp::RejectedProposalDelta {
                        index,
                        delta,
                        foreign,
                        shared_collision: item_shared_collision,
                        required_scopes,
                        known_notes,
                        observed_histories,
                    });
                }
                let code = provider.batch_domain_error_code(&error);
                planned.push(ProposalLink::Rejected {
                    error: code.to_owned(),
                });
            }
            Err(error) => {
                let mut extra_item_foreign = item_extra_foreign;
                if let Some(shared) = item_shared_collision {
                    for (id, kind) in &*shared.foreign {
                        super::super::super::merge_foreign_space(
                            &mut extra_item_foreign,
                            id.clone(),
                            *kind,
                        );
                    }
                    if notarium_core::auth::PendingTaint::commits_on_error(&error)
                        && !provider.egress_overflowed()
                        && !shared.delta.is_empty()
                    {
                        let _ = provider.merge_egress(shared.delta.clone());
                    }
                }
                if let Some((id, kind)) = item_non_primary_space {
                    super::super::super::merge_foreign_space(&mut extra_item_foreign, id, kind);
                }
                for (id, kind) in observed_non_primary_spaces {
                    super::super::super::merge_foreign_space(&mut extra_item_foreign, id, kind);
                }
                if name == ToolName::LinkMany {
                    for (id, kind) in trigger_foreign_spaces {
                        if provider.auth.pinned_write_space() != Some(id)
                            && provider.auth.can_access_space_wide(id)
                        {
                            super::super::super::merge_foreign_space(
                                &mut extra_item_foreign,
                                id.clone(),
                                *kind,
                            );
                        }
                    }
                }
                let known_count = item_known_notes.as_deref().map_or(0, |notes| notes.len());
                let mut extra_known: Vec<crate::mcp::RejectedKnownScope<'_>> = Vec::with_capacity(
                    item_required_scopes.len()
                        + known_count
                        + planned.len()
                        + item_observed_histories.len()
                        + trigger_histories.len()
                        + 1,
                );
                let mut seen_ready = std::collections::BTreeSet::<&HistoryScope>::new();
                for item in &planned {
                    if let ProposalLink::Ready(plan) = item
                        && seen_ready.insert(&plan.scope)
                    {
                        extra_known.push(crate::mcp::RejectedKnownScope::SpaceOnly(&plan.scope));
                    }
                }
                for history in trigger_histories {
                    if seen_ready.insert(history) {
                        extra_known.push(crate::mcp::RejectedKnownScope::SpaceOnly(history));
                    }
                }
                for history in item_observed_histories.iter() {
                    if seen_ready.insert(history) {
                        extra_known.push(crate::mcp::RejectedKnownScope::SpaceOnly(history));
                    }
                }
                for (history, class, project) in &item_required_scopes {
                    extra_known.push(crate::mcp::RejectedKnownScope::Boundary {
                        history,
                        class: Some(*class),
                        project: Some(crate::mcp::RequiredProjectScope::from_option(
                            project.as_ref(),
                        )),
                    });
                }
                if let Some(known_notes) = item_known_notes.as_deref() {
                    for (history, facts) in known_notes {
                        extra_known
                            .push(crate::mcp::RejectedKnownScope::NoteFacts { history, facts });
                    }
                }
                let settled = provider
                    .settle_proposal_fatal_error(
                        batch_checkpoint,
                        None,
                        &extra_known,
                        &rejected_deltas,
                        extra_item_foreign,
                        error,
                    )
                    .await;
                if name == ToolName::LinkMany {
                    *already_settled = true;
                }
                return Err(settled);
            }
        }
    }
    if planned
        .iter()
        .all(|item| matches!(item, ProposalLink::Rejected { .. }))
    {
        for (id, kind) in trigger_foreign_spaces {
            if provider.auth.pinned_write_space() != Some(id)
                && provider.auth.can_access_space_wide(id)
            {
                super::super::super::merge_foreign_space(
                    &mut observed_non_primary_spaces,
                    id.clone(),
                    *kind,
                );
            }
        }
        let trigger_known: Vec<crate::mcp::RejectedKnownScope<'_>> = trigger_histories
            .iter()
            .map(crate::mcp::RejectedKnownScope::SpaceOnly)
            .collect();
        let settled = provider
            .settle_proposal_fatal_error(
                batch_checkpoint,
                None,
                &trigger_known,
                &rejected_deltas,
                observed_non_primary_spaces,
                DomainError::ResourceNotFound.into(),
            )
            .await;
        *already_settled = true;
        return Err(settled);
    }
    let mut ready_scopes = std::collections::BTreeSet::<&HistoryScope>::new();
    let mut ready_known_scopes: Vec<crate::mcp::RejectedKnownScope<'_>> = planned
        .iter()
        .filter_map(|item| match item {
            ProposalLink::Ready(plan) if ready_scopes.insert(&plan.scope) => {
                Some(crate::mcp::RejectedKnownScope::SpaceOnly(&plan.scope))
            }
            _ => None,
        })
        .collect();
    for history in trigger_histories {
        if ready_scopes.insert(history) {
            ready_known_scopes.push(crate::mcp::RejectedKnownScope::SpaceOnly(history));
        }
    }
    let (collapse_indices, live_foreign) = match provider
        .settle_batch_proposal_egress(
            batch_checkpoint,
            None,
            &ready_known_scopes,
            rejected_deltas,
            observed_non_primary_spaces.clone(),
            trigger_foreign_spaces.clone(),
        )
        .await
    {
        Ok(settled) => settled,
        Err(error) => {
            if name == ToolName::LinkMany {
                *already_settled = true;
            }
            return Err(error);
        }
    };
    for (id, kind) in live_foreign {
        super::super::super::merge_foreign_space(&mut observed_non_primary_spaces, id, kind);
    }
    for index in collapse_indices {
        planned[index] = ProposalLink::Rejected {
            error: DomainError::ResourceNotFound.code().to_owned(),
        };
    }
    Ok((planned, observed_non_primary_spaces))
}

pub(in crate::mcp) async fn describe_links(
    call: &ToolCallContext<'_>,
    plans: &[ProposalLink],
) -> Result<Value, PortError> {
    use crate::mcp::note_tools::{PreviewEndpoint, verify_preview_endpoints};
    human(call)?;
    let mut groups = BTreeMap::<&HistoryScope, Vec<PreviewEndpoint<'_>>>::new();
    let mut output = Vec::with_capacity(plans.len());
    for (index, item) in plans.iter().enumerate() {
        let plan = match item {
            ProposalLink::Ready(plan) => plan,
            ProposalLink::Rejected { error } => {
                output.push(json!({"index": index, "ok": false, "error": error}));
                continue;
            }
        };
        // A ready step remains executable in the persisted plan. A failed
        // recheck must stop preview, never display it as a rejected step.
        let scope = call.confined_space(plan.scope.clone()).await?;
        let (class, _) = authorize_source(
            call,
            &scope,
            &plan.source,
            plan.source_project.as_ref(),
            None,
            false,
            None,
            None,
            corpus::ReadOnlyReconfinement::Immediate,
        )
        .await?;
        authorize_target(
            call,
            &scope,
            &plan.source,
            &plan.target,
            false,
            None,
            None,
            None,
            None,
            corpus::ReadOnlyReconfinement::Immediate,
        )
        .await?;
        super::super::super::note_tools::authorize_proposal_note_class(class)?;
        let endpoints = groups.entry(&plan.scope).or_default();
        endpoints.push(PreviewEndpoint {
            note: &plan.source,
            project: &plan.source_project,
            source_revision: Some(
                plan.expected_revision
                    .as_ref()
                    .ok_or(DomainError::ResourceNotFound)?,
            ),
        });
        if let Target::Stable { note, project, .. } = &plan.target {
            endpoints.push(PreviewEndpoint {
                note,
                project,
                source_revision: None,
            });
        }
        let target = match &plan.target {
            Target::Stable {
                note,
                project,
                alias,
                ..
            } => json!({
                "noteId": note,
                "projectFolder": project,
                "label": alias.as_ref().map(|alias| alias.title.as_str()),
            }),
            Target::Authored { name } => json!({"title": name}),
        };
        output.push(json!({
            "index": index,
            "ok": true,
            "source": {
                "spaceId": plan.scope.space_id,
                "noteId": plan.source,
                "projectFolder": plan.source_project,
                "expectedRevision": plan.expected_revision,
            },
            "target": target,
            "relation": plan.relation,
        }));
    }
    for (history, endpoints) in groups {
        let scope = call.confined_space(history.clone()).await?;
        verify_preview_endpoints(call, &scope, &endpoints).await?;
    }
    Ok(json!({"links": output}))
}

pub(in crate::mcp) async fn apply_links(
    call: &ToolCallContext<'_>,
    name: ToolName,
    plans: &[ProposalLink],
    witness: &ChatProposalWitness,
    mut step_identity: impl FnMut(u16, &HistoryScope) -> Result<CommandIdentity, PortError> + Send,
) -> Result<Value, PortError> {
    const LABEL: &str = "notarium.confirmed-link-receipt.v1";
    human(call)?;
    if !matches!(name, ToolName::Link | ToolName::LinkMany) {
        return Err(invalid(ValidationReason::InvalidQuery));
    }
    let single = name == ToolName::Link;
    if plans.is_empty() || plans.len() > 100 || (single && plans.len() != 1) {
        return Err(invalid(ValidationReason::InvalidLimit));
    }
    let mut applied = BTreeMap::<Source, RevisionId>::new();
    let mut output = Vec::with_capacity(plans.len());
    for (index, item) in plans.iter().enumerate() {
        let plan = match item {
            ProposalLink::Ready(plan) => plan,
            ProposalLink::Rejected { error } if !single => {
                output.push(json!({"index": index, "ok": false, "error": error}));
                continue;
            }
            ProposalLink::Rejected { .. } => return Err(invalid(ValidationReason::InvalidState)),
        };
        let source = (plan.scope.clone(), plan.source.clone());
        let attempt = async {
            let scope = call.confined_space(plan.scope.clone()).await?;
            let ordinal =
                u16::try_from(index).map_err(|_| invalid(ValidationReason::InvalidLimit))?;
            let identity = step_identity(ordinal, &plan.scope)?;
            let pinned = scope
                .clone()
                .with_confirmed_chat_step(witness.clone(), &identity)?
                .with_confirmed_note_projects(
                    notarium_core::ports::ConfirmedProject::from_option(
                        plan.source_project.clone(),
                    ),
                    match &plan.target {
                        Target::Stable { project, .. } => Some(
                            notarium_core::ports::ConfirmedProject::from_option(project.clone()),
                        ),
                        Target::Authored { .. } => None,
                    },
                )?;
            let proof = authorize_confirmed_link(call, &pinned, plan).await?;
            let pinned = call.fence_confirmed_effect(pinned).await?;
            let revision = applied
                .get(&source)
                .or(plan.expected_revision.as_ref())
                .ok_or_else(|| invalid(ValidationReason::InvalidState))?
                .clone();
            let persisted = if let Some(digest) = proof {
                call.registry
                    .engine
                    .replay_note_write(
                        pinned,
                        plan.proof_mutation(identity, digest, Some(revision)),
                    )
                    .await?
                    .ok_or(DomainError::ResourceNotFound)?
            } else {
                let mut mutation = plan.mutation(identity);
                mutation.preconditions.revision = Some(revision);
                call.registry.engine.link(pinned, mutation).await?
            };
            call.mark_write_outcome(persisted.replayed);
            check_note_receipt(
                LABEL,
                &plan.scope,
                &plan.source,
                persisted.receipt.scope(),
                &persisted.value.note,
            )?;
            Ok::<_, PortError>(persisted.value.revision)
        }
        .await;
        match attempt {
            Ok(revision) => {
                // Revalidate live human authority on the Space, source, and target
                // after reading the newly committed revision so a revoked member
                // never receives newly-read metadata while preserving the receipt.
                let map_post_commit_recheck = |error: PortError| match error {
                    PortError::Domain(
                        DomainError::AuthenticationFailed
                        | DomainError::AccessDenied
                        | DomainError::ResourceNotFound
                        | DomainError::SpaceReadOnly
                        | DomainError::AbilityWriteForbidden,
                    ) => error,
                    other => finish_commit_receipt_error(LABEL, !call.has_real_commit(), other),
                };
                let fresh = call
                    .registry
                    .control
                    .revalidate_proposal_human(
                        call.account(),
                        notarium_core::auth::ProposalHumanAccess::Write,
                    )
                    .await
                    .map_err(map_post_commit_recheck)?;
                call.revalidate_external_reads_with(&fresh)
                    .map_err(map_post_commit_recheck)?;
                let fresh_scope = SpaceContext::new(fresh, plan.scope.clone(), call.budget())
                    .map_err(|err| map_post_commit_recheck(PortError::Domain(err)))?;
                let _ = authorize_confirmed_link(call, &fresh_scope, plan)
                    .await
                    .map_err(map_post_commit_recheck)?;
                let mut result =
                    json!({"ok": true, "noteId": plan.source, "versionToken": revision});
                if single {
                    return Ok(result);
                }
                result["index"] = json!(index);
                output.push(result);
                applied.insert(source, revision);
            }
            Err(error @ PortError::Domain(DomainError::AuthenticationFailed)) => return Err(error),
            Err(error) if single || !PendingTaint::commits_on_error(&error) => {
                return Err(if call.has_committed() {
                    finish_commit_receipt_error(LABEL, !call.has_real_commit(), error)
                } else {
                    call.map_write_error(LABEL, error)
                });
            }
            Err(error) => match call.map_write_error(LABEL, error) {
                PortError::Domain(domain) => {
                    output.push(json!({"index": index, "ok": false, "error": domain.code()}));
                }
                other => return Err(other),
            },
        }
    }
    Ok(json!({"results": output}))
}
