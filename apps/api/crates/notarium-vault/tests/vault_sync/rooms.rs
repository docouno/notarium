use std::sync::atomic::{AtomicBool, Ordering};

use notarium_canonical::{CloseCollabSession, OpenCollabSession};
use notarium_core::ports::{
    FilenamePin, InterceptedMutation, InterceptionResult, LiveCollabInterceptor, PortFuture,
    RenameNote, RollbackReservation,
};
use tokio::sync::Notify;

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
    wait_for_quiet(status).await;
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

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn vault_move_rechecks_the_active_lease_in_the_writer() {
    use notarium_canonical::vault::VaultPath;
    use notarium_core::{error::PortError, ports::MoveNote};
    let fixture = Fixture::open().await;
    let note = fixture.create("source", 101).await;
    let ctx = context(&fixture.scope);
    let worker = fixture.start().await;
    ready(&mut worker.status(), |_| {
        fixture.root.join("source.md").exists()
    })
    .await;
    worker.shutdown().await.unwrap();
    let binding = fixture.store.vault_binding(&ctx).await.unwrap().unwrap();
    let original = fixture
        .store
        .vault_observation_for(&ctx, &binding, &note)
        .await
        .unwrap()
        .unwrap();
    // The room opens after the worker inspected the file.
    let close = open_session(&fixture, &note).await;
    let result = fixture
        .store
        .move_vault_note(
            ctx.clone(),
            &binding,
            original.clone(),
            Vec::new(),
            VaultPath {
                relative: "target.md".into(),
                key: "target.md".into(),
            },
            Mutation {
                identity: identity(&fixture.scope, 102),
                preconditions: Preconditions::default(),
                input: MoveNote {
                    note: note.clone(),
                    parent: None,
                    slug: "target".into(),
                },
            },
            || true,
        )
        .await;
    assert!(
        matches!(result, Err(PortError::Unavailable(_))),
        "{result:?}"
    );
    assert_eq!(
        fixture
            .store
            .vault_observation_for(&ctx, &binding, &note)
            .await
            .unwrap(),
        Some(original)
    );
    fixture
        .store
        .close_collab_session(&ctx.budget, close)
        .await
        .unwrap();
    fixture.runtime.shutdown().await.unwrap();
}

#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn vault_only_filename_pin_defers_an_external_rename_until_release() {
    let fixture = Fixture::open().await;
    let note = fixture.create("source", 101).await;
    let source = fixture.root.join("source.md");
    let room = Arc::new(RoomPin {
        note: note.clone(),
        held: AtomicBool::new(true),
    });
    // Only the vault knows about this pin. The writer cannot defer the move.
    let worker = fixture.start_with_collaboration(Some(room.clone())).await;
    let mut status = worker.status();
    let before = ready(&mut status, |_| disk_id(&source) == Some(note.clone())).await;
    let ctx = context(&fixture.scope);
    let binding = fixture.store.vault_binding(&ctx).await.unwrap().unwrap();
    let original = fixture
        .store
        .vault_observation_for(&ctx, &binding, &note)
        .await
        .unwrap()
        .unwrap();

    fs::rename(&source, fixture.root.join("target.md")).unwrap();
    let held = ready(&mut status, |state| {
        state.work.parsed_carriers > before.work.parsed_carriers
    })
    .await;
    assert_eq!(held.cursor, before.cursor);
    let cursor = assert_unblocked(&fixture, &mut status, &note).await;
    let current = fixture
        .store
        .read_vault_note(&ctx, &note)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(current.note.revision, original.revision);
    assert_eq!(current.slug, "source");

    room.held.store(false, Ordering::Release);
    let settled = ready(&mut status, |state| state.cursor > cursor).await;
    assert_eq!(settled.cursor.get(), cursor.get() + 1);
    assert!(settled.conflicts.is_empty(), "{settled:?}");
    assert_target_owner(&fixture, &note).await;
    worker.shutdown().await.unwrap();
    fixture.runtime.shutdown().await.unwrap();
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
    let worker = fixture.start().await;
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
    let worker = fixture.start_with_collaboration(Some(room.clone())).await;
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
    let worker = if remove_header {
        // The fresh worker has no native pair or identity header. Only the
        // earlier durable move record can bind this file to the old note.
        worker.shutdown().await.unwrap();
        let worker = fixture.start_with_collaboration(Some(room.clone())).await;
        status = worker.status();
        let restarted = ready(&mut status, |_| true).await;
        assert_eq!(restarted.cursor, cursor);
        assert_eq!(disk_id(&target), None);
        worker
    } else {
        worker
    };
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

