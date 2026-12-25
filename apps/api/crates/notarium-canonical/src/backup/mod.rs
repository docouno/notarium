#[cfg(all(test, target_os = "linux"))]
mod file_tests;
mod materialize;
pub use materialize::import_postgres_spool;
mod ownership;
mod phase;
mod pool;
#[doc(hidden)]
pub use pool::BoundedIoPool;
mod restore;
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

mod participant;
mod pg_spool;
mod sql;
mod sqlite_worker;

pub(crate) use participant::CancelOnDrop;
#[cfg(test)]
use participant::open_cas_hold;
use participant::{
    CanonicalBackupSnapshot, CanonicalPausedBackup, CanonicalPreparedBackup, CapturedSpool,
};
#[cfg(any(test, feature = "test-support"))]
pub use pg_spool::scan_postgres_spool_v1;
use pg_spool::{
    PG_BACKUP_BARRIER_SQL, PgPreparedSource, open_backup_connection, pin_and_read_pg_witness,
    read_postgres_spool, rollback_backup_connection, stream_postgres_spool_v1,
    verified_spool_tables, warm_pg_backup_barrier, warm_pg_backup_connection,
};
pub use pg_spool::{
    chat_reference_occurrences, decode_postgres_spool_v1, decode_postgres_spool_v1_bounded,
    scan_postgres_spool_v1_with_checkpoints, verify_schema_witness,
};
use sql::{
    acquire_owned_hold, apply_restore_cursor_tx, delete_backup_hold_rows,
    load_restored_room_fences, recover_restored_gc, retry_local_hold_release,
    validate_restore_cursor_tx,
};
use sqlite_worker::{
    AbortBackupWatcher, SQLITE_CUT_RETIREMENTS, SQLITE_SPACE_RETIREMENTS, SqliteBackupWorkerHandle,
    SqliteWorkerCmd, pending_retirement_at_cut,
};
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
        TemporaryBackupOwner, TemporaryBackupSpool,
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
    sql_exec::{BackendConn, on_backend},
    wal::BackupWalPinGuard,
    writer::WriterSafePointGuard,
};

pub const POSTGRES_SPOOL_V1_MAGIC: &[u8] = b"NOTARIUM_PG_SPOOL_V1\n";
/// Source-worker operational tables omitted from captured SQLite and PostgreSQL
/// backup spools (ordered children before parents for SQLite DELETE).
pub(super) const CAPTURE_TRANSIENT_TABLES: &[&str] = &[
    "archive_export_shadows",
    "archive_export_cuts",
    "backup_holds",
    "archive_artifacts",
    "archive_import_sources",
    "archive_uploads",
];
pub const PG_SLICE_MAX_BYTES: usize = 64 * 1024;
// PostgreSQL must store each restored checkpoint as a single bytea.
// Leave room for the varlena header below the one-GiB allocation limit.
const MAX_PG_SNAPSHOT_BYTES: u64 = (1 << 30) - 8;
// Named MessagePack includes the scope field names, 35-byte Space ID,
// sixteen two-byte incarnation values and a 64-bit sequence per history.
const PG_WITNESS_BYTES: usize = 256 + MAX_BACKUP_SPACES * 128;

