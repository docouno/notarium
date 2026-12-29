//! MCP tools for listing, inspecting, activating, and authoring abilities
//! stored as `DocClass::Skill` notes plus shipped built-ins.
use std::collections::{BTreeMap, BTreeSet};

use notarium_core::{
    DomainError,
    auth::{ChatAudience, PrincipalKind},
    classes::{AbilityKind, ClassifiedDocument, DocClass},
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
    pagination::{PageWitnesser, Step},
    runtime_abilities::validate_summary,
    session,
};
use crate::abilities::{list_system_abilities, read_system_ability};

mod author;

const DEFAULT_ACTIVATION_TOKENS: usize = 4_000;
const MAX_ACTIVATION_TOKENS: usize = 16_000;
const MAX_IN_APP_BODY_BYTES: usize = 32 * 1024;
const DEFAULT_LIST_LIMIT: usize = 50;
const MAX_ABILITY_PROJECTS_SCANNED: usize = 512;
const MAX_ABILITY_CANDIDATES: usize = 4096;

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
    cursor: Option<String>,
    limit: Option<u16>,
    session: Option<EpisodeId>,
}

type AbilitySortKey = (u8, String, String);

#[derive(Clone)]
pub(super) struct AbilityContinuation {
    static_fingerprint: ContentDigest,
    target_space: Option<SpaceId>,
    default_space: Option<SpaceId>,
    explicit_space_id: Option<SpaceId>,
    resolved_project: Option<FolderRef>,
    scopes: Vec<HistoryScope>,
    after: AbilitySortKey,
}

pub(super) struct SessionAbilities {
    pub items: Vec<Value>,
    pub truncated: bool,
    pub next_cursor: Option<String>,
}

fn ability_static_fingerprint(
    call: &ToolCallContext<'_>,
    view: View,
    kind: Option<AbilityKind>,
    scope: Option<ScopeFilter>,
    include_muted: bool,
    needle: Option<&str>,
) -> Result<ContentDigest, PortError> {
    let auth = &call.auth;
    let receiver = match &call.target {
        EgressTarget::ExternalMcp => None,
        EgressTarget::InAppProvider {
            provider,
            model,
            primary_project,
        } => Some((provider, model, primary_project)),
    };
    let grants: Vec<_> = auth
        .spaces()
        .iter()
        .map(|(space_id, grant)| {
            (
                space_id,
                grant.role,
                &grant.read_classes,
                &grant.write_classes,
                &grant.project_root,
            )
        })
        .collect();
    let view_tag = match view {
        View::Runtime => 1u8,
        View::Authoring => 2u8,
    };
    let kind_tag = match kind {
        None => 0u8,
        Some(AbilityKind::Role) => 1u8,
        Some(AbilityKind::Skill) => 2u8,
    };
    let scope_tag = match scope {
        None => 0u8,
        Some(ScopeFilter::System) => 1u8,
        Some(ScopeFilter::Instance) => 2u8,
        Some(ScopeFilter::Space) => 3u8,
        Some(ScopeFilter::Project) => 4u8,
    };
    let audience_tag = match auth.chat_audience() {
        None => 0u8,
        Some(ChatAudience::Personal) => 1u8,
        Some(ChatAudience::Shared) => 2u8,
    };
    let encoded = serde_json::to_vec(&(
        "notarium.mcp.list_abilities.cursor.v3",
        auth.principal(),
        super::command_actor(auth),
        auth.bearer_scope(),
        audience_tag,
        auth.pinned_write_space(),
        (
            auth.can_view_any_system_ability(),
            auth.readonly_system_abilities(),
            auth.readonly_abilities(),
            auth.readonly_abilities_in_project_only(),
            auth.authorize_ability_mutation().is_ok(),
        ),
        grants,
        receiver,
        (view_tag, kind_tag, scope_tag, include_muted, needle),
    ))
    .map_err(|_| invalid(ValidationReason::InvalidState))?;
    Ok(ContentDigest::from_bytes(
        *blake3::hash(&encoded).as_bytes(),
    ))
}

struct AbilityScanPlan {
    instance_space: Option<SpaceId>,
    default_space: Option<SpaceId>,
    target_spaces: Vec<(SpaceId, Option<FolderId>)>,
    bound_scopes: Vec<HistoryScope>,
    space_cache: std::collections::HashMap<SpaceId, Option<SpaceContext>>,
    project: Option<FolderRef>,
}

async fn build_ability_scan_plan(
    call: &ToolCallContext<'_>,
    target_scope: AbilityTargetScope,
    system_only: bool,
    include_instance: bool,
) -> Result<AbilityScanPlan, PortError> {
    let AbilityTargetScope {
        explicit_space_id,
        project,
        project_is_implicit_default,
        default_space,
        mut space_cache,
    } = target_scope;
    let skip_implicit_project =
        system_only && project_is_implicit_default && explicit_space_id.is_none();
    let mut target_spaces: Vec<(SpaceId, Option<FolderId>)> = Vec::new();
    if let Some(space_id) = &explicit_space_id {
        if let Some(proj) = &project {
            target_spaces.push((proj.space_id.clone(), Some(proj.folder_id.clone())));
        } else if !call.auth.is_instance_space(space_id) {
            target_spaces.push((space_id.clone(), None));
        }
    } else if !skip_implicit_project && let Some(proj) = &project {
        target_spaces.push((proj.space_id.clone(), Some(proj.folder_id.clone())));
    }

    let mut bound_ids: BTreeSet<SpaceId> = BTreeSet::new();
    if let Some(space_id) = &explicit_space_id {
        bound_ids.insert(space_id.clone());
    }
    if !skip_implicit_project && let Some(proj) = &project {
        bound_ids.insert(proj.space_id.clone());
    }

    if target_spaces.is_empty()
        && explicit_space_id.is_none()
        && !system_only
        && let Some(space_id) = &default_space
    {
        target_spaces.push((space_id.clone(), None));
        bound_ids.insert(space_id.clone());
    }
    let instance_space = if !system_only && include_instance {
        let inst = call.auth.instance_space().cloned();
        if let Some(ref instance_id) = inst {
            bound_ids.insert(instance_id.clone());
        }
        inst
    } else {
        None
    };

    let mut bound_scopes = Vec::with_capacity(bound_ids.len());
    for space_id in bound_ids {
        if let Some(ctx) = cached_space_ctx(call, &space_id, &mut space_cache).await? {
            bound_scopes.push(ctx.scope().clone());
        }
    }
    bound_scopes.sort_by(|a, b| a.space_id.cmp(&b.space_id));
    Ok(AbilityScanPlan {
        instance_space,
        default_space,
        target_spaces,
        bound_scopes,
        space_cache,
        project,
    })
}

fn verify_bound_ability_scopes(
    previous: &[HistoryScope],
    current: &[HistoryScope],
) -> Result<(), PortError> {
    if previous.len() != current.len() {
        return Err(invalid(ValidationReason::CursorStale));
    }
    for (prev, cur) in previous.iter().zip(current.iter()) {
        if prev.space_id != cur.space_id {
            return Err(invalid(ValidationReason::CursorStale));
        }
        cur.check(prev)?;
    }
    Ok(())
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
        ToolName::ListAbilities => Box::pin(list(call, decode(args)?)).await,
        ToolName::GetAbility => Box::pin(get(call, decode(args)?)).await,
        ToolName::UseRole | ToolName::UseSkill => {
            Box::pin(use_ability(call, tool, decode(args)?)).await
        }
        ToolName::CreateAbility => Box::pin(author::create(call, decode(args)?)).await,
        ToolName::EditAbility => Box::pin(author::edit(call, decode(args)?)).await,
        ToolName::DeleteAbility => Box::pin(author::delete(call, decode(args)?)).await,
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
    if call.auth.authorize_ability_mutation().is_err() {
        return false;
    }
    let editable = match &summary.reference.identity {
        AbilityIdentity::System { .. } => false,
        AbilityIdentity::Note { .. } => summary
            .metadata
            .as_ref()
            .is_some_and(|meta| meta.authorize_current_write(&call.auth).is_ok()),
    };
    if editable {
        call.mark_disclosed_editable_ability();
    }
    editable
}

