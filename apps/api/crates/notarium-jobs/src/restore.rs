use std::{
    fs::{self, File, OpenOptions},
    io::{Read, Write},
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

use cap_fs_ext::{DirExt, FollowSymlinks, MetadataExt, OpenOptionsFollowExt, OpenOptionsSyncExt};
use cap_std::{
    ambient_authority,
    fs::{Dir, OpenOptions as CapOpenOptions},
};
use notarium_canonical::{
    CanonicalConfig, CanonicalRuntime, codec, schema::LocalCasPairingIdentity,
};
use notarium_control::{
    backup::{BackupConfig, ControlBackup},
    keyring::{Keyring, KeyringLocation, verify_backup_keys},
    store::ControlStore,
};
use notarium_core::{
    DomainError,
    epoch::{DataRoot, EpochManifestV1, ReadyState, SUPPORTED_V1_EPOCH, local_blob_shard},
    error::{PortError, ValidationReason},
    ids::{ContentDigest, HistoryIncarnation, InstallationId, SpaceId},
    ports::{
        BackupArtifactKind, BackupParticipantPort, CallBudget, MaintenanceContext, ServicePurpose,
    },
    receipt::ChangeCursor,
};
use rusqlite::{Connection, OpenFlags};
use serde::{Deserialize, Serialize};

use crate::{
    ArchiveInput, BackupOptions,
    backup_format::{
        CasRecord, MAX_BACKUP_METADATA_JSON_BYTES, check_cas_record_bounds, copy_hash, invalid,
        io_error,
    },
    db_integrity::chat::{ChatCheck, SqliteChatChecks},
    fsck::{
        ArchiveRange, VerifiedArchive, canary_identity, finish_range_read, sqlite_backup_keys,
        verify_archive, verify_sqlite_canonical_epoch, verify_sqlite_control_epoch,
        verify_sqlite_operations, verify_sqlite_spaces,
    },
    import::check_cancelled,
    maintenance::MaintenanceDeadline,
    sqlite_process::{SqliteVerifier, verify_sqlite},
    sqlite_range::sql_error,
};

const LOCAL_MANIFEST: &str = "v1-epoch.json";
const GUARD_LENGTH: usize = 64;
const IN_MEMORY_VERIFY_LIMIT: u64 = 4 * 1024 * 1024;

#[derive(Clone, Debug)]
pub enum RestoreKeyring {
    External(PathBuf),
    ProvisionDefault { separately_saved: PathBuf },
}

impl RestoreKeyring {
    fn source(&self) -> &Path {
        match self {
            Self::External(path)
            | Self::ProvisionDefault {
                separately_saved: path,
            } => path,
        }
    }

    fn is_provisioned(&self) -> bool {
        matches!(self, Self::ProvisionDefault { .. })
    }

    fn installed_path(&self, root: &DataRoot) -> PathBuf {
        match self {
            Self::External(path) => path.clone(),
            Self::ProvisionDefault { .. } => root.keyring(),
        }
    }
}

#[derive(Clone, Debug)]
pub enum RestoreTarget {
    Local {
        root: DataRoot,
        keyring: RestoreKeyring,
    },
    Cloud(Box<CloudRestoreTarget>),
}

#[derive(Clone, Debug)]
pub struct RestoreReport {
    pub installation: InstallationId,
    pub archive_digest: ContentDigest,
    pub histories: Vec<ChangeCursor>,
}

/// Verify the entire archive and external keys before creating a target
/// generation. Only an offline maintenance authority can publish it.
pub async fn run_restore(
    ctx: MaintenanceContext,
    input: ArchiveInput,
    target: RestoreTarget,
    options: BackupOptions,
) -> Result<RestoreReport, PortError> {
    ctx.authority.require(ServicePurpose::Restore)?;
    options.validate()?;
    crate::maintenance::bounded(ctx, "archive_restore", |ctx, deadline| {
        run_restore_inner(ctx, input, target, options, deadline)
    })
    .await
}

async fn run_restore_inner(
    mut ctx: MaintenanceContext,
    input: ArchiveInput,
    target: RestoreTarget,
    options: BackupOptions,
    deadline: MaintenanceDeadline,
) -> Result<RestoreReport, PortError> {
    let verification_keys = match &target {
        RestoreTarget::Local { keyring, .. } => keyring.source().to_owned(),
        RestoreTarget::Cloud(target) => target.external_keyring.clone(),
    };
    let budget = ctx.budget.clone();
    let verified = crate::maintenance::read_source(&ctx.budget.cancellation, {
        let options = options.clone();
        move || verify_archive(input, &verification_keys, &budget, options)
    })
    .await?;
    deadline.check(&ctx.budget.cancellation)?;
    ctx.budget.remaining = deadline.remaining();
    match target {
        RestoreTarget::Local { root, keyring }
            if verified.manifest.backend == BackupArtifactKind::SqliteSnapshotV1 =>
        {
            restore_local(
                ctx,
                root,
                keyring,
                verified,
                options.sqlite_verifier,
                deadline,
            )
            .await
        }
        RestoreTarget::Cloud(target)
            if verified.manifest.backend == BackupArtifactKind::PostgresSpoolV1 =>
        {
            cloud::restore(ctx, *target, verified, options, deadline).await
        }
        _ => Err(invalid(ValidationReason::ScopeMismatch)),
    }
}

// Every journal field is written, including null identities. Explicit
// deserializers keep Serde from treating a missing field as null.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Journal {
    version: u32,
    installation: InstallationId,
    digest: ContentDigest,
    #[serde(deserialize_with = "Option::deserialize")]
    existing: Option<Identity>,
    external_keyring: bool,
    histories: Vec<ChangeCursor>,
    stage: String,
    phase: Phase,
    #[serde(deserialize_with = "Option::deserialize")]
    published_manifest: Option<Identity>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "name", deny_unknown_fields)]
enum Phase {
    Build {
        #[serde(deserialize_with = "Option::deserialize")]
        directory: Option<Identity>,
    },
    Install {
        directory: Identity,
        components: Vec<(String, Identity)>,
    },
}

fn component_names(external_keyring: bool) -> impl Iterator<Item = &'static str> {
    ["v1", "blobs", "secret-keyring"]
        .into_iter()
        .filter(move |name| *name != "secret-keyring" || !external_keyring)
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Identity {
    device: u64,
    inode: u64,
}

async fn run_locked_io<T: Send + 'static>(
    lock: &Arc<RestoreLock>,
    cancellation: &notarium_core::ports::Cancellation,
    work: impl FnOnce() -> Result<T, PortError> + Send + 'static,
) -> Result<T, PortError> {
    let worker_lock = Arc::clone(lock);
    crate::maintenance::read_source(cancellation, move || {
        let _lock = worker_lock;
        work()
    })
    .await
}

async fn run_post_publication_io<T: Send + 'static>(
    lock: &Arc<RestoreLock>,
    work: impl FnOnce() -> Result<T, PortError> + Send + 'static,
) -> Result<T, PortError> {
    let worker_lock = Arc::clone(lock);
    let rx = crate::maintenance::spawn_backup_io(move || {
        let _lock = worker_lock;
        work()
    })
    .map_err(after_local_publication)?;
    rx.await
        .map_err(|_| {
            after_local_publication(codec::internal_not_committed(
                "local_restore_io",
                "local restore io worker dropped reply",
            ))
        })?
        .map_err(after_local_publication)
}

async fn run_publish_io(
    lock: &Arc<RestoreLock>,
    deadline: MaintenanceDeadline,
    cancellation: &notarium_core::ports::Cancellation,
    publish: impl FnOnce() -> Result<(), PortError> + Send + 'static,
    sync_after: impl FnOnce() -> Result<(), PortError> + Send + 'static,
) -> Result<(), PortError> {
    let worker_lock = Arc::clone(lock);
    let cancel = cancellation.clone();
    let entered_publish = Arc::new(AtomicBool::new(false));
    let entered = Arc::clone(&entered_publish);
    let rx = crate::maintenance::spawn_backup_io(move || {
        let _lock = worker_lock;
        deadline.check(&cancel)?;
        entered.store(true, Ordering::SeqCst);
        if let Err(err) = publish() {
            entered.store(false, Ordering::SeqCst);
            return Err(err);
        }
        // The receiver also handles panics caught by the pool, so it classifies
        // all failures after entering publication in one place.
        sync_after()
    })?;
    match rx.await {
        Ok(Ok(())) => Ok(()),
        Ok(Err(err)) => Err(if entered_publish.load(Ordering::SeqCst) {
            after_local_publication(err)
        } else {
            err
        }),
        Err(_) => Err(after_local_publication(codec::internal_not_committed(
            "local_restore_io",
            "local restore io worker dropped reply",
        ))),
    }
}

