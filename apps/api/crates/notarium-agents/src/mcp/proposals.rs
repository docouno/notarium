use super::{
    EgressTarget, ToolCallContext, ToolName, ToolRegistry, corpus, derive_digest, derive_key,
    invalid,
    memory::{MemoryArgs, MemoryInput},
    note_tools, organize, session,
};
use notarium_core::{
    DomainError,
    auth::{PrincipalKind, ProposalHumanAccess, SpaceKind},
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
    handle: &str,
    required_class: Option<notarium_core::classes::DocClass>,
) -> Result<(SpaceContext, bool), PortError> {
    let (space_slug, _) = session::project_handle(handle)?;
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
        let Some(grant) = scope.auth().spaces().get(&scope.scope().space_id) else {
            return Err(DomainError::ResourceNotFound.into());
        };
        if grant.project_root.is_some() {
            return Err(DomainError::ResourceNotFound.into());
        }
        if let Some(class) = required_class
            && !grant.read_classes.contains(&class)
        {
            return Err(DomainError::ResourceNotFound.into());
        }
        let selection = call
            .provider_selection(&scope)
            .await
            .map_err(|err| call.collapse_hidden(err))?;
        if let Some(sel) = selection {
            if sel.project_only.is_some() {
                return Err(DomainError::ResourceNotFound.into());
            }
            if let Some(class) = required_class
                && !sel.policy.allowed_classes.contains(&class)
            {
                return Err(DomainError::ResourceNotFound.into());
            }
        }
    }
    Ok((scope, is_foreign))
}

