//! Pure authorization policy. Only control adapters may attest authentication facts.
//! These types intentionally do not implement Deserialize.
use crate::{
    DomainError, DomainResult,
    classes::DocClass,
    error::ValidationReason,
    ids::*,
    model::{FolderRef, NoteRef},
    ports::{AuthorityVersion, BearerScope, RevocationSelector, VersionedSelector},
};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    fmt,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

/// Secrets cross typed service boundaries without Debug or serialization leaks.
pub struct SecretString(zeroize::Zeroizing<String>);
impl SecretString {
    pub fn new(value: String) -> Self {
        Self(zeroize::Zeroizing::new(value))
    }
    pub fn expose(&self) -> &str {
        &self.0
    }
}
impl fmt::Debug for SecretString {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Secret([REDACTED])")
    }
}

/// Durable lineage attested by the authentication owner. Derived agents retain
/// this lineage so a later control effect can recheck the original credential.
/// ```compile_fail
/// use notarium_core::auth::AuthenticatedCredential;
/// let _: AuthenticatedCredential = serde_json::from_str("{}").unwrap();
/// ```
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum AuthenticatedCredential {
    Session(AuthSessionId),
    Pat(CredentialTokenId),
    OAuth {
        token: CredentialTokenId,
        grant: OAuthGrantId,
        family: Option<OAuthFamilyId>,
    },
    /// Only the successful scheduler claim may attest this lineage. No bearer
    /// token or request deserializer can select a scheduled credential.
    ScheduledRun {
        schedule: ScheduleId,
        run: AgentRunId,
        lease: LeaseEpoch,
    },
    /// Internal, read-only authority scoped to one search indexing destination.
    SearchIndexing {
        space: SpaceId,
        provider: ProviderResourceId,
    },
    TrustedNone,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum SpaceRole {
    Owner,
    Editor,
    Viewer,
}
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum SpaceLifecycle {
    Active,
    Closing,
    Archived,
}
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum SpaceKind {
    Personal,
    Shared,
    Instance,
}
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct Space {
    pub id: SpaceId,
    pub lifecycle: SpaceLifecycle,
    pub kind: SpaceKind,
}
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Cap {
    AbilityWrite,
}
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum PrincipalKind {
    DirectHuman,
    Pat,
    AgentRun(AgentRunId),
    Keeper(AgentRunId),
    OAuth { source: GrantId, narrowed: bool },
    SearchIndexing,
}

/// Independent authority used for explicit human confirmation of a proposal.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ProposalHumanAccess {
    ReadOnly,
    Write,
}

#[derive(Clone, Debug)]
pub struct SpaceGrant {
    pub role: SpaceRole,
    pub read_classes: BTreeSet<DocClass>,
    pub write_classes: BTreeSet<DocClass>,
    pub project_root: Option<FolderId>,
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
struct ObservedVersions {
    principal: AuthorityVersion,
    schedule: AuthorityVersion,
    /// Per-Space `(admission_epoch, revision)` observed from `space_admission`.
    spaces: BTreeMap<SpaceId, (AuthorityVersion, AuthorityVersion)>,
}

/// Authentication owner assertion; never construct from request JSON.
#[derive(Clone, Debug)]
pub struct VerifiedHuman {
    principal: PrincipalId,
    grant: GrantId,
    spaces: BTreeMap<SpaceId, SpaceGrant>,
    instance_space: Option<SpaceId>,
    human_management: bool,
    ability_write: bool,
    credential: Option<AuthenticatedCredential>,
    observed_versions: ObservedVersions,
}
impl VerifiedHuman {
    pub fn attest(
        principal: PrincipalId,
        grant: GrantId,
        spaces: BTreeMap<SpaceId, SpaceGrant>,
        explicitly_authorized_ability_write: bool,
    ) -> Self {
        Self {
            principal,
            grant,
            spaces,
            instance_space: None,
            human_management: false,
            ability_write: explicitly_authorized_ability_write,
            credential: None,
            observed_versions: ObservedVersions::default(),
        }
    }
    pub fn with_instance_space(mut self, instance_space: Option<SpaceId>) -> Self {
        self.instance_space = instance_space;
        self
    }
    pub fn with_human_management(mut self, human_management: bool) -> Self {
        self.human_management = human_management;
        self
    }
    pub fn with_credential(mut self, credential: AuthenticatedCredential) -> Self {
        self.credential = Some(credential);
        self
    }
    pub fn with_principal_version(mut self, version: AuthorityVersion) -> Self {
        self.observed_versions.principal = version;
        self
    }
    pub fn with_space_versions(
        mut self,
        versions: BTreeMap<SpaceId, (AuthorityVersion, AuthorityVersion)>,
    ) -> Self {
        self.observed_versions.spaces = versions;
        self
    }
}

/// The authenticated lineage of a PAT or OAuth access token.
pub enum BearerCredential {
    Pat(CredentialTokenId),
    OAuth {
        token: CredentialTokenId,
        grant: OAuthGrantId,
        family: Option<OAuthFamilyId>,
    },
}

/// The authentication owner attests a live bearer record and its effective
/// membership and consent intersection. This witness cannot be deserialized.
pub struct VerifiedBearer {
    principal: PrincipalId,
    grant: GrantId,
    credential: BearerCredential,
    spaces: BTreeMap<SpaceId, SpaceGrant>,
    instance_space: Option<SpaceId>,
    scope: BearerScope,
    ability_write: bool,
    observed_versions: ObservedVersions,
}

impl VerifiedBearer {
    pub fn attest(
        principal: PrincipalId,
        grant: GrantId,
        credential: BearerCredential,
        spaces: BTreeMap<SpaceId, SpaceGrant>,
        scope: BearerScope,
        approved_ability_write: bool,
    ) -> Self {
        Self {
            principal,
            grant,
            credential,
            spaces,
            instance_space: None,
            scope,
            ability_write: approved_ability_write,
            observed_versions: ObservedVersions::default(),
        }
    }
    pub fn with_instance_space(mut self, instance_space: Option<SpaceId>) -> Self {
        self.instance_space = instance_space;
        self
    }
    pub fn with_principal_version(mut self, version: AuthorityVersion) -> Self {
        self.observed_versions.principal = version;
        self
    }
    pub fn with_space_versions(
        mut self,
        versions: BTreeMap<SpaceId, (AuthorityVersion, AuthorityVersion)>,
    ) -> Self {
        self.observed_versions.spaces = versions;
        self
    }
}

/// Clones and forks share a monotonic fence; no handle can restore write access.
#[derive(Clone, Debug, Default)]
pub struct BranchTaint(Arc<AtomicBool>);
impl BranchTaint {
    pub fn is_tainted(&self) -> bool {
        self.0.load(Ordering::SeqCst)
    }
    pub fn mark_external_read(&self) {
        self.0.store(true, Ordering::SeqCst);
    }
    pub fn merge(&self, other: &Self) {
        if other.is_tainted() {
            self.mark_external_read();
        }
    }
    pub fn fork(&self) -> Self {
        self.clone()
    }
}

static EMPTY_NOTE_ABILITIES: BTreeSet<NoteRef> = BTreeSet::new();
static EMPTY_SYSTEM_ABILITIES: BTreeSet<String> = BTreeSet::new();

#[derive(Clone, Debug, Default, Eq, PartialEq)]
struct KeeperAuthScope {
    readonly_abilities: BTreeSet<NoteRef>,
    readonly_system_abilities: BTreeSet<String>,
    readonly_abilities_in_project_only: bool,
    keeper_log: Option<ChatThreadId>,
}

/// Per-Space disclosure ceiling for an active in-app model provider, preserving
/// exact per-project class consent when a secondary Shared Space has multiple
/// project-only attachments.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct InAppProviderCeiling {
    pub space_wide: Option<BTreeSet<DocClass>>,
    pub projects: BTreeMap<FolderId, BTreeSet<DocClass>>,
}
/// Pure decision describing whether Space-level `.abilities/` `Skill` notes are
/// eligible for the current caller before canonical/projection active-project lookup.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ProviderSpaceAbilitiesGate {
    /// Non-provider caller, Space-wide `Skill` consent, or `Instance` Space with `Skill` consent.
    Allowed,
    /// Provider caller without Space-wide `Skill` consent and without any `Skill`-consenting project.
    Denied,
    /// Provider caller without Space-wide `Skill` consent: allowed iff at least one listed
    /// folder is an active root project (`lifecycle == Active && is_project && parent == root`).
    NeedsActiveRootProject(Vec<FolderId>),
}
impl InAppProviderCeiling {
    pub fn union_classes(&self) -> BTreeSet<DocClass> {
        let mut out = self.space_wide.clone().unwrap_or_default();
        for classes in self.projects.values() {
            out.extend(classes.iter().copied());
        }
        out.remove(&DocClass::EncryptedNote);
        out
    }

    pub fn is_empty(&self) -> bool {
        self.space_wide
            .as_ref()
            .is_none_or(|c| c.iter().all(|class| *class == DocClass::EncryptedNote))
            && self
                .projects
                .values()
                .all(|c| c.iter().all(|class| *class == DocClass::EncryptedNote))
    }

    pub fn sanitize(&mut self) {
        if let Some(classes) = &mut self.space_wide {
            classes.remove(&DocClass::EncryptedNote);
            if classes.is_empty() {
                self.space_wide = None;
            }
        }
        self.projects.retain(|_, classes| {
            classes.remove(&DocClass::EncryptedNote);
            !classes.is_empty()
        });
    }

    pub fn intersect_classes(&self, allowed: &BTreeSet<DocClass>) -> Self {
        let space_wide = self.space_wide.as_ref().and_then(|classes| {
            let set: BTreeSet<DocClass> = classes
                .iter()
                .copied()
                .filter(|c| *c != DocClass::EncryptedNote && allowed.contains(c))
                .collect();
            (!set.is_empty()).then_some(set)
        });
        let mut projects = BTreeMap::new();
        for (project, classes) in &self.projects {
            let set: BTreeSet<DocClass> = classes
                .iter()
                .copied()
                .filter(|c| *c != DocClass::EncryptedNote && allowed.contains(c))
                .collect();
            if !set.is_empty() {
                projects.insert(project.clone(), set);
            }
        }
        Self {
            space_wide,
            projects,
        }
    }

    pub fn has_space_wide_overlap(&self, read_classes: &BTreeSet<DocClass>) -> bool {
        self.space_wide.as_ref().is_some_and(|classes| {
            classes
                .iter()
                .any(|c| *c != DocClass::EncryptedNote && read_classes.contains(c))
        })
    }

    pub fn has_project_overlap(
        &self,
        project: Option<&FolderId>,
        read_classes: &BTreeSet<DocClass>,
    ) -> bool {
        self.classes_for_project(project)
            .iter()
            .any(|c| *c != DocClass::EncryptedNote && read_classes.contains(c))
    }