pub(super) async fn open_session(fixture: &Fixture, note: &NoteId) -> CloseCollabSession {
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

#[cfg(target_os = "linux")]
async fn hold_git_lock(fixture: &Fixture, status: &mut watch::Receiver<VaultStatus>) -> PathBuf {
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
    lock
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn releasing_a_folder_name_skips_removed_arrivals() {
    release_arrivals(false).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn releasing_a_folder_name_skips_arrivals_moved_with_their_directory() {
    tokio::time::timeout(Duration::from_secs(20), release_arrivals(true))
        .await
        .expect("moving the directory must release its former conflicts");
}

async fn release_arrivals(move_group: bool) {
    use notarium_core::ports::{DeleteDisposition, DeleteNote};
    use notarium_vault::ConflictReason;

    let fixture = Fixture::open().await;
    let owner = fixture.create("taken", 101).await;
    let folder = fixture.root.join("taken.md");
    let group = if move_group {
        folder.join("group")
    } else {
        folder.clone()
    };
    fs::create_dir_all(&group).unwrap();
    let worker = fixture.start().await;
    let mut status = worker.status();
    // Directory `taken.md/` prevents materializing note `taken` at `taken.md`.
    ready(&mut status, |state| {
        state
            .conflicts
            .iter()
            .any(|issue| issue.path == "taken.md" && issue.reason == ConflictReason::NameCollision)
    })
    .await;

    let removed: Vec<_> = (0..16).map(|i| group.join(format!("{i}.md"))).collect();
    let live = folder.join("live.md");
    for path in removed.iter().chain([&live]) {
        fs::write(path, "# Arrival\n").unwrap();
    }
    let blocked = ready(&mut status, |state| {
        state.conflicts.len() == removed.len() + 2
    })
    .await;
    assert!(
        blocked
            .conflicts
            .iter()
            .all(|issue| issue.reason == ConflictReason::NameCollision)
    );
    let before = if move_group {
        // The rename names only the directory. Its unbound children have
        // no SQL observations to tell the worker which old names to release.
        let free = fixture.root.join("free");
        fs::rename(group, &free).unwrap();
        let moved = ready(&mut status, |state| {
            state.cursor > blocked.cursor
                && removed
                    .iter()
                    .all(|path| disk_id(&free.join(path.file_name().unwrap())).is_some())
        })
        .await;
        // Drain the new files' publication echoes before counting retries.
        let marker = fixture.root.join("marker.md");
        fs::write(&marker, "# Marker\n").unwrap();
        ready(&mut status, |state| {
            state.cursor > moved.cursor && disk_id(&marker).is_some()
        })
        .await
    } else {
        for path in &removed {
            fs::remove_file(path).unwrap();
        }
        ready(&mut status, |state| state.conflicts.len() == 2).await
    };
    assert_eq!(before.conflicts.len(), 2, "{before:?}");
    assert!(
        before
            .conflicts
            .iter()
            .any(|issue| issue.path == "taken.md" && issue.reason == ConflictReason::NameCollision)
    );
    assert!(before.conflicts.iter().any(|issue| {
        issue.path == "taken.md/live.md" && issue.reason == ConflictReason::NameCollision
    }));
    assert_eq!(disk_id(&live), None);

    // Trashing the canonical owner releases `taken.md` and proves that the worker
    // drained the removed/moved arrivals from the waiting group.
    fixture
        .store
        .delete_note(
            context(&fixture.scope),
            Mutation {
                identity: identity(&fixture.scope, 102),
                preconditions: Preconditions::default(),
                input: DeleteNote {
                    note: owner,
                    disposition: DeleteDisposition::Trash,
                },
            },
        )
        .await
        .unwrap();
    let settled = ready(&mut status, |state| {
        state.conflicts.is_empty() && disk_id(&live).is_some()
    })
    .await;
    assert!(settled.conflicts.is_empty(), "{settled:?}");
    let checks = settled.work.path_checks - before.work.path_checks;
    assert!(checks < removed.len() as u64, "{checks} path checks");
    worker.shutdown().await.unwrap();
    fixture.runtime.shutdown().await.unwrap();
}

#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_vanished_nonportable_name_does_not_block_later_trash() {
    let fixture = Fixture::open().await;
    let note = fixture.create("other", 101).await;
    let other = fixture.root.join("other.md");
    let worker = fixture.start().await;
    let mut status = worker.status();
    let before = ready(&mut status, |_| disk_id(&other).as_ref() == Some(&note)).await;

    let lock = hold_git_lock(&fixture, &mut status).await;
    let temporary = fixture.root.join("aux.md");
    fs::write(&temporary, "# Temporary\n").unwrap();
    fs::remove_file(temporary).unwrap();
    let marker = fixture.root.join("marker.md");
    fs::write(&marker, "# Marker\n").unwrap();
    fs::remove_file(lock).unwrap();
    // The marker proves the worker processed the checkout window.
    let after = ready(&mut status, |state| {
        state.cursor > before.cursor && disk_id(&marker).is_some()
    })
    .await;
    assert_later_trash(&fixture, &mut status, &note, after.cursor).await;
    worker.shutdown().await.unwrap();
    fixture.runtime.shutdown().await.unwrap();
}

#[cfg(target_os = "linux")]
async fn assert_later_trash(
    fixture: &Fixture,
    status: &mut watch::Receiver<VaultStatus>,
    note: &NoteId,
    after: SpaceSeq,
) {
    fs::remove_file(fixture.root.join("other.md")).unwrap();
    let settled = tokio::time::timeout(
        Duration::from_secs(8),
        ready(status, |state| state.cursor > after),
    )
    .await
    .unwrap_or_else(|_| panic!("later Trash was blocked: {:?}", status.borrow()));
    assert!(settled.conflicts.is_empty(), "{settled:?}");
    assert!(
        fixture
            .store
            .read_vault_note(&context(&fixture.scope), note)
            .await
            .unwrap()
            .is_none()
    );
}

#[derive(Default)]
pub(super) struct PauseFirstPin {
    only: Option<NoteId>,
    paused: AtomicBool,
    entered: Notify,
    resume: Notify,
}

impl PauseFirstPin {
    #[cfg(target_os = "linux")]
    pub(super) fn for_note(note: NoteId) -> Self {
        Self {
            only: Some(note),
            ..Self::default()
        }
    }

    pub(super) async fn wait(&self) {
        tokio::time::timeout(Duration::from_secs(8), self.entered.notified())
            .await
            .expect("the worker must check the filename before publishing");
    }

    #[cfg(target_os = "linux")]
    async fn resume_seed_after_event(&self, worker: &VaultSupervisor, path: &str, removal: bool) {
        tokio::time::timeout(Duration::from_secs(8), async {
            let mut poll = tokio::time::interval(Duration::from_millis(10));
            while !worker.has_queued_event(Path::new(path), removal) {
                poll.tick().await;
            }
        })
        .await
        .expect("native watcher did not queue the event");
        self.release();
    }

    pub(super) fn release(&self) {
        self.resume.notify_one();
    }
}

impl LiveCollabInterceptor for PauseFirstPin {
    fn filename_pin(&self, _ctx: SpaceContext, note: NoteId) -> PortFuture<'_, FilenamePin> {
        Box::pin(async move {
            if self.only.as_ref().is_none_or(|id| id == &note)
                && !self.paused.swap(true, Ordering::AcqRel)
            {
                self.entered.notify_one();
                self.resume.notified().await;
            }
            Ok(FilenamePin::Unpinned)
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

#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn observed_rename_is_durable_before_the_room_pin_returns() {
    let fixture = Fixture::open().await;
    let note = fixture.create("source", 101).await;
    let target = fixture.root.join("target.md");
    let source = fixture.root.join("source.md");
    let worker = fixture.start().await;
    ready(&mut worker.status(), |_| {
        disk_id(&source).as_ref() == Some(&note)
    })
    .await;
    worker.shutdown().await.unwrap();

    let pin = Arc::new(PauseFirstPin::for_note(note.clone()));
    let worker = fixture.start_with_collaboration(Some(pin.clone())).await;
    let before = ready(&mut worker.status(), |_| true).await;
    fs::rename(&source, &target).unwrap();
    fs::write(&target, "# Start\n\nInitial words.\n").unwrap();
    pin.wait().await;
    let record = move_records(&fixture).await.pop().unwrap();
    let evidence: serde_json::Value = serde_json::from_slice(&fs::read(&record).unwrap()).unwrap();
    assert_eq!(evidence["note"], note.as_str());
    assert_eq!(evidence["source"], "source.md");
    assert_eq!(evidence["target"], "target.md");
    pin.release();
    ready(&mut worker.status(), |status| status.cursor > before.cursor).await;
    assert_target_owner(&fixture, &note).await;
    assert!(!record.exists());
    worker.shutdown().await.unwrap();
    fixture.runtime.shutdown().await.unwrap();
}

#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn canonical_rename_waits_for_git_when_checkout_starts_during_the_pin_check() {
    let fixture = Fixture::open().await;
    let note = fixture.create("source", 101).await;
    let source = fixture.root.join("source.md");
    let target = fixture.root.join("target.md");
    let worker = fixture.start().await;
    ready(&mut worker.status(), |_| {
        disk_id(&source).as_ref() == Some(&note)
    })
    .await;
    worker.shutdown().await.unwrap();

    let through = fixture.rename(&note, "target", 102).await;
    let git = fixture.root.join(".git");
    fs::create_dir(&git).unwrap();
    let lock = git.join("index.lock");
    let pin = Arc::new(PauseFirstPin::default());
    let worker = fixture.start_with_collaboration(Some(pin.clone())).await;
    let mut status = worker.status();
    // The seed has already read the renamed head and the old disk binding.
    pin.wait().await;
    fs::write(&lock, "").unwrap();
    pin.resume_seed_after_event(&worker, ".git/index.lock", false)
        .await;
    tokio::time::timeout(
        Duration::from_secs(8),
        status.wait_for(|state| state.phase == SyncPhase::WaitingForGit),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(disk_id(&source).as_ref(), Some(&note));
    assert!(!target.exists());
    let ctx = context(&fixture.scope);
    let binding = fixture.store.vault_binding(&ctx).await.unwrap().unwrap();
    let held = fixture
        .store
        .vault_observation_for(&ctx, &binding, &note)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(held.path.relative, "source.md");

    fs::remove_file(lock).unwrap();
    let settled = ready(&mut status, |state| {
        state.cursor >= through && target.exists() && !source.exists()
    })
    .await;
    assert_eq!(settled.cursor, through);
    assert!(settled.conflicts.is_empty(), "{settled:?}");
    assert_target_owner(&fixture, &note).await;
    worker.shutdown().await.unwrap();
    fixture.runtime.shutdown().await.unwrap();
}

#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rename_cycle_resumes_after_a_room_opens_during_recheck() {
    rename_cycle_with_room(false).await;
}

#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rename_cycle_resumes_after_a_room_opens_while_checking_the_next_owner() {
    rename_cycle_with_room(true).await;
}

#[cfg(target_os = "linux")]
async fn rename_cycle_with_room(wait_for_next_owner: bool) {
    use std::{
        collections::HashSet,
        sync::{Mutex, OnceLock},
    };

    struct PauseRecheck {
        seeded: Mutex<HashSet<NoteId>>,
        first_owner: OnceLock<NoteId>,
        wait_for_next_owner: bool,
        pause: PauseFirstPin,
    }

    impl LiveCollabInterceptor for PauseRecheck {
        fn filename_pin(&self, ctx: SpaceContext, note: NoteId) -> PortFuture<'_, FilenamePin> {
            // Seed checks each note once. The cycle can start at either owner.
            if !self.seeded.lock().unwrap().insert(note.clone()) {
                let first = self.first_owner.get_or_init(|| note.clone());
                if !self.wait_for_next_owner || first != &note {
                    return self.pause.filename_pin(ctx, note);
                }
            }
            Box::pin(async { Ok(FilenamePin::Unpinned) })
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

    let fixture = Fixture::open().await;
    let first = fixture.create("a", 101).await;
    let second = fixture.create("b", 102).await;
    let a = fixture.root.join("a.md");
    let b = fixture.root.join("b.md");
    let worker = fixture.start().await;
    ready(&mut worker.status(), |_| a.exists() && b.exists()).await;
    worker.shutdown().await.unwrap();

    fixture.rename(&first, "temporary", 103).await;
    fixture.rename(&second, "a", 104).await;
    let through = fixture.rename(&first, "b", 105).await;
    let gate = Arc::new(PauseRecheck {
        seeded: Mutex::default(),
        first_owner: OnceLock::new(),
        wait_for_next_owner,
        pause: PauseFirstPin::default(),
    });
    let worker = fixture.start_with_collaboration(Some(gate.clone())).await;
    let mut status = worker.status();
    // Pin the owner selected for withdrawal either during its lease check
    // or after that check has passed, while its peer is being checked.
    gate.pause.wait().await;
    let close = open_session(&fixture, gate.first_owner.get().unwrap()).await;
    gate.pause.release();
    let held = ready(&mut status, |state| state.cursor >= through).await;
    assert_eq!(disk_id(&a).as_ref(), Some(&first));
    assert_eq!(disk_id(&b).as_ref(), Some(&second));
    assert!(!held.conflicts.is_empty(), "{held:?}");
    wait_for_quiet(&mut status).await;
    assert_eq!(status.borrow().work.path_checks, held.work.path_checks);
    assert_eq!(status.borrow().work.hashed_files, held.work.hashed_files);
    assert_eq!(disk_id(&a).as_ref(), Some(&first));
    assert_eq!(disk_id(&b).as_ref(), Some(&second));

    let ctx = context(&fixture.scope);
    fixture
        .store
        .close_collab_session(&ctx.budget, close)
        .await
        .unwrap();
    let settled = tokio::time::timeout(
        Duration::from_secs(5),
        ready(&mut status, |state| state.conflicts.is_empty()),
    )
    .await
    .unwrap_or_else(|_| {
        panic!(
            "the cycle stayed blocked after close: {:?}",
            status.borrow()
        )
    });
    assert_eq!(settled.cursor, through);
    assert_eq!(fixture.store.vault_head(&ctx).await.unwrap(), through);
    let binding = fixture.store.vault_binding(&ctx).await.unwrap().unwrap();
    for (note, path) in [(first, "b.md"), (second, "a.md")] {
        let observed = fixture
            .store
            .vault_observation_for(&ctx, &binding, &note)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(observed.path.relative, path);
        assert_eq!(disk_id(&fixture.root.join(path)), Some(note));
    }
    worker.shutdown().await.unwrap();
    fixture.runtime.shutdown().await.unwrap();
}

#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_nonportable_name_vanishing_during_seed_does_not_block_later_trash() {
    let fixture = Fixture::open().await;
    let note = fixture.create("other", 101).await;
    let other = fixture.root.join("other.md");
    let seed = Arc::new(PauseFirstPin::default());
    let worker = fixture.start_with_collaboration(Some(seed.clone())).await;
    let mut status = worker.status();
    seed.wait().await;
    let temporary = fixture.root.join("aux.md");
    fs::write(&temporary, "# Temporary\n").unwrap();
    fs::remove_file(temporary).unwrap();
    seed.resume_seed_after_event(&worker, "aux.md", true).await;
    let before = tokio::time::timeout(
        Duration::from_secs(8),
        ready(&mut status, |_| disk_id(&other).as_ref() == Some(&note)),
    )
    .await
    .expect("seed must settle after the temporary file disappears");
    assert_later_trash(&fixture, &mut status, &note, before.cursor).await;
    worker.shutdown().await.unwrap();
    fixture.runtime.shutdown().await.unwrap();
}

#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn removing_a_case_collision_during_seed_resumes_import_and_trash() {
    let fixture = Fixture::open().await;
    let note = fixture.create("other", 101).await;
    let kept = fixture.root.join("invoice.md");
    let removed = fixture.root.join("Invoice.md");
    fs::write(&kept, "# Keep this invoice\n").unwrap();
    fs::write(&removed, "# Duplicate\n").unwrap();
    let seed = Arc::new(PauseFirstPin::default());
    let worker = fixture.start_with_collaboration(Some(seed.clone())).await;
    let mut status = worker.status();
    seed.wait().await;
    // Both names blocked import during inventory. Only the removed name
    // gets a notification while the worker publishes the unrelated note.
    assert_eq!(disk_id(&kept), None);
    fs::remove_file(&removed).unwrap();
    seed.resume_seed_after_event(&worker, "Invoice.md", true)
        .await;
    let imported = tokio::time::timeout(
        Duration::from_secs(8),
        ready(&mut status, |_| disk_id(&kept).is_some()),
    )
    .await
    .unwrap_or_else(|_| panic!("the remaining invoice was blocked: {:?}", status.borrow()));
    assert!(imported.conflicts.is_empty(), "{imported:?}");
    let invoice = fixture
        .store
        .read_vault_note(&context(&fixture.scope), &disk_id(&kept).unwrap())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(invoice.carrier, "# Keep this invoice\n");
    assert!(!removed.exists());
    assert_later_trash(&fixture, &mut status, &note, imported.cursor).await;
    worker.shutdown().await.unwrap();
    fixture.runtime.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn live_trash_during_publication_releases_the_name_for_its_successor() {
    let fixture = Fixture::open().await;
    let ctx = context(&fixture.scope);
    let target = fixture.root.join("inbox.md");
    let pin = Arc::new(PauseFirstPin::default());
    let worker = fixture.start_with_collaboration(Some(pin.clone())).await;
    let mut status = worker.status();
    ready(&mut status, |_| true).await;

    // The feed has read the original head, but its file has no SQL stamp yet.
    let original = fixture.create("inbox", 113).await;
    pin.wait().await;
    assert!(!target.exists());
    fixture
        .store
        .delete_note(
            ctx.clone(),
            Mutation {
                identity: identity(&fixture.scope, 116),
                preconditions: Preconditions::default(),
                input: DeleteNote {
                    note: original,
                    disposition: DeleteDisposition::Trash,
                },
            },
        )
        .await
        .unwrap();
    let successor = fixture.create("inbox", 117).await;
    let through = fixture.store.vault_head(&ctx).await.unwrap();
    pin.release();

    let settled = tokio::time::timeout(
        Duration::from_secs(8),
        ready(&mut status, |state| {
            state.cursor >= through && disk_id(&target).as_ref() == Some(&successor)
        }),
    )
    .await
    .unwrap_or_else(|_| panic!("the successor was blocked: {:?}", status.borrow()));
    assert!(settled.conflicts.is_empty(), "{settled:?}");
    assert_eq!(settled.cursor, through);
    let binding = fixture.store.vault_binding(&ctx).await.unwrap().unwrap();
    let current = fixture
        .store
        .vault_observation_at(&ctx, &binding, "inbox.md")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(current.note, successor);
    worker.shutdown().await.unwrap();
    fixture.runtime.shutdown().await.unwrap();
}

#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn checkout_recreating_a_renamed_directory_trashes_its_missing_child() {
    checkout_reusing_directory_name(None, true).await;
}

#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn checkout_replacing_a_directory_with_a_file_trashes_its_missing_child() {
    checkout_reusing_directory_name(Some("external"), true).await;
}

