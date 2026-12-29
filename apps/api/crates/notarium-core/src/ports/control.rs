use super::{PortFuture, PortStream, context::*, provider::*, types::*};
use crate::{auth::*, classes::*, ids::*, model::*, receipt::*, value::Timestamp};
use std::collections::BTreeSet;

/// Internal admission filter for the principal's catalog. Check references
/// obtained through live catalog admission. Do not enumerate hidden identities.
pub struct AbilityMuteFilter(BTreeSet<AbilityIdentity>);

impl AbilityMuteFilter {
    pub fn new(identities: BTreeSet<AbilityIdentity>) -> Self {
        Self(identities)
    }

    pub fn is_muted(&self, ability: &AbilityRef) -> bool {
        self.0.contains(&ability.identity)
    }
}

/// Opaque continuation bound by the producer to scope, filters and revisions.
#[derive(Clone, Debug)]
pub struct ControlPageRequest {
    limit: u16,
    continuation: Option<String>,
}
impl ControlPageRequest {
    pub fn new(limit: u16, continuation: Option<String>) -> crate::DomainResult<Self> {
        if !(1..=200).contains(&limit)
            || continuation
                .as_ref()
                .is_some_and(|s| s.is_empty() || s.len() > 4096)
        {
            return Err(crate::DomainError::validation(
                crate::error::ValidationReason::InvalidLimit,
            ));
        }
        Ok(Self {
            limit,
            continuation,
        })
    }
    pub fn limit(&self) -> u16 {
        self.limit
    }
    pub fn continuation(&self) -> Option<&str> {
        self.continuation.as_deref()
    }
}
#[derive(Clone, Debug)]
pub struct ControlPage<T> {
    pub items: Vec<T>,
    pub continuation: Option<String>,
}

#[derive(Clone, Debug)]
pub struct PrincipalInfo {
    pub principal: PrincipalId,
    pub kind: PrincipalKind,
    pub grant: GrantId,
    pub account_revision: ControlRevision,
    pub personal_space: Option<SpaceId>,
    pub has_completion_provider: bool,
}
#[derive(Clone, Debug)]
pub struct AccessibleSpace {
    pub space: Space,
    pub slug: String,
    pub role: SpaceRole,
    pub history: HistoryScope,
    /// Upper cursor bound from a complete canonical command.
    pub last_seq: SpaceSeq,
}
#[derive(Clone, Debug)]
pub struct ProjectInfo {
    pub folder: FolderRef,
    pub name: String,
    pub project_slug: String,
    pub is_root: bool,
    pub archived: bool,
    pub parent_folder_id: Option<FolderId>,
    pub path: String,
    pub revision: RevisionId,
}

impl ProjectInfo {
    pub fn handle(&self, space_slug: &str) -> String {
        format_project_handle(space_slug, &self.project_slug, self.is_root)
    }
}