async fn restore_local(
    ctx: MaintenanceContext,
    root: DataRoot,
    keyring: RestoreKeyring,
    verified: VerifiedArchive,
    verifier: SqliteVerifier,
    deadline: MaintenanceDeadline,
) -> Result<RestoreReport, PortError> {
    if !cfg!(any(
        target_os = "linux",
        target_os = "android",
        target_vendor = "apple",
        target_os = "redox"
    )) {
        return Err(invalid(ValidationReason::UnsupportedContainer));
    }
    let digest = verified
        .report
        .archive_digest
        .ok_or_else(|| invalid(ValidationReason::InvalidDigest))?;
    let expected_installation = verified.report.installation.clone();
    let source_histories = verified.cuts.histories.clone();
    let keyring_source = keyring.source().to_path_buf();
    let keyring_provisioned = keyring.is_provisioned();
    let init_cancel = ctx.budget.cancellation.clone();
    let (parent, root, journal_path, lock, mut journal) =
        crate::maintenance::read_source(&ctx.budget.cancellation, move || {
            deadline.check(&init_cancel)?;
            let parent_path = root
                .root()
                .parent()
                .filter(|p| !p.as_os_str().is_empty())
                .unwrap_or(Path::new("."));
            let parent = fs::canonicalize(parent_path).map_err(io_error)?;
            let target_name = root
                .root()
                .file_name()
                .ok_or_else(|| invalid(ValidationReason::InvalidPathComponent))?;
            let root = DataRoot::new(parent.join(target_name));
            let keyring_source = fs::canonicalize(&keyring_source).map_err(io_error)?;
            if keyring_source.starts_with(root.root()) {
                return Err(invalid(ValidationReason::ScopeMismatch));
            }
            deadline.check(&init_cancel)?;
            let lock_key = blake3::hash(target_name.as_encoded_bytes());
            let journal_path = parent.join(format!(".notarium-restore-{lock_key}.json"));
            let lock = acquire_lock(&parent.join(format!(".notarium-restore-{lock_key}.lock")))?;
            let journal = if exists(&journal_path)? {
                let journal = read_journal(&journal_path)?;
                if journal.version != 1
                    || journal.digest != digest
                    || journal.installation != expected_installation
                    || journal.external_keyring == keyring_provisioned
                    || !same_cuts(&journal.histories, &source_histories)
                    || !valid_stage(&journal.stage)
                {
                    return Err(invalid(ValidationReason::InvalidDigest));
                }
                journal
            } else {
                let existing = directory_identity(root.root())?;
                if existing.is_some()
                    && fs::read_dir(root.root())
                        .map_err(io_error)?
                        .next()
                        .is_some()
                {
                    return Err(invalid(ValidationReason::InvalidState));
                }
                let mut histories = source_histories;
                for (index, cursor) in histories.iter_mut().enumerate() {
                    if index % 256 == 0 {
                        deadline.check(&init_cancel)?;
                    }
                    cursor.scope.incarnation = HistoryIncarnation::from_bytes(codec::csprng_16()?);
                }
                deadline.check(&init_cancel)?;
                let journal = Journal {
                    version: 1,
                    installation: expected_installation,
                    digest,
                    existing,
                    external_keyring: !keyring_provisioned,
                    histories,
                    stage: codec::new_prefixed_hex_id(".notarium-restore-generation-")?,
                    phase: Phase::Build { directory: None },
                    published_manifest: None,
                };
                save_journal(&journal_path, &journal)?;
                journal
            };
            Ok((parent, root, journal_path, lock, journal))
        })
        .await?;

    // same_cuts ties the journal to the ordered source rows, including on replay.
    let epochs = verified.cuts.epochs.clone();
    let expected_revisions = verified.report.revisions;
    let expected_blobs = verified.report.blobs;
    let provisioned_keys = keyring.is_provisioned().then(|| {
        verified
            .keys
            .iter()
            .map(|key| format!("{}.json", key.key))
            .collect::<Vec<_>>()
    });
    let recovery = if let Phase::Build { .. } = journal.phase {
        check_cancelled(&ctx.budget.cancellation)?;
        let stage = DataRoot::new(parent.join(&journal.stage));
        let (prepared_journal, identity) = {
            let root_cl = root.clone();
            let parent_cl = parent.clone();
            let stage_root = stage.root().to_path_buf();
            let journal_path_cl = journal_path.clone();
            let mut stage_journal = journal;
            let stage_keys = provisioned_keys.clone();
            let stage_cancel = ctx.budget.cancellation.clone();
            run_locked_io(&lock, &ctx.budget.cancellation, move || {
                deadline.check(&stage_cancel)?;
                require_empty_target(&root_cl, stage_journal.existing)?;
                discard_interrupted_stage(
                    &stage_root,
                    &stage_journal,
                    stage_keys.as_deref(),
                    expected_blobs,
                    || deadline.check(&stage_cancel),
                )?;
                stage_journal.phase = Phase::Build { directory: None };
                save_journal(&journal_path_cl, &stage_journal)?;
                deadline.check(&stage_cancel)?;
                private_dir(&stage_root)?;
                sync_dir(&stage_root)?;
                sync_dir(&parent_cl)?;
                let identity = directory_identity(&stage_root)?
                    .ok_or_else(|| invalid(ValidationReason::InvalidState))?;
                stage_journal.phase = Phase::Build {
                    directory: Some(identity),
                };
                save_journal(&journal_path_cl, &stage_journal)?;
                Ok((stage_journal, identity))
            })
            .await?
        };
        journal = prepared_journal;
        let work = stage.clone();
        let generation = journal.stage.clone();
        let keys = keyring.clone();
        let budget = ctx.budget.clone();
        run_locked_io(&lock, &ctx.budget.cancellation, move || {
            let materialized = materialize_local(&verified, &work, &generation, &keys, &budget);
            finish_range_read(verified.source(), &budget.cancellation, materialized)?;
            clear_operational_rows(&work, &verified.report.installation)
        })
        .await?;
        let mut rebind_ctx = ctx.clone();
        rebind_ctx.budget.remaining = deadline.remaining();
        rebind_local(&stage, &journal, &keyring, &rebind_ctx, &lock)
            .await
            .map_err(|err| {
                pre_publication_error(err, deadline, &ctx.budget.cancellation, "local_restore")
            })?;
        journal = {
            let stage_cl = stage.clone();
            let journal_path_cl = journal_path.clone();
            let mut stage_journal = journal;
            let epochs_cl = epochs.clone();
            let cancel = ctx.budget.cancellation.clone();
            run_locked_io(&lock, &ctx.budget.cancellation, move || {
                deadline.check(&cancel)?;
                write_new(
                    &stage_cl.manifest(),
                    &epoch_manifest(&stage_journal.installation)?,
                )?;
                if stage_journal.existing.is_some() {
                    write_new(
                        &stage_cl.restore_guard(),
                        stage_journal.digest.to_hex().as_bytes(),
                    )?;
                }
                sync_dir(stage_cl.root())?;
                if stage_journal.existing.is_some() {
                    verify_installed(&stage_cl, &stage_journal, &epochs_cl, true, || {
                        deadline.check(&cancel)
                    })?;
                }
                stage_journal.phase = Phase::Install {
                    directory: identity,
                    components: component_names(stage_journal.external_keyring)
                        .map(|name| {
                            let id = directory_identity(&stage_cl.root().join(name))?
                                .ok_or_else(|| invalid(ValidationReason::InvalidState))?;
                            Ok((name.to_owned(), id))
                        })
                        .collect::<Result<_, PortError>>()?,
                };
                save_journal(&journal_path_cl, &stage_journal)?;
                Ok(stage_journal)
            })
            .await?
        };
        None
    } else {
        Some(verified)
    };
    deadline.check(&ctx.budget.cancellation)?;
    let installed_keys = keyring.installed_path(&root);
    if journal.published_manifest.is_none() {
        let recheck = async |pending: DataRoot| {
            let budget = ctx.budget.clone();
            let histories = journal.histories.clone();
            run_locked_io(&lock, &ctx.budget.cancellation, move || {
                let (parent, name) = open_parent(pending.root())?;
                let dir = parent.open_dir_nofollow(name).map_err(io_error)?;
                let check_files =
                    || layout::check_files(&dir, provisioned_keys.as_deref(), &budget);
                check_files()?;
                let fresh = if let Some(archive) = recovery {
                    let keys = keyring.installed_path(&pending);
                    verify_pending(
                        &pending, &dir, &archive, &histories, &keys, &verifier, &budget,
                    )?;
                    None
                } else {
                    // Recovery checks receipts inside the isolated verifier.
                    // Check the fresh generation after rotation, before publication.
                    let read_flags =
                        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NOFOLLOW;
                    let control = Connection::open_with_flags(pending.control(), read_flags)
                        .map_err(sql_error)?;
                    let db = Connection::open_with_flags(pending.canonical(), read_flags)
                        .map_err(sql_error)?;
                    let mut identities = crate::db_integrity::SpaceIdentities::default();
                    let mut expected = histories.iter().enumerate();
                    verify_sqlite_spaces(&db, false, |cut, _, identity| {
                        let Some((index, cursor)) = expected.next() else {
                            return Err(invalid(ValidationReason::InvalidCutoff));
                        };
                        if cursor != &cut {
                            return Err(invalid(ValidationReason::InvalidCutoff));
                        }
                        identities.observe(index, identity)
                    })?;
                    if expected.next().is_some() {
                        return Err(invalid(ValidationReason::InvalidCutoff));
                    }
                    verify_sqlite_operations(
                        &control,
                        &histories,
                        &mut identities,
                        &budget.cancellation,
                    )?;
                    let count = db
                        .query_row("SELECT count(*) FROM revisions", [], |row| row.get(0))
                        .map_err(sql_error)?;
                    verify_revision_count(count, expected_revisions)?;
                    Some(db)
                };
                layout::check_blobs(&dir, expected_blobs, fresh.as_ref(), &budget)?;
                // Checking the CAS can take much longer than checking the fixed files.
                check_files()
            })
            .await
        };
        install_local(
            &root,
            &journal,
            &epochs,
            &lock,
            deadline,
            &ctx.budget.cancellation,
            recheck,
        )
        .await?;
    }
    // Keep the lock through file verification and journal cleanup, even if
    // cancellation leaves a worker finishing a read on its own.
    let budget = ctx.budget.clone();
    let (journal, manifest, lock) =
        crate::maintenance::read_source(&ctx.budget.cancellation, move || {
            let manifest = verify_published(&root, &journal, &epochs, &installed_keys, budget)?;
            Ok((journal, manifest, lock))
        })
        .await
        .map_err(after_local_publication)?;
    let journal = run_post_publication_io(&lock, move || {
        let mut journal = journal;
        if journal.existing.is_some() {
            if journal.published_manifest.is_none() {
                journal.published_manifest = Some(manifest);
                save_journal(&journal_path, &journal)?;
            }
            cleanup_local_stage(&parent, &journal)?;
        }
        fs::remove_file(&journal_path).map_err(io_error)?;
        // Publication and stage cleanup have already been fsynced. A crash may
        // resurrect this last journal entry, whose replay is read-only on the target.
        let _ = sync_dir(&parent);
        Ok(journal)
    })
    .await?;
    Ok(RestoreReport {
        installation: journal.installation,
        archive_digest: digest,
        histories: journal.histories,
    })
}

// A fresh restore checks the rotated database directly. Recovery already has
// the count from the full verification of the unpublished installation.
fn verify_revision_count(count: i64, expected: u64) -> Result<(), PortError> {
    if u64::try_from(count).ok() != Some(expected) {
        return Err(invalid(ValidationReason::InvalidDigest));
    }
    Ok(())
}

fn discard_interrupted_stage(
    path: &Path,
    journal: &Journal,
    provisioned_keys: Option<&[String]>,
    expected_blobs: u64,
    check: impl Fn() -> Result<(), PortError>,
) -> Result<(), PortError> {
    let Phase::Build { directory } = journal.phase else {
        return Err(invalid(ValidationReason::InvalidState));
    };
    let (parent, name) = open_parent(path)?;
    if let Some(dir) = open_optional_dir(&parent, name)? {
        if let Some(expected) = directory {
            let metadata = dir.dir_metadata().map_err(io_error)?;
            if (metadata.dev(), metadata.ino()) != (expected.device, expected.inode) {
                return Err(invalid(ValidationReason::InvalidState));
            }
            layout::clear_build(&dir, journal, provisioned_keys, expected_blobs, check)?;
        }
        // Before recording the directory, only an empty stage can be ours.
        dir.remove_open_dir().map_err(io_error)?;
    }
    sync_dir(path.parent().expect("private stage has a parent"))?;
    Ok(())
}