#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn checkout_replacing_a_directory_with_a_file_preserves_the_moved_child_id() {
    checkout_reusing_directory_name(Some("external"), false).await;
}

#[cfg(target_os = "linux")]
async fn checkout_reusing_directory_name(replacement: Option<&str>, remove_child: bool) {
    let fixture = Fixture::open().await;
    let source = fixture.root.join("before");
    let moved = fixture.root.join("after");
    fs::create_dir(&source).unwrap();
    let path = source.join("doc.md");
    fs::write(&path, "# Original\n").unwrap();
    let worker = fixture.start().await;
    let mut status = worker.status();
    let before = ready(&mut status, |_| disk_id(&path).is_some()).await;
    let note = disk_id(&path).unwrap();
    // Drain the publication echo so no event names the original child.
    wait_for_quiet(&mut status).await;
    let lock = hold_git_lock(&fixture, &mut status).await;
    fs::rename(&source, &moved).unwrap();
    if let Some(contents) = replacement {
        fs::write(&source, contents).unwrap();
    } else {
        fs::create_dir(&source).unwrap();
    }
    let target = moved.join("doc.md");
    if remove_child {
        // Let the watcher follow the directory before deleting the child.
        wait_for_quiet(&mut status).await;
        fs::remove_file(&target).unwrap();
    }
    wait_for_quiet(&mut status).await;
    assert_eq!(status.borrow().cursor, before.cursor);
    fs::remove_file(lock).unwrap();

    let settled = tokio::time::timeout(
        Duration::from_secs(10),
        ready(&mut status, |state| state.cursor > before.cursor),
    )
    .await
    .unwrap_or_else(|_| {
        panic!(
            "the old directory's child was skipped: {:?}",
            status.borrow()
        )
    });
    assert!(settled.conflicts.is_empty(), "{settled:?}");
    if let Some(contents) = replacement {
        assert_eq!(fs::read_to_string(&source).unwrap(), contents);
    }
    let ctx = context(&fixture.scope);
    let binding = fixture.store.vault_binding(&ctx).await.unwrap().unwrap();
    let current = fixture.store.read_vault_note(&ctx, &note).await.unwrap();
    let observation = fixture
        .store
        .vault_observation_for(&ctx, &binding, &note)
        .await
        .unwrap();
    if remove_child {
        assert!(!target.exists());
        assert!(current.is_none());
        assert!(observation.is_none());
        assert!(
            !fixture
                .store
                .vault_is_purge_fenced(&ctx, &binding, &note)
                .await
                .unwrap()
        );
    } else {
        assert_eq!(current.unwrap().folders, ["after"]);
        assert_eq!(observation.unwrap().path.relative, "after/doc.md");
        assert_eq!(disk_id(&target), Some(note));
    }
    worker.shutdown().await.unwrap();
    fixture.runtime.shutdown().await.unwrap();
}

