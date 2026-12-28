//! Versioned bounded PostgreSQL backup stream.
use crate::{
    error::{invalid, unavailable},
    store::target::{TARGET_SCHEMA_VERSION, TargetPosition, TargetRecord, TargetTable},
};
use notarium_core::{
    error::{CommitEffect, PortError, ValidationReason},
    ids::ContentDigest,
    ports::{BackupWitness, MAX_BACKUP_KEYS},
};
use serde::{Deserialize, Serialize};
use std::io::{ErrorKind, Read, Write};
const MAGIC: &[u8; 16] = b"NOTARIUMCTRL\0\0\0\x01";
// Target rows are at most 8 MiB; the framing envelope has a fixed small overhead.
const MAX_FRAME: usize = 8 * 1024 * 1024 + 128;
// Omitted `Option` fields shrink wire JSON relative to `serde_json::to_writer`
// (worst-case < 200 B across all tables), so trigger exact `encoded_size()`
// checks well below `EXPORT_PAGE_BYTES` while keeping normal rows zero-cost.
const ROW_SIZE_CHECK_THRESHOLD: usize = crate::store::EXPORT_PAGE_BYTES - 4096;
fn invalid_stream() -> PortError {
    invalid(ValidationReason::InvalidState)
}
fn spool_read_error(error: std::io::Error, eof_is_truncation: bool) -> PortError {
    match error.kind() {
        ErrorKind::UnexpectedEof if eof_is_truncation => invalid_stream(),
        ErrorKind::InvalidData => invalid(ValidationReason::InvalidDigest),
        _ => unavailable("control spool read", CommitEffect::NotCommitted),
    }
}
fn spool_write_error(_: std::io::Error) -> PortError {
    unavailable("control spool write", CommitEffect::NotCommitted)
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "frame", rename_all = "snake_case", deny_unknown_fields)]
enum Frame {
    Header {
        schema: u32,
        witness: BackupWitness,
    },
    Table {
        table: TargetTable,
    },
    Row {
        record: Box<TargetRecord>,
    },
    EndTable {
        count: u64,
    },
    End {
        counts: Vec<u64>,
        digest: ContentDigest,
    },
}

/// The transport never borrows a full table or database into memory. Each frame
/// and each record has an explicit byte ceiling before allocation or decoding.
pub struct SpoolReader<R> {
    reader: R,
    digest: blake3::Hasher,
    witness: BackupWitness,
    table: usize,
    in_table: bool,
    counts: Vec<u64>,
    last: Option<TargetPosition>,
    finished: bool,
    failed: bool,
}
impl<R: Read> SpoolReader<R> {
    pub fn open(mut reader: R) -> Result<Self, PortError> {
        let mut magic = [0; 16];
        reader
            .read_exact(&mut magic)
            .map_err(|err| spool_read_error(err, true))?;
        if &magic != MAGIC {
            return Err(invalid_stream());
        }
        let mut digest = blake3::Hasher::new();
        digest.update(&magic);
        let (Frame::Header { schema, witness }, _) = read_frame(&mut reader, &mut digest, true)?
        else {
            return Err(invalid_stream());
        };
        if schema != TARGET_SCHEMA_VERSION
            || witness.schema_version != schema
            || !witness.histories.is_empty()
            || witness.canaries.is_empty()
            || witness.canaries.len() > MAX_BACKUP_KEYS
        {
            return Err(invalid_stream());
        }
        Ok(Self {
            reader,
            digest,
            witness,
            table: 0,
            in_table: false,
            counts: vec![0; TargetTable::ALL.len()],
            last: None,
            finished: false,
            failed: false,
        })
    }
    pub fn witness(&self) -> &BackupWitness {
        &self.witness
    }
    pub fn next_record(&mut self) -> Result<Option<TargetRecord>, PortError> {
        if self.failed {
            return Err(invalid_stream());
        }
        if self.finished {
            return Ok(None);
        }
        let result = self.next_inner();
        if result.is_err() {
            self.failed = true;
        }
        result
    }

