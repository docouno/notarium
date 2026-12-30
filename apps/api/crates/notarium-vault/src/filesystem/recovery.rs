use std::{
    ffi::{OsStr, OsString},
    io,
    path::{Path, PathBuf},
};

use cap_std::fs::Dir;

use super::{
    EntryKind, FileIdentity, FileStamp, VaultDir, conflict, create_private_file, entry_kind,
    open_child_dir, path_error, platform, present, read_matching_stamp, roots, split_target,
    stamp_from_file, sync_dir, validate_slot_name,
};

const RECOVERY_DIR: &str = "vault-recovery";

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum SlotCleanup {
    Removed,
    #[cfg(windows)]
    DeletePendingVerified,
    Retained,
}

#[derive(Debug)]
pub(crate) enum CaptureCleanup {
    Removed,
    /// The exact slot was absent, without proof that its inode was removed.
    Absent,
    /// A capture observed in private recovery could no longer be located before unlink.
    Unlocated,
    /// An absolute path for the operator to inspect. Data may still change if
    /// an editor holds the inode open.
    Retained {
        path: PathBuf,
        /// The capture reached the private cleanup path.
        parked: bool,
    },
}

#[derive(Debug)]
pub(super) struct RecoveryRoot {
    data: Dir,
    path: PathBuf,
}

impl RecoveryRoot {
    pub(super) fn new(data: Dir, path: PathBuf) -> Self {
        Self {
            data,
            path: path.join(RECOVERY_DIR),
        }
    }

    fn open(&self, create: bool) -> io::Result<Option<Dir>> {
        let name = OsStr::new(RECOVERY_DIR);
        let dir = if create {
            roots::open_or_create_private_dir(&self.data, name)?.0
        } else {
            let Some(dir) = present(open_child_dir(&self.data, name))? else {
                return Ok(None);
            };
            platform::require_same_mount(&self.data, &dir)?;
            dir
        };
        platform::verify_private_dir(&dir)?;
        Ok(Some(dir))
    }

    fn for_conversion(&self, source: &Dir) -> io::Result<Dir> {
        let recovery = self
            .open(true)?
            .expect("create opens the recovery directory");
        require_capture_rename(source, &recovery).map_err(|error| {
            if error.kind() == io::ErrorKind::InvalidInput {
                io::Error::new(
                    io::ErrorKind::Unsupported,
                    "conversion requires private recovery on the same mounted filesystem",
                )
            } else {
                error
            }
        })?;
        Ok(recovery)
    }

    /// Exercise the same mounted filesystem using only private probe names.
    /// A marker must never require an unlink-by-name in the shared vault.
    pub(super) fn probe(&self, source: &Dir, name: &OsStr) -> io::Result<()> {
        platform::check_conversion_target(source, name)?;
        let recovery = &self.for_conversion(source)?;
        #[cfg(target_os = "linux")]
        platform::check_conversion(source, name, recovery)?;
        let (probe, _) = roots::open_or_create_private_dir(recovery, OsStr::new(".probe"))?;
        platform::verify_private_dir(&probe)?;
        // A crash can strand a marker. A retry of the same durable intent
        // must never depend on deleting or reusing its previous probe.
        let id = super::random_digest()?.to_hex();
        platform::probe_conversion(&probe, OsStr::new(&id), OsStr::new(&format!("{id}-to")))?;

        let marker = OsString::from(format!("{id}-probe"));
        let file = create_private_file(&probe, &marker, true)?;
        file.sync_all()?;
        let expected = stamp_from_file(&file, b"")?;
        drop(file);

        let moved = platform::rename_no_replace_between(&probe, &marker, recovery, &marker);
        let holder = if moved.is_ok() { recovery } else { &probe };
        if read_matching_stamp(holder, &marker, &expected)?.is_none() {
            return Err(conflict("private filesystem probe changed"));
        }
        holder.remove_file(&marker)?;
        sync_dir(&probe)?;
        sync_dir(recovery)?;
        moved
    }
}

fn require_capture_rename(source: &Dir, recovery: &Dir) -> io::Result<()> {
    platform::require_same_mount(source, recovery)?;
    // Btrfs subvolumes share a mount ID but reject renames across their
    // distinct device IDs. The target parent must be able to park a capture.
    if platform::directory_identity(source)?.volume
        != platform::directory_identity(recovery)?.volume
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "capture crosses filesystem devices",
        ));
    }
    Ok(())
}

enum Parked {
    Absent,
    Shared(PathBuf),
    Private { dir: Dir, path: PathBuf },
}

fn has_parked_capture(dir: &Dir, name: &OsStr) -> io::Result<bool> {
    let metadata = present(dir.symlink_metadata(name));
    #[cfg(windows)]
    if metadata
        .as_ref()
        .is_err_and(platform::is_delete_pending_name_error)
    {
        // The name remains occupied until the final handle closes.
        return Ok(true);
    }
    if metadata?.is_none() {
        return Ok(false);
    }
    platform::verify_parked_capture(dir, name)?;
    Ok(true)
}