pub(super) fn best_precedence_candidates(matches: Vec<AbilitySummary>) -> Vec<AbilitySummary> {
    let Some(best_prec) = matches
        .iter()
        .map(|item| item.reference.scope.precedence())
        .min()
    else {
        return Vec::new();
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
    best
}

pub(super) fn unique_best_precedence(
    matches: Vec<AbilitySummary>,
) -> Result<Option<AbilitySummary>, PortError> {
    let best = best_precedence_candidates(matches);
    if best.len() > 1 {
        return Err(invalid(ValidationReason::InvalidState));
    }
    Ok(best.into_iter().next())
}

fn in_app_allows_system_abilities(call: &ToolCallContext<'_>) -> bool {
    matches!(call.target, EgressTarget::ExternalMcp) || call.auth.can_view_any_system_ability()
}

fn require_static_foreign_ability_grant(
    call: &ToolCallContext<'_>,
    space_id: &SpaceId,
) -> Result<(), PortError> {
    if matches!(call.target, EgressTarget::ExternalMcp) {
        return Ok(());
    }
    if is_foreign_non_instance(call, space_id) {
        match call.auth.spaces().get(space_id) {
            Some(grant)
                if grant.project_root.is_none()
                    && grant.read_classes.contains(&DocClass::Skill) => {}
            _ => return Err(DomainError::ResourceNotFound.into()),
        }
    }
    Ok(())
}

fn check_static_foreign_ability_space_id(
    call: &ToolCallContext<'_>,
    explicit_space: &str,
) -> Result<(), PortError> {
    if matches!(call.target, EgressTarget::ExternalMcp) {
        return Ok(());
    }
    if let Ok(space_id) = SpaceId::parse(explicit_space) {
        require_static_foreign_ability_grant(call, &space_id)?;
    }
    Ok(())
}

async fn admit_instance_skill_space(
    call: &ToolCallContext<'_>,
    space_cache: &mut std::collections::HashMap<SpaceId, Option<SpaceContext>>,
    inst_id: &SpaceId,
) -> Result<Option<SpaceContext>, PortError> {
    let Some(inst_ctx) = cached_space_ctx(call, inst_id, space_cache).await? else {
        return Ok(None);
    };
    if !call.is_in_app() {
        return Ok(Some(inst_ctx));
    }
    match call.provider_selection(&inst_ctx).await {
        Ok(Some(sel))
            if sel.project_only.is_none()
                && sel.policy.allowed_classes.contains(&DocClass::Skill)
                && inst_ctx.auth().can_access_space_wide(inst_id) =>
        {
            call.record_class_scope(ClassEgressScope {
                space_id: inst_id.clone(),
                project: None,
                class: DocClass::Skill,
            })?;
            Ok(Some(inst_ctx))
        }
        Ok(_) => Ok(None),
        Err(err) if corpus::hidden(&err) => Ok(None),
        Err(err) => Err(err),
    }
}

async fn scan_instance_abilities(
    call: &ToolCallContext<'_>,
    space_cache: &mut std::collections::HashMap<SpaceId, Option<SpaceContext>>,
    inst_id: &SpaceId,
) -> Result<Vec<AbilitySummary>, PortError> {
    let Some(ctx) = admit_instance_skill_space(call, space_cache, inst_id).await? else {
        return Ok(Vec::new());
    };
    match call
        .registry
        .catalog
        .list_space_abilities(call.refresh_space(&ctx)?, None)
        .await
    {
        Ok(items) => Ok(items),
        Err(err) if corpus::hidden(&err) => Ok(Vec::new()),
        Err(err) => Err(err),
    }
}

async fn admit_foreign_ability_target(
    call: &ToolCallContext<'_>,
    space_cache: &mut std::collections::HashMap<SpaceId, Option<SpaceContext>>,
    space_id: &SpaceId,
    project: Option<&FolderRef>,
) -> Result<SpaceContext, PortError> {
    let foreign_in_app = call.is_in_app() && is_foreign_non_instance(call, space_id);
    if foreign_in_app {
        require_static_foreign_ability_grant(call, space_id)?;
    }
    let scope = cached_space_ctx(call, space_id, space_cache)
        .await?
        .ok_or(DomainError::ResourceNotFound)?;
    if !foreign_in_app {
        return Ok(scope);
    }
    let Some(grant) = scope.auth().spaces().get(space_id) else {
        return Err(DomainError::ResourceNotFound.into());
    };
    if grant.project_root.is_some() || !grant.read_classes.contains(&DocClass::Skill) {
        return Err(DomainError::ResourceNotFound.into());
    }
    match call.provider_selection(&scope).await {
        Ok(Some(sel))
            if sel.project_only.is_none()
                && sel.policy.allowed_classes.contains(&DocClass::Skill) => {}
        Ok(_) => return Err(DomainError::ResourceNotFound.into()),
        Err(err) if corpus::hidden(&err) => return Err(DomainError::ResourceNotFound.into()),
        Err(err) => return Err(err),
    }
    call.record_class_scope(ClassEgressScope {
        space_id: space_id.clone(),
        project: None,
        class: DocClass::Skill,
    })?;
    if let Some(proj) = project.filter(|p| &p.space_id == space_id) {
        corpus::record_folder_origin(call, &scope, proj)
            .await
            .map_err(|err| call.collapse_hidden(err))?;
    }
    Ok(scope)
}

async fn confine_ability_space_history(
    call: &ToolCallContext<'_>,
    history: HistoryScope,
) -> Result<SpaceContext, PortError> {
    require_static_foreign_ability_grant(call, &history.space_id)?;
    call.confined_space(history).await
}

async fn resolve_ability_space_by_id(
    call: &ToolCallContext<'_>,
    id: &SpaceId,
) -> Result<SpaceContext, PortError> {
    require_static_foreign_ability_grant(call, id)?;
    let live = session::readable_space(call, id).await?;
    confine_ability_space_history(call, live.history).await
}

async fn resolve_ability_space_by_slug(
    call: &ToolCallContext<'_>,
    space_slug: &str,
) -> Result<SpaceContext, PortError> {
    let history = session::space_history_by_slug(call, space_slug).await?;
    confine_ability_space_history(call, history).await
}

async fn resolve_ability_explicit_space(
    call: &ToolCallContext<'_>,
    value: &str,
) -> Result<SpaceContext, PortError> {
    if let Ok(id) = SpaceId::parse(value)
        && call.auth.spaces().contains_key(&id)
    {
        resolve_ability_space_by_id(call, &id).await
    } else {
        check_static_foreign_ability_space_id(call, value)?;
        resolve_ability_space_by_slug(call, value).await
    }
}

async fn cached_space_ctx(
    call: &ToolCallContext<'_>,
    space_id: &SpaceId,
    space_cache: &mut std::collections::HashMap<SpaceId, Option<SpaceContext>>,
) -> Result<Option<SpaceContext>, PortError> {
    if let Some(entry) = space_cache.get(space_id) {
        return entry
            .as_ref()
            .map(|scope| call.refresh_space(scope))
            .transpose();
    }
    let fetched = match Box::pin(resolve_ability_space_by_id(call, space_id)).await {
        Ok(scope) => Some(scope),
        Err(err) if corpus::hidden(&err) => None,
        Err(err) => return Err(err),
    };
    space_cache.insert(space_id.clone(), fetched.clone());
    fetched
        .as_ref()
        .map(|scope| call.refresh_space(scope))
        .transpose()
}

struct LoadedAbilityEpisode {
    episode: AgentEpisode,
    project_verified: bool,
}

async fn load_episode_for_ability(
    call: &ToolCallContext<'_>,
    space_cache: &mut std::collections::HashMap<SpaceId, Option<SpaceContext>>,
    episode: &EpisodeId,
    explicit_space_id: Option<&SpaceId>,
    preloaded_hint: Option<Option<FolderRef>>,
    include_all_projects: bool,
) -> Result<Option<LoadedAbilityEpisode>, PortError> {
    if call.is_in_app() {
        let stored_hint = match preloaded_hint {
            Some(hint) => hint,
            None => {
                call.registry
                    .control
                    .episode_project_hint(call.account(), episode.clone())
                    .await?
            }
        };
        let Some(hint) = stored_hint else {
            return Ok(None);
        };
        if let Some(target_space) = explicit_space_id {
            if &hint.space_id != target_space {
                return Ok(None);
            }
        } else if is_foreign_non_instance(call, &hint.space_id) {
            let _ = admit_foreign_ability_target(call, space_cache, &hint.space_id, None).await?;
        }
        if include_all_projects {
            return Ok(None);
        }
        let mut diagnostics = Vec::new();
        let mut unavailable_project_space = None;
        let project_hint = if !call.auth.spaces().contains_key(&hint.space_id)
            || call.auth.is_instance_space(&hint.space_id)
        {
            diagnostics.push(EpisodeDiagnostic::ProjectUnavailable);
            None
        } else if let Some(space_ctx) = cached_space_ctx(call, &hint.space_id, space_cache).await? {
            match session::project_for_folder_in(call, &space_ctx, &hint).await {
                Ok(_) => Some(hint),
                Err(error) if corpus::hidden(&error) => {
                    diagnostics.push(EpisodeDiagnostic::ProjectUnavailable);
                    unavailable_project_space = Some(hint.space_id);
                    None
                }
                Err(error) => return Err(error),
            }
        } else {
            diagnostics.push(EpisodeDiagnostic::ProjectUnavailable);
            unavailable_project_space = Some(hint.space_id);
            None
        };
        let project_verified = project_hint.is_some();
        return Ok(Some(LoadedAbilityEpisode {
            episode: AgentEpisode {
                id: episode.clone(),
                owner: call.auth.principal().clone(),
                name: None,
                active_role: None,
                project_hint,
                unavailable_project_space,
                updated_at_ms: 0,
                diagnostics,
            },
            project_verified,
        }));
    }
    call.registry
        .control
        .get_episode(call.account(), episode.clone())
        .await
        .map(|episode| {
            Some(LoadedAbilityEpisode {
                episode,
                project_verified: false,
            })
        })
}

struct AbilityTargetScope {
    explicit_space_id: Option<SpaceId>,
    project: Option<FolderRef>,
    project_is_implicit_default: bool,
    default_space: Option<SpaceId>,
    space_cache: std::collections::HashMap<SpaceId, Option<SpaceContext>>,
}

#[derive(Default)]
struct PreloadedAbilityScope<'a> {
    episode: Option<&'a AgentEpisode>,
    hint: Option<Option<FolderRef>>,
    default: Option<Option<(SpaceId, Option<FolderId>)>>,
    explicit_space: Option<SpaceContext>,
    project_space: Option<SpaceContext>,
}

struct AbilityTargetQuery<'a> {
    explicit_space: Option<&'a str>,
    explicit_project: Option<&'a str>,
    project_ref: Option<&'a FolderRef>,
    episode: Option<&'a EpisodeId>,
    include_all_projects: bool,
}

