use super::*;

// ============================================================================
// PostgreSQL prepared / pinned connection state (`PostgresSpoolV1`)
// ============================================================================

pub(super) async fn open_backup_connection(
    store: &CanonicalStore,
) -> Result<PgConnection, PortError> {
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

pub(super) struct PgPreparedSource {
    pub(super) source: Option<PgConnection>,
    pub(super) store: CanonicalStore,
    pub(super) backend_pid: i32,
    pub(super) generation: ArtifactId,
    pub(super) barrier: Option<PgConnection>,
    pub(super) barrier_pid: i32,
    pub(super) pinned_at: Option<Instant>,
    pub(super) tmp_path: PathBuf,
    pub(super) tmp_file: Option<File>,
    pub(super) rollback_failure: Option<PortError>,
}

impl PgPreparedSource {
    pub(super) async fn abort_cleanly(&mut self) -> Result<(), PortError> {
        self.tmp_file.take();
        if let Some(mut conn) = self.source.take() {
            self.rollback_failure = rollback_backup_connection(&mut conn, "pg_backup_source_close")
                .await
                .err();
        }
        self.rollback_failure.clone().map_or(Ok(()), Err)
    }

    pub(super) async fn cancel_and_close(&mut self) -> Result<(), PortError> {
        if self.source.is_some() {
            self.cancel_backend(self.backend_pid).await;
        }
        self.abort_cleanly().await
    }

    pub(super) async fn cancel_backend(&self, backend_pid: i32) {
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

    pub(super) fn detach_abort_cleanup(&mut self, inner: &CanonicalInner) {
        self.tmp_file.take();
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

pub(super) async fn rollback_backup_connection(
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

pub(super) const PG_BACKUP_BARRIER_SQL: &str =
    "SELECT pg_advisory_xact_lock(hashtextextended(current_schema(), 7311229)) WHERE $1";

pub(super) async fn warm_pg_backup_barrier(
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
    "SELECT 0::int2 AS kind, schema_version::bigint AS num_col, installation_id COLLATE \"C\" AS id_col,
            manifest_checksum AS bytes_col,
            set_config('statement_timeout', $1, true), set_config('idle_in_transaction_session_timeout', $1, true)
     FROM schema_meta
     WHERE singleton_id = 1 AND epoch_version = 1 AND migration_state = 'ready'
     UNION ALL
     SELECT 1::int2, last_seq, space_id COLLATE \"C\", history_incarnation, NULL, NULL FROM spaces
     UNION ALL
     SELECT 2::int2, NULL, NULL::text COLLATE \"C\", NULL, NULL, NULL
     WHERE EXISTS (SELECT 1 FROM blob_retirements WHERE ",
    ") ORDER BY kind, id_col"
);

pub(super) async fn warm_pg_backup_connection(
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

pub(super) async fn pin_and_read_pg_witness(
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

enum SpoolWriteCmd {
    Chunk(Vec<u8>),
    Flush(tokio::sync::oneshot::Sender<Result<(), PortError>>),
    SyncAndClose,
}

struct HashingSpoolWriter {
    tx: Option<tokio::sync::mpsc::Sender<SpoolWriteCmd>>,
    done: Option<tokio::sync::oneshot::Receiver<Result<(), PortError>>>,
    buffer: Vec<u8>,
    hasher: blake3::Hasher,
    bytes_written: u64,
    started: Instant,
    budget: BackupBudget,
}

const PG_SPOOL_WRITER_PIPELINE_SLOTS: usize = 4;
// In addition to queued chunks, the sender can hold both a pending send and
// a fresh staging buffer while the worker holds a chunk and its BufWriter.
pub(super) const PG_SPOOL_WRITER_BYTES: usize =
    (PG_SPOOL_WRITER_PIPELINE_SLOTS + 4) * STREAM_IO_BUF_BYTES;

fn pg_spool_working_bytes(witness_capacity: usize) -> usize {
    // Drop the encoded witness before the first FETCH. Both phases use the writer.
    PG_SPOOL_WRITER_BYTES + witness_capacity.max(PG_SPOOL_PAGE_BUDGET_BYTES + PG_SLICE_MAX_BYTES)
}

#[cfg(all(test, target_os = "linux"))]
struct SpoolWritePause {
    path: PathBuf,
    arrived: tokio::sync::oneshot::Sender<()>,
    resume: std::sync::mpsc::Receiver<()>,
}

#[cfg(all(test, target_os = "linux"))]
static SPOOL_WRITE_PAUSES: std::sync::Mutex<Vec<SpoolWritePause>> =
    std::sync::Mutex::new(Vec::new());

#[cfg(all(test, target_os = "linux"))]
pub(super) fn stall_pg_spool_write(
    path: &Path,
) -> (
    tokio::sync::oneshot::Receiver<()>,
    std::sync::mpsc::Sender<()>,
) {
    let (arrived, waiting) = tokio::sync::oneshot::channel();
    let (release, resume) = std::sync::mpsc::channel();
    SPOOL_WRITE_PAUSES.lock().unwrap().push(SpoolWritePause {
        path: path.to_owned(),
        arrived,
        resume,
    });
    (waiting, release)
}

#[cfg(all(test, target_os = "linux"))]
fn pause_pg_spool_write_at(path: &Path) {
    let mut pauses = SPOOL_WRITE_PAUSES.lock().unwrap();
    let Some(index) = pauses.iter().position(|p| p.path == path) else {
        return;
    };
    let pause = pauses.swap_remove(index);
    drop(pauses);
    let _ = pause.arrived.send(());
    let _ = pause
        .resume
        .recv_timeout(std::time::Duration::from_secs(10));
}

impl HashingSpoolWriter {
    fn spawn(
        file: File,
        #[cfg(all(test, target_os = "linux"))] tmp_path: PathBuf,
        started: Instant,
        budget: BackupBudget,
    ) -> Result<Self, PortError> {
        let (tx, mut rx) =
            tokio::sync::mpsc::channel::<SpoolWriteCmd>(PG_SPOOL_WRITER_PIPELINE_SLOTS);
        let done = pool::spawn_stream_io("pg_spool_writer", move || {
            let mut writer = BufWriter::with_capacity(STREAM_IO_BUF_BYTES, file);
            while let Some(cmd) = rx.blocking_recv() {
                match cmd {
                    SpoolWriteCmd::Chunk(chunk) => {
                        #[cfg(all(test, target_os = "linux"))]
                        pause_pg_spool_write_at(&tmp_path);
                        writer.write_all(&chunk).map_err(|err| {
                            internal_not_committed("pg_spool_write", err.to_string())
                        })?;
                    }
                    SpoolWriteCmd::Flush(reply) => {
                        let res = writer.flush().map_err(|err| {
                            internal_not_committed("pg_spool_flush", err.to_string())
                        });
                        let _ = reply.send(res);
                    }
                    SpoolWriteCmd::SyncAndClose => {
                        writer.flush().map_err(|err| {
                            internal_not_committed("pg_spool_flush", err.to_string())
                        })?;
                        let file = writer.into_inner().map_err(|err| {
                            internal_not_committed("pg_spool_into_inner", err.error().to_string())
                        })?;
                        file.sync_all().map_err(|err| {
                            internal_not_committed("pg_spool_fsync_tmp", err.to_string())
                        })?;
                        return Ok(());
                    }
                }
            }
            Ok(())
        })?;
        Ok(Self {
            tx: Some(tx),
            done: Some(done),
            buffer: Vec::with_capacity(STREAM_IO_BUF_BYTES),
            hasher: blake3::Hasher::new(),
            bytes_written: 0,
            started,
            budget,
        })
    }

    async fn flush_buffer(&mut self, cancellation: &Cancellation) -> Result<(), PortError> {
        if self.buffer.is_empty() {
            return Ok(());
        }
        let chunk = std::mem::replace(&mut self.buffer, Vec::with_capacity(STREAM_IO_BUF_BYTES));
        let Some(tx) = self.tx.as_ref() else {
            return Err(internal_not_committed(
                "pg_spool_write",
                "spool writer already closed",
            ));
        };
        let elapsed = self.started.elapsed();
        let rem = self.budget.deadline.saturating_sub(elapsed);
        if rem.is_zero() {
            return Err(DomainError::validation(ValidationReason::BudgetExceeded).into());
        }
        tokio::select! {
            biased;
            () = cancellation.cancelled() => Err(cancelled_not_committed(
                "pg_backup_cancelled",
                "PostgreSQL backup spool cancelled",
            )),
            res = tokio::time::timeout(rem, tx.send(SpoolWriteCmd::Chunk(chunk))) => match res {
                Ok(Ok(())) => Ok(()),
                Ok(Err(_)) => Err(self.take_worker_error().await),
                Err(_) => Err(DomainError::validation(ValidationReason::BudgetExceeded).into()),
            },
        }
    }

    async fn write_bytes(
        &mut self,
        bytes: &[u8],
        cancellation: &Cancellation,
    ) -> Result<(), PortError> {
        let next_bytes = self.bytes_written.saturating_add(bytes.len() as u64);
        self.budget.check(BackupProgress {
            elapsed: self.started.elapsed(),
            retention: BackupRetentionProgress::PostgresSnapshot {
                age: self.started.elapsed(),
            },
            spool_bytes: next_bytes,
        })?;
        self.hasher.update(bytes);
        self.bytes_written = next_bytes;
        let mut remaining = bytes;
        while !remaining.is_empty() {
            let space = STREAM_IO_BUF_BYTES.saturating_sub(self.buffer.len());
            let take = remaining.len().min(space);
            self.buffer.extend_from_slice(&remaining[..take]);
            remaining = &remaining[take..];
            if self.buffer.len() >= STREAM_IO_BUF_BYTES {
                self.flush_buffer(cancellation).await?;
            }
        }
        Ok(())
    }

    async fn flush_trailer(
        &mut self,
        cancellation: &Cancellation,
    ) -> Result<(u64, ContentDigest), PortError> {
        // Finalizing leaves the hasher ready to include the trailer in the file digest.
        let body_digest = self.hasher.finalize();
        self.write_bytes(body_digest.as_bytes(), cancellation)
            .await?;
        self.flush_buffer(cancellation).await?;
        let (reply_tx, reply_rx) = tokio::sync::oneshot::channel();
        let Some(tx) = self.tx.as_ref() else {
            return Err(internal_not_committed(
                "pg_spool_flush",
                "spool writer already closed",
            ));
        };
        let elapsed = self.started.elapsed();
        let rem = self.budget.deadline.saturating_sub(elapsed);
        if rem.is_zero() {
            return Err(DomainError::validation(ValidationReason::BudgetExceeded).into());
        }
        tokio::select! {
            biased;
            () = cancellation.cancelled() => return Err(cancelled_not_committed(
                "pg_backup_cancelled",
                "PostgreSQL backup spool cancelled",
            )),
            res = tokio::time::timeout(rem, tx.send(SpoolWriteCmd::Flush(reply_tx))) => match res {
                Ok(Ok(())) => {}
                Ok(Err(_)) => return Err(self.take_worker_error().await),
                Err(_) => return Err(DomainError::validation(ValidationReason::BudgetExceeded).into()),
            },
        }
        let elapsed = self.started.elapsed();
        let rem = self.budget.deadline.saturating_sub(elapsed);
        tokio::select! {
            biased;
            () = cancellation.cancelled() => return Err(cancelled_not_committed(
                "pg_backup_cancelled",
                "PostgreSQL backup spool cancelled",
            )),
            res = tokio::time::timeout(rem.max(Duration::from_millis(1)), reply_rx) => match res {
                Ok(Ok(Ok(()))) => {}
                Ok(Ok(Err(err))) => return Err(err),
                Ok(Err(_)) => return Err(self.take_worker_error().await),
                Err(_) => return Err(DomainError::validation(ValidationReason::BudgetExceeded).into()),
            },
        }
        let whole_digest = ContentDigest::from_bytes(*self.hasher.finalize().as_bytes());
        Ok((self.bytes_written, whole_digest))
    }

    async fn sync_and_close(mut self) -> Result<(), PortError> {
        if let Some(tx) = self.tx.take() {
            let _ = tx.send(SpoolWriteCmd::SyncAndClose).await;
        }
        if let Some(done) = self.done.take() {
            done.await
                .map_err(|err| internal_not_committed("pg_spool_fsync_tmp", err.to_string()))??;
        }
        Ok(())
    }

    async fn abort_and_wait(mut self) {
        self.tx.take();
        if let Some(done) = self.done.take() {
            let _ = done.await;
        }
    }

    async fn take_worker_error(&mut self) -> PortError {
        self.tx.take();
        if let Some(done) = self.done.take() {
            match done.await {
                Ok(Err(err)) => return err,
                Ok(Ok(())) => {}
                Err(err) => return internal_not_committed("pg_spool_write", err.to_string()),
            }
        }
        internal_not_committed("pg_spool_write", "spool writer exited unexpectedly")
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

pub(super) async fn stream_postgres_spool_v1(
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

    let tmp_file = pg.tmp_file.take().ok_or_else(|| {
        internal_not_committed("pg_spool_tmp_missing", "pre-created spool file missing")
    })?;
    let mut spool_writer = HashingSpoolWriter::spawn(
        tmp_file,
        #[cfg(all(test, target_os = "linux"))]
        pg.tmp_path.clone(),
        started,
        budget,
    )?;
    let mut witness_capacity = 0usize;
    let mut max_slice_seen = 0usize;
    let mut slice_or_row_ops = 0u64;

    let stream_res: Result<(u64, ContentDigest), PortError> = async {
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
        // Verify UTF-8 server encoding, table durability (`relkind='r' AND relpersistence='p'`),
        // and exact physical column names, types (`integer` vs `bigint`), and nullability in a
        // single bounded pg_catalog round-trip outside the write pause.
        let encoding: String = run_pg_query_bounded(
            started,
            budget,
            cancellation,
            sqlx::query_scalar("SELECT current_setting('server_encoding')")
                .persistent(false)
                .fetch_one(&mut *conn),
        )
        .await?;
        if encoding != "UTF8" {
            return Err(internal_not_committed(
                "pg_backup_non_utf8",
                format!("expected UTF8 server_encoding, got {encoding}"),
            ));
        }
        {
            use crate::schema::manifest::PROJECTION_SPACE_OWNERS_SPEC;

            let expected_col_rows: usize = CANONICAL_TABLES
                .iter()
                .chain(std::iter::once(&PROJECTION_SPACE_OWNERS_SPEC))
                .map(|table| table.columns.len())
                .sum();
            type CatalogColRow = (
                String,
                bool,
                Option<String>,
                Option<String>,
                Option<bool>,
            );
            let catalog_rows: Vec<CatalogColRow> = run_pg_query_bounded(
                started,
                budget,
                cancellation,
                sqlx::query_as(
                    "SELECT c.relname::text,
                            (c.relkind = 'r' AND c.relpersistence = 'p') AS permanent,
                            a.attname::text,
                            a.atttypid::regtype::text,
                            a.attnotnull
                     FROM pg_catalog.pg_class c
                     JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace
                     LEFT JOIN pg_catalog.pg_attribute a
                       ON a.attrelid = c.oid AND a.attnum > 0 AND NOT a.attisdropped
                     WHERE n.nspname = current_schema()
                       AND c.relkind IN ('r', 'p', 'v', 'm', 'f')
                     ORDER BY c.relname, a.attnum
                     LIMIT $1",
                )
                .bind((expected_col_rows + 1) as i64)
                .persistent(false)
                .fetch_all(&mut *conn),
            )
            .await?;
            if catalog_rows.len() > expected_col_rows {
                return Err(DomainError::validation(ValidationReason::InvalidState).into());
            }
            let mut observed_cols: std::collections::BTreeMap<&str, Vec<(&str, &str, bool)>> =
                std::collections::BTreeMap::new();
            for (relname, permanent, col_name, col_type, not_null) in &catalog_rows {
                if !*permanent {
                    return Err(DomainError::validation(ValidationReason::InvalidState).into());
                }
                let cols = observed_cols.entry(relname.as_str()).or_default();
                if let (Some(name), Some(ty), Some(nn)) = (col_name, col_type, not_null) {
                    cols.push((name.as_str(), ty.as_str(), *nn));
                }
            }
            let mut expected_tables = crate::schema::manifest::expected_table_names();
            expected_tables.insert(PROJECTION_SPACE_OWNERS_SPEC.name);
            if observed_cols.len() != expected_tables.len()
                || !observed_cols
                    .keys()
                    .all(|name| expected_tables.contains(name))
            {
                return Err(DomainError::validation(ValidationReason::InvalidState).into());
            }
            for spec in CANONICAL_TABLES
                .iter()
                .chain(std::iter::once(&PROJECTION_SPACE_OWNERS_SPEC))
            {
                let Some(cols) = observed_cols.get(spec.name) else {
                    return Err(DomainError::validation(ValidationReason::InvalidState).into());
                };
                if cols.len() != spec.columns.len() {
                    return Err(DomainError::validation(ValidationReason::InvalidState).into());
                }
                for ((name, ty, not_null), col_spec) in cols.iter().zip(spec.columns.iter()) {
                    if *name != col_spec.name
                        || *ty
                            != crate::schema::manifest::expected_pg_column_type(spec.name, col_spec)
                        || *not_null != !col_spec.nullable
                    {
                        return Err(DomainError::validation(ValidationReason::InvalidState).into());
                    }
                }
            }
            // Verify `projection_space_owners` primary key and all canonical non-PK
            // indexes inside the same snapshot before emitting any spool bytes.
            let owner_pk: Vec<String> = run_pg_query_bounded(
                started,
                budget,
                cancellation,
                sqlx::query_scalar(
                    "SELECT a.attname::text
                     FROM pg_catalog.pg_index i
                     JOIN pg_catalog.pg_class c ON c.oid = i.indrelid
                     JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace
                     JOIN unnest(i.indkey) WITH ORDINALITY AS k(attnum, ord) ON true
                     JOIN pg_catalog.pg_attribute a ON a.attrelid = c.oid AND a.attnum = k.attnum
                     WHERE n.nspname = current_schema()
                       AND c.relname = 'projection_space_owners'
                       AND i.indisprimary
                     ORDER BY k.ord ASC
                     LIMIT 2",
                )
                .persistent(false)
                .fetch_all(&mut *conn),
            )
            .await?;
            let owner_pk_refs: Vec<&str> = owner_pk.iter().map(String::as_str).collect();
            if owner_pk_refs.as_slice() != PROJECTION_SPACE_OWNERS_SPEC.primary_key {
                return Err(DomainError::validation(ValidationReason::InvalidState).into());
            }
            let idx_rows = run_pg_query_bounded(
                started,
                budget,
                cancellation,
                crate::schema::fetch_postgres_indexes(&mut *conn, None),
            )
            .await?;
            crate::schema::check_postgres_indexes(&idx_rows)?;
            // Drop catalog buffers before encoding the backup witness so peak
            // working memory stays inside the 8 MiB spool budget.
        }

        // Header: magic + schema_version + manifest_checksum + witness_msgpack + table_count
        spool_writer.write_bytes(POSTGRES_SPOOL_V1_MAGIC, cancellation).await?;
        spool_writer.write_bytes(&CANONICAL_SCHEMA_VERSION.to_be_bytes(), cancellation).await?;
        spool_writer.write_bytes(manifest_checksum().as_bytes(), cancellation).await?;

        let witness_bytes = encode_pg_witness(witness)?;
        let witness_len = u32::try_from(witness_bytes.len()).map_err(|_| {
            internal_not_committed("pg_spool_witness_too_large", "witness > u32::MAX")
        })?;
        spool_writer.write_bytes(&witness_len.to_be_bytes(), cancellation).await?;
        spool_writer.write_bytes(&witness_bytes, cancellation).await?;
        witness_capacity = witness_bytes.capacity();
        drop(witness_bytes);

        let table_count = u32::try_from(CANONICAL_TABLES.len()).expect("table count fits in u32");
        spool_writer.write_bytes(&table_count.to_be_bytes(), cancellation).await?;

        for (t_idx, table) in CANONICAL_TABLES.iter().enumerate() {
            let name_bytes = table.name.as_bytes();
            let name_len = u16::try_from(name_bytes.len()).expect("table name fits in u16");
            spool_writer.write_bytes(&name_len.to_be_bytes(), cancellation).await?;
            spool_writer.write_bytes(name_bytes, cancellation).await?;

            let col_count = u16::try_from(table.columns.len()).expect("col count fits in u16");
            spool_writer.write_bytes(&col_count.to_be_bytes(), cancellation).await?;

            if super::CAPTURE_TRANSIENT_TABLES.contains(&table.name) {
                // Include the required frames without source worker ownership,
                // its export snapshots or pointers to unbacked job objects.
                spool_writer.write_bytes(&[0], cancellation).await?;
                spool_writer.write_bytes(&0u64.to_be_bytes(), cancellation).await?;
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
                    }
                    LogicalColKind::Text | LogicalColKind::Bytes => {
                        let inline_limit = pg_spool_inline_limit(column.name);
                        projections.push(format!("octet_length(\"{}\")::BIGINT", column.name));
                        projections.push(format!(
                            "CASE WHEN octet_length(\"{0}\") <= {inline_limit} THEN \"{0}\" END",
                            column.name
                        ));
                    }
                }
            }
            let page_rows = pg_spool_page_rows(*table);
            // Fetch bounded rows together with ordinary field data. Oversized
            // fields still use the existing fixed-size TOAST slices.
            let declare_sql = format!(
                "DECLARE {cursor_name} NO SCROLL CURSOR FOR SELECT {} FROM \"{}\" ORDER BY {pk_order}",
                projections.join(", "), table.name,
            );
            let fetch_sql = format!("FETCH {page_rows} FROM {cursor_name}");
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
                    spool_writer.write_bytes(&[1], cancellation).await?;
                    row_count += 1;
                    slice_or_row_ops += 1;

                    let mut column_index = 1usize;
                    for col in table.columns {
                        let meta_val: Option<i64> = row.try_get(column_index).map_err(|err| {
                            internal_not_committed("pg_backup_meta_col", err.to_string())
                        })?;
                        let value_index = column_index + 1;
                        column_index += match col.kind {
                            LogicalColKind::Int => 1,
                            LogicalColKind::Text | LogicalColKind::Bytes => 2,
                        };

                        match (meta_val, col.kind) {
                            (None, _) => {
                                if !col.nullable {
                                    return Err(internal_not_committed(
                                        "pg_backup_unexpected_null",
                                        format!("unexpected NULL in {}.{}", table.name, col.name),
                                    ));
                                }
                                spool_writer.write_bytes(&[0u8], cancellation).await?;
                            }
                            (Some(int_val), LogicalColKind::Int) => {
                                spool_writer.write_bytes(&[1u8], cancellation).await?;
                                spool_writer.write_bytes(&int_val.to_be_bytes(), cancellation).await?;
                            }
                            (Some(byte_len_i64), LogicalColKind::Text | LogicalColKind::Bytes) => {
                                let total_len = u64::try_from(byte_len_i64).map_err(|_| {
                                    internal_not_committed(
                                        "pg_backup_neg_octet_len",
                                        "negative octet_length",
                                    )
                                })?;
                                spool_writer.write_bytes(&[1u8], cancellation).await?;
                                spool_writer.write_bytes(&total_len.to_be_bytes(), cancellation).await?;

                                let inline_limit = pg_spool_inline_limit(col.name) as u64;
                                if (1..=inline_limit).contains(&total_len) {
                                    let inline: &[u8] = if col.kind == LogicalColKind::Text {
                                        row.try_get::<&str, _>(value_index)
                                            .map(str::as_bytes)
                                            .map_err(|err| internal_not_committed("pg_backup_inline", err.to_string()))?
                                    } else {
                                        row.try_get::<&[u8], _>(value_index)
                                            .map_err(|err| internal_not_committed("pg_backup_inline", err.to_string()))?
                                    };
                                    if inline.len() as u64 != total_len {
                                        return Err(internal_not_committed("pg_backup_inline_len", "field length changed inside the snapshot"));
                                    }
                                    spool_writer.write_bytes(&(inline.len() as u32).to_be_bytes(), cancellation).await?;
                                    spool_writer.write_bytes(inline, cancellation).await?;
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
                                        spool_writer.write_bytes(&chunk_u32.to_be_bytes(), cancellation).await?;
                                        spool_writer.write_bytes(&slice, cancellation).await?;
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
            spool_writer.write_bytes(&[0u8], cancellation).await?;
            spool_writer.write_bytes(&row_count.to_be_bytes(), cancellation).await?;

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

        spool_writer.flush_trailer(cancellation).await
    }
    .await;

    let (total_bytes, whole_digest) = match stream_res {
        Ok(complete) => complete,
        Err(error) => {
            let ((), _) = tokio::join!(spool_writer.abort_and_wait(), pg.cancel_and_close());
            return Err(error);
        }
    };
    #[cfg(test)]
    {
        let pause_path = final_path.to_path_buf();
        let _ = pool::run_io("pg_spool_test_pause", move || {
            retention_tests::pause_at(&pause_path, retention_tests::Point::PostgresFlushed);
            Ok(())
        })
        .await;
    }
    // The trailer flush still holds the snapshot. Include it and the
    // rollback acknowledgement, but exclude subsequent file publication.
    if let Err(err) = pg.abort_cleanly().await {
        spool_writer.abort_and_wait().await;
        return Err(err);
    }
    let age = started.elapsed();
    if let Err(err) = budget.check(BackupProgress {
        elapsed: age,
        retention: BackupRetentionProgress::PostgresSnapshot { age },
        spool_bytes: total_bytes,
    }) {
        spool_writer.abort_and_wait().await;
        return Err(err.into());
    }
    if let Err(err) = spool_writer.sync_and_close().await {
        let tmp = pg.tmp_path.clone();
        let _ = pool::run_io("pg_spool_remove_tmp", move || {
            remove_tmp_artifacts_best_effort(&tmp);
            Ok(())
        })
        .await;
        return Err(err);
    }

    let tmp_path = pg.tmp_path.clone();
    let dst_path = final_path.to_path_buf();
    pool::run_io("pg_spool_publish", move || {
        if let Err(err) = fs::rename(&tmp_path, &dst_path) {
            remove_tmp_artifacts_best_effort(&tmp_path);
            return Err(internal_not_committed("pg_spool_rename", err.to_string()));
        }
        fsync_parent_dir(&dst_path)
    })
    .await?;

    let max_chunk = max_slice_seen.max(STREAM_IO_BUF_BYTES);

    Ok((
        total_bytes,
        whole_digest,
        BackupExporterMemoryStats {
            encoding: BackupArtifactEncoding::PostgresSpoolV1,
            max_chunk_buffer_bytes: max_chunk,
            max_working_buffer_bytes: pg_spool_working_bytes(witness_capacity),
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

pub(super) fn verified_spool_tables(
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
#[cfg(any(test, feature = "test-support"))]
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

pub(super) fn read_postgres_spool(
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

    fn map_spool_read_error(op: &'static str, err: std::io::Error) -> PortError {
        if err.kind() == std::io::ErrorKind::InvalidData {
            return DomainError::validation(ValidationReason::InvalidDigest).into();
        }
        internal_not_committed(op, err.to_string())
    }

    impl<R: Read> HashingReader<R> {
        fn read_exact_body(&mut self, buf: &mut [u8], body_limit: u64) -> Result<(), PortError> {
            if self.pos.saturating_add(buf.len() as u64) > body_limit {
                return Err(DomainError::validation(ValidationReason::InvalidState).into());
            }
            self.inner
                .read_exact(buf)
                .map_err(|err| map_spool_read_error("read_pg_spool_body", err))?;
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
        .map_err(|err| map_spool_read_error("read_pg_spool_trailer", err))?;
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

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn spool_trailer_splits_at_the_last_byte_of_a_chunk() {
        let (tx, mut rx) = tokio::sync::mpsc::channel(PG_SPOOL_WRITER_PIPELINE_SLOTS);
        let mut writer = HashingSpoolWriter {
            tx: Some(tx),
            done: None,
            buffer: Vec::with_capacity(STREAM_IO_BUF_BYTES),
            hasher: blake3::Hasher::new(),
            bytes_written: 0,
            started: Instant::now(),
            budget: crate::config::default_postgres_backup_budget(),
        };
        let cancellation = Cancellation::default();
        let mut expected = vec![0x5a; STREAM_IO_BUF_BYTES - 1];
        writer.write_bytes(&expected, &cancellation).await.unwrap();
        let body_digest = blake3::hash(&expected);
        expected.extend_from_slice(body_digest.as_bytes());
        let flush = async move { writer.flush_trailer(&cancellation).await };
        let (result, ()) = tokio::join!(flush, async {
            for bytes in expected.chunks(STREAM_IO_BUF_BYTES) {
                let Some(SpoolWriteCmd::Chunk(chunk)) = rx.recv().await else {
                    panic!("expected spool chunk");
                };
                assert!(chunk.capacity() <= STREAM_IO_BUF_BYTES);
                assert_eq!(chunk, bytes);
            }
            let Some(SpoolWriteCmd::Flush(reply)) = rx.recv().await else {
                panic!("expected flush after trailer");
            };
            reply.send(Ok(())).unwrap();
        });
        let (size, digest) = result.unwrap();
        assert_eq!(size, expected.len() as u64);
        assert_eq!(digest.as_bytes(), blake3::hash(&expected).as_bytes());
    }

    #[test]
    fn primary_tables_fetch_large_pages_within_rss_budget() {
        for name in [
            "revisions",
            "note_heads",
            "folder_heads",
            "chat_entries",
            "change_log",
            "blob_catalog",
            "blob_references",
            "blob_parts",
        ] {
            let table = CANONICAL_TABLES
                .iter()
                .copied()
                .find(|t| t.name == name)
                .unwrap_or_else(|| panic!("missing table {name}"));
            let rows = pg_spool_page_rows(table);
            assert!(
                (128..=256).contains(&rows),
                "expected 128..=256 FETCH rows for {name}, got {rows}"
            );
        }
        // Every table's worst-case SQL-inlined FETCH page + pipeline buffers must
        // stay within the 8 MiB exporter working-buffer ceiling.
        let working_bytes = pg_spool_working_bytes(0);
        assert_eq!(
            working_bytes,
            PG_SPOOL_PAGE_BUDGET_BYTES + PG_SLICE_MAX_BYTES + 8 * STREAM_IO_BUF_BYTES
        );
        assert!(working_bytes <= 8 * 1024 * 1024);
        for table in CANONICAL_TABLES {
            let mut max_row = 0usize;
            for col in table.columns {
                max_row += match col.kind {
                    LogicalColKind::Int => 8,
                    LogicalColKind::Text | LogicalColKind::Bytes => {
                        pg_spool_inline_limit(col.name) + 16
                    }
                };
            }
            let page_bytes = pg_spool_page_rows(*table) * max_row;
            assert!(
                page_bytes <= PG_SPOOL_PAGE_BUDGET_BYTES,
                "table {} worst-case FETCH page ({page_bytes} B) exceeds its budget",
                table.name
            );
        }
    }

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
            matches!(scan(size - 1), Err(PortError::Domain(DomainError::ValidationFailed { diagnostic }))
            if diagnostic.reason == ValidationReason::BudgetExceeded)
        );
    }

    #[test]
    fn full_pg_witness_round_trips_with_a_smaller_row_budget() {
        use notarium_core::ids::SpaceSeq;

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
        let working_bytes = pg_spool_working_bytes(wire.capacity());
        assert_eq!(working_bytes, wire.capacity() + 8 * STREAM_IO_BUF_BYTES);
        assert!(working_bytes <= 8 * 1024 * 1024);
        let spool = spool_with_witness(&wire, false);
        let len = spool.len() as u64;
        assert!(wire.len() > 4 * 1024 * 1024);
        let decoded = scan_postgres_spool_v1(&spool[..], len, len, 1024, |_, _| Ok(())).unwrap();
        assert_eq!(decoded.histories, witness.histories);
        witness.histories.push(witness.histories[0].clone());
        assert!(encode_pg_witness(&witness).is_err());
    }
}
