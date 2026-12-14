use super::{
    BackupWitness, DecodedPostgresSpoolV1, PostgresSpoolValue, pool, verified_spool_tables,
};
use crate::codec::{cancelled_not_committed, internal_not_committed};
use notarium_core::{
    DomainError,
    error::{PortError, ValidationReason},
    ports::Cancellation,
};
use sqlx::{Acquire, Postgres, QueryBuilder, Transaction};
use tokio::sync::{Semaphore, mpsc};

const RESTORE_BATCH_MAX_ROWS: usize = 128;
const RESTORE_BATCH_MAX_BINDS: usize = 8_000;
const RESTORE_BATCH_MAX_BYTES: usize = 512 * 1024;
// Bound in-flight restore payloads to at most two pre-assembled batches (or
// single oversized rows/slices) so a fast parser cannot pile up gigabytes of
// multi-MiB rows ahead of PostgreSQL inserts.
const RESTORE_CHANNEL_CAPACITY: usize = 2;

static SOURCE_WORKERS: Semaphore = Semaphore::const_new(2);

async fn run_spool_parser<T: Send + 'static>(
    cancellation: &Cancellation,
    work: impl FnOnce() -> Result<T, PortError> + Send + 'static,
) -> Result<T, PortError> {
    let cancelled =
        || cancelled_not_committed("read_archive_source", "archive source read cancelled");
    let read = async {
        let permit = SOURCE_WORKERS
            .acquire()
            .await
            .expect("source worker limit is never closed");
        let worker_cancel = cancellation.clone();
        let result = pool::spawn_stream_io("read_archive_source", move || {
            let _permit = permit;
            if worker_cancel.is_cancelled() {
                Err(cancelled())
            } else {
                work()
            }
        })?;
        result
            .await
            .map_err(|err| internal_not_committed("read_archive_source", err.to_string()))?
    };
    tokio::select! {
        biased;
        () = cancellation.cancelled() => Err(cancelled()),
        result = read => result,
    }
}

