use std::{
    env,
    ffi::OsStr,
    io,
    path::{Path, PathBuf, Prefix},
};

use cap_fs_ext::{
    DirExt, FollowSymlinks, MetadataExt, OpenOptionsFollowExt, OpenOptionsMaybeDirExt,
    OpenOptionsSyncExt,
};
use cap_std::fs::{Dir, DirBuilder, DirBuilderExt, File, Metadata, OpenOptions, OpenOptionsExt};
use rustix::fs::{RenameFlags, renameat_with};

use super::{FileIdentity, FileStamp, conflict, invalid, recovery::SlotCleanup};
#[cfg(target_os = "linux")]
use super::{observe_open, same_file_content};

pub fn system_data_path() -> io::Result<PathBuf> {
    #[cfg(not(target_os = "macos"))]
    if let Some(directory) = env::var_os("XDG_DATA_HOME").filter(|value| !value.is_empty()) {
        let directory = PathBuf::from(directory);
        if !directory.is_absolute() {
            return Err(invalid("XDG_DATA_HOME must be absolute"));
        }
        return Ok(directory.join("notarium"));
    }

    let home = env::var_os("HOME")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .ok_or_else(|| invalid("HOME must name an absolute directory"))?;
    #[cfg(target_os = "macos")]
    let path = home.join("Library/Application Support/ai.notarium.desktop");
    #[cfg(not(target_os = "macos"))]
    let path = home.join(".local/share/notarium");
    Ok(path)
}

pub fn verify_prefix(_prefix: Prefix<'_>) -> io::Result<()> {
    Err(invalid("unexpected device prefix in desktop root"))
}

pub fn create_private_dir(parent: &Dir, name: &OsStr) -> io::Result<()> {
    let mut builder = DirBuilder::new();
    builder.mode(0o700);
    parent.create_dir_with(name, &builder)
}

pub fn verify_private_dir(dir: &Dir) -> io::Result<()> {
    use cap_std::fs::MetadataExt as _;
    let info = dir.dir_metadata()?;
    if info.uid() != rustix::process::geteuid().as_raw() || info.mode() & 0o7777 != 0o700 {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "the desktop data directory must be owned by the current user and have mode 0700",
        ));
    }
    #[cfg(target_os = "macos")]
    apple::verify_private_acl(dir, false)?;
    #[cfg(target_os = "linux")]
    linux::verify_private_acl(dir)?;
    Ok(())
}

pub fn verify_private_ancestor(dir: &Dir) -> io::Result<()> {
    use cap_std::fs::MetadataExt as _;
    let info = dir.dir_metadata()?;
    let mode = info.mode();
    let trusted_owner = info.uid() == 0 || info.uid() == rustix::process::geteuid().as_raw();
    // Under a trusted sticky directory (such as /tmp), another user cannot
    // replace a child owned by us. Non-sticky writable ancestors lack that
    // protection for the ambient path later used by SQLite.
    if !trusted_owner || (mode & 0o022 != 0 && mode & 0o1000 == 0) {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "the desktop data directory has a replaceable ancestor",
        ));
    }
    #[cfg(target_os = "macos")]
    apple::verify_private_acl(dir, true)?;
    Ok(())
}

pub fn verify_storage_dir(dir: &Dir) -> io::Result<()> {
    use cap_std::fs::MetadataExt as _;
    let info = dir.dir_metadata()?;
    if info.uid() != rustix::process::geteuid().as_raw() || info.mode() & 0o7777 != 0o700 {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "the private SQLite directory must be owned by the current user and have mode 0700",
        ));
    }
    #[cfg(target_os = "macos")]
    apple::verify_private_acl(dir, false)?;
    #[cfg(target_os = "linux")]
    linux::verify_private_acl(dir)?;
    Ok(())
}

pub fn exclude_private_backup(dir: &Dir, path: &Path) -> io::Result<()> {
    #[cfg(target_os = "macos")]
    apple::exclude_backup(dir, path)?;
    #[cfg(not(target_os = "macos"))]
    let _ = (dir, path);
    Ok(())
}

pub fn directory_identity(dir: &Dir) -> io::Result<FileIdentity> {
    Ok(identity(&dir.dir_metadata()?))
}

pub fn open_child_dir(parent: &Dir, name: &OsStr) -> io::Result<Dir> {
    let child = parent.open_dir_nofollow(name)?;
    if !directory_name_matches(&child, name)? {
        return Err(conflict(
            "the requested vault path aliases another directory name",
        ));
    }
    Ok(child)
}

pub fn directory_name_matches(dir: &Dir, requested: &OsStr) -> io::Result<bool> {
    exact_name(dir, requested)
}

pub fn file_name_matches(file: &File, requested: &OsStr) -> io::Result<bool> {
    exact_name(file, requested)
}

fn exact_name(object: &impl std::os::fd::AsRawFd, requested: &OsStr) -> io::Result<bool> {
    #[cfg(target_os = "macos")]
    let actual = apple::physical_path(object)?;
    #[cfg(target_os = "linux")]
    let actual = linux::physical_path(object)?;
    Ok(actual.file_name() == Some(requested))
}

pub fn is_link(metadata: &Metadata) -> bool {
    metadata.file_type().is_symlink()
}

pub fn file_identity(_file: &File, metadata: &Metadata) -> io::Result<FileIdentity> {
    Ok(identity(metadata))
}

pub fn link_count(_file: &File, metadata: &Metadata) -> io::Result<u64> {
    Ok(metadata.nlink())
}

