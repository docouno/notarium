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
    model::{FolderRef, HistoryScope, MAX_FOLDER_DEPTH, NoteRef},
    ports::{
        control::{
            AbilityIdentity, AbilityRef, AbilityScope, AbilityVersion, ExpectedEpisodeProject,
            deserialize_required_option, validate_ability_identity_scope,
        },
        types::{MemoryTarget, NoteDestination},
    },
};
use serde::{
    Deserialize, Serialize,
    de::{self, MapAccess, SeqAccess, Visitor},
};
use serde_json::{Map, Value};
use std::{collections::BTreeMap, fmt};

/// Matches the `links` array maximum enforced by the MCP schema for `create_note`
/// and `create_notes`.
const MAX_CREATE_LINKS: usize = 100;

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
#[derive(Clone, Debug, Serialize)]
#[serde(tag = "kind", content = "plan", rename_all = "snake_case")]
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

struct StrictJsonValue(Value);

impl<'de> Deserialize<'de> for StrictJsonValue {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: de::Deserializer<'de>,
    {
        struct StrictVisitor;
        impl<'de> Visitor<'de> for StrictVisitor {
            type Value = StrictJsonValue;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("any valid JSON value without duplicate object keys")
            }

            fn visit_bool<E>(self, v: bool) -> Result<Self::Value, E> {
                Ok(StrictJsonValue(Value::Bool(v)))
            }

            fn visit_i64<E>(self, v: i64) -> Result<Self::Value, E> {
                Ok(StrictJsonValue(Value::from(v)))
            }

            fn visit_u64<E>(self, v: u64) -> Result<Self::Value, E> {
                Ok(StrictJsonValue(Value::from(v)))
            }

            fn visit_f64<E: de::Error>(self, v: f64) -> Result<Self::Value, E> {
                serde_json::Number::from_f64(v)
                    .map(|n| StrictJsonValue(Value::Number(n)))
                    .ok_or_else(|| de::Error::custom("non-finite JSON number"))
            }

            fn visit_str<E>(self, v: &str) -> Result<Self::Value, E> {
                Ok(StrictJsonValue(Value::String(v.to_owned())))
            }

            fn visit_string<E>(self, v: String) -> Result<Self::Value, E> {
                Ok(StrictJsonValue(Value::String(v)))
            }

            fn visit_none<E>(self) -> Result<Self::Value, E> {
                Ok(StrictJsonValue(Value::Null))
            }

            fn visit_unit<E>(self) -> Result<Self::Value, E> {
                Ok(StrictJsonValue(Value::Null))
            }

            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
                let mut out = Vec::new();
                while let Some(elem) = seq.next_element::<StrictJsonValue>()? {
                    out.push(elem.0);
                }
                Ok(StrictJsonValue(Value::Array(out)))
            }

            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                let mut out = Map::new();
                while let Some((k, v)) = map.next_entry::<String, StrictJsonValue>()? {
                    if out.insert(k, v.0).is_some() {
                        return Err(de::Error::custom("duplicate JSON object key"));
                    }
                }
                Ok(StrictJsonValue(Value::Object(out)))
            }
        }
        deserializer.deserialize_any(StrictVisitor)
    }
}

fn parse_strict_json(raw: &str) -> Result<Value, PortError> {
    let mut de = serde_json::Deserializer::from_str(raw);
    let StrictJsonValue(value) =
        StrictJsonValue::deserialize(&mut de).map_err(|_| invalid_state())?;
    de.end().map_err(|_| invalid_state())?;
    Ok(value)
}

fn decode_link_bindings(plan: Value) -> Result<BTreeMap<usize, NoteId>, PortError> {
    let Value::Object(map) = plan else {
        return Err(invalid_state());
    };
    let mut out = BTreeMap::new();
    for (key, val) in map {
        if key.is_empty()
            || !key.bytes().all(|b| b.is_ascii_digit())
            || (key.len() > 1 && key.starts_with('0'))
        {
            return Err(invalid_state());
        }
        let idx: usize = key.parse().map_err(|_| invalid_state())?;
        let note_id: NoteId = serde_json::from_value(val).map_err(|_| invalid_state())?;
        if out.insert(idx, note_id).is_some() {
            return Err(invalid_state());
        }
    }
    Ok(out)
}

impl McpJournalEntry {
    fn from_strict_value(value: Value) -> Result<Self, PortError> {
        let Value::Object(mut map) = value else {
            return Err(invalid_state());
        };
        if map.len() != 2 {
            return Err(invalid_state());
        }
        let Some(Value::String(kind)) = map.remove("kind") else {
            return Err(invalid_state());
        };
        let Some(plan) = map.remove("plan") else {
            return Err(invalid_state());
        };
        fn decode<T: de::DeserializeOwned>(v: Value) -> Result<T, PortError> {
            serde_json::from_value(v).map_err(|_| invalid_state())
        }
        match kind.as_str() {
            "invocation" => Ok(Self::Invocation(decode(plan)?)),
            "start_episode" => Ok(Self::StartEpisode(decode(plan)?)),
            "bind_episode_role" => Ok(Self::BindEpisodeRole(decode(plan)?)),
            "memory_route" => Ok(Self::MemoryRoute(decode(plan)?)),
            "view_schema" => Ok(Self::ViewSchema(decode(plan)?)),
            "direct_note_route" => Ok(Self::DirectNoteRoute(decode(plan)?)),
            "link_plan" => Ok(Self::LinkPlan(decode(plan)?)),
            "create_project" => Ok(Self::CreateProject(decode(plan)?)),
            "create_path_suffix" => Ok(Self::CreatePathSuffix(decode(plan)?)),
            "create_link_targets" => Ok(Self::CreateLinkTargets(decode(plan)?)),
            "create_link_bindings" => Ok(Self::CreateLinkBindings(decode_link_bindings(plan)?)),
            "folder_route" => Ok(Self::FolderRoute(decode(plan)?)),
            "create_ability" => Ok(Self::CreateAbility(decode(plan)?)),
            "mute_ability" => Ok(Self::MuteAbility(decode(plan)?)),
            "edit_ability" => Ok(Self::EditAbility(decode(plan)?)),
            "delete_ability" => Ok(Self::DeleteAbility(decode(plan)?)),
            _ => Err(invalid_state()),
        }
    }
}

impl<'de> Deserialize<'de> for McpJournalEntry {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: de::Deserializer<'de>,
    {
        let StrictJsonValue(value) = StrictJsonValue::deserialize(deserializer)?;
        Self::from_strict_value(value).map_err(|_| de::Error::custom("invalid MCP journal entry"))
    }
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
    reference.validate_structure().map_err(Into::into)
}

fn validate_resolved_skills(
    skills: &[AbilityIdentity],
    self_identity: &AbilityIdentity,
) -> Result<(), PortError> {
    if skills.len() > crate::ports::control::MAX_ATTACHED_SKILLS {
        return Err(invalid_state());
    }
    for (idx, skill) in skills.iter().enumerate() {
        validate_ability_identity(skill)?;
        if skill == self_identity || skills[..idx].iter().any(|other| other == skill) {
            return Err(invalid_state());
        }
    }
    Ok(())
}

/// Validate one persisted `control.mcp_dedup.safe_result` JSON string against
/// the closed-world v1 journal contract, its owning `operation` name, and the
/// `control.mcp_dedup.owner` principal string.
pub fn validate_mcp_journal_for_owner(
    row_owner: &str,
    operation: &str,
    raw: &str,
) -> Result<McpJournalEntry, PortError> {
    let entry = validate_mcp_journal_json(operation, raw)?;
    if let McpJournalEntry::MemoryRoute(plan) = &entry
        && let MemoryTarget::User { owner } = &plan.target
        && owner.as_str() != row_owner
    {
        return Err(invalid_state());
    }
    Ok(entry)
}

