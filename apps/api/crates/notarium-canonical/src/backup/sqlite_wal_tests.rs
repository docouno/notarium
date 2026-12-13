use std::{
    fs,
    path::{Path, PathBuf},
    sync::{Mutex, mpsc},
    time::Duration,
};

use notarium_core::{
    error::ValidationReason,
    ids::BackupId,
    ports::{BackupParticipantPort, BackupRetentionBudget, Cancellation, ServicePurpose},
};
use tokio::sync::oneshot;

use crate::{
    CanonicalConfig, CanonicalRuntime,
    support::{TempDataRoot, assert_validation_err, maintenance_ctx, sample_installation_id},
};

#[derive(Clone, Copy, PartialEq)]
pub(super) enum Point {
    Synced,
    Checked,
}

struct Pause {
    directory: PathBuf,
    point: Point,
    arrived: oneshot::Sender<PathBuf>,
    resume: mpsc::Receiver<()>,
}

static PAUSE: Mutex<Option<Pause>> = Mutex::new(None);

pub(super) fn pause_at(path: &Path, point: Point) {
    let pause = PAUSE
        .lock()
        .unwrap()
        .take_if(|pause| path.parent() == Some(pause.directory.as_path()) && pause.point == point);
    if let Some(pause) = pause {
        pause.arrived.send(path.to_owned()).unwrap();
        pause.resume.recv_timeout(Duration::from_secs(10)).unwrap();
    }
}

#[tokio::test]
async fn sqlite_wal_growth_at_publication_rejects_and_removes_the_copy() {
    for point in [Point::Synced, Point::Checked] {
        let root = TempDataRoot::new("wal-at-publication");
        let (store, runtime) = CanonicalRuntime::open(CanonicalConfig::local_default(
            sample_installation_id(1),
            root.data_root(),
        ))
        .await
        .unwrap();
        let writer = rusqlite::Connection::open(root.data_root().canonical()).unwrap();
        writer
            .execute_batch("PRAGMA wal_autocheckpoint = 0; CREATE TABLE wal_probe (value BLOB)")
            .unwrap();
        let mut budget = store.default_backup_budget();
        let tight = BackupRetentionBudget::SqliteWal {
            max_pinned_bytes: 2048,
        };
        // Only the second case registers the tight limit with the coordinator.
        if point == Point::Checked {
            budget.retention = tight;
        }
        let mut prepared = store
            .prepare(
                maintenance_ctx(ServicePurpose::Backup),
                BackupId::from_bytes([1; 16]),
                budget,
            )
            .await
            .unwrap();
        let hold = prepared.acquire_hold().await.unwrap();
        let mut paused = prepared.pause_writes().await.unwrap();
        let mut snapshot = paused.open_cut().await.unwrap();
        paused.resume().await.unwrap();

        let directory = root.data_root().staging().join("backups");
        let (arrived, waiting) = oneshot::channel();
        let (release, resume) = mpsc::channel();
        *PAUSE.lock().unwrap() = Some(Pause {
            directory: directory.clone(),
            point,
            arrived,
            resume,
        });
        budget.retention = tight;
        let (result, ()) = tokio::join!(snapshot.spool(budget, Cancellation::default()), async {
            let path = tokio::time::timeout(Duration::from_secs(10), waiting)
                .await
                .unwrap()
                .unwrap();
            assert!(path.is_file() && path.with_extension("pending").is_file());
            assert_eq!(store.wal_telemetry().unwrap().active_backups, 1);
            writer
                .execute("INSERT INTO wal_probe VALUES (zeroblob(16384))", [])
                .unwrap();
            if point == Point::Checked {
                store.run_wal_maintenance_now(false).await;
                assert_eq!(store.wal_telemetry().unwrap().backup_aborts, 1);
            } else {
                assert_eq!(store.wal_telemetry().unwrap().backup_aborts, 0);
            }
            release.send(()).unwrap();
        });
        assert_validation_err(&result, ValidationReason::BudgetExceeded);
        assert_eq!(store.wal_telemetry().unwrap().active_backups, 0);
        assert!(
            fs::read_dir(directory)
                .unwrap()
                .all(|e| e.unwrap().file_name() == ".spool-id")
        );
        let registered: i64 = writer
            .query_row("SELECT count(*) FROM backup_artifacts", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(registered, 0);
        snapshot.close().await.unwrap();
        hold.release().await.unwrap();
        prepared.abort().await.unwrap();
        drop(writer);
        runtime.shutdown().await.unwrap();
    }
}
