use std::{
    future::Future,
    path::{Path, PathBuf},
    pin::Pin,
    sync::{
        Arc, Condvar, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use notarium_core::{
    classes::DocClass,
    error::{CommitEffect, PortError},
    ids::*,
    model::Lifecycle,
    ports::{ChatThreadKind, MemorySlotBinding},
};
use rusqlite::{
    Connection, OpenFlags,
    types::{ToSql, ToSqlOutput, ValueRef},
};
use serde::{Deserialize, Serialize};
use sqlx::{
    AssertSqlSafe, Connection as _, PgConnection, PgPool, Postgres, Row, pool::PoolConnection,
    postgres::PgArguments, query::Query,
};
use tokio::{runtime::Handle, sync::Semaphore};

use super::{deadline, failure, internal, invalid_row};

const READ_LIMIT: Duration = Duration::from_millis(240);
const PG_READ_LIMIT: Duration = Duration::from_millis(240);
const READERS: usize = 8;
const WAL_LIMIT: u64 = 64 * 1024 * 1024;
const SQLITE_IN_PAD_MAX: usize = 256;
// PostgreSQL identifier limit (NAMEDATALEN - 1 = 63) minus "_g" and max u64 digits (19).
const MAX_SCHEMA_PREFIX_LEN: usize = 42;

#[derive(Clone, Copy)]
pub(super) enum Kind {
    Integer,
    Text,
    Bytes,
}

impl Kind {
    pub(super) fn ddl(self, postgres: bool) -> &'static str {
        match self {
            Self::Integer => "BIGINT",
            Self::Text if postgres => "TEXT COLLATE \"C\"",
            Self::Text => "TEXT",
            Self::Bytes if postgres => "BYTEA",
            Self::Bytes => "BLOB",
        }
    }

    fn null(self) -> SqlValue {
        match self {
            Self::Integer => SqlValue::Integer(None),
            Self::Text => SqlValue::Text(None),
            Self::Bytes => SqlValue::Bytes(None),
        }
    }

    fn sqlite(self, row: &rusqlite::Row<'_>, column: usize) -> rusqlite::Result<SqlValue> {
        Ok(match self {
            Self::Integer => SqlValue::Integer(row.get(column)?),
            Self::Text => SqlValue::Text(row.get(column)?),
            Self::Bytes => SqlValue::Bytes(row.get(column)?),
        })
    }

    fn postgres(self, row: &sqlx::postgres::PgRow, column: usize) -> sqlx::Result<SqlValue> {
        Ok(match self {
            Self::Integer => SqlValue::Integer(row.try_get(column)?),
            Self::Text => SqlValue::Text(row.try_get(column)?),
            Self::Bytes => SqlValue::Bytes(row.try_get(column)?),
        })
    }
}

pub(super) struct Column {
    pub name: &'static str,
    pub kind: Kind,
    pub nullable: bool,
}

#[derive(Clone, Debug, Eq, Hash, PartialEq, Serialize, Deserialize)]
pub(super) enum SqlValue {
    Integer(Option<i64>),
    Text(Option<String>),
    Bytes(Option<Vec<u8>>),
    IntArray(Vec<i64>),
    TextArray(Vec<String>),
    OutOfRange,
}

impl ToSql for SqlValue {
    fn to_sql(&self) -> rusqlite::Result<ToSqlOutput<'_>> {
        Ok(ToSqlOutput::Borrowed(match self {
            Self::Integer(Some(value)) => ValueRef::Integer(*value),
            Self::Text(Some(value)) => ValueRef::Text(value.as_bytes()),
            Self::Bytes(Some(value)) => ValueRef::Blob(value),
            Self::Integer(None) | Self::Text(None) | Self::Bytes(None) => ValueRef::Null,
            Self::IntArray(_) | Self::TextArray(_) => return Err(rusqlite::Error::InvalidQuery),
            Self::OutOfRange => return Err(rusqlite::Error::IntegralValueOutOfRange(0, i64::MAX)),
        }))
    }
}

pub(super) trait SqlColumn: Sized {
    const KIND: Kind;
    const NULLABLE: bool = false;

    fn value(&self) -> SqlValue;
    fn read(value: SqlValue) -> Result<Self, PortError>;
}

pub(super) fn value<T: SqlColumn>(value: &T) -> SqlValue {
    value.value()
}

impl<T: SqlColumn> SqlColumn for Option<T> {
    const KIND: Kind = T::KIND;
    const NULLABLE: bool = true;
    fn value(&self) -> SqlValue {
        self.as_ref()
            .map_or_else(|| T::KIND.null(), SqlColumn::value)
    }
    fn read(value: SqlValue) -> Result<Self, PortError> {
        if matches!(
            value,
            SqlValue::Integer(None) | SqlValue::Text(None) | SqlValue::Bytes(None)
        ) {
            Ok(None)
        } else {
            T::read(value).map(Some)
        }
    }
}

macro_rules! integer {
    ($($ty:ty),* $(,)?) => {
        $(impl SqlColumn for $ty {
            const KIND: Kind = Kind::Integer;
            fn value(&self) -> SqlValue {
                match i64::try_from(*self) {
                    Ok(value) => SqlValue::Integer(Some(value)),
                    Err(_) => SqlValue::OutOfRange,
                }
            }
            fn read(value: SqlValue) -> Result<Self, PortError> {
                <$ty>::try_from(i64::read(value)?).map_err(|_| invalid_row())
            }
        })*
    };
}
integer!(u16, u32, u64);

impl SqlColumn for i64 {
    const KIND: Kind = Kind::Integer;
    fn value(&self) -> SqlValue {
        SqlValue::Integer(Some(*self))
    }
    fn read(value: SqlValue) -> Result<Self, PortError> {
        match value {
            SqlValue::Integer(Some(value)) => Ok(value),
            _ => Err(invalid_row()),
        }
    }
}

impl SqlColumn for bool {
    const KIND: Kind = Kind::Integer;
    fn value(&self) -> SqlValue {
        i64::from(*self).value()
    }
    fn read(value: SqlValue) -> Result<Self, PortError> {
        match i64::read(value)? {
            0 => Ok(false),
            1 => Ok(true),
            _ => Err(invalid_row()),
        }
    }
}

impl SqlColumn for String {
    const KIND: Kind = Kind::Text;
    fn value(&self) -> SqlValue {
        SqlValue::Text(Some(self.clone()))
    }
    fn read(value: SqlValue) -> Result<Self, PortError> {
        match value {
            SqlValue::Text(Some(value)) => Ok(value),
            _ => Err(invalid_row()),
        }
    }
}

impl SqlColumn for Vec<u8> {
    const KIND: Kind = Kind::Bytes;
    fn value(&self) -> SqlValue {
        SqlValue::Bytes(Some(self.clone()))
    }
    fn read(value: SqlValue) -> Result<Self, PortError> {
        match value {
            SqlValue::Bytes(Some(value)) => Ok(value),
            _ => Err(invalid_row()),
        }
    }
}

