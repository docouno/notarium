pub mod gc;
mod gc_retry;
pub mod local;
pub(crate) mod retirement_worker;
pub mod s3;
mod stream;

use std::{
    collections::{BTreeSet, HashMap, HashSet},
    io::{Cursor, Read},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use notarium_core::{
    DomainError,
    epoch::local_blob_shard,
    error::{PortError, ValidationReason},
    ids::{ContentDigest, LeaseEpoch, SpaceId, SpaceSeq},
    model::HistoryScope,
    ports::CallBudget,
};
use serde::{Deserialize, Serialize};
use sqlx::Row;

pub use crate::blobs::local::PendingDirSyncs;
use crate::{
    blobs::{
        local::{
            DeferredLocalStaging, LocalBlobReadOutcome, LocalBlobStore, PreparedLocalStagingEntry,
        },
        s3::{S3BlobStore, S3Transport},
    },
    codec::{internal_not_committed, new_prefixed_hex_id, now_unix_ms, unavailable_retryable},
    config::BlobBackendConfig,
    runtime::load_space_record,
    sql_exec::BackendConn,
};

pub const ZSTD_COMPRESSION_LEVEL: i32 = 3;
pub const S3_MAX_RAW_CHUNK_BYTES: usize = 4 * 1024 * 1024;
pub const S3_MAX_COMPRESSED_PART_BYTES: usize = 8 * 1024 * 1024;
pub const TERMINAL_MARKER_MAGIC: &[u8] = b"NOTARIUM_RETIRED_BLOB_V1\n";

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BlobCodecTag {
    LocalZstdV1,
    S3ChunkedV1,
}

impl BlobCodecTag {
    pub fn as_db_str(self) -> &'static str {
        match self {
            Self::LocalZstdV1 => "local_zstd_v1",
            Self::S3ChunkedV1 => "s3_chunked_v1",
        }
    }

    pub fn from_db_str(raw: &str) -> Result<Self, PortError> {
        match raw {
            "local_zstd_v1" => Ok(Self::LocalZstdV1),
            "s3_chunked_v1" => Ok(Self::S3ChunkedV1),
            other => Err(internal_not_committed(
                "corrupt_blob_codec",
                format!("unknown blob codec '{other}'"),
            )),
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd)]
pub enum BlobOwnerKind {
    NoteRevision,
    ChatEntry,
    ChatPendingInput,
    CollabSnapshot,
}

impl BlobOwnerKind {
    pub fn as_db_str(self) -> &'static str {
        match self {
            Self::NoteRevision => "note_revision",
            Self::ChatEntry => "chat_entry",
            Self::ChatPendingInput => "chat_pending_input",
            Self::CollabSnapshot => "collab_snapshot",
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RetirementReason {
    Purge,
    Gc,
}

impl RetirementReason {
    pub fn as_db_str(self) -> &'static str {
        match self {
            Self::Purge => "purge",
            Self::Gc => "gc",
        }
    }
}

/// Nonsecret terminal marker written over every retired S3 part key (including unsent keys).
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TerminalMarkerMeta {
    pub space_id: String,
    pub publication_id: String,
    pub part_index: u32,
    pub retirement_id: String,
    pub reason: RetirementReason,
}

impl TerminalMarkerMeta {
    pub fn encode(&self) -> Result<Vec<u8>, PortError> {
        let json = serde_json::to_vec(self)
            .map_err(|err| internal_not_committed("encode_terminal_marker", err.to_string()))?;
        let mut out = Vec::with_capacity(TERMINAL_MARKER_MAGIC.len() + json.len());
        out.extend_from_slice(TERMINAL_MARKER_MAGIC);
        out.extend_from_slice(&json);
        Ok(out)
    }

    pub fn is_terminal_marker(bytes: &[u8]) -> bool {
        bytes.starts_with(TERMINAL_MARKER_MAGIC)
    }

    // Discard and digest retirement can fence the same immutable part. The
    // journal ID and reason describe the first writer of the fence.
    fn fences_same_part(&self, bytes: &[u8]) -> Result<bool, PortError> {
        let Some(json) = bytes.strip_prefix(TERMINAL_MARKER_MAGIC) else {
            return Ok(false);
        };
        if let Ok(marker) = serde_json::from_slice::<Self>(json)
            && marker.space_id == self.space_id
            && marker.publication_id == self.publication_id
            && marker.part_index == self.part_index
        {
            return Ok(true);
        }
        // Never journal an invalid or misplaced marker as a data version.
        Err(internal_not_committed(
            "s3_invalid_terminal_marker",
            "terminal marker does not identify the registered S3 part",
        ))
    }
}

#[derive(Clone, Debug)]
pub struct PreparedBlobPart {
    pub part_index: u32,
    pub raw_size: u64,
    pub part_blake3: ContentDigest,
    pub compressed: bytes::Bytes,
}

/// Immutable, replayable prepared CAS payload computed before any external I/O.
#[derive(Clone, Debug)]
pub struct PreparedBlobSource {
    pub(crate) digest: ContentDigest,
    pub(crate) raw_size: u64,
    pub(crate) codec: BlobCodecTag,
    pub(crate) total_compressed_size: u64,
    pub(crate) local_frame: Option<Arc<[u8]>>,
    pub(crate) s3_parts: Vec<PreparedBlobPart>,
}

impl PreparedBlobSource {
    pub fn digest(&self) -> ContentDigest {
        self.digest
    }
    pub fn raw_size(&self) -> u64 {
        self.raw_size
    }
    pub fn compressed_size(&self) -> u64 {
        self.total_compressed_size
    }
    #[cfg(feature = "test-support")]
    pub fn s3_parts(&self) -> &[PreparedBlobPart] {
        &self.s3_parts
    }

    pub fn prepare(raw: &[u8], codec: BlobCodecTag) -> Result<Self, PortError> {
        let raw_size = raw.len() as u64;
        if raw_size > MAX_BLOB_DECODE_BYTES {
            return Err(DomainError::validation(ValidationReason::InvalidRange).into());
        }
        let digest = ContentDigest::from_bytes(*blake3::hash(raw).as_bytes());

        match codec {
            BlobCodecTag::LocalZstdV1 => {
                let encoded = encode_zstd_level3(raw)?;
                let total_compressed_size = encoded.len() as u64;
                Ok(Self {
                    digest,
                    raw_size,
                    codec,
                    total_compressed_size,
                    local_frame: Some(Arc::from(encoded)),
                    s3_parts: Vec::new(),
                })
            }
            BlobCodecTag::S3ChunkedV1 => {
                let mut parts = Vec::new();
                let mut total_compressed: u64 = 0;

                if raw.is_empty() {
                    // Empty blob is represented by exactly one valid empty Zstd-3 frame.
                    let encoded = encode_zstd_level3(&[])?;
                    check_s3_frame_bounds(encoded.len())?;
                    total_compressed += encoded.len() as u64;
                    parts.push(PreparedBlobPart {
                        part_index: 0,
                        raw_size: 0,
                        part_blake3: digest,
                        compressed: bytes::Bytes::from(encoded),
                    });
                } else {
                    for (idx, chunk) in raw.chunks(S3_MAX_RAW_CHUNK_BYTES).enumerate() {
                        let part_idx = u32::try_from(idx).map_err(|_| {
                            internal_not_committed("s3_part_index_overflow", "too many parts")
                        })?;
                        let part_digest =
                            ContentDigest::from_bytes(*blake3::hash(chunk).as_bytes());
                        let encoded = encode_zstd_level3(chunk)?;
                        check_s3_frame_bounds(encoded.len())?;
                        total_compressed += encoded.len() as u64;
                        parts.push(PreparedBlobPart {
                            part_index: part_idx,
                            raw_size: chunk.len() as u64,
                            part_blake3: part_digest,
                            compressed: bytes::Bytes::from(encoded),
                        });
                    }
                }

                Ok(Self {
                    digest,
                    raw_size,
                    codec,
                    total_compressed_size: total_compressed,
                    local_frame: None,
                    s3_parts: parts,
                })
            }
        }
    }

    /// Offloads Zstd-3 + BLAKE3 preparation above 64 KiB to `spawn_blocking`
    /// so large carriers never stall Tokio async worker threads.
    pub async fn prepare_async(raw: &[u8], codec: BlobCodecTag) -> Result<Self, PortError> {
        const ASYNC_PREPARE_THRESHOLD_BYTES: usize = 64 * 1024;
        if raw.len() <= ASYNC_PREPARE_THRESHOLD_BYTES {
            return Self::prepare(raw, codec);
        }
        let owned = raw.to_vec();
        tokio::task::spawn_blocking(move || Self::prepare(&owned, codec))
            .await
            .map_err(|err| internal_not_committed("blob_prepare_join", err.to_string()))?
    }
}

fn check_s3_frame_bounds(compressed_len: usize) -> Result<(), PortError> {
    if compressed_len == 0 || compressed_len >= S3_MAX_COMPRESSED_PART_BYTES {
        return Err(internal_not_committed(
            "s3_frame_size_invalid",
            format!(
                "compressed chunk size {compressed_len} outside 1..{S3_MAX_COMPRESSED_PART_BYTES}"
            ),
        ));
    }
    Ok(())
}

#[cfg(test)]
thread_local! {
    pub(crate) static BEFORE_ZSTD_ENCODE: std::cell::Cell<Option<Box<dyn FnOnce()>>> =
        const { std::cell::Cell::new(None) };
}

pub fn encode_zstd_level3(raw: &[u8]) -> Result<Vec<u8>, PortError> {
    #[cfg(test)]
    if let Some(pause) = BEFORE_ZSTD_ENCODE.take() {
        pause();
    }
    thread_local! {
        static ZSTD_ENC: std::cell::RefCell<Option<zstd::bulk::Compressor<'static>>> =
            const { std::cell::RefCell::new(None) };
    }
    ZSTD_ENC.with(|cell| {
        if let Ok(mut borrow) = cell.try_borrow_mut() {
            if borrow.is_none() {
                *borrow = zstd::bulk::Compressor::new(ZSTD_COMPRESSION_LEVEL).ok();
            }
            if let Some(comp) = borrow.as_mut() {
                return comp
                    .compress(raw)
                    .map_err(|err| internal_not_committed("zstd_encode_failed", err.to_string()));
            }
        }
        zstd::stream::encode_all(Cursor::new(raw), ZSTD_COMPRESSION_LEVEL)
            .map_err(|err| internal_not_committed("zstd_encode_failed", err.to_string()))
    })
}

pub(super) async fn run_blob_io_with_deadline<T>(
    budget: Option<&CallBudget>,
    deadline: Option<tokio::time::Instant>,
    fut: impl std::future::Future<Output = Result<T, PortError>>,
) -> Result<T, PortError> {
    let Some(budget) = budget else {
        return fut.await;
    };
    if budget.cancellation.is_cancelled() {
        return Err(crate::codec::cancelled_not_committed(
            "blob_read_cancelled",
            "canonical blob read cancelled",
        ));
    }
    let deadline = deadline.unwrap_or_else(|| {
        crate::runtime::deadline_after(tokio::time::Instant::now(), budget.remaining)
    });
    if tokio::time::Instant::now() >= deadline {
        return Err(crate::codec::deadline_not_committed(
            "blob_read_deadline",
            "canonical blob read exceeded caller deadline",
        ));
    }
    tokio::select! {
        biased;
        () = budget.cancellation.cancelled() => Err(crate::codec::cancelled_not_committed(
            "blob_read_cancelled",
            "canonical blob read cancelled",
        )),
        _ = tokio::time::sleep_until(deadline) => Err(crate::codec::deadline_not_committed(
            "blob_read_deadline",
            "canonical blob read exceeded caller deadline",
        )),
        res = fut => res,
    }
}

async fn run_blob_io_with_budget<T>(
    budget: Option<&CallBudget>,
    fut: impl std::future::Future<Output = Result<T, PortError>>,
) -> Result<T, PortError> {
    run_blob_io_with_deadline(budget, None, fut).await
}

/// Hard upper bound on any single decompressed canonical blob payload (64 MiB).
pub const MAX_BLOB_DECODE_BYTES: u64 = notarium_core::document::MAX_BLOB_BYTES as u64;

/// Upper bound for an on-disk local Zstd frame, including encoding overhead.
pub const MAX_LOCAL_COMPRESSED_READ_BYTES: u64 =
    MAX_BLOB_DECODE_BYTES + (MAX_BLOB_DECODE_BYTES / 128) + 1024;

/// Publication names written by CAS and accepted by archive readers.
pub fn valid_publication(value: &str) -> bool {
    value.strip_prefix("pub_").is_some_and(|id| {
        id.len() == 32
            && id
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    })
}

fn s3_part_key(prefix: &str, space_id: &SpaceId, publication: &str, index: u32) -> String {
    format!("{prefix}spaces/{space_id}/cas-v1/{publication}/{index}")
}

/// Bounded Zstd decompression + exact raw length + full BLAKE3 integrity check.
pub fn decode_zstd_verified(
    compressed: &[u8],
    expected_compressed_size: Option<u64>,
    expected_raw_size: u64,
    expected_blake3: ContentDigest,
) -> Result<Vec<u8>, PortError> {
    if expected_raw_size > MAX_BLOB_DECODE_BYTES {
        return Err(internal_not_committed(
            "blob_decode_limit_exceeded",
            format!("raw_size {expected_raw_size} exceeds decode cap {MAX_BLOB_DECODE_BYTES}"),
        ));
    }
    if let Some(exp_comp) = expected_compressed_size
        && compressed.len() as u64 != exp_comp
    {
        return Err(internal_not_committed(
            "corrupt_blob_compressed_len",
            format!(
                "expected compressed length {exp_comp}, found {}",
                compressed.len()
            ),
        ));
    }

    let cap = usize::try_from(expected_raw_size)
        .map_err(|_| internal_not_committed("corrupt_blob_raw_len", "raw_size exceeds usize"))?;

    let decoded = if cap <= 8 * 1024 * 1024 {
        thread_local! {
            static ZSTD_DEC: std::cell::RefCell<Option<zstd::bulk::Decompressor<'static>>> =
                const { std::cell::RefCell::new(None) };
        }
        ZSTD_DEC.with(|cell| -> Result<Vec<u8>, PortError> {
            if let Ok(mut borrow) = cell.try_borrow_mut() {
                if borrow.is_none() {
                    *borrow = zstd::bulk::Decompressor::new().ok();
                }
                if let Some(dec) = borrow.as_mut() {
                    return dec.decompress(compressed, cap).map_err(|err| {
                        internal_not_committed("corrupt_blob_zstd_stream", err.to_string())
                    });
                }
            }
            let decoder = zstd::stream::read::Decoder::new(compressed).map_err(|err| {
                internal_not_committed("corrupt_blob_zstd_header", err.to_string())
            })?;
            let mut limited = decoder.take(expected_raw_size.saturating_add(1));
            let mut buf = Vec::with_capacity(cap.min(64 * 1024));
            limited.read_to_end(&mut buf).map_err(|err| {
                internal_not_committed("corrupt_blob_zstd_stream", err.to_string())
            })?;
            Ok(buf)
        })?
    } else {
        let decoder = zstd::stream::read::Decoder::new(compressed)
            .map_err(|err| internal_not_committed("corrupt_blob_zstd_header", err.to_string()))?;
        let max_read = expected_raw_size.saturating_add(1);
        let mut limited = decoder.take(max_read);
        let mut buf = Vec::with_capacity(cap.min(64 * 1024));
        limited
            .read_to_end(&mut buf)
            .map_err(|err| internal_not_committed("corrupt_blob_zstd_stream", err.to_string()))?;
        buf
    };

    if decoded.len() as u64 != expected_raw_size {
        return Err(internal_not_committed(
            "corrupt_blob_decoded_len",
            format!(
                "expected decoded length {expected_raw_size}, got {}",
                decoded.len()
            ),
        ));
    }

    let actual_digest = ContentDigest::from_bytes(*blake3::hash(&decoded).as_bytes());
    if actual_digest != expected_blake3 {
        return Err(internal_not_committed(
            "corrupt_blob_digest_mismatch",
            format!(
                "expected digest {}, decoded {}",
                expected_blake3.to_hex(),
                actual_digest.to_hex()
            ),
        ));
    }

    Ok(decoded)
}

/// Kept by the writer until the outer transaction resolves. On a lost commit ACK
/// the worker determines the result from the durable retirement IDs.
pub(crate) struct RetirementHandoff {
    store: crate::CanonicalStore,
    scope: HistoryScope,
    epoch: LeaseEpoch,
    ids: Vec<String>,
    first_attempt: Option<retirement_worker::HandoffSender>,
    sweep_slot: Option<tokio::sync::OwnedSemaphorePermit>,
}

impl Drop for RetirementHandoff {
    fn drop(&mut self) {
        let attempts = self.store.schedule_retirements_with_slot(
            &self.scope,
            self.epoch,
            std::mem::take(&mut self.ids),
            self.sweep_slot.take(),
        );
        if let Some(sender) = self.first_attempt.take() {
            let _ = sender.send(attempts);
        }
    }
}

/// Owns a provisionally registered S3 publication until the last uploader or writer
/// releases it. SQL removes the discard intent atomically when that publication wins.
#[derive(Debug)]
struct PublicationDiscard {
    store: crate::CanonicalStore,
    pin: Arc<ReusePin>,
    armed: AtomicBool,
    registration_confirmed: AtomicBool,
    selected_for_bind: AtomicBool,
}

#[cfg(test)]
tokio::task_local! {
    static INLINE_RETIREMENTS: std::cell::Cell<usize>;
}

impl Drop for PublicationDiscard {
    fn drop(&mut self) {
        if self.armed.load(Ordering::Acquire) {
            self.pin.release();
            self.store.schedule_drop_retirement(self);
        }
    }
}

type PublicationKey = (HistoryScope, LeaseEpoch, String);

/// Only the runtime that acquired this epoch can stage or sweep. Both operations
/// check the epoch under the same Space row lock. A successor ignores stale pins.
#[derive(Default)]
pub(crate) struct ReusedPublications(std::sync::Mutex<HashMap<PublicationKey, usize>>);

impl ReusedPublications {
    fn pin(
        self: &Arc<Self>,
        scope: &HistoryScope,
        epoch: LeaseEpoch,
        publication: &str,
    ) -> Arc<ReusePin> {
        let key = (scope.clone(), epoch, publication.to_owned());
        *self
            .0
            .lock()
            .expect("publication pins")
            .entry(key.clone())
            .or_default() += 1;
        Arc::new(ReusePin {
            registry: Arc::downgrade(self),
            key,
            released: AtomicBool::new(false),
        })
    }

    fn contains(&self, scope: &HistoryScope, epoch: LeaseEpoch, publication: String) -> bool {
        self.0
            .lock()
            .expect("publication pins")
            .contains_key(&(scope.clone(), epoch, publication))
    }
}

/// Independent stage calls each own one pin. Clones share it until a confirmed
/// bind or the last drop, including across command retries and rollbacks.
#[derive(Debug)]
struct ReusePin {
    registry: std::sync::Weak<ReusedPublications>,
    key: PublicationKey,
    released: AtomicBool,
}

impl ReusePin {
    fn release(&self) {
        if !self.released.swap(true, Ordering::AcqRel)
            && let Some(registry) = self.registry.upgrade()
        {
            let mut pins = registry.0.lock().expect("publication pins");
            let count = pins.get_mut(&self.key).expect("live publication pin");
            *count -= 1;
            if *count == 0 {
                pins.remove(&self.key);
            }
        }
    }
}

impl Drop for ReusePin {
    fn drop(&mut self) {
        self.release();
    }
}

#[derive(Clone, Debug)]
pub struct StagedBlobTicket {
    pub(crate) space_id: SpaceId,
    incarnation: notarium_core::ids::HistoryIncarnation,
    epoch: LeaseEpoch,
    pub(crate) digest: ContentDigest,
    pub(crate) raw_size: u64,
    pub(crate) compressed_size: u64,
    pub(crate) publication_id: String,
    pub(crate) codec: BlobCodecTag,
    discard: Option<Arc<PublicationDiscard>>,
    reuse: Option<Arc<ReusePin>>,
    pub(crate) local_pending_dirs: PendingDirSyncs,
    /// Taken once across ticket clones when the writer publishes retained local files.
    pub(crate) deferred_local_publish: Option<Arc<std::sync::Mutex<Option<DeferredLocalStaging>>>>,
    /// Set by SQL Phase 2 when an existing active local publication was reused instead of this ticket's fresh `publication_id`.
    pub(crate) local_reused: Arc<AtomicBool>,
}

impl StagedBlobTicket {
    /// Only a confirmed outer commit can release a pin or settle a winning private upload.
    /// A successful command may have bound another publication of this digest.
    pub(crate) fn confirm_publication(&self) {
        if let Some(pin) = &self.reuse {
            pin.release();
        }
        if let Some(discard) = &self.discard
            && discard.selected_for_bind.load(Ordering::Acquire)
        {
            discard.armed.store(false, Ordering::Release);
            discard.pin.release();
        }
    }

    #[cfg(feature = "test-support")]
    #[doc(hidden)]
    pub fn discard_armed_for_test(&self) -> bool {
        self.discard
            .as_ref()
            .is_some_and(|discard| discard.armed.load(Ordering::Acquire))
    }

    pub fn digest(&self) -> ContentDigest {
        self.digest
    }
    pub fn raw_size(&self) -> u64 {
        self.raw_size
    }

    pub fn publication_id(&self) -> &str {
        &self.publication_id
    }

    pub(crate) fn mark_local_reused(&self) {
        self.local_reused.store(true, Ordering::Release);
    }

    pub(crate) fn is_local_reused(&self) -> bool {
        self.local_reused.load(Ordering::Acquire)
    }

    pub(crate) fn check_authority(
        &self,
        scope: &HistoryScope,
        epoch: LeaseEpoch,
    ) -> Result<(), PortError> {
        if self.space_id != scope.space_id {
            return Err(DomainError::ResourceNotFound.into());
        }
        if self.incarnation != scope.incarnation {
            return Err(
                DomainError::validation(ValidationReason::HistoryIncarnationMismatch).into(),
            );
        }
        if self.epoch != epoch {
            return Err(DomainError::validation(ValidationReason::InvalidAuthority).into());
        }
        Ok(())
    }

    pub(crate) fn take_deferred_local_staging(&self) -> Option<DeferredLocalStaging> {
        self.deferred_local_publish
            .as_ref()
            .and_then(|slot| slot.lock().expect("deferred publish mutex").take())
    }
}

#[derive(Clone, Debug)]
pub struct BlobReferenceClaim {
    pub owner_kind: BlobOwnerKind,
    pub owner_id: String,
    pub owner_rev_id: String,
    pub resource_key: String,
    pub ticket: StagedBlobTicket,
}

pub(crate) enum BlobBackendDriver {
    Local(Arc<LocalBlobStore>),
    S3(Arc<S3BlobStore>),
}

impl BlobBackendDriver {
    pub(crate) async fn open_deferred_staging(
        cfg: &BlobBackendConfig,
        custom_s3_transport: Option<Arc<dyn S3Transport>>,
    ) -> Result<Self, PortError> {
        Self::open_inner(cfg, custom_s3_transport, true).await
    }

    async fn open_inner(
        cfg: &BlobBackendConfig,
        custom_s3_transport: Option<Arc<dyn S3Transport>>,
        defer_staging: bool,
    ) -> Result<Self, PortError> {
        match cfg {
            BlobBackendConfig::Local { data_root } => {
                let store = if defer_staging {
                    LocalBlobStore::open_deferred_staging(data_root)?
                } else {
                    LocalBlobStore::open(data_root)?
                };
                Ok(Self::Local(Arc::new(store)))
            }
            BlobBackendConfig::S3(s3_cfg) => {
                let store = S3BlobStore::open((**s3_cfg).clone(), custom_s3_transport).await?;
                Ok(Self::S3(Arc::new(store)))
            }
        }
    }

    pub fn codec_tag(&self) -> BlobCodecTag {
        match self {
            Self::Local(_) => BlobCodecTag::LocalZstdV1,
            Self::S3(_) => BlobCodecTag::S3ChunkedV1,
        }
    }
}

pub(crate) async fn acquire_local_cas_read_gate(
    gate: &Arc<tokio::sync::RwLock<bool>>,
) -> Result<tokio::sync::OwnedRwLockReadGuard<bool>, PortError> {
    let guard = Arc::clone(gate).read_owned().await;
    if *guard {
        return Err(unavailable_retryable(
            "local_cas_shutting_down",
            "canonical storage is shutting down",
            Duration::from_millis(50),
        ));
    }
    Ok(guard)
}

pub(crate) struct FastLocalBlobReadPlan {
    local: Arc<LocalBlobStore>,
    space_id: SpaceId,
    publication_id: String,
    digest: ContentDigest,
    raw_size: u64,
}

impl FastLocalBlobReadPlan {
    pub(crate) fn new(
        local: Arc<LocalBlobStore>,
        space_id: SpaceId,
        publication_id: String,
        digest: ContentDigest,
        raw_size: u64,
    ) -> Self {
        Self {
            local,
            space_id,
            publication_id,
            digest,
            raw_size,
        }
    }

    pub(crate) fn publication_id(&self) -> &str {
        &self.publication_id
    }

    fn read_verified_or_not_found_unguarded(&self) -> Result<LocalBlobReadOutcome, PortError> {
        self.local.read_verified_or_not_found(
            &self.space_id,
            &self.publication_id,
            self.digest,
            self.raw_size,
        )
    }

    pub(crate) fn read_verified_or_not_found(&self) -> Result<LocalBlobReadOutcome, PortError> {
        let gate = self.local.op_gate();
        let guard = gate.try_read().map_err(|_| {
            unavailable_retryable(
                "local_cas_shutting_down",
                "canonical storage is shutting down",
                Duration::from_millis(50),
            )
        })?;
        if *guard {
            return Err(unavailable_retryable(
                "local_cas_shutting_down",
                "canonical storage is shutting down",
                Duration::from_millis(50),
            ));
        }
        self.read_verified_or_not_found_unguarded()
    }

    pub(crate) async fn read_verified_or_not_found_async(
        self,
    ) -> Result<LocalBlobReadOutcome, PortError> {
        let guard = acquire_local_cas_read_gate(&self.local.op_gate()).await?;
        let plan = Arc::new(self);
        let pending = Arc::downgrade(&plan);
        let read = tokio::task::spawn_blocking(move || {
            let _guard = guard;
            let plan = pending.upgrade().ok_or_else(|| {
                crate::codec::cancelled_not_committed(
                    "local_cas_read_cancelled",
                    "caller left before the local blob read started",
                )
            })?;
            plan.read_verified_or_not_found_unguarded()
        })
        .await
        .map_err(|err| internal_not_committed("local_cas_fast_read_join", err.to_string()))?;
        drop(plan);
        read
    }
}

/// Coordinates Phase-1 blob staging, Phase-2 SQL reference activation, verified reads, and retirement.
impl crate::CanonicalStore {
    pub fn blob_codec(&self) -> BlobCodecTag {
        self.inner.blobs.codec_tag()
    }

    pub(crate) fn local_store_arc(&self) -> Option<Arc<LocalBlobStore>> {
        match &self.inner.blobs {
            BlobBackendDriver::Local(l) => Some(Arc::clone(l)),
            BlobBackendDriver::S3(_) => None,
        }
    }

    pub(crate) async fn ensure_blob_backend_ready(&self) -> Result<(), PortError> {
        if let BlobBackendDriver::S3(s3) = &self.inner.blobs {
            tokio::select! {
                biased;
                () = self.inner.backup_shutdown.cancelled() => {
                    return Err(unavailable_retryable(
                        "gc_worker_stopped",
                        "storage closed during S3 bucket mode verification",
                        Duration::from_millis(50),
                    ));
                }
                res = s3.verify_runtime_bucket_mode() => res?,
            }
        }
        Ok(())
    }

    pub fn prepare_blob(&self, raw: &[u8]) -> Result<PreparedBlobSource, PortError> {
        PreparedBlobSource::prepare(raw, self.blob_codec())
    }

    pub async fn prepare_blob_async(&self, raw: &[u8]) -> Result<PreparedBlobSource, PortError> {
        PreparedBlobSource::prepare_async(raw, self.blob_codec()).await
    }

    /// Flushes deduplicated local CAS directories (`fsync`) concurrently across cached open directory
    /// descriptors so ext4's JBD2 `jbd2_trans_will_send_data_barrier` coalesces all shard directory
    /// syncs into a single journal commit + single hardware flush before SQL `COMMIT`.
    pub async fn flush_pending_local_dirs_async(
        &self,
        pending: &PendingDirSyncs,
    ) -> Result<(), PortError> {
        if pending.is_empty() {
            return Ok(());
        }
        match &self.inner.blobs {
            BlobBackendDriver::Local(local) => {
                if pending.len() == 1 {
                    let local_cl = Arc::clone(local);
                    let barrier = pending.barriers().next().unwrap();
                    return self
                        .run_local_cas_blocking("local_cas_sync_dir_join", move || {
                            barrier.sync(&local_cl)
                        })
                        .await?;
                }
                let mut set = tokio::task::JoinSet::new();
                for barrier in pending.barriers() {
                    let guard = acquire_local_cas_read_gate(&self.inner.local_cas_op_gate).await?;
                    let local_cl = Arc::clone(local);
                    set.spawn_blocking(move || {
                        let _guard = guard;
                        barrier.sync(&local_cl)
                    });
                }
                let mut first_err: Option<PortError> = None;
                while let Some(res) = set.join_next().await {
                    match res {
                        Ok(Ok(())) => {}
                        Ok(Err(err)) => {
                            if first_err.is_none() {
                                first_err = Some(err);
                            }
                        }
                        Err(join_err) => {
                            if first_err.is_none() {
                                first_err = Some(internal_not_committed(
                                    "local_cas_sync_dir_join",
                                    join_err.to_string(),
                                ));
                            }
                        }
                    }
                }
                if let Some(err) = first_err {
                    return Err(err);
                }
                Ok(())
            }
            BlobBackendDriver::S3(_) => Ok(()),
        }
    }

    /// Verifies that the local CAS directory belongs to this initialized SQLite
    /// database before any startup recovery or orphan deletion runs.
    ///
    /// Refuses mismatches fail-closed so pointing an empty or different SQLite
    /// directory at a populated local CAS can never physically unlink note bodies.
    pub(crate) async fn verify_or_bind_local_cas_pairing(
        &self,
        pairing: &crate::schema::LocalCasPairingIdentity,
        freshly_bootstrapped: bool,
    ) -> Result<(), PortError> {
        let BlobBackendDriver::Local(local) = &self.inner.blobs else {
            return Ok(());
        };
        let local_read = Arc::clone(local);
        let existing = self
            .run_local_cas_blocking("local_cas_pairing_join", move || {
                local_read.read_pairing_identity()
            })
            .await??;
        if let Some(stored) = existing {
            if &stored != pairing {
                return Err(internal_not_committed(
                    "local_cas_pairing_mismatch",
                    "local CAS pairing identity does not match canonical SQLite database",
                ));
            }
            return Ok(());
        }

        let local_probe = Arc::clone(local);
        let has_pubs = self
            .run_local_cas_blocking("local_cas_pairing_probe_join", move || {
                local_probe.has_any_publications()
            })
            .await??;
        if !has_pubs {
            let has_active_db_pubs: bool = self
                .with_read_tx(|tx| {
                    Box::pin(async move {
                        let BackendConn::Sqlite(conn) = tx else {
                            unreachable!("local pairing requires LocalSqlite profile");
                        };
                        let exists: i64 = sqlx::query_scalar(
                            "SELECT EXISTS(SELECT 1 FROM blob_publications WHERE state <> 'retired')
                                 OR EXISTS(SELECT 1 FROM blob_catalog WHERE ref_count > 0)",
                        )
                        .fetch_one(&mut **conn)
                        .await
                        .map_err(|err| {
                            internal_not_committed("sqlite_pairing_db_check", err.to_string())
                        })?;
                        Ok(exists != 0)
                    })
                })
                .await?;
            if has_active_db_pubs {
                return Err(internal_not_committed(
                    "local_cas_pairing_mismatch",
                    "canonical SQLite database references active blobs absent from empty local CAS",
                ));
            }
            let local_write = Arc::clone(local);
            let pairing_owned = pairing.clone();
            self.run_local_cas_blocking("local_cas_pairing_write_join", move || {
                local_write.write_pairing_identity(&pairing_owned)
            })
            .await??;
            return Ok(());
        }

        if freshly_bootstrapped {
            return Err(internal_not_committed(
                "local_cas_pairing_mismatch",
                "refusing to pair a freshly created SQLite database with a populated local CAS",
            ));
        }

        Err(internal_not_committed(
            "local_cas_pairing_mismatch",
            "populated local CAS is missing its required .pairing.json identity",
        ))
    }

    /// Startup-only lock-free orphan GC for `LocalZstdV1`: inspects only
    /// publications carrying a positive crash-intent marker
    /// (`blobs/.staging/pub.<space>.<pub_id>.inflight`) under the exclusive
    /// `DataRootOwnerLock`. Committed publications retain their physical `.zst`
    /// blob and have their resolved marker cleared. An uncatalogued marked
    /// publication is unlinked ONLY when its recorded `open_session_id` matches
    /// the current `schema_meta.open_session_id` of the opened SQLite database;
    /// otherwise both `.zst` and `.inflight` are preserved fail-closed so
    /// opening an older SQLite snapshot or backup copy against a live CAS can
    /// never destroy committed blobs whose best-effort marker cleanup had not
    /// yet run.
    pub(crate) async fn sweep_local_cas_orphans_on_startup(&self) -> Result<usize, PortError> {
        let BlobBackendDriver::Local(local) = &self.inner.blobs else {
            return Ok(0);
        };
        let local_scan = Arc::clone(local);
        let entries = self
            .run_local_cas_blocking("local_cas_orphan_scan_join", move || {
                local_scan.list_inflight_publications()
            })
            .await??;
        if entries.is_empty() {
            return Ok(0);
        }

        let db_open_session_id: Option<String> = self
            .with_read_tx(|tx| {
                Box::pin(async move {
                    let BackendConn::Sqlite(conn) = tx else {
                        unreachable!("local orphan sweep requires LocalSqlite profile");
                    };
                    let val: Option<String> = sqlx::query_scalar(
                        "SELECT open_session_id FROM schema_meta WHERE singleton_id = 1",
                    )
                    .fetch_optional(&mut **conn)
                    .await
                    .map_err(|err| {
                        internal_not_committed("sqlite_read_open_session_id", err.to_string())
                    })?
                    .flatten();
                    Ok(val)
                })
            })
            .await?;

        let mut by_space: HashMap<SpaceId, Vec<(String, Option<String>)>> = HashMap::new();
        for (space_id, pub_id, marker_session) in entries {
            by_space
                .entry(space_id)
                .or_default()
                .push((pub_id, marker_session));
        }

        let mut to_delete: Vec<(SpaceId, String)> = Vec::new();
        let mut to_clear_markers: Vec<(SpaceId, String)> = Vec::new();
        for (space_id, pubs) in by_space {
            for chunk in pubs.chunks(512) {
                let space_chk = space_id.clone();
                let chunk_vec: Vec<String> =
                    chunk.iter().map(|(pub_id, _)| pub_id.clone()).collect();
                let present: HashSet<String> = self
                    .with_read_tx(|tx| {
                        Box::pin(async move {
                            let BackendConn::Sqlite(conn) = tx else {
                                unreachable!("local orphan sweep requires LocalSqlite profile");
                            };
                            let encoded = serde_json::to_string(&chunk_vec).map_err(|err| {
                                internal_not_committed(
                                    "sqlite_encode_orphan_pub_batch",
                                    err.to_string(),
                                )
                            })?;
                            let rows: Vec<String> = sqlx::query_scalar(
                                "SELECT publication_id FROM blob_publications
                                 WHERE space_id = ?1
                                   AND state <> 'retired'
                                   AND publication_id IN (SELECT value FROM json_each(?2))",
                            )
                            .bind(space_chk.as_str())
                            .bind(encoded)
                            .fetch_all(&mut **conn)
                            .await
                            .map_err(|err| {
                                internal_not_committed(
                                    "sqlite_batch_orphan_publications",
                                    err.to_string(),
                                )
                            })?;
                            Ok(rows.into_iter().collect())
                        })
                    })
                    .await?;
                for (pub_id, marker_session) in chunk {
                    if present.contains(pub_id) {
                        to_clear_markers.push((space_id.clone(), pub_id.clone()));
                    } else if db_open_session_id.is_some()
                        && marker_session.as_deref() == db_open_session_id.as_deref()
                    {
                        to_delete.push((space_id.clone(), pub_id.clone()));
                    }
                }
            }
        }

        if to_delete.is_empty() && to_clear_markers.is_empty() {
            return Ok(0);
        }

        let local_del = Arc::clone(local);
        self.run_local_cas_blocking("local_cas_orphan_delete_join", move || {
            // Rotating the session would make a failed orphan look foreign on
            // the next open. Keep its marker until the shard unlink is durable.
            let removed = to_delete.len();
            for (space_id, pub_id) in &to_delete {
                local_del.delete_physical_file(space_id, pub_id)?;
            }
            to_clear_markers.extend(to_delete);
            local_del.clear_inflight_markers(&to_clear_markers, true)?;
            Ok(removed)
        })
        .await?
    }

    /// Rotates `schema_meta.open_session_id` on `LocalSqlite` startup AFTER
    /// orphan GC finishes and installs the new session token on `LocalBlobStore`.
    pub(crate) async fn rotate_local_open_session_id(&self) -> Result<(), PortError> {
        let BlobBackendDriver::Local(local) = &self.inner.blobs else {
            return Ok(());
        };
        if !self.is_local_sqlite() {
            return Ok(());
        }
        let next_session = new_prefixed_hex_id("ocs_")?;
        let persist_session = next_session.clone();
        self.with_write_tx(|tx| {
            Box::pin(async move {
                let BackendConn::Sqlite(conn) = tx else {
                    unreachable!("rotate_local_open_session_id requires SQLite");
                };
                sqlx::query("UPDATE schema_meta SET open_session_id = ?1 WHERE singleton_id = 1")
                    .bind(&persist_session)
                    .execute(&mut **conn)
                    .await
                    .map_err(|err| {
                        internal_not_committed("sqlite_rotate_open_session_id", err.to_string())
                    })?;
                Ok(())
            })
        })
        .await?;
        local.set_open_session_id(next_session);
        Ok(())
    }

    /// Best-effort clears crash-intent markers for local CAS publications whose
    /// SQLite transaction committed cleanly.
    pub(crate) async fn clear_local_inflight_markers_async(
        &self,
        publications: Vec<(SpaceId, String)>,
    ) {
        if publications.is_empty() {
            return;
        }
        let BlobBackendDriver::Local(local) = &self.inner.blobs else {
            return;
        };
        let local_clear = Arc::clone(local);
        let _ = self
            .run_local_cas_blocking("local_cas_clear_inflight_join", move || {
                if let Err(err) = local_clear.clear_inflight_markers(&publications, false) {
                    tracing::warn!(?err, "local CAS inflight marker cleanup skipped");
                }
            })
            .await;
    }

    /// Immediately unlinks newly published local CAS `<pub_id>.zst` files after a
    /// guaranteed SQL rollback (e.g. Wave A/B failure or late credential revocation).
    /// Safe without locks because each fresh `publication_id` was minted solely for
    /// this rolled-back batch and never committed to `blob_publications`.
    pub(crate) async fn unlink_uncommitted_local_publications_async(
        &self,
        publications: Vec<(SpaceId, String)>,
    ) {
        if publications.is_empty() {
            return;
        }
        let BlobBackendDriver::Local(local) = &self.inner.blobs else {
            return;
        };
        let local_del = Arc::clone(local);
        let _ = self
            .run_local_cas_blocking("local_cas_rollback_unlink_join", move || {
                let mut cleared = Vec::with_capacity(publications.len());
                for (space_id, pub_id) in publications {
                    match local_del.delete_physical_file(&space_id, &pub_id) {
                        Ok(()) => cleared.push((space_id, pub_id)),
                        Err(err) => {
                            tracing::warn!(
                                space_id = space_id.as_str(),
                                publication_id = pub_id.as_str(),
                                ?err,
                                "uncommitted local CAS rollback unlink skipped"
                            );
                        }
                    }
                }
                if let Err(err) = local_del.clear_inflight_markers(&cleared, false) {
                    tracing::warn!(
                        ?err,
                        "uncommitted local CAS inflight marker cleanup skipped"
                    );
                }
            })
            .await;
    }

    #[cfg(feature = "test-support")]
    pub async fn sweep_local_cas_orphans_for_test(&self) -> Result<usize, PortError> {
        self.sweep_local_cas_orphans_on_startup().await
    }

    #[cfg(feature = "test-support")]
    pub async fn blob_publication_physically_removed_for_test(
        &self,
        space_id: &SpaceId,
        publication_id: &str,
        digest: ContentDigest,
        raw_size: u64,
    ) -> Result<bool, PortError> {
        let space_cl = space_id.clone();
        let pub_cl = publication_id.to_owned();
        let uses_s3 = self.uses_s3_blobs();
        let (state, part_count, completed, pending, s3_parts) = self
            .with_read_tx(|tx| {
                Box::pin(async move {
                    let pub_row: Option<(String, i64)> = match tx {
                        BackendConn::Sqlite(conn) => sqlx::query_as(
                            "SELECT state, part_count FROM blob_publications
                             WHERE space_id = ?1 AND publication_id = ?2",
                        )
                        .bind(space_cl.as_str())
                        .bind(&pub_cl)
                        .fetch_optional(&mut **conn)
                        .await
                        .map_err(|err| {
                            internal_not_committed("test_blob_pub_state", err.to_string())
                        })?,
                        BackendConn::Postgres(conn) => sqlx::query_as(
                            "SELECT state, part_count::BIGINT FROM blob_publications
                             WHERE space_id = $1 AND publication_id = $2",
                        )
                        .bind(space_cl.as_str())
                        .bind(&pub_cl)
                        .fetch_optional(&mut **conn)
                        .await
                        .map_err(|err| {
                            internal_not_committed("test_blob_pub_state", err.to_string())
                        })?,
                    };
                    let Some((state, part_count)) = pub_row else {
                        return Ok((None, 0, 0_i64, 0_i64, Vec::new()));
                    };
                    let (completed, pending): (i64, i64) = match tx {
                        BackendConn::Sqlite(conn) => sqlx::query_as(
                            "SELECT
                                COALESCE(SUM(CASE WHEN r.status = 'completed' THEN 1 ELSE 0 END), 0),
                                COALESCE(SUM(CASE WHEN r.status <> 'completed' THEN 1 ELSE 0 END), 0)
                             FROM blob_retirements r
                             JOIN blob_retirement_targets t
                               ON t.space_id = r.space_id AND t.retirement_id = r.retirement_id
                             WHERE t.space_id = ?1 AND t.publication_id = ?2",
                        )
                        .bind(space_cl.as_str())
                        .bind(&pub_cl)
                        .fetch_one(&mut **conn)
                        .await
                        .map_err(|err| {
                            internal_not_committed("test_blob_ret_counts", err.to_string())
                        })?,
                        BackendConn::Postgres(conn) => sqlx::query_as(
                            "SELECT
                                COALESCE(SUM(CASE WHEN r.status = 'completed' THEN 1 ELSE 0 END), 0)::BIGINT,
                                COALESCE(SUM(CASE WHEN r.status <> 'completed' THEN 1 ELSE 0 END), 0)::BIGINT
                             FROM blob_retirements r
                             JOIN blob_retirement_targets t
                               ON t.space_id = r.space_id AND t.retirement_id = r.retirement_id
                             WHERE t.space_id = $1 AND t.publication_id = $2",
                        )
                        .bind(space_cl.as_str())
                        .bind(&pub_cl)
                        .fetch_one(&mut **conn)
                        .await
                        .map_err(|err| {
                            internal_not_committed("test_blob_ret_counts", err.to_string())
                        })?,
                    };
                    let parts = if uses_s3 && part_count > 0 {
                        load_s3_manifest_parts_tx(
                            tx,
                            &space_cl,
                            &pub_cl,
                            part_count as u32,
                            |part, _| part,
                        )
                        .await?
                    } else {
                        Vec::new()
                    };
                    Ok((Some(state), part_count, completed, pending, parts))
                })
            })
            .await?;
        if state.as_deref() != Some("retired") || completed < 1 || pending != 0 {
            return Ok(false);
        }
        match &self.inner.blobs {
            BlobBackendDriver::Local(local) => {
                let outcome = FastLocalBlobReadPlan::new(
                    Arc::clone(local),
                    space_id.clone(),
                    publication_id.to_owned(),
                    digest,
                    raw_size,
                )
                .read_verified_or_not_found_async()
                .await?;
                Ok(matches!(outcome, LocalBlobReadOutcome::NotFound(_)))
            }
            BlobBackendDriver::S3(s3) => {
                if part_count == 0 || s3_parts.is_empty() {
                    return Ok(false);
                }
                let outcome = s3
                    .read_verified_chunked_or_missing(digest, raw_size, &s3_parts)
                    .await?;
                Ok(matches!(
                    outcome,
                    s3::S3BlobReadOutcome::MissingOrRetired { .. }
                ))
            }
        }
    }

    #[cfg(feature = "test-support")]
    pub async fn active_blob_publication_id_for_test(
        &self,
        space_id: &SpaceId,
        digest: ContentDigest,
    ) -> Result<Option<String>, PortError> {
        let space_cl = space_id.clone();
        self.with_read_tx(|tx| {
            Box::pin(async move {
                let row: Option<Option<String>> = match tx {
                    BackendConn::Sqlite(conn) => sqlx::query_scalar(
                        "SELECT current_publication_id FROM blob_catalog
                         WHERE space_id = ?1 AND content_blake3 = ?2",
                    )
                    .bind(space_cl.as_str())
                    .bind(digest.as_bytes().as_slice())
                    .fetch_optional(&mut **conn)
                    .await
                    .map_err(|err| {
                        internal_not_committed("test_blob_pub_lookup", err.to_string())
                    })?,
                    BackendConn::Postgres(conn) => sqlx::query_scalar(
                        "SELECT current_publication_id FROM blob_catalog
                         WHERE space_id = $1 AND content_blake3 = $2",
                    )
                    .bind(space_cl.as_str())
                    .bind(digest.as_bytes().as_slice())
                    .fetch_optional(&mut **conn)
                    .await
                    .map_err(|err| {
                        internal_not_committed("test_blob_pub_lookup", err.to_string())
                    })?,
                };
                Ok(row.flatten())
            })
        })
        .await
    }

    /// Resolves a local CAS read outcome, distinguishing a concurrent Purge/GC retirement
    /// (`ResourceNotFound`) from an unexpectedly missing file on an active publication (fail closed).
    pub(crate) async fn resolve_local_read_outcome(
        &self,
        space_id: &SpaceId,
        publication_id: &str,
        outcome: LocalBlobReadOutcome,
        budget: Option<&CallBudget>,
    ) -> Result<Vec<u8>, PortError> {
        match outcome {
            LocalBlobReadOutcome::Bytes(bytes) => Ok(bytes),
            LocalBlobReadOutcome::NotFound(detail) => {
                let space_cl = space_id.clone();
                let pub_cl = publication_id.to_owned();
                let still_active: bool = self
                    .with_read_tx_budget(budget, |tx| {
                        Box::pin(async move {
                            let found: Option<i64> = match tx {
                                BackendConn::Sqlite(conn) => sqlx::query_scalar(
                                    "SELECT 1 FROM blob_publications
                                     WHERE space_id = ?1 AND publication_id = ?2 AND state = 'active'
                                     LIMIT 1",
                                )
                                .bind(space_cl.as_str())
                                .bind(&pub_cl)
                                .fetch_optional(&mut **conn)
                                .await
                                .map_err(|err| {
                                    internal_not_committed("sqlite_recheck_blob_pub", err.to_string())
                                })?,
                                BackendConn::Postgres(_) => {
                                    return Err(internal_not_committed(
                                        "local_cas_on_postgres",
                                        "local CAS read recheck is unsupported on PostgreSQL",
                                    ));
                                }
                            };
                            Ok(found.is_some())
                        })
                    })
                    .await?;
                if still_active {
                    Err(internal_not_committed("local_cas_read_stat", detail))
                } else {
                    Err(DomainError::ResourceNotFound.into())
                }
            }
        }
    }

    /// Resolves an S3 CAS read outcome, symmetrically distinguishing concurrent Purge/GC
    /// retirement (`ResourceNotFound`) from corruption on an active publication (fail closed).
    pub(crate) async fn resolve_s3_read_outcome(
        &self,
        space_id: &SpaceId,
        publication_id: &str,
        outcome: s3::S3BlobReadOutcome,
        budget: Option<&CallBudget>,
    ) -> Result<Vec<u8>, PortError> {
        match outcome {
            s3::S3BlobReadOutcome::Bytes(bytes) => Ok(bytes),
            s3::S3BlobReadOutcome::MissingOrRetired { code, detail } => {
                let space_cl = space_id.clone();
                let pub_cl = publication_id.to_owned();
                let still_active: bool = self
                    .with_read_tx_budget(budget, |tx| {
                        Box::pin(async move {
                            let found: Option<i64> = match tx {
                                BackendConn::Sqlite(conn) => sqlx::query_scalar(
                                    "SELECT 1 FROM blob_publications
                                     WHERE space_id = ?1 AND publication_id = ?2 AND state = 'active'
                                     LIMIT 1",
                                )
                                .bind(space_cl.as_str())
                                .bind(&pub_cl)
                                .fetch_optional(&mut **conn)
                                .await
                                .map_err(|err| {
                                    internal_not_committed(
                                        "sqlite_recheck_s3_blob_pub",
                                        err.to_string(),
                                    )
                                })?,
                                BackendConn::Postgres(conn) => sqlx::query_scalar(
                                    "SELECT 1::BIGINT FROM blob_publications
                                     WHERE space_id = $1 AND publication_id = $2 AND state = 'active'
                                     LIMIT 1",
                                )
                                .bind(space_cl.as_str())
                                .bind(&pub_cl)
                                .fetch_optional(&mut **conn)
                                .await
                                .map_err(|err| {
                                    crate::runtime::pg_read_error("pg_recheck_s3_blob_pub", err)
                                })?,
                            };
                            Ok(found.is_some())
                        })
                    })
                    .await?;
                if still_active {
                    Err(internal_not_committed(code, detail))
                } else {
                    Err(DomainError::ResourceNotFound.into())
                }
            }
        }
    }

    /// Wave A0 + A1: materializes unique `.staging/*.part` files and flushes `fdatasync` / `F_FULLFSYNC`
    /// in parallel without publishing into `blobs/`.
    pub(crate) async fn prepare_and_sync_local_stagings_async(
        &self,
        pending_stagings: Vec<DeferredLocalStaging>,
    ) -> Result<Vec<PreparedLocalStagingEntry>, PortError> {
        if pending_stagings.is_empty() {
            return Ok(Vec::new());
        }

        let mut preopened = Vec::with_capacity(pending_stagings.len());
        let mut remaining = Vec::new();
        for item in pending_stagings {
            if let Some(pre) = item.take_presynced() {
                preopened.push(pre);
            } else {
                remaining.push(item);
            }
        }

        // A bulk command can contain thousands of files. Close each window
        // after fdatasync while retaining the pinned directories and cleanup
        // guards. Publication still starts only after the entire batch syncs.
        const OPEN_WINDOW: usize = 128;
        let mut unique = DeferredLocalStaging::dedup_unique(remaining);
        if unique.len() + preopened.len() <= OPEN_WINDOW {
            return self.sync_staging_window(unique, preopened).await;
        }

        let mut synced = self.sync_staging_window(Vec::new(), preopened).await?;
        while !unique.is_empty() {
            let window = unique.split_off(unique.len().saturating_sub(OPEN_WINDOW));
            synced.extend(self.sync_staging_window(window, Vec::new()).await?);
        }
        Ok(synced)
    }

    async fn sync_staging_window(
        &self,
        unique_stagings: Vec<DeferredLocalStaging>,
        preopened: Vec<PreparedLocalStagingEntry>,
    ) -> Result<Vec<PreparedLocalStagingEntry>, PortError> {
        let mut entries = if unique_stagings.is_empty() {
            preopened
        } else if unique_stagings.len() <= 8 {
            let mut opened = self
                .run_local_cas_blocking("local_cas_open_batch_join", move || {
                    DeferredLocalStaging::open_and_write_chunk(unique_stagings)
                })
                .await??;
            opened.extend(preopened);
            opened
        } else {
            let chunk_size = unique_stagings.len().div_ceil(4);
            let mut open_set = tokio::task::JoinSet::new();
            let mut iter = unique_stagings.into_iter();
            loop {
                let chunk: Vec<DeferredLocalStaging> = iter.by_ref().take(chunk_size).collect();
                if chunk.is_empty() {
                    break;
                }
                let guard = acquire_local_cas_read_gate(&self.inner.local_cas_op_gate).await?;
                open_set.spawn_blocking(move || {
                    let _guard = guard;
                    DeferredLocalStaging::open_and_write_chunk(chunk)
                });
            }
            let mut merged = preopened;
            let mut open_err: Option<PortError> = None;
            while let Some(res) = open_set.join_next().await {
                match res {
                    Ok(Ok(part)) => merged.extend(part),
                    Ok(Err(e)) => {
                        if open_err.is_none() {
                            open_err = Some(e);
                        }
                    }
                    Err(je) => {
                        if open_err.is_none() {
                            open_err = Some(internal_not_committed(
                                "local_cas_open_batch_join",
                                je.to_string(),
                            ));
                        }
                    }
                }
            }
            if let Some(err) = open_err {
                drop(merged);
                return Err(err);
            }
            merged
        };

        let open_count = entries.iter().filter(|e| e.temp_file.is_some()).count();
        if open_count == 0 {
            return Ok(entries);
        }

        if open_count == 1 {
            let synced = self
                .run_local_cas_blocking(
                    "local_cas_publish_join",
                    move || -> Result<_, PortError> {
                        for entry in &mut entries {
                            if let Some(tf) = &mut entry.temp_file {
                                tf.sync_data_only()?;
                            }
                        }
                        Ok(entries)
                    },
                )
                .await??;
            return Ok(synced);
        }

        // Step A1: parallel `fdatasync` across all open `.part` files so ext4 JBD2 coalesces them into 1 commit!
        let mut passthrough = Vec::new();
        let mut join_set = tokio::task::JoinSet::new();
        for mut entry in entries {
            if entry.temp_file.is_some() {
                let guard = acquire_local_cas_read_gate(&self.inner.local_cas_op_gate).await?;
                join_set.spawn_blocking(move || {
                    let _guard = guard;
                    if let Some(tf) = &mut entry.temp_file {
                        tf.sync_data_only()?;
                    }
                    Ok::<_, PortError>(entry)
                });
            } else {
                passthrough.push(entry);
            }
        }

        let mut synced_entries = passthrough;
        let mut first_err: Option<PortError> = None;
        while let Some(res) = join_set.join_next().await {
            match res {
                Ok(Ok(entry)) => synced_entries.push(entry),
                Ok(Err(err)) => {
                    if first_err.is_none() {
                        first_err = Some(err);
                    }
                }
                Err(join_err) => {
                    if first_err.is_none() {
                        first_err = Some(internal_not_committed(
                            "local_cas_publish_join",
                            join_err.to_string(),
                        ));
                    }
                }
            }
        }
        if let Some(err) = first_err {
            drop(synced_entries);
            return Err(err);
        }

        Ok(synced_entries)
    }

    /// Wave A2. The caller has already discarded reused tickets and taken
    /// each retained staging descriptor exactly once across all ticket clones.
    async fn publish_synced_local_entries_async(
        &self,
        synced_entries: Vec<PreparedLocalStagingEntry>,
    ) -> Result<(PendingDirSyncs, Vec<(SpaceId, String)>), PortError> {
        fn publish_chunk(
            files: Vec<local::DeferredLocalTempFile>,
        ) -> (Vec<(SpaceId, String)>, Option<PortError>) {
            let mut published = Vec::with_capacity(files.len());
            for file in files {
                match file.publish_into_place() {
                    Ok(id) => published.push(id),
                    Err(error) => return (published, Some(error)),
                }
            }
            (published, None)
        }

        let mut dirs = PendingDirSyncs::default();
        let mut files = Vec::with_capacity(synced_entries.len());
        for entry in synced_entries {
            dirs.merge(&entry.item_dirs);
            if let Some(file) = entry.temp_file {
                files.push(file);
            }
        }
        let (published, failure) = if files.len() <= 8 {
            self.run_local_cas_blocking("local_cas_publish_batch_join", move || {
                publish_chunk(files)
            })
            .await?
        } else {
            // Reserve the shutdown gate before any chunks can publish. Drain
            // every chunk before cleaning up the batch's partial successes.
            let gate = Arc::new(acquire_local_cas_read_gate(&self.inner.local_cas_op_gate).await?);
            let mut work = tokio::task::JoinSet::new();
            let mut published = Vec::with_capacity(files.len());
            let chunk_size = files.len().div_ceil(16);
            let mut files = files.into_iter();
            while !files.as_slice().is_empty() {
                let chunk = files.by_ref().take(chunk_size).collect();
                let guard = Arc::clone(&gate);
                work.spawn_blocking(move || {
                    let _guard = guard;
                    publish_chunk(chunk)
                });
            }
            let mut failure = None;
            while let Some(result) = work.join_next().await {
                match result {
                    Ok((done, error)) => {
                        published.extend(done);
                        failure = failure.or(error);
                    }
                    Err(error) => {
                        failure.get_or_insert_with(|| {
                            internal_not_committed(
                                "local_cas_publish_batch_join",
                                error.to_string(),
                            )
                        });
                    }
                }
            }
            (published, failure)
        };
        if let Some(error) = failure {
            self.unlink_uncommitted_local_publications_async(published)
                .await;
            return Err(error);
        }
        Ok((dirs, published))
    }

    /// Sequential Wave A0 + A1 + A2 helper used by async `execute_batch_on_conn`.
    pub(crate) async fn publish_deferred_local_tickets_async(
        &self,
        tickets: &[StagedBlobTicket],
    ) -> Result<(PendingDirSyncs, Vec<(SpaceId, String)>), PortError> {
        let mut pending_stagings = Vec::new();
        let mut to_discard = Vec::new();
        for ticket in tickets {
            if ticket.is_local_reused() {
                if let Some(deferred) = ticket.take_deferred_local_staging()
                    && let Some(pre) = deferred.take_presynced()
                    && let Some(tf) = pre.temp_file
                {
                    to_discard.push(tf);
                }
                continue;
            }
            if let Some(deferred) = ticket.take_deferred_local_staging() {
                pending_stagings.push(deferred);
            }
        }
        if !to_discard.is_empty() {
            self.run_local_cas_blocking("local_cas_discard_reused_join", move || drop(to_discard))
                .await?;
        }
        if pending_stagings.is_empty() {
            return Ok((PendingDirSyncs::default(), Vec::new()));
        }
        let synced = self
            .prepare_and_sync_local_stagings_async(pending_stagings)
            .await?;
        self.publish_synced_local_entries_async(synced).await
    }

    /// Attempts to prepare a verified local CAS read inside an already-open read transaction
    /// without checking out a second pool connection.
    pub(crate) async fn try_prepare_local_blob_read_in_tx(
        &self,
        tx: &mut BackendConn<'_>,
        space_id: &SpaceId,
        digest: ContentDigest,
    ) -> Result<Option<FastLocalBlobReadPlan>, PortError> {
        let BlobBackendDriver::Local(local) = &self.inner.blobs else {
            return Ok(None);
        };
        let meta = load_active_blob_meta_tx(tx, space_id, digest).await?;
        let publication_id = meta.publication_id.ok_or_else(|| {
            internal_not_committed(
                "missing_local_publication_id",
                "active local blob missing current_publication_id",
            )
        })?;
        Ok(Some(FastLocalBlobReadPlan::new(
            Arc::clone(local),
            space_id.clone(),
            publication_id,
            digest,
            meta.raw_size,
        )))
    }

    /// Stages a prepared CAS payload durably before metadata commit, honoring Space epoch & admission.
    /// Keep the ticket until the writer takes ownership. Releasing the last copy
    /// schedules cleanup of an unbound private S3 upload or releases the GC pin
    /// on a reused S3 publication.
    pub async fn stage_blob(
        &self,
        scope: &HistoryScope,
        active_epoch: LeaseEpoch,
        prepared: &PreparedBlobSource,
    ) -> Result<StagedBlobTicket, PortError> {
        self.inner
            .check_writer_epoch(&scope.space_id, active_epoch)?;
        if prepared.codec != self.blob_codec() {
            return Err(internal_not_committed(
                "blob_codec_mismatch",
                "PreparedBlobSource codec does not match store backend",
            ));
        }

        match &self.inner.blobs {
            BlobBackendDriver::Local(local) => {
                self.stage_local_blob(local, scope, active_epoch, prepared)
                    .await
            }
            BlobBackendDriver::S3(s3) => {
                Box::pin(self.stage_owned_s3_blob(s3, scope, active_epoch, prepared, None, None))
                    .await
            }
        }
    }

    #[cfg(feature = "test-support")]
    #[doc(hidden)]
    pub async fn stage_batch_blob_for_test(
        &self,
        scope: &HistoryScope,
        epoch: LeaseEpoch,
        prepared: &PreparedBlobSource,
    ) -> Result<StagedBlobTicket, PortError> {
        self.stage_blob_for_batch(scope, epoch, prepared, None)
            .await
    }
}

#[derive(Clone)]
pub(crate) enum StagingGuard {
    Effect(notarium_core::ports::AuthorityGuard),
    Archive(crate::peers::archive_import::ArchiveCommitAuthority),
}

impl StagingGuard {
    fn check(&self) -> Result<(), PortError> {
        match self {
            Self::Effect(guard) => guard.check(),
            Self::Archive(authority) => authority.check(),
        }
    }
}

impl crate::runtime::CanonicalStore {
    /// Stages a prepared CAS payload for execution inside `WriteBatchActor`, deferring local
    /// publication to the batch's coalesced Wave A before directory `fsync` and SQL `COMMIT`.
    pub(crate) async fn stage_blob_for_batch(
        &self,
        scope: &HistoryScope,
        active_epoch: LeaseEpoch,
        prepared: &PreparedBlobSource,
        effect: Option<&notarium_core::ports::AuthorityGuard>,
    ) -> Result<StagedBlobTicket, PortError> {
        self.stage_blob_for_batch_with_sql_budget(
            scope,
            active_epoch,
            prepared,
            None,
            effect.cloned().map(StagingGuard::Effect),
        )
        .await
    }

    /// A longer transfer deadline must not extend the transactions that
    /// register a publication and confirm each uploaded part.
    pub(crate) async fn stage_blob_for_batch_with_sql_budget(
        &self,
        scope: &HistoryScope,
        active_epoch: LeaseEpoch,
        prepared: &PreparedBlobSource,
        sql_budget: Option<&CallBudget>,
        guard: Option<StagingGuard>,
    ) -> Result<StagedBlobTicket, PortError> {
        if let Some(guard) = &guard {
            guard.check()?;
        }
        self.inner
            .check_writer_epoch(&scope.space_id, active_epoch)?;
        if prepared.codec != self.blob_codec() {
            return Err(internal_not_committed(
                "blob_codec_mismatch",
                "PreparedBlobSource codec does not match store backend",
            ));
        }

        match &self.inner.blobs {
            BlobBackendDriver::Local(local) => {
                let digest = prepared.digest;
                let raw_size = prepared.raw_size;
                let comp_size = prepared.total_compressed_size;
                let frame = Arc::clone(prepared.local_frame.as_ref().ok_or_else(|| {
                    internal_not_committed("missing_local_frame", "local frame not prepared")
                })?);
                let pub_id = new_prefixed_hex_id("pub_")?;
                // Import can drop a whole group before admission. Keep those
                // tickets in memory so only the writer owns temporary files.
                let presync_in_phase1 = comp_size <= 64 * 1024
                    && self
                        .inner
                        .writer_coord
                        .get()
                        .is_some_and(|w| w.active_sqlite_ops_count() >= 32)
                    && crate::runtime::IMPORT_BLOCKING.try_with(|_| ()).is_err();

                let presynced_guard = presync_in_phase1
                    .then(|| local.try_acquire_presynced_slot())
                    .flatten();
                let deferred = if presynced_guard.is_some() {
                    let local_cl = Arc::clone(local);
                    let space_cl = scope.space_id.clone();
                    let pub_cl = pub_id.clone();
                    let frame_cl = Arc::clone(&frame);
                    let (item_dirs, temp_file) = self
                        .run_local_cas_blocking("local_presync_join", move || {
                            local_cl.write_staging_file(
                                &space_cl,
                                &pub_cl,
                                &frame_cl,
                                presynced_guard,
                            )
                        })
                        .await??;
                    DeferredLocalStaging::new_presynced(
                        Arc::clone(local),
                        scope.space_id.clone(),
                        pub_id.clone(),
                        frame,
                        PreparedLocalStagingEntry {
                            item_dirs,
                            temp_file,
                        },
                    )
                } else {
                    DeferredLocalStaging::new(
                        Arc::clone(local),
                        scope.space_id.clone(),
                        pub_id.clone(),
                        frame,
                    )
                };

                Ok(StagedBlobTicket {
                    space_id: scope.space_id.clone(),
                    incarnation: scope.incarnation,
                    epoch: active_epoch,
                    digest,
                    raw_size,
                    compressed_size: comp_size,
                    publication_id: pub_id,
                    codec: BlobCodecTag::LocalZstdV1,
                    discard: None,
                    reuse: None,
                    local_pending_dirs: PendingDirSyncs::default(),
                    deferred_local_publish: Some(Arc::new(std::sync::Mutex::new(Some(deferred)))),
                    local_reused: Arc::new(AtomicBool::new(false)),
                })
            }
            BlobBackendDriver::S3(s3) => {
                Box::pin(self.stage_owned_s3_blob(
                    s3,
                    scope,
                    active_epoch,
                    prepared,
                    sql_budget,
                    guard,
                ))
                .await
            }
        }
    }

    async fn stage_local_blob(
        &self,
        local: &Arc<LocalBlobStore>,
        scope: &HistoryScope,
        active_epoch: LeaseEpoch,
        prepared: &PreparedBlobSource,
    ) -> Result<StagedBlobTicket, PortError> {
        let scope_cl = scope.clone();
        let digest = prepared.digest;
        let raw_size = prepared.raw_size;
        let comp_size = prepared.total_compressed_size;

        // Read-only Space authority + admission check in Phase 1.
        self.with_read_tx(|tx| {
            Box::pin(async move {
                let space_rec = load_space_record(tx, &scope_cl.space_id).await?;
                space_rec.scope.check(&scope_cl)?;
                if space_rec.active_epoch != active_epoch {
                    return Err(DomainError::validation(ValidationReason::InvalidAuthority).into());
                }
                let _ = check_local_catalog_open_read_tx(tx, &scope_cl.space_id, digest).await?;
                Ok(())
            })
        })
        .await?;

        let pub_id = new_prefixed_hex_id("pub_")?;
        let frame = Arc::clone(prepared.local_frame.as_ref().ok_or_else(|| {
            internal_not_committed("missing_local_frame", "local frame not prepared")
        })?);
        let local_cl = Arc::clone(local);
        let space_id_cl = scope.space_id.clone();
        let pub_id_cl = pub_id.clone();
        let pending_dirs = self
            .run_local_cas_blocking("local_cas_stage_join", move || {
                local_cl.stage_physical_file(&space_id_cl, &pub_id_cl, &frame)
            })
            .await??;

        Ok(StagedBlobTicket {
            space_id: scope.space_id.clone(),
            incarnation: scope.incarnation,
            epoch: active_epoch,
            digest,
            raw_size,
            compressed_size: comp_size,
            publication_id: pub_id,
            codec: BlobCodecTag::LocalZstdV1,
            discard: None,
            reuse: None,
            local_pending_dirs: pending_dirs,
            deferred_local_publish: None,
            local_reused: Arc::new(AtomicBool::new(false)),
        })
    }

    async fn stage_owned_s3_blob(
        &self,
        s3: &S3BlobStore,
        scope: &HistoryScope,
        epoch: LeaseEpoch,
        prepared: &PreparedBlobSource,
        sql_budget: Option<&CallBudget>,
        guard: Option<StagingGuard>,
    ) -> Result<StagedBlobTicket, PortError> {
        let publication = new_prefixed_hex_id("pub_")?;
        let discard = Arc::new(PublicationDiscard {
            store: self.clone(),
            pin: self
                .inner
                .reused_publications
                .pin(scope, epoch, &publication),
            armed: AtomicBool::new(false),
            registration_confirmed: AtomicBool::new(false),
            selected_for_bind: AtomicBool::new(false),
        });
        let mut ticket = self
            .stage_s3_publication(s3, prepared, discard.clone(), sql_budget, guard)
            .await?;
        if discard.armed.load(Ordering::Acquire) {
            ticket.discard = Some(discard);
        }
        Ok(ticket)
    }

    pub(crate) fn retirement_handoff(
        &self,
        scope: &HistoryScope,
        epoch: LeaseEpoch,
        ids: Vec<String>,
        first_attempt: Option<retirement_worker::HandoffSender>,
    ) -> RetirementHandoff {
        RetirementHandoff {
            store: self.clone(),
            scope: scope.clone(),
            epoch,
            ids,
            first_attempt,
            sweep_slot: None,
        }
    }

    async fn stage_s3_publication(
        &self,
        s3: &S3BlobStore,
        prepared: &PreparedBlobSource,
        discard: Arc<PublicationDiscard>,
        sql_budget: Option<&CallBudget>,
        guard: Option<StagingGuard>,
    ) -> Result<StagedBlobTicket, PortError> {
        let (scope, active_epoch, pub_id) = discard.pin.key.clone();
        if let Some(guard) = &guard {
            guard.check()?;
        }
        s3.verify_runtime_bucket_mode().await?;
        if let Some(guard) = &guard {
            guard.check()?;
        }

        let scope_cl = scope.clone();
        let prepared_cl = prepared.clone();
        let pub_id_cl = pub_id.clone();
        let app_prefix = s3.application_prefix().to_owned();
        let reused = self.inner.reused_publications.clone();

        // Step 1: Under Space lock + active_epoch, either reuse an Active publication OR durably
        // register the Staging publication and ALL part keys BEFORE sending any HTTP PUT!
        let inner_reg = Arc::clone(&self.inner);
        let reg_guard = guard.clone();
        let registering = discard.clone();
        let registration = self.with_write_tx_for_space(Some(scope.space_id.clone()), |tx| {
            Box::pin(async move {
                lock_and_check_space_tx(&inner_reg, tx, &scope_cl, active_epoch).await?;
                if let Some(guard) = &reg_guard {
                    guard.check()?;
                }
                let registration = register_s3_staging_or_reuse_tx(
                    tx,
                    &scope_cl,
                    active_epoch,
                    &prepared_cl,
                    &pub_id_cl,
                    &app_prefix,
                    &reused,
                )
                .await?;
                if matches!(registration, S3StageRegistration::NewStaging { .. }) {
                    record_publication_discard_tx(tx, &scope_cl, active_epoch, &pub_id_cl).await?;
                    // Arm before COMMIT to cover a lost acknowledgement. Earlier
                    // cancellation (e.g. waiting for the Space lock) owns no work.
                    registering.armed.store(true, Ordering::Release);
                }
                Ok(registration)
            })
        });
        let registration = run_blob_io_with_budget(sql_budget, registration).await?;
        discard
            .registration_confirmed
            .store(true, Ordering::Release);

        let registered_parts = match registration {
            S3StageRegistration::ReusedActive {
                publication_id,
                pin,
            } => {
                return Ok(StagedBlobTicket {
                    space_id: scope.space_id.clone(),
                    incarnation: scope.incarnation,
                    epoch: active_epoch,
                    digest: prepared.digest,
                    raw_size: prepared.raw_size,
                    compressed_size: prepared.total_compressed_size,
                    publication_id,
                    codec: BlobCodecTag::S3ChunkedV1,
                    discard: None,
                    reuse: Some(pin),
                    local_pending_dirs: PendingDirSyncs::default(),
                    deferred_local_publish: None,
                    local_reused: Arc::new(AtomicBool::new(false)),
                });
            }
            S3StageRegistration::NewStaging { parts } => parts,
        };

        // Step 2: Upload each registered part via `If-None-Match: *` and record upload_confirmed.
        for (part, physical_key) in prepared.s3_parts.iter().zip(registered_parts.iter()) {
            if let Some(guard) = &guard {
                guard.check()?;
            }
            let observed_vid = s3
                .put_part_if_absent_or_reconcile(physical_key, part)
                .await?;

            let scope_part = scope.clone();
            let pub_part = pub_id.clone();
            let part_idx = part.part_index;
            let digest = prepared.digest;
            let inner_part = Arc::clone(&self.inner);
            let part_guard = guard.clone();
            let confirmation = self.with_write_tx_for_space(Some(scope.space_id.clone()), |tx| {
                Box::pin(async move {
                    lock_and_check_space_tx(&inner_part, tx, &scope_part, active_epoch).await?;
                    if let Some(guard) = &part_guard {
                        guard.check()?;
                    }
                    confirm_s3_part_uploaded_tx(
                        tx,
                        &scope_part.space_id,
                        active_epoch,
                        digest,
                        &pub_part,
                        part_idx,
                        observed_vid.as_deref(),
                    )
                    .await
                })
            });
            run_blob_io_with_budget(sql_budget, confirmation).await?;
        }

        Ok(StagedBlobTicket {
            space_id: scope.space_id.clone(),
            incarnation: scope.incarnation,
            epoch: active_epoch,
            digest: prepared.digest,
            raw_size: prepared.raw_size,
            compressed_size: prepared.total_compressed_size,
            publication_id: pub_id,
            codec: BlobCodecTag::S3ChunkedV1,
            discard: None,
            reuse: None,
            local_pending_dirs: PendingDirSyncs::default(),
            deferred_local_publish: None,
            local_reused: Arc::new(AtomicBool::new(false)),
        })
    }

    /// Reads and cryptographically verifies a canonical blob (`length` + bounded Zstd + `BLAKE3`).
    pub async fn read_verified_blob(
        &self,
        scope: &HistoryScope,
        digest: ContentDigest,
    ) -> Result<Vec<u8>, PortError> {
        self.read_verified_blob_with_budget(scope, digest, None)
            .await
    }

    pub(crate) async fn read_verified_blob_with_budget(
        &self,
        scope: &HistoryScope,
        digest: ContentDigest,
        budget: Option<&CallBudget>,
    ) -> Result<Vec<u8>, PortError> {
        self.read_verified_blob_bounded(scope, digest, budget, MAX_BLOB_DECODE_BYTES)
            .await
    }

    pub(crate) async fn read_verified_blob_bounded(
        &self,
        scope: &HistoryScope,
        digest: ContentDigest,
        budget: Option<&CallBudget>,
        max_raw_bytes: u64,
    ) -> Result<Vec<u8>, PortError> {
        let cap = max_raw_bytes.min(MAX_BLOB_DECODE_BYTES);
        let deadline = budget
            .map(|b| crate::runtime::deadline_after(tokio::time::Instant::now(), b.remaining));
        let remaining_budget = || -> Result<Option<CallBudget>, PortError> {
            match (budget, deadline) {
                (Some(b), Some(dl)) => {
                    if b.cancellation.is_cancelled() {
                        return Err(crate::codec::cancelled_not_committed(
                            "blob_read_cancelled",
                            "blob read cancelled",
                        ));
                    }
                    let now = tokio::time::Instant::now();
                    if now >= dl {
                        return Err(crate::codec::deadline_not_committed(
                            "blob_read_deadline",
                            "blob read deadline exceeded",
                        ));
                    }
                    let mut next = b.clone();
                    next.remaining = dl.saturating_duration_since(now);
                    Ok(Some(next))
                }
                _ => Ok(None),
            }
        };
        match &self.inner.blobs {
            BlobBackendDriver::Local(local) => {
                let scope_cl = scope.clone();
                let step_budget = remaining_budget()?;
                let meta = self
                    .with_read_tx_budget(step_budget.as_ref(), |tx| {
                        Box::pin(async move {
                            let space_rec = load_space_record(tx, &scope_cl.space_id).await?;
                            space_rec.scope.check(&scope_cl)?;
                            load_active_blob_meta_tx(tx, &scope_cl.space_id, digest).await
                        })
                    })
                    .await?;
                if meta.raw_size > cap {
                    return Err(DomainError::validation(ValidationReason::BudgetExceeded).into());
                }
                let pub_id = meta.publication_id.ok_or_else(|| {
                    internal_not_committed(
                        "missing_local_publication_id",
                        "active local blob missing current_publication_id",
                    )
                })?;
                let local_fut = FastLocalBlobReadPlan::new(
                    Arc::clone(local),
                    scope.space_id.clone(),
                    pub_id.clone(),
                    digest,
                    meta.raw_size,
                )
                .read_verified_or_not_found_async();
                let io_budget = remaining_budget()?;
                let outcome = run_blob_io_with_budget(io_budget.as_ref(), local_fut).await?;
                let resolve_budget = remaining_budget()?;
                self.resolve_local_read_outcome(
                    &scope.space_id,
                    &pub_id,
                    outcome,
                    resolve_budget.as_ref(),
                )
                .await
            }
            BlobBackendDriver::S3(s3) => {
                let scope_cl = scope.clone();
                let step_budget = remaining_budget()?;
                let meta_and_parts = self
                    .with_read_tx_budget(step_budget.as_ref(), |tx| {
                        Box::pin(async move {
                            let space_rec = load_space_record(tx, &scope_cl.space_id).await?;
                            space_rec.scope.check(&scope_cl)?;
                            let meta =
                                load_active_blob_meta_tx(tx, &scope_cl.space_id, digest).await?;
                            if meta.raw_size > cap {
                                return Err(DomainError::validation(
                                    ValidationReason::BudgetExceeded,
                                )
                                .into());
                            }
                            let pub_id = meta.publication_id.clone().ok_or_else(|| {
                                internal_not_committed(
                                    "missing_s3_publication_id",
                                    "active S3 blob missing current_publication_id",
                                )
                            })?;
                            let parts = load_s3_manifest_parts_tx(
                                tx,
                                &scope_cl.space_id,
                                &pub_id,
                                meta.part_count,
                                |part, _| part,
                            )
                            .await?;
                            Ok((meta, pub_id, parts))
                        })
                    })
                    .await?;
                let (meta, pub_id, parts) = meta_and_parts;
                let io_budget = remaining_budget()?;
                let outcome = s3
                    .read_verified_chunked_or_missing_with_budget(
                        digest,
                        meta.raw_size,
                        &parts,
                        io_budget.as_ref(),
                    )
                    .await?;
                let resolve_budget = remaining_budget()?;
                self.resolve_s3_read_outcome(
                    &scope.space_id,
                    &pub_id,
                    outcome,
                    resolve_budget.as_ref(),
                )
                .await
            }
        }
    }

    pub(crate) fn uses_s3_blobs(&self) -> bool {
        matches!(self.inner.blobs, BlobBackendDriver::S3(_))
    }

    pub fn s3_bucket_mode(&self) -> Option<crate::config::S3BucketMode> {
        match &self.inner.blobs {
            BlobBackendDriver::S3(s3) => Some(s3.bucket_mode()),
            BlobBackendDriver::Local(_) => None,
        }
    }

    pub(crate) async fn read_prepared_blob_bounded(
        &self,
        space_id: &SpaceId,
        plan: &PreparedBlobRead,
        budget: Option<&CallBudget>,
        max_raw_bytes: u64,
    ) -> Result<Vec<u8>, PortError> {
        let cap = max_raw_bytes.min(MAX_BLOB_DECODE_BYTES);
        if plan.raw_size > cap {
            return Err(DomainError::validation(ValidationReason::BudgetExceeded).into());
        }
        match &self.inner.blobs {
            BlobBackendDriver::Local(local) => {
                let local_fut = FastLocalBlobReadPlan::new(
                    Arc::clone(local),
                    space_id.clone(),
                    plan.publication_id.clone(),
                    plan.digest,
                    plan.raw_size,
                )
                .read_verified_or_not_found_async();
                let outcome = run_blob_io_with_budget(budget, local_fut).await?;
                self.resolve_local_read_outcome(space_id, &plan.publication_id, outcome, budget)
                    .await
            }
            BlobBackendDriver::S3(s3) => {
                let outcome = s3
                    .read_verified_chunked_or_missing_with_budget(
                        plan.digest,
                        plan.raw_size,
                        &plan.s3_parts,
                        budget,
                    )
                    .await?;
                self.resolve_s3_read_outcome(space_id, &plan.publication_id, outcome, budget)
                    .await
            }
        }
    }

    /// Retires zero-ref digests in `scope` (`Purge` or `Gc`), fencing stale PUT/DELETE and preserving shared refs.
    #[cfg(feature = "test-support")]
    pub async fn retire_zero_ref_digests(
        &self,
        scope: &HistoryScope,
        active_epoch: LeaseEpoch,
        digests: &[ContentDigest],
        reason: RetirementReason,
        purge_id: Option<&str>,
    ) -> Result<Vec<String>, PortError> {
        self.inner
            .check_writer_epoch(&scope.space_id, active_epoch)?;
        let mut unique_digests = BTreeSet::new();
        for d in digests {
            unique_digests.insert(*d);
        }
        if unique_digests.is_empty() {
            return Ok(Vec::new());
        }

        self.ensure_blob_backend_ready().await?;

        let scope_cl = scope.clone();
        let purge_opt = purge_id.map(str::to_owned);
        let digests_vec: Vec<ContentDigest> = unique_digests.into_iter().collect();

        // Step 1: Under the Space lock and epoch, seal zero-ref publications into `retiring`
        // and create durable `blob_retirements` + `blob_retirement_targets`.
        let worker = self.clone();
        let (notify, attempted) = tokio::sync::oneshot::channel();
        let (planned_retirements, handoff) = self
            .with_write_tx_for_space(Some(scope.space_id.clone()), |tx| {
                let scope_in = scope_cl.clone();
                let digests_in = digests_vec.clone();
                let purge_in = purge_opt.clone();
                let inner_in = Arc::clone(&worker.inner);
                Box::pin(async move {
                    lock_and_check_space_tx(&inner_in, tx, &scope_in, active_epoch).await?;
                    if reason == RetirementReason::Purge {
                        ensure_no_backup_holds_tx(tx, &scope_in.space_id, reason).await?;
                    }

                    let mut ids = Vec::new();
                    for digest in digests_in {
                        if let Some(ret_id) = initiate_digest_retirement_tx(
                            tx,
                            &scope_in,
                            active_epoch,
                            digest,
                            reason,
                            purge_in.as_deref(),
                        )
                        .await?
                        {
                            ids.push(ret_id);
                        }
                    }
                    let handoff = (reason == RetirementReason::Gc && !ids.is_empty()).then(|| {
                        worker.retirement_handoff(
                            &scope_in,
                            active_epoch,
                            ids.clone(),
                            Some(notify),
                        )
                    });
                    Ok((ids, handoff))
                })
            })
            .await?;

        if let Some(handoff) = handoff {
            drop(handoff);
            retirement_worker::handoff_outcome(attempted).await?;
        } else {
            for ret_id in &planned_retirements {
                self.drive_retirement_to_completion(scope, active_epoch, ret_id)
                    .await?;
            }
        }

        Ok(planned_retirements)
    }

    /// Stop at the same durable boundary as an interrupted chat redaction.
    #[cfg(feature = "test-support")]
    pub async fn seal_retirement_for_test(
        &self,
        scope: &HistoryScope,
        epoch: LeaseEpoch,
        digest: ContentDigest,
    ) -> Result<(), PortError> {
        let scope = scope.clone();
        let inner = Arc::clone(&self.inner);
        self.with_write_tx_for_space(Some(scope.space_id.clone()), move |tx| {
            Box::pin(async move {
                lock_and_check_space_tx(&inner, tx, &scope, epoch).await?;
                initiate_digest_retirement_tx(
                    tx,
                    &scope,
                    epoch,
                    digest,
                    RetirementReason::Gc,
                    None,
                )
                .await?
                .ok_or(DomainError::ResourceNotFound)?;
                Ok(())
            })
        })
        .await
    }

    /// Drives an existing durable `blob_retirements` record (including after restart/takeover) to `completed`.
    pub async fn drive_retirement_to_completion(
        &self,
        scope: &HistoryScope,
        active_epoch: LeaseEpoch,
        retirement_id: &str,
    ) -> Result<(), PortError> {
        #[cfg(test)]
        let _ = INLINE_RETIREMENTS.try_with(|count| count.set(count.get() + 1));
        self.inner
            .check_writer_epoch(&scope.space_id, active_epoch)?;

        let scope_cl = scope.clone();
        let ret_cl = retirement_id.to_owned();
        let inner_ret = Arc::clone(&self.inner);
        let (reason, targets) = self
            .with_write_tx_for_space(Some(scope.space_id.clone()), |tx| {
                let scope_in = scope_cl.clone();
                let ret_in = ret_cl.clone();
                let inner_in = Arc::clone(&inner_ret);
                Box::pin(async move {
                    lock_and_check_space_tx(&inner_in, tx, &scope_in, active_epoch).await?;
                    let result =
                        load_pending_retirement_targets_tx(tx, &scope_in, active_epoch, &ret_in)
                            .await?;
                    if result
                        .1
                        .first()
                        .is_some_and(|part| part.publication_id == ret_in)
                    {
                        const SEAL: &str = "UPDATE blob_publications SET state='retiring'
                            WHERE space_id=$1 AND publication_id=$2 AND state='staging'";
                        match tx {
                            BackendConn::Sqlite(conn) => sqlx::query(SEAL)
                                .bind(scope_in.space_id.as_str())
                                .bind(&ret_in)
                                .execute(&mut **conn)
                                .await
                                .map(|_| ()),
                            BackendConn::Postgres(conn) => sqlx::query(SEAL)
                                .bind(scope_in.space_id.as_str())
                                .bind(&ret_in)
                                .execute(&mut **conn)
                                .await
                                .map(|_| ()),
                        }
                        .map_err(|err| retirement_sql_error("seal_discarded_publication", err))?;
                    } else if !result.1.is_empty() {
                        ensure_no_backup_holds_tx(tx, &scope_in.space_id, result.0).await?;
                    }
                    Ok(result)
                })
            })
            .await?;

        if targets.is_empty() {
            return Ok(());
        }
        self.ensure_blob_backend_ready().await?;
        for target in targets {
            if target.target_completed {
                continue;
            }
            match (&self.inner.blobs, target.codec) {
                (BlobBackendDriver::Local(local), BlobCodecTag::LocalZstdV1) => {
                    // Re-verify zero refs & zero holds before unlinking the physical publication file.
                    let scope_chk = scope.clone();
                    let digest = target.digest;
                    let target_retirement = retirement_id.to_owned();
                    let publication = target.publication_id.clone();
                    let part = target.part_index;
                    let still_pending = self
                        .with_read_tx(|tx| {
                            Box::pin(async move {
                                let space = load_space_record(tx, &scope_chk.space_id).await?;
                                space.scope.check(&scope_chk)?;
                                if space.active_epoch != active_epoch {
                                    return Err(DomainError::validation(
                                        ValidationReason::InvalidAuthority,
                                    )
                                    .into());
                                }
                                let BackendConn::Sqlite(conn) = tx else {
                                    unreachable!("local unlink requires LocalSqlite profile");
                                };
                                let pending: bool = sqlx::query_scalar(PENDING_LOCAL_TARGET_SQL)
                                    .bind(scope_chk.space_id.as_str())
                                    .bind(scope_chk.incarnation.as_bytes().as_slice())
                                    .bind(digest.as_bytes().as_slice())
                                    .bind(target_retirement)
                                    .bind(publication)
                                    .bind(i64::from(part))
                                    .fetch_one(&mut **conn)
                                    .await
                                    .map_err(|err| {
                                        retirement_sql_error("sqlite_pending_local_target", err)
                                    })?;
                                if !pending {
                                    return Ok(false);
                                }
                                ensure_no_backup_holds_tx(tx, &scope_chk.space_id, reason).await?;
                                ensure_zero_reachable_refs_tx(tx, &scope_chk.space_id, digest)
                                    .await?;
                                Ok(true)
                            })
                        })
                        .await?;
                    if !still_pending {
                        continue;
                    }

                    if self.inner.backup_shutdown.is_cancelled() {
                        return Err(unavailable_retryable(
                            "gc_worker_stopped",
                            "storage closed before local CAS unlink",
                            Duration::from_millis(50),
                        ));
                    }
                    let local_cl = Arc::clone(local);
                    let space_del = scope.space_id.clone();
                    let pub_del = target.publication_id.clone();
                    self.run_local_cas_blocking("local_cas_delete_join", move || {
                        local_cl.delete_physical_file(&space_del, &pub_del)
                    })
                    .await??;

                    let scope_done = scope.clone();
                    let ret_done = retirement_id.to_owned();
                    let pub_done = target.publication_id.clone();
                    let part_idx = target.part_index;
                    let inner_done = Arc::clone(&self.inner);
                    self.with_write_tx_for_space(Some(scope.space_id.clone()), |tx| {
                        Box::pin(async move {
                            lock_and_check_space_tx(&inner_done, tx, &scope_done, active_epoch)
                                .await?;
                            mark_retirement_target_completed_tx(
                                tx,
                                &scope_done.space_id,
                                &ret_done,
                                &pub_done,
                                part_idx,
                            )
                            .await
                        })
                    })
                    .await?;
                }
                (BlobBackendDriver::S3(s3), BlobCodecTag::S3ChunkedV1) => {
                    let marker = TerminalMarkerMeta {
                        space_id: scope.space_id.as_str().to_owned(),
                        publication_id: target.publication_id.clone(),
                        part_index: target.part_index,
                        retirement_id: retirement_id.to_owned(),
                        reason,
                    };
                    tokio::select! {
                        biased;
                        () = self.inner.backup_shutdown.cancelled() => {
                            return Err(unavailable_retryable(
                                "gc_worker_stopped",
                                "storage closed during S3 retirement",
                                Duration::from_millis(50),
                            ));
                        }
                        res = s3.execute_target_retirement(
                            self,
                            scope,
                            active_epoch,
                            retirement_id,
                            &target,
                            &marker,
                        ) => res?,
                    }
                }
                _ => {
                    return Err(internal_not_committed(
                        "retirement_backend_mismatch",
                        "retirement target codec does not match active blob backend",
                    ));
                }
            }
        }

        let scope_fin = scope.clone();
        let ret_fin = retirement_id.to_owned();
        let inner_fin = Arc::clone(&self.inner);
        self.with_write_tx_for_space(Some(scope.space_id.clone()), |tx| {
            Box::pin(async move {
                lock_and_check_space_tx(&inner_fin, tx, &scope_fin, active_epoch).await?;
                finalize_retirement_tx(tx, &scope_fin.space_id, &ret_fin).await
            })
        })
        .await
    }
}

enum S3StageRegistration {
    ReusedActive {
        publication_id: String,
        pin: Arc<ReusePin>,
    },
    NewStaging {
        parts: Vec<String>,
    },
}

#[derive(Clone, Debug)]
pub(crate) struct ActiveBlobMeta {
    pub raw_size: u64,
    pub publication_id: Option<String>,
    pub part_count: u32,
}

#[derive(Clone, Debug)]
pub struct S3ManifestPart {
    pub part_index: u32,
    pub raw_size: u64,
    pub compressed_size: u64,
    pub part_blake3: ContentDigest,
    pub physical_key: String,
}

#[derive(Clone, Debug)]
pub struct RetirementTargetRow {
    pub publication_id: String,
    pub part_index: u32,
    pub digest: ContentDigest,
    pub codec: BlobCodecTag,
    pub physical_key: String,
    pub marker_verified: bool,
    pub data_version_ids: Option<Vec<String>>,
    pub versions_deleted: bool,
    pub target_completed: bool,
}

pub(crate) async fn lock_and_check_space_tx(
    inner: &crate::runtime::CanonicalInner,
    tx: &mut BackendConn<'_>,
    scope: &HistoryScope,
    expected_epoch: LeaseEpoch,
) -> Result<crate::SpaceRecord, PortError> {
    inner.check_writer_epoch(&scope.space_id, expected_epoch)?;
    if let BackendConn::Postgres(conn) = tx {
        let locked: Option<i64> =
            sqlx::query_scalar("SELECT active_epoch FROM spaces WHERE space_id = $1 FOR UPDATE")
                .bind(scope.space_id.as_str())
                .fetch_optional(&mut **conn)
                .await
                .map_err(|err| crate::codec::sql_not_committed("pg_lock_space_row", err))?;
        if locked.is_none() {
            return Err(DomainError::ResourceNotFound.into());
        }
    }
    let rec = load_space_record(tx, &scope.space_id).await?;
    rec.scope.check(scope)?;
    if rec.active_epoch != expected_epoch {
        return Err(DomainError::validation(ValidationReason::InvalidAuthority).into());
    }
    inner.check_writer_epoch(&scope.space_id, expected_epoch)?;
    Ok(rec)
}

pub(crate) fn held_retirement() -> PortError {
    unavailable_retryable(
        "backup_hold_active",
        "cannot retire or purge blobs while a backup hold is active",
        Duration::from_millis(100),
    )
}

pub(crate) async fn ensure_no_backup_holds_tx(
    tx: &mut BackendConn<'_>,
    space_id: &SpaceId,
    reason: RetirementReason,
) -> Result<(), PortError> {
    // A privacy mutation revokes export generation immediately. Paired backup
    // holds still protect the cut, and ordinary GC respects both kinds.
    const SQL: &str = "SELECT EXISTS(SELECT 1 FROM backup_holds
        WHERE space_id=$1 AND (scoped_export=0 OR $2))";
    let gc = reason == RetirementReason::Gc;
    let held: bool = match tx {
        BackendConn::Sqlite(conn) => sqlx::query_scalar(SQL)
            .bind(space_id.as_str())
            .bind(gc)
            .fetch_one(&mut **conn)
            .await
            .map_err(|err| crate::codec::sql_not_committed("sqlite_check_backup_holds", err))?,
        BackendConn::Postgres(conn) => sqlx::query_scalar(SQL)
            .bind(space_id.as_str())
            .bind(gc)
            .fetch_one(&mut **conn)
            .await
            .map_err(|err| crate::runtime::pg_read_error("pg_check_backup_holds", err))?,
    };
    if held {
        return Err(held_retirement());
    }
    Ok(())
}

async fn check_local_catalog_open_read_tx(
    tx: &mut BackendConn<'_>,
    space_id: &SpaceId,
    digest: ContentDigest,
) -> Result<Option<String>, PortError> {
    let existing: Option<(String, String, Option<String>)> = match tx {
        BackendConn::Sqlite(conn) => {
            let row = sqlx::query(
                "SELECT admission_state, blob_state, current_publication_id
                 FROM blob_catalog WHERE space_id = ? AND content_blake3 = ?",
            )
            .bind(space_id.as_str())
            .bind(digest.as_bytes().as_slice())
            .fetch_optional(&mut **conn)
            .await
            .map_err(|err| internal_not_committed("sqlite_read_blob_catalog", err.to_string()))?;
            row.map(|r| {
                (
                    r.get("admission_state"),
                    r.get("blob_state"),
                    r.get("current_publication_id"),
                )
            })
        }
        BackendConn::Postgres(conn) => {
            let row = sqlx::query(
                "SELECT admission_state, blob_state, current_publication_id
                 FROM blob_catalog WHERE space_id = $1 AND content_blake3 = $2",
            )
            .bind(space_id.as_str())
            .bind(digest.as_bytes().as_slice())
            .fetch_optional(&mut **conn)
            .await
            .map_err(|err| crate::runtime::pg_read_error("pg_read_blob_catalog", err))?;
            row.map(|r| {
                (
                    r.get("admission_state"),
                    r.get("blob_state"),
                    r.get("current_publication_id"),
                )
            })
        }
    };

    if let Some((admission, state, pub_id)) = existing {
        if admission != "open" {
            return Err(unavailable_retryable(
                "blob_admission_retiring",
                "digest is currently retiring; retry after retirement completes",
                Duration::from_millis(25),
            ));
        }
        if state == "active" {
            return Ok(pub_id);
        }
    }
    Ok(None)
}

async fn ensure_local_catalog_open_tx(
    tx: &mut BackendConn<'_>,
    space_id: &SpaceId,
    digest: ContentDigest,
    raw_size: u64,
    compressed_size: u64,
) -> Result<Option<String>, PortError> {
    let now_ms = now_unix_ms()?;
    let existing: Option<(String, String, Option<String>)> = match tx {
        BackendConn::Sqlite(conn) => {
            let row = sqlx::query(
                "SELECT admission_state, blob_state, current_publication_id
                 FROM blob_catalog WHERE space_id = ? AND content_blake3 = ?",
            )
            .bind(space_id.as_str())
            .bind(digest.as_bytes().as_slice())
            .fetch_optional(&mut **conn)
            .await
            .map_err(|err| internal_not_committed("sqlite_read_blob_catalog", err.to_string()))?;
            row.map(|r| {
                (
                    r.get("admission_state"),
                    r.get("blob_state"),
                    r.get("current_publication_id"),
                )
            })
        }
        BackendConn::Postgres(conn) => {
            let row = sqlx::query(
                "SELECT admission_state, blob_state, current_publication_id
                 FROM blob_catalog WHERE space_id = $1 AND content_blake3 = $2",
            )
            .bind(space_id.as_str())
            .bind(digest.as_bytes().as_slice())
            .fetch_optional(&mut **conn)
            .await
            .map_err(|err| crate::runtime::pg_read_error("pg_read_blob_catalog", err))?;
            row.map(|r| {
                (
                    r.get("admission_state"),
                    r.get("blob_state"),
                    r.get("current_publication_id"),
                )
            })
        }
    };

    if let Some((admission, state, pub_id)) = existing {
        if admission != "open" {
            return Err(unavailable_retryable(
                "blob_admission_retiring",
                "digest is currently retiring; retry after retirement completes",
                Duration::from_millis(25),
            ));
        }
        if state == "active" {
            return Ok(pub_id);
        }
        return Ok(None);
    }

    match tx {
        BackendConn::Sqlite(conn) => {
            sqlx::query(
                "INSERT INTO blob_catalog (
                    space_id, content_blake3, raw_size, compressed_size, ref_count,
                    current_publication_id, admission_state, blob_state, touched_at_ms
                ) VALUES (?, ?, ?, ?, 0, NULL, 'open', 'staging', ?)",
            )
            .bind(space_id.as_str())
            .bind(digest.as_bytes().as_slice())
            .bind(raw_size as i64)
            .bind(compressed_size as i64)
            .bind(now_ms)
            .execute(&mut **conn)
            .await
            .map_err(|err| internal_not_committed("sqlite_insert_blob_catalog", err.to_string()))?;
        }
        BackendConn::Postgres(conn) => {
            sqlx::query(
                "INSERT INTO blob_catalog (
                    space_id, content_blake3, raw_size, compressed_size, ref_count,
                    current_publication_id, admission_state, blob_state, touched_at_ms
                ) VALUES ($1, $2, $3, $4, 0, NULL, 'open', 'staging', $5)",
            )
            .bind(space_id.as_str())
            .bind(digest.as_bytes().as_slice())
            .bind(raw_size as i64)
            .bind(compressed_size as i64)
            .bind(now_ms)
            .execute(&mut **conn)
            .await
            .map_err(|err| internal_not_committed("pg_insert_blob_catalog", err.to_string()))?;
        }
    }
    Ok(None)
}