#[cfg(target_os = "linux")]
async fn assert_target_owner(fixture: &Fixture, note: &NoteId) {
    let ctx = context(&fixture.scope);
    let binding = fixture.store.vault_binding(&ctx).await.unwrap().unwrap();
    let observation = fixture
        .store
        .vault_observation_for(&ctx, &binding, note)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(observation.path.relative, "target.md");
    assert_eq!(
        disk_id(&fixture.root.join("target.md")).as_ref(),
        Some(note)
    );
    assert!(!fixture.root.join("source.md").exists());
}

#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_second_git_lock_retries_the_remaining_moves_without_another_save() {
    struct RelockOnMove {
        first: NoteId,
        lock: PathBuf,
        once: std::sync::Once,
    }

    impl LiveCollabInterceptor for RelockOnMove {
        fn filename_pin(&self, _ctx: SpaceContext, note: NoteId) -> PortFuture<'_, FilenamePin> {
            Box::pin(async move {
                if note == self.first {
                    self.once.call_once(|| {
                        fs::File::create_new(&self.lock).unwrap();
                    });
                }
                Ok(FilenamePin::Unpinned)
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

    let fixture = Fixture::open().await;
    let first = fixture.create("x", 101).await;
    let second = fixture.create("y", 102).await;
    let worker = fixture.start().await;
    let mut status = worker.status();
    let before = ready(&mut status, |_| true).await;
    let lock = hold_git_lock(&fixture, &mut status).await;
    // Both moves enter one window. The writer checks the pin for a.md
    // after the worker has admitted the batch and before it moves b.md.
    fixture
        .store
        .register_collab_interceptor(Arc::new(RelockOnMove {
            first: first.clone(),
            lock: lock.clone(),
            once: std::sync::Once::new(),
        }))
        .unwrap();
    let a = fixture.root.join("a.md");
    let b = fixture.root.join("b.md");
    fs::rename(fixture.root.join("x.md"), &a).unwrap();
    fs::rename(fixture.root.join("y.md"), &b).unwrap();
    fs::write(&b, "# Start\n\nInitial words.\n").unwrap();
    wait_for_quiet(&mut status).await;
    fs::remove_file(&lock).unwrap();
    tokio::time::timeout(
        Duration::from_secs(10),
        status.wait_for(|state| {
            state.phase == SyncPhase::WaitingForGit
                && state.work.parsed_carriers >= before.work.parsed_carriers + 2
        }),
    )
    .await
    .expect("the second checkout must interrupt the batch")
    .unwrap();
    assert!(lock.exists());
    assert_eq!(disk_id(&b), None);
    fs::remove_file(lock).unwrap();

    // A separate import proves the worker consumed events after unlocking.
    let marker = fixture.root.join("marker.md");
    fs::write(&marker, "# Marker\n").unwrap();
    let settled = ready(&mut status, |_| disk_id(&marker).is_some()).await;
    assert!(settled.conflicts.is_empty(), "{settled:?}");
    let ctx = context(&fixture.scope);
    let binding = fixture.store.vault_binding(&ctx).await.unwrap().unwrap();
    for (note, path) in [(first, "a.md"), (second, "b.md")] {
        let observed = fixture
            .store
            .vault_observation_for(&ctx, &binding, &note)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(observed.path.relative, path);
        assert_eq!(disk_id(&fixture.root.join(path)), Some(note));
    }
    worker.shutdown().await.unwrap();
    fixture.runtime.shutdown().await.unwrap();
}

#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn full_inventory_keeps_a_rename_already_queued_while_waiting_for_git() {
    pinned_queued_move(false).await;
}

#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pinned_headerless_move_survives_worker_restart() {
    pinned_queued_move(true).await;
}

#[cfg(target_os = "linux")]
async fn pinned_queued_move(restart: bool) {
    let fixture = Fixture::open().await;
    let note = fixture.create("source", 101).await;
    let source = fixture.root.join("source.md");
    let target = fixture.root.join("target.md");
    let worker = fixture.start().await;
    let mut status = worker.status();
    let before = ready(&mut status, |_| disk_id(&source) == Some(note.clone())).await;
    let close = open_session(&fixture, &note).await;

    let lock = hold_git_lock(&fixture, &mut status).await;
    fs::rename(&source, &target).unwrap();
    fs::write(&target, "# Start\n\nInitial words.\n").unwrap();
    // Let the worker drain the watcher window into its Git backlog.
    wait_for_quiet(&mut status).await;
    worker.reconcile().await.unwrap();
    wait_for_quiet(&mut status).await;
    fs::remove_file(lock).unwrap();
    let held = ready(&mut status, |state| {
        state.work.enumerated_directories > before.work.enumerated_directories
    })
    .await;
    assert!(held.conflicts.is_empty(), "{held:?}");
    assert_eq!(disk_id(&target), None);
    let worker = if restart {
        worker.shutdown().await.unwrap();
        let reopened = fixture.start().await;
        status = reopened.status();
        let pinned = ready(&mut status, |_| true).await;
        assert_eq!(pinned.cursor, held.cursor);
        assert!(pinned.conflicts.is_empty(), "{pinned:?}");
        assert_eq!(disk_id(&target), None);
        reopened
    } else {
        worker
    };
    fixture
        .store
        .close_collab_session(&context(&fixture.scope).budget, close)
        .await
        .unwrap();
    let settled = ready(&mut status, |_| disk_id(&target).is_some()).await;
    assert!(settled.conflicts.is_empty(), "{settled:?}");
    assert_target_owner(&fixture, &note).await;
    worker.shutdown().await.unwrap();
    fixture.runtime.shutdown().await.unwrap();
}

#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn paired_headerless_move_survives_a_competing_copy() {
    competing_copy("copy.md", false).await;
}

#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn paired_headerless_move_survives_a_case_collision_across_restart() {
    competing_copy("TARGET.md", true).await;
}

