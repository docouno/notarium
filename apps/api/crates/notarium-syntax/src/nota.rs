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
    document::{ViewBlock, ViewState},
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

/// Effective view identity shared between pre-commit patching (`edit_note.view`)
/// and derived view compilation (`compile_views` / `notarium-projections`).
pub fn effective_view_id(block: &ViewBlock) -> Option<ViewKey> {
    block
        .id
        .clone()
        .or_else(|| recover_top_level_id(&block.raw_yaml))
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
    let header = frontmatter::analyze(source, class)?;
    let body = header.carrier.body;
    let markdown = crate::markdown::analyze(source, body)?;
    let parsed = analyze(source, body, &view.note, &markdown, false)?;
    let matching_ids = parsed
        .blocks
        .iter()
        .filter(|block| effective_view_id(block).as_ref() == Some(&view.key))
        .count();
    if matching_ids > 1 {
        return Err(DomainError::validation(ValidationReason::DuplicateViewId));
    }
    let (index, target) = parsed
        .blocks
        .iter()
        .enumerate()
        .find(|(_, block)| block.state == ViewState::Ready && block.id.as_ref() == Some(&view.key))
        .ok_or_else(invalid_view)?;
    let Some(YamlValue::Mapping(mut expected)) = target.config.clone() else {
        return Err(invalid_view());
    };
    let fence = markdown
        .fences
        .iter()
        .find(|fence| fence.span == target.span)
        .ok_or_else(invalid_view)?;
    if edits
        .common
        .iter()
        .any(|edit| matches!(edit.key(), "id" | "source" | "options"))
    {
        return Err(invalid_view());
    }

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
        apply_fields(&mut fields, group)?;
        if expected.contains_key(key) || !fields.is_empty() {
            nested_expected.push((key, fields));
        }
    }
    apply_fields(&mut expected, &edits.common)?;
    for (key, fields) in nested_expected {
        expected.insert(key.to_owned(), YamlValue::Mapping(fields));
    }
    let expected_value = YamlValue::Mapping(expected);
    spec::validate_view_config(&expected_value, &view.key, schema)?;

    let eol = crate::lines::detect_eol(target.span.slice(source)?);
    let physical = frontmatter::edit_nested_mapping(
        &fence.text,
        &edits.common,
        &[("source", &edits.source), ("options", &edits.options)],
        "\n",
    )?
    .into_iter()
    .map(|(span, text)| {
        let (span, replacement) = map_view_edit(fence, span, &text.replace('\n', eol))?;
        Ok((CarrierEditOrigin::Body, span, replacement))
    })
    .collect::<DomainResult<Vec<_>>>()?;
    let plan = patch::plan(source, body, physical)?;
    let changed = patch::apply(source, &plan)?;
    let changed_body = crate::carrier::Carrier::scan(&changed)?.body;
    let changed_markdown = crate::markdown::analyze(&changed, changed_body)?;
    let reparsed = analyze(&changed, changed_body, &view.note, &changed_markdown, false)?;
    if parsed.blocks.len() != reparsed.blocks.len()
        || parsed
            .blocks
            .iter()
            .zip(&reparsed.blocks)
            .enumerate()
            .any(|(i, (before, after))| {
                if i == index {
                    after.state != ViewState::Ready
                        || after.config.as_ref() != Some(&expected_value)
                } else {
                    before.raw_yaml != after.raw_yaml || before.state != after.state
                }
            })
    {
        return Err(invalid_view());
    }
    spec::compile_views(&reparsed.blocks, schema).get(&view.key)?;
    Ok(plan)
}

fn invalid_view() -> DomainError {
    DomainError::validation(ValidationReason::InvalidView)
}

fn apply_fields(fields: &mut BTreeMap<String, YamlValue>, edits: &[FieldEdit]) -> DomainResult<()> {
    let mut seen = BTreeSet::new();
    for edit in edits {
        authorize_field_key(edit.key())?;
        if edit.key().is_empty() || !seen.insert(edit.key()) {
            return Err(invalid_view());
        }
        match edit {
            FieldEdit::Set { key, value } => {
                value.validate_keys()?;
                fields.insert(key.clone(), value.clone());
            }
            FieldEdit::Unset { key } => {
                fields.remove(key);
            }
        }
    }
    Ok(())
}

