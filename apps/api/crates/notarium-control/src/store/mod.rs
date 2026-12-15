//! Bounded database ownership. No pool or SQL handle crosses the public service API.
mod export;
pub(crate) mod fence;
mod import;
pub(crate) mod lease;
pub(crate) mod state_validation;
pub(crate) mod statements;
pub(crate) mod target;
pub(crate) mod values;
#[cfg(test)]
mod writer_tests;
use crate::error::{
    cancelled, database, database_not_committed, deadline_exceeded, invalid, unavailable,
};
pub use export::TargetExport;
pub use import::TargetImport;
use notarium_core::{
    epoch::{CLOUD_RESTORE_LOCK, DataRoot, SUPPORTED_V1_EPOCH},
    error::{CommitEffect, PortError, ValidationReason},
    ids::InstallationId,
    ports::{CallBudget, Cancellation},
};
use sqlx::{
    ConnectOptions, PgPool, SqlitePool,
    postgres::{PgConnectOptions, PgPoolOptions},
    sqlite::{SqliteConnectOptions, SqlitePoolOptions, SqliteSynchronous},
};
pub use state_validation::ScheduleRunGuard;
use std::{path::PathBuf, sync::Arc, time::Duration};
pub use target::{
    TARGET_SCHEMA_VERSION, TargetPage, TargetPosition, TargetRecord, TargetTable, TargetValue,
};
use tokio::sync::{OwnedRwLockReadGuard, OwnedSemaphorePermit, RwLock, Semaphore};

static SQLITE_MIGRATIONS: sqlx::migrate::Migrator = sqlx::migrate!("./migrations/sqlite");
static POSTGRES_MIGRATIONS: sqlx::migrate::Migrator = sqlx::migrate!("./migrations/postgres");

fn sqlite_migrations() -> impl Iterator<Item = &'static sqlx::migrate::Migration> {
    SQLITE_MIGRATIONS
        .iter()
        .filter(|migration| !migration.migration_type.is_down_migration())
}

/// Rebuild the trusted catalog offline with the same migrations used at startup.
pub fn sqlite_target_ddl() -> impl Iterator<Item = &'static str> {
    sqlite_migrations().map(|migration| migration.sql.as_ref())
}

/// Shared by the snapshot reader and local restore. An incomplete image
/// is invalid data. Storage failures and lock contention are operational.
pub fn sqlite_snapshot_error(error: rusqlite::Error) -> PortError {
    use rusqlite::ErrorCode;
    if matches!(&error, rusqlite::Error::SqliteFailure(code, _)
        if code.extended_code == rusqlite::ffi::SQLITE_IOERR_SHORT_READ)
    {
        return invalid(ValidationReason::InvalidArchive);
    }
    match error.sqlite_error_code() {
        Some(ErrorCode::OutOfMemory | ErrorCode::TooBig | ErrorCode::OperationInterrupted) => {
            invalid(ValidationReason::BudgetExceeded)
        }
        Some(
            ErrorCode::DiskFull
            | ErrorCode::SystemIoFailure
            | ErrorCode::CannotOpen
            | ErrorCode::ReadOnly
            | ErrorCode::PermissionDenied
            | ErrorCode::DatabaseBusy
            | ErrorCode::DatabaseLocked
            | ErrorCode::FileLockingProtocolFailed
            | ErrorCode::NoLargeFileSupport,
        ) => PortError::Internal(crate::error::failure(
            "sqlite snapshot storage",
            CommitEffect::NotCommitted,
        )),
        _ => invalid(ValidationReason::InvalidArchive),
    }
}

/// Verify that the SQLite snapshot can reopen with this store's pinned migrator.
pub fn sqlite_migrations_applied(snapshot: &rusqlite::Connection) -> Result<bool, PortError> {
    use rusqlite::types::ValueRef;

    // The catalog stores the pinned SQLx SQLite driver's table definition.
    const LEDGER: &str = "CREATE TABLE _sqlx_migrations (
    version BIGINT PRIMARY KEY,
    description TEXT NOT NULL,
    installed_on TIMESTAMP NOT NULL DEFAULT CURRENT_TIMESTAMP,
    success BOOLEAN NOT NULL,
    checksum BLOB NOT NULL,
    execution_time BIGINT NOT NULL
)";
    let expected_table: bool = snapshot
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type='table' AND name='_sqlx_migrations' AND sql=?1)",
            [LEDGER],
            |row| row.get(0),
        )
        .map_err(sqlite_snapshot_error)?;
    if !expected_table {
        return Ok(false);
    }
    let mut query = snapshot
        .prepare("SELECT version,success,checksum FROM _sqlx_migrations ORDER BY version")
        .map_err(sqlite_snapshot_error)?;
    let mut rows = query.query([]).map_err(sqlite_snapshot_error)?;
    for migration in sqlite_migrations() {
        let Some(row) = rows.next().map_err(sqlite_snapshot_error)? else {
            return Ok(false);
        };
        if row.get_ref(0).map_err(sqlite_snapshot_error)? != ValueRef::Integer(migration.version)
            || row.get_ref(1).map_err(sqlite_snapshot_error)? != ValueRef::Integer(1)
            || row.get_ref(2).map_err(sqlite_snapshot_error)? != ValueRef::Blob(&migration.checksum)
        {
            return Ok(false);
        }
    }
    Ok(rows.next().map_err(sqlite_snapshot_error)?.is_none())
}

/// Compare the installed Cloud ledger with the pinned migrator without running it.
pub async fn postgres_migrations_applied(conn: &mut sqlx::PgConnection) -> Result<bool, PortError> {
    use futures_util::TryStreamExt;

    let ledger: bool = sqlx::query_scalar(
        "SELECT (
             SELECT count(*) = 3
             FROM pg_catalog.pg_class c
             JOIN pg_catalog.pg_attribute a ON a.attrelid = c.oid
             WHERE c.oid = to_regclass('v1_control._sqlx_migrations')
               AND c.relkind = 'r' AND c.relpersistence = 'p'
               AND a.attnotnull AND NOT a.attisdropped
               AND (
                   (a.attname = 'version' AND a.atttypid = 'int8'::regtype)
                   OR (a.attname = 'success' AND a.atttypid = 'bool'::regtype)
                   OR (a.attname = 'checksum' AND a.atttypid = 'bytea'::regtype)
               )
         )",
    )
    .fetch_one(&mut *conn)
    .await
    .map_err(database_not_committed)?;
    if !ledger {
        return Ok(false);
    }
    // One extra byte and row suffice to detect oversized values and unknown versions.
    let checksum_limit = POSTGRES_MIGRATIONS
        .iter()
        .map(|migration| migration.checksum.len())
        .max()
        .unwrap_or_default()
        + 1;
    let mut rows = sqlx::query_as::<_, (i64, bool, Vec<u8>)>(
        "SELECT version,success,substring(checksum FROM 1 FOR $1)
         FROM v1_control._sqlx_migrations ORDER BY version LIMIT $2",
    )
    .bind(checksum_limit as i32)
    .bind(POSTGRES_MIGRATIONS.iter().count() as i64 + 1)
    .fetch(conn);
    for migration in POSTGRES_MIGRATIONS
        .iter()
        .filter(|migration| !migration.migration_type.is_down_migration())
    {
        let Some((version, success, checksum)) =
            rows.try_next().await.map_err(database_not_committed)?
        else {
            return Ok(false);
        };
        if version != migration.version || !success || checksum != migration.checksum.as_ref() {
            return Ok(false);
        }
    }
    Ok(rows
        .try_next()
        .await
        .map_err(database_not_committed)?
        .is_none())
}

