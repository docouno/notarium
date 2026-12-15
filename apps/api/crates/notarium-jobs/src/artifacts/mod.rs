use std::{
    fs,
    io::{ErrorKind, Read, Write},
    sync::Arc,
};

use bytes::Bytes;
use notarium_canonical::{
    CanonicalStore,
    blobs::s3::{S3BlobStore, namespace_fingerprint},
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
    io::{AsyncRead, AsyncReadExt},
    sync::Semaphore,
};

pub(super) use crate::backup_format::invalid;
use crate::{import::check_cancelled, worker::BlockingIo};

mod local;
mod s3;
mod scratch;

use local::{LocalArchiveStorage, open_local, publish_local, read_local_range, retire_local};
use s3::{
    await_s3, delete_abandoned_segment, delete_segment, put_segment, remote_error, verified_segment,
};
use scratch::SCRATCH_GRACE;
pub(crate) use scratch::{ScratchDirectory, child_dir, sync_dir_path, sync_file_path};

pub(super) const SEGMENT_BYTES: usize = 4 * 1024 * 1024;
pub(super) const MAX_SEGMENTS: usize = 16_384;
pub(super) const MAX_OBJECT_BYTES: u64 = MAX_SEGMENTS as u64 * SEGMENT_BYTES as u64;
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
        let root = root.clone();
        let local = tokio::task::spawn_blocking(move || open_local(&root))
            .await
            .map_err(|err| {
                codec::internal_not_committed("open_archive_storage", err.to_string())
            })??;
        Ok(Self {
            namespace,
            installation,
            local: Arc::new(local),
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
        scratch.set_remove_on_drop(false);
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
        let _ = Self::remove_scratch(scratch, io).await;
        result
    }

    async fn remove_scratch(
        scratch: Arc<ScratchDirectory>,
        io: BlockingIo<'_>,
    ) -> Result<(), PortError> {
        io.run(move |_| {
            if let Some(scratch) = Arc::into_inner(scratch) {
                scratch.remove();
            }
            Ok(())
        })
        .await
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

    pub(crate) async fn stage_source<F: Future<Output = Result<ArchiveObject, PortError>>>(
        &self,
        input: impl AsyncRead + Unpin,
        max_bytes: u64,
        request: &crate::request_deadline::RequestDeadline,
        io: BlockingIo<'_>,
        publish: impl FnOnce(UploadLayout) -> F,
    ) -> Result<ArchiveObject, PortError> {
        request.check()?;
        let io_cancel = io.cancellation();
        let storage = self.clone();
        let scratch = request
            .run_io(
                io_cancel,
                io.run(move |cancel| {
                    let scratch = storage.scratch()?;
                    if cancel.is_cancelled() {
                        if let Some(scratch) = Arc::into_inner(scratch) {
                            scratch.remove();
                        }
                        return Err(codec::cancelled_not_committed(
                            "archive_scratch",
                            "archive scratch cancelled",
                        ));
                    }
                    Ok(scratch)
                }),
            )
            .await?;
        let result = async {
            request
                .run_io(
                    io_cancel,
                    Self::write_source(&scratch, input, max_bytes, io),
                )
                .await?;
            let layout = request
                .run_io(
                    io_cancel,
                    self.measure_upload(scratch.clone(), "source.zip", max_bytes, io),
                )
                .await?;
            publish(layout).await
        }
        .await;
        // A queued file operation keeps the lock and admission until it
        // exits. A cancelled wait leaves any remaining files to the reaper.
        let _ = request
            .run_io(io_cancel, Self::remove_scratch(scratch, io))
            .await;
        result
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
        cloud_journal: Option<&CanonicalStore>,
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
        let is_remote = self.remote.is_some();
        let segmented = is_remote || object.kind == ArchiveObjectKind::Export;
        let mut local_buf = if is_remote {
            Vec::new()
        } else {
            vec![0u8; 128 * 1024]
        };
        if let Some(remote) = &self.remote {
            await_s3(cancellation, remote.verify_runtime_bucket_mode()).await?;
        }
        while remaining > 0 {
            check_cancelled(cancellation)?;
            let len = remaining.min(SEGMENT_BYTES as u64) as usize;
            let (data, hash);
            (file, hasher, local_buf, data, hash) = layout
                .scratch
                .run(io, move |_, cancel| {
                    if remaining == bytes && file.metadata().map_err(storage_io)?.len() != bytes {
                        return Err(invalid(ValidationReason::InvalidDigest));
                    }
                    let (data, hash) = if is_remote {
                        let mut buffer = vec![0; len];
                        file.read_exact(&mut buffer).map_err(storage_io)?;
                        if remaining == len as u64 && file.read(&mut [0]).map_err(storage_io)? != 0
                        {
                            return Err(invalid(ValidationReason::InvalidDigest));
                        }
                        hasher.update(&buffer);
                        let hash = segmented.then(|| digest(&buffer));
                        (Bytes::from(buffer), hash)
                    } else {
                        let mut segment_hasher = segmented.then(blake3::Hasher::new);
                        let mut left = len;
                        while left > 0 {
                            check_cancelled(cancel)?;
                            let chunk_len = left.min(local_buf.len());
                            file.read_exact(&mut local_buf[..chunk_len])
                                .map_err(storage_io)?;
                            hasher.update(&local_buf[..chunk_len]);
                            if let Some(seg) = segment_hasher.as_mut() {
                                seg.update(&local_buf[..chunk_len]);
                            }
                            left -= chunk_len;
                        }
                        if remaining == len as u64 && file.read(&mut [0]).map_err(storage_io)? != 0
                        {
                            return Err(invalid(ValidationReason::InvalidDigest));
                        }
                        let hash = segment_hasher
                            .map(|seg| ContentDigest::from_bytes(*seg.finalize().as_bytes()));
                        (Bytes::new(), hash)
                    };
                    Ok((file, hasher, local_buf, data, hash))
                })
                .await?;
            if let Some(digest) = hash {
                let version = if let Some(remote) = &self.remote {
                    let key = segment_key(&base, object.segments.len());
                    // Start the monotonic timer before journal admission. If
                    // cleanup won, this attempt must never start another PUT.
                    let timeout = remote.request_timeout();
                    let deadline = tokio::time::Instant::now()
                        .checked_add(timeout.saturating_mul(2))
                        .ok_or_else(|| invalid(ValidationReason::InvalidLimit))?;
                    cloud_journal
                        .ok_or_else(|| invalid(ValidationReason::InvalidState))?
                        .admit_archive_put(
                            &crate::worker::command_budget(cancellation)?,
                            &object,
                            timeout,
                        )
                        .await?;
                    check_cancelled(cancellation)?;
                    if tokio::time::Instant::now() >= deadline {
                        return Err(remote_error());
                    }
                    tokio::time::timeout_at(
                        deadline,
                        put_segment(remote, &key, data, digest, cancellation),
                    )
                    .await
                    .map_err(|_| remote_error())??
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
            publish_local(&self.local, layout.scratch, layout.name, base, io).await?;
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
            let file = scratch.sync_file(name)?;
            let bytes = file.metadata().map_err(storage_io)?.len();
            if bytes == 0 || bytes > limit.min(MAX_OBJECT_BYTES) {
                return Err(invalid(ValidationReason::BudgetExceeded));
            }
            Ok(UploadLayout {
                id: scratch.attempt.clone(),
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
                let mut file = scratch::open_file(&local.objects, &base)?;
                if file.metadata().map_err(storage_io)?.len() != bytes {
                    return Err(invalid(ValidationReason::InvalidDigest));
                }
                // SQLite needs a private path. Copy the very bytes being hashed,
                // observing cancellation between chunks even on a large replay.
                let mut plan = copy.then(|| dir.open_new(name)).transpose()?;
                let mut buffer = vec![0; 128 * 1024];
                loop {
                    check_cancelled(cancellation)?;
                    let read = file.read(&mut buffer).map_err(storage_io)?;
                    if read == 0 {
                        break;
                    }
                    hasher.update(&buffer[..read]);
                    if let Some(output) = &mut plan {
                        output.write_all(&buffer[..read]).map_err(storage_io)?;
                    }
                }
                if hasher.finalize().as_bytes() != digest.as_bytes() {
                    return Err(invalid(ValidationReason::InvalidDigest));
                }
                if copy {
                    drop(plan);
                    dir.open(name)
                } else {
                    std::io::Seek::rewind(&mut file).map_err(storage_io)?;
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
            scratch::open_file(&local.objects, &key)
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
        let end = start + len.min(data.len() - start);
        let slice = &data[start..end];
        // Detach short slices so small Range reads do not pin a 4 MiB segment.
        if slice.len().saturating_mul(2) < data.len() {
            Ok(Bytes::copy_from_slice(slice))
        } else {
            Ok(data.slice(start..end))
        }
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
            let local = self.local.clone();
            return self
                .cleanup(cancellation)
                .run(move |_| retire_local(&local, &base))
                .await;
        };
        await_s3(cancellation, remote.verify_runtime_bucket_mode()).await?;
        for (index, segment) in object.segments.iter().enumerate() {
            let key = segment_key(&base, index);
            delete_segment(remote, &key, segment.version.as_deref(), cancellation).await?;
        }
        if remote.bucket_mode() == S3BucketMode::NeverVersioned {
            await_s3(cancellation, remote.verify_runtime_bucket_mode()).await?;
        }
        Ok(())
    }

    pub(crate) async fn retire_abandoned(
        &self,
        upload: &AbandonedArchiveUpload,
        cancellation: &Cancellation,
    ) -> Result<bool, PortError> {
        if upload.namespace != self.namespace {
            return Err(invalid(ValidationReason::InvalidAuthority));
        }
        check_cancelled(cancellation)?;
        let base = namespace_key(&self.installation, &upload.scope, &upload.id, &upload.kind);
        let Some(remote) = &self.remote else {
            let local = self.local.clone();
            let id = upload.id.clone();
            return self
                .cleanup(cancellation)
                .run(move |_| {
                    if ScratchDirectory::attempt_exists(&local.work, &id)? {
                        return Ok(false);
                    }
                    retire_local(&local, &base)?;
                    Ok(true)
                })
                .await;
        };
        await_s3(cancellation, remote.verify_runtime_bucket_mode()).await?;
        for index in 0..upload.bytes.div_ceil(SEGMENT_BYTES as u64) as usize {
            delete_abandoned_segment(remote, &segment_key(&base, index), cancellation).await?;
        }
        if remote.bucket_mode() == S3BucketMode::NeverVersioned {
            await_s3(cancellation, remote.verify_runtime_bucket_mode()).await?;
        }
        Ok(true)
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
            let expect_version = self
                .remote
                .as_ref()
                .is_some_and(|remote| remote.bucket_mode() == S3BucketMode::Enabled);
            for (index, segment) in object.segments.iter().enumerate() {
                let expected =
                    (object.bytes - index as u64 * SEGMENT_BYTES as u64).min(SEGMENT_BYTES as u64);
                if segment.bytes as u64 != expected
                    || segment.version.is_some() != expect_version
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
}

pub(super) fn namespace_key(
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

pub(super) fn base_key(object: &ArchiveObject) -> String {
    namespace_key(
        &object.installation,
        &object.scope,
        &object.id,
        &object.kind,
    )
}

pub(super) fn segment_key(base: &str, index: usize) -> String {
    format!("{base}.{index:08x}")
}

pub(super) fn digest(bytes: &[u8]) -> ContentDigest {
    ContentDigest::from_bytes(*blake3::hash(bytes).as_bytes())
}

pub(super) fn storage_io(error: std::io::Error) -> PortError {
    if error.kind() == ErrorKind::NotFound {
        return DomainError::ResourceNotFound.into();
    }
    codec::internal_not_committed("archive_storage_io", error.kind().to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use notarium_core::ids::{HistoryIncarnation, SpaceId};

    #[tokio::test]
    async fn download_chunk_detaches_short_slices_from_cached_segment() {
        let root_path = std::env::temp_dir().join(format!(
            "notarium-artifact-chunk-{}",
            codec::new_prefixed_hex_id("t").unwrap()
        ));
        fs::create_dir_all(&root_path).unwrap();
        let data_root = DataRoot::new(&root_path);
        let installation = InstallationId::from_bytes([9; 16]);
        let storage = ArchiveStorage::local(&data_root, installation.clone()).unwrap();
        let scope = HistoryScope {
            space_id: SpaceId::from_bytes([2; 16]),
            incarnation: HistoryIncarnation::from_bytes([3; 16]),
        };
        let id = ArtifactId::from_bytes([4; 16]);
        let payload = vec![0x5a_u8; 64 * 1024];
        let seg_digest = digest(&payload);
        let object = ArchiveObject {
            installation,
            scope,
            id,
            kind: ArchiveObjectKind::Export,
            namespace: storage.namespace,
            bytes: payload.len() as u64,
            digest: seg_digest,
            segments: vec![ArchiveSegment {
                bytes: payload.len() as u32,
                digest: seg_digest,
                version: None,
            }],
        };
        let mut source = DownloadSource {
            local: None,
            segment: Some((0, Bytes::from(payload))),
        };
        let (_, backing) = source.segment.as_ref().unwrap();
        let backing_start = backing.as_ptr() as usize;
        let backing_end = backing_start + backing.len();

        let cancel = Cancellation::default();
        let short = storage
            .download_chunk(&object, &mut source, 128, 64, &cancel)
            .await
            .unwrap();
        assert_eq!(short.len(), 64);
        let short_ptr = short.as_ptr() as usize;
        assert!(
            !(backing_start..backing_end).contains(&short_ptr),
            "short chunk must be detached from the cached segment buffer"
        );

        let large = storage
            .download_chunk(&object, &mut source, 0, 40 * 1024, &cancel)
            .await
            .unwrap();
        assert_eq!(large.len(), 40 * 1024);
        let large_ptr = large.as_ptr() as usize;
        assert!(
            (backing_start..backing_end).contains(&large_ptr),
            "large chunk should reuse the cached segment buffer zero-copy"
        );

        drop(source);
        drop(storage);
        fs::remove_dir_all(&root_path).unwrap();
    }
}
