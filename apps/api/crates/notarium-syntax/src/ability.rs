//! Project handles, reserved folder names and Markdown ability notes.
use crate::unicode::{lookup_key, validate_segment_characters, validate_segment_length};
use notarium_core::{
    DomainError, DomainResult,
    classes::AbilityKind,
    error::ValidationReason,
    ids::{NoteId, SpaceId},
    ports::{
        AbilityIdentity, AbilitySkillLink, MAX_ATTACHED_SKILLS, MAX_PROJECT_DISPLAY_NAME_BYTES,
    },
    value::YamlValue,
};
use std::collections::{BTreeMap, BTreeSet};

pub const ABILITIES_FOLDER_SLUG: &str = ".abilities";
pub const PROJECT_ABILITIES_FOLDER_SLUG: &str = ".project-abilities";
pub const NOTARIUM_FOLDER_SLUG: &str = ".notarium";
pub const FOLDER_COVER_SLUG: &str = "index";
pub const MAX_ABILITY_NAME_BYTES: usize = 128;
const MAX_ABILITY_NAME_PREFOLD_BYTES: usize = MAX_ABILITY_NAME_BYTES * 4;
pub const MAX_ABILITY_DESCRIPTION_BYTES: usize = 512;

/// Returns `true` when `raw` normalizes to the reserved folder-cover stem (`index`).
pub fn is_folder_cover_slug(raw: &str) -> bool {
    lookup_key(raw) == FOLDER_COVER_SLUG
}

/// A Space and its root project have distinct ability directories.
pub const fn project_abilities_folder_slug(is_root: bool) -> &'static str {
    if is_root {
        PROJECT_ABILITIES_FOLDER_SLUG
    } else {
        ABILITIES_FOLDER_SLUG
    }
}

/// Folded name only. The parent determines which service owns the folder.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
#[repr(u8)]
pub enum FolderName {
    #[default]
    Ordinary,
    Abilities,
    ProjectAbilities,
    Notarium,
}

impl FolderName {
    pub fn classify(slug_fold: &str) -> Self {
        match slug_fold {
            ABILITIES_FOLDER_SLUG => Self::Abilities,
            PROJECT_ABILITIES_FOLDER_SLUG => Self::ProjectAbilities,
            NOTARIUM_FOLDER_SLUG => Self::Notarium,
            _ => Self::Ordinary,
        }
    }
}

/// Reserved names cannot be used for a project or a project handle.
pub fn is_reserved_folder(slug_fold: &str) -> bool {
    FolderName::classify(slug_fold) != FolderName::Ordinary
}

/// Classify one folder in a Space-relative path for import and publication.
pub fn is_reserved_path_component(slug_fold: &str, root_child: bool) -> bool {
    match FolderName::classify(slug_fold) {
        FolderName::Abilities => true,
        FolderName::ProjectAbilities | FolderName::Notarium => root_child,
        FolderName::Ordinary => false,
    }
}

/// Validate a logical project segment and return its Space-wide lookup key.
/// Device names such as `con` are valid in this namespace.
pub fn project_slug_key(raw: &str) -> DomainResult<String> {
    validate_segment_length(raw)?;
    validate_segment_characters(raw)?;
    let key = lookup_key(raw);
    // A rename records this key as an independently validated alias.
    validate_segment_length(&key)?;
    if is_reserved_folder(&key) {
        return Err(DomainError::validation(
            ValidationReason::InvalidPathComponent,
        ));
    }
    Ok(key)
}

/// A public name is independent of the project's logical and physical slugs.
pub fn validate_project_display_name(raw: &str) -> DomainResult<()> {
    validate_display_name(raw, MAX_PROJECT_DISPLAY_NAME_BYTES)
}

/// Root names must also fit the archive's short inline column budget.
pub fn validate_root_project_display_name(raw: &str) -> DomainResult<()> {
    validate_display_name(raw, 256)
}