async fn register_s3_staging_or_reuse_tx(
    tx: &mut BackendConn<'_>,
    scope: &HistoryScope,
    active_epoch: LeaseEpoch,
    prepared: &PreparedBlobSource,
    publication_id: &str,
    app_prefix: &str,
    reused: &Arc<ReusedPublications>,
) -> Result<S3StageRegistration, PortError> {
    let space_id = &scope.space_id;
    let now_ms = now_unix_ms()?;
    let existing = ensure_local_catalog_open_tx(
        tx,
        space_id,
        prepared.digest,
        prepared.raw_size,
        prepared.total_compressed_size,
    )
    .await?;

    if let Some(active_pub_id) = existing {
        const REOPEN_GRACE: &str = "UPDATE blob_catalog SET quarantined_at_ms=NULL
            WHERE space_id=$1 AND content_blake3=$2
              AND quarantined_at_ms IS NOT NULL";
        match tx {
            BackendConn::Sqlite(conn) => sqlx::query(REOPEN_GRACE)
                .bind(space_id.as_str())
                .bind(prepared.digest.as_bytes().as_slice())
                .execute(&mut **conn)
                .await
                .map(|_| ()),
            BackendConn::Postgres(conn) => sqlx::query(REOPEN_GRACE)
                .bind(space_id.as_str())
                .bind(prepared.digest.as_bytes().as_slice())
                .execute(&mut **conn)
                .await
                .map(|_| ()),
        }
        .map_err(|err| internal_not_committed("reset_gc_on_stage_reuse", err.to_string()))?;
        return Ok(S3StageRegistration::ReusedActive {
            pin: reused.pin(scope, active_epoch, &active_pub_id),
            publication_id: active_pub_id,
        });
    }

    let part_count_i32 = i32::try_from(prepared.s3_parts.len())
        .map_err(|_| internal_not_committed("s3_part_count_overflow", "part_count > i32::MAX"))?;
    let epoch_i64 = active_epoch.get() as i64;

    match tx {
        BackendConn::Sqlite(conn) => {
            sqlx::query(
                "INSERT INTO blob_publications (
                    space_id, publication_id, content_blake3, owner_epoch, codec,
                    state, manifest_sealed, part_count, raw_size, compressed_size,
                    created_at_ms, updated_at_ms
                ) VALUES (?, ?, ?, ?, 's3_chunked_v1', 'staging', 1, ?, ?, ?, ?, ?)",
            )
            .bind(space_id.as_str())
            .bind(publication_id)
            .bind(prepared.digest.as_bytes().as_slice())
            .bind(epoch_i64)
            .bind(part_count_i32)
            .bind(prepared.raw_size as i64)
            .bind(prepared.total_compressed_size as i64)
            .bind(now_ms)
            .bind(now_ms)
            .execute(&mut **conn)
            .await
            .map_err(|err| internal_not_committed("sqlite_insert_s3_pub", err.to_string()))?;
        }
        BackendConn::Postgres(conn) => {
            sqlx::query(
                "INSERT INTO blob_publications (
                    space_id, publication_id, content_blake3, owner_epoch, codec,
                    state, manifest_sealed, part_count, raw_size, compressed_size,
                    created_at_ms, updated_at_ms
                ) VALUES ($1, $2, $3, $4, 's3_chunked_v1', 'staging', 1, $5, $6, $7, $8, $8)",
            )
            .bind(space_id.as_str())
            .bind(publication_id)
            .bind(prepared.digest.as_bytes().as_slice())
            .bind(epoch_i64)
            .bind(part_count_i32)
            .bind(prepared.raw_size as i64)
            .bind(prepared.total_compressed_size as i64)
            .bind(now_ms)
            .execute(&mut **conn)
            .await
            .map_err(|err| internal_not_committed("pg_insert_s3_pub", err.to_string()))?;
        }
    }

    let mut keys = Vec::with_capacity(prepared.s3_parts.len());
    for part in &prepared.s3_parts {
        let key = s3_part_key(app_prefix, space_id, publication_id, part.part_index);
        match tx {
            BackendConn::Sqlite(conn) => {
                sqlx::query(
                    "INSERT INTO blob_parts (
                        space_id, publication_id, part_index, raw_size, compressed_size,
                        part_blake3, physical_key, observed_version_id, upload_confirmed
                    ) VALUES (?, ?, ?, ?, ?, ?, ?, NULL, 0)",
                )
                .bind(space_id.as_str())
                .bind(publication_id)
                .bind(part.part_index as i64)
                .bind(part.raw_size as i64)
                .bind(part.compressed.len() as i64)
                .bind(part.part_blake3.as_bytes().as_slice())
                .bind(&key)
                .execute(&mut **conn)
                .await
                .map_err(|err| internal_not_committed("sqlite_insert_s3_part", err.to_string()))?;
            }
            BackendConn::Postgres(conn) => {
                sqlx::query(
                    "INSERT INTO blob_parts (
                        space_id, publication_id, part_index, raw_size, compressed_size,
                        part_blake3, physical_key, observed_version_id, upload_confirmed
                    ) VALUES ($1, $2, $3, $4, $5, $6, $7, NULL, 0)",
                )
                .bind(space_id.as_str())
                .bind(publication_id)
                .bind(part.part_index as i32)
                .bind(part.raw_size as i64)
                .bind(part.compressed.len() as i64)
                .bind(part.part_blake3.as_bytes().as_slice())
                .bind(&key)
                .execute(&mut **conn)
                .await
                .map_err(|err| internal_not_committed("pg_insert_s3_part", err.to_string()))?;
            }
        }
        keys.push(key);
    }

    Ok(S3StageRegistration::NewStaging { parts: keys })
}