async fn admit_proposal_targets(
    call: &ToolCallContext<'_>,
    planning: &ToolCallContext<'_>,
    args: &Value,
    touched_foreign: &mut Option<(SpaceId, super::ForeignSpaceWitnessKind)>,
) -> Result<(), PortError> {
    let record_non_primary = |slot: &mut Option<(SpaceId, super::ForeignSpaceWitnessKind)>,
                              space_id: &SpaceId,
                              kind: super::ForeignSpaceWitnessKind| {
        if call
            .auth
            .pinned_write_space()
            .is_some_and(|pin| pin != space_id)
        {
            *slot = Some((space_id.clone(), kind));
        }
    };
    match call.tool {
        ToolName::EditNote | ToolName::DeleteNote | ToolName::MoveNote | ToolName::RenameNote => {
            let note_id = reference(args, "ref")?;
            let (scope, note) = corpus::locate_note_preflight(call, &note_id)
                .await
                .map_err(|err| call.collapse_hidden(err))?;
            record_non_primary(
                touched_foreign,
                &scope.scope().space_id,
                super::ForeignSpaceWitnessKind::Metadata,
            );
            corpus::admit_provider_note_read(call, &scope, &note)
                .await
                .map_err(|err| call.collapse_hidden(err))?;
            if note.facts.class == notarium_core::classes::DocClass::Skill {
                record_non_primary(
                    touched_foreign,
                    &scope.scope().space_id,
                    super::ForeignSpaceWitnessKind::Skill,
                );
            }
            let owner_scope = planning.space(scope.scope().clone())?;
            let owner_note =
                corpus::note_in_space_preflight(planning, &owner_scope, &note_id).await?;
            corpus::admit_provider_note_read(call, &scope, &owner_note)
                .await
                .map_err(|err| call.collapse_hidden(err))?;
            if owner_note.facts.class == notarium_core::classes::DocClass::Skill {
                record_non_primary(
                    touched_foreign,
                    &scope.scope().space_id,
                    super::ForeignSpaceWitnessKind::Skill,
                );
            }
            note_tools::authorize_proposal_note_class(owner_note.facts.class)?;
            note_tools::authorize_note_write(&owner_scope, &owner_note.facts)?;
            note_tools::preflight_proposal(call, planning, call.tool, args).await
        }
        ToolName::CreateNote | ToolName::CreateNotes => {
            let handle = args["project"]
                .as_str()
                .ok_or_else(|| invalid(ValidationReason::InvalidQuery))?;
            let (precheck_scope, _) = precheck_project_proposal_space(
                call,
                handle,
                Some(notarium_core::classes::DocClass::UserDoc),
            )
            .await?;
            record_non_primary(
                touched_foreign,
                &precheck_scope.scope().space_id,
                super::ForeignSpaceWitnessKind::Projects,
            );
            let project = session::resolve_project(call, handle)
                .await
                .map_err(|err| call.collapse_hidden(err))?;
            let scope = session::space(call, &project.folder.space_id)
                .await
                .map_err(|err| call.collapse_hidden(err))?;
            let folder = call
                .registry
                .catalog
                .folder(call.account(), project.folder.clone())
                .await
                .map_err(|err| call.collapse_hidden(err))?;
            corpus::admit_folder_write(
                call,
                &scope,
                &project.folder,
                &folder.ancestor_folders,
                notarium_core::classes::DocClass::UserDoc,
            )
            .await
            .map_err(|err| call.collapse_hidden(err))?;
            let owner_scope = planning.space(scope.scope().clone())?;
            let owner_write_scope = owner_scope.clone().restrict_to_project(&project.folder)?;
            let _ = corpus::authorize_folder_direct_write(
                planning,
                &owner_write_scope,
                &project.folder,
                Some(project.folder.folder_id.clone()),
                notarium_core::classes::DocClass::UserDoc,
            )
            .await?;
            Ok(())
        }
        ToolName::Link => {
            organize::validate_link_proposal_input(call.tool, args)?;
            let note_id = reference(args, "from")?;
            let (scope, note) = corpus::locate_note_preflight(call, &note_id)
                .await
                .map_err(|err| call.collapse_hidden(err))?;
            record_non_primary(
                touched_foreign,
                &scope.scope().space_id,
                super::ForeignSpaceWitnessKind::Metadata,
            );
            corpus::admit_provider_note_read(call, &scope, &note)
                .await
                .map_err(|err| call.collapse_hidden(err))?;
            if note.facts.class == notarium_core::classes::DocClass::Skill {
                record_non_primary(
                    touched_foreign,
                    &scope.scope().space_id,
                    super::ForeignSpaceWitnessKind::Skill,
                );
            }
            let owner_scope = planning.space(scope.scope().clone())?;
            let owner_note =
                corpus::note_in_space_preflight(planning, &owner_scope, &note_id).await?;
            corpus::admit_provider_note_read(call, &scope, &owner_note)
                .await
                .map_err(|err| call.collapse_hidden(err))?;
            if owner_note.facts.class == notarium_core::classes::DocClass::Skill {
                record_non_primary(
                    touched_foreign,
                    &scope.scope().space_id,
                    super::ForeignSpaceWitnessKind::Skill,
                );
            }
            organize::authorize_link_source_owner(&owner_scope, &owner_note.facts)?;
            Ok(())
        }
        ToolName::LinkMany => organize::validate_link_proposal_input(call.tool, args),
        ToolName::RememberAboutUser => {
            let parsed = MemoryArgs::parse(args.clone())?;
            Box::pin(super::memory::admit_user_boundary(
                call,
                parsed.has_version_token(),
            ))
            .await?;
            let target = parsed
                .resolve_target(call, ToolName::RememberAboutUser)
                .await?;
            let snapshot = call
                .registry
                .control
                .inspect_memory_target(planning.account(), target, parsed.category().to_owned())
                .await?;
            record_non_primary(
                touched_foreign,
                &snapshot.scope.space_id,
                super::ForeignSpaceWitnessKind::Metadata,
            );
            if call
                .auth
                .spaces()
                .get(&snapshot.scope.space_id)
                .is_none_or(|grant| grant.project_root.is_some())
            {
                return Err(DomainError::ResourceNotFound.into());
            }
            let scope = call
                .space(snapshot.scope)
                .map_err(|err| call.collapse_hidden(err))?;
            let folder_ref = notarium_core::model::FolderRef {
                space_id: scope.scope().space_id.clone(),
                folder_id: snapshot.parent,
            };
            let required_class = parsed
                .has_version_token()
                .then_some(notarium_core::classes::DocClass::AgentMemory);
            corpus::admit_folder_boundary(call, &scope, &folder_ref, &[], required_class)
                .await
                .map_err(|err| call.collapse_hidden(err))?;
            Ok(())
        }
        ToolName::RememberAboutProject => {
            let parsed = MemoryArgs::parse(args.clone())?;
            let handle = args["project"]
                .as_str()
                .ok_or_else(|| invalid(ValidationReason::InvalidQuery))?;
            let (precheck_scope, _) = precheck_project_proposal_space(
                call,
                handle,
                parsed
                    .has_version_token()
                    .then_some(notarium_core::classes::DocClass::AgentMemory),
            )
            .await?;
            record_non_primary(
                touched_foreign,
                &precheck_scope.scope().space_id,
                super::ForeignSpaceWitnessKind::Projects,
            );
            let target = parsed
                .resolve_target(call, ToolName::RememberAboutProject)
                .await
                .map_err(|err| call.collapse_hidden(err))?;
            let MemoryTarget::Project { folder } = &target else {
                return Err(invalid(ValidationReason::InvalidQuery));
            };
            let scope =
                super::memory::admit_project_boundary(call, folder, parsed.has_version_token())
                    .await
                    .map_err(|err| call.collapse_hidden(err))?;
            let owner_scope = planning.space(scope.scope().clone())?;
            let _ = corpus::authorize_folder_direct_write(
                planning,
                &owner_scope,
                folder,
                Some(folder.folder_id.clone()),
                notarium_core::classes::DocClass::AgentMemory,
            )
            .await?;
            Ok(())
        }
        _ => Err(invalid(ValidationReason::InvalidQuery)),
    }
}

