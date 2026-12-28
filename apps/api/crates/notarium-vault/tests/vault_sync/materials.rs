use super::*;
use notarium_canonical::{CreateFolderSpec, UpdateSpaceSchema};
use notarium_core::{
    ids::RevisionId,
    model::Lifecycle,
    query::{FieldSchema, FieldType, ScalarType},
};
use notarium_vault::test_support::materials::{FIELDS_SCHEMA_PATH, schema_yaml};

async fn filtered_worker(fixture: &Fixture) -> VaultSupervisor {
    let reader = SpaceContext::new(
        EngineAuthContext::for_human(VerifiedHuman::attest(
            principal(),
            GrantId::from_bytes([15; 16]),
            BTreeMap::from([(
                fixture.scope.space_id.clone(),
                SpaceGrant {
                    role: SpaceRole::Editor,
                    read_classes: [DocClass::EncryptedNote].into(),
                    write_classes: [DocClass::EncryptedNote].into(),
                    project_root: None,
                },
            )]),
            false,
        )),
        fixture.scope.clone(),
        context(&fixture.scope).budget,
    )
    .unwrap();
    VaultSupervisor::start(
        fixture.roots.clone(),
        fixture.store.clone(),
        VaultConfig {
            context: reader,
            owned_abilities: vec![],
            live_collaboration: None,
            replace_binding: false,
        },
    )
    .await
    .unwrap()
}

#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn filtered_feed_does_not_rescan_a_blocked_schema_directory() {
    use std::time::UNIX_EPOCH;
    let fixture = Fixture::open().await;
    let blocker = fixture.root.join(".NOTARIUM");
    fs::create_dir(&blocker).unwrap();
    let (through, fields) = create_due_schema(&fixture).await;
    let worker = filtered_worker(&fixture).await;
    let mut status = worker.status();
    let blocked = ready(&mut status, |state| state.cursor >= through).await;
    assert!(!blocked.conflicts.is_empty());
    let root = fs::File::open(&fixture.root).unwrap();
    root.set_times(fs::FileTimes::new().set_accessed(UNIX_EPOCH))
        .unwrap();
    fixture.create("ordinary", 73).await;
    ready(&mut status, |state| state.cursor > blocked.cursor).await;
    assert_eq!(root.metadata().unwrap().accessed().unwrap(), UNIX_EPOCH);
    fs::remove_dir(blocker).unwrap();
    let projection = fixture.root.join(FIELDS_SCHEMA_PATH);
    ready(&mut status, |state| {
        state.conflicts.is_empty() && projection.is_file()
    })
    .await;
    assert_eq!(
        fs::read_to_string(projection).unwrap(),
        schema_yaml(&fields)
    );
    worker.shutdown().await.unwrap();
    fixture.runtime.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn space_schema_tracks_updates_when_the_carrier_event_is_filtered_out() {
    let fixture = Fixture::open().await;
    let worker = filtered_worker(&fixture).await;
    let mut status = worker.status();
    ready(&mut status, |_| true).await;
    let projection = fixture.root.join(FIELDS_SCHEMA_PATH);
    assert!(!projection.exists());
    let (through, fields) = create_due_schema(&fixture).await;
    ready(&mut status, |state| state.cursor >= through).await;
    assert!(!fixture.root.join("fields.md").exists());
    assert_eq!(
        fs::read_to_string(projection).unwrap(),
        schema_yaml(&fields)
    );
    worker.shutdown().await.unwrap();
    fixture.runtime.shutdown().await.unwrap();
}

