use std::{
    fs::{File, OpenOptions},
    future::Future,
    io::{BufReader, BufWriter, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
    sync::Arc,
    time::Instant,
};

use bytes::Bytes;
pub use notarium_canonical::backup::PairedPause;
use notarium_canonical::{
    CanonicalStore,
    backup::{
        BackupPreparation, PairedBackupCut, PostgresSpoolValue,
        scan_postgres_spool_v1_with_checkpoints,
    },
    codec,
};
use notarium_control::backup::{ControlBackup, SpoolReader};
use notarium_core::{
    DomainError,
    error::{BudgetKind, PortError, ValidationReason},
    ids::{BackupId, ContentDigest, SpaceId},
    model::HistoryScope,
    ports::{
        BackupArtifactKind, BackupBudget, BackupHold, BackupParticipantPort, CallBudget,
        Cancellation, MaintenanceContext, PreparedBackup, ServicePurpose, TemporaryBackupSpool,
    },
    receipt::ChangeCursor,
};
use tokio::sync::{Semaphore, SemaphorePermit, mpsc, oneshot};
use zip::{CompressionMethod, ZipWriter, write::SimpleFileOptions};

use crate::{
    backup_format::{
        CANONICAL, CAS_DATA, CAS_INDEX, CAS_INDEX_MAGIC, CONTROL, CasRecord, MANIFEST, Manifest,
        Payload, WorkDirectory, authenticated_payload, check_history_count, copy_hash, invalid,
        io_error, measure_file,
    },
    db_integrity::{
        SpaceIdentities,
        chat::{ChatCheck, SqliteChatChecks},
    },
    export::{LimitedFile, zip_error},
    import::check_cancelled,
    maintenance::MaintenanceDeadline,
    sqlite_range::{sql_error, with_database},
};

#[derive(Clone, Debug)]
pub struct BackupOptions {
    pub max_archive_bytes: u64,
    pub max_index_records: u64,
    pub max_pg_row_bytes: u64,
    pub sqlite_verifier: crate::SqliteVerifier,
}

impl Default for BackupOptions {
    fn default() -> Self {
        Self {
            max_archive_bytes: 64 * 1024 * 1024 * 1024,
            max_index_records: 20_000_000,
            max_pg_row_bytes: 32 * 1024 * 1024,
            sqlite_verifier: crate::SqliteVerifier::default(),
        }
    }
}

impl BackupOptions {
    pub(crate) fn validate(&self) -> Result<(), PortError> {
        let hard = Self::default();
        if self.max_archive_bytes == 0
            || self.max_archive_bytes > hard.max_archive_bytes
            || self.max_index_records == 0
            || self.max_index_records > hard.max_index_records
            || self.max_pg_row_bytes == 0
            || self.max_pg_row_bytes > hard.max_pg_row_bytes
        {
            return Err(invalid(ValidationReason::InvalidLimit));
        }
        Ok(())
    }
}

#[derive(Clone, Debug)]
pub struct BackupArchive {
    pub id: BackupId,
    pub path: PathBuf,
    pub bytes: u64,
    pub digest: ContentDigest,
    pub pause: PairedPause,
}

pub(crate) struct Pair {
    pub(crate) id: BackupId,
    pub(crate) control: SpoolResource<File>,
    pub(crate) canonical: SpoolResource<File>,
    pub(crate) control_spool: SpoolResource<TemporaryBackupSpool>,
    pub(crate) canonical_spool: SpoolResource<TemporaryBackupSpool>,
    pub(crate) pause: PairedPause,
    pub(crate) spool_io: SpoolIo,
    identities: SpaceIdentities,
    cleanup: BackupWorker<()>,
    control_hold: Box<dyn BackupHold>,
    canonical_hold: Box<dyn BackupHold>,
}

// Each admitted backup can run its scanner and writer together. Their native
// work does not consume the caller's blocking pool or the external-source slots.
static BACKUP_SLOTS: Semaphore = Semaphore::const_new(4);

pub(crate) struct BackupWorkers(Arc<SemaphorePermit<'static>>);

pub(crate) struct BackupWorker<T>(oneshot::Receiver<Result<T, PortError>>);

impl BackupWorkers {
    fn reserve() -> Result<Self, PortError> {
        let slot = BACKUP_SLOTS
            .try_acquire()
            .map_err(|_| DomainError::RateLimited {
                retry_after_ms: 1_000,
                budget: BudgetKind::Concurrency,
            })?;
        Ok(Self(Arc::new(slot)))
    }

    pub(crate) fn spawn<T: Send + 'static>(
        &self,
        work: impl FnOnce() -> Result<T, PortError> + Send + 'static,
    ) -> Result<BackupWorker<T>, PortError> {
        let slot = Arc::clone(&self.0);
        let (reply, result) = oneshot::channel();
        let worker = std::thread::Builder::new()
            .name("notarium-backup-io".into())
            .spawn(move || {
                let _slot = slot;
                let _ = reply.send(work());
            })
            .map_err(io_error)?;
        drop(worker);
        Ok(BackupWorker(result))
    }
}

impl<T> BackupWorker<T> {
    async fn settle(self) -> Result<T, PortError> {
        self.0
            .await
            .map_err(|err| codec::internal_not_committed("backup_io_worker", err.to_string()))?
    }

    pub(crate) async fn wait(self, cancellation: &Cancellation) -> Result<T, PortError> {
        crate::maintenance::wait_for_io(cancellation, self.settle()).await
    }
}

// Reuse the scanner thread for opening the snapshots and reclaiming them.
// Each lease keeps its queue open, even if a participant fails or a waiter
// disappears before taking a reply. The worker exits after the last drop.
#[derive(Clone)]
pub(crate) struct SpoolIo(std::sync::mpsc::Sender<SpoolTask>);

type SpoolTask = Box<dyn FnOnce() + Send>;
type SpoolLease = SpoolResource<TemporaryBackupSpool>;

impl SpoolIo {
    fn start(workers: &BackupWorkers) -> Result<(Self, BackupWorker<()>), PortError> {
        let (send, queue) = std::sync::mpsc::channel::<SpoolTask>();
        let finished = workers.spawn(move || {
            let mut result = Ok(());
            for task in queue {
                // A failed reader must still drain the outstanding leases.
                if std::panic::catch_unwind(std::panic::AssertUnwindSafe(task)).is_err() {
                    result = Err(codec::internal_not_committed(
                        "backup_io_worker",
                        "spool worker panicked",
                    ));
                }
            }
            result
        })?;
        Ok((Self(send), finished))
    }

    pub(crate) fn run<T: Send + 'static>(
        &self,
        work: impl FnOnce() -> Result<T, PortError> + Send + 'static,
    ) -> Result<BackupWorker<T>, PortError> {
        let (reply, result) = oneshot::channel();
        self.0
            .send(Box::new(move || {
                let _ = reply.send(work());
            }))
            .map_err(|error| {
                codec::internal_not_committed("backup_io_worker", error.to_string())
            })?;
        Ok(BackupWorker(result))
    }

    fn own<T: Send + 'static>(&self, value: T) -> SpoolResource<T> {
        SpoolResource {
            value: Some(value),
            io: self.clone(),
        }
    }

    async fn spool(
        &self,
        phase: impl Future<Output = Result<TemporaryBackupSpool, PortError>>,
    ) -> Result<SpoolLease, PortError> {
        Ok(self.own(phase.await?))
    }

    async fn capture(
        &self,
        cancellation: &Cancellation,
        control: impl Future<Output = Result<TemporaryBackupSpool, PortError>>,
        canonical: impl Future<Output = Result<TemporaryBackupSpool, PortError>>,
    ) -> Result<(SpoolLease, SpoolLease), PortError> {
        let spools = join_phases(cancellation, self.spool(control), self.spool(canonical)).await;
        acknowledge_pair(
            spools,
            |_| std::future::ready(Ok(())),
            |_| std::future::ready(Ok(())),
        )
        .await
    }
}

