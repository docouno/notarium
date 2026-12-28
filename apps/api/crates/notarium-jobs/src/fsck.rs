use std::{
    io::{self, BufReader, Read, Seek, SeekFrom},
    path::Path,
};

use notarium_canonical::{
    CanonicalStore,
    backup::{PostgresSpoolValue, scan_postgres_spool_v1_with_checkpoints, verify_schema_witness},
    blobs::{MAX_BLOB_DECODE_BYTES, MAX_LOCAL_COMPRESSED_READ_BYTES, valid_publication},
    codec,
};
use notarium_control::{
    backup::{ControlBackup, SpoolReader},
    keyring::{BackupKeyRow, verify_backup_keys},
    store::{TARGET_SCHEMA_VERSION, TargetRecord},
};
use notarium_core::{
    epoch::SUPPORTED_V1_EPOCH,
    error::{PortError, ValidationReason},
    ids::{ContentDigest, HistoryIncarnation, InstallationId, SpaceId, SpaceSeq},
    model::HistoryScope,
    ports::{
        BackupArtifactKind, CallBudget, Cancellation, KeyCanary, MAX_BACKUP_KEYS,
        MaintenanceContext, ServiceAuthority, ServicePurpose,
    },
    receipt::ChangeCursor,
};
use rusqlite::Connection;
use zip::CompressionMethod;

use crate::{
    BackupOptions,
    backup::capture_pair,
    backup_format::{
        CAS_HEADER_BYTES, CAS_INDEX_MAGIC, CAS_RECORD_BYTES, CasRecord, MANIFEST_LIMIT, Manifest,
        Payload, ZIP_NAMES, authenticated_io_error, authenticated_payload, check_history_count,
        copy_hash, invalid, io_error,
    },
    db_integrity::{
        Partition, PgRowChecks, Relations, SpaceIdentities, SpaceIdentity,
        chat::{ChatCheck, SpoolChatChecks, SqliteChatChecks},
        check_rotation_counter, check_space_record, check_sqlite_blob_owners,
        check_sqlite_canonical, check_sqlite_control,
    },
    import::check_cancelled,
    range_source::RangeSource,
    sqlite_range::{sql_error, with_database},
    zip_layout::{EntrySpan, ZipLimits, open_zip},
};

pub(crate) trait SeekRead: Read + Seek + Send {}
impl<T: Read + Seek + Send> SeekRead for T {}
pub(crate) type ArchiveRange = RangeSource<Box<dyn SeekRead>>;

/// An owned seekable source. The caller opens the immutable file or pins the
/// remote version before transferring it to the verifier.
pub struct ArchiveInput {
    source: ArchiveRange,
}

impl ArchiveInput {
    pub fn new(source: impl Read + Seek + Send + 'static) -> Result<Self, PortError> {
        let source: Box<dyn SeekRead> = Box::new(source);
        Ok(Self {
            source: RangeSource::new(source).map_err(io_error)?,
        })
    }

    /// Build without I/O using the exact size of the pinned source version.
    pub fn with_length(source: impl Read + Seek + Send + 'static, bytes: u64) -> Self {
        let source: Box<dyn SeekRead> = Box::new(source);
        Self {
            source: RangeSource::with_length(source, bytes),
        }
    }
}

pub enum FsckInput<'a> {
    Archive(ArchiveInput),
    Live {
        canonical: &'a CanonicalStore,
        control: &'a ControlBackup,
    },
}

#[derive(Clone, Debug)]
pub struct FsckReport {
    pub installation: InstallationId,
    pub backend: BackupArtifactKind,
    pub archive_digest: Option<ContentDigest>,
    pub spaces: usize,
    pub revisions: u64,
    pub blobs: u64,
    pub raw_blob_bytes: u64,
    pub readable_keys: usize,
    pub sqlite_native_peak_bytes: Option<u64>,
}

pub(crate) struct VerifiedArchive {
    source: ArchiveRange,
    pub(crate) manifest: Manifest,
    spans: [EntrySpan; 5],
    pub(crate) report: FsckReport,
    pub(crate) cuts: SpaceCuts,
    pub(crate) keys: Vec<KeyCanary>,
}

impl VerifiedArchive {
    pub(crate) fn source(&self) -> &ArchiveRange {
        &self.source
    }

    pub(crate) fn control(&self) -> Result<ArchiveRange, PortError> {
        self.view(1)
    }

    pub(crate) fn canonical(&self) -> Result<impl Read + Seek + Send + 'static, PortError> {
        self.view(2)
    }

    pub(crate) fn restore_index(&self) -> Result<(u64, impl Read + use<>), PortError> {
        let mut source = authenticated_payload(
            BufReader::with_capacity(128 * 1024, self.view(3)?),
            self.manifest.index,
        );
        let count = read_index_header(&mut source, self.manifest.index.bytes)?;
        Ok((count, source))
    }

    pub(crate) fn blob(
        &self,
        record: &CasRecord,
    ) -> Result<impl Read + Seek + Send + 'static, PortError> {
        self.view(4)?
            .view(record.offset, record.compressed)
            .map_err(|_| invalid(ValidationReason::InvalidDigest))
    }

    fn view(&self, index: usize) -> Result<ArchiveRange, PortError> {
        self.source
            .view(self.spans[index].offset, self.spans[index].len)
            .map_err(io_error)
    }
}

pub async fn run_fsck(
    ctx: MaintenanceContext,
    input: FsckInput<'_>,
    external_keyring: &Path,
    options: BackupOptions,
) -> Result<FsckReport, PortError> {
    ctx.authority.require(ServicePurpose::Fsck)?;
    options.validate()?;
    crate::maintenance::bounded(ctx, "archive_fsck", |ctx, deadline| async move {
        let cancellation = ctx.budget.cancellation.clone();
        let report = run_fsck_inner(ctx, input, external_keyring, options).await?;
        deadline.check(&cancellation)?;
        Ok(report)
    })
    .await
}

async fn run_fsck_inner(
    ctx: MaintenanceContext,
    input: FsckInput<'_>,
    external_keyring: &Path,
    options: BackupOptions,
) -> Result<FsckReport, PortError> {
    match input {
        FsckInput::Archive(input) => {
            let keys = external_keyring.to_owned();
            let cancellation = ctx.budget.cancellation.clone();
            let verified = crate::maintenance::read_source(&cancellation, move || {
                verify_archive(input, &keys, &ctx.budget, options)
            })
            .await?;
            Ok(verified.report)
        }
        FsckInput::Live { canonical, control } => {
            verify_live(ctx, canonical, control, external_keyring, options).await
        }
    }
}

pub(crate) fn finish_range_read<T>(
    source: &ArchiveRange,
    cancellation: &Cancellation,
    result: Result<T, PortError>,
) -> Result<T, PortError> {
    check_cancelled(cancellation)?;
    if let Some(kind) = source.source_error() {
        return Err(io_error(kind.into()));
    }
    result
}

pub(crate) fn verify_archive(
    input: ArchiveInput,
    keyring: &Path,
    budget: &CallBudget,
    options: BackupOptions,
) -> Result<VerifiedArchive, PortError> {
    check_cancelled(&budget.cancellation)?;
    let source = input.source.with_cancellation(budget.cancellation.clone());
    let result = verify_archive_inner(source.clone(), keyring, budget, options);
    finish_range_read(&source, &budget.cancellation, result)
}

fn verify_archive_inner(
    source: ArchiveRange,
    keyring: &Path,
    budget: &CallBudget,
    options: BackupOptions,
) -> Result<VerifiedArchive, PortError> {
    let (mut zip, spans) = open_zip(
        source.clone(),
        ZipLimits {
            bytes: options.max_archive_bytes,
            metadata_bytes: MANIFEST_LIMIT as u64,
            entries: ZIP_NAMES.len(),
        },
    )?;
    if zip.len() != ZIP_NAMES.len() || !zip.comment().is_empty() {
        return Err(invalid(ValidationReason::InvalidArchive));
    }
    let mut expected_crc32 = [0_u32; 4];
    for (index, name) in ZIP_NAMES.into_iter().enumerate() {
        let entry = zip
            .by_index_data(index)
            .map_err(|_| invalid(ValidationReason::InvalidArchive))?;
        if entry.name_raw() != name.as_bytes()
            || !entry.is_file()
            || entry.encrypted()
            || entry.compression() != CompressionMethod::Stored
            || entry.flags().is_using_data_descriptor()
            || !entry.comment().is_empty()
        {
            return Err(invalid(ValidationReason::InvalidArchive));
        }
        if index > 0 {
            expected_crc32[index - 1] = entry.crc32();
        }
    }
    let mut manifest_file = zip
        .by_index(0)
        .map_err(|_| invalid(ValidationReason::InvalidArchive))?;
    if manifest_file.size() > MANIFEST_LIMIT as u64 {
        return Err(invalid(ValidationReason::BudgetExceeded));
    }
    let mut bytes = Vec::new();
    manifest_file
        .read_to_end(&mut bytes)
        .map_err(|_| invalid(ValidationReason::InvalidArchive))?;
    let manifest: Manifest =
        serde_json::from_slice(&bytes).map_err(|_| invalid(ValidationReason::InvalidArchive))?;
    if manifest.version != 1 {
        return Err(invalid(ValidationReason::UnsupportedContainer));
    }
    if !manifest.installation.is_v1() {
        return Err(invalid(ValidationReason::InvalidId));
    }
    drop(manifest_file);
    drop(zip);
    let spans: [EntrySpan; 5] = spans
        .try_into()
        .map_err(|_| invalid(ValidationReason::InvalidArchive))?;
    let expected_payloads = [
        manifest.control,
        manifest.canonical,
        manifest.index,
        manifest.cas,
    ];
    for (i, expected) in expected_payloads.iter().enumerate() {
        if spans[i + 1].len != expected.bytes {
            return Err(invalid(ValidationReason::InvalidDigest));
        }
    }
    // Hash the entire archive and verify all four Stored entry BLAKE3 digests
    // and ZIP CRC-32 checksums in a single sequential pass.
    let archive_digest = hash_archive_and_entries(
        &source,
        &spans,
        &expected_payloads,
        &expected_crc32,
        options.max_archive_bytes,
        &budget.cancellation,
    )?;
    let view = |index: usize| {
        source
            .view(spans[index].offset, spans[index].len)
            .map_err(io_error)
    };
    let mut index = CasIndex::open(view(3)?, manifest.index.bytes, view(4)?)?;
    let (blobs, raw_blob_bytes) = check_index_and_data(&mut index, budget, &options)?;
    let databases = verify_databases(
        view(1)?,
        view(2)?,
        &manifest,
        keyring,
        budget,
        &options,
        Some(&mut index),
    )?;
    let report = FsckReport {
        installation: manifest.installation.clone(),
        backend: manifest.backend,
        archive_digest: Some(archive_digest),
        spaces: databases.cuts.histories.len(),
        revisions: databases.revisions,
        blobs,
        raw_blob_bytes,
        readable_keys: databases.keys.len(),
        sqlite_native_peak_bytes: databases.native_peak,
    };
    Ok(VerifiedArchive {
        source,
        manifest,
        spans,
        report,
        cuts: databases.cuts,
        keys: databases.keys,
    })
}