async fn confirm_s3_part_uploaded_tx(
    tx: &mut BackendConn<'_>,
    space_id: &SpaceId,
    active_epoch: LeaseEpoch,
    digest: ContentDigest,
    publication_id: &str,
    part_index: u32,
    observed_version_id: Option<&str>,
) -> Result<(), PortError> {
    let epoch_i64 = active_epoch.get() as i64;
    let admission: Option<String> = match tx {
        BackendConn::Sqlite(conn) => sqlx::query_scalar(
            "SELECT admission_state FROM blob_catalog WHERE space_id = ? AND content_blake3 = ?",
        )
        .bind(space_id.as_str())
        .bind(digest.as_bytes().as_slice())
        .fetch_optional(&mut **conn)
        .await
        .map_err(|err| internal_not_committed("sqlite_check_cat_confirm", err.to_string()))?,
        BackendConn::Postgres(conn) => sqlx::query_scalar(
            "SELECT admission_state FROM blob_catalog WHERE space_id = $1 AND content_blake3 = $2",
        )
        .bind(space_id.as_str())
        .bind(digest.as_bytes().as_slice())
        .fetch_optional(&mut **conn)
        .await
        .map_err(|err| internal_not_committed("pg_check_cat_confirm", err.to_string()))?,
    };
    if admission.as_deref() != Some("open") {
        return Err(unavailable_retryable(
            "s3_publication_retiring",
            "digest entered retirement during part upload",
            Duration::from_millis(25),
        ));
    }

    let pub_state: Option<(String, i64)> = match tx {
        BackendConn::Sqlite(conn) => {
            let row = sqlx::query(
                "SELECT state, owner_epoch FROM blob_publications WHERE space_id = ? AND publication_id = ?",
            )
            .bind(space_id.as_str())
            .bind(publication_id)
            .fetch_optional(&mut **conn)
            .await
            .map_err(|err| internal_not_committed("sqlite_check_pub_confirm", err.to_string()))?;
            row.map(|r| (r.get("state"), r.get("owner_epoch")))
        }
        BackendConn::Postgres(conn) => {
            let row = sqlx::query(
                "SELECT state, owner_epoch FROM blob_publications WHERE space_id = $1 AND publication_id = $2",
            )
            .bind(space_id.as_str())
            .bind(publication_id)
            .fetch_optional(&mut **conn)
            .await
            .map_err(|err| internal_not_committed("pg_check_pub_confirm", err.to_string()))?;
            row.map(|r| (r.get("state"), r.get("owner_epoch")))
        }
    };
    let Some((state, owner_ep)) = pub_state else {
        return Err(DomainError::ResourceNotFound.into());
    };
    if owner_ep != epoch_i64 {
        return Err(DomainError::validation(ValidationReason::InvalidAuthority).into());
    }
    if state != "staging" && state != "active" {
        return Err(unavailable_retryable(
            "s3_publication_fenced",
            format!("publication state is '{state}', cannot confirm part"),
            Duration::from_millis(25),
        ));
    }

    match tx {
        BackendConn::Sqlite(conn) => {
            sqlx::query(
                "UPDATE blob_parts
                 SET upload_confirmed = 1, observed_version_id = COALESCE(?, observed_version_id)
                 WHERE space_id = ? AND publication_id = ? AND part_index = ?",
            )
            .bind(observed_version_id)
            .bind(space_id.as_str())
            .bind(publication_id)
            .bind(part_index as i64)
            .execute(&mut **conn)
            .await
            .map_err(|err| internal_not_committed("sqlite_confirm_part", err.to_string()))?;
        }
        BackendConn::Postgres(conn) => {
            sqlx::query(
                "UPDATE blob_parts
                 SET upload_confirmed = 1, observed_version_id = COALESCE($1, observed_version_id)
                 WHERE space_id = $2 AND publication_id = $3 AND part_index = $4",
            )
            .bind(observed_version_id)
            .bind(space_id.as_str())
            .bind(publication_id)
            .bind(part_index as i32)
            .execute(&mut **conn)
            .await
            .map_err(|err| internal_not_committed("pg_confirm_part", err.to_string()))?;
        }
    }
    Ok(())
}