async fn resolve_ability_target_scope(
    call: &ToolCallContext<'_>,
    query: AbilityTargetQuery<'_>,
    preloaded: PreloadedAbilityScope<'_>,
) -> Result<AbilityTargetScope, PortError> {
    let AbilityTargetQuery {
        explicit_space,
        explicit_project,
        project_ref,
        episode,
        include_all_projects,
    } = query;
    let PreloadedAbilityScope {
        episode: preloaded_episode,
        hint: preloaded_hint,
        default: preloaded_default,
        explicit_space: preloaded_explicit_space,
        project_space: preloaded_project_space,
    } = preloaded;
    let external = matches!(call.target, EgressTarget::ExternalMcp);
    let mut space_cache: std::collections::HashMap<SpaceId, Option<SpaceContext>> =
        std::collections::HashMap::new();
    let explicit_project_constraint = project_ref.is_some() || explicit_project.is_some();

    if let Some(sp) = explicit_space {
        check_static_foreign_ability_space_id(call, sp)?;
    }

    let mut admitted_project_slug: Option<(&str, SpaceContext)> = None;
    let admitted_project = if project_ref.is_none()
        && let Some(handle) = explicit_project
    {
        let (space_slug, slug) = session::project_handle(handle)?;
        let scope = match preloaded_project_space {
            Some(scope) => scope,
            None => resolve_ability_space_by_slug(call, space_slug).await?,
        };
        let space_id = scope.scope().space_id.clone();
        space_cache.insert(space_id.clone(), Some(scope.clone()));
        let scope = if !external {
            admit_foreign_ability_target(call, &mut space_cache, &space_id, None).await?
        } else {
            scope
        };
        admitted_project_slug = Some((space_slug, scope.clone()));
        Some((scope, slug))
    } else {
        None
    };

    if !explicit_project_constraint && let Some(sp) = explicit_space {
        let resolved = match preloaded_explicit_space {
            Some(resolved) => resolved,
            None => resolve_ability_explicit_space(call, sp).await?,
        };
        let space_id = resolved.scope().space_id.clone();
        space_cache.insert(space_id.clone(), Some(resolved.clone()));
        let foreign_non_instance = !external && is_foreign_non_instance(call, &space_id);
        if foreign_non_instance {
            let _ = admit_foreign_ability_target(call, &mut space_cache, &space_id, None).await?;
        }
        let fetched_episode = if preloaded_episode.is_none()
            && let Some(id) = episode
        {
            load_episode_for_ability(
                call,
                &mut space_cache,
                id,
                Some(&space_id),
                preloaded_hint,
                include_all_projects,
            )
            .await?
        } else {
            None
        };
        let fetched_project_verified = fetched_episode
            .as_ref()
            .is_some_and(|loaded| loaded.project_verified);
        let loaded_episode = preloaded_episode.or(fetched_episode.as_ref().map(|l| &l.episode));
        let implicit_chat_episode_primary =
            loaded_episode.is_some_and(|ep| call.is_implicit_chat_project(ep));
        let grant_root = call
            .auth
            .spaces()
            .get(&space_id)
            .and_then(|g| g.project_root.clone())
            .map(|folder_id| FolderRef {
                space_id: space_id.clone(),
                folder_id,
            });
        let in_app_primary = match &call.target {
            EgressTarget::InAppProvider {
                primary_project: Some(pp),
                ..
            } if pp.space_id == space_id => Some(pp.clone()),
            _ => None,
        };
        let project = if include_all_projects {
            grant_root.or(in_app_primary)
        } else {
            if let Some(ep) = loaded_episode.filter(|ep| {
                ep.diagnostics
                    .contains(&EpisodeDiagnostic::ProjectUnavailable)
                    && ep.unavailable_project_space.as_ref() == Some(&space_id)
            }) {
                session::witness_unavailable_episode_project(call, ep, true).await?;
                return Err(DomainError::ResourceNotFound.into());
            }
            let same_space_hint = loaded_episode
                .filter(|ep| {
                    !ep.diagnostics
                        .contains(&EpisodeDiagnostic::ProjectUnavailable)
                })
                .and_then(|ep| ep.project_hint.as_ref())
                .filter(|hint| hint.space_id == space_id);
            if let Some(hint) = same_space_hint {
                if fetched_project_verified {
                    Some(hint.clone())
                } else {
                    Some(
                        session::project_for_folder_in(call, &resolved, hint)
                            .await?
                            .folder,
                    )
                }
            } else {
                in_app_primary.or(grant_root)
            }
        };
        session::admit_in_app_address(call, &resolved, project.as_ref()).await?;
        if !external && call.auth.is_instance_space(&space_id) {
            let _ = admit_instance_skill_space(call, &mut space_cache, &space_id).await?;
        }
        let targeted_hint = !include_all_projects
            && !implicit_chat_episode_primary
            && loaded_episode
                .and_then(|ep| ep.project_hint.as_ref())
                .is_some_and(|hint| hint.space_id == space_id);
        if !external
            && !call.auth.is_instance_space(&space_id)
            && (foreign_non_instance || targeted_hint)
            && let Some(proj) = project.as_ref()
        {
            corpus::record_folder_origin(call, &resolved, proj)
                .await
                .map_err(|err| call.collapse_hidden(err))?;
        }
        return Ok(AbilityTargetScope {
            explicit_space_id: Some(space_id),
            project,
            project_is_implicit_default: false,
            default_space: None,
            space_cache,
        });
    }

    let explicit_project_target =
        project_ref.is_some() || admitted_project.is_some() || explicit_project.is_some();
    let fetched_episode = if !explicit_project_target
        && preloaded_episode.is_none()
        && let Some(id) = episode
    {
        load_episode_for_ability(call, &mut space_cache, id, None, preloaded_hint, false).await?
    } else {
        None
    };
    let fetched_project_verified = fetched_episode
        .as_ref()
        .is_some_and(|loaded| loaded.project_verified);
    let loaded_episode = preloaded_episode.or(fetched_episode.as_ref().map(|l| &l.episode));
    let implicit_chat_episode_primary =
        loaded_episode.is_some_and(|ep| call.is_implicit_chat_project(ep));
    let has_explicit_project = explicit_project_target
        || (!implicit_chat_episode_primary
            && loaded_episode.is_some_and(|ep| {
                ep.project_hint.is_some()
                    || ep
                        .diagnostics
                        .contains(&EpisodeDiagnostic::ProjectUnavailable)
            }));
    let mut project = match (project_ref, admitted_project) {
        (Some(proj), _) => Some(proj.clone()),
        (_, Some((scope, slug))) => Some(
            session::resolve_project_in(call, &scope, slug)
                .await?
                .folder,
        ),
        _ if fetched_project_verified && explicit_project.is_none() => {
            loaded_episode.and_then(|ep| ep.project_hint.clone())
        }
        _ => session::selected_project_for_episode(call, explicit_project, loaded_episode).await?,
    };
    let mut project_is_implicit_default = !has_explicit_project && project.is_some();
    let mut default_space: Option<SpaceId> = None;
    if explicit_space.is_none() && project.is_none() {
        let default = match preloaded_default {
            Some(saved) => saved,
            None => session::default_space_and_project_pin(call).await?,
        };
        if let Some((space_id, project_root)) = default {
            default_space = Some(space_id.clone());
            if let Some(folder_id) = project_root {
                project = Some(FolderRef {
                    space_id,
                    folder_id,
                });
                project_is_implicit_default = true;
            }
        }
    }
    if !external
        && !project_is_implicit_default
        && let Some(proj) = &project
        && !is_foreign_non_instance(call, &proj.space_id)
        && !call.auth.is_instance_space(&proj.space_id)
    {
        let scope = cached_space_ctx(call, &proj.space_id, &mut space_cache)
            .await?
            .ok_or(DomainError::ResourceNotFound)?;
        corpus::record_folder_origin(call, &scope, proj)
            .await
            .map_err(|err| call.collapse_hidden(err))?;
    }
    let explicit_space_id = match explicit_space {
        Some(sp) => {
            let resolved = match preloaded_explicit_space {
                Some(resolved) => {
                    let matching_project = project
                        .as_ref()
                        .filter(|proj| proj.space_id == resolved.scope().space_id);
                    session::admit_in_app_address(call, &resolved, matching_project).await?;
                    resolved
                }
                None if admitted_project_slug
                    .as_ref()
                    .is_some_and(|(proj_slug, _)| {
                        SpaceId::parse(sp).is_err()
                            && notarium_syntax::unicode::lookup_key(sp)
                                == notarium_syntax::unicode::lookup_key(proj_slug)
                    }) =>
                {
                    let (_, resolved) = admitted_project_slug.as_ref().expect("checked above");
                    let matching_project = project
                        .as_ref()
                        .filter(|proj| proj.space_id == resolved.scope().space_id);
                    session::admit_in_app_address(call, resolved, matching_project).await?;
                    resolved.clone()
                }
                None => {
                    let resolved = resolve_ability_explicit_space(call, sp).await?;
                    let matching_project = project
                        .as_ref()
                        .filter(|proj| proj.space_id == resolved.scope().space_id);
                    session::admit_in_app_address(call, &resolved, matching_project).await?;
                    resolved
                }
            };
            let space_id = resolved.scope().space_id.clone();
            if let Some(Some(prev)) = space_cache.get(&space_id) {
                prev.scope().check(resolved.scope())?;
            }
            space_cache.insert(space_id.clone(), Some(resolved));
            if let Some(proj) = &project
                && proj.space_id != space_id
            {
                if !external && is_foreign_non_instance(call, &proj.space_id) {
                    let _ = admit_foreign_ability_target(
                        call,
                        &mut space_cache,
                        &proj.space_id,
                        Some(proj),
                    )
                    .await?;
                }
                if !external && is_foreign_non_instance(call, &space_id) {
                    let _ = admit_foreign_ability_target(call, &mut space_cache, &space_id, None)
                        .await?;
                } else if !external && call.auth.is_instance_space(&space_id) {
                    let _ = admit_instance_skill_space(call, &mut space_cache, &space_id).await?;
                }
                return Err(invalid(ValidationReason::ScopeMismatch));
            }
            if !external && is_foreign_non_instance(call, &space_id) {
                let matching_proj = project.as_ref().filter(|p| p.space_id == space_id);
                let _ =
                    admit_foreign_ability_target(call, &mut space_cache, &space_id, matching_proj)
                        .await?;
            }
            Some(space_id)
        }
        None => {
            if !external
                && let Some(proj) = &project
                && is_foreign_non_instance(call, &proj.space_id)
            {
                let _ = admit_foreign_ability_target(
                    call,
                    &mut space_cache,
                    &proj.space_id,
                    Some(proj),
                )
                .await?;
            }
            None
        }
    };
    Ok(AbilityTargetScope {
        explicit_space_id,
        project,
        project_is_implicit_default,
        default_space,
        space_cache,
    })
}

#[allow(clippy::type_complexity)]
async fn collect_candidates_in_scope(
    call: &ToolCallContext<'_>,
    plan: AbilityScanPlan,
    system_only: bool,
    include_all_projects: bool,
) -> Result<
    (
        Vec<AbilitySummary>,
        Option<FolderRef>,
        std::collections::HashMap<SpaceId, Option<SpaceContext>>,
    ),
    PortError,
> {
    let external = matches!(call.target, EgressTarget::ExternalMcp);
    let AbilityScanPlan {
        instance_space,
        default_space: _,
        target_spaces,
        bound_scopes: _,
        mut space_cache,
        project,
    } = plan;
    if system_only {
        let items = if in_app_allows_system_abilities(call) {
            list_system_abilities(&call.account())
        } else {
            Vec::new()
        };
        return Ok((items, project, space_cache));
    }

    let mut out = Vec::new();
    if in_app_allows_system_abilities(call) {
        out.extend(list_system_abilities(&call.account()));
    }

    if let Some(instance_id) = instance_space {
        let items = scan_instance_abilities(call, &mut space_cache, &instance_id).await?;
        if out.len().saturating_add(items.len()) > MAX_ABILITY_CANDIDATES {
            return Err(invalid(ValidationReason::BudgetExceeded));
        }
        out.extend(items);
    }

    let mut projects_scanned = 0_usize;
    for (space_id, proj_folder) in target_spaces {
        let Some(Some(ctx)) = space_cache.get(&space_id).cloned() else {
            continue;
        };
        let can_read_skills = ctx
            .auth()
            .spaces()
            .get(&space_id)
            .is_some_and(|grant| grant.read_classes.contains(&DocClass::Skill))
            || ctx.auth().has_readonly_abilities_in_space(&space_id);
        if !can_read_skills {
            continue;
        }
        let selection = if call.is_in_app() {
            match call.provider_selection(&ctx).await {
                Ok(selection) => selection,
                Err(err) if corpus::hidden(&err) => continue,
                Err(err) => return Err(err),
            }
        } else {
            None
        };
        let is_wide = ctx.auth().can_access_space_wide(&space_id)
            && selection
                .as_ref()
                .is_some_and(|sel| sel.project_only.is_none());
        let skills_allowed = !matches!(ctx.auth().kind(), PrincipalKind::Keeper(_))
            && selection
                .as_ref()
                .is_some_and(|sel| sel.policy.allowed_classes.contains(&DocClass::Skill));
        if call.is_in_app() && skills_allowed {
            let project = if is_wide {
                None
            } else {
                selection
                    .as_ref()
                    .and_then(|sel| sel.project_only.as_ref().map(|p| p.folder_id.clone()))
                    .or_else(|| proj_folder.clone())
            };
            call.record_class_scope(ClassEgressScope {
                space_id: space_id.clone(),
                project,
                class: DocClass::Skill,
            })?;
        }
        let mut seen_ids = BTreeSet::new();
        let mut add_skills = |result: Result<Vec<AbilitySummary>, PortError>| {
            let items = match result {
                Ok(items) => items,
                Err(err) if corpus::hidden(&err) => return Ok(()),
                Err(err) => return Err(err),
            };
            for item in items {
                if seen_ids.insert(item.reference.identity.clone()) {
                    if out.len() >= MAX_ABILITY_CANDIDATES {
                        return Err(invalid(ValidationReason::BudgetExceeded));
                    }
                    out.push(item);
                }
            }
            Ok(())
        };
        let list_res = call
            .registry
            .catalog
            .list_space_abilities(call.refresh_space(&ctx)?, proj_folder.clone())
            .await;
        add_skills(list_res)?;
        if include_all_projects && proj_folder.is_none() {
            if is_wide {
                call.record_space_metadata(&space_id)?;
            }
            let mut cursor = None;
            for _ in 0..64 {
                let page = match call
                    .registry
                    .catalog
                    .projects(
                        call.refresh_space(&ctx)?,
                        ProjectVisibility::IncludeArchived,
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
                    let proj_res = call
                        .registry
                        .catalog
                        .list_project_abilities(call.refresh_space(&ctx)?, batch_projects)
                        .await;
                    add_skills(proj_res)?;
                }
                match page.continuation {
                    Some(next) if cursor.as_ref() != Some(&next) => cursor = Some(next),
                    _ => break,
                }
            }
        }
    }

    if !external {
        let mut admitted = Vec::with_capacity(out.len());
        for item in out {
            let Some(meta) = &item.metadata else {
                admitted.push(item);
                continue;
            };
            let space_id = meta.reference().space_id.clone();
            let Some(scope) = cached_space_ctx(call, &space_id, &mut space_cache).await? else {
                continue;
            };
            let refreshed = call.refresh_space(&scope)?;
            match corpus::note_metadata_visible_preflight(call, &refreshed, meta).await {
                Ok(()) => admitted.push(item),
                Err(err) if corpus::hidden(&err) => {}
                Err(err) => return Err(err),
            }
        }
        out = admitted;
    }

    Ok((out, project, space_cache))
}

async fn list(call: &mut ToolCallContext<'_>, args: ListArgs) -> Result<Value, PortError> {
    let page = list_with_project(call, args, None, true).await?;
    let mut payload = json!({ "items": page.items });
    if let Some(next_cursor) = page.next_cursor {
        payload["nextCursor"] = json!(next_cursor);
    }
    Ok(payload)
}

