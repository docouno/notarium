//! Pure authorization policy. Only control adapters may attest authentication facts.
//! These types intentionally do not implement Deserialize.
use crate::{
    DomainError, DomainResult,
    classes::DocClass,
    error::ValidationReason,
    ids::*,
    model::{FolderRef, NoteRef},
    ports::{
        AbilityIdentity, AuthorityVersion, BearerScope, ContentJobKind, RevocationSelector,
        VersionedSelector,
    },
};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    fmt,
    sync::{
        Arc,
        atomic::{AtomicU32, Ordering},
    },
};

mod job_delegation;
pub use job_delegation::JobDelegation;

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
#[serde(deny_unknown_fields)]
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

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SpaceGrant {
    pub role: SpaceRole,
    pub read_classes: BTreeSet<DocClass>,
    pub write_classes: BTreeSet<DocClass>,
    /// An exact project identity. A project on the Space root is still a pin.
    pub project_root: Option<FolderId>,
}

impl SpaceGrant {
    fn allows_project(&self, project: Option<&FolderId>) -> bool {
        self.project_root
            .as_ref()
            .is_none_or(|pin| project == Some(pin))
    }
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

/// Monotonic taint bitflags shared across clones and forks of an execution
/// branch. Additional sensitivity classes (such as future password-locked
/// secret notes) occupy distinct bits without changing call-site signatures.
pub const TAINT_EXTERNAL_SPACE: u32 = 1 << 0;
pub const TAINT_SECRET_CONTENT: u32 = 1 << 1;

/// Linear token produced by pure read-authorization checks. Callers must
/// explicitly commit it on successful delivery (`commit` / `TaintScope::finish`
/// / `finish_boundary`) or discard it when a candidate is dropped, making
/// premature ambient taint mutation inside multi-item loops impossible.
#[must_use = "commit pending taint on Ok delivery via TaintScope::finish or PendingTaint::commit"]
#[derive(Debug, Default, Eq, PartialEq)]
pub struct PendingTaint {
    bits: u32,
}

impl PendingTaint {
    pub const CLEAN: Self = Self { bits: 0 };

    pub const fn external() -> Self {
        Self {
            bits: TAINT_EXTERNAL_SPACE,
        }
    }

    pub const fn from_external(external_read: bool) -> Self {
        Self {
            bits: if external_read {
                TAINT_EXTERNAL_SPACE
            } else {
                0
            },
        }
    }

    pub const fn from_bits(bits: u32) -> Self {
        Self { bits }
    }

    pub const fn bits(&self) -> u32 {
        self.bits
    }

    pub const fn will_taint(&self) -> bool {
        self.bits != 0
    }

    pub fn merge(&mut self, other: Self) {
        self.bits |= other.bits;
    }

    pub fn commit(self, auth: &EngineAuthContext) {
        if self.bits != 0 {
            auth.taint.mark_bits(self.bits);
        }
    }

    /// Returns `true` when `error` is a post-boundary `DomainError` that may
    /// reflect live Space state (and therefore requires committing staged taint),
    /// and `false` for caller authentication failures and transient operational,
    /// backpressure, concurrency, or resync errors.
    pub fn commits_on_error(error: &crate::error::PortError) -> bool {
        matches!(
            error,
            crate::error::PortError::Domain(err)
                if !matches!(
                    err,
                    DomainError::AuthenticationFailed
                        | DomainError::RateLimited { .. }
                        | DomainError::ValidationFailed {
                            diagnostic: crate::error::Diagnostic {
                                reason: ValidationReason::HistoryIncarnationMismatch
                                    | ValidationReason::NotReady
                                    | ValidationReason::GenerationMismatch,
                                ..
                            }
                        }
                )
        )
    }

    /// Commits Space-boundary taint on `Ok` or any post-boundary `DomainError`
    /// that depends on mutable Space state, discarding only on transient
    /// operational/concurrency/resync errors and `AuthenticationFailed` that do
    /// not disclose live state.
    pub fn finish_boundary<T>(
        self,
        auth: &EngineAuthContext,
        result: Result<T, crate::error::PortError>,
    ) -> Result<T, crate::error::PortError> {
        let should_commit = match &result {
            Ok(_) => true,
            Err(error) => Self::commits_on_error(error),
        };
        if should_commit {
            self.commit(auth);
        } else {
            self.discard();
        }
        result
    }

    /// Explicitly discards staged taint for a verified preflight or dropped candidate.
    pub fn discard(self) {}
}

/// Scoped accumulator that stages `PendingTaint` across multi-step reads and
/// commits to `EngineAuthContext::taint` strictly on `Ok` delivery.
pub struct TaintScope<'a> {
    auth: &'a EngineAuthContext,
    pending: PendingTaint,
}

impl<'a> TaintScope<'a> {
    pub fn new(auth: &'a EngineAuthContext) -> Self {
        Self {
            auth,
            pending: PendingTaint::CLEAN,
        }
    }

    pub fn stage(&mut self, token: PendingTaint) {
        self.pending.merge(token);
    }

    pub fn into_pending(self) -> PendingTaint {
        self.pending
    }

    /// Commits staged taint strictly on `Ok`; discards it on `Err`.
    pub fn finish<T, E>(self, result: Result<T, E>) -> Result<T, E> {
        if result.is_ok() {
            self.pending.commit(self.auth);
        } else {
            self.pending.discard();
        }
        result
    }
}

/// Clones and forks share a monotonic fence; no handle can restore write access.
#[derive(Clone, Debug, Default)]
pub struct BranchTaint(Arc<AtomicU32>);
impl BranchTaint {
    pub fn bits(&self) -> u32 {
        self.0.load(Ordering::SeqCst)
    }
    pub fn is_tainted(&self) -> bool {
        self.bits() != 0
    }
    pub fn has_external_read(&self) -> bool {
        (self.bits() & TAINT_EXTERNAL_SPACE) != 0
    }
    pub fn mark_external_read(&self) {
        self.mark_bits(TAINT_EXTERNAL_SPACE);
    }
    pub fn mark_bits(&self, bits: u32) {
        if bits != 0 {
            self.0.fetch_or(bits, Ordering::SeqCst);
        }
    }
    pub fn merge(&self, other: &Self) {
        self.mark_bits(other.bits());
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

/// Flat per-Space provider consent projected onto `EngineAuthContext::spaces`
/// by `for_in_app_provider`. Secondary Shared Spaces are Space-wide only
/// (`project_root: None`); only `primary_space` may carry a single `project_root`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ProviderSpaceGrant {
    pub read_classes: BTreeSet<DocClass>,
    pub project_root: Option<FolderId>,
}

/// Monotonic provider-consent metadata attached to `EngineAuthContext` at the
/// tool-call boundary for `EgressTarget::InAppProvider`. Per-Space read classes
/// and single optional `project_root` live directly in `EngineAuthContext::spaces`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct InAppProviderScope {
    pub provider: ProviderResourceId,
    pub model: ModelProfileId,
    pub primary_space: SpaceId,
    pub primary_project: Option<FolderRef>,
    pub primary_classes: BTreeSet<DocClass>,
}
impl InAppProviderScope {
    pub fn sanitize(&mut self) {
        self.primary_classes.remove(&DocClass::EncryptedNote);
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
        Ok(Self {
            provider: self.provider.clone(),
            model: self.model.clone(),
            primary_space: self.primary_space.clone(),
            primary_project,
            primary_classes,
        })
    }
}

#[derive(Clone, Debug)]
pub struct EngineAuthContext {
    principal: PrincipalId,
    grant: GrantId,
    kind: PrincipalKind,
    spaces: BTreeMap<SpaceId, SpaceGrant>,
    instance_space: Option<SpaceId>,
    inactive_management_space: Option<SpaceId>,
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
    /// Nearest project for ordinary content, or `None` for Space-level data.
    pub project: Option<FolderId>,
    /// Leaf first. Used for structural filters and path presentation.
    pub ancestor_folders: Vec<FolderId>,
    /// A Skill placed directly in the Space root's ability directory.
    /// An unassigned note outside all projects does not qualify.
    pub space_ability: bool,
    pub folder_write_locked: bool,
    pub note: Option<NoteId>,
}

impl EngineAuthContext {
    fn has_project_pin(
        spaces: &BTreeMap<SpaceId, SpaceGrant>,
        instance_space: Option<&SpaceId>,
    ) -> bool {
        spaces
            .iter()
            .any(|(id, grant)| instance_space != Some(id) && grant.project_root.is_some())
    }

    fn role_rank(role: SpaceRole) -> u8 {
        match role {
            SpaceRole::Viewer => 0,
            SpaceRole::Editor => 1,
            SpaceRole::Owner => 2,
        }
    }

    /// Enforce structural invariants on `self.spaces`, derived capabilities,
    /// `Keeper` scope, and `observed_versions` across every constructor and
    /// narrowing transformation:
    /// - Every Space in `self.spaces` has non-empty `read_classes`.
    /// - `Viewer` grants and `BearerScope::Read` contexts carry empty `write_classes`.
    /// - `Instance` Space grants carry at most `{Skill}` and `project_root: None`.
    /// - `ChatAudience::Shared` never carries `Profile`; `InAppProvider` never carries `EncryptedNote`.
    /// - `Keeper` readonly ability pins are pruned to live `Skill` read grants.
    fn normalize(&mut self, track_narrowing: bool) {
        self.explicit_project_pinned |=
            Self::has_project_pin(&self.spaces, self.instance_space.as_ref());
        let before_len = self.spaces.len();
        let inst = self.instance_space.clone();
        let readonly_instance = matches!(
            self.kind,
            PrincipalKind::AgentRun(_) | PrincipalKind::Keeper(_)
        ) || self.in_app_provider.is_some();
        let shared_audience = self.chat_audience == Some(ChatAudience::Shared);
        let in_app = self.in_app_provider.is_some();
        let force_viewer = self.proposal_read || self.is_search_indexing();
        let read_only_context = force_viewer || self.bearer_scope == Some(BearerScope::Read);
        self.spaces.retain(|space_id, grant| {
            if inst.as_ref() == Some(space_id) {
                grant.read_classes.retain(|c| *c == DocClass::Skill);
                grant.write_classes.retain(|c| *c == DocClass::Skill);
                grant.project_root = None;
                if readonly_instance {
                    grant.role = SpaceRole::Viewer;
                    grant.write_classes.clear();
                }
            }
            if shared_audience {
                grant.read_classes.remove(&DocClass::Profile);
                grant.write_classes.remove(&DocClass::Profile);
            }
            if in_app {
                grant.read_classes.remove(&DocClass::EncryptedNote);
                grant.write_classes.remove(&DocClass::EncryptedNote);
            }
            if force_viewer {
                grant.role = SpaceRole::Viewer;
                grant.write_classes.clear();
            }
            if read_only_context || grant.role == SpaceRole::Viewer {
                grant.write_classes.clear();
            }
            !grant.read_classes.is_empty()
        });
        if track_narrowing && self.spaces.len() < before_len {
            self.spaces_narrowed = true;
        }
        if self.in_app_provider.is_some()
            || self.is_search_indexing()
            || self.proposal_read
            || self.inactive_management_space.is_some()
            || matches!(
                self.kind,
                PrincipalKind::AgentRun(_) | PrincipalKind::Keeper(_)
            )
            || self.bearer_scope == Some(BearerScope::Read)
            || (!self.human_management && !Self::has_writable_space(&self.spaces))
        {
            self.ability_write = false;
        }
        if matches!(self.kind, PrincipalKind::Keeper(_)) && !self.has_live_skill_read_grant() {
            if let Some(inst) = self.instance_space.as_ref() {
                self.spaces.remove(inst);
                if track_narrowing && self.spaces.len() < before_len {
                    self.spaces_narrowed = true;
                }
            }
            if let Some(keeper) = self.keeper.as_deref_mut() {
                keeper.readonly_abilities.clear();
                keeper.readonly_system_abilities.clear();
            }
        } else if let Some(keeper) = self.keeper.as_deref_mut() {
            let spaces = &self.spaces;
            keeper.readonly_abilities.retain(|note| {
                spaces
                    .get(&note.space_id)
                    .is_some_and(|grant| grant.read_classes.contains(&DocClass::Skill))
            });
            let can_sys = self.has_live_skill_read_grant();
            if !can_sys && let Some(keeper) = self.keeper.as_deref_mut() {
                keeper.readonly_system_abilities.clear();
            }
        }
        let spaces = &self.spaces;
        let inactive = self.inactive_management_space.as_ref();
        self.observed_versions
            .spaces
            .retain(|id, _| spaces.contains_key(id) || inactive == Some(id));
        #[cfg(debug_assertions)]
        self.debug_assert_invariants();
    }

