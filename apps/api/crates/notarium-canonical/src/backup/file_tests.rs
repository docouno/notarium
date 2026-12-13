use crate::support;

use notarium_canonical::{CanonicalConfig, CanonicalRuntime, CreateSpaceSpec};
use notarium_core::{
    auth::SpaceKind,
    error::PortError,
    ids::{ArtifactId, BackupId, LeaseEpoch, SpaceSeq},
    ports::{BackupParticipantPort, Cancellation, ServicePurpose},
};
use std::{
    fs::{self, File, OpenOptions},
    io::Read,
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
        let marker = dir.join(format!(
            "{}.pending",
            ArtifactId::from_bytes([2; 16]).as_str()
        ));
        pipe(&marker);
        let (started, reading) = oneshot::channel();
        let (release, wait) = mpsc::channel();
        let peer = std::thread::spawn(move || {
            let _marker = OpenOptions::new().write(true).open(marker).unwrap();
            started.send(()).unwrap();
            wait.recv_timeout(Duration::from_secs(5))
        });
        let prepare = tokio::spawn(store.prepare_paired_backup(context, id, budget));
        tokio::time::timeout(Duration::from_secs(10), reading)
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
        peer.join().unwrap().unwrap();
        assert!(prepare.await.unwrap().is_err());
        stopping.await.unwrap().unwrap();
        assert!(
            fs::read_dir(dir)
                .unwrap()
                .all(|e| e.unwrap().file_name() == ".spool-id")
        );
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
        // Ensure one streamed field exceeds the kernel pipe capacity.
        sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
            "INSERT INTO {schema}.backup_artifacts VALUES
             ('a','b','i','postgres_spool_v1',1,'path',0,decode(repeat('00',32),'hex'),
              repeat('x',2097152),'aborted',0)"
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
        fs::remove_file(&path).unwrap();
        pipe(&path);
        let (started, writing) = oneshot::channel();
        let (release, wait) = mpsc::channel();
        let peer = std::thread::spawn(move || {
            let mut reader = File::open(path).unwrap();
            reader.read_exact(&mut [0]).unwrap();
            started.send(()).unwrap();
            let released = wait.recv_timeout(Duration::from_secs(5));
            std::io::copy(&mut reader, &mut std::io::sink()).unwrap();
            released
        });
        let cancel = Cancellation::default();
        let token = cancel.clone();
        let mut spooling = tokio::spawn(async move {
            let result = snapshot.spool_temporary(budget, token).await;
            snapshot.close().await.unwrap();
            result
        });
        tokio::time::timeout(Duration::from_secs(10), writing)
            .await
            .unwrap()
            .unwrap();
        store
            .create_space(CreateSpaceSpec {
                space_id: support::sample_space_id(4),
                incarnation: support::sample_incarnation(4),
                root_folder_id: support::sample_folder_id(4),
                slug: "during-copy".into(),
                kind: SpaceKind::Shared,
                owner: support::sample_principal_id(4),
                active_epoch: LeaseEpoch::new(1).unwrap(),
                initial_last_seq: SpaceSeq::ZERO,
                created_at: None,
            })
            .await
            .unwrap();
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
        peer.join().unwrap().unwrap();
        hold.release().await.unwrap();
        prepared.abort().await.unwrap();
        runtime.shutdown().await.unwrap();
        assert!(
            fs::read_dir(dir)
                .unwrap()
                .all(|e| e.unwrap().file_name() == ".spool-id")
        );
        fixtures.drop_pg_schema(&schema).await;
    });
}
