use crate::{
    chunk::{self, TokenizerBudget},
    content_digest,
    encrypted::{self, EncryptedCarrierValidated},
    frontmatter::{self, FieldEdit},
    markdown, nota, patch,
    unicode::lookup_key,
};
use notarium_core::{
    DomainError, DomainResult,
    classes::{DocClass, authorize_field_key},
    document::*,
    error::{Diagnostic, ValidationReason},
    ids::*,
    patch::{CarrierEditOrigin, CarrierPatchPlan},
    ports::{ImportDiagnostic, LinkTarget},
    span::ByteSpan,
    value::YamlValue,
};
use std::collections::BTreeMap;

#[derive(Clone, Debug)]
pub struct PlainDocDelta {
    pub source: ContentDigest,
    pub class: DocClass,
    pub fields: Option<BTreeMap<String, YamlValue>>,
    pub diagnostics: Vec<Diagnostic>,
    pub slug_fold: String,
    pub headings: Vec<Heading>,
    pub links: Vec<WikiTarget>,
    pub tags: Vec<TagKey>,
    pub views: Vec<ViewBlock>,
    pub chunks: ChunkPlan,
}
#[derive(Clone, Debug)]
pub enum ExtractedDocDelta {
    Plain(PlainDocDelta),
    Encrypted(EncryptedCarrierValidated),
}

pub fn extract(
    source: &str,
    class: DocClass,
    note: &NoteId,
    title: &str,
    tokenizer: Option<&dyn TokenizerBudget>,
) -> DomainResult<ExtractedDocDelta> {
    if class == DocClass::EncryptedNote {
        return Ok(ExtractedDocDelta::Encrypted(encrypted::validate(source)?));
    }
    let header = frontmatter::analyze(source, class)?;
    let parsed = markdown::analyze(source, header.carrier.body)?;
    let views = nota::analyze(source, header.carrier.body, note, &parsed, false)?.blocks;
    let (links, tags) = links_and_tags(source, &parsed.text_ranges)?;
    let chunks = chunk::chunks(source, &parsed, tokenizer)?;
    Ok(ExtractedDocDelta::Plain(PlainDocDelta {
        source: content_digest(source),
        class,
        fields: header.fields,
        diagnostics: header
            .diagnostic
            .map(|reason| Diagnostic {
                reason,
                location: None,
            })
            .into_iter()
            .collect(),
        slug_fold: lookup_key(title),
        headings: parsed.headings,
        links,
        tags,
        views,
        chunks,
    }))
}

/// Return the complete set of rebinding candidates or fail preflight. A
/// truncated list could leave ambiguous links after a successful import.
pub fn import_wikilinks(
    source: &str,
    parsed: &markdown::MarkdownAnalysis,
) -> DomainResult<Vec<WikiTarget>> {
    let (links, _) = scan_links(source, &parsed.text_ranges, LinkScan::Import)?;
    Ok(links)
}

/// Combine explicit field edits and permitted view-ID insertions on one original
/// carrier. Ordinary incomplete views remain authored text with local diagnostics.
pub fn finalize_document(
    source: &str,
    class: DocClass,
    note: &NoteId,
    fields: &[FieldEdit],
) -> DomainResult<CarrierPatchPlan> {
    let header = frontmatter::analyze(source, class)?;
    if class == DocClass::EncryptedNote {
        encrypted::validate(source)?;
    }
    let fm = if fields.is_empty() {
        patch::plan(source, header.carrier.body, vec![])?
    } else {
        frontmatter::patch_frontmatter(source, class, fields)?
    };
    let mut edits: Vec<_> = fm
        .edits
        .into_iter()
        .map(|e| (e.origin, e.bytes.0, e.replacement))
        .collect();
    if class != DocClass::EncryptedNote {
        let markdown = markdown::analyze(source, header.carrier.body)?;
        let views = nota::analyze(source, header.carrier.body, note, &markdown, true)?;
        edits.extend(
            views
                .plan
                .edits
                .into_iter()
                .map(|e| (CarrierEditOrigin::Body, e.bytes.0, e.replacement)),
        );
    }
    let result = patch::plan(source, header.carrier.body, edits)?;
    let changed = patch::apply(source, &result)?;
    if class == DocClass::EncryptedNote {
        encrypted::validate(&changed)?;
    } else {
        frontmatter::analyze(&changed, class)?;
    }
    Ok(result)
}

const MAX_EXTRACTED_LINKS: usize = 4_096;