/// Activates a staged blob ticket and binds an explicit `blob_references` row inside Phase 2 SQL tx.
pub(crate) async fn activate_and_bind_blob_ref_tx(
    tx: &mut BackendConn<'_>,
    scope: &HistoryScope,
    active_epoch: LeaseEpoch,
    claim: &BlobReferenceClaim,
    created_seq: SpaceSeq,
) -> Result<(), PortError> {
    claim.ticket.check_authority(scope, active_epoch)?;
    let now_ms = now_unix_ms()?;
    let epoch_i64 = active_epoch.get() as i64;
    let space_id = &claim.ticket.space_id;
    let digest = claim.ticket.digest;

    // 1. Check catalog admission is open.
    let cat_row: Option<(String, String, Option<String>)> = match tx {
        BackendConn::Sqlite(conn) => {
            let r = sqlx::query(
                "SELECT admission_state, blob_state, current_publication_id
                 FROM blob_catalog WHERE space_id = ? AND content_blake3 = ?",
            )
            .bind(space_id.as_str())
            .bind(digest.as_bytes().as_slice())
            .fetch_optional(&mut **conn)
            .await
            .map_err(|err| internal_not_committed("sqlite_act_cat", err.to_string()))?;
            r.map(|row| {
                (
                    row.get("admission_state"),
                    row.get("blob_state"),
                    row.get("current_publication_id"),
                )
            })
        }
        BackendConn::Postgres(conn) => {
            let r = sqlx::query(
                "SELECT admission_state, blob_state, current_publication_id
                 FROM blob_catalog WHERE space_id = $1 AND content_blake3 = $2",
            )
            .bind(space_id.as_str())
            .bind(digest.as_bytes().as_slice())
            .fetch_optional(&mut **conn)
            .await
            .map_err(|err| internal_not_committed("pg_act_cat", err.to_string()))?;
            r.map(|row| {
                (
                    row.get("admission_state"),
                    row.get("blob_state"),
                    row.get("current_publication_id"),
                )
            })
        }
    };

    let mut inserted_fresh_local_active = false;
    let current_pub_opt = match cat_row {
        Some((admission, _blob_state, pub_opt)) => {
            if admission != "open" {
                return Err(unavailable_retryable(
                    "blob_retiring_on_commit",
                    "digest entered retirement before SQL commit",
                    Duration::from_millis(25),
                ));
            }
            pub_opt
        }
        None => match claim.ticket.codec {
            BlobCodecTag::LocalZstdV1 => {
                // Fast path for brand-new LocalZstdV1 digest: insert active catalog row directly
                // (with `ref_count = 0` incremented below, or `ref_count = 1` directly if reference inserts!)
                let pub_id = &claim.ticket.publication_id;
                match tx {
                    BackendConn::Sqlite(conn) => {
                        sqlx::query(
                            "INSERT INTO blob_catalog (
                                space_id, content_blake3, raw_size, compressed_size, ref_count,
                                current_publication_id, admission_state, blob_state, touched_at_ms
                            ) VALUES (?, ?, ?, ?, 1, ?, 'open', 'active', ?)",
                        )
                        .bind(space_id.as_str())
                        .bind(digest.as_bytes().as_slice())
                        .bind(claim.ticket.raw_size as i64)
                        .bind(claim.ticket.compressed_size as i64)
                        .bind(pub_id)
                        .bind(now_ms)
                        .execute(&mut **conn)
                        .await
                        .map_err(|err| {
                            internal_not_committed(
                                "sqlite_insert_blob_catalog_fast",
                                err.to_string(),
                            )
                        })?;
                    }
                    BackendConn::Postgres(conn) => {
                        sqlx::query(
                            "INSERT INTO blob_catalog (
                                space_id, content_blake3, raw_size, compressed_size, ref_count,
                                current_publication_id, admission_state, blob_state, touched_at_ms
                            ) VALUES ($1, $2, $3, $4, 1, $5, 'open', 'active', $6)",
                        )
                        .bind(space_id.as_str())
                        .bind(digest.as_bytes().as_slice())
                        .bind(claim.ticket.raw_size as i64)
                        .bind(claim.ticket.compressed_size as i64)
                        .bind(pub_id)
                        .bind(now_ms)
                        .execute(&mut **conn)
                        .await
                        .map_err(|err| {
                            internal_not_committed("pg_insert_blob_catalog_fast", err.to_string())
                        })?;
                    }
                }
                inserted_fresh_local_active = true;
                None
            }
            BlobCodecTag::S3ChunkedV1 => {
                return Err(internal_not_committed(
                    "blob_not_staged",
                    "blob_catalog row missing during Phase 2 S3 activation",
                ));
            }
        },
    };

    let effective_pub_id = match claim.ticket.codec {
        BlobCodecTag::LocalZstdV1 => {
            if let Some(active_pub) = current_pub_opt {
                if active_pub != claim.ticket.publication_id {
                    claim.ticket.mark_local_reused();
                }
                active_pub
            } else {
                let pub_id = claim.ticket.publication_id.clone();
                match tx {
                    BackendConn::Sqlite(conn) => {
                        sqlx::query(
                            "INSERT INTO blob_publications (
                                space_id, publication_id, content_blake3, owner_epoch, codec,
                                state, manifest_sealed, part_count, raw_size, compressed_size,
                                created_at_ms, updated_at_ms
                            ) VALUES (?, ?, ?, ?, 'local_zstd_v1', 'active', 1, 1, ?, ?, ?, ?)",
                        )
                        .bind(space_id.as_str())
                        .bind(&pub_id)
                        .bind(digest.as_bytes().as_slice())
                        .bind(epoch_i64)
                        .bind(claim.ticket.raw_size as i64)
                        .bind(claim.ticket.compressed_size as i64)
                        .bind(now_ms)
                        .bind(now_ms)
                        .execute(&mut **conn)
                        .await
                        .map_err(|err| {
                            internal_not_committed("sqlite_insert_local_pub", err.to_string())
                        })?;
                    }
                    BackendConn::Postgres(conn) => {
                        sqlx::query(
                            "INSERT INTO blob_publications (
                                space_id, publication_id, content_blake3, owner_epoch, codec,
                                state, manifest_sealed, part_count, raw_size, compressed_size,
                                created_at_ms, updated_at_ms
                            ) VALUES ($1, $2, $3, $4, 'local_zstd_v1', 'active', 1, 1, $5, $6, $7, $7)",
                        )
                        .bind(space_id.as_str())
                        .bind(&pub_id)
                        .bind(digest.as_bytes().as_slice())
                        .bind(epoch_i64)
                        .bind(claim.ticket.raw_size as i64)
                        .bind(claim.ticket.compressed_size as i64)
                        .bind(now_ms)
                        .execute(&mut **conn)
                        .await
                        .map_err(|err| {
                            internal_not_committed("pg_insert_local_pub", err.to_string())
                        })?;
                    }
                }
                pub_id
            }
        }
        BlobCodecTag::S3ChunkedV1 => {
            if let Some(active_pub) = current_pub_opt {
                // Verify the active publication really is in `active` state.
                verify_s3_pub_active_tx(tx, space_id, &active_pub).await?;
                active_pub
            } else {
                promote_s3_staging_to_active_tx(
                    tx,
                    space_id,
                    active_epoch,
                    &claim.ticket.publication_id,
                    now_ms,
                )
                .await?;
                claim.ticket.publication_id.clone()
            }
        }
    };

    // Insert explicit blob_references row (ignoring exact duplicate owner tuple within the same command).
    let inserted = match tx {
        BackendConn::Sqlite(conn) => sqlx::query(
            "INSERT OR IGNORE INTO blob_references (
                space_id, owner_kind, owner_id, owner_rev_id, resource_key,
                content_blake3, publication_id, created_seq
            ) VALUES (?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(space_id.as_str())
        .bind(claim.owner_kind.as_db_str())
        .bind(&claim.owner_id)
        .bind(&claim.owner_rev_id)
        .bind(&claim.resource_key)
        .bind(digest.as_bytes().as_slice())
        .bind(&effective_pub_id)
        .bind(created_seq.get() as i64)
        .execute(&mut **conn)
        .await
        .map_err(|err| internal_not_committed("sqlite_insert_blob_ref", err.to_string()))?
        .rows_affected(),
        BackendConn::Postgres(conn) => sqlx::query(
            "INSERT INTO blob_references (
                space_id, owner_kind, owner_id, owner_rev_id, resource_key,
                content_blake3, publication_id, created_seq
            ) VALUES ($1, $2, $3, $4, $5, $6, $7, $8)
            ON CONFLICT (space_id, owner_kind, owner_id, owner_rev_id, resource_key) DO NOTHING",
        )
        .bind(space_id.as_str())
        .bind(claim.owner_kind.as_db_str())
        .bind(&claim.owner_id)
        .bind(&claim.owner_rev_id)
        .bind(&claim.resource_key)
        .bind(digest.as_bytes().as_slice())
        .bind(&effective_pub_id)
        .bind(created_seq.get() as i64)
        .execute(&mut **conn)
        .await
        .map_err(|err| internal_not_committed("pg_insert_blob_ref", err.to_string()))?
        .rows_affected(),
    };

    if !inserted_fresh_local_active || inserted != 1 {
        let ref_delta = if inserted_fresh_local_active {
            (inserted as i64) - 1
        } else {
            inserted as i64
        };
        match tx {
            BackendConn::Sqlite(conn) => {
                sqlx::query(
                    "UPDATE blob_catalog
                     SET quarantined_at_ms = NULL,
                         ref_count = ref_count + ?,
                         compressed_size = CASE WHEN current_publication_id IS NULL THEN ? ELSE compressed_size END,
                         current_publication_id = ?,
                         blob_state = 'active',
                         touched_at_ms = ?
                     WHERE space_id = ? AND content_blake3 = ?",
                )
                .bind(ref_delta)
                .bind(claim.ticket.compressed_size as i64)
                .bind(&effective_pub_id)
                .bind(now_ms)
                .bind(space_id.as_str())
                .bind(digest.as_bytes().as_slice())
                .execute(&mut **conn)
                .await
                .map_err(|err| internal_not_committed("sqlite_update_cat_active", err.to_string()))?;
            }
            BackendConn::Postgres(conn) => {
                sqlx::query(
                    "UPDATE blob_catalog
                     SET quarantined_at_ms = NULL,
                         ref_count = ref_count + $1,
                         compressed_size = CASE WHEN current_publication_id IS NULL THEN $2 ELSE compressed_size END,
                         current_publication_id = $3,
                         blob_state = 'active',
                         touched_at_ms = $4
                     WHERE space_id = $5 AND content_blake3 = $6",
                )
                .bind(ref_delta)
                .bind(claim.ticket.compressed_size as i64)
                .bind(&effective_pub_id)
                .bind(now_ms)
                .bind(space_id.as_str())
                .bind(digest.as_bytes().as_slice())
                .execute(&mut **conn)
                .await
                .map_err(|err| internal_not_committed("pg_update_cat_active", err.to_string()))?;
            }
        }
    }

    if let Some(discard) = &claim.ticket.discard {
        let selected = effective_pub_id == claim.ticket.publication_id;
        if selected {
            disarm_publication_discard_tx(tx, space_id, &effective_pub_id).await?;
        }
        // Keep cleanup armed across a failed savepoint, rollback or lost COMMIT.
        discard.selected_for_bind.store(selected, Ordering::Release);
    }

    Ok(())
}

