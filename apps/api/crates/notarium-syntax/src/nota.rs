#[path = "nota_spec.rs"]
pub mod spec;

use crate::{
    frontmatter::{self, FieldEdit},
    markdown::{FencedBlock, MarkdownAnalysis},
    patch, yaml,
};
use notarium_core::{
    DomainError, DomainResult,
    classes::{DocClass, authorize_field_key},
    document::{MAX_BLOB_BYTES, ViewBlock, ViewState},
    error::{Diagnostic, ValidationReason},
    ids::{NoteId, ViewKey},
    patch::{CarrierEditOrigin, CarrierPatchPlan},
    ports::ViewRef,
    query::FieldSchema,
    span::ByteSpan,
    value::YamlValue,
};
use std::collections::{BTreeMap, BTreeSet};

#[derive(Clone, Debug)]
pub struct NotaAnalysis {
    pub blocks: Vec<ViewBlock>,
    pub plan: CarrierPatchPlan,
}

#[derive(Clone, Debug, Default)]
pub struct ViewBlockPatch {
    pub source: Vec<FieldEdit>,
    pub common: Vec<FieldEdit>,
    pub options: Vec<FieldEdit>,
}

impl ViewBlockPatch {
    /// Check the patch itself before looking up its note or Space schema.
    pub fn validate(&self) -> DomainResult<()> {
        if self
            .common
            .iter()
            .any(|edit| matches!(edit.key(), "id" | "source" | "options"))
        {
            return Err(invalid_view());
        }
        let mut text_bytes = 0usize;
        for group in [&self.source, &self.common, &self.options] {
            let mut seen = BTreeSet::new();
            for edit in group {
                authorize_field_key(edit.key())?;
                if edit.key().is_empty() || !seen.insert(edit.key()) {
                    return Err(invalid_view());
                }
                if let FieldEdit::Set { key, value } = edit {
                    value.validate_keys()?;
                    text_bytes += key.len() + literal_bytes(value);
                    if text_bytes > yaml::MAX_YAML_BYTES {
                        return Err(DomainError::validation(ValidationReason::InvalidYaml));
                    }
                }
            }
        }
        spec::validate_patch(self)
    }
}

// Only count text supplied by set operations. Actual YAML size also
// depends on quoting, indentation and the fields inherited from the note.
fn literal_bytes(value: &YamlValue) -> usize {
    match value {
        YamlValue::String(text) => text.len(),
        YamlValue::Sequence(items) => items.iter().map(literal_bytes).sum(),
        YamlValue::Mapping(fields) => fields
            .iter()
            .map(|(key, value)| key.len() + literal_bytes(value))
            .sum(),
        _ => 0,
    }
}

/// Effective view identity shared between pre-commit patching (`edit_note.view`)
/// and derived view compilation (`compile_views` / `notarium-projections`).
pub fn effective_view_id(block: &ViewBlock) -> Option<ViewKey> {
    if block.config.is_some() {
        return block.id.clone();
    }
    block
        .id
        .clone()
        .or_else(|| recover_top_level_id(&block.raw_yaml))
}

fn unique_view<'a>(
    markdown: &'a MarkdownAnalysis,
    key: &ViewKey,
) -> DomainResult<(&'a FencedBlock, YamlValue)> {
    // Keep only the target mapping. An incomplete or malformed sibling
    // can still reserve its ID, so check the entire set before editing.
    let fences = markdown.fences.iter().filter(|f| f.info == "nota");
    let mut matches = fences.filter_map(|fence| {
        let block = parse_block(fence);
        (effective_view_id(&block).as_ref() == Some(key)).then_some((fence, block.config))
    });
    let (fence, config) = matches.next().ok_or_else(invalid_view)?;
    if matches.next().is_some() {
        return Err(DomainError::validation(ValidationReason::DuplicateViewId));
    }
    Ok((fence, config.ok_or_else(invalid_view)?))
}

/// Recheck one proposed view against the confirmation schema, including
/// duplicate IDs, without retaining or compiling unrelated configurations.
pub fn validate_proposed_view(
    markdown: &MarkdownAnalysis,
    key: &ViewKey,
    schema: &BTreeMap<String, FieldSchema>,
) -> DomainResult<()> {
    let (_, config) = unique_view(markdown, key)?;
    spec::validate_view_config(&config, key, schema)?;
    Ok(())
}

/// Edit one ready block and validate the resulting specification against `schema`.
/// The stable view ID and the bytes outside the target block are preserved,
/// including when the fence is nested in Markdown.
pub fn patch_view_block(
    source: &str,
    class: DocClass,
    view: &ViewRef,
    edits: &ViewBlockPatch,
    schema: &BTreeMap<String, FieldSchema>,
) -> DomainResult<CarrierPatchPlan> {
    edits.validate()?;
    let header = frontmatter::analyze(source, class)?;
    let body = header.carrier.body;
    let markdown = crate::markdown::analyze(source, body)?;
    let (fence, config) = unique_view(&markdown, &view.key)?;
    let YamlValue::Mapping(mut expected) = config else {
        return Err(invalid_view());
    };

    let mut nested_expected = Vec::new();
    for (key, group) in [("source", &edits.source), ("options", &edits.options)] {
        if group.is_empty() {
            continue;
        }
        let mut fields = match expected.get(key) {
            Some(YamlValue::Mapping(fields)) => fields.clone(),
            Some(YamlValue::Null) if key == "options" => BTreeMap::new(),
            Some(_) => return Err(invalid_view()),
            None => BTreeMap::new(),
        };
        apply_fields(&mut fields, group);
        if expected.contains_key(key) || !fields.is_empty() {
            nested_expected.push((key, fields));
        }
    }
    apply_fields(&mut expected, &edits.common);
    for (key, fields) in nested_expected {
        expected.insert(key.to_owned(), YamlValue::Mapping(fields));
    }
    let expected_value = YamlValue::Mapping(expected);
    spec::validate_view_config(&expected_value, &view.key, schema)?;

    let eol = crate::lines::detect_eol(fence.span.slice(source)?);
    let mut remaining = MAX_BLOB_BYTES;
    let physical = frontmatter::edit_nested_mapping(
        &fence.text,
        &edits.common,
        &[("source", &edits.source), ("options", &edits.options)],
        "\n",
    )?
    .into_iter()
    .map(|(span, text)| {
        let (span, replacement) = map_view_edit(fence, span, &text.replace('\n', eol), remaining)?;
        remaining -= replacement.len();
        Ok((CarrierEditOrigin::Body, span, replacement))
    })
    .collect::<DomainResult<Vec<_>>>()?;
    let plan = patch::plan(source, body, physical)?;
    let changed = patch::apply(source, &plan)?;
    let changed_body = crate::carrier::Carrier::scan(&changed)?.body;
    let changed_markdown = crate::markdown::analyze(&changed, changed_body)?;
    frontmatter::validate_field_budget(header.fields.as_ref())?;
    crate::markdown::note_title(header.fields.as_ref(), &changed_markdown.headings)?;

    // The target must still decode to the validated mapping. Identical
    // sibling text and closure preserve all other IDs and diagnostics.
    let mut actual = changed_markdown.fences.iter().filter(|f| f.info == "nota");
    for before in markdown.fences.iter().filter(|f| f.info == "nota") {
        let after = actual.next().ok_or_else(invalid_view)?;
        let preserved = if before.span == fence.span {
            after.closed && yaml::parse(&after.text).ok().as_ref() == Some(&expected_value)
        } else {
            before.closed == after.closed && before.text == after.text
        };
        if !preserved {
            return Err(invalid_view());
        }
    }
    if actual.next().is_some() {
        return Err(invalid_view());
    }
    Ok(plan)
}