#[derive(Clone)]
pub(crate) struct SpoolResource<T: Send + 'static> {
    value: Option<T>,
    io: SpoolIo,
}

impl<T: Send + 'static> std::ops::Deref for SpoolResource<T> {
    type Target = T;

    fn deref(&self) -> &T {
        self.value.as_ref().expect("only taken during drop")
    }
}

impl<T: Send + 'static> Drop for SpoolResource<T> {
    fn drop(&mut self) {
        if let Some(value) = self.value.take() {
            let _ = self.io.0.send(Box::new(move || drop(value)));
        }
    }
}

// Keep the directory and its lock on the CAS writer thread. If the caller
// disappears, closing the command channel still runs cleanup on that thread.
struct ArchiveWriter {
    commands: mpsc::Sender<ArchiveCommand>,
    finished: BackupWorker<()>,
}

type PublishArchive = Box<dyn FnOnce(&WorkDirectory) -> Result<(), PortError> + Send>;

enum ArchiveCommand {
    Write(Box<dyn FnOnce(&WorkDirectory) + Send>),
    Publish(PublishArchive),
}

impl ArchiveWriter {
    async fn open(
        workers: &BackupWorkers,
        cancellation: &Cancellation,
        deadline: MaintenanceDeadline,
        prepare: impl FnOnce(&Cancellation) -> Result<WorkDirectory, PortError> + Send + 'static,
    ) -> Result<Self, PortError> {
        let (ready, opened) = oneshot::channel();
        let (commands, mut queue) = mpsc::channel(1);
        let cancel = cancellation.clone();
        let finished = workers.spawn(move || {
            let files = match prepare(&cancel) {
                Ok(files) => files,
                Err(error) => {
                    let _ = ready.send(Err(error));
                    return Ok(());
                }
            };
            let _ = ready.send(Ok(()));
            while let Some(command) = queue.blocking_recv() {
                match command {
                    ArchiveCommand::Write(write) => write(&files),
                    ArchiveCommand::Publish(publish) => {
                        deadline.check(&cancel)?;
                        return publish(&files);
                    }
                }
            }
            Ok(())
        })?;
        BackupWorker(opened).wait(cancellation).await?;
        Ok(Self { commands, finished })
    }

    fn submit(&self, command: ArchiveCommand) -> Result<(), PortError> {
        // The coordinator awaits each step before submitting the next one.
        self.commands
            .try_send(command)
            .map_err(|error| codec::internal_not_committed("backup_writer", error.to_string()))
    }

    fn write<T: Send + 'static>(
        &self,
        write: impl FnOnce(&WorkDirectory) -> Result<T, PortError> + Send + 'static,
    ) -> Result<BackupWorker<T>, PortError> {
        let (reply, result) = oneshot::channel();
        self.submit(ArchiveCommand::Write(Box::new(move |files| {
            let _ = reply.send(write(files));
        })))?;
        Ok(BackupWorker(result))
    }

    async fn finish<T>(
        self,
        archive: Result<T, PortError>,
        cancellation: &Cancellation,
        publish: impl FnOnce(&WorkDirectory) -> Result<(), PortError> + Send + 'static,
    ) -> Result<T, PortError> {
        if archive.is_err() {
            drop(self.commands);
            let _ = self.finished.wait(cancellation).await;
            return archive;
        }
        self.submit(ArchiveCommand::Publish(Box::new(publish)))?;
        // Once submitted, a cancelled wait could mask a successful hard link.
        self.finished.0.await.map_err(|error| {
            codec::unknown_commit_non_idempotent("backup_archive_publish", error.to_string())
        })??;
        archive
    }
}

impl Pair {
    fn scan_references(
        &mut self,
        options: BackupOptions,
        cancellation: Cancellation,
        references: mpsc::Sender<(SpaceId, ContentDigest, ChatCheck)>,
        require_rotation: bool,
    ) -> Result<BackupWorker<()>, PortError> {
        let spool = self.canonical_spool.clone();
        let identities = std::mem::take(&mut self.identities);
        self.spool_io.run(move || {
            snapshot_references(
                &spool,
                options,
                references,
                &cancellation,
                require_rotation,
                identities,
            )
        })
    }

    pub(crate) async fn release(self, cancellation: &Cancellation) -> Result<(), PortError> {
        drop((
            self.control,
            self.canonical,
            self.control_spool,
            self.canonical_spool,
            self.spool_io,
        ));
        let (control, canonical, cleanup) = tokio::join!(
            self.control_hold.release(),
            self.canonical_hold.release(),
            self.cleanup.wait(cancellation),
        );
        control?;
        canonical?;
        cleanup
    }
}

/// Capture a paired database cut, release the writer pause, then copy stable
/// spools and held CAS to an atomically published ZIP64 archive.
pub async fn run_backup(
    ctx: MaintenanceContext,
    canonical: &CanonicalStore,
    control: &ControlBackup,
    destination: &Path,
    options: BackupOptions,
) -> Result<BackupArchive, PortError> {
    ctx.authority.require(ServicePurpose::Backup)?;
    options.validate()?;
    crate::maintenance::bounded(ctx, "paired_backup", |ctx, deadline| {
        run_backup_inner(ctx, canonical, control, destination, options, deadline)
    })
    .await
}

async fn run_backup_inner(
    mut ctx: MaintenanceContext,
    canonical: &CanonicalStore,
    control: &ControlBackup,
    destination: &Path,
    options: BackupOptions,
    deadline: MaintenanceDeadline,
) -> Result<BackupArchive, PortError> {
    let workers = BackupWorkers::reserve()?;
    let cancellation = ctx.budget.cancellation.clone();
    let writer = ArchiveWriter::open(&workers, &cancellation, deadline, {
        let destination = destination.to_owned();
        let installation = canonical.installation_id().clone();
        move |cancel| WorkDirectory::sibling(&destination, &installation, cancel)
    })
    .await?;
    let archive = async {
        deadline.check(&cancellation)?;
        ctx.budget.remaining = deadline.remaining();
        let mut pair = capture_pair(ctx.clone(), canonical, control, Some(workers)).await?;
        ctx.budget.remaining = deadline.remaining();
        let archive = write_archive(
            canonical,
            &ctx.budget,
            &mut pair,
            &writer,
            options,
            deadline,
        )
        .await;
        let id = pair.id.clone();
        let pause = pair.pause;
        // Await both release acknowledgements, including failures during copy.
        let released = pair.release(&cancellation).await;
        let digest = archive?;
        released?;
        Ok(BackupArchive {
            id,
            path: destination.to_owned(),
            bytes: digest.bytes,
            digest: digest.digest,
            pause,
        })
    }
    .await;
    writer
        .finish(archive, &cancellation, WorkDirectory::publish)
        .await
}