impl VaultDir {
    /// Report a durable private capture even if the original slot vanished before
    /// the operation journal could acknowledge cleanup.
    pub(super) fn find_recovered_capture(&self, slot: &Path) -> io::Result<Option<PathBuf>> {
        let (source_path, name) = split_target(slot)?;
        validate_slot_name(name)?;
        let Some(recovery) = self.recovery.open(false)? else {
            return Ok(None);
        };
        if !has_parked_capture(&recovery, name)? {
            return Ok(None);
        }
        let _ = self.probe_capture_source(source_path, |parent| {
            if present(parent.symlink_metadata(name))?.is_none() {
                sync_dir(&parent)?;
            }
            Ok(())
        })?;
        sync_dir(&recovery)?;
        Ok(Some(self.recovery.path.join(name)))
    }

    /// Capture the actual slot entry before inspecting or deleting it. A
    /// changed file or a still-open writer leaves the original inode intact.
    #[cfg(test)]
    pub(crate) fn clean_capture(
        &self,
        slot: &Path,
        expected: &FileStamp,
        before_unlink: impl FnOnce() -> io::Result<()>,
    ) -> io::Result<CaptureCleanup> {
        self.clean_capture_durable(slot, expected, false, before_unlink)
    }

    pub(crate) fn clean_capture_durable(
        &self,
        slot: &Path,
        expected: &FileStamp,
        already_parked: bool,
        before_unlink: impl FnOnce() -> io::Result<()>,
    ) -> io::Result<CaptureCleanup> {
        self.check_git()?;
        self.clean_capture_with(slot, expected, already_parked, || {}, before_unlink)
    }

    #[cfg(all(test, unix))]
    pub(super) fn clean_capture_after_observation(
        &self,
        slot: &Path,
        expected: &FileStamp,
        before_park: impl FnOnce(),
    ) -> io::Result<CaptureCleanup> {
        self.clean_capture_with(slot, expected, false, before_park, || Ok(()))
    }

    fn clean_capture_with(
        &self,
        slot: &Path,
        expected: &FileStamp,
        already_parked: bool,
        before_park: impl FnOnce(),
        before_unlink: impl FnOnce() -> io::Result<()>,
    ) -> io::Result<CaptureCleanup> {
        match self.park(slot, &expected.identity, already_parked, before_park)? {
            Parked::Absent => Ok(CaptureCleanup::Absent),
            Parked::Shared(path) => Ok(CaptureCleanup::Retained {
                path,
                parked: false,
            }),
            Parked::Private { dir, path } => {
                let name = path.file_name().expect("recovery captures have a name");
                let outcome = match present(dir.symlink_metadata(name)) {
                    Ok(None) => {
                        sync_dir(&dir)?;
                        return Ok(CaptureCleanup::Unlocated);
                    }
                    Ok(Some(metadata)) if entry_kind(&metadata) == EntryKind::File => {
                        #[cfg(all(test, target_os = "linux"))]
                        super::tests::before_clean_slot(&path);
                        platform::clean_slot(&dir, name, expected, before_unlink)?
                    }
                    Ok(Some(_)) => SlotCleanup::Retained,
                    #[cfg(windows)]
                    Err(error) if platform::is_delete_pending_name_error(&error) => {
                        return Ok(CaptureCleanup::Retained {
                            path,
                            parked: already_parked,
                        });
                    }
                    Err(error) => return Err(error),
                };
                match outcome {
                    SlotCleanup::Removed => return Ok(CaptureCleanup::Removed),
                    #[cfg(windows)]
                    SlotCleanup::DeletePendingVerified => {
                        return Ok(CaptureCleanup::Retained { path, parked: true });
                    }
                    SlotCleanup::Retained => {}
                }
                match present(dir.symlink_metadata(name)) {
                    Ok(Some(_)) => {
                        // Confirm that private recovery actually holds the expected
                        // inode. A raced substitute or non-file must stay preserved
                        // without letting a purge handoff conclude prematurely.
                        let matched = match platform::matches_capture_identity(
                            &dir,
                            name,
                            &expected.identity,
                        ) {
                            Ok(matched) => matched,
                            #[cfg(windows)]
                            Err(error) if platform::is_delete_pending_name_error(&error) => {
                                already_parked
                            }
                            Err(error) if path_error(&error) => {
                                return Ok(CaptureCleanup::Unlocated);
                            }
                            Err(error) => return Err(error),
                        };
                        Ok(CaptureCleanup::Retained {
                            path,
                            parked: matched,
                        })
                    }
                    Ok(None) => {
                        sync_dir(&dir)?;
                        Ok(CaptureCleanup::Unlocated)
                    }
                    #[cfg(windows)]
                    Err(error) if platform::is_delete_pending_name_error(&error) => {
                        Ok(CaptureCleanup::Retained {
                            path,
                            parked: already_parked,
                        })
                    }
                    // Even when the directory became inaccessible, we know
                    // that the attempted unlink did not complete.
                    Err(error) if path_error(&error) => Ok(CaptureCleanup::Unlocated),
                    Err(error) => Err(error),
                }
            }
        }
    }

