use notarium_core::{
    error::{CommitEffect, OperationalFailure, RetryAdvice},
    ports::ChatProposalWitness,
};

use crate::mcp::{EgressTarget, derive_digest};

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
        _ => Err(DomainError::ResourceNotFound.into()),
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
            let class = authorize_trashed_replay_source(call, scope, &plan.source).await?;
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
        _ => return Err(DomainError::ResourceNotFound.into()),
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
    let plan_checkpoint = provider.egress_checkpoint();
    let mut observed_non_primary_spaces =
        std::collections::BTreeMap::<SpaceId, super::super::super::ForeignSpaceWitnessKind>::new();
    let mut preserved_error_notes = Vec::new();
    let mut observed = BTreeMap::<Source, (RevisionId, Option<FolderId>)>::new();
    let mut planned = Vec::with_capacity(links.len());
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
            if source_note.facts.class == DocClass::Skill {
                if is_non_primary {
                    item_non_primary_space = Some((
                        provider_scope.scope().space_id.clone(),
                        super::super::super::ForeignSpaceWitnessKind::Skill,
                    ));
                    provider.record_skill_space_witness(&provider_scope.scope().space_id)?;
                } else {
                    corpus::record_note_origin_by_id(provider, &provider_scope, &source)
                        .await
                        .map_err(|err| provider.collapse_hidden(err))?;
                }
            } else if source_note.facts.class == DocClass::Profile {
                corpus::record_note_origin_by_id(provider, &provider_scope, &source)
                    .await
                    .map_err(|err| provider.collapse_hidden(err))?;
            }
            super::super::super::note_tools::authorize_proposal_note_class(
                source_note.facts.class,
            )?;
            super::super::super::note_tools::authorize_note_write(&scope, &source_note.facts)?;
            let plan =
                plan_link_located(call, Some(provider), scope, source_note, &link.edge, true)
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
                for skill_space in
                    provider.observed_non_primary_skill_spaces_since(&item_checkpoint)
                {
                    record_foreign(
                        &mut observed_non_primary_spaces,
                        skill_space,
                        super::super::super::ForeignSpaceWitnessKind::Skill,
                    );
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
                let item_observed_spaces =
                    provider.observed_foreign_error_spaces_since(&item_checkpoint);
                let item_error_notes: Vec<_> = provider
                    .observed_note_witnesses_since(&item_checkpoint)
                    .into_iter()
                    .filter(|witness| match &error {
                        DomainError::ValidationFailed { diagnostic }
                            if diagnostic.reason == ValidationReason::InvalidQuery =>
                        {
                            true
                        }
                        DomainError::AbilityWriteForbidden => {
                            witness.class == DocClass::Skill
                                && provider.auth.pinned_write_space()
                                    == Some(&witness.reference.space_id)
                        }
                        DomainError::SpaceReadOnly => witness.class == DocClass::Profile,
                        _ => false,
                    })
                    .collect();
                provider.rollback_egress(item_checkpoint);
                let mut item_witnesses = std::collections::BTreeMap::new();
                if let Some((space_id, kind)) = item_non_primary_space {
                    record_foreign(&mut observed_non_primary_spaces, space_id.clone(), kind);
                    record_foreign(&mut item_witnesses, space_id, kind);
                }
                for (space_id, kind) in item_observed_spaces {
                    record_foreign(&mut observed_non_primary_spaces, space_id.clone(), kind);
                    record_foreign(&mut item_witnesses, space_id, kind);
                }
                for (space_id, kind) in item_witnesses {
                    if let Err(witness_err) = provider.witness_foreign_space_error(&space_id, kind)
                    {
                        provider.rollback_egress(plan_checkpoint);
                        for (foreign_space, foreign_kind) in &observed_non_primary_spaces {
                            provider.witness_foreign_space_error(foreign_space, *foreign_kind)?;
                        }
                        return Err(witness_err);
                    }
                }
                for witness in item_error_notes {
                    preserved_error_notes.push(witness.clone());
                    provider.record_note_witness(witness)?;
                }
                planned.push(ProposalLink::Rejected {
                    error: error.code().to_owned(),
                });
            }
            Err(error) => {
                let observed_spaces =
                    provider.observed_foreign_error_spaces_since(&plan_checkpoint);
                let item_error_notes: Vec<_> = provider
                    .observed_note_witnesses_since(&item_checkpoint)
                    .into_iter()
                    .filter(|witness| match &error {
                        PortError::Domain(DomainError::ValidationFailed { diagnostic })
                            if diagnostic.reason == ValidationReason::InvalidQuery =>
                        {
                            true
                        }
                        PortError::Domain(DomainError::AbilityWriteForbidden) => {
                            witness.class == DocClass::Skill
                                && provider.auth.pinned_write_space()
                                    == Some(&witness.reference.space_id)
                        }
                        PortError::Domain(DomainError::SpaceReadOnly) => {
                            witness.class == DocClass::Profile
                        }
                        _ => false,
                    })
                    .collect();
                provider.rollback_egress(plan_checkpoint);
                if notarium_core::auth::PendingTaint::commits_on_error(&error) {
                    if let Some((space_id, kind)) = item_non_primary_space {
                        record_foreign(&mut observed_non_primary_spaces, space_id, kind);
                    }
                    for (space_id, kind) in observed_spaces {
                        record_foreign(&mut observed_non_primary_spaces, space_id, kind);
                    }
                    for (space_id, kind) in &observed_non_primary_spaces {
                        provider.witness_foreign_space_error(space_id, *kind)?;
                    }
                    for witness in preserved_error_notes.into_iter().chain(item_error_notes) {
                        provider.record_note_witness(witness)?;
                    }
                }
                return Err(error);
            }
        }
    }
    if planned
        .iter()
        .all(|item| matches!(item, ProposalLink::Rejected { .. }))
    {
        provider.rollback_egress(plan_checkpoint);
        for (space_id, kind) in &observed_non_primary_spaces {
            provider.witness_foreign_space_error(space_id, *kind)?;
        }
        for witness in preserved_error_notes {
            provider.record_note_witness(witness)?;
        }
        return Err(DomainError::ResourceNotFound.into());
    }
    Ok((planned, observed_non_primary_spaces))
}