// This immutable binding is projected with the note. Its category and target
// remain authoritative even when the file is renamed.
impl SqlColumn for MemorySlotBinding {
    const KIND: Kind = Kind::Bytes;
    fn value(&self) -> SqlValue {
        super::records::encode(self)
            .map_or(SqlValue::OutOfRange, |bytes| SqlValue::Bytes(Some(bytes)))
    }

    fn read(value: SqlValue) -> Result<Self, PortError> {
        super::records::decode(&Vec::<u8>::read(value)?)
    }
}

macro_rules! counters {
    ($($ty:ty),* $(,)?) => {
        $(impl SqlColumn for $ty {
            const KIND: Kind = Kind::Integer;
            fn value(&self) -> SqlValue {
                self.get().value()
            }
            fn read(value: SqlValue) -> Result<Self, PortError> {
                <$ty>::new(u64::read(value)?).map_err(Into::into)
            }
        })*
    };
}
counters!(SpaceSeq, ThreadEntrySeq, ProjectionGeneration);

macro_rules! text_id {
    ($($ty:ty),* $(,)?) => {
        $(impl SqlColumn for $ty {
            const KIND: Kind = Kind::Text;
            fn value(&self) -> SqlValue {
                SqlValue::Text(Some(self.as_str().to_owned()))
            }
            fn read(value: SqlValue) -> Result<Self, PortError> {
                <$ty>::parse(&String::read(value)?).map_err(|_| invalid_row())
            }
        })*
    };
}
text_id!(
    SpaceId,
    NoteId,
    FolderId,
    ViewKey,
    RevisionId,
    ChatThreadId,
    PrincipalId
);

impl SqlColumn for ClusterId {
    const KIND: Kind = Kind::Text;
    fn value(&self) -> SqlValue {
        SqlValue::Text(Some(self.as_str().to_owned()))
    }
    fn read(value: SqlValue) -> Result<Self, PortError> {
        ClusterId::parse_v1(&String::read(value)?).map_err(|_| invalid_row())
    }
}

macro_rules! fixed_bytes {
    ($($ty:ty),* $(,)?) => {
        $(impl SqlColumn for $ty {
            const KIND: Kind = Kind::Bytes;
            fn value(&self) -> SqlValue {
                SqlValue::Bytes(Some(self.as_bytes().to_vec()))
            }
            fn read(value: SqlValue) -> Result<Self, PortError> {
                let bytes = Vec::<u8>::read(value)?.try_into().map_err(|_| invalid_row())?;
                Ok(<$ty>::from_bytes(bytes))
            }
        })*
    };
}
fixed_bytes!(HistoryIncarnation, ContentDigest);

macro_rules! text_enum {
    ($ty:ident {$($v:ident => $name:literal),+}) => {
        impl SqlColumn for $ty {
            const KIND: Kind = Kind::Text;
            fn value(&self) -> SqlValue {
                let name = match self { $(Self::$v => $name),+ };
                SqlValue::Text(Some(name.to_owned()))
            }
            fn read(value: SqlValue) -> Result<Self, PortError> {
                match String::read(value)?.as_str() {
                    $($name => Ok(Self::$v),)+
                    _ => Err(invalid_row()),
                }
            }
        }
    };
}
text_enum!(DocClass {
    UserDoc => "user-doc", EncryptedNote => "encrypted-note", AgentMemory => "agent-memory",
    Skill => "skill", Profile => "profile"
});
text_enum!(Lifecycle { Active => "active", Trashed => "trashed", Purged => "purged" });
text_enum!(ChatThreadKind { Personal => "personal", SpaceGroup => "space_group", KeeperLog => "keeper_log" });

pub(super) trait SqlRecord: Sized {
    const TABLE: &'static str;
    const COLUMNS: &'static [Column];
    const KEY: &'static [&'static str];

    fn values(&self) -> Vec<SqlValue>;
    fn key(&self) -> Vec<SqlValue>;
    fn read(values: Vec<SqlValue>) -> Result<Self, PortError>;

    fn columns() -> String {
        Self::COLUMNS
            .iter()
            .map(|column| column.name)
            .collect::<Vec<_>>()
            .join(", ")
    }

    fn kinds() -> Vec<Kind> {
        Self::COLUMNS.iter().map(|column| column.kind).collect()
    }
}

pub(super) fn placeholders(count: usize) -> String {
    std::iter::repeat_n("?", count)
        .collect::<Vec<_>>()
        .join(", ")
}

/// Pads a small SQLite `IN (...)` list to the next power of two by repeating
/// the final element so `prepare_cached` keeps at most 9 statement shapes.
pub(super) fn pad_sqlite_in<T: Clone>(items: &[T]) -> Vec<T> {
    let Some(last) = items.last() else {
        return Vec::new();
    };
    if items.len() > SQLITE_IN_PAD_MAX {
        return items.to_vec();
    }
    let target = items.len().next_power_of_two().min(SQLITE_IN_PAD_MAX);
    let mut padded = Vec::with_capacity(target);
    padded.extend_from_slice(items);
    padded.resize(target, last.clone());
    padded
}

pub(super) fn key_filter<R: SqlRecord>() -> String {
    R::KEY
        .iter()
        .map(|column| format!("{column} = ?"))
        .collect::<Vec<_>>()
        .join(" AND ")
}

#[cfg(test)]
#[derive(Default)]
struct ReadWork {
    transactions: std::sync::atomic::AtomicUsize,
    progress_calls: std::sync::atomic::AtomicUsize,
}

#[cfg(unix)]
fn sqlite_file_id(path: &Path) -> Option<(u64, u64)> {
    use std::os::unix::fs::MetadataExt;
    let file = std::fs::symlink_metadata(path).ok()?;
    (file.is_file() && file.len() != 0).then(|| (file.dev(), file.ino()))
}

fn sqlite_metadata(path: &Path) -> Result<Option<std::fs::Metadata>, PortError> {
    match std::fs::symlink_metadata(path) {
        Ok(meta) => Ok(Some(meta)),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(_) => Err(internal("projection_generation_inventory")),
    }
}

fn sqlite_sidecar(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(suffix);
    name.into()
}

/// A WAL can contain committed rows and a rollback journal can contain their
/// before-images. Even an empty journal can already belong to a live writer.
pub(super) fn sqlite_main_present(path: &Path) -> Result<bool, PortError> {
    let directory = path.parent().ok_or_else(invalid_row)?;
    if sqlite_metadata(directory)?.is_some_and(|meta| !meta.is_dir()) {
        return Err(invalid_row());
    }
    let present = match sqlite_metadata(path)? {
        Some(meta) if !meta.is_file() => return Err(invalid_row()),
        Some(meta) => meta.len() != 0,
        None => false,
    };
    for suffix in ["-wal", "-journal", "-shm"] {
        if let Some(meta) = sqlite_metadata(&sqlite_sidecar(path, suffix))? {
            if !meta.is_file() {
                return Err(invalid_row());
            }
            if !present && suffix != "-shm" {
                return Err(super::not_ready());
            }
        }
    }
    Ok(present)
}

