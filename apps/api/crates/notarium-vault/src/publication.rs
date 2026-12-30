use std::{
    io,
    path::{Path, PathBuf},
};

use crate::{
    filesystem::{
        CapturedFile, FileStamp, ObservedFile, Publication, PublishMode, VaultDir, Withdrawal,
        path_error, same_file_content,
    },
    journal::{
        Action, ConflictReason, DesiredFile, Intent, Journal, PublishAction, PublishPurpose,
    },
    paths::digest,
};

pub(crate) enum SlotRead {
    Absent,
    File(ObservedFile),
    Unreadable,
}

pub(crate) fn read_slot(vault: &VaultDir, slot: &Path) -> io::Result<SlotRead> {
    if vault.entry_kind(slot)?.is_none() {
        return Ok(SlotRead::Absent);
    }
    match vault.read(slot, MAX_NOTE_BYTES) {
        Ok(Some(file)) => Ok(SlotRead::File(file)),
        Ok(None) => Ok(SlotRead::Absent),
        Err(error) if path_error(&error) => Ok(SlotRead::Unreadable),
        Err(error) => Err(error),
    }
}

/// Constrain each file read independently of the event queue and SQL writer.
pub(crate) const MAX_NOTE_BYTES: usize = notarium_core::document::MAX_BLOB_BYTES;

pub(crate) enum Placement {
    Applied {
        stamp: FileStamp,
        captured: Option<CapturedFile>,
    },
    Conflict(Option<PathBuf>),
}

/// Start with a durable intent even for no-replace creation. A filename slot
/// is never derived from a user's requested name.
pub(crate) fn plan(
    journal: &mut Journal,
    target: PathBuf,
    expected: Option<FileStamp>,
    desired: DesiredFile,
    purpose: PublishPurpose,
    retire: Option<(PathBuf, FileStamp)>,
) -> io::Result<Intent> {
    journal.plan_intent(
        target,
        Action::Publish(Box::new(PublishAction {
            desired,
            purpose,
            expected,
            staged: None,
            retire,
            abandoned: false,
        })),
    )
}

pub(crate) fn place(
    vault: &VaultDir,
    journal: &mut Journal,
    intent: &mut Intent,
    bytes: &[u8],
) -> io::Result<Placement> {
    let slot = slot(intent)?;
    let target = &intent.target;
    let Action::Publish(action) = &mut intent.action else {
        return Err(invalid());
    };
    let PublishAction {
        desired,
        purpose,
        expected,
        staged,
        abandoned,
        retire,
    } = action.as_mut();
    if *abandoned || digest(bytes) != desired.disk_digest {
        return Err(invalid());
    }
    let mode = match (&*purpose, retire.as_ref()) {
        (PublishPurpose::Conversion, _) => PublishMode::Conversion,
        (PublishPurpose::Note, Some((source, stamp))) => PublishMode::Retiring(source, stamp),
        _ => PublishMode::Regular,
    };
    let Some(stage) = staged else {
        let stamp = if vault.entry_kind(&slot)?.is_some() {
            match vault.read_durable_stage(&slot, MAX_NOTE_BYTES) {
                Ok(Some(file)) if file.stamp.digest == desired.disk_digest => file.stamp,
                Ok(_) => return Ok(Placement::Conflict(Some(slot))),
                Err(error) if crate::filesystem::path_error(&error) => {
                    return Ok(Placement::Conflict(Some(slot)));
                }
                Err(error) => return Err(error),
            }
        } else {
            if let Some(path) = vault.recovered_capture(&slot)? {
                return Ok(Placement::Conflict(Some(path)));
            }
            if expected.is_none() && vault.entry_kind(target)?.is_some() {
                return Ok(Placement::Conflict(None));
            }
            vault.prepare_parent(target, mode)?;
            vault.stage(target, &slot, bytes)?
        };
        *staged = Some(stamp);
        journal.save_intent(intent)?;
        return place(vault, journal, intent, bytes);
    };
    if let Some(applied) = already_published(vault, target, stage, expected.as_ref(), &slot)? {
        return Ok(applied);
    }
    match vault.publish(target, &slot, expected.as_ref(), stage, mode)? {
        Publication::Applied {
            published,
            displaced,
        } => Ok(Placement::Applied {
            stamp: published,
            captured: displaced,
        }),
        Publication::Conflict => {
            let preserved = capture_if_changed(vault, &slot, stage)?;
            Ok(Placement::Conflict(preserved))
        }
    }
}