/// Materialize a validated archive inside the coordinator's unpublished target
/// transaction. Decode bounded rows on a dedicated worker and batch multi-row
/// PostgreSQL inserts while keeping SQL identifiers tied to the schema manifest.
pub async fn import_postgres_spool(
    input: impl std::io::Read + Send + 'static,
    bytes: u64,
    row_limit: u64,
    cancellation: Cancellation,
    target: &mut Transaction<'_, Postgres>,
) -> Result<BackupWitness, PortError> {
    use crate::schema::manifest::TableSpec;
    use std::cell::RefCell;

    enum Event {
        Batch(TableSpec, Vec<Vec<PostgresSpoolValue>>),
        StreamedRow(TableSpec, Vec<PostgresSpoolValue>),
        Slice(u64, Vec<u8>),
    }
    let (sender, mut events) = mpsc::channel::<Event>(RESTORE_CHANNEL_CAPACITY);
    let parser_cancel = cancellation.clone();
    let parser = run_spool_parser(&cancellation, move || {
        let check = || {
            if parser_cancel.is_cancelled() || sender.is_closed() {
                return Err(cancelled_not_committed(
                    "pg_spool_import",
                    "restore cancelled",
                ));
            }
            Ok(())
        };
        let send = |event| {
            sender
                .blocking_send(event)
                .map_err(|_| cancelled_not_committed("pg_spool_import", "restore receiver closed"))
        };
        let pending = RefCell::new((None::<TableSpec>, RowBatch::default()));
        let flush_pending = || -> Result<(), PortError> {
            let queued = {
                let mut state = pending.borrow_mut();
                if state.1.rows.is_empty() {
                    None
                } else {
                    state.0.map(|table| (table, state.1.take()))
                }
            };
            if let Some((table, batch)) = queued {
                send(Event::Batch(table, batch))?;
            }
            Ok(())
        };
        let witness = super::read_postgres_spool(
            input,
            bytes,
            bytes,
            row_limit,
            false,
            |table, row| {
                check()?;
                if matches!(
                    table.name,
                    "archive_artifacts"
                        | "archive_export_cuts"
                        | "archive_export_shadows"
                        | "archive_uploads"
                        | "archive_import_sources"
                        | "backup_holds"
                        | "blob_gc_retries"
                        | "blob_retirements"
                        | "blob_retirement_targets"
                        | "pending_purges"
                ) {
                    return Ok(());
                }
                let table_changed = pending
                    .borrow()
                    .0
                    .is_some_and(|previous| previous.name != table.name);
                if table_changed {
                    flush_pending()?;
                }
                let streamed = matches!(row.last(), Some(PostgresSpoolValue::StreamedSnapshot(_)));
                if streamed {
                    flush_pending()?;
                    return send(Event::StreamedRow(table, std::mem::take(row)));
                }
                let ready = {
                    let mut state = pending.borrow_mut();
                    state.0 = Some(table);
                    state.1.push(std::mem::take(row))
                };
                for batch in ready.into_iter().flatten() {
                    send(Event::Batch(table, batch))?;
                }
                Ok(())
            },
            |offset, slice| {
                check()?;
                // Flush any queued rows before staging checkpoint slices so
                // slice order stays tightly paired with its owning row.
                flush_pending()?;
                send(Event::Slice(offset, std::mem::take(slice)))
            },
        )
        .map(|spool| spool.witness)?;
        flush_pending()?;
        Ok(witness)
    });
    let insert_rows = async {
        let mut have_slice_table = false;
        let mut current: Option<TableSpec> = None;
        let mut columns = String::new();
        let mut statement = String::new();
        while let Some(event) = events.recv().await {
            match event {
                Event::Slice(offset, bytes) => {
                    // Stage one checkpoint at a time in the unpublished target.
                    // Assemble once in PostgreSQL, avoiding quadratic bytea appends.
                    if !have_slice_table {
                        sqlx::query(
                            "CREATE TEMP TABLE notarium_restore_slices (
                                part_offset BIGINT PRIMARY KEY, body BYTEA NOT NULL
                            ) ON COMMIT DROP",
                        )
                        .execute(&mut **target)
                        .await
                        .map_err(import_error)?;
                        have_slice_table = true;
                    }
                    sqlx::query("INSERT INTO pg_temp.notarium_restore_slices VALUES ($1, $2)")
                        .bind(offset as i64)
                        .bind(bytes)
                        .execute(&mut **target)
                        .await
                        .map_err(import_error)?;
                }
                Event::Batch(table, batch) => {
                    switch_restore_table(target, &mut current, &mut columns, &mut statement, table)
                        .await?;
                    insert_row_batch(target, &statement, batch).await?;
                }
                Event::StreamedRow(table, row) => {
                    switch_restore_table(target, &mut current, &mut columns, &mut statement, table)
                        .await?;
                    insert_row_batch(target, &statement, std::iter::once(row)).await?;
                    sqlx::query("TRUNCATE pg_temp.notarium_restore_slices")
                        .execute(&mut **target)
                        .await
                        .map_err(import_error)?;
                }
            }
        }
        if let Some(table) = current {
            finish_staged_table(target, table.name, &columns).await?;
        }
        Ok::<_, PortError>(())
    };
    tokio::select! {
        biased;
        () = cancellation.cancelled() => Err(cancelled_not_committed(
            "pg_spool_import",
            "restore cancelled",
        )),
        result = async { tokio::try_join!(parser, insert_rows) } =>
            result.map(|(witness, ())| witness),
    }
}

#[derive(Default)]
struct RowBatch {
    rows: Vec<Vec<PostgresSpoolValue>>,
    binds: usize,
    bytes: usize,
}

impl RowBatch {
    fn measure(row: &[PostgresSpoolValue]) -> (usize, usize) {
        let mut binds = 0usize;
        let mut bytes = 0usize;
        for value in row {
            match value {
                PostgresSpoolValue::Null | PostgresSpoolValue::StreamedSnapshot(_) => {}
                PostgresSpoolValue::Int(_) => {
                    binds += 1;
                    bytes += 8;
                }
                PostgresSpoolValue::Text(v) => {
                    binds += 1;
                    bytes += v.len();
                }
                PostgresSpoolValue::Bytes(v) => {
                    binds += 1;
                    bytes += v.len();
                }
            }
        }
        (binds, bytes)
    }

