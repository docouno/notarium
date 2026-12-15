use std::sync::atomic::{AtomicBool, Ordering};

use notarium_canonical::{CloseCollabSession, OpenCollabSession};
use notarium_core::ports::{
    FilenamePin, InterceptedMutation, InterceptionResult, LiveCollabInterceptor, PortFuture,
    RenameNote, RollbackReservation,
};

use super::*;

struct RoomPin {
    note: NoteId,
    held: AtomicBool,
}

impl LiveCollabInterceptor for RoomPin {
    fn filename_pin(&self, _ctx: SpaceContext, note: NoteId) -> PortFuture<'_, FilenamePin> {
        Box::pin(async move {
            Ok(if self.note == note && self.held.load(Ordering::Acquire) {
                FilenamePin::Pinned {
                    note,
                    filename: "source".into(),
                    lease: LeaseEpoch::new(1).unwrap(),
                }
            } else {
                FilenamePin::Unpinned
            })
        })
    }

    fn intercept(&self, _request: InterceptedMutation) -> PortFuture<'_, InterceptionResult> {
        panic!("no carrier edit expected")
    }

    fn reserve_rollback(
        &self,
        _ctx: SpaceContext,
        _note: NoteId,
        _identity: CommandIdentity,
    ) -> PortFuture<'_, RollbackReservation> {
        panic!("no rollback expected")
    }
}

async fn assert_unblocked(
    fixture: &Fixture,
    status: &mut watch::Receiver<VaultStatus>,
    note: &NoteId,
) -> SpaceSeq {
    let held = ready(status, |_| true).await;
    for _ in 0..3 {
        status.changed().await.unwrap();
    }
    assert_eq!(status.borrow().work.hashed_files, held.work.hashed_files);
    let sibling = fixture.create("sibling", 102).await;
    let path = fixture.root.join("sibling.md");
    let next = ready(status, |state| {
        state.cursor > held.cursor && disk_id(&path) == Some(sibling.clone())
    })
    .await;
    assert_eq!(
        next.work.enumerated_directories,
        held.work.enumerated_directories
    );
    assert!(next.conflicts.is_empty(), "{next:?}");
    let ctx = context(&fixture.scope);
    let binding = fixture.store.vault_binding(&ctx).await.unwrap().unwrap();
    let old = fixture
        .store
        .vault_observation_for(&ctx, &binding, note)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(old.path.relative, "source.md");
    next.cursor
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pinned_disk_move_waits_for_release_without_stalling_the_feed() {
    pinned_move(false).await;
}

#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pinned_move_retains_the_paired_rename_when_the_header_is_removed() {
    pinned_move(true).await;
}

async fn pinned_move(remove_header: bool) {
    let fixture = Fixture::open().await;
    let note = fixture.create("source", 101).await;
    let source = fixture.root.join("source.md");
    let target = fixture.root.join("target.md");
    let worker = fixture.start();
    ready(&mut worker.status(), |_| source.exists()).await;
    worker.shutdown().await.unwrap();

    let room = Arc::new(RoomPin {
        note: note.clone(),
        held: AtomicBool::new(true),
    });
    fixture
        .store
        .register_collab_interceptor(room.clone())
        .unwrap();
    if !remove_header {
        fs::rename(&source, &target).unwrap();
    }
    let worker = fixture.start_with_collaboration(Some(room.clone()));
    let mut status = worker.status();
    if remove_header {
        let before = ready(&mut status, |_| true).await;
        fs::rename(&source, &target).unwrap();
        fs::write(&target, "# Start\n\nInitial words.\n").unwrap();
        ready(&mut status, |state| {
            state.work.parsed_carriers > before.work.parsed_carriers
        })
        .await;
        assert_eq!(disk_id(&target), None);
    }
    let cursor = assert_unblocked(&fixture, &mut status, &note).await;
    if remove_header {
        // A fresh inventory can recover ownership from SQL, but only the
        // earlier watcher pair ties this headerless file to that owner.
        let directories = status.borrow().work.enumerated_directories;
        worker.reconcile().await.unwrap();
        let held = ready(&mut status, |state| {
            state.work.enumerated_directories > directories
        })
        .await;
        assert_eq!(held.cursor, cursor);
        assert!(held.conflicts.is_empty(), "{held:?}");
        assert_eq!(disk_id(&target), None);
    }
    room.held.store(false, Ordering::Release);
    let settled = ready(&mut status, |state| state.cursor > cursor).await;
    assert!(settled.conflicts.is_empty(), "{settled:?}");
    let current = fixture
        .store
        .read_vault_note(&context(&fixture.scope), &note)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(current.slug, "target");
    assert_eq!(disk_id(&target), Some(note));
    assert!(!source.exists());
    worker.shutdown().await.unwrap();
    fixture.runtime.shutdown().await.unwrap();
}

