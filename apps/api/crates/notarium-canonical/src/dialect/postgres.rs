use std::{
    sync::{Arc, Mutex},
    time::Duration,
};

use notarium_core::{
    DomainError,
    epoch::{CLOUD_CANONICAL_SCHEMA, CLOUD_RESTORE_LOCK, DatabaseWitness, SUPPORTED_V1_EPOCH},
    error::PortError,
    ids::InstallationId,
    ports::Cancellation,
};
use sqlx::{
    Connection, PgConnection, PgPool,
    postgres::{PgConnectOptions, PgPoolOptions, PgSslMode},
};

use crate::{
    codec::{cancelled_not_committed, deadline_not_committed, internal_not_committed},
    config::{PgConnectConfig, PgTransport, validate_pg_schema_name},
    schema::bootstrap_postgres_schema,
};

pub fn build_pg_connect_options(cfg: &PgConnectConfig) -> PgConnectOptions {
    let base = match &cfg.transport {
        PgTransport::UnixSocket { socket_dir, port } => PgConnectOptions::new_without_pgpass()
            .socket(socket_dir)
            .port(*port)
            .ssl_mode(PgSslMode::Disable),
        PgTransport::Tcp {
            host,
            port,
            root_cert,
        } => {
            let options = PgConnectOptions::new_without_pgpass()
                .host(host)
                .port(*port)
                .ssl_mode(PgSslMode::VerifyFull);
            match root_cert {
                Some(cert) => options.ssl_root_cert(cert),
                None => options,
            }
        }
    };
    base.username(&cfg.username)
        .password(&cfg.password)
        .database(&cfg.database)
}

/// SQLx binds a new socket to the runtime polling pool checkout. A store may be
/// called from short-lived runtimes and keep the connection for later requests.
pub(crate) struct StorePgPool {
    pool: PgPool,
    writer: Mutex<WriterSlot>,
    executor: tokio::runtime::Handle,
}

#[derive(Default)]
struct WriterSlot {
    connection: Option<StorePgConnection>,
    waiters: usize,
}

pub(crate) struct WriterSlotWait<'a>(&'a Mutex<WriterSlot>);

impl Drop for WriterSlotWait<'_> {
    fn drop(&mut self) {
        self.0.lock().expect("PG writer slot").waiters -= 1;
    }
}

impl StorePgPool {
    pub(crate) fn take_idle_writer(&self) -> Option<StorePgConnection> {
        self.writer
            .lock()
            .expect("PG writer slot")
            .connection
            .take()
    }

    pub(crate) fn park_writer(&self, connection: StorePgConnection) {
        if self.pool.options().get_max_connections() > 2 {
            let mut slot = self.writer.lock().expect("PG writer slot");
            if slot.waiters == 0 && slot.connection.is_none() {
                slot.connection = Some(connection);
            }
        }
    }

    // Once a checkout queues, give the connection back to SQLx and prevent a
    // hot writer from repeatedly taking it ahead of the FIFO checkout queue.
    pub(crate) fn yield_writer(&self) -> WriterSlotWait<'_> {
        let connection = {
            let mut slot = self.writer.lock().expect("PG writer slot");
            slot.waiters += 1;
            slot.connection.take()
        };
        drop(connection);
        WriterSlotWait(&self.writer)
    }

    pub(crate) fn acquire_timeout(&self) -> std::time::Duration {
        self.pool.options().get_acquire_timeout()
    }

    pub(crate) async fn acquire(&self) -> Result<StorePgConnection, sqlx::Error> {
        let mut checkout = std::pin::pin!(self.acquire_from_pool());
        if let std::task::Poll::Ready(result) = futures_util::poll!(checkout.as_mut()) {
            return result;
        }
        let _waiting = self.yield_writer();
        checkout.await
    }

    async fn acquire_from_pool(&self) -> Result<StorePgConnection, sqlx::Error> {
        if tokio::runtime::Handle::current().id() == self.executor.id() {
            return Ok(StorePgConnection {
                connection: Some(self.pool.acquire().await?),
                executor: self.executor.clone(),
            });
        }
        // Keep the cross-runtime task out of the ordinary checkout future. The
        // latter is embedded in shared SQLite/PostgreSQL operations.
        let pool = self.pool.clone();
        let executor = self.executor.clone();
        Box::pin(on_store_executor(&self.executor, async move {
            Ok(StorePgConnection {
                connection: Some(pool.acquire().await?),
                executor,
            })
        }))
        .await
    }

    pub(crate) async fn close(&self) {
        self.pool.close().await;
    }
}