pub fn format_project_handle(space_slug: &str, project_slug: &str, is_root: bool) -> String {
    if is_root {
        space_slug.to_owned()
    } else {
        format!("{space_slug}/{project_slug}")
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProjectVisibility {
    #[default]
    ActiveOnly,
    IncludeArchived,
    ArchivedOnly,
}
impl ProjectVisibility {
    pub fn includes(self, archived: bool) -> bool {
        match self {
            Self::ActiveOnly => !archived,
            Self::IncludeArchived => true,
            Self::ArchivedOnly => archived,
        }
    }
}
#[derive(Clone, Debug)]
pub struct AccountMutation<T> {
    pub identity: AccountCommandIdentity,
    pub input: T,
}
#[derive(Clone, Debug)]
pub struct ControlCommit<T> {
    pub value: T,
    pub revision: ControlRevision,
    pub replayed: bool,
}
#[derive(Clone, Debug)]
pub struct CreateSpace {
    pub id: SpaceId,
    pub kind: SpaceKind,
    pub name: String,
}
#[derive(Clone, Debug)]
pub struct MembershipChange {
    pub command: CommandKey,
    pub member: PrincipalId,
    pub role: Option<SpaceRole>,
    pub expected: ControlRevision,
}
pub fn deserialize_required<'de, D, T>(deserializer: D) -> Result<T, D::Error>
where
    D: serde::Deserializer<'de>,
    T: serde::Deserialize<'de>,
{
    T::deserialize(deserializer)
}

pub fn deserialize_required_option<'de, D, T>(deserializer: D) -> Result<Option<T>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: serde::Deserialize<'de>,
{
    <Option<T> as serde::Deserialize>::deserialize(deserializer)
}

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MembershipResult {
    pub space: SpaceId,
    pub member: PrincipalId,
    #[serde(deserialize_with = "deserialize_required_option")]
    pub role: Option<SpaceRole>,
}
#[derive(Clone, Debug)]
pub struct SpaceLifecycleChange {
    pub command: CommandKey,
    pub lifecycle: SpaceLifecycle,
    pub expected: ControlRevision,
}

/// Upper bound for project names stored by the catalog, in UTF-8 bytes.
pub const MAX_PROJECT_DISPLAY_NAME_BYTES: usize = 4096;

/// Maximum number of active `DocClass::Skill` notes admitted in one ability
/// folder (enforced atomically at write time and matched by catalog readers).
pub const MAX_ABILITIES_PER_FOLDER: usize = 512;

/// Maximum number of project folders accepted by one `list_project_abilities` batch call.
pub const MAX_PROJECT_ABILITIES_PROJECTS: usize = 512;

/// Maximum cumulative `AbilitySummary` items returned by one `list_project_abilities` batch call.
pub const MAX_PROJECT_ABILITIES_BATCH: usize = 4096;

#[derive(
    Clone, Debug, Eq, PartialEq, Ord, PartialOrd, Hash, serde::Serialize, serde::Deserialize,
)]
#[serde(deny_unknown_fields)]
pub enum AbilityScope {
    Project(FolderRef),
    Space(SpaceId),
    Instance,
    System,
}
impl AbilityScope {
    pub fn precedence(&self) -> u8 {
        match self {
            Self::Project(_) => 0,
            Self::Space(_) => 1,
            Self::Instance => 2,
            Self::System => 3,
        }
    }

    /// Directional attachment rule: a Role may only attach Skills at the same
    /// or broader visible scope, never crossing Spaces or leaking downward.
    pub fn can_attach(&self, skill_scope: &Self) -> bool {
        match (self, skill_scope) {
            (Self::System, Self::System) => true,
            (Self::Instance, Self::Instance | Self::System) => true,
            (Self::Space(s), Self::Space(t)) => s == t,
            (Self::Space(_), Self::Instance | Self::System) => true,
            (Self::Project(p), Self::Project(q)) => p == q,
            (Self::Project(p), Self::Space(t)) => &p.space_id == t,
            (Self::Project(_), Self::Instance | Self::System) => true,
            _ => false,
        }
    }

    pub fn in_project(&self, project: &FolderRef) -> bool {
        match self {
            Self::Project(folder) => folder == project,
            Self::Space(_) => false,
            Self::Instance | Self::System => true,
        }
    }

    /// Whether a role in this scope may be bound to an episode with the given
    /// active project selection.
    pub fn matches_episode_project(&self, project: Option<&FolderRef>) -> bool {
        match self {
            Self::Project(role_project) => project == Some(role_project),
            Self::Space(role_space) => project.is_none_or(|active| &active.space_id == role_space),
            Self::Instance | Self::System => true,
        }
    }
}