fn encode_pg_witness(witness: &BackupWitness) -> Result<Vec<u8>, PortError> {
    // Even the largest named MessagePack cursor occupies only 116 bytes.
    // Cap geometric growth of the encoded buffer while the writer is active.
    const ENCODE_BYTES: usize = 8 * 1024 * 1024 - pg_spool::PG_SPOOL_WRITER_BYTES;
    check_pg_witness(witness)?;
    encode_msgpack_bounded::<ENCODE_BYTES>(witness, "pg_spool_witness")?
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

const PG_SPOOL_INLINE_BYTES: usize = 16 * 1024;
const PG_SPOOL_SHORT_COL_BUDGET_BYTES: usize = 256;
// Keep page fetch + stream I/O + slice buffers strictly within the 8 MiB
// exporter working-buffer ceiling.
const PG_SPOOL_PAGE_BUDGET_BYTES: usize = 7 * 1024 * 1024;
const PG_SPOOL_MIN_PAGE_ROWS: usize = 16;
const PG_SPOOL_MAX_PAGE_ROWS: usize = 256;
const BACKUP_CLEANUP_GRACE: Duration = Duration::from_secs(5);

fn is_large_spool_column(name: &str) -> bool {
    name.ends_with("_json")
        || name.ends_with("_msgpack")
        || name.ends_with("_text")
        || name.ends_with("_blob")
        || name.ends_with("_bytes")
        || matches!(
            name,
            "title"
                | "title_fold"
                | "old_title_norm"
                | "display_name"
                | "description"
                | "payload"
                | "thread_title"
                | "quarantine_reason"
                | "last_safe_error"
                | "rel_path"
                | "path_key"
        )
}

fn pg_spool_inline_limit(name: &str) -> usize {
    if is_large_spool_column(name) {
        PG_SPOOL_INLINE_BYTES
    } else {
        PG_SPOOL_SHORT_COL_BUDGET_BYTES
    }
}

fn pg_spool_page_rows(table: TableSpec) -> usize {
    let mut max_row_inline = 0usize;
    for column in table.columns {
        match column.kind {
            LogicalColKind::Int => max_row_inline += 8,
            LogicalColKind::Text | LogicalColKind::Bytes => {
                max_row_inline += pg_spool_inline_limit(column.name) + 16;
            }
        }
    }
    (PG_SPOOL_PAGE_BUDGET_BYTES / max_row_inline.max(1))
        .clamp(PG_SPOOL_MIN_PAGE_ROWS, PG_SPOOL_MAX_PAGE_ROWS)
}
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
    pub fn extension(self) -> &'static str {
        match self {
            Self::SqliteSnapshotV1 => "sqlite",
            Self::PostgresSpoolV1 => "pgspool",
        }
    }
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
        use cap_fs_ext::{DirExt, MetadataExt};
        use cap_std::{
            ambient_authority,
            fs::{Dir, PermissionsExt},
        };
        use std::os::unix::fs::DirBuilderExt;
        let mut builder = fs::DirBuilder::new();
        builder.recursive(true).mode(0o700);
        builder
            .create(path)
            .map_err(|err| internal_not_committed("create_backup_spool_dir", err.to_string()))?;
        let parent = path.parent().ok_or_else(|| {
            internal_not_committed("open_backup_spool_parent", "spool path has no parent")
        })?;
        let name = path.file_name().ok_or_else(|| {
            internal_not_committed("open_backup_spool_name", "spool path has no file name")
        })?;
        let parent_dir = Dir::open_ambient_dir(parent, ambient_authority())
            .map_err(|err| internal_not_committed("open_backup_spool_parent", err.to_string()))?;
        let dir = parent_dir
            .open_dir_nofollow(name)
            .map_err(|err| internal_not_committed("open_backup_spool_dir", err.to_string()))?;
        let dir_meta = dir
            .dir_metadata()
            .map_err(|err| internal_not_committed("stat_backup_spool_dir", err.to_string()))?;
        let std_meta = fs::symlink_metadata(path)
            .map_err(|err| internal_not_committed("stat_backup_spool_dir", err.to_string()))?;
        let expected_uid = rustix::process::geteuid().as_raw();
        if !dir_meta.is_dir()
            || !std_meta.is_dir()
            || std::os::unix::fs::MetadataExt::uid(&std_meta) != expected_uid
            || dir_meta.permissions().mode() & 0o077 != 0
            || (dir_meta.dev(), dir_meta.ino()) != (std_meta.dev(), std_meta.ino())
        {
            return Err(internal_not_committed(
                "private_backup_spool_required",
                "backup spool directory must be private and owned by current user",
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

#[cfg(unix)]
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

#[cfg(not(unix))]
fn fsync_parent_dir(_path: &Path) -> Result<(), PortError> {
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
    // Hold the local CAS/data-root operation gate so an interrupted
    // `CanonicalRuntime::open` drains spool recovery before releasing
    // `DataRootOwnerLock`.
    let guard = crate::blobs::acquire_local_cas_read_gate(&store.inner.local_cas_op_gate).await?;
    let store = store.clone();
    pool::run_io("recover_backup_dir", move || {
        let _guard = guard;
        let dir = resolve_spool_dir(&store.inner)?;
        ownership::recover_directory(&store, &dir)
    })
    .await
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
}
