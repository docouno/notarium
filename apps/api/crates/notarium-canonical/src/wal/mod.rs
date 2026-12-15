use std::{
    collections::BTreeMap,
    fs,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex as StdMutex, OnceLock,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use notarium_core::{error::PortError, ports::CallBudget};
use sqlx::{Row, Sqlite, SqliteConnection, pool::PoolConnection};
use tokio::{
    sync::{Mutex, Notify},
    task::JoinHandle,
};

use crate::{
    BoxFuture,
    codec::{
        cancelled_not_committed, deadline_not_committed, internal_not_committed,
        unavailable_retryable,
    },
    runtime::{CanonicalInner, SqlDriverState},
    sql_exec::BackendConn,
};

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct WalTelemetrySnapshot {
    pub wal_bytes: u64,
    pub log_frames: u64,
    pub checkpointed_frames: u64,
    pub active_readers: usize,
    pub active_backups: usize,
    pub oldest_reader_age_ns: u64,
    pub total_admission_wait_ns: u64,
    pub passive_checkpoints: u64,
    pub reset_attempts: u64,
    pub reset_successes: u64,
    pub max_reset_reader_gate_ns: u64,
    pub reset_gate_overruns: u64,
    pub timed_out_reads: u64,
    pub cancelled_or_dropped_reads: u64,
    pub leaked_sqlite_busy_errors: u64,
    pub backup_aborts: u64,
    pub last_backup_abort_reason: Option<String>,
}

pub(crate) struct ActiveBackupPin {
    baseline_frames: Arc<OnceLock<u64>>,
    pub max_pinned_wal_bytes: u64,
    pub abort_flag: Arc<AtomicBool>,
    pub abort_notify: Arc<Notify>,
}

#[allow(dead_code)]
struct ReaderGateState {
    open: bool,
    shutting_down: bool,
    next_reader_id: u64,
    next_backup_id: u64,
    active_readers: BTreeMap<u64, Instant>,
    active_backups: BTreeMap<u64, ActiveBackupPin>,
    last_backup_abort_reason: Option<String>,
}

#[derive(Default)]
struct WalAtomicCounters {
    wal_bytes: AtomicU64,
    last_passive_wal_bytes: AtomicU64,
    commits_since_passive: AtomicU64,
    commits_since_reset: AtomicU64,
    last_commit_elapsed_ns: AtomicU64,
    log_frames: AtomicU64,
    checkpointed_frames: AtomicU64,
    total_admission_wait_ns: AtomicU64,
    passive_checkpoints: AtomicU64,
    reset_attempts: AtomicU64,
    reset_successes: AtomicU64,
    max_reset_reader_gate_ns: AtomicU64,
    reset_gate_overruns: AtomicU64,
    timed_out_reads: AtomicU64,
    cancelled_or_dropped_reads: AtomicU64,
    leaked_sqlite_busy_errors: AtomicU64,
    backup_aborts: AtomicU64,
}

#[cfg(test)]
struct CheckpointPause {
    started: tokio::sync::oneshot::Sender<()>,
    release: std::sync::mpsc::Receiver<()>,
}

pub struct SqliteWalCoordinator {
    started_at: Instant,
    db_path: PathBuf,
    wal_path: PathBuf,
    wal_frame_bytes: u64,
    read_deadline: Duration,
    passive_checkpoint_interval: Duration,
    wal_soft_watermark_bytes: u64,
    wal_high_watermark_bytes: u64,
    wal_reset_cycle_deadline: Duration,
    gate: StdMutex<ReaderGateState>,
    gate_open_notify: Notify,
    drained_notify: Notify,
    counters: WalAtomicCounters,
    maintenance_lock: Arc<Mutex<()>>,
    passive_conn: Mutex<Option<rusqlite::Connection>>,
    #[cfg(test)]
    checkpoint_pause: StdMutex<Option<CheckpointPause>>,
    bg_stop: AtomicBool,
    bg_wake: Notify,
    bg_task: Mutex<Option<JoinHandle<()>>>,
    pub(crate) storage_executor: tokio::runtime::Handle,
    detached_cleanups: StdMutex<Vec<JoinHandle<()>>>,
}

#[allow(dead_code)]
pub(crate) struct BackupWalPinGuard {
    coord: Arc<SqliteWalCoordinator>,
    pin_id: u64,
    baseline_frames: Arc<OnceLock<u64>>,
    pub abort_flag: Arc<AtomicBool>,
    pub abort_notify: Arc<Notify>,
}

#[allow(dead_code)]
impl BackupWalPinGuard {
    pub fn mark_cut(&self, observer: &rusqlite::Connection) -> Result<(), PortError> {
        let (log, backfilled) = read_wal_frames(observer)?;
        // A fully backfilled WAL can restart on the next write even with a
        // database-only reader. In that case its new frames start at one.
        let floor = if log > backfilled { log } else { 0 };
        self.baseline_frames
            .set(floor)
            .map_err(|_| internal_not_committed("wal_backup_mark_cut", "cut already pinned"))
    }

    pub fn current_pinned_wal_bytes(
        &self,
        observer: &rusqlite::Connection,
    ) -> Result<u64, PortError> {
        let (log, backfilled) = read_wal_frames(observer)?;
        let floor = self.baseline_frames.get().expect("backup cut is pinned");
        Ok(log
            .saturating_sub(backfilled.max(*floor))
            .saturating_mul(self.coord.wal_frame_bytes))
    }

    pub(crate) fn tighten_limit(&self, bytes: u64) {
        let mut state = self.coord.gate.lock().expect("wal gate mutex");
        let pin = state
            .active_backups
            .get_mut(&self.pin_id)
            .expect("live backup pin");
        pin.max_pinned_wal_bytes = pin.max_pinned_wal_bytes.min(bytes);
    }

    pub fn is_aborted_by_coordinator(&self) -> bool {
        self.abort_flag.load(Ordering::SeqCst)
    }
}

// NOOP reads the live WAL index without copying pages or changing its generation.
fn read_wal_frames(observer: &rusqlite::Connection) -> Result<(u64, u64), PortError> {
    let until = Instant::now() + Duration::from_millis(50);
    loop {
        let (busy, log, backfilled): (i64, i64, i64) = observer
            .query_row("PRAGMA main.wal_checkpoint(NOOP)", [], |row| {
                Ok((row.get(0)?, row.get(1)?, row.get(2)?))
            })
            .map_err(|err| internal_not_committed("wal_backup_frames", err.to_string()))?;
        if busy == 0 && log >= 0 && backfilled >= 0 {
            return Ok((log as u64, backfilled as u64));
        }
        if Instant::now() >= until {
            return Err(unavailable_retryable(
                "wal_backup_observer_busy",
                "WAL index unavailable",
                Duration::from_millis(5),
            ));
        }
        std::thread::sleep(Duration::from_millis(1));
    }
}

impl Drop for BackupWalPinGuard {
    fn drop(&mut self) {
        self.coord.unregister_backup_pin(self.pin_id);
    }
}

struct GateReopenGuard<'a> {
    coord: &'a SqliteWalCoordinator,
    closed_at: Instant,
}

impl Drop for GateReopenGuard<'_> {
    fn drop(&mut self) {
        self.coord.reopen_reader_gate();
        let dwell = self.closed_at.elapsed();
        self.coord.counters.max_reset_reader_gate_ns.fetch_max(
            u64::try_from(dwell.as_nanos()).unwrap_or(u64::MAX),
            Ordering::Relaxed,
        );
        if dwell > self.coord.wal_reset_cycle_deadline {
            self.coord
                .counters
                .reset_gate_overruns
                .fetch_add(1, Ordering::Relaxed);
        }
    }
}

pub(crate) struct ReaderGateGuard {
    coord: Arc<SqliteWalCoordinator>,
    reader_id: u64,
    completed_cleanly: bool,
    counted_timeout: bool,
}

impl ReaderGateGuard {
    pub fn mark_timeout(&mut self) {
        if !self.counted_timeout {
            self.counted_timeout = true;
            self.coord
                .counters
                .timed_out_reads
                .fetch_add(1, Ordering::Relaxed);
        }
    }

    pub fn finish_cleanly(mut self) {
        self.completed_cleanly = true;
        self.coord.release_reader_slot(self.reader_id);
    }
}

impl Drop for ReaderGateGuard {
    fn drop(&mut self) {
        if !self.completed_cleanly {
            if !self.counted_timeout {
                self.coord
                    .counters
                    .cancelled_or_dropped_reads
                    .fetch_add(1, Ordering::Relaxed);
            }
            self.coord.release_reader_slot(self.reader_id);
        }
    }
}

pub(crate) struct ActiveSqliteSnapshotGuard {
    slot: Option<ReaderGateGuard>,
    interrupt_flag: Arc<AtomicBool>,
    pooled: Option<PoolConnection<Sqlite>>,
}

impl ActiveSqliteSnapshotGuard {
    pub(crate) fn conn_mut(&mut self) -> &mut SqliteConnection {
        self.pooled
            .as_mut()
            .expect("pooled connection present while active")
    }

    pub(crate) fn mark_timeout(&mut self) {
        self.slot
            .as_mut()
            .expect("active reader slot")
            .mark_timeout();
    }

