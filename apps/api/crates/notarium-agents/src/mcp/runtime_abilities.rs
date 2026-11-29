//! Resolve runtime abilities (`.abilities/*.md` notes and system built-ins)
//! while preserving canonical provenance and egress fences through dispatch.
use std::collections::{BTreeMap, BTreeSet};

use notarium_core::{
    DomainError,
    auth::{PrincipalKind, SpaceLifecycle},
    classes::{AbilityKind, ClassEgressFence, DocClass, ProviderAudience, ProviderMessage},
    error::{PortError, ValidationReason},
    ids::{EpisodeId, FolderId, SpaceId},
    model::{FolderRef, Lifecycle, NoteRef},
    ports::{
        AbilityIdentity, AbilityRef, AbilityScope, AbilitySkillLink, AccountContext, CallBudget,
        EpisodeDiagnostic, GetNote, MAX_ATTACHED_SKILLS, MAX_PROVIDER_SECONDARY_PROJECTS,
        PreferenceModelKind, ProviderSelection, SelectProvider, SpaceContext,
        catalog::AbilitySummary,
    },
    receipt::CausalBasis,
};
use tokio::time::Instant;

use crate::abilities::{list_system_abilities, read_system_ability};

use super::{ToolRegistry, corpus, invalid};

#[derive(Default)]
pub struct RuntimeAbilities {
    pub parts: Vec<ProviderMessage>,
    pub secondary_projects: Vec<FolderRef>,
}

/// Resolves the episode's active role and its visible, unmuted attached skills.
pub async fn interactive(
    registry: &ToolRegistry,
    primary: &SpaceContext,
    selection: &ProviderSelection,
    episode: &EpisodeId,
) -> Result<RuntimeAbilities, PortError> {
    if !matches!(primary.auth().kind(), PrincipalKind::AgentRun(_))
        || primary.auth().pinned_write_space() != Some(&primary.scope().space_id)
    {
        return Err(DomainError::AccessDenied.into());
    }
    let reader = Reader::new(registry, primary, selection)?;
    let current = registry
        .control
        .get_episode(reader.account(), episode.clone())
        .await?;
    if &current.id != episode || &current.owner != primary.auth().principal() {
        return Err(invalid(ValidationReason::SourceMismatch));
    }
    if current
        .diagnostics
        .contains(&EpisodeDiagnostic::RoleUnavailable)
        || current
            .diagnostics
            .contains(&EpisodeDiagnostic::ProjectUnavailable)
    {
        return Err(DomainError::ResourceNotFound.into());
    }
    let Some(reference) = current.active_role else {
        return Ok(RuntimeAbilities::default());
    };
    let mutes = registry
        .control
        .list_ability_mutes(reader.account())
        .await?;
    if mutes.contains(&reference.identity) {
        return Err(DomainError::ResourceNotFound.into());
    }
    let role = registry
        .catalog
        .ability_summary(reader.account(), reference.identity.clone())
        .await?;
    validate_summary(&role, AbilityKind::Role)?;
    let hint = current.project_hint.as_ref().or(selection.project.as_ref());
    let is_shared = matches!(selection.policy.audience, ProviderAudience::Shared { .. });
    if !role_scope_matches_interactive(
        &role.reference.scope,
        &primary.scope().space_id,
        is_shared,
        hint,
    ) {
        return Err(DomainError::ResourceNotFound.into());
    }
    let skills = reader.resolve_role_skills(&role, &mutes, hint).await?;
    reader.load(role, skills, hint, true).await
}

/// Validates that a role can be loaded and admitted for `selection` before
/// durably binding it onto a chat episode. Uses detached preflight taint so a
/// rejected role never taints the active run or poisons subsequent turns.
pub(super) async fn preflight_role(
    registry: &ToolRegistry,
    primary: &SpaceContext,
    selection: &ProviderSelection,
    role: &AbilitySummary,
    hint: Option<&FolderRef>,
) -> Result<(), PortError> {
    validate_summary(role, AbilityKind::Role)?;
    let preflight_primary = primary.with_preflight_taint();
    let reader = Reader::new(registry, &preflight_primary, selection)?;
    let _ = reader.load(role.clone(), Vec::new(), hint, false).await?;
    if matches!(selection.policy.audience, ProviderAudience::Shared { .. })
        && preflight_primary.auth().taint().is_tainted()
    {
        return Err(DomainError::CrossSpaceTainted.into());
    }
    Ok(())
}

