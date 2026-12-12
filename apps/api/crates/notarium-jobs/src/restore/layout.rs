//! Only unpublished generations have a closed set of files. A live installation
//! can already have WAL files, projection generations and new publications.
use std::collections::HashSet;

use cap_fs_ext::DirExt;
use cap_std::fs::Dir;
use notarium_canonical::blobs::valid_publication;
use notarium_core::{
    epoch::local_blob_shard,
    error::{PortError, ValidationReason},
    ports::CallBudget,
};
use rusqlite::Connection;

use super::{Journal, LOCAL_MANIFEST, RESTORED_PUBLICATION, pending_file_len};
use crate::{
    backup_format::{invalid, io_error},
    import::check_cancelled,
    sqlite_range::sql_error,
};

fn unexpected() -> PortError {
    invalid(ValidationReason::InvalidState)
}

const IMAGES: [&str; 2] = ["canonical.sqlite", "control.sqlite"];
const LOCKS: [&str; 2] = ["canonical-owner.lock", "control.sqlite.write.lock"];

// Before the database commits, a restored publication can exist only on
// disk. Its ID ties the index position to this random generation and Space,
// so a retry can recognize its own files without a second per-blob journal.
// The archive limit of 20 million records fits in the final eight hex digits.
pub(super) fn restored_publication(generation: &str, space: &str, ordinal: u32) -> String {
    let mut hash = blake3::Hasher::new();
    hash.update(generation.as_bytes());
    hash.update(space.as_bytes());
    hash.update(&ordinal.to_be_bytes());
    format!("pub_{}{:08x}", &hash.finalize().to_hex()[..24], ordinal)
}

fn publication<'a>(shard: &str, file: &'a str) -> Result<&'a str, PortError> {
    let id = file.strip_suffix(".zst").ok_or_else(unexpected)?;
    if !valid_publication(id) || local_blob_shard(id) != shard {
        return Err(unexpected());
    }
    Ok(id)
}