fn map_view_edit(
    fence: &FencedBlock,
    span: ByteSpan,
    replacement: &str,
) -> DomainResult<(ByteSpan, String)> {
    if span.is_empty() {
        return map_insertion(fence, span, replacement);
    }
    let start = fence
        .lines
        .iter()
        .find(|(logical, _)| (logical.start()..logical.end()).contains(&span.start()))
        .map(|(logical, physical)| physical.start() + span.start() - logical.start())
        .ok_or_else(invalid_view)?;
    let (end_logical_end, mut end) = fence
        .lines
        .iter()
        .find(|(logical, _)| (logical.start() + 1..=logical.end()).contains(&span.end()))
        .map(|(logical, physical)| {
            (
                logical.end(),
                physical.start() + span.end() - logical.start(),
            )
        })
        .ok_or_else(invalid_view)?;
    if !fence.continuation_prefix.is_empty()
        && span.end() == end_logical_end
        && !replacement.ends_with(['\r', '\n'])
        && let Some(eol) = crate::lines::ending(&fence.text[..span.end()])
        && end >= start + eol.len()
    {
        end -= eol.len();
    }
    let mut mapped = String::new();
    for (index, line) in crate::lines::with_endings(replacement).enumerate() {
        if index > 0 {
            mapped.push_str(&fence.continuation_prefix);
        }
        mapped.push_str(line);
    }
    if replacement.ends_with(['\r', '\n']) && span.end() < end_logical_end {
        mapped.push_str(&fence.continuation_prefix);
    }
    Ok((ByteSpan::new(start, end)?, mapped))
}
fn diagnostic(reason: ValidationReason) -> Diagnostic {
    Diagnostic {
        reason,
        location: None,
    }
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
            uncertain = true;
        } else {
            match yaml::parse(&fence.text) {
                Ok(YamlValue::Mapping(fields)) => {
                    match fields.get("id") {
                        Some(YamlValue::String(value)) => match ViewKey::parse(value) {
                            Ok(id) => {
                                block.id = Some(id);
                                block.state = ViewState::Ready;
                            }
                            Err(_) => block
                                .diagnostics
                                .push(diagnostic(ValidationReason::InvalidView)),
                        },
                        Some(_) => block
                            .diagnostics
                            .push(diagnostic(ValidationReason::InvalidView)),
                        None => block
                            .diagnostics
                            .push(diagnostic(ValidationReason::InvalidView)),
                    }
                    block.config = Some(YamlValue::Mapping(fields));
                }
                _ => {
                    block
                        .diagnostics
                        .push(diagnostic(ValidationReason::InvalidView));
                    uncertain = true;
                }
            }
        }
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
                            map_insertion(fence, span, &text.replace('\n', eol))?;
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
/// Only a unique top-level scalar identity is accepted, and this never
/// certifies the rest of the authored block as parseable.
pub fn recover_top_level_id(raw: &str) -> Option<ViewKey> {
    let mut root: Option<usize> = None;
    let mut found: Option<ViewKey> = None;
    let mut block_scalar_indent: Option<usize> = None;
    let mut open_quote: Option<char> = None;
    let mut flow_depth: usize = 0;

    for raw_line in crate::lines::with_endings(raw) {
        let line = crate::lines::strip_ending(raw_line);
        let trimmed_spaces = line.trim_start_matches(' ');
        let indent = line.len() - trimmed_spaces.len();
        let trimmed = trimmed_spaces.trim_end_matches([' ', '\t']);

        // Stop at YAML document end or a subsequent document header once content started.
        if open_quote.is_none() && block_scalar_indent.is_none() && flow_depth == 0 {
            if trimmed == "..." {
                break;
            }
            if trimmed == "---" {
                if root.is_some() {
                    break;
                }
                continue;
            }
        }

        if let Some(parent_indent) = block_scalar_indent {
            if trimmed.is_empty() || indent > parent_indent {
                continue;
            }
            block_scalar_indent = None;
            // Re-check document boundary after exiting a block scalar.
            if trimmed == "..." || trimmed == "---" {
                break;
            }
        }

        if open_quote.is_some() || flow_depth > 0 {
            advance_yaml_inline_state(line, &mut open_quote, &mut flow_depth);
            continue;
        }

        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }

        let root_indent = match root {
            Some(r) => r,
            None => {
                if trimmed_spaces.starts_with(['[', '{', '|', '>'])
                    || trimmed_spaces.starts_with("- ")
                    || trimmed == "-"
                {
                    return None;
                }
                root = Some(indent);
                indent
            }
        };

        // Lines indented deeper than root belong to a nested value; still track
        // multiline quotes/flow/block scalars so an inner `id:` cannot masquerade
        // as a top-level key when its continuation starts at column `root_indent`.
        if indent != root_indent
            || !line
                .as_bytes()
                .get(..root_indent)
                .is_some_and(|prefix| prefix.iter().all(|&byte| byte == b' '))
        {
            if let Some((_, rest)) = split_yaml_mapping_colon(trimmed_spaces) {
                if starts_block_scalar(rest) {
                    block_scalar_indent = Some(indent);
                } else {
                    advance_yaml_inline_state(rest, &mut open_quote, &mut flow_depth);
                }
            } else {
                advance_yaml_inline_state(trimmed_spaces, &mut open_quote, &mut flow_depth);
            }
            continue;
        }

        let Some(at_root) = line.get(root_indent..) else {
            continue;
        };
        if at_root.starts_with(char::is_whitespace) {
            continue;
        }
        let Some((key, rest)) = split_yaml_mapping_colon(at_root) else {
            advance_yaml_inline_state(at_root, &mut open_quote, &mut flow_depth);
            continue;
        };

        let is_id_key = matches!(key.trim_end(), "id" | "\"id\"" | "'id'");
        if starts_block_scalar(rest) {
            if is_id_key {
                // Multiline block-scalar `id:` is not recovered as a simple scalar.
                return None;
            }
            block_scalar_indent = Some(root_indent);
            continue;
        }
        advance_yaml_inline_state(rest, &mut open_quote, &mut flow_depth);
        if !is_id_key {
            continue;
        }
        if open_quote.is_some() || flow_depth > 0 || found.is_some() {
            return None;
        }
        let YamlValue::Mapping(fields) = yaml::parse(at_root).ok()? else {
            return None;
        };
        let YamlValue::String(value) = fields.get("id")? else {
            return None;
        };
        found = Some(ViewKey::parse(value).ok()?);
    }
    found
}

