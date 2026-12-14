use std::{io::ErrorKind, path::PathBuf, sync::Arc};

use bytes::Bytes;
use cap_std::{ambient_authority, fs::Dir};
use notarium_canonical::DirectoryIdentity;
use notarium_core::{
    epoch::DataRoot,
    error::{PortError, ValidationReason},
};
use tokio::{
    io::{AsyncReadExt, AsyncSeekExt},
    sync::Semaphore,
};

use super::{
    invalid,
    scratch::{ScratchDirectory, child_dir, clear_readonly_for_unlink, sync_dir},
    storage_io,
};
use crate::{
    import::check_cancelled,
    worker::{BlockingIo, StopOnDrop},
};

pub(super) struct LocalArchiveStorage {
    pub(super) root_identity: DirectoryIdentity,
    pub(super) work: Dir,
    pub(super) work_path: PathBuf,
    pub(super) objects: Dir,
    pub(super) cleanup: Arc<Semaphore>,
}

pub(super) fn open_local(root: &DataRoot) -> Result<LocalArchiveStorage, PortError> {
    let root_dir = Dir::open_ambient_dir(root.root(), ambient_authority()).map_err(storage_io)?;
    let root_identity = DirectoryIdentity::for_path(root.root())?;
    let staging = child_dir(&root_dir, "staging", false)?;
    let archives = child_dir(&staging, "archives", true)?;
    let work = child_dir(&archives, "work", true)?;
    let objects = child_dir(&archives, "objects", true)?;
    Ok(LocalArchiveStorage {
        root_identity,
        cleanup: Arc::new(Semaphore::new(1)),
        work,
        objects,
        work_path: root.root().join("staging/archives/work"),
    })
}

pub(super) async fn publish_local(
    local: &Arc<LocalArchiveStorage>,
    scratch: Arc<ScratchDirectory>,
    name: &'static str,
    key: String,
    io: BlockingIo<'_>,
) -> Result<(), PortError> {
    // A request deadline or privacy monitor can drop the future while
    // this operation is queued or syncing the file. The closure keeps
    // the scratch lock and capacity until it actually stops.
    let stop = io.cancellation().child();
    let _stop_on_drop = StopOnDrop(stop.clone());
    let local = Arc::clone(local);
    io.run(move |_| {
        check_cancelled(&stop)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let file = scratch.open(name)?;
            let mut permissions = file.metadata().map_err(storage_io)?.permissions();
            permissions.set_mode(0o400);
            file.set_permissions(permissions).map_err(storage_io)?;
            file.sync_all().map_err(storage_io)?;
        }
        #[cfg(not(unix))]
        drop(scratch.sync_file(name)?);
        check_cancelled(&stop)?;
        scratch
            .dir()?
            .hard_link(name, &local.objects, &key)
            .map_err(storage_io)?;
        #[cfg(not(unix))]
        {
            // On NTFS, `FILE_ATTRIBUTE_READONLY` is shared across hard links,
            // so unlink the scratch entry before marking the published object
            // read-only so scratch cleanup never strips its immutability bit.
            scratch.dir()?.remove_file(name).map_err(storage_io)?;
            let mut permissions = local
                .objects
                .symlink_metadata(&key)
                .map_err(storage_io)?
                .permissions();
            permissions.set_readonly(true);
            local
                .objects
                .set_permissions(&key, permissions)
                .map_err(storage_io)?;
        }
        sync_dir(&local.objects).map_err(storage_io)
    })
    .await
}

pub(super) fn retire_local(local: &LocalArchiveStorage, key: &str) -> Result<(), PortError> {
    clear_readonly_for_unlink(&local.objects, key);
    match local.objects.remove_file(key) {
        Ok(()) => {}
        Err(err) if err.kind() == ErrorKind::NotFound => {}
        Err(err) => return Err(storage_io(err)),
    }
    sync_dir(&local.objects).map_err(storage_io)
}

