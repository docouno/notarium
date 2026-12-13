#[cfg(all(test, target_os = "linux"))]
mod file_tests;
mod materialize;
pub use materialize::{import_postgres_spool, read_archive_source};
mod ownership;
mod phase;
mod restore;
#[cfg(test)]
mod retention_tests;
use ownership::{ArtifactLease, HoldOwnership, HoldWriteBudget};
pub use phase::{BackupPreparation, PairedBackupCut, PairedPause};

use std::{
    fs::{self, File, OpenOptions},
    io::{BufReader, BufWriter, Read, Write},
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    time::{Duration, Instant},
};

use notarium_core::{
    DomainError,
    error::{CommitEffect, PortError, ValidationReason},
    ids::{
        ArtifactId, BackupId, ContentDigest, HistoryIncarnation, InstallationId, LeaseEpoch,
        SpaceId,
    },
    model::HistoryScope,
    ports::{
        BackupArtifactKind, BackupBudget, BackupHold, BackupParticipantPort, BackupProgress,
        BackupSnapshot, BackupSpool, BackupWitness, CallBudget, Cancellation, MAX_BACKUP_SPACES,
        MaintenanceContext, PausedBackup, PortFuture, PreparedBackup, ServicePurpose,
        TemporaryBackupSpool,
    },
    ports::{BackupRetentionBudget, BackupRetentionProgress},
    receipt::ChangeCursor,
};
use serde::{Deserialize, Serialize};
use sqlx::{Connection, PgConnection, Row};

use crate::{
    CanonicalStore, RoomFenceTable,
    codec::{
        cancelled_not_committed, deadline_not_committed, decode_msgpack_bounded,
        encode_msgpack_bounded, i64_to_space_seq, internal_not_committed, now_unix_ms,
        unavailable_retryable,
    },
    config::SqlBackendConfig,
    domain::purge::has_incomplete_pending_purges_tx,
    runtime::{
        CanonicalInner, SqlDriverState, load_space_record_for_update_opt, require_command_end_tx,
    },
    schema::manifest::{
        CANONICAL_SCHEMA_VERSION, CANONICAL_TABLES, LogicalColKind, TableSpec, manifest_checksum,
    },
    sql_exec::BackendConn,
    wal::BackupWalPinGuard,
    writer::WriterSafePointGuard,
};

pub const POSTGRES_SPOOL_V1_MAGIC: &[u8] = b"NOTARIUM_PG_SPOOL_V1\n";
pub const PG_SLICE_MAX_BYTES: usize = 64 * 1024;
// PostgreSQL must store each restored checkpoint as a single bytea.
// Leave room for the varlena header below the one-GiB allocation limit.
const MAX_PG_SNAPSHOT_BYTES: u64 = (1 << 30) - 8;
// Named MessagePack includes the scope field names, 35-byte Space ID,
// sixteen two-byte incarnation values and a 64-bit sequence per history.
const PG_WITNESS_BYTES: usize = 256 + MAX_BACKUP_SPACES * 128;

fn encode_pg_witness(witness: &BackupWitness) -> Result<Vec<u8>, PortError> {
    check_pg_witness(witness)?;
    encode_msgpack_bounded::<PG_WITNESS_BYTES>(witness, "pg_spool_witness")?
        .ok_or_else(|| DomainError::validation(ValidationReason::BudgetExceeded).into())
}

fn check_pg_witness(witness: &BackupWitness) -> Result<(), PortError> {
    if witness.histories.len() > MAX_BACKUP_SPACES {
        return Err(DomainError::validation(ValidationReason::BudgetExceeded).into());
    }
    if !witness.canaries.is_empty() {
        return Err(DomainError::validation(ValidationReason::InvalidState).into());
    }
    Ok(())
}

const PG_SPOOL_PAGE_ROWS: usize = 16;
const PG_SPOOL_INLINE_BYTES: usize = 4096;
pub const SQLITE_BACKUP_PAGES_PER_STEP: i32 = 16;
const SQLITE_CACHE_KIB: i32 = 512;
const STREAM_IO_BUF_BYTES: usize = 64 * 1024;

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BackupArtifactEncoding {
    SqliteSnapshotV1,
    PostgresSpoolV1,
}

impl BackupArtifactEncoding {
    pub fn as_db_str(self) -> &'static str {
        match self {
            Self::SqliteSnapshotV1 => "sqlite_snapshot_v1",
            Self::PostgresSpoolV1 => "postgres_spool_v1",
        }
    }

    pub fn from_db_str(raw: &str) -> Result<Self, PortError> {
        match raw {
            "sqlite_snapshot_v1" => Ok(Self::SqliteSnapshotV1),
            "postgres_spool_v1" => Ok(Self::PostgresSpoolV1),
            other => Err(internal_not_committed(
                "corrupt_backup_encoding",
                format!("unknown backup artifact encoding '{other}'"),
            )),
        }
    }

    pub fn extension(self) -> &'static str {
        match self {
            Self::SqliteSnapshotV1 => "sqlite",
            Self::PostgresSpoolV1 => "pgspool",
        }
    }
}

#[derive(Clone, Debug)]
pub struct BackupArtifactRecord {
    pub artifact_id: ArtifactId,
    pub backup_id: BackupId,
    pub installation_id: InstallationId,
    pub encoding: BackupArtifactEncoding,
    pub schema_version: u32,
    pub artifact_path: PathBuf,
    pub byte_size: u64,
    pub digest: ContentDigest,
    pub witness: BackupWitness,
    pub state: String,
    pub created_at_ms: i64,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct BackupExporterMemoryStats {
    pub encoding: BackupArtifactEncoding,
    pub max_chunk_buffer_bytes: usize,
    pub max_working_buffer_bytes: usize,
    pub total_bytes_written: u64,
    pub step_or_slice_count: u64,
}

#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub enum PostgresSpoolValue {
    Null,
    Int(i64),
    Text(String),
    Bytes(Vec<u8>),
    /// Nonempty Yrs checkpoints are streamed and verified against the row's
    /// digest. The materializing decoder returns the original bytes.
    StreamedSnapshot(ContentDigest),
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DecodedPostgresSpoolTable {
    pub name: String,
    pub columns: Vec<String>,
    pub rows: Vec<Vec<PostgresSpoolValue>>,
}

#[derive(Clone, Debug)]
pub struct DecodedPostgresSpoolV1 {
    pub schema_version: u32,
    pub manifest_checksum: ContentDigest,
    pub witness: BackupWitness,
    pub tables: Vec<DecodedPostgresSpoolTable>,
}

fn encode_witness_json(w: &BackupWitness) -> Result<String, PortError> {
    serde_json::to_string(w)
        .map_err(|err| internal_not_committed("encode_backup_witness_json", err.to_string()))
}

fn encode_hold_witness(
    installation: &InstallationId,
    cursor: &ChangeCursor,
) -> Result<String, PortError> {
    encode_witness_json(&BackupWitness {
        installation: installation.clone(),
        schema_version: CANONICAL_SCHEMA_VERSION,
        histories: vec![cursor.clone()],
        canaries: Vec::new(),
    })
}

fn decode_witness_json(raw: &str) -> Result<BackupWitness, PortError> {
    serde_json::from_str(raw)
        .map_err(|err| internal_not_committed("decode_backup_witness_json", err.to_string()))
}

pub(crate) fn register_cleanup_task(inner: &CanonicalInner, handle: tokio::task::JoinHandle<()>) {
    let mut guard = inner.backup_cleanups.lock().expect("backup cleanups mutex");
    if inner
        .backup_cleanups_closed
        .load(std::sync::atomic::Ordering::SeqCst)
    {
        handle.abort();
        return;
    }
    track_cleanup_task(&mut guard, handle);
}

fn track_cleanup_task(
    tasks: &mut Vec<tokio::task::JoinHandle<()>>,
    handle: tokio::task::JoinHandle<()>,
) {
    // Amortize pruning even if most registered tasks stay blocked in I/O.
    if tasks.len() == tasks.capacity() {
        tasks.retain(|task| !task.is_finished());
        tasks.reserve((tasks.len() / 2).max(16));
    }
    tasks.push(handle);
}

pub(crate) fn spawn_cleanup_task_if_open<F>(inner: &CanonicalInner, future: F) -> bool
where
    F: std::future::Future<Output = ()> + Send + 'static,
{
    let mut guard = inner.backup_cleanups.lock().expect("backup cleanups mutex");
    if inner
        .backup_cleanups_closed
        .load(std::sync::atomic::Ordering::SeqCst)
        || inner.backup_shutdown.is_cancelled()
    {
        return false;
    }
    track_cleanup_task(&mut guard, inner.backup_executor.spawn(future));
    true
}

/// Like `spawn_cleanup_task_if_open`, but permits registering cleanup for already-committed
/// work (such as undelivered chat leases or backup holds) until `drain_shutdown` closes
/// the cleanup admission queue.
pub(crate) fn spawn_cleanup_task_unless_closed<F>(inner: &CanonicalInner, future: F) -> bool
where
    F: std::future::Future<Output = ()> + Send + 'static,
{
    let mut guard = inner.backup_cleanups.lock().expect("backup cleanups mutex");
    if inner
        .backup_cleanups_closed
        .load(std::sync::atomic::Ordering::SeqCst)
    {
        return false;
    }
    track_cleanup_task(&mut guard, inner.backup_executor.spawn(future));
    true
}

fn resolve_spool_dir(inner: &CanonicalInner) -> Result<PathBuf, PortError> {
    if let Some(custom) = inner
        .backup_spool_override
        .lock()
        .expect("backup spool override mutex")
        .clone()
    {
        ensure_private_dir(&custom)?;
        return Ok(custom);
    }

    let dir = match &inner.config.sql {
        SqlBackendConfig::Sqlite { data_root, .. } => data_root.staging().join("backups"),
        SqlBackendConfig::Postgres { .. } => std::env::temp_dir().join(format!(
            "notarium-backup-spool-{}",
            inner.config.installation_id.as_str()
        )),
    };
    ensure_private_dir(&dir)?;
    Ok(dir)
}

fn ensure_private_dir(path: &Path) -> Result<(), PortError> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
        let mut builder = fs::DirBuilder::new();
        builder.recursive(true).mode(0o700);
        builder
            .create(path)
            .map_err(|err| internal_not_committed("create_backup_spool_dir", err.to_string()))?;
        let metadata = fs::symlink_metadata(path)
            .map_err(|err| internal_not_committed("stat_backup_spool_dir", err.to_string()))?;
        if !metadata.is_dir() || metadata.permissions().mode() & 0o077 != 0 {
            return Err(internal_not_committed(
                "private_backup_spool_required",
                "backup spool directory must be private",
            ));
        }
    }
    #[cfg(not(unix))]
    {
        fs::create_dir_all(path)
            .map_err(|err| internal_not_committed("create_backup_spool_dir", err.to_string()))?;
    }
    Ok(())
}

fn create_private_tmp_file(path: &Path) -> Result<File, PortError> {
    let mut opts = OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    opts.open(path)
        .map_err(|err| internal_not_committed("create_backup_tmp_file", err.to_string()))
}

fn fsync_parent_dir(path: &Path) -> Result<(), PortError> {
    if let Some(parent) = path.parent() {
        let dir_file = File::open(parent)
            .map_err(|err| internal_not_committed("open_backup_parent_dir", err.to_string()))?;
        dir_file
            .sync_all()
            .map_err(|err| internal_not_committed("fsync_backup_parent_dir", err.to_string()))?;
    }
    Ok(())
}

fn remove_tmp_artifacts(tmp: &Path) -> Result<(), PortError> {
    for suffix in ["", "-journal", "-wal", "-shm"] {
        let mut path = tmp.as_os_str().to_owned();
        path.push(suffix);
        ownership::remove_if_present(Path::new(&path))?;
    }
    Ok(())
}

fn remove_tmp_artifacts_best_effort(tmp: &Path) {
    let _ = remove_tmp_artifacts(tmp);
}

fn mint_artifact_id() -> Result<ArtifactId, PortError> {
    let mut raw = [0u8; 16];
    getrandom::fill(&mut raw)
        .map_err(|err| internal_not_committed("csprng_artifact_id", err.to_string()))?;
    Ok(ArtifactId::from_bytes(raw))
}

fn tighten_budget(a: BackupBudget, b: BackupBudget) -> Result<BackupBudget, PortError> {
    let retention = match (a.retention, b.retention) {
        (
            BackupRetentionBudget::SqliteWal {
                max_pinned_bytes: a,
            },
            BackupRetentionBudget::SqliteWal {
                max_pinned_bytes: b,
            },
        ) => BackupRetentionBudget::SqliteWal {
            max_pinned_bytes: a.min(b),
        },
        (
            BackupRetentionBudget::PostgresSnapshot { max_age: a },
            BackupRetentionBudget::PostgresSnapshot { max_age: b },
        ) => BackupRetentionBudget::PostgresSnapshot { max_age: a.min(b) },
        _ => return Err(DomainError::validation(ValidationReason::ScopeMismatch).into()),
    };
    let budget = BackupBudget {
        deadline: a.deadline.min(b.deadline),
        retention,
        max_spool_bytes: a.max_spool_bytes.min(b.max_spool_bytes),
    };
    validate_backup_budget(budget)?;
    Ok(budget)
}

async fn wait_for_phase<T>(
    remaining: Duration,
    cancellation: &Cancellation,
    shutdown: &Cancellation,
    operation: impl std::future::Future<Output = Result<T, PortError>>,
) -> Result<T, PortError> {
    if shutdown.is_cancelled() {
        return Err(cancelled_not_committed(
            "backup_shutdown",
            "backup shutting down",
        ));
    }
    if cancellation.is_cancelled() {
        return Err(cancelled_not_committed(
            "backup_cancelled",
            "backup cancelled",
        ));
    }
    if remaining.is_zero() {
        return Err(DomainError::validation(ValidationReason::BudgetExceeded).into());
    }
    tokio::select! {
        biased;
        () = shutdown.cancelled() => Err(cancelled_not_committed("backup_shutdown", "backup shutting down")),
        () = cancellation.cancelled() => Err(cancelled_not_committed("backup_cancelled", "backup cancelled")),
        result = tokio::time::timeout(remaining, operation) => result.map_err(|_| DomainError::validation(ValidationReason::BudgetExceeded))?,
    }
}

fn validate_backup_budget(budget: BackupBudget) -> Result<(), PortError> {
    if budget.deadline.is_zero()
        || budget.max_spool_bytes == 0
        || matches!(budget.retention, BackupRetentionBudget::PostgresSnapshot { max_age } if max_age.is_zero())
    {
        return Err(DomainError::validation(ValidationReason::BudgetExceeded).into());
    }
    Ok(())
}

pub(crate) async fn recover_backup_state(store: &CanonicalStore) -> Result<(), PortError> {
    ownership::recover_holds(store).await?;
    let dir = resolve_spool_dir(&store.inner)?;
    ownership::recover_directory(store, &dir).await
}

impl CanonicalStore {
    pub fn default_backup_budget(&self) -> BackupBudget {
        self.inner.config.default_backup_budget
    }

    pub fn set_backup_spool_dir(&self, dir: PathBuf) {
        *self
            .inner
            .backup_spool_override
            .lock()
            .expect("backup spool override mutex") = Some(dir);
    }

    pub fn last_backup_memory_stats(&self) -> Option<BackupExporterMemoryStats> {
        *self
            .inner
            .last_backup_memory_stats
            .lock()
            .expect("backup memory stats mutex")
    }

    #[cfg(feature = "test-support")]
    pub fn set_backup_step_delay_for_test(&self, delay: Duration) {
        let us = u64::try_from(delay.as_micros()).unwrap_or(u64::MAX);
        self.inner.backup_step_delay_us.store(us, Ordering::SeqCst);
    }

    pub async fn get_backup_artifact(
        &self,
        artifact_id: &ArtifactId,
    ) -> Result<BackupArtifactRecord, PortError> {
        let aid = artifact_id.clone();
        let mut record = self.with_read_tx(|tx| {
            Box::pin(async move {
                type RawBackupArtifactRow = (
                    String,
                    String,
                    String,
                    i64,
                    String,
                    i64,
                    Vec<u8>,
                    String,
                    String,
                    i64,
                );
                let row_opt: Option<RawBackupArtifactRow> = match tx {
                    BackendConn::Sqlite(conn) => {
                        let r = sqlx::query(
                            "SELECT backup_id, installation_id, encoding, schema_version,
                                    artifact_rel_path, byte_size, content_blake3, witness_json,
                                    state, created_at_ms
                             FROM backup_artifacts
                             WHERE artifact_id = ?",
                        )
                        .bind(aid.as_str())
                        .fetch_optional(&mut **conn)
                        .await
                        .map_err(|err| {
                            internal_not_committed("sqlite_get_backup_artifact", err.to_string())
                        })?;
                        r.map(|row| {
                            (
                                row.get("backup_id"),
                                row.get("installation_id"),
                                row.get("encoding"),
                                row.get("schema_version"),
                                row.get("artifact_rel_path"),
                                row.get("byte_size"),
                                row.get("content_blake3"),
                                row.get("witness_json"),
                                row.get("state"),
                                row.get("created_at_ms"),
                            )
                        })
                    }
                    BackendConn::Postgres(conn) => {
                        let r = sqlx::query(
                            "SELECT backup_id, installation_id, encoding, schema_version::BIGINT AS schema_version,
                                    artifact_rel_path, byte_size, content_blake3, witness_json,
                                    state, created_at_ms
                             FROM backup_artifacts
                             WHERE artifact_id = $1",
                        )
                        .bind(aid.as_str())
                        .fetch_optional(&mut **conn)
                        .await
                        .map_err(|err| {
                            crate::runtime::pg_read_error("pg_get_backup_artifact", err)
                        })?;
                        r.map(|row| {
                            (
                                row.get("backup_id"),
                                row.get("installation_id"),
                                row.get("encoding"),
                                row.get("schema_version"),
                                row.get("artifact_rel_path"),
                                row.get("byte_size"),
                                row.get("content_blake3"),
                                row.get("witness_json"),
                                row.get("state"),
                                row.get("created_at_ms"),
                            )
                        })
                    }
                };

                let Some((
                    backup_raw,
                    inst_raw,
                    enc_raw,
                    schema_ver_i64,
                    rel_path,
                    byte_size_i64,
                    digest_bytes,
                    witness_json,
                    state,
                    created_at_ms,
                )) = row_opt
                else {
                    return Err(DomainError::ResourceNotFound.into());
                };

                let backup_id = BackupId::parse(&backup_raw).map_err(|_| {
                    internal_not_committed("corrupt_backup_id", "invalid BackupId in registry")
                })?;
                let installation_id = InstallationId::parse(&inst_raw).map_err(|_| {
                    internal_not_committed(
                        "corrupt_backup_installation",
                        "invalid InstallationId in registry",
                    )
                })?;
                let encoding = BackupArtifactEncoding::from_db_str(&enc_raw)?;
                let schema_version = u32::try_from(schema_ver_i64).map_err(|_| {
                    internal_not_committed("corrupt_backup_schema_ver", "negative schema_version")
                })?;
                let byte_size = u64::try_from(byte_size_i64).map_err(|_| {
                    internal_not_committed("corrupt_backup_byte_size", "negative byte_size")
                })?;
                let digest_arr: [u8; 32] = digest_bytes.try_into().map_err(|_| {
                    internal_not_committed("corrupt_backup_digest", "content_blake3 != 32B")
                })?;
                let witness = decode_witness_json(&witness_json)?;

                Ok(BackupArtifactRecord {
                    artifact_id: aid,
                    backup_id,
                    installation_id,
                    encoding,
                    schema_version,
                    artifact_path: PathBuf::from(rel_path),
                    byte_size,
                    digest: ContentDigest::from_bytes(digest_arr),
                    witness,
                    state,
                    created_at_ms,
                })
            })
        })
        .await?;
        let key = record
            .artifact_path
            .to_str()
            .ok_or_else(|| DomainError::validation(ValidationReason::InvalidState))?
            .to_owned();
        let store = self.clone();
        let id = artifact_id.clone();
        let encoding = record.encoding;
        let size = record.byte_size;
        let digest = record.digest;
        record.artifact_path = tokio::task::spawn_blocking(move || {
            ownership::locate(&store, &id, encoding, &key, size, digest)
        })
        .await
        .map_err(|err| internal_not_committed("locate_backup_artifact", err.to_string()))??;
        Ok(record)
    }
}

// ============================================================================
// SQLite dedicated owner-thread worker (`!Send` `rusqlite::Connection` + `Backup`)
// ============================================================================

struct SqliteSpoolSuccess {
    bytes: u64,
    digest: ContentDigest,
    stats: BackupExporterMemoryStats,
}

enum SqliteWorkerCmd {
    OpenCut {
        wal_pin: BackupWalPinGuard,
        shutdown: Cancellation,
        remaining: Duration,
        expected_installation: InstallationId,
        reply: tokio::sync::oneshot::Sender<Result<BackupWitness, PortError>>,
    },
    Spool {
        budget: BackupBudget,
        expected_witness: Arc<BackupWitness>,
        final_path: PathBuf,
        step_delay_us: u64,
        reply: tokio::sync::oneshot::Sender<Result<SqliteSpoolSuccess, PortError>>,
    },
    Abort {
        reply: Option<tokio::sync::oneshot::Sender<()>>,
    },
}

struct SqliteBackupWorkerHandle {
    cmd_tx: Option<mpsc::SyncSender<SqliteWorkerCmd>>,
    cancel_flag: Arc<AtomicBool>,
    interrupt_handle: Arc<rusqlite::InterruptHandle>,
    join_handle: Option<std::thread::JoinHandle<()>>,
}

struct AbortBackupWatcher(tokio::task::AbortHandle);
impl Drop for AbortBackupWatcher {
    fn drop(&mut self) {
        self.0.abort();
    }
}

impl Drop for SqliteBackupWorkerHandle {
    fn drop(&mut self) {
        self.cancel_flag.store(true, Ordering::Release);
        self.interrupt_handle.interrupt();
        self.cmd_tx.take();
    }
}

impl SqliteBackupWorkerHandle {
    fn spawn(
        src_path: PathBuf,
        tmp_path: PathBuf,
        backup_shutdown: Cancellation,
        finished: tokio::sync::oneshot::Sender<()>,
    ) -> Result<Self, PortError> {
        // Pre-create private `0600` destination file before opening SQLite on it.
        let pre_file = create_private_tmp_file(&tmp_path)?;
        drop(pre_file);

        let (init_tx, init_rx) =
            mpsc::sync_channel::<Result<rusqlite::InterruptHandle, PortError>>(1);
        let (cmd_tx, cmd_rx) = mpsc::sync_channel::<SqliteWorkerCmd>(2);
        let cancel_flag = Arc::new(AtomicBool::new(false));
        let cancel_cl = Arc::clone(&cancel_flag);

        let join_handle = std::thread::Builder::new()
            .name("notarium-sqlite-backup".to_owned())
            .spawn(move || {
                let _finished = finished;
                sqlite_backup_worker_loop(
                    src_path,
                    tmp_path,
                    cancel_cl,
                    backup_shutdown,
                    init_tx,
                    cmd_rx,
                );
            })
            .map_err(|err| internal_not_committed("spawn_sqlite_backup_thread", err.to_string()))?;

        match init_rx.recv() {
            Ok(Ok(interrupt_handle)) => Ok(Self {
                cmd_tx: Some(cmd_tx),
                cancel_flag,
                interrupt_handle: Arc::new(interrupt_handle),
                join_handle: Some(join_handle),
            }),
            Ok(Err(err)) => {
                let _ = join_handle.join();
                Err(err)
            }
            Err(err) => {
                let _ = join_handle.join();
                Err(internal_not_committed(
                    "sqlite_backup_worker_init_eof",
                    err.to_string(),
                ))
            }
        }
    }