fn starts_block_scalar(rest: &str) -> bool {
    let trimmed = rest.trim_start_matches([' ', '\t']);
    let Some(indicator) = trimmed.chars().next() else {
        return false;
    };
    if indicator != '|' && indicator != '>' {
        return false;
    }
    let after = &trimmed[1..];
    let after = after
        .split_once('#')
        .map_or(after, |(before, _)| before)
        .trim();
    after
        .bytes()
        .all(|b| matches!(b, b'+' | b'-' | b'1'..=b'9'))
}

fn split_yaml_mapping_colon(text: &str) -> Option<(&str, &str)> {
    let mut quote: Option<char> = None;
    let mut prev: Option<char> = None;
    let mut chars = text.char_indices().peekable();
    while let Some((idx, ch)) = chars.next() {
        if let Some(q) = quote {
            if q == '"' {
                if ch == '\\' {
                    prev = chars.next().map(|(_, c)| c).or(Some(ch));
                    continue;
                } else if ch == '"' {
                    quote = None;
                }
            } else if ch == '\'' {
                if chars.peek().is_some_and(|(_, next)| *next == '\'') {
                    let _ = chars.next();
                    prev = Some('\'');
                    continue;
                } else {
                    quote = None;
                }
            }
            prev = Some(ch);
            continue;
        }
        match ch {
            '"' | '\'' if prev.is_none() => quote = Some(ch),
            '#' if prev.is_none_or(|c| c == ' ' || c == '\t') => return None,
            ':' => return Some((&text[..idx], &text[idx + 1..])),
            _ => {}
        }
        prev = Some(ch);
    }
    None
}

