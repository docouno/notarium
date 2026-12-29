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
            if let Some(role) = &plan.role {
                validate_ability_ref(role)?;
            }
            operation == "start_session"
        }
        McpJournalEntry::BindEpisodeRole(plan) => {
            validate_ability_ref(&plan.role)?;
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
        McpJournalEntry::DirectNoteRoute(plan) => matches!(
            (operation, &plan.proof),
            ("edit_note", DirectProofPlan::Edit(_))
                | ("rename_note", DirectProofPlan::Rename { .. })
                | ("move_note", DirectProofPlan::Move { .. })
                | ("delete_note", DirectProofPlan::None)
        ),
        McpJournalEntry::LinkPlan(_) => matches!(operation, "link" | "link_many"),
        McpJournalEntry::CreateProject(plan) => {
            matches!(operation, "create_note" | "create_notes")
                && plan.reference.space_id == plan.scope.space_id
        }
        McpJournalEntry::CreatePathSuffix(_) | McpJournalEntry::CreateLinkTargets(_) => {
            matches!(operation, "create_note" | "create_notes")
        }
        McpJournalEntry::CreateLinkBindings(_) => operation == "create_notes",
        McpJournalEntry::FolderRoute(plan) => matches!(
            (operation, &plan.operation),
            ("move_folder", FolderOperationPlan::Move { .. })
                | ("rename_folder", FolderOperationPlan::Rename)
                | ("rename_project", FolderOperationPlan::RenameProject)
        ),
        McpJournalEntry::CreateAbility(plan) => {
            let note_identity = AbilityIdentity::Note {
                note: NoteRef {
                    space_id: plan.history.space_id.clone(),
                    note_id: plan.note_id.clone(),
                },
            };
            validate_ability_identity_scope(&note_identity, &plan.scope)?;
            for skill in &plan.resolved_skills {
                validate_ability_identity(skill)?;
            }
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
                for skill in skills {
                    validate_ability_identity(skill)?;
                }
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
                operation,
                ancestor_revisions: Vec::new(),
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
        let start_json = |role: AbilityRef| {
            serde_json::to_string(&McpJournalEntry::StartEpisode(StartEpisodePlan {
                expected: ControlRevision::new(1).unwrap(),
                requested: EpisodeId::from_bytes([7; 16]),
                project: None,
                role: Some(role),
                expected_project_hint: ExpectedEpisodeProject::Any,
            }))
            .unwrap()
        };
        assert!(
            validate_mcp_journal_json("start_session", &start_json(same_space_role.clone()))
                .is_ok()
        );
        assert!(
            validate_mcp_journal_json("start_session", &start_json(cross_space_role.clone()))
                .is_err()
        );
        assert!(
            validate_mcp_journal_json("start_session", &start_json(cross_project_role.clone()))
                .is_err()
        );

        let bind_json = |role: AbilityRef| {
            serde_json::to_string(&McpJournalEntry::BindEpisodeRole(BindEpisodeRolePlan {
                already_active: false,
                role,
                project_hint: None,
                clear_project_hint: false,
                expected_project_hint: ExpectedEpisodeProject::Any,
            }))
            .unwrap()
        };
        assert!(validate_mcp_journal_json("use_role", &bind_json(same_space_role)).is_ok());
        assert!(validate_mcp_journal_json("use_role", &bind_json(cross_space_role)).is_err());
        assert!(validate_mcp_journal_json("use_role", &bind_json(cross_project_role)).is_err());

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
    }
}
