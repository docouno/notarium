use super::*;

// ============================================================================
// Core `BackupParticipantPort` phase handles and `Drop` guarantees
// ============================================================================

enum PreparedBackendDriver {
    Sqlite(SqliteBackupWorkerHandle),
    Postgres(PgPreparedSource),
}

impl PreparedBackendDriver {
    async fn abort(self) -> Result<(), PortError> {
        match self {
            Self::Sqlite(mut worker) => {
                worker.abort_and_join().await;
                Ok(())
            }
            Self::Postgres(mut pg) => {
                let barrier = if let Some(mut barrier) = pg.barrier.take() {
                    rollback_backup_connection(&mut barrier, "pg_backup_barrier_close").await
                } else {
                    Ok(())
                };
                barrier.and(pg.abort_cleanly().await)
            }
        }
    }

    fn detach_abort_cleanup(&mut self, inner: &CanonicalInner) {
        match self {
            Self::Sqlite(w) => w.detach_abort_cleanup(inner),
            Self::Postgres(pg) => pg.detach_abort_cleanup(inner),
        }
    }
}

pub(super) struct CanonicalPreparedBackup {
    pub(super) store: CanonicalStore,
    backup_id: BackupId,
    artifact_id: ArtifactId,
    prepare_budget: BackupBudget,
    pub(super) caller_cancel: Cancellation,
    prepared_at: Instant,
    spool_dir: PathBuf,
    artifact_lease: Option<ArtifactLease>,
    driver: Option<PreparedBackendDriver>,
    held_histories: Option<(HoldProof, Vec<ChangeCursor>)>,
    failed_pause: Option<tokio::task::JoinHandle<Result<(), PortError>>>,
}

impl Drop for CanonicalPreparedBackup {
    fn drop(&mut self) {
        if let Some(mut drv) = self.driver.take() {
            drv.detach_abort_cleanup(&self.store.inner);
        }
    }
}

#[derive(Clone)]
struct HoldProof {
    generation: ArtifactId,
    owner: Arc<tokio::sync::Mutex<Option<HoldOwnership>>>,
    release: Cancellation,
    copying: Arc<tokio::sync::RwLock<()>>,
}

impl HoldProof {
    async fn verify(&self) -> Result<(), PortError> {
        tokio::time::timeout(BACKUP_CLEANUP_GRACE, async {
            let mut guard = self.owner.lock().await;
            let owner = guard
                .as_mut()
                .ok_or_else(|| DomainError::validation(ValidationReason::InvalidState))?;
            owner.verify().await
        })
        .await
        .map_err(|_| {
            unavailable_retryable(
                "backup_hold_verify_timeout",
                "backup hold verification timed out",
                Duration::from_millis(50),
            )
        })?
    }
}

pub(super) struct CanonicalBackupHold {
    witness: BackupWitness,
    proof: HoldProof,
    finished: tokio::sync::oneshot::Receiver<Result<(), PortError>>,
}

impl Drop for CanonicalBackupHold {
    fn drop(&mut self) {
        self.proof.release.cancel();
    }
}

impl BackupHold for CanonicalBackupHold {
    fn witness(&self) -> &BackupWitness {
        &self.witness
    }

    fn release(mut self: Box<Self>) -> PortFuture<'static, ()> {
        self.proof.release.cancel();
        Box::pin(async move {
            (&mut self.finished)
                .await
                .map_err(|err| internal_not_committed("backup_release_owner", err.to_string()))?
        })
    }
}

struct PauseLocks {
    local: Option<WriterSafePointGuard>,
    database: Option<PgConnection>,
}

impl PauseLocks {
    async fn release(self) -> Result<(), PortError> {
        // Release local writers unconditionally before waiting for the PG
        // barrier rollback; PostgreSQL's exclusive advisory lock continues to
        // fence writes until the connection rolls back or closes.
        drop(self.local);
        if let Some(mut conn) = self.database {
            rollback_backup_connection(&mut conn, "pg_resume_backup").await?;
        }
        Ok(())
    }
}

pub(super) struct CanonicalPausedBackup {
    pub(super) store: CanonicalStore,
    artifact_id: ArtifactId,
    prepare_budget: BackupBudget,
    pub(super) caller_cancel: Cancellation,
    prepared_at: Instant,
    spool_dir: PathBuf,
    artifact_lease: Option<ArtifactLease>,
    locks: Arc<std::sync::Mutex<Option<PauseLocks>>>,
    watchdog: Option<tokio::task::JoinHandle<Result<(), PortError>>>,
    held_histories: Option<(HoldProof, Vec<ChangeCursor>)>,
    unpinned_driver: Option<PreparedBackendDriver>,
    rejected_snapshot: Option<Box<CanonicalBackupSnapshot>>,
    pin_failed: Cancellation,
}

impl CanonicalPausedBackup {
    fn validate_cut(&self, witness: &BackupWitness) -> Result<(), PortError> {
        if self.caller_cancel.is_cancelled() {
            return Err(phase::closed());
        }
        if self.locks.lock().expect("backup pause").is_none() {
            return Err(DomainError::validation(ValidationReason::BudgetExceeded).into());
        }
        if let Some((proof, histories)) = &self.held_histories {
            let held = histories.iter().map(|cursor| &cursor.scope);
            let pinned = witness.histories.iter().map(|cursor| &cursor.scope);
            if proof.release.is_cancelled() || !held.eq(pinned) {
                return Err(unavailable_retryable(
                    "backup_hold_scope_changed",
                    "Space membership changed since the CAS hold",
                    Duration::from_millis(10),
                ));
            }
        }
        Ok(())
    }
}

impl Drop for CanonicalPausedBackup {
    fn drop(&mut self) {
        let locks = self.locks.lock().expect("backup pause").take();
        if let Some(watchdog) = self.watchdog.take() {
            if locks.is_some() {
                watchdog.abort();
            } else {
                register_cleanup_task(
                    &self.store.inner,
                    self.store.inner.backup_executor.spawn(async move {
                        let _ = watchdog.await;
                    }),
                );
            }
        }
        if let Some(mut drv) = self.unpinned_driver.take() {
            drv.detach_abort_cleanup(&self.store.inner);
        }
    }
}