fn invalid_view() -> DomainError {
    DomainError::validation(ValidationReason::InvalidView)
}

fn apply_fields(fields: &mut BTreeMap<String, YamlValue>, edits: &[FieldEdit]) {
    for edit in edits {
        match edit {
            FieldEdit::Set { key, value } => {
                fields.insert(key.clone(), value.clone());
            }
            FieldEdit::Unset { key } => {
                fields.remove(key);
            }
        }
    }
}

// Markdown emits disjoint fragments in source order. A synthesized byte may
// leave a gap, so the first fragment ending after the byte must also cover it.
// Return the physical byte offset and the exclusive logical fragment end.
fn mapped_byte(fence: &FencedBlock, byte: usize) -> DomainResult<(usize, usize)> {
    let index = fence.lines.partition_point(|(span, _)| span.end() <= byte);
    let (logical, physical) = fence
        .lines
        .get(index)
        .filter(|(span, _)| span.start() <= byte)
        .ok_or_else(invalid_view)?;
    Ok((physical.start() + (byte - logical.start()), logical.end()))
}

fn map_view_edit(
    fence: &FencedBlock,
    span: ByteSpan,
    replacement: &str,
    budget: usize,
) -> DomainResult<(ByteSpan, String)> {
    if span.is_empty() {
        return map_insertion(fence, span, replacement, budget);
    }
    let (start, _) = mapped_byte(fence, span.start())?;
    let (last, end_logical_end) = mapped_byte(fence, span.end() - 1)?;
    let mut end = last + 1;
    if !fence.continuation_prefix.is_empty()
        && span.end() == end_logical_end
        && !replacement.ends_with(['\r', '\n'])
        && let Some(eol) = crate::lines::ending(&fence.text[..span.end()])
        && end >= start + eol.len()
    {
        end -= eol.len();
    }
    let prefix = &fence.continuation_prefix;
    let suffix = if replacement.ends_with(['\r', '\n']) && span.end() < end_logical_end {
        prefix.as_str()
    } else {
        ""
    };
    let available = budget
        .checked_sub(suffix.len())
        .ok_or_else(|| DomainError::validation(ValidationReason::InvalidRange))?;
    let mut mapped = crate::lines::prefixed(replacement, prefix, false, available)?;
    mapped.push_str(suffix);
    Ok((ByteSpan::new(start, end)?, mapped))
}
fn diagnostic(reason: ValidationReason) -> Diagnostic {
    Diagnostic {
        reason,
        location: None,
    }
}

fn parse_block(fence: &FencedBlock) -> ViewBlock {
    let mut block = ViewBlock {
        span: fence.span,
        state: ViewState::Invalid,
        id: None,
        raw_yaml: fence.text.clone(),
        config: None,
        diagnostics: vec![],
    };
    if !fence.closed {
        block.state = ViewState::Pending;
        block
            .diagnostics
            .push(diagnostic(ValidationReason::PendingView));
    } else {
        if let Ok(YamlValue::Mapping(fields)) = yaml::parse(&fence.text) {
            if let Some(YamlValue::String(value)) = fields.get("id") {
                block.id = ViewKey::parse(value).ok();
            }
            block.config = Some(YamlValue::Mapping(fields));
        }
        if block.id.is_some() {
            block.state = ViewState::Ready;
        } else {
            block
                .diagnostics
                .push(diagnostic(ValidationReason::InvalidView));
        }
    }
    block
}