// Both sources enumerate Spaces in the same order as the backup witness.
// Keep the epoch alongside each cursor only inside the verifier. A new
// restore always derives its expected epochs from the authenticated source.
#[derive(Default, serde::Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct SpaceCuts {
    pub(crate) histories: Vec<ChangeCursor>,
    pub(crate) epochs: Vec<i64>,
}

impl SpaceCuts {
    pub(crate) fn push(&mut self, cut: ChangeCursor, epoch: i64) -> Result<(), PortError> {
        check_history_count(self.histories.len() + 1)?;
        self.histories.push(cut);
        self.epochs.push(epoch);
        Ok(())
    }
}

fn hash_archive_and_entries(
    source: &ArchiveRange,
    spans: &[EntrySpan; 5],
    expected_payloads: &[Payload; 4],
    expected_crc32: &[u32; 4],
    max_archive_bytes: u64,
    cancellation: &Cancellation,
) -> Result<ContentDigest, PortError> {
    let total = source.len();
    if total > max_archive_bytes {
        return Err(invalid(ValidationReason::BudgetExceeded));
    }
    let mut order = [0usize, 1, 2, 3];
    order.sort_by_key(|&i| spans[i + 1].offset);
    let mut prev_end = 0_u64;
    for &i in &order {
        let span = spans[i + 1];
        let end = span
            .offset
            .checked_add(span.len)
            .ok_or_else(|| invalid(ValidationReason::InvalidArchive))?;
        if span.offset < prev_end || end > total {
            return Err(invalid(ValidationReason::InvalidArchive));
        }
        prev_end = end;
    }

    let mut whole = source.clone();
    let mut whole_hasher = blake3::Hasher::new();
    let mut entry_hashers = [
        blake3::Hasher::new(),
        blake3::Hasher::new(),
        blake3::Hasher::new(),
        blake3::Hasher::new(),
    ];
    let mut entry_crcs = [0xffff_ffff_u32; 4];
    let mut buf = vec![0_u8; 128 * 1024];
    let mut pos = 0_u64;
    let mut cursor = 0_usize;

    loop {
        check_cancelled(cancellation)?;
        let read = whole.read(&mut buf).map_err(io_error)?;
        if read == 0 {
            break;
        }
        let chunk = &buf[..read];
        let chunk_start = pos;
        pos = pos
            .checked_add(read as u64)
            .ok_or_else(|| invalid(ValidationReason::BudgetExceeded))?;
        if pos > max_archive_bytes {
            return Err(invalid(ValidationReason::BudgetExceeded));
        }
        whole_hasher.update(chunk);

        while cursor < order.len() {
            let idx = order[cursor];
            let span = spans[idx + 1];
            let span_end = span.offset + span.len;
            if pos <= span.offset {
                break;
            }
            if chunk_start >= span_end {
                cursor += 1;
                continue;
            }
            let lo = (span.offset.max(chunk_start) - chunk_start) as usize;
            let hi = (span_end.min(pos) - chunk_start) as usize;
            let slice = &chunk[lo..hi];
            entry_hashers[idx].update(slice);
            entry_crcs[idx] = crate::import::crc32_ieee_update(entry_crcs[idx], slice);
            if pos >= span_end {
                cursor += 1;
            } else {
                break;
            }
        }
    }
    if pos != total {
        return Err(invalid(ValidationReason::InvalidDigest));
    }
    for i in 0..4 {
        let digest = ContentDigest::from_bytes(*entry_hashers[i].finalize().as_bytes());
        if digest != expected_payloads[i].digest {
            return Err(invalid(ValidationReason::InvalidDigest));
        }
        if !entry_crcs[i] != expected_crc32[i] {
            return Err(invalid(ValidationReason::InvalidArchive));
        }
    }
    Ok(ContentDigest::from_bytes(
        *whole_hasher.finalize().as_bytes(),
    ))
}

struct Databases {
    cuts: SpaceCuts,
    revisions: u64,
    keys: Vec<KeyCanary>,
    native_peak: Option<u64>,
    chats: Option<SpoolChatChecks>,
}

fn verify_databases(
    control: ArchiveRange,
    canonical: ArchiveRange,
    manifest: &Manifest,
    keyring: &Path,
    budget: &CallBudget,
    options: &BackupOptions,
    cas: Option<&mut CasIndex>,
) -> Result<Databases, PortError> {
    if control.len() != manifest.control.bytes || canonical.len() != manifest.canonical.bytes {
        return Err(invalid(ValidationReason::InvalidDigest));
    }
    let mut native_peak = None;
    let mut chats = None;
    let (keys, cuts, revisions) = match manifest.backend {
        BackupArtifactKind::SqliteSnapshotV1 => {
            let (facts, peak) = crate::sqlite_process::verify_sqlite(
                &options.sqlite_verifier,
                manifest,
                control,
                canonical,
                cas.as_deref(),
                &budget.cancellation,
            )?;
            native_peak = Some(peak);
            (
                verify_backup_keys(keyring, facts.keys, budget.clone())?,
                facts.cuts,
                facts.revisions,
            )
        }
        BackupArtifactKind::PostgresSpoolV1 => {
            let mut identities = SpaceIdentities::default();
            let (cuts, revisions, spool_chats) =
                verify_canonical_spool(canonical, manifest, budget, options, cas, &mut identities)?;
            chats = Some(spool_chats);
            let keys = verify_control_spool(
                control,
                manifest,
                keyring,
                budget,
                &cuts.histories,
                &mut identities,
            )?;
            (keys, cuts, revisions)
        }
    };
    Ok(Databases {
        cuts,
        revisions,
        keys,
        native_peak,
        chats,
    })
}

// A native key ID, hash, state and sealed canary together fit in 256 bytes.
const MAX_BACKUP_KEY_FIELDS_BYTES: usize = MAX_BACKUP_KEYS * 256;

#[derive(serde::Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct SqliteFacts {
    pub(crate) keys: Vec<BackupKeyRow>,
    pub(crate) cuts: SpaceCuts,
    pub(crate) revisions: u64,
}

fn check_sqlite_epoch(
    row: &rusqlite::Row<'_>,
    installation: &InstallationId,
) -> Result<(), PortError> {
    use rusqlite::types::ValueRef;
    if row.get_ref(0).map_err(sql_error)? != ValueRef::Text(installation.as_str().as_bytes())
        || row.get::<_, i64>(1).map_err(sql_error)? != i64::from(SUPPORTED_V1_EPOCH)
        || row.get_ref(2).map_err(sql_error)? != ValueRef::Text(b"ready")
    {
        return Err(invalid(ValidationReason::InvalidState));
    }
    Ok(())
}

pub(crate) fn verify_sqlite_control_epoch(
    db: &Connection,
    installation: &InstallationId,
) -> Result<(), PortError> {
    let mut query = db
        .prepare(
            "SELECT installation_id,epoch_version,state FROM v1_storage_epoch WHERE singleton=1",
        )
        .map_err(sql_error)?;
    let mut rows = query.query([]).map_err(sql_error)?;
    let row = rows
        .next()
        .map_err(sql_error)?
        .ok_or_else(|| invalid(ValidationReason::InvalidState))?;
    check_sqlite_epoch(row, installation)
}

pub(crate) fn verify_sqlite_canonical_epoch(
    db: &Connection,
    installation: &InstallationId,
) -> Result<notarium_canonical::schema::LocalCasPairingIdentity, PortError> {
    let mut query = db
        .prepare(
            "SELECT installation_id,epoch_version,migration_state,schema_version,manifest_checksum,
                initialized_at_sec,initialized_at_nsec,updated_at_sec,updated_at_nsec
         FROM schema_meta WHERE singleton_id=1",
        )
        .map_err(sql_error)?;
    let mut rows = query.query([]).map_err(sql_error)?;
    let row = rows
        .next()
        .map_err(sql_error)?
        .ok_or_else(|| invalid(ValidationReason::InvalidState))?;
    check_sqlite_epoch(row, installation)?;
    let checksum = row
        .get_ref(4)
        .map_err(sql_error)?
        .as_blob()
        .map_err(|_| invalid(ValidationReason::InvalidArchive))?;
    verify_schema_witness(row.get(3).map_err(sql_error)?, checksum)?;
    // Both timestamps are replaced during restore. Decode them before the
    // journal pins an archive, including the identity used to pair the CAS.
    let timestamp = |index: usize| {
        notarium_canonical::codec::decode_timestamp_parts(
            row.get(index).map_err(sql_error)?,
            row.get(index + 1).map_err(sql_error)?,
        )
        .map_err(|_| invalid(ValidationReason::InvalidArchive))
    };
    let initialized = timestamp(5)?;
    timestamp(7)?;
    Ok(notarium_canonical::schema::LocalCasPairingIdentity {
        version: 1,
        installation_id: installation.as_str().to_owned(),
        initialized_at_sec: initialized.unix_seconds(),
        initialized_at_nsec: i64::from(initialized.nanosecond()),
    })
}