impl CanonicalPausedBackup {
    fn open_once(&mut self) -> PortFuture<'_, Box<dyn BackupSnapshot>> {
        Box::pin(async move {
            if self.locks.lock().expect("backup pause").is_none() {
                return Err(internal_not_committed(
                    "backup_pause_already_resumed",
                    "open_cut called after writer pause was released",
                ));
            }
            let remaining = self
                .prepare_budget
                .deadline
                .saturating_sub(self.prepared_at.elapsed());
            if remaining.is_zero() {
                return Err(DomainError::validation(ValidationReason::BudgetExceeded).into());
            }
            let drv = self
                .unpinned_driver
                .take()
                .ok_or_else(|| DomainError::validation(ValidationReason::InvalidState))?;

            let expected_inst = self.store.inner.config.installation_id.clone();
            let (witness, state) = match drv {
                PreparedBackendDriver::Sqlite(worker) => {
                    let result = wait_for_phase(
                        remaining,
                        &self.caller_cancel,
                        &self.store.inner.backup_shutdown,
                        async {
                            let wal = self.store.inner.wal_coord.get().ok_or_else(|| {
                                internal_not_committed(
                                    "sqlite_wal_coord_missing",
                                    "SqliteWalCoordinator missing on SQLite store",
                                )
                            })?;
                            let BackupRetentionBudget::SqliteWal { max_pinned_bytes } =
                                self.prepare_budget.retention
                            else {
                                return Err(DomainError::validation(
                                    ValidationReason::ScopeMismatch,
                                )
                                .into());
                            };
                            let wal_pin = wal.register_backup_pin(max_pinned_bytes);

                            let tx = worker.cmd_tx.as_ref().ok_or_else(|| {
                                internal_not_committed(
                                    "sqlite_backup_channel_closed",
                                    "SQLite backup worker channel closed",
                                )
                            })?;
                            let (reply_tx, reply_rx) = tokio::sync::oneshot::channel();
                            let abort_flag = Arc::clone(&wal_pin.abort_flag);
                            let abort_notify = Arc::clone(&wal_pin.abort_notify);
                            let classify_open_cut_exit = |fallback: PortError| -> PortError {
                                if self.caller_cancel.is_cancelled()
                                    || self.store.inner.backup_shutdown.is_cancelled()
                                {
                                    cancelled_not_committed(
                                        "sqlite_backup_open_cut_cancelled",
                                        "SQLite backup open_cut cancelled",
                                    )
                                } else {
                                    fallback
                                }
                            };
                            tx.send(SqliteWorkerCmd::OpenCut {
                                wal_pin,
                                remaining,
                                shutdown: self.store.inner.backup_shutdown.clone(),
                                expected_installation: expected_inst,
                                reply: reply_tx,
                            })
                            .map_err(|err| {
                                classify_open_cut_exit(internal_not_committed(
                                    "sqlite_backup_send_open_cut",
                                    err.to_string(),
                                ))
                            })?;

                            let witness = reply_rx.await.map_err(|err| {
                                classify_open_cut_exit(internal_not_committed(
                                    "sqlite_backup_open_cut_eof",
                                    err.to_string(),
                                ))
                            })??;
                            Ok((witness, abort_flag, abort_notify))
                        },
                    )
                    .await;
                    let (witness, abort_flag, abort_notify) = match result {
                        Ok(cut) => cut,
                        Err(error) => {
                            self.unpinned_driver = Some(PreparedBackendDriver::Sqlite(worker));
                            return Err(error);
                        }
                    };
                    (
                        witness,
                        PinnedSnapshotDriver::Sqlite {
                            worker,
                            abort_flag,
                            abort_notify,
                        },
                    )
                }
                PreparedBackendDriver::Postgres(mut pg) => {
                    let BackupRetentionBudget::PostgresSnapshot { max_age } =
                        self.prepare_budget.retention
                    else {
                        self.unpinned_driver = Some(PreparedBackendDriver::Postgres(pg));
                        return Err(DomainError::validation(ValidationReason::ScopeMismatch).into());
                    };
                    let remaining = remaining.min(max_age);
                    pg.pinned_at = Some(Instant::now());
                    let pin_res = wait_for_phase(
                        remaining,
                        &self.caller_cancel,
                        &self.store.inner.backup_shutdown,
                        async {
                            let conn = pg.source.as_mut().ok_or_else(|| {
                                internal_not_committed(
                                    "pg_backup_conn_missing",
                                    "PostgreSQL backup connection missing",
                                )
                            })?;
                            let hold = &self.held_histories.as_ref().expect("pause owns hold").0;
                            let (witness, ()) = tokio::try_join!(
                                pin_and_read_pg_witness(&mut *conn, &expected_inst, remaining),
                                hold.verify()
                            )?;
                            Ok(witness)
                        },
                    )
                    .await;
                    let witness = match pin_res {
                        Ok(w) => w,
                        Err(err) => {
                            self.unpinned_driver = Some(PreparedBackendDriver::Postgres(pg));
                            return Err(err);
                        }
                    };

                    (witness, PinnedSnapshotDriver::Postgres(pg))
                }
            };
            let snapshot = CanonicalBackupSnapshot {
                store: self.store.clone(),
                artifact_id: self.artifact_id.clone(),
                prepare_budget: self.prepare_budget,
                caller_cancel: self.caller_cancel.clone(),
                prepared_at: self.prepared_at,
                spool_dir: self.spool_dir.clone(),
                artifact_lease: self.artifact_lease.take(),
                witness: Arc::new(witness),
                cleanup_failure: None,
                hold: self
                    .held_histories
                    .as_ref()
                    .expect("pause owns hold")
                    .0
                    .clone(),
                state: Some(state),
            };
            if let Err(error) = self.validate_cut(&snapshot.witness) {
                self.rejected_snapshot = Some(Box::new(snapshot));
                return Err(error);
            }
            let snapshot = phase::Snapshot::new(snapshot).map_err(|snapshot| {
                self.rejected_snapshot = Some(snapshot);
                phase::closed()
            })?;
            Ok(Box::new(snapshot) as Box<dyn BackupSnapshot>)
        })
    }
}

