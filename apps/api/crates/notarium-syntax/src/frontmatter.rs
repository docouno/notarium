//! Concrete byte ranges are independent of the semantic YAML parser's character offsets.
use crate::{
    carrier::{BlockScalar, Carrier},
    patch, yaml,
};
use notarium_core::{
    DomainError, DomainResult,
    classes::{DocClass, VAULT_IDENTITY_FIELD, authorize_field_key},
    error::ValidationReason,
    ids::NoteId,
    patch::{CarrierEditOrigin, CarrierPatchPlan},
    span::ByteSpan,
    value::YamlValue,
};
use std::collections::{BTreeMap, BTreeSet};

#[derive(Clone, Debug)]
pub enum FieldEdit {
    Set { key: String, value: YamlValue },
    Unset { key: String },
}
impl FieldEdit {
    pub fn key(&self) -> &str {
        match self {
            Self::Set { key, .. } | Self::Unset { key } => key,
        }
    }
}
#[derive(Clone, Debug)]
pub struct HeaderAnalysis {
    pub carrier: Carrier,
    pub fields: Option<BTreeMap<String, YamlValue>>,
    pub writable: bool,
    pub diagnostic: Option<ValidationReason>,
}
#[derive(Clone, Debug)]
struct Entry {
    key: String,
    prefix: ByteSpan,
    values: Vec<ByteSpan>,
    /// Deletable syntax nodes; comments/whitespace between them remain authored
    /// trivia. Block-scalar tails include value data, including literal '#'.
    erase: Vec<ByteSpan>,
}
#[derive(Clone, Debug)]
struct MappingCst {
    entries: Vec<Entry>,
    commas: Vec<ByteSpan>,
    flow_close: Option<usize>,
    indent: usize,
    has_tokens: bool,
}
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Kind {
    Scalar,
    Indicator,
    Property,
    Colon,
    Open,
    Close,
    Comma,
}
#[derive(Clone, Debug)]
struct Token {
    kind: Kind,
    span: ByteSpan,
    depth: usize,
    tail: Option<ByteSpan>,
}

fn failure(reason: ValidationReason) -> DomainError {
    DomainError::validation(reason)
}
fn span(a: usize, b: usize) -> DomainResult<ByteSpan> {
    ByteSpan::new(a, b)
}
fn line_start(source: &str, offset: usize) -> usize {
    source[..offset].rfind(['\r', '\n']).map_or(0, |i| i + 1)
}
fn leading(source: &str, offset: usize) -> Option<usize> {
    let start = line_start(source, offset);
    source[start..offset]
        .bytes()
        .all(|b| b == b' ')
        .then_some(offset - start)
}

/// A block scalar belongs to the preceding mapping key or sequence entry. Its
/// marker may be on a later line, so the marker's own column is not the parent
/// indentation. Properties such as `!!str` do not change that relationship.
fn scalar_parent_indent(source: &str, tokens: &[Token]) -> usize {
    let Some(index) = tokens.iter().rposition(|t| t.kind != Kind::Property) else {
        return 0;
    };
    let token = &tokens[index];
    let owner = if token.kind == Kind::Colon && index > 0 {
        &tokens[index - 1]
    } else {
        token
    };
    owner.span.start() - line_start(source, owner.span.start())
}

/// Scan only value-data lines. A dedented comment ends a scalar even when it is
/// still indented farther than the parent node. Empty lines belong to the scalar;
/// semantic validation has already checked their indentation and chomping rules.
fn scalar_tail_end(source: &str, start: usize, marker: &str, parent: usize) -> usize {
    let mut scalar = BlockScalar::new(parent, marker);
    let mut end = start;
    for line in crate::lines::with_endings(&source[start..]) {
        if !scalar.contains_line(line) {
            break;
        }
        end += line.len();
    }
    end
}

/// Token boundaries only, not a second YAML value parser. Byte scanning never uses
/// saphyr markers. Comments are trivia, while block-scalar contents are value data.
fn tokens(source: &str) -> DomainResult<Vec<Token>> {
    let bytes = source.as_bytes();
    let mut i = 0;
    let mut depth = 0usize;
    let mut result = Vec::new();
    let mut plain_parent = None;
    let mut flow_plain = false;
    while i < bytes.len() {
        let b = bytes[i];
        if b.is_ascii_whitespace() {
            i += 1;
            continue;
        }
        if b == b'#' {
            while i < bytes.len() && !matches!(bytes[i], b'\r' | b'\n') {
                i += 1;
            }
            continue;
        }
        let start = i;
        let continuing = depth > 0 && flow_plain
            || depth == 0
                && plain_parent.is_some_and(|parent| {
                    leading(source, start).is_some_and(|indent| indent > parent)
                });
        if depth == 0 && leading(source, start).is_some() && !continuing {
            plain_parent = None;
        }
        let mut plain_token = false;
        let kind = match b {
            b'-' | b'?'
                if !continuing
                    && depth == 0
                    && bytes.get(i + 1).is_none_or(u8::is_ascii_whitespace) =>
            {
                i += 1;
                Kind::Indicator
            }
            b'!' if !continuing => {
                // Tags are node properties, not part of a plain scalar. Per
                // YAML 1.2, verbatim tags (`!<...>`) end at `>`, while
                // shorthand tags stop at whitespace or flow indicators
                // (`, [ ] { }`) so compact flow values like `{ a: !!str}` keep
                // their closing delimiters balanced.
                if bytes.get(i + 1) == Some(&b'<') {
                    i += 2;
                    while i < bytes.len() && !bytes[i].is_ascii_whitespace() && bytes[i] != b'>' {
                        i += 1;
                    }
                    if bytes.get(i) == Some(&b'>') {
                        i += 1;
                    }
                } else {
                    while i < bytes.len()
                        && !bytes[i].is_ascii_whitespace()
                        && !matches!(bytes[i], b',' | b'[' | b']' | b'{' | b'}')
                    {
                        i += 1;
                    }
                }
                Kind::Property
            }
            b'{' | b'[' if !continuing || depth > 0 => {
                depth += 1;
                i += 1;
                Kind::Open
            }
            b'}' | b']' if !continuing || depth > 0 => {
                if depth == 0 {
                    return Err(failure(ValidationReason::InvalidYaml));
                }
                depth -= 1;
                i += 1;
                Kind::Close
            }
            b',' if !continuing || depth > 0 => {
                i += 1;
                Kind::Comma
            }
            b':' if !continuing
                || bytes.get(i + 1).is_none_or(|b| {
                    b.is_ascii_whitespace()
                        || depth > 0 && matches!(b, b',' | b'[' | b']' | b'{' | b'}')
                }) =>
            {
                i += 1;
                Kind::Colon
            }
            b'\'' | b'"' if !continuing => {
                let quote = b;
                i += 1;
                let mut closed = false;
                while i < bytes.len() {
                    if quote == b'"' && bytes[i] == b'\\' {
                        i = (i + 2).min(bytes.len());
                        continue;
                    }
                    if bytes[i] == quote {
                        if quote == b'\'' && bytes.get(i + 1) == Some(&quote) {
                            i += 2;
                            continue;
                        }
                        i += 1;
                        closed = true;
                        break;
                    }
                    i += 1;
                }
                if !closed {
                    return Err(failure(ValidationReason::InvalidYaml));
                }
                Kind::Scalar
            }
            b'|' | b'>' if depth == 0 && !continuing => {
                let end_line = i + crate::lines::with_endings(&source[i..])
                    .next()
                    .map_or(0, str::len);
                while i < end_line && !bytes[i].is_ascii_whitespace() && bytes[i] != b'#' {
                    i += 1;
                }
                let marker_end = i;
                let parent_indent = scalar_parent_indent(source, &result);
                let end =
                    scalar_tail_end(source, end_line, &source[start..marker_end], parent_indent);
                result.push(Token {
                    kind: Kind::Scalar,
                    span: span(start, marker_end)?,
                    depth,
                    tail: Some(span(end_line, end)?),
                });
                plain_parent = None;
                i = end;
                continue;
            }
            _ => {
                plain_token = true;
                while i < bytes.len() {
                    let ch = bytes[i];
                    if matches!(ch, b'\n' | b'\r')
                        || (depth > 0 && matches!(ch, b',' | b'[' | b']' | b'{' | b'}'))
                        || ch == b':'
                            && bytes.get(i + 1).is_none_or(|b| {
                                b.is_ascii_whitespace()
                                    || depth > 0 && matches!(b, b',' | b'[' | b']' | b'{' | b'}')
                            })
                        || ch == b'#' && (i == start || bytes[i - 1].is_ascii_whitespace())
                    {
                        break;
                    }
                    i += 1;
                }
                if i == start {
                    return Err(failure(ValidationReason::InvalidYaml));
                }
                Kind::Scalar
            }
        };
        let mut end = i;
        if kind == Kind::Scalar {
            while end > start && bytes[end - 1].is_ascii_whitespace() {
                end -= 1;
            }
        }
        if plain_token && depth == 0 {
            if !continuing {
                plain_parent = Some(scalar_parent_indent(source, &result));
            }
        } else if kind != Kind::Property {
            plain_parent = None;
        }
        flow_plain = depth > 0 && plain_token;
        result.push(Token {
            kind,
            span: span(start, end)?,
            depth: if kind == Kind::Open { depth - 1 } else { depth },
            tail: None,
        });
    }
    if depth != 0 {
        return Err(failure(ValidationReason::InvalidYaml));
    }
    Ok(result)
}

