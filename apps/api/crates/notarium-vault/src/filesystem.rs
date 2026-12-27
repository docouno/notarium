//! Capability-scoped access to a private data root and an optional Markdown vault.
use std::{
    collections::HashMap,
    ffi::{OsStr, OsString},
    fs::{File, TryLockError},
    io::{self, Read, Write},
    path::{Component, Path, PathBuf},
};

use cap_fs_ext::{
    DirExt, FollowSymlinks, OpenOptionsFollowExt, OpenOptionsMaybeDirExt, OpenOptionsSyncExt,
};
use cap_std::fs::{Dir, File as CapFile, Metadata, OpenOptions};
use notarium_core::ids::ContentDigest;
use notarium_syntax::unicode::{PortableFilename, lookup_key};
use serde::{Deserialize, Serialize};

#[forbid(unsafe_code)]
mod recovery;
#[forbid(unsafe_code)]
mod roots;
#[cfg(test)]
#[forbid(unsafe_code)]
pub(crate) mod tests;
#[cfg(unix)]
mod unix;
#[cfg(windows)]
mod windows;

#[cfg(unix)]
use unix as platform;
#[cfg(windows)]
use windows as platform;

pub(crate) use recovery::CaptureCleanup;
pub(crate) fn open_private_state_dir(parent: &Dir, name: &str) -> io::Result<Dir> {
    let dir = roots::open_or_create_private_dir(parent, OsStr::new(name))?;
    platform::verify_private_dir(&dir)?;
    Ok(dir)
}
pub(crate) fn open_existing_private_state_dir(parent: &Dir, name: &OsStr) -> io::Result<Dir> {
    let dir = platform::open_child_dir(parent, name)?;
    platform::require_same_mount(parent, &dir)?;
    platform::verify_private_dir(&dir)?;
    Ok(dir)
}

#[derive(Clone, Debug)]
pub(crate) struct PreparedGenerationDir {
    space_dir: String,
    generation_dir: String,
    space_identity: FileIdentity,
    generation_identity: FileIdentity,
    created: bool,
}

impl PreparedGenerationDir {
    pub(crate) fn prepare(
        private: &Dir,
        space_dir: String,
        generation_dir: String,
    ) -> io::Result<Self> {
        let space = open_private_state_dir(private, &space_dir)?;
        let space_identity = platform::directory_identity(&space)?;
        let gen_name = OsStr::new(&generation_dir);
        let (dir, created) = roots::open_or_create_private_dir_with_created(&space, gen_name)?;
        let generation_identity = match platform::verify_private_dir(&dir)
            .and_then(|()| platform::directory_identity(&dir))
        {
            Ok(identity) => identity,
            Err(error) => {
                if created {
                    let same_entry = match (
                        platform::directory_identity(&dir),
                        platform::open_child_dir(&space, gen_name).and_then(|current| {
                            platform::require_same_mount(&space, &current)?;
                            platform::directory_identity(&current)
                        }),
                    ) {
                        (Ok(opened), Ok(current)) => opened == current,
                        _ => false,
                    };
                    drop(dir);
                    if same_entry {
                        let _ = space.remove_dir(gen_name);
                        let _ = sync_dir(&space);
                    }
                }
                return Err(error);
            }
        };
        Ok(Self {
            space_dir,
            generation_dir,
            space_identity,
            generation_identity,
            created,
        })
    }

    pub(crate) fn verify(&self, private: &Dir) -> io::Result<()> {
        let space = open_existing_private_state_dir(private, OsStr::new(&self.space_dir))?;
        if platform::directory_identity(&space)? != self.space_identity {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "private vault state directory was replaced",
            ));
        }
        let dir = open_existing_private_state_dir(&space, OsStr::new(&self.generation_dir))?;
        if platform::directory_identity(&dir)? != self.generation_identity {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "private vault generation directory was replaced",
            ));
        }
        Ok(())
    }

    pub(crate) fn cleanup_empty(&self, private: &Dir) {
        if !self.created {
            return;
        }
        let Ok(space) = platform::open_child_dir(private, OsStr::new(&self.space_dir)) else {
            return;
        };
        if platform::require_same_mount(private, &space).is_err()
            || platform::directory_identity(&space).ok() != Some(self.space_identity)
        {
            return;
        }
        let Ok(dir) = platform::open_child_dir(&space, OsStr::new(&self.generation_dir)) else {
            return;
        };
        if platform::require_same_mount(&space, &dir).is_err()
            || platform::directory_identity(&dir).ok() != Some(self.generation_identity)
        {
            return;
        }
        drop(dir);
        if space.remove_dir(&self.generation_dir).is_ok() {
            let _ = sync_dir(&space);
        }
    }
}
pub use roots::{ValidatedRoots, platform_data_root};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum StampMatch {
    Matched,
    Mismatched,
    Unreadable,
}

#[derive(Debug, thiserror::Error)]
#[error("Git is updating the vault")]
pub(crate) struct GitBusy;

/// A problem with one vault name can be reported without detaching the root.
/// Callers validate the private root and its journal separately.
pub(crate) fn path_error(error: &io::Error) -> bool {
    #[cfg(windows)]
    if error.raw_os_error().is_some_and(|code| {
        use windows_sys::Win32::Foundation::{
            ERROR_DELETE_PENDING, ERROR_FILENAME_EXCED_RANGE, ERROR_SHARING_VIOLATION,
            ERROR_STOPPED_ON_SYMLINK,
        };
        matches!(
            code as u32,
            ERROR_DELETE_PENDING
                | ERROR_SHARING_VIOLATION
                | ERROR_FILENAME_EXCED_RANGE
                | ERROR_STOPPED_ON_SYMLINK
        )
    }) {
        return true;
    }
    #[cfg(unix)]
    if matches!(error.raw_os_error(), Some(libc::ELOOP | libc::ENAMETOOLONG)) {
        return true;
    }
    matches!(
        error.kind(),
        io::ErrorKind::InvalidData
            | io::ErrorKind::InvalidInput
            | io::ErrorKind::InvalidFilename
            | io::ErrorKind::PermissionDenied
            | io::ErrorKind::AlreadyExists
            | io::ErrorKind::NotADirectory
            | io::ErrorKind::NotFound
            | io::ErrorKind::Unsupported
            | io::ErrorKind::WouldBlock
    )
}