impl PausedBackup for CanonicalPausedBackup {
    fn open_cut(&mut self) -> PortFuture<'_, Box<dyn BackupSnapshot>> {
        Box::pin(async move {
            if self.pin_failed.is_cancelled() || self.unpinned_driver.is_none() {
                return Err(DomainError::validation(ValidationReason::InvalidState).into());
            }
            let result = self.open_once().await;
            if result.is_err() {
                // Release even if the caller stops polling. The pause retains
                // the source so resume can acknowledge its eventual cleanup.
                self.pin_failed.cancel();
            }
            result
        })
    }

    fn resume(mut self: Box<Self>) -> PortFuture<'static, ()> {
        Box::pin(async move {
            let locks = self.locks.lock().expect("backup pause").take();
            let watchdog = self.watchdog.take().expect("backup pause watchdog");
            let unpinned = self.unpinned_driver.take();
            let result = if let Some(locks) = locks {
                watchdog.abort();
                locks.release().await
            } else {
                watchdog
                    .await
                    .map_err(|err| internal_not_committed("backup_pause_watchdog", err.to_string()))
                    .flatten()
            };
            let source = match unpinned {
                Some(PreparedBackendDriver::Postgres(mut pg)) if pg.pinned_at.is_some() => {
                    pg.cancel_and_close().await
                }
                Some(drv) => drv.abort().await,
                None => Ok(()),
            };
            let rejected = match self.rejected_snapshot.take() {
                Some(snapshot) => snapshot.close().await,
                None => Ok(()),
            };
            result
                .and(source)
                .and(rejected)
                .and(ArtifactLease::discard(self.artifact_lease.take()).await)
        })
    }
}

enum PinnedSnapshotDriver {
    Sqlite {
        worker: SqliteBackupWorkerHandle,
        abort_flag: Arc<AtomicBool>,
        abort_notify: Arc<tokio::sync::Notify>,
    },
    Postgres(PgPreparedSource),
}

pub(super) struct CanonicalBackupSnapshot {
    pub(super) store: CanonicalStore,
    artifact_id: ArtifactId,
    prepare_budget: BackupBudget,
    pub(super) caller_cancel: Cancellation,
    prepared_at: Instant,
    spool_dir: PathBuf,
    artifact_lease: Option<ArtifactLease>,
    pub(super) witness: Arc<BackupWitness>,
    hold: HoldProof,
    state: Option<PinnedSnapshotDriver>,
    cleanup_failure: Option<PortError>,
}

pub(crate) struct CancelOnDrop(pub(crate) Cancellation);
impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        self.0.cancel();
    }
}

impl Drop for CanonicalBackupSnapshot {
    fn drop(&mut self) {
        if let Some(st) = self.state.take() {
            match st {
                PinnedSnapshotDriver::Sqlite { mut worker, .. } => {
                    worker.detach_abort_cleanup(&self.store.inner);
                }
                PinnedSnapshotDriver::Postgres(mut pg) => {
                    pg.detach_abort_cleanup(&self.store.inner);
                }
            }
        }
    }
}

pub(super) struct CapturedSpool {
    receipt: BackupSpool,
    path: PathBuf,
    lease: ArtifactLease,
}

struct TemporaryArtifact(Option<ArtifactLease>);

impl TemporaryBackupOwner for TemporaryArtifact {
    fn close(mut self: Box<Self>) -> PortFuture<'static, ()> {
        Box::pin(async move { ArtifactLease::discard(self.0.take()).await })
    }
}

impl Drop for TemporaryArtifact {
    fn drop(&mut self) {
        if let Some(lease) = self.0.take() {
            // Preparation already started this pool. The queued task keeps the
            // marker locked even if the caller's runtime is going away.
            let _ = pool::spawn_io("discard_backup_stage", move || lease.remove());
        }
    }
}

impl CapturedSpool {
    pub(super) fn temporary(self) -> TemporaryBackupSpool {
        TemporaryBackupSpool::new(self.receipt, self.path, TemporaryArtifact(Some(self.lease)))
    }

    pub(super) async fn discard(self) -> Result<(), PortError> {
        ArtifactLease::discard(Some(self.lease)).await
    }
}

