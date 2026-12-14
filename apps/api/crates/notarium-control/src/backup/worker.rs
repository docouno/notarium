//! A bounded owner keeps native handles alive through their real cleanup ACK.
use super::{
    BackupMetrics, artifacts::Artifacts, failure, postgres::PostgresCut, protocol::Client,
    session::Session, sqlite::SqliteCut,
};
use crate::{
    keyring::KeyringWitness,
    store::{
        Backend, ControlStore,
        fence::{FileFence, sqlite_writer_lock},
    },
};
use notarium_core::{
    error::{CommitEffect, PortError},
    ids::{ArtifactId, BackupId, ContentDigest},
    ports::*,
};
use std::{
    io::{BufWriter, Read, Write},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use tokio::sync::{OwnedRwLockWriteGuard, OwnedSemaphorePermit, mpsc, oneshot};

struct HashingWriter<W: Write> {
    inner: BufWriter<W>,
    digest: blake3::Hasher,
    bytes: u64,
}
impl<W: Write> HashingWriter<W> {
    fn new(writer: W) -> Self {
        Self {
            inner: BufWriter::with_capacity(64 * 1024, writer),
            digest: blake3::Hasher::new(),
            bytes: 0,
        }
    }
    fn finish(mut self) -> std::io::Result<(W, u64, ContentDigest)> {
        self.inner.flush()?;
        let writer = self.inner.into_inner().map_err(|err| err.into_error())?;
        Ok((
            writer,
            self.bytes,
            ContentDigest::from_bytes(*self.digest.finalize().as_bytes()),
        ))
    }
}
impl<W: Write> Write for HashingWriter<W> {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let written = self.inner.write(buf)?;
        self.digest.update(&buf[..written]);
        self.bytes = self
            .bytes
            .checked_add(written as u64)
            .ok_or_else(|| std::io::Error::other("spool byte count overflow"))?;
        Ok(written)
    }
    fn flush(&mut self) -> std::io::Result<()> {
        self.inner.flush()
    }
}

