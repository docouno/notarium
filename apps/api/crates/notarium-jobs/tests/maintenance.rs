#![forbid(unsafe_code)]

use std::{
    collections::BTreeMap,
    fs::{self, File},
    io::{Cursor, Read, Write},
    path::{Path, PathBuf},
    time::Duration,
};

use notarium_canonical::{
    ArchiveJobClass, CanonicalConfig, CanonicalRuntime, CanonicalStore, CreateSpaceSpec, codec,
    peers::archive_export::ExportCut,
};
use notarium_control::{
    backup::{BackupConfig, ControlBackup},
    keyring::{FreshLocalInitializer, Keyring, KeyringLocation},
    store::{ControlStore, TargetRecord},
};
use notarium_core::{
    auth::{EngineAuthContext, SpaceGrant, SpaceKind, SpaceRole, VerifiedHuman},
    classes::DocClass,
    epoch::{DataRoot, EpochClassification, EpochReason, StorageEpochState},
    ids::*,
    model::HistoryScope,
    ports::*,
    receipt::{CausalBasis, ChangeCursor, CommandIdentity, ReceiptSet},
};
use notarium_jobs::{
    ArchiveInput, BackupArchive, BackupOptions, FsckInput, RestoreKeyring, RestoreTarget,
    run_backup, run_fsck, run_restore,
};

#[path = "maintenance/ability_history.rs"]
mod ability_history;
#[path = "maintenance/admission.rs"]
mod admission;
#[path = "maintenance/backup_rotation.rs"]
mod backup_rotation;
#[path = "maintenance/cloud_recovery.rs"]
mod cloud_recovery;
#[path = "maintenance/cloud_takeover.rs"]
mod cloud_takeover;
#[cfg(unix)]
#[path = "maintenance/local_recovery.rs"]
mod local_recovery;
#[path = "maintenance/paired_load.rs"]
mod paired_load;
#[path = "maintenance/projects.rs"]
mod projects;
#[path = "maintenance/rank_history.rs"]
mod rank_history;
#[path = "maintenance/revision_integrity.rs"]
mod revision_integrity;
#[path = "maintenance/source_isolation.rs"]
mod source_isolation;

const LOCAL_RESTORE_SUPPORTED: bool = cfg!(any(
    target_os = "linux",
    target_os = "android",
    target_vendor = "apple",
    target_os = "redox"
));

struct Scratch(PathBuf);

impl Scratch {
    fn new() -> Self {
        let parent = std::env::temp_dir();
        paired_load::check_rated_volume(&parent);
        let path = parent.join(codec::new_prefixed_hex_id("paired_archive_test_").unwrap());
        fs::create_dir(&path).unwrap();
        Self(path)
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn budget() -> CallBudget {
    CallBudget {
        request: RequestId::from_bytes(codec::ordered_id_16().unwrap()),
        cancellation: Cancellation::default(),
        remaining: Duration::from_secs(60),
    }
}

fn authority(purpose: ServicePurpose) -> MaintenanceContext {
    MaintenanceContext {
        authority: ServiceAuthority::admit(purpose),
        budget: budget(),
    }
}

fn auth(scope: &HistoryScope, owner: &PrincipalId) -> SpaceContext {
    human_context(scope, owner, false)
}

#[derive(Default)]
struct TestArchiveLease;

impl RevocationLease for TestArchiveLease {
    fn check(&self) -> Result<(), notarium_core::error::PortError> {
        Ok(())
    }
}

impl ArchiveRevocationLease for TestArchiveLease {
    fn revalidate_archive(&self) -> PortFuture<'_, ()> {
        Box::pin(async { Ok(()) })
    }
}

fn archive_auth(scope: &HistoryScope, owner: &PrincipalId) -> SpaceContext {
    let human = VerifiedHuman::attest(
        owner.clone(),
        GrantId::from_bytes([1; 16]),
        BTreeMap::from([(
            scope.space_id.clone(),
            SpaceGrant {
                role: SpaceRole::Owner,
                read_classes: DocClass::all(),
                write_classes: DocClass::all(),
                project_root: None,
            },
        )]),
        false,
    )
    .with_credential(notarium_core::auth::AuthenticatedCredential::Session(
        AuthSessionId::from_bytes([1; 16]),
    ));
    SpaceContext::new(EngineAuthContext::for_human(human), scope.clone(), budget()).unwrap()
}

fn human_context(
    scope: &HistoryScope,
    owner: &PrincipalId,
    manage_abilities: bool,
) -> SpaceContext {
    let human = VerifiedHuman::attest(
        owner.clone(),
        GrantId::from_bytes([1; 16]),
        BTreeMap::from([(
            scope.space_id.clone(),
            SpaceGrant {
                role: SpaceRole::Owner,
                read_classes: DocClass::all(),
                write_classes: DocClass::all(),
                project_root: None,
            },
        )]),
        manage_abilities,
    )
    .with_human_management(manage_abilities);
    SpaceContext::new(EngineAuthContext::for_human(human), scope.clone(), budget()).unwrap()
}

fn open(path: &Path) -> ArchiveInput {
    ArchiveInput::new(File::open(path).unwrap()).unwrap()
}

async fn backup_completes_with_caller_blocking_pool_occupied(
    canonical: &CanonicalStore,
    control: &ControlBackup,
    root: &DataRoot,
    scratch: &Path,
) {
    let spools = scratch.join("occupied-pool-spools");
    canonical.set_backup_spool_dir(spools.clone());
    canonical.set_backup_step_delay_for_test(Duration::from_millis(20));
    let destination = scratch.join("occupied-pool.zip");
    let ctx = authority(ServicePurpose::Backup);
    let cancellation = ctx.budget.cancellation.clone();
    let (occupy, begin_blocking) = tokio::sync::oneshot::channel();
    let (started, ready) = tokio::sync::oneshot::channel();
    let (unblock, blocked) = std::sync::mpsc::channel::<()>();
    let (done, mut result) = tokio::sync::oneshot::channel();
    let caller = std::thread::spawn({
        let canonical = canonical.clone();
        let control = control.clone();
        let destination = destination.clone();
        move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .max_blocking_threads(1)
                .build()
                .unwrap();
            drop(runtime.spawn(async move {
                if begin_blocking.await.is_ok() {
                    drop(tokio::task::spawn_blocking(move || {
                        let _ = started.send(());
                        let _ = blocked.recv();
                    }));
                }
            }));
            let outcome = runtime.block_on(run_backup(
                ctx,
                &canonical,
                &control,
                &destination,
                sqlite_backup_options(),
            ));
            let _ = done.send(outcome);
        }
    });
    let control_pending = root.staging().join("control");
    let prepared = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if paired_load::artifact_files(&control_pending)
                .iter()
                .any(|path| path.extension().is_some_and(|ext| ext == "pending"))
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    })
    .await;
    let _ = occupy.send(());
    let occupied = tokio::time::timeout(Duration::from_secs(3), ready).await;
    let occupied_before_copy = canonical.last_backup_memory_stats().is_none();
    let finished = tokio::time::timeout(Duration::from_secs(5), &mut result).await;
    if finished.is_err() {
        cancellation.cancel();
    }
    let remaining = canonical
        .execute_diagnostic_read_sql_for_test(None, "SELECT count(*) FROM backup_holds")
        .await;
    drop(unblock);
    tokio::task::spawn_blocking(move || caller.join().unwrap())
        .await
        .unwrap();

    canonical.set_backup_step_delay_for_test(Duration::ZERO);
    prepared.expect("Control finished key inspection before occupying the caller pool");
    occupied
        .expect("caller blocking pool became occupied")
        .unwrap();
    assert!(
        occupied_before_copy,
        "the caller pool must be occupied before spooling ends"
    );
    let archive = finished
        .expect("backup must finish while the caller pool is occupied")
        .unwrap()
        .unwrap();
    assert!(archive.bytes > 0);
    assert_eq!(remaining.unwrap(), 0);
    assert!(destination.is_file());
    assert!(paired_load::artifact_files(&spools).is_empty());
    assert!(paired_load::artifact_files(&root.staging().join("control")).is_empty());
    canonical.set_backup_spool_dir(root.staging().join("backups"));
}

struct CaptureWrite {
    note: NoteId,
    before: SpaceSeq,
    after: SpaceSeq,
}

impl CaptureWrite {
    async fn check_restored(
        &self,
        restored: &CanonicalStore,
        owner: &PrincipalId,
        cutoff: &ChangeCursor,
    ) {
        assert!(cutoff.after == self.before || cutoff.after == self.after);
        let result = restored
            .get_note(
                auth(&cutoff.scope, owner),
                GetNote {
                    note: self.note.clone(),
                    revision: None,
                    causal: CausalBasis::Exact(ReceiptSet::default()),
                },
            )
            .await;
        if cutoff.after == self.after {
            result.expect("the restored note must be visible at its committed cutoff");
        } else {
            assert!(matches!(
                result,
                Err(notarium_core::error::PortError::Domain(
                    notarium_core::DomainError::ResourceNotFound
                ))
            ));
        }
    }
}

