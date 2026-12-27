use super::{
    EgressTarget, ToolCallContext, ToolName, ToolRegistry, corpus, derive_digest, derive_key,
    invalid,
    memory::{MemoryArgs, MemoryInput, UserMemoryAccess, witness_memory_revision},
    note_tools, organize, session,
};
use notarium_core::{
    DomainError,
    auth::{PrincipalKind, ProposalHumanAccess, SpaceKind},
    classes::DocClass,
    error::{PortError, ValidationReason},
    ids::*,
    model::HistoryScope,
    ports::*,
    receipt::CommandIdentity,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

const RULES_VERSION: u8 = 1;
pub(super) const MAX_DISPLAY_BYTES: usize = 32 * 1024;

impl ToolCallContext<'_> {
    pub(super) async fn fence_confirmed_effect(
        &self,
        scope: SpaceContext,
    ) -> Result<SpaceContext, PortError> {
        self.registry
            .control
            .fence_canonical_effect(self.auth.clone(), scope, CanonicalEffect::ConfirmedProposal)
            .await
    }
}

#[derive(Clone, Debug)]
pub struct PersonalToolInvocation {
    pub source: HistoryScope,
    pub thread: ChatThreadId,
    pub leaf: ThreadEntrySeq,
    pub owner: AccountContext,
}

#[derive(Clone, Debug)]
pub struct ConfirmProposedDiff {
    pub source: HistoryScope,
    pub thread: ChatThreadId,
    pub entry: ThreadEntrySeq,
    pub proposal: ContentDigest,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ProposedDiffPreview {
    pub proposal_id: ContentDigest,
    pub tool: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub change: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub unified_preview: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub unified_preview_truncated: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub memory: Option<Value>,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ConfirmedDiffOutcome {
    pub proposal_id: ContentDigest,
    pub tool: String,
    pub result: Value,
}

pub(super) struct Draft {
    #[cfg(any(test, feature = "test-support"))]
    pub(crate) id: ContentDigest,
    pub(crate) envelope: String,
    pub(super) payload: Value,
}

async fn precheck_project_proposal_space(
    call: &ToolCallContext<'_>,
    space_slug: &str,
    required_class: Option<DocClass>,
) -> Result<SpaceContext, PortError> {
    let scope = session::space_by_slug(call, space_slug).await?;
    if scope.auth().is_instance_space(&scope.scope().space_id) {
        return Err(DomainError::ResourceNotFound.into());
    }
    let is_foreign = call.is_in_app()
        && scope
            .auth()
            .pinned_write_space()
            .is_some_and(|pin| pin != &scope.scope().space_id);
    if is_foreign {
        // Secondary Spaces require Space-wide consent before project lookup.
        corpus::admit_space_root_boundary(call, &scope, required_class).await?;
    }
    Ok(scope)
}

enum AdmittedProposalTarget {
    None,
    Project(note_tools::ProjectRoute),
    Note(HistoryScope),
}

enum ObservedProposalScope {
    Boundary {
        history: HistoryScope,
        class: Option<DocClass>,
        project: Option<FolderId>,
    },
    NoteFacts {
        history: HistoryScope,
        facts: notarium_core::auth::ResourceFacts,
    },
}

fn build_proposal_known_scopes<'a>(
    source: &'a HistoryScope,
    observed: Option<&'a ObservedProposalScope>,
    trigger_histories: &'a std::collections::BTreeSet<HistoryScope>,
) -> Vec<super::RejectedKnownScope<'a>> {
    let mut scopes = Vec::with_capacity(2 + trigger_histories.len());
    let mut covers_source = match observed {
        Some(ObservedProposalScope::Boundary {
            history,
            class,
            project,
        }) => {
            scopes.push(super::RejectedKnownScope::Boundary {
                history,
                class: *class,
                project: Some(super::RequiredProjectScope::from_option(project.as_ref())),
            });
            history == source
        }
        Some(ObservedProposalScope::NoteFacts { history, facts }) => {
            scopes.push(super::RejectedKnownScope::NoteFacts { history, facts });
            history == source
        }
        None => false,
    };
    for history in trigger_histories {
        if history == source {
            covers_source = true;
        }
        scopes.push(super::RejectedKnownScope::SpaceOnly(history));
    }
    if !covers_source {
        scopes.push(super::RejectedKnownScope::SpaceOnly(source));
    }
    scopes
}