async fn list_with_project(
    call: &mut ToolCallContext<'_>,
    args: ListArgs,
    project_ref: Option<&FolderRef>,
    emit_cursor: bool,
) -> Result<SessionAbilities, PortError> {
    let view = args.view.unwrap_or(View::Runtime);
    let external = matches!(call.target, EgressTarget::ExternalMcp);
    let include_muted = external && args.include_muted.unwrap_or(view == View::Authoring);
    let raw_limit = args.limit.unwrap_or(DEFAULT_LIST_LIMIT as u16);
    if raw_limit == 0 || usize::from(raw_limit) > DEFAULT_LIST_LIMIT {
        return Err(invalid(ValidationReason::InvalidLimit));
    }
    let limit = usize::from(raw_limit);
    let filter_kind = args.kind.map(AbilityKind::from);
    let needle = args.q.as_deref().map(notarium_syntax::unicode::lookup_key);
    let continuation = args
        .cursor
        .as_deref()
        .map(|raw| {
            call.registry
                .ability_cursors
                .open(call.auth.principal(), raw)
        })
        .transpose()?;
    let static_fingerprint = ability_static_fingerprint(
        call,
        view,
        filter_kind,
        args.scope,
        include_muted,
        needle.as_deref(),
    )?;
    let ignore_session_project_hint =
        view == View::Authoring && args.project.is_none() && project_ref.is_none();
    let explicit_project_constraint = project_ref.is_some() || args.project.is_some();

    let mut preloaded_episode_owned: Option<AgentEpisode> = None;
    let mut preloaded_hint: Option<Option<FolderRef>> = None;
    let mut preloaded_default: Option<Option<(SpaceId, Option<FolderId>)>> = None;
    let mut preloaded_explicit_space: Option<SpaceContext> = None;
    let mut preloaded_project_space: Option<SpaceContext> = None;
    if let Some(saved) = &continuation {
        if saved.static_fingerprint != static_fingerprint {
            return Err(invalid(ValidationReason::CursorScopeMismatch));
        }
        let cross_space_mismatch = |space_id: &SpaceId| {
            saved
                .target_space
                .as_ref()
                .or(saved.default_space.as_ref())
                .is_some_and(|prev| prev != space_id)
                || (saved.target_space.is_none()
                    && saved.default_space.is_none()
                    && (external
                        || call
                            .auth
                            .pinned_write_space()
                            .is_some_and(|pin| pin != space_id)))
        };
        enum RawStage2Space {
            ById(SpaceId),
            ByHistory(HistoryScope),
        }
        let mut explicit_raw: Option<RawStage2Space> = None;
        let mut project_raw: Option<RawStage2Space> = None;
        let resolved_explicit_space = if let Some(sp) = args.space.as_deref() {
            if let Ok(id) = SpaceId::parse(sp)
                && call.auth.spaces().contains_key(&id)
            {
                if cross_space_mismatch(&id) {
                    return Err(DomainError::ResourceNotFound.into());
                }
                explicit_raw = Some(RawStage2Space::ById(id.clone()));
                Some(id)
            } else {
                check_static_foreign_ability_space_id(call, sp)?;
                let history = session::space_history_by_slug(call, sp).await?;
                if cross_space_mismatch(&history.space_id) {
                    return Err(DomainError::ResourceNotFound.into());
                }
                let space_id = history.space_id.clone();
                explicit_raw = Some(RawStage2Space::ByHistory(history));
                Some(space_id)
            }
        } else {
            None
        };
        let stored_episode_hint =
            if !explicit_project_constraint && let Some(ep_id) = args.session.as_ref() {
                if external {
                    let ep = call
                        .registry
                        .control
                        .get_episode(call.account(), ep_id.clone())
                        .await?;
                    if ep
                        .diagnostics
                        .contains(&EpisodeDiagnostic::ProjectUnavailable)
                        && !ignore_session_project_hint
                        && (resolved_explicit_space.is_none()
                            || resolved_explicit_space == ep.unavailable_project_space)
                    {
                        if ep
                            .unavailable_project_space
                            .as_ref()
                            .is_some_and(cross_space_mismatch)
                        {
                            return Err(DomainError::ResourceNotFound.into());
                        }
                        if resolved_explicit_space == saved.explicit_space_id {
                            return Err(DomainError::ResourceNotFound.into());
                        }
                    }
                    let hint = ep.project_hint.clone();
                    preloaded_episode_owned = Some(ep);
                    hint
                } else {
                    let hint = call
                        .registry
                        .control
                        .episode_project_hint(call.account(), ep_id.clone())
                        .await?;
                    preloaded_hint = Some(hint.clone());
                    hint
                }
            } else {
                None
            };
        let mut has_project_target = false;
        if let Some(proj) = project_ref {
            if cross_space_mismatch(&proj.space_id) {
                return Err(DomainError::ResourceNotFound.into());
            }
            has_project_target = true;
        } else if let Some(handle) = args.project.as_deref() {
            let (space_slug, _) = session::project_handle(handle)?;
            if !(explicit_raw.is_some()
                && args.space.as_deref().is_some_and(|sp| {
                    SpaceId::parse(sp).is_err()
                        && notarium_syntax::unicode::lookup_key(sp)
                            == notarium_syntax::unicode::lookup_key(space_slug)
                }))
            {
                let history = session::space_history_by_slug(call, space_slug).await?;
                if cross_space_mismatch(&history.space_id) {
                    return Err(DomainError::ResourceNotFound.into());
                }
                project_raw = Some(RawStage2Space::ByHistory(history));
            }
            has_project_target = true;
        } else if let Some(space_id) = resolved_explicit_space.as_ref() {
            let grant_root = call
                .auth
                .spaces()
                .get(space_id)
                .and_then(|g| g.project_root.as_ref())
                .is_some();
            let in_app_primary = matches!(
                &call.target,
                EgressTarget::InAppProvider {
                    primary_project: Some(pp),
                    ..
                } if &pp.space_id == space_id
            );
            let same_space_hint = !ignore_session_project_hint
                && stored_episode_hint
                    .as_ref()
                    .is_some_and(|hint| &hint.space_id == space_id);
            has_project_target = if ignore_session_project_hint {
                grant_root || in_app_primary
            } else {
                same_space_hint || in_app_primary || grant_root
            };
        } else {
            if let Some(hint) = stored_episode_hint.as_ref() {
                if !call.auth.spaces().contains_key(&hint.space_id)
                    || cross_space_mismatch(&hint.space_id)
                {
                    return Err(DomainError::ResourceNotFound.into());
                }
                has_project_target = true;
            }
            if !has_project_target
                && let EgressTarget::InAppProvider {
                    primary_project: Some(pp),
                    ..
                } = &call.target
            {
                if cross_space_mismatch(&pp.space_id) {
                    return Err(DomainError::ResourceNotFound.into());
                }
                has_project_target = true;
            }
        }
        if resolved_explicit_space.is_none() && !has_project_target {
            let current_default = session::default_space_and_project_pin(call).await?;
            let current_default_space = current_default.as_ref().map(|(space_id, _)| space_id);
            if saved
                .target_space
                .as_ref()
                .or(saved.default_space.as_ref())
                .is_some_and(|prev| Some(prev) != current_default_space)
            {
                return Err(DomainError::ResourceNotFound.into());
            }
            if current_default
                .as_ref()
                .is_some_and(|(_, root)| root.is_some())
            {
                has_project_target = true;
            }
            preloaded_default = Some(current_default);
        }
        if resolved_explicit_space != saved.explicit_space_id {
            return Err(invalid(ValidationReason::CursorScopeMismatch));
        }
        if has_project_target != saved.resolved_project.is_some() {
            return Err(invalid(ValidationReason::CursorScopeMismatch));
        }
        if let Some(raw) = explicit_raw {
            preloaded_explicit_space = Some(match raw {
                RawStage2Space::ById(id) => resolve_ability_space_by_id(call, &id).await?,
                RawStage2Space::ByHistory(history) => {
                    confine_ability_space_history(call, history).await?
                }
            });
        }
        if let Some(raw) = project_raw {
            let resolved_space = match raw {
                RawStage2Space::ById(id) => resolve_ability_space_by_id(call, &id).await?,
                RawStage2Space::ByHistory(history) => {
                    confine_ability_space_history(call, history).await?
                }
            };
            if let Some(explicit) = preloaded_explicit_space.as_ref()
                && explicit.scope().space_id == resolved_space.scope().space_id
            {
                explicit.scope().check(resolved_space.scope())?;
            }
            preloaded_project_space = Some(resolved_space);
        } else if args.project.is_some()
            && project_ref.is_none()
            && let Some(explicit) = preloaded_explicit_space.as_ref()
        {
            preloaded_project_space = Some(explicit.clone());
        }
    }

    let system_only = args.scope == Some(ScopeFilter::System) && view == View::Authoring;
    let enumerate_space_projects =
        ignore_session_project_hint && matches!(args.scope, None | Some(ScopeFilter::Project));

    let target_scope = resolve_ability_target_scope(
        call,
        AbilityTargetQuery {
            explicit_space: args.space.as_deref(),
            explicit_project: args.project.as_deref(),
            project_ref,
            episode: args.session.as_ref(),
            include_all_projects: ignore_session_project_hint,
        },
        PreloadedAbilityScope {
            episode: preloaded_episode_owned.as_ref(),
            hint: preloaded_hint,
            default: preloaded_default,
            explicit_space: preloaded_explicit_space,
            project_space: preloaded_project_space,
        },
    )
    .await?;
    let current_target_space = target_scope
        .project
        .as_ref()
        .map(|p| p.space_id.clone())
        .or_else(|| target_scope.explicit_space_id.clone());
    let current_explicit_space_id = target_scope.explicit_space_id.clone();
    let current_resolved_project = target_scope.project.clone();

    if let Some(saved) = &continuation {
        if let (Some(prev_sp), Some(cur_sp)) = (&saved.target_space, &current_target_space)
            && prev_sp != cur_sp
        {
            return Err(DomainError::ResourceNotFound.into());
        }
        if saved.target_space != current_target_space
            || saved.explicit_space_id != current_explicit_space_id
            || saved.resolved_project != current_resolved_project
        {
            return Err(invalid(ValidationReason::CursorScopeMismatch));
        }
    }

    let include_instance = !system_only
        && matches!(
            args.scope,
            None | Some(ScopeFilter::Instance) | Some(ScopeFilter::System)
        );
    let plan = build_ability_scan_plan(call, target_scope, system_only, include_instance).await?;
    let current_default_space = plan.default_space.clone();
    let bound_scopes = plan.bound_scopes.clone();

    let cursor_after = match continuation {
        Some(saved) => {
            if let Err(err) = verify_bound_ability_scopes(&saved.scopes, &bound_scopes) {
                if !external
                    && saved
                        .scopes
                        .iter()
                        .any(|prev| bound_scopes.iter().all(|cur| cur.space_id != prev.space_id))
                {
                    return Err(DomainError::ResourceNotFound.into());
                }
                return Err(err);
            }
            Some(saved.after)
        }
        None => None,
    };

    let mutes = call
        .registry
        .control
        .ability_mute_filter(call.account())
        .await?;
    let (candidates, _resolved_project, mut space_cache) =
        collect_candidates_in_scope(call, plan, system_only, enumerate_space_projects).await?;

    let mut best_prec: BTreeMap<(u8, String), u8> = BTreeMap::new();
    let eligible: Vec<(AbilitySummary, bool)> = candidates
        .into_iter()
        .filter_map(|item| {
            let muted = mutes.is_muted(&item.reference);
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
                    best_prec
                        .entry(key)
                        .and_modify(|best| {
                            if prec < *best {
                                *best = prec;
                            }
                        })
                        .or_insert(prec);
                }
            }
            if muted && !include_muted {
                return None;
            }
            Some((item, muted))
        })
        .collect();

    let matches_needle = |item: &AbilitySummary| -> bool {
        let Some(q) = &needle else {
            return true;
        };
        notarium_syntax::unicode::lookup_key(&item.name).contains(q)
            || item
                .description
                .as_deref()
                .is_some_and(|d| notarium_syntax::unicode::lookup_key(d).contains(q))
    };

    let mut seen = BTreeSet::new();
    let mut items: Vec<(AbilitySummary, bool)> = Vec::new();
    for (item, muted) in eligible {
        if view == View::Runtime && !muted {
            let key = (
                match item.kind {
                    AbilityKind::Role => 0_u8,
                    AbilityKind::Skill => 1_u8,
                },
                item.name.clone(),
            );
            if let Some(&best) = best_prec.get(&key)
                && best != item.reference.scope.precedence()
            {
                continue;
            }
        }
        if args
            .scope
            .is_some_and(|scope_filter| !scope_matches_filter(&item.reference.scope, scope_filter))
        {
            continue;
        }
        if !matches_needle(&item) {
            continue;
        }
        if view != View::Runtime || seen.insert(item.reference.identity.clone()) {
            items.push((item, muted));
        }
    }
    let mut keyed: Vec<(AbilitySortKey, AbilitySummary, bool)> = items
        .into_iter()
        .map(|(item, muted)| {
            let key = (
                item.reference.scope.precedence(),
                item.name.clone(),
                item.reference.identity.mute_key(),
            );
            (key, item, muted)
        })
        .collect();
    keyed.sort_by(|(a, _, _), (b, _, _)| a.cmp(b));
    if let Some(after) = &cursor_after {
        keyed.retain(|(key, _, _)| key > after);
    }

    let mut witnesser = PageWitnesser::<Value, AbilitySortKey>::new(limit);
    for (key, item, muted) in keyed {
        let step = witnesser
            .push_candidate(
                key,
                || async {
                    if let Some(meta) = &item.metadata {
                        let space_id = &meta.reference().space_id;
                        let Some(scope) = cached_space_ctx(call, space_id, &mut space_cache).await?
                        else {
                            return Ok(None);
                        };
                        corpus::note_metadata(call, &scope, meta).await?;
                    } else if matches!(item.reference.identity, AbilityIdentity::System { .. })
                        && !record_omitted_skill_metadata(call, &item, &mut space_cache).await?
                    {
                        return Ok(None);
                    }
                    Ok(Some((item, muted)))
                },
                |(item, muted)| {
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
                    Ok(row)
                },
            )
            .await?;
        if step == Step::Stop {
            break;
        }
    }
    let page = witnesser.finish();

    let truncated = page.has_more();
    let next_cursor = if emit_cursor
        && truncated
        && let Some(last_key) = page.last_key().cloned()
    {
        Some(call.registry.ability_cursors.insert(
            call.auth.principal().clone(),
            AbilityContinuation {
                static_fingerprint,
                target_space: current_target_space,
                default_space: current_default_space,
                explicit_space_id: current_explicit_space_id,
                resolved_project: current_resolved_project,
                scopes: bound_scopes,
                after: last_key,
            },
        )?)
    } else {
        None
    };
    Ok(SessionAbilities {
        items: page.items,
        truncated,
        next_cursor,
    })
}