const STAGE_PREFIX: &str = ".notarium-stage-";

pub(crate) fn random_digest() -> io::Result<ContentDigest> {
    let mut bytes = [0; 32];
    getrandom::fill(&mut bytes).map_err(|_| io::Error::other("system entropy unavailable"))?;
    Ok(ContentDigest::from_bytes(bytes))
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum EntryKind {
    Directory,
    File,
    Special,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct EntryFingerprint {
    #[cfg(unix)]
    dev: u64,
    #[cfg(unix)]
    ino: u64,
    #[cfg(unix)]
    mode: u32,
    #[cfg(unix)]
    uid: u32,
    #[cfg(unix)]
    gid: u32,
    #[cfg(unix)]
    nlink: u64,
    #[cfg(unix)]
    mtime: i64,
    #[cfg(unix)]
    mtime_nsec: i64,
    #[cfg(unix)]
    ctime: i64,
    #[cfg(unix)]
    ctime_nsec: i64,
    #[cfg(windows)]
    last_write_time: u64,
    #[cfg(windows)]
    file_attributes: u32,
    len: u64,
}

impl EntryFingerprint {
    pub(crate) fn from_metadata(metadata: &Metadata) -> Self {
        #[cfg(unix)]
        {
            use cap_std::fs::MetadataExt as _;
            Self {
                dev: metadata.dev(),
                ino: metadata.ino(),
                mode: metadata.mode(),
                uid: metadata.uid(),
                gid: metadata.gid(),
                nlink: metadata.nlink(),
                mtime: metadata.mtime(),
                mtime_nsec: metadata.mtime_nsec(),
                ctime: metadata.ctime(),
                ctime_nsec: metadata.ctime_nsec(),
                len: metadata.len(),
            }
        }
        #[cfg(windows)]
        {
            use cap_std::fs::MetadataExt as _;
            Self {
                last_write_time: metadata.last_write_time(),
                file_attributes: metadata.file_attributes(),
                len: metadata.len(),
            }
        }
    }
}

#[derive(Debug)]
pub(crate) struct VaultEntry {
    pub(crate) name: OsString,
    pub(crate) kind: EntryKind,
    pub(crate) fingerprint: EntryFingerprint,
}

#[derive(Default)]
pub(crate) struct SiblingInventory {
    // None marks a key with more than one distinct spelling.
    spellings: HashMap<String, Option<OsString>>,
}

impl SiblingInventory {
    pub(crate) fn has_alias(&self, name: &OsStr) -> bool {
        self.spellings
            .get(&logical_name(name))
            .is_some_and(|spelling| spelling.as_deref() != Some(name))
    }
}

macro_rules! publication_types {
    ($visibility:vis) => {
        #[derive(Clone, Copy, Debug, Deserialize, Eq, Hash, PartialEq, Serialize)]
        #[serde(deny_unknown_fields)]
        $visibility struct FileIdentity {
            $visibility volume: u64,
            $visibility file: u128,
        }

        #[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
        #[serde(deny_unknown_fields)]
        $visibility struct FileStamp {
            $visibility identity: FileIdentity,
            $visibility size: u64,
            $visibility mtime_ns: i128,
            $visibility digest: ContentDigest,
        }

        #[derive(Debug)]
        $visibility struct ObservedFile {
            $visibility stamp: FileStamp,
            $visibility bytes: Vec<u8>,
        }

        #[derive(Clone, Copy, Debug, Eq, PartialEq)]
        $visibility enum PublishMode<'a> {
            Regular,
            /// The journal retains this witness until the old file can be withdrawn.
            Retiring(&'a Path, &'a FileStamp),
            /// The existing file may contain plaintext. Its bytes must never be copied.
            Conversion,
        }

        #[derive(Debug)]
        $visibility struct CapturedFile {
            $visibility path: PathBuf,
            $visibility stamp: FileStamp,
        }

        #[derive(Debug)]
        #[allow(clippy::large_enum_variant)] // Keep the fixed-size file witnesses inline.
        $visibility enum Publication {
            Applied {
                published: FileStamp,
                displaced: Option<CapturedFile>,
            },
            /// An unexpected file was found. Any entry already captured remains in its intent slot.
            Conflict,
        }

        #[derive(Debug)]
        $visibility enum Withdrawal {
            Captured(CapturedFile),
            Missing,
            /// The target changed before `rename_no_replace` ran.
            Conflict,
            /// `rename_no_replace` moved an entry into the slot, but post-move verification failed.
            CapturedConflict,
        }
        /// A held root directory. The path identifies an event source, while every I/O
        /// operation starts from the capability and rejects links on every component.
        #[derive(Debug)]
        $visibility struct VaultDir {
            path: PathBuf,
            dir: Dir,
            identity: FileIdentity,
            recovery: recovery::RecoveryRoot,
        }
    };
}

#[cfg(feature = "test-support")]
publication_types!(pub);
#[cfg(not(feature = "test-support"))]
publication_types!(pub(crate));

// Integration tests manufacture interrupted namespace operations.
macro_rules! slot_methods {
    ($visibility:vis) => {
        $visibility fn read(
            &self,
            path: &Path,
            max_bytes: usize,
        ) -> io::Result<Option<ObservedFile>> {
            let Some((parent, name)) = present(self.parent(path))? else {
                return Ok(None);
            };
            observe(&parent, name, max_bytes)
        }

        $visibility fn operation_slot(target: &Path, operation_id: &str) -> io::Result<PathBuf> {
            split_target(target)?;
            if !(16..=64).contains(&operation_id.len())
                || !operation_id
                    .bytes()
                    .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
            {
                return Err(invalid("invalid filesystem operation id"));
            }
            let slot = target.with_file_name(format!("{STAGE_PREFIX}{operation_id}"));
            validate_relative_path(&slot)?;
            Ok(slot)
        }

        /// Writes an exclusive sibling. The caller records the intent before calling
        /// this method and retains it until publication and cleanup are acknowledged.
        $visibility fn stage(&self, target: &Path, slot: &Path, bytes: &[u8]) -> io::Result<FileStamp> {
            let (parent, _, stage_name) = self.publication_names(target, slot)?;
            let mut options = OpenOptions::new();
            options
                .read(true)
                .write(true)
                .create_new(true)
                .follow(FollowSymlinks::No);
            platform::set_stage_options(&mut options);
            let mut file = parent.open_with(stage_name, &options)?;
            // A default ACL can mask owner access despite mode 0600. Set the
            // mode on our exclusive inode before writing or reopening it.
            platform::ensure_private_file_mode(&file, true)?;
            file.write_all(bytes)?;
            file.sync_all()?;
            let stamp = stamp_from_file(&file, bytes)?;
            drop(file);
            #[cfg(windows)]
            let stamp = {
                // NTFS can defer the visible last-write time until the writer closes.
                let current = observe(&parent, stage_name, bytes.len())?
                    .ok_or_else(|| conflict("the staged file disappeared"))?
                    .stamp;
                if current.identity != stamp.identity || current.digest != stamp.digest {
                    return Err(conflict("the staged file changed"));
                }
                current
            };
            sync_dir(&parent)?;
            Ok(stamp)
        }

        $visibility fn publish(
            &self,
            target: &Path,
            slot: &Path,
            expected: Option<&FileStamp>,
            staged: &FileStamp,
            mode: PublishMode<'_>,
        ) -> io::Result<Publication> {
            self.publish_after_check(target, slot, expected, staged, mode, || {})
        }

        $visibility fn withdraw(
            &self,
            target: &Path,
            slot: &Path,
            expected: &FileStamp,
        ) -> io::Result<Withdrawal> {
            self.withdraw_after_check(target, slot, expected, || {})
        }

        $visibility fn recovered_capture(&self, slot: &Path) -> io::Result<Option<PathBuf>> {
            self.find_recovered_capture(slot)
        }

        /// Verify the exact selected volume can perform an atomic conversion before
        /// admitting a local Mint-and-Purge. Probe files contain only marker bytes.
        $visibility fn probe_conversion(&self, target: &Path) -> io::Result<()> {
            self.validate_publication_path(target)?;
            let (parent, name) = self.parent(target)?;
            self.recovery.probe(&parent, name)
        }
    };
}

impl VaultDir {
    #[cfg(feature = "test-support")]
    slot_methods!(pub);
    #[cfg(not(feature = "test-support"))]
    slot_methods!(pub(crate));

    // A pin or a storage read may have yielded since the worker checked the
    // index. Recheck at the namespace operation for notes and reserved files.
    pub(crate) fn check_git(&self) -> io::Result<()> {
        if matches!(
            self.entry_kind(Path::new(crate::paths::GIT_LOCK)),
            Ok(Some(EntryKind::File))
        ) {
            return Err(io::Error::other(GitBusy));
        }
        Ok(())
    }

    fn new(path: PathBuf, dir: Dir, recovery: recovery::RecoveryRoot) -> io::Result<Self> {
        let identity = platform::directory_identity(&dir)?;
        Ok(Self {
            path,
            dir,
            identity,
            recovery,
        })
    }

    pub(crate) fn path_for_watcher(&self) -> &Path {
        &self.path
    }

    pub(crate) fn root_identity(&self) -> FileIdentity {
        self.identity
    }

    pub(crate) fn open_dir(&self, path: &Path) -> io::Result<Dir> {
        self.open_or_create_dir(path, false, None)
    }

    /// Makes observed namespace state durable before replay acknowledges it.
    pub(crate) fn sync_parent(&self, path: &Path) -> io::Result<()> {
        let (parent, _) = self.parent(path)?;
        sync_dir(&parent)
    }

    #[cfg(test)]
    pub(crate) fn create_dir_all(&self, path: &Path) -> io::Result<()> {
        self.open_or_create_dir(path, true, None).map(drop)
    }

    #[cfg(all(test, unix))]
    pub(crate) fn withdraw_with_hook(
        &self,
        target: &Path,
        slot: &Path,
        expected: &FileStamp,
        before_namespace_change: impl FnOnce(),
    ) -> io::Result<Withdrawal> {
        self.withdraw_after_check(target, slot, expected, before_namespace_change)
    }

    pub(crate) fn prepare_parent(&self, target: &Path, mode: PublishMode<'_>) -> io::Result<Dir> {
        let (parent, _) = split_target(target)?;
        let source = self.spelling_source(target, mode)?;
        self.open_or_create_dir(parent, true, source)
    }

    pub(crate) fn check_new_name(
        &self,
        parent: &Dir,
        target: &Path,
        mode: PublishMode<'_>,
    ) -> io::Result<()> {
        let (directory, name) = split_target(target)?;
        let source = self.spelling_source(target, mode)?;
        let former = match source {
            Some(path) if path.parent() == target.parent() => path.file_name(),
            Some(_) => {
                // Replay can encounter a newly arrived directory alias
                // after the stage file was written.
                self.open_or_create_dir(directory, false, source)?;
                None
            }
            None => None,
        };
        reject_alias(parent, name, former)
    }

    pub(crate) fn spelling_source<'a>(
        &self,
        target: &Path,
        mode: PublishMode<'a>,
    ) -> io::Result<Option<&'a Path>> {
        let PublishMode::Retiring(source, expected) = mode else {
            return Ok(None);
        };
        let (parent, name) = split_target(source)?;
        let (target_parent, target_name) = split_target(target)?;
        // Only siblings can alias. After a directory spelling changes,
        // the rest of the path may move or take a new filename as well.
        let alias = if parent == target_parent {
            name != target_name && logical_name(name) == logical_name(target_name)
        } else {
            parent
                .iter()
                .zip(target_parent)
                .find(|(old, new)| old != new)
                .is_some_and(|(old, new)| logical_name(old) == logical_name(new))
        };
        if !alias {
            return Ok(None);
        }
        if !matches_stamp(&self.open_dir(parent)?, name, expected)? {
            return Err(conflict(
                "the original spelling no longer identifies the confirmed file",
            ));
        }
        Ok(Some(source))
    }

    pub(crate) fn open_subdirectory(
        &self,
        parent: &Dir,
        full_path: &Path,
        name: &OsStr,
    ) -> io::Result<Dir> {
        let raw_full = full_path
            .to_str()
            .ok_or_else(|| invalid("vault filenames must be UTF-8"))?;
        if raw_full.len() > 32_760 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidFilename,
                "vault path exceeds its byte limit",
            ));
        }
        let name = relative_component(Component::Normal(name))?;
        let raw_name = name
            .to_str()
            .ok_or_else(|| invalid("vault filenames must be UTF-8"))?;
        PortableFilename::parse(raw_name).map_err(|_| invalid("invalid portable filename"))?;
        let child = open_child_dir(parent, name)?;
        platform::require_same_mount(parent, &child)?;
        Ok(child)
    }

    pub(crate) fn list_dir(&self, dir: &Dir) -> io::Result<Vec<VaultEntry>> {
        let mut entries = Vec::new();
        for entry in dir.entries()? {
            let Some(entry) = present(entry)? else {
                continue;
            };
            // Keep the native name until the caller can classify it. A
            // nonportable Markdown name or subtree can hide a moved note.
            let name = entry.file_name();
            // A temporary sibling may disappear between readdir and stat.
            // NotFound for one name must not hide a move elsewhere in this directory.
            let Some(info) = present(dir.symlink_metadata(&name))? else {
                continue;
            };
            let kind = entry_kind(&info);
            let fingerprint = EntryFingerprint::from_metadata(&info);
            entries.push(VaultEntry {
                name,
                kind,
                fingerprint,
            });
        }
        Ok(entries)
    }

    #[cfg(all(test, unix))]
    pub(crate) fn list(&self, path: &Path) -> io::Result<Vec<VaultEntry>> {
        let dir = self.open_dir(path)?;
        self.list_dir(&dir)
    }

    #[cfg(all(test, unix))]
    fn list_with_metadata(
        &self,
        path: &Path,
        mut metadata: impl FnMut(&Dir, &OsStr) -> io::Result<Metadata>,
    ) -> io::Result<Vec<VaultEntry>> {
        let dir = self.open_dir(path)?;
        let mut entries = Vec::new();
        for entry in dir.entries()? {
            let Some(entry) = present(entry)? else {
                continue;
            };
            let name = entry.file_name();
            let Some(info) = present(metadata(&dir, &name))? else {
                continue;
            };
            let kind = entry_kind(&info);
            let fingerprint = EntryFingerprint::from_metadata(&info);
            entries.push(VaultEntry {
                name,
                kind,
                fingerprint,
            });
        }
        Ok(entries)
    }

    /// Only inspect the type of a single native leaf in its validated
    /// parent. Never follow it or open a file by a nonportable name.
    #[cfg(unix)]
    pub(crate) fn is_regular_entry(&self, path: &Path) -> bool {
        let (Some(parent), Some(leaf)) = (path.parent(), path.file_name()) else {
            return false;
        };
        self.open_dir(parent)
            .and_then(|dir| dir.symlink_metadata(leaf))
            .is_ok_and(|metadata| entry_kind(&metadata) == EntryKind::File)
    }

    pub(crate) fn entry_kind(&self, path: &Path) -> io::Result<Option<EntryKind>> {
        let Some((parent, name)) = present(self.parent(path))? else {
            return Ok(None);
        };
        Ok(present(parent.symlink_metadata(name))?
            .as_ref()
            .map(entry_kind))
    }

    /// Checks the exact spelling of each component. A case or normalization
    /// alias can resolve to an object whose former spelling is now absent.
    pub(crate) fn entry_kind_exact(&self, path: &Path) -> io::Result<Option<EntryKind>> {
        let (parent, leaf) = split_target(path)?;
        let Some(dir) = self.open_dir_exact(parent)? else {
            return Ok(None);
        };
        let Some(metadata) = present(dir.symlink_metadata(leaf))? else {
            return Ok(None);
        };
        let kind = entry_kind(&metadata);
        // Never follow a special entry in order to infer its physical name.
        if kind == EntryKind::Special {
            let mut exact = false;
            for entry in dir.entries()? {
                if entry?.file_name() == leaf {
                    exact = true;
                    break;
                }
            }
            return Ok(exact.then_some(kind));
        }
        #[cfg(target_os = "macos")]
        if kind == EntryKind::File {
            check_file_before_open(&metadata)?;
        }
        let mut options = OpenOptions::new();
        options
            .read(true)
            .maybe_dir(kind == EntryKind::Directory)
            .nonblock(true)
            .follow(FollowSymlinks::No);
        platform::set_metadata_options(&mut options);
        let Some(file) = present(dir.open_with(leaf, &options))? else {
            return Ok(None);
        };
        if kind != entry_kind(&file.metadata()?) {
            return Err(conflict("vault entry kind changed during exact lookup"));
        }
        platform::require_file_mount(&dir, &file)?;
        Ok(platform::file_name_matches(&file, leaf)?.then_some(kind))
    }

    /// Return the alias verdict for this leaf and only cache a complete listing.
    pub(crate) fn scan_sibling_aliases(
        &self,
        path: &Path,
    ) -> io::Result<(bool, Option<SiblingInventory>)> {
        let (parent, leaf) = split_target(path)?;
        let Some(dir) = self.open_dir_exact(parent)? else {
            return Ok((false, None));
        };
        let mut inventory = SiblingInventory::default();
        for entry in dir.entries()? {
            let entry = match present(entry) {
                Ok(Some(entry)) => entry,
                Ok(None) => continue,
                // A single-leaf scan would have stopped at the earlier alias.
                Err(_) if inventory.has_alias(leaf) => return Ok((true, None)),
                Err(error) => return Err(error),
            };
            let actual = entry.file_name();
            let Some(name) = actual.to_str() else {
                continue;
            };
            let key = if name.is_ascii() {
                name.to_ascii_lowercase()
            } else {
                lookup_key(name)
            };
            inventory
                .spellings
                .entry(key)
                .and_modify(|spelling| {
                    if spelling.as_ref() != Some(&actual) {
                        *spelling = None;
                    }
                })
                .or_insert(Some(actual));
        }
        Ok((inventory.has_alias(leaf), Some(inventory)))
    }

    /// Returns only a held directory whose components have the requested spelling.
    fn open_dir_exact(&self, path: &Path) -> io::Result<Option<Dir>> {
        validate_relative_path(path)?;
        let mut dir = self.dir.try_clone()?;
        for component in path.components() {
            let name = relative_component(component)?;
            let Some(metadata) = present(dir.symlink_metadata(name))? else {
                return Ok(None);
            };
            if entry_kind(&metadata) != EntryKind::Directory {
                return Err(invalid("exact path traversal requires a regular directory"));
            }
            let next = match dir.open_dir_nofollow(name) {
                Ok(next) => next,
                Err(error) if error.kind() == io::ErrorKind::NotFound => {
                    if present(dir.symlink_metadata(name))?.is_some() {
                        return Err(invalid("vault path contains an ambiguous directory entry"));
                    }
                    return Ok(None);
                }
                Err(error) => return Err(error),
            };
            if entry_kind(&next.dir_metadata()?) != EntryKind::Directory {
                return Err(invalid("exact path traversal requires a regular directory"));
            }
            platform::require_same_mount(&dir, &next)?;
            if !platform::directory_name_matches(&next, name)? {
                return Ok(None);
            }
            dir = next;
        }
        Ok(Some(dir))
    }

    pub(crate) fn read_durable_stage(
        &self,
        slot: &Path,
        max_bytes: usize,
    ) -> io::Result<Option<ObservedFile>> {
        let Some((parent, name)) = present(self.parent(slot))? else {
            return Ok(None);
        };
        validate_slot_name(name)?;
        let observed = observe_checked(&parent, name, max_bytes, true, true)?;
        if observed.is_some() {
            sync_dir(&parent)?;
        }
        Ok(observed)
    }

    pub(crate) fn validate_publication_path(&self, path: &Path) -> io::Result<()> {
        const PLACEHOLDER: &str =
            "0000000000000000000000000000000000000000000000000000000000000000";
        let slot = Self::operation_slot(path, PLACEHOLDER)?;
        #[cfg(unix)]
        {
            let length = |path: &Path| self.path.join(path).as_os_str().as_encoded_bytes().len();
            if length(path).max(length(&slot)) >= libc::PATH_MAX as usize {
                return Err(io::Error::from_raw_os_error(libc::ENAMETOOLONG));
            }
        }
        #[cfg(not(unix))]
        let _ = slot;
        Ok(())
    }

    pub(crate) fn check_stamp(
        &self,
        path: &Path,
        stamp: Option<&FileStamp>,
    ) -> io::Result<StampMatch> {
        let Some(stamp) = stamp else {
            return Ok(if self.entry_kind(path)?.is_none() {
                StampMatch::Matched
            } else {
                StampMatch::Mismatched
            });
        };
        let Some((parent, name)) = present(self.parent(path))? else {
            return Ok(StampMatch::Mismatched);
        };
        if present(parent.symlink_metadata(name))?.is_none() {
            return Ok(StampMatch::Mismatched);
        }
        match read_matching_stamp(&parent, name, stamp) {
            Ok(Some(_)) => Ok(StampMatch::Matched),
            Ok(None) => Ok(StampMatch::Mismatched),
            Err(error) if path_error(&error) => Ok(StampMatch::Unreadable),
            Err(error) => Err(error),
        }
    }

    pub(crate) fn matches_stamp(&self, path: &Path, stamp: Option<&FileStamp>) -> io::Result<bool> {
        Ok(self.check_stamp(path, stamp)? == StampMatch::Matched)
    }

    /// Lightweight no-read check that `path` still refers to the exact same
    /// regular single-link file identity, size, and modification time as `stamp`.
    pub(crate) fn matches_file_metadata(&self, path: &Path, stamp: &FileStamp) -> io::Result<bool> {
        self.matches_file_metadata_with_hooks(path, stamp, || {}, || {})
    }

    pub(super) fn matches_file_metadata_with_hooks(
        &self,
        path: &Path,
        stamp: &FileStamp,
        before_open: impl FnOnce(),
        after_open: impl FnOnce(),
    ) -> io::Result<bool> {
        let (parent_path, name) = split_target(path)?;
        let Some(parent) = self.open_dir_exact(parent_path)? else {
            return Ok(false);
        };
        let Some(metadata) = present(parent.symlink_metadata(name))? else {
            return Ok(false);
        };
        if entry_kind(&metadata) != EntryKind::File {
            return Ok(false);
        }
        #[cfg(not(target_os = "linux"))]
        check_file_before_open(&metadata)?;
        before_open();
        let mut options = OpenOptions::new();
        options.read(true).nonblock(true).follow(FollowSymlinks::No);
        platform::set_metadata_options(&mut options);
        let Some(file) = present(parent.open_with(name, &options))? else {
            return Ok(false);
        };
        after_open();
        let actual = checked_file_metadata(&file)?;
        platform::require_file_mount(&parent, &file)?;
        if !platform::file_name_matches(&file, name)?
            || !platform::still_names(&parent, name, &file)?
        {
            return Ok(false);
        }
        let unix_epoch = cap_std::time::SystemTime::from_std(std::time::UNIX_EPOCH);
        let modified = actual.modified()?;
        let mtime_ns = match modified.duration_since(unix_epoch) {
            Ok(duration) => duration.as_nanos() as i128,
            Err(error) => -(error.duration().as_nanos() as i128),
        };
        Ok(platform::file_identity(&file, &actual)? == stamp.identity
            && actual.len() == stamp.size
            && mtime_ns == stamp.mtime_ns)
    }

    pub(crate) fn matches_retiring_alias(
        &self,
        target: &Path,
        mode: PublishMode<'_>,
    ) -> io::Result<bool> {
        let PublishMode::Retiring(_, expected) = mode else {
            return Ok(false);
        };
        if self.spelling_source(target, mode)?.is_none() || self.entry_kind_exact(target)?.is_some()
        {
            return Ok(false);
        }
        let (parent, name) = match self.parent(target) {
            Ok(parent) => parent,
            Err(error) if path_error(&error) => return Ok(false),
            Err(error) => return Err(error),
        };
        let max = usize::try_from(expected.size)
            .map_err(|_| invalid("file size exceeds platform limit"))?;
        match observe_checked(&parent, name, max, false, false) {
            Ok(file) => Ok(file.is_some_and(|file| same_file_content(&file.stamp, expected))),
            Err(error) if path_error(&error) => Ok(false),
            Err(error) => Err(error),
        }
    }

    fn publish_after_check(
        &self,
        target: &Path,
        slot: &Path,
        expected: Option<&FileStamp>,
        staged: &FileStamp,
        mode: PublishMode<'_>,
        before_namespace_change: impl FnOnce(),
    ) -> io::Result<Publication> {
        let (parent, target_name, stage_name) = self.publication_names(target, slot)?;
        if read_slot_or_post_mutation_stamp(&parent, stage_name, staged)?.is_none() {
            return Ok(Publication::Conflict);
        }
        match expected {
            None => {
                if present(parent.symlink_metadata(target_name))?.is_some() {
                    return Ok(Publication::Conflict);
                }
                self.check_new_name(&parent, target, mode)?;
                before_namespace_change();
                self.check_git()?;
                match platform::rename_no_replace(&parent, stage_name, target_name) {
                    Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                        return Ok(Publication::Conflict);
                    }
                    result => result?,
                }
            }
            Some(expected) => {
                if !matches_stamp(&parent, target_name, expected)? {
                    return Ok(Publication::Conflict);
                }
                if mode == PublishMode::Conversion {
                    self.recovery.probe(&parent, target_name)?;
                }
                before_namespace_change();
                self.check_git()?;
                platform::replace_existing(&parent, stage_name, target_name)?;
            }
        }
        sync_dir(&parent)?;
        let Some(published) = read_slot_or_post_mutation_stamp(&parent, target_name, staged)?
        else {
            return Ok(Publication::Conflict);
        };
        let displaced = if let Some(expected) = expected {
            let Some(stamp) = read_slot_or_post_mutation_stamp(&parent, stage_name, expected)?
            else {
                return Ok(Publication::Conflict);
            };
            Some(CapturedFile {
                path: slot.to_owned(),
                stamp,
            })
        } else {
            None
        };
        Ok(Publication::Applied {
            published,
            displaced,
        })
    }

    /// Capture the actual directory entry before verification. Replaced or
    /// modified captures survive in the slot so reconciliation can preserve them.
    fn withdraw_after_check(
        &self,
        target: &Path,
        slot: &Path,
        expected: &FileStamp,
        before_namespace_change: impl FnOnce(),
    ) -> io::Result<Withdrawal> {
        self.validate_publication_path(target)?;
        let Some((parent, target_name, slot_name)) = present(self.publication_names(target, slot))?
        else {
            return Ok(Withdrawal::Missing);
        };
        if present(parent.symlink_metadata(target_name))?.is_none() {
            return Ok(Withdrawal::Missing);
        }
        if !matches_stamp(&parent, target_name, expected)? {
            return Ok(Withdrawal::Conflict);
        }
        before_namespace_change();
        self.check_git()?;
        platform::rename_no_replace(&parent, target_name, slot_name)?;
        sync_dir(&parent)?;
        let Some(stamp) = read_slot_or_post_mutation_stamp(&parent, slot_name, expected)? else {
            return Ok(Withdrawal::CapturedConflict);
        };
        Ok(Withdrawal::Captured(CapturedFile {
            path: slot.to_owned(),
            stamp,
        }))
    }

    fn open_or_create_dir(
        &self,
        path: &Path,
        create: bool,
        source: Option<&Path>,
    ) -> io::Result<Dir> {
        validate_relative_path(path)?;
        let mut dir = self.dir.try_clone()?;
        let mut former = source.map(Path::iter);
        for name in path.components() {
            let name = relative_component(name)?;
            // Only the first differing component shares a parent with its
            // old spelling. Never rename a directory or take its other files.
            let alias = former
                .as_mut()
                .and_then(Iterator::next)
                .filter(|old| *old != name);
            if alias.is_some() {
                reject_alias(&dir, name, alias)?;
                former = None;
            }
            let next = match open_child_dir(&dir, name) {
                Err(error) if create && error.kind() == io::ErrorKind::NotFound => {
                    if alias.is_none() {
                        reject_alias(&dir, name, None)?;
                    }
                    match dir.create_dir(name) {
                        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => (),
                        result => result?,
                    }
                    sync_dir(&dir)?;
                    open_child_dir(&dir, name)?
                }
                result => result?,
            };
            platform::require_same_mount(&dir, &next)?;
            dir = next;
        }
        Ok(dir)
    }

    fn parent<'p>(&self, path: &'p Path) -> io::Result<(Dir, &'p OsStr)> {
        let (parent, name) = split_target(path)?;
        Ok((self.open_dir(parent)?, name))
    }

    fn sibling_names<'p>(
        &self,
        source: &'p Path,
        target: &'p Path,
    ) -> io::Result<(Dir, &'p OsStr, &'p OsStr)> {
        let (source_parent, source_name) = split_target(source)?;
        let (target_parent, target_name) = split_target(target)?;
        if source_parent != target_parent || logical_name(source_name) == logical_name(target_name)
        {
            return Err(invalid("publication requires distinct sibling names"));
        }
        Ok((self.open_dir(source_parent)?, source_name, target_name))
    }

    fn publication_names<'p>(
        &self,
        target: &'p Path,
        stage: &'p Path,
    ) -> io::Result<(Dir, &'p OsStr, &'p OsStr)> {
        let (parent, target_name, stage_name) = self.sibling_names(target, stage)?;
        let stage_id = stage_name
            .to_str()
            .and_then(|name| name.strip_prefix(STAGE_PREFIX))
            .ok_or_else(|| invalid("invalid staging slot"))?;
        Self::operation_slot(target, stage_id)?;
        if is_internal_name(target_name) {
            return Err(invalid("cannot publish to an operation slot"));
        }
        Ok((parent, target_name, stage_name))
    }
}

