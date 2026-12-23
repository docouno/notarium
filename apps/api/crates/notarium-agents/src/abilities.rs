//! Shipped system abilities and their composition with the canonical catalog.
mod builtins;

use notarium_core::{
    DomainError,
    auth::SpaceLifecycle,
    classes::{
        CanonicalMetadataContent, ProviderCurrentContent, ProviderOrigin, SystemAbilityContent,
    },
    error::{PortError, ValidationReason},
    ids::*,
    model::{FolderRef, HistoryScope, NoteRef},
    ports::{
        AccountContext, CallBudget, Cancellation, MemoryTarget, MemoryTargetSnapshot, PortFuture,
        SpaceContext,
        catalog::{
            AbilitySummary, CatalogDisclosure, CatalogFolder, CatalogNote, CatalogSpace,
            ControlCatalogPort, EnsureCatalogSpace, FolderChangePreflight, FolderPreflightOutcome,
            FolderWriteCheck, ScheduleAbilityLease,
        },
        control::*,
        provider::{
            MAX_PROVIDER_ORIGINS, ProviderEgressCatalogPort, ProviderEgressLease,
            ProviderEgressRequest,
        },
    },
};
use std::{collections::BTreeSet, sync::Arc};

use builtins::{BUILTINS, Builtin, digest};

/// Composes shipped system abilities with the canonical catalog for both
/// control-plane pinning and provider egress revalidation.
pub struct SystemAbilityCatalog<C: ?Sized> {
    owned: Arc<C>,
}

impl<C: ?Sized> SystemAbilityCatalog<C> {
    pub fn new(owned: Arc<C>) -> Self {
        Self { owned }
    }
}

/// Whether a name is reserved for a shipped built-in ability.
pub(crate) fn is_reserved_ability_name(name: &str) -> bool {
    let key = notarium_syntax::unicode::lookup_key(name);
    BUILTINS.iter().any(|builtin| builtin.name == key)
}

/// Lists shipped system abilities visible to `ctx`.
pub(crate) fn list_system_abilities(ctx: &AccountContext) -> Vec<AbilitySummary> {
    BUILTINS
        .iter()
        .filter(|builtin| visible(ctx, builtin))
        .map(Builtin::summary)
        .collect()
}

/// Inspects a single shipped system ability visible to `ctx`.
pub(crate) fn system_ability_summary(
    ctx: &AccountContext,
    name: &str,
) -> Result<AbilitySummary, PortError> {
    Ok(get_builtin(ctx, name)?.summary())
}

/// Reads the exact built-in revision. The text is a typed system source so it
/// can be pinned and checked again by the provider rather than cast to a prompt.
pub fn read_system_ability(
    ctx: &AccountContext,
    reference: &AbilityRef,
) -> Result<SystemAbilityContent, PortError> {
    let AbilityIdentity::System { name } = &reference.identity else {
        return Err(DomainError::ResourceNotFound.into());
    };
    if reference.scope != AbilityScope::System {
        return Err(DomainError::ResourceNotFound.into());
    }
    let builtin = get_builtin(ctx, name)?;
    if builtin.reference() != *reference {
        return Err(DomainError::ResourceNotFound.into());
    }
    Ok(SystemAbilityContent::new(
        builtin.name.to_owned(),
        builtin.revision(),
        digest(builtin.instructions.as_bytes()),
        builtin.instructions,
    )?)
}

fn get_builtin_for_auth(
    auth: &notarium_core::auth::EngineAuthContext,
    name: &str,
) -> Result<&'static Builtin, PortError> {
    BUILTINS
        .iter()
        .find(|builtin| builtin.name == name && auth.can_view_system_ability(builtin.name))
        .ok_or_else(|| DomainError::ResourceNotFound.into())
}

fn get_builtin(ctx: &AccountContext, name: &str) -> Result<&'static Builtin, PortError> {
    get_builtin_for_auth(ctx.auth(), name)
}

fn visible(ctx: &AccountContext, builtin: &Builtin) -> bool {
    ctx.auth().can_view_system_ability(builtin.name)
}

fn invalid(reason: ValidationReason) -> PortError {
    DomainError::validation(reason).into()
}

