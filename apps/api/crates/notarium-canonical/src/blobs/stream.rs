use std::{
    cell::RefCell,
    io::{BufRead, BufReader, Cursor, Read},
    sync::Arc,
    time::Duration,
};

use bytes::Bytes;
use http::Method;
use notarium_core::{
    DomainError,
    error::{PortError, ValidationReason},
    ids::{BackupId, ContentDigest},
    model::HistoryScope,
    ports::{CallBudget, Cancellation},
};
use tokio::sync::mpsc;

use crate::{
    BlobBackendConfig, CanonicalStore,
    codec::{cancelled_not_committed, internal_not_committed},
    sql_exec::BackendConn,
};

use super::{
    BlobBackendDriver, S3_MAX_RAW_CHUNK_BYTES, S3ManifestPart, TerminalMarkerMeta,
    load_s3_manifest_parts_tx, local::LocalBlobOpenOutcome, s3::S3RawRequest,
};

const COPY_BUFFER: usize = 64 * 1024;
const EXPORT_PROCESSING_PER_CHUNK: Duration = Duration::from_secs(3);

struct HeldPublication {
    publication: String,
    raw: u64,
    compressed: u64,
    parts: Vec<(S3ManifestPart, Option<String>)>,
}

impl CanonicalStore {
    /// Stream and verify the raw logical blob under a durable CAS hold. No
    /// SQL transaction remains open while the sink applies backpressure.
    pub async fn stream_held_blob(
        &self,
        budget: &CallBudget,
        hold: &BackupId,
        scope: &HistoryScope,
        digest: ContentDigest,
        output: &mpsc::Sender<Bytes>,
    ) -> Result<u64, PortError> {
        self.run_held_io(budget, async {
            let blob = self.resolve_held_blob(budget, hold, scope, digest).await?;
            self.stream_publication(blob, scope, digest, output, &budget.cancellation)
                .await
        })
        .await
    }

    /// A leased ZIP export has a short SQL budget and a separate transfer
    /// deadline. The worker cancels both on lease loss or shutdown.
    pub async fn stream_export_blob(
        &self,
        sql_budget: &CallBudget,
        hold: &BackupId,
        scope: &HistoryScope,
        digest: ContentDigest,
        output: &mpsc::Sender<Bytes>,
    ) -> Result<u64, PortError> {
        let lookup = self.resolve_held_blob(sql_budget, hold, scope, digest);
        let blob = self.run_held_io(sql_budget, lookup).await?;
        // Allow one request timeout per sequential GET plus time for local
        // decoding and ZIP backpressure per 4 MiB of verified output.
        let chunks = blob.raw.div_ceil(S3_MAX_RAW_CHUNK_BYTES as u64).max(1) as u32;
        let fetch = match &self.inner.config.blobs {
            BlobBackendConfig::Local { .. } => Duration::ZERO,
            BlobBackendConfig::S3(config) => config.request_timeout,
        };
        let transfer = CallBudget {
            remaining: fetch
                .saturating_add(EXPORT_PROCESSING_PER_CHUNK)
                .saturating_mul(chunks),
            ..sql_budget.clone()
        };
        let stream = self.stream_publication(blob, scope, digest, output, &transfer.cancellation);
        self.run_held_io(&transfer, stream).await
    }

    async fn run_held_io<T>(
        &self,
        budget: &CallBudget,
        work: impl Future<Output = Result<T, PortError>>,
    ) -> Result<T, PortError> {
        tokio::select! {
            biased;
            () = self.inner.backup_shutdown.cancelled() => Err(cancelled()),
            result = super::run_blob_io_with_budget(Some(budget), work) => result,
        }
    }

    async fn resolve_held_blob(
        &self,
        budget: &CallBudget,
        hold: &BackupId,
        scope: &HistoryScope,
        digest: ContentDigest,
    ) -> Result<HeldPublication, PortError> {
        let owner = scope.clone();
        let hold = hold.clone();
        self.with_read_tx_budget(Some(budget), |tx| {
            Box::pin(async move {
                let (publication, raw, compressed, part_count) =
                    held_publication(tx, &hold, &owner, digest).await?;
                if !super::valid_publication(&publication) || raw > super::MAX_BLOB_DECODE_BYTES {
                    return Err(invalid_digest());
                }
                let parts = if tx.is_postgres() {
                    if part_count as u64 != raw.div_ceil(S3_MAX_RAW_CHUNK_BYTES as u64).max(1) {
                        return Err(invalid_digest());
                    }
                    load_s3_manifest_parts_tx(
                        tx,
                        &owner.space_id,
                        &publication,
                        part_count,
                        |part, version| (part, version),
                    )
                    .await?
                } else {
                    Vec::new()
                };
                Ok(HeldPublication {
                    publication,
                    raw,
                    compressed,
                    parts,
                })
            })
        })
        .await
    }