struct SqliteDatabase {
    #[cfg(unix)]
    file_id: (u64, u64),
    #[cfg(windows)]
    file_id: same_file::Handle,
    #[cfg(test)]
    read_work: Arc<ReadWork>,
    path: PathBuf,
    writer: Mutex<Connection>,
    readers: Mutex<Vec<Connection>>,
    permits: Arc<Semaphore>,
    checkpoint: Arc<CheckpointGate>,
    wal: PathBuf,
}

#[derive(Default)]
struct CheckpointGate {
    state: Mutex<CheckpointState>,
    changed: Condvar,
}

#[derive(Default)]
struct CheckpointState {
    active_readers: usize,
    draining: bool,
}

impl CheckpointGate {
    fn admit(
        &self,
        deadline_at: Instant,
        aborted: &AtomicBool,
    ) -> Result<CheckpointLease<'_>, PortError> {
        let mut state = self
            .state
            .lock()
            .map_err(|_| internal("projection_checkpoint_gate"))?;
        while state.draining {
            if aborted.load(Ordering::Acquire) {
                return Err(deadline());
            }
            let remaining = deadline_at
                .checked_duration_since(Instant::now())
                .ok_or_else(deadline)?;
            let (updated, wait) = self
                .changed
                .wait_timeout(state, remaining)
                .map_err(|_| internal("projection_checkpoint_gate"))?;
            if wait.timed_out() || aborted.load(Ordering::Acquire) {
                return Err(deadline());
            }
            state = updated;
        }
        state.active_readers += 1;
        Ok(CheckpointLease {
            gate: self,
            writer: false,
        })
    }

    fn wake_all(&self) {
        if let Ok(_state) = self.state.lock() {
            self.changed.notify_all();
        }
    }

    /// Only the single derived writer calls this method. It closes admission
    /// before waiting for old transactions to release their WAL snapshots.
    fn checkpoint(&self) -> Result<CheckpointLease<'_>, PortError> {
        let mut state = self
            .state
            .lock()
            .map_err(|_| internal("projection_checkpoint_gate"))?;
        while state.draining {
            state = self
                .changed
                .wait(state)
                .map_err(|_| internal("projection_checkpoint_gate"))?;
        }
        state.draining = true;
        while state.active_readers != 0 {
            state = match self.changed.wait(state) {
                Ok(updated) => updated,
                Err(poisoned) => {
                    let mut guard = poisoned.into_inner();
                    guard.draining = false;
                    self.changed.notify_all();
                    return Err(internal("projection_checkpoint_gate"));
                }
            };
        }
        Ok(CheckpointLease {
            gate: self,
            writer: true,
        })
    }
}

struct CheckpointLease<'a> {
    gate: &'a CheckpointGate,
    writer: bool,
}

impl Drop for CheckpointLease<'_> {
    fn drop(&mut self) {
        if let Ok(mut state) = self.gate.state.lock() {
            if self.writer {
                state.draining = false;
                self.gate.changed.notify_all();
            } else {
                state.active_readers -= 1;
                if state.draining && state.active_readers == 0 {
                    self.gate.changed.notify_all();
                }
            }
        }
    }
}

struct ReaderGuard<'a> {
    sqlite: &'a SqliteDatabase,
    reader: Option<Connection>,
}

impl Drop for ReaderGuard<'_> {
    fn drop(&mut self) {
        let Some(reader) = self.reader.take() else {
            return;
        };
        let _ = reader.progress_handler(0, None::<fn() -> bool>);
        if !reader.is_autocommit() && reader.execute_batch("ROLLBACK").is_err() {
            // Drop the tainted connection and replace it with a clean reader.
            drop(reader);
            if let Ok(replacement) = open_reader(&self.sqlite.path)
                && let Ok(mut pool) = self.sqlite.readers.lock()
            {
                pool.push(replacement);
            }
            return;
        }
        if let Ok(mut pool) = self.sqlite.readers.lock() {
            pool.push(reader);
        }
    }
}

enum Backend {
    Sqlite(Box<SqliteDatabase>),
    Postgres { pool: PgPool, schema: String },
}

pub(super) struct Database(Backend);

pub(super) type SqlFuture<'a, T> = Pin<Box<dyn Future<Output = Result<T, PortError>> + Send + 'a>>;

impl Database {
    #[cfg(test)]
    pub(super) fn sqlite_read_work(&self) -> (usize, usize) {
        let Backend::Sqlite(sqlite) = &self.0 else {
            panic!("expected SQLite fixture")
        };
        (
            sqlite.read_work.transactions.swap(0, Ordering::Relaxed),
            sqlite.read_work.progress_calls.swap(0, Ordering::Relaxed),
        )
    }

    #[cfg(any(test, feature = "test-support"))]
    pub(super) fn sqlite_path(&self) -> Option<&Path> {
        match &self.0 {
            Backend::Sqlite(sqlite) => Some(&sqlite.path),
            Backend::Postgres { .. } => None,
        }
    }

    /// Evicts SQLite user-space page caches (`PRAGMA shrink_memory`) across all
    /// pooled reader and writer connections without tearing down the connection
    /// pool, so cold-board benchmarks read from OS/disk rather than warm SQLite
    /// page caches while remaining comparable to PostgreSQL's persistent pool.
    #[cfg(any(test, feature = "test-support"))]
    pub(super) fn evict_sqlite_cache(&self) {
        if let Backend::Sqlite(sqlite) = &self.0 {
            if let Ok(mut readers) = sqlite.readers.lock() {
                for conn in readers.iter_mut() {
                    let _ = conn.execute_batch("PRAGMA shrink_memory;");
                }
            }
            if let Ok(writer) = sqlite.writer.lock() {
                let _ = writer.execute_batch("PRAGMA shrink_memory;");
            }
        }
    }

    pub(super) fn is_postgres(&self) -> bool {
        matches!(&self.0, Backend::Postgres { .. })
    }

    pub(super) fn postgres_config(&self) -> Option<(PgPool, &str)> {
        match &self.0 {
            Backend::Postgres { pool, schema } => Some((pool.clone(), schema)),
            Backend::Sqlite(_) => None,
        }
    }