pub fn analyze(
    source: &str,
    body: ByteSpan,
    note: &NoteId,
    markdown: &MarkdownAnalysis,
    insert_missing: bool,
) -> DomainResult<NotaAnalysis> {
    let fences: Vec<_> = markdown
        .fences
        .iter()
        .filter(|f| f.info == "nota")
        .collect();
    let mut blocks = Vec::new();
    let mut reserved = BTreeSet::new();
    let mut counts = BTreeMap::new();
    let mut uncertain = false;
    for fence in &fences {
        let block = parse_block(fence);
        uncertain |= block.config.is_none();
        if let Some(id) = effective_view_id(&block) {
            *counts.entry(id.clone()).or_insert(0usize) += 1;
            reserved.insert(id);
        }
        blocks.push(block);
    }
    for block in &mut blocks {
        if effective_view_id(block).is_some_and(|id| counts[&id] > 1) {
            if block.state == ViewState::Ready {
                block.state = ViewState::Invalid;
            }
            block
                .diagnostics
                .push(diagnostic(ValidationReason::DuplicateViewId));
        }
    }
    let mut edits = Vec::new();
    let mut inserted = Vec::new();
    if insert_missing && !uncertain {
        for (ordinal, (block, fence)) in blocks.iter_mut().zip(fences.iter()).enumerate() {
            let Some(YamlValue::Mapping(fields)) = &mut block.config else {
                continue;
            };
            if fields.contains_key("id") {
                continue;
            }
            // Reservations can include any number of predictable candidates.
            // Hash the unchanged payload once without changing ID framing.
            let mut seed = blake3::Hasher::new();
            seed.update(b"notarium-view-v1");
            seed.update(&(note.as_str().len() as u64).to_be_bytes());
            seed.update(note.as_str().as_bytes());
            seed.update(&(ordinal as u64).to_be_bytes());
            seed.update(&(fence.text.len() as u64).to_be_bytes());
            seed.update(fence.text.as_bytes());
            let mut collision = 0u64;
            let id = loop {
                let mut hash = seed.clone();
                hash.update(&collision.to_be_bytes());
                let mut bytes = [0; 16];
                bytes.copy_from_slice(&hash.finalize().as_bytes()[..16]);
                let id = ViewKey::from_bytes(bytes);
                if reserved.insert(id.clone()) {
                    break id;
                }
                collision += 1;
            };
            let value = YamlValue::String(id.to_string());
            let eol = crate::lines::detect_eol(fence.span.slice(source)?);
            let changes = frontmatter::edit_mapping(
                &fence.text,
                &[FieldEdit::Set {
                    key: "id".into(),
                    value: value.clone(),
                }],
                "\n",
            )
            .and_then(|changes| {
                changes
                    .into_iter()
                    .map(|(span, text)| {
                        let (physical, text) =
                            map_insertion(fence, span, &text.replace('\n', eol), MAX_BLOB_BYTES)?;
                        Ok((CarrierEditOrigin::Body, physical, text))
                    })
                    .collect::<DomainResult<Vec<_>>>()
            });
            let Ok(changes) = changes else {
                // Persistence of ordinary authored bytes does not depend on an
                // optional concrete-syntax insertion being representable.
                block.state = ViewState::Invalid;
                block
                    .diagnostics
                    .push(diagnostic(ValidationReason::FmNotWritable));
                continue;
            };
            edits.extend(changes);
            fields.insert("id".into(), value);
            block.id = Some(id);
            block.state = ViewState::Ready;
            block.diagnostics.clear();
            inserted.push(ordinal);
        }
    }
    if !edits.is_empty() {
        // Validate the actual persisted Markdown, not only the logical YAML edit.
        // If a physical mapping cannot preserve the intended config, defer all
        // optional identities without rejecting or partially changing raw input.
        let verified = (|| {
            let plan = patch::plan(source, body, edits.clone())?;
            let changed = patch::apply(source, &plan)?;
            let carrier = crate::carrier::Carrier::scan(&changed)?;
            let parsed = crate::markdown::analyze(&changed, carrier.body)?;
            let actual: Vec<_> = parsed.fences.iter().filter(|f| f.info == "nota").collect();
            Ok::<_, notarium_core::DomainError>(
                actual.len() == fences.len()
                    && inserted.iter().all(|index| {
                        actual[*index].closed
                            && yaml::parse(&actual[*index].text).ok().as_ref()
                                == blocks[*index].config.as_ref()
                    }),
            )
        })()
        .unwrap_or(false);
        if !verified {
            edits.clear();
            for index in inserted {
                let block = &mut blocks[index];
                if let Some(YamlValue::Mapping(fields)) = &mut block.config {
                    fields.remove("id");
                }
                block.id = None;
                block.state = ViewState::Invalid;
                block
                    .diagnostics
                    .push(diagnostic(ValidationReason::UnsupportedContainer));
            }
        }
    }
    Ok(NotaAnalysis {
        blocks,
        plan: patch::plan(source, body, edits)?,
    })
}
/// Best-effort identity recovery in incomplete or malformed nota YAML.
/// Streams semantic events from the real YAML 1.2 parser (`saphyr-parser`)
/// up to the first syntax error or document end; only a unique top-level
/// scalar identity is accepted, and this never certifies the rest of the
/// authored block as parseable.
pub fn recover_top_level_id(raw: &str) -> Option<ViewKey> {
    yaml::recover_top_level_string(raw, "id").and_then(|value| ViewKey::parse(&value).ok())
}

fn map_insertion(
    fence: &FencedBlock,
    span: ByteSpan,
    text: &str,
    budget: usize,
) -> DomainResult<(ByteSpan, String)> {
    if !span.is_empty() {
        return Err(invalid_view());
    }
    let position = span.start();
    let before = fence.text.get(..position).ok_or_else(invalid_view)?;
    let at_end = position == fence.text.len();
    let after_break = before.ends_with(['\r', '\n']);
    let multiline = text.contains(['\r', '\n']);
    if !at_end && multiline && after_break != text.ends_with(['\r', '\n']) {
        return Err(invalid_view());
    }
    // Complete lines go before the next physical container prefix. Inline
    // edits stay to its right, anchored to the next writable byte.
    let (offset, prefix_first) = if fence.text.is_empty() {
        (fence.closing_start, true)
    } else if at_end || after_break && multiline {
        let (last, fragment_end) = mapped_byte(fence, position - 1)?;
        if fragment_end != position {
            return Err(invalid_view());
        }
        (last + 1, after_break)
    } else {
        (mapped_byte(fence, position)?.0, false)
    };
    let replacement =
        crate::lines::prefixed(text, &fence.continuation_prefix, prefix_first, budget)?;
    Ok((ByteSpan::new(offset, offset)?, replacement))
}

#[cfg(test)]
mod tests {
    use super::recover_top_level_id;
    use notarium_core::ids::ViewKey;

    #[test]
    fn recover_top_level_id_requires_leading_spaces_only() {
        let key = ViewKey::from_bytes([1; 16]);
        let valid = format!("  kind: list\n  id: {}\n  bad: [", key.as_str());
        assert_eq!(recover_top_level_id(&valid), Some(key.clone()));

        let non_space_prefix = format!("  kind: list\nabid: {}\n  bad: [", key.as_str());
        assert_eq!(recover_top_level_id(&non_space_prefix), None);
    }