    async fn stream_publication(
        &self,
        blob: HeldPublication,
        scope: &HistoryScope,
        digest: ContentDigest,
        output: &mpsc::Sender<Bytes>,
        parent: &Cancellation,
    ) -> Result<u64, PortError> {
        // A dropped request must also stop a decode already running on the executor.
        let cancellation = parent.child();
        let _cancel = crate::backup::CancelOnDrop(cancellation.clone());
        let HeldPublication {
            publication,
            raw,
            compressed,
            parts,
        } = blob;
        let small_bound = zstd::zstd_safe::compress_bound(COPY_BUFFER) as u64;
        match &self.inner.blobs {
            BlobBackendDriver::Local(store) => {
                let store = Arc::clone(store);
                let space = scope.space_id.clone();
                let guard = super::acquire_local_cas_read_gate(&store.op_gate()).await?;
                if raw <= COPY_BUFFER as u64 && compressed <= small_bound {
                    let cancel = cancellation.clone();
                    let bytes = self
                        .inner
                        .backup_executor
                        .spawn_blocking(move || {
                            if cancel.is_cancelled() {
                                return Err(cancelled());
                            }
                            let _guard = guard;
                            let LocalBlobOpenOutcome::Opened(file, len) =
                                store.open_compressed(&space, &publication)?
                            else {
                                return Err(invalid_digest());
                            };
                            if len != compressed {
                                return Err(invalid_digest());
                            }
                            let mut buf = Vec::with_capacity(compressed as usize);
                            (&file)
                                .take(compressed.saturating_add(1))
                                .read_to_end(&mut buf)
                                .map_err(stream_io)?;
                            if buf.len() as u64 != compressed {
                                return Err(invalid_digest());
                            }
                            decompress_small_frame(&buf, raw as usize, digest, &mut None)
                        })
                        .await
                        .map_err(copy_join_error)??;
                    if !bytes.is_empty() {
                        output.send(bytes).await.map_err(|_| cancelled())?;
                    }
                    return Ok(raw);
                }
                self.send_frame(
                    move || {
                        let LocalBlobOpenOutcome::Opened(file, len) =
                            store.open_compressed(&space, &publication)?
                        else {
                            return Err(invalid_digest());
                        };
                        if len != compressed {
                            return Err(invalid_digest());
                        }
                        Ok((BufReader::with_capacity(COPY_BUFFER, file), guard))
                    },
                    raw,
                    digest,
                    None,
                    output,
                    &cancellation,
                )
                .await?;
                Ok(raw)
            }
            BlobBackendDriver::S3(store) => {
                let single_part = parts.len() == 1;
                if single_part && parts[0].0.part_blake3 != digest {
                    return Err(invalid_digest());
                }
                let mut full = (!single_part).then(|| Box::new(blake3::Hasher::new()));
                let mut sizes = (0_u64, 0_u64);
                let versioned_bucket = store.bucket_mode() == crate::config::S3BucketMode::Enabled;
                for (part, version) in parts {
                    let bounds = zstd::zstd_safe::compress_bound(S3_MAX_RAW_CHUNK_BYTES) as u64;
                    if part.raw_size > S3_MAX_RAW_CHUNK_BYTES as u64
                        || part.compressed_size > bounds
                        || version.is_some() != versioned_bucket
                        || version
                            .as_deref()
                            .is_some_and(|id| id.is_empty() || id == "null")
                        || part.physical_key
                            != super::s3_part_key(
                                store.application_prefix(),
                                &scope.space_id,
                                &publication,
                                part.part_index,
                            )
                    {
                        return Err(invalid_digest());
                    }
                    let request = S3RawRequest {
                        method: Method::GET,
                        key: Some(part.physical_key),
                        query: version
                            .as_deref()
                            .map(|id| ("versionId".to_owned(), id.to_owned()))
                            .into_iter()
                            .collect(),
                        headers: Vec::new(),
                        body: Bytes::new(),
                    };
                    let response = tokio::select! {
                        biased;
                        () = cancellation.cancelled() => return Err(cancelled()),
                        response = store.request_bounded(request, part.compressed_size as usize) => response?,
                    };
                    if response.status != 200
                        || response.body.len() as u64 != part.compressed_size
                        || response.version_id() != version
                        || TerminalMarkerMeta::is_terminal_marker(&response.body)
                    {
                        return Err(invalid_digest());
                    }
                    sizes.0 = sizes
                        .0
                        .checked_add(part.raw_size)
                        .ok_or_else(invalid_digest)?;
                    sizes.1 = sizes
                        .1
                        .checked_add(part.compressed_size)
                        .ok_or_else(invalid_digest)?;
                    if sizes.0 > raw || sizes.1 > compressed {
                        return Err(invalid_digest());
                    }
                    if part.raw_size <= COPY_BUFFER as u64 && part.compressed_size <= small_bound {
                        let cancel = cancellation.clone();
                        let body = response.body;
                        let part_raw = part.raw_size as usize;
                        let part_digest = part.part_blake3;
                        let (bytes, next_full) = self
                            .inner
                            .backup_executor
                            .spawn_blocking(move || {
                                if cancel.is_cancelled() {
                                    return Err(cancelled());
                                }
                                let bytes = decompress_small_frame(
                                    &body,
                                    part_raw,
                                    part_digest,
                                    &mut full,
                                )?;
                                Ok((bytes, full))
                            })
                            .await
                            .map_err(copy_join_error)??;
                        full = next_full;
                        if !bytes.is_empty() {
                            output.send(bytes).await.map_err(|_| cancelled())?;
                        }
                    } else {
                        full = self
                            .send_frame(
                                move || Ok((Cursor::new(response.body), ())),
                                part.raw_size,
                                part.part_blake3,
                                full,
                                output,
                                &cancellation,
                            )
                            .await?;
                    }
                }
                if sizes != (raw, compressed)
                    || full
                        .as_ref()
                        .is_some_and(|hasher| hasher.finalize().as_bytes() != digest.as_bytes())
                {
                    return Err(invalid_digest());
                }
                Ok(raw)
            }
        }
    }