    pub(crate) async fn finish_cleanly(mut self) {
        if let Some(pooled) = self.pooled.as_mut()
            && let Ok(mut locked) = pooled.lock_handle().await
        {
            locked.remove_progress_handler();
        }
        let slot = self.slot.take().expect("active reader slot");
        {
            // SQLx schedules pool return on the current runtime.
            let _owner = slot.coord.storage_executor.enter();
            drop(self.pooled.take());
        }
        slot.finish_cleanly();
    }

    /// Rolls back an active read snapshot transaction within `timeout` and
    /// returns the pooled connection cleanly. On timeout, error, or future
    /// cancellation, dropping `self` interrupts SQLite and hands `ROLLBACK +
    /// close + slot release` to `storage_executor`.
    pub(crate) async fn rollback_and_finish_cleanly(mut self, timeout: Duration) {
        let rolled_back = matches!(
            tokio::time::timeout(timeout, sqlx::raw_sql("ROLLBACK").execute(self.conn_mut()),)
                .await,
            Ok(Ok(_))
        );
        if rolled_back {
            self.finish_cleanly().await;
        }
    }
}

impl Drop for ActiveSqliteSnapshotGuard {
    fn drop(&mut self) {
        let Some(slot) = self.slot.take() else { return };
        self.interrupt_flag.store(true, Ordering::SeqCst);
        if let Some(mut pooled) = self.pooled.take() {
            // The storage executor outlives request runtimes. Keep admission until
            // the worker closes the interrupted snapshot and discard the connection.
            let coord = Arc::clone(&slot.coord);
            let _owner = coord.storage_executor.enter();
            // Keep the pool permit until close, including during store shutdown.
            pooled.close_on_drop();
            let cleanup = coord.storage_executor.spawn(async move {
                let _ = sqlx::query("ROLLBACK").execute(&mut *pooled).await;
                let _ = pooled.close().await;
                drop(slot);
            });
            coord.register_detached_cleanup(cleanup);
        }
    }
}

pub(crate) async fn read_cancelled(budget: Option<&CallBudget>) -> PortError {
    match budget {
        Some(budget) => budget.cancellation.cancelled().await,
        None => std::future::pending().await,
    }
    cancelled_not_committed("sqlite_read_cancelled", "ordinary SQLite read cancelled")
}

/// The owner calls this with both writer and reader admission closed and all
/// other connections drained. A successful SQLite TRUNCATE reports zero frames.
pub(crate) async fn truncate_drained_wal(writer: &mut SqliteConnection) -> Result<(), PortError> {
    let checkpoint_error = |error: sqlx::Error| {
        internal_not_committed("canonical_shutdown_wal_checkpoint", error.to_string())
    };
    sqlx::query("PRAGMA busy_timeout = 250")
        .execute(&mut *writer)
        .await
        .map_err(checkpoint_error)?;
    let status: (i64, i64, i64) = sqlx::query_as("PRAGMA main.wal_checkpoint(TRUNCATE)")
        .fetch_one(writer)
        .await
        .map_err(checkpoint_error)?;
    if status != (0, 0, 0) {
        return Err(internal_not_committed(
            "canonical_shutdown_wal_incomplete",
            format!("final WAL checkpoint did not truncate: {status:?}"),
        ));
    }
    Ok(())
}

pub fn sqlite_wal_path_for(db_path: &Path) -> PathBuf {
    let mut s = db_path.as_os_str().to_os_string();
    s.push("-wal");
    PathBuf::from(s)
}

#[cfg(feature = "test-support")]
impl crate::CanonicalStore {
    /// Observes connection-local settings on the handle used for SQLite batch commits.
    pub async fn sqlite_writer_pragmas_for_bench(&self) -> Result<(i64, i64), PortError> {
        let SqlDriverState::Sqlite { writer, .. } = &self.inner.sql else {
            return Err(internal_not_committed(
                "wal_pragmas",
                "SQLite writer required",
            ));
        };
        let mut guard = writer.lock().await;
        let conn = guard
            .as_mut()
            .ok_or_else(|| internal_not_committed("wal_pragmas", "SQLite writer closed"))?;
        sqlx::query_as::<_, (i64, i64)>(
            "SELECT synchronous, journal_size_limit FROM pragma_synchronous, pragma_journal_size_limit",
        )
        .fetch_one(&mut *conn)
        .await
        .map_err(|err| internal_not_committed("wal_pragmas", err.to_string()))
    }
}

impl SqliteWalCoordinator {
    pub(crate) fn start(
        inner: &Arc<CanonicalInner>,
        db_path: &Path,
        read_deadline: Duration,
        passive_checkpoint_interval: Duration,
        wal_soft_watermark_bytes: u64,
        wal_high_watermark_bytes: u64,
        wal_reset_cycle_deadline: Duration,
    ) -> Arc<Self> {
        let wal_path = sqlite_wal_path_for(db_path);
        let initial_wal_bytes = fs::metadata(&wal_path).map(|m| m.len()).unwrap_or(0);
        let page_size_bytes = {
            use std::io::Read;
            let mut hdr = [0u8; 18];
            match fs::File::open(db_path).and_then(|mut f| f.read_exact(&mut hdr)) {
                Ok(()) => match u16::from_be_bytes([hdr[16], hdr[17]]) {
                    1 => 65_536u64,
                    ps if ps >= 512 && ps.is_power_of_two() => u64::from(ps),
                    _ => 4_096u64,
                },
                Err(_) => 4_096u64,
            }
        };
        let wal_frame_bytes = page_size_bytes + 24;

        let coord = Arc::new(Self {
            started_at: Instant::now(),
            db_path: db_path.to_path_buf(),
            wal_path,
            wal_frame_bytes,
            read_deadline: read_deadline.max(Duration::from_millis(1)),
            passive_checkpoint_interval: passive_checkpoint_interval.max(Duration::from_millis(2)),
            wal_soft_watermark_bytes: wal_soft_watermark_bytes.max(4096),
            wal_high_watermark_bytes: wal_high_watermark_bytes
                .max(wal_soft_watermark_bytes.max(4096)),
            wal_reset_cycle_deadline: wal_reset_cycle_deadline.max(Duration::from_millis(10)),
            gate: StdMutex::new(ReaderGateState {
                open: true,
                shutting_down: false,
                next_reader_id: 1,
                next_backup_id: 1,
                active_readers: BTreeMap::new(),
                active_backups: BTreeMap::new(),
                last_backup_abort_reason: None,
            }),
            gate_open_notify: Notify::new(),
            drained_notify: Notify::new(),
            counters: WalAtomicCounters {
                wal_bytes: AtomicU64::new(initial_wal_bytes),
                ..WalAtomicCounters::default()
            },
            maintenance_lock: Arc::new(Mutex::new(())),
            passive_conn: Mutex::new(None),
            #[cfg(test)]
            checkpoint_pause: StdMutex::new(None),
            bg_stop: AtomicBool::new(false),
            bg_wake: Notify::new(),
            bg_task: Mutex::new(None),
            storage_executor: inner.backup_executor.clone(),
            detached_cleanups: StdMutex::new(Vec::new()),
        });

        let inner_weak = Arc::downgrade(inner);
        let coord_cl = Arc::clone(&coord);
        let handle = tokio::spawn(async move {
            run_background_wal_loop(inner_weak, coord_cl).await;
        });
        if let Ok(mut slot) = coord.bg_task.try_lock() {
            *slot = Some(handle);
        }

        coord
    }

    pub fn observe_wal_file_bytes(&self) -> u64 {
        let bytes = fs::metadata(&self.wal_path).map(|m| m.len()).unwrap_or(0);
        self.counters.wal_bytes.store(bytes, Ordering::Relaxed);
        bytes
    }

    fn now_elapsed_ns(&self) -> u64 {
        u64::try_from(self.started_at.elapsed().as_nanos()).unwrap_or(u64::MAX)
    }

    pub fn note_writer_commit(&self) {
        self.counters
            .last_commit_elapsed_ns
            .store(self.now_elapsed_ns(), Ordering::Relaxed);
        self.counters
            .commits_since_passive
            .fetch_add(1, Ordering::Release);
        self.counters
            .commits_since_reset
            .fetch_add(1, Ordering::Release);
    }

    // Admission can wait for a configured reset cycle. Once a snapshot starts,
    // both SQLx and native readers use the ordinary transaction ceiling.
    pub(crate) fn read_deadline(&self) -> Duration {
        self.read_deadline.min(Duration::from_millis(249))
    }

    pub fn record_busy_if_any(&self, err_msg: &str) {
        let lower = err_msg.to_ascii_lowercase();
        if lower.contains("database is locked") || lower.contains("sqlite_busy") {
            self.counters
                .leaked_sqlite_busy_errors
                .fetch_add(1, Ordering::Relaxed);
        }
    }