fn cst(source: &str) -> DomainResult<MappingCst> {
    let ts = tokens(source)?;
    if ts.is_empty() {
        return Ok(MappingCst {
            entries: vec![],
            commas: vec![],
            flow_close: None,
            indent: 0,
            has_tokens: false,
        });
    }
    if ts[0].kind == Kind::Property {
        return Err(failure(ValidationReason::FmNotWritable));
    }
    let flow = ts[0].kind == Kind::Open && ts[0].span.slice(source)? == "{";
    let indent = ts
        .iter()
        .filter(|t| t.depth == 0 && t.kind == Kind::Scalar)
        .filter_map(|t| leading(source, t.span.start()))
        .min()
        .unwrap_or(0);
    let level = usize::from(flow);
    let mut starts = Vec::new();
    for (index, pair) in ts.windows(2).enumerate() {
        if pair[0].kind == Kind::Scalar
            && pair[0].depth == level
            && pair[1].kind == Kind::Colon
            && pair[1].depth == level
            && (flow || leading(source, pair[0].span.start()) == Some(indent))
        {
            let raw = pair[0].span.slice(source)?;
            if !flow && (raw.starts_with("- ") || raw.starts_with("? ")) {
                continue;
            }
            let YamlValue::String(key) = yaml::parse(raw)? else {
                return Err(failure(ValidationReason::FmNotWritable));
            };
            starts.push((index, key));
        }
    }
    // Reject explicit `?` keys, tagged keys, or non-standard prefix tokens
    // preceding a key so surgical splices never corrupt YAML or surface
    // `InvalidYaml` on valid inputs that are not safely writable.
    if !flow {
        if !starts.is_empty() && starts[0].0 != 0 {
            return Err(failure(ValidationReason::FmNotWritable));
        }
        for t in &ts {
            if t.depth == 0
                && leading(source, t.span.start()).is_some_and(|col| col <= indent)
                && (t.kind == Kind::Property
                    || (t.kind == Kind::Indicator && t.span.slice(source)? == "?"))
            {
                return Err(failure(ValidationReason::FmNotWritable));
            }
        }
    } else if !starts.is_empty()
        && (starts[0].0 != 1
            || starts[1..]
                .iter()
                .any(|&(idx, _)| !(ts[idx - 1].kind == Kind::Comma && ts[idx - 1].depth == level)))
    {
        return Err(failure(ValidationReason::FmNotWritable));
    }
    let commas: Vec<_> = ts
        .iter()
        .filter(|t| flow && t.kind == Kind::Comma && t.depth == level)
        .map(|t| t.span)
        .collect();
    let flow_close = if flow {
        ts.iter()
            .rev()
            .find(|t| t.kind == Kind::Close && t.depth == 0)
            .map(|t| t.span.start())
    } else {
        None
    };
    if flow && flow_close.is_none() {
        return Err(failure(ValidationReason::InvalidYaml));
    }
    let mut entries = Vec::new();
    for (position, (index, key)) in starts.iter().enumerate() {
        let key_token = &ts[*index];
        let colon = &ts[index + 1];
        let stop = starts.get(position + 1).map_or(ts.len(), |(i, _)| *i);
        let value_tokens: Vec<_> = ts[index + 2..stop]
            .iter()
            .take_while(|t| {
                !(flow && t.depth < level) && !(flow && t.kind == Kind::Comma && t.depth == level)
            })
            .collect();
        let value_start = value_tokens
            .first()
            .map_or(colon.span.end(), |t| t.span.start());
        let mut values = Vec::new();
        if let Some(first) = value_tokens.first() {
            let direct_scalar = value_tokens
                .iter()
                .take_while(|t| t.kind == Kind::Property)
                .count();
            if let Some(scalar) = value_tokens.get(direct_scalar).filter(|t| t.tail.is_some()) {
                // Scalar properties and marker comments are authored separately.
                // Replace the first syntax token and erase the remaining nodes,
                // leaving all intervening comment/whitespace trivia untouched.
                values.extend(value_tokens[..=direct_scalar].iter().map(|t| t.span));
                let tail = scalar.tail.expect("block scalar");
                if !tail.is_empty() {
                    values.push(tail);
                }
            } else {
                let last = value_tokens.last().expect("nonempty values");
                let mut end = last.tail.map_or(last.span.end(), ByteSpan::end);
                // The final line break also separates this subtree from the next
                // key or the closing carrier fence. Keep that separator when a
                // collection (or tagged scalar) is replaced with a single token.
                if last.tail.is_some() {
                    end -= crate::lines::ending(&source[..end]).map_or(0, str::len);
                }
                values.push(span(first.span.start(), end)?);
            }
        } else {
            values.push(span(value_start, value_start)?);
        }
        entries.push(Entry {
            key: key.clone(),
            prefix: span(key_token.span.start(), colon.span.end())?,
            values,
            erase: value_tokens
                .iter()
                .flat_map(|token| std::iter::once(token.span).chain(token.tail))
                .collect(),
        });
    }
    Ok(MappingCst {
        entries,
        commas,
        flow_close,
        indent,
        has_tokens: true,
    })
}

