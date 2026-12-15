use super::*;
use notarium_canonical::{CreateFolderSpec, UpdateSpaceSchema};
use notarium_core::{
    model::Lifecycle,
    query::{FieldSchema, FieldType, ScalarType},
};
use notarium_vault::materials::{FIELDS_SCHEMA_PATH, schema_yaml};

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
