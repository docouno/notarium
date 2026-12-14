use super::*;
use crate::{
    keyring::KeyringLocation,
    service::AuthenticationMode,
    store::{statements::execute, target::TargetRecord},
    test_support::{Fixture, budget, command, empty},
};
use notarium_core::{
    auth::{SpaceKind, SpaceLifecycle},
    model::HistoryScope,
};
use std::{
    fs,
    path::PathBuf,
    sync::atomic::Ordering,
    time::{Instant, SystemTime, UNIX_EPOCH},
};

pub(super) fn context(purpose: ServicePurpose) -> MaintenanceContext {
    MaintenanceContext {
        authority: ServiceAuthority::admit(purpose),
        budget: budget(),
    }
}
pub(super) async fn fixture(pg: bool, label: &str) -> (Fixture, ControlBackup, DataRoot) {
    let fixture = Fixture::new(pg, label).await;
    let mut tx = fixture
        .store
        .write(OperationBudget::new(budget()))
        .await
        .unwrap();
    let vector: serde_json::Value =
        serde_json::from_str(include_str!("../../tests/fixtures/keyring/vectors.json")).unwrap();
    execute!(tx.inner_mut(),"INSERT INTO secret_keyring(key_id,key_hash,generation,state,canary,created_at) VALUES($1,$2,1,'active',$3,0)","INSERT INTO v1_control.secret_keyring(key_id,key_hash,generation,state,canary,created_at) VALUES($1,$2,1,'active',$3,0)";vector["keyId"].as_str().unwrap(),vector["keyHash"].as_str().unwrap(),vector["canaryEnvelope"].as_str().unwrap()).unwrap();
    execute!(tx.inner_mut(),"INSERT INTO users(user_id,username,display_name,created_at) VALUES($1,'backup','before',0)","INSERT INTO v1_control.users(user_id,username,display_name,created_at) VALUES($1,'backup','before',0)";PrincipalId::from_bytes([1;16]).as_str()).unwrap();
    tx.commit().await.unwrap();
    let data = DataRoot::new(fixture.root.clone().unwrap_or_else(|| {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let path = PathBuf::from(std::env::var_os("CARGO_TARGET_DIR").unwrap())
            .join(format!("control-tests/backup-{label}-{unique}"));
        fs::create_dir_all(&path).unwrap();
        path
    }));
    let keyring = Keyring::open(
        fixture.store.clone(),
        KeyringLocation::External(
            PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/keyring/native"),
        ),
        budget(),
    )
    .await
    .unwrap();
    let participant = ControlBackup::new(
        fixture.store.clone(),
        keyring,
        data.clone(),
        BackupConfig::default(),
    )
    .unwrap();
    (fixture, participant, data)
}
pub(super) async fn update(store: ControlStore, name: &str) {
    let mut tx = store.write(OperationBudget::new(budget())).await.unwrap();
    execute!(tx.inner_mut(),"UPDATE users SET display_name=$1 WHERE username='backup'","UPDATE v1_control.users SET display_name=$1 WHERE username='backup'";name).unwrap();
    tx.commit().await.unwrap();
}
pub(super) async fn idle(participant: &ControlBackup) {
    let until = Instant::now() + Duration::from_secs(5);
    while participant.admission.available_permits() != 1 {
        assert!(
            Instant::now() < until,
            "backup owner did not acknowledge cleanup"
        );
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
}
fn incomplete(data: &DataRoot) -> usize {
    fs::read_dir(data.staging().join("control"))
        .unwrap()
        .filter_map(Result::ok)
        .filter(|entry| {
            let name = entry.file_name();
            let name = name.to_string_lossy();
            name.ends_with(".partial") || name.ends_with(".pending")
        })
        .count()
}

#[tokio::test]
async fn resume_without_a_cut_waits_for_cleanup_before_readmission() {
    use crate::store::fence::FileFence;
    use std::task::{Context, Waker};

    let _guard = crate::TEST_RESOURCE_LOCK.lock().await;
    for pg in [false, true] {
        let (fixture, participant, data) = fixture(pg, "backup_no_cut").await;
        let limits = participant.default_budget();
        let backup = BackupId::from_bytes([60; 16]);
        for cancelled in [false, true] {
            let ctx = context(ServicePurpose::Backup);
            let cancel = ctx.budget.cancellation.clone();
            let mut prepared = participant
                .prepare(ctx, backup.clone(), limits)
                .await
                .unwrap();
            let hold = prepared.acquire_hold().await.unwrap();
            let pause = prepared.pause_writes().await.unwrap();

            let metrics = participant.metrics.clone();
            let owner = data.staging().join("control/owner.lock");
            let resume = tokio::task::spawn_blocking(move || {
                // Stop cleanup before the permit is released. Taking the artifact
                // lock proves the worker has already processed the resume or abort.
                let _metrics = metrics.lock().unwrap();
                if cancelled {
                    cancel.cancel();
                }
                let mut resume = pause.resume();
                let mut cx = Context::from_waker(Waker::noop());
                assert!(resume.as_mut().poll(&mut cx).is_pending());
                let deadline = OperationBudget::new(budget());
                let _owner =
                    FileFence::acquire(&owner, true, || deadline.check(CommitEffect::NotCommitted))
                        .unwrap();
                assert!(resume.as_mut().poll(&mut cx).is_pending());
                resume
            })
            .await
            .unwrap();
            if cancelled {
                assert!(matches!(resume.await, Err(PortError::Cancelled(_))));
            } else {
                resume.await.unwrap();
            }
            assert_eq!(participant.admission.available_permits(), 1);
            assert_eq!(incomplete(&data), 0);
            prepared.abort().await.unwrap();
            hold.release().await.unwrap();
        }
        drop(participant);
        fixture.close().await;
        if pg {
            fs::remove_dir_all(data.root()).unwrap();
        }
    }
}

#[tokio::test]
async fn temporary_spool_outlives_its_worker_and_is_reclaimed_by_the_last_reader() {
    let _guard = crate::TEST_RESOURCE_LOCK.lock().await;
    for pg in [false, true] {
        let (fixture, participant, data) = fixture(pg, "backup_temporary_lease").await;
        let limits = participant.default_budget();
        let mut prepared = participant
            .prepare(
                context(ServicePurpose::Backup),
                BackupId::from_bytes([61; 16]),
                limits,
            )
            .await
            .unwrap();
        let hold = prepared.acquire_hold().await.unwrap();
        let mut pause = prepared.pause_writes().await.unwrap();
        let mut snapshot = pause.open_cut().await.unwrap();
        pause.resume().await.unwrap();
        let spool = snapshot
            .spool(limits, Cancellation::default())
            .await
            .unwrap();
        snapshot.close().await.unwrap();
        hold.release().await.unwrap();
        idle(&participant).await;
        let reader = spool.clone();
        let path = spool.path().to_owned();
        let debug = format!("{spool:?}");
        assert!(
            !debug.contains(&path.to_string_lossy().into_owned()),
            "TemporaryBackupSpool Debug must not leak raw host paths: {debug}"
        );
        spool.close().await.unwrap();

        let next = participant
            .prepare(
                context(ServicePurpose::Backup),
                BackupId::from_bytes([62; 16]),
                limits,
            )
            .await
            .unwrap();
        assert_eq!(fs::metadata(&path).unwrap().len(), reader.receipt().bytes);
        next.abort().await.unwrap();
        let resume = artifacts::stall_spool_cleanup();
        let mut closing = Box::pin(reader.close());
        assert!(futures_util::poll!(&mut closing).is_pending());
        assert!(path.exists());
        resume.await;
        closing.await.unwrap();
        assert!(!path.exists());
        assert_eq!(incomplete(&data), 0);
        drop(participant);
        fixture.close().await;
        if pg {
            fs::remove_dir_all(data.root()).unwrap();
        }
    }
}

async fn exercise(pg: bool) {
    let (mut fixture, participant, data) = fixture(
        pg,
        if pg {
            "backup_postgres"
        } else {
            "backup_sqlite"
        },
    )
    .await;
    let limits = participant.default_budget();
    let mut prepared = participant
        .prepare(
            context(ServicePurpose::Backup),
            BackupId::from_bytes([1; 16]),
            limits,
        )
        .await
        .unwrap();
    let hold = prepared.acquire_hold().await.unwrap();
    assert_eq!(hold.witness().schema_version, 1);
    assert!(hold.witness().histories.is_empty());
    assert_eq!(hold.witness().canaries.len(), 1);
    assert_eq!(hold.witness().canaries[0].generation, 1);
    assert!(hold.witness().canaries[0].active);
    let mut pause = prepared.pause_writes().await.unwrap();
    drop(prepared); // An obsolete phase must not abort its successor.
    let writer = tokio::spawn(update_owned(fixture.store.clone(), "after".into()));
    tokio::time::sleep(Duration::from_millis(20)).await;
    assert!(!writer.is_finished());
    let mut snapshot = pause.open_cut().await.unwrap();
    pause.resume().await.unwrap();
    writer.await.unwrap();
    assert_eq!(
        fixture
            .observer
            .text("SELECT display_name FROM users WHERE username='backup'")
            .await,
        "after"
    );
    let spool = snapshot
        .spool(limits, Cancellation::default())
        .await
        .unwrap();
    snapshot.close().await.unwrap();
    hold.release().await.unwrap();
    idle(&participant).await;
    let receipt = spool.receipt().clone();
    assert!(receipt.bytes > 0);
    // Neither raw key bytes nor key-file encodings belong to a database backup.
    let bytes = fs::read(spool.path()).unwrap();
    assert_eq!(bytes.len() as u64, receipt.bytes);
    assert_eq!(
        ContentDigest::from_bytes(*blake3::hash(&bytes).as_bytes()),
        receipt.digest
    );
    let key: Vec<u8> = (0..32).collect();
    assert!(!bytes.windows(key.len()).any(|window| window == key));
    assert!(!bytes.windows(64).any(
        |window| window == b"000102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f"
    ));
    match receipt.kind {
        BackupArtifactKind::SqliteSnapshotV1 => {
            assert!(!pg);
            let connection = rusqlite::Connection::open_with_flags(
                spool.path(),
                rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
            )
            .unwrap();
            let name: String = connection
                .query_row(
                    "SELECT display_name FROM users WHERE username='backup'",
                    [],
                    |row| row.get(0),
                )
                .unwrap();
            assert_eq!(name, "before");
            let integrity: String = connection
                .query_row("PRAGMA integrity_check", [], |row| row.get(0))
                .unwrap();
            assert_eq!(integrity, "ok");
        }
        BackupArtifactKind::PostgresSpoolV1 => {
            assert!(pg);
            let file = fs::File::open(spool.path()).unwrap();
            let mut reader = SpoolReader::open(file).unwrap();
            let mut users = 0;
            while let Some(record) = reader.next_record().unwrap() {
                if let TargetRecord::Users { display_name, .. } = record {
                    assert_eq!(display_name, "before");
                    users += 1;
                }
            }
            assert_eq!(users, 1);
            assert!(reader.next_record().unwrap().is_none());
        }
    }
    // Abandoned phases clean themselves without removing a live temporary spool
    // or unrelated files in the staging directory.
    fs::write(data.staging().join("control/unrelated.txt"), b"keep").unwrap();
    for phase in 0..3 {
        let mut prepared = participant
            .prepare(
                context(ServicePurpose::Backup),
                BackupId::from_bytes([10 + phase; 16]),
                limits,
            )
            .await
            .unwrap();
        let hold = prepared.acquire_hold().await.unwrap();
        if phase == 0 {
            drop(prepared);
        } else {
            let mut pause = prepared.pause_writes().await.unwrap();
            if phase == 1 {
                drop(pause);
            } else {
                let snapshot = pause.open_cut().await.unwrap();
                pause.resume().await.unwrap();
                drop(snapshot);
            }
            drop(prepared);
        }
        hold.release().await.unwrap();
        idle(&participant).await;
        assert!(spool.path().exists());
        update(fixture.store.clone(), "live").await;
    }
    assert_eq!(
        fs::read(data.staging().join("control/unrelated.txt")).unwrap(),
        b"keep"
    );
    // A crash leaves a durable pending marker; recovery removes only its files
    // and never collides with a live temporary spool.
    let abandoned = ArtifactId::from_bytes([88; 16]);
    {
        let mut owner = artifacts::Artifacts::open(&data, || Ok(())).unwrap();
        assert!(
            owner
                .begin(&receipt.artifact, &BackupId::from_bytes([88; 16]))
                .is_err()
        );
        owner.abort().unwrap();
        owner
            .begin(&abandoned, &BackupId::from_bytes([88; 16]))
            .unwrap();
    }
    assert_eq!(incomplete(&data), 4);
    let spool_path = spool.path().to_owned();
    spool.close().await.unwrap();
    assert!(!spool_path.exists());
    // A tiny spool budget aborts the complete operation and releases the cut.
    let mut prepared = participant
        .prepare(
            context(ServicePurpose::Backup),
            BackupId::from_bytes([20; 16]),
            limits,
        )
        .await
        .unwrap();
    let hold = prepared.acquire_hold().await.unwrap();
    let mut pause = prepared.pause_writes().await.unwrap();
    let mut snapshot = pause.open_cut().await.unwrap();
    pause.resume().await.unwrap();
    let mut tiny = limits;
    tiny.max_spool_bytes = 1;
    assert!(matches!(
        snapshot.spool(tiny, Cancellation::default()).await,
        Err(PortError::Domain(DomainError::ValidationFailed { diagnostic }))
            if diagnostic.reason == ValidationReason::BudgetExceeded
    ));
    snapshot.close().await.unwrap();
    drop(prepared);
    hold.release().await.unwrap();
    idle(&participant).await;
    assert_eq!(incomplete(&data), 0);
    // Backend-specific retention metrics are never silently substituted.
    let mut mismatch = limits;
    mismatch.retention = if pg {
        BackupRetentionBudget::SqliteWal {
            max_pinned_bytes: u64::MAX,
        }
    } else {
        BackupRetentionBudget::PostgresSnapshot {
            max_age: Duration::from_secs(300),
        }
    };
    assert!(matches!(
        participant
            .prepare(
                context(ServicePurpose::Backup),
                BackupId::from_bytes([21; 16]),
                mismatch
            )
            .await,
        Err(PortError::Domain(DomainError::ValidationFailed { .. }))
    ));
    restore(&fixture.store, &participant).await;
    assert!(participant.last_metrics().is_some());
    drop(participant);
    fixture.close().await;
    if pg {
        fs::remove_dir_all(data.root()).unwrap();
    }
}
async fn update_owned(store: ControlStore, name: String) {
    update(store, &name).await
}

async fn restore(_store: &ControlStore, participant: &ControlBackup) {
    let a = SpaceId::from_bytes([1; 16]);
    let restored = ChangeCursor {
        scope: HistoryScope {
            space_id: a.clone(),
            incarnation: HistoryIncarnation::from_bytes([2; 16]),
        },
        after: SpaceSeq::new(10).unwrap(),
    };
    assert!(
        participant
            .restore_cursors(
                context(ServicePurpose::Restore),
                vec![restored.clone(), restored.clone()]
            )
            .await
            .is_err()
    );
    participant
        .restore_cursors(context(ServicePurpose::Restore), vec![restored.clone()])
        .await
        .unwrap();
    participant
        .restore_cursors(context(ServicePurpose::Restore), vec![restored])
        .await
        .unwrap();
}
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn sqlite_backup_phases_cut_and_restore() {
    let _guard = crate::TEST_RESOURCE_LOCK.lock().await;
    exercise(false).await;
}
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn postgres_backup_phases_cut_and_restore() {
    let _guard = crate::TEST_RESOURCE_LOCK.lock().await;
    exercise(true).await;
}

async fn reject_unfinished_cut(mut prepared: Box<dyn PreparedBackup>, data: &DataRoot) {
    let hold = prepared.acquire_hold().await.unwrap();
    let mut pause = prepared.pause_writes().await.unwrap();
    assert!(matches!(
        pause.open_cut().await,
        Err(PortError::Unavailable(error))
            if error.effect() == CommitEffect::NotCommitted
                && matches!(error.retry(), RetryAdvice::After(delay) if !delay.is_zero())
    ));
    assert!(matches!(pause.resume().await, Err(PortError::Cancelled(_))));
    hold.release().await.unwrap();
    assert_eq!(incomplete(data), 0);
}

async fn unfinished_space_operations(pg: bool) {
    let (mut fixture, participant, data) = fixture(pg, "backup_operations").await;
    fixture.observer.execute("DELETE FROM users").await;
    let owner = PrincipalId::from_bytes([1; 16]);
    let mode = AuthenticationMode::TrustedNone {
        owner: owner.clone(),
    };
    let control = fixture.service(mode.clone()).await.unwrap();
    let limits = participant.default_budget();
    let prepare = |id| {
        participant.prepare(
            context(ServicePurpose::Backup),
            BackupId::from_bytes([id; 16]),
            limits,
        )
    };

    // Warm up before the first operation. Only the pinned read can see it.
    let prepared = prepare(1).await.unwrap();
    let gate = &fixture.catalog.create_gate;
    gate.enabled.store(true, Ordering::SeqCst);
    let mut bootstrap = Box::pin(control.bootstrap(
        empty(),
        budget(),
        BootstrapAccount {
            username: "owner".into(),
            email: None,
            display_name: "Owner".into(),
            password: None,
        },
    ));
    tokio::select! {
        _ = &mut bootstrap => panic!("bootstrap returned before the catalog callback"),
        entered = gate.entered.acquire() => entered.unwrap().forget(),
    }
    reject_unfinished_cut(prepared, &data).await;
    gate.release.add_permits(1);
    bootstrap.await.unwrap();

    let perimeter = || PerimeterAttestation::attest_checked().with_human_management();
    let auth = control.trusted_none(perimeter(), budget()).await.unwrap();
    let shared = control
        .create_space(
            AccountContext::new(auth, budget()),
            AccountMutation {
                identity: command(&owner, &owner, 1, ControlRevision::ZERO),
                input: CreateSpace {
                    id: SpaceId::from_bytes([2; 16]),
                    kind: SpaceKind::Shared,
                    name: "Shared".into(),
                },
            },
        )
        .await
        .unwrap();
    let auth = control.trusted_none(perimeter(), budget()).await.unwrap();
    let management = SpaceContext::new(auth, shared.value.history, budget()).unwrap();
    let archive = SpaceLifecycleChange {
        command: CommandKey::from_bytes([3; 16]),
        lifecycle: SpaceLifecycle::Archived,
        expected: ControlRevision::ZERO,
    };
    let fail = &fixture.catalog.fail_after_lifecycle;
    fail.store(true, Ordering::SeqCst);
    assert!(
        control
            .change_space_lifecycle(management, archive)
            .await
            .is_err()
    );
    drop(control);
    fail.store(false, Ordering::SeqCst);
    // Model the recoverable canonical state after the catalog saved its receipt.
    fixture
        .observer
        .execute(
            "UPDATE control_operations SET state='canonical' WHERE kind='lifecycle' AND state='pending'",
        )
        .await;
    reject_unfinished_cut(prepare(2).await.unwrap(), &data).await;

    // Reopening Control must be able to write the completion after the failed pin.
    let recovered = fixture.service(mode).await.unwrap();
    assert_eq!(
        fixture
            .observer
            .text("SELECT state FROM control_operations WHERE kind='lifecycle'")
            .await,
        "committed"
    );
    let mut prepared = prepare(3).await.unwrap();
    let hold = prepared.acquire_hold().await.unwrap();
    let mut pause = prepared.pause_writes().await.unwrap();
    let mut snapshot = pause.open_cut().await.unwrap();
    pause.resume().await.unwrap();
    let spool = snapshot
        .spool(limits, Cancellation::default())
        .await
        .unwrap();
    snapshot.close().await.unwrap();
    hold.release().await.unwrap();
    assert!(spool.receipt().bytes > 0);
    spool.close().await.unwrap();
    assert_eq!(incomplete(&data), 0);
    drop(recovered);
    drop(participant);
    fixture.close().await;
    if pg {
        fs::remove_dir_all(data.root()).unwrap();
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn sqlite_backup_retries_unfinished_space_operations() {
    let _guard = crate::TEST_RESOURCE_LOCK.lock().await;
    unfinished_space_operations(false).await;
}
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn postgres_backup_retries_unfinished_space_operations() {
    let _guard = crate::TEST_RESOURCE_LOCK.lock().await;
    unfinished_space_operations(true).await;
}

async fn rejected_pin_before_cleanup(
    participant: &ControlBackup,
    mut pause: Box<dyn PausedBackup>,
    caller: Cancellation,
) {
    // Keep the worker in cleanup after it releases the writer fences and
    // before it returns the backup permit or acknowledges shutdown.
    let metrics = participant.metrics.clone();
    let (locked, ready) = tokio::sync::oneshot::channel();
    let (release, wait) = tokio::sync::oneshot::channel();
    let blocker = tokio::task::spawn_blocking(move || {
        let _metrics = metrics.lock().unwrap();
        locked.send(()).unwrap();
        let _ = wait.blocking_recv();
    });
    ready.await.unwrap();
    let mut writer = Box::pin(update(participant.store.clone(), "during-cleanup"));
    assert!(futures_util::poll!(&mut writer).is_pending());
    tokio::time::timeout(Duration::from_secs(5), async {
        assert!(matches!(
            pause.open_cut().await,
            Err(PortError::Unavailable(_))
        ));
        assert!(pause.open_cut().await.is_err());
    })
    .await
    .expect("pin rejection must precede cleanup acknowledgement");
    let mut resume = pause.resume();
    assert!(futures_util::poll!(&mut resume).is_pending());
    tokio::time::timeout(Duration::from_secs(5), writer)
        .await
        .expect("cleanup must not block writers");
    assert!(futures_util::poll!(&mut resume).is_pending());
    assert_eq!(participant.admission.available_permits(), 0);
    assert!(!caller.is_cancelled());
    release.send(()).unwrap();
    blocker.await.unwrap();
    assert!(matches!(resume.await, Err(PortError::Cancelled(_))));
    assert_eq!(participant.admission.available_permits(), 1);
    assert!(!caller.is_cancelled());
}

async fn faults(pg: bool) {
    let (mut fixture, participant, data) = fixture(pg, "backup_faults").await;
    let limits = participant.default_budget();
    // Cancellation is observed even if no further protocol method is polled.
    for phase in 0..4 {
        let ctx = context(ServicePurpose::Backup);
        let cancel = ctx.budget.cancellation.clone();
        let mut prepared = participant
            .prepare(ctx, BackupId::from_bytes([30 + phase; 16]), limits)
            .await
            .unwrap();
        let hold = prepared.acquire_hold().await.unwrap();
        let mut pause = if phase > 0 {
            Some(prepared.pause_writes().await.unwrap())
        } else {
            None
        };
        let snapshot = if phase > 1 {
            Some(pause.as_mut().unwrap().open_cut().await.unwrap())
        } else {
            None
        };
        if phase == 3 {
            pause.take().unwrap().resume().await.unwrap();
        }
        cancel.cancel();
        idle(&participant).await;
        if let Some(snapshot) = snapshot {
            snapshot.close().await.unwrap();
        }
        drop(pause);
        drop(prepared);
        hold.release().await.unwrap();
        assert_eq!(incomplete(&data), 0);
        update(fixture.store.clone(), "after-cancellation").await;
    }
    // Dropping a blocked pause future cannot strand its owner behind a writer.
    let mut prepared = participant
        .prepare(
            context(ServicePurpose::Backup),
            BackupId::from_bytes([40; 16]),
            limits,
        )
        .await
        .unwrap();
    let hold = prepared.acquire_hold().await.unwrap();
    let writer = fixture
        .store
        .write(OperationBudget::new(budget()))
        .await
        .unwrap();
    let mut pause = prepared.pause_writes();
    assert!(futures_util::poll!(&mut pause).is_pending());
    tokio::time::sleep(Duration::from_millis(10)).await;
    drop(pause);
    writer.rollback().await.unwrap();
    drop(prepared);
    hold.release().await.unwrap();
    idle(&participant).await;
    assert_eq!(incomplete(&data), 0);

    // Retention expires independently of the caller while its cut is idle.
    let mut retained = limits;
    retained.retention = if pg {
        BackupRetentionBudget::PostgresSnapshot {
            max_age: Duration::from_millis(40),
        }
    } else {
        let bytes = fs::metadata(data.control().with_file_name("control.sqlite-wal"))
            .map(|m| m.len())
            .unwrap_or(0);
        BackupRetentionBudget::SqliteWal {
            max_pinned_bytes: bytes + 32 * 1024,
        }
    };
    let mut prepared = participant
        .prepare(
            context(ServicePurpose::Backup),
            BackupId::from_bytes([41; 16]),
            retained,
        )
        .await
        .unwrap();
    let hold = prepared.acquire_hold().await.unwrap();
    let mut pause = prepared.pause_writes().await.unwrap();
    let mut snapshot = pause.open_cut().await.unwrap();
    pause.resume().await.unwrap();
    if pg {
        tokio::time::sleep(Duration::from_millis(65)).await;
    } else {
        for index in 0..30 {
            update(fixture.store.clone(), &format!("grow-wal-{index}")).await;
        }
    }
    idle(&participant).await;
    assert!(
        snapshot
            .spool(retained, Cancellation::default())
            .await
            .is_err()
    );
    snapshot.close().await.unwrap();
    drop(prepared);
    hold.release().await.unwrap();
    assert_eq!(incomplete(&data), 0);
    update(fixture.store.clone(), "retention-cleaned").await;
    if pg {
        assert_eq!(fixture.observer.count("SELECT count(*) FROM pg_stat_activity WHERE datname=current_database() AND state='idle in transaction'").await, 0);
    }

    // Dropping an unread spool reply queues cleanup without waiting for it.
    let mut prepared = participant
        .prepare(
            context(ServicePurpose::Backup),
            BackupId::from_bytes([43; 16]),
            limits,
        )
        .await
        .unwrap();
    let hold = prepared.acquire_hold().await.unwrap();
    let mut pause = prepared.pause_writes().await.unwrap();
    let mut snapshot = pause.open_cut().await.unwrap();
    pause.resume().await.unwrap();
    let mut spool = snapshot.spool(limits, Cancellation::default());
    assert!(futures_util::poll!(&mut spool).is_pending());
    let until = Instant::now() + Duration::from_secs(5);
    while participant.admission.available_permits() == 0 {
        assert!(
            Instant::now() < until,
            "worker did not finish temporary spool"
        );
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
    let resume = artifacts::stall_spool_cleanup();
    drop(spool);
    // Recovery must not claim the files while the close worker is still busy.
    drop(artifacts::Artifacts::open(&data, || Ok(())).unwrap());
    assert_eq!(incomplete(&data), 2);
    resume.await;
    snapshot.close().await.unwrap();
    drop(prepared);
    hold.release().await.unwrap();
    idle(&participant).await;
    assert_eq!(
        fs::read_dir(data.staging().join("control"))
            .unwrap()
            .count(),
        1,
        "only the stable owner lock remains"
    );

    // The owner has its own I/O driver. Dropping the runtime which invoked prepare
    // must not prevent rollback, close ACK or release of a paused writer fence.
    let other = participant.clone();
    let (prepared, hold, pause, snapshot) = tokio::task::spawn_blocking(move || {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let handles = runtime.block_on(async {
            let mut prepared = other
                .prepare(
                    context(ServicePurpose::Backup),
                    BackupId::from_bytes([44; 16]),
                    limits,
                )
                .await
                .unwrap();
            let hold = prepared.acquire_hold().await.unwrap();
            let mut pause = prepared.pause_writes().await.unwrap();
            let snapshot = pause.open_cut().await.unwrap();
            (prepared, hold, pause, snapshot)
        });
        drop(runtime);
        handles
    })
    .await
    .unwrap();
    drop(snapshot);
    drop(pause);
    drop(prepared);
    hold.release().await.unwrap();
    idle(&participant).await;
    update(fixture.store.clone(), "runtime-cleaned").await;

    if !pg {
        // An already queued native commit may outlive its async writer waiter.
        // The native barrier must drain it before the read-only snapshot is pinned.
        let mut prepared = participant
            .prepare(
                context(ServicePurpose::Backup),
                BackupId::from_bytes([45; 16]),
                limits,
            )
            .await
            .unwrap();
        let hold = prepared.acquire_hold().await.unwrap();
        fixture.observer.execute("BEGIN IMMEDIATE").await;
        fixture
            .observer
            .execute("UPDATE users SET display_name='native-committed' WHERE username='backup'")
            .await;
        let mut pause = prepared.pause_writes().await.unwrap();
        let mut pin = pause.open_cut();
        assert!(futures_util::poll!(&mut pin).is_pending());
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert!(futures_util::poll!(&mut pin).is_pending());
        fixture.observer.execute("COMMIT").await;
        let mut snapshot = pin.await.unwrap();
        pause.resume().await.unwrap();
        let spool = snapshot
            .spool(limits, Cancellation::default())
            .await
            .unwrap();
        snapshot.close().await.unwrap();
        drop(prepared);
        hold.release().await.unwrap();
        let db = rusqlite::Connection::open_with_flags(
            spool.path(),
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
        )
        .unwrap();
        assert_eq!(
            db.query_row(
                "SELECT display_name FROM users WHERE username='backup'",
                [],
                |row| row.get::<_, String>(0)
            )
            .unwrap(),
            "native-committed"
        );
        drop(db);
        spool.close().await.unwrap();
    }

    // A keyring change between preparation and pin invalidates the witness.
    let ctx = context(ServicePurpose::Backup);
    let caller = ctx.budget.cancellation.clone();
    let mut prepared = participant
        .prepare(ctx, BackupId::from_bytes([42; 16]), limits)
        .await
        .unwrap();
    let hold = prepared.acquire_hold().await.unwrap();
    let mut tx = fixture
        .store
        .write(OperationBudget::new(budget()))
        .await
        .unwrap();
    execute!(
        tx.inner_mut(),
        "UPDATE secret_keyring SET generation=2",
        "UPDATE v1_control.secret_keyring SET generation=2";
    )
    .unwrap();
    tx.commit().await.unwrap();
    let pause = prepared.pause_writes().await.unwrap();
    rejected_pin_before_cleanup(&participant, pause, caller).await;
    assert_eq!(
        fixture
            .observer
            .text("SELECT display_name FROM users WHERE username='backup'")
            .await,
        "during-cleanup"
    );
    prepared.abort().await.unwrap();
    hold.release().await.unwrap();
    assert_eq!(incomplete(&data), 0);
    update(fixture.store.clone(), "witness-cleaned").await;
    drop(participant);
    fixture.close().await;
    if pg {
        fs::remove_dir_all(data.root()).unwrap();
    }
}
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn sqlite_backup_cancellation_retention_and_witness() {
    let _guard = crate::TEST_RESOURCE_LOCK.lock().await;
    faults(false).await;
}
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn postgres_backup_cancellation_retention_and_witness() {
    let _guard = crate::TEST_RESOURCE_LOCK.lock().await;
    faults(true).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn postgres_stalled_snapshot_reports_the_retention_limit_after_cleanup() {
    let _guard = crate::TEST_RESOURCE_LOCK.lock().await;
    let (mut fixture, participant, data) = fixture(true, "backup_retention").await;
    let mut limits = participant.default_budget();
    let mut prepared = participant
        .prepare(
            context(ServicePurpose::Backup),
            BackupId::from_bytes([52; 16]),
            limits,
        )
        .await
        .unwrap();
    let hold = prepared.acquire_hold().await.unwrap();
    let mut pause = prepared.pause_writes().await.unwrap();
    let mut snapshot = pause.open_cut().await.unwrap();
    pause.resume().await.unwrap();

    // Keep the read pending past the retention limit, but let ROLLBACK
    // complete within its independent grace period.
    fixture.observer.execute("BEGIN").await;
    fixture
        .observer
        .execute("LOCK TABLE users IN ACCESS EXCLUSIVE MODE")
        .await;
    limits.retention = BackupRetentionBudget::PostgresSnapshot {
        max_age: Duration::from_millis(300),
    };
    let (result, ()) = tokio::join!(snapshot.spool(limits, Cancellation::default()), async {
        tokio::time::sleep(Duration::from_millis(600)).await;
        fixture.observer.execute("ROLLBACK").await;
    });
    let error = result.unwrap_err();
    assert_eq!(error, invalid(ValidationReason::BudgetExceeded));
    snapshot.close().await.unwrap();
    hold.release().await.unwrap();
    drop(prepared);
    idle(&participant).await;
    assert_eq!(incomplete(&data), 0);
    drop(participant);
    fixture.close().await;
    fs::remove_dir_all(data.root()).unwrap();
}

#[tokio::test]
async fn postgres_late_rollback_failure_survives_the_final_cleanup_ack() {
    let _guard = crate::TEST_RESOURCE_LOCK.lock().await;
    let (fixture, mut participant, data) = fixture(true, "backup_rollback_ack").await;
    participant.fail_late_rollback = true;
    let limits = participant.default_budget();
    let mut prepared = participant
        .prepare(
            context(ServicePurpose::Backup),
            BackupId::from_bytes([57; 16]),
            limits,
        )
        .await
        .unwrap();
    let hold = prepared.acquire_hold().await.unwrap();
    let mut pause = prepared.pause_writes().await.unwrap();
    let mut snapshot = pause.open_cut().await.unwrap();
    pause.resume().await.unwrap();
    let error = snapshot
        .spool(limits, Cancellation::default())
        .await
        .unwrap_err();
    assert!(
        participant.late_rollback_injected.load(Ordering::SeqCst),
        "injection must trigger only after copy and sync reach close_source"
    );
    assert_eq!(error, failure());
    assert_eq!(snapshot.close().await, Err(error));
    hold.release().await.unwrap();
    drop(prepared);
    idle(&participant).await;
    assert_eq!(incomplete(&data), 0);
    drop(participant);
    fixture.close().await;
    fs::remove_dir_all(data.root()).unwrap();
}

#[tokio::test(flavor = "current_thread")]
async fn sqlite_pin_wal_budget_exceeded_survives_worker_exit() {
    let _guard = crate::TEST_RESOURCE_LOCK.lock().await;
    let (fixture, participant, data) = fixture(false, "backup_pin_wal_budget").await;
    let mut limits = participant.default_budget();
    limits.retention = BackupRetentionBudget::SqliteWal {
        max_pinned_bytes: 1,
    };
    let mut prepared = participant
        .prepare(
            context(ServicePurpose::Backup),
            BackupId::from_bytes([58; 16]),
            limits,
        )
        .await
        .unwrap();
    let hold = prepared.acquire_hold().await.unwrap();
    // Grow the WAL past max_pinned_bytes between prepare() and pause_writes().
    update(fixture.store.clone(), "wal-over-limit").await;
    let mut pause = prepared.pause_writes().await.unwrap();
    let snapshot = pause.open_cut().await.unwrap();
    let resume_err = pause.resume().await.unwrap_err();
    assert_eq!(resume_err, invalid(ValidationReason::BudgetExceeded));
    snapshot.close().await.unwrap();
    hold.release().await.unwrap();
    drop(prepared);
    idle(&participant).await;
    assert_eq!(incomplete(&data), 0);
    // Subsequent backup with normal budget succeeds, confirming participant availability.
    let normal = participant.default_budget();
    let mut next = participant
        .prepare(
            context(ServicePurpose::Backup),
            BackupId::from_bytes([59; 16]),
            normal,
        )
        .await
        .unwrap();
    let next_hold = next.acquire_hold().await.unwrap();
    let mut next_pause = next.pause_writes().await.unwrap();
    let mut next_snap = next_pause.open_cut().await.unwrap();
    next_pause.resume().await.unwrap();
    let spool = next_snap
        .spool(normal, Cancellation::default())
        .await
        .unwrap();
    spool.close().await.unwrap();
    next_snap.close().await.unwrap();
    next_hold.release().await.unwrap();
    drop(next);
    idle(&participant).await;
    drop(participant);
    fixture.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn postgres_stalled_query_has_bounded_cleanup() {
    let _guard = crate::TEST_RESOURCE_LOCK.lock().await;
    let (mut fixture, participant, data) = fixture(true, "backup_stalled").await;
    let limits = participant.default_budget();
    let mut prepared = participant
        .prepare(
            context(ServicePurpose::Backup),
            BackupId::from_bytes([50; 16]),
            limits,
        )
        .await
        .unwrap();
    let hold = prepared.acquire_hold().await.unwrap();
    let mut pause = prepared.pause_writes().await.unwrap();
    let mut snapshot = pause.open_cut().await.unwrap();
    pause.resume().await.unwrap();
    // Simulate a stalled read without weakening any authority or writer admission.
    fixture.observer.execute("BEGIN").await;
    fixture
        .observer
        .execute("LOCK TABLE users IN ACCESS EXCLUSIVE MODE")
        .await;
    let mut short = limits;
    short.deadline = Duration::from_millis(200);
    let start = Instant::now();
    let result = tokio::time::timeout(
        Duration::from_secs(12),
        snapshot.spool(short, Cancellation::default()),
    )
    .await
    .expect("cleanup exceeded its independent grace");
    assert!(result.is_err());
    assert!(
        start.elapsed() >= Duration::from_secs(5),
        "the blocked rollback should exhaust cleanup grace"
    );
    assert!(
        snapshot.close().await.is_err(),
        "failed cleanup must not report graceful rollback ACK"
    );
    fixture.observer.execute("ROLLBACK").await;
    drop(prepared);
    hold.release().await.unwrap();
    idle(&participant).await;
    assert_eq!(incomplete(&data), 0);
    update(fixture.store.clone(), "after-stalled-query").await;
    drop(participant);
    fixture.close().await;
    fs::remove_dir_all(data.root()).unwrap();
}

#[test]
fn sqlite_backup_writer_child() {
    let Some(root) = std::env::var_os("NOTARIUM_TEST_BACKUP_ROOT") else {
        return;
    };
    let data = DataRoot::new(PathBuf::from(root));
    fs::write(data.root().join("child-started"), []).unwrap();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(async {
        let store = ControlStore::sqlite(&data).await.unwrap();
        update(store.clone(), "other-process").await;
        store.close().await;
    });
    fs::write(data.root().join("child-committed"), []).unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn sqlite_backup_fences_another_process_and_keeps_its_cut() {
    let _guard = crate::TEST_RESOURCE_LOCK.lock().await;
    let (fixture, participant, data) = fixture(false, "backup_process").await;
    let limits = participant.default_budget();
    let mut prepared = participant
        .prepare(
            context(ServicePurpose::Backup),
            BackupId::from_bytes([51; 16]),
            limits,
        )
        .await
        .unwrap();
    let hold = prepared.acquire_hold().await.unwrap();
    let mut pause = prepared.pause_writes().await.unwrap();
    let mut child = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "backup::tests::sqlite_backup_writer_child",
            "--nocapture",
        ])
        .env("NOTARIUM_TEST_BACKUP_ROOT", data.root())
        .spawn()
        .unwrap();
    let until = Instant::now() + Duration::from_secs(5);
    while !data.root().join("child-started").exists() {
        assert!(Instant::now() < until);
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
    tokio::time::sleep(Duration::from_millis(20)).await;
    assert!(child.try_wait().unwrap().is_none());
    assert!(!data.root().join("child-committed").exists());
    let mut snapshot = pause.open_cut().await.unwrap();
    pause.resume().await.unwrap();
    let status = tokio::task::spawn_blocking(move || child.wait().unwrap())
        .await
        .unwrap();
    assert!(status.success());
    assert!(data.root().join("child-committed").exists());
    let spool = snapshot
        .spool(limits, Cancellation::default())
        .await
        .unwrap();
    snapshot.close().await.unwrap();
    drop(prepared);
    hold.release().await.unwrap();
    let db = rusqlite::Connection::open_with_flags(
        spool.path(),
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    )
    .unwrap();
    assert_eq!(
        db.query_row(
            "SELECT display_name FROM users WHERE username='backup'",
            [],
            |row| row.get::<_, String>(0)
        )
        .unwrap(),
        "before"
    );
    drop(db);
    spool.close().await.unwrap();
    drop(participant);
    fixture.close().await;
}
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn postgres_prepare_observes_cancellation_before_worker_launch() {
    let _guard = crate::TEST_RESOURCE_LOCK.lock().await;
    let (mut fixture, participant, data) = fixture(true, "backup_preparation_cancel").await;
    fixture.observer.execute("BEGIN").await;
    fixture
        .observer
        .execute("LOCK TABLE v1_storage_epoch IN ACCESS EXCLUSIVE MODE")
        .await;
    let ctx = context(ServicePurpose::Backup);
    let cancellation = ctx.budget.cancellation.clone();
    let other = participant.clone();
    let mut attempt = tokio::spawn(async move {
        other
            .prepare(ctx, BackupId::from_bytes([52; 16]), other.default_budget())
            .await
    });
    let until = Instant::now() + Duration::from_secs(2);
    let Backend::Postgres { pool, .. } = &fixture.store.backend else {
        unreachable!()
    };
    while sqlx::query_scalar::<_, i64>("SELECT count(*) FROM pg_stat_activity WHERE datname=current_database() AND wait_event_type='Lock' AND query LIKE 'SELECT installation_id%'").fetch_one(pool).await.unwrap() == 0 {
        assert!(Instant::now() < until, "prepare did not reach installation read");
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
    cancellation.cancel();
    let result = tokio::time::timeout(Duration::from_millis(100), &mut attempt).await;
    let prompt = result.is_ok();
    fixture.observer.execute("ROLLBACK").await;
    let result = match result {
        Ok(result) => result.unwrap(),
        Err(_) => attempt.await.unwrap(),
    };
    let cancelled = matches!(result, Err(PortError::Cancelled(_)));
    drop(result);
    idle(&participant).await;
    drop(participant);
    fixture.close().await;
    fs::remove_dir_all(data.root()).unwrap();
    assert!(
        prompt,
        "prepare ignored cancellation until the blocked installation read completed"
    );
    assert!(cancelled, "prepare must preserve the cancellation outcome");
}

#[test]
fn postgres_snapshot_age_is_checked_at_rollback_without_the_watchdog() {
    let limits = BackupBudget {
        deadline: Duration::from_secs(30),
        retention: BackupRetentionBudget::PostgresSnapshot {
            max_age: Duration::from_millis(5),
        },
        max_spool_bytes: 1024,
    };
    let session = session::Session::new(budget(), limits, None);
    session.check().unwrap();
    session.mark_pinned().unwrap();
    // Model a delayed ROLLBACK reply with no progress from the watchdog.
    std::thread::sleep(Duration::from_millis(10));
    session.unpin();
    session.finish_tracking().unwrap();
    assert_eq!(
        session.check(),
        Err(invalid(ValidationReason::BudgetExceeded))
    );
    assert_eq!(session.check_async_caller(), session.check());
}

#[tokio::test]
async fn sqlite_integrity_scan_interrupts_with_the_original_budget_error() {
    use rusqlite::hooks::{AuthAction, AuthContext, Authorization};

    let _guard = crate::TEST_RESOURCE_LOCK.lock().await;
    let (fixture, participant, data) = fixture(false, "backup_integrity").await;
    let mut limits = participant.default_budget();
    limits.retention = BackupRetentionBudget::SqliteWal {
        max_pinned_bytes: 1,
    };
    let copy = rusqlite::Connection::open_in_memory().unwrap();
    copy.execute_batch(
        "CREATE TABLE items(id INTEGER NOT NULL UNIQUE);
         WITH RECURSIVE seq(n) AS (VALUES(1) UNION ALL SELECT n+1 FROM seq WHERE n<4096)
         INSERT INTO items SELECT n FROM seq;",
    )
    .unwrap();

    // Grow the observed WAL during PRAGMA preparation, after the last preflight.
    // No background task runs here. Only the SQLite callback can record the failure.
    let wal = data.root().join("verification-wal");
    let file = fs::File::create(&wal).unwrap();
    let session = session::Session::new(budget(), limits, Some(wal.clone()));
    session.mark_pinned().unwrap();
    session.check().unwrap();
    copy.authorizer(Some(move |ctx: AuthContext<'_>| {
        if let AuthAction::Pragma {
            pragma_name: "integrity_check",
            ..
        } = ctx.action
        {
            file.set_len(2).unwrap();
        }
        Authorization::Allow
    }))
    .unwrap();
    let error = sqlite::verify_destination(&copy, &session).unwrap_err();
    assert_eq!(error, invalid(ValidationReason::BudgetExceeded));
    session.unpin();
    assert_eq!(session.check(), Err(error));

    let cancelled = session::Session::new(budget(), limits, Some(wal.clone()));
    let token = Cancellation::default();
    cancelled.spool_budget(limits, token.clone()).unwrap();
    token.cancel();
    assert!(matches!(
        sqlite::verify_destination(&copy, &cancelled),
        Err(PortError::Cancelled(_))
    ));
    let mut expired = budget();
    expired.remaining = Duration::ZERO;
    let expired = session::Session::new(expired, limits, Some(wal));
    assert!(matches!(
        sqlite::verify_destination(&copy, &expired),
        Err(PortError::DeadlineExceeded(_))
    ));
    drop(copy);
    drop(participant);
    fixture.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn sqlite_pinned_cut_close_survives_concurrent_interrupts() {
    let _guard = crate::TEST_RESOURCE_LOCK.lock().await;
    let (fixture, participant, data) = fixture(false, "backup_close_interrupt").await;
    let limits = participant.default_budget();
    let keys = participant.keyring.inspect(budget()).await.unwrap();
    let installation = fixture.store.installation().await.unwrap().unwrap();
    let witness = BackupWitness {
        installation,
        schema_version: TARGET_SCHEMA_VERSION,
        histories: vec![],
        canaries: vec![],
    };
    let wal = PathBuf::from(format!("{}-wal", data.control().display()));

    for idx in 0..64_u8 {
        let dest = data.root().join(format!("interrupt-dest-{idx}.sqlite"));
        fs::write(&dest, b"").unwrap();
        let session = session::Session::new(budget(), limits, Some(wal.clone()));
        let mut cut = sqlite::SqliteCut::prepare(&data.control(), &dest, &session).unwrap();
        cut.assert_sync_settings();
        cut.pin(&witness, &keys, &session).unwrap();
        let mut tiny = limits;
        tiny.max_spool_bytes = 1;
        session.spool_budget(tiny, Cancellation::default()).unwrap();
        let _ = cut.spool(&session);
        let ready = Arc::new(std::sync::Barrier::new(2));
        let ready_bg = ready.clone();
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let stop_bg = stop.clone();
        let cancel_session = session.clone();
        let interrupter = std::thread::spawn(move || {
            ready_bg.wait();
            while !stop_bg.load(std::sync::atomic::Ordering::Relaxed) {
                cancel_session.cancel();
            }
        });
        ready.wait();
        let closed = cut.close(&session);
        stop.store(true, std::sync::atomic::Ordering::Relaxed);
        interrupter.join().unwrap();
        closed.expect(
            "pinned SQLite backup cut close must not fail under concurrent sqlite3_interrupt",
        );
    }

    drop(participant);
    fixture.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn postgres_failed_pin_releases_write_barriers_before_source_close() {
    let _guard = crate::TEST_RESOURCE_LOCK.lock().await;
    let (mut fixture, participant, data) = fixture(true, "backup_pin_barrier").await;
    let ctx = context(ServicePurpose::Backup);
    let cancellation = ctx.budget.cancellation.clone();
    let mut prepared = participant
        .prepare(
            ctx,
            BackupId::from_bytes([53; 16]),
            participant.default_budget(),
        )
        .await
        .unwrap();
    let hold = prepared.acquire_hold().await.unwrap();
    let mut pause = prepared.pause_writes().await.unwrap();

    // Block only the keyring catalog read so independent Control table writes
    // remain unblocked once backup write barriers are released.
    fixture.observer.execute("BEGIN").await;
    fixture
        .observer
        .execute("LOCK TABLE secret_keyring IN ACCESS EXCLUSIVE MODE")
        .await;
    let pin = tokio::spawn(async move {
        let outcome = pause.open_cut().await;
        (pause, outcome)
    });
    let until = Instant::now() + Duration::from_secs(2);
    let Backend::Postgres { pool, .. } = &fixture.store.backend else {
        unreachable!()
    };
    while sqlx::query_scalar::<_, i64>(
        "SELECT count(*) FROM pg_stat_activity
         WHERE datname=current_database() AND wait_event_type='Lock'
           AND query LIKE '%secret_keyring%'",
    )
    .fetch_one(pool)
    .await
    .unwrap()
        == 0
    {
        assert!(Instant::now() < until, "pin did not reach secret_keyring");
        tokio::time::sleep(Duration::from_millis(1)).await;
    }

    cancellation.cancel();
    let (pause, pin_outcome) = pin.await.unwrap();
    assert!(matches!(pin_outcome, Err(PortError::Cancelled(_))));

    // While secret_keyring is still locked and source rollback cannot finish,
    // an ordinary Control write to users must succeed immediately.
    let write_ok = tokio::time::timeout(
        Duration::from_secs(1),
        update(fixture.store.clone(), "after-pin-cancel"),
    )
    .await;
    let still_closing = participant.admission.available_permits() == 0;
    fixture.observer.execute("ROLLBACK").await;
    write_ok.expect("write barriers stayed held while waiting for failed PG pin source close");
    assert!(
        still_closing,
        "source cleanup should still be unwinding until the catalog lock releases"
    );
    drop(pause);
    hold.release().await.unwrap();
    idle(&participant).await;
    assert_eq!(
        fixture
            .observer
            .text("SELECT display_name FROM users WHERE username='backup'")
            .await,
        "after-pin-cancel"
    );
    drop(participant);
    fixture.close().await;
    fs::remove_dir_all(data.root()).unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn postgres_cancelled_busy_pause_drops_lock_socket_immediately() {
    let _guard = crate::TEST_RESOURCE_LOCK.lock().await;
    let (mut fixture, participant, data) = fixture(true, "backup_busy_pause_cancel").await;
    let ctx = context(ServicePurpose::Backup);
    let cancellation = ctx.budget.cancellation.clone();
    let mut prepared = participant
        .prepare(
            ctx,
            BackupId::from_bytes([54; 16]),
            participant.default_budget(),
        )
        .await
        .unwrap();
    let hold = prepared.acquire_hold().await.unwrap();

    // Hold the cross-pod backup lock from another PG session so LOCK_SQL blocks.
    let crate::test_support::Observer::Postgres(observer) = &mut fixture.observer else {
        unreachable!()
    };
    sqlx::query("SELECT pg_advisory_lock($1)")
        .bind(crate::store::BACKUP_LOCK)
        .execute(&mut *observer)
        .await
        .unwrap();
    let mut pause = tokio::spawn(async move {
        let outcome = prepared.pause_writes().await;
        (prepared, outcome.map(|_| ()))
    });
    let until = Instant::now() + Duration::from_secs(2);
    let Backend::Postgres { pool, .. } = &fixture.store.backend else {
        unreachable!()
    };
    while sqlx::query_scalar::<_, i64>(
        "SELECT count(*) FROM pg_stat_activity
         WHERE datname=current_database() AND wait_event_type='Lock'
           AND query LIKE '%pg_advisory_lock%'",
    )
    .fetch_one(pool)
    .await
    .unwrap()
        == 0
    {
        assert!(Instant::now() < until, "pause did not reach BACKUP_LOCK");
        tokio::time::sleep(Duration::from_millis(1)).await;
    }

    let started = Instant::now();
    cancellation.cancel();
    let (prepared, pause_outcome) = tokio::time::timeout(Duration::from_secs(2), &mut pause)
        .await
        .expect("cancelled busy pause waited for CLEANUP_GRACE")
        .unwrap();
    assert!(matches!(pause_outcome, Err(PortError::Cancelled(_))));
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "busy pause cleanup should drop dirty lock socket instead of waiting 5s: {:?}",
        started.elapsed()
    );
    assert_eq!(participant.admission.available_permits(), 1);
    drop(prepared);
    hold.release().await.unwrap();
    sqlx::query("SELECT pg_advisory_unlock($1)")
        .bind(crate::store::BACKUP_LOCK)
        .execute(&mut *observer)
        .await
        .unwrap();
    update(fixture.store.clone(), "after-busy-pause-cancel").await;
    drop(participant);
    fixture.close().await;
    fs::remove_dir_all(data.root()).unwrap();
}
