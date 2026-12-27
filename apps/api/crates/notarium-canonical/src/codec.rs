use std::{
    collections::BTreeMap,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use notarium_core::{
    DomainError, DomainResult,
    classes::{DocClass, authorize_field_key},
    error::{
        CommitEffect, Diagnostic, OperationalFailure, PortError, RetryAdvice, ValidationReason,
    },
    ids::{
        AgentRunId, ChatThreadId, ContentDigest, FolderId, NoteId, PrincipalId, RevisionId,
        SpaceSeq, ThreadEntrySeq, ViewKey,
    },
    model::Lifecycle,
    ports::{ChatThreadKind, GroupKey, MemorySlotBinding},
    query::{FieldObservation, FieldSchema, FieldValue},
    value::{Timestamp, YamlValue},
};
use notarium_syntax::unicode::lookup_key;
use serde::{Deserialize, Serialize, de::DeserializeOwned};

pub const MAX_MSGPACK_DECODE_BYTES: usize = 4 * 1024 * 1024;
/// Upper bound for stored command outcomes/receipts, which wrap domain values
/// up to `MAX_MSGPACK_DECODE_BYTES` alongside `MutationReceiptToken` metadata.
pub const MAX_COMMAND_OUTCOME_DECODE_BYTES: usize = MAX_MSGPACK_DECODE_BYTES + 64 * 1024;
pub const EFFECT_PAYLOAD_BUDGET_BYTES: usize = 64 * 1024;
pub const EFFECT_MAX_NOTES: usize = 8;

pub fn diagnostic_digest(tag: &str, detail: &str) -> ContentDigest {
    let mut hasher = blake3::Hasher::new();
    hasher.update(b"notarium-canonical-diag-v1:");
    hasher.update(tag.as_bytes());
    hasher.update(b":");
    hasher.update(detail.as_bytes());
    ContentDigest::from_bytes(*hasher.finalize().as_bytes())
}

pub fn internal_not_committed(tag: &str, detail: impl AsRef<str>) -> PortError {
    let failure = OperationalFailure::new(
        diagnostic_digest(tag, detail.as_ref()),
        CommitEffect::NotCommitted,
        RetryAdvice::Never,
        false,
    )
    .expect("RetryAdvice::Never is valid for non-idempotent failure");
    PortError::Internal(failure)
}

pub(crate) fn is_transient_sql_error(err: &sqlx::Error) -> bool {
    match err {
        sqlx::Error::Io(_) | sqlx::Error::PoolTimedOut => true,
        sqlx::Error::Database(db) => {
            if let Some(pg) = db.try_downcast_ref::<sqlx::postgres::PgDatabaseError>() {
                matches!(
                    pg.code(),
                    "57014" | "55P03" | "40001" | "40P01" // cancellation, lock, serialization, deadlock
                        | "08000" | "08003" | "08006" | "57P01" | "57P02" | "57P03"
                )
            } else {
                // SQLite extended result codes carry the primary code in the low byte.
                db.code()
                    .and_then(|code| code.parse::<i32>().ok())
                    .is_some_and(|code| {
                        matches!(
                            code & 0xff,
                            libsqlite3_sys::SQLITE_BUSY
                                | libsqlite3_sys::SQLITE_LOCKED
                                | libsqlite3_sys::SQLITE_INTERRUPT
                        )
                    })
            }
        }
        _ => false,
    }
}

// Losing the connection before COMMIT is a dependency failure. Only the
// owner of an idempotent operation may opt in to a retry.
pub(crate) fn sql_not_committed(stage: &'static str, err: sqlx::Error) -> PortError {
    if err
        .as_database_error()
        .and_then(|db| db.try_downcast_ref::<sqlx::postgres::PgDatabaseError>())
        .is_some_and(|db| db.code() == "57014")
    {
        return deadline_not_committed(stage, "PostgreSQL statement was canceled");
    }
    if !is_transient_sql_error(&err) {
        return internal_not_committed(stage, err.to_string());
    }
    PortError::Unavailable(
        OperationalFailure::new(
            diagnostic_digest(stage, &err.to_string()),
            CommitEffect::NotCommitted,
            RetryAdvice::Never,
            false,
        )
        .expect("the SQL boundary does not promise a retry"),
    )
}

pub fn unavailable_retryable(tag: &str, detail: impl AsRef<str>, after: Duration) -> PortError {
    let failure = OperationalFailure::new(
        diagnostic_digest(tag, detail.as_ref()),
        CommitEffect::NotCommitted,
        RetryAdvice::After(after),
        true,
    )
    .expect("idempotent retryable failure");
    PortError::Unavailable(failure)
}

pub(crate) fn cancelled_with_effect(
    tag: &str,
    detail: impl AsRef<str>,
    effect: CommitEffect,
) -> PortError {
    let failure = OperationalFailure::new(
        diagnostic_digest(tag, detail.as_ref()),
        effect,
        RetryAdvice::Never,
        false,
    )
    .expect("non-idempotent cancellation");
    PortError::Cancelled(failure)
}

pub fn cancelled_not_committed(tag: &str, detail: impl AsRef<str>) -> PortError {
    cancelled_with_effect(tag, detail, CommitEffect::NotCommitted)
}

pub(crate) fn deadline_with_effect(
    tag: &str,
    detail: impl AsRef<str>,
    effect: CommitEffect,
) -> PortError {
    let failure = OperationalFailure::new(
        diagnostic_digest(tag, detail.as_ref()),
        effect,
        RetryAdvice::Never,
        false,
    )
    .expect("non-idempotent deadline");
    PortError::DeadlineExceeded(failure)
}

pub fn deadline_not_committed(tag: &str, detail: impl AsRef<str>) -> PortError {
    deadline_with_effect(tag, detail, CommitEffect::NotCommitted)
}

pub fn unknown_commit_outcome(tag: &str, detail: impl AsRef<str>) -> PortError {
    let failure = OperationalFailure::new(
        diagnostic_digest(tag, detail.as_ref()),
        CommitEffect::Unknown,
        RetryAdvice::RetrySameCommand,
        true,
    )
    .expect("idempotent unknown commit outcome");
    PortError::Unavailable(failure)
}

pub(crate) fn retry_unknown_commit(tag: &str, error: PortError) -> PortError {
    match error {
        PortError::Internal(failure) if failure.effect() == CommitEffect::Unknown => {
            unknown_commit_outcome(tag, error.to_string())
        }
        other => other,
    }
}

pub fn unknown_commit_non_idempotent(tag: &str, detail: impl AsRef<str>) -> PortError {
    let failure = OperationalFailure::new(
        diagnostic_digest(tag, detail.as_ref()),
        CommitEffect::Unknown,
        RetryAdvice::Never,
        false,
    )
    .expect("non-idempotent unknown commit outcome");
    PortError::Internal(failure)
}

pub fn csprng_16() -> Result<[u8; 16], PortError> {
    let mut bytes = [0u8; 16];
    getrandom::fill(&mut bytes)
        .map_err(|err| internal_not_committed("csprng_16", err.to_string()))?;
    Ok(bytes)
}

static MONO_ID_SEQ: std::sync::atomic::AtomicU16 = std::sync::atomic::AtomicU16::new(0);

/// Generates a UUIDv7-style lexicographically monotonic 128-bit ID (`[48b unix_ms BE || 16b seq BE || 64b CSPRNG]`)
/// so B-tree primary keys and secondary indexes append sequentially at the right edge while preserving 64-bit OS CSPRNG entropy.
pub fn ordered_id_16() -> Result<[u8; 16], PortError> {
    thread_local! {
        static CSPRNG_POOL: std::cell::RefCell<([u8; 512], usize)> =
            const { std::cell::RefCell::new(([0u8; 512], 512)) };
    }
    let mut bytes = [0u8; 16];
    CSPRNG_POOL.with(|cell| -> Result<(), PortError> {
        if let Ok(mut state) = cell.try_borrow_mut() {
            if state.1 + 8 > state.0.len() {
                getrandom::fill(&mut state.0)
                    .map_err(|err| internal_not_committed("ordered_id_csprng", err.to_string()))?;
                state.1 = 0;
            }
            let off = state.1;
            bytes[8..16].copy_from_slice(&state.0[off..off + 8]);
            state.1 = off + 8;
            Ok(())
        } else {
            getrandom::fill(&mut bytes[8..16])
                .map_err(|err| internal_not_committed("ordered_id_csprng", err.to_string()))
        }
    })?;
    let ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0);
    let ms_be = ms.to_be_bytes();
    bytes[0..6].copy_from_slice(&ms_be[2..8]);
    let seq = MONO_ID_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    bytes[6..8].copy_from_slice(&seq.to_be_bytes());
    Ok(bytes)
}