    async fn send_frame<R: BufRead + Send + 'static, G: Send + 'static>(
        &self,
        open: impl FnOnce() -> Result<(R, G), PortError> + Send + 'static,
        raw_size: u64,
        digest: ContentDigest,
        full: Option<Box<blake3::Hasher>>,
        output: &mpsc::Sender<Bytes>,
        cancellation: &Cancellation,
    ) -> Result<Option<Box<blake3::Hasher>>, PortError> {
        let executor = &self.inner.backup_executor;
        let output = output.clone();
        let cancellation = cancellation.clone();
        let mut task = executor.spawn_blocking(move || {
            let (compressed, guard) = open()?;
            let mut decoder =
                zstd::stream::read::Decoder::with_buffer(compressed).map_err(stream_io)?;
            decoder.window_log_max(23).map_err(stream_io)?;
            Box::new(Frame {
                decoder,
                _guard: guard,
                raw_size,
                digest,
                sent: 0,
                part: blake3::Hasher::new(),
                full,
                output,
                cancellation,
            })
            .send_available()
        });
        loop {
            match task.await.map_err(copy_join_error)?? {
                FrameProgress::Complete(full) => return Ok(full),
                FrameProgress::Pending(frame, bytes) => {
                    // Keep the decoder and local CAS gate across backpressure, but
                    // leave the blocking executor free for interactive reads and WAL.
                    frame.output.send(bytes).await.map_err(|_| cancelled())?;
                    task = executor.spawn_blocking(move || frame.send_available());
                }
            }
        }
    }
}

async fn held_publication(
    tx: &mut BackendConn<'_>,
    hold: &BackupId,
    scope: &HistoryScope,
    digest: ContentDigest,
) -> Result<(String, u64, u64, u32), PortError> {
    const SELECT: &str =
        "SELECT p.publication_id, p.raw_size,p.compressed_size, CAST(p.part_count AS BIGINT)
        FROM blob_catalog c JOIN blob_publications p
          ON p.space_id=c.space_id AND p.publication_id=c.current_publication_id
          AND p.content_blake3=c.content_blake3
        JOIN backup_holds h ON h.space_id=c.space_id
        WHERE c.space_id=$1 AND c.content_blake3=$2
          AND h.backup_id=$3 AND h.history_incarnation=$4
          AND (p.state='active' OR (p.state='retiring' AND h.scoped_export=0))";
    let result: Option<(String, i64, i64, i64)> = crate::sql_exec::on_backend!(tx, |conn| {
        sqlx::query_as(SELECT)
            .bind(scope.space_id.as_str())
            .bind(digest.as_bytes().as_slice())
            .bind(hold.as_str())
            .bind(scope.incarnation.as_bytes().as_slice())
            .fetch_optional(&mut **conn)
            .await
    })
    .map_err(|err| crate::runtime::pg_read_error("held_cas_publication", err))?;
    let Some((publication, raw, compressed, count)) = result else {
        return Err(DomainError::ResourceNotFound.into());
    };
    Ok((
        publication,
        u64::try_from(raw).map_err(|_| invalid_digest())?,
        u64::try_from(compressed).map_err(|_| invalid_digest())?,
        u32::try_from(count).map_err(|_| invalid_digest())?,
    ))
}