pub(super) enum ExplicitAbility {
    Key(AbilityIdentity),
    Loaded(Box<AbilitySummary>),
}

impl ExplicitAbility {
    fn identity(&self) -> &AbilityIdentity {
        match self {
            Self::Key(identity) => identity,
            Self::Loaded(summary) => &summary.reference.identity,
        }
    }

    fn into_identity(self) -> AbilityIdentity {
        match self {
            Self::Key(identity) => identity,
            Self::Loaded(summary) => summary.reference.identity,
        }
    }

    pub(super) async fn into_summary(
        self,
        call: &ToolCallContext<'_>,
    ) -> Result<AbilitySummary, PortError> {
        match self {
            Self::Loaded(summary) => Ok(*summary),
            Self::Key(identity) => {
                if call.is_in_app()
                    && let AbilityIdentity::Note { note } = &identity
                {
                    let ctx = session::space(call, &note.space_id)
                        .await
                        .map_err(|err| call.collapse_hidden(err))?;
                    let account = AccountContext::new(ctx.auth().clone(), call.budget());
                    return call
                        .registry
                        .catalog
                        .ability_summary(account, identity)
                        .await;
                }
                call.ability_summary(identity).await
            }
        }
    }
}

pub(super) async fn parse_explicit_identity(
    call: &ToolCallContext<'_>,
    raw: &str,
) -> Result<Option<AbilityIdentity>, PortError> {
    Ok(parse_explicit_identity_scoped(call, raw, None, None, true)
        .await?
        .map(ExplicitAbility::into_identity))
}

async fn scoped_note_identity<F, Fut>(
    registry: &ToolRegistry,
    mut account_for_space: F,
    note_id: NoteId,
    primary: &SpaceId,
    instance: Option<&SpaceId>,
    project_allowed: impl Fn(&FolderId) -> bool,
) -> Result<Option<AbilitySummary>, PortError>
where
    F: FnMut(&SpaceId) -> Fut,
    Fut: std::future::Future<Output = Result<Option<AccountContext>, PortError>>,
{
    for space_id in std::iter::once(primary).chain(instance.filter(|id| *id != primary)) {
        let Some(account) = account_for_space(space_id).await? else {
            continue;
        };
        let identity = AbilityIdentity::Note {
            note: NoteRef {
                space_id: space_id.clone(),
                note_id: note_id.clone(),
            },
        };
        match registry.catalog.ability_summary(account, identity).await {
            Ok(summary)
                if match &summary.reference.scope {
                    AbilityScope::Project(folder) => {
                        &folder.space_id == primary && project_allowed(&folder.folder_id)
                    }
                    AbilityScope::Space(space) => space == primary,
                    AbilityScope::Instance => true,
                    AbilityScope::System => false,
                } =>
            {
                return Ok(Some(summary));
            }
            Ok(_) => {}
            Err(err) if corpus::hidden(&err) => {}
            Err(err) => return Err(err),
        }
    }
    Ok(None)
}

fn grant_matches_project(call: &ToolCallContext<'_>, owner_project: &FolderRef) -> bool {
    call.auth
        .spaces()
        .get(&owner_project.space_id)
        .is_some_and(|grant| grant.project_root.as_ref() == Some(&owner_project.folder_id))
}

pub(super) async fn parse_explicit_identity_scoped(
    call: &ToolCallContext<'_>,
    raw: &str,
    scoped_space: Option<&SpaceId>,
    project: Option<&FolderRef>,
    allow_any_project: bool,
) -> Result<Option<ExplicitAbility>, PortError> {
    let trimmed = raw.trim();
    if let Ok(identity) = AbilityIdentity::parse_mute_key(trimmed) {
        return Ok(Some(ExplicitAbility::Key(identity)));
    }
    if let Ok(note_id) = NoteId::parse(trimmed) {
        let target_space = scoped_space.or_else(|| {
            call.is_in_app()
                .then(|| call.auth.pinned_write_space())
                .flatten()
        });
        if let Some(space_id) = target_space {
            let summary = Box::pin(scoped_note_identity(
                call.registry,
                |candidate_space| {
                    let candidate_space = candidate_space.clone();
                    async move {
                        if call.is_in_app() {
                            match resolve_ability_space_by_id(call, &candidate_space).await {
                                Ok(ctx) => {
                                    if call.auth.is_instance_space(&candidate_space) {
                                        if ctx.auth().spaces().get(&candidate_space).is_none_or(
                                            |grant| !grant.read_classes.contains(&DocClass::Skill),
                                        ) {
                                            return Ok(None);
                                        }
                                        call.record_class_scope(ClassEgressScope {
                                            space_id: candidate_space,
                                            project: None,
                                            class: DocClass::Skill,
                                        })?;
                                    }
                                    Ok(Some(AccountContext::new(ctx.auth().clone(), call.budget())))
                                }
                                Err(err) if corpus::hidden(&err) => Ok(None),
                                Err(err) => Err(err),
                            }
                        } else {
                            Ok(Some(call.account()))
                        }
                    }
                },
                note_id,
                space_id,
                call.auth.instance_space(),
                |id| allow_any_project || project.is_some_and(|p| &p.folder_id == id),
            ))
            .await?
            .ok_or(DomainError::ResourceNotFound)?;
            return Ok(Some(ExplicitAbility::Loaded(Box::new(summary))));
        }
        let mut matched: Option<AbilitySummary> = None;
        for summary in call
            .registry
            .catalog
            .locate_ability_summaries(call.account(), note_id)
            .await?
        {
            let scope_ok = match &summary.reference.scope {
                AbilityScope::Project(folder) => {
                    allow_any_project
                        || project.is_some_and(|p| p == folder)
                        || (project.is_none() && grant_matches_project(call, folder))
                }
                AbilityScope::Space(_) | AbilityScope::Instance => true,
                AbilityScope::System => false,
            };
            if scope_ok && matched.replace(summary).is_some() {
                return Err(invalid(ValidationReason::ScopeMismatch));
            }
        }
        let summary = matched.ok_or(DomainError::ResourceNotFound)?;
        return Ok(Some(ExplicitAbility::Loaded(Box::new(summary))));
    }
    Ok(None)
}