// The participants already check the physical copies while spooling. Share
// the catalog, epoch and foreign key checks with the archive reader, which
// must also run its own integrity_check on the supplied bytes.
pub(crate) fn verify_sqlite_canonical_snapshot(
    db: &Connection,
    installation: &InstallationId,
) -> Result<(), PortError> {
    check_sqlite_canonical(db)?;
    verify_sqlite_canonical_epoch(db, installation)?;
    check_foreign_keys(db)
}

pub(crate) fn verify_sqlite_control_snapshot(
    db: &Connection,
    installation: &InstallationId,
) -> Result<(), PortError> {
    check_sqlite_control(db)?;
    verify_sqlite_control_epoch(db, installation)?;
    check_foreign_keys(db)
}

pub(crate) fn inspect_sqlite(
    control: ArchiveRange,
    canonical: ArchiveRange,
    manifest: &Manifest,
    cancellation: &notarium_core::ports::Cancellation,
    index: Option<&mut CasIndex>,
) -> Result<SqliteFacts, PortError> {
    let mut identities = SpaceIdentities::default();
    let (cuts, revisions) =
        with_database(canonical, manifest.canonical.bytes, cancellation, |db| {
            verify_sqlite_canonical_snapshot(db, &manifest.installation)?;
            check_integrity(db)?;
            let archive = index.is_some();
            let revisions = verify_sqlite_references(db, index, archive, cancellation)?;
            let mut cuts = SpaceCuts::default();
            verify_sqlite_spaces(db, archive, |cut, epoch, identity| {
                identities.observe(cuts.histories.len(), identity)?;
                cuts.push(cut, epoch)
            })?;
            Ok((cuts, revisions))
        })?;
    let keys = with_database(control, manifest.control.bytes, cancellation, |db| {
        verify_sqlite_control_snapshot(db, &manifest.installation)?;
        check_integrity(db)?;
        verify_sqlite_operations(db, &cuts.histories, &mut identities, cancellation)?;
        sqlite_backup_keys(db)
    })?;
    Ok(SqliteFacts {
        keys,
        cuts,
        revisions,
    })
}

pub(crate) fn sqlite_backup_keys(db: &Connection) -> Result<Vec<BackupKeyRow>, PortError> {
    let mut controls = db
        .prepare(
            "SELECT key_id,key_hash,generation,state,canary FROM secret_keyring
             WHERE retired_at IS NULL ORDER BY generation LIMIT ?1",
        )
        .map_err(sql_error)?;
    let mut rows = controls
        .query([MAX_BACKUP_KEYS as i64 + 1])
        .map_err(sql_error)?;
    let mut keys = Vec::new();
    let mut bytes = 0;
    while let Some(row) = rows.next().map_err(sql_error)? {
        let key = BackupKeyRow {
            key_id: row.get(0).map_err(sql_error)?,
            key_hash: row.get(1).map_err(sql_error)?,
            generation: row.get(2).map_err(sql_error)?,
            state: row.get(3).map_err(sql_error)?,
            canary: row.get(4).map_err(sql_error)?,
        };
        bytes += key.key_id.len() + key.key_hash.len() + key.state.len() + key.canary.len();
        if keys.len() >= MAX_BACKUP_KEYS || bytes > MAX_BACKUP_KEY_FIELDS_BYTES {
            return Err(invalid(ValidationReason::BudgetExceeded));
        }
        keys.push(key);
    }
    Ok(keys)
}

pub(crate) fn verify_sqlite_spaces(
    db: &Connection,
    require_rotation: bool,
    mut observe: impl FnMut(ChangeCursor, i64, SpaceIdentity) -> Result<(), PortError>,
) -> Result<(), PortError> {
    let mut query = db
        .prepare(
            "SELECT s.space_id,s.history_incarnation,s.last_seq,s.root_folder_id,s.owner_id,
                    s.active_epoch,s.created_at_sec,s.created_at_nsec,s.slug,p.generation,s.space_kind
             FROM spaces s LEFT JOIN archive_privacy p ON p.space_id=s.space_id
             ORDER BY s.space_id",
        )
        .map_err(sql_error)?;
    let mut rows = query.query([]).map_err(sql_error)?;
    while let Some(row) = rows.next().map_err(sql_error)? {
        if let Some(generation) = row.get(9).map_err(sql_error)? {
            check_rotation_counter(generation, require_rotation)?;
        }
        let text = |i: usize| {
            row.get_ref(i)
                .map_err(sql_error)?
                .as_str()
                .map_err(|_| invalid(ValidationReason::InvalidArchive))
        };
        // The canonical reader decodes the slug as UTF-8 even during rotation.
        text(8)?;
        let epoch = row.get(5).map_err(sql_error)?;
        check_space_record(
            text(3)?,
            text(4)?,
            epoch,
            row.get(6).map_err(sql_error)?,
            row.get(7).map_err(sql_error)?,
            require_rotation,
        )?;
        let incarnation: Vec<u8> = row.get(1).map_err(sql_error)?;
        let seq: i64 = row.get(2).map_err(sql_error)?;
        observe(
            cursor(text(0)?, &incarnation, seq)?,
            epoch,
            SpaceIdentity::canonical(text(10)?, text(4)?)?,
        )?;
    }
    if require_rotation {
        let mut rooms = db
            .prepare("SELECT lease_epoch FROM collab_sessions WHERE room_state='active'")
            .map_err(sql_error)?;
        let mut rows = rooms.query([]).map_err(sql_error)?;
        while let Some(row) = rows.next().map_err(sql_error)? {
            check_rotation_counter(row.get(0).map_err(sql_error)?, true)?;
        }
        let missing_cut: bool = db
            .query_row(
                "SELECT EXISTS(
                    SELECT 1 FROM spaces s
                    WHERE s.last_seq > 0
                      AND NOT EXISTS(
                        SELECT 1 FROM change_commands c
                        WHERE c.space_id = s.space_id
                          AND c.history_incarnation = s.history_incarnation
                          AND c.last_seq = s.last_seq
                      )
                )",
                [],
                |row| row.get(0),
            )
            .map_err(sql_error)?;
        if missing_cut {
            return Err(invalid(ValidationReason::InvalidArchive));
        }
    }
    Ok(())
}

pub(crate) fn verify_sqlite_operations(
    db: &Connection,
    histories: &[ChangeCursor],
    identities: &mut SpaceIdentities,
    cancellation: &notarium_core::ports::Cancellation,
) -> Result<(), PortError> {
    Relations::default().verify(cancellation, |partition| {
        let mut stopped_early = false;
        for &table in notarium_control::store::TargetTable::ALL {
            check_cancelled(cancellation)?;
            let scan = table.visit_sqlite_snapshot(db, |record| {
                check_cancelled(cancellation)?;
                partition.control_links(record, histories, identities)?;
                if partition.is_full() {
                    stopped_early = true;
                    return Err(codec::cancelled_not_committed(
                        "fsck_sqlite_partition_full",
                        "partition full; splitting",
                    ));
                }
                Ok(())
            });
            match scan {
                Ok(()) => {}
                Err(PortError::Cancelled(_)) if stopped_early && !cancellation.is_cancelled() => {
                    break;
                }
                Err(err) => return Err(err),
            }
        }
        Ok(())
    })?;
    Ok(())
}

fn check_integrity(db: &Connection) -> Result<(), PortError> {
    let mut statement = db.prepare("PRAGMA integrity_check(1)").map_err(sql_error)?;
    if statement.column_count() != 1 {
        return Err(invalid(ValidationReason::InvalidArchive));
    }
    let mut rows = statement.query([]).map_err(sql_error)?;
    let Some(first) = rows.next().map_err(sql_error)? else {
        return Err(invalid(ValidationReason::InvalidArchive));
    };
    if first.get::<_, String>(0).map_err(sql_error)? != "ok"
        || rows.next().map_err(sql_error)?.is_some()
    {
        return Err(invalid(ValidationReason::InvalidArchive));
    }
    Ok(())
}

pub(crate) fn check_foreign_keys(db: &Connection) -> Result<(), PortError> {
    let mut foreign_keys = db.prepare("PRAGMA foreign_key_check").map_err(sql_error)?;
    if foreign_keys.column_count() != 4
        || foreign_keys
            .query([])
            .map_err(sql_error)?
            .next()
            .map_err(sql_error)?
            .is_some()
    {
        return Err(invalid(ValidationReason::InvalidArchive));
    }
    Ok(())
}

fn check_sqlite_blob_references_consistency(db: &Connection) -> Result<(), PortError> {
    let lost: bool = db.query_row(
        "SELECT EXISTS (SELECT 1 FROM blob_references r
            LEFT JOIN blob_catalog c ON c.space_id=r.space_id AND c.content_blake3=r.content_blake3
            LEFT JOIN blob_publications p ON p.space_id=r.space_id AND p.publication_id=r.publication_id
            WHERE c.content_blake3 IS NULL OR p.publication_id IS NULL OR p.content_blake3<>r.content_blake3
               OR c.admission_state<>'open' OR c.blob_state<>'active' OR c.quarantined_at_ms IS NOT NULL
               OR p.codec<>'local_zstd_v1' OR p.part_count<>1
               OR p.state<>'active' OR p.manifest_sealed<>1 OR p.raw_size<>c.raw_size
               OR c.current_publication_id IS DISTINCT FROM p.publication_id)",
        [], |row| row.get(0),
    ).map_err(sql_error)?;
    if lost {
        return Err(invalid(ValidationReason::InvalidState));
    }
    Ok(())
}