    pub fn telemetry(&self) -> WalTelemetrySnapshot {
        let wal_bytes = self.observe_wal_file_bytes();
        let now = Instant::now();
        let (active_readers, active_backups, oldest_reader_age_ns, last_backup_abort_reason) = {
            let st = self.gate.lock().expect("wal gate mutex");
            let oldest = st
                .active_readers
                .values()
                .map(|started| {
                    u64::try_from(now.duration_since(*started).as_nanos()).unwrap_or(u64::MAX)
                })
                .max()
                .unwrap_or(0);
            (
                st.active_readers.len(),
                st.active_backups.len(),
                oldest,
                st.last_backup_abort_reason.clone(),
            )
        };

        WalTelemetrySnapshot {
            wal_bytes,
            log_frames: self.counters.log_frames.load(Ordering::Relaxed),
            checkpointed_frames: self.counters.checkpointed_frames.load(Ordering::Relaxed),
            active_readers,
            active_backups,
            oldest_reader_age_ns,
            total_admission_wait_ns: self
                .counters
                .total_admission_wait_ns
                .load(Ordering::Relaxed),
            passive_checkpoints: self.counters.passive_checkpoints.load(Ordering::Relaxed),
            reset_attempts: self.counters.reset_attempts.load(Ordering::Relaxed),
            reset_successes: self.counters.reset_successes.load(Ordering::Relaxed),
            max_reset_reader_gate_ns: self
                .counters
                .max_reset_reader_gate_ns
                .load(Ordering::Relaxed),
            reset_gate_overruns: self.counters.reset_gate_overruns.load(Ordering::Relaxed),
            timed_out_reads: self.counters.timed_out_reads.load(Ordering::Relaxed),
            cancelled_or_dropped_reads: self
                .counters
                .cancelled_or_dropped_reads
                .load(Ordering::Relaxed),
            leaked_sqlite_busy_errors: self
                .counters
                .leaked_sqlite_busy_errors
                .load(Ordering::Relaxed),
            backup_aborts: self.counters.backup_aborts.load(Ordering::Relaxed),
            last_backup_abort_reason,
        }
    }

    #[allow(dead_code)]
    pub(crate) fn register_backup_pin(
        self: &Arc<Self>,
        max_pinned_wal_bytes: u64,
    ) -> BackupWalPinGuard {
        let baseline_frames = Arc::new(OnceLock::new());
        let abort_flag = Arc::new(AtomicBool::new(false));
        let abort_notify = Arc::new(Notify::new());

        let pin_id = {
            let mut st = self.gate.lock().expect("wal gate mutex");
            let id = st.next_backup_id;
            st.next_backup_id += 1;
            st.active_backups.insert(
                id,
                ActiveBackupPin {
                    baseline_frames: Arc::clone(&baseline_frames),
                    max_pinned_wal_bytes,
                    abort_flag: Arc::clone(&abort_flag),
                    abort_notify: Arc::clone(&abort_notify),
                },
            );
            id
        };

        BackupWalPinGuard {
            coord: Arc::clone(self),
            pin_id,
            baseline_frames,
            abort_flag,
            abort_notify,
        }
    }

    #[allow(dead_code)]
    fn unregister_backup_pin(&self, pin_id: u64) {
        let empty = {
            let mut st = self.gate.lock().expect("wal gate mutex");
            st.active_backups.remove(&pin_id);
            st.active_backups.is_empty()
        };
        if empty {
            self.drained_notify.notify_waiters();
            self.bg_wake.notify_one();
        }
    }

    fn release_reader_slot(&self, reader_id: u64) {
        let should_notify = {
            let mut st = self.gate.lock().expect("wal gate mutex");
            st.active_readers.remove(&reader_id);
            st.active_readers.is_empty() && (!st.open || st.shutting_down)
        };
        if should_notify {
            self.drained_notify.notify_waiters();
        }
    }

    fn register_detached_cleanup(&self, handle: JoinHandle<()>) {
        let mut list = self.detached_cleanups.lock().expect("cleanups mutex");
        list.retain(|h| !h.is_finished());
        list.push(handle);
    }

    fn close_reader_gate(&self) {
        let mut st = self.gate.lock().expect("wal gate mutex");
        st.open = false;
    }

    fn reopen_reader_gate(&self) {
        {
            let mut st = self.gate.lock().expect("wal gate mutex");
            st.open = true;
        }
        self.gate_open_notify.notify_waiters();
    }

    fn gate_deadline(
        &self,
        now: tokio::time::Instant,
        budget: Option<&CallBudget>,
    ) -> Result<tokio::time::Instant, PortError> {
        let remaining = budget.map_or_else(
            || {
                self.wal_reset_cycle_deadline
                    .saturating_add(self.read_deadline)
            },
            |caller| caller.remaining,
        );
        if remaining.is_zero() {
            return Err(deadline_not_committed(
                "sqlite_read_zero_budget",
                "read call budget expired before admission",
            ));
        }
        Ok(crate::runtime::deadline_after(now, remaining))
    }

    fn checkout_deadline(
        &self,
        budget: Option<&CallBudget>,
        gate_deadline: tokio::time::Instant,
    ) -> tokio::time::Instant {
        match budget {
            Some(_) => gate_deadline,
            None => tokio::time::Instant::now()
                .checked_add(self.read_deadline)
                .map_or(gate_deadline, |read| gate_deadline.min(read)),
        }
    }

    /// Admits either SQLite reader through the WAL gate under the caller deadline.
    pub(crate) async fn acquire_reader_gate_slot(
        self: &Arc<Self>,
        budget: Option<&CallBudget>,
    ) -> Result<(ReaderGateGuard, tokio::time::Instant), PortError> {
        if budget.is_some_and(|b| b.cancellation.is_cancelled()) {
            return Err(cancelled_not_committed(
                "sqlite_read_cancelled_pre_admission",
                "read cancelled before admission",
            ));
        }
        let start_wait = Instant::now();
        let caller_deadline_tokio = self.gate_deadline(tokio::time::Instant::now(), budget)?;

        // Fast path: 99.99% of the time `st.open == true`; avoid allocating/enabling `Notify` waiter!
        let fast_id = {
            let mut st = self.gate.lock().expect("wal gate mutex");
            if st.shutting_down {
                return Err(unavailable_retryable(
                    "sqlite_wal_shutting_down",
                    "SQLite WAL coordinator is shutting down",
                    Duration::from_millis(50),
                ));
            }
            if st.open {
                let id = st.next_reader_id;
                st.next_reader_id += 1;
                st.active_readers.insert(id, start_wait);
                Some(id)
            } else {
                None
            }
        };

        let reader_id = match fast_id {
            Some(id) => id,
            None => loop {
                let notified = self.gate_open_notify.notified();
                tokio::pin!(notified);
                notified.as_mut().enable();

                {
                    let mut st = self.gate.lock().expect("wal gate mutex");
                    if st.shutting_down {
                        return Err(unavailable_retryable(
                            "sqlite_wal_shutting_down",
                            "SQLite WAL coordinator is shutting down",
                            Duration::from_millis(50),
                        ));
                    }
                    if st.open {
                        let id = st.next_reader_id;
                        st.next_reader_id += 1;
                        st.active_readers.insert(id, Instant::now());
                        break id;
                    }
                }

                if budget.is_some_and(|b| b.cancellation.is_cancelled()) {
                    return Err(cancelled_not_committed(
                        "sqlite_read_cancelled_waiting_gate",
                        "read cancelled while waiting for WAL reset gate",
                    ));
                }
                if tokio::time::Instant::now() >= caller_deadline_tokio {
                    self.counters
                        .timed_out_reads
                        .fetch_add(1, Ordering::Relaxed);
                    return Err(deadline_not_committed(
                        "sqlite_read_gate_deadline",
                        "read deadline exceeded while waiting for WAL reset gate",
                    ));
                }

                tokio::select! {
                    biased;
                    error = read_cancelled(budget) => return Err(error),
                    _ = notified => {}
                    _ = tokio::time::sleep_until(caller_deadline_tokio) => {
                        self.counters.timed_out_reads.fetch_add(1, Ordering::Relaxed);
                        return Err(deadline_not_committed(
                            "sqlite_read_gate_deadline",
                            "read deadline exceeded while waiting for WAL reset gate",
                        ));
                    }
                }
            },
        };

        let caller_deadline_tokio = self.checkout_deadline(budget, caller_deadline_tokio);
        let waited_ns = u64::try_from(start_wait.elapsed().as_nanos()).unwrap_or(u64::MAX);
        self.counters
            .total_admission_wait_ns
            .fetch_add(waited_ns, Ordering::Relaxed);

        Ok((
            ReaderGateGuard {
                coord: Arc::clone(self),
                reader_id,
                completed_cleanly: false,
                counted_timeout: false,
            },
            caller_deadline_tokio,
        ))
    }

