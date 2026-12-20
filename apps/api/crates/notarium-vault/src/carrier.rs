//! Untrusted Markdown carriers. A parsed identity is a hint for the vault
//! reconciler, and must be checked against the authorized canonical binding.

use notarium_core::{
    DomainResult,
    classes::DocClass,
    ids::{NoteId, RevisionId},
};
use notarium_syntax::{encrypted, frontmatter, patch, unicode::PortableFilename};

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct NoteCarrier {
    pub class: DocClass,
    pub asserted_id: Option<NoteId>,
}

pub fn inspect(source: &str) -> DomainResult<NoteCarrier> {
    let header = inspect_header(source)?;
    if header.class == DocClass::EncryptedNote {
        encrypted::validate(source)?;
    }
    Ok(header)
}

pub(crate) fn inspect_header(source: &str) -> DomainResult<NoteCarrier> {
    let (class, asserted_id) = frontmatter::read_vault_identity(source)?;
    Ok(NoteCarrier { class, asserted_id })
}

pub fn materialize(source: &str, class: DocClass, note: &NoteId) -> DomainResult<String> {
    let plan = frontmatter::patch_vault_identity(source, class, note)?;
    patch::apply(source, &plan)
}

pub(crate) fn can_materialize(source: &str, class: DocClass, note: &NoteId) -> bool {
    frontmatter::patch_vault_identity(source, class, note)
        .and_then(|plan| patch::validate(source, &plan))
        .is_ok()
}

pub(crate) fn matches_projection(
    canonical: &str,
    class: DocClass,
    note: &NoteId,
    mut observed: &str,
) -> DomainResult<bool> {
    let plan = frontmatter::patch_vault_identity(canonical, class, note)?;
    patch::validate(canonical, &plan)?;
    let mut cursor = 0;
    for edit in &plan.edits {
        let Some(tail) = observed
            .strip_prefix(&canonical[cursor..edit.bytes.0.start()])
            .and_then(|tail| tail.strip_prefix(edit.replacement.as_str()))
        else {
            return Ok(false);
        };
        observed = tail;
        cursor = edit.bytes.0.end();
    }
    Ok(observed == &canonical[cursor..])
}

pub fn for_observation(
    source: &str,
    canonical: &str,
    class: DocClass,
    note: &NoteId,
) -> DomainResult<String> {
    frontmatter::restore_vault_identity(source, canonical, class, note)
}

pub fn for_import(source: &str, class: DocClass) -> DomainResult<String> {
    frontmatter::strip_vault_identity(source, class)
}

/// Check whether `source` still matches a published base digest after removing
/// the vault identity, without depending on a newer canonical head's header.
pub(crate) fn matches_base(
    source: &str,
    class: DocClass,
    expected: notarium_core::ids::ContentDigest,
) -> bool {
    let Ok(stripped) = frontmatter::strip_vault_identity(source, class) else {
        return false;
    };
    if crate::paths::digest(stripped.as_bytes()) == expected {
        return true;
    }
    // `strip_vault_identity` only differs from `strip_vault_identity_keeping_header`
    // for UserDoc when removing the identity left an empty frontmatter header that
    // was dropped or had its whitespace cleared between the delimiters.
    if class != DocClass::UserDoc || stripped.len() >= source.len() {
        return false;
    }
    let header_collapsed = match notarium_syntax::carrier::Carrier::scan(&stripped) {
        Ok(parsed) => parsed.yaml.is_none_or(|yaml| yaml.is_empty()),
        Err(_) => true,
    };
    header_collapsed
        && frontmatter::strip_vault_identity_keeping_header(source, class)
            .is_ok_and(|kept| crate::paths::digest(kept.as_bytes()) == expected)
}

pub fn conflict_filename(slug: &str, revision: &RevisionId) -> DomainResult<PortableFilename> {
    PortableFilename::conflict(slug, revision)
}

#[cfg(test)]
mod tests {
    use super::*;
    use notarium_core::{DomainError, error::ValidationReason, value::YamlValue};

    const ID_FIELD: &str = "notarium-id";

    #[test]
    fn rebinding_preserves_bom_crlf_inline_comment_and_body() {
        let old = NoteId::from_bytes([1; 16]);
        let new = NoteId::from_bytes([2; 16]);
        let original = format!(
            "\u{feff}---\r\n# comment\r\n{ID_FIELD}: '{old}' # retained\r\nvalues: [one, two]\r\n---\r\n# Body\r\n"
        );
        let expected = original.replace(old.as_str(), new.as_str());
        assert_eq!(inspect(&original).unwrap().asserted_id, Some(old));
        assert_eq!(
            materialize(&original, DocClass::UserDoc, &new).unwrap(),
            expected
        );
        assert_eq!(inspect(&expected).unwrap().asserted_id, Some(new));
    }

    #[test]
    fn metadata_is_created_at_the_bom_boundary() {
        let original = "\u{feff}# Body\r\n";
        let note = NoteId::from_bytes([9; 16]);
        let normalized = materialize(original, DocClass::UserDoc, &note).unwrap();
        assert_eq!(
            normalized,
            format!("\u{feff}---\r\n\"{ID_FIELD}\": \"{note}\"\r\n---\r\n# Body\r\n")
        );
    }