impl<C: ControlCatalogPort + ?Sized> ControlCatalogPort for SystemAbilityCatalog<C> {
    fn space(&self, budget: CallBudget, space: SpaceId) -> PortFuture<'_, CatalogSpace> {
        self.owned.space(budget, space)
    }

    fn agent_run_has_head(
        &self,
        budget: CallBudget,
        space: SpaceId,
        run: AgentRunId,
    ) -> PortFuture<'_, bool> {
        self.owned.agent_run_has_head(budget, space, run)
    }

    fn projects(
        &self,
        ctx: SpaceContext,
        visibility: ProjectVisibility,
        page: ControlPageRequest,
    ) -> PortFuture<'_, ControlPage<ProjectInfo>> {
        self.owned.projects(ctx, visibility, page)
    }

    fn project(&self, ctx: SpaceContext, project: FolderRef) -> PortFuture<'_, ProjectInfo> {
        self.owned.project(ctx, project)
    }

    fn project_by_slug(&self, ctx: SpaceContext, slug: String) -> PortFuture<'_, ProjectInfo> {
        self.owned.project_by_slug(ctx, slug)
    }

    fn folder_has_nested_project(
        &self,
        ctx: SpaceContext,
        folder: FolderRef,
    ) -> PortFuture<'_, bool> {
        self.owned.folder_has_nested_project(ctx, folder)
    }

    fn root_project(&self, ctx: SpaceContext) -> PortFuture<'_, ProjectInfo> {
        self.owned.root_project(ctx)
    }

    fn list_space_abilities(
        &self,
        ctx: SpaceContext,
        project: Option<FolderId>,
    ) -> PortFuture<'_, Vec<AbilitySummary>> {
        self.owned.list_space_abilities(ctx, project)
    }

    fn list_project_abilities(
        &self,
        ctx: SpaceContext,
        projects: Vec<FolderId>,
    ) -> PortFuture<'_, Vec<AbilitySummary>> {
        self.owned.list_project_abilities(ctx, projects)
    }

    fn ability_summary(
        &self,
        ctx: AccountContext,
        identity: AbilityIdentity,
    ) -> PortFuture<'_, AbilitySummary> {
        match identity {
            AbilityIdentity::System { name } => {
                Box::pin(async move { system_ability_summary(&ctx, &name) })
            }
            other => self.owned.ability_summary(ctx, other),
        }
    }

    fn locate_ability_summaries(
        &self,
        ctx: AccountContext,
        note: NoteId,
    ) -> PortFuture<'_, Vec<AbilitySummary>> {
        self.owned.locate_ability_summaries(ctx, note)
    }

    fn ability_summaries(
        &self,
        ctx: AccountContext,
        identities: Vec<AbilityIdentity>,
    ) -> PortFuture<'_, Vec<AbilitySummary>> {
        Box::pin(async move {
            let mut slots: Vec<Option<AbilitySummary>> = vec![None; identities.len()];
            let mut note_positions = Vec::new();
            let mut note_identities = Vec::new();
            for (idx, identity) in identities.into_iter().enumerate() {
                match identity {
                    AbilityIdentity::System { name } => {
                        slots[idx] = Some(system_ability_summary(&ctx, &name)?);
                    }
                    other => {
                        note_positions.push(idx);
                        note_identities.push(other);
                    }
                }
            }
            if !note_identities.is_empty() {
                let loaded = self.owned.ability_summaries(ctx, note_identities).await?;
                if loaded.len() != note_positions.len() {
                    return Err(DomainError::ResourceNotFound.into());
                }
                for (pos, summary) in note_positions.into_iter().zip(loaded) {
                    slots[pos] = Some(summary);
                }
            }
            slots
                .into_iter()
                .map(|slot| slot.ok_or_else(|| DomainError::ResourceNotFound.into()))
                .collect()
        })
    }

    fn pin_schedule_abilities_checked(
        &self,
        ctx: AccountContext,
        refs: Vec<AbilityRef>,
        muted: std::collections::BTreeSet<AbilityIdentity>,
    ) -> PortFuture<'_, notarium_core::ports::ScheduleAbilityPin> {
        Box::pin(async move {
            let mut owned = Vec::new();
            let mut abilities = Vec::with_capacity(refs.len());
            let mut system_mismatch = false;
            for reference in refs {
                match &reference.identity {
                    AbilityIdentity::System { name } => {
                        if reference.scope != AbilityScope::System
                            || muted.contains(&reference.identity)
                        {
                            system_mismatch = true;
                            continue;
                        }
                        match system_ability_summary(&ctx, name) {
                            Ok(summary) if summary.reference == reference => {
                                abilities.push(summary);
                            }
                            Ok(_) | Err(PortError::Domain(DomainError::ResourceNotFound)) => {
                                system_mismatch = true;
                            }
                            Err(err) => return Err(err),
                        }
                    }
                    AbilityIdentity::Note { .. } => owned.push(reference),
                }
            }
            if system_mismatch {
                return match self
                    .owned
                    .pin_schedule_abilities_checked(ctx, Vec::new(), muted)
                    .await?
                {
                    notarium_core::ports::ScheduleAbilityPin::Ready(inner)
                    | notarium_core::ports::ScheduleAbilityPin::Mismatched(inner) => {
                        Ok(notarium_core::ports::ScheduleAbilityPin::Mismatched(
                            Box::new(SystemScheduleLease {
                                inner,
                                abilities: Vec::new(),
                            }) as Box<dyn ScheduleAbilityLease>,
                        ))
                    }
                    notarium_core::ports::ScheduleAbilityPin::ProjectUnavailable(inner) => Ok(
                        notarium_core::ports::ScheduleAbilityPin::ProjectUnavailable(Box::new(
                            SystemScheduleLease {
                                inner,
                                abilities: Vec::new(),
                            },
                        )
                            as Box<dyn ScheduleAbilityLease>),
                    ),
                };
            }
            match self
                .owned
                .pin_schedule_abilities_checked(ctx, owned, muted)
                .await?
            {
                notarium_core::ports::ScheduleAbilityPin::Ready(inner) => {
                    abilities.extend_from_slice(inner.abilities());
                    Ok(notarium_core::ports::ScheduleAbilityPin::Ready(Box::new(
                        SystemScheduleLease { inner, abilities },
                    )
                        as Box<dyn ScheduleAbilityLease>))
                }
                notarium_core::ports::ScheduleAbilityPin::Mismatched(inner) => {
                    Ok(notarium_core::ports::ScheduleAbilityPin::Mismatched(
                        Box::new(SystemScheduleLease {
                            inner,
                            abilities: Vec::new(),
                        }) as Box<dyn ScheduleAbilityLease>,
                    ))
                }
                notarium_core::ports::ScheduleAbilityPin::ProjectUnavailable(inner) => Ok(
                    notarium_core::ports::ScheduleAbilityPin::ProjectUnavailable(Box::new(
                        SystemScheduleLease {
                            inner,
                            abilities: Vec::new(),
                        },
                    )
                        as Box<dyn ScheduleAbilityLease>),
                ),
            }
        })
    }

    fn pin_ability_revision(
        &self,
        ctx: AccountContext,
        note: NoteRef,
        expected: RevisionId,
    ) -> PortFuture<'_, Box<dyn ScheduleAbilityLease>> {
        self.owned.pin_ability_revision(ctx, note, expected)
    }

    fn trashed_folder_ancestry(
        &self,
        ctx: AccountContext,
        reference: FolderRef,
    ) -> PortFuture<'_, notarium_core::ports::TrashedFolderAncestry> {
        self.owned.trashed_folder_ancestry(ctx, reference)
    }

    fn authorize_folder_subtree_write(
        &self,
        ctx: SpaceContext,
        folder: FolderId,
        check: FolderWriteCheck,
    ) -> PortFuture<'_, ()> {
        self.owned
            .authorize_folder_subtree_write(ctx, folder, check)
    }

    fn preflight_folder_change(
        &self,
        ctx: SpaceContext,
        folder: FolderId,
        expected_revision: RevisionId,
        change: FolderChangePreflight,
    ) -> PortFuture<'_, FolderPreflightOutcome> {
        self.owned
            .preflight_folder_change(ctx, folder, expected_revision, change)
    }

    fn note(&self, ctx: AccountContext, note: NoteRef) -> PortFuture<'_, CatalogNote> {
        self.owned.note(ctx, note)
    }

    fn visible_notes_batch(
        &self,
        ctx: AccountContext,
        notes: Vec<NoteRef>,
    ) -> PortFuture<'_, std::collections::BTreeSet<NoteRef>> {
        self.owned.visible_notes_batch(ctx, notes)
    }

    fn locate_notes(&self, ctx: AccountContext, note: NoteId) -> PortFuture<'_, Vec<CatalogNote>> {
        self.owned.locate_notes(ctx, note)
    }

    fn folder(&self, ctx: AccountContext, folder: FolderRef) -> PortFuture<'_, CatalogFolder> {
        self.owned.folder(ctx, folder)
    }

    fn visible_folders_batch(
        &self,
        ctx: AccountContext,
        folders: Vec<FolderRef>,
    ) -> PortFuture<'_, std::collections::BTreeSet<FolderRef>> {
        self.owned.visible_folders_batch(ctx, folders)
    }

    fn disclosure(
        &self,
        ctx: AccountContext,
        source: CatalogDisclosure,
    ) -> PortFuture<'_, CanonicalMetadataContent> {
        self.owned.disclosure(ctx, source)
    }

    fn folder_disclosures(
        &self,
        ctx: AccountContext,
        folders: Vec<FolderRef>,
    ) -> PortFuture<'_, Vec<CanonicalMetadataContent>> {
        self.owned.folder_disclosures(ctx, folders)
    }

    fn existing_projects(
        &self,
        ctx: AccountContext,
        projects: Vec<FolderRef>,
    ) -> PortFuture<'_, Vec<FolderRef>> {
        self.owned.existing_projects(ctx, projects)
    }

    fn ensure_space(
        &self,
        budget: CallBudget,
        request: EnsureCatalogSpace,
    ) -> PortFuture<'_, CatalogSpace> {
        self.owned.ensure_space(budget, request)
    }

    fn change_lifecycle(
        &self,
        budget: CallBudget,
        identity: notarium_core::receipt::AccountCommandIdentity,
        scope: HistoryScope,
        lifecycle: SpaceLifecycle,
    ) -> PortFuture<'_, CatalogSpace> {
        self.owned
            .change_lifecycle(budget, identity, scope, lifecycle)
    }

    fn inspect_memory_target(
        &self,
        ctx: AccountContext,
        target: MemoryTarget,
        category: String,
    ) -> PortFuture<'_, MemoryTargetSnapshot> {
        self.owned.inspect_memory_target(ctx, target, category)
    }
}