/// Stable logical identity of an ability across note revisions.
#[derive(
    Clone, Debug, Eq, PartialEq, Ord, PartialOrd, Hash, serde::Serialize, serde::Deserialize,
)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum AbilityIdentity {
    System { name: String },
    Note { note: NoteRef },
}
impl AbilityIdentity {
    pub fn validate_system_name(name: &str) -> bool {
        !name.is_empty()
            && name.len() <= 128
            && name
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'-' | b'_'))
    }

    pub fn mute_key(&self) -> String {
        match self {
            Self::System { name } => format!("system:{name}"),
            Self::Note { note } => {
                format!("note:{}:{}", note.space_id.as_str(), note.note_id.as_str())
            }
        }
    }

    pub fn parse_mute_key(raw: &str) -> crate::DomainResult<Self> {
        if let Some(name) = raw.strip_prefix("system:") {
            if !Self::validate_system_name(name) {
                return Err(crate::DomainError::validation(
                    crate::error::ValidationReason::InvalidState,
                ));
            }
            return Ok(Self::System {
                name: name.to_owned(),
            });
        }
        if let Some(rest) = raw.strip_prefix("note:")
            && let Some((space, note)) = rest.split_once(':')
        {
            return Ok(Self::Note {
                note: NoteRef {
                    space_id: SpaceId::parse(space)?,
                    note_id: NoteId::parse(note)?,
                },
            });
        }
        Err(crate::DomainError::validation(
            crate::error::ValidationReason::InvalidState,
        ))
    }
}

/// Validates structural parity between an ability's identity and its placement
/// scope without consulting storage: `System` identities pair only with
/// `AbilityScope::System` (with a valid system name), while `Note` identities
/// pair only with `Instance`, `Space(same_space)`, or `Project(same_space)`.
pub fn validate_ability_identity_scope(
    identity: &AbilityIdentity,
    scope: &AbilityScope,
) -> crate::DomainResult<()> {
    match (identity, scope) {
        (AbilityIdentity::System { name }, AbilityScope::System) => {
            if !AbilityIdentity::validate_system_name(name) {
                return Err(crate::DomainError::validation(
                    crate::error::ValidationReason::InvalidState,
                ));
            }
            Ok(())
        }
        (AbilityIdentity::Note { note }, AbilityScope::Space(space)) => {
            if &note.space_id != space {
                return Err(crate::DomainError::validation(
                    crate::error::ValidationReason::ScopeMismatch,
                ));
            }
            Ok(())
        }
        (AbilityIdentity::Note { note }, AbilityScope::Project(project)) => {
            if note.space_id != project.space_id {
                return Err(crate::DomainError::validation(
                    crate::error::ValidationReason::ScopeMismatch,
                ));
            }
            Ok(())
        }
        (AbilityIdentity::Note { .. }, AbilityScope::Instance) => Ok(()),
        _ => Err(crate::DomainError::validation(
            crate::error::ValidationReason::ScopeMismatch,
        )),
    }
}

/// Revision-pinned reference to a Role or Skill (used in episodes and schedules).
#[derive(
    Clone, Debug, Eq, PartialEq, Ord, PartialOrd, Hash, serde::Serialize, serde::Deserialize,
)]
#[serde(deny_unknown_fields)]
pub struct AbilityRef {
    pub identity: AbilityIdentity,
    pub scope: AbilityScope,
    pub revision: RevisionId,
}
impl AbilityRef {
    pub fn validate_structure(&self) -> crate::DomainResult<()> {
        validate_ability_identity_scope(&self.identity, &self.scope)
    }

    pub fn identity(&self) -> &AbilityIdentity {
        &self.identity
    }

    pub fn note_ref(&self) -> Option<&NoteRef> {
        match &self.identity {
            AbilityIdentity::Note { note } => Some(note),
            AbilityIdentity::System { .. } => None,
        }
    }

    pub fn system_name(&self) -> Option<&str> {
        match &self.identity {
            AbilityIdentity::System { name } => Some(name.as_str()),
            AbilityIdentity::Note { .. } => None,
        }
    }
}

/// Frontmatter skill link parsed from a Role note.
#[derive(
    Clone, Debug, Eq, PartialEq, Ord, PartialOrd, Hash, serde::Serialize, serde::Deserialize,
)]
#[serde(deny_unknown_fields)]
pub enum AbilitySkillLink {
    System(String),
    Note {
        #[serde(deserialize_with = "deserialize_required_option")]
        space_id: Option<SpaceId>,
        note_id: NoteId,
    },
    Slug(String),
}