    async fn abort_and_join(&mut self) {
        self.cancel_flag.store(true, Ordering::SeqCst);
        self.interrupt_handle.interrupt();
        if let Some(tx) = self.cmd_tx.take() {
            let (reply_tx, reply_rx) = tokio::sync::oneshot::channel();
            let _ = tx.try_send(SqliteWorkerCmd::Abort {
                reply: Some(reply_tx),
            });
            drop(tx);
            let _ = reply_rx.await;
        }
        if let Some(jh) = self.join_handle.take() {
            let _ = tokio::task::spawn_blocking(move || {
                let _ = jh.join();
            })
            .await;
        }
    }

    fn detach_abort_cleanup(&mut self, inner: &CanonicalInner) {
        self.cancel_flag.store(true, Ordering::SeqCst);
        self.interrupt_handle.interrupt();
        if let Some(tx) = self.cmd_tx.take() {
            let _ = tx.try_send(SqliteWorkerCmd::Abort { reply: None });
            drop(tx);
        }
        if let Some(jh) = self.join_handle.take() {
            let handle = inner.backup_executor.spawn_blocking(move || {
                let _ = jh.join();
            });
            register_cleanup_task(inner, handle);
        }
    }
}

fn open_sqlite_backup_destination(path: &Path) -> Result<rusqlite::Connection, PortError> {
    let dst = rusqlite::Connection::open_with_flags(
        path,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .map_err(|err| internal_not_committed("rusqlite_open_backup_dst", err.to_string()))?;
    dst.busy_timeout(Duration::from_millis(250))
        .map_err(|err| internal_not_committed("rusqlite_dst_busy_timeout", err.to_string()))?;
    dst.execute_batch(&format!(
            "PRAGMA fullfsync = ON; PRAGMA synchronous = FULL; PRAGMA journal_mode = DELETE; PRAGMA secure_delete = ON; PRAGMA cache_size = -{SQLITE_CACHE_KIB}; PRAGMA temp_store = MEMORY;"
        ))
        .map_err(|err| internal_not_committed("rusqlite_dst_pragmas", err.to_string()))?;
    Ok(dst)
}

const SQLITE_CUT_SCHEMA: &str = "SELECT schema_version, installation_id, manifest_checksum
    FROM schema_meta WHERE singleton_id = 1 AND epoch_version = 1 AND migration_state = 'ready'";
const SQLITE_CUT_HISTORIES: &str =
    "SELECT space_id, history_incarnation, last_seq FROM spaces ORDER BY space_id ASC";

// A provisional upload owns its immutable part keys under a publication ID.
// Its discard never touches the live generation included in the cut.
macro_rules! pending_live_retirement {
    ($prefix:literal, $suffix:literal) => {
        concat!(
            $prefix,
            "status = 'pending' AND (reason <> 'gc' OR substr(retirement_id,1,4) <> 'pub_')",
            $suffix
        )
    };
}

// Pin both SQLite probes to the partial index. With skewed status counts,
// ANALYZE can favor a table scan or a scan of all private upload discards.
const SQLITE_CUT_RETIREMENTS: &str = pending_live_retirement!(
    "SELECT EXISTS (SELECT 1 FROM blob_retirements INDEXED BY idx_blob_retirements_pending_live
     WHERE ",
    ")"
);
const SQLITE_SPACE_RETIREMENTS: &str = pending_live_retirement!(
    "SELECT EXISTS (SELECT 1 FROM blob_retirements INDEXED BY idx_blob_retirements_pending_live
     WHERE space_id = $1 AND ",
    ")"
);

fn warm_sqlite_backup_schema(
    conn: &rusqlite::Connection,
    queries: &[&str],
) -> rusqlite::Result<()> {
    let timeout_ms: u32 = conn.pragma_query_value(None, "busy_timeout", |row| row.get(0))?;
    conn.busy_timeout(Duration::ZERO)?;
    // Schema warming is optional. The cut performs the authoritative reads.
    let _ = conn.query_row("SELECT 1 FROM main.sqlite_schema LIMIT 1", [], |_| Ok(()));
    // Compile the queries before pausing writers. The cut executes them in
    // its own transaction, including after a schema change.
    for query in queries {
        let _ = conn.prepare_cached(query);
    }
    conn.busy_timeout(Duration::from_millis(u64::from(timeout_ms)))
}

fn sqlite_backup_worker_loop(
    src_path: PathBuf,
    tmp_path: PathBuf,
    cancel_flag: Arc<AtomicBool>,
    backup_shutdown: Cancellation,
    init_tx: mpsc::SyncSender<Result<rusqlite::InterruptHandle, PortError>>,
    cmd_rx: mpsc::Receiver<SqliteWorkerCmd>,
) {
    let open_res = (|| -> Result<_, PortError> {
        let read_only =
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX;
        let src = rusqlite::Connection::open_with_flags(&src_path, read_only)
            .map_err(|err| internal_not_committed("rusqlite_open_backup_src", err.to_string()))?;
        src.busy_timeout(Duration::from_millis(250))
            .map_err(|err| internal_not_committed("rusqlite_src_busy_timeout", err.to_string()))?;
        src.execute_batch(&format!(
            "PRAGMA query_only = ON; PRAGMA cache_size = -{SQLITE_CACHE_KIB}; PRAGMA temp_store = MEMORY;"
        ))
        .map_err(|err| internal_not_committed("rusqlite_src_pragmas", err.to_string()))?;

        let dst = open_sqlite_backup_destination(&tmp_path)?;

        // SQLite requires the WAL-status query to run outside the pinned transaction.
        let observer =
            rusqlite::Connection::open_with_flags(&src_path, read_only).map_err(|err| {
                internal_not_committed("rusqlite_open_backup_wal_observer", err.to_string())
            })?;
        let queries = [
            SQLITE_CUT_SCHEMA,
            SQLITE_CUT_HISTORIES,
            SQLITE_CUT_RETIREMENTS,
        ];
        for (conn, queries) in [(&src, queries.as_slice()), (&observer, &[])] {
            warm_sqlite_backup_schema(conn, queries).map_err(|err| {
                internal_not_committed("sqlite_backup_warm_schema", err.to_string())
            })?;
        }
        Ok((src, dst, observer))
    })();

    let (src, dst, observer) = match open_res {
        Ok(pair) => {
            let handle = pair.0.get_interrupt_handle();
            if init_tx.send(Ok(handle)).is_err() {
                return;
            }
            pair
        }
        Err(err) => {
            let _ = init_tx.send(Err(err));
            return;
        }
    };

    let mut src_opt = Some(src);
    let mut dst_opt = Some(dst);
    let mut pinned = false;

    let mut pin: Option<(BackupWalPinGuard, Instant, Duration, Cancellation)> = None;
    loop {
        let cmd = if let Some((guard, start, lifetime, shutdown)) = &pin {
            if shutdown.is_cancelled()
                || start.elapsed() >= *lifetime
                || guard.is_aborted_by_coordinator()
            {
                break;
            }
            match cmd_rx.recv_timeout(
                Duration::from_millis(5).min(lifetime.saturating_sub(start.elapsed())),
            ) {
                Ok(cmd) => cmd,
                Err(mpsc::RecvTimeoutError::Timeout) => continue,
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
            }
        } else {
            if backup_shutdown.is_cancelled() {
                break;
            }
            match cmd_rx.recv_timeout(Duration::from_millis(5)) {
                Ok(cmd) => cmd,
                Err(mpsc::RecvTimeoutError::Timeout) => continue,
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
            }
        };
        match cmd {
            SqliteWorkerCmd::OpenCut {
                wal_pin,
                remaining,
                shutdown,
                expected_installation,
                reply,
            } => {
                let res = if let Some(src_conn) = src_opt.as_ref() {
                    match pin_and_read_sqlite_witness(src_conn, &expected_installation).and_then(
                        |witness| {
                            wal_pin.mark_cut(&observer)?;
                            Ok(witness)
                        },
                    ) {
                        Ok(w) => {
                            pinned = true;
                            pin = Some((wal_pin, Instant::now(), remaining, shutdown));
                            Ok(w)
                        }
                        Err(err) => {
                            let _ = src_conn.execute_batch("ROLLBACK;");
                            Err(err)
                        }
                    }
                } else {
                    Err(internal_not_committed(
                        "sqlite_backup_src_gone",
                        "source connection already closed",
                    ))
                };
                let ok = res.is_ok();
                let _ = reply.send(res);
                if !ok {
                    break;
                }
            }
            SqliteWorkerCmd::Spool {
                budget,
                expected_witness,
                final_path,
                step_delay_us,
                reply,
            } => {
                let Some((wal_pin, _, _, _)) = pin.take() else {
                    let _ = reply
                        .send(Err(
                            DomainError::validation(ValidationReason::InvalidState).into()
                        ));
                    break;
                };
                let res = run_sqlite_spool_on_owner_thread(
                    &mut src_opt,
                    &mut dst_opt,
                    &mut pinned,
                    &observer,
                    wal_pin,
                    budget,
                    &cancel_flag,
                    &expected_witness,
                    &tmp_path,
                    &final_path,
                    step_delay_us,
                );
                if matches!(reply.send(res), Err(Ok(_))) {
                    let _ = fs::remove_file(&final_path);
                }
                break;
            }
            SqliteWorkerCmd::Abort { reply } => {
                if let Some(src_conn) = src_opt.take() {
                    if pinned {
                        let _ = src_conn.execute_batch("ROLLBACK;");
                    }
                    let _ = src_conn.close();
                }
                if let Some(dst_conn) = dst_opt.take() {
                    let _ = dst_conn.close();
                }
                if let Some(r) = reply {
                    let _ = r.send(());
                }
                return;
            }
        }
    }

    if let Some(src_conn) = src_opt.take() {
        if pinned {
            let _ = src_conn.execute_batch("ROLLBACK;");
        }
        let _ = src_conn.close();
    }
    if let Some(dst_conn) = dst_opt.take() {
        let _ = dst_conn.close();
    }
}

fn pin_and_read_sqlite_witness(
    src: &rusqlite::Connection,
    expected_installation: &InstallationId,
) -> Result<BackupWitness, PortError> {
    src.execute_batch("BEGIN DEFERRED;")
        .map_err(|err| internal_not_committed("sqlite_backup_begin", err.to_string()))?;

    let witness = read_and_verify_sqlite_conn_witness(src, expected_installation)?;
    let pending: bool = src
        .prepare_cached(SQLITE_CUT_RETIREMENTS)
        .and_then(|mut stmt| stmt.query_row([], |row| row.get(0)))
        .map_err(|err| internal_not_committed("sqlite_backup_pin_retirements", err.to_string()))?;
    if pending {
        return Err(pending_retirement_at_cut());
    }
    Ok(witness)
}

fn pending_retirement_at_cut() -> PortError {
    unavailable_retryable(
        "backup_cut_pending_retirement",
        "a CAS retirement is pending in the backup snapshot",
        Duration::from_millis(100),
    )
}

fn read_and_verify_sqlite_conn_witness(
    conn: &rusqlite::Connection,
    expected_installation: &InstallationId,
) -> Result<BackupWitness, PortError> {
    let (schema_version, installation_raw, checksum_bytes): (i64, String, Vec<u8>) = conn
        .prepare_cached(SQLITE_CUT_SCHEMA)
        .and_then(|mut stmt| stmt.query_row([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?))))
        .map_err(|err| internal_not_committed("sqlite_backup_read_schema_meta", err.to_string()))?;

    if schema_version != i64::from(CANONICAL_SCHEMA_VERSION) {
        return Err(DomainError::validation(ValidationReason::InvalidState).into());
    }
    if installation_raw != expected_installation.as_str() {
        return Err(DomainError::validation(ValidationReason::ScopeMismatch).into());
    }
    if checksum_bytes.as_slice() != manifest_checksum().as_bytes().as_slice() {
        return Err(DomainError::validation(ValidationReason::InvalidDigest).into());
    }

    let mut stmt = conn
        .prepare_cached(SQLITE_CUT_HISTORIES)
        .map_err(|err| internal_not_committed("sqlite_backup_prepare_spaces", err.to_string()))?;

    let mut rows = stmt
        .query([])
        .map_err(|err| internal_not_committed("sqlite_backup_query_spaces", err.to_string()))?;

    let mut histories = Vec::new();
    while let Some(row) = rows
        .next()
        .map_err(|err| internal_not_committed("sqlite_backup_next_space", err.to_string()))?
    {
        if histories.len() == MAX_BACKUP_SPACES {
            return Err(DomainError::validation(ValidationReason::BudgetExceeded).into());
        }
        let sid_raw: String = row
            .get(0)
            .map_err(|err| internal_not_committed("sqlite_backup_space_id", err.to_string()))?;
        let inc_bytes: Vec<u8> = row
            .get(1)
            .map_err(|err| internal_not_committed("sqlite_backup_space_inc", err.to_string()))?;
        let last_seq_i64: i64 = row
            .get(2)
            .map_err(|err| internal_not_committed("sqlite_backup_space_seq", err.to_string()))?;

        let space_id = SpaceId::parse(&sid_raw).map_err(|_| {
            internal_not_committed("corrupt_backup_space_id", "invalid SpaceId in spaces")
        })?;
        let inc_arr: [u8; 16] = inc_bytes.try_into().map_err(|_| {
            internal_not_committed("corrupt_backup_inc", "history_incarnation != 16B")
        })?;
        let after = i64_to_space_seq(last_seq_i64)?;
        histories.push(ChangeCursor {
            scope: HistoryScope {
                space_id,
                incarnation: HistoryIncarnation::from_bytes(inc_arr),
            },
            after,
        });
    }

    Ok(BackupWitness {
        installation: expected_installation.clone(),
        schema_version: CANONICAL_SCHEMA_VERSION,
        histories,
        canaries: Vec::new(),
    })
}

#[allow(clippy::too_many_arguments)]
fn run_sqlite_spool_on_owner_thread(
    src_opt: &mut Option<rusqlite::Connection>,
    dst_opt: &mut Option<rusqlite::Connection>,
    pinned: &mut bool,
    observer: &rusqlite::Connection,
    wal_pin: BackupWalPinGuard,
    budget: BackupBudget,
    cancel_flag: &Arc<AtomicBool>,
    expected_witness: &BackupWitness,
    tmp_path: &Path,
    final_path: &Path,
    step_delay_us: u64,
) -> Result<SqliteSpoolSuccess, PortError> {
    if !*pinned {
        return Err(internal_not_committed(
            "sqlite_backup_not_pinned",
            "spool called before open_cut pinned source snapshot",
        ));
    }

    let started = Instant::now();
    let mut step_count = 0u64;
    let mut src_page_size = 4096u64;
    let check_budget = |spool_bytes| -> Result<(), PortError> {
        let pinned_bytes = wal_pin.current_pinned_wal_bytes(observer)?;
        budget.check(BackupProgress {
            elapsed: started.elapsed(),
            retention: BackupRetentionProgress::SqliteWal { pinned_bytes },
            spool_bytes,
        })?;
        Ok(())
    };

    let src = src_opt.take().ok_or_else(|| {
        internal_not_committed("sqlite_backup_missing_src", "missing source connection")
    })?;
    *pinned = false;
    let step_res: Result<(), PortError> = (|| {
        if let Ok(ps) = src.query_row("PRAGMA page_size", [], |r| r.get::<_, i64>(0))
            && ps >= 512
        {
            src_page_size = ps as u64;
        }
        let dst = dst_opt.as_mut().ok_or_else(|| {
            internal_not_committed(
                "sqlite_backup_missing_dst",
                "missing destination connection",
            )
        })?;

        let backup = rusqlite::backup::Backup::new(&src, dst)
            .map_err(|err| internal_not_committed("rusqlite_backup_init", err.to_string()))?;

        loop {
            if cancel_flag.load(Ordering::SeqCst) {
                return Err(cancelled_not_committed(
                    "sqlite_backup_cancelled",
                    "SQLite backup spool cancelled",
                ));
            }
            if wal_pin.is_aborted_by_coordinator() {
                return Err(DomainError::validation(ValidationReason::BudgetExceeded).into());
            }

            let disk_bytes = fs::metadata(tmp_path).map(|m| m.len()).unwrap_or(0);
            let progress_info = backup.progress();
            let copied_pages = (progress_info.pagecount - progress_info.remaining).max(0) as u64;
            let est_bytes = disk_bytes.max(copied_pages.saturating_mul(src_page_size));
            check_budget(est_bytes)?;

            if step_delay_us > 0 {
                sleep_interruptible(
                    Duration::from_micros(step_delay_us),
                    started,
                    budget.deadline,
                    cancel_flag,
                    &wal_pin,
                )?;
            }

            match backup.step(SQLITE_BACKUP_PAGES_PER_STEP) {
                Ok(rusqlite::backup::StepResult::Done) => {
                    step_count += 1;
                    break;
                }
                Ok(rusqlite::backup::StepResult::More) => {
                    step_count += 1;
                }
                Ok(rusqlite::backup::StepResult::Busy)
                | Ok(rusqlite::backup::StepResult::Locked) => {
                    sleep_interruptible(
                        Duration::from_millis(2),
                        started,
                        budget.deadline,
                        cancel_flag,
                        &wal_pin,
                    )?;
                }
                Ok(_) => {
                    sleep_interruptible(
                        Duration::from_millis(1),
                        started,
                        budget.deadline,
                        cancel_flag,
                        &wal_pin,
                    )?;
                }
                Err(rusqlite::Error::SqliteFailure(err, _))
                    if err.code == rusqlite::ErrorCode::OperationInterrupted =>
                {
                    return Err(cancelled_not_committed(
                        "sqlite_backup_interrupted",
                        "SQLite backup interrupted",
                    ));
                }
                Err(rusqlite::Error::SqliteFailure(err, _))
                    if matches!(
                        err.code,
                        rusqlite::ErrorCode::DatabaseBusy | rusqlite::ErrorCode::DatabaseLocked
                    ) =>
                {
                    sleep_interruptible(
                        Duration::from_millis(2),
                        started,
                        budget.deadline,
                        cancel_flag,
                        &wal_pin,
                    )?;
                }
                Err(err) => {
                    return Err(internal_not_committed(
                        "rusqlite_backup_step",
                        err.to_string(),
                    ));
                }
            }
        }
        Ok(())
    })();

    if let Err(err) = step_res {
        if let Some(dst_conn) = dst_opt.take() {
            let _ = dst_conn.close();
        }
        remove_tmp_artifacts_best_effort(tmp_path);
        return Err(err);
    }

    // Verify destination witness and integrity before closing `dst`.
    let verify_res: Result<(), PortError> = (|| {
        let dst = dst_opt.take().ok_or_else(|| {
            internal_not_committed("sqlite_backup_dst_gone", "destination connection missing")
        })?;
        let abort = Arc::clone(&wal_pin.abort_flag);
        let cancelled = Arc::clone(cancel_flag);
        dst.progress_handler(
            1000,
            Some(move || {
                cancelled.load(Ordering::Acquire)
                    || abort.load(Ordering::Acquire)
                    || started.elapsed() > budget.deadline
            }),
        )
        .map_err(|err| internal_not_committed("sqlite_verify_progress", err.to_string()))?;
        // Holds protect source CAS objects until the backup owner releases them.
        // Normalize the private copy before hashing and publishing its single database file.
        dst.execute_batch(
            "PRAGMA journal_mode = DELETE;
             BEGIN;
             DELETE FROM archive_export_shadows;
             DELETE FROM archive_export_cuts;
             DELETE FROM backup_holds;
             UPDATE schema_meta SET open_session_id = NULL WHERE singleton_id = 1;
             DELETE FROM archive_artifacts;
             DELETE FROM archive_import_sources;
             DELETE FROM archive_uploads;
             COMMIT;",
        )
        .map_err(|err| {
            internal_not_committed("sqlite_backup_clear_source_holds", err.to_string())
        })?;
        let dst_witness =
            read_and_verify_sqlite_conn_witness(&dst, &expected_witness.installation)?;
        if !witnesses_equal(&dst_witness, expected_witness) {
            let _ = dst.close();
            return Err(internal_not_committed(
                "sqlite_backup_witness_mismatch",
                "destination snapshot witness diverged from pinned cut witness",
            ));
        }
        let quick_ok: String = dst
            .query_row("PRAGMA quick_check(1)", [], |r| r.get(0))
            .map_err(|err| internal_not_committed("sqlite_backup_quick_check", err.to_string()))?;
        dst.close().map_err(|(_, err)| {
            internal_not_committed("sqlite_backup_close_dst", err.to_string())
        })?;
        if quick_ok != "ok" {
            return Err(internal_not_committed(
                "sqlite_backup_corrupt_dst",
                format!("PRAGMA quick_check failed: {quick_ok}"),
            ));
        }
        Ok(())
    })();

    if let Err(err) = verify_res {
        remove_tmp_artifacts_best_effort(tmp_path);
        if cancel_flag.load(Ordering::Acquire) {
            return Err(cancelled_not_committed(
                "backup_verification_cancelled",
                "SQLite backup cancelled",
            ));
        }
        if wal_pin.is_aborted_by_coordinator() || started.elapsed() >= budget.deadline {
            return Err(DomainError::validation(ValidationReason::BudgetExceeded).into());
        }
        return Err(err);
    }

    // Check final file size against budget, stream BLAKE3 with a bounded 64 KiB buffer, fsync, atomic rename.
    let final_meta = fs::metadata(tmp_path)
        .map_err(|err| internal_not_committed("sqlite_backup_stat_tmp", err.to_string()))?;
    let total_bytes = final_meta.len();
    check_budget(total_bytes)?;

    let digest = match stream_file_blake3_and_sync(
        tmp_path,
        cancel_flag,
        &wal_pin,
        started,
        budget.deadline,
    ) {
        Ok(d) => d,
        Err(err) => {
            remove_tmp_artifacts_best_effort(tmp_path);
            return Err(err);
        }
    };

    check_budget(total_bytes)?;
    if let Err(err) = fs::rename(tmp_path, final_path) {
        remove_tmp_artifacts_best_effort(tmp_path);
        return Err(internal_not_committed(
            "sqlite_backup_publish_rename",
            err.to_string(),
        ));
    }
    fsync_parent_dir(final_path)?;
    // The source still pins the WAL during directory sync. The spool limit
    // can be tighter than the one the coordinator registered at the cut.
    #[cfg(test)]
    retention_tests::pause_at(final_path, retention_tests::Point::Synced);
    check_budget(total_bytes)?;
    #[cfg(test)]
    retention_tests::pause_at(final_path, retention_tests::Point::Checked);
    drop(src);
    drop(wal_pin);

    let page_step_bytes = (SQLITE_BACKUP_PAGES_PER_STEP as usize) * (src_page_size as usize);
    let working_bytes = STREAM_IO_BUF_BYTES + 2 * (SQLITE_CACHE_KIB as usize) * 1024;

    Ok(SqliteSpoolSuccess {
        bytes: total_bytes,
        digest,
        stats: BackupExporterMemoryStats {
            encoding: BackupArtifactEncoding::SqliteSnapshotV1,
            max_chunk_buffer_bytes: page_step_bytes.max(STREAM_IO_BUF_BYTES),
            max_working_buffer_bytes: working_bytes,
            total_bytes_written: total_bytes,
            step_or_slice_count: step_count,
        },
    })
}