async fn capture_with_a_live_write(
    canonical: &CanonicalStore,
    control: &ControlBackup,
    scope: &HistoryScope,
    owner: &PrincipalId,
    path: &Path,
    carrier: &str,
    options: BackupOptions,
) -> (BackupArchive, CaptureWrite) {
    let spools = path.with_extension("capture-spools");
    canonical.set_backup_spool_dir(spools.clone());
    canonical.set_backup_step_delay_for_test(Duration::from_millis(15));
    let before = canonical
        .read_space(&scope.space_id)
        .await
        .unwrap()
        .last_seq;
    let note = NoteId::from_bytes(codec::ordered_id_16().unwrap());
    let write = async {
        // A fresh pending marker proves that this backup has entered prepare.
        loop {
            if fs::read_dir(&spools).is_ok_and(|mut entries| {
                entries.any(|entry| {
                    entry
                        .unwrap()
                        .path()
                        .extension()
                        .is_some_and(|ext| ext == "pending")
                })
            }) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        canonical
            .create_note(
                auth(scope, owner),
                Mutation {
                    identity: CommandIdentity {
                        scope: scope.clone(),
                        actor: owner.clone(),
                        key: CommandKey::from_bytes(codec::ordered_id_16().unwrap()),
                        hash: ContentDigest::from_bytes([0; 32]),
                    },
                    preconditions: Preconditions::default(),
                    input: CreateNote {
                        folder_page: false,
                        note: note.clone(),
                        parent: None,
                        slug: "saved-during-backup".into(),
                        class: DocClass::UserDoc,
                        carrier: carrier.into(),
                    },
                },
            )
            .await
            .unwrap();
        canonical
            .read_space(&scope.space_id)
            .await
            .unwrap()
            .last_seq
    };
    let mut backup = Box::pin(run_backup(
        authority(ServicePurpose::Backup),
        canonical,
        control,
        path,
        options,
    ));
    let after = tokio::select! {
        biased;
        result = &mut backup => panic!("backup finished before the live write completed: {result:?}"),
        seq = tokio::time::timeout(Duration::from_secs(10), write) => seq.unwrap(),
    };
    assert!(after > before);
    let backup = backup.await.unwrap();
    canonical.set_backup_step_delay_for_test(Duration::ZERO);
    assert!(paired_load::artifact_files(&spools).is_empty());
    eprintln!("live write committed at {after:?} before paired backup completed");
    (
        backup,
        CaptureWrite {
            note,
            before,
            after,
        },
    )
}

fn sqlite_backup_options() -> BackupOptions {
    let mut options = BackupOptions::default();
    options.sqlite_verifier = options.sqlite_verifier.with_command(
        std::env::current_exe().unwrap(),
        ["--exact", "sqlite_verifier_protocol_child", "--nocapture"]
            .into_iter()
            .map(Into::into)
            .collect(),
    );
    options
}

#[test]
fn sqlite_verifier_protocol_child() {
    if std::env::var_os("NOTARIUM_SQLITE_VERIFIER_CHILD").is_some() {
        notarium_jobs::run_sqlite_verifier().unwrap();
    }
}

fn repackage_sqlite(
    path: &Path,
    scratch: &Path,
    database: &str,
    statement: &str,
) -> Cursor<Vec<u8>> {
    change_sqlite_archive(path, scratch, database, |db| {
        db.execute_batch(statement).unwrap()
    })
}

fn change_sqlite_archive(
    path: &Path,
    scratch: &Path,
    database: &str,
    change: impl FnOnce(&rusqlite::Connection),
) -> Cursor<Vec<u8>> {
    change_sqlite_archive_mode(path, scratch, database, false, change)
}

fn change_sqlite_archive_unchecked(
    path: &Path,
    scratch: &Path,
    database: &str,
    change: impl FnOnce(&rusqlite::Connection),
) -> Cursor<Vec<u8>> {
    change_sqlite_archive_mode(path, scratch, database, true, change)
}

fn change_sqlite_archive_mode(
    path: &Path,
    scratch: &Path,
    database: &str,
    ignore_checks: bool,
    change: impl FnOnce(&rusqlite::Connection),
) -> Cursor<Vec<u8>> {
    repackage_database(path, database, |payload| {
        let image = scratch.join(codec::new_prefixed_hex_id("forged_sqlite_").unwrap());
        fs::write(&image, &*payload).unwrap();
        let db = rusqlite::Connection::open(&image).unwrap();
        db.execute_batch("PRAGMA foreign_keys=OFF;").unwrap();
        if ignore_checks {
            db.execute_batch("PRAGMA ignore_check_constraints=ON;")
                .unwrap();
        }
        change(&db);
        if !ignore_checks {
            assert_eq!(
                db.query_row("PRAGMA integrity_check", [], |row| row.get::<_, String>(0))
                    .unwrap(),
                "ok"
            );
        }
        drop(db);
        *payload = fs::read(image).unwrap();
    })
}

fn repackage_database(
    path: &Path,
    database: &str,
    change: impl FnOnce(&mut Vec<u8>),
) -> Cursor<Vec<u8>> {
    let mut source = zip::ZipArchive::new(File::open(path).unwrap()).unwrap();
    let bytes = |source: &mut zip::ZipArchive<File>, name| {
        let mut bytes = Vec::new();
        source
            .by_name(name)
            .unwrap()
            .read_to_end(&mut bytes)
            .unwrap();
        bytes
    };
    let mut control = bytes(&mut source, "db/control");
    let mut canonical = bytes(&mut source, "db/canonical");
    let payload = match database {
        "control" => &mut control,
        "canonical" => &mut canonical,
        _ => panic!("unknown database"),
    };
    change(payload);
    let mut manifest: serde_json::Value =
        serde_json::from_slice(&bytes(&mut source, "manifest.json")).unwrap();
    manifest[database]["bytes"] = payload.len().into();
    manifest[database]["digest"] =
        serde_json::to_value(ContentDigest::from_bytes(*blake3::hash(payload).as_bytes())).unwrap();
    let opts = zip::write::SimpleFileOptions::default()
        .compression_method(zip::CompressionMethod::Stored)
        .large_file(true);
    let mut output = zip::ZipWriter::new(Cursor::new(Vec::new()));
    for (name, data) in [
        ("manifest.json", serde_json::to_vec(&manifest).unwrap()),
        ("db/control", control),
        ("db/canonical", canonical),
        ("cas/index", bytes(&mut source, "cas/index")),
        ("cas/data", bytes(&mut source, "cas/data")),
    ] {
        output.start_file(name, opts).unwrap();
        output.write_all(&data).unwrap();
    }
    output.finish().unwrap()
}

fn change_note_metadata(
    encoded: &[u8],
    change: impl FnOnce(&mut codec::NoteRevisionMetadata),
) -> Vec<u8> {
    let mut envelope = codec::RevisionMetadataEnvelope::decode(encoded).unwrap();
    let codec::RevisionMetadataPayload::Note(note) = &mut envelope.payload else {
        panic!("expected a note revision");
    };
    change(note);
    envelope.encode().unwrap()
}

fn stale_carrier(note: &mut codec::NoteRevisionMetadata) {
    let digest = note.content_digest.unwrap();
    let mut bytes = *digest.as_bytes();
    bytes.rotate_left(1);
    assert_ne!(bytes, *digest.as_bytes());
    note.content_digest = Some(ContentDigest::from_bytes(bytes));
}

async fn check_restored_note(
    store: &CanonicalStore,
    scope: &HistoryScope,
    owner: &PrincipalId,
    note: NoteId,
    expected: &str,
) {
    let ctx = auth(scope, owner);
    let snapshot = store
        .get_note(
            ctx.clone(),
            GetNote {
                note,
                revision: None,
                causal: CausalBasis::Exact(ReceiptSet::default()),
            },
        )
        .await
        .unwrap();
    assert_eq!(
        snapshot.document.explicit_read(ctx.auth()).unwrap(),
        expected
    );
    let ChangeReadResult::Seed(seed) = store
        .catch_up(
            authority(ServicePurpose::Projection),
            ChangeRead::Seed {
                scope: scope.clone(),
                cutoff: None,
                limit: PageLimit::new(10).unwrap(),
            },
        )
        .await
        .unwrap()
    else {
        panic!("expected a projection seed")
    };
    assert_eq!(&seed.cutoff.scope, scope);
    assert!(seed.next.is_none());
    assert!(seed.notes.iter().any(|item| {
        item.document.reference() == snapshot.document.reference()
            && item.document.revision() == snapshot.document.revision()
    }));
}

async fn held_export(
    store: &CanonicalStore,
    scope: &HistoryScope,
    owner: &PrincipalId,
) -> ExportCut {
    let ctx = archive_auth(scope, owner);
    store
        .create_archive_job(
            ctx.clone(),
            Mutation {
                identity: CommandIdentity {
                    scope: scope.clone(),
                    actor: owner.clone(),
                    key: CommandKey::from_bytes(codec::ordered_id_16().unwrap()),
                    hash: ContentDigest::from_bytes([0; 32]),
                },
                preconditions: Preconditions::default(),
                input: ContentJobKind::ExportSpace { encrypted: false },
            },
            Box::new(TestArchiveLease),
        )
        .await
        .unwrap();
    let claim = store
        .claim_next_archive_job(
            &budget(),
            scope,
            "backup-test-export",
            Duration::from_secs(60),
            ArchiveJobClass::Export,
        )
        .await
        .unwrap()
        .unwrap();
    store.capture_archive_export(&ctx, &claim).await.unwrap()
}

async fn bootstrap_spaces(
    canonical: &CanonicalStore,
    control: &ControlStore,
) -> (SpaceId, PrincipalId) {
    use notarium_control::{
        CancellationRegistry,
        service::{AuthenticationMode, ControlConfig, ControlService, SystemClock},
    };
    use notarium_core::receipt::AccountCommandIdentity;
    use std::sync::Arc;

    let service = ControlService::open(
        control.clone(),
        Arc::new(canonical.clone()),
        Arc::new(CancellationRegistry::new()),
        Arc::new(SystemClock),
        ControlConfig {
            authentication: AuthenticationMode::TrustedNone {
                owner: PrincipalId::from_bytes([93; 16]),
            },
            resource_uri: "https://notarium.example/".into(),
            max_auth_spaces: 10,
            schedule_limits: control::RunLimits::HARD_CEILING,
        },
        budget(),
    )
    .await
    .unwrap();
    let account = service
        .bootstrap(
            EmptyRootAuthorization::from_classification(
                canonical.installation_id().clone(),
                EpochClassification {
                    state: StorageEpochState::EmptyRoot,
                    reason: EpochReason::ConfirmedEmpty,
                },
            )
            .unwrap(),
            budget(),
            BootstrapAccount {
                username: "operator".into(),
                email: None,
                display_name: "Operator".into(),
                password: None,
            },
        )
        .await
        .unwrap()
        .account;
    let auth = service
        .trusted_none(
            PerimeterAttestation::attest_checked().with_human_management(),
            budget(),
        )
        .await
        .unwrap();
    service
        .create_space(
            AccountContext::new(auth, budget()),
            AccountMutation {
                identity: AccountCommandIdentity {
                    actor: account.id.clone(),
                    owner: account.id.clone(),
                    key: CommandKey::from_bytes(codec::ordered_id_16().unwrap()),
                    hash: ContentDigest::from_bytes([0; 32]),
                    expected: account.revision,
                },
                input: CreateSpace {
                    id: SpaceId::from_bytes(codec::ordered_id_16().unwrap()),
                    kind: SpaceKind::Shared,
                    name: "Shared".into(),
                },
            },
        )
        .await
        .unwrap();
    (account.personal_space.unwrap(), account.id)
}

// Both profiles use the same one-account fixture. Keep each fault independent
// and restore the exact live rows before testing the next relationship.
const SAVE_CREATION_ROWS: &str = "
    CREATE TEMP TABLE saved_owner AS SELECT personal_space_id FROM users;
    CREATE TEMP TABLE saved_member AS SELECT * FROM space_members
        WHERE space_id IN (SELECT personal_space_id FROM users);
    CREATE TEMP TABLE saved_command AS SELECT * FROM control_commands WHERE target='create-space';
    CREATE TEMP TABLE saved_operation AS SELECT * FROM control_operations
        WHERE operation_id IN (SELECT operation_id FROM saved_command)";
const CREATION_FAULTS: [(&str, &str); 4] = [
    (
        "DELETE FROM space_members WHERE space_id IN (SELECT personal_space_id FROM users)",
        "INSERT INTO space_members SELECT * FROM saved_member",
    ),
    (
        "UPDATE users SET personal_space_id=NULL WHERE personal_space_id IS NOT NULL",
        "UPDATE users SET personal_space_id=(SELECT personal_space_id FROM saved_owner)",
    ),
    (
        // The operation payload digest is valid but does not bind the command request.
        "UPDATE control_commands SET request_hash=(SELECT payload_hash FROM control_operations
             WHERE operation_id=control_commands.operation_id) WHERE target='create-space'",
        "UPDATE control_commands SET request_hash=(SELECT request_hash FROM saved_command)
             WHERE target='create-space'",
    ),
    (
        "DELETE FROM control_operations WHERE operation_id IN
             (SELECT operation_id FROM control_commands WHERE target='create-space')",
        "INSERT INTO control_operations SELECT * FROM saved_operation",
    ),
];
const EXPIRE_CREATION_COMMAND: &str = "DELETE FROM control_commands WHERE target='create-space'";

// Change only the personal Space provisioned by Control. The cloud fixture
// also contains a personal Space without a retained creation operation.
fn personal_space_faults(owner: &PrincipalId) -> [(&'static str, String, String); 2] {
    [
        (
            "UPDATE spaces SET space_kind=$1 WHERE space_id=$2 AND space_kind=$3",
            "personal".into(),
            "shared".into(),
        ),
        (
            "UPDATE spaces SET owner_id=$1 WHERE space_id=$2 AND owner_id=$3",
            owner.to_string(),
            PrincipalId::from_bytes([94; 16]).to_string(),
        ),
    ]
}

async fn reject_mismatched_space(
    canonical: &CanonicalStore,
    control: &ControlBackup,
    archive: &Path,
    keys: &Path,
    options: BackupOptions,
) {
    use notarium_core::{
        DomainError,
        error::{PortError, ValidationReason},
    };

    let checked = run_fsck(
        authority(ServicePurpose::Fsck),
        FsckInput::Live { canonical, control },
        keys,
        options.clone(),
    )
    .await
    .unwrap_err();
    let backup = run_backup(
        authority(ServicePurpose::Backup),
        canonical,
        control,
        archive,
        options,
    )
    .await
    .unwrap_err();
    for (operation, error) in [("live fsck", checked), ("backup", backup)] {
        assert!(
            matches!(&error, PortError::Domain(DomainError::ValidationFailed { diagnostic })
                if diagnostic.reason == ValidationReason::InvalidArchive),
            "{operation}: {error:?}"
        );
    }
    assert!(!archive.try_exists().unwrap());
}

fn invalid_receipts(original: &str) -> [(String, notarium_core::error::ValidationReason); 2] {
    use notarium_core::error::ValidationReason;

    let mut stale: serde_json::Value = serde_json::from_str(original).unwrap();
    let mut future = stale.clone();
    let byte = stale[1]["incarnation"][0].as_u64().unwrap();
    stale[1]["incarnation"][0] = (byte ^ 1).into();
    future[2] = i64::MAX.into();
    [
        (
            stale.to_string(),
            ValidationReason::HistoryIncarnationMismatch,
        ),
        (future.to_string(), ValidationReason::InvalidCutoff),
    ]
}

async fn local_control_fixture(
    root: &DataRoot,
    installation: &InstallationId,
    rows: &[TargetRecord],
) -> (ControlStore, ControlBackup) {
    fs::create_dir_all(root.root().join("v1")).unwrap();
    let control = ControlStore::sqlite(root).await.unwrap();
    let empty = EmptyRootAuthorization::from_classification(
        installation.clone(),
        EpochClassification {
            state: StorageEpochState::EmptyRoot,
            reason: EpochReason::ConfirmedEmpty,
        },
    )
    .unwrap();
    let keyring = FreshLocalInitializer::initialize(control.clone(), root.clone(), empty, budget())
        .await
        .unwrap();
    if !rows.is_empty() {
        control
            .import_target_batch(authority(ServicePurpose::Restore), rows)
            .await
            .unwrap();
    }
    rusqlite::Connection::open(root.control())
        .unwrap()
        .execute("UPDATE v1_storage_epoch SET state='ready'", [])
        .unwrap();
    let binding = ControlBackup::new(
        control.clone(),
        keyring,
        root.clone(),
        BackupConfig::default(),
    )
    .unwrap();
    (control, binding)
}

async fn local_backup_fixture(
    root: &DataRoot,
) -> (
    InstallationId,
    ControlStore,
    ControlBackup,
    CanonicalStore,
    CanonicalRuntime,
) {
    let installation = InstallationId::from_bytes([2; 16]);
    let (control, binding) = local_control_fixture(root, &installation, &[]).await;
    let (canonical, runtime) = CanonicalRuntime::open(CanonicalConfig::local_default(
        installation.clone(),
        root.clone(),
    ))
    .await
    .unwrap();
    (installation, control, binding, canonical, runtime)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn paired_archive_completes_with_a_single_caller_blocking_thread() {
    let scratch = Scratch::new();
    let root = DataRoot::new(scratch.0.join("source"));
    let (_, control, binding, canonical, runtime) = local_backup_fixture(&root).await;
    let owner = PrincipalId::from_bytes([0xf0; 16]);
    let scope = canonical
        .create_space(CreateSpaceSpec {
            space_id: SpaceId::from_bytes([0xf1; 16]),
            incarnation: HistoryIncarnation::from_bytes([0xf2; 16]),
            root_folder_id: FolderId::from_bytes([0xf3; 16]),
            slug: "single-blocking-thread".into(),
            kind: SpaceKind::Personal,
            owner: owner.clone(),
            active_epoch: LeaseEpoch::new(1).unwrap(),
            initial_last_seq: SpaceSeq::ZERO,
            created_at: None,
        })
        .await
        .unwrap()
        .scope;
    Box::pin(backup_rotation::check(&canonical, &binding, &root, None, 0)).await;
    for ordinal in 0..20 {
        let mut key = [0; 16];
        key[0] = 0xf4;
        key[15] = ordinal;
        canonical
            .create_note(
                auth(&scope, &owner),
                Mutation {
                    identity: CommandIdentity {
                        scope: scope.clone(),
                        actor: owner.clone(),
                        key: CommandKey::from_bytes(key),
                        hash: ContentDigest::from_bytes([0; 32]),
                    },
                    preconditions: Preconditions::default(),
                    input: CreateNote {
                        folder_page: false,
                        note: NoteId::from_bytes(key),
                        parent: None,
                        slug: format!("distinct-{ordinal}"),
                        class: DocClass::UserDoc,
                        carrier: format!("# Distinct body {ordinal}\n"),
                    },
                },
            )
            .await
            .unwrap();
    }
    Box::pin(backup_rotation::check(
        &canonical, &binding, &root, None, 20,
    ))
    .await;
    let archive = scratch.0.join("single-blocking-thread.zip");
    let caller = std::thread::spawn({
        let store = canonical.clone();
        let adapter = binding.clone();
        let keyring = root.keyring();
        let archive = archive.clone();
        move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .max_blocking_threads(1)
                .build()
                .unwrap();
            runtime.block_on(async {
                let mut backup = authority(ServicePurpose::Backup);
                backup.budget.remaining = Duration::from_secs(5);
                tokio::time::timeout(
                    Duration::from_secs(8),
                    run_backup(backup, &store, &adapter, &archive, sqlite_backup_options()),
                )
                .await
                .expect("CAS packing must finish with one caller blocking thread")
                .unwrap();
                let mut fsck = authority(ServicePurpose::Fsck);
                fsck.budget.remaining = Duration::from_secs(5);
                tokio::time::timeout(
                    Duration::from_secs(8),
                    run_fsck(
                        fsck,
                        FsckInput::Live {
                            canonical: &store,
                            control: &adapter,
                        },
                        &keyring,
                        sqlite_backup_options(),
                    ),
                )
                .await
                .expect("live verification must finish with one caller blocking thread")
                .unwrap()
            })
        }
    });
    let report = tokio::task::spawn_blocking(move || caller.join().unwrap())
        .await
        .unwrap();
    assert_eq!(report.blobs, 20);
    assert!(archive.is_file());
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            fs::metadata(&archive).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }
    let limited_path = scratch.0.join("one-record.zip");
    let limited = BackupOptions {
        max_index_records: 1,
        ..sqlite_backup_options()
    };
    assert!(matches!(
        run_backup(authority(ServicePurpose::Backup), &canonical, &binding, &limited_path, limited).await,
        Err(notarium_core::error::PortError::Domain(notarium_core::DomainError::ValidationFailed { diagnostic }))
            if diagnostic.reason == notarium_core::error::ValidationReason::BudgetExceeded
    ));
    assert!(!limited_path.exists());
    assert_eq!(
        canonical
            .execute_diagnostic_read_sql_for_test(None, "SELECT count(*) FROM backup_holds")
            .await
            .unwrap(),
        0
    );
    assert!(paired_load::artifact_files(&root.staging().join("backups")).is_empty());
    assert!(paired_load::artifact_files(&root.staging().join("control")).is_empty());
    drop(binding);
    control.close().await;
    runtime.shutdown().await.unwrap();
}