    /// The former location only participates in recovery when the exact old
    /// parent is accessible and still within the held vault mount.
    fn probe_capture_source<T>(
        &self,
        path: &Path,
        probe: impl FnOnce(Dir) -> io::Result<T>,
    ) -> io::Result<Option<T>> {
        match self
            .open_dir_exact(path)
            .and_then(|dir| dir.map(probe).transpose())
        {
            Err(error) if path_error(&error) => Ok(None),
            result => result,
        }
    }

    fn sync_capture_source(&self, source_path: &Path, name: &OsStr) -> io::Result<bool> {
        let result = match self.open_dir_exact(source_path) {
            Ok(Some(parent)) => present(parent.symlink_metadata(name)).and_then(|entry| {
                let occupied = entry.is_some();
                if !occupied {
                    sync_dir(&parent)?;
                }
                Ok(occupied)
            }),
            Ok(None) => Ok(false),
            Err(error) if path_error(&error) && error.kind() != io::ErrorKind::PermissionDenied => {
                Ok(false)
            }
            Err(error) => Err(error),
        };
        match result {
            Err(error) if error.kind() == io::ErrorKind::PermissionDenied => Ok(true),
            result => result,
        }
    }

    fn park(
        &self,
        slot: &Path,
        expected: &FileIdentity,
        already_parked: bool,
        before_park: impl FnOnce(),
    ) -> io::Result<Parked> {
        let (source_path, name) = split_target(slot)?;
        validate_slot_name(name)?;
        let shared = self.path.join(slot);
        let private = self.recovery.path.join(name);

        let recovery = self.recovery.open(false)?;
        if let Some(recovery) = &recovery
            && has_parked_capture(recovery, name)?
        {
            if already_parked {
                return Ok(Parked::Private {
                    dir: recovery.try_clone()?,
                    path: private,
                });
            }
            // The verified private capture survives changes to its former
            // parent. Inspect a shared slot only through that exact directory.
            // If the source directory barrier cannot be verified due to
            // permissions, retain the private copy instead of unlinking it.
            let source_busy = self.sync_capture_source(source_path, name)?;
            sync_dir(recovery)?;
            if source_busy {
                // Both names survived, the source barrier could not be verified,
                // or an editor repopulated the shared slot after parking. Do not
                // consume either independent entry.
                return Ok(Parked::Shared(private));
            }
            return Ok(Parked::Private {
                dir: recovery.try_clone()?,
                path: private,
            });
        }
        if already_parked {
            // Complete the directory barrier if the process died just after
            // unlink. The old inode could only be disposed of in recovery.
            if let Some(recovery) = &recovery {
                sync_dir(recovery)?;
            }
            let occupied = self.probe_capture_source(source_path, |parent| {
                Ok(present(parent.symlink_metadata(name))?.is_some())
            })?;
            return Ok(if occupied == Some(true) {
                Parked::Shared(shared)
            } else {
                Parked::Absent
            });
        }

        let source = self.probe_capture_source(source_path, |parent| {
            let occupied = present(parent.symlink_metadata(name))?.is_some();
            Ok((parent, occupied))
        })?;
        let Some((parent, occupied)) = source else {
            // Without a verified private copy or the exact old parent, the
            // shared slot may have moved with its directory.
            return Ok(Parked::Shared(shared));
        };
        if !occupied {
            return Ok(Parked::Absent);
        }

        let recovery = match self.recovery.open(true) {
            Err(error) if error.kind() == io::ErrorKind::Unsupported => {
                return Ok(Parked::Shared(shared));
            }
            result => result?.expect("create opens the recovery directory"),
        };
        match require_capture_rename(&parent, &recovery) {
            Err(error) if error.kind() == io::ErrorKind::InvalidInput => {
                return Ok(Parked::Shared(shared));
            }
            result => result?,
        }
        before_park();
        match platform::park_private_capture(&parent, name, &recovery, name, expected) {
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::AlreadyExists
                        | io::ErrorKind::CrossesDevices
                        | io::ErrorKind::Unsupported
                        | io::ErrorKind::PermissionDenied
                        | io::ErrorKind::InvalidInput
                        | io::ErrorKind::WouldBlock
                ) =>
            {
                Ok(Parked::Shared(shared))
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                if present(parent.symlink_metadata(name))?.is_some() {
                    Ok(Parked::Shared(shared))
                } else {
                    Ok(Parked::Absent)
                }
            }
            Err(error) => Err(error),
            Ok(()) => {
                sync_dir(&parent)?;
                sync_dir(&recovery)?;
                Ok(Parked::Private {
                    dir: recovery,
                    path: private,
                })
            }
        }
    }
}