    #[cfg(debug_assertions)]
    fn debug_assert_invariants(&self) {
        if self.inactive_management_space.is_some() {
            debug_assert!(self.spaces.is_empty());
            debug_assert!(self.spaces_narrowed);
            debug_assert!(!self.ability_write);
            debug_assert_eq!(self.kind, PrincipalKind::DirectHuman);
            debug_assert!(self.in_app_provider.is_none());
            debug_assert!(self.keeper.is_none());
        }
        if matches!(self.kind, PrincipalKind::Keeper(_)) && !self.has_live_skill_read_grant() {
            if let Some(inst) = self.instance_space.as_ref() {
                debug_assert!(!self.spaces.contains_key(inst));
            }
            if let Some(keeper) = self.keeper.as_deref() {
                debug_assert!(keeper.readonly_abilities.is_empty());
                debug_assert!(keeper.readonly_system_abilities.is_empty());
            }
        }
        for (id, grant) in &self.spaces {
            debug_assert!(
                !grant.read_classes.is_empty(),
                "EngineAuthContext invariant violated: empty read_classes for {id}"
            );
            if grant.role == SpaceRole::Viewer || self.bearer_scope == Some(BearerScope::Read) {
                debug_assert!(
                    grant.write_classes.is_empty(),
                    "EngineAuthContext invariant violated: non-empty write_classes on read-only grant for {id}"
                );
            }
            if self.instance_space.as_ref() == Some(id) {
                debug_assert!(grant.project_root.is_none());
                debug_assert!(grant.read_classes.iter().all(|c| *c == DocClass::Skill));
                debug_assert!(grant.write_classes.iter().all(|c| *c == DocClass::Skill));
            }
        }
        if let Some(iap) = self.in_app_provider.as_deref() {
            if let Some(primary_grant) = self.spaces.get(&iap.primary_space) {
                debug_assert_eq!(
                    iap.primary_project.as_ref().map(|p| &p.folder_id),
                    primary_grant.project_root.as_ref(),
                    "EngineAuthContext invariant violated: primary_project disagrees with primary grant.project_root"
                );
                for (id, grant) in &self.spaces {
                    if id != &iap.primary_space {
                        debug_assert!(
                            grant.project_root.is_none(),
                            "EngineAuthContext invariant violated: secondary Space {id} carries project_root under InAppProvider"
                        );
                    }
                }
            } else if self.spaces.values().any(|g| g.project_root.is_some()) {
                debug_assert!(
                    self.spaces.len() == 1 && self.spaces_narrowed && self.explicit_project_pinned,
                    "EngineAuthContext invariant violated: non-primary project_root under InAppProvider must be single locally pinned Space"
                );
            }
        }
    }

    pub fn for_human(verified: VerifiedHuman) -> Self {
        let mut ctx = Self {
            principal: verified.principal,
            grant: verified.grant,
            kind: PrincipalKind::DirectHuman,
            spaces: verified.spaces,
            instance_space: verified.instance_space,
            inactive_management_space: None,
            spaces_narrowed: false,
            explicit_project_pinned: false,
            human_management: verified.human_management,
            proposal_read: false,
            ability_write: verified.human_management && verified.ability_write,
            write_space: None,
            chat_audience: None,
            chat_episode: None,
            taint: BranchTaint::default(),
            keeper: None,
            in_app_provider: None,
            credential: verified.credential,
            bearer_scope: None,
            observed_versions: verified.observed_versions,
        };
        ctx.normalize(true);
        ctx
    }

    /// Authentication owner only: dedicated lifecycle-management context for a
    /// verified owner of a `Closing` or `Archived` Space. Carries zero readable
    /// Spaces so content, catalog, provider, schedule, and MCP ports fail closed
    /// with `ResourceNotFound` by construction.
    pub fn for_inactive_space_management(
        principal: PrincipalId,
        grant: GrantId,
        space: SpaceId,
        credential: AuthenticatedCredential,
        principal_version: AuthorityVersion,
        space_versions: (AuthorityVersion, AuthorityVersion),
    ) -> Self {
        let mut ctx = Self {
            principal,
            grant,
            kind: PrincipalKind::DirectHuman,
            spaces: BTreeMap::new(),
            instance_space: None,
            inactive_management_space: Some(space.clone()),
            spaces_narrowed: true,
            explicit_project_pinned: false,
            human_management: true,
            proposal_read: false,
            ability_write: false,
            write_space: None,
            chat_audience: None,
            chat_episode: None,
            taint: BranchTaint::default(),
            keeper: None,
            in_app_provider: None,
            credential: Some(credential),
            bearer_scope: None,
            observed_versions: ObservedVersions {
                principal: principal_version,
                schedule: 0,
                spaces: BTreeMap::from([(space, space_versions)]),
            },
        };
        ctx.normalize(false);
        ctx
    }