pub(super) async fn read_local_range(
    file: Option<&mut tokio::fs::File>,
    total_bytes: u64,
    offset: u64,
    len: usize,
) -> Result<Bytes, PortError> {
    let file = file.ok_or_else(|| invalid(ValidationReason::InvalidAuthority))?;
    if file.metadata().await.map_err(storage_io)?.len() != total_bytes {
        return Err(invalid(ValidationReason::InvalidDigest));
    }
    file.seek(std::io::SeekFrom::Start(offset))
        .await
        .map_err(storage_io)?;
    let mut bytes = vec![0; len];
    file.read_exact(&mut bytes).await.map_err(storage_io)?;
    Ok(Bytes::from(bytes))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::artifacts::{ArchiveStorage, MAX_OBJECT_BYTES, SEGMENT_BYTES, namespace_key};
    use notarium_canonical::{
        codec,
        peers::{archive_import::ArchiveObjectKind, archive_uploads::AbandonedArchiveUpload},
    };
    use notarium_core::{
        DomainError,
        ids::{ArtifactId, HistoryIncarnation, InstallationId, SpaceId},
        model::HistoryScope,
        ports::Cancellation,
    };
    use std::{
        fs,
        io::{Seek, Write},
        time::Duration,
    };

    #[tokio::test]
    async fn cleanup_retries_after_cancelled_publication_leaves_scratch() {
        let root = DataRoot::new(
            std::env::temp_dir().join(codec::new_prefixed_hex_id("publish_race_").unwrap()),
        );
        fs::create_dir(root.root()).unwrap();
        let storage = ArchiveStorage::local(&root, InstallationId::from_bytes([1; 16])).unwrap();
        let cancel = Cancellation::default();
        let pool = Arc::new(Semaphore::new(1));
        let io = BlockingIo::Pool(&pool, &cancel);
        let scratch = storage.scratch().unwrap();
        scratch
            .open_new("zip")
            .unwrap()
            .write_all(b"payload")
            .unwrap();
        let layout = storage
            .measure_upload(scratch.clone(), "zip", 7, io)
            .await
            .unwrap();
        let upload = AbandonedArchiveUpload {
            scope: HistoryScope {
                space_id: SpaceId::from_bytes([2; 16]),
                incarnation: HistoryIncarnation::from_bytes([3; 16]),
            },
            id: layout.id.clone(),
            kind: ArchiveObjectKind::Export,
            bytes: 7,
            namespace: storage.namespace,
        };
        // The job was cancelled in SQL before the worker learned of it.
        assert!(!storage.retire_abandoned(&upload, &cancel).await.unwrap());
        let sealed = storage
            .seal(&upload.scope, upload.kind.clone(), layout, io, None)
            .await
            .unwrap();
        let key = crate::artifacts::base_key(&sealed);
        assert!(storage.local.objects.exists(&key));
        drop(scratch);
        storage.reap_scratch(&cancel).await.unwrap();
        assert!(storage.retire_abandoned(&upload, &cancel).await.unwrap());
        assert!(!storage.local.objects.exists(&key));
        drop(storage);
        fs::remove_dir_all(root.root()).unwrap();
    }

    #[test]
    fn local_publication_and_cleanup_leave_timers_runnable_and_retain_admission() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .max_blocking_threads(1)
            .build()
            .unwrap();
        let root = DataRoot::new(
            std::env::temp_dir().join(codec::new_prefixed_hex_id("publish_test_").unwrap()),
        );
        fs::create_dir(root.root()).unwrap();
        let storage = ArchiveStorage::local(&root, InstallationId::from_bytes([1; 16])).unwrap();
        let objects = &storage.local.objects;
        let staged = || {
            let scratch = storage.scratch().unwrap();
            scratch
                .open_new("zip")
                .unwrap()
                .write_all(b"payload")
                .unwrap();
            scratch
        };
        runtime.block_on(async {
            let cancel = Cancellation::default();
            let pool = Arc::new(Semaphore::new(1));
            let io = BlockingIo::Pool(&pool, &cancel);
            let layout = storage
                .measure_upload(staged(), "zip", 7, io)
                .await
                .unwrap();
            let scope = HistoryScope {
                space_id: SpaceId::from_bytes([2; 16]),
                incarnation: HistoryIncarnation::from_bytes([3; 16]),
            };
            // Hold the only blocking thread until the same task that drives
            // publication gets to poll a timer, as it does for lease renewals.
            let (release, wait) = std::sync::mpsc::channel();
            let blocked = tokio::task::spawn_blocking(move || {
                wait.recv_timeout(Duration::from_secs(5)).unwrap()
            });
            let uploads = Arc::new(Semaphore::new(2));
            {
                let permit = Arc::new(uploads.clone().try_acquire_owned().unwrap());
                let io = BlockingIo::Upload(&permit, &cancel);
                tokio::select! {
                    biased;
                    result = storage.seal(&scope, ArchiveObjectKind::Source, layout, io, None) =>
                        panic!("seal bypassed the blocking pool: {result:?}"),
                    () = std::future::ready(()) => {}
                }
            }
            let scratch = staged();
            let path = scratch.file("zip");
            {
                let permit = Arc::new(uploads.clone().try_acquire_owned().unwrap());
                let io = BlockingIo::Upload(&permit, &cancel);
                tokio::select! {
                    biased;
                    result = publish_local(&storage.local, scratch, "zip", "cancelled".into(), io) =>
                        panic!("publication bypassed the blocking pool: {result:?}"),
                    () = std::future::ready(()) => {}
                }
            }
            // A dropped request cannot free its upload slot or scratch early.
            assert_eq!(uploads.available_permits(), 0);
            assert!(path.exists());
            ScratchDirectory::reap(&storage.local.work, &cancel, Duration::ZERO).unwrap();
            assert_eq!(storage.local.work.entries().unwrap().count(), 2);
            let upload = AbandonedArchiveUpload {
                scope,
                id: ArtifactId::from_bytes([4; 16]),
                kind: ArchiveObjectKind::Source,
                bytes: 1,
                namespace: storage.namespace,
            };
            let key = namespace_key(
                &storage.installation,
                &upload.scope,
                &upload.id,
                &upload.kind,
            );
            objects.write(&key, b"abandoned").unwrap();
            let (published, cleaned, ()) = tokio::join!(biased;
                publish_local(&storage.local, staged(), "zip", "published".into(), io),
                storage.retire_abandoned(&upload, &cancel),
                async {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                    assert_eq!(pool.available_permits(), 0);
                    assert_eq!(storage.local.cleanup.available_permits(), 0);
                    assert!(!objects.exists("published"));
                    release.send(()).unwrap();
                }
            );
            blocked.await.unwrap();
            published.unwrap();
            cleaned.unwrap();
            assert_eq!(uploads.available_permits(), 2);
            ScratchDirectory::reap(&storage.local.work, &cancel, Duration::ZERO).unwrap();
            assert!(!path.exists());
            assert!(!objects.exists("cancelled"));
            assert_eq!(objects.read("published").unwrap(), b"payload");
            assert!(!objects.exists(&key));
        });
        drop(storage);
        fs::remove_dir_all(root.root()).unwrap();
    }

    #[tokio::test]
    async fn local_plan_replay_copies_only_into_private_scratch_and_observes_cancellation() {
        let root = DataRoot::new(
            std::env::temp_dir().join(codec::new_prefixed_hex_id("plan_test_").unwrap()),
        );
        fs::create_dir(root.root()).unwrap();
        let dir = Dir::open_ambient_dir(root.root(), ambient_authority()).unwrap();
        let storage = ArchiveStorage::local(&root, InstallationId::from_bytes([1; 16])).unwrap();
        let scratch = storage.scratch().unwrap();
        let data = vec![3; 512 * 1024 + 1];
        scratch.open_new("plan").unwrap().write_all(&data).unwrap();
        let active = Cancellation::default();
        let pool = Arc::new(Semaphore::new(1));
        let io = BlockingIo::Pool(&pool, &active);
        let layout = storage
            .measure_upload(scratch.clone(), "plan", MAX_OBJECT_BYTES, io)
            .await
            .unwrap();
        let scope = HistoryScope {
            space_id: SpaceId::from_bytes([2; 16]),
            incarnation: HistoryIncarnation::from_bytes([3; 16]),
        };
        let object = storage
            .seal(&scope, ArchiveObjectKind::ImportPlan, layout, io, None)
            .await
            .unwrap();
        let stopped = Cancellation::default();
        stopped.cancel();
        assert!(matches!(
            storage
                .materialize(
                    &object,
                    &scratch,
                    "cancelled",
                    BlockingIo::Pool(&pool, &stopped)
                )
                .await,
            Err(PortError::Cancelled(_))
        ));
        assert!(!scratch.file("cancelled").exists());

        storage
            .materialize(&object, &scratch, "copy", io)
            .await
            .unwrap();
        assert_eq!(fs::read(scratch.file("copy")).unwrap(), data);
        fs::write(scratch.file("copy"), b"modified").unwrap();
        storage
            .materialize(&object, &scratch, "retry", io)
            .await
            .unwrap();
        assert_eq!(fs::read(scratch.file("retry")).unwrap(), data);
        drop(scratch);
        drop(storage);
        dir.remove_open_dir_all().unwrap();
    }

    #[tokio::test]
    async fn local_export_validates_only_the_requested_segment() {
        let root = DataRoot::new(
            std::env::temp_dir().join(codec::new_prefixed_hex_id("range_test_").unwrap()),
        );
        fs::create_dir(root.root()).unwrap();
        let dir = Dir::open_ambient_dir(root.root(), ambient_authority()).unwrap();
        let storage = ArchiveStorage::local(&root, InstallationId::from_bytes([1; 16])).unwrap();
        let scratch = storage.scratch().unwrap();
        let mut writer = scratch.open_new("zip").unwrap();
        writer.write_all(&vec![1; SEGMENT_BYTES]).unwrap();
        writer.write_all(&[2; 16]).unwrap();
        writer.sync_all().unwrap();
        let cancel = Cancellation::default();
        let pool = Arc::new(Semaphore::new(1));
        let io = BlockingIo::Pool(&pool, &cancel);
        let layout = storage
            .measure_upload(scratch.clone(), "zip", MAX_OBJECT_BYTES, io)
            .await
            .unwrap();
        let scope = HistoryScope {
            space_id: SpaceId::from_bytes([2; 16]),
            incarnation: HistoryIncarnation::from_bytes([3; 16]),
        };
        let object = storage
            .seal(&scope, ArchiveObjectKind::Export, layout, io, None)
            .await
            .unwrap();
        assert_eq!(object.segments.len(), 2);
        let mut incomplete = object.clone();
        incomplete.segments.clear();
        assert!(storage.open_download(&incomplete, &cancel).await.is_err());
        // The fixture keeps a pre-seal writer solely to simulate disk corruption.
        writer
            .seek(std::io::SeekFrom::Start(SEGMENT_BYTES as u64))
            .unwrap();
        writer.write_all(&[0xff]).unwrap();
        writer.sync_all().unwrap();
        drop(writer);
        {
            let pointer = &object;
            let mut reader = storage.open_download(pointer, &cancel).await.unwrap();
            let first = storage
                .download_chunk(pointer, &mut reader, 1, 1, &cancel)
                .await
                .unwrap();
            assert_eq!(first.as_ref(), &[1]);
            let result = storage
                .download_chunk(pointer, &mut reader, SEGMENT_BYTES as u64 + 2, 1, &cancel)
                .await;
            assert!(
                matches!(result, Err(PortError::Domain(DomainError::ValidationFailed { diagnostic }))
                if diagnostic.reason == ValidationReason::InvalidDigest)
            );
        }
        drop(scratch);
        drop(storage);
        dir.remove_open_dir_all().unwrap();
    }
}