const POSTGRES_CONTROL_DDL: &str = include_str!("../../migrations/postgres/0001_control.sql");

type ControlColumnSpec = (&'static str, &'static str, bool);

fn expected_postgres_control_schema()
-> &'static std::collections::BTreeMap<&'static str, Vec<ControlColumnSpec>> {
    static SCHEMA: std::sync::LazyLock<
        std::collections::BTreeMap<&'static str, Vec<ControlColumnSpec>>,
    > = std::sync::LazyLock::new(|| {
        let mut tables = std::collections::BTreeMap::new();
        let mut rest = POSTGRES_CONTROL_DDL;
        while let Some(pos) = rest.find("CREATE TABLE v1_control.") {
            let after_prefix = &rest[pos + "CREATE TABLE v1_control.".len()..];
            let Some(open) = after_prefix.find('(') else {
                break;
            };
            let table_name = after_prefix[..open].trim();
            let body_start = &after_prefix[open + 1..];
            let mut depth = 1usize;
            let mut in_quote = false;
            let mut body_end = 0usize;
            let bytes = body_start.as_bytes();
            let mut i = 0;
            while i < bytes.len() && depth > 0 {
                match bytes[i] {
                    b'\'' => {
                        if in_quote && bytes.get(i + 1) == Some(&b'\'') {
                            i += 2;
                            continue;
                        }
                        in_quote = !in_quote;
                    }
                    b'(' if !in_quote => depth += 1,
                    b')' if !in_quote => {
                        depth -= 1;
                        if depth == 0 {
                            body_end = i;
                            break;
                        }
                    }
                    _ => {}
                }
                i += 1;
            }
            let body = &body_start[..body_end];
            // Split body by top-level commas outside parens/quotes.
            let mut cols = Vec::new();
            let mut item_start = 0usize;
            let mut d = 0usize;
            let mut q = false;
            let bbytes = body.as_bytes();
            let mut j = 0;
            while j <= bbytes.len() {
                let at_end = j == bbytes.len();
                let split = if at_end {
                    true
                } else {
                    match bbytes[j] {
                        b'\'' => {
                            if q && bbytes.get(j + 1) == Some(&b'\'') {
                                j += 2;
                                continue;
                            }
                            q = !q;
                            false
                        }
                        b'(' if !q => {
                            d += 1;
                            false
                        }
                        b')' if !q => {
                            d = d.saturating_sub(1);
                            false
                        }
                        b',' if !q && d == 0 => true,
                        _ => false,
                    }
                };
                if split {
                    let clause = body[item_start..j].trim();
                    if !clause.is_empty() {
                        let mut words = clause.split_ascii_whitespace();
                        if let (Some(col_name), Some(ty_word)) = (words.next(), words.next())
                            && !matches!(
                                col_name,
                                "PRIMARY" | "UNIQUE" | "FOREIGN" | "CHECK" | "CONSTRAINT"
                            )
                        {
                            let pg_type = match ty_word {
                                "BIGINT" => "bigint",
                                "TEXT" => "text",
                                "BYTEA" => "bytea",
                                "DOUBLE" => {
                                    assert_eq!(words.next(), Some("PRECISION"));
                                    "double precision"
                                }
                                other => panic!(
                                    "unexpected Control PG column type {other} in {table_name}.{col_name}"
                                ),
                            };
                            // Check for `NOT NULL` outside CHECK(...) expressions.
                            let before_check = clause.split("CHECK").next().unwrap_or(clause);
                            let not_null = before_check.contains("NOT NULL");
                            cols.push((col_name, pg_type, not_null));
                        }
                    }
                    item_start = j + 1;
                }
                j += 1;
            }
            let prev = tables.insert(table_name, cols);
            assert!(prev.is_none(), "duplicate Control PG table {table_name}");
            rest = &body_start[body_end..];
        }
        tables
    });
    &SCHEMA
}

/// Verify that every Control target table in `v1_control` is a logged heap table
/// and matches the baseline PostgreSQL column names, types, and nullability.
pub async fn postgres_control_tables_permanent(
    conn: &mut sqlx::PgConnection,
) -> Result<bool, PortError> {
    let expected = expected_postgres_control_schema();
    let expected_cols: usize = expected.values().map(Vec::len).sum();
    type ControlColRow = (String, bool, Option<String>, Option<String>, Option<bool>);
    let rows: Vec<ControlColRow> = sqlx::query_as(
        "SELECT c.relname::text,
                (c.relkind = 'r' AND c.relpersistence = 'p') AS permanent,
                a.attname::text,
                a.atttypid::regtype::text,
                a.attnotnull
         FROM pg_catalog.pg_class c
         JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace
         LEFT JOIN pg_catalog.pg_attribute a
           ON a.attrelid = c.oid AND a.attnum > 0 AND NOT a.attisdropped
         WHERE n.nspname = 'v1_control'
           AND c.relname <> '_sqlx_migrations'
           AND c.relkind IN ('r', 'p', 'v', 'm', 'f')
         ORDER BY c.relname, a.attnum
         LIMIT $1",
    )
    .bind((expected_cols + 1) as i64)
    .persistent(false)
    .fetch_all(conn)
    .await
    .map_err(database_not_committed)?;
    if rows.len() > expected_cols {
        return Ok(false);
    }
    let mut observed: std::collections::BTreeMap<&str, Vec<(&str, &str, bool)>> =
        std::collections::BTreeMap::new();
    for (relname, permanent, col_name, col_type, not_null) in &rows {
        if !*permanent {
            return Ok(false);
        }
        let cols = observed.entry(relname.as_str()).or_default();
        if let (Some(name), Some(ty), Some(nn)) = (col_name, col_type, not_null) {
            cols.push((name.as_str(), ty.as_str(), *nn));
        }
    }
    if observed.len() != expected.len() {
        return Ok(false);
    }
    for (table, exp_cols) in expected {
        let Some(obs_cols) = observed.get(table) else {
            return Ok(false);
        };
        if obs_cols != exp_cols {
            return Ok(false);
        }
    }
    Ok(true)
}

/// Every writer shares this cross-pod transaction lock with the backup owner.
pub(crate) const BACKUP_LOCK: i64 = 0x4e54_4354_524c;
pub(crate) const SQLITE_MAX_ACTIVE_WRITERS: usize = 1;
pub(crate) const POSTGRES_MAX_ACTIVE_WRITERS: usize = 4;
pub(crate) const MAX_QUEUED_WRITERS: usize = 64;
pub(crate) const MAX_ACTIVE_READERS: usize = 16;
pub(crate) const MAX_QUEUED_READERS: usize = 512;