#[cfg(target_os = "linux")]
async fn competing_copy(copy_name: &str, restart: bool) {
    use notarium_vault::ConflictReason;

    let fixture = Fixture::open().await;
    let note = fixture.create("source", 101).await;
    let source = fixture.root.join("source.md");
    let target = fixture.root.join("target.md");
    let copy = fixture.root.join(copy_name);
    let worker = fixture.start().await;
    let mut status = worker.status();
    let before = ready(&mut status, |_| disk_id(&source) == Some(note.clone())).await;

    let lock = hold_git_lock(&fixture, &mut status).await;
    fs::copy(&source, &copy).unwrap();
    fs::rename(&source, &target).unwrap();
    fs::write(&target, "# Start\n\nInitial words.\n").unwrap();
    wait_for_quiet(&mut status).await;
    fs::remove_file(lock).unwrap();
    let disputed = ready(&mut status, |state| {
        [copy_name, "target.md"].iter().all(|path| {
            state
                .conflicts
                .iter()
                .any(|issue| issue.path == *path && issue.reason == ConflictReason::NameCollision)
        })
    })
    .await;
    assert_eq!(disputed.cursor, before.cursor);
    assert_eq!(disk_id(&target), None);
    assert_eq!(disk_id(&copy).as_ref(), Some(&note));

    // The next cut sees only the removal of the other claimant.
    let worker = if restart {
        worker.shutdown().await.unwrap();
        fs::remove_file(copy).unwrap();
        let worker = fixture.start().await;
        status = worker.status();
        worker
    } else {
        fs::remove_file(copy).unwrap();
        worker
    };
    let settled = ready(&mut status, |state| state.cursor > disputed.cursor).await;
    assert!(settled.conflicts.is_empty(), "{settled:?}");
    assert_target_owner(&fixture, &note).await;
    worker.shutdown().await.unwrap();
    fixture.runtime.shutdown().await.unwrap();
}

#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pinned_headerless_move_follows_later_file_and_directory_renames() {
    pinned_rename_chain(true).await;
}

#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pinned_move_keeps_its_pair_when_a_later_save_removes_the_header() {
    pinned_rename_chain(false).await;
}