async fn write_archive(
    canonical: &CanonicalStore,
    budget: &CallBudget,
    pair: &mut Pair,
    writer: &ArchiveWriter,
    options: BackupOptions,
    deadline: MaintenanceDeadline,
) -> Result<Payload, PortError> {
    deadline.check(&budget.cancellation)?;
    let cas = pack_cas(canonical, budget, pair, writer, options.clone()).await?;
    let manifest = Manifest {
        version: 1,
        installation: pair.canonical_spool.receipt().witness.installation.clone(),
        backend: pair.canonical_spool.receipt().kind,
        control: Payload {
            bytes: pair.control_spool.receipt().bytes,
            digest: pair.control_spool.receipt().digest,
        },
        canonical: Payload {
            bytes: pair.canonical_spool.receipt().bytes,
            digest: pair.canonical_spool.receipt().digest,
        },
        index: cas.0,
        cas: cas.1,
    };
    let size = [
        manifest.control,
        manifest.canonical,
        manifest.index,
        manifest.cas,
    ]
    .into_iter()
    .try_fold(0_u64, |bytes, payload| bytes.checked_add(payload.bytes))
    .filter(|size| *size <= options.max_archive_bytes);
    if size.is_none() {
        return Err(invalid(ValidationReason::BudgetExceeded));
    }
    let mut control_input = pair.control.try_clone().map_err(io_error)?;
    let mut canonical_input = pair.canonical.try_clone().map_err(io_error)?;
    let spools = (pair.control_spool.clone(), pair.canonical_spool.clone());
    let cancellation = budget.cancellation.clone();
    writer
        .write(move |files| {
            let _spools = spools;
            check_cancelled(&cancellation)?;
            let mut index = File::open(files.path("cas.index")).map_err(io_error)?;
            let mut data = File::open(files.path("cas.data")).map_err(io_error)?;
            let mut archive = new_file(&files.path("backup.zip"))?;
            let mut zip = ZipWriter::new(LimitedFile::new(
                archive.try_clone().map_err(io_error)?,
                options.max_archive_bytes,
            ));
            let opts = SimpleFileOptions::default()
                .compression_method(CompressionMethod::Stored)
                .large_file(true);
            zip.start_file(MANIFEST, opts).map_err(zip_error)?;
            serde_json::to_writer(&mut zip, &manifest)
                .map_err(|err| codec::internal_not_committed("backup_manifest", err.to_string()))?;
            for (name, payload, source) in [
                (CONTROL, manifest.control, &mut control_input),
                (CANONICAL, manifest.canonical, &mut canonical_input),
                (CAS_INDEX, manifest.index, &mut index),
                (CAS_DATA, manifest.cas, &mut data),
            ] {
                source.seek(SeekFrom::Start(0)).map_err(io_error)?;
                zip.start_file(name, opts).map_err(zip_error)?;
                if copy_hash(source, &mut zip, payload.bytes, &cancellation)? != payload {
                    return Err(invalid(ValidationReason::InvalidDigest));
                }
            }
            zip.finish()
                .map_err(zip_error)?
                .file
                .sync_all()
                .map_err(io_error)?;
            measure_file(&mut archive, options.max_archive_bytes, &cancellation)
        })?
        .wait(&budget.cancellation)
        .await
}

pub(crate) async fn capture_pair(
    mut ctx: MaintenanceContext,
    canonical: &CanonicalStore,
    control: &ControlBackup,
    archive_workers: Option<BackupWorkers>,
) -> Result<Pair, PortError> {
    let started = Instant::now();
    check_cancelled(&ctx.budget.cancellation)?;
    let for_archive = archive_workers.is_some();
    let workers = match archive_workers {
        Some(workers) => workers,
        None => BackupWorkers::reserve()?,
    };
    let id = BackupId::from_bytes(codec::ordered_id_16()?);
    let mut cb = control.default_budget();
    let mut nb = canonical.default_backup_budget();
    cb.deadline = cb.deadline.min(ctx.budget.remaining);
    nb.deadline = nb.deadline.min(ctx.budget.remaining);
    let (spool_io, cleanup) = SpoolIo::start(&workers)?;
    // A participant failure stops its peer. Only an external cancellation
    // or the maintenance deadline may interrupt cleanup of either worker.
    let external = ctx.budget.cancellation.clone();
    let cancel = external.child();
    ctx.budget.cancellation = cancel.clone();
    let preparations = join_phases(
        &cancel,
        control.prepare(ctx.clone(), id.clone(), cb),
        canonical.prepare_paired_backup(ctx.clone(), id.clone(), nb),
    )
    .await;
    let (mut ctrl, mut canon) =
        acknowledge_pair(preparations, |p| p.abort(), |p| p.abort()).await?;
    let holds = join_phases(&cancel, ctrl.acquire_hold(), canon.acquire_hold()).await;
    let (control_hold, canonical_hold) =
        match acknowledge_pair(holds, |hold| hold.release(), |hold| hold.release()).await {
            Ok(holds) => holds,
            Err(error) => {
                let _ = tokio::join!(ctrl.abort(), canon.abort());
                return Err(error);
            }
        };
    let held_histories = &canonical_hold.witness().histories;
    ctx.budget.remaining = cb
        .deadline
        .min(nb.deadline)
        .saturating_sub(started.elapsed());
    let captured = async {
        let (control_spool, canonical_spool, pause) = capture_spools(
            &ctx,
            canonical,
            ctrl,
            &mut canon,
            held_histories,
            (cb, nb),
            &spool_io,
        )
        .await?;
        if control_spool.receipt().kind != canonical_spool.receipt().kind
            || control_spool.receipt().witness.installation
                != canonical_spool.receipt().witness.installation
        {
            return Err(invalid(ValidationReason::ScopeMismatch));
        }
        let cancellation = ctx.budget.cancellation.clone();
        let io = spool_io.clone();
        spool_io
            .run(move || {
                // Live fsck checks operations against the decoded databases itself.
                let mut identities = SpaceIdentities::default();
                let histories = for_archive.then_some((
                    canonical_spool.receipt().witness.histories.as_slice(),
                    &mut identities,
                ));
                let control_file = open_temporary_spool(&control_spool, histories, &cancellation)?;
                let canonical_file = open_temporary_spool(&canonical_spool, None, &cancellation)?;
                Ok((
                    io.own(control_file),
                    io.own(canonical_file),
                    control_spool,
                    canonical_spool,
                    identities,
                    pause,
                ))
            })?
            .wait(&ctx.budget.cancellation)
            .await
    }
    .await;
    let (control_file, canonical_file, control_spool, canonical_spool, identities, pause) =
        match captured {
            Ok(pair) => pair,
            Err(error) => {
                drop(spool_io);
                let _ = tokio::join!(
                    canon.abort(),
                    control_hold.release(),
                    canonical_hold.release(),
                    cleanup.wait(&external),
                );
                return Err(error);
            }
        };
    Ok(Pair {
        id,
        control: control_file,
        canonical: canonical_file,
        control_spool,
        canonical_spool,
        identities,
        pause,
        spool_io,
        cleanup,
        control_hold,
        canonical_hold,
    })
}