#[derive(Clone)]
pub struct ControlStore {
    pub(crate) backend: Backend,
    pub(crate) writes: Arc<RwLock<()>>,
    exports: Arc<Semaphore>,
    write_queue: Arc<Semaphore>,
    write_admission: Arc<Semaphore>,
    read_queue: Arc<Semaphore>,
    read_admission: Arc<Semaphore>,
}

#[derive(Clone)]
pub(crate) enum Backend {
    Sqlite {
        pool: SqlitePool,
        read_pool: SqlitePool,
        path: PathBuf,
    },
    Postgres {
        pool: PgPool,
        read_pool: PgPool,
    },
}

/// Connection configuration is kept out of Debug to avoid credential disclosure.
pub struct PostgresConfig {
    options: PgConnectOptions,
}
impl PostgresConfig {
    pub fn from_connect_options(options: PgConnectOptions) -> Self {
        Self { options }
    }

    pub fn parse(url: &str) -> Result<Self, PortError> {
        let options = url
            .parse()
            .map_err(|_| invalid(ValidationReason::InvalidQuery))?;
        Ok(Self { options })
    }
    /// Local fixtures use a shared socket without enabling container networking.
    pub fn unix_socket(path: PathBuf, database: &str, user: &str) -> Self {
        Self {
            options: PgConnectOptions::new()
                .socket(path)
                .database(database)
                .username(user),
        }
    }
}

fn check_restore_guard(guard: &std::path::Path) -> Result<(), PortError> {
    match std::fs::symlink_metadata(guard) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        _ => Err(notarium_core::DomainError::MigrationInProgress.into()),
    }
}

async fn check_postgres_restore(conn: &mut sqlx::PgConnection) -> Result<(), PortError> {
    // The migration connection is closed after the schema commits. Never
    // return this session lock to the pool or check the journal before it.
    let acquired: bool = sqlx::query_scalar("SELECT pg_try_advisory_lock_shared($1)")
        .bind(CLOUD_RESTORE_LOCK)
        .fetch_one(&mut *conn)
        .await
        .map_err(database_not_committed)?;
    if !acquired {
        return Err(notarium_core::DomainError::MigrationInProgress.into());
    }
    let (reserved, _, complete): (bool, bool, bool) =
        sqlx::query_as(include_str!("../../../../sql/restore_catalog.sql"))
            .fetch_one(&mut *conn)
            .await
            .map_err(database_not_committed)?;
    if reserved {
        if !complete {
            return Err(notarium_core::DomainError::MigrationInProgress.into());
        }
        let ready = sqlx::query(include_str!("../../../../sql/ready_installation.sql"))
            .bind(SUPPORTED_V1_EPOCH as i32)
            .fetch_optional(conn)
            .await
            .map_err(database_not_committed)?;
        if ready.is_none() {
            return Err(notarium_core::DomainError::MigrationInProgress.into());
        }
    }
    Ok(())
}

impl ControlStore {
    /// The composition owner must classify the data root before opening it.
    /// Missing parent directories are deliberately not created by this adapter.
    pub async fn sqlite(root: &DataRoot) -> Result<Self, PortError> {
        let guard = root.restore_guard();
        check_restore_guard(&guard)?;
        let path = root.control();
        // The bootstrap owner survives cancellation of this caller. Its file
        // fence covers native initialization and the migration driver's ACK.
        tokio::spawn(Self::sqlite_owned(path, guard))
            .await
            .map_err(|_| unavailable("control SQLite bootstrap worker", CommitEffect::Unknown))?
    }

    async fn sqlite_owned(path: PathBuf, guard: PathBuf) -> Result<Self, PortError> {
        let native_path = path.clone();
        let fence = tokio::task::spawn_blocking(move || {
            let started = std::time::Instant::now();
            let fence = fence::FileFence::acquire(
                &fence::sqlite_writer_lock(&native_path),
                true,
                || {
                    if started.elapsed() >= Duration::from_secs(5) {
                        Err(unavailable(
                            "control SQLite bootstrap admission",
                            CommitEffect::NotCommitted,
                        ))
                    } else {
                        Ok(())
                    }
                },
            )?;
            // Restore may have started while we waited to enter the new v1 directory.
            check_restore_guard(&guard)?;
            let connection = rusqlite::Connection::open_with_flags(
                &native_path,
                rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE
                    | rusqlite::OpenFlags::SQLITE_OPEN_CREATE
                    | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
            )
            .map_err(|_| unavailable("control SQLite bootstrap", CommitEffect::Unknown))?;
            connection
                .busy_timeout(Duration::from_millis(250))
                .and_then(|()| {
                    connection.execute_batch(
                        "PRAGMA fullfsync=ON; PRAGMA synchronous=FULL; PRAGMA journal_mode=WAL; PRAGMA journal_size_limit=4194304; PRAGMA secure_delete=ON;",
                    )
                })
                .map_err(|_| unavailable("control SQLite bootstrap", CommitEffect::Unknown))?;
            connection
                .close()
                .map_err(|_| unavailable("control SQLite bootstrap close", CommitEffect::Unknown))?;
            Ok::<_, PortError>(fence)
        })
        .await
        .map_err(|_| unavailable("control SQLite bootstrap worker", CommitEffect::Unknown))??;
        // Request pools only join the already initialized WAL database.
        let write_options = SqliteConnectOptions::new()
            .filename(&path)
            .pragma("fullfsync", "ON")
            .synchronous(SqliteSynchronous::Full)
            .foreign_keys(true)
            .busy_timeout(Duration::from_millis(2500))
            .pragma("cache_size", "-2048")
            .pragma("wal_autocheckpoint", "256")
            .pragma("journal_size_limit", "4194304")
            .pragma("secure_delete", "ON")
            .optimize_on_close(false, None)
            .disable_statement_logging();
        let pool = SqlitePoolOptions::new()
            .max_connections(SQLITE_MAX_ACTIVE_WRITERS as u32)
            .acquire_timeout(Duration::from_secs(2))
            .connect_with(write_options)
            .await
            .map_err(database)?;
        let migrated = SQLITE_MIGRATIONS
            .run(&pool)
            .await
            .map_err(|_| unavailable("control SQLite schema", CommitEffect::Unknown));
        if let Err(error) = migrated {
            pool.close().await;
            let _ = fence.release();
            return Err(error);
        }
        let read_options = SqliteConnectOptions::new()
            .filename(&path)
            .read_only(true)
            .foreign_keys(true)
            .busy_timeout(Duration::from_millis(250))
            .pragma("cache_size", "-2048")
            .optimize_on_close(false, None)
            .disable_statement_logging();
        let read_pool = match SqlitePoolOptions::new()
            .max_connections((MAX_ACTIVE_READERS + 4) as u32)
            .acquire_timeout(Duration::from_secs(2))
            .connect_with(read_options)
            .await
        {
            Ok(read_pool) => read_pool,
            Err(err) => {
                pool.close().await;
                let _ = fence.release();
                return Err(database(err));
            }
        };
        fence.release()?;
        Ok(Self {
            backend: Backend::Sqlite {
                pool,
                read_pool,
                path,
            },
            writes: Arc::new(RwLock::new(())),
            exports: Arc::new(Semaphore::new(1)),
            write_queue: Arc::new(Semaphore::new(MAX_QUEUED_WRITERS)),
            write_admission: Arc::new(Semaphore::new(SQLITE_MAX_ACTIVE_WRITERS)),
            read_queue: Arc::new(Semaphore::new(MAX_QUEUED_READERS)),
            read_admission: Arc::new(Semaphore::new(MAX_ACTIVE_READERS)),
        })
    }