    #[test]
    fn malformed_id_and_protected_class_are_rejected() {
        let note = NoteId::from_bytes([7; 16]);
        let ambiguous = format!("---\n{ID_FIELD}: {note}\n{ID_FIELD}: false\n---\n");
        let malformed = format!("---\n{ID_FIELD}: false\n---\n# Authored\n");
        let protected = format!("---\nclass: skill\n{ID_FIELD}: {note}\n---\n# Authored\n");
        assert!(inspect(&ambiguous).is_err());
        assert!(inspect(&malformed).is_err());
        assert!(inspect(&protected).is_err());
        assert!(materialize(&protected, DocClass::UserDoc, &note).is_err());
        assert_eq!(
            frontmatter::set_field(
                "",
                DocClass::UserDoc,
                ID_FIELD,
                YamlValue::String(note.to_string())
            )
            .unwrap_err(),
            DomainError::validation(ValidationReason::ProtectedField)
        );
    }

    #[test]
    fn observation_reuses_the_canonical_header_for_body_only_edits() {
        let note = NoteId::from_bytes([6; 16]);
        for canonical in ["\u{feff}# Before\r\n", "---\namount: 42\n---\n# Before\n"] {
            let projected = materialize(canonical, DocClass::UserDoc, &note).unwrap();
            let edited = projected.replace("# Before", "# After");
            let observed = for_observation(&edited, canonical, DocClass::UserDoc, &note).unwrap();
            assert_eq!(observed, canonical.replace("# Before", "# After"));
        }
    }

    #[test]
    fn body_frontmatter_stays_in_markdown_after_observation_and_copy() {
        let note = NoteId::from_bytes([6; 16]);
        let copy = NoteId::from_bytes([7; 16]);
        for (original, body) in [
            ("# Before\n", "---\ntitle: Manual\n---\n# Actual\n"),
            (
                "\u{feff}# Before\r\n",
                "--- \r\nclass: skill\r\n...\r\n# Actual\r\n",
            ),
            ("# Before\n", "---\nOnly a horizontal rule\n"),
            ("# Before\n", "\u{feff}# Actual\n"),
        ] {
            let projected = materialize(original, DocClass::UserDoc, &note).unwrap();
            let header = projected
                .strip_suffix("# Before\n")
                .or_else(|| projected.strip_suffix("# Before\r\n"))
                .unwrap();
            let edited = format!("{header}{body}");
            for (canonical, id) in [
                (
                    for_observation(&edited, original, DocClass::UserDoc, &note).unwrap(),
                    &note,
                ),
                (for_import(&edited, DocClass::UserDoc).unwrap(), &copy),
            ] {
                assert_eq!(inspect(&canonical).unwrap().asserted_id, None);
                let published = materialize(&canonical, DocClass::UserDoc, id).unwrap();
                assert_eq!(
                    published,
                    format!("{}{body}", header.replace(note.as_str(), id.as_str()))
                );
            }
        }
    }

    #[test]
    fn metadata_edits_and_copies_do_not_accumulate_identity_whitespace() {
        let note = NoteId::from_bytes([6; 16]);
        let class = DocClass::UserDoc;
        for original in [
            "---\nstatus: draft # keep\n\n# footer\n---\nBody\n",
            "\u{feff}---\r\n  status: draft\r\n---\r\nBody\r\n",
            "---\n{status: draft}\n---\nBody\n",
            "---\n{status: draft,   }\n---\nBody\n",
            "---\n{status: draft,}\n---\nBody\n",
        ] {
            let mut canonical = original.to_string();
            for (from, to) in [("draft", "active"), ("active", "done")] {
                let projected = materialize(&canonical, class, &note).unwrap();
                let edited = projected.replace(from, to);
                canonical = for_observation(&edited, &canonical, class, &note).unwrap();
                assert_eq!(canonical, original.replace("draft", to));
                assert_eq!(for_import(&edited, class).unwrap(), canonical);
                assert_eq!(materialize(&canonical, class, &note).unwrap(), edited);
            }
        }
    }

    #[test]
    fn identity_removal_preserves_trailing_newlines_in_block_scalars() {
        let note = NoteId::from_bytes([6; 16]);
        let class = DocClass::UserDoc;
        for marker in ["|+", ">+"] {
            let original = format!("---\nstatus: draft\ntext: {marker}\n  line\n---\nBody\n");
            let projected = materialize(&original, class, &note).unwrap();
            let edited = projected.replace("draft", "active");
            let expected = original.replace("draft", "active");
            assert_eq!(for_import(&edited, class).unwrap(), expected);
            assert_eq!(
                for_observation(&edited, &original, class, &note).unwrap(),
                expected
            );
        }
    }

    #[test]
    fn removing_an_identity_preserves_an_inline_comment_and_surrounding_blank_lines() {
        let note = NoteId::from_bytes([6; 16]);
        let edited = format!("---\nstatus: active\n\n{ID_FIELD}: {note} # keep\n\n---\nBody\n");
        assert_eq!(
            for_import(&edited, DocClass::UserDoc).unwrap(),
            "---\nstatus: active\n\n # keep\n\n---\nBody\n"
        );
    }