impl CanonicalBackupSnapshot {
    fn run_spool(
        &mut self,
        budget: BackupBudget,
        cancellation: Cancellation,
    ) -> PortFuture<'_, (BackupSpool, PathBuf)> {
        Box::pin(async move {
            if cancellation.is_cancelled() {
                if let Some(st) = self.state.take() {
                    self.cleanup_failure = abort_pinned_driver(st).await.err();
                }
                return Err(cancelled_not_committed(
                    "backup_spool_cancelled_pre_start",
                    "backup spool cancelled before start",
                ));
            }
            let Some(pinned) = self.state.take() else {
                return Err(DomainError::validation(ValidationReason::InvalidState).into());
            };
            let remaining_budget =
                tighten_budget(self.prepare_budget, budget).and_then(|mut limit| {
                    limit.deadline = limit.deadline.saturating_sub(self.prepared_at.elapsed());
                    validate_backup_budget(limit)?;
                    Ok(limit)
                });
            let eff_budget = match remaining_budget {
                Ok(limit) => limit,
                Err(err) => {
                    self.cleanup_failure = abort_pinned_driver(pinned).await.err();
                    return Err(err);
                }
            };
            let deadline =
                crate::runtime::deadline_after(tokio::time::Instant::now(), eff_budget.deadline);

            if self.artifact_lease.is_none() {
                self.cleanup_failure = abort_pinned_driver(pinned).await.err();
                return Err(DomainError::validation(ValidationReason::InvalidState).into());
            }
            #[cfg(feature = "test-support")]
            let step_delay_us = self.store.inner.backup_step_delay_us.load(Ordering::SeqCst);
            #[cfg(not(feature = "test-support"))]
            let step_delay_us = 0u64;

            let (encoding, rel_name, bytes, digest, stats) = match pinned {
                PinnedSnapshotDriver::Sqlite {
                    mut worker,
                    abort_flag,
                    abort_notify,
                } => {
                    let rel_name = format!(
                        "{}.{}",
                        self.artifact_id.as_str(),
                        BackupArtifactEncoding::SqliteSnapshotV1.extension()
                    );
                    let final_path = self.spool_dir.join(&rel_name);

                    let cancel_bridge_stop = Arc::new(AtomicBool::new(false));
                    let cancel_bridge_stop_cl = Arc::clone(&cancel_bridge_stop);
                    let stop_notify = Arc::new(tokio::sync::Notify::new());
                    let stop_notify_cl = Arc::clone(&stop_notify);
                    let worker_cancel_cl = Arc::clone(&worker.cancel_flag);
                    let interrupt_cl = Arc::clone(&worker.interrupt_handle);
                    if abort_flag.load(Ordering::Acquire) {
                        worker.abort_and_join().await;
                        return Err(
                            DomainError::validation(ValidationReason::BudgetExceeded).into()
                        );
                    }
                    let abort_flag_cl = Arc::clone(&abort_flag);
                    let abort_notify_cl = abort_notify;
                    let caller_cancel_cl = cancellation.clone();

                    let watcher = tokio::spawn(async move {
                        let abort_notified = abort_notify_cl.notified();
                        let stop_notified = stop_notify_cl.notified();
                        tokio::pin!(abort_notified, stop_notified);
                        abort_notified.as_mut().enable();
                        stop_notified.as_mut().enable();
                        if cancel_bridge_stop_cl.load(Ordering::SeqCst) {
                            return;
                        }
                        if abort_flag_cl.load(Ordering::Acquire) {
                            interrupt_cl.interrupt();
                            return;
                        }
                        if caller_cancel_cl.is_cancelled() {
                            worker_cancel_cl.store(true, Ordering::SeqCst);
                            interrupt_cl.interrupt();
                            return;
                        }
                        tokio::select! {
                            biased;
                            _ = stop_notified => {}
                            _ = abort_notified => {
                                interrupt_cl.interrupt();
                            }
                            () = caller_cancel_cl.cancelled() => {
                                worker_cancel_cl.store(true, Ordering::SeqCst);
                                interrupt_cl.interrupt();
                            }
                        }
                    });

                    let _stop_on_drop = AbortBackupWatcher(watcher.abort_handle());
                    let (reply_tx, reply_rx) = tokio::sync::oneshot::channel();
                    let send_res = worker
                        .cmd_tx
                        .as_ref()
                        .ok_or_else(|| {
                            internal_not_committed(
                                "sqlite_backup_tx_missing",
                                "SQLite backup channel missing",
                            )
                        })
                        .and_then(|tx| {
                            tx.send(SqliteWorkerCmd::Spool {
                                budget: eff_budget,
                                expected_witness: self.witness.clone(),
                                final_path,
                                step_delay_us,
                                reply: reply_tx,
                            })
                            .map_err(|err| {
                                internal_not_committed("sqlite_backup_send_spool", err.to_string())
                            })
                        });

                    let classify_worker_exit = |fallback: PortError| -> PortError {
                        if cancellation.is_cancelled()
                            || self.store.inner.backup_shutdown.is_cancelled()
                        {
                            cancelled_not_committed(
                                "sqlite_backup_spool_cancelled",
                                "SQLite backup spool cancelled",
                            )
                        } else if abort_flag.load(Ordering::Acquire)
                            || tokio::time::Instant::now() >= deadline
                        {
                            DomainError::validation(ValidationReason::BudgetExceeded).into()
                        } else {
                            fallback
                        }
                    };

                    if let Err(err) = send_res {
                        cancel_bridge_stop.store(true, Ordering::SeqCst);
                        stop_notify.notify_one();
                        let _ = watcher.await;
                        worker.abort_and_join().await;
                        return Err(classify_worker_exit(err));
                    }

                    let outcome = reply_rx.await;
                    cancel_bridge_stop.store(true, Ordering::SeqCst);
                    stop_notify.notify_one();
                    let _ = watcher.await;

                    // Wait for worker exit so all SQLite handles are guaranteed closed before return.
                    worker.wait_exit().await;

                    // Preserve worker errors. A successful copy can still have
                    // raced a coordinator abort before the pin was released.
                    // The artifact lease removes any unaccepted file.
                    let ok = outcome.map_err(|err| {
                        classify_worker_exit(internal_not_committed(
                            "sqlite_backup_spool_eof",
                            err.to_string(),
                        ))
                    })??;
                    if abort_flag.load(Ordering::Acquire) {
                        return Err(
                            DomainError::validation(ValidationReason::BudgetExceeded).into()
                        );
                    }
                    (
                        BackupArtifactEncoding::SqliteSnapshotV1,
                        rel_name,
                        ok.bytes,
                        ok.digest,
                        ok.stats,
                    )
                }
                PinnedSnapshotDriver::Postgres(mut pg) => {
                    let encoding = BackupArtifactEncoding::PostgresSpoolV1;
                    let rel_name =
                        format!("{}.{}", self.artifact_id.as_str(), encoding.extension());
                    let final_path = self.spool_dir.join(&rel_name);
                    let witness = self.witness.clone();
                    let mut budget = eff_budget;
                    budget.deadline =
                        deadline.saturating_duration_since(tokio::time::Instant::now());
                    let result = stream_postgres_spool_v1(
                        &mut pg,
                        &witness,
                        budget,
                        &cancellation,
                        &final_path,
                        step_delay_us,
                    )
                    .await;
                    // Early setup failures can precede the stream's rollback.
                    let closed = pg.abort_cleanly().await;
                    if result.is_err() || closed.is_err() {
                        let remove_path = final_path.clone();
                        let _ = pool::run_io("pg_spool_remove_final", move || {
                            let _ = fs::remove_file(&remove_path);
                            Ok(())
                        })
                        .await;
                    }
                    self.cleanup_failure = closed.as_ref().err().cloned();
                    let (bytes, digest, stats) = result?;
                    closed?;
                    (encoding, rel_name, bytes, digest, stats)
                }
            };

            *self
                .store
                .inner
                .last_backup_memory_stats
                .lock()
                .expect("backup memory stats mutex") = Some(stats);

            if cancellation.is_cancelled() {
                return Err(cancelled_not_committed(
                    "backup_cancelled_before_publish",
                    "spool cancelled",
                ));
            }
            let write_budget = HoldWriteBudget {
                deadline,
                cancellation: Some(cancellation),
            };
            write_budget.admit(self.hold.verify()).await??;

            let receipt = BackupSpool {
                kind: match encoding {
                    BackupArtifactEncoding::SqliteSnapshotV1 => {
                        BackupArtifactKind::SqliteSnapshotV1
                    }
                    BackupArtifactEncoding::PostgresSpoolV1 => BackupArtifactKind::PostgresSpoolV1,
                },
                artifact: self.artifact_id.clone(),
                bytes,
                digest,
                witness: self.witness.as_ref().clone(),
            };
            Ok((receipt, self.spool_dir.join(rel_name)))
        })
    }
}