/// Lightweight CAS reference and publication check used by online `run_backup`.
pub(crate) fn verify_sqlite_cas_refs(
    db: &Connection,
    cancellation: &Cancellation,
) -> Result<(), PortError> {
    check_sqlite_blob_references_consistency(db)?;
    let mut query = db
        .prepare(
            "SELECT c.ref_count,
                (SELECT count(*) FROM blob_references r WHERE r.space_id=c.space_id AND r.content_blake3=c.content_blake3),
                c.current_publication_id
             FROM blob_catalog c",
        )
        .map_err(sql_error)?;
    let mut rows = query.query([]).map_err(sql_error)?;
    while let Some(row) = rows.next().map_err(sql_error)? {
        check_cancelled(cancellation)?;
        let ref_count: i64 = row.get(0).map_err(sql_error)?;
        let count: i64 = row.get(1).map_err(sql_error)?;
        if ref_count != count {
            return Err(invalid(ValidationReason::InvalidState));
        }
        if count == 0 {
            continue;
        }
        let publication: String = row.get(2).map_err(sql_error)?;
        check_local_publication_id(&publication)?;
    }
    Ok(())
}

// Check archived publication names and the fresh local names used to
// reopen a pending installation's files.
pub(crate) fn check_local_publication_id(publication: &str) -> Result<(), PortError> {
    if !valid_publication(publication) {
        return Err(invalid(ValidationReason::InvalidArchive));
    }
    Ok(())
}

pub(crate) fn verify_sqlite_references(
    db: &Connection,
    mut index: Option<&mut CasIndex>,
    require_rotation: bool,
    cancellation: &notarium_core::ports::Cancellation,
) -> Result<u64, PortError> {
    let missing_root: bool = db
        .query_row(
            "SELECT EXISTS (
            SELECT 1 FROM spaces s
            LEFT JOIN folder_heads f ON f.space_id=s.space_id AND f.folder_id=s.root_folder_id
            WHERE f.folder_id IS NULL OR f.is_root<>1
               OR f.parent_folder_id IS NOT NULL OR f.lifecycle_state<>'active'
        )",
            [],
            |row| row.get(0),
        )
        .map_err(sql_error)?;
    if missing_root {
        return Err(invalid(ValidationReason::InvalidState));
    }
    let revisions = check_sqlite_blob_owners(db, require_rotation, cancellation)?;
    check_sqlite_blob_references_consistency(db)?;
    // The catalog has one row per digest. Probe its verified owners in place
    // so shared bodies are decoded once without sorting or buffering chat rows.
    let mut chats = SqliteChatChecks::new(db)?;
    let mut query = db.prepare(
        "SELECT c.space_id,c.content_blake3,c.raw_size,c.ref_count,
            (SELECT count(*) FROM blob_references r WHERE r.space_id=c.space_id AND r.content_blake3=c.content_blake3),
            c.current_publication_id
         FROM blob_catalog c ORDER BY c.space_id,c.content_blake3",
    ).map_err(sql_error)?;
    let mut rows = query.query([]).map_err(sql_error)?;
    let mut ordinal = 0;
    while let Some(row) = rows.next().map_err(sql_error)? {
        let ref_count: i64 = row.get(3).map_err(sql_error)?;
        let count: i64 = row.get(4).map_err(sql_error)?;
        if ref_count != count {
            return Err(invalid(ValidationReason::InvalidState));
        }
        if count == 0 {
            continue;
        }
        let publication: String = row.get(5).map_err(sql_error)?;
        check_local_publication_id(&publication)?;
        if let Some(index) = index.as_deref_mut() {
            let id: String = row.get(0).map_err(sql_error)?;
            let raw: i64 = row.get(2).map_err(sql_error)?;
            let hash: Vec<u8> = row.get(1).map_err(sql_error)?;
            let record = index.expect(ordinal, &id, &hash, raw)?;
            index.verify_chat(&record, chats.get(&id, &hash)?, cancellation)?;
            ordinal += 1;
        }
    }
    if index.is_some_and(|index| index.count != ordinal) {
        return Err(invalid(ValidationReason::InvalidDigest));
    }
    Ok(revisions)
}

pub(crate) fn verify_control_epoch_record(
    seen: &mut bool,
    singleton: i64,
    epoch_version: i64,
    installation_id: &str,
    state: &str,
    expected_installation: &InstallationId,
) -> Result<(), PortError> {
    if *seen
        || singleton != 1
        || epoch_version != i64::from(SUPPORTED_V1_EPOCH)
        || installation_id != expected_installation.as_str()
        || state != "ready"
    {
        return Err(invalid(ValidationReason::InvalidState));
    }
    *seen = true;
    Ok(())
}

fn verify_control_spool(
    input: ArchiveRange,
    manifest: &Manifest,
    keyring: &Path,
    budget: &CallBudget,
    histories: &[ChangeCursor],
    identities: &mut SpaceIdentities,
) -> Result<Vec<KeyCanary>, PortError> {
    let result = verify_control_spool_inner(
        input.clone(),
        manifest,
        keyring,
        budget,
        histories,
        identities,
    );
    finish_range_read(&input, &budget.cancellation, result)
}

fn verify_control_spool_inner(
    input: ArchiveRange,
    manifest: &Manifest,
    keyring: &Path,
    budget: &CallBudget,
    histories: &[ChangeCursor],
    identities: &mut SpaceIdentities,
) -> Result<Vec<KeyCanary>, PortError> {
    let mut reader = SpoolReader::open(BufReader::with_capacity(128 * 1024, input.clone()))?;
    let witness = reader.witness().clone();
    if witness.installation != manifest.installation
        || witness.schema_version != TARGET_SCHEMA_VERSION
    {
        return Err(invalid(ValidationReason::InvalidState));
    }
    let mut keys = Vec::new();
    let mut key_bytes = 0;
    let mut found_installation = false;
    let mut checks = PgRowChecks::new(false)?;
    while let Some(row) = reader.next_record()? {
        check_cancelled(&budget.cancellation)?;
        checks.check_control(&row, None)?;
        match row {
            TargetRecord::V1StorageEpoch {
                singleton,
                installation_id,
                state,
                epoch_version,
                ..
            } => {
                verify_control_epoch_record(
                    &mut found_installation,
                    singleton,
                    epoch_version,
                    &installation_id,
                    &state,
                    &manifest.installation,
                )?;
            }
            TargetRecord::SecretKeyring {
                key_id,
                key_hash,
                generation,
                state,
                canary,
                retired_at: None,
                ..
            } => {
                if canary.len() > 1024 {
                    return Err(invalid(ValidationReason::InvalidArchive));
                }
                key_bytes += key_id.len() + key_hash.len() + state.len() + canary.len();
                if keys.len() >= MAX_BACKUP_KEYS || key_bytes > MAX_BACKUP_KEY_FIELDS_BYTES {
                    return Err(invalid(ValidationReason::BudgetExceeded));
                }
                keys.push(BackupKeyRow {
                    key_id,
                    key_hash,
                    generation,
                    state,
                    canary,
                });
            }
            _ => {}
        }
    }
    if !found_installation {
        return Err(invalid(ValidationReason::InvalidState));
    }
    keys.sort_unstable_by_key(|row| row.generation);
    let keys = verify_backup_keys(keyring, keys, budget.clone())?;
    if !keys
        .iter()
        .map(canary_identity)
        .eq(witness.canaries.iter().map(canary_identity))
    {
        return Err(invalid(ValidationReason::InvalidDigest));
    }
    Relations::new(false)?.verify(&budget.cancellation, |keys| {
        let mut scan = SpoolReader::open(BufReader::with_capacity(128 * 1024, input.clone()))?;
        while let Some(record) = scan.next_record()? {
            check_cancelled(&budget.cancellation)?;
            checks.check_control(&record, Some(keys))?;
            if keys.is_full() {
                break;
            }
            keys.control(&record)?;
            keys.control_links(record, histories, identities)?;
            if keys.is_full() {
                break;
            }
        }
        Ok(())
    })?;
    Ok(keys)
}

pub(crate) fn canary_identity(key: &KeyCanary) -> (&str, u64, bool, ContentDigest, bool) {
    (
        key.key.as_str(),
        key.generation,
        key.active,
        key.digest,
        key.readable,
    )
}

pub(crate) fn verify_postgres_schema_meta_row(
    row: &[PostgresSpoolValue],
    expected_installation: &InstallationId,
    schema_version: &mut u32,
) -> Result<(), PortError> {
    use crate::db_integrity::{SpoolRow, col};
    let r = SpoolRow(row);
    let invalid_state = |_| invalid(ValidationReason::InvalidState);
    let singleton = r
        .int(const { col("schema_meta", "singleton_id") })
        .map_err(invalid_state)?;
    let version = r
        .int(const { col("schema_meta", "schema_version") })
        .map_err(invalid_state)?;
    let epoch = r
        .int(const { col("schema_meta", "epoch_version") })
        .map_err(invalid_state)?;
    let installation = r
        .text(const { col("schema_meta", "installation_id") })
        .map_err(invalid_state)?;
    let state = r
        .text(const { col("schema_meta", "migration_state") })
        .map_err(invalid_state)?;
    let checksum = r
        .bytes(const { col("schema_meta", "manifest_checksum") })
        .map_err(invalid_state)?;
    if singleton != 1
        || *schema_version != 0
        || epoch != i64::from(SUPPORTED_V1_EPOCH)
        || installation != expected_installation.as_str()
        || state != "ready"
    {
        return Err(invalid(ValidationReason::InvalidState));
    }
    *schema_version =
        u32::try_from(version).map_err(|_| invalid(ValidationReason::InvalidState))?;
    verify_schema_witness(*schema_version, checksum)
}