fn escaped(source: &str, index: usize) -> bool {
    source[..index]
        .bytes()
        .rev()
        .take_while(|b| *b == b'\\')
        .count()
        % 2
        == 1
}
fn links_and_tags(
    source: &str,
    ranges: &[ByteSpan],
) -> DomainResult<(Vec<WikiTarget>, Vec<TagKey>)> {
    scan_links(source, ranges, LinkScan::Document)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum LinkScan {
    Document,
    Import,
}

// Check the whole target before splitting it into path components. A colon
// in a title such as "P/Release:v1" or "Release: v1" belongs to the name.
fn external_wikilink(target: &str) -> bool {
    if target.starts_with("//") {
        return true;
    }
    let Some((scheme, rest)) = target.split_once(':') else {
        return false;
    };
    let mut scheme = scheme.bytes();
    scheme.next().is_some_and(|byte| byte.is_ascii_alphabetic())
        && scheme.all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'+' | b'-' | b'.'))
        && !rest.is_empty()
        && !rest.contains(char::is_whitespace)
}

fn scan_links(
    source: &str,
    ranges: &[ByteSpan],
    mode: LinkScan,
) -> DomainResult<(Vec<WikiTarget>, Vec<TagKey>)> {
    let mut merged = Vec::<ByteSpan>::new();
    for range in ranges {
        if let Some(previous) = merged.last_mut()
            && previous.end() == range.start()
        {
            *previous = ByteSpan::new(previous.start(), range.end())?;
            continue;
        }
        merged.push(*range);
    }
    let mut links = Vec::new();
    let mut tags = BTreeMap::<String, Vec<ByteSpan>>::new();
    for range in merged {
        let mut index = range.start();
        let mut no_closer = false;
        while index < range.end() {
            let rest = &source[index..range.end()];
            let closer = if !no_closer && rest.starts_with("[[") && !escaped(source, index) {
                let closer = rest[2..].find("]]");
                no_closer = closer.is_none();
                closer
            } else {
                None
            };
            if let Some(end) = closer {
                let end = index + 2 + end;
                let raw = &source[index + 2..end];
                let (target, label) = raw
                    .split_once('|')
                    .map_or((raw, None), |(t, l)| (t, Some(l)));
                let target = target.trim();
                if !target.is_empty()
                    && !target.contains(['\r', '\n'])
                    && !external_wikilink(target)
                {
                    if mode == LinkScan::Import {
                        // A relative path can climb to the root and descend
                        // once. Bound the number of allocated path segments.
                        if links.len() == MAX_EXTRACTED_LINKS
                            || target.matches('/').count() > 2 * ImportDiagnostic::MAX_PATH_DEPTH
                        {
                            return Err(DomainError::validation(ValidationReason::BudgetExceeded));
                        }
                    } else if links.len() == MAX_EXTRACTED_LINKS {
                        index = end + 2;
                        continue;
                    }
                    // Import assigns fresh v1 IDs. A legacy-shaped token can
                    // still refer to a human-readable name in the archive.
                    let id = match mode {
                        LinkScan::Import => NoteId::parse_v1(target),
                        LinkScan::Document => NoteId::parse(target),
                    };
                    let kind = if let Ok(id) = id {
                        WikiTargetKind::StableNoteId(id)
                    } else {
                        let mut parts: Vec<_> = target.split('/').collect();
                        let leaf = parts.pop().unwrap_or("");
                        let directory = parts
                            .into_iter()
                            .filter(|p| !p.is_empty())
                            .map(|p| match p {
                                "." => LinkNavigation::Current,
                                ".." => LinkNavigation::Parent,
                                _ => LinkNavigation::Named(lookup_key(p)),
                            })
                            .collect();
                        WikiTargetKind::NamePath {
                            absolute: target.starts_with('/'),
                            directory,
                            leaf_key: match mode {
                                LinkScan::Import => {
                                    normalize_wikilink_leaf(target).unwrap_or_default()
                                }
                                LinkScan::Document => lookup_key(leaf),
                            },
                        }
                    };
                    links.push(WikiTarget {
                        span: ByteSpan::new(index, end + 2)?,
                        raw: target.into(),
                        label: label.map(str::to_owned),
                        target: kind,
                    });
                }
                index = end + 2;
                continue;
            }
            let ch = rest.chars().next().expect("nonempty text range");
            if mode == LinkScan::Document
                && ch == '#'
                && !escaped(source, index)
                && source[..index]
                    .chars()
                    .next_back()
                    .is_none_or(|ch| ch.is_whitespace() || matches!(ch, '(' | '[' | '{'))
            {
                let end = index
                    + 1
                    + source[index + 1..range.end()]
                        .chars()
                        .take_while(|ch| {
                            ch.is_alphanumeric()
                                || matches!(ch, '_' | '-' | '/')
                                || unicode_normalization::char::is_combining_mark(*ch)
                        })
                        .map(char::len_utf8)
                        .sum::<usize>();
                if end > index + 1 {
                    tags.entry(lookup_key(&source[index + 1..end]))
                        .or_default()
                        .push(ByteSpan::new(index, end)?);
                    index = end;
                    continue;
                }
            }
            index += ch.len_utf8();
        }
    }
    Ok((
        links,
        tags.into_iter()
            .map(|(key, source_spans)| TagKey { key, source_spans })
            .collect(),
    ))
}

