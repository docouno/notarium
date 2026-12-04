//! Frontmatter parsing and rendering for `.abilities/*.md` ability notes.
use notarium_core::{
    DomainError, DomainResult,
    classes::AbilityKind,
    error::ValidationReason,
    ids::{NoteId, SpaceId},
    ports::{AbilityIdentity, AbilitySkillLink, MAX_ATTACHED_SKILLS},
    value::YamlValue,
};
use std::collections::{BTreeMap, BTreeSet};

pub const ABILITIES_FOLDER_SLUG: &str = ".abilities";
pub const MAX_ABILITY_NAME_BYTES: usize = 128;
const MAX_ABILITY_NAME_PREFOLD_BYTES: usize = MAX_ABILITY_NAME_BYTES * 4;
pub const MAX_ABILITY_DESCRIPTION_BYTES: usize = 512;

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
    let lowered = crate::unicode::lookup_key(trimmed);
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
    if let Ok(note_id) = NoteId::parse_v1(trimmed) {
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
        // Legacy note IDs remain unambiguously addressable via `note:<space>:<note>`.
        let sp = SpaceId::from_bytes([9; 16]);
        let legacy = format!("note:{}:architecture", sp.as_str());
        assert_eq!(
            parse_skill_link(&legacy).unwrap(),
            AbilitySkillLink::Note {
                space_id: Some(sp),
                note_id: NoteId::parse("architecture").unwrap(),
            }
        );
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