/// Loads a scheduled Keeper run's exact approved role and attached skills.
/// Fails with `RoleModifiedReconsent` on any tip or scope drift.
pub async fn keeper(
    registry: &ToolRegistry,
    primary: &SpaceContext,
    selection: &ProviderSelection,
    role: &AbilityRef,
    skills: &[AbilityRef],
) -> Result<RuntimeAbilities, PortError> {
    if !matches!(primary.auth().kind(), PrincipalKind::Keeper(_))
        || primary.auth().taint().is_tainted()
        || primary.auth().pinned_write_space() != Some(&primary.scope().space_id)
    {
        return Err(DomainError::AccessDenied.into());
    }
    let project_root = primary
        .auth()
        .spaces()
        .get(&primary.scope().space_id)
        .and_then(|grant| grant.project_root.as_ref());
    if selection.project.as_ref().map(|project| &project.folder_id) != project_root {
        return Err(invalid(ValidationReason::ScopeMismatch));
    }
    let reader = Reader::new(registry, primary, selection)?;
    validate_ref_list(skills)?;
    let role_summary = reader.approved(role, AbilityKind::Role).await?;
    let mut skill_summaries = Vec::with_capacity(skills.len());
    for approved in skills {
        let summary = reader.approved(approved, AbilityKind::Skill).await?;
        if !role_summary
            .reference
            .scope
            .can_attach(&summary.reference.scope)
        {
            return Err(invalid(ValidationReason::SourceMismatch));
        }
        skill_summaries.push(summary);
    }
    if !links_match_approved(&role_summary, &skill_summaries) {
        return Err(invalid(ValidationReason::SourceMismatch));
    }
    reader
        .load(
            role_summary,
            skill_summaries,
            selection.project.as_ref(),
            false,
        )
        .await
}

pub(super) fn validate_summary(
    summary: &AbilitySummary,
    kind: AbilityKind,
) -> Result<(), PortError> {
    if summary.kind != kind
        || matches!(summary.reference.identity, AbilityIdentity::System { .. })
            != (summary.reference.scope == AbilityScope::System)
        || (kind == AbilityKind::Skill && !summary.skill_links.is_empty())
        || summary.skill_links.len() > MAX_ATTACHED_SKILLS
    {
        return Err(invalid(ValidationReason::SourceMismatch));
    }
    if summary.lifecycle != Lifecycle::Active || !summary.healthy {
        return Err(DomainError::ResourceNotFound.into());
    }
    Ok(())
}

fn validate_ref_list(skills: &[AbilityRef]) -> Result<(), PortError> {
    if skills.len() > MAX_ATTACHED_SKILLS {
        return Err(invalid(ValidationReason::InvalidLimit));
    }
    let mut seen = BTreeSet::new();
    for skill in skills {
        if !seen.insert(&skill.identity) {
            return Err(invalid(ValidationReason::InvalidLimit));
        }
    }
    Ok(())
}

fn role_scope_matches_interactive(
    scope: &AbilityScope,
    primary_space: &SpaceId,
    is_shared: bool,
    project: Option<&FolderRef>,
) -> bool {
    match scope {
        AbilityScope::System | AbilityScope::Instance => true,
        AbilityScope::Space(space) => !is_shared || space == primary_space,
        AbilityScope::Project(folder) => {
            (!is_shared || &folder.space_id == primary_space) && project == Some(folder)
        }
    }
}

