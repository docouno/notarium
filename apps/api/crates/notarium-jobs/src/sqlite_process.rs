//! A verifier process receives read-only archive windows over bounded pipes.
//! Its SQLite heap limit applies only to that process.

use std::{
    ffi::OsString,
    io::{self, BufRead, BufReader, Read, Seek, SeekFrom, Write},
    path::PathBuf,
    process::{Child, Command, Stdio},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use notarium_canonical::codec;
use notarium_core::{
    DomainError,
    error::{PortError, ValidationReason},
    ports::Cancellation,
};
use serde::{Deserialize, Serialize, de::DeserializeOwned};

use crate::{
    backup_format::{MAX_BACKUP_METADATA_JSON_BYTES, Manifest, invalid, io_error},
    fsck::{ArchiveRange, CasIndex, SeekRead, SqliteFacts, inspect_sqlite},
    import::check_cancelled,
    range_source::RangeSource,
    sqlite_range::{cap_verifier_heap, sqlite_heap_peak},
};

pub const SQLITE_VERIFIER_ARGUMENT: &str = "--internal-verify-sqlite-archive";
const HELLO: &[u8] = b"NOTARIUM_SQLITE_VERIFY_3\n";
const MAX_READ: usize = 128 * 1024;
const DEFAULT_HEAP_BYTES: u64 = 80 * 1024 * 1024;

/// Configure the isolated native verifier launcher for an embedding
/// executable. The default starts the current Notarium executable.
#[derive(Clone, Debug)]
pub struct SqliteVerifier {
    program: Option<(PathBuf, Vec<OsString>)>,
    pub heap_bytes: u64,
}

impl Default for SqliteVerifier {
    fn default() -> Self {
        Self {
            program: None,
            heap_bytes: DEFAULT_HEAP_BYTES,
        }
    }
}

impl SqliteVerifier {
    pub const MIN_HEAP_BYTES: u64 = 64 * 1024;
    pub const MAX_HEAP_BYTES: u64 = 512 * 1024 * 1024;

    pub fn with_command(mut self, program: PathBuf, arguments: Vec<OsString>) -> Self {
        self.program = Some((program, arguments));
        self
    }

    pub(crate) fn validate(&self) -> Result<(), PortError> {
        validate_heap(self.heap_bytes)
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Request {
    manifest: Manifest,
    with_index: bool,
    heap_bytes: u64,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
enum Report {
    Verified { facts: SqliteFacts, peak: u64 },
    Rejected(ValidationReason),
}

pub(crate) fn verify_sqlite(
    verifier: &SqliteVerifier,
    manifest: &Manifest,
    control: ArchiveRange,
    canonical: ArchiveRange,
    index: Option<&CasIndex>,
    cancellation: &Cancellation,
) -> Result<(SqliteFacts, u64), PortError> {
    check_cancelled(cancellation)?;
    validate_heap(verifier.heap_bytes)?;
    let mut command = if let Some((program, arguments)) = &verifier.program {
        let mut command = Command::new(program);
        command.args(arguments);
        command
    } else {
        let mut command = Command::new(std::env::current_exe().map_err(io_error)?);
        command.arg(SQLITE_VERIFIER_ARGUMENT);
        command
    };
    let mut child = command
        .env("NOTARIUM_SQLITE_VERIFIER_CHILD", "1")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(io_error)?;
    let mut input = child.stdin.take().expect("piped verifier input");
    let mut output = BufReader::new(child.stdout.take().expect("piped verifier output"));
    let process = Mutex::new(child);
    let done = AtomicBool::new(false);
    std::thread::scope(|threads| {
        let watchdog = threads.spawn(|| {
            while !done.load(Ordering::Acquire) {
                if cancellation.is_cancelled() {
                    kill(&process);
                    let _ = process.lock().expect("verifier process lock").wait();
                    break;
                }
                std::thread::park_timeout(Duration::from_millis(10));
            }
        });
        let (records, data) = index.map(CasIndex::sources).unzip();
        let exchange = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            pump(
                &mut input,
                &mut output,
                [Some(control), Some(canonical), records, data],
                &Request {
                    manifest: manifest.clone(),
                    with_index: index.is_some(),
                    heap_bytes: verifier.heap_bytes,
                },
            )
        }))
        .unwrap_or_else(|_| {
            Err(codec::internal_not_committed(
                "sqlite_verifier_pump_panic",
                "verifier source panicked",
            ))
        });
        if exchange.is_err() {
            kill(&process);
        }
        drop(input);
        let status = loop {
            let status = process.lock().expect("verifier process lock").try_wait();
            match status {
                Ok(None) => std::thread::sleep(Duration::from_millis(2)),
                Ok(Some(status)) => break Ok(status),
                Err(err) => break Err(err),
            }
        };
        done.store(true, Ordering::Release);
        watchdog.thread().unpark();
        check_cancelled(cancellation)?;
        let report = exchange?;
        if !status.map_err(io_error)?.success() {
            return Err(codec::internal_not_committed(
                "sqlite_verifier_exit",
                "verifier did not exit successfully",
            ));
        }
        match report {
            Report::Verified { facts, peak } if peak <= verifier.heap_bytes => Ok((facts, peak)),
            Report::Verified { .. } => Err(invalid(ValidationReason::BudgetExceeded)),
            Report::Rejected(reason) => Err(invalid(reason)),
        }
    })
}

fn kill(process: &Mutex<Child>) {
    let _ = process.lock().expect("verifier process lock").kill();
}

fn pump(
    input: &mut impl Write,
    output: &mut impl BufRead,
    mut sources: [Option<ArchiveRange>; 4],
    request: &Request,
) -> Result<Report, PortError> {
    // An embedded test harness may print its own program identification.
    let mut hello = Vec::new();
    let mut remaining = 4096;
    loop {
        hello.clear();
        let read = output
            .take(remaining)
            .read_until(b'\n', &mut hello)
            .map_err(io_error)?;
        remaining -= read as u64;
        if read == 0 || remaining == 0 {
            return Err(invalid(ValidationReason::UnsupportedContainer));
        }
        if hello.ends_with(HELLO) {
            break;
        }
        // A worker with a different protocol is already waiting for input.
        const PREFIX: &[u8] = b"NOTARIUM_SQLITE_VERIFY_";
        if hello.windows(PREFIX.len()).any(|part| part == PREFIX) {
            return Err(invalid(ValidationReason::UnsupportedContainer));
        }
    }
    write_message(input, request)?;
    let mut buffer = vec![0; MAX_READ];
    loop {
        let mut code = [0];
        output.read_exact(&mut code).map_err(io_error)?;
        match code[0] {
            0 => return read_message(output),
            index @ 1..=4 => {
                let mut header = [0; 12];
                output.read_exact(&mut header).map_err(io_error)?;
                let offset = u64::from_be_bytes(header[..8].try_into().unwrap());
                let amount = u32::from_be_bytes(header[8..].try_into().unwrap()) as usize;
                let data = buffer
                    .get_mut(..amount)
                    .ok_or_else(|| invalid(ValidationReason::BudgetExceeded))?;
                let source = sources[usize::from(index) - 1]
                    .as_mut()
                    .ok_or_else(|| invalid(ValidationReason::InvalidArchive))?;
                source
                    .seek(SeekFrom::Start(offset))
                    .and_then(|_| source.read_exact(data))
                    .map_err(io_error)?;
                input
                    .write_all(data)
                    .and_then(|()| input.flush())
                    .map_err(io_error)?;
            }
            _ => return Err(invalid(ValidationReason::InvalidArchive)),
        }
    }
}

/// Entry point for a freshly started verifier process. The embedding program
/// dispatches this argument before it opens any live SQLite connections.
pub fn run_sqlite_verifier() -> Result<(), PortError> {
    let mut stdout = io::stdout();
    stdout
        .write_all(HELLO)
        .and_then(|()| stdout.flush())
        .map_err(io_error)?;
    let stdin = io::stdin();
    let request: Request = read_message(&mut stdin.lock())?;
    validate_heap(request.heap_bytes)?;
    cap_verifier_heap(request.heap_bytes)?;
    let channel = Arc::new(Mutex::new((stdin, stdout)));
    let range = |id, len| {
        let channel: Box<dyn SeekRead> = Box::new(ChildWindow::new(id, len, channel.clone()));
        RangeSource::new(channel).map_err(io_error)
    };
    let manifest = request.manifest;
    let result = (|| {
        let control = range(1, manifest.control.bytes)?;
        let canonical = range(2, manifest.canonical.bytes)?;
        let mut index = request
            .with_index
            .then(|| {
                CasIndex::open(
                    range(3, manifest.index.bytes)?,
                    manifest.index.bytes,
                    range(4, manifest.cas.bytes)?,
                )
            })
            .transpose()?;
        inspect_sqlite(
            control,
            canonical,
            &manifest,
            &Cancellation::default(),
            index.as_mut(),
        )
    })();
    let reply = match result {
        Ok(facts) => Report::Verified {
            facts,
            peak: sqlite_heap_peak()?,
        },
        Err(PortError::Domain(DomainError::ValidationFailed { diagnostic })) => {
            Report::Rejected(diagnostic.reason)
        }
        Err(err) => return Err(err),
    };
    let mut channel = channel.lock().expect("verifier pipe");
    channel.1.write_all(&[0]).map_err(io_error)?;
    write_message(&mut channel.1, &reply)
}

struct ChildWindow {
    id: u8,
    len: u64,
    position: u64,
    buf: Vec<u8>,
    buf_start: u64,
    buf_len: usize,
    channel: Arc<Mutex<(io::Stdin, io::Stdout)>>,
}

impl ChildWindow {
    fn new(id: u8, len: u64, channel: Arc<Mutex<(io::Stdin, io::Stdout)>>) -> Self {
        Self {
            id,
            len,
            position: 0,
            buf: Vec::new(),
            buf_start: 0,
            buf_len: 0,
            channel,
        }
    }

    fn read_size(remaining: u64) -> usize {
        remaining.min(MAX_READ as u64) as usize
    }

    fn fetch_exact(
        channel: &Mutex<(io::Stdin, io::Stdout)>,
        id: u8,
        offset: u64,
        dest: &mut [u8],
    ) -> io::Result<()> {
        let mut channel = channel
            .lock()
            .map_err(|_| io::Error::other("verifier pipe closed"))?;
        let mut header = [0; 13];
        header[0] = id;
        header[1..9].copy_from_slice(&offset.to_be_bytes());
        header[9..].copy_from_slice(&(dest.len() as u32).to_be_bytes());
        channel.1.write_all(&header)?;
        channel.1.flush()?;
        channel.0.read_exact(dest)
    }
}

impl Read for ChildWindow {
    fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
        let remaining = self.len.saturating_sub(self.position);
        if remaining == 0 || bytes.is_empty() {
            return Ok(0);
        }
        // Serve sequential and small reads from the 128 KiB prefetch buffer to
        // avoid a pipe RPC per 91-byte CAS index entry or 4 KiB SQLite page.
        let buf_end = self.buf_start.saturating_add(self.buf_len as u64);
        if self.position >= self.buf_start && self.position < buf_end {
            let offset = (self.position - self.buf_start) as usize;
            let copy = bytes.len().min(self.buf_len - offset);
            bytes[..copy].copy_from_slice(&self.buf[offset..offset + copy]);
            self.position += copy as u64;
            return Ok(copy);
        }
        let fetch = Self::read_size(remaining);
        let amount = bytes.len().min(fetch);
        if amount == MAX_READ {
            Self::fetch_exact(&self.channel, self.id, self.position, &mut bytes[..amount])?;
            self.position += amount as u64;
            return Ok(amount);
        }
        self.buf_len = 0;
        if self.buf.len() < fetch {
            self.buf.resize(fetch, 0);
        }
        Self::fetch_exact(
            &self.channel,
            self.id,
            self.position,
            &mut self.buf[..fetch],
        )?;
        self.buf_start = self.position;
        self.buf_len = fetch;
        bytes[..amount].copy_from_slice(&self.buf[..amount]);
        self.position += amount as u64;
        Ok(amount)
    }
}