/// Bound the decoded shape of newly authored metadata separately from
/// the YAML byte limit. Historical reads still return the complete mapping.
pub fn validate_field_budget(fields: Option<&BTreeMap<String, YamlValue>>) -> DomainResult<()> {
    const MAX_FIELD_NODES: usize = 8192;

    // The parser already bounds depth and source bytes. Include each key,
    // scalar and collection, including the root mapping itself.
    fn mapping_nodes(fields: &BTreeMap<String, YamlValue>) -> usize {
        1 + fields.len() + fields.values().map(nodes).sum::<usize>()
    }
    fn nodes(value: &YamlValue) -> usize {
        match value {
            YamlValue::Mapping(fields) => mapping_nodes(fields),
            YamlValue::Sequence(items) => 1 + items.iter().map(nodes).sum::<usize>(),
            _ => 1,
        }
    }

    if fields.is_some_and(|fields| mapping_nodes(fields) > MAX_FIELD_NODES) {
        return Err(failure(ValidationReason::BudgetExceeded));
    }
    Ok(())
}

pub fn analyze(source: &str, expected: DocClass) -> DomainResult<HeaderAnalysis> {
    crate::unicode::validate_content(source)?;
    analyze_scanned(source, expected, Carrier::scan(source)?)
}

/// Authorize changes to protected fields and return the resulting header.
/// Only a room may extend an opaque header with its generated body separator.
pub fn analyze_edit(
    before: &str,
    after: &str,
    expected: DocClass,
    allow_room_separator: bool,
) -> DomainResult<HeaderAnalysis> {
    let old = analyze(before, expected)?;
    crate::unicode::validate_content(after)?;
    let carrier = Carrier::scan(after)?;
    if old.carrier.bom_end == carrier.bom_end
        && old.carrier.header.is_some() == carrier.header.is_some()
        && before[..old.carrier.body.start()] == after[..carrier.body.start()]
    {
        return Ok(HeaderAnalysis { carrier, ..old });
    }
    let new = analyze_scanned(after, expected, carrier)?;
    if let (Some(old_map), Some(new_map)) = (&old.fields, &new.fields) {
        for key in old_map.keys().chain(new_map.keys()) {
            if old_map.get(key) != new_map.get(key) {
                authorize_field_key(key)?;
            }
        }
    } else if !allow_room_separator
        || !crate::live::is_room_separator_extension(before, after, &old.carrier, &new.carrier)
    {
        return Err(failure(ValidationReason::FmNotWritable));
    }
    Ok(new)
}

fn analyze_scanned(
    source: &str,
    expected: DocClass,
    carrier: Carrier,
) -> DomainResult<HeaderAnalysis> {
    let Some(range) = carrier.yaml else {
        if expected == DocClass::EncryptedNote {
            return Err(failure(ValidationReason::ClassMismatch));
        }
        return Ok(HeaderAnalysis {
            carrier,
            fields: Some(BTreeMap::new()),
            writable: true,
            diagnostic: None,
        });
    };
    let raw = range.slice(source)?;
    let tree = yaml::parse(raw);
    if matches!(&tree, Err(DomainError::ValidationFailed { diagnostic }) if diagnostic.reason == ValidationReason::ForbiddenKey)
    {
        return Err(failure(ValidationReason::ForbiddenKey));
    }
    let fields = match &tree {
        Ok(YamlValue::Mapping(fields)) => Some(fields.clone()),
        Ok(YamlValue::Null) => Some(BTreeMap::new()),
        _ => None,
    };
    if let Some(fields) = &fields {
        check_class(fields.get("class"), expected)?;
    } else {
        // Opaque ordinary headers remain editable in their body only. Class evidence
        // must still be unambiguous, independently of unrelated field diagnostics.
        let class = yaml::class_declaration(raw)?;
        check_class(class.as_ref(), expected)?;
    }
    let writable = fields.is_some();
    let diagnostic = if writable {
        None
    } else {
        Some(match tree.err() {
            Some(DomainError::ValidationFailed { diagnostic }) => diagnostic.reason,
            _ => ValidationReason::FmNotWritable,
        })
    };
    Ok(HeaderAnalysis {
        carrier,
        fields,
        writable,
        diagnostic,
    })
}
fn class_value(value: Option<&YamlValue>) -> DomainResult<Option<DocClass>> {
    let declared = match value {
        None => return Ok(None),
        Some(YamlValue::String(name)) => match name.as_str() {
            "user-doc" => DocClass::UserDoc,
            "encrypted-note" => DocClass::EncryptedNote,
            "agent-memory" => DocClass::AgentMemory,
            "skill" => DocClass::Skill,
            "profile" => DocClass::Profile,
            _ => return Err(failure(ValidationReason::ClassMismatch)),
        },
        _ => return Err(failure(ValidationReason::AmbiguousClass)),
    };
    Ok(Some(declared))
}

/// Read the declared class of an untrusted archive carrier using the same
/// class evidence as normal frontmatter validation.
pub fn declared_class(source: &str) -> DomainResult<DocClass> {
    let carrier = Carrier::scan(source)?;
    let Some(range) = carrier.yaml else {
        return Ok(DocClass::UserDoc);
    };
    let declared = yaml::class_declaration(range.slice(source)?)?;
    Ok(class_value(declared.as_ref())?.unwrap_or(DocClass::UserDoc))
}

fn check_class(value: Option<&YamlValue>, expected: DocClass) -> DomainResult<()> {
    if class_value(value)?.map_or(expected != DocClass::EncryptedNote, |class| {
        class == expected
    }) {
        Ok(())
    } else {
        Err(failure(ValidationReason::ClassMismatch))
    }
}

fn vault_class(class: DocClass) -> DomainResult<DocClass> {
    match class {
        DocClass::UserDoc | DocClass::EncryptedNote => Ok(class),
        _ => Err(failure(ValidationReason::ClassMismatch)),
    }
}

/// Read the asserted identity of an untrusted file. It carries no authority
/// until an authenticated vault reconciler validates the current binding.
pub fn read_vault_identity(source: &str) -> DomainResult<(DocClass, Option<NoteId>)> {
    crate::unicode::validate_content(source)?;
    let carrier = Carrier::scan(source)?;
    let Some(range) = carrier.yaml else {
        return Ok((DocClass::UserDoc, None));
    };
    let fields = match yaml::parse(range.slice(source)?)? {
        YamlValue::Null => return Ok((DocClass::UserDoc, None)),
        YamlValue::Mapping(fields) => fields,
        _ => return Err(failure(ValidationReason::FmNotWritable)),
    };
    let class = vault_class(class_value(fields.get("class"))?.unwrap_or(DocClass::UserDoc))?;
    let identity = match fields.get(VAULT_IDENTITY_FIELD) {
        Some(YamlValue::String(value)) => Some(NoteId::parse(value)?),
        Some(_) => return Err(failure(ValidationReason::InvalidId)),
        None => None,
    };
    Ok((class, identity))
}

/// Update the filesystem identity only. All unrelated source bytes are reused.
pub fn patch_vault_identity(
    source: &str,
    class: DocClass,
    note: &NoteId,
) -> DomainResult<CarrierPatchPlan> {
    patch_frontmatter_impl(
        source,
        vault_class(class)?,
        &[vault_identity_edit(note)],
        true,
    )
}

fn vault_identity_edit(note: &NoteId) -> FieldEdit {
    FieldEdit::Set {
        key: VAULT_IDENTITY_FIELD.into(),
        value: YamlValue::String(note.as_str().into()),
    }
}