pub fn same_read_metadata(before: &Metadata, after: &Metadata) -> io::Result<bool> {
    use cap_std::fs::MetadataExt as _;
    Ok(before.len() == after.len()
        && before.mtime() == after.mtime()
        && before.mtime_nsec() == after.mtime_nsec()
        && before.ctime() == after.ctime()
        && before.ctime_nsec() == after.ctime_nsec())
}

pub fn still_names(parent: &Dir, name: &OsStr, file: &File) -> io::Result<bool> {
    let Some(actual) = super::present(parent.symlink_metadata(name))? else {
        return Ok(false);
    };
    let opened = file.metadata()?;
    Ok(actual.is_file()
        && actual.nlink() == 1
        && identity(&actual) == identity(&opened)
        && same_read_metadata(&opened, &actual)?)
}

fn identity(metadata: &Metadata) -> FileIdentity {
    FileIdentity {
        volume: metadata.dev(),
        file: metadata.ino().into(),
    }
}

pub fn require_same_mount(parent: &Dir, child: &Dir) -> io::Result<()> {
    #[cfg(target_os = "linux")]
    let same_mount = linux::mount_id(parent)? == linux::mount_id(child)?;
    #[cfg(not(target_os = "linux"))]
    let same_mount = parent.dir_metadata()?.dev() == child.dir_metadata()?.dev();

    if !same_mount {
        return Err(invalid("nested mount inside the vault"));
    }
    Ok(())
}

pub fn require_file_mount(parent: &Dir, file: &File) -> io::Result<()> {
    #[cfg(target_os = "linux")]
    let same_mount = linux::mount_id(parent)? == linux::mount_id(file)?;
    #[cfg(not(target_os = "linux"))]
    let same_mount = parent.dir_metadata()?.dev() == file.metadata()?.dev();

    if !same_mount {
        return Err(invalid("mounted file inside the vault"));
    }
    Ok(())
}

pub fn backing_path(dir: &Dir, path: &Path) -> io::Result<(u64, PathBuf)> {
    #[cfg(target_os = "linux")]
    {
        let _ = path;
        linux::backing_path(dir)
    }
    #[cfg(not(target_os = "linux"))]
    {
        Ok((directory_identity(dir)?.volume, path.to_owned()))
    }
}

pub fn set_stage_options(options: &mut OpenOptions) {
    options.mode(0o600);
}

pub fn set_lock_options(options: &mut OpenOptions) {
    set_stage_options(options);
}

#[cfg(not(target_os = "linux"))]
pub fn set_read_options(_options: &mut OpenOptions) {}

#[cfg(target_os = "linux")]
pub fn open_observed_file(parent: &Dir, name: &OsStr) -> io::Result<Option<File>> {
    open_observed_file_after_check(parent, name, || {})
}

