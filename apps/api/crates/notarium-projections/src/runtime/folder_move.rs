use std::collections::BTreeSet;

use notarium_core::{
    DomainError,
    error::{PortError, ValidationReason},
    ids::FolderId,
};

use crate::index::{IndexView, L0Delta, NotePartition, PostingKey};

use super::{checkpoint_error, records::FolderCatalog};

/// A move or project mark preserves each note's immediate parent, class
/// and lifecycle. Shift only the relevant bitmaps, keeping nested projects
/// and Space services in their own partitions.
pub(super) fn apply_active_transition(
    old_folders: &FolderCatalog,
    folders: &mut FolderCatalog,
    changed_folders: &[FolderId],
    index: &IndexView,
    delta: &mut L0Delta,
) -> Result<bool, PortError> {
    let [moved] = changed_folders else {
        return Ok(false);
    };
    let Some((old, new)) = old_folders.rows.get(moved).zip(folders.rows.get(moved)) else {
        return Ok(false);
    };
    if old.parent_folder_id.is_none() != new.parent_folder_id.is_none()
        || (old.parent_folder_id == new.parent_folder_id && old.is_project == new.is_project)
        || old.dense_folder_id != new.dense_folder_id
    {
        return Ok(false);
    }

    let before = old_folders.location(moved)?;
    let after = folders.location(moved)?;
    if before.trashed
        || after.trashed
        || (before.partition == NotePartition::SpaceService)
            != (after.partition == NotePartition::SpaceService)
    {
        return Ok(false);
    }
    let mut members = index
        .posting(&PostingKey::FolderSubtree(old.dense_folder_id))
        .map_err(checkpoint_error)?;
    let count = old.active_note_count;
    let old_ancestors: BTreeSet<_> = before.ids.iter().skip(1).collect();
    let new_ancestors: BTreeSet<_> = after.ids.iter().skip(1).collect();
    for (ancestors, include) in [
        (old_ancestors.difference(&new_ancestors), false),
        (new_ancestors.difference(&old_ancestors), true),
    ] {
        for ancestor in ancestors.copied() {
            let row = folders
                .rows
                .get_mut(ancestor)
                .ok_or(DomainError::ResourceNotFound)?;
            row.active_note_count = if include {
                row.active_note_count.checked_add(count)
            } else {
                row.active_note_count.checked_sub(count)
            }
            .ok_or_else(|| DomainError::validation(ValidationReason::InvalidState))?;
            delta.set_membership(
                PostingKey::FolderSubtree(row.dense_folder_id),
                &members,
                include,
            );
        }
    }
    if before.partition != after.partition {
        let source = PostingKey::from(before.partition);
        index
            .and_posting_inplace(&mut members, &source)
            .map_err(checkpoint_error)?;
        delta.set_membership(source, &members, false);
        delta.set_membership(after.partition.into(), &members, true);
    }
    Ok(true)
}