pub const MAX_ATTACHED_SKILLS: usize = 32;

#[derive(Clone, Debug, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AbilityVersion {
    pub scope: AbilityScope,
    pub revision: RevisionId,
}

#[derive(Clone, Debug, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SetAbilityMute {
    pub ability: AbilityIdentity,
    pub muted: bool,
    /// When supplied, both placement and content must match the observation.
    #[serde(deserialize_with = "deserialize_required_option")]
    pub expected: Option<AbilityVersion>,
}

#[derive(Clone, Debug)]
pub struct AgentEpisode {
    pub id: EpisodeId,
    pub owner: PrincipalId,
    pub name: Option<String>,
    pub active_role: Option<AbilityRef>,
    pub project_hint: Option<FolderRef>,
    /// Admitted Space ID of a stored `project_hint` that resolved as
    /// `EpisodeDiagnostic::ProjectUnavailable` (never serialized to clients).
    pub unavailable_project_space: Option<SpaceId>,
    pub updated_at_ms: i64,
    pub diagnostics: Vec<EpisodeDiagnostic>,
}
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum EpisodeDiagnostic {
    ProjectUnavailable,
    RoleUnavailable,
}
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub enum EpisodeSelector {
    New {
        requested: EpisodeId,
        #[serde(deserialize_with = "deserialize_required_option")]
        name: Option<String>,
    },
    Id(EpisodeId),
    Name(String),
}
#[derive(Clone, Debug, Default, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(
    tag = "mode",
    content = "project",
    rename_all = "snake_case",
    deny_unknown_fields
)]
pub enum ExpectedEpisodeProject {
    /// No optimistic precondition on the session's stored `project_hint`.
    #[default]
    Any,
    /// Require the session's stored `project_hint` to be `None`.
    Unscoped,
    /// Require the session's stored `project_hint` to equal this project.
    Project(FolderRef),
    /// Require the session's stored `project_hint` to be a non-null, currently
    /// unavailable/hidden project (`EpisodeDiagnostic::ProjectUnavailable`).
    Unavailable,
}

impl ExpectedEpisodeProject {
    pub fn exact(project: Option<FolderRef>) -> Self {
        match project {
            Some(folder) => Self::Project(folder),
            None => Self::Unscoped,
        }
    }

    pub fn matches(&self, current: Option<&FolderRef>) -> bool {
        match self {
            Self::Any => true,
            Self::Unscoped => current.is_none(),
            Self::Project(expected) => current == Some(expected),
            Self::Unavailable => false,
        }
    }

    pub fn matches_live(&self, current: Option<&FolderRef>, unavailable: bool) -> bool {
        match self {
            Self::Any => true,
            Self::Unscoped => current.is_none() && !unavailable,
            Self::Project(expected) => !unavailable && current == Some(expected),
            Self::Unavailable => unavailable,
        }
    }
}

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StartEpisode {
    pub selector: EpisodeSelector,
    /// Initial hint for a new session. Resume retains the stored selection;
    /// changing an existing selection requires `EpisodeMutation::Full` or
    /// `EpisodeMutation::BindRole`.
    #[serde(deserialize_with = "deserialize_required_option")]
    pub project_hint: Option<FolderRef>,
    /// Optional role to bind atomically in the same write transaction when
    /// starting or resuming this session (forbidden for `BearerScope::Read`).
    #[serde(deserialize_with = "deserialize_required_option")]
    pub active_role: Option<AbilityRef>,
    /// Optimistic precondition on the session's stored `project_hint` so
    /// bare-name role resolution cannot race a concurrent project switch.
    pub expected_project_hint: ExpectedEpisodeProject,
}
#[derive(Clone, Debug)]
pub enum EpisodeStartResult {
    New(AgentEpisode),
    Resumed(AgentEpisode),
}
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EpisodeUpdate {
    pub episode: EpisodeId,
    #[serde(deserialize_with = "deserialize_required_option")]
    pub name: Option<String>,
    #[serde(deserialize_with = "deserialize_required_option")]
    pub active_role: Option<AbilityRef>,
    #[serde(deserialize_with = "deserialize_required_option")]
    pub project_hint: Option<FolderRef>,
}
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BindEpisodeRole {
    pub episode: EpisodeId,
    pub active_role: AbilityRef,
    #[serde(deserialize_with = "deserialize_required_option")]
    pub project_hint: Option<FolderRef>,
    pub clear_project_hint: bool,
    /// Optimistic precondition on the stored `project_hint` when inheriting the
    /// session's project during bare-name role resolution.
    pub expected_project_hint: ExpectedEpisodeProject,
}
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub enum EpisodeMutation {
    Full(EpisodeUpdate),
    BindRole(BindEpisodeRole),
}
#[derive(Clone, Debug)]
pub struct ContextSelection {
    pub space: Option<SpaceId>,
    pub pinned: Vec<NoteRef>,
    pub favorites: Vec<NoteRef>,
    pub readable_spaces: Vec<SpaceId>,
    pub unavailable: u32,
}
#[derive(Clone, Debug)]
pub struct BootstrapContext {
    pub episode: AgentEpisode,
    pub selection: ContextSelection,
    pub continuation: Option<String>,
}