fn sleep_interruptible(
    total: Duration,
    started: Instant,
    deadline: Duration,
    cancel_flag: &AtomicBool,
    wal_pin: &BackupWalPinGuard,
) -> Result<(), PortError> {
    let target = Instant::now() + total;
    while Instant::now() < target {
        if cancel_flag.load(Ordering::SeqCst) {
            return Err(cancelled_not_committed(
                "sqlite_backup_cancelled",
                "SQLite backup cancelled",
            ));
        }
        if wal_pin.is_aborted_by_coordinator() {
            return Err(DomainError::validation(ValidationReason::BudgetExceeded).into());
        }
        if started.elapsed() > deadline {
            return Err(DomainError::validation(ValidationReason::BudgetExceeded).into());
        }
        let rem = target.saturating_duration_since(Instant::now());
        std::thread::sleep(rem.min(Duration::from_millis(5)));
    }
    Ok(())
}

fn stream_file_blake3_and_sync(
    path: &Path,
    cancel_flag: &AtomicBool,
    wal_pin: &BackupWalPinGuard,
    started: Instant,
    deadline: Duration,
) -> Result<ContentDigest, PortError> {
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .open(path)
        .map_err(|err| internal_not_committed("open_backup_for_hash_sync", err.to_string()))?;
    file.sync_all()
        .map_err(|err| internal_not_committed("fsync_backup_tmp", err.to_string()))?;

    let mut reader = BufReader::with_capacity(STREAM_IO_BUF_BYTES, file);
    let mut buf = vec![0u8; STREAM_IO_BUF_BYTES];
    let mut hasher = blake3::Hasher::new();
    loop {
        if cancel_flag.load(Ordering::SeqCst) {
            return Err(cancelled_not_committed(
                "backup_hash_cancelled",
                "backup hashing cancelled",
            ));
        }
        if wal_pin.is_aborted_by_coordinator() || started.elapsed() >= deadline {
            return Err(DomainError::validation(ValidationReason::BudgetExceeded).into());
        }
        let n = reader
            .read(&mut buf)
            .map_err(|err| internal_not_committed("read_backup_for_hash", err.to_string()))?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(ContentDigest::from_bytes(*hasher.finalize().as_bytes()))
}

fn witnesses_equal(a: &BackupWitness, b: &BackupWitness) -> bool {
    a.installation == b.installation
        && a.histories == b.histories
        && a.canaries.len() == b.canaries.len()
}

// ============================================================================
// PostgreSQL prepared / pinned connection state (`PostgresSpoolV1`)
// ============================================================================

async fn open_backup_connection(store: &CanonicalStore) -> Result<PgConnection, PortError> {
    let SqlBackendConfig::Postgres {
        connect, schema, ..
    } = &store.inner.config.sql
    else {
        return Err(DomainError::validation(ValidationReason::InvalidState).into());
    };
    let options = crate::dialect::postgres::build_pg_connect_options(connect);
    let mut conn =
        crate::dialect::postgres::on_store_executor(&store.inner.backup_executor, async move {
            PgConnection::connect_with(&options).await
        })
        .await
        .map_err(|err| internal_not_committed("pg_backup_connect", err.to_string()))?;
    sqlx::query("SELECT set_config('search_path', quote_ident($1), false)")
        .bind(schema)
        .execute(&mut conn)
        .await
        .map_err(|err| internal_not_committed("pg_backup_schema", err.to_string()))?;
    Ok(conn)
}

struct PgPreparedSource {
    source: Option<PgConnection>,
    store: CanonicalStore,
    backend_pid: i32,
    generation: ArtifactId,
    barrier: Option<PgConnection>,
    barrier_pid: i32,
    pinned_at: Option<Instant>,
    tmp_path: PathBuf,
    rollback_failure: Option<PortError>,
}

impl PgPreparedSource {
    async fn abort_cleanly(&mut self) -> Result<(), PortError> {
        if let Some(mut conn) = self.source.take() {
            self.rollback_failure = rollback_backup_connection(&mut conn, "pg_backup_source_close")
                .await
                .err();
        }
        self.rollback_failure.clone().map_or(Ok(()), Err)
    }

    async fn cancel_and_close(&mut self) -> Result<(), PortError> {
        if self.source.is_some() {
            self.cancel_backend(self.backend_pid).await;
        }
        self.abort_cleanly().await
    }

    async fn cancel_backend(&self, backend_pid: i32) {
        if let Ok(Ok(mut cancel)) =
            tokio::time::timeout(Duration::from_secs(1), open_backup_connection(&self.store)).await
        {
            let _ = tokio::time::timeout(
                Duration::from_secs(1),
                // A disconnected backend can release its PID before this task
                // reaches PostgreSQL. Only interrupt this preparation's sockets.
                sqlx::query(
                    "SELECT pg_cancel_backend(pid) FROM pg_stat_activity
                     WHERE pid=$1 AND application_name=$2
                     AND datname=current_database() AND usename=current_user",
                )
                .bind(backend_pid)
                .bind(self.generation.as_str())
                .execute(&mut cancel),
            )
            .await;
        }
    }

    fn detach_abort_cleanup(&mut self, inner: &CanonicalInner) {
        let connections = [self.source.take(), self.barrier.take()];
        if connections.iter().any(Option::is_some) {
            register_cleanup_task(
                inner,
                inner.backup_executor.spawn(async move {
                    for conn in connections.into_iter().flatten() {
                        let _ = conn.close().await;
                    }
                }),
            );
        }
    }
}

const BACKUP_CLEANUP_GRACE: Duration = Duration::from_secs(5);

async fn rollback_backup_connection(
    conn: &mut PgConnection,
    diagnostic: &'static str,
) -> Result<(), PortError> {
    // Bound a missing network acknowledgement independently of the expired
    // operation budget. The connection is dedicated to this backup.
    tokio::time::timeout(BACKUP_CLEANUP_GRACE, async {
        let rollback = sqlx::raw_sql("ROLLBACK").execute(&mut *conn).await;
        if matches!(rollback, Err(sqlx::Error::Database(_))) {
            // SQLx may receive the interrupted query's error before sending
            // the rollback. Retry after receiving that old error.
            sqlx::raw_sql("ROLLBACK").execute(conn).await
        } else {
            rollback
        }
    })
    .await
    .map_err(|_| deadline_not_committed(diagnostic, "backup rollback was not acknowledged"))?
    .map(drop)
    .map_err(|err| internal_not_committed(diagnostic, err.to_string()))
}

const PG_BACKUP_BARRIER_SQL: &str =
    "SELECT pg_advisory_xact_lock(hashtextextended(current_schema(), 7311229)) WHERE $1";

async fn warm_pg_backup_barrier(
    conn: &mut PgConnection,
    generation: &ArtifactId,
    remaining: Duration,
) -> Result<i32, PortError> {
    let timeout_ms = remaining.as_millis().clamp(1, i32::MAX as u128);
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "SET plan_cache_mode TO force_generic_plan;
         SET statement_timeout = {timeout_ms};
         SET idle_in_transaction_session_timeout = {timeout_ms}"
    )))
    .execute(&mut *conn)
    .await
    .map_err(|err| internal_not_committed("pg_backup_configure_barrier", err.to_string()))?;
    // The false predicate prepares and plans the statement without taking the
    // writer lock. Only pause_writes executes its true predicate.
    sqlx::query(PG_BACKUP_BARRIER_SQL)
        .bind(false)
        .execute(&mut *conn)
        .await
        .map_err(|err| internal_not_committed("pg_backup_warm_barrier", err.to_string()))?;
    sqlx::raw_sql("BEGIN")
        .execute(&mut *conn)
        .await
        .map_err(|err| internal_not_committed("pg_backup_begin_barrier", err.to_string()))?;
    sqlx::query_scalar("SELECT pg_backend_pid(), set_config('application_name', $1, false)")
        .bind(generation.as_str())
        .fetch_one(conn)
        .await
        .map_err(|err| internal_not_committed("pg_backup_barrier_pid", err.to_string()))
}

const PG_PIN_WITNESS_SQL: &str = pending_live_retirement!(
    "SELECT 0::int2 AS kind, schema_version::bigint AS num_col, installation_id AS id_col,
            manifest_checksum AS bytes_col,
            set_config('statement_timeout', $1, true), set_config('idle_in_transaction_session_timeout', $1, true)
     FROM schema_meta
     WHERE singleton_id = 1 AND epoch_version = 1 AND migration_state = 'ready'
     UNION ALL
     SELECT 1::int2, last_seq, space_id, history_incarnation, NULL, NULL FROM spaces
     UNION ALL
     SELECT 2::int2, NULL, NULL, NULL, NULL, NULL
     WHERE EXISTS (SELECT 1 FROM blob_retirements WHERE ",
    ") ORDER BY kind, id_col"
);

async fn warm_pg_backup_connection(
    conn: &mut PgConnection,
    generation: &ArtifactId,
    remaining: Duration,
    max_age: Duration,
) -> Result<i32, PortError> {
    let idle_ms = remaining.as_millis().clamp(1, i32::MAX as u128);
    let statement_ms = remaining
        .min(max_age)
        .as_millis()
        .clamp(1, i32::MAX as u128);
    let pid = sqlx::query_scalar(
        "SELECT pg_backend_pid(), set_config('plan_cache_mode', 'force_generic_plan', false),
                set_config('application_name', $1, false)",
    )
    .bind(generation.as_str())
    .fetch_one(&mut *conn)
    .await
    .map_err(|err| internal_not_committed("pg_backup_backend_pid", err.to_string()))?;
    // Use the same binary prepared statement on this socket for the pin. Its
    // autocommit snapshot and transaction-local settings end before BEGIN.
    sqlx::query(PG_PIN_WITNESS_SQL)
        .bind(format!("{idle_ms}ms"))
        .execute(&mut *conn)
        .await
        .map_err(|err| internal_not_committed("pg_backup_warm_stmt", err.to_string()))?;
    // Before pin the idle transaction is bounded by the overall deadline. The
    // first data query restricts its subsequent idle time to the snapshot budget.
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "SET statement_timeout = {statement_ms};
         SET idle_in_transaction_session_timeout = {idle_ms};
         BEGIN ISOLATION LEVEL REPEATABLE READ READ ONLY"
    )))
    .execute(&mut *conn)
    .await
    .map_err(|err| internal_not_committed("pg_backup_begin", err.to_string()))?;
    Ok(pid)
}

async fn pin_and_read_pg_witness(
    conn: &mut PgConnection,
    expected_installation: &InstallationId,
    remaining: Duration,
) -> Result<BackupWitness, PortError> {
    use futures_util::TryStreamExt;

    let timeout_ms = remaining.as_millis().clamp(1, i32::MAX as u128);
    let mut rows = sqlx::query(PG_PIN_WITNESS_SQL)
        .bind(format!("{timeout_ms}ms"))
        .fetch(conn);
    let read_error =
        |err: sqlx::Error| internal_not_committed("pg_backup_pin_witness", err.to_string());
    let meta = rows.try_next().await.map_err(read_error)?.ok_or_else(|| {
        internal_not_committed("pg_backup_read_schema_meta", "missing schema_meta row")
    })?;
    if meta.try_get::<i16, _>(0).map_err(read_error)? != 0
        || meta.try_get::<i64, _>(1).map_err(read_error)? != i64::from(CANONICAL_SCHEMA_VERSION)
    {
        return Err(DomainError::validation(ValidationReason::InvalidState).into());
    }
    if meta.try_get::<&str, _>(2).map_err(read_error)? != expected_installation.as_str() {
        return Err(DomainError::validation(ValidationReason::ScopeMismatch).into());
    }
    if meta.try_get::<&[u8], _>(3).map_err(read_error)? != manifest_checksum().as_bytes() {
        return Err(DomainError::validation(ValidationReason::InvalidDigest).into());
    }

    let mut histories = Vec::new();
    while let Some(row) = rows.try_next().await.map_err(read_error)? {
        if row.try_get::<i16, _>(0).map_err(read_error)? == 2 {
            return Err(pending_retirement_at_cut());
        }
        if histories.len() == MAX_BACKUP_SPACES {
            return Err(DomainError::validation(ValidationReason::BudgetExceeded).into());
        }
        let after = i64_to_space_seq(row.try_get(1).map_err(read_error)?)?;
        let space_id = SpaceId::parse(row.try_get(2).map_err(read_error)?).map_err(|_| {
            internal_not_committed("corrupt_pg_backup_space_id", "invalid SpaceId in spaces")
        })?;
        let incarnation = row
            .try_get::<&[u8], _>(3)
            .map_err(read_error)?
            .try_into()
            .map_err(|_| {
                internal_not_committed("corrupt_pg_backup_inc", "history_incarnation != 16B")
            })?;
        histories.push(ChangeCursor {
            scope: HistoryScope {
                space_id,
                incarnation: HistoryIncarnation::from_bytes(incarnation),
            },
            after,
        });
    }
    Ok(BackupWitness {
        installation: expected_installation.clone(),
        schema_version: CANONICAL_SCHEMA_VERSION,
        histories,
        canaries: Vec::new(),
    })
}

struct HashingSpoolWriter {
    writer: BufWriter<File>,
    body_hasher: blake3::Hasher,
    whole_hasher: blake3::Hasher,
    bytes_written: u64,
    started: Instant,
    budget: BackupBudget,
}

impl HashingSpoolWriter {
    fn new(file: File, started: Instant, budget: BackupBudget) -> Self {
        Self {
            writer: BufWriter::with_capacity(STREAM_IO_BUF_BYTES, file),
            body_hasher: blake3::Hasher::new(),
            whole_hasher: blake3::Hasher::new(),
            bytes_written: 0,
            started,
            budget,
        }
    }

    fn write_body(&mut self, bytes: &[u8]) -> Result<(), PortError> {
        let next_bytes = self.bytes_written.saturating_add(bytes.len() as u64);
        self.budget.check(BackupProgress {
            elapsed: self.started.elapsed(),
            retention: BackupRetentionProgress::PostgresSnapshot {
                age: self.started.elapsed(),
            },
            spool_bytes: next_bytes,
        })?;
        self.writer
            .write_all(bytes)
            .map_err(|err| internal_not_committed("pg_spool_write", err.to_string()))?;
        self.body_hasher.update(bytes);
        self.whole_hasher.update(bytes);
        self.bytes_written = next_bytes;
        Ok(())
    }

    fn finish_trailer_and_into_file(mut self) -> Result<(File, u64, ContentDigest), PortError> {
        let body_digest = *self.body_hasher.finalize().as_bytes();
        let next_bytes = self.bytes_written.saturating_add(32);
        self.budget.check(BackupProgress {
            elapsed: self.started.elapsed(),
            retention: BackupRetentionProgress::PostgresSnapshot {
                age: self.started.elapsed(),
            },
            spool_bytes: next_bytes,
        })?;
        self.writer
            .write_all(&body_digest)
            .map_err(|err| internal_not_committed("pg_spool_write_trailer", err.to_string()))?;
        self.whole_hasher.update(&body_digest);
        self.bytes_written = next_bytes;
        self.writer
            .flush()
            .map_err(|err| internal_not_committed("pg_spool_flush", err.to_string()))?;
        let file = self.writer.into_inner().map_err(|err| {
            internal_not_committed("pg_spool_into_inner", err.error().to_string())
        })?;
        let whole_digest = ContentDigest::from_bytes(*self.whole_hasher.finalize().as_bytes());
        Ok((file, self.bytes_written, whole_digest))
    }
}

async fn run_pg_query_bounded<F, T>(
    started: Instant,
    budget: BackupBudget,
    cancellation: &Cancellation,
    fut: F,
) -> Result<T, PortError>
where
    F: std::future::Future<Output = Result<T, sqlx::Error>>,
{
    if cancellation.is_cancelled() {
        return Err(cancelled_not_committed(
            "pg_backup_cancelled",
            "PostgreSQL backup spool cancelled",
        ));
    }
    let elapsed = started.elapsed();
    if elapsed > budget.deadline {
        return Err(DomainError::validation(ValidationReason::BudgetExceeded).into());
    }
    let rem = budget.deadline.saturating_sub(elapsed);
    if rem.is_zero() {
        return Err(DomainError::validation(ValidationReason::BudgetExceeded).into());
    }
    let result = tokio::select! {
        result = tokio::time::timeout(rem, fut) => result,
        () = cancellation.cancelled() => return Err(cancelled_not_committed("pg_backup_cancelled", "PostgreSQL backup spool cancelled")),
    };
    match result {
        Ok(Ok(v)) => {
            if cancellation.is_cancelled() {
                return Err(cancelled_not_committed(
                    "pg_backup_cancelled",
                    "PostgreSQL backup spool cancelled",
                ));
            }
            Ok(v)
        }
        Ok(Err(err)) => {
            if cancellation.is_cancelled() {
                return Err(cancelled_not_committed(
                    "pg_backup_cancelled",
                    "PostgreSQL backup spool cancelled",
                ));
            }
            // Query canceled due to statement_timeout maps cleanly to BudgetExceeded.
            if let Some(db_err) = err.as_database_error()
                && db_err.code().as_deref() == Some("57014")
            {
                return Err(DomainError::validation(ValidationReason::BudgetExceeded).into());
            }
            Err(internal_not_committed("pg_backup_query", err.to_string()))
        }
        Err(_) => Err(DomainError::validation(ValidationReason::BudgetExceeded).into()),
    }
}