    pub fn allows_folder_for_classes(
        &self,
        folder: &FolderId,
        ancestors: &[FolderId],
        read_classes: &BTreeSet<DocClass>,
    ) -> bool {
        if self.has_space_wide_overlap(read_classes) {
            return true;
        }
        self.projects.iter().any(|(project, classes)| {
            (project == folder || ancestors.contains(project))
                && classes
                    .iter()
                    .any(|c| *c != DocClass::EncryptedNote && read_classes.contains(c))
        })
    }

    pub fn allows_resource(&self, resource: &ResourceFacts) -> bool {
        if resource.class == DocClass::EncryptedNote {
            return false;
        }
        if self
            .space_wide
            .as_ref()
            .is_some_and(|classes| classes.contains(&resource.class))
        {
            return true;
        }
        if let Some(project) = &resource.project
            && self
                .projects
                .get(project)
                .is_some_and(|classes| classes.contains(&resource.class))
        {
            return true;
        }
        if resource.class == DocClass::Skill
            && resource.project.is_none()
            && resource.in_space_abilities
            && self
                .projects
                .values()
                .any(|classes| classes.contains(&DocClass::Skill))
        {
            return true;
        }
        false
    }

    pub fn classes_for_project(&self, project: Option<&FolderId>) -> BTreeSet<DocClass> {
        let mut out = self.space_wide.clone().unwrap_or_default();
        if let Some(project) = project
            && let Some(classes) = self.projects.get(project)
        {
            out.extend(classes.iter().copied());
        }
        out.remove(&DocClass::EncryptedNote);
        out
    }

    pub fn intersect(&self, other: &Self) -> Self {
        let space_wide = match (&self.space_wide, &other.space_wide) {
            (Some(a), Some(b)) => {
                let mut set: BTreeSet<DocClass> = a.intersection(b).copied().collect();
                set.remove(&DocClass::EncryptedNote);
                (!set.is_empty()).then_some(set)
            }
            _ => None,
        };
        let mut projects = BTreeMap::new();
        let all_keys: BTreeSet<&FolderId> =
            self.projects.keys().chain(other.projects.keys()).collect();
        for key in all_keys {
            let a = self.classes_for_project(Some(key));
            let b = other.classes_for_project(Some(key));
            let inter: BTreeSet<DocClass> = a.intersection(&b).copied().collect();
            if !inter.is_empty() {
                projects.insert(key.clone(), inter);
            }
        }
        Self {
            space_wide,
            projects,
        }
    }
}

/// Monotonic provider-consent narrowing attached to `EngineAuthContext` at the
/// tool-call boundary for `EgressTarget::InAppProvider`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct InAppProviderScope {
    pub provider: ProviderResourceId,
    pub model: ModelProfileId,
    pub primary_space: SpaceId,
    pub primary_project: Option<FolderRef>,
    pub primary_classes: BTreeSet<DocClass>,
    pub spaces: BTreeMap<SpaceId, InAppProviderCeiling>,
}
impl InAppProviderScope {
    pub fn sanitize(&mut self) {
        self.primary_classes.remove(&DocClass::EncryptedNote);
        self.spaces.retain(|_, ceiling| {
            ceiling.sanitize();
            !ceiling.is_empty()
        });
    }

    pub fn intersect(&self, other: &Self) -> DomainResult<Self> {
        if self.provider != other.provider
            || self.model != other.model
            || self.primary_space != other.primary_space
        {
            return Err(DomainError::validation(ValidationReason::ScopeMismatch));
        }
        let primary_project = match (&self.primary_project, &other.primary_project) {
            (Some(a), Some(b)) if a != b => {
                return Err(DomainError::validation(ValidationReason::ScopeMismatch));
            }
            (Some(a), _) | (_, Some(a)) => Some(a.clone()),
            (None, None) => None,
        };
        let mut primary_classes: BTreeSet<DocClass> = self
            .primary_classes
            .intersection(&other.primary_classes)
            .copied()
            .collect();
        primary_classes.remove(&DocClass::EncryptedNote);
        let mut spaces = BTreeMap::new();
        for (space, a) in &self.spaces {
            if let Some(b) = other.spaces.get(space) {
                let inter = a.intersect(b);
                if !inter.is_empty() {
                    spaces.insert(space.clone(), inter);
                }
            }
        }
        Ok(Self {
            provider: self.provider.clone(),
            model: self.model.clone(),
            primary_space: self.primary_space.clone(),
            primary_project,
            primary_classes,
            spaces,
        })
    }

    /// Returns true if every class in `classes` is allowed across the entire
    /// `project` scope (or space-wide when `project` is `None`) in `space`.
    pub fn covers_source_classes<'a>(
        &self,
        space: &Space,
        project: Option<&FolderId>,
        classes: impl IntoIterator<Item = &'a DocClass>,
    ) -> bool {
        if space.kind == SpaceKind::Instance {
            return self.primary_classes.contains(&DocClass::Skill)
                && classes.into_iter().all(|class| *class == DocClass::Skill);
        }
        let Some(ceiling) = self.spaces.get(&space.id) else {
            return false;
        };
        let allowed = ceiling.classes_for_project(project);
        classes.into_iter().all(|class| allowed.contains(class))
    }
}

#[derive(Clone, Debug)]
pub struct EngineAuthContext {
    principal: PrincipalId,
    grant: GrantId,
    kind: PrincipalKind,
    spaces: BTreeMap<SpaceId, SpaceGrant>,
    instance_space: Option<SpaceId>,
    spaces_narrowed: bool,
    explicit_project_pinned: bool,
    human_management: bool,
    proposal_read: bool,
    ability_write: bool,
    write_space: Option<SpaceId>,
    chat_audience: Option<ChatAudience>,
    chat_episode: Option<EpisodeId>,
    taint: BranchTaint,
    keeper: Option<Box<KeeperAuthScope>>,
    in_app_provider: Option<Box<InAppProviderScope>>,
    provider_derived_project_spaces: BTreeSet<SpaceId>,
    credential: Option<AuthenticatedCredential>,
    bearer_scope: Option<BearerScope>,
    observed_versions: ObservedVersions,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ChatAudience {
    Personal,
    Shared,
}

/// Canonical resource facts, including ancestry, are supplied by the storage owner.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ResourceFacts {
    pub space: Space,
    pub class: DocClass,
    /// Nearest enclosing canonical project, if any. Scoped authorization
    /// still checks the complete ancestry below.
    pub project: Option<FolderId>,
    pub ancestor_folders: Vec<FolderId>,
    pub folder_write_locked: bool,
    pub note: Option<NoteId>,
    /// True only when this resource sits directly inside the Space root's
    /// `.abilities` folder (outside any project).
    pub in_space_abilities: bool,
}

impl EngineAuthContext {
    fn has_explicit_project_pin(
        spaces: &BTreeMap<SpaceId, SpaceGrant>,
        instance_space: Option<&SpaceId>,
        provider_derived_project_spaces: &BTreeSet<SpaceId>,
    ) -> bool {
        spaces.iter().any(|(id, grant)| {
            instance_space != Some(id)
                && grant.project_root.is_some()
                && !provider_derived_project_spaces.contains(id)
        })
    }