pub fn csprng_32() -> Result<[u8; 32], PortError> {
    let mut bytes = [0u8; 32];
    getrandom::fill(&mut bytes)
        .map_err(|err| internal_not_committed("csprng_32", err.to_string()))?;
    Ok(bytes)
}

pub fn new_revision_id() -> Result<RevisionId, PortError> {
    Ok(RevisionId::from_bytes(ordered_id_16()?))
}

pub fn new_prefixed_hex_id(prefix: &str) -> Result<String, PortError> {
    let bytes = ordered_id_16()?;
    Ok(format!("{prefix}{:032x}", u128::from_be_bytes(bytes)))
}

pub fn now_utc_timestamp() -> Result<Timestamp, PortError> {
    let duration = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|err| internal_not_committed("system_clock", err.to_string()))?;
    let secs = i64::try_from(duration.as_secs())
        .map_err(|err| internal_not_committed("system_clock_overflow", err.to_string()))?;
    Timestamp::from_unix_parts(secs, duration.subsec_nanos())
        .map_err(|err| internal_not_committed("system_clock_timestamp", err.to_string()))
}

pub fn now_unix_ms() -> Result<i64, PortError> {
    let duration = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|err| internal_not_committed("system_clock_ms", err.to_string()))?;
    i64::try_from(duration.as_millis())
        .map_err(|err| internal_not_committed("system_clock_ms_overflow", err.to_string()))
}

