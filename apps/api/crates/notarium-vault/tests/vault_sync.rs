#![forbid(unsafe_code)]
#![cfg(unix)]

use std::{
    collections::BTreeMap,
    fs,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use notarium_canonical::{
    CanonicalConfig, CanonicalRuntime, CanonicalStore, CreateSpaceSpec, SqlBackendConfig,
};
use notarium_core::{
    auth::{EngineAuthContext, SpaceGrant, SpaceKind, SpaceRole, VerifiedHuman},
    classes::{DocClass, VAULT_IDENTITY_FIELD},
    epoch::DataRoot,
    ids::{
        CommandKey, ContentDigest, FolderId, GrantId, HistoryIncarnation, InstallationId,
        LeaseEpoch, NoteId, PrincipalId, RequestId, SpaceId, SpaceSeq,
    },
    model::HistoryScope,
    ports::{
        CallBudget, CreateNote, CreateNoteAt, DeleteDisposition, DeleteNote, MintAndPurge,
        Mutation, NoteDestination, NoteWritePort, Preconditions, RenameFolder, SpaceContext,
    },
    receipt::CommandIdentity,
};
use notarium_vault::{
    filesystem::ValidatedRoots,
    sync::{ConversionPublication, SyncPhase, VaultConfig, VaultStatus, VaultSupervisor},
    test_support::carrier,
};
use tempfile::TempDir;
use tokio::sync::watch;

#[path = "vault_sync/capture.rs"]
mod capture_cases;
#[path = "vault_sync/disk.rs"]
mod disk_cases;
#[path = "vault_sync/materials.rs"]
mod material_cases;
#[path = "vault_sync/rebind.rs"]
mod rebind_cases;
#[path = "vault_sync/rooms.rs"]
mod room_cases;
#[path = "vault_sync/spelling.rs"]
mod spelling_cases;

struct CleanTempDir(TempDir);

impl Drop for CleanTempDir {
    fn drop(&mut self) {
        // Restore owner rwx on any directory chmodded by a test (including on
        // unwind/timeout) so the inner TempDir::drop can remove the whole tree.
        restore_writable_tree(self.0.path());
    }
}

struct Fixture {
    _temp: CleanTempDir,
    base: PathBuf,
    root: PathBuf,
    roots: Arc<ValidatedRoots>,
    scope: HistoryScope,
    store: CanonicalStore,
    runtime: CanonicalRuntime,
}

fn restore_writable_tree(root: &Path) {
    use std::os::unix::fs::PermissionsExt;

    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(meta) = fs::symlink_metadata(&dir) else {
            continue;
        };
        if !meta.file_type().is_dir() {
            continue;
        }
        if meta.permissions().mode() & 0o700 != 0o700 {
            let _ = fs::set_permissions(&dir, fs::Permissions::from_mode(0o700));
        }
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if fs::symlink_metadata(&path).is_ok_and(|info| info.file_type().is_dir()) {
                stack.push(path);
            }
        }
    }
}

impl Fixture {
    async fn open() -> Self {
        let temp = tempfile::tempdir().unwrap();
        let base = fs::canonicalize(temp.path()).unwrap();
        let root = base.join("markdown");
        fs::create_dir(&root).unwrap();
        let data = DataRoot::new(base.join("private"));
        let roots = Arc::new(ValidatedRoots::open(&data, Some(&root)).unwrap());
        let mut config = CanonicalConfig::local_default(InstallationId::from_bytes([10; 16]), data);
        if let SqlBackendConfig::Sqlite {
            read_pool_size,
            read_deadline,
            ..
        } = &mut config.sql
        {
            // Keep parallel integration fixtures well below container FD limits
            // and keep a slow shared runner's SQLite checkpoint out of timings.
            *read_pool_size = 2;
            *read_deadline = Duration::from_secs(2);
        }
        let (store, runtime) = CanonicalRuntime::open(config).await.unwrap();
        let record = store
            .create_space(CreateSpaceSpec {
                space_id: SpaceId::from_bytes([11; 16]),
                incarnation: HistoryIncarnation::from_bytes([12; 16]),
                root_folder_id: FolderId::from_bytes([13; 16]),
                kind: SpaceKind::Personal,
                slug: "fixture".into(),
                owner: principal(),
                active_epoch: LeaseEpoch::new(1).unwrap(),
                initial_last_seq: SpaceSeq::ZERO,
                created_at: None,
            })
            .await
            .unwrap();
        Self {
            _temp: CleanTempDir(temp),
            base,
            root,
            roots,
            scope: record.scope,
            store,
            runtime,
        }
    }

    async fn start(&self) -> VaultSupervisor {
        self.start_with_collaboration(None).await
    }

    async fn start_with_collaboration(
        &self,
        live_collaboration: Option<Arc<dyn notarium_core::ports::LiveCollabInterceptor>>,
    ) -> VaultSupervisor {
        VaultSupervisor::start(
            self.roots.clone(),
            self.store.clone(),
            VaultConfig {
                context: context(&self.scope),
                owned_abilities: Vec::new(),
                live_collaboration,
                replace_binding: false,
            },
        )
        .await
        .unwrap()
    }

    async fn rename(&self, note: &NoteId, slug: &str, value: u8) -> SpaceSeq {
        self.store
            .rename_note(
                context(&self.scope),
                Mutation {
                    identity: identity(&self.scope, value),
                    preconditions: Preconditions::default(),
                    input: notarium_core::ports::RenameNote {
                        plan: None,
                        note: note.clone(),
                        slug: slug.into(),
                        title: None,
                    },
                },
            )
            .await
            .unwrap()
            .receipt
            .seq()
    }

    async fn create(&self, slug: &str, value: u8) -> NoteId {
        self.create_with_carrier(slug, value, "# Start\n\nInitial words.\n")
            .await
    }

    async fn create_with_carrier(&self, slug: &str, value: u8, carrier: &str) -> NoteId {
        let note = NoteId::from_bytes([value; 16]);
        self.store
            .create_note(
                context(&self.scope),
                Mutation {
                    identity: identity(&self.scope, value),
                    preconditions: Preconditions::default(),
                    input: CreateNote {
                        folder_page: false,
                        note: note.clone(),
                        parent: None,
                        slug: slug.into(),
                        class: DocClass::UserDoc,
                        carrier: carrier.into(),
                    },
                },
            )
            .await
            .unwrap();
        note
    }
}

fn principal() -> PrincipalId {
    PrincipalId::from_bytes([14; 16])
}

fn context(scope: &HistoryScope) -> SpaceContext {
    human_context(scope, false)
}

fn human_context(scope: &HistoryScope, author: bool) -> SpaceContext {
    SpaceContext::new(
        EngineAuthContext::for_human(
            VerifiedHuman::attest(
                principal(),
                GrantId::from_bytes([15; 16]),
                BTreeMap::from([(
                    scope.space_id.clone(),
                    SpaceGrant {
                        role: SpaceRole::Owner,
                        read_classes: DocClass::all(),
                        write_classes: DocClass::all(),
                        project_root: None,
                    },
                )]),
                author,
            )
            .with_human_management(author),
        ),
        scope.clone(),
        CallBudget {
            request: RequestId::from_bytes([16; 16]),
            cancellation: Default::default(),
            remaining: Duration::from_secs(15),
        },
    )
    .unwrap()
}

fn identity(scope: &HistoryScope, tag: u8) -> CommandIdentity {
    CommandIdentity {
        scope: scope.clone(),
        actor: principal(),
        key: CommandKey::from_bytes([tag; 16]),
        hash: ContentDigest::from_bytes([tag; 32]),
    }
}

fn disk_id(path: &Path) -> Option<NoteId> {
    carrier::inspect(&fs::read_to_string(path).ok()?)
        .ok()?
        .asserted_id
}

#[cfg(unix)]
fn block_native_watch(fixture: &Fixture) -> Option<PathBuf> {
    use std::os::unix::fs::PermissionsExt;

    let blocked = fixture.root.join("blocked");
    fs::create_dir(&blocked).unwrap();
    fs::set_permissions(&blocked, fs::Permissions::from_mode(0o000)).unwrap();
    if fs::read_dir(&blocked).is_ok() {
        eprintln!("Skipping permission test: the process can read a chmod-000 directory");
        fs::set_permissions(&blocked, fs::Permissions::from_mode(0o700)).unwrap();
        return None;
    }
    Some(blocked)
}

// Allow two complete 250 ms worker polls after the last watcher echo.
async fn wait_for_quiet(status: &mut watch::Receiver<VaultStatus>) {
    let phase = status.borrow().phase;
    assert!(matches!(
        phase,
        SyncPhase::Watching | SyncPhase::WaitingForGit
    ));
    tokio::time::timeout(Duration::from_secs(8), async {
        while let Ok(changed) =
            tokio::time::timeout(Duration::from_millis(650), status.changed()).await
        {
            changed.unwrap();
        }
    })
    .await
    .expect("the idle worker kept reporting changes");
    assert_eq!(status.borrow().phase, phase);
}