    pub fn for_human(verified: VerifiedHuman) -> Self {
        let explicit_project_pinned = Self::has_explicit_project_pin(
            &verified.spaces,
            verified.instance_space.as_ref(),
            &BTreeSet::new(),
        );
        Self {
            principal: verified.principal,
            grant: verified.grant,
            kind: PrincipalKind::DirectHuman,
            spaces: verified.spaces,
            instance_space: verified.instance_space,
            spaces_narrowed: false,
            explicit_project_pinned,
            human_management: verified.human_management,
            proposal_read: false,
            ability_write: verified.human_management && verified.ability_write,
            write_space: None,
            chat_audience: None,
            chat_episode: None,
            taint: BranchTaint::default(),
            keeper: None,
            in_app_provider: None,
            provider_derived_project_spaces: BTreeSet::new(),
            credential: verified.credential,
            bearer_scope: None,
            observed_versions: verified.observed_versions,
        }
    }
    pub fn for_bearer(verified: VerifiedBearer) -> Self {
        let (kind, credential) = match verified.credential {
            BearerCredential::Pat(id) => (PrincipalKind::Pat, AuthenticatedCredential::Pat(id)),
            BearerCredential::OAuth {
                token,
                grant,
                family,
            } => (
                PrincipalKind::OAuth {
                    source: verified.grant.clone(),
                    narrowed: true,
                },
                AuthenticatedCredential::OAuth {
                    token,
                    grant,
                    family,
                },
            ),
        };
        let mut spaces = verified.spaces;
        if verified.scope == BearerScope::Read {
            for grant in spaces.values_mut() {
                grant.write_classes.clear();
            }
        }
        let explicit_project_pinned = Self::has_explicit_project_pin(
            &spaces,
            verified.instance_space.as_ref(),
            &BTreeSet::new(),
        );
        Self {
            principal: verified.principal,
            grant: verified.grant,
            kind,
            ability_write: verified.scope == BearerScope::Write
                && verified.ability_write
                && Self::has_writable_space(&spaces),
            spaces,
            instance_space: verified.instance_space,
            spaces_narrowed: false,
            explicit_project_pinned,
            human_management: false,
            proposal_read: false,
            write_space: None,
            chat_audience: None,
            chat_episode: None,
            taint: BranchTaint::default(),
            keeper: None,
            in_app_provider: None,
            provider_derived_project_spaces: BTreeSet::new(),
            credential: Some(credential),
            bearer_scope: Some(verified.scope),
            observed_versions: verified.observed_versions,
        }
    }
    fn has_writable_space(spaces: &BTreeMap<SpaceId, SpaceGrant>) -> bool {
        spaces
            .values()
            .any(|grant| grant.role != SpaceRole::Viewer && !grant.write_classes.is_empty())
    }
    fn readonly_instance_grant(&self) -> Option<(SpaceId, SpaceGrant)> {
        let inst = self.instance_space.as_ref()?;
        let grant = self.spaces.get(inst)?;
        if !grant.read_classes.contains(&DocClass::Skill) {
            return None;
        }
        Some((
            inst.clone(),
            SpaceGrant {
                role: SpaceRole::Viewer,
                read_classes: BTreeSet::from([DocClass::Skill]),
                write_classes: BTreeSet::new(),
                project_root: None,
            },
        ))
    }
    /// Internal read-only context scoped to one Space for remote search indexing.
    /// Never carries human management, write privileges, or encrypted-note reads.
    pub fn for_search_indexing(
        principal: PrincipalId,
        grant: GrantId,
        space: SpaceId,
        provider: ProviderResourceId,
    ) -> Self {
        let mut read_classes = DocClass::all();
        read_classes.remove(&DocClass::EncryptedNote);
        Self {
            principal,
            grant,
            kind: PrincipalKind::SearchIndexing,
            spaces: BTreeMap::from([(
                space.clone(),
                SpaceGrant {
                    role: SpaceRole::Viewer,
                    read_classes,
                    write_classes: BTreeSet::new(),
                    project_root: None,
                },
            )]),
            instance_space: None,
            spaces_narrowed: true,
            explicit_project_pinned: false,
            human_management: false,
            proposal_read: false,
            ability_write: false,
            write_space: None,
            chat_audience: None,
            chat_episode: None,
            taint: BranchTaint::default(),
            keeper: None,
            in_app_provider: None,
            provider_derived_project_spaces: BTreeSet::new(),
            bearer_scope: None,
            credential: Some(AuthenticatedCredential::SearchIndexing { space, provider }),
            observed_versions: ObservedVersions::default(),
        }
    }
    pub fn with_principal_version(mut self, version: AuthorityVersion) -> Self {
        self.observed_versions.principal = self.observed_versions.principal.max(version);
        self
    }
    pub fn with_schedule_version(mut self, version: AuthorityVersion) -> Self {
        self.observed_versions.schedule = self.observed_versions.schedule.max(version);
        self
    }
    pub fn with_space_versions(
        mut self,
        versions: BTreeMap<SpaceId, (AuthorityVersion, AuthorityVersion)>,
    ) -> Self {
        for (space, (epoch, revision)) in versions {
            let entry = self.observed_versions.spaces.entry(space).or_default();
            entry.0 = entry.0.max(epoch);
            entry.1 = entry.1.max(revision);
        }
        self
    }
    pub fn principal_version(&self) -> AuthorityVersion {
        self.observed_versions.principal
    }
    pub fn space_admission_epoch(&self, space: &SpaceId) -> AuthorityVersion {
        self.observed_versions
            .spaces
            .get(space)
            .map_or(0, |&(epoch, _)| epoch)
    }
    pub fn space_revision(&self, space: &SpaceId) -> AuthorityVersion {
        self.observed_versions
            .spaces
            .get(space)
            .map_or(0, |&(_, revision)| revision)
    }
    fn is_search_indexing(&self) -> bool {
        self.kind == PrincipalKind::SearchIndexing
            || matches!(
                self.credential,
                Some(AuthenticatedCredential::SearchIndexing { .. })
            )
    }
    pub fn for_agent_run(
        &self,
        run: AgentRunId,
        thread_space: SpaceId,
        audience: ChatAudience,
        requested: BTreeMap<SpaceId, SpaceGrant>,
    ) -> DomainResult<Self> {
        if matches!(self.kind, PrincipalKind::Keeper(_)) || self.keeper_log().is_some() {
            return Err(DomainError::validation(ValidationReason::ScopeMismatch));
        }
        self.for_agent_run_inner(run, thread_space, audience, requested)
    }
    fn for_agent_run_inner(
        &self,
        run: AgentRunId,
        thread_space: SpaceId,
        audience: ChatAudience,
        requested: BTreeMap<SpaceId, SpaceGrant>,
    ) -> DomainResult<Self> {
        if self.keeper_log().is_some() {
            return Err(DomainError::validation(ValidationReason::ScopeMismatch));
        }
        if self.is_search_indexing() || self.is_instance_space(&thread_space) {
            return Err(DomainError::AccessDenied);
        }
        let mut derived = self.narrow(requested)?;
        if !derived.spaces.contains_key(&thread_space) {
            return Err(DomainError::ResourceNotFound);
        }
        // A nested run derived from a Shared-audience run cannot widen back to Personal.
        let effective_audience = if self.chat_audience == Some(ChatAudience::Shared) {
            ChatAudience::Shared
        } else {
            audience
        };
        let inst_id = derived
            .instance_space
            .clone()
            .filter(|inst| inst != &thread_space);
        if effective_audience == ChatAudience::Shared {
            derived
                .spaces
                .retain(|space, _| space == &thread_space || inst_id.as_ref() == Some(space));
            derived.spaces_narrowed = true;
            if let Some(grant) = derived.spaces.get_mut(&thread_space) {
                grant.read_classes.remove(&DocClass::Profile);
                grant.write_classes.remove(&DocClass::Profile);
            }
        }
        if let Some(inst) = &inst_id
            && let Some(grant) = derived.spaces.get_mut(inst)
        {
            grant.role = SpaceRole::Viewer;
            grant.read_classes.retain(|class| *class == DocClass::Skill);
            grant.write_classes.clear();
            if grant.read_classes.is_empty() {
                derived.spaces.remove(inst);
            }
        }
        // Re-reconcile any attached in-app provider scope and derived project
        // markers after audience/Instance adjustments so dropped Spaces, stripped
        // `Profile` classes, or `Instance` grants without `Skill` consent never
        // survive post-`narrow` mutations.
        derived
            .provider_derived_project_spaces
            .retain(|id| derived.spaces.contains_key(id));
        derived.reconcile_in_app_provider_infallible(false, false);
        derived.explicit_project_pinned = self.explicit_project_pinned
            || derived.explicit_project_pinned
            || Self::has_explicit_project_pin(
                &derived.spaces,
                derived.instance_space.as_ref(),
                &derived.provider_derived_project_spaces,
            );
        // A nested run cannot choose a new write Space outside its parent's pin.
        if self
            .write_space
            .as_ref()
            .is_some_and(|space| space != &thread_space)
        {
            return Err(DomainError::validation(ValidationReason::ScopeMismatch));
        }
        derived.kind = PrincipalKind::AgentRun(run);
        derived.write_space = Some(thread_space);
        derived.chat_audience = Some(effective_audience);
        derived.chat_episode = self.chat_episode.clone();
        if self.kind == PrincipalKind::DirectHuman {
            let taint = BranchTaint::default();
            taint.merge(&self.taint);
            derived.taint = taint;
        }
        Ok(derived)
    }
    pub fn for_keeper(
        &self,
        run: AgentRunId,
        space: SpaceId,
        project_root: Option<FolderId>,
        readonly_abilities: BTreeSet<NoteRef>,
    ) -> DomainResult<Self> {
        self.for_keeper_with_abilities(
            run,
            space,
            project_root,
            readonly_abilities,
            BTreeSet::new(),
        )
    }
    pub fn for_keeper_with_abilities(
        &self,
        run: AgentRunId,
        space: SpaceId,
        project_root: Option<FolderId>,
        readonly_abilities: BTreeSet<NoteRef>,
        readonly_system_abilities: BTreeSet<String>,
    ) -> DomainResult<Self> {
        if matches!(self.kind, PrincipalKind::AgentRun(_))
            || self.chat_episode.is_some()
            || (!matches!(self.kind, PrincipalKind::Keeper(_)) && self.chat_audience.is_some())
            || self.keeper_log().is_some()
            || matches!(
                &self.credential,
                Some(AuthenticatedCredential::ScheduledRun { run: cred_run, .. }) if cred_run != &run
            )
        {
            return Err(DomainError::validation(ValidationReason::ScopeMismatch));
        }
        if self.is_search_indexing() || self.is_instance_space(&space) {
            return Err(DomainError::AccessDenied);
        }
        let mut grant = self
            .spaces
            .get(&space)
            .cloned()
            .ok_or(DomainError::ResourceNotFound)?;
        if grant.project_root.is_some() && grant.project_root != project_root {
            return Err(DomainError::validation(ValidationReason::ScopeMismatch));
        }
        let may_pin_outside_project =
            self.kind == PrincipalKind::DirectHuman && grant.project_root.is_none();
        let may_pin_in_project =
            !matches!(self.kind, PrincipalKind::Keeper(_)) && grant.project_root.is_some();
        grant.project_root = project_root;
        grant.read_classes.remove(&DocClass::EncryptedNote);
        grant
            .write_classes
            .retain(|class| *class == DocClass::AgentMemory);
        let mut requested = BTreeMap::from([(space.clone(), grant)]);
        if let Some((inst_id, inst_grant)) = self.readonly_instance_grant()
            && inst_id != space
        {
            requested.insert(inst_id, inst_grant);
        }
        let mut derived =
            self.for_agent_run_inner(run.clone(), space, ChatAudience::Personal, requested)?;
        derived.kind = PrincipalKind::Keeper(run);
        derived.spaces_narrowed = true;
        derived.provider_derived_project_spaces.clear();
        let (owned, in_project_only) = if may_pin_outside_project {
            (readonly_abilities, false)
        } else if may_pin_in_project {
            (readonly_abilities, true)
        } else {
            // A delegated run can retain an approved ability exception, never
            // create a new exception to its parent's project boundary.
            (
                readonly_abilities
                    .intersection(self.readonly_abilities())
                    .cloned()
                    .collect(),
                self.readonly_abilities_in_project_only(),
            )
        };
        let system = if !matches!(self.kind, PrincipalKind::Keeper(_)) {
            readonly_system_abilities
        } else {
            readonly_system_abilities
                .intersection(self.readonly_system_abilities())
                .cloned()
                .collect()
        };
        derived.keeper = Some(Box::new(KeeperAuthScope {
            readonly_abilities: owned,
            readonly_system_abilities: system,
            readonly_abilities_in_project_only: in_project_only,
            keeper_log: self.keeper_log().cloned(),
        }));
        Ok(derived)
    }
    pub fn for_oauth(
        &self,
        source: GrantId,
        requested: BTreeMap<SpaceId, SpaceGrant>,
    ) -> DomainResult<Self> {
        if matches!(
            self.kind,
            PrincipalKind::Keeper(_) | PrincipalKind::AgentRun(_)
        ) || self.keeper_log().is_some()
            || self.chat_audience.is_some()
        {
            return Err(DomainError::validation(ValidationReason::ScopeMismatch));
        }
        if self.is_search_indexing() {
            return Err(DomainError::AccessDenied);
        }
        let mut derived = self.narrow(requested)?;
        derived.kind = PrincipalKind::OAuth {
            source,
            narrowed: true,
        };
        derived.bearer_scope = Some(
            if self.bearer_scope != Some(BearerScope::Read)
                && Self::has_writable_space(&derived.spaces)
            {
                BearerScope::Write
            } else {
                BearerScope::Read
            },
        );
        Ok(derived)
    }
    /// Personal access tokens are delegated credentials, never interactive humans.
    pub fn for_pat(&self, requested: BTreeMap<SpaceId, SpaceGrant>) -> DomainResult<Self> {
        if matches!(
            self.kind,
            PrincipalKind::Keeper(_) | PrincipalKind::AgentRun(_)
        ) || self.keeper_log().is_some()
            || self.chat_audience.is_some()
        {
            return Err(DomainError::validation(ValidationReason::ScopeMismatch));
        }
        if self.is_search_indexing() {
            return Err(DomainError::AccessDenied);
        }
        let mut derived = self.narrow(requested)?;
        derived.kind = PrincipalKind::Pat;
        derived.bearer_scope = Some(
            if self.bearer_scope != Some(BearerScope::Read)
                && Self::has_writable_space(&derived.spaces)
            {
                BearerScope::Write
            } else {
                BearerScope::Read
            },
        );
        Ok(derived)
    }