async fn stream_postgres_spool_v1(
    pg: &mut PgPreparedSource,
    witness: &BackupWitness,
    mut budget: BackupBudget,
    cancellation: &Cancellation,
    final_path: &Path,
    step_delay_us: u64,
) -> Result<(u64, ContentDigest, BackupExporterMemoryStats), PortError> {
    let started = pg
        .pinned_at
        .ok_or_else(|| DomainError::validation(ValidationReason::InvalidState))?;
    let BackupRetentionBudget::PostgresSnapshot { max_age } = budget.retention else {
        return Err(DomainError::validation(ValidationReason::ScopeMismatch).into());
    };
    // The spool deadline is the remaining overall time. Queries and writes use
    // the earlier of that deadline and the retention limit measured from pin.
    budget.deadline = budget
        .deadline
        .saturating_add(started.elapsed())
        .min(max_age);

    let timeout_ms = u64::try_from(budget.deadline.as_millis().max(1)).unwrap_or(30_000);

    let tmp_file = OpenOptions::new()
        .write(true)
        .truncate(true)
        .open(&pg.tmp_path)
        .map_err(|err| internal_not_committed("open_pg_spool_tmp", err.to_string()))?;

    let mut spool_writer = HashingSpoolWriter::new(tmp_file, started, budget);
    let mut witness_capacity = 0usize;
    let mut max_slice_seen = 0usize;
    let mut slice_or_row_ops = 0u64;

    let stream_res: Result<(File, u64, ContentDigest), PortError> = async {
        let conn = pg.source.as_mut().ok_or_else(|| {
            internal_not_committed("pg_backup_conn_missing", "PostgreSQL pinned connection missing")
        })?;

        run_pg_query_bounded(
            started,
            budget,
            cancellation,
            sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
                "RESET plan_cache_mode; SET LOCAL statement_timeout = {timeout_ms}"
            )))
            .execute(&mut *conn),
        )
        .await?;

        // Header: magic + schema_version + manifest_checksum + witness_msgpack + table_count
        spool_writer.write_body(POSTGRES_SPOOL_V1_MAGIC)?;
        spool_writer.write_body(&CANONICAL_SCHEMA_VERSION.to_be_bytes())?;
        spool_writer.write_body(manifest_checksum().as_bytes())?;

        let witness_bytes = encode_pg_witness(witness)?;
        let witness_len = u32::try_from(witness_bytes.len()).map_err(|_| {
            internal_not_committed("pg_spool_witness_too_large", "witness > u32::MAX")
        })?;
        spool_writer.write_body(&witness_len.to_be_bytes())?;
        spool_writer.write_body(&witness_bytes)?;
        witness_capacity = witness_bytes.capacity();
        drop(witness_bytes);

        let table_count = u32::try_from(CANONICAL_TABLES.len()).expect("table count fits in u32");
        spool_writer.write_body(&table_count.to_be_bytes())?;

        for (t_idx, table) in CANONICAL_TABLES.iter().enumerate() {
            let name_bytes = table.name.as_bytes();
            let name_len = u16::try_from(name_bytes.len()).expect("table name fits in u16");
            spool_writer.write_body(&name_len.to_be_bytes())?;
            spool_writer.write_body(name_bytes)?;

            let col_count = u16::try_from(table.columns.len()).expect("col count fits in u16");
            spool_writer.write_body(&col_count.to_be_bytes())?;

            if matches!(
                table.name,
                "backup_holds"
                    | "archive_export_cuts"
                    | "archive_export_shadows"
                    | "archive_artifacts"
                    | "archive_import_sources"
                    | "archive_uploads"
            ) {
                // Include the required frames without source worker ownership,
                // its export snapshots or pointers to unbacked job objects.
                spool_writer.write_body(&[0])?;
                spool_writer.write_body(&0u64.to_be_bytes())?;
                continue;
            }

            let pk_order = table
                .primary_key
                .iter()
                .map(|pk| {
                    let is_text = table.columns.iter().any(|c| c.name == *pk && c.kind == LogicalColKind::Text);
                    if is_text { format!("\"{pk}\" COLLATE \"C\" ASC") } else { format!("\"{pk}\" ASC") }
                })
                .collect::<Vec<_>>()
                .join(", ");
            let cursor_name = format!("backup_cur_{t_idx}");
            let mut projections = vec!["ctid::text".to_owned()];
            for column in table.columns {
                match column.kind {
                    LogicalColKind::Int => {
                        projections.push(format!("\"{}\"::BIGINT", column.name));
                        projections.push("NULL::bytea".to_owned());
                    }
                    LogicalColKind::Text | LogicalColKind::Bytes => {
                        let value = if column.kind == LogicalColKind::Text {
                            format!("convert_to(\"{}\", 'UTF8')", column.name)
                        } else {
                            format!("\"{}\"", column.name)
                        };
                        projections.push(format!("octet_length({value})::BIGINT"));
                        projections.push(format!(
                            "CASE WHEN octet_length({value}) <= {PG_SPOOL_INLINE_BYTES} THEN {value} END"
                        ));
                    }
                }
            }
            // Fetch bounded rows together with ordinary field data. Oversized
            // fields still use the existing fixed-size TOAST slices.
            let declare_sql = format!(
                "DECLARE {cursor_name} NO SCROLL CURSOR FOR SELECT {} FROM \"{}\" ORDER BY {pk_order}",
                projections.join(", "), table.name,
            );
            let fetch_sql = format!("FETCH {PG_SPOOL_PAGE_ROWS} FROM {cursor_name}");
            let close_sql = format!("CLOSE {cursor_name}");

            run_pg_query_bounded(
                started,
                budget,
                cancellation,
                sqlx::query(sqlx::AssertSqlSafe(declare_sql))
                    .persistent(false)
                    .execute(&mut *conn),
            )
            .await?;

            let mut row_count = 0u64;
            loop {
                if step_delay_us > 0 {
                    sleep_async_interruptible(
                        Duration::from_micros(step_delay_us),
                        started,
                        budget.deadline,
                        cancellation,
                    )
                    .await?;
                }

                let page = run_pg_query_bounded(
                    started, budget, cancellation,
                    sqlx::query(sqlx::AssertSqlSafe(fetch_sql.clone()))
                        .persistent(false).fetch_all(&mut *conn),
                ).await?;
                if page.is_empty() {
                    break;
                }
                for row in page {
                    let ctid: &str = row.try_get(0).map_err(|err| {
                        internal_not_committed("pg_backup_ctid", err.to_string())
                    })?;
                    // The storage row identity is used only inside this snapshot.
                    spool_writer.write_body(&[1])?;
                    row_count += 1;
                    slice_or_row_ops += 1;

                for (c_idx, col) in table.columns.iter().enumerate() {
                    let column_index = c_idx * 2 + 1;
                    let meta_val: Option<i64> = row.try_get(column_index).map_err(|err| {
                        internal_not_committed("pg_backup_meta_col", err.to_string())
                    })?;

                    match (meta_val, col.kind) {
                        (None, _) => {
                            if !col.nullable {
                                return Err(internal_not_committed(
                                    "pg_backup_unexpected_null",
                                    format!("unexpected NULL in {}.{}", table.name, col.name),
                                ));
                            }
                            spool_writer.write_body(&[0u8])?;
                        }
                        (Some(int_val), LogicalColKind::Int) => {
                            spool_writer.write_body(&[1u8])?;
                            spool_writer.write_body(&int_val.to_be_bytes())?;
                        }
                        (Some(byte_len_i64), LogicalColKind::Text | LogicalColKind::Bytes) => {
                            let total_len = u64::try_from(byte_len_i64).map_err(|_| {
                                internal_not_committed(
                                    "pg_backup_neg_octet_len",
                                    "negative octet_length",
                                )
                            })?;
                            spool_writer.write_body(&[1u8])?;
                            spool_writer.write_body(&total_len.to_be_bytes())?;

                            if (1..=PG_SPOOL_INLINE_BYTES as u64).contains(&total_len) {
                                let inline: &[u8] = row.try_get(column_index + 1)
                                    .map_err(|err| internal_not_committed("pg_backup_inline", err.to_string()))?;
                                if inline.len() as u64 != total_len {
                                    return Err(internal_not_committed("pg_backup_inline_len", "field length changed inside the snapshot"));
                                }
                                spool_writer.write_body(&(inline.len() as u32).to_be_bytes())?;
                                spool_writer.write_body(inline)?;
                                slice_or_row_ops += 1;
                                continue;
                            }
                            if total_len > 0 {
                                let slice_sql = match col.kind {
                                    LogicalColKind::Text => format!(
                                        "SELECT substring(convert_to(\"{}\", 'UTF8') FROM $2 FOR $3) FROM \"{}\" WHERE ctid = $1::tid",
                                        col.name, table.name
                                    ),
                                    LogicalColKind::Bytes => format!(
                                        "SELECT substring(\"{}\" FROM $2 FOR $3) FROM \"{}\" WHERE ctid = $1::tid",
                                        col.name, table.name
                                    ),
                                    LogicalColKind::Int => unreachable!(),
                                };

                                let mut offset = 0u64;
                                while offset < total_len {
                                    if step_delay_us > 0 {
                                        sleep_async_interruptible(
                                            Duration::from_micros(step_delay_us),
                                            started,
                                            budget.deadline,
                                            cancellation,
                                        )
                                        .await?;
                                    }
                                    let want_usize =
                                        ((total_len - offset).min(PG_SLICE_MAX_BYTES as u64))
                                            as usize;
                                    let start_1based =
                                        i32::try_from(offset + 1).map_err(|_| {
                                            internal_not_committed(
                                                "pg_slice_offset_overflow",
                                                "column exceeds 2 GiB PostgreSQL toast limit",
                                            )
                                        })?;
                                    let want_i32 = want_usize as i32;

                                    let slice: Vec<u8> = run_pg_query_bounded(
                                        started,
                                        budget,
                                        cancellation,
                                        sqlx::query_scalar(sqlx::AssertSqlSafe(slice_sql.clone()))
                                            .bind(ctid)
                                            .bind(start_1based)
                                            .bind(want_i32)
                                            .persistent(false)
                                            .fetch_one(&mut *conn),
                                    )
                                    .await?;

                                    if slice.len() != want_usize {
                                        return Err(internal_not_committed(
                                            "pg_slice_len_mismatch",
                                            format!(
                                                "expected {want_usize}B slice for {}.{}, got {}B",
                                                table.name,
                                                col.name,
                                                slice.len()
                                            ),
                                        ));
                                    }
                                    max_slice_seen = max_slice_seen.max(slice.len());
                                    let chunk_u32 = slice.len() as u32;
                                    spool_writer.write_body(&chunk_u32.to_be_bytes())?;
                                    spool_writer.write_body(&slice)?;
                                    offset += slice.len() as u64;
                                    slice_or_row_ops += 1;
                                }
                            }
                        }
                    }
                }
            }

            }

            // End-of-table row marker = 0 followed by verified row_count.
            spool_writer.write_body(&[0u8])?;
            spool_writer.write_body(&row_count.to_be_bytes())?;

            run_pg_query_bounded(
                started,
                budget,
                cancellation,
                sqlx::query(sqlx::AssertSqlSafe(close_sql))
                    .persistent(false)
                    .execute(&mut *conn),
            )
            .await?;
        }

        spool_writer.finish_trailer_and_into_file()
    }
    .await;

    let (file, total_bytes, whole_digest) = match stream_res {
        Ok(complete) => complete,
        Err(error) => {
            let _ = pg.cancel_and_close().await;
            return Err(error);
        }
    };
    #[cfg(test)]
    retention_tests::pause_at(final_path, retention_tests::Point::PostgresFlushed);
    // The trailer flush still holds the snapshot. Include it and the
    // rollback acknowledgement, but exclude subsequent file publication.
    pg.abort_cleanly().await?;
    let age = started.elapsed();
    budget.check(BackupProgress {
        elapsed: age,
        retention: BackupRetentionProgress::PostgresSnapshot { age },
        spool_bytes: total_bytes,
    })?;
    if let Err(err) = file.sync_all() {
        drop(file);
        remove_tmp_artifacts_best_effort(&pg.tmp_path);
        return Err(internal_not_committed(
            "pg_spool_fsync_tmp",
            err.to_string(),
        ));
    }
    drop(file);

    if let Err(err) = fs::rename(&pg.tmp_path, final_path) {
        remove_tmp_artifacts_best_effort(&pg.tmp_path);
        return Err(internal_not_committed("pg_spool_rename", err.to_string()));
    }
    fsync_parent_dir(final_path)?;

    let max_chunk = max_slice_seen.max(STREAM_IO_BUF_BYTES);
    let widest_table = CANONICAL_TABLES
        .iter()
        .map(|table| table.columns.len())
        .max()
        .unwrap_or(0);
    let working_bytes = STREAM_IO_BUF_BYTES
        + PG_SLICE_MAX_BYTES
        + PG_SPOOL_PAGE_ROWS * widest_table * (PG_SPOOL_INLINE_BYTES + 16);

    Ok((
        total_bytes,
        whole_digest,
        BackupExporterMemoryStats {
            encoding: BackupArtifactEncoding::PostgresSpoolV1,
            max_chunk_buffer_bytes: max_chunk,
            max_working_buffer_bytes: working_bytes.max(witness_capacity + STREAM_IO_BUF_BYTES),
            total_bytes_written: total_bytes,
            step_or_slice_count: slice_or_row_ops,
        },
    ))
}

async fn sleep_async_interruptible(
    total: Duration,
    started: Instant,
    deadline: Duration,
    cancellation: &Cancellation,
) -> Result<(), PortError> {
    let target = tokio::time::Instant::now() + total;
    while tokio::time::Instant::now() < target {
        if cancellation.is_cancelled() {
            return Err(cancelled_not_committed(
                "pg_backup_cancelled",
                "PostgreSQL backup cancelled",
            ));
        }
        if started.elapsed() > deadline {
            return Err(DomainError::validation(ValidationReason::BudgetExceeded).into());
        }
        let rem = target.saturating_duration_since(tokio::time::Instant::now());
        tokio::time::sleep(rem.min(Duration::from_millis(5))).await;
    }
    Ok(())
}

/// Occurrence order and de-duplication used by the normalized chat reference table.
pub fn chat_reference_occurrences(
    refs: &[notarium_core::model::NoteRef],
) -> impl Iterator<Item = (usize, &notarium_core::model::NoteRef)> {
    crate::projection_chat::note_reference_occurrences(refs)
}

/// Validate an offline canonical image against the same registry used by startup.
pub fn verify_schema_witness(version: u32, observed: &[u8]) -> Result<(), PortError> {
    if version != CANONICAL_SCHEMA_VERSION {
        return Err(DomainError::validation(ValidationReason::InvalidState).into());
    }
    if observed != manifest_checksum().as_bytes() {
        return Err(DomainError::validation(ValidationReason::InvalidDigest).into());
    }
    Ok(())
}

fn verified_spool_tables(
    version: u32,
    digest: ContentDigest,
) -> Result<impl Iterator<Item = TableSpec> + Clone, PortError> {
    verify_schema_witness(version, digest.as_bytes())?;
    Ok(CANONICAL_TABLES.iter().copied())
}

#[cfg(test)]
#[test]
fn spool_table_verification_accepts_only_v1_manifest() {
    let digest = manifest_checksum();
    let tables: Vec<_> = verified_spool_tables(CANONICAL_SCHEMA_VERSION, digest)
        .unwrap()
        .collect();
    assert_eq!(tables.len(), CANONICAL_TABLES.len());
    assert!(verified_spool_tables(CANONICAL_SCHEMA_VERSION + 1, digest).is_err());
    assert!(verified_spool_tables(0, digest).is_err());
    let bad = ContentDigest::from_bytes([0xff; 32]);
    assert!(verified_spool_tables(CANONICAL_SCHEMA_VERSION, bad).is_err());
}

/// Materializes a verified canonical spool for offline inspection within the default budget.
pub fn decode_postgres_spool_v1(path: &Path) -> Result<DecodedPostgresSpoolV1, PortError> {
    decode_postgres_spool_v1_bounded(
        path,
        crate::config::default_postgres_backup_budget().max_spool_bytes,
    )
}

/// Limits both the encoded file and the decoded table, row and variable-value allocations.
pub fn decode_postgres_spool_v1_bounded(
    path: &Path,
    max_bytes: u64,
) -> Result<DecodedPostgresSpoolV1, PortError> {
    let file = File::open(path)
        .map_err(|err| internal_not_committed("open_pg_spool_decode", err.to_string()))?;
    let total_file_len = file
        .metadata()
        .map_err(|err| internal_not_committed("stat_pg_spool_decode", err.to_string()))?
        .len();
    read_postgres_spool(
        file,
        total_file_len,
        max_bytes,
        max_bytes,
        true,
        |_, _| Ok(()),
        |_, _| Ok(()),
    )
}

/// Visit a canonical logical spool in format order with a bounded row buffer.
/// Nonempty Yrs checkpoints yield a verified [PostgresSpoolValue::StreamedSnapshot].
/// The fixed-size checkpoint buffer is separate from the row budget.
/// The returned witness is available only after the table counts and trailer
/// have been checked. Consumers stage side effects until the walk succeeds.
pub fn scan_postgres_spool_v1(
    reader: impl Read,
    bytes: u64,
    byte_limit: u64,
    row_limit: u64,
    visit: impl FnMut(TableSpec, &[PostgresSpoolValue]) -> Result<(), PortError>,
) -> Result<BackupWitness, PortError> {
    scan_postgres_spool_v1_with_checkpoints(reader, bytes, byte_limit, row_limit, visit, |_, _| {
        Ok(())
    })
}

/// Visit consecutive checkpoint slices before their containing row. The offset
/// restarts at zero for each checkpoint. Either callback may abort the scan.
/// Consumers stage all effects until the entire spool verifies.
pub fn scan_postgres_spool_v1_with_checkpoints(
    reader: impl Read,
    bytes: u64,
    byte_limit: u64,
    row_limit: u64,
    mut visit: impl FnMut(TableSpec, &[PostgresSpoolValue]) -> Result<(), PortError>,
    mut checkpoint_chunk: impl FnMut(u64, &[u8]) -> Result<(), PortError>,
) -> Result<BackupWitness, PortError> {
    read_postgres_spool(
        reader,
        bytes,
        byte_limit,
        row_limit,
        false,
        |table, row| visit(table, row),
        |offset, bytes| checkpoint_chunk(offset, bytes),
    )
    .map(|spool| spool.witness)
}

fn verify_checkpoint(row: &[PostgresSpoolValue]) -> Result<(), PortError> {
    use PostgresSpoolValue::{Bytes, Null, StreamedSnapshot};
    let [_, _, _, _, _, expected, _, _, _, snapshot] = row else {
        return Err(DomainError::validation(ValidationReason::InvalidState).into());
    };
    let verified = match (expected, snapshot) {
        (Null, Null) => true,
        (Bytes(expected), Bytes(body)) => expected.as_slice() == blake3::hash(body).as_bytes(),
        (Bytes(expected), StreamedSnapshot(digest)) => expected.as_slice() == digest.as_bytes(),
        _ => false,
    };
    if !verified {
        return Err(DomainError::validation(ValidationReason::InvalidDigest).into());
    }
    Ok(())
}

fn read_postgres_spool(
    file: impl Read,
    total_file_len: u64,
    max_bytes: u64,
    row_bytes: u64,
    materialize: bool,
    mut visit: impl FnMut(TableSpec, &mut Vec<PostgresSpoolValue>) -> Result<(), PortError>,
    mut checkpoint_slice: impl FnMut(u64, &mut Vec<u8>) -> Result<(), PortError>,
) -> Result<DecodedPostgresSpoolV1, PortError> {
    if total_file_len > max_bytes || row_bytes == 0 {
        return Err(DomainError::validation(ValidationReason::BudgetExceeded).into());
    }
    let capacity = std::cell::Cell::new(row_bytes);
    let charge = |bytes: u64| -> Result<(), PortError> {
        let remaining = capacity
            .get()
            .checked_sub(bytes)
            .ok_or_else(|| DomainError::validation(ValidationReason::BudgetExceeded))?;
        capacity.set(remaining);
        Ok(())
    };
    if total_file_len < (POSTGRES_SPOOL_V1_MAGIC.len() as u64 + 4 + 32 + 4 + 4 + 32) {
        return Err(DomainError::validation(ValidationReason::InvalidState).into());
    }
    let body_limit = total_file_len - 32;

    struct HashingReader<R> {
        inner: R,
        hasher: blake3::Hasher,
        pos: u64,
    }

    impl<R: Read> HashingReader<R> {
        fn read_exact_body(&mut self, buf: &mut [u8], body_limit: u64) -> Result<(), PortError> {
            if self.pos.saturating_add(buf.len() as u64) > body_limit {
                return Err(DomainError::validation(ValidationReason::InvalidState).into());
            }
            self.inner
                .read_exact(buf)
                .map_err(|err| internal_not_committed("read_pg_spool_body", err.to_string()))?;
            self.hasher.update(buf);
            self.pos += buf.len() as u64;
            Ok(())
        }
    }

    let mut reader = HashingReader {
        inner: BufReader::with_capacity(STREAM_IO_BUF_BYTES, file),
        hasher: blake3::Hasher::new(),
        pos: 0,
    };

    let mut magic = [0u8; POSTGRES_SPOOL_V1_MAGIC.len()];
    reader.read_exact_body(&mut magic, body_limit)?;
    if magic != POSTGRES_SPOOL_V1_MAGIC {
        return Err(DomainError::validation(ValidationReason::InvalidState).into());
    }

    let mut u32_buf = [0u8; 4];
    reader.read_exact_body(&mut u32_buf, body_limit)?;
    let schema_version = u32::from_be_bytes(u32_buf);
    let mut checksum_buf = [0u8; 32];
    reader.read_exact_body(&mut checksum_buf, body_limit)?;
    let observed_checksum = ContentDigest::from_bytes(checksum_buf);
    let expected_tables = verified_spool_tables(schema_version, observed_checksum)?;

    reader.read_exact_body(&mut u32_buf, body_limit)?;
    let witness_len = u32::from_be_bytes(u32_buf) as usize;
    if witness_len > PG_WITNESS_BYTES {
        return Err(DomainError::validation(ValidationReason::BudgetExceeded).into());
    }
    if witness_len as u64 > body_limit.saturating_sub(reader.pos) {
        return Err(DomainError::validation(ValidationReason::InvalidState).into());
    }
    if materialize {
        charge(witness_len as u64)?;
    }
    let mut witness_bytes = vec![0u8; witness_len];
    reader.read_exact_body(&mut witness_bytes, body_limit)?;
    let witness: BackupWitness = decode_msgpack_bounded(&witness_bytes, PG_WITNESS_BYTES)?;
    drop(witness_bytes);
    check_pg_witness(&witness)?;
    if witness.schema_version != schema_version {
        return Err(DomainError::validation(ValidationReason::InvalidState).into());
    }

    reader.read_exact_body(&mut u32_buf, body_limit)?;
    let table_count = u32::from_be_bytes(u32_buf) as usize;
    if table_count != expected_tables.clone().count() {
        return Err(DomainError::validation(ValidationReason::InvalidState).into());
    }

    // Only the materializing decoder retains table descriptors. A streaming
    // reader starts a new allocation budget at each row, even across tables.
    let mut tables = if materialize {
        charge((table_count * std::mem::size_of::<DecodedPostgresSpoolTable>()) as u64)?;
        Vec::with_capacity(table_count)
    } else {
        Vec::new()
    };
    let mut u16_buf = [0u8; 2];
    let mut u64_buf = [0u8; 8];
    let mut tag_buf = [0u8; 1];

    for expected_table in expected_tables {
        reader.read_exact_body(&mut u16_buf, body_limit)?;
        let name_len = u16::from_be_bytes(u16_buf) as usize;
        if name_len != expected_table.name.len() {
            return Err(DomainError::validation(ValidationReason::InvalidState).into());
        }
        if materialize {
            charge(expected_table.name.len() as u64)?;
        }
        let mut name_bytes = vec![0u8; expected_table.name.len()];
        reader.read_exact_body(&mut name_bytes, body_limit)?;
        let table_name = String::from_utf8(name_bytes)
            .map_err(|_| DomainError::validation(ValidationReason::InvalidState))?;
        if table_name != expected_table.name {
            return Err(DomainError::validation(ValidationReason::InvalidState).into());
        }

        reader.read_exact_body(&mut u16_buf, body_limit)?;
        let col_count = u16::from_be_bytes(u16_buf) as usize;
        if col_count != expected_table.columns.len() {
            return Err(DomainError::validation(ValidationReason::InvalidState).into());
        }
        if materialize {
            for col in expected_table.columns {
                charge((std::mem::size_of::<String>() + col.name.len()) as u64)?;
            }
        }

        let pk: Vec<usize> = expected_table
            .primary_key
            .iter()
            .map(|key| {
                expected_table
                    .columns
                    .iter()
                    .position(|column| column.name == *key)
                    .expect("primary key in schema")
            })
            .collect();
        let mut last_pk = None::<Vec<PostgresSpoolValue>>;
        let mut row_count = 0_u64;
        let mut rows = Vec::new();
        loop {
            reader.read_exact_body(&mut tag_buf, body_limit)?;
            match tag_buf[0] {
                0 => break,
                1 => {
                    if !materialize {
                        capacity.set(row_bytes);
                    }
                    charge(
                        (std::mem::size_of::<Vec<PostgresSpoolValue>>()
                            + col_count * std::mem::size_of::<PostgresSpoolValue>())
                            as u64,
                    )?;
                    let mut row_vals = Vec::with_capacity(col_count);
                    for col_spec in expected_table.columns {
                        reader.read_exact_body(&mut tag_buf, body_limit)?;
                        match tag_buf[0] {
                            0 => {
                                if !col_spec.nullable {
                                    return Err(DomainError::validation(
                                        ValidationReason::InvalidState,
                                    )
                                    .into());
                                }
                                row_vals.push(PostgresSpoolValue::Null);
                            }
                            1 => match col_spec.kind {
                                LogicalColKind::Int => {
                                    reader.read_exact_body(&mut u64_buf, body_limit)?;
                                    row_vals
                                        .push(PostgresSpoolValue::Int(i64::from_be_bytes(u64_buf)));
                                }
                                LogicalColKind::Text | LogicalColKind::Bytes => {
                                    reader.read_exact_body(&mut u64_buf, body_limit)?;
                                    let total_len = u64::from_be_bytes(u64_buf);
                                    if total_len > body_limit.saturating_sub(reader.pos) {
                                        return Err(DomainError::validation(
                                            ValidationReason::InvalidState,
                                        )
                                        .into());
                                    }
                                    let checkpoint = expected_table.name == "collab_sessions"
                                        && col_spec.name == "yrs_snapshot_blob";
                                    if checkpoint && total_len > MAX_PG_SNAPSHOT_BYTES {
                                        return Err(DomainError::validation(
                                            ValidationReason::BudgetExceeded,
                                        )
                                        .into());
                                    }
                                    let streamed = !materialize && checkpoint && total_len != 0;
                                    let capacity = if streamed {
                                        total_len.min(PG_SLICE_MAX_BYTES as u64)
                                    } else {
                                        charge(total_len)?;
                                        total_len
                                    };
                                    let cap = usize::try_from(capacity).map_err(|_| {
                                        DomainError::validation(ValidationReason::BudgetExceeded)
                                    })?;
                                    let mut assembled = Vec::new();
                                    let mut hash = streamed.then(blake3::Hasher::new);
                                    let mut remaining = total_len;
                                    while remaining > 0 {
                                        reader.read_exact_body(&mut u32_buf, body_limit)?;
                                        let chunk_len = u32::from_be_bytes(u32_buf) as usize;
                                        if chunk_len == 0
                                            || chunk_len > PG_SLICE_MAX_BYTES
                                            || chunk_len as u64 > remaining
                                        {
                                            return Err(DomainError::validation(
                                                ValidationReason::InvalidState,
                                            )
                                            .into());
                                        }
                                        // Coalesce short frames so a fragmented input cannot
                                        // force a separate restore query for every byte.
                                        if streamed && assembled.len() + chunk_len > cap {
                                            let offset =
                                                total_len - remaining - assembled.len() as u64;
                                            checkpoint_slice(offset, &mut assembled)?;
                                            assembled.clear();
                                        }
                                        if assembled.capacity() == 0 {
                                            assembled.try_reserve_exact(cap).map_err(|_| {
                                                DomainError::validation(
                                                    ValidationReason::BudgetExceeded,
                                                )
                                            })?;
                                        }
                                        let prev = assembled.len();
                                        assembled.resize(prev + chunk_len, 0);
                                        reader
                                            .read_exact_body(&mut assembled[prev..], body_limit)?;
                                        if let Some(hash) = &mut hash {
                                            hash.update(&assembled[prev..]);
                                        }
                                        remaining -= chunk_len as u64;
                                    }
                                    if let Some(hash) = hash {
                                        let offset = total_len - assembled.len() as u64;
                                        checkpoint_slice(offset, &mut assembled)?;
                                        row_vals.push(PostgresSpoolValue::StreamedSnapshot(
                                            ContentDigest::from_bytes(*hash.finalize().as_bytes()),
                                        ));
                                        continue;
                                    }
                                    if col_spec.kind == LogicalColKind::Text {
                                        let s = String::from_utf8(assembled).map_err(|_| {
                                            DomainError::validation(ValidationReason::InvalidState)
                                        })?;
                                        row_vals.push(PostgresSpoolValue::Text(s));
                                    } else {
                                        row_vals.push(PostgresSpoolValue::Bytes(assembled));
                                    }
                                }
                            },
                            _ => {
                                return Err(DomainError::validation(
                                    ValidationReason::InvalidState,
                                )
                                .into());
                            }
                        }
                    }
                    if expected_table.name == "collab_sessions" {
                        verify_checkpoint(&row_vals)?;
                    }
                    let key: Vec<_> = pk.iter().map(|&index| row_vals[index].clone()).collect();
                    if last_pk.as_ref().is_some_and(|previous| previous >= &key) {
                        return Err(DomainError::validation(ValidationReason::InvalidState).into());
                    }
                    last_pk = Some(key);
                    row_count += 1;
                    visit(expected_table, &mut row_vals)?;
                    if materialize {
                        rows.push(row_vals);
                    }
                }
                _ => return Err(DomainError::validation(ValidationReason::InvalidState).into()),
            }
        }

        reader.read_exact_body(&mut u64_buf, body_limit)?;
        let declared_row_count = u64::from_be_bytes(u64_buf);
        if declared_row_count != row_count {
            return Err(DomainError::validation(ValidationReason::InvalidState).into());
        }

        if materialize {
            tables.push(DecodedPostgresSpoolTable {
                name: table_name,
                columns: expected_table
                    .columns
                    .iter()
                    .map(|c| c.name.to_owned())
                    .collect(),
                rows,
            });
        }
    }

    if reader.pos != body_limit {
        return Err(DomainError::validation(ValidationReason::InvalidState).into());
    }

    let mut trailer = [0u8; 32];
    reader
        .inner
        .read_exact(&mut trailer)
        .map_err(|err| internal_not_committed("read_pg_spool_trailer", err.to_string()))?;
    let expected_body_digest = *reader.hasher.finalize().as_bytes();
    if trailer != expected_body_digest {
        return Err(DomainError::validation(ValidationReason::InvalidDigest).into());
    }

    Ok(DecodedPostgresSpoolV1 {
        schema_version,
        manifest_checksum: observed_checksum,
        witness,
        tables,
    })
}