/// A bound edit uses the on-disk identity for routing. Restore the dedicated
/// field to its previous canonical value without rewriting other fields.
pub fn restore_vault_identity(
    source: &str,
    canonical: &str,
    class: DocClass,
    note: &NoteId,
) -> DomainResult<String> {
    let class = vault_class(class)?;
    let canonical_header = analyze(canonical, class)?;
    if canonical_header.carrier.header.is_none() {
        return strip_vault_identity(source, class);
    }
    let observed_header = analyze(source, class)?;
    let projected_id = YamlValue::String(note.as_str().into());
    if observed_header
        .fields
        .as_ref()
        .and_then(|fields| fields.get(VAULT_IDENTITY_FIELD))
        == Some(&projected_id)
        && canonical_header
            .fields
            .as_ref()
            .is_some_and(|fields| fields.get(VAULT_IDENTITY_FIELD) != Some(&projected_id))
    {
        // Reuse the exact canonical header when the editor kept its projection.
        let carrier = &canonical_header.carrier;
        let header = &canonical[..carrier.body.start()];
        let plan = patch_frontmatter_header(header, class, carrier, &[vault_identity_edit(note)])?;
        let projected = patch::apply(header, &plan)?;
        if projected == source[..observed_header.carrier.body.start()] {
            let body = observed_header.carrier.body.slice(source)?;
            let size = header.len() + body.len();
            if size > notarium_core::document::MAX_BLOB_BYTES {
                return Err(failure(ValidationReason::InvalidRange));
            }
            let mut restored = String::with_capacity(size);
            restored.push_str(header);
            restored.push_str(body);
            if class == DocClass::EncryptedNote {
                // The observed body is new input and still needs full validation.
                crate::encrypted::validate(&restored)?;
            }
            return Ok(restored);
        }
    }
    let canonical_fields = canonical_header
        .fields
        .as_ref()
        .ok_or_else(|| failure(ValidationReason::FmNotWritable))?;
    rewrite_vault_identity(
        source,
        class,
        canonical_fields.get(VAULT_IDENTITY_FIELD),
        false,
    )
}

/// The writer receives the claimed identity separately from the imported data.
pub fn strip_vault_identity(source: &str, class: DocClass) -> DomainResult<String> {
    rewrite_vault_identity(source, vault_class(class)?, None, true)
}

/// Remove only the projected vault identity while keeping an otherwise empty
/// frontmatter block intact for base-digest matching against older revisions.
pub fn strip_vault_identity_keeping_header(source: &str, class: DocClass) -> DomainResult<String> {
    rewrite_vault_identity(source, vault_class(class)?, None, false)
}

fn rewrite_vault_identity(
    source: &str,
    class: DocClass,
    value: Option<&YamlValue>,
    drop_empty_header: bool,
) -> DomainResult<String> {
    let edit = match value {
        Some(value) => FieldEdit::Set {
            key: VAULT_IDENTITY_FIELD.into(),
            value: value.clone(),
        },
        None => FieldEdit::Unset {
            key: VAULT_IDENTITY_FIELD.into(),
        },
    };
    let plan = patch_frontmatter_impl(source, class, &[edit], true)?;
    if plan.edits.is_empty() {
        return Ok(source.to_owned());
    }
    let mut changed = patch::apply(source, &plan)?;
    if drop_empty_header {
        let carrier = Carrier::scan(&changed)?;
        if let Some(yaml) = carrier.yaml
            && yaml.slice(&changed)?.trim().is_empty()
        {
            // Keep the delimiters if dropping them would turn a Markdown
            // rule into YAML or consume a leading body character as a BOM.
            let body = carrier.body.slice(&changed)?;
            if Carrier::scan(body).is_ok_and(|parsed| parsed.body.start() == 0) {
                changed.replace_range(carrier.bom_end..carrier.body.start(), "");
            } else {
                changed.replace_range(yaml.start()..yaml.end(), "");
            }
        }
    }
    Ok(changed)
}

/// Used for frontmatter and closed nota mappings. Returns original-source coordinates.
pub(crate) fn edit_mapping(
    source: &str,
    edits: &[FieldEdit],
    eol: &str,
) -> DomainResult<Vec<(ByteSpan, String)>> {
    edit_nested_mapping(source, edits, &[], eol)
}

fn mapping_size(source: &str, splices: &[(ByteSpan, String)]) -> usize {
    let removed = splices.iter().map(|(span, _)| span.len()).sum::<usize>();
    let added = splices.iter().map(|(_, text)| text.len()).sum::<usize>();
    source.len().saturating_sub(removed).saturating_add(added)
}