fn validate_display_name(raw: &str, max_bytes: usize) -> DomainResult<()> {
    if raw.len() > max_bytes {
        return Err(DomainError::validation(ValidationReason::InvalidRange));
    }
    if raw.trim().is_empty() || raw.chars().any(char::is_control) {
        return Err(DomainError::validation(
            ValidationReason::InvalidPathComponent,
        ));
    }
    Ok(())
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ParsedAbilityFrontmatter {
    pub kind: AbilityKind,
    pub name: String,
    pub description: Option<String>,
    pub skills: Vec<AbilitySkillLink>,
}

pub fn normalize_ability_name(raw: &str) -> DomainResult<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.len() > MAX_ABILITY_NAME_PREFOLD_BYTES
        || trimmed
            .chars()
            .any(|c| c.is_control() || c == '/' || c == '\\')
    {
        return Err(DomainError::validation(ValidationReason::InvalidState));
    }
    let lowered = lookup_key(trimmed);
    if lowered.len() > MAX_ABILITY_NAME_BYTES || lowered == "." || lowered == ".." {
        return Err(DomainError::validation(ValidationReason::InvalidState));
    }
    Ok(lowered)
}

pub fn parse_skill_link(raw: &str) -> DomainResult<AbilitySkillLink> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.len() > MAX_ABILITY_NAME_PREFOLD_BYTES
        || trimmed.chars().any(char::is_control)
    {
        return Err(DomainError::validation(ValidationReason::InvalidState));
    }
    if let Some(sys) = trimmed.strip_prefix("system:") {
        if !AbilityIdentity::validate_system_name(sys) {
            return Err(DomainError::validation(ValidationReason::InvalidState));
        }
        return Ok(AbilitySkillLink::System(sys.to_owned()));
    }
    if let Some(rest) = trimmed.strip_prefix("note:") {
        let Some((space, note)) = rest.split_once(':') else {
            return Err(DomainError::validation(ValidationReason::InvalidState));
        };
        return Ok(AbilitySkillLink::Note {
            space_id: Some(SpaceId::parse(space)?),
            note_id: NoteId::parse(note)?,
        });
    }
    if let Ok(note_id) = NoteId::parse(trimmed) {
        return Ok(AbilitySkillLink::Note {
            space_id: None,
            note_id,
        });
    }
    Ok(AbilitySkillLink::Slug(normalize_ability_name(trimmed)?))
}

pub fn format_skill_link(identity: &AbilityIdentity) -> String {
    identity.mute_key()
}

pub fn parse_ability_frontmatter(
    raw_fields: Option<&BTreeMap<String, YamlValue>>,
    fallback_slug: &str,
) -> DomainResult<ParsedAbilityFrontmatter> {
    let fields =
        raw_fields.ok_or_else(|| DomainError::validation(ValidationReason::InvalidState))?;
    let kind = match fields.get("kind") {
        Some(YamlValue::String(value)) => match value.trim().to_ascii_lowercase().as_str() {
            "role" => AbilityKind::Role,
            "skill" => AbilityKind::Skill,
            _ => return Err(DomainError::validation(ValidationReason::InvalidState)),
        },
        _ => return Err(DomainError::validation(ValidationReason::InvalidState)),
    };
    let name = match fields.get("name") {
        None | Some(YamlValue::Null) => normalize_ability_name(fallback_slug)?,
        Some(YamlValue::String(value)) => normalize_ability_name(value)?,
        _ => return Err(DomainError::validation(ValidationReason::InvalidState)),
    };
    let description = match fields.get("description") {
        None | Some(YamlValue::Null) => None,
        Some(YamlValue::String(value)) => {
            let trimmed = value.trim();
            if trimmed.is_empty() {
                None
            } else if trimmed.len() > MAX_ABILITY_DESCRIPTION_BYTES
                || crate::unicode::validate_content(trimmed).is_err()
            {
                return Err(DomainError::validation(ValidationReason::InvalidLimit));
            } else {
                Some(trimmed.to_owned())
            }
        }
        _ => return Err(DomainError::validation(ValidationReason::InvalidState)),
    };
    let mut skills = Vec::new();
    match fields.get("skills") {
        None | Some(YamlValue::Null) => {}
        Some(YamlValue::Sequence(items)) => {
            if kind == AbilityKind::Skill {
                if !items.is_empty() {
                    return Err(DomainError::validation(ValidationReason::InvalidState));
                }
            } else {
                let mut seen = BTreeSet::new();
                for item in items {
                    let YamlValue::String(raw) = item else {
                        return Err(DomainError::validation(ValidationReason::InvalidState));
                    };
                    let link = parse_skill_link(raw)?;
                    if seen.insert(link.clone()) {
                        skills.push(link);
                        if skills.len() > MAX_ATTACHED_SKILLS {
                            return Err(DomainError::validation(ValidationReason::InvalidLimit));
                        }
                    }
                }
            }
        }
        _ => return Err(DomainError::validation(ValidationReason::InvalidState)),
    }
    Ok(ParsedAbilityFrontmatter {
        kind,
        name,
        description,
        skills,
    })
}

