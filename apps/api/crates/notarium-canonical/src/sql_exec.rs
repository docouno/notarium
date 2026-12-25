use notarium_core::error::PortError;
use sqlx::{Connection, PgConnection, Postgres, Sqlite, SqliteConnection, Transaction};

use crate::codec::{internal_not_committed, unknown_commit_outcome};
use crate::dialect::postgres::StorePgConnection;

pub enum BackendConn<'a> {
    Sqlite(&'a mut SqliteConnection),
    Postgres(&'a mut PgConnection),
}

macro_rules! on_backend {
    ($tx:expr, |$conn:ident| $body:expr) => {
        match $tx {
            crate::sql_exec::BackendConn::Sqlite($conn) => $body,
            crate::sql_exec::BackendConn::Postgres($conn) => $body,
        }
    };
}

macro_rules! on_backend_sql {
    ($tx:expr, sqlite: $sq:expr, postgres: $pg:expr, |$conn:ident, $sql:ident| $body:expr) => {
        match $tx {
            crate::sql_exec::BackendConn::Sqlite($conn) => {
                let $sql = $sq;
                $body
            }
            crate::sql_exec::BackendConn::Postgres($conn) => {
                let $sql = $pg;
                $body
            }
        }
    };
}

pub(crate) use on_backend;
pub(crate) use on_backend_sql;

/// PostgreSQL may already have opened the transaction when its BEGIN future is dropped.
pub(crate) struct PgTransactionLease<C: std::borrow::BorrowMut<StorePgConnection>> {
    pooled: Option<C>,
}

impl<C: std::borrow::BorrowMut<StorePgConnection>> PgTransactionLease<C> {
    pub(crate) fn new(pooled: C) -> Self {
        Self {
            pooled: Some(pooled),
        }
    }

    pub(crate) fn conn(&mut self) -> &mut PgConnection {
        self.pooled
            .as_mut()
            .expect("active PostgreSQL lease")
            .borrow_mut()
    }

    pub(crate) fn complete(self) {
        drop(self.into_completed_connection());
    }

    pub(crate) fn into_completed_connection(mut self) -> C {
        self.pooled.take().expect("active PostgreSQL lease")
    }
}

impl<C: std::borrow::BorrowMut<StorePgConnection>> Drop for PgTransactionLease<C> {
    fn drop(&mut self) {
        if let Some(pooled) = self.pooled.as_mut() {
            pooled.borrow_mut().close_on_drop();
        }
    }
}

pub(crate) enum WriteTransaction<'c> {
    Sqlite(Transaction<'c, Sqlite>),
    Postgres(Transaction<'c, Postgres>),
}

impl<'c> WriteTransaction<'c> {
    pub(crate) async fn begin(conn: &'c mut BackendConn<'_>) -> Result<Self, PortError> {
        match conn {
            BackendConn::Sqlite(conn) => conn
                .begin_with("BEGIN IMMEDIATE")
                .await
                .map(Self::Sqlite)
                .map_err(|e| crate::codec::sql_not_committed("sqlite_begin_write", e)),
            // Privacy checks after taking a Space lock must see commits made
            // since the initial schema lock query, even on REPEATABLE READ sessions.
            BackendConn::Postgres(conn) => conn
                .begin_with(
                    "BEGIN ISOLATION LEVEL READ COMMITTED; \
                     SET LOCAL client_connection_check_interval='20ms'; \
                     SELECT pg_advisory_xact_lock_shared(hashtextextended(current_schema(), 7311229))",
                )
                .await
                .map(Self::Postgres)
                .map_err(|e| crate::codec::sql_not_committed("pg_begin_write", e)),
        }
    }

    pub(crate) fn conn(&mut self) -> BackendConn<'_> {
        match self {
            Self::Sqlite(tx) => BackendConn::Sqlite(tx),
            Self::Postgres(tx) => BackendConn::Postgres(tx),
        }
    }

    pub(crate) async fn commit(self) -> Result<(), PortError> {
        match self {
            Self::Sqlite(tx) => tx
                .commit()
                .await
                .map_err(|e| unknown_commit_outcome("sqlite_commit", e.to_string())),
            Self::Postgres(tx) => tx
                .commit()
                .await
                .map_err(|e| unknown_commit_outcome("pg_commit", e.to_string())),
        }
    }

    pub(crate) async fn rollback(self) -> bool {
        match self {
            Self::Sqlite(tx) => tx.rollback().await.is_ok(),
            Self::Postgres(tx) => tx.rollback().await.is_ok(),
        }
    }
}

impl BackendConn<'_> {
    pub fn is_postgres(&self) -> bool {
        matches!(self, Self::Postgres(_))
    }

    pub async fn begin_read(&mut self, timeout_ms: Option<u64>) -> Result<(), PortError> {
        match self {
            Self::Sqlite(conn) => {
                sqlx::query("BEGIN DEFERRED")
                    .execute(&mut **conn)
                    .await
                    .map_err(|err| crate::codec::sql_not_committed("sqlite_begin_read", err))?;
            }
            Self::Postgres(conn) => {
                let mut stmt =
                    String::from("BEGIN TRANSACTION ISOLATION LEVEL REPEATABLE READ READ ONLY");
                if let Some(ms) = timeout_ms {
                    let ms_clamped = ms.max(1);
                    stmt.push_str(&format!("; SET LOCAL statement_timeout = '{ms_clamped}ms'"));
                }
                sqlx::raw_sql(sqlx::AssertSqlSafe(stmt))
                    .execute(&mut **conn)
                    .await
                    .map_err(|err| crate::codec::sql_not_committed("pg_begin_read", err))?;
            }
        }
        Ok(())
    }

    pub async fn commit_read(&mut self) -> Result<(), PortError> {
        match self {
            Self::Sqlite(conn) => {
                sqlx::query("COMMIT")
                    .execute(&mut **conn)
                    .await
                    .map_err(|err| crate::codec::sql_not_committed("sqlite_commit_read", err))?;
            }
            Self::Postgres(conn) => {
                sqlx::raw_sql("COMMIT")
                    .execute(&mut **conn)
                    .await
                    .map_err(|err| crate::codec::sql_not_committed("pg_commit_read", err))?;
            }
        }
        Ok(())
    }

    pub async fn savepoint(&mut self) -> Result<(), PortError> {
        match self {
            Self::Sqlite(conn) => {
                sqlx::query("SAVEPOINT sp_item")
                    .execute(&mut **conn)
                    .await
                    .map_err(|err| internal_not_committed("sqlite_savepoint", err.to_string()))?;
            }
            Self::Postgres(conn) => {
                sqlx::query("SAVEPOINT sp_item")
                    .execute(&mut **conn)
                    .await
                    .map_err(|err| internal_not_committed("pg_savepoint", err.to_string()))?;
            }
        }
        Ok(())
    }

    pub async fn release_savepoint(&mut self) -> Result<(), PortError> {
        match self {
            Self::Sqlite(conn) => {
                sqlx::query("RELEASE SAVEPOINT sp_item")
                    .execute(&mut **conn)
                    .await
                    .map_err(|err| {
                        internal_not_committed("sqlite_release_savepoint", err.to_string())
                    })?;
            }
            Self::Postgres(conn) => {
                sqlx::query("RELEASE SAVEPOINT sp_item")
                    .execute(&mut **conn)
                    .await
                    .map_err(|err| {
                        internal_not_committed("pg_release_savepoint", err.to_string())
                    })?;
            }
        }
        Ok(())
    }

    pub async fn rollback_to_savepoint(&mut self) -> Result<(), PortError> {
        match self {
            Self::Sqlite(conn) => {
                sqlx::query("ROLLBACK TO SAVEPOINT sp_item")
                    .execute(&mut **conn)
                    .await
                    .map_err(|err| {
                        internal_not_committed("sqlite_rollback_savepoint", err.to_string())
                    })?;
                sqlx::query("RELEASE SAVEPOINT sp_item")
                    .execute(&mut **conn)
                    .await
                    .map_err(|err| {
                        internal_not_committed("sqlite_cleanup_savepoint", err.to_string())
                    })?;
            }
            Self::Postgres(conn) => {
                sqlx::query("ROLLBACK TO SAVEPOINT sp_item")
                    .execute(&mut **conn)
                    .await
                    .map_err(|err| {
                        internal_not_committed("pg_rollback_savepoint", err.to_string())
                    })?;
                sqlx::query("RELEASE SAVEPOINT sp_item")
                    .execute(&mut **conn)
                    .await
                    .map_err(|err| {
                        internal_not_committed("pg_cleanup_savepoint", err.to_string())
                    })?;
            }
        }
        Ok(())
    }
}