async fn ready(
    receiver: &mut watch::Receiver<VaultStatus>,
    predicate: impl Fn(&VaultStatus) -> bool,
) -> VaultStatus {
    let status = tokio::time::timeout(
        Duration::from_secs(90),
        receiver.wait_for(|status| {
            matches!(status.phase, SyncPhase::Failed | SyncPhase::Stopped)
                || (status.phase == SyncPhase::Watching && predicate(status))
        }),
    )
    .await
    .expect("vault did not settle")
    .unwrap()
    .clone();
    assert_eq!(status.phase, SyncPhase::Watching, "{status:?}");
    status
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn bound_skill_is_published_but_disk_edits_never_author_it() {
    let fixture = Fixture::open().await;
    let skill = NoteId::from_bytes([31; 16]);
    let source =
        "---\nclass: skill\nkind: skill\nname: audit\ndescription: Audit helper\n---\n# Audit\n";
    fixture
        .store
        .create_note_at(
            human_context(&fixture.scope, true),
            Mutation {
                identity: identity(&fixture.scope, 31),
                preconditions: Preconditions::default(),
                input: CreateNoteAt {
                    note: skill.clone(),
                    destination: NoteDestination::EnsureSuffix {
                        base: None,
                        suffix: ".abilities".into(),
                    },
                    slug: "audit".into(),
                    class: DocClass::Skill,
                    carrier: source.into(),
                    folder_page: false,
                },
            },
        )
        .await
        .unwrap();
    let worker = VaultSupervisor::start(
        fixture.roots.clone(),
        fixture.store.clone(),
        VaultConfig {
            context: context(&fixture.scope),
            owned_abilities: vec![skill.clone()],
            live_collaboration: None,
            replace_binding: false,
        },
    )
    .await
    .unwrap();
    let mut status = worker.status();
    let relative = ".abilities/audit.md";
    let path = fixture.root.join(relative);
    ready(&mut status, |_| path.exists()).await;
    assert_eq!(fs::read_to_string(&path).unwrap(), source);
    fs::write(&path, "manual edit").unwrap();
    ready(&mut status, |state| {
        state.conflicts.iter().any(|issue| issue.path == relative)
    })
    .await;
    let copy = fixture.root.join("copy.md");
    fs::write(
        &copy,
        format!("---\n{VAULT_IDENTITY_FIELD}: {skill}\n---\n# Copy\n"),
    )
    .unwrap();
    ready(&mut status, |_| {
        disk_id(&copy).is_some_and(|id| id != skill)
    })
    .await;
    worker.shutdown().await.unwrap();
    assert_eq!(fs::read_to_string(path).unwrap(), "manual edit");
    let ctx = context(&fixture.scope);
    assert!(
        fixture
            .store
            .read_vault_note(&ctx, &skill)
            .await
            .unwrap()
            .is_none()
    );
    assert_eq!(
        fixture
            .store
            .read_vault_ability(&ctx, &skill)
            .await
            .unwrap()
            .unwrap()
            .carrier,
        source
    );
    fixture.runtime.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn copy_and_move_use_disk_identity_and_offline_purge_never_remints() {
    let fixture = Fixture::open().await;
    let original = fixture.create("alpha", 17).await;
    let supervisor = fixture.start().await;
    let mut status = supervisor.status();
    let alpha = fixture.root.join("alpha.md");
    ready(&mut status, |_| disk_id(&alpha) == Some(original.clone())).await;

    let copy = fixture.root.join("copy.md");
    fs::copy(&alpha, &copy).unwrap();
    ready(&mut status, |_| {
        disk_id(&copy).is_some_and(|id| id != original)
    })
    .await;
    let copy_id = disk_id(&copy).unwrap();

    let moved = fixture.root.join("renamed.md");
    fs::rename(&alpha, &moved).unwrap();
    ready(&mut status, |state| {
        state.cursor.get() >= 3 && disk_id(&moved) == Some(original.clone())
    })
    .await;
    assert_eq!(disk_id(&copy), Some(copy_id));
    let validated = fixture
        .store
        .read_vault_note(&context(&fixture.scope), &original)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(validated.slug, "renamed");

    #[cfg(target_os = "linux")]
    let moved = {
        let case = fixture.root.join("Renamed.md");
        let before = status.borrow().cursor;
        fs::rename(&moved, &case).unwrap();
        ready(&mut status, |state| state.cursor > before).await;
        let current = fixture
            .store
            .read_vault_note(&context(&fixture.scope), &original)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(current.slug, "Renamed");
        assert_eq!(disk_id(&case), Some(original.clone()));
        case
    };

    let bytes = fs::read_to_string(&moved).unwrap();
    let mtime = fs::metadata(&moved).unwrap().modified().unwrap();
    let expected = fixture
        .store
        .vault_head(&context(&fixture.scope))
        .await
        .unwrap()
        .get()
        + 1;
    fs::write(&moved, bytes.replace("Initial words.", "Changed words.")).unwrap();
    fs::OpenOptions::new()
        .write(true)
        .open(&moved)
        .unwrap()
        .set_times(fs::FileTimes::new().set_modified(mtime))
        .unwrap();
    ready(&mut status, |state| state.cursor.get() >= expected).await;
    let after = fixture
        .store
        .read_vault_note(&context(&fixture.scope), &original)
        .await
        .unwrap()
        .unwrap();
    assert!(after.carrier.contains("Changed words."));
    supervisor.shutdown().await.unwrap();

    let offline = fixture.root.join("offline-move.md");
    fs::rename(&moved, &offline).unwrap();
    fixture
        .store
        .delete_note(
            context(&fixture.scope),
            Mutation {
                identity: identity(&fixture.scope, 18),
                preconditions: Preconditions {
                    revision: Some(after.note.revision),
                    ..Default::default()
                },
                input: DeleteNote {
                    note: original.clone(),
                    disposition: DeleteDisposition::Purge,
                },
            },
        )
        .await
        .unwrap();

    let supervisor = fixture.start().await;
    let mut status = supervisor.status();
    ready(&mut status, |_| !offline.exists()).await;
    fs::write(&offline, bytes).unwrap();
    let settled = ready(&mut status, |state| {
        state
            .conflicts
            .iter()
            .any(|issue| issue.path == "offline-move.md")
    })
    .await;
    assert!(offline.exists(), "{settled:?}");
    let ctx = context(&fixture.scope);
    assert!(
        fixture
            .store
            .read_vault_note(&ctx, &original)
            .await
            .unwrap()
            .is_none()
    );
    let binding = fixture.store.vault_binding(&ctx).await.unwrap().unwrap();
    assert!(
        fixture
            .store
            .vault_observation_at(&ctx, &binding, "offline-move.md")
            .await
            .unwrap()
            .is_none()
    );
    supervisor.shutdown().await.unwrap();
    fixture.runtime.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cold_case_only_folder_rename_keeps_the_folder_and_note_ids() {
    offline_folder_rename("note.md").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cold_folder_spelling_change_survives_a_simultaneous_file_rename() {
    offline_folder_rename("new.md").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cold_folder_spelling_change_survives_a_move_to_a_subfolder() {
    offline_folder_rename("sub/new.md").await;
}

async fn offline_folder_rename(filename: &str) {
    let fixture = Fixture::open().await;
    let old_folder = fixture.root.join("Folder");
    fs::create_dir(&old_folder).unwrap();
    let note_file = old_folder.join("note.md");
    fs::write(&note_file, "# Same folder\n").unwrap();
    let worker = fixture.start().await;
    let mut status = worker.status();
    ready(&mut status, |_| disk_id(&note_file).is_some()).await;
    let id = disk_id(&note_file).unwrap();
    let ctx = context(&fixture.scope);
    let before = fixture
        .store
        .read_vault_note(&ctx, &id)
        .await
        .unwrap()
        .unwrap();
    let cutoff = fixture.store.vault_head(&ctx).await.unwrap();
    worker.shutdown().await.unwrap();

    let hop = fixture.root.join("spelling-change");
    let new_folder = fixture.root.join("folder");
    fs::rename(old_folder, &hop).unwrap();
    fs::rename(hop, &new_folder).unwrap();
    if filename != "note.md" {
        fs::create_dir_all(new_folder.join(filename).parent().unwrap()).unwrap();
        fs::rename(new_folder.join("note.md"), new_folder.join(filename)).unwrap();
    }
    let worker = fixture.start().await;
    let mut status = worker.status();
    ready(&mut status, |state| state.cursor > cutoff).await;
    let after = fixture
        .store
        .read_vault_note(&ctx, &id)
        .await
        .unwrap()
        .unwrap();
    if filename.contains('/') {
        assert_eq!(after.folders, ["folder", "sub"]);
        let parent = fixture
            .store
            .vault_folder_at(
                &ctx,
                &fixture.store.vault_binding(&ctx).await.unwrap().unwrap(),
                None,
                "folder",
            )
            .await
            .unwrap()
            .unwrap();
        assert_eq!(parent.id, before.parent);
    } else {
        assert_eq!(after.parent, before.parent);
        assert_eq!(after.folders, ["folder"]);
    }
    assert_eq!(disk_id(&new_folder.join(filename)), Some(id));
    worker.shutdown().await.unwrap();
    fixture.runtime.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_blocked_reserved_path_does_not_stop_note_import() {
    let fixture = Fixture::open().await;
    let reserved_path = fixture.root.join(".notarium");
    fs::write(&reserved_path, b"user-owned entry").unwrap();
    let note = fixture.root.join("independent.md");
    fs::write(&note, "# Independent note\n").unwrap();

    let worker = fixture.start().await;
    let mut status = worker.status();
    let settled = ready(&mut status, |_| disk_id(&note).is_some()).await;
    assert!(
        settled
            .conflicts
            .iter()
            .any(|issue| { issue.path == ".notarium/fields/schema.yaml" }),
        "{settled:?}"
    );
    assert_eq!(fs::read(&reserved_path).unwrap(), b"user-owned entry");

    fs::remove_file(reserved_path).unwrap();
    ready(&mut status, |status| status.conflicts.is_empty()).await;
    worker.shutdown().await.unwrap();
    fixture.runtime.shutdown().await.unwrap();
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn canonical_edit_is_published_when_the_existing_file_becomes_readable() {
    use notarium_core::ports::{ExternalObservation, ExternalObservationResult, ObservedContent};
    use std::os::unix::fs::PermissionsExt;

    let fixture = Fixture::open().await;
    let note = fixture.create("temporarily-blocked", 108).await;
    let file = fixture.root.join("temporarily-blocked.md");
    let worker = fixture.start().await;
    let mut status = worker.status();
    ready(&mut status, |_| disk_id(&file) == Some(note.clone())).await;
    let ctx = context(&fixture.scope);
    let before = fixture
        .store
        .read_vault_note(&ctx, &note)
        .await
        .unwrap()
        .unwrap();
    fs::set_permissions(&file, fs::Permissions::from_mode(0o000)).unwrap();
    if fs::read(&file).is_ok() {
        eprintln!("Skipping permission test: the process can read a chmod-000 file");
        fs::set_permissions(&file, fs::Permissions::from_mode(0o600)).unwrap();
        worker.shutdown().await.unwrap();
        fixture.runtime.shutdown().await.unwrap();
        return;
    }
    let body = "# Updated canonical note\n";
    let update = fixture
        .store
        .accept_external_observation(
            ctx,
            Mutation {
                identity: identity(&fixture.scope, 109),
                preconditions: Preconditions::default(),
                input: ExternalObservation {
                    note: note.clone(),
                    observed_digest: ContentDigest::from_bytes(
                        *blake3::hash(body.as_bytes()).as_bytes(),
                    ),
                    base_revision: before.note.revision,
                    disk_identity: ContentDigest::from_bytes([109; 32]),
                    content: ObservedContent::Carrier(body.into()),
                },
            },
        )
        .await
        .unwrap();
    let ExternalObservationResult::Committed(updated) = update else {
        panic!("expected a canonical edit");
    };
    ready(&mut status, |value| {
        value.cursor >= updated.receipt.seq()
            && value
                .conflicts
                .iter()
                .any(|issue| issue.path == "temporarily-blocked.md")
    })
    .await;
    fs::set_permissions(&file, fs::Permissions::from_mode(0o600)).unwrap();
    ready(&mut status, |value| {
        value.conflicts.is_empty()
            && fs::read_to_string(&file).is_ok_and(|text| text.contains(body))
    })
    .await;
    assert_eq!(disk_id(&file), Some(note));
    worker.shutdown().await.unwrap();
    fixture.runtime.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn restart_keeps_an_unlocated_shared_capture_and_continues_importing() {
    use notarium_vault::filesystem::VaultDir;

    let fixture = Fixture::open().await;
    let worker = fixture.start().await;
    ready(&mut worker.status(), |_| true).await;
    worker.shutdown().await.unwrap();
    let ctx = context(&fixture.scope);
    let binding = fixture.store.vault_binding(&ctx).await.unwrap().unwrap();
    let vault = fixture.roots.vault().unwrap();

    let old_parent = fixture.root.join("Drafts");
    let new_parent = fixture.root.join("drafts");
    fs::create_dir(&old_parent).unwrap();
    let target = Path::new("Drafts/note.md");
    let operation = ContentDigest::from_bytes([84; 32]);
    let slot = VaultDir::operation_slot(target, &operation.to_hex()).unwrap();
    let stamp = vault.stage(target, &slot, b"captured bytes").unwrap();
    let record = fixture
        .roots
        .data_root()
        .root()
        .join(format!("vault-notes-{}", binding.scope.space_id))
        .join(binding.generation.to_hex())
        .join(format!("{}.capture", operation.to_hex()));
    let file = fs::File::create(&record).unwrap();
    serde_json::to_writer(
        &file,
        &serde_json::json!({
            "operation": operation,
            "target": target,
            "slot": slot,
            "expected": stamp,
            "retained_at": fixture.root.join(&slot),
            "unlocated": false,
            "parked": false,
            "disposing": false,
            "owner": { "Note": NoteId::from_bytes([31; 16]) },
        }),
    )
    .unwrap();
    file.sync_all().unwrap();
    drop(file);
    let intermediate = fixture.root.join("renaming");
    fs::rename(old_parent, &intermediate).unwrap();
    fs::rename(&intermediate, &new_parent).unwrap();
    let note = fixture.root.join("independent.md");
    fs::write(&note, "# Independent note\n").unwrap();

    let worker = fixture.start().await;
    let status = ready(&mut worker.status(), |_| disk_id(&note).is_some()).await;
    assert!(
        status
            .conflicts
            .iter()
            .any(|issue| { issue.path == "Drafts/note.md" && issue.preserved_path.is_none() }),
        "{status:?}"
    );
    assert!(record.exists());
    assert_eq!(
        fs::read(new_parent.join(slot.file_name().unwrap())).unwrap(),
        b"captured bytes"
    );
    worker.shutdown().await.unwrap();
    fixture.runtime.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn restart_replaces_a_proven_unapplied_stage_with_the_current_revision() {
    use notarium_core::ports::{ExternalObservation, ExternalObservationResult, ObservedContent};
    use notarium_vault::filesystem::VaultDir;

    let fixture = Fixture::open().await;
    let id = fixture.create("staged", 81).await;
    let worker = fixture.start().await;
    let mut status = worker.status();
    let name = Path::new("staged.md");
    let path = fixture.root.join(name);
    ready(&mut status, |_| disk_id(&path) == Some(id.clone())).await;
    worker.shutdown().await.unwrap();

    let ctx = context(&fixture.scope);
    let before = fixture
        .store
        .read_vault_note(&ctx, &id)
        .await
        .unwrap()
        .unwrap();
    let hash = |body: &str| ContentDigest::from_bytes(*blake3::hash(body.as_bytes()).as_bytes());
    let apply = |base, body: &'static str, tag| {
        let ctx = ctx.clone();
        let id = id.clone();
        let store = fixture.store.clone();
        let command = identity(&fixture.scope, tag);
        async move {
            let result = store
                .accept_external_observation(
                    ctx,
                    Mutation {
                        identity: command,
                        preconditions: Preconditions::default(),
                        input: ExternalObservation {
                            note: id,
                            observed_digest: hash(body),
                            base_revision: base,
                            disk_identity: ContentDigest::from_bytes([tag; 32]),
                            content: ObservedContent::Carrier(body.into()),
                        },
                    },
                )
                .await
                .unwrap();
            let ExternalObservationResult::Committed(receipt) = result else {
                panic!("expected a new revision: {result:?}");
            };
            receipt.value.revision
        }
    };
    let staged_body = "# Superseded preparation\n";
    let revision = apply(before.note.revision, staged_body, 82).await;
    let projected = carrier::materialize(staged_body, DocClass::UserDoc, &id).unwrap();
    let binding = fixture.store.vault_binding(&ctx).await.unwrap().unwrap();
    let vault = fixture.roots.vault().unwrap();
    let expected = vault.read(name, 8192).unwrap().unwrap().stamp;
    let operation = ContentDigest::from_bytes([84; 32]);
    let slot = VaultDir::operation_slot(name, &operation.to_hex()).unwrap();
    let staged = vault.stage(name, &slot, projected.as_bytes()).unwrap();
    // Durable cut after staging and before the namespace operation.
    let intent = serde_json::json!({
        "scope": binding.scope,
        "generation": binding.generation,
        "id": operation,
        "target": name,
        "disposing": false,
        "action": { "Publish": {
            "desired": { "ancestors": [], "note": id, "revision": revision,
                "carrier_digest": hash(staged_body), "disk_digest": hash(&projected), "conversion_path": null },
            "purpose": "Note", "expected": expected, "staged": staged, "retire": null,
            "abandoned": false,
        }}
    });
    let record = fixture
        .roots
        .data_root()
        .root()
        .join(format!("vault-notes-{}", binding.scope.space_id))
        .join(binding.generation.to_hex())
        .join(format!("{}.intent", operation.to_hex()));
    let file = fs::File::create(&record).unwrap();
    serde_json::to_writer(&file, &intent).unwrap();
    file.sync_all().unwrap();
    drop(file);
    let latest = "# Current authorized revision\n";
    apply(revision, latest, 83).await;

    let worker = fixture.start().await;
    let mut status = worker.status();
    let target = carrier::materialize(latest, DocClass::UserDoc, &id).unwrap();
    ready(&mut status, |_| {
        fs::read_to_string(&path).is_ok_and(|bytes| bytes == target)
    })
    .await;
    assert!(!record.exists());
    assert!(!fixture.root.join(slot).exists());
    worker.shutdown().await.unwrap();
    fixture.runtime.shutdown().await.unwrap();
}

#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn restart_acknowledges_an_applied_conversion_before_publishing_the_new_head() {
    restart_conversion(false).await;
}

#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn restart_retries_conversion_after_an_interrupted_volume_probe() {
    restart_conversion(true).await;
}

#[cfg(target_os = "linux")]
async fn restart_conversion(interrupted_probe: bool) {
    use notarium_core::ports::{ExternalObservation, ExternalObservationResult, ObservedContent};
    use notarium_vault::filesystem::{Publication, PublishMode, VaultDir};

    const ARMOR: &str = include_str!("../../notarium-syntax/tests/fixtures/age-v1.asc");
    let fixture = Fixture::open().await;
    let old = fixture.create("old-name", 91).await;
    let worker = fixture.start().await;
    let mut status = worker.status();
    let name = Path::new("old-name.md");
    let path = fixture.root.join(name);
    ready(&mut status, |_| disk_id(&path) == Some(old.clone())).await;
    worker.shutdown().await.unwrap();

    let ctx = context(&fixture.scope);
    let old_revision = fixture
        .store
        .read_vault_note(&ctx, &old)
        .await
        .unwrap()
        .unwrap()
        .note
        .revision;
    let successor = NoteId::from_bytes([92; 16]);
    let encrypted = |title| {
        format!(
            "---\nclass: encrypted-note\n---\n# {title}\n\n\x60\x60\x60age\n{ARMOR}\x60\x60\x60\n"
        )
    };
    let first = encrypted("Conversion");
    let converted = fixture
        .store
        .mint_and_purge(
            ctx.clone(),
            Mutation {
                identity: identity(&fixture.scope, 92),
                preconditions: Preconditions {
                    revision: Some(old_revision.clone()),
                    ..Default::default()
                },
                input: MintAndPurge {
                    old_note: old,
                    expected_revision: old_revision,
                    new_note: successor.clone(),
                    new_slug: Some("requested-name".into()),
                    encrypted_carrier: first.clone(),
                },
            },
        )
        .await
        .unwrap();
    let binding = fixture.store.vault_binding(&ctx).await.unwrap().unwrap();
    let vault = fixture.roots.vault().unwrap();
    let expected = vault.read(name, 8192).unwrap().unwrap().stamp;
    let bytes = carrier::materialize(&first, DocClass::EncryptedNote, &successor).unwrap();
    let operation = ContentDigest::from_bytes([93; 32]);
    let slot = VaultDir::operation_slot(name, &operation.to_hex()).unwrap();
    let staged = vault.stage(name, &slot, bytes.as_bytes()).unwrap();
    let digest = |body: &str| ContentDigest::from_bytes(*blake3::hash(body.as_bytes()).as_bytes());
    let revision = converted.value.new_note.revision;
    let intent = serde_json::json!({
        "scope": binding.scope,
        "generation": binding.generation,
        "id": operation,
        "target": name,
        "disposing": false,
        "action": { "Publish": {
            "desired": { "ancestors": [], "note": successor, "revision": revision,
                "carrier_digest": digest(&first), "disk_digest": digest(&bytes),
                "conversion_path": "requested-name.md" },
            "purpose": "Conversion", "expected": expected, "staged": staged,
            "retire": null, "abandoned": false,
        }}
    });
    let record = fixture
        .roots
        .data_root()
        .root()
        .join(format!("vault-notes-{}", binding.scope.space_id))
        .join(binding.generation.to_hex())
        .join(format!("{}.intent", operation.to_hex()));
    let file = fs::File::create(&record).unwrap();
    serde_json::to_writer(&file, &intent).unwrap();
    file.sync_all().unwrap();
    drop(file);
    if interrupted_probe {
        // The process stopped after creating the first private probe file,
        // with the ciphertext staged and the original name still untouched.
        vault.probe_conversion(name).unwrap();
        let probe = fixture
            .roots
            .data_root()
            .root()
            .join("vault-recovery/.probe");
        fs::write(probe.join(slot.file_name().unwrap()), b"").unwrap();
        let worker = fixture.start().await;
        let state = ready(&mut worker.status(), |_| true).await;
        assert_eq!(fs::read_to_string(&path).unwrap(), bytes, "{state:?}");
        assert_eq!(state.cursor, converted.receipt.seq());
        assert!(state.conflicts.is_empty(), "{state:?}");
        assert!(!record.exists() && !fixture.root.join(slot).exists());
        assert!(
            fixture
                .store
                .vault_handoffs_page(&ctx, &binding, None, 256)
                .await
                .unwrap()
                .is_empty()
        );
        worker.shutdown().await.unwrap();
        fixture.runtime.shutdown().await.unwrap();
        return;
    }
    let published = vault
        .publish(
            name,
            &slot,
            Some(&expected),
            &staged,
            PublishMode::Conversion,
        )
        .unwrap();
    let Publication::Applied {
        displaced: Some(capture),
        ..
    } = published
    else {
        panic!("the fixture must stop after the filesystem exchange");
    };
    assert_eq!(disk_id(&path), Some(successor.clone()));

    let latest = encrypted("Current head");
    let update = fixture
        .store
        .accept_external_observation(
            ctx.clone(),
            Mutation {
                identity: identity(&fixture.scope, 94),
                preconditions: Preconditions::default(),
                input: ExternalObservation {
                    note: successor.clone(),
                    observed_digest: digest(&latest),
                    base_revision: revision,
                    disk_identity: operation,
                    content: ObservedContent::Carrier(latest.clone()),
                },
            },
        )
        .await
        .unwrap();
    let ExternalObservationResult::Committed(update) = update else {
        panic!("the fixture must advance the encrypted head before recovery");
    };

    let worker = fixture.start().await;
    let mut status = worker.status();
    let target = carrier::materialize(&latest, DocClass::EncryptedNote, &successor).unwrap();
    let settled = ready(&mut status, |_| {
        fs::read_to_string(&path).is_ok_and(|bytes| bytes == target)
    })
    .await;
    assert!(settled.conflicts.is_empty(), "{settled:?}");
    assert!(!fixture.root.join("requested-name.md").exists());
    assert!(!record.exists());
    assert!(!fixture.root.join(capture.path).exists());
    assert!(
        fixture
            .store
            .vault_handoffs_page(&ctx, &binding, None, 256)
            .await
            .unwrap()
            .is_empty()
    );
    let actual = fixture
        .store
        .vault_observation_for(&ctx, &binding, &successor)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(actual.revision, update.value.revision);
    worker.shutdown().await.unwrap();
    fixture.runtime.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn diverged_ciphertext_keeps_both_complete_carriers() {
    reconcile_diverged_ciphertext(CopyName::Free).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn offline_move_of_diverged_ciphertext_preserves_both_versions_across_restart() {
    reconcile_diverged_ciphertext(CopyName::MovedOffline).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn freeing_only_the_ciphertext_copy_name_resumes_an_offline_move() {
    reconcile_diverged_ciphertext(CopyName::MovedBlocked { alias: false }).await;
}

#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn freeing_a_case_alias_of_the_ciphertext_copy_resumes_an_offline_move() {
    reconcile_diverged_ciphertext(CopyName::MovedBlocked { alias: true }).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_new_canonical_revision_retries_a_blocked_ciphertext_move() {
    reconcile_diverged_ciphertext(CopyName::MovedNewRevision).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn canonical_rename_resumes_a_blocked_ciphertext_copy() {
    reconcile_diverged_ciphertext(CopyName::Renamed { moved: false }).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn canonical_rename_resumes_a_blocked_ciphertext_move() {
    reconcile_diverged_ciphertext(CopyName::Renamed { moved: true }).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn restoring_the_base_ciphertext_cancels_a_blocked_copy() {
    reconcile_diverged_ciphertext(CopyName::RestoredBase { replace: false }).await;
    reconcile_diverged_ciphertext(CopyName::RestoredBase { replace: true }).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn releasing_a_copy_after_an_offline_canonical_rename_keeps_one_ciphertext_owner() {
    reconcile_diverged_ciphertext(CopyName::MovedRenameOffline).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn atomic_save_of_identical_ciphertext_does_not_create_a_copy() {
    for strip_id in [false, true] {
        reconcile_diverged_ciphertext(CopyName::IdenticalSave { strip_id }).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn returning_ciphertext_offline_clears_the_previous_move_conflict() {
    reconcile_diverged_ciphertext(CopyName::MovedBack).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ciphertext_copy_stays_visible_across_a_new_canonical_revision_and_restart() {
    reconcile_diverged_ciphertext(CopyName::NewRevision).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reverting_to_the_canonical_ciphertext_clears_a_blocked_copy() {
    reconcile_diverged_ciphertext(CopyName::Reverted).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_blocked_ciphertext_copy_retries_the_latest_external_save() {
    reconcile_diverged_ciphertext(CopyName::FreedOffline).await;
    reconcile_diverged_ciphertext(CopyName::FreedLive).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_blocked_ciphertext_copy_cannot_hold_the_purged_name() {
    for reuse in [false, true] {
        reconcile_diverged_ciphertext(CopyName::Purged { reuse }).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_disputed_ciphertext_slot_stays_visible_after_the_conflict_copy() {
    reconcile_diverged_ciphertext(CopyName::DisputedStage).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn removing_a_completed_ciphertext_copy_clears_its_diagnostic() {
    for replace_parent in [true, false] {
        reconcile_diverged_ciphertext(CopyName::RemoveCopy { replace_parent }).await;
    }
}

#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn polling_clears_the_diagnostic_when_only_the_ciphertext_copy_is_removed() {
    reconcile_diverged_ciphertext(CopyName::PollRemoval).await;
}

fn stage_note(
    fixture: &Fixture,
    binding: &notarium_canonical::vault::VaultBinding,
    target: &Path,
    head: &notarium_canonical::vault::VaultNote,
    expected: Option<&notarium_vault::filesystem::FileStamp>,
    retire: Option<(&Path, &notarium_vault::filesystem::FileStamp)>,
) -> (PathBuf, PathBuf, notarium_vault::filesystem::FileStamp) {
    use notarium_vault::filesystem::VaultDir;
    let vault = fixture.roots.vault().unwrap();
    let note = &head.note.note;
    let bytes = carrier::materialize(&head.carrier, head.class, note).unwrap();
    let operation = ContentDigest::from_bytes([115; 32]);
    let slot = VaultDir::operation_slot(target, &operation.to_hex()).unwrap();
    let staged = vault.stage(target, &slot, bytes.as_bytes()).unwrap();
    let record = fixture
        .roots
        .data_root()
        .root()
        .join(format!("vault-notes-{}", binding.scope.space_id))
        .join(binding.generation.to_hex())
        .join(format!("{}.intent", operation.to_hex()));
    let intent = serde_json::json!({
        "scope": binding.scope, "generation": binding.generation, "id": operation, "target": target,
        "disposing": false,
        "action": { "Publish": {
            "desired": { "ancestors": [], "note": note, "revision": head.note.revision,
                "carrier_digest": head.carrier_digest, "disk_digest": staged.digest, "conversion_path": null },
            "purpose": "Note", "expected": expected, "staged": staged,
            "retire": retire, "abandoned": false,
        }}
    });
    fs::write(&record, serde_json::to_vec(&intent).unwrap()).unwrap();
    (record, slot, staged)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rename_seed_recognizes_the_same_ciphertext_saved_without_a_projected_id() {
    for save_base in [false, true] {
        reconcile_diverged_ciphertext(CopyName::SaveDuringRename { save_base }).await;
    }
}

enum CopyName {
    SaveDuringRename {
        save_base: bool,
    },
    #[cfg(target_os = "linux")]
    PollRemoval,
    RemoveCopy {
        replace_parent: bool,
    },
    DisputedStage,
    Free,
    MovedOffline,
    MovedBlocked {
        alias: bool,
    },
    MovedNewRevision,
    MovedRenameOffline,
    IdenticalSave {
        strip_id: bool,
    },
    MovedBack,
    NewRevision,
    Renamed {
        moved: bool,
    },
    RestoredBase {
        replace: bool,
    },
    Reverted,
    FreedOffline,
    FreedLive,
    Purged {
        reuse: bool,
    },
}

async fn reconcile_diverged_ciphertext(name: CopyName) {
    use notarium_core::ids::RevisionId;
    use notarium_core::ports::{ExternalObservation, ExternalObservationResult, ObservedContent};
    use notarium_vault::ConflictReason;
    const FIRST_ARMOR: &str = include_str!("../../notarium-syntax/tests/fixtures/age-v1.asc");
    const OTHER_ARMOR: &str = include_str!("fixtures/offline-conflict.asc");
    fn encrypted(title: &str, armor: &str) -> String {
        format!(
            "---\nclass: encrypted-note\n---\n# {title}\n\n\x60\x60\x60age\n{armor}\x60\x60\x60\n"
        )
    }

    let fixture = Fixture::open().await;
    let note = NoteId::from_bytes([72; 16]);
    let (parent, directory) = if matches!(
        name,
        CopyName::RemoveCopy {
            replace_parent: true
        }
    ) {
        (
            Some(material_cases::create_project(&fixture).await.0),
            fixture.root.join("project"),
        )
    } else {
        (None, fixture.root.clone())
    };
    let initial = fixture
        .store
        .create_note(
            context(&fixture.scope),
            Mutation {
                identity: identity(&fixture.scope, 72),
                preconditions: Preconditions::default(),
                input: CreateNote {
                    folder_page: false,
                    note: note.clone(),
                    parent,
                    slug: "cipher".into(),
                    class: DocClass::EncryptedNote,
                    carrier: encrypted("Base", FIRST_ARMOR),
                },
            },
        )
        .await
        .unwrap();
    let supervisor = fixture.start().await;
    let mut status = supervisor.status();
    let main = directory.join("cipher.md");
    ready(&mut status, |_| disk_id(&main) == Some(note.clone())).await;
    supervisor.shutdown().await.unwrap();

    let read_main = || {
        fixture
            .roots
            .vault()
            .unwrap()
            .read(Path::new("cipher.md"), 8192)
            .unwrap()
            .unwrap()
    };
    let base = matches!(name, CopyName::RestoredBase { .. }).then(read_main);
    let mut from_disk = carrier::materialize(
        &encrypted("Disk edition", OTHER_ARMOR),
        DocClass::EncryptedNote,
        &note,
    )
    .unwrap();
    if let CopyName::IdenticalSave { strip_id } = name {
        let replacement = directory.with_file_name("identical.md");
        if strip_id {
            fs::write(&replacement, encrypted("Base", FIRST_ARMOR)).unwrap();
        } else {
            fs::copy(&main, &replacement).unwrap();
        }
        fs::rename(replacement, &main).unwrap();
    } else if !matches!(name, CopyName::SaveDuringRename { .. }) {
        fs::write(&main, &from_disk).unwrap();
    }
    let from_canonical = encrypted("Canonical edition", FIRST_ARMOR);
    let advance = async |base_revision: RevisionId, source: &str, tag| {
        let result = fixture
            .store
            .accept_external_observation(
                context(&fixture.scope),
                Mutation {
                    identity: identity(&fixture.scope, tag),
                    preconditions: Preconditions {
                        revision: Some(base_revision.clone()),
                        ..Default::default()
                    },
                    input: ExternalObservation {
                        note: note.clone(),
                        observed_digest: notarium_syntax::content_digest(source),
                        base_revision,
                        disk_identity: ContentDigest::from_bytes([tag; 32]),
                        content: ObservedContent::Carrier(source.into()),
                    },
                },
            )
            .await
            .unwrap();
        let ExternalObservationResult::Committed(committed) = result else {
            panic!("expected a separate canonical revision: {result:?}");
        };
        committed
    };
    let committed = advance(initial.value.revision, &from_canonical, 73).await;
    if let CopyName::SaveDuringRename { save_base } = name {
        let through = fixture.rename(&note, "renamed", 74).await;
        let gate = Arc::new(room_cases::PauseFirstPin::default());
        let worker = fixture.start_with_collaboration(Some(gate.clone())).await;
        // Inventory has finished. The seed has the new head, but has not read
        // the old filename yet. The editor saves the base or head without its ID.
        gate.wait().await;
        if save_base {
            fs::write(&main, encrypted("Base", FIRST_ARMOR)).unwrap();
        } else {
            fs::write(&main, &from_canonical).unwrap();
        }
        gate.release();
        let target = directory.join("renamed.md");
        let settled = ready(&mut worker.status(), |status| status.cursor >= through).await;
        assert!(settled.conflicts.is_empty(), "{settled:?}");
        assert_eq!(disk_id(&target), Some(note));
        assert!(
            fs::read_to_string(&target)
                .unwrap()
                .contains("Canonical edition")
        );
        assert_eq!(fs::read_dir(&directory).unwrap().count(), 1);
        worker.shutdown().await.unwrap();
        fixture.runtime.shutdown().await.unwrap();
        return;
    }
    let mut conflict = directory.join(
        carrier::conflict_filename("cipher", &committed.value.revision)
            .unwrap()
            .as_str(),
    );
    let mut projected =
        carrier::materialize(&from_canonical, DocClass::EncryptedNote, &note).unwrap();
    if matches!(name, CopyName::IdenticalSave { .. }) {
        let worker = fixture.start().await;
        let settled = ready(&mut worker.status(), |_| true).await;
        assert!(settled.conflicts.is_empty(), "{settled:?}");
        assert_eq!(settled.cursor, committed.receipt.seq());
        assert_eq!(fs::read_to_string(&main).unwrap(), projected);
        assert_eq!(fs::read_dir(&directory).unwrap().count(), 1);
        worker.shutdown().await.unwrap();
        fixture.runtime.shutdown().await.unwrap();
        return;
    }
    if matches!(
        name,
        CopyName::MovedOffline
            | CopyName::MovedBlocked { .. }
            | CopyName::MovedNewRevision
            | CopyName::MovedRenameOffline
            | CopyName::MovedBack
    ) {
        let moved = directory.join("moved.md");
        fs::rename(&main, &moved).unwrap();
        let mut seq = committed.receipt.seq();
        let published = if matches!(name, CopyName::MovedRenameOffline) {
            seq = fixture.rename(&note, "renamed", 74).await;
            let current = fixture
                .store
                .read_vault_note(&context(&fixture.scope), &note)
                .await
                .unwrap()
                .unwrap();
            conflict = directory.join(
                carrier::conflict_filename("cipher", &current.note.revision)
                    .unwrap()
                    .as_str(),
            );
            directory.join("renamed.md")
        } else {
            main.clone()
        };
        let blocked = !matches!(name, CopyName::MovedOffline);
        let blocker = if matches!(name, CopyName::MovedBlocked { alias: true }) {
            conflict.with_extension("MD")
        } else {
            conflict.clone()
        };
        if blocked {
            fs::write(&blocker, "Someone else's file").unwrap();
        }
        for launch in 0..2 {
            let worker = fixture.start().await;
            let mut status = worker.status();
            let mut settled = ready(&mut status, |_| true).await;
            if blocked && launch == 0 {
                assert!(settled.conflicts.iter().any(|issue| {
                    issue.reason == ConflictReason::NameCollision
                        && issue.preserved_path.as_deref() == conflict.strip_prefix(&directory).ok()
                }));
                assert_eq!(fs::read_to_string(&moved).unwrap(), from_disk);
                assert_eq!(fs::read_to_string(&blocker).unwrap(), "Someone else's file");
                assert!(!main.exists());
                if matches!(name, CopyName::MovedBack) {
                    worker.shutdown().await.unwrap();
                    fs::rename(&moved, &main).unwrap();
                    fs::remove_file(&blocker).unwrap();
                    continue;
                }
                if matches!(name, CopyName::MovedNewRevision) {
                    // Only the canonical feed changes. The first copy name stays occupied.
                    let next = encrypted("Later canonical edition", FIRST_ARMOR);
                    let updated = advance(committed.value.revision.clone(), &next, 74).await;
                    seq = updated.receipt.seq();
                    projected =
                        carrier::materialize(&next, DocClass::EncryptedNote, &note).unwrap();
                    conflict = directory.join(
                        carrier::conflict_filename("cipher", &updated.value.revision)
                            .unwrap()
                            .as_str(),
                    );
                    assert_ne!(conflict, blocker);
                } else {
                    fs::remove_file(&blocker).unwrap();
                }
                settled = tokio::time::timeout(
                    Duration::from_secs(8),
                    ready(&mut status, |state| {
                        state.cursor == seq
                            && conflict.exists()
                            && published.exists()
                            && state
                                .conflicts
                                .iter()
                                .any(|issue| issue.reason == ConflictReason::CiphertextConflict)
                    }),
                )
                .await
                .expect("the available copy name should resume the moved save");
            }
            assert_eq!(settled.cursor, seq);
            assert_eq!(settled.conflicts.len(), 1, "{settled:?}");
            let issue = &settled.conflicts[0];
            assert_eq!(issue.reason, ConflictReason::CiphertextConflict);
            assert_eq!(issue.path, "cipher.md");
            assert_eq!(
                issue.preserved_path.as_deref(),
                conflict.strip_prefix(&directory).ok()
            );
            assert_eq!(fs::read_to_string(&published).unwrap(), projected);
            assert_eq!(fs::read_to_string(&conflict).unwrap(), from_disk);
            assert!(!moved.exists());
            if matches!(name, CopyName::MovedNewRevision) {
                assert_eq!(fs::read_to_string(&blocker).unwrap(), "Someone else's file");
                assert_eq!(fs::read_dir(&directory).unwrap().count(), 3);
            } else {
                assert_eq!(fs::read_dir(&directory).unwrap().count(), 2);
            }
            if matches!(name, CopyName::MovedBack) {
                fs::remove_file(&conflict).unwrap();
                let cleared = tokio::time::timeout(
                    Duration::from_secs(8),
                    ready(&mut status, |state| state.conflicts.is_empty()),
                )
                .await
                .expect("removing the copy should leave no conflict at either name");
                assert_eq!(cleared.cursor, seq);
                assert_eq!(fs::read_to_string(&main).unwrap(), projected);
                assert!(!moved.exists() && !conflict.exists());
            }
            worker.shutdown().await.unwrap();
        }
        fixture.runtime.shutdown().await.unwrap();
        return;
    }
    if matches!(name, CopyName::DisputedStage) {
        // The operation has an exact staged stamp, but the slot now holds
        // a third version. Keep its location visible through the retry.
        let ctx = context(&fixture.scope);
        let binding = fixture.store.vault_binding(&ctx).await.unwrap().unwrap();
        let head = fixture
            .store
            .read_vault_note(&ctx, &note)
            .await
            .unwrap()
            .unwrap();
        let target = Path::new("cipher.md");
        let vault = fixture.roots.vault().unwrap();
        let expected = vault.read(target, 8192).unwrap().unwrap().stamp;
        let (_, slot, _) = stage_note(&fixture, &binding, target, &head, Some(&expected), None);
        let latest = encrypted("Late save", OTHER_ARMOR);
        fs::write(fixture.root.join(&slot), &latest).unwrap();
        let worker = fixture.start().await;
        let settled = ready(&mut worker.status(), |_| true).await;
        assert_eq!(fs::read_to_string(&conflict).unwrap(), from_disk);
        assert_eq!(
            fs::read_to_string(fixture.root.join(&slot)).unwrap(),
            latest
        );
        assert!(
            settled
                .conflicts
                .iter()
                .any(|issue| issue.path == "cipher.md"
                    && issue.reason == ConflictReason::ChangedWhilePublishing
                    && issue.preserved_path.as_ref() == Some(&slot)),
            "{settled:?}"
        );
        worker.shutdown().await.unwrap();
        fixture.runtime.shutdown().await.unwrap();
        return;
    }
    if matches!(
        name,
        CopyName::FreedOffline
            | CopyName::FreedLive
            | CopyName::Reverted
            | CopyName::Purged { .. }
            | CopyName::Renamed { .. }
            | CopyName::RestoredBase { .. }
    ) {
        let moved = directory.join("moved.md");
        let input = if matches!(name, CopyName::Renamed { moved: true }) {
            fs::rename(&main, &moved).unwrap();
            &moved
        } else {
            &main
        };
        fs::write(&conflict, "Someone else's file").unwrap();
        let worker = fixture.start().await;
        let mut status = worker.status();
        let blocked = ready(&mut status, |_| true).await;
        assert_eq!(blocked.cursor, committed.receipt.seq());
        assert!(blocked.conflicts.iter().any(|issue| {
            issue.reason == ConflictReason::NameCollision
                && issue.preserved_path.as_deref() == conflict.strip_prefix(&directory).ok()
        }));
        assert_eq!(
            fs::read_to_string(&conflict).unwrap(),
            "Someone else's file"
        );
        assert_eq!(fs::read_to_string(input).unwrap(), from_disk);
        if matches!(
            name,
            CopyName::Renamed { .. } | CopyName::RestoredBase { .. }
        ) {
            // Keep the foreign file in place. Only the canonical rename or
            // the editor's undo should wake the stalled publication.
            let (slug, seq) = if let Some(base) = base {
                assert_eq!(read_main().stamp.identity, base.stamp.identity);
                if matches!(name, CopyName::RestoredBase { replace: true }) {
                    let replacement = directory.with_file_name("undo.md");
                    fs::write(&replacement, base.bytes).unwrap();
                    fs::rename(replacement, &main).unwrap();
                } else {
                    fs::write(&main, base.bytes).unwrap();
                }
                ("cipher", committed.receipt.seq())
            } else {
                ("renamed", fixture.rename(&note, "renamed", 74).await)
            };
            let relative = format!("{slug}.md");
            let published = directory.join(&relative);
            tokio::time::timeout(
                Duration::from_secs(8),
                ready(&mut status, |state| {
                    state.cursor >= seq
                        && fs::read_to_string(&published).is_ok_and(|text| text == projected)
                }),
            )
            .await
            .expect("the current ciphertext should publish without freeing the old copy name");
            wait_for_quiet(&mut status).await;
            let settled = status.borrow().clone();
            assert_eq!(settled.cursor, seq, "{settled:?}");
            assert_eq!(fs::read_to_string(&published).unwrap(), projected);
            assert_eq!(
                fs::read_to_string(&conflict).unwrap(),
                "Someone else's file"
            );
            assert!(!moved.exists());
            if matches!(name, CopyName::Renamed { .. }) {
                assert!(!main.exists());
                let [issue] = settled.conflicts.as_slice() else {
                    panic!("expected only the preserved ciphertext: {settled:?}");
                };
                assert_eq!(issue.reason, ConflictReason::CiphertextConflict);
                let copy = directory.join(issue.preserved_path.as_ref().unwrap());
                assert_eq!(copy.parent(), Some(directory.as_path()));
                assert_eq!(fs::read_to_string(copy).unwrap(), from_disk);
                assert_eq!(fs::read_dir(&directory).unwrap().count(), 3);
            } else {
                assert!(settled.conflicts.is_empty(), "{settled:?}");
                assert_eq!(fs::read_dir(&directory).unwrap().count(), 2);
            }
            let ctx = context(&fixture.scope);
            let binding = fixture.store.vault_binding(&ctx).await.unwrap().unwrap();
            assert_eq!(binding.cursor, seq);
            let observed = fixture
                .store
                .vault_observation_for(&ctx, &binding, &note)
                .await
                .unwrap()
                .unwrap();
            let head = fixture
                .store
                .read_vault_note(&ctx, &note)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(head.slug, slug);
            assert_eq!(head.carrier, from_canonical);
            assert_eq!(observed.path.relative, relative);
            assert_eq!(observed.revision, head.note.revision);
            assert_eq!(
                observed.file.digest,
                notarium_syntax::content_digest(&projected)
            );
            worker.shutdown().await.unwrap();
            fixture.runtime.shutdown().await.unwrap();
            return;
        }
        worker.shutdown().await.unwrap();
        if matches!(name, CopyName::Reverted) {
            fs::write(&main, &projected).unwrap();
            fs::remove_file(&conflict).unwrap();
            let worker = fixture.start().await;
            let settled = ready(&mut worker.status(), |_| true).await;
            assert!(settled.conflicts.is_empty(), "{settled:?}");
            assert_eq!(settled.cursor, committed.receipt.seq());
            assert_eq!(fs::read_to_string(&main).unwrap(), projected);
            assert!(!conflict.exists());
            worker.shutdown().await.unwrap();
            fixture.runtime.shutdown().await.unwrap();
            return;
        }
        if let CopyName::Purged { reuse } = name {
            fs::remove_file(&main).unwrap();
            fs::remove_file(&conflict).unwrap();
            let ctx = context(&fixture.scope);
            fixture
                .store
                .delete_note(
                    ctx.clone(),
                    Mutation {
                        identity: identity(&fixture.scope, 74),
                        preconditions: Preconditions::default(),
                        input: DeleteNote {
                            note,
                            disposition: DeleteDisposition::Purge,
                        },
                    },
                )
                .await
                .unwrap();
            let successor = if reuse {
                Some(fixture.create("cipher", 75).await)
            } else {
                None
            };
            let worker = fixture.start().await;
            let settled = ready(&mut worker.status(), |_| true).await;
            let binding = fixture.store.vault_binding(&ctx).await.unwrap().unwrap();
            assert!(
                fixture
                    .store
                    .vault_handoffs_page(&ctx, &binding, None, 256)
                    .await
                    .unwrap()
                    .is_empty(),
                "{settled:?}"
            );
            assert!(settled.conflicts.is_empty(), "{settled:?}");
            assert_eq!(main.exists(), reuse);
            assert_eq!(disk_id(&main), successor);
            assert!(!conflict.exists());
            worker.shutdown().await.unwrap();
            fixture.runtime.shutdown().await.unwrap();
            return;
        }
        from_disk = from_disk.replace("Disk edition", "Latest disk edition");
        fs::write(&main, &from_disk).unwrap();
        if matches!(name, CopyName::FreedOffline) {
            fs::remove_file(&conflict).unwrap();
        }
    }

    #[cfg(target_os = "linux")]
    let blocked = if matches!(name, CopyName::PollRemoval) {
        let Some(blocked) = block_native_watch(&fixture) else {
            fixture.runtime.shutdown().await.unwrap();
            return;
        };
        Some(blocked)
    } else {
        None
    };
    let supervisor = fixture.start().await;
    let mut status = supervisor.status();
    if matches!(name, CopyName::FreedLive) {
        ready(&mut status, |_| true).await;
        assert_eq!(
            fs::read_to_string(&conflict).unwrap(),
            "Someone else's file"
        );
        fs::remove_file(&conflict).unwrap();
        tokio::time::timeout(
            Duration::from_secs(8),
            ready(&mut status, |_| conflict.exists()),
        )
        .await
        .expect("freeing the conflict name should retry publication");
    }
    let settled = ready(&mut status, |_| true).await;
    assert!(
        settled
            .conflicts
            .iter()
            .any(|issue| issue.reason == ConflictReason::CiphertextConflict),
        "{settled:?}"
    );
    assert_eq!(fs::read_to_string(&conflict).unwrap(), from_disk);
    assert_eq!(fs::read_to_string(&main).unwrap(), projected);
    if matches!(name, CopyName::NewRevision) {
        let next = encrypted("Later canonical edition", FIRST_ARMOR);
        let updated = advance(committed.value.revision, &next, 74).await;
        let expected = carrier::materialize(&next, DocClass::EncryptedNote, &note).unwrap();
        let check_copy = |state: &VaultStatus| {
            let [issue] = state.conflicts.as_slice() else {
                panic!("expected the original ciphertext conflict: {state:?}");
            };
            assert_eq!(issue.reason, ConflictReason::CiphertextConflict);
            assert_eq!(issue.path, "cipher.md");
            assert_eq!(
                issue.preserved_path.as_deref(),
                conflict.strip_prefix(&directory).ok()
            );
            assert_eq!(state.cursor, updated.receipt.seq());
            assert_eq!(fs::read_to_string(&main).unwrap(), expected);
            assert_eq!(fs::read_to_string(&conflict).unwrap(), from_disk);
            assert_eq!(fs::read_dir(&directory).unwrap().count(), 2);
        };
        check_copy(&ready(&mut status, |state| state.cursor == updated.receipt.seq()).await);
        supervisor.shutdown().await.unwrap();
        let worker = fixture.start().await;
        let mut status = worker.status();
        check_copy(&ready(&mut status, |_| true).await);
        fs::remove_file(&conflict).unwrap();
        let cleared = tokio::time::timeout(
            Duration::from_secs(8),
            ready(&mut status, |state| state.conflicts.is_empty()),
        )
        .await
        .expect("removing the original copy should clear its diagnostic");
        assert_eq!(cleared.cursor, updated.receipt.seq());
        assert_eq!(fs::read_to_string(&main).unwrap(), expected);
        assert!(!conflict.exists());
        worker.shutdown().await.unwrap();
        fixture.runtime.shutdown().await.unwrap();
        return;
    }
    #[cfg(target_os = "linux")]
    if let Some(blocked) = blocked {
        use std::os::unix::fs::PermissionsExt;
        fs::remove_file(&conflict).unwrap();
        let cleared = tokio::time::timeout(
            Duration::from_secs(8),
            ready(&mut status, |state| {
                !state
                    .conflicts
                    .iter()
                    .any(|issue| issue.path == "cipher.md")
            }),
        )
        .await;
        supervisor.shutdown().await.unwrap();
        fs::set_permissions(blocked, fs::Permissions::from_mode(0o700)).unwrap();
        assert_eq!(
            cleared.expect("stale copy diagnostic").cursor,
            settled.cursor
        );
        assert!(!conflict.exists());
        assert_eq!(disk_id(&main), Some(note));
        fixture.runtime.shutdown().await.unwrap();
        return;
    }
    if let CopyName::RemoveCopy { replace_parent } = name {
        supervisor.shutdown().await.unwrap();
        fs::remove_file(&main).unwrap();
        fs::remove_file(&conflict).unwrap();
        if replace_parent {
            fs::remove_dir(&directory).unwrap();
            fs::write(&directory, "external").unwrap();
        }
        let ctx = context(&fixture.scope);
        fixture
            .store
            .delete_note(
                ctx.clone(),
                Mutation {
                    identity: identity(&fixture.scope, 74),
                    preconditions: Preconditions::default(),
                    input: DeleteNote {
                        note,
                        disposition: DeleteDisposition::Purge,
                    },
                },
            )
            .await
            .unwrap();
        let worker = fixture.start().await;
        let state = ready(&mut worker.status(), |_| true).await;
        assert!(state.conflicts.is_empty(), "{state:?}");
        let binding = fixture.store.vault_binding(&ctx).await.unwrap().unwrap();
        assert!(
            fixture
                .store
                .vault_handoffs_page(&ctx, &binding, None, 256)
                .await
                .unwrap()
                .is_empty()
        );
        assert!(!main.exists() && !conflict.exists());
        if replace_parent {
            assert_eq!(fs::read_to_string(&directory).unwrap(), "external");
        }
        worker.shutdown().await.unwrap();
        fixture.runtime.shutdown().await.unwrap();
        return;
    }
    let invalid = fixture.root.join("invalid.md");
    let before = fixture
        .store
        .vault_head(&context(&fixture.scope))
        .await
        .unwrap();
    fs::write(&invalid, encrypted("Invalid", "not valid age\n")).unwrap();
    ready(&mut status, |state| {
        state.conflicts.iter().any(|issue| {
            issue.path == "invalid.md"
                && issue.reason == notarium_vault::ConflictReason::InvalidCarrier
        })
    })
    .await;
    assert_eq!(
        fixture
            .store
            .vault_head(&context(&fixture.scope))
            .await
            .unwrap(),
        before
    );
    let directories = status.borrow().work.enumerated_directories;
    supervisor.reconcile().await.unwrap();
    ready(&mut status, |state| {
        state.work.enumerated_directories > directories
    })
    .await;
    assert_eq!(fs::read_to_string(&conflict).unwrap(), from_disk);
    assert_eq!(fs::read_dir(&fixture.root).unwrap().count(), 3);
    supervisor.shutdown().await.unwrap();
    fixture.runtime.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn live_room_keeps_the_filename_until_its_pin_is_released() {
    use std::sync::atomic::{AtomicBool, Ordering};

    use notarium_core::ports::{
        FilenamePin, InterceptedMutation, InterceptionResult, LiveCollabInterceptor, PortFuture,
        RollbackReservation,
    };

    struct Room(AtomicBool);
    impl LiveCollabInterceptor for Room {
        fn filename_pin(&self, _ctx: SpaceContext, note: NoteId) -> PortFuture<'_, FilenamePin> {
            Box::pin(async move {
                Ok(if self.0.load(Ordering::Acquire) {
                    FilenamePin::Pinned {
                        note,
                        filename: "pinned".into(),
                        lease: LeaseEpoch::new(1).unwrap(),
                    }
                } else {
                    FilenamePin::Unpinned
                })
            })
        }

        fn intercept(&self, _request: InterceptedMutation) -> PortFuture<'_, InterceptionResult> {
            panic!("the fixture only supplies a filename pin to the vault")
        }

        fn reserve_rollback(
            &self,
            _ctx: SpaceContext,
            _note: NoteId,
            _identity: CommandIdentity,
        ) -> PortFuture<'_, RollbackReservation> {
            panic!("the fixture does not issue rollback")
        }
    }

    let fixture = Fixture::open().await;
    let note = fixture.create("pinned", 51).await;
    let room = Arc::new(Room(AtomicBool::new(true)));
    let worker = fixture.start_with_collaboration(Some(room.clone())).await;
    let mut status = worker.status();
    let old = fixture.root.join("pinned.md");
    let new = fixture.root.join("after-pin.md");
    ready(&mut status, |_| disk_id(&old) == Some(note.clone())).await;

    let cursor = fixture.rename(&note, "after-pin", 52).await;
    ready(&mut status, |state| state.cursor >= cursor).await;
    assert_eq!(disk_id(&old), Some(note.clone()));
    assert!(!new.exists());

    // A held pin should only poll the room. Sample separate idle ticks.
    let hashes = ready(&mut status, |_| true).await.work.hashed_files;
    wait_for_quiet(&mut status).await;
    assert_eq!(status.borrow().work.hashed_files, hashes);

    room.0.store(false, Ordering::Release);
    ready(&mut status, |_| {
        disk_id(&new) == Some(note.clone()) && !old.exists()
    })
    .await;
    worker.shutdown().await.unwrap();
    fixture.runtime.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn live_room_and_disk_edits_converge_on_the_same_file() {
    room_and_disk_edits(false).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn saving_before_room_merge_publication_preserves_both_versions_after_restart() {
    room_and_disk_edits(true).await;
}

async fn room_and_disk_edits(save_before_publication: bool) {
    use notarium_canonical::{OpenCollabSession, RoomCommandSettlement};
    use notarium_core::ports::{
        FilenamePin, InterceptedMutation, InterceptedOutcome, InterceptedPayload,
        InterceptionResult, LiveCollabInterceptor, PortFuture, RollbackReservation,
    };

    struct Room {
        store: CanonicalStore,
        settlement: RoomCommandSettlement,
        late_save: Option<(PathBuf, String)>,
    }
    impl LiveCollabInterceptor for Room {
        fn filename_pin(&self, _ctx: SpaceContext, _note: NoteId) -> PortFuture<'_, FilenamePin> {
            Box::pin(async { Ok(FilenamePin::Unpinned) })
        }

        fn intercept(&self, request: InterceptedMutation) -> PortFuture<'_, InterceptionResult> {
            Box::pin(async move {
                let InterceptedPayload::ExternalObservation {
                    observation,
                    vault_commit,
                    ..
                } = request.payload
                else {
                    panic!("the fixture only settles an external edit");
                };
                assert_eq!(observation.base_revision, self.settlement.expected_base_rev);
                let result = self
                    .store
                    .commit_intercepted_external_observation(
                        request.context,
                        request.identity,
                        request.preconditions,
                        observation,
                        self.settlement.clone(),
                        vault_commit,
                    )
                    .await?;
                // Model an editor save after the writer commits but before
                // the vault can attempt to publish the merged carrier.
                if let Some((file, text)) = &self.late_save {
                    fs::write(file, text).unwrap();
                }
                Ok(InterceptionResult::Applied(Box::new(
                    InterceptedOutcome::ExternalObservation(result),
                )))
            })
        }

        fn reserve_rollback(
            &self,
            _ctx: SpaceContext,
            _note: NoteId,
            _identity: CommandIdentity,
        ) -> PortFuture<'_, RollbackReservation> {
            panic!("the fixture does not issue rollback")
        }
    }

    let fixture = Fixture::open().await;
    let note = fixture.create("merged", 53).await;
    let file = fixture.root.join("merged.md");
    let worker = fixture.start().await;
    ready(&mut worker.status(), |_| {
        disk_id(&file) == Some(note.clone())
    })
    .await;
    worker.shutdown().await.unwrap();

    let ctx = context(&fixture.scope);
    let head = fixture
        .store
        .read_vault_note(&ctx, &note)
        .await
        .unwrap()
        .unwrap();
    let active = fixture
        .store
        .open_collab_session(
            &ctx.budget,
            OpenCollabSession {
                scope: fixture.scope.clone(),
                note: note.clone(),
                owner_id: "vault-room".into(),
                expected_carrier_rev: head.note.revision.clone(),
                expected_lease: None,
                expected_lineage: None,
                initial_yrs_snapshot: None,
                allow_fenced_recovery: false,
            },
        )
        .await
        .unwrap();
    let disk_edit = fs::read_to_string(&file)
        .unwrap()
        .replace("Initial words.", "Disk edit.");
    fs::write(&file, &disk_edit).unwrap();
    let merged = "---\nstatus: room edit\n---\n# Start\n\nDisk edit.\n";
    let expected = carrier::materialize(merged, DocClass::UserDoc, &note).unwrap();
    let late_edit = disk_edit.replace("Disk edit.", "Later disk edit.");
    let room = Arc::new(Room {
        store: fixture.store.clone(),
        settlement: RoomCommandSettlement {
            owner_id: active.owner_id.unwrap(),
            expected_lease: active.lease_epoch,
            expected_lineage: active.lineage_epoch,
            expected_base_rev: head.note.revision,
            final_carrier: merged.into(),
            yrs_snapshot: b"vault checkpoint".to_vec(),
            compacted_through_update_seq: None,
        },
        late_save: save_before_publication.then(|| (file.clone(), late_edit.clone())),
    });
    fixture
        .store
        .register_collab_interceptor(room.clone())
        .unwrap();
    let worker = fixture.start_with_collaboration(Some(room)).await;
    if save_before_publication {
        let diverged = |state: &VaultStatus| {
            state.conflicts.iter().any(|issue| {
                issue.path == "merged.md"
                    && issue.reason == notarium_vault::ConflictReason::CanonicalDiverged
            })
        };
        ready(&mut worker.status(), diverged).await;
        worker.shutdown().await.unwrap();
        let restarted = fixture.start().await;
        ready(&mut restarted.status(), diverged).await;
        assert_eq!(fs::read_to_string(&file).unwrap(), late_edit);
        restarted.shutdown().await.unwrap();
    } else {
        let state = ready(&mut worker.status(), |_| {
            fs::read_to_string(&file).is_ok_and(|text| text == expected)
        })
        .await;
        assert!(state.conflicts.is_empty());
        worker.shutdown().await.unwrap();
    }
    let canonical = fixture
        .store
        .read_vault_note(&ctx, &note)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(canonical.carrier, merged);
    assert_eq!(disk_id(&file), Some(note));
    assert_eq!(fs::read_dir(&fixture.root).unwrap().count(), 1);
    fixture.runtime.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_folder_name_can_be_reused_after_the_old_folder_moves() {
    let fixture = Fixture::open().await;
    let original_folder = fixture.root.join("inbox");
    fs::create_dir(&original_folder).unwrap();
    let first = original_folder.join("first.md");
    fs::write(&first, "# First\n").unwrap();

    let worker = fixture.start().await;
    let mut state = worker.status();
    ready(&mut state, |_| disk_id(&first).is_some()).await;
    let first_note = disk_id(&first).unwrap();
    let ctx = context(&fixture.scope);
    let old_folder = fixture
        .store
        .read_vault_note(&ctx, &first_note)
        .await
        .unwrap()
        .unwrap()
        .parent;
    fixture
        .store
        .rename_folder(
            ctx.clone(),
            Mutation {
                identity: identity(&fixture.scope, 61),
                preconditions: Preconditions::default(),
                input: RenameFolder {
                    folder: old_folder.clone(),
                    name: "filed".into(),
                },
            },
        )
        .await
        .unwrap();
    let filed = fixture.root.join("filed").join("first.md");
    ready(&mut state, |_| {
        disk_id(&filed) == Some(first_note.clone()) && !first.exists()
    })
    .await;

    let second = original_folder.join("second.md");
    fs::write(&second, "# Second\n").unwrap();
    ready(&mut state, |_| disk_id(&second).is_some()).await;
    let second_note = fixture
        .store
        .read_vault_note(&ctx, &disk_id(&second).unwrap())
        .await
        .unwrap()
        .unwrap();
    assert_ne!(second_note.parent, old_folder);
    assert_eq!(second_note.folders, ["inbox"]);
    assert_eq!(disk_id(&filed), Some(first_note));
    worker.shutdown().await.unwrap();
    fixture.runtime.shutdown().await.unwrap();
}

#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn conversion_replay_waits_for_git_before_replacing_the_bound_file() {
    let fixture = Fixture::open().await;
    let ctx = context(&fixture.scope);
    let old = fixture.create("checked-name", 41).await;
    let target = fixture.root.join("checked-name.md");
    let worker = fixture.start().await;
    ready(&mut worker.status(), |_| {
        disk_id(&target).as_ref() == Some(&old)
    })
    .await;
    worker.shutdown().await.unwrap();

    // Canonical commit succeeded just before checkout, with publication still pending.
    let request = local_conversion_request(&fixture, &old).await;
    let successor = request.input.new_note.clone();
    let binding = fixture.store.vault_binding(&ctx).await.unwrap().unwrap();
    let committed = fixture
        .store
        .mint_and_purge(ctx.clone(), request.clone())
        .await
        .unwrap();
    let git = fixture.root.join(".git");
    fs::create_dir(&git).unwrap();
    let lock = git.join("index.lock");
    fs::write(&lock, "").unwrap();
    let worker = fixture.start().await;
    let mut status = worker.status();
    tokio::time::timeout(
        Duration::from_secs(8),
        status.wait_for(|state| state.phase == SyncPhase::WaitingForGit),
    )
    .await
    .unwrap()
    .unwrap();
    let pending = worker.mint_and_purge(request.clone()).await.unwrap();
    assert_eq!(pending.committed.receipt.seq(), committed.receipt.seq());
    assert_eq!(pending.publication, ConversionPublication::Pending);
    assert_eq!(disk_id(&target), Some(old));
    assert_eq!(
        fixture
            .store
            .vault_handoffs_page(&ctx, &binding, None, 256)
            .await
            .unwrap()
            .len(),
        1
    );

    fs::remove_file(lock).unwrap();
    let settled = ready(&mut status, |state| state.cursor == committed.receipt.seq()).await;
    assert!(settled.conflicts.is_empty(), "{settled:?}");
    assert_eq!(disk_id(&target), Some(successor));
    let replay = worker.mint_and_purge(request).await.unwrap();
    assert_eq!(replay.committed.receipt.seq(), committed.receipt.seq());
    assert_eq!(replay.publication, ConversionPublication::Complete);
    worker.shutdown().await.unwrap();
    fixture.runtime.shutdown().await.unwrap();
}

#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn local_conversion_replays_its_receipt_and_keeps_the_checked_path() {
    replay_local_conversion(false).await;
}

#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn conversion_replay_stays_pending_when_plaintext_returns_before_restart() {
    replay_local_conversion(true).await;
}

#[cfg(target_os = "linux")]
async fn local_conversion_request(fixture: &Fixture, old: &NoteId) -> Mutation<MintAndPurge> {
    const ARMOR: &str = include_str!("../../notarium-syntax/tests/fixtures/age-v1.asc");
    let before = fixture
        .store
        .read_vault_note(&context(&fixture.scope), old)
        .await
        .unwrap()
        .unwrap();
    Mutation {
        identity: identity(&fixture.scope, 42),
        preconditions: Preconditions {
            revision: Some(before.note.revision.clone()),
            ..Default::default()
        },
        input: MintAndPurge {
            old_note: old.clone(),
            expected_revision: before.note.revision,
            new_note: NoteId::from_bytes([42; 16]),
            new_slug: Some("new-slug".into()),
            encrypted_carrier: format!(
                "---\nclass: encrypted-note\n---\n\x60\x60\x60age\n{ARMOR}\x60\x60\x60\n"
            ),
        },
    }
}

#[cfg(target_os = "linux")]
fn assert_no_staged_mints(private_dir: &Path) {
    let mut staged_mints = Vec::new();
    let mut scan = vec![private_dir.to_path_buf()];
    while let Some(dir) = scan.pop() {
        if let Ok(entries) = fs::read_dir(&dir) {
            for entry in entries.flatten() {
                let p = entry.path();
                if p.is_dir() {
                    scan.push(p);
                } else if p
                    .extension()
                    .and_then(|ext| ext.to_str())
                    .is_some_and(|ext| ext == "mint" || ext == "mint-carrier")
                {
                    staged_mints.push(p);
                }
            }
        }
    }
    assert!(
        staged_mints.is_empty(),
        "rejected mint_and_purge must not stage .mint files in private journal: {staged_mints:?}"
    );
}

#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn folder_cover_conversion_rejects_omitted_slug_before_staging() {
    let fixture = Fixture::open().await;
    let supervisor = fixture.start().await;
    let mut state = supervisor.status();
    let cover_folder = FolderId::from_bytes([141; 16]);
    let cover_note = NoteId::from_bytes([142; 16]);
    let space_rec = fixture
        .store
        .read_space(&fixture.scope.space_id)
        .await
        .unwrap();
    fixture
        .store
        .create_folder(notarium_canonical::CreateFolderSpec {
            scope: fixture.scope.clone(),
            active_epoch: space_rec.active_epoch,
            folder_id: cover_folder.clone(),
            parent: None,
            slug: "cover-dir".into(),
            display_name: "cover-dir".into(),
            is_project: false,
            project_slug: None,
            actor: principal(),
            timestamp: None,
        })
        .await
        .unwrap();
    fixture
        .store
        .create_note(
            context(&fixture.scope),
            Mutation {
                identity: identity(&fixture.scope, 143),
                preconditions: Preconditions::default(),
                input: CreateNote {
                    folder_page: true,
                    note: cover_note.clone(),
                    parent: Some(cover_folder),
                    slug: "index".into(),
                    class: DocClass::UserDoc,
                    carrier: "# Cover\n\nCover body.\n".into(),
                },
            },
        )
        .await
        .unwrap();
    let cover_target = fixture.root.join("cover-dir/index.md");
    ready(&mut state, |_| {
        disk_id(&cover_target) == Some(cover_note.clone())
    })
    .await;
    let mut cover_none_slug = local_conversion_request(&fixture, &cover_note).await;
    cover_none_slug.identity = identity(&fixture.scope, 144);
    cover_none_slug.input.new_note = NoteId::from_bytes([144; 16]);
    cover_none_slug.input.new_slug = None;
    let Err(err) = supervisor.mint_and_purge(cover_none_slug).await else {
        panic!("expected InvalidPathComponent rejection for folder cover with omitted slug");
    };
    assert!(
        matches!(
            err,
            notarium_vault::sync::VaultError::Domain(ref domain)
                if *domain
                    == notarium_core::DomainError::validation(
                        notarium_core::error::ValidationReason::InvalidPathComponent
                    )
        ),
        "expected InvalidPathComponent, got {err:?}"
    );
    assert_eq!(disk_id(&cover_target), Some(cover_note));
    assert_no_staged_mints(&fixture.base.join("private"));
    supervisor.shutdown().await.unwrap();
    fixture.runtime.shutdown().await.unwrap();
}

#[cfg(target_os = "linux")]
async fn replay_local_conversion(restore_plaintext: bool) {
    let fixture = Fixture::open().await;
    let old = fixture.create("checked-name", 41).await;
    let supervisor = fixture.start().await;
    let mut state = supervisor.status();
    let target = fixture.root.join("checked-name.md");
    ready(&mut state, |_| disk_id(&target) == Some(old.clone())).await;
    let request = local_conversion_request(&fixture, &old).await;
    let new = request.input.new_note.clone();
    let mut invalid = request.clone();
    invalid.preconditions.schema_revision = Some(None);
    assert!(supervisor.mint_and_purge(invalid).await.is_err());
    let mut bad_scope = request.clone();
    bad_scope.preconditions.ability_scope = Some(notarium_core::ports::AbilityScope::Space(
        fixture.scope.space_id.clone(),
    ));
    assert!(supervisor.mint_and_purge(bad_scope).await.is_err());
    let mut bad_cover_slug = request.clone();
    bad_cover_slug.input.new_slug = Some("INDEX".into());
    assert!(supervisor.mint_and_purge(bad_cover_slug).await.is_err());
    let mut same_note = request.clone();
    same_note.input.new_note = old.clone();
    assert!(supervisor.mint_and_purge(same_note).await.is_err());
    assert_eq!(disk_id(&target), Some(old));
    assert_no_staged_mints(&fixture.base.join("private"));
    let editor = fs::OpenOptions::new().write(true).open(&target).unwrap();
    let result = supervisor.mint_and_purge(request.clone()).await.unwrap();
    assert_eq!(result.publication, ConversionPublication::CleanupPending);
    assert_eq!(disk_id(&target), Some(new.clone()));
    let retained = ready(&mut state, |state| {
        state
            .conflicts
            .iter()
            .any(|issue| issue.path == "checked-name.md" && issue.preserved_path.is_some())
    })
    .await;
    let capture = retained
        .conflicts
        .iter()
        .find(|issue| issue.path == "checked-name.md")
        .and_then(|issue| issue.preserved_path.as_ref())
        .unwrap();
    let original = fs::read_to_string(capture).unwrap();
    assert!(original.contains("Initial words."));
    drop(editor);
    if restore_plaintext {
        supervisor.shutdown().await.unwrap();
        fs::write(&target, &original).unwrap();
        let worker = fixture.start().await;
        ready(&mut worker.status(), |_| true).await;
        let replay = worker.mint_and_purge(request).await.unwrap();
        assert_eq!(
            replay.committed.receipt.seq(),
            result.committed.receipt.seq()
        );
        assert_eq!(replay.publication, ConversionPublication::Pending);
        assert_eq!(fs::read_to_string(target).unwrap(), original);
        worker.shutdown().await.unwrap();
        fixture.runtime.shutdown().await.unwrap();
        return;
    }
    let repeated = supervisor.mint_and_purge(request).await.unwrap();
    assert_eq!(repeated.publication, ConversionPublication::Complete);
    assert!(!capture.exists());
    assert_eq!(
        result.committed.receipt.seq(),
        repeated.committed.receipt.seq()
    );
    assert_eq!(disk_id(&target), Some(new));
    assert!(!fixture.root.join("new-slug.md").exists());
    assert_eq!(fs::read_dir(&fixture.root).unwrap().count(), 1);
    supervisor.shutdown().await.unwrap();
    fixture.runtime.shutdown().await.unwrap();
}

#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn moving_a_converted_note_to_its_canonical_slug_survives_restart() {
    tokio::time::timeout(Duration::from_secs(8), move_converted_note(false))
        .await
        .expect("converted note move did not settle");
}

#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn moving_a_converted_note_to_its_canonical_slug_survives_a_lost_reply() {
    tokio::time::timeout(Duration::from_secs(8), move_converted_note(true))
        .await
        .expect("converted note move did not recover");
}

#[cfg(target_os = "linux")]
async fn move_converted_note(lose_reply: bool) {
    let fixture = Fixture::open().await;
    let old = fixture.create("checked-name", 41).await;
    let source = fixture.root.join("checked-name.md");
    let target = fixture.root.join("new-slug.md");
    let worker = fixture.start().await;
    let mut status = worker.status();
    ready(&mut status, |_| disk_id(&source) == Some(old.clone())).await;
    let request = local_conversion_request(&fixture, &old).await;
    let successor = request.input.new_note.clone();
    let converted = worker.mint_and_purge(request).await.unwrap();
    assert_eq!(converted.publication, ConversionPublication::Complete);
    let before = ready(&mut status, |state| {
        state.cursor >= converted.committed.receipt.seq()
    })
    .await;
    assert_eq!(disk_id(&source), Some(successor.clone()));
    assert!(!target.exists());
    let ciphertext = fs::read(&source).unwrap();

    // The slug already matches the destination. Only the confirmed disk
    // binding distinguishes an explicit move from the original handoff.
    if lose_reply {
        fixture
            .store
            .writer_faults()
            .unwrap()
            .drop_commit_response_once
            .store(true, std::sync::atomic::Ordering::SeqCst);
    }
    fs::rename(&source, &target).unwrap();
    let moved = ready(&mut status, |state| {
        let rescanned = state.work.enumerated_directories > before.work.enumerated_directories;
        state.cursor > before.cursor && (!lose_reply || rescanned)
    })
    .await;
    let check_move = |state: &VaultStatus| {
        assert!(state.conflicts.is_empty(), "{state:?}");
        assert!(!source.exists());
        assert_eq!(disk_id(&target), Some(successor.clone()));
        assert_eq!(fs::read(&target).unwrap(), ciphertext);
    };
    check_move(&moved);
    worker.shutdown().await.unwrap();

    let worker = fixture.start().await;
    let restarted = ready(&mut worker.status(), |_| true).await;
    assert_eq!(restarted.cursor, moved.cursor);
    check_move(&restarted);
    let ctx = context(&fixture.scope);
    let binding = fixture.store.vault_binding(&ctx).await.unwrap().unwrap();
    let published = fixture
        .store
        .vault_observation_for(&ctx, &binding, &successor)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(published.path.relative, "new-slug.md");
    worker.shutdown().await.unwrap();
    fixture.runtime.shutdown().await.unwrap();
}

#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn full_reconciliation_preserves_large_canonical_notes() {
    // Run this test in isolation to attribute the process high-water mark to it.
    fn peak_rss() -> String {
        fs::read_to_string("/proc/self/status")
            .unwrap_or_default()
            .lines()
            .find_map(|line| line.strip_prefix("VmHWM:"))
            .unwrap_or("unavailable")
            .trim()
            .to_owned()
    }

    const NOTES: u8 = 64;
    let fixture = Fixture::open().await;
    let body = "x".repeat(1024 * 1024 - 2);
    let source = |index: u8| format!("{index:02}{body}");
    for index in 1..=NOTES {
        fixture
            .create_with_carrier(&format!("large-{index}"), index, &source(index))
            .await;
    }
    let ctx = context(&fixture.scope);
    let head = fixture.store.vault_head(&ctx).await.unwrap();
    let baseline = peak_rss();
    let worker = fixture.start().await;
    let mut status = worker.status();
    let initial = ready(&mut status, |_| true).await;
    assert_eq!(initial.cursor, head);
    assert!(initial.conflicts.is_empty(), "{initial:?}");
    let files = fs::read_dir(&fixture.root).unwrap().count();
    assert_eq!(files, usize::from(NOTES));
    let published = peak_rss();

    let start = std::time::Instant::now();
    worker.reconcile().await.unwrap();
    let repeated = ready(&mut status, |state| {
        state.work.enumerated_directories > initial.work.enumerated_directories
    })
    .await;
    eprintln!(
        "reconcile {NOTES} x 1 MiB in {:?}, VmHWM before startup={baseline}, \
         after startup={published}, after reconciliation={}",
        start.elapsed(),
        peak_rss()
    );
    assert_eq!(repeated.cursor, head);
    assert!(repeated.conflicts.is_empty(), "{repeated:?}");
    for index in 1..=NOTES {
        let note = NoteId::from_bytes([index; 16]);
        let expected = carrier::materialize(&source(index), DocClass::UserDoc, &note).unwrap();
        let path = fixture.root.join(format!("large-{index}.md"));
        assert!(fs::read_to_string(&path).unwrap() == expected, "{path:?}");
    }
    worker.shutdown().await.unwrap();

    // Even tiny replacements require the writer to read their large bases.
    // Present all of them in one inventory to exercise the byte limit alone.
    for index in 1..=NOTES {
        fs::write(fixture.root.join(format!("large-{index}.md")), "short\n").unwrap();
    }
    let worker = fixture.start().await;
    let shortened = ready(&mut worker.status(), |_| true).await;
    assert_eq!(shortened.cursor.get(), head.get() + u64::from(NOTES));
    assert!(shortened.conflicts.is_empty(), "{shortened:?}");
    assert!(shortened.work.write_batches >= 8, "{shortened:?}");
    worker.shutdown().await.unwrap();
    fixture.runtime.shutdown().await.unwrap();
}

#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn checkout_sized_batch_does_not_scan_unrelated_subtrees() {
    if std::env::var_os("NOTARIUM_TEST_GIT_CHECKOUT").is_some() {
        let small = checkout_batch(8, true).await;
        let large = checkout_batch(800, true).await;
        assert_eq!(
            small, large,
            "checkout work must not scale with unrelated sibling subtrees"
        );
    } else {
        checkout_batch(80, false).await;
    }
}

#[cfg(target_os = "linux")]
async fn checkout_batch(siblings: usize, with_git: bool) -> (u64, u64, u64, u64, u64) {
    const NOTES: u64 = 300;
    let fixture = Fixture::open().await;
    let folder = fixture.root.join("before");
    let unrelated = fixture.root.join("unrelated");
    let ignored = fixture.root.join(".obsidian");
    fs::create_dir(&ignored).unwrap();
    let git = fixture.root.join(".git");
    fs::create_dir(&folder).unwrap();
    fs::create_dir(&unrelated).unwrap();
    fs::create_dir(&git).unwrap();
    for index in 0..siblings {
        let branch = unrelated.join(format!("folder-{index}"));
        fs::create_dir(&branch).unwrap();
        fs::write(branch.join("asset.txt"), "unrelated payload").unwrap();
    }
    for index in 0..NOTES {
        fs::write(folder.join(format!("doc-{index}.md")), "# Before\n").unwrap();
    }

    let supervisor = fixture.start().await;
    let mut status = supervisor.status();
    let last = folder.join(format!("doc-{}.md", NOTES - 1));
    ready(&mut status, |state| {
        state.cursor.get() >= NOTES && disk_id(&last).is_some()
    })
    .await;
    let ids: Vec<_> = (0..NOTES)
        .map(|index| disk_id(&folder.join(format!("doc-{index}.md"))).unwrap())
        .collect();
    wait_for_quiet(&mut status).await;
    let before = status.borrow().clone();
    let after_folder = fixture.root.join("after");
    // An editor can update private state alongside a checkout. Its names
    // do not have to satisfy the portability rules for vault documents.
    fs::write(ignored.join("aux.json"), "{}").unwrap();
    if with_git {
        real_checkout(&fixture, &folder, NOTES);
    } else {
        let lock = git.join("index.lock");
        fs::write(&lock, "").unwrap();
        // Let the worker observe the lock before modifying the working tree.
        tokio::time::timeout(
            Duration::from_secs(10),
            status.wait_for(|state| state.phase == SyncPhase::WaitingForGit),
        )
        .await
        .expect("the worker must observe the Git lock")
        .unwrap();
        fs::rename(&folder, &after_folder).unwrap();
        for index in 0..NOTES {
            let path = after_folder.join(format!("doc-{index}.md"));
            let old = fs::read_to_string(&path).unwrap();
            fs::write(path, old.replace("# Before", "# After")).unwrap();
        }
        fs::remove_file(lock).unwrap();
    }

    let after = ready(&mut status, |state| {
        state.cursor.get() >= before.cursor.get() + 2 * NOTES
    })
    .await;
    assert!(after.conflicts.is_empty(), "{after:?}");
    assert!(
        after.work.enumerated_directories - before.work.enumerated_directories <= 3,
        "{after:?}"
    );
    let ctx = context(&fixture.scope);
    let binding = fixture.store.vault_binding(&ctx).await.unwrap().unwrap();
    for (index, note) in ids.iter().enumerate() {
        let path = format!("after/doc-{index}.md");
        assert_eq!(disk_id(&fixture.root.join(&path)).as_ref(), Some(note));
        let observed = fixture
            .store
            .vault_observation_for(&ctx, &binding, note)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(observed.path.relative, path);
        let canonical = fixture
            .store
            .read_vault_note(&ctx, note)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(canonical.folders, ["after"]);
        assert_eq!(canonical.carrier, "# After\n");
        assert_eq!(observed.revision, canonical.note.revision);
    }
    let checked = after.work.path_checks - before.work.path_checks;
    let hashed = after.work.hashed_files - before.work.hashed_files;
    let parsed = after.work.parsed_carriers - before.work.parsed_carriers;
    let directories = after.work.enumerated_directories - before.work.enumerated_directories;
    let folder_attempts = after.work.folder_attempts - before.work.folder_attempts;
    assert!(checked <= 4 * NOTES + 20, "{after:?}");
    assert!(hashed <= 3 * NOTES + 20, "{after:?}");
    assert!(parsed <= NOTES + 5, "{after:?}");
    assert_eq!(folder_attempts, 1, "{after:?}");
    eprintln!(
        "checkout work delta: siblings={siblings}, files={NOTES}, checked={checked}, hashed={hashed}, parsed={parsed}, directories={directories}, folder_attempts={folder_attempts}",
    );
    supervisor.shutdown().await.unwrap();
    fixture.runtime.shutdown().await.unwrap();
    (checked, hashed, parsed, directories, folder_attempts)
}

#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn in_place_edits_skip_feed_echoes_with_unrelated_publications_pending() {
    const NOTES: u64 = 48;
    let fixture = Fixture::open().await;
    let edited = fixture.root.join("edited");
    let unrelated = fixture.root.join("unrelated");
    fs::create_dir(&edited).unwrap();
    fs::create_dir(&unrelated).unwrap();
    for index in 0..NOTES {
        fs::write(edited.join(format!("doc-{index}.md")), "# Before\n").unwrap();
        fs::write(unrelated.join(format!("bound-{index}.md")), "# Unrelated\n").unwrap();
    }
    for index in 0..16 {
        let slug = format!("blocked-{index}");
        fs::create_dir(fixture.root.join(format!("{slug}.md"))).unwrap();
        fixture.create(&slug, 160 + index).await;
    }
    let worker = fixture.start().await;
    let mut status = worker.status();
    ready(&mut status, |state| state.conflicts.len() == 16).await;
    wait_for_quiet(&mut status).await;
    let before = status.borrow().clone();
    let ctx = context(&fixture.scope);
    let binding = fixture.store.vault_binding(&ctx).await.unwrap().unwrap();
    let journal_dir = fixture
        .roots
        .data_root()
        .root()
        .join(format!("vault-notes-{}", binding.scope.space_id))
        .join(binding.generation.to_hex());
    let pending_intents = fs::read_dir(&journal_dir)
        .unwrap()
        .filter_map(Result::ok)
        .filter(|entry| entry.path().extension().and_then(|ext| ext.to_str()) == Some("intent"))
        .count();
    assert_eq!(pending_intents, 16);
    for index in 0..NOTES {
        let path = edited.join(format!("doc-{index}.md"));
        let text = fs::read_to_string(&path)
            .unwrap()
            .replace("# Before", "# After");
        fs::write(path, text).unwrap();
    }
    let after = ready(&mut status, |state| {
        state.cursor.get() >= before.cursor.get() + NOTES
    })
    .await;
    assert_eq!(
        after.work.enumerated_directories, before.work.enumerated_directories,
        "{after:?}"
    );
    assert_eq!(
        after.work.pending_intents_examined, before.work.pending_intents_examined,
        "{after:?}"
    );
    assert!(
        after.work.hashed_files - before.work.hashed_files <= 2 * NOTES + 4,
        "{after:?}"
    );
    assert_eq!(after.conflicts, before.conflicts);
    worker.shutdown().await.unwrap();
    fixture.runtime.shutdown().await.unwrap();
}

#[cfg(target_os = "linux")]
fn real_checkout(fixture: &Fixture, folder: &Path, notes: u64) {
    use std::process::Command;

    let git = |alternate: Option<&Path>, args: &[&str]| {
        let mut command = Command::new("git");
        command.arg("-C").arg(&fixture.root);
        command
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_AUTHOR_NAME", "Vault Fixture")
            .env("GIT_AUTHOR_EMAIL", "fixture@example.invalid")
            .env("GIT_COMMITTER_NAME", "Vault Fixture")
            .env("GIT_COMMITTER_EMAIL", "fixture@example.invalid")
            .env_remove("GIT_INDEX_FILE")
            .env_remove("GIT_WORK_TREE")
            .env_remove("GIT_DIR");
        if let Some(stage) = alternate {
            command
                .env("GIT_WORK_TREE", stage)
                .env("GIT_INDEX_FILE", fixture.base.join("alternate.index"));
        }
        let output = command.args(args).output().unwrap();
        assert!(
            output.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout).unwrap().trim().to_owned()
    };
    git(None, &["init", "--initial-branch=original"]);
    git(None, &["add", "--", "before"]);
    git(None, &["commit", "-m", "Original Markdown paths"]);
    let alternate = fixture.base.join("branch-files");
    fs::create_dir_all(alternate.join("after")).unwrap();
    for index in 0..notes {
        let name = format!("doc-{index}.md");
        let carrier = fs::read_to_string(folder.join(&name)).unwrap();
        fs::write(
            alternate.join("after").join(name),
            carrier.replace("# Before", "# After"),
        )
        .unwrap();
    }
    git(Some(&alternate), &["add", "--", "after"]);
    let tree = git(Some(&alternate), &["write-tree"]);
    let commit = git(
        None,
        &[
            "commit-tree",
            &tree,
            "-p",
            "HEAD",
            "-m",
            "Move and edit Markdown",
        ],
    );
    git(None, &["update-ref", "refs/heads/changed", &commit]);
    git(None, &["checkout", "changed"]);
}

#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn remote_conversion_replaces_plaintext_at_the_old_name_after_restart() {
    const ARMOR: &str = include_str!("../../notarium-syntax/tests/fixtures/age-v1.asc");
    let fixture = Fixture::open().await;
    let old = fixture.create("private-note", 31).await;
    let supervisor = fixture.start().await;
    let mut state = supervisor.status();
    let target = fixture.root.join("private-note.md");
    ready(&mut state, |_| disk_id(&target) == Some(old.clone())).await;
    supervisor.shutdown().await.unwrap();

    let new = NoteId::from_bytes([32; 16]);
    let ctx = context(&fixture.scope);
    let before = fixture
        .store
        .read_vault_note(&ctx, &old)
        .await
        .unwrap()
        .unwrap();
    fixture.store.mint_and_purge(ctx, Mutation {
        identity: identity(&fixture.scope, 32),
        preconditions: Preconditions { revision: Some(before.note.revision.clone()), ..Default::default() },
        input: MintAndPurge {
            old_note: old.clone(), expected_revision: before.note.revision, new_note: new.clone(),
            new_slug: Some("encrypted-successor".into()),
            encrypted_carrier: format!("---\nclass: encrypted-note\n---\n# Private\n\n\x60\x60\x60age\n{ARMOR}\x60\x60\x60\n"),
        },
    }).await.unwrap();

    let supervisor = fixture.start().await;
    let mut state = supervisor.status();
    ready(&mut state, |_| disk_id(&target) == Some(new.clone())).await;
    let disk = fs::read_to_string(&target).unwrap();
    notarium_syntax::encrypted::validate(&disk).unwrap();
    assert!(!disk.contains("Initial words."));
    assert_eq!(fs::read_dir(&fixture.root).unwrap().count(), 1);
    assert!(
        fixture
            .store
            .read_vault_note(&context(&fixture.scope), &old)
            .await
            .unwrap()
            .is_none()
    );
    supervisor.shutdown().await.unwrap();
    fixture.runtime.shutdown().await.unwrap();
}
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_pending_purge_with_a_blocked_directory_allows_other_vault_paths() {
    use std::os::unix::fs::PermissionsExt;

    let fixture = Fixture::open().await;
    let old = fixture.create("purged", 117).await;
    let worker = fixture.start().await;
    let old_path = fixture.root.join("purged.md");
    ready(&mut worker.status(), |_| {
        disk_id(&old_path) == Some(old.clone())
    })
    .await;
    worker.shutdown().await.unwrap();

    let ctx = context(&fixture.scope);
    let prior_head = fixture
        .store
        .read_vault_note(&ctx, &old)
        .await
        .unwrap()
        .unwrap();
    fixture
        .store
        .delete_note(
            ctx.clone(),
            Mutation {
                identity: identity(&fixture.scope, 118),
                preconditions: Preconditions {
                    revision: Some(prior_head.note.revision),
                    ..Default::default()
                },
                input: DeleteNote {
                    note: old,
                    disposition: DeleteDisposition::Purge,
                },
            },
        )
        .await
        .unwrap();
    let projected_id = fixture.create("projected", 119).await;
    let projected = fixture.root.join("projected.md");
    let incoming = fixture.root.join("independent.md");
    fs::write(&incoming, "# Independent offline note\n").unwrap();
    let Some(blocked) = block_native_watch(&fixture) else {
        fixture.runtime.shutdown().await.unwrap();
        return;
    };
    let worker = fixture.start().await;
    let mut status = worker.status();
    let observed = tokio::time::timeout(
        Duration::from_secs(5),
        status.wait_for(|_| {
            disk_id(&incoming).is_some() && disk_id(&projected) == Some(projected_id.clone())
        }),
    )
    .await
    .is_ok_and(|result| result.is_ok());
    let binding = fixture.store.vault_binding(&ctx).await.unwrap().unwrap();
    let retained = !fixture
        .store
        .vault_handoffs_page(&ctx, &binding, None, 256)
        .await
        .unwrap()
        .is_empty();
    let current = status.borrow().clone();
    fs::set_permissions(&blocked, fs::Permissions::from_mode(0o700)).unwrap();
    let acknowledged = tokio::time::timeout(Duration::from_secs(15), async {
        while !fixture
            .store
            .vault_handoffs_page(&ctx, &binding, None, 256)
            .await
            .unwrap()
            .is_empty()
        {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .is_ok();
    worker.shutdown().await.unwrap();
    fixture.runtime.shutdown().await.unwrap();
    assert!(observed, "unrelated notes did not converge: {current:?}");
    assert!(retained, "partial inventory acknowledged the pending purge");
    assert!(
        acknowledged,
        "purge was not acknowledged after native watch recovery"
    );
}
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unreadable_markdown_does_not_acknowledge_ordinary_purge() {
    use std::os::unix::fs::PermissionsExt;

    let fixture = Fixture::open().await;
    let old = fixture.create("purged", 121).await;
    let path = fixture.root.join("purged.md");
    let worker = fixture.start().await;
    ready(&mut worker.status(), |_| {
        disk_id(&path) == Some(old.clone())
    })
    .await;
    worker.shutdown().await.unwrap();

    // An editor already removed the ID. The inode witness must survive until
    // the sidecar can inspect and reconcile the residual Markdown.
    fs::write(&path, "# Start\n\nInitial words.\n").unwrap();
    assert_eq!(disk_id(&path), None);
    fs::set_permissions(&path, fs::Permissions::from_mode(0o000)).unwrap();
    if fs::read(&path).is_ok() {
        eprintln!("Skipping permission test: the process can read a chmod-000 file");
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        fixture.runtime.shutdown().await.unwrap();
        return;
    }
    let ctx = context(&fixture.scope);
    let head = fixture
        .store
        .read_vault_note(&ctx, &old)
        .await
        .unwrap()
        .unwrap();
    fixture
        .store
        .delete_note(
            ctx.clone(),
            Mutation {
                identity: identity(&fixture.scope, 122),
                preconditions: Preconditions {
                    revision: Some(head.note.revision),
                    ..Default::default()
                },
                input: DeleteNote {
                    note: old.clone(),
                    disposition: DeleteDisposition::Purge,
                },
            },
        )
        .await
        .unwrap();
    let independent = fixture.create("independent", 123).await;
    let worker = fixture.start().await;
    ready(&mut worker.status(), |status| {
        status
            .conflicts
            .iter()
            .any(|issue| issue.path == "purged.md")
            && disk_id(&fixture.root.join("independent.md")) == Some(independent.clone())
    })
    .await;
    let binding = fixture.store.vault_binding(&ctx).await.unwrap().unwrap();
    let retained = fixture
        .store
        .vault_handoffs_page(&ctx, &binding, None, 256)
        .await
        .unwrap()
        .iter()
        .any(|handoff| handoff.old_note == old);
    let moved = fixture.root.join("moved.md");
    fs::rename(&path, &moved).unwrap();
    fs::set_permissions(&moved, fs::Permissions::from_mode(0o600)).unwrap();
    ready(&mut worker.status(), |status| {
        status
            .conflicts
            .iter()
            .any(|issue| issue.path == "moved.md")
    })
    .await;
    let moved_observation = fixture
        .store
        .vault_observation_at(&ctx, &binding, "moved.md")
        .await
        .unwrap();
    worker.shutdown().await.unwrap();
    fixture.runtime.shutdown().await.unwrap();
    assert!(
        retained,
        "purge witness was dropped while its file remained unreadable"
    );
    assert!(moved_observation.is_none());
    assert!(disk_id(&moved).is_none());
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pending_canonical_edit_resumes_when_parent_is_writable() {
    use notarium_core::ports::{ExternalObservation, ExternalObservationResult, ObservedContent};
    use std::os::unix::fs::PermissionsExt;

    let fixture = Fixture::open().await;
    let folder = fixture.root.join("folder");
    fs::create_dir(&folder).unwrap();
    let file = folder.join("blocked.md");
    fs::write(&file, "# Original content\n").unwrap();
    let worker = fixture.start().await;
    let mut status = worker.status();
    ready(&mut status, |_| disk_id(&file).is_some()).await;
    let note = disk_id(&file).unwrap();
    let ctx = context(&fixture.scope);
    let before = fixture
        .store
        .read_vault_note(&ctx, &note)
        .await
        .unwrap()
        .unwrap();
    fs::set_permissions(&folder, fs::Permissions::from_mode(0o555)).unwrap();
    let probe = folder.join(".permission-probe");
    if fs::write(&probe, b"probe").is_ok() {
        fs::remove_file(&probe).unwrap();
        fs::set_permissions(&folder, fs::Permissions::from_mode(0o700)).unwrap();
        eprintln!("skipping read-only directory test: process bypassed mode 0555");
        worker.shutdown().await.unwrap();
        fixture.runtime.shutdown().await.unwrap();
        return;
    }
    assert!(fs::read(&file).is_ok());
    let body = "# Revised canonical content\n";
    let update = fixture
        .store
        .accept_external_observation(
            ctx,
            Mutation {
                identity: identity(&fixture.scope, 124),
                preconditions: Preconditions::default(),
                input: ExternalObservation {
                    note: note.clone(),
                    observed_digest: ContentDigest::from_bytes(
                        *blake3::hash(body.as_bytes()).as_bytes(),
                    ),
                    base_revision: before.note.revision,
                    disk_identity: ContentDigest::from_bytes([124; 32]),
                    content: ObservedContent::Carrier(body.into()),
                },
            },
        )
        .await
        .unwrap();
    let ExternalObservationResult::Committed(updated) = update else {
        panic!("expected a canonical edit")
    };
    ready(&mut status, |value| {
        value.cursor >= updated.receipt.seq()
            && value
                .conflicts
                .iter()
                .any(|issue| issue.path == "folder/blocked.md")
    })
    .await;
    fs::set_permissions(&folder, fs::Permissions::from_mode(0o700)).unwrap();
    let resumed = tokio::time::timeout(
        Duration::from_secs(5),
        status.wait_for(|value| {
            value.phase == SyncPhase::Watching
                && value.conflicts.is_empty()
                && fs::read_to_string(&file).is_ok_and(|text| text.contains(body))
        }),
    )
    .await
    .is_ok_and(|result| result.is_ok());
    let actual = status.borrow().clone();
    worker.shutdown().await.unwrap();
    fixture.runtime.shutdown().await.unwrap();
    assert!(resumed, "pending publication did not resume: {actual:?}");
    assert_eq!(disk_id(&file), Some(note));
}
#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_unresolved_withdrawal_keeps_its_purge_handoff() {
    use notarium_vault::filesystem::{VaultDir, Withdrawal};

    let fixture = Fixture::open().await;
    let old = fixture.create("purged", 135).await;
    let target = Path::new("purged.md");
    let file = fixture.root.join(target);
    let worker = fixture.start().await;
    ready(&mut worker.status(), |_| {
        disk_id(&file) == Some(old.clone())
    })
    .await;
    worker.shutdown().await.unwrap();
    let ctx = context(&fixture.scope);
    let head = fixture
        .store
        .read_vault_note(&ctx, &old)
        .await
        .unwrap()
        .unwrap();
    fixture
        .store
        .delete_note(
            ctx.clone(),
            Mutation {
                identity: identity(&fixture.scope, 136),
                preconditions: Preconditions {
                    revision: Some(head.note.revision),
                    ..Default::default()
                },
                input: DeleteNote {
                    note: old.clone(),
                    disposition: DeleteDisposition::Purge,
                },
            },
        )
        .await
        .unwrap();
    let binding = fixture.store.vault_binding(&ctx).await.unwrap().unwrap();

    let vault = fixture.roots.vault().unwrap();
    let expected = vault.read(target, 8192).unwrap().unwrap().stamp;
    let operation = ContentDigest::from_bytes([137; 32]);
    let slot = VaultDir::operation_slot(target, &operation.to_hex()).unwrap();
    let record = fixture
        .roots
        .data_root()
        .root()
        .join(format!("vault-notes-{}", binding.scope.space_id))
        .join(binding.generation.to_hex())
        .join(format!("{}.intent", operation.to_hex()));
    let journal_file = fs::File::create(&record).unwrap();
    serde_json::to_writer(
        &journal_file,
        &serde_json::json!({
            "scope": binding.scope,
            "generation": binding.generation,
            "id": operation,
            "target": target,
            "disposing": false,
            "action": { "Withdraw": { "expected": expected, "owner": { "Note": old } } },
        }),
    )
    .unwrap();
    journal_file.sync_all().unwrap();
    drop(journal_file);
    assert!(matches!(
        vault.withdraw(target, &slot, &expected).unwrap(),
        Withdrawal::Captured(_)
    ));
    let capture = fixture.root.join(&slot);
    fs::write(&capture, "# Updated through the old editor handle\n").unwrap();
    let unrelated = fixture.create("unrelated", 138).await;
    let unrelated_file = fixture.root.join("unrelated.md");

    let worker = fixture.start().await;
    let status = ready(&mut worker.status(), |_| {
        disk_id(&unrelated_file) == Some(unrelated.clone())
    })
    .await;
    assert!(
        status
            .conflicts
            .iter()
            .any(|issue| issue.path == "purged.md")
    );
    assert!(record.exists() && capture.exists());
    assert_eq!(
        fixture
            .store
            .vault_handoffs_page(&ctx, &binding, None, 256)
            .await
            .unwrap()
            .len(),
        1
    );
    worker.shutdown().await.unwrap();

    let missing = fixture.root.join("retained.bak");
    fs::rename(&capture, &missing).unwrap();
    let worker = fixture.start().await;
    let status = ready(&mut worker.status(), |_| true).await;
    assert!(
        status.conflicts.iter().any(|issue| {
            issue.path == "purged.md"
                && issue.reason == notarium_vault::ConflictReason::CaptureUnverified
                && issue.preserved_path.is_none()
        }),
        "{status:?}"
    );
    assert_eq!(
        fixture
            .store
            .vault_handoffs_page(&ctx, &binding, None, 256)
            .await
            .unwrap()
            .len(),
        1
    );
    assert!(missing.exists());
    worker.shutdown().await.unwrap();
    fixture.runtime.shutdown().await.unwrap();
}

#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn returning_the_missing_capture_releases_purge_and_resumes_independent_trash() {
    use notarium_core::{
        ports::{ChangeKind, ChangeRead, ChangeReadResult, EntityId, PageLimit},
        receipt::ChangeCursor,
    };

    let fixture = Fixture::open().await;
    let old = fixture.create("purged", 135).await;
    let other = fixture.create("other", 136).await;
    let target = Path::new("purged.md");
    let other_path = fixture.root.join("other.md");
    let worker = fixture.start().await;
    ready(&mut worker.status(), |_| {
        disk_id(&fixture.root.join(target)).as_ref() == Some(&old)
            && disk_id(&other_path).as_ref() == Some(&other)
    })
    .await;
    worker.shutdown().await.unwrap();

    let ctx = context(&fixture.scope);
    fixture
        .store
        .delete_note(
            ctx.clone(),
            Mutation {
                identity: identity(&fixture.scope, 137),
                preconditions: Preconditions::default(),
                input: DeleteNote {
                    note: old,
                    disposition: DeleteDisposition::Purge,
                },
            },
        )
        .await
        .unwrap();
    let (record, slot, _) = capture_cases::capture_withdrawal(&fixture, target).await;
    let capture = fixture.root.join(slot);
    let saved = fixture.root.join(".saved");
    fs::rename(&capture, &saved).unwrap();
    let worker = fixture.start().await;
    let mut status = worker.status();
    let blocked = ready(&mut status, |_| true).await;
    assert!(blocked.conflicts.iter().any(|issue| {
        issue.path == "purged.md"
            && issue.reason == notarium_vault::ConflictReason::CaptureUnverified
            && issue.preserved_path.is_none()
    }));
    let binding = fixture.store.vault_binding(&ctx).await.unwrap().unwrap();
    let pending = fixture
        .store
        .vault_handoffs_page(&ctx, &binding, None, 256)
        .await
        .unwrap();
    assert_eq!(pending.len(), 1);
    assert!(record.with_extension("capture").exists());
    wait_for_quiet(&mut status).await;

    // Both names are hidden. The same inode returning to its journaled
    // slot must wake recovery without a visible edit or a manual scan.
    fs::rename(&saved, &capture).unwrap();
    let recovered = tokio::time::timeout(
        Duration::from_secs(8),
        ready(&mut status, |state| state.conflicts.is_empty()),
    )
    .await
    .unwrap_or_else(|_| panic!("the returned capture was missed: {:?}", status.borrow()));
    assert_eq!(recovered.cursor, blocked.cursor);
    assert!(!record.with_extension("capture").exists() && !capture.exists());
    assert!(
        fixture
            .store
            .vault_handoffs_page(&ctx, &binding, None, 256)
            .await
            .unwrap()
            .is_empty()
    );

    fs::remove_file(other_path).unwrap();
    let settled = tokio::time::timeout(
        Duration::from_secs(8),
        ready(&mut status, |state| state.cursor > recovered.cursor),
    )
    .await
    .unwrap_or_else(|_| panic!("independent Trash was blocked: {:?}", status.borrow()));
    assert_eq!(settled.cursor.get(), recovered.cursor.get() + 1);
    assert!(settled.conflicts.is_empty(), "{settled:?}");
    let log = ChangeRead::Log {
        after: ChangeCursor {
            scope: fixture.scope.clone(),
            after: recovered.cursor,
        },
        through: settled.cursor,
        limit: PageLimit::new(1).unwrap(),
    };
    let ChangeReadResult::Log(page) = fixture.store.read_changes(ctx, log).await.unwrap() else {
        panic!("expected the Trash event");
    };
    assert_eq!(page.changes.len(), 1);
    assert_eq!(page.changes[0].kind, ChangeKind::Trash);
    assert_eq!(page.changes[0].entity, EntityId::Note(other));
    worker.shutdown().await.unwrap();
    fixture.runtime.shutdown().await.unwrap();
}

#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_name_collision_does_not_hide_an_unclaimed_purge_inode() {
    let fixture = Fixture::open().await;
    let old = fixture.create("purged", 131).await;
    let original = fixture.root.join("purged.md");
    let worker = fixture.start().await;
    ready(&mut worker.status(), |_| {
        disk_id(&original) == Some(old.clone())
    })
    .await;
    worker.shutdown().await.unwrap();

    let first = fixture.root.join("Alias.md");
    let moved = fixture.root.join("alias.md");
    fs::write(&original, "# Start\n\nInitial words.\n").unwrap();
    assert!(disk_id(&original).is_none());
    fs::rename(&original, &moved).unwrap();
    let first_file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&first);
    let mut first_file = match first_file {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
            fixture.runtime.shutdown().await.unwrap();
            return;
        }
        Err(error) => panic!("cannot create the distinct case alias: {error}"),
    };
    std::io::Write::write_all(&mut first_file, b"# Unrelated Markdown\n").unwrap();
    drop(first_file);

    let ctx = context(&fixture.scope);
    let head = fixture
        .store
        .read_vault_note(&ctx, &old)
        .await
        .unwrap()
        .unwrap();
    fixture
        .store
        .delete_note(
            ctx.clone(),
            Mutation {
                identity: identity(&fixture.scope, 132),
                preconditions: Preconditions {
                    revision: Some(head.note.revision),
                    ..Default::default()
                },
                input: DeleteNote {
                    note: old.clone(),
                    disposition: DeleteDisposition::Purge,
                },
            },
        )
        .await
        .unwrap();
    let worker = fixture.start().await;
    ready(&mut worker.status(), |status| {
        status
            .conflicts
            .iter()
            .any(|issue| issue.path == "alias.md")
            && status
                .conflicts
                .iter()
                .any(|issue| issue.path == "Alias.md")
    })
    .await;
    let binding = fixture.store.vault_binding(&ctx).await.unwrap().unwrap();
    let retained = fixture
        .store
        .vault_handoffs_page(&ctx, &binding, None, 256)
        .await
        .unwrap()
        .iter()
        .any(|handoff| handoff.old_note == old);
    fs::remove_file(first).unwrap();
    ready(&mut worker.status(), |status| {
        status.conflicts.iter().any(|issue| {
            issue.path == "alias.md"
                && issue.reason == notarium_vault::ConflictReason::ClaimedPurgedIdentity
        })
    })
    .await;
    assert!(
        fixture
            .store
            .vault_observation_at(&ctx, &binding, "alias.md")
            .await
            .unwrap()
            .is_none()
    );
    assert!(disk_id(&moved).is_none());
    worker.shutdown().await.unwrap();
    fixture.runtime.shutdown().await.unwrap();
    assert!(
        retained,
        "a colliding spelling hid the remaining purged inode"
    );
}
#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn overlapping_conversion_and_purge_keep_both_handoffs() {
    const ARMOR: &str = include_str!("../../notarium-syntax/tests/fixtures/age-v1.asc");
    let fixture = Fixture::open().await;
    let converted = fixture.create("switch", 151).await;
    let retired = fixture.create("retired", 152).await;
    assert!(converted.as_str() < retired.as_str());
    let conversion_path = fixture.root.join("switch.md");
    let retired_path = fixture.root.join("retired.md");
    let worker = fixture.start().await;
    ready(&mut worker.status(), |_| {
        disk_id(&conversion_path) == Some(converted.clone())
            && disk_id(&retired_path) == Some(retired.clone())
    })
    .await;
    worker.shutdown().await.unwrap();

    let ctx = context(&fixture.scope);
    let conversion_base = fixture
        .store
        .read_vault_note(&ctx, &converted)
        .await
        .unwrap()
        .unwrap();
    let retired_base = fixture
        .store
        .read_vault_note(&ctx, &retired)
        .await
        .unwrap()
        .unwrap();
    fixture
        .store
        .mint_and_purge(
            ctx.clone(),
            Mutation {
                identity: identity(&fixture.scope, 153),
                preconditions: Preconditions {
                    revision: Some(conversion_base.note.revision.clone()),
                    ..Default::default()
                },
                input: MintAndPurge {
                    old_note: converted.clone(),
                    expected_revision: conversion_base.note.revision,
                    new_note: NoteId::from_bytes([153; 16]),
                    new_slug: Some("encrypted".into()),
                    encrypted_carrier: format!(
                        "---\nclass: encrypted-note\n---\n\x60\x60\x60age\n{ARMOR}\x60\x60\x60\n"
                    ),
                },
            },
        )
        .await
        .unwrap();
    fixture
        .store
        .delete_note(
            ctx.clone(),
            Mutation {
                identity: identity(&fixture.scope, 154),
                preconditions: Preconditions {
                    revision: Some(retired_base.note.revision),
                    ..Default::default()
                },
                input: DeleteNote {
                    note: retired.clone(),
                    disposition: DeleteDisposition::Purge,
                },
            },
        )
        .await
        .unwrap();

    let edited = "# A saved edit from the retired file\n";
    fs::write(&retired_path, edited).unwrap();
    fs::rename(&retired_path, &conversion_path).unwrap();
    let worker = fixture.start().await;
    ready(&mut worker.status(), |status| {
        status
            .conflicts
            .iter()
            .any(|issue| issue.path == "switch.md")
    })
    .await;
    let binding = fixture.store.vault_binding(&ctx).await.unwrap().unwrap();
    let handoffs = fixture
        .store
        .vault_handoffs_page(&ctx, &binding, None, 256)
        .await
        .unwrap();
    assert!(
        handoffs
            .iter()
            .any(|handoff| handoff.old_note == retired && handoff.new_note.is_none())
    );
    assert!(
        handoffs
            .iter()
            .any(|handoff| handoff.old_note == converted && handoff.new_note.is_some())
    );
    assert_eq!(fs::read_to_string(&conversion_path).unwrap(), edited);
    let mut status = worker.status();
    let before = status.borrow_and_update().work.clone();
    wait_for_quiet(&mut status).await;
    assert_eq!(status.borrow().work, before);
    worker.shutdown().await.unwrap();
    fixture.runtime.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_foreign_asserted_id_does_not_hide_the_purged_inode() {
    let fixture = Fixture::open().await;
    let old = fixture.create("purged", 141).await;
    let foreign = fixture.create("other", 142).await;
    let original = fixture.root.join("purged.md");
    let moved = fixture.root.join("moved.md");
    let fresh = fixture.root.join("fresh.md");
    let worker = fixture.start().await;
    ready(&mut worker.status(), |_| {
        disk_id(&original) == Some(old.clone())
    })
    .await;
    worker.shutdown().await.unwrap();

    let body = "# Old body after an external edit\n";
    let edited = carrier::materialize(body, DocClass::UserDoc, &foreign).unwrap();
    fs::write(&original, edited).unwrap();
    fs::rename(&original, &moved).unwrap();
    assert_eq!(disk_id(&moved), Some(foreign));

    let ctx = context(&fixture.scope);
    let head = fixture
        .store
        .read_vault_note(&ctx, &old)
        .await
        .unwrap()
        .unwrap();
    fixture
        .store
        .delete_note(
            ctx.clone(),
            Mutation {
                identity: identity(&fixture.scope, 143),
                preconditions: Preconditions {
                    revision: Some(head.note.revision),
                    ..Default::default()
                },
                input: DeleteNote {
                    note: old.clone(),
                    disposition: DeleteDisposition::Purge,
                },
            },
        )
        .await
        .unwrap();

    let worker = fixture.start().await;
    let mut status = worker.status();
    ready(&mut status, |status| {
        status.conflicts.iter().any(|issue| {
            issue.path == "moved.md"
                && issue.reason == notarium_vault::ConflictReason::ClaimedPurgedIdentity
        })
    })
    .await;
    let binding = fixture.store.vault_binding(&ctx).await.unwrap().unwrap();
    let retained = fixture
        .store
        .vault_handoffs_page(&ctx, &binding, None, 256)
        .await
        .unwrap()
        .iter()
        .any(|handoff| handoff.old_note == old);
    worker.shutdown().await.unwrap();

    fs::write(&moved, body).unwrap();
    fs::rename(&moved, &fresh).unwrap();
    let worker = fixture.start().await;
    ready(&mut worker.status(), |_| true).await;
    let reminted = fixture
        .store
        .vault_observation_at(&ctx, &binding, "fresh.md")
        .await
        .unwrap()
        .is_some();
    worker.shutdown().await.unwrap();
    fixture.runtime.shutdown().await.unwrap();
    assert!(
        retained,
        "another asserted ID hid the old inode from acknowledgement"
    );
    assert!(!reminted, "the same inode was imported at the second path");
    assert!(disk_id(&fresh).is_none());
}

const OPAQUE: &str = "---\nstatus: draft\nstatus: sent\n---\nOpaque body\n";

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn releasing_an_unpublishable_name_unblocks_the_waiting_folder_import() {
    retry_blocked_arrival("opaque.md/new.md", false).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn releasing_an_unpublishable_name_unblocks_the_waiting_note_import() {
    retry_blocked_arrival("opaque.md", false).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn releasing_an_unpublishable_name_unblocks_the_waiting_move() {
    retry_blocked_arrival("opaque.md", true).await;
}

async fn retry_blocked_arrival(relative: &str, moving: bool) {
    use notarium_vault::ConflictReason;
    let fixture = Fixture::open().await;
    let opaque = fixture.create_with_carrier("opaque", 62, OPAQUE).await;
    let body = "# Independent\n";
    let source = if moving {
        Some(fixture.create_with_carrier("source", 61, body).await)
    } else {
        None
    };
    let worker = fixture.start().await;
    let mut status = worker.status();
    ready(&mut status, |state| {
        state
            .conflicts
            .iter()
            .any(|issue| issue.path == "opaque.md")
    })
    .await;
    let path = fixture.root.join(relative);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    if moving {
        fs::rename(fixture.root.join("source.md"), &path).unwrap();
    } else {
        fs::write(&path, body).unwrap();
    }
    ready(&mut status, |state| {
        state
            .conflicts
            .iter()
            .any(|issue| issue.path == relative && issue.reason == ConflictReason::NameCollision)
    })
    .await;
    fixture
        .store
        .delete_note(
            context(&fixture.scope),
            Mutation {
                identity: identity(&fixture.scope, 63),
                preconditions: Preconditions::default(),
                input: DeleteNote {
                    note: opaque.clone(),
                    disposition: DeleteDisposition::Trash,
                },
            },
        )
        .await
        .unwrap();
    tokio::time::timeout(
        Duration::from_secs(8),
        ready(&mut status, |state| {
            state.conflicts.is_empty() && disk_id(&path).is_some()
        }),
    )
    .await
    .unwrap_or_else(|_| {
        panic!(
            "arrival at {relative} stayed blocked: {:?}",
            status.borrow()
        )
    });
    assert_ne!(disk_id(&path), Some(opaque));
    if let Some(source) = source {
        assert_eq!(disk_id(&path), Some(source));
    }
    assert!(fs::read_to_string(path).unwrap().ends_with(body));
    worker.shutdown().await.unwrap();
    fixture.runtime.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unpublishable_heads_and_invalid_utf8_are_local_conflicts_across_restart() {
    use notarium_vault::ConflictReason;
    let fixture = Fixture::open().await;
    fixture.create("broken", 61).await;
    let broken = fixture.root.join("broken.md");
    let worker = fixture.start().await;
    ready(&mut worker.status(), |_| broken.exists()).await;
    worker.shutdown().await.unwrap();

    fs::write(&broken, [0xff, 0x80]).unwrap();
    fixture.create_with_carrier("opaque", 62, OPAQUE).await;
    for tag in [63, 64] {
        let worker = fixture.start().await;
        let mut status = worker.status();
        let settled = ready(&mut status, |_| true).await;
        for path in ["broken.md", "opaque.md"] {
            assert!(
                settled
                    .conflicts
                    .iter()
                    .any(|issue| issue.path == path
                        && issue.reason == ConflictReason::InvalidCarrier),
                "{settled:?}"
            );
        }
        let slug = format!("healthy-{tag}");
        let id = fixture.create(&slug, tag).await;
        ready(&mut status, |_| {
            disk_id(&fixture.root.join(format!("{slug}.md"))) == Some(id.clone())
        })
        .await;
        assert_eq!(fs::read(&broken).unwrap(), [0xff, 0x80]);
        assert!(!fixture.root.join("opaque.md").exists());
        worker.shutdown().await.unwrap();
    }
    fixture.runtime.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_full_batch_sized_file_can_grow_an_identity_header_and_reopen() {
    let fixture = Fixture::open().await;
    let path = fixture.root.join("news.conflict-resolution.md");
    let size = 8 * 1024 * 1024;
    let mut source = String::from("# News\n\n");
    source.extend(std::iter::repeat_n('x', size - source.len()));
    fs::write(&path, &source).unwrap();
    let worker = fixture.start().await;
    let settled = ready(&mut worker.status(), |_| true).await;
    assert!(settled.conflicts.is_empty(), "{settled:?}");
    let id = disk_id(&path).unwrap();
    assert!(fs::read_to_string(&path).unwrap().ends_with(&source));
    assert!(fs::metadata(&path).unwrap().len() > size as u64);
    worker.shutdown().await.unwrap();

    let worker = fixture.start().await;
    let settled = ready(&mut worker.status(), |_| true).await;
    assert!(settled.conflicts.is_empty(), "{settled:?}");
    assert_eq!(disk_id(&path), Some(id));
    worker.shutdown().await.unwrap();
    fixture.runtime.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn offline_move_over_bound_note_does_not_overwrite_or_trash_displaced_note() {
    use notarium_core::ports::{ExternalObservation, ExternalObservationResult, ObservedContent};
    use notarium_vault::ConflictReason;

    let fixture = Fixture::open().await;
    let same_body = "# Shared body\n";
    let note_a = fixture.create_with_carrier("a", 121, same_body).await;
    let note_b = fixture.create_with_carrier("b", 122, same_body).await;
    let path_a = fixture.root.join("a.md");
    let path_b = fixture.root.join("b.md");
    let worker = fixture.start().await;
    ready(&mut worker.status(), |_| {
        disk_id(&path_a) == Some(note_a.clone()) && disk_id(&path_b) == Some(note_b.clone())
    })
    .await;
    worker.shutdown().await.unwrap();

    // Update A in canonical while B is moved on top of a.md offline.
    let ctx = context(&fixture.scope);
    let before_a = fixture
        .store
        .read_vault_note(&ctx, &note_a)
        .await
        .unwrap()
        .unwrap();
    let updated_a = "# Updated A\n";
    let update = fixture
        .store
        .accept_external_observation(
            ctx.clone(),
            Mutation {
                identity: identity(&fixture.scope, 123),
                preconditions: Preconditions::default(),
                input: ExternalObservation {
                    note: note_a.clone(),
                    observed_digest: ContentDigest::from_bytes(
                        *blake3::hash(updated_a.as_bytes()).as_bytes(),
                    ),
                    base_revision: before_a.note.revision,
                    disk_identity: ContentDigest::from_bytes([123; 32]),
                    content: ObservedContent::Carrier(updated_a.into()),
                },
            },
        )
        .await
        .unwrap();
    assert!(matches!(update, ExternalObservationResult::Committed(_)));

    fs::rename(&path_b, &path_a).unwrap();
    for _ in 0..2 {
        let worker = fixture.start().await;
        let settled = ready(&mut worker.status(), |_| true).await;
        assert!(
            settled
                .conflicts
                .iter()
                .any(|issue| issue.path == "a.md" && issue.reason == ConflictReason::NameCollision),
            "a.md must retain NameCollision: {settled:?}"
        );
        assert_eq!(disk_id(&path_a), Some(note_b.clone()));
        assert!(
            fixture
                .store
                .read_vault_note(&ctx, &note_b)
                .await
                .unwrap()
                .is_some(),
            "displaced note B must not be sent to Trash"
        );
        worker.shutdown().await.unwrap();
    }
    fixture.runtime.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reformatted_id_on_plain_base_updates_when_canonical_head_adds_frontmatter() {
    use notarium_core::ports::{ExternalObservation, ExternalObservationResult, ObservedContent};
    let fixture = Fixture::open().await;
    let base = "# Body\n";
    let note = fixture.create_with_carrier("reformat", 124, base).await;
    let path = fixture.root.join("reformat.md");
    let worker = fixture.start().await;
    ready(&mut worker.status(), |_| {
        disk_id(&path) == Some(note.clone())
    })
    .await;
    worker.shutdown().await.unwrap();

    // Canonical head advances from headerless r1 to frontmatter-bearing r2.
    let ctx = context(&fixture.scope);
    let before = fixture
        .store
        .read_vault_note(&ctx, &note)
        .await
        .unwrap()
        .unwrap();
    let head_r2 = "---\ntags: [work]\n---\n# Body\n";
    let update = fixture
        .store
        .accept_external_observation(
            ctx,
            Mutation {
                identity: identity(&fixture.scope, 125),
                preconditions: Preconditions::default(),
                input: ExternalObservation {
                    note: note.clone(),
                    observed_digest: ContentDigest::from_bytes(
                        *blake3::hash(head_r2.as_bytes()).as_bytes(),
                    ),
                    base_revision: before.note.revision,
                    disk_identity: ContentDigest::from_bytes([125; 32]),
                    content: ObservedContent::Carrier(head_r2.into()),
                },
            },
        )
        .await
        .unwrap();
    assert!(matches!(update, ExternalObservationResult::Committed(_)));

    // Editor reformatted the YAML identity line without quotes on disk (still base r1).
    fs::write(
        &path,
        format!("---\n{VAULT_IDENTITY_FIELD}: {note}\n---\n# Body\n"),
    )
    .unwrap();

    let worker = fixture.start().await;
    let settled = ready(&mut worker.status(), |_| {
        fs::read_to_string(&path).is_ok_and(|text| text.contains("tags: [work]"))
    })
    .await;
    assert!(settled.conflicts.is_empty(), "{settled:?}");
    assert_eq!(disk_id(&path), Some(note));
    worker.shutdown().await.unwrap();
    fixture.runtime.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn excessive_folder_depth_is_bounded_without_creating_canonical_folders() {
    use notarium_vault::ConflictReason;

    let fixture = Fixture::open().await;
    let mut deep = fixture.root.clone();
    for index in 0..(notarium_core::model::MAX_FOLDER_DEPTH + 2) {
        deep.push(format!("d{index}"));
    }
    fs::create_dir_all(&deep).unwrap();
    fs::write(deep.join("leaf.md"), "# Too deep\n").unwrap();

    let worker = fixture.start().await;
    let settled = ready(&mut worker.status(), |_| true).await;
    assert!(
        settled
            .conflicts
            .iter()
            .any(|issue| issue.reason == ConflictReason::UnsafePath),
        "expected UnsafePath for directory beyond MAX_FOLDER_DEPTH: {settled:?}"
    );
    let folder_count = fixture
        .store
        .execute_diagnostic_read_sql_for_test(
            None,
            &format!(
                "SELECT COUNT(*) FROM folder_heads WHERE space_id = '{}' AND is_root = 0",
                fixture.scope.space_id.as_str()
            ),
        )
        .await
        .unwrap();
    assert_eq!(
        folder_count, 0,
        "directories exceeding MAX_FOLDER_DEPTH must not commit empty canonical folders"
    );
    worker.shutdown().await.unwrap();
    fixture.runtime.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn move_with_opaque_frontmatter_edit_retains_known_binding_and_wakes_waiters() {
    use notarium_vault::ConflictReason;

    let fixture = Fixture::open().await;
    let note1 = fixture.create("a", 141).await;
    let note2 = fixture.create("c", 142).await;
    let path_a = fixture.root.join("a.md");
    let path_b = fixture.root.join("b.md");
    let path_c = fixture.root.join("c.md");
    let worker = fixture.start().await;
    let mut status = worker.status();
    ready(&mut status, |_| {
        disk_id(&path_a) == Some(note1.clone()) && disk_id(&path_c) == Some(note2.clone())
    })
    .await;

    // Move a.md -> b.md with explicit YAML key syntax (`? status`) that passes
    // carrier::inspect so move_vault_note commits, then prepare_edit rejects
    // rewriting with FmNotWritable -> InvalidCarrier and returns Ok(None).
    fs::rename(&path_a, &path_b).unwrap();
    fs::write(
        &path_b,
        format!("---\n{VAULT_IDENTITY_FIELD}: {note1}\n? status\n: draft\n---\n# Edited\n"),
    )
    .unwrap();
    let settled = ready(&mut status, |s| {
        s.conflicts
            .iter()
            .any(|issue| issue.path == "b.md" && issue.reason == ConflictReason::InvalidCarrier)
    })
    .await;
    assert!(
        settled
            .conflicts
            .iter()
            .any(|issue| issue.path == "b.md" && issue.reason == ConflictReason::InvalidCarrier),
        "{settled:?}"
    );

    // Move note1 away to d and note2 onto b in canonical. Because b.md stayed
    // tracked in self.known, note2 waits cleanly without clobbering note1's
    // diagnostic on b.md with NameCollision.
    let seq1 = fixture.rename(&note1, "d", 143).await;
    let seq2 = fixture.rename(&note2, "b", 144).await;
    let settled = ready(&mut status, |s| s.cursor >= seq1.max(seq2)).await;
    assert!(
        !settled
            .conflicts
            .iter()
            .any(|issue| issue.path == "b.md" && issue.reason == ConflictReason::NameCollision),
        "note2 must wait behind note1's binding instead of clobbering b.md with NameCollision: {settled:?}"
    );

    // Restoring note1's base content lets note1 publish to d.md and wakes note2 onto b.md.
    fs::write(
        &path_b,
        format!("---\n\"notarium-id\": \"{note1}\"\n---\n# Start\n\nInitial words.\n"),
    )
    .unwrap();
    let path_d = fixture.root.join("d.md");
    ready(&mut status, |_| {
        disk_id(&path_d) == Some(note1.clone()) && disk_id(&path_b) == Some(note2.clone())
    })
    .await;
    assert_eq!(disk_id(&path_d), Some(note1));
    assert_eq!(disk_id(&path_b), Some(note2));
    worker.shutdown().await.unwrap();
    fixture.runtime.shutdown().await.unwrap();
}
