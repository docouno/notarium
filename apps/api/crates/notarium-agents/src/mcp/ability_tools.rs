//! MCP tools for listing, inspecting, activating, and authoring abilities
//! stored as `.abilities/*.md` (`DocClass::Skill`) notes plus shipped built-ins.
use std::collections::{BTreeMap, BTreeSet};

use notarium_core::{
    DomainError,
    auth::{ChatAudience, PrincipalKind, SpaceKind},
    classes::{AbilityKind, DocClass, ProviderAudience},
    document::estimate_conservative_tokens,
    error::{PortError, ValidationReason},
    ids::*,
    model::{FolderRef, HistoryScope, Lifecycle, NoteRef},
    ports::{catalog::AbilitySummary, *},
    receipt::{AccountCommandIdentity, CausalBasis},
};
use notarium_syntax::{
    ability::{normalize_ability_name, parse_ability_frontmatter},
    carrier::Carrier,
    frontmatter,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::{
    EgressTarget, ToolCallContext, ToolName, ToolRegistry, corpus, decode, invalid,
    runtime_abilities::validate_summary, session,
};
use crate::abilities::{list_system_abilities, read_system_ability};

mod author;

const DEFAULT_ACTIVATION_TOKENS: usize = 4_000;
const MAX_ACTIVATION_TOKENS: usize = 16_000;
const MAX_IN_APP_BODY_BYTES: usize = 32 * 1024;
const DEFAULT_LIST_LIMIT: usize = 50;

#[derive(Clone, Copy, Deserialize, Serialize, Eq, PartialEq)]
#[serde(rename_all = "lowercase")]
pub(super) enum Kind {
    Role,
    Skill,
}

impl From<Kind> for AbilityKind {
    fn from(kind: Kind) -> Self {
        match kind {
            Kind::Role => Self::Role,
            Kind::Skill => Self::Skill,
        }
    }
}

fn kind_name(kind: AbilityKind) -> &'static str {
    match kind {
        AbilityKind::Role => "role",
        AbilityKind::Skill => "skill",
    }
}

#[derive(Clone, Copy, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "lowercase")]
enum View {
    Runtime,
    Authoring,
}

