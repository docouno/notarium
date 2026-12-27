//! Account addressing and lightweight session bootstrap.
mod address;

use super::{EgressTarget, ToolCallContext, ToolName, ability_tools, corpus, decode, invalid};
use address::visible_projects;
pub(super) use address::{
    DirectWriteKind, admit_in_app_address, project_for_folder, project_for_folder_in,
    project_handle, readable_space, readable_spaces, resolve_project,
    resolve_project_for_direct_write, resolve_project_in, resolve_space,
    resolve_space_for_direct_write, resolve_space_for_project, resolve_space_raw, space,
    space_by_slug, space_history_by_slug,
};

use notarium_core::{
    DomainError,
    auth::{PrincipalKind, SpaceKind, SpaceRole},
    classes::{ClassEgressFence, DocClass},
    error::{PortError, ValidationReason},
    ids::{ControlRevision, EpisodeId},
    model::{FolderRef, NoteRef},
    ports::{
        AbilityRef, AccountMutation, AgentEpisode, BearerScope, CatalogDisclosure,
        ControlPageRequest, EpisodeDiagnostic, EpisodeSelector, EpisodeStartResult,
        ExpectedEpisodeProject, GetNote, MAX_PROJECT_BOOTSTRAP_VALUES, NoteMetadataSnapshot,
        NoteSnapshot, PageLimit, ProjectBootstrapSnapshot, ProviderErrorCode, SpaceContext,
        StartEpisode, format_project_handle,
    },
    receipt::{AwaitWatermarks, CausalBasis},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ReadArgs {
    session: Option<EpisodeId>,
}

#[derive(Clone, Copy, Default, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Format {
    #[default]
    Concise,
    Detailed,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct StartArgs {
    project: Option<String>,
    role: Option<String>,
    #[allow(dead_code)]
    task: Option<String>,
    session: Option<SessionLocator>,
    #[serde(default)]
    response_format: Format,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SessionLocator {
    id: Option<EpisodeId>,
    name: Option<String>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct StartPlan {
    expected: ControlRevision,
    requested: EpisodeId,
    #[serde(deserialize_with = "notarium_core::ports::control::deserialize_required_option")]
    project: Option<FolderRef>,
    #[serde(deserialize_with = "notarium_core::ports::control::deserialize_required_option")]
    role: Option<AbilityRef>,
    expected_project_hint: ExpectedEpisodeProject,
}

pub(super) async fn handle(
    call: &mut ToolCallContext<'_>,
    name: ToolName,
    args: Value,
) -> Result<Value, PortError> {
    match name {
        ToolName::Whoami | ToolName::GetMyProjects => {
            let args: ReadArgs = decode(args)?;
            if let Some(id) = args.session {
                call.registry
                    .control
                    .get_episode(call.account(), id)
                    .await?;
            }
            match name {
                ToolName::Whoami => whoami(call).await,
                _ => projects(call).await,
            }
        }
        ToolName::StartSession => Box::pin(start(call, decode(args)?)).await,
        _ => Err(invalid(ValidationReason::InvalidQuery)),
    }
}

pub(super) async fn default_space_and_project_pin(
    call: &ToolCallContext<'_>,
) -> Result<
    Option<(
        notarium_core::ids::SpaceId,
        Option<notarium_core::ids::FolderId>,
    )>,
    PortError,
> {
    let default_space = if let Some(pin) = call.auth.pinned_write_space() {
        Some(pin.clone())
    } else if !matches!(call.target, EgressTarget::ExternalMcp)
        || call.auth.chat_audience() == Some(notarium_core::auth::ChatAudience::Shared)
        || matches!(call.auth.kind(), PrincipalKind::Keeper(_))
    {
        None
    } else if let Some(personal) = call
        .registry
        .control
        .whoami(call.account())
        .await?
        .personal_space
        .filter(|id| {
            call.auth
                .spaces()
                .get(id)
                .is_some_and(|grant| grant.project_root.is_none())
        })
    {
        Some(personal)
    } else {
        let mut non_instance = call
            .auth
            .spaces()
            .iter()
            .filter(|(id, _)| !call.auth.is_instance_space(id));
        match (non_instance.next(), non_instance.next()) {
            (Some((only, grant)), None) if grant.project_root.is_some() => Some(only.clone()),
            _ => None,
        }
    };
    Ok(default_space.map(|space_id| {
        let project_root = call
            .auth
            .spaces()
            .get(&space_id)
            .and_then(|g| g.project_root.clone());
        (space_id, project_root)
    }))
}

pub(super) async fn ensure_space_wide_episode_admitted(
    call: &ToolCallContext<'_>,
) -> Result<(), PortError> {
    if !call
        .auth
        .spaces()
        .keys()
        .any(|id| !call.auth.is_instance_space(id))
        || call.auth.is_explicitly_project_pinned()
    {
        return Err(DomainError::ResourceNotFound.into());
    }
    if call.auth.is_space_narrowed() {
        let personal = call
            .registry
            .control
            .whoami(call.account())
            .await?
            .personal_space;
        let admitted_personal = personal.as_ref().is_some_and(|ps| {
            call.auth
                .spaces()
                .get(ps)
                .is_some_and(|grant| grant.project_root.is_none())
        });
        if !admitted_personal {
            return Err(DomainError::ResourceNotFound.into());
        }
    }
    Ok(())
}

pub(super) async fn selected_project_for_hint(
    call: &ToolCallContext<'_>,
    project: Option<&str>,
    hint: Option<&FolderRef>,
) -> Result<Option<FolderRef>, PortError> {
    let target = match project {
        Some(handle) => Some(resolve_project(call, handle).await?.folder),
        None => match hint {
            Some(folder) => Some(project_for_folder(call, folder).await?.folder),
            None => None,
        },
    };
    let target = match &call.target {
        EgressTarget::InAppProvider {
            primary_project, ..
        } => target.or_else(|| primary_project.clone()),
        EgressTarget::ExternalMcp => target,
    };
    Ok(target)
}

pub(super) async fn witness_unavailable_episode_project(
    call: &ToolCallContext<'_>,
    episode: &AgentEpisode,
    require_skill_consent: bool,
) -> Result<(), PortError> {
    let Some(space_id) = episode.unavailable_project_space.as_ref() else {
        return Ok(());
    };
    if !call.is_in_app()
        || call.auth.is_instance_space(space_id)
        || call
            .auth
            .pinned_write_space()
            .is_none_or(|pin| pin == space_id)
    {
        return Ok(());
    }
    call.invalidate_provider_selection(space_id);
    let scope = match space(call, space_id).await {
        Ok(scope) => scope,
        Err(err) if corpus::hidden(&err) || super::is_history_incarnation_mismatch(&err) => {
            return Ok(());
        }
        Err(err) => return Err(err),
    };
    let selection = match call.provider_selection(&scope).await {
        Ok(Some(sel)) => sel,
        Ok(None) => return Ok(()),
        Err(err) if corpus::hidden(&err) || super::is_history_incarnation_mismatch(&err) => {
            return Ok(());
        }
        Err(err) => return Err(err),
    };
    let project_pinned_grant = scope
        .auth()
        .spaces()
        .get(space_id)
        .is_none_or(|grant| grant.project_root.is_some());
    if require_skill_consent
        && (selection.project_only.is_some()
            || project_pinned_grant
            || !selection
                .policy
                .allowed_classes
                .contains(&notarium_core::classes::DocClass::Skill)
            || scope.auth().spaces().get(space_id).is_none_or(|grant| {
                !grant
                    .read_classes
                    .contains(&notarium_core::classes::DocClass::Skill)
            }))
    {
        return Ok(());
    }
    if selection.project_only.is_none() && !project_pinned_grant {
        call.witness_foreign_space_error(space_id, super::ForeignSpaceWitnessKind::Projects)?;
        if require_skill_consent {
            call.witness_foreign_space_error(space_id, super::ForeignSpaceWitnessKind::Skill)?;
        }
    }
    Ok(())
}

pub(super) async fn selected_project_for_episode(
    call: &ToolCallContext<'_>,
    project: Option<&str>,
    episode: Option<&AgentEpisode>,
) -> Result<Option<FolderRef>, PortError> {
    if project.is_none()
        && let Some(value) = episode
        && value
            .diagnostics
            .contains(&EpisodeDiagnostic::ProjectUnavailable)
    {
        let require_skill_consent = matches!(
            call.tool,
            ToolName::ListAbilities
                | ToolName::GetAbility
                | ToolName::UseRole
                | ToolName::UseSkill
                | ToolName::CreateAbility
                | ToolName::EditAbility
                | ToolName::DeleteAbility
        );
        Box::pin(witness_unavailable_episode_project(
            call,
            value,
            require_skill_consent,
        ))
        .await?;
        return Err(DomainError::ResourceNotFound.into());
    }
    selected_project_for_hint(
        call,
        project,
        episode.and_then(|value| value.project_hint.as_ref()),
    )
    .await
}

pub(super) async fn selected_project_for_direct_write(
    call: &ToolCallContext<'_>,
    project: Option<&str>,
    episode: Option<&EpisodeId>,
) -> Result<Option<FolderRef>, PortError> {
    let pin = call.auth.pinned_write_space();
    let loaded = match episode {
        Some(id) => Some(
            call.registry
                .control
                .get_episode(call.account(), id.clone())
                .await?,
        ),
        None => None,
    };
    if project.is_none()
        && loaded.as_ref().is_some_and(|value| {
            value
                .diagnostics
                .contains(&EpisodeDiagnostic::ProjectUnavailable)
        })
    {
        return Err(DomainError::ResourceNotFound.into());
    }
    let target = match project {
        Some(handle) => {
            let (_, project) =
                resolve_project_for_direct_write(call, handle, DirectWriteKind::FolderMutation)
                    .await?;
            Some(project.folder)
        }
        None => match loaded
            .as_ref()
            .and_then(|value| value.project_hint.as_ref())
        {
            Some(folder) => {
                if pin.is_some_and(|id| id != &folder.space_id) {
                    return Err(DomainError::ResourceNotFound.into());
                }
                space(call, &folder.space_id)
                    .await?
                    .auth()
                    .folder_mutation_class(&folder.space_id)?;
                Some(project_for_folder(call, folder).await?.folder)
            }
            None => None,
        },
    };
    let target = match &call.target {
        EgressTarget::InAppProvider {
            primary_project, ..
        } => target.or_else(|| primary_project.clone()),
        EgressTarget::ExternalMcp => target,
    };
    if let (Some(pin), Some(folder)) = (pin, &target)
        && &folder.space_id != pin
    {
        return Err(DomainError::ResourceNotFound.into());
    }
    Ok(target)
}

async fn whoami(call: &mut ToolCallContext<'_>) -> Result<Value, PortError> {
    let principal = call.registry.control.whoami(call.account()).await?;
    let kind = match principal.kind {
        PrincipalKind::DirectHuman => "direct_human",
        PrincipalKind::Pat => "pat",
        PrincipalKind::OAuth { .. } => "oauth",
        PrincipalKind::AgentRun(_) => "agent_run",
        PrincipalKind::Keeper(_) => "keeper",
        PrincipalKind::SearchIndexing => return Err(DomainError::AccessDenied.into()),
    };
    let external = matches!(call.target, EgressTarget::ExternalMcp);
    let mut spaces = Vec::new();
    let mut pending_taints = Vec::new();
    let mut failed_space: Option<(notarium_core::ids::SpaceId, super::ForeignSpaceWitnessKind)> =
        None;
    let mut failed_scope: Option<(
        notarium_core::model::HistoryScope,
        Option<notarium_core::ids::FolderId>,
    )> = None;
    let err_checkpoint = call.egress_checkpoint();
    let collected: Result<(), PortError> = async {
        for card in readable_spaces(call).await?.into_values() {
            let space = card.space;
            let slug = if external {
                card.slug
            } else {
                let grant_project = call
                    .auth
                    .spaces()
                    .get(&space.id)
                    .and_then(|grant| grant.project_root.clone());
                failed_scope = Some((card.history.clone(), grant_project));
                let Some(narrowed) = call.try_narrowed_space(card.history).await? else {
                    failed_scope = None;
                    continue;
                };
                let ctx = narrowed.scope;
                let project_root = narrowed
                    .project_only
                    .as_ref()
                    .map(|p| p.folder_id.clone())
                    .or_else(|| {
                        ctx.auth()
                            .spaces()
                            .get(&space.id)
                            .and_then(|grant| grant.project_root.clone())
                    });
                failed_scope = Some((ctx.scope().clone(), project_root.clone()));
                let source = match project_root.as_ref() {
                    Some(folder_id) => CatalogDisclosure::Folder(FolderRef {
                        space_id: space.id.clone(),
                        folder_id: folder_id.clone(),
                    }),
                    None => CatalogDisclosure::Space(ctx.scope().clone()),
                };
                let Some((proof, taint)) =
                    project_metadata(call, ctx, source, &mut failed_space).await?
                else {
                    failed_scope = None;
                    continue;
                };
                pending_taints.push(taint);
                let slug_field = if project_root.is_some() {
                    "spaceSlug"
                } else {
                    "slug"
                };
                required_text(&proof, slug_field)?.to_owned()
            };
            let space_kind = match space.kind {
                SpaceKind::Personal => "personal",
                SpaceKind::Shared => "shared",
                SpaceKind::Instance => "instance",
            };
            let role = match card.role {
                SpaceRole::Owner => "owner",
                SpaceRole::Editor => "editor",
                SpaceRole::Viewer => "viewer",
            };
            spaces.push(json!({
                "spaceId": space.id,
                "slug": slug,
                "kind": space_kind,
                "role": role,
            }));
            failed_scope = None;
        }
        Ok(())
    }
    .await;
    if let Err(error) = collected {
        let settled = settle_catalog_list_error(
            call,
            err_checkpoint,
            pending_taints,
            failed_space,
            failed_scope,
            super::ForeignSpaceWitnessKind::Metadata,
            error,
        )
        .await?;
        return Err(settled);
    }
    for taint in pending_taints {
        taint.commit()?;
    }
    let personal_space = principal.personal_space.filter(|id| {
        spaces
            .iter()
            .any(|space| space["spaceId"].as_str() == Some(id.as_str()))
    });
    Ok(json!({
        "principal": principal.principal,
        "kind": kind,
        "personalSpace": personal_space,
        "spaces": spaces,
        "hasModel": if external { principal.has_completion_provider } else { true },
        "capabilities": { "vector": call.registry.vector_search, "trash": true, "revisions": true },
    }))
}

fn push_project(
    items: &mut Vec<(String, Value)>,
    remaining: &mut usize,
    handle: String,
    item: Value,
) -> Result<(), PortError> {
    let separator = usize::from(!items.is_empty());
    notarium_core::document::charge_metadata(remaining, item.to_string().len() + separator)?;
    items.push((handle, item));
    Ok(())
}

#[test]
fn space_projects_budget_spans_spaces_and_counts_json_separators() {
    let first = json!({"spaceId": "a", "name": "α"});
    let second = json!({"spaceId": "b", "name": "Beta \"2\""});
    let bytes = json!([first, second]).to_string().len() - 2;
    let mut remaining = bytes;
    let mut items = Vec::new();
    push_project(&mut items, &mut remaining, "a/x".into(), first).unwrap();
    let mut short = remaining - 1;
    let rejected = push_project(&mut items, &mut short, "b/y".into(), second.clone());
    assert!(matches!(
        rejected,
        Err(PortError::Domain(DomainError::ValidationFailed { diagnostic }))
            if diagnostic.reason == ValidationReason::BudgetExceeded
    ));
    assert_eq!(items.len(), 1);
    push_project(&mut items, &mut remaining, "b/y".into(), second).unwrap();
    assert_eq!(remaining, 0);
}

pub(super) fn disclosed_project_handle(
    space_slug: &str,
    value: &Value,
) -> Result<String, PortError> {
    let is_root = value["isRoot"]
        .as_bool()
        .ok_or_else(|| invalid(ValidationReason::InvalidState))?;
    Ok(format_project_handle(
        space_slug,
        required_text(value, "projectSlug")?,
        is_root,
    ))
}

fn push_disclosed_project(
    items: &mut Vec<(String, Value)>,
    remaining: &mut usize,
    space_id: &notarium_core::ids::SpaceId,
    folder_id: &str,
    space_slug: &str,
    value: &Value,
) -> Result<(), PortError> {
    // A pin permits direct access to an archive, but the normal list hides it.
    if value["projectArchived"]
        .as_bool()
        .ok_or_else(|| invalid(ValidationReason::InvalidState))?
    {
        return Ok(());
    }
    let handle = disclosed_project_handle(space_slug, value)?;
    let item = json!({
        "projectId": folder_id,
        "spaceId": space_id,
        "handle": handle,
        "slug": required_text(value, "projectSlug")?,
        "name": required_text(value, "name")?,
    });
    push_project(items, remaining, handle, item)
}

async fn projects(call: &mut ToolCallContext<'_>) -> Result<Value, PortError> {
    const MAX_PROJECTS: usize = 4096;
    let spaces = readable_spaces(call).await?;
    // A disclosure covers one Space. The combined response also includes
    // project handles, repeated Space IDs and the enclosing JSON object.
    let mut output = json!({ "projects": [] });
    let mut remaining = notarium_core::document::MAX_BATCH_METADATA_BYTES;
    notarium_core::document::charge_metadata(&mut remaining, output.to_string().len())?;
    let mut items = Vec::new();
    let mut pending_taints = Vec::new();
    let mut failed_space: Option<(notarium_core::ids::SpaceId, super::ForeignSpaceWitnessKind)> =
        None;
    let mut failed_scope: Option<(
        notarium_core::model::HistoryScope,
        Option<notarium_core::ids::FolderId>,
    )> = None;
    let err_checkpoint = call.egress_checkpoint();
    let collected: Result<(), PortError> = async {
        match call.target.clone() {
            EgressTarget::ExternalMcp => {
                for card in visible_projects(call).await? {
                    let Some(space) = spaces.get(&card.folder.space_id) else {
                        continue;
                    };
                    let handle = card.handle(&space.slug);
                    let item = json!({
                        "projectId": card.folder.folder_id,
                        "spaceId": card.folder.space_id,
                        "handle": handle,
                        "slug": card.project_slug,
                        "name": card.name,
                    });
                    push_project(&mut items, &mut remaining, handle, item)?;
                }
            }
            EgressTarget::InAppProvider { .. } => {
                let mut total_consented = 0usize;
                for space in spaces.values() {
                    if space.space.kind == SpaceKind::Instance {
                        continue;
                    }
                    let grant_project = call
                        .auth
                        .spaces()
                        .get(&space.space.id)
                        .and_then(|grant| grant.project_root.clone());
                    failed_scope = Some((space.history.clone(), grant_project));
                    let Some(narrowed) = call.try_narrowed_space(space.history.clone()).await?
                    else {
                        failed_scope = None;
                        continue;
                    };
                    let scope = narrowed.scope;
                    let project_root = narrowed
                        .project_only
                        .as_ref()
                        .map(|p| p.folder_id.clone())
                        .or_else(|| {
                            scope
                                .auth()
                                .spaces()
                                .get(&space.space.id)
                                .and_then(|grant| grant.project_root.clone())
                        });
                    failed_scope = Some((scope.scope().clone(), project_root.clone()));
                    if let Some(folder_id) = project_root {
                        let folder = FolderRef {
                            space_id: space.space.id.clone(),
                            folder_id,
                        };
                        total_consented = total_consented.saturating_add(1);
                        if total_consented > MAX_PROJECTS {
                            return Err(invalid(ValidationReason::BudgetExceeded));
                        }
                        let existing = call
                            .registry
                            .catalog
                            .existing_projects(call.account(), vec![folder.clone()])
                            .await?;
                        if existing.is_empty() {
                            failed_scope = None;
                            continue;
                        }
                        if let Some((value, taint)) = project_metadata(
                            call,
                            scope,
                            CatalogDisclosure::Folder(folder.clone()),
                            &mut failed_space,
                        )
                        .await?
                        {
                            pending_taints.push(taint);
                            push_disclosed_project(
                                &mut items,
                                &mut remaining,
                                &space.space.id,
                                folder.folder_id.as_str(),
                                required_text(&value, "spaceSlug")?,
                                &value,
                            )?;
                        }
                        failed_scope = None;
                        continue;
                    }
                    let space_wide_proof = match call.provider_selection(&scope).await {
                        Ok(Some(sel)) if sel.project_only.is_none() => {
                            project_metadata(
                                call,
                                scope,
                                CatalogDisclosure::SpaceProjects(space.history.clone()),
                                &mut failed_space,
                            )
                            .await?
                        }
                        Ok(_) => None,
                        Err(PortError::Domain(DomainError::Provider {
                            error: ProviderErrorCode::Unavailable,
                        })) => None,
                        Err(error) if corpus::hidden(&error) => None,
                        Err(error) => return Err(error),
                    };
                    if let Some((proof, taint)) = space_wide_proof {
                        pending_taints.push(taint);
                        let space_slug = required_text(&proof, "slug")?;
                        let entries = proof["projects"]
                            .as_array()
                            .ok_or_else(|| invalid(ValidationReason::InvalidState))?;
                        total_consented = total_consented.saturating_add(entries.len());
                        if total_consented > MAX_PROJECTS {
                            return Err(invalid(ValidationReason::BudgetExceeded));
                        }
                        for entry in entries {
                            push_disclosed_project(
                                &mut items,
                                &mut remaining,
                                &space.space.id,
                                required_text(entry, "folderId")?,
                                space_slug,
                                entry,
                            )?;
                        }
                    }
                    failed_scope = None;
                }
            }
        }
        items.sort_by(|left, right| left.0.cmp(&right.0));
        if items.windows(2).any(|pair| pair[0].0 == pair[1].0) {
            return Err(invalid(ValidationReason::InvalidState));
        }
        Ok(())
    }
    .await;
    if let Err(error) = collected {
        let settled = settle_catalog_list_error(
            call,
            err_checkpoint,
            pending_taints,
            failed_space,
            failed_scope,
            super::ForeignSpaceWitnessKind::Projects,
            error,
        )
        .await?;
        return Err(settled);
    }
    for taint in pending_taints {
        taint.commit()?;
    }
    output["projects"] = Value::Array(items.into_iter().map(|(_, value)| value).collect());
    Ok(output)
}

struct PendingMetadataTaint {
    scope: SpaceContext,
    proof: notarium_core::classes::CanonicalMetadataContent,
    policy: Option<notarium_core::classes::ProviderPolicy>,
}

impl PendingMetadataTaint {
    fn commit(self) -> Result<(), PortError> {
        if let Some(policy) = self.policy {
            ClassEgressFence::provider_metadata(self.proof, self.scope.auth(), &policy)?;
        } else {
            let _ = ClassEgressFence::mcp_metadata(&self.proof, self.scope.auth())?;
        }
        Ok(())
    }
}

async fn settle_catalog_list_error(
    call: &ToolCallContext<'_>,
    err_checkpoint: notarium_core::ports::BranchEgressScope,
    pending: Vec<PendingMetadataTaint>,
    failed: Option<(notarium_core::ids::SpaceId, super::ForeignSpaceWitnessKind)>,
    failed_scope: Option<(
        notarium_core::model::HistoryScope,
        Option<notarium_core::ids::FolderId>,
    )>,
    kind: super::ForeignSpaceWitnessKind,
    error: PortError,
) -> Result<PortError, PortError> {
    if !notarium_core::auth::PendingTaint::commits_on_error(&error) {
        call.rollback_egress(err_checkpoint);
        return Ok(error);
    }
    if !call.is_in_app() {
        for taint in pending {
            let _ = taint.commit();
        }
        return Ok(error);
    }
    let pinned = call.auth.pinned_write_space();
    let mut extra_foreign = std::collections::BTreeMap::new();
    for taint in &pending {
        let space_id = &taint.scope.scope().space_id;
        if pinned.is_some_and(|space| space != space_id)
            && taint.scope.auth().can_access_space_wide(space_id)
        {
            super::merge_foreign_space(&mut extra_foreign, space_id.clone(), kind);
        }
    }
    if let Some((space_id, failed_kind)) = failed {
        if pinned == Some(&space_id) {
            match failed_kind {
                super::ForeignSpaceWitnessKind::Metadata => {
                    call.record_space_metadata_witness(&space_id)?;
                }
                super::ForeignSpaceWitnessKind::Projects => {
                    call.record_space_projects_witness(&space_id)?;
                }
                super::ForeignSpaceWitnessKind::Skill => {
                    call.record_skill_space_witness(&space_id)?;
                }
            }
        } else {
            super::merge_foreign_space(&mut extra_foreign, space_id, failed_kind);
        }
    }
    let mut known_scopes: Vec<_> =
        Vec::with_capacity(pending.len() + usize::from(failed_scope.is_some()));
    if let Some((history, project)) = failed_scope.as_ref() {
        known_scopes.push(super::RejectedKnownScope::Boundary {
            history,
            class: None,
            project: Some(super::RequiredProjectScope::from_option(project.as_ref())),
        });
    }
    for taint in &pending {
        known_scopes.push(super::RejectedKnownScope::SpaceOnly(taint.scope.scope()));
    }
    let settled = call
        .settle_rejected_error_egress(
            err_checkpoint.clone(),
            err_checkpoint.clone(),
            &known_scopes,
            extra_foreign,
            error,
        )
        .await?;
    let surviving_spaces = call.egress_delta_since(&err_checkpoint).spaces();
    if let Some(pin) = pinned
        && surviving_spaces
            .iter()
            .any(|id| id != pin && !call.auth.is_instance_space(id))
    {
        call.auth.taint().mark_external_read();
    }
    Ok(settled)
}

async fn project_metadata(
    call: &mut ToolCallContext<'_>,
    scope: SpaceContext,
    source: CatalogDisclosure,
    failed_space: &mut Option<(notarium_core::ids::SpaceId, super::ForeignSpaceWitnessKind)>,
) -> Result<Option<(Value, PendingMetadataTaint)>, PortError> {
    let witness_kind = match &source {
        CatalogDisclosure::SpaceProjects(_) => super::ForeignSpaceWitnessKind::Projects,
        CatalogDisclosure::Space(_) | CatalogDisclosure::Folder(_) => {
            super::ForeignSpaceWitnessKind::Metadata
        }
    };
    let foreign_space = scope
        .auth()
        .pinned_write_space()
        .is_some_and(|space| space != &scope.scope().space_id);
    let selection = match call.provider_selection(&scope).await {
        Ok(value) => value,
        Err(PortError::Domain(DomainError::Provider {
            error: ProviderErrorCode::Unavailable,
        })) => {
            return Ok(None);
        }
        Err(error) if corpus::hidden(&error) => return Ok(None),
        Err(error) => return Err(error),
    };
    let witness_primary_space_wide = !foreign_space
        && matches!(
            source,
            CatalogDisclosure::SpaceProjects(_) | CatalogDisclosure::Space(_)
        )
        && selection
            .as_ref()
            .is_none_or(|sel| sel.project_only.is_none());
    let witness_foreign_space_wide = foreign_space
        && scope.auth().can_access_space_wide(&scope.scope().space_id)
        && selection
            .as_ref()
            .is_none_or(|sel| sel.project_only.is_none());
    let witness_on_error = witness_foreign_space_wide || witness_primary_space_wide;
    let proof = match call
        .registry
        .catalog
        .disclosure(corpus::metadata_account(call, &scope), source)
        .await
    {
        Ok(proof) => proof,
        Err(error) if corpus::hidden(&error) => return Ok(None),
        Err(error) => {
            if witness_on_error && notarium_core::auth::PendingTaint::commits_on_error(&error) {
                *failed_space = Some((scope.scope().space_id.clone(), witness_kind));
            }
            return Err(error);
        }
    };
    admit_project_metadata_proof(
        call,
        scope,
        proof,
        selection,
        witness_on_error,
        witness_kind,
        failed_space,
    )
}

fn admit_project_metadata_proof(
    call: &ToolCallContext<'_>,
    scope: SpaceContext,
    proof: notarium_core::classes::CanonicalMetadataContent,
    selection: Option<notarium_core::ports::ProviderSelection>,
    witness_on_error: bool,
    witness_kind: super::ForeignSpaceWitnessKind,
    failed_space: &mut Option<(notarium_core::ids::SpaceId, super::ForeignSpaceWitnessKind)>,
) -> Result<Option<(Value, PendingMetadataTaint)>, PortError> {
    let preflight_auth = scope.auth().with_preflight_taint();
    let mut on_error = |error: &PortError| {
        if witness_on_error && notarium_core::auth::PendingTaint::commits_on_error(error) {
            *failed_space = Some((scope.scope().space_id.clone(), witness_kind));
        }
    };
    let mut deferred_policy = None;
    if let Some(selection) = selection {
        if let Some(project) = &selection.project_only
            && !proof.in_project(project)
        {
            return Ok(None);
        }
        if let Err(error) =
            ClassEgressFence::provider_metadata(proof.clone(), &preflight_auth, &selection.policy)
        {
            let error = PortError::from(error);
            if corpus::hidden(&error) {
                return Ok(None);
            }
            on_error(&error);
            return Err(error);
        }
        call.record_current(proof.current())
            .inspect_err(&mut on_error)?;
        deferred_policy = Some(selection.policy);
    }
    let text = ClassEgressFence::mcp_metadata(&proof, &preflight_auth)
        .map_err(PortError::from)
        .inspect_err(&mut on_error)?;
    let value = serde_json::from_str(text)
        .map_err(|_| invalid(ValidationReason::InvalidState))
        .inspect_err(on_error)?;
    Ok(Some((
        value,
        PendingMetadataTaint {
            scope,
            proof,
            policy: deferred_policy,
        },
    )))
}

fn required_text<'a>(value: &'a Value, key: &str) -> Result<&'a str, PortError> {
    value[key]
        .as_str()
        .ok_or_else(|| invalid(ValidationReason::InvalidState))
}

async fn start(call: &mut ToolCallContext<'_>, args: StartArgs) -> Result<Value, PortError> {
    if !matches!(call.target, EgressTarget::ExternalMcp) {
        return Err(DomainError::AccessDenied.into());
    }
    let requested = derive_episode_id(call);
    let sel = selector(args.session.as_ref(), requested.clone())?;
    if let Some(handle) = args.project.as_deref() {
        address::project_handle(handle)?;
    }
    if call.auth.taint().is_tainted() {
        return Err(DomainError::CrossSpaceTainted.into());
    }
    const SESSION_LABEL: &str = "notarium.mcp.start-session.v1";
    let (plan, plan_replayed) = call
        .journal_plan("start-episode", || async {
            let project = match args.project.as_deref() {
                Some(handle) => Some(resolve_project(call, handle).await?.folder),
                None => None,
            };
            let preflight_episode = match &sel {
                EpisodeSelector::Id(id) => {
                    let episode = call
                        .registry
                        .control
                        .get_episode(call.account(), id.clone())
                        .await?;
                    check_requested_project(project.as_ref(), &episode)?;
                    Some(episode)
                }
                EpisodeSelector::Name(name) => {
                    let existing = call
                        .registry
                        .control
                        .get_episode_by_name(call.account(), name.clone())
                        .await?;
                    if let Some(episode) = &existing {
                        check_requested_project(project.as_ref(), episode)?;
                    }
                    existing
                }
                EpisodeSelector::New { .. } => None,
            };
            if preflight_episode.is_none() && project.is_none() {
                ensure_space_wide_episode_admitted(call).await?;
            }
            if let Some(project) = &project {
                project_for_folder(call, project).await?;
            }
            let (validated_role, expected_project_hint) =
                if let Some(role_selector) = args.role.as_deref() {
                    let preview_project = if project.is_some() {
                        project.clone()
                    } else {
                        selected_project_for_episode(call, None, preflight_episode.as_ref()).await?
                    };
                    let expected_project_hint = if project.is_none() {
                        ExpectedEpisodeProject::exact(preview_project.clone())
                    } else {
                        ExpectedEpisodeProject::Any
                    };
                    (
                        Some(
                            ability_tools::validate_session_role(
                                call,
                                role_selector,
                                preview_project.as_ref(),
                            )
                            .await?,
                        ),
                        expected_project_hint,
                    )
                } else {
                    (None, ExpectedEpisodeProject::Any)
                };
            Ok(StartPlan {
                expected: ControlRevision::ZERO,
                requested,
                project,
                role: validated_role,
                expected_project_hint,
            })
        })
        .await?;
    let sel = match sel {
        EpisodeSelector::New { name, .. } => EpisodeSelector::New {
            name,
            requested: plan.requested,
        },
        other => other,
    };
    let persisted_role = if call.auth.bearer_scope() == Some(BearerScope::Read) {
        None
    } else {
        plan.role.clone()
    };
    let opened = call
        .registry
        .control
        .start_or_resume_episode(
            call.account(),
            AccountMutation {
                identity: call.account_identity(plan.expected, "start-episode", 0),
                input: StartEpisode {
                    selector: sel,
                    project_hint: plan.project.clone(),
                    active_role: persisted_role,
                    expected_project_hint: plan.expected_project_hint.clone(),
                },
            },
        )
        .await?;
    call.mark_write_outcome(opened.replayed);
    let (episode, state) = match opened.value {
        EpisodeStartResult::New(episode) => (episode, "new"),
        EpisodeStartResult::Resumed(episode) => (episode, "resumed"),
    };
    async {
        if !plan_replayed {
            check_committed_project(plan.project.as_ref(), &episode)?;
        }
        if let Some(project) = &episode.project_hint {
            project_for_folder(call, project).await?;
        }
        let (current, pinned, favorite_refs, truncated) = match call
            .registry
            .control
            .bootstrap_context(
                call.account(),
                episode.id.clone(),
                None,
                ControlPageRequest::new(20, None)?,
            )
            .await
        {
            Ok(context) => (
                context.episode,
                context.selection.pinned,
                context.selection.favorites,
                context.continuation.is_some(),
            ),
            Err(error) if optional_catalog_overflow(call, &error) => {
                // Control can reject the expanded profile before it returns the
                // live episode. Recheck access and its current bindings separately.
                let current = call
                    .registry
                    .control
                    .get_episode(call.account(), episode.id.clone())
                    .await?;
                (current, Vec::new(), Vec::new(), true)
            }
            Err(error) => return Err(error),
        };

        if current.id != episode.id
            || current.owner != episode.owner
            || current.project_hint != episode.project_hint
        {
            return Err(invalid(ValidationReason::ScopeMismatch));
        }
        let is_read_only_preview =
            call.auth.bearer_scope() == Some(BearerScope::Read) && plan.role.is_some();
        let role_ref = if plan_replayed || is_read_only_preview {
            plan.role.as_ref().or(current.active_role.as_ref())
        } else {
            current.active_role.as_ref()
        };
        // The requested binding was validated before StartEpisode. Its optional
        // rendering may need a fresh catalog scan to resolve attached skills.
        let role = match ability_tools::render_session_role(call, &current, role_ref).await {
            Err(error) if optional_catalog_overflow(call, &error) => None,
            result => result?,
        };
        let abilities = match ability_tools::session_ability_summaries(call, &current).await {
            Ok(abilities) => abilities,
            Err(error) if optional_catalog_overflow(call, &error) => {
                ability_tools::SessionAbilities {
                    items: Vec::new(),
                    truncated: true,
                    next_cursor: None,
                }
            }
            Err(error) => return Err(error),
        };

        let profile = match session_profile(
            call,
            &pinned,
            &favorite_refs,
            truncated,
            args.response_format,
        )
        .await
        {
            Err(error) if optional_catalog_overflow(call, &error) => empty_profile(true),
            result => result?,
        };
        let mut diagnostics: Vec<&str> = current
            .diagnostics
            .iter()
            .filter(|diag| !matches!(diag, EpisodeDiagnostic::RoleUnavailable))
            .map(|diag| match diag {
                EpisodeDiagnostic::ProjectUnavailable => "project_unavailable",
                EpisodeDiagnostic::RoleUnavailable => "role_unavailable",
            })
            .collect();
        if (role_ref.is_some() && role.is_none())
            || (role_ref.is_none()
                && current
                    .diagnostics
                    .contains(&EpisodeDiagnostic::RoleUnavailable))
        {
            diagnostics.push("role_unavailable");
        }
        let mut session = json!({
            "id": episode.id,
            "name": episode.name,
            "state": state,
        });
        if !diagnostics.is_empty() {
            session["diagnostics"] = json!(diagnostics);
        }
        let mut output = json!({
            "session": session,
            "abilities": abilities.items,
            "abilitiesTruncated": abilities.truncated,
        });
        output["profile"] = profile;
        if let Some(next_cursor) = abilities.next_cursor {
            output["abilitiesNextCursor"] = json!(next_cursor);
        }
        if let Some(role) = role {
            output["activeRole"] = role;
        }
        if let Some(project) = &episode.project_hint {
            output["project"] = project_bundle(call, project).await?;
        }
        Ok(output)
    }
    .await
    .map_err(|error| {
        super::note_tools::finish_commit_receipt_error(
            SESSION_LABEL,
            !call.has_real_commit(),
            error,
        )
    })
}

fn empty_profile(truncated: bool) -> Value {
    json!({"alwaysLoad": [], "favorites": [], "truncated": truncated})
}

fn push_session_item(
    items: &mut Vec<Value>,
    remaining: &mut usize,
    item: Value,
) -> Result<(), PortError> {
    // Count JSON escaping and the separator before retaining the item.
    let separator = usize::from(!items.is_empty());
    notarium_core::document::charge_metadata(remaining, item.to_string().len() + separator)?;
    items.push(item);
    Ok(())
}

async fn session_profile(
    call: &ToolCallContext<'_>,
    pinned: &[NoteRef],
    favorite_refs: &[NoteRef],
    truncated: bool,
    format: Format,
) -> Result<Value, PortError> {
    let mut profile = empty_profile(truncated);
    let mut bytes = notarium_core::document::MAX_BATCH_METADATA_BYTES;
    notarium_core::document::charge_metadata(&mut bytes, profile.to_string().len())?;
    let mut selection = Vec::new();
    let mut favorites = Vec::new();
    let mut remaining = match format {
        Format::Concise => 12 * 1024,
        Format::Detailed => 32 * 1024,
    };
    for reference in pinned {
        if remaining == 0 {
            if let Some(note) = bootstrap_note_metadata(call, reference).await? {
                push_session_item(
                    &mut selection,
                    &mut bytes,
                    json!({
                        "noteId": reference.note_id,
                        "spaceId": reference.space_id,
                        "revision": note.metadata.revision(),
                        "title": note.provenance.as_ref().map(|facts| &facts.title),
                        "content": "",
                        "truncated": note.byte_size > 0,
                    }),
                )?;
            }
            continue;
        }
        if let Some(note) = bootstrap_note(call, reference).await? {
            let body = ClassEgressFence::mcp_note(&note.document, call.account().auth())?;
            let summary = bounded_text(body, remaining.min(4096));
            remaining -= summary.len();
            push_session_item(
                &mut selection,
                &mut bytes,
                json!({
                    "noteId": reference.note_id,
                    "spaceId": reference.space_id,
                    "revision": note.document.revision(),
                    "title": note.provenance.as_ref().map(|facts| &facts.title),
                    "content": summary,
                    "truncated": summary.len() < body.len(),
                }),
            )?;
        }
    }
    for reference in favorite_refs {
        if let Some(note) = bootstrap_note_metadata(call, reference).await? {
            push_session_item(
                &mut favorites,
                &mut bytes,
                json!({
                    "noteId": reference.note_id,
                    "spaceId": reference.space_id,
                    "revision": note.metadata.revision(),
                    "title": note.provenance.as_ref().map(|facts| &facts.title),
                }),
            )?;
        }
    }
    profile["alwaysLoad"] = Value::Array(selection);
    profile["favorites"] = Value::Array(favorites);
    Ok(profile)
}

#[test]
fn session_profile_budget_counts_escaped_titles_across_lists() {
    let pinned = json!({"title": "a\u{1}"});
    let favorite = json!({"title": "a\"b"});
    let expected = json!({
        "alwaysLoad": [pinned, pinned],
        "favorites": [favorite],
        "truncated": false,
    });
    let mut remaining = expected.to_string().len() - empty_profile(false).to_string().len();
    let mut pins = Vec::new();
    let mut favorites = Vec::new();
    push_session_item(&mut pins, &mut remaining, pinned.clone()).unwrap();
    push_session_item(&mut pins, &mut remaining, pinned).unwrap();
    let mut short = remaining - 1;
    assert!(matches!(
        push_session_item(&mut favorites, &mut short, favorite.clone()),
        Err(PortError::Domain(DomainError::ValidationFailed { diagnostic }))
            if diagnostic.reason == ValidationReason::BudgetExceeded
    ));
    assert!(favorites.is_empty());
    push_session_item(&mut favorites, &mut remaining, favorite).unwrap();
    assert_eq!(remaining, 0);
}

fn optional_catalog_overflow(call: &ToolCallContext<'_>, error: &PortError) -> bool {
    !call.egress_overflowed()
        && matches!(
            error,
            PortError::Domain(DomainError::ValidationFailed { diagnostic })
                if diagnostic.reason == ValidationReason::BudgetExceeded
        )
}

fn selector(
    locator: Option<&SessionLocator>,
    requested: EpisodeId,
) -> Result<EpisodeSelector, PortError> {
    match locator {
        None => Ok(EpisodeSelector::New {
            requested,
            name: None,
        }),
        Some(SessionLocator {
            id: Some(id),
            name: None,
        }) => Ok(EpisodeSelector::Id(id.clone())),
        Some(SessionLocator {
            id: None,
            name: Some(name),
        }) => session_name(name)
            .map(EpisodeSelector::Name)
            .ok_or_else(|| invalid(ValidationReason::InvalidQuery)),
        Some(_) => Err(invalid(ValidationReason::InvalidQuery)),
    }
}

fn session_name(input: &str) -> Option<String> {
    let safe: String = input
        .chars()
        .map(|ch| if ch.is_control() { ' ' } else { ch })
        .collect();
    let safe: String = safe.trim().chars().take(128).collect();
    (!safe.is_empty()).then_some(safe)
}

fn derive_episode_id(call: &ToolCallContext<'_>) -> EpisodeId {
    let key = call.command_key("new-episode", 0);
    let hash = blake3::hash(key.as_str().as_bytes());
    let mut id = [0_u8; 16];
    id.copy_from_slice(&hash.as_bytes()[..16]);
    EpisodeId::from_bytes(id)
}

fn check_requested_project(
    project: Option<&FolderRef>,
    episode: &AgentEpisode,
) -> Result<(), PortError> {
    if project.is_some_and(|project| Some(project) != episode.project_hint.as_ref()) {
        return Err(invalid(ValidationReason::ScopeMismatch));
    }
    Ok(())
}

fn check_committed_project(
    project: Option<&FolderRef>,
    episode: &AgentEpisode,
) -> Result<(), PortError> {
    if project.is_some()
        && episode.project_hint.is_none()
        && episode
            .diagnostics
            .contains(&EpisodeDiagnostic::ProjectUnavailable)
    {
        return Ok(());
    }
    check_requested_project(project, episode)
}

async fn project_bundle(
    call: &ToolCallContext<'_>,
    reference: &FolderRef,
) -> Result<Value, PortError> {
    const CHILD_LIMIT: u16 = 50;
    let scope = space(call, &reference.space_id).await?;
    let ProjectBootstrapSnapshot {
        project,
        folder,
        children,
        cover,
        cut_seq,
    } = call
        .registry
        .engine
        .project_bootstrap_snapshot(
            scope.clone(),
            reference.clone(),
            PageLimit::new(CHILD_LIMIT)?,
        )
        .await?;
    if project.folder != *reference
        || folder.reference != *reference
        || folder.history != *scope.scope()
        || folder.revision != project.revision
        || folder.project.as_ref() != Some(&reference.folder_id)
        || folder.is_root != project.is_root
        || folder.project_meta.as_ref().map(|meta| meta.slug.as_str())
            != Some(project.project_slug.as_str())
        || folder.path != project.path
    {
        return Err(invalid(ValidationReason::InvalidState));
    }
    let rendered = children.map(|children| {
        use notarium_core::document::MAX_BATCH_METADATA_BYTES;

        if children.cut_seq != cut_seq || children.items.len() > usize::from(CHILD_LIMIT) {
            return Err(invalid(ValidationReason::InvalidState));
        }
        // Escaping can expand a page that fit in the catalog's raw budget.
        let mut remaining = MAX_BATCH_METADATA_BYTES - 2; // JSON array brackets
        let mut folders = Vec::with_capacity(children.items.len());
        for child in children.items {
            if child.history != folder.history
                || child.parent.as_ref() != Some(&reference.folder_id)
                || child.reference.space_id != reference.space_id
            {
                return Err(invalid(ValidationReason::InvalidState));
            }
            let item = json!({
                "folderId": child.reference.folder_id, "path": child.path, "name": child.name,
            });
            push_session_item(&mut folders, &mut remaining, item)?;
        }
        Ok((folders, children.next.is_some()))
    });
    let (folders, truncated) = match rendered {
        None => (Vec::new(), true),
        Some(Err(error)) if optional_catalog_overflow(call, &error) => (Vec::new(), true),
        Some(result) => result?,
    };
    let mut output = json!({
        "id": reference.folder_id,
        "spaceId": reference.space_id,
        "slug": project.project_slug,
        "name": project.name,
        "index": { "truncated": truncated },
    });
    output["index"]["folders"] = Value::Array(folders);
    match call
        .registry
        .engine
        .project_note_counts(
            call.refresh_space(&scope)?,
            reference.clone(),
            CausalBasis::Await(AwaitWatermarks::at(scope.scope().clone(), cut_seq)),
            Some(cut_seq),
        )
        .await
    {
        Ok(counts) => {
            if counts.project != *reference
                || counts.cut.scope != *scope.scope()
                || counts.cut.projected_seq < cut_seq
                || counts.known_tags.len() > MAX_PROJECT_BOOTSTRAP_VALUES
                || counts.known_categories.len() > MAX_PROJECT_BOOTSTRAP_VALUES
            {
                return Err(invalid(ValidationReason::InvalidState));
            }
            let note_count = counts
                .counts
                .into_iter()
                .filter(|(class, _)| *class != DocClass::EncryptedNote)
                .try_fold(0_u64, |total, (_, count)| total.checked_add(count))
                .ok_or_else(|| invalid(ValidationReason::InvalidState))?;
            output["index"]["noteCount"] = json!(note_count);
            if scope.auth().can_access_space_wide(&reference.space_id) {
                output["index"]["cut"] = json!(counts.cut.projected_seq);
            }
            output["knownValues"] = json!({
                "tags": counts.known_tags,
                "categories": counts.known_categories,
            });
        }
        Err(PortError::Domain(DomainError::ValidationFailed { diagnostic }))
            if matches!(
                diagnostic.reason,
                ValidationReason::NotReady
                    | ValidationReason::CursorStale
                    | ValidationReason::GenerationMismatch
                    | ValidationReason::BudgetExceeded
            ) =>
        {
            output["index"]["countsAvailable"] = json!(false);
        }
        Err(PortError::Unavailable(_)) => {
            output["index"]["countsAvailable"] = json!(false);
        }
        Err(PortError::DeadlineExceeded(_)) if !call.budget().remaining.is_zero() => {
            output["index"]["countsAvailable"] = json!(false);
        }
        Err(error) => return Err(error),
    }
    if let Some(note) = cover {
        let cover = note.metadata.reference();
        if cover.space_id != reference.space_id
            || folder.cover_note.as_ref() != Some(&cover.note_id)
            || note.metadata.class() != DocClass::UserDoc
            || !note.metadata.in_project(reference)
        {
            return Err(invalid(ValidationReason::InvalidState));
        }
        ClassEgressFence::mcp_note_metadata(&note.metadata, scope.auth())?;
        output["folderPage"] = json!({
            "status": "present",
            "folderId": reference.folder_id,
            "folderPath": folder.path,
            "noteId": cover.note_id,
            "title": note.provenance.as_ref().map(|facts| &facts.title),
        });
    }
    Ok(output)
}

async fn bootstrap_note_metadata(
    call: &ToolCallContext<'_>,
    reference: &NoteRef,
) -> Result<Option<NoteMetadataSnapshot>, PortError> {
    let scope = space(call, &reference.space_id).await?;
    let snapshot = match call
        .registry
        .engine
        .get_note_metadata(
            scope.clone(),
            GetNote {
                note: reference.note_id.clone(),
                revision: None,
                causal: causal(),
            },
        )
        .await
    {
        Ok(snapshot) => snapshot,
        Err(error) if corpus::hidden(&error) => return Ok(None),
        Err(error) => return Err(error),
    };
    if snapshot.metadata.reference() != reference {
        return Err(invalid(ValidationReason::InvalidState));
    }
    match ClassEgressFence::mcp_note_metadata(&snapshot.metadata, scope.auth())
        .map_err(PortError::from)
    {
        Ok(_) => Ok(Some(snapshot)),
        Err(error) if corpus::hidden(&error) => Ok(None),
        Err(error) => Err(error),
    }
}

async fn bootstrap_note(
    call: &ToolCallContext<'_>,
    reference: &NoteRef,
) -> Result<Option<NoteSnapshot>, PortError> {
    let scope = space(call, &reference.space_id).await?;
    let snapshot = match call
        .registry
        .engine
        .get_note(
            scope.clone(),
            GetNote {
                note: reference.note_id.clone(),
                revision: None,
                causal: causal(),
            },
        )
        .await
    {
        Ok(snapshot) => snapshot,
        Err(error) if corpus::hidden(&error) => return Ok(None),
        Err(error) => return Err(error),
    };
    if snapshot.document.reference() != reference {
        return Err(invalid(ValidationReason::InvalidState));
    }
    match ClassEgressFence::mcp_note_metadata(&snapshot.document.metadata(), scope.auth())
        .map_err(PortError::from)
    {
        Ok(_) => Ok(Some(snapshot)),
        Err(error) if corpus::hidden(&error) => Ok(None),
        Err(error) => Err(error),
    }
}

fn causal() -> CausalBasis {
    CausalBasis::Await(Default::default())
}

fn bounded_text(value: &str, limit: usize) -> &str {
    let mut end = value.len().min(limit);
    while !value.is_char_boundary(end) {
        end -= 1;
    }
    &value[..end]
}