// Keep all edits in original coordinates. Account for shorter nested values
// when checking the size of root edits, before expanding any indentation.
fn finish_mapping(
    source: &str,
    concrete: &MappingCst,
    mut desired: BTreeMap<String, YamlValue>,
    edits: &[FieldEdit],
    eol: &str,
    mut result: Vec<(ByteSpan, String)>,
    block_insertions: Vec<String>,
) -> DomainResult<Vec<(ByteSpan, String)>> {
    let mut seen = BTreeSet::new();
    let entries: BTreeMap<_, _> = concrete
        .entries
        .iter()
        .map(|entry| (entry.key.as_str(), entry))
        .collect();
    let mut removed = BTreeSet::new();
    let mut insertions = Vec::new();
    for edit in edits {
        if !seen.insert(edit.key()) {
            return Err(failure(ValidationReason::InvalidQuery));
        }
        let entry = entries.get(edit.key()).copied();
        match edit {
            FieldEdit::Set { key, value } => {
                value.validate_keys()?;
                if desired.get(key) == Some(value) {
                    continue;
                }
                desired.insert(key.clone(), value.clone());
                if let Some(entry) = entry {
                    let first = entry.values[0];
                    let mut encoded = yaml::encode(
                        value,
                        Some(first.slice(source)?),
                        concrete.flow_close.is_some(),
                    )?;
                    if first.is_empty()
                        && source.as_bytes().get(first.start().wrapping_sub(1)) == Some(&b':')
                    {
                        encoded.insert(0, ' ');
                    }
                    if concrete.flow_close.is_none()
                        && let Some(indent) = leading(source, first.start())
                        && indent <= concrete.indent
                    {
                        // Block sequences may start at their key's indentation;
                        // the scalar/flow value replacing them may not.
                        encoded.insert_str(0, &" ".repeat(concrete.indent + 2 - indent));
                    }
                    result.push((first, encoded));
                    for tail in &entry.values[1..] {
                        result.push((*tail, String::new()));
                    }
                } else {
                    insertions.push(format!(
                        "{}: {}",
                        yaml::encode(
                            &YamlValue::String(key.clone()),
                            None,
                            concrete.flow_close.is_some()
                        )?,
                        yaml::encode(value, None, concrete.flow_close.is_some())?
                    ));
                }
            }
            FieldEdit::Unset { key } => {
                desired.remove(key);
                if let Some(entry) = entry {
                    removed.insert(key.clone());
                    result.push((entry.prefix, String::new()));
                    for value in &entry.erase {
                        if !value.is_empty() {
                            result.push((*value, String::new()));
                        }
                    }
                }
            }
        }
    }
    insertions.extend(block_insertions);
    let removing_identity = edits.len() == 1 && removed.contains(VAULT_IDENTITY_FIELD);
    if let Some(close) = concrete.flow_close {
        let remaining: Vec<_> = concrete
            .entries
            .iter()
            .filter(|e| !removed.contains(&e.key))
            .collect();
        if removing_identity
            && let Some(index) = concrete
                .entries
                .iter()
                .position(|e| e.key == VAULT_IDENTITY_FIELD)
        {
            // The vault inserts a separator before its ID. Keep any later
            // separators, even if an editor appended fields after the ID.
            // Only a first entry needs to take its following comma instead.
            if let Some(comma) = concrete.commas.get(index.saturating_sub(1)) {
                result.push((*comma, String::new()));
            }
        } else if !removed.is_empty() {
            let mut commas = concrete.commas.iter().peekable();
            let mut keep_commas = BTreeSet::new();
            for pair in remaining.windows(2) {
                let left = pair[0].values.last().unwrap().end();
                while commas.peek().is_some_and(|c| c.start() < left) {
                    commas.next();
                }
                if let Some(comma) = commas.peek()
                    && comma.start() < pair[1].prefix.start()
                {
                    keep_commas.insert(comma.start());
                }
            }
            for comma in &concrete.commas {
                if !keep_commas.contains(&comma.start()) {
                    result.push((*comma, String::new()));
                }
            }
        }
        if !insertions.is_empty() {
            let trailing = concrete.commas.last().filter(|comma| {
                removed.is_empty()
                    && remaining
                        .last()
                        .is_some_and(|last| comma.start() >= last.values.last().unwrap().end())
            });
            let (at, sep) = match trailing {
                // Insert before a user's trailing comma so a copy can remove
                // just the generated separator and ID, including in flow YAML.
                Some(comma) if matches!(edits, [edit] if edit.key() == VAULT_IDENTITY_FIELD) => {
                    (comma.start(), ", ")
                }
                Some(_) => (close, " "),
                None if remaining.is_empty() => (close, ""),
                None => (close, ", "),
            };
            let inserted_bytes: usize = sep
                .len()
                .saturating_add(insertions.iter().map(String::len).sum::<usize>())
                .saturating_add(insertions.len().saturating_sub(1).saturating_mul(2));
            let base_size = mapping_size(source, &result);
            if base_size.saturating_add(inserted_bytes) > yaml::MAX_YAML_BYTES {
                return Err(DomainError::validation(ValidationReason::InvalidYaml));
            }
            result.push((span(at, at)?, format!("{sep}{}", insertions.join(", "))));
        }
    } else if !insertions.is_empty() {
        let needs_leading_eol = !source.is_empty() && !source.ends_with(['\r', '\n']);
        let base_size = mapping_size(source, &result);
        let mut insert_bytes = if needs_leading_eol { eol.len() } else { 0 };
        for insertion in &insertions {
            insert_bytes = insert_bytes
                .saturating_add(concrete.indent)
                .saturating_add(insertion.len())
                .saturating_add(eol.len());
            if base_size.saturating_add(insert_bytes) > yaml::MAX_YAML_BYTES {
                return Err(DomainError::validation(ValidationReason::InvalidYaml));
            }
        }
        let indent = " ".repeat(concrete.indent);
        let mut text = String::with_capacity(insert_bytes);
        if needs_leading_eol {
            text.push_str(eol);
        }
        for insertion in insertions {
            text.push_str(&indent);
            text.push_str(&insertion);
            text.push_str(eol);
        }
        result.push((span(source.len(), source.len())?, text));
    }
    result.sort_by_key(|(span, _)| (span.start(), span.end()));
    // Independent field intents can share a concrete boundary: an absent value
    // precedes a newly inserted key or a comma removed with its next entry.
    // Compose only producer-owned, non-overlapping splices; the public patch
    // validator continues to reject ambiguous coordinates.
    let mut composed: Vec<(ByteSpan, String)> = Vec::with_capacity(result.len());
    for (bytes, text) in result {
        if let Some((previous, replacement)) = composed.last_mut()
            && previous.end() == bytes.start()
        {
            *previous = span(previous.start(), bytes.end())?;
            let appended = if replacement.ends_with(['\r', '\n']) {
                text.strip_prefix(eol).unwrap_or(&text)
            } else {
                &text
            };
            replacement.push_str(appended);
        } else {
            composed.push((bytes, text));
        }
    }
    // Validate the final text. Even a temporary blank line after a |+
    // scalar would count as user data and fail the semantic comparison.
    if removing_identity {
        remove_vault_spacing(source, &mut composed)?;
    }
    verify_mapping_splices(source, &composed, desired)?;
    Ok(composed)
}

fn verify_mapping_splices(
    source: &str,
    splices: &[(ByteSpan, String)],
    desired: BTreeMap<String, YamlValue>,
) -> DomainResult<()> {
    if mapping_size(source, splices) > yaml::MAX_YAML_BYTES {
        return Err(failure(ValidationReason::InvalidYaml));
    }
    let test_plan = patch::plan(
        source,
        span(0, source.len())?,
        splices
            .iter()
            .map(|(s, v)| (CarrierEditOrigin::Body, *s, v.clone()))
            .collect(),
    )?;
    let changed = patch::apply(source, &test_plan)?;
    let actual = yaml::parse(&changed).map_err(|_| failure(ValidationReason::FmNotWritable))?;
    let actual = if actual == YamlValue::Null {
        YamlValue::Mapping(BTreeMap::new())
    } else {
        actual
    };
    if actual != YamlValue::Mapping(desired) {
        return Err(failure(ValidationReason::FmNotWritable));
    }
    Ok(())
}