/// Canonical note lookup key for a wikilink target. A bare v1 folder ID
/// identifies a folder, but a path can name a note with that same stem.
/// Normalize the final component, strip a trailing `.md` and reject empty
/// or dot-traversal names (`""`, `"."`, `".."`).
pub fn normalize_wikilink_leaf(raw: &str) -> Option<String> {
    if FolderId::parse_v1(raw).is_ok() {
        return None;
    }
    let leaf = lookup_key(raw.rsplit('/').next().unwrap_or_default());
    let leaf = leaf.strip_suffix(".md").unwrap_or(&leaf);
    (!matches!(leaf, "" | "." | "..")).then(|| leaf.to_owned())
}

fn verify_link_line_round_trip(
    line: &str,
    expected_target: &str,
    expected_label: Option<&str>,
) -> DomainResult<()> {
    let span = ByteSpan::new(0, line.len())?;
    let parsed = markdown::analyze(line, span)?;
    let (links, tags) = links_and_tags(line, &parsed.text_ranges)?;
    if !parsed.headings.is_empty()
        || !parsed.fences.is_empty()
        || parsed.blocks.len() != 1
        || !tags.is_empty()
        || links.len() != 1
        || links[0].raw != expected_target
        || links[0].label.as_deref() != expected_label
    {
        return Err(DomainError::validation(
            ValidationReason::InvalidPathComponent,
        ));
    }
    Ok(())
}

/// Check a block of `format_link_line` output in its final carrier. A
/// reference definition elsewhere can turn a target into a Markdown link.
pub fn verify_generated_link_block(source: &str, block: ByteSpan) -> DomainResult<()> {
    let lines = block.slice(source)?;
    let parsed = markdown::analyze(source, crate::carrier::Carrier::scan(source)?.body)?;
    let (links, _) = links_and_tags(source, &parsed.text_ranges)?;
    // The formatter forbids brackets inside relations, targets and labels.
    let expected = lines.match_indices("[[").map(|(i, _)| block.start() + i);
    let visible = links
        .iter()
        .map(|link| link.span.start())
        .filter(|&start| (block.start()..block.end()).contains(&start));
    if !visible.eq(expected) {
        return Err(DomainError::validation(ValidationReason::InvalidQuery));
    }
    Ok(())
}

/// Validates a typed link relation key before serializing `- <relation>: [[...]]`.
pub fn validate_link_relation(raw: &str) -> DomainResult<&str> {
    let rel = raw.trim();
    if rel.is_empty()
        || rel.chars().any(char::is_control)
        || rel.contains([':', '[', ']', '|', '\\', '`', '#'])
    {
        return Err(DomainError::validation(
            ValidationReason::InvalidPathComponent,
        ));
    }
    authorize_field_key(rel)?;
    verify_link_line_round_trip(&format!("- {rel}: [[n]]\n"), "n", None)?;
    Ok(rel)
}

/// Validates a wikilink display label (`[[target|label]]`).
pub fn validate_link_label(raw: &str) -> DomainResult<&str> {
    let label = raw.trim();
    if label.is_empty()
        || label.chars().any(char::is_control)
        || label.contains(['[', ']', '|', '\\', '`'])
    {
        return Err(DomainError::validation(
            ValidationReason::InvalidPathComponent,
        ));
    }
    verify_link_line_round_trip(&format!("- r: [[n|{label}]]\n"), "n", Some(label))?;
    Ok(label)
}

/// Maximum number of authored frontmatter `aliases` entries indexed per note
/// for wikilink resolution. Shared between `notarium-projections` and
/// `notarium-agents` as the single source of truth.
pub const MAX_AUTHORED_ALIASES_PER_NOTE: usize = 64;