    /// Refreshes PostgreSQL planner statistics on the active generation's
    /// derived tables after a bulk cold seed so subsequent ordered keyset scans
    /// pick B-tree indexes instead of blind bitmap scans and sorts.
    pub(super) async fn analyze_postgres(&self) {
        let Backend::Postgres { pool, schema } = &self.0 else {
            return;
        };
        let Ok(schema) = validate_identifier(schema) else {
            return;
        };
        let sql = format!(
            "ANALYZE \"{schema}\".projected_notes, \"{schema}\".projected_folders, \
             \"{schema}\".projected_note_links, \"{schema}\".candidate_lookup_keys, \
             \"{schema}\".projected_view_ranks, \"{schema}\".projected_note_aliases, \
             \"{schema}\".projected_folder_aliases, \"{schema}\".chat_note_refs"
        );
        if let Err(error) = sqlx::raw_sql(AssertSqlSafe(sql.as_str()))
            .execute(pool)
            .await
        {
            tracing::debug!(?error, "best-effort derived PostgreSQL ANALYZE skipped");
        }
    }

    pub(super) fn owns_sqlite_file(&self, path: &Path) -> bool {
        let Backend::Sqlite(sqlite) = &self.0 else {
            return false;
        };
        #[cfg(unix)]
        {
            sqlite_file_id(path) == Some(sqlite.file_id)
        }
        #[cfg(windows)]
        {
            std::fs::symlink_metadata(path).is_ok_and(|meta| meta.is_file() && meta.len() != 0)
                && same_file::Handle::from_path(path).is_ok_and(|current| current == sqlite.file_id)
        }
        #[cfg(not(any(unix, windows)))]
        {
            let _ = (sqlite, path);
            false
        }
    }

    pub(super) async fn open_sqlite(path: PathBuf) -> Result<Self, PortError> {
        Self::sqlite_connections(path, true).await
    }

    pub(super) async fn existing_sqlite_writer(path: PathBuf) -> Result<Self, PortError> {
        Self::sqlite_connections(path, false).await
    }