fn open_temporary_spool(
    spool: &TemporaryBackupSpool,
    control_histories: Option<(&[ChangeCursor], &mut SpaceIdentities)>,
    cancellation: &Cancellation,
) -> Result<File, PortError> {
    check_cancelled(cancellation)?;
    let receipt = spool.receipt();
    let expected = Payload {
        bytes: receipt.bytes,
        digest: receipt.digest,
    };
    if !spool.path().symlink_metadata().map_err(io_error)?.is_file() {
        return Err(invalid(ValidationReason::InvalidState));
    }
    let mut file = File::open(spool.path()).map_err(io_error)?;
    let metadata = file.metadata().map_err(io_error)?;
    if !metadata.is_file() || metadata.len() != receipt.bytes {
        return Err(invalid(ValidationReason::InvalidDigest));
    }
    if receipt.kind == BackupArtifactKind::PostgresSpoolV1
        && let Some((histories, identities)) = control_histories
    {
        // Check links in the authenticated stream. Only large sets of
        // distinct keys need additional passes, after both writers resumed.
        crate::db_integrity::Relations::default().verify(cancellation, |partition| {
            file.rewind().map_err(io_error)?;
            let input = authenticated_payload(BufReader::new(&mut file), expected);
            let mut reader = SpoolReader::open(input)?;
            while let Some(row) = reader.next_record()? {
                check_cancelled(cancellation)?;
                partition.control_links(row, histories, identities)?;
            }
            Ok(())
        })?;
    } else {
        if measure_file(&mut file, receipt.bytes, cancellation)? != expected {
            return Err(invalid(ValidationReason::InvalidDigest));
        }
        if let Some((histories, identities)) = control_histories {
            with_database(
                file.try_clone().map_err(io_error)?,
                receipt.bytes,
                cancellation,
                |db| {
                    crate::fsck::verify_sqlite_control_snapshot(db, &receipt.witness.installation)?;
                    crate::fsck::verify_sqlite_operations(db, histories, identities, cancellation)
                },
            )?;
        }
    }
    file.rewind().map_err(io_error)?;
    Ok(file)
}

async fn join_phases<L, R>(
    cancellation: &Cancellation,
    left: impl Future<Output = Result<L, PortError>>,
    right: impl Future<Output = Result<R, PortError>>,
) -> (Result<L, PortError>, Result<R, PortError>) {
    async fn observe<T>(
        cancellation: &Cancellation,
        phase: impl Future<Output = Result<T, PortError>>,
    ) -> Result<T, PortError> {
        let result = phase.await;
        if result.is_err() {
            cancellation.cancel();
        }
        result
    }
    tokio::join!(observe(cancellation, left), observe(cancellation, right))
}

async fn acknowledge_pair<L, R, LF, RF>(
    pair: (Result<L, PortError>, Result<R, PortError>),
    close_left: impl FnOnce(L) -> LF,
    close_right: impl FnOnce(R) -> RF,
) -> Result<(L, R), PortError>
where
    LF: Future<Output = Result<(), PortError>>,
    RF: Future<Output = Result<(), PortError>>,
{
    match pair {
        (Ok(left), Ok(right)) => Ok((left, right)),
        (Err(error), Ok(right)) => {
            let _ = close_right(right).await;
            Err(error)
        }
        (Ok(left), Err(error)) => {
            let _ = close_left(left).await;
            Err(error)
        }
        (Err(PortError::Cancelled(_)), Err(error)) | (Err(error), Err(_)) => Err(error),
    }
}

async fn capture_spools(
    ctx: &MaintenanceContext,
    canonical: &CanonicalStore,
    ctrl: Box<dyn PreparedBackup>,
    canon: &mut BackupPreparation,
    held_histories: &[ChangeCursor],
    (cb, nb): (BackupBudget, BackupBudget),
    io: &SpoolIo,
) -> Result<(SpoolLease, SpoolLease, PairedPause), PortError> {
    let PairedBackupCut {
        control: mut control_cut,
        canonical: mut canonical_cut,
        pause,
    } = canon.capture_paired(ctrl, ctx.budget.clone()).await?;
    let validation = check_history_count(canonical_cut.witness().histories.len()).and_then(|()| {
        if control_cut.witness().installation != *canonical.installation_id()
            || canonical_cut.witness().installation != *canonical.installation_id()
            || !control_cut.witness().histories.is_empty()
            || control_cut.witness().canaries.is_empty()
            || !control_cut
                .witness()
                .canaries
                .iter()
                .all(|key| key.readable)
            || !held_histories.iter().map(|c| &c.scope).eq(canonical_cut
                .witness()
                .histories
                .iter()
                .map(|c| &c.scope))
        {
            return Err(invalid(ValidationReason::InvalidAuthority));
        }
        Ok(())
    });
    // A participant can send a temporary file immediately before the
    // receiver times out. Even an unread reply must be dropped off-runtime.
    let runtime = tokio::runtime::Handle::current();
    let cancellation = ctx.budget.cancellation.clone();
    let scanner = io.clone();
    io.run(move || {
        runtime.block_on(async move {
            let result = match validation {
                Ok(()) => {
                    scanner
                        .capture(
                            &cancellation,
                            control_cut.spool_temporary(cb, cancellation.clone()),
                            canonical_cut.spool_temporary(nb, cancellation.clone()),
                        )
                        .await
                }
                Err(error) => Err(error),
            };
            let (control_close, canonical_close) =
                tokio::join!(control_cut.close(), canonical_cut.close());
            let (control, canonical) = result?;
            control_close?;
            canonical_close?;
            Ok((control, canonical, pause))
        })
    })?
    .settle()
    .await
}

struct CasInput {
    scope: HistoryScope,
    digest: ContentDigest,
    chat: ChatCheck,
    bytes: mpsc::Receiver<Bytes>,
}

async fn pack_cas(
    canonical: &CanonicalStore,
    budget: &CallBudget,
    pair: &mut Pair,
    writer: &ArchiveWriter,
    options: BackupOptions,
) -> Result<(Payload, Payload), PortError> {
    let (cas_tx, cas_rx) = mpsc::channel(1);
    let writer = writer.write({
        let cancellation = budget.cancellation.clone();
        let options = options.clone();
        move |files| {
            write_cas(
                &files.path("cas.index"),
                &files.path("cas.data"),
                cas_rx,
                options,
                &cancellation,
            )
        }
    })?;
    let (references, mut ref_rx) = mpsc::channel(16);
    let reader = pair.scan_references(options, budget.cancellation.clone(), references, true)?;
    let histories = &pair.canonical_spool.receipt().witness.histories;
    let produce = async {
        while let Some((space, digest, chat)) = ref_rx.recv().await {
            check_cancelled(&budget.cancellation)?;
            let scope = history_for(histories, &space)?;
            let (raw, bytes) = mpsc::channel(2);
            if cas_tx
                .send(CasInput {
                    scope: scope.clone(),
                    digest,
                    chat,
                    bytes,
                })
                .await
                .is_err()
            {
                break;
            }
            let streamed = canonical
                .stream_held_blob(budget, &pair.id, scope, digest, &raw)
                .await;
            if raw.is_closed() && matches!(streamed, Err(PortError::Cancelled(_))) {
                // The packer stopped reading this blob. Collect its underlying error below.
                break;
            }
            streamed?;
        }
        Ok::<_, PortError>(())
    };
    let produce = crate::maintenance::wait_for_io(&budget.cancellation, produce).await;
    drop(cas_tx);
    drop(ref_rx);
    // Both channels are closed. Even a failed pack must let the scanner
    // release its spool before reporting the original failure.
    let packed = writer.wait(&budget.cancellation).await;
    let scanned = reader.wait(&budget.cancellation).await;
    produce?;
    let packed = packed?;
    scanned?;
    Ok(packed)
}