pub(crate) fn is_internal_name(name: &OsStr) -> bool {
    name.to_str()
        .is_some_and(|s| lookup_key(s).starts_with(STAGE_PREFIX))
}

pub(crate) fn sync_dir(dir: &Dir) -> io::Result<()> {
    platform::sync_dir(dir)
}

fn validate_slot_name(name: &OsStr) -> io::Result<()> {
    let id = name
        .to_str()
        .and_then(|s| s.strip_prefix(STAGE_PREFIX))
        .ok_or_else(|| invalid("cleanup requires a reserved operation slot"))?;
    VaultDir::operation_slot(Path::new("witness"), id)?;
    Ok(())
}

fn split_target(path: &Path) -> io::Result<(&Path, &OsStr)> {
    validate_relative_path(path)?;
    let name = path.file_name().ok_or_else(|| invalid("empty file path"))?;
    let parent = path
        .parent()
        .ok_or_else(|| invalid("invalid file parent"))?;
    Ok((parent, name))
}

pub(crate) fn validate_relative_path(path: &Path) -> io::Result<()> {
    let raw = path
        .to_str()
        .ok_or_else(|| invalid("vault filenames must be UTF-8"))?;
    if raw.len() > 32_760 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidFilename,
            "vault path exceeds its byte limit",
        ));
    }
    if raw.is_empty() {
        return Ok(());
    }
    #[cfg(windows)]
    let parts = raw.split(['/', '\\']);
    #[cfg(unix)]
    let parts = raw.split('/');
    for name in parts {
        PortableFilename::parse(name).map_err(|_| invalid("invalid portable filename"))?;
    }
    Ok(())
}

