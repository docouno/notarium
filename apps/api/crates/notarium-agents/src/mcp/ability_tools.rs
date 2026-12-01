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
    model::{FolderRef, Lifecycle, NoteRef},
    ports::{catalog::AbilitySummary, *},
    receipt::{AccountCommandIdentity, CausalBasis},
};
use notarium_syntax::{ability::normalize_ability_name, carrier::Carrier};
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
    matches!(call.target, EgressTarget::ExternalMcp)
        || call
            .auth
            .in_app_provider()
            .is_some_and(|iap| iap.primary_classes.contains(&DocClass::Skill))
}

/// Collects active ability summaries across System, Instance, and the target
/// Space(s)/Project. For InAppProvider, enforces `ClassEgressFence` metadata
/// checks on detached preflight taint so hidden candidates never leak or taint.
#[allow(clippy::too_many_arguments)]
async fn collect_candidates(
    call: &ToolCallContext<'_>,
    explicit_space: Option<&str>,
    explicit_project: Option<&str>,
    project_ref: Option<&FolderRef>,
    episode: Option<&EpisodeId>,
    system_only: bool,
    include_all_projects: bool,
) -> Result<(Vec<AbilitySummary>, Option<FolderRef>, Option<SpaceId>), PortError> {
    let project = match project_ref {
        Some(proj) => Some(proj.clone()),
        None => session::selected_project(call, explicit_project, episode).await?,
    };
    if system_only {
        let items = if in_app_allows_system_abilities(call) {
            list_system_abilities(&call.account())
        } else {
            Vec::new()
        };
        return Ok((items, project, None));
    }
    let mut explicit_resolved_space = None;
    let mut target_spaces: Vec<(SpaceId, Option<FolderId>)> = Vec::new();
    if let Some(proj) = &project {
        if let Some(sp) = explicit_space {
            let resolved = session::resolve_space(call, sp).await?;
            if resolved.scope().space_id != proj.space_id {
                return Err(invalid(ValidationReason::ScopeMismatch));
            }
            explicit_resolved_space = Some(resolved.scope().space_id.clone());
        }
        target_spaces.push((proj.space_id.clone(), Some(proj.folder_id.clone())));
    } else if let Some(sp) = explicit_space {
        let resolved = session::resolve_space(call, sp).await?;
        explicit_resolved_space = Some(resolved.scope().space_id.clone());
        if !call.auth.is_instance_space(&resolved.scope().space_id) {
            target_spaces.push((resolved.scope().space_id.clone(), None));
        }
    } else if call.auth.chat_audience() == Some(ChatAudience::Shared)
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
            target_spaces.push((pin.clone(), project_root));
        }
    } else {
        let readable = session::readable_spaces(call).await?;
        for card in readable.into_values() {
            if card.space.kind == SpaceKind::Instance {
                continue;
            }
            let project_root = if include_all_projects {
                call.auth
                    .spaces()
                    .get(&card.space.id)
                    .and_then(|g| g.project_root.clone())
            } else {
                None
            };
            target_spaces.push((card.space.id, project_root));
        }
    }

    let mut out = Vec::new();
    if in_app_allows_system_abilities(call) {
        out.extend(list_system_abilities(&call.account()));
    }

    if let Some(instance_id) = call.auth.instance_space().cloned() {
        match session::space(call, &instance_id).await {
            Ok(ctx) => match call
                .registry
                .catalog
                .list_space_abilities(ctx.with_preflight_taint(), None)
                .await
            {
                Ok(items) => out.extend(items),
                Err(err) if corpus::hidden(&err) => {}
                Err(err) => return Err(err),
            },
            Err(err) if corpus::hidden(&err) => {}
            Err(err) => return Err(err),
        }
    }

    for (space_id, proj_folder) in target_spaces {
        let ctx = match session::space(call, &space_id).await {
            Ok(ctx) => ctx,
            Err(err) if corpus::hidden(&err) => continue,
            Err(err) => return Err(err),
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
                for project in page.items {
                    let proj_id = project.folder.folder_id;
                    match call
                        .registry
                        .catalog
                        .list_space_abilities(ctx.with_preflight_taint(), Some(proj_id))
                        .await
                    {
                        Ok(items) => {
                            for item in items {
                                if seen_ids.insert(item.reference.identity.clone()) {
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
    if !matches!(call.target, EgressTarget::ExternalMcp) {
        let mut admitted = Vec::with_capacity(out.len());
        for item in out {
            let Some(meta) = &item.metadata else {
                admitted.push(item);
                continue;
            };
            let scope = match session::space(call, &meta.reference().space_id).await {
                Ok(scope) => scope.with_preflight_taint(),
                Err(err) if corpus::hidden(&err) => continue,
                Err(err) => return Err(err),
            };
            match corpus::note_metadata_visible_preflight(call, &scope, meta).await {
                Ok(()) => admitted.push(item),
                Err(err) if corpus::hidden(&err) => {}
                Err(err) => return Err(err),
            }
        }
        out = admitted;
    }

    Ok((out, project, explicit_resolved_space))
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
    let system_only = args.scope == Some(ScopeFilter::System);

    let mutes = call
        .registry
        .control
        .list_ability_mutes(call.account())
        .await?;
    let (candidates, resolved_project, explicit_resolved_space) = collect_candidates(
        call,
        args.space.as_deref(),
        args.project.as_deref(),
        project_ref,
        args.session.as_ref(),
        system_only,
        view == View::Authoring && args.project.is_none() && project_ref.is_none(),
    )
    .await?;

    let mut foreign_observed = resolved_project
        .as_ref()
        .is_some_and(|p| is_foreign_non_instance(call, &p.space_id))
        || explicit_resolved_space
            .as_ref()
            .is_some_and(|s| is_foreign_non_instance(call, s));

    let items: Vec<(AbilitySummary, bool)> =
        if view == View::Runtime {
            // Resolve precedence (Project > Space > Instance > System) across ALL
            // healthy active unmuted candidates FIRST, before applying `scope` and
            // `q` filters so shadowed lower-scope abilities never resurface and
            // muted higher-scope abilities never shadow active lower-scope winners.
            let mut eligible: Vec<(AbilitySummary, bool)> = Vec::new();
            let mut best_prec: BTreeMap<(u8, String), u8> = BTreeMap::new();
            for item in candidates {
                let muted = mutes.contains(&item.reference.identity);
                if let Some(kind) = filter_kind
                    && item.kind != kind
                {
                    continue;
                }
                if !item.healthy || item.lifecycle != Lifecycle::Active {
                    continue;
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
                        .and_modify(|p| *p = (*p).min(prec))
                        .or_insert(prec);
                } else if !include_muted {
                    continue;
                }
                eligible.push((item, muted));
            }
            let mut seen = BTreeSet::new();
            let mut vec: Vec<(AbilitySummary, bool)> = Vec::new();
            for (item, muted) in eligible {
                if !muted {
                    let key = (
                        match item.kind {
                            AbilityKind::Role => 0_u8,
                            AbilityKind::Skill => 1_u8,
                        },
                        item.name.clone(),
                    );
                    if best_prec.get(&key).copied() != Some(item.reference.scope.precedence()) {
                        continue;
                    }
                }
                if let Some(scope_filter) = args.scope
                    && !scope_matches_filter(&item.reference.scope, scope_filter)
                {
                    continue;
                }
                if let Some(q) = &needle {
                    if item.metadata.as_ref().is_some_and(|meta| {
                        is_foreign_non_instance(call, &meta.reference().space_id)
                    }) {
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
                if seen.insert(item.reference.identity.clone()) {
                    vec.push((item, muted));
                }
            }
            vec.sort_by(|(a, _), (b, _)| {
                (
                    a.reference.scope.precedence(),
                    &a.name,
                    a.reference.identity.mute_key(),
                )
                    .cmp(&(
                        b.reference.scope.precedence(),
                        &b.name,
                        b.reference.identity.mute_key(),
                    ))
            });
            vec.truncate(limit);
            vec
        } else {
            let mut filtered: Vec<(AbilitySummary, bool)> = Vec::new();
            for item in candidates {
                let muted = mutes.contains(&item.reference.identity);
                if let Some(kind) = filter_kind
                    && item.kind != kind
                {
                    continue;
                }
                if let Some(scope_filter) = args.scope
                    && !scope_matches_filter(&item.reference.scope, scope_filter)
                {
                    continue;
                }
                if muted && !include_muted {
                    continue;
                }
                if let Some(q) = &needle {
                    if item.metadata.as_ref().is_some_and(|meta| {
                        is_foreign_non_instance(call, &meta.reference().space_id)
                    }) {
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
                filtered.push((item, muted));
            }
            filtered.sort_by(|(a, _), (b, _)| {
                (
                    a.reference.scope.precedence(),
                    &a.name,
                    a.reference.identity.mute_key(),
                )
                    .cmp(&(
                        b.reference.scope.precedence(),
                        &b.name,
                        b.reference.identity.mute_key(),
                    ))
            });
            filtered.truncate(limit);
            filtered
        };

    let outcome: Result<Value, PortError> = async {
        let mut rendered = Vec::with_capacity(items.len());
        for (item, muted) in items {
            if let Some(meta) = &item.metadata {
                let scope = session::space(call, &meta.reference().space_id).await?;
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
    let trimmed = raw.trim();
    if let Ok(identity) = AbilityIdentity::parse_mute_key(trimmed) {
        return Ok(Some(identity));
    }
    if let Ok(note_id) = NoteId::parse_v1(trimmed) {
        match call
            .registry
            .catalog
            .locate_note(call.account(), note_id)
            .await
        {
            Ok(located) => {
                return Ok(Some(AbilityIdentity::Note {
                    note: located.reference,
                }));
            }
            Err(err) if corpus::hidden(&err) => return Ok(None),
            Err(err) => return Err(err),
        }
    }
    Ok(None)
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
) -> Result<(AbilitySummary, bool, Option<FolderRef>, bool), PortError> {
    let trimmed = selector.trim();
    if (trimmed.starts_with("note:") || trimmed.starts_with("system:"))
        && AbilityIdentity::parse_mute_key(trimmed).is_err()
    {
        return Err(invalid(ValidationReason::InvalidId));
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

    if let Some(identity) = parse_explicit_identity(call, selector).await? {
        let explicit_space_id = match explicit_space {
            Some(sp) => {
                let resolved = session::resolve_space(call, sp).await?;
                let space_id = resolved.scope().space_id.clone();
                if let Some(proj) = &project
                    && proj.space_id != space_id
                {
                    return Err(invalid(ValidationReason::ScopeMismatch));
                }
                Some(space_id)
            }
            None => None,
        };
        let explicit_foreign = project
            .as_ref()
            .is_some_and(|p| is_foreign_non_instance(call, &p.space_id))
            || explicit_space_id
                .as_ref()
                .is_some_and(|s| is_foreign_non_instance(call, s))
            || matches!(
                &identity,
                AbilityIdentity::Note { note } if is_foreign_non_instance(call, &note.space_id)
            );
        let outcome: Result<(AbilitySummary, bool, Option<FolderRef>, bool), PortError> = async {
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
            if let Some(kind) = expected_kind
                && summary.kind != kind
            {
                return Err(DomainError::ResourceNotFound.into());
            }
            if let Some(target_space) = &explicit_space_id {
                let in_target_space = match &summary.reference.scope {
                    AbilityScope::Project(owner_project) => &owner_project.space_id == target_space,
                    AbilityScope::Space(owner_space) => owner_space == target_space,
                    AbilityScope::Instance => call.auth.is_instance_space(target_space),
                    AbilityScope::System => false,
                };
                if !in_target_space {
                    return Err(DomainError::ResourceNotFound.into());
                }
            }
            if !allow_muted {
                validate_summary(&summary, summary.kind)?;
                match &summary.reference.scope {
                    AbilityScope::Project(owner_project)
                        if project.as_ref() != Some(owner_project) =>
                    {
                        return Err(DomainError::ResourceNotFound.into());
                    }
                    AbilityScope::Space(owner_space)
                        if project.as_ref().is_some_and(|p| &p.space_id != owner_space) =>
                    {
                        return Err(DomainError::ResourceNotFound.into());
                    }
                    _ => {}
                }
            }
            Ok((summary, muted, project, explicit_foreign))
        }
        .await;
        return outcome.inspect_err(|_| {
            if explicit_foreign {
                call.commit_external_read();
            }
        });
    }

    let wanted = normalize_ability_name(selector)?;
    let (candidates, project, explicit_resolved_space) = collect_candidates(
        call,
        explicit_space,
        explicit_project,
        project_ref,
        episode,
        false,
        false,
    )
    .await?;
    let target_foreign = project
        .as_ref()
        .is_some_and(|p| is_foreign_non_instance(call, &p.space_id))
        || explicit_resolved_space
            .as_ref()
            .is_some_and(|s| is_foreign_non_instance(call, s));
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
        if target_foreign {
            call.commit_external_read();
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
        if target_foreign
            || best_matches.iter().any(|item| {
                item.reference
                    .note_ref()
                    .is_some_and(|note| is_foreign_non_instance(call, &note.space_id))
            })
        {
            call.commit_external_read();
        }
        return Err(invalid(ValidationReason::InvalidState));
    }
    let best = best_matches
        .into_iter()
        .next()
        .ok_or(DomainError::ResourceNotFound)?;
    let muted = mutes.contains(&best.reference.identity);
    Ok((best, muted, project, target_foreign))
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
    let (summary, muted, project, target_foreign) = resolve_ability(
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
    let mut foreign = target_foreign
        || project
            .as_ref()
            .is_some_and(|p| is_foreign_non_instance(call, &p.space_id));
    let outcome: Result<Value, PortError> = async {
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

async fn resolve_attached_skills(
    call: &ToolCallContext<'_>,
    role: &AbilitySummary,
    mutes: &BTreeSet<AbilityIdentity>,
) -> Result<Vec<AbilitySummary>, PortError> {
    if role.skill_links.is_empty() {
        return Ok(Vec::new());
    }
    let mut slug_pool: Option<Vec<AbilitySummary>> = None;
    let mut out = Vec::with_capacity(role.skill_links.len());
    let mut seen = BTreeSet::new();
    for link in &role.skill_links {
        let resolved = match link {
            AbilitySkillLink::System(name) => {
                let id = AbilityIdentity::System { name: name.clone() };
                if mutes.contains(&id) {
                    continue;
                }
                match call
                    .registry
                    .catalog
                    .ability_summary(call.account(), id)
                    .await
                {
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
                    if let Some(inst) = call.auth.instance_space()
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
                    match call
                        .registry
                        .catalog
                        .ability_summary(call.account(), id)
                        .await
                    {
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
                        // Resolve slug candidates strictly from the role's own attachable scope
                        // rather than arbitrary caller-supplied space/project filters.
                        let mut items = Vec::new();
                        if in_app_allows_system_abilities(call) {
                            items.extend(list_system_abilities(&call.account()));
                        }
                        if !matches!(&role.reference.scope, AbilityScope::System)
                            && let Some(instance_id) = call.auth.instance_space().cloned()
                        {
                            match session::space(call, &instance_id).await {
                                Ok(ctx) => match call
                                    .registry
                                    .catalog
                                    .list_space_abilities(ctx.with_preflight_taint(), None)
                                    .await
                                {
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
                            match session::space(call, &space_id).await {
                                Ok(ctx) => match call
                                    .registry
                                    .catalog
                                    .list_space_abilities(ctx.with_preflight_taint(), proj_folder)
                                    .await
                                {
                                    Ok(found) => items.extend(found),
                                    Err(err) if corpus::hidden(&err) => {}
                                    Err(err) => return Err(err),
                                },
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
                let mut distinct = BTreeSet::new();
                let mut unique = Vec::new();
                for winner in winners {
                    if distinct.insert(winner.reference.identity.clone()) {
                        unique.push(winner.clone());
                    }
                }
                if unique.len() > 1 {
                    return Err(invalid(ValidationReason::InvalidState));
                }
                unique.into_iter().next()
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

    let (summary, _, project, target_foreign) = resolve_ability(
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

    let mut foreign_observed = target_foreign
        || project
            .as_ref()
            .is_some_and(|p| is_foreign_non_instance(call, &p.space_id));
    let outcome: Result<Value, PortError> = async {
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
            bind_episode_role_from_mcp(call, episode_id, &summary.reference, project.as_ref())
                .await?;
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

async fn bind_episode_role_from_mcp(
    call: &ToolCallContext<'_>,
    episode_id: &EpisodeId,
    role: &AbilityRef,
    project: Option<&FolderRef>,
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
    let plan = match call
        .lookup_journal::<RoleBindPlan>("bind-episode-role")
        .await?
    {
        Some(saved) => saved,
        None => {
            let episode = call
                .registry
                .control
                .get_episode(call.account(), episode_id.clone())
                .await?;
            let already_active = episode.active_role.as_ref() == Some(role)
                && episode.project_hint.as_ref() == project
                && !episode
                    .diagnostics
                    .contains(&EpisodeDiagnostic::ProjectUnavailable);
            let prepared = RoleBindPlan {
                already_active,
                role: role.clone(),
                project_hint: project.cloned(),
            };
            call.journal("bind-episode-role", || async move { Ok(prepared) })
                .await?
        }
    };
    if plan.already_active {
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
                    active_role: plan.role,
                    project_hint: plan.project_hint,
                }),
            },
        )
        .await?;
    Ok(())
}

/// Validates that a role requested on `start_session` exists, is active/healthy,
/// and is not muted in the episode's target project scope.
pub(super) async fn validate_session_role(
    call: &ToolCallContext<'_>,
    selector: &str,
    project: Option<&FolderRef>,
) -> Result<(), PortError> {
    let _ = resolve_ability(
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
    Ok(())
}

/// Activates a requested role (or loads the episode's already bound role) during
/// `start_session`, binding `active_role` on the episode when requested.
pub(super) async fn activate_session_role(
    call: &mut ToolCallContext<'_>,
    episode: &AgentEpisode,
    requested: Option<&str>,
) -> Result<Option<Value>, PortError> {
    let project_ref = episode.project_hint.as_ref();
    let (summary, target_foreign) = if let Some(selector) = requested {
        let (summary, _, _, target_foreign) = resolve_ability(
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
        if call.auth.bearer_scope() != Some(BearerScope::Read) {
            let plan = match call
                .lookup_journal::<RoleBindPlan>("start-session-bind-role-plan")
                .await?
            {
                Some(saved) => saved,
                None => {
                    let prepared = RoleBindPlan {
                        already_active: episode.active_role.as_ref() == Some(&summary.reference),
                        role: summary.reference.clone(),
                        project_hint: episode.project_hint.clone(),
                    };
                    call.journal(
                        "start-session-bind-role-plan",
                        || async move { Ok(prepared) },
                    )
                    .await?
                }
            };
            if !plan.already_active
                && let Err(err) = call
                    .registry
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
                                active_role: plan.role,
                                project_hint: plan.project_hint,
                            }),
                        },
                    )
                    .await
            {
                if target_foreign {
                    call.commit_external_read();
                }
                return Err(err);
            }
        }
        (summary, target_foreign)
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
            Ok(located) => Some(AbilityIdentity::Note {
                note: located.reference,
            }),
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