    /// Keep the same authenticated credential and confine this operation to one
    /// project. Canonical writes check live folder ancestry against this pin.
    pub fn restrict_to_project(&self, project: &FolderRef) -> DomainResult<Self> {
        if self.is_instance_space(&project.space_id) {
            return Err(DomainError::AccessDenied);
        }
        let mut grant = self
            .spaces
            .get(&project.space_id)
            .ok_or(DomainError::ResourceNotFound)?
            .clone();
        if grant
            .project_root
            .as_ref()
            .is_some_and(|root| root != &project.folder_id)
        {
            return Err(DomainError::SpaceReadOnly);
        }
        grant.project_root = Some(project.folder_id.clone());
        let mut spaces = BTreeMap::from([(project.space_id.clone(), grant)]);
        if let Some((inst_id, inst_grant)) = self.readonly_instance_grant()
            && inst_id != project.space_id
        {
            spaces.insert(inst_id, inst_grant);
        }
        let spaces_narrowed = true;
        let ability_write = self.ability_write && Self::has_writable_space(&spaces);
        let mut narrowed = Self {
            spaces,
            spaces_narrowed,
            explicit_project_pinned: true,
            ability_write,
            provider_derived_project_spaces: BTreeSet::new(),
            ..self.clone()
        };
        narrowed.reconcile_in_app_provider_infallible(false, false);
        Ok(narrowed)
    }

    fn reconcile_in_app_provider_infallible(
        &mut self,
        drop_empty_spaces: bool,
        pin_single_project: bool,
    ) {
        let Some(mut effective) = self.in_app_provider.take() else {
            return;
        };
        effective.sanitize();
        let can_derive_space_skills = !matches!(self.kind, PrincipalKind::Keeper(_))
            && !self.readonly_abilities_in_project_only();
        let mut next_spaces = BTreeMap::new();
        let mut pruned_ceilings = BTreeMap::new();
        let mut instance_entry: Option<(SpaceId, SpaceGrant)> = None;
        for (space_id, grant) in std::mem::take(&mut self.spaces) {
            if self.is_instance_space(&space_id) {
                instance_entry = Some((space_id, grant));
                continue;
            }
            let Some(raw_ceiling) = effective.spaces.get(&space_id) else {
                if !drop_empty_spaces {
                    let mut narrowed = grant;
                    narrowed.read_classes.clear();
                    next_spaces.insert(space_id, narrowed);
                }
                continue;
            };
            let mut narrowed = grant;
            narrowed.read_classes.remove(&DocClass::EncryptedNote);
            let ceiling = raw_ceiling.intersect_classes(&narrowed.read_classes);
            let effective_ceiling = if let Some(root) = &narrowed.project_root {
                let allowed = ceiling.classes_for_project(Some(root));
                narrowed.read_classes.retain(|c| allowed.contains(c));
                let mut proj_map = BTreeMap::new();
                if let Some(classes) = ceiling.projects.get(root)
                    && !classes.is_empty()
                {
                    proj_map.insert(root.clone(), classes.clone());
                }
                InAppProviderCeiling {
                    space_wide: ceiling.space_wide.clone(),
                    projects: proj_map,
                }
            } else if space_id == effective.primary_space
                && ceiling.space_wide.is_none()
                && let Some(primary_proj) = effective
                    .primary_project
                    .as_ref()
                    .filter(|p| p.space_id == space_id)
            {
                let allowed = ceiling.classes_for_project(Some(&primary_proj.folder_id));
                narrowed.read_classes.retain(|c| allowed.contains(c));
                let mut proj_map = BTreeMap::new();
                if !allowed.is_empty() {
                    narrowed.project_root = Some(primary_proj.folder_id.clone());
                    if can_derive_space_skills {
                        self.provider_derived_project_spaces
                            .insert(space_id.clone());
                    }
                    proj_map.insert(primary_proj.folder_id.clone(), allowed);
                }
                InAppProviderCeiling {
                    space_wide: None,
                    projects: proj_map,
                }
            } else if pin_single_project
                && ceiling.space_wide.is_none()
                && ceiling.projects.len() == 1
            {
                let (only_project, allowed) = ceiling.projects.iter().next().expect("single");
                narrowed.read_classes.retain(|c| allowed.contains(c));
                if !allowed.is_empty() {
                    narrowed.project_root = Some(only_project.clone());
                    if can_derive_space_skills {
                        self.provider_derived_project_spaces
                            .insert(space_id.clone());
                    }
                }
                ceiling
            } else {
                let allowed = ceiling.union_classes();
                narrowed.read_classes.retain(|c| allowed.contains(c));
                ceiling
            };
            narrowed.read_classes.remove(&DocClass::EncryptedNote);
            let ceiling_empty = effective_ceiling.is_empty();
            if drop_empty_spaces
                && (ceiling_empty
                    || (narrowed.read_classes.is_empty() && narrowed.write_classes.is_empty()))
            {
                continue;
            }
            if !ceiling_empty {
                pruned_ceilings.insert(space_id.clone(), effective_ceiling);
            }
            next_spaces.insert(space_id, narrowed);
        }
        effective.spaces = pruned_ceilings;
        if let Some(primary_grant) = next_spaces.get(&effective.primary_space) {
            let derived_primary = match effective.spaces.get(&effective.primary_space) {
                None => BTreeSet::new(),
                Some(primary_ceiling) => {
                    let effective_proj = effective
                        .primary_project
                        .as_ref()
                        .filter(|p| p.space_id == effective.primary_space)
                        .map(|p| &p.folder_id)
                        .or(primary_grant.project_root.as_ref());
                    let mut classes = if let Some(proj) = effective_proj {
                        primary_ceiling.classes_for_project(Some(proj))
                    } else if let Some(wide) = &primary_ceiling.space_wide {
                        wide.clone()
                    } else {
                        primary_ceiling.union_classes()
                    };
                    classes.retain(|c| {
                        *c != DocClass::EncryptedNote && primary_grant.read_classes.contains(c)
                    });
                    classes
                }
            };
            effective
                .primary_classes
                .retain(|c| derived_primary.contains(c));
        }
        if let Some((inst_id, mut inst_grant)) = instance_entry
            && effective.primary_classes.contains(&DocClass::Skill)
            && inst_grant.read_classes.contains(&DocClass::Skill)
        {
            inst_grant.read_classes.retain(|c| *c == DocClass::Skill);
            inst_grant.write_classes.retain(|c| *c == DocClass::Skill);
            next_spaces.insert(inst_id, inst_grant);
        }
        self.spaces = next_spaces;
        self.provider_derived_project_spaces
            .retain(|space_id| self.spaces.contains_key(space_id));
        self.ability_write = self.ability_write && Self::has_writable_space(&self.spaces);
        self.in_app_provider = Some(effective);
    }

    fn reconcile_in_app_provider(
        &mut self,
        drop_empty_spaces: bool,
        pin_single_project: bool,
        require_primary_space: bool,
    ) -> DomainResult<()> {
        if let Some(scope) = self.in_app_provider.as_deref()
            && require_primary_space
            && scope
                .primary_project
                .as_ref()
                .is_some_and(|p| p.space_id != scope.primary_space)
        {
            return Err(DomainError::validation(
                ValidationReason::ProviderConsentRequired,
            ));
        }
        self.reconcile_in_app_provider_infallible(drop_empty_spaces, pin_single_project);
        if require_primary_space
            && let Some(scope) = self.in_app_provider.as_deref()
            && (!self.spaces.contains_key(&scope.primary_space)
                || !scope.spaces.contains_key(&scope.primary_space)
                || scope.primary_classes.is_empty())
        {
            return Err(DomainError::validation(
                ValidationReason::ProviderConsentRequired,
            ));
        }
        Ok(())
    }

    /// Monotonically narrow this context for an active in-app model provider
    /// using consent ceilings computed by Control in one read transaction.
    pub fn for_in_app_provider(&self, scope: InAppProviderScope) -> DomainResult<Self> {
        let mut effective = match &self.in_app_provider {
            Some(existing) => existing.intersect(&scope)?,
            None => scope,
        };
        effective.sanitize();
        if !self.spaces.contains_key(&effective.primary_space)
            || !effective.spaces.contains_key(&effective.primary_space)
        {
            return Err(DomainError::validation(
                ValidationReason::ProviderConsentRequired,
            ));
        }
        let before_len = self.spaces.len();
        let mut narrowed = Self {
            human_management: false,
            ability_write: false,
            in_app_provider: Some(Box::new(effective)),
            ..self.clone()
        };
        narrowed.reconcile_in_app_provider(true, true, true)?;
        narrowed.spaces_narrowed = self.spaces_narrowed || narrowed.spaces.len() < before_len;
        narrowed.explicit_project_pinned = self.explicit_project_pinned
            || Self::has_explicit_project_pin(
                &narrowed.spaces,
                narrowed.instance_space.as_ref(),
                &narrowed.provider_derived_project_spaces,
            );
        Ok(narrowed)
    }
    /// Monotonically mark this context as space-narrowed so downstream
    /// account-wide management endpoints cannot widen its Space set.
    pub fn mark_spaces_narrowed(mut self) -> Self {
        self.spaces_narrowed = true;
        self
    }
    /// Monotonically narrow one Space grant's readable document classes (never widens).
    pub fn restrict_read_classes(
        &self,
        space: &SpaceId,
        allowed: &BTreeSet<DocClass>,
    ) -> DomainResult<Self> {
        let mut grant = self
            .spaces
            .get(space)
            .ok_or(DomainError::ResourceNotFound)?
            .clone();
        grant.read_classes.retain(|class| allowed.contains(class));
        let mut spaces = self.spaces.clone();
        spaces.insert(space.clone(), grant);
        let mut narrowed = Self {
            spaces,
            ..self.clone()
        };
        narrowed.reconcile_in_app_provider_infallible(false, false);
        Ok(narrowed)
    }

    /// Derive a read-only preflight context with a detached `BranchTaint`
    /// initialized from the caller's current taint state (never clearing
    /// pre-existing taint and stripping all write/management privileges).
    /// Callers MUST still enforce `ClassEgressFence` / `authorize_read` /
    /// `authorize_folder_read` on the live `EngineAuthContext` for every
    /// item actually admitted into a response.
    pub fn with_preflight_taint(&self) -> Self {
        let taint = BranchTaint::default();
        if self.taint.is_tainted() {
            taint.mark_external_read();
        }
        let mut spaces = self.spaces.clone();
        for grant in spaces.values_mut() {
            grant.role = SpaceRole::Viewer;
            grant.write_classes.clear();
        }
        Self {
            spaces,
            human_management: false,
            ability_write: false,
            taint,
            ..self.clone()
        }
    }