    pub async fn postgres(config: PostgresConfig) -> Result<Self, PortError> {
        Self::open_postgres(config, None).await
    }

    /// Open a PostgreSQL control store against an unpublished restore target.
    ///
    /// Caller preconditions:
    /// - Must hold the exclusive PostgreSQL session advisory lock
    ///   (`CLOUD_RESTORE_LOCK`) so normal live openers are fenced out; this
    ///   skips the shared-lock readiness check performed by [`Self::postgres`].
    /// - PostgreSQL-only restore entry point; bounds connect, migration, and
    ///   failed-open teardown by `budget` (remaining time and cancellation) so
    ///   the caller's restore lock is never pinned indefinitely on a stalled
    ///   socket.
    pub async fn postgres_for_restore(
        config: PostgresConfig,
        authority: &notarium_core::ports::ServiceAuthority,
        budget: &CallBudget,
    ) -> Result<Self, PortError> {
        authority.require(notarium_core::ports::ServicePurpose::Restore)?;
        Self::open_postgres(config, Some(budget.clone())).await
    }

    async fn open_postgres(
        config: PostgresConfig,
        restore_budget: Option<CallBudget>,
    ) -> Result<Self, PortError> {
        tokio::spawn(Self::postgres_owned(config, restore_budget))
            .await
            .map_err(|_| {
                unavailable("control PostgreSQL bootstrap worker", CommitEffect::Unknown)
            })?
    }

    async fn postgres_owned(
        config: PostgresConfig,
        restore_budget: Option<CallBudget>,
    ) -> Result<Self, PortError> {
        let restore_ends = restore_budget
            .as_ref()
            .map(|budget| deadline_after(tokio::time::Instant::now(), budget.remaining));
        let restore_ctx = restore_budget
            .as_ref()
            .zip(restore_ends)
            .map(|(budget, ends)| (&budget.cancellation, ends));
        let options = config.options.disable_statement_logging();
        let acquire_timeout = match restore_ctx {
            Some(ctx) => {
                restore_remaining(ctx, "control_postgres_connect")?.min(Duration::from_secs(2))
            }
            None => Duration::from_secs(2),
        };
        let pool = bounded_restore_step(
            restore_ctx,
            "control_postgres_connect",
            CommitEffect::NotCommitted,
            async {
                PgPoolOptions::new()
                    .max_connections((POSTGRES_MAX_ACTIVE_WRITERS + 2) as u32)
                    .acquire_timeout(acquire_timeout)
                    .after_connect(|connection, _| {
                        Box::pin(async move {
                            sqlx::raw_sql(
                                "SET synchronous_commit TO on; SET search_path TO v1_control, pg_catalog",
                            )
                            .execute(&mut *connection)
                            .await?;
                            sqlx::query("SET statement_timeout TO '250ms'")
                                .execute(&mut *connection)
                                .await?;
                            sqlx::query("SET idle_in_transaction_session_timeout TO '500ms'")
                                .execute(connection)
                                .await?;
                            Ok(())
                        })
                    })
                    .connect_with(options.clone())
                    .await
                    .map_err(database)
            },
        )
        .await?;
        if let Err(error) = Self::postgres_migrate(&pool, restore_ctx).await {
            close_pg_pool(&pool, restore_ctx.is_some()).await;
            return Err(error);
        }
        let read_acquire = match restore_ctx {
            Some(ctx) => match restore_remaining(ctx, "control_postgres_read_connect") {
                Ok(remaining) => remaining.min(Duration::from_secs(2)),
                Err(error) => {
                    close_pg_pool(&pool, true).await;
                    return Err(error);
                }
            },
            None => Duration::from_secs(2),
        };
        let read_pool = match bounded_restore_step(
            restore_ctx,
            "control_postgres_read_connect",
            CommitEffect::NotCommitted,
            async {
                PgPoolOptions::new()
                    .max_connections((MAX_ACTIVE_READERS + 4) as u32)
                    .acquire_timeout(read_acquire)
                    .after_connect(|connection, _| {
                        Box::pin(async move {
                            sqlx::query("SET search_path TO v1_control, pg_catalog")
                                .execute(&mut *connection)
                                .await?;
                            sqlx::query("SET statement_timeout TO '250ms'")
                                .execute(&mut *connection)
                                .await?;
                            sqlx::query("SET idle_in_transaction_session_timeout TO '500ms'")
                                .execute(connection)
                                .await?;
                            Ok(())
                        })
                    })
                    .connect_with(options)
                    .await
                    .map_err(database)
            },
        )
        .await
        {
            Ok(read_pool) => read_pool,
            Err(err) => {
                close_pg_pool(&pool, restore_ctx.is_some()).await;
                return Err(err);
            }
        };
        if let Some(ctx) = restore_ctx
            && let Err(error) = restore_remaining(ctx, "control_postgres_open")
        {
            close_pg_pool(&pool, true).await;
            close_pg_pool(&read_pool, true).await;
            return Err(error);
        }
        Ok(Self {
            backend: Backend::Postgres { pool, read_pool },
            writes: Arc::new(RwLock::new(())),
            exports: Arc::new(Semaphore::new(1)),
            write_queue: Arc::new(Semaphore::new(MAX_QUEUED_WRITERS)),
            write_admission: Arc::new(Semaphore::new(POSTGRES_MAX_ACTIVE_WRITERS)),
            read_queue: Arc::new(Semaphore::new(MAX_QUEUED_READERS)),
            read_admission: Arc::new(Semaphore::new(MAX_ACTIVE_READERS)),
        })
    }