    #[test]
    fn recover_top_level_id_ignores_multiline_scalars_and_document_boundaries() {
        let key = ViewKey::from_bytes([2; 16]);
        let in_block_scalar = format!("title: |\n  id: {}\nbad: [", key.as_str());
        assert_eq!(recover_top_level_id(&in_block_scalar), None);

        let in_quoted = format!("title: \"hello\nid: {}\"\nbad: [", key.as_str());
        assert_eq!(recover_top_level_id(&in_quoted), None);

        let quoted_key_with_colon =
            format!("\"title: x\": \"hello\nid: {}\"\nbad: [", key.as_str());
        assert_eq!(recover_top_level_id(&quoted_key_with_colon), None);

        let hash_inside_key = format!("foo#bar: \"hello\nid: {}\"\nbad: [", key.as_str());
        assert_eq!(recover_top_level_id(&hash_inside_key), None);

        let after_doc_end = format!("kind: list\n...\nid: {}", key.as_str());
        assert_eq!(recover_top_level_id(&after_doc_end), None);

        let after_second_doc = format!("kind: list\n---\nid: {}", key.as_str());
        assert_eq!(recover_top_level_id(&after_second_doc), None);

        let after_leading_doc_start = format!("---\nkind: list\nid: {}\nbad: [", key.as_str());
        assert_eq!(
            recover_top_level_id(&after_leading_doc_start),
            Some(key.clone())
        );

        let apostrophe_in_plain_scalar =
            format!("title: Bob's dashboard\nid: {}\nbad: [", key.as_str());
        assert_eq!(
            recover_top_level_id(&apostrophe_in_plain_scalar),
            Some(key.clone())
        );

        let double_quote_in_plain_scalar = format!("title: foo\"bar\nid: {}\nbad: [", key.as_str());
        assert_eq!(
            recover_top_level_id(&double_quote_in_plain_scalar),
            Some(key)
        );
    }

    #[test]
    fn view_patch_keys_are_unique_within_each_mapping() {
        use super::{FieldEdit, ViewBlockPatch};

        let remove = FieldEdit::Unset { key: "tag".into() };
        let mut edits = ViewBlockPatch {
            source: vec![remove.clone()],
            common: vec![remove.clone()],
            options: vec![remove.clone()],
        };
        edits.validate().unwrap();
        edits.options.push(remove);
        assert_eq!(edits.validate(), Err(super::invalid_view()));
    }

    fn set(key: &str, value: &str) -> super::FieldEdit {
        super::FieldEdit::Set {
            key: key.into(),
            value: crate::yaml::parse(value).unwrap(),
        }
    }

    fn remove(key: &str) -> super::FieldEdit {
        super::FieldEdit::Unset { key: key.into() }
    }

    #[test]
    fn view_patch_rejects_impossible_values_before_lookup() {
        use super::ViewBlockPatch;

        for common in [
            vec![remove("type")],
            vec![set("type", "grid")],
            vec![set("version", "2")],
            vec![set("date_field", "false")],
            vec![set("group_by", "__proto__")],
            vec![set("type", "board"), remove("group_by")],
            vec![set("type", "calendar"), remove("date_field")],
            vec![set("filter", "{contains: {key: tags, value: null}}")],
            vec![set("sort", "[{field: status}, {field: x, direction: up}]")],
        ] {
            let patch = ViewBlockPatch {
                common,
                ..Default::default()
            };
            assert!(patch.validate().is_err(), "{patch:?}");
        }
        for source in [
            vec![set("bogus", "true")],
            vec![set("recursive", "1")],
            vec![set("folder", "../x")],
            vec![set("scope", "folder"), remove("folder")],
            vec![set("scope", "project"), set("folder", "roadmap")],
        ] {
            let patch = ViewBlockPatch {
                source,
                ..Default::default()
            };
            assert!(patch.validate().is_err(), "{patch:?}");
        }
    }

    #[test]
    fn view_patch_checks_repeated_sort_keys_only_when_they_need_one_declaration() {
        let validate = |sort: &str| {
            super::ViewBlockPatch {
                common: vec![set("sort", sort)],
                ..Default::default()
            }
            .validate()
        };
        for sort in [
            "[{field: x, nullable: true}, {field: x, nullable: false}]",
            "[{field: x, type: date}, {field: x, type: string}, {field: x}]",
            "[{field: x}, {field: x, nullable: false, type: bool}, {field: x, nullable: true, type: bool}]",
        ] {
            assert!(validate(sort).is_err(), "{sort}");
        }
        for sort in [
            "[{field: x, nullable: true}, {field: y, nullable: false}]",
            "[{field: x, type: date}, {field: x, type: string}]",
            "[{field: x, nullable: false}, {field: x, type: bool, nullable: false}]",
        ] {
            validate(sort).unwrap();
        }
    }

    #[test]
    fn implicit_sort_must_be_compatible_with_the_other_uses_of_its_field() {
        use super::ViewBlockPatch;

        let validate = |sort: &str, filter: &str| {
            ViewBlockPatch {
                common: vec![set("sort", sort), set("filter", filter)],
                ..Default::default()
            }
            .validate()
        };
        let list = "{contains: {key: x, value: todo}}";
        let missing = "{eq: {key: x, value: null}}";
        let date = "{eq: {key: x, value: '2026-02-04'}}";
        for (sort, filter) in [
            ("[{field: id}]", list),
            ("[{field: x}]", list),
            ("[{field: x, nullable: false}]", missing),
            ("[{field: x}, {field: x, type: bool}]", date),
            (
                "[{field: x}]",
                "{any: [{eq: {key: x, value: 1}}, {not: {eq: {key: x, value: true}}}]}",
            ),
        ] {
            assert!(validate(sort, filter).is_err(), "{sort} {filter}");
        }
        for (sort, filter) in [
            ("[{field: x, type: string}]", list),
            ("[{field: id, type: string}, {field: updated_at}]", list),
            ("[{field: x}]", missing),
            ("[{field: x}, {field: x, type: string}]", date),
            ("[{field: x}, {field: x, type: date}]", date),
            ("[{field: y}, {field: z}]", list),
        ] {
            validate(sort, filter).unwrap();
        }
        let mut patch = ViewBlockPatch {
            common: vec![
                set("type", "board"),
                set("group_by", "x"),
                set("sort", "[{field: x}]"),
            ],
            options: vec![set("columns", "[true, 1]")],
            ..Default::default()
        };
        assert!(patch.validate().is_err());
        patch.common[1] = set("group_by", "y");
        patch.validate().unwrap();
        patch.common = vec![
            set("type", "calendar"),
            set("date_field", "x"),
            set("sort", "[{field: x}]"),
            set("filter", "{number_range: {key: x, lower: {value: 1}}}"),
        ];
        assert!(patch.validate().is_err());
        patch.common[3] = set("filter", date);
        patch.validate().unwrap();
    }