/// Binds a new `blob_references` row to an already-active catalog digest in `space_id`
/// (used by metadata-only note revisions such as `MoveNote`, `RenameNote`, `Trash`, `Restore`).
#[allow(clippy::too_many_arguments)]
pub(crate) async fn bind_existing_active_blob_ref_tx(
    tx: &mut BackendConn<'_>,
    space_id: &SpaceId,
    owner_kind: BlobOwnerKind,
    owner_id: &str,
    owner_rev_id: &str,
    resource_key: &str,
    digest: ContentDigest,
    created_seq: SpaceSeq,
) -> Result<(), PortError> {
    let now_ms = now_unix_ms()?;
    let cat_row: Option<(String, String, Option<String>)> = match tx {
        BackendConn::Sqlite(conn) => {
            let r = sqlx::query(
                "SELECT admission_state, blob_state, current_publication_id
                 FROM blob_catalog WHERE space_id = ? AND content_blake3 = ?",
            )
            .bind(space_id.as_str())
            .bind(digest.as_bytes().as_slice())
            .fetch_optional(&mut **conn)
            .await
            .map_err(|err| internal_not_committed("sqlite_rebind_cat", err.to_string()))?;
            r.map(|row| {
                (
                    row.get("admission_state"),
                    row.get("blob_state"),
                    row.get("current_publication_id"),
                )
            })
        }
        BackendConn::Postgres(conn) => {
            let r = sqlx::query(
                "SELECT admission_state, blob_state, current_publication_id
                 FROM blob_catalog WHERE space_id = $1 AND content_blake3 = $2",
            )
            .bind(space_id.as_str())
            .bind(digest.as_bytes().as_slice())
            .fetch_optional(&mut **conn)
            .await
            .map_err(|err| internal_not_committed("pg_rebind_cat", err.to_string()))?;
            r.map(|row| {
                (
                    row.get("admission_state"),
                    row.get("blob_state"),
                    row.get("current_publication_id"),
                )
            })
        }
    };

    let Some((admission, blob_state, Some(pub_id))) = cat_row else {
        return Err(unavailable_retryable(
            "blob_missing_for_rebind",
            "existing blob publication missing during metadata revision bind",
            Duration::from_millis(25),
        ));
    };
    if admission != "open" || blob_state != "active" {
        return Err(unavailable_retryable(
            "blob_retiring_on_rebind",
            "existing blob entered retirement before metadata revision commit",
            Duration::from_millis(25),
        ));
    }

    let inserted = match tx {
        BackendConn::Sqlite(conn) => sqlx::query(
            "INSERT OR IGNORE INTO blob_references (
                space_id, owner_kind, owner_id, owner_rev_id, resource_key,
                content_blake3, publication_id, created_seq
            ) VALUES (?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(space_id.as_str())
        .bind(owner_kind.as_db_str())
        .bind(owner_id)
        .bind(owner_rev_id)
        .bind(resource_key)
        .bind(digest.as_bytes().as_slice())
        .bind(&pub_id)
        .bind(created_seq.get() as i64)
        .execute(&mut **conn)
        .await
        .map_err(|err| internal_not_committed("sqlite_rebind_blob_ref", err.to_string()))?
        .rows_affected(),
        BackendConn::Postgres(conn) => sqlx::query(
            "INSERT INTO blob_references (
                space_id, owner_kind, owner_id, owner_rev_id, resource_key,
                content_blake3, publication_id, created_seq
            ) VALUES ($1, $2, $3, $4, $5, $6, $7, $8)
            ON CONFLICT (space_id, owner_kind, owner_id, owner_rev_id, resource_key) DO NOTHING",
        )
        .bind(space_id.as_str())
        .bind(owner_kind.as_db_str())
        .bind(owner_id)
        .bind(owner_rev_id)
        .bind(resource_key)
        .bind(digest.as_bytes().as_slice())
        .bind(&pub_id)
        .bind(created_seq.get() as i64)
        .execute(&mut **conn)
        .await
        .map_err(|err| internal_not_committed("pg_rebind_blob_ref", err.to_string()))?
        .rows_affected(),
    };

    let ref_delta = inserted as i64;
    match tx {
        BackendConn::Sqlite(conn) => {
            sqlx::query(
                "UPDATE blob_catalog
                 SET quarantined_at_ms = NULL, ref_count = ref_count + ?, touched_at_ms = ?
                 WHERE space_id = ? AND content_blake3 = ?",
            )
            .bind(ref_delta)
            .bind(now_ms)
            .bind(space_id.as_str())
            .bind(digest.as_bytes().as_slice())
            .execute(&mut **conn)
            .await
            .map_err(|err| internal_not_committed("sqlite_rebind_cat_cnt", err.to_string()))?;
        }
        BackendConn::Postgres(conn) => {
            sqlx::query(
                "UPDATE blob_catalog
                 SET quarantined_at_ms = NULL, ref_count = ref_count + $1, touched_at_ms = $2
                 WHERE space_id = $3 AND content_blake3 = $4",
            )
            .bind(ref_delta)
            .bind(now_ms)
            .bind(space_id.as_str())
            .bind(digest.as_bytes().as_slice())
            .execute(&mut **conn)
            .await
            .map_err(|err| internal_not_committed("pg_rebind_cat_cnt", err.to_string()))?;
        }
    }
    Ok(())
}

pub(crate) struct ExistingBlobRefItem {
    pub owner_kind: BlobOwnerKind,
    pub owner_id: String,
    pub owner_rev_id: String,
    pub resource_key: &'static str,
    pub digest: ContentDigest,
    pub created_seq: SpaceSeq,
}

/// Batch version of `bind_existing_active_blob_ref_tx` for brand-new revisions (`owner_rev_id` newly minted),
/// reducing `3 * N` SQL round-trips down to `3` queries on both SQLite and PostgreSQL.
pub(crate) async fn bind_existing_active_blob_refs_batch_tx(
    tx: &mut BackendConn<'_>,
    space_id: &SpaceId,
    items: &[ExistingBlobRefItem],
) -> Result<(), PortError> {
    if items.is_empty() {
        return Ok(());
    }
    let now_ms = now_unix_ms()?;
    let mut unique_digests: Vec<ContentDigest> = items.iter().map(|i| i.digest).collect();
    unique_digests.sort_unstable();
    unique_digests.dedup();

    let mut pub_by_digest: HashMap<ContentDigest, String> =
        HashMap::with_capacity(unique_digests.len());

    for chunk in unique_digests.chunks(200) {
        let rows: Vec<(Vec<u8>, String, String, Option<String>)> = match tx {
            BackendConn::Sqlite(conn) => {
                let mut qb = sqlx::QueryBuilder::<sqlx::Sqlite>::new(
                    "SELECT content_blake3, admission_state, blob_state, current_publication_id
                     FROM blob_catalog WHERE space_id = ",
                );
                qb.push_bind(space_id.as_str())
                    .push(" AND content_blake3 IN (");
                let mut sep = qb.separated(", ");
                for d in chunk {
                    sep.push_bind(d.as_bytes().as_slice());
                }
                sep.push_unseparated(")");
                let fetched = qb.build().fetch_all(&mut **conn).await.map_err(|err| {
                    internal_not_committed("sqlite_rebind_cat_batch", err.to_string())
                })?;
                fetched
                    .into_iter()
                    .map(|r| {
                        (
                            r.get("content_blake3"),
                            r.get("admission_state"),
                            r.get("blob_state"),
                            r.get("current_publication_id"),
                        )
                    })
                    .collect()
            }
            BackendConn::Postgres(conn) => {
                let digest_slices: Vec<&[u8]> =
                    chunk.iter().map(|d| d.as_bytes().as_slice()).collect();
                let fetched = sqlx::query(
                    "SELECT content_blake3, admission_state, blob_state, current_publication_id
                     FROM blob_catalog WHERE space_id = $1 AND content_blake3 = ANY($2)",
                )
                .bind(space_id.as_str())
                .bind(digest_slices)
                .fetch_all(&mut **conn)
                .await
                .map_err(|err| internal_not_committed("pg_rebind_cat_batch", err.to_string()))?;
                fetched
                    .into_iter()
                    .map(|r| {
                        (
                            r.get("content_blake3"),
                            r.get("admission_state"),
                            r.get("blob_state"),
                            r.get("current_publication_id"),
                        )
                    })
                    .collect()
            }
        };

        for (d_bytes, admission, blob_state, pub_opt) in rows {
            let arr: [u8; 32] = d_bytes
                .try_into()
                .map_err(|_| internal_not_committed("corrupt_cat_digest", "digest != 32B"))?;
            let digest = ContentDigest::from_bytes(arr);
            let Some(pub_id) = pub_opt else {
                return Err(unavailable_retryable(
                    "blob_missing_for_rebind",
                    "existing blob publication missing during metadata revision bind",
                    Duration::from_millis(25),
                ));
            };
            if admission != "open" || blob_state != "active" {
                return Err(unavailable_retryable(
                    "blob_retiring_on_rebind",
                    "existing blob entered retirement before metadata revision commit",
                    Duration::from_millis(25),
                ));
            }
            pub_by_digest.insert(digest, pub_id);
        }
    }

    if pub_by_digest.len() != unique_digests.len() {
        return Err(unavailable_retryable(
            "blob_missing_for_rebind",
            "existing blob publication missing during metadata revision bind",
            Duration::from_millis(25),
        ));
    }

    // Deduplicate `(owner_kind, owner_id, owner_rev_id, resource_key)` defensively before counting deltas.
    let mut seen_refs = BTreeSet::new();
    let mut dedup_items: Vec<(&ExistingBlobRefItem, &str)> = Vec::with_capacity(items.len());
    let mut delta_by_digest: HashMap<ContentDigest, i64> =
        HashMap::with_capacity(unique_digests.len());

    for item in items {
        let key = (
            item.owner_kind.as_db_str(),
            item.owner_id.as_str(),
            item.owner_rev_id.as_str(),
            item.resource_key,
        );
        if seen_refs.insert(key) {
            let pub_id = pub_by_digest
                .get(&item.digest)
                .expect("verified digest present");
            dedup_items.push((item, pub_id.as_str()));
            *delta_by_digest.entry(item.digest).or_insert(0) += 1;
        }
    }

    match tx {
        BackendConn::Sqlite(conn) => {
            for chunk in dedup_items.chunks(100) {
                let mut qb = sqlx::QueryBuilder::<sqlx::Sqlite>::new(
                    "INSERT INTO blob_references (
                        space_id, owner_kind, owner_id, owner_rev_id, resource_key,
                        content_blake3, publication_id, created_seq
                    ) ",
                );
                qb.push_values(chunk, |mut b, (it, pub_id)| {
                    b.push_bind(space_id.as_str())
                        .push_bind(it.owner_kind.as_db_str())
                        .push_bind(&it.owner_id)
                        .push_bind(&it.owner_rev_id)
                        .push_bind(it.resource_key)
                        .push_bind(it.digest.as_bytes().as_slice())
                        .push_bind(*pub_id)
                        .push_bind(it.created_seq.get() as i64);
                });
                qb.build().execute(&mut **conn).await.map_err(|err| {
                    internal_not_committed("sqlite_rebind_blob_refs_batch", err.to_string())
                })?;
            }
        }
        BackendConn::Postgres(conn) => {
            let mut owner_kinds: Vec<&str> = Vec::with_capacity(dedup_items.len());
            let mut owner_ids: Vec<&str> = Vec::with_capacity(dedup_items.len());
            let mut owner_rev_ids: Vec<&str> = Vec::with_capacity(dedup_items.len());
            let mut res_keys: Vec<&str> = Vec::with_capacity(dedup_items.len());
            let mut digests: Vec<&[u8]> = Vec::with_capacity(dedup_items.len());
            let mut pub_ids: Vec<&str> = Vec::with_capacity(dedup_items.len());
            let mut created_seqs: Vec<i64> = Vec::with_capacity(dedup_items.len());

            for (it, pub_id) in &dedup_items {
                owner_kinds.push(it.owner_kind.as_db_str());
                owner_ids.push(&it.owner_id);
                owner_rev_ids.push(&it.owner_rev_id);
                res_keys.push(it.resource_key);
                digests.push(it.digest.as_bytes().as_slice());
                pub_ids.push(*pub_id);
                created_seqs.push(it.created_seq.get() as i64);
            }

            sqlx::query(
                "INSERT INTO blob_references (
                    space_id, owner_kind, owner_id, owner_rev_id, resource_key,
                    content_blake3, publication_id, created_seq
                )
                SELECT $1, u.owner_kind, u.owner_id, u.owner_rev_id, u.res_key,
                       u.digest, u.pub_id, u.cseq
                FROM UNNEST(
                    $2::TEXT[], $3::TEXT[], $4::TEXT[], $5::TEXT[],
                    $6::BYTEA[], $7::TEXT[], $8::BIGINT[]
                ) AS u(owner_kind, owner_id, owner_rev_id, res_key, digest, pub_id, cseq)",
            )
            .bind(space_id.as_str())
            .bind(owner_kinds)
            .bind(owner_ids)
            .bind(owner_rev_ids)
            .bind(res_keys)
            .bind(digests)
            .bind(pub_ids)
            .bind(created_seqs)
            .execute(&mut **conn)
            .await
            .map_err(|err| internal_not_committed("pg_rebind_blob_refs_batch", err.to_string()))?;

            let mut cat_digests: Vec<Vec<u8>> = Vec::with_capacity(delta_by_digest.len());
            let mut cat_deltas: Vec<i64> = Vec::with_capacity(delta_by_digest.len());
            for (d, delta) in &delta_by_digest {
                if *delta > 0 {
                    cat_digests.push(d.as_bytes().to_vec());
                    cat_deltas.push(*delta);
                }
            }
            if !cat_digests.is_empty() {
                sqlx::query(
                    "UPDATE blob_catalog AS bc
                     SET quarantined_at_ms = NULL, ref_count = bc.ref_count + v.delta
                     FROM UNNEST($2::BYTEA[], $3::BIGINT[]) AS v(digest, delta)
                     WHERE bc.space_id = $1 AND bc.content_blake3 = v.digest",
                )
                .bind(space_id.as_str())
                .bind(cat_digests)
                .bind(cat_deltas)
                .execute(&mut **conn)
                .await
                .map_err(|err| {
                    internal_not_committed("pg_rebind_cat_cnt_batch", err.to_string())
                })?;
            }
            return Ok(());
        }
    }

    let mut single_digests: Vec<ContentDigest> = Vec::new();
    let mut multi_digests: Vec<(ContentDigest, i64)> = Vec::new();
    for (d, delta) in delta_by_digest {
        if delta == 1 {
            single_digests.push(d);
        } else if delta > 1 {
            multi_digests.push((d, delta));
        }
    }

    if !single_digests.is_empty() {
        match tx {
            BackendConn::Sqlite(conn) => {
                for chunk in single_digests.chunks(200) {
                    let mut qb = sqlx::QueryBuilder::<sqlx::Sqlite>::new(
                        "UPDATE blob_catalog SET quarantined_at_ms = NULL, ref_count = ref_count + 1, touched_at_ms = ",
                    );
                    qb.push_bind(now_ms)
                        .push(" WHERE space_id = ")
                        .push_bind(space_id.as_str())
                        .push(" AND content_blake3 IN (");
                    let mut sep = qb.separated(", ");
                    for d in chunk {
                        sep.push_bind(d.as_bytes().as_slice());
                    }
                    sep.push_unseparated(")");
                    qb.build().execute(&mut **conn).await.map_err(|err| {
                        internal_not_committed("sqlite_rebind_cat_cnt_batch", err.to_string())
                    })?;
                }
            }
            BackendConn::Postgres(conn) => {
                for chunk in single_digests.chunks(200) {
                    let mut qb = sqlx::QueryBuilder::<sqlx::Postgres>::new(
                        "UPDATE blob_catalog SET quarantined_at_ms = NULL, ref_count = ref_count + 1, touched_at_ms = ",
                    );
                    qb.push_bind(now_ms)
                        .push(" WHERE space_id = ")
                        .push_bind(space_id.as_str())
                        .push(" AND content_blake3 IN (");
                    let mut sep = qb.separated(", ");
                    for d in chunk {
                        sep.push_bind(d.as_bytes().as_slice());
                    }
                    sep.push_unseparated(")");
                    qb.build().execute(&mut **conn).await.map_err(|err| {
                        internal_not_committed("pg_rebind_cat_cnt_batch", err.to_string())
                    })?;
                }
            }
        }
    }

    for (d, delta) in multi_digests {
        match tx {
            BackendConn::Sqlite(conn) => {
                sqlx::query(
                    "UPDATE blob_catalog
                     SET quarantined_at_ms = NULL, ref_count = ref_count + ?, touched_at_ms = ?
                     WHERE space_id = ? AND content_blake3 = ?",
                )
                .bind(delta)
                .bind(now_ms)
                .bind(space_id.as_str())
                .bind(d.as_bytes().as_slice())
                .execute(&mut **conn)
                .await
                .map_err(|err| internal_not_committed("sqlite_rebind_cat_cnt", err.to_string()))?;
            }
            BackendConn::Postgres(conn) => {
                sqlx::query(
                    "UPDATE blob_catalog
                     SET quarantined_at_ms = NULL, ref_count = ref_count + $1, touched_at_ms = $2
                     WHERE space_id = $3 AND content_blake3 = $4",
                )
                .bind(delta)
                .bind(now_ms)
                .bind(space_id.as_str())
                .bind(d.as_bytes().as_slice())
                .execute(&mut **conn)
                .await
                .map_err(|err| internal_not_committed("pg_rebind_cat_cnt", err.to_string()))?;
            }
        }
    }

    Ok(())
}

/// Removes all `blob_references` owned by `(owner_kind, owner_id)` and syncs `blob_catalog.ref_count`,
/// returning affected digests whose `ref_count` dropped to `0`.
pub(crate) async fn release_owner_blob_refs_tx(
    tx: &mut BackendConn<'_>,
    space_id: &SpaceId,
    owner_kind: BlobOwnerKind,
    owner_id: &str,
) -> Result<Vec<ContentDigest>, PortError> {
    let now_ms = now_unix_ms()?;
    let raw_digests: Vec<Vec<u8>> = match tx {
        BackendConn::Sqlite(conn) => sqlx::query_scalar(
            "DELETE FROM blob_references
                 WHERE space_id = ? AND owner_kind = ? AND owner_id = ?
                 RETURNING content_blake3",
        )
        .bind(space_id.as_str())
        .bind(owner_kind.as_db_str())
        .bind(owner_id)
        .fetch_all(&mut **conn)
        .await
        .map_err(|err| internal_not_committed("sqlite_del_owner_refs", err.to_string()))?,
        BackendConn::Postgres(conn) => {
            let digests: Vec<Vec<u8>> = sqlx::query_scalar(
                "DELETE FROM blob_references
                 WHERE space_id = $1 AND owner_kind = $2 AND owner_id = $3
                 RETURNING content_blake3",
            )
            .bind(space_id.as_str())
            .bind(owner_kind.as_db_str())
            .bind(owner_id)
            .fetch_all(&mut **conn)
            .await
            .map_err(|err| internal_not_committed("pg_del_owner_refs", err.to_string()))?;
            digests
        }
    };

    let mut unique = BTreeSet::new();
    for bytes in raw_digests {
        let arr: [u8; 32] = bytes
            .try_into()
            .map_err(|_| internal_not_committed("corrupt_ref_digest", "digest != 32 bytes"))?;
        unique.insert(ContentDigest::from_bytes(arr));
    }

    let mut zero_ref = Vec::new();
    for digest in unique {
        let exact_count = count_reachable_refs_tx(tx, space_id, digest).await?;
        match tx {
            BackendConn::Sqlite(conn) => {
                sqlx::query(
                    "UPDATE blob_catalog SET ref_count = ?, touched_at_ms = ?
                     WHERE space_id = ? AND content_blake3 = ?",
                )
                .bind(exact_count)
                .bind(now_ms)
                .bind(space_id.as_str())
                .bind(digest.as_bytes().as_slice())
                .execute(&mut **conn)
                .await
                .map_err(|err| internal_not_committed("sqlite_recompute_ref", err.to_string()))?;
            }
            BackendConn::Postgres(conn) => {
                sqlx::query(
                    "UPDATE blob_catalog SET ref_count = $1, touched_at_ms = $2
                     WHERE space_id = $3 AND content_blake3 = $4",
                )
                .bind(exact_count)
                .bind(now_ms)
                .bind(space_id.as_str())
                .bind(digest.as_bytes().as_slice())
                .execute(&mut **conn)
                .await
                .map_err(|err| internal_not_committed("pg_recompute_ref", err.to_string()))?;
            }
        }
        if exact_count == 0 {
            zero_ref.push(digest);
        }
    }
    Ok(zero_ref)
}

/// Batched variant of [`release_owner_blob_refs_tx`] for redaction/stale cleanup.
pub(crate) async fn release_owners_blob_refs_batch_tx(
    tx: &mut BackendConn<'_>,
    space_id: &SpaceId,
    owner_kind: BlobOwnerKind,
    owner_ids: &[String],
) -> Result<Vec<ContentDigest>, PortError> {
    if owner_ids.is_empty() {
        return Ok(Vec::new());
    }
    if owner_ids.len() == 1 {
        return release_owner_blob_refs_tx(tx, space_id, owner_kind, &owner_ids[0]).await;
    }
    let now_ms = now_unix_ms()?;
    let mut unique = BTreeSet::new();
    for chunk in owner_ids.chunks(200) {
        let raw_digests: Vec<Vec<u8>> = match tx {
            BackendConn::Sqlite(conn) => {
                let encoded = serde_json::to_string(chunk).map_err(|_| {
                    internal_not_committed("encode_owner_refs_batch", "json encode failed")
                })?;
                sqlx::query_scalar(
                    "DELETE FROM blob_references
                     WHERE space_id = ?1 AND owner_kind = ?2
                       AND owner_id IN (SELECT value FROM json_each(?3))
                     RETURNING content_blake3",
                )
                .bind(space_id.as_str())
                .bind(owner_kind.as_db_str())
                .bind(&encoded)
                .fetch_all(&mut **conn)
                .await
                .map_err(|err| {
                    internal_not_committed("sqlite_del_owner_refs_batch", err.to_string())
                })?
            }
            BackendConn::Postgres(conn) => sqlx::query_scalar(
                "DELETE FROM blob_references
                 WHERE space_id = $1 AND owner_kind = $2
                   AND owner_id = ANY($3::text[])
                 RETURNING content_blake3",
            )
            .bind(space_id.as_str())
            .bind(owner_kind.as_db_str())
            .bind(chunk)
            .fetch_all(&mut **conn)
            .await
            .map_err(|err| internal_not_committed("pg_del_owner_refs_batch", err.to_string()))?,
        };
        for bytes in raw_digests {
            let arr: [u8; 32] = bytes
                .try_into()
                .map_err(|_| internal_not_committed("corrupt_ref_digest", "digest != 32 bytes"))?;
            unique.insert(ContentDigest::from_bytes(arr));
        }
    }
    let mut zero_ref = Vec::new();
    for digest in unique {
        let exact_count = count_reachable_refs_tx(tx, space_id, digest).await?;
        match tx {
            BackendConn::Sqlite(conn) => {
                sqlx::query(
                    "UPDATE blob_catalog SET ref_count = ?, touched_at_ms = ?
                     WHERE space_id = ? AND content_blake3 = ?",
                )
                .bind(exact_count)
                .bind(now_ms)
                .bind(space_id.as_str())
                .bind(digest.as_bytes().as_slice())
                .execute(&mut **conn)
                .await
                .map_err(|err| internal_not_committed("sqlite_recompute_ref", err.to_string()))?;
            }
            BackendConn::Postgres(conn) => {
                sqlx::query(
                    "UPDATE blob_catalog SET ref_count = $1, touched_at_ms = $2
                     WHERE space_id = $3 AND content_blake3 = $4",
                )
                .bind(exact_count)
                .bind(now_ms)
                .bind(space_id.as_str())
                .bind(digest.as_bytes().as_slice())
                .execute(&mut **conn)
                .await
                .map_err(|err| internal_not_committed("pg_recompute_ref", err.to_string()))?;
            }
        }
        if exact_count == 0 {
            zero_ref.push(digest);
        }
    }
    Ok(zero_ref)
}

