use super::*;
use crate::service::abilities::{any_ability_muted_db, list_ability_mutes_db};
use notarium_core::{classes::AbilityKind, model::Lifecycle};

#[derive(Clone, Copy)]
pub(super) struct ScheduleScope<'a> {
    pub space: &'a SpaceId,
    pub project: Option<&'a FolderRef>,
}

impl<'a> From<&'a ScheduleDefinition> for ScheduleScope<'a> {
    fn from(definition: &'a ScheduleDefinition) -> Self {
        Self {
            space: &definition.space,
            project: definition.project.as_ref(),
        }
    }
}

impl ScheduleScope<'_> {
    pub(super) fn check(self, auth: &EngineAuthContext) -> Result<(), PortError> {
        self.check_inner(auth, false)
    }

    pub(super) fn check_existing(self, auth: &EngineAuthContext) -> Result<(), PortError> {
        self.check_inner(auth, true)
    }

    pub(super) fn check_mint(
        self,
        auth: &EngineAuthContext,
        owner_personal_space: Option<&str>,
        active_instance: Option<&SpaceId>,
    ) -> Result<(), PortError> {
        self.check_inner(auth, false)?;
        let grant = auth
            .spaces()
            .get(self.space)
            .ok_or(DomainError::ResourceNotFound)?;
        let mut required = DocClass::all();
        required.remove(&DocClass::EncryptedNote);
        if owner_personal_space != Some(self.space.as_str()) {
            required.remove(&DocClass::Profile);
        }
        if !required.is_subset(&grant.read_classes) {
            return Err(access_denied());
        }
        if let Some(inst) = active_instance
            && !auth.spaces().get(inst).is_some_and(|inst_grant| {
                inst_grant.read_classes.contains(&DocClass::Skill)
                    && inst_grant.project_root.is_none()
            })
        {
            return Err(access_denied());
        }
        Ok(())
    }

    fn check_inner(
        self,
        auth: &EngineAuthContext,
        hide_project_mismatch: bool,
    ) -> Result<(), PortError> {
        let grant = auth
            .spaces()
            .get(self.space)
            .ok_or(DomainError::ResourceNotFound)?;
        if grant.read_classes.is_empty() {
            return Err(DomainError::ResourceNotFound.into());
        }
        if auth.is_instance_space(self.space) {
            return Err(access_denied());
        }
        if self
            .project
            .is_some_and(|project| &project.space_id != self.space)
        {
            return Err(invalid(ValidationReason::ScopeMismatch));
        }
        if grant
            .project_root
            .as_ref()
            .is_some_and(|root| self.project.map(|project| &project.folder_id) != Some(root))
        {
            return Err(if hide_project_mismatch {
                DomainError::ResourceNotFound.into()
            } else {
                access_denied()
            });
        }
        if grant.role == SpaceRole::Viewer || !grant.write_classes.contains(&DocClass::AgentMemory)
        {
            return Err(access_denied());
        }
        if auth.taint().is_tainted() {
            return Err(DomainError::CrossSpaceTainted.into());
        }
        Ok(())
    }

    pub(super) fn keeper(
        self,
        auth: &EngineAuthContext,
        run: AgentRunId,
        readonly_abilities: BTreeSet<NoteRef>,
        readonly_system_abilities: BTreeSet<String>,
    ) -> Result<EngineAuthContext, PortError> {
        self.check(auth)?;
        Ok(auth.for_keeper_with_abilities(
            run,
            self.space.clone(),
            self.project.map(|p| p.folder_id.clone()),
            readonly_abilities,
            readonly_system_abilities,
        )?)
    }

    pub(super) fn includes(self, scope: &AbilityScope) -> bool {
        match scope {
            AbilityScope::Project(folder) => self.project == Some(folder),
            AbilityScope::Space(space) => self.space == space,
            AbilityScope::Instance | AbilityScope::System => true,
        }
    }

    fn includes_summary(
        self,
        summary: &AbilitySummary,
        kind: AbilityKind,
        instance_space: Option<&SpaceId>,
    ) -> bool {
        self.includes(&summary.reference.scope)
            && summary.kind == kind
            && summary.lifecycle == Lifecycle::Active
            && summary.healthy
            && match (&summary.reference.identity, &summary.reference.scope) {
                (AbilityIdentity::System { name }, AbilityScope::System) => {
                    AbilityIdentity::validate_system_name(name)
                }
                (AbilityIdentity::Note { note }, AbilityScope::Project(folder)) => {
                    &note.space_id == self.space && &folder.space_id == self.space
                }
                (AbilityIdentity::Note { note }, AbilityScope::Space(space)) => {
                    &note.space_id == self.space && space == self.space
                }
                (AbilityIdentity::Note { note }, AbilityScope::Instance) => {
                    instance_space == Some(&note.space_id)
                }
                _ => false,
            }
    }
}