    #[test]
    fn view_patch_only_checks_columns_when_the_kind_is_known_to_be_board() {
        let mut patch = super::ViewBlockPatch {
            source: vec![set("folder", "tasks")],
            options: vec![set("columns", "text")],
            ..Default::default()
        };
        patch.validate().unwrap();
        patch.common.push(set("type", "board"));
        assert_eq!(patch.validate(), Err(super::invalid_view()));
    }

    #[test]
    fn view_patch_preserves_inherited_fields_and_defers_schema_binding() {
        use super::{DocClass, NoteId, ViewBlockPatch, ViewRef, patch_view_block};
        use notarium_core::query::{FieldSchema, FieldType, ScalarType};
        use std::collections::BTreeMap;

        let view = ViewRef {
            note: NoteId::from_bytes([6; 16]),
            key: ViewKey::from_bytes([7; 16]),
        };
        let patch = ViewBlockPatch {
            source: vec![set("scope", "folder"), remove("obsolete")],
            common: vec![set("type", "board"), set("sort", "[{field: status}]")],
            options: vec![],
        };
        patch.validate().unwrap();
        let source = format!(
            "```nota\nid: {}\ntype: list\ngroup_by: status\nsource:\n  folder: tasks\n  obsolete: true\n```\n",
            view.key
        );
        let schema = BTreeMap::from([(
            "status".to_owned(),
            FieldSchema {
                kind: FieldType::Scalar(ScalarType::String),
                nullable: true,
            },
        )]);
        patch_view_block(&source, DocClass::UserDoc, &view, &patch, &schema).unwrap();
        assert!(
            patch_view_block(&source, DocClass::UserDoc, &view, &patch, &BTreeMap::new()).is_err()
        );
        let no_folder = source.replace("  folder: tasks\n", "");
        assert!(patch_view_block(&no_folder, DocClass::UserDoc, &view, &patch, &schema).is_err());
    }

    fn table_view() -> (super::ViewRef, String) {
        let view = super::ViewRef {
            note: super::NoteId::from_bytes([6; 16]),
            key: ViewKey::from_bytes([7; 16]),
        };
        let block = format!("```nota\nid: {}\ntype: table\n```", view.key);
        (view, block)
    }

    fn switch_to_list(source: &str, view: &super::ViewRef) -> super::DomainResult<String> {
        let edits = super::ViewBlockPatch {
            common: vec![set("type", "list")],
            ..Default::default()
        };
        let plan = super::patch_view_block(
            source,
            super::DocClass::UserDoc,
            view,
            &edits,
            &std::collections::BTreeMap::new(),
        )?;
        super::patch::apply(source, &plan)
    }

    #[test]
    fn view_patch_rechecks_title_after_shortening_the_document() {
        use super::{DomainError, ValidationReason};

        let (view, block) = table_view();
        // The two links leave one byte of reference expansion budget for
        // the H1. Shortening "table" to "list" makes its brackets literal.
        let source = format!(
            "[a] [a]\n\n# {}[a]\n\n{block}\n\n[a]: {}\n",
            "x".repeat(65_535),
            "y".repeat(65_620),
        );
        assert_eq!(
            switch_to_list(&source, &view).err(),
            Some(DomainError::validation(ValidationReason::TitleTooLong))
        );
        let explicit = format!("---\ntitle: Short\n---\n{source}");
        assert_eq!(
            switch_to_list(&explicit, &view).unwrap(),
            explicit.replace("type: table", "type: list")
        );
    }

    #[test]
    fn view_patch_checks_the_note_field_budget() {
        use super::{DomainError, ValidationReason};

        let (view, block) = table_view();
        let source = |n| format!("---\nitems: [{}]\n---\n{block}\n", "a,".repeat(n));
        switch_to_list(&source(8189), &view).unwrap();
        assert_eq!(
            switch_to_list(&source(8190), &view).err(),
            Some(DomainError::validation(ValidationReason::BudgetExceeded))
        );
    }

    #[test]
    fn view_patch_preserves_large_invalid_and_pending_siblings() {
        use super::{DomainError, ValidationReason};

        let (view, block) = table_view();
        let other = ViewKey::from_bytes([8; 16]);
        let pending = ViewKey::from_bytes([9; 16]);
        let source = format!(
            "```nota\nid: {other}\ntype: list\nmeta: [{}]\n```\n\n{block}\n\n\
             ```nota\nbad: [\n```\n\n```nota\nid: {pending}\ntype: table\n",
            "{a: },".repeat(3000),
        );
        assert_eq!(
            switch_to_list(&source, &view).unwrap(),
            source.replacen("type: table", "type: list", 1)
        );
        let confirm = |text: &str| {
            let body = crate::carrier::Carrier::scan(text)?.body;
            let markdown = crate::markdown::analyze(text, body)?;
            super::validate_proposed_view(&markdown, &view.key, &Default::default())
        };
        confirm(&source).unwrap();
        for sibling in [other, pending] {
            let duplicate = source.replace(sibling.as_str(), view.key.as_str());
            assert_eq!(
                confirm(&duplicate).err(),
                Some(DomainError::validation(ValidationReason::DuplicateViewId))
            );
            assert_eq!(
                switch_to_list(&duplicate, &view).err(),
                Some(DomainError::validation(ValidationReason::DuplicateViewId))
            );
        }
    }