impl CanonicalBackupSnapshot {
    pub(super) fn spool(
        &mut self,
        budget: BackupBudget,
        cancellation: Cancellation,
    ) -> PortFuture<'_, CapturedSpool> {
        Box::pin(async move {
            let hold = self.hold.clone();
            let owner_cancel = cancellation.child();
            hold.release.link_child(&owner_cancel);
            self.caller_cancel.link_child(&owner_cancel);
            self.store.inner.backup_shutdown.link_child(&owner_cancel);
            let copy_guard = hold.copying.read().await;
            let verified = tokio::select! {
                biased;
                () = owner_cancel.cancelled() => Err(cancelled_not_committed(
                    "backup_spool_cancelled",
                    "backup spool cancelled before verification",
                )),
                result = hold.verify() => result,
            };
            let result = if let Err(error) = verified {
                if let Some(source) = self.state.take() {
                    self.cleanup_failure = abort_pinned_driver(source).await.err();
                }
                Err(error)
            } else {
                // Settle native and database work even if the caller cancelled.
                self.run_spool(budget, owner_cancel).await
            };
            drop(copy_guard);
            let lease = self.artifact_lease.take();
            match result {
                Ok((receipt, path)) => Ok(CapturedSpool {
                    receipt,
                    path,
                    lease: lease.expect("finished copy owns a spool lease"),
                }),
                Err(error) => {
                    if let Err(cleanup) = ArtifactLease::discard(lease).await {
                        self.cleanup_failure.get_or_insert(cleanup);
                    }
                    Err(error)
                }
            }
        })
    }

    pub(super) fn close(mut self: Box<Self>) -> PortFuture<'static, ()> {
        Box::pin(async move {
            let source = match self.state.take() {
                Some(st) => abort_pinned_driver(st).await,
                None => Ok(()),
            };
            self.cleanup_failure
                .take()
                .map_or(Ok(()), Err)
                .and(source)
                .and(ArtifactLease::discard(self.artifact_lease.take()).await)
        })
    }
}

async fn abort_pinned_driver(st: PinnedSnapshotDriver) -> Result<(), PortError> {
    match st {
        PinnedSnapshotDriver::Sqlite { mut worker, .. } => {
            worker.abort_and_join().await;
            Ok(())
        }
        PinnedSnapshotDriver::Postgres(mut pg) => pg.abort_cleanly().await,
    }
}

pub(super) async fn open_cas_hold(
    store: CanonicalStore,
    backup_id: BackupId,
    scope: Option<HistoryScope>,
    caller: Cancellation,
    deadline: tokio::time::Instant,
) -> Result<CanonicalBackupHold, PortError> {
    let abandoned = Cancellation::default();
    let _cancel_on_drop = CancelOnDrop(abandoned.clone());
    let worker = store.inner.backup_executor.clone().spawn(async move {
        // Shutdown drains all acquisition workers before closing cleanup admission.
        let _hold_worker = tokio::select! {
            biased;
            () = store.inner.backup_shutdown.cancelled() => {
                return Err(cancelled_not_committed("backup_shutdown", "backup shutting down"));
            }
            guard = store.inner.backup_hold_workers.clone().read_owned() => guard,
        };
        let generation = mint_artifact_id()?;
        let cancellation = caller.child();
        abandoned.link_child(&cancellation);
        store.inner.backup_shutdown.link_child(&cancellation);
        let budget = HoldWriteBudget {
            deadline,
            cancellation: Some(cancellation),
        };
        let stop = async {
            tokio::select! {
                () = tokio::time::sleep_until(deadline) =>
                    DomainError::validation(ValidationReason::BudgetExceeded).into(),
                () = caller.cancelled() => cancelled_not_committed("backup_cancelled", "backup cancelled"),
                () = abandoned.cancelled() => cancelled_not_committed("backup_hold_abandoned", "hold acquisition dropped"),
                () = store.inner.backup_shutdown.cancelled() => cancelled_not_committed("backup_shutdown", "backup shutting down"),
            }
        };
        let (owner, witness) = acquire_owned_hold(&store, &backup_id, &generation, scope.as_ref(), budget, stop).await?;
        let held_count = witness.histories.len() as u64;
        let (done, finished) = tokio::sync::oneshot::channel();
        let proof = HoldProof {
            generation,
            owner: Arc::new(tokio::sync::Mutex::new(Some(owner))),
            release: Cancellation::default(),
            copying: Default::default(),
        };
        let hold = CanonicalBackupHold {
            witness,
            proof: proof.clone(),
            finished,
        };
        let inner = Arc::clone(&store.inner);
        let cleanup = inner.backup_executor.spawn(async move {
            tokio::select! {
                () = proof.release.cancelled() => {},
                () = store.inner.backup_shutdown.cancelled() => {},
            }
            proof.release.cancel();
            let drained = proof.copying.write().await;
            let mut owner = proof.owner.lock().await.take().expect("hold owns session");
            let result = delete_backup_hold_rows(
                &store,
                &mut owner,
                &backup_id,
                &proof.generation,
                Some(held_count),
            )
            .await;
            drop(drained);
            if result.is_err() && matches!(owner, HoldOwnership::Local(..)) {
                let _ = done.send(result);
                retry_local_hold_release(&store, &mut owner, &backup_id, &proof.generation).await;
            } else {
                drop(owner);
                let _ = done.send(result);
            }
        });
        register_cleanup_task(&inner, cleanup);
        Ok::<_, PortError>(hold)
    });
    worker
        .await
        .map_err(|err| internal_not_committed("backup_hold_worker", err.to_string()))?
}