pub(crate) fn verify_postgres_space_row(
    table: &str,
    row: &[PostgresSpoolValue],
    require_rotation: bool,
    observe: impl FnOnce(ChangeCursor, i64, SpaceIdentity) -> Result<(), PortError>,
) -> Result<(), PortError> {
    use crate::db_integrity::{SpoolRow, col};
    let r = SpoolRow(row);
    match table {
        "spaces" => {
            let id = r.text(const { col("spaces", "space_id") })?;
            let history = r.bytes(const { col("spaces", "history_incarnation") })?;
            let root = r.text(const { col("spaces", "root_folder_id") })?;
            let kind = r.text(const { col("spaces", "space_kind") })?;
            let owner = r.text(const { col("spaces", "owner_id") })?;
            let epoch = r.int(const { col("spaces", "active_epoch") })?;
            let seq = r.int(const { col("spaces", "last_seq") })?;
            let sec = r.int(const { col("spaces", "created_at_sec") })?;
            let nsec = r.int(const { col("spaces", "created_at_nsec") })?;
            check_space_record(root, owner, epoch, sec, nsec, require_rotation)?;
            observe(
                cursor(id, history, seq)?,
                epoch,
                SpaceIdentity::canonical(kind, owner)?,
            )
        }
        "archive_privacy" => {
            let generation = r.int(const { col("archive_privacy", "generation") })?;
            check_rotation_counter(generation, require_rotation)
        }
        "collab_sessions" => {
            let lease = r.int(const { col("collab_sessions", "lease_epoch") })?;
            let state = r.text(const { col("collab_sessions", "room_state") })?;
            check_rotation_counter(lease, require_rotation && state == "active")
        }
        _ => Ok(()),
    }
}

fn verify_canonical_spool(
    canonical: ArchiveRange,
    manifest: &Manifest,
    budget: &CallBudget,
    options: &BackupOptions,
    mut index: Option<&mut CasIndex>,
    identities: &mut SpaceIdentities,
) -> Result<(SpaceCuts, u64, SpoolChatChecks), PortError> {
    use crate::db_integrity::{SpoolRow, col};
    let mut cuts = SpaceCuts::default();
    let mut revisions = 0;
    let mut schema_version = 0;
    let mut ordinal = 0;
    let mut checks = PgRowChecks::new(true)?;
    let witness = scan_postgres_spool_v1_with_checkpoints(
        canonical.clone(),
        manifest.canonical.bytes,
        options.max_archive_bytes,
        options.max_pg_row_bytes,
        |table, row| {
            check_cancelled(&budget.cancellation)?;
            checks.check(table, row, None)?;
            match table.name {
                "schema_meta" => {
                    verify_postgres_schema_meta_row(
                        row,
                        &manifest.installation,
                        &mut schema_version,
                    )?;
                }
                "revisions" => revisions += 1,
                "blob_catalog" => {
                    let r = SpoolRow(row);
                    let space = r.text(const { col("blob_catalog", "space_id") })?;
                    let digest = r.bytes(const { col("blob_catalog", "content_blake3") })?;
                    let raw = r.int(const { col("blob_catalog", "raw_size") })?;
                    let refs = r.int(const { col("blob_catalog", "ref_count") })?;
                    if refs > 0
                        && let Some(index) = index.as_deref_mut()
                    {
                        index.expect(ordinal, space, digest, raw)?;
                        ordinal += 1;
                    }
                }
                _ => verify_postgres_space_row(
                    table.name,
                    row,
                    index.is_some(),
                    |cut, epoch, identity| {
                        identities.observe(cuts.histories.len(), identity)?;
                        cuts.push(cut, epoch)
                    },
                )?,
            }
            Ok(())
        },
        |_, _| check_cancelled(&budget.cancellation),
    )?;
    if schema_version == 0
        || schema_version != witness.schema_version
        || witness.installation != manifest.installation
        || !witness.canaries.is_empty()
        || cuts.histories != witness.histories
        || index.as_ref().is_some_and(|index| index.count != ordinal)
    {
        return Err(invalid(ValidationReason::InvalidState));
    }
    let chats = Relations::new(true)?.verify(&budget.cancellation, |keys| {
        let mut cas_ordinal = 0_u64;
        let replay_target = keys.replay_target_table();
        let mut saw_replay_target = false;
        let stopped_early = std::cell::Cell::new(false);
        let stop = || {
            stopped_early.set(true);
            codec::cancelled_not_committed("fsck_partition_early_stop", "partition pass complete")
        };
        let scan = scan_postgres_spool_v1_with_checkpoints(
            canonical.clone(),
            manifest.canonical.bytes,
            options.max_archive_bytes,
            options.max_pg_row_bytes,
            |table, row| {
                check_cancelled(&budget.cancellation)?;
                if let Some(target) = replay_target {
                    if table.name == target {
                        saw_replay_target = true;
                        keys.canonical(&mut checks, table, row)?;
                        if keys.replay_pass_done() {
                            return Err(stop());
                        }
                    } else if saw_replay_target {
                        return Err(stop());
                    }
                    return Ok(());
                }
                if table.name == "blob_catalog" {
                    let r = SpoolRow(row);
                    let refs = r.int(const { col("blob_catalog", "ref_count") })?;
                    if refs > 0 {
                        let space = r.text(const { col("blob_catalog", "space_id") })?;
                        let hash = r.bytes(const { col("blob_catalog", "content_blake3") })?;
                        let raw = r.int(const { col("blob_catalog", "raw_size") })?;
                        let publication =
                            r.text(const { col("blob_catalog", "current_publication_id") })?;
                        let current = cas_ordinal;
                        cas_ordinal += 1;
                        if let Some(index) = index.as_deref_mut()
                            && keys.includes_publication(space, publication)
                        {
                            let record = index.expect(current, space, hash, raw)?;
                            note_archived_parts(keys, &index.data, record, publication, budget)?;
                        }
                    }
                }
                keys.canonical(&mut checks, table, row)?;
                if keys.is_full() {
                    return Err(stop());
                }
                Ok(())
            },
            |_, _| {
                check_cancelled(&budget.cancellation)?;
                // Checkpoints stream inline during `collab_sessions`, which comes
                // after both replay targets (`folder_heads` and `chat_entries`),
                // so only replay passes can stop here without skipping later tables.
                if replay_target.is_some() {
                    return Err(stop());
                }
                Ok(())
            },
        );
        match scan {
            Ok(_) => Ok(()),
            Err(PortError::Cancelled(_))
                if stopped_early.get() && !budget.cancellation.is_cancelled() =>
            {
                Ok(())
            }
            Err(err) => Err(err),
        }
    })?;
    if let Some(index) = index {
        for (ordinal, chat) in chats.bodies() {
            check_cancelled(&budget.cancellation)?;
            let record = index.read(ordinal)?;
            index.verify_chat(&record, chat, &budget.cancellation)?;
        }
    }
    Ok((cuts, revisions, chats))
}

fn note_archived_parts(
    keys: &mut Partition<'_>,
    data: &ArchiveRange,
    record: CasRecord,
    publication: &str,
    budget: &CallBudget,
) -> Result<(), PortError> {
    const CHUNK: u64 = notarium_canonical::blobs::S3_MAX_RAW_CHUNK_BYTES as u64;
    // For a single part the whole-frame digest verified before the spool
    // scans is also the part digest. This includes every valid chat body.
    if record.raw <= CHUNK {
        keys.note_part_digest(
            record.space.as_str(),
            publication,
            0,
            record.raw as i64,
            record.digest.as_bytes(),
            true,
        );
        return Ok(());
    }
    let compressed = data
        .view(record.offset, record.compressed)
        .map_err(|_| invalid(ValidationReason::InvalidDigest))?;
    let mut decoder = open_tracked_zstd(compressed)?;
    let mut left = record.raw;
    for part in 0..record.raw.div_ceil(CHUNK) {
        let size = left.min(CHUNK);
        let actual = match copy_hash(
            &mut (&mut decoder).take(size),
            &mut io::sink(),
            size,
            &budget.cancellation,
        ) {
            Ok(actual) => actual,
            Err(PortError::Internal(_)) => {
                return Err(classify_zstd_decode_err(
                    decoder.get_ref().get_ref().io_err(),
                    &budget.cancellation,
                ));
            }
            Err(err) => return Err(err),
        };
        if actual.bytes != size {
            return Err(invalid(ValidationReason::InvalidDigest));
        }
        keys.note_part_digest(
            record.space.as_str(),
            publication,
            part as i64,
            size as i64,
            actual.digest.as_bytes(),
            true,
        );
        left -= size;
    }
    finish_tracked_zstd(decoder, record.compressed, &budget.cancellation)
}

const CAS_INDEX_PREFETCH_RECORDS: u64 = 1024;

pub(crate) struct CasIndex {
    records: ArchiveRange,
    data: ArchiveRange,
    pub(crate) count: u64,
    buffer: Vec<u8>,
    buffered_from: u64,
    buffered_count: u64,
}

impl CasIndex {
    pub(crate) fn open(
        mut records: ArchiveRange,
        bytes: u64,
        data: ArchiveRange,
    ) -> Result<Self, PortError> {
        if bytes != records.len() {
            return Err(invalid(ValidationReason::InvalidArchive));
        }
        let count = read_index_header(&mut records, bytes)?;
        Ok(Self {
            records,
            data,
            count,
            buffer: Vec::new(),
            buffered_from: 0,
            buffered_count: 0,
        })
    }

    pub(crate) fn sources(&self) -> (ArchiveRange, ArchiveRange) {
        (self.records.clone(), self.data.clone())
    }