pub(crate) async fn on_store_executor<T: Send + 'static>(
    executor: &tokio::runtime::Handle,
    operation: impl Future<Output = Result<T, sqlx::Error>> + Send + 'static,
) -> Result<T, sqlx::Error> {
    if tokio::runtime::Handle::current().id() == executor.id() {
        return operation.await;
    }

    // Dropping the caller aborts any checkout still queued on the store.
    let mut task = tokio::task::JoinSet::new();
    task.spawn_on(operation, executor);
    task.join_next()
        .await
        .expect("one PostgreSQL checkout task")
        .map_err(|e| sqlx::Error::Io(std::io::Error::other(e)))?
}

pub(crate) struct StorePgConnection {
    connection: Option<sqlx::pool::PoolConnection<sqlx::Postgres>>,
    executor: tokio::runtime::Handle,
}

impl StorePgConnection {
    pub(crate) fn close_on_drop(&mut self) {
        self.connection
            .as_mut()
            .expect("checked out connection")
            .close_on_drop();
    }
}

impl std::ops::Deref for StorePgConnection {
    type Target = PgConnection;

    fn deref(&self) -> &Self::Target {
        self.connection.as_ref().expect("checked out connection")
    }
}

impl std::ops::DerefMut for StorePgConnection {
    fn deref_mut(&mut self) -> &mut Self::Target {
        self.connection.as_mut().expect("checked out connection")
    }
}

impl Drop for StorePgConnection {
    fn drop(&mut self) {
        // PoolConnection::drop schedules return or close on the current executor.
        let _owner = self.executor.enter();
        drop(self.connection.take());
    }
}

fn check_restore_remaining(
    budget: (&Cancellation, tokio::time::Instant),
    op: &'static str,
) -> Result<Duration, PortError> {
    let (cancel, ends) = budget;
    if cancel.is_cancelled() {
        return Err(cancelled_not_committed(op, "restore bootstrap cancelled"));
    }
    let remaining = ends.saturating_duration_since(tokio::time::Instant::now());
    if remaining.is_zero() {
        return Err(deadline_not_committed(
            op,
            "restore bootstrap deadline exceeded",
        ));
    }
    Ok(remaining)
}

async fn bounded_pg_restore_step<T, F: std::future::Future<Output = Result<T, PortError>>>(
    restore_budget: Option<(&Cancellation, tokio::time::Instant)>,
    op: &'static str,
    fut: F,
) -> Result<T, PortError> {
    let Some((cancel, ends)) = restore_budget else {
        return fut.await;
    };
    check_restore_remaining((cancel, ends), op)?;
    tokio::select! {
        biased;
        () = cancel.cancelled() => Err(cancelled_not_committed(op, "restore bootstrap cancelled")),
        () = tokio::time::sleep_until(ends) => Err(deadline_not_committed(op, "restore bootstrap deadline exceeded")),
        res = fut => res,
    }
}

