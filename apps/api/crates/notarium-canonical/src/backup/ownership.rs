use std::{
    fs::{File, TryLockError},
    io::Read,
    path::{Path, PathBuf},
    sync::{Arc, Weak},
    time::Duration,
};

use notarium_core::{
    DomainError,
    error::{PortError, ValidationReason},
    ids::{ArtifactId, BackupId},
    ports::{CallBudget, Cancellation},
};
use sqlx::{PgConnection, Row};

use super::{
    BACKUP_CLEANUP_GRACE, BackendConn, BackupArtifactEncoding, CanonicalInner, CanonicalStore,
    SqlDriverState, cancelled_not_committed, create_private_tmp_file, deadline_not_committed,
    fsync_parent_dir, internal_not_committed, open_backup_connection, remove_tmp_artifacts,
    rollback_backup_connection, unavailable_retryable,
};

const HOLD_LOCK_SQL: &str = "SELECT pg_try_advisory_lock(hashtextextended(current_schema() || ':' || $1, 7311230)), set_config('application_name', $2, false), pg_backend_pid(), set_config('statement_timeout', $3, false)";

pub(super) enum HoldOwnership {
    Local(Weak<CanonicalInner>, BackupId),
    Postgres {
        connection: Option<Box<PgConnection>>,
        pid: i32,
    },
}

#[derive(Clone)]
pub(super) struct HoldWriteBudget {
    pub(super) deadline: tokio::time::Instant,
    pub(super) cancellation: Option<Cancellation>,
}

impl HoldWriteBudget {
    fn cancelled() -> PortError {
        cancelled_not_committed("backup_owner_write", "backup SQL cancelled before COMMIT")
    }

    fn expired() -> PortError {
        deadline_not_committed("backup_owner_write", "backup SQL deadline expired")
    }

    pub(super) fn check(&self) -> Result<(), PortError> {
        if self
            .cancellation
            .as_ref()
            .is_some_and(Cancellation::is_cancelled)
        {
            return Err(Self::cancelled());
        }
        if tokio::time::Instant::now() >= self.deadline {
            return Err(Self::expired());
        }
        Ok(())
    }

    pub(super) async fn admit<T>(&self, action: impl Future<Output = T>) -> Result<T, PortError> {
        self.check()?;
        let wait = tokio::time::timeout_at(self.deadline, action);
        let result = if let Some(cancellation) = &self.cancellation {
            tokio::select! {
                biased;
                () = cancellation.cancelled() => return Err(Self::cancelled()),
                result = wait => result,
            }
        } else {
            wait.await
        };
        let result = result.map_err(|_| Self::expired())?;
        self.check()?;
        Ok(result)
    }
}

impl HoldOwnership {
    pub(super) async fn acquire(
        store: &CanonicalStore,
        id: &BackupId,
        generation: &ArtifactId,
        deadline: tokio::time::Instant,
    ) -> Result<Self, PortError> {
        match &store.inner.sql {
            SqlDriverState::Sqlite { .. } => {
                if store
                    .inner
                    .backup_local_holds
                    .lock()
                    .expect("backup hold owners")
                    .insert(id.clone())
                {
                    return Ok(Self::Local(Arc::downgrade(&store.inner), id.clone()));
                }
            }
            SqlDriverState::Postgres { .. } => {
                let mut conn = open_backup_connection(store).await?;
                let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
                let timeout = remaining
                    .saturating_add(Duration::from_secs(1))
                    .as_millis()
                    .min(i32::MAX as u128);
                let row = sqlx::query(sqlx::AssertSqlSafe(HOLD_LOCK_SQL))
                    .bind(id.as_str())
                    .bind(generation.as_str())
                    .bind(format!("{timeout}ms"))
                    .fetch_one(&mut conn)
                    .await
                    .map_err(|err| internal_not_committed("pg_backup_owner", err.to_string()))?;
                if row.get::<bool, _>(0) {
                    return Ok(Self::Postgres {
                        connection: Some(Box::new(conn)),
                        pid: row.get(2),
                    });
                }
            }
        }
        Err(unavailable_retryable(
            "backup_id_in_use",
            "another hold owns this BackupId",
            Duration::from_millis(50),
        ))
    }