fn materialize_local(
    archive: &VerifiedArchive,
    root: &DataRoot,
    generation: &str,
    keyring: &RestoreKeyring,
    budget: &CallBudget,
) -> Result<(), PortError> {
    private_dir(&root.root().join("v1"))?;
    private_dir(&root.root().join("blobs"))?;
    for (path, expected, mut input) in [
        (
            root.control(),
            archive.manifest.control,
            Box::new(archive.control()?) as Box<dyn Read>,
        ),
        (
            root.canonical(),
            archive.manifest.canonical,
            Box::new(archive.canonical()?) as Box<dyn Read>,
        ),
    ] {
        let mut output = create_file(&path)?;
        if copy_hash(
            &mut input,
            &mut output,
            expected.bytes,
            &budget.cancellation,
        )? != expected
        {
            return Err(invalid(ValidationReason::InvalidDigest));
        }
        output.sync_all().map_err(io_error)?;
    }
    let mut canonical = Connection::open_with_flags(
        root.canonical(),
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )
    .map_err(sql_error)?;
    let tx = canonical.transaction().map_err(sql_error)?;
    // Physical parts belong to the source publication and may reference its
    // primary key. Local files are complete frames and need no part rows.
    tx.execute("DELETE FROM blob_parts", [])
        .map_err(sql_error)?;
    // `cas/index` is sorted by `(space_id, digest)`, so tracking created shard
    // directories per active Space stays O(1) (256 bools) regardless of how
    // many Spaces exist in the archive.
    let mut active_space: Option<(SpaceId, PathBuf, [bool; 256])> = None;
    let flush_space = |space: Option<(SpaceId, PathBuf, [bool; 256])>| -> Result<(), PortError> {
        let Some((_, space_dir, shards)) = space else {
            return Ok(());
        };
        for (byte, created) in shards.into_iter().enumerate() {
            if created {
                sync_dir(&space_dir.join(format!("{byte:02x}")))?;
            }
        }
        sync_dir(&space_dir)
    };
    let mut frame_buf = Vec::new();
    let mut zstd_dctx = zstd::stream::raw::Decoder::new().map_err(io_error)?;
    let mut zstd_out = vec![0_u8; 64 * 1024];
    let (records, mut index) = archive.restore_index()?;
    for ordinal in 0..records {
        check_cancelled(&budget.cancellation)?;
        let record = CasRecord::read(&mut index)?;
        check_cas_record_bounds(&record)?;
        if active_space
            .as_ref()
            .is_none_or(|(space, _, _)| space != &record.space)
        {
            flush_space(active_space.take())?;
            let space_dir = root.root().join("blobs").join(record.space.as_str());
            active_space = Some((record.space.clone(), space_dir, [false; 256]));
        }
        // Give the restored database its own local publication IDs even for identical content.
        let publication = layout::restored_publication(
            generation,
            record.space.as_str(),
            u32::try_from(ordinal).map_err(|_| invalid(ValidationReason::BudgetExceeded))?,
        );
        let blob = root.blob(&record.space, &publication);
        let parent = blob.parent().expect("generated CAS path has parent");
        let shard_byte = u8::from_str_radix(
            parent
                .file_name()
                .and_then(|name| name.to_str())
                .expect("two-hex shard dir"),
            16,
        )
        .expect("valid hex shard");
        let shards = &mut active_space.as_mut().expect("active space initialized").2;
        if !shards[usize::from(shard_byte)] {
            fs::create_dir_all(parent).map_err(io_error)?;
            shards[usize::from(shard_byte)] = true;
        }
        let mut file = create_file(&blob)?;
        let mut source = archive.blob(&record)?;
        if record.compressed <= IN_MEMORY_VERIFY_LIMIT {
            frame_buf.resize(record.compressed as usize, 0);
            source.read_exact(&mut frame_buf).map_err(io_error)?;
            // Verify the exact frame read from the source before writing it to disk.
            crate::fsck::verify_frame_slice(
                &mut zstd_dctx,
                &mut zstd_out,
                &frame_buf,
                &record,
                &budget.cancellation,
            )?;
            file.write_all(&frame_buf).map_err(io_error)?;
            file.sync_all().map_err(io_error)?;
        } else {
            let compressed = copy_hash(
                &mut source,
                &mut file,
                record.compressed,
                &budget.cancellation,
            )?;
            if compressed.bytes != record.compressed {
                return Err(invalid(ValidationReason::InvalidDigest));
            }
            file.sync_all().map_err(io_error)?;
            verify_local_blob(
                File::open(&blob).map_err(io_error)?,
                &record,
                ChatCheck::Skip,
                budget,
            )?;
        }
        rekey_publication(&tx, &record, &publication)?;
    }
    flush_space(active_space.take())?;
    tx.commit().map_err(sql_error)?;
    canonical.close().map_err(|(_, error)| sql_error(error))?;
    sync_dir(&root.root().join("v1"))?;
    sync_dir(&root.root().join("blobs"))?;
    if let RestoreKeyring::ProvisionDefault { separately_saved } = keyring {
        provision_keys(separately_saved, &root.keyring(), &archive.keys, budget)?;
    }
    sync_dir(root.root())
}

fn rekey_publication(
    db: &Connection,
    record: &CasRecord,
    publication: &str,
) -> Result<(), PortError> {
    let space = record.space.as_str();
    let digest = record.digest.as_bytes().as_slice();
    let compressed =
        i64::try_from(record.compressed).map_err(|_| invalid(ValidationReason::InvalidRange))?;
    let raw = i64::try_from(record.raw).map_err(|_| invalid(ValidationReason::InvalidRange))?;
    let owners: i64 = db
        .prepare_cached(
            "UPDATE blob_catalog SET current_publication_id=?3, compressed_size=?4
             WHERE space_id=?1 AND content_blake3=?2 AND current_publication_id<>?3
               AND ref_count>0 AND blob_state='active' AND raw_size=?5
             RETURNING ref_count",
        )
        .map_err(sql_error)?
        .query_row((space, digest, publication, compressed, raw), |row| {
            row.get(0)
        })
        .map_err(sql_error)?;
    let active = db
        .prepare_cached(
            "UPDATE blob_publications SET publication_id=?3, compressed_size=?4
             WHERE space_id=?1 AND content_blake3=?2 AND state='active' AND raw_size=?5",
        )
        .map_err(sql_error)?
        .execute((space, digest, publication, compressed, raw))
        .map_err(sql_error)?;
    let rebound = db
        .prepare_cached(
            "UPDATE blob_references SET publication_id=?3
             WHERE space_id=?1 AND content_blake3=?2",
        )
        .map_err(sql_error)?
        .execute((space, digest, publication))
        .map_err(sql_error)?;
    if active != 1 || usize::try_from(owners).ok() != Some(rebound) {
        return Err(invalid(ValidationReason::InvalidState));
    }
    Ok(())
}

// Packing can recompress the source. Only after rekeying must both SQL rows
// describe the exact frame copied from the archive into the local CAS.
const RESTORED_PUBLICATION: &str =
    "SELECT p.publication_id FROM blob_publications p JOIN blob_catalog c
       ON c.space_id=p.space_id AND c.content_blake3=p.content_blake3
      AND c.current_publication_id=p.publication_id
      AND c.raw_size=p.raw_size AND c.compressed_size=p.compressed_size
     WHERE p.space_id=?1 AND p.compressed_size=?2 AND p.state='active'
       AND c.ref_count>0 AND c.blob_state='active'";

fn publication_by_digest(db: &Connection) -> Result<rusqlite::Statement<'_>, PortError> {
    db.prepare(&format!(
        "{RESTORED_PUBLICATION} AND p.content_blake3=?3 AND p.raw_size=?4"
    ))
    .map_err(sql_error)
}

fn current_publication(
    query: &mut rusqlite::Statement<'_>,
    record: &CasRecord,
) -> Result<String, PortError> {
    let publication: String = query
        .query_row(
            rusqlite::params![
                record.space.as_str(),
                i64::try_from(record.compressed)
                    .map_err(|_| invalid(ValidationReason::InvalidRange))?,
                record.digest.as_bytes().as_slice(),
                i64::try_from(record.raw).map_err(|_| invalid(ValidationReason::InvalidRange))?
            ],
            |row| row.get(0),
        )
        .map_err(sql_error)?;
    crate::fsck::check_local_publication_id(&publication)?;
    Ok(publication)
}

fn verify_local_blob(
    file: File,
    record: &CasRecord,
    chat: ChatCheck,
    budget: &CallBudget,
) -> Result<(), PortError> {
    if file.metadata().map_err(io_error)?.len() != record.compressed {
        return Err(invalid(ValidationReason::InvalidDigest));
    }
    crate::fsck::verify_frame(file, record, chat, &budget.cancellation)
}

fn provision_keys(
    source: &Path,
    destination: &Path,
    keys: &[notarium_core::ports::KeyCanary],
    budget: &CallBudget,
) -> Result<(), PortError> {
    let source = cap_std::fs::Dir::open_ambient_dir(source, cap_std::ambient_authority())
        .map_err(io_error)?;
    private_dir(destination)?;
    private_dir(&destination.join("keys"))?;
    let mut files = vec!["active.json".to_owned()];
    files.extend(keys.iter().map(|key| format!("keys/{}.json", key.key)));
    let mut options = CapOpenOptions::new();
    options.read(true).nonblock(true);
    for name in files {
        let mut input = source.open_with(&name, &options).map_err(io_error)?;
        let meta = input.metadata().map_err(io_error)?;
        if !meta.is_file() {
            return Err(invalid(ValidationReason::InvalidPathComponent));
        }
        #[cfg(unix)]
        if cap_std::fs::PermissionsExt::mode(&meta.permissions()) & 0o002 != 0 {
            return Err(invalid(ValidationReason::InvalidAuthority));
        }
        let mut output = create_file(&destination.join(name))?;
        copy_hash(&mut input, &mut output, 16 * 1024, &budget.cancellation)?;
        output.sync_all().map_err(io_error)?;
    }
    sync_dir(&destination.join("keys"))?;
    sync_dir(destination)
}

