//! Resolve runtime abilities (scoped Markdown notes and system built-ins)
//! while preserving canonical provenance and egress fences through dispatch.
use std::collections::{BTreeMap, BTreeSet};

use notarium_control::service::provider::MAX_COMPLETION_WIRE_BYTES;
use notarium_core::{
    DomainError,
    auth::{PrincipalKind, SpaceLifecycle},
    classes::{AbilityKind, ClassEgressFence, ProviderAudience, ProviderMessage},
    error::{PortError, ValidationReason},
    ids::{EpisodeId, SpaceId},
    model::{FolderRef, Lifecycle},
    ports::{
        AbilityIdentity, AbilityRef, AbilityScope, AccountContext, CallBudget, EpisodeDiagnostic,
        GetNote, MAX_ATTACHED_SKILLS, PreferenceModelKind, ProviderSelection, SelectProvider,
        SpaceContext, catalog::AbilitySummary,
    },
    receipt::CausalBasis,
};
use tokio::time::Instant;

use crate::abilities::read_system_ability;

use super::{ToolRegistry, corpus, invalid};

#[derive(Default)]
pub struct RuntimeAbilities {
    pub parts: Vec<ProviderMessage>,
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
    let confined_primary = confine_interactive_primary(primary, selection)?;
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
        .ability_mute_filter(reader.account())
        .await?;
    if mutes.is_muted(&reference) {
        return Err(DomainError::ResourceNotFound.into());
    }
    let role = registry
        .catalog
        .ability_summary(reader.account(), reference.identity.clone())
        .await?;
    validate_summary(&role, AbilityKind::Role)?;
    if role.reference != reference {
        return Err(DomainError::ResourceNotFound.into());
    }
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
    if let Some(limit) = &selection.project_only
        && !role.reference.scope.in_project(limit)
    {
        return Err(DomainError::AccessDenied.into());
    }
    let mut secondary = BTreeMap::new();
    let skills =
        Box::pin(reader.resolve_role_skills(&confined_primary, &role, &mutes, &mut secondary))
            .await?;
    Box::pin(reader.load(role, skills, true, &mut secondary)).await
}

/// Validates that a role can be loaded and admitted for `selection` before
/// durably binding it onto a chat episode. Uses detached preflight taint so a
/// rejected role never taints the active run or poisons subsequent turns.
pub(super) async fn preflight_role(
    registry: &ToolRegistry,
    primary: &SpaceContext,
    selection: &ProviderSelection,
    role: &AbilitySummary,
) -> Result<(), PortError> {
    validate_summary(role, AbilityKind::Role)?;
    let preflight_primary = primary.with_preflight_taint();
    let confined_primary = confine_interactive_primary(&preflight_primary, selection)?;
    let reader = Reader::new(registry, &preflight_primary, selection)?;
    let mutes = registry
        .control
        .ability_mute_filter(reader.account())
        .await?;
    if mutes.is_muted(&role.reference) {
        return Err(DomainError::ResourceNotFound.into());
    }
    if let Some(limit) = &selection.project_only
        && !role.reference.scope.in_project(limit)
    {
        return Err(DomainError::AccessDenied.into());
    }
    let mut secondary = BTreeMap::new();
    let skills =
        Box::pin(reader.resolve_role_skills(&confined_primary, role, &mutes, &mut secondary))
            .await?;
    let _ = Box::pin(reader.load(role.clone(), skills, true, &mut secondary)).await?;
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
    let mutes = registry
        .control
        .ability_mute_filter(reader.account())
        .await?;
    if mutes.is_muted(role) || skills.iter().any(|skill| mutes.is_muted(skill)) {
        return Err(DomainError::ResourceNotFound.into());
    }
    let (role_summary, skill_summaries) = reader.approved_batch(role, skills).await?;
    for summary in &skill_summaries {
        if !role_summary
            .reference
            .scope
            .can_attach(&summary.reference.scope)
        {
            return Err(invalid(ValidationReason::SourceMismatch));
        }
    }
    let skill_refs: Vec<&AbilitySummary> = skill_summaries.iter().collect();
    if !notarium_core::ports::attached_skills_match_links(
        &role_summary,
        &skill_refs,
        primary.auth().instance_space(),
    ) {
        return Err(invalid(ValidationReason::SourceMismatch));
    }
    let mut secondary = BTreeMap::new();
    reader
        .load(role_summary, skill_summaries, false, &mut secondary)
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
        AbilityScope::Space(space) => {
            (!is_shared || space == primary_space)
                && project.is_none_or(|folder| &folder.space_id == space)
        }
        AbilityScope::Project(folder) => {
            (!is_shared || &folder.space_id == primary_space) && project == Some(folder)
        }
    }
}