    #[test]
    fn view_patch_limits_the_combined_yaml_in_block_and_flow_mappings() {
        use super::{DocClass, NoteId, ViewBlockPatch, ViewRef, patch, patch_view_block};
        use crate::yaml::MAX_YAML_BYTES;
        use notarium_core::{DomainError, error::ValidationReason};

        let view = ViewRef {
            note: NoteId::from_bytes([6; 16]),
            key: ViewKey::from_bytes([7; 16]),
        };
        let schema = std::collections::BTreeMap::new();
        let id = &view.key;
        for mapping in [
            format!("id: {id}\ntype: 'list'\noptions:\n  label: 'abcdefghijklmnop'\n"),
            format!("{{id: {id}, type: 'list', options: {{label: 'abcdefghijklmnop'}}}}\n"),
        ] {
            let padding = "a".repeat(MAX_YAML_BYTES - mapping.len() - 2);
            let source = format!("```nota\n#{padding}\n{mapping}```\n");
            let apply = |edits: &ViewBlockPatch| {
                let plan = patch_view_block(&source, DocClass::UserDoc, &view, edits, &schema)?;
                patch::apply(&source, &plan)
            };

            // The mapping starts at exactly 1 MiB. Shortening the nested
            // label frees 15 bytes for a longer type and a new root key.
            let mut edits = ViewBlockPatch {
                common: vec![set("type", "table")],
                options: vec![set("label", "x")],
                ..Default::default()
            };
            let expected = source
                .replace("'list'", "'table'")
                .replace("'abcdefghijklmnop'", "'x'");
            assert_eq!(apply(&edits).unwrap(), expected);

            edits.common.push(set("badge", "x"));
            let changed = apply(&edits).unwrap();
            assert!(changed.contains("\"badge\": \"x\""));
            assert!(changed.len() <= source.len());

            edits.options = vec![set("label", "xxx")];
            assert_eq!(
                apply(&edits),
                Err(DomainError::validation(ValidationReason::InvalidYaml))
            );
        }
    }

    #[test]
    fn view_fragments_preserve_quote_prefixes_across_many_edits() {
        use super::{DocClass, NoteId, ViewBlockPatch, ViewRef, patch, patch_view_block};

        let view = ViewRef {
            note: NoteId::from_bytes([6; 16]),
            key: ViewKey::from_bytes([7; 16]),
        };
        let edits = ViewBlockPatch {
            common: vec![remove("widgets")],
            ..Default::default()
        };
        let schema = std::collections::BTreeMap::new();
        let header = format!("> ```nota\n> id: {}\n> type: table\n", view.key);
        let items = ">   - 📝\n".repeat(257);
        let blank = ">    \n".repeat(257);
        for eol in ["\n", "\r\n"] {
            let source = format!("{header}> widgets:\n{items}> ```\n").replace('\n', eol);
            let expected = format!("{header}> \n{blank}> ```\n").replace('\n', eol);
            let plan =
                patch_view_block(&source, DocClass::UserDoc, &view, &edits, &schema).unwrap();
            assert_eq!(patch::apply(&source, &plan).unwrap(), expected);
        }
    }

    #[test]
    fn view_fragments_distinguish_inline_and_line_insertions_at_gaps() {
        use super::{ByteSpan, invalid_view};
        let map_view_edit = |fence: &super::FencedBlock, span, text: &str| {
            super::map_view_edit(fence, span, text, 256)
        };

        let source = "> ```nota\n> a\n> b\n> c\n> ```\n";
        let span = |start, end| ByteSpan::new(start, end).unwrap();
        let mut parsed = crate::markdown::analyze(source, span(0, source.len())).unwrap();
        let fence = &mut parsed.fences[0];
        let prefix = source.find("> b").unwrap();
        let inline = prefix + 2;
        let boundary = span(2, 2);
        assert_eq!(
            map_view_edit(fence, boundary, "x"),
            Ok((span(inline, inline), "x".into()))
        );
        assert_eq!(
            map_view_edit(fence, boundary, "x\n"),
            Ok((span(prefix, prefix), "> x\n".into()))
        );
        assert_eq!(
            super::map_view_edit(fence, boundary, "x\n", 3),
            Err(super::DomainError::validation(
                super::ValidationReason::InvalidRange
            ))
        );
        // Model a synthesized, unwritable middle fragment.
        fence.lines.remove(1);
        for gap in [boundary, span(2, 3), span(0, 3)] {
            assert_eq!(map_view_edit(fence, gap, "x"), Err(invalid_view()));
        }
        assert!(map_view_edit(fence, boundary, "x\n").is_ok());
    }

    #[test]
    fn patch_view_block_preserves_blockquote_prefix_on_merged_nested_insert_and_top_unset() {
        use crate::{carrier::Carrier, frontmatter::FieldEdit, markdown, patch};
        use notarium_core::{classes::DocClass, ids::NoteId, value::YamlValue};
        use std::collections::BTreeMap;

        let key = ViewKey::from_bytes([7; 16]);
        let note = NoteId::from_bytes([8; 16]);
        let source = format!(
            "# View\n\n> ```nota\n> id: {}\n> type: table\n> source:\n>   scope: space\n> sort:\n>   - field: updated_at\n> ```\n",
            key.as_str()
        );
        let plan = super::patch_view_block(
            &source,
            DocClass::UserDoc,
            &super::ViewRef {
                note: note.clone(),
                key,
            },
            &super::ViewBlockPatch {
                source: vec![FieldEdit::Set {
                    key: "recursive".into(),
                    value: YamlValue::Bool(false),
                }],
                common: vec![FieldEdit::Unset { key: "sort".into() }],
                options: Vec::new(),
            },
            &BTreeMap::new(),
        )
        .expect("blockquote merged nested insert + adjacent top-level unset must succeed");
        let updated = patch::apply(&source, &plan).expect("apply patch");
        let body = Carrier::scan(&updated).unwrap().body;
        let md = markdown::analyze(&updated, body).unwrap();
        let parsed = super::analyze(&updated, body, &note, &md, false).unwrap();
        assert_eq!(parsed.blocks.len(), 1);
        assert_eq!(parsed.blocks[0].state, super::ViewState::Ready);
        let Some(YamlValue::Mapping(cfg)) = parsed.blocks[0].config.as_ref() else {
            panic!("expected mapping config");
        };
        assert!(!cfg.contains_key("sort"));
        let Some(YamlValue::Mapping(src_map)) = cfg.get("source") else {
            panic!("expected source mapping");
        };
        assert_eq!(src_map.get("recursive"), Some(&YamlValue::Bool(false)));
    }

