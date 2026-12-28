use std::time::Duration;

use notarium_canonical::{CanonicalRuntime, CanonicalStore, CreateFolderSpec, LiveNoteStatus};
use notarium_collab::{
    CollabConfig, CollabHub, SessionClose, SessionEvent,
    wire::{LineageHello, PeerRole},
};
use notarium_core::{
    DomainError,
    auth::SpaceRole,
    error::PortError,
    ids::{FolderId, InstallationId, NoteId, PrincipalId},
    ports::{
        Cancellation, MarkProject, MoveFolder, NoteWritePort, RenameNote, ServicePurpose,
        SpaceContext,
    },
};
use tokio::time::timeout;

use super::support::*;

fn config() -> CollabConfig {
    // Only the access transition should checkpoint an acknowledged write.
    let mut cfg = CollabConfig::default();
    cfg.idle_checkpoint = Duration::from_secs(60);
    cfg.idle_unload = Duration::from_secs(60);
    cfg
}

#[tokio::test]
async fn sqlite_move_and_mark_recheck_open_room() {
    let (_root, store, runtime, hub, owner) =
        super::open_sqlite_env("move-and-mark", config()).await;
    check_room(&store, &hub, &owner).await;
    hub.shutdown(&budget()).await.unwrap();
    runtime.shutdown().await.unwrap();
}

#[tokio::test]
async fn postgres_move_and_mark_recheck_open_room() {
    let fixtures = StorageTestFixtures::load_required();
    let schema = fixtures.fresh_pg_schema();
    let cfg = fixtures
        .open_pg_s3_config(InstallationId::from_bytes([71; 16]), &schema)
        .await;
    let (store, runtime) = CanonicalRuntime::open(cfg).await.unwrap();
    let scope = test_scope();
    create_space(&store, &scope).await;
    let hub = CollabHub::new(store.clone(), config()).unwrap();
    hub.register().unwrap();
    check_room(&store, &hub, &owner_context(&scope)).await;
    hub.shutdown(&budget()).await.unwrap();
    runtime.shutdown().await.unwrap();
    fixtures.drop_pg_schema(&schema).await;
}

async fn denied(hub: &CollabHub, ctx: &SpaceContext, note: &NoteId) {
    assert!(matches!(
        hub.connect(
            ctx.clone(),
            note.clone(),
            test_auth(&Cancellation::default(), None)
        )
        .await,
        Err(PortError::Domain(DomainError::ResourceNotFound))
    ));
}