    /// Opens a WAL-gate-admitted SQLite `BEGIN DEFERRED` snapshot protected by
    /// `sqlite3_progress_handler` (bound to `interrupt_flag`, `budget.cancellation`,
    /// `extra_cancel`, and `min(caller_deadline, gate_deadline, now + read_deadline)`)
    /// and detached cleanup on `storage_executor` if dropped without clean rollback.
    pub(crate) async fn open_snapshot_guard(
        self: &Arc<Self>,
        read_pool: &sqlx::SqlitePool,
        budget: &CallBudget,
        extra_cancel: &notarium_core::ports::Cancellation,
        caller_deadline: tokio::time::Instant,
    ) -> Result<(ActiveSqliteSnapshotGuard, tokio::time::Instant), PortError> {
        let (slot, gate_deadline) = self.acquire_reader_gate_slot(Some(budget)).await?;
        let effective_caller = caller_deadline.min(gate_deadline);
        let interrupt_flag = Arc::new(AtomicBool::new(false));
        let mut snap_guard = ActiveSqliteSnapshotGuard {
            slot: Some(slot),
            interrupt_flag: Arc::clone(&interrupt_flag),
            pooled: None,
        };

        let pooled = tokio::select! {
            biased;
            _ = extra_cancel.cancelled() => {
                return Err(cancelled_not_committed(
                    "sqlite_snapshot_cancelled",
                    "SQLite snapshot cancelled while acquiring connection",
                ));
            }
            error = read_cancelled(Some(budget)) => return Err(error),
            res = read_pool.acquire() => match res {
                Ok(conn) => conn,
                Err(err) => {
                    self.record_busy_if_any(&err.to_string());
                    return Err(unavailable_retryable(
                        "sqlite_acquire_snapshot",
                        err.to_string(),
                        Duration::from_millis(25),
                    ));
                }
            },
            _ = tokio::time::sleep_until(effective_caller) => {
                snap_guard.mark_timeout();
                return Err(deadline_not_committed(
                    "sqlite_acquire_snapshot_deadline",
                    "deadline exceeded acquiring SQLite snapshot connection",
                ));
            }
        };

        let now_tokio = tokio::time::Instant::now();
        if effective_caller <= now_tokio {
            snap_guard.pooled = Some(pooled);
            snap_guard.mark_timeout();
            return Err(deadline_not_committed(
                "sqlite_snapshot_budget_exhausted",
                "snapshot budget exhausted after pool acquire",
            ));
        }

        let snapshot_deadline_tokio = now_tokio
            .checked_add(self.read_deadline())
            .map_or(effective_caller, |read| read.min(effective_caller));
        let snapshot_deadline_std = snapshot_deadline_tokio.into_std();

        snap_guard.pooled = Some(pooled);
        {
            let mut locked = snap_guard
                .conn_mut()
                .lock_handle()
                .await
                .map_err(|err| internal_not_committed("sqlite_lock_handle", err.to_string()))?;
            let flag_cl = Arc::clone(&interrupt_flag);
            let budget_cancel = budget.cancellation.clone();
            let extra_cancel_cl = extra_cancel.clone();
            locked.set_progress_handler(128, move || {
                if flag_cl.load(Ordering::Relaxed)
                    || budget_cancel.is_cancelled()
                    || extra_cancel_cl.is_cancelled()
                {
                    return false;
                }
                Instant::now() < snapshot_deadline_std
            });
        }

        let begin_res = {
            let conn = snap_guard.conn_mut();
            tokio::select! {
                biased;
                _ = extra_cancel.cancelled() => Err(cancelled_not_committed(
                    "sqlite_snapshot_cancelled",
                    "SQLite snapshot cancelled during BEGIN DEFERRED",
                )),
                error = read_cancelled(Some(budget)) => Err(error),
                res = sqlx::raw_sql("BEGIN DEFERRED").execute(conn) => res
                    .map(|_| ())
                    .map_err(|err| internal_not_committed("egress_begin", err.to_string())),
                _ = tokio::time::sleep_until(snapshot_deadline_tokio) => {
                    interrupt_flag.store(true, Ordering::SeqCst);
                    snap_guard.mark_timeout();
                    Err(deadline_not_committed(
                        "sqlite_snapshot_begin_deadline",
                        "SQLite snapshot BEGIN DEFERRED exceeded deadline",
                    ))
                }
            }
        };
        if let Err(err) = begin_res {
            if extra_cancel.is_cancelled() || budget.cancellation.is_cancelled() {
                return Err(cancelled_not_committed(
                    "sqlite_snapshot_cancelled",
                    "SQLite snapshot cancelled during BEGIN DEFERRED",
                ));
            }
            if Instant::now() >= snapshot_deadline_std
                || matches!(err, PortError::DeadlineExceeded(_))
            {
                snap_guard.mark_timeout();
                return Err(deadline_not_committed(
                    "sqlite_snapshot_begin_deadline",
                    "SQLite snapshot BEGIN DEFERRED exceeded deadline",
                ));
            }
            self.record_busy_if_any(&format!("{err:?}"));
            return Err(err);
        }

        Ok((snap_guard, snapshot_deadline_tokio))
    }

    /// Executes an ordinary short-lived read transaction with reader-gate admission,
    /// `<250 ms` monotonic SQLite progress-handler deadline, and connection discard on cancel or drop.
    pub(crate) async fn with_ordinary_read_tx<F, T>(
        self: &Arc<Self>,
        read_pool: &sqlx::SqlitePool,
        budget: Option<&CallBudget>,
        op: F,
    ) -> Result<T, PortError>
    where
        F: for<'c> FnOnce(&'c mut BackendConn<'_>) -> BoxFuture<'c, Result<T, PortError>>,
    {
        let (slot, caller_deadline_tokio) = self.acquire_reader_gate_slot(budget).await?;
        let interrupt_flag = Arc::new(AtomicBool::new(false));
        let mut snap_guard = ActiveSqliteSnapshotGuard {
            slot: Some(slot),
            interrupt_flag: Arc::clone(&interrupt_flag),
            pooled: None,
        };

        // 2. Acquire read-only connection bounded by remaining caller budget.
        let pooled = tokio::select! {
            biased;
            error = read_cancelled(budget) => return Err(error),
            res = read_pool.acquire() => match res {
                Ok(conn) => conn,
                Err(err) => {
                    self.record_busy_if_any(&err.to_string());
                    return Err(unavailable_retryable(
                        "sqlite_acquire_read",
                        err.to_string(),
                        Duration::from_millis(25),
                    ));
                }
            },
            _ = tokio::time::sleep_until(caller_deadline_tokio) => {
                snap_guard.mark_timeout();
                return Err(deadline_not_committed(
                    "sqlite_acquire_read_deadline",
                    "deadline exceeded acquiring SQLite read connection",
                ));
            }
        };

        // 3. Enforce monotonic `<250 ms` snapshot deadline (`min(remaining_caller, read_deadline)`).
        let now_tokio = tokio::time::Instant::now();
        let remaining_after_acquire = caller_deadline_tokio.saturating_duration_since(now_tokio);
        if remaining_after_acquire.is_zero() {
            snap_guard.pooled = Some(pooled);
            snap_guard.mark_timeout();
            return Err(deadline_not_committed(
                "sqlite_read_budget_exhausted",
                "read budget exhausted after pool acquire",
            ));
        }

        let tx_deadline_tokio = now_tokio
            .checked_add(self.read_deadline())
            .map_or(caller_deadline_tokio, |read| {
                read.min(caller_deadline_tokio)
            });
        let tx_deadline_std = tx_deadline_tokio.into_std();

        snap_guard.pooled = Some(pooled);
        {
            let mut locked = snap_guard
                .conn_mut()
                .lock_handle()
                .await
                .map_err(|err| internal_not_committed("sqlite_lock_handle", err.to_string()))?;
            let flag_cl = Arc::clone(&interrupt_flag);
            let cancel_opt = budget.map(|b| b.cancellation.clone());
            // Returning `true` continues execution; returning `false` interrupts SQLite VM immediately!
            locked.set_progress_handler(128, move || {
                if flag_cl.load(Ordering::Relaxed) {
                    return false;
                }
                if let Some(c) = &cancel_opt
                    && c.is_cancelled()
                {
                    return false;
                }
                Instant::now() < tx_deadline_std
            });
        }

        // 4. Execute `BEGIN DEFERRED` + read body + `COMMIT`, racing against `tx_deadline_tokio`.
        let body_res: Result<T, PortError> = {
            let conn = snap_guard.conn_mut();
            let mut backend = BackendConn::Sqlite(conn);
            let fut = async {
                backend.begin_read(None).await?;
                let out = op(&mut backend).await?;
                backend.commit_read().await?;
                Ok(out)
            };
            tokio::select! {
                biased;
                error = read_cancelled(budget) => Err(error),
                res = fut => res,
                _ = tokio::time::sleep_until(tx_deadline_tokio) => {
                    interrupt_flag.store(true, Ordering::SeqCst);
                    snap_guard.mark_timeout();
                    Err(deadline_not_committed(
                        "sqlite_read_tx_deadline",
                        "ordinary SQLite read transaction exceeded monotonic deadline",
                    ))
                }
            }
        };

        match body_res {
            Ok(value) => {
                snap_guard.finish_cleanly().await;
                Ok(value)
            }
            Err(err) => {
                if budget.is_some_and(|b| b.cancellation.is_cancelled()) {
                    return Err(cancelled_not_committed(
                        "sqlite_read_cancelled",
                        "ordinary SQLite read cancelled",
                    ));
                }
                if Instant::now() >= tx_deadline_std {
                    snap_guard.mark_timeout();
                    return Err(deadline_not_committed(
                        "sqlite_read_interrupted_deadline",
                        "ordinary SQLite read interrupted at deadline",
                    ));
                }
                self.record_busy_if_any(&format!("{err:?}"));
                // The storage executor closes the interrupted connection.
                Err(err)
            }
        }
    }

    /// Runs one maintenance tick (`PASSIVE` checkpoint + conditional bounded `TRUNCATE` reset).
    pub(crate) async fn run_maintenance_tick(
        &self,
        inner: &Arc<CanonicalInner>,
        force_reset: bool,
    ) {
        let _maint_guard = self.maintenance_lock.lock().await;
        self.maintain_locked(inner, force_reset).await;
    }