pub(super) fn confine_interactive_primary(
    primary: &SpaceContext,
    selection: &ProviderSelection,
) -> Result<SpaceContext, PortError> {
    let mut confined = primary.clone();
    let allowed: BTreeSet<notarium_core::classes::DocClass> = selection
        .policy
        .allowed_classes
        .iter()
        .copied()
        .filter(|class| *class != notarium_core::classes::DocClass::EncryptedNote)
        .collect();
    if allowed.is_empty() {
        return Err(DomainError::ResourceNotFound.into());
    }
    confined = confined.restrict_read_classes(&allowed)?;
    if !allowed.contains(&notarium_core::classes::DocClass::Skill)
        && let Some(inst) = confined.auth().instance_space().cloned()
        && confined.auth().spaces().contains_key(&inst)
    {
        let auth = confined
            .auth()
            .restrict_read_classes(&inst, &BTreeSet::new())?;
        confined = SpaceContext::new(auth, confined.scope().clone(), confined.budget.clone())?;
    }
    if let Some(limit) = &selection.project_only {
        confined = confined.restrict_to_project(limit)?;
    }
    Ok(confined)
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

    fn is_identity_approved(&self, identity: &AbilityIdentity) -> bool {
        match identity {
            AbilityIdentity::System { name } => self
                .primary
                .auth()
                .readonly_system_abilities()
                .contains(name),
            AbilityIdentity::Note { note } => {
                self.primary.auth().readonly_abilities().contains(note)
            }
        }
    }

    fn validate_approved(
        &self,
        reference: &AbilityRef,
        kind: AbilityKind,
        current: AbilitySummary,
    ) -> Result<AbilitySummary, PortError> {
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

    async fn approved_batch(
        &self,
        role: &AbilityRef,
        skills: &[AbilityRef],
    ) -> Result<(AbilitySummary, Vec<AbilitySummary>), PortError> {
        if !self.is_identity_approved(&role.identity)
            || skills
                .iter()
                .any(|skill| !self.is_identity_approved(&skill.identity))
        {
            return Err(DomainError::ResourceNotFound.into());
        }
        let mut identities = Vec::with_capacity(1 + skills.len());
        identities.push(role.identity.clone());
        identities.extend(skills.iter().map(|skill| skill.identity.clone()));
        let summaries = self
            .registry
            .catalog
            .ability_summaries(self.account(), identities)
            .await?;
        if summaries.len() != 1 + skills.len() {
            return Err(invalid(ValidationReason::SourceMismatch));
        }
        let mut iter = summaries.into_iter();
        let raw_role = iter
            .next()
            .ok_or_else(|| invalid(ValidationReason::SourceMismatch))?;
        let role_summary = self.validate_approved(role, AbilityKind::Role, raw_role)?;
        let mut skill_summaries = Vec::with_capacity(skills.len());
        for (approved, raw_skill) in skills.iter().zip(iter) {
            skill_summaries.push(self.validate_approved(
                approved,
                AbilityKind::Skill,
                raw_skill,
            )?);
        }
        Ok((role_summary, skill_summaries))
    }

    async fn resolve_secondary_selection(
        &self,
        secondary: &mut BTreeMap<SpaceId, (notarium_core::model::HistoryScope, ProviderSelection)>,
        space_id: &SpaceId,
        omit_hidden: bool,
    ) -> Result<Option<(SpaceContext, ProviderSelection)>, PortError> {
        if matches!(
            self.selection.policy.audience,
            ProviderAudience::Shared { .. }
        ) {
            if omit_hidden {
                return Ok(None);
            }
            return Err(DomainError::CrossSpaceTainted.into());
        }
        if let Some((history, existing)) = secondary.get(space_id) {
            let source =
                SpaceContext::new(self.primary.auth().clone(), history.clone(), self.budget())?;
            return Ok(Some((source, existing.clone())));
        }
        let source = self.source(space_id).await?;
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
                    project: None,
                },
            )
            .await?;
        if chosen.project_only.is_some() {
            if omit_hidden {
                return Ok(None);
            }
            return Err(DomainError::ResourceNotFound.into());
        }
        check_selection(&source, self.selection, &chosen, None)?;
        secondary.insert(space_id.clone(), (source.scope().clone(), chosen.clone()));
        Ok(Some((source, chosen)))
    }

    async fn resolve_role_skills(
        &self,
        confined_primary: &SpaceContext,
        role: &AbilitySummary,
        mutes: &notarium_core::ports::AbilityMuteFilter,
        secondary: &mut BTreeMap<SpaceId, (notarium_core::model::HistoryScope, ProviderSelection)>,
    ) -> Result<Vec<AbilitySummary>, PortError> {
        let mut confined_primary = confined_primary.clone();
        let primary_allows_skill = self
            .selection
            .policy
            .allowed_classes
            .contains(&notarium_core::classes::DocClass::Skill);
        let role_space = match &role.reference.scope {
            AbilityScope::Space(space) => Some(space),
            AbilityScope::Project(project) => Some(&project.space_id),
            AbilityScope::System | AbilityScope::Instance => None,
        };
        if let Some(space_id) = role_space
            && space_id != &self.primary.scope().space_id
            && !self.primary.auth().is_instance_space(space_id)
        {
            let (_, chosen) = self
                .resolve_secondary_selection(secondary, space_id, false)
                .await?
                .ok_or(DomainError::ResourceNotFound)?;
            let allowed: BTreeSet<notarium_core::classes::DocClass> = chosen
                .policy
                .allowed_classes
                .iter()
                .copied()
                .filter(|class| *class != notarium_core::classes::DocClass::EncryptedNote)
                .collect();
            if !allowed.contains(&notarium_core::classes::DocClass::Skill) {
                return Err(DomainError::AccessDenied.into());
            }
            let auth = confined_primary
                .auth()
                .restrict_read_classes(space_id, &allowed)?;
            confined_primary = SpaceContext::new(
                auth,
                confined_primary.scope().clone(),
                confined_primary.budget.clone(),
            )?;
        } else if !primary_allows_skill {
            return Err(DomainError::AccessDenied.into());
        }
        let instance_space = primary_allows_skill
            .then(|| confined_primary.auth().instance_space())
            .flatten();
        let allow_system =
            primary_allows_skill && confined_primary.auth().can_view_any_system_ability();
        super::ability_tools::resolve_attached_skills_with(
            self.registry.catalog.as_ref(),
            || AccountContext::new(confined_primary.auth().clone(), self.budget()),
            instance_space,
            allow_system,
            |space_id| {
                let space_id = space_id.clone();
                let confined_primary = confined_primary.clone();
                async move {
                    if space_id == confined_primary.scope().space_id {
                        let mut current = confined_primary;
                        current.budget = self.budget();
                        Ok(current)
                    } else if !confined_primary.auth().spaces().contains_key(&space_id) {
                        Err(DomainError::ResourceNotFound.into())
                    } else {
                        let source = self.source(&space_id).await?;
                        Ok(SpaceContext::new(
                            confined_primary.auth().clone(),
                            source.scope().clone(),
                            source.budget,
                        )?)
                    }
                }
            },
            role,
            mutes,
        )
        .await
    }

    async fn load(
        &self,
        role: AbilitySummary,
        skills: Vec<AbilitySummary>,
        omit_hidden_skills: bool,
        secondary: &mut BTreeMap<SpaceId, (notarium_core::model::HistoryScope, ProviderSelection)>,
    ) -> Result<RuntimeAbilities, PortError> {
        let mut result = RuntimeAbilities::default();
        let mut remaining = MAX_COMPLETION_WIRE_BYTES;
        for (index, summary) in std::iter::once(role).chain(skills).enumerate() {
            let omit_hidden = omit_hidden_skills && index > 0;
            let loaded = self.load_one(&summary, secondary, omit_hidden).await;
            match loaded {
                Ok(Some(part)) => {
                    // Escaping and framing can only add bytes. Stop before
                    // loading more documents once even the raw parts cannot fit.
                    remaining = remaining
                        .checked_sub(part.text().len())
                        .ok_or_else(|| invalid(ValidationReason::TokenBudgetExceeded))?;
                    result.parts.push(part);
                }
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
        secondary: &mut BTreeMap<SpaceId, (notarium_core::model::HistoryScope, ProviderSelection)>,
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
        match &summary.reference.scope {
            AbilityScope::Project(project) if project.space_id == note_ref.space_id => {}
            AbilityScope::Space(space) if space == &note_ref.space_id => {}
            AbilityScope::Instance if is_instance => {}
            _ => return Err(invalid(ValidationReason::SourceMismatch)),
        }
        let (mut source, selection) = if is_primary || is_instance {
            (
                self.source(&note_ref.space_id).await?,
                self.selection.clone(),
            )
        } else {
            let Some(pair) = self
                .resolve_secondary_selection(secondary, &note_ref.space_id, omit_hidden)
                .await?
            else {
                return Ok(None);
            };
            pair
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
        let metadata = snapshot.document.metadata();
        if snapshot.document.reference() != note_ref
            || snapshot.document.revision() != &summary.reference.revision
            || snapshot.current_ability_scope.as_ref() != Some(&summary.reference.scope)
            || snapshot.document.lifecycle() != Lifecycle::Active
            || metadata.current_lifecycle() != Lifecycle::Active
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
        let admitted =
            ClassEgressFence::provider(snapshot.document, source.auth(), &selection.policy)?;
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

#[cfg(test)]
mod tests {
    use super::role_scope_matches_interactive;
    use notarium_core::{
        ids::{FolderId, SpaceId},
        model::FolderRef,
        ports::AbilityScope,
    };

    #[test]
    fn space_role_scope_enforces_project_space_match() {
        let s1 = SpaceId::from_bytes([1; 16]);
        let s2 = SpaceId::from_bytes([2; 16]);
        let p1 = FolderRef {
            space_id: s1.clone(),
            folder_id: FolderId::from_bytes([10; 16]),
        };
        assert!(
            !role_scope_matches_interactive(
                &AbilityScope::Space(s2.clone()),
                &s1,
                false,
                Some(&p1)
            ),
            "Personal run with project hint in S1 must reject Space(S2) role"
        );
        assert!(
            role_scope_matches_interactive(&AbilityScope::Space(s1.clone()), &s1, false, Some(&p1)),
            "Personal run with project hint in S1 must accept Space(S1) role"
        );
        assert!(
            role_scope_matches_interactive(&AbilityScope::Space(s2.clone()), &s1, false, None),
            "Personal run without project hint may bind Space(S2) role"
        );
        assert!(
            !role_scope_matches_interactive(&AbilityScope::Space(s2), &s1, true, None),
            "Shared run must still reject foreign Space(S2) role"
        );
        assert!(
            role_scope_matches_interactive(&AbilityScope::Space(s1.clone()), &s1, true, Some(&p1)),
            "Shared run must accept matching primary Space(S1) role"
        );
    }
}
