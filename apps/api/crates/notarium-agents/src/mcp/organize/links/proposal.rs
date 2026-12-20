use notarium_core::{
    error::{CommitEffect, OperationalFailure, RetryAdvice},
    ids::SpaceSeq,
    ports::{ChangeKind, ChangeRead, ChangeReadResult, ChatProposalWitness, EntityId, PageLimit},
    receipt::{ChangeCursor, MutationReceiptToken},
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
) -> Result<DocClass, PortError> {
    let source_class = match corpus::note_in_space_preflight(call, scope, &plan.source).await {
        Ok(source) => {
            corpus::admit_note_write(call, scope, &source).await?;
            super::super::super::note_tools::authorize_proposal_note_class(source.facts.class)?;
            super::super::super::note_tools::authorize_note_write(scope, &source.facts)?;
            source.facts.class
        }
        Err(PortError::Domain(DomainError::ResourceNotFound)) => {
            let class = authorize_trashed_replay_source(call, scope, &plan.source).await?;
            super::super::super::note_tools::authorize_proposal_note_class(class)?;
            class
        }
        Err(error) => return Err(error),
    };
    if let Target::Stable { note, alias, .. } = &plan.target {
        let expected_rev = alias.as_ref().map(|alias| alias.revision.clone());
        let found = call
            .registry
            .engine
            .get_note_metadata(
                scope.clone(),
                GetNote {
                    note: note.clone(),
                    revision: expected_rev.clone(),
                    causal: CausalBasis::Exact(ReceiptSet::default()),
                },
            )
            .await?;
        if found.metadata.reference().space_id != scope.scope().space_id
            || found.metadata.reference().note_id != *note
            || expected_rev
                .as_ref()
                .is_some_and(|rev| found.metadata.revision() != rev)
            || super::super::super::note_tools::is_note_metadata_hidden(&found.metadata, true)
        {
            return Err(DomainError::ResourceNotFound.into());
        }
        if let Some(alias) = alias {
            let title = found
                .provenance
                .as_ref()
                .map(|metadata| metadata.title.trim());
            if title != Some(alias.title.as_str()) {
                return Err(invalid(ValidationReason::SourceMismatch));
            }
        }
    }
    Ok(source_class)
}