#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn filtered_feed_does_not_reread_a_manually_edited_schema_after_purge() {
    use notarium_vault::ConflictReason;
    use std::time::UNIX_EPOCH;

    let fixture = Fixture::open().await;
    let (mut through, fields) = create_due_schema(&fixture).await;
    let worker = filtered_worker(&fixture).await;
    let mut status = worker.status();
    ready(&mut status, |state| state.cursor >= through).await;
    let projection = fixture.root.join(FIELDS_SCHEMA_PATH);
    let manual = schema_yaml(&fields).replace("date", "bool");
    fs::write(&projection, &manual).unwrap();
    let conflicted = |state: &VaultStatus| {
        state.conflicts.iter().any(|issue| {
            issue.path == FIELDS_SCHEMA_PATH && issue.reason == ConflictReason::ReservedMaterial
        })
    };
    ready(&mut status, conflicted).await;
    for (tag, disposition) in [
        (70, DeleteDisposition::Trash),
        (71, DeleteDisposition::Purge),
    ] {
        through = fixture
            .store
            .delete_note(
                context(&fixture.scope),
                Mutation {
                    identity: identity(&fixture.scope, tag),
                    preconditions: Preconditions::default(),
                    input: DeleteNote {
                        note: NoteId::from_bytes([69; 16]),
                        disposition,
                    },
                },
            )
            .await
            .unwrap()
            .receipt
            .seq();
        let settled = ready(&mut status, |state| state.cursor >= through).await;
        assert!(conflicted(&settled), "{settled:?}");
    }

    // Let the watcher drain the earlier file events before measuring SQL-only work.
    wait_for_quiet(&mut status).await;
    let before = status.borrow().cursor;
    let file = fs::File::open(&projection).unwrap();
    file.set_times(fs::FileTimes::new().set_accessed(UNIX_EPOCH))
        .unwrap();
    fixture.create("ordinary", 73).await;
    let settled = ready(&mut status, |state| state.cursor > before).await;
    assert!(conflicted(&settled), "{settled:?}");
    assert_eq!(file.metadata().unwrap().accessed().unwrap(), UNIX_EPOCH);
    assert_eq!(fs::read_to_string(&projection).unwrap(), manual);

    fs::remove_file(&projection).unwrap();
    ready(&mut status, |state| !conflicted(state)).await;
    assert!(!projection.exists());
    worker.shutdown().await.unwrap();
    fixture.runtime.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn releasing_an_edited_schema_publishes_the_new_fingerprint() {
    let fixture = Fixture::open().await;
    let (through, mut fields) = create_due_schema(&fixture).await;
    let worker = fixture.start().await;
    let mut status = worker.status();
    let path = fixture.root.join(FIELDS_SCHEMA_PATH);
    ready(&mut status, |state| {
        state.cursor >= through && path.exists()
    })
    .await;
    fs::write(&path, "manual: true\n").unwrap();
    ready(&mut status, |state| {
        state
            .conflicts
            .iter()
            .any(|issue| issue.path == FIELDS_SCHEMA_PATH)
    })
    .await;
    let ctx = context(&fixture.scope);
    let current = fixture
        .store
        .read_vault_schema(&ctx)
        .await
        .unwrap()
        .unwrap();
    fields.get_mut("due").unwrap().nullable = true;
    let committed = fixture
        .store
        .update_space_schema(
            ctx,
            Mutation {
                identity: identity(&fixture.scope, 70),
                preconditions: Preconditions::default(),
                input: UpdateSpaceSchema {
                    schema_note: NoteId::from_bytes([69; 16]),
                    parent: None,
                    slug: "fields".into(),
                    carrier: "# Updated fields\n".into(),
                    schema: fields.clone(),
                    expected_schema_revision: Some(current.revision),
                },
            },
        )
        .await
        .unwrap();
    let blocked = ready(&mut status, |state| state.cursor >= committed.receipt.seq()).await;
    assert!(
        blocked
            .conflicts
            .iter()
            .any(|issue| issue.path == FIELDS_SCHEMA_PATH)
    );
    assert_eq!(fs::read_to_string(&path).unwrap(), "manual: true\n");

    fs::remove_file(&path).unwrap();
    let settled = ready(&mut status, |state| {
        state.conflicts.is_empty() && path.exists()
    })
    .await;
    assert_eq!(settled.cursor, committed.receipt.seq());
    assert_eq!(fs::read_to_string(path).unwrap(), schema_yaml(&fields));
    worker.shutdown().await.unwrap();
    fixture.runtime.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_owned_skill_can_change_only_its_filename_case() {
    let fixture = Fixture::open().await;
    let skill = create_skill(&fixture, None).await;
    let old = fixture.root.join(".abilities/audit.md");
    let new = fixture.root.join(".abilities/Audit.md");
    let worker = start_with_skill(&fixture, &skill).await;
    let mut status = worker.status();
    ready(&mut status, |_| old.exists()).await;
    let bytes = fs::read(&old).unwrap();
    let through = recapitalize_skill(&fixture, &skill).await;
    let state = ready(&mut status, |state| state.cursor >= through).await;
    assert!(state.conflicts.is_empty(), "{state:?}");
    let names = fs::read_dir(new.parent().unwrap())
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .collect::<Vec<_>>();
    assert_eq!(names, ["Audit.md"]);
    assert_eq!(fs::read(new).unwrap(), bytes);
    worker.shutdown().await.unwrap();
    fixture.runtime.shutdown().await.unwrap();
}

async fn recapitalize_skill(fixture: &Fixture, skill: &NoteId) -> SpaceSeq {
    fixture
        .store
        .rename_note(
            human_context(&fixture.scope, true),
            Mutation {
                identity: identity(&fixture.scope, 73),
                preconditions: Preconditions::default(),
                input: notarium_core::ports::RenameNote {
                    plan: None,
                    note: skill.clone(),
                    slug: "Audit".into(),
                    title: None,
                },
            },
        )
        .await
        .unwrap()
        .receipt
        .seq()
}

#[cfg(unix)]
async fn journal_skill_withdrawal(fixture: &Fixture, path: &Path) -> PathBuf {
    use notarium_vault::filesystem::VaultDir;

    let binding = fixture
        .store
        .vault_binding(&context(&fixture.scope))
        .await
        .unwrap()
        .unwrap();
    let directory = fixture
        .roots
        .data_root()
        .root()
        .join(format!("vault-materials-{}", binding.scope.space_id))
        .join(binding.generation.to_hex());
    let record_path = fs::read_dir(directory)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .find(|path| {
            path.extension().is_some_and(|ext| ext == "material")
                && path
                    .file_name()
                    .unwrap()
                    .as_encoded_bytes()
                    .starts_with(b"ability-")
        })
        .unwrap();
    let slot = VaultDir::operation_slot(path, "0202020202020202").unwrap();
    let mut record: serde_json::Value =
        serde_json::from_slice(&fs::read(&record_path).unwrap()).unwrap();
    assert!(record["pending"].is_null());
    assert!(!record["current"].is_null());
    record["pending"] = serde_json::json!({"Ready": {"slot": slot, "next": null}});
    fs::write(record_path, serde_json::to_vec(&record).unwrap()).unwrap();
    slot
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn releasing_an_interrupted_withdrawal_retries_the_skill_case_rename() {
    let fixture = Fixture::open().await;
    let skill = create_skill(&fixture, None).await;
    let old = Path::new(".abilities/audit.md");
    let parent = fixture.root.join(old.parent().unwrap());
    let new = Path::new(".abilities/Audit.md");
    let worker = start_with_skill(&fixture, &skill).await;
    ready(&mut worker.status(), |_| fixture.root.join(old).is_file()).await;
    worker.shutdown().await.unwrap();
    journal_skill_withdrawal(&fixture, old).await;

    let aside = fixture.root.with_file_name("held-abilities");
    fs::rename(&parent, &aside).unwrap();
    fs::write(&parent, b"temporarily blocked").unwrap();
    let through = recapitalize_skill(&fixture, &skill).await;
    let worker = start_with_skill(&fixture, &skill).await;
    let mut status = worker.status();
    ready(&mut status, |state| {
        state.cursor >= through
            && state
                .conflicts
                .iter()
                .any(|issue| issue.path == ".abilities/Audit.md")
    })
    .await;

    fs::remove_file(&parent).unwrap();
    fs::rename(aside, &parent).unwrap();
    ready(&mut status, |state| {
        state
            .conflicts
            .iter()
            .all(|issue| issue.path != ".abilities/Audit.md" && issue.path != ".abilities/audit.md")
            && fs::read_dir(&parent).is_ok_and(|mut entries| {
                entries.any(|entry| entry.unwrap().file_name() == "Audit.md")
            })
    })
    .await;
    assert_eq!(fs::read_to_string(fixture.root.join(new)).unwrap(), SKILL);
    worker.shutdown().await.unwrap();
    fixture.runtime.shutdown().await.unwrap();
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn releasing_an_editor_file_created_after_withdrawal_retries_the_skill_case_rename() {
    use notarium_vault::filesystem::Withdrawal;

    let fixture = Fixture::open().await;
    let skill = create_skill(&fixture, None).await;
    let old = Path::new(".abilities/audit.md");
    let new = fixture.root.join(".abilities/Audit.md");
    let worker = start_with_skill(&fixture, &skill).await;
    ready(&mut worker.status(), |_| fixture.root.join(old).is_file()).await;
    worker.shutdown().await.unwrap();

    let slot = journal_skill_withdrawal(&fixture, old).await;
    let vault = fixture.roots.vault().unwrap();
    let expected = vault.read(old, SKILL.len()).unwrap().unwrap().stamp;
    assert!(matches!(
        vault.withdraw(old, &slot, &expected).unwrap(),
        Withdrawal::Captured(_)
    ));
    fs::write(&new, b"editor").unwrap();
    let through = recapitalize_skill(&fixture, &skill).await;
    let worker = start_with_skill(&fixture, &skill).await;
    let mut status = worker.status();
    let blocked = ready(&mut status, |state| state.cursor >= through).await;
    assert!(
        blocked
            .conflicts
            .iter()
            .any(|issue| issue.path == ".abilities/Audit.md"),
        "{blocked:?}"
    );
    assert!(
        blocked
            .conflicts
            .iter()
            .all(|issue| issue.path != ".abilities/audit.md")
    );
    assert_eq!(fs::read(&new).unwrap(), b"editor");

    fs::remove_file(&new).unwrap();
    ready(&mut status, |state| {
        state
            .conflicts
            .iter()
            .all(|issue| issue.path != ".abilities/Audit.md")
            && fs::read_to_string(&new).is_ok_and(|bytes| bytes == SKILL)
    })
    .await;
    worker.shutdown().await.unwrap();
    fixture.runtime.shutdown().await.unwrap();
}

async fn create_due_schema(fixture: &Fixture) -> (SpaceSeq, BTreeMap<String, FieldSchema>) {
    let fields = BTreeMap::from([(
        "due".into(),
        FieldSchema {
            kind: FieldType::Scalar(ScalarType::Date),
            nullable: false,
        },
    )]);
    let updated = fixture
        .store
        .update_space_schema(
            context(&fixture.scope),
            Mutation {
                identity: identity(&fixture.scope, 69),
                preconditions: Preconditions::default(),
                input: UpdateSpaceSchema {
                    schema_note: NoteId::from_bytes([69; 16]),
                    parent: None,
                    slug: "fields".into(),
                    carrier: "# Fields\n".into(),
                    schema: fields.clone(),
                    expected_schema_revision: None,
                },
            },
        )
        .await
        .unwrap();
    (updated.receipt.seq(), fields)
}

const SKILL: &str = "---\nclass: skill\nkind: skill\nname: audit\n---\n# Audit\n";

async fn create_skill(fixture: &Fixture, project: Option<FolderId>) -> NoteId {
    create_audit_skill(fixture, project, 70, SKILL).await
}

async fn create_audit_skill(
    fixture: &Fixture,
    project: Option<FolderId>,
    tag: u8,
    carrier: &str,
) -> NoteId {
    let ability = NoteId::from_bytes([tag; 16]);
    fixture
        .store
        .create_note_at(
            human_context(&fixture.scope, true),
            Mutation {
                identity: identity(&fixture.scope, tag),
                preconditions: Preconditions::default(),
                input: CreateNoteAt {
                    note: ability.clone(),
                    destination: NoteDestination::EnsureSuffix {
                        base: project,
                        suffix: ".abilities".into(),
                    },
                    slug: "audit".into(),
                    class: DocClass::Skill,
                    carrier: carrier.into(),
                    folder_page: false,
                },
            },
        )
        .await
        .unwrap();
    ability
}

async fn start_with_skill(fixture: &Fixture, ability: &NoteId) -> VaultSupervisor {
    start_with_skills(fixture, vec![ability.clone()]).await
}

async fn start_with_skills(fixture: &Fixture, owned_abilities: Vec<NoteId>) -> VaultSupervisor {
    VaultSupervisor::start(
        fixture.roots.clone(),
        fixture.store.clone(),
        VaultConfig {
            context: context(&fixture.scope),
            owned_abilities,
            live_collaboration: None,
            replace_binding: false,
        },
    )
    .await
    .unwrap()
}

#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn polling_reports_a_manual_schema_even_before_the_first_publication() {
    use std::os::unix::fs::PermissionsExt;

    let fixture = Fixture::open().await;
    let Some(blocked) = block_native_watch(&fixture) else {
        fixture.runtime.shutdown().await.unwrap();
        return;
    };
    let worker = fixture.start().await;
    let mut status = worker.status();
    let before = ready(&mut status, |_| true).await;
    let schema = fixture.root.join(FIELDS_SCHEMA_PATH);
    fs::create_dir_all(schema.parent().unwrap()).unwrap();
    fs::write(&schema, "manual: true\n").unwrap();
    let reported = tokio::time::timeout(
        Duration::from_secs(8),
        ready(&mut status, |state| {
            state.conflicts.iter().any(|issue| {
                issue.path == FIELDS_SCHEMA_PATH
                    && issue.reason == notarium_vault::ConflictReason::ReservedMaterial
            })
        }),
    )
    .await;
    assert_eq!(
        reported.expect("missing schema conflict").cursor,
        before.cursor
    );
    let (through, fields) = create_due_schema(&fixture).await;
    ready(&mut status, |state| state.cursor >= through).await;
    assert_eq!(fs::read_to_string(&schema).unwrap(), "manual: true\n");

    // Releasing the name must resume publication without another commit.
    fs::remove_file(&schema).unwrap();
    let published = tokio::time::timeout(
        Duration::from_secs(8),
        ready(&mut status, |state| {
            schema.is_file()
                && !state
                    .conflicts
                    .iter()
                    .any(|issue| issue.path == FIELDS_SCHEMA_PATH)
        }),
    )
    .await;
    worker.shutdown().await.unwrap();
    fs::set_permissions(&blocked, fs::Permissions::from_mode(0o700)).unwrap();
    assert_eq!(published.expect("schema was not published").cursor, through);
    assert_eq!(fs::read_to_string(&schema).unwrap(), schema_yaml(&fields));
    fixture.runtime.shutdown().await.unwrap();
}

#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn polling_reports_skill_and_schema_edits_with_unchanged_mtime() {
    use notarium_vault::ConflictReason;
    use std::{io::Write, os::unix::fs::PermissionsExt};

    let fixture = Fixture::open().await;
    let ability = create_skill(&fixture, None).await;
    let (through, fields) = create_due_schema(&fixture).await;
    let worker = start_with_skill(&fixture, &ability).await;
    ready(&mut worker.status(), |state| state.cursor >= through).await;
    worker.shutdown().await.unwrap();

    // Start polling with both files already published so no creation echo
    // can trigger a drift check. Keep the sibling inaccessible throughout.
    let Some(blocked) = block_native_watch(&fixture) else {
        fixture.runtime.shutdown().await.unwrap();
        return;
    };
    let worker = start_with_skill(&fixture, &ability).await;
    let mut status = worker.status();
    let before = ready(&mut status, |_| true).await;
    assert!(before.conflicts.iter().any(|issue| issue.path == "blocked"));
    let schema = schema_yaml(&fields);
    let edits = [
        (".abilities/audit.md", SKILL.replace("# Audit", "# Other")),
        (FIELDS_SCHEMA_PATH, schema.replace("date", "bool")),
    ];
    for (relative, edited) in &edits {
        assert!(!before.conflicts.iter().any(|issue| issue.path == *relative));
        let path = fixture.root.join(relative);
        let original = fs::read_to_string(&path).unwrap();
        assert_ne!(&original, edited);
        assert_eq!(original.len(), edited.len());
        let mut file = fs::OpenOptions::new().write(true).open(&path).unwrap();
        let mtime = file.metadata().unwrap().modified().unwrap();
        file.write_all(edited.as_bytes()).unwrap();
        file.set_times(fs::FileTimes::new().set_modified(mtime))
            .unwrap();
        assert_eq!(file.metadata().unwrap().modified().unwrap(), mtime);
    }

    let observed = tokio::time::timeout(
        Duration::from_secs(8),
        ready(&mut status, |state| {
            edits.iter().all(|(relative, _)| {
                state.conflicts.iter().any(|issue| {
                    issue.path == *relative && issue.reason == ConflictReason::ReservedMaterial
                })
            })
        }),
    )
    .await;
    let last = status.borrow().clone();
    worker.shutdown().await.unwrap();
    fs::set_permissions(&blocked, fs::Permissions::from_mode(0o700)).unwrap();
    let observed = observed.unwrap_or_else(|_| panic!("missing reserved conflicts: {last:?}"));
    assert_eq!(observed.cursor, before.cursor);
    for (relative, edited) in edits {
        let path = fixture.root.join(relative);
        assert_eq!(fs::read_to_string(path).unwrap(), edited);
    }
    fixture.runtime.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn restoring_a_manually_edited_skill_finishes_its_pending_unbind() {
    let fixture = Fixture::open().await;
    let ability = create_skill(&fixture, None).await;
    let worker = start_with_skill(&fixture, &ability).await;
    let relative = ".abilities/audit.md";
    let path = fixture.root.join(relative);
    ready(&mut worker.status(), |_| path.exists()).await;
    worker.shutdown().await.unwrap();

    fs::write(&path, "manual edit").unwrap();
    let unbound = fixture.start().await;
    let mut status = unbound.status();
    ready(&mut status, |state| {
        state.conflicts.iter().any(|issue| issue.path == relative)
    })
    .await;
    assert_eq!(fs::read_to_string(&path).unwrap(), "manual edit");
    // Restore the exact witnessed bytes without replacing the inode.
    fs::write(&path, SKILL).unwrap();
    ready(&mut status, |state| {
        !state.conflicts.iter().any(|issue| issue.path == relative)
    })
    .await;
    assert!(!path.exists());
    unbound.shutdown().await.unwrap();
    fixture.runtime.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_skill_can_reclaim_its_path_after_a_manual_edit_and_a_successor() {
    reclaim_skill_path(true).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn restoring_a_skill_in_place_clears_an_unpublished_successors_conflict() {
    reclaim_skill_path(false).await;
}

async fn reclaim_skill_path(publish_successor: bool) {
    let fixture = Fixture::open().await;
    let relative = ".abilities/audit.md";
    let path = fixture.root.join(relative);
    let saved = fixture.root.parent().unwrap().join("saved.md");
    let original = create_skill(&fixture, None).await;
    let worker = start_with_skill(&fixture, &original).await;
    ready(&mut worker.status(), |_| path.exists()).await;
    worker.shutdown().await.unwrap();
    assert_eq!(fs::read_to_string(&path).unwrap(), SKILL);

    let transition = async |note: &NoteId, disposition, tag| {
        fixture
            .store
            .delete_note(
                human_context(&fixture.scope, true),
                Mutation {
                    identity: identity(&fixture.scope, tag),
                    preconditions: Preconditions::default(),
                    input: DeleteNote {
                        note: note.clone(),
                        disposition,
                    },
                },
            )
            .await
            .unwrap();
    };
    fs::write(&path, "manual edit").unwrap();
    transition(&original, DeleteDisposition::Trash, 71).await;
    let replacement = format!("{SKILL}Second owner.\n");
    let successor = create_audit_skill(&fixture, None, 69, &replacement).await;
    // The watcher visits the successor before the pending withdrawal.
    assert!(successor < original);
    let worker = start_with_skill(&fixture, &successor).await;
    let mut status = worker.status();
    let blocked = ready(&mut status, |_| true).await;
    assert!(blocked.conflicts.iter().any(|issue| issue.path == relative));
    assert_eq!(fs::read_to_string(&path).unwrap(), "manual edit");
    if publish_successor {
        fs::rename(&path, &saved).unwrap();
        tokio::time::timeout(Duration::from_secs(10), async {
            ready(&mut status, |state| {
                state.conflicts.is_empty()
                    && fs::read_to_string(&path).is_ok_and(|text| text == replacement)
            })
            .await;
        })
        .await
        .expect("the successor must publish when the manual edit is moved away");
        let reassigned = status.borrow().clone();
        assert!(reassigned.conflicts.is_empty(), "{reassigned:?}");
    }
    worker.shutdown().await.unwrap();

    if !publish_successor {
        // Undo the edit on the witnessed inode while the successor is still blocked.
        fs::write(&path, SKILL).unwrap();
    }
    transition(&successor, DeleteDisposition::Trash, 72).await;
    transition(&original, DeleteDisposition::Restore, 73).await;
    let worker = start_with_skill(&fixture, &original).await;
    let restored = ready(&mut worker.status(), |_| true).await;
    assert!(restored.conflicts.is_empty(), "{restored:?}");
    assert_eq!(fs::read_to_string(&path).unwrap(), SKILL);
    if publish_successor {
        assert_eq!(fs::read_to_string(&saved).unwrap(), "manual edit");
    }
    worker.shutdown().await.unwrap();
    fixture.runtime.shutdown().await.unwrap();
}

pub(super) async fn create_project(fixture: &Fixture) -> (FolderId, RevisionId) {
    create_named_project(fixture, 62, "project").await
}

async fn create_named_project(fixture: &Fixture, tag: u8, slug: &str) -> (FolderId, RevisionId) {
    let project = FolderId::from_bytes([tag; 16]);
    let (_, revision, _) = fixture
        .store
        .create_folder(CreateFolderSpec {
            scope: fixture.scope.clone(),
            active_epoch: LeaseEpoch::new(1).unwrap(),
            folder_id: project.clone(),
            parent: None,
            slug: slug.into(),
            display_name: "Project".into(),
            is_project: true,
            project_slug: Some(slug.into()),
            actor: principal(),
            timestamp: None,
        })
        .await
        .unwrap();
    (project, revision)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn offline_project_swap_transfers_same_named_skills() {
    project_swap(false).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn offline_project_swap_preserves_a_manual_skill_edit() {
    project_swap(true).await;
}

async fn project_swap(manual_edit: bool) {
    use notarium_core::ports::RenameProject;

    let fixture = Fixture::open().await;
    let (a, _) = create_named_project(&fixture, 62, "alpha").await;
    let (b, _) = create_named_project(&fixture, 63, "beta").await;
    let second = format!("{SKILL}Second project.\n");
    let skills = vec![
        create_skill(&fixture, Some(a.clone())).await,
        create_audit_skill(&fixture, Some(b.clone()), 71, &second).await,
    ];
    let alpha = "alpha/.abilities/audit.md";
    let first_path = fixture.root.join(alpha);
    let second_path = fixture.root.join("beta/.abilities/audit.md");
    let worker = start_with_skills(&fixture, skills.clone()).await;
    ready(&mut worker.status(), |_| true).await;
    worker.shutdown().await.unwrap();
    assert_eq!(fs::read_to_string(&first_path).unwrap(), SKILL);
    assert_eq!(fs::read_to_string(&second_path).unwrap(), second);

    let rename = async |folder, name: &str, tag| {
        fixture
            .store
            .rename_project(
                human_context(&fixture.scope, true),
                Mutation {
                    identity: identity(&fixture.scope, tag),
                    preconditions: Preconditions::default(),
                    input: RenameProject {
                        folder,
                        project_slug: Some(name.into()),
                        display_name: None,
                    },
                },
            )
            .await
            .unwrap()
            .receipt()
            .unwrap()
            .seq()
    };
    rename(a.clone(), "temporary", 72).await;
    rename(b, "alpha", 73).await;
    let through = rename(a, "beta", 74).await;
    if manual_edit {
        fs::write(&first_path, "manual edit").unwrap();
    }

    let worker = start_with_skills(&fixture, skills).await;
    let mut status = worker.status();
    if manual_edit {
        let blocked = ready(&mut status, |state| state.cursor >= through).await;
        assert!(blocked.conflicts.iter().any(|issue| issue.path == alpha));
        assert_eq!(fs::read_to_string(&first_path).unwrap(), "manual edit");
        fs::write(&first_path, SKILL).unwrap();
    }
    tokio::time::timeout(
        Duration::from_secs(8),
        ready(&mut status, |state| {
            state.cursor >= through && state.conflicts.is_empty()
        }),
    )
    .await
    .unwrap_or_else(|_| panic!("project swap did not settle: {:?}", status.borrow()));
    assert_eq!(fs::read_to_string(first_path).unwrap(), second);
    assert_eq!(fs::read_to_string(second_path).unwrap(), SKILL);
    worker.shutdown().await.unwrap();
    fixture.runtime.shutdown().await.unwrap();
}

#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn recreating_a_moved_project_reports_its_missing_skill() {
    assert_missing_project_skill(false).await;
}

#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn replacing_a_moved_project_with_a_file_reports_its_missing_skill() {
    assert_missing_project_skill(true).await;
}

#[cfg(target_os = "linux")]
async fn assert_missing_project_skill(replace_with_file: bool) {
    use notarium_vault::ConflictReason;

    let fixture = Fixture::open().await;
    let (project, _) = create_project(&fixture).await;
    let ability = create_skill(&fixture, Some(project)).await;
    let worker = start_with_skill(&fixture, &ability).await;
    let mut status = worker.status();
    let relative = "project/.abilities/audit.md";
    let path = fixture.root.join(relative);
    let before = ready(&mut status, |_| path.exists()).await;
    assert!(before.conflicts.is_empty(), "{before:?}");
    // Drain the publication echo before moving the entire project.
    wait_for_quiet(&mut status).await;
    let git = fixture.root.join(".git");
    fs::create_dir(&git).unwrap();
    let lock = git.join("index.lock");
    fs::write(&lock, "").unwrap();
    tokio::time::timeout(
        Duration::from_secs(10),
        status.wait_for(|state| state.phase == SyncPhase::WaitingForGit),
    )
    .await
    .unwrap()
    .unwrap();

    let source = fixture.root.join("project");
    let backup = fixture.root.join("backup");
    fs::rename(&source, &backup).unwrap();
    if replace_with_file {
        fs::write(&source, "external").unwrap();
    } else {
        fs::create_dir(&source).unwrap();
    }
    let marker = fixture.root.join("marker.md");
    fs::write(&marker, "# Marker\n").unwrap();
    wait_for_quiet(&mut status).await;
    fs::remove_file(lock).unwrap();
    let settled = ready(&mut status, |state| {
        state.cursor > before.cursor && disk_id(&marker).is_some()
    })
    .await;
    assert!(
        settled
            .conflicts
            .iter()
            .any(|item| item.path == relative && item.reason == ConflictReason::ReservedMaterial),
        "{settled:?}"
    );
    assert!(!path.exists());
    if replace_with_file {
        assert_eq!(fs::read_to_string(&source).unwrap(), "external");
    } else {
        assert!(source.is_dir());
    }
    let moved = backup.join(".abilities/audit.md");
    assert_eq!(fs::read_to_string(moved).unwrap(), SKILL);
    worker.shutdown().await.unwrap();
    fixture.runtime.shutdown().await.unwrap();
}

#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn restoring_a_skill_in_place_unblocks_a_project_spelling_change() {
    use notarium_core::ports::RenameProject;

    for offline in [false, true] {
        let fixture = Fixture::open().await;
        let (project, _) = create_project(&fixture).await;
        let ability = create_skill(&fixture, Some(project.clone())).await;
        let mut worker = start_with_skill(&fixture, &ability).await;
        let mut status = worker.status();
        let old = fixture.root.join("project/.abilities/audit.md");
        let new = fixture.root.join("Project/.abilities/audit.md");
        ready(&mut status, |_| old.exists()).await;
        fs::write(&old, "manual edit").unwrap();
        ready(&mut status, |state| {
            state
                .conflicts
                .iter()
                .any(|issue| issue.path == "project/.abilities/audit.md")
        })
        .await;
        let renamed = fixture
            .store
            .rename_project(
                human_context(&fixture.scope, true),
                Mutation {
                    identity: identity(&fixture.scope, 71),
                    preconditions: Preconditions::default(),
                    input: RenameProject {
                        folder: project,
                        project_slug: Some("Project".into()),
                        display_name: None,
                    },
                },
            )
            .await
            .unwrap();
        let blocked = ready(&mut status, |state| {
            state.cursor >= renamed.receipt().unwrap().seq()
        })
        .await;
        assert!(
            blocked
                .conflicts
                .iter()
                .any(|issue| issue.path == "Project/.abilities/audit.md")
        );
        assert!(!new.exists());
        assert_eq!(fs::read_to_string(&old).unwrap(), "manual edit");

        if offline {
            worker.shutdown().await.unwrap();
            fs::write(&old, SKILL).unwrap();
            worker = start_with_skill(&fixture, &ability).await;
            status = worker.status();
        } else {
            fs::write(&old, SKILL).unwrap();
        }
        ready(&mut status, |state| {
            state.conflicts.is_empty() && new.exists()
        })
        .await;
        assert!(!old.exists());
        assert_eq!(fs::read_to_string(&new).unwrap(), SKILL);
        worker.shutdown().await.unwrap();
        fixture.runtime.shutdown().await.unwrap();
    }
}

#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn project_case_rename_uses_the_current_skill_path_after_an_older_edit_is_restored() {
    use notarium_core::ports::RenameProject;

    let fixture = Fixture::open().await;
    let (project, _) = create_named_project(&fixture, 62, "alpha").await;
    let ability = create_skill(&fixture, Some(project.clone())).await;
    let rename = async |name: &str, tag| {
        fixture
            .store
            .rename_project(
                human_context(&fixture.scope, true),
                Mutation {
                    identity: identity(&fixture.scope, tag),
                    preconditions: Preconditions::default(),
                    input: RenameProject {
                        folder: project.clone(),
                        project_slug: Some(name.into()),
                        display_name: None,
                    },
                },
            )
            .await
            .unwrap()
            .receipt()
            .unwrap()
            .seq()
    };
    let alpha = fixture.root.join("alpha/.abilities/audit.md");
    let beta = fixture.root.join("beta/.abilities/audit.md");
    let target = fixture.root.join("Beta/.abilities/audit.md");
    let worker = start_with_skill(&fixture, &ability).await;
    let mut status = worker.status();
    ready(&mut status, |_| alpha.exists()).await;
    fs::write(&alpha, "manual edit").unwrap();
    let through = rename("beta", 71).await;
    let blocked = ready(&mut status, |state| state.cursor >= through).await;
    assert!(
        blocked
            .conflicts
            .iter()
            .any(|issue| issue.path == "alpha/.abilities/audit.md")
    );
    assert_eq!(fs::read_to_string(&alpha).unwrap(), "manual edit");
    assert_eq!(fs::read_to_string(&beta).unwrap(), SKILL);
    worker.shutdown().await.unwrap();

    // Both old files now match their stamps. Only beta explains the new spelling.
    fs::write(&alpha, SKILL).unwrap();
    let through = rename("Beta", 72).await;
    let worker = start_with_skill(&fixture, &ability).await;
    let mut status = worker.status();
    tokio::time::timeout(
        Duration::from_secs(5),
        ready(&mut status, |state| {
            state.cursor >= through && state.conflicts.is_empty()
        }),
    )
    .await
    .unwrap_or_else(|_| panic!("project case rename did not settle: {:?}", status.borrow()));
    assert_eq!(fs::read_to_string(target).unwrap(), SKILL);
    assert!(!alpha.exists());
    assert!(!beta.exists());
    worker.shutdown().await.unwrap();
    fixture.runtime.shutdown().await.unwrap();
}

async fn assert_skill_retry(blocking_name: &str, replace_with_directory: bool) {
    let fixture = Fixture::open().await;
    let (project, _) = create_project(&fixture).await;
    let ability = create_skill(&fixture, Some(project)).await;
    let blocker = fixture.root.join(blocking_name);
    fs::create_dir_all(blocker.parent().unwrap()).unwrap();
    fs::write(&blocker, "external").unwrap();
    fs::create_dir_all(fixture.root.join("unrelated/subtree")).unwrap();
    let worker = start_with_skill(&fixture, &ability).await;
    let mut status = worker.status();
    let relative = "project/.abilities/audit.md";
    let projection = fixture.root.join(relative);
    let blocked = ready(&mut status, |state| {
        state.conflicts.iter().any(|issue| issue.path == relative)
    })
    .await;
    assert!(!projection.exists());
    assert_eq!(fs::read_to_string(&blocker).unwrap(), "external");

    fs::remove_file(&blocker).unwrap();
    if replace_with_directory {
        fs::create_dir_all(&blocker).unwrap();
    }
    // Importing a later, independent file confirms the watcher processed the removal.
    let marker = fixture.root.join("marker.md");
    fs::write(&marker, "# Marker\n").unwrap();
    let published = ready(&mut status, |state| {
        state.cursor > blocked.cursor && disk_id(&marker).is_some()
    })
    .await;
    assert!(published.conflicts.is_empty(), "{published:?}");
    assert_eq!(fs::read_to_string(projection).unwrap(), SKILL);
    assert!(published.work.enumerated_directories <= blocked.work.enumerated_directories + 1);
    worker.shutdown().await.unwrap();
    fixture.runtime.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn freeing_a_blocked_project_retries_its_skill_without_a_full_inventory() {
    for replace_with_directory in [false, true] {
        assert_skill_retry("project", replace_with_directory).await;
    }
}

#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn removing_a_project_alias_retries_its_skill_without_a_full_inventory() {
    assert_skill_retry("Project", false).await;
}

#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn removing_a_reserved_folder_alias_retries_its_skill_without_a_full_inventory() {
    assert_skill_retry("project/.Abilities", false).await;
}

#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn removing_a_skill_filename_alias_retries_it_without_a_full_inventory() {
    assert_skill_retry("project/.abilities/Audit.md", false).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn folder_trash_and_restore_reconcile_only_affected_notes_and_bound_skills() {
    folder_lifecycle(false, false).await;
}

#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn interrupted_withdrawal_cannot_trash_a_restored_folder_child() {
    folder_lifecycle(true, true).await;
}