pub fn encode_timestamp_parts(ts: Timestamp) -> (i64, i32) {
    (ts.unix_seconds(), ts.nanosecond() as i32)
}

pub fn decode_timestamp_parts(sec: i64, nsec: i32) -> DomainResult<Timestamp> {
    let nsec = u32::try_from(nsec)
        .map_err(|_| DomainError::validation(ValidationReason::InvalidTimestamp))?;
    Timestamp::from_unix_parts(sec, nsec)
}

pub fn normalize_slug_key(slug: &str) -> DomainResult<String> {
    notarium_syntax::unicode::PortableFilename::parse(slug)?;
    Ok(lookup_key(slug))
}

pub fn normalize_title_key(title: &str) -> String {
    lookup_key(title)
}

pub fn encode_msgpack<T: Serialize>(value: &T) -> Result<Vec<u8>, PortError> {
    rmp_serde::to_vec_named(value)
        .map_err(|err| internal_not_committed("msgpack_encode", err.to_string()))
}

#[derive(Default)]
struct MsgpackBuffer<const LIMIT: usize> {
    bytes: Vec<u8>,
    exceeded: bool,
}

impl<const LIMIT: usize> std::io::Write for MsgpackBuffer<LIMIT> {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        if bytes.len() > LIMIT - self.bytes.len() {
            self.exceeded = true;
            return Err(std::io::ErrorKind::WriteZero.into());
        }
        let required = self.bytes.len() + bytes.len();
        if required > self.bytes.capacity() {
            let capacity = required.max(self.bytes.capacity() * 2).clamp(32, LIMIT);
            self.bytes.reserve_exact(capacity - self.bytes.len());
        }
        self.bytes.extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

pub(crate) fn encode_msgpack_bounded<const LIMIT: usize>(
    value: &impl Serialize,
    error_code: &'static str,
) -> Result<Option<Vec<u8>>, PortError> {
    let mut buffer = MsgpackBuffer::<LIMIT>::default();
    match rmp_serde::encode::write_named(&mut buffer, value) {
        Ok(()) => Ok(Some(buffer.bytes)),
        Err(_) if buffer.exceeded => Ok(None),
        Err(err) => Err(internal_not_committed(error_code, err.to_string())),
    }
}

pub fn decode_msgpack_bounded<T: DeserializeOwned>(
    bytes: &[u8],
    max_bytes: usize,
) -> Result<T, PortError> {
    if bytes.len() > max_bytes {
        return Err(internal_not_committed(
            "msgpack_size_limit",
            format!("payload {} exceeds limit {max_bytes}", bytes.len()),
        ));
    }
    let mut cursor = std::io::Cursor::new(bytes);
    let value = rmp_serde::from_read(&mut cursor)
        .map_err(|err| internal_not_committed("msgpack_decode", err.to_string()))?;
    if cursor.position() as usize != bytes.len() {
        return Err(internal_not_committed(
            "msgpack_trailing_bytes",
            format!(
                "trailing bytes after msgpack payload ({} of {} consumed)",
                cursor.position(),
                bytes.len()
            ),
        ));
    }
    Ok(value)
}

pub(crate) fn encode_schema_descriptor(
    schema: &BTreeMap<String, FieldSchema>,
) -> Result<(Vec<u8>, ContentDigest), PortError> {
    for key in schema.keys() {
        authorize_field_key(key)?;
    }
    let bytes = encode_msgpack_bounded::<MAX_MSGPACK_DECODE_BYTES>(schema, "schema_encode")?
        .ok_or_else(|| DomainError::validation(ValidationReason::InvalidRange))?;
    let fingerprint = schema_fingerprint(&bytes);
    Ok((bytes, fingerprint))
}

fn schema_fingerprint(bytes: &[u8]) -> ContentDigest {
    let mut hasher = blake3::Hasher::new();
    hasher.update(b"notarium-space-schema-v1:");
    hasher.update(bytes);
    ContentDigest::from_bytes(*hasher.finalize().as_bytes())
}

pub(crate) fn decode_schema_descriptor(
    bytes: &[u8],
    expected: &[u8],
) -> Result<(BTreeMap<String, FieldSchema>, ContentDigest), PortError> {
    let corrupt = || internal_not_committed("corrupt_schema", "invalid schema descriptor");
    if bytes.len() > MAX_MSGPACK_DECODE_BYTES {
        return Err(corrupt());
    }
    let fingerprint = schema_fingerprint(bytes);
    if fingerprint.as_bytes() != expected {
        return Err(corrupt());
    }
    let mut decoder = rmp_serde::Deserializer::from_read_ref(bytes);
    // The map, field struct and type variant are the only containers in v1.
    // Bound even ignored fields before decoding untrusted backup contents.
    decoder.set_max_depth(4);
    let fields =
        BTreeMap::<String, FieldSchema>::deserialize(&mut decoder).map_err(|_| corrupt())?;
    Ok((fields, fingerprint))
}

/// Check the exact writer encoding as well as decoding and the fingerprint.
/// This rejects duplicate fields and trailing data in an untrusted snapshot.
pub fn verify_schema_descriptor(bytes: &[u8], expected: &[u8]) -> Result<(), PortError> {
    let (fields, _) = decode_schema_descriptor(bytes, expected)?;
    let (canonical, _) = encode_schema_descriptor(&fields)?;
    if canonical != bytes {
        return Err(internal_not_committed(
            "corrupt_schema",
            "noncanonical schema descriptor",
        ));
    }
    Ok(())
}

pub fn group_key_hex(group: &GroupKey) -> Result<(Vec<u8>, String), PortError> {
    let canonical = match group {
        GroupKey::Value(notarium_core::value::ScalarValue::Number(number)) => {
            std::borrow::Cow::Owned(GroupKey::Value(notarium_core::value::ScalarValue::Number(
                number.canonicalize(),
            )))
        }
        other => std::borrow::Cow::Borrowed(other),
    };
    let encoded = encode_msgpack(canonical.as_ref())?;
    let mut hasher = blake3::Hasher::new();
    hasher.update(b"notarium-group-key-v1:");
    hasher.update(&encoded);
    let digest = ContentDigest::from_bytes(*hasher.finalize().as_bytes());
    Ok((encoded, digest.to_hex()))
}

pub fn i64_to_space_seq(raw: i64) -> DomainResult<SpaceSeq> {
    let unsigned = u64::try_from(raw)
        .map_err(|_| DomainError::validation(ValidationReason::SequenceOverflow))?;
    SpaceSeq::new(unsigned)
}

pub fn doc_class_to_db(class: DocClass) -> &'static str {
    match class {
        DocClass::UserDoc => "user-doc",
        DocClass::EncryptedNote => "encrypted-note",
        DocClass::AgentMemory => "agent-memory",
        DocClass::Skill => "skill",
        DocClass::Profile => "profile",
    }
}