    /// Clone this auth context with a detached `BranchTaint` initialized from
    /// the caller's current taint state, preserving all grants and rights.
    /// Tool boundaries use this to stage cross-space taint and commit it back
    /// to the caller's `BranchTaint` only when a call succeeds or crosses an
    /// irreversible probing boundary.
    pub fn with_staged_taint(&self) -> Self {
        let taint = BranchTaint::default();
        if self.taint.is_tainted() {
            taint.mark_external_read();
        }
        Self {
            taint,
            ..self.clone()
        }
    }

    /// Narrow readable/writable spaces to the intersection with `allowed`.
    pub fn restrict_to_spaces(&self, allowed: &BTreeSet<SpaceId>) -> Self {
        let mut spaces = self.spaces.clone();
        spaces.retain(|space_id, _| allowed.contains(space_id));
        let ability_write = self.ability_write && Self::has_writable_space(&spaces);
        let mut narrowed = Self {
            spaces,
            spaces_narrowed: true,
            ability_write,
            ..self.clone()
        };
        narrowed.reconcile_in_app_provider_infallible(false, false);
        narrowed
    }

    pub fn is_space_narrowed(&self) -> bool {
        self.spaces_narrowed
    }

    /// Monotonically true once this context (or an ancestor before narrowing)
    /// carried an explicit non-provider-derived `project_root` on any
    /// non-Instance Space.
    pub fn is_explicitly_project_pinned(&self) -> bool {
        self.explicit_project_pinned
            || Self::has_explicit_project_pin(
                &self.spaces,
                self.instance_space.as_ref(),
                &self.provider_derived_project_spaces,
            )
    }

    /// Authoritative check for whether this caller may discover or read a
    /// shipped system ability by name. Under `InAppProvider`, requires
    /// `DocClass::Skill` in `primary_classes`; for a `Keeper`, requires the
    /// ability to be pinned in `readonly_system_abilities`.
    pub fn can_view_system_ability(&self, name: &str) -> bool {
        if self.is_search_indexing() {
            return false;
        }
        if let Some(iap) = self.in_app_provider.as_deref()
            && !iap.primary_classes.contains(&DocClass::Skill)
        {
            return false;
        }
        match self.kind {
            PrincipalKind::Keeper(_) => self.readonly_system_abilities().contains(name),
            _ => self
                .spaces
                .values()
                .any(|grant| grant.read_classes.contains(&DocClass::Skill)),
        }
    }

    /// Whether this caller may discover any shipped system ability at all.
    pub fn can_view_any_system_ability(&self) -> bool {
        if self.is_search_indexing() {
            return false;
        }
        if let Some(iap) = self.in_app_provider.as_deref()
            && !iap.primary_classes.contains(&DocClass::Skill)
        {
            return false;
        }
        match self.kind {
            PrincipalKind::Keeper(_) => !self.readonly_system_abilities().is_empty(),
            _ => self
                .spaces
                .values()
                .any(|grant| grant.read_classes.contains(&DocClass::Skill)),
        }
    }

    /// Readable document classes in `space` at the exact requested scope
    /// (`project = None` means Space-wide; `project = Some(p)` means inside `p`),
    /// enforcing both `grant.project_root` and any per-project `InAppProviderCeiling`.
    pub fn readable_classes_for_project(
        &self,
        space: &SpaceId,
        project: Option<&FolderId>,
    ) -> BTreeSet<DocClass> {
        let Some(grant) = self.spaces.get(space) else {
            return BTreeSet::new();
        };
        if let Some(root) = &grant.project_root
            && project != Some(root)
        {
            return BTreeSet::new();
        }
        if let Some(iap) = self.in_app_provider.as_deref() {
            if self.is_instance_space(space) {
                return if iap.primary_classes.contains(&DocClass::Skill)
                    && grant.read_classes.contains(&DocClass::Skill)
                {
                    BTreeSet::from([DocClass::Skill])
                } else {
                    BTreeSet::new()
                };
            }
            let Some(ceiling) = iap.spaces.get(space) else {
                return BTreeSet::new();
            };
            let allowed = ceiling.classes_for_project(project);
            return grant
                .read_classes
                .iter()
                .copied()
                .filter(|c| *c != DocClass::EncryptedNote && allowed.contains(c))
                .collect();
        }
        grant.read_classes.clone()
    }