/// Validate one persisted `control.mcp_dedup.safe_result` JSON string against
/// the closed-world v1 journal contract and its owning `operation` name.
pub fn validate_mcp_journal_json(operation: &str, raw: &str) -> Result<McpJournalEntry, PortError> {
    if raw.len() > 65_536
        || raw.contains('\0')
        || operation.is_empty()
        || operation.len() > 128
        || operation.contains('\0')
    {
        return Err(invalid_state());
    }
    let strict_value = parse_strict_json(raw)?;
    let entry = McpJournalEntry::from_strict_value(strict_value)?;
    let operation_matches = match &entry {
        McpJournalEntry::Invocation(_) => true,
        McpJournalEntry::StartEpisode(plan) => {
            if matches!(
                plan.expected_project_hint,
                ExpectedEpisodeProject::Unavailable
            ) {
                return Err(invalid_state());
            }
            if let Some(project) = &plan.project
                && !plan.expected_project_hint.matches(Some(project))
            {
                return Err(invalid_state());
            }
            if let Some(role) = &plan.role {
                validate_ability_ref(role)?;
                let effective_project = match (&plan.project, &plan.expected_project_hint) {
                    (Some(project), _) => Some(project),
                    (None, ExpectedEpisodeProject::Project(project)) => Some(project),
                    (None, ExpectedEpisodeProject::Unscoped) => None,
                    (None, ExpectedEpisodeProject::Any | ExpectedEpisodeProject::Unavailable) => {
                        return Err(invalid_state());
                    }
                };
                if !role.scope.matches_episode_project(effective_project) {
                    return Err(DomainError::validation(ValidationReason::ScopeMismatch).into());
                }
            }
            operation == "start_session"
        }
        McpJournalEntry::BindEpisodeRole(plan) => {
            validate_ability_ref(&plan.role)?;
            if plan.project_hint.is_some() && plan.clear_project_hint {
                return Err(invalid_state());
            }
            let effective_project = if let Some(project) = &plan.project_hint {
                if plan.already_active && !plan.expected_project_hint.matches(Some(project)) {
                    return Err(invalid_state());
                }
                Some(project)
            } else if plan.clear_project_hint {
                if matches!(plan.expected_project_hint, ExpectedEpisodeProject::Any)
                    || (plan.already_active && !plan.expected_project_hint.matches(None))
                {
                    return Err(invalid_state());
                }
                None
            } else {
                match &plan.expected_project_hint {
                    ExpectedEpisodeProject::Project(project) => Some(project),
                    ExpectedEpisodeProject::Unscoped => None,
                    ExpectedEpisodeProject::Any | ExpectedEpisodeProject::Unavailable => {
                        return Err(invalid_state());
                    }
                }
            };
            if !plan.role.scope.matches_episode_project(effective_project) {
                return Err(DomainError::validation(ValidationReason::ScopeMismatch).into());
            }
            operation == "use_role"
        }
        McpJournalEntry::MemoryRoute(plan) => match (operation, &plan.target) {
            ("remember_about_user", MemoryTarget::User { .. }) => true,
            ("remember_about_project", MemoryTarget::Project { folder }) => {
                folder.space_id == plan.scope.space_id
            }
            _ => false,
        },
        McpJournalEntry::ViewSchema(_) => operation == "edit_note",
        McpJournalEntry::DirectNoteRoute(plan) => match (operation, &plan.proof) {
            ("edit_note", DirectProofPlan::Edit(_))
            | ("rename_note", DirectProofPlan::Rename { .. })
            | ("delete_note", DirectProofPlan::None) => true,
            (
                "move_note",
                DirectProofPlan::Move {
                    base,
                    stripped_segments,
                    ..
                },
            ) => {
                *stripped_segments <= MAX_FOLDER_DEPTH as u16
                    && (base.is_some() || *stripped_segments == 0)
            }
            _ => false,
        },
        McpJournalEntry::LinkPlan(plan) => {
            if let JournaledLinkTarget::Stable {
                note,
                project,
                class,
                alias_revision,
                alias_title_digest,
            } = &plan.target
                && (note == &plan.source
                    || alias_revision.is_some() != alias_title_digest.is_some()
                    || (alias_revision.is_some()
                        && (project != &plan.source_project || *class != plan.source_class)))
            {
                return Err(invalid_state());
            }
            matches!(
                (operation, &plan.target, &plan.expected_revision),
                ("link", _, Some(_))
                    | ("link_many", JournaledLinkTarget::Authored { .. }, _)
                    | ("link_many", JournaledLinkTarget::Stable { .. }, None)
            )
        }
        McpJournalEntry::CreateProject(plan) => {
            matches!(operation, "create_note" | "create_notes")
                && plan.reference.space_id == plan.scope.space_id
                && plan.project_prefix_digest.0 <= MAX_FOLDER_DEPTH as u16
        }
        McpJournalEntry::CreatePathSuffix(plan) => {
            matches!(operation, "create_note" | "create_notes")
                && plan.stripped_segments <= MAX_FOLDER_DEPTH as u16
        }
        McpJournalEntry::CreateLinkTargets(plan) => {
            matches!(operation, "create_note" | "create_notes")
                && !plan.targets.is_empty()
                && plan.targets.len() <= MAX_CREATE_LINKS
        }
        McpJournalEntry::CreateLinkBindings(bindings) => {
            operation == "create_notes" && bindings.keys().all(|index| *index < MAX_CREATE_LINKS)
        }
        McpJournalEntry::FolderRoute(plan) => {
            if (plan.is_project && !plan.contains_project)
                || (plan.addressed_project.is_some()
                    && plan.planned_project != plan.addressed_project)
            {
                return Err(invalid_state());
            }
            if matches!(plan.operation, FolderOperationPlan::RenameProject)
                && (!plan.is_project
                    || !plan.contains_project
                    || plan.addressed_project.as_ref() != Some(&plan.folder))
            {
                return Err(invalid_state());
            }
            if let FolderOperationPlan::Move { parent } = &plan.operation
                && (parent == &plan.folder
                    || plan.ancestor_revisions.first().map(|(id, _)| id) != Some(parent))
            {
                return Err(invalid_state());
            }
            let max_ancestors = match &plan.operation {
                FolderOperationPlan::Move { .. } => MAX_FOLDER_DEPTH + 1,
                FolderOperationPlan::Rename | FolderOperationPlan::RenameProject => {
                    MAX_FOLDER_DEPTH
                }
            };
            if plan.ancestor_revisions.len() > max_ancestors {
                return Err(invalid_state());
            }
            let mut seen_ancestors = std::collections::BTreeSet::new();
            for (ancestor_id, _) in &plan.ancestor_revisions {
                if ancestor_id == &plan.folder || !seen_ancestors.insert(ancestor_id) {
                    return Err(invalid_state());
                }
            }
            matches!(
                (operation, &plan.operation),
                ("move_folder", FolderOperationPlan::Move { .. })
                    | ("rename_folder", FolderOperationPlan::Rename)
                    | ("rename_project", FolderOperationPlan::RenameProject)
            )
        }
        McpJournalEntry::CreateAbility(plan) => {
            let note_identity = AbilityIdentity::Note {
                note: NoteRef {
                    space_id: plan.history.space_id.clone(),
                    note_id: plan.note_id.clone(),
                },
            };
            validate_ability_identity_scope(&note_identity, &plan.scope)?;
            let dest_matches = match (&plan.scope, &plan.destination) {
                (
                    AbilityScope::Project(folder),
                    NoteDestination::EnsureSuffix {
                        base: Some(base_id),
                        suffix,
                    },
                ) => {
                    base_id == &folder.folder_id
                        && matches!(suffix.as_str(), ".abilities" | ".project-abilities")
                }
                (
                    AbilityScope::Space(_) | AbilityScope::Instance,
                    NoteDestination::EnsureSuffix { base: None, suffix },
                ) => suffix == ".abilities",
                _ => false,
            };
            if !dest_matches {
                return Err(DomainError::validation(ValidationReason::ScopeMismatch).into());
            }
            validate_resolved_skills(&plan.resolved_skills, &note_identity)?;
            operation == "create_ability"
        }
        McpJournalEntry::MuteAbility(plan) => {
            let identity = plan.target.identity();
            match &plan.target {
                MuteAbilityTarget::System { name } => {
                    if !AbilityIdentity::validate_system_name(name) {
                        return Err(invalid_state());
                    }
                }
                MuteAbilityTarget::Note(anchor) => {
                    if anchor.note.space_id != anchor.history.space_id {
                        return Err(DomainError::validation(ValidationReason::ScopeMismatch).into());
                    }
                }
            }
            if let MuteAbilityMode::Live { version, .. } = &plan.mode {
                validate_ability_identity_scope(&identity, &version.scope)?;
            }
            operation == "edit_ability"
        }
        McpJournalEntry::EditAbility(plan) => {
            let AbilityIdentity::Note { note } = &plan.identity else {
                return Err(DomainError::validation(ValidationReason::ScopeMismatch).into());
            };
            if note.space_id != plan.history.space_id {
                return Err(DomainError::validation(ValidationReason::ScopeMismatch).into());
            }
            validate_ability_identity_scope(&plan.identity, &plan.version.scope)?;
            if let Some(skills) = &plan.resolved_skills {
                if plan.kind == AbilityKind::Skill && !skills.is_empty() {
                    return Err(invalid_state());
                }
                validate_resolved_skills(skills, &plan.identity)?;
            }
            operation == "edit_ability"
        }
        McpJournalEntry::DeleteAbility(plan) => {
            let note_identity = AbilityIdentity::Note {
                note: NoteRef {
                    space_id: plan.history.space_id.clone(),
                    note_id: plan.note_id.clone(),
                },
            };
            validate_ability_identity_scope(&note_identity, &plan.version.scope)?;
            operation == "delete_ability"
        }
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ids::{HistoryIncarnation, PrincipalId, SpaceId};

    fn sp(byte: u8) -> SpaceId {
        SpaceId::from_bytes([byte; 16])
    }

    fn fld(byte: u8) -> FolderId {
        FolderId::from_bytes([byte; 16])
    }

    fn nt(byte: u8) -> NoteId {
        NoteId::from_bytes([byte; 16])
    }

    fn rev(byte: u8) -> RevisionId {
        RevisionId::from_bytes([byte; 16])
    }

    fn scope(space_byte: u8) -> HistoryScope {
        HistoryScope {
            space_id: sp(space_byte),
            incarnation: HistoryIncarnation::from_bytes([0xaa; 16]),
        }
    }

    #[test]
    fn create_link_bindings_is_order_independent_and_rejects_duplicates() {
        let n1 = nt(1);
        let n2 = nt(2);
        let kind_first =
            format!(r#"{{"kind":"create_link_bindings","plan":{{"0":"{n1}","2":"{n2}"}}}}"#);
        let plan_first =
            format!(r#"{{"plan":{{"0":"{n1}","2":"{n2}"}},"kind":"create_link_bindings"}}"#);
        let expected = BTreeMap::from([(0usize, n1.clone()), (2usize, n2.clone())]);

        for raw in [&kind_first, &plan_first] {
            let entry = validate_mcp_journal_json("create_notes", raw).expect("valid bindings");
            let decoded = BTreeMap::<usize, NoteId>::from_entry(entry).unwrap();
            assert_eq!(decoded, expected);
            let direct: McpJournalEntry = serde_json::from_str(raw).unwrap();
            assert_eq!(
                BTreeMap::<usize, NoteId>::from_entry(direct).unwrap(),
                expected
            );
        }

        // Duplicate binding keys must fail closed in both field orders.
        let dup_kind_first =
            format!(r#"{{"kind":"create_link_bindings","plan":{{"0":"{n1}","0":"{n2}"}}}}"#);
        let dup_plan_first =
            format!(r#"{{"plan":{{"0":"{n1}","0":"{n2}"}},"kind":"create_link_bindings"}}"#);
        for raw in [&dup_kind_first, &dup_plan_first] {
            assert!(
                validate_mcp_journal_json("create_notes", raw).is_err(),
                "duplicate key must be rejected: {raw}"
            );
            assert!(serde_json::from_str::<McpJournalEntry>(raw).is_err());
        }

        // Non-canonical numeric keys and top-level duplicate keys must fail closed.
        for bad in [
            format!(r#"{{"kind":"create_link_bindings","plan":{{"00":"{n1}"}}}}"#),
            format!(r#"{{"kind":"create_link_bindings","plan":{{"+0":"{n1}"}}}}"#),
            format!(r#"{{"kind":"create_link_bindings","plan":{{"-1":"{n1}"}}}}"#),
            r#"{"kind":"invocation","kind":"invocation","plan":true}"#.to_string(),
            r#"{"kind":"invocation","plan":true,"extra":1}"#.to_string(),
        ] {
            assert!(
                validate_mcp_journal_json("create_notes", &bad).is_err(),
                "malformed journal JSON must be rejected: {bad}"
            );
        }
    }

    #[test]
    fn operation_must_match_inner_plan_discriminant() {
        let user_mem = serde_json::to_string(&McpJournalEntry::MemoryRoute(MemoryRoutePlan {
            scope: scope(1),
            target: MemoryTarget::User {
                owner: PrincipalId::from_bytes([9; 16]),
            },
        }))
        .unwrap();
        let proj_mem = serde_json::to_string(&McpJournalEntry::MemoryRoute(MemoryRoutePlan {
            scope: scope(1),
            target: MemoryTarget::Project {
                folder: FolderRef {
                    space_id: sp(1),
                    folder_id: fld(2),
                },
            },
        }))
        .unwrap();
        let cross_space_proj_mem =
            serde_json::to_string(&McpJournalEntry::MemoryRoute(MemoryRoutePlan {
                scope: scope(1),
                target: MemoryTarget::Project {
                    folder: FolderRef {
                        space_id: sp(2),
                        folder_id: fld(2),
                    },
                },
            }))
            .unwrap();
        assert!(validate_mcp_journal_json("remember_about_user", &user_mem).is_ok());
        assert!(validate_mcp_journal_json("remember_about_project", &user_mem).is_err());
        assert!(validate_mcp_journal_json("remember_about_project", &proj_mem).is_ok());
        assert!(validate_mcp_journal_json("remember_about_user", &proj_mem).is_err());
        assert!(
            validate_mcp_journal_json("remember_about_project", &cross_space_proj_mem).is_err()
        );

        let base_note_route = NoteRoutePlan {
            scope: scope(1),
            note: nt(1),
            revision: rev(1),
            class: DocClass::UserDoc,
            project: None,
        };
        let edit_json =
            serde_json::to_string(&McpJournalEntry::DirectNoteRoute(DirectNoteRoutePlan {
                route: base_note_route.clone(),
                proof: DirectProofPlan::Edit(ContentDigest::from_bytes([3; 32])),
            }))
            .unwrap();
        let rename_json =
            serde_json::to_string(&McpJournalEntry::DirectNoteRoute(DirectNoteRoutePlan {
                route: base_note_route.clone(),
                proof: DirectProofPlan::Rename { folder_page: false },
            }))
            .unwrap();
        let move_json =
            serde_json::to_string(&McpJournalEntry::DirectNoteRoute(DirectNoteRoutePlan {
                route: base_note_route.clone(),
                proof: DirectProofPlan::Move {
                    slug_digest: ContentDigest::from_bytes([4; 32]),
                    base: None,
                    stripped_segments: 0,
                    space_metadata_probed: false,
                },
            }))
            .unwrap();
        let delete_json =
            serde_json::to_string(&McpJournalEntry::DirectNoteRoute(DirectNoteRoutePlan {
                route: base_note_route,
                proof: DirectProofPlan::None,
            }))
            .unwrap();
        for (op, ok_json, bad_jsons) in [
            (
                "edit_note",
                &edit_json,
                [&rename_json, &move_json, &delete_json],
            ),
            (
                "rename_note",
                &rename_json,
                [&edit_json, &move_json, &delete_json],
            ),
            (
                "move_note",
                &move_json,
                [&edit_json, &rename_json, &delete_json],
            ),
            (
                "delete_note",
                &delete_json,
                [&edit_json, &rename_json, &move_json],
            ),
        ] {
            assert!(validate_mcp_journal_json(op, ok_json).is_ok());
            for bad in bad_jsons {
                assert!(validate_mcp_journal_json(op, bad).is_err());
            }
        }

        let folder_json = |operation: FolderOperationPlan| {
            let is_rename_proj = matches!(operation, FolderOperationPlan::RenameProject);
            let ancestor_revisions = match &operation {
                FolderOperationPlan::Move { parent } => vec![(parent.clone(), rev(2))],
                _ => Vec::new(),
            };
            serde_json::to_string(&McpJournalEntry::FolderRoute(FolderRoutePlan {
                scope: scope(1),
                folder: fld(1),
                revision: rev(1),
                mutation_class: DocClass::UserDoc,
                is_project: is_rename_proj,
                contains_project: is_rename_proj,
                addressed_project: is_rename_proj.then(|| fld(1)),
                planned_project: is_rename_proj.then(|| fld(1)),
                space_metadata_probed: false,
                operation,
                ancestor_revisions,
            }))
            .unwrap()
        };
        let f_move = folder_json(FolderOperationPlan::Move { parent: fld(2) });
        let f_rename = folder_json(FolderOperationPlan::Rename);
        let f_rename_proj = folder_json(FolderOperationPlan::RenameProject);
        assert!(validate_mcp_journal_json("move_folder", &f_move).is_ok());
        assert!(validate_mcp_journal_json("move_folder", &f_rename).is_err());
        assert!(validate_mcp_journal_json("rename_folder", &f_rename).is_ok());
        assert!(validate_mcp_journal_json("rename_folder", &f_move).is_err());
        assert!(validate_mcp_journal_json("rename_project", &f_rename_proj).is_ok());
        assert!(validate_mcp_journal_json("rename_project", &f_rename).is_err());

        for bad_move_ancestors in [
            Vec::new(),
            vec![(fld(3), rev(2))],
            vec![(fld(2), rev(2)), (fld(2), rev(3))],
            vec![(fld(2), rev(2)), (fld(1), rev(3))],
        ] {
            let bad_move = serde_json::to_string(&McpJournalEntry::FolderRoute(FolderRoutePlan {
                scope: scope(1),
                folder: fld(1),
                revision: rev(1),
                mutation_class: DocClass::UserDoc,
                is_project: false,
                contains_project: false,
                addressed_project: None,
                planned_project: None,
                space_metadata_probed: false,
                operation: FolderOperationPlan::Move { parent: fld(2) },
                ancestor_revisions: bad_move_ancestors,
            }))
            .unwrap();
            assert!(validate_mcp_journal_json("move_folder", &bad_move).is_err());
        }
        let self_move = serde_json::to_string(&McpJournalEntry::FolderRoute(FolderRoutePlan {
            scope: scope(1),
            folder: fld(1),
            revision: rev(1),
            mutation_class: DocClass::UserDoc,
            is_project: false,
            contains_project: false,
            addressed_project: None,
            planned_project: None,
            space_metadata_probed: false,
            operation: FolderOperationPlan::Move { parent: fld(1) },
            ancestor_revisions: vec![(fld(1), rev(2))],
        }))
        .unwrap();
        assert!(validate_mcp_journal_json("move_folder", &self_move).is_err());
        let self_link = serde_json::to_string(&McpJournalEntry::LinkPlan(JournaledLinkPlan {
            scope: scope(1),
            source: nt(1),
            source_class: DocClass::UserDoc,
            source_project: None,
            expected_revision: Some(rev(1)),
            target: JournaledLinkTarget::Stable {
                note: nt(1),
                project: None,
                class: DocClass::UserDoc,
                alias_revision: None,
                alias_title_digest: None,
            },
        }))
        .unwrap();
        assert!(validate_mcp_journal_json("link", &self_link).is_err());
        let cross_proj_alias =
            serde_json::to_string(&McpJournalEntry::LinkPlan(JournaledLinkPlan {
                scope: scope(1),
                source: nt(1),
                source_class: DocClass::UserDoc,
                source_project: Some(fld(1)),
                expected_revision: Some(rev(1)),
                target: JournaledLinkTarget::Stable {
                    note: nt(2),
                    project: Some(fld(2)),
                    class: DocClass::UserDoc,
                    alias_revision: Some(rev(2)),
                    alias_title_digest: Some(ContentDigest::from_bytes([0xbb; 32])),
                },
            }))
            .unwrap();
        assert!(validate_mcp_journal_json("link", &cross_proj_alias).is_err());
        let cross_class_alias =
            serde_json::to_string(&McpJournalEntry::LinkPlan(JournaledLinkPlan {
                scope: scope(1),
                source: nt(1),
                source_class: DocClass::UserDoc,
                source_project: Some(fld(1)),
                expected_revision: Some(rev(1)),
                target: JournaledLinkTarget::Stable {
                    note: nt(2),
                    project: Some(fld(1)),
                    class: DocClass::AgentMemory,
                    alias_revision: Some(rev(2)),
                    alias_title_digest: Some(ContentDigest::from_bytes([0xbb; 32])),
                },
            }))
            .unwrap();
        assert!(validate_mcp_journal_json("link", &cross_class_alias).is_err());
        let cross_proj_no_alias =
            serde_json::to_string(&McpJournalEntry::LinkPlan(JournaledLinkPlan {
                scope: scope(1),
                source: nt(1),
                source_class: DocClass::UserDoc,
                source_project: Some(fld(1)),
                expected_revision: Some(rev(1)),
                target: JournaledLinkTarget::Stable {
                    note: nt(2),
                    project: Some(fld(2)),
                    class: DocClass::AgentMemory,
                    alias_revision: None,
                    alias_title_digest: None,
                },
            }))
            .unwrap();
        assert!(validate_mcp_journal_json("link", &cross_proj_no_alias).is_ok());
        // `link_many` never observes `expected_revision` on `Stable` targets;
        // only `Authored` targets may carry `expected_revision: Some(_)`.
        assert!(validate_mcp_journal_json("link_many", &cross_proj_no_alias).is_err());
        let link_many_stable_no_rev =
            serde_json::to_string(&McpJournalEntry::LinkPlan(JournaledLinkPlan {
                scope: scope(1),
                source: nt(1),
                source_class: DocClass::UserDoc,
                source_project: Some(fld(1)),
                expected_revision: None,
                target: JournaledLinkTarget::Stable {
                    note: nt(2),
                    project: Some(fld(2)),
                    class: DocClass::AgentMemory,
                    alias_revision: None,
                    alias_title_digest: None,
                },
            }))
            .unwrap();
        assert!(validate_mcp_journal_json("link_many", &link_many_stable_no_rev).is_ok());
        for expected_revision in [Some(rev(1)), None] {
            let authored = serde_json::to_string(&McpJournalEntry::LinkPlan(JournaledLinkPlan {
                scope: scope(1),
                source: nt(1),
                source_class: DocClass::UserDoc,
                source_project: Some(fld(1)),
                expected_revision,
                target: JournaledLinkTarget::Authored {
                    name_digest: ContentDigest::from_bytes([0xcc; 32]),
                },
            }))
            .unwrap();
            assert!(validate_mcp_journal_json("link_many", &authored).is_ok());
        }

        // `CreatePathSuffix` and `DirectProofPlan::Move` bound `stripped_segments` to MAX_FOLDER_DEPTH (256).
        for (segs, ok) in [
            (MAX_FOLDER_DEPTH as u16, true),
            (MAX_FOLDER_DEPTH as u16 + 1, false),
        ] {
            let create_suffix =
                serde_json::to_string(&McpJournalEntry::CreatePathSuffix(CreatePathSuffixPlan {
                    stripped_segments: segs,
                    space_metadata_probed: false,
                    raw_path_digest: ContentDigest::from_bytes([5; 32]),
                }))
                .unwrap();
            assert_eq!(
                validate_mcp_journal_json("create_note", &create_suffix).is_ok(),
                ok
            );
            let move_route =
                serde_json::to_string(&McpJournalEntry::DirectNoteRoute(DirectNoteRoutePlan {
                    route: NoteRoutePlan {
                        scope: scope(1),
                        note: nt(1),
                        revision: rev(1),
                        class: DocClass::UserDoc,
                        project: None,
                    },
                    proof: DirectProofPlan::Move {
                        slug_digest: ContentDigest::from_bytes([4; 32]),
                        base: Some(fld(1)),
                        stripped_segments: segs,
                        space_metadata_probed: false,
                    },
                }))
                .unwrap();
            assert_eq!(
                validate_mcp_journal_json("move_note", &move_route).is_ok(),
                ok
            );
        }

        // `CreateLinkTargets` requires 1..=100 targets; `CreateLinkBindings` allows empty
        // and requires every index < 100.
        for (count, ok) in [(0usize, false), (100, true), (101, false)] {
            let targets: Vec<_> = (0..count)
                .map(|i| {
                    let mut b = [0u8; 16];
                    b[..8].copy_from_slice(&(i as u64 + 1).to_le_bytes());
                    (NoteId::from_bytes(b), None, DocClass::UserDoc)
                })
                .collect();
            let raw =
                serde_json::to_string(&McpJournalEntry::CreateLinkTargets(CreateLinkTargetsPlan {
                    targets,
                    space_metadata_probed: false,
                }))
                .unwrap();
            assert_eq!(validate_mcp_journal_json("create_note", &raw).is_ok(), ok);
        }
        let empty_bindings =
            serde_json::to_string(&McpJournalEntry::CreateLinkBindings(BTreeMap::new())).unwrap();
        assert!(validate_mcp_journal_json("create_notes", &empty_bindings).is_ok());
        let max_valid_binding = serde_json::to_string(&McpJournalEntry::CreateLinkBindings(
            BTreeMap::from([(MAX_CREATE_LINKS - 1, nt(1))]),
        ))
        .unwrap();
        assert!(validate_mcp_journal_json("create_notes", &max_valid_binding).is_ok());
        let out_of_range_binding = serde_json::to_string(&McpJournalEntry::CreateLinkBindings(
            BTreeMap::from([(MAX_CREATE_LINKS, nt(1))]),
        ))
        .unwrap();
        assert!(validate_mcp_journal_json("create_notes", &out_of_range_binding).is_err());

        // Contradictory FolderRoute, DirectNoteRoute::Move, LinkPlan, and MemoryRoute owner cases.
        let bad_folder_planned =
            serde_json::to_string(&McpJournalEntry::FolderRoute(FolderRoutePlan {
                scope: scope(1),
                folder: fld(1),
                revision: rev(1),
                mutation_class: DocClass::UserDoc,
                is_project: false,
                contains_project: false,
                addressed_project: Some(fld(2)),
                planned_project: Some(fld(3)),
                space_metadata_probed: false,
                operation: FolderOperationPlan::Rename,
                ancestor_revisions: Vec::new(),
            }))
            .unwrap();
        assert!(validate_mcp_journal_json("rename_folder", &bad_folder_planned).is_err());
        let bad_rename_proj =
            serde_json::to_string(&McpJournalEntry::FolderRoute(FolderRoutePlan {
                scope: scope(1),
                folder: fld(1),
                revision: rev(1),
                mutation_class: DocClass::UserDoc,
                is_project: false,
                contains_project: false,
                addressed_project: None,
                planned_project: None,
                space_metadata_probed: false,
                operation: FolderOperationPlan::RenameProject,
                ancestor_revisions: Vec::new(),
            }))
            .unwrap();
        assert!(validate_mcp_journal_json("rename_project", &bad_rename_proj).is_err());

        let bad_move_stripped =
            serde_json::to_string(&McpJournalEntry::DirectNoteRoute(DirectNoteRoutePlan {
                route: NoteRoutePlan {
                    scope: scope(1),
                    note: nt(1),
                    revision: rev(1),
                    class: DocClass::UserDoc,
                    project: None,
                },
                proof: DirectProofPlan::Move {
                    slug_digest: ContentDigest::from_bytes([4; 32]),
                    base: None,
                    stripped_segments: 1,
                    space_metadata_probed: false,
                },
            }))
            .unwrap();
        assert!(validate_mcp_journal_json("move_note", &bad_move_stripped).is_err());

        let link_no_rev = serde_json::to_string(&McpJournalEntry::LinkPlan(JournaledLinkPlan {
            scope: scope(1),
            source: nt(1),
            source_class: DocClass::UserDoc,
            source_project: None,
            expected_revision: None,
            target: JournaledLinkTarget::Authored {
                name_digest: ContentDigest::from_bytes([6; 32]),
            },
        }))
        .unwrap();
        assert!(validate_mcp_journal_json("link", &link_no_rev).is_err());
        assert!(validate_mcp_journal_json("link_many", &link_no_rev).is_ok());

        let link_half_alias =
            serde_json::to_string(&McpJournalEntry::LinkPlan(JournaledLinkPlan {
                scope: scope(1),
                source: nt(1),
                source_class: DocClass::UserDoc,
                source_project: None,
                expected_revision: Some(rev(1)),
                target: JournaledLinkTarget::Stable {
                    note: nt(2),
                    project: None,
                    class: DocClass::UserDoc,
                    alias_revision: Some(rev(2)),
                    alias_title_digest: None,
                },
            }))
            .unwrap();
        assert!(validate_mcp_journal_json("link", &link_half_alias).is_err());
        assert!(validate_mcp_journal_json("link_many", &link_half_alias).is_err());

        let owner_a = PrincipalId::from_bytes([1; 16]);
        let owner_b = PrincipalId::from_bytes([2; 16]);
        let user_mem = serde_json::to_string(&McpJournalEntry::MemoryRoute(MemoryRoutePlan {
            scope: scope(1),
            target: MemoryTarget::User {
                owner: owner_a.clone(),
            },
        }))
        .unwrap();
        assert!(
            validate_mcp_journal_for_owner(owner_a.as_str(), "remember_about_user", &user_mem)
                .is_ok()
        );
        assert!(
            validate_mcp_journal_for_owner(owner_b.as_str(), "remember_about_user", &user_mem)
                .is_err()
        );
    }

    #[test]
    fn ability_plans_enforce_cross_space_parity() {
        let same_space_role = AbilityRef {
            identity: AbilityIdentity::Note {
                note: NoteRef {
                    space_id: sp(1),
                    note_id: nt(1),
                },
            },
            scope: AbilityScope::Space(sp(1)),
            revision: rev(1),
        };
        let cross_space_role = AbilityRef {
            identity: AbilityIdentity::Note {
                note: NoteRef {
                    space_id: sp(1),
                    note_id: nt(1),
                },
            },
            scope: AbilityScope::Space(sp(2)),
            revision: rev(1),
        };
        let cross_project_role = AbilityRef {
            identity: AbilityIdentity::Note {
                note: NoteRef {
                    space_id: sp(1),
                    note_id: nt(1),
                },
            },
            scope: AbilityScope::Project(FolderRef {
                space_id: sp(2),
                folder_id: fld(2),
            }),
            revision: rev(1),
        };
        let start_json = |project: Option<FolderRef>,
                          role: Option<AbilityRef>,
                          expected_project_hint: ExpectedEpisodeProject| {
            serde_json::to_string(&McpJournalEntry::StartEpisode(StartEpisodePlan {
                expected: ControlRevision::new(1).unwrap(),
                requested: EpisodeId::from_bytes([7; 16]),
                project,
                role,
                expected_project_hint,
            }))
            .unwrap()
        };
        let proj_a1 = FolderRef {
            space_id: sp(1),
            folder_id: fld(1),
        };
        let proj_a2 = FolderRef {
            space_id: sp(1),
            folder_id: fld(2),
        };
        let space_b_role = AbilityRef {
            identity: AbilityIdentity::Note {
                note: NoteRef {
                    space_id: sp(2),
                    note_id: nt(2),
                },
            },
            scope: AbilityScope::Space(sp(2)),
            revision: rev(2),
        };
        let proj_a1_role = AbilityRef {
            identity: AbilityIdentity::Note {
                note: NoteRef {
                    space_id: sp(1),
                    note_id: nt(3),
                },
            },
            scope: AbilityScope::Project(proj_a1.clone()),
            revision: rev(3),
        };
        let proj_a2_role = AbilityRef {
            identity: AbilityIdentity::Note {
                note: NoteRef {
                    space_id: sp(1),
                    note_id: nt(4),
                },
            },
            scope: AbilityScope::Project(proj_a2.clone()),
            revision: rev(4),
        };
        let instance_role = AbilityRef {
            identity: AbilityIdentity::Note {
                note: NoteRef {
                    space_id: sp(9),
                    note_id: nt(9),
                },
            },
            scope: AbilityScope::Instance,
            revision: rev(9),
        };
        let system_role = AbilityRef {
            identity: AbilityIdentity::System {
                name: "default".into(),
            },
            scope: AbilityScope::System,
            revision: rev(10),
        };

        assert!(
            validate_mcp_journal_json(
                "start_session",
                &start_json(
                    None,
                    Some(same_space_role.clone()),
                    ExpectedEpisodeProject::Unscoped,
                ),
            )
            .is_ok()
        );
        assert!(
            validate_mcp_journal_json(
                "start_session",
                &start_json(
                    Some(proj_a1.clone()),
                    Some(same_space_role.clone()),
                    ExpectedEpisodeProject::Any,
                ),
            )
            .is_ok()
        );
        assert!(
            validate_mcp_journal_json(
                "start_session",
                &start_json(
                    Some(proj_a1.clone()),
                    Some(proj_a1_role.clone()),
                    ExpectedEpisodeProject::Any,
                ),
            )
            .is_ok()
        );
        assert!(
            validate_mcp_journal_json(
                "start_session",
                &start_json(
                    Some(proj_a1.clone()),
                    Some(instance_role.clone()),
                    ExpectedEpisodeProject::Any,
                ),
            )
            .is_ok()
        );
        assert!(
            validate_mcp_journal_json(
                "start_session",
                &start_json(
                    Some(proj_a1.clone()),
                    Some(system_role.clone()),
                    ExpectedEpisodeProject::Any,
                ),
            )
            .is_ok()
        );
        // Structurally invalid AbilityRefs are rejected.
        assert!(
            validate_mcp_journal_json(
                "start_session",
                &start_json(
                    None,
                    Some(cross_space_role.clone()),
                    ExpectedEpisodeProject::Unscoped,
                ),
            )
            .is_err()
        );
        assert!(
            validate_mcp_journal_json(
                "start_session",
                &start_json(
                    None,
                    Some(cross_project_role.clone()),
                    ExpectedEpisodeProject::Unscoped,
                ),
            )
            .is_err()
        );
        // Structurally valid roles that contradict the episode's effective project are rejected.
        assert!(
            validate_mcp_journal_json(
                "start_session",
                &start_json(
                    Some(proj_a1.clone()),
                    Some(space_b_role.clone()),
                    ExpectedEpisodeProject::Any,
                ),
            )
            .is_err()
        );
        assert!(
            validate_mcp_journal_json(
                "start_session",
                &start_json(
                    Some(proj_a1.clone()),
                    Some(proj_a2_role.clone()),
                    ExpectedEpisodeProject::Any,
                ),
            )
            .is_err()
        );
        assert!(
            validate_mcp_journal_json(
                "start_session",
                &start_json(
                    None,
                    Some(space_b_role.clone()),
                    ExpectedEpisodeProject::Project(proj_a1.clone()),
                ),
            )
            .is_err()
        );
        assert!(
            validate_mcp_journal_json(
                "start_session",
                &start_json(
                    None,
                    Some(proj_a1_role.clone()),
                    ExpectedEpisodeProject::Unscoped,
                ),
            )
            .is_err()
        );
        assert!(
            validate_mcp_journal_json(
                "start_session",
                &start_json(
                    None,
                    Some(same_space_role.clone()),
                    ExpectedEpisodeProject::Any,
                ),
            )
            .is_err()
        );
        assert!(
            validate_mcp_journal_json(
                "start_session",
                &start_json(None, None, ExpectedEpisodeProject::Unavailable),
            )
            .is_err()
        );

        let bind_json = |already_active: bool,
                         role: AbilityRef,
                         project_hint: Option<FolderRef>,
                         clear_project_hint: bool,
                         expected_project_hint: ExpectedEpisodeProject| {
            serde_json::to_string(&McpJournalEntry::BindEpisodeRole(BindEpisodeRolePlan {
                already_active,
                role,
                project_hint,
                clear_project_hint,
                expected_project_hint,
            }))
            .unwrap()
        };
        assert!(
            validate_mcp_journal_json(
                "use_role",
                &bind_json(
                    false,
                    same_space_role.clone(),
                    None,
                    false,
                    ExpectedEpisodeProject::Unscoped,
                ),
            )
            .is_ok()
        );
        assert!(
            validate_mcp_journal_json(
                "use_role",
                &bind_json(
                    true,
                    same_space_role.clone(),
                    Some(proj_a1.clone()),
                    false,
                    ExpectedEpisodeProject::Any,
                ),
            )
            .is_ok()
        );
        assert!(
            validate_mcp_journal_json(
                "use_role",
                &bind_json(
                    true,
                    proj_a1_role.clone(),
                    Some(proj_a1.clone()),
                    false,
                    ExpectedEpisodeProject::Any,
                ),
            )
            .is_ok()
        );
        assert!(
            validate_mcp_journal_json(
                "use_role",
                &bind_json(
                    true,
                    instance_role,
                    Some(proj_a1.clone()),
                    false,
                    ExpectedEpisodeProject::Any,
                ),
            )
            .is_ok()
        );
        assert!(
            validate_mcp_journal_json(
                "use_role",
                &bind_json(
                    true,
                    system_role,
                    Some(proj_a1.clone()),
                    false,
                    ExpectedEpisodeProject::Any,
                ),
            )
            .is_ok()
        );
        assert!(
            validate_mcp_journal_json(
                "use_role",
                &bind_json(
                    false,
                    same_space_role.clone(),
                    None,
                    true,
                    ExpectedEpisodeProject::Unavailable,
                ),
            )
            .is_ok()
        );
        assert!(
            validate_mcp_journal_json(
                "use_role",
                &bind_json(
                    false,
                    cross_space_role,
                    None,
                    false,
                    ExpectedEpisodeProject::Unscoped,
                ),
            )
            .is_err()
        );
        assert!(
            validate_mcp_journal_json(
                "use_role",
                &bind_json(
                    false,
                    cross_project_role,
                    None,
                    false,
                    ExpectedEpisodeProject::Unscoped,
                ),
            )
            .is_err()
        );
        // Explicit project hint must match Space/Project role scope even when
        // the AbilityRef itself is structurally valid.
        assert!(
            validate_mcp_journal_json(
                "use_role",
                &bind_json(
                    true,
                    space_b_role.clone(),
                    Some(proj_a1.clone()),
                    false,
                    ExpectedEpisodeProject::Any,
                ),
            )
            .is_err()
        );
        assert!(
            validate_mcp_journal_json(
                "use_role",
                &bind_json(
                    true,
                    proj_a2_role.clone(),
                    Some(proj_a1.clone()),
                    false,
                    ExpectedEpisodeProject::Any,
                ),
            )
            .is_err()
        );
        assert!(
            validate_mcp_journal_json(
                "use_role",
                &bind_json(
                    false,
                    space_b_role,
                    None,
                    false,
                    ExpectedEpisodeProject::Project(proj_a1.clone()),
                ),
            )
            .is_err()
        );
        assert!(
            validate_mcp_journal_json(
                "use_role",
                &bind_json(
                    false,
                    proj_a1_role.clone(),
                    None,
                    true,
                    ExpectedEpisodeProject::Project(proj_a1.clone()),
                ),
            )
            .is_err()
        );
        assert!(
            validate_mcp_journal_json(
                "use_role",
                &bind_json(
                    false,
                    proj_a1_role.clone(),
                    None,
                    false,
                    ExpectedEpisodeProject::Unscoped,
                ),
            )
            .is_err()
        );
        // Contradictory flags and impossible expected_project_hint states fail closed.
        assert!(
            validate_mcp_journal_json(
                "use_role",
                &bind_json(
                    false,
                    same_space_role.clone(),
                    Some(proj_a1.clone()),
                    true,
                    ExpectedEpisodeProject::Any,
                ),
            )
            .is_err()
        );
        assert!(
            validate_mcp_journal_json(
                "use_role",
                &bind_json(
                    true,
                    same_space_role.clone(),
                    Some(proj_a1.clone()),
                    false,
                    ExpectedEpisodeProject::Unscoped,
                ),
            )
            .is_err()
        );
        assert!(
            validate_mcp_journal_json(
                "use_role",
                &bind_json(
                    true,
                    same_space_role.clone(),
                    None,
                    true,
                    ExpectedEpisodeProject::Project(proj_a1.clone()),
                ),
            )
            .is_err()
        );
        assert!(
            validate_mcp_journal_json(
                "use_role",
                &bind_json(
                    false,
                    same_space_role.clone(),
                    None,
                    false,
                    ExpectedEpisodeProject::Any,
                ),
            )
            .is_err()
        );
        assert!(
            validate_mcp_journal_json(
                "use_role",
                &bind_json(
                    false,
                    same_space_role.clone(),
                    None,
                    false,
                    ExpectedEpisodeProject::Unavailable,
                ),
            )
            .is_err()
        );

        let bad_mute = serde_json::to_string(&McpJournalEntry::MuteAbility(MuteAbilityPlan {
            target: MuteAbilityTarget::Note(NoteSpaceAnchorPlan {
                note: NoteRef {
                    space_id: sp(1),
                    note_id: nt(1),
                },
                history: scope(2),
            }),
            mode: MuteAbilityMode::MissingUnmute,
        }))
        .unwrap();
        assert!(validate_mcp_journal_json("edit_ability", &bad_mute).is_err());

        let bad_edit_system =
            serde_json::to_string(&McpJournalEntry::EditAbility(EditAbilityPlan {
                identity: AbilityIdentity::System {
                    name: "architect".into(),
                },
                history: scope(1),
                kind: AbilityKind::Role,
                version: AbilityVersion {
                    scope: AbilityScope::System,
                    revision: rev(1),
                },
                resolved_skills: None,
                rename_file: false,
                plan_digest: ContentDigest::from_bytes([5; 32]),
            }))
            .unwrap();
        assert!(validate_mcp_journal_json("edit_ability", &bad_edit_system).is_err());

        let bad_delete =
            serde_json::to_string(&McpJournalEntry::DeleteAbility(DeleteAbilityPlan {
                history: scope(1),
                note_id: nt(1),
                version: AbilityVersion {
                    scope: AbilityScope::Space(sp(2)),
                    revision: rev(1),
                },
            }))
            .unwrap();
        assert!(validate_mcp_journal_json("delete_ability", &bad_delete).is_err());

        // Extra episode matrix cases: explicit project vs conflicting expected hint,
        // inherited Project(P) matching/mismatching roles, and clear_project_hint + Any.
        assert!(
            validate_mcp_journal_json(
                "start_session",
                &start_json(
                    Some(proj_a1.clone()),
                    Some(same_space_role.clone()),
                    ExpectedEpisodeProject::Project(proj_a2.clone()),
                ),
            )
            .is_err()
        );
        assert!(
            validate_mcp_journal_json(
                "start_session",
                &start_json(
                    None,
                    Some(proj_a1_role.clone()),
                    ExpectedEpisodeProject::Project(proj_a1.clone()),
                ),
            )
            .is_ok()
        );
        assert!(
            validate_mcp_journal_json(
                "start_session",
                &start_json(
                    None,
                    Some(proj_a2_role.clone()),
                    ExpectedEpisodeProject::Project(proj_a1.clone()),
                ),
            )
            .is_err()
        );
        assert!(
            validate_mcp_journal_json(
                "use_role",
                &bind_json(
                    false,
                    proj_a1_role.clone(),
                    None,
                    false,
                    ExpectedEpisodeProject::Project(proj_a1.clone()),
                ),
            )
            .is_ok()
        );
        assert!(
            validate_mcp_journal_json(
                "use_role",
                &bind_json(
                    false,
                    proj_a2_role.clone(),
                    None,
                    false,
                    ExpectedEpisodeProject::Project(proj_a1.clone()),
                ),
            )
            .is_err()
        );
        assert!(
            validate_mcp_journal_json(
                "use_role",
                &bind_json(
                    false,
                    same_space_role.clone(),
                    None,
                    true,
                    ExpectedEpisodeProject::Any,
                ),
            )
            .is_err()
        );

        let bad_create_proj_dest =
            serde_json::to_string(&McpJournalEntry::CreateAbility(CreateAbilityPlan {
                history: scope(1),
                scope: AbilityScope::Project(proj_a1.clone()),
                destination: NoteDestination::EnsureSuffix {
                    base: Some(fld(2)),
                    suffix: ".abilities".into(),
                },
                note_id: nt(1),
                resolved_skills: Vec::new(),
            }))
            .unwrap();
        assert!(validate_mcp_journal_json("create_ability", &bad_create_proj_dest).is_err());

        let bad_create_space_suffix =
            serde_json::to_string(&McpJournalEntry::CreateAbility(CreateAbilityPlan {
                history: scope(1),
                scope: AbilityScope::Space(sp(1)),
                destination: NoteDestination::EnsureSuffix {
                    base: None,
                    suffix: ".project-abilities".into(),
                },
                note_id: nt(1),
                resolved_skills: Vec::new(),
            }))
            .unwrap();
        assert!(validate_mcp_journal_json("create_ability", &bad_create_space_suffix).is_err());

        let ok_create_root_proj =
            serde_json::to_string(&McpJournalEntry::CreateAbility(CreateAbilityPlan {
                history: scope(1),
                scope: AbilityScope::Project(proj_a1.clone()),
                destination: NoteDestination::EnsureSuffix {
                    base: Some(proj_a1.folder_id.clone()),
                    suffix: ".project-abilities".into(),
                },
                note_id: nt(1),
                resolved_skills: vec![AbilityIdentity::System {
                    name: "helper".into(),
                }],
            }))
            .unwrap();
        assert!(validate_mcp_journal_json("create_ability", &ok_create_root_proj).is_ok());

        let bad_create_self_skill =
            serde_json::to_string(&McpJournalEntry::CreateAbility(CreateAbilityPlan {
                history: scope(1),
                scope: AbilityScope::Space(sp(1)),
                destination: NoteDestination::EnsureSuffix {
                    base: None,
                    suffix: ".abilities".into(),
                },
                note_id: nt(1),
                resolved_skills: vec![AbilityIdentity::Note {
                    note: NoteRef {
                        space_id: sp(1),
                        note_id: nt(1),
                    },
                }],
            }))
            .unwrap();
        assert!(validate_mcp_journal_json("create_ability", &bad_create_self_skill).is_err());

        let bad_edit_skill_with_skills =
            serde_json::to_string(&McpJournalEntry::EditAbility(EditAbilityPlan {
                identity: AbilityIdentity::Note {
                    note: NoteRef {
                        space_id: sp(1),
                        note_id: nt(1),
                    },
                },
                history: scope(1),
                kind: AbilityKind::Skill,
                version: AbilityVersion {
                    scope: AbilityScope::Space(sp(1)),
                    revision: rev(1),
                },
                resolved_skills: Some(vec![AbilityIdentity::System {
                    name: "helper".into(),
                }]),
                rename_file: false,
                plan_digest: ContentDigest::from_bytes([5; 32]),
            }))
            .unwrap();
        assert!(validate_mcp_journal_json("edit_ability", &bad_edit_skill_with_skills).is_err());

        let bad_create =
            serde_json::to_string(&McpJournalEntry::CreateAbility(CreateAbilityPlan {
                history: scope(1),
                scope: AbilityScope::System,
                destination: NoteDestination::Existing(Some(fld(1))),
                note_id: nt(1),
                resolved_skills: Vec::new(),
            }))
            .unwrap();
        assert!(validate_mcp_journal_json("create_ability", &bad_create).is_err());

        // Null byte inside operation must fail closed even on Invocation.
        assert!(
            validate_mcp_journal_json("get\0note", r#"{"kind":"invocation","plan":true}"#).is_err()
        );

        // Depth bounds on CreateProject and FolderRoute must match live producers.
        let create_project_json = |prefix_depth: u16| {
            serde_json::to_string(&McpJournalEntry::CreateProject(ProjectRoutePlan {
                reference: proj_a1.clone(),
                scope: scope(1),
                project_prefix_digest: (prefix_depth, ContentDigest::from_bytes([11; 32])),
                leaf_prefix_digest: ContentDigest::from_bytes([12; 32]),
                space_metadata_probed: false,
            }))
            .unwrap()
        };
        assert!(
            validate_mcp_journal_json("create_note", &create_project_json(MAX_FOLDER_DEPTH as u16))
                .is_ok()
        );
        assert!(
            validate_mcp_journal_json(
                "create_note",
                &create_project_json(MAX_FOLDER_DEPTH as u16 + 1),
            )
            .is_err()
        );

        let make_ancestors = |count: usize| -> Vec<(FolderId, RevisionId)> {
            (0..count)
                .map(|idx| {
                    let mut bytes = [0u8; 16];
                    bytes[..8].copy_from_slice(&((idx as u64) + 100).to_le_bytes());
                    (FolderId::from_bytes(bytes), RevisionId::from_bytes(bytes))
                })
                .collect()
        };
        let folder_route_json =
            |operation: FolderOperationPlan,
             is_project: bool,
             ancestors: Vec<(FolderId, RevisionId)>| {
                serde_json::to_string(&McpJournalEntry::FolderRoute(FolderRoutePlan {
                    scope: scope(1),
                    folder: fld(1),
                    revision: rev(1),
                    mutation_class: DocClass::UserDoc,
                    is_project,
                    contains_project: is_project,
                    addressed_project: is_project.then(|| fld(1)),
                    planned_project: is_project.then(|| fld(1)),
                    space_metadata_probed: false,
                    operation,
                    ancestor_revisions: ancestors,
                }))
                .unwrap()
            };
        assert!(
            validate_mcp_journal_json(
                "rename_folder",
                &folder_route_json(
                    FolderOperationPlan::Rename,
                    false,
                    make_ancestors(MAX_FOLDER_DEPTH),
                ),
            )
            .is_ok()
        );
        assert!(
            validate_mcp_journal_json(
                "rename_folder",
                &folder_route_json(
                    FolderOperationPlan::Rename,
                    false,
                    make_ancestors(MAX_FOLDER_DEPTH + 1),
                ),
            )
            .is_err()
        );
        assert!(
            validate_mcp_journal_json(
                "rename_project",
                &folder_route_json(
                    FolderOperationPlan::RenameProject,
                    true,
                    make_ancestors(MAX_FOLDER_DEPTH),
                ),
            )
            .is_ok()
        );
        assert!(
            validate_mcp_journal_json(
                "rename_project",
                &folder_route_json(
                    FolderOperationPlan::RenameProject,
                    true,
                    make_ancestors(MAX_FOLDER_DEPTH + 1),
                ),
            )
            .is_err()
        );
        let move_ok_ancestors = make_ancestors(MAX_FOLDER_DEPTH + 1);
        let move_parent_ok = move_ok_ancestors[0].0.clone();
        assert!(
            validate_mcp_journal_json(
                "move_folder",
                &folder_route_json(
                    FolderOperationPlan::Move {
                        parent: move_parent_ok,
                    },
                    false,
                    move_ok_ancestors,
                ),
            )
            .is_ok()
        );
        let move_bad_ancestors = make_ancestors(MAX_FOLDER_DEPTH + 2);
        let move_parent_bad = move_bad_ancestors[0].0.clone();
        assert!(
            validate_mcp_journal_json(
                "move_folder",
                &folder_route_json(
                    FolderOperationPlan::Move {
                        parent: move_parent_bad,
                    },
                    false,
                    move_bad_ancestors,
                ),
            )
            .is_err()
        );
    }
}