fn unknown(error: PortError) -> PortError {
    super::super::super::note_tools::batch_operational_error(
        "notarium.confirmed-link-receipt.v1",
        error,
        true,
    )
}

fn post_commit_link_error(error: PortError) -> PortError {
    match unknown(error) {
        PortError::Domain(domain) => PortError::Unavailable(
            OperationalFailure::new(
                derive_digest(
                    "notarium.confirmed-link-receipt.v1",
                    &[domain.code().as_bytes()],
                ),
                CommitEffect::Unknown,
                RetryAdvice::RetrySameCommand,
                true,
            )
            .expect("same-command retry has durable identity"),
        ),
        other => other,
    }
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
        super::super::super::note_tools::authorize_proposal_note_class(
            authorize(call, &scope, plan, false, None).await?,
        )?;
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
    human(call)?;
    if !matches!(name, ToolName::Link | ToolName::LinkMany) {
        return Err(DomainError::ResourceNotFound.into());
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
            let pinned = call.fence_confirmed_effect(pinned).await?;
            let proof = authorize_confirmed_link(call, &pinned, plan).await?;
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
            call.mark_committed();
            if persisted.value.note != plan.source || persisted.receipt.scope() != &plan.scope {
                return Err(PortError::Unavailable(
                    OperationalFailure::new(
                        derive_digest("notarium.confirmed-link-receipt.v1", &[b"source_mismatch"]),
                        CommitEffect::Unknown,
                        RetryAdvice::RetrySameCommand,
                        true,
                    )
                    .expect("same-command retry has durable identity"),
                ));
            }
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
                    other => post_commit_link_error(other),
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
            Err(error) => {
                match super::super::super::note_tools::batch_operational_error(
                    "notarium.confirmed-link-receipt.v1",
                    error,
                    !applied.is_empty(),
                ) {
                    PortError::Domain(domain)
                        if !single
                            && !matches!(
                                domain,
                                DomainError::AuthenticationFailed | DomainError::RateLimited { .. }
                            ) =>
                    {
                        output.push(json!({"index": index, "ok": false, "error": domain.code()}));
                    }
                    other => return Err(other),
                }
            }
        }
    }
    Ok(json!({"results": output}))
}