    fn push(&mut self, row: Vec<PostgresSpoolValue>) -> [Option<Vec<Vec<PostgresSpoolValue>>>; 2] {
        let (row_binds, row_bytes) = Self::measure(&row);
        let before = (!self.rows.is_empty()
            && (self.rows.len() >= RESTORE_BATCH_MAX_ROWS
                || self.binds + row_binds > RESTORE_BATCH_MAX_BINDS
                || self.bytes + row_bytes > RESTORE_BATCH_MAX_BYTES))
            .then(|| self.take());
        self.binds += row_binds;
        self.bytes += row_bytes;
        self.rows.push(row);
        let after = (self.rows.len() >= RESTORE_BATCH_MAX_ROWS
            || self.binds >= RESTORE_BATCH_MAX_BINDS
            || self.bytes >= RESTORE_BATCH_MAX_BYTES)
            .then(|| self.take());
        [before, after]
    }

    fn take(&mut self) -> Vec<Vec<PostgresSpoolValue>> {
        self.binds = 0;
        self.bytes = 0;
        std::mem::take(&mut self.rows)
    }

    async fn push_and_flush_if_full(
        &mut self,
        target: &mut Transaction<'_, Postgres>,
        statement: &str,
        row: Vec<PostgresSpoolValue>,
    ) -> Result<(), PortError> {
        for batch in self.push(row).into_iter().flatten() {
            insert_row_batch(target, statement, batch).await?;
        }
        Ok(())
    }

    async fn flush(
        &mut self,
        target: &mut Transaction<'_, Postgres>,
        statement: &str,
    ) -> Result<(), PortError> {
        if self.rows.is_empty() {
            return Ok(());
        }
        let rows = self.take();
        insert_row_batch(target, statement, rows).await
    }
}

async fn switch_restore_table(
    target: &mut Transaction<'_, Postgres>,
    current: &mut Option<crate::schema::manifest::TableSpec>,
    columns: &mut String,
    statement: &mut String,
    table: crate::schema::manifest::TableSpec,
) -> Result<(), PortError> {
    if current.is_some_and(|previous| previous.name == table.name) {
        return Ok(());
    }
    if let Some(previous) = *current {
        finish_staged_table(target, previous.name, columns).await?;
    }
    *current = Some(table);
    *columns = table
        .columns
        .iter()
        .map(|col| col.name)
        .collect::<Vec<_>>()
        .join(", ");
    let dest = if self_referencing(table.name) {
        let create = format!(
            "CREATE TEMP TABLE notarium_restore_rows ON COMMIT DROP AS SELECT {columns}
             FROM {} WITH NO DATA",
            table.name,
        );
        sqlx::raw_sql(sqlx::AssertSqlSafe(create))
            .execute(&mut **target)
            .await
            .map_err(import_error)?;
        "pg_temp.notarium_restore_rows"
    } else {
        table.name
    };
    *statement = format!("INSERT INTO {dest} ({columns}) ");
    Ok(())
}

fn self_referencing(table: &str) -> bool {
    matches!(table, "folder_heads" | "chat_entries")
}

async fn finish_staged_table(
    tx: &mut Transaction<'_, Postgres>,
    table: &str,
    columns: &str,
) -> Result<(), PortError> {
    if self_referencing(table) {
        let apply = format!(
            "INSERT INTO {table} ({columns}) SELECT {columns} FROM pg_temp.notarium_restore_rows;
             DROP TABLE pg_temp.notarium_restore_rows"
        );
        sqlx::raw_sql(sqlx::AssertSqlSafe(apply))
            .execute(&mut **tx)
            .await
            .map_err(import_error)?;
    }
    Ok(())
}

async fn insert_row_batch(
    target: &mut Transaction<'_, Postgres>,
    statement: &str,
    rows: impl IntoIterator<Item = Vec<PostgresSpoolValue>>,
) -> Result<(), PortError> {
    let mut query = QueryBuilder::<Postgres>::new(statement.to_owned());
    query.push_values(rows, |mut args, row| {
        for value in row {
            match value {
                PostgresSpoolValue::StreamedSnapshot(_) => {
                    args.push("(SELECT string_agg(body, ''::bytea ORDER BY part_offset) FROM pg_temp.notarium_restore_slices)");
                }
                PostgresSpoolValue::Null => {
                    args.push("NULL");
                }
                PostgresSpoolValue::Int(v) => {
                    args.push_bind(v);
                }
                PostgresSpoolValue::Text(v) => {
                    args.push_bind(v);
                }
                PostgresSpoolValue::Bytes(v) => {
                    args.push_bind(v);
                }
            }
        }
    });
    query
        .build()
        .persistent(false)
        .execute(&mut **target)
        .await
        .map_err(import_error)?;
    Ok(())
}