/// Edit top-level keys alongside nested sub-mappings (e.g. `source:` / `options:`
/// inside `nota` blocks) in place, preserving block YAML style and comments on
/// untouched sibling keys inside those sub-mappings.
pub(crate) fn edit_nested_mapping(
    source: &str,
    top_edits: &[FieldEdit],
    nested: &[(&str, &[FieldEdit])],
    eol: &str,
) -> DomainResult<Vec<(ByteSpan, String)>> {
    let parsed = yaml::parse(source)?;
    let is_null_root = matches!(parsed, YamlValue::Null);
    let mut desired = match parsed {
        YamlValue::Mapping(fields) => fields,
        YamlValue::Null => BTreeMap::new(),
        _ => return Err(failure(ValidationReason::FmNotWritable)),
    };
    let concrete = cst(source)?;
    if is_null_root && concrete.has_tokens {
        return Err(failure(ValidationReason::FmNotWritable));
    }
    let keys: BTreeSet<_> = concrete.entries.iter().map(|e| e.key.clone()).collect();
    if keys.len() != concrete.entries.len() || keys != desired.keys().cloned().collect() {
        return Err(failure(ValidationReason::FmNotWritable));
    }
    let mut effective_top = std::borrow::Cow::Borrowed(top_edits);
    let mut nested_splices: Vec<(ByteSpan, String)> = Vec::new();
    let mut block_insertions: Vec<String> = Vec::new();

    for (parent_key, child_edits) in nested {
        if child_edits.is_empty() {
            continue;
        }
        let mut child_desired = match desired.get(*parent_key) {
            Some(YamlValue::Mapping(fields)) => fields.clone(),
            None | Some(YamlValue::Null) => BTreeMap::new(),
            Some(_) => return Err(failure(ValidationReason::FmNotWritable)),
        };
        let mut child_seen = BTreeSet::new();
        for edit in *child_edits {
            if !child_seen.insert(edit.key()) {
                return Err(failure(ValidationReason::InvalidQuery));
            }
            match edit {
                FieldEdit::Set { key, value } => {
                    value.validate_keys()?;
                    child_desired.insert(key.clone(), value.clone());
                }
                FieldEdit::Unset { key } => {
                    child_desired.remove(key);
                }
            }
        }
        let had_parent = desired.contains_key(*parent_key);
        if !had_parent && child_desired.is_empty() {
            continue;
        }
        if desired.get(*parent_key) == Some(&YamlValue::Mapping(child_desired.clone())) {
            continue;
        }

        // Try in-place surgery on any existing sub-mapping (empty or non-empty,
        // including removing its last key while preserving nested YAML comments/trivia).
        // If an existing sub-mapping cannot be patched surgically (e.g., explicit
        // `? key` syntax, tagged `!!map {}`, or anchored nodes), fail atomically
        // with `FmNotWritable` rather than overwriting its span and wiping comments.
        let had_existing_mapping = matches!(desired.get(*parent_key), Some(YamlValue::Mapping(_)));
        let mut patched_in_place = false;
        let entry = concrete
            .entries
            .iter()
            .find(|entry| entry.key == *parent_key);
        if let Some(entry) = entry
            && entry.values.len() == 1
            && !entry.values[0].is_empty()
        {
            let val_span = entry.values[0];
            let (is_flow_sub, range) = if source[val_span.start()..].starts_with('{') {
                (true, Some((val_span.start(), val_span.end())))
            } else if concrete.flow_close.is_none() && leading(source, val_span.start()).is_some() {
                let sub_start = line_start(source, val_span.start());
                let mut sub_end = val_span.end();
                let rest = &source[sub_end..];
                if let Some(line_len) = crate::lines::with_endings(rest).next().map(str::len) {
                    let trimmed = rest[..line_len]
                        .trim_end_matches(['\r', '\n'])
                        .trim_start_matches([' ', '\t']);
                    if trimmed.is_empty() || trimmed.starts_with('#') {
                        sub_end += line_len;
                    }
                }
                (false, Some((sub_start, sub_end)))
            } else {
                (false, None)
            };
            if let Some((sub_start, sub_end)) = range {
                match edit_mapping(&source[sub_start..sub_end], child_edits, eol) {
                    Ok(sub_splices) => {
                        if child_desired.is_empty() && !is_flow_sub {
                            nested_splices.push((
                                span(entry.prefix.end(), entry.prefix.end())?,
                                " {}".to_owned(),
                            ));
                        }
                        for (s, text) in sub_splices {
                            nested_splices
                                .push((span(sub_start + s.start(), sub_start + s.end())?, text));
                        }
                        desired.insert(
                            (*parent_key).to_owned(),
                            YamlValue::Mapping(child_desired.clone()),
                        );
                        patched_in_place = true;
                    }
                    Err(err) if had_existing_mapping => return Err(err),
                    Err(_) => {}
                }
            } else if had_existing_mapping {
                return Err(failure(ValidationReason::FmNotWritable));
            }
        } else if had_existing_mapping {
            return Err(failure(ValidationReason::FmNotWritable));
        }
        if patched_in_place {
            continue;
        }

        // When inserting a brand-new non-empty sub-mapping into a block-style root,
        // emit readable block YAML instead of inline JSON.
        if !had_parent && concrete.flow_close.is_none() && !child_desired.is_empty() {
            let child_indent_len = concrete.indent.saturating_add(2);
            let encoded_parent =
                yaml::encode(&YamlValue::String((*parent_key).to_owned()), None, false)?;
            let mut encoded_children = Vec::with_capacity(child_desired.len());
            let mut block_bytes = encoded_parent.len().saturating_add(1);
            for (k, v) in &child_desired {
                let ek = yaml::encode(&YamlValue::String(k.clone()), None, false)?;
                let ev = yaml::encode(v, None, false)?;
                block_bytes = block_bytes
                    .saturating_add(eol.len())
                    .saturating_add(child_indent_len)
                    .saturating_add(ek.len())
                    .saturating_add(2)
                    .saturating_add(ev.len());
                if concrete.indent.saturating_add(block_bytes) > yaml::MAX_YAML_BYTES {
                    return Err(DomainError::validation(ValidationReason::InvalidYaml));
                }
                encoded_children.push((ek, ev));
            }
            let child_indent = " ".repeat(child_indent_len);
            let mut block = String::with_capacity(block_bytes);
            block.push_str(&encoded_parent);
            block.push(':');
            for (ek, ev) in encoded_children {
                block.push_str(eol);
                block.push_str(&child_indent);
                block.push_str(&ek);
                block.push_str(": ");
                block.push_str(&ev);
            }
            block_insertions.push(block);
            desired.insert((*parent_key).to_owned(), YamlValue::Mapping(child_desired));
            continue;
        }

        effective_top.to_mut().push(FieldEdit::Set {
            key: (*parent_key).to_owned(),
            value: YamlValue::Mapping(child_desired),
        });
    }

    finish_mapping(
        source,
        &concrete,
        desired,
        &effective_top,
        eol,
        nested_splices,
        block_insertions,
    )
}

pub fn patch_frontmatter(
    source: &str,
    expected: DocClass,
    edits: &[FieldEdit],
) -> DomainResult<CarrierPatchPlan> {
    patch_frontmatter_impl(source, expected, edits, false)
}

// Ordinary YAML edits retain all trivia. The vault also owns the spacing
// between its inserted tokens and the line occupied solely by its ID.
fn remove_vault_spacing(yaml: &str, edits: &mut Vec<(ByteSpan, String)>) -> DomainResult<()> {
    let (Some((first, _)), Some((last, _))) = (edits.first(), edits.last()) else {
        return Ok(());
    };
    if !edits.windows(2).all(|pair| {
        yaml[pair[0].0.end()..pair[1].0.start()]
            .bytes()
            .all(|b| matches!(b, b' ' | b'\t'))
    }) {
        // A comment or line break between tokens belongs to the editor.
        return Ok(());
    }
    let mut start = first.start();
    let mut end = last.end();
    if let Some(indent) = leading(yaml, start)
        && let Some(line) = crate::lines::with_endings(&yaml[end..]).next()
        && crate::lines::strip_ending(line)
            .trim_matches([' ', '\t'])
            .is_empty()
    {
        start -= indent;
        end += line.len();
    }
    edits.clear();
    edits.push((span(start, end)?, String::new()));
    Ok(())
}

fn patch_frontmatter_impl(
    source: &str,
    expected: DocClass,
    edits: &[FieldEdit],
    vault_identity: bool,
) -> DomainResult<CarrierPatchPlan> {
    if expected == DocClass::EncryptedNote {
        crate::encrypted::validate(source)?;
    }
    let analysis = analyze(source, expected)?;
    if !analysis.writable {
        return Err(failure(ValidationReason::FmNotWritable));
    }
    for edit in edits {
        if !vault_identity || edit.key() != VAULT_IDENTITY_FIELD {
            authorize_field_key(edit.key())?;
        }
    }
    let carrier = analysis.carrier;
    let header = &source[..carrier.body.start()];
    let plan = patch_frontmatter_header(header, expected, &carrier, edits)?;
    // Header edits keep their absolute byte and UTF-16 offsets. The already
    // validated body (including any encrypted payload) is untouched.
    Ok(CarrierPatchPlan {
        base_content_hash: crate::content_digest(source),
        body_range: carrier.body,
        edits: plan.edits,
    })
}