    pub(crate) fn read(&mut self, ordinal: u64) -> Result<CasRecord, PortError> {
        if ordinal >= self.count {
            return Err(invalid(ValidationReason::InvalidDigest));
        }
        if ordinal < self.buffered_from || ordinal >= self.buffered_from + self.buffered_count {
            let chunk = (self.count - ordinal).min(CAS_INDEX_PREFETCH_RECORDS);
            let byte_len = (chunk * CAS_RECORD_BYTES) as usize;
            self.buffered_count = 0;
            self.buffer.resize(byte_len, 0);
            self.records
                .seek(SeekFrom::Start(
                    CAS_HEADER_BYTES + ordinal * CAS_RECORD_BYTES,
                ))
                .map_err(io_error)?;
            self.records
                .read_exact(&mut self.buffer)
                .map_err(io_error)?;
            self.buffered_from = ordinal;
            self.buffered_count = chunk;
        }
        let start = ((ordinal - self.buffered_from) * CAS_RECORD_BYTES) as usize;
        let mut slice = &self.buffer[start..start + CAS_RECORD_BYTES as usize];
        CasRecord::read(&mut slice)
    }

    fn expect(
        &mut self,
        ordinal: u64,
        space: &str,
        hash: &[u8],
        raw: i64,
    ) -> Result<CasRecord, PortError> {
        let found = self.read(ordinal)?;
        if found.space.as_str() != space
            || found.digest.as_bytes() != hash
            || i64::try_from(found.raw).ok() != Some(raw)
        {
            return Err(invalid(ValidationReason::InvalidDigest));
        }
        Ok(found)
    }

    fn verify_chat(
        &self,
        record: &CasRecord,
        chat: ChatCheck,
        cancellation: &Cancellation,
    ) -> Result<(), PortError> {
        if chat == ChatCheck::Skip {
            return Ok(());
        }
        chat.check_size(record.raw)?;
        let slice = self
            .data
            .view(record.offset, record.compressed)
            .map_err(|_| invalid(ValidationReason::InvalidDigest))?;
        verify_frame(slice, record, chat, cancellation)
    }
}

fn read_index_header(input: &mut impl Read, bytes: u64) -> Result<u64, PortError> {
    if bytes < CAS_HEADER_BYTES {
        return Err(invalid(ValidationReason::InvalidArchive));
    }
    let mut head = [0; CAS_HEADER_BYTES as usize];
    input
        .read_exact(&mut head)
        .map_err(authenticated_io_error)?;
    let count = u64::from_be_bytes(head[8..].try_into().unwrap());
    if &head[..8] != CAS_INDEX_MAGIC
        || count
            .checked_mul(CAS_RECORD_BYTES)
            .and_then(|size| size.checked_add(CAS_HEADER_BYTES))
            != Some(bytes)
    {
        return Err(invalid(ValidationReason::InvalidArchive));
    }
    Ok(count)
}

fn check_index_and_data(
    index: &mut CasIndex,
    budget: &CallBudget,
    options: &BackupOptions,
) -> Result<(u64, u64), PortError> {
    if index.count > options.max_index_records {
        return Err(invalid(ValidationReason::BudgetExceeded));
    }
    const MAX_BUFFERED_FRAME_BYTES: u64 = 4 * 1024 * 1024;
    let mut data_reader = BufReader::with_capacity(128 * 1024, index.data.clone());
    data_reader.seek(SeekFrom::Start(0)).map_err(io_error)?;
    let mut dctx = zstd::stream::raw::Decoder::new().map_err(io_error)?;
    let mut out_scratch = vec![0_u8; 64 * 1024];
    let mut frame_buf = Vec::new();
    let mut offset = 0_u64;
    let mut total_raw = 0_u64;
    let mut previous = None;
    for position in 0..index.count {
        let record = index.read(position)?;
        let key = (record.space.clone(), record.digest);
        if record.offset != offset
            || record.compressed == 0
            || previous
                .as_ref()
                .is_some_and(|key_before| key_before >= &key)
        {
            return Err(invalid(ValidationReason::InvalidArchive));
        }
        // Restoring a Local archive installs this frame verbatim. It must
        // remain readable through the same bounded CAS reader after restore.
        if record.raw > MAX_BLOB_DECODE_BYTES || record.compressed > MAX_LOCAL_COMPRESSED_READ_BYTES
        {
            return Err(invalid(ValidationReason::BudgetExceeded));
        }
        total_raw = total_raw
            .checked_add(record.raw)
            .filter(|size| *size <= crate::backup_format::raw_cas_limit(options.max_archive_bytes))
            .ok_or_else(|| invalid(ValidationReason::BudgetExceeded))?;
        if record
            .offset
            .checked_add(record.compressed)
            .is_none_or(|end| end > index.data.len())
        {
            return Err(invalid(ValidationReason::InvalidArchive));
        }
        if record.compressed <= MAX_BUFFERED_FRAME_BYTES {
            frame_buf.resize(record.compressed as usize, 0);
            data_reader.read_exact(&mut frame_buf).map_err(io_error)?;
            verify_frame_slice(
                &mut dctx,
                &mut out_scratch,
                &frame_buf,
                &record,
                &budget.cancellation,
            )?;
        } else {
            let slice = index
                .data
                .view(record.offset, record.compressed)
                .map_err(io_error)?;
            verify_frame(slice, &record, ChatCheck::Skip, &budget.cancellation)?;
            data_reader
                .seek(SeekFrom::Start(offset + record.compressed))
                .map_err(io_error)?;
        }
        offset += record.compressed;
        previous = Some(key);
    }
    if offset != index.data.len() {
        return Err(invalid(ValidationReason::InvalidArchive));
    }
    Ok((index.count, total_raw))
}

/// Verify an in-memory single-frame Zstd CAS blob using a caller-owned reusable
/// decompression context and scratch output buffer (zero per-blob DCtx or
/// `BufReader` allocations).
pub(crate) fn verify_frame_slice(
    dctx: &mut zstd::stream::raw::Decoder<'static>,
    out_scratch: &mut [u8],
    frame: &[u8],
    record: &CasRecord,
    cancellation: &Cancellation,
) -> Result<(), PortError> {
    use zstd::stream::raw::{InBuffer, Operation, OutBuffer};
    if frame.len() as u64 != record.compressed {
        return Err(invalid(ValidationReason::InvalidDigest));
    }
    dctx.reinit().map_err(io_error)?;
    dctx.set_parameter(zstd::zstd_safe::DParameter::WindowLogMax(23))
        .map_err(io_error)?;
    let mut in_buf = InBuffer::around(frame);
    let mut hash = blake3::Hasher::new();
    let mut raw_bytes = 0_u64;
    loop {
        check_cancelled(cancellation)?;
        let mut out_buf = OutBuffer::around(out_scratch);
        let before_in = in_buf.pos();
        // `frame` is already buffered in memory, so decoder errors represent
        // corrupt frames or `WindowLogMax(23)` violations rather than I/O faults.
        let status = dctx
            .run(&mut in_buf, &mut out_buf)
            .map_err(|_| invalid(ValidationReason::InvalidDigest))?;
        let produced = out_buf.as_slice();
        if !produced.is_empty() {
            raw_bytes = raw_bytes
                .checked_add(produced.len() as u64)
                .ok_or_else(|| invalid(ValidationReason::InvalidDigest))?;
            if raw_bytes > record.raw {
                return Err(invalid(ValidationReason::InvalidDigest));
            }
            hash.update(produced);
        }
        if status == 0 {
            break;
        }
        if in_buf.pos() == before_in && produced.is_empty() {
            return Err(invalid(ValidationReason::InvalidDigest));
        }
    }
    if in_buf.pos() != frame.len()
        || raw_bytes != record.raw
        || hash.finalize().as_bytes() != record.digest.as_bytes()
    {
        return Err(invalid(ValidationReason::InvalidDigest));
    }
    Ok(())
}

pub(crate) struct TrackedRead<R> {
    inner: R,
    io_err: Option<io::ErrorKind>,
}

impl<R> TrackedRead<R> {
    pub(crate) fn new(inner: R) -> Self {
        Self {
            inner,
            io_err: None,
        }
    }

    pub(crate) fn io_err(&self) -> Option<io::ErrorKind> {
        self.io_err
    }
}

impl<R: Read> Read for TrackedRead<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self.inner.read(buf) {
            Ok(n) => {
                if self.io_err == Some(io::ErrorKind::Interrupted) {
                    self.io_err = None;
                }
                Ok(n)
            }
            Err(err) => {
                if matches!(self.io_err, None | Some(io::ErrorKind::Interrupted)) {
                    self.io_err = Some(err.kind());
                }
                Err(err)
            }
        }
    }
}

impl<R: Seek> Seek for TrackedRead<R> {
    fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
        self.inner.seek(pos)
    }
}

pub(crate) type TrackedZstdDecoder<R> =
    zstd::stream::read::Decoder<'static, BufReader<TrackedRead<R>>>;

pub(crate) fn open_tracked_zstd<R: Read + Seek>(
    input: R,
) -> Result<TrackedZstdDecoder<R>, PortError> {
    let tracked = TrackedRead::new(input);
    let mut decoder =
        zstd::stream::read::Decoder::with_buffer(BufReader::with_capacity(64 * 1024, tracked))
            .map_err(io_error)?
            .single_frame();
    decoder.window_log_max(23).map_err(io_error)?;
    Ok(decoder)
}

pub(crate) fn classify_zstd_decode_err(
    io_err: Option<io::ErrorKind>,
    cancellation: &Cancellation,
) -> PortError {
    if let Err(cancelled) = check_cancelled(cancellation) {
        return cancelled;
    }
    if let Some(kind) = io_err {
        io_error(kind.into())
    } else {
        invalid(ValidationReason::InvalidDigest)
    }
}

pub(crate) fn finish_tracked_zstd<R: Read + Seek>(
    mut decoder: TrackedZstdDecoder<R>,
    expected_compressed: u64,
    cancellation: &Cancellation,
) -> Result<(), PortError> {
    match decoder.read(&mut [0]) {
        Ok(0) => {}
        Ok(_) => return Err(invalid(ValidationReason::InvalidDigest)),
        Err(_) => {
            return Err(classify_zstd_decode_err(
                decoder.get_ref().get_ref().io_err(),
                cancellation,
            ));
        }
    }
    let mut buffered = decoder.finish();
    if buffered.stream_position().map_err(io_error)? != expected_compressed {
        return Err(invalid(ValidationReason::InvalidDigest));
    }
    Ok(())
}