impl Seek for ChildWindow {
    fn seek(&mut self, position: SeekFrom) -> io::Result<u64> {
        self.position = match position {
            SeekFrom::Start(pos) => Some(pos),
            SeekFrom::Current(delta) => self.position.checked_add_signed(delta),
            SeekFrom::End(delta) => self.len.checked_add_signed(delta),
        }
        .filter(|pos| *pos <= self.len)
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "archive verifier range exceeded",
            )
        })?;
        Ok(self.position)
    }
}

fn read_message<R: DeserializeOwned>(source: &mut impl Read) -> Result<R, PortError> {
    let mut header = [0; 4];
    source.read_exact(&mut header).map_err(io_error)?;
    let len = u32::from_be_bytes(header) as usize;
    if !(1..=MAX_BACKUP_METADATA_JSON_BYTES).contains(&len) {
        return Err(invalid(ValidationReason::BudgetExceeded));
    }
    let mut body = vec![0; len];
    source.read_exact(&mut body).map_err(io_error)?;
    serde_json::from_slice(&body).map_err(|_| invalid(ValidationReason::InvalidArchive))
}

fn write_message(output: &mut impl Write, value: &impl Serialize) -> Result<(), PortError> {
    let body = serde_json::to_vec(value).map_err(|_| invalid(ValidationReason::InvalidState))?;
    if body.len() > MAX_BACKUP_METADATA_JSON_BYTES {
        return Err(invalid(ValidationReason::BudgetExceeded));
    }
    output
        .write_all(&(body.len() as u32).to_be_bytes())
        .and_then(|()| output.write_all(&body))
        .and_then(|()| output.flush())
        .map_err(io_error)
}