fn patch_frontmatter_header(
    header: &str,
    expected: DocClass,
    carrier: &Carrier,
    edits: &[FieldEdit],
) -> DomainResult<CarrierPatchPlan> {
    let splices = if let Some(range) = carrier.yaml {
        edit_mapping(range.slice(header)?, edits, carrier.eol)?
            .into_iter()
            .map(|(s, v)| {
                Ok((
                    CarrierEditOrigin::Header,
                    span(range.start() + s.start(), range.start() + s.end())?,
                    v,
                ))
            })
            .collect::<DomainResult<Vec<_>>>()?
    } else {
        let body = edit_mapping("", edits, carrier.eol)?;
        if body.is_empty() {
            vec![]
        } else {
            let inserted = body.into_iter().map(|(_, v)| v).collect::<String>();
            vec![(
                CarrierEditOrigin::Header,
                span(carrier.bom_end, carrier.bom_end)?,
                format!("---{}{inserted}---{}", carrier.eol, carrier.eol),
            )]
        }
    };
    // A caller may also shorten the body. Validate only the edited prefix
    // here so the blob limit applies to the combined document at apply time.
    let plan = patch::plan(header, span(header.len(), header.len())?, splices)?;
    let changed = patch::apply(header, &plan)?;
    let after = analyze(&changed, expected)?;
    if !after.writable || !after.carrier.body.is_empty() {
        return Err(failure(ValidationReason::FmNotWritable));
    }
    // Empty plans also probe the writability of a header before a repair.
    if !edits.is_empty() {
        validate_field_budget(after.fields.as_ref())?;
    }
    Ok(plan)
}
pub fn set_field(
    source: &str,
    expected: DocClass,
    key: &str,
    value: YamlValue,
) -> DomainResult<CarrierPatchPlan> {
    patch_frontmatter(
        source,
        expected,
        &[FieldEdit::Set {
            key: key.into(),
            value,
        }],
    )
}
pub fn unset_field(source: &str, expected: DocClass, key: &str) -> DomainResult<CarrierPatchPlan> {
    patch_frontmatter(source, expected, &[FieldEdit::Unset { key: key.into() }])
}

#[cfg(test)]
mod root_writeability_tests {
    use super::*;

    #[test]
    fn vault_identity_restore_reuses_the_header_and_validates_the_new_encrypted_body() {
        let note = NoteId::from_bytes([6; 16]);
        let class = DocClass::EncryptedNote;
        let armor = include_str!("../tests/fixtures/age-v1.asc").trim_end();
        let header = "\u{feff}---\r\nclass: encrypted-note # keep\r\n---\r\n";
        let canonical = format!("{header}# Original\n\n```age\n{armor}\n```\n");
        let plan = patch_vault_identity(&canonical, class, &note).unwrap();
        let projected = patch::apply(&canonical, &plan).unwrap();
        let edited = projected.replace("# Original", "# Edited");
        assert_eq!(
            restore_vault_identity(&edited, &canonical, class, &note).unwrap(),
            canonical.replace("# Original", "# Edited"),
        );

        let invalid = edited.replace("# Edited", "Unexpected plaintext");
        assert_eq!(
            restore_vault_identity(&invalid, &canonical, class, &note),
            Err(DomainError::UnsafePlaintextOutsideAgeFence),
        );
    }

    #[test]
    fn vault_identity_removal_preserves_appended_flow_fields_and_trailing_comma() {
        let note = NoteId::from_bytes([6; 16]);
        let class = DocClass::UserDoc;
        let publish = |source: &str| {
            let plan = patch_vault_identity(source, class, &note).unwrap();
            patch::apply(source, &plan).unwrap()
        };
        let original = "---\n{status: draft,   }\n---\nBody\n";
        let edited = publish(original).replace(",   }", ", who: ok,   }");
        let expected = "---\n{status: draft, who: ok,   }\n---\nBody\n";
        assert_eq!(strip_vault_identity(&edited, class).unwrap(), expected);
        let restored = restore_vault_identity(&edited, original, class, &note).unwrap();
        assert_eq!(restored, expected);
        let republished = publish(&restored);
        assert_eq!(strip_vault_identity(&republished, class).unwrap(), expected);
    }

    #[test]
    fn empty_yaml_has_no_class_but_non_mapping_documents_remain_ambiguous() {
        for yaml in ["", "  \n", "# class: skill\n", "  # comment\r\n\r\n"] {
            let source = format!("---\n{yaml}---\nbody\n");
            assert_eq!(declared_class(&source), Ok(DocClass::UserDoc));
            assert!(analyze(&source, DocClass::UserDoc).unwrap().writable);
        }
        for yaml in [
            "null",
            "~",
            "[class]",
            "class: []",
            "class: skill\nclass: user-doc",
        ] {
            let source = format!("---\n{yaml}\n---\nbody\n");
            assert_eq!(
                declared_class(&source),
                Err(failure(ValidationReason::AmbiguousClass))
            );
        }
    }

    #[test]
    fn explicit_null_tilde_and_tagged_roots_are_not_writable() {
        for opaque in [
            "---\nnull\n---\nbody\n",
            "---\n~\n---\nbody\n",
            "---\n!!map {}\n---\nbody\n",
            "---\n!!map\nstatus: todo\n---\nbody\n",
        ] {
            let err = patch_frontmatter(
                opaque,
                DocClass::UserDoc,
                &[FieldEdit::Set {
                    key: "status".into(),
                    value: YamlValue::String("done".into()),
                }],
            )
            .unwrap_err();
            assert_eq!(
                err,
                DomainError::validation(ValidationReason::FmNotWritable),
                "expected FmNotWritable for {opaque:?}"
            );
            assert_eq!(
                patch_frontmatter(opaque, DocClass::UserDoc, &[]).unwrap_err(),
                DomainError::validation(ValidationReason::FmNotWritable),
                "empty edit probe must also reject {opaque:?}"
            );
        }
        for writable in [
            "---\n# comment only\n---\nbody\n",
            "---\n{}\n---\nbody\n",
            "---\n---\nbody\n",
        ] {
            assert!(
                patch_frontmatter(
                    writable,
                    DocClass::UserDoc,
                    &[FieldEdit::Set {
                        key: "status".into(),
                        value: YamlValue::String("done".into()),
                    }],
                )
                .is_ok(),
                "expected writable header for {writable:?}"
            );
        }
    }

    #[test]
    fn deeply_indented_yaml_edits_reject_before_amplifying_memory() {
        // Massive block-mapping amplification: 250 KiB leading indent x 4,000 keys
        // projects ~1 GiB (> MAX_YAML_BYTES = 1 MiB) and must abort before allocation.
        let indent = " ".repeat(250_000);
        let raw_yaml = format!("{indent}a: 1\n");
        let edits: Vec<FieldEdit> = (0..4_000)
            .map(|i| FieldEdit::Set {
                key: format!("k{i}"),
                value: YamlValue::String("v".into()),
            })
            .collect();
        let err = edit_mapping(&raw_yaml, &edits, "\n").unwrap_err();
        assert_eq!(err, DomainError::validation(ValidationReason::InvalidYaml));

        let nested_err =
            edit_nested_mapping(&raw_yaml, &[], &[("options", &edits)], "\n").unwrap_err();
        assert_eq!(
            nested_err,
            DomainError::validation(ValidationReason::InvalidYaml)
        );

        // Flow-mapping insertion overflow just past MAX_YAML_BYTES (1 MiB) must also fail
        // before joining insertions into an oversized string.
        let big_val = "x".repeat(600_000);
        let flow_edits = vec![
            FieldEdit::Set {
                key: "p1".into(),
                value: YamlValue::String(big_val.clone()),
            },
            FieldEdit::Set {
                key: "p2".into(),
                value: YamlValue::String(big_val),
            },
        ];
        let flow_err = edit_mapping("{a: 1}", &flow_edits, "\n").unwrap_err();
        assert_eq!(
            flow_err,
            DomainError::validation(ValidationReason::InvalidYaml)
        );

        // Paired positive controls: block and flow edits staying strictly under MAX_YAML_BYTES succeed.
        let small_edits = vec![FieldEdit::Set {
            key: "k0".into(),
            value: YamlValue::String("ok".into()),
        }];
        let block_ok = edit_mapping(&raw_yaml, &small_edits, "\n")
            .expect("indented block edit under MAX_YAML_BYTES must succeed");
        assert!(
            block_ok
                .iter()
                .any(|(_, text)| text.contains("\"k0\": \"ok\"")),
            "expected inserted key k0 in block edits"
        );
        assert!(
            raw_yaml.len() + block_ok.iter().map(|(_, text)| text.len()).sum::<usize>()
                <= yaml::MAX_YAML_BYTES
        );

        let flow_ok = edit_mapping("{a: 1}", &small_edits, "\n")
            .expect("flow edit under MAX_YAML_BYTES must succeed");
        assert!(
            flow_ok
                .iter()
                .any(|(_, text)| text.contains("\"k0\": \"ok\"")),
            "expected inserted key k0 in flow edits"
        );
    }