impl DecodedPostgresSpoolV1 {
    /// Import a verified spool into the transaction's empty, version-matched schema.
    /// A failed constraint rolls the import back to its savepoint.
    pub async fn import_rows(
        self,
        target: &mut Transaction<'_, Postgres>,
    ) -> Result<BackupWitness, PortError> {
        let specs = verified_spool_tables(self.schema_version, self.manifest_checksum)?;
        if self.witness.schema_version != self.schema_version
            || specs.clone().count() != self.tables.len()
        {
            return Err(DomainError::validation(ValidationReason::InvalidState).into());
        }
        let mut batch = target.begin().await.map_err(import_error)?;
        for (spec, table) in specs.zip(self.tables) {
            if table.name != spec.name
                || !spec
                    .columns
                    .iter()
                    .map(|c| c.name)
                    .eq(table.columns.iter().map(String::as_str))
            {
                return Err(DomainError::validation(ValidationReason::InvalidState).into());
            }
            let columns = table.columns.join(", ");
            let staged = self_referencing(spec.name);
            let dest = if staged {
                // Immediate self-FKs check the whole final INSERT statement. Stage
                // the rows so ordering and PostgreSQL's bind limit do not matter.
                let create = format!(
                    "CREATE TEMP TABLE notarium_restore_rows ON COMMIT DROP AS SELECT {columns} FROM {} WITH NO DATA",
                    spec.name
                );
                sqlx::raw_sql(sqlx::AssertSqlSafe(create))
                    .execute(&mut *batch)
                    .await
                    .map_err(import_error)?;
                "pg_temp.notarium_restore_rows"
            } else {
                spec.name
            };
            let insert = format!("INSERT INTO {dest} ({columns}) ");
            let mut pending = RowBatch::default();
            for row in table.rows {
                if row.len() != spec.columns.len()
                    || row
                        .iter()
                        .any(|value| matches!(value, PostgresSpoolValue::StreamedSnapshot(_)))
                {
                    return Err(DomainError::validation(ValidationReason::InvalidState).into());
                }
                pending
                    .push_and_flush_if_full(&mut batch, &insert, row)
                    .await?;
            }
            pending.flush(&mut batch, &insert).await?;
            finish_staged_table(&mut batch, spec.name, &columns).await?;
        }
        batch.commit().await.map_err(import_error)?;
        Ok(self.witness)
    }
}

fn import_error(error: sqlx::Error) -> PortError {
    internal_not_committed("pg_import_spool_rows", error.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn row_batch_groups_small_rows_and_isolates_oversized_rows() {
        let mut batch = RowBatch::default();
        let mut emitted = Vec::new();

        // Two small rows accumulate in one batch, then an oversized row flushes
        // the prior batch and emits itself as an isolated single-row batch.
        for i in 0..2 {
            emitted.extend(
                batch
                    .push(vec![PostgresSpoolValue::Int(i)])
                    .into_iter()
                    .flatten(),
            );
        }
        assert!(emitted.is_empty());

        let big = vec![PostgresSpoolValue::Bytes(vec![
            7u8;
            RESTORE_BATCH_MAX_BYTES + 1
        ])];
        emitted.extend(batch.push(big).into_iter().flatten());
        assert_eq!(emitted.len(), 2);
        assert_eq!(emitted[0].len(), 2);
        assert_eq!(emitted[1].len(), 1);
        assert!(batch.rows.is_empty());

        // Exact row cap flushes immediately without waiting for the next row.
        for i in 0..RESTORE_BATCH_MAX_ROWS as i64 {
            emitted.extend(
                batch
                    .push(vec![PostgresSpoolValue::Int(i)])
                    .into_iter()
                    .flatten(),
            );
        }
        assert_eq!(emitted.len(), 3);
        assert_eq!(emitted[2].len(), RESTORE_BATCH_MAX_ROWS);
        assert!(batch.rows.is_empty());
    }
}