pub(crate) async fn verify_live_cas(
    canonical: &CanonicalStore,
    budget: &CallBudget,
    pair: &mut Pair,
    options: BackupOptions,
) -> Result<(u64, u64), PortError> {
    let (references, mut rx) = mpsc::channel(16);
    let reader = pair.scan_references(
        options.clone(),
        budget.cancellation.clone(),
        references,
        false,
    )?;
    let history = &pair.canonical_spool.receipt().witness.histories;
    let verify = async {
        let mut summary = (0_u64, 0_u64);
        while let Some((space, digest, chat)) = rx.recv().await {
            check_cancelled(&budget.cancellation)?;
            let scope = history_for(history, &space)?;
            let (sender, mut body) = mpsc::channel(2);
            let stream = async {
                let result = canonical
                    .stream_held_blob(budget, &pair.id, scope, digest, &sender)
                    .await;
                drop(sender);
                result
            };
            let check_body = async {
                let mut bytes = Vec::new();
                while let Some(chunk) = body.recv().await {
                    chat.append(&mut bytes, &chunk)?;
                }
                chat.verify(&bytes)
            };
            let (verified, ()) = tokio::try_join!(stream, check_body)?;
            summary.0 += 1;
            summary.1 = summary
                .1
                .checked_add(verified)
                .ok_or_else(|| invalid(ValidationReason::BudgetExceeded))?;
            if summary.0 > options.max_index_records {
                return Err(invalid(ValidationReason::BudgetExceeded));
            }
        }
        Ok(summary)
    };
    let verify = crate::maintenance::wait_for_io(&budget.cancellation, verify).await;
    drop(rx);
    let scanned = reader.wait(&budget.cancellation).await;
    let verified = verify?;
    scanned?;
    Ok(verified)
}

fn snapshot_references(
    spool: &TemporaryBackupSpool,
    options: BackupOptions,
    output: mpsc::Sender<(SpaceId, ContentDigest, ChatCheck)>,
    cancellation: &Cancellation,
    require_rotation: bool,
    mut identities: SpaceIdentities,
) -> Result<(), PortError> {
    check_cancelled(cancellation)?;
    let path = spool.path();
    let receipt = spool.receipt();
    let bytes = receipt.bytes;
    // Live fsck has already checked these rows. For a new archive, check
    // restore's increments and compare each Space to the pinned cut in order.
    let mut expected = receipt.witness.histories.iter().enumerate();
    let mut check_cut = |cut: ChangeCursor, _epoch: i64, identity| {
        let Some((index, cursor)) = expected.next() else {
            return Err(invalid(ValidationReason::InvalidState));
        };
        if cursor != &cut {
            return Err(invalid(ValidationReason::InvalidState));
        }
        identities.observe(index, identity)
    };
    let push = |space: &str, digest: &[u8], raw: i64, chat: ChatCheck| -> Result<(), PortError> {
        check_cancelled(cancellation)?;
        chat.check_size(u64::try_from(raw).map_err(|_| invalid(ValidationReason::InvalidDigest))?)?;
        let space = SpaceId::parse(space)?;
        let digest = ContentDigest::from_bytes(
            digest
                .try_into()
                .map_err(|_| invalid(ValidationReason::InvalidDigest))?,
        );
        output
            .blocking_send((space, digest, chat))
            .map_err(|_| invalid(ValidationReason::InvalidState))
    };
    match receipt.kind {
        BackupArtifactKind::SqliteSnapshotV1 => with_database(
            File::open(path).map_err(io_error)?,
            bytes,
            cancellation,
            |db| {
                if require_rotation {
                    crate::fsck::verify_sqlite_canonical_snapshot(
                        db,
                        &receipt.witness.installation,
                    )?;
                    crate::fsck::verify_sqlite_spaces(db, true, &mut check_cut)?;
                }
                let verified =
                    crate::fsck::verify_sqlite_references(db, None, require_rotation, cancellation);
                check_cancelled(cancellation)?;
                verified?;
                let mut chats = SqliteChatChecks::new(db)?;
                let mut query = db
                    .prepare(
                        "SELECT space_id,content_blake3,raw_size FROM blob_catalog WHERE ref_count>0
                 ORDER BY space_id,content_blake3",
                    )
                    .map_err(sql_error)?;
                let mut rows = query.query([]).map_err(sql_error)?;
                while let Some(row) = rows.next().map_err(sql_error)? {
                    let space: String = row.get(0).map_err(sql_error)?;
                    let digest: Vec<u8> = row.get(1).map_err(sql_error)?;
                    push(
                        &space,
                        &digest,
                        row.get(2).map_err(sql_error)?,
                        chats.get(&space, &digest)?,
                    )?;
                }
                Ok(())
            },
        )?,
        BackupArtifactKind::PostgresSpoolV1 => {
            let mut checks = crate::db_integrity::PgRowChecks::new(true)?;
            let chats =
                crate::db_integrity::Relations::new(true)?.verify(cancellation, |keys| {
                    scan_postgres_spool_v1_with_checkpoints(
                        File::open(path).map_err(io_error)?,
                        bytes,
                        options.max_archive_bytes,
                        options.max_pg_row_bytes,
                        |table, row| {
                            check_cancelled(cancellation)?;
                            keys.canonical(&mut checks, table, row)
                        },
                        |_, _| check_cancelled(cancellation),
                    )?;
                    Ok(())
                })?;
            let mut ordinal = 0;
            scan_postgres_spool_v1_with_checkpoints(
                File::open(path).map_err(io_error)?,
                bytes,
                options.max_archive_bytes,
                options.max_pg_row_bytes,
                |table, row| {
                    check_cancelled(cancellation)?;
                    checks.check(table, row, None)?;
                    if require_rotation {
                        crate::fsck::verify_postgres_space_row(
                            table.name,
                            row,
                            true,
                            &mut check_cut,
                        )?;
                    }
                    if table.name == "blob_catalog" {
                        let [
                            PostgresSpoolValue::Text(space),
                            PostgresSpoolValue::Bytes(digest),
                            PostgresSpoolValue::Int(raw),
                            _,
                            PostgresSpoolValue::Int(references),
                            ..,
                        ] = row
                        else {
                            return Err(invalid(ValidationReason::InvalidState));
                        };
                        if *references > 0 {
                            push(space, digest, *raw, chats.get(ordinal))?;
                            ordinal += 1;
                        }
                    }
                    Ok(())
                },
                |_, _| check_cancelled(cancellation),
            )?;
        }
    }
    if require_rotation && expected.next().is_some() {
        return Err(invalid(ValidationReason::InvalidState));
    }
    Ok(())
}

fn history_for<'a>(
    histories: &'a [ChangeCursor],
    space: &SpaceId,
) -> Result<&'a HistoryScope, PortError> {
    histories
        .binary_search_by(|entry| entry.scope.space_id.cmp(space))
        .ok()
        .map(|index| &histories[index].scope)
        .ok_or_else(|| DomainError::ResourceNotFound.into())
}