#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn interrupted_withdrawal_retries_when_the_directory_becomes_writable() {
    folder_lifecycle(true, false).await;
}

async fn project_with_materials(fixture: &Fixture) -> (FolderId, RevisionId, NoteId, NoteId) {
    let (project, revision) = create_project(fixture).await;
    let note = NoteId::from_bytes([63; 16]);
    let ability = NoteId::from_bytes([64; 16]);
    for (tag, id, parent, suffix, class, source) in [
        (
            63,
            note.clone(),
            Some(project.clone()),
            "child",
            DocClass::UserDoc,
            "# Draft\n",
        ),
        (
            64,
            ability.clone(),
            Some(project.clone()),
            ".abilities",
            DocClass::Skill,
            SKILL,
        ),
        (
            65,
            NoteId::from_bytes([65; 16]),
            None,
            ".abilities",
            DocClass::Skill,
            SKILL,
        ),
    ] {
        fixture
            .store
            .create_note_at(
                human_context(&fixture.scope, true),
                Mutation {
                    identity: identity(&fixture.scope, tag),
                    preconditions: Preconditions::default(),
                    input: CreateNoteAt {
                        note: id,
                        destination: NoteDestination::EnsureSuffix {
                            base: parent,
                            suffix: suffix.into(),
                        },
                        slug: "audit".into(),
                        class,
                        carrier: source.into(),
                        folder_page: false,
                    },
                },
            )
            .await
            .unwrap();
    }
    (project, revision, note, ability)
}