    // Dropping the client future alone does not wake a backend waiting on a row
    // lock. The generation tag prevents a recycled PID from matching this owner.
    pub(super) async fn interrupt_acquisition(
        &mut self,
        store: &CanonicalStore,
        generation: &ArtifactId,
    ) -> Result<(), PortError> {
        let Self::Postgres { pid, .. } = self else {
            return Ok(());
        };
        interrupt_pg_session(store, *pid, generation).await
    }

    // PostgreSQL never reconnects this socket. Transactions on it belong only to the
    // session which took this BackupId's advisory lock, including the empty-Space case.
    pub(super) async fn with_write_tx<F, T>(
        &mut self,
        store: &CanonicalStore,
        budget: HoldWriteBudget,
        op: F,
    ) -> Result<T, PortError>
    where
        F: for<'c> FnOnce(&'c mut BackendConn<'_>) -> crate::BoxFuture<'c, Result<T, PortError>>,
    {
        store.ensure_not_terminating()?;
        let _gate = budget
            .admit(store.inner.writer()?.acquire_commit_read_guard())
            .await?;
        let Self::Postgres { connection, .. } = self else {
            let SqlDriverState::Sqlite { writer, .. } = &store.inner.sql else {
                unreachable!("local hold on PostgreSQL")
            };
            let mut guard = budget.admit(writer.lock()).await?;
            let conn = guard.as_mut().ok_or_else(hold_connection_closed)?;
            // Once SQLite admits BEGIN the writer owns the transaction through
            // rollback or COMMIT. Only the reversible waits above may be abandoned.
            return store
                .write_sqlite_transaction(conn, op, || budget.check())
                .await;
        };
        let conn = connection.as_mut().ok_or_else(hold_connection_closed)?;
        let unknown = || {
            crate::codec::unknown_commit_non_idempotent(
                "backup_owner_commit",
                "backup transaction commit was not acknowledged",
            )
        };
        let mut committing = false;
        let write = async {
            let mut backend = BackendConn::Postgres(conn);
            let mut transaction = crate::sql_exec::WriteTransaction::begin(&mut backend).await?;
            let value = op(&mut transaction.conn()).await?;
            budget.check()?;
            committing = true;
            tokio::time::timeout(BACKUP_CLEANUP_GRACE, transaction.commit())
                .await
                .map_err(|_| unknown())??;
            Ok(value)
        };
        let result = tokio::time::timeout_at(budget.deadline, write)
            .await
            .unwrap_or_else(|_| {
                Err(if committing {
                    unknown()
                } else {
                    HoldWriteBudget::expired()
                })
            });
        if result.is_err()
            && rollback_backup_connection(conn, "backup_owner_rollback")
                .await
                .is_err()
        {
            drop(connection.take());
        }
        result
    }

    pub(super) async fn verify(&mut self) -> Result<(), PortError> {
        if let Self::Postgres { connection, .. } = self {
            let conn = connection.as_mut().ok_or_else(hold_connection_closed)?;
            sqlx::raw_sql("SELECT 1")
                .execute(&mut **conn)
                .await
                .map_err(|err| {
                    unavailable_retryable(
                        "pg_backup_hold_lost",
                        err.to_string(),
                        Duration::from_millis(50),
                    )
                })?;
        }
        Ok(())
    }
}

fn hold_connection_closed() -> PortError {
    unavailable_retryable(
        "pg_backup_hold_lost",
        "backup hold connection closed",
        Duration::from_millis(50),
    )
}

