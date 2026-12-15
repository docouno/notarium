use crate::support;

use notarium_canonical::{CanonicalConfig, CanonicalRuntime, CanonicalStore, CreateSpaceSpec};
use notarium_core::{
    auth::SpaceKind,
    error::{PortError, ValidationReason},
    ids::{ArtifactId, BackupId, LeaseEpoch, SpaceSeq},
    ports::{
        BackupHold, BackupParticipantPort, BackupSnapshot, Cancellation, PausedBackup, PortFuture,
        PreparedBackup, ServicePurpose,
    },
};
use std::{
    fs::{self, File, OpenOptions},
    path::Path,
    sync::mpsc,
    time::Duration,
};
use support::{StorageTestFixtures, TempDataRoot, maintenance_ctx, sample_installation_id};
use tokio::sync::oneshot;

fn executor() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_current_thread()
        .max_blocking_threads(1)
        .enable_all()
        .build()
        .unwrap()
}

async fn write_space(store: &CanonicalStore, id: u8) {
    store
        .create_space(CreateSpaceSpec {
            space_id: support::sample_space_id(id),
            incarnation: support::sample_incarnation(id),
            root_folder_id: support::sample_folder_id(id),
            slug: format!("during-copy-{id}"),
            kind: SpaceKind::Shared,
            owner: support::sample_principal_id(id),
            active_epoch: LeaseEpoch::new(1).unwrap(),
            initial_last_seq: SpaceSeq::ZERO,
            created_at: None,
        })
        .await
        .unwrap();
}

async fn check_cleanup_waits(
    store: &CanonicalStore,
    dir: &Path,
    seed: u8,
    resumed: Option<oneshot::Receiver<()>>,
    finish: impl Future<Output = Result<(), PortError>> + Send + 'static,
) {
    let marker = fs::read_dir(dir)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .find(|path| path.extension().is_some_and(|ext| ext == "pending"))
        .unwrap();
    // Pause inside artifact file removal so writer barriers must already be
    // released while the marker is still locked on both SQLite and PostgreSQL.
    let (waiting, release) = super::ownership::stall_cleanup(dir);
    let mut finishing = tokio::spawn(finish);
    if let Some(resumed) = resumed {
        tokio::time::timeout(Duration::from_secs(2), resumed)
            .await
            .expect("writers must resume while cleanup is blocked")
            .unwrap();
    }
    tokio::time::timeout(Duration::from_secs(2), waiting)
        .await
        .expect("cleanup must reach artifact removal")
        .unwrap();
    assert!(
        tokio::time::timeout(Duration::from_millis(25), &mut finishing)
            .await
            .is_err()
    );
    write_space(store, seed).await;
    assert!(!finishing.is_finished());
    assert!(marker.with_extension("tmp").is_file());
    assert!(matches!(
        File::open(&marker).unwrap().try_lock(),
        Err(fs::TryLockError::WouldBlock)
    ));
    release.send(()).unwrap();
    finishing.await.unwrap().unwrap();
    assert!(fs::read_dir(dir).unwrap().next().is_none());
}