    #[test]
    fn patch_view_block_allows_patching_null_options() {
        use crate::{carrier::Carrier, frontmatter::FieldEdit, markdown, patch};
        use notarium_core::{classes::DocClass, ids::NoteId, value::YamlValue};
        use std::collections::BTreeMap;

        let key = ViewKey::from_bytes([9; 16]);
        let note = NoteId::from_bytes([10; 16]);
        let source = format!(
            "# View\n\n```nota\nid: {}\ntype: table\nsource:\n  scope: space\noptions:\n```\n",
            key.as_str()
        );
        let plan = super::patch_view_block(
            &source,
            DocClass::UserDoc,
            &super::ViewRef {
                note: note.clone(),
                key,
            },
            &super::ViewBlockPatch {
                source: Vec::new(),
                common: Vec::new(),
                options: vec![FieldEdit::Set {
                    key: "collapsed".into(),
                    value: YamlValue::Bool(true),
                }],
            },
            &BTreeMap::new(),
        )
        .expect("patching options on Ready view with options: null must succeed");
        let updated = patch::apply(&source, &plan).expect("apply patch");
        let body = Carrier::scan(&updated).unwrap().body;
        let md = markdown::analyze(&updated, body).unwrap();
        let parsed = super::analyze(&updated, body, &note, &md, false).unwrap();
        assert_eq!(parsed.blocks[0].state, super::ViewState::Ready);
        let Some(YamlValue::Mapping(cfg)) = parsed.blocks[0].config.as_ref() else {
            panic!("expected mapping config");
        };
        let Some(YamlValue::Mapping(opts)) = cfg.get("options") else {
            panic!("expected options mapping");
        };
        assert_eq!(opts.get("collapsed"), Some(&YamlValue::Bool(true)));
    }

    #[test]
    fn patch_view_block_preserves_container_prefixes_on_block_scalar_set_and_unset() {
        use crate::{carrier::Carrier, frontmatter::FieldEdit, markdown, patch};
        use notarium_core::{classes::DocClass, ids::NoteId, value::YamlValue};
        use std::collections::BTreeMap;

        let key = ViewKey::from_bytes([11; 16]);
        let note = NoteId::from_bytes([12; 16]);
        let view_ref = super::ViewRef {
            note: note.clone(),
            key: key.clone(),
        };
        let cases = [
            (
                "blockquote-lf-mid",
                format!(
                    "# View\n\n> ```nota\n> id: {}\n> type: table\n> title: |-\n>   My Table\n> source:\n>   scope: space\n> ```\n",
                    key.as_str()
                ),
            ),
            (
                "blockquote-lf-end",
                format!(
                    "# View\n\n> ```nota\n> id: {}\n> type: table\n> source:\n>   scope: space\n> title: |-\n>   My Table\n> ```\n",
                    key.as_str()
                ),
            ),
            (
                "blockquote-crlf-mid",
                format!(
                    "# View\r\n\r\n> ```nota\r\n> id: {}\r\n> type: table\r\n> title: |-\r\n>   My Table\r\n> source:\r\n>   scope: space\r\n> ```\r\n",
                    key.as_str()
                ),
            ),
            (
                "list-lf-mid",
                format!(
                    "# View\n\n- ```nota\n  id: {}\n  type: table\n  title: |-\n    My Table\n  source:\n    scope: space\n  ```\n",
                    key.as_str()
                ),
            ),
        ];
        for (label, source) in cases {
            for (op, edit, expected_title) in [
                (
                    "set",
                    FieldEdit::Set {
                        key: "title".into(),
                        value: YamlValue::String("Short".into()),
                    },
                    Some(YamlValue::String("Short".into())),
                ),
                (
                    "unset",
                    FieldEdit::Unset {
                        key: "title".into(),
                    },
                    None,
                ),
            ] {
                let plan = super::patch_view_block(
                    &source,
                    DocClass::UserDoc,
                    &view_ref,
                    &super::ViewBlockPatch {
                        source: Vec::new(),
                        common: vec![edit],
                        options: Vec::new(),
                    },
                    &BTreeMap::new(),
                )
                .unwrap_or_else(|err| panic!("{label}/{op} patch_view_block failed: {err:?}"));
                let updated = patch::apply(&source, &plan).expect("apply patch");
                assert!(
                    !updated.contains("> > "),
                    "{label}/{op} must not fuse blockquote prefixes: {updated:?}"
                );
                let body = Carrier::scan(&updated).unwrap().body;
                let md = markdown::analyze(&updated, body).unwrap();
                let parsed = super::analyze(&updated, body, &note, &md, false).unwrap();
                assert_eq!(parsed.blocks.len(), 1, "{label}/{op}");
                assert_eq!(
                    parsed.blocks[0].state,
                    super::ViewState::Ready,
                    "{label}/{op}"
                );
                let Some(YamlValue::Mapping(cfg)) = parsed.blocks[0].config.as_ref() else {
                    panic!("{label}/{op}: expected mapping config");
                };
                assert_eq!(cfg.get("title"), expected_title.as_ref(), "{label}/{op}");
            }
        }
    }