fn advance_yaml_inline_state(text: &str, open_quote: &mut Option<char>, flow_depth: &mut usize) {
    let mut prev: Option<char> = None;
    let mut at_node_start = open_quote.is_none();
    let mut chars = text.chars().peekable();
    while let Some(ch) = chars.next() {
        if let Some(quote) = *open_quote {
            if quote == '"' {
                if ch == '\\' {
                    prev = chars.next().or(Some(ch));
                    continue;
                } else if ch == '"' {
                    *open_quote = None;
                    at_node_start = false;
                }
            } else if ch == '\'' {
                if chars.peek() == Some(&'\'') {
                    let _ = chars.next();
                    prev = Some('\'');
                    continue;
                } else {
                    *open_quote = None;
                    at_node_start = false;
                }
            }
            prev = Some(ch);
            continue;
        }
        if ch == '#' && prev.is_none_or(|c| c == ' ' || c == '\t') {
            break;
        }
        if *flow_depth == 0 {
            if at_node_start {
                match ch {
                    ' ' | '\t' => {}
                    '-' if chars.peek().is_none_or(|&next| next == ' ' || next == '\t') => {}
                    '"' | '\'' => {
                        *open_quote = Some(ch);
                        at_node_start = false;
                    }
                    '[' | '{' => {
                        *flow_depth = flow_depth.saturating_add(1);
                        at_node_start = true;
                    }
                    _ => at_node_start = false,
                }
            }
        } else {
            match ch {
                ' ' | '\t' => {}
                ',' => at_node_start = true,
                ':' if chars.peek().is_none_or(|&next| {
                    matches!(next, ' ' | '\t' | ',' | '[' | '{' | ']' | '}' | '"' | '\'')
                }) =>
                {
                    at_node_start = true;
                }
                '"' | '\'' if at_node_start => {
                    *open_quote = Some(ch);
                    at_node_start = false;
                }
                '[' | '{' if at_node_start => {
                    *flow_depth = flow_depth.saturating_add(1);
                    at_node_start = true;
                }
                ']' | '}' => {
                    *flow_depth = flow_depth.saturating_sub(1);
                    at_node_start = false;
                }
                _ => at_node_start = false,
            }
        }
        prev = Some(ch);
    }
}

fn map_insertion(
    fence: &FencedBlock,
    span: ByteSpan,
    text: &str,
) -> DomainResult<(ByteSpan, String)> {
    use notarium_core::{DomainError, error::ValidationReason};
    if !span.is_empty() {
        return Err(DomainError::validation(ValidationReason::InvalidView));
    }
    let position = span.start();
    // Within content, anchor to the character on the right of the insertion.
    // A gap between fragments contains a physical quote/list prefix which must
    // stay before the inserted inline YAML, never in the middle of its value.
    if position < fence.text.len() {
        if text.contains(['\r', '\n']) {
            if position > 0 && fence.text[..position].ends_with(['\r', '\n']) {
                if !text.ends_with(['\r', '\n']) {
                    return Err(DomainError::validation(ValidationReason::InvalidView));
                }
                for (logical, physical) in &fence.lines {
                    if position == logical.end() {
                        let offset = physical.end();
                        let replacement = crate::lines::with_endings(text)
                            .map(|line| format!("{}{line}", fence.continuation_prefix))
                            .collect();
                        return Ok((ByteSpan::new(offset, offset)?, replacement));
                    }
                }
                return Err(DomainError::validation(ValidationReason::InvalidView));
            }
            if text.ends_with(['\r', '\n']) {
                return Err(DomainError::validation(ValidationReason::InvalidView));
            }
            for (logical, physical) in &fence.lines {
                if position >= logical.start() && position < logical.end() {
                    let offset = physical.start() + position - logical.start();
                    let mut replacement = String::new();
                    for (index, line) in crate::lines::with_endings(text).enumerate() {
                        if index > 0 {
                            replacement.push_str(&fence.continuation_prefix);
                        }
                        replacement.push_str(line);
                    }
                    return Ok((ByteSpan::new(offset, offset)?, replacement));
                }
            }
            return Err(DomainError::validation(ValidationReason::InvalidView));
        }
        for (logical, physical) in &fence.lines {
            if position >= logical.start() && position < logical.end() {
                let offset = physical.start() + position - logical.start();
                return Ok((ByteSpan::new(offset, offset)?, text.to_owned()));
            }
        }
        return Err(DomainError::validation(ValidationReason::InvalidView));
    }
    for (logical, physical) in &fence.lines {
        if position == logical.end() {
            let offset = physical.start() + position - logical.start();
            let is_line_start = position == 0 || fence.text[..position].ends_with(['\r', '\n']);
            let mut replacement = String::new();
            for (index, line) in crate::lines::with_endings(text).enumerate() {
                if is_line_start || index > 0 {
                    replacement.push_str(&fence.continuation_prefix);
                }
                replacement.push_str(line);
            }
            return Ok((ByteSpan::new(offset, offset)?, replacement));
        }
    }
    // An empty closed block has no content lines; insert before the closing prefix.
    if !fence.text.is_empty() || position != 0 {
        return Err(DomainError::validation(ValidationReason::InvalidView));
    }
    let offset = fence.closing_start;
    let replacement = crate::lines::with_endings(text)
        .map(|line| format!("{}{line}", fence.continuation_prefix))
        .collect();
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
        ] {
            assert_eq!(
                recover_top_level_id(&malformed),
                Some(key.clone()),
                "recover_top_level_id failed for {label}"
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