fn lower_hex(name: &str, len: usize) -> bool {
    name.len() == len
        && name
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

enum BuildEntry {
    Directory,
    File,
    EmptyLock,
}

// A crash can leave missing components, empty shards and incomplete files.
// Rotated publication names may only exist on disk until SQLite commits.
// Check the entire tree first, then unlink only recognized entries through
// pinned directories. A new unexpected entry must never be swept up.
pub(super) fn clear_build(
    dir: &Dir,
    journal: &Journal,
    provisioned_keys: Option<&[String]>,
    expected_blobs: u64,
    check: impl Fn() -> Result<(), PortError>,
) -> Result<(), PortError> {
    use BuildEntry::*;

    let spaces: HashSet<_> = journal
        .histories
        .iter()
        .map(|c| c.scope.space_id.as_str())
        .collect();
    let keys =
        provisioned_keys.map(|files| files.iter().map(String::as_str).collect::<HashSet<_>>());
    for remove in [false, true] {
        check()?;
        let mut remaining = expected_blobs;
        walk_build(dir, &[], remove, &mut |parent, name| {
            check()?;
            Ok(match (parent, name) {
                ([], "v1" | "blobs" | "staging")
                | (["staging"], "artifacts")
                | (["staging", "artifacts"], "backups") => Directory,
                ([], LOCAL_MANIFEST) => File,
                ([], "v1-restore-in-progress") if journal.existing.is_some() => File,
                (["v1"], _) if LOCKS.contains(&name) => EmptyLock,
                (["v1"], _)
                    if IMAGES.into_iter().any(|db| {
                        matches!(
                            name.strip_prefix(db),
                            Some("" | "-journal" | "-wal" | "-shm")
                        )
                    }) =>
                {
                    File
                }
                ([], "secret-keyring") if keys.is_some() => Directory,
                (["secret-keyring"], "active.json") => File,
                (["secret-keyring"], "keys") => Directory,
                (["secret-keyring", "keys"], _)
                    if keys.as_ref().is_some_and(|k| k.contains(name)) =>
                {
                    File
                }
                (["blobs"], ".pairing.json") => File,
                (["blobs"], ".staging") => Directory,
                (["blobs", ".staging"], _)
                    if name
                        .strip_prefix("pairing_s_")
                        .and_then(|s| s.strip_suffix("_0.tmp"))
                        .is_some_and(|s| lower_hex(s, 32)) =>
                {
                    File
                }
                (["blobs"], _) if spaces.contains(name) => Directory,
                (["blobs", space], _) if spaces.contains(*space) && lower_hex(name, 2) => Directory,
                (["blobs", space, shard], _) => {
                    remaining = remaining.checked_sub(1).ok_or_else(unexpected)?;
                    let id = publication(shard, name)?;
                    let ordinal =
                        u32::from_str_radix(&id[id.len() - 8..], 16).map_err(|_| unexpected())?;
                    if u64::from(ordinal) >= expected_blobs
                        || id != restored_publication(&journal.stage, space, ordinal)
                    {
                        return Err(unexpected());
                    }
                    File
                }
                _ => return Err(unexpected()),
            })
        })?;
    }
    Ok(())
}

fn walk_build(
    dir: &Dir,
    parent: &[&str],
    remove: bool,
    classify: &mut impl FnMut(&[&str], &str) -> Result<BuildEntry, PortError>,
) -> Result<(), PortError> {
    for entry in dir.entries().map_err(io_error)? {
        let name = entry.map_err(io_error)?.file_name();
        let name = name.to_str().ok_or_else(unexpected)?;
        let kind = classify(parent, name)?;
        if let BuildEntry::Directory = kind {
            let child = dir.open_dir_nofollow(name).map_err(io_error)?;
            let mut path = parent.to_vec();
            path.push(name);
            walk_build(&child, &path, remove, classify)?;
            if remove {
                child.remove_open_dir().map_err(io_error)?;
            }
        } else {
            if pending_file_len(dir, name)? != 0 && matches!(kind, BuildEntry::EmptyLock) {
                return Err(unexpected());
            }
            if remove {
                dir.remove_file(name).map_err(io_error)?;
            }
        }
    }
    Ok(())
}

fn require_entries(dir: &Dir, mut remaining: usize) -> Result<(), PortError> {
    for entry in dir.entries().map_err(io_error)? {
        entry.map_err(io_error)?;
        remaining = remaining.checked_sub(1).ok_or_else(unexpected)?;
    }
    if remaining != 0 {
        return Err(unexpected());
    }
    Ok(())
}

pub(super) fn check_files(
    dir: &Dir,
    provisioned_keys: Option<&[String]>,
    budget: &CallBudget,
) -> Result<(), PortError> {
    let db = dir.open_dir_nofollow("v1").map_err(io_error)?;
    // Both stores shut down with standalone images and leave empty lock files.
    require_entries(&db, IMAGES.len() + LOCKS.len())?;
    for image in IMAGES {
        pending_file_len(&db, image)?;
    }
    for lock in LOCKS {
        if pending_file_len(&db, lock)? != 0 {
            return Err(unexpected());
        }
    }
    if let Some(keys) = provisioned_keys {
        let keyring = dir.open_dir_nofollow("secret-keyring").map_err(io_error)?;
        require_entries(&keyring, 2)?;
        pending_file_len(&keyring, "active.json")?;
        let files = keyring.open_dir_nofollow("keys").map_err(io_error)?;
        require_entries(&files, keys.len())?;
        for key in keys {
            check_cancelled(&budget.cancellation)?;
            pending_file_len(&files, key)?;
        }
    }
    Ok(())
}

// Recovery has just checked each distinct expected path and its frame. On a
// fresh install, check path membership against the rotated publication index.
// In both cases each space and shard must own a file, bounding the walk by
// the verified record count without buffering names or rereading CAS bytes.
pub(super) fn check_blobs(
    dir: &Dir,
    mut remaining: u64,
    fresh: Option<&Connection>,
    budget: &CallBudget,
) -> Result<(), PortError> {
    let blobs = dir.open_dir_nofollow("blobs").map_err(io_error)?;
    pending_file_len(&blobs, ".pairing.json")?;
    require_entries(&blobs.open_dir_nofollow(".staging").map_err(io_error)?, 0)?;
    let mut membership = fresh
        .map(|db| db.prepare(&format!("{RESTORED_PUBLICATION} AND p.publication_id=?3")))
        .transpose()
        .map_err(sql_error)?;
    for entry in blobs.entries().map_err(io_error)? {
        let name = entry.map_err(io_error)?.file_name();
        if name == ".pairing.json" || name == ".staging" {
            continue;
        }
        let space_id = name.to_str().ok_or_else(unexpected)?;
        let space = blobs.open_dir_nofollow(space_id).map_err(io_error)?;
        let before_space = remaining;
        for entry in space.entries().map_err(io_error)? {
            let name = entry.map_err(io_error)?.file_name();
            let shard = space.open_dir_nofollow(&name).map_err(io_error)?;
            let before_shard = remaining;
            for entry in shard.entries().map_err(io_error)? {
                check_cancelled(&budget.cancellation)?;
                remaining = remaining.checked_sub(1).ok_or_else(unexpected)?;
                let file = entry.map_err(io_error)?.file_name();
                let file = file.to_str().ok_or_else(unexpected)?;
                let id = publication(name.to_str().ok_or_else(unexpected)?, file)?;
                let bytes =
                    i64::try_from(pending_file_len(&shard, file)?).map_err(|_| unexpected())?;
                if let Some(query) = &mut membership
                    && !query.exists((space_id, bytes, id)).map_err(sql_error)?
                {
                    return Err(unexpected());
                }
            }
            if remaining == before_shard {
                return Err(unexpected());
            }
        }
        if remaining == before_space {
            return Err(unexpected());
        }
    }
    if remaining != 0 {
        return Err(unexpected());
    }
    Ok(())
}
