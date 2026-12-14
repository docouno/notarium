use super::*;

// ============================================================================
// SQLite dedicated owner-thread worker (`!Send` `rusqlite::Connection` + `Backup`)
// ============================================================================

pub(super) struct SqliteSpoolSuccess {
    pub(super) bytes: u64,
    pub(super) digest: ContentDigest,
    pub(super) stats: BackupExporterMemoryStats,
}

pub(super) enum SqliteWorkerCmd {
    OpenCut {
        wal_pin: BackupWalPinGuard,
        shutdown: Cancellation,
        remaining: Duration,
        expected_installation: InstallationId,
        reply: tokio::sync::oneshot::Sender<Result<BackupWitness, PortError>>,
    },
    Spool {
        budget: BackupBudget,
        expected_witness: Arc<BackupWitness>,
        final_path: PathBuf,
        step_delay_us: u64,
        reply: tokio::sync::oneshot::Sender<Result<SqliteSpoolSuccess, PortError>>,
    },
    Abort {
        reply: Option<tokio::sync::oneshot::Sender<()>>,
    },
}

pub(super) struct SqliteBackupWorkerHandle {
    pub(super) cmd_tx: Option<mpsc::SyncSender<SqliteWorkerCmd>>,
    pub(super) cancel_flag: Arc<AtomicBool>,
    pub(super) interrupt_handle: Arc<rusqlite::InterruptHandle>,
    done_rx: Option<tokio::sync::oneshot::Receiver<()>>,
}

pub(super) struct AbortBackupWatcher(pub(super) tokio::task::AbortHandle);
impl Drop for AbortBackupWatcher {
    fn drop(&mut self) {
        self.0.abort();
    }
}

impl Drop for SqliteBackupWorkerHandle {
    fn drop(&mut self) {
        self.cancel_flag.store(true, Ordering::Release);
        self.interrupt_handle.interrupt();
        self.cmd_tx.take();
    }
}

impl SqliteBackupWorkerHandle {
    pub(super) fn spawn(
        src_path: PathBuf,
        tmp_path: PathBuf,
        backup_shutdown: Cancellation,
        finished: tokio::sync::oneshot::Sender<()>,
    ) -> Result<Self, PortError> {
        // Pre-create private `0600` destination file before opening SQLite on it.
        let pre_file = create_private_tmp_file(&tmp_path)?;
        drop(pre_file);

        let (init_tx, init_rx) =
            mpsc::sync_channel::<Result<rusqlite::InterruptHandle, PortError>>(1);
        let (cmd_tx, cmd_rx) = mpsc::sync_channel::<SqliteWorkerCmd>(2);
        let (done_tx, done_rx) = tokio::sync::oneshot::channel();
        let cancel_flag = Arc::new(AtomicBool::new(false));
        let cancel_cl = Arc::clone(&cancel_flag);

        let join_handle = std::thread::Builder::new()
            .name("notarium-sqlite-backup".to_owned())
            .spawn(move || {
                let _finished = finished;
                let _done = done_tx;
                sqlite_backup_worker_loop(
                    src_path,
                    tmp_path,
                    cancel_cl,
                    backup_shutdown,
                    init_tx,
                    cmd_rx,
                );
            })
            .map_err(|err| internal_not_committed("spawn_sqlite_backup_thread", err.to_string()))?;

        match init_rx.recv() {
            Ok(Ok(interrupt_handle)) => {
                drop(join_handle);
                Ok(Self {
                    cmd_tx: Some(cmd_tx),
                    cancel_flag,
                    interrupt_handle: Arc::new(interrupt_handle),
                    done_rx: Some(done_rx),
                })
            }
            Ok(Err(err)) => {
                let _ = join_handle.join();
                Err(err)
            }
            Err(err) => {
                let _ = join_handle.join();
                Err(internal_not_committed(
                    "sqlite_backup_worker_init_eof",
                    err.to_string(),
                ))
            }
        }
    }

    pub(super) async fn wait_exit(&mut self) {
        self.cmd_tx.take();
        if let Some(done_rx) = self.done_rx.take() {
            let _ = done_rx.await;
        }
    }

    pub(super) async fn abort_and_join(&mut self) {
        self.cancel_flag.store(true, Ordering::SeqCst);
        self.interrupt_handle.interrupt();
        if let Some(tx) = self.cmd_tx.take() {
            let (reply_tx, reply_rx) = tokio::sync::oneshot::channel();
            let _ = tx.try_send(SqliteWorkerCmd::Abort {
                reply: Some(reply_tx),
            });
            drop(tx);
            let _ = reply_rx.await;
        }
        self.wait_exit().await;
    }