fn links_match_approved(role: &AbilitySummary, skills: &[AbilitySummary]) -> bool {
    if role.skill_links.is_empty() {
        return skills.is_empty();
    }
    let mut matched = vec![false; skills.len()];
    for link in &role.skill_links {
        match link {
            AbilitySkillLink::Slug(_) => {
                let matching: Vec<(usize, &AbilitySummary)> = skills
                    .iter()
                    .enumerate()
                    .filter(|(_, skill)| link_matches_summary(link, &role.reference.scope, skill))
                    .collect();
                let Some(best_prec) = matching
                    .iter()
                    .map(|(_, skill)| skill.reference.scope.precedence())
                    .min()
                else {
                    return false;
                };
                let winners: Vec<usize> = matching
                    .into_iter()
                    .filter(|(_, skill)| skill.reference.scope.precedence() == best_prec)
                    .map(|(idx, _)| idx)
                    .collect();
                if winners.len() != 1 {
                    return false;
                }
                matched[winners[0]] = true;
            }
            AbilitySkillLink::Note { .. } | AbilitySkillLink::System(_) => {
                let mut found = false;
                for (idx, skill) in skills.iter().enumerate() {
                    if link_matches_summary(link, &role.reference.scope, skill) {
                        matched[idx] = true;
                        found = true;
                    }
                }
                if !found {
                    return false;
                }
            }
        }
    }
    matched.into_iter().all(|v| v)
}

fn link_matches_summary(
    link: &AbilitySkillLink,
    role_scope: &AbilityScope,
    skill: &AbilitySummary,
) -> bool {
    if !role_scope.can_attach(&skill.reference.scope) {
        return false;
    }
    match link {
        AbilitySkillLink::System(name) => {
            matches!(&skill.reference.identity, AbilityIdentity::System { name: n } if n == name)
        }
        AbilitySkillLink::Note { space_id, note_id } => matches!(
            &skill.reference.identity,
            AbilityIdentity::Note { note }
                if &note.note_id == note_id
                    && space_id.as_ref().is_none_or(|space| space == &note.space_id)
        ),
        AbilitySkillLink::Slug(slug) => skill.name == *slug,
    }
}

struct Reader<'a> {
    registry: &'a ToolRegistry,
    primary: &'a SpaceContext,
    selection: &'a ProviderSelection,
    deadline: Instant,
}

impl<'a> Reader<'a> {
    fn new(
        registry: &'a ToolRegistry,
        primary: &'a SpaceContext,
        selection: &'a ProviderSelection,
    ) -> Result<Self, PortError> {
        check_selection(primary, selection, selection, selection.project.as_ref())?;
        Ok(Self {
            registry,
            primary,
            selection,
            deadline: super::deadline_from(primary.budget.remaining),
        })
    }

    fn budget(&self) -> CallBudget {
        CallBudget {
            remaining: self.deadline.saturating_duration_since(Instant::now()),
            ..self.primary.budget.clone()
        }
    }

    fn account(&self) -> AccountContext {
        AccountContext::new(self.primary.auth().clone(), self.budget())
    }

    async fn source(&self, space: &SpaceId) -> Result<SpaceContext, PortError> {
        if space == &self.primary.scope().space_id {
            let mut current = self.primary.clone();
            current.budget = self.budget();
            return Ok(current);
        }
        if !self.primary.auth().spaces().contains_key(space) {
            return Err(DomainError::ResourceNotFound.into());
        }
        let live = self
            .registry
            .catalog
            .space(self.budget(), space.clone())
            .await?;
        if &live.space.id != space || &live.history.space_id != space {
            return Err(invalid(ValidationReason::ScopeMismatch));
        }
        if live.space.lifecycle != SpaceLifecycle::Active {
            return Err(DomainError::ResourceNotFound.into());
        }
        Ok(SpaceContext::new(
            self.primary.auth().clone(),
            live.history,
            self.budget(),
        )?)
    }