/// Extracts normalized wikilink candidate keys from parsed YAML frontmatter
/// (`slug` and up to `MAX_AUTHORED_ALIASES_PER_NOTE` string `aliases`),
/// skipping empty and dot-only keys (`""`, `"."`, `".."`) and keys containing NUL.
pub fn authored_frontmatter_link_keys(
    fields: &std::collections::BTreeMap<String, notarium_core::value::YamlValue>,
) -> (Option<String>, Vec<String>) {
    let normalize = |raw: &str| {
        // YAML escapes can decode to NUL, which PostgreSQL text cannot store.
        if raw.contains('\0') {
            return None;
        }
        let key = lookup_key(raw);
        (!matches!(key.as_str(), "" | "." | "..")).then_some(key)
    };
    let slug = fields.get("slug").and_then(|value| match value {
        notarium_core::value::YamlValue::String(slug) => normalize(slug),
        _ => None,
    });
    let mut aliases = Vec::new();
    if let Some(notarium_core::value::YamlValue::Sequence(items)) = fields.get("aliases") {
        let mut checked = 0usize;
        for item in items {
            if let notarium_core::value::YamlValue::String(alias) = item {
                if checked >= MAX_AUTHORED_ALIASES_PER_NOTE {
                    break;
                }
                if let Some(key) = normalize(alias) {
                    aliases.push(key);
                }
                checked += 1;
            }
        }
    }
    (slug, aliases)
}

/// Validates an authored wikilink name (`LinkTarget::AuthoredName`).
///
/// Rejects external URIs, stable `NoteId` / `FolderId` tokens and path/fragment
/// navigation characters (`/`, `#`, `.`, `..`, `\`, control chars). The name
/// must round-trip as a local, unqualified wikilink.
pub fn validate_authored_link_name(raw: &str) -> DomainResult<&str> {
    let name = validate_link_label(raw)?;
    if name.contains(['/', '#'])
        || matches!(name, "." | "..")
        || normalize_wikilink_leaf(name).is_none()
        || NoteId::parse(name).is_ok()
        || FolderId::parse(name).is_ok()
    {
        return Err(DomainError::validation(
            ValidationReason::InvalidPathComponent,
        ));
    }
    verify_link_line_round_trip(&format!("- r: [[{name}]]\n"), name, None)?;
    Ok(name)
}

/// Single source of truth for validating and formatting a typed wikilink line
/// shared by `notarium-canonical` and `notarium-agents`.
pub fn format_link_line(
    relation: &str,
    target: &LinkTarget,
    label: Option<&str>,
) -> DomainResult<String> {
    let rel = validate_link_relation(relation)?;
    let (target_token, accepts_label) = match target {
        LinkTarget::Note(note) => (note.as_str(), true),
        LinkTarget::Folder(folder) => (folder.as_str(), false),
        LinkTarget::AuthoredName(name) => (validate_authored_link_name(name)?, false),
    };
    let (line, expected_label) = match label {
        None => (format!("- {rel}: [[{target_token}]]\n"), None),
        Some(raw_label) if accepts_label => {
            let clean = validate_link_label(raw_label)?;
            (
                format!("- {rel}: [[{target_token}|{clean}]]\n"),
                Some(clean),
            )
        }
        Some(_) => {
            return Err(DomainError::validation(
                ValidationReason::InvalidPathComponent,
            ));
        }
    };
    verify_link_line_round_trip(&line, target_token, expected_label)?;
    Ok(line)
}

#[cfg(test)]
mod round_trip_tests {
    use super::*;

    #[test]
    fn authored_keys_skip_decoded_nul_without_changing_yaml_values() {
        for escaped in [r"\0", r"\x00", r"\u0000", r"\U00000000"] {
            let source = format!(
                "---\nslug: \"A{escaped}B\"\naliases: [First, \"C{escaped}D\", Last, 'A\\0B']\n---\n"
            );
            let fields = frontmatter::analyze(&source, DocClass::UserDoc)
                .unwrap()
                .fields
                .unwrap();
            let (slug, aliases) = authored_frontmatter_link_keys(&fields);
            assert_eq!(slug, None);
            assert_eq!(aliases, ["first", "last", r"a\0b"]);
            assert_eq!(fields["slug"], YamlValue::String("A\0B".into()));
        }
    }

    #[test]
    fn external_wikilinks_leave_the_internal_link_budget_intact() {
        let mut source = "[[//P/A| #ignored]] ".repeat(MAX_EXTRACTED_LINKS);
        source.push_str("[[mailto:a@example.org|Mail]] [[/P/X:v3|Notes]] #kept");
        let parsed = markdown::analyze(&source, ByteSpan::new(0, source.len()).unwrap()).unwrap();
        let (links, tags) = links_and_tags(&source, &parsed.text_ranges).unwrap();
        assert_eq!(links.len(), 1);
        assert_eq!(links[0].span.slice(&source).unwrap(), "[[/P/X:v3|Notes]]");
        assert_eq!(links[0].label.as_deref(), Some("Notes"));
        assert_eq!(links, import_wikilinks(&source, &parsed).unwrap());
        assert_eq!(tags.len(), 1);
        assert_eq!(tags[0].key, "kept");
    }

