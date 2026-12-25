//! confined participant artifacts and crash-recovery ownership.
use super::failure;
use crate::store::fence::FileFence;
use cap_fs_ext::{DirExt, FollowSymlinks, MetadataExt, OpenOptionsFollowExt, OpenOptionsSyncExt};
use cap_std::{
    ambient_authority,
    fs::{Dir, DirBuilder, OpenOptions},
};
use notarium_core::{
    epoch::DataRoot,
    error::PortError,
    ids::{ArtifactId, BackupId},
    ports::{BackupSpool, PortFuture, TemporaryBackupOwner, TemporaryBackupSpool},
};
use serde::{Deserialize, Serialize};
use std::{
    collections::VecDeque,
    fs::{File, TryLockError},
    io::{Read, Write},
    path::PathBuf,
    sync::{Arc, Condvar, Mutex},
};
use tokio::sync::oneshot;

struct CloseWorkerPool {
    queue: Mutex<VecDeque<Box<dyn FnOnce() + Send>>>,
    ready: Condvar,
}

impl CloseWorkerPool {
    fn global() -> Result<Arc<Self>, PortError> {
        static POOL: Mutex<Option<Arc<CloseWorkerPool>>> = Mutex::new(None);
        let mut guard = POOL.lock().unwrap_or_else(|err| err.into_inner());
        if let Some(pool) = guard.as_ref() {
            return Ok(Arc::clone(pool));
        }
        let pool = Arc::new(Self {
            queue: Mutex::new(VecDeque::new()),
            ready: Condvar::new(),
        });
        let worker_pool = Arc::clone(&pool);
        std::thread::Builder::new()
            .name("notarium-control-spool-close".into())
            .spawn(move || {
                loop {
                    let task = {
                        let mut queue = worker_pool.queue.lock().unwrap_or_else(|e| e.into_inner());
                        while queue.is_empty() {
                            queue = worker_pool
                                .ready
                                .wait(queue)
                                .unwrap_or_else(|e| e.into_inner());
                        }
                        queue.pop_front().expect("non-empty spool close queue")
                    };
                    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(task));
                }
            })
            .map_err(|_| failure())?;
        *guard = Some(Arc::clone(&pool));
        Ok(pool)
    }

    fn execute(&self, task: Box<dyn FnOnce() + Send>) {
        let mut queue = self.queue.lock().unwrap_or_else(|e| e.into_inner());
        queue.push_back(task);
        self.ready.notify_one();
    }
}
const MAX_MARKER: usize = 2 * 1024 * 1024;
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Pending {
    format: String,
    artifact: ArtifactId,
    backup: BackupId,
}
/// Owner lock is held through recovery and the complete live worker. A second
/// process cannot mistake a currently running backup for an abandoned task.
pub(crate) struct Artifacts {
    root: Dir,
    path: PathBuf,
    _owner: FileFence,
    owned: Option<OwnedArtifact>,
}

struct OwnedArtifact {
    id: ArtifactId,
    marker: File,
}

struct TemporaryArtifact {
    pool: Arc<CloseWorkerPool>,
    files: Option<(Dir, OwnedArtifact)>,
}

impl TemporaryArtifact {
    fn queue_cleanup(&mut self, reply: Option<oneshot::Sender<Result<(), PortError>>>) {
        let Some((root, owned)) = self.files.take() else {
            return;
        };
        // Keep the marker locked even while waiting behind another spool's sync.
        self.pool.execute(Box::new(move || {
            let result = remove_owned_files(&root, &owned.id);
            drop(owned.marker);
            if let Some(reply) = reply {
                let _ = reply.send(result);
            }
        }));
    }
}

impl TemporaryBackupOwner for TemporaryArtifact {
    fn close(mut self: Box<Self>) -> PortFuture<'static, ()> {
        let (reply, done) = oneshot::channel();
        self.queue_cleanup(Some(reply));
        Box::pin(async move { done.await.map_err(|_| failure())? })
    }
}