#[test]
fn unpublished_artifacts_wait_for_cleanup_without_blocking_timers_or_writes() {
    enum End {
        Close,
        Cancel,
        InvalidBudget,
    }

    executor().block_on(async {
        let fixtures = StorageTestFixtures::load_required();
        let schema = fixtures.fresh_pg_schema();
        let root = TempDataRoot::new("unpublished");
        let installation = sample_installation_id(5);
        for config in [
            CanonicalConfig::local_default(installation.clone(), root.data_root()),
            fixtures.open_pg_s3_config(installation, &schema).await,
        ] {
            let (store, runtime) = CanonicalRuntime::open(config).await.unwrap();
            let dir = root.path().join("unpublished");
            store.set_backup_spool_dir(dir.clone());
            let budget = store.default_backup_budget();
            let prepare = |id| {
                store.prepare(
                    maintenance_ctx(ServicePurpose::Backup),
                    BackupId::from_bytes([id; 16]),
                    budget,
                )
            };
            let prepared = prepare(1).await.unwrap();
            check_cleanup_waits(&store, &dir, 1, None, prepared.abort()).await;

            for (id, end) in [(4, End::Close), (5, End::Cancel), (6, End::InvalidBudget)] {
                let mut prepared = prepare(id).await.unwrap();
                let hold = prepared.acquire_hold().await.unwrap();
                let mut pause = prepared.pause_writes().await.unwrap();
                let mut snapshot = pause.open_cut().await.unwrap();
                support::assert_validation_err(
                    &pause.open_cut().await.map(drop),
                    ValidationReason::InvalidState,
                );
                pause.resume().await.unwrap();
                check_cleanup_waits(&store, &dir, id, None, async move {
                    let cancellation = Cancellation::default();
                    match end {
                        End::Close => {}
                        End::Cancel => {
                            cancellation.cancel();
                            let result = snapshot.spool(budget, cancellation).await;
                            assert!(matches!(result, Err(PortError::Cancelled(_))));
                        }
                        End::InvalidBudget => {
                            let mut limit = budget;
                            limit.max_spool_bytes = 0;
                            let result = snapshot.spool(limit, cancellation).await;
                            support::assert_validation_err(
                                &result,
                                ValidationReason::BudgetExceeded,
                            );
                        }
                    }
                    snapshot.close().await
                })
                .await;
                hold.release().await.unwrap();
                prepared.abort().await.unwrap();
            }
            runtime.shutdown().await.unwrap();
        }
        fixtures.drop_pg_schema(&schema).await;
    });
}

struct ControlPeer {
    pin: Option<PendingPin>,
    cancel_on_pause: bool,
}

struct PendingPin {
    cancellation: Cancellation,
    resumed: oneshot::Sender<()>,
}

impl PreparedBackup for ControlPeer {
    fn acquire_hold(&mut self) -> PortFuture<'_, Box<dyn BackupHold>> {
        unreachable!("the peer hold was acquired before capture")
    }

    fn pause_writes(&mut self) -> PortFuture<'_, Box<dyn PausedBackup>> {
        Box::pin(async move {
            let pin = self.pin.take().unwrap();
            if self.cancel_on_pause {
                pin.cancellation.cancel();
            }
            Ok(Box::new(pin) as Box<dyn PausedBackup>)
        })
    }

    fn abort(self: Box<Self>) -> PortFuture<'static, ()> {
        Box::pin(async { Ok(()) })
    }
}

impl PausedBackup for PendingPin {
    fn open_cut(&mut self) -> PortFuture<'_, Box<dyn BackupSnapshot>> {
        Box::pin(async move {
            // Wait until Canonical reports its pin failure to the pair.
            self.cancellation.cancelled().await;
            Err(super::cancelled_not_committed(
                "peer_pin",
                "peer pin cancelled",
            ))
        })
    }

    fn resume(self: Box<Self>) -> PortFuture<'static, ()> {
        Box::pin(async move {
            self.resumed.send(()).unwrap();
            Ok(())
        })
    }
}