// ============================================================================
// Core `BackupParticipantPort` phase handles and `Drop` guarantees
// ============================================================================

enum PreparedBackendDriver {
    Sqlite(SqliteBackupWorkerHandle),
    Postgres(PgPreparedSource),
}

impl PreparedBackendDriver {
    async fn abort(self) -> Result<(), PortError> {
        match self {
            Self::Sqlite(mut worker) => {
                worker.abort_and_join().await;
                Ok(())
            }
            Self::Postgres(mut pg) => {
                let barrier = if let Some(mut barrier) = pg.barrier.take() {
                    rollback_backup_connection(&mut barrier, "pg_backup_barrier_close").await
                } else {
                    Ok(())
                };
                barrier.and(pg.abort_cleanly().await)
            }
        }
    }

    fn detach_abort_cleanup(&mut self, inner: &CanonicalInner) {
        match self {
            Self::Sqlite(w) => w.detach_abort_cleanup(inner),
            Self::Postgres(pg) => pg.detach_abort_cleanup(inner),
        }
    }
}

struct CanonicalPreparedBackup {
    store: CanonicalStore,
    backup_id: BackupId,
    artifact_id: ArtifactId,
    prepare_budget: BackupBudget,
    caller_cancel: Cancellation,
    prepared_at: Instant,
    spool_dir: PathBuf,
    artifact_lease: Option<ArtifactLease>,
    driver: Option<PreparedBackendDriver>,
    held_histories: Option<(HoldProof, Vec<ChangeCursor>)>,
    failed_pause: Option<tokio::task::JoinHandle<Result<(), PortError>>>,
}

impl Drop for CanonicalPreparedBackup {
    fn drop(&mut self) {
        if let Some(mut drv) = self.driver.take() {
            drv.detach_abort_cleanup(&self.store.inner);
        }
    }
}

#[derive(Clone)]
struct HoldProof {
    generation: ArtifactId,
    owner: Arc<tokio::sync::Mutex<Option<HoldOwnership>>>,
    release: Cancellation,
    copying: Arc<tokio::sync::RwLock<()>>,
}

impl HoldProof {
    async fn verify(&self) -> Result<(), PortError> {
        tokio::time::timeout(BACKUP_CLEANUP_GRACE, async {
            let mut guard = self.owner.lock().await;
            let owner = guard
                .as_mut()
                .ok_or_else(|| DomainError::validation(ValidationReason::InvalidState))?;
            owner.verify().await
        })
        .await
        .map_err(|_| {
            unavailable_retryable(
                "backup_hold_verify_timeout",
                "backup hold verification timed out",
                Duration::from_millis(50),
            )
        })?
    }
}

struct CanonicalBackupHold {
    witness: BackupWitness,
    proof: HoldProof,
    finished: tokio::sync::oneshot::Receiver<Result<(), PortError>>,
}

impl Drop for CanonicalBackupHold {
    fn drop(&mut self) {
        self.proof.release.cancel();
    }
}

impl BackupHold for CanonicalBackupHold {
    fn witness(&self) -> &BackupWitness {
        &self.witness
    }

    fn release(mut self: Box<Self>) -> PortFuture<'static, ()> {
        self.proof.release.cancel();
        Box::pin(async move {
            (&mut self.finished)
                .await
                .map_err(|err| internal_not_committed("backup_release_owner", err.to_string()))?
        })
    }
}

struct PauseLocks {
    local: Option<WriterSafePointGuard>,
    database: Option<PgConnection>,
}

impl PauseLocks {
    async fn release(self) -> Result<(), PortError> {
        if let Some(mut conn) = self.database {
            rollback_backup_connection(&mut conn, "pg_resume_backup").await?;
        }
        drop(self.local);
        Ok(())
    }
}

struct CanonicalPausedBackup {
    store: CanonicalStore,
    backup_id: BackupId,
    artifact_id: ArtifactId,
    prepare_budget: BackupBudget,
    caller_cancel: Cancellation,
    prepared_at: Instant,
    spool_dir: PathBuf,
    artifact_lease: Option<ArtifactLease>,
    locks: Arc<std::sync::Mutex<Option<PauseLocks>>>,
    watchdog: Option<tokio::task::JoinHandle<Result<(), PortError>>>,
    held_histories: Option<(HoldProof, Vec<ChangeCursor>)>,
    unpinned_driver: Option<PreparedBackendDriver>,
    rejected_snapshot: Option<Box<CanonicalBackupSnapshot>>,
    pin_failed: Cancellation,
}

impl CanonicalPausedBackup {
    fn validate_cut(&self, witness: &BackupWitness) -> Result<(), PortError> {
        if self.locks.lock().expect("backup pause").is_none() {
            return Err(DomainError::validation(ValidationReason::BudgetExceeded).into());
        }
        if let Some((proof, histories)) = &self.held_histories {
            let held = histories.iter().map(|cursor| &cursor.scope);
            let pinned = witness.histories.iter().map(|cursor| &cursor.scope);
            if proof.release.is_cancelled() || !held.eq(pinned) {
                return Err(unavailable_retryable(
                    "backup_hold_scope_changed",
                    "Space membership changed since the CAS hold",
                    Duration::from_millis(10),
                ));
            }
        }
        Ok(())
    }
}

impl Drop for CanonicalPausedBackup {
    fn drop(&mut self) {
        let locks = self.locks.lock().expect("backup pause").take();
        if let Some(watchdog) = self.watchdog.take() {
            if locks.is_some() {
                watchdog.abort();
            } else {
                register_cleanup_task(
                    &self.store.inner,
                    self.store.inner.backup_executor.spawn(async move {
                        let _ = watchdog.await;
                    }),
                );
            }
        }
        if let Some(mut drv) = self.unpinned_driver.take() {
            drv.detach_abort_cleanup(&self.store.inner);
        }
    }
}

impl CanonicalPausedBackup {
    fn open_once(&mut self) -> PortFuture<'_, Box<dyn BackupSnapshot>> {
        Box::pin(async move {
            if self.locks.lock().expect("backup pause").is_none() {
                return Err(internal_not_committed(
                    "backup_pause_already_resumed",
                    "open_cut called after writer pause was released",
                ));
            }
            let remaining = self
                .prepare_budget
                .deadline
                .saturating_sub(self.prepared_at.elapsed());
            if remaining.is_zero() {
                return Err(DomainError::validation(ValidationReason::BudgetExceeded).into());
            }
            let drv = self
                .unpinned_driver
                .take()
                .ok_or_else(|| DomainError::validation(ValidationReason::InvalidState))?;

            let expected_inst = self.store.inner.config.installation_id.clone();
            let (witness, state) = match drv {
                PreparedBackendDriver::Sqlite(worker) => {
                    let result = wait_for_phase(
                        remaining,
                        &self.caller_cancel,
                        &self.store.inner.backup_shutdown,
                        async {
                            let wal = self.store.inner.wal_coord.get().ok_or_else(|| {
                                internal_not_committed(
                                    "sqlite_wal_coord_missing",
                                    "SqliteWalCoordinator missing on SQLite store",
                                )
                            })?;
                            let BackupRetentionBudget::SqliteWal { max_pinned_bytes } =
                                self.prepare_budget.retention
                            else {
                                return Err(DomainError::validation(
                                    ValidationReason::ScopeMismatch,
                                )
                                .into());
                            };
                            let wal_pin = wal.register_backup_pin(max_pinned_bytes);

                            let tx = worker.cmd_tx.as_ref().ok_or_else(|| {
                                internal_not_committed(
                                    "sqlite_backup_channel_closed",
                                    "SQLite backup worker channel closed",
                                )
                            })?;
                            let (reply_tx, reply_rx) = tokio::sync::oneshot::channel();
                            let abort_flag = Arc::clone(&wal_pin.abort_flag);
                            let abort_notify = Arc::clone(&wal_pin.abort_notify);
                            tx.send(SqliteWorkerCmd::OpenCut {
                                wal_pin,
                                remaining,
                                shutdown: self.store.inner.backup_shutdown.clone(),
                                expected_installation: expected_inst,
                                reply: reply_tx,
                            })
                            .map_err(|err| {
                                internal_not_committed(
                                    "sqlite_backup_send_open_cut",
                                    err.to_string(),
                                )
                            })?;

                            let witness = reply_rx.await.map_err(|err| {
                                internal_not_committed(
                                    "sqlite_backup_open_cut_eof",
                                    err.to_string(),
                                )
                            })??;
                            Ok((witness, abort_flag, abort_notify))
                        },
                    )
                    .await;
                    let (witness, abort_flag, abort_notify) = match result {
                        Ok(cut) => cut,
                        Err(error) => {
                            self.unpinned_driver = Some(PreparedBackendDriver::Sqlite(worker));
                            return Err(error);
                        }
                    };
                    (
                        witness,
                        PinnedSnapshotDriver::Sqlite {
                            worker,
                            abort_flag,
                            abort_notify,
                        },
                    )
                }
                PreparedBackendDriver::Postgres(mut pg) => {
                    let BackupRetentionBudget::PostgresSnapshot { max_age } =
                        self.prepare_budget.retention
                    else {
                        self.unpinned_driver = Some(PreparedBackendDriver::Postgres(pg));
                        return Err(DomainError::validation(ValidationReason::ScopeMismatch).into());
                    };
                    let remaining = remaining.min(max_age);
                    pg.pinned_at = Some(Instant::now());
                    let pin_res = wait_for_phase(
                        remaining,
                        &self.caller_cancel,
                        &self.store.inner.backup_shutdown,
                        async {
                            let conn = pg.source.as_mut().ok_or_else(|| {
                                internal_not_committed(
                                    "pg_backup_conn_missing",
                                    "PostgreSQL backup connection missing",
                                )
                            })?;
                            let hold = &self.held_histories.as_ref().expect("pause owns hold").0;
                            let (witness, ()) = tokio::try_join!(
                                pin_and_read_pg_witness(&mut *conn, &expected_inst, remaining),
                                hold.verify()
                            )?;
                            Ok(witness)
                        },
                    )
                    .await;
                    let witness = match pin_res {
                        Ok(w) => w,
                        Err(err) => {
                            self.unpinned_driver = Some(PreparedBackendDriver::Postgres(pg));
                            return Err(err);
                        }
                    };

                    (witness, PinnedSnapshotDriver::Postgres(pg))
                }
            };
            let snapshot = CanonicalBackupSnapshot {
                store: self.store.clone(),
                backup_id: self.backup_id.clone(),
                artifact_id: self.artifact_id.clone(),
                prepare_budget: self.prepare_budget,
                caller_cancel: self.caller_cancel.clone(),
                prepared_at: self.prepared_at,
                spool_dir: self.spool_dir.clone(),
                artifact_lease: self.artifact_lease.take(),
                witness: Arc::new(witness),
                cleanup_failure: None,
                hold: self
                    .held_histories
                    .as_ref()
                    .expect("pause owns hold")
                    .0
                    .clone(),
                state: Some(state),
            };
            if let Err(error) = self.validate_cut(&snapshot.witness) {
                self.rejected_snapshot = Some(Box::new(snapshot));
                return Err(error);
            }
            let snapshot = phase::Snapshot::new(snapshot).map_err(|snapshot| {
                self.rejected_snapshot = Some(snapshot);
                phase::closed()
            })?;
            Ok(Box::new(snapshot) as Box<dyn BackupSnapshot>)
        })
    }
}

impl PausedBackup for CanonicalPausedBackup {
    fn open_cut(&mut self) -> PortFuture<'_, Box<dyn BackupSnapshot>> {
        Box::pin(async move {
            if self.pin_failed.is_cancelled() || self.unpinned_driver.is_none() {
                return Err(DomainError::validation(ValidationReason::InvalidState).into());
            }
            let result = self.open_once().await;
            if result.is_err() {
                // Release even if the caller stops polling. The pause retains
                // the source so resume can acknowledge its eventual cleanup.
                self.pin_failed.cancel();
            }
            result
        })
    }

    fn resume(mut self: Box<Self>) -> PortFuture<'static, ()> {
        Box::pin(async move {
            let locks = self.locks.lock().expect("backup pause").take();
            let watchdog = self.watchdog.take().expect("backup pause watchdog");
            let unpinned = self.unpinned_driver.take();
            let result = if let Some(locks) = locks {
                watchdog.abort();
                locks.release().await
            } else {
                watchdog
                    .await
                    .map_err(|err| internal_not_committed("backup_pause_watchdog", err.to_string()))
                    .flatten()
            };
            let source = match unpinned {
                Some(PreparedBackendDriver::Postgres(mut pg)) if pg.pinned_at.is_some() => {
                    pg.cancel_and_close().await
                }
                Some(drv) => drv.abort().await,
                None => Ok(()),
            };
            let rejected = match self.rejected_snapshot.take() {
                Some(snapshot) => snapshot.close().await,
                None => Ok(()),
            };
            result
                .and(source)
                .and(rejected)
                .and(ArtifactLease::discard(self.artifact_lease.take()).await)
        })
    }
}

enum PinnedSnapshotDriver {
    Sqlite {
        worker: SqliteBackupWorkerHandle,
        abort_flag: Arc<AtomicBool>,
        abort_notify: Arc<tokio::sync::Notify>,
    },
    Postgres(PgPreparedSource),
}

struct CanonicalBackupSnapshot {
    store: CanonicalStore,
    backup_id: BackupId,
    artifact_id: ArtifactId,
    prepare_budget: BackupBudget,
    caller_cancel: Cancellation,
    prepared_at: Instant,
    spool_dir: PathBuf,
    artifact_lease: Option<ArtifactLease>,
    witness: Arc<BackupWitness>,
    hold: HoldProof,
    state: Option<PinnedSnapshotDriver>,
    cleanup_failure: Option<PortError>,
}

pub(crate) struct CancelOnDrop(pub(crate) Cancellation);
impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        self.0.cancel();
    }
}

impl Drop for CanonicalBackupSnapshot {
    fn drop(&mut self) {
        if let Some(st) = self.state.take() {
            match st {
                PinnedSnapshotDriver::Sqlite { mut worker, .. } => {
                    worker.detach_abort_cleanup(&self.store.inner);
                }
                PinnedSnapshotDriver::Postgres(mut pg) => {
                    pg.detach_abort_cleanup(&self.store.inner);
                }
            }
        }
    }
}

#[derive(Clone, Copy)]
pub(super) enum SpoolRetention {
    Durable,
    Temporary,
}

pub(super) struct CapturedSpool {
    receipt: BackupSpool,
    path: PathBuf,
    lease: ArtifactLease,
}

struct TemporaryArtifact(ArtifactLease);

impl Drop for TemporaryArtifact {
    fn drop(&mut self) {
        let _ = self.0.remove_temporary();
    }
}

impl CapturedSpool {
    pub(super) fn accept(self) -> Result<BackupSpool, PortError> {
        self.lease.accepted()?;
        Ok(self.receipt)
    }

    pub(super) fn temporary(self) -> TemporaryBackupSpool {
        TemporaryBackupSpool::new(self.receipt, self.path, TemporaryArtifact(self.lease))
    }

    pub(super) async fn discard(self) -> Result<(), PortError> {
        self.lease.reconcile_pending().await
    }
}