pub(super) fn note_refs(role: &AbilityRef, skills: &[AbilityRef]) -> BTreeSet<NoteRef> {
    std::iter::once(role)
        .chain(skills.iter())
        .filter_map(|ability| ability.note_ref().cloned())
        .collect()
}

pub(super) fn system_names(role: &AbilityRef, skills: &[AbilityRef]) -> BTreeSet<String> {
    std::iter::once(role)
        .chain(skills.iter())
        .filter_map(|ability| ability.system_name().map(str::to_owned))
        .collect()
}

pub(super) fn valid_skill_set(skills: &[AbilityRef]) -> bool {
    skills.len() <= MAX_ATTACHED_SKILLS
        && skills.iter().enumerate().all(|(index, skill)| {
            skills[..index]
                .iter()
                .all(|other| skill.identity() != other.identity())
        })
}

fn ability_refs(role: &AbilityRef, skills: &[AbilityRef]) -> Vec<AbilityRef> {
    std::iter::once(role.clone())
        .chain(skills.iter().cloned())
        .collect()
}

struct ApprovalRefs<'a> {
    role: &'a AbilityRef,
    skills: &'a [AbilityRef],
}

impl ApprovalRefs<'_> {
    fn matches(
        &self,
        scope: ScheduleScope<'_>,
        instance_space: Option<&SpaceId>,
        summaries: &[AbilitySummary],
        project_only_abilities: bool,
    ) -> bool {
        if !valid_skill_set(self.skills) || summaries.len() != self.skills.len() + 1 {
            return false;
        }
        let Some(role) = summaries.iter().find(|item| &item.reference == self.role) else {
            return false;
        };
        if !scope.includes_summary(role, AbilityKind::Role, instance_space)
            || role.skill_links.len() > MAX_ATTACHED_SKILLS
        {
            return false;
        }
        let mut skill_summaries = Vec::with_capacity(self.skills.len());
        for skill_ref in self.skills {
            if skill_ref.identity() == role.reference.identity() {
                return false;
            }
            let Some(summary) = summaries.iter().find(|item| &item.reference == skill_ref) else {
                return false;
            };
            if !scope.includes_summary(summary, AbilityKind::Skill, instance_space)
                || !role.reference.scope.can_attach(&summary.reference.scope)
            {
                return false;
            }
            skill_summaries.push(summary);
        }
        if !notarium_core::ports::attached_skills_match_links(
            role,
            &skill_summaries,
            instance_space,
        ) {
            return false;
        }
        // A project-pinned caller cannot observe Space-root `.abilities/` and therefore
        // cannot attest that a `Project`-scoped role's `Slug` or unqualified `Note` link
        // resolving below `Project` precedence (`Instance` or `System`) is not shadowed
        // by an invisible `Space` skill at claim time. Fail closed deterministically
        // independent of Space-root contents.
        if project_only_abilities && matches!(role.reference.scope, AbilityScope::Project(_)) {
            for link in &role.skill_links {
                match link {
                    AbilitySkillLink::Slug(slug) => {
                        let winners = notarium_core::ports::select_best_slug_matches(
                            role,
                            slug,
                            &skill_summaries,
                        );
                        if winners.len() != 1
                            || !matches!(winners[0].reference.scope, AbilityScope::Project(_))
                        {
                            return false;
                        }
                    }
                    AbilitySkillLink::Note {
                        space_id: None,
                        note_id,
                    } => {
                        let role_space = role.reference.note_ref().map(|note| &note.space_id);
                        let matching: Vec<&AbilitySummary> = skill_summaries
                            .iter()
                            .copied()
                            .filter(|skill| {
                                matches!(
                                    &skill.reference.identity,
                                    AbilityIdentity::Note { note }
                                        if &note.note_id == note_id
                                            && role_space == Some(&note.space_id)
                                ) && notarium_core::ports::ability_link_matches_summary(
                                    role,
                                    link,
                                    skill,
                                    instance_space,
                                )
                            })
                            .collect();
                        if matching.len() != 1
                            || !matches!(matching[0].reference.scope, AbilityScope::Project(_))
                        {
                            return false;
                        }
                    }
                    _ => {}
                }
            }
        }
        true
    }
}