fn relative_component(component: Component<'_>) -> io::Result<&OsStr> {
    if let Component::Normal(name) = component {
        Ok(name)
    } else {
        Err(invalid(
            "vault paths must be relative and cannot traverse parents",
        ))
    }
}

fn open_child_dir(parent: &Dir, name: &OsStr) -> io::Result<Dir> {
    match platform::open_child_dir(parent, name) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            if present(parent.symlink_metadata(name))?.is_some() {
                return Err(invalid("vault path contains an ambiguous directory entry"));
            }
            Err(error)
        }
        result => result,
    }
}

fn entry_kind(metadata: &Metadata) -> EntryKind {
    if platform::is_link(metadata) {
        EntryKind::Special
    } else if metadata.is_dir() {
        EntryKind::Directory
    } else if metadata.is_file() {
        EntryKind::File
    } else {
        EntryKind::Special
    }
}

fn present<T>(result: io::Result<T>) -> io::Result<Option<T>> {
    match result {
        Ok(value) => Ok(Some(value)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

fn invalid(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message)
}

fn conflict(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::AlreadyExists, message)
}

fn logical_name(name: &OsStr) -> String {
    lookup_key(name.to_str().expect("validated UTF-8 name"))
}

fn has_alias_entry(parent: &Dir, name: &OsStr, former: Option<&OsStr>) -> io::Result<bool> {
    let key = logical_name(name);
    for entry in parent.entries()? {
        let Some(entry) = present(entry)? else {
            continue;
        };
        let actual = entry.file_name();
        if actual != name
            && Some(actual.as_os_str()) != former
            && actual.to_str().is_some_and(|actual| {
                // The target key is already normalized. ASCII neighbors
                // only need a case fold, even for a non-ASCII target.
                if actual.is_ascii() {
                    actual.eq_ignore_ascii_case(&key)
                } else {
                    lookup_key(actual) == key
                }
            })
        {
            return Ok(true);
        }
    }
    Ok(false)
}

fn reject_alias(parent: &Dir, name: &OsStr, former: Option<&OsStr>) -> io::Result<()> {
    if has_alias_entry(parent, name, former)? {
        return Err(conflict("case or Unicode filename collision"));
    }
    Ok(())
}

fn check_file_before_open(metadata: &Metadata) -> io::Result<()> {
    if entry_kind(metadata) != EntryKind::File {
        return Err(invalid("expected a regular file"));
    }
    // Reject known aliases before opening them: even closing an unread
    // hard link to a live database would release SQLite's POSIX locks.
    // Recheck the opened handle in checked_file_metadata on every platform.
    #[cfg(unix)]
    if cap_fs_ext::MetadataExt::nlink(metadata) != 1 {
        return Err(invalid("expected a single-link file"));
    }
    Ok(())
}

fn observe(parent: &Dir, name: &OsStr, max_bytes: usize) -> io::Result<Option<ObservedFile>> {
    observe_checked(parent, name, max_bytes, true, false)
}

fn observe_checked(
    parent: &Dir,
    name: &OsStr,
    max_bytes: usize,
    exact: bool,
    flush: bool,
) -> io::Result<Option<ObservedFile>> {
    #[cfg(target_os = "linux")]
    let file = platform::open_observed_file(parent, name)?;
    #[cfg(not(target_os = "linux"))]
    let file = {
        let Some(before) = present(parent.symlink_metadata(name))? else {
            return Ok(None);
        };
        check_file_before_open(&before)?;
        let mut options = OpenOptions::new();
        options.read(true).nonblock(true).follow(FollowSymlinks::No);
        #[cfg(windows)]
        options.write(flush);
        platform::set_read_options(&mut options);
        let Some(file) = present(parent.open_with(name, &options))? else {
            return Ok(None);
        };
        platform::require_file_mount(parent, &file)?;
        Some(file)
    };
    let Some(mut file) = file else {
        return Ok(None);
    };
    if exact {
        platform::verify_name(&file, name)?;
    }
    let before_flush = flush.then(|| checked_file_metadata(&file)).transpose()?;
    let observed = observe_open(&mut file, max_bytes)?;
    if let Some(metadata) = before_flush {
        file.sync_all()?;
        if !platform::same_read_metadata(&metadata, &checked_file_metadata(&file)?)? {
            return Err(conflict("vault file metadata changed while flushing"));
        }
    }
    if !platform::still_names(parent, name, &file)? {
        return Err(conflict("vault file changed while reading"));
    }
    Ok(Some(observed))
}

fn observe_open(file: &mut CapFile, max_bytes: usize) -> io::Result<ObservedFile> {
    let metadata = checked_file_metadata(file)?;
    let limit = u64::try_from(max_bytes).unwrap_or(u64::MAX);
    if metadata.len() > limit {
        return Err(invalid("vault entry exceeds its byte budget"));
    }
    let mut bytes = Vec::new();
    file.take(limit.saturating_add(1)).read_to_end(&mut bytes)?;
    if bytes.len() > max_bytes || bytes.len() as u64 != metadata.len() {
        return Err(conflict("vault file size changed while reading"));
    }
    let stamp = stamp_from_file(file, &bytes)?;
    if !platform::same_read_metadata(&metadata, &checked_file_metadata(file)?)? {
        return Err(conflict("vault file metadata changed while reading"));
    }
    Ok(ObservedFile { stamp, bytes })
}

fn checked_file_metadata(file: &CapFile) -> io::Result<Metadata> {
    let metadata = file.metadata()?;
    if entry_kind(&metadata) != EntryKind::File || platform::link_count(file, &metadata)? != 1 {
        return Err(invalid("links and special files cannot be imported"));
    }
    Ok(metadata)
}

fn stamp_from_file(file: &CapFile, bytes: &[u8]) -> io::Result<FileStamp> {
    let metadata = checked_file_metadata(file)?;
    let unix_epoch = cap_std::time::SystemTime::from_std(std::time::UNIX_EPOCH);
    let modified = metadata.modified()?;
    let mtime_ns = match modified.duration_since(unix_epoch) {
        Ok(duration) => duration.as_nanos() as i128,
        Err(error) => -(error.duration().as_nanos() as i128),
    };
    Ok(FileStamp {
        identity: platform::file_identity(file, &metadata)?,
        size: metadata.len(),
        mtime_ns,
        digest: ContentDigest::from_bytes(*blake3::hash(bytes).as_bytes()),
    })
}

fn read_matching_stamp(
    parent: &Dir,
    name: &OsStr,
    stamp: &FileStamp,
) -> io::Result<Option<FileStamp>> {
    read_stamp_matching(parent, name, stamp, false)
}

fn read_slot_or_post_mutation_stamp(
    parent: &Dir,
    name: &OsStr,
    stamp: &FileStamp,
) -> io::Result<Option<FileStamp>> {
    // For an operation slot or any post-mutation check after rename/exchange +
    // sync_dir succeeded, an unreadable entry (e.g. chmod 0000, symlink, dir,
    // ELOOP, or sharing violation) cannot match the expected stamp and must be
    // reported as a conflict rather than an error that hides the slot.
    read_stamp_matching(parent, name, stamp, true)
}

fn read_stamp_matching(
    parent: &Dir,
    name: &OsStr,
    stamp: &FileStamp,
    allow_unreadable_entry: bool,
) -> io::Result<Option<FileStamp>> {
    if allow_unreadable_entry && present(parent.symlink_metadata(name))?.is_none() {
        return Ok(None);
    }
    let max =
        usize::try_from(stamp.size).map_err(|_| invalid("file size exceeds platform limit"))?;
    match observe(parent, name, max) {
        Ok(Some(observed)) if same_file_content(&observed.stamp, stamp) => Ok(Some(observed.stamp)),
        Ok(_) => Ok(None),
        Err(error)
            if matches!(
                error.kind(),
                io::ErrorKind::InvalidInput | io::ErrorKind::AlreadyExists
            ) || (allow_unreadable_entry && path_error(&error)) =>
        {
            Ok(None)
        }
        Err(error) => Err(error),
    }
}

pub(crate) fn same_file_content(left: &FileStamp, right: &FileStamp) -> bool {
    left.identity == right.identity && left.size == right.size && left.digest == right.digest
}

fn matches_stamp(parent: &Dir, name: &OsStr, stamp: &FileStamp) -> io::Result<bool> {
    Ok(read_matching_stamp(parent, name, stamp)?.is_some())
}

fn private_file_entry(dir: &Dir, name: &OsStr) -> io::Result<Option<CapFile>> {
    let Some(metadata) = present(dir.symlink_metadata(name))? else {
        return Ok(None);
    };
    check_file_before_open(&metadata)?;
    let mut options = OpenOptions::new();
    options.read(true).nonblock(true).follow(FollowSymlinks::No);
    platform::set_private_metadata_options(&mut options);
    let Some(file) = present(dir.open_with(name, &options))? else {
        // SQLite can remove a regular WAL or SHM between the two reads.
        return Ok(None);
    };
    checked_file_metadata(&file)?;
    platform::require_file_mount(dir, &file)?;
    platform::verify_name(&file, name)?;
    platform::verify_private_file(&file)?;
    Ok(Some(file))
}

pub(crate) fn create_private_file(dir: &Dir, name: &OsStr, read: bool) -> io::Result<CapFile> {
    let mut options = OpenOptions::new();
    options
        .read(read)
        .write(true)
        .create_new(true)
        .follow(FollowSymlinks::No);
    platform::set_stage_options(&mut options);
    let file = dir.open_with(name, &options)?;
    if let Err(error) = platform::ensure_private_file_mode(&file, false) {
        let _ = dir.remove_file(name);
        return Err(error);
    }
    Ok(file)
}

fn acquire_lock(dir: &Dir, name: &OsStr) -> io::Result<File> {
    let mut options = OpenOptions::new();
    options
        .read(true)
        .write(true)
        .create_new(true)
        .nonblock(true)
        .follow(FollowSymlinks::No);
    platform::set_lock_options(&mut options);
    let file = if let Some(existing) = private_file_entry(dir, name)? {
        platform::open_existing_lock(dir, name, &existing)?
    } else {
        match dir.open_with(name, &options) {
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                let existing = private_file_entry(dir, name)?
                    .ok_or_else(|| conflict("lock disappeared after another process created it"))?;
                platform::open_existing_lock(dir, name, &existing)?
            }
            Ok(file) => {
                platform::ensure_private_file_mode(&file, false)?;
                file
            }
            Err(error) => return Err(error),
        }
    };
    checked_file_metadata(&file)?;
    platform::verify_private_file(&file)?;
    let file = file.into_std();
    match file.try_lock() {
        Ok(()) => Ok(file),
        Err(TryLockError::WouldBlock) => Err(io::Error::new(
            io::ErrorKind::WouldBlock,
            "the desktop data root is already locked",
        )),
        Err(TryLockError::Error(error)) => Err(error),
    }
}
