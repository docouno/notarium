//! confined participant artifacts and crash-recovery ownership.
use super::failure;
use crate::store::fence::FileFence;
use cap_fs_ext::{FollowSymlinks, MetadataExt, OpenOptionsFollowExt, OpenOptionsSyncExt};
use cap_std::{
    ambient_authority,
    fs::{Dir, DirBuilder, OpenOptions},
};
use notarium_core::{
    epoch::DataRoot,
    error::PortError,
    ids::{ArtifactId, BackupId},
    ports::{BackupSpool, TemporaryBackupSpool},
};
use serde::{Deserialize, Serialize};
use std::{
    fs::{File, TryLockError},
    io::{Read, Write},
    path::PathBuf,
};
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
    _marker: File,
    publication: Publication,
}

// Each successful exclusive create or link grants one more name to abort.
#[derive(Clone, Copy, Eq, Ord, PartialEq, PartialOrd)]
enum Publication {
    Partial,
    Data,
    Staged,
    Ready,
}

struct TemporaryArtifact {
    root: Dir,
    owned: OwnedArtifact,
}

impl Drop for TemporaryArtifact {
    fn drop(&mut self) {
        let _ = remove_owned_files(&self.root, &self.owned.id, self.owned.publication);
    }
}
fn sync(root: &Dir) -> Result<(), PortError> {
    root.open(".")
        .and_then(|f| f.sync_all())
        .map_err(|_| failure())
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
fn open_regular(root: &Dir, name: &str, lockable: bool) -> Result<cap_std::fs::File, PortError> {
    let mut options = OpenOptions::new();
    options
        .read(true)
        .write(lockable)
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
fn read_json<T: serde::de::DeserializeOwned>(root: &Dir, name: &str) -> Result<T, PortError> {
    let file = open_regular(root, name, false)?.into_std();
    serde_json::from_slice(&read_marker(&file)?).map_err(|_| failure())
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

fn remove_owned_files(
    root: &Dir,
    id: &ArtifactId,
    publication: Publication,
) -> Result<(), PortError> {
    if publication == Publication::Ready {
        remove(root, &name(id, ".ready"))?;
    }
    if publication >= Publication::Staged {
        remove(root, &name(id, ".ready.tmp"))?;
    }
    if publication >= Publication::Data {
        remove(root, &name(id, ".data"))?;
    }
    for suffix in [
        ".partial",
        ".partial-journal",
        ".partial-wal",
        ".partial-shm",
        ".pending",
    ] {
        remove(root, &name(id, suffix))?;
    }
    sync(root)
}

fn recover_publication(root: &Dir, id: &ArtifactId) -> Result<(), PortError> {
    let ready = name(id, ".ready");
    let staged = name(id, ".ready.tmp");
    let published = match root.symlink_metadata(&ready) {
        Ok(meta) if meta.is_file() => meta,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return remove_owned_files(root, id, Publication::Staged);
        }
        _ => return Err(failure()),
    };
    let receipt: BackupSpool = read_json(root, &ready)?;
    if receipt.artifact != *id {
        return Err(failure());
    }
    // A crash after linking a complete receipt may leave both names.
    // Preserve the receipt and only unlink an alias of the same file.
    match root.symlink_metadata(&staged) {
        Ok(meta) if (meta.dev(), meta.ino()) == (published.dev(), published.ino()) => {
            remove(root, &staged)?;
        }
        Ok(_) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(_) => return Err(failure()),
    }
    remove(root, &name(id, ".pending"))
}

impl Artifacts {
    pub(crate) fn open(
        data: &DataRoot,
        check: impl Fn() -> Result<(), PortError>,
    ) -> Result<Self, PortError> {
        check()?;
        let data_dir =
            Dir::open_ambient_dir(data.root(), ambient_authority()).map_err(|_| failure())?;
        let mut builder = DirBuilder::new();
        #[cfg(unix)]
        {
            use cap_std::fs::DirBuilderExt;
            builder.mode(0o700);
        }
        let mut dir = data_dir;
        for part in ["staging", "artifacts", "control"] {
            match dir.create_dir_with(part, &builder) {
                Ok(()) => sync(&dir)?,
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => (),
                Err(_) => return Err(failure()),
            };
            dir = dir.open_dir(part).map_err(|_| failure())?;
            #[cfg(unix)]
            {
                use cap_std::fs::PermissionsExt;
                if dir
                    .dir_metadata()
                    .map_err(|_| failure())?
                    .permissions()
                    .mode()
                    & 0o022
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
            let marker = match open_regular(&self.root, file, true) {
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
            recover_publication(&self.root, &id)?;
        }
        sync(&self.root)
    }
    pub(crate) fn begin(
        &mut self,
        artifact: &ArtifactId,
        backup: &BackupId,
    ) -> Result<PathBuf, PortError> {
        // The owner lock serializes this namespace across cooperating processes.
        // A collision must never grant ownership of an existing completed artifact.
        for suffix in [
            ".pending",
            ".partial",
            ".partial-journal",
            ".partial-wal",
            ".partial-shm",
            ".data",
            ".ready.tmp",
            ".ready",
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
            _marker: marker,
            publication: Publication::Partial,
        });
        partial.sync_all().map_err(|_| failure())?;
        sync(&self.root)?;
        Ok(self.path.join(name(artifact, ".partial")))
    }
    pub(crate) fn complete(&mut self, receipt: &BackupSpool) -> Result<(), PortError> {
        let owned = self.owned.as_mut().ok_or_else(failure)?;
        if receipt.artifact != owned.id || owned.publication != Publication::Partial {
            return Err(failure());
        }
        let bytes = serde_json::to_vec(receipt).map_err(|_| failure())?;
        if bytes.len() > MAX_MARKER {
            return Err(failure());
        }
        let partial = name(&owned.id, ".partial");
        self.root
            .hard_link(&partial, &self.root, name(&owned.id, ".data"))
            .map_err(|_| failure())?;
        owned.publication = Publication::Data;
        remove(&self.root, &partial)?;
        sync(&self.root)?;

        // The public receipt name only ever exposes fully synced bytes.
        let staged = name(&owned.id, ".ready.tmp");
        let mut file = create_file(&self.root, &staged)?;
        owned.publication = Publication::Staged;
        file.write_all(&bytes)
            .and_then(|()| file.sync_all())
            .map_err(|_| failure())?;
        self.root
            .hard_link(&staged, &self.root, name(&owned.id, ".ready"))
            .map_err(|_| failure())?;
        owned.publication = Publication::Ready;
        remove(&self.root, &staged)?;
        sync(&self.root)?;
        remove(&self.root, &name(&owned.id, ".pending"))?;
        sync(&self.root)
    }
    pub(crate) fn abort(&mut self) -> Result<(), PortError> {
        if let Some(owned) = self.owned.take() {
            remove_owned_files(&self.root, &owned.id, owned.publication)?;
        }
        Ok(())
    }
    pub(crate) fn retain(&mut self) {
        self.owned = None;
    }

    pub(crate) fn temporary(
        &mut self,
        receipt: BackupSpool,
    ) -> Result<TemporaryBackupSpool, PortError> {
        let root = self.root.try_clone().map_err(|_| failure())?;
        let owned = self.owned.take().ok_or_else(failure)?;
        let path = self.path.join(name(&owned.id, ".partial"));
        Ok(TemporaryBackupSpool::new(
            receipt,
            path,
            TemporaryArtifact { root, owned },
        ))
    }
}
/// Only participant-owned immutable artifacts are resolved; callers never supply
/// a filesystem path. Complete-file integrity is checked without a RAM copy.
pub(crate) fn open_completed(
    data: &DataRoot,
    id: &ArtifactId,
    check: impl Fn() -> Result<(), PortError>,
) -> Result<(BackupSpool, std::fs::File), PortError> {
    check()?;
    ArtifactId::parse_v1(id.as_str())?;
    let dir = Dir::open_ambient_dir(data.staging().join("control"), ambient_authority())
        .map_err(|_| failure())?;
    let receipt: BackupSpool = read_json(&dir, &name(id, ".ready"))?;
    if &receipt.artifact != id {
        return Err(failure());
    }
    let mut file = open_regular(&dir, &name(id, ".data"), false)?.into_std();
    if !file.metadata().map_err(|_| failure())?.is_file() {
        return Err(failure());
    }
    let mut digest = blake3::Hasher::new();
    let mut bytes = 0u64;
    let mut chunk = [0; 65536];
    loop {
        check()?;
        let n = file.read(&mut chunk).map_err(|_| failure())?;
        if n == 0 {
            break;
        }
        bytes = bytes.checked_add(n as u64).ok_or_else(failure)?;
        if bytes > receipt.bytes {
            return Err(failure());
        }
        digest.update(&chunk[..n]);
    }
    if bytes != receipt.bytes || digest.finalize().as_bytes() != receipt.digest.as_bytes() {
        return Err(failure());
    }
    use std::io::Seek;
    file.rewind().map_err(|_| failure())?;
    check()?;
    Ok((receipt, file))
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
                fs::write(path.with_extension("data"), b"foreign data").unwrap();
                fs::write(path.with_extension("ready"), b"foreign receipt").unwrap();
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
                assert_eq!(
                    fs::read(path.with_extension("data")).unwrap(),
                    b"foreign data"
                );
                assert_eq!(
                    fs::read(path.with_extension("ready")).unwrap(),
                    b"foreign receipt"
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
