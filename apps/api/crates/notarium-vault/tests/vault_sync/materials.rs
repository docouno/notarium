use super::*;
use notarium_canonical::{CreateFolderSpec, UpdateSpaceSchema};
use notarium_core::{
    model::Lifecycle,
    query::{FieldSchema, FieldType, ScalarType},
};
use notarium_vault::materials::{FIELDS_SCHEMA_PATH, schema_yaml};

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn space_schema_tracks_updates_when_the_carrier_event_is_filtered_out() {
    let fixture = Fixture::open().await;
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
    let worker = VaultSupervisor::start(
        fixture.roots.clone(),
        fixture.store.clone(),
        VaultConfig {
            context: reader,
            owned_abilities: vec![],
            live_collaboration: None,
            replace_binding: false,
        },
    )
    .unwrap();
    let mut status = worker.status();
    ready(&mut status, |_| true).await;
    let projection = fixture.root.join(FIELDS_SCHEMA_PATH);
    assert!(!projection.exists());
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
    ready(&mut status, |state| state.cursor >= updated.receipt.seq()).await;
    assert!(!fixture.root.join("fields.md").exists());
    assert_eq!(
        fs::read_to_string(projection).unwrap(),
        schema_yaml(&fields)
    );
    worker.shutdown().await.unwrap();
    fixture.runtime.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn restoring_a_manually_edited_skill_finishes_its_pending_unbind() {
    let fixture = Fixture::open().await;
    let ability = NoteId::from_bytes([70; 16]);
    let source = "---\nclass: skill\nkind: skill\nname: audit\n---\n# Audit\n";
    fixture
        .store
        .create_note_at(
            human_context(&fixture.scope, true),
            Mutation {
                identity: identity(&fixture.scope, 70),
                preconditions: Preconditions::default(),
                input: CreateNoteAt {
                    note: ability.clone(),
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
            owned_abilities: vec![ability],
            live_collaboration: None,
            replace_binding: false,
        },
    )
    .unwrap();
    let relative = ".abilities/audit.md";
    let path = fixture.root.join(relative);
    ready(&mut worker.status(), |_| path.exists()).await;
    worker.shutdown().await.unwrap();

    fs::write(&path, "manual edit").unwrap();
    let unbound = fixture.start();
    let mut status = unbound.status();
    ready(&mut status, |state| {
        state.conflicts.iter().any(|issue| issue.path == relative)
    })
    .await;
    assert_eq!(fs::read_to_string(&path).unwrap(), "manual edit");
    // Restore the exact witnessed bytes without replacing the inode.
    fs::write(&path, source).unwrap();
    ready(&mut status, |state| {
        !state.conflicts.iter().any(|issue| issue.path == relative)
    })
    .await;
    assert!(!path.exists());
    unbound.shutdown().await.unwrap();
    fixture.runtime.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn folder_trash_and_restore_reconcile_only_affected_notes_and_bound_skills() {
    let fixture = Fixture::open().await;
    let ctx = context(&fixture.scope);
    let epoch = LeaseEpoch::new(1).unwrap();
    let project = FolderId::from_bytes([62; 16]);
    let (_, revision, _) = fixture
        .store
        .create_folder(CreateFolderSpec {
            scope: fixture.scope.clone(),
            active_epoch: epoch,
            folder_id: project.clone(),
            parent: None,
            slug: "project".into(),
            display_name: "Project".into(),
            is_project: true,
            project_slug: Some("project".into()),
            actor: principal(),
            timestamp: None,
        })
        .await
        .unwrap();
    let note = NoteId::from_bytes([63; 16]);
    let ability = NoteId::from_bytes([64; 16]);
    let skill = "---\nclass: skill\nkind: skill\nname: audit\n---\n# Audit\n";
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
            skill,
        ),
        (
            65,
            NoteId::from_bytes([65; 16]),
            None,
            ".abilities",
            DocClass::Skill,
            skill,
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
    let child = fixture
        .store
        .read_vault_note(&ctx, &note)
        .await
        .unwrap()
        .unwrap()
        .parent;
    let worker = VaultSupervisor::start(
        fixture.roots.clone(),
        fixture.store.clone(),
        VaultConfig {
            context: ctx.clone(),
            owned_abilities: vec![ability.clone()],
            live_collaboration: None,
            replace_binding: false,
        },
    )
    .unwrap();
    let document = fixture.root.join("project/child/audit.md");
    let projection = fixture.root.join("project/.abilities/audit.md");
    let mut status = worker.status();
    ready(&mut status, |_| document.exists() && projection.exists()).await;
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
    ready(&mut status, |state| state.cursor >= through).await;
    assert!(!document.exists() && !projection.exists());
    let affected = fixture
        .store
        .vault_note_ids_below_folders(&ctx, &[project.clone(), child, project.clone()])
        .await
        .unwrap();
    assert_eq!(affected.len(), 2);
    assert!(affected.contains(&(note.clone(), DocClass::UserDoc)));
    assert!(affected.contains(&(ability, DocClass::Skill)));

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
    ready(&mut status, |state| state.cursor >= through).await;
    assert_eq!(disk_id(&document), Some(note));
    assert_eq!(fs::read_to_string(projection).unwrap(), skill);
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
    let worker = fixture.start();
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