    async fn sqlite_connections(path: PathBuf, initialize: bool) -> Result<Self, PortError> {
        tokio::task::spawn_blocking(move || {
            let directory = path.parent().ok_or_else(invalid_row)?;
            let mut flags = OpenFlags::SQLITE_OPEN_READ_WRITE
                | OpenFlags::SQLITE_OPEN_NO_MUTEX
                | OpenFlags::SQLITE_OPEN_NOFOLLOW;
            if initialize {
                flags |= OpenFlags::SQLITE_OPEN_CREATE;
                std::fs::create_dir_all(directory)
                    .map_err(|_| internal("projection_sqlite_directory"))?;
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    std::fs::set_permissions(directory, std::fs::Permissions::from_mode(0o700))
                        .map_err(|_| internal("projection_sqlite_permissions"))?;
                }
                #[cfg(target_os = "linux")]
                suppress_access_times(directory);
            } else if !sqlite_main_present(&path)? {
                return Err(super::not_ready());
            }
            let writer = Connection::open_with_flags(&path, flags).map_err(sqlite_error)?;
            #[cfg(unix)]
            if initialize {
                use std::os::unix::fs::PermissionsExt;
                std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))
                    .map_err(|_| internal("projection_sqlite_permissions"))?;
            }
            writer
                .busy_timeout(Duration::from_secs(5))
                .map_err(sqlite_error)?;
            writer.set_prepared_statement_cache_capacity(128);
            writer
                .execute_batch(
                    "PRAGMA journal_mode=WAL;
                 PRAGMA synchronous=NORMAL;
                 PRAGMA secure_delete=ON;
                 PRAGMA foreign_keys=ON;
                 PRAGMA wal_autocheckpoint=0;
                 PRAGMA journal_size_limit=67108864;
                 PRAGMA temp_store=MEMORY;",
                )
                .map_err(sqlite_error)?;
            let mode: String = writer
                .query_row("PRAGMA journal_mode", [], |r| r.get(0))
                .map_err(sqlite_error)?;
            let secure_delete: i64 = writer
                .query_row("PRAGMA secure_delete", [], |r| r.get(0))
                .map_err(sqlite_error)?;
            if mode != "wal" || secure_delete != 1 {
                return Err(internal("projection_sqlite_pragmas"));
            }
            let count = if initialize { READERS } else { 0 };
            let mut readers = Vec::with_capacity(count);
            for _ in 0..count {
                readers.push(open_reader(&path)?);
            }
            let wal = sqlite_sidecar(&path, "-wal");
            Ok(Self(Backend::Sqlite(Box::new(SqliteDatabase {
                #[cfg(unix)]
                file_id: {
                    use std::os::unix::fs::MetadataExt;
                    let metadata = std::fs::symlink_metadata(&path).map_err(|_| invalid_row())?;
                    if !metadata.is_file() {
                        return Err(invalid_row());
                    }
                    (metadata.dev(), metadata.ino())
                },
                #[cfg(windows)]
                file_id: same_file::Handle::from_path(&path).map_err(|_| invalid_row())?,
                #[cfg(test)]
                read_work: Arc::default(),
                path,
                writer: Mutex::new(writer),
                readers: Mutex::new(readers),
                permits: Arc::new(Semaphore::new(count)),
                checkpoint: Arc::new(CheckpointGate::default()),
                wal,
            }))))
        })
        .await
        .map_err(join_error)?
    }

    pub(super) fn existing_postgres(pool: PgPool, schema: &str) -> Result<Self, PortError> {
        let schema = validate_identifier(schema)?.to_owned();
        Ok(Self(Backend::Postgres { pool, schema }))
    }

    pub(super) async fn open_postgres(pool: PgPool, schema: &str) -> Result<Self, PortError> {
        let schema = validate_identifier(schema)?.to_owned();
        let mut tx = pool.begin().await.map_err(postgres_error)?;
        sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 251850))")
            .bind(&schema)
            .execute(&mut *tx)
            .await
            .map_err(postgres_error)?;
        let ddl = format!("CREATE SCHEMA IF NOT EXISTS \"{schema}\"");
        sqlx::query(AssertSqlSafe(ddl.as_str()))
            .execute(&mut *tx)
            .await
            .map_err(postgres_error)?;
        tx.commit().await.map_err(commit_error)?;
        Ok(Self(Backend::Postgres { pool, schema }))
    }

    pub(super) async fn write<T, F>(
        self: &Arc<Self>,
        scrub_wal: bool,
        operation: F,
    ) -> Result<T, PortError>
    where
        F: for<'a> FnOnce(SqlTransaction<'a>) -> SqlFuture<'a, T> + Send + 'static,
        T: Send + 'static,
    {
        self.write_adaptive((), move |tx| {
            Box::pin(async move { operation(tx).await.map(|value| (value, scrub_wal)) })
        })
        .await
    }

    pub(super) async fn write_adaptive<T, F>(
        self: &Arc<Self>,
        hold: impl Send + 'static,
        operation: F,
    ) -> Result<T, PortError>
    where
        F: for<'a> FnOnce(SqlTransaction<'a>) -> SqlFuture<'a, (T, bool)> + Send + 'static,
        T: Send + 'static,
    {
        match &self.0 {
            Backend::Postgres { pool, schema } => {
                struct CloseOnDirtyPg(Option<sqlx::pool::PoolConnection<sqlx::Postgres>>);
                impl Drop for CloseOnDirtyPg {
                    fn drop(&mut self) {
                        if let Some(mut conn) = self.0.take() {
                            conn.close_on_drop();
                        }
                    }
                }
                let mut guarded =
                    CloseOnDirtyPg(Some(pool.acquire().await.map_err(postgres_error)?));
                let (res, clean) = write_postgres_on(
                    guarded.0.as_mut().expect("active pg connection"),
                    schema,
                    operation,
                )
                .await;
                if clean {
                    drop(guarded.0.take());
                }
                let (result, _) = res?;
                Ok(result)
            }
            Backend::Sqlite(_) => {
                let database = Arc::clone(self);
                let runtime = Handle::current();
                tokio::task::spawn_blocking(move || {
                    // The blocking worker may outlive its caller or Tokio runtime.
                    // Keep erasure permits through rollback, COMMIT and WAL truncation.
                    let _hold = hold;
                    let Backend::Sqlite(sqlite) = &database.0 else {
                        unreachable!();
                    };
                    let mut writer = sqlite
                        .writer
                        .lock()
                        .map_err(|_| internal("projection_writer_lock"))?;
                    writer
                        .execute_batch("BEGIN IMMEDIATE")
                        .map_err(sqlite_error)?;
                    // BEGIN owns the write lock and opens the WAL. A displaced
                    // connection must roll back before writing old rows.
                    let result = if database.owns_sqlite_file(&sqlite.path) {
                        runtime.block_on(operation(SqlTransaction::Sqlite(&mut writer)))
                    } else {
                        Err(super::stale())
                    };
                    let result = match result {
                        Ok(value) => match writer.execute_batch("COMMIT") {
                            Ok(()) => Ok(value),
                            Err(error) => {
                                tracing::warn!(
                                    error_code = ?error.sqlite_error_code(),
                                    extended_code = sqlite_extended_code(&error),
                                    "derived SQLite COMMIT failed"
                                );
                                Err(unknown_commit())
                            }
                        },
                        Err(err) => Err(err),
                    };
                    if !writer.is_autocommit() {
                        writer.execute_batch("ROLLBACK").map_err(sqlite_error)?;
                    }
                    let (result, scrub_wal) = result?;
                    let over_limit = !scrub_wal
                        && std::fs::symlink_metadata(&sqlite.wal)
                            .is_ok_and(|metadata| metadata.is_file() && metadata.len() > WAL_LIMIT);
                    if scrub_wal || over_limit {
                        // Backfill WAL frames while readers can still run so
                        // the exclusive TRUNCATE step does minimal I/O.
                        if let Err(error) =
                            writer.query_row("PRAGMA wal_checkpoint(PASSIVE)", [], |_| Ok(()))
                        {
                            tracing::warn!(
                                scrub_wal,
                                error_code = ?error.sqlite_error_code(),
                                extended_code = sqlite_extended_code(&error),
                                "derived SQLite PASSIVE checkpoint failed"
                            );
                            if scrub_wal {
                                return Err(unknown_commit());
                            }
                        } else if let Ok(_checkpoint) = sqlite.checkpoint.checkpoint() {
                            match writer.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |r| {
                                Ok((
                                    r.get::<_, i64>(0)?,
                                    r.get::<_, i64>(1)?,
                                    r.get::<_, i64>(2)?,
                                ))
                            }) {
                                Ok((0, log, checkpointed)) if log == -1 || log == checkpointed => {}
                                Ok((busy, log, checkpointed)) => {
                                    tracing::warn!(
                                        scrub_wal,
                                        busy,
                                        log,
                                        checkpointed,
                                        "derived SQLite TRUNCATE checkpoint incomplete"
                                    );
                                    if scrub_wal {
                                        return Err(unknown_commit());
                                    }
                                }
                                Err(error) => {
                                    tracing::warn!(
                                        scrub_wal,
                                        error_code = ?error.sqlite_error_code(),
                                        extended_code = sqlite_extended_code(&error),
                                        "derived SQLite TRUNCATE checkpoint failed"
                                    );
                                    if scrub_wal {
                                        return Err(unknown_commit());
                                    }
                                }
                            }
                        } else if scrub_wal {
                            return Err(unknown_commit());
                        }
                    }
                    // WAL checkpointing cannot scrub a cold rollback journal
                    // left beside a restored WAL-mode main database.
                    if scrub_wal
                        && sqlite_metadata(&sqlite_sidecar(&sqlite.path, "-journal"))?
                            .is_some_and(|meta| !meta.is_file() || meta.len() != 0)
                    {
                        return Err(unknown_commit());
                    }
                    Ok(result)
                })
                .await
                .map_err(join_error)?
            }
        }
    }

    pub(super) async fn read<T, F>(self: &Arc<Self>, operation: F) -> Result<T, PortError>
    where
        F: for<'a> FnOnce(SqlTransaction<'a>) -> SqlFuture<'a, T> + Send + 'static,
        T: Send + 'static,
    {
        self.read_with_file_check(false, operation).await
    }

    /// A retained SQLite reader may still refer to an unlinked database.
    pub(super) async fn read_with_file_check<T, F>(
        self: &Arc<Self>,
        check_file: bool,
        operation: F,
    ) -> Result<T, PortError>
    where
        F: for<'a> FnOnce(SqlTransaction<'a>) -> SqlFuture<'a, T> + Send + 'static,
        T: Send + 'static,
    {
        let cutoff = Instant::now() + READ_LIMIT;
        let budget = tokio::time::Instant::from_std(cutoff);
        match &self.0 {
            Backend::Postgres { pool, schema } => {
                // On PostgreSQL 16 statement_timeout is per statement. An
                // interrupted or timed-out transaction drops its connection so
                // an in-flight query cannot pin MVCC, whereas clean domain
                // errors roll back and return the connection to the pool.
                let budget = tokio::time::Instant::from_std(Instant::now() + PG_READ_LIMIT);
                tokio::time::timeout_at(budget, async {
                    let mut lease = PgReadConnection {
                        connection: pool.acquire().await.map_err(postgres_error)?,
                        finished: false,
                    };
                    let mut tx = lease.connection.begin().await.map_err(postgres_error)?;
                    configure_postgres(&mut tx, schema, true).await?;
                    match operation(SqlTransaction::Postgres(&mut tx)).await {
                        Ok(result) => {
                            tx.commit().await.map_err(postgres_error)?;
                            lease.finished = true;
                            Ok(result)
                        }
                        Err(err) => {
                            // Server-side statement_timeout (57014 -> DeadlineExceeded) and
                            // domain errors leave the connection healthy after ROLLBACK;
                            // client-side timeout_at aborts this future and triggers close_on_drop.
                            let clean_rollback =
                                !matches!(err, PortError::Internal(_) | PortError::Cancelled(_));
                            if clean_rollback && tx.rollback().await.is_ok() {
                                lease.finished = true;
                            }
                            Err(err)
                        }
                    }
                })
                .await
                .map_err(|_| deadline())?
            }
            Backend::Sqlite(sqlite) => {
                let permit =
                    tokio::time::timeout_at(budget, Arc::clone(&sqlite.permits).acquire_owned())
                        .await
                        .map_err(|_| deadline())?
                        .map_err(|_| internal("projection_reader_pool"))?;
                let database = Arc::clone(self);
                let runtime = Handle::current();
                let abort = ReadAbort {
                    flag: Arc::new(AtomicBool::new(false)),
                    gate: Arc::clone(&sqlite.checkpoint),
                };
                let abort_worker = Arc::clone(&abort.flag);
                let read = move || {
                    let _permit = permit;
                    let Backend::Sqlite(sqlite) = &database.0 else {
                        unreachable!();
                    };
                    let _checkpoint = sqlite.checkpoint.admit(cutoff, &abort_worker)?;
                    if Instant::now() >= cutoff || abort_worker.load(Ordering::Acquire) {
                        return Err(deadline());
                    }
                    let reader = match sqlite
                        .readers
                        .lock()
                        .map_err(|_| internal("projection_reader_lock"))?
                        .pop()
                    {
                        Some(reader) => reader,
                        None => open_reader(&sqlite.path)?,
                    };
                    let mut guard = ReaderGuard {
                        sqlite,
                        reader: Some(reader),
                    };
                    if check_file && !database.owns_sqlite_file(&sqlite.path) {
                        return Err(super::stale());
                    }
                    run_sqlite_read(
                        guard.reader.as_mut().expect("reader present"),
                        #[cfg(test)]
                        Arc::clone(&sqlite.read_work),
                        cutoff,
                        abort_worker,
                        runtime,
                        operation,
                    )
                };
                #[cfg(feature = "test-support")]
                let read = crate::measurement::inherit(read);
                let task = tokio::task::spawn_blocking(read);
                let result = tokio::time::timeout_at(budget, task)
                    .await
                    .map_err(|_| deadline())?;
                drop(abort);
                result.map_err(join_error)?
            }
        }
    }
}