fn yaml_double_quoted(value: &str) -> String {
    let mut out = String::with_capacity(value.len() + 2);
    out.push('"');
    for ch in value.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c.is_control() || matches!(c, '\u{0085}' | '\u{2028}' | '\u{2029}') => {
                use std::fmt::Write;
                let code = c as u32;
                if code <= 0xFFFF {
                    let _ = write!(out, "\\u{code:04X}");
                } else {
                    let _ = write!(out, "\\U{code:08X}");
                }
            }
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

pub fn render_ability_markdown(
    kind: AbilityKind,
    name: &str,
    description: Option<&str>,
    skills: &[AbilityIdentity],
    body: &str,
) -> String {
    let mut out = String::from("---\n");
    let kind_str = match kind {
        AbilityKind::Role => "role",
        AbilityKind::Skill => "skill",
    };
    out.push_str("kind: ");
    out.push_str(kind_str);
    out.push('\n');
    out.push_str("name: ");
    out.push_str(&yaml_double_quoted(name));
    out.push('\n');
    if let Some(desc) = description.map(str::trim).filter(|s| !s.is_empty()) {
        out.push_str("description: ");
        out.push_str(&yaml_double_quoted(desc));
        out.push('\n');
    }
    if kind == AbilityKind::Role && !skills.is_empty() {
        out.push_str("skills:\n");
        for skill in skills {
            out.push_str("  - ");
            out.push_str(&yaml_double_quoted(&format_skill_link(skill)));
            out.push('\n');
        }
    }
    out.push_str("---\n");
    let trimmed_body = body.trim_start_matches('\n');
    out.push_str(trimmed_body);
    if !out.ends_with('\n') {
        out.push('\n');
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::frontmatter::analyze;
    use notarium_core::model::NoteRef;

    #[test]
    fn project_handles_and_physical_filenames_have_distinct_reservations() {
        use crate::unicode::PortableFilename;

        for handle in ["con", "CON.md", "LPT1", "aux.data"] {
            project_slug_key(handle).unwrap();
            assert!(PortableFilename::parse(handle).is_err());
        }
        for invalid in [
            "", ".", "..", "a/", "a\\b", "s:name", "end.", "end ", "a|b", "a<b", "a>b", "a?b",
            "a*b", "a\"b", "a\0b", "a\u{85}b",
        ] {
            assert!(project_slug_key(invalid).is_err(), "{invalid:?}");
            assert!(PortableFilename::parse(invalid).is_err(), "{invalid:?}");
        }
        assert_eq!(project_slug_key("Straße").unwrap(), "strasse");
        project_slug_key(&"a".repeat(255)).unwrap();
        assert!(project_slug_key(&"a".repeat(256)).is_err());
        // Case folding expands each character from two bytes to three.
        project_slug_key(&"\u{0130}".repeat(85)).unwrap();
        assert!(project_slug_key(&"\u{0130}".repeat(86)).is_err());
        validate_root_project_display_name(&"🗂".repeat(64)).unwrap();
        assert!(validate_root_project_display_name(&"🗂".repeat(65)).is_err());
        for invalid in ["", "  ", "\n", "a\tb"] {
            assert!(validate_root_project_display_name(invalid).is_err());
        }
    }

    #[test]
    fn service_paths_use_folded_names_and_distinguish_the_space_root() {
        assert_eq!(project_abilities_folder_slug(true), ".project-abilities");
        assert_eq!(project_abilities_folder_slug(false), ".abilities");
        for (raw, expected, reserved_at_root, reserved_in_subfolder) in [
            (".ABILITIEſ", FolderName::Abilities, true, true),
            (
                ".Project-Abilities",
                FolderName::ProjectAbilities,
                true,
                false,
            ),
            (".NOTARIUM", FolderName::Notarium, true, false),
            ("Team", FolderName::Ordinary, false, false),
            (".abilities-backup", FolderName::Ordinary, false, false),
        ] {
            let key = lookup_key(raw);
            assert_eq!(FolderName::classify(&key), expected);
            assert_eq!(is_reserved_path_component(&key, true), reserved_at_root);
            assert_eq!(
                is_reserved_path_component(&key, false),
                reserved_in_subfolder
            );
            assert_eq!(is_reserved_folder(&key), reserved_at_root);
            assert_eq!(project_slug_key(raw).is_err(), reserved_at_root);
        }
    }

    #[test]
    fn roundtrips_role_with_system_and_note_skills() {
        let sp = SpaceId::from_bytes([1; 16]);
        let nt = NoteId::from_bytes([2; 16]);
        let skills = vec![
            AbilityIdentity::System {
                name: "research-evidence".into(),
            },
            AbilityIdentity::Note {
                note: NoteRef {
                    space_id: sp.clone(),
                    note_id: nt.clone(),
                },
            },
        ];
        let md = render_ability_markdown(
            AbilityKind::Role,
            "backend-engineer",
            Some("Rust \"core\" role"),
            &skills,
            "# Backend Engineer\n\nWrite clean Rust.\n",
        );
        let header = analyze(&md, notarium_core::classes::DocClass::Skill).unwrap();
        let parsed = parse_ability_frontmatter(header.fields.as_ref(), "fallback").unwrap();
        assert_eq!(parsed.kind, AbilityKind::Role);
        assert_eq!(parsed.name, "backend-engineer");
        assert_eq!(parsed.description.as_deref(), Some("Rust \"core\" role"));
        assert_eq!(
            parsed.skills,
            vec![
                AbilitySkillLink::System("research-evidence".into()),
                AbilitySkillLink::Note {
                    space_id: Some(sp),
                    note_id: nt,
                },
            ]
        );
    }

    #[test]
    fn rejects_skills_attached_to_a_skill() {
        let md = "---\nkind: skill\nname: cyclic\nskills:\n  - other\n---\nBody\n";
        let header = analyze(md, notarium_core::classes::DocClass::Skill).unwrap();
        assert!(parse_ability_frontmatter(header.fields.as_ref(), "cyclic").is_err());
    }

    #[test]
    fn rejects_ability_name_that_exceeds_limit_after_lowercasing() {
        // 43x U+0130 is 86 UTF-8 bytes before lowercasing, 129 bytes after.
        let expanding = "\u{0130}".repeat(43);
        assert!(expanding.len() <= MAX_ABILITY_NAME_BYTES);
        assert!(expanding.to_lowercase().len() > MAX_ABILITY_NAME_BYTES);
        assert!(normalize_ability_name(&expanding).is_err());
    }

    #[test]
    fn twelve_char_and_sixteen_hex_skill_names_parse_as_slugs_not_legacy_note_ids() {
        for slug in [
            "architecture",
            "rust-testing",
            "code-reviews",
            "deadbeef01234567",
        ] {
            assert_eq!(
                parse_skill_link(slug).unwrap(),
                AbilitySkillLink::Slug(slug.to_owned()),
                "slug {slug} must not be hijacked by legacy NoteId::parse"
            );
        }
        let v1_note = NoteId::from_bytes([7; 16]);
        assert_eq!(
            parse_skill_link(v1_note.as_str()).unwrap(),
            AbilitySkillLink::Note {
                space_id: None,
                note_id: v1_note,
            }
        );
        // Cross-Space note links require native v1 IDs and reject legacy spellings.
        let sp = SpaceId::from_bytes([9; 16]);
        let scoped_note = NoteId::from_bytes([10; 16]);
        let scoped = format!("note:{}:{}", sp.as_str(), scoped_note.as_str());
        assert_eq!(
            parse_skill_link(&scoped).unwrap(),
            AbilitySkillLink::Note {
                space_id: Some(sp.clone()),
                note_id: scoped_note,
            }
        );
        let legacy = format!("note:{}:architecture", sp.as_str());
        assert!(parse_skill_link(&legacy).is_err());
    }

    #[test]
    fn normalize_ability_name_uses_unicode_lookup_key_parity() {
        // NFC vs NFD and Unicode case-folding (`Straße` == `strasse`) must collapse identically.
        let nfc = "caf\u{00E9}-skill";
        let nfd = "cafe\u{0301}-skill";
        assert_eq!(
            normalize_ability_name(nfc).unwrap(),
            normalize_ability_name(nfd).unwrap()
        );
        assert_eq!(
            normalize_ability_name("Stra\u{00DF}e").unwrap(),
            normalize_ability_name("STRASSE").unwrap()
        );
    }
}