impl ControlService {
    pub async fn schedule_ability_candidate(
        &self,
        ctx: AccountContext,
        selection: ScheduleAbilitySelection,
    ) -> Result<ScheduleAbilityCandidate, PortError> {
        ctx.auth().authorize_human_management()?;
        let scope = ScheduleScope {
            space: &selection.space,
            project: selection.project.as_ref(),
        };
        let budget = OperationBudget::new(ctx.budget.clone());
        let (mut rtx, auth) = self
            .open_revalidated_read(&budget, &ctx.budget.request, ctx.auth())
            .await?;
        let read_state = budget
            .run(
                async {
                    let owner = user_read(rtx.inner_mut(), auth.principal().as_str()).await?;
                    let active_instance =
                        match Self::instance_space_state(rtx.inner_mut(), false).await? {
                            InstanceSpaceState::Active { space_id, .. } => Some(space_id),
                            InstanceSpaceState::Pending => {
                                return Err(invalid(ValidationReason::NotReady));
                            }
                            InstanceSpaceState::None => None,
                        };
                    let mutes = list_ability_mutes_db(rtx.inner_mut(), auth.principal()).await?;
                    Ok::<_, PortError>((owner, active_instance, mutes))
                },
                CommitEffect::NotCommitted,
            )
            .await;
        budget.run(rtx.finish(), CommitEffect::NotCommitted).await?;
        let (owner, active_instance, mutes) = read_state?;
        if active_instance.as_ref() != auth.instance_space() {
            return Err(access_denied());
        }
        scope.check_mint(
            &auth,
            owner.personal_space_id.as_deref(),
            active_instance.as_ref(),
        )?;
        if mutes.contains(&selection.role) {
            return Err(DomainError::ResourceNotFound.into());
        }
        let human_ctx =
            AccountContext::new(auth.clone(), budget.context(ctx.budget.request.clone()));
        let run = AgentRunId::from_bytes([0; 16]);
        let (role, skills, mut lease) = budget
            .run(
                async {
                    let history = self.schedule_history(&human_ctx, scope).await?;
                    let role = self
                        .catalog
                        .ability_summary(human_ctx.clone(), selection.role)
                        .await?;
                    if !scope.includes_summary(&role, AbilityKind::Role, auth.instance_space())
                        || role.skill_links.len() > MAX_ATTACHED_SKILLS
                    {
                        return Err(DomainError::ResourceNotFound.into());
                    }
                    let has_slug_links = role
                        .skill_links
                        .iter()
                        .any(|link| matches!(link, AbilitySkillLink::Slug(_)));
                    let mut slug_pool: Vec<AbilitySummary> = Vec::new();
                    if has_slug_links {
                        let space_ctx = SpaceContext::new(
                            auth.clone(),
                            history,
                            budget.context(ctx.budget.request.clone()),
                        )?;
                        slug_pool.extend(
                            self.catalog
                                .list_space_abilities(
                                    space_ctx,
                                    scope.project.map(|p| p.folder_id.clone()),
                                )
                                .await?,
                        );
                        if let Some(inst) = auth.instance_space()
                            && inst != scope.space
                        {
                            match self.catalog_space(&human_ctx, inst).await {
                                Ok(inst_space) => {
                                    let inst_ctx = SpaceContext::new(
                                        auth.clone(),
                                        inst_space.history,
                                        budget.context(ctx.budget.request.clone()),
                                    )?;
                                    slug_pool.extend(
                                        self.catalog.list_space_abilities(inst_ctx, None).await?,
                                    );
                                }
                                Err(error) if hidden(&error) => {}
                                Err(error) => return Err(error),
                            }
                        }
                    }
                    let mut skills: Vec<AbilityRef> = Vec::with_capacity(role.skill_links.len());
                    for link in &role.skill_links {
                        let resolved = match link {
                            AbilitySkillLink::System(name) => {
                                if !AbilityIdentity::validate_system_name(name) {
                                    return Err(DomainError::ResourceNotFound.into());
                                }
                                let identity = AbilityIdentity::System { name: name.clone() };
                                if mutes.contains(&identity) {
                                    return Err(DomainError::ResourceNotFound.into());
                                }
                                self.catalog
                                    .ability_summary(human_ctx.clone(), identity)
                                    .await?
                            }
                            AbilitySkillLink::Note { space_id, note_id } => {
                                let mut candidate_spaces = Vec::new();
                                if let Some(explicit) = space_id {
                                    candidate_spaces.push(explicit.clone());
                                } else {
                                    if let Some(role_note) = role.reference.note_ref() {
                                        candidate_spaces.push(role_note.space_id.clone());
                                    }
                                    if let Some(inst) = auth.instance_space()
                                        && !candidate_spaces.contains(inst)
                                    {
                                        candidate_spaces.push(inst.clone());
                                    }
                                }
                                let mut found = None;
                                for space in candidate_spaces {
                                    let identity = AbilityIdentity::Note {
                                        note: NoteRef {
                                            space_id: space,
                                            note_id: note_id.clone(),
                                        },
                                    };
                                    if mutes.contains(&identity) {
                                        return Err(DomainError::ResourceNotFound.into());
                                    }
                                    match self
                                        .catalog
                                        .ability_summary(human_ctx.clone(), identity)
                                        .await
                                    {
                                        Ok(summary) => {
                                            // For a project-scoped schedule, a skill inside an
                                            // unrelated sibling project is outside the Keeper's
                                            // `project_root` confinement and must not shadow
                                            // Instance fallback (parity with `can_view_skill_for_shadowing`).
                                            if space_id.is_none()
                                                && scope.project.is_some()
                                                && matches!(
                                                    summary.reference.scope,
                                                    AbilityScope::Project(ref other)
                                                        if scope.project != Some(other)
                                                )
                                            {
                                                continue;
                                            }
                                            found = Some(summary);
                                            break;
                                        }
                                        Err(error) if hidden(&error) => continue,
                                        Err(error) => return Err(error),
                                    }
                                }
                                let resolved = found.ok_or(DomainError::ResourceNotFound)?;
                                let project_pinned = auth
                                    .spaces()
                                    .get(scope.space)
                                    .is_some_and(|grant| grant.project_root.is_some());
                                if space_id.is_none()
                                    && project_pinned
                                    && matches!(role.reference.scope, AbilityScope::Project(_))
                                    && !matches!(resolved.reference.scope, AbilityScope::Project(_))
                                {
                                    return Err(DomainError::ResourceNotFound.into());
                                }
                                resolved
                            }
                            AbilitySkillLink::Slug(slug) => {
                                let sys_cand = if AbilityIdentity::validate_system_name(slug) {
                                    let sys_id = AbilityIdentity::System { name: slug.clone() };
                                    if !mutes.contains(&sys_id) {
                                        match self
                                            .catalog
                                            .ability_summary(human_ctx.clone(), sys_id)
                                            .await
                                        {
                                            Ok(sys)
                                                if scope.includes_summary(
                                                    &sys,
                                                    AbilityKind::Skill,
                                                    auth.instance_space(),
                                                ) =>
                                            {
                                                Some(sys)
                                            }
                                            Ok(_) => None,
                                            Err(error) if hidden(&error) => None,
                                            Err(error) => return Err(error),
                                        }
                                    } else {
                                        None
                                    }
                                } else {
                                    None
                                };
                                let mut cand_refs: Vec<&AbilitySummary> = slug_pool
                                    .iter()
                                    .filter(|cand| {
                                        !mutes.contains(&cand.reference.identity)
                                            && scope.includes_summary(
                                                cand,
                                                AbilityKind::Skill,
                                                auth.instance_space(),
                                            )
                                    })
                                    .collect();
                                if let Some(sys) = sys_cand.as_ref() {
                                    cand_refs.push(sys);
                                }
                                let winners = notarium_core::ports::select_best_slug_matches(
                                    &role, slug, &cand_refs,
                                );
                                if winners.len() != 1 {
                                    return Err(DomainError::ResourceNotFound.into());
                                }
                                let project_pinned = auth
                                    .spaces()
                                    .get(scope.space)
                                    .is_some_and(|grant| grant.project_root.is_some());
                                if project_pinned
                                    && matches!(role.reference.scope, AbilityScope::Project(_))
                                    && !matches!(
                                        winners[0].reference.scope,
                                        AbilityScope::Project(_)
                                    )
                                {
                                    return Err(DomainError::ResourceNotFound.into());
                                }
                                winners[0].clone()
                            }
                        };
                        if !scope.includes_summary(
                            &resolved,
                            AbilityKind::Skill,
                            auth.instance_space(),
                        ) || !role.reference.scope.can_attach(&resolved.reference.scope)
                            || resolved.reference.identity == role.reference.identity
                        {
                            return Err(DomainError::ResourceNotFound.into());
                        }
                        if !skills
                            .iter()
                            .any(|existing| existing.identity == resolved.reference.identity)
                        {
                            skills.push(resolved.reference);
                        }
                    }
                    let reviewer = scope.keeper(
                        &auth,
                        run,
                        note_refs(&role.reference, &skills),
                        system_names(&role.reference, &skills),
                    )?;
                    let reviewer =
                        AccountContext::new(reviewer, budget.context(ctx.budget.request.clone()));
                    let lease = match self
                        .pin_schedule_approval(
                            reviewer,
                            scope,
                            &role.reference,
                            &skills,
                            mutes.clone(),
                        )
                        .await?
                    {
                        PinnedScheduleApproval::Ready(lease) => lease,
                        PinnedScheduleApproval::RoleChanged(Some(mut lease))
                        | PinnedScheduleApproval::ProjectUnavailable(Some(mut lease)) => {
                            let _ = lease.close().await;
                            return Err(DomainError::ResourceNotFound.into());
                        }
                        PinnedScheduleApproval::RoleChanged(None)
                        | PinnedScheduleApproval::ProjectUnavailable(None) => {
                            return Err(DomainError::ResourceNotFound.into());
                        }
                    };
                    Ok((role.reference, skills, lease))
                },
                CommitEffect::NotCommitted,
            )
            .await?;
        let (mut rtx, fresh) = match self
            .open_revalidated_read(&budget, &ctx.budget.request, ctx.auth())
            .await
        {
            Ok(pair) => pair,
            Err(error) => {
                let _ = lease.close().await;
                return Err(error);
            }
        };
        let fresh_ctx = AccountContext::new(fresh, budget.context(ctx.budget.request.clone()));
        let approved = lease.abilities();
        let candidate = budget
            .run(
                async {
                    let owner =
                        user_read(rtx.inner_mut(), fresh_ctx.auth().principal().as_str()).await?;
                    let active_instance =
                        match Self::instance_space_state(rtx.inner_mut(), false).await? {
                            InstanceSpaceState::Active { space_id, .. } => Some(space_id),
                            InstanceSpaceState::Pending => {
                                return Err(invalid(ValidationReason::NotReady));
                            }
                            InstanceSpaceState::None => None,
                        };
                    if fresh_ctx.auth().instance_space() != auth.instance_space() {
                        return Err(DomainError::ControlRevisionConflict {
                            current: ControlRevision::new(owner.revision as u64)?,
                        }
                        .into());
                    }
                    if active_instance.as_ref() != fresh_ctx.auth().instance_space() {
                        return Err(access_denied());
                    }
                    scope.check_mint(
                        fresh_ctx.auth(),
                        owner.personal_space_id.as_deref(),
                        active_instance.as_ref(),
                    )?;
                    match self
                        .verify_schedule_approval_db(
                            rtx.inner_mut(),
                            &fresh_ctx,
                            scope,
                            approved,
                            Some(&mutes),
                        )
                        .await?
                    {
                        ApprovalDbCheck::Valid => {}
                        ApprovalDbCheck::Muted => {
                            return Err(DomainError::ResourceNotFound.into());
                        }
                        ApprovalDbCheck::MutesDrifted => {
                            return Err(DomainError::ControlRevisionConflict {
                                current: ControlRevision::new(owner.revision as u64)?,
                            }
                            .into());
                        }
                    }
                    Ok(ScheduleAbilityCandidate {
                        account_revision: ControlRevision::new(owner.revision as u64)?,
                        approved_role: role,
                        approved_skills: skills,
                    })
                },
                CommitEffect::NotCommitted,
            )
            .await;
        let finish = budget.run(rtx.finish(), CommitEffect::NotCommitted).await;
        let _ = lease.close().await;
        finish?;
        candidate
    }