struct SystemScheduleLease {
    inner: Box<dyn ScheduleAbilityLease>,
    abilities: Vec<AbilitySummary>,
}

impl ScheduleAbilityLease for SystemScheduleLease {
    fn abilities(&self) -> &[AbilitySummary] {
        &self.abilities
    }

    fn history(&self) -> &HistoryScope {
        self.inner.history()
    }

    fn pin_deadline(&self) -> Option<std::time::Instant> {
        self.inner.pin_deadline()
    }

    fn close(&mut self) -> PortFuture<'_, ()> {
        self.inner.close()
    }
}

struct SystemEgressLease {
    inner: Box<dyn ProviderEgressLease>,
    current: Vec<ProviderCurrentContent>,
}

impl ProviderEgressLease for SystemEgressLease {
    fn current(&self) -> &[ProviderCurrentContent] {
        &self.current
    }

    fn project(&self) -> Option<&FolderRef> {
        self.inner.project()
    }

    fn project_folders(&self) -> &BTreeSet<FolderId> {
        self.inner.project_folders()
    }

    fn verified_spaces(&self) -> &[notarium_core::auth::Space] {
        self.inner.verified_spaces()
    }

    fn mark_dispatched(&mut self) -> PortFuture<'_, ()> {
        self.inner.mark_dispatched()
    }

    fn close(&mut self) -> PortFuture<'_, ()> {
        self.inner.close()
    }

    fn check(&self) -> notarium_core::DomainResult<()> {
        self.inner.check()
    }
}