    pub(crate) async fn run_requested_tick(
        self: &Arc<Self>,
        inner: &Arc<CanonicalInner>,
        force_reset: bool,
    ) {
        // Waiting callers own no work. After admission the store owns both the
        // checkpoint and its mutex, including when the caller stops waiting.
        let guard = Arc::clone(&self.maintenance_lock).lock_owned().await;
        let coord = Arc::clone(self);
        let inner = Arc::clone(inner);
        let job = self.storage_executor.spawn(async move {
            let _guard = guard;
            coord.maintain_locked(&inner, force_reset).await;
        });
        if let Err(error) = job.await {
            tracing::error!(?error, "SQLite maintenance task did not finish");
        }
    }

    async fn maintain_locked(&self, inner: &Arc<CanonicalInner>, force_reset: bool) {
        if self.bg_stop.load(Ordering::SeqCst) || inner.shutting_down.load(Ordering::SeqCst) {
            return;
        }

        let disk_wal_bytes = self.observe_wal_file_bytes();

        // 1. Check active backup WAL budgets first: if any backup exceeded `max_pinned_wal_bytes`,
        // signal abort and wait for it to close before resetting WAL!
        let has_pins = !self
            .gate
            .lock()
            .expect("wal gate mutex")
            .active_backups
            .is_empty();
        let observed = if has_pins {
            self.checkpoint_status("PRAGMA main.wal_checkpoint(NOOP)")
                .await
        } else {
            None
        };
        let mut aborted_any_backup = false;
        if let Some((0, log, backfilled)) = observed
            && log >= 0
            && backfilled >= 0
        {
            let mut st = self.gate.lock().expect("wal gate mutex");
            for pin in st.active_backups.values() {
                let Some(floor) = pin.baseline_frames.get() else {
                    continue;
                };
                let pinned = (log as u64)
                    .saturating_sub((*floor).max(backfilled as u64))
                    .saturating_mul(self.wal_frame_bytes);
                if pinned > pin.max_pinned_wal_bytes && !pin.abort_flag.swap(true, Ordering::SeqCst)
                {
                    pin.abort_notify.notify_waiters();
                    aborted_any_backup = true;
                }
            }
            if aborted_any_backup {
                st.last_backup_abort_reason = Some(format!(
                    "pinned WAL exceeded backup budget (log_frames={log}, backfilled_frames={backfilled})"
                ));
            }
        }
        if aborted_any_backup {
            self.counters.backup_aborts.fetch_add(1, Ordering::Relaxed);
            // Wait boundedly for aborted backup snapshot(s) to close.
            let wait_backup_deadline = crate::runtime::deadline_after(
                tokio::time::Instant::now(),
                self.wal_reset_cycle_deadline,
            );
            loop {
                let notified = self.drained_notify.notified();
                tokio::pin!(notified);
                notified.as_mut().enable();
                if self
                    .gate
                    .lock()
                    .expect("wal gate mutex")
                    .active_backups
                    .is_empty()
                {
                    break;
                }
                if tokio::time::Instant::now() >= wait_backup_deadline {
                    break;
                }
                tokio::select! {
                    _ = notified => {}
                    _ = tokio::time::sleep_until(wait_backup_deadline) => break,
                }
            }
        }

        let active_backups_empty = self
            .gate
            .lock()
            .expect("wal gate mutex")
            .active_backups
            .is_empty();

        let commits_since_reset = self.counters.commits_since_reset.load(Ordering::Acquire);
        // A RESTART keeps the physical WAL allocation for reuse. Check the live
        // WAL index before using a large file as grounds for closing admission.
        let active_wal_bytes =
            if disk_wal_bytes >= self.wal_soft_watermark_bytes && commits_since_reset > 0 {
                match self
                    .checkpoint_status("PRAGMA main.wal_checkpoint(NOOP)")
                    .await
                {
                    Some((0, frames, _)) => u64::try_from(frames)
                        .ok()
                        .map(|frames| frames.saturating_mul(self.wal_frame_bytes)),
                    _ => None,
                }
            } else {
                Some(disk_wal_bytes)
            };
        let threshold_hit = commits_since_reset > 0
            && active_wal_bytes.is_some_and(|bytes| bytes >= self.wal_high_watermark_bytes);

        if active_backups_empty && (force_reset || threshold_hit) {
            self.run_bounded_wal_reset(inner, force_reset).await;
            return;
        }

        // 2. Otherwise run concurrent `PASSIVE` checkpoint during quiet ticks (or small test watermarks)
        // without issuing mid-burst `fsync(canonical.sqlite)` storms against active batch writes.
        let commits_pending = self.counters.commits_since_passive.load(Ordering::Acquire);
        let quiet_ns = self
            .now_elapsed_ns()
            .saturating_sub(self.counters.last_commit_elapsed_ns.load(Ordering::Relaxed));
        let writer_idle = quiet_ns >= 250_000_000
            && inner
                .writer_coord
                .get()
                .is_none_or(|w| !w.has_active_sqlite_ops());
        let unckpt_frames = self
            .counters
            .log_frames
            .load(Ordering::Relaxed)
            .saturating_sub(self.counters.checkpointed_frames.load(Ordering::Relaxed));
        let should_run_passive = (self.wal_soft_watermark_bytes <= 1024 * 1024
            && disk_wal_bytes >= 4096
            && commits_pending > 0)
            || (writer_idle && (commits_pending > 0 || unckpt_frames > 0) && disk_wal_bytes > 0);
        let passive_res = if should_run_passive {
            self.run_passive_checkpoint(disk_wal_bytes, false).await
        } else {
            None
        };
        if !active_backups_empty {
            return;
        }

        let passive_busy = match passive_res {
            Some((busy, _, _)) => busy != 0,
            None => false,
        };

        let needs_soft_reset = commits_since_reset > 0
            && active_wal_bytes.is_some_and(|bytes| bytes >= self.wal_soft_watermark_bytes)
            && (passive_busy || writer_idle);

        if needs_soft_reset {
            self.run_bounded_wal_reset(inner, false).await;
        }
    }

    async fn run_passive_checkpoint(
        &self,
        pre_wal_bytes: u64,
        force: bool,
    ) -> Option<(i64, i64, i64)> {
        if !force
            && self.counters.commits_since_passive.load(Ordering::Acquire) == 0
            && self.counters.last_passive_wal_bytes.load(Ordering::Relaxed) == pre_wal_bytes
            && self.counters.checkpointed_frames.load(Ordering::Relaxed)
                >= self.counters.log_frames.load(Ordering::Relaxed)
        {
            return None;
        }

        self.counters
            .commits_since_passive
            .store(0, Ordering::Release);
        let (busy, log_frames, ckpt_frames) = self
            .checkpoint_status("PRAGMA main.wal_checkpoint(PASSIVE)")
            .await?;
        self.counters
            .passive_checkpoints
            .fetch_add(1, Ordering::Relaxed);
        self.counters
            .last_passive_wal_bytes
            .store(pre_wal_bytes, Ordering::Relaxed);
        self.counters.log_frames.store(
            u64::try_from(log_frames.max(0)).unwrap_or(0),
            Ordering::Relaxed,
        );
        self.counters.checkpointed_frames.store(
            u64::try_from(ckpt_frames.max(0)).unwrap_or(0),
            Ordering::Relaxed,
        );
        Some((busy, log_frames, ckpt_frames))
    }