#[cfg(target_os = "linux")]
async fn pinned_rename_chain(strip_early: bool) {
    let fixture = Fixture::open().await;
    let note = fixture.create("source", 101).await;
    let source = fixture.root.join("source.md");
    let middle = fixture.root.join("middle.md");
    let first = fixture.root.join("first");
    let last = fixture.root.join("last");
    let target = last.join("final.md");
    fs::create_dir(&first).unwrap();
    let worker = fixture.start().await;
    let mut status = worker.status();
    let before = ready(&mut status, |_| disk_id(&source) == Some(note.clone())).await;
    let close = open_session(&fixture, &note).await;
    fs::rename(&source, &middle).unwrap();
    let strip = || fs::write(&middle, "# Start\n\nInitial words.\n").unwrap();
    if strip_early {
        strip();
    }
    let held = ready(&mut status, |state| {
        state.work.parsed_carriers > before.work.parsed_carriers
    })
    .await;
    assert_eq!(disk_id(&middle), (!strip_early).then(|| note.clone()));
    if !strip_early {
        strip();
    }

    // Reuse a name in the same window and move the containing directory.
    let temporary = fixture.root.join("temporary.md");
    fs::rename(&middle, &temporary).unwrap();
    fs::rename(&temporary, &middle).unwrap();
    fs::rename(&middle, first.join("final.md")).unwrap();
    fs::rename(&first, &last).unwrap();
    let moved = ready(&mut status, |state| {
        state.work.parsed_carriers > held.work.parsed_carriers
    })
    .await;
    assert!(moved.conflicts.is_empty(), "{moved:?}");
    assert_eq!(disk_id(&target), None);
    assert_eq!(move_records(&fixture).await.len(), 1);
    let ctx = context(&fixture.scope);
    fixture
        .store
        .close_collab_session(&ctx.budget, close)
        .await
        .unwrap();
    ready(&mut status, |_| disk_id(&target).is_some()).await;
    assert_eq!(disk_id(&target), Some(note.clone()));
    let current = fixture
        .store
        .read_vault_note(&ctx, &note)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(current.slug, "final");
    assert_eq!(current.folders, ["last"]);
    assert!(!source.exists());
    worker.shutdown().await.unwrap();
    fixture.runtime.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn active_session_defers_only_its_missing_file_even_without_an_interceptor() {
    let fixture = Fixture::open().await;
    let note = fixture.create("source", 101).await;
    let source = fixture.root.join("source.md");
    let worker = fixture.start().await;
    ready(&mut worker.status(), |_| source.exists()).await;
    worker.shutdown().await.unwrap();

    let ctx = context(&fixture.scope);
    let close = open_session(&fixture, &note).await;
    fs::remove_file(&source).unwrap();
    let worker = fixture.start().await;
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
async fn active_session_defers_a_disk_edit_without_stalling_the_feed() {
    check_deferred_edit(false).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn closed_dirty_session_defers_only_its_disk_edit_until_settlement() {
    check_deferred_edit(true).await;
}

async fn check_deferred_edit(dirty: bool) {
    use notarium_canonical::{AppendCollabUpdate, CollabCarrierSettlement, CollabSettlementActor};
    let fixture = Fixture::open().await;
    let note = fixture.create("source", 101).await;
    let source = fixture.root.join("source.md");
    let worker = fixture.start().await;
    ready(&mut worker.status(), |_| {
        disk_id(&source) == Some(note.clone())
    })
    .await;
    worker.shutdown().await.unwrap();

    let ctx = context(&fixture.scope);
    let mut close = open_session(&fixture, &note).await;
    if dirty {
        fixture
            .store
            .append_collab_update(
                &ctx.budget,
                AppendCollabUpdate {
                    scope: fixture.scope.clone(),
                    note: note.clone(),
                    owner_id: close.owner_id.clone().unwrap(),
                    expected_lease: close.expected_lease,
                    expected_lineage: close.expected_lineage,
                    update_seq: 1,
                    update_bytes: vec![42],
                },
            )
            .await
            .unwrap();
        let closed = fixture
            .store
            .close_collab_session(&ctx.budget, close.clone())
            .await
            .unwrap();
        assert!(closed.carrier_dirty);
        close.expected_lease = closed.lease_epoch;
    }
    let edited = fs::read_to_string(&source)
        .unwrap()
        .replace("Initial words.", "Disk edit.");
    fs::write(&source, &edited).unwrap();
    let worker = fixture.start().await;
    let mut status = worker.status();
    let cursor = tokio::time::timeout(
        Duration::from_secs(8),
        assert_unblocked(&fixture, &mut status, &note),
    )
    .await
    .unwrap_or_else(|_| {
        panic!(
            "the room blocked sibling publication: {:?}",
            *status.borrow()
        )
    });
    assert_eq!(fs::read_to_string(&source).unwrap(), edited);
    let held = fixture
        .store
        .read_vault_note(&ctx, &note)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(held.carrier, "# Start\n\nInitial words.\n");

    if dirty {
        let active = fixture
            .store
            .open_collab_session(
                &ctx.budget,
                OpenCollabSession {
                    scope: fixture.scope.clone(),
                    note: note.clone(),
                    owner_id: close.owner_id.clone().unwrap(),
                    expected_carrier_rev: held.note.revision,
                    expected_lease: Some(close.expected_lease),
                    expected_lineage: Some(close.expected_lineage),
                    initial_yrs_snapshot: None,
                    allow_fenced_recovery: false,
                },
            )
            .await
            .unwrap();
        close.expected_lease = active.lease_epoch;
        close.final_yrs_snapshot = Some(vec![42]);
        close.compacted_through_update_seq = Some(0);
        close.carrier_settlement = Some(CollabCarrierSettlement {
            actor: CollabSettlementActor::writer(ctx.auth().clone()),
            carrier: held.carrier,
        });
    }
    fixture
        .store
        .close_collab_session(&ctx.budget, close)
        .await
        .unwrap();
    let settled = tokio::time::timeout(
        Duration::from_secs(8),
        ready(&mut status, |state| state.cursor > cursor),
    )
    .await
    .expect("closing the room must resume the edit without another save");
    assert!(settled.conflicts.is_empty(), "{settled:?}");
    let current = fixture
        .store
        .read_vault_note(&ctx, &note)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(current.carrier, "# Start\n\nDisk edit.\n");
    assert_eq!(fs::read_to_string(&source).unwrap(), edited);
    worker.shutdown().await.unwrap();
    fixture.runtime.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn active_session_pins_the_published_name_across_restart_without_an_interceptor() {
    let fixture = Fixture::open().await;
    let note = fixture.create("source", 101).await;
    let source = fixture.root.join("source.md");
    let target = fixture.root.join("target.md");
    let worker = fixture.start().await;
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

    let worker = fixture.start().await;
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
    let worker = fixture.start().await;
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

#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn polling_detects_an_in_place_edit_with_unchanged_mtime() {
    use std::{io::Write, os::unix::fs::PermissionsExt};

    let fixture = Fixture::open().await;
    let source = fixture.root.join("open/source.md");
    fs::create_dir(fixture.root.join("open")).unwrap();
    fs::write(&source, "# Initial\n").unwrap();
    let worker = fixture.start().await;
    ready(&mut worker.status(), |_| disk_id(&source).is_some()).await;
    worker.shutdown().await.unwrap();
    let note = disk_id(&source).unwrap();

    // Install a fresh watcher after publication so its echo cannot trigger
    // the read of the edited file. Keep the sibling inaccessible throughout.
    let Some(blocked) = block_native_watch(&fixture) else {
        fixture.runtime.shutdown().await.unwrap();
        return;
    };
    let worker = fixture.start().await;
    let mut status = worker.status();
    let before = ready(&mut status, |_| true).await;
    assert!(before.conflicts.iter().any(|issue| issue.path == "blocked"));

    let original = fs::read_to_string(&source).unwrap();
    let edited = original.replace("# Initial", "# Changed");
    assert_eq!(edited.len(), original.len());
    let mut file = fs::OpenOptions::new().write(true).open(&source).unwrap();
    let mtime = file.metadata().unwrap().modified().unwrap();
    file.write_all(edited.as_bytes()).unwrap();
    file.set_times(fs::FileTimes::new().set_modified(mtime))
        .unwrap();
    drop(file);
    assert_eq!(fs::metadata(&source).unwrap().modified().unwrap(), mtime);

    let accepted = tokio::time::timeout(
        Duration::from_secs(8),
        ready(&mut status, |state| state.cursor > before.cursor),
    )
    .await;
    worker.shutdown().await.unwrap();
    fs::set_permissions(&blocked, fs::Permissions::from_mode(0o700)).unwrap();
    accepted.expect("polling missed a save with unchanged size and mtime");
    let current = fixture
        .store
        .read_vault_note(&context(&fixture.scope), &note)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(current.carrier, "# Changed\n");
    assert_eq!(fs::read_to_string(&source).unwrap(), edited);
    fixture.runtime.shutdown().await.unwrap();
}

#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn polling_imports_an_unbound_file_when_read_access_returns_with_unchanged_mtime() {
    use std::os::unix::fs::PermissionsExt;

    let fixture = Fixture::open().await;
    let Some(blocked) = block_native_watch(&fixture) else {
        fixture.runtime.shutdown().await.unwrap();
        return;
    };

    let source = fixture.root.join("open/new.md");
    fs::create_dir(fixture.root.join("open")).unwrap();
    fs::write(&source, "# Incoming\n").unwrap();
    fs::set_permissions(&source, fs::Permissions::from_mode(0o000)).unwrap();
    let mtime = fs::metadata(&source).unwrap().modified().unwrap();
    let worker = fixture.start().await;
    let mut status = worker.status();
    let before = ready(&mut status, |_| true).await;
    assert_eq!(before.cursor, SpaceSeq::ZERO);
    for path in ["blocked", "open/new.md"] {
        assert!(before.conflicts.iter().any(|issue| {
            issue.path == path && issue.reason == notarium_vault::ConflictReason::UnsafePath
        }));
    }

    // Only the file permissions change. The sibling keeps native coverage
    // unavailable, so a fresh inventory on watch restoration cannot help.
    fs::set_permissions(&source, fs::Permissions::from_mode(0o600)).unwrap();
    assert_eq!(fs::metadata(&source).unwrap().modified().unwrap(), mtime);
    let accepted = tokio::time::timeout(
        Duration::from_secs(8),
        ready(&mut status, |state| {
            state.cursor > before.cursor && disk_id(&source).is_some()
        }),
    )
    .await;
    worker.shutdown().await.unwrap();
    fs::set_permissions(&blocked, fs::Permissions::from_mode(0o700)).unwrap();
    let after = accepted.expect("polling missed restored read access to an unbound file");
    assert!(after.conflicts.iter().any(|issue| issue.path == "blocked"));
    assert!(
        !after
            .conflicts
            .iter()
            .any(|issue| issue.path == "open/new.md")
    );
    let current = fixture
        .store
        .read_vault_note(&context(&fixture.scope), &disk_id(&source).unwrap())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(current.carrier, "# Incoming\n");
    fixture.runtime.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn single_rename_waits_for_room_admission_before_changing_names() {
    let fixture = Fixture::open().await;
    let note = fixture.create("before", 101).await;
    let old = fixture.root.join("before.md");
    let new = fixture.root.join("after.md");
    let worker = fixture.start().await;
    ready(&mut worker.status(), |_| old.exists()).await;
    worker.shutdown().await.unwrap();

    let through = fixture.rename(&note, "after", 102).await;
    // The local room is being admitted. The active lease is not yet visible in SQL.
    let fence = fixture
        .store
        .room_fences()
        .get_or_init(&fixture.scope, &note);
    let admission = fence.lock().await;
    let worker = fixture.start().await;
    let mut status = worker.status();
    ready(&mut status, |state| state.cursor == through).await;
    assert_eq!(disk_id(&old).as_ref(), Some(&note));
    assert!(!new.exists());
    drop(admission);
    ready(&mut status, |_| {
        disk_id(&new).as_ref() == Some(&note) && !old.exists()
    })
    .await;
    worker.shutdown().await.unwrap();
    fixture.runtime.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_second_worker_cannot_rebind_during_publication() {
    let fixture = Fixture::open().await;
    let note = fixture.create("source", 101).await;
    let other = fixture.base.join("other");
    fs::create_dir(&other).unwrap();
    let roots = Arc::new(ValidatedRoots::open(fixture.roots.data_root(), Some(&other)).unwrap());
    let start = || {
        VaultSupervisor::start(
            roots.clone(),
            fixture.store.clone(),
            VaultConfig {
                context: context(&fixture.scope),
                owned_abilities: Vec::new(),
                live_collaboration: None,
                replace_binding: true,
            },
        )
    };
    let pin = Arc::new(PauseFirstPin::default());
    let worker = fixture.start_with_collaboration(Some(pin.clone())).await;
    pin.wait().await;
    let second = start().await;
    pin.release();
    assert!(matches!(second,
        Err(notarium_vault::sync::VaultError::Filesystem(error))
            if error.kind() == std::io::ErrorKind::WouldBlock
    ));
    ready(&mut worker.status(), |_| {
        disk_id(&fixture.root.join("source.md")).as_ref() == Some(&note)
    })
    .await;
    worker.shutdown().await.unwrap();

    let worker = start().await.unwrap();
    ready(&mut worker.status(), |_| {
        disk_id(&other.join("source.md")).as_ref() == Some(&note)
    })
    .await;
    worker.shutdown().await.unwrap();
    fixture.runtime.shutdown().await.unwrap();
}

#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn directory_reopened_during_checkout_keeps_receiving_events() {
    use std::os::unix::fs::{DirBuilderExt, PermissionsExt};

    let fixture = Fixture::open().await;
    let worker = fixture.start().await;
    let mut status = worker.status();
    ready(&mut status, |_| true).await;
    let lock = hold_git_lock(&fixture, &mut status).await;
    let dir = fixture.root.join("project");
    fs::DirBuilder::new().mode(0o000).create(&dir).unwrap();
    // Wait for inotify to process the create while the directory is unreadable.
    wait_for_quiet(&mut status).await;
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).unwrap();
    let first = dir.join("first.md");
    fs::write(&first, "# First\n").unwrap();
    fs::remove_file(lock).unwrap();
    ready(&mut status, |_| disk_id(&first).is_some()).await;
    wait_for_quiet(&mut status).await;
    let later = dir.join("later.md");
    fs::write(&later, "# Later\n").unwrap();
    tokio::time::timeout(
        Duration::from_secs(8),
        ready(&mut status, |_| disk_id(&later).is_some()),
    )
    .await
    .expect("the first scan must leave the directory watched");
    worker.shutdown().await.unwrap();
    fixture.runtime.shutdown().await.unwrap();
}

#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_unreadable_rename_rechecks_identity_across_restart() {
    check_unreadable_rename(false).await;
    check_unreadable_rename(true).await;
}

#[cfg(target_os = "linux")]
async fn check_unreadable_rename(replace: bool) {
    use std::os::unix::fs::PermissionsExt;

    if rustix::process::geteuid().as_raw() == 0 {
        return;
    }
    let fixture = Fixture::open().await;
    let note = fixture.create("source", 101).await;
    let source = fixture.root.join("source.md");
    let target = fixture.root.join("target.md");
    let worker = fixture.start().await;
    let mut status = worker.status();
    ready(&mut status, |_| disk_id(&source).as_ref() == Some(&note)).await;
    let lock = hold_git_lock(&fixture, &mut status).await;
    fs::rename(&source, &target).unwrap();
    fs::write(&target, "# Edited\n").unwrap();
    fs::set_permissions(&target, fs::Permissions::from_mode(0o000)).unwrap();
    wait_for_quiet(&mut status).await;
    fs::remove_file(lock).unwrap();
    ready(&mut status, |state| {
        state
            .conflicts
            .iter()
            .any(|issue| issue.path == "target.md")
    })
    .await;
    worker.shutdown().await.unwrap();

    if replace {
        let other = fixture.root.join("replacement");
        fs::write(&other, "# Edited\n").unwrap();
        fs::rename(other, &target).unwrap();
    } else {
        fs::set_permissions(&target, fs::Permissions::from_mode(0o600)).unwrap();
    }
    let worker = fixture.start().await;
    ready(&mut worker.status(), |_| disk_id(&target).is_some()).await;
    let owner = disk_id(&target).unwrap();
    if replace {
        assert_ne!(owner, note);
    } else {
        assert_eq!(owner, note);
    }
    assert!(fs::read_to_string(&target).unwrap().contains("# Edited"));
    worker.shutdown().await.unwrap();
    fixture.runtime.shutdown().await.unwrap();
}

#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn inaccessible_move_survives_another_rename_and_source_reuse() {
    use std::os::unix::fs::PermissionsExt;

    if rustix::process::geteuid().as_raw() == 0 {
        return;
    }
    let fixture = Fixture::open().await;
    let note = fixture.create("source", 101).await;
    let source = fixture.root.join("source.md");
    let middle = fixture.root.join("middle.md");
    let target = fixture.root.join("final.md");
    let other = fixture.root.join("other.md");
    let worker = fixture.start().await;
    let mut status = worker.status();
    ready(&mut status, |_| disk_id(&source).as_ref() == Some(&note)).await;
    let lock = hold_git_lock(&fixture, &mut status).await;
    fs::rename(&source, &middle).unwrap();
    fs::write(&middle, "# Original\n").unwrap();
    fs::set_permissions(&middle, fs::Permissions::from_mode(0o000)).unwrap();
    fs::remove_file(&lock).unwrap();
    ready(&mut status, |state| {
        state
            .conflicts
            .iter()
            .any(|issue| issue.path == "middle.md")
    })
    .await;

    fs::write(&lock, "").unwrap();
    status
        .wait_for(|state| state.phase == SyncPhase::WaitingForGit)
        .await
        .unwrap();
    fs::rename(&middle, &target).unwrap();
    fs::write(&source, "# Different inode\n").unwrap();
    fs::set_permissions(&source, fs::Permissions::from_mode(0o000)).unwrap();
    fs::rename(&source, &other).unwrap();
    fs::remove_file(&lock).unwrap();
    ready(&mut status, |state| {
        ["final.md", "other.md"]
            .iter()
            .all(|path| state.conflicts.iter().any(|issue| issue.path == *path))
    })
    .await;
    worker.shutdown().await.unwrap();

    for file in [&target, &other] {
        fs::set_permissions(file, fs::Permissions::from_mode(0o600)).unwrap();
    }
    let worker = fixture.start().await;
    ready(&mut worker.status(), |_| {
        disk_id(&target).is_some() && disk_id(&other).is_some()
    })
    .await;
    assert_eq!(disk_id(&target), Some(note.clone()));
    assert_ne!(disk_id(&other), Some(note));
    worker.shutdown().await.unwrap();
    fixture.runtime.shutdown().await.unwrap();
}

#[cfg(target_os = "linux")]
async fn move_records(fixture: &Fixture) -> Vec<PathBuf> {
    let ctx = context(&fixture.scope);
    let binding = fixture.store.vault_binding(&ctx).await.unwrap().unwrap();
    let directory = fixture
        .roots
        .data_root()
        .root()
        .join(format!("vault-notes-{}", binding.scope.space_id))
        .join(binding.generation.to_hex());
    fs::read_dir(directory)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| path.extension().is_some_and(|ext| ext == "move"))
        .collect()
}