pub(super) async fn interrupt_pg_session(
    store: &CanonicalStore,
    pid: i32,
    generation: &ArtifactId,
) -> Result<(), PortError> {
    tokio::time::timeout(Duration::from_secs(2), async {
        let mut control = open_backup_connection(store).await?;
        let terminated: Option<bool> = sqlx::query_scalar(
            "SELECT pg_terminate_backend(pid, 1000) FROM pg_stat_activity
             WHERE pid = $1 AND application_name = $2 AND usename = current_user AND datname = current_database()",
        )
        .bind(pid)
        .bind(generation.as_str())
        .fetch_optional(&mut control)
        .await
        .map_err(|err| internal_not_committed("pg_interrupt_backup_session", err.to_string()))?;
        if terminated == Some(false) {
            return Err(internal_not_committed(
                "pg_interrupt_backup_session",
                "PostgreSQL could not stop the storage transaction",
            ));
        }
        Ok(())
    })
    .await
    .map_err(|_| {
        unavailable_retryable(
            "pg_interrupt_backup_session",
            "PostgreSQL cancellation timed out",
            Duration::from_millis(50),
        )
    })?
}

impl Drop for HoldOwnership {
    fn drop(&mut self) {
        if let Self::Local(weak, id) = self
            && let Some(inner) = weak.upgrade()
        {
            inner
                .backup_local_holds
                .lock()
                .expect("backup hold owners")
                .remove(id);
        }
    }
}

pub(super) async fn recover_holds(store: &CanonicalStore) -> Result<(), PortError> {
    store
        .with_write_tx(|tx| {
            Box::pin(async move {
                match tx {
                    BackendConn::Sqlite(conn) => {
                        // Startup already holds the exclusive DataRoot owner lock.
                        sqlx::query("DELETE FROM backup_holds")
                            .execute(&mut **conn)
                            .await
                            .map_err(|e| {
                                internal_not_committed(
                                    "recover_sqlite_backup_holds",
                                    e.to_string(),
                                )
                            })?;
                    }
                    BackendConn::Postgres(conn) => {
                        // A live CAS copy keeps the matching session lock beyond snapshot release.
                        sqlx::query(
                            "DELETE FROM backup_holds WHERE backup_id IN (
                                SELECT h.backup_id FROM (SELECT DISTINCT backup_id FROM backup_holds) h
                                WHERE pg_try_advisory_xact_lock(hashtextextended(current_schema() || ':' || h.backup_id, 7311230)))",
                        )
                        .execute(&mut **conn)
                        .await
                        .map_err(|e| {
                            internal_not_committed("recover_pg_backup_holds", e.to_string())
                        })?;
                    }
                }
                Ok(())
            })
        })
        .await
}

pub(super) async fn reap_abandoned_holds(
    store: &CanonicalStore,
    budget: &CallBudget,
    after: String,
) -> Result<Option<String>, PortError> {
    let deadline = crate::domain::common::CommandDeadline::start(budget, "reap_archive_holds");
    store
        .with_cleanup_tx(budget, deadline, move |tx| {
            Box::pin(async move {
                let BackendConn::Postgres(conn) = tx else {
                    return Ok(None);
                };
                let error =
                    |e: sqlx::Error| internal_not_committed("reap_archive_holds", e.to_string());
                let ids: Vec<String> = sqlx::query_scalar(
                    "SELECT DISTINCT backup_id FROM backup_holds
                     WHERE backup_id>$1 ORDER BY backup_id LIMIT 16",
                )
                .bind(after)
                .fetch_all(&mut **conn)
                .await
                .map_err(error)?;
                for id in &ids {
                    sqlx::query(
                        "DELETE FROM backup_holds WHERE backup_id=$1 AND
                         pg_try_advisory_xact_lock(hashtextextended(current_schema() || ':' || $1, 7311230))",
                    )
                    .bind(id)
                    .execute(&mut **conn)
                    .await
                    .map_err(error)?;
                }
                Ok(ids.into_iter().last())
            })
        })
        .await
}