#[test]
fn rejected_pins_release_writers_before_cleanup_on_both_profiles() {
    executor().block_on(async {
        let fixtures = StorageTestFixtures::load_required();
        let schema = fixtures.fresh_pg_schema();
        let root = TempDataRoot::new("pin-failure");
        let installation = sample_installation_id(7);
        for config in [
            CanonicalConfig::local_default(installation.clone(), root.data_root()),
            fixtures.open_pg_s3_config(installation, &schema).await,
        ] {
            let (store, runtime) = CanonicalRuntime::open(config).await.unwrap();
            let dir = root.path().join("pin-failure");
            store.set_backup_spool_dir(dir.clone());
            let budget = store.default_backup_budget();
            write_space(&store, 1).await;
            // Reject once during the SQL pin and once after reading a valid
            // witness whose Space set differs from the original hold.
            for id in [2, 5] {
                let context = maintenance_ctx(ServicePurpose::Backup);
                let external = context.budget.cancellation.clone();
                let mut prepared = store.prepare(context, BackupId::from_bytes([id; 16]), budget).await.unwrap();
                let hold = prepared.acquire_hold().await.unwrap();
                if id == 2 {
                    store.execute_diagnostic_write_sql_for_test(
                        "INSERT INTO blob_retirements (space_id, retirement_id, history_incarnation, owner_epoch, reason, status, created_at_ms)
                         SELECT space_id, 'staging', history_incarnation, active_epoch, 'gc', 'pending', 0 FROM spaces"
                    ).await.unwrap();
                } else {
                    write_space(&store, id).await;
                }
                let mut pause = prepared.pause_writes().await.unwrap();
                let (resumed, observed) = oneshot::channel();
                let writer = store.clone();
                check_cleanup_waits(&store, &dir, id + 2, Some(observed), async move {
                    assert!(matches!(pause.open_cut().await, Err(PortError::Unavailable(_))));
                    support::assert_validation_err(
                        &pause.open_cut().await.map(drop),
                        ValidationReason::InvalidState,
                    );
                    write_space(&writer, id + 1).await;
                    resumed.send(()).unwrap();
                    pause.resume().await
                }).await;
                assert!(!external.is_cancelled());
                hold.release().await.unwrap();
                prepared.abort().await.unwrap();
                if id == 2 {
                    store.execute_diagnostic_write_sql_for_test(
                        "UPDATE blob_retirements SET status='completed'"
                    ).await.unwrap();
                }
            }

            // A peer already at its safe point must resume promptly if
            // Canonical fails either to pause or to validate the pinned cut.
            for (id, cancel_on_pause) in [(8, true), (10, false)] {
                let mut context = maintenance_ctx(ServicePurpose::Backup);
                let external = context.budget.cancellation.clone();
                context.budget.cancellation = external.child();
                let mut prepared = store.prepare_paired_backup(
                    context.clone(), BackupId::from_bytes([id; 16]), budget,
                ).await.unwrap();
                let hold = prepared.acquire_hold().await.unwrap();
                if !cancel_on_pause {
                    write_space(&store, id).await;
                }
                let (resumed, observed) = oneshot::channel();
                let peer = Box::new(ControlPeer {
                    pin: Some(PendingPin {
                        cancellation: context.budget.cancellation.clone(),
                        resumed,
                    }),
                    cancel_on_pause,
                });
                check_cleanup_waits(&store, &dir, id + 1, Some(observed), async move {
                    let result = prepared.capture_paired(peer, context.budget).await;
                    if cancel_on_pause {
                        assert!(matches!(result, Err(PortError::Cancelled(_))));
                    } else {
                        assert!(matches!(result, Err(PortError::Unavailable(_))));
                    }
                    prepared.abort().await
                }).await;
                assert!(!external.is_cancelled());
                hold.release().await.unwrap();
            }
            runtime.shutdown().await.unwrap();
        }
        fixtures.drop_pg_schema(&schema).await;
    });
}

// A pipe replaces one private file to force a real blocking system call.
// The peer's watchdog also releases a regressed, blocked executor.
fn pipe(path: &Path) {
    assert!(
        std::process::Command::new("mkfifo")
            .arg(path)
            .status()
            .unwrap()
            .success()
    );
}

