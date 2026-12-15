use std::{
    fs,
    io::{ErrorKind, Write},
    path::PathBuf,
    sync::Arc,
    time::Duration,
};

use cap_fs_ext::{DirExt, FollowSymlinks, OpenOptionsFollowExt};
use cap_std::fs::{Dir, DirBuilder, OpenOptions};
#[cfg(unix)]
use cap_std::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use notarium_canonical::codec;
use notarium_core::{
    error::{PortError, ValidationReason},
    ids::ArtifactId,
    ports::Cancellation,
};

use super::{invalid, storage_io};
use crate::{import::check_cancelled, worker::BlockingIo};

pub(super) const SCRATCH_GRACE: Duration = Duration::from_secs(3600);
const SCRATCH_LOCK: &str = ".owner";
const SCRATCH_MARKER: &[u8] = b"notarium-archive-scratch-v1\n";

struct FileLock(fs::File);

impl Drop for FileLock {
    fn drop(&mut self) {
        // Release the lock explicitly before closing the descriptor so a
        // concurrent fork/exec in another thread cannot pin the flock open
        // until the child completes exec.
        let _ = self.0.unlock();
    }
}

pub(crate) struct ScratchDirectory {
    pub(super) attempt: ArtifactId,
    dir: Option<Dir>,
    path: PathBuf,
    lock: Option<FileLock>,
    remove_on_drop: bool,
}

impl ScratchDirectory {
    fn attempt_name(id: &ArtifactId) -> Result<String, PortError> {
        let suffix = id
            .as_str()
            .strip_prefix(ArtifactId::PREFIX)
            .ok_or_else(|| invalid(ValidationReason::InvalidId))?;
        Ok(format!("attempt_{suffix}"))
    }

    // The attempt directory exists before journal admission. It outlives
    // every queued or in-flight hard link, even when its waiter is dropped.
    pub(super) fn attempt_exists(work: &Dir, id: &ArtifactId) -> Result<bool, PortError> {
        match work.symlink_metadata(Self::attempt_name(id)?) {
            Ok(_) => Ok(true),
            Err(err) if err.kind() == ErrorKind::NotFound => Ok(false),
            Err(err) => Err(storage_io(err)),
        }
    }

    pub(crate) fn create_in(work: &Dir, path: &std::path::Path) -> Result<Self, PortError> {
        let attempt = ArtifactId::from_bytes(codec::csprng_16()?);
        let name = Self::attempt_name(&attempt)?;
        work.create_dir_with(&name, &archive_dir_builder())
            .map_err(storage_io)?;
        let dir = work.open_dir_nofollow(&name).map_err(storage_io)?;
        let lock = scratch_lock(&dir, true).map_err(storage_io)?;
        lock.try_lock()
            .map_err(|_| invalid(ValidationReason::InvalidState))?;
        // A newly created lock is empty until the owner holds it. Recovery
        // may take a marked, unlocked file immediately after process exit.
        let mut scratch = Self {
            attempt,
            dir: Some(dir),
            path: path.join(name),
            lock: Some(FileLock(lock)),
            remove_on_drop: true,
        };
        // Persist ownership before a payload can survive a power loss.
        let marker = &mut scratch
            .lock
            .as_mut()
            .expect("new scratch holds owner lock")
            .0;
        marker.write_all(SCRATCH_MARKER).map_err(storage_io)?;
        marker.sync_all().map_err(storage_io)?;
        sync_dir(scratch.dir()?).map_err(storage_io)?;
        sync_dir(work).map_err(storage_io)?;
        Ok(scratch)
    }

    pub(super) fn dir(&self) -> Result<&Dir, PortError> {
        self.dir
            .as_ref()
            .ok_or_else(|| invalid(ValidationReason::InvalidState))
    }

    pub(super) fn set_remove_on_drop(&mut self, value: bool) {
        self.remove_on_drop = value;
    }

