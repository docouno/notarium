//! Pure declarative `nota` view specification compiler and validator.
//!
//! Shared between pre-commit view-block patching (`notarium-syntax`) and
//! derived view compilation (`notarium-projections`) with zero storage dependencies.

use crate::{nota::effective_view_id, unicode::lookup_key};
use notarium_core::{
    DomainError, DomainResult,
    classes::{DocClass, authorize_field_key},
    document::{ViewBlock, ViewState},
    error::ValidationReason,
    ids::{FolderId, ViewKey},
    ports::{BoardGroupFieldKind, GroupKey},
    query::{
        Bound, Direction, FieldFilterAstV1, FieldSchema, FieldType, Predicate, ScalarType,
        SortColumn, SortKey, SortSpec, ValueRange,
    },
    value::{Date, ExactNumber, ScalarValue, Timestamp, YamlValue},
};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, btree_map::Entry};

type Fields = BTreeMap<String, YamlValue>;

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ViewKind {
    Table,
    List,
    Board,
    Calendar,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SourceScope {
    #[default]
    Space,
    Project,
    Folder,
}

fn deserialize_v1_folder_id<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<FolderId, D::Error> {
    let raw = String::deserialize(deserializer)?;
    FolderId::parse_v1(&raw).map_err(serde::de::Error::custom)
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum SourceFolder {
    Id(#[serde(deserialize_with = "deserialize_v1_folder_id")] FolderId),
    Path(String),
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ViewSource {
    pub scope: SourceScope,
    #[serde(deserialize_with = "notarium_core::ports::control::deserialize_required_option")]
    pub folder: Option<SourceFolder>,
    pub recursive: bool,
    pub classes: BTreeSet<DocClass>,
    /// Keys in the same Unicode lookup form as the structural tag index.
    pub tags: BTreeSet<String>,
}

impl Default for ViewSource {
    fn default() -> Self {
        Self {
            scope: SourceScope::Space,
            folder: None,
            recursive: true,
            classes: BTreeSet::from([DocClass::UserDoc]),
            tags: BTreeSet::new(),
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NotaDescriptor {
    pub kind: ViewKind,
    pub source: ViewSource,
    pub filter: FieldFilterAstV1,
    pub sort: SortSpec,
    #[serde(deserialize_with = "notarium_core::ports::control::deserialize_required_option")]
    pub group_by: Option<String>,
    #[serde(deserialize_with = "notarium_core::ports::control::deserialize_required_option")]
    pub date_field: Option<String>,
    pub columns: Vec<GroupKey>,
    /// Authored presentation data survives projection and schema recompilation.
    pub presentation: BTreeMap<String, YamlValue>,
}

impl NotaDescriptor {
    pub fn board_group_kind(
        &self,
        schema: &BTreeMap<String, FieldSchema>,
    ) -> DomainResult<BoardGroupFieldKind> {
        let field = self
            .group_by
            .as_deref()
            .filter(|_| self.kind == ViewKind::Board)
            .ok_or_else(invalid_view)?;
        match schema.get(field).map(|value| &value.kind) {
            None => Ok(BoardGroupFieldKind::Scalar),
            Some(FieldType::Scalar(ScalarType::String)) => Ok(BoardGroupFieldKind::String),
            Some(FieldType::Scalar(ScalarType::Bool)) => Ok(BoardGroupFieldKind::Bool),
            Some(FieldType::Scalar(ScalarType::Number)) => Ok(BoardGroupFieldKind::Number),
            Some(FieldType::Scalar(ScalarType::Date)) => Ok(BoardGroupFieldKind::Date),
            Some(FieldType::Scalar(ScalarType::Timestamp)) => Ok(BoardGroupFieldKind::Timestamp),
            Some(FieldType::List(_) | FieldType::Map) => Err(invalid_view()),
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum DescriptorState {
    Ready(Box<NotaDescriptor>),
    Rejected(ValidationReason),
}

#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CompiledViews {
    pub descriptors: BTreeMap<ViewKey, DescriptorState>,
    pub has_pending_nota: bool,
    pub has_invalid_nota: bool,
}

impl CompiledViews {
    pub fn get(&self, id: &ViewKey) -> DomainResult<&NotaDescriptor> {
        match self.descriptors.get(id) {
            Some(DescriptorState::Ready(descriptor)) => Ok(descriptor),
            Some(DescriptorState::Rejected(reason)) => Err(DomainError::validation(*reason)),
            None if self.has_pending_nota => {
                Err(DomainError::validation(ValidationReason::PendingView))
            }
            None if self.has_invalid_nota => Err(invalid_view()),
            None => Err(DomainError::ResourceNotFound),
        }
    }
}

pub struct ViewCompileInput<'a> {
    pub id: Option<ViewKey>,
    pub parsed_id: bool,
    pub state: &'a ViewState,
    pub config: Option<&'a YamlValue>,
}

/// Compile extracted `ViewBlock`s against a Space field schema.
pub fn compile_views(
    blocks: &[ViewBlock],
    schema: &BTreeMap<String, FieldSchema>,
) -> CompiledViews {
    compile_inputs(
        blocks.iter().map(|block| ViewCompileInput {
            id: effective_view_id(block),
            parsed_id: block.id.is_some(),
            state: &block.state,
            config: block.config.as_ref(),
        }),
        schema,
    )
}

/// Compile pre-extracted inputs (for projection schema recompilation).
pub fn compile_inputs<'a>(
    blocks: impl IntoIterator<Item = ViewCompileInput<'a>>,
    schema: &BTreeMap<String, FieldSchema>,
) -> CompiledViews {
    let mut result = CompiledViews::default();
    for block in blocks {
        let Some(id) = block.id else {
            match block.state {
                ViewState::Pending => result.has_pending_nota = true,
                ViewState::Invalid | ViewState::Ready => result.has_invalid_nota = true,
            }
            continue;
        };
        let entry = result.descriptors.entry(id.clone());
        match entry {
            Entry::Vacant(entry) => {
                let state = match block.state {
                    ViewState::Ready => match compile_ready(block.config, &id, schema) {
                        Ok(descriptor) => DescriptorState::Ready(Box::new(descriptor)),
                        Err(DomainError::ValidationFailed { diagnostic }) => {
                            DescriptorState::Rejected(diagnostic.reason)
                        }
                        Err(_) => DescriptorState::Rejected(ValidationReason::InvalidView),
                    },
                    ViewState::Pending if !block.parsed_id => {
                        DescriptorState::Rejected(ValidationReason::PendingView)
                    }
                    ViewState::Invalid | ViewState::Pending => {
                        DescriptorState::Rejected(ValidationReason::InvalidView)
                    }
                };
                entry.insert(state);
            }
            Entry::Occupied(mut entry) => {
                entry.insert(DescriptorState::Rejected(ValidationReason::DuplicateViewId));
                if !block.parsed_id && *block.state == ViewState::Pending {
                    result.has_pending_nota = true;
                } else {
                    result.has_invalid_nota = true;
                }
            }
        }
    }
    result
}

/// Validate a single ready view configuration against the Space field schema.
/// Public callers use `compile_views` or `validate_proposed_view` for sibling ID checks.
pub(crate) fn validate_view_config(
    config: &YamlValue,
    id: &ViewKey,
    schema: &BTreeMap<String, FieldSchema>,
) -> DomainResult<NotaDescriptor> {
    compile_ready(Some(config), id, schema)
}

fn invalid_view() -> DomainError {
    DomainError::validation(ValidationReason::InvalidView)
}

fn invalid_query() -> DomainError {
    DomainError::validation(ValidationReason::InvalidQuery)
}

/// Check only what the patch fixes independently of the original mapping.
/// A missing key may be inherited. An explicit removal cannot be.
pub(super) fn validate_patch(patch: &super::ViewBlockPatch) -> DomainResult<()> {
    use crate::frontmatter::FieldEdit;

    let removed = |edits: &[FieldEdit], name: &str| {
        edits
            .iter()
            .any(|edit| matches!(edit, FieldEdit::Unset { key } if key == name))
    };
    let mut kind = None;
    let mut group_by = None;
    let mut date_field = None;
    let mut filter = None;
    let mut sort = Vec::new();
    let mut columns = Vec::new();
    for edit in &patch.common {
        let FieldEdit::Set { key, value } = edit else {
            if edit.key() == "type" {
                return Err(invalid_view());
            }
            continue;
        };
        match key.as_str() {
            "version" => validate_version(Some(value))?,
            "type" => kind = Some(parse_kind(value)?),
            "group_by" => group_by = Some(view_field(value)?),
            "date_field" => date_field = Some(view_field(value)?),
            "filter" => filter = Some(parse_filter(Some(value), &BTreeMap::new())?),
            "sort" => sort = parse_sort_keys(value)?,
            _ => {}
        }
    }
    if kind == Some(ViewKind::Board) && removed(&patch.common, "group_by")
        || kind == Some(ViewKind::Calendar) && removed(&patch.common, "date_field")
    {
        return Err(invalid_view());
    }
    if kind == Some(ViewKind::Board) {
        for edit in &patch.options {
            if let FieldEdit::Set { key, value } = edit
                && key == "columns"
            {
                columns = parse_column_values(Some(value), None)?;
            }
        }
    }
    // Only an implicit field sort forces a declaration. Each field is
    // independent, so intersect its scalar types without building schemas.
    for field in &sort {
        let name = field.name;
        if field.kind.is_some() || name == "updated_at" {
            continue;
        }
        authorize_field_key(name)?;
        let same = sort.iter().filter(|key| key.name == name);
        let nullable = same.clone().find_map(|key| key.nullable).unwrap_or(true);
        let compatible = |ty| {
            same.clone().all(|key| key.matches(ty, nullable))
                && (kind != Some(ViewKind::Calendar) || date_field.as_deref() != Some(name)
                    || calendar_type(ty))
                && (group_by.as_deref() != Some(name) || columns.iter().all(|column|
                    matches!(column, GroupKey::Value(value) if accepts_literal(ty, true, value))))
                && filter.as_ref().is_none_or(|f| accepts_filter(&f.predicate, name, ty, nullable))
        };
        use ScalarType::*;
        if ![String, Bool, Number, Date, Timestamp]
            .into_iter()
            .any(compatible)
        {
            return Err(unsupported_sort());
        }
    }
    if !patch.source.is_empty() {
        let mut source = Fields::new();
        super::apply_fields(&mut source, &patch.source);
        parse_source(&source, !removed(&patch.source, "folder"))?;
    }
    Ok(())
}

fn calendar_type(kind: ScalarType) -> bool {
    matches!(kind, ScalarType::Date | ScalarType::Timestamp)
}

// Without a declaration scalar() infers dates from strings. A declared
// string field would keep the same literal as text.
fn accepts_literal(kind: ScalarType, nullable: bool, value: &ScalarValue) -> bool {
    kind.accepts(value)
        || (nullable && *value == ScalarValue::Null)
        || (kind == ScalarType::String
            && matches!(value, ScalarValue::Date(_) | ScalarValue::Timestamp(_)))
}

fn accepts_filter(p: &Predicate, field: &str, kind: ScalarType, nullable: bool) -> bool {
    match p {
        Predicate::All(items) | Predicate::Any(items) => items
            .iter()
            .all(|item| accepts_filter(item, field, kind, nullable)),
        Predicate::Not(item) => accepts_filter(item, field, kind, nullable),
        Predicate::Eq { key, value } => key != field || accepts_literal(kind, nullable, value),
        Predicate::Contains { key, .. } => key != field,
        Predicate::NumberRange { key, .. } => key != field || kind == ScalarType::Number,
        Predicate::DateRange { key, .. } => key != field || kind == ScalarType::Date,
        Predicate::TimestampRange { key, .. } => key != field || kind == ScalarType::Timestamp,
        Predicate::Exists { .. } | Predicate::IsAbsent { .. } | Predicate::IsBad { .. } => true,
    }
}

fn validate_version(version: Option<&YamlValue>) -> DomainResult<()> {
    if let Some(version) = version
        && !matches!(version, YamlValue::Number(value) if value.as_json().as_u64() == Some(1))
    {
        return Err(DomainError::validation(
            ValidationReason::UnsupportedQueryVersion,
        ));
    }
    Ok(())
}

fn parse_kind(value: &YamlValue) -> DomainResult<ViewKind> {
    match string(value)? {
        "table" => Ok(ViewKind::Table),
        "list" => Ok(ViewKind::List),
        "board" => Ok(ViewKind::Board),
        "calendar" => Ok(ViewKind::Calendar),
        _ => Err(invalid_view()),
    }
}

fn view_field(value: &YamlValue) -> DomainResult<String> {
    valid_field_name(value).map_err(|_| invalid_view())
}

fn parse_filter(
    value: Option<&YamlValue>,
    schema: &BTreeMap<String, FieldSchema>,
) -> DomainResult<FieldFilterAstV1> {
    let filter = FieldFilterAstV1 {
        version: 1,
        predicate: value
            .map(|value| parse_predicate(value, schema, 0, &mut 0))
            .transpose()?
            .unwrap_or_else(|| Predicate::All(Vec::new())),
    };
    filter.validate_declared(schema)?;
    Ok(filter)
}

fn compile_ready(
    config: Option<&YamlValue>,
    id: &ViewKey,
    schema: &BTreeMap<String, FieldSchema>,
) -> DomainResult<NotaDescriptor> {
    let Some(YamlValue::Mapping(fields)) = config else {
        return Err(invalid_view());
    };
    if string(fields.get("id").ok_or_else(invalid_view)?)? != id.as_str() {
        return Err(invalid_view());
    }
    validate_version(fields.get("version"))?;
    let kind = parse_kind(fields.get("type").ok_or_else(invalid_view)?)?;
    let filter = parse_filter(fields.get("filter"), schema)?;
    let group_by = fields.get("group_by").map(view_field).transpose()?;
    let date_field = fields.get("date_field").map(view_field).transpose()?;
    if kind == ViewKind::Calendar {
        let field = date_field
            .as_deref()
            .filter(|field| !field.is_empty())
            .ok_or_else(invalid_view)?;
        if schema.get(field).is_some_and(|declaration| {
            !matches!(declaration.kind, FieldType::Scalar(kind) if calendar_type(kind))
        }) {
            return Err(invalid_view());
        }
    }
    let columns = if kind == ViewKind::Board {
        parse_columns(
            fields.get("options"),
            group_by.as_deref().and_then(|key| schema.get(key)),
        )?
    } else {
        Vec::new()
    };
    let descriptor = NotaDescriptor {
        kind,
        source: fields
            .get("source")
            .map(|value| parse_source(mapping(value)?, false))
            .transpose()?
            .unwrap_or_default(),
        filter,
        sort: fields
            .get("sort")
            .map(|value| {
                let keys = parse_sort_keys(value)?
                    .into_iter()
                    .map(|key| key.bind(schema))
                    .collect::<DomainResult<_>>()?;
                SortSpec::new(keys)
            })
            .transpose()?
            .unwrap_or_default(),
        group_by,
        date_field,
        columns,
        presentation: fields
            .iter()
            .filter(|(key, _)| {
                !matches!(
                    key.as_str(),
                    "id" | "version"
                        | "type"
                        | "source"
                        | "filter"
                        | "sort"
                        | "group_by"
                        | "date_field"
                )
            })
            .map(|(key, value)| (key.clone(), value.clone()))
            .collect(),
    };
    if kind == ViewKind::Board {
        descriptor.board_group_kind(schema)?;
        if descriptor.group_by.as_ref().is_some_and(String::is_empty) {
            return Err(invalid_view());
        }
    }
    Ok(descriptor)
}

fn mapping(value: &YamlValue) -> DomainResult<&Fields> {
    match value {
        YamlValue::Mapping(fields) => Ok(fields),
        _ => Err(invalid_view()),
    }
}

fn sequence(value: &YamlValue) -> DomainResult<&[YamlValue]> {
    match value {
        YamlValue::Sequence(items) => Ok(items),
        _ => Err(invalid_view()),
    }
}

fn string(value: &YamlValue) -> DomainResult<&str> {
    match value {
        YamlValue::String(text) => Ok(text),
        _ => Err(invalid_view()),
    }
}

fn optional_string<'a>(fields: &'a Fields, key: &str) -> DomainResult<Option<&'a str>> {
    fields.get(key).map(string).transpose()
}

fn boolean(value: &YamlValue) -> DomainResult<bool> {
    match value {
        YamlValue::Bool(value) => Ok(*value),
        _ => Err(invalid_view()),
    }
}

const MAX_SOURCE_TAGS: usize = 256;

fn parse_source(fields: &Fields, may_inherit_folder: bool) -> DomainResult<ViewSource> {
    if fields.keys().any(|key| {
        !matches!(
            key.as_str(),
            "scope" | "folder" | "recursive" | "classes" | "tags"
        )
    }) {
        return Err(invalid_view());
    }
    let folder = optional_string(fields, "folder")?
        .map(parse_source_folder)
        .transpose()?;
    let scope = match optional_string(fields, "scope")? {
        None if folder.is_some() => SourceScope::Folder,
        None => SourceScope::Space,
        Some("space") if folder.is_none() => SourceScope::Space,
        Some("project") if folder.is_none() => SourceScope::Project,
        Some("folder") if folder.is_some() || may_inherit_folder => SourceScope::Folder,
        _ => return Err(invalid_view()),
    };
    let mut classes = match fields.get("classes") {
        Some(value) => sequence(value)?
            .iter()
            .map(parse_class)
            .collect::<DomainResult<_>>()?,
        None => BTreeSet::from([DocClass::UserDoc]),
    };
    classes.remove(&DocClass::EncryptedNote);
    let tags = fields
        .get("tags")
        .map(|tags| {
            let items = sequence(tags)?;
            if items.len() > MAX_SOURCE_TAGS {
                return Err(DomainError::validation(ValidationReason::InvalidLimit));
            }
            items
                .iter()
                .map(|tag| {
                    let tag = string(tag)?.trim_start_matches('#');
                    if tag.is_empty() {
                        return Err(invalid_view());
                    }
                    Ok(lookup_key(tag))
                })
                .collect::<DomainResult<_>>()
        })
        .transpose()?
        .unwrap_or_default();
    Ok(ViewSource {
        scope,
        folder,
        recursive: fields
            .get("recursive")
            .map(boolean)
            .transpose()?
            .unwrap_or(true),
        classes,
        tags,
    })
}

fn parse_source_folder(value: &str) -> DomainResult<SourceFolder> {
    if let Ok(id) = FolderId::parse_v1(value) {
        return Ok(SourceFolder::Id(id));
    }
    // Root-relative path lookup belongs to the retained projection cut.
    if value == "/" {
        return Ok(SourceFolder::Path(value.to_owned()));
    }
    let parts: Vec<_> = value
        .strip_prefix('/')
        .unwrap_or(value)
        .split('/')
        .collect();
    if parts.len() > notarium_core::model::MAX_FOLDER_DEPTH {
        return Err(invalid_view());
    }
    for part in parts {
        crate::unicode::validate_component(part).map_err(|_| invalid_view())?;
    }
    Ok(SourceFolder::Path(value.to_owned()))
}

fn parse_class(value: &YamlValue) -> DomainResult<DocClass> {
    match string(value)? {
        "user-doc" => Ok(DocClass::UserDoc),
        "encrypted-note" => Ok(DocClass::EncryptedNote),
        "agent-memory" => Ok(DocClass::AgentMemory),
        "skill" => Ok(DocClass::Skill),
        "profile" => Ok(DocClass::Profile),
        _ => Err(invalid_view()),
    }
}

struct SortField<'a> {
    name: &'a str,
    kind: Option<ScalarType>,
    nullable: Option<bool>,
    direction: Direction,
}

impl SortField<'_> {
    fn matches(&self, kind: ScalarType, nullable: bool) -> bool {
        self.kind.is_none_or(|ty| ty == kind) && self.nullable.is_none_or(|value| value == nullable)
    }

    fn bind(self, schema: &BTreeMap<String, FieldSchema>) -> DomainResult<SortKey> {
        let column = if self.name == "updated_at" {
            SortColumn::UpdatedAt
        } else {
            let field = match schema.get(self.name) {
                Some(field) if matches!(field.kind, FieldType::Scalar(kind) if self.matches(kind, field.nullable)) => {
                    field.clone()
                }
                Some(_) => return Err(unsupported_sort()),
                None => FieldSchema {
                    kind: FieldType::Scalar(self.kind.ok_or_else(unsupported_sort)?),
                    nullable: self.nullable.unwrap_or(true),
                },
            };
            SortColumn::Field {
                key: self.name.to_owned(),
                schema: field,
            }
        };
        Ok(SortKey {
            column,
            direction: self.direction,
        })
    }
}

fn parse_sort_keys(value: &YamlValue) -> DomainResult<Vec<SortField<'_>>> {
    let keys = sequence(value)?;
    if keys.is_empty() || keys.len() > 8 {
        return Err(DomainError::validation(ValidationReason::InvalidLimit));
    }
    let mut result = Vec::with_capacity(keys.len());
    for key in keys {
        let key = mapping(key)?;
        if key
            .keys()
            .any(|k| !matches!(k.as_str(), "field" | "direction" | "type" | "nullable"))
        {
            return Err(invalid_view());
        }
        let name = optional_string(key, "field")?.ok_or_else(invalid_view)?;
        if name.is_empty() || name == "__proto__" {
            return Err(invalid_view());
        }
        let direction = match optional_string(key, "direction")? {
            None | Some("asc") => Direction::Asc,
            Some("desc") => Direction::Desc,
            _ => return Err(invalid_view()),
        };
        let field = SortField {
            name,
            kind: optional_string(key, "type")?
                .map(parse_scalar_type)
                .transpose()?,
            nullable: key.get("nullable").map(boolean).transpose()?,
            direction,
        };
        if name == "updated_at" && !field.matches(ScalarType::Timestamp, false) {
            return Err(unsupported_sort());
        }
        result.push(field);
    }
    Ok(result)
}

fn unsupported_sort() -> DomainError {
    DomainError::validation(ValidationReason::UnsupportedSortType)
}

fn parse_scalar_type(value: &str) -> DomainResult<ScalarType> {
    match value {
        "string" => Ok(ScalarType::String),
        "bool" => Ok(ScalarType::Bool),
        "number" => Ok(ScalarType::Number),
        "date" => Ok(ScalarType::Date),
        "timestamp" => Ok(ScalarType::Timestamp),
        _ => Err(unsupported_sort()),
    }
}

const MAX_VIEW_COLUMNS: usize = 256;

fn parse_columns(
    value: Option<&YamlValue>,
    schema: Option<&FieldSchema>,
) -> DomainResult<Vec<GroupKey>> {
    let options = match value {
        None | Some(YamlValue::Null) => return Ok(Vec::new()),
        Some(YamlValue::Mapping(options)) => options,
        Some(_) => return Err(invalid_view()),
    };
    parse_column_values(options.get("columns"), schema)
}

fn parse_column_values(
    value: Option<&YamlValue>,
    schema: Option<&FieldSchema>,
) -> DomainResult<Vec<GroupKey>> {
    let columns = match value {
        None | Some(YamlValue::Null) => return Ok(Vec::new()),
        Some(YamlValue::Sequence(columns)) => columns,
        Some(_) => return Err(invalid_view()),
    };
    if columns.len() > MAX_VIEW_COLUMNS {
        return Err(DomainError::validation(ValidationReason::InvalidLimit));
    }
    let kind = schema.and_then(|schema| match schema.kind {
        FieldType::Scalar(kind) => Some(kind),
        _ => None,
    });
    let mut result = Vec::with_capacity(columns.len());
    let mut seen = BTreeSet::new();
    for column in columns {
        let group = match column {
            YamlValue::Mapping(fields) => {
                let value = fields.get("value").ok_or_else(invalid_view)?;
                GroupKey::Value(scalar(value, kind, true).map_err(|_| invalid_view())?)
            }
            value => GroupKey::Value(scalar(value, kind, true).map_err(|_| invalid_view())?),
        };
        let group = match group {
            GroupKey::Value(ScalarValue::Number(number)) => {
                GroupKey::Value(ScalarValue::Number(number.canonicalize()))
            }
            other => other,
        };
        let encoded = serde_json::to_vec(&group).map_err(|_| invalid_view())?;
        if seen.insert(encoded) {
            result.push(group);
        }
    }
    Ok(result)
}

fn parse_predicate(
    value: &YamlValue,
    schema: &BTreeMap<String, FieldSchema>,
    depth: usize,
    nodes: &mut usize,
) -> DomainResult<Predicate> {
    *nodes += 1;
    if depth > 32 || *nodes > 1024 {
        return Err(invalid_query());
    }
    let fields = mapping(value).map_err(|_| invalid_query())?;
    let Some((operator, argument)) = fields.first_key_value().filter(|_| fields.len() == 1) else {
        return Err(invalid_query());
    };
    match operator.as_str() {
        "all" | "any" => {
            let items = sequence(argument)
                .map_err(|_| invalid_query())?
                .iter()
                .map(|item| parse_predicate(item, schema, depth + 1, nodes))
                .collect::<DomainResult<_>>()?;
            if operator == "all" {
                Ok(Predicate::All(items))
            } else {
                Ok(Predicate::Any(items))
            }
        }
        "not" => Ok(Predicate::Not(Box::new(parse_predicate(
            argument,
            schema,
            depth + 1,
            nodes,
        )?))),
        "exists" | "is_bad" | "is_absent" => {
            let key = valid_field_name(argument)?;
            Ok(match operator.as_str() {
                "exists" => Predicate::Exists { key },
                "is_bad" => Predicate::IsBad { key },
                _ => Predicate::IsAbsent { key },
            })
        }
        _ => parse_comparison(operator, argument, schema),
    }
}

fn valid_field_name(value: &YamlValue) -> DomainResult<String> {
    let key = string(value).map_err(|_| invalid_query())?;
    if key.is_empty() || key == "__proto__" {
        return Err(invalid_query());
    }
    Ok(key.to_owned())
}

fn parse_comparison(
    operator: &str,
    argument: &YamlValue,
    schema: &BTreeMap<String, FieldSchema>,
) -> DomainResult<Predicate> {
    let fields = mapping(argument).map_err(|_| invalid_query())?;
    let key = valid_field_name(fields.get("key").ok_or_else(invalid_query)?)?;
    match operator {
        "eq" | "contains" => {
            if fields.len() != 2 {
                return Err(invalid_query());
            }
            let kind = schema.get(&key).and_then(|field| match field.kind {
                FieldType::Scalar(kind) | FieldType::List(kind) => Some(kind),
                FieldType::Map => None,
            });
            let value = scalar(
                fields.get("value").ok_or_else(invalid_query)?,
                kind,
                operator == "eq",
            )?;
            if operator == "eq" {
                Ok(Predicate::Eq { key, value })
            } else {
                Ok(Predicate::Contains { key, value })
            }
        }
        "number_range" => Ok(Predicate::NumberRange {
            key,
            range: parse_range(fields, number)?,
        }),
        "date_range" => Ok(Predicate::DateRange {
            key,
            range: parse_range(fields, |value| {
                Date::parse(string(value).map_err(|_| invalid_query())?)
            })?,
        }),
        "timestamp_range" => Ok(Predicate::TimestampRange {
            key,
            range: parse_range(fields, |value| {
                Timestamp::parse(string(value).map_err(|_| invalid_query())?)
            })?,
        }),
        _ => Err(invalid_query()),
    }
}

fn parse_range<T>(
    fields: &Fields,
    value: impl Fn(&YamlValue) -> DomainResult<T>,
) -> DomainResult<ValueRange<T>> {
    if fields
        .keys()
        .any(|key| !matches!(key.as_str(), "key" | "lower" | "upper"))
    {
        return Err(invalid_query());
    }
    let bound = |encoded: &YamlValue| {
        let bound = mapping(encoded).map_err(|_| invalid_query())?;
        if bound
            .keys()
            .any(|key| !matches!(key.as_str(), "value" | "inclusive"))
        {
            return Err(invalid_query());
        }
        Ok::<_, DomainError>(Bound {
            value: value(bound.get("value").ok_or_else(invalid_query)?)?,
            inclusive: bound
                .get("inclusive")
                .map(|raw| boolean(raw).map_err(|_| invalid_query()))
                .transpose()?
                .unwrap_or(true),
        })
    };
    Ok(ValueRange {
        lower: fields.get("lower").map(bound).transpose()?,
        upper: fields.get("upper").map(bound).transpose()?,
    })
}

fn number(value: &YamlValue) -> DomainResult<ExactNumber> {
    if let YamlValue::Number(value) = value {
        Ok(value.clone())
    } else {
        Err(invalid_query())
    }
}

fn scalar(
    value: &YamlValue,
    kind: Option<ScalarType>,
    infer_date: bool,
) -> DomainResult<ScalarValue> {
    match (value, kind) {
        (YamlValue::Null, _) => Ok(ScalarValue::Null),
        (YamlValue::String(value), Some(ScalarType::Date)) => {
            Date::parse(value).map(ScalarValue::Date)
        }
        (YamlValue::String(value), Some(ScalarType::Timestamp)) => {
            Timestamp::parse(value).map(ScalarValue::Timestamp)
        }
        (YamlValue::String(value), None) if infer_date => {
            if let Ok(timestamp) = Timestamp::parse(value) {
                Ok(ScalarValue::Timestamp(timestamp))
            } else if let Ok(date) = Date::parse(value) {
                Ok(ScalarValue::Date(date))
            } else {
                Ok(ScalarValue::String(value.clone()))
            }
        }
        (YamlValue::String(value), None | Some(ScalarType::String)) => {
            Ok(ScalarValue::String(value.clone()))
        }
        (YamlValue::Bool(value), None | Some(ScalarType::Bool)) => Ok(ScalarValue::Bool(*value)),
        (YamlValue::Number(value), None | Some(ScalarType::Number)) => {
            Ok(ScalarValue::Number(value.clone()))
        }
        _ => Err(invalid_query()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::yaml;

    #[test]
    fn board_options_columns_rejects_non_sequence_values() {
        let schema = BTreeMap::new();
        let id = ViewKey::from_bytes([1; 16]);
        let bad_str = yaml::parse(&format!(
            "id: {}\ntype: board\ngroup_by: status\noptions:\n  columns: todo\n",
            id.as_str()
        ))
        .unwrap();
        assert_eq!(
            validate_view_config(&bad_str, &id, &schema),
            Err(DomainError::validation(ValidationReason::InvalidView))
        );
        let bad_map = yaml::parse(&format!(
            "id: {}\ntype: board\ngroup_by: status\noptions:\n  columns:\n    value: todo\n",
            id.as_str()
        ))
        .unwrap();
        assert_eq!(
            validate_view_config(&bad_map, &id, &schema),
            Err(DomainError::validation(ValidationReason::InvalidView))
        );
        let null_clear = yaml::parse(&format!(
            "id: {}\ntype: board\ngroup_by: status\noptions:\n  columns: null\n",
            id.as_str()
        ))
        .unwrap();
        assert!(validate_view_config(&null_clear, &id, &schema).is_ok());
    }

    #[test]
    fn updated_at_sort_rejects_invalid_type_or_nullable() {
        let schema = BTreeMap::new();
        let id = ViewKey::from_bytes([2; 16]);
        let bad_type = yaml::parse(&format!(
            "id: {}\ntype: list\nsort:\n  - field: updated_at\n    type: bogus\n",
            id.as_str()
        ))
        .unwrap();
        assert_eq!(
            validate_view_config(&bad_type, &id, &schema),
            Err(DomainError::validation(
                ValidationReason::UnsupportedSortType
            ))
        );
        let bad_nullable = yaml::parse(&format!(
            "id: {}\ntype: list\nsort:\n  - field: updated_at\n    nullable: true\n",
            id.as_str()
        ))
        .unwrap();
        assert_eq!(
            validate_view_config(&bad_nullable, &id, &schema),
            Err(DomainError::validation(
                ValidationReason::UnsupportedSortType
            ))
        );
        let ok_explicit = yaml::parse(&format!(
            "id: {}\ntype: list\nsort:\n  - field: updated_at\n    type: timestamp\n    nullable: false\n",
            id.as_str()
        ))
        .unwrap();
        assert!(validate_view_config(&ok_explicit, &id, &schema).is_ok());
    }
}
