//! dedicated private pool owns cancellation and actual close ACK.
use super::{failure, session::Session, spool::SpoolWriter};
use crate::{
    error::{database, invalid},
    keyring::KeyringWitness,
    store::{
        BACKUP_LOCK, Transaction, postgres_control_tables_permanent, postgres_migrations_applied,
        target::{self, SecretKeyringRow, TARGET_SCHEMA_VERSION, TargetTable},
    },
};
use notarium_core::{
    error::{CommitEffect, PortError, ValidationReason},
    ports::BackupWitness,
};
use sqlx::{Executor, PgPool, Postgres, pool::PoolConnection, postgres::PgPoolOptions};
use std::{io::Write, time::Duration};
const LOCK_SQL: &str = "SELECT pg_advisory_lock($1)";
const UNLOCK_SQL: &str = "SELECT pg_advisory_unlock($1)";
const PIN_SQL: &str =
    "SELECT k.key_id,k.key_hash,k.generation,k.state,k.canary,k.created_at,k.retired_at,
        EXISTS (SELECT 1 FROM v1_control.control_operations WHERE state IN ('pending','canonical')) AS pending
    FROM v1_control.secret_keyring k
    WHERE k.retired_at IS NULL AND EXISTS (
        SELECT 1 FROM v1_control.v1_storage_epoch
        WHERE singleton=1 AND epoch_version=$1 AND state='ready' AND installation_id=$2)
    ORDER BY k.generation LIMIT 4097";
