use std::{
    fs,
    io::{ErrorKind, Read, Seek, Write},
    path::PathBuf,
    sync::Arc,
    time::Duration,
};

use bytes::Bytes;
use cap_fs_ext::{DirExt, FollowSymlinks, MetadataExt, OpenOptionsFollowExt};
#[cfg(unix)]
use cap_std::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use cap_std::{
    ambient_authority,
    fs::{Dir, DirBuilder, OpenOptions},
};
use http::Method;
use notarium_canonical::{
    CanonicalStore,
    blobs::s3::{
        S3BlobStore, S3ObjectVersionEntry, S3RawRequest, S3RawResponse, namespace_fingerprint,
    },
    codec,
    config::{S3BucketMode, S3Config},
    peers::{
        archive_import::{ArchiveObject, ArchiveObjectKind, ArchiveSegment},
        archive_uploads::AbandonedArchiveUpload,
    },
};
use notarium_core::{
    DomainError,
    epoch::DataRoot,
    error::{PortError, ValidationReason},
    ids::{ArtifactId, ContentDigest, InstallationId},
    model::HistoryScope,
    ports::Cancellation,
};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncSeekExt},
    sync::Semaphore,
};

use crate::{
    import::check_cancelled,
    worker::{BlockingIo, StopOnDrop},
};

const SEGMENT_BYTES: usize = 4 * 1024 * 1024;
const MAX_SEGMENTS: usize = 16_384;
const MAX_OBJECT_BYTES: u64 = (MAX_SEGMENTS * SEGMENT_BYTES) as u64;
const RETIRED_SEGMENT: &[u8] = b"notarium-archive-segment-retired-v1\n";
const SCRATCH_GRACE: Duration = Duration::from_secs(3600);
const SCRATCH_LOCK: &str = ".owner";
const SCRATCH_MARKER: &[u8] = b"notarium-archive-scratch-v1\n";
static LOCAL_DOWNLOAD_OPENS: Semaphore = Semaphore::const_new(16);

/// Private operational artifacts bound to an installation. Cloud staging and
/// results live in a separately configured S3 namespace, with local work files
/// used only as a disposable seekable cache.
#[derive(Clone)]
pub struct ArchiveStorage {
    installation: InstallationId,
    pub(crate) namespace: ContentDigest,
    local: Arc<LocalArchiveStorage>,
    remote: Option<Arc<S3BlobStore>>,
}

struct LocalArchiveStorage {
    root_identity: (u64, u64),
    work: Dir,
    work_path: PathBuf,
    objects: Dir,
    cleanup: Arc<Semaphore>,
}

pub(crate) struct ScratchDirectory {
    dir: Dir,
    path: PathBuf,
    lock: fs::File,
    remove_on_drop: bool,
}

pub(crate) struct DownloadSource {
    local: Option<tokio::fs::File>,
    segment: Option<(usize, Bytes)>,
}

pub(crate) struct UploadLayout {
    pub(crate) id: ArtifactId,
    pub(crate) bytes: u64,
    scratch: Arc<ScratchDirectory>,
    name: &'static str,
    file: fs::File,
}