    pub(super) async fn schedule_history(
        &self,
        ctx: &AccountContext,
        scope: ScheduleScope<'_>,
    ) -> Result<HistoryScope, PortError> {
        self.schedule_history_checked(ctx, scope, None).await
    }

    pub(super) async fn schedule_history_checked(
        &self,
        ctx: &AccountContext,
        scope: ScheduleScope<'_>,
        expected: Option<&HistoryScope>,
    ) -> Result<HistoryScope, PortError> {
        let space = self.catalog_space(ctx, scope.space).await?;
        if space.space.kind == SpaceKind::Instance {
            return Err(access_denied());
        }
        if let Some(expected) = expected {
            space.history.check(expected)?;
        }
        if let Some(project) = scope.project {
            self.catalog_project_at_history(ctx, &space.history, project)
                .await?;
        }
        Ok(space.history)
    }

    pub(super) async fn pin_schedule_approval(
        &self,
        ctx: AccountContext,
        scope: ScheduleScope<'_>,
        role: &AbilityRef,
        skills: &[AbilityRef],
        muted: BTreeSet<AbilityIdentity>,
    ) -> Result<PinnedScheduleApproval, PortError> {
        let invalid_shape = !scope.includes(&role.scope)
            || !valid_skill_set(skills)
            || skills
                .iter()
                .any(|skill| !scope.includes(&skill.scope) || skill.identity() == role.identity());
        if invalid_shape {
            return Ok(PinnedScheduleApproval::RoleChanged(None));
        }
        let instance_space = ctx.auth().instance_space().cloned();
        let project_only_abilities = ctx.auth().readonly_abilities_in_project_only();
        let lease = match self
            .catalog
            .pin_schedule_abilities_checked(ctx, ability_refs(role, skills), muted)
            .await
        {
            Ok(ScheduleAbilityPin::Ready(lease)) => lease,
            Ok(ScheduleAbilityPin::Mismatched(lease)) => {
                return Ok(PinnedScheduleApproval::RoleChanged(Some(lease)));
            }
            Ok(ScheduleAbilityPin::ProjectUnavailable(lease)) => {
                return Ok(PinnedScheduleApproval::ProjectUnavailable(Some(lease)));
            }
            Err(error) if hidden(&error) => {
                return Ok(PinnedScheduleApproval::ProjectUnavailable(None));
            }
            Err(error) => return Err(error),
        };
        if lease.history().space_id == *scope.space
            && (ApprovalRefs { role, skills }).matches(
                scope,
                instance_space.as_ref(),
                lease.abilities(),
                project_only_abilities,
            )
        {
            Ok(PinnedScheduleApproval::Ready(lease))
        } else {
            Ok(PinnedScheduleApproval::RoleChanged(Some(lease)))
        }
    }