impl CanonicalBackupSnapshot {
    fn run_spool(
        &mut self,
        budget: BackupBudget,
        cancellation: Cancellation,
        retention: SpoolRetention,
    ) -> PortFuture<'_, (BackupSpool, PathBuf)> {
        Box::pin(async move {
            if cancellation.is_cancelled() {
                if let Some(st) = self.state.take() {
                    self.cleanup_failure = abort_pinned_driver(st).await.err();
                }
                return Err(cancelled_not_committed(
                    "backup_spool_cancelled_pre_start",
                    "backup spool cancelled before start",
                ));
            }
            let Some(pinned) = self.state.take() else {
                return Err(DomainError::validation(ValidationReason::InvalidState).into());
            };
            let remaining_budget =
                tighten_budget(self.prepare_budget, budget).and_then(|mut limit| {
                    limit.deadline = limit.deadline.saturating_sub(self.prepared_at.elapsed());
                    validate_backup_budget(limit)?;
                    Ok(limit)
                });
            let eff_budget = match remaining_budget {
                Ok(limit) => limit,
                Err(err) => {
                    self.cleanup_failure = abort_pinned_driver(pinned).await.err();
                    return Err(err);
                }
            };
            let deadline =
                crate::runtime::deadline_after(tokio::time::Instant::now(), eff_budget.deadline);

            let Some(lease) = self.artifact_lease.as_mut() else {
                self.cleanup_failure = abort_pinned_driver(pinned).await.err();
                return Err(DomainError::validation(ValidationReason::InvalidState).into());
            };
            lease.begin_publication();
            #[cfg(feature = "test-support")]
            let step_delay_us = self.store.inner.backup_step_delay_us.load(Ordering::SeqCst);
            #[cfg(not(feature = "test-support"))]
            let step_delay_us = 0u64;

            let (encoding, rel_name, bytes, digest, stats) = match pinned {
                PinnedSnapshotDriver::Sqlite {
                    mut worker,
                    abort_flag,
                    abort_notify,
                } => {
                    let rel_name = format!(
                        "{}.{}",
                        self.artifact_id.as_str(),
                        BackupArtifactEncoding::SqliteSnapshotV1.extension()
                    );
                    let final_path = self.spool_dir.join(&rel_name);

                    let cancel_bridge_stop = Arc::new(AtomicBool::new(false));
                    let cancel_bridge_stop_cl = Arc::clone(&cancel_bridge_stop);
                    let worker_cancel_cl = Arc::clone(&worker.cancel_flag);
                    let interrupt_cl = Arc::clone(&worker.interrupt_handle);
                    if abort_flag.load(Ordering::Acquire) {
                        worker.abort_and_join().await;
                        return Err(
                            DomainError::validation(ValidationReason::BudgetExceeded).into()
                        );
                    }
                    let abort_flag_cl = Arc::clone(&abort_flag);
                    let abort_notify_cl = abort_notify;
                    let caller_cancel_cl = cancellation.clone();

                    let watcher = tokio::spawn(async move {
                        loop {
                            let abort_notified = abort_notify_cl.notified();
                            tokio::pin!(abort_notified);
                            abort_notified.as_mut().enable();
                            if cancel_bridge_stop_cl.load(Ordering::SeqCst) {
                                break;
                            }
                            if abort_flag_cl.load(Ordering::Acquire) {
                                interrupt_cl.interrupt();
                                break;
                            }
                            if caller_cancel_cl.is_cancelled() {
                                worker_cancel_cl.store(true, Ordering::SeqCst);
                                interrupt_cl.interrupt();
                                break;
                            }
                            tokio::select! {
                                _ = abort_notified => {
                                    interrupt_cl.interrupt();
                                    break;
                                }
                                _ = tokio::time::sleep(Duration::from_millis(5)) => {}
                            }
                        }
                    });

                    let _stop_on_drop = AbortBackupWatcher(watcher.abort_handle());
                    let (reply_tx, reply_rx) = tokio::sync::oneshot::channel();
                    let send_res = worker
                        .cmd_tx
                        .as_ref()
                        .ok_or_else(|| {
                            internal_not_committed(
                                "sqlite_backup_tx_missing",
                                "SQLite backup channel missing",
                            )
                        })
                        .and_then(|tx| {
                            tx.send(SqliteWorkerCmd::Spool {
                                budget: eff_budget,
                                expected_witness: self.witness.clone(),
                                final_path,
                                step_delay_us,
                                reply: reply_tx,
                            })
                            .map_err(|err| {
                                internal_not_committed("sqlite_backup_send_spool", err.to_string())
                            })
                        });

                    if let Err(err) = send_res {
                        cancel_bridge_stop.store(true, Ordering::SeqCst);
                        let _ = watcher.await;
                        worker.abort_and_join().await;
                        if abort_flag.load(Ordering::Acquire) {
                            return Err(
                                DomainError::validation(ValidationReason::BudgetExceeded).into()
                            );
                        }
                        return Err(err);
                    }

                    let outcome = reply_rx.await;
                    cancel_bridge_stop.store(true, Ordering::SeqCst);
                    let _ = watcher.await;

                    // Join the owner thread so all SQLite handles are guaranteed closed before return.
                    worker.cmd_tx.take();
                    if let Some(jh) = worker.join_handle.take() {
                        let _ = tokio::task::spawn_blocking(move || {
                            let _ = jh.join();
                        })
                        .await;
                    }

                    // Preserve worker errors. A successful copy can still have
                    // raced a coordinator abort before the pin was released.
                    // The artifact lease removes any unaccepted file.
                    let ok = outcome.map_err(|err| {
                        internal_not_committed("sqlite_backup_spool_eof", err.to_string())
                    })??;
                    if abort_flag.load(Ordering::Acquire) {
                        return Err(
                            DomainError::validation(ValidationReason::BudgetExceeded).into()
                        );
                    }
                    (
                        BackupArtifactEncoding::SqliteSnapshotV1,
                        rel_name,
                        ok.bytes,
                        ok.digest,
                        ok.stats,
                    )
                }
                PinnedSnapshotDriver::Postgres(pg) => {
                    let encoding = BackupArtifactEncoding::PostgresSpoolV1;
                    let rel_name =
                        format!("{}.{}", self.artifact_id.as_str(), encoding.extension());
                    let final_path = self.spool_dir.join(&rel_name);
                    let witness = self.witness.clone();
                    let cancel = cancellation.clone();
                    let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
                    let admission = match (pg.pinned_at, eff_budget.retention) {
                        (Some(pin), BackupRetentionBudget::PostgresSnapshot { max_age }) => {
                            remaining.min(max_age.saturating_sub(pin.elapsed()))
                        }
                        _ => remaining,
                    };
                    let mut pending = Some(pg);
                    let streamed = phase::on_file_worker(
                        admission,
                        &cancellation,
                        &self.store.inner.backup_shutdown,
                        || {
                            let mut pg = pending.take().expect("pinned PostgreSQL source");
                            async move {
                                let mut budget = eff_budget;
                                budget.deadline =
                                    deadline.saturating_duration_since(tokio::time::Instant::now());
                                let result = stream_postgres_spool_v1(
                                    &mut pg,
                                    &witness,
                                    budget,
                                    &cancel,
                                    &final_path,
                                    step_delay_us,
                                )
                                .await;
                                // Early setup failures can precede the stream's rollback.
                                let closed = pg.abort_cleanly().await;
                                if result.is_err() || closed.is_err() {
                                    let _ = fs::remove_file(&final_path);
                                }
                                (result, closed)
                            }
                        },
                    )
                    .await;
                    let (result, closed) = match streamed {
                        Ok(outcome) => outcome,
                        Err(error) => {
                            self.cleanup_failure = match pending {
                                Some(mut pg) => pg.abort_cleanly().await.err(),
                                None => Some(error.clone()),
                            };
                            return Err(error);
                        }
                    };
                    self.cleanup_failure = closed.as_ref().err().cloned();
                    let (bytes, digest, stats) = result?;
                    closed?;
                    (encoding, rel_name, bytes, digest, stats)
                }
            };

            *self
                .store
                .inner
                .last_backup_memory_stats
                .lock()
                .expect("backup memory stats mutex") = Some(stats);

            if cancellation.is_cancelled() {
                return Err(cancelled_not_committed(
                    "backup_cancelled_before_publish",
                    "spool cancelled",
                ));
            }
            let write_budget = HoldWriteBudget {
                deadline,
                cancellation: Some(cancellation),
            };
            if matches!(retention, SpoolRetention::Durable) {
                lease.offer_durable()?;
                persist_backup_artifact_ready(
                    &self.store,
                    &self.artifact_id,
                    &self.backup_id,
                    &self.hold,
                    encoding,
                    &lease.key(&rel_name),
                    bytes,
                    digest,
                    &self.witness,
                    write_budget,
                )
                .await?;
            } else {
                write_budget.admit(self.hold.verify()).await??;
            }

            let receipt = BackupSpool {
                kind: match encoding {
                    BackupArtifactEncoding::SqliteSnapshotV1 => {
                        BackupArtifactKind::SqliteSnapshotV1
                    }
                    BackupArtifactEncoding::PostgresSpoolV1 => BackupArtifactKind::PostgresSpoolV1,
                },
                artifact: self.artifact_id.clone(),
                bytes,
                digest,
                witness: self.witness.as_ref().clone(),
            };
            Ok((receipt, self.spool_dir.join(rel_name)))
        })
    }
}

impl CanonicalBackupSnapshot {
    pub(super) fn spool(
        &mut self,
        budget: BackupBudget,
        cancellation: Cancellation,
        retention: SpoolRetention,
    ) -> PortFuture<'_, CapturedSpool> {
        Box::pin(async move {
            let hold = self.hold.clone();
            let owner_cancel = cancellation.child();
            hold.release.link_child(&owner_cancel);
            self.caller_cancel.link_child(&owner_cancel);
            self.store.inner.backup_shutdown.link_child(&owner_cancel);
            let copy_guard = hold.copying.read().await;
            let verified = tokio::select! {
                biased;
                () = owner_cancel.cancelled() => Err(cancelled_not_committed(
                    "backup_spool_cancelled",
                    "backup spool cancelled before verification",
                )),
                result = hold.verify() => result,
            };
            let result = if let Err(error) = verified {
                if let Some(source) = self.state.take() {
                    self.cleanup_failure = abort_pinned_driver(source).await.err();
                }
                Err(error)
            } else {
                // Settle native and database work even if the caller cancelled.
                self.run_spool(budget, owner_cancel, retention).await
            };
            drop(copy_guard);
            let lease = self.artifact_lease.take();
            match result {
                Ok((receipt, path)) => Ok(CapturedSpool {
                    receipt,
                    path,
                    lease: lease.expect("finished copy owns a spool lease"),
                }),
                Err(error) => {
                    if let Err(cleanup) = ArtifactLease::discard(lease).await {
                        self.cleanup_failure.get_or_insert(cleanup);
                    }
                    Err(error)
                }
            }
        })
    }

    pub(super) fn close(mut self: Box<Self>) -> PortFuture<'static, ()> {
        Box::pin(async move {
            let source = match self.state.take() {
                Some(st) => abort_pinned_driver(st).await,
                None => Ok(()),
            };
            self.cleanup_failure
                .take()
                .map_or(Ok(()), Err)
                .and(source)
                .and(ArtifactLease::discard(self.artifact_lease.take()).await)
        })
    }
}

async fn abort_pinned_driver(st: PinnedSnapshotDriver) -> Result<(), PortError> {
    match st {
        PinnedSnapshotDriver::Sqlite { mut worker, .. } => {
            worker.abort_and_join().await;
            Ok(())
        }
        PinnedSnapshotDriver::Postgres(mut pg) => pg.abort_cleanly().await,
    }
}

async fn open_cas_hold(
    store: CanonicalStore,
    backup_id: BackupId,
    scope: Option<HistoryScope>,
    caller: Cancellation,
    deadline: tokio::time::Instant,
) -> Result<CanonicalBackupHold, PortError> {
    let abandoned = Cancellation::default();
    let _cancel_on_drop = CancelOnDrop(abandoned.clone());
    let worker = store.inner.backup_executor.clone().spawn(async move {
        // Shutdown drains all acquisition workers before closing cleanup admission.
        let _hold_worker = tokio::select! {
            biased;
            () = store.inner.backup_shutdown.cancelled() => {
                return Err(cancelled_not_committed("backup_shutdown", "backup shutting down"));
            }
            guard = store.inner.backup_hold_workers.clone().read_owned() => guard,
        };
        let generation = mint_artifact_id()?;
        let cancellation = caller.child();
        abandoned.link_child(&cancellation);
        store.inner.backup_shutdown.link_child(&cancellation);
        let budget = HoldWriteBudget {
            deadline,
            cancellation: Some(cancellation),
        };
        let stop = async {
            tokio::select! {
                () = tokio::time::sleep_until(deadline) =>
                    DomainError::validation(ValidationReason::BudgetExceeded).into(),
                () = caller.cancelled() => cancelled_not_committed("backup_cancelled", "backup cancelled"),
                () = abandoned.cancelled() => cancelled_not_committed("backup_hold_abandoned", "hold acquisition dropped"),
                () = store.inner.backup_shutdown.cancelled() => cancelled_not_committed("backup_shutdown", "backup shutting down"),
            }
        };
        let (owner, witness) = acquire_owned_hold(&store, &backup_id, &generation, scope.as_ref(), budget, stop).await?;
        let held_count = witness.histories.len() as u64;
        let (done, finished) = tokio::sync::oneshot::channel();
        let proof = HoldProof {
            generation,
            owner: Arc::new(tokio::sync::Mutex::new(Some(owner))),
            release: Cancellation::default(),
            copying: Default::default(),
        };
        let hold = CanonicalBackupHold {
            witness,
            proof: proof.clone(),
            finished,
        };
        let inner = Arc::clone(&store.inner);
        let cleanup = inner.backup_executor.spawn(async move {
            tokio::select! {
                () = proof.release.cancelled() => {},
                () = store.inner.backup_shutdown.cancelled() => {},
            }
            proof.release.cancel();
            let drained = proof.copying.write().await;
            let mut owner = proof.owner.lock().await.take().expect("hold owns session");
            let result = delete_backup_hold_rows(
                &store,
                &mut owner,
                &backup_id,
                &proof.generation,
                Some(held_count),
            )
            .await;
            drop(drained);
            if result.is_err() && matches!(owner, HoldOwnership::Local(..)) {
                let _ = done.send(result);
                retry_local_hold_release(&store, &mut owner, &backup_id, &proof.generation).await;
            } else {
                drop(owner);
                let _ = done.send(result);
            }
        });
        register_cleanup_task(&inner, cleanup);
        Ok::<_, PortError>(hold)
    });
    worker
        .await
        .map_err(|err| internal_not_committed("backup_hold_worker", err.to_string()))?
}

impl CanonicalStore {
    pub async fn reap_abandoned_backup_holds(
        &self,
        budget: &CallBudget,
        after: String,
    ) -> Result<Option<String>, PortError> {
        ownership::reap_abandoned_holds(self, budget, after).await
    }

    /// Retain physical CAS publications for one Space while an export runs.
    pub(crate) async fn export_cas_hold(
        &self,
        scope: HistoryScope,
        budget: &CallBudget,
        id: BackupId,
    ) -> Result<Box<dyn BackupHold>, PortError> {
        let deadline =
            crate::runtime::deadline_after(tokio::time::Instant::now(), budget.remaining);
        let hold = open_cas_hold(
            self.clone(),
            id,
            Some(scope),
            budget.cancellation.clone(),
            deadline,
        )
        .await?;
        Ok(Box::new(hold))
    }
}

impl CanonicalPreparedBackup {
    fn abort(mut self: Box<Self>) -> PortFuture<'static, ()> {
        Box::pin(async move {
            let source = match self.driver.take() {
                Some(driver) => driver.abort().await,
                None => Ok(()),
            };
            let pause = match self.failed_pause.take() {
                Some(cleanup) => cleanup
                    .await
                    .map_err(|error| {
                        internal_not_committed("backup_failed_pause_cleanup", error.to_string())
                    })
                    .flatten(),
                None => Ok(()),
            };
            pause
                .and(source)
                .and(ArtifactLease::discard(self.artifact_lease.take()).await)
        })
    }

    fn acquire_hold(&mut self) -> PortFuture<'_, Box<dyn BackupHold>> {
        Box::pin(async move {
            if self.driver.is_none() {
                return Err(DomainError::validation(ValidationReason::InvalidState).into());
            }
            if self.held_histories.is_some() {
                return Err(DomainError::validation(ValidationReason::InvalidState).into());
            }
            let hold = open_cas_hold(
                self.store.clone(),
                self.backup_id.clone(),
                None,
                self.caller_cancel.clone(),
                tokio::time::Instant::now()
                    + self
                        .prepare_budget
                        .deadline
                        .saturating_sub(self.prepared_at.elapsed()),
            )
            .await?;
            self.held_histories = Some((hold.proof.clone(), hold.witness.histories.clone()));
            Ok(Box::new(hold) as Box<dyn BackupHold>)
        })
    }

    fn pause_owned(&mut self) -> PortFuture<'_, CanonicalPausedBackup> {
        Box::pin(async move {
            let (hold, _) = self
                .held_histories
                .as_ref()
                .ok_or_else(|| DomainError::validation(ValidationReason::InvalidState))?;
            let hold_release = hold.release.clone();
            if hold_release.is_cancelled() {
                return Err(DomainError::validation(ValidationReason::InvalidState).into());
            }

            let mut drv = self
                .driver
                .take()
                .ok_or_else(|| DomainError::validation(ValidationReason::InvalidState))?;

            let remaining = self
                .prepare_budget
                .deadline
                .saturating_sub(self.prepared_at.elapsed());
            let mut waiting_on_barrier = false;
            let result = wait_for_phase(
                remaining,
                &self.caller_cancel,
                &self.store.inner.backup_shutdown,
                async {
                    let guard = self.store.inner.writer_safe_point().await?;
                    let barrier = match &mut drv {
                        PreparedBackendDriver::Postgres(pg) => pg.barrier.as_mut(),
                        PreparedBackendDriver::Sqlite(_) => None,
                    };
                    if let Some(conn) = barrier {
                        waiting_on_barrier = true;
                        sqlx::query(PG_BACKUP_BARRIER_SQL)
                            .bind(true)
                            .execute(conn)
                            .await
                            .map_err(|err| {
                                internal_not_committed("pg_backup_barrier", err.to_string())
                            })?;
                    }
                    Ok::<_, PortError>(guard)
                },
            )
            .await;
            let safe_point = match result {
                Ok(value) => value,
                Err(error) => {
                    // Let the coordinator resume Control immediately. The
                    // preparation must acknowledge this cleanup on abort.
                    self.failed_pause = Some(self.store.inner.backup_executor.spawn(async move {
                        if let PreparedBackendDriver::Postgres(pg) = &drv
                            && waiting_on_barrier
                        {
                            pg.cancel_backend(pg.barrier_pid).await;
                        }
                        drv.abort().await
                    }));
                    return Err(error);
                }
            };
            let pg_barrier = match &mut drv {
                PreparedBackendDriver::Postgres(pg) => pg.barrier.take(),
                PreparedBackendDriver::Sqlite(_) => None,
            };

            let locks = Arc::new(std::sync::Mutex::new(Some(PauseLocks {
                local: Some(safe_point),
                database: pg_barrier,
            })));
            let weak = Arc::downgrade(&locks);
            let lifetime = self
                .prepare_budget
                .deadline
                .saturating_sub(self.prepared_at.elapsed());
            let shutdown = self.store.inner.backup_shutdown.clone();
            let cancel = self.caller_cancel.clone();
            let pin_failed = Cancellation::default();
            let failed = pin_failed.clone();
            let watchdog = self.store.inner.backup_executor.spawn(async move {
                let expired = tokio::select! {
                    biased;
                    () = failed.cancelled() => false,
                    () = tokio::time::sleep(lifetime) => true,
                    () = cancel.cancelled() => true,
                    () = shutdown.cancelled() => true,
                    () = hold_release.cancelled() => true,
                };
                let locks = weak
                    .upgrade()
                    .and_then(|locks| locks.lock().expect("backup pause").take());
                if let Some(mut locks) = locks {
                    drop(locks.local.take());
                    locks.release().await?;
                    if expired {
                        return Err(
                            DomainError::validation(ValidationReason::BudgetExceeded).into()
                        );
                    }
                }
                Ok(())
            });
            Ok(CanonicalPausedBackup {
                store: self.store.clone(),
                backup_id: self.backup_id.clone(),
                artifact_id: self.artifact_id.clone(),
                prepare_budget: self.prepare_budget,
                caller_cancel: self.caller_cancel.clone(),
                prepared_at: self.prepared_at,
                spool_dir: self.spool_dir.clone(),
                artifact_lease: self.artifact_lease.take(),
                locks,
                watchdog: Some(watchdog),
                held_histories: self.held_histories.take(),
                unpinned_driver: Some(drv),
                rejected_snapshot: None,
                pin_failed,
            })
        })
    }
}

impl CanonicalStore {
    async fn prepare_source(
        &self,
        ctx: MaintenanceContext,
        backup: BackupId,
        budget: BackupBudget,
    ) -> Result<CanonicalPreparedBackup, PortError> {
        let store = self.clone();
        ctx.authority.require(ServicePurpose::Backup)?;
        if ctx.budget.cancellation.is_cancelled() {
            return Err(cancelled_not_committed(
                "backup_prepare_cancelled",
                "backup prepare cancelled",
            ));
        }
        if ctx.budget.remaining.is_zero() {
            return Err(deadline_not_committed(
                "backup_prepare_zero_budget",
                "backup prepare call budget expired",
            ));
        }
        let prepared_at = Instant::now();
        let mut budget = tighten_budget(store.default_backup_budget(), budget)?;
        budget.deadline = budget.deadline.min(ctx.budget.remaining);
        match (&store.inner.sql, budget.retention) {
            (SqlDriverState::Sqlite { .. }, BackupRetentionBudget::SqliteWal { .. })
            | (SqlDriverState::Postgres { .. }, BackupRetentionBudget::PostgresSnapshot { .. }) => {
            }
            _ => return Err(DomainError::validation(ValidationReason::ScopeMismatch).into()),
        }
        store.ensure_open()?;

        let cancellation = ctx.budget.cancellation.clone();
        let shutdown = store.inner.backup_shutdown.clone();
        phase::on_file_worker(
            budget.deadline.saturating_sub(prepared_at.elapsed()),
            &cancellation,
            &shutdown,
            || async move { store.prepare_driver(ctx, backup, budget, prepared_at).await },
        )
        .await?
    }

    async fn prepare_driver(
        self,
        ctx: MaintenanceContext,
        backup: BackupId,
        budget: BackupBudget,
        prepared_at: Instant,
    ) -> Result<CanonicalPreparedBackup, PortError> {
        let store = self;
        let spool_dir = resolve_spool_dir(&store.inner)?;
        wait_for_phase(
            budget.deadline.saturating_sub(prepared_at.elapsed()),
            &ctx.budget.cancellation,
            &store.inner.backup_shutdown,
            ownership::recover_directory(&store, &spool_dir),
        )
        .await?;
        let artifact_id = mint_artifact_id()?;
        let artifact_lease = ArtifactLease::create(&store, &spool_dir, &artifact_id)?;
        {
            let mut roots = store
                .inner
                .backup_spool_roots
                .lock()
                .expect("backup spool roots");
            if !roots.contains(&spool_dir) {
                roots.push(spool_dir.clone());
            }
        }
        let tmp_path = spool_dir.join(format!("{}.tmp", artifact_id.as_str()));

        let (driver, artifact_lease) = match (&store.inner.config.sql, &store.inner.sql) {
            (SqlBackendConfig::Sqlite { data_root, .. }, SqlDriverState::Sqlite { .. }) => {
                let src_path = data_root.canonical();
                let remaining = budget.deadline.saturating_sub(prepared_at.elapsed());
                // A cancelled preparation can leave native initialization in flight.
                // Track the thread through its last database and staging-file access.
                let (finished, completion) = tokio::sync::oneshot::channel();
                if !spawn_cleanup_task_if_open(&store.inner, async move {
                    let _ = completion.await;
                }) {
                    return Err(cancelled_not_committed(
                        "backup_shutdown",
                        "backup shutting down",
                    ));
                }
                let worker_shutdown = store.inner.backup_shutdown.clone();
                let mut pending = None;
                let prepared = wait_for_phase(
                    remaining,
                    &ctx.budget.cancellation,
                    &store.inner.backup_shutdown,
                    async {
                        let init = pending.insert(tokio::task::spawn_blocking(move || {
                            let worker = SqliteBackupWorkerHandle::spawn(
                                src_path,
                                tmp_path,
                                worker_shutdown,
                                finished,
                            )?;
                            Ok::<_, PortError>((worker, artifact_lease))
                        }));
                        Ok(init.await)
                    },
                )
                .await;
                match prepared {
                    Ok(result) => {
                        let (worker, lease) = result.map_err(|err| {
                            internal_not_committed("sqlite_prepare_worker", err.to_string())
                        })??;
                        (PreparedBackendDriver::Sqlite(worker), lease)
                    }
                    Err(error) => {
                        if let Some(init) = pending {
                            init.abort();
                            if let Ok(Ok((mut worker, _lease))) = init.await {
                                worker.abort_and_join().await;
                            }
                        }
                        return Err(error);
                    }
                }
            }
            (_, SqlDriverState::Postgres { .. }) => {
                let BackupRetentionBudget::PostgresSnapshot { max_age } = budget.retention else {
                    return Err(DomainError::validation(ValidationReason::ScopeMismatch).into());
                };
                let remaining = budget.deadline.saturating_sub(prepared_at.elapsed());
                let (mut source, mut barrier) = wait_for_phase(
                    remaining,
                    &ctx.budget.cancellation,
                    &store.inner.backup_shutdown,
                    async {
                        tokio::try_join!(
                            open_backup_connection(&store),
                            open_backup_connection(&store)
                        )
                    },
                )
                .await?;
                let remaining = budget.deadline.saturating_sub(prepared_at.elapsed());
                let prepared = wait_for_phase(
                    remaining,
                    &ctx.budget.cancellation,
                    &store.inner.backup_shutdown,
                    async {
                        tokio::try_join!(
                            warm_pg_backup_connection(
                                &mut source,
                                &artifact_id,
                                remaining,
                                max_age
                            ),
                            warm_pg_backup_barrier(&mut barrier, &artifact_id, remaining)
                        )
                    },
                )
                .await;
                let (backend_pid, barrier_pid) = match prepared.and_then(|pids| {
                    create_private_tmp_file(&tmp_path)?;
                    Ok(pids)
                }) {
                    Ok(pids) => pids,
                    Err(error) => {
                        let _ = tokio::join!(
                            rollback_backup_connection(&mut source, "pg_backup_prepare_source"),
                            rollback_backup_connection(&mut barrier, "pg_backup_prepare_barrier"),
                        );
                        return Err(error);
                    }
                };
                (
                    PreparedBackendDriver::Postgres(PgPreparedSource {
                        source: Some(source),
                        store: store.clone(),
                        backend_pid,
                        generation: artifact_id.clone(),
                        barrier: Some(barrier),
                        barrier_pid,
                        pinned_at: None,
                        tmp_path,
                        rollback_failure: None,
                    }),
                    artifact_lease,
                )
            }
            _ => {
                return Err(internal_not_committed(
                    "backup_driver_mismatch",
                    "SQL config and runtime state mismatch",
                ));
            }
        };

        Ok(CanonicalPreparedBackup {
            store,
            backup_id: backup,
            artifact_id,
            prepared_at,
            prepare_budget: budget,
            caller_cancel: ctx.budget.cancellation,
            spool_dir,
            artifact_lease: Some(artifact_lease.into_lease()),
            driver: Some(driver),
            held_histories: None,
            failed_pause: None,
        })
    }
}

