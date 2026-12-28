//! safe native backup with a pinned source owned by one worker.
use super::{failure, session::Session};
use crate::{
    keyring::KeyringWitness,
    store::target::{SecretKeyringRow, TARGET_SCHEMA_VERSION},
};
use notarium_core::{error::PortError, ids::InstallationId, ports::BackupWitness};
use rusqlite::{
    Connection, OpenFlags,
    backup::{Backup, StepResult},
};
use std::{path::Path, sync::Arc, time::Duration};
const EPOCH: &str = "SELECT epoch_version,state,installation_id,
    EXISTS (SELECT 1 FROM control_operations WHERE state IN ('pending','canonical'))
    FROM v1_storage_epoch WHERE singleton=1";
const KEYS: &str = "SELECT key_id,key_hash,generation,state,canary,created_at,retired_at FROM secret_keyring WHERE retired_at IS NULL ORDER BY generation LIMIT 4097";
pub(crate) struct SqliteCut {
    source: Connection,
    destination: Option<Connection>,
    barrier: Connection,
    pinned: bool,
}
impl SqliteCut {
    #[cfg(test)]
    pub(super) fn assert_sync_settings(&self) {
        for conn in [&self.barrier, self.destination.as_ref().unwrap()] {
            let flags: (i64, i64) = conn
                .query_row(
                    "SELECT synchronous, fullfsync FROM pragma_synchronous, pragma_fullfsync",
                    [],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .unwrap();
            assert_eq!(flags, (2, 1));
        }
    }

    pub(crate) fn prepare(
        source: &Path,
        destination: &Path,
        session: &Session,
    ) -> Result<Self, PortError> {
        session.check()?;
        let barrier = Connection::open_with_flags(
            source,
            OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )
        .map_err(|_| failure())?;
        barrier
            .busy_timeout(Duration::from_millis(5))
            .map_err(|_| failure())?;
        barrier
            .execute_batch("PRAGMA fullfsync=ON; PRAGMA synchronous=FULL; PRAGMA journal_size_limit=4194304; PRAGMA trusted_schema=OFF;")
            .map_err(|_| failure())?;
        let _ = barrier.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);");
        let source = Connection::open_with_flags(
            source,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )
        .map_err(|_| failure())?;
        source
            .busy_timeout(Duration::from_millis(5))
            .map_err(|_| failure())?;
        source
            .execute_batch("PRAGMA query_only=ON; PRAGMA trusted_schema=OFF;")
            .map_err(|_| failure())?;
        // Prepare and touch known metadata before the measured write pause.
        let _ = source
            .prepare_cached(EPOCH)
            .map_err(|_| failure())?
            .query_row([], |r| r.get::<_, i64>(0))
            .map_err(|_| failure())?;
        let _ = source
            .prepare_cached(KEYS)
            .map_err(|_| failure())?
            .query_row([], |r| r.get::<_, String>(0))
            .map_err(|_| failure())?;
        let destination = Connection::open_with_flags(
            destination,
            OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )
        .map_err(|_| failure())?;
        destination
            .busy_timeout(Duration::from_millis(5))
            .map_err(|_| failure())?;
        destination
            .execute_batch(
                "PRAGMA fullfsync=ON; PRAGMA synchronous=FULL; PRAGMA journal_mode=DELETE; PRAGMA trusted_schema=OFF;",
            )
            .map_err(|_| failure())?;
        session.interrupts.lock().map_err(|_| failure())?.extend([
            source.get_interrupt_handle(),
            destination.get_interrupt_handle(),
            barrier.get_interrupt_handle(),
        ]);
        session.check()?;
        Ok(Self {
            source,
            destination: Some(destination),
            barrier,
            pinned: false,
        })
    }
    pub(crate) fn pin(
        &mut self,
        expected: &BackupWitness,
        keys: &[KeyringWitness],
        session: &Session,
    ) -> Result<BackupWitness, PortError> {
        session.check()?;
        // Drain a native transaction whose async runtime has already stopped. The
        // cooperative file fence remains exclusive across this barrier and the pin.
        loop {
            session.check()?;
            match self.barrier.execute_batch("BEGIN IMMEDIATE; ROLLBACK;") {
                Ok(()) => break,
                Err(rusqlite::Error::SqliteFailure(code, _))
                    if matches!(
                        code.code,
                        rusqlite::ErrorCode::DatabaseBusy | rusqlite::ErrorCode::DatabaseLocked
                    ) =>
                {
                    std::thread::sleep(Duration::from_millis(1))
                }
                Err(_) => return Err(failure()),
            }
        }
        self.source
            .execute_batch("BEGIN DEFERRED")
            .map_err(|_| failure())?;
        self.pinned = true;
        session.mark_pinned()?;
        let (schema, state, installation, pending): (u32, String, String, bool) = self
            .source
            .prepare_cached(EPOCH)
            .map_err(|_| failure())?
            .query_row([], |row| {
                Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
            })
            .map_err(|_| failure())?;
        if schema != TARGET_SCHEMA_VERSION
            || state != "ready"
            || InstallationId::parse_v1(&installation)? != expected.installation
        {
            return Err(failure());
        }
        let mut statement = self.source.prepare_cached(KEYS).map_err(|_| failure())?;
        let rows = statement
            .query_map([], |row| {
                Ok(SecretKeyringRow {
                    key_id: row.get(0)?,
                    key_hash: row.get(1)?,
                    generation: row.get(2)?,
                    state: row.get(3)?,
                    canary: row.get(4)?,
                    created_at: row.get(5)?,
                    retired_at: row.get(6)?,
                })
            })
            .map_err(|_| failure())?;
        let mut count = 0;
        for row in rows {
            let row = row.map_err(|_| failure())?;
            let key = keys.get(count).ok_or_else(failure)?;
            if !key.matches(&row) {
                return Err(failure());
            }
            count += 1;
        }
        if count != keys.len() {
            return Err(failure());
        }
        if pending {
            return Err(super::pending_space_operation());
        }
        Ok(expected.clone())
    }
    pub(crate) fn spool(&mut self, session: &Arc<Session>) -> Result<(), PortError> {
        if !self.pinned {
            return Err(failure());
        }
        {
            let backup = Backup::new(&self.source, self.destination.as_mut().ok_or_else(failure)?)
                .map_err(|_| failure())?;
            loop {
                session.check()?;
                match backup.step(128).map_err(|_| failure())? {
                    StepResult::Done => break,
                    StepResult::More => (),
                    StepResult::Busy | StepResult::Locked => {
                        std::thread::sleep(Duration::from_millis(1))
                    }
                    _ => return Err(failure()),
                }
            }
        }
        session.check()?;
        let destination = self.destination.as_ref().ok_or_else(failure)?;
        destination
            .execute_batch("PRAGMA journal_mode=DELETE;")
            .map_err(|_| failure())?;
        verify_destination(destination, session)?;
        self.destination
            .take()
            .ok_or_else(failure)?
            .close()
            .map_err(|_| failure())?;
        session.check()
    }
    pub(crate) fn close(mut self, session: &Session) -> Result<(), PortError> {
        session.disarm_interrupts();
        let mut outcome = Ok(());
        if self.pinned {
            while !self.source.is_autocommit() {
                match self.source.execute_batch("ROLLBACK") {
                    Ok(()) => break,
                    Err(rusqlite::Error::SqliteFailure(code, _))
                        if code.code == rusqlite::ErrorCode::OperationInterrupted =>
                    {
                        continue;
                    }
                    Err(_) => {
                        outcome = Err(failure());
                        break;
                    }
                }
            }
            session.unpin();
            self.pinned = false;
        }
        if self.barrier.close().is_err() {
            outcome = Err(failure());
        }
        if let Some(destination) = self.destination
            && destination.close().is_err()
        {
            outcome = Err(failure());
        }
        if self.source.close().is_err() {
            outcome = Err(failure());
        }
        outcome
    }
}

pub(super) fn verify_destination(
    destination: &Connection,
    session: &Arc<Session>,
) -> Result<(), PortError> {
    // The owner's watchdog cannot run while SQLite scans the copy on this thread.
    // Let SQLite interrupt its own statement and preserve the first failure
    // for the reply, even if the WAL shrinks before cleanup.
    let watch = Arc::clone(session);
    destination
        .progress_handler(2048, Some(move || watch.should_interrupt()))
        .map_err(|_| failure())?;
    let interrupted = |error: rusqlite::Error| {
        if error.sqlite_error_code() == Some(rusqlite::ErrorCode::OperationInterrupted)
            && let Err(cause) = session.check()
        {
            return cause;
        }
        failure()
    };
    let integrity: String = destination
        .query_row("PRAGMA integrity_check(1)", [], |row| row.get(0))
        .map_err(interrupted)?;
    let applied = crate::store::sqlite_migrations_applied(destination).map_err(|_| {
        if let Err(cause) = session.check() {
            return cause;
        }
        failure()
    })?;
    if integrity != "ok" || !applied {
        return Err(failure());
    }
    Ok(())
}