#[cfg(target_os = "linux")]
fn block_withdrawal(parent: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;

    fs::set_permissions(parent, fs::Permissions::from_mode(0o555)).unwrap();
    let probe = parent.join(".permission-probe");
    if fs::write(&probe, b"probe").is_ok() {
        eprintln!("Skipping permission test: the process can write to the restricted directory");
        fs::remove_file(probe).unwrap();
        fs::set_permissions(parent, fs::Permissions::from_mode(0o700)).unwrap();
        return false;
    }
    true
}

#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reversing_a_project_rename_retries_a_child_after_blocked_withdrawal() {
    use notarium_core::ports::RenameProject;
    use std::os::unix::fs::PermissionsExt;

    let fixture = Fixture::open().await;
    let (project, _, note, ability) = project_with_materials(&fixture).await;
    let worker = start_with_skill(&fixture, &ability).await;
    let mut status = worker.status();
    let relative = "project/child/audit.md";
    let document = fixture.root.join(relative);
    let projection = fixture.root.join("project/.abilities/audit.md");
    let filed = fixture.root.join("filed/child/audit.md");
    ready(&mut status, |_| document.exists() && projection.exists()).await;
    let parent = document.parent().unwrap();
    if !block_withdrawal(parent) {
        worker.shutdown().await.unwrap();
        fixture.runtime.shutdown().await.unwrap();
        return;
    }

    for (tag, name) in [(72, "filed"), (73, "project")] {
        let renamed = fixture
            .store
            .rename_project(
                human_context(&fixture.scope, true),
                Mutation {
                    identity: identity(&fixture.scope, tag),
                    preconditions: Preconditions::default(),
                    input: RenameProject {
                        folder: project.clone(),
                        project_slug: Some(name.into()),
                        display_name: None,
                    },
                },
            )
            .await
            .unwrap();
        let observed = ready(&mut status, |state| {
            state.cursor >= renamed.receipt().unwrap().seq()
        })
        .await;
        if name == "filed" {
            assert_eq!(disk_id(&filed).as_ref(), Some(&note));
            let blocked = observed.conflicts.iter().any(|issue| {
                issue.path == relative && issue.reason == notarium_vault::ConflictReason::UnsafePath
            });
            assert!(blocked, "{observed:?}");
        }
    }
    assert_eq!(fs::read_to_string(projection).unwrap(), SKILL);
    fs::set_permissions(parent, fs::Permissions::from_mode(0o700)).unwrap();
    // Let an independent import prove the worker processed the permission change.
    let marker = fixture.root.join("marker.md");
    fs::write(&marker, "# Marker\n").unwrap();
    let settled = ready(&mut status, |_| disk_id(&marker).is_some()).await;
    assert_eq!(disk_id(&document).as_ref(), Some(&note), "{settled:?}");
    assert!(!filed.exists(), "{settled:?}");
    assert!(settled.conflicts.is_empty(), "{settled:?}");
    let ctx = context(&fixture.scope);
    let binding = fixture.store.vault_binding(&ctx).await.unwrap().unwrap();
    let observed = fixture
        .store
        .vault_observation_for(&ctx, &binding, &note)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(observed.path.relative, relative);
    worker.shutdown().await.unwrap();
    fixture.runtime.shutdown().await.unwrap();
}