pub(crate) enum Command {
    Wake,
    Pause(oneshot::Sender<Result<(), PortError>>),
    Pin(oneshot::Sender<Result<BackupWitness, PortError>>),
    Resume(oneshot::Sender<Result<(), PortError>>),
    Spool {
        budget: BackupBudget,
        cancellation: Cancellation,
        reply: oneshot::Sender<Result<TemporaryBackupSpool, PortError>>,
    },
}
enum Source {
    Sqlite(Box<SqliteCut>),
    Postgres(PostgresCut),
}
#[derive(Clone, Copy, Eq, PartialEq)]
enum Phase {
    Prepared,
    Paused,
    Pinned,
    Resumed,
    Finished,
}
struct Worker {
    store: ControlStore,
    data: notarium_core::epoch::DataRoot,
    backup: BackupId,
    keys: Vec<KeyringWitness>,
    witness: BackupWitness,
    session: Arc<Session>,
    source: Option<Source>,
    source_close: Result<(), PortError>,
    artifacts: Option<Artifacts>,
    artifact: Option<ArtifactId>,
    local_pause: Option<OwnedRwLockWriteGuard<()>>,
    file_pause: Option<FileFence>,
    phase: Phase,
    pause_started: Option<Instant>,
    metrics: BackupMetrics,
    metrics_sink: Arc<Mutex<Option<BackupMetrics>>>,
    _slot: OwnedSemaphorePermit,
}
impl Worker {
    async fn prepare(&mut self) -> Result<(), PortError> {
        self.session.check()?;
        self.artifacts = Some(Artifacts::open(&self.data, || self.session.check())?);
        let mut entropy = [0; 16];
        getrandom::fill(&mut entropy).map_err(|_| failure())?;
        let artifact = ArtifactId::from_bytes(entropy);
        self.artifact = Some(artifact.clone());
        let path = self
            .artifacts
            .as_mut()
            .ok_or_else(failure)?
            .begin(&artifact, &self.backup)?;
        let tracked = self
            .artifacts
            .as_ref()
            .ok_or_else(failure)?
            .open_partial(&artifact)?;
        self.session.track(tracked)?;
        self.source = Some(match &self.store.backend {
            Backend::Sqlite { path: source, .. } => {
                Source::Sqlite(Box::new(SqliteCut::prepare(source, &path, &self.session)?))
            }
            Backend::Postgres { pool, .. } => {
                Source::Postgres(PostgresCut::prepare(pool, &self.session, &self.witness).await?)
            }
        });
        self.session.check()?;
        self.metrics.prepare = self.session.elapsed();
        Ok(())
    }
    async fn pause(&mut self) -> Result<(), PortError> {
        if self.phase != Phase::Prepared {
            return Err(failure());
        }
        let started = Instant::now();
        self.pause_started = Some(started);
        self.local_pause = Some(
            self.session
                .operation
                .run(
                    async { Ok(self.store.writes.clone().write_owned().await) },
                    CommitEffect::NotCommitted,
                )
                .await?,
        );
        match self.source.as_mut().ok_or_else(failure)? {
            Source::Sqlite(_) => {
                let Backend::Sqlite { path, .. } = &self.store.backend else {
                    return Err(failure());
                };
                self.file_pause =
                    Some(FileFence::acquire(&sqlite_writer_lock(path), true, || {
                        self.session.check()
                    })?);
            }
            Source::Postgres(source) => source.pause(&self.session).await?,
        }
        self.metrics.drain = started.elapsed();
        self.phase = Phase::Paused;
        self.session.check()
    }
    async fn pin(&mut self) -> Result<BackupWitness, PortError> {
        if self.phase != Phase::Paused {
            return Err(failure());
        }
        let witness = match self.source.as_mut().ok_or_else(failure)? {
            Source::Sqlite(source) => source.pin(&self.witness, &self.keys, &self.session)?,
            Source::Postgres(source) => {
                source.pin(&self.witness, &self.keys, &self.session).await?
            }
        };
        self.phase = Phase::Pinned;
        Ok(witness)
    }
    async fn resume(&mut self) -> Result<(), PortError> {
        if !matches!(self.phase, Phase::Paused | Phase::Pinned) {
            return Err(failure());
        }
        // Release local_pause before awaiting PG unlock so a stalled unlock
        // never keeps local_pause held for CLEANUP_GRACE; PG writers remain
        // fenced by BACKUP_LOCK until unlock succeeds or the socket drops.
        let pg_unlock = match &mut self.source {
            Some(Source::Postgres(source)) => {
                self.local_pause.take();
                source.unlock().await
            }
            _ => Ok(()),
        };
        let file_release = if let Some(fence) = self.file_pause.take() {
            fence.release()
        } else {
            Ok(())
        };
        self.local_pause.take();
        pg_unlock?;
        file_release?;
        self.metrics.pause = self.pause_started.ok_or_else(failure)?.elapsed();
        if self.phase == Phase::Paused {
            // A coordinator may resume after another participant fails before pin.
            self.close_source().await?;
            self.phase = Phase::Finished;
        } else {
            self.phase = Phase::Resumed;
        }
        Ok(())
    }
    async fn close_source(&mut self) -> Result<(), PortError> {
        // Spooling can consume the source before final cleanup. Its first
        // close result is also the acknowledgement for snapshot.close().
        if let Some(source) = self.source.take() {
            self.source_close = match source {
                Source::Sqlite(source) => source.close(&self.session),
                Source::Postgres(source) => source.close(&self.session).await,
            };
        }
        self.source_close.clone()
    }
    async fn spool(
        &mut self,
        budget: BackupBudget,
        cancellation: Cancellation,
    ) -> Result<TemporaryBackupSpool, PortError> {
        if self.phase != Phase::Resumed {
            return Err(failure());
        }
        let started = Instant::now();
        self.session.spool_budget(budget, cancellation)?;
        let artifact = self.artifact.clone().ok_or_else(failure)?;
        let artifacts = self.artifacts.as_ref().ok_or_else(failure)?;
        let (kind, bytes, digest) = match self.source.as_mut().ok_or_else(failure)? {
            Source::Sqlite(source) => {
                source.spool(&self.session)?;
                let mut file = artifacts.open_partial(&artifact)?;
                file.sync_all().map_err(|_| failure())?;
                let mut hasher = blake3::Hasher::new();
                let mut bytes = 0u64;
                let mut chunk = [0; 65536];
                loop {
                    self.session.check()?;
                    let count = file.read(&mut chunk).map_err(|_| failure())?;
                    if count == 0 {
                        break;
                    }
                    bytes = bytes.checked_add(count as u64).ok_or_else(failure)?;
                    hasher.update(&chunk[..count]);
                }
                if file.metadata().map_err(|_| failure())?.len() != bytes {
                    return Err(failure());
                }
                drop(file);
                (
                    BackupArtifactKind::SqliteSnapshotV1,
                    bytes,
                    ContentDigest::from_bytes(*hasher.finalize().as_bytes()),
                )
            }
            Source::Postgres(source) => {
                let file = artifacts.open_partial(&artifact)?;
                let writer = source
                    .spool(
                        HashingWriter::new(file),
                        self.witness.clone(),
                        &self.session,
                    )
                    .await?;
                let (file, bytes, digest) = writer.finish().map_err(|_| failure())?;
                file.sync_all().map_err(|_| failure())?;
                if file.metadata().map_err(|_| failure())?.len() != bytes {
                    return Err(failure());
                }
                drop(file);
                (BackupArtifactKind::PostgresSpoolV1, bytes, digest)
            }
        };
        self.session.check()?;
        let receipt = BackupSpool {
            artifact,
            kind,
            bytes,
            digest,
            witness: self.witness.clone(),
        };
        // A stable complete file exists before releasing the source cut. Uploading
        // or packaging later cannot retain a database snapshot through this handle.
        #[cfg(test)]
        self.session
            .spool_copied
            .store(true, std::sync::atomic::Ordering::SeqCst);
        self.close_source().await?;
        self.session.finish_tracking()?;
        self.metrics.spool = started.elapsed();
        self.metrics.bytes = bytes;
        self.session.check()?;
        let spool = self
            .artifacts
            .as_mut()
            .ok_or_else(failure)?
            .temporary(receipt)?;
        self.phase = Phase::Finished;
        Ok(spool)
    }
    async fn run(&mut self, commands: &mut mpsc::Receiver<Command>) -> Result<(), PortError> {
        loop {
            if self.phase == Phase::Finished {
                return Ok(());
            }
            self.session.check_and_record()?;
            let command = tokio::select! {
                cmd = commands.recv() => cmd,
                _ = self.session.operation.cancellation().cancelled() => {
                    return self.session.check_and_record();
                }
            };
            match command {
                Some(Command::Wake) => (),
                Some(Command::Pause(reply)) => {
                    let result = self.pause().await;
                    let failed = result.is_err();
                    if reply.send(result).is_err() || failed {
                        return Err(failure());
                    }
                }
                Some(Command::Pin(reply)) => {
                    let result = self.pin().await;
                    let failed = result.is_err();
                    if reply.send(result).is_err() || failed {
                        return Err(failure());
                    }
                }
                Some(Command::Resume(reply)) => {
                    let result = self.resume().await;
                    let failed = result.is_err();
                    if reply.send(result).is_err() || failed {
                        return Err(failure());
                    }
                }
                Some(Command::Spool {
                    budget,
                    cancellation,
                    reply,
                }) => {
                    let result = self.spool(budget, cancellation).await;
                    let failed = result.is_err();
                    if let Err(unsent) = reply.send(result) {
                        if let Ok(spool) = unsent {
                            let _ = spool.close().await;
                        }
                        return Err(failure());
                    }
                    if failed {
                        return Err(failure());
                    }
                }
                None => return Err(failure()),
            }
        }
    }
    async fn cleanup(&mut self) -> Result<(), PortError> {
        // Release local and PostgreSQL write barriers before waiting for the
        // independent read-only snapshot connection to unwind or close.
        let fence = if let Some(fence) = self.file_pause.take() {
            fence.release()
        } else {
            Ok(())
        };
        self.local_pause.take();
        let barrier = match &mut self.source {
            Some(Source::Postgres(source)) => source.release_barrier().await,
            _ => Ok(()),
        };
        let source = self.close_source().await;
        let tracking = self.session.finish_tracking();
        let artifact = if let Some(mut artifacts) = self.artifacts.take() {
            artifacts.abort()
        } else {
            Ok(())
        };
        if let Ok(mut metrics) = self.metrics_sink.lock() {
            *metrics = Some(self.metrics.clone());
        }
        barrier?;
        source?;
        fence?;
        tracking?;
        artifact
    }
}