    async fn postgres_migrate(
        pool: &PgPool,
        restore_ctx: Option<(&Cancellation, tokio::time::Instant)>,
    ) -> Result<(), PortError> {
        let restoring = restore_ctx.is_some();
        let mut fence = bounded_restore_step(
            restore_ctx,
            "control_postgres_migrate",
            CommitEffect::NotCommitted,
            async { pool.acquire().await.map_err(database) },
        )
        .await?;
        fence.close_on_drop();
        let mut locked = false;
        let migrated = async {
            let fence_timeout_ms = match restore_ctx {
                Some(ctx) => restore_remaining(ctx, "control_postgres_migrate")?
                    .min(Duration::from_secs(5))
                    .as_millis()
                    .clamp(1, i32::MAX as u128),
                None => 5_000,
            };
            bounded_restore_step(
                restore_ctx,
                "control_postgres_migrate",
                CommitEffect::NotCommitted,
                async {
                    sqlx::query("SELECT set_config('statement_timeout', $1, false)")
                        .bind(format!("{fence_timeout_ms}ms"))
                        .execute(&mut *fence)
                        .await
                        .map_err(database)?;
                    sqlx::query("SET idle_session_timeout TO '30s'")
                        .execute(&mut *fence)
                        .await
                        .map_err(database)?;
                    sqlx::query("SELECT pg_advisory_lock_shared($1)")
                        .bind(BACKUP_LOCK)
                        .execute(&mut *fence)
                        .await
                        .map_err(database)?;
                    Ok(())
                },
            )
            .await?;
            locked = true;
            // The migration connection is separate from the session-level
            // fence and is explicitly closed before the fence is released.
            let mut connection = bounded_restore_step(
                restore_ctx,
                "control_postgres_migrate",
                CommitEffect::NotCommitted,
                async { pool.acquire().await.map_err(database) },
            )
            .await?;
            connection.close_on_drop();
            let migration = async {
                let mig_timeout_ms = match restore_ctx {
                    Some(ctx) => restore_remaining(ctx, "control_postgres_migrate")?
                        .min(Duration::from_secs(15))
                        .as_millis()
                        .clamp(1, i32::MAX as u128),
                    None => 15_000,
                };
                bounded_restore_step(
                    restore_ctx,
                    "control_postgres_migrate",
                    CommitEffect::NotCommitted,
                    async {
                        sqlx::query(
                            "SELECT set_config('statement_timeout', $1, false),
                                    set_config('idle_in_transaction_session_timeout', $1, false)",
                        )
                        .bind(format!("{mig_timeout_ms}ms"))
                        .execute(&mut *connection)
                        .await
                        .map_err(database)?;
                        // Check the server and this writer before the first persistent change.
                        let durable: bool = sqlx::query_scalar(
                            "SELECT pg_catalog.current_setting('fsync') = 'on'
                                AND pg_catalog.current_setting('synchronous_commit') = 'on'",
                        )
                        .fetch_one(&mut *connection)
                        .await
                        .map_err(|_| {
                            unavailable("control PostgreSQL durability", CommitEffect::NotCommitted)
                        })?;
                        if !durable {
                            return Err(unavailable(
                                "control PostgreSQL durability",
                                CommitEffect::NotCommitted,
                            ));
                        }
                        if !restoring {
                            check_postgres_restore(&mut connection).await?;
                        }
                        Ok(())
                    },
                )
                .await?;
                bounded_restore_step(
                    restore_ctx,
                    "control_postgres_schema",
                    CommitEffect::Unknown,
                    async {
                        sqlx::query("CREATE SCHEMA IF NOT EXISTS v1_control")
                            .execute(&mut *connection)
                            .await
                            .map_err(database)?;
                        POSTGRES_MIGRATIONS
                            .run_direct(None, &mut *connection, false)
                            .await
                            .map_err(|_| {
                                unavailable("control PostgreSQL schema", CommitEffect::Unknown)
                            })
                    },
                )
                .await
            }
            .await;
            let closed =
                close_pg_conn(connection, restoring, "control PostgreSQL migration close").await;
            migration?;
            closed
        }
        .await;
        let unlocked = if locked {
            let unlock = async {
                sqlx::query_scalar::<_, bool>("SELECT pg_advisory_unlock_shared($1)")
                    .bind(BACKUP_LOCK)
                    .fetch_one(&mut *fence)
                    .await
                    .map_err(database)
                    .and_then(|unlocked| {
                        if unlocked {
                            Ok(())
                        } else {
                            Err(unavailable(
                                "control PostgreSQL bootstrap fence",
                                CommitEffect::Unknown,
                            ))
                        }
                    })
            };
            if restoring {
                tokio::time::timeout(Duration::from_millis(250), unlock)
                    .await
                    .unwrap_or_else(|_| {
                        Err(unavailable(
                            "control PostgreSQL bootstrap fence",
                            CommitEffect::Unknown,
                        ))
                    })
            } else {
                unlock.await
            }
        } else {
            Ok(())
        };
        let closed = close_pg_conn(fence, restoring, "control PostgreSQL bootstrap close").await;
        migrated?;
        unlocked?;
        closed
    }

    #[cfg(test)]
    pub(crate) fn max_active_writers(&self) -> usize {
        match &self.backend {
            Backend::Sqlite { .. } => SQLITE_MAX_ACTIVE_WRITERS,
            Backend::Postgres { .. } => POSTGRES_MAX_ACTIVE_WRITERS,
        }
    }

    pub async fn close(self) {
        match self.backend {
            Backend::Sqlite {
                pool, read_pool, ..
            } => {
                read_pool.close().await;
                pool.close().await;
            }
            Backend::Postgres { pool, read_pool } => {
                read_pool.close().await;
                pool.close().await;
            }
        }
    }

    /// Close PostgreSQL pools with a wall-clock upper bound so unpublished
    /// cloud restore teardown cannot pin `CLOUD_RESTORE_LOCK` indefinitely on a
    /// stalled socket. On SQLite backends the timeout is ignored and pools
    /// close cleanly.
    pub async fn close_bounded(self, timeout: Duration) {
        match self.backend {
            Backend::Sqlite {
                pool, read_pool, ..
            } => {
                read_pool.close().await;
                pool.close().await;
            }
            Backend::Postgres { pool, read_pool } => {
                let ends = deadline_after(tokio::time::Instant::now(), timeout);
                let _ = tokio::time::timeout_at(ends, read_pool.close()).await;
                let _ = tokio::time::timeout_at(ends, pool.close()).await;
            }
        }
    }

    /// Consistent read-only snapshot without writer-fence contention, `FOR UPDATE`,
    /// or `FileFence` syscalls.
    pub(crate) async fn read(
        &self,
        budget: lease::OperationBudget,
    ) -> Result<ReadTransaction, PortError> {
        budget.check(CommitEffect::NotCommitted)?;
        let admission = match self.read_admission.clone().try_acquire_owned() {
            Ok(permit) => permit,
            Err(_) => {
                let _queue_slot = self.read_queue.clone().try_acquire_owned().map_err(|_| {
                    notarium_core::DomainError::RateLimited {
                        retry_after_ms: 1000,
                        budget: notarium_core::error::BudgetKind::Concurrency,
                    }
                })?;
                budget
                    .run(
                        async {
                            self.read_admission
                                .clone()
                                .acquire_owned()
                                .await
                                .map_err(|_| {
                                    unavailable(
                                        "control reader admission",
                                        CommitEffect::NotCommitted,
                                    )
                                })
                        },
                        CommitEffect::NotCommitted,
                    )
                    .await?
            }
        };
        budget
            .run(
                Box::pin(async {
                    let mut inner = match &self.backend {
                        Backend::Sqlite { read_pool, .. } => Transaction::Sqlite(
                            read_pool.begin().await.map_err(database_not_committed)?,
                        ),
                        Backend::Postgres { read_pool, .. } => Transaction::Postgres(
                            PgTransaction::begin_pool(
                                read_pool,
                                "BEGIN TRANSACTION ISOLATION LEVEL REPEATABLE READ READ ONLY",
                            )
                            .await
                            .map_err(database_not_committed)?,
                        ),
                    };
                    budget.configure(&mut inner).await?;
                    Ok(ReadTransaction {
                        resources: Some(ReadResources {
                            inner,
                            _admission: admission,
                        }),
                    })
                }),
                CommitEffect::NotCommitted,
            )
            .await
    }