pub(crate) fn verify_frame(
    input: impl Read + Seek,
    record: &CasRecord,
    chat: ChatCheck,
    cancellation: &Cancellation,
) -> Result<(), PortError> {
    chat.check_size(record.raw)?;
    let mut decoder = open_tracked_zstd(input)?;
    let mut body = Vec::with_capacity(if chat == ChatCheck::Skip {
        0
    } else {
        record.raw as usize
    });
    let decode = if chat == ChatCheck::Skip {
        copy_hash(&mut decoder, &mut io::sink(), record.raw, cancellation)
    } else {
        copy_hash(&mut decoder, &mut body, record.raw, cancellation)
    };
    let raw = match decode {
        Ok(raw) => raw,
        Err(PortError::Internal(_)) => {
            return Err(classify_zstd_decode_err(
                decoder.get_ref().get_ref().io_err(),
                cancellation,
            ));
        }
        Err(err) => return Err(err),
    };
    finish_tracked_zstd(decoder, record.compressed, cancellation)?;
    if raw.bytes != record.raw || raw.digest != record.digest {
        return Err(invalid(ValidationReason::InvalidDigest));
    }
    chat.verify(&body)
}

pub(crate) fn cursor(space: &str, history: &[u8], seq: i64) -> Result<ChangeCursor, PortError> {
    Ok(ChangeCursor {
        scope: HistoryScope {
            space_id: SpaceId::parse(space)?,
            incarnation: HistoryIncarnation::from_bytes(
                history
                    .try_into()
                    .map_err(|_| invalid(ValidationReason::InvalidState))?,
            ),
        },
        after: SpaceSeq::new(
            u64::try_from(seq).map_err(|_| invalid(ValidationReason::InvalidState))?,
        )?,
    })
}

async fn verify_live(
    ctx: MaintenanceContext,
    canonical: &CanonicalStore,
    control: &ControlBackup,
    external_keyring: &Path,
    options: BackupOptions,
) -> Result<FsckReport, PortError> {
    let budget = ctx.budget;
    let mut pair = capture_pair(
        MaintenanceContext {
            authority: ServiceAuthority::admit(ServicePurpose::Backup),
            budget: budget.clone(),
        },
        canonical,
        control,
        None,
    )
    .await?;
    let installation = pair.canonical_spool.receipt().witness.installation.clone();
    let backend = pair.canonical_spool.receipt().kind;
    let verified: Result<_, PortError> = async {
        let (manifest, database_inputs) = live_inputs(&mut pair)?;
        let keys = external_keyring.to_owned();
        let database_budget = budget.clone();
        let verify_options = options.clone();
        let spools = (pair.control_spool.clone(), pair.canonical_spool.clone());
        let databases = pair
            .workers
            .spawn(move || {
                let _spools = spools;
                check_cancelled(&database_budget.cancellation)?;
                verify_databases(
                    database_inputs.0,
                    database_inputs.1,
                    &manifest,
                    &keys,
                    &database_budget,
                    &verify_options,
                    None,
                )
            })?
            .wait(&budget.cancellation)
            .await?;
        let (blobs, raw_blob_bytes) =
            crate::backup::verify_live_cas(canonical, &budget, &mut pair, options, databases.chats)
                .await?;
        Ok(FsckReport {
            installation,
            backend,
            archive_digest: None,
            spaces: databases.cuts.histories.len(),
            revisions: databases.revisions,
            blobs,
            raw_blob_bytes,
            readable_keys: databases.keys.len(),
            sqlite_native_peak_bytes: databases.native_peak,
        })
    }
    .await;
    let released = pair.release().await;
    let report = verified?;
    released?;
    Ok(report)
}