    async fn approved(
        &self,
        reference: &AbilityRef,
        kind: AbilityKind,
    ) -> Result<AbilitySummary, PortError> {
        let is_approved = match &reference.identity {
            AbilityIdentity::System { name } => self
                .primary
                .auth()
                .readonly_system_abilities()
                .contains(name),
            AbilityIdentity::Note { note } => {
                self.primary.auth().readonly_abilities().contains(note)
            }
        };
        if !is_approved {
            return Err(DomainError::ResourceNotFound.into());
        }
        let current = self
            .registry
            .catalog
            .ability_summary(self.account(), reference.identity.clone())
            .await?;
        if current.reference.identity != reference.identity {
            return Err(invalid(ValidationReason::SourceMismatch));
        }
        if current.reference.revision != reference.revision
            || current.reference.scope != reference.scope
        {
            return Err(DomainError::RoleModifiedReconsent {
                approved: reference.revision.clone(),
                current: current.reference.revision,
            }
            .into());
        }
        validate_summary(&current, kind)?;
        match &reference.scope {
            AbilityScope::System | AbilityScope::Instance => {}
            AbilityScope::Space(space) if space == &self.primary.scope().space_id => {}
            AbilityScope::Project(project)
                if project.space_id == self.primary.scope().space_id
                    && self.selection.project.as_ref() == Some(project) => {}
            _ => return Err(DomainError::ResourceNotFound.into()),
        }
        Ok(current)
    }