async fn rebind_local(
    stage: &DataRoot,
    journal: &Journal,
    keyring: &RestoreKeyring,
    ctx: &MaintenanceContext,
    lock: &Arc<RestoreLock>,
) -> Result<(), PortError> {
    let config = CanonicalConfig::local_default(journal.installation.clone(), stage.clone());
    let (canonical, runtime) = CanonicalRuntime::open(config).await?;
    let control = match ControlStore::sqlite(stage).await {
        Ok(control) => control,
        Err(err) => {
            drop(canonical);
            let _ = runtime.shutdown().await;
            return Err(err);
        }
    };
    let keyring = match keyring {
        RestoreKeyring::External(path) => KeyringLocation::External(path.clone()),
        RestoreKeyring::ProvisionDefault { .. } => KeyringLocation::LocalDefault(stage.clone()),
    };
    let result = async {
        if control.installation().await?.as_ref() != Some(&journal.installation) {
            return Err(invalid(ValidationReason::InvalidAuthority));
        }
        let keys = Keyring::open(control.clone(), keyring, ctx.budget.clone()).await?;
        let backup = ControlBackup::new(
            control.clone(),
            keys,
            stage.clone(),
            BackupConfig::default(),
        )?;
        canonical
            .restore_cursors(ctx.clone(), journal.histories.clone())
            .await?;
        backup
            .restore_cursors(ctx.clone(), journal.histories.clone())
            .await?;
        Ok::<_, PortError>(())
    }
    .await;
    drop(canonical);
    let (_closed, canonical_shutdown) = tokio::join!(control.close(), runtime.shutdown());
    result?;
    canonical_shutdown?;
    let work_stage = stage.clone();
    let cancel = ctx.budget.cancellation.clone();
    run_locked_io(lock, &ctx.budget.cancellation, move || {
        sync_database_files(&work_stage, &cancel)
    })
    .await
}

pub(crate) const RESET_CONTENT_JOBS_SQL: &str =
    "UPDATE content_jobs SET lease_owner=NULL, lease_until_ms=NULL, claim_space_epoch=NULL,
         import_plan_digest=NULL, import_plan_msgpack=NULL, artifacts_json='[]',
         result_msgpack=NULL, state=CASE WHEN state IN ('queued','running') THEN 'failed' ELSE state END;";

// The verified catalog identifies the one publication shared by all live
// references. Probing those references would rescan every owner per old copy.
const PRUNE_PUBLICATIONS: &str = "DELETE FROM blob_publications AS p WHERE NOT EXISTS(
    SELECT 1 FROM blob_catalog c WHERE c.space_id=p.space_id
      AND c.content_blake3=p.content_blake3 AND c.current_publication_id=p.publication_id
      AND c.ref_count>0
)";

fn clear_operational_rows(
    stage: &DataRoot,
    installation: &InstallationId,
) -> Result<(), PortError> {
    let mut db = Connection::open_with_flags(
        stage.canonical(),
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )
    .map_err(sql_error)?;
    db.execute_batch("PRAGMA synchronous=FULL; PRAGMA foreign_keys=ON;")
        .map_err(sql_error)?;
    let tx = db.transaction().map_err(sql_error)?;
    // The local CAS pairing includes the SQLite initialization time. Even
    // on a coarse clock the restored database must get a distinct identity.
    let source = verify_sqlite_canonical_epoch(&tx, installation)?;
    let (mut sec, mut nsec) = codec::encode_timestamp_parts(codec::now_utc_timestamp()?);
    if source.initialized_at_sec == sec && source.initialized_at_nsec == i64::from(nsec) {
        nsec = (nsec + 1) % 1_000_000_000;
        sec += i64::from(nsec == 0);
    }
    tx.execute(
        "UPDATE schema_meta SET initialized_at_sec=?1,initialized_at_nsec=?2,
             updated_at_sec=?1,updated_at_nsec=?2
         WHERE singleton_id=1",
        (sec, nsec),
    )
    .map_err(sql_error)?;
    tx.execute_batch(
        "DELETE FROM archive_artifacts;
         DELETE FROM archive_uploads;
         DELETE FROM archive_import_sources;
         DELETE FROM account_catalog_receipts;
         DELETE FROM backup_holds;
         DELETE FROM blob_retirement_targets;
         DELETE FROM blob_retirements;
         DELETE FROM pending_purges;
         DELETE FROM blob_catalog WHERE ref_count=0;",
    )
    .map_err(sql_error)?;
    tx.execute_batch(RESET_CONTENT_JOBS_SQL)
        .map_err(sql_error)?;
    tx.execute(PRUNE_PUBLICATIONS, []).map_err(sql_error)?;
    tx.commit().map_err(sql_error)?;
    drop(db);
    let pairing = LocalCasPairingIdentity {
        version: 1,
        installation_id: installation.as_str().to_owned(),
        initialized_at_sec: sec,
        initialized_at_nsec: i64::from(nsec),
    };
    let pairing_bytes = serde_json::to_vec(&pairing)
        .map_err(|err| codec::internal_not_committed("local_restore_pairing", err.to_string()))?;
    write_new(&stage.root().join("blobs/.pairing.json"), &pairing_bytes)?;
    sync_dir(&stage.root().join("blobs"))
}

fn sync_database_files(
    stage: &DataRoot,
    cancellation: &notarium_core::ports::Cancellation,
) -> Result<(), PortError> {
    // Leave standalone images for the immutable verifier if installation
    // is interrupted. Both owners enable WAL on their next normal open.
    for path in [stage.canonical(), stage.control()] {
        check_cancelled(cancellation)?;
        let db = Connection::open_with_flags(
            &path,
            OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NOFOLLOW,
        )
        .map_err(sql_error)?;
        let mode: String = db
            .query_row("PRAGMA journal_mode=DELETE", [], |row| row.get(0))
            .map_err(sql_error)?;
        if !mode.eq_ignore_ascii_case("delete") {
            return Err(invalid(ValidationReason::InvalidState));
        }
        drop(db);
        check_cancelled(cancellation)?;
        crate::artifacts::sync_file_path(&path).map_err(io_error)?;
    }
    check_cancelled(cancellation)?;
    sync_dir(&stage.root().join("v1"))
}

fn require_empty_target(root: &DataRoot, expected: Option<Identity>) -> Result<(), PortError> {
    if directory_identity(root.root())? != expected
        || (expected.is_some()
            && fs::read_dir(root.root())
                .map_err(io_error)?
                .next()
                .is_some())
    {
        return Err(invalid(ValidationReason::InvalidState));
    }
    Ok(())
}

fn pending_file_len(dir: &Dir, name: &str) -> Result<u64, PortError> {
    let meta = dir.symlink_metadata(name).map_err(io_error)?;
    if !meta.is_file() || meta.nlink() != 1 {
        return Err(invalid(ValidationReason::InvalidPathComponent));
    }
    Ok(meta.len())
}

fn pending_file(dir: &Dir, name: &str) -> Result<File, PortError> {
    let mut options = CapOpenOptions::new();
    options.read(true).nonblock(true).follow(FollowSymlinks::No);
    let file = dir.open_with(name, &options).map_err(io_error)?;
    let meta = file.metadata().map_err(io_error)?;
    if !meta.is_file() || meta.nlink() != 1 {
        return Err(invalid(ValidationReason::InvalidPathComponent));
    }
    Ok(file.into_std())
}

fn verify_local_pairing(
    blobs: &Dir,
    canonical: &Connection,
    installation: &InstallationId,
) -> Result<(), PortError> {
    let expected = verify_sqlite_canonical_epoch(canonical, installation)?;
    let marker = pending_file(blobs, ".pairing.json")?;
    if marker.metadata().map_err(io_error)?.len() > 4096 {
        return Err(invalid(ValidationReason::InvalidState));
    }
    let pairing: LocalCasPairingIdentity = serde_json::from_reader(marker.take(4096))
        .map_err(|_| invalid(ValidationReason::InvalidState))?;
    if pairing != expected {
        return Err(invalid(ValidationReason::InvalidState));
    }
    Ok(())
}

// Only an interrupted, unpublished installation still has to match the
// archive's complete data set. A live target may already have advanced.
fn verify_pending(
    root: &DataRoot,
    dir: &Dir,
    archive: &VerifiedArchive,
    histories: &[ChangeCursor],
    keys: &Path,
    verifier: &SqliteVerifier,
    budget: &CallBudget,
) -> Result<(), PortError> {
    let db = dir.open_dir_nofollow("v1").map_err(io_error)?;
    let image = |name| -> Result<ArchiveRange, PortError> {
        let file = pending_file(&db, name)?;
        ArchiveRange::new(Box::new(file)).map_err(io_error)
    };
    let control = image("control.sqlite")?;
    let canonical = image("canonical.sqlite")?;
    let mut manifest = archive.manifest.clone();
    manifest.control.bytes = control.len();
    manifest.canonical.bytes = canonical.len();
    let (facts, _) = verify_sqlite(
        verifier,
        &manifest,
        control,
        canonical,
        None,
        &budget.cancellation,
    )?;
    if facts.revisions != archive.report.revisions {
        return Err(invalid(ValidationReason::InvalidDigest));
    }
    let actual = verify_backup_keys(keys, facts.keys, budget.clone())?;
    if !actual
        .iter()
        .map(canary_identity)
        .eq(archive.keys.iter().map(canary_identity))
        || facts.cuts.histories != histories
        || facts.cuts.epochs.len() != archive.cuts.epochs.len()
        || !archive
            .cuts
            .epochs
            .iter()
            .zip(&facts.cuts.epochs)
            .all(|(&source, &actual)| rotated_epoch(source, actual, true))
    {
        return Err(invalid(ValidationReason::InvalidState));
    }

    let blobs = dir.open_dir_nofollow("blobs").map_err(io_error)?;
    let db = Connection::open_with_flags(
        root.canonical(),
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )
    .map_err(sql_error)?;
    verify_local_pairing(&blobs, &db, &archive.report.installation)?;
    let verify_blobs = (|| -> Result<(), PortError> {
        let (records, mut index) = archive.restore_index()?;
        let count: i64 = db
            .query_row("SELECT count(*) FROM blob_catalog", [], |row| row.get(0))
            .map_err(sql_error)?;
        if u64::try_from(count).ok() != Some(records) {
            return Err(invalid(ValidationReason::InvalidState));
        }
        let mut publications = publication_by_digest(&db)?;
        let mut chats = SqliteChatChecks::new(&db)?;
        let mut frame_buf = Vec::new();
        let mut zstd_dctx = zstd::stream::raw::Decoder::new().map_err(io_error)?;
        let mut zstd_out = vec![0_u8; 64 * 1024];
        let mut active_space: Option<(SpaceId, Dir)> = None;
        for _ in 0..records {
            check_cancelled(&budget.cancellation)?;
            let record = CasRecord::read(&mut index)?;
            check_cas_record_bounds(&record)?;
            let publication = current_publication(&mut publications, &record)?;
            if active_space
                .as_ref()
                .is_none_or(|(space, _)| space != &record.space)
            {
                let dir = blobs
                    .open_dir_nofollow(record.space.as_str())
                    .map_err(io_error)?;
                active_space = Some((record.space.clone(), dir));
            }
            let space_dir = &active_space.as_ref().expect("active space opened").1;
            let shard = space_dir
                .open_dir_nofollow(local_blob_shard(&publication))
                .map_err(io_error)?;
            let mut file = pending_file(&shard, &format!("{publication}.zst"))?;
            let chat = chats.get(record.space.as_str(), record.digest.as_bytes())?;
            if chat == ChatCheck::Skip && record.compressed <= IN_MEMORY_VERIFY_LIMIT {
                if file.metadata().map_err(io_error)?.len() != record.compressed {
                    return Err(invalid(ValidationReason::InvalidDigest));
                }
                frame_buf.resize(record.compressed as usize, 0);
                file.read_exact(&mut frame_buf).map_err(io_error)?;
                if file.read(&mut [0]).map_err(io_error)? != 0 {
                    return Err(invalid(ValidationReason::InvalidDigest));
                }
                crate::fsck::verify_frame_slice(
                    &mut zstd_dctx,
                    &mut zstd_out,
                    &frame_buf,
                    &record,
                    &budget.cancellation,
                )?;
            } else {
                verify_local_blob(file, &record, chat, budget)?;
            }
        }
        Ok(())
    })();
    finish_range_read(archive.source(), &budget.cancellation, verify_blobs)
}

