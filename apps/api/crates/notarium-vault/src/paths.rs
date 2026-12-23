use std::path::{Component, Path, PathBuf};

use notarium_canonical::vault::{MAX_RELATIVE_PATH_BYTES, VaultFileStamp, VaultPath};
use notarium_core::{
    DomainError, DomainResult,
    error::ValidationReason,
    ids::{ContentDigest, RevisionId},
};
use notarium_syntax::{
    ability::{ABILITIES_FOLDER_SLUG, FolderName},
    unicode::{PortableFilename, lookup_key},
};

use crate::filesystem::{FileIdentity, FileStamp};

pub(crate) const GIT_LOCK: &str = ".git/index.lock";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PathUse {
    Notes,
    Reserved,
    Ignore,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ReservedKind {
    Notarium,
    AbilityDir,
}

/// Match a watcher event to the same portable names that block publication.
/// This key only schedules a retry. All file operations use the exact spelling.
pub(crate) fn watcher_key(path: &Path) -> PathBuf {
    path.to_str()
        .map_or_else(|| path.to_owned(), |name| PathBuf::from(lookup_key(name)))
}

/// A differently spelled reserved name can block a publication even on
/// a case-sensitive filesystem. Its removal needs to wake the worker.
pub(crate) fn watcher_use(path: &Path) -> PathUse {
    let usage = path_use(path);
    if usage == PathUse::Ignore && path_use(&watcher_key(path)) == PathUse::Reserved {
        return PathUse::Reserved;
    }
    usage
}

/// Classify a normalized or exact vault-relative path into a reserved tree.
/// Returns the kind (`Notarium` vs `AbilityDir`) and the count of components
/// up to and including the reserved directory component.
pub(crate) fn reserved_kind(path: &Path) -> Option<(ReservedKind, usize)> {
    let mut parts = path.components();
    let Component::Normal(first) = parts.next()? else {
        return None;
    };
    let first_str = first.to_str();
    match first_str.map(FolderName::classify) {
        Some(FolderName::Notarium) => {
            return parts
                .all(|part| matches!(part, Component::Normal(_)))
                .then_some((ReservedKind::Notarium, 1));
        }
        Some(FolderName::Abilities | FolderName::ProjectAbilities) => {
            return parts
                .all(|part| matches!(part, Component::Normal(_)))
                .then_some((ReservedKind::AbilityDir, 1));
        }
        _ => {}
    }
    if first == ".git" || first.as_encoded_bytes().starts_with(b".") {
        return None;
    }
    let mut index = 1usize;
    while let Some(part) = parts.next() {
        index += 1;
        let Component::Normal(name) = part else {
            return None;
        };
        if name == ABILITIES_FOLDER_SLUG {
            return parts
                .all(|rest| matches!(rest, Component::Normal(_)))
                .then_some((ReservedKind::AbilityDir, index));
        }
        if name.as_encoded_bytes().starts_with(b".") {
            return None;
        }
    }
    None
}

pub(crate) fn path_use(path: &Path) -> PathUse {
    if reserved_kind(path).is_some() {
        return PathUse::Reserved;
    }
    let mut parts = path.components();
    let Some(Component::Normal(first)) = parts.next() else {
        return PathUse::Ignore;
    };
    if first == ".git" || first.as_encoded_bytes().starts_with(b".") {
        return PathUse::Ignore;
    }
    for part in parts {
        let Component::Normal(name) = part else {
            return PathUse::Ignore;
        };
        if name.as_encoded_bytes().starts_with(b".") {
            return PathUse::Ignore;
        }
    }
    PathUse::Notes
}

pub(crate) fn is_note(path: &Path) -> bool {
    path_use(path) == PathUse::Notes
        && path
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("md"))
        && !path
            .file_stem()
            .and_then(|name| name.to_str())
            .map(lookup_key)
            .and_then(|stem| {
                stem.rsplit_once(".conflict-")
                    .map(|(_, id)| RevisionId::parse_v1(id).is_ok())
            })
            .unwrap_or(false)
}

pub(crate) fn note_path(folders: &[String], slug: &str) -> DomainResult<PathBuf> {
    let mut path = PathBuf::new();
    for folder in folders {
        path.push(PortableFilename::parse(folder)?.as_str());
    }
    path.push(PortableFilename::note_slug(slug)?.as_str());
    if !is_note(&path) {
        return Err(DomainError::validation(
            ValidationReason::InvalidPathComponent,
        ));
    }
    vault_path(&path)?;
    Ok(path)
}

/// Store slashes on every platform. Use the portable Unicode key even on
/// case-sensitive volumes so a bound vault can be copied to other filesystems.
pub(crate) fn vault_path(path: &Path) -> DomainResult<VaultPath> {
    let invalid = || DomainError::validation(ValidationReason::InvalidPathComponent);
    let mut relative = String::new();
    let mut key = String::new();
    for component in path.components() {
        let Component::Normal(component) = component else {
            return Err(invalid());
        };
        let component = component.to_str().ok_or_else(invalid)?;
        PortableFilename::parse(component)?;
        if !relative.is_empty() {
            relative.push('/');
            key.push('/');
        }
        relative.push_str(component);
        key.push_str(&lookup_key(component));
        if relative.len() > MAX_RELATIVE_PATH_BYTES || key.len() > MAX_RELATIVE_PATH_BYTES {
            return Err(invalid());
        }
    }
    if relative.is_empty() {
        return Err(invalid());
    }
    Ok(VaultPath { relative, key })
}