    fn next_inner(&mut self) -> Result<Option<TargetRecord>, PortError> {
        loop {
            // The last frame's digest describes every preceding byte. Its own
            // bytes are covered by the artifact receipt's complete-file digest.
            let before = ContentDigest::from_bytes(*self.digest.finalize().as_bytes());
            let (frame, frame_len) = read_frame(&mut self.reader, &mut self.digest, true)?;
            match frame {
                Frame::Table { table }
                    if !self.in_table && TargetTable::ALL.get(self.table) == Some(&table) =>
                {
                    self.in_table = true;
                    self.last = None;
                }
                Frame::Row { record }
                    if self.in_table
                        && TargetTable::ALL.get(self.table) == Some(&record.table()) =>
                {
                    record.validate()?;
                    // Reject rows whose serialized `TargetRecord` exceeds
                    // `EXPORT_PAGE_BYTES` during spool verification (parity with
                    // `TargetImport::append` and Cloud restore) without extra
                    // serialization cost on normal rows.
                    if frame_len > ROW_SIZE_CHECK_THRESHOLD {
                        record.encoded_size()?;
                    }
                    let key = record.position();
                    if self.last.as_ref().is_some_and(|last| last >= &key) {
                        return Err(invalid_stream());
                    }
                    self.last = Some(key);
                    self.counts[self.table] = self.counts[self.table]
                        .checked_add(1)
                        .ok_or_else(invalid_stream)?;
                    return Ok(Some(*record));
                }
                Frame::EndTable { count } if self.in_table && self.counts[self.table] == count => {
                    self.in_table = false;
                    self.table += 1;
                    self.last = None;
                }
                Frame::End { counts, digest }
                    if !self.in_table
                        && self.table == TargetTable::ALL.len()
                        && counts == self.counts
                        && digest == before =>
                {
                    let mut trailing = [0];
                    if self
                        .reader
                        .read(&mut trailing)
                        .map_err(|err| spool_read_error(err, false))?
                        != 0
                    {
                        return Err(invalid_stream());
                    }
                    self.finished = true;
                    return Ok(None);
                }
                _ => return Err(invalid_stream()),
            }
        }
    }
}
fn read_frame(
    reader: &mut impl Read,
    digest: &mut blake3::Hasher,
    hash: bool,
) -> Result<(Frame, usize), PortError> {
    let mut length = [0; 4];
    reader
        .read_exact(&mut length)
        .map_err(|err| spool_read_error(err, true))?;
    let len = u32::from_be_bytes(length) as usize;
    if len == 0 || len > MAX_FRAME {
        return Err(invalid(ValidationReason::InvalidLimit));
    }
    let mut bytes = vec![0; len];
    reader
        .read_exact(&mut bytes)
        .map_err(|err| spool_read_error(err, true))?;
    let source = std::str::from_utf8(&bytes).map_err(|_| invalid_stream())?;
    // Frame and row DTOs are closed; nested persisted JSON is revalidated by
    // TargetRecord::validate instead of normalizing or discarding fields.
    let frame: Frame = serde_json::from_str(source).map_err(|_| invalid_stream())?;
    if hash {
        digest.update(&length);
        digest.update(&bytes);
    }
    Ok((frame, len))
}

