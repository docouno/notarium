//! Closed-world typed journal entries persisted in `control.mcp_dedup.safe_result`.
//!
//! Sharing the exact serialized contract in `notarium-core` guarantees compile-time
//! parity between `notarium-agents` retry journaling, `notarium-control` runtime
//! admission, and SQLite/PostgreSQL snapshot & archive import validation without
//! widening the workspace crate DAG.

use crate::{
    classes::{AbilityKind, DocClass},
    error::{DomainError, PortError, ValidationReason},
    ids::{ContentDigest, ControlRevision, EpisodeId, FolderId, NoteId, RevisionId},
    model::{FolderRef, HistoryScope, NoteRef},
    ports::{
        control::{
            AbilityIdentity, AbilityRef, AbilityScope, AbilityVersion, ExpectedEpisodeProject,
            deserialize_required_option,
        },
        types::{MemoryTarget, NoteDestination},
    },
};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

fn invalid_state() -> PortError {
    DomainError::validation(ValidationReason::InvalidState).into()
}

/// Content-free `start_session` episode creation/update plan.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StartEpisodePlan {
    pub expected: ControlRevision,
    pub requested: EpisodeId,
    #[serde(deserialize_with = "deserialize_required_option")]
    pub project: Option<FolderRef>,
    #[serde(deserialize_with = "deserialize_required_option")]
    pub role: Option<AbilityRef>,
    pub expected_project_hint: ExpectedEpisodeProject,
}

/// Content-free `use_role` episode role-binding plan.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BindEpisodeRolePlan {
    pub already_active: bool,
    pub role: AbilityRef,
    #[serde(deserialize_with = "deserialize_required_option")]
    pub project_hint: Option<FolderRef>,
    pub clear_project_hint: bool,
    pub expected_project_hint: ExpectedEpisodeProject,
}

/// Content-free `remember_about_user` / `remember_about_project` route plan.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MemoryRoutePlan {
    pub scope: HistoryScope,
    pub target: MemoryTarget,
}

/// Content-free Space schema revision pinned during `edit_note` view edits.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ViewSchemaPlan {
    #[serde(deserialize_with = "deserialize_required_option")]
    pub revision: Option<RevisionId>,
}

/// Content-free project route pinned during `create_note` / `create_notes`.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProjectRoutePlan {
    pub reference: FolderRef,
    pub scope: HistoryScope,
    pub project_prefix_digest: (u16, ContentDigest),
    pub leaf_prefix_digest: ContentDigest,
    pub space_metadata_probed: bool,
}

/// Content-free note target route pinned across direct note mutations.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NoteRoutePlan {
    pub scope: HistoryScope,
    pub note: NoteId,
    pub revision: RevisionId,
    pub class: DocClass,
    #[serde(deserialize_with = "deserialize_required_option")]
    pub project: Option<FolderId>,
}

/// Rooted proof for direct `edit_note` / `rename_note` / `move_note` / `delete_note`.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub enum DirectProofPlan {
    None,
    Edit(ContentDigest),
    Rename {
        folder_page: bool,
    },
    Move {
        slug_digest: ContentDigest,
        #[serde(deserialize_with = "deserialize_required_option")]
        base: Option<FolderId>,
        stripped_segments: u16,
        space_metadata_probed: bool,
    },
}

/// Content-free direct note mutation route + proof.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DirectNoteRoutePlan {
    pub route: NoteRoutePlan,
    pub proof: DirectProofPlan,
}

/// Content-free target witness for `link` / `link_many`.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub enum JournaledLinkTarget {
    Stable {
        note: NoteId,
        #[serde(deserialize_with = "deserialize_required_option")]
        project: Option<FolderId>,
        class: DocClass,
        #[serde(deserialize_with = "deserialize_required_option")]
        alias_revision: Option<RevisionId>,
        #[serde(deserialize_with = "deserialize_required_option")]
        alias_title_digest: Option<ContentDigest>,
    },
    Authored {
        name_digest: ContentDigest,
    },
}

/// Content-free plan persisted for direct `link` / `link_many`.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct JournaledLinkPlan {
    pub scope: HistoryScope,
    pub source: NoteId,
    pub source_class: DocClass,
    #[serde(deserialize_with = "deserialize_required_option")]
    pub source_project: Option<FolderId>,
    #[serde(deserialize_with = "deserialize_required_option")]
    pub expected_revision: Option<RevisionId>,
    pub target: JournaledLinkTarget,
}

/// Content-free path suffix resolution pinned during `create_note` / `create_notes`.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CreatePathSuffixPlan {
    pub stripped_segments: u16,
    pub space_metadata_probed: bool,
    pub raw_path_digest: ContentDigest,
}