    async fn checkpoint_status(&self, pragma: &'static str) -> Option<(i64, i64, i64)> {
        let conn = {
            let mut slot = self.passive_conn.lock().await;
            match slot.take() {
                Some(c) => c,
                None => {
                    match crate::dialect::sqlite::open_rusqlite_checkpoint_connection(&self.db_path)
                    {
                        Ok(c) => c,
                        Err(_) => return None,
                    }
                }
            }
        };

        let ckpt_join = tokio::task::spawn_blocking(move || {
            let res = conn.query_row(pragma, [], |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, i64>(1)?,
                    row.get::<_, i64>(2)?,
                ))
            });
            (conn, res)
        })
        .await;

        let Ok((conn, ckpt_res)) = ckpt_join else {
            return None;
        };
        *self.passive_conn.lock().await = Some(conn);

        ckpt_res.ok()
    }

    async fn checkpoint_writer(
        &self,
        conn: &mut sqlx::SqliteConnection,
        ckpt_sql: &'static str,
        rem_ms: u64,
        target_journal_limit: i64,
    ) -> Option<(i64, i64, i64)> {
        #[cfg(test)]
        let pause = self
            .checkpoint_pause
            .lock()
            .expect("checkpoint test pause")
            .take();
        let _ = sqlx::query(sqlx::AssertSqlSafe(format!(
            "PRAGMA busy_timeout = {rem_ms}"
        )))
        .execute(&mut *conn)
        .await;
        let _ = sqlx::query(sqlx::AssertSqlSafe(format!(
            "PRAGMA journal_size_limit = {target_journal_limit}"
        )))
        .execute(&mut *conn)
        .await;
        // SQLite's busy timeout limits lock waits. The OS can take longer
        // to flush dirty pages, and the connection remains owned until it returns.
        #[cfg(test)]
        if let Some(pause) = pause {
            let _ = pause.started.send(());
            let _ = tokio::task::spawn_blocking(move || {
                let _ = pause.release.recv_timeout(Duration::from_secs(5));
            })
            .await;
        }
        let trunc_res = sqlx::query(ckpt_sql).fetch_one(&mut *conn).await;
        let _ = sqlx::query("PRAGMA busy_timeout = 5000")
            .execute(&mut *conn)
            .await;
        match trunc_res {
            Ok(row) => Some((
                row.get::<i64, _>(0),
                row.get::<i64, _>(1),
                row.get::<i64, _>(2),
            )),
            Err(err) => {
                self.record_busy_if_any(&err.to_string());
                None
            }
        }
    }

    async fn run_bounded_wal_reset(&self, inner: &Arc<CanonicalInner>, force_truncate: bool) {
        let Some(writer_coord) = inner.writer_coord.get() else {
            return;
        };
        let SqlDriverState::Sqlite { writer, .. } = &inner.sql else {
            return;
        };

        // Pre-backfill uncheckpointed WAL frames concurrently in up to 3 converging `PASSIVE` passes
        // BEFORE closing the reader gate or acquiring the exclusive writer safe point so `WriteBatchActor`
        // keeps committing during the bulk copy and the exclusive `RESTART`/`TRUNCATE` pause only flushes <= ~3 MiB!
        for _ in 0..3 {
            let pre_bytes = self.observe_wal_file_bytes();
            let Some((busy, log_f, ckpt_f)) = self.run_passive_checkpoint(pre_bytes, true).await
            else {
                break;
            };
            let live_frames = u64::try_from(log_f.max(0)).unwrap_or(0);
            let ckpt_u64 = u64::try_from(ckpt_f.max(0)).unwrap_or(0);
            if busy == 0 && live_frames.saturating_sub(ckpt_u64) <= 768 {
                break;
            }
        }

        self.counters.reset_attempts.fetch_add(1, Ordering::Relaxed);
        let cycle_deadline = crate::runtime::deadline_after(
            tokio::time::Instant::now(),
            self.wal_reset_cycle_deadline,
        );

        // 1. Acquire writer safe point FIRST (bounded by `cycle_deadline`) while the ordinary
        // reader gate is STILL OPEN. This matches the canonical lock hierarchy
        // (`commit_gate` -> `LiveLifecycleFence` -> `wal.reader_gate`) and prevents an AB-BA
        // deadlock where an in-flight writer holding `commit_gate.read()` needs a short
        // visibility/erasure read transaction via `wal.reader_gate`.
        let Ok(safe_point) =
            tokio::time::timeout_at(cycle_deadline, writer_coord.acquire_safe_point()).await
        else {
            return;
        };

        // 2. Close ordinary reader admission and ensure an RAII guard ALWAYS reopens it
        // BEFORE `safe_point` drops (reverse declaration order).
        self.close_reader_gate();
        let reopen_guard = GateReopenGuard {
            coord: self,
            closed_at: Instant::now(),
        };

        // 3. Wait for active ordinary readers to drain by their monotonic deadlines.
        loop {
            let notified = self.drained_notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();

            let drained = {
                let st = self.gate.lock().expect("wal gate mutex");
                st.active_readers.is_empty() && st.active_backups.is_empty()
            };
            if drained {
                break;
            }
            if tokio::time::Instant::now() >= cycle_deadline {
                return;
            }
            tokio::select! {
                _ = notified => {}
                _ = tokio::time::sleep_until(cycle_deadline) => return,
            }
        }

        // 3. Run bounded `RESTART` (preserving `journal_size_limit = 64MiB` pre-allocated blocks)
        // or `TRUNCATE` (when explicitly forced or using small test watermarks) on writer connection.
        let Ok(mut writer_guard) = tokio::time::timeout_at(cycle_deadline, writer.lock()).await
        else {
            return;
        };

        let use_truncate = force_truncate || self.wal_high_watermark_bytes <= 1024 * 1024;
        let ckpt_sql = if use_truncate {
            "PRAGMA wal_checkpoint(TRUNCATE)"
        } else {
            "PRAGMA wal_checkpoint(RESTART)"
        };
        let quiet_ns = self
            .now_elapsed_ns()
            .saturating_sub(self.counters.last_commit_elapsed_ns.load(Ordering::Relaxed));
        let burst_active =
            !use_truncate && (quiet_ns < 250_000_000 || writer_coord.has_active_sqlite_ops());
        let high_limit_i64 = i64::try_from(self.wal_high_watermark_bytes).unwrap_or(134_217_728);

        if let Some(conn) = writer_guard.as_mut() {
            let remaining = cycle_deadline.saturating_duration_since(tokio::time::Instant::now());
            if remaining.is_zero() {
                return;
            }
            let rem_ms = u64::try_from(remaining.as_millis().clamp(1, 250)).unwrap_or(250);

            let target_journal_limit = if burst_active {
                high_limit_i64.saturating_add(high_limit_i64 / 2)
            } else {
                crate::dialect::sqlite::SQLITE_JOURNAL_SIZE_LIMIT_BYTES
            };
            let checkpoint = self.checkpoint_writer(conn, ckpt_sql, rem_ms, target_journal_limit);
            tokio::pin!(checkpoint);
            // SQLite serializes a late reader with the checkpoint itself. Keep the
            // writer and its safe point until I/O finishes, but bound reader admission.
            let completed = tokio::time::timeout_at(cycle_deadline, &mut checkpoint).await;
            drop(reopen_guard);
            let trunc_tuple = match completed {
                Ok(outcome) => outcome,
                Err(_) => checkpoint.await,
            };

            if let Some((busy, log_frames, ckpt_frames)) = trunc_tuple {
                self.counters.log_frames.store(
                    u64::try_from(log_frames.max(0)).unwrap_or(0),
                    Ordering::Relaxed,
                );
                self.counters.checkpointed_frames.store(
                    u64::try_from(ckpt_frames.max(0)).unwrap_or(0),
                    Ordering::Relaxed,
                );
                if busy == 0 {
                    let post_bytes = self.observe_wal_file_bytes();
                    self.counters.log_frames.store(0, Ordering::Relaxed);
                    self.counters
                        .checkpointed_frames
                        .store(0, Ordering::Relaxed);
                    self.counters
                        .last_passive_wal_bytes
                        .store(post_bytes, Ordering::Relaxed);
                    self.counters
                        .commits_since_reset
                        .store(0, Ordering::Release);
                    self.counters
                        .reset_successes
                        .fetch_add(1, Ordering::Relaxed);
                }
            }
        }

        drop(writer_guard);
        drop(safe_point);

        let _ = self.observe_wal_file_bytes();
    }

    pub async fn shutdown(&self) {
        self.bg_stop.store(true, Ordering::SeqCst);
        {
            let mut st = self.gate.lock().expect("wal gate mutex");
            st.shutting_down = true;
            st.open = true;
        }
        self.gate_open_notify.notify_waiters();
        self.bg_wake.notify_waiters();

        if let Some(handle) = self.bg_task.lock().await.take() {
            let _ = handle.await;
        }

        let _maint = self.maintenance_lock.lock().await;
        if let Some(conn) = self.passive_conn.lock().await.take() {
            let _ = tokio::task::spawn_blocking(move || {
                let _ = conn.close();
            })
            .await;
        }

        let cleanups: Vec<JoinHandle<()>> = {
            let mut list = self.detached_cleanups.lock().expect("cleanups mutex");
            std::mem::take(&mut *list)
        };
        for handle in cleanups {
            let _ = handle.await;
        }
    }
}