    pub fn inactive_management_space(&self) -> Option<&SpaceId> {
        self.inactive_management_space.as_ref()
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
        let mut ctx = Self {
            principal: verified.principal,
            grant: verified.grant,
            kind,
            ability_write: verified.scope == BearerScope::Write && verified.ability_write,
            spaces: verified.spaces,
            instance_space: verified.instance_space,
            inactive_management_space: None,
            spaces_narrowed: false,
            explicit_project_pinned: false,
            human_management: false,
            proposal_read: false,
            write_space: None,
            chat_audience: None,
            chat_episode: None,
            taint: BranchTaint::default(),
            keeper: None,
            in_app_provider: None,
            credential: Some(credential),
            bearer_scope: Some(verified.scope),
            observed_versions: verified.observed_versions,
        };
        ctx.normalize(true);
        ctx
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
            inactive_management_space: None,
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
    pub fn is_search_indexing(&self) -> bool {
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
        if self.is_search_indexing()
            || self.is_instance_space(&thread_space)
            || self.inactive_management_space.is_some()
        {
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
        derived.chat_audience = Some(effective_audience);
        derived.kind = PrincipalKind::AgentRun(run);
        // Re-reconcile any attached in-app provider scope after audience/Instance
        // adjustments so dropped Spaces, stripped `Profile` classes, or `Instance`
        // grants without `Skill` consent never survive post-`narrow` mutations.
        if derived.in_app_provider.is_some() {
            derived.reconcile_in_app_provider(true)?;
        }
        // A nested run cannot choose a new write Space outside its parent's pin.
        if self
            .write_space
            .as_ref()
            .is_some_and(|space| space != &thread_space)
        {
            return Err(DomainError::validation(ValidationReason::ScopeMismatch));
        }
        derived.write_space = Some(thread_space.clone());
        derived.chat_episode = self.chat_episode.clone();
        if self.kind == PrincipalKind::DirectHuman {
            let taint = BranchTaint::default();
            taint.merge(&self.taint);
            derived.taint = taint;
        }
        derived.normalize(true);
        if !derived.spaces.contains_key(&thread_space) {
            return Err(DomainError::ResourceNotFound);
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
        if self.is_search_indexing()
            || self.is_instance_space(&space)
            || self.inactive_management_space.is_some()
        {
            return Err(DomainError::AccessDenied);
        }
        let mut grant = self
            .spaces
            .get(&space)
            .cloned()
            .ok_or(DomainError::ResourceNotFound)?;
        if !grant.allows_project(project_root.as_ref()) {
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
        let space_has_skill = grant.read_classes.contains(&DocClass::Skill);
        let mut requested = BTreeMap::from([(space.clone(), grant)]);
        if space_has_skill
            && let Some((inst_id, inst_grant)) = self.readonly_instance_grant()
            && inst_id != space
        {
            requested.insert(inst_id, inst_grant);
        }
        let mut derived = self.for_agent_run_inner(
            run.clone(),
            space.clone(),
            ChatAudience::Personal,
            requested,
        )?;
        derived.kind = PrincipalKind::Keeper(run);
        derived.spaces_narrowed = true;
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
        let owned: BTreeSet<NoteRef> = owned
            .into_iter()
            .filter(|note| {
                derived
                    .spaces
                    .get(&note.space_id)
                    .is_some_and(|grant| grant.read_classes.contains(&DocClass::Skill))
            })
            .collect();
        let derived_has_skill = derived
            .spaces
            .get(&space)
            .is_some_and(|grant| grant.read_classes.contains(&DocClass::Skill));
        let system: BTreeSet<String> = if derived_has_skill {
            readonly_system_abilities
                .into_iter()
                .filter(|name| self.can_view_system_ability(name))
                .collect()
        } else {
            BTreeSet::new()
        };
        derived.keeper = Some(Box::new(KeeperAuthScope {
            readonly_abilities: owned,
            readonly_system_abilities: system,
            readonly_abilities_in_project_only: in_project_only,
            keeper_log: self.keeper_log().cloned(),
        }));
        derived.normalize(true);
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
        if self.is_search_indexing() || self.inactive_management_space.is_some() {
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
        derived.normalize(true);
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
        if self.is_search_indexing() || self.inactive_management_space.is_some() {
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
        derived.normalize(true);
        Ok(derived)
    }

    /// Keep the same authenticated credential and confine this operation to one
    /// project. Canonical writes check live project membership against this pin.
    pub fn restrict_to_project(&self, project: &FolderRef) -> DomainResult<Self> {
        if self.is_instance_space(&project.space_id) || self.inactive_management_space.is_some() {
            return Err(DomainError::AccessDenied);
        }
        let mut grant = self
            .spaces
            .get(&project.space_id)
            .ok_or(DomainError::ResourceNotFound)?
            .clone();
        if !grant.allows_project(Some(&project.folder_id)) {
            return Err(DomainError::ResourceNotFound);
        }
        grant.project_root = Some(project.folder_id.clone());
        let mut spaces = BTreeMap::from([(project.space_id.clone(), grant)]);
        if let Some((inst_id, inst_grant)) = self.readonly_instance_grant()
            && inst_id != project.space_id
        {
            spaces.insert(inst_id, inst_grant);
        }
        let mut narrowed = Self {
            spaces,
            spaces_narrowed: true,
            explicit_project_pinned: true,
            ..self.clone()
        };
        if let Some(keeper) = narrowed.keeper.as_deref_mut() {
            keeper.readonly_abilities_in_project_only = true;
        }
        narrowed.reconcile_in_app_provider_infallible(true);
        narrowed.ability_write = self.ability_write && Self::has_writable_space(&narrowed.spaces);
        narrowed.normalize(true);
        Ok(narrowed)
    }

    fn reconcile_in_app_provider_infallible(&mut self, allow_single_secondary_project_pin: bool) {
        let Some(mut effective) = self.in_app_provider.take() else {
            return;
        };
        let shared_audience = self.chat_audience == Some(ChatAudience::Shared);
        effective.sanitize();
        if shared_audience {
            effective.primary_classes.remove(&DocClass::Profile);
        }
        let keep_single_secondary_pin = allow_single_secondary_project_pin
            && !self.spaces.contains_key(&effective.primary_space)
            && self
                .spaces
                .keys()
                .filter(|id| !self.is_instance_space(id))
                .count()
                <= 1;
        let mut next_spaces = BTreeMap::new();
        let mut instance_entry: Option<(SpaceId, SpaceGrant)> = None;
        for (space_id, mut grant) in std::mem::take(&mut self.spaces) {
            if self.is_instance_space(&space_id) {
                instance_entry = Some((space_id, grant));
                continue;
            }
            if space_id != effective.primary_space
                && grant.project_root.is_some()
                && !keep_single_secondary_pin
            {
                continue;
            }
            grant.read_classes.remove(&DocClass::EncryptedNote);
            grant.write_classes.remove(&DocClass::EncryptedNote);
            if shared_audience {
                grant.read_classes.remove(&DocClass::Profile);
                grant.write_classes.remove(&DocClass::Profile);
            }
            if grant.read_classes.is_empty() {
                continue;
            }
            next_spaces.insert(space_id, grant);
        }
        if let Some(primary_grant) = next_spaces.get_mut(&effective.primary_space) {
            if let (Some(req_proj), Some(grant_root)) =
                (&effective.primary_project, &primary_grant.project_root)
                && &req_proj.folder_id != grant_root
            {
                effective.primary_classes.clear();
                primary_grant.read_classes.clear();
                primary_grant.write_classes.clear();
                next_spaces.remove(&effective.primary_space);
            } else {
                if let Some(req_proj) = &effective.primary_project {
                    if primary_grant.project_root.is_none()
                        && req_proj.space_id == effective.primary_space
                    {
                        primary_grant.project_root = Some(req_proj.folder_id.clone());
                    }
                } else if let Some(grant_root) = &primary_grant.project_root {
                    effective.primary_project = Some(FolderRef {
                        space_id: effective.primary_space.clone(),
                        folder_id: grant_root.clone(),
                    });
                }
                effective.primary_classes.retain(|c| {
                    *c != DocClass::EncryptedNote
                        && (!shared_audience || *c != DocClass::Profile)
                        && primary_grant.read_classes.contains(c)
                });
                primary_grant
                    .read_classes
                    .retain(|c| effective.primary_classes.contains(c));
                if primary_grant.read_classes.is_empty() {
                    next_spaces.remove(&effective.primary_space);
                }
            }
        }
        // Narrow non-AgentMemory write_classes to match live read consent while
        // preserving blind AgentMemory append rights where already granted.
        for grant in next_spaces.values_mut() {
            grant
                .write_classes
                .retain(|c| *c == DocClass::AgentMemory || grant.read_classes.contains(c));
        }
        let primary_admits_skill = next_spaces
            .get(&effective.primary_space)
            .is_some_and(|grant| grant.read_classes.contains(&DocClass::Skill));
        if let Some((inst_id, mut inst_grant)) = instance_entry
            && primary_admits_skill
            && effective.primary_classes.contains(&DocClass::Skill)
            && inst_grant.read_classes.contains(&DocClass::Skill)
        {
            inst_grant.role = SpaceRole::Viewer;
            inst_grant.read_classes.retain(|c| *c == DocClass::Skill);
            inst_grant.write_classes.clear();
            inst_grant.project_root = None;
            next_spaces.insert(inst_id, inst_grant);
        }
        self.spaces = next_spaces;
        self.ability_write = false;
        if (!primary_admits_skill || !effective.primary_classes.contains(&DocClass::Skill))
            && let Some(keeper) = self.keeper.as_deref_mut()
        {
            keeper.readonly_abilities.clear();
            keeper.readonly_system_abilities.clear();
        }
        self.in_app_provider = Some(effective);
    }

    fn reconcile_in_app_provider(&mut self, require_primary_space: bool) -> DomainResult<()> {
        self.reconcile_in_app_provider_with(require_primary_space, false)
    }

    fn reconcile_in_app_provider_with(
        &mut self,
        require_primary_space: bool,
        allow_single_secondary_project_pin: bool,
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
        self.reconcile_in_app_provider_infallible(
            !require_primary_space && allow_single_secondary_project_pin,
        );
        if require_primary_space
            && let Some(scope) = self.in_app_provider.as_deref()
            && (!self.spaces.contains_key(&scope.primary_space) || scope.primary_classes.is_empty())
        {
            return Err(DomainError::validation(
                ValidationReason::ProviderConsentRequired,
            ));
        }
        Ok(())
    }

    /// Monotonically narrow this context for an active in-app model provider
    /// using flat per-Space consents computed by Control in one read transaction.
    /// Secondary Shared Spaces must be Space-wide (`project_root: None`); only
    /// `scope.primary_space` may carry a single `project_root`.
    pub fn for_in_app_provider(
        &self,
        scope: InAppProviderScope,
        consented_spaces: BTreeMap<SpaceId, ProviderSpaceGrant>,
    ) -> DomainResult<Self> {
        if self.is_instance_space(&scope.primary_space)
            || self.is_search_indexing()
            || self.proposal_read
            || self.inactive_management_space.is_some()
            || !matches!(
                self.kind,
                PrincipalKind::AgentRun(_) | PrincipalKind::Keeper(_)
            )
        {
            return Err(DomainError::validation(ValidationReason::InvalidAuthority));
        }
        if scope
            .primary_project
            .as_ref()
            .is_some_and(|p| p.space_id != scope.primary_space)
        {
            return Err(DomainError::validation(
                ValidationReason::ProviderConsentRequired,
            ));
        }
        if consented_spaces.iter().any(|(space_id, consent)| {
            consent.project_root.is_some() && space_id != &scope.primary_space
        }) {
            return Err(DomainError::validation(ValidationReason::ScopeMismatch));
        }
        let mut effective = match &self.in_app_provider {
            Some(existing) => existing.intersect(&scope)?,
            None => scope,
        };
        effective.sanitize();
        if !self.spaces.contains_key(&effective.primary_space)
            || !consented_spaces.contains_key(&effective.primary_space)
        {
            return Err(DomainError::validation(
                ValidationReason::ProviderConsentRequired,
            ));
        }
        let shared_audience = self.chat_audience == Some(ChatAudience::Shared);
        let before_len = self.spaces.len();
        let mut next_spaces = BTreeMap::new();
        for (space_id, mut grant) in self.spaces.clone() {
            if self.is_instance_space(&space_id) {
                next_spaces.insert(space_id, grant);
                continue;
            }
            if space_id != effective.primary_space && grant.project_root.is_some() {
                continue;
            }
            let Some(consent) = consented_spaces.get(&space_id) else {
                continue;
            };
            grant.read_classes.retain(|c| {
                *c != DocClass::EncryptedNote
                    && (!shared_audience || *c != DocClass::Profile)
                    && consent.read_classes.contains(c)
                    && (space_id != effective.primary_space
                        || effective.primary_classes.contains(c))
            });
            if shared_audience {
                grant.write_classes.remove(&DocClass::Profile);
            }
            if let (Some(existing_root), Some(consent_root)) =
                (&grant.project_root, &consent.project_root)
                && existing_root != consent_root
            {
                continue;
            }
            grant.project_root = grant.project_root.or_else(|| consent.project_root.clone());
            if space_id == effective.primary_space {
                if let Some(primary_proj) = &effective.primary_project {
                    if grant
                        .project_root
                        .as_ref()
                        .is_some_and(|root| root != &primary_proj.folder_id)
                    {
                        continue;
                    }
                    grant.project_root = Some(primary_proj.folder_id.clone());
                } else if let Some(root) = &grant.project_root {
                    effective.primary_project = Some(FolderRef {
                        space_id: space_id.clone(),
                        folder_id: root.clone(),
                    });
                }
            }
            if grant.read_classes.is_empty() {
                continue;
            }
            next_spaces.insert(space_id, grant);
        }
        let primary_provider_project_only = consented_spaces
            .get(&effective.primary_space)
            .is_some_and(|c| c.project_root.is_some());
        let mut narrowed = Self {
            spaces: next_spaces,
            human_management: false,
            ability_write: false,
            in_app_provider: Some(Box::new(effective)),
            ..self.clone()
        };
        if primary_provider_project_only && let Some(keeper) = narrowed.keeper.as_deref_mut() {
            keeper.readonly_abilities_in_project_only = true;
        }
        narrowed.reconcile_in_app_provider(true)?;
        narrowed.spaces_narrowed = self.spaces_narrowed || narrowed.spaces.len() < before_len;
        narrowed.explicit_project_pinned = self.explicit_project_pinned
            || Self::has_project_pin(&narrowed.spaces, narrowed.instance_space.as_ref());
        narrowed.normalize(false);
        Ok(narrowed)
    }
    /// Monotonically mark this context as space-narrowed so downstream
    /// account-wide management endpoints cannot widen its Space set.
    pub fn mark_spaces_narrowed(mut self) -> Self {
        self.spaces_narrowed = true;
        self
    }
    /// Monotonically narrow one Space grant's readable document classes (never widens).
    /// Under `InAppProvider`, `reconcile_in_app_provider_infallible` also narrows
    /// non-`AgentMemory` `write_classes` to live read consent while preserving blind
    /// `AgentMemory` append rights where already granted. If narrowing empties
    /// `read_classes`, the Space grant is removed from `spaces` while still returning
    /// `Ok` (callers that require the Space to remain admitted must verify membership,
    /// as `SpaceContext::restrict_read_classes` does).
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
        let before_len = self.spaces.len();
        grant.read_classes.retain(|class| allowed.contains(class));
        let mut spaces = self.spaces.clone();
        spaces.insert(space.clone(), grant);
        let mut narrowed = Self {
            spaces,
            ..self.clone()
        };
        if let Some(iap) = narrowed.in_app_provider.as_deref_mut()
            && &iap.primary_space == space
        {
            iap.primary_classes.retain(|class| allowed.contains(class));
        }
        narrowed.reconcile_in_app_provider_infallible(true);
        narrowed.normalize(false);
        if narrowed.spaces.len() < before_len {
            narrowed.spaces_narrowed = true;
            narrowed.ability_write =
                self.ability_write && Self::has_writable_space(&narrowed.spaces);
        }
        Ok(narrowed)
    }

    /// Monotonically revalidate an already-derived `InAppProvider` context whose
    /// `primary_space` is absent from `self.spaces` (for example, after
    /// `restrict_to_space` or `restrict_to_project` onto a secondary Space).
    /// Intersects `in_app_provider.primary_classes` with `live_primary_classes`,
    /// narrows retained non-`Instance` Spaces against `consented_spaces`, and fails
    /// closed with `ProviderConsentRequired` if `primary_classes` becomes empty or
    /// no non-`Instance` Space survives consent narrowing.
    pub fn revalidate_secondary_in_app_provider(
        &self,
        live_primary_classes: &BTreeSet<DocClass>,
        primary_project_only: bool,
        consented_spaces: &BTreeMap<SpaceId, ProviderSpaceGrant>,
    ) -> DomainResult<Self> {
        let existing = self
            .in_app_provider
            .as_deref()
            .ok_or(DomainError::AccessDenied)?;
        if self.proposal_read
            || self.is_search_indexing()
            || self.inactive_management_space.is_some()
            || !matches!(
                self.kind,
                PrincipalKind::AgentRun(_) | PrincipalKind::Keeper(_)
            )
            || self.spaces.contains_key(&existing.primary_space)
        {
            return Err(DomainError::validation(ValidationReason::InvalidAuthority));
        }
        let next_primary: BTreeSet<DocClass> = existing
            .primary_classes
            .intersection(live_primary_classes)
            .copied()
            .collect();
        if next_primary.is_empty() {
            return Err(DomainError::validation(
                ValidationReason::ProviderConsentRequired,
            ));
        }
        let before_len = self.spaces.len();
        let mut next_spaces = BTreeMap::new();
        for (space_id, grant) in &self.spaces {
            if self.is_instance_space(space_id) {
                next_spaces.insert(space_id.clone(), grant.clone());
                continue;
            }
            let Some(consent) = consented_spaces.get(space_id) else {
                continue;
            };
            if consent.project_root.is_some() {
                return Err(DomainError::validation(ValidationReason::ScopeMismatch));
            }
            let mut narrowed_grant = grant.clone();
            narrowed_grant
                .read_classes
                .retain(|class| consent.read_classes.contains(class));
            if !narrowed_grant.read_classes.is_empty() {
                next_spaces.insert(space_id.clone(), narrowed_grant);
            }
        }
        let mut next_iap = existing.clone();
        next_iap.primary_classes = next_primary;
        let mut narrowed = Self {
            spaces: next_spaces,
            in_app_provider: Some(Box::new(next_iap)),
            ..self.clone()
        };
        if primary_project_only && let Some(keeper) = narrowed.keeper.as_deref_mut() {
            keeper.readonly_abilities_in_project_only = true;
        }
        narrowed.reconcile_in_app_provider_infallible(true);
        narrowed.normalize(false);
        if narrowed.spaces.len() < before_len {
            narrowed.spaces_narrowed = true;
        }
        let has_non_instance = narrowed
            .spaces
            .keys()
            .any(|space_id| !narrowed.is_instance_space(space_id));
        if !has_non_instance {
            return Err(DomainError::validation(
                ValidationReason::ProviderConsentRequired,
            ));
        }
        Ok(narrowed)
    }

    /// Derive a read-only preflight context with a detached `BranchTaint`
    /// initialized from the caller's current taint state (never clearing
    /// pre-existing taint and stripping all write/management privileges).
    /// Callers MUST still enforce `ClassEgressFence` / `check_read` /
    /// `check_folder_read` (committing the returned `PendingTaint` on delivery)
    /// on the live `EngineAuthContext` for every item actually admitted into a response.
    pub fn with_preflight_taint(&self) -> Self {
        let taint = BranchTaint::default();
        taint.merge(&self.taint);
        let mut spaces = self.spaces.clone();
        for grant in spaces.values_mut() {
            grant.role = SpaceRole::Viewer;
            grant.write_classes.clear();
        }
        let mut preflight = Self {
            spaces,
            inactive_management_space: self.inactive_management_space.clone(),
            human_management: false,
            ability_write: false,
            taint,
            ..self.clone()
        };
        preflight.normalize(false);
        preflight
    }

    /// Clone this auth context with a detached `BranchTaint` initialized from
    /// the caller's current taint state, preserving all grants and rights.
    /// Tool boundaries use this to stage cross-space taint and commit it back
    /// to the caller's `BranchTaint` only when a call succeeds or crosses an
    /// irreversible probing boundary.
    pub fn with_staged_taint(&self) -> Self {
        let taint = BranchTaint::default();
        taint.merge(&self.taint);
        Self {
            taint,
            ..self.clone()
        }
    }

    /// Narrow readable/writable spaces to the intersection with `allowed`.
    pub fn restrict_to_spaces(&self, allowed: &BTreeSet<SpaceId>) -> Self {
        let mut spaces = self.spaces.clone();
        spaces.retain(|space_id, _| allowed.contains(space_id));
        let keep_human_management = self.human_management
            && self
                .inactive_management_space
                .as_ref()
                .is_none_or(|id| allowed.contains(id));
        let mut narrowed = Self {
            spaces,
            inactive_management_space: self.inactive_management_space.clone(),
            human_management: keep_human_management,
            spaces_narrowed: true,
            ..self.clone()
        };
        narrowed.reconcile_in_app_provider_infallible(true);
        narrowed.ability_write = self.ability_write && Self::has_writable_space(&narrowed.spaces);
        narrowed.normalize(true);
        narrowed
    }

    pub fn is_space_narrowed(&self) -> bool {
        self.spaces_narrowed
    }

    /// Monotonically true once this context (or an ancestor before narrowing)
    /// carried a `project_root` pin on any non-Instance Space.
    pub fn is_explicitly_project_pinned(&self) -> bool {
        self.explicit_project_pinned
            || Self::has_project_pin(&self.spaces, self.instance_space.as_ref())
    }

    fn has_live_skill_read_grant(&self) -> bool {
        if self.is_search_indexing() {
            return false;
        }
        if let Some(iap) = self.in_app_provider.as_deref()
            && (!iap.primary_classes.contains(&DocClass::Skill)
                || !self
                    .spaces
                    .get(&iap.primary_space)
                    .is_some_and(|g| g.read_classes.contains(&DocClass::Skill)))
        {
            return false;
        }
        if matches!(self.kind, PrincipalKind::Keeper(_)) {
            return self
                .write_space
                .as_ref()
                .and_then(|space| self.spaces.get(space))
                .is_some_and(|grant| grant.read_classes.contains(&DocClass::Skill));
        }
        self.spaces
            .values()
            .any(|grant| grant.read_classes.contains(&DocClass::Skill))
    }

    /// Authoritative check for whether this caller may discover or read a
    /// shipped system ability by name. Under `InAppProvider`, requires
    /// `DocClass::Skill` in `primary_classes`; for a `Keeper`, requires the
    /// ability to be pinned in `readonly_system_abilities` alongside a live
    /// `DocClass::Skill` read grant on the Keeper's Space.
    pub fn can_view_system_ability(&self, name: &str) -> bool {
        if !self.has_live_skill_read_grant() {
            return false;
        }
        match self.kind {
            PrincipalKind::Keeper(_) => self.readonly_system_abilities().contains(name),
            _ => true,
        }
    }

    /// Whether this caller may discover any shipped system ability at all.
    pub fn can_view_any_system_ability(&self) -> bool {
        if !self.has_live_skill_read_grant() {
            return false;
        }
        match self.kind {
            PrincipalKind::Keeper(_) => !self.readonly_system_abilities().is_empty(),
            _ => true,
        }
    }

    /// Readable document classes in `space` at the exact requested scope
    /// (`project = None` means Space-wide; `project = Some(p)` means inside `p`),
    /// enforcing `grant.project_root`.
    pub fn readable_classes_for_project(
        &self,
        space: &SpaceId,
        project: Option<&FolderId>,
    ) -> BTreeSet<DocClass> {
        let Some(grant) = self.spaces.get(space) else {
            return BTreeSet::new();
        };
        if !grant.allows_project(project) {
            return BTreeSet::new();
        }
        grant.read_classes.clone()
    }

    fn narrow(&self, requested: BTreeMap<SpaceId, SpaceGrant>) -> DomainResult<Self> {
        self.narrow_inner(requested, false)
    }

    fn narrow_inner(
        &self,
        requested: BTreeMap<SpaceId, SpaceGrant>,
        allow_single_secondary_project_pin: bool,
    ) -> DomainResult<Self> {
        if self.proposal_read || self.inactive_management_space.is_some() {
            return Err(DomainError::AccessDenied);
        }
        let mut spaces = BTreeMap::new();
        for (id, wanted) in requested {
            let parent = self.spaces.get(&id).ok_or(DomainError::ResourceNotFound)?;
            if !parent.allows_project(wanted.project_root.as_ref()) {
                return Err(DomainError::validation(ValidationReason::ScopeMismatch));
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
        let spaces_narrowed = self.spaces_narrowed || spaces.len() < self.spaces.len();
        let explicit_project_pinned = self.explicit_project_pinned
            || Self::has_project_pin(&spaces, self.instance_space.as_ref());
        let mut narrowed = Self {
            spaces,
            inactive_management_space: None,
            spaces_narrowed,
            explicit_project_pinned,
            human_management: false,
            ability_write: false,
            bearer_scope: self.bearer_scope,
            ..self.clone()
        };
        narrowed.reconcile_in_app_provider_infallible(allow_single_secondary_project_pin);
        narrowed.normalize(true);
        Ok(narrowed)
    }
    pub fn principal(&self) -> &PrincipalId {
        &self.principal
    }
    /// Returns true when the caller holds non-empty readable access across the
    /// whole Space (not pinned to a single project).
    pub fn can_access_space_wide(&self, space: &SpaceId) -> bool {
        self.spaces
            .get(space)
            .is_some_and(|grant| grant.project_root.is_none())
    }
    /// Returns true when the caller holds non-empty readable access to `project`
    /// in `space` (honoring `grant.project_root`).
    pub fn can_access_project(&self, space: &SpaceId, project: &FolderId) -> bool {
        if self.is_instance_space(space) {
            return false;
        }
        self.spaces
            .get(space)
            .is_some_and(|grant| grant.allows_project(Some(project)))
    }
    /// Length of the visible prefix of an authorized, leaf-first folder chain.
    /// The project itself remains visible even when its parent is hidden.
    pub fn visible_ancestor_count(
        &self,
        space: &SpaceId,
        ancestors: &[FolderId],
    ) -> DomainResult<usize> {
        let grant = self
            .spaces
            .get(space)
            .ok_or(DomainError::ResourceNotFound)?;
        match &grant.project_root {
            None => Ok(ancestors.len()),
            Some(pin) => ancestors
                .iter()
                .position(|id| id == pin)
                .map(|index| index + 1)
                .ok_or(DomainError::ResourceNotFound),
        }
    }

    /// Rebase an authorized canonical folder or note path for delivery. Pass
    /// the complete folder chain from the containing folder to the Space root.
    pub fn visible_folder_path(
        &self,
        space: &SpaceId,
        ancestors: &[FolderId],
        mut path: &str,
    ) -> DomainResult<String> {
        let visible = self.visible_ancestor_count(space, ancestors)?;
        // The root has no path segment.
        for _ in 0..(ancestors.len() - visible).saturating_sub(1) {
            path = path.split_once('/').ok_or(DomainError::ResourceNotFound)?.1;
        }
        Ok(path.to_owned())
    }

    /// Authorize and render a note path, including a Keeper's explicitly
    /// approved Space-level ability outside its project.
    pub fn visible_note_path(&self, facts: &ResourceFacts, path: &str) -> DomainResult<String> {
        self.can_view_resource(facts)?;
        if facts.project.is_none() {
            return Ok(path.to_owned());
        }
        self.visible_folder_path(&facts.space.id, &facts.ancestor_folders, path)
    }

    /// Produce an `O(1)` compacted view of this context retaining the target
    /// Space plus the primary/write Space (at most 2 Spaces) for `InAppProvider`
    /// and `Keeper` contexts without cloning unrelated Space grants.
    pub fn compact_for_space(&self, space: &SpaceId) -> DomainResult<Self> {
        let grant = self
            .spaces
            .get(space)
            .ok_or(DomainError::ResourceNotFound)?;
        let mut spaces = BTreeMap::from([(space.clone(), grant.clone())]);
        if let Some(primary) = self
            .in_app_provider
            .as_deref()
            .map(|iap| &iap.primary_space)
            && primary != space
            && let Some(primary_grant) = self.spaces.get(primary)
        {
            spaces.insert(primary.clone(), primary_grant.clone());
        } else if matches!(self.kind, PrincipalKind::Keeper(_))
            && let Some(ws) = self.write_space.as_ref()
            && ws != space
            && let Some(ws_grant) = self.spaces.get(ws)
        {
            spaces.insert(ws.clone(), ws_grant.clone());
        }
        let mut version_spaces = BTreeMap::new();
        for id in spaces.keys() {
            if let Some(&ver) = self.observed_versions.spaces.get(id) {
                version_spaces.insert(id.clone(), ver);
            }
        }
        if let Some(inactive) = self.inactive_management_space.as_ref()
            && let Some(&ver) = self.observed_versions.spaces.get(inactive)
        {
            version_spaces.insert(inactive.clone(), ver);
        }
        let observed_versions = ObservedVersions {
            principal: self.observed_versions.principal,
            schedule: self.observed_versions.schedule,
            spaces: version_spaces,
        };
        let spaces_narrowed = self.spaces_narrowed || spaces.len() < self.spaces.len();
        let explicit_project_pinned = self.explicit_project_pinned
            || Self::has_project_pin(&spaces, self.instance_space.as_ref());
        let ability_write = self.ability_write && Self::has_writable_space(&spaces);
        let mut compacted = Self {
            principal: self.principal.clone(),
            grant: self.grant.clone(),
            kind: self.kind.clone(),
            spaces,
            instance_space: self.instance_space.clone(),
            inactive_management_space: self.inactive_management_space.clone(),
            spaces_narrowed,
            explicit_project_pinned,
            human_management: self.human_management,
            proposal_read: self.proposal_read,
            ability_write,
            write_space: self.write_space.clone(),
            chat_audience: self.chat_audience,
            chat_episode: self.chat_episode.clone(),
            taint: self.taint.clone(),
            keeper: self.keeper.clone(),
            in_app_provider: self.in_app_provider.clone(),
            credential: self.credential.clone(),
            bearer_scope: self.bearer_scope,
            observed_versions,
        };
        compacted.normalize(false);
        Ok(compacted)
    }

    /// Retain the credential and its existing ceilings in one admitted Space.
    pub fn restrict_to_space(&self, space: &SpaceId) -> DomainResult<Self> {
        let grant = self
            .spaces
            .get(space)
            .ok_or(DomainError::ResourceNotFound)?;
        let mut scoped = self.clone();
        let mut spaces = BTreeMap::from([(space.clone(), grant.clone())]);
        let allow_instance = self
            .in_app_provider
            .as_deref()
            .is_none_or(|iap| &iap.primary_space == space);
        if allow_instance
            && let Some((inst_id, inst_grant)) = self.readonly_instance_grant()
            && &inst_id != space
        {
            spaces.insert(inst_id, inst_grant);
        }
        scoped.spaces = spaces;
        scoped.inactive_management_space = None;
        scoped.spaces_narrowed = true;
        scoped.explicit_project_pinned = self.explicit_project_pinned
            || Self::has_project_pin(&scoped.spaces, scoped.instance_space.as_ref());
        scoped.reconcile_in_app_provider_infallible(true);
        scoped.ability_write = self.ability_write && Self::has_writable_space(&scoped.spaces);
        scoped.normalize(true);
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
        if self.inactive_management_space.is_some() || current.inactive_management_space.is_some() {
            return Err(DomainError::AccessDenied);
        }
        let write_space = match (&self.write_space, &current.write_space) {
            (Some(a), Some(b)) if a != b => {
                return Err(DomainError::validation(ValidationReason::ScopeMismatch));
            }
            (Some(a), _) | (_, Some(a)) => Some(a.clone()),
            (None, None) => None,
        };
        let chat_episode = match (&self.chat_episode, &current.chat_episode) {
            (Some(a), Some(b)) if a != b => {
                return Err(DomainError::validation(ValidationReason::ScopeMismatch));
            }
            (Some(a), _) | (_, Some(a)) => Some(a.clone()),
            (None, None) => None,
        };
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
        let preserve_local_secondary_pin = self.in_app_provider.as_deref().is_some_and(|iap| {
            !self.spaces.contains_key(&iap.primary_space)
                && self.spaces.len() == 1
                && self.spaces.values().all(|g| g.project_root.is_some())
        });
        let mut result = self.narrow_inner(requested, preserve_local_secondary_pin)?;
        result.write_space = write_space;
        result.chat_episode = chat_episode;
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
        if result.in_app_provider.is_some()
            && !matches!(
                result.kind,
                PrincipalKind::AgentRun(_) | PrincipalKind::Keeper(_)
            )
        {
            return Err(DomainError::validation(ValidationReason::InvalidAuthority));
        }
        if current.proposal_read && !result.proposal_read {
            result.proposal_read = true;
            result.human_management = false;
            result.ability_write = false;
            for grant in result.spaces.values_mut() {
                grant.role = SpaceRole::Viewer;
                grant.write_classes.clear();
            }
        }
        if result.proposal_read && result.kind != PrincipalKind::DirectHuman {
            return Err(DomainError::validation(ValidationReason::InvalidAuthority));
        }
        if current.chat_audience == Some(ChatAudience::Shared) {
            result.chat_audience = Some(ChatAudience::Shared);
            for grant in result.spaces.values_mut() {
                grant.read_classes.remove(&DocClass::Profile);
                grant.write_classes.remove(&DocClass::Profile);
            }
        }
        if matches!(self.kind, PrincipalKind::Keeper(_)) || self.keeper_log().is_some() {
            result.keeper = Some(Box::new(KeeperAuthScope {
                readonly_abilities: self
                    .readonly_abilities()
                    .intersection(current.readonly_abilities())
                    .filter(|note| {
                        result
                            .spaces
                            .get(&note.space_id)
                            .is_some_and(|grant| grant.read_classes.contains(&DocClass::Skill))
                    })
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
            result.reconcile_in_app_provider_with(had_primary, preserve_local_secondary_pin)?;
        }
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
            && result.in_app_provider.is_none();
        result.explicit_project_pinned = self.explicit_project_pinned
            || current.explicit_project_pinned
            || Self::has_project_pin(&result.spaces, result.instance_space.as_ref());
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
        if (current.taint.bits() & !result.taint.bits()) != 0 {
            let taint = BranchTaint::default();
            taint.merge(&result.taint);
            taint.merge(&current.taint);
            result.taint = taint;
        }
        result.spaces_narrowed = self.spaces_narrowed
            || current.spaces_narrowed
            || result.spaces.len() < current.spaces.len();
        result.normalize(false);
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
            && self.inactive_management_space.is_none()
            && self.human_management
            && self.kind == PrincipalKind::DirectHuman
    }
    pub fn ability_write(&self) -> bool {
        self.ability_write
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
    /// Require an interactive, non-Instance Space owner on an active Space
    /// without project-pinning for irreversible Space-level project lifecycle
    /// operations.
    pub fn authorize_space_owner(&self, space: &Space) -> DomainResult<()> {
        self.authorize_human_management()?;
        let grant = self
            .spaces
            .get(&space.id)
            .ok_or(DomainError::ResourceNotFound)?;
        if grant.project_root.is_some() {
            return Err(DomainError::ResourceNotFound);
        }
        if self.is_instance_space(&space.id) || space.kind == SpaceKind::Instance {
            return Err(DomainError::AccessDenied);
        }
        if grant.role != SpaceRole::Owner {
            return Err(DomainError::AccessDenied);
        }
        if space.lifecycle != SpaceLifecycle::Active {
            return Err(DomainError::SpaceReadOnly);
        }
        Ok(())
    }
    /// Narrow lifecycle-transition authority strictly for an inactive
    /// (`Closing` or `Archived`) Space admitted via `for_inactive_space_management`.
    pub fn authorize_inactive_space_lifecycle(&self, space: &SpaceId) -> DomainResult<()> {
        if self.inactive_management_space.as_ref() != Some(space)
            || !self.human_management
            || self.kind != PrincipalKind::DirectHuman
            || self.in_app_provider.is_some()
            || self.is_search_indexing()
        {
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
        if access == ProposalHumanAccess::ReadOnly {
            fresh.human_management = false;
            fresh.proposal_read = true;
            for grant in fresh.spaces.values_mut() {
                grant.role = SpaceRole::Viewer;
                grant.write_classes.clear();
            }
        } else {
            // Proposals act on behalf of an AgentRun and must never widen its
            // write-class ceiling beyond UserDoc and AgentMemory.
            for grant in fresh.spaces.values_mut() {
                grant
                    .write_classes
                    .retain(|class| matches!(class, DocClass::UserDoc | DocClass::AgentMemory));
            }
        }
        fresh.normalize(false);
        Ok(fresh)
    }

    /// Monotonic read-visibility check for `ExternalMcp` and proposal-read->write
    /// transitions: verifies identity, external mode, and that `fresh` has not
    /// dropped or narrowed any readable Space, `read_classes`, `project_root`,
    /// `instance_space`, or system-ability visibility relative to `self`.
    /// Exhaustively destructures `EngineAuthContext` and `SpaceGrant` so any new
    /// authority field forces an explicit monotonicity rule at compile time.
    pub fn check_external_read_not_narrowed(&self, fresh: &Self) -> DomainResult<()> {
        let Self {
            principal,
            grant,
            kind,
            spaces,
            instance_space,
            inactive_management_space,
            spaces_narrowed: _,
            explicit_project_pinned: _,
            human_management: _,
            proposal_read: _,
            ability_write: _,
            write_space,
            chat_audience,
            chat_episode,
            taint: _,
            keeper,
            in_app_provider,
            credential,
            bearer_scope: _,
            observed_versions: _,
        } = self;

        if fresh.principal != *principal || fresh.grant != *grant || fresh.credential != *credential
        {
            return Err(DomainError::AuthenticationFailed);
        }
        if fresh.kind != *kind
            || fresh.in_app_provider.is_some()
            || in_app_provider.is_some()
            || fresh.keeper.is_some()
            || keeper.is_some()
            || fresh.inactive_management_space.is_some()
            || inactive_management_space.is_some()
            || fresh.is_search_indexing()
            || self.is_search_indexing()
            || fresh.write_space != *write_space
            || fresh.chat_audience != *chat_audience
            || fresh.chat_episode != *chat_episode
        {
            return Err(DomainError::AccessDenied);
        }
        if fresh.instance_space != *instance_space {
            return Err(DomainError::ResourceNotFound);
        }
        for (space_id, base_grant) in spaces {
            let SpaceGrant {
                role: _,
                read_classes: base_read,
                write_classes: _,
                project_root: base_root,
            } = base_grant;
            let Some(fresh_grant) = fresh.spaces.get(space_id) else {
                return Err(DomainError::ResourceNotFound);
            };
            let SpaceGrant {
                role: _,
                read_classes: fresh_read,
                write_classes: _,
                project_root: fresh_root,
            } = fresh_grant;
            if fresh_read.is_empty() || !base_read.is_subset(fresh_read) {
                return Err(DomainError::ResourceNotFound);
            }
            match (base_root, fresh_root) {
                (None, Some(_)) => return Err(DomainError::ResourceNotFound),
                (Some(a), Some(b)) if a != b => return Err(DomainError::ResourceNotFound),
                _ => {}
            }
        }
        if !self.is_explicitly_project_pinned() && fresh.is_explicitly_project_pinned() {
            return Err(DomainError::ResourceNotFound);
        }
        if self.can_view_any_system_ability() && !fresh.can_view_any_system_ability() {
            return Err(DomainError::ResourceNotFound);
        }
        Ok(())
    }

    /// Full 2-tier monotonic check for `ExternalMcp` tool calls and proposal
    /// previews: enforces Tier-2 read visibility (`ResourceNotFound`) BEFORE
    /// Tier-3 write/capability privileges (`AbilityWriteForbidden`, `SpaceReadOnly`,
    /// `AccessDenied`, `CrossSpaceTainted`).
    ///
    /// Tier-3 write/role/scope monotonicity is checked only when `check_writes`
    /// or `require_ability_write` is true, and `Cap::AbilityWrite` loss is
    /// checked only when `require_ability_write` is true.
    pub fn check_external_not_narrowed(
        &self,
        fresh: &Self,
        check_writes: bool,
        require_ability_write: bool,
    ) -> DomainResult<()> {
        self.check_external_read_not_narrowed(fresh)?;
        if !self.is_external_principal() || !fresh.is_external_principal() {
            return Err(DomainError::AccessDenied);
        }
        if check_writes || require_ability_write {
            if self.bearer_scope != Some(BearerScope::Read)
                && fresh.bearer_scope == Some(BearerScope::Read)
            {
                return Err(DomainError::AccessDenied);
            }
            if self.human_management && !fresh.human_management {
                return Err(DomainError::AccessDenied);
            }
            if require_ability_write {
                fresh.authorize_ability_mutation()?;
            }
            for (space_id, base_grant) in &self.spaces {
                let fresh_grant = fresh
                    .spaces
                    .get(space_id)
                    .ok_or(DomainError::ResourceNotFound)?;
                if Self::role_rank(fresh_grant.role) < Self::role_rank(base_grant.role)
                    || !base_grant
                        .write_classes
                        .is_subset(&fresh_grant.write_classes)
                {
                    return Err(DomainError::SpaceReadOnly);
                }
            }
        }
        if (fresh.taint.bits() & !self.taint.bits()) != 0 {
            return Err(DomainError::CrossSpaceTainted);
        }
        Ok(())
    }

    /// Dedicated read authority for the canonical proposal witness.
    pub fn authorize_proposal_read(&self) -> DomainResult<()> {
        if self.kind == PrincipalKind::DirectHuman && self.proposal_read {
            Ok(())
        } else {
            Err(DomainError::ResourceNotFound)
        }
    }
    /// Whether this context is restricted to read-only proposal witness inspection.
    pub fn is_proposal_read(&self) -> bool {
        self.proposal_read
    }
    /// Interactive human session authority (excludes `InAppProvider`,
    /// `ProposalRead`, `SearchIndexing`, and inactive Space management).
    pub fn is_interactive_direct_human(&self) -> bool {
        self.kind == PrincipalKind::DirectHuman
            && !self.is_search_indexing()
            && !self.proposal_read
            && self.inactive_management_space.is_none()
            && self.in_app_provider.is_none()
    }
    /// External human or bearer principal authority (excludes `AgentRun`,
    /// `Keeper`, `InAppProvider`, `ProposalRead`, `SearchIndexing`, and
    /// inactive Space management).
    pub fn is_external_principal(&self) -> bool {
        !self.is_search_indexing()
            && !self.proposal_read
            && self.inactive_management_space.is_none()
            && self.in_app_provider.is_none()
            && matches!(
                self.kind,
                PrincipalKind::DirectHuman | PrincipalKind::Pat | PrincipalKind::OAuth { .. }
            )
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
    /// Shared Space-level metadata visibility guard (active lifecycle,
    /// nonempty read classes, and `Skill`-only readability on `Instance`).
    pub(crate) fn can_view_space_metadata(&self, space: &Space) -> DomainResult<&SpaceGrant> {
        let grant = self
            .spaces
            .get(&space.id)
            .ok_or(DomainError::ResourceNotFound)?;
        if space.lifecycle != SpaceLifecycle::Active
            || (space.kind == SpaceKind::Instance && !grant.read_classes.contains(&DocClass::Skill))
        {
            return Err(DomainError::ResourceNotFound);
        }
        Ok(grant)
    }

    fn has_pinned_ability(&self, space: &SpaceId, note: Option<&NoteId>) -> bool {
        note.is_some_and(|id| {
            self.readonly_abilities().contains(&NoteRef {
                space_id: space.clone(),
                note_id: id.clone(),
            })
        })
    }

    /// Common visibility rule for resources and retained egress witnesses.
    pub(crate) fn can_view_class_in_space(
        &self,
        space: &Space,
        class: DocClass,
        note: Option<&NoteId>,
        project: Option<&FolderId>,
    ) -> DomainResult<()> {
        let grant = self.can_view_space_metadata(space)?;
        if !grant.read_classes.contains(&class)
            || (space.kind == SpaceKind::Instance && class != DocClass::Skill)
        {
            return Err(DomainError::ResourceNotFound);
        }
        if matches!(self.kind, PrincipalKind::Keeper(_)) && class == DocClass::Skill {
            if !self.has_pinned_ability(&space.id, note) {
                return Err(DomainError::ResourceNotFound);
            }
            if project.is_none() && !self.readonly_abilities_in_project_only() {
                return Ok(());
            }
        }
        if !grant.allows_project(project) {
            return Err(DomainError::ResourceNotFound);
        }
        Ok(())
    }

    /// Memory and ability grants apply to those documents only. Neither grants
    /// authority to change the containing folder or its write lock.
    pub fn folder_mutation_class(&self, space: &SpaceId) -> DomainResult<DocClass> {
        self.authorize_space_write_static(space)?;
        let grant = self
            .spaces
            .get(space)
            .ok_or(DomainError::ResourceNotFound)?;
        if self.is_instance_space(space) {
            if grant.write_classes.contains(&DocClass::Skill)
                && grant.read_classes.contains(&DocClass::Skill)
            {
                self.authorize_ability_mutation()?;
                return Ok(DocClass::Skill);
            }
            return Err(DomainError::SpaceReadOnly);
        }
        if grant.write_classes.contains(&DocClass::UserDoc)
            && grant.read_classes.contains(&DocClass::UserDoc)
        {
            return Ok(DocClass::UserDoc);
        }
        if let Some(class) = grant.write_classes.iter().copied().find(|class| {
            !matches!(class, DocClass::AgentMemory | DocClass::Skill)
                && (grant.project_root.is_none() || *class != DocClass::Profile)
                && grant.read_classes.contains(class)
        }) {
            return Ok(class);
        }
        if grant
            .write_classes
            .iter()
            .any(|class| !matches!(class, DocClass::AgentMemory | DocClass::Skill))
        {
            return Err(DomainError::ResourceNotFound);
        }
        Err(DomainError::SpaceReadOnly)
    }

    /// Metadata visibility check that never mutates shared branch taint.
    /// Content reading and provider egress must still call `check_folder_read`
    /// and commit the returned `PendingTaint` on delivery.
    pub fn can_view_folder(&self, space: &Space, project: Option<&FolderId>) -> DomainResult<()> {
        if !self.can_view_space_metadata(space)?.allows_project(project) {
            return Err(DomainError::ResourceNotFound);
        }
        Ok(())
    }
    /// Metadata visibility check that never mutates shared branch taint.
    /// Content reading and provider egress must still call `check_read` and
    /// commit the returned `PendingTaint` on delivery.
    pub fn can_view_resource(&self, resource: &ResourceFacts) -> DomainResult<()> {
        if resource.class == DocClass::Skill
            && resource.project.is_none()
            && !resource.space_ability
            && !self.can_access_space_wide(&resource.space.id)
        {
            return Err(DomainError::ResourceNotFound);
        }
        self.can_view_class_in_space(
            &resource.space,
            resource.class,
            resource.note.as_ref(),
            resource.project.as_ref(),
        )
    }
    /// Checks whether a `DocClass::Skill` note is visible for slug-shadowing
    /// resolution during schedule approval pinning (bypassing a Keeper's
    /// pinned-skill mask while still honoring Space lifecycle, `Skill` read
    /// classes, and project confinement).
    pub fn can_view_skill_for_shadowing(
        &self,
        resource: &ResourceFacts,
        is_space_scope: bool,
    ) -> bool {
        let Some(grant) = self.spaces.get(&resource.space.id) else {
            return false;
        };
        if resource.space.lifecycle != SpaceLifecycle::Active
            || resource.class != DocClass::Skill
            || !grant.read_classes.contains(&DocClass::Skill)
        {
            return false;
        }
        grant.allows_project(resource.project.as_ref())
            || (matches!(self.kind, PrincipalKind::Keeper(_))
                && !self.readonly_abilities_in_project_only()
                && is_space_scope
                && resource.project.is_none())
    }
    fn pending_space_read(&self, space: &Space) -> PendingTaint {
        let external = space.kind != SpaceKind::Instance
            && self.write_space.as_ref().is_some_and(|id| id != &space.id);
        PendingTaint::from_external(external)
    }

    /// Pure Space-boundary read check: returns `Err(ResourceNotFound)` if the
    /// caller lacks membership or the Space is inactive (zero taint), `CLEAN`
    /// for `SpaceKind::Instance` or the caller's own `pinned_write_space` (or
    /// unpinned callers), and `PendingTaint::external()` for any foreign
    /// non-Instance Active admitted Space.
    pub fn check_space_boundary(&self, space: &Space) -> DomainResult<PendingTaint> {
        self.can_view_space_metadata(space)?;
        Ok(self.pending_space_read(space))
    }
    /// Space-level metadata requires a whole-Space grant, even when the
    /// physical root is also a project.
    pub fn check_space_wide_read(&self, space: &Space) -> DomainResult<PendingTaint> {
        self.check_folder_read(space, None)
    }

    /// Folder metadata has no document class. It still requires a nonempty read
    /// grant and current project, and returns a linear `PendingTaint` so callers
    /// commit cross-space branch taint only upon actual delivery.
    /// `SpaceKind::Instance` reads are exempt from cross-space branch taint.
    pub fn check_folder_read(
        &self,
        space: &Space,
        project: Option<&FolderId>,
    ) -> DomainResult<PendingTaint> {
        self.can_view_folder(space, project)?;
        Ok(self.pending_space_read(space))
    }
    /// Pure read authorization check returning a linear `PendingTaint` that must
    /// be committed only once the checked resource is delivered.
    pub fn check_read(&self, resource: &ResourceFacts) -> DomainResult<PendingTaint> {
        self.can_view_resource(resource)?;
        Ok(self.pending_space_read(&resource.space))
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
    /// actually delivered to the caller, preserving all persisted taint bits.
    pub fn mark_chat_read_taint_mask(&self, space: &Space, taint_mask: u32) {
        let mut bits = taint_mask;
        if self.write_space.as_ref().is_some_and(|id| id != &space.id) {
            bits |= TAINT_EXTERNAL_SPACE;
        }
        if bits != 0 {
            self.taint.mark_bits(bits);
        }
    }
    /// Marks branch taint after a chat thread has passed visibility checks and is
    /// actually delivered to the caller.
    pub fn mark_chat_read_taint(&self, space: &Space, tainted: bool) {
        self.mark_chat_read_taint_mask(space, if tainted { TAINT_EXTERNAL_SPACE } else { 0 });
    }
    /// Pure chat thread read authorization preserving the full monotonic taint
    /// bitmask from `chat_threads.ext_space_tainted_mask`.
    pub fn check_chat_thread_read_mask(
        &self,
        space: &Space,
        thread: &ChatThreadId,
        kind: crate::ports::ChatThreadKind,
        owner: &PrincipalId,
        project: Option<&FolderId>,
        taint_mask: u32,
    ) -> DomainResult<PendingTaint> {
        self.can_view_chat_thread(space, thread, kind, owner, project, taint_mask != 0)?;
        let mut bits = taint_mask;
        if self.write_space.as_ref().is_some_and(|id| id != &space.id) {
            bits |= TAINT_EXTERNAL_SPACE;
        }
        Ok(PendingTaint::from_bits(bits))
    }
    /// Pure chat thread read authorization, enforcing Space membership, Personal
    /// thread ownership, ChatAudience::Shared isolation, project pin and taint,
    /// returning a linear `PendingTaint` to commit upon delivery.
    pub fn check_chat_thread_read(
        &self,
        space: &Space,
        thread: &ChatThreadId,
        kind: crate::ports::ChatThreadKind,
        owner: &PrincipalId,
        project: Option<&FolderId>,
        tainted: bool,
    ) -> DomainResult<PendingTaint> {
        self.check_chat_thread_read_mask(
            space,
            thread,
            kind,
            owner,
            project,
            if tainted { TAINT_EXTERNAL_SPACE } else { 0 },
        )
    }
    /// Pure chat provenance read check preserving the full monotonic taint
    /// bitmask from `chat_threads.ext_space_tainted_mask`. Project-scoped grants
    /// may read only chat transcripts explicitly pinned to their exact project.
    pub fn check_chat_read_mask(
        &self,
        space: &Space,
        project: Option<&FolderId>,
        taint_mask: u32,
    ) -> DomainResult<PendingTaint> {
        self.can_view_chat(space, project, taint_mask != 0)?;
        let mut bits = taint_mask;
        if self.write_space.as_ref().is_some_and(|id| id != &space.id) {
            bits |= TAINT_EXTERNAL_SPACE;
        }
        Ok(PendingTaint::from_bits(bits))
    }

    /// Pure chat provenance read check. Project-scoped grants may read only chat
    /// transcripts explicitly pinned to their exact project.
    pub fn check_chat_read(
        &self,
        space: &Space,
        project: Option<&FolderId>,
        tainted: bool,
    ) -> DomainResult<PendingTaint> {
        self.check_chat_read_mask(
            space,
            project,
            if tainted { TAINT_EXTERNAL_SPACE } else { 0 },
        )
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
        if space.lifecycle != SpaceLifecycle::Active {
            return Err(DomainError::ResourceNotFound);
        }
        if !grant.allows_project(project) {
            return Err(DomainError::ResourceNotFound);
        }
        if tainted && space.kind == SpaceKind::Shared {
            return Err(DomainError::CrossSpaceTainted);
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

    /// Static Space-write authorization checks that depend only on caller grants
    /// and taint (membership -> taint -> role/bearer/indexing/write-space pin).
    pub fn authorize_space_write_static(&self, space_id: &SpaceId) -> DomainResult<()> {
        let grant = self
            .spaces
            .get(space_id)
            .ok_or(DomainError::ResourceNotFound)?;
        if self.taint.is_tainted() {
            return Err(DomainError::CrossSpaceTainted);
        }
        if grant.role == SpaceRole::Viewer
            || self.bearer_scope == Some(BearerScope::Read)
            || (matches!(self.kind, PrincipalKind::Pat | PrincipalKind::OAuth { .. })
                && self.bearer_scope != Some(BearerScope::Write))
            || self.is_search_indexing()
            || self.write_space.as_ref().is_some_and(|pin| pin != space_id)
        {
            return Err(DomainError::SpaceReadOnly);
        }
        Ok(())
    }

    /// Admission shared by direct document mutations and whole-Space jobs.
    pub fn authorize_space_write(&self, space: &Space) -> DomainResult<()> {
        self.authorize_space_write_static(&space.id)?;
        if space.lifecycle != SpaceLifecycle::Active {
            return Err(DomainError::SpaceReadOnly);
        }
        Ok(())
    }

    /// Exhaustive positive allowlist for Space-level content jobs. Only an interactive
    /// `DirectHuman` (never `Pat`, `OAuth`, `Keeper`, `AgentRun`, `SearchIndexing`,
    /// `InAppProvider`, `proposal_read`, or `inactive_management_space`) may read
    /// or mutate Space-level content jobs.
    fn is_direct_human_job_actor(&self) -> bool {
        match self.kind {
            PrincipalKind::DirectHuman
                if self.in_app_provider.is_none()
                    && !self.proposal_read
                    && self.inactive_management_space.is_none()
                    && self.keeper_log().is_none()
                    && self.chat_audience.is_none() =>
            {
                true
            }
            PrincipalKind::DirectHuman
            | PrincipalKind::Pat
            | PrincipalKind::OAuth { .. }
            | PrincipalKind::Keeper(_)
            | PrincipalKind::AgentRun(_)
            | PrincipalKind::SearchIndexing => false,
        }
    }

    /// Untainted visibility check for a Space-level content job.
    ///
    /// Enforces the exhaustive `DirectHuman` allowlist, whole-Space membership
    /// (never project-pinned), active Space lifecycle, non-Instance access, and
    /// blocks `Export { encrypted: true, .. }` unless the caller holds
    /// `DocClass::EncryptedNote` read access. A Space export requires every class.
    pub fn can_view_job_kind(&self, space: &Space, kind: &ContentJobKind) -> DomainResult<()> {
        if !self.is_direct_human_job_actor() {
            return Err(DomainError::ResourceNotFound);
        }
        let grant = self
            .spaces
            .get(&space.id)
            .ok_or(DomainError::ResourceNotFound)?;
        if space.lifecycle != SpaceLifecycle::Active || grant.project_root.is_some() {
            return Err(DomainError::ResourceNotFound);
        }
        self.can_view_chat(space, None, false)?;
        if matches!(kind, ContentJobKind::ExportSpace { .. })
            && grant.read_classes != DocClass::all()
        {
            return Err(DomainError::ResourceNotFound);
        }
        if matches!(
            kind,
            ContentJobKind::Export {
                encrypted: true,
                ..
            }
        ) && !grant.read_classes.contains(&DocClass::EncryptedNote)
        {
            return Err(DomainError::ResourceNotFound);
        }
        Ok(())
    }

    /// Pure read authorization for Space-level job metadata returning `PendingTaint`.
    /// Enforces the exhaustive `DirectHuman` allowlist, and when `kind` is `Some`,
    /// validates `can_view_job_kind` before producing taint.
    pub fn check_job_read(
        &self,
        space: &Space,
        kind: Option<&ContentJobKind>,
    ) -> DomainResult<PendingTaint> {
        if !self.is_direct_human_job_actor() {
            return Err(DomainError::ResourceNotFound);
        }
        if let Some(kind) = kind {
            self.can_view_job_kind(space, kind)?;
        } else {
            let grant = self
                .spaces
                .get(&space.id)
                .ok_or(DomainError::ResourceNotFound)?;
            if space.lifecycle != SpaceLifecycle::Active || grant.project_root.is_some() {
                return Err(DomainError::ResourceNotFound);
            }
        }
        self.check_chat_read(space, None, false)
    }

    /// Only an interactive `DirectHuman` with unpinned `DocClass::UserDoc` write
    /// access may create or cancel Space jobs. Encrypted exports also require
    /// `DocClass::EncryptedNote` read access. Backup and restore use separate
    /// installation maintenance authority, even for a Space owner.
    pub fn authorize_job_write(
        &self,
        space: &Space,
        kind: Option<&ContentJobKind>,
    ) -> DomainResult<()> {
        self.authorize_space_write(space)?;
        if space.kind == SpaceKind::Instance {
            return Err(DomainError::AccessDenied);
        }
        let grant = self
            .spaces
            .get(&space.id)
            .ok_or(DomainError::ResourceNotFound)?;
        if grant.project_root.is_some() {
            return Err(DomainError::SpaceReadOnly);
        }
        if !self.is_direct_human_job_actor() {
            return Err(DomainError::AccessDenied);
        }
        if !grant.write_classes.contains(&DocClass::UserDoc) {
            return Err(DomainError::AccessDenied);
        }
        if let Some(job_kind) = kind {
            match job_kind {
                ContentJobKind::Backup | ContentJobKind::Restore { .. } => {
                    return Err(DomainError::AccessDenied);
                }
                ContentJobKind::ExportSpace { .. } => {
                    if grant.read_classes != DocClass::all() {
                        return Err(DomainError::AccessDenied);
                    }
                }
                ContentJobKind::Export {
                    encrypted: true, ..
                } => {
                    if !grant.read_classes.contains(&DocClass::EncryptedNote) {
                        return Err(DomainError::AccessDenied);
                    }
                }
                ContentJobKind::Export {
                    encrypted: false, ..
                }
                | ContentJobKind::Import { .. }
                | ContentJobKind::Reindex
                | ContentJobKind::Reembed { .. } => {}
            }
        }
        Ok(())
    }

    /// Single source of truth for authorizing ability mute/unmute mutations across
    /// control-plane and MCP adapters.
    pub fn authorize_ability_mute(&self, ability: &AbilityIdentity) -> DomainResult<()> {
        if !(self.human_management() || self.has_cap(Cap::AbilityWrite)) {
            return Err(DomainError::AbilityWriteForbidden);
        }
        if self.taint.is_tainted() {
            return Err(DomainError::CrossSpaceTainted);
        }
        match ability {
            AbilityIdentity::System { .. } => {
                if self.is_space_narrowed()
                    || self.is_explicitly_project_pinned()
                    || self
                        .spaces
                        .values()
                        .any(|grant| grant.project_root.is_some())
                    || !self
                        .spaces
                        .values()
                        .any(|grant| grant.read_classes.contains(&DocClass::Skill))
                {
                    return Err(DomainError::AbilityWriteForbidden);
                }
            }
            AbilityIdentity::Note { note } => {
                let grant = self.spaces.get(&note.space_id).ok_or_else(|| {
                    if self.human_management() {
                        DomainError::ResourceNotFound
                    } else {
                        DomainError::AccessDenied
                    }
                })?;
                if !grant.read_classes.contains(&DocClass::Skill)
                    || grant.project_root.is_some()
                    || (self.is_instance_space(&note.space_id)
                        && (self.is_space_narrowed()
                            || self.is_explicitly_project_pinned()
                            || self
                                .spaces
                                .values()
                                .any(|other| other.project_root.is_some())))
                {
                    return Err(DomainError::AbilityWriteForbidden);
                }
            }
        }
        Ok(())
    }

    /// Static Space-level direct-write admission (excluding blind `AgentMemory`
    /// slot appends): equivalent to `self.direct_write_probe_class(space).is_ok()`,
    /// i.e. at least one class in `grant.write_classes` passes
    /// `authorize_direct_class_write(space, class, false)` (requiring
    /// `Cap::AbilityWrite` whenever `DocClass::Skill` is the sole writable class,
    /// on both `SpaceKind::Instance` and non-`Instance` Spaces).
    pub fn authorize_direct_space_write(&self, space: &Space) -> DomainResult<()> {
        self.direct_write_probe_class(space).map(|_| ())
    }

    /// Static class-level direct-write admission (excluding blind `AgentMemory`
    /// slot appends). When `existing_resource` is true (existing note or subtree
    /// scan), a class absent from both `read_classes` and `write_classes` collapses
    /// to `ResourceNotFound`. Under `InAppProvider`, any class absent from live
    /// `read_classes` collapses to `ResourceNotFound`. Under a `project_root` pin,
    /// Space-service `DocClass::Profile` collapses to `ResourceNotFound`.
    pub fn authorize_direct_class_write_static(
        &self,
        space_id: &SpaceId,
        class: DocClass,
        existing_resource: bool,
    ) -> DomainResult<()> {
        self.authorize_space_write_static(space_id)?;
        let grant = self
            .spaces
            .get(space_id)
            .ok_or(DomainError::ResourceNotFound)?;
        if (self.in_app_provider.is_some() && !grant.read_classes.contains(&class))
            || (grant.project_root.is_some() && class == DocClass::Profile)
            || (existing_resource
                && !grant.read_classes.contains(&class)
                && !grant.write_classes.contains(&class))
        {
            return Err(DomainError::ResourceNotFound);
        }
        if class == DocClass::Skill {
            self.authorize_ability_mutation()?;
        }
        if !grant.write_classes.contains(&class) {
            return Err(DomainError::SpaceReadOnly);
        }
        Ok(())
    }

    /// Check direct class admission against the live Space lifecycle and kind.
    pub fn authorize_direct_class_write(
        &self,
        space: &Space,
        class: DocClass,
        existing_resource: bool,
    ) -> DomainResult<()> {
        self.authorize_space_write(space)?;
        self.authorize_direct_class_write_static(&space.id, class, existing_resource)?;
        if space.kind == SpaceKind::Instance && class != DocClass::Skill {
            return Err(DomainError::SpaceReadOnly);
        }
        Ok(())
    }

    /// Choose a representative directly-writable `DocClass` for Space-level
    /// folder/root probes (such as zero-note rollbacks), strictly equivalent to
    /// `∃ c ∈ grant.write_classes: authorize_direct_class_write(space, c, false).is_ok()`.
    /// Prefers non-`Skill` classes on non-`Instance` Spaces and respects
    /// `InAppProvider` live read consent so blind `AgentMemory` is never picked
    /// over a consented class.
    pub fn direct_write_probe_class(&self, space: &Space) -> DomainResult<DocClass> {
        self.authorize_space_write(space)?;
        let grant = self
            .spaces
            .get(&space.id)
            .ok_or(DomainError::ResourceNotFound)?;
        if grant.write_classes.is_empty() {
            return Err(DomainError::SpaceReadOnly);
        }
        let mut saw_ability_forbidden = false;
        let mut saw_not_found = false;
        let mut skill_ok = false;
        for &class in &grant.write_classes {
            match self.authorize_direct_class_write(space, class, false) {
                Ok(()) if class != DocClass::Skill => return Ok(class),
                Ok(()) => skill_ok = true,
                Err(DomainError::AbilityWriteForbidden) => saw_ability_forbidden = true,
                Err(DomainError::ResourceNotFound) => saw_not_found = true,
                Err(_) => {}
            }
        }
        if skill_ok {
            return Ok(DocClass::Skill);
        }
        if saw_ability_forbidden {
            return Err(DomainError::AbilityWriteForbidden);
        }
        if saw_not_found {
            return Err(DomainError::ResourceNotFound);
        }
        Err(DomainError::SpaceReadOnly)
    }

    /// Authorize a direct (non-blind-memory) write from `before` to `after`.
    /// Under `InAppProvider`, requires live `read_classes` consent on each
    /// resource's class (collapsing missing consent — including unconsented
    /// `AgentMemory` — to `ResourceNotFound`).
    pub fn authorize_direct_write(
        &self,
        before: &ResourceFacts,
        after: &ResourceFacts,
    ) -> DomainResult<()> {
        self.authorize_direct_write_inner(before, after, false)
    }

    /// Authorize a write to a fixed `AgentMemory` slot (`append_memory`), where
    /// an `InAppProvider` may hold blind `AgentMemory` write rights without
    /// `AgentMemory` read consent. Rejects non-`AgentMemory` resources after
    /// verifying Space and project membership.
    pub fn authorize_memory_slot_write(
        &self,
        before: &ResourceFacts,
        after: &ResourceFacts,
    ) -> DomainResult<()> {
        self.authorize_direct_write_inner(before, after, true)
    }

    fn authorize_memory_target_preamble(
        &self,
        space: &SpaceId,
        target: &crate::ports::MemoryTarget,
    ) -> DomainResult<&SpaceGrant> {
        let grant = self
            .spaces
            .get(space)
            .ok_or(DomainError::ResourceNotFound)?;
        if let crate::ports::MemoryTarget::User { owner } = target
            && owner != self.principal()
        {
            return Err(DomainError::ResourceNotFound);
        }
        if self.taint.is_tainted() {
            return Err(DomainError::CrossSpaceTainted);
        }
        if self.is_instance_space(space) {
            return Err(DomainError::ResourceNotFound);
        }
        if matches!(target, crate::ports::MemoryTarget::User { .. }) && grant.project_root.is_some()
        {
            return Err(DomainError::ResourceNotFound);
        }
        Ok(grant)
    }

    /// Static pre-lookup authorization for `inspect_memory_target` before loading
    /// the live `Space` record. Strict prefix of
    /// [`Self::authorize_memory_target_in_space`]: checks Space membership,
    /// wrong-owner `User`, cross-space taint, `Instance`/project-pinned `User`,
    /// and static Space writeability while deferring Space lifecycle, `Project`
    /// pin matching, and `AgentMemory` read/write class checks to
    /// [`Self::authorize_memory_target_in_space`].
    pub fn authorize_memory_target_static(
        &self,
        space: &SpaceId,
        target: &crate::ports::MemoryTarget,
    ) -> DomainResult<()> {
        let _ = self.authorize_memory_target_preamble(space, target)?;
        self.authorize_space_write_static(space)
    }

    /// Live Space authorization for `inspect_memory_target`, `append_memory`, and
    /// `ReplayPolicy::Memory`.
    /// Precedence (shared across control plane, canonical catalog, and replay):
    /// 1. Space membership (`ResourceNotFound`) and wrong-owner `User` (`ResourceNotFound`)
    /// 2. Cross-space taint (`CrossSpaceTainted`)
    /// 3. `Instance` Spaces and project-pinned/non-personal `User` memory (`ResourceNotFound`)
    /// 4. Space writeability & lifecycle (`SpaceReadOnly`)
    /// 5. `Project` target Space/project-pin match (`ResourceNotFound`)
    /// 6. `AgentMemory` read/write class access (`ResourceNotFound` / `SpaceReadOnly`)
    pub fn authorize_memory_target_in_space(
        &self,
        space: &Space,
        space_owner: Option<&PrincipalId>,
        target: &crate::ports::MemoryTarget,
        conditional: bool,
    ) -> DomainResult<()> {
        let grant = self.authorize_memory_target_preamble(&space.id, target)?;
        if space.kind == SpaceKind::Instance {
            return Err(DomainError::ResourceNotFound);
        }
        if let crate::ports::MemoryTarget::User { owner } = target
            && (space_owner.is_some_and(|expected| owner != expected)
                || space.kind != SpaceKind::Personal)
        {
            return Err(DomainError::ResourceNotFound);
        }
        self.authorize_space_write(space)?;
        if let crate::ports::MemoryTarget::Project { folder } = target
            && (folder.space_id != space.id || !grant.allows_project(Some(&folder.folder_id)))
        {
            return Err(DomainError::ResourceNotFound);
        }
        self.authorize_memory_class_access(grant, conditional)
    }

    /// Admit a direct memory append before resolving a project or user slot.
    pub fn authorize_memory_write_static(
        &self,
        space_id: &SpaceId,
        conditional: bool,
    ) -> DomainResult<()> {
        if self.is_instance_space(space_id) {
            return Err(DomainError::ResourceNotFound);
        }
        self.authorize_space_write_static(space_id)?;
        let grant = self
            .spaces
            .get(space_id)
            .ok_or(DomainError::ResourceNotFound)?;
        self.authorize_memory_class_access(grant, conditional)
    }

    fn authorize_memory_class_access(
        &self,
        grant: &SpaceGrant,
        conditional: bool,
    ) -> DomainResult<()> {
        if (self.in_app_provider().is_none() || conditional)
            && !grant.read_classes.contains(&DocClass::AgentMemory)
        {
            return Err(DomainError::ResourceNotFound);
        }
        if !grant.write_classes.contains(&DocClass::AgentMemory) {
            return Err(DomainError::SpaceReadOnly);
        }
        Ok(())
    }

    fn authorize_direct_write_inner(
        &self,
        before: &ResourceFacts,
        after: &ResourceFacts,
        allow_blind_memory: bool,
    ) -> DomainResult<()> {
        for resource in [before, after] {
            self.authorize_space_write(&resource.space)?;
            let grant = self
                .spaces
                .get(&resource.space.id)
                .ok_or(DomainError::ResourceNotFound)?;
            if !grant.allows_project(resource.project.as_ref())
                || (matches!(self.kind, PrincipalKind::Keeper(_))
                    && resource.class == DocClass::Skill
                    && !self.has_pinned_ability(&resource.space.id, resource.note.as_ref()))
            {
                return Err(DomainError::ResourceNotFound);
            }
            if allow_blind_memory {
                if resource.class != DocClass::AgentMemory {
                    return Err(DomainError::validation(ValidationReason::ClassMismatch));
                }
                if resource.note.is_some()
                    && !grant.read_classes.contains(&resource.class)
                    && !grant.write_classes.contains(&resource.class)
                {
                    return Err(DomainError::ResourceNotFound);
                }
                if resource.folder_write_locked
                    || !grant.write_classes.contains(&resource.class)
                    || resource.space.kind == SpaceKind::Instance
                {
                    return Err(DomainError::SpaceReadOnly);
                }
            } else {
                self.authorize_direct_class_write(
                    &resource.space,
                    resource.class,
                    resource.note.is_some(),
                )?;
                if resource.folder_write_locked {
                    return Err(DomainError::SpaceReadOnly);
                }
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

    #[test]
    fn pending_taint_does_not_commit_on_rate_limited_backpressure() {
        assert!(!PendingTaint::commits_on_error(
            &crate::error::PortError::Domain(DomainError::AuthenticationFailed)
        ));
        assert!(!PendingTaint::commits_on_error(
            &crate::error::PortError::Domain(DomainError::RateLimited {
                retry_after_ms: 100,
                budget: crate::error::BudgetKind::Concurrency,
            })
        ));
        assert!(PendingTaint::commits_on_error(
            &crate::error::PortError::Domain(DomainError::ResourceNotFound)
        ));
    }

    #[test]
    fn keeper_space_root_pinned_ability_cannot_read_after_move_into_sibling_project() {
        let (space_id, human) = sample_human();
        let proj_a = FolderId::from_bytes([0x51; 16]);
        let proj_b = FolderId::from_bytes([0x52; 16]);
        let skill_note = NoteId::from_bytes([0x53; 16]);
        let pinned = NoteRef {
            space_id: space_id.clone(),
            note_id: skill_note.clone(),
        };
        let keeper = human
            .for_keeper(
                AgentRunId::from_bytes([0x54; 16]),
                space_id.clone(),
                Some(proj_a.clone()),
                BTreeSet::from([pinned.clone()]),
            )
            .expect("project-scoped keeper");
        let root_folder = FolderId::from_bytes([0x50; 16]);
        let space = Space {
            id: space_id.clone(),
            kind: SpaceKind::Personal,
            lifecycle: SpaceLifecycle::Active,
        };
        // Still at Space root (project: None): visible as approved Space-root skill.
        let space_root_skill = ResourceFacts {
            space: space.clone(),
            class: DocClass::Skill,
            note: Some(skill_note.clone()),
            ancestor_folders: vec![FolderId::from_bytes([0x55; 16]), root_folder.clone()],
            project: None,
            space_ability: true,
            folder_write_locked: false,
        };
        assert!(keeper.can_view_resource(&space_root_skill).is_ok());
        let ordinary = ResourceFacts {
            space_ability: false,
            ..space_root_skill.clone()
        };
        assert_eq!(
            keeper.can_view_resource(&ordinary),
            Err(DomainError::ResourceNotFound)
        );
        assert!(
            keeper
                .can_view_class_in_space(&space, DocClass::Skill, Some(&pinned.note_id), None)
                .is_ok()
        );
        // Moved into sibling project B: must be rejected by project_root confinement.
        let moved_to_sibling = ResourceFacts {
            ancestor_folders: vec![
                FolderId::from_bytes([0x56; 16]),
                proj_b.clone(),
                root_folder,
            ],
            project: Some(proj_b.clone()),
            ..space_root_skill
        };
        assert!(matches!(
            keeper.can_view_resource(&moved_to_sibling),
            Err(DomainError::ResourceNotFound)
        ));
        assert!(matches!(
            keeper.can_view_class_in_space(
                &space,
                DocClass::Skill,
                Some(&pinned.note_id),
                Some(&proj_b)
            ),
            Err(DomainError::ResourceNotFound)
        ));
    }

    #[test]
    fn in_app_provider_revoking_read_consent_narrows_non_memory_writes_and_isolates_blind_memory() {
        let (space_id, human) = sample_human();
        let run = AgentRunId::from_bytes([0x61; 16]);
        let agent = human
            .for_agent_run(
                run,
                space_id.clone(),
                ChatAudience::Personal,
                human.spaces().clone(),
            )
            .expect("agent run");
        // Provider consents ONLY to Profile reads (revoking UserDoc and omitting AgentMemory).
        let iap = agent
            .for_in_app_provider(
                InAppProviderScope {
                    provider: ProviderResourceId::from_bytes([0x62; 16]),
                    model: ModelProfileId::from_bytes([0x63; 16]),
                    primary_space: space_id.clone(),
                    primary_project: None,
                    primary_classes: BTreeSet::from([DocClass::Profile]),
                },
                BTreeMap::from([(
                    space_id.clone(),
                    ProviderSpaceGrant {
                        read_classes: BTreeSet::from([DocClass::Profile]),
                        project_root: None,
                    },
                )]),
            )
            .expect("in-app provider");

        let grant = iap.spaces().get(&space_id).expect("space grant");
        assert!(grant.read_classes.contains(&DocClass::Profile));
        assert!(!grant.read_classes.contains(&DocClass::UserDoc));
        assert!(!grant.read_classes.contains(&DocClass::AgentMemory));
        // Non-AgentMemory write_classes are narrowed to live read consent; blind AgentMemory stays.
        assert!(!grant.write_classes.contains(&DocClass::UserDoc));
        assert!(grant.write_classes.contains(&DocClass::Profile));
        assert!(grant.write_classes.contains(&DocClass::AgentMemory));

        let space = Space {
            id: space_id.clone(),
            kind: SpaceKind::Personal,
            lifecycle: SpaceLifecycle::Active,
        };
        let make_facts = |class, note| ResourceFacts {
            space: space.clone(),
            class,
            note,
            ancestor_folders: vec![FolderId::from_bytes([0x64; 16])],
            project: None,
            space_ability: false,
            folder_write_locked: false,
        };
        let user_doc = make_facts(DocClass::UserDoc, None);
        let memory_slot = make_facts(DocClass::AgentMemory, None);
        let memory_note = make_facts(DocClass::AgentMemory, Some(NoteId::from_bytes([0x65; 16])));

        // Direct writes to revoked UserDoc or unconsented AgentMemory collapse to ResourceNotFound.
        assert_eq!(
            iap.authorize_direct_write(&user_doc, &user_doc),
            Err(DomainError::ResourceNotFound)
        );
        assert_eq!(
            iap.authorize_direct_write(&memory_slot, &memory_slot),
            Err(DomainError::ResourceNotFound)
        );
        assert_eq!(
            iap.authorize_direct_write(&memory_note, &memory_note),
            Err(DomainError::ResourceNotFound)
        );
        // Only explicit memory-slot blind writes admit unconsented AgentMemory, and
        // authorize_memory_slot_write rejects non-AgentMemory classes even when consented.
        let profile = make_facts(DocClass::Profile, None);
        assert!(
            iap.authorize_memory_slot_write(&memory_slot, &memory_slot)
                .is_ok()
        );
        assert!(matches!(
            iap.authorize_memory_slot_write(&user_doc, &user_doc),
            Err(DomainError::ValidationFailed { diagnostic })
                if diagnostic.reason == ValidationReason::ClassMismatch
        ));
        assert!(matches!(
            iap.authorize_memory_slot_write(&profile, &profile),
            Err(DomainError::ValidationFailed { diagnostic })
                if diagnostic.reason == ValidationReason::ClassMismatch
        ));

        // Direct-write SSOT helpers choose consented Profile over blind AgentMemory and
        // reject blind AgentMemory for direct writes.
        assert!(iap.authorize_direct_space_write(&space).is_ok());
        assert_eq!(iap.direct_write_probe_class(&space), Ok(DocClass::Profile));
        assert_eq!(
            iap.authorize_direct_class_write(&space, DocClass::AgentMemory, true),
            Err(DomainError::ResourceNotFound)
        );
        assert!(
            iap.authorize_direct_class_write(&space, DocClass::Profile, true)
                .is_ok()
        );

        // Skill-only non-Instance grant without Cap::AbilityWrite has zero directly-writable
        // classes and must fail AbilityWriteForbidden in authorize_direct_space_write and
        // direct_write_probe_class.
        let skill_only_iap = agent
            .for_in_app_provider(
                InAppProviderScope {
                    provider: ProviderResourceId::from_bytes([0x66; 16]),
                    model: ModelProfileId::from_bytes([0x67; 16]),
                    primary_space: space_id.clone(),
                    primary_project: None,
                    primary_classes: BTreeSet::from([DocClass::Skill]),
                },
                BTreeMap::from([(
                    space_id.clone(),
                    ProviderSpaceGrant {
                        read_classes: BTreeSet::from([DocClass::Skill]),
                        project_root: None,
                    },
                )]),
            )
            .expect("skill-only in-app provider");
        assert_eq!(
            skill_only_iap.authorize_direct_space_write(&space),
            Err(DomainError::AbilityWriteForbidden)
        );
        assert_eq!(
            skill_only_iap.direct_write_probe_class(&space),
            Err(DomainError::AbilityWriteForbidden)
        );

        // Project-pinned Profile-only grant has zero directly-writable classes inside the
        // project and must fail ResourceNotFound in folder_mutation_class and space/class checks.
        let proj_id = FolderId::from_bytes([0x68; 16]);
        let pinned_profile_spaces = BTreeMap::from([(
            space_id.clone(),
            SpaceGrant {
                role: SpaceRole::Owner,
                read_classes: BTreeSet::from([DocClass::Profile]),
                write_classes: BTreeSet::from([DocClass::Profile]),
                project_root: Some(proj_id),
            },
        )]);
        let pinned_profile_auth = human
            .for_agent_run(
                AgentRunId::from_bytes([0x69; 16]),
                space_id.clone(),
                ChatAudience::Personal,
                pinned_profile_spaces,
            )
            .expect("pinned profile agent run");
        assert_eq!(
            pinned_profile_auth.folder_mutation_class(&space_id),
            Err(DomainError::ResourceNotFound)
        );
        assert_eq!(
            pinned_profile_auth.authorize_direct_space_write(&space),
            Err(DomainError::ResourceNotFound)
        );
        assert_eq!(
            pinned_profile_auth.authorize_direct_class_write(&space, DocClass::Profile, false),
            Err(DomainError::ResourceNotFound)
        );
    }

    #[test]
    fn revalidate_secondary_in_app_provider_enforces_preconditions_and_narrows() {
        let owner = PrincipalId::from_bytes([0x63; 16]);
        let primary_space = SpaceId::from_bytes([0x64; 16]);
        let secondary_space = SpaceId::from_bytes([0x65; 16]);
        let project_id = FolderId::from_bytes([0x66; 16]);
        let spaces = BTreeMap::from([
            (
                primary_space.clone(),
                SpaceGrant {
                    role: SpaceRole::Owner,
                    read_classes: BTreeSet::from([DocClass::UserDoc, DocClass::AgentMemory]),
                    write_classes: BTreeSet::from([DocClass::UserDoc, DocClass::AgentMemory]),
                    project_root: None,
                },
            ),
            (
                secondary_space.clone(),
                SpaceGrant {
                    role: SpaceRole::Editor,
                    read_classes: BTreeSet::from([DocClass::UserDoc, DocClass::Skill]),
                    write_classes: BTreeSet::from([DocClass::UserDoc]),
                    project_root: None,
                },
            ),
        ]);
        let iap_full = EngineAuthContext::for_human(VerifiedHuman::attest(
            owner,
            GrantId::from_bytes([0x67; 16]),
            spaces.clone(),
            false,
        ))
        .for_agent_run(
            AgentRunId::from_bytes([0x68; 16]),
            primary_space.clone(),
            ChatAudience::Personal,
            spaces,
        )
        .unwrap()
        .for_in_app_provider(
            InAppProviderScope {
                provider: ProviderResourceId::from_bytes([0x69; 16]),
                model: ModelProfileId::from_bytes([0x6A; 16]),
                primary_space: primary_space.clone(),
                primary_project: None,
                primary_classes: BTreeSet::from([DocClass::UserDoc, DocClass::AgentMemory]),
            },
            BTreeMap::from([
                (
                    primary_space.clone(),
                    ProviderSpaceGrant {
                        read_classes: BTreeSet::from([DocClass::UserDoc, DocClass::AgentMemory]),
                        project_root: None,
                    },
                ),
                (
                    secondary_space.clone(),
                    ProviderSpaceGrant {
                        read_classes: BTreeSet::from([DocClass::UserDoc, DocClass::Skill]),
                        project_root: None,
                    },
                ),
            ]),
        )
        .unwrap();

        let consent_ok = BTreeMap::from([(
            secondary_space.clone(),
            ProviderSpaceGrant {
                read_classes: BTreeSet::from([DocClass::UserDoc]),
                project_root: None,
            },
        )]);
        assert_eq!(
            iap_full
                .revalidate_secondary_in_app_provider(
                    &BTreeSet::from([DocClass::UserDoc]),
                    false,
                    &consent_ok,
                )
                .unwrap_err(),
            DomainError::validation(ValidationReason::InvalidAuthority)
        );

        let sec_only = iap_full.restrict_to_space(&secondary_space).unwrap();
        let consent_pinned = BTreeMap::from([(
            secondary_space.clone(),
            ProviderSpaceGrant {
                read_classes: BTreeSet::from([DocClass::UserDoc]),
                project_root: Some(project_id),
            },
        )]);
        assert_eq!(
            sec_only
                .revalidate_secondary_in_app_provider(
                    &BTreeSet::from([DocClass::UserDoc]),
                    false,
                    &consent_pinned,
                )
                .unwrap_err(),
            DomainError::validation(ValidationReason::ScopeMismatch)
        );

        let narrowed = sec_only
            .revalidate_secondary_in_app_provider(
                &BTreeSet::from([DocClass::UserDoc]),
                false,
                &consent_ok,
            )
            .unwrap();
        assert_eq!(
            narrowed.in_app_provider().unwrap().primary_classes,
            BTreeSet::from([DocClass::UserDoc])
        );
        assert_eq!(
            narrowed
                .spaces()
                .get(&secondary_space)
                .unwrap()
                .read_classes,
            BTreeSet::from([DocClass::UserDoc])
        );

        assert_eq!(
            sec_only
                .revalidate_secondary_in_app_provider(
                    &BTreeSet::from([DocClass::Skill]),
                    false,
                    &consent_ok,
                )
                .unwrap_err(),
            DomainError::validation(ValidationReason::ProviderConsentRequired)
        );
        assert_eq!(
            sec_only
                .revalidate_secondary_in_app_provider(
                    &BTreeSet::from([DocClass::UserDoc]),
                    false,
                    &BTreeMap::new(),
                )
                .unwrap_err(),
            DomainError::validation(ValidationReason::ProviderConsentRequired)
        );
    }

    #[test]
    fn compact_for_space_retains_target_and_primary_for_in_app_provider() {
        let owner = PrincipalId::from_bytes([0x70; 16]);
        let primary_space = SpaceId::from_bytes([0x71; 16]);
        let secondary_space = SpaceId::from_bytes([0x72; 16]);
        let unrelated_space = SpaceId::from_bytes([0x73; 16]);
        let grant = SpaceGrant {
            role: SpaceRole::Owner,
            read_classes: BTreeSet::from([DocClass::UserDoc, DocClass::Skill]),
            write_classes: BTreeSet::from([DocClass::UserDoc]),
            project_root: None,
        };
        let spaces = BTreeMap::from([
            (primary_space.clone(), grant.clone()),
            (secondary_space.clone(), grant.clone()),
            (unrelated_space.clone(), grant),
        ]);
        let iap_full = EngineAuthContext::for_human(VerifiedHuman::attest(
            owner,
            GrantId::from_bytes([0x74; 16]),
            spaces.clone(),
            false,
        ))
        .for_agent_run(
            AgentRunId::from_bytes([0x75; 16]),
            primary_space.clone(),
            ChatAudience::Personal,
            spaces,
        )
        .unwrap()
        .for_in_app_provider(
            InAppProviderScope {
                provider: ProviderResourceId::from_bytes([0x76; 16]),
                model: ModelProfileId::from_bytes([0x77; 16]),
                primary_space: primary_space.clone(),
                primary_project: None,
                primary_classes: BTreeSet::from([DocClass::UserDoc]),
            },
            BTreeMap::from([
                (
                    primary_space.clone(),
                    ProviderSpaceGrant {
                        read_classes: BTreeSet::from([DocClass::UserDoc]),
                        project_root: None,
                    },
                ),
                (
                    secondary_space.clone(),
                    ProviderSpaceGrant {
                        read_classes: BTreeSet::from([DocClass::UserDoc, DocClass::Skill]),
                        project_root: None,
                    },
                ),
                (
                    unrelated_space.clone(),
                    ProviderSpaceGrant {
                        read_classes: BTreeSet::from([DocClass::UserDoc]),
                        project_root: None,
                    },
                ),
            ]),
        )
        .unwrap();

        let compacted = iap_full.compact_for_space(&secondary_space).unwrap();
        assert_eq!(compacted.spaces().len(), 2);
        assert!(compacted.spaces().contains_key(&secondary_space));
        assert!(compacted.spaces().contains_key(&primary_space));
        assert!(!compacted.spaces().contains_key(&unrelated_space));

        let compacted_primary = iap_full.compact_for_space(&primary_space).unwrap();
        assert_eq!(compacted_primary.spaces().len(), 1);
        assert!(compacted_primary.spaces().contains_key(&primary_space));
    }
}