/// Recover a stage whose bytes reached disk before its stamp reached the journal.
pub(crate) fn recover_stage_stamp(
    vault: &VaultDir,
    intent: &Intent,
) -> io::Result<Option<FileStamp>> {
    let Action::Publish(action) = &intent.action else {
        return Ok(None);
    };
    if action.staged.is_some() || action.abandoned {
        return Ok(None);
    }
    let stage = slot(intent)?;
    if vault.recovered_capture(&stage)?.is_some() {
        return Ok(None);
    }
    if vault.entry_kind(&stage)?.is_none() {
        return Ok(None);
    }
    match vault.read_durable_stage(&stage, MAX_NOTE_BYTES) {
        Ok(file) => Ok(file
            .filter(|file| file.stamp.digest == action.desired.disk_digest)
            .map(|file| file.stamp)),
        Err(error) if path_error(&error) => Ok(None),
        Err(error) => Err(error),
    }
}

fn has_stage_conflict(journal: &Journal, intent: &Intent) -> io::Result<bool> {
    let stage = slot(intent)?;
    Ok(journal
        .conflicts()
        .get(intent.target.to_string_lossy().as_ref())
        .is_some_and(|issue| {
            issue.reason == ConflictReason::ChangedWhilePublishing
                && issue.preserved_path.as_ref() == Some(&stage)
        }))
}

/// A no-replace preparation without any remaining file can be staged again.
pub(crate) fn is_empty_preparation(
    vault: &VaultDir,
    journal: &Journal,
    intent: &Intent,
) -> io::Result<bool> {
    let Action::Publish(action) = &intent.action else {
        return Ok(false);
    };
    if action.expected.is_some()
        || (action.staged.is_some() && action.retire.is_some())
        || action.abandoned
        || intent.disposing
    {
        return Ok(false);
    }
    let stage = slot(intent)?;
    if action.staged.is_none() {
        // Keep ordinary name collisions stable. A partial first write can
        // block its own retry only while its exact slot still exists.
        if !has_stage_conflict(journal, intent)? {
            return Ok(false);
        }
    } else if vault.entry_kind(&intent.target)?.is_some() {
        return Ok(false);
    }
    Ok(vault.entry_kind(&stage)?.is_none() && vault.recovered_capture(&stage)?.is_none())
}

