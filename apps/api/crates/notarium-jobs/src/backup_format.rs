use std::{
    fs::{self, File},
    io::{self, Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
};

use cap_std::{ambient_authority, fs::Dir};
use notarium_canonical::codec;
use notarium_core::{
    DomainError,
    error::{PortError, ValidationReason},
    ids::{ContentDigest, InstallationId, SpaceId},
    ports::{BackupArtifactKind, Cancellation},
};
use serde::{Deserialize, Serialize};

use crate::{
    artifacts::{ScratchDirectory, child_dir},
    import::check_cancelled,
};

pub(crate) const MANIFEST: &str = "manifest.json";
pub(crate) const CONTROL: &str = "db/control";
pub(crate) const CANONICAL: &str = "db/canonical";
pub(crate) const CAS_INDEX: &str = "cas/index";
pub(crate) const CAS_DATA: &str = "cas/data";
pub(crate) const ZIP_NAMES: [&str; 5] = [MANIFEST, CONTROL, CANONICAL, CAS_INDEX, CAS_DATA];
// Includes 65,536 JSON histories (35-byte IDs, 16 incarnation bytes and
// 64-bit sequences), and the bounded keyring report.
// Restore journals use the same encoding for the rotated histories.
pub(crate) const MAX_BACKUP_METADATA_JSON_BYTES: usize = 32 * 1024 * 1024;
pub(crate) const MANIFEST_LIMIT: usize = 64 * 1024;
pub(crate) const CAS_INDEX_MAGIC: &[u8; 8] = b"NTBCAS1\0";
pub(crate) const CAS_HEADER_BYTES: u64 = 16;
const SPACE_BYTES: usize = 35;
pub(crate) const CAS_RECORD_BYTES: u64 = (SPACE_BYTES + 32 + 3 * 8) as u64;

pub(crate) fn raw_cas_limit(max_archive_bytes: u64) -> u64 {
    max_archive_bytes.saturating_mul(8)
}

/// Enforce per-blob size ceilings on a `CasRecord` before any allocation,
/// decompression, or disk copy (guards against post-verification `cas/index`
/// tampering on non-final records before `authenticated_payload` reaches EOF).
pub(crate) fn check_cas_record_bounds(record: &CasRecord) -> Result<(), PortError> {
    if record.compressed == 0 {
        return Err(invalid(ValidationReason::InvalidDigest));
    }
    if record.raw > notarium_canonical::blobs::MAX_BLOB_DECODE_BYTES
        || record.compressed > notarium_canonical::blobs::MAX_LOCAL_COMPRESSED_READ_BYTES
    {
        return Err(invalid(ValidationReason::BudgetExceeded));
    }
    Ok(())
}

pub(crate) fn cas_s3_part_suffix(
    space: &str,
    publication: &str,
    index: impl std::fmt::Display,
) -> String {
    format!("spaces/{space}/cas-v1/{publication}/{index}")
}

pub(crate) fn check_history_count(count: usize) -> Result<(), PortError> {
    if count > notarium_core::ports::MAX_BACKUP_SPACES {
        return Err(invalid(ValidationReason::BudgetExceeded));
    }
    Ok(())
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Manifest {
    pub version: u32,
    pub installation: InstallationId,
    pub backend: BackupArtifactKind,
    pub control: Payload,
    pub canonical: Payload,
    pub index: Payload,
    pub cas: Payload,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Payload {
    pub bytes: u64,
    pub digest: ContentDigest,
}

#[derive(Clone, Debug)]
pub(crate) struct CasRecord {
    pub space: SpaceId,
    pub digest: ContentDigest,
    pub offset: u64,
    pub compressed: u64,
    pub raw: u64,
}

impl CasRecord {
    pub(crate) fn write(&self, out: &mut impl Write) -> Result<(), PortError> {
        let mut record = [0; CAS_RECORD_BYTES as usize];
        let space = self.space.as_str().as_bytes();
        record[..space.len()].copy_from_slice(space);
        record[SPACE_BYTES..SPACE_BYTES + 32].copy_from_slice(self.digest.as_bytes());
        let base = SPACE_BYTES + 32;
        for (index, value) in [self.offset, self.compressed, self.raw]
            .into_iter()
            .enumerate()
        {
            record[base + index * 8..base + (index + 1) * 8].copy_from_slice(&value.to_be_bytes());
        }
        out.write_all(&record).map_err(io_error)
    }

    pub(crate) fn read(input: &mut impl Read) -> Result<Self, PortError> {
        let mut record = [0; CAS_RECORD_BYTES as usize];
        input
            .read_exact(&mut record)
            .map_err(authenticated_io_error)?;
        let space = std::str::from_utf8(&record[..SPACE_BYTES])
            .map_err(|_| invalid(ValidationReason::InvalidUtf8))?
            .trim_end_matches('\0');
        let base = SPACE_BYTES + 32;
        let value = |i: usize| {
            u64::from_be_bytes(record[base + i * 8..base + (i + 1) * 8].try_into().unwrap())
        };
        Ok(Self {
            space: SpaceId::parse(space)?,
            digest: ContentDigest::from_bytes(record[SPACE_BYTES..base].try_into().unwrap()),
            offset: value(0),
            compressed: value(1),
            raw: value(2),
        })
    }
}

pub(crate) struct WorkDirectory {
    scratch: ScratchDirectory,
    work_root: PathBuf,
    destination: PathBuf,
}

impl WorkDirectory {
    pub(crate) fn sibling(
        destination: &Path,
        installation: &InstallationId,
        cancellation: &Cancellation,
    ) -> Result<Self, PortError> {
        check_cancelled(cancellation)?;
        if destination.file_name().is_none() || fs::symlink_metadata(destination).is_ok() {
            return Err(invalid(ValidationReason::InvalidPathComponent));
        }
        let parent = destination
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        let name = format!(".notarium-backup-{installation}");
        let parent_dir = Dir::open_ambient_dir(parent, ambient_authority()).map_err(io_error)?;
        let work = child_dir(&parent_dir, &name, true)?;
        let work_root = parent.join(name);
        ScratchDirectory::reap(&work, cancellation, std::time::Duration::ZERO)?;
        Ok(Self {
            scratch: ScratchDirectory::create_in(&work, &work_root)?,
            work_root,
            destination: destination.to_owned(),
        })
    }

    pub(crate) fn work_root(&self) -> PathBuf {
        self.work_root.clone()
    }

    pub(crate) fn path(&self, name: &'static str) -> PathBuf {
        self.scratch.file(name)
    }

    pub(crate) fn publish(&self) -> Result<(), PortError> {
        let parent = self
            .destination
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        fs::hard_link(self.path("backup.zip"), &self.destination).map_err(io_error)?;
        crate::artifacts::sync_dir_path(parent).map_err(|err| {
            codec::unknown_commit_non_idempotent("backup_archive_publish", err.kind().to_string())
        })
    }
}

pub(crate) struct CountingHasher<W> {
    inner: W,
    bytes: u64,
    hasher: blake3::Hasher,
}

impl<W> CountingHasher<W> {
    pub(crate) fn new(inner: W) -> Self {
        Self {
            inner,
            bytes: 0,
            hasher: blake3::Hasher::new(),
        }
    }

    pub(crate) fn bytes(&self) -> u64 {
        self.bytes
    }

    pub(crate) fn finish(self) -> (W, Payload) {
        let payload = Payload {
            bytes: self.bytes,
            digest: ContentDigest::from_bytes(*self.hasher.finalize().as_bytes()),
        };
        (self.inner, payload)
    }
}

impl<W: Write> Write for CountingHasher<W> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let written = self.inner.write(buf)?;
        self.bytes += written as u64;
        self.hasher.update(&buf[..written]);
        Ok(written)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

pub(crate) fn copy_hash(
    input: &mut impl Read,
    output: &mut impl Write,
    limit: u64,
    cancellation: &Cancellation,
) -> Result<Payload, PortError> {
    let mut buffer = [0; 128 * 1024];
    let mut bytes = 0_u64;
    let mut hasher = blake3::Hasher::new();
    loop {
        check_cancelled(cancellation)?;
        let size = input.read(&mut buffer).map_err(io_error)?;
        if size == 0 {
            break;
        }
        bytes = bytes
            .checked_add(size as u64)
            .filter(|&len| len <= limit)
            .ok_or_else(|| invalid(ValidationReason::BudgetExceeded))?;
        hasher.update(&buffer[..size]);
        output
            .write_all(&buffer[..size])
            .map_err(crate::export::zip_io)?;
    }
    Ok(Payload {
        bytes,
        digest: ContentDigest::from_bytes(*hasher.finalize().as_bytes()),
    })
}

pub(crate) fn measure_file(
    file: &mut File,
    limit: u64,
    cancellation: &Cancellation,
) -> Result<Payload, PortError> {
    file.seek(SeekFrom::Start(0)).map_err(io_error)?;
    let identity = copy_hash(file, &mut io::sink(), limit, cancellation)?;
    file.seek(SeekFrom::Start(0)).map_err(io_error)?;
    Ok(identity)
}

/// Authenticate the exact bytes read by a sequential decoder, including its
/// trailer. Verify the digest before releasing the final range to the decoder.
pub(crate) fn authenticated_payload(input: impl Read, expected: Payload) -> impl Read {
    let mut bytes = 0_u64;
    let mut hasher = blake3::Hasher::new();
    let mut input = input;
    DigestReader(move |output: &mut [u8]| {
        if output.is_empty() {
            return Ok(0);
        }
        let count = input.read(output)?;
        bytes = bytes
            .checked_add(count as u64)
            .ok_or_else(payload_changed)?;
        if bytes > expected.bytes {
            return Err(payload_changed());
        }
        hasher.update(&output[..count]);
        if (count == 0 && bytes != expected.bytes)
            || (bytes == expected.bytes
                && hasher.finalize().as_bytes() != expected.digest.as_bytes())
        {
            return Err(payload_changed());
        }
        Ok(count)
    })
}

struct DigestReader<F>(F);

impl<F: FnMut(&mut [u8]) -> io::Result<usize>> Read for DigestReader<F> {
    fn read(&mut self, output: &mut [u8]) -> io::Result<usize> {
        (self.0)(output)
    }
}

fn payload_changed() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        "backup payload changed after verification",
    )
}

pub(crate) fn invalid(reason: ValidationReason) -> PortError {
    DomainError::validation(reason).into()
}

pub(crate) fn io_error(err: io::Error) -> PortError {
    codec::internal_not_committed("backup_archive_io", err.kind().to_string())
}

pub(crate) fn authenticated_io_error(err: io::Error) -> PortError {
    if err.kind() == io::ErrorKind::InvalidData {
        invalid(ValidationReason::InvalidDigest)
    } else {
        io_error(err)
    }
}

#[cfg(test)]
pub(crate) fn full_history_fixture() -> Vec<notarium_core::receipt::ChangeCursor> {
    use notarium_core::{
        ids::{HistoryIncarnation, SpaceSeq},
        model::HistoryScope,
        ports::MAX_BACKUP_SPACES,
        receipt::ChangeCursor,
    };
    (0..MAX_BACKUP_SPACES)
        .map(|index| ChangeCursor {
            scope: HistoryScope {
                space_id: SpaceId::from_bytes((index as u128).to_be_bytes()),
                incarnation: HistoryIncarnation::from_bytes([255; 16]),
            },
            after: SpaceSeq::new(i64::MAX as u64).unwrap(),
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn history_count_includes_the_format_limit() {
        assert!(check_history_count(65_536).is_ok());
        assert_eq!(
            check_history_count(65_537),
            Err(invalid(ValidationReason::BudgetExceeded))
        );
    }

    #[test]
    fn backup_reclaims_abandoned_packing_files() {
        const CHILD: &str = "NOTARIUM_TEST_ABANDON_BACKUP_PACK";
        let installation = InstallationId::from_bytes([9; 16]);
        let cancellation = Cancellation::default();
        if let Some(parent) = std::env::var_os(CHILD) {
            let work = WorkDirectory::sibling(
                &Path::new(&parent).join("yesterday.zip"),
                &installation,
                &cancellation,
            )
            .unwrap();
            fs::write(work.path("cas.data"), b"abandoned").unwrap();
            std::process::exit(0);
        }
        let parent =
            std::env::temp_dir().join(codec::new_prefixed_hex_id("notarium_pack_test_").unwrap());
        fs::create_dir(&parent).unwrap();
        let destination = parent.join("today.zip");
        let live = WorkDirectory::sibling(&destination, &installation, &cancellation).unwrap();
        let active = live.path("cas.data");
        fs::write(&active, b"active").unwrap();
        let work_root = active.parent().unwrap().parent().unwrap();
        let foreign = work_root.join("attempt_00000000000000000000000000000000");
        fs::create_dir(&foreign).unwrap();
        fs::write(foreign.join("cas.data"), b"unowned").unwrap();
        assert!(
            std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "backup_format::tests::backup_reclaims_abandoned_packing_files"
                ])
                .env(CHILD, &parent)
                .status()
                .unwrap()
                .success()
        );
        let abandoned = fs::read_dir(work_root)
            .unwrap()
            .map(|entry| entry.unwrap().path().join("cas.data"))
            .find(|file| fs::read(file).ok().as_deref() == Some(b"abandoned"))
            .unwrap();
        let next = WorkDirectory::sibling(&destination, &installation, &cancellation).unwrap();
        assert!(!abandoned.exists());
        assert_eq!(fs::read(&active).unwrap(), b"active");
        assert_eq!(fs::read(foreign.join("cas.data")).unwrap(), b"unowned");
        drop((live, next));
        fs::remove_dir_all(parent).unwrap();
    }
}