#[derive(Clone, Copy, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "lowercase")]
enum ScopeFilter {
    System,
    Instance,
    Space,
    Project,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ListArgs {
    view: Option<View>,
    kind: Option<Kind>,
    scope: Option<ScopeFilter>,
    space: Option<String>,
    project: Option<String>,
    include_muted: Option<bool>,
    q: Option<String>,
    limit: Option<u16>,
    session: Option<EpisodeId>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct GetArgs {
    #[serde(rename = "ref")]
    reference: String,
    space: Option<String>,
    project: Option<String>,
    session: Option<EpisodeId>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct UseArgs {
    role: Option<String>,
    skill: Option<String>,
    name: Option<String>,
    #[serde(rename = "ref")]
    reference: Option<String>,
    space: Option<String>,
    project: Option<String>,
    budget_tokens: Option<u32>,
    session: Option<EpisodeId>,
}

pub(super) async fn handle(
    call: &mut ToolCallContext<'_>,
    tool: ToolName,
    args: Value,
) -> Result<Value, PortError> {
    match tool {
        ToolName::ListAbilities => list(call, decode(args)?).await,
        ToolName::GetAbility => get(call, decode(args)?).await,
        ToolName::UseRole | ToolName::UseSkill => use_ability(call, tool, decode(args)?).await,
        ToolName::CreateAbility => author::create(call, decode(args)?).await,
        ToolName::EditAbility => author::edit(call, decode(args)?).await,
        ToolName::DeleteAbility => author::delete(call, decode(args)?).await,
        _ => Err(invalid(ValidationReason::InvalidQuery)),
    }
}

pub(super) fn scope_json(scope: &AbilityScope) -> Value {
    match scope {
        AbilityScope::System => json!({ "kind": "system" }),
        AbilityScope::Instance => json!({ "kind": "instance" }),
        AbilityScope::Space(space) => json!({ "kind": "space", "spaceId": space }),
        AbilityScope::Project(project) => json!({
            "kind": "project",
            "spaceId": project.space_id,
            "projectId": project.folder_id,
        }),
    }
}

fn scope_matches_filter(scope: &AbilityScope, filter: ScopeFilter) -> bool {
    matches!(
        (scope, filter),
        (AbilityScope::System, ScopeFilter::System)
            | (AbilityScope::Instance, ScopeFilter::Instance)
            | (AbilityScope::Space(_), ScopeFilter::Space)
            | (AbilityScope::Project(_), ScopeFilter::Project)
    )
}

fn format_skill_link_json(link: &AbilitySkillLink) -> String {
    match link {
        AbilitySkillLink::System(name) => format!("system:{name}"),
        AbilitySkillLink::Note {
            space_id: Some(space),
            note_id,
        } => format!("note:{}:{}", space.as_str(), note_id.as_str()),
        AbilitySkillLink::Note {
            space_id: None,
            note_id,
        } => note_id.to_string(),
        AbilitySkillLink::Slug(slug) => slug.clone(),
    }
}

fn is_foreign_non_instance(call: &ToolCallContext<'_>, space_id: &SpaceId) -> bool {
    !call.auth.is_instance_space(space_id)
        && call
            .auth
            .pinned_write_space()
            .is_some_and(|pin| pin != space_id)
}

fn is_editable(call: &ToolCallContext<'_>, summary: &AbilitySummary) -> bool {
    if !call.auth.has_cap(notarium_core::auth::Cap::AbilityWrite) {
        return false;
    }
    match &summary.reference.identity {
        AbilityIdentity::System { .. } => false,
        AbilityIdentity::Note { note } => {
            call.auth.spaces().get(&note.space_id).is_some_and(|grant| {
                grant.role != notarium_core::auth::SpaceRole::Viewer
                    && grant.write_classes.contains(&DocClass::Skill)
            })
        }
    }
}

pub(super) fn unique_best_precedence(
    matches: Vec<AbilitySummary>,
) -> Result<Option<AbilitySummary>, PortError> {
    let Some(best_prec) = matches
        .iter()
        .map(|item| item.reference.scope.precedence())
        .min()
    else {
        return Ok(None);
    };
    let mut best = Vec::new();
    let mut seen_ids = BTreeSet::new();
    for item in matches {
        if item.reference.scope.precedence() == best_prec
            && seen_ids.insert(item.reference.identity.clone())
        {
            best.push(item);
        }
    }
    if best.len() > 1 {
        return Err(invalid(ValidationReason::InvalidState));
    }
    Ok(best.into_iter().next())
}

fn in_app_allows_system_abilities(call: &ToolCallContext<'_>) -> bool {
    matches!(call.target, EgressTarget::ExternalMcp) || call.auth.can_view_any_system_ability()
}

async fn witness_foreign_probe_error(
    call: &ToolCallContext<'_>,
    space_cache: &mut std::collections::HashMap<SpaceId, Option<SpaceContext>>,
    project: Option<&FolderRef>,
    explicit_space: Option<&SpaceId>,
    extra_spaces: &[SpaceId],
) {
    if matches!(call.target, EgressTarget::ExternalMcp) {
        return;
    }
    if let Some(proj) = project {
        let _ = record_foreign_space_witness(call, space_cache, &proj.space_id, Some(proj)).await;
    }
    if let Some(space_id) = explicit_space
        && project.is_none_or(|proj| &proj.space_id != space_id)
    {
        let _ = record_foreign_space_witness(call, space_cache, space_id, None).await;
    }
    for space_id in extra_spaces {
        let target_proj = project.filter(|proj| &proj.space_id == space_id);
        let _ = record_foreign_space_witness(call, space_cache, space_id, target_proj).await;
    }
}

/// Collects active ability summaries across System, Instance, and the target
/// Space(s)/Project. For InAppProvider, enforces `ClassEgressFence` metadata
/// checks on detached preflight taint so hidden candidates never leak or taint.
#[allow(clippy::too_many_arguments, clippy::type_complexity)]
async fn collect_candidates(
    call: &ToolCallContext<'_>,
    explicit_space: Option<&str>,
    explicit_project: Option<&str>,
    project_ref: Option<&FolderRef>,
    episode: Option<&EpisodeId>,
    system_only: bool,
    include_all_projects: bool,
    skip_foreign_spaces: bool,
) -> Result<
    (
        Vec<AbilitySummary>,
        Option<FolderRef>,
        Option<SpaceId>,
        std::collections::HashMap<SpaceId, Option<SpaceContext>>,
        Vec<SpaceId>,
    ),
    PortError,
> {
    let project = match project_ref {
        Some(proj) => Some(proj.clone()),
        None => session::selected_project(call, explicit_project, episode).await?,
    };
    let mut explicit_resolved_space = None;
    let mut target_spaces: Vec<(SpaceId, Option<HistoryScope>, Option<FolderId>)> = Vec::new();
    let mut space_cache: std::collections::HashMap<SpaceId, Option<SpaceContext>> =
        std::collections::HashMap::new();
    if let Some(proj) = &project {
        if let Some(sp) = explicit_space {
            let resolved = match session::resolve_space(call, sp).await {
                Ok(resolved) => resolved,
                Err(err) => {
                    if is_foreign_non_instance(call, &proj.space_id) {
                        call.commit_external_read();
                        witness_foreign_probe_error(call, &mut space_cache, Some(proj), None, &[])
                            .await;
                    }
                    return Err(err);
                }
            };
            if resolved.scope().space_id != proj.space_id {
                let resolved_space_id = resolved.scope().space_id.clone();
                if is_foreign_non_instance(call, &proj.space_id)
                    || is_foreign_non_instance(call, &resolved_space_id)
                {
                    call.commit_external_read();
                    space_cache.insert(resolved_space_id.clone(), Some(resolved));
                    witness_foreign_probe_error(
                        call,
                        &mut space_cache,
                        Some(proj),
                        Some(&resolved_space_id),
                        &[],
                    )
                    .await;
                }
                return Err(invalid(ValidationReason::ScopeMismatch));
            }
            let space_id = resolved.scope().space_id.clone();
            space_cache.insert(space_id.clone(), Some(resolved));
            explicit_resolved_space = Some(space_id);
        }
        target_spaces.push((proj.space_id.clone(), None, Some(proj.folder_id.clone())));
    } else if let Some(sp) = explicit_space {
        let resolved = session::resolve_space(call, sp).await?;
        let space_id = resolved.scope().space_id.clone();
        space_cache.insert(space_id.clone(), Some(resolved));
        explicit_resolved_space = Some(space_id.clone());
        if !call.auth.is_instance_space(&space_id) {
            target_spaces.push((space_id, None, None));
        }
    }
    if system_only {
        let items = if in_app_allows_system_abilities(call) {
            list_system_abilities(&call.account())
        } else {
            Vec::new()
        };
        return Ok((
            items,
            project,
            explicit_resolved_space,
            space_cache,
            Vec::new(),
        ));
    }

    let mut scanned_foreign = project
        .as_ref()
        .is_some_and(|p| is_foreign_non_instance(call, &p.space_id))
        || explicit_resolved_space
            .as_ref()
            .is_some_and(|s| is_foreign_non_instance(call, s));
    let mut scanned_foreign_skill_spaces: Vec<SpaceId> = Vec::new();

    let scan_result: Result<Vec<AbilitySummary>, PortError> = async {
        const MAX_ABILITY_SPACES_SCANNED: usize = 128;
        const MAX_ABILITY_PROJECTS_SCANNED: usize = 512;
        const MAX_ABILITY_CANDIDATES: usize = 4096;

        if target_spaces.is_empty() && explicit_resolved_space.is_none() {
            if skip_foreign_spaces
                || call.auth.chat_audience() == Some(ChatAudience::Shared)
                || matches!(call.auth.kind(), PrincipalKind::Keeper(_))
            {
                if let Some(pin) = call.auth.pinned_write_space() {
                    let project_root = if include_all_projects {
                        call.auth
                            .spaces()
                            .get(pin)
                            .and_then(|g| g.project_root.clone())
                    } else {
                        None
                    };
                    target_spaces.push((pin.clone(), None, project_root));
                }
            } else {
                let readable = session::readable_spaces(call).await?;
                for card in readable.into_values() {
                    if card.space.kind == SpaceKind::Instance {
                        continue;
                    }
                    if is_foreign_non_instance(call, &card.space.id) {
                        scanned_foreign = true;
                    }
                    if target_spaces.len() >= MAX_ABILITY_SPACES_SCANNED {
                        return Err(invalid(ValidationReason::BudgetExceeded));
                    }
                    let project_root = if include_all_projects {
                        call.auth
                            .spaces()
                            .get(&card.space.id)
                            .and_then(|g| g.project_root.clone())
                    } else {
                        None
                    };
                    target_spaces.push((card.space.id, Some(card.history), project_root));
                }
            }
        }

        let mut out = Vec::new();
        if in_app_allows_system_abilities(call) {
            out.extend(list_system_abilities(&call.account()));
        }

        if let Some(instance_id) = call.auth.instance_space().cloned() {
            match session::space(call, &instance_id).await {
                Ok(ctx) => {
                    space_cache.insert(instance_id, Some(ctx.clone()));
                    match call
                        .registry
                        .catalog
                        .list_space_abilities(ctx.with_preflight_taint(), None)
                        .await
                    {
                        Ok(items) => {
                            if out.len().saturating_add(items.len()) > MAX_ABILITY_CANDIDATES {
                                return Err(invalid(ValidationReason::BudgetExceeded));
                            }
                            out.extend(items);
                        }
                        Err(err) if corpus::hidden(&err) => {}
                        Err(err) => return Err(err),
                    }
                }
                Err(err) if corpus::hidden(&err) => {
                    space_cache.insert(instance_id, None);
                }
                Err(err) => return Err(err),
            }
        }

        let mut projects_scanned = 0_usize;
        for (space_id, known_history, proj_folder) in target_spaces {
            if is_foreign_non_instance(call, &space_id) {
                scanned_foreign = true;
                if call
                    .auth
                    .spaces()
                    .get(&space_id)
                    .is_some_and(|grant| grant.read_classes.contains(&DocClass::Skill))
                    && !scanned_foreign_skill_spaces.contains(&space_id)
                {
                    scanned_foreign_skill_spaces.push(space_id.clone());
                }
            }
            let ctx = if let Some(cached) = space_cache.get(&space_id) {
                match cached {
                    Some(ctx) => ctx.clone(),
                    None => continue,
                }
            } else if let Some(history) = known_history {
                call.record_external_space(space_id.clone());
                match call.space(history) {
                    Ok(ctx) => {
                        space_cache.insert(space_id.clone(), Some(ctx.clone()));
                        ctx
                    }
                    Err(err) if corpus::hidden(&err) => {
                        space_cache.insert(space_id, None);
                        continue;
                    }
                    Err(err) => return Err(err),
                }
            } else {
                match session::space(call, &space_id).await {
                    Ok(ctx) => {
                        space_cache.insert(space_id.clone(), Some(ctx.clone()));
                        ctx
                    }
                    Err(err) if corpus::hidden(&err) => {
                        space_cache.insert(space_id, None);
                        continue;
                    }
                    Err(err) => return Err(err),
                }
            };
            let mut seen_ids: BTreeSet<AbilityIdentity> = BTreeSet::new();
            match call
                .registry
                .catalog
                .list_space_abilities(ctx.with_preflight_taint(), proj_folder.clone())
                .await
            {
                Ok(items) => {
                    for item in items {
                        if seen_ids.insert(item.reference.identity.clone()) {
                            if out.len() >= MAX_ABILITY_CANDIDATES {
                                return Err(invalid(ValidationReason::BudgetExceeded));
                            }
                            out.push(item);
                        }
                    }
                }
                Err(err) if corpus::hidden(&err) => {}
                Err(err) => return Err(err),
            }
            if include_all_projects && proj_folder.is_none() {
                let mut cursor = None;
                for _ in 0..64 {
                    let page = match call
                        .registry
                        .catalog
                        .projects(
                            ctx.with_preflight_taint(),
                            ControlPageRequest::new(128, cursor.clone())?,
                        )
                        .await
                    {
                        Ok(page) => page,
                        Err(err) if corpus::hidden(&err) => break,
                        Err(err) => return Err(err),
                    };
                    let mut batch_projects = Vec::with_capacity(page.items.len());
                    for project in page.items {
                        if projects_scanned >= MAX_ABILITY_PROJECTS_SCANNED {
                            return Err(invalid(ValidationReason::BudgetExceeded));
                        }
                        projects_scanned += 1;
                        batch_projects.push(project.folder.folder_id);
                    }
                    if !batch_projects.is_empty() {
                        match call
                            .registry
                            .catalog
                            .list_project_abilities(ctx.with_preflight_taint(), batch_projects)
                            .await
                        {
                            Ok(items) => {
                                for item in items {
                                    if seen_ids.insert(item.reference.identity.clone()) {
                                        if out.len() >= MAX_ABILITY_CANDIDATES {
                                            return Err(invalid(ValidationReason::BudgetExceeded));
                                        }
                                        out.push(item);
                                    }
                                }
                            }
                            Err(err) if corpus::hidden(&err) => {}
                            Err(err) => return Err(err),
                        }
                    }
                    match page.continuation {
                        Some(next) if cursor.as_ref() != Some(&next) => cursor = Some(next),
                        _ => break,
                    }
                }
            }
        }

        // Filter out items that fail InAppProvider metadata fence without tainting.
        // ExternalMcp records Space visibility via `session::space` above and per-item
        // metadata visibility on the filtered/selected items returned to the caller.
        if !matches!(call.target, EgressTarget::ExternalMcp) {
            let mut admitted = Vec::with_capacity(out.len());
            for item in out {
                let Some(meta) = &item.metadata else {
                    admitted.push(item);
                    continue;
                };
                let space_id = meta.reference().space_id.clone();
                let cached = if let Some(entry) = space_cache.get(&space_id) {
                    entry.clone()
                } else {
                    let fetched = match session::space(call, &space_id).await {
                        Ok(scope) => Some(scope),
                        Err(err) if corpus::hidden(&err) => None,
                        Err(err) => return Err(err),
                    };
                    space_cache.insert(space_id, fetched.clone());
                    fetched
                };
                let Some(scope) = cached else {
                    continue;
                };
                match corpus::note_metadata_visible_preflight(
                    call,
                    &scope.with_preflight_taint(),
                    meta,
                )
                .await
                {
                    Ok(()) => admitted.push(item),
                    Err(err) if corpus::hidden(&err) => {}
                    Err(err) => return Err(err),
                }
            }
            out = admitted;
        }
        Ok(out)
    }
    .await;

    let out = match scan_result {
        Ok(out) => out,
        Err(err) => {
            if scanned_foreign {
                call.commit_external_read();
                witness_foreign_probe_error(
                    call,
                    &mut space_cache,
                    project.as_ref(),
                    explicit_resolved_space.as_ref(),
                    &scanned_foreign_skill_spaces,
                )
                .await;
            }
            return Err(err);
        }
    };

    Ok((
        out,
        project,
        explicit_resolved_space,
        space_cache,
        scanned_foreign_skill_spaces,
    ))
}

async fn record_foreign_space_witness(
    call: &ToolCallContext<'_>,
    space_cache: &mut std::collections::HashMap<SpaceId, Option<SpaceContext>>,
    space_id: &SpaceId,
    project: Option<&FolderRef>,
) -> Result<(), PortError> {
    if matches!(call.target, EgressTarget::ExternalMcp) || !is_foreign_non_instance(call, space_id)
    {
        return Ok(());
    }
    let scope = match space_cache.get(space_id) {
        Some(Some(cached)) => cached.clone(),
        _ => match session::space(call, space_id).await {
            Ok(fetched) => {
                space_cache.insert(space_id.clone(), Some(fetched.clone()));
                fetched
            }
            Err(err) if corpus::hidden(&err) => {
                space_cache.insert(space_id.clone(), None);
                return Ok(());
            }
            Err(err) => return Err(err),
        },
    };
    let skill_classes_allowed = call
        .auth
        .spaces()
        .get(space_id)
        .is_some_and(|grant| grant.read_classes.contains(&DocClass::Skill));
    let ceiling = call
        .auth
        .in_app_provider()
        .and_then(|iap| iap.spaces.get(space_id));
    let space_wide_skill = skill_classes_allowed
        && call
            .auth
            .spaces()
            .get(space_id)
            .is_some_and(|grant| grant.project_root.is_none())
        && ceiling.is_none_or(|c| {
            c.space_wide
                .as_ref()
                .is_some_and(|classes| classes.contains(&DocClass::Skill))
        });
    if let Some(proj) = project.filter(|p| &p.space_id == space_id) {
        match corpus::record_folder_origin(call, &scope, proj, Some(proj.clone())).await {
            Ok(()) => {
                if space_wide_skill {
                    call.record_skill_space_witness(space_id)?;
                } else if skill_classes_allowed
                    && call
                        .auth
                        .readable_classes_for_project(space_id, Some(&proj.folder_id))
                        .contains(&DocClass::Skill)
                {
                    call.record_skill_project_witness(proj)?;
                }
                return Ok(());
            }
            Err(err) if corpus::hidden(&err) => return Ok(()),
            Err(err) => return Err(err),
        }
    }
    if space_wide_skill {
        match corpus::record_space_origin(call, &scope).await {
            Ok(()) => {
                call.record_skill_space_witness(space_id)?;
                return Ok(());
            }
            Err(err) if corpus::hidden(&err) => return Ok(()),
            Err(err) => return Err(err),
        }
    }
    // Either project-only Space or coexisting space-wide non-Skill (e.g. UserDoc)
    // + project-scoped Skill attachment(s): record each Skill-consenting project
    // specifically so revoking project Skill consent fails closed even if
    // space-wide UserDoc remains attached.
    let skill_project_ids: Vec<FolderId> = if skill_classes_allowed {
        if let Some(root) = call
            .auth
            .spaces()
            .get(space_id)
            .and_then(|grant| grant.project_root.as_ref())
        {
            if call
                .auth
                .readable_classes_for_project(space_id, Some(root))
                .contains(&DocClass::Skill)
            {
                vec![root.clone()]
            } else {
                Vec::new()
            }
        } else if let Some(c) = ceiling {
            c.projects
                .iter()
                .filter(|(_, classes)| classes.contains(&DocClass::Skill))
                .map(|(folder_id, _)| folder_id.clone())
                .collect()
        } else {
            Vec::new()
        }
    } else {
        Vec::new()
    };
    if !skill_project_ids.is_empty() {
        for folder_id in skill_project_ids {
            let folder = FolderRef {
                space_id: space_id.clone(),
                folder_id,
            };
            let Ok(proj_scope) = scope.clone().restrict_to_project(&folder) else {
                continue;
            };
            match corpus::record_folder_origin(call, &proj_scope, &folder, Some(folder.clone()))
                .await
            {
                Ok(()) => {
                    call.record_skill_project_witness(&folder)?;
                }
                Err(err) if corpus::hidden(&err) => {}
                Err(err) => return Err(err),
            }
        }
        return Ok(());
    }
    if let Some(projects) = call.auth.confined_projects_in_space(space_id) {
        for folder_id in projects {
            let folder = FolderRef {
                space_id: space_id.clone(),
                folder_id,
            };
            let Ok(proj_scope) = scope.clone().restrict_to_project(&folder) else {
                continue;
            };
            match corpus::record_folder_origin(call, &proj_scope, &folder, Some(folder.clone()))
                .await
            {
                Ok(()) => {}
                Err(err) if corpus::hidden(&err) => {}
                Err(err) => return Err(err),
            }
        }
    } else {
        match corpus::record_space_origin(call, &scope).await {
            Ok(()) => {}
            Err(err) if corpus::hidden(&err) => {}
            Err(err) => return Err(err),
        }
    }
    Ok(())
}

async fn list(call: &mut ToolCallContext<'_>, args: ListArgs) -> Result<Value, PortError> {
    list_with_project(call, args, None).await
}

async fn list_with_project(
    call: &mut ToolCallContext<'_>,
    args: ListArgs,
    project_ref: Option<&FolderRef>,
) -> Result<Value, PortError> {
    let view = args.view.unwrap_or(View::Runtime);
    let external = matches!(call.target, EgressTarget::ExternalMcp);
    let include_muted = external && args.include_muted.unwrap_or(view == View::Authoring);
    let limit = usize::from(args.limit.unwrap_or(DEFAULT_LIST_LIMIT as u16));
    let filter_kind = args.kind.map(AbilityKind::from);
    let needle = args.q.as_deref().map(str::to_lowercase);
    let system_only = args.scope == Some(ScopeFilter::System) && view == View::Authoring;
    let skip_foreign_spaces = !external
        && matches!(
            args.scope,
            Some(ScopeFilter::System | ScopeFilter::Instance)
        );

    let mutes = call
        .registry
        .control
        .list_ability_mutes(call.account())
        .await?;
    let (
        candidates,
        resolved_project,
        explicit_resolved_space,
        mut space_cache,
        scanned_foreign_skill_spaces,
    ) = collect_candidates(
        call,
        args.space.as_deref(),
        args.project.as_deref(),
        project_ref,
        args.session.as_ref(),
        system_only,
        view == View::Authoring && args.project.is_none() && project_ref.is_none(),
        skip_foreign_spaces,
    )
    .await?;

    let mut foreign_observed = resolved_project
        .as_ref()
        .is_some_and(|p| is_foreign_non_instance(call, &p.space_id))
        || explicit_resolved_space
            .as_ref()
            .is_some_and(|s| is_foreign_non_instance(call, s))
        || !scanned_foreign_skill_spaces.is_empty();

    let mut best_prec: BTreeMap<(u8, String), (u8, bool)> = BTreeMap::new();
    let eligible: Vec<(AbilitySummary, bool)> = candidates
        .into_iter()
        .filter_map(|item| {
            let muted = mutes.contains(&item.reference.identity);
            if let Some(kind) = filter_kind
                && item.kind != kind
            {
                return None;
            }
            if view == View::Runtime {
                if !item.healthy || item.lifecycle != Lifecycle::Active {
                    return None;
                }
                if !muted {
                    let key = (
                        match item.kind {
                            AbilityKind::Role => 0_u8,
                            AbilityKind::Skill => 1_u8,
                        },
                        item.name.clone(),
                    );
                    let prec = item.reference.scope.precedence();
                    let is_foreign = item.metadata.as_ref().is_some_and(|meta| {
                        is_foreign_non_instance(call, &meta.reference().space_id)
                    });
                    best_prec
                        .entry(key)
                        .and_modify(|(best, has_foreign)| {
                            if prec < *best {
                                *best = prec;
                                *has_foreign = is_foreign;
                            } else if prec == *best {
                                *has_foreign |= is_foreign;
                            }
                        })
                        .or_insert((prec, is_foreign));
                }
            }
            if muted && !include_muted {
                return None;
            }
            Some((item, muted))
        })
        .collect();

    let mut seen = BTreeSet::new();
    let mut items: Vec<(AbilitySummary, bool)> = Vec::new();
    for (item, muted) in eligible {
        let matches_scope = args
            .scope
            .is_none_or(|scope_filter| scope_matches_filter(&item.reference.scope, scope_filter));
        if view == View::Runtime && !muted {
            let key = (
                match item.kind {
                    AbilityKind::Role => 0_u8,
                    AbilityKind::Skill => 1_u8,
                },
                item.name.clone(),
            );
            if let Some(&(best, has_foreign)) = best_prec.get(&key)
                && best != item.reference.scope.precedence()
            {
                let item_is_foreign = item
                    .metadata
                    .as_ref()
                    .is_some_and(|meta| is_foreign_non_instance(call, &meta.reference().space_id));
                if matches_scope
                    && has_foreign
                    && (item_is_foreign
                        || needle.as_deref().is_none_or(|q| {
                            item.name.to_lowercase().contains(q)
                                || item
                                    .description
                                    .as_deref()
                                    .is_some_and(|d| d.to_lowercase().contains(q))
                        }))
                {
                    foreign_observed = true;
                }
                continue;
            }
        }
        if !matches_scope {
            continue;
        }
        if let Some(q) = &needle {
            if item
                .metadata
                .as_ref()
                .is_some_and(|meta| is_foreign_non_instance(call, &meta.reference().space_id))
            {
                foreign_observed = true;
            }
            let name_match = item.name.to_lowercase().contains(q);
            let desc_match = item
                .description
                .as_deref()
                .is_some_and(|d| d.to_lowercase().contains(q));
            if !name_match && !desc_match {
                continue;
            }
        }
        if view != View::Runtime || seen.insert(item.reference.identity.clone()) {
            items.push((item, muted));
        }
    }
    items.sort_by_cached_key(|(a, _)| {
        (
            a.reference.scope.precedence(),
            a.name.clone(),
            a.reference.identity.mute_key(),
        )
    });
    items.truncate(limit);

    let outcome: Result<Value, PortError> = async {
        if !external {
            if let Some(proj) = &resolved_project
                && is_foreign_non_instance(call, &proj.space_id)
            {
                record_foreign_space_witness(call, &mut space_cache, &proj.space_id, Some(proj))
                    .await?;
            } else if let Some(space_id) = &explicit_resolved_space
                && is_foreign_non_instance(call, space_id)
            {
                record_foreign_space_witness(call, &mut space_cache, space_id, None).await?;
            }
            if foreign_observed {
                for space_id in &scanned_foreign_skill_spaces {
                    record_foreign_space_witness(call, &mut space_cache, space_id, None).await?;
                }
            }
        }
        let mut rendered = Vec::with_capacity(items.len());
        for (item, muted) in items {
            if let Some(meta) = &item.metadata {
                let space_id = &meta.reference().space_id;
                let scope = match space_cache.get(space_id) {
                    Some(Some(cached)) => cached.clone(),
                    _ => {
                        let fetched = session::space(call, space_id).await?;
                        space_cache.insert(space_id.clone(), Some(fetched.clone()));
                        fetched
                    }
                };
                corpus::note_metadata(call, &scope, meta).await?;
                if is_foreign_non_instance(call, &meta.reference().space_id) {
                    foreign_observed = true;
                }
            } else if matches!(item.reference.identity, AbilityIdentity::System { .. })
                && !record_omitted_skill_metadata(call, &item).await?
            {
                continue;
            }
            let mut row = json!({
                "ref": item.reference.identity.mute_key(),
                "versionToken": item.reference.revision,
                "kind": kind_name(item.kind),
                "name": item.name,
                "description": item.description,
                "scope": scope_json(&item.reference.scope),
                "muted": muted,
                "healthy": item.healthy,
                "editable": is_editable(call, &item),
                "skills": item.skill_links.iter().map(format_skill_link_json).collect::<Vec<_>>(),
            });
            if let AbilityIdentity::Note { note } = &item.reference.identity {
                row["noteId"] = json!(note.note_id);
                row["spaceId"] = json!(note.space_id);
            }
            rendered.push(row);
        }
        Ok(json!({ "items": rendered }))
    }
    .await;
    if foreign_observed {
        call.commit_external_read();
    }

    outcome
}

pub(super) async fn parse_explicit_identity(
    call: &ToolCallContext<'_>,
    raw: &str,
) -> Result<Option<AbilityIdentity>, PortError> {
    parse_explicit_identity_scoped(call, raw, None)
        .await
        .map(|(identity, _)| identity)
}

async fn parse_explicit_identity_scoped(
    call: &ToolCallContext<'_>,
    raw: &str,
    scoped_space: Option<&SpaceId>,
) -> Result<(Option<AbilityIdentity>, Vec<SpaceId>), PortError> {
    let trimmed = raw.trim();
    if let Ok(identity) = AbilityIdentity::parse_mute_key(trimmed) {
        return Ok((Some(identity), Vec::new()));
    }
    if let Ok(note_id) = NoteId::parse_v1(trimmed) {
        if let Some(space_id) = scoped_space {
            let mut probed_foreign = Vec::new();
            if is_foreign_non_instance(call, space_id) {
                probed_foreign.push(space_id.clone());
            }
            match call
                .registry
                .catalog
                .note(
                    call.account().with_preflight_taint(),
                    NoteRef {
                        space_id: space_id.clone(),
                        note_id: note_id.clone(),
                    },
                )
                .await
            {
                Ok(found) if found.facts.class == DocClass::Skill => {
                    return Ok((
                        Some(AbilityIdentity::Note {
                            note: found.reference,
                        }),
                        probed_foreign,
                    ));
                }
                Ok(_) => {}
                Err(err) if corpus::hidden(&err) => {}
                Err(err) => return Err(err),
            }
            // Instance abilities remain inherited inside any explicit Space or
            // Project scope, so bare NoteId lookup falls back to Instance Space.
            if let Some(instance_space) = call.auth.instance_space()
                && instance_space != space_id
            {
                match call
                    .registry
                    .catalog
                    .note(
                        call.account().with_preflight_taint(),
                        NoteRef {
                            space_id: instance_space.clone(),
                            note_id,
                        },
                    )
                    .await
                {
                    Ok(found) if found.facts.class == DocClass::Skill => {
                        return Ok((
                            Some(AbilityIdentity::Note {
                                note: found.reference,
                            }),
                            probed_foreign,
                        ));
                    }
                    Ok(_) => return Ok((None, probed_foreign)),
                    Err(err) if corpus::hidden(&err) => return Ok((None, probed_foreign)),
                    Err(err) => return Err(err),
                }
            }
            return Ok((None, probed_foreign));
        }
        let probed_foreign_skills: Vec<SpaceId> = call
            .auth
            .spaces()
            .iter()
            .filter(|&(sid, grant)| {
                is_foreign_non_instance(call, sid) && grant.read_classes.contains(&DocClass::Skill)
            })
            .map(|(sid, _)| sid.clone())
            .collect();
        match call
            .registry
            .catalog
            .locate_note(call.account(), note_id)
            .await
        {
            Ok(located) if located.facts.class == DocClass::Skill => {
                return Ok((
                    Some(AbilityIdentity::Note {
                        note: located.reference,
                    }),
                    probed_foreign_skills,
                ));
            }
            Ok(_) => return Ok((None, probed_foreign_skills)),
            Err(err) if corpus::hidden(&err) => return Ok((None, probed_foreign_skills)),
            Err(err) => {
                if !probed_foreign_skills.is_empty() {
                    call.commit_external_read();
                    let mut cache = std::collections::HashMap::new();
                    witness_foreign_probe_error(
                        call,
                        &mut cache,
                        None,
                        None,
                        &probed_foreign_skills,
                    )
                    .await;
                }
                return Err(err);
            }
        }
    }
    Ok((None, Vec::new()))
}

struct ResolvedAbility {
    summary: AbilitySummary,
    muted: bool,
    project: Option<FolderRef>,
    explicit_space: Option<SpaceId>,
    scanned_foreign_skill_spaces: Vec<SpaceId>,
    foreign_observed: bool,
}

#[allow(clippy::too_many_arguments)]
async fn resolve_ability(
    call: &ToolCallContext<'_>,
    selector: &str,
    expected_kind: Option<AbilityKind>,
    explicit_space: Option<&str>,
    explicit_project: Option<&str>,
    project_ref: Option<&FolderRef>,
    episode: Option<&EpisodeId>,
    allow_muted: bool,
) -> Result<ResolvedAbility, PortError> {
    let trimmed = selector.trim();
    let explicit_syntax = trimmed.starts_with("note:") || trimmed.starts_with("system:");
    if explicit_syntax && AbilityIdentity::parse_mute_key(trimmed).is_err() {
        return Err(invalid(ValidationReason::InvalidId));
    }
    if !explicit_syntax && NoteId::parse_v1(trimmed).is_err() {
        let _ = normalize_ability_name(trimmed)?;
    }
    let mutes = call
        .registry
        .control
        .list_ability_mutes(call.account())
        .await?;
    let project = match project_ref {
        Some(proj) => Some(proj.clone()),
        None => session::selected_project(call, explicit_project, episode).await?,
    };
    let mut space_cache: std::collections::HashMap<SpaceId, Option<SpaceContext>> =
        std::collections::HashMap::new();
    let explicit_space_id = match explicit_space {
        Some(sp) => {
            let resolved = match session::resolve_space(call, sp).await {
                Ok(resolved) => resolved,
                Err(err) => {
                    if project
                        .as_ref()
                        .is_some_and(|p| is_foreign_non_instance(call, &p.space_id))
                    {
                        call.commit_external_read();
                        witness_foreign_probe_error(
                            call,
                            &mut space_cache,
                            project.as_ref(),
                            None,
                            &[],
                        )
                        .await;
                    }
                    return Err(err);
                }
            };
            let space_id = resolved.scope().space_id.clone();
            space_cache.insert(space_id.clone(), Some(resolved));
            if let Some(proj) = &project
                && proj.space_id != space_id
            {
                if is_foreign_non_instance(call, &proj.space_id)
                    || is_foreign_non_instance(call, &space_id)
                {
                    call.commit_external_read();
                    witness_foreign_probe_error(
                        call,
                        &mut space_cache,
                        Some(proj),
                        Some(&space_id),
                        &[],
                    )
                    .await;
                }
                return Err(invalid(ValidationReason::ScopeMismatch));
            }
            Some(space_id)
        }
        None => None,
    };
    let scoped_space = explicit_space_id
        .as_ref()
        .or_else(|| project.as_ref().map(|p| &p.space_id));

    let (explicit_identity, probed_foreign_bare_spaces) =
        match parse_explicit_identity_scoped(call, selector, scoped_space).await {
            Ok(parsed) => parsed,
            Err(err) => {
                if project
                    .as_ref()
                    .is_some_and(|p| is_foreign_non_instance(call, &p.space_id))
                    || explicit_space_id
                        .as_ref()
                        .is_some_and(|s| is_foreign_non_instance(call, s))
                {
                    call.commit_external_read();
                    witness_foreign_probe_error(
                        call,
                        &mut space_cache,
                        project.as_ref(),
                        explicit_space_id.as_ref(),
                        &[],
                    )
                    .await;
                }
                return Err(err);
            }
        };

    if let Some(identity) = explicit_identity {
        let mut explicit_foreign_spaces = probed_foreign_bare_spaces.clone();
        if let AbilityIdentity::Note { note } = &identity
            && is_foreign_non_instance(call, &note.space_id)
            && !explicit_foreign_spaces.contains(&note.space_id)
        {
            explicit_foreign_spaces.push(note.space_id.clone());
        }
        let explicit_foreign = !explicit_foreign_spaces.is_empty()
            || project
                .as_ref()
                .is_some_and(|p| is_foreign_non_instance(call, &p.space_id))
            || explicit_space_id
                .as_ref()
                .is_some_and(|s| is_foreign_non_instance(call, s));
        let outcome: Result<ResolvedAbility, PortError> = async {
            if matches!(identity, AbilityIdentity::System { .. })
                && !in_app_allows_system_abilities(call)
            {
                return Err(invalid(ValidationReason::ClassEgressForbidden));
            }
            let muted = mutes.contains(&identity);
            if muted && !allow_muted {
                return Err(DomainError::ResourceNotFound.into());
            }
            let summary = call
                .registry
                .catalog
                .ability_summary(call.account(), identity)
                .await?;
            if let Some(meta) = &summary.metadata {
                call.record_external_note_metadata(meta.clone());
            } else if let Some(note) = summary.reference.note_ref() {
                call.record_external_space(note.space_id.clone());
            }
            if let Some(kind) = expected_kind
                && summary.kind != kind
            {
                return Err(DomainError::ResourceNotFound.into());
            }
            if let Some(target_space) = &explicit_space_id {
                let in_target_space = match &summary.reference.scope {
                    AbilityScope::Project(owner_project) => &owner_project.space_id == target_space,
                    AbilityScope::Space(owner_space) => owner_space == target_space,
                    AbilityScope::Instance | AbilityScope::System => true,
                };
                if !in_target_space {
                    return Err(DomainError::ResourceNotFound.into());
                }
            }
            if let Some(target_project) = &project {
                let in_target_project = match &summary.reference.scope {
                    AbilityScope::Project(owner_project) => owner_project == target_project,
                    AbilityScope::Space(owner_space) => owner_space == &target_project.space_id,
                    AbilityScope::Instance | AbilityScope::System => true,
                };
                if !in_target_project {
                    return Err(DomainError::ResourceNotFound.into());
                }
            }
            if !allow_muted {
                validate_summary(&summary, summary.kind)?;
                if matches!(&summary.reference.scope, AbilityScope::Project(_)) && project.is_none()
                {
                    return Err(DomainError::ResourceNotFound.into());
                }
            }
            Ok(ResolvedAbility {
                summary,
                muted,
                project: project.clone(),
                explicit_space: explicit_space_id.clone(),
                scanned_foreign_skill_spaces: probed_foreign_bare_spaces.clone(),
                foreign_observed: explicit_foreign,
            })
        }
        .await;
        if outcome.is_err() && explicit_foreign {
            call.commit_external_read();
            witness_foreign_probe_error(
                call,
                &mut space_cache,
                project.as_ref(),
                explicit_space_id.as_ref(),
                &explicit_foreign_spaces,
            )
            .await;
        }
        return outcome;
    }

    let wanted = normalize_ability_name(selector)?;
    let (
        candidates,
        project,
        explicit_resolved_space,
        mut scan_space_cache,
        mut scanned_foreign_skill_spaces,
    ) = collect_candidates(
        call,
        explicit_space,
        explicit_project,
        project.as_ref(),
        episode,
        false,
        false,
        false,
    )
    .await?;
    for space_id in probed_foreign_bare_spaces {
        if !scanned_foreign_skill_spaces.contains(&space_id) {
            scanned_foreign_skill_spaces.push(space_id);
        }
    }
    let target_foreign = !scanned_foreign_skill_spaces.is_empty()
        || project
            .as_ref()
            .is_some_and(|p| is_foreign_non_instance(call, &p.space_id))
        || explicit_resolved_space
            .as_ref()
            .is_some_and(|s| is_foreign_non_instance(call, s));
    let inspected_foreign = candidates.iter().any(|item| {
        item.metadata
            .as_ref()
            .is_some_and(|meta| is_foreign_non_instance(call, &meta.reference().space_id))
    });
    let foreign_name_matched = candidates.iter().any(|item| {
        item.name == wanted
            && item
                .metadata
                .as_ref()
                .is_some_and(|meta| is_foreign_non_instance(call, &meta.reference().space_id))
    });
    let matches: Vec<AbilitySummary> = candidates
        .into_iter()
        .filter(|item| {
            item.name == wanted
                && expected_kind.is_none_or(|kind| item.kind == kind)
                && (allow_muted || (item.healthy && item.lifecycle == Lifecycle::Active))
                && (allow_muted || !mutes.contains(&item.reference.identity))
                && (allow_muted
                    || match &item.reference.scope {
                        AbilityScope::Project(owner_project) => {
                            project.as_ref() == Some(owner_project)
                        }
                        _ => true,
                    })
        })
        .collect();
    let Some(best_prec) = matches
        .iter()
        .map(|item| item.reference.scope.precedence())
        .min()
    else {
        if target_foreign || inspected_foreign || !scanned_foreign_skill_spaces.is_empty() {
            call.commit_external_read();
            witness_foreign_probe_error(
                call,
                &mut scan_space_cache,
                project.as_ref(),
                explicit_resolved_space.as_ref(),
                &scanned_foreign_skill_spaces,
            )
            .await;
        }
        return Err(DomainError::ResourceNotFound.into());
    };
    let mut best_matches = Vec::new();
    let mut seen_ids = BTreeSet::new();
    for item in matches {
        if item.reference.scope.precedence() == best_prec
            && seen_ids.insert(item.reference.identity.clone())
        {
            best_matches.push(item);
        }
    }
    if best_matches.len() > 1 {
        let mut collision_foreign_spaces = scanned_foreign_skill_spaces.clone();
        for item in &best_matches {
            if let Some(note) = item.reference.note_ref()
                && is_foreign_non_instance(call, &note.space_id)
                && !collision_foreign_spaces.contains(&note.space_id)
            {
                collision_foreign_spaces.push(note.space_id.clone());
            }
        }
        if target_foreign || foreign_name_matched || !collision_foreign_spaces.is_empty() {
            call.commit_external_read();
            witness_foreign_probe_error(
                call,
                &mut scan_space_cache,
                project.as_ref(),
                explicit_resolved_space.as_ref(),
                &collision_foreign_spaces,
            )
            .await;
        }
        return Err(invalid(ValidationReason::InvalidState));
    }
    let best = best_matches
        .into_iter()
        .next()
        .ok_or(DomainError::ResourceNotFound)?;
    if let Some(meta) = &best.metadata {
        call.record_external_note_metadata(meta.clone());
    } else if let Some(note) = best.reference.note_ref() {
        call.record_external_space(note.space_id.clone());
    }
    let muted = mutes.contains(&best.reference.identity);
    let foreign_observed =
        target_foreign || foreign_name_matched || !scanned_foreign_skill_spaces.is_empty();
    Ok(ResolvedAbility {
        summary: best,
        muted,
        project,
        explicit_space: explicit_resolved_space,
        scanned_foreign_skill_spaces,
        foreign_observed,
    })
}

async fn read_ability_body(
    call: &mut ToolCallContext<'_>,
    summary: &AbilitySummary,
) -> Result<(String, bool), PortError> {
    match &summary.reference.identity {
        AbilityIdentity::System { .. } => {
            let builtin = read_system_ability(&call.account(), &summary.reference)?;
            let text = if matches!(call.target, EgressTarget::ExternalMcp) {
                builtin.text().to_owned()
            } else {
                let Some(iap) = call.auth.in_app_provider() else {
                    return Err(invalid(ValidationReason::ClassEgressForbidden));
                };
                if !iap.primary_classes.contains(&DocClass::Skill) {
                    return Err(invalid(ValidationReason::ClassEgressForbidden));
                }
                let primary_ctx = session::space(call, &iap.primary_space).await?;
                let sel = call
                    .provider_selection(&primary_ctx, iap.primary_project.clone())
                    .await?
                    .ok_or_else(|| invalid(ValidationReason::ClassEgressForbidden))?;
                let fenced =
                    notarium_core::classes::ClassEgressFence::system_ability(builtin, &sel.policy)?;
                fenced.text().to_owned()
            };
            call.record_system_ability()?;
            Ok((text, false))
        }
        AbilityIdentity::Note { note } => {
            let ctx = session::space(call, &note.space_id).await?;
            let snapshot = call
                .registry
                .engine
                .get_note(
                    ctx.with_preflight_taint(),
                    GetNote {
                        note: note.note_id.clone(),
                        revision: Some(summary.reference.revision.clone()),
                        causal: CausalBasis::Await(Default::default()),
                    },
                )
                .await?;
            if snapshot.document.reference() != note
                || snapshot.document.revision() != &summary.reference.revision
                || snapshot.document.class() != DocClass::Skill
                || snapshot.document.lifecycle() != Lifecycle::Active
            {
                return Err(DomainError::ResourceNotFound.into());
            }
            let carrier_text = corpus::note_document(call, &ctx, &snapshot.document).await?;
            let foreign = is_foreign_non_instance(call, &note.space_id);
            if foreign {
                call.commit_external_read();
            }
            if !matches!(call.target, EgressTarget::ExternalMcp)
                && carrier_text.len() > MAX_IN_APP_BODY_BYTES
            {
                return Err(invalid(ValidationReason::BudgetExceeded));
            }
            let carrier = Carrier::scan(&carrier_text)?;
            let raw_body =
                carrier_text[carrier.body.start()..carrier.body.end()].trim_start_matches('\n');
            let body = raw_body.strip_suffix('\n').unwrap_or(raw_body).to_owned();
            Ok((body, foreign))
        }
    }
}

async fn record_omitted_skill_metadata(
    call: &mut ToolCallContext<'_>,
    skill: &AbilitySummary,
) -> Result<bool, PortError> {
    match &skill.reference.identity {
        AbilityIdentity::System { .. } => {
            if !in_app_allows_system_abilities(call) {
                return Ok(false);
            }
            let builtin = read_system_ability(&call.account(), &skill.reference)?;
            if !matches!(call.target, EgressTarget::ExternalMcp) {
                let Some(iap) = call.auth.in_app_provider() else {
                    return Ok(false);
                };
                let primary_ctx = session::space(call, &iap.primary_space).await?;
                let Some(sel) = call
                    .provider_selection(&primary_ctx, iap.primary_project.clone())
                    .await?
                else {
                    return Ok(false);
                };
                if notarium_core::classes::ClassEgressFence::system_ability(builtin, &sel.policy)
                    .is_err()
                {
                    return Ok(false);
                }
            }
            call.record_system_ability()?;
            Ok(true)
        }
        AbilityIdentity::Note { note } => {
            let Some(meta) = &skill.metadata else {
                return Ok(false);
            };
            let ctx = match session::space(call, &note.space_id).await {
                Ok(ctx) => ctx,
                Err(err) if corpus::hidden(&err) => return Ok(false),
                Err(err) => return Err(err),
            };
            match corpus::note_metadata(call, &ctx, meta).await {
                Ok(()) => Ok(true),
                Err(err) if corpus::hidden(&err) => Ok(false),
                Err(err) => Err(err),
            }
        }
    }
}

async fn get(call: &mut ToolCallContext<'_>, args: GetArgs) -> Result<Value, PortError> {
    let allow_muted = matches!(call.target, EgressTarget::ExternalMcp);
    let resolved = resolve_ability(
        call,
        &args.reference,
        None,
        args.space.as_deref(),
        args.project.as_deref(),
        None,
        args.session.as_ref(),
        allow_muted,
    )
    .await?;
    let summary = resolved.summary;
    let muted = resolved.muted;
    let mut foreign = resolved.foreign_observed
        || resolved
            .project
            .as_ref()
            .is_some_and(|p| is_foreign_non_instance(call, &p.space_id))
        || resolved
            .explicit_space
            .as_ref()
            .is_some_and(|s| is_foreign_non_instance(call, s));
    let outcome: Result<Value, PortError> = async {
        let mut space_cache = std::collections::HashMap::new();
        if let Some(proj) = &resolved.project {
            record_foreign_space_witness(call, &mut space_cache, &proj.space_id, Some(proj))
                .await?;
        } else if let Some(space_id) = &resolved.explicit_space {
            record_foreign_space_witness(call, &mut space_cache, space_id, None).await?;
        }
        if foreign {
            for space_id in &resolved.scanned_foreign_skill_spaces {
                record_foreign_space_witness(call, &mut space_cache, space_id, None).await?;
            }
        }
        let (instructions, body_foreign) = read_ability_body(call, &summary).await?;
        foreign |= body_foreign;
        let mut payload = json!({
            "ref": summary.reference.identity.mute_key(),
            "versionToken": summary.reference.revision,
            "kind": kind_name(summary.kind),
            "name": summary.name,
            "description": summary.description,
            "scope": scope_json(&summary.reference.scope),
            "muted": muted,
            "healthy": summary.healthy,
            "editable": is_editable(call, &summary),
            "skills": summary.skill_links.iter().map(format_skill_link_json).collect::<Vec<_>>(),
            "instructions": instructions,
        });
        if let AbilityIdentity::Note { note } = &summary.reference.identity {
            payload["noteId"] = json!(note.note_id);
            payload["spaceId"] = json!(note.space_id);
        }
        Ok(payload)
    }
    .await;
    if foreign {
        call.commit_external_read();
    }
    outcome
}

pub(super) async fn resolve_attached_skills_with<A, F, Fut>(
    catalog: &dyn notarium_core::ports::ControlCatalogPort,
    account: A,
    instance_space: Option<&SpaceId>,
    allow_system: bool,
    mut space_ctx: F,
    role: &AbilitySummary,
    mutes: &BTreeSet<AbilityIdentity>,
) -> Result<Vec<AbilitySummary>, PortError>
where
    A: Fn() -> AccountContext,
    F: FnMut(&SpaceId) -> Fut,
    Fut: std::future::Future<Output = Result<SpaceContext, PortError>>,
{
    if role.skill_links.is_empty() {
        return Ok(Vec::new());
    }
    let mut slug_pool: Option<Vec<AbilitySummary>> = None;
    let mut out = Vec::with_capacity(role.skill_links.len());
    let mut seen = BTreeSet::new();
    for link in &role.skill_links {
        let resolved = match link {
            AbilitySkillLink::System(name) => {
                if !allow_system {
                    continue;
                }
                let id = AbilityIdentity::System { name: name.clone() };
                if mutes.contains(&id) {
                    continue;
                }
                match catalog.ability_summary(account(), id).await {
                    Ok(summary) => Some(summary),
                    Err(err) if corpus::hidden(&err) => None,
                    Err(err) => return Err(err),
                }
            }
            AbilitySkillLink::Note { space_id, note_id } => {
                let mut spaces = Vec::new();
                if let Some(space) = space_id {
                    spaces.push(space.clone());
                } else {
                    match &role.reference.scope {
                        AbilityScope::Project(p) => spaces.push(p.space_id.clone()),
                        AbilityScope::Space(s) => spaces.push(s.clone()),
                        AbilityScope::Instance | AbilityScope::System => {}
                    }
                    if let Some(inst) = instance_space
                        && !spaces.contains(inst)
                    {
                        spaces.push(inst.clone());
                    }
                }
                let mut found = None;
                for space in spaces {
                    let id = AbilityIdentity::Note {
                        note: NoteRef {
                            space_id: space,
                            note_id: note_id.clone(),
                        },
                    };
                    if mutes.contains(&id) {
                        break;
                    }
                    match catalog.ability_summary(account(), id).await {
                        Ok(summary) => {
                            found = Some(summary);
                            break;
                        }
                        Err(err) if corpus::hidden(&err) => continue,
                        Err(err) => return Err(err),
                    }
                }
                found
            }
            AbilitySkillLink::Slug(slug) => {
                let pool = match &slug_pool {
                    Some(pool) => pool,
                    None => {
                        let mut items = Vec::new();
                        if allow_system {
                            items.extend(list_system_abilities(&account()));
                        }
                        if role.reference.scope.can_attach(&AbilityScope::Instance)
                            && let Some(instance_id) = instance_space
                        {
                            match space_ctx(instance_id).await {
                                Ok(ctx) => match catalog.list_space_abilities(ctx, None).await {
                                    Ok(found) => items.extend(found),
                                    Err(err) if corpus::hidden(&err) => {}
                                    Err(err) => return Err(err),
                                },
                                Err(err) if corpus::hidden(&err) => {}
                                Err(err) => return Err(err),
                            }
                        }
                        let role_target = match &role.reference.scope {
                            AbilityScope::Space(space_id) => Some((space_id.clone(), None)),
                            AbilityScope::Project(proj) => {
                                Some((proj.space_id.clone(), Some(proj.folder_id.clone())))
                            }
                            AbilityScope::System | AbilityScope::Instance => None,
                        };
                        if let Some((space_id, proj_folder)) = role_target {
                            match space_ctx(&space_id).await {
                                Ok(ctx) => {
                                    match catalog.list_space_abilities(ctx, proj_folder).await {
                                        Ok(found) => items.extend(found),
                                        Err(err) if corpus::hidden(&err) => {}
                                        Err(err) => return Err(err),
                                    }
                                }
                                Err(err) if corpus::hidden(&err) => {}
                                Err(err) => return Err(err),
                            }
                        }
                        slug_pool.insert(items)
                    }
                };
                let unmuted_refs: Vec<&AbilitySummary> = pool
                    .iter()
                    .filter(|cand| !mutes.contains(&cand.reference.identity))
                    .collect();
                let winners =
                    notarium_core::ports::select_best_slug_matches(role, slug, &unmuted_refs);
                if winners.len() > 1 {
                    return Err(invalid(ValidationReason::InvalidState));
                }
                winners.into_iter().next().cloned()
            }
        };
        let Some(skill) = resolved else {
            continue;
        };
        if validate_summary(&skill, AbilityKind::Skill).is_err()
            || !role.reference.scope.can_attach(&skill.reference.scope)
            || mutes.contains(&skill.reference.identity)
        {
            continue;
        }
        if seen.insert(skill.reference.identity.clone()) {
            out.push(skill);
            if out.len() >= MAX_ATTACHED_SKILLS {
                break;
            }
        }
    }
    Ok(out)
}

async fn resolve_attached_skills(
    call: &ToolCallContext<'_>,
    role: &AbilitySummary,
    mutes: &BTreeSet<AbilityIdentity>,
) -> Result<Vec<AbilitySummary>, PortError> {
    resolve_attached_skills_with(
        call.registry.catalog.as_ref(),
        || call.account(),
        call.auth.instance_space(),
        in_app_allows_system_abilities(call),
        |space_id| {
            let space_id = space_id.clone();
            async move {
                Ok(session::space(call, &space_id)
                    .await?
                    .with_preflight_taint())
            }
        },
        role,
        mutes,
    )
    .await
}

async fn pack_attached_skills(
    call: &mut ToolCallContext<'_>,
    attached: Vec<AbilitySummary>,
    budget_tokens: usize,
    used_tokens: &mut usize,
    foreign_observed: &mut bool,
) -> Result<(Vec<Value>, Vec<Value>), PortError> {
    let mut loaded_skills = Vec::new();
    let mut omitted_skills = Vec::new();
    for skill in attached {
        let checkpoint = call.egress_checkpoint();
        match read_ability_body(call, &skill).await {
            Ok((skill_body, skill_foreign)) => {
                let skill_tokens = estimate_conservative_tokens(&skill_body);
                if used_tokens.saturating_add(skill_tokens) <= budget_tokens {
                    *used_tokens = used_tokens.saturating_add(skill_tokens);
                    *foreign_observed |= skill_foreign;
                    loaded_skills.push(json!({
                        "ref": skill.reference.identity.mute_key(),
                        "versionToken": skill.reference.revision,
                        "name": skill.name,
                        "description": skill.description,
                        "scope": scope_json(&skill.reference.scope),
                        "instructions": skill_body,
                    }));
                } else {
                    call.rollback_egress(checkpoint);
                    if record_omitted_skill_metadata(call, &skill).await? {
                        *foreign_observed |= skill_foreign;
                        omitted_skills.push(json!({
                            "ref": skill.reference.identity.mute_key(),
                            "name": skill.name,
                            "description": skill.description,
                            "scope": scope_json(&skill.reference.scope),
                        }));
                    }
                }
            }
            Err(err) if corpus::hidden(&err) => {
                call.rollback_egress(checkpoint);
            }
            Err(err) => return Err(err),
        }
    }
    Ok((loaded_skills, omitted_skills))
}

async fn use_ability(
    call: &mut ToolCallContext<'_>,
    tool: ToolName,
    args: UseArgs,
) -> Result<Value, PortError> {
    let kind = if tool == ToolName::UseRole {
        AbilityKind::Role
    } else {
        AbilityKind::Skill
    };
    let selector = match kind {
        AbilityKind::Role => args.role.or(args.name).or(args.reference),
        AbilityKind::Skill => args.skill.or(args.name).or(args.reference),
    }
    .ok_or_else(|| invalid(ValidationReason::InvalidQuery))?;

    let budget_tokens = args
        .budget_tokens
        .map(|v| v as usize)
        .unwrap_or(DEFAULT_ACTIVATION_TOKENS);
    if !(100..=MAX_ACTIVATION_TOKENS).contains(&budget_tokens) {
        return Err(invalid(ValidationReason::InvalidLimit));
    }

    if kind == AbilityKind::Role
        && let Some(episode_id) = &args.session
        && !matches!(
            call.auth.kind(),
            PrincipalKind::AgentRun(_) | PrincipalKind::Keeper(_)
        )
        && let Some(saved) = call
            .lookup_journal::<RoleBindPlan>("bind-episode-role")
            .await?
    {
        replay_bind_episode_role(call, episode_id, &saved, true).await?;
        let payload = replay_pinned_role_payload(call, &saved, Some(budget_tokens), false)
            .await
            .map_err(|err| {
                if !saved.already_active
                    && !matches!(err, PortError::Domain(DomainError::ResourceNotFound))
                {
                    super::note_tools::post_commit_error("notarium.mcp.use-role.v1", err)
                } else {
                    err
                }
            })?
            .ok_or(DomainError::ResourceNotFound)?;
        return Ok(payload);
    }

    let resolved = resolve_ability(
        call,
        &selector,
        Some(kind),
        args.space.as_deref(),
        args.project.as_deref(),
        None,
        args.session.as_ref(),
        false,
    )
    .await?;
    let summary = resolved.summary;
    let project = resolved.project;

    let mut foreign_observed = resolved.foreign_observed
        || project
            .as_ref()
            .is_some_and(|p| is_foreign_non_instance(call, &p.space_id))
        || resolved
            .explicit_space
            .as_ref()
            .is_some_and(|s| is_foreign_non_instance(call, s));
    let outcome: Result<Value, PortError> = async {
        let mut space_cache = std::collections::HashMap::new();
        if let Some(proj) = &project {
            record_foreign_space_witness(call, &mut space_cache, &proj.space_id, Some(proj))
                .await?;
        } else if let Some(space_id) = &resolved.explicit_space {
            record_foreign_space_witness(call, &mut space_cache, space_id, None).await?;
        }
        if foreign_observed {
            for space_id in &resolved.scanned_foreign_skill_spaces {
                record_foreign_space_witness(call, &mut space_cache, space_id, None).await?;
            }
        }
        let (instructions, body_foreign) = read_ability_body(call, &summary).await?;
        foreign_observed |= body_foreign;
        let mut used_tokens = estimate_conservative_tokens(&summary.name)
            .saturating_add(
                summary
                    .description
                    .as_deref()
                    .map_or(0, estimate_conservative_tokens),
            )
            .saturating_add(estimate_conservative_tokens(&instructions));
        if used_tokens > budget_tokens {
            return Err(invalid(ValidationReason::BudgetExceeded));
        }

        if kind == AbilityKind::Skill {
            return Ok(json!({
                "ref": summary.reference.identity.mute_key(),
                "versionToken": summary.reference.revision,
                "kind": "skill",
                "name": summary.name,
                "description": summary.description,
                "scope": scope_json(&summary.reference.scope),
                "instructions": instructions,
                "budgetTokens": budget_tokens,
                "usedTokens": used_tokens,
            }));
        }

        let mutes = call
            .registry
            .control
            .list_ability_mutes(call.account())
            .await?;
        let attached = resolve_attached_skills(call, &summary, &mutes).await?;
        let (loaded_skills, omitted_skills) = pack_attached_skills(
            call,
            attached,
            budget_tokens,
            &mut used_tokens,
            &mut foreign_observed,
        )
        .await?;

        if let Some(episode_id) = &args.session
            && !matches!(
                call.auth.kind(),
                PrincipalKind::AgentRun(_) | PrincipalKind::Keeper(_)
            )
        {
            let plan =
                bind_episode_role_from_mcp(call, episode_id, &summary, project.as_ref()).await?;
            if plan.role != summary.reference {
                let payload = replay_pinned_role_payload(call, &plan, Some(budget_tokens), false)
                    .await
                    .map_err(|err| {
                        if !plan.already_active
                            && !matches!(err, PortError::Domain(DomainError::ResourceNotFound))
                        {
                            super::note_tools::post_commit_error("notarium.mcp.use-role.v1", err)
                        } else {
                            err
                        }
                    })?
                    .ok_or(DomainError::ResourceNotFound)?;
                return Ok(payload);
            }
        }

        Ok(json!({
            "ref": summary.reference.identity.mute_key(),
            "versionToken": summary.reference.revision,
            "kind": "role",
            "name": summary.name,
            "description": summary.description,
            "scope": scope_json(&summary.reference.scope),
            "instructions": instructions,
            "skills": loaded_skills,
            "omittedSkills": omitted_skills,
            "budgetTokens": budget_tokens,
            "usedTokens": used_tokens,
        }))
    }
    .await;
    if foreign_observed {
        call.commit_external_read();
    }
    outcome
}

#[derive(Deserialize, Serialize)]
struct RoleBindPlan {
    already_active: bool,
    role: AbilityRef,
    project_hint: Option<FolderRef>,
}

async fn replay_bind_episode_role(
    call: &ToolCallContext<'_>,
    episode_id: &EpisodeId,
    plan: &RoleBindPlan,
    replayed: bool,
) -> Result<(), PortError> {
    if matches!(
        call.auth.kind(),
        PrincipalKind::AgentRun(_) | PrincipalKind::Keeper(_)
    ) || call.auth.chat_audience() == Some(ChatAudience::Shared)
        || call.auth.bearer_scope() == Some(BearerScope::Read)
    {
        return Err(DomainError::AccessDenied.into());
    }
    if call.auth.taint().is_tainted() {
        return Err(DomainError::CrossSpaceTainted.into());
    }
    if let Some(project) = &plan.project_hint {
        call.record_external_space(project.space_id.clone());
    }
    if plan.already_active {
        let _ = call
            .registry
            .control
            .get_episode(call.account(), episode_id.clone())
            .await?;
        return Ok(());
    }
    call.registry
        .control
        .update_episode(
            call.account(),
            AccountMutation {
                identity: call.account_identity(ControlRevision::ZERO, "activate-role-effect", 0),
                input: EpisodeMutation::BindRole(BindEpisodeRole {
                    episode: episode_id.clone(),
                    active_role: plan.role.clone(),
                    project_hint: plan.project_hint.clone(),
                }),
            },
        )
        .await
        .map_err(|err| {
            super::note_tools::batch_operational_error("notarium.mcp.use-role.v1", err, replayed)
        })?;
    call.mark_committed();
    Ok(())
}

async fn bind_episode_role_from_mcp(
    call: &ToolCallContext<'_>,
    episode_id: &EpisodeId,
    summary: &AbilitySummary,
    project: Option<&FolderRef>,
) -> Result<RoleBindPlan, PortError> {
    if matches!(
        call.auth.kind(),
        PrincipalKind::AgentRun(_) | PrincipalKind::Keeper(_)
    ) || call.auth.chat_audience() == Some(ChatAudience::Shared)
        || call.auth.bearer_scope() == Some(BearerScope::Read)
    {
        return Err(DomainError::AccessDenied.into());
    }
    if call.auth.taint().is_tainted() {
        return Err(DomainError::CrossSpaceTainted.into());
    }
    let (plan, plan_replayed) = match call
        .lookup_journal::<RoleBindPlan>("bind-episode-role")
        .await?
    {
        Some(saved) => (saved, true),
        None => {
            let episode = call
                .registry
                .control
                .get_episode(call.account(), episode_id.clone())
                .await?;
            let already_active = episode.active_role.as_ref() == Some(&summary.reference)
                && episode.project_hint.as_ref() == project
                && !episode
                    .diagnostics
                    .contains(&EpisodeDiagnostic::ProjectUnavailable);
            let prepared = RoleBindPlan {
                already_active,
                role: summary.reference.clone(),
                project_hint: project.cloned(),
            };
            let prepared_role = prepared.role.clone();
            let prepared_project = prepared.project_hint.clone();
            let saved = call
                .journal("bind-episode-role", || async move { Ok(prepared) })
                .await?;
            let raced = saved.role != prepared_role
                || saved.project_hint != prepared_project
                || saved.already_active != already_active;
            (saved, raced)
        }
    };
    replay_bind_episode_role(call, episode_id, &plan, plan_replayed).await?;
    Ok(plan)
}

async fn load_pinned_role_snapshot(
    call: &mut ToolCallContext<'_>,
    role: &AbilityRef,
) -> Result<(AbilitySummary, String, bool), PortError> {
    match &role.identity {
        AbilityIdentity::System { .. } => {
            let summary = list_system_abilities(&call.account())
                .into_iter()
                .find(|item| item.reference == *role && item.kind == AbilityKind::Role)
                .ok_or(DomainError::ResourceNotFound)?;
            let (instructions, foreign) = read_ability_body(call, &summary).await?;
            Ok((summary, instructions, foreign))
        }
        AbilityIdentity::Note { note } => {
            let foreign = is_foreign_non_instance(call, &note.space_id);
            let live = match call
                .registry
                .catalog
                .ability_summary(call.account(), role.identity.clone())
                .await
            {
                Ok(summary) => summary,
                Err(err) => {
                    if foreign {
                        call.commit_external_read();
                    }
                    return Err(err);
                }
            };
            if let Some(meta) = &live.metadata {
                call.record_external_note_metadata(meta.clone());
            } else {
                call.record_external_space(note.space_id.clone());
            }
            if live.reference.scope != role.scope || live.lifecycle != Lifecycle::Active {
                if foreign {
                    call.commit_external_read();
                }
                return Err(DomainError::ResourceNotFound.into());
            }
            let ctx = session::space(call, &note.space_id).await?;
            let snapshot = call
                .registry
                .engine
                .get_note(
                    ctx.with_preflight_taint(),
                    GetNote {
                        note: note.note_id.clone(),
                        revision: Some(role.revision.clone()),
                        causal: CausalBasis::Await(Default::default()),
                    },
                )
                .await?;
            let metadata = snapshot.document.metadata();
            if snapshot.document.reference() != note
                || snapshot.document.revision() != &role.revision
                || snapshot.document.class() != DocClass::Skill
                || snapshot.document.lifecycle() != Lifecycle::Active
                || metadata.current_class() != DocClass::Skill
                || metadata.current_lifecycle() != Lifecycle::Active
            {
                if foreign {
                    call.commit_external_read();
                }
                return Err(DomainError::ResourceNotFound.into());
            }
            let carrier_text = corpus::note_document(call, &ctx, &snapshot.document).await?;
            if foreign {
                call.commit_external_read();
            }
            if !matches!(call.target, EgressTarget::ExternalMcp)
                && carrier_text.len() > MAX_IN_APP_BODY_BYTES
            {
                return Err(invalid(ValidationReason::BudgetExceeded));
            }
            let header = frontmatter::analyze(&carrier_text, DocClass::Skill)?;
            let fallback_slug = snapshot
                .provenance
                .as_ref()
                .and_then(|p| p.path.rsplit('/').next())
                .and_then(|file| file.strip_suffix(".md"))
                .unwrap_or(note.note_id.as_str());
            let parsed = parse_ability_frontmatter(header.fields.as_ref(), fallback_slug)?;
            if parsed.kind != AbilityKind::Role {
                return Err(DomainError::ResourceNotFound.into());
            }
            let carrier = Carrier::scan(&carrier_text)?;
            let raw_body =
                carrier_text[carrier.body.start()..carrier.body.end()].trim_start_matches('\n');
            let instructions = raw_body.strip_suffix('\n').unwrap_or(raw_body).to_owned();
            let summary = AbilitySummary {
                reference: role.clone(),
                kind: AbilityKind::Role,
                name: parsed.name,
                description: parsed.description,
                healthy: true,
                lifecycle: metadata.lifecycle(),
                skill_links: parsed.skills,
                metadata: Some(metadata),
            };
            Ok((summary, instructions, foreign))
        }
    }
}

async fn replay_pinned_role_payload(
    call: &mut ToolCallContext<'_>,
    saved: &RoleBindPlan,
    budget_override: Option<usize>,
    allow_degrade_none: bool,
) -> Result<Option<Value>, PortError> {
    if let Some(note) = saved.role.note_ref() {
        call.record_external_space(note.space_id.clone());
    }
    if let Some(project) = &saved.project_hint {
        call.record_external_space(project.space_id.clone());
    }
    let mut foreign_observed = saved
        .project_hint
        .as_ref()
        .is_some_and(|p| is_foreign_non_instance(call, &p.space_id))
        || saved
            .role
            .note_ref()
            .is_some_and(|note| is_foreign_non_instance(call, &note.space_id));
    let outcome: Result<Option<Value>, PortError> = async {
        let mutes = call
            .registry
            .control
            .list_ability_mutes(call.account())
            .await?;
        if mutes.contains(&saved.role.identity) {
            return if allow_degrade_none {
                Ok(None)
            } else {
                Err(DomainError::ResourceNotFound.into())
            };
        }
        let (pinned_summary, instructions, body_foreign) =
            match load_pinned_role_snapshot(call, &saved.role).await {
                Ok(loaded) => loaded,
                Err(err) if corpus::hidden(&err) => {
                    if allow_degrade_none {
                        return Ok(None);
                    }
                    return Err(DomainError::ResourceNotFound.into());
                }
                Err(err) => return Err(err),
            };
        foreign_observed |= body_foreign;
        let mut used_tokens = estimate_conservative_tokens(&pinned_summary.name)
            .saturating_add(
                pinned_summary
                    .description
                    .as_deref()
                    .map_or(0, estimate_conservative_tokens),
            )
            .saturating_add(estimate_conservative_tokens(&instructions));
        let effective_budget = match budget_override {
            Some(budget) => budget,
            None => DEFAULT_ACTIVATION_TOKENS
                .max(used_tokens)
                .min(MAX_ACTIVATION_TOKENS),
        };
        let attached = match resolve_attached_skills(call, &pinned_summary, &mutes).await {
            Ok(skills) => skills,
            Err(PortError::Domain(DomainError::ValidationFailed { diagnostic }))
                if diagnostic.reason == ValidationReason::InvalidState =>
            {
                Vec::new()
            }
            Err(err) => return Err(err),
        };
        let (loaded_skills, omitted_skills) = pack_attached_skills(
            call,
            attached,
            effective_budget,
            &mut used_tokens,
            &mut foreign_observed,
        )
        .await?;
        Ok(Some(json!({
            "ref": saved.role.identity.mute_key(),
            "versionToken": saved.role.revision,
            "kind": "role",
            "name": pinned_summary.name,
            "description": pinned_summary.description,
            "scope": scope_json(&saved.role.scope),
            "instructions": instructions,
            "skills": loaded_skills,
            "omittedSkills": omitted_skills,
            "budgetTokens": effective_budget,
            "usedTokens": used_tokens,
        })))
    }
    .await;
    if foreign_observed {
        call.commit_external_read();
    }
    outcome
}

/// Validates that a role requested on `start_session` exists, is active/healthy,
/// is not muted in the episode's target project scope, fits the activation token
/// budget, and has unambiguous attached skill links — before creating or resuming
/// an episode in Control.
pub(super) async fn validate_session_role(
    call: &mut ToolCallContext<'_>,
    selector: &str,
    project: Option<&FolderRef>,
) -> Result<AbilityRef, PortError> {
    let resolved = resolve_ability(
        call,
        selector,
        Some(AbilityKind::Role),
        None,
        None,
        project,
        None,
        false,
    )
    .await?;
    let summary = resolved.summary;
    let (instructions, _) = read_ability_body(call, &summary).await?;
    let used_tokens = estimate_conservative_tokens(&summary.name)
        .saturating_add(
            summary
                .description
                .as_deref()
                .map_or(0, estimate_conservative_tokens),
        )
        .saturating_add(estimate_conservative_tokens(&instructions));
    if used_tokens > MAX_ACTIVATION_TOKENS {
        return Err(invalid(ValidationReason::BudgetExceeded));
    }
    let mutes = call
        .registry
        .control
        .list_ability_mutes(call.account())
        .await?;
    let _ = resolve_attached_skills(call, &summary, &mutes).await?;
    Ok(summary.reference)
}

/// Activates a requested role (or loads the episode's already bound role) during
/// `start_session`, binding `active_role` on the episode only after the role
/// payload and token budget validate cleanly.
pub(super) async fn activate_session_role(
    call: &mut ToolCallContext<'_>,
    episode: &AgentEpisode,
    requested: Option<&str>,
    pinned_role: Option<&AbilityRef>,
    replayed: bool,
) -> Result<Option<Value>, PortError> {
    if requested.is_some()
        && let Some(saved) = call
            .lookup_journal::<RoleBindPlan>("start-session-bind-role-plan")
            .await?
    {
        if !saved.already_active && call.auth.bearer_scope() != Some(BearerScope::Read) {
            call.registry
                .control
                .update_episode(
                    call.account(),
                    AccountMutation {
                        identity: call.account_identity(
                            ControlRevision::ZERO,
                            "start-session-bind-role",
                            0,
                        ),
                        input: EpisodeMutation::BindRole(BindEpisodeRole {
                            episode: episode.id.clone(),
                            active_role: saved.role.clone(),
                            project_hint: saved.project_hint.clone(),
                        }),
                    },
                )
                .await?;
            call.mark_committed();
        }
        return replay_pinned_role_payload(call, &saved, None, true).await;
    }

    if requested.is_some()
        && replayed
        && let Some(pinned) = pinned_role
    {
        let fallback_plan = RoleBindPlan {
            already_active: call.auth.bearer_scope() == Some(BearerScope::Read)
                || episode.active_role.as_ref() == Some(pinned),
            role: pinned.clone(),
            project_hint: episode.project_hint.clone(),
        };
        if !fallback_plan.already_active && call.auth.bearer_scope() != Some(BearerScope::Read) {
            call.registry
                .control
                .update_episode(
                    call.account(),
                    AccountMutation {
                        identity: call.account_identity(
                            ControlRevision::ZERO,
                            "start-session-bind-role",
                            0,
                        ),
                        input: EpisodeMutation::BindRole(BindEpisodeRole {
                            episode: episode.id.clone(),
                            active_role: fallback_plan.role.clone(),
                            project_hint: fallback_plan.project_hint.clone(),
                        }),
                    },
                )
                .await?;
            call.mark_committed();
        }
        return replay_pinned_role_payload(call, &fallback_plan, None, true).await;
    }

    let project_ref = episode.project_hint.as_ref();
    let (summary, target_foreign) = if let Some(selector) = requested {
        let resolved = resolve_ability(
            call,
            selector,
            Some(AbilityKind::Role),
            None,
            None,
            project_ref,
            None,
            false,
        )
        .await?;
        (resolved.summary, resolved.foreign_observed)
    } else if let Some(active) = &episode.active_role {
        let mutes = call
            .registry
            .control
            .list_ability_mutes(call.account())
            .await?;
        if mutes.contains(&active.identity) {
            return Ok(None);
        }
        match call
            .registry
            .catalog
            .ability_summary(call.account(), active.identity.clone())
            .await
        {
            Ok(summary)
                if validate_summary(&summary, AbilityKind::Role).is_ok()
                    && !matches!(
                        &summary.reference.scope,
                        AbilityScope::Project(owner_project) if project_ref != Some(owner_project)
                    )
                    && !matches!(
                        &summary.reference.scope,
                        AbilityScope::Space(owner_space)
                            if project_ref.is_some_and(|p| &p.space_id != owner_space)
                    ) =>
            {
                (summary, false)
            }
            Ok(_) => return Ok(None),
            Err(err) if corpus::hidden(&err) => return Ok(None),
            Err(err) => return Err(err),
        }
    } else {
        return Ok(None);
    };

    let mut foreign_observed =
        target_foreign || project_ref.is_some_and(|p| is_foreign_non_instance(call, &p.space_id));
    let outcome: Result<Option<Value>, PortError> = async {
        let (instructions, body_foreign) = read_ability_body(call, &summary).await?;
        foreign_observed |= body_foreign;
        let mut used_tokens = estimate_conservative_tokens(&summary.name)
            .saturating_add(
                summary
                    .description
                    .as_deref()
                    .map_or(0, estimate_conservative_tokens),
            )
            .saturating_add(estimate_conservative_tokens(&instructions));
        let session_budget = DEFAULT_ACTIVATION_TOKENS
            .max(used_tokens)
            .min(MAX_ACTIVATION_TOKENS);
        if used_tokens > session_budget {
            return Err(invalid(ValidationReason::BudgetExceeded));
        }
        let mutes = call
            .registry
            .control
            .list_ability_mutes(call.account())
            .await?;
        let attached = resolve_attached_skills(call, &summary, &mutes).await?;
        let (loaded_skills, omitted_skills) = pack_attached_skills(
            call,
            attached,
            session_budget,
            &mut used_tokens,
            &mut foreign_observed,
        )
        .await?;
        if requested.is_some() {
            let prepared = RoleBindPlan {
                already_active: call.auth.bearer_scope() == Some(BearerScope::Read)
                    || episode.active_role.as_ref() == Some(&summary.reference),
                role: summary.reference.clone(),
                project_hint: episode.project_hint.clone(),
            };
            let plan = call
                .journal(
                    "start-session-bind-role-plan",
                    || async move { Ok(prepared) },
                )
                .await?;
            if !plan.already_active && call.auth.bearer_scope() != Some(BearerScope::Read) {
                call.registry
                    .control
                    .update_episode(
                        call.account(),
                        AccountMutation {
                            identity: call.account_identity(
                                ControlRevision::ZERO,
                                "start-session-bind-role",
                                0,
                            ),
                            input: EpisodeMutation::BindRole(BindEpisodeRole {
                                episode: episode.id.clone(),
                                active_role: plan.role.clone(),
                                project_hint: plan.project_hint.clone(),
                            }),
                        },
                    )
                    .await?;
                call.mark_committed();
            }
            if plan.role != summary.reference {
                return replay_pinned_role_payload(call, &plan, None, true).await;
            }
        }
        Ok(Some(json!({
            "ref": summary.reference.identity.mute_key(),
            "versionToken": summary.reference.revision,
            "kind": "role",
            "name": summary.name,
            "description": summary.description,
            "scope": scope_json(&summary.reference.scope),
            "instructions": instructions,
            "skills": loaded_skills,
            "omittedSkills": omitted_skills,
            "budgetTokens": session_budget,
            "usedTokens": used_tokens,
        })))
    }
    .await;
    if foreign_observed {
        call.commit_external_read();
    }
    outcome
}

/// Lists runtime ability summaries visible for `start_session` bootstrap output.
pub(super) async fn session_ability_summaries(
    call: &mut ToolCallContext<'_>,
    episode: &AgentEpisode,
) -> Result<Value, PortError> {
    list_with_project(
        call,
        ListArgs {
            view: Some(View::Runtime),
            kind: None,
            scope: None,
            space: None,
            project: None,
            include_muted: Some(false),
            q: None,
            limit: Some(50),
            session: None,
        },
        episode.project_hint.as_ref(),
    )
    .await
}

/// Resolves and binds a chat run's requested role onto its episode after
/// preflighting provider egress and `ClassEgressFence`.
#[allow(clippy::too_many_arguments)]
pub async fn bind_chat_role(
    registry: &ToolRegistry,
    owner_account: AccountContext,
    primary: SpaceContext,
    selection: &ProviderSelection,
    episode_id: &EpisodeId,
    selector: &str,
    project: Option<&FolderRef>,
    run: &AgentRunId,
) -> Result<(), PortError> {
    let mutes = registry
        .control
        .list_ability_mutes(owner_account.clone())
        .await?;
    let trimmed = selector.trim();
    let explicit_identity = if let Ok(identity) = AbilityIdentity::parse_mute_key(trimmed) {
        Some(identity)
    } else if let Ok(note_id) = NoteId::parse_v1(trimmed) {
        match registry
            .catalog
            .locate_note(owner_account.clone(), note_id)
            .await
        {
            Ok(located) if located.facts.class == DocClass::Skill => Some(AbilityIdentity::Note {
                note: located.reference,
            }),
            Ok(_) => None,
            Err(err) if corpus::hidden(&err) => None,
            Err(err) => return Err(err),
        }
    } else {
        None
    };
    let ability = if let Some(identity) = explicit_identity {
        if mutes.contains(&identity) {
            return Err(DomainError::ResourceNotFound.into());
        }
        registry
            .catalog
            .ability_summary(owner_account.clone(), identity)
            .await?
    } else {
        let wanted = normalize_ability_name(trimmed)?;
        let mut candidates = list_system_abilities(&owner_account);
        if let Some(instance_id) = primary.auth().instance_space() {
            match registry
                .catalog
                .space(primary.budget.clone(), instance_id.clone())
                .await
            {
                Ok(live) if live.space.lifecycle == notarium_core::auth::SpaceLifecycle::Active => {
                    if let Ok(inst_ctx) = SpaceContext::new(
                        primary.auth().clone(),
                        live.history,
                        primary.budget.clone(),
                    ) {
                        match registry.catalog.list_space_abilities(inst_ctx, None).await {
                            Ok(items) => candidates.extend(items),
                            Err(err) if corpus::hidden(&err) => {}
                            Err(err) => return Err(err),
                        }
                    }
                }
                Ok(_) => {}
                Err(err) if corpus::hidden(&err) => {}
                Err(err) => return Err(err),
            }
        }
        let proj_folder = project
            .filter(|p| p.space_id == primary.scope().space_id)
            .map(|p| p.folder_id.clone());
        match registry
            .catalog
            .list_space_abilities(primary.with_preflight_taint(), proj_folder)
            .await
        {
            Ok(items) => candidates.extend(items),
            Err(err) if corpus::hidden(&err) => {}
            Err(err) => return Err(err),
        }
        let matching: Vec<AbilitySummary> = candidates
            .into_iter()
            .filter(|item| {
                item.kind == AbilityKind::Role
                    && item.name == wanted
                    && item.healthy
                    && item.lifecycle == Lifecycle::Active
                    && !mutes.contains(&item.reference.identity)
            })
            .collect();
        unique_best_precedence(matching)?.ok_or(DomainError::ResourceNotFound)?
    };
    validate_summary(&ability, AbilityKind::Role)?;
    match &ability.reference.scope {
        AbilityScope::System | AbilityScope::Instance => {}
        AbilityScope::Space(space) if space == &primary.scope().space_id => {}
        AbilityScope::Project(folder)
            if folder.space_id == primary.scope().space_id && project == Some(folder) => {}
        _ => return Err(DomainError::ResourceNotFound.into()),
    }
    if matches!(selection.policy.audience, ProviderAudience::Shared { .. })
        && matches!(
            &ability.reference.scope,
            AbilityScope::Space(s) if s != &primary.scope().space_id
        )
    {
        return Err(DomainError::CrossSpaceTainted.into());
    }
    super::runtime_abilities::preflight_role(registry, &primary, selection, &ability, project)
        .await?;
    let episode = registry
        .control
        .get_episode(owner_account.clone(), episode_id.clone())
        .await?;
    if episode.active_role.as_ref() == Some(&ability.reference)
        && episode.project_hint.as_ref() == project
        && !episode
            .diagnostics
            .contains(&EpisodeDiagnostic::ProjectUnavailable)
    {
        return Ok(());
    }
    let key = super::derive_key(
        "notarium.chats.bind-role.v1",
        &[run.as_str().as_bytes(), episode_id.as_str().as_bytes()],
    );
    let mutation = EpisodeMutation::BindRole(BindEpisodeRole {
        episode: episode.id,
        active_role: ability.reference,
        project_hint: project.cloned(),
    });
    let hash = super::derive_digest(
        "notarium.chats.bind-role-input.v1",
        &[&serde_json::to_vec(&mutation).map_err(|_| invalid(ValidationReason::InvalidState))?],
    );
    let principal = owner_account.auth().principal().clone();
    registry
        .control
        .update_episode(
            owner_account,
            AccountMutation {
                identity: AccountCommandIdentity {
                    owner: principal.clone(),
                    actor: principal,
                    expected: ControlRevision::ZERO,
                    key,
                    hash,
                },
                input: mutation,
            },
        )
        .await?;
    Ok(())
}