#[test]
fn shutdown_drains_stalled_directory_recovery_without_blocking_the_executor() {
    executor().block_on(async {
        use std::io::Write;
        use std::os::unix::fs::OpenOptionsExt;

        let root = TempDataRoot::new("prepare-io");
        let (store, runtime) = CanonicalRuntime::open(CanonicalConfig::local_default(
            sample_installation_id(1),
            root.data_root(),
        ))
        .await
        .unwrap();
        let budget = store.default_backup_budget();
        // Initialization itself uses the single blocking thread.
        let context = maintenance_ctx(ServicePurpose::Backup);
        let id = BackupId::from_bytes([1; 16]);
        store
            .prepare(context.clone(), id.clone(), budget)
            .await
            .unwrap()
            .abort()
            .await
            .unwrap();

        let dir = root.data_root().staging().join("backups");
        // 1. A planted FIFO at `<id>.pending` is rejected immediately without
        //    blocking (`O_NONBLOCK` + regular-file check).
        let fifo_marker = dir.join(format!(
            "{}.pending",
            ArtifactId::from_bytes([0x22; 16]).as_str()
        ));
        pipe(&fifo_marker);
        assert!(
            tokio::time::timeout(
                Duration::from_secs(2),
                store.prepare_paired_backup(context.clone(), id.clone(), budget)
            )
            .await
            .expect("FIFO pending marker must fail without blocking")
            .is_err()
        );
        fs::remove_file(&fifo_marker).unwrap();

        // 2. A legitimate private `.pending` marker whose recovery stalls on
        //    blocking I/O must not block the async executor and must drain
        //    before `runtime.shutdown()` returns.
        let marker = dir.join(format!(
            "{}.pending",
            ArtifactId::from_bytes([2; 16]).as_str()
        ));
        let mut marker_file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&marker)
            .unwrap();
        marker_file
            .write_all(sample_installation_id(1).as_str().as_bytes())
            .unwrap();
        drop(marker_file);

        let (waiting, release) = super::ownership::stall_cleanup(&dir);
        let prepare = tokio::spawn(store.prepare_paired_backup(context, id, budget));
        tokio::time::timeout(Duration::from_secs(10), waiting)
            .await
            .unwrap()
            .unwrap();
        tokio::task::spawn_blocking(|| ()).await.unwrap();
        let mut stopping = tokio::spawn(runtime.shutdown());
        assert!(
            tokio::time::timeout(Duration::from_millis(25), &mut stopping)
                .await
                .is_err()
        );
        release.send(()).unwrap();
        assert!(prepare.await.unwrap().is_err());
        stopping.await.unwrap().unwrap();
        assert!(fs::read_dir(dir).unwrap().next().is_none());
    });
}

#[test]
fn postgres_spool_keeps_writes_and_timers_live_and_settles_after_cancel() {
    executor().block_on(async {
        let fixtures = StorageTestFixtures::load_required();
        let schema = fixtures.fresh_pg_schema();
        let config = fixtures
            .open_pg_s3_config(sample_installation_id(2), &schema)
            .await;
        let (store, runtime) = CanonicalRuntime::open(config).await.unwrap();
        let root = TempDataRoot::new("pg-spool-io");
        let dir = root.path().join("backups");
        store.set_backup_spool_dir(dir.clone());
        // Ensure streamed data exceeds a single write buffer.
        write_space(&store, 1).await;
        sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
            "UPDATE {schema}.spaces SET settings_json = repeat('x', 2097152)"
        )))
        .execute(&mut fixtures.open_raw_pg().await)
        .await
        .unwrap();

        let budget = store.default_backup_budget();
        let mut prepared = store
            .prepare(
                maintenance_ctx(ServicePurpose::Backup),
                BackupId::from_bytes([3; 16]),
                budget,
            )
            .await
            .unwrap();
        let hold = prepared.acquire_hold().await.unwrap();
        let mut paused = prepared.pause_writes().await.unwrap();
        let mut snapshot = paused.open_cut().await.unwrap();
        paused.resume().await.unwrap();
        let path = fs::read_dir(&dir)
            .unwrap()
            .map(|e| e.unwrap().path())
            .find(|path| path.extension().is_some_and(|ext| ext == "tmp"))
            .unwrap();
        let (writing, release) = super::pg_spool::stall_pg_spool_write(&path);
        let cancel = Cancellation::default();
        let token = cancel.clone();
        let mut spooling = tokio::spawn(async move {
            let result = snapshot.spool(budget, token).await;
            snapshot.close().await.unwrap();
            result
        });
        tokio::time::timeout(Duration::from_secs(10), writing)
            .await
            .unwrap()
            .unwrap();
        write_space(&store, 4).await;
        cancel.cancel();
        assert!(
            tokio::time::timeout(Duration::from_millis(25), &mut spooling)
                .await
                .is_err()
        );
        release.send(()).unwrap();
        assert!(matches!(
            spooling.await.unwrap(),
            Err(PortError::Cancelled(_))
        ));
        hold.release().await.unwrap();
        prepared.abort().await.unwrap();
        runtime.shutdown().await.unwrap();
        assert!(fs::read_dir(dir).unwrap().next().is_none());
        fixtures.drop_pg_schema(&schema).await;
    });
}