    pub(super) async fn verify_schedule_approval_db(
        &self,
        tx: &mut Transaction,
        ctx: &AccountContext,
        _scope: ScheduleScope<'_>,
        summaries: &[AbilitySummary],
        prechecked_mutes: Option<&BTreeSet<AbilityIdentity>>,
    ) -> Result<ApprovalDbCheck, PortError> {
        let mut identities: Vec<AbilityIdentity> = summaries
            .iter()
            .map(|summary| summary.reference.identity.clone())
            .collect();
        for summary in summaries
            .iter()
            .filter(|summary| summary.kind == AbilityKind::Role)
        {
            if summary.reference.scope == AbilityScope::Instance {
                continue;
            }
            let Some(role_note) = summary.reference.note_ref() else {
                continue;
            };
            for link in &summary.skill_links {
                if let AbilitySkillLink::Note {
                    space_id: None,
                    note_id,
                } = link
                {
                    let preferred = AbilityIdentity::Note {
                        note: NoteRef {
                            space_id: role_note.space_id.clone(),
                            note_id: note_id.clone(),
                        },
                    };
                    if !identities.contains(&preferred) {
                        identities.push(preferred);
                    }
                }
            }
        }
        if any_ability_muted_db(tx, ctx.auth().principal(), &identities).await? {
            return Ok(ApprovalDbCheck::Muted);
        }
        let has_shadowable_links = summaries.iter().any(|summary| {
            summary.kind == AbilityKind::Role
                && summary.skill_links.iter().any(|link| {
                    matches!(
                        link,
                        AbilitySkillLink::Slug(_) | AbilitySkillLink::Note { space_id: None, .. }
                    )
                })
        });
        if has_shadowable_links
            && let Some(expected_mutes) = prechecked_mutes
            && !expected_mutes.is_empty()
        {
            let live_mutes = list_ability_mutes_db(tx, ctx.auth().principal()).await?;
            if expected_mutes.iter().any(|id| !live_mutes.contains(id)) {
                return Ok(ApprovalDbCheck::MutesDrifted);
            }
        }
        Ok(ApprovalDbCheck::Valid)
    }