impl CanonicalStore {
    pub async fn reap_abandoned_backup_holds(
        &self,
        budget: &CallBudget,
        after: String,
    ) -> Result<Option<String>, PortError> {
        ownership::reap_abandoned_holds(self, budget, after).await
    }

    /// Retain physical CAS publications for one Space while an export runs.
    pub(crate) async fn export_cas_hold(
        &self,
        scope: HistoryScope,
        budget: &CallBudget,
        id: BackupId,
    ) -> Result<Box<dyn BackupHold>, PortError> {
        let deadline =
            crate::runtime::deadline_after(tokio::time::Instant::now(), budget.remaining);
        let hold = open_cas_hold(
            self.clone(),
            id,
            Some(scope),
            budget.cancellation.clone(),
            deadline,
        )
        .await?;
        Ok(Box::new(hold))
    }
}

impl CanonicalPreparedBackup {
    pub(super) fn abort(mut self: Box<Self>) -> PortFuture<'static, ()> {
        Box::pin(async move {
            let source = match self.driver.take() {
                Some(driver) => driver.abort().await,
                None => Ok(()),
            };
            let pause = match self.failed_pause.take() {
                Some(cleanup) => cleanup
                    .await
                    .map_err(|error| {
                        internal_not_committed("backup_failed_pause_cleanup", error.to_string())
                    })
                    .flatten(),
                None => Ok(()),
            };
            pause
                .and(source)
                .and(ArtifactLease::discard(self.artifact_lease.take()).await)
        })
    }

    pub(super) fn acquire_hold(&mut self) -> PortFuture<'_, Box<dyn BackupHold>> {
        Box::pin(async move {
            if self.driver.is_none() {
                return Err(DomainError::validation(ValidationReason::InvalidState).into());
            }
            if self.held_histories.is_some() {
                return Err(DomainError::validation(ValidationReason::InvalidState).into());
            }
            let hold = open_cas_hold(
                self.store.clone(),
                self.backup_id.clone(),
                None,
                self.caller_cancel.clone(),
                tokio::time::Instant::now()
                    + self
                        .prepare_budget
                        .deadline
                        .saturating_sub(self.prepared_at.elapsed()),
            )
            .await?;
            // The backup call also owns the hold after resume and snapshot
            // close. Request release through the same drain as explicit release.
            self.caller_cancel.link_child(&hold.proof.release);
            self.held_histories = Some((hold.proof.clone(), hold.witness.histories.clone()));
            Ok(Box::new(hold) as Box<dyn BackupHold>)
        })
    }

    pub(super) fn pause_owned(&mut self) -> PortFuture<'_, CanonicalPausedBackup> {
        Box::pin(async move {
            let (hold, _) = self
                .held_histories
                .as_ref()
                .ok_or_else(|| DomainError::validation(ValidationReason::InvalidState))?;
            let hold_release = hold.release.clone();
            if hold_release.is_cancelled() {
                if self.caller_cancel.is_cancelled() {
                    return Err(phase::closed());
                }
                return Err(DomainError::validation(ValidationReason::InvalidState).into());
            }

            let mut drv = self
                .driver
                .take()
                .ok_or_else(|| DomainError::validation(ValidationReason::InvalidState))?;

            let remaining = self
                .prepare_budget
                .deadline
                .saturating_sub(self.prepared_at.elapsed());
            let mut waiting_on_barrier = false;
            let result = wait_for_phase(
                remaining,
                &self.caller_cancel,
                &self.store.inner.backup_shutdown,
                async {
                    let guard = self.store.inner.writer_safe_point().await?;
                    let barrier = match &mut drv {
                        PreparedBackendDriver::Postgres(pg) => pg.barrier.as_mut(),
                        PreparedBackendDriver::Sqlite(_) => None,
                    };
                    if let Some(conn) = barrier {
                        waiting_on_barrier = true;
                        sqlx::query(PG_BACKUP_BARRIER_SQL)
                            .bind(true)
                            .execute(conn)
                            .await
                            .map_err(|err| {
                                internal_not_committed("pg_backup_barrier", err.to_string())
                            })?;
                    }
                    Ok::<_, PortError>(guard)
                },
            )
            .await;
            let safe_point = match result {
                Ok(value) => value,
                Err(error) => {
                    // Let the coordinator resume Control immediately. The
                    // preparation must acknowledge this cleanup on abort.
                    self.failed_pause = Some(self.store.inner.backup_executor.spawn(async move {
                        if let PreparedBackendDriver::Postgres(pg) = &drv
                            && waiting_on_barrier
                        {
                            pg.cancel_backend(pg.barrier_pid).await;
                        }
                        drv.abort().await
                    }));
                    return Err(error);
                }
            };
            let pg_barrier = match &mut drv {
                PreparedBackendDriver::Postgres(pg) => pg.barrier.take(),
                PreparedBackendDriver::Sqlite(_) => None,
            };

            let locks = Arc::new(std::sync::Mutex::new(Some(PauseLocks {
                local: Some(safe_point),
                database: pg_barrier,
            })));
            let weak = Arc::downgrade(&locks);
            let lifetime = self
                .prepare_budget
                .deadline
                .saturating_sub(self.prepared_at.elapsed());
            let shutdown = self.store.inner.backup_shutdown.clone();
            let cancel = self.caller_cancel.clone();
            let pin_failed = Cancellation::default();
            let failed = pin_failed.clone();
            let watchdog = self.store.inner.backup_executor.spawn(async move {
                let expired = tokio::select! {
                    biased;
                    () = failed.cancelled() => false,
                    () = tokio::time::sleep(lifetime) => true,
                    () = cancel.cancelled() => true,
                    () = shutdown.cancelled() => true,
                    () = hold_release.cancelled() => true,
                };
                let locks = weak
                    .upgrade()
                    .and_then(|locks| locks.lock().expect("backup pause").take());
                if let Some(mut locks) = locks {
                    drop(locks.local.take());
                    locks.release().await?;
                    if expired {
                        return Err(
                            DomainError::validation(ValidationReason::BudgetExceeded).into()
                        );
                    }
                }
                Ok(())
            });
            Ok(CanonicalPausedBackup {
                store: self.store.clone(),
                artifact_id: self.artifact_id.clone(),
                prepare_budget: self.prepare_budget,
                caller_cancel: self.caller_cancel.clone(),
                prepared_at: self.prepared_at,
                spool_dir: self.spool_dir.clone(),
                artifact_lease: self.artifact_lease.take(),
                locks,
                watchdog: Some(watchdog),
                held_histories: self.held_histories.take(),
                unpinned_driver: Some(drv),
                rejected_snapshot: None,
                pin_failed,
            })
        })
    }
}