struct PgReadConnection {
    connection: PoolConnection<Postgres>,
    finished: bool,
}

impl Drop for PgReadConnection {
    fn drop(&mut self) {
        if !self.finished {
            self.connection.close_on_drop();
        }
    }
}

struct ReadAbort {
    flag: Arc<AtomicBool>,
    gate: Arc<CheckpointGate>,
}

impl Drop for ReadAbort {
    fn drop(&mut self) {
        self.flag.store(true, Ordering::Release);
        self.gate.wake_all();
    }
}

fn run_sqlite_read<T, F>(
    reader: &mut Connection,
    #[cfg(test)] work: Arc<ReadWork>,
    limit: Instant,
    aborted: Arc<AtomicBool>,
    runtime: Handle,
    operation: F,
) -> Result<T, PortError>
where
    F: for<'a> FnOnce(SqlTransaction<'a>) -> SqlFuture<'a, T> + Send + 'static,
{
    let stop = Arc::clone(&aborted);
    #[cfg(test)]
    work.transactions.fetch_add(1, Ordering::Relaxed);
    reader
        .progress_handler(
            128,
            Some(move || {
                #[cfg(test)]
                work.progress_calls.fetch_add(1, Ordering::Relaxed);
                Instant::now() >= limit || stop.load(Ordering::Acquire)
            }),
        )
        .map_err(sqlite_error)?;
    let result = (|| {
        reader
            .execute_batch("BEGIN DEFERRED")
            .map_err(sqlite_error)?;
        let result = runtime.block_on(operation(SqlTransaction::Sqlite(reader)))?;
        if Instant::now() >= limit || aborted.load(Ordering::Acquire) {
            return Err(deadline());
        }
        reader.execute_batch("COMMIT").map_err(sqlite_error)?;
        Ok(result)
    })();
    reader
        .progress_handler(0, None::<fn() -> bool>)
        .map_err(sqlite_error)?;
    if !reader.is_autocommit() {
        reader.execute_batch("ROLLBACK").map_err(sqlite_error)?;
    }
    result
}

fn open_reader(path: &Path) -> Result<Connection, PortError> {
    let conn = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY
            | OpenFlags::SQLITE_OPEN_NO_MUTEX
            | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )
    .map_err(sqlite_error)?;
    conn.busy_timeout(Duration::from_millis(25))
        .map_err(sqlite_error)?;
    conn.execute_batch("PRAGMA query_only=ON; PRAGMA foreign_keys=ON; PRAGMA temp_store=MEMORY;")
        .map_err(sqlite_error)?;
    conn.set_prepared_statement_cache_capacity(96);
    Ok(conn)
}

#[cfg(target_os = "linux")]
fn suppress_access_times(directory: &Path) {
    use rustix::fs::{IFlags, Mode, OFlags, ioctl_getflags, ioctl_setflags, open};

    let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    if let Ok(dir) = open(directory, flags, Mode::empty())
        && let Ok(flags) = ioctl_getflags(&dir)
        && !flags.contains(IFlags::NOATIME)
    {
        let _ = ioctl_setflags(&dir, flags | IFlags::NOATIME);
    }
}

pub(super) async fn write_postgres_on<T>(
    connection: &mut PgConnection,
    schema: &str,
    operation: impl for<'a> FnOnce(SqlTransaction<'a>) -> SqlFuture<'a, T>,
) -> (Result<T, PortError>, bool) {
    let mut tx = match connection.begin().await {
        Ok(tx) => tx,
        Err(error) => return (Err(postgres_error(error)), false),
    };
    if let Err(error) = configure_postgres(&mut tx, schema, false).await {
        let clean = tx.rollback().await.is_ok();
        return (Err(error), clean);
    }
    let result = match operation(SqlTransaction::Postgres(&mut tx)).await {
        Ok(value) => value,
        Err(error) => {
            let clean = tx.rollback().await.is_ok();
            return (Err(error), clean);
        }
    };
    match tx.commit().await {
        Ok(()) => (Ok(result), true),
        Err(error) => (Err(commit_error(error)), false),
    }
}