async fn install_local(
    root: &DataRoot,
    journal: &Journal,
    epochs: &[i64],
    lock: &Arc<RestoreLock>,
    deadline: MaintenanceDeadline,
    cancellation: &notarium_core::ports::Cancellation,
    recheck: impl AsyncFnOnce(DataRoot) -> Result<(), PortError>,
) -> Result<(), PortError> {
    let Phase::Install { directory, .. } = &journal.phase else {
        return Err(invalid(ValidationReason::InvalidState));
    };
    let directory = *directory;
    let parent = root
        .root()
        .parent()
        .ok_or_else(|| invalid(ValidationReason::InvalidPathComponent))?
        .to_path_buf();
    let stage = parent.join(&journal.stage);
    if let Some(initial) = journal.existing {
        let already_published = {
            let root_cl = root.clone();
            let stage_cl = stage.clone();
            let journal_cl = journal.clone();
            let cancel = cancellation.clone();
            run_locked_io(lock, cancellation, move || {
                deadline.check(&cancel)?;
                if directory_identity(root_cl.root())? != Some(initial)
                    || directory_identity(&stage_cl)? != Some(directory)
                {
                    return Err(invalid(ValidationReason::InvalidState));
                }
                if exists(&root_cl.manifest())? && !exists(&root_cl.restore_guard())? {
                    // Normal use may already have created staging or other root entries.
                    // Confirm the shared manifest inode before the common live checks.
                    let marker = regular_identity(&stage_cl.join(LOCAL_MANIFEST))?
                        .ok_or_else(|| invalid(ValidationReason::InvalidState))?;
                    if regular_identity(&root_cl.manifest())? != Some(marker) {
                        return Err(invalid(ValidationReason::InvalidState));
                    }
                    return Ok(true);
                }
                validate_components(&root_cl, &stage_cl, &journal_cl)?;
                if !exists(&root_cl.manifest())? {
                    if !exists(&root_cl.restore_guard())? {
                        deadline.check(&cancel)?;
                        fs::hard_link(
                            DataRoot::new(stage_cl.clone()).restore_guard(),
                            root_cl.restore_guard(),
                        )
                        .map_err(io_error)?;
                        sync_dir(root_cl.root())?;
                    }
                    verify_guard(&root_cl, journal_cl.digest)?;
                    let Phase::Install { components, .. } = &journal_cl.phase else {
                        return Err(invalid(ValidationReason::InvalidState));
                    };
                    for (name, id) in components {
                        deadline.check(&cancel)?;
                        let target = root_cl.root().join(name);
                        if directory_identity(&target)?.is_none() {
                            let source = stage_cl.join(name);
                            if directory_identity(&source)? != Some(*id) {
                                return Err(invalid(ValidationReason::InvalidState));
                            }
                            rename_noreplace(&source, &target)?;
                            sync_dir(root_cl.root())?;
                            sync_dir(&stage_cl)?;
                        }
                    }
                }
                require_installed_components(&root_cl, &journal_cl)?;
                Ok(false)
            })
            .await?
        };
        if already_published {
            let root_cl = root.clone();
            return run_post_publication_io(lock, move || {
                sync_dir(root_cl.root())?;
                sync_dir(&parent)
            })
            .await;
        }
        recheck(root.clone()).await?;
        {
            let root_cl = root.clone();
            let stage_cl = stage.clone();
            let journal_cl = journal.clone();
            let epochs_cl = epochs.to_vec();
            let cancel = cancellation.clone();
            run_locked_io(lock, cancellation, move || {
                require_installed_components(&root_cl, &journal_cl)?;
                validate_components(&root_cl, &stage_cl, &journal_cl)?;
                verify_guard(&root_cl, journal_cl.digest)?;
                if !exists(&root_cl.manifest())? {
                    deadline.check(&cancel)?;
                    fs::hard_link(stage_cl.join(LOCAL_MANIFEST), root_cl.manifest())
                        .map_err(io_error)?;
                    sync_dir(root_cl.root())?;
                }
                if regular_identity(&root_cl.manifest())?
                    != regular_identity(&stage_cl.join(LOCAL_MANIFEST))?
                {
                    return Err(invalid(ValidationReason::InvalidState));
                }
                verify_installed(&root_cl, &journal_cl, &epochs_cl, true, || {
                    deadline.check(&cancel)
                })?;
                verify_guard(&root_cl, journal_cl.digest)
            })
            .await?;
        }
        deadline.check(cancellation)?;
        let publish_root = root.clone();
        let sync_root = root.clone();
        run_publish_io(
            lock,
            deadline,
            cancellation,
            move || fs::remove_file(publish_root.restore_guard()).map_err(io_error),
            move || {
                sync_dir(sync_root.root())?;
                sync_dir(&parent)
            },
        )
        .await
    } else {
        let needs_install = {
            let root_cl = root.clone();
            let stage_cl = stage.clone();
            let journal_cl = journal.clone();
            let cancel = cancellation.clone();
            run_locked_io(lock, cancellation, move || {
                deadline.check(&cancel)?;
                if directory_identity(root_cl.root())? == Some(directory) {
                    return Ok(false);
                }
                require_empty_target(&root_cl, None)?;
                if directory_identity(&stage_cl)? != Some(directory) {
                    return Err(invalid(ValidationReason::InvalidState));
                }
                let pending = DataRoot::new(&stage_cl);
                require_installed_components(&pending, &journal_cl)?;
                Ok(true)
            })
            .await?
        };
        if needs_install {
            let pending = DataRoot::new(&stage);
            recheck(pending.clone()).await?;
            {
                let root_cl = root.clone();
                let stage_cl = stage.clone();
                let journal_cl = journal.clone();
                let epochs_cl = epochs.to_vec();
                let cancel = cancellation.clone();
                run_locked_io(lock, cancellation, move || {
                    validate_components(&root_cl, &stage_cl, &journal_cl)?;
                    verify_installed(&pending, &journal_cl, &epochs_cl, true, || {
                        deadline.check(&cancel)
                    })?;
                    Ok(())
                })
                .await?;
            }
            deadline.check(cancellation)?;
            let root_cl = root.clone();
            run_publish_io(
                lock,
                deadline,
                cancellation,
                move || rename_noreplace(&stage, root_cl.root()),
                move || sync_dir(&parent),
            )
            .await
        } else {
            run_post_publication_io(lock, move || sync_dir(&parent)).await
        }
    }
}

fn require_installed_components(root: &DataRoot, journal: &Journal) -> Result<(), PortError> {
    let Phase::Install {
        components,
        directory,
    } = &journal.phase
    else {
        return Err(invalid(ValidationReason::InvalidState));
    };
    if directory_identity(root.root())? != Some(journal.existing.unwrap_or(*directory)) {
        return Err(invalid(ValidationReason::InvalidState));
    }
    for (name, id) in components {
        if directory_identity(&root.root().join(name))? != Some(*id) {
            return Err(invalid(ValidationReason::InvalidState));
        }
    }
    Ok(())
}

// Both the whole-directory rename and removal of the guard can precede a crash.
// The live tree may have advanced, but its components must still belong to this
// installation before we discard the journal.
fn verify_published(
    root: &DataRoot,
    journal: &Journal,
    epochs: &[i64],
    keys: &Path,
    budget: CallBudget,
) -> Result<Identity, PortError> {
    require_installed_components(root, journal)?;
    let manifest = regular_identity(&root.manifest())?
        .ok_or_else(|| invalid(ValidationReason::InvalidState))?;
    if exists(&root.restore_guard())? || journal.published_manifest.is_some_and(|id| id != manifest)
    {
        return Err(invalid(ValidationReason::InvalidState));
    }
    let control = verify_installed(root, journal, epochs, false, || {
        check_cancelled(&budget.cancellation)
    })?;
    // The local keyring may have advanced since the archive was made.
    // As on normal open, recheck the SQL witnesses after filesystem I/O.
    let before = sqlite_backup_keys(&control)?;
    verify_backup_keys(keys, before.clone(), budget)?;
    if sqlite_backup_keys(&control)? != before {
        return Err(invalid(ValidationReason::InvalidState));
    }
    Ok(manifest)
}

fn cleanup_local_stage(parent: &Path, journal: &Journal) -> Result<(), PortError> {
    let Phase::Install { directory, .. } = &journal.phase else {
        return Err(invalid(ValidationReason::InvalidState));
    };
    let stage = DataRoot::new(parent.join(&journal.stage));
    let (parent_dir, name) = open_parent(stage.root())?;
    let Some(dir) = open_optional_dir(&parent_dir, name)? else {
        return sync_dir(parent);
    };
    let meta = dir.dir_metadata().map_err(io_error)?;
    if (meta.dev(), meta.ino()) != (directory.device, directory.inode) {
        return Err(invalid(ValidationReason::InvalidState));
    }
    // CanonicalRuntime creates this empty spool path on its first open.
    // Remove only its known, empty directories through pinned handles.
    if let Some(staging) = open_optional_dir(&dir, "staging")? {
        if let Some(artifacts) = open_optional_dir(&staging, "artifacts")? {
            if let Some(backups) = open_optional_dir(&artifacts, "backups")? {
                backups.remove_open_dir().map_err(io_error)?;
            }
            artifacts.remove_open_dir().map_err(io_error)?;
        }
        staging.remove_open_dir().map_err(io_error)?;
    }
    if let Some(marker) = regular_identity(&stage.manifest())? {
        if Some(marker) != journal.published_manifest {
            return Err(invalid(ValidationReason::InvalidState));
        }
        dir.remove_file(LOCAL_MANIFEST).map_err(io_error)?;
    }
    if regular_identity(&stage.restore_guard())?.is_some() {
        verify_guard(&stage, journal.digest)?;
        dir.remove_file("v1-restore-in-progress")
            .map_err(io_error)?;
    }
    dir.remove_open_dir().map_err(io_error)?;
    sync_dir(parent)
}