async fn run_background_wal_loop(
    inner_weak: std::sync::Weak<CanonicalInner>,
    coord: Arc<SqliteWalCoordinator>,
) {
    let interval = coord.passive_checkpoint_interval;
    loop {
        let wake = coord.bg_wake.notified();
        tokio::pin!(wake);
        wake.as_mut().enable();
        if coord.bg_stop.load(Ordering::SeqCst) {
            break;
        }
        tokio::select! {
            _ = tokio::time::sleep(interval) => {}
            _ = wake => {}
        }
        if coord.bg_stop.load(Ordering::SeqCst) {
            break;
        }
        let Some(inner) = inner_weak.upgrade() else {
            break;
        };
        coord.run_maintenance_tick(&inner, false).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{CanonicalConfig, CanonicalRuntime, SqlBackendConfig};
    use notarium_core::{epoch::DataRoot, ids::InstallationId};

    #[tokio::test]
    async fn sqlite_long_configured_read_interval_bounds_only_ordinary_snapshots() {
        let id = crate::codec::csprng_16().unwrap();
        let path = std::env::temp_dir().join(format!("notarium-read-range-{}", hex::encode(id)));
        let mut config =
            CanonicalConfig::local_default(InstallationId::from_bytes(id), DataRoot::new(&path));
        let SqlBackendConfig::Sqlite { read_deadline, .. } = &mut config.sql else {
            unreachable!();
        };
        *read_deadline = Duration::MAX;
        assert!(matches!(
            CanonicalRuntime::open(config.clone()).await,
            Err(PortError::Domain(notarium_core::DomainError::ValidationFailed { diagnostic }))
                if diagnostic.reason == notarium_core::error::ValidationReason::InvalidRange
        ));
        let SqlBackendConfig::Sqlite { read_deadline, .. } = &mut config.sql else {
            unreachable!();
        };
        *read_deadline = Duration::from_secs(1);
        let (store, runtime) = CanonicalRuntime::open(config).await.unwrap();
        let wal = store.inner.wal_coord.get().unwrap();
        assert_eq!(wal.read_deadline(), Duration::from_millis(249));
        let start = tokio::time::Instant::now();
        assert_eq!(
            wal.gate_deadline(start, None).unwrap() - start,
            Duration::from_millis(1250)
        );
        runtime.shutdown().await.unwrap();
        drop(store);
        std::fs::remove_dir_all(path).unwrap();
    }

    #[tokio::test]
    async fn sqlite_default_read_budget_allows_one_reset_before_the_snapshot() {
        use notarium_core::{ids::RequestId, ports::Cancellation};

        let mut id = [0; 16];
        getrandom::fill(&mut id).unwrap();
        let path = std::env::temp_dir().join(format!("notarium-read-admit-{}", hex::encode(id)));
        let mut config =
            CanonicalConfig::local_default(InstallationId::from_bytes(id), DataRoot::new(&path));
        let SqlBackendConfig::Sqlite {
            read_pool_size,
            read_deadline,
            wal_reset_cycle_deadline,
            ..
        } = &mut config.sql
        else {
            unreachable!()
        };
        *read_pool_size = 1;
        *read_deadline = Duration::from_millis(60);
        *wal_reset_cycle_deadline = Duration::from_secs(1);
        let (store, runtime) = CanonicalRuntime::open(config).await.unwrap();
        {
            let wal = store.inner.wal_coord.get().unwrap();
            let SqlDriverState::Sqlite {
                read_pool,
                fast_read_pool,
                ..
            } = &store.inner.sql
            else {
                unreachable!()
            };
            let _maintenance = wal.maintenance_lock.lock().await;
            let now = tokio::time::Instant::now();
            assert_eq!(
                wal.gate_deadline(now, None).unwrap() - now,
                Duration::from_millis(1060)
            );
            let short = CallBudget {
                request: RequestId::from_bytes(id),
                remaining: Duration::from_millis(10),
                cancellation: Cancellation::default(),
            };
            assert_eq!(
                wal.gate_deadline(now, Some(&short)).unwrap() - now,
                short.remaining
            );
            let mut long = short.clone();
            long.remaining = Duration::MAX;
            assert!(wal.gate_deadline(now, Some(&long)).unwrap() > now + Duration::from_secs(1));
            wal.close_reader_gate();
            let sqlx = wal.with_ordinary_read_tx(read_pool, None, |_| Box::pin(async { Ok(()) }));
            let native = fast_read_pool.with_read_conn(wal, None, |_| Ok(()));
            let open = async {
                let (one, two) = tokio::join!(
                    wal.with_ordinary_read_tx(read_pool, Some(&short), |_| Box::pin(async {
                        Ok(())
                    })),
                    fast_read_pool.with_read_conn(wal, Some(&short), |_| Ok(())),
                );
                assert!(matches!(one, Err(PortError::DeadlineExceeded(_))));
                assert!(matches!(two, Err(PortError::DeadlineExceeded(_))));
                tokio::time::sleep(Duration::from_millis(90)).await;
                assert_eq!(wal.telemetry().active_readers, 0);
                wal.reopen_reader_gate();
            };
            let (one, two, ()) = tokio::join!(sqlx, native, open);
            one.unwrap();
            two.unwrap();

            // A pool wait with the gate already open gets no reset allowance.
            let sqlx_slot = read_pool.acquire().await.unwrap();
            let native_slots = fast_read_pool.hold_idle_slots();
            let (one, two) = tokio::time::timeout(Duration::from_millis(600), async {
                tokio::join!(
                    wal.with_ordinary_read_tx(read_pool, None, |_| Box::pin(async { Ok(()) })),
                    fast_read_pool.with_read_conn(wal, None, |_| Ok(())),
                )
            })
            .await
            .unwrap();
            assert!(matches!(one, Err(PortError::DeadlineExceeded(_))));
            assert!(matches!(two, Err(PortError::DeadlineExceeded(_))));
            // A budgeted blob lookup can wait for checkout beyond one snapshot limit.
            // Once admitted, it reaches the database and observes the real missing Space.
            let caller = CallBudget {
                remaining: Duration::from_secs(2),
                ..short.clone()
            };
            let scope = notarium_core::model::HistoryScope {
                space_id: notarium_core::ids::SpaceId::from_bytes(id),
                incarnation: notarium_core::ids::HistoryIncarnation::from_bytes(id),
            };
            let lookup = store.read_verified_blob_with_budget(
                &scope,
                notarium_core::ids::ContentDigest::from_bytes([33; 32]),
                Some(&caller),
            );
            let release = async {
                tokio::time::sleep(Duration::from_millis(120)).await;
                drop((sqlx_slot, native_slots));
            };
            let (result, ()) = tokio::join!(lookup, release);
            assert!(matches!(
                result,
                Err(PortError::Domain(
                    notarium_core::DomainError::ResourceNotFound
                ))
            ));

            wal.close_reader_gate();
            let (one, two) = tokio::join!(
                wal.with_ordinary_read_tx(read_pool, None, |_| Box::pin(async { Ok(()) })),
                fast_read_pool.with_read_conn(wal, None, |_| Ok(())),
            );
            wal.reopen_reader_gate();
            assert!(matches!(one, Err(PortError::DeadlineExceeded(_))));
            assert!(matches!(two, Err(PortError::DeadlineExceeded(_))));
            assert_eq!(wal.telemetry().active_readers, 0);
        }
        drop(store);
        runtime.shutdown().await.unwrap();
        fs::remove_dir_all(path).unwrap();
    }

    #[tokio::test]
    async fn cancellation_releases_sqlite_readers_waiting_for_gate_or_pool() {
        use notarium_core::{error::CommitEffect, ids::RequestId, ports::Cancellation};

        let mut id = [0; 16];
        getrandom::fill(&mut id).unwrap();
        let path = std::env::temp_dir().join(format!("notarium-read-cancel-{}", hex::encode(id)));
        fs::create_dir_all(&path).unwrap();
        let mut config =
            CanonicalConfig::local_default(InstallationId::from_bytes(id), DataRoot::new(&path));
        let SqlBackendConfig::Sqlite { read_pool_size, .. } = &mut config.sql else {
            unreachable!()
        };
        *read_pool_size = 1;
        let (store, runtime) = CanonicalRuntime::open(config).await.unwrap();
        {
            let wal = store.inner.wal_coord.get().unwrap();
            let SqlDriverState::Sqlite {
                read_pool,
                fast_read_pool,
                ..
            } = &store.inner.sql
            else {
                unreachable!()
            };
            let _maintenance = wal.maintenance_lock.lock().await;
            let sqlx_slot = read_pool.acquire().await.unwrap();
            let native_slots = fast_read_pool.hold_idle_slots();
            for closed in [true, false] {
                if closed {
                    wal.close_reader_gate();
                }
                let budget = CallBudget {
                    request: RequestId::from_bytes(id),
                    cancellation: Cancellation::default(),
                    remaining: Duration::from_secs(30),
                };
                let sqlx = wal.with_ordinary_read_tx(read_pool, Some(&budget), |_| {
                    Box::pin(async { Ok(()) })
                });
                let native = fast_read_pool.with_read_conn(wal, Some(&budget), |_| Ok(()));
                tokio::pin!(sqlx, native);
                assert!(futures_util::poll!(sqlx.as_mut()).is_pending());
                assert!(futures_util::poll!(native.as_mut()).is_pending());
                assert_eq!(wal.telemetry().active_readers, if closed { 0 } else { 2 });
                budget.cancellation.cancel();
                let results = tokio::time::timeout(Duration::from_secs(1), async {
                    tokio::join!(sqlx, native)
                })
                .await
                .expect("cancellation must not wait for a reader slot or reopen");
                for result in [results.0, results.1] {
                    assert!(
                        matches!(result, Err(PortError::Cancelled(err)) if err.effect() == CommitEffect::NotCommitted)
                    );
                }
                assert_eq!(wal.telemetry().active_readers, 0);
                if closed {
                    wal.reopen_reader_gate();
                }
            }
            drop((sqlx_slot, native_slots));
            wal.with_ordinary_read_tx(read_pool, None, |_| Box::pin(async { Ok(()) }))
                .await
                .unwrap();
            fast_read_pool
                .with_read_conn(wal, None, |_| Ok(()))
                .await
                .unwrap();
            assert_eq!(wal.telemetry().active_readers, 0);
        }
        runtime.shutdown().await.unwrap();
        fs::remove_dir_all(path).unwrap();
    }

    #[test]
    fn interrupted_sqlite_read_drains_when_the_callers_executor_stops() {
        use tokio::runtime::Builder;

        let owner = Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let mut id = [0; 16];
        getrandom::fill(&mut id).unwrap();
        let path = std::env::temp_dir().join(format!("notarium-reader-owner-{}", hex::encode(id)));
        let config =
            CanonicalConfig::local_default(InstallationId::from_bytes(id), DataRoot::new(&path));
        let (store, runtime) = owner.block_on(CanonicalRuntime::open(config)).unwrap();
        let wal = store.inner.wal_coord.get().unwrap();
        for outside in [false, true] {
            let client = Builder::new_current_thread().enable_all().build().unwrap();
            let (entered, ready) = tokio::sync::oneshot::channel();
            let mut read = Box::pin(store.with_read_tx(|tx| {
                Box::pin(async move {
                    let BackendConn::Sqlite(conn) = tx else {
                        unreachable!()
                    };
                    sqlx::query("SELECT schema_version FROM schema_meta")
                        .execute(&mut **conn)
                        .await
                        .unwrap();
                    entered.send(()).unwrap();
                    std::future::pending::<Result<(), PortError>>().await
                })
            }));
            client.block_on(async {
                tokio::select! {
                    result = &mut read => panic!("read returned early: {result:?}"),
                    _ = ready => {}
                }
            });
            assert_eq!(wal.telemetry().active_readers, 1);
            if outside {
                drop(client);
                drop(read);
            } else {
                let _entered = client.enter();
                drop(read);
                drop(_entered);
                drop(client);
            }
            owner.block_on(async {
                tokio::time::timeout(Duration::from_secs(2), async {
                    while wal.telemetry().active_readers != 0 {
                        tokio::time::sleep(Duration::from_millis(1)).await;
                    }
                })
                .await
                .expect("storage executor must finish an abandoned snapshot");
                let previous = wal.telemetry().reset_successes;
                wal.run_maintenance_tick(&store.inner, true).await;
                assert!(wal.telemetry().reset_successes > previous);
                let current = store
                    .with_read_tx(|tx| {
                        Box::pin(async move {
                            let BackendConn::Sqlite(conn) = tx else {
                                unreachable!()
                            };
                            Ok(
                                sqlx::query_scalar::<_, i64>("SELECT count(*) FROM schema_meta")
                                    .fetch_one(&mut **conn)
                                    .await
                                    .unwrap(),
                            )
                        })
                    })
                    .await
                    .unwrap();
                assert_eq!(current, 1);
            });
        }
        assert_eq!(wal.telemetry().cancelled_or_dropped_reads, 2);
        owner.block_on(runtime.shutdown()).unwrap();
        fs::remove_dir_all(path).unwrap();
    }

    #[tokio::test]
    async fn slow_checkpoint_releases_readers_while_the_writer_stays_owned() {
        let mut id = [0; 16];
        getrandom::fill(&mut id).unwrap();
        let path = std::env::temp_dir().join(format!("notarium-wal-dwell-{}", hex::encode(id)));
        fs::create_dir_all(&path).unwrap();
        let mut config =
            CanonicalConfig::local_default(InstallationId::from_bytes(id), DataRoot::new(&path));
        let SqlBackendConfig::Sqlite {
            wal_reset_cycle_deadline,
            ..
        } = &mut config.sql
        else {
            unreachable!()
        };
        *wal_reset_cycle_deadline = Duration::from_millis(20);
        let (store, runtime) = CanonicalRuntime::open(config).await.unwrap();
        let wal = store.inner.wal_coord.get().unwrap();
        let (started, checkpoint_started) = tokio::sync::oneshot::channel();
        let (release, checkpoint_release) = std::sync::mpsc::channel();
        *wal.checkpoint_pause.lock().unwrap() = Some(CheckpointPause {
            started,
            release: checkpoint_release,
        });
        let before = wal.telemetry().reset_successes;
        let owner = store.clone();
        let reset = tokio::spawn(async move {
            let wal = owner.inner.wal_coord.get().unwrap();
            wal.run_maintenance_tick(&owner.inner, true).await;
        });
        tokio::time::timeout(Duration::from_secs(2), checkpoint_started)
            .await
            .unwrap()
            .unwrap();
        let count = store
            .with_read_tx(|tx| {
                Box::pin(async move {
                    let BackendConn::Sqlite(conn) = tx else {
                        unreachable!()
                    };
                    Ok(
                        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM schema_meta")
                            .fetch_one(&mut **conn)
                            .await
                            .unwrap(),
                    )
                })
            })
            .await
            .expect("reader admission must resume during slow checkpoint I/O");
        assert_eq!(count, 1);
        let SqlDriverState::Sqlite {
            writer,
            fast_read_pool,
            ..
        } = &store.inner.sql
        else {
            unreachable!()
        };
        let count = fast_read_pool
            .with_read_conn(wal, None, |conn| {
                Ok(conn
                    .query_row("SELECT count(*) FROM schema_meta", [], |row| {
                        row.get::<_, i64>(0)
                    })
                    .unwrap())
            })
            .await
            .unwrap();
        assert_eq!(count, 1);
        assert!(
            writer.try_lock().is_err(),
            "the checkpoint still owns the writer"
        );
        assert!(!reset.is_finished());
        release.send(()).unwrap();
        reset.await.unwrap();
        assert!(wal.telemetry().reset_successes > before);
        assert_eq!(wal.telemetry().leaked_sqlite_busy_errors, 0);
        runtime.shutdown().await.unwrap();
        fs::remove_dir_all(path).unwrap();
    }
    async fn lifecycle_fixture() -> (crate::CanonicalStore, CanonicalRuntime, PathBuf) {
        let id = crate::codec::csprng_16().unwrap();
        let path = std::env::temp_dir().join(format!("notarium-wal-owner-{}", hex::encode(id)));
        let config =
            CanonicalConfig::local_default(InstallationId::from_bytes(id), DataRoot::new(&path));
        let (store, runtime) = CanonicalRuntime::open(config).await.unwrap();
        (store, runtime, path)
    }

    #[tokio::test]
    async fn cancelled_lifecycle_request_keeps_the_checkpoint_writer() {
        let (store, runtime, path) = lifecycle_fixture().await;
        let wal = store.inner.wal_coord.get().unwrap();
        let (started, checkpoint_started) = tokio::sync::oneshot::channel();
        let (release, checkpoint_release) = std::sync::mpsc::channel();
        *wal.checkpoint_pause.lock().unwrap() = Some(CheckpointPause {
            started,
            release: checkpoint_release,
        });
        let client = store.clone();
        let request = tokio::spawn(async move { client.run_wal_maintenance_now(true).await });
        tokio::time::timeout(Duration::from_secs(2), checkpoint_started)
            .await
            .unwrap()
            .unwrap();
        request.abort();
        assert!(request.await.unwrap_err().is_cancelled());
        let SqlDriverState::Sqlite { writer, .. } = &store.inner.sql else {
            unreachable!()
        };
        let still_owned = writer.try_lock().is_err();
        release.send(()).unwrap();
        assert!(
            still_owned,
            "leaving a maintenance request must retain the writer through I/O"
        );
        let guard = tokio::time::timeout(Duration::from_secs(2), writer.lock())
            .await
            .unwrap();
        assert!(guard.is_some());
        drop(guard);
        assert!(wal.telemetry().reset_successes > 0);
        runtime.shutdown().await.unwrap();
        fs::remove_dir_all(path).unwrap();
    }

    #[tokio::test]
    async fn cancelled_lifecycle_shutdown_waiter_still_releases_the_root() {
        let (store, runtime, path) = lifecycle_fixture().await;
        let wal = store.inner.wal_coord.get().unwrap();
        let maintenance = wal.maintenance_lock.lock().await;
        let stopping = tokio::spawn(runtime.shutdown());
        tokio::time::timeout(Duration::from_secs(2), async {
            while !wal.gate.lock().unwrap().shutting_down {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("shutdown must reach the active maintenance");
        stopping.abort();
        assert!(stopping.await.unwrap_err().is_cancelled());
        assert!(!store.inner.owner_locks.lock().await.is_empty());
        drop(maintenance);
        tokio::time::timeout(Duration::from_secs(2), async {
            while !store.inner.owner_locks.lock().await.is_empty() {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        })
        .await
        .expect("the store must complete an already-started shutdown without its waiter");
        let (_store, next) = CanonicalRuntime::open(store.inner.config.clone())
            .await
            .unwrap();
        next.shutdown().await.unwrap();
        fs::remove_dir_all(path).unwrap();
    }

    #[tokio::test]
    async fn final_truncate_reports_a_pinned_external_reader_and_releases_ownership() {
        use crate::CreateSpaceSpec;
        use notarium_core::{
            auth::SpaceKind,
            ids::{FolderId, HistoryIncarnation, LeaseEpoch, PrincipalId, SpaceId, SpaceSeq},
        };

        let (store, runtime, path) = lifecycle_fixture().await;
        let id = SpaceId::from_bytes([17; 16]);
        store
            .create_space(CreateSpaceSpec {
                space_id: id.clone(),
                incarnation: HistoryIncarnation::from_bytes([18; 16]),
                root_folder_id: FolderId::from_bytes([19; 16]),
                slug: "checkpoint-test".into(),
                kind: SpaceKind::Personal,
                owner: PrincipalId::from_bytes([20; 16]),
                active_epoch: LeaseEpoch::new(1).unwrap(),
                initial_last_seq: SpaceSeq::ZERO,
                created_at: None,
            })
            .await
            .unwrap();
        let db = DataRoot::new(&path).canonical();
        assert!(fs::metadata(sqlite_wal_path_for(&db)).unwrap().len() > 0);
        let external = crate::dialect::sqlite::open_rusqlite_readonly_connection(&db).unwrap();
        external.execute_batch("BEGIN").unwrap();
        let slug: String = external
            .query_row(
                "SELECT slug FROM spaces WHERE space_id = ?1",
                [id.as_str()],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(slug, "checkpoint-test");

        let error = runtime.shutdown_with_wal_truncate().await.unwrap_err();
        assert!(matches!(error, PortError::Internal(_)));
        assert!(store.inner.owner_locks.lock().await.is_empty());
        external.execute_batch("ROLLBACK").unwrap();
        drop(external);

        let (reopened, runtime) = CanonicalRuntime::open(store.inner.config.clone())
            .await
            .unwrap();
        assert_eq!(reopened.get_space(&id).await.unwrap().slug, slug);
        runtime.shutdown_with_wal_truncate().await.unwrap();
        fs::remove_dir_all(path).unwrap();
    }
}
