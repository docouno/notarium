use notarium_core::ports::ChatProposalWitness;

use crate::mcp::EgressTarget;

use super::*;

type Source = (HistoryScope, NoteId);

#[derive(Clone, Deserialize, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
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
            let (class, _) = authorize_trashed_replay_source(call, scope, &plan.source).await?;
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

pub(in crate::mcp) async fn plan_links(
    call: &ToolCallContext<'_>,
    provider: &ToolCallContext<'_>,
    name: ToolName,
    args: Value,
    note_scope: Option<notarium_core::model::HistoryScope>,
) -> Result<
    (
        Vec<ProposalLink>,
        std::collections::BTreeMap<SpaceId, super::super::super::ForeignSpaceWitnessKind>,
    ),
    PortError,
> {
    human(call)?;
    let links = match name {
        ToolName::Link => vec![decode(args)?],
        ToolName::LinkMany => decode::<LinkManyInput>(args)?.links,
        _ => return Err(invalid(ValidationReason::InvalidQuery)),
    };
    if links.is_empty() || links.len() > 100 {
        return Err(invalid(ValidationReason::InvalidLimit));
    }
    let record_foreign =
        |map: &mut std::collections::BTreeMap<
            SpaceId,
            super::super::super::ForeignSpaceWitnessKind,
        >,
         space_id: SpaceId,
         kind: super::super::super::ForeignSpaceWitnessKind| {
            map.entry(space_id)
                .and_modify(|cur| *cur = (*cur).max(kind))
                .or_insert(kind);
        };
    let mut observed_non_primary_spaces =
        std::collections::BTreeMap::<SpaceId, super::super::super::ForeignSpaceWitnessKind>::new();
    let mut observed = BTreeMap::<Source, (RevisionId, Option<FolderId>)>::new();
    let mut planned = Vec::with_capacity(links.len());
    struct RejectedLinkDelta {
        index: usize,
        delta: BranchEgressScope,
        foreign: std::collections::BTreeMap<SpaceId, super::super::super::ForeignSpaceWitnessKind>,
    }
    let batch_checkpoint = provider.egress_checkpoint();
    let mut rejected_deltas = Vec::<RejectedLinkDelta>::new();
    for link in links {
        let item_checkpoint = provider.egress_checkpoint();
        let mut item_non_primary_space: Option<(
            SpaceId,
            super::super::super::ForeignSpaceWitnessKind,
        )> = None;
        let attempted = async {
            let source = NoteId::parse(&link.source)?;
            super::validate_single_link(&source, &link.edge)?;
            let (provider_scope, provider_note) = if name == ToolName::Link {
                let target_scope = note_scope
                    .as_ref()
                    .ok_or_else(|| invalid(ValidationReason::InvalidState))?;
                let provider_scope = provider.confined_space(target_scope.clone()).await?;
                let provider_note =
                    corpus::note_in_space_preflight(provider, &provider_scope, &source)
                        .await
                        .map_err(|err| provider.collapse_hidden(err))?;
                (provider_scope, provider_note)
            } else {
                corpus::locate_note_preflight(provider, &source)
                    .await
                    .map_err(|err| provider.collapse_hidden(err))?
            };
            let is_non_primary = provider
                .auth
                .pinned_write_space()
                .is_some_and(|pin| pin != &provider_scope.scope().space_id);
            if is_non_primary {
                item_non_primary_space = Some((
                    provider_scope.scope().space_id.clone(),
                    super::super::super::ForeignSpaceWitnessKind::Metadata,
                ));
            }
            corpus::admit_provider_note_read(provider, &provider_scope, &provider_note)
                .await
                .map_err(|err| provider.collapse_hidden(err))?;
            if is_non_primary && provider_note.facts.class == DocClass::Skill {
                item_non_primary_space = Some((
                    provider_scope.scope().space_id.clone(),
                    super::super::super::ForeignSpaceWitnessKind::Skill,
                ));
            }
            let scope = call.confined_space(provider_scope.scope().clone()).await?;
            let source_note = corpus::note_in_space(call, &scope, &source).await?;
            corpus::admit_provider_note_read(provider, &provider_scope, &source_note)
                .await
                .map_err(|err| provider.collapse_hidden(err))?;
            if is_non_primary && source_note.facts.class == DocClass::Skill {
                item_non_primary_space = Some((
                    provider_scope.scope().space_id.clone(),
                    super::super::super::ForeignSpaceWitnessKind::Skill,
                ));
            }
            let plan = plan_link_located(
                call,
                Some((provider, &provider_scope)),
                scope,
                source_note,
                &link.edge,
                true,
            )
            .await?;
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
                    record_foreign(&mut observed_non_primary_spaces, space_id, kind);
                }
                planned.push(ProposalLink::Ready(Box::new(plan)));
            }
            Err(PortError::Domain(error))
                if name == ToolName::LinkMany
                    && !provider.egress_overflowed()
                    && !matches!(
                        error,
                        DomainError::AuthenticationFailed | DomainError::RateLimited { .. }
                    )
                    && notarium_core::auth::PendingTaint::commits_on_error(&PortError::Domain(
                        error.clone(),
                    )) =>
            {
                let (delta, mut foreign) =
                    provider.take_settled_rejected_egress_since(item_checkpoint);
                if let Some((id, kind)) = item_non_primary_space {
                    record_foreign(&mut foreign, id, kind);
                }
                let index = planned.len();
                if provider.is_in_app() && (!delta.is_empty() || !foreign.is_empty()) {
                    rejected_deltas.push(RejectedLinkDelta {
                        index,
                        delta,
                        foreign,
                    });
                } else {
                    for (id, kind) in foreign {
                        record_foreign(&mut observed_non_primary_spaces, id, kind);
                    }
                }
                let code = provider.batch_domain_error_code(&error);
                planned.push(ProposalLink::Rejected {
                    error: code.to_owned(),
                });
            }
            Err(error) => {
                if !notarium_core::auth::PendingTaint::commits_on_error(&error) {
                    return Err(error);
                }
                let mut item_foreign = std::collections::BTreeMap::<
                    SpaceId,
                    super::super::super::ForeignSpaceWitnessKind,
                >::new();
                for (id, kind) in
                    provider.foreign_error_spaces(&provider.egress_delta_since(&item_checkpoint))
                {
                    record_foreign(&mut item_foreign, id, kind);
                }
                if let Some((id, kind)) = &item_non_primary_space {
                    record_foreign(&mut item_foreign, id.clone(), *kind);
                }
                let mut prior_foreign = std::collections::BTreeMap::<
                    SpaceId,
                    super::super::super::ForeignSpaceWitnessKind,
                >::new();
                for rejected in &rejected_deltas {
                    for (id, kind) in &rejected.foreign {
                        record_foreign(&mut prior_foreign, id.clone(), *kind);
                    }
                }
                let mut settled = provider
                    .settle_pre_commit_error_delta(item_checkpoint.clone(), None, error)
                    .await;
                if provider.is_in_app() {
                    let mut live_item_foreign = Vec::new();
                    let mut item_foreign_revoked = false;
                    for (id, kind) in item_foreign {
                        let live = match provider
                            .witness_foreign_space_error_if_live(&id, kind)
                            .await
                        {
                            Ok(live) => live,
                            Err(err) => {
                                provider.rollback_egress(item_checkpoint);
                                return Err(err);
                            }
                        };
                        if live {
                            live_item_foreign.push((id, kind));
                        } else {
                            item_foreign_revoked = true;
                        }
                    }
                    if item_foreign_revoked {
                        provider.rollback_egress(item_checkpoint);
                        for (id, kind) in live_item_foreign {
                            provider.witness_foreign_space_error(&id, kind)?;
                        }
                        settled = DomainError::ResourceNotFound.into();
                    }
                    for (id, kind) in prior_foreign {
                        let _ = provider
                            .witness_foreign_space_error_if_live(&id, kind)
                            .await?;
                    }
                }
                return Err(settled);
            }
        }
    }
    if planned
        .iter()
        .all(|item| matches!(item, ProposalLink::Rejected { .. }))
    {
        let mut all_foreign = std::collections::BTreeMap::<
            SpaceId,
            super::super::super::ForeignSpaceWitnessKind,
        >::new();
        for rejected in &rejected_deltas {
            for (id, kind) in &rejected.foreign {
                record_foreign(&mut all_foreign, id.clone(), *kind);
            }
        }
        for (id, kind) in all_foreign {
            let _ = provider
                .witness_foreign_space_error_if_live(&id, kind)
                .await?;
        }
        return Err(DomainError::ResourceNotFound.into());
    }
    if provider.is_in_app() {
        let ready_delta = provider.egress_delta_since(&batch_checkpoint);
        let mut deltas: Vec<&BranchEgressScope> = Vec::with_capacity(rejected_deltas.len() + 1);
        if !ready_delta.is_empty() {
            deltas.push(&ready_delta);
        }
        let ready_foreign = provider.foreign_error_spaces(&ready_delta);
        let mut foreign_checks: Vec<(SpaceId, super::super::super::ForeignSpaceWitnessKind)> =
            observed_non_primary_spaces
                .iter()
                .map(|(id, kind)| (id.clone(), *kind))
                .collect();
        for (id, kind) in &ready_foreign {
            foreign_checks.push((id.clone(), *kind));
        }
        for rejected in &rejected_deltas {
            if !rejected.delta.is_empty() {
                deltas.push(&rejected.delta);
            }
            for (id, kind) in &rejected.foreign {
                foreign_checks.push((id.clone(), *kind));
            }
        }
        if !deltas.is_empty() || !foreign_checks.is_empty() {
            let cut =
                match Box::pin(provider.verify_egress_batch_fresh(&deltas, &foreign_checks, None))
                    .await
                {
                    Ok(cut) => cut,
                    Err(err) => {
                        provider.rollback_egress(batch_checkpoint);
                        return Err(err);
                    }
                };
            if !ready_delta.is_empty() && !cut.delta_allowed(provider, &ready_delta, None) {
                provider.rollback_egress(batch_checkpoint);
                let mut all_foreign = observed_non_primary_spaces;
                for (id, kind) in ready_foreign {
                    record_foreign(&mut all_foreign, id, kind);
                }
                for rejected in &rejected_deltas {
                    for (id, kind) in &rejected.foreign {
                        record_foreign(&mut all_foreign, id.clone(), *kind);
                    }
                }
                for (id, kind) in all_foreign {
                    if cut.foreign_allowed(provider, &id, kind) {
                        provider.witness_foreign_space_error(&id, kind)?;
                    }
                }
                return Err(DomainError::ResourceNotFound.into());
            }
            for RejectedLinkDelta {
                index,
                delta,
                foreign,
            } in rejected_deltas
            {
                let delta_ok = delta.is_empty() || cut.delta_allowed(provider, &delta, None);
                let foreign_ok = foreign
                    .iter()
                    .all(|(id, kind)| cut.foreign_allowed(provider, id, *kind));
                for (id, kind) in foreign {
                    if cut.foreign_allowed(provider, &id, kind) {
                        provider.witness_foreign_space_error(&id, kind)?;
                        record_foreign(&mut observed_non_primary_spaces, id, kind);
                    }
                }
                if delta_ok && foreign_ok {
                    if !delta.is_empty() {
                        provider.merge_egress(delta)?;
                    }
                } else {
                    planned[index] = ProposalLink::Rejected {
                        error: DomainError::ResourceNotFound.code().to_owned(),
                    };
                }
            }
        }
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
        )
        .await?;
        authorize_target(call, &scope, &plan.source, &plan.target, false, None, None).await?;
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
            Err(error) if single || !PendingTaint::commits_on_error(&error) => {
                return Err(if call.has_committed() {
                    finish_commit_receipt_error(LABEL, !call.has_real_commit(), error)
                } else {
                    call.map_write_error(LABEL, error)
                });
            }
            Err(error) => match call.map_write_error(LABEL, error) {
                PortError::Domain(domain) if domain != DomainError::AuthenticationFailed => {
                    output.push(json!({"index": index, "ok": false, "error": domain.code()}));
                }
                other => return Err(other),
            },
        }
    }
    Ok(json!({"results": output}))
}