pub(in crate::mcp) async fn plan_links(
    call: &ToolCallContext<'_>,
    provider: &ToolCallContext<'_>,
    name: ToolName,
    args: Value,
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
            let (provider_scope, provider_note) = corpus::locate_note_preflight(provider, &source)
                .await
                .map_err(|err| provider.collapse_hidden(err))?;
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
            let scope = call.space(provider_scope.scope().clone())?;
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
                let item_skill_spaces =
                    provider.observed_non_primary_skill_spaces_since(&item_checkpoint);
                provider.rollback_egress(item_checkpoint);
                let mut item_witnesses = std::collections::BTreeMap::new();
                if let Some((space_id, kind)) = item_non_primary_space {
                    record_foreign(&mut observed_non_primary_spaces, space_id.clone(), kind);
                    record_foreign(&mut item_witnesses, space_id, kind);
                }
                for skill_space in item_skill_spaces {
                    record_foreign(
                        &mut observed_non_primary_spaces,
                        skill_space.clone(),
                        super::super::super::ForeignSpaceWitnessKind::Skill,
                    );
                    record_foreign(
                        &mut item_witnesses,
                        skill_space,
                        super::super::super::ForeignSpaceWitnessKind::Skill,
                    );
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
                planned.push(ProposalLink::Rejected {
                    error: error.code().to_owned(),
                });
            }
            Err(error) => {
                let skill_spaces =
                    provider.observed_non_primary_skill_spaces_since(&plan_checkpoint);
                provider.rollback_egress(plan_checkpoint);
                if notarium_core::auth::PendingTaint::commits_on_error(&error) {
                    if let Some((space_id, kind)) = item_non_primary_space {
                        record_foreign(&mut observed_non_primary_spaces, space_id, kind);
                    }
                    for skill_space in skill_spaces {
                        record_foreign(
                            &mut observed_non_primary_spaces,
                            skill_space,
                            super::super::super::ForeignSpaceWitnessKind::Skill,
                        );
                    }
                    for (space_id, kind) in &observed_non_primary_spaces {
                        provider.witness_foreign_space_error(space_id, *kind)?;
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
        return Err(DomainError::ResourceNotFound.into());
    }
    Ok((planned, observed_non_primary_spaces))
}

pub(super) async fn exact_link_revisions_batch(
    call: &ToolCallContext<'_>,
    scope: &SpaceContext,
    items: &[(NoteId, MutationReceiptToken)],
) -> Result<BTreeMap<SpaceSeq, RevisionId>, PortError> {
    if items.is_empty() {
        return Ok(BTreeMap::new());
    }
    const PAGE_SIZE: u16 = 200;
    let mut expected: BTreeMap<SpaceSeq, NoteId> = BTreeMap::new();
    for (source, receipt) in items {
        scope.scope().check(receipt.scope())?;
        let seq = receipt.seq();
        if seq == SpaceSeq::ZERO {
            return Err(invalid(ValidationReason::SourceMismatch));
        }
        if let Some(prev) = expected.get(&seq) {
            if prev != source {
                return Err(invalid(ValidationReason::SourceMismatch));
            }
        } else {
            expected.insert(seq, source.clone());
        }
    }
    let mut spans: Vec<(SpaceSeq, SpaceSeq)> = Vec::new();
    for &seq in expected.keys() {
        if let Some(last) = spans.last_mut()
            && seq.get() == last.1.get().saturating_add(1)
        {
            last.1 = seq;
        } else {
            spans.push((seq, seq));
        }
    }
    let limit = PageLimit::new(PAGE_SIZE)?;
    let mut resolved: BTreeMap<SpaceSeq, RevisionId> = BTreeMap::new();
    for (span_start, span_end) in spans {
        let mut after_seq = SpaceSeq::new(span_start.get() - 1)?;
        loop {
            let after = ChangeCursor {
                scope: scope.scope().clone(),
                after: after_seq,
            };
            let result = call
                .registry
                .engine
                .read_changes(
                    call.refresh_space(scope)?.with_preflight_taint(),
                    ChangeRead::Log {
                        after,
                        through: span_end,
                        limit,
                    },
                )
                .await?;
            let ChangeReadResult::Log(page) = result else {
                return Err(invalid(ValidationReason::SourceMismatch));
            };
            if page.cutoff != span_end || page.next.scope != *scope.scope() {
                return Err(invalid(ValidationReason::SourceMismatch));
            }
            for change in page.changes {
                let seq = change.cursor.after;
                if let Some(expected_source) = expected.get(&seq) {
                    if change.cursor.scope != *scope.scope()
                        || change.command_range.first_seq != seq
                        || change.command_range.last_seq != seq
                        || change.entity != EntityId::Note(expected_source.clone())
                        || change.kind != ChangeKind::Edit
                        || change.lifecycle != Lifecycle::Active
                    {
                        return Err(invalid(ValidationReason::SourceMismatch));
                    }
                    resolved.insert(seq, change.revision);
                }
            }
            if page.complete {
                break;
            }
            if page.next.after <= after_seq || page.next.after > span_end {
                return Err(invalid(ValidationReason::SourceMismatch));
            }
            after_seq = page.next.after;
        }
    }
    if resolved.len() != expected.len() {
        return Err(invalid(ValidationReason::SourceMismatch));
    }
    Ok(resolved)
}

pub(super) async fn exact_link_revision(
    call: &ToolCallContext<'_>,
    scope: &SpaceContext,
    source: &NoteId,
    receipt: &MutationReceiptToken,
) -> Result<RevisionId, PortError> {
    scope.scope().check(receipt.scope())?;
    let seq = receipt.seq();
    let after = ChangeCursor {
        scope: receipt.scope().clone(),
        after: SpaceSeq::new(seq.get() - 1)?,
    };
    let result = call
        .registry
        .engine
        .read_changes(
            call.refresh_space(scope)?.with_preflight_taint(),
            ChangeRead::Log {
                after,
                through: seq,
                limit: PageLimit::new(1)?,
            },
        )
        .await?;
    let ChangeReadResult::Log(page) = result else {
        return Err(invalid(ValidationReason::SourceMismatch));
    };
    if page.cutoff != seq || page.changes.len() != 1 || page.next.scope != *receipt.scope() {
        return Err(invalid(ValidationReason::SourceMismatch));
    }
    let change = page.changes.into_iter().next().expect("one result");
    if change.cursor.scope != *receipt.scope()
        || change.cursor.after != seq
        || change.command_range.first_seq != seq
        || change.command_range.last_seq != seq
        || change.entity != EntityId::Note(source.clone())
        || change.kind != ChangeKind::Edit
        || change.lifecycle != Lifecycle::Active
    {
        return Err(invalid(ValidationReason::SourceMismatch));
    }
    Ok(change.revision)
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
    human(call)?;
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
        let scope = call.space(plan.scope.clone())?;
        super::super::super::note_tools::authorize_proposal_note_class(
            authorize(call, &scope, plan, false).await?,
        )?;
        // A folder move can change both endpoints without revising either
        // note. Observe their current projects together before previewing.
        let mut endpoints = vec![(&plan.source, &plan.source_project)];
        if let Target::Stable { note, project, .. } = &plan.target {
            endpoints.push((note, project));
        }
        let requests = endpoints
            .iter()
            .map(|(note, _)| GetNote {
                note: (*note).clone(),
                revision: None,
                causal: CausalBasis::Exact(ReceiptSet::default()),
            })
            .collect();
        let snapshots = call
            .registry
            .engine
            .get_note_metadata_batch(call.refresh_space(&scope)?, requests)
            .await?;
        if snapshots.len() != endpoints.len() {
            return Err(invalid(ValidationReason::SourceMismatch));
        }
        for ((id, project), metadata) in endpoints.into_iter().zip(snapshots) {
            let metadata = metadata.ok_or(DomainError::ResourceNotFound)?;
            if metadata.reference().space_id != plan.scope.space_id
                || metadata.reference().note_id != *id
                || metadata.current_project().as_ref().map(|p| &p.folder_id) != project.as_ref()
                || super::super::super::note_tools::is_note_metadata_hidden(&metadata, false)
            {
                return Err(DomainError::ResourceNotFound.into());
            }
            if id == &plan.source && plan.expected_revision.as_ref() != Some(metadata.revision()) {
                return Err(DomainError::RevisionConflict {
                    current: metadata.revision().clone(),
                    lineage: None,
                }
                .into());
            }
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
            let scope = call.space(plan.scope.clone())?;
            let ordinal =
                u16::try_from(index).map_err(|_| invalid(ValidationReason::InvalidLimit))?;
            let identity = step_identity(ordinal, &plan.scope)?;
            let pinned = scope
                .clone()
                .with_confirmed_chat_step(witness.clone(), &identity)?
                .with_confirmed_note_projects(
                    plan.source_project.clone(),
                    match &plan.target {
                        Target::Stable { project, .. } => Some(project.clone()),
                        Target::Authored { .. } => None,
                    },
                )?;
            let pinned = call.fence_confirmed_effect(pinned).await?;
            let _ = authorize_confirmed_link(call, &pinned, plan).await?;
            let mut mutation = plan.mutation(identity);
            mutation.preconditions.revision = Some(
                applied
                    .get(&source)
                    .or(plan.expected_revision.as_ref())
                    .ok_or_else(|| invalid(ValidationReason::InvalidState))?
                    .clone(),
            );
            let persisted = call.registry.engine.link(pinned, mutation).await?;
            call.mark_committed();
            if persisted.value.source != plan.source {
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
            // The committed note revision comes from the exact receipt event.
            // A fresh tip read could include an intervening manual edit and
            // accidentally authorize the next link on content never reviewed.
            let revision = exact_link_revision(call, &scope, &plan.source, &persisted.receipt)
                .await
                .map_err(post_commit_link_error)?;
            Ok::<_, PortError>(revision)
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