fn write_cas(
    index_path: &Path,
    data_path: &Path,
    mut input: mpsc::Receiver<CasInput>,
    options: BackupOptions,
    cancellation: &Cancellation,
) -> Result<(Payload, Payload), PortError> {
    check_cancelled(cancellation)?;
    let mut index = BufWriter::new(new_file(index_path)?);
    let mut data = BufWriter::new(LimitedFile::new(
        new_file(data_path)?,
        options.max_archive_bytes,
    ));
    index.write_all(CAS_INDEX_MAGIC).map_err(io_error)?;
    index.write_all(&0_u64.to_be_bytes()).map_err(io_error)?;
    let mut entries = 0_u64;
    let mut raw_left = crate::backup_format::raw_cas_limit(options.max_archive_bytes);
    let mut previous = None;
    while let Some(mut item) = input.blocking_recv() {
        check_cancelled(cancellation)?;
        let key = (item.scope.space_id.clone(), item.digest);
        if previous.as_ref().is_some_and(|previous| previous >= &key) {
            return Err(invalid(ValidationReason::InvalidState));
        }
        if entries >= options.max_index_records {
            return Err(invalid(ValidationReason::BudgetExceeded));
        }
        let offset = data.stream_position().map_err(io_error)?;
        let (raw, hash) = compress_blob(
            &mut data,
            &mut item.bytes,
            item.chat,
            raw_left,
            cancellation,
        )?;
        raw_left -= raw;
        if hash != item.digest {
            return Err(invalid(ValidationReason::InvalidDigest));
        }
        let compressed = data.stream_position().map_err(io_error)? - offset;
        CasRecord {
            space: item.scope.space_id,
            digest: item.digest,
            offset,
            compressed,
            raw,
        }
        .write(&mut index)?;
        entries += 1;
        previous = Some(key);
    }
    check_cancelled(cancellation)?;
    index
        .seek(SeekFrom::Start(CAS_INDEX_MAGIC.len() as u64))
        .map_err(io_error)?;
    index.write_all(&entries.to_be_bytes()).map_err(io_error)?;
    index.flush().map_err(io_error)?;
    data.flush().map_err(io_error)?;
    let mut index = index
        .into_inner()
        .map_err(|err| io_error(err.into_error()))?;
    let mut data = data
        .into_inner()
        .map_err(|err| io_error(err.into_error()))?
        .file;
    Ok((
        measure_file(&mut index, options.max_archive_bytes, cancellation)?,
        measure_file(&mut data, options.max_archive_bytes, cancellation)?,
    ))
}

fn compress_blob(
    output: &mut impl Write,
    bytes: &mut mpsc::Receiver<Bytes>,
    chat: ChatCheck,
    limit: u64,
    cancellation: &Cancellation,
) -> Result<(u64, ContentDigest), PortError> {
    let mut writer = zstd::stream::write::Encoder::new(output, 3).map_err(io_error)?;
    let mut raw = 0_u64;
    let mut body = Vec::new();
    let mut hash = blake3::Hasher::new();
    while let Some(chunk) = bytes.blocking_recv() {
        check_cancelled(cancellation)?;
        raw = raw
            .checked_add(chunk.len() as u64)
            .filter(|size| *size <= limit)
            .ok_or_else(|| invalid(ValidationReason::BudgetExceeded))?;
        chat.append(&mut body, &chunk)?;
        hash.update(&chunk);
        writer.write_all(&chunk).map_err(io_error)?;
    }
    chat.verify(&body)?;
    writer.finish().map_err(io_error)?;
    Ok((raw, ContentDigest::from_bytes(*hash.finalize().as_bytes())))
}

fn new_file(path: &Path) -> Result<File, PortError> {
    let mut options = OpenOptions::new();
    options.read(true).write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    options.open(path).map_err(io_error)
}

#[cfg(test)]
mod phase_tests {
    use super::*;
    use notarium_core::{
        ids::{ArtifactId, InstallationId, RequestId},
        ports::{BackupSpool, BackupWitness, ChatInputBody, PortFuture, ServiceAuthority},
    };
    use std::{fs, time::Duration};

    fn backup_context() -> MaintenanceContext {
        MaintenanceContext {
            authority: ServiceAuthority::admit(ServicePurpose::Backup),
            budget: CallBudget {
                request: RequestId::from_bytes([1; 16]),
                cancellation: Cancellation::default(),
                remaining: Duration::from_secs(30),
            },
        }
    }

    fn destination() -> PathBuf {
        let parent =
            std::env::temp_dir().join(codec::new_prefixed_hex_id("backup_writer_").unwrap());
        fs::create_dir(&parent).unwrap();
        parent.join("archive.zip")
    }

    type CleanupGate = mpsc::UnboundedSender<(PathBuf, std::sync::mpsc::Sender<()>)>;

    struct SlowSpool(PathBuf, CleanupGate);

    impl Drop for SlowSpool {
        fn drop(&mut self) {
            let (resume, gate) = std::sync::mpsc::channel();
            if self.1.send((self.0.clone(), resume)).is_ok() {
                let _ = gate.recv_timeout(Duration::from_secs(5));
            }
            fs::remove_file(&self.0).unwrap();
            File::open(self.0.parent().unwrap())
                .unwrap()
                .sync_all()
                .unwrap();
        }
    }

    fn temporary(
        path: PathBuf,
        kind: BackupArtifactKind,
        events: &CleanupGate,
    ) -> TemporaryBackupSpool {
        fs::write(&path, []).unwrap();
        let receipt = BackupSpool {
            artifact: ArtifactId::from_bytes([1; 16]),
            kind,
            bytes: 0,
            digest: ContentDigest::from_bytes(*blake3::hash(&[]).as_bytes()),
            witness: BackupWitness {
                installation: InstallationId::from_bytes([1; 16]),
                schema_version: 1,
                histories: Vec::new(),
                canaries: Vec::new(),
            },
        };
        TemporaryBackupSpool::new(receipt, path.clone(), SlowSpool(path, events.clone()))
    }

    struct Hold(BackupWitness, Arc<Semaphore>);

    impl BackupHold for Hold {
        fn witness(&self) -> &BackupWitness {
            &self.0
        }