pub(crate) async fn count_reachable_refs_tx(
    tx: &mut BackendConn<'_>,
    space_id: &SpaceId,
    digest: ContentDigest,
) -> Result<i64, PortError> {
    match tx {
        BackendConn::Sqlite(conn) => sqlx::query_scalar(
            "SELECT COUNT(*) FROM blob_references WHERE space_id = ? AND content_blake3 = ?",
        )
        .bind(space_id.as_str())
        .bind(digest.as_bytes().as_slice())
        .fetch_one(&mut **conn)
        .await
        .map_err(|err| crate::codec::sql_not_committed("sqlite_count_refs", err)),
        BackendConn::Postgres(conn) => sqlx::query_scalar(
            "SELECT COUNT(*)::BIGINT FROM blob_references WHERE space_id = $1 AND content_blake3 = $2",
        )
        .bind(space_id.as_str())
        .bind(digest.as_bytes().as_slice())
        .fetch_one(&mut **conn)
        .await
        .map_err(|err| crate::runtime::pg_read_error("pg_count_refs", err)),
    }
}

async fn ensure_zero_reachable_refs_tx(
    tx: &mut BackendConn<'_>,
    space_id: &SpaceId,
    digest: ContentDigest,
) -> Result<(), PortError> {
    let count = count_reachable_refs_tx(tx, space_id, digest).await?;
    if count != 0 {
        return Err(internal_not_committed(
            "non_zero_refs_on_retire",
            format!(
                "digest {} still has {count} live references",
                digest.to_hex()
            ),
        ));
    }
    Ok(())
}

async fn verify_s3_pub_active_tx(
    tx: &mut BackendConn<'_>,
    space_id: &SpaceId,
    publication_id: &str,
) -> Result<(), PortError> {
    let state: Option<String> = match tx {
        BackendConn::Sqlite(conn) => sqlx::query_scalar(
            "SELECT state FROM blob_publications WHERE space_id = ? AND publication_id = ?",
        )
        .bind(space_id.as_str())
        .bind(publication_id)
        .fetch_optional(&mut **conn)
        .await
        .map_err(|err| internal_not_committed("sqlite_verify_s3_pub", err.to_string()))?,
        BackendConn::Postgres(conn) => sqlx::query_scalar(
            "SELECT state FROM blob_publications WHERE space_id = $1 AND publication_id = $2",
        )
        .bind(space_id.as_str())
        .bind(publication_id)
        .fetch_optional(&mut **conn)
        .await
        .map_err(|err| internal_not_committed("pg_verify_s3_pub", err.to_string()))?,
    };
    if state.as_deref() != Some("active") {
        return Err(unavailable_retryable(
            "s3_pub_not_active",
            "referenced S3 publication is no longer active",
            Duration::from_millis(25),
        ));
    }
    Ok(())
}

async fn promote_s3_staging_to_active_tx(
    tx: &mut BackendConn<'_>,
    space_id: &SpaceId,
    active_epoch: LeaseEpoch,
    publication_id: &str,
    now_ms: i64,
) -> Result<(), PortError> {
    let epoch_i64 = active_epoch.get() as i64;
    let pub_info: Option<(String, i64, i32, i32)> = match tx {
        BackendConn::Sqlite(conn) => {
            let r = sqlx::query(
                "SELECT state, owner_epoch, manifest_sealed, part_count
                 FROM blob_publications WHERE space_id = ? AND publication_id = ?",
            )
            .bind(space_id.as_str())
            .bind(publication_id)
            .fetch_optional(&mut **conn)
            .await
            .map_err(|err| internal_not_committed("sqlite_load_s3_pub", err.to_string()))?;
            r.map(|row| {
                (
                    row.get("state"),
                    row.get("owner_epoch"),
                    row.get::<i64, _>("manifest_sealed") as i32,
                    row.get::<i64, _>("part_count") as i32,
                )
            })
        }
        BackendConn::Postgres(conn) => {
            let r = sqlx::query(
                "SELECT state, owner_epoch, manifest_sealed, part_count
                 FROM blob_publications WHERE space_id = $1 AND publication_id = $2",
            )
            .bind(space_id.as_str())
            .bind(publication_id)
            .fetch_optional(&mut **conn)
            .await
            .map_err(|err| internal_not_committed("pg_load_s3_pub", err.to_string()))?;
            r.map(|row| {
                (
                    row.get("state"),
                    row.get("owner_epoch"),
                    row.get("manifest_sealed"),
                    row.get("part_count"),
                )
            })
        }
    };

    let Some((state, owner_ep, sealed, part_count)) = pub_info else {
        return Err(internal_not_committed(
            "missing_s3_staging_pub",
            "staging publication row missing",
        ));
    };
    if owner_ep != epoch_i64 {
        return Err(DomainError::validation(ValidationReason::InvalidAuthority).into());
    }
    if state == "active" {
        return Ok(());
    }
    if state != "staging" || sealed != 1 {
        return Err(unavailable_retryable(
            "s3_staging_fenced",
            format!("cannot activate S3 publication in state '{state}' (sealed={sealed})"),
            Duration::from_millis(25),
        ));
    }

    let confirmed_count: i64 = match tx {
        BackendConn::Sqlite(conn) => sqlx::query_scalar(
            "SELECT COUNT(*) FROM blob_parts
             WHERE space_id = ? AND publication_id = ? AND upload_confirmed = 1",
        )
        .bind(space_id.as_str())
        .bind(publication_id)
        .fetch_one(&mut **conn)
        .await
        .map_err(|err| internal_not_committed("sqlite_count_confirmed_parts", err.to_string()))?,
        BackendConn::Postgres(conn) => sqlx::query_scalar(
            "SELECT COUNT(*)::BIGINT FROM blob_parts
             WHERE space_id = $1 AND publication_id = $2 AND upload_confirmed = 1",
        )
        .bind(space_id.as_str())
        .bind(publication_id)
        .fetch_one(&mut **conn)
        .await
        .map_err(|err| internal_not_committed("pg_count_confirmed_parts", err.to_string()))?,
    };
    if confirmed_count != i64::from(part_count) {
        return Err(internal_not_committed(
            "s3_incomplete_parts",
            format!("expected {part_count} confirmed parts, found {confirmed_count}"),
        ));
    }

    match tx {
        BackendConn::Sqlite(conn) => {
            sqlx::query(
                "UPDATE blob_publications SET state = 'active', updated_at_ms = ?
                 WHERE space_id = ? AND publication_id = ?",
            )
            .bind(now_ms)
            .bind(space_id.as_str())
            .bind(publication_id)
            .execute(&mut **conn)
            .await
            .map_err(|err| internal_not_committed("sqlite_promote_s3_pub", err.to_string()))?;
        }
        BackendConn::Postgres(conn) => {
            sqlx::query(
                "UPDATE blob_publications SET state = 'active', updated_at_ms = $1
                 WHERE space_id = $2 AND publication_id = $3",
            )
            .bind(now_ms)
            .bind(space_id.as_str())
            .bind(publication_id)
            .execute(&mut **conn)
            .await
            .map_err(|err| internal_not_committed("pg_promote_s3_pub", err.to_string()))?;
        }
    }
    Ok(())
}

pub(crate) async fn load_active_blob_meta_tx(
    tx: &mut BackendConn<'_>,
    space_id: &SpaceId,
    digest: ContentDigest,
) -> Result<ActiveBlobMeta, PortError> {
    let row_opt: Option<(i64, String, Option<String>)> = match tx {
        BackendConn::Sqlite(conn) => {
            let r = sqlx::query(
                "SELECT raw_size, blob_state, current_publication_id
                 FROM blob_catalog WHERE space_id = ? AND content_blake3 = ? AND admission_state = 'open' AND ref_count > 0",
            )
            .bind(space_id.as_str())
            .bind(digest.as_bytes().as_slice())
            .fetch_optional(&mut **conn)
            .await
            .map_err(|err| internal_not_committed("sqlite_load_blob_meta", err.to_string()))?;
            r.map(|row| {
                (
                    row.get("raw_size"),
                    row.get("blob_state"),
                    row.get("current_publication_id"),
                )
            })
        }
        BackendConn::Postgres(conn) => {
            let r = sqlx::query(
                "SELECT raw_size, blob_state, current_publication_id
                 FROM blob_catalog WHERE space_id = $1 AND content_blake3 = $2 AND admission_state = 'open' AND ref_count > 0",
            )
            .bind(space_id.as_str())
            .bind(digest.as_bytes().as_slice())
            .fetch_optional(&mut **conn)
            .await
            .map_err(|err| crate::runtime::pg_read_error("pg_load_blob_meta", err))?;
            r.map(|row| {
                (
                    row.get("raw_size"),
                    row.get("blob_state"),
                    row.get("current_publication_id"),
                )
            })
        }
    };

    let Some((raw_size, state, pub_opt)) = row_opt else {
        return Err(DomainError::ResourceNotFound.into());
    };
    if state != "active" {
        return Err(DomainError::ResourceNotFound.into());
    }

    let mut part_count = 1u32;
    if let Some(pub_id) = &pub_opt {
        let p_opt: Option<(String, i32)> = match tx {
            BackendConn::Sqlite(conn) => {
                let r = sqlx::query(
                    "SELECT state, part_count FROM blob_publications WHERE space_id = ? AND publication_id = ?",
                )
                .bind(space_id.as_str())
                .bind(pub_id)
                .fetch_optional(&mut **conn)
                .await
                .map_err(|err| internal_not_committed("sqlite_load_pub_meta", err.to_string()))?;
                r.map(|row| (row.get("state"), row.get::<i64, _>("part_count") as i32))
            }
            BackendConn::Postgres(conn) => {
                let r = sqlx::query(
                    "SELECT state, part_count FROM blob_publications WHERE space_id = $1 AND publication_id = $2",
                )
                .bind(space_id.as_str())
                .bind(pub_id)
                .fetch_optional(&mut **conn)
                .await
                .map_err(|err| crate::runtime::pg_read_error("pg_load_pub_meta", err))?;
                r.map(|row| (row.get("state"), row.get("part_count")))
            }
        };
        let Some((p_state, p_cnt)) = p_opt else {
            return Err(internal_not_committed(
                "corrupt_active_pub",
                "active publication missing",
            ));
        };
        if p_state != "active" {
            return Err(DomainError::ResourceNotFound.into());
        }
        part_count = u32::try_from(p_cnt)
            .map_err(|_| internal_not_committed("corrupt_part_count", "negative part_count"))?;
    }

    Ok(ActiveBlobMeta {
        raw_size: u64::try_from(raw_size)
            .map_err(|_| internal_not_committed("corrupt_raw_size", "negative raw_size"))?,
        publication_id: pub_opt,
        part_count,
    })
}

async fn load_s3_manifest_parts_tx<T>(
    tx: &mut BackendConn<'_>,
    space_id: &SpaceId,
    publication_id: &str,
    expected_part_count: u32,
    project: fn(S3ManifestPart, Option<String>) -> T,
) -> Result<Vec<T>, PortError> {
    type PartRow = (i32, i64, i64, Vec<u8>, String, i32, Option<String>);
    const SELECT: &str = "SELECT part_index, raw_size, compressed_size, part_blake3, physical_key,
                upload_confirmed, observed_version_id
         FROM blob_parts WHERE space_id=$1 AND publication_id=$2 ORDER BY part_index";
    let raw_rows: Vec<PartRow> = match tx {
        BackendConn::Sqlite(conn) => sqlx::query_as(SELECT)
            .bind(space_id.as_str())
            .bind(publication_id)
            .fetch_all(&mut **conn)
            .await
            .map_err(|err| internal_not_committed("sqlite_load_s3_parts", err.to_string()))?,
        BackendConn::Postgres(conn) => sqlx::query_as(SELECT)
            .bind(space_id.as_str())
            .bind(publication_id)
            .fetch_all(&mut **conn)
            .await
            .map_err(|err| crate::runtime::pg_read_error("pg_load_s3_parts", err))?,
    };

    if raw_rows.len() != expected_part_count as usize {
        return Err(internal_not_committed(
            "corrupt_s3_manifest_count",
            format!(
                "expected {expected_part_count} parts, found {}",
                raw_rows.len()
            ),
        ));
    }

    let mut out = Vec::with_capacity(raw_rows.len());
    for (expected_idx, row) in raw_rows.into_iter().enumerate() {
        let (idx, raw_sz, comp_sz, digest_bytes, key, confirmed, version) = row;
        if idx < 0 || idx as usize != expected_idx {
            return Err(internal_not_committed(
                "corrupt_s3_part_sequence",
                format!("expected part index {expected_idx}, found {idx}"),
            ));
        }
        if confirmed != 1 {
            return Err(internal_not_committed(
                "corrupt_s3_unconfirmed_part",
                format!("part {idx} in active publication not upload_confirmed"),
            ));
        }
        let arr: [u8; 32] = digest_bytes
            .try_into()
            .map_err(|_| internal_not_committed("corrupt_part_digest", "part_blake3 != 32B"))?;
        let part = S3ManifestPart {
            part_index: idx as u32,
            raw_size: raw_sz as u64,
            compressed_size: comp_sz as u64,
            part_blake3: ContentDigest::from_bytes(arr),
            physical_key: key,
        };
        out.push(project(part, version));
    }

    Ok(out)
}

#[derive(Clone, Debug)]
pub(crate) struct PreparedBlobRead {
    pub(crate) digest: ContentDigest,
    pub(crate) raw_size: u64,
    pub(crate) publication_id: String,
    pub(crate) s3_parts: Vec<S3ManifestPart>,
}

/// Batch-resolves active blob publication metadata (and S3 part manifests when
/// `include_s3_parts` is true) inside an existing read transaction, eliminating
/// per-entry SQL round-trips during chat payload hydration.
pub(crate) async fn load_active_blob_reads_batch_tx(
    tx: &mut BackendConn<'_>,
    space_id: &SpaceId,
    digests: &[ContentDigest],
    include_s3_parts: bool,
) -> Result<HashMap<ContentDigest, PreparedBlobRead>, PortError> {
    let unique: Vec<ContentDigest> = {
        let mut seen = BTreeSet::new();
        digests
            .iter()
            .copied()
            .filter(|d| seen.insert(*d))
            .collect()
    };
    if unique.is_empty() {
        return Ok(HashMap::new());
    }

    let mut plans: HashMap<ContentDigest, (PreparedBlobRead, u32)> =
        HashMap::with_capacity(unique.len());
    for chunk in unique.chunks(128) {
        let rows: Vec<(Vec<u8>, i64, String, String, String, i32)> = match tx {
            BackendConn::Sqlite(conn) => {
                let mut qb = sqlx::QueryBuilder::new(
                    "SELECT bc.content_blake3, bc.raw_size, bc.blob_state, bc.current_publication_id, \
                            bp.state AS pub_state, bp.part_count \
                     FROM blob_catalog bc \
                     JOIN blob_publications bp \
                       ON bp.space_id = bc.space_id AND bp.publication_id = bc.current_publication_id \
                     WHERE bc.space_id = ",
                );
                qb.push_bind(space_id.as_str());
                qb.push(" AND bc.admission_state = 'open' AND bc.ref_count > 0 AND bc.content_blake3 IN (");
                let mut sep = qb.separated(", ");
                for d in chunk {
                    sep.push_bind(d.as_bytes().as_slice());
                }
                qb.push(")");
                let fetched = qb.build().fetch_all(&mut **conn).await.map_err(|err| {
                    internal_not_committed("sqlite_load_blob_batch_meta", err.to_string())
                })?;
                fetched
                    .into_iter()
                    .map(|r| {
                        (
                            r.get("content_blake3"),
                            r.get("raw_size"),
                            r.get("blob_state"),
                            r.get("current_publication_id"),
                            r.get("pub_state"),
                            r.get::<i64, _>("part_count") as i32,
                        )
                    })
                    .collect()
            }
            BackendConn::Postgres(conn) => {
                let digest_vecs: Vec<Vec<u8>> =
                    chunk.iter().map(|d| d.as_bytes().to_vec()).collect();
                let fetched = sqlx::query(
                    "SELECT bc.content_blake3, bc.raw_size, bc.blob_state, bc.current_publication_id, \
                            bp.state AS pub_state, bp.part_count \
                     FROM blob_catalog bc \
                     JOIN blob_publications bp \
                       ON bp.space_id = bc.space_id AND bp.publication_id = bc.current_publication_id \
                     WHERE bc.space_id = $1 AND bc.admission_state = 'open' AND bc.ref_count > 0 \
                       AND bc.content_blake3 = ANY($2)",
                )
                .bind(space_id.as_str())
                .bind(&digest_vecs)
                .fetch_all(&mut **conn)
                .await
                .map_err(|err| crate::runtime::pg_read_error("pg_load_blob_batch_meta", err))?;
                fetched
                    .into_iter()
                    .map(|r| {
                        (
                            r.get("content_blake3"),
                            r.get("raw_size"),
                            r.get("blob_state"),
                            r.get("current_publication_id"),
                            r.get("pub_state"),
                            r.get("part_count"),
                        )
                    })
                    .collect()
            }
        };

        for (digest_bytes, raw_sz, blob_state, pub_id, pub_state, part_cnt) in rows {
            if blob_state != "active" || pub_state != "active" {
                continue;
            }
            let arr: [u8; 32] = digest_bytes.try_into().map_err(|_| {
                internal_not_committed("corrupt_blob_batch_digest", "content_blake3 != 32B")
            })?;
            let raw_size = u64::try_from(raw_sz).map_err(|_| {
                internal_not_committed("corrupt_blob_batch_size", "negative raw_size")
            })?;
            let part_count = u32::try_from(part_cnt).map_err(|_| {
                internal_not_committed("corrupt_blob_batch_parts", "negative part_count")
            })?;
            let digest = ContentDigest::from_bytes(arr);
            plans.insert(
                digest,
                (
                    PreparedBlobRead {
                        digest,
                        raw_size,
                        publication_id: pub_id,
                        s3_parts: Vec::new(),
                    },
                    part_count,
                ),
            );
        }
    }

    if include_s3_parts && !plans.is_empty() {
        let mut pub_to_digests: HashMap<String, Vec<ContentDigest>> = HashMap::new();
        for (digest, (plan, _)) in &plans {
            pub_to_digests
                .entry(plan.publication_id.clone())
                .or_default()
                .push(*digest);
        }
        let pub_ids: Vec<String> = pub_to_digests.keys().cloned().collect();
        let mut parts_by_pub: HashMap<String, Vec<S3ManifestPart>> =
            HashMap::with_capacity(pub_ids.len());
        for chunk in pub_ids.chunks(128) {
            type BlobBatchRow = (String, i32, i64, i64, Vec<u8>, String, i32);
            let raw_rows: Vec<BlobBatchRow> = match tx {
                BackendConn::Sqlite(conn) => {
                    let mut qb = sqlx::QueryBuilder::new(
                        "SELECT publication_id, part_index, raw_size, compressed_size, \
                                part_blake3, physical_key, upload_confirmed \
                         FROM blob_parts WHERE space_id = ",
                    );
                    qb.push_bind(space_id.as_str());
                    qb.push(" AND publication_id IN (");
                    let mut sep = qb.separated(", ");
                    for pid in chunk {
                        sep.push_bind(pid.as_str());
                    }
                    qb.push(") ORDER BY publication_id ASC, part_index ASC");
                    let fetched = qb.build().fetch_all(&mut **conn).await.map_err(|err| {
                        internal_not_committed("sqlite_load_s3_parts_batch", err.to_string())
                    })?;
                    fetched
                        .into_iter()
                        .map(|r| {
                            (
                                r.get("publication_id"),
                                r.get::<i64, _>("part_index") as i32,
                                r.get("raw_size"),
                                r.get("compressed_size"),
                                r.get("part_blake3"),
                                r.get("physical_key"),
                                r.get::<i64, _>("upload_confirmed") as i32,
                            )
                        })
                        .collect()
                }
                BackendConn::Postgres(conn) => {
                    let fetched = sqlx::query(
                        "SELECT publication_id, part_index, raw_size, compressed_size, \
                                part_blake3, physical_key, upload_confirmed \
                         FROM blob_parts \
                         WHERE space_id = $1 AND publication_id = ANY($2) \
                         ORDER BY publication_id ASC, part_index ASC",
                    )
                    .bind(space_id.as_str())
                    .bind(chunk)
                    .fetch_all(&mut **conn)
                    .await
                    .map_err(|err| crate::runtime::pg_read_error("pg_load_s3_parts_batch", err))?;
                    fetched
                        .into_iter()
                        .map(|r| {
                            (
                                r.get("publication_id"),
                                r.get("part_index"),
                                r.get("raw_size"),
                                r.get("compressed_size"),
                                r.get("part_blake3"),
                                r.get("physical_key"),
                                r.get("upload_confirmed"),
                            )
                        })
                        .collect()
                }
            };
            for (pid, idx, raw_sz, comp_sz, digest_bytes, key, confirmed) in raw_rows {
                if confirmed != 1 {
                    return Err(internal_not_committed(
                        "corrupt_s3_unconfirmed_part",
                        format!("part {idx} in active publication not upload_confirmed"),
                    ));
                }
                let entry = parts_by_pub.entry(pid).or_default();
                let expected_idx = entry.len();
                if idx < 0 || idx as usize != expected_idx {
                    return Err(internal_not_committed(
                        "corrupt_s3_part_sequence",
                        format!("expected part index {expected_idx}, found {idx}"),
                    ));
                }
                let arr: [u8; 32] = digest_bytes.try_into().map_err(|_| {
                    internal_not_committed("corrupt_part_digest", "part_blake3 != 32B")
                })?;
                entry.push(S3ManifestPart {
                    part_index: idx as u32,
                    raw_size: raw_sz as u64,
                    compressed_size: comp_sz as u64,
                    part_blake3: ContentDigest::from_bytes(arr),
                    physical_key: key,
                });
            }
        }
        for (plan, expected_part_count) in plans.values_mut() {
            let parts = parts_by_pub
                .get(&plan.publication_id)
                .cloned()
                .unwrap_or_default();
            if parts.len() != *expected_part_count as usize {
                return Err(internal_not_committed(
                    "corrupt_s3_manifest_count",
                    format!(
                        "expected {} parts, found {}",
                        *expected_part_count,
                        parts.len()
                    ),
                ));
            }
            plan.s3_parts = parts;
        }
    }

    Ok(plans
        .into_iter()
        .map(|(digest, (plan, _))| (digest, plan))
        .collect())
}

// A provisional discard uses its unique publication ID as retirement ID. It owns
// exactly those immutable part keys; digest-wide GC may run independently.
async fn record_publication_discard_tx(
    tx: &mut BackendConn<'_>,
    scope: &HistoryScope,
    epoch: LeaseEpoch,
    publication: &str,
) -> Result<(), PortError> {
    const PLAN: &str = "INSERT INTO blob_retirements
        (space_id,retirement_id,history_incarnation,owner_epoch,reason,purge_id,status,created_at_ms,completed_at_ms)
        VALUES ($1,$2,$3,$4,'gc',NULL,'pending',$5,NULL)";
    const PARTS: &str = "INSERT INTO blob_retirement_targets
        (space_id,retirement_id,publication_id,part_index,content_blake3,codec,physical_key,marker_verified,data_version_ids_json,versions_deleted,target_completed)
        SELECT p.space_id,p.publication_id,p.publication_id,b.part_index,p.content_blake3,p.codec,b.physical_key,0,NULL,0,0
        FROM blob_publications p JOIN blob_parts b ON b.space_id=p.space_id AND b.publication_id=p.publication_id
        WHERE p.space_id=$1 AND p.publication_id=$2";
    let now = now_unix_ms()?;
    let sid = scope.space_id.as_str();
    let inc = scope.incarnation.as_bytes().as_slice();
    let epoch = epoch.get() as i64;
    match tx {
        BackendConn::Sqlite(conn) => {
            sqlx::query(PLAN)
                .bind(sid)
                .bind(publication)
                .bind(inc)
                .bind(epoch)
                .bind(now)
                .execute(&mut **conn)
                .await
                .map_err(|err| {
                    internal_not_committed("plan_publication_discard", err.to_string())
                })?;
            sqlx::query(PARTS)
                .bind(sid)
                .bind(publication)
                .execute(&mut **conn)
                .await
                .map(|_| ())
        }
        BackendConn::Postgres(conn) => {
            sqlx::query(PLAN)
                .bind(sid)
                .bind(publication)
                .bind(inc)
                .bind(epoch)
                .bind(now)
                .execute(&mut **conn)
                .await
                .map_err(|err| {
                    internal_not_committed("plan_publication_discard", err.to_string())
                })?;
            sqlx::query(PARTS)
                .bind(sid)
                .bind(publication)
                .execute(&mut **conn)
                .await
                .map(|_| ())
        }
    }
    .map_err(|err| internal_not_committed("plan_publication_discard_parts", err.to_string()))?;
    // Queue immediately, independent of clock skew between the host and SQL.
    // The ticket pins the plan until drop. Binding deletes both rows by cascade.
    gc_retry::enqueue_tx(tx, &scope.space_id, publication, 0).await
}

async fn disarm_publication_discard_tx(
    tx: &mut BackendConn<'_>,
    space: &SpaceId,
    publication: &str,
) -> Result<(), PortError> {
    for sql in [
        "DELETE FROM blob_retirement_targets WHERE space_id=$1 AND retirement_id=$2",
        "DELETE FROM blob_retirements WHERE space_id=$1 AND retirement_id=$2",
    ] {
        match tx {
            BackendConn::Sqlite(conn) => sqlx::query(sql)
                .bind(space.as_str())
                .bind(publication)
                .execute(&mut **conn)
                .await
                .map(|_| ()),
            BackendConn::Postgres(conn) => sqlx::query(sql)
                .bind(space.as_str())
                .bind(publication)
                .execute(&mut **conn)
                .await
                .map(|_| ()),
        }
        .map_err(|err| internal_not_committed("disarm_publication_discard", err.to_string()))?;
    }
    Ok(())
}

// The unlink worker already knows the exact target. Looking it up by digest
// would revisit every completed retirement of identical content.
const PENDING_LOCAL_TARGET_SQL: &str =
    "SELECT EXISTS (
        SELECT 1 FROM blob_retirement_targets t
        JOIN blob_retirements r ON r.space_id=t.space_id AND r.retirement_id=t.retirement_id
        JOIN blob_catalog c ON c.space_id=t.space_id AND c.content_blake3=t.content_blake3
        WHERE t.space_id=?1 AND r.history_incarnation=?2 AND t.content_blake3=?3
          AND t.retirement_id=?4 AND t.publication_id=?5 AND t.part_index=?6
          AND ?4<>?5 AND t.target_completed=0 AND r.status='pending' AND c.admission_state='retiring'
    )";

#[cfg(feature = "test-support")]
#[doc(hidden)]
pub const PENDING_LOCAL_TARGET_SQLITE_SQL: &str = PENDING_LOCAL_TARGET_SQL;