    #[test]
    fn import_keeps_named_targets_with_the_same_leaf_as_projection() {
        let source = "[[01:23]] [[A_B:v1]] [[Release: v2]] [[../P/X:v3.MD]] \
                      [[//P/X]] [[urn:example:value]] [[a+b.1-z://host/name]]";
        let parsed = markdown::analyze(source, ByteSpan::new(0, source.len()).unwrap()).unwrap();
        let links = import_wikilinks(source, &parsed).unwrap();
        assert_eq!(
            links
                .iter()
                .map(|link| link.raw.as_str())
                .collect::<Vec<_>>(),
            ["01:23", "A_B:v1", "Release: v2", "../P/X:v3.MD"]
        );
        for link in links {
            let WikiTargetKind::NamePath { leaf_key, .. } = link.target else {
                panic!("expected a named link");
            };
            assert_eq!(leaf_key, normalize_wikilink_leaf(&link.raw).unwrap());
        }
    }

    #[test]
    fn generated_links_must_survive_reference_definitions_in_the_body() {
        let note = NoteId::from_bytes([7; 16]);
        let target = LinkTarget::Note(note.clone());
        for label in [None, Some("Roadmap")] {
            let line = format_link_line("related", &target, label).unwrap();
            let token = label.map_or_else(|| note.to_string(), |s| format!("{note}|{s}"));
            for eol in ["\n", "\r\n", "\r"] {
                let prefix = format!("# Source{eol}{eol}");
                let line = crate::lines::convert_lf(&line, eol);
                let block = ByteSpan::new(prefix.len(), prefix.len() + line.len()).unwrap();
                let carrier = format!("{prefix}{line}{eol}[{token}]: /docs{eol}");
                assert!(verify_generated_link_block(&carrier, block).is_err());
                let carrier = format!("{prefix}{line}{eol}```{eol}[{token}]: /docs{eol}");
                verify_generated_link_block(&carrier, block).unwrap();
            }
        }
    }

    #[test]
    fn format_link_line_rejects_markdown_syntax_breakers_and_preserves_valid_links() {
        let note = NoteId::from_bytes([7; 16]);
        for bad_rel in ["~~~", "```", "a`b", "<!--", "<script>", "rel:sub"] {
            assert!(
                validate_link_relation(bad_rel).is_err(),
                "relation {bad_rel:?} must fail round-trip/syntax validation"
            );
            assert!(
                format_link_line(bad_rel, &LinkTarget::Note(note.clone()), None).is_err(),
                "format_link_line must reject relation {bad_rel:?}"
            );
        }
        // Combined relation + label Markdown emphasis/strikethrough spanning `[[...]]`
        // must be caught by full-line round-trip verification.
        assert!(
            format_link_line("*rel", &LinkTarget::Note(note.clone()), Some("lbl*")).is_err(),
            "combined *rel + lbl* emphasis across wikilink must be rejected"
        );
        assert!(
            format_link_line("~~rel", &LinkTarget::Note(note.clone()), Some("lbl~~")).is_err(),
            "combined ~~rel + lbl~~ strikethrough across wikilink must be rejected"
        );
        for bad_label in ["foo`bar", "a]b", "x|y", "a*b*c", "a~~b~~c"] {
            assert!(
                validate_link_label(bad_label).is_err(),
                "label {bad_label:?} must fail round-trip/syntax validation"
            );
        }
        assert!(
            validate_authored_link_name("code`title").is_err(),
            "authored link name with backtick must fail round-trip validation"
        );
        assert!(validate_authored_link_name("mailto:a@example.org").is_err());
        assert!(validate_authored_link_name("Release: v2").is_ok());
        for bad_leaf in [".md", "..md", "...md", ".MD"] {
            assert!(
                validate_authored_link_name(bad_leaf).is_err(),
                "authored link name {bad_leaf:?} must fail normalize_wikilink_leaf validation"
            );
        }
        let ok = format_link_line("links-to", &LinkTarget::Note(note), Some("Design Doc")).unwrap();
        assert!(ok.starts_with("- links-to: [[") && ok.ends_with("|Design Doc]]\n"));
    }
}