    /// Non-owning probe for credential revalidation. Provider dispatch already
    /// holds a canonical disclosure lease and checks these exact origins there.
    /// When the approved role uses slug links, also verifies live Project/Space/Instance
    /// shadowing and equal-precedence ambiguity against `mutes` and releases the temporary
    /// canonical pin immediately before returning.
    pub(super) async fn probe_schedule_approval(
        &self,
        ctx: &AccountContext,
        scope: ScheduleScope<'_>,
        role: &AbilityRef,
        skills: &[AbilityRef],
        mutes: &BTreeSet<AbilityIdentity>,
    ) -> Result<(Vec<AbilitySummary>, bool), PortError> {
        let refs = ability_refs(role, skills);
        let identities: Vec<AbilityIdentity> = refs
            .iter()
            .map(|reference| reference.identity.clone())
            .collect();
        let summaries = self
            .catalog
            .ability_summaries(ctx.clone(), identities)
            .await?;
        if summaries.len() != refs.len() {
            return Err(DomainError::ResourceNotFound.into());
        }
        for (reference, current) in refs.into_iter().zip(&summaries) {
            if current.reference != reference {
                return Err(DomainError::RoleModifiedReconsent {
                    approved: reference.revision,
                    current: current.reference.revision.clone(),
                }
                .into());
            }
        }
        if !(ApprovalRefs { role, skills }).matches(
            scope,
            ctx.auth().instance_space(),
            &summaries,
            ctx.auth().readonly_abilities_in_project_only(),
        ) {
            return Err(denied());
        }
        let has_shadowable_links = summaries.iter().any(|summary| {
            summary.kind == AbilityKind::Role
                && summary.skill_links.iter().any(|link| {
                    matches!(
                        link,
                        AbilitySkillLink::Slug(_) | AbilitySkillLink::Note { space_id: None, .. }
                    )
                })
        });
        if has_shadowable_links {
            match self
                .pin_schedule_approval(ctx.clone(), scope, role, skills, mutes.clone())
                .await?
            {
                PinnedScheduleApproval::Ready(mut lease) => {
                    let _ = lease.close().await;
                }
                PinnedScheduleApproval::RoleChanged(Some(mut lease))
                | PinnedScheduleApproval::ProjectUnavailable(Some(mut lease)) => {
                    let _ = lease.close().await;
                    return Err(denied());
                }
                PinnedScheduleApproval::RoleChanged(None)
                | PinnedScheduleApproval::ProjectUnavailable(None) => return Err(denied()),
            }
        }
        Ok((summaries, has_shadowable_links))
    }