    pub(crate) async fn write(
        &self,
        budget: lease::OperationBudget,
    ) -> Result<WriteTransaction, PortError> {
        budget.check(CommitEffect::NotCommitted)?;
        let admission = match self.write_admission.clone().try_acquire_owned() {
            Ok(permit) => permit,
            Err(_) => {
                let _queue_slot = self.write_queue.clone().try_acquire_owned().map_err(|_| {
                    notarium_core::DomainError::RateLimited {
                        retry_after_ms: 1000,
                        budget: notarium_core::error::BudgetKind::Concurrency,
                    }
                })?;
                budget
                    .run(
                        async {
                            self.write_admission
                                .clone()
                                .acquire_owned()
                                .await
                                .map_err(|_| {
                                    unavailable(
                                        "control writer admission",
                                        CommitEffect::NotCommitted,
                                    )
                                })
                        },
                        CommitEffect::NotCommitted,
                    )
                    .await?
            }
        };
        budget
            .run(
                Box::pin(async {
                    let guard = self.writes.clone().read_owned().await;
                    let file_fence = match &self.backend {
                        Backend::Sqlite { path, .. } => Some(
                            fence::FileFence::writer(
                                fence::sqlite_writer_lock(path),
                                budget.clone(),
                            )
                            .await?,
                        ),
                        Backend::Postgres { .. } => None,
                    };
                    let inner = match &self.backend {
                        Backend::Sqlite { pool, .. } => {
                            match pool
                                .begin_with("BEGIN IMMEDIATE")
                                .await
                                .map_err(database_not_committed)
                            {
                                Ok(tx) => Transaction::Sqlite(tx),
                                Err(err) => {
                                    if let Some(fence) = file_fence {
                                        let _ = fence.release();
                                    }
                                    return Err(err);
                                }
                            }
                        }
                        Backend::Postgres { pool, .. } => Transaction::Postgres(
                            PgTransaction::begin_pool(pool, "BEGIN ISOLATION LEVEL READ COMMITTED")
                                .await
                                .map_err(database_not_committed)?,
                        ),
                    };
                    let pg_commit_ceiling = budget
                        .remaining_now()
                        .saturating_add(Duration::from_secs(3))
                        .clamp(Duration::from_secs(5), Duration::from_secs(60));
                    let mut tx = WriteTransaction {
                        resources: Some(WriteResources {
                            inner,
                            file_fence,
                            schedule_pin: None,
                            pg_commit_ceiling,
                            _guard: guard,
                            _admission: admission,
                        }),
                    };
                    budget.configure(tx.inner_mut()).await?;
                    if let Transaction::Postgres(inner) = tx.inner_mut() {
                        sqlx::query("SELECT pg_advisory_xact_lock_shared($1)")
                            .bind(BACKUP_LOCK)
                            .execute(&mut **inner)
                            .await
                            .map_err(database_not_committed)?;
                    }
                    budget.check(CommitEffect::NotCommitted)?;
                    Ok(tx)
                }),
                CommitEffect::NotCommitted,
            )
            .await
    }

    /// Read a bounded epoch witness; this does not bless or repair a partial root.
    pub async fn installation(&self) -> Result<Option<InstallationId>, PortError> {
        let value: Option<String> = match &self.backend {
            Backend::Sqlite { read_pool, .. } => sqlx::query_scalar(
                "SELECT installation_id FROM v1_storage_epoch WHERE singleton=1 AND epoch_version=1 AND state='ready'",
            )
            .fetch_optional(read_pool)
            .await
            .map_err(database_not_committed)?,
            Backend::Postgres { read_pool, .. } => sqlx::query_scalar(
                "SELECT installation_id FROM v1_control.v1_storage_epoch WHERE singleton=1 AND epoch_version=1 AND state='ready'",
            )
            .fetch_optional(read_pool)
            .await
            .map_err(database_not_committed)?,
        };
        value
            .map(|value| InstallationId::parse(&value).map_err(Into::into))
            .transpose()
    }
}