fn open_optional_dir(dir: &Dir, name: impl AsRef<Path>) -> Result<Option<Dir>, PortError> {
    match dir.open_dir_nofollow(name) {
        Ok(child) => Ok(Some(child)),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(io_error(err)),
    }
}

fn regular_identity(path: &Path) -> Result<Option<Identity>, PortError> {
    let (parent, name) = open_parent(path)?;
    match parent.symlink_metadata(name) {
        Ok(meta) if meta.is_file() => Ok(Some(Identity {
            device: meta.dev(),
            inode: meta.ino(),
        })),
        Ok(_) => Err(invalid(ValidationReason::InvalidPathComponent)),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(io_error(err)),
    }
}

fn after_local_publication(error: PortError) -> PortError {
    codec::unknown_commit_outcome("restore_local_publication", error.to_string())
}

fn validate_components(root: &DataRoot, stage: &Path, journal: &Journal) -> Result<(), PortError> {
    let Phase::Install {
        directory,
        components,
    } = &journal.phase
    else {
        return Err(invalid(ValidationReason::InvalidState));
    };
    if directory_identity(root.root())? != journal.existing
        || directory_identity(stage)? != Some(*directory)
    {
        return Err(invalid(ValidationReason::InvalidState));
    }
    let pending = DataRoot::new(stage);
    validate_entries(stage, components, true)?;
    if journal.existing.is_some() {
        validate_entries(root.root(), components, false)?;
        verify_guard(&pending, journal.digest)?;
        // Check the source of the manifest link before touching the target.
        verify_manifest(&pending, &journal.installation)?;
    } else if exists(&pending.restore_guard())? {
        return Err(invalid(ValidationReason::InvalidState));
    }
    for (name, id) in components {
        let installed = directory_identity(&root.root().join(name))?;
        let pending = directory_identity(&stage.join(name))?;
        if (installed, pending) != (Some(*id), None) && (installed, pending) != (None, Some(*id)) {
            return Err(invalid(ValidationReason::InvalidState));
        }
    }
    Ok(())
}

fn validate_entries(
    path: &Path,
    components: &[(String, Identity)],
    stage: bool,
) -> Result<(), PortError> {
    for entry in fs::read_dir(path).map_err(io_error)? {
        let entry = entry.map_err(io_error)?;
        let name = entry.file_name();
        if stage && name == "staging" {
            verify_empty_spool(path)?;
            continue;
        }
        if name == LOCAL_MANIFEST || name == "v1-restore-in-progress" {
            if !entry.file_type().map_err(io_error)?.is_file() {
                return Err(invalid(ValidationReason::InvalidState));
            }
            continue;
        }
        if !components
            .iter()
            .any(|(expected, _)| name == expected.as_str())
        {
            return Err(invalid(ValidationReason::InvalidState));
        }
    }
    Ok(())
}

// The runtime may have created an empty staging/artifacts/backups directory
// while rebinding the databases. No other spool belongs to this generation.
fn verify_empty_spool(stage: &Path) -> Result<(), PortError> {
    let root = Dir::open_ambient_dir(stage, ambient_authority()).map_err(io_error)?;
    let mut dir = root.open_dir_nofollow("staging").map_err(io_error)?;
    for name in ["artifacts", "backups"] {
        let mut entries = dir.entries().map_err(io_error)?;
        let Some(entry) = entries.next().transpose().map_err(io_error)? else {
            return Ok(());
        };
        if entry.file_name() != name || entries.next().is_some() {
            return Err(invalid(ValidationReason::InvalidState));
        }
        dir = dir.open_dir_nofollow(name).map_err(io_error)?;
    }
    if dir.entries().map_err(io_error)?.next().is_some() {
        return Err(invalid(ValidationReason::InvalidState));
    }
    Ok(())
}

fn open_regular_read(path: &Path, require_private: bool) -> Result<File, PortError> {
    #[cfg(not(unix))]
    let _ = require_private;
    let (parent, name) = open_parent(path)?;
    let mut options = CapOpenOptions::new();
    options.read(true).nonblock(true).follow(FollowSymlinks::No);
    let file = parent.open_with(name, &options).map_err(io_error)?;
    let meta = file.metadata().map_err(io_error)?;
    if !meta.is_file() {
        return Err(invalid(ValidationReason::InvalidPathComponent));
    }
    #[cfg(unix)]
    if require_private && cap_std::fs::PermissionsExt::mode(&meta.permissions()) & 0o077 != 0 {
        return Err(invalid(ValidationReason::InvalidAuthority));
    }
    Ok(file.into_std())
}

fn verify_manifest(root: &DataRoot, installation: &InstallationId) -> Result<(), PortError> {
    let expected = epoch_manifest(installation)?;
    let mut marker = Vec::new();
    open_regular_read(&root.manifest(), false)?
        .take(expected.len() as u64 + 1)
        .read_to_end(&mut marker)
        .map_err(io_error)?;
    if marker != expected {
        return Err(invalid(ValidationReason::InvalidState));
    }
    Ok(())
}

fn verify_installed(
    root: &DataRoot,
    journal: &Journal,
    epochs: &[i64],
    require_cut: bool,
    check: impl Fn() -> Result<(), PortError>,
) -> Result<Connection, PortError> {
    check()?;
    verify_manifest(root, &journal.installation)?;
    let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NOFOLLOW;
    let canonical = Connection::open_with_flags(root.canonical(), flags).map_err(sql_error)?;
    let control = Connection::open_with_flags(root.control(), flags).map_err(sql_error)?;
    let blobs = Dir::open_ambient_dir(root.root(), ambient_authority())
        .and_then(|dir| dir.open_dir_nofollow("blobs"))
        .map_err(io_error)?;
    verify_local_pairing(&blobs, &canonical, &journal.installation)?;
    verify_sqlite_control_epoch(&control, &journal.installation)?;
    check()?;
    crate::db_integrity::check_sqlite_canonical(&canonical)?;
    check()?;
    crate::db_integrity::check_sqlite_control(&control)?;
    if epochs.len() != journal.histories.len() {
        return Err(invalid(ValidationReason::InvalidState));
    }
    let mut read = canonical
        .prepare("SELECT history_incarnation,last_seq,active_epoch FROM spaces WHERE space_id=?1")
        .map_err(sql_error)?;
    for (cursor, &source) in journal.histories.iter().zip(epochs) {
        check()?;
        let (history, seq, epoch): (Vec<u8>, i64, i64) = read
            .query_row([cursor.scope.space_id.as_str()], |row| {
                Ok((row.get(0)?, row.get(1)?, row.get(2)?))
            })
            .map_err(sql_error)?;
        let cutoff = cursor.after.get() as i64;
        if history != cursor.scope.incarnation.as_bytes()
            || seq < cutoff
            || (require_cut && seq != cutoff)
            || !rotated_epoch(source, epoch, require_cut)
        {
            return Err(invalid(ValidationReason::HistoryIncarnationMismatch));
        }
    }
    Ok(control)
}

// Rotation advances every writer exactly once. After publication another
// legitimate owner may already have taken over with a higher epoch.
fn rotated_epoch(source: i64, actual: i64, require_cut: bool) -> bool {
    source
        .checked_add(1)
        .is_some_and(|next| actual == next || (!require_cut && actual > next))
}

fn same_cuts(proposed: &[ChangeCursor], source: &[ChangeCursor]) -> bool {
    proposed.len() == source.len()
        && proposed.iter().zip(source).all(|(next, original)| {
            next.scope.space_id == original.scope.space_id
                && next.after == original.after
                && next.scope.incarnation != original.scope.incarnation
        })
}

fn valid_stage(name: &str) -> bool {
    name.strip_prefix(".notarium-restore-generation-")
        .is_some_and(|suffix| {
            suffix.len() == 32 && suffix.bytes().all(|byte| byte.is_ascii_hexdigit())
        })
}

fn verify_guard(root: &DataRoot, digest: ContentDigest) -> Result<(), PortError> {
    let text = digest.to_hex();
    let path = root.restore_guard();
    let mut saved = String::new();
    open_regular_read(&path, false)?
        .take(GUARD_LENGTH as u64 + 1)
        .read_to_string(&mut saved)
        .map_err(io_error)?;
    if saved != text {
        return Err(invalid(ValidationReason::InvalidDigest));
    }
    Ok(())
}

fn directory_identity(path: &Path) -> Result<Option<Identity>, PortError> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.is_dir() => {
            let (parent, name) = open_parent(path)?;
            let directory = parent.open_dir_nofollow(name).map_err(io_error)?;
            let meta = directory.dir_metadata().map_err(io_error)?;
            Ok(Some(Identity {
                device: meta.dev(),
                inode: meta.ino(),
            }))
        }
        Ok(_) => Err(invalid(ValidationReason::InvalidPathComponent)),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(io_error(err)),
    }
}

fn exists(path: &Path) -> Result<bool, PortError> {
    match fs::symlink_metadata(path) {
        Ok(_) => Ok(true),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(err) => Err(io_error(err)),
    }
}

struct RestoreLock(File);

impl Drop for RestoreLock {
    fn drop(&mut self) {
        // Explicitly release the BSD flock before closing so a concurrent
        // fork/exec in another thread cannot pin the lock open until exec.
        let _ = self.0.unlock();
    }
}

fn acquire_lock(path: &Path) -> Result<Arc<RestoreLock>, PortError> {
    let (parent, name) = open_parent(path)?;
    let mut options = CapOpenOptions::new();
    options
        .read(true)
        .write(true)
        .create(true)
        .follow(FollowSymlinks::No);
    #[cfg(unix)]
    cap_std::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let file = parent
        .open_with(name, &options)
        .map_err(io_error)?
        .into_std();
    if !file.metadata().map_err(io_error)?.is_file() {
        return Err(invalid(ValidationReason::InvalidPathComponent));
    }
    file.try_lock()
        .map_err(|_| DomainError::MigrationInProgress)?;
    Ok(Arc::new(RestoreLock(file)))
}

fn open_parent(path: &Path) -> Result<(Dir, &std::ffi::OsStr), PortError> {
    let parent = path
        .parent()
        .ok_or_else(|| invalid(ValidationReason::InvalidPathComponent))?;
    let name = path
        .file_name()
        .ok_or_else(|| invalid(ValidationReason::InvalidPathComponent))?;
    Ok((
        Dir::open_ambient_dir(parent, ambient_authority()).map_err(io_error)?,
        name,
    ))
}