pub(crate) struct Start {
    pub(crate) store: ControlStore,
    pub(crate) data: notarium_core::epoch::DataRoot,
    pub(crate) backup: BackupId,
    pub(crate) keys: Vec<KeyringWitness>,
    pub(crate) witness: BackupWitness,
    pub(crate) session: Arc<Session>,
    pub(crate) slot: OwnedSemaphorePermit,
    pub(crate) metrics: Arc<Mutex<Option<BackupMetrics>>>,
}
pub(crate) async fn launch(start: Start) -> Result<Client, PortError> {
    let (commands, mut receiver) = mpsc::channel(8);
    let (ready, wait) = oneshot::channel();
    let session = start.session.clone();
    session.set_commands(&commands)?;
    let owner_session = session.clone();
    let worker = std::thread::Builder::new()
        .name("control-backup".into())
        .spawn(move || {
            // Native handles and PostgreSQL I/O share this owner's lifetime. The
            // caller may shut down its Tokio runtime while cleanup is still pending.
            let runtime = match tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            {
                Ok(runtime) => runtime,
                Err(_) => {
                    let _ = ready.send(Err(failure()));
                    drop(start.slot);
                    owner_session.finished(Err(failure()));
                    return;
                }
            };
            let mut worker = Worker {
                metrics: BackupMetrics {
                    backup: start.backup.clone(),
                    prepare: Duration::ZERO,
                    drain: Duration::ZERO,
                    pause: Duration::ZERO,
                    spool: Duration::ZERO,
                    bytes: 0,
                },
                store: start.store,
                data: start.data,
                backup: start.backup,
                keys: start.keys,
                witness: start.witness,
                session: owner_session.clone(),
                source: None,
                source_close: Ok(()),
                artifacts: None,
                artifact: None,
                local_pause: None,
                file_pause: None,
                phase: Phase::Prepared,
                pause_started: None,
                metrics_sink: start.metrics,
                _slot: start.slot,
            };
            let watch_session = owner_session.clone();
            let run = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                runtime.block_on(async {
                    let watch = tokio::spawn(watch_session.watch_background());
                    match worker.prepare().await {
                        Ok(()) => {
                            if ready.send(Ok(())).is_ok() {
                                let _ = worker.run(&mut receiver).await;
                            }
                        }
                        Err(error) => {
                            let _ = ready.send(Err(error));
                        }
                    }
                    watch.abort();
                })
            }));
            owner_session.disarm_interrupts();
            let cleanup = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                runtime.block_on(worker.cleanup())
            }))
            .unwrap_or_else(|_| Err(failure()));
            drop(worker);
            drop(runtime);
            drop(receiver);
            owner_session.finished(if run.is_err() {
                Err(failure())
            } else {
                cleanup
            });
        })
        .map_err(|_| failure())?;
    drop(worker);
    let result = session
        .operation
        .run(
            async { wait.await.map_err(|_| failure())? },
            CommitEffect::NotCommitted,
        )
        .await;
    if let Err(error) = result {
        let cause = session.check_failure();
        session.cancel();
        session.closed().await?;
        cause?;
        return Err(error);
    }
    Ok(Client { session, commands })
}