async fn admit_proposal_targets(
    call: &ToolCallContext<'_>,
    planning: &ToolCallContext<'_>,
    binding_source: &HistoryScope,
    args: &Value,
    touched_foreign: &mut std::collections::BTreeMap<SpaceId, super::ForeignSpaceWitnessKind>,
    observed_scope: &mut Option<ObservedProposalScope>,
) -> Result<AdmittedProposalTarget, PortError> {
    let record_non_primary =
        |map: &mut std::collections::BTreeMap<SpaceId, super::ForeignSpaceWitnessKind>,
         scope: &SpaceContext,
         kind: super::ForeignSpaceWitnessKind| {
            let space_id = &scope.scope().space_id;
            if call
                .auth
                .pinned_write_space()
                .is_some_and(|pin| pin != space_id)
                && scope.auth().can_access_space_wide(space_id)
            {
                super::merge_foreign_space(map, space_id.clone(), kind);
            }
        };
    match call.tool {
        ToolName::EditNote
        | ToolName::DeleteNote
        | ToolName::MoveNote
        | ToolName::RenameNote
        | ToolName::Link => {
            let note_id = if call.tool == ToolName::Link {
                organize::validate_link_proposal_input(call.tool, args)?;
                reference(args, "from")?
            } else {
                reference(args, "ref")?
            };
            let (scope, note) = corpus::locate_note_preflight(call, &note_id)
                .await
                .map_err(|err| call.collapse_hidden(err))?;
            *observed_scope = Some(ObservedProposalScope::NoteFacts {
                history: scope.scope().clone(),
                facts: note.facts.clone(),
            });
            record_non_primary(
                touched_foreign,
                &scope,
                super::ForeignSpaceWitnessKind::Metadata,
            );
            if note.facts.class == DocClass::Skill {
                record_non_primary(
                    touched_foreign,
                    &scope,
                    super::ForeignSpaceWitnessKind::Skill,
                );
            }
            let owner_scope = planning.confined_space(scope.scope().clone()).await?;
            let owner_note =
                corpus::note_in_space_preflight(planning, &owner_scope, &note_id).await?;
            if call.is_in_app() {
                call.invalidate_provider_selection(&scope.scope().space_id);
            }
            let scope = call
                .confine_scope(scope)
                .await
                .map_err(|err| call.collapse_hidden(err))?;
            corpus::admit_provider_note_read(call, &scope, &owner_note)
                .await
                .map_err(|err| call.collapse_hidden(err))?;
            *observed_scope = Some(ObservedProposalScope::NoteFacts {
                history: scope.scope().clone(),
                facts: owner_note.facts.clone(),
            });
            note_tools::authorize_note_write_with_witness(
                &owner_scope,
                &owner_note.facts,
                true,
                call,
                &scope,
                &note_id,
                None,
                corpus::ReadOnlyReconfinement::Immediate,
            )
            .await?;
            if call.tool == ToolName::MoveNote {
                if owner_note.fixed_memory {
                    corpus::record_note_origin_by_id(call, &scope, &note_id)
                        .await
                        .map_err(|err| call.collapse_hidden(err))?;
                    return Err(invalid(ValidationReason::InvalidState));
                }
                if let Err(error) = note_tools::preflight_move(
                    call,
                    planning,
                    &scope,
                    &owner_scope,
                    owner_note.facts.class,
                    args,
                )
                .await
                {
                    let witness_source = match &error {
                        PortError::Domain(DomainError::SpaceReadOnly) => owner_scope
                            .auth()
                            .authorize_space_write(&owner_note.facts.space)
                            .is_ok(),
                        _ => super::is_destination_validation_error(&error),
                    };
                    if witness_source {
                        corpus::record_note_origin_by_id(call, &scope, &note_id)
                            .await
                            .map_err(|err| call.collapse_hidden(err))?;
                    }
                    return Err(error);
                }
            }
            return Ok(AdmittedProposalTarget::Note(scope.scope().clone()));
        }
        ToolName::CreateNote | ToolName::CreateNotes | ToolName::RememberAboutProject => {
            let (class, required_read) = if call.tool == ToolName::RememberAboutProject {
                let args = MemoryArgs::parse(args.clone())?;
                (
                    DocClass::AgentMemory,
                    args.has_version_token().then_some(DocClass::AgentMemory),
                )
            } else {
                (DocClass::UserDoc, Some(DocClass::UserDoc))
            };
            let handle = args["project"]
                .as_str()
                .ok_or_else(|| invalid(ValidationReason::InvalidQuery))?;
            let (space, slug) = session::project_handle(handle)?;
            let scope = precheck_project_proposal_space(call, space, required_read).await?;
            *observed_scope = Some(ObservedProposalScope::Boundary {
                history: scope.scope().clone(),
                class: required_read,
                project: None,
            });
            record_non_primary(
                touched_foreign,
                &scope,
                super::ForeignSpaceWitnessKind::Projects,
            );
            let project = session::resolve_project_in(call, &scope, slug)
                .await
                .map_err(|err| call.collapse_hidden(err))?;
            *observed_scope = Some(ObservedProposalScope::Boundary {
                history: scope.scope().clone(),
                class: required_read,
                project: Some(project.folder.folder_id.clone()),
            });
            corpus::admit_folder_boundary(
                call,
                &scope,
                &project.folder,
                Some(&project.folder.folder_id),
                required_read,
            )
            .await
            .map_err(|err| call.collapse_hidden(err))?;
            let writer = planning
                .confined_space(scope.scope().clone())
                .await?
                .restrict_to_project(&project.folder)?;
            let live_folder = corpus::authorize_folder_direct_write_with_witness(
                planning,
                &writer,
                Some((call, &scope)),
                corpus::FolderWriteCheck {
                    target: &project.folder,
                    expected_project: Some(Some(&project.folder.folder_id)),
                    class,
                    required_read,
                    reconfinement: corpus::ReadOnlyReconfinement::Immediate,
                },
            )
            .await?;
            if live_folder.project.as_ref() != Some(&project.folder.folder_id) {
                corpus::witness_folder_project_change(call, &scope)
                    .map_err(|err| call.collapse_hidden(err))?;
                return Err(DomainError::ResourceNotFound.into());
            }
            // Carry the exact FolderRef and provider-visible prefix into the
            // plan. A concurrent rename must not redirect a second lookup.
            return Ok(AdmittedProposalTarget::Project(
                note_tools::ProjectRoute::new(&scope, project)?,
            ));
        }
        ToolName::LinkMany => organize::validate_link_proposal_input(call.tool, args)?,
        ToolName::RememberAboutUser => {
            let parsed = MemoryArgs::parse(args.clone())?;
            let user_scope = super::box_future(|| {
                super::memory::admit_user_boundary(
                    call,
                    parsed.has_version_token(),
                    UserMemoryAccess::Proposal,
                )
            })
            .await?;
            binding_source
                .check(user_scope.scope())
                .map_err(|err| call.collapse_hidden(err.into()))?;
            *observed_scope = Some(ObservedProposalScope::Boundary {
                history: user_scope.scope().clone(),
                class: parsed.has_version_token().then_some(DocClass::AgentMemory),
                project: None,
            });
            let target = parsed.user_target(call)?;
            let snapshot = match call
                .registry
                .control
                .inspect_memory_target(
                    planning.account(),
                    target.clone(),
                    parsed.category().to_owned(),
                )
                .await
            {
                Ok(snapshot) => snapshot,
                Err(error) => {
                    if matches!(error, PortError::Domain(DomainError::SpaceReadOnly)) {
                        let planning_scope =
                            planning.confined_space(user_scope.scope().clone()).await?;
                        super::memory::witness_memory_readonly(
                            call,
                            &user_scope,
                            &planning_scope,
                            &target,
                            parsed.has_version_token(),
                        )
                        .await?;
                    }
                    return Err(error);
                }
            };
            record_non_primary(
                touched_foreign,
                &user_scope,
                super::ForeignSpaceWitnessKind::Metadata,
            );
            user_scope
                .scope()
                .check(&snapshot.scope)
                .map_err(|err| call.collapse_hidden(err.into()))?;
            call.invalidate_provider_selection(&snapshot.scope.space_id);
            let scope = call
                .confined_space(snapshot.scope)
                .await
                .map_err(|err| call.collapse_hidden(err))?;
            let required_class = parsed.has_version_token().then_some(DocClass::AgentMemory);
            corpus::admit_space_root_boundary(call, &scope, required_class)
                .await
                .map_err(|err| call.collapse_hidden(err))?;
            return Ok(AdmittedProposalTarget::Note(user_scope.scope().clone()));
        }
        _ => return Err(invalid(ValidationReason::InvalidQuery)),
    }
    Ok(AdmittedProposalTarget::None)
}