async fn check_room(store: &CanonicalStore, hub: &CollabHub, owner: &SpaceContext) {
    let scope = owner.scope();
    let space = store.read_space(&scope.space_id).await.unwrap();
    let team = FolderId::from_bytes([71; 16]);
    let other = FolderId::from_bytes([72; 16]);
    let loose = FolderId::from_bytes([73; 16]);
    for (folder, parent, slug, project) in [
        (&team, None, "team", true),
        (&other, None, "other", true),
        (&loose, Some(team.clone()), "loose", false),
    ] {
        store
            .create_folder(CreateFolderSpec {
                scope: scope.clone(),
                active_epoch: space.active_epoch,
                folder_id: folder.clone(),
                parent,
                slug: slug.into(),
                display_name: slug.into(),
                is_project: project,
                project_slug: project.then(|| slug.into()),
                actor: test_owner(),
                timestamp: None,
            })
            .await
            .unwrap();
    }

    let note = create_note(store, owner, 74, "Base.\n", Some(loose.clone()))
        .await
        .note;
    let offline = create_note(store, owner, 79, "Offline.\n", Some(loose.clone())).await;
    let base = note_head(store, owner, &note).await.0;
    let projection = maintenance_ctx(ServicePurpose::Projection);
    let live = store
        .admit_projection_space(&projection, scope)
        .await
        .unwrap();
    let editor = |id, folder: &FolderId| {
        context(
            scope,
            PrincipalId::from_bytes([id; 16]),
            SpaceRole::Editor,
            Some(folder.clone()),
        )
    };
    let team_editor = editor(75, &team);
    let other_editor = editor(76, &other);
    let loose_editor = editor(77, &loose);
    let root_editor = editor(78, &space.root_folder_id);
    let (mut client, ready) = synced_client(hub, &team_editor, &note, 71).await;
    let mut mark = mutation(
        owner,
        MarkProject {
            folder: space.root_folder_id.clone(),
            project_slug: "home".into(),
            display_name: None,
        },
    );
    mark.preconditions.revision = Some(
        store
            .read_entity_revision_at_cutoff(scope, "folder", space.root_folder_id.as_str(), None)
            .await
            .unwrap()
            .unwrap()
            .revision_id,
    );
    store.mark_project(owner.clone(), mark).await.unwrap();
    denied(hub, &root_editor, &note).await;
    denied(hub, &loose_editor, &note).await;
    denied(hub, &other_editor, &note).await;

    let mut moved_revision = None;
    let mut expected = String::from("Base.\n");
    for (old, next, suffix, client_id) in [
        (&team_editor, &other_editor, "Accepted in Team.\n", 72),
        (&other_editor, &loose_editor, "Accepted in Other.\n", 73),
    ] {
        client.send_update(&client.append(suffix)).await;
        client.ack().await;
        assert_eq!(note_head(store, owner, &note).await.1, expected);
        expected.push_str(suffix);

        if let Some(revision) = moved_revision.take() {
            // No pending frames: the structural event must evict a quiet peer.
            let mut mark = mutation(
                owner,
                MarkProject {
                    folder: loose.clone(),
                    project_slug: "loose".into(),
                    display_name: None,
                },
            );
            mark.preconditions.revision = Some(revision);
            store.mark_project(owner.clone(), mark).await.unwrap();

            // The old head is visible when admission queues the mismatch.
            // Wait until input closes, then supersede it before delivery.
            let mut peer = open(hub, next, &offline.note).await;
            peer.send(
                LineageHello::Reconnect {
                    client_history_incarnation: scope.incarnation,
                    client_lineage_epoch: ready.lineage_epoch,
                    client_base_rev_id: Some(offline.revision.clone()),
                }
                .encode(),
            )
            .await
            .unwrap();
            wait_until(async || peer.send(empty_sync()).await.is_err()).await;
            let renamed = store
                .rename_note(
                    owner.clone(),
                    mutation(
                        owner,
                        RenameNote {
                            note: offline.note.clone(),
                            slug: "after-admission".into(),
                            title: None,
                            plan: None,
                        },
                    ),
                )
                .await
                .unwrap();
            assert_ne!(renamed.value.revision, offline.revision);
            assert!(matches!(
                recv(&mut peer).await,
                SessionEvent::Close(SessionClose::POLICY)
            ));
        } else {
            // A submitted edit is still waiting for WAL admission at the move.
            // Unlike the acknowledged prefix, it must never reach storage.
            let (posted, release) = pause_wal_admission(store);
            client.send_update(&client.append("Stale write.\n")).await;
            timeout(WAIT, posted).await.unwrap().unwrap();
            let moved = store
                .move_folder(
                    owner.clone(),
                    mutation(
                        owner,
                        MoveFolder {
                            folder: loose.clone(),
                            new_parent: Some(other.clone()),
                        },
                    ),
                )
                .await
                .unwrap();
            moved_revision = Some(moved.into_value().revision);
            release.send(()).unwrap();
        }

        assert!(matches!(
            recv(&mut client.peer).await,
            SessionEvent::Close(SessionClose::POLICY)
        ));
        denied(hub, old, &note).await;
        denied(hub, &root_editor, &note).await;
        wait_until(async || {
            let state = store
                .read_collab_session(None, scope, &note)
                .await
                .unwrap()
                .unwrap();
            state.updates.is_empty() && !state.session.carrier_dirty
        })
        .await;
        assert_eq!(note_head(store, next, &note).await.1, expected);
        // The new editor may know the initial revision ID, but only
        // readers of its original project can verify it on reconnect.
        for (reader, visible) in [(owner, true), (next, false)] {
            let admission = store
                .read_note_collab_admission_meta(reader, &note, Some(&base))
                .await
                .unwrap();
            assert_ne!(admission.head_rev_id, base);
            assert_eq!(
                admission.verified_base_rev_id,
                visible.then(|| base.clone())
            );
        }
        let permit = live.try_read().unwrap();
        assert!(matches!(
            permit
                .classify(old, &note, true, Default::default())
                .unwrap(),
            LiveNoteStatus::HiddenByAuth { .. }
        ));
        assert!(matches!(
            permit
                .classify(next, &note, true, Default::default())
                .unwrap(),
            LiveNoteStatus::ActiveVisible(_)
        ));
        drop(permit);

        let (replacement, joined) = synced_client(hub, next, &note, client_id).await;
        assert_eq!(joined.lineage_epoch, ready.lineage_epoch);
        assert_eq!(joined.role, PeerRole::Editor);
        assert_eq!(replacement.text(), expected);
        client = replacement;
    }
}