fn fs_error(err: std::io::Error) -> PortError {
    internal_not_committed("backup_spool_ownership", err.to_string())
}

/// Exclusive lock over one temporary backup spool attempt (`{id}.pending`).
/// Dropped or crashed attempts are reclaimed by startup directory recovery.
pub(super) struct ArtifactLease {
    directory: PathBuf,
    id: ArtifactId,
    _lock: Option<File>,
}

// Only the preparation worker may clean up synchronously on early return.
// Handing the lease to a phase disarms this guard.
pub(super) struct PreparingArtifact(Option<ArtifactLease>);

impl PreparingArtifact {
    pub(super) fn into_lease(mut self) -> ArtifactLease {
        self.0.take().expect("preparation owns its artifact")
    }
}

impl Drop for PreparingArtifact {
    fn drop(&mut self) {
        if let Some(lease) = self.0.take() {
            let _ = lease.remove();
        }
    }
}

impl ArtifactLease {
    pub(super) fn create(
        store: &CanonicalStore,
        dir: &Path,
        id: &ArtifactId,
    ) -> Result<PreparingArtifact, PortError> {
        use std::io::Write;
        let marker = dir.join(format!("{}.pending", id.as_str()));
        let mut lock = create_private_tmp_file(&marker)?;
        lock.try_lock()
            .map_err(|e| internal_not_committed("backup_artifact_lock", e.to_string()))?;
        // Recovery can win the short create-to-lock interval. No data was created yet.
        if !marker.try_exists().map_err(fs_error)? {
            return Err(DomainError::validation(ValidationReason::InvalidState).into());
        }
        // A fresh pending lock grants ownership only if this ID has no
        // previously staged file in the directory.
        for suffix in [
            "sqlite",
            "pgspool",
            "tmp",
            "tmp-journal",
            "tmp-wal",
            "tmp-shm",
        ] {
            let existing = dir.join(format!("{}.{suffix}", id.as_str()));
            match existing.symlink_metadata() {
                Ok(_) => {
                    remove_if_present(&marker)?;
                    return Err(DomainError::validation(ValidationReason::InvalidState).into());
                }
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return Err(fs_error(error)),
            }
        }
        lock.write_all(store.installation_id().as_str().as_bytes())
            .map_err(fs_error)?;
        lock.sync_all().map_err(fs_error)?;
        fsync_parent_dir(&marker)?;
        Ok(PreparingArtifact(Some(Self {
            directory: dir.to_owned(),
            id: id.clone(),
            _lock: Some(lock),
        })))
    }

    // The phase has already released its database source and writer barrier.
    // Even on shutdown it must await file cleanup before acknowledging release.
    pub(super) async fn discard(lease: Option<Self>) -> Result<(), PortError> {
        let Some(lease) = lease else {
            return Ok(());
        };
        super::pool::run_io("discard_backup_stage", move || lease.remove()).await
    }

    pub(super) fn remove(self) -> Result<(), PortError> {
        #[cfg(all(test, target_os = "linux"))]
        pause_cleanup_at(&self.directory);
        remove_artifact_files(&self.directory, &self.id)
    }
}

#[cfg(all(test, target_os = "linux"))]
struct CleanupPause {
    directory: PathBuf,
    arrived: tokio::sync::oneshot::Sender<()>,
    resume: std::sync::mpsc::Receiver<()>,
}

#[cfg(all(test, target_os = "linux"))]
static CLEANUP_PAUSES: std::sync::Mutex<Vec<CleanupPause>> = std::sync::Mutex::new(Vec::new());

#[cfg(all(test, target_os = "linux"))]
pub(super) fn stall_cleanup(
    directory: &Path,
) -> (
    tokio::sync::oneshot::Receiver<()>,
    std::sync::mpsc::Sender<()>,
) {
    let (arrived, waiting) = tokio::sync::oneshot::channel();
    let (release, resume) = std::sync::mpsc::channel();
    CLEANUP_PAUSES.lock().unwrap().push(CleanupPause {
        directory: directory.to_owned(),
        arrived,
        resume,
    });
    (waiting, release)
}