    /// Keep the owner lock even if a caller stops waiting for a file operation.
    pub(crate) async fn run<T: Send + 'static>(
        self: &Arc<Self>,
        io: BlockingIo<'_>,
        work: impl FnOnce(&Self, &Cancellation) -> Result<T, PortError> + Send + 'static,
    ) -> Result<T, PortError> {
        let scratch = self.clone();
        io.run(move |cancel| work(&scratch, cancel)).await
    }

    pub(crate) fn reap(
        work: &Dir,
        cancellation: &Cancellation,
        grace: Duration,
    ) -> Result<(), PortError> {
        let mut removed = 0;
        for entry in work.entries().map_err(storage_io)? {
            check_cancelled(cancellation)?;
            let entry = entry.map_err(storage_io)?;
            let name = entry.file_name();
            if !name
                .to_str()
                .and_then(|name| name.strip_prefix("attempt_"))
                .is_some_and(|suffix| {
                    suffix.len() == 32 && suffix.bytes().all(|byte| byte.is_ascii_hexdigit())
                })
            {
                continue;
            }
            let Ok(dir) = work.open_dir_nofollow(&name) else {
                continue;
            };
            let age = dir
                .dir_metadata()
                .and_then(|meta| meta.modified())
                .ok()
                .and_then(|time| time.into_std().elapsed().ok());
            // Only an abandoned owner can be claimed. Marked, unlocked scratch
            // directories are reclaimed immediately; unfinished (empty/absent)
            // markers wait for the grace period so a concurrent creator is safe.
            match scratch_lock(&dir, false) {
                Ok(lock) => {
                    let metadata = lock.metadata().map_err(storage_io)?;
                    let mut marker = [0; SCRATCH_MARKER.len()];
                    let marked = metadata.is_file()
                        && metadata.len() == marker.len() as u64
                        && std::io::Read::read_exact(&mut &lock, &mut marker).is_ok()
                        && marker == SCRATCH_MARKER;
                    let unfinished = !grace.is_zero()
                        && age.is_some_and(|age| age >= grace)
                        && metadata.is_file()
                        && metadata.len() == 0;
                    if (!marked && !unfinished) || lock.try_lock().is_err() {
                        continue;
                    }
                    let lock = FileLock(lock);
                    // A creator that died before writing the marker cannot
                    // have admitted any payload. Leave other files alone.
                    if unfinished
                        && !dir
                            .entries()
                            .map_err(storage_io)?
                            .all(|entry| entry.is_ok_and(|entry| entry.file_name() == SCRATCH_LOCK))
                    {
                        continue;
                    }
                    match Self::remove_locked(dir, lock) {
                        Ok(()) => removed += 1,
                        Err(err) if err.kind() == ErrorKind::NotFound => {}
                        Err(err) => return Err(storage_io(err)),
                    }
                }
                Err(err)
                    if err.kind() == ErrorKind::NotFound
                        && age.is_some_and(|age| age >= SCRATCH_GRACE) =>
                {
                    let _ = dir.remove_open_dir();
                }
                _ => {}
            }
            if removed >= 16 {
                break;
            }
        }
        Ok(())
    }

    pub(crate) fn file(&self, name: &'static str) -> PathBuf {
        self.path.join(name)
    }

    pub(crate) fn open_new(&self, name: &'static str) -> Result<fs::File, PortError> {
        self.open_new_with(name, false)
    }

    pub(crate) fn open_new_rw(&self, name: &'static str) -> Result<fs::File, PortError> {
        self.open_new_with(name, true)
    }

    pub(crate) fn open_new_named(&self, name: &str) -> Result<fs::File, PortError> {
        self.open_new_with(name, false)
    }

    pub(crate) fn open_named(&self, name: &str) -> Result<fs::File, PortError> {
        open_file(self.dir()?, name)
    }

    pub(crate) fn remove_named(&self, name: &str) -> Result<(), PortError> {
        match self.dir()?.remove_file(name) {
            Ok(()) => Ok(()),
            Err(err) if err.kind() == ErrorKind::NotFound => Ok(()),
            Err(err) => Err(storage_io(err)),
        }
    }

    fn open_new_with(&self, name: &str, read: bool) -> Result<fs::File, PortError> {
        let mut options = OpenOptions::new();
        options
            .read(read)
            .write(true)
            .create_new(true)
            .follow(FollowSymlinks::No);
        #[cfg(unix)]
        options.mode(0o600);
        self.dir()?
            .open_with(name, &options)
            .map(|file| file.into_std())
            .map_err(storage_io)
    }

    pub(crate) fn open(&self, name: &'static str) -> Result<fs::File, PortError> {
        open_file(self.dir()?, name)
    }

    /// Open, validate, and flush a writable scratch file before sealing or
    /// linking. Windows requires `GENERIC_WRITE` for `FlushFileBuffers`
    /// (`sync_all`).
    pub(super) fn sync_file(&self, name: &'static str) -> Result<fs::File, PortError> {
        let file = open_file_with(self.dir()?, name, cfg!(not(unix)))?;
        file.sync_all().map_err(storage_io)?;
        Ok(file)
    }

    pub(super) fn remove(mut self) {
        self.remove_mut();
    }

    fn remove_mut(&mut self) {
        let (Some(dir), Some(lock)) = (self.dir.take(), self.lock.take()) else {
            return;
        };
        let _ = Self::remove_locked(dir, lock);
    }

    // Scratch files are flat. Keep the locked marker until the last unlink
    // so an interrupted cleanup is still recognizable to the next reaper.
    fn remove_locked(dir: Dir, lock: FileLock) -> std::io::Result<()> {
        for entry in dir.entries()? {
            let name = entry?.file_name();
            if name != SCRATCH_LOCK {
                clear_readonly_for_unlink(&dir, &name);
                dir.remove_file(name)?;
                #[cfg(test)]
                if tests::INTERRUPT_SCRATCH_CLEANUP.replace(false) {
                    return Err(ErrorKind::Interrupted.into());
                }
            }
        }
        // Make every payload unlink durable before discarding ownership.
        sync_dir(&dir)?;
        dir.remove_file(SCRATCH_LOCK)?;
        // Windows keeps an unlinked file in delete-pending state until its
        // last handle closes, so release `.owner` before removing the empty
        // directory. On Unix, keep the advisory lock held across `remove_open_dir`.
        #[cfg(not(unix))]
        drop(lock);
        let removed = dir.remove_open_dir();
        #[cfg(unix)]
        drop(lock);
        removed
    }
}