fn validate_heap(bytes: u64) -> Result<(), PortError> {
    if (SqliteVerifier::MIN_HEAP_BYTES..=SqliteVerifier::MAX_HEAP_BYTES).contains(&bytes) {
        Ok(())
    } else {
        Err(invalid(ValidationReason::InvalidLimit))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use notarium_control::keyring::BackupKeyRow;
    use notarium_core::{
        ids::KeyId,
        ports::{MAX_BACKUP_KEYS, MAX_BACKUP_SPACES},
    };

    #[test]
    fn read_window_is_bounded_before_narrowing_to_pointer_width() {
        for remaining in [1_u64 << 32, (1_u64 << 32) + 1, 10_u64 << 30] {
            assert_eq!(ChildWindow::read_size(remaining), MAX_READ);
        }
        assert_eq!(ChildWindow::read_size(7), 7);
    }

    #[test]
    fn full_history_and_key_report_round_trips() {
        let histories = crate::backup_format::full_history_fixture();
        let vector: serde_json::Value = serde_json::from_str(include_str!(
            "../../notarium-control/tests/fixtures/keyring/vectors.json"
        ))
        .unwrap();
        let keys = (0..MAX_BACKUP_KEYS)
            .map(|index| {
                let mut id = [255; 12];
                id[..8].copy_from_slice(&(index as u64).to_be_bytes());
                let key_id = KeyId::from_derived(id).as_str().to_owned();
                let key = BackupKeyRow {
                    canary: vector["canaryEnvelope"]
                        .as_str()
                        .unwrap()
                        .replace(vector["keyId"].as_str().unwrap(), &key_id),
                    key_id,
                    key_hash: vector["keyHash"].as_str().unwrap().to_owned(),
                    generation: i64::MAX - (MAX_BACKUP_KEYS - 1 - index) as i64,
                    state: if index == MAX_BACKUP_KEYS - 1 {
                        "active"
                    } else {
                        "readable"
                    }
                    .into(),
                };
                assert!(
                    key.key_id.len() + key.key_hash.len() + key.canary.len() + key.state.len()
                        <= 256
                );
                key
            })
            .collect();
        let report = Report::Verified {
            facts: SqliteFacts {
                keys,
                cuts: crate::fsck::SpaceCuts {
                    epochs: vec![i64::MAX; histories.len()],
                    histories,
                },
                revisions: u64::MAX,
            },
            peak: DEFAULT_HEAP_BYTES,
        };
        let mut frame = Vec::new();
        write_message(&mut frame, &report).unwrap();
        assert!(frame.len() <= MAX_BACKUP_METADATA_JSON_BYTES + 4);
        let Report::Verified { facts, .. } = read_message(&mut &frame[..]).unwrap() else {
            panic!("verified report")
        };
        assert_eq!(facts.cuts.histories.len(), MAX_BACKUP_SPACES);
        assert_eq!(facts.cuts.epochs, vec![i64::MAX; MAX_BACKUP_SPACES]);
        assert_eq!(facts.revisions, u64::MAX);
        assert_eq!(facts.keys.len(), MAX_BACKUP_KEYS);
    }

    #[cfg(unix)]
    #[test]
    fn verify_sqlite_recovers_promptly_when_archive_input_panics() {
        use std::sync::mpsc;

        use notarium_core::{
            ids::{ContentDigest, InstallationId},
            ports::BackupArtifactKind,
        };

        use crate::backup_format::Payload;

        struct PanickingRead(Arc<AtomicBool>);
        impl Read for PanickingRead {
            fn read(&mut self, _buf: &mut [u8]) -> io::Result<usize> {
                self.0.store(true, Ordering::Release);
                panic!("simulated user ArchiveInput panic");
            }
        }
        impl Seek for PanickingRead {
            fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
                match pos {
                    SeekFrom::Start(offset) => Ok(offset),
                    SeekFrom::End(_) => Ok(4096),
                    SeekFrom::Current(_) => Ok(0),
                }
            }
        }

        let verifier = SqliteVerifier::default().with_command(
            PathBuf::from("/bin/sh"),
            vec![
                OsString::from("-c"),
                OsString::from(
                    "printf 'NOTARIUM_SQLITE_VERIFY_3\\n'; \
                     printf '\\001\\000\\000\\000\\000\\000\\000\\000\\000\\000\\000\\000\\004'; \
                     exec sleep 60",
                ),
            ],
        );
        let empty = Payload {
            bytes: 0,
            digest: ContentDigest::from_bytes([0; 32]),
        };
        let manifest = Manifest {
            version: 1,
            installation: InstallationId::from_bytes([1; 16]),
            backend: BackupArtifactKind::SqliteSnapshotV1,
            control: empty,
            canonical: empty,
            index: empty,
            cas: empty,
        };
        let reached = Arc::new(AtomicBool::new(false));
        let control: ArchiveRange =
            RangeSource::with_length(Box::new(PanickingRead(reached.clone())), 4096);
        let canonical: ArchiveRange =
            RangeSource::with_length(Box::new(PanickingRead(reached.clone())), 4096);
        let cancel = Cancellation::default();
        let worker_cancel = cancel.clone();
        let (done_tx, done_rx) = mpsc::channel();
        let handle = std::thread::spawn(move || {
            let res = verify_sqlite(
                &verifier,
                &manifest,
                control,
                canonical,
                None,
                &worker_cancel,
            );
            let _ = done_tx.send(res);
        });
        let err = match done_rx.recv_timeout(Duration::from_secs(5)) {
            Ok(result) => result
                .err()
                .expect("panicking ArchiveInput must map to Internal error"),
            Err(_) => {
                cancel.cancel();
                let _ = handle.join();
                panic!("verify_sqlite hung past 5s instead of killing child and stopping watchdog");
            }
        };
        handle.join().unwrap();
        assert!(
            reached.load(Ordering::Acquire),
            "test must exercise the actual PanickingRead panic inside pump"
        );
        let expected_err =
            codec::internal_not_committed("sqlite_verifier_pump_panic", "verifier source panicked");
        assert_eq!(
            err, expected_err,
            "expected exact sqlite_verifier_pump_panic Internal error, got {err:?}"
        );
    }
}