pub(crate) fn recover_published(
    vault: &VaultDir,
    intent: &Intent,
) -> io::Result<Option<Placement>> {
    let Action::Publish(action) = &intent.action else {
        return Ok(None);
    };
    let PublishAction {
        staged: Some(staged),
        expected,
        ..
    } = action.as_ref()
    else {
        return Ok(None);
    };
    let slot = slot(intent)?;
    already_published(vault, &intent.target, staged, expected.as_ref(), &slot)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum StageStatus {
    Unapplied,
    Active(Option<PathBuf>),
}

/// A newer canonical head alone carries no evidence about the namespace.
/// A note still in its exact stage has neither claimed nor replaced the target.
pub(crate) fn stage_status(vault: &VaultDir, intent: &Intent) -> io::Result<StageStatus> {
    let Action::Publish(action) = &intent.action else {
        return Err(invalid());
    };
    let stage = slot(intent)?;
    if let Some(parked) = vault.recovered_capture(&stage)? {
        return Ok(StageStatus::Active(Some(parked)));
    }
    // Publication requires a durable stage stamp before any rename. An
    // unstamped intent has never touched the target, even if a partial
    // stage file remains on disk.
    if action.staged.is_none() {
        return Ok(StageStatus::Unapplied);
    }
    if let Some(expected) = &action.staged {
        match read_slot(vault, &stage)? {
            SlotRead::File(actual) => {
                return Ok(if same_file_content(expected, &actual.stamp) {
                    StageStatus::Unapplied
                } else {
                    StageStatus::Active(Some(stage))
                });
            }
            SlotRead::Unreadable => return Ok(StageStatus::Active(Some(stage))),
            SlotRead::Absent => {}
        }
    }
    match (&action.expected, read_slot(vault, &intent.target)?) {
        (None, SlotRead::Absent) => Ok(StageStatus::Unapplied),
        (Some(expected), SlotRead::File(actual)) if same_file_content(expected, &actual.stamp) => {
            Ok(StageStatus::Unapplied)
        }
        _ => Ok(StageStatus::Active(None)),
    }
}

fn already_published(
    vault: &VaultDir,
    target: &Path,
    staged: &FileStamp,
    expected: Option<&FileStamp>,
    slot: &Path,
) -> io::Result<Option<Placement>> {
    let SlotRead::File(current) = read_slot(vault, target)? else {
        return Ok(None);
    };
    if !same_file_content(&current.stamp, staged) {
        return Ok(None);
    }
    // A restart can see the new name before the namespace commit was
    // flushed. Make the recovered name durable before recording its stamp.
    vault.sync_parent(target)?;
    recover_installation(vault, current.stamp, expected, slot).map(Some)
}

/// Both a visible stage and its committed SQL observation prove the
/// installation. Neither one proves what is now in the capture slot.
pub(crate) fn recover_installation(
    vault: &VaultDir,
    stamp: FileStamp,
    expected: Option<&FileStamp>,
    slot: &Path,
) -> io::Result<Placement> {
    let mut captured = match read_slot(vault, slot)? {
        SlotRead::File(file) => {
            if !expected.is_some_and(|old| same_file_content(old, &file.stamp)) {
                return Ok(Placement::Conflict(Some(slot.to_owned())));
            }
            Some(CapturedFile {
                path: slot.to_owned(),
                stamp: file.stamp,
            })
        }
        SlotRead::Unreadable => return Ok(Placement::Conflict(Some(slot.to_owned()))),
        SlotRead::Absent => {
            if let Some(recovered) = vault.recovered_capture(slot)? {
                let Some(expected) = expected else {
                    return Ok(Placement::Conflict(Some(recovered)));
                };
                Some(CapturedFile {
                    path: slot.to_owned(),
                    stamp: expected.clone(),
                })
            } else {
                None
            }
        }
    };
    // A Unix exchange always leaves the displaced inode at the stage name.
    // Finding only the new target proves publication, not disposal. Carry
    // the old witness into cleanup so an absent slot stays in the journal.
    if cfg!(unix)
        && captured.is_none()
        && let Some(old) = expected
    {
        captured = Some(CapturedFile {
            path: slot.to_owned(),
            stamp: old.clone(),
        });
    }
    Ok(Placement::Applied { stamp, captured })
}

pub(crate) fn capture_if_changed(
    vault: &VaultDir,
    slot: &Path,
    stage: &FileStamp,
) -> io::Result<Option<PathBuf>> {
    if let Some(parked) = vault.recovered_capture(slot)? {
        return Ok(Some(parked));
    }
    match read_slot(vault, slot)? {
        SlotRead::File(file) if !same_file_content(&file.stamp, stage) => Ok(Some(slot.to_owned())),
        SlotRead::Unreadable => Ok(Some(slot.to_owned())),
        _ => Ok(None),
    }
}

pub(crate) enum Removal {
    Withdrawn(CapturedFile),
    Conflict(Option<PathBuf>),
}

pub(crate) fn remove(vault: &VaultDir, intent: &Intent) -> io::Result<Removal> {
    let Action::Withdraw { expected, .. } = &intent.action else {
        return Err(invalid());
    };
    let slot = slot(intent)?;
    if vault.recovered_capture(&slot)?.is_some() {
        return Ok(Removal::Withdrawn(CapturedFile {
            path: slot,
            stamp: expected.clone(),
        }));
    }
    match read_slot(vault, &slot)? {
        SlotRead::File(capture) => {
            vault.sync_parent(&slot)?;
            return Ok(if same_file_content(&capture.stamp, expected) {
                Removal::Withdrawn(CapturedFile {
                    path: slot,
                    stamp: capture.stamp,
                })
            } else {
                Removal::Conflict(Some(slot))
            });
        }
        SlotRead::Unreadable => {
            vault.sync_parent(&slot)?;
            return Ok(Removal::Conflict(Some(slot)));
        }
        SlotRead::Absent => {}
    }
    if intent.disposing {
        return Ok(Removal::Withdrawn(CapturedFile {
            path: slot,
            stamp: expected.clone(),
        }));
    }
    match vault.withdraw(&intent.target, &slot, expected)? {
        Withdrawal::Captured(file) => Ok(Removal::Withdrawn(file)),
        // A crash after the rename can leave both names absent when a
        // directory moved. Cleanup must retain the unlocated witness.
        Withdrawal::Missing => Ok(Removal::Withdrawn(CapturedFile {
            path: slot,
            stamp: expected.clone(),
        })),
        Withdrawal::Conflict | Withdrawal::CapturedConflict => Ok(Removal::Conflict(
            vault.entry_kind(&slot)?.is_some().then_some(slot),
        )),
    }
}

pub(crate) fn slot(intent: &Intent) -> io::Result<PathBuf> {
    VaultDir::operation_slot(&intent.target, &intent.id.to_hex())
}

fn invalid() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        "invalid vault publication record",
    )
}