#[cfg(any(
    target_os = "linux",
    target_os = "android",
    target_vendor = "apple",
    target_os = "redox"
))]
fn rename_noreplace(source: &Path, target: &Path) -> Result<(), PortError> {
    rustix::fs::renameat_with(
        rustix::fs::CWD,
        source,
        rustix::fs::CWD,
        target,
        rustix::fs::RenameFlags::NOREPLACE,
    )
    .map_err(|err| io_error(err.into()))
}

#[cfg(not(any(
    target_os = "linux",
    target_os = "android",
    target_vendor = "apple",
    target_os = "redox"
)))]
fn rename_noreplace(_: &Path, _: &Path) -> Result<(), PortError> {
    Err(invalid(ValidationReason::UnsupportedContainer))
}

fn read_journal(path: &Path) -> Result<Journal, PortError> {
    let mut input = open_regular_read(path, true)?.take(MAX_BACKUP_METADATA_JSON_BYTES as u64 + 1);
    let mut bytes = Vec::new();
    input.read_to_end(&mut bytes).map_err(io_error)?;
    if bytes.len() > MAX_BACKUP_METADATA_JSON_BYTES {
        return Err(invalid(ValidationReason::BudgetExceeded));
    }
    let journal: Journal =
        serde_json::from_slice(&bytes).map_err(|_| invalid(ValidationReason::InvalidState))?;
    // Only a guarded installation journals the manifest before stage cleanup.
    if journal.published_manifest.is_some()
        && (journal.existing.is_none() || matches!(journal.phase, Phase::Build { .. }))
    {
        return Err(invalid(ValidationReason::InvalidState));
    }
    if let Phase::Install { components, .. } = &journal.phase
        && components
            .iter()
            .map(|(name, _)| name.as_str())
            .ne(component_names(journal.external_keyring))
    {
        return Err(invalid(ValidationReason::InvalidState));
    }
    Ok(journal)
}

fn encode_journal(value: &impl Serialize) -> Result<String, PortError> {
    let data = serde_json::to_string(value).map_err(|_| invalid(ValidationReason::InvalidState))?;
    if data.len() > MAX_BACKUP_METADATA_JSON_BYTES {
        return Err(invalid(ValidationReason::BudgetExceeded));
    }
    Ok(data)
}

fn save_journal(path: &Path, value: &Journal) -> Result<(), PortError> {
    let parent = path.parent().expect("journal path has parent");
    let tmp = parent.join(codec::new_prefixed_hex_id(".notarium-restore-journal-")?);
    let data = encode_journal(value)?;
    write_new(&tmp, data.as_bytes())?;
    fs::rename(&tmp, path).map_err(io_error)?;
    sync_dir(parent)
}

fn epoch_manifest(installation: &InstallationId) -> Result<Vec<u8>, PortError> {
    serde_json::to_vec(&EpochManifestV1 {
        epoch_version: SUPPORTED_V1_EPOCH,
        installation_id: installation.clone(),
        state: ReadyState::V1Ready,
        receipt_sha256: None,
    })
    .map_err(|_| invalid(ValidationReason::InvalidState))
}

fn create_file(path: &Path) -> Result<File, PortError> {
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    options.open(path).map_err(io_error)
}

fn write_new(path: &Path, data: &[u8]) -> Result<(), PortError> {
    let mut output = create_file(path)?;
    output
        .write_all(data)
        .and_then(|()| output.sync_all())
        .map_err(io_error)
}

fn private_dir(path: &Path) -> Result<(), PortError> {
    let builder = fs::DirBuilder::new();
    #[cfg(unix)]
    let builder = {
        let mut builder = builder;
        std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
        builder
    };
    builder.create(path).map_err(io_error)
}

fn pre_publication_error(
    err: PortError,
    deadline: MaintenanceDeadline,
    cancellation: &notarium_core::ports::Cancellation,
    op: &'static str,
) -> PortError {
    let not_committed = |failure: notarium_core::error::OperationalFailure| {
        if failure.effect() == notarium_core::error::CommitEffect::NotCommitted {
            return failure;
        }
        let retry = failure.retry();
        notarium_core::error::OperationalFailure::new(
            failure.diagnostic_ref(),
            notarium_core::error::CommitEffect::NotCommitted,
            retry,
            retry != notarium_core::error::RetryAdvice::Never,
        )
        .expect("not-committed operational failure preserves retry advice")
    };
    match err {
        PortError::Cancelled(_) | PortError::DeadlineExceeded(_) => {
            if cancellation.is_cancelled() {
                codec::cancelled_not_committed(op, "restore stopped before publication")
            } else {
                deadline.expired()
            }
        }
        PortError::Unavailable(failure) => PortError::Unavailable(not_committed(failure)),
        PortError::Internal(failure) => PortError::Internal(not_committed(failure)),
        other => other,
    }
}

fn sync_dir(path: &Path) -> Result<(), PortError> {
    crate::artifacts::sync_dir_path(path).map_err(io_error)
}

mod cloud;
mod layout;
pub use cloud::CloudRestoreTarget;

#[cfg(test)]
mod journal_tests {
    use super::*;
    use notarium_core::error::CommitEffect;

    #[tokio::test]
    async fn sync_failure_after_publication_is_classified_once() {
        use notarium_core::{ids::RequestId, ports::ServiceAuthority};

        let path = std::env::temp_dir().join(codec::new_prefixed_hex_id("restore-lock-").unwrap());
        let lock = acquire_lock(&path).unwrap();
        let ctx = MaintenanceContext {
            authority: ServiceAuthority::admit(ServicePurpose::Restore),
            budget: CallBudget {
                request: RequestId::from_bytes([1; 16]),
                cancellation: Default::default(),
                remaining: std::time::Duration::from_secs(30),
            },
        };
        let failure = io_error(std::io::ErrorKind::StorageFull.into());
        let expected = after_local_publication(failure.clone());
        let result = crate::maintenance::bounded(ctx, "restore", |ctx, deadline| async move {
            run_publish_io(
                &lock,
                deadline,
                &ctx.budget.cancellation,
                || Ok(()),
                move || Err(failure),
            )
            .await
        })
        .await;
        fs::remove_file(path).unwrap();
        assert_eq!(result, Err(expected));
    }

    #[tokio::test]
    async fn pre_publication_error_normalizes_unknown_operational_effects_to_not_committed() {
        use notarium_core::{
            error::{OperationalFailure, RetryAdvice},
            ids::RequestId,
            ports::ServiceAuthority,
        };

        let ctx = MaintenanceContext {
            authority: ServiceAuthority::admit(ServicePurpose::Restore),
            budget: CallBudget {
                request: RequestId::from_bytes([2; 16]),
                cancellation: Default::default(),
                remaining: std::time::Duration::from_secs(30),
            },
        };
        crate::maintenance::bounded(ctx, "restore", |ctx, deadline| async move {
            let diag = ContentDigest::from_bytes([7; 32]);
            let retry = RetryAdvice::After(std::time::Duration::from_millis(250));
            let unavailable = PortError::Unavailable(
                OperationalFailure::new(diag, CommitEffect::Unknown, retry, true).unwrap(),
            );
            let normalized = pre_publication_error(
                unavailable,
                deadline,
                &ctx.budget.cancellation,
                "cloud_restore",
            );
            assert!(matches!(
                normalized,
                PortError::Unavailable(failure)
                    if failure.diagnostic_ref() == diag
                        && failure.effect() == CommitEffect::NotCommitted
                        && failure.retry() == retry
            ));

            let internal = PortError::Internal(
                OperationalFailure::new(diag, CommitEffect::Unknown, RetryAdvice::Never, false)
                    .unwrap(),
            );
            let normalized = pre_publication_error(
                internal,
                deadline,
                &ctx.budget.cancellation,
                "cloud_restore",
            );
            assert!(matches!(
                normalized,
                PortError::Internal(failure)
                    if failure.diagnostic_ref() == diag
                        && failure.effect() == CommitEffect::NotCommitted
                        && failure.retry() == RetryAdvice::Never
            ));
            Ok::<(), PortError>(())
        })
        .await
        .unwrap();
    }

    #[test]
    fn build_journal_requires_explicit_identities_and_no_publication() {
        let path = std::env::temp_dir().join(codec::new_prefixed_hex_id("restore-json-").unwrap());
        let journal = Journal {
            version: 1,
            installation: InstallationId::from_bytes([1; 16]),
            digest: ContentDigest::from_bytes([2; 32]),
            existing: None,
            external_keyring: true,
            histories: Vec::new(),
            stage: codec::new_prefixed_hex_id(".notarium-restore-generation-").unwrap(),
            phase: Phase::Build { directory: None },
            published_manifest: None,
        };
        let mut data = serde_json::to_value(&journal).unwrap();
        let read = |value: &serde_json::Value| {
            write_new(&path, &serde_json::to_vec(value).unwrap()).unwrap();
            let result = read_journal(&path);
            fs::remove_file(&path).unwrap();
            result
        };
        read(&data).unwrap();
        for field in ["existing", "published_manifest", "directory"] {
            let mut partial = data.clone();
            let object = if field == "directory" {
                &mut partial["phase"]
            } else {
                &mut partial
            };
            assert_eq!(
                object.as_object_mut().unwrap().remove(field),
                Some(serde_json::Value::Null)
            );
            assert_eq!(
                read(&partial).unwrap_err(),
                invalid(ValidationReason::InvalidState)
            );
        }
        data["existing"] = serde_json::json!({"device": 1, "inode": 2});
        data["published_manifest"] = serde_json::json!({"device": 1, "inode": 3});
        assert_eq!(
            read(&data).unwrap_err(),
            invalid(ValidationReason::InvalidState)
        );
    }