async fn open_session(fixture: &Fixture, note: &NoteId) -> CloseCollabSession {
    let ctx = context(&fixture.scope);
    let current = fixture
        .store
        .read_vault_note(&ctx, note)
        .await
        .unwrap()
        .unwrap();
    let room = fixture
        .store
        .open_collab_session(
            &ctx.budget,
            OpenCollabSession {
                scope: fixture.scope.clone(),
                note: note.clone(),
                owner_id: "vault-room".into(),
                expected_carrier_rev: current.note.revision,
                expected_lease: None,
                expected_lineage: None,
                initial_yrs_snapshot: None,
                allow_fenced_recovery: false,
            },
        )
        .await
        .unwrap();
    CloseCollabSession {
        scope: fixture.scope.clone(),
        note: note.clone(),
        owner_id: room.owner_id,
        expected_lease: room.lease_epoch,
        expected_lineage: room.lineage_epoch,
        final_yrs_snapshot: None,
        compacted_through_update_seq: None,
        carrier_settlement: None,
        unchanged_carrier_digest: None,
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn active_session_defers_only_its_missing_file_even_without_an_interceptor() {
    let fixture = Fixture::open().await;
    let note = fixture.create("source", 101).await;
    let source = fixture.root.join("source.md");
    let worker = fixture.start();
    ready(&mut worker.status(), |_| source.exists()).await;
    worker.shutdown().await.unwrap();

    let ctx = context(&fixture.scope);
    let close = open_session(&fixture, &note).await;
    fs::remove_file(&source).unwrap();
    let worker = fixture.start();
    let mut status = worker.status();
    let cursor = assert_unblocked(&fixture, &mut status, &note).await;
    fixture
        .store
        .close_collab_session(&ctx.budget, close)
        .await
        .unwrap();
    ready(&mut status, |state| state.cursor > cursor).await;
    assert!(
        fixture
            .store
            .read_vault_note(&ctx, &note)
            .await
            .unwrap()
            .is_none()
    );
    assert!(!source.exists());
    worker.shutdown().await.unwrap();
    fixture.runtime.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn active_session_pins_the_published_name_across_restart_without_an_interceptor() {
    let fixture = Fixture::open().await;
    let note = fixture.create("source", 101).await;
    let source = fixture.root.join("source.md");
    let target = fixture.root.join("target.md");
    let worker = fixture.start();
    let mut status = worker.status();
    ready(&mut status, |_| disk_id(&source) == Some(note.clone())).await;

    let ctx = context(&fixture.scope);
    let close = open_session(&fixture, &note).await;
    let renamed = fixture
        .store
        .rename_note(
            ctx.clone(),
            Mutation {
                identity: identity(&fixture.scope, 103),
                preconditions: Preconditions::default(),
                input: RenameNote {
                    note: note.clone(),
                    slug: "target".into(),
                    title: None,
                    plan: None,
                },
            },
        )
        .await
        .unwrap();
    ready(&mut status, |state| state.cursor >= renamed.receipt.seq()).await;
    assert_eq!(disk_id(&source), Some(note.clone()));
    assert!(!target.exists());
    worker.shutdown().await.unwrap();

    let worker = fixture.start();
    let mut status = worker.status();
    assert_unblocked(&fixture, &mut status, &note).await;
    assert_eq!(disk_id(&source), Some(note.clone()));
    assert!(!target.exists());
    fixture
        .store
        .close_collab_session(&ctx.budget, close)
        .await
        .unwrap();
    let released = ready(&mut status, |_| {
        disk_id(&target) == Some(note.clone()) && !source.exists()
    })
    .await;
    assert!(released.conflicts.is_empty(), "{released:?}");
    worker.shutdown().await.unwrap();
    fixture.runtime.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn lost_move_reply_releases_the_old_path_for_a_new_note() {
    let fixture = Fixture::open().await;
    let note = fixture.create("source", 101).await;
    let source = fixture.root.join("source.md");
    let target = fixture.root.join("target.md");
    let worker = fixture.start();
    let mut status = worker.status();
    let before = ready(&mut status, |_| disk_id(&source) == Some(note.clone())).await;
    fixture
        .store
        .writer_faults()
        .unwrap()
        .drop_commit_response_once
        .store(true, Ordering::SeqCst);
    fs::rename(&source, &target).unwrap();
    let reconciled = ready(&mut status, |state| {
        state.cursor > before.cursor
            && state.work.enumerated_directories > before.work.enumerated_directories
    })
    .await;
    assert_eq!(disk_id(&target), Some(note.clone()));
    fs::write(&source, "# Independent note\n").unwrap();
    let reused = ready(&mut status, |state| {
        state.cursor > reconciled.cursor || !state.conflicts.is_empty()
    })
    .await;
    assert!(reused.conflicts.is_empty(), "{reused:?}");
    assert_ne!(disk_id(&source).unwrap(), note);
    assert_eq!(disk_id(&target), Some(note));
    worker.shutdown().await.unwrap();
    fixture.runtime.shutdown().await.unwrap();
}