    #[test]
    fn removing_last_nested_mapping_key_preserves_inner_yaml_comments() {
        let block_yaml = "id: v1\noptions:\n  columns:\n    # preserve this comment\n    - title\n";
        let splices = edit_nested_mapping(
            block_yaml,
            &[],
            &[(
                "options",
                &[FieldEdit::Unset {
                    key: "columns".into(),
                }],
            )],
            "\n",
        )
        .expect("removing last nested block key must succeed");
        let plan = patch::plan(
            block_yaml,
            span(0, block_yaml.len()).unwrap(),
            splices
                .into_iter()
                .map(|(s, v)| (CarrierEditOrigin::Body, s, v))
                .collect(),
        )
        .unwrap();
        let updated = patch::apply(block_yaml, &plan).unwrap();
        assert!(
            updated.contains("# preserve this comment"),
            "inner YAML comment must survive removing last nested key, got:\n{updated}"
        );
        let parsed = yaml::parse(&updated).unwrap();
        let YamlValue::Mapping(root) = parsed else {
            panic!("expected mapping, got {parsed:?}");
        };
        assert_eq!(
            root.get("options"),
            Some(&YamlValue::Mapping(BTreeMap::new()))
        );

        let flow_yaml = "id: v1\noptions: {\n  # preserve flow comment\n  columns: [title]\n  }\n";
        let flow_splices = edit_nested_mapping(
            flow_yaml,
            &[],
            &[(
                "options",
                &[FieldEdit::Unset {
                    key: "columns".into(),
                }],
            )],
            "\n",
        )
        .expect("removing last nested flow key must succeed");
        let flow_plan = patch::plan(
            flow_yaml,
            span(0, flow_yaml.len()).unwrap(),
            flow_splices
                .into_iter()
                .map(|(s, v)| (CarrierEditOrigin::Body, s, v))
                .collect(),
        )
        .unwrap();
        let flow_updated = patch::apply(flow_yaml, &flow_plan).unwrap();
        assert!(
            flow_updated.contains("# preserve flow comment"),
            "inner flow YAML comment must survive removing last nested key, got:\n{flow_updated}"
        );
        let flow_parsed = yaml::parse(&flow_updated).unwrap();
        let YamlValue::Mapping(flow_root) = flow_parsed else {
            panic!("expected mapping, got {flow_parsed:?}");
        };
        assert_eq!(
            flow_root.get("options"),
            Some(&YamlValue::Mapping(BTreeMap::new()))
        );

        // An existing sub-mapping (empty or non-empty) with explicit `? key`,
        // multiline `?`, flow tagged keys, or `!!map {}` that cannot be
        // surgically edited must fail atomically with `FmNotWritable` rather
        // than overwriting comments or surfacing `InvalidYaml`.
        for (label, doc, edit) in [
            (
                "single-line explicit ?",
                "id: v1\noptions:\n  ? columns\n  : [title]\n  # preserve explicit comment\n",
                FieldEdit::Unset {
                    key: "columns".into(),
                },
            ),
            (
                "multiline explicit ?",
                "id: v1\noptions:\n  ?\n    columns\n  : [title]\n  # preserve comment\n",
                FieldEdit::Unset {
                    key: "columns".into(),
                },
            ),
            (
                "flow explicit ?",
                "id: v1\noptions: { ?\n columns : [title] }\n",
                FieldEdit::Unset {
                    key: "columns".into(),
                },
            ),
            (
                "flow tagged key",
                "id: v1\noptions: { a: 1, !!str b: 2 }\n",
                FieldEdit::Unset { key: "b".into() },
            ),
            (
                "empty tagged !!map with comment",
                "id: v1\noptions: !!map {\n  # preserve comment\n  }\n",
                FieldEdit::Set {
                    key: "columns".into(),
                    value: YamlValue::String("title".into()),
                },
            ),
        ] {
            let err = edit_nested_mapping(doc, &[], &[("options", &[edit])], "\n").expect_err(
                &format!("{label}: non-surgical existing nested mapping must reject"),
            );
            assert!(
                matches!(
                    err,
                    DomainError::ValidationFailed { ref diagnostic }
                        if diagnostic.reason == ValidationReason::FmNotWritable
                ),
                "{label}: expected FmNotWritable, got {err:?}"
            );
        }

        // Compact flow tags/anchors adjacent to `,` or `}` must not swallow
        // flow delimiters during `cst()` tokenization or `Carrier::scan`.
        for (label, doc) in [
            ("flow !!str}", "title: old\noptions: { a: !!str}\n"),
            ("flow !!str]", "title: old\noptions: [!!str]\n"),
            (
                "flow verbatim tag",
                "title: old\noptions: { a: !<tag:yaml.org,2002:str>}\n",
            ),
        ] {
            let splices = edit_nested_mapping(
                doc,
                &[FieldEdit::Set {
                    key: "title".into(),
                    value: YamlValue::String("new".into()),
                }],
                &[],
                "\n",
            )
            .unwrap_or_else(|err| panic!("{label}: unrelated key edit must succeed, got {err:?}"));
            assert!(!splices.is_empty(), "{label}: expected surgical splice");
        }
        // Directly edit a sibling key inside `{ a: !!str, b: 2 }` so `cst()` validates
        // the nested flow mapping and fails with `FmNotWritable` if `,` is swallowed.
        let flow_comma_doc = "title: old\noptions: { a: !!str, b: 2 }\n";
        let flow_comma_splices = edit_nested_mapping(
            flow_comma_doc,
            &[],
            &[(
                "options",
                &[FieldEdit::Set {
                    key: "b".into(),
                    value: YamlValue::String("updated".into()),
                }],
            )],
            "\n",
        )
        .unwrap_or_else(|err| {
            panic!("flow !!str,: nested flow mapping edit must succeed, got {err:?}")
        });
        assert!(
            !flow_comma_splices.is_empty(),
            "flow !!str,: expected surgical splice on sibling flow key"
        );
        for (label, note) in [
            ("carrier flow !!str}", "---\nmeta: { a: !!str}\n---\nBody\n"),
            ("carrier flow &anc}", "---\nmeta: { a: &anc}\n---\nBody\n"),
            (
                "carrier verbatim tag}",
                "---\nmeta: { a: !<tag:yaml.org,2002:str>}\n---\nBody\n",
            ),
        ] {
            let scanned = crate::carrier::Carrier::scan(note)
                .unwrap_or_else(|err| panic!("{label}: Carrier::scan must succeed, got {err:?}"));
            assert_eq!(
                &note[scanned.body.start()..scanned.body.end()],
                "Body\n",
                "{label}: body boundary must stay intact"
            );
        }
    }
}