#[derive(Clone, Debug)]
pub struct McpDedupKey {
    pub actor: String,
    pub request_key: CommandKey,
    pub request_hash: ContentDigest,
    pub operation: String,
    pub caller: Option<RequestId>,
}
#[derive(Clone, Debug)]
pub struct McpDedupRecord {
    pub key: McpDedupKey,
    pub safe_result: String,
    pub effect: super::telemetry::AgentEffect,
    pub ttl_ms: u64,
    pub tentative: bool,
}
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct McpDedupHit {
    pub operation: String,
    pub safe_result: String,
    pub effect: super::telemetry::AgentEffect,
    pub replayed: bool,
}

pub use super::schedules::*;

#[derive(Clone, Debug)]
pub struct ProviderSelection {
    pub provider: ProviderResourceId,
    pub model: ModelProfileId,
    pub runtime_epochs: ProviderRuntimeEpochs,
    pub project: Option<FolderRef>,
    pub project_only: Option<FolderRef>,
    pub policy: ProviderPolicy,
    pub completion: Option<CompletionModelLimits>,
    pub revocation_scope: ProviderRevocationScope,
}
#[derive(Clone, Debug)]
pub struct CompletionBudget {
    pub max_input_tokens: u32,
    pub max_output_tokens: u32,
    pub max_tool_calls: u16,
}
#[derive(Clone, Debug)]
pub struct CompletionRequest {
    pub intent: CommandKey,
    pub selection: ProviderSelection,
    pub messages: Vec<CompletionMessage>,
    pub tools: Vec<ProviderToolDefinition>,
    pub budget: CompletionBudget,
}
#[derive(Clone)]
pub enum CompletionEvent {
    Text(String),
    ToolCall(ProviderToolCall),
    Usage(ProviderUsage),
    Finished(CompletionFinish),
}
impl std::fmt::Debug for CompletionEvent {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Text(_) => f.write_str("Text([redacted])"),
            Self::ToolCall(call) => f.debug_tuple("ToolCall").field(call).finish(),
            Self::Usage(usage) => f.debug_tuple("Usage").field(usage).finish(),
            Self::Finished(reason) => f.debug_tuple("Finished").field(reason).finish(),
        }
    }
}

