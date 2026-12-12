//! Only unpublished generations have a closed set of files. A live installation
//! can already have WAL files, projection generations and new publications.
use cap_fs_ext::DirExt;
use cap_std::fs::Dir;
use notarium_core::{
    epoch::local_blob_shard,
    error::{PortError, ValidationReason},
    ports::CallBudget,
};
use rusqlite::Connection;

use super::pending_file_len;
use crate::{
    backup_format::{invalid, io_error},
    import::check_cancelled,
    sqlite_range::sql_error,
};

fn unexpected() -> PortError {
    invalid(ValidationReason::InvalidState)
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
    require_entries(&db, 4)?;
    pending_file_len(&db, "canonical.sqlite")?;
    pending_file_len(&db, "control.sqlite")?;
    for lock in ["canonical-owner.lock", "control.sqlite.write.lock"] {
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
        .map(|db| {
            db.prepare(
                "SELECT 1 FROM blob_publications
             WHERE space_id=?1 AND publication_id=?2 AND compressed_size=?3 AND state='active'",
            )
        })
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
                let id = file.strip_suffix(".zst").ok_or_else(unexpected)?;
                let bytes =
                    i64::try_from(pending_file_len(&shard, file)?).map_err(|_| unexpected())?;
                if name != local_blob_shard(id).as_str() {
                    return Err(unexpected());
                }
                if let Some(query) = &mut membership
                    && !query.exists((space_id, id, bytes)).map_err(sql_error)?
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