fn live_inputs(
    pair: &mut crate::backup::Pair,
) -> Result<(Manifest, (ArchiveRange, ArchiveRange)), PortError> {
    let ctrl = pair.control.try_clone().map_err(io_error)?;
    let canon = pair.canonical.try_clone().map_err(io_error)?;
    let empty = Payload {
        bytes: 0,
        digest: ContentDigest::from_bytes([0; 32]),
    };
    let manifest = Manifest {
        version: 1,
        installation: pair.canonical_spool.receipt().witness.installation.clone(),
        backend: pair.canonical_spool.receipt().kind,
        control: Payload {
            bytes: pair.control_spool.receipt().bytes,
            digest: pair.control_spool.receipt().digest,
        },
        canonical: Payload {
            bytes: pair.canonical_spool.receipt().bytes,
            digest: pair.canonical_spool.receipt().digest,
        },
        index: empty,
        cas: empty,
    };
    let control_bytes = manifest.control.bytes;
    let canonical_bytes = manifest.canonical.bytes;
    let control: Box<dyn SeekRead> = Box::new(ctrl);
    let canonical: Box<dyn SeekRead> = Box::new(canon);
    Ok((
        manifest,
        (
            RangeSource::with_length(control, control_bytes),
            RangeSource::with_length(canonical, canonical_bytes),
        ),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use notarium_core::ports::ChatInputBody;

    #[test]
    fn archived_chat_checks_text_and_model_limits_before_decoding() {
        let mut body = br#"{"text":"reply","interruption":null,"tool_calls":[]}"#.to_vec();
        body.resize(ChatInputBody::MAX_ENTRY_BYTES, b' ');
        let compressed = zstd::stream::encode_all(body.as_slice(), 3).unwrap();
        let record = CasRecord {
            space: SpaceId::from_bytes([1; 16]),
            digest: ContentDigest::from_bytes(*blake3::hash(&body).as_bytes()),
            offset: 0,
            compressed: compressed.len() as u64,
            raw: body.len() as u64,
        };
        let mut bytes = CAS_INDEX_MAGIC.to_vec();
        bytes.extend_from_slice(&1_u64.to_be_bytes());
        record.write(&mut bytes).unwrap();
        let records = ArchiveInput::new(io::Cursor::new(bytes)).unwrap().source;
        let stop_data = Cancellation::default();
        let data = ArchiveInput::new(io::Cursor::new(compressed))
            .unwrap()
            .source
            .with_cancellation(stop_data.clone());
        let index = CasIndex::open(records, CAS_HEADER_BYTES + CAS_RECORD_BYTES, data).unwrap();
        for chat in [ChatCheck::Text, ChatCheck::Model] {
            index
                .verify_chat(&record, chat, &Cancellation::default())
                .unwrap();
        }
        stop_data.cancel();
        index
            .verify_chat(&record, ChatCheck::Skip, &Cancellation::default())
            .unwrap();
        let oversized = CasRecord {
            raw: record.raw + 1,
            ..record
        };
        for chat in [ChatCheck::Text, ChatCheck::Model] {
            assert_eq!(
                index.verify_chat(&oversized, chat, &Cancellation::default()),
                Err(invalid(ValidationReason::BudgetExceeded))
            );
        }
    }

    #[test]
    fn chat_frame_checks_reject_malformed_utf8_and_invalid_model_json() {
        let check = |bytes: &[u8], chat| {
            let compressed = zstd::stream::encode_all(bytes, 3).unwrap();
            let record = CasRecord {
                space: SpaceId::from_bytes([1; 16]),
                digest: ContentDigest::from_bytes(*blake3::hash(bytes).as_bytes()),
                offset: 0,
                compressed: compressed.len() as u64,
                raw: bytes.len() as u64,
            };
            verify_frame(
                io::Cursor::new(compressed),
                &record,
                chat,
                &Cancellation::default(),
            )
        };
        check(&[0xff], ChatCheck::Skip).unwrap();
        check(b"plain", ChatCheck::Text).unwrap();
        for (bytes, chat) in [
            (b"plain".as_slice(), ChatCheck::Model),
            (&[0xff], ChatCheck::Text),
            (&[0xff], ChatCheck::Model),
        ] {
            assert_eq!(
                check(bytes, chat),
                Err(invalid(ValidationReason::InvalidArchive))
            );
        }
    }

    #[test]
    fn cas_index_rejects_unreadable_sizes_before_decoding() {
        let budget = CallBudget {
            request: notarium_core::ids::RequestId::from_bytes([1; 16]),
            remaining: std::time::Duration::from_secs(10),
            cancellation: Default::default(),
        };
        for (raw, compressed) in [
            (MAX_BLOB_DECODE_BYTES + 1, 1),
            (1, MAX_LOCAL_COMPRESSED_READ_BYTES + 1),
        ] {
            let mut bytes = CAS_INDEX_MAGIC.to_vec();
            bytes.extend_from_slice(&1_u64.to_be_bytes());
            CasRecord {
                space: SpaceId::from_bytes([1; 16]),
                digest: ContentDigest::from_bytes([2; 32]),
                offset: 0,
                compressed,
                raw,
            }
            .write(&mut bytes)
            .unwrap();
            let source = ArchiveInput::new(io::Cursor::new(bytes)).unwrap().source;
            let data = ArchiveInput::new(io::Cursor::new([0_u8])).unwrap().source;
            let mut index =
                CasIndex::open(source, CAS_HEADER_BYTES + CAS_RECORD_BYTES, data).unwrap();
            assert_eq!(
                check_index_and_data(&mut index, &budget, &BackupOptions::default()),
                Err(invalid(ValidationReason::BudgetExceeded))
            );
        }
    }

    #[test]
    fn local_publication_id_must_be_a_generated_path_component() {
        check_local_publication_id("pub_0123456789abcdef0123456789abcdef").unwrap();
        for invalid in [
            "../blob",
            "pub_../0123456789abcdef0123456789abcdef",
            "pub_0123456789abcdef0123456789abcde/",
            "pub_0123456789abcdef0123456789abcdeF",
            "pub_01234567",
        ] {
            assert!(check_local_publication_id(invalid).is_err());
        }
    }

    #[test]
    fn sqlite_empty_space_requires_its_root() {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch(notarium_canonical::schema::SQLITE_BASELINE_DDL)
            .unwrap();
        db.execute(
            "INSERT INTO spaces VALUES(
                'test-space',zeroblob(16),'missing-root','test','test','shared',
                'owner','active',1,0,0,'{}',0,0
            )",
            [],
        )
        .unwrap();
        let pragma: String = db
            .query_row("PRAGMA integrity_check", [], |row| row.get(0))
            .unwrap();
        assert_eq!(pragma, "ok");
        assert_eq!(
            db.query_row("SELECT count(*) FROM pragma_foreign_key_check", [], |row| {
                row.get::<_, i64>(0)
            })
            .unwrap(),
            0,
        );
        assert!(verify_sqlite_references(&db, None, false, &Default::default()).is_err());
    }

    #[test]
    fn corrupt_cas_index_and_zstd_frames_return_validation_errors_while_source_io_is_preserved() {
        use std::io::Write;
        let budget = CallBudget {
            request: notarium_core::ids::RequestId::from_bytes([1; 16]),
            remaining: std::time::Duration::from_secs(10),
            cancellation: Default::default(),
        };

        // 1. Short cas/index (< 16 B) fails as InvalidArchive rather than I/O error.
        let short_source = ArchiveInput::new(io::Cursor::new(vec![0_u8; 7]))
            .unwrap()
            .source;
        let empty_data = ArchiveInput::new(io::Cursor::new(Vec::<u8>::new()))
            .unwrap()
            .source;
        assert_eq!(
            CasIndex::open(short_source, 7, empty_data).err(),
            Some(invalid(ValidationReason::InvalidArchive))
        );

        // 2. Out-of-bounds CasRecord in cas/index fails as InvalidArchive.
        let mut idx = CAS_INDEX_MAGIC.to_vec();
        idx.extend_from_slice(&1_u64.to_be_bytes());
        CasRecord {
            space: SpaceId::from_bytes([1; 16]),
            digest: ContentDigest::from_bytes([2; 32]),
            offset: 0,
            compressed: 32,
            raw: 32,
        }
        .write(&mut idx)
        .unwrap();
        let idx_source = ArchiveInput::new(io::Cursor::new(idx)).unwrap().source;
        let short_data = ArchiveInput::new(io::Cursor::new(vec![0_u8; 8]))
            .unwrap()
            .source;
        let mut oob =
            CasIndex::open(idx_source, CAS_HEADER_BYTES + CAS_RECORD_BYTES, short_data).unwrap();
        assert_eq!(
            check_index_and_data(&mut oob, &budget, &BackupOptions::default()),
            Err(invalid(ValidationReason::InvalidArchive))
        );

        // 3. Corrupt Zstd frame fails with InvalidDigest in both slice and streaming paths.
        let corrupt = b"not-a-valid-zstd-frame".to_vec();
        let bad_record = CasRecord {
            space: SpaceId::from_bytes([1; 16]),
            digest: ContentDigest::from_bytes([3; 32]),
            offset: 0,
            compressed: corrupt.len() as u64,
            raw: 16,
        };
        let mut dctx = zstd::stream::raw::Decoder::new().unwrap();
        let mut scratch = vec![0_u8; 4096];
        assert_eq!(
            verify_frame_slice(
                &mut dctx,
                &mut scratch,
                &corrupt,
                &bad_record,
                &budget.cancellation,
            ),
            Err(invalid(ValidationReason::InvalidDigest))
        );
        assert_eq!(
            verify_frame(
                io::Cursor::new(corrupt.clone()),
                &bad_record,
                ChatCheck::Skip,
                &budget.cancellation,
            ),
            Err(invalid(ValidationReason::InvalidDigest))
        );

        // 4. Genuine underlying Read I/O failure in verify_frame stays an I/O error.
        struct FailingSource;
        impl Read for FailingSource {
            fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
                Err(io::Error::new(io::ErrorKind::TimedOut, "source timeout"))
            }
        }
        impl Seek for FailingSource {
            fn seek(&mut self, _: SeekFrom) -> io::Result<u64> {
                Ok(0)
            }
        }
        assert!(matches!(
            verify_frame(
                FailingSource,
                &bad_record,
                ChatCheck::Skip,
                &budget.cancellation,
            ),
            Err(PortError::Internal(_))
        ));

        // 5. Bad manifest.json CRC-32 returns InvalidArchive; transient I/O during
        //    manifest read returns Internal I/O error rather than InvalidArchive.
        let mut zip_buf = io::Cursor::new(Vec::new());
        {
            let mut writer = zip::ZipWriter::new(&mut zip_buf);
            let opts = zip::write::SimpleFileOptions::default()
                .compression_method(CompressionMethod::Stored);
            for name in ZIP_NAMES {
                writer.start_file(name, opts).unwrap();
                writer.write_all(b"{}").unwrap();
            }
            writer.finish().unwrap();
        }
        let zip_bytes = zip_buf.into_inner();
        let mut bad_crc = zip_bytes.clone();
        // Flip a byte inside entry 0's payload ("{}" right after its local header).
        let payload_pos = bad_crc
            .windows(b"manifest.json{}".len())
            .position(|w| w == b"manifest.json{}")
            .unwrap()
            + b"manifest.json".len();
        bad_crc[payload_pos] ^= 0x01;
        let err = verify_archive(
            ArchiveInput::new(io::Cursor::new(bad_crc)).unwrap(),
            Path::new("/nonexistent"),
            &budget,
            BackupOptions::default(),
        )
        .err()
        .unwrap();
        assert_eq!(err, invalid(ValidationReason::InvalidArchive));

        // Fail reads of entry 0's local header only on the second visit (`zip.by_index(0)`),
        // after `open_zip` finishes its central-directory and local-header validation pass.
        struct FailAfterOpenZip {
            bytes: Vec<u8>,
            pos: u64,
            local0_reads: usize,
        }
        impl Seek for FailAfterOpenZip {
            fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
                let next = match pos {
                    SeekFrom::Start(p) => p,
                    SeekFrom::End(off) => (self.bytes.len() as i64 + off) as u64,
                    SeekFrom::Current(off) => (self.pos as i64 + off) as u64,
                };
                self.pos = next;
                Ok(next)
            }
        }
        impl Read for FailAfterOpenZip {
            fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
                if self.pos == 0 {
                    self.local0_reads += 1;
                    if self.local0_reads >= 2 {
                        return Err(io::Error::new(io::ErrorKind::ConnectionReset, "reset"));
                    }
                }
                let start = self.pos as usize;
                let n = (self.bytes.len().saturating_sub(start)).min(buf.len());
                buf[..n].copy_from_slice(&self.bytes[start..start + n]);
                self.pos += n as u64;
                Ok(n)
            }
        }
        let faulty = FailAfterOpenZip {
            bytes: zip_bytes,
            pos: 0,
            local0_reads: 0,
        };
        let io_err = verify_archive(
            ArchiveInput::new(faulty).unwrap(),
            Path::new("/nonexistent"),
            &budget,
            BackupOptions::default(),
        )
        .err()
        .unwrap();
        assert!(
            matches!(io_err, PortError::Internal(_)),
            "expected operational I/O error, got {io_err:?}"
        );
    }

    #[test]
    fn note_archived_parts_classifies_post_verification_zstd_corruption_as_invalid_digest() {
        let raw_len = notarium_canonical::blobs::S3_MAX_RAW_CHUNK_BYTES + 16;
        let raw = vec![b'A'; raw_len];
        let digest = ContentDigest::from_bytes(*blake3::hash(&raw).as_bytes());
        let mut valid_frame = zstd::bulk::compress(&raw, 1).unwrap();
        let space = SpaceId::from_bytes([7; 16]);
        let budget = CallBudget {
            request: notarium_core::ids::RequestId::from_bytes([1; 16]),
            cancellation: Cancellation::default(),
            remaining: std::time::Duration::from_secs(30),
        };

        // 1. Corrupt the Zstd frame bytes after Pass 1: must return InvalidDigest.
        let mut corrupt = valid_frame.clone();
        let mid = corrupt.len() / 2;
        corrupt[mid] ^= 0xff;
        let corrupt_record = CasRecord {
            space: space.clone(),
            digest,
            offset: 0,
            compressed: corrupt.len() as u64,
            raw: raw_len as u64,
        };
        let corrupt_range = ArchiveRange::with_length(
            Box::new(std::io::Cursor::new(corrupt)),
            corrupt_record.compressed,
        );
        let err = Relations::default()
            .verify(&budget.cancellation, |keys| {
                note_archived_parts(
                    keys,
                    &corrupt_range,
                    corrupt_record.clone(),
                    "pub_corrupt",
                    &budget,
                )
            })
            .err()
            .unwrap();
        assert_eq!(err, invalid(ValidationReason::InvalidDigest));

        // 2. Append trailing bytes after a valid single Zstd frame: must return InvalidDigest.
        valid_frame.extend_from_slice(&[0xde, 0xad, 0xbe, 0xef]);
        let trailing_record = CasRecord {
            space,
            digest,
            offset: 0,
            compressed: valid_frame.len() as u64,
            raw: raw_len as u64,
        };
        let trailing_range = ArchiveRange::with_length(
            Box::new(std::io::Cursor::new(valid_frame)),
            trailing_record.compressed,
        );
        let err = Relations::default()
            .verify(&budget.cancellation, |keys| {
                note_archived_parts(
                    keys,
                    &trailing_range,
                    trailing_record.clone(),
                    "pub_trailing",
                    &budget,
                )
            })
            .err()
            .unwrap();
        assert_eq!(err, invalid(ValidationReason::InvalidDigest));
    }
}