#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reused_unreadable_destination_resolves_by_inode_after_restart() {
    use std::os::unix::fs::PermissionsExt;

    if rustix::process::geteuid().as_raw() == 0 {
        return;
    }
    let fixture = Fixture::open().await;
    let first = fixture.create("first", 102).await;
    let last = fixture.create("last", 101).await;
    let target = fixture.root.join("target.md");
    let worker = fixture.start().await;
    let mut status = worker.status();
    ready(&mut status, |_| {
        disk_id(&fixture.root.join("first.md")).as_ref() == Some(&first)
            && disk_id(&fixture.root.join("last.md")).as_ref() == Some(&last)
    })
    .await;
    let lock = hold_git_lock(&fixture, &mut status).await;
    for source in ["first.md", "last.md"] {
        if source == "last.md" {
            fs::write(&lock, "").unwrap();
            status
                .wait_for(|s| s.phase == SyncPhase::WaitingForGit)
                .await
                .unwrap();
        }
        fs::rename(fixture.root.join(source), &target).unwrap();
        fs::write(&target, "# Edited\n").unwrap();
        fs::set_permissions(&target, fs::Permissions::from_mode(0o000)).unwrap();
        fs::remove_file(&lock).unwrap();
        ready(&mut status, |s| {
            s.conflicts.iter().any(|issue| issue.path == "target.md")
        })
        .await;
    }
    worker.shutdown().await.unwrap();
    assert_eq!(move_records(&fixture).await.len(), 2);

    fs::set_permissions(&target, fs::Permissions::from_mode(0o600)).unwrap();
    let worker = fixture.start().await;
    ready(&mut worker.status(), |_| disk_id(&target).is_some()).await;
    assert_eq!(disk_id(&target), Some(last.clone()));
    assert_target_owner(&fixture, &last).await;
    assert!(move_records(&fixture).await.is_empty());
    worker.shutdown().await.unwrap();
    fixture.runtime.shutdown().await.unwrap();
}

#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn confirmed_single_link_inode_move_is_not_blocked_by_unreadable_former_target() {
    use std::os::unix::fs::PermissionsExt;

    if rustix::process::geteuid().as_raw() == 0 {
        return;
    }
    let fixture = Fixture::open().await;
    let note_a = fixture.create("a", 131).await;
    let path_a = fixture.root.join("a.md");
    let path_t = fixture.root.join("t.md");
    let path_x = fixture.root.join("x.md");
    let worker = fixture.start().await;
    let mut status = worker.status();
    ready(&mut status, |_| disk_id(&path_a).as_ref() == Some(&note_a)).await;

    // Window 1: move A -> t.md, strip ID, chmod 000 so .move(A, a.md -> t.md) is persisted.
    let lock = hold_git_lock(&fixture, &mut status).await;
    fs::rename(&path_a, &path_t).unwrap();
    fs::write(&path_t, "# Moved A\n").unwrap();
    fs::set_permissions(&path_t, fs::Permissions::from_mode(0o000)).unwrap();
    fs::remove_file(&lock).unwrap();
    ready(&mut status, |s| {
        s.conflicts.iter().any(|issue| issue.path == "t.md")
    })
    .await;

    // Window 2: move t.md -> x.md (now readable) while placing an unreadable foreign file at t.md.
    fs::write(&lock, "").unwrap();
    status
        .wait_for(|s| s.phase == SyncPhase::WaitingForGit)
        .await
        .unwrap();
    fs::rename(&path_t, &path_x).unwrap();
    fs::set_permissions(&path_x, fs::Permissions::from_mode(0o600)).unwrap();
    fs::write(&path_t, "# Foreign unreadable\n").unwrap();
    fs::set_permissions(&path_t, fs::Permissions::from_mode(0o000)).unwrap();
    fs::remove_file(&lock).unwrap();

    // x.md proves the exact single-link inode of A and must not be blocked by unreadable t.md.
    ready(&mut status, |_| disk_id(&path_x).as_ref() == Some(&note_a)).await;
    assert_eq!(disk_id(&path_x), Some(note_a.clone()));
    assert!(move_records(&fixture).await.is_empty());

    fs::set_permissions(&path_t, fs::Permissions::from_mode(0o600)).unwrap();
    worker.shutdown().await.unwrap();
    fixture.runtime.shutdown().await.unwrap();
}