pub(super) async fn prepare(
    call: &mut ToolCallContext<'_>,
    binding: &PersonalToolInvocation,
    call_id: &CommandKey,
    args: Value,
    caller_was_tainted: bool,
    trigger: ProposalTrigger,
) -> Result<Draft, PortError> {
    let ProposalTrigger {
        prebound_exceeded,
        foreign_spaces: trigger_foreign_spaces,
        histories: trigger_histories,
    } = trigger;
    personal_source(call, binding).await?;
    if prebound_exceeded {
        return Err(invalid(ValidationReason::BudgetExceeded));
    }
    let owner = call
        .registry
        .control
        .revalidate_proposal_human(
            AccountContext::new(binding.owner.auth().clone(), call.budget()),
            ProposalHumanAccess::Write,
        )
        .await?;
    let planning = call.detached_human(owner);
    // Enforce live InAppProvider consent, destination bounds, and pure argument
    // validation before reading any note content/titles under detached human
    // authority. Preserve every observed foreign Space witness (including
    // multi-Space `locate_notes` collisions) across rollback.
    let mut touched_foreign = std::collections::BTreeMap::new();
    for (space_id, kind) in &trigger_foreign_spaces {
        if call.auth.pinned_write_space() != Some(space_id)
            && call.auth.can_access_space_wide(space_id)
        {
            super::merge_foreign_space(&mut touched_foreign, space_id.clone(), *kind);
        }
    }
    let checkpoint = call.egress_checkpoint();
    let mut observed_scope: Option<ObservedProposalScope> = None;
    let admitted_target = match super::box_future(|| {
        admit_proposal_targets(
            call,
            &planning,
            &binding.source,
            &args,
            &mut touched_foreign,
            &mut observed_scope,
        )
    })
    .await
    {
        Ok(target) => target,
        Err(error) => {
            let known_scopes = build_proposal_known_scopes(
                &binding.source,
                observed_scope.as_ref(),
                &trigger_histories,
            );
            let settled = call
                .settle_rejected_error_egress(
                    checkpoint.clone(),
                    checkpoint,
                    &known_scopes,
                    touched_foreign,
                    error,
                )
                .await?;
            return Err(settled);
        }
    };
    let (project, note_scope) = match admitted_target {
        AdmittedProposalTarget::None => (None, None),
        AdmittedProposalTarget::Project(project) => (Some(project), None),
        AdmittedProposalTarget::Note(scope) => (None, Some(scope)),
    };
    let mut plan_checkpoint = call.egress_checkpoint();
    let mut extra_foreign_spaces: std::collections::BTreeMap<
        SpaceId,
        super::ForeignSpaceWitnessKind,
    > = std::collections::BTreeMap::new();
    let mut plan_observed_histories = std::collections::BTreeSet::<HistoryScope>::new();
    let draft_res: Result<Draft, PortError> = super::box_future(|| async {
        let action = match call.tool {
            ToolName::Link | ToolName::LinkMany => {
                let link_ctx = organize::LinkProposalContext {
                    binding_source: &binding.source,
                    trigger_foreign_spaces: &trigger_foreign_spaces,
                    trigger_histories: &trigger_histories,
                };
                let (links, observed_spaces) = super::box_future(|| {
                    organize::plan_links(
                        &planning,
                        call,
                        args,
                        note_scope,
                        link_ctx,
                        &mut plan_observed_histories,
                    )
                })
                .await?;
                for (space_id, kind) in observed_spaces {
                    super::merge_foreign_space(&mut extra_foreign_spaces, space_id, kind);
                }
                ProposedAction::Links(links)
            }
            ToolName::RememberAboutUser | ToolName::RememberAboutProject => {
                super::box_future(|| {
                    plan_memory(&planning, call, call.tool, args, project, note_scope)
                })
                .await
                .map(ProposedAction::Memory)?
            }
            _ => super::box_future(|| {
                note_tools::plan_proposal(
                    &planning,
                    call,
                    call.tool,
                    args,
                    project,
                    note_scope,
                    &binding.source,
                )
            })
            .await
            .map(ProposedAction::Notes)?,
        };
        for space_id in proposal_target_spaces(&action) {
            if call.auth.pinned_write_space() != Some(&space_id)
                && call.auth.can_access_space_wide(&space_id)
                && !touched_foreign.contains_key(&space_id)
            {
                extra_foreign_spaces
                    .entry(space_id)
                    .or_insert(super::ForeignSpaceWitnessKind::Metadata);
            }
        }
        let observed_plan_foreign = call.observed_foreign_error_spaces_since(&plan_checkpoint);
        // Ready items keep their exact targets even if preview or sizing fails.
        plan_checkpoint = call.egress_checkpoint();
        for (space, kind) in observed_plan_foreign {
            super::merge_foreign_space(&mut extra_foreign_spaces, space, kind);
        }
        // If `needs_proposal` routed here because of external Spaces whose
        // witness kind is not already covered by the surviving egress delta
        // (for example vanished Spaces or a stronger `Skill` trigger when only
        // `UserDoc` survived), re-verify live consent before preserving each
        // foreign Space's error witness (rolling back and failing closed if
        // consent was revoked or narrowed).
        let current_delta = call.egress_delta_since(&checkpoint);
        let current_spaces = current_delta.spaces();
        let mut ran_trigger_foreign_check = false;
        for (space_id, kind) in &trigger_foreign_spaces {
            if call.auth.pinned_write_space() != Some(space_id)
                && call.auth.can_access_space_wide(space_id)
                && !super::delta_covers_foreign(&current_delta, &current_spaces, space_id, *kind)
            {
                ran_trigger_foreign_check = true;
                let mut matching_histories = trigger_histories
                    .iter()
                    .filter(|history| &history.space_id == space_id);
                let expected_history = matching_histories.next();
                if matching_histories.next().is_some()
                    || !call
                        .witness_foreign_space_error_if_live(space_id, *kind, expected_history)
                        .await?
                {
                    call.rollback_egress(checkpoint.clone());
                    plan_checkpoint = checkpoint.clone();
                    return Err(DomainError::ResourceNotFound.into());
                }
                super::merge_foreign_space(&mut extra_foreign_spaces, space_id.clone(), *kind);
            }
        }
        let has_live_foreign_non_instance = if call.is_in_app() {
            call.egress_delta_since(&checkpoint)
                .spaces()
                .iter()
                .any(|space_id| {
                    call.auth.pinned_write_space() != Some(space_id)
                        && !call.auth.is_instance_space(space_id)
                })
        } else {
            touched_foreign
                .keys()
                .chain(extra_foreign_spaces.keys())
                .any(|space_id| {
                    call.auth.pinned_write_space() != Some(space_id)
                        && !call.auth.is_instance_space(space_id)
                })
        };
        // Never emit an untainted Draft (for example after a concurrent primary
        // Space rename between `needs_proposal` and `admit_proposal_targets`):
        // canonical `append_chat` rejects untainted proposals with InvalidState.
        if !caller_was_tainted && !has_live_foreign_non_instance {
            return Err(invalid(ValidationReason::ScopeMismatch));
        }
        let id = proposal_id(&binding.thread, call_id, &action)?;
        let preview = if let ProposedAction::Notes(notes) = &action {
            match super::box_future(|| note_tools::preview_proposal(call, notes)).await {
                Ok(preview) => preview,
                Err(error) => {
                    // A hidden preview failure means the note moved, was trashed,
                    // or lost consent after planning; clear pre-preview witnesses
                    // so stale or revoked note witnesses cannot survive.
                    if call.is_in_app() && corpus::provider_hidden(&error) {
                        call.rollback_egress(checkpoint.clone());
                        plan_checkpoint = checkpoint.clone();
                    }
                    return Err(error);
                }
            }
        } else {
            None
        };
        let needs_post_plan_cut = ran_trigger_foreign_check
            || (!trigger_histories.is_empty() && !matches!(&action, ProposedAction::Links(_)))
            || matches!(
                &action,
                ProposedAction::Notes(
                    note_tools::PreparedNoteAction::Delete { .. }
                        | note_tools::PreparedNoteAction::Move { .. }
                        | note_tools::PreparedNoteAction::Rename { .. }
                        | note_tools::PreparedNoteAction::Edit { .. }
                ) | ProposedAction::Memory(_)
            );
        if call.is_in_app() && needs_post_plan_cut {
            let delta = call.egress_delta_since(&checkpoint);
            let required_scope = match &action {
                ProposedAction::Memory(memory) => Some((
                    &memory.scope,
                    None,
                    Some(match &memory.target {
                        MemoryTarget::Project { folder } => {
                            super::RequiredProjectScope::Project(&folder.folder_id)
                        }
                        MemoryTarget::User { .. } => super::RequiredProjectScope::SpaceWide,
                    }),
                )),
                ProposedAction::Notes(
                    note_tools::PreparedNoteAction::Delete { route }
                    | note_tools::PreparedNoteAction::Move { route, .. }
                    | note_tools::PreparedNoteAction::Rename { route, .. }
                    | note_tools::PreparedNoteAction::Edit { route, .. },
                ) => Some((
                    &route.scope,
                    Some(route.class),
                    Some(super::RequiredProjectScope::from_option(
                        route.project.as_ref(),
                    )),
                )),
                _ => None,
            };
            let deltas: Vec<&notarium_core::ports::BranchEgressScope> = if delta.is_empty() {
                Vec::new()
            } else {
                vec![&delta]
            };
            let mut known_scopes: Vec<super::RejectedKnownScope<'_>> = Vec::with_capacity(
                1 + trigger_histories.len() + usize::from(required_scope.is_some()),
            );
            let mut covers_source = false;
            if let Some((history, class, project)) = required_scope {
                covers_source |= history == &binding.source;
                known_scopes.push(super::RejectedKnownScope::Boundary {
                    history,
                    class,
                    project,
                });
            }
            for history in &trigger_histories {
                covers_source |= history == &binding.source;
                known_scopes.push(super::RejectedKnownScope::SpaceOnly(history));
            }
            if !covers_source {
                known_scopes.push(super::RejectedKnownScope::SpaceOnly(&binding.source));
            }
            let cut =
                match Box::pin(call.verify_egress_batch_fresh(&deltas, &[], &known_scopes)).await {
                    Ok(cut) => cut,
                    Err(err) => {
                        call.rollback_egress(checkpoint.clone());
                        plan_checkpoint = checkpoint.clone();
                        return Err(err);
                    }
                };
            let known_ok = known_scopes.iter().all(|s| cut.known_scope_allowed(s));
            if !known_ok || !cut.delta_allowed(call, &delta, required_scope) {
                call.rollback_egress(checkpoint.clone());
                plan_checkpoint = checkpoint.clone();
                return Err(DomainError::ResourceNotFound.into());
            }
        }
        // Charge the 34-byte difference between `null` (4B) and `"rev_<32>"`
        // (38B) when `PreparedMemory.expected_revision` is `None` so envelope
        // sizing never creates an existence oracle on unconsented memory slots.
        let optional_revision_slack = match &action {
            ProposedAction::Memory(memory) if memory.expected_revision.is_none() => 34usize,
            _ => 0usize,
        };
        let envelope = encode(&ProposedDiffEnvelopeV1 {
            version: 1,
            rules: RULES_VERSION,
            proposal_id: id,
            source: binding.source.clone(),
            thread: binding.thread.clone(),
            call_id: call_id.clone(),
            tool: call.tool.name().into(),
            action,
        })?;
        if envelope.len().saturating_add(optional_revision_slack)
            > notarium_core::ports::AppendChat::MAX_STRUCTURED_BODY_BYTES - 256
        {
            return Err(invalid(ValidationReason::BudgetExceeded));
        }
        if has_live_foreign_non_instance {
            call.auth.taint().mark_external_read();
        }
        let payload = json!({
            "outcome": "approvalRequired", "proposalId": id,
            "summary": "Review the proposed change and explicitly approve it in the chat.",
            "unifiedPreview": preview.as_ref().map(|item| item.diff.as_str()),
            "unifiedPreviewTruncated": preview.as_ref().map(|item| item.truncated),
        });
        Ok(Draft {
            #[cfg(any(test, feature = "test-support"))]
            id,
            envelope,
            payload,
        })
    })
    .await;
    match draft_res {
        Ok(draft) => Ok(draft),
        Err(error) => {
            for (space, kind) in extra_foreign_spaces {
                super::merge_foreign_space(&mut touched_foreign, space, kind);
            }
            let mut all_histories = trigger_histories;
            all_histories.extend(plan_observed_histories);
            let known_scopes = build_proposal_known_scopes(
                &binding.source,
                observed_scope.as_ref(),
                &all_histories,
            );
            let settled = call
                .settle_rejected_error_egress(
                    checkpoint,
                    plan_checkpoint,
                    &known_scopes,
                    touched_foreign,
                    error,
                )
                .await?;
            Err(settled)
        }
    }
}