pub(crate) fn digest(bytes: &[u8]) -> ContentDigest {
    ContentDigest::from_bytes(*blake3::hash(bytes).as_bytes())
}

pub(crate) fn file_identity(identity: &FileIdentity) -> ContentDigest {
    let mut hash = blake3::Hasher::new_derive_key("notarium v1 vault file identity");
    hash.update(&identity.volume.to_be_bytes());
    hash.update(&identity.file.to_be_bytes());
    ContentDigest::from_bytes(*hash.finalize().as_bytes())
}

pub(crate) fn file_stamp(stamp: &FileStamp) -> VaultFileStamp {
    let seconds = stamp.mtime_ns.div_euclid(1_000_000_000);
    let nanos = stamp.mtime_ns.rem_euclid(1_000_000_000);
    VaultFileStamp {
        identity: file_identity(&stamp.identity),
        size: stamp.size,
        mtime_seconds: i64::try_from(seconds)
            .expect("supported filesystem timestamps fit signed seconds"),
        mtime_nanos: nanos as u32,
        digest: stamp.digest,
    }
}

/// mtime may change when a volume updates metadata during the exchange. An
/// equal digest and object identity still prove which inode was displaced.
pub(crate) fn same_file(recorded: &VaultFileStamp, actual: &FileStamp) -> bool {
    recorded.identity == file_identity(&actual.identity)
        && recorded.digest == actual.digest
        && recorded.size == actual.size
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use notarium_core::{DomainError, error::ValidationReason, ids::RevisionId};

    use super::{
        PathUse, ReservedKind, is_note, note_path, path_use, reserved_kind, vault_path, watcher_use,
    };

    #[test]
    fn rejects_oversized_relative_paths_and_folded_keys() {
        // U+0130 folds to three UTF-8 bytes while its spelling takes two.
        for segment in ["a".repeat(255), "İ".repeat(100)] {
            let folders = vec![segment; 128];
            let path = Path::new(&folders.join("/")).join("note.md");
            let invalid = DomainError::validation(ValidationReason::InvalidPathComponent);
            assert_eq!(vault_path(&path).unwrap_err(), invalid);
            assert_eq!(note_path(&folders, "note").unwrap_err(), invalid);
        }
    }

    #[test]
    fn path_use_classifies_root_project_and_nested_ability_directories() {
        for reserved in [
            ".notarium/fields/schema.yaml",
            ".abilities/audit.md",
            ".project-abilities/audit.md",
            "team/.abilities/audit.md",
            "team/docs/.abilities/audit.md",
            "team/docs/deep/.abilities/audit.md",
        ] {
            assert_eq!(
                path_use(Path::new(reserved)),
                PathUse::Reserved,
                "{reserved}"
            );
            assert_eq!(
                watcher_use(Path::new(reserved)),
                PathUse::Reserved,
                "{reserved}"
            );
        }
        for case_reserved in [
            ".Project-Abilities/Audit.md",
            "Team/Docs/.ABILITIES/Audit.md",
            ".NOTARIUM/fields/schema.yaml",
        ] {
            assert_eq!(
                path_use(Path::new(case_reserved)),
                PathUse::Ignore,
                "{case_reserved}"
            );
            assert_eq!(
                watcher_use(Path::new(case_reserved)),
                PathUse::Reserved,
                "{case_reserved}"
            );
        }
        for ignored in [
            ".git/HEAD",
            ".hidden/audit.md",
            "team/.project-abilities/audit.md",
            "team/.hidden/.abilities/audit.md",
            "team/docs/.notarium/fields/schema.yaml",
        ] {
            assert_eq!(path_use(Path::new(ignored)), PathUse::Ignore, "{ignored}");
            assert_eq!(
                watcher_use(Path::new(ignored)),
                PathUse::Ignore,
                "{ignored}"
            );
        }
        assert_eq!(
            reserved_kind(Path::new(".notarium/.abilities/audit.md")),
            Some((ReservedKind::Notarium, 1))
        );
        assert_eq!(
            reserved_kind(Path::new(".notarium/.project-abilities/audit.md")),
            Some((ReservedKind::Notarium, 1))
        );
        assert_eq!(
            reserved_kind(Path::new("team/docs/.abilities/audit.md")),
            Some((ReservedKind::AbilityDir, 3))
        );
        assert_eq!(path_use(Path::new("team/docs/note.md")), PathUse::Notes);
    }

    #[test]
    fn is_note_rejects_case_varied_conflict_copy_names() {
        let rev = RevisionId::from_bytes([7; 16]);
        let lower = format!("note.conflict-{rev}.md");
        let upper_marker = format!("note.CONFLICT-{rev}.md");
        let all_upper = format!("NOTE.CONFLICT-{}.MD", rev.as_str().to_ascii_uppercase());
        assert!(!is_note(Path::new(&lower)));
        assert!(!is_note(Path::new(&upper_marker)));
        assert!(!is_note(Path::new(&all_upper)));
        assert!(is_note(Path::new("note.CONFLICT-not-a-rev.md")));
    }
}