struct Frame<R, G> {
    decoder: R,
    _guard: G,
    raw_size: u64,
    digest: ContentDigest,
    sent: u64,
    part: blake3::Hasher,
    full: Option<Box<blake3::Hasher>>,
    output: mpsc::Sender<Bytes>,
    cancellation: Cancellation,
}

enum FrameProgress<F> {
    Complete(Option<Box<blake3::Hasher>>),
    Pending(Box<F>, Bytes),
}

impl<R: Read, G> Frame<R, G> {
    fn send_available(mut self: Box<Self>) -> Result<FrameProgress<Self>, PortError> {
        let mut buffer = [0; COPY_BUFFER];
        loop {
            if self.cancellation.is_cancelled() {
                return Err(cancelled());
            }
            let read = self.decoder.read(&mut buffer).map_err(stream_io)?;
            if read == 0 {
                if self.sent != self.raw_size
                    || self.part.finalize().as_bytes() != self.digest.as_bytes()
                {
                    return Err(invalid_digest());
                }
                return Ok(FrameProgress::Complete(self.full));
            }
            self.sent = self
                .sent
                .checked_add(read as u64)
                .filter(|value| *value <= self.raw_size)
                .ok_or_else(invalid_digest)?;
            let bytes = &buffer[..read];
            self.part.update(bytes);
            if let Some(full) = &mut self.full {
                full.update(bytes);
            }
            match self.output.try_send(Bytes::copy_from_slice(bytes)) {
                Ok(()) => (),
                Err(mpsc::error::TrySendError::Full(bytes)) => {
                    return Ok(FrameProgress::Pending(self, bytes));
                }
                Err(mpsc::error::TrySendError::Closed(_)) => return Err(cancelled()),
            }
        }
    }
}

fn decompress_small_frame(
    compressed: &[u8],
    raw_size: usize,
    digest: ContentDigest,
    full: &mut Option<Box<blake3::Hasher>>,
) -> Result<Bytes, PortError> {
    thread_local! {
        static DECODER: RefCell<Option<zstd::stream::raw::Decoder<'static>>> =
            const { RefCell::new(None) };
    }
    let out = DECODER.with(|cell| {
        let mut slot = cell.borrow_mut();
        let decoder = match slot.as_mut() {
            Some(decoder) => decoder,
            None => {
                let fresh = zstd::stream::raw::Decoder::new().map_err(stream_io)?;
                slot.insert(fresh)
            }
        };
        zstd::stream::raw::Operation::reinit(decoder).map_err(stream_io)?;
        decoder
            .set_parameter(zstd::stream::raw::DParameter::WindowLogMax(23))
            .map_err(stream_io)?;
        let mut buf = vec![0u8; raw_size.saturating_add(1)];
        let mut in_buf = zstd::stream::raw::InBuffer::around(compressed);
        let mut out_buf = zstd::stream::raw::OutBuffer::around(&mut buf);
        loop {
            let before_in = in_buf.pos();
            let before_out = out_buf.pos();
            let status = zstd::stream::raw::Operation::run(decoder, &mut in_buf, &mut out_buf)
                .map_err(stream_io)?;
            if out_buf.pos() > raw_size {
                return Err(invalid_digest());
            }
            if status == 0 {
                break;
            }
            if in_buf.pos() == before_in && out_buf.pos() == before_out {
                return Err(invalid_digest());
            }
        }
        if in_buf.pos() != compressed.len() || out_buf.pos() != raw_size {
            return Err(invalid_digest());
        }
        buf.truncate(raw_size);
        Ok::<Vec<u8>, PortError>(buf)
    })?;
    if blake3::hash(&out).as_bytes() != digest.as_bytes() {
        return Err(invalid_digest());
    }
    if let Some(full) = full {
        full.update(&out);
    }
    Ok(Bytes::from(out))
}

fn copy_join_error(err: tokio::task::JoinError) -> PortError {
    internal_not_committed("held_cas_worker", err.to_string())
}

fn stream_io(err: std::io::Error) -> PortError {
    internal_not_committed("held_cas_io", err.kind().to_string())
}

fn invalid_digest() -> PortError {
    DomainError::validation(ValidationReason::InvalidDigest).into()
}

fn cancelled() -> PortError {
    cancelled_not_committed("held_cas_cancelled", "held CAS stream cancelled")
}