// Admission closes atomically with a digest retirement and reopens at finalization.
// Skip historical targets on a new retirement. A retry must still find a pending
// plan after its last part completed, so do not filter on target_completed.
const PENDING_RETIREMENT_FOR_DIGEST_SQLITE: &str =
    "SELECT r.retirement_id FROM blob_catalog c
        CROSS JOIN blob_retirement_targets t INDEXED BY idx_blob_retirement_targets_digest
            ON t.space_id = c.space_id AND t.content_blake3 = c.content_blake3
        CROSS JOIN blob_retirements r ON r.space_id = t.space_id AND r.retirement_id = t.retirement_id
        WHERE c.space_id = $1 AND r.history_incarnation = $2 AND c.content_blake3 = $3
        AND c.admission_state = 'retiring' AND t.retirement_id <> t.publication_id AND r.status = 'pending'
        ORDER BY r.created_at_ms, r.retirement_id LIMIT 1";

const PENDING_RETIREMENT_FOR_DIGEST_POSTGRES: &str =
    "SELECT r.retirement_id FROM blob_retirement_targets t
        JOIN blob_retirements r ON r.space_id = t.space_id AND r.retirement_id = t.retirement_id
        WHERE t.space_id = $1 AND r.history_incarnation = $2 AND t.content_blake3 = $3
        AND t.retirement_id <> t.publication_id AND r.status = 'pending'
        AND EXISTS (SELECT 1 FROM blob_catalog WHERE space_id = $1 AND content_blake3 = $3
                    AND admission_state = 'retiring')
        ORDER BY r.created_at_ms, r.retirement_id LIMIT 1";

// Repeat both exclusions so SQLite can prove the partial index predicate.
const FINALIZE_PUBLICATIONS: &str = "UPDATE blob_publications
        SET state = 'retired', updated_at_ms = $1
        WHERE space_id = $2 AND content_blake3 = $3
          AND state <> 'active' AND state <> 'retired' AND state = 'retiring'
          AND publication_id IN (SELECT t.publication_id FROM blob_retirement_targets t
              WHERE t.space_id = blob_publications.space_id AND t.retirement_id = $4)";

#[cfg(feature = "test-support")]
#[doc(hidden)]
pub const FINALIZE_PUBLICATIONS_SQL: &str = FINALIZE_PUBLICATIONS;

const RETIRE_UNUSED_DIGEST_BODY_SQL: &str =
    "UPDATE blob_catalog SET blob_state='retired', touched_at_ms=$1
        WHERE space_id=$2 AND content_blake3=$3 AND admission_state='open' AND blob_state='staging'
        AND ref_count=0 AND current_publication_id IS NULL
        AND NOT EXISTS (
            SELECT 1 FROM blob_publications WHERE space_id=$2 AND content_blake3=$3 AND state = 'active'
        )
        AND NOT EXISTS (
            SELECT 1 FROM blob_publications WHERE space_id=$2 AND content_blake3=$3 AND state <> 'active' AND state <> 'retired'
        )";

#[cfg(feature = "test-support")]
#[doc(hidden)]
pub const PENDING_RETIREMENT_FOR_DIGEST_SQLITE_SQL: &str = PENDING_RETIREMENT_FOR_DIGEST_SQLITE;

#[cfg(feature = "test-support")]
#[doc(hidden)]
pub const PENDING_RETIREMENT_FOR_DIGEST_POSTGRES_SQL: &str = PENDING_RETIREMENT_FOR_DIGEST_POSTGRES;

#[cfg(feature = "test-support")]
#[doc(hidden)]
pub const RETIRE_UNUSED_DIGEST_SQL: &str = RETIRE_UNUSED_DIGEST_BODY_SQL;

#[cfg(not(feature = "test-support"))]
const PENDING_RETIREMENT_FOR_DIGEST_SQLITE_SQL: &str = PENDING_RETIREMENT_FOR_DIGEST_SQLITE;

#[cfg(not(feature = "test-support"))]
const PENDING_RETIREMENT_FOR_DIGEST_POSTGRES_SQL: &str = PENDING_RETIREMENT_FOR_DIGEST_POSTGRES;

#[cfg(not(feature = "test-support"))]
const RETIRE_UNUSED_DIGEST_SQL: &str = RETIRE_UNUSED_DIGEST_BODY_SQL;

async fn pending_retirement_for_digest_tx(
    tx: &mut BackendConn<'_>,
    scope: &HistoryScope,
    digest: ContentDigest,
) -> Result<Option<String>, PortError> {
    match tx {
        BackendConn::Sqlite(conn) => {
            sqlx::query_scalar(PENDING_RETIREMENT_FOR_DIGEST_SQLITE_SQL)
                .bind(scope.space_id.as_str())
                .bind(scope.incarnation.as_bytes().as_slice())
                .bind(digest.as_bytes().as_slice())
                .fetch_optional(&mut **conn)
                .await
        }
        BackendConn::Postgres(conn) => {
            sqlx::query_scalar(PENDING_RETIREMENT_FOR_DIGEST_POSTGRES_SQL)
                .bind(scope.space_id.as_str())
                .bind(scope.incarnation.as_bytes().as_slice())
                .bind(digest.as_bytes().as_slice())
                .fetch_optional(&mut **conn)
                .await
        }
    }
    .map_err(|err| crate::runtime::pg_read_error("find_pending_digest_retirement", err))
}

pub(crate) async fn initiate_digest_retirement_tx(
    tx: &mut BackendConn<'_>,
    scope: &HistoryScope,
    active_epoch: LeaseEpoch,
    digest: ContentDigest,
    reason: RetirementReason,
    purge_id: Option<&str>,
) -> Result<Option<String>, PortError> {
    let reachable = count_reachable_refs_tx(tx, &scope.space_id, digest).await?;
    if reachable > 0 {
        // Shared digest still has live authorized references; keep intact!
        return Ok(None);
    }

    if let Some(pending) = pending_retirement_for_digest_tx(tx, scope, digest).await? {
        return Ok(Some(pending));
    }

    let now_ms = now_unix_ms()?;
    let ret_id = new_prefixed_hex_id("ret_")?;
    let epoch_i64 = active_epoch.get() as i64;

    // Collect all non-retired publications (`staging`, `active`, `retiring`) for this digest.
    let pubs: Vec<(String, String)> = match tx {
        BackendConn::Sqlite(conn) => {
            let rows = sqlx::query(
                "SELECT publication_id, codec FROM blob_publications
                 WHERE space_id = ? AND content_blake3 = ? AND state = 'active'
                 UNION ALL
                 SELECT publication_id, codec FROM blob_publications
                 WHERE space_id = ? AND content_blake3 = ? AND state <> 'active'
                   AND state <> 'retired' AND state IN ('staging', 'retiring')",
            )
            .bind(scope.space_id.as_str())
            .bind(digest.as_bytes().as_slice())
            .bind(scope.space_id.as_str())
            .bind(digest.as_bytes().as_slice())
            .fetch_all(&mut **conn)
            .await
            .map_err(|err| internal_not_committed("sqlite_list_ret_pubs", err.to_string()))?;
            rows.into_iter()
                .map(|r| (r.get("publication_id"), r.get("codec")))
                .collect()
        }
        BackendConn::Postgres(conn) => {
            let rows = sqlx::query(
                "SELECT publication_id, codec FROM blob_publications
                 WHERE space_id = $1 AND content_blake3 = $2 AND state = 'active'
                 UNION ALL
                 SELECT publication_id, codec FROM blob_publications
                 WHERE space_id = $1 AND content_blake3 = $2 AND state <> 'active'
                   AND state <> 'retired' AND state IN ('staging', 'retiring')",
            )
            .bind(scope.space_id.as_str())
            .bind(digest.as_bytes().as_slice())
            .fetch_all(&mut **conn)
            .await
            .map_err(|err| internal_not_committed("pg_list_ret_pubs", err.to_string()))?;
            rows.into_iter()
                .map(|r| (r.get("publication_id"), r.get("codec")))
                .collect()
        }
    };

    // Every committed local or S3 blob belongs to a registered publication; crash-leftover
    // uncommitted local orphans are reclaimed at startup under DataRootOwnerLock.
    if pubs.is_empty() {
        return Ok(None);
    }

    // A paired backup may have captured the last reference before redaction.
    // Close peer admission now but retain the exact publication it needs until
    // physical retirement can run after the hold is released.
    match tx {
        BackendConn::Sqlite(conn) => {
            sqlx::query(
                "UPDATE blob_catalog
                 SET admission_state = 'retiring', ref_count = 0, touched_at_ms = ?
                 WHERE space_id = ? AND content_blake3 = ?",
            )
            .bind(now_ms)
            .bind(scope.space_id.as_str())
            .bind(digest.as_bytes().as_slice())
            .execute(&mut **conn)
            .await
            .map_err(|err| internal_not_committed("sqlite_close_cat_adm", err.to_string()))?;
        }
        BackendConn::Postgres(conn) => {
            sqlx::query(
                "UPDATE blob_catalog
                 SET admission_state = 'retiring', ref_count = 0, touched_at_ms = $1
                 WHERE space_id = $2 AND content_blake3 = $3",
            )
            .bind(now_ms)
            .bind(scope.space_id.as_str())
            .bind(digest.as_bytes().as_slice())
            .execute(&mut **conn)
            .await
            .map_err(|err| internal_not_committed("pg_close_cat_adm", err.to_string()))?;
        }
    }

    // Seal all candidate publications into `retiring`.
    match tx {
        BackendConn::Sqlite(conn) => {
            for (pub_id, _) in &pubs {
                sqlx::query(
                    "UPDATE blob_publications
                     SET state = 'retiring', manifest_sealed = 1, updated_at_ms = ?
                     WHERE space_id = ? AND publication_id = ? AND state IN ('staging', 'active')",
                )
                .bind(now_ms)
                .bind(scope.space_id.as_str())
                .bind(pub_id)
                .execute(&mut **conn)
                .await
                .map_err(|err| internal_not_committed("sqlite_seal_ret_pubs", err.to_string()))?;
            }

            sqlx::query(
                "INSERT INTO blob_retirements (
                    space_id, retirement_id, history_incarnation, owner_epoch,
                    reason, purge_id, status, created_at_ms, completed_at_ms
                ) VALUES (?, ?, ?, ?, ?, ?, 'pending', ?, NULL)",
            )
            .bind(scope.space_id.as_str())
            .bind(&ret_id)
            .bind(scope.incarnation.as_bytes().as_slice())
            .bind(epoch_i64)
            .bind(reason.as_db_str())
            .bind(purge_id)
            .bind(now_ms)
            .execute(&mut **conn)
            .await
            .map_err(|err| internal_not_committed("sqlite_insert_retirement", err.to_string()))?;
        }
        BackendConn::Postgres(conn) => {
            for (pub_id, _) in &pubs {
                sqlx::query(
                    "UPDATE blob_publications
                     SET state = 'retiring', manifest_sealed = 1, updated_at_ms = $1
                     WHERE space_id = $2 AND publication_id = $3 AND state IN ('staging', 'active')",
                )
                .bind(now_ms)
                .bind(scope.space_id.as_str())
                .bind(pub_id)
                .execute(&mut **conn)
                .await
                .map_err(|err| internal_not_committed("pg_seal_ret_pubs", err.to_string()))?;
            }

            sqlx::query(
                "INSERT INTO blob_retirements (
                    space_id, retirement_id, history_incarnation, owner_epoch,
                    reason, purge_id, status, created_at_ms, completed_at_ms
                ) VALUES ($1, $2, $3, $4, $5, $6, 'pending', $7, NULL)",
            )
            .bind(scope.space_id.as_str())
            .bind(&ret_id)
            .bind(scope.incarnation.as_bytes().as_slice())
            .bind(epoch_i64)
            .bind(reason.as_db_str())
            .bind(purge_id)
            .bind(now_ms)
            .execute(&mut **conn)
            .await
            .map_err(|err| internal_not_committed("pg_insert_retirement", err.to_string()))?;
        }
    }

    for (pub_id, codec_raw) in pubs {
        let codec = BlobCodecTag::from_db_str(&codec_raw)?;
        match codec {
            BlobCodecTag::LocalZstdV1 => {
                let local_rel_key = format!(
                    "blobs/{}/{}/{pub_id}.zst",
                    scope.space_id.as_str(),
                    local_blob_shard(&pub_id),
                );
                insert_retirement_target_tx(
                    tx,
                    &scope.space_id,
                    &ret_id,
                    &pub_id,
                    0,
                    digest,
                    BlobCodecTag::LocalZstdV1,
                    &local_rel_key,
                )
                .await?;
            }
            BlobCodecTag::S3ChunkedV1 => {
                // Include EVERY registered part (including upload_confirmed = 0)!
                let parts: Vec<(i32, String)> = match tx {
                    BackendConn::Sqlite(conn) => {
                        let rows = sqlx::query(
                            "SELECT part_index, physical_key FROM blob_parts
                             WHERE space_id = ? AND publication_id = ?
                             ORDER BY part_index ASC",
                        )
                        .bind(scope.space_id.as_str())
                        .bind(&pub_id)
                        .fetch_all(&mut **conn)
                        .await
                        .map_err(|err| {
                            internal_not_committed("sqlite_ret_parts", err.to_string())
                        })?;
                        rows.into_iter()
                            .map(|r| (r.get::<i64, _>("part_index") as i32, r.get("physical_key")))
                            .collect()
                    }
                    BackendConn::Postgres(conn) => {
                        let rows = sqlx::query(
                            "SELECT part_index, physical_key FROM blob_parts
                             WHERE space_id = $1 AND publication_id = $2
                             ORDER BY part_index ASC",
                        )
                        .bind(scope.space_id.as_str())
                        .bind(&pub_id)
                        .fetch_all(&mut **conn)
                        .await
                        .map_err(|err| internal_not_committed("pg_ret_parts", err.to_string()))?;
                        rows.into_iter()
                            .map(|r| (r.get("part_index"), r.get("physical_key")))
                            .collect()
                    }
                };
                for (part_idx, key) in parts {
                    insert_retirement_target_tx(
                        tx,
                        &scope.space_id,
                        &ret_id,
                        &pub_id,
                        part_idx as u32,
                        digest,
                        BlobCodecTag::S3ChunkedV1,
                        &key,
                    )
                    .await?;
                }
            }
        }
    }

    Ok(Some(ret_id))
}

#[allow(clippy::too_many_arguments)]
async fn insert_retirement_target_tx(
    tx: &mut BackendConn<'_>,
    space_id: &SpaceId,
    retirement_id: &str,
    publication_id: &str,
    part_index: u32,
    digest: ContentDigest,
    codec: BlobCodecTag,
    physical_key: &str,
) -> Result<(), PortError> {
    match tx {
        BackendConn::Sqlite(conn) => {
            sqlx::query(
                "INSERT INTO blob_retirement_targets (
                    space_id, retirement_id, publication_id, part_index,
                    content_blake3, codec, physical_key,
                    marker_verified, data_version_ids_json, versions_deleted, target_completed
                ) VALUES (?, ?, ?, ?, ?, ?, ?, 0, NULL, 0, 0)",
            )
            .bind(space_id.as_str())
            .bind(retirement_id)
            .bind(publication_id)
            .bind(part_index as i64)
            .bind(digest.as_bytes().as_slice())
            .bind(codec.as_db_str())
            .bind(physical_key)
            .execute(&mut **conn)
            .await
            .map_err(|err| internal_not_committed("sqlite_insert_ret_target", err.to_string()))?;
        }
        BackendConn::Postgres(conn) => {
            sqlx::query(
                "INSERT INTO blob_retirement_targets (
                    space_id, retirement_id, publication_id, part_index,
                    content_blake3, codec, physical_key,
                    marker_verified, data_version_ids_json, versions_deleted, target_completed
                ) VALUES ($1, $2, $3, $4, $5, $6, $7, 0, NULL, 0, 0)",
            )
            .bind(space_id.as_str())
            .bind(retirement_id)
            .bind(publication_id)
            .bind(part_index as i32)
            .bind(digest.as_bytes().as_slice())
            .bind(codec.as_db_str())
            .bind(physical_key)
            .execute(&mut **conn)
            .await
            .map_err(|err| internal_not_committed("pg_insert_ret_target", err.to_string()))?;
        }
    }
    Ok(())
}

// Only a sealed retirement can safely replay SQL and physical I/O by ID.
// Keep constraint, schema and decoding failures terminal.
fn retirement_sql_error(stage: &'static str, err: sqlx::Error) -> PortError {
    if crate::codec::is_transient_sql_error(&err) {
        unavailable_retryable(stage, err.to_string(), Duration::from_millis(50))
    } else {
        internal_not_committed(stage, err.to_string())
    }
}

#[allow(clippy::type_complexity)]
async fn load_pending_retirement_targets_tx(
    tx: &mut BackendConn<'_>,
    scope: &HistoryScope,
    active_epoch: LeaseEpoch,
    retirement_id: &str,
) -> Result<(RetirementReason, Vec<RetirementTargetRow>), PortError> {
    let space_id = &scope.space_id;
    const ADOPT: &str = "UPDATE blob_retirements
        SET owner_epoch = CASE WHEN status = 'pending' THEN $1 ELSE owner_epoch END
        WHERE space_id = $2 AND history_incarnation = $3 AND retirement_id = $4 RETURNING reason, status";
    let epoch = active_epoch.get() as i64;
    let incarnation = scope.incarnation.as_bytes().as_slice();
    let reason_raw: Option<(String, String)> = match tx {
        BackendConn::Sqlite(conn) => {
            sqlx::query_as(ADOPT)
                .bind(epoch)
                .bind(space_id.as_str())
                .bind(incarnation)
                .bind(retirement_id)
                .fetch_optional(&mut **conn)
                .await
        }
        BackendConn::Postgres(conn) => {
            sqlx::query_as(ADOPT)
                .bind(epoch)
                .bind(space_id.as_str())
                .bind(incarnation)
                .bind(retirement_id)
                .fetch_optional(&mut **conn)
                .await
        }
    }
    .map_err(|err| retirement_sql_error("adopt_blob_retirement", err))?;

    let Some((reason_str, status_str)) = reason_raw else {
        return Err(DomainError::ResourceNotFound.into());
    };
    let reason = match reason_str.as_str() {
        "purge" => RetirementReason::Purge,
        "gc" => RetirementReason::Gc,
        other => {
            return Err(internal_not_committed(
                "corrupt_ret_reason",
                format!("unknown reason '{other}'"),
            ));
        }
    };
    if status_str == "completed" {
        return Ok((reason, Vec::new()));
    }

    let raw_targets: Vec<(
        String,
        i32,
        Vec<u8>,
        String,
        String,
        i32,
        Option<String>,
        i32,
        i32,
    )> = match tx {
        BackendConn::Sqlite(conn) => {
            let rows = sqlx::query(
                "SELECT publication_id, part_index, content_blake3, codec, physical_key,
                        marker_verified, data_version_ids_json, versions_deleted, target_completed
                 FROM blob_retirement_targets
                 WHERE space_id = ? AND retirement_id = ?
                 ORDER BY publication_id ASC, part_index ASC",
            )
            .bind(space_id.as_str())
            .bind(retirement_id)
            .fetch_all(&mut **conn)
            .await
            .map_err(|err| retirement_sql_error("sqlite_load_ret_targets", err))?;
            rows.into_iter()
                .map(|r| {
                    (
                        r.get("publication_id"),
                        r.get::<i64, _>("part_index") as i32,
                        r.get("content_blake3"),
                        r.get("codec"),
                        r.get("physical_key"),
                        r.get::<i64, _>("marker_verified") as i32,
                        r.get("data_version_ids_json"),
                        r.get::<i64, _>("versions_deleted") as i32,
                        r.get::<i64, _>("target_completed") as i32,
                    )
                })
                .collect()
        }
        BackendConn::Postgres(conn) => {
            let rows = sqlx::query(
                "SELECT publication_id, part_index, content_blake3, codec, physical_key,
                        marker_verified, data_version_ids_json, versions_deleted, target_completed
                 FROM blob_retirement_targets
                 WHERE space_id = $1 AND retirement_id = $2
                 ORDER BY publication_id ASC, part_index ASC",
            )
            .bind(space_id.as_str())
            .bind(retirement_id)
            .fetch_all(&mut **conn)
            .await
            .map_err(|err| retirement_sql_error("pg_load_ret_targets", err))?;
            rows.into_iter()
                .map(|r| {
                    (
                        r.get("publication_id"),
                        r.get("part_index"),
                        r.get("content_blake3"),
                        r.get("codec"),
                        r.get("physical_key"),
                        r.get("marker_verified"),
                        r.get("data_version_ids_json"),
                        r.get("versions_deleted"),
                        r.get("target_completed"),
                    )
                })
                .collect()
        }
    };

    if raw_targets.is_empty() {
        return Err(internal_not_committed(
            "missing_retirement_targets",
            "pending blob retirement has no registered targets",
        ));
    }
    let mut targets = Vec::with_capacity(raw_targets.len());
    for (pub_id, p_idx, d_bytes, c_str, key, mv, vids_json, vd, tc) in raw_targets {
        let arr: [u8; 32] = d_bytes
            .try_into()
            .map_err(|_| internal_not_committed("corrupt_ret_digest", "digest != 32B"))?;
        let data_version_ids: Option<Vec<String>> = match vids_json {
            Some(j) => Some(
                serde_json::from_str(&j)
                    .map_err(|err| internal_not_committed("corrupt_ret_vids", err.to_string()))?,
            ),
            None => None,
        };
        targets.push(RetirementTargetRow {
            publication_id: pub_id,
            part_index: p_idx as u32,
            digest: ContentDigest::from_bytes(arr),
            codec: BlobCodecTag::from_db_str(&c_str)?,
            physical_key: key,
            marker_verified: mv != 0,
            data_version_ids,
            versions_deleted: vd != 0,
            target_completed: tc != 0,
        });
    }

    Ok((reason, targets))
}

pub(crate) async fn persist_s3_target_version_ids_tx(
    tx: &mut BackendConn<'_>,
    space_id: &SpaceId,
    retirement_id: &str,
    publication_id: &str,
    part_index: u32,
    version_ids: &[String],
) -> Result<(), PortError> {
    let vids_json = serde_json::to_string(version_ids)
        .map_err(|err| internal_not_committed("encode_ret_vids", err.to_string()))?;
    match tx {
        BackendConn::Sqlite(conn) => {
            sqlx::query(
                "UPDATE blob_retirement_targets
                 SET marker_verified = 1, data_version_ids_json = COALESCE(data_version_ids_json, ?)
                 WHERE space_id = ? AND retirement_id = ? AND publication_id = ? AND part_index = ?",
            )
            .bind(&vids_json)
            .bind(space_id.as_str())
            .bind(retirement_id)
            .bind(publication_id)
            .bind(part_index as i64)
            .execute(&mut **conn)
            .await
            .map_err(|err| retirement_sql_error("sqlite_save_ret_vids", err))?;
        }
        BackendConn::Postgres(conn) => {
            sqlx::query(
                "UPDATE blob_retirement_targets
                 SET marker_verified = 1, data_version_ids_json = COALESCE(data_version_ids_json, $1)
                 WHERE space_id = $2 AND retirement_id = $3 AND publication_id = $4 AND part_index = $5",
            )
            .bind(&vids_json)
            .bind(space_id.as_str())
            .bind(retirement_id)
            .bind(publication_id)
            .bind(part_index as i32)
            .execute(&mut **conn)
            .await
            .map_err(|err| retirement_sql_error("pg_save_ret_vids", err))?;
        }
    }
    Ok(())
}

pub(crate) async fn mark_retirement_target_completed_tx(
    tx: &mut BackendConn<'_>,
    space_id: &SpaceId,
    retirement_id: &str,
    publication_id: &str,
    part_index: u32,
) -> Result<(), PortError> {
    match tx {
        BackendConn::Sqlite(conn) => {
            sqlx::query(
                "UPDATE blob_retirement_targets
                 SET marker_verified = 1, versions_deleted = 1, target_completed = 1
                 WHERE space_id = ? AND retirement_id = ? AND publication_id = ? AND part_index = ?",
            )
            .bind(space_id.as_str())
            .bind(retirement_id)
            .bind(publication_id)
            .bind(part_index as i64)
            .execute(&mut **conn)
            .await
            .map_err(|err| retirement_sql_error("sqlite_complete_ret_target", err))?;
        }
        BackendConn::Postgres(conn) => {
            sqlx::query(
                "UPDATE blob_retirement_targets
                 SET marker_verified = 1, versions_deleted = 1, target_completed = 1
                 WHERE space_id = $1 AND retirement_id = $2 AND publication_id = $3 AND part_index = $4",
            )
            .bind(space_id.as_str())
            .bind(retirement_id)
            .bind(publication_id)
            .bind(part_index as i32)
            .execute(&mut **conn)
            .await
            .map_err(|err| retirement_sql_error("pg_complete_ret_target", err))?;
        }
    }
    Ok(())
}

async fn finalize_retirement_tx(
    tx: &mut BackendConn<'_>,
    space_id: &SpaceId,
    retirement_id: &str,
) -> Result<(), PortError> {
    const PENDING: &str = "SELECT retirement_id FROM blob_retirements WHERE space_id = $1 AND retirement_id = $2 AND status = 'pending'";
    let pending: Option<String> = match tx {
        BackendConn::Sqlite(conn) => {
            sqlx::query_scalar(PENDING)
                .bind(space_id.as_str())
                .bind(retirement_id)
                .fetch_optional(&mut **conn)
                .await
        }
        BackendConn::Postgres(conn) => {
            sqlx::query_scalar(PENDING)
                .bind(space_id.as_str())
                .bind(retirement_id)
                .fetch_optional(&mut **conn)
                .await
        }
    }
    .map_err(|err| retirement_sql_error("check_retirement_status", err))?;
    if pending.is_none() {
        return Ok(());
    }
    let incomplete: i64 = match tx {
        BackendConn::Sqlite(conn) => sqlx::query_scalar(
            "SELECT COUNT(*) FROM blob_retirement_targets
             WHERE space_id = ? AND retirement_id = ? AND target_completed = 0",
        )
        .bind(space_id.as_str())
        .bind(retirement_id)
        .fetch_one(&mut **conn)
        .await
        .map_err(|err| retirement_sql_error("sqlite_check_ret_done", err))?,
        BackendConn::Postgres(conn) => sqlx::query_scalar(
            "SELECT COUNT(*)::BIGINT FROM blob_retirement_targets
             WHERE space_id = $1 AND retirement_id = $2 AND target_completed = 0",
        )
        .bind(space_id.as_str())
        .bind(retirement_id)
        .fetch_one(&mut **conn)
        .await
        .map_err(|err| retirement_sql_error("pg_check_ret_done", err))?,
    };
    if incomplete != 0 {
        return Err(internal_not_committed(
            "retirement_targets_incomplete",
            format!("{incomplete} retirement targets still incomplete"),
        ));
    }

    let now_ms = now_unix_ms()?;
    let target_digests: Vec<(Vec<u8>, i32)> = match tx {
        BackendConn::Sqlite(conn) => sqlx::query_as(
            "SELECT DISTINCT content_blake3, CASE WHEN publication_id = retirement_id THEN 1 ELSE 0 END FROM blob_retirement_targets
             WHERE space_id = ? AND retirement_id = ?",
        )
        .bind(space_id.as_str())
        .bind(retirement_id)
        .fetch_all(&mut **conn)
        .await
        .map_err(|err| retirement_sql_error("sqlite_ret_digests", err))?,
        BackendConn::Postgres(conn) => sqlx::query_as(
            "SELECT DISTINCT content_blake3, CASE WHEN publication_id = retirement_id THEN 1 ELSE 0 END FROM blob_retirement_targets
             WHERE space_id = $1 AND retirement_id = $2",
        )
        .bind(space_id.as_str())
        .bind(retirement_id)
        .fetch_all(&mut **conn)
        .await
        .map_err(|err| retirement_sql_error("pg_ret_digests", err))?,
    };

    // Keep the immutable publication audit, but a discarded upload cannot leave
    // a digest indefinitely advertised as staging. A sibling in flight still owns it.
    const RETIRE_UNUSED_DIGEST: &str = RETIRE_UNUSED_DIGEST_SQL;
    for (d_bytes, publication_only) in target_digests {
        match tx {
            BackendConn::Sqlite(conn) => {
                sqlx::query(FINALIZE_PUBLICATIONS)
                    .bind(now_ms)
                    .bind(space_id.as_str())
                    .bind(&d_bytes)
                    .bind(retirement_id)
                    .execute(&mut **conn)
                    .await
                    .map_err(|err| retirement_sql_error("sqlite_retire_pubs", err))?;
                if publication_only != 0 {
                    sqlx::query(RETIRE_UNUSED_DIGEST)
                        .bind(now_ms)
                        .bind(space_id.as_str())
                        .bind(&d_bytes)
                        .execute(&mut **conn)
                        .await
                        .map_err(|err| retirement_sql_error("retire_unused_digest", err))?;
                    continue;
                }

                sqlx::query(
                    "UPDATE blob_catalog
                     SET blob_state = 'retired', admission_state = 'open', current_publication_id = NULL, touched_at_ms = ?
                     WHERE space_id = ? AND content_blake3 = ? AND admission_state = 'retiring'",
                )
                .bind(now_ms)
                .bind(space_id.as_str())
                .bind(&d_bytes)
                .execute(&mut **conn)
                .await
                .map_err(|err| retirement_sql_error("sqlite_reopen_cat", err))?;
            }
            BackendConn::Postgres(conn) => {
                sqlx::query(FINALIZE_PUBLICATIONS)
                    .bind(now_ms)
                    .bind(space_id.as_str())
                    .bind(&d_bytes)
                    .bind(retirement_id)
                    .execute(&mut **conn)
                    .await
                    .map_err(|err| retirement_sql_error("pg_retire_pubs", err))?;
                if publication_only != 0 {
                    sqlx::query(RETIRE_UNUSED_DIGEST)
                        .bind(now_ms)
                        .bind(space_id.as_str())
                        .bind(&d_bytes)
                        .execute(&mut **conn)
                        .await
                        .map_err(|err| retirement_sql_error("retire_unused_digest", err))?;
                    continue;
                }

                sqlx::query(
                    "UPDATE blob_catalog
                     SET blob_state = 'retired', admission_state = 'open', current_publication_id = NULL, touched_at_ms = $1
                     WHERE space_id = $2 AND content_blake3 = $3 AND admission_state = 'retiring'",
                )
                .bind(now_ms)
                .bind(space_id.as_str())
                .bind(&d_bytes)
                .execute(&mut **conn)
                .await
                .map_err(|err| retirement_sql_error("pg_reopen_cat", err))?;
            }
        }
    }

    gc_retry::remove_tx(tx, space_id, retirement_id).await?;
    match tx {
        BackendConn::Sqlite(conn) => {
            sqlx::query(
                "UPDATE blob_retirements SET status = 'completed', completed_at_ms = ?
                 WHERE space_id = ? AND retirement_id = ?",
            )
            .bind(now_ms)
            .bind(space_id.as_str())
            .bind(retirement_id)
            .execute(&mut **conn)
            .await
            .map_err(|err| retirement_sql_error("sqlite_complete_ret", err))?;
        }
        BackendConn::Postgres(conn) => {
            sqlx::query(
                "UPDATE blob_retirements SET status = 'completed', completed_at_ms = $1
                 WHERE space_id = $2 AND retirement_id = $3",
            )
            .bind(now_ms)
            .bind(space_id.as_str())
            .bind(retirement_id)
            .execute(&mut **conn)
            .await
            .map_err(|err| retirement_sql_error("pg_complete_ret", err))?;
        }
    }

    Ok(())
}