pub(super) async fn prepare(
    call: &mut ToolCallContext<'_>,
    binding: &PersonalToolInvocation,
    call_id: &CommandKey,
    args: Value,
    prebound_exceeded: bool,
) -> Result<Draft, PortError> {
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
    // authority. If an existing consented foreign target fails admission,
    // emit a single Space-level error witness and external-read taint.
    let mut touched_foreign: Option<(SpaceId, super::ForeignSpaceWitnessKind)> = None;
    let checkpoint = call.egress_checkpoint();
    if let Err(error) = Box::pin(admit_proposal_targets(
        call,
        &planning,
        &args,
        &mut touched_foreign,
    ))
    .await
    {
        call.rollback_egress(checkpoint);
        if notarium_core::auth::PendingTaint::commits_on_error(&error)
            && let Some((ref space_id, kind)) = touched_foreign
        {
            let effective_kind =
                if matches!(error, PortError::Domain(DomainError::AbilityWriteForbidden)) {
                    kind.max(super::ForeignSpaceWitnessKind::Skill)
                } else {
                    kind
                };
            call.witness_foreign_space_error(space_id, effective_kind)?;
        }
        return Err(error);
    }
    // Stage external-read taint only when a foreign Space was targeted/observed
    // so `ToolRegistry::call` commits it on `Ok` or `commits_on_error` domain
    // failures while rolling back cleanly on transient errors, without
    // fabricating `TAINT_EXTERNAL_SPACE` on secret-only runs.
    if let Some((ref space_id, _)) = touched_foreign
        && !call.auth.is_instance_space(space_id)
    {
        call.auth.taint().mark_external_read();
    }
    let plan_checkpoint = call.egress_checkpoint();
    let mut plan_completed = false;
    let mut extra_foreign_spaces: std::collections::BTreeMap<
        SpaceId,
        super::ForeignSpaceWitnessKind,
    > = std::collections::BTreeMap::new();
    let draft_res: Result<Draft, PortError> = async {
        let action = match call.tool {
            ToolName::Link | ToolName::LinkMany => {
                let (links, observed_spaces) =
                    Box::pin(organize::plan_links(&planning, call, call.tool, args)).await?;
                for (space_id, kind) in observed_spaces {
                    extra_foreign_spaces
                        .entry(space_id)
                        .and_modify(|cur| *cur = (*cur).max(kind))
                        .or_insert(kind);
                }
                ProposedAction::Links(links)
            }
            ToolName::RememberAboutUser | ToolName::RememberAboutProject => {
                Box::pin(plan_memory(&planning, call, call.tool, args))
                    .await
                    .map(ProposedAction::Memory)?
            }
            _ => Box::pin(note_tools::plan_proposal(&planning, call, call.tool, args))
                .await
                .map(ProposedAction::Notes)?,
        };
        plan_completed = true;
        for space_id in proposal_target_spaces(&action) {
            if call.auth.pinned_write_space() != Some(&space_id)
                && touched_foreign
                    .as_ref()
                    .is_none_or(|(sp, _)| sp != &space_id)
            {
                extra_foreign_spaces
                    .entry(space_id)
                    .or_insert(super::ForeignSpaceWitnessKind::Metadata);
            }
        }
        let id = proposal_id(&binding.thread, call_id, &action)?;
        let preview = if let ProposedAction::Notes(notes) = &action {
            Box::pin(note_tools::preview_proposal(call, notes)).await?
        } else {
            None
        };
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
    }
    .await;
    match draft_res {
        Ok(draft) => Ok(draft),
        Err(error) => {
            // Preserve `EditNote` body witnesses (e.g. failed `findReplace` /
            // `replaceSection` after `corpus::note_document` read body text) and
            // all post-plan witnesses (`plan_completed`, e.g. `BudgetExceeded` or
            // `preview_proposal` failures after planning probed link targets or
            // `versionToken`-matched memory notes). If `LinkMany` failed inside
            // `organize::plan_links` (`!plan_completed`), `plan_links` already
            // rolled back partial `Ready` witnesses and emitted Space-level error
            // witnesses. Deduplicate Space-level error witnesses per Space using
            // monotonic kind promotion (`Metadata < Projects < Skill`).
            if notarium_core::auth::PendingTaint::commits_on_error(&error) {
                let observed_skill_spaces =
                    call.observed_non_primary_skill_spaces_since(&plan_checkpoint);
                let keep_plan_egress = call.tool == ToolName::EditNote
                    || plan_completed
                    || (call.tool == ToolName::LinkMany && !plan_completed);
                if !keep_plan_egress {
                    call.rollback_egress(plan_checkpoint);
                }
                let mut merged_foreign = extra_foreign_spaces;
                if let Some((space_id, kind)) = touched_foreign {
                    let effective_kind =
                        if matches!(error, PortError::Domain(DomainError::AbilityWriteForbidden)) {
                            kind.max(super::ForeignSpaceWitnessKind::Skill)
                        } else {
                            kind
                        };
                    merged_foreign
                        .entry(space_id)
                        .and_modify(|cur| *cur = (*cur).max(effective_kind))
                        .or_insert(effective_kind);
                }
                for skill_space in observed_skill_spaces {
                    merged_foreign
                        .entry(skill_space)
                        .and_modify(|cur| *cur = (*cur).max(super::ForeignSpaceWitnessKind::Skill))
                        .or_insert(super::ForeignSpaceWitnessKind::Skill);
                }
                for (space_id, kind) in &merged_foreign {
                    call.witness_foreign_space_error(space_id, *kind)?;
                }
            } else {
                call.rollback_egress(plan_checkpoint);
            }
            Err(error)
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
            || (is_memory
                && !grant
                    .write_classes
                    .contains(&notarium_core::classes::DocClass::AgentMemory))
        {
            return Err(DomainError::SpaceReadOnly.into());
        }
    }
    Ok(())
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
    let step_auth = owner.auth.clone();
    let step_budget = owner.budget();
    let deadline = owner.deadline;
    let authority = |scope: &HistoryScope, label: &'static str, ordinal: u16| {
        let identity = step_identity(&step_auth, scope, label, ordinal, request.proposal);
        let current_budget = CallBudget {
            remaining: deadline.saturating_duration_since(tokio::time::Instant::now()),
            ..step_budget.clone()
        };
        let ctx = SpaceContext::new(step_auth.clone(), scope.clone(), current_budget)?
            .with_confirmed_chat_step(source.witness().clone(), &identity)?;
        Ok((ctx, identity))
    };
    let outcome = match envelope.action {
        ProposedAction::Notes(notes) => {
            note_tools::apply_proposal(&mut owner, notes, &authority).await
        }
        ProposedAction::Links(links) => {
            organize::apply_links(&owner, tool, &links, source.witness(), |ordinal, scope| {
                Ok(step_identity(
                    &step_auth,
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
    let committed = owner.has_committed();
    let map_release_error = |error: PortError| match error {
        PortError::Domain(
            DomainError::AuthenticationFailed
            | DomainError::AccessDenied
            | DomainError::ResourceNotFound
            | DomainError::SpaceReadOnly
            | DomainError::AbilityWriteForbidden,
        ) => error,
        other => note_tools::batch_operational_error(tool.name(), other, committed),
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
            let mapped = note_tools::batch_operational_error(tool.name(), error, committed);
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
    let (_, envelope, mut owner) = resolve_for_human(registry, account, &request).await?;
    let target_spaces = proposal_target_spaces(&envelope.action);
    let is_memory = matches!(envelope.action, ProposedAction::Memory(_));

    let preview_result: Result<ProposedDiffPreview, PortError> = async {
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
                preview.change = Some(note_tools::describe_proposal(&mut owner, notes).await?);
                if let Some(rendered) = note_tools::preview_proposal(&mut owner, notes).await? {
                    preview.unified_preview = Some(rendered.diff);
                    preview.unified_preview_truncated = Some(rendered.truncated);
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
    }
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
#[serde(tag = "kind", content = "action", rename_all = "snake_case")]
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
    summary: Option<String>,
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

pub(super) enum ProposalDecision {
    Direct,
    Proposal { prebound_exceeded: bool },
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
        return Ok(ProposalDecision::Proposal { prebound_exceeded });
    }
    let pin = call
        .auth
        .pinned_write_space()
        .ok_or_else(|| invalid(ValidationReason::InvalidAuthority))?;
    let external = |space: &SpaceId| pin != space;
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
            match corpus::locate_note_preflight(call, &note).await {
                Ok((scope, _)) => external(&scope.scope().space_id),
                Err(error) if matches!(error, PortError::Domain(DomainError::ResourceNotFound)) => {
                    let replayed_primary = if call.tool == ToolName::Link {
                        organize::has_journaled_direct_link_for_space(call, pin, &note).await?
                    } else {
                        note_tools::has_journaled_direct_note_for_space(call, pin, &note).await?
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
            for item in items {
                if !organize::is_valid_link_item(item) {
                    continue;
                }
                let Ok(note) = reference(item, "from") else {
                    continue;
                };
                match corpus::locate_note_preflight(call, &note).await {
                    Ok((scope, located)) if external(&scope.scope().space_id) => {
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
                                    return Ok(ProposalDecision::Proposal { prebound_exceeded });
                                }
                            }
                            Err(error) if corpus::hidden(&error) => (),
                            Err(error) => return Err(error),
                        }
                    }
                    Ok(_) => (),
                    Err(error) if corpus::hidden(&error) => (),
                    Err(error) => return Err(error),
                }
            }
            false
        }
        _ => false,
    };
    if result || call.auth.taint().is_tainted() {
        Ok(ProposalDecision::Proposal { prebound_exceeded })
    } else {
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
    let scope = call.space(binding.source.clone())?;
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
) -> Result<PreparedMemory, PortError> {
    let args = MemoryArgs::parse(args)?;
    let target = args.resolve_target(owner, tool).await?;
    let input = args.into_input(target);
    let pre_admitted_project_scope = match &input.target {
        MemoryTarget::Project { folder } => {
            let scope = super::memory::admit_project_boundary(
                provider,
                folder,
                input.version_token.is_some(),
            )
            .await
            .map_err(|err| provider.collapse_hidden(err))?;
            Some(scope)
        }
        MemoryTarget::User { .. } => None,
    };
    let current = input
        .inspect(owner.registry.control.as_ref(), owner.account())
        .await?;
    let (provider_scope, witness_folder) = match pre_admitted_project_scope {
        Some(scope) => {
            scope
                .scope()
                .check(&current.scope)
                .map_err(|e| provider.collapse_hidden(e.into()))?;
            let folder_ref = match &input.target {
                MemoryTarget::Project { folder } => folder.clone(),
                MemoryTarget::User { .. } => notarium_core::model::FolderRef {
                    space_id: current.scope.space_id.clone(),
                    folder_id: current.parent.clone(),
                },
            };
            (scope, folder_ref)
        }
        None => {
            if provider
                .auth
                .spaces()
                .get(&current.scope.space_id)
                .is_some_and(|grant| grant.project_root.is_some())
            {
                return Err(DomainError::ResourceNotFound.into());
            }
            let scope = provider
                .space(current.scope.clone())
                .map_err(|err| provider.collapse_hidden(err))?;
            let folder_ref = notarium_core::model::FolderRef {
                space_id: current.scope.space_id.clone(),
                folder_id: current.parent.clone(),
            };
            let required_class = input
                .version_token
                .is_some()
                .then_some(notarium_core::classes::DocClass::AgentMemory);
            corpus::admit_folder_boundary(provider, &scope, &folder_ref, &[], required_class)
                .await
                .map_err(|err| provider.collapse_hidden(err))?;
            (scope, folder_ref)
        }
    };
    if let Some(expected) = &input.version_token
        && current.revision.as_ref() != Some(expected)
    {
        return Err(memory_conflict(current.revision));
    }
    corpus::record_folder_origin(provider, &provider_scope, &witness_folder)
        .await
        .map_err(|err| provider.collapse_hidden(err))?;
    if input.version_token.is_some() && current.revision.is_some() {
        corpus::record_note_origin_by_id(provider, &provider_scope, &current.resolved.note.note_id)
            .await
            .map_err(|err| provider.collapse_hidden(err))?;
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
    let scope = owner.fence_confirmed_effect(scope).await?;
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
    let committed = owner.registry.engine.append_memory(scope, mutation).await?;
    owner.mark_committed();
    const LABEL: &str = "notarium.mcp.confirmed-memory-receipt.v1";
    plan.scope
        .check(committed.receipt.scope())
        .map_err(|error| super::note_tools::post_commit_error(LABEL, error.into()))?;
    if committed.value.revision.note != plan.note {
        return Err(super::note_tools::post_commit_error(
            LABEL,
            invalid(ValidationReason::SourceMismatch),
        ));
    }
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