#[cfg(target_os = "linux")]
pub(super) fn open_observed_file_after_check(
    parent: &Dir,
    name: &OsStr,
    after_check: impl FnOnce(),
) -> io::Result<Option<File>> {
    use rustix::fs::{Mode, OFlags, open, openat};
    use std::os::fd::AsRawFd;

    let Some(path_fd) = super::present(
        openat(
            parent,
            name,
            OFlags::PATH | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .map_err(io::Error::from),
    )?
    else {
        return Ok(None);
    };
    let path_file = File::from_std(std::fs::File::from(path_fd));
    super::checked_file_metadata(&path_file)?;
    require_file_mount(parent, &path_file)?;
    after_check();
    // Reopen the checked inode. Opening the shared name again could open a
    // substituted hard link and release a live database's locks on close.
    let fd = open(
        format!("/proc/self/fd/{}", path_file.as_raw_fd()).as_str(),
        OFlags::RDONLY | OFlags::NONBLOCK | OFlags::CLOEXEC,
        Mode::empty(),
    )?;
    Ok(Some(File::from_std(std::fs::File::from(fd))))
}

pub fn set_metadata_options(options: &mut OpenOptions) {
    // Closing a second ordinary descriptor would release SQLite's POSIX
    // locks for the entire process. O_PATH keeps the name and mount checks
    // bound to the file without opening it for I/O.
    #[cfg(target_os = "linux")]
    options.nonblock(false).custom_flags(libc::O_PATH);
    #[cfg(not(target_os = "linux"))]
    let _ = options;
}

pub fn set_private_metadata_options(options: &mut OpenOptions) {
    set_metadata_options(options);
}

#[cfg(target_os = "macos")]
pub fn verify_storage_files(dir: &Dir, names: &[&str]) -> io::Result<()> {
    // Darwin has no O_PATH. Use no-follow stat and a single directory scan
    // for exact spelling on case-insensitive volumes, without opening SQLite.
    let volume = dir.dir_metadata()?.dev();
    let mut existing = Vec::new();
    for name in names.iter().copied().map(OsStr::new) {
        let Some(info) = super::present(dir.symlink_metadata(name))? else {
            continue;
        };
        if !info.is_file() || info.nlink() != 1 || info.dev() != volume {
            return Err(invalid("invalid private storage file"));
        }
        existing.push(name);
    }
    for entry in dir.entries()? {
        let actual = entry?.file_name();
        existing.retain(|name| *name != actual);
    }
    for name in existing {
        // A WAL or SHM may have disappeared during the scan.
        if super::present(dir.symlink_metadata(name))?.is_some() {
            return Err(conflict("private storage path aliases another filename"));
        }
    }
    Ok(())
}

pub fn verify_private_file(_file: &File) -> io::Result<()> {
    Ok(())
}

pub fn open_existing_lock(dir: &Dir, name: &OsStr, checked: &File) -> io::Result<File> {
    let mut options = OpenOptions::new();
    options
        .read(true)
        .write(true)
        .nonblock(true)
        .follow(FollowSymlinks::No);
    set_lock_options(&mut options);
    let file = dir.open_with(name, &options)?;
    if identity(&file.metadata()?) != identity(&checked.metadata()?) {
        return Err(conflict(
            "sidecar lock changed before its handle was acquired",
        ));
    }
    Ok(file)
}

pub fn verify_name(file: &File, requested: &OsStr) -> io::Result<()> {
    if !file_name_matches(file, requested)? {
        return Err(conflict(
            "the requested vault path aliases another filename",
        ));
    }
    Ok(())
}

pub fn sync_dir(dir: &Dir) -> io::Result<()> {
    // An O_PATH capability is sufficient for traversal and rename. Reopen the
    // exact pinned directory for its durability barrier.
    dir.open_with(".", OpenOptions::new().read(true).maybe_dir(true))?
        .sync_all()
}

pub fn rename_no_replace(parent: &Dir, from: &OsStr, to: &OsStr) -> io::Result<()> {
    rename_no_replace_between(parent, from, parent, to)
}

pub fn rename_no_replace_between(
    source: &Dir,
    from: &OsStr,
    target: &Dir,
    to: &OsStr,
) -> io::Result<()> {
    renameat_with(source, from, target, to, RenameFlags::NOREPLACE).map_err(Into::into)
}

pub fn ensure_private_file_mode(file: &File, allow_unsupported: bool) -> io::Result<()> {
    #[cfg(target_os = "linux")]
    {
        use cap_std::fs::MetadataExt as _;
        match rustix::fs::fchmod(file, rustix::fs::Mode::RUSR | rustix::fs::Mode::WUSR) {
            Ok(()) => Ok(()),
            Err(
                rustix::io::Errno::PERM | rustix::io::Errno::OPNOTSUPP | rustix::io::Errno::NOSYS,
            ) if allow_unsupported && file.metadata()?.mode() & 0o600 == 0o600 => Ok(()),
            Err(error) => Err(error.into()),
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (file, allow_unsupported);
        Ok(())
    }
}

pub fn matches_capture_identity(
    dir: &Dir,
    name: &OsStr,
    expected: &FileIdentity,
) -> io::Result<bool> {
    let Some(info) = super::present(dir.symlink_metadata(name))? else {
        return Ok(false);
    };
    Ok(info.is_file() && info.nlink() == 1 && identity(&info) == *expected)
}

pub fn park_private_capture(
    source: &Dir,
    from: &OsStr,
    target: &Dir,
    to: &OsStr,
    expected: &FileIdentity,
) -> io::Result<()> {
    #[cfg(target_os = "linux")]
    {
        use rustix::fs::{FileType, Mode, OFlags, fstat, openat};
        let fd = openat(
            source,
            from,
            OFlags::PATH | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .map_err(io::Error::from)?;
        if !exact_name(&fd, from)? {
            return Err(conflict(
                "the requested vault path aliases another filename",
            ));
        }
        let info = fstat(&fd).map_err(io::Error::from)?;
        let actual = FileIdentity {
            volume: info.st_dev,
            file: u128::from(info.st_ino),
        };
        if FileType::from_raw_mode(info.st_mode) != FileType::RegularFile
            || info.st_nlink != 1
            || actual != *expected
        {
            return Err(conflict(
                "the shared capture slot no longer holds the displaced file",
            ));
        }
    }
    #[cfg(target_os = "macos")]
    {
        let mut exact = false;
        for entry in source.entries()? {
            if entry?.file_name() == from {
                exact = true;
                break;
            }
        }
        if !exact {
            source.symlink_metadata(from)?;
            return Err(conflict(
                "the requested vault path aliases another filename",
            ));
        }
        let info = source.symlink_metadata(from)?;
        if !info.is_file() || info.nlink() != 1 || identity(&info) != *expected {
            return Err(conflict(
                "the shared capture slot no longer holds the displaced file",
            ));
        }
    }
    rename_no_replace_between(source, from, target, to)
}

pub fn verify_parked_capture(_dir: &Dir, _name: &OsStr) -> io::Result<()> {
    // POSIX traversal of the private recovery directory already excludes
    // other accounts.
    Ok(())
}

pub fn exchange_entries(parent: &Dir, from: &OsStr, to: &OsStr) -> io::Result<()> {
    // These names alone are swapped. The exchange does not resolve either as a link.
    renameat_with(parent, from, parent, to, RenameFlags::EXCHANGE).map_err(Into::into)
}

pub fn replace_existing(parent: &Dir, from: &OsStr, to: &OsStr) -> io::Result<()> {
    exchange_entries(parent, from, to)
}

pub(super) fn check_sticky_entry(parent: &Dir, name: &OsStr, uid: u32) -> io::Result<()> {
    use cap_std::fs::MetadataExt as _;

    // Write access and an exchange of two private probes cannot establish
    // permission to replace another owner's entry in a sticky directory.
    let info = parent.dir_metadata()?;
    if info.mode() & 0o1000 != 0 && info.uid() != uid && parent.symlink_metadata(name)?.uid() != uid
    {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "conversion target is owned by another user in a sticky directory",
        ));
    }
    Ok(())
}

pub fn check_conversion_target(parent: &Dir, name: &OsStr) -> io::Result<()> {
    use rustix::fs::{Access, AtFlags, accessat};

    check_sticky_entry(parent, name, rustix::process::geteuid().as_raw())?;
    accessat(
        parent,
        ".",
        Access::WRITE_OK | Access::EXEC_OK,
        AtFlags::EACCESS,
    )?;
    sync_dir(parent)?;
    Ok(())
}

pub fn probe_conversion(parent: &Dir, from: &OsStr, to: &OsStr) -> io::Result<()> {
    // Both names are private probes. No untrusted process can replace their
    // directory entries through the shared vault namespace.
    let mut options = OpenOptions::new();
    options
        .read(true)
        .write(true)
        .create_new(true)
        .follow(FollowSymlinks::No);
    set_stage_options(&mut options);
    let first = parent.open_with(from, &options)?;
    if let Err(error) = ensure_private_file_mode(&first, false) {
        if still_names(parent, from, &first)? {
            let _ = parent.remove_file(from);
            let _ = sync_dir(parent);
        }
        return Err(error);
    }
    let second = match parent.open_with(to, &options) {
        Ok(file) => {
            if let Err(error) = ensure_private_file_mode(&file, false) {
                if still_names(parent, from, &first)? {
                    let _ = parent.remove_file(from);
                }
                if still_names(parent, to, &file)? {
                    let _ = parent.remove_file(to);
                }
                let _ = sync_dir(parent);
                return Err(error);
            }
            file
        }
        Err(error) => {
            if still_names(parent, from, &first)? {
                parent.remove_file(from)?;
                sync_dir(parent)?;
            }
            return Err(error);
        }
    };

    let swapped = exchange_entries(parent, from, to);
    let (first_name, second_name) = if swapped.is_ok() {
        (to, from)
    } else {
        (from, to)
    };
    if !still_names(parent, first_name, &first)? || !still_names(parent, second_name, &second)? {
        return Err(conflict("filesystem conversion probe slots changed"));
    }
    parent.remove_file(first_name)?;
    parent.remove_file(second_name)?;
    sync_dir(parent)?;
    swapped
}

#[cfg(target_os = "macos")]
pub(super) fn clean_slot(
    _parent: &Dir,
    _name: &OsStr,
    _expected: &FileStamp,
    _before_unlink: impl FnOnce() -> io::Result<()>,
) -> io::Result<SlotCleanup> {
    // An ordinary process cannot acquire a Darwin file lease. An editor can
    // still hold the captured inode writable after the namespace exchange.
    // Keep that inode and the durable conflict until explicit resolution.
    Ok(SlotCleanup::Retained)
}

#[cfg(target_os = "linux")]
pub(super) fn clean_slot(
    parent: &Dir,
    name: &OsStr,
    expected: &FileStamp,
    before_unlink: impl FnOnce() -> io::Result<()>,
) -> io::Result<SlotCleanup> {
    // The caller has already relocated the inode into the verified private
    // recovery directory. The lease excludes users of the captured inode.
    let Some(before) = super::present(parent.symlink_metadata(name))? else {
        return Ok(SlotCleanup::Retained);
    };
    if !before.is_file() || before.nlink() != 1 || identity(&before) != expected.identity {
        return Ok(SlotCleanup::Retained);
    }
    let mut options = OpenOptions::new();
    options.read(true).nonblock(true).follow(FollowSymlinks::No);
    let mut file = match parent.open_with(name, &options) {
        Err(error)
            if matches!(
                error.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::PermissionDenied
            ) =>
        {
            return Ok(SlotCleanup::Retained);
        }
        result => result?,
    };
    let initial = file.metadata()?;
    if !initial.is_file() || identity(&initial) != expected.identity {
        return Ok(SlotCleanup::Retained);
    }

    #[cfg(test)]
    if let Some(change) = super::tests::BEFORE_LEASE.take() {
        change();
    }
    if !linux::try_read_lease(&file)? {
        return Ok(SlotCleanup::Retained);
    }

    // Re-read metadata under the held read lease so size and hardlink checks
    // cannot rely on values captured before an active writer closed its fd.
    let info = file.metadata()?;
    if !info.is_file()
        || identity(&info) != expected.identity
        || info.nlink() != 1
        || info.len() != expected.size
    {
        return Ok(SlotCleanup::Retained);
    }

    let max =
        usize::try_from(expected.size).map_err(|_| invalid("file size exceeds platform limit"))?;
    let observed = match observe_open(&mut file, max) {
        Ok(observed) => observed,
        Err(error)
            if matches!(
                error.kind(),
                io::ErrorKind::InvalidInput | io::ErrorKind::AlreadyExists
            ) =>
        {
            return Ok(SlotCleanup::Retained);
        }
        Err(error) => return Err(error),
    };
    if !same_file_content(&observed.stamp, expected) {
        return Ok(SlotCleanup::Retained);
    }
    if !still_names(parent, name, &file)? || !linux::read_lease_intact(&file)? {
        return Ok(SlotCleanup::Retained);
    }
    before_unlink()?;
    // A refused unlink is a known retention, distinct from a failed
    // durability barrier after a successful unlink.
    let unlink = || {
        if !linux::read_lease_intact(&file)? || !still_names(parent, name, &file)? {
            return Ok(false);
        }
        parent.remove_file(name)?;
        Ok(true)
    };
    match unlink() {
        Ok(true) => {}
        Ok(false) => return Ok(SlotCleanup::Retained),
        Err(error) if super::path_error(&error) => return Ok(SlotCleanup::Retained),
        Err(error) => return Err(error),
    }
    sync_dir(parent)?;
    Ok(SlotCleanup::Removed)
}

#[cfg(target_os = "linux")]
pub(super) use linux::check_conversion;

#[cfg(target_os = "linux")]
#[allow(unsafe_code)]
mod linux {
    use super::*;
    use rustix::{
        fd::AsFd,
        fs::{AtFlags, StatxFlags, statx},
    };
    use std::{
        ffi::OsString,
        os::{fd::AsRawFd, unix::ffi::OsStringExt},
    };

    // Linux UAPI <linux/fs.h>, FS_IOC_FSGETXATTR. Use the same inode
    // attributes for the exchange and the subsequent cross-directory rename.
    #[derive(Default)]
    #[repr(C)]
    struct FsXAttr {
        flags: u32,
        extent_size: u32,
        nextents: u32,
        project: u32,
        cow_extent_size: u32,
        pad: [u8; 8],
    }

    impl FsXAttr {
        fn read(file: &File) -> io::Result<Self> {
            const GET: libc::Ioctl = libc::_IOR::<FsXAttr>(b'X' as u32, 31);
            let mut attrs = Self::default();
            // SAFETY: GET fills one repr(C) fsxattr through a live, writable
            // pointer. Neither the descriptor nor the pointer is retained.
            if unsafe { libc::ioctl(file.as_raw_fd(), GET, &mut attrs) } < 0 {
                let error = io::Error::last_os_error();
                return Err(match error.raw_os_error() {
                    Some(libc::ENOTTY | libc::EOPNOTSUPP) => io::Error::new(
                        io::ErrorKind::Unsupported,
                        "cannot verify conversion inode attributes",
                    ),
                    _ => error,
                });
            }
            attrs.check_flags()?;
            Ok(attrs)
        }

        fn check_flags(&self) -> io::Result<()> {
            const IMMUTABLE: u32 = 0x08;
            const APPEND: u32 = 0x10;
            if self.flags & (IMMUTABLE | APPEND) != 0 {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "conversion requires mutable files and directories",
                ));
            }
            Ok(())
        }

        fn accepts(&self, file: &Self) -> io::Result<()> {
            const PROJECT_INHERIT: u32 = 0x200;
            if self.flags & PROJECT_INHERIT != 0 && self.project != file.project {
                return Err(io::Error::new(
                    io::ErrorKind::Unsupported,
                    "conversion would cross an inherited project boundary",
                ));
            }
            Ok(())
        }
    }

    #[test]
    fn conversion_requires_a_moveable_target_in_both_projects() {
        let mut target = FsXAttr::default();
        for flags in [0x08, 0x10] {
            target.flags = flags;
            assert_eq!(
                target.check_flags().unwrap_err().kind(),
                io::ErrorKind::PermissionDenied
            );
        }
        target.flags = 0;
        let mut parent = FsXAttr {
            project: 7,
            ..Default::default()
        };
        parent.accepts(&target).unwrap();
        parent.flags = 0x200;
        assert_eq!(
            parent.accepts(&target).unwrap_err().kind(),
            io::ErrorKind::Unsupported
        );
        target.project = 7;
        parent.accepts(&target).unwrap();
    }

    // Linux UAPI <linux/fscrypt.h>. Compare the complete policy, including
    // its key identifier. A private probe inherits the destination's policy
    // and cannot establish whether the actual displaced file can enter it.
    #[repr(C)]
    #[derive(Debug, Eq, PartialEq)]
    struct EncryptionPolicy {
        size: u64,
        bytes: [u8; 24],
    }

    impl EncryptionPolicy {
        fn read(file: &File) -> io::Result<Option<Self>> {
            let info = statx(file, "", AtFlags::EMPTY_PATH, StatxFlags::BASIC_STATS)?;
            if !info
                .stx_attributes
                .contains(rustix::fs::StatxAttributes::ENCRYPTED)
            {
                return Ok(None);
            }
            // FS_IOC_GET_ENCRYPTION_POLICY_EX encodes only size + version.
            const GET: libc::Ioctl = libc::_IOWR::<[u8; 9]>(b'f' as u32, 22);
            let mut policy = Self {
                size: 24,
                bytes: [0; 24],
            };
            // SAFETY: The live descriptor and initialized repr(C) buffer
            // are valid for this ioctl. The payload capacity is in size.
            if unsafe { libc::ioctl(file.as_raw_fd(), GET, &mut policy) } < 0 {
                return Err(Self::map_read_error(io::Error::last_os_error()));
            }
            Ok(Some(policy))
        }

        fn map_read_error(error: io::Error) -> io::Error {
            if matches!(
                error.raw_os_error(),
                Some(
                    libc::ENOTTY
                        | libc::EOPNOTSUPP
                        | libc::EOVERFLOW
                        | libc::EINVAL
                        | libc::ENODATA
                )
            ) {
                return io::Error::new(
                    io::ErrorKind::Unsupported,
                    "filesystem encryption policy cannot be inspected",
                );
            }
            error
        }

        fn accepts(&self, file: Option<&Self>) -> io::Result<()> {
            if file != Some(self) {
                return Err(io::Error::new(
                    io::ErrorKind::Unsupported,
                    "conversion would cross an encryption policy boundary",
                ));
            }
            Ok(())
        }
    }

    #[test]
    fn encrypted_recovery_requires_the_same_policy_on_the_displaced_file() {
        let recovery = EncryptionPolicy {
            size: 24,
            bytes: [1; 24],
        };
        let different = EncryptionPolicy {
            size: 24,
            bytes: [2; 24],
        };
        recovery.accepts(Some(&recovery)).unwrap();
        for policy in [None, Some(&different)] {
            assert_eq!(
                recovery.accepts(policy).unwrap_err().kind(),
                io::ErrorKind::Unsupported
            );
        }
        for errno in [
            libc::ENOTTY,
            libc::EOPNOTSUPP,
            libc::EOVERFLOW,
            libc::EINVAL,
            libc::ENODATA,
        ] {
            let mapped = EncryptionPolicy::map_read_error(io::Error::from_raw_os_error(errno));
            assert_eq!(mapped.kind(), io::ErrorKind::Unsupported, "errno={errno}");
        }
        let fatal = EncryptionPolicy::map_read_error(io::Error::from_raw_os_error(libc::EIO));
        assert_eq!(fatal.raw_os_error(), Some(libc::EIO));
    }

    pub(in crate::filesystem) fn check_conversion(
        source: &Dir,
        name: &OsStr,
        recovery: &Dir,
    ) -> io::Result<()> {
        let directory =
            |dir: &Dir| dir.open_with(".", OpenOptions::new().read(true).maybe_dir(true));
        let source_attrs = FsXAttr::read(&directory(source)?)?;
        let recovery = directory(recovery)?;
        let recovery_attrs = FsXAttr::read(&recovery)?;
        if let Some(file) = open_observed_file(source, name)? {
            verify_name(&file, name)?;
            let target = FsXAttr::read(&file)?;
            source_attrs.accepts(&target)?;
            recovery_attrs.accepts(&target)?;
            if let Some(policy) = EncryptionPolicy::read(&recovery)? {
                policy.accepts(EncryptionPolicy::read(&file)?.as_ref())?;
            }
        }
        Ok(())
    }

    pub(in crate::filesystem) fn verify_private_acl(dir: &Dir) -> io::Result<()> {
        let handle = dir.open_with(".", OpenOptions::new().read(true).maybe_dir(true))?;
        for attr in [c"system.posix_acl_access", c"system.posix_acl_default"] {
            if let Some(bytes) = read_xattr(&handle, attr)? {
                check_posix_acl_bytes(&bytes)?;
            }
        }
        Ok(())
    }

    fn read_xattr(file: &File, name: &std::ffi::CStr) -> io::Result<Option<Vec<u8>>> {
        use rustix::fs::{fgetxattr, fgetxattr_query};
        use rustix::io::Errno;

        const MAX_ACL_BYTES: usize = 64 * 1024;
        for _ in 0..4 {
            let len = match fgetxattr_query(file, name) {
                Ok(0) => return Ok(None),
                Ok(len) if len > MAX_ACL_BYTES => {
                    return Err(io::Error::new(
                        io::ErrorKind::PermissionDenied,
                        "private directory POSIX ACL exceeds inspection limit",
                    ));
                }
                Ok(len) => len,
                Err(Errno::NODATA | Errno::OPNOTSUPP | Errno::NOSYS) => return Ok(None),
                Err(error) => return Err(error.into()),
            };
            let mut buf = vec![0u8; len];
            match fgetxattr(file, name, &mut buf) {
                Ok(used) => {
                    buf.truncate(used);
                    return Ok(Some(buf));
                }
                Err(Errno::RANGE) => continue,
                Err(Errno::NODATA | Errno::OPNOTSUPP | Errno::NOSYS) => return Ok(None),
                Err(error) => return Err(error.into()),
            }
        }
        Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "private directory POSIX ACL changed during inspection",
        ))
    }

    fn check_posix_acl_bytes(bytes: &[u8]) -> io::Result<()> {
        const ACL_EA_VERSION: u32 = 2;
        const ACL_USER_OBJ: u16 = 0x01;
        const ACL_USER: u16 = 0x02;
        const ACL_GROUP_OBJ: u16 = 0x04;
        const ACL_GROUP: u16 = 0x08;
        const ACL_MASK: u16 = 0x10;
        const ACL_OTHER: u16 = 0x20;
        const OWNER_RWX: u16 = 0x07;

        let reject = || {
            io::Error::new(
                io::ErrorKind::PermissionDenied,
                "private directory carries a non-owner or restrictive POSIX ACL",
            )
        };
        if bytes.len() < 4 || !(bytes.len() - 4).is_multiple_of(8) {
            return Err(reject());
        }
        let version = u32::from_le_bytes(bytes[0..4].try_into().unwrap());
        if version != ACL_EA_VERSION {
            return Err(reject());
        }
        let mut saw_owner = false;
        for entry in bytes[4..].as_chunks::<8>().0 {
            let tag = u16::from_le_bytes(entry[0..2].try_into().unwrap());
            let perm = u16::from_le_bytes(entry[2..4].try_into().unwrap());
            match tag {
                ACL_USER_OBJ => {
                    saw_owner = true;
                    if perm != OWNER_RWX {
                        return Err(reject());
                    }
                }
                ACL_USER | ACL_GROUP_OBJ | ACL_GROUP | ACL_MASK | ACL_OTHER => {
                    if perm != 0 {
                        return Err(reject());
                    }
                }
                _ => return Err(reject()),
            }
        }
        if !saw_owner {
            return Err(reject());
        }
        Ok(())
    }

    #[test]
    fn posix_acl_parser_accepts_owner_only_and_rejects_other_or_restricted_entries() {
        let encode = |entries: &[(u16, u16, u32)]| -> Vec<u8> {
            let mut out = 2u32.to_le_bytes().to_vec();
            for &(tag, perm, id) in entries {
                out.extend_from_slice(&tag.to_le_bytes());
                out.extend_from_slice(&perm.to_le_bytes());
                out.extend_from_slice(&id.to_le_bytes());
            }
            out
        };
        assert!(
            check_posix_acl_bytes(&encode(&[
                (0x01, 7, u32::MAX),
                (0x04, 0, u32::MAX),
                (0x20, 0, u32::MAX),
            ]))
            .is_ok()
        );
        // Restrictive owner entry (u::-w-) must be rejected.
        assert!(
            check_posix_acl_bytes(&encode(&[
                (0x01, 2, u32::MAX),
                (0x04, 0, u32::MAX),
                (0x20, 0, u32::MAX),
            ]))
            .is_err()
        );
        // Named user entry granting access must be rejected.
        assert!(
            check_posix_acl_bytes(&encode(&[
                (0x01, 7, u32::MAX),
                (0x02, 4, 1001),
                (0x04, 0, u32::MAX),
                (0x10, 4, u32::MAX),
                (0x20, 0, u32::MAX),
            ]))
            .is_err()
        );
    }

    pub fn mount_id(descriptor: impl AsFd) -> io::Result<u64> {
        match statx(&descriptor, "", AtFlags::EMPTY_PATH, StatxFlags::MNT_ID) {
            Ok(info) if info.stx_mask & StatxFlags::MNT_ID.bits() != 0 => {
                return Ok(info.stx_mnt_id);
            }
            Ok(_) | Err(rustix::io::Errno::NOSYS | rustix::io::Errno::INVAL) => {}
            Err(error) => return Err(error.into()),
        }
        // fdinfo supplies a pinned mount ID on kernels whose statx predates
        // STATX_MNT_ID. Fail closed if neither source can prove the identity.
        let info = std::fs::read_to_string(format!(
            "/proc/self/fdinfo/{}",
            descriptor.as_fd().as_raw_fd()
        ))?;
        info.lines()
            .find_map(|line| line.strip_prefix("mnt_id:"))
            .and_then(|id| id.trim().parse().ok())
            .ok_or_else(incomplete_mount_info)
    }

    pub fn physical_path(descriptor: &impl AsRawFd) -> io::Result<PathBuf> {
        std::fs::read_link(format!("/proc/self/fd/{}", descriptor.as_raw_fd()))
    }

    pub fn backing_path(dir: &Dir) -> io::Result<(u64, PathBuf)> {
        let mount = mount_id(dir)?.to_string();
        let current = physical_path(dir)?;
        let mount_info = std::fs::read("/proc/self/mountinfo")?;
        resolve_mount(&mount_info, &mount, &current)
    }

    fn resolve_mount(mount_info: &[u8], mount: &str, current: &Path) -> io::Result<(u64, PathBuf)> {
        for line in mount_info.split(|byte| *byte == b'\n') {
            let mut fields = line.split(|byte| *byte == b' ');
            if fields.next() != Some(mount.as_bytes()) {
                continue;
            }
            // mountinfo exposes the volume-relative mount root, including bind
            // mount aliases that do not appear in lexical path components.
            // st_dev can name an individual Btrfs subvolume. Compare the
            // two paths in the superblock namespace used by mountinfo.
            let (major, minor) = fields
                .nth(1)
                .and_then(|field| std::str::from_utf8(field).ok())
                .and_then(|dev| dev.split_once(':'))
                .and_then(|(major, minor)| Some((major.parse().ok()?, minor.parse().ok()?)))
                .ok_or_else(incomplete_mount_info)?;
            let device = rustix::fs::makedev(major, minor);
            let mount_root = decode(fields.next().ok_or_else(incomplete_mount_info)?)?;
            let mount_point = decode(fields.next().ok_or_else(incomplete_mount_info)?)?;
            let relative = current
                .strip_prefix(mount_point)
                .map_err(|_| incomplete_mount_info())?;
            return Ok((device, PathBuf::from(mount_root).join(relative)));
        }
        Err(incomplete_mount_info())
    }

    #[test]
    fn separate_mounts_can_name_nested_subvolumes_of_one_filesystem() {
        let mounts = b"8 1 0:42 /home /a rw - btrfs x rw\n9 1 0:42 /home/vault/sub /b rw - btrfs x rw\n10 1 0:43 /home /c rw - btrfs y rw";
        let (a, outer) = resolve_mount(mounts, "8", Path::new("/a/vault")).unwrap();
        let (b, inner) = resolve_mount(mounts, "9", Path::new("/b/data")).unwrap();
        let (c, _) = resolve_mount(mounts, "10", Path::new("/c/vault")).unwrap();
        assert_eq!(a, b);
        assert!(inner.starts_with(outer));
        assert_ne!(b, c);
    }

    fn decode(raw: &[u8]) -> io::Result<OsString> {
        let mut out = Vec::with_capacity(raw.len());
        let mut bytes = raw.iter().copied();
        while let Some(byte) = bytes.next() {
            if byte != b'\\' {
                out.push(byte);
                continue;
            }
            let octet =
                std::array::from_fn::<_, 3, _>(|_| bytes.next().and_then(|x| x.checked_sub(b'0')));
            let [Some(a @ 0..=3), Some(b @ 0..=7), Some(c @ 0..=7)] = octet else {
                return Err(incomplete_mount_info());
            };
            out.push(a * 64 + b * 8 + c);
        }
        Ok(OsString::from_vec(out))
    }

    fn incomplete_mount_info() -> io::Error {
        io::Error::new(
            io::ErrorKind::InvalidData,
            "cannot verify the backing mount of a desktop directory",
        )
    }

    pub fn try_read_lease(file: &File) -> io::Result<bool> {
        // Linux fcntl UAPI F_SETSIG from asm-generic/fcntl.h. Desktop Linux
        // targets use this UAPI on x86 and ARM. SIGURG has an ignore default,
        // unlike SIGIO, and is reserved here for the short lease lifetime.
        const F_SETSIG: libc::c_int = 10;
        let fd = file.as_raw_fd();
        // SAFETY: The opened file borrows a live descriptor. These fcntl
        // commands take promoted integer arguments and retain no pointers.
        let result = unsafe {
            if libc::fcntl(fd, F_SETSIG, libc::SIGURG) < 0 {
                return Err(io::Error::last_os_error());
            }
            libc::fcntl(fd, libc::F_SETLEASE, libc::F_RDLCK)
        };
        if result == 0 {
            return Ok(true);
        }
        let error = io::Error::last_os_error();
        match error.raw_os_error() {
            // A writer, remote filesystem or a foreign inode owner is never
            // proof that the captured file is safe to remove.
            Some(
                libc::EAGAIN
                | libc::EACCES
                | libc::EPERM
                | libc::ENOSYS
                | libc::EOPNOTSUPP
                | libc::EINVAL,
            ) => Ok(false),
            _ => Err(error),
        }
    }

    pub fn read_lease_intact(file: &File) -> io::Result<bool> {
        // SAFETY: F_GETLEASE uses the live descriptor and has no third argument.
        let result = unsafe { libc::fcntl(file.as_raw_fd(), libc::F_GETLEASE) };
        if result < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(result == libc::F_RDLCK)
    }
}