fn proposal_target_spaces(action: &ProposedAction) -> std::collections::BTreeSet<SpaceId> {
    let mut target_spaces = std::collections::BTreeSet::new();
    match action {
        ProposedAction::Notes(notes) => {
            target_spaces.insert(notes.target_space().clone());
        }
        ProposedAction::Memory(plan) => {
            target_spaces.insert(plan.scope.space_id.clone());
        }
        ProposedAction::Links(links) => {
            for item in links {
                if let Some(space_id) = item.target_space() {
                    target_spaces.insert(space_id.clone());
                }
            }
        }
    }
    target_spaces
}

async fn verify_live_proposal_human(
    registry: &ToolRegistry,
    owner: &ToolCallContext<'_>,
    target_spaces: &std::collections::BTreeSet<SpaceId>,
    is_memory: bool,
) -> Result<(), PortError> {
    let fresh = registry
        .control
        .revalidate_proposal_human(owner.account(), ProposalHumanAccess::Write)
        .await?;
    owner.revalidate_external_reads_with(&fresh)?;
    for space_id in target_spaces {
        let grant = fresh
            .spaces()
            .get(space_id)
            .ok_or(DomainError::ResourceNotFound)?;
        if grant.role == notarium_core::auth::SpaceRole::Viewer
            || grant.write_classes.is_empty()
            || (is_memory && !grant.write_classes.contains(&DocClass::AgentMemory))
        {
            return Err(DomainError::SpaceReadOnly.into());
        }
    }
    Ok(())
}

fn proposal_steps(
    owner: &ToolCallContext<'_>,
    source: &CanonicalChatProposal,
    proposal: ContentDigest,
) -> impl Fn(&HistoryScope, &'static str, u16) -> Result<(SpaceContext, CommandIdentity), PortError>
+ use<> {
    let witness = source.witness().clone();
    let step_auth = owner.auth.clone();
    let step_budget = owner.budget();
    let deadline = owner.deadline;
    move |scope: &HistoryScope, label: &'static str, ordinal: u16| {
        let identity = step_identity(&step_auth, scope, label, ordinal, proposal);
        let current_budget = CallBudget {
            remaining: deadline.saturating_duration_since(tokio::time::Instant::now()),
            ..step_budget.clone()
        };
        let ctx = SpaceContext::new(step_auth.clone(), scope.clone(), current_budget)?
            .with_confirmed_chat_step(witness.clone(), &identity)?;
        Ok((ctx, identity))
    }
}

pub(super) async fn confirm(
    registry: &ToolRegistry,
    account: AccountContext,
    request: ConfirmProposedDiff,
) -> Result<ConfirmedDiffOutcome, PortError> {
    let (source, envelope, mut owner) = resolve_for_human(registry, account, &request).await?;
    let target_spaces = proposal_target_spaces(&envelope.action);
    let is_memory = matches!(envelope.action, ProposedAction::Memory(_));
    let tool = owner.tool;
    let authority = proposal_steps(&owner, &source, request.proposal);
    let outcome = match envelope.action {
        ProposedAction::Notes(notes) => {
            note_tools::apply_proposal(&mut owner, notes, &authority).await
        }
        ProposedAction::Links(links) => {
            organize::apply_links(&owner, tool, &links, source.witness(), |ordinal, scope| {
                Ok(step_identity(
                    &owner.auth,
                    scope,
                    "link",
                    ordinal,
                    request.proposal,
                ))
            })
            .await
        }
        ProposedAction::Memory(memory) => commit_memory(&owner, authority, memory).await,
    };
    if let Err(ref error) = outcome
        && super::should_abort_tentative_plans(error)
    {
        owner.abort_tentative_plans().await;
    }
    let map_release_error = |error: PortError| match error {
        PortError::Domain(
            DomainError::AuthenticationFailed
            | DomainError::AccessDenied
            | DomainError::ResourceNotFound
            | DomainError::SpaceReadOnly
            | DomainError::AbilityWriteForbidden,
        ) => error,
        other => owner.map_write_error(tool.name(), other),
    };
    match outcome {
        Ok(result) => {
            verify_live_proposal_human(registry, &owner, &target_spaces, is_memory)
                .await
                .map_err(map_release_error)?;
            Ok(ConfirmedDiffOutcome {
                proposal_id: request.proposal,
                tool: tool.name().to_owned(),
                result,
            })
        }
        Err(error) => {
            let mapped = owner.map_write_error(tool.name(), error);
            if super::should_revalidate_external_error(&mapped) {
                verify_live_proposal_human(registry, &owner, &target_spaces, is_memory)
                    .await
                    .map_err(map_release_error)?;
            }
            Err(mapped)
        }
    }
}