#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pinned_rename_prunes_obsolete_moves_with_sibling_import_in_same_window() {
    let fixture = Fixture::open().await;
    let note = fixture.create("source", 132).await;
    let pin = Arc::new(RoomPin {
        note: note.clone(),
        held: AtomicBool::new(true),
    });
    let worker = fixture.start_with_collaboration(Some(pin)).await;
    let mut status = worker.status();
    let mut current = fixture.root.join("source.md");
    ready(&mut status, |_| disk_id(&current).as_ref() == Some(&note)).await;

    let lock = hold_git_lock(&fixture, &mut status).await;
    for step in 0..4usize {
        if step > 0 {
            fs::write(&lock, "").unwrap();
            status
                .wait_for(|s| s.phase == SyncPhase::WaitingForGit)
                .await
                .unwrap();
        }
        let next = fixture.root.join(format!("pinned-step-{step}.md"));
        fs::rename(&current, &next).unwrap();
        fs::write(&next, format!("# Pinned step {step}\n")).unwrap();
        // Create an unrelated file in the exact same watcher batch so phase-2 publishes it.
        let sibling = fixture.root.join(format!("sibling-{step}.md"));
        fs::write(&sibling, format!("# Sibling {step}\n")).unwrap();
        fs::remove_file(&lock).unwrap();
        ready(&mut status, |_| disk_id(&sibling).is_some()).await;
        current = next;
    }
    assert_eq!(
        move_records(&fixture).await.len(),
        1,
        "obsolete .move records must be pruned even when sibling files publish in the same batch"
    );
    worker.shutdown().await.unwrap();
    fixture.runtime.shutdown().await.unwrap();
}

#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn headerless_move_waits_for_continuation_and_reused_target_during_room_check() {
    headerless_move_continuation_during_room_wait(false).await;
}

#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn headerless_move_fences_continuation_and_reused_target_in_canonical_writer() {
    headerless_move_continuation_during_room_wait(true).await;
}

#[cfg(target_os = "linux")]
async fn headerless_move_continuation_during_room_wait(pause_in_canonical: bool) {
    let fixture = Fixture::open().await;
    let note = fixture.create("source", 133).await;
    let source = fixture.root.join("source.md");
    let target = fixture.root.join("target.md");
    let final_path = fixture.root.join("final.md");

    // First publish source.md so it has a durable SQL binding.
    let worker = fixture.start().await;
    ready(&mut worker.status(), |_| {
        disk_id(&source).as_ref() == Some(&note)
    })
    .await;
    worker.shutdown().await.unwrap();

    struct PauseMovePin {
        pause: PauseFirstPin,
        store: CanonicalStore,
    }

    impl LiveCollabInterceptor for PauseMovePin {
        fn filename_pin(&self, ctx: SpaceContext, note: NoteId) -> PortFuture<'_, FilenamePin> {
            self.pause.filename_pin(ctx, note)
        }

        fn intercept(&self, request: InterceptedMutation) -> PortFuture<'_, InterceptionResult> {
            let fences = self.store.room_fences();
            Box::pin(async move {
                let note = match &request.payload {
                    notarium_core::ports::InterceptedPayload::EditNote { note, .. } => note,
                    notarium_core::ports::InterceptedPayload::MoveBoardCard { card, .. } => {
                        &card.note
                    }
                    notarium_core::ports::InterceptedPayload::ExternalObservation {
                        observation,
                        ..
                    } => &observation.note,
                };
                match fences
                    .reserve_rollback(request.context.scope(), note, request.identity)
                    .await?
                {
                    RollbackReservation::Closed(res) => {
                        Ok(InterceptionResult::ClosedRoomReservation(res))
                    }
                    RollbackReservation::SkippedRoomActive => panic!("unexpected active room"),
                }
            })
        }

        fn reserve_rollback(
            &self,
            ctx: SpaceContext,
            note: NoteId,
            identity: CommandIdentity,
        ) -> PortFuture<'_, RollbackReservation> {
            let fences = self.store.room_fences();
            Box::pin(async move { fences.reserve_rollback(ctx.scope(), &note, identity).await })
        }
    }

    // Pause either on the vault's room_pinned check (before move_vault_note)
    // or on canonical's prepare_unpinned_move (inside move_vault_note, exercising
    // the writer watch_fence).
    let pause = Arc::new(PauseMovePin {
        pause: PauseFirstPin::for_note(note.clone()),
        store: fixture.store.clone(),
    });
    let worker = if pause_in_canonical {
        fixture
            .store
            .register_collab_interceptor(pause.clone() as Arc<dyn LiveCollabInterceptor>)
            .unwrap();
        fixture.start().await
    } else {
        fixture
            .start_with_collaboration(Some(pause.clone() as Arc<dyn LiveCollabInterceptor>))
            .await
    };
    let mut status = worker.status();
    ready(&mut status, |_| true).await;

    // Move source -> target without a notarium-id header.
    let lock = hold_git_lock(&fixture, &mut status).await;
    fs::rename(&source, &target).unwrap();
    fs::write(&target, "# Headerless moved body\n").unwrap();
    fs::remove_file(&lock).unwrap();

    pause.pause.wait().await;

    // While waiting on the room, continue target -> final (still headerless)
    // and immediately reuse target.md with a brand-new unrelated file.
    fs::rename(&target, &final_path).unwrap();
    fs::write(&target, "# Brand new reused target\n").unwrap();
    pause
        .pause
        .resume_seed_after_event(&worker, "final.md", false)
        .await;

    let settled = tokio::time::timeout(
        Duration::from_secs(10),
        ready(&mut status, |_| {
            disk_id(&final_path).as_ref() == Some(&note)
                && disk_id(&target).is_some_and(|id| id != note)
        }),
    )
    .await
    .unwrap_or_else(|_| {
        panic!(
            "move continuation did not converge (pause_in_canonical={pause_in_canonical}): final={:?}, target={:?}, status={:?}",
            disk_id(&final_path),
            disk_id(&target),
            status.borrow()
        )
    });
    assert!(settled.conflicts.is_empty(), "{settled:?}");
    let reused_id = disk_id(&target).unwrap();
    assert_ne!(reused_id, note);
    let ctx = context(&fixture.scope);
    let moved_note = fixture
        .store
        .read_vault_note(&ctx, &note)
        .await
        .unwrap()
        .unwrap();
    assert!(
        moved_note.carrier.contains("Headerless moved body"),
        "{}",
        moved_note.carrier
    );
    let reused_note = fixture
        .store
        .read_vault_note(&ctx, &reused_id)
        .await
        .unwrap()
        .unwrap();
    assert!(
        reused_note.carrier.contains("Brand new reused target"),
        "{}",
        reused_note.carrier
    );
    let binding = fixture.store.vault_binding(&ctx).await.unwrap().unwrap();
    let moved_obs = fixture
        .store
        .vault_observation_for(&ctx, &binding, &note)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(moved_obs.path.relative, "final.md");
    let reused_obs = fixture
        .store
        .vault_observation_for(&ctx, &binding, &reused_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(reused_obs.path.relative, "target.md");
    assert!(move_records(&fixture).await.is_empty());

    worker.shutdown().await.unwrap();
    fixture.runtime.shutdown().await.unwrap();
}