    pub(super) fn detach_abort_cleanup(&mut self, inner: &CanonicalInner) {
        self.cancel_flag.store(true, Ordering::SeqCst);
        self.interrupt_handle.interrupt();
        if let Some(tx) = self.cmd_tx.take() {
            let _ = tx.try_send(SqliteWorkerCmd::Abort { reply: None });
            drop(tx);
        }
        if let Some(done_rx) = self.done_rx.take() {
            let handle = inner.backup_executor.spawn(async move {
                let _ = done_rx.await;
            });
            register_cleanup_task(inner, handle);
        }
    }
}

pub(super) fn open_sqlite_backup_destination(
    path: &Path,
) -> Result<rusqlite::Connection, PortError> {
    let dst = rusqlite::Connection::open_with_flags(
        path,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .map_err(|err| internal_not_committed("rusqlite_open_backup_dst", err.to_string()))?;
    dst.busy_timeout(Duration::from_millis(250))
        .map_err(|err| internal_not_committed("rusqlite_dst_busy_timeout", err.to_string()))?;
    dst.execute_batch(&format!(
            "PRAGMA fullfsync = ON; PRAGMA synchronous = FULL; PRAGMA journal_mode = DELETE; PRAGMA secure_delete = ON; PRAGMA cache_size = -{SQLITE_CACHE_KIB}; PRAGMA temp_store = MEMORY;"
        ))
        .map_err(|err| internal_not_committed("rusqlite_dst_pragmas", err.to_string()))?;
    Ok(dst)
}

pub(super) const SQLITE_CUT_SCHEMA: &str =
    "SELECT schema_version, installation_id, manifest_checksum
    FROM schema_meta WHERE singleton_id = 1 AND epoch_version = 1 AND migration_state = 'ready'";
pub(super) const SQLITE_CUT_HISTORIES: &str =
    "SELECT space_id, history_incarnation, last_seq FROM spaces ORDER BY space_id ASC";

// Pin both SQLite probes to the partial index. With skewed status counts,
// ANALYZE can favor a table scan or a scan of all private upload discards.
pub(super) const SQLITE_CUT_RETIREMENTS: &str = pending_live_retirement!(
    "SELECT EXISTS (SELECT 1 FROM blob_retirements INDEXED BY idx_blob_retirements_pending_live
     WHERE ",
    ")"
);
pub(super) const SQLITE_SPACE_RETIREMENTS: &str = pending_live_retirement!(
    "SELECT EXISTS (SELECT 1 FROM blob_retirements INDEXED BY idx_blob_retirements_pending_live
     WHERE space_id = $1 AND ",
    ")"
);

pub(super) fn warm_sqlite_backup_schema(
    conn: &rusqlite::Connection,
    queries: &[&str],
) -> rusqlite::Result<()> {
    let timeout_ms: u32 = conn.pragma_query_value(None, "busy_timeout", |row| row.get(0))?;
    conn.busy_timeout(Duration::ZERO)?;
    // Schema warming is optional. The cut performs the authoritative reads.
    let _ = conn.query_row("SELECT 1 FROM main.sqlite_schema LIMIT 1", [], |_| Ok(()));
    // Compile the queries before pausing writers. The cut executes them in
    // its own transaction, including after a schema change.
    for query in queries {
        let _ = conn.prepare_cached(query);
    }
    conn.busy_timeout(Duration::from_millis(u64::from(timeout_ms)))
}

fn sqlite_backup_worker_loop(
    src_path: PathBuf,
    tmp_path: PathBuf,
    cancel_flag: Arc<AtomicBool>,
    backup_shutdown: Cancellation,
    init_tx: mpsc::SyncSender<Result<rusqlite::InterruptHandle, PortError>>,
    cmd_rx: mpsc::Receiver<SqliteWorkerCmd>,
) {
    let open_res = (|| -> Result<_, PortError> {
        let read_only =
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX;
        let src = rusqlite::Connection::open_with_flags(&src_path, read_only)
            .map_err(|err| internal_not_committed("rusqlite_open_backup_src", err.to_string()))?;
        src.busy_timeout(Duration::from_millis(250))
            .map_err(|err| internal_not_committed("rusqlite_src_busy_timeout", err.to_string()))?;
        src.execute_batch(&format!(
            "PRAGMA query_only = ON; PRAGMA cache_size = -{SQLITE_CACHE_KIB}; PRAGMA temp_store = MEMORY;"
        ))
        .map_err(|err| internal_not_committed("rusqlite_src_pragmas", err.to_string()))?;

        let dst = open_sqlite_backup_destination(&tmp_path)?;

        // SQLite requires the WAL-status query to run outside the pinned transaction.
        let observer =
            rusqlite::Connection::open_with_flags(&src_path, read_only).map_err(|err| {
                internal_not_committed("rusqlite_open_backup_wal_observer", err.to_string())
            })?;
        let queries = [
            SQLITE_CUT_SCHEMA,
            SQLITE_CUT_HISTORIES,
            SQLITE_CUT_RETIREMENTS,
        ];
        for (conn, queries) in [(&src, queries.as_slice()), (&observer, &[])] {
            warm_sqlite_backup_schema(conn, queries).map_err(|err| {
                internal_not_committed("sqlite_backup_warm_schema", err.to_string())
            })?;
        }
        Ok((src, dst, observer))
    })();

    let (src, dst, observer) = match open_res {
        Ok(pair) => {
            let handle = pair.0.get_interrupt_handle();
            if init_tx.send(Ok(handle)).is_err() {
                return;
            }
            pair
        }
        Err(err) => {
            let _ = init_tx.send(Err(err));
            return;
        }
    };

    let mut src_opt = Some(src);
    let mut dst_opt = Some(dst);
    let mut pinned = false;

    let mut pin: Option<(BackupWalPinGuard, Instant, Duration, Cancellation)> = None;
    loop {
        let cmd = if let Some((guard, start, lifetime, shutdown)) = &pin {
            if shutdown.is_cancelled()
                || start.elapsed() >= *lifetime
                || guard.is_aborted_by_coordinator()
            {
                drain_queued_worker_cmds(&cmd_rx, || {
                    if shutdown.is_cancelled() {
                        cancelled_not_committed(
                            "sqlite_backup_shutdown",
                            "SQLite backup worker stopped by runtime shutdown",
                        )
                    } else {
                        DomainError::validation(ValidationReason::BudgetExceeded).into()
                    }
                });
                break;
            }
            match cmd_rx.recv_timeout(
                Duration::from_millis(5).min(lifetime.saturating_sub(start.elapsed())),
            ) {
                Ok(cmd) => cmd,
                Err(mpsc::RecvTimeoutError::Timeout) => continue,
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
            }
        } else {
            if backup_shutdown.is_cancelled() {
                drain_queued_worker_cmds(&cmd_rx, || {
                    cancelled_not_committed(
                        "sqlite_backup_shutdown",
                        "SQLite backup worker stopped by runtime shutdown",
                    )
                });
                break;
            }
            match cmd_rx.recv_timeout(Duration::from_millis(5)) {
                Ok(cmd) => cmd,
                Err(mpsc::RecvTimeoutError::Timeout) => continue,
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
            }
        };
        match cmd {
            SqliteWorkerCmd::OpenCut {
                wal_pin,
                remaining,
                shutdown,
                expected_installation,
                reply,
            } => {
                let res = if let Some(src_conn) = src_opt.as_ref() {
                    match pin_and_read_sqlite_witness(src_conn, &expected_installation).and_then(
                        |witness| {
                            wal_pin.mark_cut(&observer)?;
                            Ok(witness)
                        },
                    ) {
                        Ok(w) => {
                            pinned = true;
                            pin = Some((wal_pin, Instant::now(), remaining, shutdown));
                            Ok(w)
                        }
                        Err(err) => {
                            let _ = src_conn.execute_batch("ROLLBACK;");
                            Err(err)
                        }
                    }
                } else {
                    Err(internal_not_committed(
                        "sqlite_backup_src_gone",
                        "source connection already closed",
                    ))
                };
                let ok = res.is_ok();
                let _ = reply.send(res);
                if !ok {
                    break;
                }
            }
            SqliteWorkerCmd::Spool {
                budget,
                expected_witness,
                final_path,
                step_delay_us,
                reply,
            } => {
                let Some((wal_pin, _, _, _)) = pin.take() else {
                    let _ = reply
                        .send(Err(
                            DomainError::validation(ValidationReason::InvalidState).into()
                        ));
                    break;
                };
                let res = run_sqlite_spool_on_owner_thread(
                    &mut src_opt,
                    &mut dst_opt,
                    &mut pinned,
                    &observer,
                    wal_pin,
                    budget,
                    &cancel_flag,
                    &expected_witness,
                    &tmp_path,
                    &final_path,
                    step_delay_us,
                );
                if matches!(reply.send(res), Err(Ok(_))) {
                    let _ = fs::remove_file(&final_path);
                }
                break;
            }
            SqliteWorkerCmd::Abort { reply } => {
                if let Some(src_conn) = src_opt.take() {
                    if pinned {
                        let _ = src_conn.execute_batch("ROLLBACK;");
                    }
                    let _ = src_conn.close();
                }
                if let Some(dst_conn) = dst_opt.take() {
                    let _ = dst_conn.close();
                }
                if let Some(r) = reply {
                    let _ = r.send(());
                }
                return;
            }
        }
    }

    if let Some(src_conn) = src_opt.take() {
        if pinned {
            let _ = src_conn.execute_batch("ROLLBACK;");
        }
        let _ = src_conn.close();
    }
    if let Some(dst_conn) = dst_opt.take() {
        let _ = dst_conn.close();
    }
}

fn drain_queued_worker_cmds(
    cmd_rx: &mpsc::Receiver<SqliteWorkerCmd>,
    make_err: impl Fn() -> PortError,
) {
    while let Ok(queued) = cmd_rx.try_recv() {
        match queued {
            SqliteWorkerCmd::OpenCut { reply, .. } => {
                let _ = reply.send(Err(make_err()));
            }
            SqliteWorkerCmd::Spool { reply, .. } => {
                let _ = reply.send(Err(make_err()));
            }
            SqliteWorkerCmd::Abort { reply } => {
                if let Some(r) = reply {
                    let _ = r.send(());
                }
            }
        }
    }
}

fn pin_and_read_sqlite_witness(
    src: &rusqlite::Connection,
    expected_installation: &InstallationId,
) -> Result<BackupWitness, PortError> {
    src.execute_batch("BEGIN DEFERRED;")
        .map_err(|err| internal_not_committed("sqlite_backup_begin", err.to_string()))?;

    let witness = read_and_verify_sqlite_conn_witness(src, expected_installation)?;
    let pending: bool = src
        .prepare_cached(SQLITE_CUT_RETIREMENTS)
        .and_then(|mut stmt| stmt.query_row([], |row| row.get(0)))
        .map_err(|err| internal_not_committed("sqlite_backup_pin_retirements", err.to_string()))?;
    if pending {
        return Err(pending_retirement_at_cut());
    }
    Ok(witness)
}

pub(super) fn pending_retirement_at_cut() -> PortError {
    unavailable_retryable(
        "backup_cut_pending_retirement",
        "a CAS retirement is pending in the backup snapshot",
        Duration::from_millis(100),
    )
}

fn read_and_verify_sqlite_conn_witness(
    conn: &rusqlite::Connection,
    expected_installation: &InstallationId,
) -> Result<BackupWitness, PortError> {
    let (schema_version, installation_raw, checksum_bytes): (i64, String, Vec<u8>) = conn
        .prepare_cached(SQLITE_CUT_SCHEMA)
        .and_then(|mut stmt| stmt.query_row([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?))))
        .map_err(|err| internal_not_committed("sqlite_backup_read_schema_meta", err.to_string()))?;

    if schema_version != i64::from(CANONICAL_SCHEMA_VERSION) {
        return Err(DomainError::validation(ValidationReason::InvalidState).into());
    }
    if installation_raw != expected_installation.as_str() {
        return Err(DomainError::validation(ValidationReason::ScopeMismatch).into());
    }
    if checksum_bytes.as_slice() != manifest_checksum().as_bytes().as_slice() {
        return Err(DomainError::validation(ValidationReason::InvalidDigest).into());
    }

    let mut stmt = conn
        .prepare_cached(SQLITE_CUT_HISTORIES)
        .map_err(|err| internal_not_committed("sqlite_backup_prepare_spaces", err.to_string()))?;

    let mut rows = stmt
        .query([])
        .map_err(|err| internal_not_committed("sqlite_backup_query_spaces", err.to_string()))?;

    let mut histories = Vec::new();
    while let Some(row) = rows
        .next()
        .map_err(|err| internal_not_committed("sqlite_backup_next_space", err.to_string()))?
    {
        if histories.len() == MAX_BACKUP_SPACES {
            return Err(DomainError::validation(ValidationReason::BudgetExceeded).into());
        }
        let sid_raw: String = row
            .get(0)
            .map_err(|err| internal_not_committed("sqlite_backup_space_id", err.to_string()))?;
        let inc_bytes: Vec<u8> = row
            .get(1)
            .map_err(|err| internal_not_committed("sqlite_backup_space_inc", err.to_string()))?;
        let last_seq_i64: i64 = row
            .get(2)
            .map_err(|err| internal_not_committed("sqlite_backup_space_seq", err.to_string()))?;

        let space_id = SpaceId::parse(&sid_raw).map_err(|_| {
            internal_not_committed("corrupt_backup_space_id", "invalid SpaceId in spaces")
        })?;
        let inc_arr: [u8; 16] = inc_bytes.try_into().map_err(|_| {
            internal_not_committed("corrupt_backup_inc", "history_incarnation != 16B")
        })?;
        let after = i64_to_space_seq(last_seq_i64)?;
        histories.push(ChangeCursor {
            scope: HistoryScope {
                space_id,
                incarnation: HistoryIncarnation::from_bytes(inc_arr),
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

#[allow(clippy::too_many_arguments)]
fn run_sqlite_spool_on_owner_thread(
    src_opt: &mut Option<rusqlite::Connection>,
    dst_opt: &mut Option<rusqlite::Connection>,
    pinned: &mut bool,
    observer: &rusqlite::Connection,
    wal_pin: BackupWalPinGuard,
    budget: BackupBudget,
    cancel_flag: &Arc<AtomicBool>,
    expected_witness: &BackupWitness,
    tmp_path: &Path,
    final_path: &Path,
    step_delay_us: u64,
) -> Result<SqliteSpoolSuccess, PortError> {
    if !*pinned {
        return Err(internal_not_committed(
            "sqlite_backup_not_pinned",
            "spool called before open_cut pinned source snapshot",
        ));
    }

    let BackupRetentionBudget::SqliteWal { max_pinned_bytes } = budget.retention else {
        return Err(DomainError::validation(ValidationReason::ScopeMismatch).into());
    };
    wal_pin.tighten_limit(max_pinned_bytes);
    let started = Instant::now();
    let mut step_count = 0u64;
    let mut src_page_size = 4096u64;
    let check_budget = |spool_bytes| -> Result<(), PortError> {
        let pinned_bytes = wal_pin.current_pinned_wal_bytes(observer)?;
        budget.check(BackupProgress {
            elapsed: started.elapsed(),
            retention: BackupRetentionProgress::SqliteWal { pinned_bytes },
            spool_bytes,
        })?;
        Ok(())
    };

    let src = src_opt.take().ok_or_else(|| {
        internal_not_committed("sqlite_backup_missing_src", "missing source connection")
    })?;
    *pinned = false;
    let step_res: Result<(), PortError> = (|| {
        if let Ok(ps) = src.query_row("PRAGMA page_size", [], |r| r.get::<_, i64>(0))
            && ps >= 512
        {
            src_page_size = ps as u64;
        }
        let dst = dst_opt.as_mut().ok_or_else(|| {
            internal_not_committed(
                "sqlite_backup_missing_dst",
                "missing destination connection",
            )
        })?;

        let backup = rusqlite::backup::Backup::new(&src, dst)
            .map_err(|err| internal_not_committed("rusqlite_backup_init", err.to_string()))?;

        loop {
            if cancel_flag.load(Ordering::SeqCst) {
                return Err(cancelled_not_committed(
                    "sqlite_backup_cancelled",
                    "SQLite backup spool cancelled",
                ));
            }
            if wal_pin.is_aborted_by_coordinator() {
                return Err(DomainError::validation(ValidationReason::BudgetExceeded).into());
            }

            let disk_bytes = fs::metadata(tmp_path).map(|m| m.len()).unwrap_or(0);
            let progress_info = backup.progress();
            let copied_pages = (progress_info.pagecount - progress_info.remaining).max(0) as u64;
            let est_bytes = disk_bytes.max(copied_pages.saturating_mul(src_page_size));
            check_budget(est_bytes)?;

            if step_delay_us > 0 {
                sleep_interruptible(
                    Duration::from_micros(step_delay_us),
                    started,
                    budget.deadline,
                    cancel_flag,
                    &wal_pin,
                )?;
            }

            match backup.step(SQLITE_BACKUP_PAGES_PER_STEP) {
                Ok(rusqlite::backup::StepResult::Done) => {
                    step_count += 1;
                    break;
                }
                Ok(rusqlite::backup::StepResult::More) => {
                    step_count += 1;
                }
                Ok(rusqlite::backup::StepResult::Busy)
                | Ok(rusqlite::backup::StepResult::Locked) => {
                    sleep_interruptible(
                        Duration::from_millis(2),
                        started,
                        budget.deadline,
                        cancel_flag,
                        &wal_pin,
                    )?;
                }
                Ok(_) => {
                    sleep_interruptible(
                        Duration::from_millis(1),
                        started,
                        budget.deadline,
                        cancel_flag,
                        &wal_pin,
                    )?;
                }
                Err(rusqlite::Error::SqliteFailure(err, _))
                    if err.code == rusqlite::ErrorCode::OperationInterrupted =>
                {
                    if !cancel_flag.load(Ordering::Acquire) && wal_pin.is_aborted_by_coordinator() {
                        return Err(
                            DomainError::validation(ValidationReason::BudgetExceeded).into()
                        );
                    }
                    return Err(cancelled_not_committed(
                        "sqlite_backup_interrupted",
                        "SQLite backup interrupted",
                    ));
                }
                Err(rusqlite::Error::SqliteFailure(err, _))
                    if matches!(
                        err.code,
                        rusqlite::ErrorCode::DatabaseBusy | rusqlite::ErrorCode::DatabaseLocked
                    ) =>
                {
                    sleep_interruptible(
                        Duration::from_millis(2),
                        started,
                        budget.deadline,
                        cancel_flag,
                        &wal_pin,
                    )?;
                }
                Err(err) => {
                    return Err(internal_not_committed(
                        "rusqlite_backup_step",
                        err.to_string(),
                    ));
                }
            }
        }
        Ok(())
    })();

    if let Err(err) = step_res {
        if let Some(dst_conn) = dst_opt.take() {
            let _ = dst_conn.close();
        }
        remove_tmp_artifacts_best_effort(tmp_path);
        return Err(err);
    }

    // Verify destination witness and integrity before closing `dst`.
    let verify_res: Result<(), PortError> = (|| {
        let dst = dst_opt.take().ok_or_else(|| {
            internal_not_committed("sqlite_backup_dst_gone", "destination connection missing")
        })?;
        let abort = Arc::clone(&wal_pin.abort_flag);
        let cancelled = Arc::clone(cancel_flag);
        dst.progress_handler(
            1000,
            Some(move || {
                cancelled.load(Ordering::Acquire)
                    || abort.load(Ordering::Acquire)
                    || started.elapsed() > budget.deadline
            }),
        )
        .map_err(|err| internal_not_committed("sqlite_verify_progress", err.to_string()))?;
        // Holds protect source CAS objects until the backup owner releases them.
        // Normalize the private copy before hashing and publishing its single database file.
        dst.execute_batch(
            "PRAGMA journal_mode = DELETE;
             BEGIN;
             DELETE FROM archive_export_shadows;
             DELETE FROM archive_export_cuts;
             DELETE FROM backup_holds;
             UPDATE schema_meta SET open_session_id = NULL WHERE singleton_id = 1;
             DELETE FROM archive_artifacts;
             DELETE FROM archive_import_sources;
             DELETE FROM archive_uploads;
             COMMIT;",
        )
        .map_err(|err| {
            internal_not_committed("sqlite_backup_clear_source_holds", err.to_string())
        })?;
        let dst_witness =
            read_and_verify_sqlite_conn_witness(&dst, &expected_witness.installation)?;
        if !witnesses_equal(&dst_witness, expected_witness) {
            let _ = dst.close();
            return Err(internal_not_committed(
                "sqlite_backup_witness_mismatch",
                "destination snapshot witness diverged from pinned cut witness",
            ));
        }
        let quick_ok: String = dst
            .query_row("PRAGMA quick_check(1)", [], |r| r.get(0))
            .map_err(|err| internal_not_committed("sqlite_backup_quick_check", err.to_string()))?;
        dst.close().map_err(|(_, err)| {
            internal_not_committed("sqlite_backup_close_dst", err.to_string())
        })?;
        if quick_ok != "ok" {
            return Err(internal_not_committed(
                "sqlite_backup_corrupt_dst",
                format!("PRAGMA quick_check failed: {quick_ok}"),
            ));
        }
        Ok(())
    })();

    if let Err(err) = verify_res {
        remove_tmp_artifacts_best_effort(tmp_path);
        if cancel_flag.load(Ordering::Acquire) {
            return Err(cancelled_not_committed(
                "backup_verification_cancelled",
                "SQLite backup cancelled",
            ));
        }
        if wal_pin.is_aborted_by_coordinator() || started.elapsed() >= budget.deadline {
            return Err(DomainError::validation(ValidationReason::BudgetExceeded).into());
        }
        return Err(err);
    }

    // Check final file size against budget, stream BLAKE3 with a bounded 64 KiB buffer, fsync, atomic rename.
    let final_meta = fs::metadata(tmp_path)
        .map_err(|err| internal_not_committed("sqlite_backup_stat_tmp", err.to_string()))?;
    let total_bytes = final_meta.len();
    check_budget(total_bytes)?;

    let digest = match stream_file_blake3_and_sync(
        tmp_path,
        cancel_flag,
        &wal_pin,
        started,
        budget.deadline,
    ) {
        Ok(d) => d,
        Err(err) => {
            remove_tmp_artifacts_best_effort(tmp_path);
            return Err(err);
        }
    };

    check_budget(total_bytes)?;
    if let Err(err) = fs::rename(tmp_path, final_path) {
        remove_tmp_artifacts_best_effort(tmp_path);
        return Err(internal_not_committed(
            "sqlite_backup_publish_rename",
            err.to_string(),
        ));
    }
    fsync_parent_dir(final_path)?;
    // The source still pins the WAL during directory sync. Recheck even
    // when the coordinator has not run since the last write.
    #[cfg(test)]
    retention_tests::pause_at(final_path, retention_tests::Point::Synced);
    check_budget(total_bytes)?;
    #[cfg(test)]
    retention_tests::pause_at(final_path, retention_tests::Point::Checked);
    drop(src);
    drop(wal_pin);

    let page_step_bytes = (SQLITE_BACKUP_PAGES_PER_STEP as usize) * (src_page_size as usize);
    let working_bytes = STREAM_IO_BUF_BYTES + 2 * (SQLITE_CACHE_KIB as usize) * 1024;

    Ok(SqliteSpoolSuccess {
        bytes: total_bytes,
        digest,
        stats: BackupExporterMemoryStats {
            encoding: BackupArtifactEncoding::SqliteSnapshotV1,
            max_chunk_buffer_bytes: page_step_bytes.max(STREAM_IO_BUF_BYTES),
            max_working_buffer_bytes: working_bytes,
            total_bytes_written: total_bytes,
            step_or_slice_count: step_count,
        },
    })
}

fn sleep_interruptible(
    total: Duration,
    started: Instant,
    deadline: Duration,
    cancel_flag: &AtomicBool,
    wal_pin: &BackupWalPinGuard,
) -> Result<(), PortError> {
    let target = Instant::now() + total;
    while Instant::now() < target {
        if cancel_flag.load(Ordering::SeqCst) {
            return Err(cancelled_not_committed(
                "sqlite_backup_cancelled",
                "SQLite backup cancelled",
            ));
        }
        if wal_pin.is_aborted_by_coordinator() {
            return Err(DomainError::validation(ValidationReason::BudgetExceeded).into());
        }
        if started.elapsed() > deadline {
            return Err(DomainError::validation(ValidationReason::BudgetExceeded).into());
        }
        let rem = target.saturating_duration_since(Instant::now());
        std::thread::sleep(rem.min(Duration::from_millis(5)));
    }
    Ok(())
}

fn stream_file_blake3_and_sync(
    path: &Path,
    cancel_flag: &AtomicBool,
    wal_pin: &BackupWalPinGuard,
    started: Instant,
    deadline: Duration,
) -> Result<ContentDigest, PortError> {
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .open(path)
        .map_err(|err| internal_not_committed("open_backup_for_hash_sync", err.to_string()))?;
    file.sync_all()
        .map_err(|err| internal_not_committed("fsync_backup_tmp", err.to_string()))?;

    let mut reader = BufReader::with_capacity(STREAM_IO_BUF_BYTES, file);
    let mut buf = vec![0u8; STREAM_IO_BUF_BYTES];
    let mut hasher = blake3::Hasher::new();
    loop {
        if cancel_flag.load(Ordering::SeqCst) {
            return Err(cancelled_not_committed(
                "backup_hash_cancelled",
                "backup hashing cancelled",
            ));
        }
        if wal_pin.is_aborted_by_coordinator() || started.elapsed() >= deadline {
            return Err(DomainError::validation(ValidationReason::BudgetExceeded).into());
        }
        let n = reader
            .read(&mut buf)
            .map_err(|err| internal_not_committed("read_backup_for_hash", err.to_string()))?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(ContentDigest::from_bytes(*hasher.finalize().as_bytes()))
}

fn witnesses_equal(a: &BackupWitness, b: &BackupWitness) -> bool {
    a.installation == b.installation
        && a.histories == b.histories
        && a.canaries.len() == b.canaries.len()
}

#[cfg(test)]
mod sqlite_sync_tests {
    use super::*;
    use crate::dialect::sqlite::{
        open_rusqlite_checkpoint_connection, open_sqlite_writer_connection,
    };

    #[test]
    fn backup_probes_skip_completed_retirements_and_private_upload_discards() {
        for spaces in [1, 64] {
            let db = rusqlite::Connection::open_in_memory().unwrap();
            db.execute_batch(crate::schema::SQLITE_BASELINE_DDL)
                .unwrap();
            db.execute(
                "WITH RECURSIVE n(i) AS (VALUES(0) UNION ALL SELECT i+1 FROM n WHERE i+1<?1)
                 INSERT INTO spaces SELECT 's'||i,zeroblob(16),'root','s'||i,'s'||i,
                    'shared','owner','active',1,0,0,'{}',0,0 FROM n",
                [spaces],
            )
            .unwrap();
            db.execute(
                "WITH RECURSIVE n(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM n WHERE i<100000)
                 INSERT INTO blob_retirements SELECT 's'||(i%?1),'ret_'||i,zeroblob(16),
                    1,'gc',NULL,'completed',0,1 FROM n",
                [spaces],
            )
            .unwrap();
            if spaces > 1 {
                db.execute_batch(
                    "WITH RECURSIVE n(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM n WHERE i<10000)
                     INSERT INTO blob_retirements SELECT 's0','pub_'||i,zeroblob(16),
                        1,'gc',NULL,'pending',0,NULL FROM n",
                )
                .unwrap();
            }
            for analyzed in [false, true] {
                if analyzed {
                    db.execute_batch("ANALYZE").unwrap();
                }
                let check = |pending| {
                    for (sql, space, expected) in [
                        (SQLITE_CUT_RETIREMENTS, None, pending),
                        (SQLITE_SPACE_RETIREMENTS, Some("s0"), pending),
                        (SQLITE_SPACE_RETIREMENTS, Some("s1"), false),
                    ] {
                        let mut probe = db.prepare(sql).unwrap();
                        let found: bool = probe
                            .query_row(rusqlite::params_from_iter(space), |row| row.get(0))
                            .unwrap();
                        assert_eq!(found, expected);
                        let steps = probe.get_status(rusqlite::StatementStatus::VmStep);
                        assert!(
                            steps < 100,
                            "{steps} steps for {space:?}, {spaces} Spaces, analyzed={analyzed}"
                        );
                    }
                };
                check(false);
                for (id, reason) in [("ret_live", "gc"), ("pub_purge", "purge")] {
                    db.execute(
                        "INSERT INTO blob_retirements VALUES
                         ('s0',?1,zeroblob(16),1,?2,NULL,'pending',0,NULL)",
                        [id, reason],
                    )
                    .unwrap();
                    check(true);
                    db.execute(
                        "DELETE FROM blob_retirements WHERE space_id='s0' AND retirement_id=?1",
                        [id],
                    )
                    .unwrap();
                }
            }
        }
    }

    #[test]
    fn schema_warm_returns_while_an_exclusive_writer_owns_the_file() {
        let root =
            std::env::temp_dir().join(crate::codec::new_prefixed_hex_id("schema-warm-").unwrap());
        std::fs::create_dir(&root).unwrap();
        let path = root.join("main.sqlite");
        let writer = rusqlite::Connection::open(&path).unwrap();
        writer
            .execute_batch(
                "PRAGMA journal_mode=WAL; CREATE TABLE data(v INTEGER);
             PRAGMA locking_mode=EXCLUSIVE; BEGIN EXCLUSIVE; INSERT INTO data VALUES(1);",
            )
            .unwrap();

        let reader = rusqlite::Connection::open_with_flags(
            &path,
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
        )
        .unwrap();
        reader.busy_timeout(Duration::ZERO).unwrap();
        let blocked = reader
            .query_row("SELECT 1 FROM main.sqlite_schema LIMIT 1", [], |_| Ok(()))
            .unwrap_err();
        assert_eq!(
            blocked.sqlite_error_code(),
            Some(rusqlite::ErrorCode::DatabaseBusy)
        );
        let initial_timeout_ms = 30_000_u32;
        reader
            .busy_timeout(Duration::from_millis(initial_timeout_ms.into()))
            .unwrap();

        let (started, start) = mpsc::sync_channel(0);
        let (finished, finish) = mpsc::channel();
        let worker = std::thread::spawn(move || {
            started.send(()).unwrap();
            let result = warm_sqlite_backup_schema(
                &reader,
                &[
                    SQLITE_CUT_SCHEMA,
                    SQLITE_CUT_HISTORIES,
                    SQLITE_CUT_RETIREMENTS,
                ],
            );
            let restored: u32 = reader
                .pragma_query_value(None, "busy_timeout", |row| row.get(0))
                .unwrap();
            finished
                .send((result, restored, reader.is_autocommit()))
                .unwrap();
        });
        start.recv().unwrap();
        let observed = finish.recv_timeout(Duration::from_secs(3));
        // An unguarded schema read may still be waiting. Release its writer before joining.
        drop(writer);
        let joined = worker.join();
        std::fs::remove_dir_all(root).unwrap();
        joined.unwrap();
        let (result, timeout_ms, autocommit) = observed.expect("schema warm waited for the writer");
        result.unwrap();
        assert_eq!(timeout_ms, initial_timeout_ms);
        assert!(autocommit);
    }

    #[tokio::test]
    async fn disk_writers_and_checkpoint_request_full_hardware_sync() {
        let root = std::env::temp_dir().join(format!(
            "notarium-sync-{}",
            hex::encode(crate::codec::csprng_16().unwrap())
        ));
        std::fs::create_dir(&root).unwrap();
        let path = root.join("main.sqlite");
        let mut sql = open_sqlite_writer_connection(&path).await.unwrap();
        const FLAGS: &str =
            "SELECT synchronous, fullfsync FROM pragma_synchronous, pragma_fullfsync";
        let flags: (i64, i64) = sqlx::query_as(FLAGS).fetch_one(&mut sql).await.unwrap();
        assert_eq!(flags, (2, 1));
        let target = root.join("backup.sqlite");
        std::fs::File::create(&target).unwrap();
        for conn in [
            open_rusqlite_checkpoint_connection(&path).unwrap(),
            open_sqlite_backup_destination(&target).unwrap(),
        ] {
            let flags: (i64, i64) = conn
                .query_row(FLAGS, [], |r| Ok((r.get(0)?, r.get(1)?)))
                .unwrap();
            assert_eq!(flags, (2, 1));
        }
        sqlx::Connection::close(sql).await.unwrap();
        std::fs::remove_dir_all(root).unwrap();
    }
}