#[cfg(target_os = "macos")]
#[allow(unsafe_code)]
mod apple {
    use super::*;
    use std::{
        ffi::{CStr, OsStr},
        os::{fd::AsRawFd, unix::ffi::OsStrExt},
        process::Command,
    };

    pub fn physical_path(file: &impl AsRawFd) -> io::Result<PathBuf> {
        let mut path = [0; libc::PATH_MAX as usize];
        // SAFETY: F_GETPATH writes a terminated path of at most PATH_MAX
        // bytes into the supplied stack buffer, using a live file descriptor.
        if unsafe { libc::fcntl(file.as_raw_fd(), libc::F_GETPATH, path.as_mut_ptr()) } < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: On success F_GETPATH wrote a NUL-terminated path.
        let path = unsafe { CStr::from_ptr(path.as_ptr()) };
        Ok(PathBuf::from(OsStr::from_bytes(path.to_bytes())))
    }

    pub fn verify_private_acl(dir: &Dir, permit_denials: bool) -> io::Result<()> {
        // Darwin's extended ACL can grant access even with 0700 mode.
        const ACL_TYPE_EXTENDED: libc::c_int = 0x100;
        const ACL_FIRST_ENTRY: libc::c_int = 0;
        const ACL_NEXT_ENTRY: libc::c_int = -1;
        const ACL_EXTENDED_DENY: libc::c_int = 2;

        // SAFETY: These declarations match the Darwin ACL API and its C ABI.
        unsafe extern "C" {
            fn acl_get_fd_np(fd: libc::c_int, kind: libc::c_int) -> *mut libc::c_void;
            fn acl_get_entry(
                acl: *mut libc::c_void,
                entry_id: libc::c_int,
                entry: *mut *mut libc::c_void,
            ) -> libc::c_int;
            fn acl_get_tag_type(entry: *mut libc::c_void, tag: *mut libc::c_int) -> libc::c_int;
            fn acl_free(acl: *mut libc::c_void) -> libc::c_int;
        }

        struct Acl(*mut libc::c_void);
        impl Drop for Acl {
            fn drop(&mut self) {
                // SAFETY: Owns a non-null allocation returned by acl_get_fd_np.
                unsafe {
                    acl_free(self.0);
                }
            }
        }

        // SAFETY: The descriptor remains live. ACL API results are owned by
        // this function and released exactly once with acl_free.
        unsafe {
            let acl = acl_get_fd_np(dir.as_raw_fd(), ACL_TYPE_EXTENDED);
            if acl.is_null() {
                let err = io::Error::last_os_error();
                return if err.raw_os_error() == Some(libc::ENOENT) {
                    Ok(())
                } else {
                    Err(err)
                };
            }
            let acl = Acl(acl);
            let mut index = ACL_FIRST_ENTRY;
            let mut entry = std::ptr::null_mut();
            while acl_get_entry(acl.0, index, &mut entry) == 0 {
                let mut tag = 0;
                if permit_denials && acl_get_tag_type(entry, &mut tag) != 0 {
                    return Err(io::Error::last_os_error());
                }
                if permit_denials && tag == ACL_EXTENDED_DENY {
                    index = ACL_NEXT_ENTRY;
                    continue;
                }
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "the desktop data path has an unsafe macOS extended ACL",
                ));
            }
            let err = io::Error::last_os_error();
            if err.raw_os_error() == Some(libc::EINVAL) {
                Ok(())
            } else {
                Err(err)
            }
        }
    }

    pub fn exclude_backup(dir: &Dir, selected: &Path) -> io::Result<()> {
        let file = dir.open_with(".", OpenOptions::new().read(true).maybe_dir(true))?;
        let actual = physical_path(&file)?;
        if &actual != selected || std::fs::canonicalize(selected)? != actual {
            return Err(invalid(
                "desktop data directory changed before backup exclusion",
            ));
        }
        let tool = "/usr/bin/tmutil";
        let add = Command::new(tool)
            .arg("addexclusion")
            .arg(selected)
            .env("LC_ALL", "C")
            .output()?;
        let read = Command::new(tool)
            .arg("isexcluded")
            .arg(selected)
            .env("LC_ALL", "C")
            .output()?;
        if !add.status.success()
            || !read.status.success()
            || !read.stdout.starts_with(b"[Excluded]")
            || physical_path(&file)? != actual
        {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "Time Machine exclusion could not be applied and verified",
            ));
        }
        Ok(())
    }
}
