use std::{
    io,
    path::{Path, PathBuf},
};

use crate::{
    filesystem::{
        CapturedFile, FileStamp, Publication, PublishMode, VaultDir, Withdrawal, same_file_content,
    },
    journal::{Action, DesiredFile, Intent, Journal, PublishAction, PublishPurpose},
    paths::digest,
};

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
    let displaced = VaultDir::displaced_slot(&slot)?;
    let Some(stage) = staged else {
        if vault.entry_kind(&displaced)?.is_some() || vault.recovered_capture(&displaced)?.is_some()
        {
            return Ok(Placement::Conflict(
                first_present(vault, [&slot, &displaced])?.or(vault.recovered_capture(&displaced)?),
            ));
        }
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
    if let Some(applied) =
        already_published(vault, target, stage, expected.as_ref(), [&slot, &displaced])?
    {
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
            let preserved = capture_if_changed(vault, &slot, &displaced, stage)?;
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
    let displaced = VaultDir::displaced_slot(&stage)?;
    if vault.entry_kind(&displaced)?.is_some()
        || vault.recovered_capture(&displaced)?.is_some()
        || vault.recovered_capture(&stage)?.is_some()
    {
        return Ok(None);
    }
    Ok(vault
        .read_durable_stage(&stage, MAX_NOTE_BYTES)?
        .filter(|file| file.stamp.digest == action.desired.disk_digest)
        .map(|file| file.stamp))
}

/// A no-replace preparation without any remaining file can be staged again.
pub(crate) fn is_empty_preparation(vault: &VaultDir, intent: &Intent) -> io::Result<bool> {
    let Action::Publish(action) = &intent.action else {
        return Ok(false);
    };
    if action.expected.is_some() || action.staged.is_none() || action.abandoned || intent.disposing
    {
        return Ok(false);
    }
    let stage = slot(intent)?;
    let displaced = VaultDir::displaced_slot(&stage)?;
    Ok(vault.entry_kind(&intent.target)?.is_none()
        && vault.entry_kind(&stage)?.is_none()
        && vault.entry_kind(&displaced)?.is_none()
        && vault.recovered_capture(&stage)?.is_none()
        && vault.recovered_capture(&displaced)?.is_none())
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
    let displaced = VaultDir::displaced_slot(&slot)?;
    already_published(
        vault,
        &intent.target,
        staged,
        expected.as_ref(),
        [&slot, &displaced],
    )
}

/// A newer canonical head alone carries no evidence about the namespace.
/// A note still in its exact stage has neither claimed nor replaced the target.
pub(crate) fn is_unapplied(vault: &VaultDir, intent: &Intent) -> io::Result<bool> {
    let Action::Publish(action) = &intent.action else {
        return Err(invalid());
    };
    let stage = slot(intent)?;
    let displaced = VaultDir::displaced_slot(&stage)?;
    if vault.entry_kind(&displaced)?.is_some()
        || vault.recovered_capture(&displaced)?.is_some()
        || vault.recovered_capture(&stage)?.is_some()
    {
        return Ok(false);
    }
    // Publication requires a durable stage stamp before any rename. An
    // occupied target alone cannot prevent retiring an empty preparation.
    if action.staged.is_none() && vault.entry_kind(&stage)?.is_none() {
        return Ok(true);
    }
    if let Some(expected) = &action.staged
        && let Some(actual) = vault.read(&stage, MAX_NOTE_BYTES)?
    {
        if !same_file_content(expected, &actual.stamp) {
            return Ok(false);
        }
        if action.purpose == PublishPurpose::Note {
            return Ok(true);
        }
    }
    match (
        &action.expected,
        vault.read(&intent.target, MAX_NOTE_BYTES)?,
    ) {
        (None, None) => Ok(true),
        (Some(expected), Some(actual)) => Ok(same_file_content(expected, &actual.stamp)),
        _ => Ok(false),
    }
}

fn already_published(
    vault: &VaultDir,
    target: &Path,
    staged: &FileStamp,
    expected: Option<&FileStamp>,
    capture_slots: [&Path; 2],
) -> io::Result<Option<Placement>> {
    let Some(current) = vault.read(target, MAX_NOTE_BYTES)? else {
        return Ok(None);
    };
    if !same_file_content(&current.stamp, staged) {
        return Ok(None);
    }
    // A restart can see the new name before the namespace commit was
    // flushed. Make the recovered name durable before recording its stamp.
    vault.sync_parent(target)?;
    recover_installation(vault, current.stamp, expected, capture_slots).map(Some)
}

/// Both a visible stage and its committed SQL observation prove the
/// installation. Neither one proves what is now in the capture slots.
pub(crate) fn recover_installation(
    vault: &VaultDir,
    stamp: FileStamp,
    expected: Option<&FileStamp>,
    capture_slots: [&Path; 2],
) -> io::Result<Placement> {
    let mut captured = None;
    for path in capture_slots {
        if let Some(file) = vault.read(path, MAX_NOTE_BYTES)? {
            if captured.is_some()
                || !expected.is_some_and(|old| same_file_content(old, &file.stamp))
            {
                return Ok(Placement::Conflict(Some(path.to_owned())));
            }
            captured = Some(CapturedFile {
                path: path.to_owned(),
                stamp: file.stamp,
            });
        } else if let Some(recovered) = vault.recovered_capture(path)? {
            let Some(expected) = expected.filter(|_| captured.is_none()) else {
                return Ok(Placement::Conflict(Some(recovered)));
            };
            captured = Some(CapturedFile {
                path: path.to_owned(),
                stamp: expected.clone(),
            });
        }
    }
    // A Unix exchange always leaves the displaced inode at the stage name.
    // Finding only the new target proves publication, not disposal. Carry
    // the old witness into cleanup so an absent slot stays in the journal.
    if cfg!(unix)
        && captured.is_none()
        && let Some(old) = expected
    {
        captured = Some(CapturedFile {
            path: capture_slots[0].to_owned(),
            stamp: old.clone(),
        });
    }
    Ok(Placement::Applied { stamp, captured })
}

fn capture_if_changed(
    vault: &VaultDir,
    slot: &Path,
    displaced: &Path,
    stage: &FileStamp,
) -> io::Result<Option<PathBuf>> {
    if vault.entry_kind(displaced)?.is_some() {
        return Ok(Some(displaced.to_owned()));
    }
    match vault.read(slot, MAX_NOTE_BYTES)? {
        Some(file) if !same_file_content(&file.stamp, stage) => Ok(Some(slot.to_owned())),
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
    if let Some(capture) = vault.read(&slot, MAX_NOTE_BYTES)? {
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
        Withdrawal::Conflict => Ok(Removal::Conflict(first_present(vault, [&slot])?)),
    }
}

pub(crate) fn slot(intent: &Intent) -> io::Result<PathBuf> {
    VaultDir::operation_slot(&intent.target, &intent.id.to_hex())
}

fn first_present<'a>(
    vault: &VaultDir,
    paths: impl IntoIterator<Item = &'a PathBuf>,
) -> io::Result<Option<PathBuf>> {
    for path in paths {
        if vault.entry_kind(path)?.is_some() {
            return Ok(Some(path.clone()));
        }
    }
    Ok(None)
}

fn invalid() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        "invalid vault publication record",
    )
}