pub(super) async fn write_postgres_on_bounded<T>(
    connection: &mut PgConnection,
    schema: &str,
    timeout: Duration,
    commit_started: &std::sync::atomic::AtomicBool,
    operation: impl for<'a> FnOnce(SqlTransaction<'a>) -> SqlFuture<'a, T>,
) -> (Result<T, PortError>, bool) {
    let timeout_ms = timeout.as_millis().clamp(10, 30_000) as u64;
    let mut tx = match connection.begin().await {
        Ok(tx) => tx,
        Err(error) => return (Err(postgres_error(error)), false),
    };
    let sql = format!(
        "SET TRANSACTION ISOLATION LEVEL READ COMMITTED; \
         SET LOCAL synchronous_commit = on; \
         SET LOCAL lock_timeout = '{timeout_ms}ms'; \
         SET LOCAL statement_timeout = '{timeout_ms}ms'; \
         SET LOCAL idle_in_transaction_session_timeout = '{timeout_ms}ms'; \
         SET LOCAL client_connection_check_interval = '10ms'; \
         SET LOCAL search_path TO \"{schema}\", pg_catalog;"
    );
    if let Err(error) = sqlx::raw_sql(AssertSqlSafe(sql.as_str()))
        .execute(&mut *tx)
        .await
    {
        let clean = tx.rollback().await.is_ok();
        return (Err(postgres_error(error)), clean);
    }
    let result = match operation(SqlTransaction::Postgres(&mut tx)).await {
        Ok(value) => value,
        Err(error) => {
            let clean = tx.rollback().await.is_ok();
            return (Err(error), clean);
        }
    };
    commit_started.store(true, std::sync::atomic::Ordering::Release);
    match tx.commit().await {
        Ok(()) => (Ok(result), true),
        Err(error) => (Err(commit_error(error)), false),
    }
}

async fn configure_postgres(
    tx: &mut PgConnection,
    schema: &str,
    read: bool,
) -> Result<(), PortError> {
    let settings = if read {
        "SET TRANSACTION ISOLATION LEVEL REPEATABLE READ READ ONLY;
         SET LOCAL statement_timeout = '220ms';
         SET LOCAL idle_in_transaction_session_timeout = '240ms';
         SET LOCAL client_connection_check_interval = '10ms';"
    } else {
        "SET TRANSACTION ISOLATION LEVEL READ COMMITTED; SET LOCAL synchronous_commit = on;"
    };
    let sql = format!("{settings} SET LOCAL search_path TO \"{schema}\", pg_catalog;");
    sqlx::raw_sql(AssertSqlSafe(sql.as_str()))
        .execute(&mut *tx)
        .await
        .map_err(postgres_error)?;
    Ok(())
}

pub(super) fn validate_schema_prefix(value: &str) -> Result<&str, PortError> {
    let validated = validate_identifier(value)?;
    if validated.len() > MAX_SCHEMA_PREFIX_LEN {
        return Err(notarium_core::DomainError::validation(
            notarium_core::error::ValidationReason::InvalidId,
        )
        .into());
    }
    Ok(validated)
}

pub(super) fn validate_identifier(value: &str) -> Result<&str, PortError> {
    if !value.is_empty()
        && value.len() <= 63
        && value.as_bytes()[0].is_ascii_lowercase()
        && value
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
    {
        return Ok(value);
    }
    Err(
        notarium_core::DomainError::validation(notarium_core::error::ValidationReason::InvalidId)
            .into(),
    )
}

pub(super) enum SqlTransaction<'a> {
    Sqlite(&'a mut Connection),
    Postgres(&'a mut PgConnection),
}

impl SqlTransaction<'_> {
    pub(super) fn postgres(&self) -> bool {
        matches!(self, Self::Postgres(_))
    }

    pub(super) async fn batch(&mut self, sql: &str) -> Result<(), PortError> {
        match self {
            Self::Sqlite(conn) => conn.execute_batch(sql).map_err(sqlite_error),
            Self::Postgres(conn) => {
                sqlx::raw_sql(AssertSqlSafe(sql))
                    .execute(&mut **conn)
                    .await
                    .map_err(postgres_error)?;
                Ok(())
            }
        }
    }

    pub(super) async fn execute(
        &mut self,
        sql: &str,
        params: Vec<SqlValue>,
    ) -> Result<u64, PortError> {
        match self {
            Self::Sqlite(conn) => sqlite_execute(conn, sql, &params, true),
            Self::Postgres(conn) => {
                let sql = postgres_parameters(sql);
                let query = bind_postgres(&sql, params)?;
                Ok(query
                    .execute(&mut **conn)
                    .await
                    .map_err(postgres_error)?
                    .rows_affected())
            }
        }
    }

    /// Executes a dynamically shaped statement (such as a multi-row `VALUES`
    /// batch) without polluting the prepared statement cache.
    pub(super) async fn execute_uncached(
        &mut self,
        sql: &str,
        params: Vec<SqlValue>,
    ) -> Result<u64, PortError> {
        match self {
            Self::Sqlite(conn) => sqlite_execute(conn, sql, &params, false),
            Self::Postgres(conn) => {
                let sql = postgres_parameters(sql);
                let query = bind_postgres(&sql, params)?.persistent(false);
                Ok(query
                    .execute(&mut **conn)
                    .await
                    .map_err(postgres_error)?
                    .rows_affected())
            }
        }
    }

    pub(super) async fn select(
        &mut self,
        sql: &str,
        params: Vec<SqlValue>,
        kinds: &[Kind],
    ) -> Result<Vec<Vec<SqlValue>>, PortError> {
        self.select_inner(sql, params, kinds, true).await
    }

    pub(super) async fn select_uncached(
        &mut self,
        sql: &str,
        params: Vec<SqlValue>,
        kinds: &[Kind],
    ) -> Result<Vec<Vec<SqlValue>>, PortError> {
        self.select_inner(sql, params, kinds, false).await
    }

    async fn select_inner(
        &mut self,
        sql: &str,
        params: Vec<SqlValue>,
        kinds: &[Kind],
        cached: bool,
    ) -> Result<Vec<Vec<SqlValue>>, PortError> {
        let rows = match self {
            Self::Sqlite(conn) => sqlite_select(conn, sql, &params, kinds, cached),
            Self::Postgres(conn) => {
                let sql = postgres_parameters(sql);
                let mut query = bind_postgres(&sql, params)?;
                if !cached {
                    query = query.persistent(false);
                }
                query
                    .fetch_all(&mut **conn)
                    .await
                    .map_err(postgres_error)?
                    .into_iter()
                    .map(|row| {
                        kinds
                            .iter()
                            .enumerate()
                            .map(|(i, kind)| kind.postgres(&row, i).map_err(postgres_error))
                            .collect()
                    })
                    .collect()
            }
        }?;
        #[cfg(feature = "test-support")]
        crate::measurement::select(rows.len());
        Ok(rows)
    }

    pub(super) async fn records<R: SqlRecord>(
        &mut self,
        sql: &str,
        params: Vec<SqlValue>,
    ) -> Result<Vec<R>, PortError> {
        self.select(sql, params, &R::kinds())
            .await?
            .into_iter()
            .map(R::read)
            .collect()
    }

    pub(super) async fn records_uncached<R: SqlRecord>(
        &mut self,
        sql: &str,
        params: Vec<SqlValue>,
    ) -> Result<Vec<R>, PortError> {
        self.select_uncached(sql, params, &R::kinds())
            .await?
            .into_iter()
            .map(R::read)
            .collect()
    }
}