#[cfg(test)]
#[tokio::test]
async fn sqlite_retirement_retries_interrupted_reads_but_stops_on_schema_errors() {
    use retirement_worker::retry_after;
    use sqlx::Connection;

    let mut db = sqlx::SqliteConnection::connect("sqlite::memory:")
        .await
        .unwrap();
    let space = SpaceId::from_bytes([6; 16]);
    let missing = finalize_retirement_tx(&mut BackendConn::Sqlite(&mut db), &space, "r")
        .await
        .unwrap_err();
    assert_eq!(retry_after(&missing), None);

    sqlx::raw_sql(crate::schema::SQLITE_BASELINE_DDL)
        .execute(&mut db)
        .await
        .unwrap();
    db.lock_handle()
        .await
        .unwrap()
        .set_progress_handler(1, || false);
    let interrupted = finalize_retirement_tx(&mut BackendConn::Sqlite(&mut db), &space, "r")
        .await
        .unwrap_err();
    assert!(retry_after(&interrupted).is_some());
    db.lock_handle().await.unwrap().remove_progress_handler();
    finalize_retirement_tx(&mut BackendConn::Sqlite(&mut db), &space, "r")
        .await
        .unwrap();
}

#[cfg(test)]
mod zero_ref_tests {
    use super::gc::{SQLITE_ZERO_REF_PAGE, SQLITE_ZERO_REF_UPPER};
    use rusqlite::{Connection, OptionalExtension, StatementStatus, params};

    #[test]
    fn zero_ref_pages_skip_live_catalog_and_page_tied_timestamps() {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch(crate::schema::SQLITE_BASELINE_DDL)
            .unwrap();
        let mut insert = db
            .prepare("INSERT INTO blob_catalog (space_id, content_blake3, raw_size, compressed_size, ref_count,
                current_publication_id, admission_state, blob_state, touched_at_ms)
                VALUES ('s',?1,1,1,?2,NULL,'open','active',?3)")
            .unwrap();
        for n in 0..10_000u32 {
            let digest = *blake3::hash(&n.to_be_bytes()).as_bytes();
            insert.execute(params![digest.as_slice(), 1, 0]).unwrap();
        }
        let mut upper = db.prepare(SQLITE_ZERO_REF_UPPER).unwrap();
        assert!(
            upper
                .query_row(params!["s"], |r| Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, Vec<u8>>(1)?
                )))
                .optional()
                .unwrap()
                .is_none()
        );
        assert!(upper.get_status(StatementStatus::VmStep) < 100);
        let mut page = db.prepare(SQLITE_ZERO_REF_PAGE).unwrap();
        assert!(
            page.query(params![
                "s",
                i64::MIN,
                &[] as &[u8],
                i64::MAX,
                &[0xffu8; 32] as &[u8],
                128
            ])
            .unwrap()
            .next()
            .unwrap()
            .is_none()
        );
        assert!(page.get_status(StatementStatus::VmStep) < 100);
        let mut expected = Vec::new();
        for n in 10_000..10_257u32 {
            let digest = *blake3::hash(&n.to_be_bytes()).as_bytes();
            insert
                .execute(params![digest.as_slice(), 0, i64::MIN])
                .unwrap();
            expected.push(digest.to_vec());
        }
        expected.sort();
        let (max_touched, max_digest): (i64, Vec<u8>) = upper
            .query_row(params!["s"], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap();
        // Rows arriving above the captured upper bound (same timestamp with larger
        // digest, or later timestamp) must be excluded by the bounded page query.
        assert_ne!(max_digest.as_slice(), &[0xffu8; 32]);
        insert
            .execute(params![[0xffu8; 32].as_slice(), 0, max_touched])
            .unwrap();
        insert
            .execute(params![[0x00u8; 32].as_slice(), 0, max_touched + 1])
            .unwrap();
        let mut seen = Vec::new();
        let mut after = (i64::MIN, Vec::new());
        loop {
            let rows: Vec<(i64, Vec<u8>)> = page
                .query_map(
                    params!["s", after.0, &after.1, max_touched, &max_digest, 128],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .unwrap()
                .collect::<Result<_, _>>()
                .unwrap();
            let Some(last) = rows.last() else { break };
            after = last.clone();
            seen.extend(rows.into_iter().map(|(_, digest)| digest));
        }
        assert_eq!(seen, expected);
    }
}

#[cfg(test)]
#[tokio::test]
async fn bulk_staging_closes_files_without_publishing_partial_windows() {
    use crate::{CanonicalConfig, CanonicalRuntime};
    use notarium_core::{epoch::DataRoot, ids::InstallationId};

    let path = std::env::temp_dir().join(new_prefixed_hex_id("cas-bulk-").unwrap());
    let root = DataRoot::new(&path);
    let config = CanonicalConfig::local_default(InstallationId::from_bytes([7; 16]), root.clone());
    let (store, runtime) = CanonicalRuntime::open(config).await.unwrap();
    let local = store.local_store_arc().unwrap();
    let space = SpaceId::from_bytes([8; 16]);
    let frame: Arc<[u8]> = encode_zstd_level3(b"batch").unwrap().into();
    let staging = path.join("blobs/.staging");
    // More publications than the standard 1,024 open-file limit, plus
    // a duplicate ticket and a final partial window.
    let mut batch: Vec<_> = (0..1_025)
        .map(|i| {
            DeferredLocalStaging::new(
                Arc::clone(&local),
                space.clone(),
                format!("pub_{i:032x}"),
                Arc::clone(&frame),
            )
        })
        .collect();
    batch.push(batch[0].clone());
    let entries = store
        .prepare_and_sync_local_stagings_async(batch)
        .await
        .unwrap();
    assert_eq!(entries.len(), 1_025);
    assert_eq!(std::fs::read_dir(&staging).unwrap().count(), entries.len());
    assert!(local.list_all_publications().unwrap().is_empty());
    assert!(local.list_inflight_publications().unwrap().is_empty());

    // A rollback before publication must remove every staged file.
    drop(entries);
    assert_eq!(std::fs::read_dir(staging).unwrap().count(), 0);
    runtime.shutdown().await.unwrap();
    drop((local, store));
    std::fs::remove_dir_all(path).unwrap();
}

#[cfg(test)]
#[tokio::test]
async fn phase1_presync_bounds_open_files_under_sqlite_contention() {
    use crate::{CanonicalConfig, CanonicalRuntime};
    use local::MAX_PRESYNCED_OPEN_FILES;
    use notarium_core::{
        epoch::DataRoot,
        ids::{HistoryIncarnation, InstallationId},
    };

    let path = std::env::temp_dir().join(new_prefixed_hex_id("cas-presync-").unwrap());
    let staging = path.join("blobs/.staging");
    let config =
        CanonicalConfig::local_default(InstallationId::from_bytes([7; 16]), DataRoot::new(&path));
    let (store, runtime) = CanonicalRuntime::open(config).await.unwrap();
    let local = store.local_store_arc().unwrap();
    let scope = HistoryScope {
        space_id: SpaceId::from_bytes([8; 16]),
        incarnation: HistoryIncarnation::from_bytes([9; 16]),
    };
    let epoch = LeaseEpoch::new(1).unwrap();
    let writer = store.inner.writer().unwrap();
    let active = writer.enter_write_op(&scope.space_id, 32);
    assert!(writer.active_sqlite_ops_count() >= 32);

    // Keep enough deferred files for a full writer window and a partial one.
    const COUNT: usize = 200;
    let mut batch = Vec::with_capacity(COUNT);
    for i in 0..COUNT {
        let prepared = store.prepare_blob(&i.to_le_bytes()).unwrap();
        let ticket = store
            .stage_blob_for_batch_with_sql_budget(&scope, epoch, &prepared, None, None)
            .await
            .unwrap();
        let item = ticket.take_deferred_local_staging().unwrap();
        if i >= MAX_PRESYNCED_OPEN_FILES {
            assert!(item.take_presynced().is_none());
        }
        batch.push(item);
        assert_eq!(
            local.presynced_open_count(),
            (i + 1).min(MAX_PRESYNCED_OPEN_FILES)
        );
    }
    assert_eq!(
        std::fs::read_dir(&staging).unwrap().count(),
        MAX_PRESYNCED_OPEN_FILES
    );

    let entries = store
        .prepare_and_sync_local_stagings_async(batch)
        .await
        .unwrap();
    assert_eq!(entries.len(), COUNT);
    assert_eq!(std::fs::read_dir(&staging).unwrap().count(), COUNT);
    assert_eq!(local.presynced_open_count(), 0);

    // A cancelled ticket releases its slot even while synced entries await publication.
    let prepared = store.prepare_blob(b"cancelled").unwrap();
    let ticket = store
        .stage_blob_for_batch_with_sql_budget(&scope, epoch, &prepared, None, None)
        .await
        .unwrap();
    assert_eq!(local.presynced_open_count(), 1);
    drop(ticket);
    assert_eq!(local.presynced_open_count(), 0);
    drop(entries);
    assert_eq!(std::fs::read_dir(staging).unwrap().count(), 0);
    drop(active);
    runtime.shutdown().await.unwrap();
    drop((local, store));
    std::fs::remove_dir_all(path).unwrap();
}

#[cfg(test)]
#[tokio::test]
async fn local_rollback_removes_only_links_created_by_the_failed_wave() {
    use crate::{CanonicalConfig, CanonicalRuntime};
    use notarium_core::{epoch::DataRoot, ids::InstallationId};

    let path = std::env::temp_dir().join(new_prefixed_hex_id("cas-wave-rollback-").unwrap());
    let root = DataRoot::new(&path);
    let config = CanonicalConfig::local_default(InstallationId::from_bytes([7; 16]), root.clone());
    let (store, runtime) = CanonicalRuntime::open(config).await.unwrap();
    let local = store.local_store_arc().unwrap();
    let space = SpaceId::from_bytes([8; 16]);
    let frame = encode_zstd_level3(b"staged").unwrap();
    let original = encode_zstd_level3(b"concurrent publication").unwrap();

    // Marker persistence must succeed before the final link can become visible.
    let id = new_prefixed_hex_id("pub_").unwrap();
    let (_, temp) = local
        .stage_physical_file_deferred(&space, &id, &frame)
        .unwrap();
    let mut temp = temp.unwrap();
    temp.fail_marker_sync = true;
    assert!(temp.publish_into_place().is_err());
    assert!(!root.blob(&space, &id).exists());
    assert!(local.list_inflight_publications().unwrap().is_empty());
    assert_eq!(
        std::fs::read_dir(path.join("blobs/.staging"))
            .unwrap()
            .count(),
        0
    );

    // Cover a serial partial failure and concurrent chunks finishing after a failure.
    for (count, fail_unlink) in [(2, false), (2, true), (17, false), (17, true)] {
        let mut entries = Vec::new();
        let mut targets = Vec::new();
        for _ in 0..count {
            let id = new_prefixed_hex_id("pub_").unwrap();
            let (item_dirs, mut temp_file) = local
                .stage_physical_file_deferred(&space, &id, &frame)
                .unwrap();
            temp_file.as_mut().unwrap().sync_data_only().unwrap();
            entries.push(PreparedLocalStagingEntry {
                item_dirs,
                temp_file,
            });
            targets.push(root.blob(&space, &id));
        }
        let collision = if fail_unlink {
            let last = entries.last_mut().unwrap().temp_file.as_mut().unwrap();
            last.fail_staging_unlink = true;
            None
        } else {
            let path = targets.pop().unwrap();
            std::fs::write(&path, &original).unwrap();
            Some(path)
        };
        assert!(
            store
                .publish_synced_local_entries_async(entries)
                .await
                .is_err()
        );
        if let Some(collision) = collision {
            assert_eq!(std::fs::read(collision).unwrap(), original);
        }
        assert!(targets.iter().all(|target| !target.exists()));
        assert!(local.list_inflight_publications().unwrap().is_empty());
        let staging = std::fs::read_dir(path.join("blobs/.staging")).unwrap();
        assert_eq!(staging.count(), 0);
    }
    runtime.shutdown().await.unwrap();
    drop((local, store));
    std::fs::remove_dir_all(path).unwrap();
}

#[cfg(test)]
#[tokio::test]
async fn s3_stage_publication_checks_staging_guard_and_arms_discard() {
    use crate::{
        CanonicalConfig, CanonicalRuntime, CreateSpaceSpec, S3AddressingStyle, S3BucketModePolicy,
        S3Config, S3Credentials,
        blobs::s3::{S3RawRequest, S3RawResponse, S3Transport},
        peers::archive_import::ArchiveCommitAuthority,
    };
    use bytes::Bytes;
    use futures_util::future::BoxFuture;
    use notarium_core::{
        auth::SpaceKind,
        epoch::DataRoot,
        error::CommitEffect,
        ids::{InstallationId, PrincipalId, SpaceSeq},
        ports::{ArchiveRevocationLease, AuthorityGuard, Cancellation, RevocationLease},
    };
    use reqwest::Method;
    use std::collections::BTreeMap;
    use std::sync::atomic::AtomicUsize;

    #[derive(Debug)]
    struct RevokingPutTransport {
        objects: std::sync::Mutex<BTreeMap<String, Bytes>>,
        puts: Arc<AtomicUsize>,
        revoke_after_first_put: Arc<AtomicBool>,
        fail_second_put: Arc<AtomicBool>,
    }

    impl S3Transport for RevokingPutTransport {
        fn send<'a>(
            &'a self,
            req: S3RawRequest,
        ) -> BoxFuture<'a, Result<S3RawResponse, PortError>> {
            Box::pin(async move {
                if req.method == Method::GET && req.query.iter().any(|(k, _)| k == "versioning") {
                    return Ok(S3RawResponse {
                        status: 200,
                        headers: BTreeMap::new(),
                        body: Bytes::from_static(
                            b"<VersioningConfiguration xmlns=\"http://s3.amazonaws.com/doc/2006-03-01/\"/>",
                        ),
                    });
                }
                let key = req.key.unwrap_or_default();
                if req.method == Method::PUT {
                    let mut guard = self.objects.lock().unwrap();
                    let if_none_match = req
                        .headers
                        .iter()
                        .any(|(k, v)| k.eq_ignore_ascii_case("if-none-match") && v == "*");
                    if if_none_match && guard.contains_key(&key) {
                        return Ok(S3RawResponse {
                            status: 412,
                            headers: BTreeMap::new(),
                            body: Bytes::new(),
                        });
                    }
                    if key.contains("/cas-v1/") {
                        let n = self.puts.fetch_add(1, Ordering::SeqCst);
                        if n == 0 && !self.fail_second_put.load(Ordering::SeqCst) {
                            self.revoke_after_first_put.store(true, Ordering::SeqCst);
                        } else if n >= 1 && self.fail_second_put.load(Ordering::SeqCst) {
                            return Err(PortError::Unavailable(
                                notarium_core::error::OperationalFailure::new(
                                    ContentDigest::from_bytes([0xEE; 32]),
                                    CommitEffect::NotCommitted,
                                    notarium_core::error::RetryAdvice::Never,
                                    false,
                                )
                                .unwrap(),
                            ));
                        }
                    }
                    guard.insert(key.clone(), req.body);
                    return Ok(S3RawResponse {
                        status: 200,
                        headers: BTreeMap::new(),
                        body: Bytes::new(),
                    });
                }
                if req.method == Method::GET {
                    let guard = self.objects.lock().unwrap();
                    return Ok(match guard.get(&key) {
                        Some(body) => S3RawResponse {
                            status: 200,
                            headers: BTreeMap::new(),
                            body: body.clone(),
                        },
                        None => S3RawResponse {
                            status: 404,
                            headers: BTreeMap::new(),
                            body: Bytes::new(),
                        },
                    });
                }
                if req.method == Method::DELETE {
                    self.objects.lock().unwrap().remove(&key);
                    return Ok(S3RawResponse {
                        status: 204,
                        headers: BTreeMap::new(),
                        body: Bytes::new(),
                    });
                }
                Ok(S3RawResponse {
                    status: 200,
                    headers: BTreeMap::new(),
                    body: Bytes::new(),
                })
            })
        }
    }

    struct ToggleEffectLease(Arc<AtomicBool>);
    impl RevocationLease for ToggleEffectLease {
        fn check(&self) -> Result<(), PortError> {
            if self.0.load(Ordering::SeqCst) {
                return Err(PortError::Domain(DomainError::ResourceNotFound));
            }
            Ok(())
        }
    }

    struct ToggleArchiveLease(Arc<AtomicBool>);
    impl RevocationLease for ToggleArchiveLease {
        fn check(&self) -> Result<(), PortError> {
            if self.0.load(Ordering::SeqCst) {
                return Err(PortError::Domain(DomainError::ResourceNotFound));
            }
            Ok(())
        }
    }
    impl ArchiveRevocationLease for ToggleArchiveLease {
        fn revalidate_archive(&self) -> notarium_core::ports::PortFuture<'_, ()> {
            Box::pin(async move { self.check() })
        }
    }

    let path = std::env::temp_dir().join(new_prefixed_hex_id("cas-s3-guard-").unwrap());
    let root = DataRoot::new(&path);
    let puts = Arc::new(AtomicUsize::new(0));
    let revoked = Arc::new(AtomicBool::new(false));
    let fail_second_put = Arc::new(AtomicBool::new(false));
    let transport: Arc<dyn S3Transport> = Arc::new(RevokingPutTransport {
        objects: std::sync::Mutex::new(BTreeMap::new()),
        puts: Arc::clone(&puts),
        revoke_after_first_put: Arc::clone(&revoked),
        fail_second_put: Arc::clone(&fail_second_put),
    });

    let cfg = CanonicalConfig::local_default(InstallationId::from_bytes([9; 16]), root);
    let (store, runtime) = CanonicalRuntime::open(cfg).await.unwrap();
    let s3 = S3BlobStore::open(
        S3Config {
            endpoint: "http://127.0.0.1:9".into(),
            region: "us-east-1".into(),
            bucket: "unit-test-bucket".into(),
            application_prefix: "notarium".into(),
            addressing: S3AddressingStyle::PathStyle,
            credentials: S3Credentials {
                access_key_id: "test".into(),
                secret_access_key: "test".into(),
                session_token: None,
            },
            custom_ca_pem: None,
            unix_socket: None,
            bucket_mode_policy: S3BucketModePolicy::ExplicitNeverVersioned,
            request_timeout: Duration::from_secs(5),
        },
        Some(transport),
    )
    .await
    .unwrap();
    let space_id = SpaceId::from_bytes([0x9A; 16]);
    let scope = HistoryScope {
        space_id: space_id.clone(),
        incarnation: notarium_core::ids::HistoryIncarnation::from_bytes([0x9A; 16]),
    };
    let active_epoch = LeaseEpoch::new(1).unwrap();
    store
        .create_space(CreateSpaceSpec {
            space_id: space_id.clone(),
            incarnation: scope.incarnation,
            root_folder_id: notarium_core::ids::FolderId::from_bytes([0x9A; 16]),
            slug: "s3-guard".into(),
            kind: SpaceKind::Personal,
            owner: PrincipalId::from_bytes([0x9A; 16]),
            active_epoch,
            initial_last_seq: SpaceSeq::ZERO,
            created_at: None,
        })
        .await
        .unwrap();

    // Multi-part payload (> S3_MAX_RAW_CHUNK_BYTES) so part-1 PUT triggers revocation
    // before part-2 PUT or part-1 confirmation commits.
    let mut payload = vec![0u8; S3_MAX_RAW_CHUNK_BYTES + 1024];
    for (i, byte) in payload.iter_mut().enumerate() {
        *byte = (i.wrapping_mul(31) ^ (i >> 8)) as u8;
    }
    let prepared = PreparedBlobSource::prepare(&payload, BlobCodecTag::S3ChunkedV1).unwrap();
    assert!(
        prepared.s3_parts.len() >= 2,
        "test payload must span at least two S3 parts"
    );

    let new_discard = |suffix: &str| {
        Arc::new(PublicationDiscard {
            store: store.clone(),
            pin: store.inner.reused_publications.pin(
                &scope,
                active_epoch,
                &format!("pub_s3_guard_{suffix}"),
            ),
            armed: AtomicBool::new(false),
            registration_confirmed: AtomicBool::new(false),
            selected_for_bind: AtomicBool::new(false),
        })
    };

    // 1. StagingGuard::Effect revoked after part-1 PUT aborts before part-2 PUT and arms discard.
    puts.store(0, Ordering::SeqCst);
    revoked.store(false, Ordering::SeqCst);
    let effect_discard = new_discard("effect");
    let effect_guard = StagingGuard::Effect(AuthorityGuard::new(
        Cancellation::default(),
        None,
        Arc::new(ToggleEffectLease(Arc::clone(&revoked))),
    ));
    let effect_err = store
        .stage_s3_publication(
            &s3,
            &prepared,
            Arc::clone(&effect_discard),
            None,
            Some(effect_guard),
        )
        .await
        .unwrap_err();
    assert_eq!(effect_err, PortError::Domain(DomainError::ResourceNotFound));
    assert_eq!(
        puts.load(Ordering::SeqCst),
        1,
        "revoked Effect guard must stop after part-1 PUT before part-2 PUT"
    );
    assert!(
        effect_discard.armed.load(Ordering::Acquire),
        "PublicationDiscard must be armed after registering staging publication"
    );

    // 2. StagingGuard::Archive revoked after part-1 PUT aborts before part-2 PUT and arms discard.
    puts.store(0, Ordering::SeqCst);
    revoked.store(false, Ordering::SeqCst);
    let archive_discard = new_discard("archive");
    let archive_guard = StagingGuard::Archive(ArchiveCommitAuthority::new(Box::new(
        ToggleArchiveLease(Arc::clone(&revoked)),
    )));
    let archive_err = store
        .stage_s3_publication(
            &s3,
            &prepared,
            Arc::clone(&archive_discard),
            None,
            Some(archive_guard),
        )
        .await
        .unwrap_err();
    assert_eq!(
        archive_err,
        PortError::Domain(DomainError::ResourceNotFound)
    );
    assert_eq!(
        puts.load(Ordering::SeqCst),
        1,
        "revoked Archive guard must stop after part-1 PUT before part-2 PUT"
    );
    assert!(archive_discard.armed.load(Ordering::Acquire));

    // 3. Cancelled AuthorityGuard fails before ANY S3 PUT with CommitEffect::NotCommitted.
    puts.store(0, Ordering::SeqCst);
    revoked.store(false, Ordering::SeqCst);
    let cancel_discard = new_discard("cancelled");
    let cancel = Cancellation::default();
    cancel.cancel();
    let cancelled_guard = StagingGuard::Effect(AuthorityGuard::new(
        cancel,
        None,
        Arc::new(ToggleEffectLease(Arc::clone(&revoked))),
    ));
    let cancel_err = store
        .stage_s3_publication(
            &s3,
            &prepared,
            Arc::clone(&cancel_discard),
            None,
            Some(cancelled_guard),
        )
        .await
        .unwrap_err();
    assert!(matches!(
        cancel_err,
        PortError::Cancelled(ref op) if op.effect() == CommitEffect::NotCommitted
    ));
    assert_eq!(puts.load(Ordering::SeqCst), 0);
    assert!(!cancel_discard.armed.load(Ordering::Acquire));

    // Only the caller runs in this task-local scope. A spawned retirement
    // worker must never delay staging or replace its primary failure.
    let pending = || {
        store.with_read_tx(|tx| {
            Box::pin(async move {
                let BackendConn::Sqlite(conn) = tx else {
                    unreachable!()
                };
                sqlx::query_scalar::<_, i64>(
                    "SELECT COUNT(*) FROM blob_retirements WHERE status = 'pending'",
                )
                .fetch_one(&mut **conn)
                .await
                .map_err(|err| internal_not_committed("pending_discards", err.to_string()))
            })
        })
    };
    let active_budget = CallBudget {
        request: notarium_core::ids::RequestId::from_bytes([0xEA; 16]),
        cancellation: Cancellation::default(),
        remaining: Duration::from_secs(5),
    };
    let expired_budget = CallBudget {
        remaining: Duration::ZERO,
        ..active_budget.clone()
    };
    // 4. Revocation after PUT 1. 5-6. Transport failure on PUT 2 with a
    // live guard, with and without a SQL budget. Expiry prevents registration.
    for (expected_puts, budget) in [
        (1, None),
        (2, None),
        (2, Some(&active_budget)),
        (0, Some(&expired_budget)),
    ] {
        let before = pending().await.unwrap();
        puts.store(0, Ordering::SeqCst);
        revoked.store(false, Ordering::SeqCst);
        fail_second_put.store(expected_puts == 2, Ordering::SeqCst);
        let guard = StagingGuard::Effect(AuthorityGuard::new(
            Cancellation::default(),
            None,
            Arc::new(ToggleEffectLease(Arc::clone(&revoked))),
        ));
        let error = INLINE_RETIREMENTS
            .scope(std::cell::Cell::new(0), async {
                let error = store
                    .stage_owned_s3_blob(&s3, &scope, active_epoch, &prepared, budget, Some(guard))
                    .await
                    .unwrap_err();
                assert_eq!(INLINE_RETIREMENTS.with(std::cell::Cell::get), 0);
                error
            })
            .await;
        assert_eq!(puts.load(Ordering::SeqCst), expected_puts);
        match expected_puts {
            0 => assert!(matches!(error, PortError::DeadlineExceeded(_))),
            1 => assert_eq!(error, PortError::Domain(DomainError::ResourceNotFound)),
            2 => assert_eq!(
                error,
                PortError::Unavailable(
                    notarium_core::error::OperationalFailure::new(
                        ContentDigest::from_bytes([0xEE; 32]),
                        CommitEffect::NotCommitted,
                        notarium_core::error::RetryAdvice::Never,
                        false,
                    )
                    .unwrap()
                )
            ),
            _ => unreachable!(),
        }
        // This local runtime cannot retire the mock S3 parts.
        assert_eq!(
            pending().await.unwrap(),
            before + i64::from(expected_puts > 0)
        );
    }

    runtime.shutdown().await.unwrap();
    drop(store);
    std::fs::remove_dir_all(path).unwrap();
}