pub(super) async fn preview(
    registry: &ToolRegistry,
    account: AccountContext,
    request: ConfirmProposedDiff,
) -> Result<ProposedDiffPreview, PortError> {
    let (source, envelope, mut owner) = resolve_for_human(registry, account, &request).await?;
    let target_spaces = proposal_target_spaces(&envelope.action);
    let is_memory = matches!(envelope.action, ProposedAction::Memory(_));

    let preview_result: Result<ProposedDiffPreview, PortError> = super::box_future(|| async {
        let mut preview = ProposedDiffPreview {
            proposal_id: request.proposal,
            tool: owner.tool.name().to_owned(),
            change: None,
            unified_preview: None,
            unified_preview_truncated: None,
            memory: None,
        };
        match &envelope.action {
            ProposedAction::Notes(notes) => {
                // Creation and moves resolve separate endpoints. Require a
                // single Space cut across the source, destination and links.
                let start = match notes {
                    note_tools::PreparedNoteAction::Create(_)
                    | note_tools::PreparedNoteAction::Move { .. } => {
                        Some(session::readable_space(&owner, notes.target_space()).await?)
                    }
                    _ => None,
                };
                let steps = proposal_steps(&owner, &source, request.proposal);
                preview.change =
                    Some(note_tools::describe_proposal(&mut owner, notes, &steps).await?);
                if let Some(rendered) = note_tools::preview_proposal(&mut owner, notes).await? {
                    preview.unified_preview = Some(rendered.diff);
                    preview.unified_preview_truncated = Some(rendered.truncated);
                }
                if let Some(start) = start {
                    let end = session::readable_space(&owner, notes.target_space()).await?;
                    start.history.check(&end.history)?;
                    if start.last_seq != end.last_seq {
                        return Err(invalid(ValidationReason::CursorStale));
                    }
                }
            }
            ProposedAction::Memory(plan) => {
                let current = registry
                    .control
                    .inspect_memory_target(
                        owner.account(),
                        plan.target.clone(),
                        plan.category.clone(),
                    )
                    .await?;
                check_memory_target(plan, &current)?;
                if current.revision != plan.expected_revision {
                    return Err(memory_conflict(current.revision));
                }
                let mut memory = json!({
                    "target": match &plan.target {
                        MemoryTarget::User { .. } => "user",
                        MemoryTarget::Project { .. } => "project",
                    },
                    "spaceId": plan.scope.space_id,
                    "category": plan.category,
                    "observation": plan.observation,
                    "summary": plan.summary,
                    "versionToken": plan.expected_revision,
                });
                if let MemoryTarget::Project { folder } = &plan.target {
                    memory["projectFolder"] = json!(folder.folder_id);
                }
                preview.memory = Some(memory);
            }
            ProposedAction::Links(links) => {
                preview.change = Some(organize::describe_links(&owner, links).await?);
            }
        }
        Ok(preview)
    })
    .await;

    match preview_result {
        Ok(preview) => {
            verify_live_proposal_human(registry, &owner, &target_spaces, is_memory).await?;
            Ok(preview)
        }
        Err(error) => {
            if super::should_revalidate_external_error(&error) {
                verify_live_proposal_human(registry, &owner, &target_spaces, is_memory).await?;
            }
            Err(error)
        }
    }
}

async fn resolve_for_human<'a>(
    registry: &'a ToolRegistry,
    account: AccountContext,
    request: &ConfirmProposedDiff,
) -> Result<
    (
        CanonicalChatProposal,
        ProposedDiffEnvelopeV1,
        ToolCallContext<'a>,
    ),
    PortError,
> {
    let deadline = super::deadline_from(account.budget.remaining);
    let budget = || CallBudget {
        remaining: deadline.saturating_duration_since(tokio::time::Instant::now()),
        ..account.budget.clone()
    };
    let verify = |access| {
        registry.control.revalidate_proposal_human(
            AccountContext::new(account.auth().clone(), budget()),
            access,
        )
    };
    let read_auth = verify(ProposalHumanAccess::ReadOnly).await?;
    let read_scope = SpaceContext::new(read_auth.clone(), request.source.clone(), budget())?;
    let source = registry
        .engine
        .read_chat_proposal(
            read_scope,
            ChatProposalRead {
                thread: request.thread.clone(),
                entry: request.entry,
            },
        )
        .await?;
    let envelope: ProposedDiffEnvelopeV1 = serde_json::from_str(&source.envelope)
        .map_err(|_| invalid(ValidationReason::InvalidState))?;
    let tool = ToolName::parse(&envelope.tool)
        .filter(|tool| reversible(*tool))
        .ok_or_else(|| invalid(ValidationReason::InvalidState))?;
    if envelope.version != 1
        || envelope.rules != RULES_VERSION
        || envelope.proposal_id != request.proposal
        || envelope.source != request.source
        || envelope.thread != request.thread
        || &envelope.call_id != source.witness().call_id()
        || source.witness().tool_name() != tool.name()
        || Some(source.witness().effect_kind()) != tool.confirmed_effect_kind()
        || request.proposal
            != proposal_id(
                &request.thread,
                source.witness().call_id(),
                &envelope.action,
            )?
        || !action_matches(&envelope.action, tool)
    {
        return Err(DomainError::ResourceNotFound.into());
    }

    let write_auth = verify(ProposalHumanAccess::Write).await?;
    read_auth.check_external_read_not_narrowed(&write_auth)?;
    let owner = ToolCallContext::confirmed(registry, write_auth, budget(), tool, request.proposal)?;
    Ok((source, envelope, owner))
}

fn action_matches(action: &ProposedAction, tool: ToolName) -> bool {
    match action {
        ProposedAction::Notes(note) => note.tool_name() == tool,
        ProposedAction::Links(links) => match tool {
            ToolName::Link => links.len() == 1,
            ToolName::LinkMany => !links.is_empty() && links.len() <= 100,
            _ => false,
        },
        ProposedAction::Memory(memory) => matches!(
            (&memory.target, tool),
            (MemoryTarget::User { .. }, ToolName::RememberAboutUser)
                | (MemoryTarget::Project { .. }, ToolName::RememberAboutProject)
        ),
    }
}