struct ResolvedAbility {
    summary: AbilitySummary,
    muted: bool,
    project: Option<FolderRef>,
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
    preloaded_episode: Option<&AgentEpisode>,
    allow_muted: bool,
) -> Result<ResolvedAbility, PortError> {
    let trimmed = selector.trim();
    let explicit_syntax = trimmed.starts_with("note:") || trimmed.starts_with("system:");
    let mut preloaded_explicit_space = None;
    let mut preloaded_project_space = None;
    if explicit_syntax {
        let identity = AbilityIdentity::parse_mute_key(trimmed)
            .map_err(|_| invalid(ValidationReason::InvalidId))?;
        if call.is_in_app()
            && let AbilityIdentity::Note { note } = identity
            && is_foreign_non_instance(call, &note.space_id)
        {
            require_static_foreign_ability_grant(call, &note.space_id)?;
            if let Some(handle) = explicit_project {
                let (space, _) = session::project_handle(handle)?;
                if let Some(sp) = explicit_space {
                    check_static_foreign_ability_space_id(call, sp)?;
                }
                let project_space = resolve_ability_space_by_slug(call, space).await?;
                let project_space_id = project_space.scope().space_id.clone();
                if call.auth.pinned_write_space() == Some(&project_space_id) {
                    let explicit_resolved = match explicit_space {
                        Some(sp)
                            if SpaceId::parse(sp).is_err()
                                && notarium_syntax::unicode::lookup_key(sp)
                                    == notarium_syntax::unicode::lookup_key(space) =>
                        {
                            Some(project_space.clone())
                        }
                        Some(sp) => Some(resolve_ability_explicit_space(call, sp).await?),
                        None => None,
                    };
                    let same_space = explicit_resolved
                        .as_ref()
                        .is_none_or(|resolved| resolved.scope().space_id == project_space_id);
                    if same_space {
                        return Err(DomainError::ResourceNotFound.into());
                    }
                    preloaded_explicit_space = explicit_resolved;
                }
                preloaded_project_space = Some(project_space);
            }
        }
    }
    if !explicit_syntax && NoteId::parse(trimmed).is_err() {
        let _ = normalize_ability_name(trimmed)?;
    }
    let external = matches!(call.target, EgressTarget::ExternalMcp);
    let mutes = call
        .registry
        .control
        .ability_mute_filter(call.account())
        .await?;
    let mut target_scope = resolve_ability_target_scope(
        call,
        AbilityTargetQuery {
            explicit_space,
            explicit_project,
            project_ref,
            episode,
            include_all_projects: false,
        },
        PreloadedAbilityScope {
            episode: preloaded_episode,
            explicit_space: preloaded_explicit_space,
            project_space: preloaded_project_space,
            ..PreloadedAbilityScope::default()
        },
    )
    .await?;
    let scoped_space = target_scope
        .explicit_space_id
        .as_ref()
        .or_else(|| target_scope.project.as_ref().map(|p| &p.space_id));

    let allow_any_project = allow_muted && target_scope.project.is_none();
    if let Some(explicit) = parse_explicit_identity_scoped(
        call,
        selector,
        scoped_space,
        target_scope.project.as_ref(),
        allow_any_project,
    )
    .await?
    {
        if let AbilityIdentity::Note { note } = explicit.identity()
            && !call.auth.is_instance_space(&note.space_id)
        {
            let incompatible_space = target_scope
                .explicit_space_id
                .as_ref()
                .is_some_and(|space_id| space_id != &note.space_id);
            let incompatible_project = !target_scope.project_is_implicit_default
                && target_scope
                    .project
                    .as_ref()
                    .is_some_and(|proj| proj.space_id != note.space_id);
            if incompatible_space || incompatible_project {
                return Err(DomainError::ResourceNotFound.into());
            }
        }
        if !external && let AbilityIdentity::Note { note } = explicit.identity() {
            if is_foreign_non_instance(call, &note.space_id) {
                let matching_proj = target_scope
                    .project
                    .as_ref()
                    .filter(|p| p.space_id == note.space_id);
                let _ = admit_foreign_ability_target(
                    call,
                    &mut target_scope.space_cache,
                    &note.space_id,
                    matching_proj,
                )
                .await?;
            } else if call.auth.is_instance_space(&note.space_id)
                && admit_instance_skill_space(call, &mut target_scope.space_cache, &note.space_id)
                    .await?
                    .is_none()
            {
                return Err(DomainError::ResourceNotFound.into());
            }
        }
        if matches!(explicit.identity(), AbilityIdentity::System { .. })
            && !in_app_allows_system_abilities(call)
        {
            return Err(invalid(ValidationReason::ClassEgressForbidden));
        }
        let summary = explicit.into_summary(call).await?;
        let muted = mutes.is_muted(&summary.reference);
        if muted && !allow_muted {
            return Err(DomainError::ResourceNotFound.into());
        }
        if let Some(kind) = expected_kind
            && summary.kind != kind
        {
            return Err(DomainError::ResourceNotFound.into());
        }
        if let Some(target_space) = &target_scope.explicit_space_id {
            let in_target_space = match &summary.reference.scope {
                AbilityScope::Project(owner_project) => &owner_project.space_id == target_space,
                AbilityScope::Space(owner_space) => owner_space == target_space,
                AbilityScope::Instance | AbilityScope::System => true,
            };
            if !in_target_space {
                return Err(DomainError::ResourceNotFound.into());
            }
        }
        if let Some(target_project) = &target_scope.project {
            let in_target_project = match &summary.reference.scope {
                AbilityScope::Project(owner_project) => owner_project == target_project,
                AbilityScope::Space(owner_space) => {
                    owner_space == &target_project.space_id
                        || target_scope.project_is_implicit_default
                }
                AbilityScope::Instance | AbilityScope::System => true,
            };
            if !in_target_project {
                return Err(DomainError::ResourceNotFound.into());
            }
        }
        let unscoped_external_grant_pin = |owner_project: &FolderRef| {
            target_scope.explicit_space_id.is_none()
                && matches!(call.target, EgressTarget::ExternalMcp)
                && grant_matches_project(call, owner_project)
        };
        if !allow_muted {
            validate_summary(&summary, summary.kind)?;
            if target_scope.project.is_none()
                && let AbilityScope::Project(owner_project) = &summary.reference.scope
                && !unscoped_external_grant_pin(owner_project)
            {
                return Err(DomainError::ResourceNotFound.into());
            }
        }
        return Ok(ResolvedAbility {
            summary,
            muted,
            project: target_scope.project,
        });
    }

    let wanted = normalize_ability_name(selector)?;
    let plan = build_ability_scan_plan(call, target_scope, false, true).await?;
    let (candidates, project, _space_cache) =
        collect_candidates_in_scope(call, plan, false, false).await?;
    let matches: Vec<AbilitySummary> = candidates
        .into_iter()
        .filter(|item| {
            item.name == wanted
                && expected_kind.is_none_or(|kind| item.kind == kind)
                && (allow_muted || (item.healthy && item.lifecycle == Lifecycle::Active))
                && (allow_muted || !mutes.is_muted(&item.reference))
                && (allow_muted
                    || match &item.reference.scope {
                        AbilityScope::Project(owner_project) => {
                            project.as_ref() == Some(owner_project)
                        }
                        _ => true,
                    })
        })
        .collect();
    let mut best = best_precedence_candidates(matches);
    if best.len() > 1 {
        return Err(invalid(ValidationReason::InvalidState));
    }
    let best = best.pop().ok_or(DomainError::ResourceNotFound)?;
    let muted = mutes.is_muted(&best.reference);
    Ok(ResolvedAbility {
        summary: best,
        muted,
        project,
    })
}

fn ability_instructions(body: &str) -> &str {
    notarium_syntax::lines::strip_ending(body.trim_start_matches(['\r', '\n']))
}

struct LoadedAbilityBody {
    instructions: String,
    foreign: bool,
    disclosure: AbilityBodyDisclosure,
}

enum AbilityBodyDisclosure {
    System,
    Note(Box<ClassifiedDocument>),
}

impl LoadedAbilityBody {
    fn record_disclosure(self, call: &ToolCallContext<'_>) -> Result<(String, bool), PortError> {
        match self.disclosure {
            AbilityBodyDisclosure::System => call.record_system_ability()?,
            AbilityBodyDisclosure::Note(doc) => call.record_note_document(&doc)?,
        }
        Ok((self.instructions, self.foreign))
    }
}

async fn load_ability_body(
    call: &ToolCallContext<'_>,
    summary: &AbilitySummary,
) -> Result<LoadedAbilityBody, PortError> {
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
                    .provider_selection(&primary_ctx)
                    .await?
                    .ok_or_else(|| invalid(ValidationReason::ClassEgressForbidden))?;
                let fenced =
                    notarium_core::classes::ClassEgressFence::system_ability(builtin, &sel.policy)?;
                fenced.text().to_owned()
            };
            Ok(LoadedAbilityBody {
                instructions: text,
                foreign: false,
                disclosure: AbilityBodyDisclosure::System,
            })
        }
        AbilityIdentity::Note { note } => {
            let ctx = resolve_ability_space_by_id(call, &note.space_id).await?;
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
            let metadata = snapshot.document.metadata();
            if snapshot.document.reference() != note
                || snapshot.document.revision() != &summary.reference.revision
                || snapshot.document.lifecycle() != Lifecycle::Active
                || metadata.current_lifecycle() != Lifecycle::Active
                || snapshot.current_ability_scope.as_ref() != Some(&summary.reference.scope)
            {
                return Err(DomainError::ResourceNotFound.into());
            }
            let carrier_text = if let Some(selection) =
                corpus::note_metadata_selection(call, &ctx, &metadata).await?
            {
                let content = notarium_core::classes::ClassEgressFence::provider(
                    snapshot.document.clone(),
                    ctx.auth(),
                    &selection.policy,
                )
                .map_err(|err| call.collapse_hidden(err.into()))?;
                content.text().to_owned()
            } else {
                notarium_core::classes::ClassEgressFence::mcp_note(&snapshot.document, ctx.auth())
                    .map_err(|err| call.collapse_hidden(err.into()))?
                    .to_owned()
            };
            let foreign = is_foreign_non_instance(call, &note.space_id);
            if call.is_in_app() && carrier_text.len() > MAX_IN_APP_BODY_BYTES {
                return Err(invalid(ValidationReason::BudgetExceeded));
            }
            let carrier = Carrier::scan(&carrier_text)?;
            let instructions = ability_instructions(carrier.body.slice(&carrier_text)?).to_owned();
            Ok(LoadedAbilityBody {
                instructions,
                foreign,
                disclosure: AbilityBodyDisclosure::Note(Box::new(snapshot.document)),
            })
        }
    }
}

async fn read_ability_body(
    call: &ToolCallContext<'_>,
    summary: &AbilitySummary,
) -> Result<(String, bool), PortError> {
    let loaded = load_ability_body(call, summary).await?;
    let (instructions, foreign) = loaded.record_disclosure(call)?;
    if foreign {
        call.auth.taint().mark_external_read();
    }
    Ok((instructions, foreign))
}

