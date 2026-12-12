use super::{BackupWitness, DecodedPostgresSpoolV1, PostgresSpoolValue, verified_spool_tables};
use crate::codec::{cancelled_not_committed, internal_not_committed};
use notarium_core::{
    DomainError,
    error::{PortError, ValidationReason},
    ports::Cancellation,
};
use sqlx::{Acquire, Postgres, QueryBuilder, Transaction};
use tokio::sync::{Semaphore, mpsc, oneshot};

static SOURCE_WORKERS: Semaphore = Semaphore::const_new(2);

/// Run a synchronous archive read outside the runtime that closes backup cuts.
/// A blocked source keeps one of the two shared slots until it actually returns,
/// even if its caller cancels or drops the future. Do not nest source reads.
pub async fn read_archive_source<T: Send + 'static>(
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
        let (reply, result) = oneshot::channel();
        let worker_cancel = cancellation.clone();
        std::thread::Builder::new()
            .name("notarium-archive-source".into())
            .spawn(move || {
                let _permit = permit;
                if reply.is_closed() {
                    return;
                }
                let outcome = if worker_cancel.is_cancelled() {
                    Err(cancelled())
                } else {
                    work()
                };
                let _ = reply.send(outcome);
            })
            .map_err(|err| internal_not_committed("spawn_archive_source", err.to_string()))?;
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
/// transaction. Decode one bounded row at a time and keep SQL identifiers tied
/// to the canonical schema registry.
pub async fn import_postgres_spool(
    input: impl std::io::Read + Send + 'static,
    bytes: u64,
    row_limit: u64,
    cancellation: Cancellation,
    target: &mut Transaction<'_, Postgres>,
) -> Result<BackupWitness, PortError> {
    use crate::schema::manifest::TableSpec;
    enum Event {
        Row(TableSpec, Vec<PostgresSpoolValue>),
        Slice(u64, Vec<u8>),
    }
    let (sender, mut rows) = mpsc::channel::<Event>(1);
    let parser_cancel = cancellation.clone();
    let parser = read_archive_source(&cancellation, move || {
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
        super::read_postgres_spool(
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
                        | "backup_artifacts"
                        | "backup_holds"
                        | "blob_gc_retries"
                        | "blob_retirements"
                        | "blob_retirement_targets"
                        | "pending_purges"
                ) {
                    return Ok(());
                }
                send(Event::Row(table, std::mem::take(row)))
            },
            |offset, slice| {
                check()?;
                send(Event::Slice(offset, std::mem::take(slice)))
            },
        )
        .map(|spool| spool.witness)
    });
    let insert_rows = async {
        let mut have_slice_table = false;
        let mut current: Option<TableSpec> = None;
        let mut columns = String::new();
        let mut statement = String::new();
        while let Some(event) = rows.recv().await {
            let (table, row) = match event {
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
                    continue;
                }
                Event::Row(table, row) => (table, row),
            };
            if current.is_none_or(|previous| previous.name != table.name) {
                if let Some(previous) = current {
                    finish_staged_table(target, previous.name, &columns).await?;
                }
                current = Some(table);
                columns = table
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
                statement = format!("INSERT INTO {dest} ({columns}) ");
            }
            let streamed = matches!(row.last(), Some(PostgresSpoolValue::StreamedSnapshot(_)));
            insert_row(target, &statement, row).await?;
            if streamed {
                sqlx::query("TRUNCATE pg_temp.notarium_restore_slices")
                    .execute(&mut **target)
                    .await
                    .map_err(import_error)?;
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

async fn insert_row(
    target: &mut Transaction<'_, Postgres>,
    statement: &str,
    row: Vec<PostgresSpoolValue>,
) -> Result<(), PortError> {
    let mut query = QueryBuilder::<Postgres>::new(statement.to_owned());
    query.push_values([row], |mut args, row| {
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
            for row in table.rows {
                if row.len() != spec.columns.len()
                    || row
                        .iter()
                        .any(|value| matches!(value, PostgresSpoolValue::StreamedSnapshot(_)))
                {
                    return Err(DomainError::validation(ValidationReason::InvalidState).into());
                }
                insert_row(&mut batch, &insert, row).await?;
            }
            finish_staged_table(&mut batch, spec.name, &columns).await?;
        }
        batch.commit().await.map_err(import_error)?;
        Ok(self.witness)
    }
}

fn import_error(error: sqlx::Error) -> PortError {
    internal_not_committed("pg_import_spool_rows", error.to_string())
}