pub fn doc_class_from_db(value: &str) -> Result<DocClass, PortError> {
    match value {
        "user-doc" => Ok(DocClass::UserDoc),
        "encrypted-note" => Ok(DocClass::EncryptedNote),
        "agent-memory" => Ok(DocClass::AgentMemory),
        "skill" => Ok(DocClass::Skill),
        "profile" => Ok(DocClass::Profile),
        other => Err(internal_not_committed(
            "corrupt_doc_class",
            format!("unexpected doc_class '{other}'"),
        )),
    }
}

pub fn lifecycle_to_db(lifecycle: Lifecycle) -> &'static str {
    match lifecycle {
        Lifecycle::Active => "active",
        Lifecycle::Trashed => "trashed",
        Lifecycle::Purged => "purged",
    }
}

pub fn lifecycle_from_db(value: &str) -> Result<Lifecycle, PortError> {
    match value {
        "active" => Ok(Lifecycle::Active),
        "trashed" => Ok(Lifecycle::Trashed),
        "purged" => Ok(Lifecycle::Purged),
        other => Err(internal_not_committed(
            "corrupt_lifecycle",
            format!("unexpected lifecycle '{other}'"),
        )),
    }
}

pub fn chat_thread_kind_to_db(kind: ChatThreadKind) -> &'static str {
    match kind {
        ChatThreadKind::Personal => "personal",
        ChatThreadKind::SpaceGroup => "space_group",
        ChatThreadKind::KeeperLog => "keeper_log",
    }
}

