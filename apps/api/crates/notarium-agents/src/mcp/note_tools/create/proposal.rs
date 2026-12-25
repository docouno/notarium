use std::collections::BTreeMap;

use notarium_core::{
    DomainError,
    auth::PendingTaint,
    classes::DocClass,
    error::{PortError, ValidationReason},
    ids::{ContentDigest, FolderId, NoteId},
    model::HistoryScope,
    patch::CarrierPatchPlan,
    ports::{LinkTarget, Mutation, Preconditions},
    receipt::{CausalBasis, ReceiptSet},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::{
    BatchInput, CreateInput, PreparedDraft, ProjectRoute, ToolCallContext, decode, invalid,
    project_placement, receipt_result, resolve_draft_targets,
};
use crate::mcp::{
    ToolName, corpus,
    note_tools::proposal::{ConfirmedStep, Destination, assert_absent_id, resolve_destination},
};

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(in crate::mcp) struct ProposedCreates {
    project: ProjectRoute,
    batch: bool,
    steps: Vec<CreateStep>,
}

impl ProposedCreates {
    pub(in crate::mcp) fn target_space(&self) -> &notarium_core::ids::SpaceId {
        &self.project.scope.space_id
    }
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(tag = "status", rename_all = "snake_case", deny_unknown_fields)]
enum CreateStep {
    Ready(Box<ProposedDraft>),
    Invalid { code: String },
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct ProposedDraft {
    note: NoteId,
    destination: Destination,
    slug: String,
    folder_page: bool,
    carrier: String,
    link_targets: BTreeMap<NoteId, Option<FolderId>>,
    body_bytes: usize,
    body_hash: ContentDigest,
}

impl ProposedCreates {
    pub(in crate::mcp) fn scope(&self) -> &HistoryScope {
        &self.project.scope
    }

    pub(in crate::mcp) fn tool_name(&self) -> ToolName {
        if self.batch {
            ToolName::CreateNotes
        } else {
            ToolName::CreateNote
        }
    }
}

pub(in crate::mcp::note_tools) async fn describe(
    reviewer: &mut ToolCallContext<'_>,
    plan: &ProposedCreates,
    steps: &ConfirmedStep<'_>,
) -> Result<Value, PortError> {
    let placement = project_placement(reviewer, None, plan.project.clone(), false).await?;
    let mut endpoints = Vec::new();
    let mut notes = Vec::with_capacity(plan.steps.len());
    for (index, step) in plan.steps.iter().enumerate() {
        let detail = match step {
            CreateStep::Ready(draft) => {
                for (target, project) in &draft.link_targets {
                    endpoints.push(super::super::PreviewEndpoint {
                        note: target,
                        project,
                        source_revision: None,
                    });
                }
                let (step, _) = steps(&plan.project.scope, "create_note", index as u16)?;
                let bound = draft.destination.bind(step, None)?;
                let destination = draft
                    .destination
                    .describe(reviewer, &bound, &placement.write_scope, DocClass::UserDoc)
                    .await?;
                let link_targets: Vec<_> = draft
                    .link_targets
                    .iter()
                    .map(|(note, project)| json!({"noteId": note, "projectFolder": project}))
                    .collect();
                json!({
                    "index":index, "noteId":draft.note, "destination":destination,
                    "fileName":format!("{}.md", draft.slug), "folderPage":draft.folder_page,
                    "content":draft.carrier,
                    "linkTargets":link_targets,
                })
            }
            CreateStep::Invalid { code } => json!({ "index":index, "error":code }),
        };
        notes.push(detail);
    }
    super::super::verify_preview_endpoints(reviewer, &placement.read_scope, &endpoints).await?;
    Ok(
        json!({ "spaceId":plan.project.scope.space_id, "projectFolder":plan.project.reference.folder_id, "notes":notes }),
    )
}

/// Exact JSON-escaped UTF-8 byte count of `text` (excluding surrounding quotes),
/// matching `serde_json` string serialization without allocating.
pub(super) fn json_escaped_str_len(text: &str) -> usize {
    text.bytes()
        .map(|b| match b {
            b'"' | b'\\' | 0x08 | 0x0c | b'\n' | b'\r' | b'\t' => 2usize,
            0x00..=0x1f => 6usize,
            _ => 1usize,
        })
        .sum()
}

/// Zero-allocation lower bound on the JSON-serialized `ProposedDraft.carrier`
/// bytes produced by applying `plan` to `draft.body` and splicing `draft.links`
/// (with empty batch bindings, before any batch upgrades).
fn normalized_carrier_lower_bound(
    draft: &super::NoteDraft,
    plan: &CarrierPatchPlan,
    links_escaped_bytes: usize,
) -> Result<usize, PortError> {
    let mut bytes = 2usize; // opening and closing JSON quotes
    let mut cursor = 0usize;
    for edit in &plan.edits {
        let start = edit.bytes.0.start();
        let end = edit.bytes.0.end();
        let prefix = draft
            .body
            .get(cursor..start)
            .ok_or_else(|| invalid(ValidationReason::InvalidState))?;
        bytes = bytes
            .saturating_add(json_escaped_str_len(prefix))
            .saturating_add(json_escaped_str_len(&edit.replacement));
        cursor = end;
    }
    let tail = draft
        .body
        .get(cursor..)
        .ok_or_else(|| invalid(ValidationReason::InvalidState))?;
    bytes = bytes
        .saturating_add(json_escaped_str_len(tail))
        .saturating_add(links_escaped_bytes);
    Ok(bytes)
}

/// Validate pure create argument shape in a single pass and return whether the
/// normalized carrier (including `draft.links`) exceeds the chat proposal
/// envelope lower bound. Callers only enforce the returned `bool` when routing
/// to a proposal, keeping direct primary-Space writes uncapped without double
/// decoding or double `finalize_document`.
pub(in crate::mcp::note_tools) fn validate_create_input(
    tool: ToolName,
    args: &Value,
) -> Result<bool, PortError> {
    let max_body = notarium_core::ports::AppendChat::MAX_STRUCTURED_BODY_BYTES - 256;
    match tool {
        ToolName::CreateNote => {
            let input: CreateInput = decode(args.clone())?;
            let (plan, links_bytes) =
                super::validate_draft_syntax(&input.draft, input.folder_page)?;
            Ok(normalized_carrier_lower_bound(&input.draft, &plan, links_bytes)? > max_body)
        }
        ToolName::CreateNotes => {
            let input: BatchInput = decode(args.clone())?;
            let mut any_valid = false;
            let mut any_fits = false;
            for raw in input.notes {
                if let Ok(draft) = decode::<super::NoteDraft>(raw)
                    && let Ok((plan, links_bytes)) = super::validate_draft_syntax(&draft, false)
                {
                    any_valid = true;
                    if normalized_carrier_lower_bound(&draft, &plan, links_bytes)? <= max_body {
                        any_fits = true;
                        break;
                    }
                }
            }
            if !any_valid {
                return Err(invalid(ValidationReason::InvalidQuery));
            }
            Ok(!any_fits)
        }
        _ => Err(invalid(ValidationReason::InvalidQuery)),
    }
}

pub(in crate::mcp::note_tools) async fn prepare(
    owner: &ToolCallContext<'_>,
    provider: &ToolCallContext<'_>,
    tool: ToolName,
    args: Value,
    project: ProjectRoute,
) -> Result<ProposedCreates, PortError> {
    let (drafts, batch, folder_page) = match tool {
        ToolName::CreateNote => {
            let input: CreateInput = decode(args)?;
            (vec![Ok(input.draft)], false, input.folder_page)
        }
        ToolName::CreateNotes => {
            let input: BatchInput = decode(args)?;
            (input.notes.into_iter().map(decode).collect(), true, false)
        }
        _ => return Err(invalid(ValidationReason::InvalidQuery)),
    };
    let provider_scope = provider
        .confined_space(project.scope.clone())
        .await
        .map_err(|err| provider.collapse_hidden(err))?;
    let place = project_placement(owner, Some((provider, &provider_scope)), project, false).await?;
    let required_project = if place.project.space_metadata_probed {
        crate::mcp::RequiredProjectScope::SpaceWide
    } else {
        crate::mcp::RequiredProjectScope::Project(&place.project.reference.folder_id)
    };
    let required_scope = (
        &place.project.scope,
        Some(DocClass::UserDoc),
        Some(required_project),
    );
    struct InvalidCreateDelta {
        index: usize,
        delta: notarium_core::ports::BranchEgressScope,
        foreign: std::collections::BTreeMap<
            notarium_core::ids::SpaceId,
            crate::mcp::ForeignSpaceWitnessKind,
        >,
    }
    let batch_checkpoint = provider.egress_checkpoint();
    let mut invalid_deltas: Vec<InvalidCreateDelta> = Vec::new();
    let mut steps = Vec::with_capacity(drafts.len());
    for (index, draft) in drafts.into_iter().enumerate() {
        let item_checkpoint = provider.egress_checkpoint();
        let proposed = async {
            let draft = PreparedDraft::new(owner, &place, draft?, folder_page, index as u16, None)?;
            assert_absent_id(
                provider,
                &provider_scope,
                &place.project.reference.folder_id,
                &draft.note,
            )
            .await?;
            let (relative_path, _) = corpus::resolve_create_project_path_suffix(
                provider,
                &place.project,
                &draft.raw_path,
            )
            .await?;
            let (anchor, tail) = resolve_destination(
                owner,
                provider,
                &place.read_scope,
                &place.write_scope,
                &provider_scope,
                Some(place.project.reference.folder_id.clone()),
                &relative_path,
                DocClass::UserDoc,
            )
            .await?;
            if draft.folder_page {
                super::check_cover_destination_with_witness(
                    provider,
                    &provider_scope,
                    &anchor,
                    &tail,
                    None,
                )
                .await?;
            }
            let destination = Destination::new(anchor, tail);
            // Approval governs these exact create bytes. A title reference
            // stays authored until the target is known to exist.
            let targets = resolve_draft_targets(
                owner,
                Some(provider),
                &place.read_scope,
                Some(&place.project.reference.folder_id),
                &draft,
                None,
            )
            .await?;
            let mut link_targets = BTreeMap::new();
            for (target, project, _) in targets {
                if let LinkTarget::Note(note) = target
                    && let Some(previous) = link_targets.insert(note, project.clone())
                    && previous != project
                {
                    provider.rollback_egress(item_checkpoint.clone());
                    return Err(DomainError::ResourceNotFound.into());
                }
            }
            Ok::<_, PortError>(ProposedDraft {
                note: draft.note,
                destination,
                slug: draft.slug,
                folder_page: draft.folder_page,
                carrier: draft.carrier,
                link_targets,
                body_bytes: draft.draft.body.len(),
                body_hash: notarium_syntax::content_digest(&draft.draft.body),
            })
        }
        .await;
        steps.push(match proposed {
            Ok(draft) => CreateStep::Ready(Box::new(draft)),
            Err(PortError::Domain(error))
                if batch
                    && !provider.egress_overflowed()
                    && PendingTaint::commits_on_error(&PortError::Domain(error.clone()))
                    && !matches!(
                        error,
                        DomainError::AuthenticationFailed | DomainError::RateLimited { .. }
                    ) =>
            {
                let (delta, foreign) = provider.take_settled_rejected_egress_since(item_checkpoint);
                if provider.is_in_app() && (!delta.is_empty() || !foreign.is_empty()) {
                    invalid_deltas.push(InvalidCreateDelta {
                        index,
                        delta,
                        foreign,
                    });
                }
                let code = provider.batch_domain_error_code(&error);
                CreateStep::Invalid {
                    code: code.to_owned(),
                }
            }
            Err(error) => {
                let mut prior_foreign = std::collections::BTreeMap::<
                    notarium_core::ids::SpaceId,
                    crate::mcp::ForeignSpaceWitnessKind,
                >::new();
                for invalid in &invalid_deltas {
                    for (id, kind) in &invalid.foreign {
                        prior_foreign
                            .entry(id.clone())
                            .and_modify(|cur| *cur = (*cur).max(*kind))
                            .or_insert(*kind);
                    }
                }
                let settled = provider
                    .settle_pre_commit_error_delta(batch_checkpoint, Some(required_scope), error)
                    .await;
                if provider.is_in_app() && PendingTaint::commits_on_error(&settled) {
                    for (id, kind) in prior_foreign {
                        let _ = provider
                            .witness_foreign_space_error_if_live(&id, kind)
                            .await?;
                    }
                }
                return Err(settled);
            }
        });
    }
    let has_ready = steps
        .iter()
        .any(|step| matches!(step, CreateStep::Ready(_)));
    corpus::record_folder_origin(provider, &provider_scope, &place.project.reference)
        .await
        .map_err(|err| provider.collapse_hidden(err))?;
    if has_ready && provider.is_in_app() {
        let mut witnessed_anchors =
            std::collections::BTreeSet::from([place.project.reference.clone()]);
        let mut extra_anchors = Vec::new();
        for step in &steps {
            if let CreateStep::Ready(draft) = step
                && witnessed_anchors.insert(draft.destination.anchor.clone())
            {
                extra_anchors.push(draft.destination.anchor.clone());
            }
        }
        if !extra_anchors.is_empty() {
            let project_pin = crate::mcp::note_tools::hidden_note_project_pin(
                &provider_scope,
                provider
                    .provider_selection(&provider_scope)
                    .await
                    .map_err(|err| provider.collapse_hidden(err))?
                    .as_ref(),
            );
            corpus::preload_folder_origins(provider, &provider_scope, &project_pin, &extra_anchors)
                .await
                .map_err(|err| provider.collapse_hidden(err))?;
            for anchor in &extra_anchors {
                crate::mcp::note_tools::witness_cached_folder(
                    provider,
                    &provider_scope,
                    &project_pin,
                    anchor,
                )
                .await
                .map_err(|err| provider.collapse_hidden(err))?;
            }
        }
    }
    if provider.is_in_app() {
        let ready_delta = provider.egress_delta_since(&batch_checkpoint);
        let ready_foreign = provider.foreign_error_spaces(&ready_delta);
        let mut deltas: Vec<&notarium_core::ports::BranchEgressScope> =
            Vec::with_capacity(invalid_deltas.len() + 1);
        if !ready_delta.is_empty() {
            deltas.push(&ready_delta);
        }
        let mut foreign_checks: Vec<(
            notarium_core::ids::SpaceId,
            crate::mcp::ForeignSpaceWitnessKind,
        )> = ready_foreign
            .iter()
            .map(|(id, kind)| (id.clone(), *kind))
            .collect();
        for invalid in &invalid_deltas {
            if !invalid.delta.is_empty() {
                deltas.push(&invalid.delta);
            }
            for (id, kind) in &invalid.foreign {
                foreign_checks.push((id.clone(), *kind));
            }
        }
        let cut = match Box::pin(provider.verify_egress_batch_fresh(
            &deltas,
            &foreign_checks,
            Some(required_scope),
        ))
        .await
        {
            Ok(cut) => cut,
            Err(err) => {
                provider.rollback_egress(batch_checkpoint);
                return Err(err);
            }
        };
        if !cut.delta_allowed(provider, &ready_delta, Some(required_scope)) {
            provider.rollback_egress(batch_checkpoint);
            let mut all_foreign = ready_foreign;
            for invalid in &invalid_deltas {
                for (id, kind) in &invalid.foreign {
                    all_foreign
                        .entry(id.clone())
                        .and_modify(|cur| *cur = (*cur).max(*kind))
                        .or_insert(*kind);
                }
            }
            for (id, kind) in all_foreign {
                if cut.foreign_allowed(provider, &id, kind) {
                    provider.witness_foreign_space_error(&id, kind)?;
                }
            }
            return Err(DomainError::ResourceNotFound.into());
        }
        for InvalidCreateDelta {
            index,
            delta,
            foreign,
        } in invalid_deltas
        {
            let delta_ok =
                delta.is_empty() || cut.delta_allowed(provider, &delta, Some(required_scope));
            let foreign_ok = foreign
                .iter()
                .all(|(id, kind)| cut.foreign_allowed(provider, id, *kind));
            for (id, kind) in foreign {
                if cut.foreign_allowed(provider, &id, kind) {
                    provider.witness_foreign_space_error(&id, kind)?;
                }
            }
            if delta_ok && foreign_ok {
                if !delta.is_empty() {
                    provider.merge_egress(delta)?;
                }
            } else {
                steps[index] = CreateStep::Invalid {
                    code: DomainError::ResourceNotFound.code().to_owned(),
                };
            }
        }
    }
    if !has_ready {
        return Err(invalid(ValidationReason::InvalidQuery));
    }
    Ok(ProposedCreates {
        project: place.project,
        batch,
        steps,
    })
}

async fn apply_one(
    owner: &mut ToolCallContext<'_>,
    project: &ProjectRoute,
    draft: ProposedDraft,
    step: &ConfirmedStep<'_>,
    index: u16,
) -> Result<Value, PortError> {
    const LABEL: &str = "notarium.mcp.confirmed-create-notes-batch.v1";
    let (write_ctx, identity) = step(&project.scope, "create_note", index)?;
    let scope = write_ctx.with_confirmed_create_link_targets(
        draft
            .link_targets
            .iter()
            .map(|(note, project)| {
                (
                    note.clone(),
                    notarium_core::ports::ConfirmedProject::from_option(project.clone()),
                )
            })
            .collect(),
    )?;
    let bound = draft.destination.bind(scope.clone(), None)?;
    let checked_before = super::super::verify_proposal_note_replay_write(
        owner,
        &bound,
        &draft.note,
        true,
        CausalBasis::Await(Default::default()),
    )
    .await?;
    let leased = owner.fence_confirmed_effect(bound).await?;
    let check_scope = owner.post_write_scope(&leased)?;
    let committed = owner
        .registry
        .engine
        .create_note_at(
            leased,
            Mutation {
                identity,
                preconditions: Preconditions::default(),
                input: notarium_core::ports::CreateNoteAt {
                    note: draft.note.clone(),
                    destination: draft.destination.to_port(),
                    slug: draft.slug,
                    class: DocClass::UserDoc,
                    carrier: draft.carrier,
                    folder_page: draft.folder_page,
                },
            },
        )
        .await?;
    owner.mark_write_outcome(committed.replayed);
    super::super::check_note_receipt(
        LABEL,
        check_scope.scope(),
        &draft.note,
        committed.receipt.scope(),
        &committed.value.note,
    )?;
    if committed.replayed && !checked_before {
        super::super::verify_proposal_note_replay_write(
            owner,
            &check_scope,
            &draft.note,
            false,
            CausalBasis::Exact(ReceiptSet::new([committed.receipt.clone()])?),
        )
        .await
        .map_err(|error| {
            super::super::finish_commit_receipt_error(LABEL, !owner.has_real_commit(), error)
        })?;
    }
    let parent = committed.value.parent.clone();
    let committed = notarium_core::ports::Committed {
        value: committed.value.note_revision(),
        receipt: committed.receipt,
        replayed: committed.replayed,
    };
    let created_route = super::super::NoteRoute {
        scope: project.scope.clone(),
        note: draft.note.clone(),
        revision: committed.value.revision.clone(),
        class: DocClass::UserDoc,
        project: Some(project.reference.folder_id.clone()),
    };
    let mut result = receipt_result(
        owner,
        check_scope,
        &created_route,
        committed,
        "created",
        false,
    )
    .await?;
    if result.get("noteId").is_some() {
        result["bodyBytes"] = json!(draft.body_bytes);
        result["bodyHash"] = json!(draft.body_hash);
        if draft.folder_page {
            result["folderPage"] =
                json!({"status":"present", "folderId":parent, "noteId":draft.note});
        }
    }
    Ok(result)
}

pub(in crate::mcp::note_tools) async fn apply(
    owner: &mut ToolCallContext<'_>,
    plan: ProposedCreates,
    step: &ConfirmedStep<'_>,
) -> Result<Value, PortError> {
    if !plan.batch {
        let [CreateStep::Ready(draft)]: [CreateStep; 1] = plan
            .steps
            .try_into()
            .map_err(|_| invalid(ValidationReason::InvalidState))?
        else {
            return Err(invalid(ValidationReason::InvalidState));
        };
        return apply_one(owner, &plan.project, *draft, step, 0).await;
    }
    const LABEL: &str = "notarium.mcp.confirmed-create-notes-batch.v1";
    let mut results = Vec::with_capacity(plan.steps.len());
    for (index, row) in plan.steps.into_iter().enumerate() {
        let result = match row {
            CreateStep::Ready(draft) => {
                apply_one(owner, &plan.project, *draft, step, index as u16).await
            }
            CreateStep::Invalid { code } => {
                results.push(json!({"index":index, "ok":false, "error":code}));
                continue;
            }
        };
        match result {
            Ok(mut value) => {
                value["index"] = json!(index);
                value["ok"] = json!(true);
                results.push(value);
            }
            Err(error) if !PendingTaint::commits_on_error(&error) => {
                return Err(if owner.has_committed() {
                    super::super::finish_commit_receipt_error(
                        LABEL,
                        !owner.has_real_commit(),
                        error,
                    )
                } else {
                    error
                });
            }
            Err(error) => match owner.map_write_error(LABEL, error) {
                PortError::Domain(domain) if domain != DomainError::AuthenticationFailed => {
                    results.push(json!({"index": index, "ok": false, "error": domain.code()}));
                }
                operational => return Err(operational),
            },
        }
    }
    Ok(json!({"results":results}))
}