impl Drop for TemporaryArtifact {
    fn drop(&mut self) {
        self.queue_cleanup(None);
    }
}
#[cfg(unix)]
fn sync(root: &Dir) -> Result<(), PortError> {
    root.open(".")
        .and_then(|f| f.sync_all())
        .map_err(|_| failure())
}

#[cfg(not(unix))]
fn sync(_root: &Dir) -> Result<(), PortError> {
    Ok(())
}
fn create_file(root: &Dir, name: &str) -> Result<cap_std::fs::File, PortError> {
    let mut options = OpenOptions::new();
    options.write(true).read(true).create_new(true);
    #[cfg(unix)]
    {
        use cap_std::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    root.open_with(name, &options).map_err(|_| failure())
}
fn open_regular(root: &Dir, name: &str) -> Result<cap_std::fs::File, PortError> {
    let mut options = OpenOptions::new();
    options
        .read(true)
        .write(true)
        .nonblock(true)
        .follow(FollowSymlinks::No);
    let file = root.open_with(name, &options).map_err(|_| failure())?;
    if !file.metadata().map_err(|_| failure())?.is_file() {
        return Err(failure());
    }
    Ok(file)
}
fn lock_marker(
    root: &Dir,
    name: &str,
    marker: cap_std::fs::File,
) -> Result<Option<File>, PortError> {
    let opened = marker.metadata().map_err(|_| failure())?;
    let lock = marker.into_std();
    match lock.try_lock() {
        Ok(()) => {}
        Err(TryLockError::WouldBlock) => return Ok(None),
        Err(TryLockError::Error(_)) => return Err(failure()),
    }
    // The last reader can unlink its marker between open and try_lock.
    // Only the locked inode can authorize recovery of this name.
    match root.symlink_metadata(name) {
        Ok(current) if (current.dev(), current.ino()) != (opened.dev(), opened.ino()) => Ok(None),
        Ok(current) if current.is_file() && current.nlink() == 1 => Ok(Some(lock)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        _ => Err(failure()),
    }
}
fn read_marker(file: &File) -> Result<Vec<u8>, PortError> {
    let meta = file.metadata().map_err(|_| failure())?;
    if !meta.is_file() || meta.len() > MAX_MARKER as u64 {
        return Err(failure());
    }
    let mut bytes = Vec::with_capacity(meta.len() as usize);
    file.take((MAX_MARKER + 1) as u64)
        .read_to_end(&mut bytes)
        .map_err(|_| failure())?;
    if bytes.len() > MAX_MARKER || bytes.len() as u64 != meta.len() {
        return Err(failure());
    }
    Ok(bytes)
}
fn name(id: &ArtifactId, suffix: &str) -> String {
    format!("{}{suffix}", id.as_str())
}
fn remove(root: &Dir, name: &str) -> Result<(), PortError> {
    match root.remove_file(name) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(_) => Err(failure()),
    }
}

fn remove_owned_files(root: &Dir, id: &ArtifactId) -> Result<(), PortError> {
    for suffix in [
        ".partial",
        ".partial-journal",
        ".partial-wal",
        ".partial-shm",
    ] {
        remove(root, &name(id, suffix))?;
    }
    sync(root)?;
    remove(root, &name(id, ".pending"))?;
    sync(root)
}

impl Artifacts {
    pub(crate) fn open(
        data: &DataRoot,
        check: impl Fn() -> Result<(), PortError>,
    ) -> Result<Self, PortError> {
        check()?;
        let data_dir =
            Dir::open_ambient_dir(data.root(), ambient_authority()).map_err(|_| failure())?;
        let builder = DirBuilder::new();
        #[cfg(unix)]
        let builder = {
            use cap_std::fs::DirBuilderExt;
            let mut builder = builder;
            builder.mode(0o700);
            builder
        };
        let mut dir = data_dir;
        for part in ["staging", "artifacts", "control"] {
            match dir.create_dir_with(part, &builder) {
                Ok(()) => sync(&dir)?,
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => (),
                Err(_) => return Err(failure()),
            };
            dir = dir.open_dir_nofollow(part).map_err(|_| failure())?;
            #[cfg(unix)]
            {
                use cap_std::fs::PermissionsExt;
                let forbidden = if part == "control" { 0o077 } else { 0o022 };
                if dir
                    .dir_metadata()
                    .map_err(|_| failure())?
                    .permissions()
                    .mode()
                    & forbidden
                    != 0
                {
                    return Err(failure());
                }
            }
        }
        let path = data.staging().join("control");
        let owner = FileFence::acquire(&path.join("owner.lock"), true, &check)?;
        let value = Self {
            root: dir,
            path,
            _owner: owner,
            owned: None,
        };
        value.recover(&check)?;
        Ok(value)
    }
    fn recover(&self, check: &impl Fn() -> Result<(), PortError>) -> Result<(), PortError> {
        for entry in self.root.entries().map_err(|_| failure())? {
            check()?;
            let entry = entry.map_err(|_| failure())?;
            let file = entry.file_name();
            let Some(file) = file.to_str() else { continue };
            let Some(raw) = file.strip_suffix(".pending") else {
                continue;
            };
            let Ok(id) = ArtifactId::parse_v1(raw) else {
                continue;
            };
            let marker = match open_regular(&self.root, file) {
                Ok(marker) => marker,
                Err(_) if !self.root.try_exists(file).map_err(|_| failure())? => continue,
                Err(error) => return Err(error),
            };
            let Some(lock) = lock_marker(&self.root, file, marker)? else {
                continue;
            };
            let marker: Pending = match serde_json::from_slice(&read_marker(&lock)?) {
                Ok(marker) => marker,
                // begin syncs the complete JSON before creating any payload.
                // An interrupted write grants no ownership of sibling files.
                Err(error) if error.is_eof() => {
                    remove(&self.root, file)?;
                    continue;
                }
                Err(_) => return Err(failure()),
            };
            if marker.format != "notarium-control-pending-v1" || marker.artifact != id {
                return Err(failure());
            }
            remove_owned_files(&self.root, &id)?;
        }
        sync(&self.root)
    }
    pub(crate) fn begin(
        &mut self,
        artifact: &ArtifactId,
        backup: &BackupId,
    ) -> Result<PathBuf, PortError> {
        // The owner lock serializes this namespace across cooperating processes.
        // A collision must never grant ownership of an existing temporary file.
        for suffix in [
            ".pending",
            ".partial",
            ".partial-journal",
            ".partial-wal",
            ".partial-shm",
        ] {
            match self.root.symlink_metadata(name(artifact, suffix)) {
                Ok(_) => return Err(failure()),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => (),
                Err(_) => return Err(failure()),
            }
        }
        let bytes = serde_json::to_vec(&Pending {
            format: "notarium-control-pending-v1".into(),
            artifact: artifact.clone(),
            backup: backup.clone(),
        })
        .map_err(|_| failure())?;
        let pending = name(artifact, ".pending");
        let marker = create_file(&self.root, &pending)?;
        let mut marker = lock_marker(&self.root, &pending, marker)?.ok_or_else(failure)?;
        let partial = marker
            .write_all(&bytes)
            .and_then(|()| marker.sync_all())
            .map_err(|_| failure())
            .and_then(|()| sync(&self.root))
            .and_then(|()| create_file(&self.root, &name(artifact, ".partial")));
        // A failed exclusive create must never let abort or the next recovery
        // delete a colliding payload.
        let partial = match partial {
            Ok(file) => file,
            Err(error) => {
                remove(&self.root, &pending)?;
                sync(&self.root)?;
                return Err(error);
            }
        };
        self.owned = Some(OwnedArtifact {
            id: artifact.clone(),
            marker,
        });
        partial.sync_all().map_err(|_| failure())?;
        sync(&self.root)?;
        Ok(self.path.join(name(artifact, ".partial")))
    }
    pub(crate) fn open_partial(&self, artifact: &ArtifactId) -> Result<File, PortError> {
        let file = open_regular(&self.root, &name(artifact, ".partial"))?;
        #[cfg(unix)]
        {
            use cap_std::fs::PermissionsExt;
            if file.metadata().map_err(|_| failure())?.permissions().mode() & 0o077 != 0 {
                return Err(failure());
            }
        }
        Ok(file.into_std())
    }

    pub(crate) fn abort(&mut self) -> Result<(), PortError> {
        if let Some(owned) = self.owned.take() {
            remove_owned_files(&self.root, &owned.id)?;
            drop(owned.marker);
        }
        Ok(())
    }

    pub(crate) fn temporary(
        &mut self,
        receipt: BackupSpool,
    ) -> Result<TemporaryBackupSpool, PortError> {
        // Fail on the participant worker while abort still owns the files.
        let pool = CloseWorkerPool::global()?;
        let root = self.root.try_clone().map_err(|_| failure())?;
        let owned = self.owned.take().ok_or_else(failure)?;
        let path = self.path.join(name(&owned.id, ".partial"));
        Ok(TemporaryBackupSpool::new(
            receipt,
            path,
            TemporaryArtifact {
                pool,
                files: Some((root, owned)),
            },
        ))
    }
}

#[cfg(test)]
pub(super) fn stall_spool_cleanup() -> impl Future<Output = ()> {
    use std::time::Duration;

    let pool = CloseWorkerPool::global().unwrap();
    let (release, wait) = std::sync::mpsc::channel();
    pool.execute(Box::new(move || {
        let _ = wait.recv_timeout(Duration::from_secs(10));
    }));
    async move {
        // The single FIFO worker reaches this fence after all queued removals.
        let (finished, done) = oneshot::channel();
        pool.execute(Box::new(move || {
            let _ = finished.send(());
        }));
        release.send(()).unwrap();
        tokio::time::timeout(Duration::from_secs(5), done)
            .await
            .unwrap()
            .unwrap();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backup::tests::{context, fixture, idle};
    use notarium_core::ports::{BackupParticipantPort, ServicePurpose};
    use std::fs;

    #[tokio::test]
    async fn interrupted_markers_never_authorize_payload_cleanup() {
        let _guard = crate::TEST_RESOURCE_LOCK.lock().await;
        for pg in [false, true] {
            let (fixture, participant, data) = fixture(pg, "backup_marker").await;
            let owner = Artifacts::open(&data, || Ok(())).unwrap();
            let first = name(&ArtifactId::from_bytes([1; 16]), ".pending");
            let second = name(&ArtifactId::from_bytes([2; 16]), ".pending");
            let empty = owner.path.join(&first);
            let truncated = owner.path.join(second);
            let stale = create_file(&owner.root, &first).unwrap();
            // Replace the entry after open, while recovery still holds the old descriptor.
            fs::remove_file(&empty).unwrap();
            let live = File::create_new(&empty).unwrap();
            live.try_lock().unwrap();
            assert!(lock_marker(&owner.root, &first, stale).unwrap().is_none());
            fs::write(
                &truncated,
                br#"{"format":"notarium-control-pending-v1","artifact":"art"#,
            )
            .unwrap();
            for path in [&empty, &truncated] {
                fs::write(path.with_extension("partial"), b"foreign payload").unwrap();
            }
            drop(owner);

            let prepare = || {
                participant.prepare(
                    context(ServicePurpose::Backup),
                    BackupId::from_bytes([3; 16]),
                    participant.default_budget(),
                )
            };
            prepare().await.unwrap().abort().await.unwrap();
            idle(&participant).await;
            assert!(empty.exists());
            assert!(!truncated.exists());
            drop(live);
            prepare().await.unwrap().abort().await.unwrap();
            idle(&participant).await;
            assert!(!empty.exists());
            for path in [&empty, &truncated] {
                assert_eq!(
                    fs::read(path.with_extension("partial")).unwrap(),
                    b"foreign payload"
                );
            }
            // A complete, invalid marker remains a hard failure.
            fs::write(&truncated, b"{}").unwrap();
            assert!(Artifacts::open(&data, || Ok(())).is_err());
            assert_eq!(fs::read(truncated).unwrap(), b"{}");
            drop(participant);
            fixture.close().await;
            if pg {
                fs::remove_dir_all(data.root()).unwrap();
            }
        }
    }
}
