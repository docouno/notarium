use std::collections::BTreeMap;

use notarium_core::{
    DomainError,
    classes::DocClass,
    error::{PortError, ValidationReason},
    ids::{NoteId, RevisionId, ViewKey},
    patch::{CarrierEditOrigin, CarrierPatchPlan},
    ports::{EditNote, Mutation, SpaceContext, ViewRef},
    query::FieldSchema,
    span::ByteSpan,
    value::{ExactNumber, YamlValue},
};
use notarium_syntax::{
    carrier::Carrier,
    frontmatter::{self, FieldEdit},
    live,
    markdown::{self, SectionSelector},
    nota::{self, ViewBlockPatch},
    patch,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::{
    NoteRoute, ToolCallContext, corpus, decode, invalid, preconditions, receipt_result,
    route_for_edit, route_snapshot, separator_after,
};

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(in crate::mcp) struct EditInput {
    #[serde(rename = "ref")]
    pub(super) note: NoteId,
    operation: Option<EditOperation>,
    content: Option<String>,
    section: Option<String>,
    find: Option<String>,
    #[serde(default)]
    fields: BTreeMap<String, FrontmatterValue>,
    view: Option<ViewInput>,
    pub(super) version_token: Option<RevisionId>,
}

impl EditInput {
    pub(super) fn edits_view(&self) -> bool {
        self.view.is_some()
    }

    pub(super) fn edited_view_key(&self) -> Result<Option<ViewKey>, PortError> {
        self.view
            .as_ref()
            .map(|view| Ok(view.reference(&self.note)?.key))
            .transpose()
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
enum EditOperation {
    Append,
    Prepend,
    Replace,
    ReplaceSection,
    FindReplace,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(untagged)]
enum FrontmatterValue {
    Text(String),
    Texts(Vec<String>),
    Null,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct ViewInput {
    view_ref: String,
    source: Option<FieldChanges>,
    common: Option<FieldChanges>,
    options: Option<FieldChanges>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
struct FieldChanges {
    #[serde(default)]
    set: BTreeMap<String, Value>,
    #[serde(default)]
    remove: Vec<String>,
}

impl FieldChanges {
    fn edits(&self) -> Result<Vec<FieldEdit>, PortError> {
        for key in self.set.keys().chain(&self.remove) {
            corpus::validate_field_key(key)?;
        }
        let mut edits = self
            .set
            .iter()
            .map(|(key, value)| {
                Ok(FieldEdit::Set {
                    key: key.clone(),
                    value: view_value(value)?,
                })
            })
            .collect::<Result<Vec<_>, PortError>>()?;
        edits.extend(
            self.remove
                .iter()
                .map(|key| FieldEdit::Unset { key: key.clone() }),
        );
        Ok(edits)
    }
}

const MAX_VIEW_VALUE_DEPTH: usize = 8;

fn view_value(value: &Value) -> Result<YamlValue, PortError> {
    view_value_at(value, 0)
}

fn view_value_at(value: &Value, depth: usize) -> Result<YamlValue, PortError> {
    if depth > MAX_VIEW_VALUE_DEPTH {
        return Err(invalid(ValidationReason::InvalidQuery));
    }
    Ok(match value {
        Value::Null => YamlValue::Null,
        Value::String(text) => {
            notarium_syntax::unicode::validate_content(text)?;
            YamlValue::String(text.clone())
        }
        Value::Bool(value) => YamlValue::Bool(*value),
        Value::Number(number) => YamlValue::Number(ExactNumber::new(number.clone())),
        Value::Array(items) => YamlValue::Sequence(
            items
                .iter()
                .map(|item| view_value_at(item, depth + 1))
                .collect::<Result<Vec<_>, _>>()?,
        ),
        Value::Object(fields) => {
            let mapped = fields
                .iter()
                .map(|(key, value)| {
                    corpus::validate_field_key(key)?;
                    Ok((key.clone(), view_value_at(value, depth + 1)?))
                })
                .collect::<Result<BTreeMap<_, _>, PortError>>()?;
            YamlValue::Mapping(mapped)
        }
    })
}

impl ViewInput {
    fn reference(&self, note: &NoteId) -> Result<ViewRef, PortError> {
        let (owner, key) = self
            .view_ref
            .split_once(':')
            .ok_or_else(|| invalid(ValidationReason::InvalidView))?;
        if NoteId::parse(owner)? != *note {
            return Err(invalid(ValidationReason::SourceMismatch));
        }
        Ok(ViewRef {
            note: note.clone(),
            key: ViewKey::parse(key)?,
        })
    }

    fn patch(&self) -> Result<ViewBlockPatch, PortError> {
        let edits = |group: &Option<FieldChanges>| {
            group
                .as_ref()
                .map_or_else(|| Ok(Vec::new()), FieldChanges::edits)
        };
        Ok(ViewBlockPatch {
            source: edits(&self.source)?,
            common: edits(&self.common)?,
            options: edits(&self.options)?,
        })
    }
}

impl EditInput {
    pub(super) fn validate(&self) -> Result<(), PortError> {
        let body = self.operation.is_some();
        if body != self.content.is_some()
            || self.view.is_some() && (body || !self.fields.is_empty())
            || self.view.is_none() && !body && self.fields.is_empty()
            || matches!(self.operation, Some(EditOperation::ReplaceSection))
                != self.section.is_some()
            || matches!(self.operation, Some(EditOperation::FindReplace)) != self.find.is_some()
            || self
                .section
                .as_deref()
                .is_some_and(|section| section.trim().is_empty())
            || self.find.as_deref().is_some_and(str::is_empty)
        {
            return Err(invalid(ValidationReason::InvalidQuery));
        }
        if let Some(content) = &self.content {
            notarium_syntax::unicode::validate_content(content)?;
        }
        if let Some(section) = &self.section {
            notarium_syntax::unicode::validate_content(section)?;
        }
        if let Some(find) = &self.find {
            notarium_syntax::unicode::validate_content(find)?;
        }
        for (key, value) in &self.fields {
            corpus::validate_field_key(key)?;
            match value {
                FrontmatterValue::Null => {}
                FrontmatterValue::Text(text) => {
                    notarium_syntax::unicode::validate_content(text)?;
                }
                FrontmatterValue::Texts(texts) => {
                    for text in texts {
                        notarium_syntax::unicode::validate_content(text)?;
                    }
                }
            }
        }
        if let Some(view) = &self.view {
            view.reference(&self.note)?;
            view.patch()?.validate()?;
        }
        Ok(())
    }

    fn field_edits(&self) -> Vec<FieldEdit> {
        self.fields
            .iter()
            .map(|(key, value)| match value {
                FrontmatterValue::Null => FieldEdit::Unset { key: key.clone() },
                FrontmatterValue::Text(text) => FieldEdit::Set {
                    key: key.clone(),
                    value: YamlValue::String(text.clone()),
                },
                FrontmatterValue::Texts(texts) => FieldEdit::Set {
                    key: key.clone(),
                    value: YamlValue::Sequence(
                        texts.iter().cloned().map(YamlValue::String).collect(),
                    ),
                },
            })
            .collect()
    }

    pub(super) fn plan(
        &self,
        original: &str,
        class: DocClass,
        route: &NoteRoute,
        schema: &BTreeMap<String, FieldSchema>,
    ) -> Result<CarrierPatchPlan, PortError> {
        if route.note != self.note
            || self
                .version_token
                .as_ref()
                .is_some_and(|revision| revision != &route.revision)
        {
            return Err(invalid(ValidationReason::SourceMismatch));
        }
        if let Some(view) = &self.view {
            return Ok(nota::patch_view_block(
                original,
                class,
                &view.reference(&self.note)?,
                &view.patch()?,
                schema,
            )?);
        }
        let carrier = Carrier::scan(original)?;
        let mut edits = Vec::new();
        if !self.fields.is_empty() {
            let fields = frontmatter::patch_frontmatter(original, class, &self.field_edits())?;
            edits.extend(
                fields
                    .edits
                    .into_iter()
                    .map(|edit| (edit.origin, edit.bytes.0, edit.replacement)),
            );
        }
        if let (Some(operation), Some(content)) = (self.operation, &self.content) {
            edits.extend(body_edits(
                original,
                &carrier,
                operation,
                content,
                self.section.as_deref(),
                self.find.as_deref(),
            )?);
        }
        let plan = patch::plan(original, carrier.body, edits)?;
        let changed = patch::apply(original, &plan)?;
        let after = Carrier::scan(&changed)?;
        // A body edit can introduce a header. Check just the prefixes since the
        // original document and replacement text have already been validated.
        let old_header = &original[..carrier.body.start()];
        let new_header = &changed[..after.body.start()];
        let header = frontmatter::analyze_edit(old_header, new_header, class, false)?;
        frontmatter::validate_field_budget(header.fields.as_ref())?;
        // A leading LF can change a closing CR into CRLF. Unless the
        // room projects that separator itself, it needs a writable base
        // and a writable result even when the YAML fields are unchanged.
        if old_header != new_header
            && !live::is_room_separator_extension(original, &changed, &carrier, &after)
        {
            frontmatter::patch_frontmatter(old_header, class, &[])?;
            frontmatter::patch_frontmatter(new_header, class, &[])?;
        }
        let original_fences = nota_fences(original, markdown::analyze(original, carrier.body)?)?;
        let updated = markdown::analyze(&changed, after.body)?;
        markdown::note_title(header.fields.as_ref(), &updated.headings)?;
        if original_fences != nota_fences(&changed, updated)? {
            return Err(invalid(ValidationReason::InvalidView));
        }
        // The room applies header and body splices separately. A leading BOM,
        // new frontmatter or LF after a closing CR can move bytes out of the
        // body. Keep precise edits unless the parsed boundary actually moved.
        let planned_header_len = plan
            .edits
            .iter()
            .filter(|edit| edit.origin == CarrierEditOrigin::Header)
            .fold(old_header.len(), |len, edit| {
                len - edit.bytes.0.len() + edit.replacement.len()
            });
        if planned_header_len != new_header.len() {
            return Ok(patch::plan(
                original,
                carrier.body,
                vec![
                    patch::minimal_edit(
                        original,
                        CarrierEditOrigin::Header,
                        ByteSpan::new(0, old_header.len())?,
                        new_header,
                    )?,
                    patch::minimal_edit(
                        original,
                        CarrierEditOrigin::Body,
                        carrier.body,
                        after.body.slice(&changed)?,
                    )?,
                ],
            )?);
        }
        Ok(plan)
    }
}

type Splice = (CarrierEditOrigin, ByteSpan, String);

fn body_edits(
    source: &str,
    carrier: &Carrier,
    operation: EditOperation,
    text: &str,
    section: Option<&str>,
    find: Option<&str>,
) -> Result<Vec<Splice>, PortError> {
    let body = carrier.body.slice(source)?;
    let (span, replacement) = match operation {
        EditOperation::Append if !text.is_empty() => (
            ByteSpan::new(carrier.body.end(), carrier.body.end())?,
            format!("{}{text}", separator_after(body, carrier.eol)),
        ),
        EditOperation::Prepend if !text.is_empty() => (
            ByteSpan::new(carrier.body.start(), carrier.body.start())?,
            if body.is_empty() {
                text.to_owned()
            } else {
                format!("{text}{}", separator_after(text, carrier.eol))
            },
        ),
        EditOperation::Append | EditOperation::Prepend => return Ok(Vec::new()),
        EditOperation::Replace => (carrier.body, text.to_owned()),
        EditOperation::ReplaceSection => {
            let title = section
                .filter(|section| !section.trim().is_empty())
                .ok_or_else(|| invalid(ValidationReason::InvalidQuery))?;
            let plan = markdown::replace_section(
                source,
                &SectionSelector {
                    title: title.to_owned(),
                    occurrence: None,
                },
                text,
            )?;
            return Ok(plan
                .edits
                .into_iter()
                .map(|edit| (edit.origin, edit.bytes.0, edit.replacement))
                .collect());
        }
        EditOperation::FindReplace => {
            let find = find
                .filter(|find| !find.is_empty())
                .ok_or_else(|| invalid(ValidationReason::InvalidQuery))?;
            let first = body.find(find).ok_or(DomainError::ResourceNotFound)?;
            let next_at = first + find.chars().next().expect("nonempty search").len_utf8();
            if body[next_at..].contains(find) {
                return Err(invalid(ValidationReason::InvalidQuery));
            }
            let start = carrier.body.start() + first;
            (ByteSpan::new(start, start + find.len())?, text.to_owned())
        }
    };
    let mut edits = Vec::new();
    if span.start() == carrier.body.start()
        && carrier.header.is_some()
        && !source[..span.start()].ends_with(['\n', '\r'])
        && !replacement.is_empty()
    {
        edits.push((
            CarrierEditOrigin::Header,
            ByteSpan::new(span.start(), span.start())?,
            carrier.eol.to_owned(),
        ));
    }
    edits.push((CarrierEditOrigin::Body, span, replacement));
    Ok(edits)
}

// The span starts at the opening marker. Changing indentation before it can
// change the logical YAML even when the bytes inside the span stay identical.
fn nota_fences(
    source: &str,
    markdown: markdown::MarkdownAnalysis,
) -> Result<Vec<(&str, String, bool)>, PortError> {
    markdown
        .fences
        .into_iter()
        .filter(|fence| fence.info == "nota")
        .map(|fence| Ok((fence.span.slice(source)?, fence.text, fence.closed)))
        .collect()
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct JournaledViewSchema {
    #[serde(deserialize_with = "notarium_core::ports::control::deserialize_required_option")]
    revision: Option<RevisionId>,
}

enum SchemaJournalError {
    Engine(PortError),
    Apply(PortError),
}

impl SchemaJournalError {
    fn into_port(self) -> PortError {
        match self {
            Self::Engine(error) | Self::Apply(error) => error,
        }
    }
}

/// Plan a view edit while journaling only the Space schema revision ID in
/// content-free `control.mcp_dedup` so retries survive schema drift, project
/// trash, and large view payloads without storing user-authored content in
/// control storage.
#[allow(clippy::too_many_arguments)]
async fn plan_view_edit_for_direct_edit(
    call: &ToolCallContext<'_>,
    scope: &SpaceContext,
    input: &EditInput,
    original: &str,
    class: DocClass,
    route: &NoteRoute,
    trashed_replay: bool,
    required_project: crate::mcp::RequiredProjectScope<'_>,
    fresh_schema: Option<(Option<RevisionId>, CarrierPatchPlan)>,
    pre_commit: &notarium_core::ports::BranchEgressScope,
) -> Result<(CarrierPatchPlan, Option<RevisionId>), PortError> {
    match with_journaled_view_schema(
        call,
        scope,
        "edit-note-view-schema",
        None,
        fresh_schema,
        |fields| input.plan(original, class, route, fields),
    )
    .await
    {
        Ok(planned) => Ok(planned),
        Err(SchemaJournalError::Engine(error)) => Err(call
            .settle_pre_commit_error_delta(
                pre_commit.clone(),
                Some((scope.scope(), Some(route.class), Some(required_project))),
                error,
            )
            .await),
        Err(SchemaJournalError::Apply(error)) => {
            // Re-check live note read confinement and witness freshness after
            // any async schema lookup so a content-match or view validation
            // error keeps its witness only while consent and placement remain
            // live; a trashed replay with no view-schema journal could not have
            // committed and collapses with rollback.
            if call.is_in_app() && trashed_replay {
                if !call.has_real_commit() {
                    call.rollback_egress(pre_commit.clone());
                }
                return Err(DomainError::ResourceNotFound.into());
            }
            Err(call
                .settle_pre_commit_error_delta(
                    pre_commit.clone(),
                    Some((scope.scope(), Some(route.class), Some(required_project))),
                    error,
                )
                .await)
        }
    }
}

/// Revalidate a confirmed view edit against the live Space schema on initial
/// confirmation and journal only the schema revision ID so idempotent retries
/// survive subsequent schema drift or project trash.
pub(super) async fn validate_confirmed_view_with_schema_journal(
    call: &ToolCallContext<'_>,
    scope: &SpaceContext,
    journal_label: &str,
    changed: &str,
    view_key: &ViewKey,
) -> Result<Option<RevisionId>, PortError> {
    let changed_body = Carrier::scan(changed)?.body;
    let changed_md = markdown::analyze(changed, changed_body)?;
    let ((), schema_revision) = with_journaled_view_schema(
        call,
        scope,
        journal_label,
        Some("notarium.mcp.confirmed-edit-note.v1"),
        None,
        |fields| {
            nota::validate_proposed_view(&changed_md, view_key, fields)?;
            Ok(())
        },
    )
    .await
    .map_err(SchemaJournalError::into_port)?;
    Ok(schema_revision)
}

async fn with_journaled_view_schema<T>(
    call: &ToolCallContext<'_>,
    scope: &SpaceContext,
    journal_label: &str,
    replay_operational_label: Option<&'static str>,
    fresh_precomputed: Option<(Option<RevisionId>, T)>,
    apply: impl Fn(&BTreeMap<String, FieldSchema>) -> Result<T, PortError>,
) -> Result<(T, Option<RevisionId>), SchemaJournalError> {
    let apply = &apply;
    let apply_saved = |saved: JournaledViewSchema| async move {
        let fields = match saved.revision.clone() {
            Some(rev) => {
                let loaded = call
                    .registry
                    .engine
                    .space_schema_snapshot(
                        call.refresh_space(scope)
                            .map_err(SchemaJournalError::Engine)?,
                        Some(rev),
                    )
                    .await;
                let snapshot = match (loaded, replay_operational_label) {
                    (Ok(snapshot), _) => snapshot,
                    (Err(error), Some(label)) => {
                        return Err(SchemaJournalError::Engine(
                            super::finish_commit_receipt_error(label, true, error),
                        ));
                    }
                    (Err(error), None) => return Err(SchemaJournalError::Engine(error)),
                };
                snapshot.fields
            }
            None => BTreeMap::new(),
        };
        Ok((
            apply(&fields).map_err(SchemaJournalError::Apply)?,
            saved.revision,
        ))
    };
    if let Some(saved) = call
        .lookup_journal_with_key::<JournaledViewSchema>(
            journal_label,
            &call.request_key,
            call.request_hash,
        )
        .await
        .map_err(SchemaJournalError::Engine)?
    {
        call.mark_replayed();
        return apply_saved(saved).await;
    }
    let (fresh_revision, outcome) = if let Some((rev, precomputed)) = fresh_precomputed {
        (rev, precomputed)
    } else {
        let fresh_attempt = async {
            let snapshot = call
                .registry
                .engine
                .space_schema_snapshot(
                    call.refresh_space(scope)
                        .map_err(SchemaJournalError::Engine)?,
                    None,
                )
                .await
                .map_err(SchemaJournalError::Engine)?;
            let outcome = apply(&snapshot.fields).map_err(SchemaJournalError::Apply)?;
            Ok::<_, SchemaJournalError>((snapshot.revision, outcome))
        }
        .await;
        match fresh_attempt {
            Ok(pair) => pair,
            Err(error)
                if matches!(
                    &error,
                    SchemaJournalError::Engine(PortError::Domain(
                        DomainError::ResourceNotFound
                            | DomainError::RevisionConflict { .. }
                            | DomainError::PathConflict { .. }
                            | DomainError::ValidationFailed { .. }
                    )) | SchemaJournalError::Apply(PortError::Domain(
                        DomainError::ResourceNotFound
                            | DomainError::RevisionConflict { .. }
                            | DomainError::PathConflict { .. }
                            | DomainError::ValidationFailed { .. }
                    ))
                ) =>
            {
                if let Some(saved) = call
                    .lookup_journal_with_key::<JournaledViewSchema>(
                        journal_label,
                        &call.request_key,
                        call.request_hash,
                    )
                    .await
                    .map_err(SchemaJournalError::Engine)?
                {
                    call.mark_replayed();
                    return apply_saved(saved).await;
                }
                return Err(error);
            }
            Err(error) => return Err(error),
        }
    };
    let (recorded, replayed) = call
        .record_journal_with_key(
            journal_label,
            &call.request_key,
            call.request_hash,
            &JournaledViewSchema {
                revision: fresh_revision.clone(),
            },
        )
        .await
        .map_err(SchemaJournalError::Engine)?;
    if replayed {
        call.mark_replayed();
    }
    if recorded.revision != fresh_revision {
        return apply_saved(recorded).await;
    }
    Ok((outcome, fresh_revision))
}

pub(super) enum EditReplaySchema {
    Ready(Option<Option<RevisionId>>),
    MissingJournal,
}

pub(super) async fn lookup_edit_schema_revision(
    call: &ToolCallContext<'_>,
    schema_label: Option<&str>,
) -> Result<EditReplaySchema, PortError> {
    let Some(label) = schema_label else {
        return Ok(EditReplaySchema::Ready(None));
    };
    let Some(saved) = call.lookup_journal::<JournaledViewSchema>(label).await? else {
        return Ok(EditReplaySchema::MissingJournal);
    };
    Ok(EditReplaySchema::Ready(Some(saved.revision)))
}

pub(super) async fn replay_edit(
    call: &ToolCallContext<'_>,
    writer: SpaceContext,
    route: &NoteRoute,
    identity: notarium_core::receipt::CommandIdentity,
    plan_digest: notarium_core::ids::ContentDigest,
    schema_revision: Option<Option<RevisionId>>,
) -> Result<Option<notarium_core::ports::Committed<notarium_core::ports::NoteRevision>>, PortError>
{
    let mut pre = preconditions(route);
    pre.schema_revision = schema_revision;
    call.registry
        .engine
        .replay_note_write(
            writer,
            Mutation {
                identity,
                preconditions: pre,
                input: notarium_core::ports::NoteWriteProof::Edit {
                    note: route.note.clone(),
                    plan_digest,
                },
            },
        )
        .await
}

pub(super) async fn edit_note(
    call: &mut ToolCallContext<'_>,
    arguments: Value,
) -> Result<Value, PortError> {
    let pre_commit = call.egress_checkpoint();
    let input: EditInput = decode(arguments)?;
    input.validate()?;
    let super::RoutedEdit {
        route,
        digest,
        trashed_replay,
        fresh_data: fresh_edit,
        space_metadata_probed,
        project_drift_witnessed,
    } = route_for_edit(call, &input).await?;
    let required_project = if space_metadata_probed || project_drift_witnessed {
        crate::mcp::RequiredProjectScope::SpaceWide
    } else {
        crate::mcp::RequiredProjectScope::from_option(route.project.as_ref())
    };
    let replay_schema = if fresh_edit.is_none() {
        match lookup_edit_schema_revision(
            call,
            input.edits_view().then_some("edit-note-view-schema"),
        )
        .await
        {
            Ok(schema) => Some(schema),
            Err(err) => {
                return Err(call
                    .settle_pre_commit_error_delta(
                        pre_commit,
                        Some((&route.scope, Some(route.class), Some(required_project))),
                        err,
                    )
                    .await);
            }
        }
    } else {
        None
    };
    if let Some(EditReplaySchema::Ready(schema_revision)) = replay_schema {
        let scope = match call.confined_space(route.scope.clone()).await {
            Ok(scope) => scope,
            Err(err) => {
                return Err(call
                    .settle_pre_commit_error_delta(
                        pre_commit,
                        Some((&route.scope, Some(route.class), Some(required_project))),
                        err,
                    )
                    .await);
            }
        };
        let writer = call
            .settled_corpus_writer(
                scope.clone(),
                pre_commit.clone(),
                Some(route.class),
                Some(required_project),
            )
            .await?;
        let post_scope = call.post_write_scope(&writer)?;
        let had_body_read =
            call.is_in_app() && !call.egress_delta_since(&pre_commit).notes.is_empty();
        let replayed = match replay_edit(
            call,
            writer,
            &route,
            call.command_identity(&route.scope, "edit_note", 0),
            digest,
            schema_revision,
        )
        .await
        {
            Ok(replayed) => replayed,
            Err(error) => {
                return Err(settle_edit_commit_error(
                    call,
                    &post_scope,
                    &route,
                    pre_commit,
                    space_metadata_probed,
                    project_drift_witnessed,
                    had_body_read,
                    error,
                )
                .await);
            }
        };
        if let Some(committed) = replayed {
            call.mark_write_outcome(committed.replayed);
            call.rollback_egress(pre_commit.clone());
            return receipt_result(
                call,
                post_scope,
                &route,
                committed,
                "edited",
                space_metadata_probed,
                project_drift_witnessed,
                &pre_commit,
            )
            .await
            .inspect_err(|_| {
                if !call.has_real_commit() {
                    call.rollback_egress(pre_commit);
                }
            });
        }
    }
    let (scope, plan, expected_schema_revision) = if !trashed_replay && let Some(fresh) = fresh_edit
    {
        let scope = call.refresh_space(&fresh.scope)?;
        if input.edits_view() {
            let (plan, schema_rev) = plan_view_edit_for_direct_edit(
                call,
                &scope,
                &input,
                &fresh.source,
                fresh.observed.document.class(),
                &route,
                false,
                required_project,
                Some((fresh.schema_revision, fresh.plan)),
                &pre_commit,
            )
            .await?;
            (scope, plan, Some(schema_rev))
        } else {
            (scope, fresh.plan, None)
        }
    } else {
        let (scope, observed) = match route_snapshot(call, &route).await {
            Ok(ok) => ok,
            Err(err) => {
                return Err(call
                    .settle_pre_commit_error_delta(
                        pre_commit,
                        Some((&route.scope, Some(route.class), Some(required_project))),
                        err,
                    )
                    .await);
            }
        };
        let scope = if call.is_in_app() {
            match call.confine_post_write_scope(scope).await {
                Ok(scope) => scope,
                Err(err) => {
                    return Err(call
                        .settle_pre_commit_error_delta(
                            pre_commit,
                            Some((&route.scope, Some(route.class), Some(required_project))),
                            err,
                        )
                        .await);
                }
            }
        } else {
            scope
        };
        let metadata = observed.document.metadata();
        let source = if trashed_replay {
            if let Err(err) = corpus::admit_note_metadata_write(call, &scope, &metadata).await {
                return Err(call
                    .settle_pre_commit_error_delta(
                        pre_commit,
                        Some((&route.scope, Some(route.class), Some(required_project))),
                        err,
                    )
                    .await);
            }
            observed.document.explicit_read(scope.auth())?.to_owned()
        } else {
            let strip_set: std::collections::BTreeSet<NoteId> =
                [route.note.clone()].into_iter().collect();
            call.strip_egress_notes_since(&pre_commit, &strip_set);
            match corpus::note_document(call, &scope, &observed.document).await {
                Ok(source) => source,
                Err(err) => {
                    return Err(call
                        .settle_pre_commit_error_delta(
                            pre_commit,
                            Some((&route.scope, Some(route.class), Some(required_project))),
                            err,
                        )
                        .await);
                }
            }
        };
        let (plan, expected_schema_revision) = if input.edits_view() {
            let (plan, schema_rev) = plan_view_edit_for_direct_edit(
                call,
                &scope,
                &input,
                &source,
                observed.document.class(),
                &route,
                trashed_replay,
                required_project,
                None,
                &pre_commit,
            )
            .await?;
            (plan, Some(schema_rev))
        } else {
            (
                input.plan(&source, observed.document.class(), &route, &BTreeMap::new())?,
                None,
            )
        };
        (scope, plan, expected_schema_revision)
    };
    if notarium_syntax::patch::plan_digest(&plan) != digest {
        return Err(call
            .settle_pre_commit_error_delta(
                pre_commit,
                Some((&route.scope, Some(route.class), Some(required_project))),
                invalid(ValidationReason::InvalidState),
            )
            .await);
    }
    let mut pre = preconditions(&route);
    pre.schema_revision = expected_schema_revision;
    let writer = call
        .settled_corpus_writer(
            scope.clone(),
            pre_commit.clone(),
            Some(route.class),
            Some(required_project),
        )
        .await?;
    let post_scope = call.post_write_scope(&writer)?;
    let had_body_read = call.is_in_app() && !call.egress_delta_since(&pre_commit).notes.is_empty();
    let committed = match call
        .registry
        .engine
        .edit_note(
            writer,
            Mutation {
                identity: call.command_identity(&route.scope, "edit_note", 0),
                preconditions: pre,
                input: EditNote {
                    note: route.note.clone(),
                    plan,
                },
            },
        )
        .await
    {
        Ok(committed) => committed,
        Err(error) => {
            return Err(settle_edit_commit_error(
                call,
                &post_scope,
                &route,
                pre_commit,
                space_metadata_probed,
                project_drift_witnessed,
                had_body_read,
                error,
            )
            .await);
        }
    };
    call.mark_write_outcome(committed.replayed);
    call.rollback_egress(pre_commit.clone());
    receipt_result(
        call,
        post_scope,
        &route,
        committed,
        "edited",
        space_metadata_probed,
        project_drift_witnessed,
        &pre_commit,
    )
    .await
    .inspect_err(|_| {
        if !call.has_real_commit() {
            call.rollback_egress(pre_commit);
        }
    })
}

#[allow(clippy::too_many_arguments)]
async fn settle_edit_commit_error(
    call: &ToolCallContext<'_>,
    post_scope: &SpaceContext,
    route: &NoteRoute,
    pre_commit: notarium_core::ports::BranchEgressScope,
    space_metadata_probed: bool,
    project_drift_witnessed: bool,
    had_body_read: bool,
    error: PortError,
) -> PortError {
    call.rollback_egress(pre_commit.clone());
    if call.is_in_app() && corpus::provider_hidden(&error) {
        return call.collapse_hidden(error);
    }
    if !notarium_core::auth::PendingTaint::commits_on_error(&error) {
        return error;
    }
    if let Err(err) = super::witness_commit_note_error(
        call,
        post_scope,
        &route.note,
        route.class,
        route.project.as_ref(),
        &error,
        super::CommitErrorTarget::Note {
            space_metadata_probed,
            project_drift_witnessed,
        },
    )
    .await
    {
        if !call.has_real_commit() {
            call.rollback_egress(pre_commit);
        }
        return call.collapse_hidden(err);
    }
    if had_body_read {
        let delta = call.egress_delta_since(&pre_commit);
        if delta.notes.is_empty()
            && delta.folders.is_empty()
            && let Err(err) = Box::pin(preserve_edit_body_witness_on_error(
                call,
                post_scope,
                route,
                &pre_commit,
                space_metadata_probed,
                project_drift_witnessed,
            ))
            .await
        {
            if !call.has_real_commit() {
                call.rollback_egress(pre_commit);
            }
            return call.collapse_hidden(err);
        }
    }
    error
}

/// Re-witnesses the edited note when `edit_note` already read and branched on
/// plaintext body content before a `commits_on_error` write failure (such as
/// Space-level `SpaceReadOnly` or `IdempotencyKeyReused`) whose generic error
/// settlement did not emit a note or hidden-container witness.
async fn preserve_edit_body_witness_on_error(
    call: &ToolCallContext<'_>,
    post_scope: &SpaceContext,
    route: &NoteRoute,
    pre_commit: &notarium_core::ports::BranchEgressScope,
    space_metadata_probed: bool,
    project_drift_witnessed: bool,
) -> Result<(), PortError> {
    let scope_allowed = |confined: &SpaceContext| {
        super::route_allowed_in_scope(confined, route)
            && (!(space_metadata_probed || project_drift_witnessed)
                || confined
                    .auth()
                    .can_access_space_wide(&confined.scope().space_id))
    };
    let confined = call
        .confine_post_write_scope(post_scope.clone())
        .await
        .map_err(|err| call.collapse_hidden(err))?;
    if !scope_allowed(&confined) {
        return Err(DomainError::ResourceNotFound.into());
    }
    let observed = super::metadata_snapshot(
        call,
        &confined,
        &route.note,
        None,
        notarium_core::receipt::CausalBasis::Await(Default::default()),
    )
    .await
    .map_err(|err| call.collapse_hidden(err))?;
    let mut confined = call
        .confine_post_write_scope(confined)
        .await
        .map_err(|err| call.collapse_hidden(err))?;
    if !scope_allowed(&confined) {
        return Err(DomainError::ResourceNotFound.into());
    }
    if super::is_note_metadata_hidden(&observed.metadata, true) {
        return Err(DomainError::ResourceNotFound.into());
    }
    let live_project = match corpus::note_metadata(call, &confined, &observed.metadata).await {
        Ok(()) => observed
            .metadata
            .current_project()
            .map(|project| project.folder_id),
        Err(err)
            if corpus::hidden(&err)
                && (observed.metadata.lifecycle() == notarium_core::model::Lifecycle::Trashed
                    || observed.metadata.current_lifecycle()
                        == notarium_core::model::Lifecycle::Trashed) =>
        {
            super::preload_hidden_note_containers(
                call,
                &confined,
                std::slice::from_ref(&observed.metadata),
            )
            .await
            .map_err(|err| call.collapse_hidden(err))?;
            confined = call
                .reconfine_post_write_keeping_caches(confined)
                .await
                .map_err(|err| call.collapse_hidden(err))?;
            if !scope_allowed(&confined) {
                return Err(DomainError::ResourceNotFound.into());
            }
            let (live_project, next_scope) = super::witness_hidden_note_container(
                call,
                &confined,
                &observed.metadata,
                corpus::ReadOnlyReconfinement::Immediate,
            )
            .await
            .map_err(|err| call.collapse_hidden(err))?;
            confined = next_scope;
            if !scope_allowed(&confined) {
                return Err(DomainError::ResourceNotFound.into());
            }
            live_project
        }
        Err(err) => return Err(call.collapse_hidden(err)),
    };
    if project_drift_witnessed || live_project != route.project {
        corpus::witness_folder_project_change(call, &confined)
            .map_err(|err| call.collapse_hidden(err))?;
    }
    if !crate::mcp::egress_allowed_under_scope(&confined, &call.egress_delta_since(pre_commit)) {
        return Err(DomainError::ResourceNotFound.into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use notarium_core::{
        ids::{HistoryIncarnation, SpaceId},
        model::HistoryScope,
    };
    use serde_json::json;

    use super::*;

    fn note_route() -> NoteRoute {
        NoteRoute {
            scope: HistoryScope {
                space_id: SpaceId::from_bytes([1; 16]),
                incarnation: HistoryIncarnation::from_bytes([2; 16]),
            },
            note: NoteId::from_bytes([3; 16]),
            revision: RevisionId::from_bytes([4; 16]),
            class: DocClass::UserDoc,
            project: None,
        }
    }

    #[test]
    fn view_edits_require_a_structural_address_and_prose_keeps_the_fence() {
        let route = note_route();
        let key = ViewKey::from_bytes([5; 16]);
        let other = ViewKey::from_bytes([6; 16]);
        let original_fence = format!("```nota\nid: {other}\ntype: list\n```\n");
        let source = format!("Intro.\n\n```nota\nid: {key}\ntype: table\n```\n\n{original_fence}");
        let replace: EditInput = decode(json!({
            "ref": route.note, "operation": "findReplace",
            "find": "type: table", "content": "type: board",
        }))
        .unwrap();
        let schema = BTreeMap::new();
        assert!(matches!(
            replace.plan(&source, DocClass::UserDoc, &route, &schema),
            Err(PortError::Domain(DomainError::ValidationFailed { diagnostic }))
                if diagnostic.reason == ValidationReason::InvalidView
        ));
        let append: EditInput = decode(json!({
            "ref": route.note, "operation": "append", "content": "Another paragraph.",
        }))
        .unwrap();
        let appended = patch::apply(
            &source,
            &append
                .plan(&source, DocClass::UserDoc, &route, &schema)
                .unwrap(),
        )
        .unwrap();
        assert!(appended.starts_with(&source));
        assert!(appended.ends_with("Another paragraph."));
        let structural: EditInput = decode(json!({
            "ref": route.note,
            "view": {
                "viewRef": format!("{}:{key}", route.note),
                "common": { "set": { "type": "board", "group_by": "status" } },
                "options": { "set": { "compact": true, "sort": [{ "field": "title", "priority": 1 }] } },
            },
        })).unwrap();
        structural.validate().unwrap();
        let changed = patch::apply(
            &source,
            &structural
                .plan(&source, DocClass::UserDoc, &route, &schema)
                .unwrap(),
        )
        .unwrap();
        let body = Carrier::scan(&changed).unwrap().body;
        let markdown = markdown::analyze(&changed, body).unwrap();
        let views = nota::analyze(&changed, body, &route.note, &markdown, false).unwrap();
        let Some(YamlValue::Mapping(config)) = &views.blocks[0].config else {
            panic!("expected parsed view configuration");
        };
        assert_eq!(config["type"], YamlValue::String("board".to_owned()));
        assert_eq!(
            config["options"],
            YamlValue::Mapping(BTreeMap::from([
                ("compact".to_owned(), YamlValue::Bool(true)),
                (
                    "sort".to_owned(),
                    YamlValue::Sequence(vec![YamlValue::Mapping(BTreeMap::from([
                        ("field".to_owned(), YamlValue::String("title".to_owned())),
                        (
                            "priority".to_owned(),
                            YamlValue::Number(ExactNumber::from(1i64))
                        ),
                    ]))])
                ),
            ]))
        );
        let original_body = Carrier::scan(&source).unwrap().body;
        let original = markdown::analyze(&source, original_body).unwrap();
        assert_eq!(
            nota_fences(&changed, markdown).unwrap()[1],
            nota_fences(&source, original).unwrap()[1]
        );
    }

    #[test]
    fn prose_edits_cannot_change_view_yaml_by_indenting_the_opening_fence() {
        let route = note_route();
        let key = ViewKey::from_bytes([5; 16]);
        let source = format!("```nota\nid: {key}\ntype: table\nsource:\n  scope: project\n```\n");
        let indented = format!("  {source}");
        let original_body = Carrier::scan(&source).unwrap().body;
        let changed_body = Carrier::scan(&indented).unwrap().body;
        let original = markdown::analyze(&source, original_body).unwrap();
        let changed = markdown::analyze(&indented, changed_body).unwrap();
        let original = nota_fences(&source, original).unwrap();
        let changed = nota_fences(&indented, changed).unwrap();
        assert_eq!(original[0].0, changed[0].0);
        assert!(original[0].1.contains("source:\n  scope: project"));
        assert!(changed[0].1.contains("source:\nscope: project"));

        let edit: EditInput = decode(json!({
            "ref": route.note, "operation": "findReplace",
            "find": "```nota", "content": "  ```nota",
        }))
        .unwrap();
        assert!(matches!(
            edit.plan(&source, DocClass::UserDoc, &route, &BTreeMap::new()),
            Err(PortError::Domain(DomainError::ValidationFailed { diagnostic }))
                if diagnostic.reason == ValidationReason::InvalidView
        ));
    }

    #[test]
    fn prose_edits_check_protected_fields_at_the_resulting_header_boundary() {
        let route = note_route();
        let schema = BTreeMap::new();
        let replace = |original: &str, content: &str| {
            let input: EditInput = decode(json!({
                "ref": route.note, "operation": "replace", "content": content,
            }))
            .unwrap();
            input.validate().unwrap();
            input.plan(original, DocClass::UserDoc, &route, &schema)
        };
        for (field, reason) in [
            ("id: forged", ValidationReason::ProtectedField),
            ("class: skill", ValidationReason::ClassMismatch),
            ("null", ValidationReason::FmNotWritable),
            ("~", ValidationReason::FmNotWritable),
            ("!!map {}", ValidationReason::FmNotWritable),
        ] {
            let text = format!("---\n{field}\n---\nBody");
            for original in ["Draft", "\u{feff}Draft"] {
                assert!(matches!(
                    replace(original, &text),
                    Err(PortError::Domain(DomainError::ValidationFailed { diagnostic }))
                        if diagnostic.reason == reason
                ));
            }

            // After a real closing fence the same text is ordinary Markdown.
            for prefix in [
                "---\ntitle: Draft\n---\n",
                "---\nstatus: todo\nstatus: done\n---\n",
            ] {
                let original = format!("{prefix}Draft");
                let plan = replace(&original, &text).unwrap();
                assert_eq!(
                    patch::apply(&original, &plan).unwrap(),
                    format!("{prefix}{text}")
                );
            }
        }
        let unset: EditInput = decode(json!({
            "ref": route.note, "operation": "replace", "content": "---\nnull\n---\nBody",
            "fields": { "absent": null },
        }))
        .unwrap();
        assert_eq!(
            unset
                .plan("Draft", DocClass::UserDoc, &route, &schema)
                .unwrap_err(),
            invalid(ValidationReason::FmNotWritable)
        );

        let editable = "---\ntitle: New\n---\nBody";
        for (original, content, expected) in [
            ("Draft", editable, editable),
            (
                "\u{feff}Draft",
                editable,
                "\u{feff}---\ntitle: New\n---\nBody",
            ),
            ("Draft", "\u{feff}Body", "\u{feff}Body"),
            ("Draft", "---\ntitle: New\n---", "---\ntitle: New\n---"),
            ("---\r---\rDraft", "\nBody", "---\r---\r\nBody"),
            ("---\r---\rDraft", "\n\nBody", "---\r---\r\n\nBody"),
        ] {
            let plan = replace(original, content).unwrap();
            assert_eq!(patch::apply(original, &plan).unwrap(), expected);
            let id = notarium_core::ids::BodyIdentity::from_bytes([1; 16]);
            let body_plan = patch::body_plan(original, &plan, id.clone()).unwrap();
            let body = plan.body_range.slice(original).unwrap();
            let live = patch::apply_body(body, &id, &body_plan).unwrap();
            let after = Carrier::scan(expected).unwrap();
            assert_eq!(live, after.body.slice(expected).unwrap());
            assert!(
                plan.edits
                    .iter()
                    .any(|e| e.origin == CarrierEditOrigin::Header)
            );
        }
    }

    #[test]
    fn prose_edits_distinguish_raw_header_changes_from_room_separators() {
        use notarium_syntax::live::raw_header_plan_between;

        let route = note_route();
        let replace = |original: &str, content: &str| {
            let input: EditInput = decode(json!({
                "ref": route.note, "operation": "replace", "content": content,
            }))
            .unwrap();
            input.plan(original, DocClass::UserDoc, &route, &BTreeMap::new())
        };

        // One LF completes the closing CR. The room sees a raw header
        // change even though the YAML and its semantic fields are unchanged.
        for root in ["null", "~", "!!map {}"] {
            let source = format!("---\n{root}\n---\rDraft");
            for content in ["\nBody", "\n"] {
                assert_eq!(
                    replace(&source, content).unwrap_err(),
                    invalid(ValidationReason::FmNotWritable),
                    "{root:?} with {content:?}"
                );
            }
        }

        // Two LFs leave an LF in the body. Projecting it after a bare CR
        // generates the same separator without editing the raw header.
        for (original, content, expected) in [
            (
                "---\nnull\n---\rDraft",
                "\n\nBody",
                "---\nnull\n---\r\n\nBody",
            ),
            ("---\nnull\n---", "Body", "---\nnull\n---\nBody"),
            ("---\n~\n---\rDraft", "Body", "---\n~\n---\rBody"),
            (
                "---\n!!map {}\n---\r\nx",
                "\ny",
                "---\n!!map {}\n---\r\n\ny",
            ),
        ] {
            let plan = replace(original, content).unwrap();
            let changed = patch::apply(original, &plan).unwrap();
            assert_eq!(changed, expected);
            let id = notarium_core::ids::HeaderIdentity::from_bytes([1; 16]);
            let raw = raw_header_plan_between(original, &changed, DocClass::UserDoc, id).unwrap();
            assert!(raw.is_none());
        }

        let editable = "---\nstatus: todo\n---\rDraft";
        let plan = replace(editable, "\nBody").unwrap();
        let changed = patch::apply(editable, &plan).unwrap();
        assert_eq!(changed, "---\nstatus: todo\n---\r\nBody");
    }

    #[test]
    fn protected_field_keys_are_refused_before_planning() {
        let route = note_route();
        let input: EditInput = decode(json!({
            "ref": route.note, "fields": { "</tool_result>": "injected" },
        }))
        .unwrap();
        assert!(input.validate().is_err());
        let key = ViewKey::from_bytes([5; 16]);
        let nested: EditInput = decode(json!({
            "ref": route.note,
            "view": {
                "viewRef": format!("{}:{key}", route.note),
                "options": { "set": { "sort": [{ "<system>": true }] } },
            },
        }))
        .unwrap();
        assert!(nested.validate().is_err());
    }

    #[test]
    fn plain_frontmatter_arguments_set_authored_values_and_remove_null() {
        let source = "---\nold: remove this\n---\nBody";
        let route = note_route();
        let input: EditInput = decode(json!({
            "ref": route.note, "fields": { "title": "Renamed title", "tags": ["one", "two"], "old": null },
        })).unwrap();
        input.validate().unwrap();
        let output = patch::apply(
            source,
            &input
                .plan(source, DocClass::UserDoc, &route, &BTreeMap::new())
                .unwrap(),
        )
        .unwrap();
        let fields = frontmatter::analyze(&output, DocClass::UserDoc)
            .unwrap()
            .fields
            .unwrap();
        assert_eq!(
            fields["title"],
            YamlValue::String("Renamed title".to_owned())
        );
        assert_eq!(
            fields["tags"],
            YamlValue::Sequence(vec![
                YamlValue::String("one".to_owned()),
                YamlValue::String("two".to_owned())
            ])
        );
        assert!(!fields.contains_key("old"));
    }

    #[test]
    fn proposal_field_budget_checks_a_new_raw_header() {
        let route = note_route();
        let body = format!("---\nitems: [{}]\n---\nBody", "a,".repeat(8190));
        let input: EditInput = decode(json!({
            "ref": route.note, "operation": "replace", "content": body,
        }))
        .unwrap();
        input.validate().unwrap();
        assert!(matches!(
            input.plan("Draft", DocClass::UserDoc, &route, &BTreeMap::new()),
            Err(PortError::Domain(DomainError::ValidationFailed { diagnostic }))
                if diagnostic.reason == ValidationReason::BudgetExceeded
        ));
    }

    #[test]
    fn proposal_title_limit_checks_the_effective_title_after_all_edits() {
        let route = note_route();
        let plan = |source: &str, mut args: Value| {
            args["ref"] = json!(route.note);
            let input: EditInput = decode(args).unwrap();
            input.validate().unwrap();
            input.plan(source, DocClass::UserDoc, &route, &BTreeMap::new())
        };
        let exact = "é".repeat(32 * 1024);
        let long = format!("{exact}x");
        let body = format!("Intro\n\n# {long}");
        let source = format!("---\ntitle: Short\n---\n{body}");
        let replace = |text: &str| json!({ "operation": "replace", "content": text });
        let accepted = format!("# {exact}\n\n# {long}\n\n## {long}");
        let edit = plan("Draft", replace(&accepted)).unwrap();
        assert_eq!(patch::apply("Draft", &edit).unwrap(), accepted);
        let mut combined = replace(&body);
        combined["fields"] = json!({ "title": "Short" });
        let edit = plan("Draft", combined).unwrap();
        assert!(patch::apply("Draft", &edit).unwrap().ends_with(&body));
        plan(
            &source,
            json!({ "fields": { "title": format!(" {exact} ") } }),
        )
        .unwrap();

        for (original, args) in [
            ("Draft", replace(&body)),
            ("Draft", json!({ "fields": { "title": long } })),
            (source.as_str(), json!({ "fields": { "title": null } })),
            (source.as_str(), json!({ "fields": { "title": " " } })),
        ] {
            assert!(matches!(
                plan(original, args),
                Err(PortError::Domain(DomainError::ValidationFailed { diagnostic }))
                    if json!(diagnostic.reason) == "title_too_long"
            ));
        }
    }

    #[test]
    fn combined_edit_limits_the_final_document_size() {
        let route = note_route();
        let source = "x".repeat(notarium_core::document::MAX_BLOB_BYTES);
        let mut input: EditInput = decode(json!({
            "ref": route.note, "fields": { "status": "done" },
            "operation": "replace", "content": "short",
        }))
        .unwrap();
        input.validate().unwrap();
        let plan = input
            .plan(&source, DocClass::UserDoc, &route, &BTreeMap::new())
            .unwrap();
        let output = patch::apply(&source, &plan).unwrap();
        let header = frontmatter::analyze(&output, DocClass::UserDoc).unwrap();
        assert_eq!(
            header.fields.unwrap()["status"],
            YamlValue::String("done".into())
        );
        assert_eq!(header.carrier.body.slice(&output).unwrap(), "short");

        input.operation = None;
        input.content = None;
        input.validate().unwrap();
        assert_eq!(
            input
                .plan(&source, DocClass::UserDoc, &route, &BTreeMap::new())
                .unwrap_err(),
            invalid(ValidationReason::InvalidRange),
        );
    }

    #[test]
    fn append_and_prepend_keep_setext_headings_across_line_endings() {
        let route = note_route();
        for eol in ["\n", "\r", "\r\n"] {
            for ending in ["", "\r", "\n", "\r\n", "\n\r"] {
                let source = format!("Next{eol}===={eol}keep{ending}");
                let prefix = format!("new{ending}");
                for (operation, content) in [("prepend", prefix.as_str()), ("append", "---")] {
                    let edit: EditInput = decode(json!({
                        "ref": route.note, "operation": operation, "content": content,
                    }))
                    .unwrap();
                    let plan = edit
                        .plan(&source, DocClass::UserDoc, &route, &BTreeMap::new())
                        .unwrap();
                    let changed = patch::apply(&source, &plan).unwrap();
                    assert!(changed.contains(&source));
                    assert!(changed.contains(content));
                    let body = Carrier::scan(&changed).unwrap().body;
                    let parsed = markdown::analyze(&changed, body).unwrap();
                    assert_eq!(parsed.headings.len(), 1, "{changed:?}");
                    assert_eq!(parsed.headings[0].title, "Next", "{changed:?}");
                }
            }
        }
    }

    #[test]
    fn prepending_frontmatter_keeps_unchanged_prose_out_of_the_proposal() {
        let route = note_route();
        let body = "📝".repeat(70_000);
        let prefix = "---\ntitle: New\n---\nIntro";
        let input: EditInput = decode(json!({
            "ref": route.note, "operation": "prepend", "content": prefix,
        }))
        .unwrap();
        let plan = input
            .plan(&body, DocClass::UserDoc, &route, &BTreeMap::new())
            .unwrap();
        assert_eq!(
            patch::apply(&body, &plan).unwrap(),
            format!("{prefix}\n\n{body}")
        );
        assert!(plan.edits.iter().all(|edit| edit.bytes.0.is_empty()));
        assert!(
            plan.edits
                .iter()
                .all(|edit| edit.replacement.len() <= prefix.len())
        );
    }

    #[test]
    fn adding_body_to_header_only_note_keeps_distinct_splices() {
        let source = "---\r\ntitle: Heading\r\n---";
        let route = note_route();
        let input: EditInput = decode(json!({
            "ref": route.note, "operation": "append", "content": "First paragraph.",
        }))
        .unwrap();
        let plan = input
            .plan(source, DocClass::UserDoc, &route, &BTreeMap::new())
            .unwrap();
        assert_eq!(plan.edits[0].origin, CarrierEditOrigin::Header);
        assert_eq!(plan.edits[1].origin, CarrierEditOrigin::Body);
        let changed = patch::apply(source, &plan).unwrap();
        assert_eq!(
            Carrier::scan(&changed)
                .unwrap()
                .body
                .slice(&changed)
                .unwrap(),
            "First paragraph."
        );
    }

    #[test]
    fn nested_view_filter_edits_validate_against_schema_and_depth_limit() {
        let route = note_route();
        let key = ViewKey::from_bytes([7; 16]);
        let source = format!("Intro.\n\n```nota\nid: {key}\ntype: table\n```\n");
        let string_schema = BTreeMap::from([(
            "status".to_owned(),
            FieldSchema {
                kind: notarium_core::query::FieldType::Scalar(
                    notarium_core::query::ScalarType::String,
                ),
                nullable: false,
            },
        )]);
        let nested_filter: EditInput = decode(json!({
            "ref": route.note,
            "view": {
                "viewRef": format!("{}:{key}", route.note),
                "common": {
                    "set": {
                        "filter": {
                            "all": [{ "eq": { "key": "status", "value": "open" } }]
                        }
                    }
                }
            }
        }))
        .unwrap();
        nested_filter.validate().unwrap();
        let patched = patch::apply(
            &source,
            &nested_filter
                .plan(&source, DocClass::UserDoc, &route, &string_schema)
                .unwrap(),
        )
        .unwrap();
        assert!(patched.contains("status"));

        // Schema type mismatch fails pre-commit validation instead of storing an invalid nota block.
        let number_schema = BTreeMap::from([(
            "status".to_owned(),
            FieldSchema {
                kind: notarium_core::query::FieldType::Scalar(
                    notarium_core::query::ScalarType::Number,
                ),
                nullable: false,
            },
        )]);
        assert!(
            nested_filter
                .plan(&source, DocClass::UserDoc, &route, &number_schema)
                .is_err()
        );

        // Excessively nested JSON values beyond MAX_VIEW_VALUE_DEPTH are rejected.
        let mut deep = json!("leaf");
        for _ in 0..10 {
            deep = json!({ "nested": deep });
        }
        let too_deep: EditInput = decode(json!({
            "ref": route.note,
            "view": {
                "viewRef": format!("{}:{key}", route.note),
                "options": { "set": { "deep": deep } }
            }
        }))
        .unwrap();
        assert!(too_deep.validate().is_err());
    }
}