impl ScratchDirectory {
    pub(crate) fn create_in(work: &Dir, path: &std::path::Path) -> Result<Self, PortError> {
        let name = codec::new_prefixed_hex_id("attempt_")?;
        work.create_dir_with(&name, &archive_dir_builder())
            .map_err(storage_io)?;
        let dir = work.open_dir_nofollow(&name).map_err(storage_io)?;
        let lock = scratch_lock(&dir, true).map_err(storage_io)?;
        lock.try_lock()
            .map_err(|_| invalid(ValidationReason::InvalidState))?;
        // A newly created lock is empty until the owner holds it. Recovery
        // may take a marked, unlocked file immediately after process exit.
        let mut scratch = Self {
            dir,
            path: path.join(name),
            lock,
            remove_on_drop: true,
        };
        scratch.lock.write_all(SCRATCH_MARKER).map_err(storage_io)?;
        Ok(scratch)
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
            if !grace.is_zero() && !age.is_some_and(|age| age >= grace) {
                continue;
            }
            // Only an abandoned owner can be claimed. An absent lock can
            // arise before the creator has admitted the first payload file.
            match scratch_lock(&dir, false) {
                Ok(lock) => {
                    let metadata = lock.metadata().map_err(storage_io)?;
                    let mut marker = [0; SCRATCH_MARKER.len()];
                    let marked = metadata.is_file()
                        && metadata.len() == marker.len() as u64
                        && std::io::Read::read_exact(&mut &lock, &mut marker).is_ok()
                        && marker == SCRATCH_MARKER;
                    let unfinished = !grace.is_zero() && metadata.is_file() && metadata.len() == 0;
                    if (!marked && !unfinished) || lock.try_lock().is_err() {
                        continue;
                    }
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
                    match Self::remove_locked(dir, &lock) {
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
        let mut options = OpenOptions::new();
        options
            .write(true)
            .create_new(true)
            .follow(FollowSymlinks::No);
        #[cfg(unix)]
        options.mode(0o600);
        self.dir
            .open_with(name, &options)
            .map(|file| file.into_std())
            .map_err(storage_io)
    }

    pub(crate) fn open(&self, name: &'static str) -> Result<fs::File, PortError> {
        open_file(&self.dir, name)
    }

    fn remove(&self) {
        if let Ok(dir) = self.dir.try_clone() {
            let _ = Self::remove_locked(dir, &self.lock);
        }
    }

    // Scratch files are flat. Keep the locked marker until the last unlink
    // so an interrupted cleanup is still recognizable to the next reaper.
    fn remove_locked(dir: Dir, _owner: &fs::File) -> std::io::Result<()> {
        for entry in dir.entries()? {
            let name = entry?.file_name();
            if name != SCRATCH_LOCK {
                dir.remove_file(name)?;
                #[cfg(test)]
                if tests::INTERRUPT_SCRATCH_CLEANUP.replace(false) {
                    return Err(ErrorKind::Interrupted.into());
                }
            }
        }
        dir.remove_file(SCRATCH_LOCK)?;
        dir.remove_open_dir()
    }
}

impl Drop for ScratchDirectory {
    fn drop(&mut self) {
        if self.remove_on_drop {
            self.remove();
        }
    }
}

impl ArchiveStorage {
    pub fn local(root: &DataRoot, installation: InstallationId) -> Result<Self, PortError> {
        Ok(Self {
            namespace: digest(b"notarium-local-archive-storage-v1"),
            installation,
            local: Arc::new(open_local(root)?),
            remote: None,
        })
    }

    pub async fn cloud(
        root: &DataRoot,
        installation: InstallationId,
        config: S3Config,
    ) -> Result<Self, PortError> {
        let namespace = namespace_fingerprint(&config)?;
        let remote = S3BlobStore::open(config, None).await?;
        if remote.application_prefix().is_empty() {
            return Err(invalid(ValidationReason::InvalidPathComponent));
        }
        Ok(Self {
            namespace,
            installation,
            local: Arc::new(open_local(root)?),
            remote: Some(Arc::new(remote)),
        })
    }

    pub(crate) fn is_cloud(&self) -> bool {
        self.remote.is_some()
    }

    pub(crate) fn matches_store(&self, store: &CanonicalStore) -> bool {
        store.installation_id() == &self.installation
            && store.accepts_archive_namespace(self.local.root_identity, self.remote.as_deref())
    }

    pub(crate) fn plan_limit() -> u64 {
        12 * 1024 * 1024 * 1024
    }

    pub(crate) fn scratch(&self) -> Result<Arc<ScratchDirectory>, PortError> {
        let mut scratch = ScratchDirectory::create_in(&self.local.work, &self.local.work_path)?;
        scratch.remove_on_drop = false;
        Ok(Arc::new(scratch))
    }

    /// Only blocking code may remove a directory. Cancellation between calls
    /// leaves it to the reaper once the last in-flight operation releases it.
    pub(crate) async fn with_scratch<T, F: Future<Output = Result<T, PortError>>>(
        &self,
        io: BlockingIo<'_>,
        work: impl FnOnce(Arc<ScratchDirectory>) -> F,
    ) -> Result<T, PortError> {
        let storage = self.clone();
        let scratch = io.run(move |_| storage.scratch()).await?;
        let result = work(scratch.clone()).await;
        // A cleanup failure has the same recovery path as a stopped worker.
        let _ = io
            .run(move |_| {
                if let Some(scratch) = Arc::into_inner(scratch) {
                    scratch.remove();
                }
                Ok(())
            })
            .await;
        result
    }

    fn cleanup<'a>(&'a self, cancellation: &'a Cancellation) -> BlockingIo<'a> {
        BlockingIo::Pool(&self.local.cleanup, cancellation)
    }

    pub(crate) async fn reap_scratch(&self, cancellation: &Cancellation) -> Result<(), PortError> {
        let local = self.local.clone();
        self.cleanup(cancellation)
            .run(move |cancel| ScratchDirectory::reap(&local.work, cancel, SCRATCH_GRACE))
            .await
    }

    pub(crate) async fn stage_source<F: std::future::Future<Output = Result<(), PortError>>>(
        &self,
        scope: &HistoryScope,
        input: impl AsyncRead + Unpin,
        max_bytes: u64,
        io: BlockingIo<'_>,
        reserve: impl FnOnce(ArtifactId, u64) -> F,
    ) -> Result<ArchiveObject, PortError> {
        self.with_scratch(io, |scratch| async move {
            Self::write_source(&scratch, input, max_bytes, io).await?;
            let layout = self
                .measure_upload(scratch, "source.zip", max_bytes, io)
                .await?;
            reserve(layout.id.clone(), layout.bytes).await?;
            self.seal(scope, ArchiveObjectKind::Source, layout, io)
                .await
        })
        .await
    }

    async fn write_source(
        scratch: &Arc<ScratchDirectory>,
        mut input: impl AsyncRead + Unpin,
        max_bytes: u64,
        io: BlockingIo<'_>,
    ) -> Result<(), PortError> {
        let cancellation = io.cancellation();
        let mut file = scratch.run(io, |dir, _| dir.open_new("source.zip")).await?;
        let mut size = 0_u64;
        let mut bytes = vec![0; 128 * 1024];
        loop {
            let read = tokio::select! {
                biased;
                () = cancellation.cancelled() => {
                    return Err(codec::cancelled_not_committed("archive_upload_cancelled", "archive upload cancelled"));
                }
                result = input.read(&mut bytes) => result.map_err(storage_io)?,
            };
            if read == 0 {
                break;
            }
            size += read as u64;
            if size > max_bytes {
                return Err(invalid(ValidationReason::BudgetExceeded));
            }
            (file, bytes) = scratch
                .run(io, move |_, _| {
                    file.write_all(&bytes[..read]).map_err(storage_io)?;
                    Ok((file, bytes))
                })
                .await?;
        }
        Ok(())
    }

    pub(crate) async fn seal(
        &self,
        scope: &HistoryScope,
        kind: ArchiveObjectKind,
        layout: UploadLayout,
        io: BlockingIo<'_>,
    ) -> Result<ArchiveObject, PortError> {
        let cancellation = io.cancellation();
        check_cancelled(cancellation)?;
        let mut file = layout.file;
        let mut object = ArchiveObject {
            installation: self.installation.clone(),
            namespace: self.namespace,
            scope: scope.clone(),
            id: layout.id,
            kind,
            digest: ContentDigest::from_bytes([0; 32]),
            bytes: layout.bytes,
            segments: Vec::new(),
        };
        let base = base_key(&object);
        // Move only a handle to the running hash between segment reads.
        let mut hasher = Box::new(blake3::Hasher::new());
        let bytes = layout.bytes;
        let mut remaining = bytes;
        let segmented = self.remote.is_some() || object.kind == ArchiveObjectKind::Export;
        if let Some(remote) = &self.remote {
            await_s3(cancellation, remote.verify_runtime_bucket_mode()).await?;
        }
        while remaining > 0 {
            check_cancelled(cancellation)?;
            let len = remaining.min(SEGMENT_BYTES as u64) as usize;
            let (data, hash);
            (file, hasher, data, hash) = layout
                .scratch
                .run(io, move |_, _| {
                    if remaining == bytes && file.metadata().map_err(storage_io)?.len() != bytes {
                        return Err(invalid(ValidationReason::InvalidDigest));
                    }
                    let mut buffer = vec![0; len];
                    file.read_exact(&mut buffer).map_err(storage_io)?;
                    if remaining == len as u64 && file.read(&mut [0]).map_err(storage_io)? != 0 {
                        return Err(invalid(ValidationReason::InvalidDigest));
                    }
                    hasher.update(&buffer);
                    let hash = segmented.then(|| digest(&buffer));
                    Ok((file, hasher, Bytes::from(buffer), hash))
                })
                .await?;
            if let Some(digest) = hash {
                let version = if let Some(remote) = &self.remote {
                    let key = segment_key(&base, object.segments.len());
                    put_segment(remote, &key, data, digest, cancellation).await?
                } else {
                    None
                };
                object.segments.push(ArchiveSegment {
                    digest,
                    bytes: len as u32,
                    version,
                });
            }
            remaining -= len as u64;
        }
        drop(file);
        object.digest = ContentDigest::from_bytes(*hasher.finalize().as_bytes());
        if self.remote.is_none() {
            self.publish_local(layout.scratch, layout.name, base, io)
                .await?;
        }
        check_cancelled(cancellation)?;
        self.check_object(&object)?;
        Ok(object)
    }

    pub(crate) async fn measure_upload(
        &self,
        scratch: Arc<ScratchDirectory>,
        name: &'static str,
        limit: u64,
        io: BlockingIo<'_>,
    ) -> Result<UploadLayout, PortError> {
        io.run(move |_| {
            let file = scratch.open(name)?;
            let bytes = file.metadata().map_err(storage_io)?.len();
            if bytes == 0 || bytes > limit.min(MAX_OBJECT_BYTES) {
                return Err(invalid(ValidationReason::BudgetExceeded));
            }
            file.sync_all().map_err(storage_io)?;
            Ok(UploadLayout {
                id: ArtifactId::from_bytes(codec::csprng_16()?),
                bytes,
                scratch,
                name,
                file,
            })
        })
        .await
    }

    /// Open the exact immutable generation. Verify the full checksum during
    /// initial admission. Cloud workers materialize the shared object into
    /// their own scratch directory without relying on the producer's disk.
    pub(crate) async fn materialize(
        &self,
        object: &ArchiveObject,
        scratch: &Arc<ScratchDirectory>,
        name: &'static str,
        io: BlockingIo<'_>,
    ) -> Result<fs::File, PortError> {
        let cancellation = io.cancellation();
        check_cancelled(cancellation)?;
        self.check_object(object)?;
        let base = base_key(object);
        let mut hasher = Box::new(blake3::Hasher::new());
        if let Some(remote) = &self.remote {
            await_s3(cancellation, remote.verify_runtime_bucket_mode()).await?;
            let mut output = scratch.run(io, move |dir, _| dir.open_new(name)).await?;
            for (index, segment) in object.segments.iter().enumerate() {
                // A single miss must not fail the job and release its pinned input.
                let data = verified_segment(remote, &base, index, segment, cancellation)
                    .await
                    .map_err(|error| match error {
                        PortError::Domain(DomainError::ResourceNotFound) => remote_error(),
                        other => other,
                    })?;
                (output, hasher) = scratch
                    .run(io, move |_, _| {
                        hasher.update(&data);
                        output.write_all(&data).map_err(storage_io)?;
                        Ok((output, hasher))
                    })
                    .await?;
            }
            drop(output);
            if hasher.finalize().as_bytes() != object.digest.as_bytes() {
                return Err(invalid(ValidationReason::InvalidDigest));
            }
            return scratch.run(io, move |dir, _| dir.open(name)).await;
        }
        let local = self.local.clone();
        let bytes = object.bytes;
        let digest = object.digest;
        let copy = object.kind == ArchiveObjectKind::ImportPlan;
        scratch
            .run(io, move |dir, cancellation| {
                let mut file = open_file(&local.objects, &base)?;
                if file.metadata().map_err(storage_io)?.len() != bytes {
                    return Err(invalid(ValidationReason::InvalidDigest));
                }
                // SQLite needs a private path. Copy the very bytes being hashed,
                // observing cancellation between chunks even on a large replay.
                let mut plan = copy.then(|| dir.open_new(name)).transpose()?;
                let mut bytes = vec![0; 128 * 1024];
                loop {
                    check_cancelled(cancellation)?;
                    let read = file.read(&mut bytes).map_err(storage_io)?;
                    if read == 0 {
                        break;
                    }
                    hasher.update(&bytes[..read]);
                    if let Some(output) = &mut plan {
                        output.write_all(&bytes[..read]).map_err(storage_io)?;
                    }
                }
                if hasher.finalize().as_bytes() != digest.as_bytes() {
                    return Err(invalid(ValidationReason::InvalidDigest));
                }
                if copy {
                    drop(plan);
                    dir.open(name)
                } else {
                    file.rewind().map_err(storage_io)?;
                    Ok(file)
                }
            })
            .await
    }

    pub(crate) async fn open_download(
        &self,
        object: &ArchiveObject,
        cancellation: &Cancellation,
    ) -> Result<DownloadSource, PortError> {
        self.check_object(object)?;
        if self.remote.is_some() {
            return Ok(DownloadSource {
                local: None,
                segment: None,
            });
        }
        let local = self.local.clone();
        let key = base_key(object);
        let slot = LOCAL_DOWNLOAD_OPENS
            .acquire()
            .await
            .expect("download open limit is never closed");
        check_cancelled(cancellation)?;
        let file = tokio::task::spawn_blocking(move || {
            let _slot = slot;
            open_file(&local.objects, &key)
        })
        .await
        .map_err(|err| codec::internal_not_committed("open_archive_download", err.to_string()))??;
        let file = tokio::fs::File::from_std(file);
        if file.metadata().await.map_err(storage_io)?.len() != object.bytes {
            return Err(invalid(ValidationReason::InvalidDigest));
        }
        Ok(DownloadSource {
            local: Some(file),
            segment: None,
        })
    }

    pub(crate) async fn download_chunk(
        &self,
        object: &ArchiveObject,
        source: &mut DownloadSource,
        offset: u64,
        max: usize,
        cancellation: &Cancellation,
    ) -> Result<Bytes, PortError> {
        check_cancelled(cancellation)?;
        if offset > object.bytes || max == 0 {
            return Err(invalid(ValidationReason::InvalidRange));
        }
        let len = (object.bytes - offset).min(max as u64) as usize;
        if len == 0 {
            return Ok(Bytes::new());
        }
        let index = (offset / SEGMENT_BYTES as u64) as usize;
        let start = (offset % SEGMENT_BYTES as u64) as usize;
        if source
            .segment
            .as_ref()
            .is_none_or(|(cached, _)| *cached != index)
        {
            source.segment = None;
            let segment = object
                .segments
                .get(index)
                .ok_or_else(|| invalid(ValidationReason::InvalidDigest))?;
            let data = if let Some(remote) = &self.remote {
                verified_segment(remote, &base_key(object), index, segment, cancellation).await?
            } else {
                let data = read_local_range(
                    source.local.as_mut(),
                    object.bytes,
                    index as u64 * SEGMENT_BYTES as u64,
                    segment.bytes as usize,
                )
                .await?;
                if digest(&data) != segment.digest {
                    return Err(invalid(ValidationReason::InvalidDigest));
                }
                data
            };
            source.segment = Some((index, data));
        }
        let (_, data) = source.segment.as_ref().expect("validated segment");
        Ok(Bytes::copy_from_slice(
            &data[start..start + len.min(data.len() - start)],
        ))
    }

    pub(crate) async fn retire_export(
        &self,
        object: &ArchiveObject,
        cancellation: &Cancellation,
    ) -> Result<(), PortError> {
        self.check_object(object)?;
        if object.kind != ArchiveObjectKind::Export {
            return Err(invalid(ValidationReason::InvalidAuthority));
        }
        check_cancelled(cancellation)?;
        let base = base_key(object);
        let Some(remote) = &self.remote else {
            let storage = self.clone();
            return self
                .cleanup(cancellation)
                .run(move |_| storage.retire_local(&base))
                .await;
        };
        await_s3(cancellation, remote.verify_runtime_bucket_mode()).await?;
        for (index, segment) in object.segments.iter().enumerate() {
            let key = segment_key(&base, index);
            let current = get_segment(remote, &key, None, SEGMENT_BYTES, cancellation).await;
            let marker_present = match current {
                Ok(current) if current.body.as_ref() == RETIRED_SEGMENT => true,
                Ok(current)
                    if digest(&current.body) == segment.digest
                        && current.version_id() == segment.version =>
                {
                    false
                }
                Err(PortError::Domain(DomainError::ResourceNotFound)) => false,
                Ok(_) => return Err(invalid(ValidationReason::InvalidDigest)),
                Err(err) => return Err(err),
            };
            if !marker_present {
                put_retired_segment(remote, &key, cancellation).await?;
            }
            let marker =
                get_segment(remote, &key, None, RETIRED_SEGMENT.len(), cancellation).await?;
            if marker.body.as_ref() != RETIRED_SEGMENT {
                return Err(invalid(ValidationReason::InvalidDigest));
            }
            if let Some(version) = remote.pinned_version(segment.version.as_deref()) {
                if marker.version_id() != segment.version {
                    delete_segment_version(remote, &key, version, &marker, cancellation).await?;
                } else if version == "null" {
                    // A missing header can mean an old fence or a newer
                    // marker hiding the original, unversioned ZIP.
                    retire_if_data(remote, &key, version, Some(segment), &marker, cancellation)
                        .await?;
                }
            }
        }
        Ok(())
    }

    pub(crate) async fn retire_abandoned(
        &self,
        upload: &AbandonedArchiveUpload,
        cancellation: &Cancellation,
    ) -> Result<(), PortError> {
        if upload.namespace != self.namespace {
            return Err(invalid(ValidationReason::InvalidAuthority));
        }
        check_cancelled(cancellation)?;
        let base = namespace_key(&self.installation, &upload.scope, &upload.id, &upload.kind);
        let Some(remote) = &self.remote else {
            let storage = self.clone();
            return self
                .cleanup(cancellation)
                .run(move |cancel| storage.fence_local_upload(&base, cancel))
                .await;
        };
        await_s3(cancellation, remote.verify_runtime_bucket_mode()).await?;
        for index in 0..upload.bytes.div_ceil(SEGMENT_BYTES as u64) as usize {
            retire_unsealed_key(remote, &segment_key(&base, index), cancellation).await?;
        }
        Ok(())
    }

    fn fence_local_upload(&self, key: &str, cancellation: &Cancellation) -> Result<(), PortError> {
        let scratch = ScratchDirectory::create_in(&self.local.work, &self.local.work_path)?;
        let mut file = scratch.open_new("retired")?;
        std::io::Write::write_all(&mut file, RETIRED_SEGMENT).map_err(storage_io)?;
        file.sync_all().map_err(storage_io)?;
        check_cancelled(cancellation)?;
        scratch
            .dir
            .rename("retired", &self.local.objects, key)
            .map_err(storage_io)?;
        self.local
            .objects
            .open(".")
            .and_then(|dir| dir.sync_all())
            .map_err(storage_io)
    }

    fn retire_local(&self, key: &str) -> Result<(), PortError> {
        match self.local.objects.remove_file(key) {
            Ok(()) => {}
            Err(err) if err.kind() == ErrorKind::NotFound => {}
            Err(err) => return Err(storage_io(err)),
        }
        self.local
            .objects
            .open(".")
            .and_then(|dir| dir.sync_all())
            .map_err(storage_io)
    }

    fn check_object(&self, object: &ArchiveObject) -> Result<(), PortError> {
        if object.installation != self.installation
            || object.namespace != self.namespace
            || object.bytes == 0
            || object.bytes > MAX_OBJECT_BYTES
            || object.segments.len() > MAX_SEGMENTS
        {
            return Err(invalid(ValidationReason::InvalidAuthority));
        }
        if self.remote.is_some()
            || object.kind == ArchiveObjectKind::Export
            || !object.segments.is_empty()
        {
            if (self.remote.is_none() && object.kind != ArchiveObjectKind::Export)
                || object.segments.len() as u64 != object.bytes.div_ceil(SEGMENT_BYTES as u64)
            {
                return Err(invalid(ValidationReason::InvalidDigest));
            }
            // A sealed object can predate bucket versioning. The entire
            // generation was written under one mode, enforced at each PUT.
            let versioned = object
                .segments
                .first()
                .is_some_and(|segment| segment.version.is_some());
            if versioned
                && self
                    .remote
                    .as_ref()
                    .is_none_or(|remote| remote.bucket_mode() != S3BucketMode::Enabled)
            {
                return Err(invalid(ValidationReason::InvalidDigest));
            }
            for (index, segment) in object.segments.iter().enumerate() {
                let expected =
                    (object.bytes - index as u64 * SEGMENT_BYTES as u64).min(SEGMENT_BYTES as u64);
                if segment.bytes as u64 != expected
                    || segment.version.is_some() != versioned
                    || segment
                        .version
                        .as_deref()
                        .is_some_and(|id| id.is_empty() || id == "null")
                {
                    return Err(invalid(ValidationReason::InvalidDigest));
                }
            }
        }
        Ok(())
    }

    async fn publish_local(
        &self,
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
        let local = self.local.clone();
        io.run(move |_| {
            check_cancelled(&stop)?;
            let file = scratch.open(name)?;
            let mut permissions = file.metadata().map_err(storage_io)?.permissions();
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                permissions.set_mode(0o400);
            }
            #[cfg(not(unix))]
            permissions.set_readonly(true);
            file.set_permissions(permissions).map_err(storage_io)?;
            file.sync_all().map_err(storage_io)?;
            check_cancelled(&stop)?;
            scratch
                .dir
                .hard_link(name, &local.objects, &key)
                .map_err(storage_io)?;
            local
                .objects
                .open(".")
                .and_then(|dir| dir.sync_all())
                .map_err(storage_io)
        })
        .await
    }
}

async fn read_local_range(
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

fn open_local(root: &DataRoot) -> Result<LocalArchiveStorage, PortError> {
    let root_dir = Dir::open_ambient_dir(root.root(), ambient_authority()).map_err(storage_io)?;
    let metadata = root_dir.dir_metadata().map_err(storage_io)?;
    let staging = child_dir(&root_dir, "staging", false)?;
    let archives = child_dir(&staging, "archives", true)?;
    let work = child_dir(&archives, "work", true)?;
    let objects = child_dir(&archives, "objects", true)?;
    Ok(LocalArchiveStorage {
        root_identity: (metadata.dev(), metadata.ino()),
        cleanup: Arc::new(Semaphore::new(1)),
        work,
        objects,
        work_path: root.root().join("staging/archives/work"),
    })
}

fn archive_dir_builder() -> DirBuilder {
    let builder = DirBuilder::new();
    #[cfg(unix)]
    let builder = {
        let mut builder = builder;
        builder.mode(0o700);
        builder
    };
    builder
}

pub(crate) fn child_dir(parent: &Dir, name: &str, private: bool) -> Result<Dir, PortError> {
    let builder = if private {
        archive_dir_builder()
    } else {
        DirBuilder::new()
    };
    match parent.create_dir_with(name, &builder) {
        Ok(()) => {
            parent
                .open(".")
                .and_then(|dir| dir.sync_all())
                .map_err(storage_io)?;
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

fn open_file(parent: &Dir, name: &str) -> Result<fs::File, PortError> {
    let mut options = OpenOptions::new();
    options.read(true).follow(FollowSymlinks::No);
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

fn namespace_key(
    installation: &InstallationId,
    scope: &HistoryScope,
    id: &ArtifactId,
    kind: &ArchiveObjectKind,
) -> String {
    let kind = match kind {
        ArchiveObjectKind::Source => "input",
        ArchiveObjectKind::ImportPlan => "plan",
        ArchiveObjectKind::Export => "export",
    };
    let history = u128::from_be_bytes(*scope.incarnation.as_bytes());
    format!(
        "{installation}.{}.{history:032x}.{kind}.{id}",
        scope.space_id
    )
}

fn base_key(object: &ArchiveObject) -> String {
    namespace_key(
        &object.installation,
        &object.scope,
        &object.id,
        &object.kind,
    )
}

fn segment_key(base: &str, index: usize) -> String {
    format!("{base}.{index:08x}")
}

async fn verified_segment(
    store: &S3BlobStore,
    base: &str,
    index: usize,
    segment: &ArchiveSegment,
    cancellation: &Cancellation,
) -> Result<Bytes, PortError> {
    let response = get_segment(
        store,
        &segment_key(base, index),
        store.pinned_version(segment.version.as_deref()),
        segment.bytes as usize,
        cancellation,
    )
    .await?;
    if response.body.len() != segment.bytes as usize || digest(&response.body) != segment.digest {
        return Err(invalid(ValidationReason::InvalidDigest));
    }
    Ok(response.body)
}

async fn retire_unsealed_key(
    remote: &S3BlobStore,
    key: &str,
    cancellation: &Cancellation,
) -> Result<(), PortError> {
    check_cancelled(cancellation)?;
    let current = get_segment(remote, key, None, SEGMENT_BYTES, cancellation).await;
    if !matches!(current, Ok(ref data) if data.body.as_ref() == RETIRED_SEGMENT) {
        match current {
            Ok(_) | Err(PortError::Domain(DomainError::ResourceNotFound)) => {}
            Err(error) => return Err(error),
        }
        put_retired_segment(remote, key, cancellation).await?;
    }
    let marker = get_segment(remote, key, None, RETIRED_SEGMENT.len(), cancellation).await?;
    if marker.body.as_ref() != RETIRED_SEGMENT {
        return Err(invalid(ValidationReason::InvalidDigest));
    }
    if remote.bucket_mode() == S3BucketMode::Enabled {
        for version in segment_versions(remote, key, &marker, cancellation).await? {
            check_cancelled(cancellation)?;
            if version.is_delete_marker || version.is_latest {
                continue;
            }
            retire_if_data(
                remote,
                key,
                &version.version_id,
                None,
                &marker,
                cancellation,
            )
            .await?;
        }
    }
    Ok(())
}

async fn retire_if_data(
    store: &S3BlobStore,
    key: &str,
    version: &str,
    sealed: Option<&ArchiveSegment>,
    marker: &S3RawResponse,
    cancellation: &Cancellation,
) -> Result<(), PortError> {
    match get_segment(store, key, Some(version), SEGMENT_BYTES, cancellation).await {
        Ok(data) if data.body.as_ref() == RETIRED_SEGMENT => Ok(()),
        Ok(data) => {
            if sealed.is_some_and(|segment| {
                data.body.len() != segment.bytes as usize || digest(&data.body) != segment.digest
            }) {
                return Err(invalid(ValidationReason::InvalidDigest));
            }
            delete_segment_version(store, key, version, marker, cancellation).await
        }
        Err(PortError::Domain(DomainError::ResourceNotFound)) => {
            confirm_version_absent(store, key, version, marker, cancellation).await
        }
        Err(error) => Err(error),
    }
}

async fn segment_versions(
    store: &S3BlobStore,
    key: &str,
    marker: &S3RawResponse,
    cancellation: &Cancellation,
) -> Result<Vec<S3ObjectVersionEntry>, PortError> {
    let physical = remote_key(store, key);
    let versions = await_s3(cancellation, store.list_exact_key_versions(&physical)).await?;
    // Both the initial listing and any 404 reconciliation must include the
    // exact fence read at the origin, including a fence predating versioning.
    let mut latest = versions.iter().filter(|entry| entry.is_latest);
    let fence = latest.next().ok_or_else(remote_error)?;
    if fence.is_delete_marker
        || fence.version_id != marker.version_id().as_deref().unwrap_or("null")
        || latest.next().is_some()
    {
        return Err(remote_error());
    }
    Ok(versions)
}

// A peer may have already deleted the version. A single 404 on GET or
// DELETE cannot distinguish that race from a transient storage failure.
async fn confirm_version_absent(
    store: &S3BlobStore,
    key: &str,
    version: &str,
    marker: &S3RawResponse,
    cancellation: &Cancellation,
) -> Result<(), PortError> {
    if segment_versions(store, key, marker, cancellation)
        .await?
        .iter()
        .any(|entry| entry.version_id == version)
    {
        return Err(remote_error());
    }
    Ok(())
}

async fn put_retired_segment(
    store: &S3BlobStore,
    key: &str,
    cancellation: &Cancellation,
) -> Result<(), PortError> {
    let result = s3_request(
        store,
        S3RawRequest {
            method: Method::PUT,
            key: Some(remote_key(store, key)),
            query: Vec::new(),
            headers: Vec::new(),
            body: Bytes::from_static(RETIRED_SEGMENT),
        },
        64 * 1024,
        cancellation,
    )
    .await?;
    if !matches!(result.status, 200 | 201) {
        return Err(remote_error());
    }
    check_put_version(store, result.version_id()).map(drop)
}

async fn delete_segment_version(
    store: &S3BlobStore,
    key: &str,
    version: &str,
    marker: &S3RawResponse,
    cancellation: &Cancellation,
) -> Result<(), PortError> {
    let result = s3_request(
        store,
        S3RawRequest {
            method: Method::DELETE,
            key: Some(remote_key(store, key)),
            query: vec![("versionId".to_owned(), version.to_owned())],
            headers: Vec::new(),
            body: Bytes::new(),
        },
        64 * 1024,
        cancellation,
    )
    .await?;
    match result.status {
        200 | 204 => Ok(()),
        404 => confirm_version_absent(store, key, version, marker, cancellation).await,
        _ => Err(remote_error()),
    }
}

async fn get_segment(
    store: &S3BlobStore,
    key: &str,
    version: Option<&str>,
    limit: usize,
    cancellation: &Cancellation,
) -> Result<S3RawResponse, PortError> {
    let response = s3_request(
        store,
        S3RawRequest {
            method: Method::GET,
            key: Some(remote_key(store, key)),
            query: version
                .map(|id| ("versionId".to_owned(), id.to_owned()))
                .into_iter()
                .collect(),
            headers: Vec::new(),
            body: Bytes::new(),
        },
        limit,
        cancellation,
    )
    .await?;
    match response.status {
        200 if version.is_none()
            || response.version_id().as_deref() == version.filter(|id| *id != "null") =>
        {
            Ok(response)
        }
        404 => Err(DomainError::ResourceNotFound.into()),
        _ => Err(remote_error()),
    }
}

async fn put_segment(
    store: &S3BlobStore,
    key: &str,
    bytes: Bytes,
    expected: ContentDigest,
    cancellation: &Cancellation,
) -> Result<Option<String>, PortError> {
    let len = bytes.len();
    let result = s3_request(
        store,
        S3RawRequest {
            method: Method::PUT,
            key: Some(remote_key(store, key)),
            query: Vec::new(),
            headers: vec![("if-none-match".to_owned(), "*".to_owned())],
            body: bytes,
        },
        64 * 1024,
        cancellation,
    )
    .await;
    check_cancelled(cancellation)?;
    let version = match result {
        Ok(response) if matches!(response.status, 200 | 201) => response.version_id(),
        put => {
            // A lost response can hide a committed PUT. Absence at the
            // origin leaves the original failure in force.
            let verified = match get_segment(store, key, None, len, cancellation).await {
                Err(missing @ PortError::Domain(DomainError::ResourceNotFound)) => {
                    return Err(put.err().unwrap_or(missing));
                }
                result => result?,
            };
            if verified.body.len() != len || digest(&verified.body) != expected {
                return Err(invalid(ValidationReason::InvalidDigest));
            }
            verified.version_id()
        }
    };
    check_put_version(store, version)
}

fn check_put_version(
    store: &S3BlobStore,
    version: Option<String>,
) -> Result<Option<String>, PortError> {
    if version.is_some() != (store.bucket_mode() == S3BucketMode::Enabled) {
        return Err(invalid(ValidationReason::InvalidAuthority));
    }
    Ok(version)
}

async fn s3_request(
    store: &S3BlobStore,
    request: S3RawRequest,
    limit: usize,
    cancellation: &Cancellation,
) -> Result<S3RawResponse, PortError> {
    await_s3(cancellation, store.request_bounded(request, limit)).await
}

async fn await_s3<T>(
    cancellation: &Cancellation,
    operation: impl Future<Output = Result<T, PortError>>,
) -> Result<T, PortError> {
    tokio::select! {
        biased;
        () = cancellation.cancelled() => Err(codec::cancelled_not_committed("archive_s3_cancelled", "operational storage cancelled")),
        result = operation => result,
    }
}

fn remote_key(store: &S3BlobStore, key: &str) -> String {
    format!(
        "{}/archives/{key}",
        store.application_prefix().trim_end_matches('/')
    )
}

fn digest(bytes: &[u8]) -> ContentDigest {
    ContentDigest::from_bytes(*blake3::hash(bytes).as_bytes())
}

fn invalid(reason: ValidationReason) -> PortError {
    DomainError::validation(reason).into()
}

fn storage_io(error: std::io::Error) -> PortError {
    if error.kind() == ErrorKind::NotFound {
        return DomainError::ResourceNotFound.into();
    }
    codec::internal_not_committed("archive_storage_io", error.kind().to_string())
}

fn remote_error() -> PortError {
    codec::unavailable_retryable(
        "archive_s3",
        "operational storage request failed",
        Duration::from_millis(250),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use notarium_canonical::{
        S3AddressingStyle, S3BucketModePolicy, S3Credentials, blobs::s3::S3Transport,
    };
    use notarium_core::ids::{HistoryIncarnation, SpaceId};
    use std::{
        collections::VecDeque,
        io::{Seek, Write},
        pin::Pin,
        sync::Mutex,
    };

    type Exchange = (Method, Option<&'static str>, S3RawResponse);

    #[derive(Debug)]
    struct ScriptedS3 {
        exchanges: Mutex<VecDeque<Exchange>>,
        pinned_reads: Mutex<Vec<String>>,
        cancel_during_mode_read: Mutex<Option<Cancellation>>,
    }

    impl S3Transport for ScriptedS3 {
        fn send<'a>(
            &'a self,
            req: S3RawRequest,
        ) -> Pin<Box<dyn Future<Output = Result<S3RawResponse, PortError>> + Send + 'a>> {
            Box::pin(async move {
                if req.key.is_none() && req.query[0].0 == "versioning" {
                    let cancel = self.cancel_during_mode_read.lock().unwrap().take();
                    if let Some(cancel) = cancel {
                        cancel.cancel();
                        return std::future::pending().await;
                    }
                    return Ok(response(
                        200,
                        None,
                        b"<VersioningConfiguration><Status>Enabled</Status></VersioningConfiguration>",
                    ));
                }
                let (method, version, reply) = self.exchanges.lock().unwrap().pop_front().unwrap();
                assert_eq!(req.method, method);
                if req.key.is_none() {
                    assert_eq!(version, None);
                    assert_eq!(
                        req.query,
                        [
                            ("versions".to_owned(), String::new()),
                            ("prefix".to_owned(), "R&D Lab/archives/key".to_owned()),
                        ]
                    );
                    return Ok(reply);
                }
                assert_eq!(
                    req.query,
                    version
                        .map(|id| ("versionId".to_owned(), id.to_owned()))
                        .into_iter()
                        .collect::<Vec<_>>()
                );
                if method == Method::GET && version.is_some() {
                    self.pinned_reads.lock().unwrap().push(req.key.unwrap());
                }
                Ok(reply)
            })
        }
    }

    fn response(status: u16, version: Option<&str>, body: &'static [u8]) -> S3RawResponse {
        S3RawResponse {
            status,
            headers: version
                .map(|id| ("x-amz-version-id".to_owned(), id.to_owned()))
                .into_iter()
                .collect(),
            body: Bytes::from_static(body),
        }
    }

    async fn enabled_store(
        script: impl IntoIterator<Item = Exchange>,
    ) -> (S3BlobStore, Arc<ScriptedS3>) {
        let config = S3Config {
            endpoint: "http://localhost".into(),
            region: "test".into(),
            bucket: "archive".into(),
            application_prefix: "R&D Lab".into(),
            addressing: S3AddressingStyle::PathStyle,
            credentials: S3Credentials {
                access_key_id: "key".into(),
                secret_access_key: "secret".into(),
                session_token: None,
            },
            custom_ca_pem: None,
            unix_socket: None,
            bucket_mode_policy: S3BucketModePolicy::RequireEnabled,
            request_timeout: Duration::from_secs(5),
        };
        let mut steps = VecDeque::from([
            (Method::PUT, None, response(200, Some("probe"), b"")),
            (Method::PUT, None, response(412, None, b"")),
            (
                Method::GET,
                None,
                response(200, Some("probe"), b"notarium-s3-conformance-probe-v1-a"),
            ),
            (Method::DELETE, Some("probe"), response(204, None, b"")),
        ]);
        steps.extend(script);
        let transport = Arc::new(ScriptedS3 {
            exchanges: Mutex::new(steps),
            pinned_reads: Mutex::default(),
            cancel_during_mode_read: Mutex::new(None),
        });
        let store = S3BlobStore::open(config, Some(transport.clone()))
            .await
            .unwrap();
        (store, transport)
    }

    #[tokio::test]
    async fn temporary_put_failure_survives_reconciliation_and_new_put_requires_a_version() {
        let (store, transport) = enabled_store([
            (Method::PUT, None, response(503, None, b"unavailable")),
            (Method::GET, None, response(404, None, b"missing")),
            (Method::PUT, None, response(429, None, b"slow down")),
            (Method::GET, None, response(200, Some("saved"), b"x")),
            (Method::PUT, None, response(200, Some("null"), b"")),
        ])
        .await;
        let cancel = Cancellation::default();
        let put = || {
            put_segment(
                &store,
                "key",
                Bytes::from_static(b"x"),
                digest(b"x"),
                &cancel,
            )
        };
        assert!(matches!(put().await, Err(PortError::Unavailable(_))));
        assert_eq!(put().await.unwrap().as_deref(), Some("saved"));
        assert_eq!(
            put().await,
            Err(invalid(ValidationReason::InvalidAuthority))
        );
        assert!(transport.exchanges.lock().unwrap().is_empty());
    }

    fn cloud_export(remote: S3BlobStore) -> (DataRoot, ArchiveStorage, ArchiveObject) {
        let root = DataRoot::new(
            std::env::temp_dir().join(codec::new_prefixed_hex_id("archive_test_").unwrap()),
        );
        fs::create_dir(root.root()).unwrap();
        let mut storage =
            ArchiveStorage::local(&root, InstallationId::from_bytes([1; 16])).unwrap();
        storage.remote = Some(Arc::new(remote));
        let object = ArchiveObject {
            installation: storage.installation.clone(),
            namespace: storage.namespace,
            scope: HistoryScope {
                space_id: SpaceId::from_bytes([2; 16]),
                incarnation: HistoryIncarnation::from_bytes([3; 16]),
            },
            id: ArtifactId::from_bytes([4; 16]),
            kind: ArchiveObjectKind::Export,
            digest: digest(b"x"),
            bytes: 1,
            segments: vec![ArchiveSegment {
                digest: digest(b"x"),
                bytes: 1,
                version: None,
            }],
        };
        (root, storage, object)
    }

    #[tokio::test]
    async fn missing_import_segments_retry_the_pinned_version_without_changing_download_errors() {
        let version = Some("pinned");
        let miss = || (Method::GET, version, response(404, None, b""));
        let hit = || (Method::GET, version, response(200, version, b"x"));
        let (remote, transport) = enabled_store([miss(), hit(), miss(), hit(), miss()]).await;
        let (root, storage, mut object) = cloud_export(remote);
        object.segments[0].version = version.map(str::to_owned);
        let cancel = Cancellation::default();
        let pool = Arc::new(Semaphore::new(1));
        let io = BlockingIo::Pool(&pool, &cancel);
        for kind in [ArchiveObjectKind::Source, ArchiveObjectKind::ImportPlan] {
            object.kind = kind;
            let key = remote_key(
                storage.remote.as_ref().unwrap(),
                &segment_key(&base_key(&object), 0),
            );
            let attempt = || async {
                let scratch = storage.scratch().unwrap();
                storage.materialize(&object, &scratch, "copy", io).await?;
                Ok::<_, PortError>(fs::read(scratch.file("copy")).unwrap())
            };
            assert!(matches!(
                attempt().await,
                Err(PortError::Unavailable(failure))
                    if matches!(failure.retry(), notarium_core::error::RetryAdvice::After(_))
            ));
            assert_eq!(attempt().await.unwrap(), b"x");
            let reads = std::mem::take(&mut *transport.pinned_reads.lock().unwrap());
            assert_eq!(reads, [key.clone(), key]);
        }
        object.kind = ArchiveObjectKind::Export;
        let mut reader = storage.open_download(&object, &cancel).await.unwrap();
        assert_eq!(
            storage
                .download_chunk(&object, &mut reader, 0, 1, &cancel)
                .await,
            Err(DomainError::ResourceNotFound.into())
        );
        assert!(transport.exchanges.lock().unwrap().is_empty());
        drop(storage);
        fs::remove_dir_all(root.root()).unwrap();
    }

    #[tokio::test]
    async fn cancellation_interrupts_stalled_bucket_mode_reads() {
        async fn assert_cancelled<T>(operation: impl Future<Output = Result<T, PortError>>) {
            let result = tokio::time::timeout(Duration::from_secs(2), operation)
                .await
                .expect("stalled bucket mode request ignored cancellation");
            assert!(matches!(result, Err(PortError::Cancelled(_))));
        }

        let (remote, transport) = enabled_store([]).await;
        let (root, storage, object) = cloud_export(remote);
        let cancel_at_get = || {
            let cancel = Cancellation::default();
            *transport.cancel_during_mode_read.lock().unwrap() = Some(cancel.clone());
            cancel
        };
        let scratch = storage.scratch().unwrap();
        scratch.open_new("zip").unwrap().write_all(b"x").unwrap();
        let pool = Arc::new(Semaphore::new(1));
        let cancel = cancel_at_get();
        let io = BlockingIo::Pool(&pool, &cancel);
        let layout = storage
            .measure_upload(scratch.clone(), "zip", 1, io)
            .await
            .unwrap();
        assert_cancelled(storage.seal(&object.scope, ArchiveObjectKind::Export, layout, io)).await;
        assert_cancelled(storage.materialize(
            &object,
            &scratch,
            "copy",
            BlockingIo::Pool(&pool, &cancel_at_get()),
        ))
        .await;
        assert_cancelled(storage.retire_export(&object, &cancel_at_get())).await;
        let upload = AbandonedArchiveUpload {
            scope: object.scope,
            id: object.id,
            kind: object.kind,
            bytes: object.bytes,
            namespace: object.namespace,
        };
        assert_cancelled(storage.retire_abandoned(&upload, &cancel_at_get())).await;
        drop(scratch);
        drop(storage);
        fs::remove_dir_all(root.root()).unwrap();
    }

    #[tokio::test]
    async fn upgraded_bucket_reads_and_retires_the_pinned_null_version() {
        let marker = || (Method::GET, None, response(200, None, RETIRED_SEGMENT));
        let (remote, transport) = enabled_store([
            (Method::GET, Some("null"), response(200, None, b"x")),
            (Method::GET, Some("null"), response(200, Some("null"), b"x")),
            (Method::GET, None, response(200, Some("null"), b"x")),
            (Method::PUT, None, response(200, Some("marker"), b"")),
            (
                Method::GET,
                None,
                response(200, Some("marker"), RETIRED_SEGMENT),
            ),
            (Method::DELETE, Some("null"), response(204, None, b"")),
            // A separate replay finds a fence already written before the upgrade.
            marker(),
            marker(),
            (
                Method::GET,
                Some("null"),
                response(200, None, RETIRED_SEGMENT),
            ),
            // The same headerless response can hide bytes behind a newer fence.
            marker(),
            marker(),
            (Method::GET, Some("null"), response(200, None, b"x")),
            (Method::DELETE, Some("null"), response(503, None, b"")),
            marker(),
            marker(),
            (Method::GET, Some("null"), response(200, Some("null"), b"x")),
            (Method::DELETE, Some("null"), response(204, None, b"")),
        ])
        .await;
        let (root, storage, mut object) = cloud_export(remote);
        let cancel = Cancellation::default();
        for _ in 0..2 {
            let mut reader = storage.open_download(&object, &cancel).await.unwrap();
            let chunk = storage
                .download_chunk(&object, &mut reader, 0, 1, &cancel)
                .await
                .unwrap();
            assert_eq!(chunk.as_ref(), b"x");
        }
        storage.retire_export(&object, &cancel).await.unwrap();
        object.id = ArtifactId::from_bytes([5; 16]);
        storage.retire_export(&object, &cancel).await.unwrap();
        object.id = ArtifactId::from_bytes([6; 16]);
        assert!(matches!(
            storage.retire_export(&object, &cancel).await,
            Err(PortError::Unavailable(_))
        ));
        storage.retire_export(&object, &cancel).await.unwrap();
        assert!(transport.exchanges.lock().unwrap().is_empty());
        drop(storage);
        fs::remove_dir_all(root.root()).unwrap();
    }

    #[tokio::test]
    async fn abandoned_segments_require_the_verified_fence_as_the_only_latest_version() {
        let marker = || {
            (
                Method::GET,
                None,
                response(200, Some("end"), RETIRED_SEGMENT),
            )
        };
        for entries in [
            "",
            "<Version><Key>R&amp;D Lab/archives/key</Key><VersionId>data</VersionId><IsLatest>true</IsLatest></Version>",
            "<DeleteMarker><Key>R&amp;D Lab/archives/key</Key><VersionId>end</VersionId><IsLatest>true</IsLatest></DeleteMarker>",
            "<Version><Key>R&amp;D Lab/archives/key</Key><VersionId>end</VersionId><IsLatest>false</IsLatest></Version>",
            "<Version><Key>R&amp;D Lab/archives/key</Key><VersionId>end</VersionId><IsLatest>true</IsLatest></Version>
             <Version><Key>R&amp;D Lab/archives/key</Key><VersionId>other</VersionId><IsLatest>true</IsLatest></Version>",
        ] {
            let mut list = response(200, None, b"");
            list.body = Bytes::from(format!("<ListVersionsResult><IsTruncated>false</IsTruncated>{entries}</ListVersionsResult>"));
            let (store, _) = enabled_store([marker(), marker(), (Method::GET, None, list)]).await;
            assert!(matches!(
                retire_unsealed_key(&store, "key", &Cancellation::default()).await,
                Err(PortError::Unavailable(_))
            ));
        }
    }

    #[tokio::test]
    async fn abandoned_segments_require_confirmation_after_get_or_delete_not_found() {
        let marker = || {
            (
                Method::GET,
                None,
                response(200, Some("end"), RETIRED_SEGMENT),
            )
        };
        let listed = || {
            (Method::GET, None, response(200, None, b"<ListVersionsResult>
                <IsTruncated>false</IsTruncated>
                <Version><Key>R&amp;D Lab/archives/key</Key><VersionId>end</VersionId><IsLatest>true</IsLatest></Version>
                <Version><Key>R&amp;D Lab/archives/key</Key><VersionId>data</VersionId><IsLatest>false</IsLatest></Version>
            </ListVersionsResult>"))
        };
        let gone = response(200, None, b"<ListVersionsResult>
            <IsTruncated>false</IsTruncated>
            <Version><Key>R&amp;D Lab/archives/key</Key><VersionId>end</VersionId><IsLatest>true</IsLatest></Version>
        </ListVersionsResult>");
        let (store, transport) = enabled_store([
            marker(),
            marker(),
            listed(),
            (Method::GET, Some("data"), response(404, None, b"")),
            listed(),
            marker(),
            marker(),
            listed(),
            (Method::GET, Some("data"), response(200, Some("data"), b"x")),
            (Method::DELETE, Some("data"), response(404, None, b"")),
            listed(),
            // An empty listing cannot confirm the peer's deletion without the fence.
            marker(),
            marker(),
            listed(),
            (Method::GET, Some("data"), response(404, None, b"")),
            (
                Method::GET,
                None,
                response(
                    200,
                    None,
                    b"<ListVersionsResult><IsTruncated>false</IsTruncated></ListVersionsResult>",
                ),
            ),
            // A peer actually removed the version between LIST and GET.
            marker(),
            marker(),
            listed(),
            (Method::GET, Some("data"), response(404, None, b"")),
            (Method::GET, None, gone),
        ])
        .await;
        let cancel = Cancellation::default();
        for _ in 0..3 {
            assert!(matches!(
                retire_unsealed_key(&store, "key", &cancel).await,
                Err(PortError::Unavailable(_))
            ));
        }
        retire_unsealed_key(&store, "key", &cancel).await.unwrap();
        assert!(transport.exchanges.lock().unwrap().is_empty());
    }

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
            fs::File::open(path)
                .unwrap()
                .set_modified(std::time::UNIX_EPOCH)
                .unwrap();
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
                    result = storage.seal(&scope, ArchiveObjectKind::Source, layout, io) =>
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
                    result = storage.publish_local(scratch, "zip", "cancelled".into(), io) =>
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
            let (published, cleaned, ()) = tokio::join!(biased;
                storage.publish_local(staged(), "zip", "published".into(), io),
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
            let key = namespace_key(
                &storage.installation,
                &upload.scope,
                &upload.id,
                &upload.kind,
            );
            assert_eq!(objects.read(key).unwrap(), RETIRED_SEGMENT);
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
            .seal(&scope, ArchiveObjectKind::ImportPlan, layout, io)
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
            .seal(&scope, ArchiveObjectKind::Export, layout, io)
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
