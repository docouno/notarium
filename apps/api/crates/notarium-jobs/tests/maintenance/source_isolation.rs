use super::*;
use notarium_canonical::{backup::import_postgres_spool, build_pg_connect_options};
use notarium_core::error::{CommitEffect, PortError};
use sqlx::{Connection, PgConnection};
use std::io::{self, Seek, SeekFrom};

struct StalledSource {
    started: Option<tokio::sync::oneshot::Sender<()>>,
    release: std::sync::mpsc::Receiver<()>,
}

impl Read for StalledSource {
    fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
        if let Some(started) = self.started.take() {
            let _ = started.send(());
            let _ = self.release.recv();
        }
        Ok(0)
    }
}

impl Seek for StalledSource {
    fn seek(&mut self, _: SeekFrom) -> io::Result<u64> {
        Ok(0)
    }
}

#[test]
fn cancelled_sources_do_not_block_sqlite_snapshot_cleanup_on_the_same_runtime() {
    tokio::runtime::Builder::new_current_thread()
        .max_blocking_threads(1)
        .enable_all()
        .build()
        .unwrap()
        .block_on(async {
            let scratch = Scratch::new();
            let root = DataRoot::new(scratch.0.join("source"));
            let (_, control, binding, store, runtime) = local_backup_fixture(&root).await;
            let options = build_pg_connect_options(&StorageFixture::load().database());
            let mut connection = PgConnection::connect_with(&options).await.unwrap();
            let mut target = connection.begin().await.unwrap();
            for postgres in [false, true] {
                let budget = store.default_backup_budget();
                let mut prepared = store
                    .prepare(
                        authority(ServicePurpose::Backup),
                        BackupId::from_bytes(codec::ordered_id_16().unwrap()),
                        budget,
                    )
                    .await
                    .unwrap();
                let hold = prepared.acquire_hold().await.unwrap();
                let mut pause = prepared.pause_writes().await.unwrap();
                let mut snapshot = pause.open_cut().await.unwrap();
                pause.resume().await.unwrap();

                let (started, reading) = tokio::sync::oneshot::channel();
                let (release, gate) = std::sync::mpsc::channel();
                let source = StalledSource { started: Some(started), release: gate };
                let ctx = authority(ServicePurpose::Fsck);
                let cancel = ctx.budget.cancellation.clone();
                let operation = async {
                    if postgres {
                        import_postgres_spool(source, 4096, 4096, &[], ctx.budget.cancellation, &mut target)
                            .await
                            .map(drop)
                    } else {
                        run_fsck(
                            ctx,
                            FsckInput::Archive(ArchiveInput::with_length(source, 4096)),
                            &root.keyring(),
                            BackupOptions::default(),
                        )
                        .await
                        .map(drop)
                    }
                };
                tokio::pin!(operation);
                tokio::select! {
                    result = &mut operation => panic!("read completed before cancellation: {result:?}"),
                    ready = tokio::time::timeout(Duration::from_secs(10), reading) =>
                        ready.expect("source read must start").unwrap(),
                }
                cancel.cancel();
                tokio::time::timeout(Duration::from_secs(5), async {
                    assert!(matches!(operation.await,
                        Err(PortError::Cancelled(failure)) if failure.effect() == CommitEffect::NotCommitted
                    ));
                    // Both abandoning a cut and finishing a copy join the SQLite owner.
                    if postgres {
                        let spool = snapshot.spool(budget, Cancellation::default()).await.unwrap();
                        assert!(spool.receipt().bytes > 0);
                        spool.close().await.unwrap();
                    }
                    snapshot.close().await.unwrap();
                    hold.release().await.unwrap();
                })
                .await
                .expect("snapshot cleanup must finish before the source returns");
                release.send(()).unwrap();
            }
            target.rollback().await.unwrap();
            drop(binding);
            control.close().await;
            runtime.shutdown().await.unwrap();
        });
}