#[cfg(all(test, target_os = "linux"))]
fn pause_cleanup_at(directory: &Path) {
    let mut pauses = CLEANUP_PAUSES.lock().unwrap();
    let Some(index) = pauses.iter().position(|p| p.directory == directory) else {
        return;
    };
    let pause = pauses.swap_remove(index);
    drop(pauses);
    let _ = pause.arrived.send(());
    let _ = pause
        .resume
        .recv_timeout(std::time::Duration::from_secs(10));
}

pub(super) fn remove_if_present(path: &Path) -> Result<(), PortError> {
    match std::fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(fs_error(e)),
    }
}

fn remove_artifact_files(dir: &Path, id: &ArtifactId) -> Result<(), PortError> {
    remove_tmp_artifacts(&dir.join(format!("{}.tmp", id.as_str())))?;
    for kind in [
        BackupArtifactEncoding::SqliteSnapshotV1,
        BackupArtifactEncoding::PostgresSpoolV1,
    ] {
        remove_if_present(&dir.join(format!("{}.{}", id.as_str(), kind.extension())))?;
    }
    let marker = dir.join(format!("{}.pending", id.as_str()));
    fsync_parent_dir(&marker)?;
    remove_if_present(&marker)?;
    fsync_parent_dir(&marker)
}

pub(super) fn recover_directory(store: &CanonicalStore, dir: &Path) -> Result<(), PortError> {
    use cap_fs_ext::{FollowSymlinks, OpenOptionsFollowExt, OpenOptionsSyncExt};
    use cap_std::{
        ambient_authority,
        fs::{Dir, OpenOptions as CapOpenOptions},
    };
    let expected_owner = store.installation_id().as_str();
    let cap_dir = Dir::open_ambient_dir(dir, ambient_authority()).map_err(fs_error)?;
    for entry in cap_dir.entries().map_err(fs_error)? {
        let entry = entry.map_err(fs_error)?;
        let name = entry.file_name();
        let Some(file_name) = name.to_str() else {
            continue;
        };
        let Some(raw) = file_name.strip_suffix(".pending") else {
            continue;
        };
        let Ok(id) = ArtifactId::parse_v1(raw) else {
            continue;
        };
        let mut options = CapOpenOptions::new();
        options.read(true).nonblock(true).follow(FollowSymlinks::No);
        let opened = match cap_dir.open_with(file_name, &options) {
            Ok(file) => file,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => return Err(fs_error(e)),
        };
        let meta = opened.metadata().map_err(fs_error)?;
        if !meta.is_file() {
            return Err(internal_not_committed(
                "invalid_backup_pending_marker",
                "backup pending marker must be a regular file",
            ));
        }
        #[cfg(unix)]
        {
            use cap_std::fs::PermissionsExt;
            if meta.permissions().mode() & 0o077 != 0 {
                return Err(internal_not_committed(
                    "private_backup_pending_marker_required",
                    "backup pending marker must be private",
                ));
            }
        }
        let mut file = opened.into_std();
        match file.try_lock() {
            Ok(()) => {
                let mut owner = String::new();
                (&mut file)
                    .take(65)
                    .read_to_string(&mut owner)
                    .map_err(fs_error)?;
                if owner == expected_owner {
                    #[cfg(all(test, target_os = "linux"))]
                    pause_cleanup_at(dir);
                    remove_artifact_files(dir, &id)?;
                } else if owner.is_empty() {
                    // There can be no artifact before the exclusive marker is initialized.
                    remove_if_present(&dir.join(file_name))?;
                }
            }
            Err(TryLockError::WouldBlock) => {}
            Err(TryLockError::Error(e)) => return Err(fs_error(e)),
        }
    }
    Ok(())
}