fn sqlite_execute(
    conn: &Connection,
    sql: &str,
    params: &[SqlValue],
    cached: bool,
) -> Result<u64, PortError> {
    let count = if cached {
        let mut statement = conn.prepare_cached(sql).map_err(sqlite_error)?;
        statement
            .execute(rusqlite::params_from_iter(params))
            .map_err(sqlite_error)?
    } else {
        let mut statement = conn.prepare(sql).map_err(sqlite_error)?;
        statement
            .execute(rusqlite::params_from_iter(params))
            .map_err(sqlite_error)?
    };
    Ok(count as u64)
}

fn sqlite_select(
    conn: &Connection,
    sql: &str,
    params: &[SqlValue],
    kinds: &[Kind],
    cached: bool,
) -> Result<Vec<Vec<SqlValue>>, PortError> {
    let run = |statement: &mut rusqlite::Statement<'_>| -> Result<Vec<Vec<SqlValue>>, PortError> {
        let rows = statement
            .query_map(rusqlite::params_from_iter(params), |row| {
                kinds
                    .iter()
                    .enumerate()
                    .map(|(i, kind)| kind.sqlite(row, i))
                    .collect::<rusqlite::Result<Vec<_>>>()
            })
            .map_err(sqlite_error)?;
        rows.map(|row| row.map_err(sqlite_error)).collect()
    };
    if cached {
        let mut statement = conn.prepare_cached(sql).map_err(sqlite_error)?;
        run(&mut statement)
    } else {
        let mut statement = conn.prepare(sql).map_err(sqlite_error)?;
        run(&mut statement)
    }
}

fn postgres_parameters(sql: &str) -> String {
    use std::fmt::Write;
    let mut result = String::with_capacity(sql.len() + 16);
    let mut index = 0usize;
    let mut in_single = false;
    let mut in_double = false;
    let mut in_line_comment = false;
    let mut block_comment_depth = 0usize;
    let mut chars = sql.chars().peekable();
    while let Some(ch) = chars.next() {
        if in_line_comment {
            result.push(ch);
            if ch == '\n' {
                in_line_comment = false;
            }
        } else if block_comment_depth > 0 {
            result.push(ch);
            if ch == '/' && chars.peek() == Some(&'*') {
                result.push(chars.next().expect("peeked star"));
                block_comment_depth += 1;
            } else if ch == '*' && chars.peek() == Some(&'/') {
                result.push(chars.next().expect("peeked slash"));
                block_comment_depth -= 1;
            }
        } else if in_single {
            result.push(ch);
            if ch == '\'' {
                if chars.peek() == Some(&'\'') {
                    result.push(chars.next().expect("peeked quote"));
                } else {
                    in_single = false;
                }
            }
        } else if in_double {
            result.push(ch);
            if ch == '"' {
                if chars.peek() == Some(&'"') {
                    result.push(chars.next().expect("peeked quote"));
                } else {
                    in_double = false;
                }
            }
        } else if ch == '-' && chars.peek() == Some(&'-') {
            result.push(ch);
            result.push(chars.next().expect("peeked dash"));
            in_line_comment = true;
        } else if ch == '/' && chars.peek() == Some(&'*') {
            result.push(ch);
            result.push(chars.next().expect("peeked star"));
            block_comment_depth = 1;
        } else if ch == '\'' {
            in_single = true;
            result.push(ch);
        } else if ch == '"' {
            in_double = true;
            result.push(ch);
        } else if ch == '?' {
            index += 1;
            write!(result, "${index}").expect("writing to a String");
        } else {
            result.push(ch);
        }
    }
    result
}

fn bind_postgres(
    sql: &str,
    params: Vec<SqlValue>,
) -> Result<Query<'_, sqlx::Postgres, PgArguments>, PortError> {
    let mut query = sqlx::query(AssertSqlSafe(sql));
    for param in params {
        query = match param {
            SqlValue::Integer(value) => query.bind(value),
            SqlValue::Text(value) => query.bind(value),
            SqlValue::Bytes(value) => query.bind(value),
            SqlValue::IntArray(values) => query.bind(values),
            SqlValue::TextArray(values) => query.bind(values),
            SqlValue::OutOfRange => return Err(invalid_row()),
        };
    }
    Ok(query)
}

fn sqlite_extended_code(error: &rusqlite::Error) -> Option<i32> {
    match error {
        rusqlite::Error::SqliteFailure(ffi, _) => Some(ffi.extended_code),
        _ => None,
    }
}

fn sqlite_error(error: rusqlite::Error) -> PortError {
    if matches!(
        error.sqlite_error_code(),
        Some(rusqlite::ErrorCode::OperationInterrupted)
    ) {
        return deadline();
    }
    tracing::warn!(
        error_code = ?error.sqlite_error_code(),
        extended_code = sqlite_extended_code(&error),
        "derived SQLite operation failed"
    );
    internal("projection_sqlite_operation")
}

fn postgres_error(error: sqlx::Error) -> PortError {
    if matches!(error, sqlx::Error::PoolTimedOut) {
        return deadline();
    }
    let code = error
        .as_database_error()
        .and_then(sqlx::error::DatabaseError::code);
    match code.as_deref() {
        Some("57014" | "25P03") => return deadline(),
        Some("40P01" | "55P03") => {
            return notarium_canonical::codec::unavailable_retryable(
                "projection_postgres_lock_contention",
                "derived PostgreSQL lock conflict or deadlock",
                Duration::from_millis(20),
            );
        }
        _ => {}
    }
    let kind = match &error {
        sqlx::Error::Database(_) => "database",
        sqlx::Error::Io(_) => "io",
        sqlx::Error::Protocol(_) => "protocol",
        sqlx::Error::PoolClosed => "pool_closed",
        sqlx::Error::WorkerCrashed => "worker_crashed",
        sqlx::Error::Decode(_) => "decode",
        _ => "other",
    };
    tracing::warn!(
        error_code = ?code,
        error_kind = kind,
        "derived PostgreSQL operation failed"
    );
    internal("projection_postgres_operation")
}

fn commit_error(_: sqlx::Error) -> PortError {
    unknown_commit()
}

fn unknown_commit() -> PortError {
    PortError::Internal(failure(
        "projection_store_commit_unknown",
        CommitEffect::Unknown,
    ))
}

fn join_error(_: tokio::task::JoinError) -> PortError {
    internal("projection_database_worker")
}