pub fn chat_thread_kind_from_db(value: &str) -> Result<ChatThreadKind, PortError> {
    match value {
        "personal" => Ok(ChatThreadKind::Personal),
        "space_group" => Ok(ChatThreadKind::SpaceGroup),
        "keeper_log" => Ok(ChatThreadKind::KeeperLog),
        other => Err(internal_not_committed(
            "corrupt_chat_thread_kind",
            format!("unexpected chat thread kind '{other}'"),
        )),
    }
}

/// Complete immutable metadata snapshot stored in `revisions.metadata_msgpack`.
///
/// Historical point reads, causal overlays, and cold seeds decode this snapshot at
/// `visibility_seq <= cutoff` rather than reading mutable head rows.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RevisionMetadataEnvelope {
    pub version: u8,
    pub payload: RevisionMetadataPayload,
}

impl RevisionMetadataEnvelope {
    pub const VERSION: u8 = 1;

    pub fn v1(payload: RevisionMetadataPayload) -> Self {
        Self {
            version: Self::VERSION,
            payload,
        }
    }

    pub fn encode(&self) -> Result<Vec<u8>, PortError> {
        if let RevisionMetadataPayload::Note(meta) = &self.payload
            && meta.title.len() > notarium_core::document::MAX_NOTE_TITLE_BYTES
        {
            return Err(DomainError::validation(ValidationReason::InvalidRange).into());
        }
        let bytes = encode_msgpack_bounded::<MAX_MSGPACK_DECODE_BYTES>(self, "msgpack_encode")?;
        bytes.ok_or_else(|| DomainError::validation(ValidationReason::InvalidRange).into())
    }