    fn narrow(&self, requested: BTreeMap<SpaceId, SpaceGrant>) -> DomainResult<Self> {
        if self.proposal_read {
            return Err(DomainError::AccessDenied);
        }
        let mut spaces = BTreeMap::new();
        let mut provider_derived_project_spaces = self.provider_derived_project_spaces.clone();
        for (id, wanted) in requested {
            let parent = self.spaces.get(&id).ok_or(DomainError::ResourceNotFound)?;
            if parent.project_root.is_some() && wanted.project_root != parent.project_root {
                return Err(DomainError::validation(ValidationReason::ScopeMismatch));
            }
            if parent.project_root.is_none() && wanted.project_root.is_some() {
                provider_derived_project_spaces.remove(&id);
            }
            let role = match (parent.role, wanted.role) {
                (SpaceRole::Viewer, _) | (_, SpaceRole::Viewer) => SpaceRole::Viewer,
                (SpaceRole::Editor, _) | (_, SpaceRole::Editor) => SpaceRole::Editor,
                _ => SpaceRole::Owner,
            };
            spaces.insert(
                id,
                SpaceGrant {
                    role,
                    read_classes: parent
                        .read_classes
                        .intersection(&wanted.read_classes)
                        .copied()
                        .collect(),
                    write_classes: parent
                        .write_classes
                        .intersection(&wanted.write_classes)
                        .copied()
                        .collect(),
                    project_root: wanted.project_root,
                },
            );
        }
        provider_derived_project_spaces.retain(|id| spaces.contains_key(id));
        let spaces_narrowed = self.spaces_narrowed || spaces.len() < self.spaces.len();
        let explicit_project_pinned = self.explicit_project_pinned
            || Self::has_explicit_project_pin(
                &spaces,
                self.instance_space.as_ref(),
                &provider_derived_project_spaces,
            );
        let mut narrowed = Self {
            spaces,
            spaces_narrowed,
            explicit_project_pinned,
            human_management: false,
            ability_write: false,
            bearer_scope: self.bearer_scope,
            provider_derived_project_spaces,
            ..self.clone()
        };
        narrowed.reconcile_in_app_provider_infallible(false, false);
        Ok(narrowed)
    }
    pub fn principal(&self) -> &PrincipalId {
        &self.principal
    }
    pub fn is_provider_derived_project_space(&self, space: &SpaceId) -> bool {
        self.in_app_provider.is_some() && self.provider_derived_project_spaces.contains(space)
    }
    /// Pure Space-level `.abilities/` `Skill` gate shared across canonical reads,
    /// SQLite fast paths, and projection live/historical cuts.
    pub fn provider_space_abilities_gate(&self, space: &Space) -> ProviderSpaceAbilitiesGate {
        let Some(scope) = self.in_app_provider.as_deref() else {
            return ProviderSpaceAbilitiesGate::Allowed;
        };
        let Some(grant) = self.spaces.get(&space.id) else {
            return ProviderSpaceAbilitiesGate::Denied;
        };
        if !grant.read_classes.contains(&DocClass::Skill) {
            return ProviderSpaceAbilitiesGate::Denied;
        }
        if space.kind == SpaceKind::Instance {
            return if scope.primary_classes.contains(&DocClass::Skill) {
                ProviderSpaceAbilitiesGate::Allowed
            } else {
                ProviderSpaceAbilitiesGate::Denied
            };
        }
        let Some(ceiling) = scope.spaces.get(&space.id) else {
            return ProviderSpaceAbilitiesGate::Denied;
        };
        if ceiling
            .space_wide
            .as_ref()
            .is_some_and(|classes| classes.contains(&DocClass::Skill))
        {
            return ProviderSpaceAbilitiesGate::Allowed;
        }
        let candidates: Vec<FolderId> = if let Some(root) = &grant.project_root {
            ceiling
                .projects
                .get(root)
                .filter(|classes| classes.contains(&DocClass::Skill))
                .map(|_| vec![root.clone()])
                .unwrap_or_default()
        } else {
            ceiling
                .projects
                .iter()
                .filter(|(_, classes)| classes.contains(&DocClass::Skill))
                .map(|(project, _)| project.clone())
                .collect()
        };
        if candidates.is_empty() {
            ProviderSpaceAbilitiesGate::Denied
        } else {
            ProviderSpaceAbilitiesGate::NeedsActiveRootProject(candidates)
        }
    }
    /// Returns true when the caller holds non-empty readable access across the
    /// whole Space (not pinned to a single project and, under `InAppProvider`,
    /// holding Space-wide class overlap with `grant.read_classes`).
    pub fn can_access_space_wide(&self, space: &SpaceId) -> bool {
        let Some(grant) = self.spaces.get(space) else {
            return false;
        };
        if grant.read_classes.is_empty() || grant.project_root.is_some() {
            return false;
        }
        match self.in_app_provider.as_deref() {
            None => true,
            Some(iap) => {
                if self.is_instance_space(space) {
                    iap.primary_classes.contains(&DocClass::Skill)
                        && grant.read_classes.contains(&DocClass::Skill)
                } else {
                    iap.spaces
                        .get(space)
                        .is_some_and(|c| c.has_space_wide_overlap(&grant.read_classes))
                }
            }
        }
    }
    /// Returns true when the caller holds non-empty readable access to `project`
    /// in `space` (honoring `grant.project_root` and `InAppProviderCeiling`
    /// overlap with `grant.read_classes`).
    pub fn can_access_project(&self, space: &SpaceId, project: &FolderId) -> bool {
        if self.is_instance_space(space) {
            return false;
        }
        let Some(grant) = self.spaces.get(space) else {
            return false;
        };
        if grant.read_classes.is_empty()
            || grant
                .project_root
                .as_ref()
                .is_some_and(|root| root != project)
        {
            return false;
        }
        match self.in_app_provider.as_deref() {
            None => true,
            Some(iap) => iap
                .spaces
                .get(space)
                .is_some_and(|c| c.has_project_overlap(Some(project), &grant.read_classes)),
        }
    }
    /// Returns the list of allowed project IDs when `space` is confined to a
    /// project subset (via `grant.project_root` or a project-only
    /// `InAppProviderCeiling`), or `None` when Space-wide read access holds.
    /// Returns `Some(vec![])` when the caller has no readable access to `space`.
    pub fn confined_projects_in_space(&self, space: &SpaceId) -> Option<Vec<FolderId>> {
        let Some(grant) = self.spaces.get(space) else {
            return Some(Vec::new());
        };
        if grant.read_classes.is_empty() {
            return Some(Vec::new());
        }
        if let Some(root) = &grant.project_root {
            return if self.can_access_project(space, root) {
                Some(vec![root.clone()])
            } else {
                Some(Vec::new())
            };
        }
        if let Some(iap) = self.in_app_provider.as_deref() {
            if self.is_instance_space(space) {
                return if iap.primary_classes.contains(&DocClass::Skill)
                    && grant.read_classes.contains(&DocClass::Skill)
                {
                    None
                } else {
                    Some(Vec::new())
                };
            }
            let Some(ceiling) = iap.spaces.get(space) else {
                return Some(Vec::new());
            };
            if ceiling.has_space_wide_overlap(&grant.read_classes) {
                return None;
            }
            let allowed = ceiling
                .projects
                .iter()
                .filter(|(_, classes)| {
                    classes
                        .iter()
                        .any(|c| *c != DocClass::EncryptedNote && grant.read_classes.contains(c))
                })
                .map(|(id, _)| id.clone())
                .collect();
            return Some(allowed);
        }
        None
    }
    /// Retain the credential and its existing ceilings in one admitted Space.
    pub fn restrict_to_space(&self, space: &SpaceId) -> DomainResult<Self> {
        let grant = self
            .spaces
            .get(space)
            .ok_or(DomainError::ResourceNotFound)?;
        let mut scoped = self.clone();
        let mut spaces = BTreeMap::from([(space.clone(), grant.clone())]);
        if let Some((inst_id, inst_grant)) = self.readonly_instance_grant()
            && &inst_id != space
        {
            spaces.insert(inst_id, inst_grant);
        }
        scoped.spaces = spaces;
        scoped
            .provider_derived_project_spaces
            .retain(|id| scoped.spaces.contains_key(id));
        scoped.spaces_narrowed = true;
        scoped.ability_write &= Self::has_writable_space(&scoped.spaces);
        scoped.reconcile_in_app_provider_infallible(false, false);
        Ok(scoped)
    }
    /// The authentication owner supplies freshly verified durable authority.
    /// Keep the caller's delegation, project pin, taint and write-Space pin while
    /// intersecting current permissions; refreshing cannot widen an old context.
    pub fn intersect_current(&self, current: &Self) -> DomainResult<Self> {
        if self.principal != current.principal
            || self.grant != current.grant
            || self.credential != current.credential
            || self.credential.is_none()
            || self.keeper_log() != current.keeper_log()
            || (self.kind == PrincipalKind::SearchIndexing)
                != (current.kind == PrincipalKind::SearchIndexing)
        {
            return Err(DomainError::AuthenticationFailed);
        }
        let requested = current
            .spaces
            .iter()
            .filter_map(|(id, fresh)| {
                let old = self.spaces.get(id)?;
                if let (Some(old_root), Some(fresh_root)) = (&old.project_root, &fresh.project_root)
                    && old_root != fresh_root
                {
                    return None;
                }
                let mut wanted = fresh.clone();
                wanted.project_root = old.project_root.clone().or(wanted.project_root);
                Some((id.clone(), wanted))
            })
            .collect();
        let mut result = self.narrow(requested)?;
        result.instance_space = match (&self.instance_space, &current.instance_space) {
            (Some(a), Some(b)) if a == b => Some(a.clone()),
            _ => None,
        };
        result.in_app_provider = match (&self.in_app_provider, &current.in_app_provider) {
            (Some(a), Some(b)) => Some(Box::new(a.intersect(b)?)),
            (Some(a), None) => Some(a.clone()),
            (None, Some(b)) => Some(b.clone()),
            (None, None) => None,
        };
        result.provider_derived_project_spaces.retain(|space_id| {
            result.spaces.contains_key(space_id)
                && !current.spaces.get(space_id).is_some_and(|fresh| {
                    fresh.project_root.is_some()
                        && !current.provider_derived_project_spaces.contains(space_id)
                })
        });
        if current.chat_audience == Some(ChatAudience::Shared) {
            result.chat_audience = Some(ChatAudience::Shared);
            for grant in result.spaces.values_mut() {
                grant.read_classes.remove(&DocClass::Profile);
                grant.write_classes.remove(&DocClass::Profile);
            }
        }
        if let Some(scope) = result.in_app_provider.as_deref_mut() {
            let had_primary = self.spaces.contains_key(&scope.primary_space);
            let cur_primary = current.spaces.get(&scope.primary_space).ok_or_else(|| {
                DomainError::validation(ValidationReason::ProviderConsentRequired)
            })?;
            let shared_audience = result.chat_audience == Some(ChatAudience::Shared);
            if let (Some(req_proj), Some(cur_root)) =
                (&scope.primary_project, &cur_primary.project_root)
                && &req_proj.folder_id != cur_root
            {
                scope.primary_classes.clear();
            } else {
                scope.primary_classes.retain(|c| {
                    *c != DocClass::EncryptedNote
                        && (!shared_audience || *c != DocClass::Profile)
                        && cur_primary.read_classes.contains(c)
                });
            }
            if scope.primary_classes.is_empty() {
                return Err(DomainError::validation(
                    ValidationReason::ProviderConsentRequired,
                ));
            }
            result.reconcile_in_app_provider(true, false, had_primary)?;
            result.spaces_narrowed =
                result.spaces_narrowed || result.spaces.len() < self.spaces.len();
        }
        result.explicit_project_pinned = self.explicit_project_pinned
            || current.explicit_project_pinned
            || Self::has_explicit_project_pin(
                &result.spaces,
                result.instance_space.as_ref(),
                &result.provider_derived_project_spaces,
            );
        if matches!(self.kind, PrincipalKind::Keeper(_)) || self.keeper_log().is_some() {
            result.keeper = Some(Box::new(KeeperAuthScope {
                readonly_abilities: self
                    .readonly_abilities()
                    .intersection(current.readonly_abilities())
                    .cloned()
                    .collect(),
                readonly_system_abilities: self
                    .readonly_system_abilities()
                    .intersection(current.readonly_system_abilities())
                    .cloned()
                    .collect(),
                readonly_abilities_in_project_only: self.readonly_abilities_in_project_only()
                    || current.readonly_abilities_in_project_only(),
                keeper_log: self.keeper_log().cloned(),
            }));
        }
        result.spaces_narrowed = self.spaces_narrowed
            || current.spaces_narrowed
            || result.spaces.len() < current.spaces.len();
        result.human_management = self.human_management()
            && current.human_management()
            && result.in_app_provider.is_none();
        result.bearer_scope = match (self.bearer_scope, current.bearer_scope) {
            (Some(BearerScope::Read), _) | (_, Some(BearerScope::Read)) => Some(BearerScope::Read),
            (Some(BearerScope::Write), Some(BearerScope::Write)) => Some(BearerScope::Write),
            (None, Some(BearerScope::Write)) => Some(BearerScope::Write),
            (Some(BearerScope::Write), None) => Some(BearerScope::Read),
            (None, None) => None,
        };
        result.ability_write = self.has_cap(Cap::AbilityWrite)
            && current.has_cap(Cap::AbilityWrite)
            && result.in_app_provider.is_none()
            && (result.human_management
                || (result.bearer_scope == Some(BearerScope::Write)
                    && Self::has_writable_space(&result.spaces)));
        result.observed_versions.principal = self
            .observed_versions
            .principal
            .max(current.observed_versions.principal);
        result.observed_versions.schedule = self
            .observed_versions
            .schedule
            .max(current.observed_versions.schedule);
        let mut merged_spaces = BTreeMap::new();
        for space_id in result.spaces.keys() {
            let old = self
                .observed_versions
                .spaces
                .get(space_id)
                .copied()
                .unwrap_or_default();
            let fresh = current
                .observed_versions
                .spaces
                .get(space_id)
                .copied()
                .unwrap_or_default();
            merged_spaces.insert(space_id.clone(), (old.0.max(fresh.0), old.1.max(fresh.1)));
        }
        result.observed_versions.spaces = merged_spaces;
        Ok(result)
    }
    pub fn chat_audience(&self) -> Option<ChatAudience> {
        self.chat_audience
    }
    pub fn chat_episode(&self) -> Option<&EpisodeId> {
        self.chat_episode.as_ref()
    }
    /// Bind an `AgentRun` context to the exact chat-thread episode opened by
    /// the supervisor so Shared-Space runs can only read their own episode.
    pub fn with_chat_episode(mut self, episode: EpisodeId) -> Self {
        if matches!(self.kind, PrincipalKind::AgentRun(_)) && self.chat_episode.is_none() {
            self.chat_episode = Some(episode);
        }
        self
    }
    pub fn grant(&self) -> &GrantId {
        &self.grant
    }
    pub fn credential(&self) -> Option<&AuthenticatedCredential> {
        self.credential.as_ref()
    }
    /// The authenticated scope is independent of the number of live memberships.
    pub fn bearer_scope(&self) -> Option<BearerScope> {
        self.bearer_scope
    }
    pub fn kind(&self) -> &PrincipalKind {
        &self.kind
    }
    pub fn readonly_abilities(&self) -> &BTreeSet<NoteRef> {
        self.keeper
            .as_deref()
            .map_or(&EMPTY_NOTE_ABILITIES, |k| &k.readonly_abilities)
    }
    pub fn readonly_system_abilities(&self) -> &BTreeSet<String> {
        self.keeper
            .as_deref()
            .map_or(&EMPTY_SYSTEM_ABILITIES, |k| &k.readonly_system_abilities)
    }
    pub fn has_readonly_abilities_in_space(&self, space: &SpaceId) -> bool {
        self.readonly_abilities()
            .iter()
            .any(|note| &note.space_id == space)
    }
    pub fn readonly_abilities_in_project_only(&self) -> bool {
        self.keeper
            .as_deref()
            .is_some_and(|k| k.readonly_abilities_in_project_only)
    }
    pub fn instance_space(&self) -> Option<&SpaceId> {
        self.instance_space.as_ref()
    }
    pub fn is_instance_space(&self, space: &SpaceId) -> bool {
        self.instance_space.as_ref() == Some(space)
    }
    pub fn in_app_provider(&self) -> Option<&InAppProviderScope> {
        self.in_app_provider.as_deref()
    }
    pub fn keeper_log(&self) -> Option<&ChatThreadId> {
        self.keeper.as_deref().and_then(|k| k.keeper_log.as_ref())
    }
    /// Bind the log from a verified schedule-run record at the control boundary.
    pub fn with_verified_keeper_log(mut self, thread: ChatThreadId) -> DomainResult<Self> {
        if !matches!(
            (&self.kind, self.credential()),
            (PrincipalKind::Keeper(run), Some(AuthenticatedCredential::ScheduledRun { run: verified, .. }))
                if run == verified
        ) || self
            .keeper_log()
            .is_some_and(|existing| existing != &thread)
        {
            return Err(DomainError::AuthenticationFailed);
        }
        self.keeper
            .get_or_insert_with(|| Box::new(KeeperAuthScope::default()))
            .keeper_log = Some(thread);
        Ok(self)
    }
    pub fn spaces(&self) -> &BTreeMap<SpaceId, SpaceGrant> {
        &self.spaces
    }
    /// Scope a live actor's revocation identity to these admitted Spaces,
    /// carrying each selector's observed monotonic authority version.
    pub fn selectors_for_revocation<'a>(
        &self,
        spaces: impl IntoIterator<Item = &'a SpaceId>,
    ) -> DomainResult<Vec<VersionedSelector>> {
        let mut selectors = BTreeMap::from([
            (
                RevocationSelector::Principal(self.principal.clone()),
                self.observed_versions.principal,
            ),
            (RevocationSelector::Grant(self.grant.clone()), 0),
        ]);
        match self.credential().ok_or(DomainError::AuthenticationFailed)? {
            AuthenticatedCredential::Session(id) => {
                selectors.insert(RevocationSelector::Session(id.clone()), 0);
            }
            AuthenticatedCredential::OAuth {
                token,
                grant,
                family,
            } => {
                selectors.insert(RevocationSelector::OAuthAccess(token.clone()), 0);
                selectors.insert(RevocationSelector::OAuthGrant(grant.clone()), 0);
                if let Some(family) = family {
                    selectors.insert(RevocationSelector::OAuthFamily(family.clone()), 0);
                }
            }
            AuthenticatedCredential::ScheduledRun { schedule, run, .. } => {
                selectors.insert(
                    RevocationSelector::Schedule(schedule.clone()),
                    self.observed_versions.schedule,
                );
                selectors.insert(RevocationSelector::ScheduledRun(run.clone()), 0);
            }
            AuthenticatedCredential::Pat(_)
            | AuthenticatedCredential::SearchIndexing { .. }
            | AuthenticatedCredential::TrustedNone => (),
        }
        if let (PrincipalKind::AgentRun(run) | PrincipalKind::Keeper(run), Some(space)) =
            (self.kind(), self.pinned_write_space())
        {
            selectors.insert(
                RevocationSelector::AgentRun {
                    space: space.clone(),
                    run: run.clone(),
                },
                0,
            );
        }
        for space in spaces {
            if !self.spaces.contains_key(space) {
                return Err(DomainError::ResourceNotFound);
            }
            let epoch = self.space_admission_epoch(space);
            selectors.insert(RevocationSelector::Space(space.clone()), epoch);
            selectors.insert(
                RevocationSelector::Membership {
                    space: space.clone(),
                    principal: self.principal.clone(),
                },
                epoch,
            );
        }
        Ok(selectors
            .into_iter()
            .map(|(selector, observed_version)| VersionedSelector::new(selector, observed_version))
            .collect())
    }
    pub fn pinned_write_space(&self) -> Option<&SpaceId> {
        self.write_space.as_ref()
    }
    /// A remote query uses the caller's active Space and cannot carry external reads.
    pub fn authorize_remote_embedding_query(&self, space: &SpaceId) -> DomainResult<()> {
        if self.taint.is_tainted() {
            return Err(DomainError::CrossSpaceTainted);
        }
        if self.write_space.as_ref().is_some_and(|pin| pin != space) {
            return Err(DomainError::AccessDenied);
        }
        Ok(())
    }
    pub fn taint(&self) -> &BranchTaint {
        &self.taint
    }
    pub fn human_management(&self) -> bool {
        !self.is_search_indexing()
            && self.in_app_provider.is_none()
            && self.human_management
            && self.kind == PrincipalKind::DirectHuman
    }
    pub fn authorize_human_management(&self) -> DomainResult<()> {
        if !self.human_management() {
            return Err(DomainError::AccessDenied);
        }
        if self.taint.is_tainted() {
            return Err(DomainError::CrossSpaceTainted);
        }
        Ok(())
    }
    /// Check trusted interactive input before re-reading its live credential.
    pub fn authorize_proposal_confirmation(&self) -> DomainResult<()> {
        if !self.human_management() {
            return Err(DomainError::AccessDenied);
        }
        if !matches!(
            self.credential(),
            Some(AuthenticatedCredential::Session(_) | AuthenticatedCredential::TrustedNone)
        ) {
            return Err(DomainError::AuthenticationFailed);
        }
        if self.taint.is_tainted() {
            return Err(DomainError::CrossSpaceTainted);
        }
        Ok(())
    }

    /// Authentication owner only. Each confirmation context starts with the
    /// latch of a separately verified human, while retaining the input ceiling.
    pub fn for_proposal_human(
        prior: &Self,
        live: VerifiedHuman,
        access: ProposalHumanAccess,
    ) -> DomainResult<Self> {
        prior.authorize_proposal_confirmation()?;
        let mut fresh = Self::for_human(live);
        fresh.authorize_proposal_confirmation()?;
        let narrowed = prior.intersect_current(&fresh)?;
        fresh.spaces = narrowed.spaces;
        fresh.instance_space = narrowed.instance_space;
        fresh.spaces_narrowed = narrowed.spaces_narrowed;
        fresh.explicit_project_pinned = narrowed.explicit_project_pinned;
        fresh.write_space = narrowed.write_space;
        fresh.observed_versions = narrowed.observed_versions;
        fresh.ability_write = false;
        fresh.in_app_provider = narrowed.in_app_provider;
        fresh.provider_derived_project_spaces = narrowed.provider_derived_project_spaces;
        if access == ProposalHumanAccess::ReadOnly {
            fresh.human_management = false;
            fresh.proposal_read = true;
            for grant in fresh.spaces.values_mut() {
                grant.role = SpaceRole::Viewer;
                grant.write_classes.clear();
            }
        }
        Ok(fresh)
    }

    /// Dedicated read authority for the canonical proposal witness.
    pub fn authorize_proposal_read(&self) -> DomainResult<()> {
        if self.kind == PrincipalKind::DirectHuman && self.proposal_read {
            Ok(())
        } else {
            Err(DomainError::ResourceNotFound)
        }
    }
    pub fn has_cap(&self, cap: Cap) -> bool {
        match cap {
            Cap::AbilityWrite => {
                !self.is_search_indexing()
                    && self.in_app_provider.is_none()
                    && self.ability_write
                    && matches!(
                        self.kind,
                        PrincipalKind::DirectHuman
                            | PrincipalKind::Pat
                            | PrincipalKind::OAuth { .. }
                    )
            }
        }
    }
    pub fn authorize_ability_mutation(&self) -> DomainResult<()> {
        if self.has_cap(Cap::AbilityWrite) {
            Ok(())
        } else {
            Err(DomainError::AbilityWriteForbidden)
        }
    }
    /// Metadata visibility check that never mutates shared branch taint.
    /// Content reading and provider egress must still call `authorize_folder_read`.
    pub fn can_view_folder(
        &self,
        space: &Space,
        folder: &FolderId,
        ancestors: &[FolderId],
    ) -> DomainResult<()> {
        let grant = self
            .spaces
            .get(&space.id)
            .ok_or(DomainError::ResourceNotFound)?;
        if space.lifecycle != SpaceLifecycle::Active
            || grant.read_classes.is_empty()
            || grant
                .project_root
                .as_ref()
                .is_some_and(|root| root != folder && !ancestors.contains(root))
        {
            return Err(DomainError::ResourceNotFound);
        }
        if let Some(scope) = self.in_app_provider.as_deref() {
            if space.kind == SpaceKind::Instance {
                if !scope.primary_classes.contains(&DocClass::Skill)
                    || !grant.read_classes.contains(&DocClass::Skill)
                {
                    return Err(DomainError::ResourceNotFound);
                }
            } else {
                let ceiling = scope
                    .spaces
                    .get(&space.id)
                    .ok_or(DomainError::ResourceNotFound)?;
                if !ceiling.allows_folder_for_classes(folder, ancestors, &grant.read_classes) {
                    return Err(DomainError::ResourceNotFound);
                }
            }
        }
        Ok(())
    }
    /// Metadata visibility check that never mutates shared branch taint.
    /// Content reading and provider egress must still call `authorize_read`.
    pub fn can_view_resource(&self, resource: &ResourceFacts) -> DomainResult<()> {
        let grant = self
            .spaces
            .get(&resource.space.id)
            .ok_or(DomainError::ResourceNotFound)?;
        if resource.space.lifecycle != SpaceLifecycle::Active
            || !grant.read_classes.contains(&resource.class)
            || (resource.space.kind == SpaceKind::Instance && resource.class != DocClass::Skill)
        {
            return Err(DomainError::ResourceNotFound);
        }
        let is_pinned_ability = resource.note.as_ref().is_some_and(|note_id| {
            self.readonly_abilities().contains(&NoteRef {
                space_id: resource.space.id.clone(),
                note_id: note_id.clone(),
            })
        });
        if matches!(self.kind, PrincipalKind::Keeper(_))
            && resource.class == DocClass::Skill
            && !is_pinned_ability
        {
            return Err(DomainError::ResourceNotFound);
        }
        if grant
            .project_root
            .as_ref()
            .is_some_and(|root| !resource.ancestor_folders.contains(root))
            && !(is_pinned_ability && !self.readonly_abilities_in_project_only())
            && !(self.is_provider_derived_project_space(&resource.space.id)
                && !matches!(self.kind, PrincipalKind::Keeper(_))
                && !self.readonly_abilities_in_project_only()
                && resource.class == DocClass::Skill
                && resource.project.is_none()
                && resource.in_space_abilities)
        {
            return Err(DomainError::ResourceNotFound);
        }
        if let Some(scope) = self.in_app_provider.as_deref() {
            if resource.space.kind == SpaceKind::Instance {
                if resource.class != DocClass::Skill
                    || !scope.primary_classes.contains(&DocClass::Skill)
                {
                    return Err(DomainError::ResourceNotFound);
                }
            } else {
                let ceiling = scope
                    .spaces
                    .get(&resource.space.id)
                    .ok_or(DomainError::ResourceNotFound)?;
                if !ceiling.allows_resource(resource) {
                    return Err(DomainError::ResourceNotFound);
                }
            }
        }
        Ok(())
    }
    /// Folder metadata has no document class. It still requires a nonempty read
    /// grant and current ancestry, and participates in the same branch taint.
    /// `SpaceKind::Instance` reads are exempt from cross-space branch taint.
    pub fn authorize_folder_read(
        &self,
        space: &Space,
        folder: &FolderId,
        ancestors: &[FolderId],
    ) -> DomainResult<()> {
        self.can_view_folder(space, folder, ancestors)?;
        if space.kind != SpaceKind::Instance
            && self.write_space.as_ref().is_some_and(|id| id != &space.id)
        {
            self.taint.mark_external_read();
        }
        Ok(())
    }
    pub fn authorize_read(&self, resource: &ResourceFacts) -> DomainResult<()> {
        self.can_view_resource(resource)?;
        if resource.space.kind != SpaceKind::Instance
            && self
                .write_space
                .as_ref()
                .is_some_and(|space| space != &resource.space.id)
        {
            self.taint.mark_external_read();
        }
        Ok(())
    }
    /// Candidate filter for the current principal's personal threads, before a
    /// search result supplies a specific thread identity.
    pub fn can_view_own_personal_chat(
        &self,
        space: &Space,
        project: Option<&FolderId>,
        tainted: bool,
    ) -> DomainResult<()> {
        if self.chat_audience == Some(ChatAudience::Shared)
            || matches!(self.kind, PrincipalKind::Keeper(_))
            || self.keeper_log().is_some()
        {
            return Err(DomainError::ResourceNotFound);
        }
        self.can_view_chat(space, project, tainted)
    }

    /// Check thread visibility without marking a candidate as a delivered read.
    pub fn can_view_chat_thread(
        &self,
        space: &Space,
        thread: &ChatThreadId,
        kind: crate::ports::ChatThreadKind,
        owner: &PrincipalId,
        project: Option<&FolderId>,
        tainted: bool,
    ) -> DomainResult<()> {
        use crate::ports::ChatThreadKind;
        if kind != ChatThreadKind::SpaceGroup && owner != &self.principal {
            return Err(DomainError::ResourceNotFound);
        }
        if kind == ChatThreadKind::Personal {
            return self.can_view_own_personal_chat(space, project, tainted);
        }
        if kind == ChatThreadKind::KeeperLog && self.chat_audience == Some(ChatAudience::Shared) {
            return Err(DomainError::ResourceNotFound);
        }
        if (matches!(self.kind, PrincipalKind::Keeper(_)) || self.keeper_log().is_some())
            && (kind != ChatThreadKind::KeeperLog
                || self.keeper_log() != Some(thread)
                || self
                    .spaces
                    .get(&space.id)
                    .and_then(|grant| grant.project_root.as_ref())
                    != project)
        {
            return Err(DomainError::ResourceNotFound);
        }
        self.can_view_chat(space, project, tainted)
    }
    /// Marks branch taint after a chat thread has passed visibility checks and is
    /// actually delivered to the caller.
    pub fn mark_chat_read_taint(&self, space: &Space, tainted: bool) {
        if tainted || self.write_space.as_ref().is_some_and(|id| id != &space.id) {
            self.taint.mark_external_read();
        }
    }
    /// Full chat thread read authorization, enforcing Space membership, Personal
    /// thread ownership, ChatAudience::Shared isolation, project pin and taint.
    pub fn authorize_chat_thread_read(
        &self,
        space: &Space,
        thread: &ChatThreadId,
        kind: crate::ports::ChatThreadKind,
        owner: &PrincipalId,
        project: Option<&FolderId>,
        tainted: bool,
    ) -> DomainResult<()> {
        self.can_view_chat_thread(space, thread, kind, owner, project, tainted)?;
        self.mark_chat_read_taint(space, tainted);
        Ok(())
    }
    /// Chat provenance is separate from document classes. Project-scoped grants
    /// may read only chat transcripts explicitly pinned to their exact project.
    pub fn authorize_chat_read(
        &self,
        space: &Space,
        project: Option<&FolderId>,
        tainted: bool,
    ) -> DomainResult<()> {
        self.can_view_chat(space, project, tainted)?;
        if tainted || self.write_space.as_ref().is_some_and(|id| id != &space.id) {
            self.taint.mark_external_read();
        }
        Ok(())
    }

    /// Chat visibility check for candidate filtering without recording a read.
    pub fn can_view_chat(
        &self,
        space: &Space,
        project: Option<&FolderId>,
        tainted: bool,
    ) -> DomainResult<()> {
        if self.is_search_indexing() || space.kind == SpaceKind::Instance {
            return Err(DomainError::ResourceNotFound);
        }
        let grant = self
            .spaces
            .get(&space.id)
            .ok_or(DomainError::ResourceNotFound)?;
        if space.lifecycle != SpaceLifecycle::Active || grant.read_classes.is_empty() {
            return Err(DomainError::ResourceNotFound);
        }
        if let Some(root) = &grant.project_root
            && project != Some(root)
        {
            return Err(DomainError::ResourceNotFound);
        }
        if tainted && space.kind == SpaceKind::Shared {
            return Err(DomainError::CrossSpaceTainted);
        }
        if let Some(scope) = self.in_app_provider.as_deref() {
            let ceiling = scope
                .spaces
                .get(&space.id)
                .ok_or(DomainError::ResourceNotFound)?;
            if !ceiling.has_project_overlap(project, &grant.read_classes) {
                return Err(DomainError::ResourceNotFound);
            }
        }
        Ok(())
    }
    /// Confines every write, including personal chat, to the run's admitted Space.
    pub fn authorize_write_space_pin(&self, space: &Space) -> DomainResult<()> {
        let grant = self
            .spaces
            .get(&space.id)
            .ok_or(DomainError::ResourceNotFound)?;
        if space.lifecycle != SpaceLifecycle::Active
            || grant.role == SpaceRole::Viewer
            || self.bearer_scope == Some(BearerScope::Read)
            || (matches!(self.kind, PrincipalKind::Pat | PrincipalKind::OAuth { .. })
                && self.bearer_scope != Some(BearerScope::Write))
            || self.is_search_indexing()
            || self
                .write_space
                .as_ref()
                .is_some_and(|pin| pin != &space.id)
        {
            return Err(DomainError::SpaceReadOnly);
        }
        Ok(())
    }

    /// Admission shared by direct document mutations and whole-Space jobs.
    pub fn authorize_space_write(&self, space: &Space) -> DomainResult<()> {
        if self.taint.is_tainted() {
            return Err(DomainError::CrossSpaceTainted);
        }
        self.authorize_write_space_pin(space)
    }

    pub fn authorize_direct_write(
        &self,
        before: &ResourceFacts,
        after: &ResourceFacts,
    ) -> DomainResult<()> {
        for resource in [before, after] {
            let grant = self
                .spaces
                .get(&resource.space.id)
                .ok_or(DomainError::ResourceNotFound)?;
            let is_pinned_ability = resource.note.as_ref().is_some_and(|note_id| {
                self.readonly_abilities().contains(&NoteRef {
                    space_id: resource.space.id.clone(),
                    note_id: note_id.clone(),
                })
            });
            if resource.space.lifecycle == SpaceLifecycle::Active
                && (grant
                    .project_root
                    .as_ref()
                    .is_some_and(|root| !resource.ancestor_folders.contains(root))
                    || (matches!(self.kind, PrincipalKind::Keeper(_))
                        && resource.class == DocClass::Skill
                        && !is_pinned_ability))
            {
                return Err(DomainError::ResourceNotFound);
            }
            self.authorize_space_write(&resource.space)?;
            if resource.folder_write_locked
                || !grant.write_classes.contains(&resource.class)
                || (resource.space.kind == SpaceKind::Instance && resource.class != DocClass::Skill)
            {
                return Err(DomainError::SpaceReadOnly);
            }
            if resource.class == DocClass::Skill {
                self.authorize_ability_mutation()?;
            }
        }
        if before.space.id != after.space.id {
            return Err(DomainError::validation(ValidationReason::ScopeMismatch));
        }
        Ok(())
    }
}

