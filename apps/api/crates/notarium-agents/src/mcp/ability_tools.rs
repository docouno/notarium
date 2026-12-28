//! MCP tools for listing, inspecting, activating, and authoring abilities
//! stored as `DocClass::Skill` notes plus shipped built-ins.
use std::collections::{BTreeMap, BTreeSet};

use notarium_core::{
    DomainError,
    auth::{ChatAudience, PendingTaint, PrincipalKind},
    classes::{AbilityKind, DocClass},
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

const MAX_ABILITY_PROJECTS_SCANNED: usize = 512;
const MAX_ABILITY_CANDIDATES: usize = 4096;

struct AbilityScanPlan {
    instance_space: Option<SpaceId>,
    default_space: Option<SpaceId>,
    target_spaces: Vec<(SpaceId, Option<FolderId>)>,
    bound_scopes: Vec<HistoryScope>,
    space_cache: std::collections::HashMap<SpaceId, Option<SpaceContext>>,
    project: Option<FolderRef>,
}

/// Resolves the exact Space list, Space contexts, and bound `HistoryScope`s once
/// so Page-1/Page-2 continuation validation and candidate collection operate over
/// the identical set of Spaces without duplicate reads or swallowed errors.
async fn build_ability_scan_plan(
    call: &ToolCallContext<'_>,
    target_scope: AbilityTargetScope,
    system_only: bool,
    include_instance: bool,
    err_witnesses: &mut AbilityErrorWitnesses,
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
        if let Some(ctx) =
            cached_space_ctx(call, &space_id, &mut space_cache, Some(err_witnesses)).await?
        {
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

/// Fail-closed entry gate for explicit cross-Space ability access under
/// `InAppProvider`: secondary Shared Spaces must be Space-wide consented with
/// `DocClass::Skill`, and branch taint + egress witnesses are staged on
/// `call.auth.taint()` and settled only on `Ok` or `commits_on_error` /
/// forced-cursor exits so transient failures roll back cleanly.
#[derive(Default)]
pub(super) struct AbilityErrorWitnesses {
    skill_spaces: BTreeSet<SpaceId>,
    system_ability: bool,
    foreign_incarnation_mismatch: bool,
    observed_scopes: Vec<(HistoryScope, Option<DocClass>, Option<FolderId>)>,
    observed_notes: BTreeMap<
        (SpaceId, NoteId, Option<FolderId>),
        (HistoryScope, notarium_core::classes::ClassifiedMetadata),
    >,
}

impl AbilityErrorWitnesses {
    fn record_observed_scope(
        &mut self,
        call: &ToolCallContext<'_>,
        scope: &SpaceContext,
        class: Option<DocClass>,
        project: Option<&FolderId>,
    ) {
        if !call.is_in_app() {
            return;
        }
        let entry = (scope.scope().clone(), class, project.cloned());
        if !self.observed_scopes.contains(&entry) {
            self.observed_scopes.push(entry);
        }
    }

    fn record_observed_note(
        &mut self,
        call: &ToolCallContext<'_>,
        scope: &SpaceContext,
        meta: &notarium_core::classes::ClassifiedMetadata,
    ) {
        if !call.is_in_app() {
            return;
        }
        let key = (
            scope.scope().space_id.clone(),
            meta.reference().note_id.clone(),
            meta.current_project().map(|project| project.folder_id),
        );
        self.observed_notes
            .entry(key)
            .or_insert_with(|| (scope.scope().clone(), meta.clone()));
    }

    fn record_skill_space(&mut self, call: &ToolCallContext<'_>, space_id: &SpaceId) {
        if call.is_in_app()
            && !matches!(call.auth.kind(), PrincipalKind::Keeper(_))
            && call.auth.pinned_write_space() != Some(space_id)
            && call.auth.can_access_space_wide(space_id)
        {
            self.skill_spaces.insert(space_id.clone());
        }
    }

    fn record_skill_metadata_with_auth(
        &mut self,
        is_in_app: bool,
        auth: &notarium_core::auth::EngineAuthContext,
        space_wide_skill: bool,
        skill: &AbilitySummary,
    ) {
        if !is_in_app {
            return;
        }
        match &skill.reference.identity {
            AbilityIdentity::System { .. } => {
                self.system_ability = true;
            }
            AbilityIdentity::Note { note } => {
                if space_wide_skill
                    && !matches!(auth.kind(), PrincipalKind::Keeper(_))
                    && auth.pinned_write_space() != Some(&note.space_id)
                    && auth.can_access_space_wide(&note.space_id)
                {
                    self.skill_spaces.insert(note.space_id.clone());
                }
            }
        }
    }

    fn record_system_ability(&mut self, call: &ToolCallContext<'_>) {
        if call.is_in_app() {
            self.system_ability = true;
        }
    }

    fn merge_from(&mut self, other: Self) {
        self.observed_scopes.extend(other.observed_scopes);
        for (key, value) in other.observed_notes {
            self.observed_notes.entry(key).or_insert(value);
        }
        self.skill_spaces.extend(other.skill_spaces);
        self.system_ability |= other.system_ability;
        self.foreign_incarnation_mismatch |= other.foreign_incarnation_mismatch;
    }
}

fn is_incarnation_mismatch(err: &PortError) -> bool {
    matches!(
        err,
        PortError::Domain(DomainError::ValidationFailed { diagnostic })
            if diagnostic.reason == ValidationReason::HistoryIncarnationMismatch
    )
}

async fn settle_foreign_incarnation_mismatch(
    call: &ToolCallContext<'_>,
    space_ctx: &SpaceContext,
    space_cache: &mut std::collections::HashMap<SpaceId, Option<SpaceContext>>,
    err_witnesses: &mut AbilityErrorWitnesses,
    err: PortError,
) -> PortError {
    if !call.is_in_app() || call.has_personal_source_mismatch() {
        return err;
    }
    let space_id = space_ctx.scope().space_id.clone();
    let is_keeper = matches!(call.auth.kind(), PrincipalKind::Keeper(_));
    if is_foreign_non_instance(call, &space_id) {
        if is_keeper || !is_space_wide_skill_consent(call, space_ctx).await {
            return DomainError::ResourceNotFound.into();
        }
        err_witnesses.skill_spaces.insert(space_id);
        err_witnesses.foreign_incarnation_mismatch = true;
        return err;
    }
    if call.auth.is_instance_space(&space_id) {
        if is_keeper {
            return DomainError::ResourceNotFound.into();
        }
        match witness_scanned_instance_space(call, space_cache, &space_id, Some(err_witnesses))
            .await
        {
            Ok(true) => {
                err_witnesses.foreign_incarnation_mismatch = true;
                return err;
            }
            Ok(false) => return DomainError::ResourceNotFound.into(),
            Err(check_err) => return call.collapse_hidden(check_err),
        }
    }
    call.collapse_hidden(err)
}

impl AbilityErrorWitnesses {
    async fn finish_error(
        &mut self,
        call: &ToolCallContext<'_>,
        checkpoint: notarium_core::ports::BranchEgressScope,
        error: PortError,
        foreign_observed: bool,
    ) -> Result<PortError, PortError> {
        if !call.is_in_app() {
            if !notarium_core::auth::PendingTaint::commits_on_error(&error) {
                call.rollback_egress(checkpoint);
            }
            return Ok(error);
        }
        if call.has_personal_source_mismatch() && is_incarnation_mismatch(&error) {
            call.rollback_egress(checkpoint);
            return Ok(error);
        }
        let is_keeper = matches!(call.auth.kind(), PrincipalKind::Keeper(_));
        let force_commit = self.foreign_incarnation_mismatch && is_incarnation_mismatch(&error);
        let extra_foreign: std::collections::BTreeMap<SpaceId, super::ForeignSpaceWitnessKind> =
            self.skill_spaces
                .iter()
                .filter(|id| !is_keeper && call.auth.pinned_write_space() != Some(*id))
                .map(|id| (id.clone(), super::ForeignSpaceWitnessKind::Skill))
                .collect();
        if force_commit && extra_foreign.is_empty() {
            call.rollback_egress(checkpoint);
            return Ok(DomainError::ResourceNotFound.into());
        }
        let preserve_system_class_forbidden = matches!(
            &error,
            PortError::Domain(DomainError::ValidationFailed { diagnostic })
                if diagnostic.reason == ValidationReason::ClassEgressForbidden
        );
        let known_scopes: Vec<super::RejectedKnownScope<'_>> = if force_commit {
            Vec::new()
        } else {
            self.observed_scopes
                .iter()
                .map(
                    |(history, class, project)| super::RejectedKnownScope::Boundary {
                        history,
                        class: *class,
                        project: Some(super::RequiredProjectScope::from_option(project.as_ref())),
                    },
                )
                .chain(self.observed_notes.values().map(|(history, meta)| {
                    super::RejectedKnownScope::NoteMetadata { history, meta }
                }))
                .collect()
        };
        let settled = call
            .settle_rejected_error_egress_with_system(
                checkpoint.clone(),
                checkpoint.clone(),
                &known_scopes,
                extra_foreign,
                super::RejectedEgressSettlementOptions {
                    extra_system_ability: self.system_ability,
                    preserve_system_class_forbidden,
                    force_commit,
                },
                error,
            )
            .await?;
        if foreign_observed && notarium_core::auth::PendingTaint::commits_on_error(&settled) {
            let pinned = call.auth.pinned_write_space();
            let surviving = call.egress_delta_since(&checkpoint).spaces();
            if let Some(pin) = pinned
                && surviving
                    .iter()
                    .any(|id| id != pin && !call.auth.is_instance_space(id))
            {
                call.auth.taint().mark_external_read();
            }
        }
        Ok(settled)
    }
}

/// Returns `true` when `scope` is a non-primary, non-Keeper Space with live
/// Space-wide `DocClass::Skill` provider consent (neither statically
/// project-rooted nor dynamically project-pinned by `sel.project_only`).
async fn is_space_wide_skill_consent(call: &ToolCallContext<'_>, scope: &SpaceContext) -> bool {
    let space_id = &scope.scope().space_id;
    if !call.is_in_app()
        || matches!(call.auth.kind(), PrincipalKind::Keeper(_))
        || call.auth.pinned_write_space() == Some(space_id)
        || !scope.auth().can_access_space_wide(space_id)
    {
        return false;
    }
    matches!(
        call.provider_selection(scope).await,
        Ok(Some(sel))
            if sel.project_only.is_none()
                && sel.policy.allowed_classes.contains(&DocClass::Skill)
    )
}

/// Single in-app `Instance` Space witness gate: resolves the live `Instance`
/// context (caching it in `space_cache`), checks `DocClass::Skill` provider
/// policy, and emits `skill_spaces(Instance)` (zero external taint) to both
/// `call.egress` and optional `err_witnesses`.
async fn witness_scanned_instance_space(
    call: &ToolCallContext<'_>,
    space_cache: &mut std::collections::HashMap<SpaceId, Option<SpaceContext>>,
    inst_id: &SpaceId,
    mut err_witnesses: Option<&mut AbilityErrorWitnesses>,
) -> Result<bool, PortError> {
    if !call.is_in_app() || !call.auth.is_instance_space(inst_id) {
        return Ok(false);
    }
    let Some(inst_ctx) =
        cached_space_ctx(call, inst_id, space_cache, err_witnesses.as_deref_mut()).await?
    else {
        return Ok(false);
    };
    match call.provider_selection(&inst_ctx).await {
        Ok(Some(sel))
            if sel.project_only.is_none()
                && sel.policy.allowed_classes.contains(&DocClass::Skill)
                && inst_ctx.auth().can_access_space_wide(inst_id) =>
        {
            if let Some(w) = err_witnesses {
                w.record_observed_scope(call, &inst_ctx, Some(DocClass::Skill), None);
                w.record_skill_space(call, inst_id);
            }
            call.witness_foreign_space_error(inst_id, super::ForeignSpaceWitnessKind::Skill)?;
            Ok(true)
        }
        Ok(_) => Ok(false),
        Err(err) if corpus::hidden(&err) => Ok(false),
        Err(err) => Err(err),
    }
}

/// Scans `Instance` Space abilities and records the `Instance` Space witness
/// immediately at the catalog read boundary so callers (`list_with_project`,
/// `resolve_ability`, `resolve_attached_skills_inner`, `BudgetExceeded`,
/// misses, or `System` fallbacks) can never omit it.
async fn scan_instance_abilities_with_witness(
    call: &ToolCallContext<'_>,
    space_cache: &mut std::collections::HashMap<SpaceId, Option<SpaceContext>>,
    inst_id: &SpaceId,
    mut err_witnesses: Option<&mut AbilityErrorWitnesses>,
) -> Result<Vec<AbilitySummary>, PortError> {
    let Some(ctx) =
        cached_space_ctx(call, inst_id, space_cache, err_witnesses.as_deref_mut()).await?
    else {
        return Ok(Vec::new());
    };
    if let Some(w) = err_witnesses.as_deref_mut() {
        w.record_observed_scope(call, &ctx, Some(DocClass::Skill), None);
    }
    match call
        .registry
        .catalog
        .list_space_abilities(call.refresh_space(&ctx)?, None)
        .await
    {
        Ok(items) => {
            let _ =
                witness_scanned_instance_space(call, space_cache, inst_id, err_witnesses).await?;
            Ok(items)
        }
        Err(err) if corpus::hidden(&err) => Ok(Vec::new()),
        Err(err) if is_incarnation_mismatch(&err) => {
            if let Some(w) = err_witnesses.as_deref_mut() {
                Err(settle_foreign_incarnation_mismatch(call, &ctx, space_cache, w, err).await)
            } else if call.is_in_app() {
                Err(DomainError::ResourceNotFound.into())
            } else {
                Err(err)
            }
        }
        Err(err) => {
            if PendingTaint::commits_on_error(&err) {
                let _ = witness_scanned_instance_space(call, space_cache, inst_id, err_witnesses)
                    .await?;
            }
            Err(err)
        }
    }
}

fn is_non_primary_ability_space(call: &ToolCallContext<'_>, space_id: &SpaceId) -> bool {
    is_foreign_non_instance(call, space_id) || call.auth.is_instance_space(space_id)
}

fn matches_space_slug_only(call: &ToolCallContext<'_>, sp: &str, slug: &str) -> bool {
    SpaceId::parse(sp)
        .ok()
        .is_none_or(|id| !call.auth.spaces().contains_key(&id))
        && notarium_syntax::unicode::lookup_key(sp) == notarium_syntax::unicode::lookup_key(slug)
}

/// Pre-admits an explicit foreign ability Space (`DocClass::Skill` Space-wide
/// consent), stages external-read taint on `call.auth.taint()` (committed on
/// `Ok` or on error-boundary `commits_on_error`), and records the Space-level
/// `skill_spaces` witness without flipping `preserve_error_egress` so transient
/// failures roll back cleanly.
async fn admit_and_witness_foreign_ability_target(
    call: &ToolCallContext<'_>,
    space_cache: &mut std::collections::HashMap<SpaceId, Option<SpaceContext>>,
    space_id: &SpaceId,
    project: Option<&FolderRef>,
    err_witnesses: &mut AbilityErrorWitnesses,
) -> Result<SpaceContext, PortError> {
    let foreign_in_app = !matches!(call.target, EgressTarget::ExternalMcp)
        && is_foreign_non_instance(call, space_id);
    if foreign_in_app {
        let Some(grant) = call.auth.spaces().get(space_id) else {
            return Err(DomainError::ResourceNotFound.into());
        };
        if grant.project_root.is_some() || !grant.read_classes.contains(&DocClass::Skill) {
            return Err(DomainError::ResourceNotFound.into());
        }
    }
    let scope = if let Some(cached) = space_cache.get(space_id) {
        let Some(scope) = cached.clone() else {
            return Err(DomainError::ResourceNotFound.into());
        };
        scope
    } else {
        match resolve_ability_space_by_id(call, space_id, Some(err_witnesses)).await {
            Ok(ctx) => {
                space_cache.insert(space_id.clone(), Some(ctx.clone()));
                ctx
            }
            Err(err) if corpus::hidden(&err) => {
                space_cache.insert(space_id.clone(), None);
                return Err(DomainError::ResourceNotFound.into());
            }
            Err(err) => return Err(err),
        }
    };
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
    err_witnesses.record_observed_scope(call, &scope, Some(DocClass::Skill), None);
    err_witnesses.skill_spaces.insert(space_id.clone());
    if !matches!(call.auth.kind(), PrincipalKind::Keeper(_)) {
        call.auth.taint().mark_external_read();
        call.record_skill_space_witness(space_id)?;
    }
    if let Some(proj) = project.filter(|p| &p.space_id == space_id)
        && let Err(err) = corpus::record_folder_origin(call, &scope, proj).await
    {
        return Err(if corpus::hidden(&err) {
            DomainError::ResourceNotFound.into()
        } else if is_incarnation_mismatch(&err) {
            settle_foreign_incarnation_mismatch(call, &scope, space_cache, err_witnesses, err).await
        } else {
            err
        });
    }
    Ok(scope)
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
    if let Ok(space_id) = SpaceId::parse(explicit_space)
        && (call.auth.spaces().contains_key(&space_id) || SpaceId::parse_v1(explicit_space).is_ok())
    {
        require_static_foreign_ability_grant(call, &space_id)?;
    }
    Ok(())
}

async fn confine_ability_space_history(
    call: &ToolCallContext<'_>,
    history: HistoryScope,
    err_witnesses: Option<&mut AbilityErrorWitnesses>,
) -> Result<SpaceContext, PortError> {
    require_static_foreign_ability_grant(call, &history.space_id)?;
    let non_primary = call.is_in_app() && is_non_primary_ability_space(call, &history.space_id);
    match call.confined_space(history.clone()).await {
        Ok(ctx) => Ok(ctx),
        Err(err) if is_incarnation_mismatch(&err) && non_primary => {
            if call.has_personal_source_mismatch() {
                return Err(err);
            }
            let Some(witnesses) = err_witnesses else {
                return Err(DomainError::ResourceNotFound.into());
            };
            match session::space(call, &history.space_id).await {
                Ok(fresh_ctx) => {
                    let mut tmp_cache = std::collections::HashMap::new();
                    tmp_cache.insert(history.space_id.clone(), Some(fresh_ctx.clone()));
                    Err(Box::pin(settle_foreign_incarnation_mismatch(
                        call,
                        &fresh_ctx,
                        &mut tmp_cache,
                        witnesses,
                        err,
                    ))
                    .await)
                }
                Err(refresh_err)
                    if is_incarnation_mismatch(&refresh_err)
                        && call.has_personal_source_mismatch() =>
                {
                    Err(refresh_err)
                }
                Err(refresh_err)
                    if corpus::hidden(&refresh_err) || is_incarnation_mismatch(&refresh_err) =>
                {
                    Err(DomainError::ResourceNotFound.into())
                }
                Err(refresh_err) => {
                    witnesses.record_skill_space(call, &history.space_id);
                    Err(refresh_err)
                }
            }
        }
        Err(err) => {
            if non_primary
                && !corpus::hidden(&err)
                && !call.has_personal_source_mismatch()
                && let Some(witnesses) = err_witnesses
            {
                witnesses.record_skill_space(call, &history.space_id);
            }
            Err(err)
        }
    }
}

async fn resolve_ability_space_by_id(
    call: &ToolCallContext<'_>,
    id: &SpaceId,
    err_witnesses: Option<&mut AbilityErrorWitnesses>,
) -> Result<SpaceContext, PortError> {
    require_static_foreign_ability_grant(call, id)?;
    let non_primary = call.is_in_app() && is_non_primary_ability_space(call, id);
    let live = match session::readable_space(call, id).await {
        Ok(live) => live,
        Err(err) => {
            if non_primary
                && !corpus::hidden(&err)
                && !call.has_personal_source_mismatch()
                && let Some(witnesses) = err_witnesses
            {
                witnesses.record_skill_space(call, id);
            }
            return Err(err);
        }
    };
    Box::pin(confine_ability_space_history(
        call,
        live.history,
        err_witnesses,
    ))
    .await
}

async fn resolve_ability_space_by_slug(
    call: &ToolCallContext<'_>,
    space_slug: &str,
    err_witnesses: &mut AbilityErrorWitnesses,
) -> Result<SpaceContext, PortError> {
    let history = session::space_history_by_slug(call, space_slug).await?;
    confine_ability_space_history(call, history, Some(err_witnesses)).await
}

async fn resolve_ability_explicit_space(
    call: &ToolCallContext<'_>,
    value: &str,
    err_witnesses: &mut AbilityErrorWitnesses,
) -> Result<SpaceContext, PortError> {
    if let Ok(id) = SpaceId::parse(value)
        && call.auth.spaces().contains_key(&id)
    {
        resolve_ability_space_by_id(call, &id, Some(err_witnesses)).await
    } else {
        check_static_foreign_ability_space_id(call, value)?;
        resolve_ability_space_by_slug(call, value, err_witnesses).await
    }
}

struct LoadedAbilityEpisode {
    episode: notarium_core::ports::AgentEpisode,
    project_verified: bool,
}

async fn load_episode_for_ability(
    call: &ToolCallContext<'_>,
    space_cache: &mut std::collections::HashMap<SpaceId, Option<SpaceContext>>,
    episode: &EpisodeId,
    explicit_space_id: Option<&SpaceId>,
    preloaded_hint: Option<Option<FolderRef>>,
    include_all_projects: bool,
    err_witnesses: &mut AbilityErrorWitnesses,
) -> Result<Option<LoadedAbilityEpisode>, PortError> {
    if !matches!(call.target, EgressTarget::ExternalMcp) {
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
            let _ = admit_and_witness_foreign_ability_target(
                call,
                space_cache,
                &hint.space_id,
                None,
                err_witnesses,
            )
            .await?;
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
        } else if let Some(space_ctx) =
            cached_space_ctx(call, &hint.space_id, space_cache, Some(err_witnesses)).await?
        {
            err_witnesses.record_observed_scope(call, &space_ctx, None, Some(&hint.folder_id));
            match session::project_for_folder_in(call, &space_ctx, &hint).await {
                Ok(_) => Some(hint),
                Err(error) if corpus::hidden(&error) => {
                    diagnostics.push(EpisodeDiagnostic::ProjectUnavailable);
                    unavailable_project_space = Some(hint.space_id);
                    None
                }
                Err(error) if is_incarnation_mismatch(&error) => {
                    return Err(settle_foreign_incarnation_mismatch(
                        call,
                        &space_ctx,
                        space_cache,
                        err_witnesses,
                        error,
                    )
                    .await);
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
            episode: notarium_core::ports::AgentEpisode {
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
    /// True when `project` came only from an implicit default
    /// (`InAppProvider.primary_project` or `default_space_and_project_pin`)
    /// rather than an explicit caller `project` / `space` / `session` argument.
    project_is_implicit_default: bool,
    default_space: Option<SpaceId>,
    space_cache: std::collections::HashMap<SpaceId, Option<SpaceContext>>,
}

#[derive(Default)]
struct PreloadedAbilityScope<'a> {
    episode: Option<&'a notarium_core::ports::AgentEpisode>,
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
    err_witnesses: &mut AbilityErrorWitnesses,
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

    // Before resolving a foreign slug, require Skill consent and witness
    // the Space. Keep that admitted context for the actual project lookup.
    // For ExternalMcp, also reuse any preloaded project Space context so
    // Stage 3 does not re-scan `list_spaces`.
    let mut admitted_project_slug: Option<(&str, SpaceContext)> = None;
    let admitted_project = if project_ref.is_none()
        && let Some(handle) = explicit_project
    {
        let (space_slug, slug) = session::project_handle(handle)?;
        let scope = match preloaded_project_space {
            Some(scope) => scope,
            None => resolve_ability_space_by_slug(call, space_slug, err_witnesses).await?,
        };
        let space_id = scope.scope().space_id.clone();
        space_cache.insert(space_id.clone(), Some(scope.clone()));
        let scope = if !external {
            admit_and_witness_foreign_ability_target(
                call,
                &mut space_cache,
                &space_id,
                None,
                err_witnesses,
            )
            .await?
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
            None => resolve_ability_explicit_space(call, sp, err_witnesses).await?,
        };
        let space_id = resolved.scope().space_id.clone();
        space_cache.insert(space_id.clone(), Some(resolved.clone()));
        let foreign_non_instance = !external && is_foreign_non_instance(call, &space_id);
        if foreign_non_instance {
            let _ = admit_and_witness_foreign_ability_target(
                call,
                &mut space_cache,
                &space_id,
                None,
                err_witnesses,
            )
            .await?;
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
                err_witnesses,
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
                    err_witnesses.record_observed_scope(
                        call,
                        &resolved,
                        None,
                        Some(&hint.folder_id),
                    );
                    let resolved_proj =
                        match session::project_for_folder_in(call, &resolved, hint).await {
                            Ok(proj) => proj,
                            Err(err) if is_incarnation_mismatch(&err) => {
                                return Err(settle_foreign_incarnation_mismatch(
                                    call,
                                    &resolved,
                                    &mut space_cache,
                                    err_witnesses,
                                    err,
                                )
                                .await);
                            }
                            Err(err) => return Err(err),
                        };
                    Some(resolved_proj.folder)
                }
            } else {
                in_app_primary.or(grant_root)
            }
        };
        session::admit_in_app_address(call, &resolved, project.as_ref()).await?;
        err_witnesses.record_observed_scope(
            call,
            &resolved,
            None,
            project.as_ref().map(|p| &p.folder_id),
        );
        if !external && call.auth.is_instance_space(&space_id) {
            err_witnesses.record_skill_space(call, &space_id);
            call.witness_foreign_space_error(&space_id, super::ForeignSpaceWitnessKind::Skill)?;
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
            && let Err(err) = corpus::record_folder_origin(call, &resolved, proj).await
        {
            return Err(if is_incarnation_mismatch(&err) {
                settle_foreign_incarnation_mismatch(
                    call,
                    &resolved,
                    &mut space_cache,
                    err_witnesses,
                    err,
                )
                .await
            } else {
                call.collapse_hidden(err)
            });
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
        load_episode_for_ability(
            call,
            &mut space_cache,
            id,
            None,
            preloaded_hint,
            false,
            err_witnesses,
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
        (_, Some((scope, slug))) => {
            let initial_project = scope
                .auth()
                .spaces()
                .get(&scope.scope().space_id)
                .and_then(|grant| grant.project_root.as_ref());
            err_witnesses.record_observed_scope(call, &scope, None, initial_project);
            let resolved_proj = match session::resolve_project_in(call, &scope, slug).await {
                Ok(resolved) => resolved,
                Err(err) if is_incarnation_mismatch(&err) => {
                    return Err(settle_foreign_incarnation_mismatch(
                        call,
                        &scope,
                        &mut space_cache,
                        err_witnesses,
                        err,
                    )
                    .await);
                }
                Err(err) => return Err(err),
            };
            err_witnesses.record_observed_scope(
                call,
                &scope,
                None,
                Some(&resolved_proj.folder.folder_id),
            );
            Some(resolved_proj.folder)
        }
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
        let scope = cached_space_ctx(call, &proj.space_id, &mut space_cache, Some(err_witnesses))
            .await?
            .ok_or(DomainError::ResourceNotFound)?;
        err_witnesses.record_observed_scope(call, &scope, None, Some(&proj.folder_id));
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
                    .is_some_and(|(proj_slug, _)| matches_space_slug_only(call, sp, proj_slug)) =>
                {
                    let (_, resolved) = admitted_project_slug.as_ref().expect("checked above");
                    let matching_project = project
                        .as_ref()
                        .filter(|proj| proj.space_id == resolved.scope().space_id);
                    session::admit_in_app_address(call, resolved, matching_project).await?;
                    resolved.clone()
                }
                None => {
                    let resolved = resolve_ability_explicit_space(call, sp, err_witnesses).await?;
                    let matching_project = project
                        .as_ref()
                        .filter(|proj| proj.space_id == resolved.scope().space_id);
                    if let Err(err) =
                        session::admit_in_app_address(call, &resolved, matching_project).await
                    {
                        if call.is_in_app()
                            && is_non_primary_ability_space(call, &resolved.scope().space_id)
                            && !corpus::hidden(&err)
                        {
                            if is_incarnation_mismatch(&err) {
                                return Err(settle_foreign_incarnation_mismatch(
                                    call,
                                    &resolved,
                                    &mut space_cache,
                                    err_witnesses,
                                    err,
                                )
                                .await);
                            }
                            err_witnesses.record_skill_space(call, &resolved.scope().space_id);
                        }
                        return Err(err);
                    }
                    resolved
                }
            };
            let space_id = resolved.scope().space_id.clone();
            if let Some(Some(prev)) = space_cache.get(&space_id)
                && let Err(err) = prev.scope().check(resolved.scope())
            {
                return Err(settle_foreign_incarnation_mismatch(
                    call,
                    &resolved,
                    &mut space_cache,
                    err_witnesses,
                    err.into(),
                )
                .await);
            }
            err_witnesses.record_observed_scope(
                call,
                &resolved,
                None,
                project
                    .as_ref()
                    .filter(|p| p.space_id == space_id)
                    .map(|p| &p.folder_id),
            );
            space_cache.insert(space_id.clone(), Some(resolved));
            if let Some(proj) = &project
                && proj.space_id != space_id
            {
                if !external && is_foreign_non_instance(call, &proj.space_id) {
                    let _ = admit_and_witness_foreign_ability_target(
                        call,
                        &mut space_cache,
                        &proj.space_id,
                        Some(proj),
                        err_witnesses,
                    )
                    .await?;
                }
                if !external && is_foreign_non_instance(call, &space_id) {
                    let _ = admit_and_witness_foreign_ability_target(
                        call,
                        &mut space_cache,
                        &space_id,
                        None,
                        err_witnesses,
                    )
                    .await?;
                } else if !external && call.auth.is_instance_space(&space_id) {
                    err_witnesses.record_skill_space(call, &space_id);
                    call.witness_foreign_space_error(
                        &space_id,
                        super::ForeignSpaceWitnessKind::Skill,
                    )?;
                }
                return Err(invalid(ValidationReason::ScopeMismatch));
            }
            if !external && is_foreign_non_instance(call, &space_id) {
                let matching_proj = project.as_ref().filter(|p| p.space_id == space_id);
                let _ = admit_and_witness_foreign_ability_target(
                    call,
                    &mut space_cache,
                    &space_id,
                    matching_proj,
                    err_witnesses,
                )
                .await?;
            }
            Some(space_id)
        }
        None => {
            if !external
                && let Some(proj) = &project
                && is_foreign_non_instance(call, &proj.space_id)
            {
                let _ = admit_and_witness_foreign_ability_target(
                    call,
                    &mut space_cache,
                    &proj.space_id,
                    Some(proj),
                    err_witnesses,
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

/// Collects active ability summaries across System, Instance, and the target
/// Space(s)/Project using a prebuilt [`AbilityScanPlan`].
#[allow(clippy::type_complexity)]
async fn collect_candidates_in_scope(
    call: &ToolCallContext<'_>,
    plan: AbilityScanPlan,
    system_only: bool,
    include_all_projects: bool,
    err_witnesses: &mut AbilityErrorWitnesses,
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
        let items = scan_instance_abilities_with_witness(
            call,
            &mut space_cache,
            &instance_id,
            Some(&mut *err_witnesses),
        )
        .await?;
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
        let scans_space_root = ctx.auth().can_access_space_wide(&space_id)
            || (matches!(ctx.auth().kind(), PrincipalKind::Keeper(_))
                && !ctx.auth().readonly_abilities_in_project_only()
                && ctx.auth().has_readonly_abilities_in_space(&space_id));
        err_witnesses.record_observed_scope(
            call,
            &ctx,
            Some(DocClass::Skill),
            (!scans_space_root)
                .then_some(proj_folder.as_ref())
                .flatten(),
        );
        let wide_selection = if call.is_in_app() && ctx.auth().can_access_space_wide(&space_id) {
            match call.provider_selection(&ctx).await {
                Ok(selection) => selection.filter(|sel| sel.project_only.is_none()),
                Err(err) if corpus::hidden(&err) => continue,
                Err(err) => return Err(err),
            }
        } else {
            None
        };
        let wide = proj_folder.is_none() && wide_selection.is_some();
        let skills_allowed = !matches!(ctx.auth().kind(), PrincipalKind::Keeper(_))
            && wide_selection
                .is_some_and(|sel| sel.policy.allowed_classes.contains(&DocClass::Skill));
        let mut seen_ids = BTreeSet::new();
        let mut add_skills = |result: Result<Vec<AbilitySummary>, PortError>| {
            let items = match result {
                Ok(items) => items,
                Err(err) if corpus::hidden(&err) => return Ok(()),
                Err(err) => {
                    if skills_allowed && PendingTaint::commits_on_error(&err) {
                        call.record_skill_space_witness(&space_id)?;
                    }
                    return Err(err);
                }
            };
            for item in items {
                if seen_ids.insert(item.reference.identity.clone()) {
                    if out.len() >= MAX_ABILITY_CANDIDATES {
                        if skills_allowed {
                            call.record_skill_space_witness(&space_id)?;
                        }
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
        if let Err(err) = add_skills(list_res) {
            return Err(if is_incarnation_mismatch(&err) {
                settle_foreign_incarnation_mismatch(
                    call,
                    &ctx,
                    &mut space_cache,
                    err_witnesses,
                    err,
                )
                .await
            } else {
                err
            });
        }
        if include_all_projects && proj_folder.is_none() {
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
                    Err(err) if is_incarnation_mismatch(&err) => {
                        return Err(settle_foreign_incarnation_mismatch(
                            call,
                            &ctx,
                            &mut space_cache,
                            err_witnesses,
                            err,
                        )
                        .await);
                    }
                    Err(err) => {
                        if wide && PendingTaint::commits_on_error(&err) {
                            call.record_space_projects_witness(&space_id)?;
                        }
                        return Err(err);
                    }
                };
                let mut batch_projects = Vec::with_capacity(page.items.len());
                for project in page.items {
                    if projects_scanned >= MAX_ABILITY_PROJECTS_SCANNED {
                        if wide {
                            call.record_space_projects_witness(&space_id)?;
                        }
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
                    if let Err(err) = add_skills(proj_res) {
                        return Err(if is_incarnation_mismatch(&err) {
                            settle_foreign_incarnation_mismatch(
                                call,
                                &ctx,
                                &mut space_cache,
                                err_witnesses,
                                err,
                            )
                            .await
                        } else {
                            err
                        });
                    }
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
            let cached =
                cached_space_ctx(call, &space_id, &mut space_cache, Some(err_witnesses)).await?;
            let Some(scope) = cached else {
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
    let err_checkpoint = call.egress_checkpoint();
    let mut err_witnesses = AbilityErrorWitnesses::default();
    let outcome: Result<SessionAbilities, PortError> = async {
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
    // Stage 1 (zero DB/catalog I/O, zero taint): verify caller authority,
    // credentials, grants, egress target, and pure filter arguments up front.
    let mut preloaded_episode_owned: Option<notarium_core::ports::AgentEpisode> = None;
    let mut preloaded_hint: Option<Option<FolderRef>> = None;
    let mut preloaded_default: Option<Option<(SpaceId, Option<FolderId>)>> = None;
    let mut preloaded_explicit_space: Option<SpaceContext> = None;
    let mut preloaded_project_space: Option<SpaceContext> = None;
    if let Some(saved) = &continuation {
        if saved.static_fingerprint != static_fingerprint {
            return Err(invalid(ValidationReason::CursorScopeMismatch));
        }
        // Stage 2 (zero taint, before `resolve_project` or foreign admission):
        // check ALL cross-Space target mismatches first (`ResourceNotFound`),
        // matching `resolve_ability_target_scope` and `build_ability_scan_plan`
        // precedence across every branch, and pass the single loaded episode
        // snapshot (`get_episode` for ExternalMcp, `episode_project_hint` for
        // InAppProvider) into `resolve_ability_target_scope` so Stage 2 and
        // Stage 3 observe the exact same episode without re-querying Control.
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
            // Keep all Stage 2 cursor-compatibility checks strictly
            // pre-confinement so incompatible selectors/cursors never touch
            // catalog/provider state or record foreign witnesses.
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
        let stored_episode_hint = if !explicit_project_constraint
            && let Some(ep_id) = args.session.as_ref()
        {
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
            if explicit_raw.is_some()
                && args
                    .space
                    .as_deref()
                    .is_some_and(|sp| matches_space_slug_only(call, sp, space_slug))
            {
                // Reuse the already resolved explicit Space after Stage 2 gates.
            } else {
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
                RawStage2Space::ById(id) => {
                    resolve_ability_space_by_id(call, &id, Some(&mut err_witnesses)).await?
                }
                RawStage2Space::ByHistory(history) => {
                    confine_ability_space_history(call, history, Some(&mut err_witnesses)).await?
                }
            });
        }
        if let Some(raw) = project_raw {
            let resolved_space = match raw {
                RawStage2Space::ById(id) => {
                    resolve_ability_space_by_id(call, &id, Some(&mut err_witnesses)).await?
                }
                RawStage2Space::ByHistory(history) => {
                    confine_ability_space_history(call, history, Some(&mut err_witnesses)).await?
                }
            };
            if let Some(explicit) = preloaded_explicit_space.as_ref()
                && explicit.scope().space_id == resolved_space.scope().space_id
                && let Err(err) = explicit.scope().check(resolved_space.scope())
            {
                let mut tmp_cache = std::collections::HashMap::new();
                tmp_cache.insert(
                    resolved_space.scope().space_id.clone(),
                    Some(resolved_space.clone()),
                );
                let settled = settle_foreign_incarnation_mismatch(
                    call,
                    &resolved_space,
                    &mut tmp_cache,
                    &mut err_witnesses,
                    err.into(),
                )
                .await;
                return Err(settled);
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
        &mut err_witnesses,
    )
    .await?;
    let current_target_space = target_scope
        .project
        .as_ref()
        .map(|p| p.space_id.clone())
        .or_else(|| target_scope.explicit_space_id.clone());
    let current_explicit_space_id = target_scope.explicit_space_id.clone();
    let current_resolved_project = target_scope.project.clone();

    // Stage 3a (before enumerating unscoped readable Spaces): verify resolved
    // target Space and project match the continuation.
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
    let mut plan = build_ability_scan_plan(
        call,
        target_scope,
        system_only,
        include_instance,
        &mut err_witnesses,
    )
    .await?;
    let current_default_space = plan.default_space.clone();
    let bound_scopes = plan.bound_scopes.clone();

    // Stage 3b (before scanning catalog or mutes): verify bound Space incarnations.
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
                let is_keeper = matches!(call.auth.kind(), PrincipalKind::Keeper(_));
                let incarnation_mismatch = is_incarnation_mismatch(&err);
                let mut denied_foreign_incarnation = false;
                for s in &bound_scopes {
                    let prev_scope = saved.scopes.iter().find(|prev| prev.space_id == s.space_id);
                    let incarnation_changed =
                        prev_scope.is_some_and(|prev| prev.incarnation != s.incarnation);
                    if !external && is_foreign_non_instance(call, &s.space_id) && incarnation_changed
                    {
                        let space_wide = match plan.space_cache.get(&s.space_id).and_then(|c| c.as_ref()) {
                            Some(ctx) => is_space_wide_skill_consent(call, ctx).await,
                            None => false,
                        };
                        if is_keeper || !space_wide {
                            denied_foreign_incarnation = true;
                        } else {
                            err_witnesses.skill_spaces.insert(s.space_id.clone());
                            if incarnation_mismatch {
                                err_witnesses.foreign_incarnation_mismatch = true;
                            }
                        }
                    } else if !external
                        && call.auth.is_instance_space(&s.space_id)
                        && prev_scope.is_none_or(|prev| prev.incarnation != s.incarnation)
                    {
                        if is_keeper {
                            denied_foreign_incarnation = true;
                        } else if witness_scanned_instance_space(
                            call,
                            &mut plan.space_cache,
                            &s.space_id,
                            Some(&mut err_witnesses),
                        )
                        .await?
                        {
                            if incarnation_mismatch {
                                err_witnesses.foreign_incarnation_mismatch = true;
                            }
                        } else {
                            denied_foreign_incarnation = true;
                        }
                    }
                }
                if !external && incarnation_mismatch && denied_foreign_incarnation {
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
    let (candidates, _resolved_project, mut space_cache) = collect_candidates_in_scope(
        call,
        plan,
        system_only,
        enumerate_space_projects,
        &mut err_witnesses,
    )
    .await?;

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

    // Unconditionally collect runtime shadow winners and shadowed candidates so
    // interval witnessing covers `scope`, `q`, and multi-page `cursor` uniformly.
    let mut shadowed_candidates: Vec<(AbilitySortKey, (u8, String))> = Vec::new();
    let mut winners_by_key: BTreeMap<(u8, String), Vec<AbilitySummary>> = BTreeMap::new();
    if view == View::Runtime {
        for (item, muted) in &eligible {
            if !*muted {
                let key = (
                    match item.kind {
                        AbilityKind::Role => 0_u8,
                        AbilityKind::Skill => 1_u8,
                    },
                    item.name.clone(),
                );
                if best_prec.get(&key) == Some(&item.reference.scope.precedence()) {
                    winners_by_key.entry(key).or_default().push(item.clone());
                }
            }
        }
    }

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
                if args.scope.is_none_or(|scope_filter| {
                    scope_matches_filter(&item.reference.scope, scope_filter)
                }) && matches_needle(&item)
                {
                    let sort_key = (
                        item.reference.scope.precedence(),
                        item.name.clone(),
                        item.reference.identity.mute_key(),
                    );
                    shadowed_candidates.push((sort_key, key));
                }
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
    let mut witnessed_ids = BTreeSet::new();
    for (key, item, muted) in keyed {
        let step = witnesser
            .push_candidate(
                key,
                || async {
                    if let Some(meta) = &item.metadata {
                        let space_id = &meta.reference().space_id;
                        let Some(scope) = cached_space_ctx(
                            call,
                            space_id,
                            &mut space_cache,
                            Some(&mut err_witnesses),
                        )
                        .await?
                        else {
                            return Ok(None);
                        };
                        corpus::note_metadata(call, &scope, meta).await?;
                    } else if matches!(item.reference.identity, AbilityIdentity::System { .. })
                        && !record_omitted_skill_metadata(call, &item, &mut space_cache).await?
                    {
                        return Ok(None);
                    }
                    witnessed_ids.insert(item.reference.identity.clone());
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

    // Interval shadow witnessing for `View::Runtime`: witness every higher-precedence
    // winner whose suppressed candidate falls inside this page's observed key interval
    // `(cursor_after, overflow_key]` (or `(cursor_after, +inf)` when exhausted).
    if !shadowed_candidates.is_empty() {
        let upper_bound = page.overflow_key();
        let mut keys_to_witness: BTreeSet<(u8, String)> = BTreeSet::new();
        for (shadowed_key, winner_key) in shadowed_candidates {
            let after_lower = cursor_after
                .as_ref()
                .is_none_or(|lower| &shadowed_key > lower);
            let within_upper = upper_bound.is_none_or(|upper| &shadowed_key <= upper);
            if after_lower && within_upper {
                keys_to_witness.insert(winner_key);
            }
        }
        for key in keys_to_witness {
            if let Some(winners) = winners_by_key.remove(&key) {
                for winner in winners {
                    if !witnessed_ids.insert(winner.reference.identity.clone()) {
                        continue;
                    }
                    if let Some(meta) = &winner.metadata {
                        let space_id = &meta.reference().space_id;
                        let Some(scope) = cached_space_ctx(
                            call,
                            space_id,
                            &mut space_cache,
                            Some(&mut err_witnesses),
                        )
                        .await?
                        else {
                            return Err(DomainError::ResourceNotFound.into());
                        };
                        corpus::note_metadata(call, &scope, meta).await?;
                    } else if matches!(winner.reference.identity, AbilityIdentity::System { .. }) {
                        let _ =
                            record_omitted_skill_metadata(call, &winner, &mut space_cache).await?;
                    }
                }
            }
        }
    }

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
    .await;
    if let Err(error) = outcome {
        let settled = err_witnesses
            .finish_error(call, err_checkpoint, error, false)
            .await?;
        return Err(settled);
    }
    outcome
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
    Ok(
        parse_explicit_identity_scoped(call, raw, None, None, true, None)
            .await?
            .map(ExplicitAbility::into_identity),
    )
}

// Filter project membership before picking a Space. A matching ID in an
// unrelated project must not shadow the Instance ability.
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
    err_witnesses: Option<&mut AbilityErrorWitnesses>,
) -> Result<Option<ExplicitAbility>, PortError> {
    let trimmed = raw.trim();
    if let Ok(identity) = AbilityIdentity::parse_mute_key(trimmed) {
        return Ok(Some(ExplicitAbility::Key(identity)));
    }
    if let Ok(note_id) = NoteId::parse_v1(trimmed) {
        // Under InAppProvider, bare NoteId lookup stays strictly within
        // the explicit scope (or primary_space when unscoped) + Instance Space.
        let target_space = scoped_space.or_else(|| {
            (!matches!(call.target, EgressTarget::ExternalMcp))
                .then(|| call.auth.pinned_write_space())
                .flatten()
        });
        if let Some(space_id) = target_space {
            let collected_witnesses = std::sync::Mutex::new(AbilityErrorWitnesses::default());
            let summary = Box::pin(scoped_note_identity(
                call.registry,
                |candidate_space| {
                    let candidate_space = candidate_space.clone();
                    let collected_witnesses = &collected_witnesses;
                    async move {
                        if call.is_in_app() {
                            let mut local_witnesses = AbilityErrorWitnesses::default();
                            let resolved = resolve_ability_space_by_id(
                                call,
                                &candidate_space,
                                Some(&mut local_witnesses),
                            )
                            .await;
                            collected_witnesses
                                .lock()
                                .unwrap_or_else(|err| err.into_inner())
                                .merge_from(local_witnesses);
                            match resolved {
                                Ok(ctx) => {
                                    if call.auth.is_instance_space(&candidate_space) {
                                        if ctx.auth().spaces().get(&candidate_space).is_none_or(
                                            |grant| !grant.read_classes.contains(&DocClass::Skill),
                                        ) {
                                            return Ok(None);
                                        }
                                        {
                                            let mut witnesses = collected_witnesses
                                                .lock()
                                                .unwrap_or_else(|err| err.into_inner());
                                            witnesses.record_observed_scope(
                                                call,
                                                &ctx,
                                                Some(DocClass::Skill),
                                                None,
                                            );
                                            witnesses
                                                .record_skill_space(call, &ctx.scope().space_id);
                                        }
                                        call.witness_foreign_space_error(
                                            &candidate_space,
                                            super::ForeignSpaceWitnessKind::Skill,
                                        )?;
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
            .await;
            if let Some(witnesses) = err_witnesses {
                witnesses.merge_from(
                    collected_witnesses
                        .into_inner()
                        .unwrap_or_else(|err| err.into_inner()),
                );
            }
            let summary = summary?.ok_or(DomainError::ResourceNotFound)?;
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
    preloaded_episode: Option<&notarium_core::ports::AgentEpisode>,
    allow_muted: bool,
    err_witnesses: &mut AbilityErrorWitnesses,
) -> Result<ResolvedAbility, PortError> {
    let trimmed = selector.trim();
    let explicit_syntax = trimmed.starts_with("note:") || trimmed.starts_with("system:");
    let mut preloaded_explicit_space = None;
    let mut preloaded_project_space = None;
    if explicit_syntax {
        let identity = AbilityIdentity::parse_mute_key(trimmed)
            .map_err(|_| invalid(ValidationReason::InvalidId))?;
        // A foreign note key requires a live static Space grant before any
        // `list_spaces` probe and is statically incompatible with a primary project.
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
                let project_space =
                    resolve_ability_space_by_slug(call, space, err_witnesses).await?;
                let project_space_id = project_space.scope().space_id.clone();
                if call.auth.pinned_write_space() == Some(&project_space_id) {
                    // Conflicting selectors still go through normal scope validation.
                    let explicit_resolved = match explicit_space {
                        Some(sp) if matches_space_slug_only(call, sp, space) => {
                            Some(project_space.clone())
                        }
                        Some(sp) => {
                            Some(resolve_ability_explicit_space(call, sp, err_witnesses).await?)
                        }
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
    if !explicit_syntax && NoteId::parse_v1(trimmed).is_err() {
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
        err_witnesses,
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
        Some(err_witnesses),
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
                let _ = admit_and_witness_foreign_ability_target(
                    call,
                    &mut target_scope.space_cache,
                    &note.space_id,
                    matching_proj,
                    err_witnesses,
                )
                .await?;
            } else if call.auth.is_instance_space(&note.space_id)
                && !witness_scanned_instance_space(
                    call,
                    &mut target_scope.space_cache,
                    &note.space_id,
                    Some(err_witnesses),
                )
                .await?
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
    let plan = build_ability_scan_plan(call, target_scope, false, true, err_witnesses).await?;
    let (candidates, project, mut space_cache) =
        collect_candidates_in_scope(call, plan, false, false, err_witnesses).await?;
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
        let best_refs: Vec<&AbilitySummary> = best.iter().collect();
        let witnessed =
            witness_ambiguous_abilities(call, &best_refs, &mut space_cache, Some(err_witnesses))
                .await?;
        if !witnessed {
            return Err(DomainError::ResourceNotFound.into());
        }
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

async fn read_ability_body(
    call: &ToolCallContext<'_>,
    summary: &AbilitySummary,
    mut err_witnesses: Option<&mut AbilityErrorWitnesses>,
) -> Result<(String, bool), PortError> {
    match &summary.reference.identity {
        AbilityIdentity::System { name } => {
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
            call.record_system_ability(name)?;
            if let Some(witnesses) = err_witnesses {
                witnesses.record_system_ability(call);
            }
            Ok((text, false))
        }
        AbilityIdentity::Note { note } => {
            let ctx = match err_witnesses.as_deref_mut() {
                Some(witnesses) => {
                    resolve_ability_space_by_id(call, &note.space_id, Some(witnesses)).await?
                }
                None => session::space(call, &note.space_id).await?,
            };
            let ability_project = match &summary.reference.scope {
                AbilityScope::Project(project) => Some(&project.folder_id),
                AbilityScope::Space(_) | AbilityScope::Instance | AbilityScope::System => None,
            };
            if let Some(witnesses) = err_witnesses.as_deref_mut() {
                witnesses.record_observed_scope(call, &ctx, Some(DocClass::Skill), ability_project);
            }
            let snapshot = match call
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
                .await
            {
                Ok(snapshot) => snapshot,
                Err(err)
                    if is_incarnation_mismatch(&err)
                        && call.is_in_app()
                        && is_non_primary_ability_space(call, &note.space_id) =>
                {
                    if let Some(witnesses) = err_witnesses.as_deref_mut() {
                        let mut tmp_cache = std::collections::HashMap::new();
                        tmp_cache.insert(note.space_id.clone(), Some(ctx.clone()));
                        return Err(settle_foreign_incarnation_mismatch(
                            call,
                            &ctx,
                            &mut tmp_cache,
                            witnesses,
                            err,
                        )
                        .await);
                    }
                    return Err(DomainError::ResourceNotFound.into());
                }
                Err(err) => return Err(err),
            };
            let metadata = snapshot.document.metadata();
            if snapshot.document.reference() != note
                || snapshot.document.revision() != &summary.reference.revision
                || snapshot.document.lifecycle() != Lifecycle::Active
                || metadata.current_lifecycle() != Lifecycle::Active
                || snapshot.current_ability_scope.as_ref() != Some(&summary.reference.scope)
            {
                return Err(DomainError::ResourceNotFound.into());
            }
            let carrier_text = match corpus::note_document(call, &ctx, &snapshot.document).await {
                Ok(text) => text,
                Err(err) if corpus::hidden(&err) => {
                    return Err(DomainError::ResourceNotFound.into());
                }
                Err(err) => return Err(err),
            };
            if let Some(witnesses) = err_witnesses
                && is_space_wide_skill_consent(call, &ctx).await
            {
                witnesses.record_skill_space(call, &note.space_id);
            }
            let foreign = is_foreign_non_instance(call, &note.space_id);
            if foreign {
                call.auth.taint().mark_external_read();
            }
            if !matches!(call.target, EgressTarget::ExternalMcp)
                && carrier_text.len() > MAX_IN_APP_BODY_BYTES
            {
                return Err(invalid(ValidationReason::BudgetExceeded));
            }
            let carrier = Carrier::scan(&carrier_text)?;
            let instructions = ability_instructions(carrier.body.slice(&carrier_text)?);
            Ok((instructions.to_owned(), foreign))
        }
    }
}

async fn cached_space_ctx(
    call: &ToolCallContext<'_>,
    space_id: &SpaceId,
    space_cache: &mut std::collections::HashMap<SpaceId, Option<SpaceContext>>,
    err_witnesses: Option<&mut AbilityErrorWitnesses>,
) -> Result<Option<SpaceContext>, PortError> {
    if let Some(entry) = space_cache.get(space_id) {
        return entry
            .as_ref()
            .map(|scope| call.refresh_space(scope))
            .transpose();
    }
    let fetched = match Box::pin(resolve_ability_space_by_id(call, space_id, err_witnesses)).await {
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

async fn witness_ambiguous_abilities(
    call: &ToolCallContext<'_>,
    candidates: &[&AbilitySummary],
    space_cache: &mut std::collections::HashMap<SpaceId, Option<SpaceContext>>,
    mut err_witnesses: Option<&mut AbilityErrorWitnesses>,
) -> Result<bool, PortError> {
    if !call.is_in_app() {
        return Ok(true);
    }
    let mut by_space: BTreeMap<SpaceId, Vec<&AbilitySummary>> = BTreeMap::new();
    let mut first_system: Option<&AbilitySummary> = None;
    for candidate in candidates {
        match &candidate.reference.identity {
            AbilityIdentity::System { .. } => {
                if first_system.is_none() {
                    first_system = Some(candidate);
                }
            }
            AbilityIdentity::Note { note } => {
                by_space
                    .entry(note.space_id.clone())
                    .or_default()
                    .push(candidate);
            }
        }
    }
    let mut verified_spaces = Vec::with_capacity(by_space.len());
    for (space_id, space_candidates) in by_space {
        call.invalidate_provider_selection(&space_id);
        let Some(scope) =
            cached_space_ctx(call, &space_id, space_cache, err_witnesses.as_deref_mut()).await?
        else {
            return Ok(false);
        };
        let scope = match confine_ability_space_history(
            call,
            scope.scope().clone(),
            err_witnesses.as_deref_mut(),
        )
        .await
        {
            Ok(confined) => confined,
            Err(err) if corpus::hidden(&err) => return Ok(false),
            Err(err) => return Err(err),
        };
        let sel = match call.provider_selection(&scope).await {
            Ok(Some(sel)) => sel,
            Ok(None) => return Ok(false),
            Err(err) if corpus::hidden(&err) => return Ok(false),
            Err(err) => return Err(err),
        };
        if !sel.policy.allowed_classes.contains(&DocClass::Skill) {
            return Ok(false);
        }
        let project_req = sel
            .project_only
            .as_ref()
            .map(|p| p.folder_id.clone())
            .or_else(|| {
                let mut single: Option<&FolderId> = None;
                for candidate in &space_candidates {
                    match &candidate.reference.scope {
                        AbilityScope::Project(p) => match single {
                            None => single = Some(&p.folder_id),
                            Some(existing) if existing == &p.folder_id => {}
                            Some(_) => return None,
                        },
                        _ => return None,
                    }
                }
                single.cloned()
            });
        if let Some(w) = err_witnesses.as_deref_mut() {
            w.record_observed_scope(call, &scope, Some(DocClass::Skill), project_req.as_ref());
        }
        for candidate in &space_candidates {
            let Some(meta) = &candidate.metadata else {
                return Ok(false);
            };
            if sel
                .project_only
                .as_ref()
                .is_some_and(|project| !meta.in_project(project))
            {
                return Ok(false);
            }
            match notarium_core::classes::ClassEgressFence::provider_note_metadata(
                meta,
                scope.auth(),
                &sel.policy,
            ) {
                Ok(_) => {
                    if let Some(w) = err_witnesses.as_deref_mut() {
                        w.record_observed_note(call, &scope, meta);
                    }
                }
                Err(err) => {
                    let err: PortError = err.into();
                    if corpus::hidden(&err) {
                        return Ok(false);
                    }
                    return Err(err);
                }
            }
        }
        let space_wide =
            scope.auth().can_access_space_wide(&space_id) && sel.project_only.is_none();
        verified_spaces.push((space_id, scope, space_wide, space_candidates));
    }
    if let Some(sys) = first_system {
        if !record_omitted_skill_metadata(call, sys, space_cache).await? {
            return Ok(false);
        }
        if let Some(w) = err_witnesses.as_deref_mut() {
            w.system_ability = true;
        }
    }
    for (space_id, scope, space_wide, space_candidates) in verified_spaces {
        if call.auth.pinned_write_space() == Some(&space_id)
            || matches!(call.auth.kind(), PrincipalKind::Keeper(_))
        {
            // Primary-Space and Keeper preflight ambiguity rejections intentionally
            // leave empty error egress (`InvalidState` discloses no bodies/metadata,
            // avoids overflowing `MAX_TOOL_WITNESSES` on `>64` colliding skills, and
            // avoids emitting Space-wide `skill_spaces` under project-pinned primary
            // providers; see `docs/agents.md` error egress rules).
            let _ = (scope, space_wide, space_candidates);
            continue;
        }
        if !call.auth.is_instance_space(&space_id) {
            call.auth.taint().mark_external_read();
        }
        if space_wide {
            call.record_skill_space_witness(&space_id)?;
            if let Some(w) = err_witnesses.as_deref_mut() {
                w.skill_spaces.insert(space_id);
            }
        } else if let Some(meta) = space_candidates
            .first()
            .and_then(|candidate| candidate.metadata.as_ref())
        {
            corpus::note_metadata(call, &scope, meta).await?;
        }
    }
    Ok(true)
}

async fn record_omitted_skill_metadata(
    call: &ToolCallContext<'_>,
    skill: &AbilitySummary,
    space_cache: &mut std::collections::HashMap<SpaceId, Option<SpaceContext>>,
) -> Result<bool, PortError> {
    match &skill.reference.identity {
        AbilityIdentity::System { name } => {
            if !in_app_allows_system_abilities(call) {
                return Ok(false);
            }
            let builtin = read_system_ability(&call.account(), &skill.reference)?;
            if !matches!(call.target, EgressTarget::ExternalMcp) {
                let Some(iap) = call.auth.in_app_provider() else {
                    return Ok(false);
                };
                let Some(primary_ctx) =
                    cached_space_ctx(call, &iap.primary_space, space_cache, None).await?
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
            call.record_system_ability(name)?;
            Ok(true)
        }
        AbilityIdentity::Note { note } => {
            let Some(meta) = &skill.metadata else {
                return Ok(false);
            };
            let Some(ctx) = cached_space_ctx(call, &note.space_id, space_cache, None).await? else {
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
    let err_checkpoint = call.egress_checkpoint();
    let mut err_witnesses = AbilityErrorWitnesses::default();
    let outcome: Result<Value, PortError> = async {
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
            &mut err_witnesses,
        )
        .await?;
        let summary = resolved.summary;
        let muted = resolved.muted;
        let (instructions, _) = read_ability_body(call, &summary, Some(&mut err_witnesses)).await?;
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
    if let Err(error) = outcome {
        let settled = err_witnesses
            .finish_error(call, err_checkpoint, error, false)
            .await?;
        return Err(settled);
    }
    outcome
}

pub(super) async fn resolve_attached_skills_with<A, F, Fut>(
    catalog: &dyn notarium_core::ports::ControlCatalogPort,
    account: A,
    instance_space: Option<&SpaceId>,
    allow_system: bool,
    space_ctx: F,
    role: &AbilitySummary,
    mutes: &notarium_core::ports::AbilityMuteFilter,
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
        None,
    ))
    .await
}

#[allow(clippy::too_many_arguments)]
async fn resolve_attached_skills_inner<A, F, Fut>(
    catalog: &dyn notarium_core::ports::ControlCatalogPort,
    account: A,
    instance_space: Option<&SpaceId>,
    allow_system: bool,
    mut space_ctx: F,
    role: &AbilitySummary,
    mutes: &notarium_core::ports::AbilityMuteFilter,
    in_app_call: Option<&ToolCallContext<'_>>,
    mut err_witnesses: Option<&mut AbilityErrorWitnesses>,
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
                            if call.auth.is_instance_space(&space) {
                                let _ = witness_scanned_instance_space(
                                    call,
                                    &mut in_app_space_cache,
                                    &space,
                                    err_witnesses.as_deref_mut(),
                                )
                                .await?;
                            }
                            let Some(ctx) = cached_space_ctx(
                                call,
                                &space,
                                &mut in_app_space_cache,
                                err_witnesses.as_deref_mut(),
                            )
                            .await?
                            else {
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
                                    scan_instance_abilities_with_witness(
                                        call,
                                        &mut in_app_space_cache,
                                        instance_id,
                                        err_witnesses.as_deref_mut(),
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
                                    if let (Some(call), Some(w)) =
                                        (in_app_call, err_witnesses.as_deref_mut())
                                    {
                                        let scans_space_root =
                                            ctx.auth().can_access_space_wide(&space_id)
                                                || (matches!(
                                                    ctx.auth().kind(),
                                                    PrincipalKind::Keeper(_)
                                                ) && !ctx
                                                    .auth()
                                                    .readonly_abilities_in_project_only()
                                                    && ctx.auth().has_readonly_abilities_in_space(
                                                        &space_id,
                                                    ));
                                        w.record_observed_scope(
                                            call,
                                            &ctx,
                                            Some(DocClass::Skill),
                                            (!scans_space_root)
                                                .then_some(proj_folder.as_ref())
                                                .flatten(),
                                        );
                                    }
                                    match catalog
                                        .list_space_abilities(ctx.clone(), proj_folder)
                                        .await
                                    {
                                        Ok(found) => items.extend(found),
                                        Err(err) if corpus::hidden(&err) => {}
                                        Err(err)
                                            if is_incarnation_mismatch(&err)
                                                && in_app_call.is_some_and(|call| {
                                                    call.is_in_app()
                                                        && is_non_primary_ability_space(
                                                            call, &space_id,
                                                        )
                                                }) =>
                                        {
                                            let call = in_app_call.expect("checked above");
                                            if let Some(w) = err_witnesses.as_deref_mut() {
                                                return Err(settle_foreign_incarnation_mismatch(
                                                    call,
                                                    &ctx,
                                                    &mut in_app_space_cache,
                                                    w,
                                                    err,
                                                )
                                                .await);
                                            }
                                            return Err(DomainError::ResourceNotFound.into());
                                        }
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
                                let Some(refreshed) = cached_space_ctx(
                                    call,
                                    &space_id,
                                    &mut in_app_space_cache,
                                    err_witnesses.as_deref_mut(),
                                )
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
                    if let Some(call) = in_app_call {
                        let witnessed = witness_ambiguous_abilities(
                            call,
                            &winners,
                            &mut in_app_space_cache,
                            err_witnesses.as_deref_mut(),
                        )
                        .await?;
                        if !witnessed {
                            return Err(DomainError::ResourceNotFound.into());
                        }
                    }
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
    mutes: &notarium_core::ports::AbilityMuteFilter,
    err_witnesses: &mut AbilityErrorWitnesses,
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
        Some(err_witnesses),
    ))
    .await
}

async fn pack_attached_skills(
    call: &mut ToolCallContext<'_>,
    attached: Vec<AbilitySummary>,
    budget_tokens: usize,
    used_tokens: &mut usize,
    foreign_observed: &mut bool,
    err_witnesses: &mut AbilityErrorWitnesses,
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
        let checkpoint = call.egress_checkpoint();
        let should_omit = match read_ability_body(call, &skill, Some(err_witnesses)).await {
            Ok((skill_body, skill_foreign)) => {
                let skill_tokens =
                    meta_tokens.saturating_add(estimate_conservative_tokens(&skill_body));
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
                    None
                } else {
                    Some(skill_foreign)
                }
            }
            Err(PortError::Domain(DomainError::ValidationFailed { diagnostic }))
                if diagnostic.reason == ValidationReason::BudgetExceeded
                    && !call.egress_overflowed() =>
            {
                // An optional attached skill whose body exceeds the in-app body cap
                // degrades to `omittedSkills` instead of aborting `use_role`.
                Some(skill_foreign_hint)
            }
            Err(err) if corpus::hidden(&err) => {
                call.rollback_egress(checkpoint.clone());
                if let AbilityIdentity::Note { note } = &skill.reference.identity
                    && call.auth.is_instance_space(&note.space_id)
                {
                    let _ = witness_scanned_instance_space(
                        call,
                        &mut space_cache,
                        &note.space_id,
                        Some(err_witnesses),
                    )
                    .await?;
                }
                None
            }
            Err(err) => return Err(err),
        };
        if let Some(skill_foreign) = should_omit {
            call.rollback_egress(checkpoint);
            let meta_checkpoint = call.egress_checkpoint();
            if record_omitted_skill_metadata(call, &skill, &mut space_cache).await? {
                let (confined_auth, space_wide_skill) = match &skill.reference.identity {
                    AbilityIdentity::Note { note } => {
                        match space_cache.get(&note.space_id).and_then(|c| c.as_ref()) {
                            Some(ctx) => (ctx.auth(), is_space_wide_skill_consent(call, ctx).await),
                            None => (&call.auth, false),
                        }
                    }
                    AbilityIdentity::System { .. } => (&call.auth, false),
                };
                if used_tokens.saturating_add(meta_tokens) <= budget_tokens {
                    *used_tokens = used_tokens.saturating_add(meta_tokens);
                    *foreign_observed |= skill_foreign;
                    err_witnesses.record_skill_metadata_with_auth(
                        call.is_in_app(),
                        confined_auth,
                        space_wide_skill,
                        &skill,
                    );
                    omitted_skills.push(json!({
                        "ref": skill.reference.identity.mute_key(),
                        "name": skill.name,
                        "description": skill.description,
                        "scope": scope_json(&skill.reference.scope),
                    }));
                } else if used_tokens.saturating_add(name_tokens) <= budget_tokens {
                    *used_tokens = used_tokens.saturating_add(name_tokens);
                    *foreign_observed |= skill_foreign;
                    err_witnesses.record_skill_metadata_with_auth(
                        call.is_in_app(),
                        confined_auth,
                        space_wide_skill,
                        &skill,
                    );
                    omitted_skills.push(json!({
                        "ref": skill.reference.identity.mute_key(),
                        "name": skill.name,
                        "description": Value::Null,
                        "scope": scope_json(&skill.reference.scope),
                    }));
                } else {
                    settle_budget_dropped_skill_egress(
                        confined_auth,
                        call.is_in_app(),
                        space_wide_skill,
                        &call.egress,
                        &call.egress_overflowed,
                        meta_checkpoint,
                        err_witnesses,
                        &skill,
                        skill_foreign,
                        foreign_observed,
                    )?;
                }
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
) -> Result<Value, PortError> {
    if !saved.already_active {
        call.mark_replayed();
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
        return replay_bound_role_payload(call, episode_id, &saved, budget_tokens).await;
    }

    struct PreparedAbilityUse {
        summary: AbilitySummary,
        project: Option<FolderRef>,
        instructions: String,
        used_tokens: usize,
        loaded_skills: Vec<Value>,
        omitted_skills: Vec<Value>,
    }

    let prep_checkpoint = call.egress_checkpoint();
    let mut err_witnesses = AbilityErrorWitnesses::default();
    let mut foreign_observed = false;
    let mut preloaded_episode: Option<notarium_core::ports::AgentEpisode> = None;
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
            &mut err_witnesses,
        )
        .await?;
        let summary = resolved.summary;
        let project = resolved.project;
        let (instructions, body_foreign) =
            read_ability_body(call, &summary, Some(&mut err_witnesses)).await?;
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
        let attached = resolve_attached_skills(call, &summary, &mutes, &mut err_witnesses).await?;
        let (loaded_skills, omitted_skills) = pack_attached_skills(
            call,
            attached,
            budget_tokens,
            &mut used_tokens,
            &mut foreign_observed,
            &mut err_witnesses,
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
                call.rollback_egress(prep_checkpoint);
                return replay_bound_role_payload(call, episode_id, &saved, budget_tokens).await;
            }
            let settled = err_witnesses
                .finish_error(call, prep_checkpoint, error, foreign_observed)
                .await?;
            return Err(settled);
        }
        Err(error) => {
            let settled = err_witnesses
                .finish_error(call, prep_checkpoint, error, foreign_observed)
                .await?;
            return Err(settled);
        }
    };

    let outcome: Result<Value, PortError> = async {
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
    if let Err(error) = outcome {
        let settled = err_witnesses
            .finish_error(call, prep_checkpoint, error, foreign_observed)
            .await?;
        return Err(settled);
    }
    if foreign_observed {
        call.auth.taint().mark_external_read();
    }
    outcome
}

fn role_scope_matches_project(scope: &AbilityScope, project: Option<&FolderRef>) -> bool {
    match scope {
        AbilityScope::System | AbilityScope::Instance => true,
        AbilityScope::Space(space) => project.is_none_or(|folder| &folder.space_id == space),
        AbilityScope::Project(folder) => project == Some(folder),
    }
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct RoleBindPlan {
    already_active: bool,
    role: AbilityRef,
    #[serde(deserialize_with = "notarium_core::ports::control::deserialize_required_option")]
    project_hint: Option<FolderRef>,
    clear_project_hint: bool,
    expected_project_hint: ExpectedEpisodeProject,
}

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
        call.mark_replayed();
    }
    replay_bind_episode_role(call, episode_id, &plan, replayed).await?;
    Ok(plan)
}

async fn load_pinned_role_snapshot(
    call: &mut ToolCallContext<'_>,
    role: &AbilityRef,
    mut err_witnesses: Option<&mut AbilityErrorWitnesses>,
) -> Result<(AbilitySummary, String, bool), PortError> {
    match &role.identity {
        AbilityIdentity::System { .. } => {
            let summary = list_system_abilities(&call.account())
                .into_iter()
                .find(|item| item.reference == *role && item.kind == AbilityKind::Role)
                .ok_or(DomainError::ResourceNotFound)?;
            let (instructions, foreign) = read_ability_body(call, &summary, err_witnesses).await?;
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
                    if foreign && notarium_core::auth::PendingTaint::commits_on_error(&err) {
                        call.auth.taint().mark_external_read();
                    }
                    return Err(err);
                }
            };
            if live.kind != AbilityKind::Role
                || live.reference.scope != role.scope
                || live.lifecycle != Lifecycle::Active
            {
                if foreign {
                    call.auth.taint().mark_external_read();
                }
                return Err(DomainError::ResourceNotFound.into());
            }
            let ctx =
                resolve_ability_space_by_id(call, &note.space_id, err_witnesses.as_deref_mut())
                    .await?;
            let role_project = match &role.scope {
                AbilityScope::Project(project) => Some(&project.folder_id),
                AbilityScope::Space(_) | AbilityScope::Instance | AbilityScope::System => None,
            };
            if let Some(witnesses) = err_witnesses.as_deref_mut() {
                witnesses.record_observed_scope(call, &ctx, Some(DocClass::Skill), role_project);
            }
            let snapshot = match call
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
                .await
            {
                Ok(snapshot) => snapshot,
                Err(err)
                    if is_incarnation_mismatch(&err)
                        && call.is_in_app()
                        && is_non_primary_ability_space(call, &note.space_id) =>
                {
                    if let Some(witnesses) = err_witnesses.as_deref_mut() {
                        let mut tmp_cache = std::collections::HashMap::new();
                        tmp_cache.insert(note.space_id.clone(), Some(ctx.clone()));
                        return Err(settle_foreign_incarnation_mismatch(
                            call,
                            &ctx,
                            &mut tmp_cache,
                            witnesses,
                            err,
                        )
                        .await);
                    }
                    return Err(DomainError::ResourceNotFound.into());
                }
                Err(err) => return Err(err),
            };
            let metadata = snapshot.document.metadata();
            if snapshot.document.reference() != note
                || snapshot.document.revision() != &role.revision
                || snapshot.document.lifecycle() != Lifecycle::Active
                || metadata.current_lifecycle() != Lifecycle::Active
                || snapshot.current_ability_scope.as_ref() != Some(&role.scope)
            {
                if foreign {
                    call.auth.taint().mark_external_read();
                }
                return Err(DomainError::ResourceNotFound.into());
            }
            let carrier_text = corpus::note_document(call, &ctx, &snapshot.document).await?;
            if let Some(witnesses) = err_witnesses
                && is_space_wide_skill_consent(call, &ctx).await
            {
                witnesses.record_skill_space(call, &note.space_id);
            }
            if foreign {
                call.auth.taint().mark_external_read();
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
    let err_checkpoint = call.egress_checkpoint();
    let mut err_witnesses = AbilityErrorWitnesses::default();
    if !allow_degrade_none && call.is_in_app() {
        if let Some(p) = saved.project_hint.as_ref()
            && is_foreign_non_instance(call, &p.space_id)
            && let Ok(ctx) = session::space(call, &p.space_id).await
            && is_space_wide_skill_consent(call, &ctx).await
        {
            err_witnesses.record_skill_space(call, &p.space_id);
        }
        match &saved.role.identity {
            AbilityIdentity::System { .. } => {
                err_witnesses.record_system_ability(call);
            }
            AbilityIdentity::Note { note } => {
                if let Ok(ctx) = session::space(call, &note.space_id).await
                    && is_space_wide_skill_consent(call, &ctx).await
                {
                    err_witnesses.record_skill_space(call, &note.space_id);
                }
            }
        }
    }
    let mut foreign_observed = !allow_degrade_none
        && (saved
            .project_hint
            .as_ref()
            .is_some_and(|p| is_foreign_non_instance(call, &p.space_id))
            || saved
                .role
                .note_ref()
                .is_some_and(|note| is_foreign_non_instance(call, &note.space_id)));
    let outcome: Result<Option<Value>, PortError> =
        async {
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
            let (pinned_summary, instructions, body_foreign) = match load_pinned_role_snapshot(
                call,
                &saved.role,
                (!allow_degrade_none).then_some(&mut err_witnesses),
            )
            .await
            {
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
                match resolve_attached_skills(call, &pinned_summary, &mutes, &mut err_witnesses)
                    .await
                {
                    Ok(skills) => (skills, false),
                    Err(PortError::Domain(DomainError::ValidationFailed { diagnostic }))
                        if diagnostic.reason == ValidationReason::InvalidState =>
                    {
                        (Vec::new(), false)
                    }
                    // A larger catalog can prevent a fresh skill lookup after Control
                    // has confirmed the binding. Keep the pinned role on replay.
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
                &mut err_witnesses,
            )
            .await?;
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
        .await;
    if let Err(error) = outcome {
        let settled = err_witnesses
            .finish_error(call, err_checkpoint, error, foreign_observed)
            .await?;
        return Err(settled);
    }
    if foreign_observed {
        call.auth.taint().mark_external_read();
    }
    outcome
}

/// Validates that a role requested on `start_session` exists, is active/healthy,
/// is not muted in the episode's target project scope, fits the activation token
/// budget, and has unambiguous attached skill links — before creating or resuming
/// an episode in Control.
pub(super) async fn validate_session_role(
    call: &ToolCallContext<'_>,
    selector: &str,
    project: Option<&FolderRef>,
) -> Result<AbilityRef, PortError> {
    let err_checkpoint = call.egress_checkpoint();
    let mut err_witnesses = AbilityErrorWitnesses::default();
    let outcome: Result<AbilityRef, PortError> = async {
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
            &mut err_witnesses,
        )
        .await?;
        let summary = resolved.summary;
        let (instructions, _) = read_ability_body(call, &summary, Some(&mut err_witnesses)).await?;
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
        let _ = resolve_attached_skills(call, &summary, &mutes, &mut err_witnesses).await?;
        Ok(summary.reference)
    }
    .await;
    if let Err(error) = outcome {
        let settled = err_witnesses
            .finish_error(call, err_checkpoint, error, false)
            .await?;
        return Err(settled);
    }
    outcome
}

/// Read-only role renderer for `start_session` after `start_or_resume_episode`
/// has atomically persisted any requested `active_role`. Degrades to `Ok(None)`
/// if the role became muted, out of scope, or hidden.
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

/// Lists runtime ability summaries visible for `start_session` bootstrap output.
pub(super) async fn session_ability_summaries(
    call: &mut ToolCallContext<'_>,
    episode: &AgentEpisode,
) -> Result<SessionAbilities, PortError> {
    // When the session's bound project is unavailable, `list_abilities(session: id)`
    // fails closed with `ResourceNotFound`; skip inserting a continuation cursor so
    // bootstrap neither hands back an unusable cursor nor evicts active cursors.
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
    if !selection
        .policy
        .allowed_classes
        .contains(&notarium_core::classes::DocClass::Skill)
    {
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
    } else if let Ok(note_id) = NoteId::parse_v1(trimmed) {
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

#[allow(clippy::too_many_arguments)]
fn settle_budget_dropped_skill_egress(
    auth: &notarium_core::auth::EngineAuthContext,
    is_in_app: bool,
    space_wide_skill: bool,
    egress: &std::sync::Mutex<notarium_core::ports::BranchEgressScope>,
    overflowed: &std::sync::atomic::AtomicBool,
    meta_checkpoint: notarium_core::ports::BranchEgressScope,
    err_witnesses: &mut AbilityErrorWitnesses,
    skill: &AbilitySummary,
    skill_foreign: bool,
    foreign_observed: &mut bool,
) -> Result<(), PortError> {
    *foreign_observed |= skill_foreign;
    err_witnesses.record_skill_metadata_with_auth(is_in_app, auth, space_wide_skill, skill);
    match &skill.reference.identity {
        AbilityIdentity::System { .. } => {
            *egress.lock().expect("egress scope") = meta_checkpoint;
            if is_in_app {
                super::record_egress_in_scope(auth, egress, overflowed, None, |scope| {
                    scope.system_ability = true;
                })?;
            }
        }
        AbilityIdentity::Note { note } => {
            if is_in_app
                && (!space_wide_skill
                    || matches!(auth.kind(), PrincipalKind::Keeper(_))
                    || auth.pinned_write_space() == Some(&note.space_id)
                    || !auth.can_access_space_wide(&note.space_id))
            {
                // Keep the exact `NoteEgressWitness` recorded by
                // `record_omitted_skill_metadata` so primary-Space, Keeper, and
                // project-pinned foreign attached skills dropped for budget
                // remain witnessed for class, project, and liveness checks.
                if skill_foreign {
                    auth.taint().mark_external_read();
                }
            } else if is_in_app {
                *egress.lock().expect("egress scope") = meta_checkpoint;
                if !auth.is_instance_space(&note.space_id) {
                    auth.taint().mark_external_read();
                }
                let space_id = note.space_id.clone();
                super::record_egress_in_scope(
                    auth,
                    egress,
                    overflowed,
                    Some(&space_id),
                    |scope| {
                        scope.space_metadata.remove(&space_id);
                        scope.skill_spaces.insert(space_id.clone());
                    },
                )?;
            } else {
                *egress.lock().expect("egress scope") = meta_checkpoint;
                if skill_foreign {
                    auth.taint().mark_external_read();
                }
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use notarium_core::{
        auth::{
            AuthenticatedCredential, ChatAudience, EngineAuthContext, InAppProviderScope,
            ProviderSpaceGrant, Space, SpaceGrant, SpaceKind, SpaceLifecycle, SpaceRole,
            VerifiedHuman,
        },
        classes::ClassifiedMetadata,
        ids::{
            AgentRunId, AuthSessionId, ContentDigest, GrantId, ModelProfileId, NoteId, PrincipalId,
            ProviderResourceId, RevisionId,
        },
        ports::BranchEgressScope,
    };
    use std::sync::{Mutex, atomic::AtomicBool};

    #[test]
    fn ability_instructions_preserve_internal_line_endings() {
        let instructions = "First\r\nSecond\rThird\nLast";
        for eol in ["", "\n", "\r\n", "\r"] {
            let body = format!("{eol}{instructions}{eol}");
            assert_eq!(ability_instructions(&body), instructions);
        }
        assert_eq!(ability_instructions("First\r\n\r\n"), "First\r\n");
    }

    #[test]
    fn budget_dropped_skill_delta_witnesses_foreign_instance_system_and_primary() {
        let primary = SpaceId::from_bytes([0x11; 16]);
        let foreign = SpaceId::from_bytes([0x22; 16]);
        let instance = SpaceId::from_bytes([0x33; 16]);
        let make_run = || {
            let mut grants = BTreeMap::new();
            for sp in [&primary, &foreign, &instance] {
                grants.insert(
                    sp.clone(),
                    SpaceGrant {
                        role: SpaceRole::Owner,
                        read_classes: BTreeSet::from([DocClass::UserDoc, DocClass::Skill]),
                        write_classes: BTreeSet::from([DocClass::UserDoc, DocClass::Skill]),
                        project_root: None,
                    },
                );
            }
            let human = EngineAuthContext::for_human(
                VerifiedHuman::attest(
                    PrincipalId::from_bytes([0x44; 16]),
                    GrantId::from_bytes([0x55; 16]),
                    grants.clone(),
                    true,
                )
                .with_instance_space(Some(instance.clone()))
                .with_credential(AuthenticatedCredential::Session(AuthSessionId::from_bytes(
                    [0x66; 16],
                ))),
            );
            let mut provider_spaces = BTreeMap::new();
            for sp in [&primary, &foreign, &instance] {
                provider_spaces.insert(
                    sp.clone(),
                    ProviderSpaceGrant {
                        read_classes: BTreeSet::from([DocClass::UserDoc, DocClass::Skill]),
                        project_root: None,
                    },
                );
            }
            human
                .for_agent_run(
                    AgentRunId::from_bytes([0x77; 16]),
                    primary.clone(),
                    ChatAudience::Personal,
                    grants,
                )
                .unwrap()
                .for_in_app_provider(
                    InAppProviderScope {
                        provider: ProviderResourceId::from_bytes([0x88; 16]),
                        model: ModelProfileId::from_bytes([0x99; 16]),
                        primary_space: primary.clone(),
                        primary_project: None,
                        primary_classes: BTreeSet::from([DocClass::UserDoc, DocClass::Skill]),
                    },
                    provider_spaces,
                )
                .unwrap()
        };

        let make_note_skill =
            |space_id: SpaceId, kind: SpaceKind, note_byte: u8, project: Option<FolderId>| {
                let note_id = NoteId::from_bytes([note_byte; 16]);
                let rev = RevisionId::from_bytes([note_byte; 16]);
                let note_ref = NoteRef {
                    space_id: space_id.clone(),
                    note_id: note_id.clone(),
                };
                let facts = notarium_core::auth::ResourceFacts {
                    space: Space {
                        id: space_id.clone(),
                        lifecycle: SpaceLifecycle::Active,
                        kind,
                    },
                    class: DocClass::Skill,
                    project: project.clone(),
                    ancestor_folders: Vec::new(),
                    space_ability: false,
                    folder_write_locked: false,
                    note: Some(note_id),
                };
                let meta = ClassifiedMetadata::from_canonical(
                    note_ref.clone(),
                    rev.clone(),
                    facts,
                    Lifecycle::Active,
                    ContentDigest::from_bytes([note_byte; 32]),
                )
                .unwrap();
                let scope = if kind == SpaceKind::Instance {
                    AbilityScope::Instance
                } else if let Some(folder_id) = project {
                    AbilityScope::Project(FolderRef {
                        space_id,
                        folder_id,
                    })
                } else {
                    AbilityScope::Space(space_id)
                };
                AbilitySummary {
                    reference: AbilityRef {
                        identity: AbilityIdentity::Note { note: note_ref },
                        scope,
                        revision: rev,
                    },
                    kind: AbilityKind::Skill,
                    name: format!("skill-{note_byte}"),
                    description: Some("desc".into()),
                    lifecycle: Lifecycle::Active,
                    healthy: true,
                    skill_links: Vec::new(),
                    metadata: Some(meta),
                }
            };

        // 1. Foreign non-Instance dropped skill on an untainted empty scope:
        //    must add `skill_spaces(foreign)`, drop per-note metadata witness, and set taint.
        let auth = make_run();
        let foreign_skill = make_note_skill(foreign.clone(), SpaceKind::Shared, 0xA1, None);
        let mut starting = BranchEgressScope::default();
        starting.record_note_metadata(foreign_skill.metadata.as_ref().unwrap());
        let egress = Mutex::new(starting);
        let overflowed = AtomicBool::new(false);
        let mut err_w = AbilityErrorWitnesses::default();
        let mut foreign_observed = false;
        assert!(!auth.taint().has_external_read());
        settle_budget_dropped_skill_egress(
            &auth,
            true,
            true,
            &egress,
            &overflowed,
            BranchEgressScope::default(),
            &mut err_w,
            &foreign_skill,
            true,
            &mut foreign_observed,
        )
        .unwrap();
        let after = egress.into_inner().unwrap();
        assert!(after.notes.is_empty());
        assert!(after.skill_spaces.contains(&foreign));
        assert!(err_w.skill_spaces.contains(&foreign));
        assert!(foreign_observed);
        assert!(auth.taint().has_external_read());

        // 2. Instance dropped skill: drops per-note metadata witness and emits
        //    `skill_spaces(instance)` with ZERO external taint.
        let auth = make_run();
        let inst_skill = make_note_skill(instance.clone(), SpaceKind::Instance, 0xA2, None);
        let mut starting = BranchEgressScope::default();
        starting.record_note_metadata(inst_skill.metadata.as_ref().unwrap());
        let egress = Mutex::new(starting);
        let overflowed = AtomicBool::new(false);
        let mut err_w = AbilityErrorWitnesses::default();
        let mut foreign_observed = false;
        settle_budget_dropped_skill_egress(
            &auth,
            true,
            true,
            &egress,
            &overflowed,
            BranchEgressScope::default(),
            &mut err_w,
            &inst_skill,
            false,
            &mut foreign_observed,
        )
        .unwrap();
        let after = egress.into_inner().unwrap();
        assert!(after.notes.is_empty());
        assert!(after.skill_spaces.contains(&instance));
        assert!(err_w.skill_spaces.contains(&instance));
        assert!(!auth.taint().has_external_read());

        // 3. Primary-Space dropped skill: retains exact `NoteEgressWitness`, zero taint.
        let auth = make_run();
        let prim_skill = make_note_skill(primary.clone(), SpaceKind::Personal, 0xA3, None);
        let mut starting = BranchEgressScope::default();
        starting.record_note_metadata(prim_skill.metadata.as_ref().unwrap());
        let expected_notes = starting.notes.clone();
        let egress = Mutex::new(starting);
        let overflowed = AtomicBool::new(false);
        let mut err_w = AbilityErrorWitnesses::default();
        let mut foreign_observed = false;
        settle_budget_dropped_skill_egress(
            &auth,
            true,
            true,
            &egress,
            &overflowed,
            BranchEgressScope::default(),
            &mut err_w,
            &prim_skill,
            false,
            &mut foreign_observed,
        )
        .unwrap();
        let after = egress.into_inner().unwrap();
        assert_eq!(after.notes, expected_notes);
        assert!(after.skill_spaces.is_empty());
        assert!(err_w.skill_spaces.is_empty());
        assert!(!auth.taint().has_external_read());

        // 4. System dropped skill: records `system_ability` in egress & error witnesses,
        //    preserves prior note witnesses, and adds zero external taint.
        let auth = make_run();
        let sys_skill = AbilitySummary {
            reference: AbilityRef {
                identity: AbilityIdentity::System {
                    name: "research-evidence".into(),
                },
                scope: AbilityScope::System,
                revision: RevisionId::from_bytes([0xA4; 16]),
            },
            kind: AbilityKind::Skill,
            name: "research-evidence".into(),
            description: Some("System skill".into()),
            lifecycle: Lifecycle::Active,
            healthy: true,
            skill_links: Vec::new(),
            metadata: None,
        };
        let mut starting = BranchEgressScope::default();
        starting.record_note_metadata(prim_skill.metadata.as_ref().unwrap());
        let expected_notes = starting.notes.clone();
        let egress = Mutex::new(starting.clone());
        let overflowed = AtomicBool::new(false);
        let mut err_w = AbilityErrorWitnesses::default();
        let mut foreign_observed = false;
        settle_budget_dropped_skill_egress(
            &auth,
            true,
            false,
            &egress,
            &overflowed,
            starting,
            &mut err_w,
            &sys_skill,
            false,
            &mut foreign_observed,
        )
        .unwrap();
        let after = egress.into_inner().unwrap();
        assert!(after.system_ability);
        assert!(err_w.system_ability);
        assert_eq!(after.notes, expected_notes);
        assert!(after.skill_spaces.is_empty());
        assert!(!foreign_observed);
        assert!(!auth.taint().has_external_read());

        // 5. Statically project-pinned foreign dropped skill: retains exact
        //    project-scoped `NoteEgressWitness` without emitting Space-wide
        //    `skill_spaces(foreign)`, passes `egress_allowed_under_scope` under
        //    `pinned_auth`, and still marks external-read taint.
        let pinned_folder = FolderRef {
            space_id: foreign.clone(),
            folder_id: FolderId::from_bytes([0xBB; 16]),
        };
        let pinned_skill = make_note_skill(
            foreign.clone(),
            SpaceKind::Shared,
            0xA5,
            Some(pinned_folder.folder_id.clone()),
        );
        let pinned_auth = make_run().restrict_to_project(&pinned_folder).unwrap();
        let mut starting = BranchEgressScope::default();
        starting.record_note_metadata(pinned_skill.metadata.as_ref().unwrap());
        let expected_notes = starting.notes.clone();
        let egress = Mutex::new(starting);
        let overflowed = AtomicBool::new(false);
        let mut err_w = AbilityErrorWitnesses::default();
        let mut foreign_observed = false;
        settle_budget_dropped_skill_egress(
            &pinned_auth,
            true,
            true,
            &egress,
            &overflowed,
            BranchEgressScope::default(),
            &mut err_w,
            &pinned_skill,
            true,
            &mut foreign_observed,
        )
        .unwrap();
        let after = egress.into_inner().unwrap();
        assert_eq!(after.notes, expected_notes);
        assert_eq!(
            after.notes.iter().next().unwrap().project,
            Some(pinned_folder.folder_id.clone())
        );
        assert!(after.skill_spaces.is_empty());
        assert!(err_w.skill_spaces.is_empty());
        assert!(foreign_observed);
        assert!(pinned_auth.taint().has_external_read());
        let pinned_space_ctx = SpaceContext::new(
            pinned_auth.clone(),
            HistoryScope {
                space_id: foreign.clone(),
                incarnation: notarium_core::ids::HistoryIncarnation::from_bytes([0xCC; 16]),
            },
            CallBudget {
                request: RequestId::from_bytes([0xDD; 16]),
                cancellation: notarium_core::ports::Cancellation::default(),
                remaining: std::time::Duration::from_secs(30),
            },
        )
        .unwrap();
        assert!(
            crate::mcp::egress_allowed_under_scope(&pinned_space_ctx, &after),
            "project-pinned dropped skill witness must pass egress_allowed_under_scope: {after:?}"
        );

        // 6. Dynamically project-pinned (`space_wide_skill == false` on a
        //    Space-wide grant) foreign dropped skill: retains exact `NoteEgressWitness`
        //    without emitting `skill_spaces(foreign)`.
        let dyn_auth = make_run();
        let mut starting = BranchEgressScope::default();
        starting.record_note_metadata(foreign_skill.metadata.as_ref().unwrap());
        let expected_notes = starting.notes.clone();
        let egress = Mutex::new(starting);
        let overflowed = AtomicBool::new(false);
        let mut err_w = AbilityErrorWitnesses::default();
        let mut foreign_observed = false;
        settle_budget_dropped_skill_egress(
            &dyn_auth,
            true,
            false,
            &egress,
            &overflowed,
            BranchEgressScope::default(),
            &mut err_w,
            &foreign_skill,
            true,
            &mut foreign_observed,
        )
        .unwrap();
        let after = egress.into_inner().unwrap();
        assert_eq!(after.notes, expected_notes);
        assert!(after.skill_spaces.is_empty());
        assert!(err_w.skill_spaces.is_empty());
        assert!(foreign_observed);
        assert!(dyn_auth.taint().has_external_read());
    }
}