fn step_identity(
    auth: &notarium_core::auth::EngineAuthContext,
    scope: &HistoryScope,
    label: &str,
    ordinal: u16,
    proposal: ContentDigest,
) -> CommandIdentity {
    let fields = &[
        proposal.as_bytes().as_slice(),
        label.as_bytes(),
        &ordinal.to_be_bytes(),
    ];
    CommandIdentity {
        scope: scope.clone(),
        actor: auth.principal().clone(),
        key: derive_key("notarium.proposal.step-key.v1", fields),
        hash: derive_digest("notarium.proposal.step-digest.v1", fields),
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ProposedDiffEnvelopeV1 {
    version: u8,
    rules: u8,
    proposal_id: ContentDigest,
    source: HistoryScope,
    thread: ChatThreadId,
    call_id: CommandKey,
    tool: String,
    action: ProposedAction,
}

#[derive(Serialize, Deserialize)]
#[serde(
    tag = "kind",
    content = "action",
    rename_all = "snake_case",
    deny_unknown_fields
)]
enum ProposedAction {
    Notes(note_tools::PreparedNoteAction),
    Links(Vec<organize::LinkPlan>),
    Memory(PreparedMemory),
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct PreparedMemory {
    scope: HistoryScope,
    target: MemoryTarget,
    note: NoteId,
    parent: FolderId,
    category: String,
    observation: String,
    #[serde(deserialize_with = "notarium_core::ports::control::deserialize_required_option")]
    summary: Option<String>,
    #[serde(deserialize_with = "notarium_core::ports::control::deserialize_required_option")]
    expected_revision: Option<RevisionId>,
}

fn reference(args: &Value, key: &str) -> Result<NoteId, PortError> {
    Ok(NoteId::parse(
        args[key]
            .as_str()
            .ok_or_else(|| invalid(ValidationReason::InvalidQuery))?,
    )?)
}

pub(super) fn reversible(tool: ToolName) -> bool {
    matches!(
        tool,
        ToolName::CreateNote
            | ToolName::CreateNotes
            | ToolName::EditNote
            | ToolName::DeleteNote
            | ToolName::MoveNote
            | ToolName::RenameNote
            | ToolName::Link
            | ToolName::LinkMany
            | ToolName::RememberAboutUser
            | ToolName::RememberAboutProject
    )
}

pub(super) struct ProposalTrigger {
    pub(super) prebound_exceeded: bool,
    pub(super) foreign_spaces: std::collections::BTreeMap<SpaceId, super::ForeignSpaceWitnessKind>,
    pub(super) histories: std::collections::BTreeSet<HistoryScope>,
}

pub(super) enum ProposalDecision {
    Direct,
    Proposal(ProposalTrigger),
}

fn validate_reversible_input(tool: ToolName, args: &Value) -> Result<bool, PortError> {
    if matches!(
        tool,
        ToolName::CreateNote | ToolName::CreateNotes | ToolName::RememberAboutProject
    ) {
        let project = args["project"]
            .as_str()
            .ok_or_else(|| invalid(ValidationReason::InvalidQuery))?;
        let _ = session::project_handle(project)?;
    }
    match tool {
        ToolName::CreateNote
        | ToolName::CreateNotes
        | ToolName::EditNote
        | ToolName::DeleteNote
        | ToolName::MoveNote
        | ToolName::RenameNote => note_tools::validate_proposal_input(tool, args),
        ToolName::Link | ToolName::LinkMany => {
            organize::validate_link_proposal_input(tool, args)?;
            Ok(false)
        }
        ToolName::RememberAboutUser | ToolName::RememberAboutProject => {
            let parsed = MemoryArgs::parse(args.clone())?;
            Ok(parsed.serialized_payload_len()?
                > notarium_core::ports::AppendChat::MAX_STRUCTURED_BODY_BYTES - 256)
        }
        _ => Ok(false),
    }
}

pub(super) async fn needs_proposal(
    call: &ToolCallContext<'_>,
    binding: &PersonalToolInvocation,
    args: &Value,
) -> Result<ProposalDecision, PortError> {
    if !reversible(call.tool) {
        return Ok(ProposalDecision::Direct);
    }
    // Only chats anchored in a Personal Space can emit ProposedDiffs. Checking
    // the source Space kind before resolving any foreign target prevents a
    // Personal chat anchored in a Shared Space from probing foreign targets
    // and failing `personal_source` with untainted `AccessDenied`.
    let source_space = call
        .registry
        .catalog
        .space(call.budget(), binding.source.space_id.clone())
        .await?;
    binding.source.check(&source_space.history)?;
    if source_space.space.kind != SpaceKind::Personal {
        return Ok(ProposalDecision::Direct);
    }
    // Validate pure semantic argument syntax in a single pass before resolving
    // any foreign note or project handle so invalid calls cannot distinguish
    // missing vs existing cross-space targets without tainting.
    let prebound_exceeded = validate_reversible_input(call.tool, args)?;
    if call.auth.taint().is_tainted() {
        return Ok(ProposalDecision::Proposal(ProposalTrigger {
            prebound_exceeded,
            foreign_spaces: std::collections::BTreeMap::new(),
            histories: std::collections::BTreeSet::new(),
        }));
    }
    let pin = call
        .auth
        .pinned_write_space()
        .ok_or_else(|| invalid(ValidationReason::InvalidAuthority))?;
    let external = |space: &SpaceId| pin != space;
    let pre_needs_checkpoint = call.egress_checkpoint();
    let mut trigger_foreign_spaces =
        std::collections::BTreeMap::<SpaceId, super::ForeignSpaceWitnessKind>::new();
    let mut trigger_histories = std::collections::BTreeSet::<HistoryScope>::new();
    let result = match call.tool {
        ToolName::CreateNote | ToolName::CreateNotes | ToolName::RememberAboutProject => {
            let project = args["project"]
                .as_str()
                .ok_or_else(|| invalid(ValidationReason::InvalidQuery))?;
            let (space_slug, _) = session::project_handle(project)?;
            let pin_slug = if pin == &binding.source.space_id {
                source_space.slug.clone()
            } else {
                call.registry
                    .catalog
                    .space(call.budget(), pin.clone())
                    .await?
                    .slug
            };
            // Compare strictly against the caller's own primary Space slug so
            // non-primary slugs enter `proposals::prepare` uniformly without
            // probing foreign Space existence/consent before `prebound_exceeded`,
            // while primary-Space direct writes skip `session::resolve_project`
            // (preserving same-key replay after project rename or trash).
            notarium_syntax::unicode::lookup_key(&pin_slug)
                != notarium_syntax::unicode::lookup_key(space_slug)
        }
        ToolName::EditNote
        | ToolName::DeleteNote
        | ToolName::MoveNote
        | ToolName::RenameNote
        | ToolName::Link => {
            let arg = if call.tool == ToolName::Link {
                "from"
            } else {
                "ref"
            };
            let note = reference(args, arg)?;
            match corpus::locate_note_preflight_deferred(call, &note).await {
                Ok(corpus::PreflightNoteLocation::Single(found)) => {
                    let (scope, located) = *found;
                    if external(&scope.scope().space_id) {
                        trigger_histories.insert(scope.scope().clone());
                        if scope.auth().can_access_space_wide(&scope.scope().space_id) {
                            let kind = if located.facts.class == DocClass::Skill {
                                super::ForeignSpaceWitnessKind::Skill
                            } else {
                                super::ForeignSpaceWitnessKind::Metadata
                            };
                            trigger_foreign_spaces.insert(scope.scope().space_id.clone(), kind);
                        }
                        true
                    } else {
                        false
                    }
                }
                Ok(corpus::PreflightNoteLocation::Collision(collision)) => {
                    let mut known_scopes: Vec<super::RejectedKnownScope<'_>> = collision
                        .known_notes
                        .iter()
                        .map(|(history, facts)| super::RejectedKnownScope::NoteFacts {
                            history,
                            facts,
                        })
                        .collect();
                    if !collision
                        .known_notes
                        .iter()
                        .any(|(history, _)| history == &binding.source)
                    {
                        known_scopes.push(super::RejectedKnownScope::SpaceOnly(&binding.source));
                    }
                    let settled = call
                        .settle_rejected_error_egress(
                            pre_needs_checkpoint.clone(),
                            pre_needs_checkpoint,
                            &known_scopes,
                            collision.foreign,
                            collision.error,
                        )
                        .await?;
                    return Err(settled);
                }
                Err(error) if matches!(error, PortError::Domain(DomainError::ResourceNotFound)) => {
                    let replayed_res = if call.tool == ToolName::Link {
                        organize::has_journaled_direct_link_for_space(call, pin, &note).await
                    } else {
                        note_tools::has_journaled_direct_note_for_space(call, pin, &note).await
                    };
                    let replayed_primary = match replayed_res {
                        Ok(replayed) => replayed,
                        Err(err) => {
                            call.rollback_egress(pre_needs_checkpoint);
                            return Err(err);
                        }
                    };
                    if replayed_primary {
                        false
                    } else {
                        return Err(error);
                    }
                }
                Err(error) => return Err(error),
            }
        }
        ToolName::LinkMany => {
            let items = args["links"]
                .as_array()
                .ok_or_else(|| invalid(ValidationReason::InvalidQuery))?;
            let mut seen_from = std::collections::BTreeSet::new();
            let mut deferred_collision: Option<corpus::DeferredNoteCollision> = None;
            let mut any_collision_touches_foreign_non_instance = false;
            let mut requires_proposal = false;
            for item in items {
                if !organize::is_valid_link_item(item) {
                    continue;
                }
                let Ok(note) = reference(item, "from") else {
                    continue;
                };
                if !seen_from.insert(note.clone()) {
                    continue;
                }
                let item_cp = call.egress_checkpoint();
                match corpus::locate_note_preflight_deferred(call, &note).await {
                    Ok(corpus::PreflightNoteLocation::Single(found))
                        if external(&found.0.scope().space_id) =>
                    {
                        let (scope, located) = *found;
                        match corpus::admit_provider_note_read(call, &scope, &located).await {
                            Ok(_) => {
                                let writable =
                                    note_tools::authorize_proposal_note_class(located.facts.class)
                                        .is_ok()
                                        && scope
                                            .auth()
                                            .spaces()
                                            .get(&scope.scope().space_id)
                                            .is_some_and(|grant| {
                                                grant.role != notarium_core::auth::SpaceRole::Viewer
                                                    && grant
                                                        .write_classes
                                                        .contains(&located.facts.class)
                                            });
                                if writable {
                                    requires_proposal = true;
                                    trigger_histories.insert(scope.scope().clone());
                                    if scope.auth().can_access_space_wide(&scope.scope().space_id) {
                                        let kind = if located.facts.class == DocClass::Skill {
                                            super::ForeignSpaceWitnessKind::Skill
                                        } else {
                                            super::ForeignSpaceWitnessKind::Metadata
                                        };
                                        super::merge_foreign_space(
                                            &mut trigger_foreign_spaces,
                                            scope.scope().space_id.clone(),
                                            kind,
                                        );
                                    }
                                }
                            }
                            Err(error) if corpus::hidden(&error) => (),
                            Err(error) => {
                                call.rollback_egress(pre_needs_checkpoint);
                                return Err(error);
                            }
                        }
                    }
                    Ok(corpus::PreflightNoteLocation::Single(_)) => (),
                    Ok(corpus::PreflightNoteLocation::Collision(collision)) => {
                        let touches_foreign_non_instance = collision
                            .foreign
                            .keys()
                            .any(|space_id| !call.auth.is_instance_space(space_id))
                            || collision.known_notes.iter().any(|(history, _)| {
                                external(&history.space_id)
                                    && !call.auth.is_instance_space(&history.space_id)
                            });
                        any_collision_touches_foreign_non_instance |= touches_foreign_non_instance;
                        for (history, _) in collision.known_notes.iter() {
                            if external(&history.space_id) {
                                trigger_histories.insert(history.clone());
                            }
                        }
                        for (space_id, kind) in &collision.foreign {
                            super::merge_foreign_space(
                                &mut trigger_foreign_spaces,
                                space_id.clone(),
                                *kind,
                            );
                        }
                        if deferred_collision.is_none() {
                            deferred_collision = Some(collision);
                        } else {
                            call.rollback_egress(item_cp);
                        }
                    }
                    Err(error) if corpus::hidden(&error) => (),
                    Err(error) => {
                        call.rollback_egress(pre_needs_checkpoint);
                        return Err(error);
                    }
                }
            }
            if requires_proposal {
                true
            } else if let Some(collision) = deferred_collision {
                if call.auth.taint().is_tainted() || any_collision_touches_foreign_non_instance {
                    true
                } else {
                    let mut known_scopes: Vec<super::RejectedKnownScope<'_>> = collision
                        .known_notes
                        .iter()
                        .map(|(history, facts)| super::RejectedKnownScope::NoteFacts {
                            history,
                            facts,
                        })
                        .collect();
                    if !collision
                        .known_notes
                        .iter()
                        .any(|(history, _)| history == &binding.source)
                    {
                        known_scopes.push(super::RejectedKnownScope::SpaceOnly(&binding.source));
                    }
                    let settled = call
                        .settle_rejected_error_egress(
                            pre_needs_checkpoint.clone(),
                            pre_needs_checkpoint,
                            &known_scopes,
                            collision.foreign,
                            collision.error,
                        )
                        .await?;
                    return Err(settled);
                }
            } else {
                false
            }
        }
        _ => false,
    };
    if result || call.auth.taint().is_tainted() {
        let mut spaces = call.observed_foreign_error_spaces_since(&pre_needs_checkpoint);
        for (id, kind) in trigger_foreign_spaces {
            super::merge_foreign_space(&mut spaces, id, kind);
        }
        call.rollback_egress(pre_needs_checkpoint);
        Ok(ProposalDecision::Proposal(ProposalTrigger {
            prebound_exceeded,
            foreign_spaces: spaces,
            histories: trigger_histories,
        }))
    } else {
        call.rollback_egress(pre_needs_checkpoint);
        Ok(ProposalDecision::Direct)
    }
}

pub(super) async fn personal_source(
    call: &ToolCallContext<'_>,
    binding: &PersonalToolInvocation,
) -> Result<(), PortError> {
    let PrincipalKind::AgentRun(active) = call.auth.kind() else {
        return Err(DomainError::AccessDenied.into());
    };
    if call.auth.pinned_write_space() != Some(&binding.source.space_id)
        || binding.owner.auth().principal() != call.auth.principal()
        || !matches!(call.target, EgressTarget::InAppProvider { .. })
    {
        return Err(DomainError::AccessDenied.into());
    }
    let space = call
        .registry
        .catalog
        .space(call.budget(), binding.source.space_id.clone())
        .await?;
    binding.source.check(&space.history)?;
    if space.space.kind != SpaceKind::Personal {
        return Err(DomainError::AccessDenied.into());
    }
    let scope = call.confined_space(binding.source.clone()).await?;
    let branch = call
        .registry
        .engine
        .read_chat_context(
            scope,
            ChatRead {
                thread: binding.thread.clone(),
                leaf: binding.leaf,
                before: None,
                after: None,
                max_entries: PageLimit::new(1)?,
            },
        )
        .await?;
    if branch.thread.id != binding.thread
        || branch.thread.space != binding.source.space_id
        || branch.thread.kind != ChatThreadKind::Personal
        || &branch.thread.owner != call.auth.principal()
        || branch.thread.active_run.as_ref() != Some(active)
        || branch.thread.head != binding.leaf
    {
        return Err(DomainError::ResourceNotFound.into());
    }
    Ok(())
}

fn encode<T: Serialize>(value: &T) -> Result<String, PortError> {
    serde_json::to_string(value).map_err(|_| invalid(ValidationReason::InvalidState))
}

fn proposal_id(
    thread: &ChatThreadId,
    call: &CommandKey,
    action: &ProposedAction,
) -> Result<ContentDigest, PortError> {
    Ok(derive_digest(
        "notarium:proposed-diff:v1",
        &[
            thread.as_str().as_bytes(),
            call.as_str().as_bytes(),
            encode(action)?.as_bytes(),
        ],
    ))
}

async fn plan_memory(
    owner: &ToolCallContext<'_>,
    provider: &ToolCallContext<'_>,
    tool: ToolName,
    args: Value,
    project: Option<note_tools::ProjectRoute>,
    user_history: Option<HistoryScope>,
) -> Result<PreparedMemory, PortError> {
    let args = MemoryArgs::parse(args)?;
    let target = match (tool, &project, &user_history) {
        (ToolName::RememberAboutProject, Some(project), None) => MemoryTarget::Project {
            folder: project.reference.clone(),
        },
        (ToolName::RememberAboutUser, None, Some(_)) => args.user_target(owner)?,
        _ => return Err(invalid(ValidationReason::InvalidState)),
    };
    let input = args.into_input(target);
    let current = match input
        .inspect(owner.registry.control.as_ref(), owner.account())
        .await
    {
        Ok(current) => current,
        Err(error) => {
            if matches!(error, PortError::Domain(DomainError::SpaceReadOnly)) {
                let provider_scope = if let Some(project) = &project {
                    provider
                        .confined_space(project.scope.clone())
                        .await
                        .map_err(|err| provider.collapse_hidden(err))?
                } else if let Some(history) = &user_history {
                    provider
                        .confined_space(history.clone())
                        .await
                        .map_err(|err| provider.collapse_hidden(err))?
                } else {
                    return Err(invalid(ValidationReason::InvalidState));
                };
                let owner_scope = owner.confined_space(provider_scope.scope().clone()).await?;
                super::memory::witness_memory_readonly(
                    provider,
                    &provider_scope,
                    &owner_scope,
                    &input.target,
                    input.version_token.is_some(),
                )
                .await?;
            }
            return Err(error);
        }
    };
    provider.invalidate_provider_selection(&current.scope.space_id);
    let mut provider_scope = provider
        .confined_space(current.scope.clone())
        .await
        .map_err(|err| provider.collapse_hidden(err))?;
    let required_class = input
        .version_token
        .is_some()
        .then_some(DocClass::AgentMemory);
    if let Some(project) = &project {
        project
            .scope
            .check(&current.scope)
            .map_err(|e| provider.collapse_hidden(e.into()))?;
        corpus::admit_folder_boundary(
            provider,
            &provider_scope,
            &project.reference,
            Some(&project.reference.folder_id),
            required_class,
        )
        .await
        .map_err(|err| provider.collapse_hidden(err))?;
    } else {
        if let Some(history) = &user_history {
            history
                .check(&current.scope)
                .map_err(|e| provider.collapse_hidden(e.into()))?;
        }
        corpus::admit_space_root_boundary(provider, &provider_scope, required_class)
            .await
            .map_err(|err| provider.collapse_hidden(err))?;
    }
    if input.version_token.is_some() && current.revision.is_some() {
        witness_memory_revision(
            provider,
            &provider_scope,
            &input.target,
            &current.resolved.note.note_id,
        )
        .await?;
        provider.invalidate_provider_selection(&current.scope.space_id);
        provider_scope = provider
            .confine_scope(provider_scope)
            .await
            .map_err(|err| provider.collapse_hidden(err))?;
        match &input.target {
            MemoryTarget::Project { folder } => {
                corpus::admit_folder_boundary(
                    provider,
                    &provider_scope,
                    folder,
                    Some(&folder.folder_id),
                    Some(DocClass::AgentMemory),
                )
                .await
                .map_err(|err| provider.collapse_hidden(err))?;
            }
            MemoryTarget::User { .. } => {
                corpus::admit_space_root_boundary(
                    provider,
                    &provider_scope,
                    Some(DocClass::AgentMemory),
                )
                .await
                .map_err(|err| provider.collapse_hidden(err))?;
            }
        }
    }
    if let Some(expected) = &input.version_token
        && current.revision.as_ref() != Some(expected)
    {
        return Err(memory_conflict(current.revision));
    }
    match &input.target {
        MemoryTarget::Project { folder } => {
            if let Some(origin) =
                corpus::record_folder_origin_info(provider, &provider_scope, folder)
                    .await
                    .map_err(|err| provider.collapse_hidden(err))?
                && origin.project.as_ref() != Some(&folder.folder_id)
            {
                corpus::witness_folder_project_change(provider, &provider_scope)
                    .map_err(|err| provider.collapse_hidden(err))?;
            }
        }
        MemoryTarget::User { .. } => {
            provider.record_space_metadata_witness(&current.scope.space_id)?;
        }
    }
    Ok(PreparedMemory {
        scope: current.scope,
        target: input.target,
        category: input.category,
        note: current.resolved.note.note_id,
        parent: current.parent,
        observation: input.observation,
        summary: input.summary,
        expected_revision: current.revision,
    })
}

fn memory_conflict(revision: Option<RevisionId>) -> PortError {
    match revision {
        Some(current) => DomainError::RevisionConflict {
            current,
            lineage: None,
        }
        .into(),
        None => DomainError::ResourceNotFound.into(),
    }
}

async fn commit_memory(
    owner: &ToolCallContext<'_>,
    authority: impl Fn(
        &HistoryScope,
        &'static str,
        u16,
    ) -> Result<(SpaceContext, CommandIdentity), PortError>,
    plan: PreparedMemory,
) -> Result<Value, PortError> {
    let (scope, identity) = authority(&plan.scope, "append-memory", 0)?;
    let current = owner
        .registry
        .control
        .inspect_memory_target(owner.account(), plan.target.clone(), plan.category.clone())
        .await?;
    check_memory_target(&plan, &current)?;
    let input = MemoryInput {
        target: plan.target,
        category: plan.category,
        observation: plan.observation,
        summary: plan.summary,
        version_token: plan.expected_revision,
    };
    let mode = if input.version_token.is_some() {
        MemoryWriteMode::RequireExisting
    } else {
        MemoryWriteMode::RequireAbsent
    };
    let mutation = input.into_mutation(current.resolved, identity, mode)?;
    let scope = owner.fence_confirmed_effect(scope).await?;
    let committed = owner.registry.engine.append_memory(scope, mutation).await?;
    owner.mark_write_outcome(committed.replayed);
    const LABEL: &str = "notarium.mcp.confirmed-memory-receipt.v1";
    note_tools::check_note_receipt(
        LABEL,
        &plan.scope,
        &plan.note,
        committed.receipt.scope(),
        &committed.value.revision.note,
    )?;
    Ok(json!({
        "outcome": "applied",
        "noteId": committed.value.revision.note,
        "versionToken": committed.value.revision.revision,
    }))
}

fn check_memory_target(
    plan: &PreparedMemory,
    current: &MemoryTargetSnapshot,
) -> Result<(), PortError> {
    plan.scope.check(&current.scope)?;
    if current.resolved.note.note_id != plan.note || current.parent != plan.parent {
        return Err(invalid(ValidationReason::SourceMismatch));
    }
    Ok(())
}
