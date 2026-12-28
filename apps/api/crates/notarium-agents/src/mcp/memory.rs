use notarium_core::{
    DomainError,
    classes::{ClassEgressFence, DocClass},
    error::{PortError, ValidationReason},
    ids::RevisionId,
    model::{HistoryScope, NoteRef},
    ports::{
        AccountContext, AppendMemory, ClassEgressScope, Committed, ControlPort, FolderEgressScope,
        GetNote, MemoryAppendResult, MemoryTarget, MemoryTargetSnapshot, MemoryWriteMode, Mutation,
        Preconditions, ResolvedMemoryTarget, SpaceContext,
    },
    receipt::{CausalBasis, CommandIdentity, ReceiptSet},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::{ToolCallContext, ToolName, corpus, decode, invalid, note_tools, session};

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct MemoryArgs {
    project: Option<String>,
    observation: String,
    #[serde(default = "general_category")]
    category: String,
    summary: Option<String>,
    version_token: Option<RevisionId>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct MemoryRoute {
    scope: HistoryScope,
    target: MemoryTarget,
}

pub(super) fn validate_category(category: &str) -> Result<(), PortError> {
    notarium_core::model::validate_memory_category(category)?;
    Ok(())
}

impl MemoryArgs {
    pub(super) fn parse(args: Value) -> Result<Self, PortError> {
        let mut args: Self = decode(args)?;
        args.observation = args.observation.trim().to_owned();
        if args.observation.is_empty() {
            return Err(invalid(ValidationReason::InvalidQuery));
        }
        notarium_syntax::unicode::validate_content(&args.observation)?;
        if let Some(summary) = &args.summary {
            notarium_syntax::unicode::validate_content(summary)?;
        }
        validate_category(&args.category)?;
        Ok(args)
    }

    pub(super) fn category(&self) -> &str {
        &self.category
    }

    pub(super) fn has_version_token(&self) -> bool {
        self.version_token.is_some()
    }

    pub(super) fn serialized_payload_len(&self) -> Result<usize, PortError> {
        serde_json::to_vec(&(&self.category, &self.observation, &self.summary))
            .map(|bytes| bytes.len())
            .map_err(|_| invalid(ValidationReason::InvalidState))
    }

    async fn inspect_direct(
        &self,
        call: &ToolCallContext<'_>,
        target: &MemoryTarget,
        expected: Option<&HistoryScope>,
    ) -> Result<MemoryTargetSnapshot, PortError> {
        let read = self.has_version_token().then_some(DocClass::AgentMemory);
        let boundary_scope = match target {
            MemoryTarget::Project { folder } => {
                let scope = expected.ok_or_else(|| invalid(ValidationReason::InvalidState))?;
                let confined = call.confined_space(scope.clone()).await?;
                confined.auth().authorize_memory_write_static(
                    &confined.scope().space_id,
                    self.has_version_token(),
                )?;
                if call.is_in_app() {
                    corpus::admit_folder_boundary(
                        call,
                        &confined,
                        folder,
                        Some(&folder.folder_id),
                        read,
                    )
                    .await?;
                    call.record_folder_scope(FolderEgressScope {
                        space_id: folder.space_id.clone(),
                        project: Some(folder.folder_id.clone()),
                    })?;
                    if self.has_version_token() {
                        call.record_class_scope(ClassEgressScope {
                            space_id: folder.space_id.clone(),
                            project: Some(folder.folder_id.clone()),
                            class: DocClass::AgentMemory,
                        })?;
                    }
                }
                Some(confined)
            }
            MemoryTarget::User { .. } if call.is_in_app() => Some(
                admit_user_boundary(call, self.has_version_token(), UserMemoryAccess::Direct)
                    .await?,
            ),
            MemoryTarget::User { .. } => None,
        };
        let snapshot = call
            .registry
            .control
            .inspect_memory_target(call.account(), target.clone(), self.category.clone())
            .await
            .map_err(|err| call.collapse_hidden(err))?;
        if let Some(history) = expected.or_else(|| boundary_scope.as_ref().map(|s| s.scope())) {
            history.check(&snapshot.scope)?;
        }
        call.check_personal_source(&snapshot.scope)?;
        if call.is_in_app() && matches!(target, MemoryTarget::User { .. }) {
            let user_scope = call.confined_space(snapshot.scope.clone()).await?;
            corpus::admit_space_root_boundary(call, &user_scope, read).await?;
            call.record_space_metadata(&snapshot.scope.space_id)?;
            if self.has_version_token() {
                call.record_class_scope(ClassEgressScope {
                    space_id: snapshot.scope.space_id.clone(),
                    project: None,
                    class: DocClass::AgentMemory,
                })?;
            }
        }
        Ok(snapshot)
    }

    pub(super) fn user_target(
        &self,
        call: &ToolCallContext<'_>,
    ) -> Result<MemoryTarget, PortError> {
        if self.project.is_some() {
            return Err(invalid(ValidationReason::InvalidQuery));
        }
        Ok(MemoryTarget::User {
            owner: call.auth.principal().clone(),
        })
    }

    pub(super) fn into_input(self, target: MemoryTarget) -> MemoryInput {
        MemoryInput {
            target,
            category: self.category,
            observation: self.observation,
            summary: self.summary,
            version_token: self.version_token,
        }
    }
}

fn general_category() -> String {
    "general".to_owned()
}

pub(super) struct MemoryInput {
    pub target: MemoryTarget,
    pub category: String,
    pub observation: String,
    pub summary: Option<String>,
    pub version_token: Option<RevisionId>,
}

impl MemoryInput {
    pub(super) async fn inspect(
        &self,
        control: &dyn ControlPort,
        account: AccountContext,
    ) -> Result<MemoryTargetSnapshot, PortError> {
        control
            .inspect_memory_target(account, self.target.clone(), self.category.clone())
            .await
    }

    pub(super) fn into_mutation(
        self,
        target: ResolvedMemoryTarget,
        identity: CommandIdentity,
        mode: MemoryWriteMode,
    ) -> Result<Mutation<AppendMemory>, PortError> {
        if target.target != self.target || target.category != self.category {
            return Err(invalid(ValidationReason::ScopeMismatch));
        }
        Ok(Mutation {
            identity,
            preconditions: Preconditions {
                revision: self.version_token,
                ..Preconditions::default()
            },
            input: AppendMemory {
                target,
                text: self.observation,
                summary: self.summary,
                mode,
            },
        })
    }
}

#[derive(Clone, Copy, Eq, PartialEq)]
pub(super) enum UserMemoryAccess {
    Direct,
    Proposal,
}

pub(super) async fn admit_user_boundary(
    call: &ToolCallContext<'_>,
    has_version_token: bool,
    access: UserMemoryAccess,
) -> Result<SpaceContext, PortError> {
    let pin = call
        .auth
        .pinned_write_space()
        .ok_or(DomainError::ResourceNotFound)?;
    if !call.auth.can_access_space_wide(pin) {
        return Err(DomainError::ResourceNotFound.into());
    }
    let space = session::readable_space(call, pin)
        .await
        .map_err(|err| call.collapse_hidden(err))?;
    if space.space.kind != notarium_core::auth::SpaceKind::Personal {
        return Err(DomainError::ResourceNotFound.into());
    }
    let scope = call.confined_space(space.history).await?;
    if !scope.auth().can_access_space_wide(&scope.scope().space_id) {
        return Err(DomainError::ResourceNotFound.into());
    }
    if access == UserMemoryAccess::Direct {
        scope
            .auth()
            .authorize_memory_write_static(&scope.scope().space_id, has_version_token)?;
    }
    corpus::admit_space_root_boundary(
        call,
        &scope,
        has_version_token.then_some(DocClass::AgentMemory),
    )
    .await?;
    call.record_space_metadata(&scope.scope().space_id)?;
    if has_version_token {
        call.record_class_scope(ClassEgressScope {
            space_id: scope.scope().space_id.clone(),
            project: None,
            class: DocClass::AgentMemory,
        })?;
    }
    Ok(scope)
}

pub(super) async fn handle(
    call: &mut ToolCallContext<'_>,
    name: ToolName,
    args: Value,
) -> Result<Value, PortError> {
    let args = MemoryArgs::parse(args)?;
    let mut resolved = None;
    let conditional = args.has_version_token();
    let (route, replayed): (MemoryRoute, bool) = call
        .journal_plan("memory_route", || async {
            let (target, history) = match (name, args.project.as_deref()) {
                (ToolName::RememberAboutUser, _) => (args.user_target(call)?, None),
                (ToolName::RememberAboutProject, Some(handle)) => {
                    let (space_slug, project_slug) = session::project_handle(handle)?;
                    let scope = session::resolve_space_for_direct_write(
                        call,
                        space_slug,
                        session::DirectWriteKind::Memory {
                            conditional: args.has_version_token(),
                        },
                    )
                    .await?;
                    let project = session::resolve_project_in(call, &scope, project_slug).await?;
                    let scope = call.confine_scope(scope).await?;
                    (
                        MemoryTarget::Project {
                            folder: project.folder,
                        },
                        Some(scope.scope().clone()),
                    )
                }
                _ => return Err(invalid(ValidationReason::InvalidQuery)),
            };
            let snapshot = args.inspect_direct(call, &target, history.as_ref()).await?;
            resolved = Some(snapshot.resolved);
            Ok(MemoryRoute {
                scope: snapshot.scope,
                target,
            })
        })
        .await?;
    if replayed {
        let replayed_project = match (name, &route.target) {
            (ToolName::RememberAboutUser, MemoryTarget::User { owner }) => {
                let valid = args
                    .user_target(call)
                    .ok()
                    .is_some_and(|expected| expected == route.target)
                    && owner == call.auth.principal();
                if !valid {
                    return Err(invalid(ValidationReason::InvalidState));
                }
                None
            }
            (ToolName::RememberAboutProject, MemoryTarget::Project { folder }) => {
                let Some(handle) = args.project.as_deref() else {
                    return Err(invalid(ValidationReason::InvalidState));
                };
                if session::project_handle(handle).is_err()
                    || folder.space_id != route.scope.space_id
                {
                    return Err(invalid(ValidationReason::InvalidState));
                }
                Some(folder.clone())
            }
            _ => return Err(invalid(ValidationReason::InvalidState)),
        };
        if !call.auth.spaces().contains_key(&route.scope.space_id) {
            return Err(DomainError::ResourceNotFound.into());
        }
        if replayed_project.is_some() {
            if let Some(pin) = call.auth.pinned_write_space()
                && pin != &route.scope.space_id
            {
                return Err(invalid(ValidationReason::InvalidState));
            }
            call.auth
                .authorize_memory_write_static(&route.scope.space_id, conditional)?;
        }
    }
    let resolved = if replayed {
        args.inspect_direct(call, &route.target, Some(&route.scope))
            .await?
            .resolved
    } else {
        resolved.ok_or_else(|| invalid(ValidationReason::InvalidState))?
    };
    let scope = call.confined_space(route.scope.clone()).await?;
    if call.is_in_app() && !conditional {
        precheck_receipt_memory_class_scope(call, &scope, &route.target).await?;
    }
    let category = resolved.category.clone();
    let note = resolved.note.clone();
    let identity = call.command_identity(&route.scope, "append_memory", 0);
    let mutation = args.into_input(route.target.clone()).into_mutation(
        resolved,
        identity,
        MemoryWriteMode::CreateIfMissing,
    )?;
    let writer = call.corpus_writer(scope).await?;
    let post_scope = call
        .is_in_app()
        .then(|| call.post_write_scope(&writer))
        .transpose()?;
    let committed = call.registry.engine.append_memory(writer, mutation).await?;
    call.mark_write_outcome(committed.replayed);
    const LABEL: &str = "notarium.mcp.memory-receipt.v1";
    note_tools::check_note_receipt(
        LABEL,
        &route.scope,
        &note.note_id,
        committed.receipt.scope(),
        &committed.value.revision.note,
    )?;
    if let Some(provider_scope) = post_scope {
        let receipt_error = |error| {
            note_tools::finish_commit_receipt_error(
                LABEL,
                committed.replayed,
                call.collapse_hidden(error),
            )
        };
        let confined = call
            .confine_post_write_scope(provider_scope)
            .await
            .map_err(receipt_error)?;
        if let Err(error) =
            admit_receipt_metadata(call, &confined, &route.target, &note, &committed).await
        {
            if !conditional && corpus::hidden(&error) {
                return Ok(json!({
                    "outcome": "recorded",
                    "summaryUpdated": committed.value.summary_updated,
                }));
            }
            return Err(receipt_error(error));
        }
    }
    let result = committed.value;
    Ok(json!({
        "noteId": result.revision.note,
        "versionToken": result.revision.revision,
        "category": category,
        "outcome": result.outcome,
        "summaryUpdated": result.summary_updated,
    }))
}

fn selection_admits_memory(
    selection: &notarium_core::ports::ProviderSelection,
    target: &MemoryTarget,
) -> bool {
    let target_allowed = match target {
        MemoryTarget::User { .. } => selection.project_only.is_none(),
        MemoryTarget::Project { folder } => selection
            .project_only
            .as_ref()
            .is_none_or(|project| project == folder),
    };
    target_allowed
        && selection
            .policy
            .allowed_classes
            .contains(&DocClass::AgentMemory)
}

async fn precheck_receipt_memory_class_scope(
    call: &ToolCallContext<'_>,
    scope: &SpaceContext,
    target: &MemoryTarget,
) -> Result<(), PortError> {
    let space_id = &scope.scope().space_id;
    let can_read = scope
        .auth()
        .spaces()
        .get(space_id)
        .is_some_and(|grant| grant.read_classes.contains(&DocClass::AgentMemory));
    if !can_read {
        return Ok(());
    }
    let Some(selection) = call.provider_selection(scope).await? else {
        return Ok(());
    };
    if !selection_admits_memory(&selection, target) {
        return Ok(());
    }
    let project = match target {
        MemoryTarget::User { .. } => None,
        MemoryTarget::Project { folder } => Some(folder.folder_id.clone()),
    };
    call.record_class_scope(ClassEgressScope {
        space_id: space_id.clone(),
        project,
        class: DocClass::AgentMemory,
    })
}

async fn admit_receipt_metadata(
    call: &ToolCallContext<'_>,
    confined: &SpaceContext,
    target: &MemoryTarget,
    note: &NoteRef,
    committed: &Committed<MemoryAppendResult>,
) -> Result<(), PortError> {
    let selection = call
        .provider_selection(confined)
        .await?
        .ok_or(DomainError::AccessDenied)?;
    if !selection_admits_memory(&selection, target) {
        return Err(DomainError::AccessDenied.into());
    }
    let revision = &committed.value.revision.revision;
    let metadata = call
        .registry
        .engine
        .get_note_metadata(
            confined.clone(),
            GetNote {
                note: note.note_id.clone(),
                revision: Some(revision.clone()),
                causal: CausalBasis::Exact(ReceiptSet::new([committed.receipt.clone()])?),
            },
        )
        .await?
        .metadata;
    let confined = call.confine_post_write_scope(confined.clone()).await?;
    let selection = call
        .provider_selection(&confined)
        .await?
        .ok_or(DomainError::AccessDenied)?;
    if !selection_admits_memory(&selection, target) {
        return Err(DomainError::AccessDenied.into());
    }
    if metadata.reference() != note
        || metadata.revision() != revision
        || metadata.class() != DocClass::AgentMemory
    {
        return Err(invalid(ValidationReason::SourceMismatch));
    }
    let matches_target = match target {
        MemoryTarget::User { .. } => metadata.current_project().is_none(),
        MemoryTarget::Project { folder } => metadata.in_project(folder),
    };
    if !matches_target {
        return Err(DomainError::AccessDenied.into());
    }
    let _ =
        ClassEgressFence::provider_note_metadata(&metadata, confined.auth(), &selection.policy)?;
    call.record_note_metadata(&metadata)
}