#[test]
fn caller_cancellation_drains_active_copies_before_releasing_holds() {
    use super::retention_tests::{Point, stall};

    executor().block_on(async {
        let fixtures = StorageTestFixtures::load_required();
        let schema = fixtures.fresh_pg_schema();
        let root = TempDataRoot::new("cancel-active-copy");
        let installation = sample_installation_id(8);
        for (config, point) in [
            (
                CanonicalConfig::local_default(installation.clone(), root.data_root()),
                Point::Synced,
            ),
            (
                fixtures.open_pg_s3_config(installation, &schema).await,
                Point::PostgresFlushed,
            ),
        ] {
            let (store, runtime) = CanonicalRuntime::open(config).await.unwrap();
            let dir = root.path().join("cancel-active-copy");
            store.set_backup_spool_dir(dir.clone());
            write_space(&store, 1).await;
            let ctx = maintenance_ctx(ServicePurpose::Backup);
            let cancel = ctx.budget.cancellation.clone();
            let budget = store.default_backup_budget();
            let mut prepared = store
                .prepare(ctx, BackupId::from_bytes([1; 16]), budget)
                .await
                .unwrap();
            let hold = prepared.acquire_hold().await.unwrap();
            let mut pause = prepared.pause_writes().await.unwrap();
            let mut snapshot = pause.open_cut().await.unwrap();
            pause.resume().await.unwrap();
            drop(prepared);

            let (waiting, resume) = stall(&dir, point);
            let (result, ()) =
                tokio::join!(snapshot.spool(budget, Cancellation::default()), async {
                    tokio::time::timeout(Duration::from_secs(5), waiting)
                        .await
                        .unwrap()
                        .unwrap();
                    cancel.cancel();
                    let mut releasing = hold.release();
                    assert!(
                        tokio::time::timeout(Duration::from_millis(25), &mut releasing)
                            .await
                            .is_err()
                    );
                    assert_eq!(
                        store
                            .execute_diagnostic_read_sql_for_test(
                                None,
                                "SELECT COUNT(*) FROM backup_holds"
                            )
                            .await
                            .unwrap(),
                        1,
                    );
                    resume.send(()).unwrap();
                    releasing.await.unwrap();
                });
            assert!(matches!(result, Err(PortError::Cancelled(_))));
            snapshot.close().await.unwrap();
            assert!(fs::read_dir(dir).unwrap().next().is_none());
            runtime.shutdown().await.unwrap();
        }
        fixtures.drop_pg_schema(&schema).await;
    });
}