#[cfg(all(test, unix))]
mod tests {
    use std::{
        fs,
        os::unix::fs::{PermissionsExt, symlink},
        path::{Path, PathBuf},
    };

    use notarium_canonical::vault::VaultBinding;
    use notarium_core::{
        epoch::DataRoot,
        ids::{ContentDigest, HistoryIncarnation, NoteId, RevisionId, SpaceId, SpaceSeq},
        model::HistoryScope,
    };

    use super::*;
    use crate::{
        filesystem::ValidatedRoots,
        journal::{CaptureOwner, DesiredFile, Journal},
        paths::{digest, file_identity},
    };

    fn setup() -> (tempfile::TempDir, PathBuf, ValidatedRoots, Journal) {
        let temp = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(temp.path()).unwrap();
        let vault_path = root.join("vault");
        fs::create_dir(&vault_path).unwrap();
        let data = DataRoot::new(root.join("private"));
        let roots = ValidatedRoots::open(&data, Some(&vault_path)).unwrap();
        let vault = roots.vault().unwrap();
        let binding = VaultBinding {
            scope: HistoryScope {
                space_id: SpaceId::from_bytes([71; 16]),
                incarnation: HistoryIncarnation::from_bytes([72; 16]),
            },
            generation: ContentDigest::from_bytes([73; 32]),
            root_identity: file_identity(&vault.root_identity()),
            cursor: SpaceSeq::ZERO,
        };
        let journal = Journal::open(roots.private_dir(), &binding).unwrap();
        (temp, vault_path, roots, journal)
    }