impl Drop for ScratchDirectory {
    fn drop(&mut self) {
        if self.remove_on_drop {
            self.remove_mut();
        }
    }
}

#[cfg(unix)]
pub(super) fn clear_readonly_for_unlink(_dir: &Dir, _name: impl AsRef<std::path::Path>) {}

#[cfg(not(unix))]
pub(super) fn clear_readonly_for_unlink(dir: &Dir, name: impl AsRef<std::path::Path>) {
    if let Ok(meta) = dir.symlink_metadata(name.as_ref()) {
        let mut perms = meta.permissions();
        if perms.readonly() {
            perms.set_readonly(false);
            let _ = dir.set_permissions(name.as_ref(), perms);
        }
    }
}

fn scratch_lock(dir: &Dir, create: bool) -> std::io::Result<fs::File> {
    let mut options = OpenOptions::new();
    options
        .read(true)
        .write(true)
        .create_new(create)
        .follow(FollowSymlinks::No);
    #[cfg(unix)]
    options.mode(0o600);
    dir.open_with(SCRATCH_LOCK, &options)
        .map(|file| file.into_std())
}

pub(super) fn archive_dir_builder() -> DirBuilder {
    let builder = DirBuilder::new();
    #[cfg(unix)]
    let builder = {
        let mut builder = builder;
        builder.mode(0o700);
        builder
    };
    builder
}

#[cfg(unix)]
pub(super) fn sync_dir(dir: &Dir) -> std::io::Result<()> {
    dir.open(".")?.sync_all()
}