    pub fn decode(bytes: &[u8]) -> Result<Self, PortError> {
        let decoded: Self = decode_msgpack_bounded(bytes, MAX_MSGPACK_DECODE_BYTES)?;
        if decoded.version != Self::VERSION {
            return Err(internal_not_committed(
                "unsupported_revision_metadata_version",
                format!("version {}", decoded.version),
            ));
        }
        if let RevisionMetadataPayload::Note(meta) = &decoded.payload
            && meta.title.len() > notarium_core::document::MAX_NOTE_TITLE_BYTES
        {
            return Err(internal_not_committed(
                "invalid_note_title_length",
                "note revision title exceeds MAX_NOTE_TITLE_BYTES",
            ));
        }
        Ok(decoded)
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(
    tag = "kind",
    content = "data",
    rename_all = "snake_case",
    deny_unknown_fields
)]
pub enum RevisionMetadataPayload {
    Note(NoteRevisionMetadata),
    Folder(FolderRevisionMetadata),
    Thread(ThreadRevisionMetadata),
    Rank(RankRevisionMetadata),
    AgentRun(AgentRunRevisionMetadata),
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NoteRevisionMetadata {
    pub folder_page: bool,
    pub note_id: NoteId,
    pub parent_folder_id: FolderId,
    pub is_root_child: bool,
    pub slug: String,
    pub slug_fold: String,
    pub title: String,
    pub doc_class: DocClass,
    #[serde(deserialize_with = "notarium_core::ports::control::deserialize_required_option")]
    pub memory_slot: Option<MemorySlotBinding>,
    pub lifecycle: Lifecycle,
    pub visibility_mask: i32,
    pub byte_size: u64,
    #[serde(deserialize_with = "notarium_core::ports::control::deserialize_required_option")]
    pub content_digest: Option<ContentDigest>,
    #[serde(deserialize_with = "notarium_core::ports::control::deserialize_required_option")]
    pub schema_revision: Option<RevisionId>,
    #[serde(deserialize_with = "notarium_core::ports::control::deserialize_required_option")]
    pub raw_fields: Option<BTreeMap<String, YamlValue>>,
    pub evaluated_fields: BTreeMap<String, FieldObservation<FieldValue>>,
    pub diagnostics: Vec<Diagnostic>,
    /// Preserves the restored pre-run note `updated_at` on rollback restoration
    /// revisions while keeping wall-clock `revisions.created_at_{sec,nsec}`.
    #[serde(deserialize_with = "notarium_core::ports::control::deserialize_required_option")]
    pub logical_updated_at: Option<Timestamp>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FolderRevisionMetadata {
    /// Only folder creations inside one confirmed proposal share this witness.
    #[serde(deserialize_with = "notarium_core::ports::control::deserialize_required_option")]
    pub confirmation: Option<ContentDigest>,
    pub folder_id: FolderId,
    #[serde(deserialize_with = "notarium_core::ports::control::deserialize_required_option")]
    pub parent_folder_id: Option<FolderId>,
    pub is_root: bool,
    pub slug: String,
    pub slug_fold: String,
    pub display_name: String,
    pub is_project: bool,
    #[serde(deserialize_with = "notarium_core::ports::control::deserialize_required_option")]
    pub project_slug: Option<String>,
    pub project_archived: bool,
    #[serde(deserialize_with = "notarium_core::ports::control::deserialize_required_option")]
    pub root_project_display_name: Option<String>,
    #[serde(deserialize_with = "notarium_core::ports::control::deserialize_required_option")]
    pub description: Option<String>,
    #[serde(deserialize_with = "notarium_core::ports::control::deserialize_required_option")]
    pub cover_note_id: Option<NoteId>,
    pub write_locked: bool,
    pub lifecycle: Lifecycle,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ThreadRevisionMetadata {
    pub thread_id: ChatThreadId,
    pub kind: ChatThreadKind,
    pub owner_id: PrincipalId,
    #[serde(deserialize_with = "notarium_core::ports::control::deserialize_required_option")]
    pub project_folder_id: Option<FolderId>,
    pub title: String,
    pub head_leaf_seq: ThreadEntrySeq,
    pub taint_mask: u32,
}

impl ThreadRevisionMetadata {
    pub(crate) fn encode_for_creation(self) -> Result<Vec<u8>, PortError> {
        // The title and scope stay fixed. Only the head and taint mask can
        // grow in MessagePack.
        let initial = encode_msgpack(&(self.head_leaf_seq, self.taint_mask))?.len();
        let widest = encode_msgpack(&(ThreadEntrySeq::MAX, u32::MAX))?.len();
        let bytes = RevisionMetadataEnvelope::v1(RevisionMetadataPayload::Thread(self)).encode()?;
        if bytes.len() + (widest - initial) > MAX_MSGPACK_DECODE_BYTES {
            return Err(DomainError::validation(ValidationReason::InvalidRange).into());
        }
        Ok(bytes)
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RankRevisionMetadata {
    pub view_note_id: NoteId,
    pub view_key: ViewKey,
    pub target_note_id: NoteId,
    pub group_key: GroupKey,
    pub sort_rank_lexo: String,
    pub placement_revision: RevisionId,
    pub placement_actor_id: PrincipalId,
    #[serde(deserialize_with = "notarium_core::ports::control::deserialize_required_option")]
    pub placement_run_id: Option<AgentRunId>,
    pub is_pma_normalization: bool,
    pub removed: bool,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AgentRunRevisionMetadata {
    pub run_id: AgentRunId,
    pub last_seq: SpaceSeq,
}

/// Evaluates extracted YAML frontmatter fields against an optional Space field schema.
pub fn evaluate_fields_with_schema(
    raw_fields: Option<&BTreeMap<String, YamlValue>>,
    header_diagnostic: Option<&Diagnostic>,
    schema: Option<&BTreeMap<String, FieldSchema>>,
) -> BTreeMap<String, FieldObservation<FieldValue>> {
    let mut out = BTreeMap::new();
    let Some(raw) = raw_fields else {
        if let (Some(diag), Some(schema_map)) = (header_diagnostic, schema) {
            for key in schema_map.keys() {
                out.insert(
                    key.clone(),
                    FieldObservation::Bad {
                        diagnostic: diag.clone(),
                    },
                );
            }
        }
        return out;
    };

    for (key, val) in raw {
        let schema_entry = schema.and_then(|s| s.get(key));
        out.insert(key.clone(), convert_yaml_to_field(val, schema_entry));
    }
    if let Some(schema_map) = schema {
        for key in schema_map.keys() {
            out.entry(key.clone()).or_insert(FieldObservation::Absent);
        }
    }
    out
}

fn convert_yaml_to_field(
    val: &YamlValue,
    schema: Option<&FieldSchema>,
) -> FieldObservation<FieldValue> {
    use notarium_core::{
        query::FieldType,
        value::{Date, ScalarValue},
    };

    let bad = |reason| FieldObservation::Bad {
        diagnostic: Diagnostic {
            reason,
            location: None,
        },
    };

    if let Some(field_schema) = schema {
        if *val == YamlValue::Null {
            return if field_schema.nullable {
                FieldObservation::Ok(FieldValue::Scalar(ScalarValue::Null))
            } else {
                bad(ValidationReason::InvalidState)
            };
        }
        match &field_schema.kind {
            FieldType::Scalar(scalar_ty) => match convert_yaml_scalar(val, Some(*scalar_ty)) {
                Ok(s) => FieldObservation::Ok(FieldValue::Scalar(s)),
                Err(reason) => bad(reason),
            },
            FieldType::List(scalar_ty) => {
                let YamlValue::Sequence(items) = val else {
                    return bad(ValidationReason::InvalidState);
                };
                let mut converted = Vec::with_capacity(items.len());
                for item in items {
                    match convert_yaml_scalar(item, Some(*scalar_ty)) {
                        Ok(s) => converted.push(s),
                        Err(reason) => return bad(reason),
                    }
                }
                FieldObservation::Ok(FieldValue::List(converted))
            }
            FieldType::Map => {
                let YamlValue::Mapping(map) = val else {
                    return bad(ValidationReason::InvalidState);
                };
                FieldObservation::Ok(FieldValue::Map(map.clone()))
            }
        }
    } else {
        match val {
            YamlValue::Null => FieldObservation::Ok(FieldValue::Scalar(ScalarValue::Null)),
            YamlValue::String(s) => {
                if let Ok(ts) = Timestamp::parse(s) {
                    FieldObservation::Ok(FieldValue::Scalar(ScalarValue::Timestamp(ts)))
                } else if let Ok(d) = Date::parse(s) {
                    FieldObservation::Ok(FieldValue::Scalar(ScalarValue::Date(d)))
                } else {
                    FieldObservation::Ok(FieldValue::Scalar(ScalarValue::String(s.clone())))
                }
            }
            YamlValue::Bool(b) => FieldObservation::Ok(FieldValue::Scalar(ScalarValue::Bool(*b))),
            YamlValue::Number(n) => {
                FieldObservation::Ok(FieldValue::Scalar(ScalarValue::Number(n.clone())))
            }
            YamlValue::Sequence(items) => {
                let mut list = Vec::with_capacity(items.len());
                for item in items {
                    match convert_yaml_scalar(item, None) {
                        Ok(s) => list.push(s),
                        Err(reason) => return bad(reason),
                    }
                }
                FieldObservation::Ok(FieldValue::List(list))
            }
            YamlValue::Mapping(map) => FieldObservation::Ok(FieldValue::Map(map.clone())),
        }
    }
}

fn convert_yaml_scalar(
    val: &YamlValue,
    expected: Option<notarium_core::query::ScalarType>,
) -> Result<notarium_core::value::ScalarValue, ValidationReason> {
    use notarium_core::{
        query::ScalarType,
        value::{Date, ScalarValue},
    };
    match (val, expected) {
        (YamlValue::String(s), Some(ScalarType::String)) => Ok(ScalarValue::String(s.clone())),
        (YamlValue::String(s), Some(ScalarType::Date)) => Date::parse(s)
            .map(ScalarValue::Date)
            .map_err(|_| ValidationReason::InvalidDate),
        (YamlValue::String(s), Some(ScalarType::Timestamp)) => Timestamp::parse(s)
            .map(ScalarValue::Timestamp)
            .map_err(|_| ValidationReason::InvalidTimestamp),
        (YamlValue::Bool(b), Some(ScalarType::Bool)) => Ok(ScalarValue::Bool(*b)),
        (YamlValue::Number(n), Some(ScalarType::Number)) => Ok(ScalarValue::Number(n.clone())),
        (_, Some(ScalarType::Date)) => Err(ValidationReason::InvalidDate),
        (_, Some(ScalarType::Timestamp)) => Err(ValidationReason::InvalidTimestamp),
        (_, Some(ScalarType::Number)) => Err(ValidationReason::InvalidNumber),
        (_, Some(_)) => Err(ValidationReason::InvalidState),
        (YamlValue::Null, None) => Ok(ScalarValue::Null),
        (YamlValue::String(s), None) => Ok(ScalarValue::String(s.clone())),
        (YamlValue::Bool(b), None) => Ok(ScalarValue::Bool(*b)),
        (YamlValue::Number(n), None) => Ok(ScalarValue::Number(n.clone())),
        (_, None) => Err(ValidationReason::InvalidState),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn schema_descriptor_cannot_outgrow_its_reader() {
        use notarium_core::query::{FieldType, ScalarType};

        let schema = |size| {
            BTreeMap::from([(
                "x".repeat(size),
                FieldSchema {
                    kind: FieldType::List(ScalarType::String),
                    nullable: true,
                },
            )])
        };
        let overhead = encode_msgpack(&schema(65_536)).unwrap().len() - 65_536;
        let largest_key = MAX_MSGPACK_DECODE_BYTES - overhead;
        let fields = schema(largest_key);
        let (mut bytes, digest) = encode_schema_descriptor(&fields).unwrap();
        assert_eq!(bytes.len(), MAX_MSGPACK_DECODE_BYTES);
        let decoded = decode_schema_descriptor(&bytes, digest.as_bytes()).unwrap();
        assert_eq!(decoded, (fields, digest));
        assert!(encode_schema_descriptor(&schema(largest_key + 1)).is_err());
        bytes.push(0xc0);
        assert!(decode_schema_descriptor(&bytes, digest.as_bytes()).is_err());
    }

    #[test]
    fn archive_descriptor_requires_the_complete_writer_encoding() {
        let mut bytes = encode_msgpack(&BTreeMap::<String, FieldSchema>::new()).unwrap();
        bytes.push(0xc0);
        let digest = schema_fingerprint(&bytes);
        // A prefix decoder succeeds and the checksum covers all bytes.
        assert!(rmp_serde::from_slice::<BTreeMap<String, FieldSchema>>(&bytes).is_ok());
        assert!(verify_schema_descriptor(&bytes, digest.as_bytes()).is_err());
    }

    fn thread_envelope(title: String) -> RevisionMetadataEnvelope {
        RevisionMetadataEnvelope::v1(RevisionMetadataPayload::Thread(ThreadRevisionMetadata {
            thread_id: ChatThreadId::from_bytes([1; 16]),
            kind: ChatThreadKind::Personal,
            owner_id: PrincipalId::from_bytes([2; 16]),
            project_folder_id: None,
            title,
            head_leaf_seq: ThreadEntrySeq::ZERO,
            taint_mask: 0,
        }))
    }

    #[test]
    fn thread_revision_rejects_a_second_taint_field() {
        let current = thread_envelope("Thread".into());
        let mut map = serde_json::to_value(&current).unwrap();
        let decode = |map: &serde_json::Value| {
            let bytes = encode_msgpack(map).unwrap();
            RevisionMetadataEnvelope::decode(&bytes)
        };
        assert_eq!(decode(&map).unwrap(), current);
        map["payload"]["data"]["tainted"] = true.into();
        assert!(matches!(decode(&map), Err(PortError::Internal(_))));
    }

    #[test]
    fn revision_metadata_rejects_missing_nullable_and_unknown_envelope_fields() {
        let current = thread_envelope("Strict".into());
        let decode = |map: &serde_json::Value| {
            let bytes = encode_msgpack(map).unwrap();
            RevisionMetadataEnvelope::decode(&bytes)
        };
        let mut missing_nullable = serde_json::to_value(&current).unwrap();
        missing_nullable["payload"]["data"]
            .as_object_mut()
            .unwrap()
            .remove("project_folder_id");
        assert!(matches!(
            decode(&missing_nullable),
            Err(PortError::Internal(_))
        ));

        let mut unknown_envelope = serde_json::to_value(&current).unwrap();
        unknown_envelope
            .as_object_mut()
            .unwrap()
            .insert("unexpected".into(), 1.into());
        assert!(matches!(
            decode(&unknown_envelope),
            Err(PortError::Internal(_))
        ));
    }

    fn thread_revision(size: usize) -> RevisionMetadataEnvelope {
        // Both strings use a str32 prefix, so only their content length changes.
        let probe = encode_msgpack(&thread_envelope("x".repeat(size))).unwrap();
        let overhead = probe.len() - size;
        thread_envelope("x".repeat(size - overhead))
    }

    #[test]
    fn non_note_envelope_encode_limit() {
        let exact = thread_revision(MAX_MSGPACK_DECODE_BYTES);
        let bytes = exact.encode().unwrap();
        assert_eq!(bytes.len(), MAX_MSGPACK_DECODE_BYTES);
        assert!(RevisionMetadataEnvelope::decode(&bytes).unwrap() == exact);

        let over = thread_revision(MAX_MSGPACK_DECODE_BYTES + 1);
        let error = DomainError::validation(ValidationReason::InvalidRange);
        assert_eq!(over.encode().err(), Some(PortError::Domain(error)));
    }

    #[test]
    fn non_note_envelope_decode_limit() {
        // Construct a stored row independently of the write-side check.
        let over = thread_revision(MAX_MSGPACK_DECODE_BYTES + 1);
        let bytes = encode_msgpack(&over).unwrap();
        assert_eq!(bytes.len(), MAX_MSGPACK_DECODE_BYTES + 1);
        assert!(matches!(
            RevisionMetadataEnvelope::decode(&bytes),
            Err(PortError::Internal(_))
        ));
    }
}