impl<C: ProviderEgressCatalogPort + ?Sized> ProviderEgressCatalogPort for SystemAbilityCatalog<C> {
    fn acquire_egress(
        &self,
        ctx: AccountContext,
        mut request: ProviderEgressRequest,
        cancellation: Cancellation,
    ) -> PortFuture<'_, Box<dyn ProviderEgressLease>> {
        Box::pin(async move {
            if request.origins.len() > MAX_PROVIDER_ORIGINS {
                return Err(invalid(ValidationReason::InvalidLimit));
            }
            let requested = std::mem::take(&mut request.origins);
            if let Some(resolved) = request.resolve_approved_abilities(ctx.auth())? {
                let mut note_approved = Vec::with_capacity(resolved.abilities.len());
                for approved in resolved.abilities {
                    match &approved.identity {
                        AbilityIdentity::System { name } => {
                            let builtin = get_builtin_for_auth(resolved.auth, name)?;
                            if builtin.reference() != *approved {
                                return Err(DomainError::ResourceNotFound.into());
                            }
                        }
                        AbilityIdentity::Note { .. } => note_approved.push(approved.clone()),
                    }
                }
                if note_approved.is_empty() {
                    request.approved_abilities = None;
                } else if let Some(pin) = request.approved_abilities.as_mut() {
                    pin.abilities = note_approved;
                }
            }
            let mut system = Vec::with_capacity(requested.len());
            for origin in requested {
                match origin {
                    ProviderOrigin::SystemAbility {
                        ability,
                        revision,
                        digest: expected,
                    } => {
                        let builtin = get_builtin(&ctx, &ability)?;
                        let actual = digest(builtin.instructions.as_bytes());
                        if builtin.revision() != revision || actual != expected {
                            return Err(DomainError::ResourceNotFound.into());
                        }
                        system.push(Some(ProviderCurrentContent::SystemAbility {
                            ability,
                            revision,
                            digest: actual,
                        }));
                    }
                    other => {
                        request.origins.push(other);
                        system.push(None);
                    }
                }
            }
            let mut inner = self
                .owned
                .acquire_egress(ctx, request, cancellation)
                .await?;
            let current = {
                let mut owned = inner.current().iter().cloned();
                let mapped = system
                    .into_iter()
                    .map(|item| {
                        item.or_else(|| owned.next())
                            .ok_or_else(|| invalid(ValidationReason::InvalidState))
                    })
                    .collect::<Result<Vec<_>, _>>();
                match mapped {
                    Ok(current) if owned.next().is_none() => Ok(current),
                    Ok(_) => Err(invalid(ValidationReason::InvalidState)),
                    Err(error) => Err(error),
                }
            };
            let current = match current {
                Ok(current) => current,
                Err(error) => {
                    let _ = inner.close().await;
                    return Err(error);
                }
            };
            Ok(Box::new(SystemEgressLease { inner, current }) as Box<dyn ProviderEgressLease>)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use notarium_core::auth::{EngineAuthContext, SpaceGrant, SpaceRole, VerifiedHuman};
    use notarium_core::classes::DocClass;
    use std::collections::BTreeMap;

    #[test]
    fn system_builtins_have_stable_summaries_and_skill_links() {
        let mut spaces = BTreeMap::new();
        spaces.insert(
            SpaceId::from_bytes([1; 16]),
            SpaceGrant {
                role: SpaceRole::Owner,
                read_classes: DocClass::all(),
                write_classes: DocClass::all(),
                project_root: None,
            },
        );
        let auth = EngineAuthContext::for_human(
            VerifiedHuman::attest(
                PrincipalId::from_bytes([2; 16]),
                GrantId::from_bytes([3; 16]),
                spaces,
                true,
            )
            .with_human_management(true),
        );
        let ctx = AccountContext::new(
            auth,
            CallBudget {
                request: RequestId::from_bytes([4; 16]),
                cancellation: Cancellation::default(),
                remaining: std::time::Duration::from_secs(5),
            },
        );
        let listed = list_system_abilities(&ctx);
        assert_eq!(listed.len(), 4);
        assert!(is_reserved_ability_name("research"));
        assert!(is_reserved_ability_name("GROOMING-EVIDENCE"));
        let research = system_ability_summary(&ctx, "research").unwrap();
        assert_eq!(
            research.skill_links,
            vec![AbilitySkillLink::System("research-evidence".into())]
        );
        let content = read_system_ability(&ctx, &research.reference).unwrap();
        assert!(!content.text().is_empty());
    }
}