    pub(super) async fn precheck_schedule_definition(
        &self,
        ctx: &AccountContext,
        budget: &OperationBudget,
        definition: &ScheduleDefinition,
        skills: &[AbilityRef],
    ) -> Result<
        (
            Box<dyn ScheduleAbilityLease>,
            BTreeSet<AbilityIdentity>,
            Option<SpaceId>,
        ),
        PortError,
    > {
        let (mut rtx, auth) = self
            .open_revalidated_read(budget, &ctx.budget.request, ctx.auth())
            .await?;
        let prechecked_instance = auth.instance_space().cloned();
        let read_state = budget
            .run(
                async {
                    if matches!(
                        Self::instance_space_state(rtx.inner_mut(), false).await?,
                        InstanceSpaceState::Pending
                    ) {
                        return Err(invalid(ValidationReason::NotReady));
                    }
                    list_ability_mutes_db(rtx.inner_mut(), auth.principal()).await
                },
                CommitEffect::NotCommitted,
            )
            .await;
        budget.run(rtx.finish(), CommitEffect::NotCommitted).await?;
        let mutes = read_state?;
        let scope = ScheduleScope::from(definition);
        let keeper = scope.keeper(
            &auth,
            AgentRunId::from_bytes([0; 16]),
            note_refs(&definition.approved_role, skills),
            system_names(&definition.approved_role, skills),
        )?;
        let limited = AccountContext::new(keeper, budget.context(ctx.budget.request.clone()));
        let lease = budget
            .run(
                async {
                    match self
                        .pin_schedule_approval(
                            limited,
                            scope,
                            &definition.approved_role,
                            skills,
                            mutes.clone(),
                        )
                        .await?
                    {
                        PinnedScheduleApproval::Ready(lease) => Ok(lease),
                        PinnedScheduleApproval::RoleChanged(Some(mut lease)) => {
                            let _ = lease.close().await;
                            Err(invalid(ValidationReason::InvalidState))
                        }
                        PinnedScheduleApproval::ProjectUnavailable(Some(mut lease)) => {
                            let _ = lease.close().await;
                            Err(DomainError::ResourceNotFound.into())
                        }
                        PinnedScheduleApproval::RoleChanged(None) => {
                            Err(invalid(ValidationReason::InvalidState))
                        }
                        PinnedScheduleApproval::ProjectUnavailable(None) => {
                            Err(DomainError::ResourceNotFound.into())
                        }
                    }
                },
                CommitEffect::NotCommitted,
            )
            .await?;
        Ok((lease, mutes, prechecked_instance))
    }
}

pub(super) enum PinnedScheduleApproval {
    Ready(Box<dyn ScheduleAbilityLease>),
    RoleChanged(Option<Box<dyn ScheduleAbilityLease>>),
    ProjectUnavailable(Option<Box<dyn ScheduleAbilityLease>>),
}

pub(super) enum ApprovalDbCheck {
    Valid,
    Muted,
    MutesDrifted,
}