impl CanonicalStore {
    /// Prepare the Canonical participant for a paired Control and Canonical capture.
    pub fn prepare_paired_backup(
        &self,
        ctx: MaintenanceContext,
        backup: BackupId,
        budget: BackupBudget,
    ) -> PortFuture<'static, BackupPreparation> {
        phase::prepare(self.clone(), ctx, backup, budget)
    }
}

impl BackupParticipantPort for CanonicalStore {
    fn prepare(
        &self,
        ctx: MaintenanceContext,
        backup: BackupId,
        budget: BackupBudget,
    ) -> PortFuture<'_, Box<dyn PreparedBackup>> {
        let prepared = self.prepare_paired_backup(ctx, backup, budget);
        Box::pin(async move { prepared.await.map(BackupPreparation::into_port) })
    }

    fn restore_cursors(
        &self,
        ctx: MaintenanceContext,
        mut restored: Vec<ChangeCursor>,
    ) -> PortFuture<'_, ()> {
        let store = self.clone();
        Box::pin(async move {
            let started = Instant::now();
            ctx.authority.require(ServicePurpose::Restore)?;
            if ctx.budget.cancellation.is_cancelled() {
                return Err(cancelled_not_committed(
                    "restore_cursors_cancelled",
                    "restore_cursors cancelled",
                ));
            }
            if ctx.budget.remaining.is_zero() {
                return Err(deadline_not_committed(
                    "restore_cursors_zero_budget",
                    "restore_cursors call budget expired",
                ));
            }
            store.ensure_open()?;

            if restored.is_empty() {
                return Ok(());
            }

            // Lock Spaces in a stable order across independent PostgreSQL runtimes.
            restored.sort_unstable_by(|a, b| a.scope.space_id.cmp(&b.scope.space_id));
            if restored
                .windows(2)
                .any(|pair| pair[0].scope.space_id == pair[1].scope.space_id)
            {
                return Err(DomainError::validation(ValidationReason::InvalidCutoff).into());
            }

            let mut budget = ctx.budget;
            budget.remaining = budget.remaining.saturating_sub(started.elapsed());
            restore::run(&store, budget, restored).await
        })
    }
}

// ============================================================================
// Durable SQL helpers for `backup_holds`, `backup_artifacts`, `restore_cursors`
// ============================================================================

async fn recover_restored_gc(store: CanonicalStore, spaces: Vec<(HistoryScope, LeaseEpoch)>) {
    use crate::domain::purge::{RetirementRecovery, RetirementSelection};
    use futures_util::StreamExt;
    futures_util::stream::iter(spaces)
        .for_each_concurrent(4, |(scope, epoch)| {
            let store = store.clone();
            async move {
                let mut backoff = Duration::from_millis(50);
                loop {
                    match store
                        .resume_blob_retirements(
                            &scope,
                            epoch,
                            RetirementRecovery::Online,
                            RetirementSelection::GcOnly,
                        )
                        .await
                    {
                        Ok(()) => return,
                        Err(error) => {
                            let Some(minimum) =
                                crate::blobs::retirement_worker::recovery_retry_after(&error)
                            else {
                                tracing::warn!(?error, space = %scope.space_id.as_str(), "restored Space GC stopped");
                                return;
                            };
                            tokio::time::sleep(backoff.max(minimum)).await;
                        }
                    }
                    backoff = (backoff * 2).min(Duration::from_secs(5));
                }
            }
        })
        .await;
}

async fn acquire_owned_hold(
    store: &CanonicalStore,
    id: &BackupId,
    generation: &ArtifactId,
    scope: Option<&HistoryScope>,
    budget: HoldWriteBudget,
    stop: impl std::future::Future<Output = PortError>,
) -> Result<(HoldOwnership, BackupWitness), PortError> {
    tokio::pin!(stop);
    let mut owner = tokio::select! {
        biased;
        reason = &mut stop => return Err(reason),
        result = HoldOwnership::acquire(store, id, generation, budget.deadline) => result?,
    };

    let committing = Arc::new(AtomicBool::new(false));
    let local = matches!(owner, HoldOwnership::Local(..));
    let mut write = Box::pin(acquire_durable_backup_holds(
        store,
        &mut owner,
        id,
        generation,
        scope,
        budget,
        Arc::clone(&committing),
    ));
    let (reason, result) = tokio::select! {
        biased;
        reason = &mut stop => {
            if !local && !committing.load(Ordering::Acquire) {
                drop(write);
                owner.interrupt_acquisition(store, generation).await?;
                return Err(reason);
            }
            (Some(reason), (&mut write).await)
        }
        result = &mut write => (None, result),
    };
    drop(write);
    match result {
        Ok(witness) => {
            if let Some(reason) = reason {
                let deleted = delete_backup_hold_rows(
                    store,
                    &mut owner,
                    id,
                    generation,
                    Some(witness.histories.len() as u64),
                )
                .await;
                if local && deleted.is_err() {
                    defer_local_hold_release(store, owner, id, generation);
                }
                deleted?;
                Err(reason)
            } else {
                Ok((owner, witness))
            }
        }
        Err(error) => {
            if local {
                if matches!(&error, PortError::Unavailable(failure) | PortError::Internal(failure)
                    if failure.effect() == CommitEffect::Unknown)
                {
                    defer_local_hold_release(store, owner, id, generation);
                }
            } else if committing.load(Ordering::Acquire) {
                // A rollback acknowledgement cannot tell whether COMMIT already took effect.
                // End the old session and reacquire its lock before checking that generation.
                let _ = owner.interrupt_acquisition(store, generation).await;
                drop(owner);
                if let Err(cleanup) = reconcile_pg_hold(store, id, generation).await {
                    tracing::warn!(?cleanup, "backup hold remains eligible for recovery");
                }
            }
            Err(error)
        }
    }
}

fn defer_local_hold_release(
    store: &CanonicalStore,
    mut owner: HoldOwnership,
    id: &BackupId,
    generation: &ArtifactId,
) {
    let (store, id, generation) = (store.clone(), id.clone(), generation.clone());
    let inner = Arc::clone(&store.inner);
    register_cleanup_task(
        &inner,
        inner.backup_executor.spawn(async move {
            retry_local_hold_release(&store, &mut owner, &id, &generation).await;
        }),
    );
}

async fn retry_local_hold_release(
    store: &CanonicalStore,
    owner: &mut HoldOwnership,
    id: &BackupId,
    generation: &ArtifactId,
) {
    let mut backoff = Duration::from_millis(50);
    loop {
        tokio::select! {
            biased;
            () = store.inner.backup_shutdown.cancelled() => return,
            () = tokio::time::sleep(backoff) => {},
        }
        if delete_backup_hold_rows(store, owner, id, generation, None)
            .await
            .is_ok()
        {
            return;
        }
        backoff = (backoff * 2).min(Duration::from_secs(5));
    }
}

async fn reconcile_pg_hold(
    store: &CanonicalStore,
    id: &BackupId,
    generation: &ArtifactId,
) -> Result<(), PortError> {
    let deadline = tokio::time::Instant::now() + BACKUP_CLEANUP_GRACE;
    let recovery = mint_artifact_id()?;
    let mut owner = tokio::time::timeout_at(
        deadline,
        HoldOwnership::acquire(store, id, &recovery, deadline),
    )
    .await
    .map_err(|_| {
        deadline_not_committed(
            "backup_hold_reconcile",
            "backup hold recovery deadline expired",
        )
    })??;
    delete_backup_hold_rows(store, &mut owner, id, generation, None).await
}

// Keep the export lookup indexable under the SQLite writer lock and in
// PostgreSQL generic plans. Only installation backups enumerate all Spaces.
async fn load_hold_spaces(
    tx: &mut BackendConn<'_>,
    scope: Option<&HistoryScope>,
) -> Result<Vec<(String, Vec<u8>, i64)>, PortError> {
    const ALL: &str = "SELECT space_id, history_incarnation, last_seq
                       FROM spaces ORDER BY space_id LIMIT $1";
    const PG_ALL: &str = "SELECT space_id, history_incarnation, last_seq
                          FROM spaces ORDER BY space_id LIMIT $1 FOR UPDATE";
    let limit = MAX_BACKUP_SPACES as i64 + 1;
    match tx {
        BackendConn::Sqlite(conn) => {
            let query = match scope {
                Some(scope) => {
                    sqlx::query_as(include_str!("hold_space.sql")).bind(scope.space_id.as_str())
                }
                None => sqlx::query_as(ALL).bind(limit),
            };
            query.fetch_all(&mut **conn).await
        }
        BackendConn::Postgres(conn) => {
            let query = match scope {
                Some(scope) => {
                    sqlx::query_as(concat!(include_str!("hold_space.sql"), " FOR UPDATE"))
                        .bind(scope.space_id.as_str())
                }
                None => sqlx::query_as(PG_ALL).bind(limit),
            };
            query.fetch_all(&mut **conn).await
        }
    }
    .map_err(|err| internal_not_committed("backup_hold_spaces", err.to_string()))
}

async fn acquire_durable_backup_holds(
    store: &CanonicalStore,
    owner: &mut HoldOwnership,
    backup_id: &BackupId,
    generation: &ArtifactId,
    scope: Option<&HistoryScope>,
    budget: HoldWriteBudget,
    committing: Arc<AtomicBool>,
) -> Result<BackupWitness, PortError> {
    let bid = backup_id.clone();
    let inst_id = store.inner.config.installation_id.clone();
    let now_ms = now_unix_ms()?;

    let generation = generation.clone();
    let scope = scope.cloned();
    owner.with_write_tx(store, budget.clone(), |tx| {
            Box::pin(async move {
                budget.check()?;
                // Under the same session lock, only remnants of a disconnected predecessor may exist.
                let stale = "DELETE FROM backup_holds WHERE backup_id = $1";
                match tx {
                    BackendConn::Sqlite(conn) => sqlx::query(stale)
                        .bind(bid.as_str())
                        .execute(&mut **conn)
                        .await
                        .map(|_| ()),
                    BackendConn::Postgres(conn) => sqlx::query(stale)
                        .bind(bid.as_str())
                        .execute(&mut **conn)
                        .await
                        .map(|_| ()),
                }
                .map_err(|err| internal_not_committed("replace_abandoned_backup_hold", err.to_string()))?;
                budget.check()?;
                let spaces = load_hold_spaces(tx, scope.as_ref()).await?;
                if spaces.len() > MAX_BACKUP_SPACES {
                    return Err(DomainError::validation(ValidationReason::BudgetExceeded).into());
                }
                let mut histories = Vec::with_capacity(spaces.len());
                for (sid_raw, inc_bytes, last_seq_i64) in &spaces {
                    budget.check()?;
                    let space_id = SpaceId::parse(sid_raw).map_err(|_| {
                        internal_not_committed("corrupt_hold_space_id", "invalid SpaceId")
                    })?;
                    let inc_arr: [u8; 16] = inc_bytes.as_slice().try_into().map_err(|_| {
                        internal_not_committed("corrupt_hold_inc", "history_incarnation != 16B")
                    })?;
                    let after = i64_to_space_seq(*last_seq_i64)?;

                    // Mutual exclusion with incomplete purges and pending CAS retirements!
                    if has_incomplete_pending_purges_tx(tx, &space_id).await?
                        || has_pending_blob_retirements_tx(tx, &space_id).await?
                    {
                        return Err(unavailable_retryable(
                            "backup_blocked_by_active_purge",
                            "cannot acquire backup hold while a purge or CAS retirement is incomplete",
                            Duration::from_millis(100),
                        ));
                    }

                    histories.push(ChangeCursor {
                        scope: HistoryScope {
                            space_id,
                            incarnation: HistoryIncarnation::from_bytes(inc_arr),
                        },
                        after,
                    });
                }

                if let Some(expected) = &scope {
                    let [found] = histories.as_slice() else { return Err(DomainError::ResourceNotFound.into()); };
                    found.scope.check(expected)?;
                }
                let witness = BackupWitness {
                    installation: inst_id.clone(),
                    schema_version: CANONICAL_SCHEMA_VERSION,
                    histories,
                    canaries: Vec::new(),
                };
                for cur in &witness.histories {
                    budget.check()?;
                    let witness_json = encode_hold_witness(&inst_id, cur)?;
                    let cutoff_i64 = cur.after.get() as i64;
                    match tx {
                        BackendConn::Sqlite(conn) => {
                            sqlx::query(
                                "INSERT INTO backup_holds (
                                    backup_id, space_id, history_incarnation, owner_installation_id,
                                    phase, cutoff_seq, witness_json, created_at_ms, owner_generation, scoped_export
                                ) VALUES (?, ?, ?, ?, 'holding', ?, ?, ?, ?, ?)",
                            )
                            .bind(bid.as_str())
                            .bind(cur.scope.space_id.as_str())
                            .bind(cur.scope.incarnation.as_bytes().as_slice())
                            .bind(inst_id.as_str())
                            .bind(cutoff_i64)
                            .bind(&witness_json)
                            .bind(now_ms)
                            .bind(generation.as_str())
                            .bind(i32::from(scope.is_some()))
                            .execute(&mut **conn)
                            .await
                            .map_err(|err| {
                                internal_not_committed("sqlite_insert_backup_hold", err.to_string())
                            })?;
                        }
                        BackendConn::Postgres(conn) => {
                            sqlx::query(
                                "INSERT INTO backup_holds (
                                    backup_id, space_id, history_incarnation, owner_installation_id,
                                    phase, cutoff_seq, witness_json, created_at_ms, owner_generation, scoped_export
                                ) VALUES ($1, $2, $3, $4, 'holding', $5, $6, $7, $8, $9)",
                            )
                            .bind(bid.as_str())
                            .bind(cur.scope.space_id.as_str())
                            .bind(cur.scope.incarnation.as_bytes().as_slice())
                            .bind(inst_id.as_str())
                            .bind(cutoff_i64)
                            .bind(&witness_json)
                            .bind(now_ms)
                            .bind(generation.as_str())
                            .bind(i32::from(scope.is_some()))
                            .execute(&mut **conn)
                            .await
                            .map_err(|err| {
                                internal_not_committed("pg_insert_backup_hold", err.to_string())
                            })?;
                        }
                    }
                }

                if let BackendConn::Postgres(conn) = tx {
                    sqlx::query("SELECT set_config('statement_timeout', $1, false)")
                        .bind(format!("{}ms", BACKUP_CLEANUP_GRACE.as_millis()))
                        .execute(&mut **conn)
                        .await
                        .map_err(|err| internal_not_committed("pg_backup_owner_timeout", err.to_string()))?;
                }
                committing.store(true, Ordering::Release);
                Ok(witness)
            })
        })
        .await
}

async fn has_pending_blob_retirements_tx(
    tx: &mut BackendConn<'_>,
    space_id: &SpaceId,
) -> Result<bool, PortError> {
    const PG_SPACE_RETIREMENTS: &str = pending_live_retirement!(
        "SELECT EXISTS (SELECT 1 FROM blob_retirements WHERE space_id = $1 AND ",
        ")"
    );
    match tx {
        BackendConn::Sqlite(conn) => {
            sqlx::query_scalar(SQLITE_SPACE_RETIREMENTS)
                .bind(space_id.as_str())
                .fetch_one(&mut **conn)
                .await
        }
        BackendConn::Postgres(conn) => {
            sqlx::query_scalar(PG_SPACE_RETIREMENTS)
                .bind(space_id.as_str())
                .fetch_one(&mut **conn)
                .await
        }
    }
    .map_err(|err| internal_not_committed("backup_check_pending_retirements", err.to_string()))
}

async fn delete_backup_hold_rows(
    store: &CanonicalStore,
    owner: &mut HoldOwnership,
    backup_id: &BackupId,
    generation: &ArtifactId,
    expected_count: Option<u64>,
) -> Result<(), PortError> {
    let bid = backup_id.clone();
    let generation = generation.clone();
    let deadline = tokio::time::Instant::now() + BACKUP_CLEANUP_GRACE;
    let budget = HoldWriteBudget {
        deadline,
        cancellation: None,
    };
    owner
        .with_write_tx(store, budget, |tx| {
            Box::pin(async move {
                let sql = "DELETE FROM backup_holds WHERE backup_id = $1 AND owner_generation = $2";
                let deleted = match tx {
                    BackendConn::Sqlite(conn) => sqlx::query(sql)
                        .bind(bid.as_str())
                        .bind(generation.as_str())
                        .execute(&mut **conn)
                        .await
                        .map(|r| r.rows_affected()),
                    BackendConn::Postgres(conn) => sqlx::query(sql)
                        .bind(bid.as_str())
                        .bind(generation.as_str())
                        .execute(&mut **conn)
                        .await
                        .map(|r| r.rows_affected()),
                }
                .map_err(|err| {
                    internal_not_committed("delete_owned_backup_hold", err.to_string())
                })?;
                if expected_count.is_some_and(|expected| deleted != expected) {
                    return Err(DomainError::validation(ValidationReason::InvalidState).into());
                }
                Ok(())
            })
        })
        .await
}

#[allow(clippy::too_many_arguments)]
async fn persist_backup_artifact_ready(
    store: &CanonicalStore,
    artifact_id: &ArtifactId,
    backup_id: &BackupId,
    proof: &HoldProof,
    encoding: BackupArtifactEncoding,
    rel_path: &str,
    byte_size: u64,
    digest: ContentDigest,
    witness: &BackupWitness,
    budget: HoldWriteBudget,
) -> Result<(), PortError> {
    let aid = artifact_id.clone();
    let bid = backup_id.clone();
    let inst = witness.installation.clone();
    let rel_owned = rel_path.to_owned();
    let witness_json = encode_witness_json(witness)?;
    let now_ms = now_unix_ms()?;
    let byte_size_i64 = i64::try_from(byte_size)
        .map_err(|_| DomainError::validation(ValidationReason::BudgetExceeded))?;
    let histories = witness.histories.clone();

    let generation = proof.generation.clone();
    let mut guard = budget.admit(proof.owner.lock()).await?;
    let owner = guard
        .as_mut()
        .ok_or_else(|| DomainError::validation(ValidationReason::InvalidState))?;
    owner.with_write_tx(store, budget.clone(), |tx| {
            Box::pin(async move {
                budget.check()?;
                match tx {
                    BackendConn::Sqlite(conn) => {
                        sqlx::query(
                            "INSERT INTO backup_artifacts (
                                artifact_id, backup_id, installation_id, encoding, schema_version,
                                artifact_rel_path, byte_size, content_blake3, witness_json, state, created_at_ms
                            ) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, 'ready', ?)",
                        )
                        .bind(aid.as_str())
                        .bind(bid.as_str())
                        .bind(inst.as_str())
                        .bind(encoding.as_db_str())
                        .bind(i64::from(CANONICAL_SCHEMA_VERSION))
                        .bind(&rel_owned)
                        .bind(byte_size_i64)
                        .bind(digest.as_bytes().as_slice())
                        .bind(&witness_json)
                        .bind(now_ms)
                        .execute(&mut **conn)
                        .await
                        .map_err(|err| {
                            internal_not_committed("sqlite_insert_backup_artifact", err.to_string())
                        })?;

                        for cur in &histories {
                            budget.check()?;
                            let hold_witness = encode_hold_witness(&inst, cur)?;
                            let updated = sqlx::query(
                                "UPDATE backup_holds
                                 SET phase = 'spooled', cutoff_seq = ?, witness_json = ?
                                 WHERE backup_id = ? AND space_id = ? AND owner_generation = ?",
                            )
                            .bind(cur.after.get() as i64)
                            .bind(hold_witness)
                            .bind(bid.as_str())
                            .bind(cur.scope.space_id.as_str())
                            .bind(generation.as_str())
                            .execute(&mut **conn)
                            .await
                            .map_err(|err| {
                                internal_not_committed("sqlite_update_hold_spooled", err.to_string())
                            })?;
                            if updated.rows_affected() != 1 {
                                return Err(DomainError::validation(ValidationReason::InvalidState).into());
                            }
                        }
                    }
                    BackendConn::Postgres(conn) => {
                        ownership::fence_artifact_publication(conn, &aid).await?;
                        sqlx::query(
                            "INSERT INTO backup_artifacts (
                                artifact_id, backup_id, installation_id, encoding, schema_version,
                                artifact_rel_path, byte_size, content_blake3, witness_json, state, created_at_ms
                            ) VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, 'ready', $10)",
                        )
                        .bind(aid.as_str())
                        .bind(bid.as_str())
                        .bind(inst.as_str())
                        .bind(encoding.as_db_str())
                        .bind(CANONICAL_SCHEMA_VERSION as i32)
                        .bind(&rel_owned)
                        .bind(byte_size_i64)
                        .bind(digest.as_bytes().as_slice())
                        .bind(&witness_json)
                        .bind(now_ms)
                        .execute(&mut **conn)
                        .await
                        .map_err(|err| {
                            internal_not_committed("pg_insert_backup_artifact", err.to_string())
                        })?;

                        for cur in &histories {
                            budget.check()?;
                            let hold_witness = encode_hold_witness(&inst, cur)?;
                            let updated = sqlx::query(
                                "UPDATE backup_holds
                                 SET phase = 'spooled', cutoff_seq = $1, witness_json = $2
                                 WHERE backup_id = $3 AND space_id = $4 AND owner_generation = $5",
                            )
                            .bind(cur.after.get() as i64)
                            .bind(hold_witness)
                            .bind(bid.as_str())
                            .bind(cur.scope.space_id.as_str())
                            .bind(generation.as_str())
                            .execute(&mut **conn)
                            .await
                            .map_err(|err| {
                                internal_not_committed("pg_update_hold_spooled", err.to_string())
                            })?;
                            if updated.rows_affected() != 1 {
                                return Err(DomainError::validation(ValidationReason::InvalidState).into());
                            }
                        }
                    }
                }
                Ok(())
            })
        })
        .await
}

