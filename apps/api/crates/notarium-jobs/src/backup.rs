use std::{
    collections::HashMap,
    fs::{File, OpenOptions},
    future::Future,
    io::{BufReader, BufWriter, Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
    sync::Arc,
    time::Instant,
};

use bytes::Bytes;
use cap_std::{ambient_authority, fs::Dir};
pub use notarium_canonical::backup::PairedPause;
use notarium_canonical::{
    CanonicalStore,
    backup::{BackupPreparation, PairedBackupCut, scan_postgres_spool_v1_with_checkpoints},
    codec,
};
use notarium_control::backup::ControlBackup;
use notarium_core::{
    DomainError,
    error::{BudgetKind, PortError, ValidationReason},
    ids::{BackupId, ContentDigest, SpaceId},
    model::HistoryScope,
    ports::{
        BackupArtifactKind, BackupBudget, BackupHold, BackupParticipantPort, BackupWitness,
        CallBudget, Cancellation, MaintenanceContext, PreparedBackup, ServicePurpose,
        TemporaryBackupSpool,
    },
    receipt::ChangeCursor,
};
use tokio::sync::{Semaphore, SemaphorePermit, mpsc, oneshot};
use zip::{CompressionMethod, DateTime, ZipWriter, write::SimpleFileOptions};

use crate::{
    artifacts::ScratchDirectory,
    backup_format::{
        CANONICAL, CAS_DATA, CAS_INDEX, CAS_INDEX_MAGIC, CONTROL, CasRecord, CountingHasher,
        MANIFEST, Manifest, Payload, WorkDirectory, check_history_count, copy_hash, invalid,
        io_error, measure_file,
    },
    db_integrity::{
        SpoolRow,
        chat::{ChatCheck, SpoolChatChecks, SqliteChatChecks},
        col,
    },
    export::{LimitedFile, zip_error, zip_io},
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
        self.sqlite_verifier.validate()?;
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
    pub(crate) control: File,
    pub(crate) canonical: File,
    pub(crate) control_spool: TemporaryBackupSpool,
    pub(crate) canonical_spool: TemporaryBackupSpool,
    pub(crate) pause: PairedPause,
    pub(crate) workers: BackupWorkers,
    identities: crate::db_integrity::SpaceIdentities,
    control_hold: Box<dyn BackupHold>,
    canonical_hold: Box<dyn BackupHold>,
}

// Each admitted backup can run its scanner and writer together. Their native
// work does not consume the caller's blocking pool or the external-source slots.
static BACKUP_SLOTS: Semaphore = Semaphore::const_new(4);

#[derive(Clone)]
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
        let result = crate::maintenance::spawn_backup_io(move || {
            let _slot = slot;
            work()
        })?;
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

// Keep the directory and its lock on the CAS writer thread. If the caller
// disappears, closing the command channel still runs cleanup on that thread.
struct ArchiveWriter {
    commands: mpsc::Sender<ArchiveCommand>,
    work_root: PathBuf,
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
            let _ = ready.send(Ok(files.work_root()));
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
        let work_root = BackupWorker(opened).wait(cancellation).await?;
        Ok(Self {
            commands,
            work_root,
            finished,
        })
    }

    fn work_root(&self) -> PathBuf {
        self.work_root.clone()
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
    fn scan_backup_references(
        &self,
        options: BackupOptions,
        spill_root: PathBuf,
        cancellation: Cancellation,
        references: mpsc::Sender<(SpaceId, ContentDigest, u64)>,
    ) -> Result<BackupWorker<()>, PortError> {
        let spool = self.canonical_spool.clone();
        let identities = self.identities.clone();
        self.workers.spawn(move || {
            scan_backup_cas_references(
                &spool,
                identities,
                options,
                &spill_root,
                references,
                &cancellation,
            )
        })
    }

    fn scan_live_fsck_references(
        &self,
        options: BackupOptions,
        cancellation: Cancellation,
        references: mpsc::Sender<(SpaceId, ContentDigest, ChatCheck)>,
        chats: Option<SpoolChatChecks>,
    ) -> Result<BackupWorker<()>, PortError> {
        let spool = self.canonical_spool.clone();
        self.workers.spawn(move || {
            scan_live_cas_references(&spool, options, references, chats, &cancellation)
        })
    }

    pub(crate) async fn release(self) -> Result<(), PortError> {
        let Pair {
            control,
            canonical,
            control_spool,
            canonical_spool,
            control_hold,
            canonical_hold,
            workers,
            ..
        } = self;
        drop((control, canonical));
        let (ctrl_hold, canon_hold, ctrl_spool, canon_spool) = tokio::join!(
            control_hold.release(),
            canonical_hold.release(),
            control_spool.close(),
            canonical_spool.close(),
        );
        drop(workers);
        ctrl_hold?;
        canon_hold?;
        ctrl_spool?;
        canon_spool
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
        let released = pair.release().await;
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

fn check_spool_archive_budget(
    control_bytes: u64,
    canonical_bytes: u64,
    max_archive_bytes: u64,
) -> Result<(), PortError> {
    let minimum_bytes = control_bytes
        .checked_add(canonical_bytes)
        .and_then(|bytes| bytes.checked_add(CAS_INDEX_MAGIC.len() as u64 + 8));
    if minimum_bytes.is_none_or(|bytes| bytes > max_archive_bytes) {
        return Err(invalid(ValidationReason::BudgetExceeded));
    }
    Ok(())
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
    // Both database spools are stored uncompressed plus the mandatory 16-byte
    // CAS index header. Fail fast before scanning/packing CAS if already over budget.
    check_spool_archive_budget(
        pair.control_spool.receipt().bytes,
        pair.canonical_spool.receipt().bytes,
        options.max_archive_bytes,
    )?;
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
            let buffered = BufWriter::with_capacity(
                256 * 1024,
                LimitedFile::new(
                    archive.try_clone().map_err(io_error)?,
                    options.max_archive_bytes,
                ),
            );
            let mut zip = ZipWriter::new(buffered);
            let opts = SimpleFileOptions::default()
                .compression_method(CompressionMethod::Stored)
                .last_modified_time(DateTime::default())
                .large_file(true);
            let manifest_bytes = serde_json::to_vec(&manifest)
                .map_err(|err| codec::internal_not_committed("backup_manifest", err.to_string()))?;
            zip.start_file(MANIFEST, opts).map_err(zip_error)?;
            zip.write_all(&manifest_bytes).map_err(zip_io)?;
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
            let buffered = zip.finish().map_err(zip_error)?;
            buffered
                .into_inner()
                .map_err(|err| zip_io(err.into_error()))?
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
        let (control_spool, canonical_spool, pause) =
            capture_spools(&ctx, canonical, ctrl, &mut canon, held_histories, (cb, nb)).await?;
        if control_spool.receipt().kind != canonical_spool.receipt().kind
            || control_spool.receipt().witness.installation
                != canonical_spool.receipt().witness.installation
        {
            let _ = tokio::join!(control_spool.close(), canonical_spool.close());
            return Err(invalid(ValidationReason::ScopeMismatch));
        }
        let cancellation = ctx.budget.cancellation.clone();
        let ctrl_open = control_spool.clone();
        let canon_open = canonical_spool.clone();
        let opened = match workers.spawn(move || {
            let mut identities = crate::db_integrity::SpaceIdentities::default();
            let histories = for_archive.then_some((
                canon_open.receipt().witness.histories.as_slice(),
                &mut identities,
            ));
            let control_file = open_temporary_spool(&ctrl_open, histories, &cancellation)?;
            let canonical_file = open_temporary_spool(&canon_open, None, &cancellation)?;
            Ok((control_file, canonical_file, identities))
        }) {
            Ok(worker) => worker.wait(&ctx.budget.cancellation).await,
            Err(error) => Err(error),
        };
        match opened {
            Ok((control_file, canonical_file, identities)) => Ok((
                control_file,
                canonical_file,
                control_spool,
                canonical_spool,
                identities,
                pause,
            )),
            Err(error) => {
                let _ = tokio::join!(control_spool.close(), canonical_spool.close());
                Err(error)
            }
        }
    }
    .await;
    let (control_file, canonical_file, control_spool, canonical_spool, identities, pause) =
        match captured {
            Ok(pair) => pair,
            Err(error) => {
                let _ = tokio::join!(
                    canon.abort(),
                    control_hold.release(),
                    canonical_hold.release(),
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
        pause,
        workers,
        identities,
        control_hold,
        canonical_hold,
    })
}

fn open_temporary_spool(
    spool: &TemporaryBackupSpool,
    control_histories: Option<(&[ChangeCursor], &mut crate::db_integrity::SpaceIdentities)>,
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
        // Authenticate the PG control spool and verify Control creation
        // receipts and Space identities against Canonical histories in one pass.
        let input = crate::backup_format::authenticated_payload(
            std::io::BufReader::with_capacity(128 * 1024, &mut file),
            expected,
        );
        let mut reader = notarium_control::backup::SpoolReader::open(input)?;
        let witness = reader.witness();
        if witness.installation != receipt.witness.installation
            || witness.schema_version != receipt.witness.schema_version
        {
            return Err(invalid(ValidationReason::InvalidState));
        }
        let mut saw_epoch = false;
        while let Some(record) = reader.next_record()? {
            check_cancelled(cancellation)?;
            match &record {
                notarium_control::store::TargetRecord::V1StorageEpoch {
                    singleton,
                    epoch_version,
                    installation_id,
                    state,
                    ..
                } => {
                    crate::fsck::verify_control_epoch_record(
                        &mut saw_epoch,
                        *singleton,
                        *epoch_version,
                        installation_id,
                        state,
                        &receipt.witness.installation,
                    )?;
                }
                notarium_control::store::TargetRecord::ControlOperations { .. } => {
                    let links = record.verify_backup_operation(histories)?;
                    identities.observe(
                        links.history_index,
                        crate::db_integrity::SpaceIdentity::from_control(links.kind, &links.owner),
                    )?;
                }
                _ => {}
            }
        }
        if !saw_epoch {
            return Err(invalid(ValidationReason::InvalidState));
        }
    } else {
        if measure_file(&mut file, receipt.bytes, cancellation)? != expected {
            return Err(invalid(ValidationReason::InvalidDigest));
        }
        if let Some((histories, identities)) = control_histories
            && receipt.kind == BackupArtifactKind::SqliteSnapshotV1
        {
            with_database(
                file.try_clone().map_err(io_error)?,
                receipt.bytes,
                cancellation,
                |db| {
                    crate::fsck::verify_sqlite_control_snapshot(db, &receipt.witness.installation)?;
                    notarium_control::store::TargetTable::ControlOperations.visit_sqlite_snapshot(
                        db,
                        |record| {
                            check_cancelled(cancellation)?;
                            let links = record.verify_backup_operation(histories)?;
                            identities.observe(
                                links.history_index,
                                crate::db_integrity::SpaceIdentity::from_control(
                                    links.kind,
                                    &links.owner,
                                ),
                            )?;
                            Ok(())
                        },
                    )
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
) -> Result<(TemporaryBackupSpool, TemporaryBackupSpool, PairedPause), PortError> {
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
    let cancellation = ctx.budget.cancellation.clone();
    let result = match validation {
        Ok(()) => {
            let spools = join_phases(
                &cancellation,
                control_cut.spool(cb, cancellation.clone()),
                canonical_cut.spool(nb, cancellation.clone()),
            )
            .await;
            acknowledge_pair(spools, |s| s.close(), |s| s.close()).await
        }
        Err(error) => Err(error),
    };
    let (control_close, canonical_close) = tokio::join!(control_cut.close(), canonical_cut.close());
    let (control, canonical) = result?;
    if let Err(err) = control_close.and(canonical_close) {
        let _ = tokio::join!(control.close(), canonical.close());
        return Err(err);
    }
    Ok((control, canonical, pause))
}

struct CasInput {
    space: SpaceId,
    digest: ContentDigest,
    raw_size: u64,
    bytes: mpsc::Receiver<Bytes>,
}

async fn pack_cas(
    canonical: &CanonicalStore,
    budget: &CallBudget,
    pair: &mut Pair,
    writer: &ArchiveWriter,
    options: BackupOptions,
) -> Result<(Payload, Payload), PortError> {
    let spill_root = writer.work_root();
    let histories = &pair.canonical_spool.receipt().witness.histories;
    let pair_id = &pair.id;
    pack_cas_stream(
        &budget.cancellation,
        writer,
        options.clone(),
        |scan_cancel, references| {
            pair.scan_backup_references(options, spill_root, scan_cancel, references)
        },
        |space, digest, raw| async move {
            let scope = history_for(histories, &space)?;
            let streamed = canonical
                .stream_held_blob(budget, pair_id, scope, digest, &raw)
                .await;
            if raw.is_closed() && matches!(streamed, Err(PortError::Cancelled(_))) {
                // The packer stopped reading this blob. Collect its underlying error below.
                return Ok(false);
            }
            streamed?;
            Ok(true)
        },
    )
    .await
}

async fn pack_cas_stream<S, F, Fut>(
    cancellation: &Cancellation,
    writer: &ArchiveWriter,
    options: BackupOptions,
    spawn_scanner: S,
    stream_blob: F,
) -> Result<(Payload, Payload), PortError>
where
    S: FnOnce(
        Cancellation,
        mpsc::Sender<(SpaceId, ContentDigest, u64)>,
    ) -> Result<BackupWorker<()>, PortError>,
    F: Fn(SpaceId, ContentDigest, mpsc::Sender<Bytes>) -> Fut,
    Fut: Future<Output = Result<bool, PortError>>,
{
    let scan_cancel = cancellation.child();
    let write_cancel = cancellation.child();
    let (cas_tx, cas_rx) = mpsc::channel(2);
    let writer = writer.write({
        let write_cancel = write_cancel.clone();
        let scan_cancel = scan_cancel.clone();
        move |files| {
            let result = write_cas(
                &files.path("cas.index"),
                &files.path("cas.data"),
                cas_rx,
                options,
                &write_cancel,
            );
            if result.is_err() {
                // Stop scanning immediately even if the spool has no active CAS
                // references yet (so produce never observes a closed cas_tx).
                scan_cancel.cancel();
            }
            result
        }
    })?;
    let (references, mut ref_rx) = mpsc::channel(32);
    let reader = match spawn_scanner(scan_cancel.clone(), references) {
        Ok(reader) => reader,
        Err(err) => {
            write_cancel.cancel();
            drop(cas_tx);
            let _ = writer.wait(cancellation).await;
            return Err(err);
        }
    };
    let produce = async {
        while let Some((space, digest, raw_size)) = ref_rx.recv().await {
            check_cancelled(cancellation)?;
            let (raw, bytes) = mpsc::channel(2);
            if cas_tx
                .send(CasInput {
                    space: space.clone(),
                    digest,
                    raw_size,
                    bytes,
                })
                .await
                .is_err()
            {
                return Ok(false);
            }
            let streamed = tokio::select! {
                biased;
                () = cas_tx.closed() => Ok(false),
                res = stream_blob(space, digest, raw) => res,
            }?;
            if !streamed {
                return Ok(false);
            }
        }
        Ok::<bool, PortError>(true)
    };
    let produce = crate::maintenance::wait_for_io(cancellation, produce).await;
    drop(cas_tx);
    drop(ref_rx);
    if !matches!(produce, Ok(true)) {
        scan_cancel.cancel();
        write_cancel.cancel();
    }
    // Both channels are closed. Even a failed pack must let the scanner
    // release its spool before reporting the original failure.
    let packed = writer.wait(cancellation).await;
    if packed.is_err() {
        scan_cancel.cancel();
    }
    let scanned = reader.wait(cancellation).await;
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
    chats: Option<SpoolChatChecks>,
) -> Result<(u64, u64), PortError> {
    let (references, mut rx) = mpsc::channel(32);
    let scan_cancel = budget.cancellation.child();
    let reader =
        pair.scan_live_fsck_references(options.clone(), scan_cancel.clone(), references, chats)?;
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
    if verify.is_err() {
        scan_cancel.cancel();
    }
    let scanned = reader.wait(&budget.cancellation).await;
    let verified = verify?;
    scanned?;
    Ok(verified)
}

fn blob_ref_key(space: &str, digest: &[u8], publication: &str) -> blake3::Hash {
    let mut hasher = blake3::Hasher::new();
    hasher.update(&(space.len() as u64).to_le_bytes());
    hasher.update(space.as_bytes());
    hasher.update(&(digest.len() as u64).to_le_bytes());
    hasher.update(digest);
    hasher.update(&(publication.len() as u64).to_le_bytes());
    hasher.update(publication.as_bytes());
    hasher.finalize()
}

/// Fast single-pass CAS-reference and witness scan for online `run_backup`.
/// Full domain-level `db_integrity` verification runs in `run_fsck` and pre-restore.
fn scan_backup_cas_references(
    spool: &TemporaryBackupSpool,
    mut identities: crate::db_integrity::SpaceIdentities,
    options: BackupOptions,
    spill_root: &Path,
    output: mpsc::Sender<(SpaceId, ContentDigest, u64)>,
    cancellation: &Cancellation,
) -> Result<(), PortError> {
    check_cancelled(cancellation)?;
    let path = spool.path();
    let receipt = spool.receipt();
    let bytes = receipt.bytes;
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
    let push = |space: &str, digest: &[u8], raw_size: i64| -> Result<(), PortError> {
        check_cancelled(cancellation)?;
        let space = SpaceId::parse(space)?;
        let digest = ContentDigest::from_bytes(
            digest
                .try_into()
                .map_err(|_| invalid(ValidationReason::InvalidDigest))?,
        );
        let raw_size =
            u64::try_from(raw_size).map_err(|_| invalid(ValidationReason::InvalidState))?;
        output
            .blocking_send((space, digest, raw_size))
            .map_err(|_| invalid(ValidationReason::InvalidState))
    };
    match receipt.kind {
        BackupArtifactKind::SqliteSnapshotV1 => with_database(
            File::open(path).map_err(io_error)?,
            bytes,
            cancellation,
            |db| {
                crate::fsck::verify_sqlite_canonical_snapshot(db, &receipt.witness.installation)?;
                crate::fsck::verify_sqlite_spaces(db, true, &mut check_cut)?;
                crate::fsck::verify_sqlite_cas_refs(db, cancellation)?;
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
                    let raw_size: i64 = row.get(2).map_err(sql_error)?;
                    push(&space, &digest, raw_size)?;
                }
                Ok(())
            },
        )?,
        BackupArtifactKind::PostgresSpoolV1 => {
            const MAX_BACKUP_BLOB_REF_KEYS: usize = 128_000;
            let mut push = push;
            scan_pg_backup_spool(
                File::open(path).map_err(io_error)?,
                bytes,
                &receipt.witness,
                &options,
                spill_root,
                MAX_BACKUP_BLOB_REF_KEYS,
                &mut check_cut,
                &mut push,
                cancellation,
            )?;
        }
    }
    if expected.next().is_some() {
        return Err(invalid(ValidationReason::InvalidState));
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn scan_pg_backup_spool<R: Read>(
    source: R,
    bytes: u64,
    witness: &BackupWitness,
    options: &BackupOptions,
    spill_root: &Path,
    max_keys: usize,
    check_cut: &mut impl FnMut(
        ChangeCursor,
        i64,
        crate::db_integrity::SpaceIdentity,
    ) -> Result<(), PortError>,
    push: &mut impl FnMut(&str, &[u8], i64) -> Result<(), PortError>,
    cancellation: &Cancellation,
) -> Result<(), PortError> {
    let mut nonzero_pg_cuts: std::collections::BTreeMap<&str, ([u8; 16], i64)> = witness
        .histories
        .iter()
        .filter(|cut| cut.after.get() > 0)
        .map(|cut| {
            (
                cut.scope.space_id.as_str(),
                (*cut.scope.incarnation.as_bytes(), cut.after.get() as i64),
            )
        })
        .collect();
    let mut schema_version = 0_u32;
    let mut pg_blob_refs = PgBlobRefTracker::new(max_keys, spill_root);
    scan_postgres_spool_v1_with_checkpoints(
        source,
        bytes,
        options.max_archive_bytes,
        options.max_pg_row_bytes,
        |table, row| {
            check_cancelled(cancellation)?;
            match table.name {
                "schema_meta" => {
                    crate::fsck::verify_postgres_schema_meta_row(
                        row,
                        &witness.installation,
                        &mut schema_version,
                    )?;
                }
                "blob_catalog" => {
                    let r = SpoolRow(row);
                    let refs = r.int(const { col("blob_catalog", "ref_count") })?;
                    if refs < 0 {
                        return Err(invalid(ValidationReason::InvalidState));
                    }
                    if refs > 0 {
                        let space = r.text(const { col("blob_catalog", "space_id") })?;
                        let digest = r.bytes(const { col("blob_catalog", "content_blake3") })?;
                        let raw_size = r.int(const { col("blob_catalog", "raw_size") })?;
                        let publication = r
                            .text(const { col("blob_catalog", "current_publication_id") })
                            .map_err(|_| invalid(ValidationReason::InvalidState))?;
                        let admission = r
                            .text(const { col("blob_catalog", "admission_state") })
                            .map_err(|_| invalid(ValidationReason::InvalidState))?;
                        let state = r
                            .text(const { col("blob_catalog", "blob_state") })
                            .map_err(|_| invalid(ValidationReason::InvalidState))?;
                        let quarantined_null =
                            r.is_null(const { col("blob_catalog", "quarantined_at_ms") })?;
                        if admission != "open" || state != "active" || !quarantined_null {
                            return Err(invalid(ValidationReason::InvalidState));
                        }
                        pg_blob_refs.observe_catalog(
                            space,
                            digest,
                            publication,
                            refs,
                            cancellation,
                        )?;
                        push(space, digest, raw_size)?;
                    }
                }
                "blob_references" => {
                    let r = SpoolRow(row);
                    let space = r.text(const { col("blob_references", "space_id") })?;
                    let digest = r.bytes(const { col("blob_references", "content_blake3") })?;
                    let publication = r.text(const { col("blob_references", "publication_id") })?;
                    pg_blob_refs.observe_reference(space, digest, publication)?;
                }
                "change_commands" => {
                    let r = SpoolRow(row);
                    let space = r.text(const { col("change_commands", "space_id") })?;
                    let incarnation =
                        r.bytes(const { col("change_commands", "history_incarnation") })?;
                    let end_seq = r.int(const { col("change_commands", "last_seq") })?;
                    if nonzero_pg_cuts
                        .get(space)
                        .is_some_and(|(expected_inc, expected_end)| {
                            incarnation == expected_inc.as_slice() && end_seq == *expected_end
                        })
                    {
                        nonzero_pg_cuts.remove(space);
                    }
                }
                _ => {
                    crate::fsck::verify_postgres_space_row(table.name, row, true, &mut *check_cut)?
                }
            }
            Ok(())
        },
        |_, _| check_cancelled(cancellation),
    )?;
    if schema_version == 0 || schema_version != witness.schema_version {
        return Err(invalid(ValidationReason::InvalidState));
    }
    if !nonzero_pg_cuts.is_empty() {
        return Err(invalid(ValidationReason::InvalidArchive));
    }
    pg_blob_refs.finish(cancellation)
}

/// Enumerate active CAS catalog rows for `fsck::verify_live` after
/// `verify_databases` has already validated schema and domain integrity.
fn scan_live_cas_references(
    spool: &TemporaryBackupSpool,
    options: BackupOptions,
    output: mpsc::Sender<(SpaceId, ContentDigest, ChatCheck)>,
    chats: Option<SpoolChatChecks>,
    cancellation: &Cancellation,
) -> Result<(), PortError> {
    check_cancelled(cancellation)?;
    let path = spool.path();
    let receipt = spool.receipt();
    let bytes = receipt.bytes;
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
            let chats = chats.unwrap_or_default();
            let mut ordinal = 0;
            scan_postgres_spool_v1_with_checkpoints(
                File::open(path).map_err(io_error)?,
                bytes,
                options.max_archive_bytes,
                options.max_pg_row_bytes,
                |table, row| {
                    check_cancelled(cancellation)?;
                    if table.name == "blob_catalog" {
                        let r = SpoolRow(row);
                        let invalid_state = |_| invalid(ValidationReason::InvalidState);
                        let space = r
                            .text(const { col("blob_catalog", "space_id") })
                            .map_err(invalid_state)?;
                        let digest = r
                            .bytes(const { col("blob_catalog", "content_blake3") })
                            .map_err(invalid_state)?;
                        let raw = r
                            .int(const { col("blob_catalog", "raw_size") })
                            .map_err(invalid_state)?;
                        let references = r
                            .int(const { col("blob_catalog", "ref_count") })
                            .map_err(invalid_state)?;
                        if references > 0 {
                            push(space, digest, raw, chats.get(ordinal))?;
                            ordinal += 1;
                        }
                    }
                    Ok(())
                },
                |_, _| check_cancelled(cancellation),
            )?;
        }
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
    let mut index = BufWriter::with_capacity(128 * 1024, new_file(index_path)?);
    let mut data = CountingHasher::new(BufWriter::with_capacity(
        256 * 1024,
        LimitedFile::new(new_file(data_path)?, options.max_archive_bytes),
    ));
    let mut compressor = zstd::bulk::Compressor::new(3).map_err(io_error)?;
    let mut zstd_buf = Vec::new();
    index.write_all(CAS_INDEX_MAGIC).map_err(io_error)?;
    index.write_all(&0_u64.to_be_bytes()).map_err(io_error)?;
    let mut entries = 0_u64;
    let mut raw_left = crate::backup_format::raw_cas_limit(options.max_archive_bytes);
    let mut previous = None;
    while let Some(mut item) = input.blocking_recv() {
        check_cancelled(cancellation)?;
        let key = (item.space.clone(), item.digest);
        if previous.as_ref().is_some_and(|previous| previous >= &key) {
            return Err(invalid(ValidationReason::InvalidState));
        }
        if entries >= options.max_index_records {
            return Err(invalid(ValidationReason::BudgetExceeded));
        }
        if item.raw_size > raw_left {
            return Err(invalid(ValidationReason::BudgetExceeded));
        }
        let offset = data.bytes();
        let (raw, hash) = compress_blob(
            &mut data,
            &mut item.bytes,
            &mut compressor,
            &mut zstd_buf,
            raw_left,
            cancellation,
        )?;
        raw_left -= raw;
        if hash != item.digest || raw != item.raw_size {
            return Err(invalid(ValidationReason::InvalidDigest));
        }
        let compressed = data.bytes() - offset;
        CasRecord {
            space: item.space,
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
    data.flush().map_err(zip_io)?;
    let mut index = index
        .into_inner()
        .map_err(|err| io_error(err.into_error()))?;
    let (_data_buf, data_payload) = data.finish();
    Ok((
        measure_file(&mut index, options.max_archive_bytes, cancellation)?,
        data_payload,
    ))
}

const PG_REF_SPILL_FANOUT: usize = 16;
const PG_REF_MAX_SPILL_DEPTH: u8 = 8;

fn pg_ref_bucket(key: &blake3::Hash, depth: u8) -> usize {
    let byte = key.as_bytes()[usize::from(depth / 2)];
    if depth.is_multiple_of(2) {
        usize::from(byte >> 4)
    } else {
        usize::from(byte & 0x0f)
    }
}

fn write_pg_ref_record(
    writer: &mut BufWriter<File>,
    key: &blake3::Hash,
    delta: i64,
) -> Result<(), PortError> {
    let mut record = [0u8; 40];
    record[..32].copy_from_slice(key.as_bytes());
    record[32..].copy_from_slice(&delta.to_le_bytes());
    writer.write_all(&record).map_err(io_error)
}

fn read_pg_ref_record(
    reader: &mut BufReader<File>,
) -> Result<Option<(blake3::Hash, i64)>, PortError> {
    let mut record = [0u8; 40];
    let mut filled = 0usize;
    while filled < record.len() {
        let count = reader.read(&mut record[filled..]).map_err(io_error)?;
        if count == 0 {
            if filled == 0 {
                return Ok(None);
            }
            return Err(invalid(ValidationReason::InvalidArchive));
        }
        filled += count;
    }
    let key = blake3::Hash::from_bytes(record[..32].try_into().expect("32-byte hash"));
    let delta = i64::from_le_bytes(record[32..].try_into().expect("8-byte delta"));
    Ok(Some((key, delta)))
}

struct SpillFanout {
    batch: u64,
    depth: u8,
    writers: [Option<BufWriter<File>>; PG_REF_SPILL_FANOUT],
}

impl SpillFanout {
    fn new(batch: u64, depth: u8) -> Self {
        Self {
            batch,
            depth,
            writers: std::array::from_fn(|_| None),
        }
    }

    fn bucket_name(batch: u64, slot: usize) -> String {
        format!("p{batch}_{slot}.bin")
    }

    fn write(
        &mut self,
        scratch: &ScratchDirectory,
        key: &blake3::Hash,
        delta: i64,
    ) -> Result<(), PortError> {
        let slot = pg_ref_bucket(key, self.depth);
        if self.writers[slot].is_none() {
            let file = scratch.open_new_named(&Self::bucket_name(self.batch, slot))?;
            self.writers[slot] = Some(BufWriter::with_capacity(8 * 1024, file));
        }
        write_pg_ref_record(
            self.writers[slot].as_mut().expect("opened bucket"),
            key,
            delta,
        )
    }

    fn close_into(self, pending: &mut Vec<(String, u8)>) -> Result<(), PortError> {
        let next_depth = self.depth + 1;
        for (slot, writer) in self.writers.into_iter().enumerate() {
            if let Some(mut writer) = writer {
                writer.flush().map_err(io_error)?;
                drop(writer);
                pending.push((Self::bucket_name(self.batch, slot), next_depth));
            }
        }
        Ok(())
    }
}

struct PgBlobRefSpill {
    // Field drop order matters: close bucket file handles before ScratchDirectory
    // removes the temporary directory (required on Windows and avoids flushing into
    // an unlinked directory on Unix).
    root: SpillFanout,
    next_batch: u64,
    scratch: ScratchDirectory,
}

impl PgBlobRefSpill {
    fn open(parent: &Path) -> Result<Self, PortError> {
        let dir = Dir::open_ambient_dir(parent, ambient_authority()).map_err(io_error)?;
        let scratch = ScratchDirectory::create_in(&dir, parent)?;
        Ok(Self {
            root: SpillFanout::new(0, 0),
            next_batch: 1,
            scratch,
        })
    }

    fn write(&mut self, key: &blake3::Hash, delta: i64) -> Result<(), PortError> {
        self.root.write(&self.scratch, key, delta)
    }

    fn verify(mut self, max_keys: usize, cancellation: &Cancellation) -> Result<(), PortError> {
        let mut pending: Vec<(String, u8)> = Vec::new();
        self.root.close_into(&mut pending)?;
        let mut refs_map: HashMap<blake3::Hash, i64> = HashMap::new();
        while let Some((name, depth)) = pending.pop() {
            check_cancelled(cancellation)?;
            refs_map.clear();
            let mut reader = BufReader::with_capacity(64 * 1024, self.scratch.open_named(&name)?);
            let mut overflow = false;
            while let Some((key, delta)) = read_pg_ref_record(&mut reader)? {
                check_cancelled(cancellation)?;
                if delta > 0 {
                    if refs_map.len() >= max_keys && !refs_map.contains_key(&key) {
                        overflow = true;
                        break;
                    }
                    if refs_map.insert(key, delta).is_some() {
                        return Err(invalid(ValidationReason::InvalidArchive));
                    }
                } else if delta == -1 {
                    let Some(remaining) = refs_map.get_mut(&key) else {
                        return Err(invalid(ValidationReason::InvalidArchive));
                    };
                    *remaining -= 1;
                    if *remaining == 0 {
                        refs_map.remove(&key);
                    }
                } else {
                    return Err(invalid(ValidationReason::InvalidArchive));
                }
            }
            drop(reader);
            if overflow {
                if depth >= PG_REF_MAX_SPILL_DEPTH {
                    return Err(invalid(ValidationReason::BudgetExceeded));
                }
                refs_map.clear();
                let batch = self.next_batch;
                self.next_batch += 1;
                let mut children = SpillFanout::new(batch, depth);
                let mut reader =
                    BufReader::with_capacity(64 * 1024, self.scratch.open_named(&name)?);
                while let Some((key, delta)) = read_pg_ref_record(&mut reader)? {
                    check_cancelled(cancellation)?;
                    children.write(&self.scratch, &key, delta)?;
                }
                drop(reader);
                self.scratch.remove_named(&name)?;
                children.close_into(&mut pending)?;
            } else {
                self.scratch.remove_named(&name)?;
                if !refs_map.is_empty() {
                    return Err(invalid(ValidationReason::InvalidArchive));
                }
            }
        }
        Ok(())
    }
}

/// Linear single-pass CAS reference verifier for online PostgreSQL backups.
/// Keeps up to `max_keys` in memory; on overflow spills compact 40-byte
/// `(hash, delta)` records into hash-partitioned scratch files so the source
/// PostgreSQL spool is never decoded more than once.
struct PgBlobRefTracker<'a> {
    max_keys: usize,
    spill_root: &'a Path,
    in_memory: HashMap<blake3::Hash, i64>,
    spill: Option<PgBlobRefSpill>,
}

impl<'a> PgBlobRefTracker<'a> {
    fn new(max_keys: usize, spill_root: &'a Path) -> Self {
        Self {
            max_keys,
            spill_root,
            in_memory: HashMap::new(),
            spill: None,
        }
    }

    fn observe_catalog(
        &mut self,
        space: &str,
        digest: &[u8],
        publication: &str,
        refs: i64,
        cancellation: &Cancellation,
    ) -> Result<(), PortError> {
        let key = blob_ref_key(space, digest, publication);
        if let Some(spill) = &mut self.spill {
            return spill.write(&key, refs);
        }
        if self.in_memory.contains_key(&key) {
            return Err(invalid(ValidationReason::InvalidArchive));
        }
        if self.in_memory.len() >= self.max_keys {
            check_cancelled(cancellation)?;
            let mut spill = PgBlobRefSpill::open(self.spill_root)?;
            for (existing_key, existing_refs) in self.in_memory.drain() {
                check_cancelled(cancellation)?;
                spill.write(&existing_key, existing_refs)?;
            }
            self.in_memory.shrink_to_fit();
            spill.write(&key, refs)?;
            self.spill = Some(spill);
            return Ok(());
        }
        self.in_memory.insert(key, refs);
        Ok(())
    }

    fn observe_reference(
        &mut self,
        space: &str,
        digest: &[u8],
        publication: &str,
    ) -> Result<(), PortError> {
        let key = blob_ref_key(space, digest, publication);
        if let Some(spill) = &mut self.spill {
            return spill.write(&key, -1);
        }
        let Some(remaining) = self.in_memory.get_mut(&key) else {
            return Err(invalid(ValidationReason::InvalidArchive));
        };
        *remaining -= 1;
        if *remaining == 0 {
            self.in_memory.remove(&key);
        }
        Ok(())
    }

    fn finish(self, cancellation: &Cancellation) -> Result<(), PortError> {
        if let Some(spill) = self.spill {
            spill.verify(self.max_keys, cancellation)
        } else if !self.in_memory.is_empty() {
            Err(invalid(ValidationReason::InvalidArchive))
        } else {
            Ok(())
        }
    }
}

fn compress_blob(
    output: &mut impl Write,
    bytes: &mut mpsc::Receiver<Bytes>,
    compressor: &mut zstd::bulk::Compressor<'static>,
    zstd_buf: &mut Vec<u8>,
    limit: u64,
    cancellation: &Cancellation,
) -> Result<(u64, ContentDigest), PortError> {
    check_cancelled(cancellation)?;
    let Some(first) = bytes.blocking_recv() else {
        // Empty blob: encode an empty Zstd frame with the reusable compressor.
        zstd_buf.clear();
        zstd_buf.resize(zstd::zstd_safe::compress_bound(0), 0);
        let written = compressor
            .compress_to_buffer(&[], zstd_buf)
            .map_err(io_error)?;
        output.write_all(&zstd_buf[..written]).map_err(zip_io)?;
        return Ok((0, ContentDigest::from_bytes(*blake3::hash(&[]).as_bytes())));
    };
    let first_len = first.len() as u64;
    if first_len > limit {
        return Err(invalid(ValidationReason::BudgetExceeded));
    }
    check_cancelled(cancellation)?;
    let Some(second) = bytes.blocking_recv() else {
        // Fast path for single-chunk blobs (<= 64 KiB): reuse the persistent
        // Zstd CCtx and scratch buffer without per-blob encoder allocation.
        let hash = ContentDigest::from_bytes(*blake3::hash(&first).as_bytes());
        let bound = zstd::zstd_safe::compress_bound(first.len());
        if zstd_buf.len() < bound {
            zstd_buf.resize(bound, 0);
        }
        let written = compressor
            .compress_to_buffer(&first, zstd_buf)
            .map_err(io_error)?;
        output.write_all(&zstd_buf[..written]).map_err(zip_io)?;
        return Ok((first_len, hash));
    };
    let mut writer = zstd::stream::write::Encoder::new(output, 3).map_err(io_error)?;
    let mut hash = blake3::Hasher::new();
    let mut raw = first_len;
    hash.update(&first);
    writer.write_all(&first).map_err(zip_io)?;

    let mut next = Some(second);
    while let Some(chunk) = next {
        check_cancelled(cancellation)?;
        raw = raw
            .checked_add(chunk.len() as u64)
            .filter(|size| *size <= limit)
            .ok_or_else(|| invalid(ValidationReason::BudgetExceeded))?;
        hash.update(&chunk);
        writer.write_all(&chunk).map_err(zip_io)?;
        next = bytes.blocking_recv();
    }
    writer.finish().map_err(zip_io)?;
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
        ports::{BackupSpool, BackupWitness, PortFuture, ServiceAuthority, TemporaryBackupOwner},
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

    struct SlowSpool {
        path: PathBuf,
        events: CleanupGate,
        cleaned: bool,
    }

    impl SlowSpool {
        fn new(path: PathBuf, events: CleanupGate) -> Self {
            Self {
                path,
                events,
                cleaned: false,
            }
        }

        fn cleanup_blocking(&mut self) {
            if self.cleaned {
                return;
            }
            self.cleaned = true;
            let (resume, gate) = std::sync::mpsc::channel();
            if self.events.send((self.path.clone(), resume)).is_ok() {
                let _ = gate.recv_timeout(Duration::from_secs(5));
            }
            let _ = fs::remove_file(&self.path);
            if let Some(parent) = self.path.parent()
                && let Ok(dir) = File::open(parent)
            {
                let _ = dir.sync_all();
            }
        }
    }

    impl Drop for SlowSpool {
        fn drop(&mut self) {
            self.cleanup_blocking();
        }
    }

    impl TemporaryBackupOwner for SlowSpool {
        fn close(mut self: Box<Self>) -> PortFuture<'static, ()> {
            Box::pin(async move {
                tokio::task::spawn_blocking(move || {
                    self.cleanup_blocking();
                })
                .await
                .map_err(|err| codec::internal_not_committed("slow_spool_close", err.to_string()))
            })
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
        TemporaryBackupSpool::new(receipt, path.clone(), SlowSpool::new(path, events.clone()))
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
                    let (control_spool, canonical_spool) = acknowledge_pair(
                        join_phases(
                            &stop.child(),
                            async { Ok(temporary(path.with_extension("control"), kind, &events)) },
                            async {
                                Ok(temporary(path.with_extension("canonical"), kind, &events))
                            },
                        )
                        .await,
                        |s| s.close(),
                        |s| s.close(),
                    )
                    .await?;
                    let pair = Pair {
                        id: BackupId::from_bytes([1; 16]),
                        control: File::open(control_spool.path()).unwrap(),
                        canonical: File::open(canonical_spool.path()).unwrap(),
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
                        workers: workers.clone(),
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
                    let released = pair.release().await;
                    writer
                        .finish(packed.and(released), stop, WorkDirectory::publish)
                        .await
                });
                let mut run = std::pin::pin!(run);
                let (first, resume_first) = tokio::select! {
                    result = &mut run => panic!("cleanup skipped: {result:?}"),
                    event = paused.recv() => event.unwrap(),
                };
                let (second, resume_second) = tokio::select! {
                    result = &mut run => panic!("cleanup skipped: {result:?}"),
                    event = paused.recv() => event.unwrap(),
                };
                assert!(first.exists());
                assert!(second.exists());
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
                assert!(CAPACITY.try_acquire().is_err());
                resume_first.send(()).unwrap();
                assert!(
                    tokio::time::timeout(Duration::from_millis(10), &mut run)
                        .await
                        .is_err()
                );
                assert!(!target.exists());
                assert!(CAPACITY.try_acquire().is_err());
                resume_second.send(()).unwrap();
                let outcome = tokio::time::timeout(Duration::from_secs(2), &mut run)
                    .await
                    .unwrap();
                if cancel {
                    assert!(matches!(outcome, Err(PortError::Cancelled(_))));
                } else if fail_pack {
                    assert_eq!(outcome, Err(invalid(ValidationReason::BudgetExceeded)));
                } else {
                    assert_eq!(outcome, Ok(()));
                }
                let _slot = tokio::time::timeout(Duration::from_secs(2), CAPACITY.acquire())
                    .await
                    .unwrap()
                    .unwrap();
                assert!(!first.exists());
                assert!(!second.exists());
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
                    let archive = acknowledge_pair(
                        join_phases(&phase, participant(true), participant(false)).await,
                        |s| s.close(),
                        |s| s.close(),
                    )
                    .await
                    .map(drop);
                    assert!(phase.is_cancelled());
                    // Leave an outstanding write so finish must await its cleanup.
                    let _pending = writer.write(move |files| {
                        let scratch = files.path("cas.data");
                        fs::write(&scratch, b"private").map_err(io_error)?;
                        drop(SlowSpool::new(scratch, events));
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

    #[test]
    fn backup_options_validate_checks_sqlite_verifier_heap_bounds() {
        let mut opts = BackupOptions::default();
        assert!(opts.validate().is_ok());
        opts.sqlite_verifier.heap_bytes = crate::SqliteVerifier::MIN_HEAP_BYTES - 1;
        assert_eq!(
            opts.validate(),
            Err(invalid(ValidationReason::InvalidLimit))
        );
        opts.sqlite_verifier.heap_bytes = crate::SqliteVerifier::MAX_HEAP_BYTES + 1;
        assert_eq!(
            opts.validate(),
            Err(invalid(ValidationReason::InvalidLimit))
        );
    }

    #[test]
    fn limited_file_overflow_in_write_cas_and_zip_copy_maps_to_budget_exceeded() {
        let dir = std::env::temp_dir().join(format!(
            "notarium-backup-limit-{}",
            codec::new_prefixed_hex_id("t").unwrap()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let cancel = Cancellation::default();

        // 1. `write_cas` hits `LimitedFile::max` on incompressible bytes while
        // raw size stays well below `raw_cas_limit(max_archive_bytes)`.
        let mut incompressible = vec![0_u8; 16_384];
        blake3::Hasher::new()
            .update(b"incompressible-backup-limit")
            .finalize_xof()
            .fill(&mut incompressible);
        let digest = ContentDigest::from_bytes(*blake3::hash(&incompressible).as_bytes());
        let (tx, rx) = mpsc::channel(1);
        let (chunk_tx, chunk_rx) = mpsc::channel(1);
        chunk_tx
            .try_send(Bytes::from(incompressible.clone()))
            .unwrap();
        drop(chunk_tx);
        tx.try_send(CasInput {
            space: notarium_core::ids::SpaceId::from_bytes([1; 16]),
            digest,
            raw_size: incompressible.len() as u64,
            bytes: chunk_rx,
        })
        .unwrap();
        drop(tx);
        let opts = BackupOptions {
            max_archive_bytes: 4_096,
            ..Default::default()
        };
        let cas_err = write_cas(
            &dir.join("cas.index"),
            &dir.join("cas.data"),
            rx,
            opts.clone(),
            &cancel,
        )
        .unwrap_err();
        assert_eq!(cas_err, invalid(ValidationReason::BudgetExceeded));

        // 1b. `write_cas` rejects catalog raw_size mismatch against actual streamed bytes.
        let body = b"exact payload bytes";
        let body_digest = ContentDigest::from_bytes(*blake3::hash(body).as_bytes());
        let (tx, rx) = mpsc::channel(1);
        let (chunk_tx, chunk_rx) = mpsc::channel(1);
        chunk_tx.try_send(Bytes::from_static(body)).unwrap();
        drop(chunk_tx);
        tx.try_send(CasInput {
            space: notarium_core::ids::SpaceId::from_bytes([1; 16]),
            digest: body_digest,
            raw_size: body.len() as u64 + 1,
            bytes: chunk_rx,
        })
        .unwrap();
        drop(tx);
        let raw_mismatch_err = write_cas(
            &dir.join("cas-mismatch.index"),
            &dir.join("cas-mismatch.data"),
            rx,
            BackupOptions::default(),
            &cancel,
        )
        .unwrap_err();
        assert_eq!(raw_mismatch_err, invalid(ValidationReason::InvalidDigest));

        // 1b-ii. `write_cas` rejects catalog raw_size exceeding remaining raw CAS budget before reading bytes.
        let (tx, rx) = mpsc::channel(1);
        let (chunk_tx, chunk_rx) = mpsc::channel(1);
        drop(chunk_tx);
        tx.try_send(CasInput {
            space: notarium_core::ids::SpaceId::from_bytes([1; 16]),
            digest: body_digest,
            raw_size: crate::backup_format::raw_cas_limit(opts.max_archive_bytes) + 1,
            bytes: chunk_rx,
        })
        .unwrap();
        drop(tx);
        let raw_budget_err = write_cas(
            &dir.join("cas-raw-budget.index"),
            &dir.join("cas-raw-budget.data"),
            rx,
            opts,
            &cancel,
        )
        .unwrap_err();
        assert_eq!(raw_budget_err, invalid(ValidationReason::BudgetExceeded));

        // 1c. Oversized spool sums fail fast before CAS packing.
        assert_eq!(
            check_spool_archive_budget(2048, 2048, 4096).unwrap_err(),
            invalid(ValidationReason::BudgetExceeded)
        );
        assert_eq!(
            check_spool_archive_budget(u64::MAX, 1, u64::MAX).unwrap_err(),
            invalid(ValidationReason::BudgetExceeded)
        );
        check_spool_archive_budget(2040, 2040, 4096).unwrap();

        // 2. `copy_hash` writing into a `LimitedFile`-backed `ZipWriter` maps
        // `ErrorKind::FileTooLarge` to `ValidationReason::BudgetExceeded`.
        let archive = new_file(&dir.join("backup.zip")).unwrap();
        let buffered = BufWriter::with_capacity(64 * 1024, LimitedFile::new(archive, 4_096));
        let mut zip = ZipWriter::new(buffered);
        let zip_opts = SimpleFileOptions::default()
            .compression_method(CompressionMethod::Stored)
            .last_modified_time(DateTime::default())
            .large_file(true);
        zip.start_file(CAS_DATA, zip_opts).unwrap();
        let mut src = std::io::Cursor::new(incompressible);
        let copy_err = copy_hash(&mut src, &mut zip, 16_384, &cancel)
            .and_then(|_| {
                zip.finish()
                    .map_err(zip_error)?
                    .into_inner()
                    .map(|_| ())
                    .map_err(|err| zip_io(err.into_error()))
            })
            .unwrap_err();
        assert_eq!(copy_err, invalid(ValidationReason::BudgetExceeded));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn pg_blob_ref_tracker_spills_linearly_with_recursive_split_and_rejects_mismatches() {
        let dir = std::env::temp_dir().join(format!(
            "notarium-pg-ref-spill-{}",
            codec::new_prefixed_hex_id("t").unwrap()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let cancel = Cancellation::default();
        let space = "s00000000000000000000000000000001";
        let keys: Vec<[u8; 32]> = (0u32..96)
            .map(|i| *blake3::hash(&i.to_le_bytes()).as_bytes())
            .collect();

        // Force both initial overflow (depth 0 -> 1) and recursive bucket split (depth 1 -> 2)
        // with max_keys = 3 across 96 unique active blobs (average 6 per bucket at depth 1).
        let mut tracker = PgBlobRefTracker::new(3, &dir);
        for (i, digest) in keys.iter().enumerate() {
            let count = (i as i64 % 3) + 1;
            let pub_id = format!("pub_{i}");
            tracker
                .observe_catalog(space, digest, &pub_id, count, &cancel)
                .unwrap();
        }
        assert!(
            tracker.spill.is_some(),
            "must spill once max_keys is reached"
        );
        for (i, digest) in keys.iter().enumerate() {
            let count = (i as i64 % 3) + 1;
            let pub_id = format!("pub_{i}");
            for _ in 0..count {
                tracker.observe_reference(space, digest, &pub_id).unwrap();
            }
        }
        tracker.finish(&cancel).unwrap();
        assert_eq!(
            std::fs::read_dir(&dir).unwrap().count(),
            0,
            "spill scratch directory must be cleaned up on finish"
        );

        // Dropping a spilled tracker without finish() must close handles and clean up scratch.
        {
            let mut abandoned = PgBlobRefTracker::new(3, &dir);
            for (i, digest) in keys[..8].iter().enumerate() {
                abandoned
                    .observe_catalog(space, digest, &format!("pub_{i}"), 1, &cancel)
                    .unwrap();
            }
            assert!(abandoned.spill.is_some());
        }
        assert_eq!(
            std::fs::read_dir(&dir).unwrap().count(),
            0,
            "dropping a spilled tracker without finish() must leave scratch root empty"
        );

        // Cancellation before spill drain stops immediately with Cancelled.
        {
            let pre_cancelled = Cancellation::default();
            let mut cancelled = PgBlobRefTracker::new(3, &dir);
            for (i, digest) in keys[..3].iter().enumerate() {
                cancelled
                    .observe_catalog(space, digest, &format!("pub_{i}"), 1, &pre_cancelled)
                    .unwrap();
            }
            pre_cancelled.cancel();
            let err = cancelled
                .observe_catalog(space, &keys[3], "pub_3", 1, &pre_cancelled)
                .unwrap_err();
            assert!(matches!(err, PortError::Cancelled(_)));
        }
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 0);

        // Mismatched publication_id with matching (space, digest, ref_count) fails in both modes.
        let mut mismatched_mem = PgBlobRefTracker::new(16, &dir);
        for (i, digest) in keys[..8].iter().enumerate() {
            mismatched_mem
                .observe_catalog(space, digest, &format!("pub_{i}"), 1, &cancel)
                .unwrap();
        }
        assert_eq!(
            mismatched_mem
                .observe_reference(space, &keys[0], "pub_stale")
                .unwrap_err(),
            invalid(ValidationReason::InvalidArchive),
            "in-memory mode must reject mismatched publication_id immediately"
        );

        let mut mismatched_spill = PgBlobRefTracker::new(3, &dir);
        for (i, digest) in keys[..8].iter().enumerate() {
            mismatched_spill
                .observe_catalog(space, digest, &format!("pub_{i}"), 1, &cancel)
                .unwrap();
        }
        for (i, digest) in keys[..8].iter().enumerate() {
            let pub_id = if i == 0 {
                "pub_stale".to_string()
            } else {
                format!("pub_{i}")
            };
            mismatched_spill
                .observe_reference(space, digest, &pub_id)
                .unwrap();
        }
        assert_eq!(
            mismatched_spill.finish(&cancel).unwrap_err(),
            invalid(ValidationReason::InvalidArchive),
            "spilled mode must reject mismatched publication_id on verify"
        );

        // Missing reference in spilled mode fails with InvalidArchive.
        let mut missing = PgBlobRefTracker::new(3, &dir);
        for (i, digest) in keys.iter().enumerate() {
            missing
                .observe_catalog(space, digest, &format!("pub_{i}"), 1, &cancel)
                .unwrap();
        }
        for (i, digest) in keys[..keys.len() - 1].iter().enumerate() {
            missing
                .observe_reference(space, digest, &format!("pub_{i}"))
                .unwrap();
        }
        assert_eq!(
            missing.finish(&cancel).unwrap_err(),
            invalid(ValidationReason::InvalidArchive)
        );

        // Extra reference in spilled mode fails with InvalidArchive.
        let mut extra = PgBlobRefTracker::new(3, &dir);
        for (i, digest) in keys.iter().enumerate() {
            extra
                .observe_catalog(space, digest, &format!("pub_{i}"), 1, &cancel)
                .unwrap();
        }
        for (i, digest) in keys.iter().enumerate() {
            extra
                .observe_reference(space, digest, &format!("pub_{i}"))
                .unwrap();
        }
        extra.observe_reference(space, &keys[0], "pub_0").unwrap();
        assert_eq!(
            extra.finish(&cancel).unwrap_err(),
            invalid(ValidationReason::InvalidArchive)
        );

        // Duplicate catalog entry in spilled mode fails with InvalidArchive.
        let mut dup = PgBlobRefTracker::new(3, &dir);
        for (i, digest) in keys.iter().enumerate() {
            dup.observe_catalog(space, digest, &format!("pub_{i}"), 1, &cancel)
                .unwrap();
        }
        dup.observe_catalog(space, &keys[0], "pub_0", 1, &cancel)
            .unwrap();
        for (i, digest) in keys.iter().enumerate() {
            dup.observe_reference(space, digest, &format!("pub_{i}"))
                .unwrap();
        }
        assert_eq!(
            dup.finish(&cancel).unwrap_err(),
            invalid(ValidationReason::InvalidArchive)
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn scan_pg_backup_spool_reads_spool_once_when_spilling_and_checks_publication_ids() {
        use notarium_canonical::{
            backup::POSTGRES_SPOOL_V1_MAGIC,
            schema::manifest::{CANONICAL_SCHEMA_VERSION, CANONICAL_TABLES, manifest_checksum},
        };
        use notarium_core::{epoch::SUPPORTED_V1_EPOCH, ids::InstallationId};

        struct CountingReader<R> {
            inner: R,
            read: u64,
        }
        impl<R: Read> Read for CountingReader<R> {
            fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
                let n = self.inner.read(buf)?;
                self.read += n as u64;
                Ok(n)
            }
        }

        fn push_int(out: &mut Vec<u8>, value: i64) {
            out.push(1);
            out.extend_from_slice(&value.to_be_bytes());
        }
        fn push_null(out: &mut Vec<u8>) {
            out.push(0);
        }
        fn push_blob(out: &mut Vec<u8>, value: &[u8]) {
            out.push(1);
            out.extend_from_slice(&(value.len() as u64).to_be_bytes());
            out.extend_from_slice(&(value.len() as u32).to_be_bytes());
            out.extend_from_slice(value);
        }

        let installation = InstallationId::from_bytes([7; 16]);
        let witness = BackupWitness {
            installation: installation.clone(),
            schema_version: CANONICAL_SCHEMA_VERSION,
            canaries: Vec::new(),
            histories: Vec::new(),
        };
        let space = SpaceId::from_bytes([3; 16]);
        let mut blobs: Vec<[u8; 32]> = (0u32..32)
            .map(|i| *blake3::hash(&i.to_be_bytes()).as_bytes())
            .collect();
        blobs.sort();

        let build_spool = |tamper_pub_index: Option<usize>| -> Vec<u8> {
            let wire = codec::encode_msgpack(&witness).unwrap();
            let mut spool = POSTGRES_SPOOL_V1_MAGIC.to_vec();
            spool.extend_from_slice(&CANONICAL_SCHEMA_VERSION.to_be_bytes());
            spool.extend_from_slice(manifest_checksum().as_bytes());
            spool.extend_from_slice(&(wire.len() as u32).to_be_bytes());
            spool.extend_from_slice(&wire);
            spool.extend_from_slice(&(CANONICAL_TABLES.len() as u32).to_be_bytes());
            for table in CANONICAL_TABLES {
                spool.extend_from_slice(&(table.name.len() as u16).to_be_bytes());
                spool.extend_from_slice(table.name.as_bytes());
                spool.extend_from_slice(&(table.columns.len() as u16).to_be_bytes());
                let mut rows = 0u64;
                match table.name {
                    "schema_meta" => {
                        spool.push(1);
                        push_int(&mut spool, 1);
                        push_int(&mut spool, i64::from(CANONICAL_SCHEMA_VERSION));
                        push_int(&mut spool, i64::from(SUPPORTED_V1_EPOCH));
                        push_blob(&mut spool, installation.as_str().as_bytes());
                        push_blob(&mut spool, b"ready");
                        push_blob(&mut spool, manifest_checksum().as_bytes());
                        push_int(&mut spool, 1);
                        push_int(&mut spool, 0);
                        push_int(&mut spool, 1);
                        push_int(&mut spool, 0);
                        push_null(&mut spool);
                        rows = 1;
                    }
                    "blob_catalog" => {
                        for (i, digest) in blobs.iter().enumerate() {
                            let pub_id = format!("pub_{i:04}");
                            spool.push(1);
                            push_blob(&mut spool, space.as_str().as_bytes());
                            push_blob(&mut spool, digest);
                            push_int(&mut spool, 16);
                            push_int(&mut spool, 12);
                            push_int(&mut spool, 1);
                            push_blob(&mut spool, pub_id.as_bytes());
                            push_blob(&mut spool, b"open");
                            push_blob(&mut spool, b"active");
                            push_int(&mut spool, 1);
                            push_null(&mut spool);
                            rows += 1;
                        }
                    }
                    "blob_references" => {
                        for (i, digest) in blobs.iter().enumerate() {
                            let pub_id = if tamper_pub_index == Some(i) {
                                "pub_wrong".to_string()
                            } else {
                                format!("pub_{i:04}")
                            };
                            let owner_id = format!("n{i:04}");
                            spool.push(1);
                            push_blob(&mut spool, space.as_str().as_bytes());
                            push_blob(&mut spool, b"revision");
                            push_blob(&mut spool, owner_id.as_bytes());
                            push_blob(&mut spool, b"r1");
                            push_blob(&mut spool, b"body");
                            push_blob(&mut spool, digest);
                            push_blob(&mut spool, pub_id.as_bytes());
                            push_int(&mut spool, 1);
                            rows += 1;
                        }
                    }
                    _ => {}
                }
                spool.push(0);
                spool.extend_from_slice(&rows.to_be_bytes());
            }
            let digest = blake3::hash(&spool);
            spool.extend_from_slice(digest.as_bytes());
            spool
        };

        let dir = std::env::temp_dir().join(format!(
            "notarium-pg-scan-once-{}",
            codec::new_prefixed_hex_id("t").unwrap()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let cancel = Cancellation::default();
        let options = BackupOptions::default();

        // 1. Spilled scan decodes the PG spool in a single linear pass (exact byte count).
        let valid_spool = build_spool(None);
        let mut reader = CountingReader {
            inner: std::io::Cursor::new(valid_spool.as_slice()),
            read: 0,
        };
        let mut emitted = Vec::new();
        scan_pg_backup_spool(
            &mut reader,
            valid_spool.len() as u64,
            &witness,
            &options,
            &dir,
            3,
            &mut |_, _, _| Ok(()),
            &mut |sp, dg, raw_size| {
                emitted.push((sp.to_string(), dg.to_vec(), raw_size));
                Ok(())
            },
            &cancel,
        )
        .unwrap();
        assert_eq!(
            reader.read,
            valid_spool.len() as u64,
            "spilled PG backup scan must read the spool exactly once"
        );
        assert_eq!(emitted.len(), blobs.len());
        assert!(emitted.iter().all(|(_, _, raw)| *raw == 16));
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 0);

        // 2. Tampered blob_references.publication_id is rejected even in spilled mode.
        let tampered_spool = build_spool(Some(17));
        let mut reader = CountingReader {
            inner: std::io::Cursor::new(tampered_spool.as_slice()),
            read: 0,
        };
        let err = scan_pg_backup_spool(
            &mut reader,
            tampered_spool.len() as u64,
            &witness,
            &options,
            &dir,
            3,
            &mut |_, _, _| Ok(()),
            &mut |_, _, _| Ok(()),
            &cancel,
        )
        .unwrap_err();
        assert_eq!(err, invalid(ValidationReason::InvalidArchive));
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 0);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn early_cas_writer_failure_cancels_zero_ref_scanner_immediately() {
        static CAPACITY: Semaphore = Semaphore::const_new(1);
        let target = destination();
        let path = target.clone();
        let ctx = backup_context();
        let scanner_observed_cancel = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let observed = scanner_observed_cancel.clone();
        let res = crate::maintenance::bounded(ctx, "backup", |ctx, deadline| async move {
            let cancel = ctx.budget.cancellation.clone();
            let workers = BackupWorkers(Arc::new(CAPACITY.try_acquire().unwrap()));
            let writer = ArchiveWriter::open(&workers, &cancel, deadline, move |cancel| {
                WorkDirectory::sibling(&path, &InstallationId::from_bytes([9; 16]), cancel)
            })
            .await
            .unwrap();
            // Pre-create cas.index so write_cas fails immediately on open before any CAS reference.
            writer
                .write(|files| fs::write(files.path("cas.index"), b"collision").map_err(io_error))
                .unwrap()
                .wait(&cancel)
                .await
                .unwrap();

            let res = tokio::time::timeout(
                Duration::from_secs(2),
                pack_cas_stream(
                    &cancel,
                    &writer,
                    BackupOptions::default(),
                    move |scan_cancel, references| {
                        workers.spawn(move || {
                            let _hold_tx = references;
                            let wait_deadline = Instant::now() + Duration::from_secs(5);
                            while !scan_cancel.is_cancelled() {
                                if Instant::now() >= wait_deadline {
                                    return Err(invalid(ValidationReason::BudgetExceeded));
                                }
                                std::thread::sleep(Duration::from_millis(5));
                            }
                            observed.store(true, std::sync::atomic::Ordering::Release);
                            check_cancelled(&scan_cancel)
                        })
                    },
                    |_space, _digest, _tx| -> std::future::Ready<Result<bool, PortError>> {
                        unreachable!("no CAS references are emitted")
                    },
                ),
            )
            .await
            .expect("early write_cas error must cancel blocked scanner promptly");
            writer.finish(res, &cancel, WorkDirectory::publish).await
        })
        .await;
        assert!(
            scanner_observed_cancel.load(std::sync::atomic::Ordering::Acquire),
            "scanner must observe scan_cancel after early write_cas failure"
        );
        assert!(
            matches!(res, Err(PortError::Internal(_))),
            "expected original write_cas I/O error instead of Cancelled, got {res:?}"
        );
        fs::remove_dir_all(target.parent().unwrap()).unwrap();
    }

    #[tokio::test]
    async fn pack_cas_stream_preserves_source_shutdown_cancel_and_aborts_on_writer_error() {
        static SHUTDOWN_CAPACITY: Semaphore = Semaphore::const_new(1);
        static ABORT_CAPACITY: Semaphore = Semaphore::const_new(1);

        // 1. Source shutdown returning Cancelled before sending bytes on a non-empty
        //    blob must surface Cancelled instead of synthetic InvalidDigest from write_cas.
        let target = destination();
        let path = target.clone();
        let ctx = backup_context();
        let space = SpaceId::from_bytes([7; 16]);
        let space_for_shutdown = space.clone();
        let digest = ContentDigest::from_bytes(*blake3::hash(b"non-empty-blob").as_bytes());
        let shutdown_res = crate::maintenance::bounded(ctx, "backup", |ctx, deadline| async move {
            let cancel = ctx.budget.cancellation.clone();
            let workers = BackupWorkers(Arc::new(SHUTDOWN_CAPACITY.try_acquire().unwrap()));
            let writer = ArchiveWriter::open(&workers, &cancel, deadline, move |cancel| {
                WorkDirectory::sibling(&path, &InstallationId::from_bytes([10; 16]), cancel)
            })
            .await
            .unwrap();
            let res = pack_cas_stream(
                &cancel,
                &writer,
                BackupOptions::default(),
                move |_scan_cancel, references| {
                    workers.spawn(move || {
                        references
                            .blocking_send((space_for_shutdown, digest, 14))
                            .map_err(|_| invalid(ValidationReason::InvalidState))
                    })
                },
                |_space, _digest, raw| async move {
                    // Hold `raw` open until returning so `write_cas` does not race
                    // ahead with an early EOF before the future runs.
                    let _hold_raw = raw;
                    Err(codec::cancelled_not_committed(
                        "canonical_shutdown",
                        "runtime shutting down",
                    ))
                },
            )
            .await;
            writer.finish(res, &cancel, WorkDirectory::publish).await
        })
        .await;
        assert!(
            matches!(shutdown_res, Err(PortError::Cancelled(_))),
            "source shutdown cancellation must not be masked by write_cas InvalidDigest, got {shutdown_res:?}"
        );
        fs::remove_dir_all(target.parent().unwrap()).unwrap();

        // 2. When write_cas fails mid-blob (LimitedFile::max -> BudgetExceeded),
        //    an active stalled stream_blob future is aborted immediately via
        //    cas_tx.closed() and BudgetExceeded is preserved.
        let target = destination();
        let path = target.clone();
        let ctx = backup_context();
        let opts = BackupOptions {
            max_archive_bytes: 64 * 1024,
            ..Default::default()
        };
        let mut incompressible = vec![0_u8; 512 * 1024];
        blake3::Hasher::new()
            .update(b"pack-cas-abort-mid-blob")
            .finalize_xof()
            .fill(&mut incompressible);
        let blob_bytes = Bytes::from(incompressible);
        let blob_digest = ContentDigest::from_bytes(*blake3::hash(&blob_bytes).as_bytes());
        let stream_entered = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let entered = stream_entered.clone();
        let aborted_res = crate::maintenance::bounded(ctx, "backup", |ctx, deadline| async move {
            let cancel = ctx.budget.cancellation.clone();
            let workers = BackupWorkers(Arc::new(ABORT_CAPACITY.try_acquire().unwrap()));
            let writer = ArchiveWriter::open(&workers, &cancel, deadline, move |cancel| {
                WorkDirectory::sibling(&path, &InstallationId::from_bytes([11; 16]), cancel)
            })
            .await
            .unwrap();
            let res = tokio::time::timeout(
                Duration::from_secs(2),
                pack_cas_stream(
                    &cancel,
                    &writer,
                    opts,
                    move |_scan_cancel, references| {
                        workers.spawn(move || {
                            let _ = references.blocking_send((space, blob_digest, 512 * 1024));
                            Ok(())
                        })
                    },
                    move |_space, _digest, raw| {
                        let first = blob_bytes.slice(..256 * 1024);
                        let second = blob_bytes.slice(256 * 1024..);
                        let entered = entered.clone();
                        async move {
                            entered.store(true, std::sync::atomic::Ordering::Release);
                            let _ = raw.send(first).await;
                            let _ = raw.send(second).await;
                            // Keep `raw` alive and stall as if waiting on a slow next part GET.
                            let _hold_raw = raw;
                            std::future::pending::<Result<bool, PortError>>().await
                        }
                    },
                ),
            )
            .await
            .expect("writer failure must abort stalled stream_blob immediately");
            writer.finish(res, &cancel, WorkDirectory::publish).await
        })
        .await;
        assert!(
            stream_entered.load(std::sync::atomic::Ordering::Acquire),
            "stream_blob must be actively running before being aborted by cas_tx.closed()"
        );
        assert_eq!(aborted_res, Err(invalid(ValidationReason::BudgetExceeded)));
        fs::remove_dir_all(target.parent().unwrap()).unwrap();
    }
}
