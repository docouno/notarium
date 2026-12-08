use notarium_core::{
    classes::DocClass,
    error::{PortError, ValidationReason},
    ids::{ContentDigest, NoteId},
    model::HistoryScope,
    ports::{Mutation, Preconditions},
    receipt::{CausalBasis, ReceiptSet},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::{
    BatchInput, CreateInput, CreateProject, PreparedDraft, ToolCallContext,
    batch_operational_error, decode, invalid, observe_project, prepare_carrier, project_placement,
    receipt_result,
};
use crate::mcp::{
    ToolName, corpus,
    note_tools::proposal::{ConfirmedStep, Destination, assert_absent_id, resolve_destination},
};

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(in crate::mcp) struct ProposedCreates {
    project: CreateProject,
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
) -> Result<Value, PortError> {
    let placement = project_placement(reviewer, plan.project.clone(), false).await?;
    let mut notes = Vec::with_capacity(plan.steps.len());
    for (index, step) in plan.steps.iter().enumerate() {
        let detail = match step {
            CreateStep::Ready(draft) => {
                let destination = draft
                    .destination
                    .describe(reviewer, &placement.write_scope, DocClass::UserDoc)
                    .await?;
                json!({
                    "index":index, "noteId":draft.note, "destination":destination,
                    "fileName":format!("{}.md", draft.slug), "folderPage":draft.folder_page,
                    "content":draft.carrier,
                })
            }
            CreateStep::Invalid { code } => json!({ "index":index, "error":code }),
        };
        notes.push(detail);
    }
    Ok(
        json!({ "spaceId":plan.project.scope.space_id, "projectFolder":plan.project.reference.folder_id, "notes":notes }),
    )
}

fn normalized_carrier_lower_bound(carrier: &str) -> Result<usize, PortError> {
    serde_json::to_vec(carrier)
        .map(|bytes| bytes.len())
        .map_err(|_| invalid(ValidationReason::InvalidState))
}

/// Validate pure create argument shape without applying proposal-only envelope
/// size bounds so direct writes on the primary Space are never capped by the
/// chat proposal envelope limit.
pub(in crate::mcp::note_tools) fn preflight_input(
    tool: ToolName,
    args: &Value,
) -> Result<(), PortError> {
    match tool {
        ToolName::CreateNote => {
            let input: CreateInput = decode(args.clone())?;
            let _ = super::validate_draft_syntax(&input.draft, input.folder_page)?;
            Ok(())
        }
        ToolName::CreateNotes => {
            let input: BatchInput = decode(args.clone())?;
            let any_ready = input.notes.into_iter().any(|raw| {
                decode::<super::NoteDraft>(raw)
                    .and_then(|draft| super::validate_draft_syntax(&draft, false))
                    .is_ok()
            });
            if !any_ready {
                return Err(invalid(ValidationReason::InvalidQuery));
            }
            Ok(())
        }
        _ => Err(invalid(ValidationReason::InvalidQuery)),
    }
}

/// Enforce proposal-only envelope size lower bounds using normalized carriers
/// (`finalize_document`, deduplicated tags, trimmed titles) before probing any
/// target. In `CreateNotes`, rejected items shrink to a short error code, so
/// only fail up-front when every syntax-valid draft individually exceeds the
/// envelope limit.
pub(in crate::mcp::note_tools) fn preflight_proposal_size(
    tool: ToolName,
    args: &Value,
) -> Result<(), PortError> {
    let max_body = notarium_core::ports::AppendChat::MAX_STRUCTURED_BODY_BYTES - 256;
    match tool {
        ToolName::CreateNote => {
            let input: CreateInput = decode(args.clone())?;
            let carrier = super::validate_draft_syntax(&input.draft, input.folder_page)?;
            if normalized_carrier_lower_bound(&carrier)? > max_body {
                return Err(invalid(ValidationReason::BudgetExceeded));
            }
            Ok(())
        }
        ToolName::CreateNotes => {
            let input: BatchInput = decode(args.clone())?;
            let mut any_valid = false;
            let mut any_fits = false;
            for raw in input.notes {
                if let Ok(draft) = decode::<super::NoteDraft>(raw)
                    && let Ok(carrier) = super::validate_draft_syntax(&draft, false)
                {
                    any_valid = true;
                    if normalized_carrier_lower_bound(&carrier)? <= max_body {
                        any_fits = true;
                        break;
                    }
                }
            }
            if !any_valid {
                return Err(invalid(ValidationReason::InvalidQuery));
            }
            if !any_fits {
                return Err(invalid(ValidationReason::BudgetExceeded));
            }
            Ok(())
        }
        _ => Err(invalid(ValidationReason::InvalidQuery)),
    }
}

pub(in crate::mcp::note_tools) async fn prepare(
    owner: &ToolCallContext<'_>,
    provider: &ToolCallContext<'_>,
    tool: ToolName,
    args: Value,
) -> Result<ProposedCreates, PortError> {
    let (project, drafts, batch, folder_page) = match tool {
        ToolName::CreateNote => {
            let input: CreateInput = decode(args)?;
            (
                input.project,
                vec![Ok(input.draft)],
                false,
                input.folder_page,
            )
        }
        ToolName::CreateNotes => {
            let input: BatchInput = decode(args)?;
            (
                input.project,
                input.notes.into_iter().map(decode).collect(),
                true,
                false,
            )
        }
        _ => return Err(invalid(ValidationReason::InvalidQuery)),
    };
    let project = observe_project(owner, &project).await?;
    if project.scope.space_id != project.reference.space_id {
        return Err(invalid(ValidationReason::ScopeMismatch));
    }
    let provider_scope = provider
        .space(project.scope.clone())
        .map_err(|err| provider.collapse_hidden(err))?;
    let project_info = owner
        .registry
        .catalog
        .folder(owner.account(), project.reference.clone())
        .await?;
    if project_info.reference != project.reference
        || project_info.space.id != project.scope.space_id
        || project_info.lifecycle != notarium_core::model::Lifecycle::Active
    {
        return Err(notarium_core::DomainError::ResourceNotFound.into());
    }
    corpus::admit_folder_write(
        provider,
        &provider_scope,
        &project.reference,
        &project_info.ancestor_folders,
        DocClass::UserDoc,
    )
    .await
    .map_err(|err| provider.collapse_hidden(err))?;
    let place = project_placement(owner, project, false).await?;
    let mut draft_plans = Vec::with_capacity(drafts.len());
    for (index, draft) in drafts.into_iter().enumerate() {
        let plan = async {
            let draft = PreparedDraft::new(owner, &place, draft?, folder_page, index as u16, None)?;
            assert_absent_id(owner, &place.write_scope, &draft.note).await?;
            let relative_path = super::super::resolve_create_path_suffix(
                owner,
                &place.write_scope,
                &place.project.reference.folder_id,
                &place.path,
                place.project.project_prefix_digest,
                &draft.raw_path,
            )
            .await?;
            let destination = resolve_destination(
                owner,
                &place.write_scope,
                Some(place.project.reference.folder_id.clone()),
                &relative_path,
            )
            .await?;
            corpus::admit_folder_write(
                provider,
                &provider_scope,
                &destination.anchor,
                &destination.ancestors,
                DocClass::UserDoc,
            )
            .await
            .map_err(|err| provider.collapse_hidden(err))?;
            let _ = corpus::authorize_folder_direct_write(
                owner,
                &place.write_scope,
                &destination.anchor,
                None,
                DocClass::UserDoc,
            )
            .await?;
            Ok::<_, PortError>((draft, destination))
        }
        .await;
        draft_plans.push(plan);
    }
    let mut steps = Vec::with_capacity(draft_plans.len());
    for plan in draft_plans {
        let item_checkpoint = provider.egress_checkpoint();
        let proposed = async {
            let (draft, destination) = plan?;
            // Approval governs these exact create bytes. A title reference
            // stays authored until the target is known to exist.
            let carrier = prepare_carrier(owner, Some(provider), &place, &draft).await?;
            Ok::<_, PortError>(ProposedDraft {
                note: draft.note,
                destination,
                slug: draft.slug,
                folder_page: draft.folder_page,
                carrier,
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
                    && notarium_core::auth::PendingTaint::commits_on_error(&PortError::Domain(
                        error.clone(),
                    ))
                    && !matches!(
                        error,
                        notarium_core::DomainError::AuthenticationFailed
                            | notarium_core::DomainError::RateLimited { .. }
                    ) =>
            {
                let item_skill_spaces =
                    provider.observed_non_primary_skill_spaces_since(&item_checkpoint);
                let item_out_of_project_spaces = provider
                    .observed_non_primary_out_of_project_note_spaces_since(
                        &item_checkpoint,
                        &place.project.reference,
                    );
                provider.rollback_egress(item_checkpoint);
                for skill_space in &item_skill_spaces {
                    provider.witness_foreign_space_error(
                        skill_space,
                        super::super::super::ForeignSpaceWitnessKind::Skill,
                    )?;
                }
                for out_space in &item_out_of_project_spaces {
                    if !item_skill_spaces.contains(out_space) {
                        provider.witness_foreign_space_error(
                            out_space,
                            super::super::super::ForeignSpaceWitnessKind::Metadata,
                        )?;
                    }
                }
                CreateStep::Invalid {
                    code: error.code().to_owned(),
                }
            }
            Err(error) => {
                let item_skill_spaces =
                    provider.observed_non_primary_skill_spaces_since(&item_checkpoint);
                provider.rollback_egress(item_checkpoint);
                if notarium_core::auth::PendingTaint::commits_on_error(&error) {
                    for skill_space in &item_skill_spaces {
                        provider.witness_foreign_space_error(
                            skill_space,
                            super::super::super::ForeignSpaceWitnessKind::Skill,
                        )?;
                    }
                }
                return Err(error);
            }
        });
    }
    if !steps
        .iter()
        .any(|step| matches!(step, CreateStep::Ready(_)))
    {
        return Err(invalid(ValidationReason::InvalidQuery));
    }
    corpus::record_folder_origin(provider, &provider_scope, &place.project.reference)
        .await
        .map_err(|err| provider.collapse_hidden(err))?;
    let mut witnessed_anchors = std::collections::BTreeSet::new();
    for step in &steps {
        if let CreateStep::Ready(draft) = step
            && witnessed_anchors.insert(draft.destination.anchor.clone())
        {
            corpus::record_folder_origin(provider, &provider_scope, &draft.destination.anchor)
                .await
                .map_err(|err| provider.collapse_hidden(err))?;
        }
    }
    Ok(ProposedCreates {
        project: place.project,
        batch,
        steps,
    })
}

async fn apply_one(
    owner: &mut ToolCallContext<'_>,
    project: &CreateProject,
    draft: ProposedDraft,
    step: &ConfirmedStep<'_>,
    index: u16,
) -> Result<Value, PortError> {
    const LABEL: &str = "notarium.mcp.confirmed-create-notes-batch.v1";
    let (write_ctx, identity) = step(&project.scope, "create_note", index)?;
    let scope = write_ctx.restrict_to_project(&project.reference)?;
    let bound = draft.destination.bind(scope.clone(), None)?;
    let leased = owner.fence_confirmed_effect(bound).await?;
    let check_scope = leased.clone();
    let checked_before = super::super::verify_proposal_note_replay_write(
        owner,
        &check_scope,
        &draft.note,
        true,
        CausalBasis::Await(Default::default()),
    )
    .await?;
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
    if committed.replayed && !checked_before {
        super::super::verify_proposal_note_replay_write(
            owner,
            &check_scope,
            &draft.note,
            false,
            CausalBasis::Exact(ReceiptSet::new([committed.receipt.clone()])?),
        )
        .await?;
    }
    owner.mark_committed();
    let parent = committed.value.parent.clone();
    let committed = notarium_core::ports::Committed {
        value: committed.value.note_revision(),
        receipt: committed.receipt,
        replayed: committed.replayed,
    };
    let mut result = receipt_result(owner, scope, &draft.note, committed, "created")
        .await
        .map_err(|error| super::super::post_commit_error(LABEL, error))?;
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
            Err(error) => match batch_operational_error(LABEL, error, owner.has_committed()) {
                PortError::Domain(domain)
                    if !matches!(
                        domain,
                        notarium_core::DomainError::AuthenticationFailed
                            | notarium_core::DomainError::RateLimited { .. }
                    ) =>
                {
                    results.push(json!({"index": index, "ok": false, "error": domain.code()}));
                }
                operational => return Err(operational),
            },
        }
    }
    Ok(json!({"results":results}))
}