    #[test]
    fn interrupted_build_preserves_unexpected_entries_before_retry() {
        use notarium_core::{
            ids::{SpaceId, SpaceSeq},
            model::HistoryScope,
        };

        let name = codec::new_prefixed_hex_id(".notarium-restore-generation-").unwrap();
        let stage = DataRoot::new(std::env::temp_dir().join(&name));
        private_dir(stage.root()).unwrap();
        let space = SpaceId::from_bytes([1; 16]);
        let journal = Journal {
            version: 1,
            installation: InstallationId::from_bytes([2; 16]),
            digest: ContentDigest::from_bytes([3; 32]),
            existing: None,
            external_keyring: false,
            histories: vec![ChangeCursor {
                scope: HistoryScope {
                    space_id: space.clone(),
                    incarnation: HistoryIncarnation::from_bytes([4; 16]),
                },
                after: SpaceSeq::new(1).unwrap(),
            }],
            stage: name,
            phase: Phase::Build {
                directory: directory_identity(stage.root()).unwrap(),
            },
            published_manifest: None,
        };
        let blob = stage.blob(
            &space,
            &layout::restored_publication(&journal.stage, space.as_str(), 0),
        );
        let shard = blob.parent().unwrap();
        let keys = ["first.json".to_owned(), "second.json".to_owned()];
        let files = stage.keyring().join("keys");
        let spool = stage.staging().join("backups");
        let temporary = stage.root().join("blobs/.staging");
        for dir in [shard, &files, &spool, &temporary] {
            fs::create_dir_all(dir).unwrap();
        }
        fs::create_dir(stage.root().join("v1")).unwrap();
        fs::write(stage.canonical(), b"partial").unwrap();
        fs::write(stage.root().join("v1/canonical.sqlite-journal"), b"").unwrap();
        fs::write(&blob, b"frame").unwrap();
        let nonce = codec::new_prefixed_hex_id("pairing_s_").unwrap();
        fs::write(temporary.join(format!("{nonce}_0.tmp")), b"partial").unwrap();
        fs::write(files.join(&keys[0]), b"partial").unwrap();
        let retry = || discard_interrupted_stage(stage.root(), &journal, Some(&keys), 1, || Ok(()));
        for path in [
            stage.root().join("operator.txt"),
            stage.root().join("v1/operator.txt"),
            stage.root().join("v1/control.sqlite.write.lock"),
            spool.join("operator.txt"),
            files.join("foreign.json"),
            temporary.join("foreign.tmp"),
            shard.join("foreign.zst"),
        ] {
            fs::write(&path, b"preserve").unwrap();
            assert_eq!(retry(), Err(invalid(ValidationReason::InvalidState)));
            assert_eq!(fs::read(&path).unwrap(), b"preserve");
            assert_eq!(fs::read(stage.canonical()).unwrap(), b"partial");
            assert_eq!(fs::read(&blob).unwrap(), b"frame");
            fs::remove_file(path).unwrap();
        }
        let foreign = stage
            .root()
            .join("blobs")
            .join(SpaceId::from_bytes([9; 16]).as_str());
        fs::create_dir(&foreign).unwrap();
        assert!(retry().is_err());
        fs::remove_dir(foreign).unwrap();
        // A syntactically valid publication belonging to a different
        // generation must survive even when the expected count matches.
        let other = stage.blob(
            &space,
            &layout::restored_publication("other", space.as_str(), 0),
        );
        fs::create_dir_all(other.parent().unwrap()).unwrap();
        fs::rename(&blob, &other).unwrap();
        assert!(retry().is_err());
        assert_eq!(fs::read(&other).unwrap(), b"frame");
        fs::rename(&other, &blob).unwrap();
        fs::hard_link(stage.canonical(), stage.control()).unwrap();
        assert!(retry().is_err());
        fs::remove_file(stage.control()).unwrap();
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink("canonical.sqlite", stage.control()).unwrap();
            assert!(retry().is_err());
            fs::remove_file(stage.control()).unwrap();
        }
        retry().unwrap();
        assert!(!stage.root().exists());
    }

    #[test]
    fn publication_rekey_reports_target_storage_failures() {
        let mut db = Connection::open_in_memory().unwrap();
        db.execute_batch(notarium_canonical::schema::SQLITE_BASELINE_DDL)
            .unwrap();
        let record = CasRecord {
            space: SpaceId::from_bytes([1; 16]),
            digest: ContentDigest::from_bytes([0; 32]),
            offset: 0,
            compressed: 2,
            raw: 1,
        };
        db.execute(
            "INSERT INTO blob_publications VALUES
             (?1,'p',zeroblob(32),1,'local_zstd_v1','active',1,1,1,2,0,0)",
            [record.space.as_str()],
        )
        .unwrap();
        // Expanding every reference to a full publication ID needs more pages.
        db.execute_batch(
            "INSERT INTO blob_catalog
             SELECT space_id,content_blake3,1,2,512,publication_id,'open','active',1,NULL
             FROM blob_publications;
             WITH RECURSIVE n(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM n WHERE i<512)
             INSERT INTO blob_references
             SELECT space_id,'note_revision',printf('note%d',i),'rev','body',
                    content_blake3,publication_id,1 FROM blob_publications CROSS JOIN n;",
        )
        .unwrap();
        let publication = codec::new_prefixed_hex_id("pub_").unwrap();
        let limit: i64 = db
            .pragma_update_and_check(None, "max_page_count", 1, |row| row.get(0))
            .unwrap();
        for read_only in [true, false] {
            db.pragma_update(None, "query_only", read_only).unwrap();
            let tx = db.transaction().unwrap();
            assert!(matches!(
                rekey_publication(&tx, &record, &publication),
                Err(PortError::Internal(failure)) if failure.effect() == CommitEffect::NotCommitted
            ));
        }
        let integrity: String = db
            .pragma_query_value(None, "integrity_check", |row| row.get(0))
            .unwrap();
        assert_eq!(integrity, "ok");
        db.pragma_update_and_check(None, "max_page_count", limit + 1024, |row| {
            row.get::<_, i64>(0)
        })
        .unwrap();
        rekey_publication(&db, &record, &publication).unwrap();
    }

    #[test]
    fn sqlite_storage_errors_are_distinct_from_invalid_images() {
        use rusqlite::ffi;
        let classify =
            |code| sql_error(rusqlite::Error::SqliteFailure(ffi::Error::new(code), None));
        for code in [
            ffi::SQLITE_LOCKED_SHAREDCACHE,
            ffi::SQLITE_BUSY,
            ffi::SQLITE_IOERR_WRITE,
            ffi::SQLITE_IOERR_READ,
        ] {
            assert!(matches!(
                classify(code),
                PortError::Internal(failure) if failure.effect() == CommitEffect::NotCommitted
            ));
        }
        for code in [ffi::SQLITE_CORRUPT, ffi::SQLITE_IOERR_SHORT_READ] {
            assert_eq!(classify(code), invalid(ValidationReason::InvalidArchive));
        }
    }

    #[test]
    fn publication_cleanup_probes_catalog_by_space_and_digest() {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch(notarium_canonical::schema::SQLITE_BASELINE_DDL)
            .unwrap();
        let record = CasRecord {
            space: notarium_core::ids::SpaceId::from_bytes([1; 16]),
            digest: ContentDigest::from_bytes([0; 32]),
            offset: 0,
            compressed: 2,
            raw: 1,
        };
        db.execute(
            "WITH RECURSIVE n(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM n WHERE i<4000)
             INSERT INTO blob_publications
             SELECT ?1,printf('p%d',i),CASE WHEN i=1 THEN zeroblob(32) ELSE randomblob(32) END,
                    1,'local_zstd_v1','active',1,1,1,1,0,0 FROM n",
            [record.space.as_str()],
        )
        .unwrap();
        db.execute_batch(
            "INSERT INTO blob_references
             SELECT space_id,'note_revision',publication_id,'rev','body',content_blake3,publication_id,1
             FROM blob_publications;
             INSERT INTO blob_catalog
             SELECT space_id,content_blake3,1,1,1,publication_id,'open','active',1,NULL
             FROM blob_publications;
             INSERT INTO blob_publications
             SELECT space_id,'retired',content_blake3,1,'local_zstd_v1','retired',1,1,1,1,0,0
             FROM blob_publications WHERE publication_id='p1';",
        )
        .unwrap();
        // A per-digest update must finish well before a scan of all 4,000 rows.
        let publication = codec::new_prefixed_hex_id("pub_").unwrap();
        db.progress_handler(2_000, Some(|| true)).unwrap();
        rekey_publication(&db, &record, &publication).unwrap();
        db.progress_handler(0, None::<fn() -> bool>).unwrap();
        let mut lookup = publication_by_digest(&db).unwrap();
        assert_eq!(
            current_publication(&mut lookup, &record).unwrap(),
            publication
        );
        assert!(lookup.get_status(rusqlite::StatementStatus::VmStep) < 2_000);
        let mut cleanup = db.prepare(PRUNE_PUBLICATIONS).unwrap();
        assert_eq!(cleanup.execute([]).unwrap(), 1);
        assert!(cleanup.get_status(rusqlite::StatementStatus::VmStep) < 200_000);

        // Repeated retirements and many owners of identical content must
        // not multiply one another's cost, even after planner statistics.
        db.execute_batch(
            "UPDATE blob_catalog SET ref_count=4000 WHERE content_blake3=zeroblob(32);
             WITH RECURSIVE n(i) AS (VALUES(2) UNION ALL SELECT i+1 FROM n WHERE i<4000)
             INSERT INTO blob_references
             SELECT space_id,'note_revision',printf('shared%d',i),'rev','body',
                    content_blake3,current_publication_id,1
             FROM blob_catalog CROSS JOIN n WHERE content_blake3=zeroblob(32);
             WITH RECURSIVE n(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM n WHERE i<4000)
             INSERT INTO blob_publications
             SELECT space_id,printf('old%d',i),content_blake3,1,'local_zstd_v1','retired',1,1,1,1,0,0
             FROM blob_catalog CROSS JOIN n WHERE content_blake3=zeroblob(32);",
        ).unwrap();
        for stats in ["", "ANALYZE"] {
            db.execute_batch(stats).unwrap();
            db.execute_batch("SAVEPOINT pruning").unwrap();
            let mut prune = db.prepare(PRUNE_PUBLICATIONS).unwrap();
            assert_eq!(prune.execute([]).unwrap(), 4000);
            assert!(prune.get_status(rusqlite::StatementStatus::VmStep) < 500_000);
            assert_eq!(
                current_publication(&mut lookup, &record).unwrap(),
                publication
            );
            db.execute_batch("ROLLBACK TO pruning; RELEASE pruning")
                .unwrap();
        }
    }

    #[test]
    fn full_history_local_and_cloud_journals_round_trip() {
        let directory =
            std::env::temp_dir().join(codec::new_prefixed_hex_id("restore-journal-").unwrap());
        fs::create_dir(&directory).unwrap();
        let path = directory.join("journal.json");
        let journal = Journal {
            version: 1,
            installation: InstallationId::from_bytes([255; 16]),
            digest: ContentDigest::from_bytes([255; 32]),
            existing: None,
            external_keyring: true,
            histories: crate::backup_format::full_history_fixture(),
            stage: ".notarium-restore-generation-ffffffffffffffffffffffffffffffff".into(),
            phase: Phase::Build {
                directory: Some(Identity {
                    device: u64::MAX,
                    inode: u64::MAX,
                }),
            },
            published_manifest: None,
        };
        save_journal(&path, &journal).unwrap();
        assert_eq!(read_journal(&path).unwrap().histories, journal.histories);
        let cloud = encode_journal(&journal.histories).unwrap();
        assert_eq!(
            serde_json::from_str::<Vec<ChangeCursor>>(&cloud).unwrap(),
            journal.histories
        );
        fs::remove_dir_all(directory).unwrap();
    }
}