impl CanonicalStore {
    pub(super) async fn prepare_source(
        &self,
        ctx: MaintenanceContext,
        backup: BackupId,
        budget: BackupBudget,
    ) -> Result<CanonicalPreparedBackup, PortError> {
        let store = self.clone();
        ctx.authority.require(ServicePurpose::Backup)?;
        if ctx.budget.cancellation.is_cancelled() {
            return Err(cancelled_not_committed(
                "backup_prepare_cancelled",
                "backup prepare cancelled",
            ));
        }
        if ctx.budget.remaining.is_zero() {
            return Err(deadline_not_committed(
                "backup_prepare_zero_budget",
                "backup prepare call budget expired",
            ));
        }
        let prepared_at = Instant::now();
        let mut budget = tighten_budget(store.default_backup_budget(), budget)?;
        budget.deadline = budget.deadline.min(ctx.budget.remaining);
        match (&store.inner.sql, budget.retention) {
            (SqlDriverState::Sqlite { .. }, BackupRetentionBudget::SqliteWal { .. })
            | (SqlDriverState::Postgres { .. }, BackupRetentionBudget::PostgresSnapshot { .. }) => {
            }
            _ => return Err(DomainError::validation(ValidationReason::ScopeMismatch).into()),
        }
        store.ensure_open()?;

        store.prepare_driver(ctx, backup, budget, prepared_at).await
    }