async fn validate_restore_cursor_tx(
    tx: &mut BackendConn<'_>,
    target: &ChangeCursor,
) -> Result<LeaseEpoch, PortError> {
    let space_rec = load_space_record_for_update_opt(tx, &target.scope.space_id)
        .await?
        .ok_or(DomainError::ResourceNotFound)?;

    // Restore MUST rotate HistoryIncarnation so old external tokens/receipts at >= ceiling are invalidated.
    if target.scope.incarnation == space_rec.scope.incarnation {
        return Err(DomainError::validation(ValidationReason::InvalidState).into());
    }

    if target.after != space_rec.last_seq {
        return Err(DomainError::validation(ValidationReason::InvalidCutoff).into());
    }

    require_command_end_tx(tx, &space_rec.scope, target.after).await?;

    // Check no active backup hold on this Space.
    let hold_exists: Option<i64> = match tx {
        BackendConn::Sqlite(conn) => {
            sqlx::query_scalar("SELECT 1 FROM backup_holds WHERE space_id = ? LIMIT 1")
                .bind(target.scope.space_id.as_str())
                .fetch_optional(&mut **conn)
                .await
                .map_err(|err| {
                    internal_not_committed("sqlite_restore_check_hold", err.to_string())
                })?
        }
        BackendConn::Postgres(conn) => {
            sqlx::query_scalar("SELECT 1::BIGINT FROM backup_holds WHERE space_id = $1 LIMIT 1")
                .bind(target.scope.space_id.as_str())
                .fetch_optional(&mut **conn)
                .await
                .map_err(|err| internal_not_committed("pg_restore_check_hold", err.to_string()))?
        }
    };
    if hold_exists.is_some() {
        return Err(unavailable_retryable(
            "restore_blocked_by_backup_hold",
            "cannot restore Space cursors while a backup hold is active",
            Duration::from_millis(100),
        ));
    }

    Ok(space_rec.active_epoch.checked_next()?)
}

async fn apply_restore_cursor_tx(
    tx: &mut BackendConn<'_>,
    target: &ChangeCursor,
    next_epoch: LeaseEpoch,
) -> Result<bool, PortError> {
    use crate::schema::manifest::{CANONICAL_TABLES, HistoryIncarnationPolicy};

    let next_epoch_i64 = next_epoch.get() as i64;
    let sid = target.scope.space_id.as_str();
    let new_inc = target.scope.incarnation.as_bytes().as_slice();

    let mut rebound_retirements = false;

    for table in CANONICAL_TABLES {
        match table.history_incarnation {
            HistoryIncarnationPolicy::None => {}
            HistoryIncarnationPolicy::MustBeEmptyOnRestore => {
                // Verified hold-free by `prepare_restore_cursor_tx` prior to rotation.
            }
            HistoryIncarnationPolicy::DeleteOnRestore => match tx {
                BackendConn::Sqlite(conn) => {
                    sqlx::query(sqlx::AssertSqlSafe(format!(
                        "DELETE FROM {} WHERE space_id = ?",
                        table.name
                    )))
                    .bind(sid)
                    .execute(&mut **conn)
                    .await
                    .map_err(|err| {
                        internal_not_committed("sqlite_restore_clear_receipts", err.to_string())
                    })?;
                    if table.name == "command_receipts" {
                        sqlx::query(
                            "DELETE FROM payload_owners
                             WHERE space_id = ? AND payload_kind = 'command_receipt'",
                        )
                        .bind(sid)
                        .execute(&mut **conn)
                        .await
                        .map_err(|err| {
                            internal_not_committed(
                                "sqlite_restore_clear_receipt_owners",
                                err.to_string(),
                            )
                        })?;
                        sqlx::query(
                            "DELETE FROM change_payloads
                             WHERE space_id = ? AND codec = 'receipt_detail_v1'",
                        )
                        .bind(sid)
                        .execute(&mut **conn)
                        .await
                        .map_err(|err| {
                            internal_not_committed(
                                "sqlite_restore_clear_receipt_payloads",
                                err.to_string(),
                            )
                        })?;
                    }
                }
                BackendConn::Postgres(conn) => {
                    sqlx::query(sqlx::AssertSqlSafe(format!(
                        "DELETE FROM {} WHERE space_id = $1",
                        table.name
                    )))
                    .bind(sid)
                    .execute(&mut **conn)
                    .await
                    .map_err(|err| {
                        internal_not_committed("pg_restore_clear_receipts", err.to_string())
                    })?;
                    if table.name == "command_receipts" {
                        sqlx::query(
                            "DELETE FROM payload_owners
                             WHERE space_id = $1 AND payload_kind = 'command_receipt'",
                        )
                        .bind(sid)
                        .execute(&mut **conn)
                        .await
                        .map_err(|err| {
                            internal_not_committed(
                                "pg_restore_clear_receipt_owners",
                                err.to_string(),
                            )
                        })?;
                        sqlx::query(
                            "DELETE FROM change_payloads
                             WHERE space_id = $1 AND codec = 'receipt_detail_v1'",
                        )
                        .bind(sid)
                        .execute(&mut **conn)
                        .await
                        .map_err(|err| {
                            internal_not_committed(
                                "pg_restore_clear_receipt_payloads",
                                err.to_string(),
                            )
                        })?;
                    }
                }
            },
            HistoryIncarnationPolicy::RebindOnRestore => match tx {
                BackendConn::Sqlite(conn) => {
                    let result = sqlx::query(sqlx::AssertSqlSafe(format!(
                        "UPDATE {} SET history_incarnation = ? WHERE space_id = ?",
                        table.name
                    )))
                    .bind(new_inc)
                    .bind(sid)
                    .execute(&mut **conn)
                    .await
                    .map_err(|err| {
                        internal_not_committed("sqlite_restore_rebind_inc", err.to_string())
                    })?;
                    if table.name == "blob_retirements" {
                        rebound_retirements |= result.rows_affected() > 0;
                    }
                }
                BackendConn::Postgres(conn) => {
                    let result = sqlx::query(sqlx::AssertSqlSafe(format!(
                        "UPDATE {} SET history_incarnation = $1 WHERE space_id = $2",
                        table.name
                    )))
                    .bind(new_inc)
                    .bind(sid)
                    .execute(&mut **conn)
                    .await
                    .map_err(|err| {
                        internal_not_committed("pg_restore_rebind_inc", err.to_string())
                    })?;
                    if table.name == "blob_retirements" {
                        rebound_retirements |= result.rows_affected() > 0;
                    }
                }
            },
            HistoryIncarnationPolicy::SpaceRoot => {
                // Updated last after all child history tables are rebound.
            }
        }
    }

    for table in CANONICAL_TABLES {
        if matches!(
            table.history_incarnation,
            HistoryIncarnationPolicy::SpaceRoot
        ) {
            match tx {
                BackendConn::Sqlite(conn) => {
                    sqlx::query(sqlx::AssertSqlSafe(format!(
                        "UPDATE {}
                         SET history_incarnation = ?, active_epoch = ?
                         WHERE space_id = ?",
                        table.name
                    )))
                    .bind(new_inc)
                    .bind(next_epoch_i64)
                    .bind(sid)
                    .execute(&mut **conn)
                    .await
                    .map_err(|err| {
                        internal_not_committed("sqlite_restore_update_space", err.to_string())
                    })?;
                }
                BackendConn::Postgres(conn) => {
                    sqlx::query(sqlx::AssertSqlSafe(format!(
                        "UPDATE {}
                         SET history_incarnation = $1, active_epoch = $2
                         WHERE space_id = $3",
                        table.name
                    )))
                    .bind(new_inc)
                    .bind(next_epoch_i64)
                    .bind(sid)
                    .execute(&mut **conn)
                    .await
                    .map_err(|err| {
                        internal_not_committed("pg_restore_update_space", err.to_string())
                    })?;
                }
            }
        }
    }

    Ok(rebound_retirements)
}

// Stage the replacement in private memory. A read or validation error must roll
// back the SQL rotation before any subscriber can observe the new history.
async fn load_restored_room_fences(
    tx: &mut BackendConn<'_>,
    scope: &HistoryScope,
    fences: &RoomFenceTable,
) -> Result<(), PortError> {
    let rows: Vec<(String, i64, String)> =
        match tx {
            BackendConn::Sqlite(conn) => sqlx::query_as(
                "SELECT note_id, lease_epoch, room_state FROM collab_sessions WHERE space_id = ? AND room_state <> 'closed'",
            )
            .bind(scope.space_id.as_str())
            .fetch_all(&mut **conn)
            .await,
            BackendConn::Postgres(conn) => sqlx::query_as(
                "SELECT note_id, lease_epoch, room_state FROM collab_sessions WHERE space_id = $1 AND room_state <> 'closed'",
            )
            .bind(scope.space_id.as_str())
            .fetch_all(&mut **conn)
            .await,
        }
        .map_err(|err| internal_not_committed("restore_load_room_fences", err.to_string()))?;

    for (note, epoch, state) in rows {
        let note = notarium_core::ids::NoteId::parse(&note)
            .map_err(|_| internal_not_committed("corrupt_collab_note", "invalid NoteId"))?;
        let epoch = LeaseEpoch::new(u64::try_from(epoch).map_err(|_| {
            internal_not_committed("corrupt_collab_lease", "negative lease_epoch")
        })?)?;
        fences
            .seed_persisted_room(scope, &note, epoch, state == "active")
            .await?;
        fences.set_room_fenced(&scope.space_id, &note, state == "fenced");
    }
    Ok(())
}

#[cfg(test)]
mod witness_tests {
    use super::*;
    use notarium_core::ids::SpaceSeq;

    fn spool_with_witness(wire: &[u8], include_clear: bool) -> Vec<u8> {
        let mut spool = POSTGRES_SPOOL_V1_MAGIC.to_vec();
        spool.extend_from_slice(&CANONICAL_SCHEMA_VERSION.to_be_bytes());
        spool.extend_from_slice(manifest_checksum().as_bytes());
        spool.extend_from_slice(&(wire.len() as u32).to_be_bytes());
        spool.extend_from_slice(wire);
        spool.extend_from_slice(&(CANONICAL_TABLES.len() as u32).to_be_bytes());
        for table in CANONICAL_TABLES {
            spool.extend_from_slice(&(table.name.len() as u16).to_be_bytes());
            spool.extend_from_slice(table.name.as_bytes());
            spool.extend_from_slice(&(table.columns.len() as u16).to_be_bytes());
            let clear = table.name == "space_schema_clears" && include_clear;
            if clear {
                spool.push(1);
                for value in [b"space".as_slice(), &[1; 16][..]] {
                    spool.push(1);
                    spool.extend_from_slice(&(value.len() as u64).to_be_bytes());
                    spool.extend_from_slice(&(value.len() as u32).to_be_bytes());
                    spool.extend_from_slice(value);
                }
                spool.push(1);
                spool.extend_from_slice(&1u64.to_be_bytes());
            }
            spool.push(0);
            spool.extend_from_slice(&u64::from(clear).to_be_bytes());
        }
        let digest = blake3::hash(&spool);
        spool.extend_from_slice(digest.as_bytes());
        spool
    }

    #[test]
    fn streaming_pg_budget_counts_only_the_current_row() {
        let wire = encode_pg_witness(&BackupWitness {
            installation: InstallationId::from_bytes([1; 16]),
            schema_version: CANONICAL_SCHEMA_VERSION,
            canaries: Vec::new(),
            histories: Vec::new(),
        })
        .unwrap();
        let data = spool_with_witness(&wire, true);
        let len = data.len() as u64;
        let size = (size_of::<Vec<PostgresSpoolValue>>()
            + 3 * size_of::<PostgresSpoolValue>()
            + b"space".len()
            + 16) as u64;
        let scan = |limit| {
            scan_postgres_spool_v1(&data[..], len, len, limit, |table, row| {
                assert_eq!(table.name, "space_schema_clears");
                assert_eq!(row.len(), 3);
                Ok(())
            })
        };
        scan(size).unwrap();
        assert!(
            matches!(scan(size-1), Err(PortError::Domain(DomainError::ValidationFailed { diagnostic }))
            if diagnostic.reason == ValidationReason::BudgetExceeded)
        );
    }

    #[test]
    fn full_pg_witness_round_trips_with_a_smaller_row_budget() {
        let mut witness = BackupWitness {
            installation: InstallationId::from_bytes([255; 16]),
            schema_version: CANONICAL_SCHEMA_VERSION,
            canaries: Vec::new(),
            histories: (0..MAX_BACKUP_SPACES)
                .map(|index| ChangeCursor {
                    scope: HistoryScope {
                        space_id: SpaceId::from_bytes((index as u128).to_be_bytes()),
                        incarnation: HistoryIncarnation::from_bytes([255; 16]),
                    },
                    after: SpaceSeq::new(i64::MAX as u64).unwrap(),
                })
                .collect(),
        };
        let wire = encode_pg_witness(&witness).unwrap();
        let spool = spool_with_witness(&wire, false);
        let len = spool.len() as u64;
        assert!(wire.len() > 4 * 1024 * 1024);
        let decoded = scan_postgres_spool_v1(&spool[..], len, len, 1024, |_, _| Ok(())).unwrap();
        assert_eq!(decoded.histories, witness.histories);
        witness.histories.push(witness.histories[0].clone());
        assert!(encode_pg_witness(&witness).is_err());
    }
}

#[cfg(test)]
mod sqlite_sync_tests {
    use super::*;
    use crate::dialect::sqlite::{
        open_rusqlite_checkpoint_connection, open_sqlite_writer_connection,
    };

    #[test]
    fn backup_probes_skip_completed_retirements_and_private_upload_discards() {
        for spaces in [1, 64] {
            let db = rusqlite::Connection::open_in_memory().unwrap();
            db.execute_batch(crate::schema::SQLITE_BASELINE_DDL)
                .unwrap();
            db.execute(
                "WITH RECURSIVE n(i) AS (VALUES(0) UNION ALL SELECT i+1 FROM n WHERE i+1<?1)
                 INSERT INTO spaces SELECT 's'||i,zeroblob(16),'root','s'||i,'s'||i,
                    'shared','owner','active',1,0,0,'{}',0,0 FROM n",
                [spaces],
            )
            .unwrap();
            db.execute(
                "WITH RECURSIVE n(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM n WHERE i<100000)
                 INSERT INTO blob_retirements SELECT 's'||(i%?1),'ret_'||i,zeroblob(16),
                    1,'gc',NULL,'completed',0,1 FROM n",
                [spaces],
            )
            .unwrap();
            if spaces > 1 {
                db.execute_batch(
                    "WITH RECURSIVE n(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM n WHERE i<10000)
                     INSERT INTO blob_retirements SELECT 's0','pub_'||i,zeroblob(16),
                        1,'gc',NULL,'pending',0,NULL FROM n",
                )
                .unwrap();
            }
            for analyzed in [false, true] {
                if analyzed {
                    db.execute_batch("ANALYZE").unwrap();
                }
                let check = |pending| {
                    for (sql, space, expected) in [
                        (SQLITE_CUT_RETIREMENTS, None, pending),
                        (SQLITE_SPACE_RETIREMENTS, Some("s0"), pending),
                        (SQLITE_SPACE_RETIREMENTS, Some("s1"), false),
                    ] {
                        let mut probe = db.prepare(sql).unwrap();
                        let found: bool = probe
                            .query_row(rusqlite::params_from_iter(space), |row| row.get(0))
                            .unwrap();
                        assert_eq!(found, expected);
                        let steps = probe.get_status(rusqlite::StatementStatus::VmStep);
                        assert!(
                            steps < 100,
                            "{steps} steps for {space:?}, {spaces} Spaces, analyzed={analyzed}"
                        );
                    }
                };
                check(false);
                for (id, reason) in [("ret_live", "gc"), ("pub_purge", "purge")] {
                    db.execute(
                        "INSERT INTO blob_retirements VALUES
                         ('s0',?1,zeroblob(16),1,?2,NULL,'pending',0,NULL)",
                        [id, reason],
                    )
                    .unwrap();
                    check(true);
                    db.execute(
                        "DELETE FROM blob_retirements WHERE space_id='s0' AND retirement_id=?1",
                        [id],
                    )
                    .unwrap();
                }
            }
        }
    }

    #[tokio::test]
    async fn cancellation_stops_hold_checks_and_inserts_before_the_next_space() {
        use crate::{CanonicalConfig, CanonicalRuntime, CreateSpaceSpec};
        use notarium_core::{
            auth::SpaceKind,
            epoch::DataRoot,
            ids::{FolderId, PrincipalId, SpaceSeq},
        };
        use std::sync::atomic::AtomicUsize;

        let root =
            std::env::temp_dir().join(crate::codec::new_prefixed_hex_id("hold-test-").unwrap());
        fs::create_dir(&root).unwrap();
        let (store, runtime) = CanonicalRuntime::open(CanonicalConfig::local_default(
            InstallationId::from_bytes([1; 16]),
            DataRoot::new(&root),
        ))
        .await
        .unwrap();
        for id in [1, 2] {
            store
                .create_space(CreateSpaceSpec {
                    space_id: SpaceId::from_bytes([id; 16]),
                    incarnation: HistoryIncarnation::from_bytes([id; 16]),
                    root_folder_id: FolderId::from_bytes([id; 16]),
                    slug: format!("space-{id}"),
                    kind: SpaceKind::Shared,
                    owner: PrincipalId::from_bytes([id; 16]),
                    active_epoch: LeaseEpoch::new(1).unwrap(),
                    initial_last_seq: SpaceSeq::ZERO,
                    created_at: None,
                })
                .await
                .unwrap();
        }
        let SqlDriverState::Sqlite { writer, .. } = &store.inner.sql else {
            unreachable!()
        };
        for during_scan in [true, false] {
            let cancellation = Cancellation::default();
            let inserted = Arc::new(AtomicUsize::new(0));
            {
                let mut guard = writer.lock().await;
                let conn = guard.as_mut().unwrap();
                let cancel = cancellation.clone();
                if during_scan {
                    // The first comparison cancels the caller. Checking the
                    // second Space would find a conflicting purge.
                    conn.lock_handle()
                        .await
                        .unwrap()
                        .create_collation("cancel_on_read", move |left, right| {
                            cancel.cancel();
                            left.cmp(right)
                        })
                        .unwrap();
                    sqlx::raw_sql(
                        "CREATE TEMP TABLE pending_purges(space_id TEXT COLLATE cancel_on_read, phase TEXT);
                         INSERT INTO pending_purges SELECT MAX(space_id), 'sql_erased' FROM spaces",
                    )
                    .execute(&mut *conn)
                    .await
                    .unwrap();
                } else {
                    sqlx::raw_sql("DROP TABLE temp.pending_purges")
                        .execute(&mut *conn)
                        .await
                        .unwrap();
                    let writes = inserted.clone();
                    conn.lock_handle()
                        .await
                        .unwrap()
                        .set_update_hook(move |row| {
                            if row.table == "backup_holds" {
                                writes.fetch_add(1, Ordering::SeqCst);
                                cancel.cancel();
                            }
                        });
                }
            }
            let result = open_cas_hold(
                store.clone(),
                BackupId::from_bytes([3; 16]),
                None,
                cancellation.clone(),
                tokio::time::Instant::now() + Duration::from_secs(30),
            )
            .await;
            assert!(cancellation.is_cancelled());
            assert!(matches!(
                result,
                Err(PortError::Cancelled(e)) if e.effect() == CommitEffect::NotCommitted
            ));
            assert_eq!(inserted.load(Ordering::SeqCst), usize::from(!during_scan));
            let mut guard = writer.lock().await;
            let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM backup_holds")
                .fetch_one(guard.as_mut().unwrap())
                .await
                .unwrap();
            assert_eq!(count, 0);
        }
        drop(store);
        runtime.shutdown().await.unwrap();
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn schema_warm_returns_while_an_exclusive_writer_owns_the_file() {
        let root =
            std::env::temp_dir().join(crate::codec::new_prefixed_hex_id("schema-warm-").unwrap());
        std::fs::create_dir(&root).unwrap();
        let path = root.join("main.sqlite");
        let writer = rusqlite::Connection::open(&path).unwrap();
        writer
            .execute_batch(
                "PRAGMA journal_mode=WAL; CREATE TABLE data(v INTEGER);
             PRAGMA locking_mode=EXCLUSIVE; BEGIN EXCLUSIVE; INSERT INTO data VALUES(1);",
            )
            .unwrap();

        let reader = rusqlite::Connection::open_with_flags(
            &path,
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
        )
        .unwrap();
        reader.busy_timeout(Duration::ZERO).unwrap();
        let blocked = reader
            .query_row("SELECT 1 FROM main.sqlite_schema LIMIT 1", [], |_| Ok(()))
            .unwrap_err();
        assert_eq!(
            blocked.sqlite_error_code(),
            Some(rusqlite::ErrorCode::DatabaseBusy)
        );
        let initial_timeout_ms = 30_000_u32;
        reader
            .busy_timeout(Duration::from_millis(initial_timeout_ms.into()))
            .unwrap();

        let (started, start) = mpsc::sync_channel(0);
        let (finished, finish) = mpsc::channel();
        let worker = std::thread::spawn(move || {
            started.send(()).unwrap();
            let result = warm_sqlite_backup_schema(
                &reader,
                &[
                    SQLITE_CUT_SCHEMA,
                    SQLITE_CUT_HISTORIES,
                    SQLITE_CUT_RETIREMENTS,
                ],
            );
            let restored: u32 = reader
                .pragma_query_value(None, "busy_timeout", |row| row.get(0))
                .unwrap();
            finished
                .send((result, restored, reader.is_autocommit()))
                .unwrap();
        });
        start.recv().unwrap();
        let observed = finish.recv_timeout(Duration::from_secs(3));
        // An unguarded schema read may still be waiting. Release its writer before joining.
        drop(writer);
        let joined = worker.join();
        std::fs::remove_dir_all(root).unwrap();
        joined.unwrap();
        let (result, timeout_ms, autocommit) = observed.expect("schema warm waited for the writer");
        result.unwrap();
        assert_eq!(timeout_ms, initial_timeout_ms);
        assert!(autocommit);
    }

    #[tokio::test]
    async fn disk_writers_and_checkpoint_request_full_hardware_sync() {
        let root = std::env::temp_dir().join(format!(
            "notarium-sync-{}",
            hex::encode(crate::codec::csprng_16().unwrap())
        ));
        std::fs::create_dir(&root).unwrap();
        let path = root.join("main.sqlite");
        let mut sql = open_sqlite_writer_connection(&path).await.unwrap();
        const FLAGS: &str =
            "SELECT synchronous, fullfsync FROM pragma_synchronous, pragma_fullfsync";
        let flags: (i64, i64) = sqlx::query_as(FLAGS).fetch_one(&mut sql).await.unwrap();
        assert_eq!(flags, (2, 1));
        let target = root.join("backup.sqlite");
        std::fs::File::create(&target).unwrap();
        for conn in [
            open_rusqlite_checkpoint_connection(&path).unwrap(),
            open_sqlite_backup_destination(&target).unwrap(),
        ] {
            let flags: (i64, i64) = conn
                .query_row(FLAGS, [], |r| Ok((r.get(0)?, r.get(1)?)))
                .unwrap();
            assert_eq!(flags, (2, 1));
        }
        sqlx::Connection::close(sql).await.unwrap();
        std::fs::remove_dir_all(root).unwrap();
    }
}