#[cfg(test)]
mod keeper_narrowing_tests {
    use super::*;

    fn sample_human() -> (SpaceId, EngineAuthContext) {
        let space = SpaceId::from_bytes([0x41; 16]);
        let spaces = BTreeMap::from([(
            space.clone(),
            SpaceGrant {
                role: SpaceRole::Owner,
                read_classes: DocClass::all(),
                write_classes: DocClass::all(),
                project_root: None,
            },
        )]);
        let human = VerifiedHuman::attest(
            PrincipalId::from_bytes([0x42; 16]),
            GrantId::from_bytes([0x43; 16]),
            spaces,
            true,
        )
        .with_human_management(true)
        .with_credential(AuthenticatedCredential::Session(AuthSessionId::from_bytes(
            [0x48; 16],
        )));
        (space, EngineAuthContext::for_human(human))
    }

    #[test]
    fn keeper_without_keeper_log_cannot_mint_sub_principals_and_preserves_readonly_abilities() {
        let (space, human) = sample_human();
        let allowed_ability = NoteRef {
            space_id: space.clone(),
            note_id: NoteId::from_bytes([0x44; 16]),
        };
        let dropped_ability = NoteRef {
            space_id: space.clone(),
            note_id: NoteId::from_bytes([0x49; 16]),
        };
        let run = AgentRunId::from_bytes([0x45; 16]);
        let keeper = human
            .for_keeper(
                run.clone(),
                space.clone(),
                None,
                BTreeSet::from([allowed_ability.clone(), dropped_ability]),
            )
            .expect("keeper context");
        assert!(keeper.keeper_log().is_none());

        assert!(matches!(
            keeper.for_agent_run(
                AgentRunId::from_bytes([0x46; 16]),
                space.clone(),
                ChatAudience::Personal,
                keeper.spaces().clone(),
            ),
            Err(DomainError::ValidationFailed { diagnostic })
                if diagnostic.reason == ValidationReason::ScopeMismatch
        ));
        assert!(matches!(
            keeper.for_oauth(GrantId::from_bytes([0x47; 16]), keeper.spaces().clone()),
            Err(DomainError::ValidationFailed { diagnostic })
                if diagnostic.reason == ValidationReason::ScopeMismatch
        ));
        assert!(matches!(
            keeper.for_pat(keeper.spaces().clone()),
            Err(DomainError::ValidationFailed { diagnostic })
                if diagnostic.reason == ValidationReason::ScopeMismatch
        ));

        let live_keeper = human
            .for_keeper(run, space, None, BTreeSet::from([allowed_ability.clone()]))
            .expect("live keeper context");
        let intersected = keeper
            .intersect_current(&live_keeper)
            .expect("intersect keeper");
        assert!(matches!(intersected.kind(), PrincipalKind::Keeper(_)));
        assert_eq!(
            intersected.readonly_abilities(),
            &BTreeSet::from([allowed_ability])
        );
        assert!(intersected.keeper_log().is_none());
    }

    #[test]
    fn shared_agent_run_and_single_space_project_pin_mark_spaces_narrowed() {
        let (space, human) = sample_human();
        assert!(!human.is_space_narrowed());

        let shared = human
            .for_agent_run(
                AgentRunId::from_bytes([0x4A; 16]),
                space.clone(),
                ChatAudience::Shared,
                human.spaces().clone(),
            )
            .expect("shared run");
        assert!(shared.is_space_narrowed());

        let project = FolderRef {
            space_id: space,
            folder_id: FolderId::from_bytes([0x4B; 16]),
        };
        let pinned = human.restrict_to_project(&project).expect("project pin");
        assert!(pinned.is_space_narrowed());
    }
}