    async fn prepare_driver(
        self,
        ctx: MaintenanceContext,
        backup: BackupId,
        budget: BackupBudget,
        prepared_at: Instant,
    ) -> Result<CanonicalPreparedBackup, PortError> {
        let store = self;
        let setup_store = store.clone();
        let setup_cancel = ctx.budget.cancellation.clone();
        let setup_shutdown = store.inner.backup_shutdown.clone();
        let setup_deadline = prepared_at + budget.deadline;
        // Once submitted, always await directory recovery through completion so
        // `CanonicalRuntime::shutdown()` and `DataRootOwnerLock` cannot finish
        // while `staging/backups/` is still being mutated.
        let setup_rx = pool::spawn_io("prepare_backup_spool", move || {
            let spool_dir = resolve_spool_dir(&setup_store.inner)?;
            ownership::recover_directory(&setup_store, &spool_dir)?;
            if setup_shutdown.is_cancelled() {
                return Err(cancelled_not_committed(
                    "backup_shutdown",
                    "backup shutting down",
                ));
            }
            if setup_cancel.is_cancelled() {
                return Err(cancelled_not_committed(
                    "backup_cancelled",
                    "backup cancelled",
                ));
            }
            if Instant::now() >= setup_deadline {
                return Err(deadline_not_committed(
                    "backup_deadline",
                    "backup deadline expired",
                ));
            }
            let artifact_id = mint_artifact_id()?;
            let artifact_lease = ArtifactLease::create(&setup_store, &spool_dir, &artifact_id)?;
            Ok((spool_dir, artifact_id, artifact_lease))
        })?;
        let (spool_dir, artifact_id, artifact_lease) = setup_rx
            .await
            .map_err(|err| internal_not_committed("prepare_backup_spool", err.to_string()))??;
        if store.inner.backup_shutdown.is_cancelled() {
            let _ = ArtifactLease::discard(Some(artifact_lease.into_lease())).await;
            return Err(cancelled_not_committed(
                "backup_shutdown",
                "backup shutting down",
            ));
        }
        if ctx.budget.cancellation.is_cancelled() {
            let _ = ArtifactLease::discard(Some(artifact_lease.into_lease())).await;
            return Err(cancelled_not_committed(
                "backup_cancelled",
                "backup cancelled",
            ));
        }
        let tmp_path = spool_dir.join(format!("{}.tmp", artifact_id.as_str()));

        let (driver, artifact_lease) = match (&store.inner.config.sql, &store.inner.sql) {
            (SqlBackendConfig::Sqlite { data_root, .. }, SqlDriverState::Sqlite { .. }) => {
                let src_path = data_root.canonical();
                let remaining = budget.deadline.saturating_sub(prepared_at.elapsed());
                // A cancelled preparation can leave native initialization in flight.
                // Track the thread through its last database and staging-file access.
                let (finished, completion) = tokio::sync::oneshot::channel();
                if !spawn_cleanup_task_if_open(&store.inner, async move {
                    let _ = completion.await;
                }) {
                    let _ = ArtifactLease::discard(Some(artifact_lease.into_lease())).await;
                    return Err(cancelled_not_committed(
                        "backup_shutdown",
                        "backup shutting down",
                    ));
                }
                let worker_shutdown = store.inner.backup_shutdown.clone();
                let mut init_rx = pool::spawn_io("sqlite_prepare_worker", move || {
                    let worker = SqliteBackupWorkerHandle::spawn(
                        src_path,
                        tmp_path,
                        worker_shutdown,
                        finished,
                    )?;
                    Ok((worker, artifact_lease))
                })?;
                let prepared = wait_for_phase(
                    remaining,
                    &ctx.budget.cancellation,
                    &store.inner.backup_shutdown,
                    async { Ok::<_, PortError>((&mut init_rx).await) },
                )
                .await;
                match prepared {
                    Ok(Ok(Ok((worker, lease)))) => (PreparedBackendDriver::Sqlite(worker), lease),
                    Ok(Ok(Err(error))) => return Err(error),
                    Ok(Err(err)) => {
                        return Err(internal_not_committed(
                            "sqlite_prepare_worker",
                            err.to_string(),
                        ));
                    }
                    Err(error) => {
                        if let Ok(Ok((mut worker, lease))) = init_rx.await {
                            worker.abort_and_join().await;
                            let _ = ArtifactLease::discard(Some(lease.into_lease())).await;
                        }
                        return Err(error);
                    }
                }
            }
            (_, SqlDriverState::Postgres { .. }) => {
                let BackupRetentionBudget::PostgresSnapshot { max_age } = budget.retention else {
                    let _ = ArtifactLease::discard(Some(artifact_lease.into_lease())).await;
                    return Err(DomainError::validation(ValidationReason::ScopeMismatch).into());
                };
                let remaining = budget.deadline.saturating_sub(prepared_at.elapsed());
                let conns = wait_for_phase(
                    remaining,
                    &ctx.budget.cancellation,
                    &store.inner.backup_shutdown,
                    async {
                        tokio::try_join!(
                            open_backup_connection(&store),
                            open_backup_connection(&store)
                        )
                    },
                )
                .await;
                let (mut source, mut barrier) = match conns {
                    Ok(pair) => pair,
                    Err(error) => {
                        let _ = ArtifactLease::discard(Some(artifact_lease.into_lease())).await;
                        return Err(error);
                    }
                };
                let remaining = budget.deadline.saturating_sub(prepared_at.elapsed());
                let prepared = wait_for_phase(
                    remaining,
                    &ctx.budget.cancellation,
                    &store.inner.backup_shutdown,
                    async {
                        tokio::try_join!(
                            warm_pg_backup_connection(
                                &mut source,
                                &artifact_id,
                                remaining,
                                max_age
                            ),
                            warm_pg_backup_barrier(&mut barrier, &artifact_id, remaining)
                        )
                    },
                )
                .await;
                let tmp_create = tmp_path.clone();
                let created = match prepared {
                    Ok(pids) => {
                        pool::run_io("create_pg_backup_tmp", move || {
                            let tmp_file = create_private_tmp_file(&tmp_create)?;
                            Ok((pids, tmp_file))
                        })
                        .await
                    }
                    Err(err) => Err(err),
                };
                let ((backend_pid, barrier_pid), tmp_file) = match created {
                    Ok(pair) => pair,
                    Err(error) => {
                        let _ = tokio::join!(
                            rollback_backup_connection(&mut source, "pg_backup_prepare_source"),
                            rollback_backup_connection(&mut barrier, "pg_backup_prepare_barrier"),
                        );
                        let _ = ArtifactLease::discard(Some(artifact_lease.into_lease())).await;
                        return Err(error);
                    }
                };
                (
                    PreparedBackendDriver::Postgres(PgPreparedSource {
                        source: Some(source),
                        store: store.clone(),
                        backend_pid,
                        generation: artifact_id.clone(),
                        barrier: Some(barrier),
                        barrier_pid,
                        pinned_at: None,
                        tmp_path,
                        tmp_file: Some(tmp_file),
                        rollback_failure: None,
                    }),
                    artifact_lease,
                )
            }
            _ => {
                return Err(internal_not_committed(
                    "backup_driver_mismatch",
                    "SQL config and runtime state mismatch",
                ));
            }
        };

        Ok(CanonicalPreparedBackup {
            store,
            backup_id: backup,
            artifact_id,
            prepared_at,
            prepare_budget: budget,
            caller_cancel: ctx.budget.cancellation,
            spool_dir,
            artifact_lease: Some(artifact_lease.into_lease()),
            driver: Some(driver),
            held_histories: None,
            failed_pause: None,
        })
    }
}

impl CanonicalStore {
    /// Prepare the Canonical participant for a paired Control and Canonical capture.
    pub fn prepare_paired_backup(
        &self,
        ctx: MaintenanceContext,
        backup: BackupId,
        budget: BackupBudget,
    ) -> PortFuture<'static, BackupPreparation> {
        phase::prepare(self.clone(), ctx, backup, budget)
    }
}

impl BackupParticipantPort for CanonicalStore {
    fn prepare(
        &self,
        ctx: MaintenanceContext,
        backup: BackupId,
        budget: BackupBudget,
    ) -> PortFuture<'_, Box<dyn PreparedBackup>> {
        let prepared = self.prepare_paired_backup(ctx, backup, budget);
        Box::pin(async move { prepared.await.map(BackupPreparation::into_port) })
    }

    fn restore_cursors(
        &self,
        ctx: MaintenanceContext,
        mut restored: Vec<ChangeCursor>,
    ) -> PortFuture<'_, ()> {
        let store = self.clone();
        Box::pin(async move {
            let started = Instant::now();
            ctx.authority.require(ServicePurpose::Restore)?;
            if ctx.budget.cancellation.is_cancelled() {
                return Err(cancelled_not_committed(
                    "restore_cursors_cancelled",
                    "restore_cursors cancelled",
                ));
            }
            if ctx.budget.remaining.is_zero() {
                return Err(deadline_not_committed(
                    "restore_cursors_zero_budget",
                    "restore_cursors call budget expired",
                ));
            }
            store.ensure_open()?;

            if restored.is_empty() {
                return Ok(());
            }

            // Lock Spaces in a stable order across independent PostgreSQL runtimes.
            restored.sort_unstable_by(|a, b| a.scope.space_id.cmp(&b.scope.space_id));
            if restored
                .windows(2)
                .any(|pair| pair[0].scope.space_id == pair[1].scope.space_id)
            {
                return Err(DomainError::validation(ValidationReason::InvalidCutoff).into());
            }

            let mut budget = ctx.budget;
            budget.remaining = budget.remaining.saturating_sub(started.elapsed());
            restore::run(&store, budget, restored).await
        })
    }
}
