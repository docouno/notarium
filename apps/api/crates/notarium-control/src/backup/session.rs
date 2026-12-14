//! independent cancellation and retention watchdog state.
use super::{failure, worker::Command};
use crate::store::lease::OperationBudget;
use notarium_core::{
    error::{CommitEffect, PortError},
    ports::*,
};
use std::{
    fs::File,
    path::PathBuf,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};
use tokio::sync::{Notify, mpsc};
pub(crate) struct Session {
    pub(crate) operation: OperationBudget,
    pub(crate) interrupts: Mutex<Vec<rusqlite::InterruptHandle>>,
    original: Cancellation,
    local: Cancellation,
    spool_cancellation: Mutex<Option<Cancellation>>,
    limits: Mutex<BackupBudget>,
    pinned: Mutex<Option<Instant>>,
    #[cfg(test)]
    pub(super) fail_late_rollback: AtomicBool,
    #[cfg(test)]
    pub(super) spool_copied: AtomicBool,
    #[cfg(test)]
    pub(super) late_rollback_injected: Mutex<Option<Arc<AtomicBool>>>,
    started: Instant,
    remaining: Duration,
    wal: Option<PathBuf>,
    file: Mutex<Option<File>>,
    spool_bytes: AtomicU64,
    in_memory_spool_bytes: AtomicBool,
    final_bytes: AtomicU64,
    done: AtomicBool,
    result: Mutex<Option<Result<(), PortError>>>,
    failure: Mutex<Option<PortError>>,
    notify: Notify,
    watch_notify: Notify,
    commands: Mutex<Option<mpsc::WeakSender<Command>>>,
}
impl Session {
    pub(crate) fn new(
        mut call: CallBudget,
        mut limits: BackupBudget,
        wal: Option<PathBuf>,
    ) -> Arc<Self> {
        let original = call.cancellation.clone();
        let local = Cancellation::default();
        call.cancellation = local.clone();
        call.remaining = call.remaining.min(limits.deadline);
        limits.deadline = call.remaining;
        let remaining = call.remaining;
        let started = Instant::now();
        Arc::new(Self {
            operation: OperationBudget::new(call),
            interrupts: Mutex::new(Vec::new()),
            original,
            local,
            spool_cancellation: Mutex::new(None),
            limits: Mutex::new(limits),
            pinned: Mutex::new(None),
            #[cfg(test)]
            fail_late_rollback: AtomicBool::new(false),
            #[cfg(test)]
            spool_copied: AtomicBool::new(false),
            #[cfg(test)]
            late_rollback_injected: Mutex::new(None),
            started,
            remaining,
            wal,
            file: Mutex::new(None),
            spool_bytes: AtomicU64::new(0),
            in_memory_spool_bytes: AtomicBool::new(false),
            final_bytes: AtomicU64::new(0),
            done: AtomicBool::new(false),
            result: Mutex::new(None),
            failure: Mutex::new(None),
            notify: Notify::new(),
            watch_notify: Notify::new(),
            commands: Mutex::new(None),
        })
    }
    pub(crate) fn elapsed(&self) -> Duration {
        self.started.elapsed()
    }
    pub(crate) fn set_commands(&self, commands: &mpsc::Sender<Command>) -> Result<(), PortError> {
        *self.commands.lock().map_err(|_| failure())? = Some(commands.downgrade());
        Ok(())
    }
    pub(crate) fn wake(&self) {
        if let Ok(commands) = self.commands.lock()
            && let Some(sender) = commands.as_ref().and_then(mpsc::WeakSender::upgrade)
        {
            // A full queue already wakes the owner. Cancellation itself lives
            // in an independent flag and cannot be lost with this notification.
            let _ = sender.try_send(Command::Wake);
        }
    }
    pub(crate) fn remaining(&self) -> Duration {
        self.remaining.saturating_sub(self.started.elapsed())
    }
    pub(crate) fn cancel(&self) {
        self.local.cancel();
        self.watch_notify.notify_waiters();
        self.wake();
        if let Ok(handles) = self.interrupts.lock() {
            for handle in handles.iter() {
                handle.interrupt();
            }
        }
    }
    pub(crate) fn disarm_interrupts(&self) {
        if let Ok(mut handles) = self.interrupts.lock() {
            handles.clear();
        }
    }
    #[cfg(test)]
    pub(super) fn rollback_reply(&self, result: Result<(), PortError>) -> Result<(), PortError> {
        if self.fail_late_rollback.load(Ordering::SeqCst)
            && self.spool_copied.load(Ordering::SeqCst)
        {
            // Simulate an expired snapshot and a lost acknowledgement after
            // the real rollback. Do not leave an open fixture transaction.
            if let Some(flag) = self.late_rollback_injected.lock().unwrap().as_ref() {
                flag.store(true, Ordering::SeqCst);
            }
            self.limits.lock().unwrap().retention = BackupRetentionBudget::PostgresSnapshot {
                max_age: Duration::ZERO,
            };
            return Err(failure());
        }
        result
    }
    pub(crate) fn unpin(&self) {
        // ROLLBACK and the age timer can wake in the same scheduler turn.
        // Save a missed deadline at the ACK, before forgetting the pin time.
        if self.wal.is_none() {
            self.should_interrupt();
        }
        if let Ok(mut at) = self.pinned.lock() {
            *at = None;
        }
        self.watch_notify.notify_waiters();
    }
    pub(crate) fn mark_pinned(&self) -> Result<(), PortError> {
        *self.pinned.lock().map_err(|_| failure())? = Some(Instant::now());
        self.watch_notify.notify_waiters();
        Ok(())
    }
    pub(crate) fn set_spool_bytes(&self, bytes: u64) {
        self.spool_bytes.store(bytes, Ordering::SeqCst);
        self.in_memory_spool_bytes.store(true, Ordering::SeqCst);
    }
    pub(crate) fn track(&self, file: File) -> Result<(), PortError> {
        if self.wal.is_none() {
            // The PG exporter owns this private file and publishes every write
            // to the byte counter. Its size is stable until spooling starts.
            self.set_spool_bytes(file.metadata().map_err(|_| failure())?.len());
        }
        *self.file.lock().map_err(|_| failure())? = Some(file);
        Ok(())
    }
    pub(crate) fn finish_tracking(&self) -> Result<(), PortError> {
        if let Some(file) = self.file.lock().map_err(|_| failure())?.take() {
            self.final_bytes.store(
                file.metadata().map_err(|_| failure())?.len(),
                Ordering::SeqCst,
            );
            self.in_memory_spool_bytes.store(false, Ordering::SeqCst);
        }
        Ok(())
    }
    pub(crate) fn spool_budget(
        &self,
        new: BackupBudget,
        cancellation: Cancellation,
    ) -> Result<(), PortError> {
        let mut limits = self.limits.lock().map_err(|_| failure())?;
        limits.deadline = limits.deadline.min(new.deadline);
        limits.max_spool_bytes = limits.max_spool_bytes.min(new.max_spool_bytes);
        match (&mut limits.retention, new.retention) {
            (
                BackupRetentionBudget::SqliteWal {
                    max_pinned_bytes: old,
                },
                BackupRetentionBudget::SqliteWal {
                    max_pinned_bytes: new,
                },
            ) => *old = (*old).min(new),
            (
                BackupRetentionBudget::PostgresSnapshot { max_age: old },
                BackupRetentionBudget::PostgresSnapshot { max_age: new },
            ) => *old = (*old).min(new),
            _ => return Err(failure()),
        }
        *self.spool_cancellation.lock().map_err(|_| failure())? = Some(cancellation);
        drop(limits);
        self.watch_notify.notify_waiters();
        self.check()
    }
    pub(super) fn check_failure(&self) -> Result<(), PortError> {
        match self.failure.lock().map_err(|_| failure())?.clone() {
            Some(error) => Err(error),
            None => Ok(()),
        }
    }
    fn check_common(&self) -> Result<(BackupBudget, Option<Instant>), PortError> {
        self.check_failure()?;
        if self.original.is_cancelled()
            || self
                .spool_cancellation
                .lock()
                .map_err(|_| failure())?
                .as_ref()
                .is_some_and(Cancellation::is_cancelled)
        {
            self.local.cancel();
        }
        self.operation.check(CommitEffect::NotCommitted)?;
        let limits = *self.limits.lock().map_err(|_| failure())?;
        let pinned = *self.pinned.lock().map_err(|_| failure())?;
        Ok((limits, pinned))
    }
    /// Non-blocking caller-side check for async Tokio worker threads.
    /// Full filesystem retention and spool-size checks run on the dedicated
    /// `control-backup` OS thread via `check()`.
    pub(crate) fn check_async_caller(&self) -> Result<(), PortError> {
        let (limits, pinned) = self.check_common()?;
        let bytes = if self.in_memory_spool_bytes.load(Ordering::SeqCst) {
            self.spool_bytes.load(Ordering::SeqCst)
        } else {
            self.final_bytes.load(Ordering::SeqCst)
        };
        let retention = match &self.wal {
            Some(_) => BackupRetentionProgress::SqliteWal { pinned_bytes: 0 },
            None => BackupRetentionProgress::PostgresSnapshot {
                age: pinned.map(|at| at.elapsed()).unwrap_or_default(),
            },
        };
        limits.check(BackupProgress {
            elapsed: self.started.elapsed(),
            retention,
            spool_bytes: bytes,
        })?;
        Ok(())
    }
    pub(crate) fn check(&self) -> Result<(), PortError> {
        let (limits, pinned) = self.check_common()?;
        let bytes = if self.in_memory_spool_bytes.load(Ordering::SeqCst) {
            self.spool_bytes.load(Ordering::SeqCst)
        } else {
            match self.file.lock().map_err(|_| failure())?.as_ref() {
                Some(file) => file.metadata().map_err(|_| failure())?.len(),
                None => self.final_bytes.load(Ordering::SeqCst),
            }
        };
        let retention = match &self.wal {
            Some(path) => BackupRetentionProgress::SqliteWal {
                pinned_bytes: if pinned.is_some() {
                    match std::fs::metadata(path) {
                        Ok(meta) => meta.len(),
                        Err(err) if err.kind() == std::io::ErrorKind::NotFound => 0,
                        Err(_) => return Err(failure()),
                    }
                } else {
                    0
                },
            },
            None => BackupRetentionProgress::PostgresSnapshot {
                age: pinned.map(|at| at.elapsed()).unwrap_or_default(),
            },
        };
        limits.check(BackupProgress {
            elapsed: self.started.elapsed(),
            retention,
            spool_bytes: bytes,
        })?;
        Ok(())
    }
    fn next_watch_delay(&self) -> Duration {
        let Ok(limits) = self.limits.lock().map(|g| *g) else {
            return Duration::from_millis(20);
        };
        let mut delay = limits.deadline.saturating_sub(self.started.elapsed());
        if let Ok(pinned) = self.pinned.lock().map(|g| *g)
            && let Some(at) = pinned
        {
            match limits.retention {
                BackupRetentionBudget::PostgresSnapshot { max_age } => {
                    delay = delay.min(max_age.saturating_sub(at.elapsed()));
                }
                BackupRetentionBudget::SqliteWal { .. } => {
                    delay = delay.min(Duration::from_millis(20));
                }
            }
        }
        delay
    }
    pub(crate) fn record_failure(&self, error: PortError) {
        if let Ok(mut saved) = self.failure.lock() {
            saved.get_or_insert(error);
        }
    }
    pub(crate) fn check_and_record(&self) -> Result<(), PortError> {
        if let Err(error) = self.check() {
            self.record_failure(error.clone());
            return Err(error);
        }
        Ok(())
    }
    pub(super) fn should_interrupt(&self) -> bool {
        let Err(error) = self.check() else {
            return false;
        };
        self.record_failure(error);
        true
    }
    pub(crate) async fn watch_background(self: Arc<Self>) {
        while !self.done.load(Ordering::SeqCst) {
            let notified = self.watch_notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if self.should_interrupt() {
                self.cancel();
                return;
            }
            let spool_cancel = self
                .spool_cancellation
                .lock()
                .ok()
                .and_then(|guard| guard.clone());
            let delay = self.next_watch_delay();
            tokio::select! {
                _ = notified => {}
                _ = self.original.cancelled() => {}
                _ = self.local.cancelled() => {}
                _ = async {
                    match &spool_cancel {
                        Some(cancel) => cancel.cancelled().await,
                        None => std::future::pending().await,
                    }
                } => {}
                _ = tokio::time::sleep(delay) => {}
            }
        }
    }
    pub(crate) fn finished(&self, result: Result<(), PortError>) {
        if let Ok(mut saved) = self.result.lock() {
            *saved = Some(result);
        }
        self.done.store(true, Ordering::SeqCst);
        self.watch_notify.notify_waiters();
        self.notify.notify_waiters();
    }
    pub(crate) async fn closed(&self) -> Result<(), PortError> {
        loop {
            let notified = self.notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            let result = self.result.lock().map_err(|_| failure())?.clone();
            if let Some(result) = result {
                // The owner sends this after dropping its resources and I/O
                // runtime, independently of the caller's blocking pool.
                return result;
            }
            notified.await;
        }
    }
}