#[cfg(not(unix))]
pub(super) fn sync_dir(_dir: &Dir) -> std::io::Result<()> {
    Ok(())
}

#[cfg(unix)]
pub(crate) fn sync_dir_path(path: &std::path::Path) -> std::io::Result<()> {
    fs::File::open(path)?.sync_all()
}

#[cfg(not(unix))]
pub(crate) fn sync_dir_path(_path: &std::path::Path) -> std::io::Result<()> {
    Ok(())
}

pub(crate) fn sync_file_path(path: &std::path::Path) -> std::io::Result<()> {
    let mut options = fs::OpenOptions::new();
    options.read(true);
    #[cfg(not(unix))]
    options.write(true);
    options.open(path)?.sync_all()
}

pub(crate) fn child_dir(parent: &Dir, name: &str, private: bool) -> Result<Dir, PortError> {
    let builder = if private {
        archive_dir_builder()
    } else {
        DirBuilder::new()
    };
    match parent.create_dir_with(name, &builder) {
        Ok(()) => {
            sync_dir(parent).map_err(storage_io)?;
        }
        Err(error) if error.kind() == ErrorKind::AlreadyExists => {}
        Err(error) => return Err(storage_io(error)),
    }
    let dir = parent.open_dir_nofollow(name).map_err(storage_io)?;
    #[cfg(unix)]
    if private && dir.dir_metadata().map_err(storage_io)?.permissions().mode() & 0o077 != 0 {
        return Err(invalid(ValidationReason::InvalidAuthority));
    }
    Ok(dir)
}

fn open_file_with(parent: &Dir, name: &str, write: bool) -> Result<fs::File, PortError> {
    let mut options = OpenOptions::new();
    options.read(true).follow(FollowSymlinks::No);
    if write {
        options.write(true);
    }
    if !parent.symlink_metadata(name).map_err(storage_io)?.is_file() {
        return Err(invalid(ValidationReason::InvalidAuthority));
    }
    let file = parent.open_with(name, &options).map_err(storage_io)?;
    let metadata = file.metadata().map_err(storage_io)?;
    if !metadata.is_file() {
        return Err(invalid(ValidationReason::InvalidAuthority));
    }
    #[cfg(unix)]
    if metadata.permissions().mode() & 0o077 != 0 {
        return Err(invalid(ValidationReason::InvalidAuthority));
    }
    Ok(file.into_std())
}