    #[test]
    fn observation_preserves_unrelated_edits_and_canonical_identity() {
        let canonical_id = NoteId::from_bytes([1; 16]);
        let bound_id = NoteId::from_bytes([2; 16]);
        let canonical =
            format!("---\n{ID_FIELD}: '{canonical_id}' # keep\namount: 42\n---\n# Body");
        let projected = materialize(&canonical, DocClass::UserDoc, &bound_id).unwrap();
        let edited = projected.replace("amount: 42", "amount: 24");
        assert_eq!(
            for_observation(&edited, &canonical, DocClass::UserDoc, &bound_id).unwrap(),
            canonical.replace("amount: 42", "amount: 24")
        );
    }

    #[test]
    fn import_drops_the_disk_claim_before_admission() {
        let claimed = NoteId::from_bytes([5; 16]);
        let source = format!("---\n{ID_FIELD}: {claimed}\n---\n# Body\n");
        assert_eq!(inspect(&source).unwrap().asserted_id, Some(claimed));
        assert_eq!(for_import(&source, DocClass::UserDoc).unwrap(), "# Body\n");
    }

    #[test]
    fn encrypted_source_must_validate_even_when_only_identity_changes() {
        let note = NoteId::from_bytes([3; 16]);
        let source = "---\nclass: encrypted-note\n---\nplaintext\n```age\ninvalid\n```\n";
        assert_eq!(
            inspect(source).unwrap_err(),
            DomainError::UnsafePlaintextOutsideAgeFence
        );
        assert_eq!(
            materialize(source, DocClass::EncryptedNote, &note).unwrap_err(),
            DomainError::UnsafePlaintextOutsideAgeFence
        );
    }

    #[test]
    fn encrypted_identity_round_trips_without_modifying_the_age_carrier() {
        const ARMOR: &str = include_str!("../../notarium-syntax/tests/fixtures/age-v1.asc");
        let note = NoteId::from_bytes([3; 16]);
        let source = format!("---\nclass: encrypted-note\n---\n# Private\n```age\n{ARMOR}```\n");
        let projected = materialize(&source, DocClass::EncryptedNote, &note).unwrap();
        assert!(projected.contains(ARMOR));
        assert_eq!(inspect(&projected).unwrap().asserted_id, Some(note.clone()));
        assert_eq!(
            for_observation(&projected, &source, DocClass::EncryptedNote, &note).unwrap(),
            source
        );
    }

    #[test]
    fn conflict_filename_keeps_the_full_revision_within_the_portable_limit() {
        let revision = RevisionId::from_bytes([4; 16]);
        let name = conflict_filename(&"🪿".repeat(71), &revision).unwrap();
        assert!(name.as_str().ends_with(&format!(".conflict-{revision}.md")));
        assert!(name.as_str().len() <= 255);
    }

    #[test]
    fn matches_base_recognizes_reformatted_identity_without_newer_head_header() {
        let note = NoteId::from_bytes([11; 16]);
        let base_plain = "# Body\n";
        let reformatted = format!("---\n{ID_FIELD}: {note}\n---\n# Body\n");
        assert!(matches_base(
            &reformatted,
            DocClass::UserDoc,
            crate::paths::digest(base_plain.as_bytes()),
        ));
        let base_empty_header = "---\n---\n# Body\n";
        assert!(matches_base(
            &reformatted,
            DocClass::UserDoc,
            crate::paths::digest(base_empty_header.as_bytes()),
        ));
        let bom_crlf = format!("\u{feff}---\r\n{ID_FIELD}: {note}\r\n---\r\n# Body\r\n");
        assert!(matches_base(
            &bom_crlf,
            DocClass::UserDoc,
            crate::paths::digest("\u{feff}# Body\r\n".as_bytes()),
        ));
        assert!(matches_base(
            &bom_crlf,
            DocClass::UserDoc,
            crate::paths::digest("\u{feff}---\r\n---\r\n# Body\r\n".as_bytes()),
        ));
        let body_frontmatter =
            format!("---\n\n{ID_FIELD}: {note}\n\n---\n---\ntitle: Manual\n---\n# Body\n");
        assert!(matches_base(
            &body_frontmatter,
            DocClass::UserDoc,
            crate::paths::digest("---\n---\n---\ntitle: Manual\n---\n# Body\n".as_bytes()),
        ));
        assert!(matches_base(
            &body_frontmatter,
            DocClass::UserDoc,
            crate::paths::digest("---\n\n\n---\n---\ntitle: Manual\n---\n# Body\n".as_bytes()),
        ));
        let with_field = format!("---\nstatus: draft\n{ID_FIELD}: {note}\n---\n# Body\n");
        assert!(matches_base(
            &with_field,
            DocClass::UserDoc,
            crate::paths::digest("---\nstatus: draft\n---\n# Body\n".as_bytes()),
        ));
        assert!(!matches_base(
            &with_field,
            DocClass::UserDoc,
            crate::paths::digest("# Different\n".as_bytes()),
        ));
    }
}