    #[test]
    fn patch_view_block_rejects_duplicate_id_across_malformed_sibling_and_handles_bare_cr() {
        use crate::{frontmatter::FieldEdit, patch};
        use notarium_core::{
            DomainError,
            classes::DocClass,
            error::ValidationReason,
            ids::{NoteId, ViewKey},
            value::YamlValue,
        };
        use std::collections::BTreeMap;

        let key = ViewKey::from_bytes([21; 16]);
        let note = NoteId::from_bytes([22; 16]);
        let view_ref = super::ViewRef {
            note: note.clone(),
            key: key.clone(),
        };
        // Malformed sibling `nota` block carrying the same top-level `id` must
        // prevent `patch_view_block` from accepting an ambiguous view ID.
        let dup_doc = format!(
            "```nota\nid: {}\ntype: table\nsource:\n  scope: space\n```\n\n```nota\nid: {}\n  : broken: [yaml\n```\n",
            key.as_str(),
            key.as_str()
        );
        let err = super::patch_view_block(
            &dup_doc,
            DocClass::UserDoc,
            &view_ref,
            &super::ViewBlockPatch {
                source: Vec::new(),
                common: vec![FieldEdit::Set {
                    key: "title".into(),
                    value: YamlValue::String("Renamed".into()),
                }],
                options: Vec::new(),
            },
            &BTreeMap::new(),
        )
        .unwrap_err();
        assert!(
            matches!(err, DomainError::ValidationFailed { ref diagnostic } if diagnostic.reason == ValidationReason::DuplicateViewId),
            "expected DuplicateViewId when malformed sibling shares recovered id, got {err:?}"
        );

        // Bare-`\r` lines in malformed YAML must still recover the top-level `id`.
        let cr_malformed = format!("id: {}\r  : broken: [yaml\r", key.as_str());
        assert_eq!(
            recover_top_level_id(&cr_malformed),
            Some(key.clone()),
            "recover_top_level_id must split bare-CR lines cleanly"
        );

        // Quotes and flow brackets inside YAML plain scalars, as well as apostrophes
        // inside plain mapping keys preceding a block scalar, must NOT trap the
        // scanner in an open quote/flow state and swallow a subsequent top-level `id:`.
        for (label, malformed) in [
            (
                "space-preceded apostrophe in plain scalar",
                format!("title: Back to the '90s\nid: {}\nbad: [", key.as_str()),
            ),
            (
                "space-preceded double-quote in plain scalar",
                format!("title: Say \"hi\nid: {}\nbad: [", key.as_str()),
            ),
            (
                "mid-plain-scalar flow bracket",
                format!("title: Draft [v1\nid: {}\nbad: [", key.as_str()),
            ),
            (
                "apostrophe in plain mapping key before block scalar",
                format!("don't: |\n  note: \"unclosed\nid: {}\nbad: [", key.as_str()),
            ),
            (
                "plain mapping key with interior colon before block scalar",
                format!(
                    "ns:key: |\n  note: \"unclosed\nid: {}\nbad: [",
                    key.as_str()
                ),
            ),
            (
                "sequence block scalar containing unclosed quote",
                format!(
                    "items:\n  - |\n    note: \"unclosed\nid: {}\nbad: [",
                    key.as_str()
                ),
            ),
            (
                "multiline flow sequence with apostrophe continuation line",
                format!(
                    "items: [\n  Back to the\n  '90s\n]\nid: {}\nbad: [",
                    key.as_str()
                ),
            ),
            (
                "multiline flow mapping with quote continuation line",
                format!(
                    "opts: {{\n  title: Say\n  \"hi\n}}\nid: {}\nbad: [",
                    key.as_str()
                ),
            ),
            (
                "flow root mapping before syntax break",
                format!("{{id: {}, bad: [", key.as_str()),
            ),
        ] {
            assert_eq!(
                recover_top_level_id(&malformed),
                Some(key.clone()),
                "recover_top_level_id failed for {label}"
            );
        }

        // Negative cases: `id:` inside sequence-prefixed quoted strings, inside
        // plain-key-with-colon quoted strings, multiline plain `id:` continuation,
        // duplicate `id:`, or excessively deep nesting must NOT falsely recover.
        for (label, malformed) in [
            (
                "sequence-prefixed multiline quoted string containing id:",
                format!(
                    "items:\n- \"hello: world\nid: {}\nend\"\nbad: [",
                    key.as_str()
                ),
            ),
            (
                "sequence-prefixed quoted key with colon",
                format!(
                    "items:\n  - \"title: x\": \"hello\nid: {}\nend\"\nbad: [",
                    key.as_str()
                ),
            ),
            (
                "plain key with interior colon and multiline quoted value",
                format!("ns:key: \"hello\nid: {}\nend\"\nbad: [", key.as_str()),
            ),
            (
                "multiline plain scalar continuation on id:",
                format!("id: {}\n  extra_garbage\nbad: [", key.as_str()),
            ),
            (
                "duplicate top-level id:",
                format!("id: {}\nid: {}\nbad: [", key.as_str(), key.as_str()),
            ),
            (
                "deeply nested adversarial flow brackets (O(1) stack)",
                format!("{}id: {}", "[".repeat(5_000), key.as_str()),
            ),
        ] {
            assert_eq!(
                recover_top_level_id(&malformed),
                None,
                "recover_top_level_id must return None for {label}"
            );
        }

        // Bare-`\r` interior YAML and CRLF `nota` blocks must both parse and patch cleanly.
        for (label, doc) in [
            (
                "bare-CR YAML inside nota block",
                format!(
                    "```nota\nid: {}\rtype: table\rsource:\r  scope: space\n```\n",
                    key.as_str()
                ),
            ),
            (
                "CRLF nota block",
                format!(
                    "```nota\r\nid: {}\r\ntype: table\r\nsource:\r\n  scope: space\r\n```\r\n",
                    key.as_str()
                ),
            ),
        ] {
            let plan = super::patch_view_block(
                &doc,
                DocClass::UserDoc,
                &view_ref,
                &super::ViewBlockPatch {
                    source: Vec::new(),
                    common: vec![FieldEdit::Set {
                        key: "title".into(),
                        value: YamlValue::String("Patched Title".into()),
                    }],
                    options: Vec::new(),
                },
                &BTreeMap::new(),
            )
            .unwrap_or_else(|err| panic!("{label} must patch cleanly: {err:?}"));
            let patched = patch::apply(&doc, &plan).unwrap();
            assert!(
                patched.contains("Patched Title"),
                "{label}: patched output missing title: {patched:?}"
            );
        }
    }
}