pub(crate) struct SpoolWriter<W> {
    writer: W,
    digest: blake3::Hasher,
    bytes: u64,
    counts: Vec<u64>,
    table: usize,
    in_table: bool,
    last: Option<TargetPosition>,
}
impl<W: Write> SpoolWriter<W> {
    pub(crate) fn new(mut writer: W, witness: BackupWitness) -> Result<Self, PortError> {
        writer.write_all(MAGIC).map_err(spool_write_error)?;
        let mut digest = blake3::Hasher::new();
        digest.update(MAGIC);
        let mut value = Self {
            writer,
            digest,
            bytes: MAGIC.len() as u64,
            counts: vec![0; TargetTable::ALL.len()],
            table: 0,
            in_table: false,
            last: None,
        };
        value.frame(Frame::Header {
            schema: TARGET_SCHEMA_VERSION,
            witness,
        })?;
        Ok(value)
    }
    fn frame(&mut self, frame: Frame) -> Result<(), PortError> {
        let bytes = serde_json::to_vec(&frame).map_err(|_| invalid_stream())?;
        if bytes.len() > MAX_FRAME {
            return Err(invalid(ValidationReason::InvalidLimit));
        }
        let length = (bytes.len() as u32).to_be_bytes();
        self.writer
            .write_all(&length)
            .and_then(|()| self.writer.write_all(&bytes))
            .map_err(spool_write_error)?;
        self.digest.update(&length);
        self.digest.update(&bytes);
        self.bytes = self
            .bytes
            .checked_add(4 + bytes.len() as u64)
            .ok_or_else(invalid_stream)?;
        Ok(())
    }
    pub(crate) fn begin_table(&mut self, table: TargetTable) -> Result<(), PortError> {
        if self.in_table || TargetTable::ALL.get(self.table) != Some(&table) {
            return Err(invalid_stream());
        }
        self.frame(Frame::Table { table })?;
        self.in_table = true;
        self.last = None;
        Ok(())
    }
    pub(crate) fn row(&mut self, record: TargetRecord) -> Result<(), PortError> {
        if !self.in_table || TargetTable::ALL.get(self.table) != Some(&record.table()) {
            return Err(invalid_stream());
        }
        record.validate()?;
        let key = record.position();
        if self.last.as_ref().is_some_and(|last| last >= &key) {
            return Err(invalid_stream());
        }
        self.last = Some(key);
        self.counts[self.table] = self.counts[self.table]
            .checked_add(1)
            .ok_or_else(invalid_stream)?;
        self.frame(Frame::Row {
            record: Box::new(record),
        })
    }
    pub(crate) fn end_table(&mut self) -> Result<(), PortError> {
        if !self.in_table {
            return Err(invalid_stream());
        }
        self.frame(Frame::EndTable {
            count: self.counts[self.table],
        })?;
        self.table += 1;
        self.in_table = false;
        self.last = None;
        Ok(())
    }
    pub(crate) fn written_bytes(&self) -> u64 {
        self.bytes
    }
    pub(crate) fn finish(mut self) -> Result<(W, u64), PortError> {
        if self.in_table || self.table != TargetTable::ALL.len() {
            return Err(invalid_stream());
        }
        let digest = ContentDigest::from_bytes(*self.digest.finalize().as_bytes());
        self.frame(Frame::End {
            counts: self.counts.clone(),
            digest,
        })?;
        self.writer.flush().map_err(spool_write_error)?;
        Ok((self.writer, self.bytes))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::target::UsersRow;
    use notarium_core::{ids::*, ports::KeyCanary};
    use serde_json::{Value, json};

    fn fixture() -> Vec<u8> {
        let witness = BackupWitness {
            installation: InstallationId::from_bytes([1; 16]),
            schema_version: 1,
            histories: vec![],
            canaries: vec![KeyCanary {
                key: KeyId::parse("ck_000000000000000000000000").unwrap(),
                generation: 1,
                active: true,
                readable: true,
                digest: ContentDigest::from_bytes([1; 32]),
            }],
        };
        let mut stream = SpoolWriter::new(Vec::new(), witness).unwrap();
        for &table in TargetTable::ALL {
            stream.begin_table(table).unwrap();
            if table == TargetTable::Users {
                stream
                    .row(TargetRecord::from(UsersRow {
                        user_id: PrincipalId::from_bytes([1; 16]).to_string(),
                        username: "backup".into(),
                        email: None,
                        display_name: "Round trip".into(),
                        password_hash: None,
                        is_admin: 0,
                        disabled_at: None,
                        personal_space_id: None,
                        revision: 0,
                        metadata_revision: 0,
                        auth_version: 0,
                        created_at: 0,
                    }))
                    .unwrap();
            }
            stream.end_table().unwrap();
        }
        stream.finish().unwrap().0
    }
    fn decode_frames(bytes: &[u8]) -> Vec<Value> {
        let mut at = MAGIC.len();
        let mut frames = vec![];
        while at < bytes.len() {
            let length = u32::from_be_bytes(bytes[at..at + 4].try_into().unwrap()) as usize;
            frames.push(serde_json::from_slice(&bytes[at + 4..at + 4 + length]).unwrap());
            at += 4 + length;
        }
        frames
    }
    fn encode_frames(mut frames: Vec<Value>) -> Vec<u8> {
        let mut bytes = MAGIC.to_vec();
        for frame in &mut frames {
            if frame["frame"] == "end" {
                frame["digest"] = serde_json::to_value(ContentDigest::from_bytes(
                    *blake3::hash(&bytes).as_bytes(),
                ))
                .unwrap();
            }
            let value = serde_json::to_vec(frame).unwrap();
            bytes.extend_from_slice(&(value.len() as u32).to_be_bytes());
            bytes.extend_from_slice(&value);
        }
        bytes
    }
    fn rejected(bytes: &[u8]) {
        let Ok(mut stream) = SpoolReader::open(bytes) else {
            return;
        };
        loop {
            match stream.next_record() {
                Ok(Some(_)) => (),
                Ok(None) => panic!("invalid stream accepted"),
                Err(_) => {
                    assert!(
                        stream.next_record().is_err(),
                        "failed reader must stay poisoned"
                    );
                    break;
                }
            }
        }
    }
    #[test]
    fn framed_spool_rejects_corruption_and_semantic_reordering() {
        let bytes = fixture();
        let mut reader = SpoolReader::open(bytes.as_slice()).unwrap();
        assert_eq!(reader.witness().schema_version, 1);
        assert!(matches!(
            reader.next_record().unwrap(),
            Some(TargetRecord::Users { .. })
        ));
        assert!(reader.next_record().unwrap().is_none());
        let frames = decode_frames(&bytes);
        // Every frame boundary and final byte must be present.
        let mut boundary = MAGIC.len();
        for frame in &frames {
            rejected(&bytes[..boundary]);
            boundary += 4 + serde_json::to_vec(frame).unwrap().len();
        }
        rejected(&bytes[..bytes.len() - 1]);
        let mut trailing = bytes.clone();
        trailing.push(0);
        rejected(&trailing);
        let mut bad_magic = bytes.clone();
        bad_magic[0] ^= 1;
        rejected(&bad_magic);
        let mut over = MAGIC.to_vec();
        over.extend_from_slice(&((MAX_FRAME + 1) as u32).to_be_bytes());
        rejected(&over);
        let row = frames
            .iter()
            .position(|frame| frame["frame"] == "row")
            .unwrap();
        for case in 0..9 {
            let mut malformed = frames.clone();
            match case {
                0 => malformed[0]["schema"] = json!(2),
                1 => malformed[0]["witness"]["unknown"] = json!(true),
                2 => malformed[0]["witness"]["canaries"] = json!([]),
                3 => malformed.swap(1, 3),
                4 => malformed[row]["record"]["unknown"] = json!(true),
                5 => malformed[row]["record"]["row"]["user_id"] = json!("invalid"),
                6 => malformed.insert(row, malformed[row].clone()),
                7 => malformed[row + 1]["count"] = json!(2),
                8 => {
                    malformed.last_mut().unwrap()["counts"][0] = json!(7);
                }
                _ => unreachable!(),
            }
            // Recompute checksums so semantic checks, rather than incidental digest
            // mismatches, must reject unknown fields, wrong counts and repeated keys.
            rejected(&encode_frames(malformed));
        }
        let mut digest = bytes.clone();
        let last = digest.len() - 4;
        digest[last] ^= 1;
        rejected(&digest);
    }

    #[test]
    fn spool_reader_rejects_row_exceeding_export_page_bytes_within_max_frame() {
        use crate::store::target::ProviderCallLogRow;
        use notarium_core::DomainError;

        let mut row = ProviderCallLogRow {
            call_id: RequestId::from_bytes([1; 16]).to_string(),
            owner_id: PrincipalId::from_bytes([1; 16]).to_string(),
            principal: PrincipalId::from_bytes([1; 16]).to_string(),
            run_id: None,
            scope_id: SpaceId::from_bytes([1; 16]).to_string(),
            intent_key: CommandKey::from_bytes([1; 16]).to_string(),
            request_hash: vec![1; 32],
            resource_id: ProviderResourceId::from_bytes([2; 16]).to_string(),
            credential_id: None,
            // `\x01` expands 6x under JSON serialization (`\u0001`), keeping each
            // column <= 1 MiB while pushing serialized record size just above 8 MiB.
            policy_epochs: "\x01".repeat(1_048_576),
            participating_spaces: "[]".into(),
            model_id: None,
            reserved_tokens: 0,
            bucket_keys: String::new(),
            delivery_state: "settled".into(),
            outcome: None,
            usage_source: "provider".into(),
            input_tokens: None,
            output_tokens: None,
            diagnostic: Some("\x01".repeat(349_400)),
            dispatch_owner: None,
            created_at: 1,
            settled_at: Some(2),
        };
        let base_len = serde_json::to_vec(&TargetRecord::from(row.clone()))
            .unwrap()
            .len();
        let target_len = crate::store::EXPORT_PAGE_BYTES + 16;
        assert!(base_len < target_len);
        row.bucket_keys = "a".repeat(target_len - base_len);
        let record = TargetRecord::from(row);
        record
            .validate()
            .expect("columns are within per-column caps");
        let record_len = serde_json::to_vec(&record).unwrap().len();
        assert_eq!(record_len, target_len);
        let frame_bytes = serde_json::to_vec(&Frame::Row {
            record: Box::new(record.clone()),
        })
        .unwrap();
        assert!(
            frame_bytes.len() <= MAX_FRAME,
            "frame ({}) must fit inside MAX_FRAME ({MAX_FRAME})",
            frame_bytes.len()
        );

        let build_stream = |row_frame: Value| {
            let mut frames = decode_frames(&fixture());
            let tbl_idx = frames
                .iter()
                .position(|f| f["frame"] == "table" && f["table"] == "provider_call_log")
                .unwrap();
            frames.insert(tbl_idx + 1, row_frame);
            frames[tbl_idx + 2]["count"] = json!(1);
            let table_pos = TargetTable::ALL
                .iter()
                .position(|t| *t == TargetTable::ProviderCallLog)
                .unwrap();
            frames.last_mut().unwrap()["counts"][table_pos] = json!(1);
            encode_frames(frames)
        };

        let full_frame = serde_json::to_value(Frame::Row {
            record: Box::new(record),
        })
        .unwrap();
        // Also strip all `null` Option fields from the wire frame so its length
        // drops well below `EXPORT_PAGE_BYTES - 64` while `encoded_size()` stays
        // above `EXPORT_PAGE_BYTES`.
        let mut sparse_frame = full_frame.clone();
        sparse_frame["record"]["row"]
            .as_object_mut()
            .unwrap()
            .retain(|_, value| !value.is_null());
        let sparse_len = serde_json::to_vec(&sparse_frame).unwrap().len();
        assert!(
            sparse_len < crate::store::EXPORT_PAGE_BYTES - 64,
            "sparse wire frame ({sparse_len}) must exercise the omitted-Option path"
        );

        // Stripping `null` Option fields from the wire frame is rejected outright
        // by strict `TargetRecord` deserialization (`InvalidState`), while a
        // complete frame exceeding `EXPORT_PAGE_BYTES` fails with `InvalidLimit`.
        for (row_frame, expected_reason) in [
            (full_frame, ValidationReason::InvalidLimit),
            (sparse_frame, ValidationReason::InvalidState),
        ] {
            let bytes = build_stream(row_frame);
            let mut reader = SpoolReader::open(bytes.as_slice()).unwrap();
            assert!(reader.next_record().unwrap().is_some());
            let err = reader.next_record().unwrap_err();
            assert!(
                matches!(
                    &err,
                    PortError::Domain(DomainError::ValidationFailed { diagnostic })
                        if diagnostic.reason == expected_reason
                ),
                "expected {expected_reason:?}, got {err:?}"
            );
        }
    }

    #[test]
    fn spool_reader_and_writer_preserve_operational_io_and_digest_errors() {
        use notarium_core::DomainError;

        struct FaultReader {
            data: Vec<u8>,
            pos: usize,
            fail_at: usize,
            kind: ErrorKind,
        }
        impl Read for FaultReader {
            fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
                if self.pos >= self.fail_at {
                    return Err(std::io::Error::new(self.kind, "injected"));
                }
                let max = (self.fail_at - self.pos).min(buf.len());
                let avail = (self.data.len() - self.pos).min(max);
                buf[..avail].copy_from_slice(&self.data[self.pos..self.pos + avail]);
                self.pos += avail;
                Ok(avail)
            }
        }
        struct FaultWriter(ErrorKind);
        impl Write for FaultWriter {
            fn write(&mut self, _: &[u8]) -> std::io::Result<usize> {
                Err(std::io::Error::new(self.0, "injected"))
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Err(std::io::Error::new(self.0, "injected"))
            }
        }

        let valid = fixture();
        // Operational I/O error at open, mid-frame, and trailing EOF check.
        let open_err = SpoolReader::open(FaultReader {
            data: valid.clone(),
            pos: 0,
            fail_at: 0,
            kind: ErrorKind::TimedOut,
        })
        .err()
        .unwrap();
        assert!(matches!(
            open_err,
            PortError::Unavailable(ref f) if f.effect() == CommitEffect::NotCommitted
        ));

        let mut mid = SpoolReader::open(FaultReader {
            data: valid.clone(),
            pos: 0,
            fail_at: valid.len() - 8,
            kind: ErrorKind::ConnectionReset,
        })
        .unwrap();
        let mid_err = loop {
            match mid.next_record() {
                Ok(Some(_)) => {}
                Ok(None) => panic!("expected operational I/O error"),
                Err(err) => break err,
            }
        };
        assert!(matches!(
            mid_err,
            PortError::Unavailable(ref f) if f.effect() == CommitEffect::NotCommitted
        ));

        let mut trailing = SpoolReader::open(FaultReader {
            data: valid.clone(),
            pos: 0,
            fail_at: valid.len(),
            kind: ErrorKind::TimedOut,
        })
        .unwrap();
        let trail_err = loop {
            match trailing.next_record() {
                Ok(Some(_)) => {}
                Ok(None) => panic!("expected trailing I/O error"),
                Err(err) => break err,
            }
        };
        assert!(matches!(
            trail_err,
            PortError::Unavailable(ref f) if f.effect() == CommitEffect::NotCommitted
        ));

        // Tampered payload (`InvalidData` from authenticated_payload) maps to InvalidDigest.
        let mut tampered = SpoolReader::open(FaultReader {
            data: valid.clone(),
            pos: 0,
            fail_at: valid.len(),
            kind: ErrorKind::InvalidData,
        })
        .unwrap();
        let tamper_err = loop {
            match tampered.next_record() {
                Ok(Some(_)) => {}
                Ok(None) => panic!("expected digest error"),
                Err(err) => break err,
            }
        };
        assert!(matches!(
            tamper_err,
            PortError::Domain(DomainError::ValidationFailed { ref diagnostic })
                if diagnostic.reason == ValidationReason::InvalidDigest
        ));

        // Writer I/O failure maps to Unavailable(NotCommitted), never InvalidState.
        let witness = SpoolReader::open(valid.as_slice())
            .unwrap()
            .witness()
            .clone();
        let write_err = SpoolWriter::new(FaultWriter(ErrorKind::WriteZero), witness)
            .err()
            .unwrap();
        assert!(matches!(
            write_err,
            PortError::Unavailable(ref f) if f.effect() == CommitEffect::NotCommitted
        ));
    }
}