    async fn resolve_role_skills(
        &self,
        role: &AbilitySummary,
        mutes: &BTreeSet<AbilityIdentity>,
        hint: Option<&FolderRef>,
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
                    let identity = AbilityIdentity::System { name: name.clone() };
                    if mutes.contains(&identity) {
                        continue;
                    }
                    match self
                        .registry
                        .catalog
                        .ability_summary(self.account(), identity)
                        .await
                    {
                        Ok(summary) => Some(summary),
                        Err(err) if corpus::hidden(&err) => None,
                        Err(err) => return Err(err),
                    }
                }
                AbilitySkillLink::Note { space_id, note_id } => {
                    self.resolve_note_link(space_id.as_ref(), note_id, &role.reference.scope, mutes)
                        .await?
                }
                AbilitySkillLink::Slug(slug) => {
                    let pool = match &slug_pool {
                        Some(pool) => pool,
                        None => {
                            let loaded = self
                                .load_visible_skills(&role.reference.scope, mutes, hint)
                                .await?;
                            slug_pool.insert(loaded)
                        }
                    };
                    let matching: Vec<AbilitySummary> = pool
                        .iter()
                        .filter(|cand| cand.name == *slug)
                        .cloned()
                        .collect();
                    super::ability_tools::unique_best_precedence(matching)?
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

    async fn resolve_note_link(
        &self,
        space_id: Option<&SpaceId>,
        note_id: &notarium_core::ids::NoteId,
        role_scope: &AbilityScope,
        mutes: &BTreeSet<AbilityIdentity>,
    ) -> Result<Option<AbilitySummary>, PortError> {
        let mut spaces = Vec::new();
        if let Some(space) = space_id {
            spaces.push(space.clone());
        } else {
            match role_scope {
                AbilityScope::Project(project) => spaces.push(project.space_id.clone()),
                AbilityScope::Space(space) => spaces.push(space.clone()),
                AbilityScope::Instance | AbilityScope::System => {}
            }
            if let Some(instance) = self.primary.auth().instance_space()
                && !spaces.contains(instance)
            {
                spaces.push(instance.clone());
            }
        }
        for space in spaces {
            let identity = AbilityIdentity::Note {
                note: NoteRef {
                    space_id: space,
                    note_id: note_id.clone(),
                },
            };
            if mutes.contains(&identity) {
                return Ok(None);
            }
            match self
                .registry
                .catalog
                .ability_summary(self.account(), identity)
                .await
            {
                Ok(summary) => return Ok(Some(summary)),
                Err(err) if corpus::hidden(&err) => continue,
                Err(err) => return Err(err),
            }
        }
        Ok(None)
    }

    async fn load_visible_skills(
        &self,
        role_scope: &AbilityScope,
        mutes: &BTreeSet<AbilityIdentity>,
        hint: Option<&FolderRef>,
    ) -> Result<Vec<AbilitySummary>, PortError> {
        let mut out = Vec::new();
        for sys in list_system_abilities(&self.account()) {
            if sys.kind == AbilityKind::Skill
                && role_scope.can_attach(&sys.reference.scope)
                && !mutes.contains(&sys.reference.identity)
            {
                out.push(sys);
            }
        }
        if let Some(instance) = self.primary.auth().instance_space()
            && role_scope.can_attach(&AbilityScope::Instance)
        {
            match self.source(instance).await {
                Ok(ctx) => match self.registry.catalog.list_space_abilities(ctx, None).await {
                    Ok(items) => out.extend(items.into_iter().filter(|item| {
                        item.kind == AbilityKind::Skill
                            && item.healthy
                            && item.lifecycle == Lifecycle::Active
                            && !mutes.contains(&item.reference.identity)
                    })),
                    Err(err) if corpus::hidden(&err) => {}
                    Err(err) => return Err(err),
                },
                Err(err) if corpus::hidden(&err) => {}
                Err(err) => return Err(err),
            }
        }
        let space_and_project = match role_scope {
            AbilityScope::Project(project) => {
                Some((project.space_id.clone(), Some(project.folder_id.clone())))
            }
            AbilityScope::Space(space) => Some((
                space.clone(),
                hint.filter(|p| &p.space_id == space)
                    .map(|p| p.folder_id.clone()),
            )),
            AbilityScope::Instance | AbilityScope::System => None,
        };
        if let Some((space, project)) = space_and_project {
            match self.source(&space).await {
                Ok(ctx) => match self
                    .registry
                    .catalog
                    .list_space_abilities(ctx, project)
                    .await
                {
                    Ok(items) => out.extend(items.into_iter().filter(|item| {
                        item.kind == AbilityKind::Skill
                            && item.healthy
                            && item.lifecycle == Lifecycle::Active
                            && role_scope.can_attach(&item.reference.scope)
                            && !mutes.contains(&item.reference.identity)
                    })),
                    Err(err) if corpus::hidden(&err) => {}
                    Err(err) => return Err(err),
                },
                Err(err) if corpus::hidden(&err) => {}
                Err(err) => return Err(err),
            }
        }
        Ok(out)
    }

    async fn load(
        &self,
        role: AbilitySummary,
        skills: Vec<AbilitySummary>,
        hint: Option<&FolderRef>,
        omit_hidden_skills: bool,
    ) -> Result<RuntimeAbilities, PortError> {
        let mut result = RuntimeAbilities::default();
        let mut secondary = BTreeMap::<(SpaceId, Option<FolderId>), ProviderSelection>::new();
        for (index, summary) in std::iter::once(role).chain(skills).enumerate() {
            let omit_hidden = omit_hidden_skills && index > 0;
            let loaded = self
                .load_one(
                    &summary,
                    hint,
                    &mut secondary,
                    &mut result.secondary_projects,
                    omit_hidden,
                )
                .await;
            match loaded {
                Ok(Some(part)) => result.parts.push(part),
                Ok(None) => (),
                Err(error) if omit_hidden && corpus::hidden(&error) => (),
                Err(error) => return Err(error),
            }
        }
        Ok(result)
    }

    async fn load_one(
        &self,
        summary: &AbilitySummary,
        hint: Option<&FolderRef>,
        secondary: &mut BTreeMap<(SpaceId, Option<FolderId>), ProviderSelection>,
        secondary_projects: &mut Vec<FolderRef>,
        omit_hidden: bool,
    ) -> Result<Option<ProviderMessage>, PortError> {
        let note_ref = match &summary.reference.identity {
            AbilityIdentity::System { .. } => {
                let builtin = read_system_ability(&self.account(), &summary.reference)?;
                let fenced = ClassEgressFence::system_ability(builtin, &self.selection.policy)?;
                return Ok(Some(ProviderMessage::SystemAbility(fenced)));
            }
            AbilityIdentity::Note { note } => note,
        };
        let is_instance = self.primary.auth().is_instance_space(&note_ref.space_id);
        let is_primary = note_ref.space_id == self.primary.scope().space_id;
        let mut source = self.source(&note_ref.space_id).await?;
        let project = match &summary.reference.scope {
            AbilityScope::Project(project) if project.space_id == note_ref.space_id => {
                Some(project)
            }
            AbilityScope::Space(space) if space == &note_ref.space_id => {
                hint.filter(|p| &p.space_id == space)
            }
            AbilityScope::Instance if is_instance => None,
            _ => return Err(invalid(ValidationReason::SourceMismatch)),
        };
        if !is_primary
            && !is_instance
            && matches!(
                self.selection.policy.audience,
                ProviderAudience::Shared { .. }
            )
        {
            if omit_hidden {
                return Ok(None);
            }
            return Err(DomainError::CrossSpaceTainted.into());
        }
        let (pending_key, selection) = if is_primary || is_instance {
            (None, self.selection.clone())
        } else {
            let key = (
                note_ref.space_id.clone(),
                project.map(|project| project.folder_id.clone()),
            );
            if let Some(existing) = secondary.get(&key) {
                (None, existing.clone())
            } else {
                let probe_source = if omit_hidden {
                    source.with_preflight_taint()
                } else {
                    source.clone()
                };
                let chosen = self
                    .registry
                    .control
                    .select_provider(
                        probe_source,
                        SelectProvider {
                            kind: PreferenceModelKind::Completion,
                            resource: Some(self.selection.provider.clone()),
                            model: Some(self.selection.model.clone()),
                            project: project.cloned(),
                        },
                    )
                    .await?;
                check_selection(&source, self.selection, &chosen, project)?;
                if chosen.project.is_some()
                    && secondary_projects.len() >= MAX_PROVIDER_SECONDARY_PROJECTS
                {
                    if omit_hidden {
                        return Ok(None);
                    }
                    return Err(invalid(ValidationReason::InvalidLimit));
                }
                (Some(key), chosen)
            }
        };
        if let Some(limit_project) = &selection.project_only
            && !summary.reference.scope.in_project(limit_project)
        {
            return Err(DomainError::AccessDenied.into());
        }
        source.budget = self.budget();
        let snapshot = self
            .registry
            .engine
            .get_note(
                source.with_preflight_taint(),
                GetNote {
                    note: note_ref.note_id.clone(),
                    revision: Some(summary.reference.revision.clone()),
                    causal: CausalBasis::Await(Default::default()),
                },
            )
            .await?;
        if snapshot.document.reference() != note_ref
            || snapshot.document.revision() != &summary.reference.revision
            || snapshot.document.class() != DocClass::Skill
            || snapshot.document.lifecycle() != Lifecycle::Active
        {
            return Err(DomainError::ResourceNotFound.into());
        }
        if selection
            .project_only
            .as_ref()
            .is_some_and(|project| !snapshot.document.in_project(project))
        {
            return Err(DomainError::AccessDenied.into());
        }
        if omit_hidden {
            let _ = ClassEgressFence::provider(
                snapshot.document.clone(),
                &source.auth().with_preflight_taint(),
                &selection.policy,
            )?;
        }
        let admitted =
            ClassEgressFence::provider(snapshot.document, source.auth(), &selection.policy)?;
        if let Some(key) = pending_key {
            if let Some(project) = &selection.project {
                secondary_projects.push(project.clone());
            }
            secondary.insert(key, selection);
        }
        Ok(Some(ProviderMessage::Document(admitted)))
    }
}

fn check_selection(
    scope: &SpaceContext,
    primary: &ProviderSelection,
    selected: &ProviderSelection,
    project: Option<&FolderRef>,
) -> Result<(), PortError> {
    if selected.provider != primary.provider
        || selected.policy.provider != primary.provider
        || selected.model != primary.model
        || selected.project.as_ref() != project
        || project.is_some_and(|project| project.space_id != scope.scope().space_id)
        || selected
            .project_only
            .as_ref()
            .is_some_and(|limit| Some(limit) != project)
    {
        return Err(invalid(ValidationReason::SourceMismatch));
    }
    Ok(())
}