        fn release(self: Box<Self>) -> PortFuture<'static, ()> {
            Box::pin(async move {
                self.1.acquire().await.unwrap().forget();
                Ok(())
            })
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn pair_cleanup_yields_to_timers_and_keeps_admission_through_the_last_sync() {
        static CAPACITY: Semaphore = Semaphore::const_new(1);
        for kind in [
            BackupArtifactKind::SqliteSnapshotV1,
            BackupArtifactKind::PostgresSpoolV1,
        ] {
            for (fail_pack, cancel) in [(false, false), (true, false), (false, true)] {
                let target = destination();
                let ctx = backup_context();
                let caller = ctx.budget.cancellation.clone();
                let (events, mut paused) = mpsc::unbounded_channel();
                let holds = Arc::new(Semaphore::new(0));
                let acks = holds.clone();
                let path = target.clone();
                let run = crate::maintenance::bounded(ctx, "backup", |ctx, deadline| async move {
                    let stop = &ctx.budget.cancellation;
                    let workers = BackupWorkers(Arc::new(CAPACITY.try_acquire().unwrap()));
                    let (spool_io, cleanup) = SpoolIo::start(&workers)?;
                    let (control_spool, canonical_spool) = spool_io
                        .capture(
                            &stop.child(),
                            async { Ok(temporary(path.with_extension("control"), kind, &events)) },
                            async {
                                Ok(temporary(path.with_extension("canonical"), kind, &events))
                            },
                        )
                        .await?;
                    let pair = Pair {
                        id: BackupId::from_bytes([1; 16]),
                        control: spool_io.own(File::open(control_spool.path()).unwrap()),
                        canonical: spool_io.own(File::open(canonical_spool.path()).unwrap()),
                        control_hold: Box::new(Hold(
                            control_spool.receipt().witness.clone(),
                            acks.clone(),
                        )),
                        canonical_hold: Box::new(Hold(
                            canonical_spool.receipt().witness.clone(),
                            acks,
                        )),
                        control_spool,
                        canonical_spool,
                        spool_io,
                        cleanup,
                        identities: Default::default(),
                        pause: PairedPause {
                            confirmed: Duration::ZERO,
                            including_drain: Duration::ZERO,
                            writer_wait: Duration::ZERO,
                        },
                    };
                    let writer = ArchiveWriter::open(&workers, stop, deadline, move |cancel| {
                        WorkDirectory::sibling(&path, &InstallationId::from_bytes([1; 16]), cancel)
                    })
                    .await?;
                    let mut options = BackupOptions::default();
                    if fail_pack {
                        options.max_archive_bytes = 1;
                    }
                    let token = stop.clone();
                    let packed = writer
                        .write(move |files| {
                            let (tx, rx) = mpsc::channel(1);
                            drop(tx);
                            write_cas(
                                &files.path("cas.index"),
                                &files.path("cas.data"),
                                rx,
                                options,
                                &token,
                            )?;
                            fs::write(files.path("backup.zip"), b"complete").map_err(io_error)
                        })?
                        .wait(stop)
                        .await;
                    let released = pair.release(stop).await;
                    writer
                        .finish(packed.and(released), stop, WorkDirectory::publish)
                        .await
                });
                let mut run = std::pin::pin!(run);
                let (control, resume) = tokio::select! {
                    result = &mut run => panic!("cleanup skipped: {result:?}"),
                    event = paused.recv() => event.unwrap(),
                };
                assert!(control.exists());
                if cancel {
                    caller.cancel();
                }
                holds.add_permits(1);
                assert!(
                    tokio::time::timeout(Duration::from_millis(10), &mut run)
                        .await
                        .is_err()
                );
                holds.add_permits(1);
                if cancel {
                    assert!(matches!(
                        tokio::time::timeout(Duration::from_secs(2), &mut run)
                            .await
                            .unwrap(),
                        Err(PortError::Cancelled(_))
                    ));
                }
                assert!(CAPACITY.try_acquire().is_err());
                resume.send(()).unwrap();
                let (canonical, resume) = paused.recv().await.unwrap();
                assert!(!control.exists());
                assert!(canonical.exists());
                if !cancel {
                    assert!(
                        tokio::time::timeout(Duration::from_millis(10), &mut run)
                            .await
                            .is_err()
                    );
                }
                assert!(!target.exists());
                assert!(CAPACITY.try_acquire().is_err());
                resume.send(()).unwrap();
                if !cancel {
                    let expected = if fail_pack {
                        Err(invalid(ValidationReason::BudgetExceeded))
                    } else {
                        Ok(())
                    };
                    assert_eq!(run.await, expected);
                    assert!(!canonical.exists());
                }
                let _slot = tokio::time::timeout(Duration::from_secs(2), CAPACITY.acquire())
                    .await
                    .unwrap()
                    .unwrap();
                assert!(!canonical.exists());
                assert_eq!(target.exists(), !fail_pack && !cancel);
                fs::remove_dir_all(target.parent().unwrap()).unwrap();
            }
        }
    }

    #[tokio::test]
    async fn a_failed_peer_waits_for_the_single_spool_and_the_archive_directory() {
        for control_failed in [true, false] {
            let target = destination();
            let path = target.clone();
            let (events, mut paused) = mpsc::unbounded_channel();
            let failure = invalid(ValidationReason::InvalidState);
            let expected = failure.clone();
            let run = crate::maintenance::bounded(
                backup_context(),
                "backup",
                |ctx, deadline| async move {
                    let stop = &ctx.budget.cancellation;
                    let phase = stop.child();
                    let workers = BackupWorkers::reserve()?;
                    let (spool_io, cleanup) = SpoolIo::start(&workers)?;
                    let output = path.clone();
                    let writer = ArchiveWriter::open(&workers, stop, deadline, move |cancel| {
                        WorkDirectory::sibling(
                            &output,
                            &InstallationId::from_bytes([1; 16]),
                            cancel,
                        )
                    })
                    .await?;
                    let participant = async |control| {
                        if control == control_failed {
                            Err(failure.clone())
                        } else {
                            Ok(temporary(
                                path.with_extension("spool"),
                                BackupArtifactKind::SqliteSnapshotV1,
                                &events,
                            ))
                        }
                    };
                    let archive = spool_io
                        .capture(&phase, participant(true), participant(false))
                        .await
                        .map(drop);
                    assert!(phase.is_cancelled());
                    drop(spool_io);
                    cleanup.wait(stop).await?;
                    // Leave an outstanding write so finish must await its cleanup.
                    let _pending = writer.write(move |files| {
                        let scratch = files.path("cas.data");
                        fs::write(&scratch, b"private").map_err(io_error)?;
                        drop(SlowSpool(scratch, events));
                        Ok(())
                    })?;
                    writer.finish(archive, stop, WorkDirectory::publish).await
                },
            );
            let mut run = std::pin::pin!(run);
            let mut files = Vec::new();
            for _ in 0..2 {
                let (file, resume) = tokio::select! {
                    result = &mut run => panic!("cleanup skipped: {result:?}"),
                    event = paused.recv() => event.unwrap(),
                };
                assert!(file.exists());
                assert!(
                    tokio::time::timeout(Duration::from_millis(10), &mut run)
                        .await
                        .is_err()
                );
                resume.send(()).unwrap();
                files.push(file);
            }
            assert_eq!(run.await, Err(expected));
            assert!(!files[0].exists());
            assert!(!files[1].parent().unwrap().exists());
            assert!(!target.exists());
            fs::remove_dir_all(target.parent().unwrap()).unwrap();
        }
    }

    #[tokio::test]
    async fn cancellation_during_setup_retains_the_slot_until_scratch_cleanup() {
        static CAPACITY: Semaphore = Semaphore::const_new(1);
        let ctx = backup_context();
        let caller = ctx.budget.cancellation.clone();
        let target = destination();
        let (created, observed) = oneshot::channel();
        let (release, gate) = std::sync::mpsc::channel();
        let path = target.clone();
        let setup = crate::maintenance::bounded(ctx, "backup", |ctx, deadline| async move {
            let workers = BackupWorkers(Arc::new(CAPACITY.try_acquire().unwrap()));
            let _writer = ArchiveWriter::open(
                &workers,
                &ctx.budget.cancellation,
                deadline,
                move |cancel| {
                    let files = WorkDirectory::sibling(
                        &path,
                        &InstallationId::from_bytes([1; 16]),
                        cancel,
                    )?;
                    let data = files.path("cas.data");
                    fs::write(&data, b"private").map_err(io_error)?;
                    created.send(data).unwrap();
                    gate.recv_timeout(Duration::from_secs(5)).unwrap();
                    Ok(files)
                },
            )
            .await?;
            Ok(())
        });
        let mut setup = std::pin::pin!(setup);
        let data = tokio::select! {
            result = &mut setup => panic!("setup finished before release: {result:?}"),
            data = observed => data.unwrap(),
        };
        caller.cancel();
        assert!(matches!(
            tokio::time::timeout(Duration::from_secs(2), setup)
                .await
                .unwrap(),
            Err(PortError::Cancelled(_))
        ));
        assert!(data.exists());
        assert!(CAPACITY.try_acquire().is_err());
        release.send(()).unwrap();
        let _slot = tokio::time::timeout(Duration::from_secs(2), CAPACITY.acquire())
            .await
            .unwrap()
            .unwrap();
        assert!(!data.parent().unwrap().exists());
        assert!(!target.exists());
        fs::remove_dir_all(target.parent().unwrap()).unwrap();
    }