pub(super) fn open_file(parent: &Dir, name: &str) -> Result<fs::File, PortError> {
    open_file_with(parent, name, false)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::artifacts::ArchiveStorage;
    use cap_std::ambient_authority;
    use notarium_core::{epoch::DataRoot, ids::InstallationId};
    use tokio::sync::Semaphore;

    thread_local! {
        pub(super) static INTERRUPT_SCRATCH_CLEANUP: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    }

    #[test]
    fn interrupted_scratch_cleanup_is_retryable_and_preserves_unmarked_neighbors() {
        let root = std::env::temp_dir().join(codec::new_prefixed_hex_id("scratch_test_").unwrap());
        fs::create_dir(&root).unwrap();
        let work = Dir::open_ambient_dir(&root, ambient_authority()).unwrap();
        let cancel = Cancellation::default();
        let reap = |grace| ScratchDirectory::reap(&work, &cancel, grace);
        let age = |path: &std::path::Path| {
            #[cfg(windows)]
            let file = {
                use std::os::windows::fs::OpenOptionsExt;
                const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
                const FILE_WRITE_ATTRIBUTES: u32 = 0x0100;
                fs::OpenOptions::new()
                    .access_mode(FILE_WRITE_ATTRIBUTES)
                    .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
                    .open(path)
                    .unwrap()
            };
            #[cfg(not(windows))]
            let file = fs::File::open(path).unwrap();
            file.set_modified(std::time::UNIX_EPOCH).unwrap();
        };
        let foreign = root.join("attempt_00000000000000000000000000000000");
        fs::create_dir(&foreign).unwrap();
        fs::write(foreign.join("plan.sqlite"), b"foreign").unwrap();
        age(&foreign);

        let scratch = ScratchDirectory::create_in(&work, &root).unwrap();
        let path = scratch.path.clone();
        let published = root.join("published");
        fs::write(&published, b"sealed").unwrap();
        fs::hard_link(&published, scratch.file("plan.sqlite")).unwrap();
        fs::write(scratch.file("pinned.sqlite"), b"copy").unwrap();
        fs::write(scratch.file("source.zip"), b"input").unwrap();
        let check_remaining = |count: usize| {
            assert_eq!(fs::read(path.join(SCRATCH_LOCK)).unwrap(), SCRATCH_MARKER);
            assert_eq!(fs::read_dir(&path).unwrap().count(), count + 1);
        };

        // Interrupt both normal disposal and recovery after one real unlink.
        INTERRUPT_SCRATCH_CLEANUP.set(true);
        drop(scratch);
        check_remaining(2);
        INTERRUPT_SCRATCH_CLEANUP.set(true);
        assert!(reap(Duration::ZERO).is_err());
        check_remaining(1);
        INTERRUPT_SCRATCH_CLEANUP.set(true);
        assert!(reap(Duration::ZERO).is_err());
        check_remaining(0);
        age(&path);
        reap(SCRATCH_GRACE).unwrap();
        assert!(!path.exists());
        assert_eq!(fs::read(&published).unwrap(), b"sealed");
        assert_eq!(fs::read(foreign.join("plan.sqlite")).unwrap(), b"foreign");

        fs::write(foreign.join(SCRATCH_LOCK), b"").unwrap();
        age(&foreign);
        reap(SCRATCH_GRACE).unwrap();
        assert_eq!(fs::read(foreign.join("plan.sqlite")).unwrap(), b"foreign");
        assert!(foreign.join(SCRATCH_LOCK).exists());
        work.remove_open_dir_all().unwrap();
    }

    #[test]
    fn scratch_cleanup_yields_to_timers_and_leaves_cancelled_attempts_to_the_reaper() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .max_blocking_threads(1)
            .build()
            .unwrap();
        let root = DataRoot::new(
            std::env::temp_dir().join(codec::new_prefixed_hex_id("scratch_test_").unwrap()),
        );
        fs::create_dir(root.root()).unwrap();
        let storage = ArchiveStorage::local(&root, InstallationId::from_bytes([1; 16])).unwrap();
        let cancel = Cancellation::default();
        let pool = Arc::new(Semaphore::new(1));
        let io = BlockingIo::Pool(&pool, &cancel);
        let reap = || ScratchDirectory::reap(&storage.local.work, &cancel, Duration::ZERO).unwrap();
        runtime.block_on(async {
            let (release, stalled) = std::sync::mpsc::channel();
            let (ready, path) = tokio::sync::oneshot::channel();
            let attempt = storage.with_scratch(io, |scratch| async move {
                scratch
                    .run(io, |dir, _| dir.open_new("plan.sqlite"))
                    .await?;
                let path = scratch.file("plan.sqlite");
                Ok(tokio::task::spawn_blocking(move || {
                    ready.send(path).unwrap();
                    stalled.recv_timeout(Duration::from_secs(5)).unwrap();
                }))
            });
            let (finished, path) = tokio::join!(biased; attempt, async {
                let path = path.await.unwrap();
                tokio::time::sleep(Duration::from_millis(5)).await;
                assert_eq!(pool.available_permits(), 0);
                reap();
                assert!(path.exists());
                release.send(()).unwrap();
                path
            });
            finished.unwrap().await.unwrap();
            assert!(!path.exists());
        });
        // A dropped request may release the last handle outside any runtime.
        let abandoned = storage.scratch().unwrap();
        let path = abandoned.path.clone();
        drop(abandoned);
        assert!(path.exists());
        reap();
        assert!(!path.exists());
        drop(storage);
        fs::remove_dir_all(root.root()).unwrap();
    }
}