#[test]
fn temporary_spool_close_completes_with_occupied_blocking_pool() {
    executor().block_on(async {
        let fixtures = StorageTestFixtures::load_required();
        let schema = fixtures.fresh_pg_schema();
        let root = TempDataRoot::new("spool-close-occupied");
        let installation = sample_installation_id(9);
        for (idx, config) in [
            CanonicalConfig::local_default(installation.clone(), root.data_root()),
            fixtures.open_pg_s3_config(installation, &schema).await,
        ]
        .into_iter()
        .enumerate()
        {
            let (store, runtime) = CanonicalRuntime::open(config).await.unwrap();
            let dir = root.path().join(format!("spool-close-{idx}"));
            store.set_backup_spool_dir(dir.clone());
            let budget = store.default_backup_budget();
            let (release, wait) = mpsc::channel();
            let (started, occupied) = oneshot::channel();
            let blocker = tokio::task::spawn_blocking(move || {
                started.send(()).unwrap();
                wait.recv_timeout(Duration::from_secs(20))
            });
            occupied.await.unwrap();

            let capture = || async {
                let mut prepared = store
                    .prepare(
                        maintenance_ctx(ServicePurpose::Backup),
                        BackupId::from_bytes([(idx as u8) + 1; 16]),
                        budget,
                    )
                    .await
                    .unwrap();
                let hold = prepared.acquire_hold().await.unwrap();
                let mut pause = prepared.pause_writes().await.unwrap();
                let mut snapshot = pause.open_cut().await.unwrap();
                pause.resume().await.unwrap();
                let spool = snapshot
                    .spool(budget, Cancellation::default())
                    .await
                    .unwrap();
                snapshot.close().await.unwrap();
                hold.release().await.unwrap();
                prepared.abort().await.unwrap();
                spool
            };
            for explicit in [true, false] {
                tokio::time::timeout(Duration::from_secs(5), async {
                    let spool = capture().await;
                    let path = spool.path().to_owned();
                    let marker = File::open(path.with_extension("pending")).unwrap();
                    let (waiting, resume) = super::ownership::stall_cleanup(&dir);
                    let closing = if explicit {
                        let mut closing = Box::pin(spool.close());
                        assert!(futures_util::poll!(&mut closing).is_pending());
                        Some(closing)
                    } else {
                        drop(spool);
                        None
                    };
                    waiting.await.unwrap();
                    assert!(path.is_file());
                    assert!(matches!(
                        marker.try_lock(),
                        Err(fs::TryLockError::WouldBlock)
                    ));
                    resume.send(()).unwrap();
                    if let Some(closing) = closing {
                        closing.await.unwrap();
                    } else {
                        // The detached worker releases the marker after its final sync.
                        loop {
                            match marker.try_lock() {
                                Ok(()) => break,
                                Err(fs::TryLockError::WouldBlock) => tokio::task::yield_now().await,
                                Err(fs::TryLockError::Error(err)) => panic!("marker lock: {err}"),
                            }
                        }
                    }
                    assert!(fs::read_dir(&dir).unwrap().next().is_none());
                })
                .await
                .expect("spool cleanup must not use the caller's Tokio blocking pool");
            }
            release.send(()).unwrap();
            blocker.await.unwrap().unwrap();
            runtime.shutdown().await.unwrap();
        }
        fixtures.drop_pg_schema(&schema).await;
    });
}

#[tokio::test]
async fn sqlite_prepare_spawn_failure_returns_error_without_panicking() {
    let root = TempDataRoot::new("prepare-spawn-fail");
    let data_root = root.data_root();
    let (store, runtime) = CanonicalRuntime::open(CanonicalConfig::local_default(
        sample_installation_id(0x77),
        data_root.clone(),
    ))
    .await
    .unwrap();
    let dir = root.path().join("spool-spawn-fail");
    store.set_backup_spool_dir(dir.clone());
    // Unlink the underlying canonical.sqlite file so SqliteBackupWorkerHandle::spawn
    // fails cleanly instead of panicking on a double-polled init_rx oneshot.
    fs::remove_file(data_root.canonical()).unwrap();

    let err = store
        .prepare(
            maintenance_ctx(ServicePurpose::Backup),
            BackupId::from_bytes([0x77; 16]),
            store.default_backup_budget(),
        )
        .await
        .err()
        .expect("prepare must fail when canonical.sqlite is missing");
    assert!(
        matches!(err, PortError::Internal(_)),
        "expected clean Internal error from sqlite worker spawn failure, got {err:?}"
    );
    assert!(
        fs::read_dir(&dir).unwrap().next().is_none(),
        "failed prepare must clean up its .pending/.tmp files"
    );
    runtime.shutdown().await.unwrap();
}