/// Content-free stable link targets pinned during `create_note` / `create_notes`.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CreateLinkTargetsPlan {
    pub targets: Vec<(NoteId, Option<FolderId>, DocClass)>,
    pub space_metadata_probed: bool,
}

/// Folder mutation kind pinned inside [`FolderRoutePlan`].
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub enum FolderOperationPlan {
    Move { parent: FolderId },
    Rename,
    RenameProject,
}

/// Content-free folder route pinned during `move_folder` / `rename_folder` / `rename_project`.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FolderRoutePlan {
    pub scope: HistoryScope,
    pub folder: FolderId,
    pub revision: RevisionId,
    pub mutation_class: DocClass,
    pub is_project: bool,
    pub contains_project: bool,
    #[serde(deserialize_with = "deserialize_required_option")]
    pub addressed_project: Option<FolderId>,
    #[serde(deserialize_with = "deserialize_required_option")]
    pub planned_project: Option<FolderId>,
    pub space_metadata_probed: bool,
    pub operation: FolderOperationPlan,
    pub ancestor_revisions: Vec<(FolderId, RevisionId)>,
}

/// Content-free plan pinned during `create_ability`.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CreateAbilityPlan {
    pub history: HistoryScope,
    pub scope: AbilityScope,
    pub destination: NoteDestination,
    pub note_id: NoteId,
    pub resolved_skills: Vec<AbilityIdentity>,
}

/// Space-anchored note ability target inside [`MuteAbilityTarget`].
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NoteSpaceAnchorPlan {
    pub note: NoteRef,
    pub history: HistoryScope,
}

/// Target inside [`MuteAbilityPlan`].
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub enum MuteAbilityTarget {
    System { name: String },
    Note(NoteSpaceAnchorPlan),
}

impl MuteAbilityTarget {
    pub fn identity(&self) -> AbilityIdentity {
        match self {
            Self::System { name } => AbilityIdentity::System { name: name.clone() },
            Self::Note(anchor) => AbilityIdentity::Note {
                note: anchor.note.clone(),
            },
        }
    }
}

/// Mode inside [`MuteAbilityPlan`].
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub enum MuteAbilityMode {
    Live {
        kind: AbilityKind,
        version: AbilityVersion,
    },
    MissingUnmute,
}

/// Content-free plan pinned during `edit_ability` mute toggles.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MuteAbilityPlan {
    pub target: MuteAbilityTarget,
    pub mode: MuteAbilityMode,
}

/// Content-free plan pinned during `edit_ability` content updates.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EditAbilityPlan {
    pub identity: AbilityIdentity,
    pub history: HistoryScope,
    pub kind: AbilityKind,
    pub version: AbilityVersion,
    #[serde(deserialize_with = "deserialize_required_option")]
    pub resolved_skills: Option<Vec<AbilityIdentity>>,
    pub rename_file: bool,
    pub plan_digest: ContentDigest,
}

/// Content-free plan pinned during `delete_ability`.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DeleteAbilityPlan {
    pub history: HistoryScope,
    pub note_id: NoteId,
    pub version: AbilityVersion,
}

/// Closed-world tagged union of all valid `control.mcp_dedup.safe_result` values.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(
    tag = "kind",
    content = "plan",
    rename_all = "snake_case",
    deny_unknown_fields
)]
pub enum McpJournalEntry {
    Invocation(bool),
    StartEpisode(StartEpisodePlan),
    BindEpisodeRole(BindEpisodeRolePlan),
    MemoryRoute(MemoryRoutePlan),
    ViewSchema(ViewSchemaPlan),
    DirectNoteRoute(DirectNoteRoutePlan),
    LinkPlan(JournaledLinkPlan),
    CreateProject(ProjectRoutePlan),
    CreatePathSuffix(CreatePathSuffixPlan),
    CreateLinkTargets(CreateLinkTargetsPlan),
    CreateLinkBindings(BTreeMap<usize, NoteId>),
    FolderRoute(FolderRoutePlan),
    CreateAbility(CreateAbilityPlan),
    MuteAbility(MuteAbilityPlan),
    EditAbility(EditAbilityPlan),
    DeleteAbility(DeleteAbilityPlan),
}

fn validate_ability_identity(identity: &AbilityIdentity) -> Result<(), PortError> {
    if let AbilityIdentity::System { name } = identity
        && !AbilityIdentity::validate_system_name(name)
    {
        return Err(invalid_state());
    }
    Ok(())
}

fn validate_ability_ref(reference: &AbilityRef) -> Result<(), PortError> {
    validate_ability_identity(&reference.identity)?;
    let is_system_id = matches!(reference.identity, AbilityIdentity::System { .. });
    let is_system_scope = matches!(reference.scope, AbilityScope::System);
    if is_system_id != is_system_scope {
        return Err(invalid_state());
    }
    Ok(())
}