async fn folder_lifecycle(blocked: bool, restart: bool) {
    let fixture = Fixture::open().await;
    let ctx = context(&fixture.scope);
    let epoch = LeaseEpoch::new(1).unwrap();
    let (project, revision, note, ability) = project_with_materials(&fixture).await;
    let child = fixture
        .store
        .read_vault_note(&ctx, &note)
        .await
        .unwrap()
        .unwrap()
        .parent;
    let worker = start_with_skill(&fixture, &ability).await;
    let document = fixture.root.join("project/child/audit.md");
    let projection = fixture.root.join("project/.abilities/audit.md");
    let mut status = worker.status();
    ready(&mut status, |_| document.exists() && projection.exists()).await;
    #[cfg(target_os = "linux")]
    if blocked && !block_withdrawal(document.parent().unwrap()) {
        worker.shutdown().await.unwrap();
        fixture.runtime.shutdown().await.unwrap();
        return;
    }
    let (trashed, through) = fixture
        .store
        .set_folder_lifecycle(
            &fixture.scope,
            epoch,
            &project,
            &revision,
            Lifecycle::Trashed,
            &principal(),
            None,
        )
        .await
        .unwrap();
    let retired = ready(&mut status, |state| state.cursor >= through).await;
    assert!(!projection.exists());
    assert_eq!(document.exists(), blocked);
    if blocked {
        assert!(
            retired
                .conflicts
                .iter()
                .any(|issue| issue.path == "project/child/audit.md"
                    && issue.reason == notarium_vault::ConflictReason::UnsafePath),
            "{retired:?}"
        );
    }
    let worker = if restart {
        worker.shutdown().await.unwrap();
        None
    } else {
        Some(worker)
    };
    #[cfg(target_os = "linux")]
    if blocked {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(
            document.parent().unwrap(),
            fs::Permissions::from_mode(0o700),
        )
        .unwrap();
        if !restart {
            let marker = fixture.root.join("marker.md");
            fs::write(&marker, "# Marker\n").unwrap();
            let settled = ready(&mut status, |_| disk_id(&marker).is_some()).await;
            assert!(
                !document.exists() && settled.conflicts.is_empty(),
                "{settled:?}"
            );
        }
    }
    let children = fixture
        .store
        .vault_folder_children(&ctx, &project, None, 64)
        .await
        .unwrap();
    assert_eq!(children.len(), 2, "{children:?}");
    assert!(children.contains(&child), "{children:?}");
    let mut affected = fixture
        .store
        .vault_folder_notes(&ctx, &project, None, 64)
        .await
        .unwrap();
    for folder in &children {
        affected.extend(
            fixture
                .store
                .vault_folder_notes(&ctx, folder, None, 64)
                .await
                .unwrap(),
        );
    }
    assert_eq!(affected.len(), 2);
    assert!(affected.contains(&(note.clone(), DocClass::UserDoc)));
    assert!(affected.contains(&(ability.clone(), DocClass::Skill)));

    let (_, through) = fixture
        .store
        .set_folder_lifecycle(
            &fixture.scope,
            epoch,
            &project,
            &trashed,
            Lifecycle::Active,
            &principal(),
            None,
        )
        .await
        .unwrap();
    let worker = match worker {
        Some(worker) => worker,
        None => start_with_skill(&fixture, &ability).await,
    };
    let restored = ready(&mut worker.status(), |state| state.cursor >= through).await;
    assert_eq!(restored.cursor, through, "{restored:?}");
    assert!(restored.conflicts.is_empty(), "{restored:?}");
    assert_eq!(disk_id(&document), Some(note));
    assert_eq!(fs::read_to_string(projection).unwrap(), SKILL);
    assert!(!fixture.root.join(".abilities/audit.md").exists());
    worker.shutdown().await.unwrap();
    fixture.runtime.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn schema_survives_carrier_trash_until_purge() {
    let fixture = Fixture::open().await;
    let ctx = context(&fixture.scope);
    let note = NoteId::from_bytes([66; 16]);
    let fields = BTreeMap::from([(
        "priority".into(),
        FieldSchema {
            kind: FieldType::Scalar(ScalarType::Number),
            nullable: true,
        },
    )]);
    let initial = fixture
        .store
        .update_space_schema(
            ctx.clone(),
            Mutation {
                identity: identity(&fixture.scope, 66),
                preconditions: Preconditions::default(),
                input: UpdateSpaceSchema {
                    schema_note: note.clone(),
                    parent: None,
                    slug: "fields".into(),
                    carrier: "# Fields\n".into(),
                    schema: fields.clone(),
                    expected_schema_revision: None,
                },
            },
        )
        .await
        .unwrap();
    let worker = fixture.start().await;
    let mut status = worker.status();
    let projection = fixture.root.join(FIELDS_SCHEMA_PATH);
    ready(&mut status, |_| projection.exists()).await;
    let mut revision = initial.value.note_revision;
    for (tag, disposition) in [
        (67, DeleteDisposition::Trash),
        (68, DeleteDisposition::Purge),
    ] {
        let deleted = fixture
            .store
            .delete_note(
                ctx.clone(),
                Mutation {
                    identity: identity(&fixture.scope, tag),
                    preconditions: Preconditions {
                        revision: Some(revision),
                        ..Default::default()
                    },
                    input: DeleteNote {
                        note: note.clone(),
                        disposition,
                    },
                },
            )
            .await
            .unwrap();
        revision = deleted.value.revision;
        ready(&mut status, |state| state.cursor >= deleted.receipt.seq()).await;
        let descriptor = fixture
            .store
            .space_schema_snapshot(ctx.clone(), None)
            .await
            .unwrap();
        let vault_schema = fixture.store.read_vault_schema(&ctx).await.unwrap();
        if disposition == DeleteDisposition::Trash {
            assert_eq!(descriptor.fields, fields);
            assert_eq!(vault_schema.unwrap().fields, fields);
            assert_eq!(
                fs::read_to_string(&projection).unwrap(),
                schema_yaml(&fields)
            );
        } else {
            assert!(descriptor.revision.is_none());
            assert!(vault_schema.is_none());
            assert!(!projection.exists());
        }
    }
    worker.shutdown().await.unwrap();
    fixture.runtime.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn renaming_a_skill_to_an_internal_stage_slug_withdraws_the_old_file() {
    use notarium_vault::ConflictReason;

    for invalid_slug in [".notarium-stage-audit", ".NOTARIUM-STAGE-audit"] {
        let fixture = Fixture::open().await;
        let skill = create_skill(&fixture, None).await;
        let old = fixture.root.join(".abilities/audit.md");
        let invalid_relative = format!(".abilities/{invalid_slug}.md");
        let invalid_path = fixture.root.join(&invalid_relative);
        let worker = start_with_skill(&fixture, &skill).await;
        let mut status = worker.status();
        ready(&mut status, |_| old.is_file()).await;
        assert_eq!(fs::read_to_string(&old).unwrap(), SKILL);

        let through = fixture
            .store
            .rename_note(
                human_context(&fixture.scope, true),
                Mutation {
                    identity: identity(&fixture.scope, 74),
                    preconditions: Preconditions::default(),
                    input: notarium_core::ports::RenameNote {
                        plan: None,
                        note: skill.clone(),
                        slug: invalid_slug.into(),
                        title: None,
                    },
                },
            )
            .await
            .unwrap()
            .receipt
            .seq();
        let state = ready(&mut status, |state| state.cursor >= through).await;
        assert!(!old.exists(), "{invalid_slug}");
        assert!(!invalid_path.exists(), "{invalid_slug}");
        assert!(
            state.conflicts.iter().any(|issue| {
                issue.path == invalid_relative && issue.reason == ConflictReason::ReservedMaterial
            }),
            "expected reserved conflict for {invalid_slug}: {state:?}"
        );
        assert!(
            state
                .conflicts
                .iter()
                .all(|issue| issue.path != ".abilities/audit.md"),
            "old skill path must not remain conflicted: {state:?}"
        );

        wait_for_quiet(&mut status).await;
        let binding = fixture
            .store
            .vault_binding(&context(&fixture.scope))
            .await
            .unwrap()
            .unwrap();
        let journal_dir = fixture
            .roots
            .data_root()
            .root()
            .join(format!("vault-materials-{}", binding.scope.space_id))
            .join(binding.generation.to_hex());
        let ability_records: Vec<_> = fs::read_dir(&journal_dir)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .filter(|path| {
                path.file_name()
                    .unwrap()
                    .as_encoded_bytes()
                    .starts_with(b"ability-")
            })
            .collect();
        assert!(
            ability_records.is_empty(),
            "unexpected ability journal records for {invalid_slug}: {ability_records:?}"
        );
        let stage_files: Vec<_> = fs::read_dir(fixture.root.join(".abilities"))
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        assert!(
            stage_files.is_empty(),
            "unexpected files left in .abilities for {invalid_slug}: {stage_files:?}"
        );

        worker.shutdown().await.unwrap();
        fixture.runtime.shutdown().await.unwrap();
    }
}

#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn polling_read_only_reserved_directory_does_not_churn_journal_and_recovers_on_chmod() {
    use notarium_vault::ConflictReason;
    use std::os::unix::fs::{MetadataExt, PermissionsExt};

    let fixture = Fixture::open().await;
    let Some(blocked) = block_native_watch(&fixture) else {
        fixture.runtime.shutdown().await.unwrap();
        return;
    };
    let ability = create_skill(&fixture, None).await;
    let (through, fields) = create_due_schema(&fixture).await;
    let schema = fixture.root.join(FIELDS_SCHEMA_PATH);
    let skill = fixture.root.join(".abilities/audit.md");
    let fields_dir = schema.parent().unwrap();
    let abilities_dir = skill.parent().unwrap();
    fs::create_dir_all(fields_dir).unwrap();
    fs::create_dir_all(abilities_dir).unwrap();
    if !block_withdrawal(fields_dir) {
        fs::set_permissions(&blocked, fs::Permissions::from_mode(0o700)).unwrap();
        fixture.runtime.shutdown().await.unwrap();
        return;
    }
    fs::set_permissions(abilities_dir, fs::Permissions::from_mode(0o555)).unwrap();

    let worker = start_with_skill(&fixture, &ability).await;
    let mut status = worker.status();
    let conflicted = ready(&mut status, |state| {
        state.cursor >= through
            && state.conflicts.iter().any(|issue| {
                issue.path == FIELDS_SCHEMA_PATH && issue.reason == ConflictReason::ReservedMaterial
            })
            && state.conflicts.iter().any(|issue| {
                issue.path == ".abilities/audit.md"
                    && issue.reason == ConflictReason::ReservedMaterial
            })
    })
    .await;
    assert!(!schema.exists(), "{conflicted:?}");
    assert!(!skill.exists(), "{conflicted:?}");

    let binding = fixture
        .store
        .vault_binding(&context(&fixture.scope))
        .await
        .unwrap()
        .unwrap();
    let journal_dir = fixture
        .roots
        .data_root()
        .root()
        .join(format!("vault-materials-{}", binding.scope.space_id))
        .join(binding.generation.to_hex());
    let snapshot_journal = || {
        let mut entries = BTreeMap::new();
        for entry in fs::read_dir(&journal_dir).unwrap() {
            let entry = entry.unwrap();
            entries.insert(entry.file_name(), entry.metadata().unwrap().ino());
        }
        entries
    };
    let before = snapshot_journal();
    assert_eq!(before.len(), 2, "{before:?}");
    assert!(
        before
            .keys()
            .all(|name| !name.to_string_lossy().ends_with(".material-slot")),
        "{before:?}"
    );

    // Import two independent marker files across polling passes to prove
    // repeated poll ticks perform zero journal writes and stage no siblings.
    for name in ["poll-marker-1.md", "poll-marker-2.md"] {
        let marker = fixture.root.join(name);
        fs::write(&marker, "# Marker\n").unwrap();
        tokio::time::timeout(
            Duration::from_secs(8),
            ready(&mut status, |_| disk_id(&marker).is_some()),
        )
        .await
        .expect("polling pass must import marker");
        assert_eq!(snapshot_journal(), before);
        assert!(fs::read_dir(fields_dir).unwrap().next().is_none());
        assert!(fs::read_dir(abilities_dir).unwrap().next().is_none());
    }

    fs::set_permissions(fields_dir, fs::Permissions::from_mode(0o700)).unwrap();
    fs::set_permissions(abilities_dir, fs::Permissions::from_mode(0o700)).unwrap();
    let recovered = tokio::time::timeout(
        Duration::from_secs(8),
        ready(&mut status, |state| {
            schema.is_file()
                && skill.is_file()
                && state.conflicts.iter().all(|issue| {
                    issue.path != FIELDS_SCHEMA_PATH && issue.path != ".abilities/audit.md"
                })
        }),
    )
    .await;
    worker.shutdown().await.unwrap();
    fs::set_permissions(&blocked, fs::Permissions::from_mode(0o700)).unwrap();
    recovered.expect("reserved materials must publish after chmod 0700");
    assert_eq!(fs::read_to_string(&schema).unwrap(), schema_yaml(&fields));
    assert_eq!(fs::read_to_string(&skill).unwrap(), SKILL);
    fixture.runtime.shutdown().await.unwrap();
}

pub(super) fn replace_body_plan(old: &str, new: &str) -> notarium_core::patch::CarrierPatchPlan {
    let body_range = notarium_syntax::carrier::Carrier::scan(old).unwrap().body;
    let new_body = &new[notarium_syntax::carrier::Carrier::scan(new)
        .unwrap()
        .body
        .start()..];
    notarium_syntax::patch::plan(
        old,
        body_range,
        vec![(
            notarium_core::patch::CarrierEditOrigin::Body,
            body_range,
            new_body.to_owned(),
        )],
    )
    .unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn root_project_abilities_coexist_with_space_abilities_and_track_drift() {
    use notarium_core::ports::MarkProject;
    use notarium_vault::ConflictReason;

    let fixture = Fixture::open().await;
    let space = fixture
        .store
        .read_space(&fixture.scope.space_id)
        .await
        .unwrap();
    let root_folder = fixture
        .store
        .resolve_folder_path(
            human_context(&fixture.scope, true),
            Some(space.root_folder_id.clone()),
            String::new(),
        )
        .await
        .unwrap()
        .unwrap();
    fixture
        .store
        .mark_project(
            human_context(&fixture.scope, true),
            Mutation {
                identity: identity(&fixture.scope, 120),
                preconditions: Preconditions {
                    revision: Some(root_folder.revision),
                    ..Preconditions::default()
                },
                input: MarkProject {
                    folder: space.root_folder_id.clone(),
                    project_slug: "home".into(),
                    display_name: Some("Home".into()),
                },
            },
        )
        .await
        .unwrap();

    let space_body = format!("{SKILL}Space scope.\n");
    let root_project_body = format!("{SKILL}Root project scope.\n");
    let space_skill = create_audit_skill(&fixture, None, 121, &space_body).await;
    let root_project_skill = NoteId::from_bytes([122; 16]);
    fixture
        .store
        .create_note_at(
            human_context(&fixture.scope, true),
            Mutation {
                identity: identity(&fixture.scope, 122),
                preconditions: Preconditions::default(),
                input: CreateNoteAt {
                    note: root_project_skill.clone(),
                    destination: NoteDestination::EnsureSuffix {
                        base: None,
                        suffix: ".project-abilities".into(),
                    },
                    slug: "audit".into(),
                    class: DocClass::Skill,
                    carrier: root_project_body.clone(),
                    folder_page: false,
                },
            },
        )
        .await
        .unwrap();

    let space_path = fixture.root.join(".abilities/audit.md");
    let root_project_path = fixture.root.join(".project-abilities/audit.md");
    let worker = start_with_skills(
        &fixture,
        vec![space_skill.clone(), root_project_skill.clone()],
    )
    .await;
    let mut status = worker.status();
    ready(&mut status, |_| {
        space_path.is_file() && root_project_path.is_file()
    })
    .await;
    assert_eq!(fs::read_to_string(&space_path).unwrap(), space_body);
    assert_eq!(
        fs::read_to_string(&root_project_path).unwrap(),
        root_project_body
    );

    // Manual edit in `.project-abilities/` must wake the watcher, raise a
    // reserved conflict only on that file, and leave `.abilities/` untouched.
    fs::write(&root_project_path, "manual root project edit").unwrap();
    let drifted = tokio::time::timeout(
        Duration::from_secs(8),
        ready(&mut status, |state| {
            state.conflicts.iter().any(|issue| {
                issue.path == ".project-abilities/audit.md"
                    && issue.reason == ConflictReason::ReservedMaterial
            })
        }),
    )
    .await
    .expect("watcher must detect manual edit in .project-abilities");
    assert!(
        drifted
            .conflicts
            .iter()
            .all(|issue| issue.path != ".abilities/audit.md"),
        "{drifted:?}"
    );
    assert_eq!(fs::read_to_string(&space_path).unwrap(), space_body);

    // Commit a newer canonical revision while the manual edit blocks the path;
    // the manual edit must stay intact until the user moves it aside.
    let updated_root_project_body = format!("{SKILL}Root project scope v2.\n");
    let updated = fixture
        .store
        .edit_note(
            human_context(&fixture.scope, true),
            Mutation {
                identity: identity(&fixture.scope, 123),
                preconditions: Preconditions::default(),
                input: notarium_core::ports::EditNote {
                    note: root_project_skill.clone(),
                    plan: replace_body_plan(&root_project_body, &updated_root_project_body),
                },
            },
        )
        .await
        .unwrap();
    ready(&mut status, |state| state.cursor >= updated.receipt.seq()).await;
    assert_eq!(
        fs::read_to_string(&root_project_path).unwrap(),
        "manual root project edit"
    );

    // Moving the manual edit aside frees the path for the newer authorized revision.
    let saved = fixture.root.parent().unwrap().join("saved-root-ability.md");
    fs::rename(&root_project_path, &saved).unwrap();
    tokio::time::timeout(
        Duration::from_secs(8),
        ready(&mut status, |state| {
            state.conflicts.is_empty()
                && fs::read_to_string(&root_project_path)
                    .is_ok_and(|text| text == updated_root_project_body)
        }),
    )
    .await
    .expect(".project-abilities skill must publish newer revision after edit is moved aside");
    assert_eq!(
        fs::read_to_string(&saved).unwrap(),
        "manual root project edit"
    );

    worker.shutdown().await.unwrap();
    fixture.runtime.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn nested_project_abilities_follow_parent_moves_and_detect_subtree_replacement() {
    use notarium_core::ports::MoveFolder;
    use notarium_vault::ConflictReason;

    let fixture = Fixture::open().await;
    let team = FolderId::from_bytes([130; 16]);
    let (_, team_rev, _) = fixture
        .store
        .create_folder(CreateFolderSpec {
            scope: fixture.scope.clone(),
            active_epoch: LeaseEpoch::new(1).unwrap(),
            folder_id: team.clone(),
            parent: None,
            slug: "team".into(),
            display_name: "Team".into(),
            is_project: false,
            project_slug: None,
            actor: principal(),
            timestamp: None,
        })
        .await
        .unwrap();
    let org = FolderId::from_bytes([131; 16]);
    fixture
        .store
        .create_folder(CreateFolderSpec {
            scope: fixture.scope.clone(),
            active_epoch: LeaseEpoch::new(1).unwrap(),
            folder_id: org.clone(),
            parent: None,
            slug: "org".into(),
            display_name: "Org".into(),
            is_project: false,
            project_slug: None,
            actor: principal(),
            timestamp: None,
        })
        .await
        .unwrap();
    let docs = FolderId::from_bytes([132; 16]);
    fixture
        .store
        .create_folder(CreateFolderSpec {
            scope: fixture.scope.clone(),
            active_epoch: LeaseEpoch::new(1).unwrap(),
            folder_id: docs.clone(),
            parent: Some(team.clone()),
            slug: "docs".into(),
            display_name: "Docs".into(),
            is_project: true,
            project_slug: Some("team-docs".into()),
            actor: principal(),
            timestamp: None,
        })
        .await
        .unwrap();
    let nested_body = format!("{SKILL}Nested project scope.\n");
    let nested_skill = create_audit_skill(&fixture, Some(docs.clone()), 133, &nested_body).await;

    let initial_path = fixture.root.join("team/docs/.abilities/audit.md");
    let moved_path = fixture.root.join("org/team/docs/.abilities/audit.md");
    let worker = start_with_skill(&fixture, &nested_skill).await;
    let mut status = worker.status();
    ready(&mut status, |_| initial_path.is_file()).await;
    assert_eq!(fs::read_to_string(&initial_path).unwrap(), nested_body);

    // Moving an ordinary parent folder must relocate nested project abilities.
    let moved = fixture
        .store
        .move_folder(
            human_context(&fixture.scope, true),
            Mutation {
                identity: identity(&fixture.scope, 134),
                preconditions: Preconditions {
                    revision: Some(team_rev),
                    ..Preconditions::default()
                },
                input: MoveFolder {
                    folder: team,
                    new_parent: Some(org),
                },
            },
        )
        .await
        .unwrap();
    tokio::time::timeout(
        Duration::from_secs(8),
        ready(&mut status, |state| {
            state.cursor >= moved.receipt().unwrap().seq()
                && moved_path.is_file()
                && !initial_path.exists()
        }),
    )
    .await
    .expect("nested project ability must relocate when an ordinary parent moves");
    assert_eq!(fs::read_to_string(&moved_path).unwrap(), nested_body);

    // Replacing a nested project directory (depth > 1) with an ordinary file
    // must still trigger reserved subtree drift detection.
    let nested_dir = fixture.root.join("org/team/docs");
    let aside = fixture.root.parent().unwrap().join("aside-docs");
    fs::rename(&nested_dir, &aside).unwrap();
    fs::write(&nested_dir, "blocking file").unwrap();
    tokio::time::timeout(
        Duration::from_secs(8),
        ready(&mut status, |state| {
            state.conflicts.iter().any(|issue| {
                issue.path == "org/team/docs/.abilities/audit.md"
                    && issue.reason == ConflictReason::ReservedMaterial
            })
        }),
    )
    .await
    .expect("replacing a nested project folder with a file must flag reserved ability drift");

    // Commit a newer canonical revision while the directory is blocked, then
    // remove the blocking file so the nested subtree event triggers publication.
    let updated_nested_body = format!("{SKILL}Nested project scope v2.\n");
    let updated = fixture
        .store
        .edit_note(
            human_context(&fixture.scope, true),
            Mutation {
                identity: identity(&fixture.scope, 135),
                preconditions: Preconditions::default(),
                input: notarium_core::ports::EditNote {
                    note: nested_skill.clone(),
                    plan: replace_body_plan(&nested_body, &updated_nested_body),
                },
            },
        )
        .await
        .unwrap();
    ready(&mut status, |state| state.cursor >= updated.receipt.seq()).await;
    assert_eq!(fs::read_to_string(&nested_dir).unwrap(), "blocking file");

    fs::remove_file(&nested_dir).unwrap();
    tokio::time::timeout(
        Duration::from_secs(8),
        ready(&mut status, |state| {
            state.conflicts.is_empty()
                && fs::read_to_string(&moved_path).is_ok_and(|text| text == updated_nested_body)
        }),
    )
    .await
    .expect("nested project ability must publish newer revision once blocking file is removed");
    assert_eq!(
        fs::read_to_string(&moved_path).unwrap(),
        updated_nested_body
    );

    worker.shutdown().await.unwrap();
    fixture.runtime.shutdown().await.unwrap();
}

#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn local_index_markdown_rejects_without_creating_empty_canonical_folders() {
    use notarium_vault::ConflictReason;

    let fixture = Fixture::open().await;
    let worker = fixture.start().await;
    let mut status = worker.status();
    let base_seq = fixture
        .store
        .read_space(&fixture.scope.space_id)
        .await
        .unwrap()
        .last_seq;
    let cover_dir = fixture.root.join("fresh-dir/nested");
    fs::create_dir_all(&cover_dir).unwrap();
    fs::write(cover_dir.join("Index.md"), "# Cover\n").unwrap();

    let conflicted = tokio::time::timeout(
        Duration::from_secs(8),
        ready(&mut status, |state| {
            state.conflicts.iter().any(|issue| {
                issue.path == "fresh-dir/nested/Index.md"
                    && issue.reason == ConflictReason::UnsafePath
            })
        }),
    )
    .await
    .unwrap_or_else(|_| {
        panic!(
            "local index.md did not produce UnsafePath: {:?}",
            status.borrow()
        )
    });
    assert!(
        conflicted
            .conflicts
            .iter()
            .all(|issue| issue.reason == ConflictReason::UnsafePath),
        "{conflicted:?}"
    );
    let after_seq = fixture
        .store
        .read_space(&fixture.scope.space_id)
        .await
        .unwrap()
        .last_seq;
    assert_eq!(
        after_seq, base_seq,
        "reserved index.md must not create empty canonical folders"
    );
    assert!(
        fixture
            .store
            .resolve_folder_path(
                human_context(&fixture.scope, true),
                None,
                "fresh-dir".into()
            )
            .await
            .unwrap()
            .is_none()
    );
    worker.shutdown().await.unwrap();
    fixture.runtime.shutdown().await.unwrap();
}