#[cfg(test)]
#[tokio::test]
async fn postgres_transactions_override_isolation_without_changing_session_defaults() {
    async fn check(conn: &mut BackendConn<'_>, isolation: &str, read_only: bool) {
        let BackendConn::Postgres(pg) = conn else {
            unreachable!()
        };
        let (level, ro): (String, bool) = sqlx::query_as(
            "SELECT current_setting('transaction_isolation'), \
                    current_setting('transaction_read_only')::boolean",
        )
        .fetch_one(&mut **pg)
        .await
        .unwrap();
        assert_eq!((level.as_str(), ro), (isolation, read_only));
    }

    let mut pg = crate::support::StorageTestFixtures::load_required()
        .open_raw_pg()
        .await;
    for default in ["read committed", "repeatable read"] {
        sqlx::query("SELECT set_config('default_transaction_isolation', $1, false)")
            .bind(default)
            .execute(&mut pg)
            .await
            .unwrap();
        let mut conn = BackendConn::Postgres(&mut pg);
        let mut write = WriteTransaction::begin(&mut conn).await.unwrap();
        check(&mut write.conn(), "read committed", false).await;
        write.commit().await.unwrap();

        conn.begin_read(None).await.unwrap();
        check(&mut conn, "repeatable read", true).await;
        conn.commit_read().await.unwrap();
        check(&mut conn, default, false).await;
    }
}