/// Validate one persisted `control.mcp_dedup.safe_result` JSON string against
/// the closed-world v1 journal contract and its owning `operation` name.
pub fn validate_mcp_journal_json(operation: &str, raw: &str) -> Result<McpJournalEntry, PortError> {
    if raw.len() > 65_536 || raw.contains('\0') {
        return Err(invalid_state());
    }
    let entry: McpJournalEntry = serde_json::from_str(raw).map_err(|_| invalid_state())?;
    let operation_matches = match &entry {
        McpJournalEntry::Invocation(_) => !operation.is_empty() && operation.len() <= 128,
        McpJournalEntry::StartEpisode(plan) => {
            if let Some(role) = &plan.role {
                validate_ability_ref(role)?;
            }
            operation == "start_session"
        }
        McpJournalEntry::BindEpisodeRole(plan) => {
            validate_ability_ref(&plan.role)?;
            operation == "use_role"
        }
        McpJournalEntry::MemoryRoute(_) => {
            matches!(operation, "remember_about_user" | "remember_about_project")
        }
        McpJournalEntry::ViewSchema(_) => operation == "edit_note",
        McpJournalEntry::DirectNoteRoute(_) => {
            matches!(
                operation,
                "edit_note" | "delete_note" | "move_note" | "rename_note"
            )
        }
        McpJournalEntry::LinkPlan(_) => matches!(operation, "link" | "link_many"),
        McpJournalEntry::CreateProject(_)
        | McpJournalEntry::CreatePathSuffix(_)
        | McpJournalEntry::CreateLinkTargets(_) => {
            matches!(operation, "create_note" | "create_notes")
        }
        McpJournalEntry::CreateLinkBindings(_) => operation == "create_notes",
        McpJournalEntry::FolderRoute(_) => {
            matches!(
                operation,
                "move_folder" | "rename_folder" | "rename_project"
            )
        }
        McpJournalEntry::CreateAbility(plan) => {
            for skill in &plan.resolved_skills {
                validate_ability_identity(skill)?;
            }
            operation == "create_ability"
        }
        McpJournalEntry::MuteAbility(plan) => {
            validate_ability_identity(&plan.target.identity())?;
            operation == "edit_ability"
        }
        McpJournalEntry::EditAbility(plan) => {
            validate_ability_identity(&plan.identity)?;
            if let Some(skills) = &plan.resolved_skills {
                for skill in skills {
                    validate_ability_identity(skill)?;
                }
            }
            operation == "edit_ability"
        }
        McpJournalEntry::DeleteAbility(_) => operation == "delete_ability",
    };
    if !operation_matches {
        return Err(invalid_state());
    }
    Ok(entry)
}

/// Typed conversion between an MCP planner payload and [`McpJournalEntry`].
pub trait McpJournalPayload: Sized {
    fn to_entry(&self) -> McpJournalEntry;
    fn from_entry(entry: McpJournalEntry) -> Result<Self, PortError>;
}

macro_rules! impl_mcp_journal_payload {
    ($ty:ty, $variant:ident) => {
        impl McpJournalPayload for $ty {
            fn to_entry(&self) -> McpJournalEntry {
                McpJournalEntry::$variant(self.clone())
            }

            fn from_entry(entry: McpJournalEntry) -> Result<Self, PortError> {
                match entry {
                    McpJournalEntry::$variant(value) => Ok(value),
                    _ => Err(invalid_state()),
                }
            }
        }
    };
}

impl_mcp_journal_payload!(bool, Invocation);
impl_mcp_journal_payload!(StartEpisodePlan, StartEpisode);
impl_mcp_journal_payload!(BindEpisodeRolePlan, BindEpisodeRole);
impl_mcp_journal_payload!(MemoryRoutePlan, MemoryRoute);
impl_mcp_journal_payload!(ViewSchemaPlan, ViewSchema);
impl_mcp_journal_payload!(DirectNoteRoutePlan, DirectNoteRoute);
impl_mcp_journal_payload!(JournaledLinkPlan, LinkPlan);
impl_mcp_journal_payload!(ProjectRoutePlan, CreateProject);
impl_mcp_journal_payload!(CreatePathSuffixPlan, CreatePathSuffix);
impl_mcp_journal_payload!(CreateLinkTargetsPlan, CreateLinkTargets);
impl_mcp_journal_payload!(BTreeMap<usize, NoteId>, CreateLinkBindings);
impl_mcp_journal_payload!(FolderRoutePlan, FolderRoute);
impl_mcp_journal_payload!(CreateAbilityPlan, CreateAbility);
impl_mcp_journal_payload!(MuteAbilityPlan, MuteAbility);
impl_mcp_journal_payload!(EditAbilityPlan, EditAbility);
impl_mcp_journal_payload!(DeleteAbilityPlan, DeleteAbility);