async fn record_omitted_skill_metadata(
    call: &ToolCallContext<'_>,
    skill: &AbilitySummary,
    space_cache: &mut std::collections::HashMap<SpaceId, Option<SpaceContext>>,
) -> Result<bool, PortError> {
    match &skill.reference.identity {
        AbilityIdentity::System { .. } => {
            if !in_app_allows_system_abilities(call) {
                return Ok(false);
            }
            let builtin = read_system_ability(&call.account(), &skill.reference)?;
            if call.is_in_app() {
                let Some(iap) = call.auth.in_app_provider() else {
                    return Ok(false);
                };
                let Some(primary_ctx) =
                    cached_space_ctx(call, &iap.primary_space, space_cache).await?
                else {
                    return Ok(false);
                };
                let sel = match call.provider_selection(&primary_ctx).await {
                    Ok(Some(sel)) => sel,
                    Ok(None) => return Ok(false),
                    Err(err) if corpus::hidden(&err) => return Ok(false),
                    Err(err) => return Err(err),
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
            let Some(ctx) = cached_space_ctx(call, &note.space_id, space_cache).await? else {
                return Ok(false);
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
        None,
        allow_muted,
    )
    .await?;
    let summary = resolved.summary;
    let muted = resolved.muted;
    let (instructions, _) = read_ability_body(call, &summary).await?;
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

pub(super) async fn resolve_attached_skills_with<A, F, Fut>(
    catalog: &dyn ControlCatalogPort,
    account: A,
    instance_space: Option<&SpaceId>,
    allow_system: bool,
    space_ctx: F,
    role: &AbilitySummary,
    mutes: &AbilityMuteFilter,
) -> Result<Vec<AbilitySummary>, PortError>
where
    A: Fn() -> AccountContext,
    F: FnMut(&SpaceId) -> Fut,
    Fut: std::future::Future<Output = Result<SpaceContext, PortError>>,
{
    Box::pin(resolve_attached_skills_inner(
        catalog,
        account,
        instance_space,
        allow_system,
        space_ctx,
        role,
        mutes,
        None,
    ))
    .await
}

#[allow(clippy::too_many_arguments)]
async fn resolve_attached_skills_inner<A, F, Fut>(
    catalog: &dyn ControlCatalogPort,
    account: A,
    instance_space: Option<&SpaceId>,
    allow_system: bool,
    mut space_ctx: F,
    role: &AbilitySummary,
    mutes: &AbilityMuteFilter,
    in_app_call: Option<&ToolCallContext<'_>>,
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
    let mut in_app_space_cache: std::collections::HashMap<SpaceId, Option<SpaceContext>> =
        std::collections::HashMap::new();
    let mut out = Vec::with_capacity(role.skill_links.len());
    let mut seen = BTreeSet::new();
    for link in &role.skill_links {
        let resolved = match link {
            AbilitySkillLink::System(name) => {
                if !allow_system {
                    continue;
                }
                let id = AbilityIdentity::System { name: name.clone() };
                match catalog.ability_summary(account(), id).await {
                    Ok(summary) => (!mutes.is_muted(&summary.reference)).then_some(summary),
                    Err(err) if corpus::hidden(&err) => None,
                    Err(err) => return Err(err),
                }
            }
            AbilitySkillLink::Note { space_id, note_id } => {
                let mut spaces = Vec::new();
                if let Some(space) = space_id {
                    let scope_compatible = (instance_space == Some(space)
                        && role.reference.scope.can_attach(&AbilityScope::Instance))
                        || match &role.reference.scope {
                            AbilityScope::Project(p) => &p.space_id == space,
                            AbilityScope::Space(s) => s == space,
                            AbilityScope::Instance | AbilityScope::System => false,
                        };
                    if scope_compatible {
                        spaces.push(space.clone());
                    }
                } else {
                    match &role.reference.scope {
                        AbilityScope::Project(p) => spaces.push(p.space_id.clone()),
                        AbilityScope::Space(s) => spaces.push(s.clone()),
                        AbilityScope::Instance | AbilityScope::System => {}
                    }
                    if let Some(inst) = instance_space
                        && role.reference.scope.can_attach(&AbilityScope::Instance)
                        && !spaces.contains(inst)
                    {
                        spaces.push(inst.clone());
                    }
                }
                let mut found = None;
                for space in spaces {
                    let id = AbilityIdentity::Note {
                        note: NoteRef {
                            space_id: space.clone(),
                            note_id: note_id.clone(),
                        },
                    };
                    let lookup_account =
                        if let Some(call) = in_app_call.filter(|call| call.is_in_app()) {
                            let ctx = if call.auth.is_instance_space(&space) {
                                admit_instance_skill_space(call, &mut in_app_space_cache, &space)
                                    .await?
                            } else {
                                cached_space_ctx(call, &space, &mut in_app_space_cache).await?
                            };
                            let Some(ctx) = ctx else {
                                continue;
                            };
                            AccountContext::new(ctx.auth().clone(), call.budget())
                        } else {
                            account()
                        };
                    match catalog.ability_summary(lookup_account, id).await {
                        Ok(summary) => {
                            if !role.reference.scope.can_attach(&summary.reference.scope) {
                                continue;
                            }
                            found = (!mutes.is_muted(&summary.reference)).then_some(summary);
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
                            if let Some(call) = in_app_call {
                                items.extend(
                                    scan_instance_abilities(
                                        call,
                                        &mut in_app_space_cache,
                                        instance_id,
                                    )
                                    .await?,
                                );
                            } else {
                                match space_ctx(instance_id).await {
                                    Ok(ctx) => {
                                        match catalog.list_space_abilities(ctx, None).await {
                                            Ok(found) => items.extend(found),
                                            Err(err) if corpus::hidden(&err) => {}
                                            Err(err) => return Err(err),
                                        }
                                    }
                                    Err(err) if corpus::hidden(&err) => {}
                                    Err(err) => return Err(err),
                                }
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
                        if let Some(call) = in_app_call
                            && call.is_in_app()
                        {
                            let mut visible = Vec::with_capacity(items.len());
                            for item in items {
                                let Some(meta) = &item.metadata else {
                                    visible.push(item);
                                    continue;
                                };
                                let space_id = meta.reference().space_id.clone();
                                let Some(refreshed) =
                                    cached_space_ctx(call, &space_id, &mut in_app_space_cache)
                                        .await?
                                else {
                                    continue;
                                };
                                match corpus::note_metadata_visible_preflight(
                                    call, &refreshed, meta,
                                )
                                .await
                                {
                                    Ok(()) => visible.push(item),
                                    Err(err) if corpus::hidden(&err) => {}
                                    Err(err) => return Err(err),
                                }
                            }
                            items = visible;
                        }
                        slug_pool.insert(items)
                    }
                };
                let unmuted_refs: Vec<&AbilitySummary> = pool
                    .iter()
                    .filter(|cand| !mutes.is_muted(&cand.reference))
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
            || mutes.is_muted(&skill.reference)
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
    mutes: &AbilityMuteFilter,
) -> Result<Vec<AbilitySummary>, PortError> {
    Box::pin(resolve_attached_skills_inner(
        call.registry.catalog.as_ref(),
        || call.account(),
        call.auth.instance_space(),
        in_app_allows_system_abilities(call),
        |space_id| {
            let space_id = space_id.clone();
            async move { session::space(call, &space_id).await }
        },
        role,
        mutes,
        Some(call),
    ))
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
    let mut space_cache: std::collections::HashMap<SpaceId, Option<SpaceContext>> =
        std::collections::HashMap::new();
    for skill in attached {
        let name_tokens = estimate_conservative_tokens(&skill.name);
        let desc_tokens = skill
            .description
            .as_deref()
            .map_or(0, estimate_conservative_tokens);
        let meta_tokens = name_tokens.saturating_add(desc_tokens);
        let skill_foreign_hint = matches!(
            &skill.reference.identity,
            AbilityIdentity::Note { note } if is_foreign_non_instance(call, &note.space_id)
        );
        let should_omit = match load_ability_body(call, &skill).await {
            Ok(loaded) => {
                let skill_tokens =
                    meta_tokens.saturating_add(estimate_conservative_tokens(&loaded.instructions));
                if used_tokens.saturating_add(skill_tokens) <= budget_tokens {
                    let (skill_body, skill_foreign) = loaded.record_disclosure(call)?;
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
                    None
                } else {
                    Some(loaded.foreign)
                }
            }
            Err(PortError::Domain(DomainError::ValidationFailed { diagnostic }))
                if diagnostic.reason == ValidationReason::BudgetExceeded
                    && !call.egress_overflowed() =>
            {
                Some(skill_foreign_hint)
            }
            Err(err) if corpus::hidden(&err) => None,
            Err(err) => return Err(err),
        };
        if let Some(skill_foreign) = should_omit
            && record_omitted_skill_metadata(call, &skill, &mut space_cache).await?
        {
            *foreign_observed |= skill_foreign;
            if used_tokens.saturating_add(meta_tokens) <= budget_tokens {
                *used_tokens = used_tokens.saturating_add(meta_tokens);
                omitted_skills.push(json!({
                    "ref": skill.reference.identity.mute_key(),
                    "name": skill.name,
                    "description": skill.description,
                    "scope": scope_json(&skill.reference.scope),
                }));
            } else if used_tokens.saturating_add(name_tokens) <= budget_tokens {
                *used_tokens = used_tokens.saturating_add(name_tokens);
                omitted_skills.push(json!({
                    "ref": skill.reference.identity.mute_key(),
                    "name": skill.name,
                    "description": Value::Null,
                    "scope": scope_json(&skill.reference.scope),
                }));
            }
        }
    }
    Ok((loaded_skills, omitted_skills))
}

async fn replay_bound_role_payload(
    call: &mut ToolCallContext<'_>,
    episode_id: &EpisodeId,
    saved: &RoleBindPlan,
    budget_tokens: usize,
    explicit_project_arg: bool,
    explicit_space_arg: bool,
) -> Result<Value, PortError> {
    let shape_valid = if explicit_project_arg {
        saved.project_hint.is_some() && !saved.clear_project_hint
    } else if !explicit_space_arg {
        saved.project_hint.is_none() && !saved.clear_project_hint
    } else {
        !(saved.project_hint.is_some() && saved.clear_project_hint)
    };
    if !shape_valid {
        return Err(invalid(ValidationReason::InvalidState));
    }
    if !saved.already_active {
        call.mark_plan_cached();
    }
    replay_bind_episode_role(call, episode_id, saved, true).await?;
    replay_pinned_role_payload(call, saved, Some(budget_tokens), false)
        .await
        .map_err(|err| {
            if !saved.already_active
                && !matches!(err, PortError::Domain(DomainError::ResourceNotFound))
            {
                super::note_tools::finish_commit_receipt_error(
                    "notarium.mcp.use-role.v1",
                    !call.has_real_commit(),
                    err,
                )
            } else {
                err
            }
        })?
        .ok_or_else(|| DomainError::ResourceNotFound.into())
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

    let can_replay_bind = kind == AbilityKind::Role
        && args.session.is_some()
        && !matches!(
            call.auth.kind(),
            PrincipalKind::AgentRun(_) | PrincipalKind::Keeper(_)
        );
    if can_replay_bind
        && let Some(episode_id) = &args.session
        && let Some(saved) = call
            .lookup_journal::<RoleBindPlan>("bind-episode-role")
            .await?
    {
        return replay_bound_role_payload(
            call,
            episode_id,
            &saved,
            budget_tokens,
            args.project.is_some(),
            args.space.is_some(),
        )
        .await;
    }

    struct PreparedAbilityUse {
        summary: AbilitySummary,
        project: Option<FolderRef>,
        instructions: String,
        used_tokens: usize,
        loaded_skills: Vec<Value>,
        omitted_skills: Vec<Value>,
    }

    let mut foreign_observed = false;
    let mut preloaded_episode: Option<AgentEpisode> = None;
    let prepared: Result<PreparedAbilityUse, PortError> = async {
        if let Some(ep_id) = args.session.as_ref()
            && kind == AbilityKind::Role
            && call.auth.is_external_principal()
        {
            preloaded_episode = Some(
                call.registry
                    .control
                    .get_episode(call.account(), ep_id.clone())
                    .await?,
            );
        }
        let resolved = resolve_ability(
            call,
            &selector,
            Some(kind),
            args.space.as_deref(),
            args.project.as_deref(),
            None,
            args.session.as_ref(),
            preloaded_episode.as_ref(),
            false,
        )
        .await?;
        let summary = resolved.summary;
        let project = resolved.project;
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
            return Ok(PreparedAbilityUse {
                summary,
                project,
                instructions,
                used_tokens,
                loaded_skills: Vec::new(),
                omitted_skills: Vec::new(),
            });
        }
        let mutes = call
            .registry
            .control
            .ability_mute_filter(call.account())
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
        Ok(PreparedAbilityUse {
            summary,
            project,
            instructions,
            used_tokens,
            loaded_skills,
            omitted_skills,
        })
    }
    .await;

    let PreparedAbilityUse {
        summary,
        project,
        instructions,
        used_tokens,
        loaded_skills,
        omitted_skills,
    } = match prepared {
        Ok(data) => data,
        Err(error)
            if can_replay_bind
                && matches!(
                    error,
                    PortError::Domain(
                        DomainError::ResourceNotFound
                            | DomainError::RevisionConflict { .. }
                            | DomainError::PathConflict { .. }
                            | DomainError::ValidationFailed { .. }
                    )
                ) =>
        {
            if let Some(episode_id) = &args.session
                && let Some(saved) = call
                    .lookup_journal::<RoleBindPlan>("bind-episode-role")
                    .await?
            {
                return replay_bound_role_payload(
                    call,
                    episode_id,
                    &saved,
                    budget_tokens,
                    args.project.is_some(),
                    args.space.is_some(),
                )
                .await;
            }
            return Err(error);
        }
        Err(error) => return Err(error),
    };

    if kind == AbilityKind::Skill {
        if foreign_observed {
            call.auth.taint().mark_external_read();
        }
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

    if let Some(episode_id) = &args.session
        && call.auth.is_external_principal()
    {
        let same_space_preserved = args.space.is_some()
            && args.project.is_none()
            && preloaded_episode.as_ref().is_some_and(|ep| {
                !ep.diagnostics
                    .contains(&EpisodeDiagnostic::ProjectUnavailable)
                    && ep.project_hint.is_some()
                    && ep.project_hint == project
            });
        let explicit_space_override =
            args.space.is_some() && args.project.is_none() && project.is_none();
        let explicit_project =
            if args.project.is_some() || (args.space.is_some() && !same_space_preserved) {
                project.as_ref()
            } else {
                None
            };
        let expected_project_hint = if explicit_project.is_some() {
            ExpectedEpisodeProject::Any
        } else {
            let ep = preloaded_episode
                .as_ref()
                .expect("preloaded episode is always loaded when args.session is Some");
            if ep
                .diagnostics
                .contains(&EpisodeDiagnostic::ProjectUnavailable)
            {
                ExpectedEpisodeProject::Unavailable
            } else {
                ExpectedEpisodeProject::exact(ep.project_hint.clone())
            }
        };
        let plan = bind_episode_role_from_mcp(
            call,
            episode_id,
            &summary,
            explicit_project,
            explicit_space_override,
            expected_project_hint,
        )
        .await?;
        if plan.role != summary.reference {
            let payload = replay_pinned_role_payload(call, &plan, Some(budget_tokens), false)
                .await
                .map_err(|err| {
                    if !plan.already_active
                        && !matches!(err, PortError::Domain(DomainError::ResourceNotFound))
                    {
                        super::note_tools::finish_commit_receipt_error(
                            "notarium.mcp.use-role.v1",
                            !call.has_real_commit(),
                            err,
                        )
                    } else {
                        err
                    }
                })?
                .ok_or(DomainError::ResourceNotFound)?;
            return Ok(payload);
        }
    }

    if foreign_observed {
        call.auth.taint().mark_external_read();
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

fn role_scope_matches_project(scope: &AbilityScope, project: Option<&FolderRef>) -> bool {
    scope.matches_episode_project(project)
}

use notarium_core::ports::mcp_journal::BindEpisodeRolePlan as RoleBindPlan;

async fn replay_bind_episode_role(
    call: &ToolCallContext<'_>,
    episode_id: &EpisodeId,
    plan: &RoleBindPlan,
    replayed_journal: bool,
) -> Result<(), PortError> {
    if !call.auth.is_external_principal()
        || call.auth.chat_audience() == Some(ChatAudience::Shared)
        || call.auth.bearer_scope() == Some(BearerScope::Read)
    {
        return Err(DomainError::AccessDenied.into());
    }
    if call.auth.taint().is_tainted() {
        return Err(DomainError::CrossSpaceTainted.into());
    }
    if plan.already_active {
        if replayed_journal {
            let _ = call
                .registry
                .control
                .get_episode(call.account(), episode_id.clone())
                .await?;
        }
        return Ok(());
    }
    let commit = call
        .registry
        .control
        .update_episode(
            call.account(),
            AccountMutation {
                identity: call.account_identity(ControlRevision::ZERO, "activate-role-effect", 0),
                input: EpisodeMutation::BindRole(BindEpisodeRole {
                    episode: episode_id.clone(),
                    active_role: plan.role.clone(),
                    project_hint: plan.project_hint.clone(),
                    clear_project_hint: plan.clear_project_hint,
                    expected_project_hint: plan.expected_project_hint.clone(),
                }),
            },
        )
        .await?;
    call.mark_write_outcome(commit.replayed);
    Ok(())
}

async fn bind_episode_role_from_mcp(
    call: &ToolCallContext<'_>,
    episode_id: &EpisodeId,
    summary: &AbilitySummary,
    explicit_project: Option<&FolderRef>,
    explicit_space_override: bool,
    expected_project_hint: ExpectedEpisodeProject,
) -> Result<RoleBindPlan, PortError> {
    if !call.auth.is_external_principal()
        || call.auth.chat_audience() == Some(ChatAudience::Shared)
        || call.auth.bearer_scope() == Some(BearerScope::Read)
    {
        return Err(DomainError::AccessDenied.into());
    }
    if call.auth.taint().is_tainted() {
        return Err(DomainError::CrossSpaceTainted.into());
    }
    let (plan, replayed) = match call
        .lookup_journal::<RoleBindPlan>("bind-episode-role")
        .await?
    {
        Some(saved) => (saved, true),
        None => {
            let built: Result<RoleBindPlan, PortError> = async {
                let episode = call
                    .registry
                    .control
                    .get_episode(call.account(), episode_id.clone())
                    .await?;
                let hint_unavailable = episode
                    .diagnostics
                    .contains(&EpisodeDiagnostic::ProjectUnavailable);
                if !expected_project_hint
                    .matches_live(episode.project_hint.as_ref(), hint_unavailable)
                {
                    return Err(invalid(ValidationReason::ScopeMismatch));
                }
                let clear_project_hint = explicit_project.is_none() && explicit_space_override;
                let effective_project = if let Some(proj) = explicit_project {
                    Some(proj.clone())
                } else if clear_project_hint {
                    None
                } else {
                    episode.project_hint.clone()
                };
                if (hint_unavailable && explicit_project.is_none() && !clear_project_hint)
                    || !role_scope_matches_project(
                        &summary.reference.scope,
                        effective_project.as_ref(),
                    )
                {
                    return Err(DomainError::ResourceNotFound.into());
                }
                if effective_project.is_none() {
                    session::ensure_space_wide_episode_admitted(call).await?;
                }
                if let Some(proj) = explicit_project {
                    session::project_for_folder(call, proj).await?;
                }
                let already_active = episode.active_role.as_ref() == Some(&summary.reference)
                    && episode.project_hint == effective_project
                    && !hint_unavailable;
                Ok(RoleBindPlan {
                    already_active,
                    role: summary.reference.clone(),
                    project_hint: explicit_project.cloned(),
                    clear_project_hint,
                    expected_project_hint,
                })
            }
            .await;
            match built {
                Ok(prepared) => {
                    call.record_journal_with_key(
                        "bind-episode-role",
                        &call.request_key,
                        call.request_hash,
                        &prepared,
                    )
                    .await?
                }
                Err(error)
                    if matches!(
                        error,
                        PortError::Domain(
                            DomainError::ResourceNotFound
                                | DomainError::RevisionConflict { .. }
                                | DomainError::PathConflict { .. }
                                | DomainError::ValidationFailed { .. }
                        )
                    ) =>
                {
                    if let Some(saved) = call
                        .lookup_journal::<RoleBindPlan>("bind-episode-role")
                        .await?
                    {
                        (saved, true)
                    } else {
                        return Err(error);
                    }
                }
                Err(error) => return Err(error),
            }
        }
    };
    if replayed && !plan.already_active {
        call.mark_plan_cached();
    }
    replay_bind_episode_role(call, episode_id, &plan, replayed).await?;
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
            let live = call
                .registry
                .catalog
                .ability_summary(call.account(), role.identity.clone())
                .await?;
            if live.kind != AbilityKind::Role
                || live.reference.scope != role.scope
                || live.lifecycle != Lifecycle::Active
            {
                return Err(DomainError::ResourceNotFound.into());
            }
            let ctx = resolve_ability_space_by_id(call, &note.space_id).await?;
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
                || snapshot.document.lifecycle() != Lifecycle::Active
                || metadata.current_lifecycle() != Lifecycle::Active
                || snapshot.current_ability_scope.as_ref() != Some(&role.scope)
            {
                return Err(DomainError::ResourceNotFound.into());
            }
            let carrier_text = corpus::note_document(call, &ctx, &snapshot.document).await?;
            if foreign {
                call.auth.taint().mark_external_read();
            }
            if call.is_in_app() && carrier_text.len() > MAX_IN_APP_BODY_BYTES {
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
            let instructions = ability_instructions(header.carrier.body.slice(&carrier_text)?);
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
            Ok((summary, instructions.to_owned(), foreign))
        }
    }
}

async fn replay_pinned_role_payload(
    call: &mut ToolCallContext<'_>,
    saved: &RoleBindPlan,
    budget_override: Option<usize>,
    allow_degrade_none: bool,
) -> Result<Option<Value>, PortError> {
    let mut foreign_observed = !allow_degrade_none
        && (saved
            .project_hint
            .as_ref()
            .is_some_and(|p| is_foreign_non_instance(call, &p.space_id))
            || saved
                .role
                .note_ref()
                .is_some_and(|note| is_foreign_non_instance(call, &note.space_id)));
    let mutes = call
        .registry
        .control
        .ability_mute_filter(call.account())
        .await?;
    if mutes.is_muted(&saved.role) {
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
    if used_tokens > effective_budget {
        return if allow_degrade_none {
            Ok(None)
        } else {
            Err(invalid(ValidationReason::BudgetExceeded))
        };
    }
    let (attached, skills_unavailable) =
        match resolve_attached_skills(call, &pinned_summary, &mutes).await {
            Ok(skills) => (skills, false),
            Err(PortError::Domain(DomainError::ValidationFailed { diagnostic }))
                if diagnostic.reason == ValidationReason::InvalidState =>
            {
                (Vec::new(), false)
            }
            Err(PortError::Domain(DomainError::ValidationFailed { diagnostic }))
                if diagnostic.reason == ValidationReason::BudgetExceeded
                    && call.tool == ToolName::UseRole
                    && call.has_committed()
                    && !call.is_in_app()
                    && !call.egress_overflowed() =>
            {
                (Vec::new(), true)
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
    if foreign_observed {
        call.auth.taint().mark_external_read();
    }
    let mut payload = json!({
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
    });
    if skills_unavailable {
        payload["skillsUnavailable"] = Value::Bool(true);
    }
    Ok(Some(payload))
}

pub(super) async fn validate_session_role(
    call: &ToolCallContext<'_>,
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
        .ability_mute_filter(call.account())
        .await?;
    let _ = resolve_attached_skills(call, &summary, &mutes).await?;
    Ok(summary.reference)
}

pub(super) async fn render_session_role(
    call: &mut ToolCallContext<'_>,
    episode: &AgentEpisode,
    target_role: Option<&AbilityRef>,
) -> Result<Option<Value>, PortError> {
    let Some(role) = target_role else {
        return Ok(None);
    };
    let project_ref = episode.project_hint.as_ref();
    let in_scope = match &role.scope {
        AbilityScope::System | AbilityScope::Instance => true,
        AbilityScope::Space(owner_space) => project_ref.is_none_or(|p| &p.space_id == owner_space),
        AbilityScope::Project(owner_project) => project_ref == Some(owner_project),
    };
    if !in_scope {
        return Ok(None);
    }
    let plan = RoleBindPlan {
        already_active: true,
        role: role.clone(),
        project_hint: episode.project_hint.clone(),
        clear_project_hint: false,
        expected_project_hint: ExpectedEpisodeProject::Any,
    };
    replay_pinned_role_payload(call, &plan, None, true).await
}

pub(super) async fn session_ability_summaries(
    call: &mut ToolCallContext<'_>,
    episode: &AgentEpisode,
) -> Result<SessionAbilities, PortError> {
    let emit_cursor = !episode
        .diagnostics
        .contains(&EpisodeDiagnostic::ProjectUnavailable);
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
            cursor: None,
            limit: Some(50),
            session: None,
        },
        episode.project_hint.as_ref(),
        emit_cursor,
    )
    .await
}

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
    if !selection.policy.allowed_classes.contains(&DocClass::Skill) {
        return Err(DomainError::ResourceNotFound.into());
    }
    let mutes = registry
        .control
        .ability_mute_filter(owner_account.clone())
        .await?;
    let primary = super::runtime_abilities::confine_interactive_primary(&primary, selection)?;
    let run_account = AccountContext::new(primary.auth().clone(), primary.budget.clone());
    let trimmed = selector.trim();
    let explicit_ability = if let Ok(identity) = AbilityIdentity::parse_mute_key(trimmed) {
        Some(
            registry
                .catalog
                .ability_summary(run_account.clone(), identity)
                .await?,
        )
    } else if let Ok(note_id) = NoteId::parse(trimmed) {
        let summary = scoped_note_identity(
            registry,
            |_| {
                let acc = run_account.clone();
                async move { Ok(Some(acc)) }
            },
            note_id,
            &primary.scope().space_id,
            primary.auth().instance_space(),
            |id| {
                project
                    .is_some_and(|p| &p.folder_id == id && p.space_id == primary.scope().space_id)
            },
        )
        .await?
        .ok_or(DomainError::ResourceNotFound)?;
        Some(summary)
    } else {
        None
    };
    let ability = if let Some(summary) = explicit_ability {
        if mutes.is_muted(&summary.reference) {
            return Err(DomainError::ResourceNotFound.into());
        }
        summary
    } else {
        let wanted = normalize_ability_name(trimmed)?;
        let mut candidates = list_system_abilities(&run_account);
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
            .list_space_abilities(primary.clone(), proj_folder)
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
                    && !mutes.is_muted(&item.reference)
            })
            .collect();
        unique_best_precedence(matching)?.ok_or(DomainError::ResourceNotFound)?
    };
    match &ability.reference.scope {
        AbilityScope::System | AbilityScope::Instance => {}
        AbilityScope::Space(space) if space == &primary.scope().space_id => {}
        AbilityScope::Project(folder)
            if folder.space_id == primary.scope().space_id && project == Some(folder) => {}
        _ => return Err(DomainError::ResourceNotFound.into()),
    }
    validate_summary(&ability, AbilityKind::Role)?;
    super::runtime_abilities::preflight_role(registry, &primary, selection, &ability).await?;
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
        clear_project_hint: project.is_none(),
        expected_project_hint: ExpectedEpisodeProject::Any,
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ability_instructions_preserve_internal_line_endings() {
        let instructions = "First\r\nSecond\rThird\nLast";
        for eol in ["", "\n", "\r\n", "\r"] {
            let body = format!("{eol}{instructions}{eol}");
            assert_eq!(ability_instructions(&body), instructions);
        }
        assert_eq!(ability_instructions("First\r\n\r\n"), "First\r\n");
    }
}