pub(crate) const EXPORT_PAGE_BYTES: usize = 8 * 1024 * 1024;
pub(crate) struct RowChunk<T> {
    pub(crate) rows: Vec<T>,
    pub(crate) has_more: bool,
}
struct ByteCounter(usize);
impl std::io::Write for ByteCounter {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0 = self.0.saturating_add(bytes.len());
        if self.0 > EXPORT_PAGE_BYTES {
            return Err(std::io::Error::other("target record limit"));
        }
        Ok(bytes.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}
fn encoded_size(value: &impl serde::Serialize) -> Result<usize, PortError> {
    let mut writer = ByteCounter(0);
    serde_json::to_writer(&mut writer, value)
        .map_err(|_| invalid(ValidationReason::InvalidLimit))?;
    Ok(writer.0)
}
pub(crate) async fn collect_rows<T: serde::Serialize, S>(
    mut stream: S,
    limit: u16,
    table: target::TargetTable,
) -> Result<RowChunk<T>, PortError>
where
    S: futures_util::TryStream<Ok = T, Error = sqlx::Error> + Unpin,
{
    use futures_util::TryStreamExt;
    let envelope = encoded_size(&serde_json::json!({"table":table.name(),"row":null}))? - 4;
    let mut rows = Vec::new();
    let mut bytes = 0usize;
    while let Some(row) = stream.try_next().await.map_err(database_not_committed)? {
        // Match TargetRecord's exact tagged envelope used by import admission.
        let size = encoded_size(&row)?.saturating_add(envelope);
        if size > EXPORT_PAGE_BYTES {
            return Err(invalid(ValidationReason::InvalidLimit));
        }
        if rows.len() == usize::from(limit) || bytes.saturating_add(size) > EXPORT_PAGE_BYTES {
            return Ok(RowChunk {
                rows,
                has_more: true,
            });
        }
        bytes += size;
        rows.push(row);
    }
    Ok(RowChunk {
        rows,
        has_more: false,
    })
}

struct CloseOnAbortPg(Option<sqlx::pool::PoolConnection<sqlx::Postgres>>);
impl CloseOnAbortPg {
    fn as_mut(&mut self) -> &mut sqlx::pool::PoolConnection<sqlx::Postgres> {
        self.0.as_mut().expect("active PostgreSQL connection")
    }
    fn disarm(mut self) -> sqlx::pool::PoolConnection<sqlx::Postgres> {
        self.0.take().expect("active PostgreSQL connection")
    }
}
impl Drop for CloseOnAbortPg {
    fn drop(&mut self) {
        if let Some(mut conn) = self.0.take() {
            conn.close_on_drop();
        }
    }
}

/// PostgreSQL transaction wrapper that closes the underlying pooled socket if
/// dropped during `BEGIN`, mid-transaction, or during `COMMIT`/`ROLLBACK`.
/// This closes the `sqlx-postgres` mid-`BEGIN` cancellation gap with zero extra
/// SQL round-trips on the happy path.
pub(crate) struct PgTransaction {
    conn: Option<sqlx::pool::PoolConnection<sqlx::Postgres>>,
}
impl PgTransaction {
    pub(crate) async fn begin_pool(
        pool: &PgPool,
        statement: &'static str,
    ) -> Result<Self, sqlx::Error> {
        let conn = pool.acquire().await?;
        Self::begin_conn(conn, statement).await
    }
    pub(crate) async fn begin_conn(
        conn: sqlx::pool::PoolConnection<sqlx::Postgres>,
        statement: &'static str,
    ) -> Result<Self, sqlx::Error> {
        let mut guarded = CloseOnAbortPg(Some(conn));
        sqlx::raw_sql(statement)
            .execute(&mut **guarded.as_mut())
            .await?;
        Ok(Self {
            conn: Some(guarded.disarm()),
        })
    }
    pub(crate) async fn commit(mut self) -> Result<(), sqlx::Error> {
        let mut guarded = CloseOnAbortPg(self.conn.take());
        sqlx::raw_sql("COMMIT")
            .execute(&mut **guarded.as_mut())
            .await?;
        let _ = guarded.disarm();
        Ok(())
    }
    pub(crate) async fn rollback(mut self) -> Result<(), sqlx::Error> {
        let mut guarded = CloseOnAbortPg(self.conn.take());
        sqlx::raw_sql("ROLLBACK")
            .execute(&mut **guarded.as_mut())
            .await?;
        let _ = guarded.disarm();
        Ok(())
    }
}
impl std::ops::Deref for PgTransaction {
    type Target = sqlx::PgConnection;
    fn deref(&self) -> &Self::Target {
        self.conn.as_ref().expect("live PostgreSQL transaction")
    }
}
impl std::ops::DerefMut for PgTransaction {
    fn deref_mut(&mut self) -> &mut Self::Target {
        self.conn.as_mut().expect("live PostgreSQL transaction")
    }
}
impl Drop for PgTransaction {
    fn drop(&mut self) {
        if let Some(mut conn) = self.conn.take() {
            conn.close_on_drop();
        }
    }
}

pub(crate) enum Transaction {
    Sqlite(sqlx::Transaction<'static, sqlx::Sqlite>),
    Postgres(PgTransaction),
}

const PG_ROLLBACK_TIMEOUT: Duration = Duration::from_secs(2);

struct ReadResources {
    inner: Transaction,
    _admission: OwnedSemaphorePermit,
}

pub(crate) struct ReadTransaction {
    resources: Option<ReadResources>,
}
impl ReadTransaction {
    pub(crate) fn inner_mut(&mut self) -> &mut Transaction {
        &mut self
            .resources
            .as_mut()
            .expect("live read transaction")
            .inner
    }
    pub(crate) async fn finish(mut self) -> Result<(), PortError> {
        let ReadResources { inner, _admission } =
            self.resources.take().expect("live read transaction");
        let result = match inner {
            Transaction::Sqlite(tx) => tx.rollback().await.map_err(database_not_committed),
            Transaction::Postgres(tx) => {
                match tokio::time::timeout(PG_ROLLBACK_TIMEOUT, tx.rollback()).await {
                    Ok(res) => res.map_err(database_not_committed),
                    Err(_) => Err(PortError::DeadlineExceeded(lease::budget_failure(
                        CommitEffect::NotCommitted,
                    ))),
                }
            }
        };
        drop(_admission);
        result
    }
    pub(crate) async fn rollback(self) -> Result<(), PortError> {
        self.finish().await
    }
    pub(crate) async fn finish_with_budget(
        self,
        budget: &lease::OperationBudget,
    ) -> Result<(), PortError> {
        // The cleanup holds the read permit until the database acknowledges
        // rollback, even if the caller's budget expires while waiting.
        let cleanup = tokio::spawn(self.finish());
        budget
            .run(
                async {
                    cleanup.await.map_err(|_| {
                        unavailable("control read cleanup", CommitEffect::NotCommitted)
                    })?
                },
                CommitEffect::NotCommitted,
            )
            .await
    }
}

struct WriteResources {
    inner: Transaction,
    file_fence: Option<fence::FileFence>,
    schedule_pin: Option<Box<dyn notarium_core::ports::ScheduleAbilityLease>>,
    pg_commit_ceiling: Duration,
    _guard: OwnedRwLockReadGuard<()>,
    _admission: OwnedSemaphorePermit,
}
impl WriteResources {
    async fn rollback(self) -> Result<(), PortError> {
        let Self {
            inner,
            schedule_pin,
            pg_commit_ceiling: _,
            _guard,
            _admission,
            file_fence,
        } = self;
        let result = match inner {
            Transaction::Sqlite(tx) => tx.rollback().await.map_err(database_not_committed),
            Transaction::Postgres(tx) => {
                match tokio::time::timeout(PG_ROLLBACK_TIMEOUT, tx.rollback()).await {
                    Ok(res) => res.map_err(database_not_committed),
                    Err(_) => Err(PortError::DeadlineExceeded(lease::budget_failure(
                        CommitEffect::NotCommitted,
                    ))),
                }
            }
        };
        let fence_result = if let Some(fence) = file_fence {
            fence.release()
        } else {
            Ok(())
        };
        if let Some(mut pin) = schedule_pin {
            let _ = pin.close().await;
        }
        drop(_guard);
        drop(_admission);
        result?;
        fence_result
    }
    async fn commit(self) -> Result<(), PortError> {
        let Self {
            inner,
            schedule_pin,
            pg_commit_ceiling,
            _guard,
            _admission,
            file_fence,
        } = self;
        let result = match inner {
            Transaction::Sqlite(tx) => tx.commit().await.map_err(database),
            Transaction::Postgres(mut tx) => {
                if let Some(pin_deadline) = schedule_pin.as_ref().and_then(|pin| pin.pin_deadline())
                {
                    const PIN_ABORT_THRESHOLD: Duration = Duration::from_millis(150);
                    const PIN_COMMIT_POST_SAFETY: Duration = Duration::from_millis(25);
                    const MAX_PG_COMMIT_TIMEOUT: Duration = Duration::from_secs(29);
                    let rem = pin_deadline.saturating_duration_since(std::time::Instant::now());
                    if rem <= PIN_ABORT_THRESHOLD {
                        let _ =
                            tokio::time::timeout(Duration::from_millis(25), tx.rollback()).await;
                        Err(PortError::DeadlineExceeded(lease::budget_failure(
                            CommitEffect::NotCommitted,
                        )))
                    } else {
                        let reserve = if rem > Duration::from_millis(600) {
                            Duration::from_millis(250)
                        } else {
                            Duration::from_millis(125)
                        };
                        let set_config_budget = rem
                            .saturating_sub(if rem > Duration::from_millis(600) {
                                Duration::from_millis(300)
                            } else {
                                PIN_ABORT_THRESHOLD
                            })
                            .min(Duration::from_secs(5));
                        let commit_budget = rem.saturating_sub(reserve).min(MAX_PG_COMMIT_TIMEOUT);
                        let commit_ms = commit_budget.as_millis().clamp(1, i32::MAX as u128);
                        let setting = format!("{commit_ms}ms");
                        match tokio::time::timeout(
                            set_config_budget,
                            sqlx::query("SELECT set_config('statement_timeout',$1,true)")
                                .bind(&setting)
                                .execute(&mut *tx),
                        )
                        .await
                        {
                            Ok(Ok(_)) => {
                                let rem_after = pin_deadline
                                    .saturating_duration_since(std::time::Instant::now());
                                let required = Duration::from_millis(commit_ms as u64)
                                    .saturating_add(PIN_COMMIT_POST_SAFETY);
                                if rem_after < required {
                                    let _ = tokio::time::timeout(
                                        Duration::from_millis(25),
                                        tx.rollback(),
                                    )
                                    .await;
                                    Err(PortError::DeadlineExceeded(lease::budget_failure(
                                        CommitEffect::NotCommitted,
                                    )))
                                } else {
                                    let commit_ceiling = Duration::from_millis(commit_ms as u64)
                                        .saturating_add(Duration::from_secs(2));
                                    match tokio::time::timeout(commit_ceiling, tx.commit()).await {
                                        Ok(res) => res.map_err(database),
                                        Err(_) => Err(PortError::DeadlineExceeded(
                                            lease::budget_failure(CommitEffect::Unknown),
                                        )),
                                    }
                                }
                            }
                            Ok(Err(err)) => {
                                let _ =
                                    tokio::time::timeout(Duration::from_millis(25), tx.rollback())
                                        .await;
                                Err(database_not_committed(err))
                            }
                            Err(_) => {
                                drop(tx);
                                Err(PortError::DeadlineExceeded(lease::budget_failure(
                                    CommitEffect::NotCommitted,
                                )))
                            }
                        }
                    }
                } else {
                    match tokio::time::timeout(pg_commit_ceiling, tx.commit()).await {
                        Ok(res) => res.map_err(database),
                        Err(_) => Err(PortError::DeadlineExceeded(lease::budget_failure(
                            CommitEffect::Unknown,
                        ))),
                    }
                }
            }
        };
        let fence_result = if let Some(fence) = file_fence {
            fence.release()
        } else {
            Ok(())
        };
        if let Some(mut pin) = schedule_pin {
            let _ = pin.close().await;
        }
        drop(_guard);
        drop(_admission);
        result?;
        // `tx.commit()` is already durable and `fence.release(self)` closed the
        // file descriptor on return, releasing the OS lock; do not misreport
        // `CommitEffect::NotCommitted` after a committed write.
        let _ = fence_result;
        Ok(())
    }
}
pub(crate) struct WriteTransaction {
    resources: Option<WriteResources>,
}
impl WriteTransaction {
    /// The native writer owns this lease until commit or rollback ACK, even
    /// when the operation abandons its wait for the native writer.
    pub(crate) fn hold_schedule_pin(
        &mut self,
        pin: Box<dyn notarium_core::ports::ScheduleAbilityLease>,
    ) {
        self.resources
            .as_mut()
            .expect("live write transaction")
            .schedule_pin = Some(pin);
    }
    pub(crate) fn inner_mut(&mut self) -> &mut Transaction {
        &mut self
            .resources
            .as_mut()
            .expect("live write transaction")
            .inner
    }
    pub(crate) fn has_attached_leases(&self) -> bool {
        self.resources
            .as_ref()
            .is_some_and(|resources| resources.schedule_pin.is_some())
    }
    pub(crate) fn pin_deadline(&self) -> Option<std::time::Instant> {
        self.resources
            .as_ref()
            .and_then(|resources| resources.schedule_pin.as_ref()?.pin_deadline())
    }
    pub(crate) async fn rollback(mut self) -> Result<(), PortError> {
        let resources = self.resources.take().expect("live write transaction");
        Box::pin(resources.rollback()).await
    }
    pub(crate) fn spawn_rollback(mut self) -> tokio::task::JoinHandle<Result<(), PortError>> {
        let resources = self.resources.take().expect("live write transaction");
        tokio::spawn(resources.rollback())
    }
    pub(crate) fn spawn_commit(mut self) -> tokio::task::JoinHandle<Result<(), PortError>> {
        let resources = self.resources.take().expect("live write transaction");
        tokio::spawn(resources.commit())
    }
    pub(crate) async fn commit(mut self) -> Result<(), PortError> {
        let resources = self.resources.take().expect("live write transaction");
        Box::pin(resources.commit()).await
    }
}

fn deadline_after(now: tokio::time::Instant, duration: Duration) -> tokio::time::Instant {
    now.checked_add(duration)
        .filter(|at| at.checked_add(Duration::from_millis(1)).is_some())
        .unwrap_or_else(|| tokio::time::sleep(duration).deadline())
}

fn restore_remaining(
    ctx: (&Cancellation, tokio::time::Instant),
    label: &'static str,
) -> Result<Duration, PortError> {
    let (cancel, ends) = ctx;
    if cancel.is_cancelled() {
        return Err(cancelled(label, CommitEffect::NotCommitted));
    }
    let remaining = ends.saturating_duration_since(tokio::time::Instant::now());
    if remaining.is_zero() {
        return Err(deadline_exceeded(label, CommitEffect::NotCommitted));
    }
    Ok(remaining)
}

async fn bounded_restore_step<T, F: std::future::Future<Output = Result<T, PortError>>>(
    restore_ctx: Option<(&Cancellation, tokio::time::Instant)>,
    label: &'static str,
    effect: CommitEffect,
    fut: F,
) -> Result<T, PortError> {
    let Some((cancel, ends)) = restore_ctx else {
        return fut.await;
    };
    restore_remaining((cancel, ends), label)?;
    tokio::select! {
        biased;
        () = cancel.cancelled() => Err(cancelled(label, effect)),
        () = tokio::time::sleep_until(ends) => Err(deadline_exceeded(label, effect)),
        res = fut => res,
    }
}

async fn close_pg_conn(
    conn: sqlx::pool::PoolConnection<sqlx::Postgres>,
    bounded: bool,
    label: &'static str,
) -> Result<(), PortError> {
    if bounded {
        tokio::time::timeout(Duration::from_millis(250), conn.close())
            .await
            .map_err(|_| unavailable(label, CommitEffect::Unknown))
            .and_then(|res| res.map_err(database))
    } else {
        conn.close().await.map_err(database)
    }
}

async fn close_pg_pool(pool: &PgPool, bounded: bool) {
    if bounded {
        let _ = tokio::time::timeout(Duration::from_millis(250), pool.close()).await;
    } else {
        pool.close().await;
    }
}

#[cfg(test)]
mod schema_tests {
    use super::*;
    use std::collections::BTreeSet;

    #[test]
    fn parsed_postgres_control_schema_matches_target_tables() {
        let schema = expected_postgres_control_schema();
        let parsed: BTreeSet<&str> = schema.keys().copied().collect();
        let expected: BTreeSet<&str> = TargetTable::ALL.iter().map(|t| t.name()).collect();
        assert_eq!(parsed, expected);
        assert!(
            schema
                .get("secret_keyring")
                .unwrap()
                .contains(&("created_at", "bigint", true))
        );
        assert!(schema.get("agent_retrievals").unwrap().contains(&(
            "top_score",
            "double precision",
            false
        )));
    }
}