async fn reject_invalid_sqlite_snapshots(
    canonical: &CanonicalStore,
    control: &ControlBackup,
    root: &DataRoot,
    destination: &Path,
) {
    use notarium_core::{
        DomainError,
        error::{PortError, ValidationReason},
    };

    for (path, change, undo) in [
        (
            root.control(),
            "CREATE INDEX unexpected ON users(display_name)",
            "DROP INDEX unexpected",
        ),
        (
            root.canonical(),
            "CREATE INDEX unexpected ON spaces(last_seq)",
            "DROP INDEX unexpected",
        ),
        (
            root.control(),
            "INSERT INTO user_oidc_identities(issuer,subject,user_id,created_at)
             VALUES ('issuer','subject','missing',0)",
            "DELETE FROM user_oidc_identities WHERE user_id='missing'",
        ),
        (
            root.canonical(),
            "INSERT INTO blob_gc_retries(space_id,retirement_id,retry_at_ms)
             SELECT space_id,'missing',9223372036854775807 FROM spaces",
            "DELETE FROM blob_gc_retries WHERE retirement_id='missing'",
        ),
        (
            root.canonical(),
            "UPDATE schema_meta SET updated_at_nsec=updated_at_nsec+0.5",
            "UPDATE schema_meta SET updated_at_nsec=CAST(updated_at_nsec AS INTEGER)",
        ),
    ] {
        let db = rusqlite::Connection::open(path).unwrap();
        db.execute_batch("PRAGMA foreign_keys=OFF").unwrap();
        db.execute_batch(change).unwrap();
        assert_eq!(
            db.query_row("PRAGMA integrity_check(1)", [], |row| row
                .get::<_, String>(0))
                .unwrap(),
            "ok"
        );
        let error = run_backup(
            authority(ServicePurpose::Backup),
            canonical,
            control,
            destination,
            sqlite_backup_options(),
        )
        .await
        .unwrap_err();
        assert!(
            matches!(&error, PortError::Domain(DomainError::ValidationFailed { diagnostic })
                if diagnostic.reason == ValidationReason::InvalidArchive),
            "{change}: {error:?}"
        );
        assert!(!destination.exists());
        assert!(paired_load::artifact_files(&root.staging().join("control")).is_empty());
        assert!(paired_load::artifact_files(&root.staging().join("backups")).is_empty());
        assert_eq!(
            canonical
                .execute_diagnostic_read_sql_for_test(None, "SELECT count(*) FROM backup_holds")
                .await
                .unwrap(),
            0
        );
        db.execute_batch(undo).unwrap();
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn sqlite_archive_verification_restore_and_rejection() {
    let scratch = Scratch::new();
    let root = DataRoot::new(scratch.0.join("source"));
    let (installation, control, binding, canonical, runtime) = local_backup_fixture(&root).await;
    let owner = PrincipalId::from_bytes([3; 16]);
    let scope = canonical
        .create_space(CreateSpaceSpec {
            space_id: SpaceId::from_bytes([4; 16]),
            incarnation: HistoryIncarnation::from_bytes([5; 16]),
            root_folder_id: FolderId::from_bytes([6; 16]),
            slug: "archive-round-trip".into(),
            kind: SpaceKind::Personal,
            owner: owner.clone(),
            active_epoch: LeaseEpoch::new(1).unwrap(),
            initial_last_seq: SpaceSeq::ZERO,
            created_at: None,
        })
        .await
        .unwrap()
        .scope;
    let body = "# Restored\n\nA retained canonical carrier.\n";
    canonical
        .create_note(
            auth(&scope, &owner),
            Mutation {
                identity: CommandIdentity {
                    scope: scope.clone(),
                    actor: owner.clone(),
                    key: CommandKey::from_bytes([7; 16]),
                    hash: ContentDigest::from_bytes([8; 32]),
                },
                preconditions: Preconditions::default(),
                input: CreateNote {
                    folder_page: false,
                    note: NoteId::from_bytes([9; 16]),
                    parent: None,
                    slug: "restored".into(),
                    class: DocClass::UserDoc,
                    carrier: body.into(),
                },
            },
        )
        .await
        .unwrap();
    canonical
        .create_note(
            auth(&scope, &owner),
            Mutation {
                identity: CommandIdentity {
                    scope: scope.clone(),
                    actor: owner.clone(),
                    key: CommandKey::from_bytes([10; 16]),
                    hash: ContentDigest::from_bytes([11; 32]),
                },
                preconditions: Preconditions::default(),
                input: CreateNote {
                    folder_page: false,
                    note: NoteId::from_bytes([12; 16]),
                    parent: None,
                    slug: "shared-carrier".into(),
                    class: DocClass::UserDoc,
                    carrier: body.into(),
                },
            },
        )
        .await
        .unwrap();
    let chat = Box::pin(paired_load::sample_chat(
        &canonical,
        &scope,
        &owner,
        NoteId::from_bytes([9; 16]),
    ))
    .await;
    // Keep the forged archives small. The independent checkpoint round trip
    // exercises the exact same lineage with a snapshot above the row budget.
    Box::pin(open_checkpoint_with_update(
        &canonical,
        &scope,
        &owner,
        &NoteId::from_bytes([12; 16]),
        vec![0, 0],
    ))
    .await;
    backup_completes_with_caller_blocking_pool_occupied(&canonical, &binding, &root, &scratch.0)
        .await;
    // Retry at the same destination after repairing each source and verify the
    // resulting archive through both fsck and restore below.
    let destination = scratch.0.join("backup.zip");
    Box::pin(reject_invalid_sqlite_snapshots(
        &canonical,
        &binding,
        &root,
        &destination,
    ))
    .await;
    let export = held_export(&canonical, &scope, &owner).await;
    rusqlite::Connection::open(root.canonical())
        .unwrap()
        .execute(
            "INSERT INTO archive_export_cuts(backup_id,space_id,cutoff_seq) VALUES(?1,?2,?3)",
            rusqlite::params![
                export.hold_id.as_str(),
                scope.space_id.as_str(),
                export.seq.get() as i64
            ],
        )
        .unwrap();

    let live = run_fsck(
        authority(ServicePurpose::Fsck),
        FsckInput::Live {
            canonical: &canonical,
            control: &binding,
        },
        &root.keyring(),
        sqlite_backup_options(),
    )
    .await
    .unwrap();
    assert_eq!((live.spaces, live.blobs, live.readable_keys), (1, 1, 1));
    assert!(paired_load::artifact_files(&root.staging().join("control")).is_empty());
    assert!(paired_load::artifact_files(&root.staging().join("backups")).is_empty());
    let (backup, concurrent_write) = Box::pin(capture_with_a_live_write(
        &canonical,
        &binding,
        &scope,
        &owner,
        &destination,
        body,
        sqlite_backup_options(),
    ))
    .await;
    export.release().await.unwrap();
    assert!(paired_load::artifact_files(&root.staging().join("control")).is_empty());
    Box::pin(check_sqlite_archive(
        &scratch,
        &root,
        &destination,
        &backup,
        body,
    ))
    .await;
    Box::pin(revision_integrity::check_chats_and_rooms(
        &destination,
        &scratch.0,
        &RestoreTarget::Local {
            root: DataRoot::new(scratch.0.join("rejected-history")),
            keyring: RestoreKeyring::External(root.keyring()),
        },
        body.as_bytes(),
    ))
    .await;
    Box::pin(reject_corrupt_sqlite_archives(
        &scratch,
        &root,
        &destination,
    ))
    .await;
    let check_restore = async |target: &str, existing: bool| {
        let restored = DataRoot::new(scratch.0.join(target));
        if existing {
            fs::create_dir(restored.root()).unwrap();
        }
        #[cfg(unix)]
        let initial = if existing {
            use std::os::unix::fs::MetadataExt;
            Some(fs::metadata(restored.root()).unwrap().ino())
        } else {
            None
        };
        let keyring = if existing {
            RestoreKeyring::ProvisionDefault {
                separately_saved: root.keyring(),
            }
        } else {
            RestoreKeyring::External(root.keyring())
        };
        let archive = open(&destination);
        let result = run_restore(
            authority(ServicePurpose::Restore),
            archive,
            RestoreTarget::Local {
                root: restored.clone(),
                keyring,
            },
            sqlite_backup_options(),
        )
        .await;
        #[cfg(unix)]
        if let Some(initial) = initial {
            use std::os::unix::fs::MetadataExt;
            assert_eq!(fs::metadata(restored.root()).unwrap().ino(), initial);
        }
        if !LOCAL_RESTORE_SUPPORTED {
            assert_unsupported_local_restore(result, &restored, existing);
            return;
        }
        let result = result.unwrap();
        assert_ne!(result.histories[0].scope.incarnation, scope.incarnation);
        assert_eq!(result.histories[0].scope.space_id, scope.space_id);
        assert!(!restored.restore_guard().exists());
        assert!(!fs::read_dir(&scratch.0).unwrap().any(|entry| {
            entry
                .unwrap()
                .file_name()
                .to_string_lossy()
                .starts_with(".notarium-restore-generation-")
        }));
        // A ready restore must carry the SQLite/CAS pairing before the first
        // external open. The catalog determines each physical publication path.
        let db = rusqlite::Connection::open(restored.canonical()).unwrap();
        let pairing: serde_json::Value =
            serde_json::from_slice(&fs::read(restored.root().join("blobs/.pairing.json")).unwrap())
                .unwrap();
        let (initialized_sec, initialized_nsec): (i64, i64) = db
            .query_row(
                "SELECT initialized_at_sec, initialized_at_nsec FROM schema_meta",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(pairing["installation_id"], installation.as_str());
        assert_eq!(pairing["initialized_at_sec"], initialized_sec);
        assert_eq!(pairing["initialized_at_nsec"], initialized_nsec);
        let source_pairing: serde_json::Value =
            serde_json::from_slice(&fs::read(root.root().join("blobs/.pairing.json")).unwrap())
                .unwrap();
        assert_ne!(pairing, source_pairing);
        let publication: String = db
            .query_row(
                "SELECT current_publication_id FROM blob_catalog WHERE space_id=?1 AND ref_count>0",
                [scope.space_id.as_str()],
                |row| row.get(0),
            )
            .unwrap();
        let source_publication: String = rusqlite::Connection::open(root.canonical())
            .unwrap()
            .query_row(
                "SELECT current_publication_id FROM blob_catalog WHERE space_id=?1 AND ref_count>0",
                [scope.space_id.as_str()],
                |row| row.get(0),
            )
            .unwrap();
        assert_ne!(publication, source_publication);
        assert!(root.blob(&scope.space_id, &source_publication).is_file());
        assert!(!root.blob(&scope.space_id, &publication).exists());
        assert!(!restored.blob(&scope.space_id, &source_publication).exists());
        assert!(restored.blob(&scope.space_id, &publication).is_file());
        drop(db);
        #[cfg(unix)]
        Box::pin(local_recovery::interrupted_install(
            &restored,
            &root,
            &destination,
            &result,
            &publication,
            existing,
        ))
        .await;
        let (restored_canonical, restored_runtime) = CanonicalRuntime::open(
            CanonicalConfig::local_default(installation.clone(), restored.clone()),
        )
        .await
        .unwrap();
        let db = rusqlite::Connection::open(restored.canonical()).unwrap();
        let keys: String = db
            .query_row(
                "SELECT group_concat(name, ',' ORDER BY seqno) FROM pragma_index_info('idx_content_jobs_claim')",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(keys, "job_kind,space_id,created_seq,job_id");
        let clearing_triggers: i64 = db.query_row(
            "SELECT count(*) FROM sqlite_schema WHERE type='trigger' AND name GLOB 'archive_privacy_*'
             AND instr(sql, 'DELETE FROM archive_export_cuts WHERE space_id = NEW.space_id') > 0",
            [], |row| row.get(0),
        ).unwrap();
        assert_eq!(clearing_triggers, 5);
        drop(db);
        concurrent_write
            .check_restored(&restored_canonical, &owner, &result.histories[0])
            .await;
        paired_load::check_restored_chat(
            &restored_canonical,
            &result.histories[0].scope,
            &owner,
            &chat,
            NoteId::from_bytes([9; 16]),
        )
        .await;
        check_restored_note(
            &restored_canonical,
            &result.histories[0].scope,
            &owner,
            NoteId::from_bytes([9; 16]),
            body,
        )
        .await;
        let bytes = restored_canonical
            .read_verified_blob(
                &result.histories[0].scope,
                notarium_syntax::content_digest(body),
            )
            .await
            .unwrap();
        assert_eq!(bytes, body.as_bytes());
        let restored_control = ControlStore::sqlite(&restored).await.unwrap();
        #[cfg(unix)]
        if existing {
            replay_published_local(&restored, &root, &destination, &result).await;
        }
        let location = if existing {
            KeyringLocation::LocalDefault(restored.clone())
        } else {
            KeyringLocation::External(root.keyring())
        };
        let keys = Keyring::open(restored_control.clone(), location, budget())
            .await
            .unwrap();
        assert_eq!(keys.inspect(budget()).await.unwrap().len(), 1);
        if existing {
            let adapter = ControlBackup::new(
                restored_control.clone(),
                keys,
                restored.clone(),
                BackupConfig::default(),
            )
            .unwrap();
            Box::pin(ability_history::round_trip(
                &restored_canonical,
                &adapter,
                &result.histories[0].scope,
                &owner,
                &scratch.0,
                ability_history::ModelFixture::Sqlite(restored.canonical()),
                RestoreTarget::Local {
                    root: DataRoot::new(scratch.0.join("ability-target")),
                    keyring: RestoreKeyring::External(root.keyring()),
                },
            ))
            .await;
        }
        restored_control.close().await;
        restored_runtime.shutdown().await.unwrap();
    };
    for (target, existing) in [("absent", false), ("existing", true)] {
        Box::pin(check_restore(target, existing)).await;
    }
    Box::pin(large_checkpoint_round_trip(
        &canonical,
        &binding,
        &scope,
        &owner,
        NoteId::from_bytes([9; 16]),
        &scratch.0,
        RestoreTarget::Local {
            root: DataRoot::new(scratch.0.join("with-large-checkpoint")),
            keyring: RestoreKeyring::External(root.keyring()),
        },
    ))
    .await;
    let paired = DataRoot::new(scratch.0.join("paired"));
    let (paired_store, paired_backup) =
        local_control_fixture(&paired, &installation, &[paired_load::admin()]).await;
    Box::pin(paired_load::capture_under_load(
        CanonicalConfig::local_default(installation.clone(), paired.clone()),
        paired_store,
        paired_backup,
        &paired,
    ))
    .await;
    drop(binding);
    control.close().await;
    runtime.shutdown().await.unwrap();
    if !LOCAL_RESTORE_SUPPORTED {
        return;
    }
    let restored = DataRoot::new(scratch.0.join("absent"));
    for (database, cas) in [(&root, &restored), (&restored, &root)] {
        let marker = cas.root().join("blobs/.pairing.json");
        let original = fs::read(&marker).unwrap();
        for (marked, detail) in [
            (
                true,
                "local CAS pairing identity does not match canonical SQLite database",
            ),
            (
                false,
                "populated local CAS is missing its required .pairing.json identity",
            ),
        ] {
            if !marked {
                fs::remove_file(&marker).unwrap();
            }
            let mut config = CanonicalConfig::local_default(installation.clone(), database.clone());
            config.blobs = notarium_canonical::BlobBackendConfig::Local {
                data_root: cas.clone(),
            };
            let error = CanonicalRuntime::open(config)
                .await
                .expect_err("reject an unrelated CAS even for the same installation");
            assert_eq!(
                error,
                codec::internal_not_committed("local_cas_pairing_mismatch", detail)
            );
            assert_eq!(marker.exists(), marked);
        }

        // Clean-slate v1 fails closed even when the matching database opens a
        // populated CAS without `.pairing.json`; restoring the marker allows open.
        let missing_same_db = CanonicalRuntime::open(CanonicalConfig::local_default(
            installation.clone(),
            cas.clone(),
        ))
        .await
        .expect_err("populated local CAS without .pairing.json must fail closed");
        assert_eq!(
            missing_same_db,
            codec::internal_not_committed(
                "local_cas_pairing_mismatch",
                "populated local CAS is missing its required .pairing.json identity",
            )
        );
        fs::write(&marker, &original).unwrap();
        let (store, runtime) = CanonicalRuntime::open(CanonicalConfig::local_default(
            installation.clone(),
            cas.clone(),
        ))
        .await
        .unwrap();
        assert_eq!(fs::read(&marker).unwrap(), original);
        let history = store.read_space(&scope.space_id).await.unwrap().scope;
        let bytes = store
            .read_verified_blob(&history, notarium_syntax::content_digest(body))
            .await
            .unwrap();
        assert_eq!(bytes, body.as_bytes());
        drop(store);
        runtime.shutdown().await.unwrap();
    }
}

fn assert_unsupported_local_restore(
    result: Result<notarium_jobs::RestoreReport, notarium_core::error::PortError>,
    root: &DataRoot,
    existing: bool,
) {
    assert!(matches!(
        result,
        Err(notarium_core::error::PortError::Domain(notarium_core::DomainError::ValidationFailed { diagnostic }))
            if diagnostic.reason == notarium_core::error::ValidationReason::UnsupportedContainer
    ));
    if existing {
        assert_eq!(fs::read_dir(root.root()).unwrap().count(), 0);
    } else {
        assert!(!root.root().try_exists().unwrap());
    }
}

async fn check_sqlite_archive(
    scratch: &Scratch,
    root: &DataRoot,
    destination: &Path,
    backup: &BackupArchive,
    body: &str,
) {
    let report = run_fsck(
        authority(ServicePurpose::Fsck),
        FsckInput::Archive(open(destination)),
        &root.keyring(),
        sqlite_backup_options(),
    )
    .await
    .unwrap();
    assert_eq!(report.archive_digest, Some(backup.digest));
    assert_eq!(
        (report.spaces, report.blobs, report.readable_keys),
        (1, 1, 1)
    );
    assert_eq!(report.raw_blob_bytes, body.len() as u64);
    assert!(
        report
            .sqlite_native_peak_bytes
            .is_some_and(|peak| peak > 0 && peak < 80 * 1024 * 1024)
    );
    let mut constrained = sqlite_backup_options();
    constrained.sqlite_verifier.heap_bytes = 64 * 1024;
    assert!(matches!(
        run_fsck(authority(ServicePurpose::Fsck), FsckInput::Archive(open(destination)), &root.keyring(), constrained).await,
        Err(notarium_core::error::PortError::Domain(notarium_core::DomainError::ValidationFailed { diagnostic }))
            if diagnostic.reason == notarium_core::error::ValidationReason::BudgetExceeded
    ));
    if std::env::var_os("NOTARIUM_SQLITE_FSCK_LARGE").is_some() {
        for page_size in [512, 65_536] {
            let image = repackage_sqlite(
                destination,
                &scratch.0,
                "canonical",
                &format!(
                    "PRAGMA page_size={page_size}; VACUUM;
                     PRAGMA secure_delete=OFF;
                     CREATE TABLE verification_padding(data BLOB);
                     INSERT INTO verification_padding VALUES(zeroblob(167772160));
                     DROP TABLE verification_padding;"
                ),
            );
            let before = fs::read_dir(&scratch.0).unwrap().count();
            let result = run_fsck(
                authority(ServicePurpose::Fsck),
                FsckInput::Archive(ArchiveInput::new(image).unwrap()),
                &root.keyring(),
                sqlite_backup_options(),
            )
            .await
            .unwrap();
            assert_eq!(fs::read_dir(&scratch.0).unwrap().count(), before);
            let peak = result.sqlite_native_peak_bytes.unwrap();
            assert!(peak < 80 * 1024 * 1024);
            eprintln!(
                "SQLite archive page size {page_size}, image exceeds 160 MiB, native verifier peak {peak} B"
            );
        }
    }
}

async fn reject_corrupt_sqlite_archives(scratch: &Scratch, root: &DataRoot, destination: &Path) {
    let mut zip = zip::ZipArchive::new(File::open(destination).unwrap()).unwrap();
    assert_eq!(
        zip.file_names()
            .map(|name| name.unwrap().into_owned())
            .collect::<Vec<_>>(),
        [
            "manifest.json",
            "db/control",
            "db/canonical",
            "cas/index",
            "cas/data"
        ],
    );
    let cas_offset = zip.by_name("cas/data").unwrap().data_start().unwrap() as usize;
    drop(zip);
    let mut broken = fs::read(destination).unwrap();
    broken[cas_offset] ^= 0x10;
    assert!(
        run_fsck(
            authority(ServicePurpose::Fsck),
            FsckInput::Archive(ArchiveInput::new(Cursor::new(broken.clone())).unwrap()),
            &root.keyring(),
            sqlite_backup_options(),
        )
        .await
        .is_err()
    );
    let reject = DataRoot::new(scratch.0.join("reject"));
    let failed = run_restore(
        authority(ServicePurpose::Restore),
        ArchiveInput::new(std::io::Cursor::new(broken)).unwrap(),
        RestoreTarget::Local {
            root: reject.clone(),
            keyring: RestoreKeyring::External(root.keyring()),
        },
        sqlite_backup_options(),
    )
    .await;
    assert!(failed.is_err());
    assert!(!reject.root().exists());

    let reject_parent = scratch.0.join("reject-before-install");
    fs::create_dir(&reject_parent).unwrap();
    let note_id = NoteId::from_bytes([9; 16]);
    let source_db = rusqlite::Connection::open(root.canonical()).unwrap();
    let metadata: Vec<u8> = source_db.query_row(
        "SELECT metadata_msgpack FROM revisions WHERE entity_type='note' AND entity_key=?1 ORDER BY space_seq LIMIT 1",
        [note_id.as_str()], |row| row.get(0),
    ).unwrap();
    let replace_note = |metadata: Vec<u8>| {
        let literal: String = source_db
            .query_row("SELECT quote(?1)", [metadata], |row| row.get(0))
            .unwrap();
        format!(
            "UPDATE revisions SET metadata_msgpack={literal} WHERE entity_type='note' AND entity_key='{note_id}'"
        )
    };
    let stale_digest = replace_note(change_note_metadata(&metadata, stale_carrier));
    let stale_owner = replace_note(change_note_metadata(&metadata, |note| {
        note.note_id = NoteId::from_bytes([12; 16])
    }));
    let stale_size = replace_note(change_note_metadata(&metadata, |note| note.byte_size += 1));
    let (folder_metadata, root_seq): (Vec<u8>, i64) = source_db
        .query_row(
            "SELECT metadata_msgpack,space_seq FROM revisions WHERE entity_type='folder'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!(root_seq, 0);
    let wrong_owner: String = source_db
        .query_row(
            "SELECT quote(?1)",
            [revision_integrity::foreign_folder_owner(&folder_metadata)],
            |row| row.get(0),
        )
        .unwrap();
    let foreign_folder =
        format!("UPDATE revisions SET metadata_msgpack={wrong_owner} WHERE entity_type='folder'");
    let foreign_chat = format!(
        "UPDATE chat_threads SET owner_id='{}'",
        PrincipalId::from_bytes([93; 16]),
    );
    drop(source_db);
    let missing_owner = format!(
        "DELETE FROM blob_references WHERE owner_kind='note_revision' AND owner_id='{}';
         UPDATE blob_catalog SET ref_count=1 WHERE ref_count=2;",
        NoteId::from_bytes([9; 16])
    );
    for (database, corruption) in [
        ("canonical", "UPDATE schema_meta SET schema_version=2"),
        ("canonical", "UPDATE schema_meta SET manifest_checksum=zeroblob(32)"),
        // SQLite accepts these storage classes even with an intact schema.
        ("canonical", "UPDATE schema_meta SET initialized_at_nsec=1.5"),
        ("canonical", "UPDATE schema_meta SET initialized_at_sec=x'00'"),
        ("canonical", "UPDATE schema_meta SET updated_at_nsec=1.5"),
        ("canonical", "UPDATE schema_meta SET updated_at_sec=x'00'"),
        ("canonical", "DELETE FROM change_commands WHERE last_seq=(SELECT last_seq FROM spaces)"),
        ("canonical", "UPDATE change_commands SET history_incarnation=zeroblob(16)"),
        // A valid command still ends the cut. The extra command would collide
        // with it only when restore rotates every row for this Space.
        ("canonical", "INSERT INTO change_commands
                       SELECT space_id,zeroblob(16),command_id,first_seq,last_seq,command_kind,payload_id,committed_at_ms
                       FROM change_commands WHERE last_seq=(SELECT last_seq FROM spaces)"),
        ("canonical", "UPDATE change_commands SET last_seq=(SELECT last_seq+1 FROM spaces)
                       WHERE last_seq=(SELECT min(last_seq) FROM change_commands)"),
        ("canonical", "UPDATE change_log SET history_incarnation=zeroblob(16)"),
        ("canonical", "UPDATE chat_threads SET history_incarnation=zeroblob(16)"),
        ("canonical", "INSERT INTO space_schema_clears SELECT space_id,history_incarnation,last_seq FROM spaces;
                       INSERT INTO space_schema_clears SELECT space_id,zeroblob(16),last_seq FROM spaces"),
        ("canonical", "INSERT INTO space_schema_clears SELECT space_id,history_incarnation,last_seq+1 FROM spaces"),
        ("canonical", "UPDATE spaces SET owner_id='bad'"),
        ("canonical", "UPDATE spaces SET active_epoch=9223372036854775807"),
        ("canonical", "UPDATE spaces SET created_at_sec=9223372036854775807"),
        // SQLite's column affinity and CHECK constraints allow these storage classes.
        ("canonical", "UPDATE spaces SET active_epoch=1.5"),
        ("canonical", "UPDATE spaces SET slug=x'ff'"),
        ("canonical", "DROP TRIGGER archive_privacy_spaces"),
        ("canonical", "UPDATE note_heads SET doc_class='skill' WHERE doc_class='user-doc'"),
        ("canonical", "UPDATE note_heads SET slug='forged',slug_fold='forged' WHERE slug='restored'"),
        ("canonical", foreign_chat.as_str()),
        ("canonical", "UPDATE chat_threads SET head_leaf_seq=0"),
        ("canonical", "UPDATE collab_update_log SET lease_epoch=lease_epoch+1"),
        ("canonical", "UPDATE collab_checkpoints SET snapshot_lease_epoch=9223372036854775807"),
        ("canonical", "UPDATE collab_sessions SET updated_seq=(SELECT last_seq+1 FROM spaces)"),
        ("canonical", "UPDATE collab_sessions SET yrs_snapshot_blake3=zeroblob(32)"),
        ("canonical", "DELETE FROM chat_entry_note_refs"),
        ("canonical", "UPDATE chat_entry_note_refs SET created_space_seq=created_space_seq+1"),
        ("canonical", "UPDATE chat_entries SET referenced_notes_json='[]'"),
        // Preserve the internal joins. An otherwise consistent archive must
        // reject a publication identifier before it can become a local path.
        (
            "canonical",
            "UPDATE blob_catalog SET current_publication_id='../'||current_publication_id WHERE ref_count>0;
             UPDATE blob_references SET publication_id='../'||publication_id;
             UPDATE blob_parts SET publication_id='../'||publication_id;
             UPDATE blob_publications SET publication_id='../'||publication_id;",
        ),
        (
            "canonical",
            "DROP TRIGGER archive_privacy_spaces;
             CREATE TRIGGER archive_privacy_spaces AFTER UPDATE ON spaces BEGIN SELECT 1; END;",
        ),
        ("canonical", "DELETE FROM folder_heads WHERE is_root=1"),
        (
            "canonical",
            "DELETE FROM revisions WHERE entity_type='folder'",
        ),
        (
            "canonical",
            "UPDATE revisions SET metadata_msgpack=x'c1' WHERE entity_type='folder'",
        ),
        (
            "canonical",
            "UPDATE revisions SET visibility_seq=(SELECT last_seq+1 FROM spaces) WHERE entity_type='folder'",
        ),
        ("canonical", foreign_folder.as_str()),
        ("canonical", missing_owner.as_str()),
        ("canonical", stale_digest.as_str()),
        ("canonical", stale_owner.as_str()),
        ("canonical", stale_size.as_str()),
        (
            "canonical",
            "DROP INDEX uq_spaces_slug_fold; CREATE INDEX uq_spaces_slug_fold ON spaces(slug_fold)",
        ),
        (
            "canonical",
            "UPDATE blob_catalog SET blob_state='corrupt' WHERE ref_count>0",
        ),
        (
            "canonical",
            "UPDATE blob_catalog SET admission_state='retiring' WHERE ref_count>0",
        ),
        ("control", "DELETE FROM _sqlx_migrations WHERE version=1"),
        (
            "control",
            "UPDATE _sqlx_migrations SET checksum=zeroblob(48) WHERE version=1",
        ),
        (
            "control",
            "UPDATE _sqlx_migrations SET success=0 WHERE version=1",
        ),
    ] {
        let forged = repackage_sqlite(destination, &scratch.0, database, corruption);
        let checked = run_fsck(
            authority(ServicePurpose::Fsck),
            FsckInput::Archive(ArchiveInput::new(forged.clone()).unwrap()),
            &root.keyring(),
            sqlite_backup_options(),
        )
        .await;
        assert!(
            matches!(
                checked,
                Err(notarium_core::error::PortError::Domain(
                    notarium_core::DomainError::ValidationFailed { .. }
                ))
            ),
            "{corruption}: {checked:?}"
        );
        let rejected = run_restore(
            authority(ServicePurpose::Restore),
            ArchiveInput::new(forged).unwrap(),
            RestoreTarget::Local {
                root: DataRoot::new(reject_parent.join("target")),
                keyring: RestoreKeyring::External(root.keyring()),
            },
            sqlite_backup_options(),
        )
        .await;
        assert!(rejected.is_err(), "{corruption}");
        assert_eq!(
            fs::read_dir(&reject_parent).unwrap().count(),
            0,
            "{corruption}"
        );
    }
}

fn backup_parameters(target: &RestoreTarget) -> (BackupOptions, &Path) {
    match target {
        RestoreTarget::Local {
            keyring: RestoreKeyring::External(path),
            ..
        } => (sqlite_backup_options(), path),
        RestoreTarget::Cloud(cloud) => (BackupOptions::default(), &cloud.external_keyring),
        _ => unreachable!("this fixture supplies the separately saved keyring"),
    }
}

fn restored_config(installation: InstallationId, target: RestoreTarget) -> CanonicalConfig {
    match target {
        RestoreTarget::Local { root, .. } => CanonicalConfig::local_default(installation, root),
        RestoreTarget::Cloud(cloud) => {
            cloud_config(installation, cloud.database, cloud.object_store)
        }
    }
}

async fn capture_verified_archive(
    canonical: &CanonicalStore,
    control: &ControlBackup,
    archive: &Path,
    target: &RestoreTarget,
) -> notarium_jobs::FsckReport {
    let (options, keyring) = backup_parameters(target);
    let backup = run_backup(
        authority(ServicePurpose::Backup),
        canonical,
        control,
        archive,
        options.clone(),
    )
    .await
    .unwrap();
    let verified = run_fsck(
        authority(ServicePurpose::Fsck),
        FsckInput::Archive(open(archive)),
        keyring,
        options.clone(),
    )
    .await
    .unwrap();
    assert_eq!(verified.archive_digest, Some(backup.digest));
    verified
}

async fn check_restored_backup_pair(
    source_control: &ControlBackup,
    restored: &notarium_jobs::RestoreReport,
    target: RestoreTarget,
    scratch: &Path,
) {
    use notarium_control::store::PostgresConfig;
    use notarium_core::{
        DomainError,
        error::{PortError, ValidationReason},
    };

    let (options, keyring) = backup_parameters(&target);
    let (control, root) = match &target {
        RestoreTarget::Local { root, .. } => (ControlStore::sqlite(root).await.unwrap(), root),
        RestoreTarget::Cloud(cloud) => {
            let connection = notarium_canonical::build_pg_connect_options(&cloud.database);
            let control = ControlStore::postgres(PostgresConfig::from_connect_options(connection))
                .await
                .unwrap();
            (control, &cloud.scratch)
        }
    };
    let keys = Keyring::open(
        control.clone(),
        KeyringLocation::External(keyring.to_owned()),
        budget(),
    )
    .await
    .unwrap();
    let paired =
        ControlBackup::new(control.clone(), keys, root.clone(), BackupConfig::default()).unwrap();
    let config = restored_config(restored.installation.clone(), target.clone());
    let (canonical, runtime) = CanonicalRuntime::open(config).await.unwrap();

    // Both installations are healthy and share an ID. Only the restored
    // Control receipts refer to the current Canonical histories.
    let path = scratch.join("after-restore.zip");
    let error = run_backup(
        authority(ServicePurpose::Backup),
        &canonical,
        source_control,
        &path,
        options,
    )
    .await
    .unwrap_err();
    assert!(
        matches!(&error, PortError::Domain(DomainError::ValidationFailed { diagnostic })
            if diagnostic.reason == ValidationReason::HistoryIncarnationMismatch),
        "unexpected mixed backup error {error:?}"
    );
    assert!(!path.exists());
    let verified = Box::pin(capture_verified_archive(
        &canonical, &paired, &path, &target,
    ))
    .await;
    assert_eq!(verified.installation, restored.installation);
    assert_eq!(verified.spaces, restored.histories.len());
    drop(paired);
    control.close().await;
    runtime.shutdown().await.unwrap();
}

async fn open_checkpoint_with_update(
    canonical: &CanonicalStore,
    scope: &HistoryScope,
    owner: &PrincipalId,
    note: &NoteId,
    snapshot: Vec<u8>,
) -> ContentDigest {
    let digest = ContentDigest::from_bytes(*blake3::hash(&snapshot).as_bytes());
    let current = canonical
        .get_note(
            auth(scope, owner),
            GetNote {
                note: note.clone(),
                revision: None,
                causal: CausalBasis::Exact(ReceiptSet::default()),
            },
        )
        .await
        .unwrap();
    let room = canonical
        .open_collab_session(
            &budget(),
            notarium_canonical::OpenCollabSession {
                scope: scope.clone(),
                note: note.clone(),
                owner_id: "checkpoint-owner".into(),
                expected_carrier_rev: current.document.revision().clone(),
                expected_lease: None,
                expected_lineage: None,
                initial_yrs_snapshot: Some(snapshot),
                allow_fenced_recovery: false,
            },
        )
        .await
        .unwrap();
    canonical
        .append_collab_update(
            &budget(),
            notarium_canonical::AppendCollabUpdate {
                scope: scope.clone(),
                note: note.clone(),
                owner_id: "checkpoint-owner".into(),
                expected_lease: room.lease_epoch,
                expected_lineage: room.lineage_epoch,
                update_seq: 1,
                update_bytes: vec![1, 2, 3],
            },
        )
        .await
        .unwrap();
    digest
}

async fn large_checkpoint_round_trip(
    canonical: &CanonicalStore,
    control: &ControlBackup,
    scope: &HistoryScope,
    owner: &PrincipalId,
    note: NoteId,
    scratch: &Path,
    target: RestoreTarget,
) {
    // Cross the ordinary PostgreSQL row budget and end in a partial slice.
    let mut snapshot = vec![0; 33 * 1024 * 1024 + 17];
    assert!(snapshot.len() as u64 > BackupOptions::default().max_pg_row_bytes);
    for (index, slice) in snapshot.chunks_mut(64 * 1024).enumerate() {
        slice[..8].copy_from_slice(&(index as u64).to_le_bytes());
    }
    let digest = open_checkpoint_with_update(canonical, scope, owner, &note, snapshot).await;
    let archive = scratch.join("large-checkpoint.zip");
    let verified = Box::pin(capture_verified_archive(
        canonical, control, &archive, &target,
    ))
    .await;
    let (options, _) = backup_parameters(&target);
    if matches!(target, RestoreTarget::Local { .. }) {
        assert!(verified.sqlite_native_peak_bytes.unwrap() < 80 * 1024 * 1024);
    }
    let restored = run_restore(
        authority(ServicePurpose::Restore),
        open(&archive),
        target.clone(),
        options,
    )
    .await;
    if let RestoreTarget::Local { root, .. } = &target
        && !LOCAL_RESTORE_SUPPORTED
    {
        assert_unsupported_local_restore(restored, root, false);
        return;
    }
    let restored = restored.unwrap();
    let config = restored_config(restored.installation, target);
    let (cold, runtime) = CanonicalRuntime::open(config).await.unwrap();
    let history = restored
        .histories
        .iter()
        .find(|history| history.scope.space_id == scope.space_id)
        .expect("restored history for the checkpoint's Space");
    let observed = cold
        .read_collab_session(Some(&budget()), &history.scope, &note)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        observed.session.room_state,
        notarium_canonical::CollabRoomState::Fenced
    );
    assert!(observed.session.carrier_dirty);
    assert!(observed.session.owner_id.is_none());
    assert_eq!(observed.session.yrs_snapshot_digest, Some(digest));
    let bytes = observed.session.yrs_snapshot_blob.unwrap();
    assert_eq!(bytes.len(), 33 * 1024 * 1024 + 17);
    assert_eq!(blake3::hash(&bytes).as_bytes(), digest.as_bytes());
    assert_eq!(observed.updates.len(), 1);
    assert_eq!(observed.updates[0].update_seq, 1);
    assert_eq!(observed.updates[0].update_bytes, [1, 2, 3]);
    runtime.shutdown().await.unwrap();
}

#[cfg(unix)]
async fn replay_published_local(
    restored: &DataRoot,
    saved_keys: &DataRoot,
    archive: &Path,
    report: &notarium_jobs::RestoreReport,
) {
    let parent = restored.root().parent().unwrap();
    let name = codec::new_prefixed_hex_id(".notarium-restore-generation-").unwrap();
    let stage = DataRoot::new(parent.join(&name));
    let backups = stage.staging().join("backups");
    fs::create_dir_all(&backups).unwrap();
    fs::hard_link(restored.manifest(), stage.manifest()).unwrap();
    fs::write(stage.restore_guard(), report.archive_digest.to_hex()).unwrap();
    let pending = local_recovery::write_install_journal(restored, &stage, report, true);
    assert!(restored.staging().join("backups").is_dir());
    let live_file = restored.root().join("operator.txt");
    fs::write(&live_file, b"keep").unwrap();
    let foreign = backups.join("operator.txt");
    fs::write(&foreign, b"keep too").unwrap();
    let target = RestoreTarget::Local {
        root: restored.clone(),
        keyring: RestoreKeyring::ProvisionDefault {
            separately_saved: saved_keys.keyring(),
        },
    };
    let retry = || {
        run_restore(
            authority(ServicePurpose::Restore),
            open(archive),
            target.clone(),
            sqlite_backup_options(),
        )
    };
    assert!(retry().await.is_err());
    assert_eq!(fs::read(&foreign).unwrap(), b"keep too");
    assert!(pending.exists());
    fs::remove_file(foreign).unwrap();
    // The catalog on this target is independent of the separately saved one.
    // Even after the manifest identity is journaled, require a consistent
    // pointer and Control witness while allowing both to advance together.
    let published = fs::read(&pending).unwrap();
    let pointer = restored.keyring().join("active.json");
    let original = fs::read(&pointer).unwrap();
    let mut next: serde_json::Value = serde_json::from_slice(&original).unwrap();
    let generation = next["generation"].as_i64().unwrap();
    next["generation"] = (generation + 1).into();
    fs::write(&pointer, serde_json::to_vec(&next).unwrap()).unwrap();
    assert!(retry().await.is_err());
    assert_eq!(fs::read(&pending).unwrap(), published);
    let set_generation = |value| {
        assert_eq!(
            rusqlite::Connection::open(restored.control())
                .unwrap()
                .execute(
                    "UPDATE secret_keyring SET generation=?1 WHERE state='active'",
                    [value]
                )
                .unwrap(),
            1
        );
    };
    set_generation(generation + 1);
    let recovered = retry().await.unwrap();
    assert_eq!(recovered.histories, report.histories);
    assert_eq!(fs::read(live_file).unwrap(), b"keep");
    assert!(!stage.root().exists());
    assert!(!pending.exists());
    // Subsequent backup tests use the original separately saved keyring.
    set_generation(generation);
    fs::write(pointer, original).unwrap();
}

#[derive(serde::Deserialize)]
struct StorageFixture {
    pg_socket_dir_container: PathBuf,
    pg_port: u16,
    pg_user: String,
    pg_password: String,
    pg_database: String,
    s3_socket_container: PathBuf,
    s3_endpoint: String,
    s3_region: String,
    s3_access_key: String,
    s3_secret_key: String,
}

impl StorageFixture {
    fn load() -> Self {
        let path = std::env::var_os("NOTARIUM_STORAGE_FIXTURES_MANIFEST")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("/workspace/.artifacts/storage-tests/current.json"));
        let bytes =
            fs::read(path).expect("run through make test app=api or the storage fixture wrapper");
        serde_json::from_slice(&bytes).unwrap()
    }

    fn database(&self) -> notarium_canonical::PgConnectConfig {
        notarium_canonical::PgConnectConfig {
            transport: notarium_canonical::PgTransport::UnixSocket {
                socket_dir: self.pg_socket_dir_container.clone(),
                port: self.pg_port,
            },
            username: self.pg_user.clone(),
            password: self.pg_password.clone(),
            database: self.pg_database.clone(),
        }
    }

    fn s3(&self, namespace: &str, bucket: String) -> notarium_canonical::S3Config {
        use notarium_canonical::{S3AddressingStyle, S3BucketModePolicy, S3Config, S3Credentials};
        S3Config {
            endpoint: self.s3_endpoint.clone(),
            region: self.s3_region.clone(),
            bucket,
            application_prefix: namespace.to_owned(),
            addressing: S3AddressingStyle::PathStyle,
            credentials: S3Credentials {
                access_key_id: self.s3_access_key.clone(),
                secret_access_key: self.s3_secret_key.clone(),
                session_token: None,
            },
            custom_ca_pem: None,
            unix_socket: Some(self.s3_socket_container.clone()),
            bucket_mode_policy: S3BucketModePolicy::RequireEnabled,
            request_timeout: Duration::from_secs(5),
        }
    }
}

fn cloud_config(
    installation: InstallationId,
    database: notarium_canonical::PgConnectConfig,
    s3: notarium_canonical::S3Config,
) -> CanonicalConfig {
    use notarium_canonical::{
        BlobBackendConfig, SqlBackendConfig, WriterConfig, config::default_postgres_backup_budget,
    };
    CanonicalConfig {
        installation_id: installation,
        sql: SqlBackendConfig::postgres_default(
            database,
            notarium_core::epoch::CLOUD_CANONICAL_SCHEMA,
        ),
        blobs: BlobBackendConfig::S3(Box::new(s3)),
        writer: WriterConfig::default(),
        snapshot_retention: Duration::from_secs(300),
        default_backup_budget: default_postgres_backup_budget(),
    }
}

async fn cloud_control_fixture(
    root: &DataRoot,
    installation: &InstallationId,
    source_options: sqlx::postgres::PgConnectOptions,
    key: TargetRecord,
    rows: &[TargetRecord],
) -> (ControlStore, ControlBackup, sqlx::PgConnection) {
    use notarium_control::store::PostgresConfig;
    use sqlx::{Connection, PgConnection};

    let control =
        ControlStore::postgres(PostgresConfig::from_connect_options(source_options.clone()))
            .await
            .unwrap();
    let mut records = vec![
        TargetRecord::V1StorageEpoch {
            singleton: 1,
            epoch_version: 1,
            state: "migrating".into(),
            installation_id: installation.to_string(),
            receipt_sha256: None,
            receipt_json: None,
        },
        key,
    ];
    records.extend_from_slice(rows);
    control
        .import_target_batch(authority(ServicePurpose::Restore), &records)
        .await
        .unwrap();
    let mut src_sql = PgConnection::connect_with(&source_options).await.unwrap();
    sqlx::query("UPDATE v1_control.v1_storage_epoch SET state='ready'")
        .execute(&mut src_sql)
        .await
        .unwrap();
    let keys = Keyring::open(
        control.clone(),
        KeyringLocation::External(root.keyring()),
        budget(),
    )
    .await
    .unwrap();
    let adapter =
        ControlBackup::new(control.clone(), keys, root.clone(), BackupConfig::default()).unwrap();
    (control, adapter, src_sql)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn cloud_archive_verification_and_restore_to_an_independent_namespace() {
    use notarium_canonical::{blobs::s3::admin_ensure_bucket, build_pg_connect_options};
    use notarium_control::store::PostgresConfig;
    use notarium_core::{
        DomainError,
        error::{PortError, ValidationReason},
    };
    use notarium_jobs::CloudRestoreTarget;
    use sqlx::{Connection, PgConnection, Postgres, QueryBuilder};

    let fixture = StorageFixture::load();
    paired_load::check_rated_volume(
        &fixture
            .pg_socket_dir_container
            .parent()
            .unwrap()
            .join("pgdata"),
    );
    let scratch = Scratch::new();
    let root = DataRoot::new(scratch.0.join("separately-saved"));
    fs::create_dir_all(root.root().join("v1")).unwrap();
    let installation = InstallationId::from_bytes([19; 16]);
    let source_keys = ControlStore::sqlite(&root).await.unwrap();
    FreshLocalInitializer::initialize(
        source_keys.clone(),
        root.clone(),
        EmptyRootAuthorization::from_classification(
            installation.clone(),
            EpochClassification {
                state: StorageEpochState::EmptyRoot,
                reason: EpochReason::ConfirmedEmpty,
            },
        )
        .unwrap(),
        budget(),
    )
    .await
    .unwrap();
    const KEY_COLUMNS: &str =
        "SELECT key_id,key_hash,generation,state,canary,created_at,retired_at FROM secret_keyring";
    let key = rusqlite::Connection::open(root.control())
        .unwrap()
        .query_row(KEY_COLUMNS, [], |row| {
            Ok(TargetRecord::SecretKeyring {
                key_id: row.get(0)?,
                key_hash: row.get(1)?,
                generation: row.get(2)?,
                state: row.get(3)?,
                canary: row.get(4)?,
                created_at: row.get(5)?,
                retired_at: row.get(6)?,
            })
        })
        .unwrap();
    source_keys.close().await;

    let mut source = fixture.database();
    let mut target = source.clone();
    let mut competing = source.clone();
    let mut admin = PgConnection::connect_with(&build_pg_connect_options(&source))
        .await
        .unwrap();
    source.database = codec::new_prefixed_hex_id("jobs_src_").unwrap();
    target.database = codec::new_prefixed_hex_id("jobs_dst_").unwrap();
    competing.database = codec::new_prefixed_hex_id("jobs_compete_").unwrap();
    let mut paired = target.clone();
    paired.database = codec::new_prefixed_hex_id("jobs_paired_").unwrap();
    let mut checkpoint_target = target.clone();
    checkpoint_target.database = codec::new_prefixed_hex_id("jobs_checkpoint_").unwrap();
    let mut ability_target = target.clone();
    ability_target.database = codec::new_prefixed_hex_id("jobs_ability_").unwrap();
    let mut recovery_target = target.clone();
    recovery_target.database = codec::new_prefixed_hex_id("jobs_recovery_").unwrap();
    let mut receipt_target = target.clone();
    receipt_target.database = codec::new_prefixed_hex_id("jobs_receipts_").unwrap();
    for database in [
        &source.database,
        &paired.database,
        &checkpoint_target.database,
        &target.database,
        &competing.database,
        &ability_target.database,
        &recovery_target.database,
        &receipt_target.database,
    ] {
        QueryBuilder::<Postgres>::new("CREATE DATABASE ")
            .push(database)
            .build()
            .execute(&mut admin)
            .await
            .unwrap();
    }
    let bucket = codec::new_prefixed_hex_id("jobs-backup-").unwrap();
    let source_s3 = fixture.s3("source-content", bucket.clone());
    let target_s3 = fixture.s3("target-content", bucket.clone());
    admin_ensure_bucket(&source_s3, Some("Enabled"))
        .await
        .unwrap();
    let source_options = build_pg_connect_options(&source);
    let (control, adapter, mut src_sql) =
        cloud_control_fixture(&root, &installation, source_options, key.clone(), &[]).await;
    let (store, runtime) = CanonicalRuntime::open(cloud_config(
        installation.clone(),
        source.clone(),
        source_s3.clone(),
    ))
    .await
    .unwrap();
    let owner = PrincipalId::from_bytes([20; 16]);
    let scope = store
        .create_space(CreateSpaceSpec {
            space_id: SpaceId::from_bytes([21; 16]),
            incarnation: HistoryIncarnation::from_bytes([22; 16]),
            root_folder_id: FolderId::from_bytes([23; 16]),
            slug: "cloud-backup-round-trip".into(),
            kind: SpaceKind::Personal,
            owner: owner.clone(),
            active_epoch: LeaseEpoch::new(1).unwrap(),
            initial_last_seq: SpaceSeq::ZERO,
            created_at: None,
        })
        .await
        .unwrap()
        .scope;
    Box::pin(backup_rotation::check(
        &store,
        &adapter,
        &root,
        Some(&mut src_sql),
        0,
    ))
    .await;
    let carrier = format!(
        "# {}\n\nAn immutable version in the source bucket.\n",
        "x".repeat(2100),
    );
    let note = NoteId::from_bytes([26; 16]);
    let created = store
        .create_note(
            auth(&scope, &owner),
            Mutation {
                identity: CommandIdentity {
                    scope: scope.clone(),
                    actor: owner.clone(),
                    key: CommandKey::from_bytes([24; 16]),
                    hash: ContentDigest::from_bytes([25; 32]),
                },
                preconditions: Preconditions::default(),
                input: CreateNote {
                    folder_page: false,
                    note: note.clone(),
                    parent: None,
                    slug: "cloud".into(),
                    class: DocClass::UserDoc,
                    carrier: carrier.clone(),
                },
            },
        )
        .await
        .unwrap();
    Box::pin(backup_rotation::check(
        &store,
        &adapter,
        &root,
        Some(&mut src_sql),
        1,
    ))
    .await;
    let chat = Box::pin(paired_load::sample_chat(
        &store,
        &scope,
        &owner,
        note.clone(),
    ))
    .await;
    let original_metadata: Vec<u8> = sqlx::query_scalar(
        "SELECT metadata_msgpack FROM v1_canonical.revisions WHERE space_id=$1 AND rev_id=$2",
    )
    .bind(scope.space_id.as_str())
    .bind(created.value.revision.as_str())
    .fetch_one(&mut src_sql)
    .await
    .unwrap();
    Box::pin(reject_invalid_cloud_catalog(
        &store,
        &adapter,
        &root,
        &scope,
        &scratch.0,
        &mut src_sql,
    ))
    .await;
    store
        .rename_note(
            auth(&scope, &owner),
            Mutation {
                identity: CommandIdentity {
                    scope: scope.clone(),
                    actor: owner.clone(),
                    key: CommandKey::from_bytes([27; 16]),
                    hash: ContentDigest::from_bytes([28; 32]),
                },
                preconditions: Preconditions {
                    revision: Some(created.value.revision),
                    ..Preconditions::default()
                },
                input: RenameNote {
                    note: note.clone(),
                    slug: "long-title-with-alias".into(),
                    title: None,
                    plan: None,
                },
            },
        )
        .await
        .unwrap();
    let alias_bytes: i32 = sqlx::query_scalar(
        "SELECT max(octet_length(old_title_norm)) FROM v1_canonical.note_aliases",
    )
    .fetch_one(&mut src_sql)
    .await
    .unwrap();
    assert_eq!(alias_bytes, 2100);
    let export = held_export(&store, &scope, &owner).await;
    sqlx::query("INSERT INTO v1_canonical.archive_export_cuts(backup_id,space_id,cutoff_seq) VALUES($1,$2,$3)")
        .bind(export.hold_id.as_str()).bind(scope.space_id.as_str()).bind(export.seq.get() as i64)
        .execute(&mut src_sql).await.unwrap();
    let path = scratch.0.join("cloud.zip");
    let (backup, concurrent_write) = Box::pin(capture_with_a_live_write(
        &store,
        &adapter,
        &scope,
        &owner,
        &path,
        &carrier,
        BackupOptions::default(),
    ))
    .await;
    export.release().await.unwrap();
    assert!(paired_load::artifact_files(&root.staging().join("control")).is_empty());
    Box::pin(check_cloud_archive(&store, &adapter, &root, &path, &backup)).await;
    eprintln!("Verified live and archived cloud data");
    let cloud_target = CloudRestoreTarget {
        database: target.clone(),
        object_store: target_s3.clone(),
        scratch: root.clone(),
        external_keyring: root.keyring(),
    };
    Box::pin(revision_integrity::check_chats_and_rooms(
        &path,
        &scratch.0,
        &RestoreTarget::Cloud(Box::new(cloud_target.clone())),
        carrier.as_bytes(),
    ))
    .await;
    Box::pin(reject_corrupt_cloud_archives(
        &path,
        &cloud_target,
        &original_metadata,
    ))
    .await;
    eprintln!("Rejected corrupted cloud archives");
    Box::pin(competing_cloud_restore(&path, &cloud_target, &competing)).await;
    eprintln!("Completed competing cloud restore");
    // Keep the restore and replay futures independent of the source-side
    // capture stack, including in unoptimized test builds.
    let verify_restored_namespace = async {
        let target_spec = RestoreTarget::Cloud(Box::new(cloud_target));
        let restored = run_restore(
            authority(ServicePurpose::Restore),
            open(&path),
            target_spec.clone(),
            BackupOptions::default(),
        )
        .await
        .unwrap();
        assert_ne!(restored.histories[0].scope, scope);
        assert!(
            CanonicalRuntime::open(cloud_config(
                installation.clone(),
                target.clone(),
                source_s3
            ))
            .await
            .is_err()
        );
        let (restored_store, restored_runtime) = CanonicalRuntime::open(cloud_config(
            installation.clone(),
            target.clone(),
            target_s3.clone(),
        ))
        .await
        .unwrap();
        concurrent_write
            .check_restored(&restored_store, &owner, &restored.histories[0])
            .await;
        check_restored_note(
            &restored_store,
            &restored.histories[0].scope,
            &owner,
            note,
            &carrier,
        )
        .await;
        let content = notarium_syntax::content_digest(&carrier);
        assert_eq!(
            restored_store
                .read_verified_blob(&restored.histories[0].scope, content)
                .await
                .unwrap(),
            carrier.as_bytes()
        );
        assert_eq!(
            store.read_verified_blob(&scope, content).await.unwrap(),
            carrier.as_bytes()
        );
        let live_scope = &restored.histories[0].scope;
        paired_load::check_restored_chat(
            &restored_store,
            live_scope,
            &owner,
            &chat,
            NoteId::from_bytes([26; 16]),
        )
        .await;
        let restored_epoch = restored_store
            .read_space(&live_scope.space_id)
            .await
            .unwrap()
            .active_epoch;
        restored_store
            .advance_space_lease(
                &authority(ServicePurpose::Revocation),
                live_scope,
                LeaseEpoch::new(restored_epoch.get() + 1).unwrap(),
            )
            .await
            .unwrap();
        restored_store
            .create_note(
                auth(live_scope, &owner),
                Mutation {
                    identity: CommandIdentity {
                        scope: live_scope.clone(),
                        actor: owner.clone(),
                        key: CommandKey::from_bytes([29; 16]),
                        hash: ContentDigest::from_bytes([30; 32]),
                    },
                    preconditions: Preconditions::default(),
                    input: CreateNote {
                        folder_page: false,
                        note: NoteId::from_bytes([31; 16]),
                        parent: None,
                        slug: "written-after-ready".into(),
                        class: DocClass::UserDoc,
                        // Force a third part when retrying the next backup.
                        carrier: format!("# Written after ready\n{}", "x".repeat(8 * 1024 * 1024)),
                    },
                },
            )
            .await
            .unwrap();
        let replay = run_restore(
            authority(ServicePurpose::Restore),
            open(&path),
            target_spec.clone(),
            BackupOptions::default(),
        )
        .await
        .unwrap();
        assert_eq!(restored.histories, replay.histories);
        assert!(
            restored_store
                .read_space(&scope.space_id)
                .await
                .unwrap()
                .last_seq
                > restored.histories[0].after
        );
        let restored_control = ControlStore::postgres(PostgresConfig::from_connect_options(
            build_pg_connect_options(&target),
        ))
        .await
        .unwrap();
        let new_keys = Keyring::open(
            restored_control.clone(),
            KeyringLocation::External(root.keyring()),
            budget(),
        )
        .await
        .unwrap();
        assert_eq!(new_keys.inspect(budget()).await.unwrap().len(), 1);
        let target_backup = ControlBackup::new(
            restored_control.clone(),
            new_keys,
            root.clone(),
            BackupConfig::default(),
        )
        .unwrap();
        Box::pin(paired_load::sample_model_bodies(
            &restored_store,
            live_scope,
            &owner,
        ))
        .await;
        Box::pin(cloud_recovery::exercise(
            &restored_store,
            &target_backup,
            &scratch.0,
            &receipt_target,
            CloudRestoreTarget {
                database: recovery_target.clone(),
                object_store: fixture.s3("recovery-target", bucket.clone()),
                scratch: root.clone(),
                external_keyring: root.keyring(),
            },
        ))
        .await;
        Box::pin(ability_history::round_trip(
            &restored_store,
            &target_backup,
            live_scope,
            &owner,
            &scratch.0,
            ability_history::ModelFixture::Postgres(&target),
            RestoreTarget::Cloud(Box::new(CloudRestoreTarget {
                database: ability_target.clone(),
                object_store: fixture.s3("ability-target", bucket.clone()),
                scratch: root.clone(),
                external_keyring: root.keyring(),
            })),
        ))
        .await;
        drop(target_backup);
        restored_control.close().await;
        restored_store
            .create_space(CreateSpaceSpec {
                space_id: SpaceId::from_bytes([32; 16]),
                incarnation: HistoryIncarnation::from_bytes([33; 16]),
                root_folder_id: FolderId::from_bytes([34; 16]),
                slug: "created-after-ready".into(),
                kind: SpaceKind::Shared,
                owner: owner.clone(),
                active_epoch: LeaseEpoch::new(1).unwrap(),
                initial_last_seq: SpaceSeq::ZERO,
                created_at: None,
            })
            .await
            .unwrap();
        restored_runtime.shutdown().await.unwrap();
        let options = build_pg_connect_options(&target);
        let config = cloud_config(installation.clone(), target.clone(), target_s3);
        let mut damaged = PgConnection::connect_with(&options).await.unwrap();
        Box::pin(check_ready_cloud_witnesses(
            &mut damaged,
            &path,
            &target_spec,
            &restored,
        ))
        .await;
        for damage in [
            "ALTER TABLE notarium_restore.readiness DROP COLUMN namespace_owner",
            "ALTER TABLE notarium_restore.readiness ADD COLUMN namespace_owner BYTEA NOT NULL DEFAULT ''",
        ] {
            sqlx::query(damage).execute(&mut damaged).await.unwrap();
            let damaged_retry = run_restore(
                authority(ServicePurpose::Restore),
                open(&path),
                target_spec.clone(),
                BackupOptions::default(),
            )
            .await;
            assert!(matches!(
                damaged_retry,
                Err(PortError::Domain(DomainError::ValidationFailed { diagnostic }))
                    if diagnostic.reason == ValidationReason::InvalidState
            ));
            cloud_recovery::assert_openers_blocked(&options, &config).await;
        }
        damaged.close().await.unwrap();
    };
    Box::pin(verify_restored_namespace).await;
    eprintln!("Verified restored cloud namespace");
    Box::pin(large_checkpoint_round_trip(
        &store,
        &adapter,
        &scope,
        &owner,
        NoteId::from_bytes([26; 16]),
        &scratch.0,
        RestoreTarget::Cloud(Box::new(CloudRestoreTarget {
            database: checkpoint_target.clone(),
            object_store: fixture.s3("checkpoint-content", bucket.clone()),
            scratch: root.clone(),
            external_keyring: root.keyring(),
        })),
    ))
    .await;
    let compressed: bool = sqlx::query_scalar(
        "SELECT pg_column_compression(yrs_snapshot_blob) IS NOT NULL
         FROM v1_canonical.collab_sessions WHERE space_id=$1 AND note_id=$2",
    )
    .bind(scope.space_id.as_str())
    .bind(NoteId::from_bytes([26; 16]).as_str())
    .fetch_one(&mut src_sql)
    .await
    .unwrap();
    assert!(!compressed);
    Box::pin(cloud_takeover::exercise(
        &store,
        control.clone(),
        &source,
        &installation,
        &bucket,
        &scratch.0,
    ))
    .await;
    let (paired_store, paired_backup, paired_sql) = cloud_control_fixture(
        &root,
        &installation,
        build_pg_connect_options(&paired),
        key,
        &[paired_load::admin()],
    )
    .await;
    paired_sql.close().await.unwrap();
    Box::pin(paired_load::capture_under_load(
        cloud_config(
            installation.clone(),
            paired.clone(),
            fixture.s3("paired-content", bucket.clone()),
        ),
        paired_store,
        paired_backup,
        &root,
    ))
    .await;
    drop(adapter);
    control.close().await;
    runtime.shutdown().await.unwrap();
    src_sql.close().await.unwrap();
    for database in [
        &source.database,
        &paired.database,
        &checkpoint_target.database,
        &target.database,
        &competing.database,
        &ability_target.database,
        &recovery_target.database,
        &receipt_target.database,
    ] {
        QueryBuilder::<Postgres>::new("DROP DATABASE ")
            .push(database)
            .build()
            .execute(&mut admin)
            .await
            .unwrap();
    }
}

async fn check_ready_cloud_witnesses(
    db: &mut sqlx::PgConnection,
    path: &Path,
    target: &RestoreTarget,
    restored: &notarium_jobs::RestoreReport,
) {
    use notarium_core::{
        DomainError,
        error::{PortError, ValidationReason},
    };

    let retry = || {
        run_restore(
            authority(ServicePurpose::Restore),
            open(path),
            target.clone(),
            BackupOptions::default(),
        )
    };
    let readiness =
        "SELECT row_to_json(r)::text FROM notarium_restore.readiness r WHERE singleton=1";
    let published: String = sqlx::query_scalar(readiness)
        .fetch_one(&mut *db)
        .await
        .unwrap();
    let advance =
        "UPDATE v1_control.secret_keyring SET generation=generation+$1 WHERE state='active'";
    let changed = sqlx::query(advance)
        .bind(1_i64)
        .execute(&mut *db)
        .await
        .unwrap();
    assert_eq!(changed.rows_affected(), 1);
    assert!(matches!(retry().await, Err(PortError::Unavailable(_))));
    let preserved: String = sqlx::query_scalar(readiness)
        .fetch_one(&mut *db)
        .await
        .unwrap();
    assert_eq!(preserved, published);
    sqlx::query(advance)
        .bind(-1_i64)
        .execute(&mut *db)
        .await
        .unwrap();
    sqlx::raw_sql(
        "CREATE TEMP TABLE saved_schema AS
           SELECT schema_version,manifest_checksum FROM v1_canonical.schema_meta;
         CREATE TEMP TABLE saved_ledger AS SELECT * FROM v1_control._sqlx_migrations",
    )
    .execute(&mut *db)
    .await
    .unwrap();
    for (change, reason) in [
        ("UPDATE v1_canonical.schema_meta SET schema_version=2", ValidationReason::InvalidState),
        ("UPDATE v1_canonical.schema_meta SET manifest_checksum=decode(repeat('00',32),'hex')", ValidationReason::InvalidDigest),
        ("UPDATE v1_control._sqlx_migrations SET checksum=decode(repeat('00',48),'hex')", ValidationReason::InvalidState),
        ("UPDATE v1_control._sqlx_migrations SET success=false", ValidationReason::InvalidState),
        ("DELETE FROM v1_control._sqlx_migrations WHERE version=1", ValidationReason::InvalidState),
        ("INSERT INTO v1_control._sqlx_migrations(version,description,success,checksum,execution_time)
          SELECT version+1,description,success,checksum,execution_time FROM saved_ledger", ValidationReason::InvalidState),
    ] {
        let changed = sqlx::query(change).execute(&mut *db).await.unwrap();
        assert_eq!(changed.rows_affected(), 1);
        let error = retry().await.unwrap_err();
        assert!(
            matches!(&error, PortError::Domain(DomainError::ValidationFailed { diagnostic })
                if diagnostic.reason == reason),
            "{change}: {error:?}"
        );
        sqlx::raw_sql(
            "UPDATE v1_canonical.schema_meta SET schema_version=s.schema_version,
                 manifest_checksum=s.manifest_checksum FROM saved_schema s;
             DELETE FROM v1_control._sqlx_migrations;
             INSERT INTO v1_control._sqlx_migrations SELECT * FROM saved_ledger",
        )
        .execute(&mut *db)
        .await
        .unwrap();
    }
    sqlx::query("ALTER TABLE v1_control.control_operations RENAME TO displaced_operations")
        .execute(&mut *db)
        .await
        .unwrap();
    assert!(matches!(
        retry().await,
        Err(PortError::Domain(DomainError::ValidationFailed { diagnostic }))
            if diagnostic.reason == ValidationReason::InvalidState
    ));
    sqlx::query("ALTER TABLE v1_control.displaced_operations RENAME TO control_operations")
        .execute(&mut *db)
        .await
        .unwrap();
    // Schema metadata can be intact when a required physical index is missing.
    sqlx::query(
        "ALTER INDEX v1_canonical.idx_folder_heads_parent_lifecycle RENAME TO displaced_index",
    )
    .execute(&mut *db)
    .await
    .unwrap();
    assert!(matches!(
        retry().await,
        Err(PortError::Domain(DomainError::ValidationFailed { diagnostic }))
            if diagnostic.reason == ValidationReason::InvalidState
    ));
    sqlx::query(
        "ALTER INDEX v1_canonical.displaced_index RENAME TO idx_folder_heads_parent_lifecycle",
    )
    .execute(&mut *db)
    .await
    .unwrap();

    let space = restored.histories[0].scope.space_id.as_str();
    let adjust = "UPDATE v1_canonical.spaces SET active_epoch=active_epoch+$1 WHERE space_id=$2";
    // The test already advanced the lease once after the restore. Rewind
    // both the later takeover and the restore to reach the original epoch.
    assert_eq!(
        sqlx::query(adjust)
            .bind(-2_i64)
            .bind(space)
            .execute(&mut *db)
            .await
            .unwrap()
            .rows_affected(),
        1
    );
    assert!(retry().await.is_err());
    // Reinstate the later legitimate takeover for the successful replay.
    sqlx::query(adjust)
        .bind(2_i64)
        .bind(space)
        .execute(&mut *db)
        .await
        .unwrap();

    // A replay must not bootstrap a missing ledger.
    sqlx::query("ALTER TABLE v1_control._sqlx_migrations RENAME TO displaced_ledger")
        .execute(&mut *db)
        .await
        .unwrap();
    assert!(matches!(
        retry().await,
        Err(PortError::Domain(DomainError::ValidationFailed { diagnostic }))
            if diagnostic.reason == ValidationReason::InvalidState
    ));
    sqlx::query("ALTER TABLE v1_control.displaced_ledger RENAME TO _sqlx_migrations")
        .execute(db)
        .await
        .unwrap();
    // The target has advanced and gained a Space since publication.
    assert_eq!(retry().await.unwrap().histories, restored.histories);
}

async fn check_cloud_archive(
    store: &CanonicalStore,
    control: &ControlBackup,
    root: &DataRoot,
    path: &Path,
    backup: &BackupArchive,
) {
    let validated = run_fsck(
        authority(ServicePurpose::Fsck),
        FsckInput::Archive(open(path)),
        &root.keyring(),
        BackupOptions::default(),
    )
    .await
    .unwrap();
    assert_eq!(validated.archive_digest, Some(backup.digest));
    assert_eq!(
        (validated.spaces, validated.blobs, validated.readable_keys),
        (1, 1, 1)
    );
    let live = run_fsck(
        authority(ServicePurpose::Fsck),
        FsckInput::Live {
            canonical: store,
            control,
        },
        &root.keyring(),
        BackupOptions::default(),
    )
    .await
    .unwrap();
    assert_eq!(
        (
            live.spaces,
            live.blobs,
            live.raw_blob_bytes,
            live.readable_keys
        ),
        (
            validated.spaces,
            validated.blobs,
            validated.raw_blob_bytes,
            validated.readable_keys
        )
    );
}

async fn reject_invalid_cloud_catalog(
    store: &CanonicalStore,
    control: &ControlBackup,
    root: &DataRoot,
    scope: &HistoryScope,
    scratch: &Path,
    db: &mut sqlx::PgConnection,
) {
    let wrong_count = scratch.join("wrong-ref-count.zip");
    let failed_spools = scratch.join("failed-capture-spools");
    store.set_backup_spool_dir(failed_spools.clone());
    sqlx::query("UPDATE v1_canonical.blob_catalog SET ref_count=2 WHERE space_id=$1")
        .bind(scope.space_id.as_str())
        .execute(&mut *db)
        .await
        .unwrap();
    assert!(
        run_fsck(
            authority(ServicePurpose::Fsck),
            FsckInput::Live {
                canonical: store,
                control
            },
            &root.keyring(),
            BackupOptions::default(),
        )
        .await
        .is_err()
    );
    assert!(
        run_backup(
            authority(ServicePurpose::Backup),
            store,
            control,
            &wrong_count,
            BackupOptions::default(),
        )
        .await
        .is_err()
    );
    assert!(!wrong_count.exists());
    assert!(paired_load::artifact_files(&failed_spools).is_empty());
    assert!(paired_load::artifact_files(&root.staging().join("control")).is_empty());
    for (admission, state) in [("retiring", "active"), ("open", "corrupt")] {
        sqlx::query("UPDATE v1_canonical.blob_catalog SET ref_count=1,admission_state=$2,blob_state=$3 WHERE space_id=$1")
            .bind(scope.space_id.as_str())
            .bind(admission)
            .bind(state)
            .execute(&mut *db)
            .await
            .unwrap();
        assert!(
            run_fsck(
                authority(ServicePurpose::Fsck),
                FsckInput::Live {
                    canonical: store,
                    control
                },
                &root.keyring(),
                BackupOptions::default(),
            )
            .await
            .is_err()
        );
    }
    sqlx::query("UPDATE v1_canonical.blob_catalog SET admission_state='open',blob_state='active' WHERE space_id=$1")
        .bind(scope.space_id.as_str())
        .execute(&mut *db)
        .await
        .unwrap();
}

async fn reject_corrupt_cloud_archives(
    path: &Path,
    cloud_target: &notarium_jobs::CloudRestoreTarget,
    original_metadata: &[u8],
) {
    use notarium_canonical::{
        backup::PostgresSpoolValue::{Bytes, Int, Text},
        build_pg_connect_options,
    };
    use notarium_core::error::ValidationReason;
    use revision_integrity::{RevisionFault, change_table, table_rows};
    use sqlx::{Connection, PgConnection};
    let reject = async |forged: Cursor<Vec<u8>>, case: &str, reason: ValidationReason| {
        let fsck = run_fsck(
            authority(ServicePurpose::Fsck),
            FsckInput::Archive(ArchiveInput::new(forged.clone()).unwrap()),
            &cloud_target.external_keyring,
            BackupOptions::default(),
        )
        .await;
        let restore = run_restore(
            authority(ServicePurpose::Restore),
            ArchiveInput::new(forged).unwrap(),
            RestoreTarget::Cloud(Box::new(cloud_target.clone())),
            BackupOptions::default(),
        )
        .await;
        for error in [fsck.unwrap_err(), restore.unwrap_err()] {
            assert!(
                matches!(&error, notarium_core::error::PortError::Domain(notarium_core::DomainError::ValidationFailed { diagnostic }) if diagnostic.reason == reason),
                "{case}: {error:?}",
            );
        }
    };
    for fault in [
        RevisionFault::NoteCarrier,
        RevisionFault::MissingRoot,
        RevisionFault::MalformedFolder,
        RevisionFault::ForeignFolderOwner,
        RevisionFault::FutureVisibility,
    ] {
        reject(
            fault.postgres_archive(path, original_metadata),
            &format!("{fault:?}"),
            fault.reason(),
        )
        .await;
    }
    for (name, column, value) in [
        ("owner_id", 6, Text("bad".to_owned())),
        ("active_epoch", 8, Int(i64::MAX)),
        ("created_at_sec", 12, Int(i64::MAX)),
    ] {
        let forged = repackage_database(path, "canonical", |spool| {
            change_table(spool, "spaces", |rows| rows[0][column] = value);
        });
        reject(forged, name, ValidationReason::InvalidArchive).await;
    }
    let missing = repackage_database(path, "canonical", |spool| {
        let spaces = table_rows(spool, "spaces");
        change_table(spool, "change_commands", |rows| {
            let before = rows.len();
            rows.retain(|row| row[4] != spaces[0][9]);
            assert_eq!(rows.len() + 1, before);
        });
    });
    reject(missing, "missing command", ValidationReason::InvalidArchive).await;
    let stale = repackage_database(path, "canonical", |spool| {
        change_table(spool, "change_commands", |rows| {
            for row in rows {
                row[1] = Bytes(vec![0; 16]);
            }
        });
    });
    reject(stale, "foreign history", ValidationReason::InvalidArchive).await;
    let duplicate = repackage_database(path, "canonical", |spool| {
        let last = table_rows(spool, "spaces")[0][9].clone();
        change_table(spool, "change_commands", |rows| {
            let mut other = rows.iter().find(|row| row[4] == last).unwrap().clone();
            other[1] = Bytes(vec![0; 16]);
            rows.insert(0, other);
        });
    });
    reject(
        duplicate,
        "duplicate command across histories",
        ValidationReason::InvalidArchive,
    )
    .await;
    let future = repackage_database(path, "canonical", |spool| {
        let last = table_rows(spool, "spaces")[0][9].clone();
        change_table(spool, "change_commands", |rows| {
            rows.iter_mut().find(|row| row[4] != last).unwrap()[4] = Int(i64::MAX);
        });
    });
    reject(future, "future command", ValidationReason::InvalidArchive).await;
    for (name, column) in [("change_log", 2), ("chat_threads", 1)] {
        let forged = repackage_database(path, "canonical", |spool| {
            change_table(spool, name, |rows| rows[0][column] = Bytes(vec![0; 16]));
        });
        reject(forged, name, ValidationReason::InvalidArchive).await;
    }
    for duplicate in [false, true] {
        let forged = repackage_database(path, "canonical", |spool| {
            let space = &table_rows(spool, "spaces")[0];
            change_table(spool, "space_schema_clears", |rows| {
                if duplicate {
                    rows.push(vec![space[0].clone(), Bytes(vec![0; 16]), space[9].clone()]);
                    rows.push(vec![space[0].clone(), space[1].clone(), space[9].clone()]);
                } else {
                    rows.push(vec![space[0].clone(), space[1].clone(), Int(i64::MAX)]);
                }
            });
        });
        reject(
            forged,
            "invalid schema clear",
            ValidationReason::InvalidArchive,
        )
        .await;
    }
    let mut fresh = PgConnection::connect_with(&build_pg_connect_options(&cloud_target.database))
        .await
        .unwrap();
    let untouched: bool = sqlx::query_scalar(
        "SELECT NOT EXISTS (SELECT 1 FROM pg_namespace WHERE nspname IN ('notarium_restore','v1_canonical','v1_control'))",
    ).fetch_one(&mut fresh).await.unwrap();
    assert!(untouched);
    fresh.close().await.unwrap();
}

async fn competing_cloud_restore(
    archive: &Path,
    target: &notarium_jobs::CloudRestoreTarget,
    competing: &notarium_canonical::PgConnectConfig,
) {
    use notarium_canonical::build_pg_connect_options;
    use sqlx::{Connection, PgConnection};

    let mut first = PgConnection::connect_with(&build_pg_connect_options(&target.database))
        .await
        .unwrap();
    let mut second = PgConnection::connect_with(&build_pg_connect_options(competing))
        .await
        .unwrap();
    // Delay the second journal after it observed empty S3 and before it commits.
    sqlx::raw_sql(
        "CREATE FUNCTION public.wait_for_restore() RETURNS event_trigger LANGUAGE plpgsql AS $$
           BEGIN PERFORM pg_advisory_xact_lock(19482159); END; $$;
         CREATE EVENT TRIGGER wait_for_restore ON ddl_command_end WHEN TAG IN ('CREATE SCHEMA')
           EXECUTE FUNCTION public.wait_for_restore();
         SELECT pg_advisory_lock(19482159);",
    )
    .execute(&mut second)
    .await
    .unwrap();
    // Fail the first PostgreSQL acknowledgement of the durable S3 claim.
    sqlx::raw_sql(
        "CREATE FUNCTION public.reject_claim_ack() RETURNS trigger LANGUAGE plpgsql AS $$
           BEGIN RAISE EXCEPTION 'interrupt namespace claim'; END; $$;
         CREATE FUNCTION public.interrupt_restore() RETURNS event_trigger LANGUAGE plpgsql AS $$
           BEGIN
             CREATE TRIGGER reject_claim_ack BEFORE UPDATE ON notarium_restore.readiness
                 FOR EACH ROW EXECUTE FUNCTION public.reject_claim_ack();
           END; $$;
         CREATE EVENT TRIGGER interrupt_restore ON ddl_command_end WHEN TAG IN ('CREATE TABLE')
           EXECUTE FUNCTION public.interrupt_restore();",
    )
    .execute(&mut first)
    .await
    .unwrap();
    let mut rival = target.clone();
    rival.database = competing.clone();
    let waiting = tokio::spawn(run_restore(
        authority(ServicePurpose::Restore),
        open(archive),
        RestoreTarget::Cloud(Box::new(rival)),
        BackupOptions::default(),
    ));
    tokio::time::timeout(Duration::from_secs(20), async {
        loop {
            let blocked: bool = sqlx::query_scalar(
                "SELECT EXISTS(SELECT 1 FROM pg_locks WHERE locktype='advisory' AND NOT granted
                   AND objid=19482159 AND database=(SELECT oid FROM pg_database WHERE datname=current_database()))"
            ).fetch_one(&mut second).await.unwrap();
            if blocked { break; }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }).await.expect("competing restore observed an empty prefix");
    let stopped = run_restore(
        authority(ServicePurpose::Restore),
        open(archive),
        RestoreTarget::Cloud(Box::new(target.clone())),
        BackupOptions::default(),
    )
    .await;
    assert!(stopped.is_err());
    let pending: bool = sqlx::query_scalar(
        "SELECT phase='reserving' AND NOT canonical_loaded FROM notarium_restore.readiness WHERE singleton=1"
    ).fetch_one(&mut first).await.unwrap();
    assert!(pending);
    sqlx::query("SELECT pg_advisory_unlock(19482159)")
        .execute(&mut second)
        .await
        .unwrap();
    assert!(waiting.await.unwrap().is_err());
    let lost: bool = sqlx::query_scalar(
        "SELECT phase='reserving' AND NOT canonical_loaded FROM notarium_restore.readiness WHERE singleton=1"
    ).fetch_one(&mut second).await.unwrap();
    assert!(lost);
    sqlx::raw_sql(
        "DROP EVENT TRIGGER interrupt_restore;
                   DROP TRIGGER reject_claim_ack ON notarium_restore.readiness",
    )
    .execute(&mut first)
    .await
    .unwrap();
    first.close().await.unwrap();
    second.close().await.unwrap();
}