pub(crate) async fn open_and_bootstrap_postgres(
    connect: &PgConnectConfig,
    schema: &str,
    installation_id: &InstallationId,
    object_namespace: Option<notarium_core::ids::ContentDigest>,
    pool_size: u32,
    restore_budget: Option<(&Cancellation, tokio::time::Instant)>,
) -> Result<(StorePgPool, DatabaseWitness, String), PortError> {
    let restoring = restore_budget.is_some();
    let validated_schema = validate_pg_schema_name(schema)?.to_owned();
    let options = build_pg_connect_options(connect);
    let bootstrap_options = match restore_budget {
        Some(budget) => {
            let remaining = check_restore_remaining(budget, "pg_bootstrap_connect")?;
            let timeout_ms = remaining.as_millis().clamp(1, i32::MAX as u128) as i32;
            options.clone().options([
                ("statement_timeout", timeout_ms),
                ("lock_timeout", timeout_ms),
                ("idle_in_transaction_session_timeout", timeout_ms),
                ("client_connection_check_interval", 1000),
            ])
        }
        None => options.clone(),
    };

    let mut bootstrap_conn =
        bounded_pg_restore_step(restore_budget, "pg_bootstrap_connect", async {
            PgConnection::connect_with(&bootstrap_options)
                .await
                .map_err(|err| internal_not_committed("pg_bootstrap_connect", err.to_string()))
        })
        .await?;

    if !restoring {
        // The journal can still be invisible while restore owns the empty database.
        // Keep the shared session lock on this connection through bootstrap COMMIT.
        let acquired: bool = sqlx::query_scalar("SELECT pg_try_advisory_lock_shared($1)")
            .bind(CLOUD_RESTORE_LOCK)
            .fetch_one(&mut bootstrap_conn)
            .await
            .map_err(|err| internal_not_committed("pg_restore_gate", err.to_string()))?;
        if !acquired {
            return Err(DomainError::MigrationInProgress.into());
        }
        // A lost journal table or an interrupted restore prior to `v1_control` /
        // `v1_canonical` bootstrap must report `MigrationInProgress` instead of
        // allowing fresh migrations or failing with missing-relation errors.
        let (reserved, ready_tables): (bool, bool) = sqlx::query_as(
            "SELECT to_regnamespace('notarium_restore') IS NOT NULL,
                    to_regclass('notarium_restore.readiness') IS NOT NULL
                      AND to_regclass('v1_control.v1_storage_epoch') IS NOT NULL
                      AND to_regclass('v1_canonical.schema_meta') IS NOT NULL",
        )
        .fetch_one(&mut bootstrap_conn)
        .await
        .map_err(|err| internal_not_committed("pg_restore_gate", err.to_string()))?;
        if reserved {
            if !ready_tables || validated_schema != CLOUD_CANONICAL_SCHEMA {
                return Err(DomainError::MigrationInProgress.into());
            }
            let ready: Option<(String, Vec<u8>)> = sqlx::query_as(
                "SELECT r.installation_id,r.object_namespace FROM notarium_restore.readiness r
                 JOIN v1_control.v1_storage_epoch e ON e.installation_id=r.installation_id
                 JOIN v1_canonical.schema_meta c ON c.installation_id=r.installation_id
                 WHERE r.singleton=1 AND r.canonical_loaded AND r.phase='ready'
                   AND e.singleton=1 AND e.state='ready' AND e.epoch_version=$1
                   AND c.singleton_id=1 AND c.migration_state='ready' AND c.epoch_version=$1",
            )
            .bind(SUPPORTED_V1_EPOCH as i32)
            .fetch_optional(&mut bootstrap_conn)
            .await
            .map_err(|err| internal_not_committed("pg_restore_gate", err.to_string()))?;
            if !ready.is_some_and(|(id, namespace)| {
                id == installation_id.as_str()
                    && object_namespace
                        .is_some_and(|configured| configured.as_bytes() == namespace.as_slice())
            }) {
                return Err(DomainError::MigrationInProgress.into());
            }
        }
    }

    let witness = bounded_pg_restore_step(restore_budget, "pg_bootstrap_schema", async {
        sqlx::query("SET synchronous_commit = on")
            .execute(&mut bootstrap_conn)
            .await
            .map_err(|err| internal_not_committed("pg_set_sync_commit", err.to_string()))?;

        let (sync_commit, fsync): (String, String) = sqlx::query_as(
            "SELECT current_setting('synchronous_commit'), current_setting('fsync')",
        )
        .fetch_one(&mut bootstrap_conn)
        .await
        .map_err(|err| internal_not_committed("pg_read_durability_settings", err.to_string()))?;
        if !sync_commit.eq_ignore_ascii_case("on") {
            return Err(internal_not_committed(
                "pg_sync_commit_disabled",
                format!("SHOW synchronous_commit={sync_commit}, expected on"),
            ));
        }

        if !fsync.eq_ignore_ascii_case("on") {
            return Err(internal_not_committed(
                "pg_fsync_disabled",
                format!("PostgreSQL fsync={fsync}, expected on"),
            ));
        }

        bootstrap_postgres_schema(&mut bootstrap_conn, &validated_schema, installation_id).await
    })
    .await?;

    let _ = tokio::time::timeout(Duration::from_millis(250), bootstrap_conn.close()).await;

    let init_session_sql = Arc::new(format!(
        "SET search_path TO \"{validated_schema}\"; \
         SET synchronous_commit = on; \
         SET timezone = 'UTC'; \
         SET plan_cache_mode = force_generic_plan; \
         SET seq_page_cost = 0.2; \
         SET random_page_cost = 0.2; \
         SET client_connection_check_interval = '20ms';"
    ));
    let mut pool_options = PgPoolOptions::new()
        .max_connections(pool_size.max(1))
        .test_before_acquire(false);
    if let Some(budget) = restore_budget {
        let remaining = check_restore_remaining(budget, "pg_pool_connect")?;
        pool_options = pool_options.acquire_timeout(remaining.min(Duration::from_secs(30)));
    }
    let pool = bounded_pg_restore_step(restore_budget, "pg_pool_connect", async {
        pool_options
            .after_connect(move |conn, _meta| {
                let init_session_sql = Arc::clone(&init_session_sql);
                Box::pin(async move {
                    sqlx::raw_sql(sqlx::AssertSqlSafe(init_session_sql.as_str()))
                        .execute(&mut *conn)
                        .await?;
                    Ok(())
                })
            })
            .connect_with(options)
            .await
            .map_err(|err| internal_not_committed("pg_pool_connect", err.to_string()))
    })
    .await?;
    if let Some(budget) = restore_budget
        && let Err(error) = check_restore_remaining(budget, "pg_pool_connect")
    {
        let _ = tokio::time::timeout(Duration::from_millis(250), pool.close()).await;
        return Err(error);
    }

    let pool = StorePgPool {
        pool,
        writer: Mutex::default(),
        executor: tokio::runtime::Handle::current(),
    };
    Ok((pool, witness, validated_schema))
}