pub trait ControlPort: Send + Sync {
    fn resolve_auth(&self, ctx: PreAuthContext) -> PortFuture<'_, EngineAuthContext>;
    /// Refreshes a previously verified credential and intersects its current
    /// authority with the original delegation, project pin and branch taint.
    fn revalidate_auth(&self, ctx: AccountContext) -> PortFuture<'_, EngineAuthContext>;
    /// Revalidate stream authority and pin the natural expiry of this credential.
    fn revalidate_chat_viewer(
        &self,
        ctx: AccountContext,
    ) -> PortFuture<'_, (EngineAuthContext, Option<std::time::Instant>)>;
    /// Register and revalidate short-lived authority for one canonical write or
    /// its replay. The original grants also cover a proposal's source Space.
    fn fence_canonical_effect(
        &self,
        authority: EngineAuthContext,
        ctx: SpaceContext,
        effect: CanonicalEffect,
    ) -> PortFuture<'_, SpaceContext>;
    /// Rebuilds independent authority from the same live interactive credential.
    /// The read variant grants proposal admission without management or write authority.
    fn revalidate_proposal_human(
        &self,
        ctx: AccountContext,
        access: ProposalHumanAccess,
    ) -> PortFuture<'_, EngineAuthContext>;
    fn whoami(&self, ctx: AccountContext) -> PortFuture<'_, PrincipalInfo>;
    fn list_spaces(
        &self,
        ctx: AccountContext,
        page: ControlPageRequest,
    ) -> PortFuture<'_, ControlPage<AccessibleSpace>>;
    fn list_projects(
        &self,
        ctx: AccountContext,
        visibility: ProjectVisibility,
        page: ControlPageRequest,
    ) -> PortFuture<'_, ControlPage<ProjectInfo>>;
    fn create_space(
        &self,
        ctx: AccountContext,
        request: AccountMutation<CreateSpace>,
    ) -> PortFuture<'_, ControlCommit<AccessibleSpace>>;
    fn change_membership(
        &self,
        ctx: SpaceContext,
        request: MembershipChange,
    ) -> PortFuture<'_, ControlCommit<MembershipResult>>;
    /// Resume only an existing exact command, including after self-removal.
    /// Fresh account authentication never grants new Space authority here.
    fn resume_membership_change(
        &self,
        ctx: AccountContext,
        scope: HistoryScope,
        request: MembershipChange,
    ) -> PortFuture<'_, ControlCommit<MembershipResult>>;
    fn change_space_lifecycle(
        &self,
        ctx: SpaceContext,
        request: SpaceLifecycleChange,
    ) -> PortFuture<'_, ControlCommit<AccessibleSpace>>;
    fn start_or_resume_episode(
        &self,
        ctx: AccountContext,
        request: AccountMutation<StartEpisode>,
    ) -> PortFuture<'_, ControlCommit<EpisodeStartResult>>;
    fn get_episode(&self, ctx: AccountContext, episode: EpisodeId) -> PortFuture<'_, AgentEpisode>;
    fn episode_project_hint(
        &self,
        ctx: AccountContext,
        episode: EpisodeId,
    ) -> PortFuture<'_, Option<FolderRef>>;
    fn get_episode_by_name(
        &self,
        ctx: AccountContext,
        name: String,
    ) -> PortFuture<'_, Option<AgentEpisode>>;
    fn update_episode(
        &self,
        ctx: AccountContext,
        request: AccountMutation<EpisodeMutation>,
    ) -> PortFuture<'_, ControlCommit<AgentEpisode>>;
    fn bootstrap_context(
        &self,
        ctx: AccountContext,
        episode: EpisodeId,
        // Optional current Space selection. An existing project must belong to
        // it; otherwise the caller must explicitly update the episode first.
        space: Option<SpaceId>,
        page: ControlPageRequest,
    ) -> PortFuture<'_, BootstrapContext>;
    fn ability_mute_filter(&self, ctx: AccountContext) -> PortFuture<'_, AbilityMuteFilter>;
    fn list_ability_mutes(&self, ctx: AccountContext) -> PortFuture<'_, BTreeSet<AbilityIdentity>>;
    fn set_ability_mute(
        &self,
        ctx: AccountContext,
        request: AccountMutation<SetAbilityMute>,
    ) -> PortFuture<'_, ControlCommit<SetAbilityMute>>;
    fn narrow_auth_for_provider(
        &self,
        ctx: AccountContext,
        request: NarrowProviderAuth,
    ) -> PortFuture<'_, EngineAuthContext>;
    fn lookup_mcp_dedup(
        &self,
        ctx: AccountContext,
        key: McpDedupKey,
    ) -> PortFuture<'_, Option<McpDedupHit>>;
    fn record_mcp_dedup(
        &self,
        ctx: AccountContext,
        record: McpDedupRecord,
    ) -> PortFuture<'_, McpDedupHit>;
    fn abort_tentative_mcp_dedup(
        &self,
        ctx: MaintenanceContext,
        owner: PrincipalId,
        actor: String,
        keys: Vec<CommandKey>,
        owner_call: RequestId,
    ) -> PortFuture<'_, ()>;
    fn inspect_memory_target(
        &self,
        ctx: AccountContext,
        target: MemoryTarget,
        category: String,
    ) -> PortFuture<'_, MemoryTargetSnapshot>;
    fn create_schedule(
        &self,
        ctx: AccountContext,
        request: AccountMutation<CreateSchedule>,
    ) -> PortFuture<'_, ControlCommit<AgentSchedule>>;
    fn schedule_ability_candidate(
        &self,
        ctx: AccountContext,
        selection: ScheduleAbilitySelection,
    ) -> PortFuture<'_, ScheduleAbilityCandidate>;
    fn get_schedule(
        &self,
        ctx: SpaceContext,
        schedule: ScheduleId,
    ) -> PortFuture<'_, AgentSchedule>;
    fn list_schedules(
        &self,
        ctx: SpaceContext,
        page: ControlPageRequest,
    ) -> PortFuture<'_, ControlPage<AgentSchedule>>;
    fn update_schedule(
        &self,
        ctx: AccountContext,
        request: AccountMutation<UpdateSchedule>,
    ) -> PortFuture<'_, ControlCommit<AgentSchedule>>;
    fn delete_schedule(
        &self,
        ctx: AccountContext,
        request: AccountMutation<DeleteSchedule>,
    ) -> PortFuture<'_, ControlCommit<()>>;
    fn list_due_schedules(
        &self,
        ctx: MaintenanceContext,
        now: Timestamp,
        page: ControlPageRequest,
    ) -> PortFuture<'_, ControlPage<AgentSchedule>>;
    fn list_expired_schedule_runs(
        &self,
        ctx: MaintenanceContext,
        now: Timestamp,
        page: ControlPageRequest,
    ) -> PortFuture<'_, ControlPage<ScheduleRunReceipt>>;
    fn get_schedule_run(
        &self,
        ctx: ScheduleRunContext,
        schedule: ScheduleId,
        run: AgentRunId,
    ) -> PortFuture<'_, ScheduleRunReceipt>;
    fn list_schedule_runs(
        &self,
        ctx: ScheduleRunContext,
        schedule: ScheduleId,
        page: ControlPageRequest,
    ) -> PortFuture<'_, ControlPage<ScheduleRunReceipt>>;
    fn claim_schedule(
        &self,
        ctx: MaintenanceContext,
        request: ClaimSchedule,
    ) -> PortFuture<'_, ScheduleClaim>;
    fn record_schedule_result(
        &self,
        ctx: MaintenanceContext,
        result: ScheduleResult,
    ) -> PortFuture<'_, ScheduleRunReceipt>;
    fn ensure_run_inactive(
        &self,
        ctx: AccountContext,
        space: SpaceId,
        run: AgentRunId,
    ) -> PortFuture<'_, ()>;
    fn select_provider(
        &self,
        ctx: SpaceContext,
        request: SelectProvider,
    ) -> PortFuture<'_, ProviderSelection>;
    fn update_provider_preference(
        &self,
        ctx: AccountContext,
        request: AccountMutation<SetProviderPreference>,
    ) -> PortFuture<'_, ControlCommit<SetProviderPreference>>;
    fn complete(
        &self,
        ctx: SpaceContext,
        request: CompletionRequest,
    ) -> PortFuture<'_, Box<dyn PortStream<CompletionEvent>>>;
}