const CLEANUP_GRACE: Duration = Duration::from_secs(5);
pub(crate) struct PostgresCut {
    pool: PgPool,
    lock: Option<PoolConnection<Postgres>>,
    source: Option<PoolConnection<Postgres>>,
    tx: Option<Transaction>,
    locked: bool,
}
impl PostgresCut {
    pub(crate) async fn prepare(
        parent: &PgPool,
        session: &Session,
        expected: &BackupWitness,
    ) -> Result<Self, PortError> {
        // Never return a session-level advisory lock or backup-specific timeouts to
        // the ordinary request pool. Closing this private pool also waits for SQLx
        // owners created by cancellation of BEGIN to relinquish their connections.
        let pool = PgPoolOptions::new()
            .max_connections(2)
            .acquire_timeout(Duration::from_secs(5))
            .connect_lazy_with(parent.connect_options().as_ref().clone());
        let mut value = Self {
            pool,
            lock: None,
            source: None,
            tx: None,
            locked: false,
        };
        let result = value.prepare_connections(session, expected).await;
        if let Err(error) = result {
            value.close(session).await?;
            return Err(error);
        }
        Ok(value)
    }
    async fn prepare_connections(
        &mut self,
        session: &Session,
        expected: &BackupWitness,
    ) -> Result<(), PortError> {
        self.lock = Some(
            session
                .operation
                .run(
                    async { self.pool.acquire().await.map_err(database) },
                    CommitEffect::NotCommitted,
                )
                .await?,
        );
        self.source = Some(
            session
                .operation
                .run(
                    async { self.pool.acquire().await.map_err(database) },
                    CommitEffect::NotCommitted,
                )
                .await?,
        );
        for connection in [&mut self.lock, &mut self.source] {
            let connection = connection.as_mut().ok_or_else(failure)?;
            connection.close_on_drop();
            session.operation.run(async{
    sqlx::query("SET search_path TO v1_control,pg_catalog").execute(&mut **connection).await.map_err(database)?;
    // A server-side fallback also bounds an orphaned session after process loss.
    sqlx::query("SELECT set_config('statement_timeout',$1,false),set_config('idle_in_transaction_session_timeout',$1,false),set_config('idle_session_timeout',$1,false)")
      .bind(format!("{}ms",session.remaining().as_millis().saturating_add(1000).clamp(1,i32::MAX as u128)))
      .execute(&mut **connection).await.map_err(database)?;
    Ok(())
   },CommitEffect::NotCommitted).await?;
        }
        session
            .operation
            .run(
                async {
                    let lock = self.lock.as_mut().ok_or_else(failure)?;
                    lock.prepare(sqlx::SqlStr::from_static(LOCK_SQL))
                        .await
                        .map_err(database)?;
                    lock.prepare(sqlx::SqlStr::from_static(UNLOCK_SQL))
                        .await
                        .map_err(database)?;
                    let mut source = self.source.take().ok_or_else(failure)?;
                    // Parse/Describe alone does not produce a reusable executor
                    // plan. Execute the same statement before the snapshot begins.
                    sqlx::raw_sql("SET plan_cache_mode TO force_generic_plan")
                        .execute(&mut *source)
                        .await
                        .map_err(database)?;
                    sqlx::query(PIN_SQL)
                        .bind(i64::from(TARGET_SCHEMA_VERSION))
                        .bind(expected.installation.as_str())
                        .execute(&mut *source)
                        .await
                        .map_err(database)?;
                    // PostgreSQL takes the RR snapshot on its first data query. Until pin()
                    // executes PIN_SQL, this idle transaction has no snapshot or backend_xmin.
                    self.tx = Some(Transaction::Postgres(
                        crate::store::PgTransaction::begin_conn(
                            source,
                            "BEGIN ISOLATION LEVEL REPEATABLE READ READ ONLY",
                        )
                        .await
                        .map_err(database)?,
                    ));
                    Ok(())
                },
                CommitEffect::NotCommitted,
            )
            .await
    }
    pub(crate) async fn pause(&mut self, session: &Session) -> Result<(), PortError> {
        session.check()?;
        let connection = self.lock.as_mut().ok_or_else(failure)?;
        // Mark locked before sending LOCK_SQL so cleanup knows the lock may
        // have reached the server. If LOCK_SQL is interrupted or errors, drop
        // the dirty socket immediately instead of waiting CLEANUP_GRACE on
        // UNLOCK_SQL against a busy connection.
        self.locked = true;
        let acquired = session
            .operation
            .run(
                async {
                    sqlx::query(LOCK_SQL)
                        .bind(BACKUP_LOCK)
                        .execute(&mut **connection)
                        .await
                        .map_err(database)?;
                    Ok(())
                },
                CommitEffect::NotCommitted,
            )
            .await;
        if let Err(error) = acquired {
            drop(self.lock.take());
            self.locked = false;
            return Err(error);
        }
        session.check()
    }
    pub(crate) async fn pin(
        &mut self,
        expected: &BackupWitness,
        keys: &[KeyringWitness],
        session: &Session,
    ) -> Result<BackupWitness, PortError> {
        if !self.locked || keys.is_empty() {
            return Err(failure());
        }
        let Transaction::Postgres(tx) = self.tx.as_mut().ok_or_else(failure)? else {
            return Err(failure());
        };
        // Start age conservatively before the real pin request, not when its reply
        // reaches the caller. No SELECT 1 or lock acquisition substitutes for this read.
        session.mark_pinned()?;
        // inspect() requires one active key. A missing or mismatched epoch therefore
        // yields no rows and cannot be mistaken for a matching keyring.
        #[derive(sqlx::FromRow)]
        struct PinRow {
            #[sqlx(flatten)]
            key: SecretKeyringRow,
            pending: bool,
        }
        let rows: Vec<PinRow> = session
            .operation
            .run(
                async {
                    sqlx::query_as(PIN_SQL)
                        .bind(i64::from(TARGET_SCHEMA_VERSION))
                        .bind(expected.installation.as_str())
                        .fetch_all(&mut **tx)
                        .await
                        .map_err(database)
                },
                CommitEffect::NotCommitted,
            )
            .await?;
        if rows.len() != keys.len()
            || !rows
                .iter()
                .zip(keys)
                .all(|(row, key)| key.matches(&row.key))
        {
            return Err(failure());
        }
        if rows.first().is_some_and(|row| row.pending) {
            return Err(super::pending_space_operation());
        }
        Ok(expected.clone())
    }
    pub(crate) async fn unlock(&mut self) -> Result<(), PortError> {
        let Some(connection) = self.lock.as_mut() else {
            return Err(failure());
        };
        let unlocked = tokio::time::timeout(
            CLEANUP_GRACE,
            sqlx::query_scalar::<_, bool>(UNLOCK_SQL)
                .bind(BACKUP_LOCK)
                .fetch_one(&mut **connection),
        )
        .await;
        if !matches!(unlocked, Ok(Ok(true))) {
            // Drop the stalled or failed lock socket immediately so PostgreSQL
            // tears down the backend and releases the session lock, and cleanup()
            // does not spend a second CLEANUP_GRACE retrying UNLOCK_SQL on it.
            drop(self.lock.take());
            self.locked = false;
            return Err(failure());
        }
        self.locked = false;
        // Keep the unlocked private socket with the snapshot until close().
        Ok(())
    }
    pub(crate) async fn spool<W: Write>(
        &mut self,
        writer: W,
        witness: BackupWitness,
        session: &Session,
    ) -> Result<W, PortError> {
        if self.locked {
            return Err(failure());
        }
        let tx = self.tx.as_mut().ok_or_else(failure)?;
        let Transaction::Postgres(source) = tx else {
            return Err(failure());
        };
        // Subsequent export pages use the connection's configured plan policy.
        session
            .operation
            .run(
                async {
                    sqlx::raw_sql("RESET plan_cache_mode")
                        .execute(&mut **source)
                        .await
                        .map_err(database)?;
                    if !postgres_control_tables_permanent(source).await?
                        || !postgres_migrations_applied(source).await?
                    {
                        return Err(invalid(ValidationReason::InvalidState));
                    }
                    Ok(())
                },
                CommitEffect::NotCommitted,
            )
            .await?;
        let mut stream = SpoolWriter::new(writer, witness)?;
        session.set_spool_bytes(stream.written_bytes());
        session.check()?;
        for &table in TargetTable::ALL {
            stream.begin_table(table)?;
            session.set_spool_bytes(stream.written_bytes());
            let mut after = None;
            loop {
                session.check()?;
                let page = session
                    .operation
                    .run(
                        target::read_page(tx, table, after, 200),
                        CommitEffect::NotCommitted,
                    )
                    .await?;
                for record in page.records {
                    stream.row(record)?;
                    session.set_spool_bytes(stream.written_bytes());
                    session.check()?;
                }
                after = page.continuation;
                if after.is_none() {
                    break;
                }
            }
            stream.end_table()?;
            session.set_spool_bytes(stream.written_bytes());
        }
        let (writer, total_bytes) = stream.finish()?;
        session.set_spool_bytes(total_bytes);
        session.check()?;
        Ok(writer)
    }
    pub(crate) async fn release_barrier(&mut self) -> Result<(), PortError> {
        let outcome = tokio::time::timeout(CLEANUP_GRACE, self.release_lock_connection())
            .await
            .unwrap_or_else(|_| Err(failure()));
        drop(self.lock.take());
        outcome
    }
    async fn release_lock_connection(&mut self) -> Result<(), PortError> {
        let Some(mut lock) = self.lock.take() else {
            return Ok(());
        };
        let mut outcome = Ok(());
        if self.locked {
            let unlock = sqlx::query(UNLOCK_SQL)
                .bind(BACKUP_LOCK)
                .execute(&mut *lock)
                .await
                .map_err(database);
            match unlock {
                Ok(_) => self.locked = false,
                Err(err) => outcome = Err(err),
            }
        }
        let closed = lock.close().await.map_err(database);
        if outcome.is_ok() && closed.is_err() {
            outcome = closed;
        }
        outcome
    }
    pub(crate) async fn close(mut self, session: &Session) -> Result<(), PortError> {
        let outcome = tokio::time::timeout(CLEANUP_GRACE, self.release(session))
            .await
            .unwrap_or_else(|_| Err(failure()));
        // Timeout drops owned query/rollback futures. Any remaining handles are
        // close-on-drop and stay accounted in the private pool until SQLx closes
        // their sockets (its pinned close-on-drop grace is also five seconds).
        drop(self.lock.take());
        drop(self.tx.take());
        drop(self.source.take());
        self.pool.close().await;
        outcome
    }
    async fn release(&mut self, session: &Session) -> Result<(), PortError> {
        let mut outcome = self.release_lock_connection().await;
        if let Some(tx) = self.tx.take() {
            let rollback = match tx {
                Transaction::Postgres(tx) => tx.rollback().await.map_err(database),
                Transaction::Sqlite(_) => Err(failure()),
            };
            #[cfg(test)]
            let rollback = session.rollback_reply(rollback);
            session.unpin();
            if outcome.is_ok() && rollback.is_err() {
                outcome = rollback;
            }
        }
        if let Some(source) = self.source.take() {
            let closed = source.close().await.map_err(database);
            if outcome.is_ok() && closed.is_err() {
                outcome = closed;
            }
        }
        outcome
    }
}
