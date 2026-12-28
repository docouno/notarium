use notarium_core::{
    DomainError,
    classes::{ClassEgressFence, DocClass},
    error::{PortError, ValidationReason},
    ids::{FolderId, NoteId, RevisionId},
    model::{HistoryScope, NoteRef},
    ports::{
        AccountContext, AppendMemory, Committed, ControlPort, GetNote, MemoryAppendResult,
        MemoryTarget, MemoryTargetSnapshot, MemoryWriteMode, Mutation, Preconditions,
        ResolvedMemoryTarget, SpaceContext,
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

enum ObservedMemoryScope {
    SpaceOnly(HistoryScope),
    Target(HistoryScope, Option<FolderId>),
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
        observed_scope: Option<&mut Option<ObservedMemoryScope>>,
        static_space_readonly: &mut bool,
    ) -> Result<MemoryTargetSnapshot, PortError> {
        let read = self.has_version_token().then_some(DocClass::AgentMemory);
        let boundary_scope = match target {
            MemoryTarget::Project { folder } => {
                let scope = expected.ok_or_else(|| invalid(ValidationReason::InvalidState))?;
                let confined = call.confined_space(scope.clone()).await?;
                *static_space_readonly = true;
                confined.auth().authorize_memory_write_static(
                    &confined.scope().space_id,
                    self.has_version_token(),
                )?;
                *static_space_readonly = false;
                if call.is_in_app() {
                    // The catalog checks that this exact folder is a live
                    // project as part of the authorized slot lookup.
                    corpus::admit_folder_boundary(
                        call,
                        &confined,
                        folder,
                        Some(&folder.folder_id),
                        read,
                    )
                    .await?;
                }
                Some(confined)
            }
            MemoryTarget::User { .. } if call.is_in_app() => Some(
                admit_user_boundary(
                    call,
                    self.has_version_token(),
                    UserMemoryAccess::Direct(static_space_readonly),
                )
                .await?,
            ),
            MemoryTarget::User { .. } => None,
        };
        if let (Some(slot), Some(scope)) = (observed_scope, &boundary_scope) {
            *slot = Some(ObservedMemoryScope::Target(
                scope.scope().clone(),
                match target {
                    MemoryTarget::Project { folder } => Some(folder.folder_id.clone()),
                    MemoryTarget::User { .. } => None,
                },
            ));
        }
        let snapshot = match call
            .registry
            .control
            .inspect_memory_target(call.account(), target.clone(), self.category.clone())
            .await
        {
            Ok(snapshot) => snapshot,
            Err(error) => {
                if call.is_in_app() {
                    if matches!(error, PortError::Domain(DomainError::SpaceReadOnly))
                        && let Some(scope) = &boundary_scope
                    {
                        witness_memory_readonly(
                            call,
                            scope,
                            scope,
                            target,
                            self.has_version_token(),
                        )
                        .await?;
                        return Err(error);
                    }
                    if corpus::provider_hidden(&error) {
                        return Err(DomainError::ResourceNotFound.into());
                    }
                }
                return Err(error);
            }
        };
        if let Some(history) = expected.or_else(|| boundary_scope.as_ref().map(|s| s.scope())) {
            history.check(&snapshot.scope)?;
        }
        call.check_personal_source(&snapshot.scope)?;
        if call.is_in_app() && matches!(target, MemoryTarget::User { .. }) {
            corpus::admit_space_root_boundary(
                call,
                &call.confined_space(snapshot.scope.clone()).await?,
                read,
            )
            .await?;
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

pub(super) async fn witness_memory_revision(
    call: &ToolCallContext<'_>,
    scope: &SpaceContext,
    target: &MemoryTarget,
    note: &NoteId,
) -> Result<(), PortError> {
    let read = Some(DocClass::AgentMemory);
    match target {
        MemoryTarget::Project { folder } => {
            corpus::admit_folder_boundary(call, scope, folder, Some(&folder.folder_id), read).await
        }
        MemoryTarget::User { .. } => corpus::admit_space_root_boundary(call, scope, read).await,
    }
    .map_err(|err| call.collapse_hidden(err))?;
    let live_project = corpus::record_note_origin_scope_by_id(call, scope, note)
        .await
        .map_err(|err| call.collapse_hidden(err))?
        .and_then(|(project, _)| project);
    let expected_project = match target {
        MemoryTarget::Project { folder } => Some(&folder.folder_id),
        MemoryTarget::User { .. } => None,
    };
    if call.is_in_app() && live_project.as_ref() != expected_project {
        corpus::witness_folder_project_change(call, scope)
            .map_err(|err| call.collapse_hidden(err))?;
    }
    Ok(())
}

async fn admit_memory_target_boundary(
    witness_call: &ToolCallContext<'_>,
    witness_scope: &SpaceContext,
    target: &MemoryTarget,
    required_read: Option<DocClass>,
) -> Result<SpaceContext, PortError> {
    let space_id = &witness_scope.scope().space_id;
    witness_call.invalidate_provider_selection(space_id);
    let fresh_scope = witness_call
        .confine_scope(witness_scope.clone())
        .await
        .map_err(|err| witness_call.collapse_hidden(err))?;
    match target {
        MemoryTarget::Project { folder } => {
            corpus::admit_folder_boundary(
                witness_call,
                &fresh_scope,
                folder,
                Some(&folder.folder_id),
                required_read,
            )
            .await
            .map_err(|err| witness_call.collapse_hidden(err))?;
        }
        MemoryTarget::User { .. } => {
            // `MemoryTarget::User` is a Space-wide service even when the Space root
            // is a root project. Re-check live Space-wide provider consent so
            // narrowing to `project_only = Some(root)` cannot bypass `admit_provider_egress`.
            corpus::admit_space_root_boundary(witness_call, &fresh_scope, required_read)
                .await
                .map_err(|err| witness_call.collapse_hidden(err))?;
        }
    }
    Ok(fresh_scope)
}

async fn record_memory_target_origin(
    witness_call: &ToolCallContext<'_>,
    fresh_scope: &SpaceContext,
    target: &MemoryTarget,
) -> Result<(), PortError> {
    match target {
        MemoryTarget::Project { folder } => {
            if let Some(origin) =
                corpus::record_folder_origin_info(witness_call, fresh_scope, folder)
                    .await
                    .map_err(|err| witness_call.collapse_hidden(err))?
                && origin.project.as_ref() != Some(&folder.folder_id)
            {
                corpus::witness_folder_project_change(witness_call, fresh_scope)
                    .map_err(|err| witness_call.collapse_hidden(err))?;
            }
        }
        MemoryTarget::User { .. } => {
            corpus::record_nearest_live_folder_origin(witness_call, fresh_scope, None, "").await?;
            witness_call.record_space_metadata_witness(&fresh_scope.scope().space_id)?;
        }
    }
    Ok(())
}

async fn witness_memory_target_origin(
    witness_call: &ToolCallContext<'_>,
    witness_scope: &SpaceContext,
    target: &MemoryTarget,
    required_read: Option<DocClass>,
) -> Result<(), PortError> {
    let fresh_scope =
        admit_memory_target_boundary(witness_call, witness_scope, target, required_read).await?;
    record_memory_target_origin(witness_call, &fresh_scope, target).await
}

pub(super) async fn witness_memory_readonly(
    witness_call: &ToolCallContext<'_>,
    witness_scope: &SpaceContext,
    write_scope: &SpaceContext,
    target: &MemoryTarget,
    conditional: bool,
) -> Result<(), PortError> {
    if !witness_call.is_in_app() {
        return Ok(());
    }
    let cp = witness_call.egress_checkpoint();
    let required_read = conditional.then_some(DocClass::AgentMemory);
    let outcome: Result<(), PortError> = async {
        let fresh_scope =
            admit_memory_target_boundary(witness_call, witness_scope, target, required_read)
                .await?;
        let space = witness_call
            .registry
            .catalog
            .space(witness_call.budget(), fresh_scope.scope().space_id.clone())
            .await
            .map_err(|err| witness_call.collapse_hidden(err))?;
        let can_write_memory_space = write_scope
            .auth()
            .authorize_space_write(&space.space)
            .is_ok()
            && write_scope
                .auth()
                .spaces()
                .get(&space.space.id)
                .is_some_and(|grant| grant.write_classes.contains(&DocClass::AgentMemory));
        if can_write_memory_space {
            record_memory_target_origin(witness_call, &fresh_scope, target).await?;
        }
        let post_scope =
            admit_memory_target_boundary(witness_call, &fresh_scope, target, required_read).await?;
        if !crate::mcp::egress_allowed_under_scope(
            &post_scope,
            &witness_call.egress_delta_since(&cp),
        ) {
            return Err(DomainError::ResourceNotFound.into());
        }
        Ok(())
    }
    .await;
    if outcome.is_err() && !witness_call.has_real_commit() {
        witness_call.rollback_egress(cp);
    }
    outcome
}

pub(super) enum UserMemoryAccess<'a> {
    Direct(&'a mut bool),
    Proposal,
}

pub(super) async fn admit_user_boundary(
    call: &ToolCallContext<'_>,
    has_version_token: bool,
    access: UserMemoryAccess<'_>,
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
    // Proposals check write authority on the detached human account.
    if let UserMemoryAccess::Direct(static_space_readonly) = access {
        *static_space_readonly = true;
        scope
            .auth()
            .authorize_memory_write_static(&scope.scope().space_id, has_version_token)?;
        *static_space_readonly = false;
    }
    corpus::admit_space_root_boundary(
        call,
        &scope,
        has_version_token.then_some(DocClass::AgentMemory),
    )
    .await?;
    Ok(scope)
}

async fn confine_memory_error_scope(
    call: &ToolCallContext<'_>,
    provider_scope: &SpaceContext,
    target: &MemoryTarget,
    conditional: bool,
) -> Result<SpaceContext, PortError> {
    let scope = call
        .confine_post_write_scope(provider_scope.clone())
        .await
        .map_err(|err| call.collapse_hidden(err))?;
    let space_id = &scope.scope().space_id;
    let target_allowed = match target {
        MemoryTarget::User { .. } => scope.auth().can_access_space_wide(space_id),
        MemoryTarget::Project { folder } => {
            scope.auth().can_access_project(space_id, &folder.folder_id)
        }
    };
    let class_allowed = !conditional
        || scope
            .auth()
            .spaces()
            .get(space_id)
            .is_some_and(|grant| grant.read_classes.contains(&DocClass::AgentMemory));
    if !target_allowed || !class_allowed {
        return Err(DomainError::ResourceNotFound.into());
    }
    Ok(scope)
}

pub(super) async fn handle(
    call: &mut ToolCallContext<'_>,
    name: ToolName,
    args: Value,
) -> Result<Value, PortError> {
    let pre_commit = call.egress_checkpoint();
    let args = MemoryArgs::parse(args)?;
    // Keep the authorized resolution only for a newly journaled route. A
    // concurrent winner or retry must recheck the saved target by identity.
    let mut resolved = None;
    let conditional = args.has_version_token();
    let mut observed_scope: Option<ObservedMemoryScope> = None;
    let mut static_space_readonly = false;
    let observed_slot = &mut observed_scope;
    let static_ro_slot = &mut static_space_readonly;
    let (route, replayed): (MemoryRoute, bool) = match call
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
                    *observed_slot = Some(ObservedMemoryScope::SpaceOnly(scope.scope().clone()));
                    let project = session::resolve_project_in(call, &scope, project_slug).await?;
                    let scope = call.confine_scope(scope).await?;
                    *observed_slot = Some(ObservedMemoryScope::Target(
                        scope.scope().clone(),
                        Some(project.folder.folder_id.clone()),
                    ));
                    (
                        MemoryTarget::Project {
                            folder: project.folder,
                        },
                        Some(scope.scope().clone()),
                    )
                }
                _ => return Err(invalid(ValidationReason::InvalidQuery)),
            };
            let snapshot = args
                .inspect_direct(
                    call,
                    &target,
                    history.as_ref(),
                    Some(observed_slot),
                    static_ro_slot,
                )
                .await?;
            *observed_slot = Some(ObservedMemoryScope::Target(
                snapshot.scope.clone(),
                match &target {
                    MemoryTarget::Project { folder } => Some(folder.folder_id.clone()),
                    MemoryTarget::User { .. } => None,
                },
            ));
            resolved = Some(snapshot.resolved);
            Ok(MemoryRoute {
                scope: snapshot.scope,
                target,
            })
        })
        .await
    {
        Ok(ok) => ok,
        Err(err) => {
            let required = observed_scope.as_ref().map(|obs| match obs {
                ObservedMemoryScope::SpaceOnly(history) => (history, None, None),
                ObservedMemoryScope::Target(history, project) => {
                    let req_proj = super::RequiredProjectScope::from_option(project.as_ref());
                    if static_space_readonly
                        && matches!(err, PortError::Domain(DomainError::SpaceReadOnly))
                    {
                        (history, None, None)
                    } else {
                        (
                            history,
                            conditional.then_some(DocClass::AgentMemory),
                            Some(req_proj),
                        )
                    }
                }
            });
            return Err(call
                .settle_pre_commit_error_delta(pre_commit, required, err)
                .await);
        }
    };
    if replayed {
        let replayed_project = match (name, &route.target) {
            (ToolName::RememberAboutUser, MemoryTarget::User { owner }) => {
                let valid = args
                    .user_target(call)
                    .ok()
                    .is_some_and(|expected| expected == route.target)
                    && owner == call.auth.principal();
                if !valid {
                    return Err(call
                        .settle_pre_commit_error_delta(
                            pre_commit,
                            None,
                            invalid(ValidationReason::InvalidState),
                        )
                        .await);
                }
                None
            }
            (ToolName::RememberAboutProject, MemoryTarget::Project { folder }) => {
                let Some(handle) = args.project.as_deref() else {
                    return Err(call
                        .settle_pre_commit_error_delta(
                            pre_commit,
                            None,
                            invalid(ValidationReason::InvalidState),
                        )
                        .await);
                };
                let Ok((space_slug, project_slug)) = session::project_handle(handle) else {
                    return Err(call
                        .settle_pre_commit_error_delta(
                            pre_commit,
                            None,
                            invalid(ValidationReason::InvalidState),
                        )
                        .await);
                };
                if folder.space_id != route.scope.space_id {
                    return Err(call
                        .settle_pre_commit_error_delta(
                            pre_commit,
                            None,
                            invalid(ValidationReason::InvalidState),
                        )
                        .await);
                }
                Some((space_slug, project_slug, folder.clone()))
            }
            _ => {
                return Err(call
                    .settle_pre_commit_error_delta(
                        pre_commit,
                        None,
                        invalid(ValidationReason::InvalidState),
                    )
                    .await);
            }
        };
        if !call.auth.spaces().contains_key(&route.scope.space_id) {
            return Err(call
                .settle_pre_commit_error_delta(
                    pre_commit,
                    None,
                    DomainError::ResourceNotFound.into(),
                )
                .await);
        }
        if let Some((space_slug, project_slug, folder)) = replayed_project {
            if let Some(pin) = call.auth.pinned_write_space()
                && pin != &route.scope.space_id
            {
                return Err(call
                    .settle_pre_commit_error_delta(
                        pre_commit,
                        None,
                        invalid(ValidationReason::InvalidState),
                    )
                    .await);
            }
            if let Err(err) = call
                .auth
                .authorize_memory_write_static(&route.scope.space_id, conditional)
            {
                let scope_check = if matches!(err, DomainError::SpaceReadOnly) {
                    (&route.scope, None, None)
                } else {
                    (
                        &route.scope,
                        conditional.then_some(DocClass::AgentMemory),
                        Some(super::RequiredProjectScope::Project(&folder.folder_id)),
                    )
                };
                return Err(call
                    .settle_pre_commit_error_delta(pre_commit, Some(scope_check), err.into())
                    .await);
            }
            let required_project_scope = (
                &route.scope,
                conditional.then_some(DocClass::AgentMemory),
                Some(super::RequiredProjectScope::Project(&folder.folder_id)),
            );
            // Verify that the journaled `(HistoryScope, FolderRef)` still binds
            // to the caller's requested `(space_slug, project_slug)` before
            // inspecting or writing so a corrupted journal entry cannot redirect
            // an uncommitted write into another accessible project.
            if call.auth.pinned_write_space().is_none() {
                let live_space = match call
                    .registry
                    .catalog
                    .space(call.budget(), route.scope.space_id.clone())
                    .await
                {
                    Ok(space) => space,
                    Err(err) => {
                        return Err(call
                            .settle_pre_commit_error_delta(
                                pre_commit,
                                Some(required_project_scope),
                                err,
                            )
                            .await);
                    }
                };
                if live_space.space.kind == notarium_core::auth::SpaceKind::Instance {
                    return Err(call
                        .settle_pre_commit_error_delta(
                            pre_commit,
                            None,
                            DomainError::ResourceNotFound.into(),
                        )
                        .await);
                }
                if let Err(err) = route.scope.check(&live_space.history) {
                    return Err(call
                        .settle_pre_commit_error_delta(
                            pre_commit,
                            Some(required_project_scope),
                            err.into(),
                        )
                        .await);
                }
                if notarium_syntax::unicode::lookup_key(&live_space.slug)
                    != notarium_syntax::unicode::lookup_key(space_slug)
                {
                    return Err(call
                        .settle_pre_commit_error_delta(
                            pre_commit,
                            None,
                            invalid(ValidationReason::InvalidState),
                        )
                        .await);
                }
            }
            let confined_check = match call.confined_space(route.scope.clone()).await {
                Ok(scope) => scope,
                Err(err) => {
                    return Err(call
                        .settle_pre_commit_error_delta(
                            pre_commit,
                            Some(required_project_scope),
                            err,
                        )
                        .await);
                }
            };
            let live_project = match project_slug {
                Some(slug) => {
                    call.registry
                        .catalog
                        .project_by_slug(confined_check.with_preflight_taint(), slug.to_owned())
                        .await
                }
                None => {
                    call.registry
                        .catalog
                        .root_project(confined_check.with_preflight_taint())
                        .await
                }
            };
            match live_project {
                Ok(project) if project.folder == folder => {}
                Ok(_) => {
                    return Err(call
                        .settle_pre_commit_error_delta(
                            pre_commit,
                            None,
                            invalid(ValidationReason::InvalidState),
                        )
                        .await);
                }
                Err(err) => {
                    return Err(call
                        .settle_pre_commit_error_delta(
                            pre_commit,
                            Some(required_project_scope),
                            err,
                        )
                        .await);
                }
            }
        }
    }
    let required_project = match &route.target {
        MemoryTarget::User { .. } => super::RequiredProjectScope::SpaceWide,
        MemoryTarget::Project { folder } => super::RequiredProjectScope::Project(&folder.folder_id),
    };
    let required_scope = (
        &route.scope,
        conditional.then_some(DocClass::AgentMemory),
        Some(required_project),
    );
    let resolved = if replayed {
        let mut replay_static_ro = false;
        match args
            .inspect_direct(
                call,
                &route.target,
                Some(&route.scope),
                None,
                &mut replay_static_ro,
            )
            .await
        {
            Ok(snapshot) => snapshot.resolved,
            Err(err) => {
                let scope_check = if replay_static_ro
                    && matches!(err, PortError::Domain(DomainError::SpaceReadOnly))
                {
                    (&route.scope, None, None)
                } else {
                    required_scope
                };
                return Err(call
                    .settle_pre_commit_error_delta(pre_commit, Some(scope_check), err)
                    .await);
            }
        }
    } else {
        resolved.ok_or_else(|| invalid(ValidationReason::InvalidState))?
    };
    let scope = match call.confined_space(route.scope.clone()).await {
        Ok(scope) => scope,
        Err(err) => {
            return Err(call
                .settle_pre_commit_error_delta(pre_commit, Some(required_scope), err)
                .await);
        }
    };
    let category = resolved.category.clone();
    let note = resolved.note.clone();
    let identity = call.command_identity(&route.scope, "append_memory", 0);
    let mutation = match args.into_input(route.target.clone()).into_mutation(
        resolved,
        identity,
        MemoryWriteMode::CreateIfMissing,
    ) {
        Ok(mutation) => mutation,
        Err(err) => {
            return Err(call
                .settle_pre_commit_error_delta(pre_commit, Some(required_scope), err)
                .await);
        }
    };
    let writer = call
        .settled_corpus_writer(
            scope,
            pre_commit.clone(),
            conditional.then_some(DocClass::AgentMemory),
            Some(required_project),
        )
        .await?;
    let post_scope = call
        .is_in_app()
        .then(|| call.post_write_scope(&writer))
        .transpose()?;
    let committed = match call.registry.engine.append_memory(writer, mutation).await {
        Ok(committed) => committed,
        Err(error) => {
            if call.is_in_app() && corpus::provider_hidden(&error) {
                let collapsed = call.collapse_hidden(error);
                if !call.has_real_commit() {
                    call.rollback_egress(pre_commit);
                }
                return Err(collapsed);
            }
            if !notarium_core::auth::PendingTaint::commits_on_error(&error) {
                if !call.has_real_commit() {
                    call.rollback_egress(pre_commit);
                }
                return Err(error);
            }
            if let Some(provider_scope) = post_scope {
                let witness_result: Result<(), PortError> = async {
                    if !call.has_real_commit() {
                        call.rollback_egress(pre_commit.clone());
                    }
                    match &error {
                        PortError::Domain(DomainError::RevisionConflict { .. }) => {
                            let scope = confine_memory_error_scope(
                                call,
                                &provider_scope,
                                &route.target,
                                conditional,
                            )
                            .await?;
                            witness_memory_revision(call, &scope, &route.target, &note.note_id)
                                .await?;
                        }
                        PortError::Domain(DomainError::SpaceReadOnly) => {
                            let scope = confine_memory_error_scope(
                                call,
                                &provider_scope,
                                &route.target,
                                conditional,
                            )
                            .await?;
                            witness_memory_readonly(
                                call,
                                &scope,
                                &scope,
                                &route.target,
                                conditional,
                            )
                            .await?;
                        }
                        PortError::Domain(
                            DomainError::PathConflict { .. } | DomainError::ValidationFailed { .. },
                        ) if notarium_core::auth::PendingTaint::commits_on_error(&error) => {
                            let scope = confine_memory_error_scope(
                                call,
                                &provider_scope,
                                &route.target,
                                conditional,
                            )
                            .await?;
                            witness_memory_target_origin(
                                call,
                                &scope,
                                &route.target,
                                conditional.then_some(DocClass::AgentMemory),
                            )
                            .await?;
                            if conditional {
                                witness_memory_revision(call, &scope, &route.target, &note.note_id)
                                    .await?;
                            }
                        }
                        _ => {}
                    }
                    if notarium_core::auth::PendingTaint::commits_on_error(&error) {
                        let post_scope = confine_memory_error_scope(
                            call,
                            &provider_scope,
                            &route.target,
                            conditional,
                        )
                        .await?;
                        if !crate::mcp::egress_allowed_under_scope(
                            &post_scope,
                            &call.egress_delta_since(&pre_commit),
                        ) {
                            return Err(DomainError::ResourceNotFound.into());
                        }
                    }
                    Ok(())
                }
                .await;
                if let Err(err) = witness_result {
                    if !call.has_real_commit() {
                        call.rollback_egress(pre_commit);
                    }
                    return Err(call.collapse_hidden(err));
                }
            }
            return Err(error);
        }
    };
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
            let mapped = note_tools::finish_commit_receipt_error(
                LABEL,
                committed.replayed,
                call.collapse_hidden(error),
            );
            if !call.has_real_commit() {
                call.rollback_egress(pre_commit.clone());
            }
            mapped
        };
        let confined = call
            .confine_post_write_scope(provider_scope.clone())
            .await
            .map_err(receipt_error)?;
        let receipt_check =
            admit_receipt_metadata(call, &confined, &route.target, &note, &committed).await;
        if let Err(error) = receipt_check {
            if !conditional && corpus::hidden(&error) {
                witness_memory_target_origin(call, &confined, &route.target, None)
                    .await
                    .map_err(receipt_error)?;
                let post_confined =
                    confine_memory_error_scope(call, &provider_scope, &route.target, false)
                        .await
                        .map_err(receipt_error)?;
                if !crate::mcp::egress_allowed_under_scope(
                    &post_confined,
                    &call.egress_delta_since(&pre_commit),
                ) {
                    return Err(receipt_error(DomainError::ResourceNotFound.into()));
                }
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

async fn admit_receipt_metadata(
    call: &ToolCallContext<'_>,
    confined: &SpaceContext,
    target: &MemoryTarget,
    note: &NoteRef,
    committed: &Committed<MemoryAppendResult>,
) -> Result<(), PortError> {
    let check_selection = |selection: &notarium_core::ports::ProviderSelection| -> bool {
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
    };
    let selection = call
        .provider_selection(confined)
        .await?
        .ok_or(DomainError::AccessDenied)?;
    if !check_selection(&selection) {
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
    if !check_selection(&selection) {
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