    async fn ready_writer(
        path: PathBuf,
        cancel: &Cancellation,
        deadline: MaintenanceDeadline,
    ) -> Result<ArchiveWriter, PortError> {
        let workers = BackupWorkers::reserve()?;
        let writer = ArchiveWriter::open(&workers, cancel, deadline, move |cancel| {
            WorkDirectory::sibling(&path, &InstallationId::from_bytes([2; 16]), cancel)
        })
        .await?;
        writer
            .write(|files| fs::write(files.path("backup.zip"), b"complete").map_err(io_error))?
            .wait(cancel)
            .await?;
        Ok(writer)
    }

    #[tokio::test]
    async fn cancellation_before_publication_leaves_the_destination_absent() {
        let target = destination();
        let path = target.clone();
        let result =
            crate::maintenance::bounded(backup_context(), "backup", |ctx, deadline| async move {
                let cancel = &ctx.budget.cancellation;
                let writer = ready_writer(path, cancel, deadline).await?;
                cancel.cancel();
                writer.finish(Ok(()), cancel, WorkDirectory::publish).await
            })
            .await;
        assert!(matches!(result, Err(PortError::Cancelled(_))));
        assert!(!target.exists());
        fs::remove_dir_all(target.parent().unwrap()).unwrap();
    }

    #[tokio::test]
    async fn cancellation_after_link_waits_for_the_writer_and_preserves_its_reply() {
        for expected in [
            Ok(()),
            Err(codec::unknown_commit_non_idempotent(
                "publish",
                "missing sync",
            )),
        ] {
            let ctx = backup_context();
            let caller = ctx.budget.cancellation.clone();
            let target = destination();
            let (linked, observed) = oneshot::channel();
            let (release, gate) = std::sync::mpsc::channel();
            let path = target.clone();
            let reply = expected.clone();
            let run = crate::maintenance::bounded(ctx, "backup", |ctx, deadline| async move {
                let cancel = &ctx.budget.cancellation;
                let writer = ready_writer(path, cancel, deadline).await?;
                writer
                    .finish(Ok(()), cancel, move |files| {
                        files.publish()?;
                        linked.send(files.path("backup.zip")).unwrap();
                        gate.recv_timeout(Duration::from_secs(5)).unwrap();
                        reply
                    })
                    .await
            });
            let mut run = std::pin::pin!(run);
            let scratch = tokio::select! {
                result = &mut run => panic!("publication finished before acknowledgement: {result:?}"),
                scratch = observed => scratch.unwrap(),
            };
            caller.cancel();
            // This timer must run on the only runtime thread while the writer is blocked.
            assert!(
                tokio::time::timeout(Duration::from_millis(10), &mut run)
                    .await
                    .is_err()
            );
            assert!(scratch.exists());
            release.send(()).unwrap();
            assert_eq!(run.await, expected);
            assert_eq!(fs::read(&target).unwrap(), b"complete");
            assert!(!scratch.parent().unwrap().exists());
            fs::remove_dir_all(target.parent().unwrap()).unwrap();
        }
    }

    #[test]
    fn packing_checks_complete_chat_bytes_across_chunk_boundaries() {
        let pack = |chat, first: Bytes, second: Bytes| {
            let (tx, mut rx) = mpsc::channel(2);
            tx.try_send(first).unwrap();
            tx.try_send(second).unwrap();
            drop(tx);
            compress_blob(
                &mut std::io::sink(),
                &mut rx,
                chat,
                u64::MAX,
                &Cancellation::default(),
            )
        };
        let mut start = vec![b'a'; ChatInputBody::MAX_ENTRY_BYTES - 2];
        start.push(0xc3);
        let start = Bytes::from(start);
        let end = Bytes::from_static(&[0xa9]);
        let (bytes, _) = pack(ChatCheck::Text, start.clone(), end.clone()).unwrap();
        assert_eq!(bytes as usize, ChatInputBody::MAX_ENTRY_BYTES);
        assert_eq!(
            pack(ChatCheck::Model, start.clone(), end),
            Err(invalid(ValidationReason::InvalidArchive))
        );
        assert_eq!(
            pack(ChatCheck::Text, start.clone(), Bytes::new()),
            Err(invalid(ValidationReason::InvalidArchive))
        );
        let over = Bytes::from_static(&[0xa9, b'x']);
        assert_eq!(
            pack(ChatCheck::Text, start.clone(), over.clone()),
            Err(invalid(ValidationReason::BudgetExceeded))
        );
        pack(ChatCheck::Skip, start, over).unwrap();
    }

    #[tokio::test]
    async fn a_cancelled_waiter_leaves_capacity_and_the_lease_with_its_worker() {
        static CAPACITY: Semaphore = Semaphore::const_new(1);
        let workers = BackupWorkers(Arc::new(CAPACITY.try_acquire().unwrap()));
        let lease = Arc::new(());
        let (started, observed) = oneshot::channel();
        let (release, gate) = std::sync::mpsc::channel();
        let worker = workers
            .spawn({
                let lease = Arc::clone(&lease);
                move || {
                    let _lease = lease;
                    started.send(()).unwrap();
                    let _ = gate.recv();
                    Ok(())
                }
            })
            .unwrap();
        observed.await.unwrap();
        drop(workers);
        let cancellation = Cancellation::default();
        cancellation.cancel();
        assert!(matches!(
            worker.wait(&cancellation).await,
            Err(PortError::Cancelled(_))
        ));
        assert!(CAPACITY.try_acquire().is_err());
        assert_eq!(Arc::strong_count(&lease), 2);
        release.send(()).unwrap();
        let _recovered = tokio::time::timeout(Duration::from_secs(2), CAPACITY.acquire())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(Arc::strong_count(&lease), 1);
    }

    #[tokio::test]
    async fn failed_participant_waits_for_the_other_phase_to_settle() {
        let cancellation = Cancellation::default();
        let error = invalid(ValidationReason::InvalidState);
        let pair = join_phases(
            &cancellation,
            async { Err::<(), _>(error.clone()) },
            async {
                cancellation.cancelled().await;
                Ok(())
            },
        )
        .await;
        let mut closed = false;
        let closed_flag = &mut closed;
        let result = acknowledge_pair(
            pair,
            |()| async { Ok(()) },
            |()| async move {
                tokio::task::yield_now().await;
                *closed_flag = true;
                Ok(())
            },
        )
        .await;
        assert_eq!(result, Err(error));
        assert!(closed);
    }

    #[tokio::test]
    async fn peer_cancellation_preserves_the_spool_failure() {
        let cancellation = Cancellation::default();
        let failure = codec::unavailable_retryable(
            "canonical_spool_failed",
            "lost backup hold",
            Duration::from_millis(10),
        );
        let phases = join_phases(
            &cancellation,
            async {
                cancellation.cancelled().await;
                check_cancelled(&cancellation)
            },
            async { Err::<(), _>(failure.clone()) },
        )
        .await;
        let result = acknowledge_pair(
            phases,
            |_| std::future::ready(Ok(())),
            |_| std::future::ready(Ok(())),
        )
        .await;
        assert_eq!(result, Err(failure));
    }
}