    #[test]
    fn slot_captures_with_directory_symlink_oversized_or_unreadable_file_preserve_slot_path() {
        let (_temp, vault_root, roots, mut journal) = setup();
        let vault = roots.vault().unwrap();
        let is_root = rustix::process::geteuid().as_raw() == 0;
        let note = NoteId::from_bytes([74; 16]);
        let rev = RevisionId::from_bytes([75; 16]);

        let cases = ["dir", "symlink", "oversized", "mode000"];
        for case in cases {
            if case == "mode000" && is_root {
                continue;
            }
            let target = PathBuf::from(format!("{case}.md"));
            let abs_target = vault_root.join(&target);
            fs::write(&abs_target, b"old-content").unwrap();
            let old_stamp = vault.read(&target, MAX_NOTE_BYTES).unwrap().unwrap().stamp;
            let new_bytes = b"new-content";
            let desired = DesiredFile {
                note: note.clone(),
                revision: rev.clone(),
                ancestors: vec![],
                carrier_digest: digest(new_bytes),
                disk_digest: digest(new_bytes),
                conversion_path: None,
            };
            let mut intent = plan(
                &mut journal,
                target.clone(),
                Some(old_stamp.clone()),
                desired,
                PublishPurpose::Note,
                None,
            )
            .unwrap();
            let op_slot = slot(&intent).unwrap();
            let abs_slot = vault_root.join(&op_slot);
            let staged_stamp = vault.stage(&target, &op_slot, new_bytes).unwrap();
            if let Action::Publish(action) = &mut intent.action {
                action.staged = Some(staged_stamp.clone());
            }
            journal.save_intent(&intent).unwrap();

            // Simulate post-exchange state: new_bytes installed at target, special/unreadable
            // user object displaced into op_slot.
            fs::remove_file(&abs_slot).unwrap();
            match case {
                "dir" => fs::create_dir(&abs_slot).unwrap(),
                "symlink" => symlink(vault_root.join("outside.txt"), &abs_slot).unwrap(),
                "oversized" => {
                    let f = fs::File::create(&abs_slot).unwrap();
                    f.set_len((MAX_NOTE_BYTES + 1) as u64).unwrap();
                }
                "mode000" => {
                    fs::write(&abs_slot, b"secret-user-edit").unwrap();
                    fs::set_permissions(&abs_slot, fs::Permissions::from_mode(0o000)).unwrap();
                }
                _ => unreachable!(),
            }

            // capture_if_changed, recover_installation, stage_status, and place must preserve
            // op_slot instead of returning Err(path_error), including for mode000 slots.
            let captured = capture_if_changed(vault, &op_slot, &staged_stamp).unwrap();
            assert_eq!(captured, Some(op_slot.clone()), "case={case}");
            let recovered =
                recover_installation(vault, staged_stamp.clone(), Some(&old_stamp), &op_slot)
                    .unwrap();
            assert!(
                matches!(recovered, Placement::Conflict(Some(ref p)) if p == &op_slot),
                "case={case}"
            );
            assert_eq!(
                stage_status(vault, &intent).unwrap(),
                StageStatus::Active(Some(op_slot.clone())),
                "case={case}"
            );
            let placed = place(vault, &mut journal, &mut intent, new_bytes).unwrap();
            assert!(
                matches!(placed, Placement::Conflict(Some(ref p)) if p == &op_slot),
                "case={case}"
            );

            // An unstamped intent whose slot holds an unreadable/special object must return
            // Ok(None) from recover_stage_stamp instead of Err(path_error).
            let mut unstamped = intent.clone();
            if let Action::Publish(action) = &mut unstamped.action {
                action.staged = None;
            }
            assert!(
                recover_stage_stamp(vault, &unstamped).unwrap().is_none(),
                "case={case}"
            );

            // already_published must return Ok(None) (not Err(path_error)) when target itself
            // is replaced by a dir/symlink/oversized/mode000 object.
            let bad_target = PathBuf::from(format!("bad-target-{case}.md"));
            let abs_bad_target = vault_root.join(&bad_target);
            match case {
                "dir" => fs::create_dir(&abs_bad_target).unwrap(),
                "symlink" => symlink(vault_root.join("outside.txt"), &abs_bad_target).unwrap(),
                "oversized" => {
                    let f = fs::File::create(&abs_bad_target).unwrap();
                    f.set_len((MAX_NOTE_BYTES + 1) as u64).unwrap();
                }
                "mode000" => {
                    fs::write(&abs_bad_target, b"unreadable-target").unwrap();
                    fs::set_permissions(&abs_bad_target, fs::Permissions::from_mode(0o000))
                        .unwrap();
                }
                _ => unreachable!(),
            }
            let already = already_published(
                vault,
                &bad_target,
                &staged_stamp,
                Some(&old_stamp),
                &op_slot,
            );
            if case == "mode000" {
                let _ = fs::set_permissions(&abs_bad_target, fs::Permissions::from_mode(0o600));
            }
            assert!(already.unwrap().is_none(), "case={case}");

            // Removal recovery must also preserve the unreadable captured slot.
            let withdraw = journal
                .plan_intent(
                    target.clone(),
                    Action::Withdraw {
                        expected: old_stamp.clone(),
                        owner: CaptureOwner::Note(note.clone()),
                    },
                )
                .unwrap();
            let w_slot = slot(&withdraw).unwrap();
            let abs_w_slot = vault_root.join(&w_slot);
            match case {
                "dir" => fs::create_dir(&abs_w_slot).unwrap(),
                "symlink" => symlink(vault_root.join("outside.txt"), &abs_w_slot).unwrap(),
                "oversized" => {
                    let f = fs::File::create(&abs_w_slot).unwrap();
                    f.set_len((MAX_NOTE_BYTES + 1) as u64).unwrap();
                }
                "mode000" => {
                    fs::write(&abs_w_slot, b"secret-user-edit").unwrap();
                    fs::set_permissions(&abs_w_slot, fs::Permissions::from_mode(0o000)).unwrap();
                }
                _ => unreachable!(),
            }
            let removal = remove(vault, &withdraw).unwrap();
            assert!(
                matches!(removal, Removal::Conflict(Some(ref p)) if p == &w_slot),
                "case={case}"
            );

            // Restore permissions before cleanup.
            if case == "mode000" {
                fs::set_permissions(&abs_slot, fs::Permissions::from_mode(0o600)).unwrap();
                fs::set_permissions(&abs_w_slot, fs::Permissions::from_mode(0o600)).unwrap();
            }
            journal.finish_intent(&intent).unwrap();
            journal.finish_intent(&withdraw).unwrap();
        }

        // An inaccessible parent directory must still propagate PermissionDenied, not mask it.
        if !is_root {
            let sub = vault_root.join("locked");
            fs::create_dir(&sub).unwrap();
            fs::set_permissions(&sub, fs::Permissions::from_mode(0o000)).unwrap();
            let err = read_slot(vault, Path::new("locked/.notarium-stage-deadbeef"));
            fs::set_permissions(&sub, fs::Permissions::from_mode(0o700)).unwrap();
            assert_eq!(
                err.err().map(|e| e.kind()),
                Some(io::ErrorKind::PermissionDenied)
            );
        }
    }
}
