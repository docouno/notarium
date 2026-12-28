#![cfg(target_os = "linux")]

use super::*;

fn collision(state: &VaultStatus, path: &str) -> bool {
    use notarium_vault::ConflictReason;

    state
        .conflicts
        .iter()
        .any(|issue| issue.path == path && issue.reason == ConflictReason::NameCollision)
}

async fn assert_observed(fixture: &Fixture, note: &NoteId, relative: &str) {
    let ctx = context(&fixture.scope);
    let binding = fixture.store.vault_binding(&ctx).await.unwrap().unwrap();
    let observed = fixture
        .store
        .vault_observation_for(&ctx, &binding, note)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(observed.path.relative, relative);
    assert_eq!(disk_id(&fixture.root.join(relative)).as_ref(), Some(note));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn canonical_case_rename_retires_only_the_confirmed_spelling() {
    let fixture = Fixture::open().await;
    let note = fixture.create("alpha", 71).await;
    let worker = fixture.start().await;
    let mut status = worker.status();
    let old = fixture.root.join("alpha.md");
    ready(&mut status, |_| disk_id(&old).as_ref() == Some(&note)).await;
    let cursor = fixture.rename(&note, "Alpha", 72).await;
    let state = ready(&mut status, |state| state.cursor >= cursor).await;
    assert!(state.conflicts.is_empty(), "{state:?}");
    assert!(!old.exists());
    assert_observed(&fixture, &note, "Alpha.md").await;
    worker.shutdown().await.unwrap();

    let worker = fixture.start().await;
    let state = ready(&mut worker.status(), |_| true).await;
    assert!(state.conflicts.is_empty(), "{state:?}");
    assert!(!old.exists());
    assert_observed(&fixture, &note, "Alpha.md").await;
    worker.shutdown().await.unwrap();
    fixture.runtime.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn matching_offline_renames_keep_the_note_editable_without_an_extra_revision() {
    matching_offline_rename("target.md", None).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn matching_offline_renames_accept_an_uppercase_markdown_extension() {
    matching_offline_rename("target.MD", None).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn matching_offline_renames_resume_after_a_directory_blocked_the_target() {
    matching_offline_rename("target.md", Some("target.md")).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn matching_offline_renames_resume_after_an_alias_blocked_the_staged_file() {
    matching_offline_rename("target.md", Some("Target.md")).await;
}

async fn matching_offline_rename(filename: &str, blocker: Option<&str>) {
    let fixture = Fixture::open().await;
    let note = fixture.create("source", 71).await;
    let source = fixture.root.join("source.md");
    let target = fixture.root.join(filename);
    if let Some(name) = blocker {
        fs::create_dir(fixture.root.join(name)).unwrap();
    }
    let worker = fixture.start().await;
    let mut status = worker.status();
    ready(&mut status, |_| true).await;
    assert_observed(&fixture, &note, "source.md").await;

    let renamed = if let Some(name) = blocker {
        let cursor = fixture.rename(&note, "target", 72).await;
        let state = ready(&mut status, |state| state.cursor >= cursor).await;
        if name == filename {
            assert!(collision(&state, filename), "{state:?}");
        } else {
            // An alias blocks the exclusive rename after staging.
            assert!(
                state.conflicts.iter().any(|issue| issue.path == filename),
                "{state:?}"
            );
            assert_eq!(fs::read_dir(&fixture.root).unwrap().count(), 3);
        }
        assert_observed(&fixture, &note, "source.md").await;
        worker.shutdown().await.unwrap();
        fs::remove_dir(fixture.root.join(name)).unwrap();
        fs::rename(&source, &target).unwrap();
        cursor
    } else {
        worker.shutdown().await.unwrap();
        fs::rename(&source, &target).unwrap();
        fixture.rename(&note, "target", 72).await
    };
    let ctx = context(&fixture.scope);
    let binding = fixture.store.vault_binding(&ctx).await.unwrap().unwrap();
    let check = async |state: VaultStatus, cursor: SpaceSeq, body: &str| {
        assert!(state.conflicts.is_empty(), "{state:?}");
        assert_eq!(state.cursor, cursor);
        assert_eq!(fixture.store.vault_head(&ctx).await.unwrap(), cursor);
        assert!(!source.exists());
        assert_eq!(fs::read_dir(&fixture.root).unwrap().count(), 1);
        let current = fixture
            .store
            .read_vault_note(&ctx, &note)
            .await
            .unwrap()
            .unwrap();
        let observed = fixture
            .store
            .vault_observation_for(&ctx, &binding, &note)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(current.slug, "target");
        assert_eq!(current.carrier, body);
        assert!(observed.path.relative == filename || observed.path.relative == "target.md");
        assert_eq!(observed.revision, current.note.revision);
        let published = fixture.root.join(&observed.path.relative);
        assert_eq!(disk_id(&published).as_ref(), Some(&note));
        published
    };

    let worker = fixture.start().await;
    let mut status = worker.status();
    let seeded = ready(&mut status, |_| true).await;
    let published = check(seeded, renamed, "# Start\n\nInitial words.\n").await;
    let text = fs::read_to_string(&published).unwrap();
    fs::write(&published, text.replace("Initial words.", "After rename.")).unwrap();
    let edited = ready(&mut status, |state| state.cursor > renamed).await;
    let cursor = edited.cursor;
    assert_eq!(cursor.get(), renamed.get() + 1);
    check(edited, cursor, "# Start\n\nAfter rename.\n").await;
    worker.shutdown().await.unwrap();

    let worker = fixture.start().await;
    let restarted = ready(&mut worker.status(), |_| true).await;
    check(restarted, cursor, "# Start\n\nAfter rename.\n").await;
    worker.shutdown().await.unwrap();
    fixture.runtime.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn canonical_folder_case_rename_publishes_notes_individually() {
    let fixture = Fixture::open().await;
    let original = fixture.root.join("inbox");
    let first = original.join("one.md");
    let second = original.join("two.md");
    let foreign = original.join("external.txt");
    fs::create_dir(&original).unwrap();
    fs::write(&first, "# One\n").unwrap();
    fs::write(&second, "# Two\n").unwrap();
    fs::write(&foreign, b"external").unwrap();
    let worker = fixture.start().await;
    let mut status = worker.status();
    ready(&mut status, |_| {
        disk_id(&first).is_some() && disk_id(&second).is_some()
    })
    .await;
    let one = disk_id(&first).unwrap();
    let two = disk_id(&second).unwrap();
    let ctx = context(&fixture.scope);
    let folder = fixture
        .store
        .read_vault_note(&ctx, &one)
        .await
        .unwrap()
        .unwrap()
        .parent;
    let committed = fixture
        .store
        .rename_folder(
            ctx,
            Mutation {
                identity: identity(&fixture.scope, 73),
                preconditions: Preconditions::default(),
                input: RenameFolder {
                    folder,
                    name: "Inbox".into(),
                },
            },
        )
        .await
        .unwrap();
    let state = ready(&mut status, |state| {
        state.cursor >= committed.receipt().unwrap().seq()
    })
    .await;
    assert!(state.conflicts.is_empty(), "{state:?}");
    assert!(!first.exists() && !second.exists());
    assert_observed(&fixture, &one, "Inbox/one.md").await;
    assert_observed(&fixture, &two, "Inbox/two.md").await;
    assert_eq!(fs::read(&foreign).unwrap(), b"external");
    assert!(!fixture.root.join("Inbox/external.txt").exists());
    worker.shutdown().await.unwrap();
    fixture.runtime.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn offline_folder_spelling_and_note_slug_can_change_together() {
    let fixture = Fixture::open().await;
    let original = fixture.root.join("projects/inbox/one.md");
    let foreign = original.with_file_name("external.txt");
    fs::create_dir_all(original.parent().unwrap()).unwrap();
    fs::write(&original, "# One\n").unwrap();
    fs::write(&foreign, b"external").unwrap();
    let worker = fixture.start().await;
    ready(&mut worker.status(), |_| disk_id(&original).is_some()).await;
    worker.shutdown().await.unwrap();

    let note = disk_id(&original).unwrap();
    let ctx = context(&fixture.scope);
    let folder = fixture
        .store
        .read_vault_note(&ctx, &note)
        .await
        .unwrap()
        .unwrap()
        .parent;
    fixture
        .store
        .rename_folder(
            ctx.clone(),
            Mutation {
                identity: identity(&fixture.scope, 74),
                preconditions: Preconditions::default(),
                input: RenameFolder {
                    folder,
                    name: "Inbox".into(),
                },
            },
        )
        .await
        .unwrap();
    fixture.rename(&note, "two", 75).await;

    let worker = fixture.start().await;
    let state = ready(&mut worker.status(), |_| true).await;
    assert!(state.conflicts.is_empty(), "{state:?}");
    assert!(!original.exists());
    assert_observed(&fixture, &note, "projects/Inbox/two.md").await;
    assert_eq!(fs::read(&foreign).unwrap(), b"external");
    assert!(!fixture.root.join("projects/Inbox/external.txt").exists());
    worker.shutdown().await.unwrap();
    fixture.runtime.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn offline_moves_to_unsupported_names_hold_trash_until_the_name_is_fixed() {
    use notarium_vault::ConflictReason;
    use std::{ffi::OsStr, os::unix::ffi::OsStrExt};

    for (name, nested) in [
        (OsStr::new("aux.md"), false),
        (OsStr::from_bytes(b"draft\xff.md"), false),
        (OsStr::new("in:box"), true),
        (OsStr::from_bytes(b"folder\xfe"), true),
    ] {
        let fixture = Fixture::open().await;
        let note = fixture.create("source", 76).await;
        let original = fixture.root.join("source.md");
        let worker = fixture.start().await;
        ready(&mut worker.status(), |_| disk_id(&original).is_some()).await;
        worker.shutdown().await.unwrap();

        let invalid = fixture.root.join(name);
        let moved = if nested {
            fs::create_dir(&invalid).unwrap();
            invalid.join("moved.md")
        } else {
            invalid.clone()
        };
        fs::rename(&original, &moved).unwrap();
        let other = fixture.root.join("other.md");
        fs::write(&other, "# Other\n").unwrap();

        let worker = fixture.start().await;
        let state = ready(&mut worker.status(), |_| true).await;
        assert!(
            state.conflicts.iter().any(|issue| {
                issue.path == name.to_string_lossy() && issue.reason == ConflictReason::UnsafePath
            }),
            "{state:?}"
        );
        assert_eq!(disk_id(&moved).as_ref(), Some(&note));
        assert!(disk_id(&other).is_some());
        assert!(
            fixture
                .store
                .read_vault_note(&context(&fixture.scope), &note)
                .await
                .unwrap()
                .is_some()
        );
        worker.shutdown().await.unwrap();

        fs::rename(&moved, fixture.root.join("fixed.md")).unwrap();
        if nested {
            fs::remove_dir(invalid).unwrap();
        }
        let worker = fixture.start().await;
        let state = ready(&mut worker.status(), |_| true).await;
        assert!(state.conflicts.is_empty(), "{state:?}");
        assert_observed(&fixture, &note, "fixed.md").await;
        worker.shutdown().await.unwrap();
        fixture.runtime.shutdown().await.unwrap();
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pending_replacement_binds_after_purge_of_a_blocked_rename_on_restart() {
    let fixture = Fixture::open().await;
    let ctx = context(&fixture.scope);
    let original = fixture.create("inbox", 77).await;
    let blocker = fixture.root.join("busy.md");
    fs::create_dir(&blocker).unwrap();
    let worker = fixture.start().await;
    let mut status = worker.status();
    ready(&mut status, |_| true).await;
    assert_observed(&fixture, &original, "inbox.md").await;

    // The canonical rename frees the slug while the old file still owns it on disk.
    let cursor = fixture.rename(&original, "busy", 78).await;
    let blocked = ready(&mut status, |state| state.cursor >= cursor).await;
    assert!(collision(&blocked, "busy.md"), "{blocked:?}");
    let replacement = fixture.create("inbox", 79).await;
    let pending = ready(&mut status, |state| state.cursor > blocked.cursor).await;
    assert!(collision(&pending, "inbox.md"), "{pending:?}");
    assert_observed(&fixture, &original, "inbox.md").await;
    worker.shutdown().await.unwrap();

    fs::remove_dir(&blocker).unwrap();
    fixture
        .store
        .delete_note(
            ctx.clone(),
            Mutation {
                identity: identity(&fixture.scope, 80),
                preconditions: Preconditions::default(),
                input: DeleteNote {
                    note: original,
                    disposition: DeleteDisposition::Purge,
                },
            },
        )
        .await
        .unwrap();
    let binding = fixture.store.vault_binding(&ctx).await.unwrap().unwrap();
    let handoffs = fixture
        .store
        .vault_handoffs_page(&ctx, &binding, None, 256)
        .await
        .unwrap();
    assert_eq!(handoffs.len(), 1);
    assert_eq!(handoffs[0].observation.path.relative, "inbox.md");

    let worker = fixture.start().await;
    let settled = ready(&mut worker.status(), |_| true).await;
    assert!(settled.conflicts.is_empty(), "{settled:?}");
    assert!(
        fixture
            .store
            .vault_handoffs_page(&ctx, &binding, None, 256)
            .await
            .unwrap()
            .is_empty()
    );
    assert_observed(&fixture, &replacement, "inbox.md").await;
    assert!(!blocker.exists());
    worker.shutdown().await.unwrap();
    fixture.runtime.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn offline_canonical_rename_cycles_converge_without_user_intervention() {
    canonical_rename_cycle(&["a", "b"], Cycle::Clean).await;
    canonical_rename_cycle(&["a", "b", "c"], Cycle::Clean).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn offline_canonical_rename_cycle_preserves_an_external_edit() {
    canonical_rename_cycle(&["a", "b"], Cycle::Edited).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn offline_canonical_rename_cycle_accepts_an_atomic_save_of_identical_bytes() {
    canonical_rename_cycle(&["a", "b"], Cycle::IdenticalSave).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn offline_canonical_rename_cycle_waits_for_a_room_and_recovers_a_withdrawal() {
    canonical_rename_cycle(&["a", "b"], Cycle::Pinned).await;
    canonical_rename_cycle(&["a", "b", "c"], Cycle::Captured).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn live_canonical_rename_cycle_follows_an_accepted_disk_edit() {
    let fixture = Fixture::open().await;
    let a = fixture.create("a", 70).await;
    let b = fixture.create("b", 71).await;
    let source = fixture.root.join("a.md");
    let target = fixture.root.join("b.md");
    let git = fixture.root.join(".git");
    fs::create_dir(&git).unwrap();
    let worker = fixture.start().await;
    let mut status = worker.status();
    let before = ready(&mut status, |_| true).await;
    let edited = fs::read_to_string(&source)
        .unwrap()
        .replace("Initial words.", "External words.");
    fs::write(&source, &edited).unwrap();
    let accepted = ready(&mut status, |state| state.cursor > before.cursor).await;
    let current = fixture
        .store
        .read_vault_note(&context(&fixture.scope), &a)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(current.carrier, "# Start\n\nExternal words.\n");

    // Let the same worker see the whole cycle in a single feed read.
    let lock = git.join("index.lock");
    fs::write(&lock, "").unwrap();
    tokio::time::timeout(
        Duration::from_secs(8),
        status.wait_for(|state| state.phase == SyncPhase::WaitingForGit),
    )
    .await
    .unwrap()
    .unwrap();
    fixture.rename(&a, "temporary", 80).await;
    fixture.rename(&b, "a", 81).await;
    let cursor = fixture.rename(&a, "b", 90).await;
    fs::remove_file(lock).unwrap();
    let settled = ready(&mut status, |state| state.cursor >= cursor).await;
    assert!(settled.conflicts.is_empty(), "{settled:?}");
    assert_eq!(
        settled.work.enumerated_directories,
        accepted.work.enumerated_directories
    );
    assert_observed(&fixture, &b, "a.md").await;
    assert_observed(&fixture, &a, "b.md").await;
    assert_eq!(fs::read_to_string(&target).unwrap(), edited);
    worker.shutdown().await.unwrap();
    fixture.runtime.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn offline_canonical_rename_cycle_ignores_an_unrelated_nonportable_path() {
    canonical_rename_cycle(&["a", "b"], Cycle::NonportableSibling).await;
}

enum Cycle {
    Clean,
    Edited,
    IdenticalSave,
    Pinned,
    Captured,
    NonportableSibling,
}

async fn canonical_rename_cycle(names: &[&str], scenario: Cycle) {
    let fixture = Fixture::open().await;
    let mut notes = Vec::new();
    for (i, name) in names.iter().enumerate() {
        notes.push(fixture.create(name, 70 + i as u8).await);
    }
    let worker = fixture.start().await;
    ready(&mut worker.status(), |_| true).await;
    for (note, name) in notes.iter().zip(names) {
        assert_observed(&fixture, note, &format!("{name}.md")).await;
    }
    worker.shutdown().await.unwrap();

    fixture.rename(&notes[0], "temporary", 80).await;
    for i in 1..notes.len() {
        fixture.rename(&notes[i], names[i - 1], 80 + i as u8).await;
    }
    let cursor = fixture.rename(&notes[0], names.last().unwrap(), 90).await;
    let source = fixture.root.join("a.md");
    let original = fs::read_to_string(&source).unwrap();
    let manual = original.replace("Initial words.", "External words.");
    let mut close = None;
    let mut captured = None;
    match scenario {
        Cycle::Clean => {}
        Cycle::Edited => fs::write(&source, &manual).unwrap(),
        Cycle::IdenticalSave => {
            let replacement = source.with_extension("tmp");
            fs::copy(&source, &replacement).unwrap();
            fs::rename(replacement, &source).unwrap();
        }
        Cycle::Pinned => close = Some(room_cases::open_session(&fixture, &notes[0]).await),
        Cycle::Captured => {
            captured = Some(capture_cases::capture_withdrawal(&fixture, Path::new("a.md")).await)
        }
        Cycle::NonportableSibling => {
            fs::create_dir(fixture.root.join("group")).unwrap();
            fs::write(fixture.root.join("group/aux.md"), "# External\n").unwrap();
        }
    }
    let worker = fixture.start().await;
    let mut status = worker.status();
    let seeded = ready(&mut status, |state| state.cursor >= cursor).await;
    if matches!(scenario, Cycle::Edited | Cycle::Pinned) {
        assert!(!seeded.conflicts.is_empty(), "{seeded:?}");
        for (note, name) in notes.iter().zip(names) {
            assert_observed(&fixture, note, &format!("{name}.md")).await;
        }
        if let Some(close) = close {
            fixture
                .store
                .close_collab_session(&context(&fixture.scope).budget, close)
                .await
                .unwrap();
        } else {
            assert_eq!(fs::read_to_string(&source).unwrap(), manual);
            fs::write(&source, original).unwrap();
        }
    }
    notes.rotate_left(1);
    let settled = tokio::time::timeout(
        Duration::from_secs(8),
        ready(&mut status, |state| {
            state.conflicts.len() == usize::from(matches!(scenario, Cycle::NonportableSibling))
                && disk_id(&source).as_ref() == Some(&notes[0])
        }),
    )
    .await
    .unwrap_or_else(|_| panic!("rename cycle did not settle: {:?}", status.borrow()));
    assert_eq!(settled.cursor, cursor);
    if matches!(scenario, Cycle::NonportableSibling) {
        assert_eq!(settled.conflicts[0].path, "group/aux.md");
        assert_eq!(
            settled.conflicts[0].reason,
            notarium_vault::ConflictReason::UnsafePath
        );
        let sibling = fixture.root.join("group/aux.md");
        assert_eq!(fs::read(sibling).unwrap(), b"# External\n");
    }
    for (note, name) in notes.iter().zip(names) {
        assert_observed(&fixture, note, &format!("{name}.md")).await;
    }
    if let Some((intent, slot, _)) = captured {
        assert!(!intent.exists() && !fixture.root.join(slot).exists());
    }
    assert!(!fixture.root.join("temporary.md").exists());
    worker.shutdown().await.unwrap();
    fixture.runtime.shutdown().await.unwrap();
}

#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn disk_case_rename_reconciles_coupled_and_decoupled_nested_projects() {
    use notarium_canonical::CreateFolderSpec;
    use notarium_core::{
        ids::FolderId,
        model::FolderRef,
        ports::{ControlCatalogPort, RenameProject},
    };

    let fixture = Fixture::open().await;
    let lease = fixture
        .store
        .read_space(&fixture.scope.space_id)
        .await
        .unwrap()
        .active_epoch;
    let team = FolderId::from_bytes([0x61; 16]);
    let coupled = FolderId::from_bytes([0x62; 16]);
    let decoupled = FolderId::from_bytes([0x63; 16]);
    for (folder_id, parent, slug, is_project, project_slug) in [
        (team.clone(), None, "team", false, None),
        (
            coupled.clone(),
            Some(team.clone()),
            "alpha",
            true,
            Some("alpha".to_owned()),
        ),
        (
            decoupled.clone(),
            Some(team.clone()),
            "docs",
            true,
            Some("team-docs".to_owned()),
        ),
    ] {
        fixture
            .store
            .create_folder(CreateFolderSpec {
                scope: fixture.scope.clone(),
                active_epoch: lease,
                folder_id,
                parent,
                slug: slug.into(),
                display_name: slug.into(),
                is_project,
                project_slug,
                actor: principal(),
                timestamp: None,
            })
            .await
            .unwrap();
    }
    // Give the decoupled project a custom display name to verify spelling rename preserves it.
    fixture
        .store
        .rename_project(
            context(&fixture.scope),
            Mutation {
                identity: identity(&fixture.scope, 120),
                preconditions: Preconditions::default(),
                input: RenameProject {
                    folder: decoupled.clone(),
                    project_slug: None,
                    display_name: Some("Architecture Docs".into()),
                },
            },
        )
        .await
        .unwrap();
    let note_a = NoteId::from_bytes([121; 16]);
    let note_b = NoteId::from_bytes([122; 16]);
    for (note, parent, slug, key) in [
        (&note_a, &coupled, "guide", 121u8),
        (&note_b, &decoupled, "spec", 122u8),
    ] {
        fixture
            .store
            .create_note(
                context(&fixture.scope),
                Mutation {
                    identity: identity(&fixture.scope, key),
                    preconditions: Preconditions::default(),
                    input: CreateNote {
                        folder_page: false,
                        note: note.clone(),
                        parent: Some(parent.clone()),
                        slug: slug.into(),
                        class: DocClass::UserDoc,
                        carrier: "# Start\n\nInitial words.\n".into(),
                    },
                },
            )
            .await
            .unwrap();
    }

    let worker = fixture.start().await;
    let mut status = worker.status();
    let old_a = fixture.root.join("team/alpha/guide.md");
    let old_b = fixture.root.join("team/docs/spec.md");
    ready(&mut status, |_| {
        disk_id(&old_a) == Some(note_a.clone()) && disk_id(&old_b) == Some(note_b.clone())
    })
    .await;
    worker.shutdown().await.unwrap();

    let before_rename_seq = fixture
        .store
        .read_space(&fixture.scope.space_id)
        .await
        .unwrap()
        .last_seq;
    // Perform case-only directory renames offline on both coupled and decoupled project folders.
    fs::rename(
        fixture.root.join("team/alpha"),
        fixture.root.join("team/Alpha"),
    )
    .unwrap();
    fs::rename(
        fixture.root.join("team/docs"),
        fixture.root.join("team/Docs"),
    )
    .unwrap();

    let worker = fixture.start().await;
    let mut status = worker.status();
    let new_a = fixture.root.join("team/Alpha/guide.md");
    let new_b = fixture.root.join("team/Docs/spec.md");
    tokio::time::timeout(
        Duration::from_secs(8),
        ready(&mut status, |state| {
            state.conflicts.is_empty()
                && state.cursor.get() >= before_rename_seq.get() + 2
                && disk_id(&new_a) == Some(note_a.clone())
                && disk_id(&new_b) == Some(note_b.clone())
        }),
    )
    .await
    .unwrap_or_else(|_| {
        panic!(
            "project folder spelling rename did not settle: {:?}",
            status.borrow()
        )
    });

    let coupled_info = fixture
        .store
        .project(
            context(&fixture.scope),
            FolderRef {
                space_id: fixture.scope.space_id.clone(),
                folder_id: coupled,
            },
        )
        .await
        .unwrap();
    assert_eq!(coupled_info.path, "team/Alpha");
    assert_eq!(coupled_info.project_slug, "Alpha");
    assert_eq!(coupled_info.name, "Alpha");

    let decoupled_info = fixture
        .store
        .project(
            context(&fixture.scope),
            FolderRef {
                space_id: fixture.scope.space_id.clone(),
                folder_id: decoupled,
            },
        )
        .await
        .unwrap();
    assert_eq!(decoupled_info.path, "team/Docs");
    assert_eq!(decoupled_info.project_slug, "team-docs");
    assert_eq!(decoupled_info.name, "Architecture Docs");

    worker.shutdown().await.unwrap();
    fixture.runtime.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn disk_project_case_rename_adopts_published_project_abilities_without_conflict() {
    let fixture = Fixture::open().await;
    let space = fixture
        .store
        .read_space(&fixture.scope.space_id)
        .await
        .unwrap();
    let project = FolderId::from_bytes([130; 16]);
    let abilities = FolderId::from_bytes([131; 16]);
    fixture
        .store
        .create_folder(notarium_canonical::CreateFolderSpec {
            scope: fixture.scope.clone(),
            active_epoch: space.active_epoch,
            folder_id: project.clone(),
            parent: None,
            slug: "team".into(),
            display_name: "team".into(),
            is_project: true,
            project_slug: Some("team".into()),
            actor: principal(),
            timestamp: None,
        })
        .await
        .unwrap();
    fixture
        .store
        .create_folder(notarium_canonical::CreateFolderSpec {
            scope: fixture.scope.clone(),
            active_epoch: space.active_epoch,
            folder_id: abilities.clone(),
            parent: Some(project.clone()),
            slug: ".abilities".into(),
            display_name: ".abilities".into(),
            is_project: false,
            project_slug: None,
            actor: principal(),
            timestamp: None,
        })
        .await
        .unwrap();
    let note = NoteId::from_bytes([132; 16]);
    let skill = NoteId::from_bytes([133; 16]);
    fixture
        .store
        .create_note(
            context(&fixture.scope),
            Mutation {
                identity: identity(&fixture.scope, 132),
                preconditions: Preconditions::default(),
                input: CreateNote {
                    folder_page: false,
                    note: note.clone(),
                    parent: Some(project.clone()),
                    slug: "guide".into(),
                    class: DocClass::UserDoc,
                    carrier: "# Guide\n\nBody.\n".into(),
                },
            },
        )
        .await
        .unwrap();
    fixture
        .store
        .create_note(
            human_context(&fixture.scope, true),
            Mutation {
                identity: identity(&fixture.scope, 133),
                preconditions: Preconditions::default(),
                input: CreateNote {
                    folder_page: false,
                    note: skill.clone(),
                    parent: Some(abilities),
                    slug: "helper".into(),
                    class: DocClass::Skill,
                    carrier:
                        "---\nclass: skill\nkind: skill\nname: helper\n---\nHelp instructions.\n"
                            .into(),
                },
            },
        )
        .await
        .unwrap();

    let start_vault = || async {
        VaultSupervisor::start(
            fixture.roots.clone(),
            fixture.store.clone(),
            VaultConfig {
                context: human_context(&fixture.scope, true),
                owned_abilities: vec![skill.clone()],
                live_collaboration: None,
                replace_binding: false,
            },
        )
        .await
        .unwrap()
    };

    let worker = start_vault().await;
    let mut status = worker.status();
    let old_note = fixture.root.join("team/guide.md");
    let old_skill = fixture.root.join("team/.abilities/helper.md");
    ready(&mut status, |state| {
        state.conflicts.is_empty()
            && disk_id(&old_note) == Some(note.clone())
            && old_skill.is_file()
    })
    .await;
    worker.shutdown().await.unwrap();

    let before_seq = fixture
        .store
        .read_space(&fixture.scope.space_id)
        .await
        .unwrap()
        .last_seq;
    fs::rename(fixture.root.join("team"), fixture.root.join("Team")).unwrap();

    let worker = start_vault().await;
    let mut status = worker.status();
    let new_note = fixture.root.join("Team/guide.md");
    let new_skill = fixture.root.join("Team/.abilities/helper.md");
    tokio::time::timeout(
        Duration::from_secs(8),
        ready(&mut status, |state| {
            state.conflicts.is_empty()
                && state.cursor > before_seq
                && disk_id(&new_note) == Some(note.clone())
                && new_skill.is_file()
        }),
    )
    .await
    .unwrap_or_else(|_| {
        panic!(
            "disk case-rename with published .abilities wedged: {:?}",
            status.borrow()
        )
    });
    assert!(!old_skill.exists());
    assert!(
        fs::read_to_string(&new_skill)
            .unwrap()
            .contains("Help instructions.")
    );
    worker.shutdown().await.unwrap();
    fixture.runtime.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn encrypted_cover_successor_moves_off_index_and_cannot_create_empty_folder_at_index() {
    use notarium_vault::ConflictReason;

    let fixture = Fixture::open().await;
    let space = fixture
        .store
        .read_space(&fixture.scope.space_id)
        .await
        .unwrap();
    let folder = FolderId::from_bytes([145; 16]);
    fixture
        .store
        .create_folder(notarium_canonical::CreateFolderSpec {
            scope: fixture.scope.clone(),
            active_epoch: space.active_epoch,
            folder_id: folder.clone(),
            parent: None,
            slug: "team".into(),
            display_name: "team".into(),
            is_project: false,
            project_slug: None,
            actor: principal(),
            timestamp: None,
        })
        .await
        .unwrap();
    let cover = NoteId::from_bytes([146; 16]);
    fixture
        .store
        .create_note(
            context(&fixture.scope),
            Mutation {
                identity: identity(&fixture.scope, 146),
                preconditions: Preconditions::default(),
                input: CreateNote {
                    folder_page: true,
                    note: cover.clone(),
                    parent: Some(folder),
                    slug: "index".into(),
                    class: DocClass::UserDoc,
                    carrier: "# Team Cover\n\nPlain.\n".into(),
                },
            },
        )
        .await
        .unwrap();

    let worker = fixture.start().await;
    let mut status = worker.status();
    let cover_path = fixture.root.join("team/index.md");
    ready(&mut status, |_| disk_id(&cover_path) == Some(cover.clone())).await;

    let mut req = local_conversion_request(&fixture, &cover).await;
    req.input.new_slug = Some("secret".into());
    let encrypted_id = req.input.new_note.clone();
    worker.mint_and_purge(req).await.unwrap();
    // Wait until the encrypted successor is published on disk (it initially stays at `team/index.md`
    // or is published as `team/secret.md`; if published at `team/secret.md`, move on disk to test
    // canonical-head checking rather than disk-filename guessing).
    ready(&mut status, |state| {
        state.conflicts.is_empty()
            && (disk_id(&cover_path) == Some(encrypted_id.clone())
                || disk_id(&fixture.root.join("team/secret.md")) == Some(encrypted_id.clone()))
    })
    .await;
    let current_path = if cover_path.is_file() {
        cover_path.clone()
    } else {
        fixture.root.join("team/secret.md")
    };
    // Moving a non-cover encrypted note to `fresh-dir/index.md` must conflict UnsafePath
    // BEFORE creating `fresh-dir` in canonical storage.
    fs::create_dir(fixture.root.join("fresh-dir")).unwrap();
    let bad_target = fixture.root.join("fresh-dir/index.md");
    fs::rename(&current_path, &bad_target).unwrap();
    tokio::time::timeout(
        Duration::from_secs(8),
        ready(&mut status, |state| {
            state.conflicts.iter().any(|issue| {
                issue.path == "fresh-dir/index.md" && issue.reason == ConflictReason::UnsafePath
            })
        }),
    )
    .await
    .unwrap_or_else(|_| panic!("expected UnsafePath conflict: {:?}", status.borrow()));
    assert!(
        fixture
            .store
            .resolve_folder_path(context(&fixture.scope), None, "fresh-dir".into())
            .await
            .unwrap()
            .is_none(),
        "rejected move to fresh-dir/index.md must not create fresh-dir in canonical"
    );

    // Moving the encrypted cover successor to `team/renamed-secret.md` must succeed cleanly.
    let good_target = fixture.root.join("team/renamed-secret.md");
    fs::rename(&bad_target, &good_target).unwrap();
    fs::remove_dir(fixture.root.join("fresh-dir")).unwrap();
    tokio::time::timeout(
        Duration::from_secs(8),
        ready(&mut status, |state| {
            state.conflicts.is_empty() && disk_id(&good_target) == Some(encrypted_id.clone())
        }),
    )
    .await
    .unwrap_or_else(|_| {
        panic!(
            "encrypted cover successor failed to move off index.md: {:?}",
            status.borrow()
        )
    });
    assert_observed(&fixture, &encrypted_id, "team/renamed-secret.md").await;
    worker.shutdown().await.unwrap();
    fixture.runtime.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn folder_spelling_reconcile_rejects_nested_collision_under_renamed_ancestor() {
    let fixture = Fixture::open().await;
    let ctx = context(&fixture.scope);
    let space = fixture
        .store
        .read_space(&fixture.scope.space_id)
        .await
        .unwrap();
    let (team, _, _) = fixture
        .store
        .create_folder(notarium_canonical::CreateFolderSpec {
            scope: fixture.scope.clone(),
            active_epoch: space.active_epoch,
            folder_id: FolderId::from_bytes([181; 16]),
            parent: None,
            slug: "team".into(),
            display_name: "team".into(),
            is_project: false,
            project_slug: None,
            actor: principal(),
            timestamp: None,
        })
        .await
        .unwrap();
    let (sub, _, _) = fixture
        .store
        .create_folder(notarium_canonical::CreateFolderSpec {
            scope: fixture.scope.clone(),
            active_epoch: space.active_epoch,
            folder_id: FolderId::from_bytes([182; 16]),
            parent: Some(team.folder_id.clone()),
            slug: "sub".into(),
            display_name: "sub".into(),
            is_project: false,
            project_slug: None,
            actor: principal(),
            timestamp: None,
        })
        .await
        .unwrap();
    let doc1 = NoteId::from_bytes([183; 16]);
    let doc2 = NoteId::from_bytes([184; 16]);
    for (id, slug, key) in [(&doc1, "doc1", 183u8), (&doc2, "doc2", 184u8)] {
        fixture
            .store
            .create_note(
                ctx.clone(),
                Mutation {
                    identity: identity(&fixture.scope, key),
                    preconditions: Preconditions::default(),
                    input: CreateNote {
                        folder_page: false,
                        note: id.clone(),
                        parent: Some(sub.folder_id.clone()),
                        slug: slug.into(),
                        class: DocClass::UserDoc,
                        carrier: format!("# {slug}\n"),
                    },
                },
            )
            .await
            .unwrap();
    }

    let worker = fixture.start().await;
    let mut status = worker.status();
    ready(&mut status, |_| {
        disk_id(&fixture.root.join("team/sub/doc1.md")) == Some(doc1.clone())
            && disk_id(&fixture.root.join("team/sub/doc2.md")) == Some(doc2.clone())
    })
    .await;
    worker.shutdown().await.unwrap();

    // Rename `team -> Team`, then create colliding `Team/Sub` and move ONLY `doc1.md`
    // while leaving live `Team/sub/doc2.md` intact. `reconcile_folder_spelling` must
    // NOT rename canonical `sub` to `Sub`.
    fs::rename(fixture.root.join("team"), fixture.root.join("Team")).unwrap();
    fs::create_dir(fixture.root.join("Team/Sub")).unwrap();
    fs::rename(
        fixture.root.join("Team/sub/doc1.md"),
        fixture.root.join("Team/Sub/doc1.md"),
    )
    .unwrap();

    let worker = fixture.start().await;
    let mut status = worker.status();
    let settled = tokio::time::timeout(
        Duration::from_secs(8),
        ready(&mut status, |state| !state.conflicts.is_empty()),
    )
    .await
    .unwrap_or_else(|_| panic!("expected collision conflict: {:?}", status.borrow()));
    assert!(
        settled
            .conflicts
            .iter()
            .any(|issue| issue.path.contains("Sub") || issue.path.contains("doc1")),
        "colliding move to Team/Sub must raise a conflict: {settled:?}"
    );
    let sub_snap = fixture
        .store
        .resolve_folder_path(ctx.clone(), Some(sub.folder_id.clone()), String::new())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        sub_snap.name, "sub",
        "canonical folder `sub` must NOT be renamed to `Sub` while Team/sub still exists on disk"
    );
    worker.shutdown().await.unwrap();
    fixture.runtime.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn nested_spelling_collision_does_not_prematurely_rename_ancestor() {
    let fixture = Fixture::open().await;
    let ctx = context(&fixture.scope);
    let space = fixture
        .store
        .read_space(&fixture.scope.space_id)
        .await
        .unwrap();
    let (team, _, _) = fixture
        .store
        .create_folder(notarium_canonical::CreateFolderSpec {
            scope: fixture.scope.clone(),
            active_epoch: space.active_epoch,
            folder_id: FolderId::from_bytes([187; 16]),
            parent: None,
            slug: "team".into(),
            display_name: "team".into(),
            is_project: false,
            project_slug: None,
            actor: principal(),
            timestamp: None,
        })
        .await
        .unwrap();
    let (sub, _, _) = fixture
        .store
        .create_folder(notarium_canonical::CreateFolderSpec {
            scope: fixture.scope.clone(),
            active_epoch: space.active_epoch,
            folder_id: FolderId::from_bytes([188; 16]),
            parent: Some(team.folder_id.clone()),
            slug: "sub".into(),
            display_name: "sub".into(),
            is_project: false,
            project_slug: None,
            actor: principal(),
            timestamp: None,
        })
        .await
        .unwrap();
    let doc1 = NoteId::from_bytes([189; 16]);
    fixture
        .store
        .create_note(
            ctx.clone(),
            Mutation {
                identity: identity(&fixture.scope, 189),
                preconditions: Preconditions::default(),
                input: CreateNote {
                    folder_page: false,
                    note: doc1.clone(),
                    parent: Some(sub.folder_id.clone()),
                    slug: "doc1".into(),
                    class: DocClass::UserDoc,
                    carrier: "# doc1\n".into(),
                },
            },
        )
        .await
        .unwrap();

    let worker = fixture.start().await;
    let mut status = worker.status();
    ready(&mut status, |_| {
        disk_id(&fixture.root.join("team/sub/doc1.md")) == Some(doc1.clone())
    })
    .await;
    worker.shutdown().await.unwrap();

    // Rename `team -> Team`, create colliding `Team/Sub` while leaving empty `Team/sub`
    // intact, and move the sole note `doc1.md` to `Team/Sub/doc1.md`. Because `Sub` fails
    // validation, neither `team` nor `sub` may be renamed in canonical.
    fs::rename(fixture.root.join("team"), fixture.root.join("Team")).unwrap();
    fs::create_dir(fixture.root.join("Team/Sub")).unwrap();
    fs::rename(
        fixture.root.join("Team/sub/doc1.md"),
        fixture.root.join("Team/Sub/doc1.md"),
    )
    .unwrap();

    let worker = fixture.start().await;
    let mut status = worker.status();
    let settled = tokio::time::timeout(
        Duration::from_secs(8),
        ready(&mut status, |state| !state.conflicts.is_empty()),
    )
    .await
    .unwrap_or_else(|_| panic!("expected NameCollision conflict: {:?}", status.borrow()));
    assert!(
        settled
            .conflicts
            .iter()
            .any(|issue| issue.reason == notarium_vault::ConflictReason::NameCollision),
        "expected NameCollision conflict: {settled:?}"
    );
    let team_snap = fixture
        .store
        .resolve_folder_path(ctx.clone(), Some(team.folder_id.clone()), String::new())
        .await
        .unwrap()
        .unwrap();
    let sub_snap = fixture
        .store
        .resolve_folder_path(ctx.clone(), Some(sub.folder_id.clone()), String::new())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(team_snap.name, "team");
    assert_eq!(sub_snap.name, "sub");
    worker.shutdown().await.unwrap();
    fixture.runtime.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cover_stem_rejection_does_not_commit_folder_spelling_rename() {
    let fixture = Fixture::open().await;
    let ctx = context(&fixture.scope);
    let space = fixture
        .store
        .read_space(&fixture.scope.space_id)
        .await
        .unwrap();
    let (team, _, _) = fixture
        .store
        .create_folder(notarium_canonical::CreateFolderSpec {
            scope: fixture.scope.clone(),
            active_epoch: space.active_epoch,
            folder_id: FolderId::from_bytes([185; 16]),
            parent: None,
            slug: "team".into(),
            display_name: "team".into(),
            is_project: false,
            project_slug: None,
            actor: principal(),
            timestamp: None,
        })
        .await
        .unwrap();
    let cover = NoteId::from_bytes([186; 16]);
    fixture
        .store
        .create_note(
            ctx.clone(),
            Mutation {
                identity: identity(&fixture.scope, 186),
                preconditions: Preconditions::default(),
                input: CreateNote {
                    folder_page: true,
                    note: cover.clone(),
                    parent: Some(team.folder_id.clone()),
                    slug: "index".into(),
                    class: DocClass::UserDoc,
                    carrier: "# Cover\n".into(),
                },
            },
        )
        .await
        .unwrap();

    let worker = fixture.start().await;
    let mut status = worker.status();
    ready(&mut status, |_| {
        disk_id(&fixture.root.join("team/index.md")) == Some(cover.clone())
    })
    .await;
    worker.shutdown().await.unwrap();

    // Rename `team -> Team` and simultaneously move `index.md -> readme.md` (invalid
    // cover-stem rename). Rejection must happen BEFORE `reconcile_folder_spelling` so
    // canonical `team` keeps its original spelling.
    fs::rename(fixture.root.join("team"), fixture.root.join("Team")).unwrap();
    fs::rename(
        fixture.root.join("Team/index.md"),
        fixture.root.join("Team/readme.md"),
    )
    .unwrap();

    let worker = fixture.start().await;
    let mut status = worker.status();
    let settled = tokio::time::timeout(
        Duration::from_secs(8),
        ready(&mut status, |state| !state.conflicts.is_empty()),
    )
    .await
    .unwrap_or_else(|_| panic!("expected UnsafePath conflict: {:?}", status.borrow()));
    assert!(
        settled
            .conflicts
            .iter()
            .any(|issue| issue.reason == notarium_vault::ConflictReason::UnsafePath),
        "moving cover index.md -> readme.md must report UnsafePath: {settled:?}"
    );
    let team_snap = fixture
        .store
        .resolve_folder_path(ctx.clone(), Some(team.folder_id.clone()), String::new())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        team_snap.name, "team",
        "rejected cover-stem move must NOT commit canonical folder spelling rename `team -> Team`"
    );
    worker.shutdown().await.unwrap();
    fixture.runtime.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn third_casing_sibling_rejects_folder_spelling_reconcile() {
    let fixture = Fixture::open().await;
    let ctx = context(&fixture.scope);
    let space = fixture
        .store
        .read_space(&fixture.scope.space_id)
        .await
        .unwrap();
    let (team, _, _) = fixture
        .store
        .create_folder(notarium_canonical::CreateFolderSpec {
            scope: fixture.scope.clone(),
            active_epoch: space.active_epoch,
            folder_id: FolderId::from_bytes([187; 16]),
            parent: None,
            slug: "team".into(),
            display_name: "team".into(),
            is_project: false,
            project_slug: None,
            actor: principal(),
            timestamp: None,
        })
        .await
        .unwrap();
    let note = NoteId::from_bytes([188; 16]);
    fixture
        .store
        .create_note(
            ctx.clone(),
            Mutation {
                identity: identity(&fixture.scope, 188),
                preconditions: Preconditions::default(),
                input: CreateNote {
                    folder_page: false,
                    note: note.clone(),
                    parent: Some(team.folder_id.clone()),
                    slug: "alpha".into(),
                    class: DocClass::UserDoc,
                    carrier: "# Alpha\n".into(),
                },
            },
        )
        .await
        .unwrap();

    let worker = fixture.start().await;
    let mut status = worker.status();
    ready(&mut status, |_| {
        disk_id(&fixture.root.join("team/alpha.md")) == Some(note.clone())
    })
    .await;
    worker.shutdown().await.unwrap();

    // Rename `team -> Team` while also introducing a third-casing sibling `TEAM`.
    // Spelling reconciliation must reject the move cleanly without committing
    // a canonical folder rename to `Team`.
    fs::rename(fixture.root.join("team"), fixture.root.join("Team")).unwrap();
    fs::create_dir(fixture.root.join("TEAM")).unwrap();

    let worker = fixture.start().await;
    let mut status = worker.status();
    let settled = tokio::time::timeout(
        Duration::from_secs(8),
        ready(&mut status, |state| !state.conflicts.is_empty()),
    )
    .await
    .unwrap_or_else(|_| {
        panic!(
            "expected conflict on 3rd-casing sibling: {:?}",
            status.borrow()
        )
    });
    assert!(
        settled
            .conflicts
            .iter()
            .any(|c| c.reason == notarium_vault::ConflictReason::NameCollision),
        "expected NameCollision conflict on 3rd-casing sibling: {settled:?}"
    );
    assert!(
        settled
            .conflicts
            .iter()
            .all(|c| c.reason != notarium_vault::ConflictReason::UnsafePath),
        "3rd-casing sibling must not be classified as UnsafePath: {settled:?}"
    );
    let team_snap = fixture
        .store
        .resolve_folder_path(ctx.clone(), Some(team.folder_id.clone()), String::new())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        team_snap.name, "team",
        "third-casing sibling must prevent canonical folder spelling rename `team -> Team`"
    );
    worker.shutdown().await.unwrap();
    fixture.runtime.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn offline_case_rename_after_project_swap_reports_canonical_diverged_without_renaming_or_moving()
 {
    let fixture = Fixture::open().await;
    let ctx = human_context(&fixture.scope, true);

    // Seed project A at `team` with `team/guide.md` and sync it to disk.
    let team_a = fixture
        .store
        .ensure_folder_path(
            ctx.clone(),
            Mutation {
                identity: identity(&fixture.scope, 90),
                preconditions: Preconditions::default(),
                input: notarium_core::ports::EnsureFolderPath {
                    base: None,
                    path: "team".into(),
                },
            },
        )
        .await
        .unwrap()
        .folder;
    let team_a_snap = fixture
        .store
        .resolve_folder_path(ctx.clone(), Some(team_a.folder_id.clone()), String::new())
        .await
        .unwrap()
        .unwrap();
    let team_a_marked = fixture
        .store
        .mark_project(
            ctx.clone(),
            Mutation {
                identity: identity(&fixture.scope, 91),
                preconditions: Preconditions {
                    revision: Some(team_a_snap.revision),
                    ..Default::default()
                },
                input: notarium_core::ports::MarkProject {
                    folder: team_a.folder_id.clone(),
                    project_slug: "team-a".into(),
                    display_name: None,
                },
            },
        )
        .await
        .unwrap();
    let note_a = NoteId::from_bytes([0x9A; 16]);
    fixture
        .store
        .create_note(
            ctx.clone(),
            Mutation {
                identity: identity(&fixture.scope, 92),
                preconditions: Preconditions::default(),
                input: CreateNote {
                    folder_page: false,
                    note: note_a.clone(),
                    parent: Some(team_a.folder_id.clone()),
                    slug: "guide".into(),
                    class: DocClass::UserDoc,
                    carrier: "# Team A Guide\n".into(),
                },
            },
        )
        .await
        .unwrap();

    let worker = fixture.start().await;
    let mut status = worker.status();
    ready(&mut status, |_| {
        disk_id(&fixture.root.join("team/guide.md")) == Some(note_a.clone())
    })
    .await;
    worker.shutdown().await.unwrap();

    // While the vault is stopped: move project A (`team`) under `archive/team`
    // (leaving `note_a`'s revision unchanged) and place a distinct project B at `team`.
    let archive = fixture
        .store
        .ensure_folder_path(
            ctx.clone(),
            Mutation {
                identity: identity(&fixture.scope, 93),
                preconditions: Preconditions::default(),
                input: notarium_core::ports::EnsureFolderPath {
                    base: None,
                    path: "archive".into(),
                },
            },
        )
        .await
        .unwrap()
        .folder;
    fixture
        .store
        .move_folder(
            ctx.clone(),
            Mutation {
                identity: identity(&fixture.scope, 94),
                preconditions: Preconditions {
                    revision: Some(team_a_marked.value.revision),
                    ..Default::default()
                },
                input: notarium_core::ports::MoveFolder {
                    folder: team_a.folder_id.clone(),
                    new_parent: Some(archive.folder_id.clone()),
                },
            },
        )
        .await
        .unwrap();
    let team_b = fixture
        .store
        .ensure_folder_path(
            ctx.clone(),
            Mutation {
                identity: identity(&fixture.scope, 95),
                preconditions: Preconditions::default(),
                input: notarium_core::ports::EnsureFolderPath {
                    base: None,
                    path: "team".into(),
                },
            },
        )
        .await
        .unwrap()
        .folder;
    assert_ne!(team_a.folder_id, team_b.folder_id);
    let team_b_snap = fixture
        .store
        .resolve_folder_path(ctx.clone(), Some(team_b.folder_id.clone()), String::new())
        .await
        .unwrap()
        .unwrap();
    fixture
        .store
        .mark_project(
            ctx.clone(),
            Mutation {
                identity: identity(&fixture.scope, 96),
                preconditions: Preconditions {
                    revision: Some(team_b_snap.revision),
                    ..Default::default()
                },
                input: notarium_core::ports::MarkProject {
                    folder: team_b.folder_id.clone(),
                    project_slug: "team-b".into(),
                    display_name: None,
                },
            },
        )
        .await
        .unwrap();

    // Direct write-transaction guard check: renaming `team_b` for `note_a` with
    // stale ancestor chain `[team_b]` must fail with `CursorStale`.
    let binding = fixture.store.vault_binding(&ctx).await.unwrap().unwrap();
    let live_head = fixture
        .store
        .vault_note_head(&ctx, &note_a)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        live_head.ancestors,
        vec![archive.folder_id.clone(), team_a.folder_id.clone()]
    );
    let team_b_after_mark = fixture
        .store
        .resolve_folder_path(ctx.clone(), Some(team_b.folder_id.clone()), String::new())
        .await
        .unwrap()
        .unwrap();
    let tx_guard_err = fixture
        .store
        .rename_vault_folder_for_note(
            ctx.clone(),
            &binding,
            note_a.clone(),
            live_head.revision.clone(),
            vec![team_b.folder_id.clone()],
            live_head.folder_path.clone(),
            Mutation {
                identity: identity(&fixture.scope, 97),
                preconditions: Preconditions {
                    revision: Some(team_b_after_mark.revision),
                    ..Default::default()
                },
                input: notarium_core::ports::RenameFolder {
                    folder: team_b.folder_id.clone(),
                    name: "Team".into(),
                },
            },
            || true,
        )
        .await
        .unwrap_err();
    assert!(
        matches!(
            tx_guard_err,
            notarium_core::error::PortError::Domain(
                notarium_core::DomainError::ValidationFailed { ref diagnostic }
            ) if diagnostic.reason == notarium_core::error::ValidationReason::CursorStale
        ),
        "rename_vault_folder_for_note must reject mismatched ancestor prefix inside write tx: {tx_guard_err:?}"
    );

    // Matching ancestor prefix `[archive, team_a]` with stale folded folder path
    // `"org/team"` (instead of live `"archive/team"`) must also fail `CursorStale`.
    let team_a_snap = fixture
        .store
        .resolve_folder_path(ctx.clone(), Some(team_a.folder_id.clone()), String::new())
        .await
        .unwrap()
        .unwrap();
    let path_guard_err = fixture
        .store
        .rename_vault_folder_for_note(
            ctx.clone(),
            &binding,
            note_a.clone(),
            live_head.revision.clone(),
            vec![archive.folder_id.clone(), team_a.folder_id.clone()],
            "org/team".into(),
            Mutation {
                identity: identity(&fixture.scope, 108),
                preconditions: Preconditions {
                    revision: Some(team_a_snap.revision.clone()),
                    ..Default::default()
                },
                input: notarium_core::ports::RenameFolder {
                    folder: team_a.folder_id.clone(),
                    name: "Team".into(),
                },
            },
            || true,
        )
        .await
        .unwrap_err();
    assert!(
        matches!(
            path_guard_err,
            notarium_core::error::PortError::Domain(
                notarium_core::DomainError::ValidationFailed { ref diagnostic }
            ) if diagnostic.reason == notarium_core::error::ValidationReason::CursorStale
        ),
        "rename_vault_folder_for_note must reject mismatched expected_folder_path: {path_guard_err:?}"
    );

    // A binding from another history incarnation must be rejected upfront before submit/replay.
    let mut wrong_binding = binding.clone();
    wrong_binding.scope.incarnation = notarium_core::ids::HistoryIncarnation::from_bytes([99; 16]);
    let scope_guard_err = fixture
        .store
        .rename_vault_folder_for_note(
            ctx.clone(),
            &wrong_binding,
            note_a.clone(),
            live_head.revision.clone(),
            vec![archive.folder_id.clone(), team_a.folder_id.clone()],
            live_head.folder_path.clone(),
            Mutation {
                identity: identity(&fixture.scope, 109),
                preconditions: Preconditions {
                    revision: Some(team_a_snap.revision),
                    ..Default::default()
                },
                input: notarium_core::ports::RenameFolder {
                    folder: team_a.folder_id.clone(),
                    name: "Team".into(),
                },
            },
            || true,
        )
        .await
        .unwrap_err();
    assert!(
        matches!(
            scope_guard_err,
            notarium_core::error::PortError::Domain(
                notarium_core::DomainError::ValidationFailed { ref diagnostic }
            ) if diagnostic.reason == notarium_core::error::ValidationReason::HistoryIncarnationMismatch
        ),
        "rename_vault_folder_for_note must reject mismatched binding.scope: {scope_guard_err:?}"
    );

    // Offline case-only rename `team -> Team` on disk before restarting the vault.
    fs::rename(fixture.root.join("team"), fixture.root.join("Team")).unwrap();

    let worker = fixture.start().await;
    let mut status = worker.status();
    let settled = tokio::time::timeout(
        Duration::from_secs(8),
        ready(&mut status, |state| {
            state.conflicts.iter().any(|issue| {
                issue.path == "Team/guide.md"
                    && issue.reason == notarium_vault::ConflictReason::CanonicalDiverged
            })
        }),
    )
    .await
    .unwrap_or_else(|_| {
        panic!(
            "expected CanonicalDiverged conflict on Team/guide.md: {:?}",
            status.borrow()
        )
    });
    assert!(
        settled.conflicts.iter().any(|issue| {
            issue.path == "Team/guide.md"
                && issue.reason == notarium_vault::ConflictReason::CanonicalDiverged
        }),
        "expected CanonicalDiverged on Team/guide.md: {settled:?}"
    );

    // Project B must NOT have been renamed to `Team`, and note A must remain in project A.
    let team_b_final = fixture
        .store
        .resolve_folder_path(ctx.clone(), Some(team_b.folder_id.clone()), String::new())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        team_b_final.name, "team",
        "project B at `team` must NOT be renamed to `Team`"
    );
    let note_a_final = fixture
        .store
        .read_vault_note(&ctx, &note_a)
        .await
        .unwrap()
        .expect("note A must remain active");
    assert_eq!(
        note_a_final.parent, team_a.folder_id,
        "note A must remain inside project A rather than moving into project B"
    );
    assert_eq!(
        note_a_final.ancestors,
        vec![archive.folder_id, team_a.folder_id]
    );

    worker.shutdown().await.unwrap();
    fixture.runtime.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stale_revision_move_under_case_renamed_folder_reconciles_spelling_without_splitting() {
    let fixture = Fixture::open().await;
    let ctx = context(&fixture.scope);
    let space = fixture
        .store
        .read_space(&fixture.scope.space_id)
        .await
        .unwrap();
    let (team, _, _) = fixture
        .store
        .create_folder(notarium_canonical::CreateFolderSpec {
            scope: fixture.scope.clone(),
            active_epoch: space.active_epoch,
            folder_id: FolderId::from_bytes([189; 16]),
            parent: None,
            slug: "team".into(),
            display_name: "team".into(),
            is_project: false,
            project_slug: None,
            actor: principal(),
            timestamp: None,
        })
        .await
        .unwrap();
    let note_a = NoteId::from_bytes([190; 16]);
    let note_z = NoteId::from_bytes([191; 16]);
    for (tag, id, slug, body) in [
        (190_u8, &note_a, "a", "# A\n\nv1\n"),
        (191_u8, &note_z, "z", "# Z\n\nv1\n"),
    ] {
        fixture
            .store
            .create_note(
                ctx.clone(),
                Mutation {
                    identity: identity(&fixture.scope, tag),
                    preconditions: Preconditions::default(),
                    input: CreateNote {
                        folder_page: false,
                        note: id.clone(),
                        parent: Some(team.folder_id.clone()),
                        slug: slug.into(),
                        class: DocClass::UserDoc,
                        carrier: body.into(),
                    },
                },
            )
            .await
            .unwrap();
    }

    let worker = fixture.start().await;
    let mut status = worker.status();
    ready(&mut status, |_| {
        disk_id(&fixture.root.join("team/a.md")) == Some(note_a.clone())
            && disk_id(&fixture.root.join("team/z.md")) == Some(note_z.clone())
    })
    .await;
    worker.shutdown().await.unwrap();

    // Advance `a.md` canonically while offline and rename `team -> Team` on disk.
    let updated = fixture
        .store
        .edit_note(
            ctx.clone(),
            Mutation {
                identity: identity(&fixture.scope, 192),
                preconditions: Preconditions::default(),
                input: notarium_core::ports::EditNote {
                    note: note_a.clone(),
                    plan: crate::material_cases::replace_body_plan("# A\n\nv1\n", "# A\n\nv2\n"),
                },
            },
        )
        .await
        .unwrap();
    fs::rename(fixture.root.join("team"), fixture.root.join("Team")).unwrap();

    let worker = fixture.start().await;
    let mut status = worker.status();
    let settled = tokio::time::timeout(
        Duration::from_secs(10),
        ready(&mut status, |state| {
            state.cursor >= updated.receipt.seq()
                && disk_id(&fixture.root.join("Team/a.md")) == Some(note_a.clone())
                && disk_id(&fixture.root.join("Team/z.md")) == Some(note_z.clone())
        }),
    )
    .await
    .unwrap_or_else(|_| panic!("expected Team/a.md and Team/z.md: {:?}", status.borrow()));
    assert!(
        settled.conflicts.is_empty(),
        "stale-revision move under case-renamed folder must not split or conflict: {settled:?}"
    );
    assert!(
        !fixture.root.join("team").exists(),
        "lowercase `team/` sibling must not be recreated alongside `Team/`"
    );
    let team_snap = fixture
        .store
        .resolve_folder_path(ctx.clone(), Some(team.folder_id.clone()), String::new())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(team_snap.name, "Team");
    assert!(
        fs::read_to_string(fixture.root.join("Team/a.md"))
            .unwrap()
            .contains("v2")
    );
    worker.shutdown().await.unwrap();
    fixture.runtime.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn move_vault_note_rejects_mismatched_ancestors_even_when_path_and_revision_match() {
    let fixture = Fixture::open().await;
    let ctx = context(&fixture.scope);
    let space = fixture
        .store
        .read_space(&fixture.scope.space_id)
        .await
        .unwrap();
    let (archive, _, _) = fixture
        .store
        .create_folder(notarium_canonical::CreateFolderSpec {
            scope: fixture.scope.clone(),
            active_epoch: space.active_epoch,
            folder_id: FolderId::from_bytes([195; 16]),
            parent: None,
            slug: "archive".into(),
            display_name: "archive".into(),
            is_project: false,
            project_slug: None,
            actor: principal(),
            timestamp: None,
        })
        .await
        .unwrap();
    let (team_a, _, _) = fixture
        .store
        .create_folder(notarium_canonical::CreateFolderSpec {
            scope: fixture.scope.clone(),
            active_epoch: space.active_epoch,
            folder_id: FolderId::from_bytes([196; 16]),
            parent: Some(archive.folder_id.clone()),
            slug: "team".into(),
            display_name: "team".into(),
            is_project: false,
            project_slug: None,
            actor: principal(),
            timestamp: None,
        })
        .await
        .unwrap();
    let (other_folder, _, _) = fixture
        .store
        .create_folder(notarium_canonical::CreateFolderSpec {
            scope: fixture.scope.clone(),
            active_epoch: space.active_epoch,
            folder_id: FolderId::from_bytes([197; 16]),
            parent: None,
            slug: "other".into(),
            display_name: "other".into(),
            is_project: false,
            project_slug: None,
            actor: principal(),
            timestamp: None,
        })
        .await
        .unwrap();
    let note = NoteId::from_bytes([198; 16]);
    fixture
        .store
        .create_note(
            ctx.clone(),
            Mutation {
                identity: identity(&fixture.scope, 198),
                preconditions: Preconditions::default(),
                input: CreateNote {
                    folder_page: false,
                    note: note.clone(),
                    parent: Some(team_a.folder_id.clone()),
                    slug: "guide".into(),
                    class: DocClass::UserDoc,
                    carrier: "# Guide\n".into(),
                },
            },
        )
        .await
        .unwrap();

    let worker = fixture.start().await;
    let mut status = worker.status();
    ready(&mut status, |_| {
        disk_id(&fixture.root.join("archive/team/guide.md")) == Some(note.clone())
    })
    .await;
    worker.shutdown().await.unwrap();

    let binding = fixture.store.vault_binding(&ctx).await.unwrap().unwrap();
    let obs = fixture
        .store
        .vault_observation_for(&ctx, &binding, &note)
        .await
        .unwrap()
        .expect("synced observation for archive/team/guide.md");
    assert_eq!(obs.path.key, "archive/team/guide.md");
    let err = fixture
        .store
        .move_vault_note(
            ctx.clone(),
            &binding,
            obs.clone(),
            vec![archive.folder_id.clone(), other_folder.folder_id.clone()],
            notarium_canonical::vault::VaultPath {
                relative: "archive/team/renamed.md".into(),
                key: "archive/team/renamed.md".into(),
            },
            Mutation {
                identity: identity(&fixture.scope, 199),
                preconditions: Preconditions {
                    revision: Some(obs.revision),
                    ..Default::default()
                },
                input: notarium_core::ports::MoveNote {
                    note: note.clone(),
                    parent: Some(team_a.folder_id.clone()),
                    slug: "renamed".into(),
                },
            },
            || true,
        )
        .await
        .unwrap_err();
    assert!(
        matches!(
            err,
            notarium_core::error::PortError::Domain(
                notarium_core::DomainError::ValidationFailed { ref diagnostic }
            ) if diagnostic.reason == notarium_core::error::ValidationReason::CursorStale
        ),
        "move_vault_note must reject mismatched expected_ancestors even with matching path/revision: {err:?}"
    );
    fixture.runtime.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn convergent_offline_ancestor_rename_without_note_revision_change_converges_cleanly() {
    let fixture = Fixture::open().await;
    let ctx = context(&fixture.scope);
    let space = fixture
        .store
        .read_space(&fixture.scope.space_id)
        .await
        .unwrap();
    let (org, _, _) = fixture
        .store
        .create_folder(notarium_canonical::CreateFolderSpec {
            scope: fixture.scope.clone(),
            active_epoch: space.active_epoch,
            folder_id: FolderId::from_bytes([201; 16]),
            parent: None,
            slug: "org".into(),
            display_name: "org".into(),
            is_project: false,
            project_slug: None,
            actor: principal(),
            timestamp: None,
        })
        .await
        .unwrap();
    let (team, _, _) = fixture
        .store
        .create_folder(notarium_canonical::CreateFolderSpec {
            scope: fixture.scope.clone(),
            active_epoch: space.active_epoch,
            folder_id: FolderId::from_bytes([202; 16]),
            parent: Some(org.folder_id.clone()),
            slug: "team".into(),
            display_name: "team".into(),
            is_project: false,
            project_slug: None,
            actor: principal(),
            timestamp: None,
        })
        .await
        .unwrap();
    let note = NoteId::from_bytes([203; 16]);
    fixture
        .store
        .create_note(
            ctx.clone(),
            Mutation {
                identity: identity(&fixture.scope, 203),
                preconditions: Preconditions::default(),
                input: CreateNote {
                    folder_page: false,
                    note: note.clone(),
                    parent: Some(team.folder_id.clone()),
                    slug: "guide".into(),
                    class: DocClass::UserDoc,
                    carrier: "# Guide\n\nsteady\n".into(),
                },
            },
        )
        .await
        .unwrap();

    let worker = fixture.start().await;
    let mut status = worker.status();
    ready(&mut status, |_| {
        disk_id(&fixture.root.join("org/team/guide.md")) == Some(note.clone())
    })
    .await;
    worker.shutdown().await.unwrap();

    // Rename `org -> archive` both canonically (leaving `note`'s revision
    // unchanged) and offline on disk.
    let org_snap = fixture
        .store
        .resolve_folder_path(ctx.clone(), Some(org.folder_id.clone()), String::new())
        .await
        .unwrap()
        .unwrap();
    let renamed = fixture
        .store
        .rename_folder(
            ctx.clone(),
            Mutation {
                identity: identity(&fixture.scope, 204),
                preconditions: Preconditions {
                    revision: Some(org_snap.revision),
                    ..Default::default()
                },
                input: notarium_core::ports::RenameFolder {
                    folder: org.folder_id.clone(),
                    name: "archive".into(),
                },
            },
        )
        .await
        .unwrap();
    fs::rename(fixture.root.join("org"), fixture.root.join("archive")).unwrap();

    let worker = fixture.start().await;
    let mut status = worker.status();
    let settled = tokio::time::timeout(
        Duration::from_secs(10),
        ready(&mut status, |state| {
            state.cursor >= renamed.receipt().unwrap().seq()
                && disk_id(&fixture.root.join("archive/team/guide.md")) == Some(note.clone())
        }),
    )
    .await
    .unwrap_or_else(|_| {
        panic!(
            "expected convergent archive/team/guide.md: {:?}",
            status.borrow()
        )
    });
    assert!(
        settled.conflicts.is_empty(),
        "convergent offline ancestor rename must not emit CanonicalDiverged: {settled:?}"
    );
    let binding = fixture.store.vault_binding(&ctx).await.unwrap().unwrap();
    let obs = fixture
        .store
        .vault_observation_for(&ctx, &binding, &note)
        .await
        .unwrap()
        .expect("updated observation at archive/team/guide.md");
    assert_eq!(obs.path.key, "archive/team/guide.md");

    worker.shutdown().await.unwrap();
    fixture.runtime.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stale_move_spelling_refuses_to_rename_replaced_project_at_same_path() {
    let fixture = Fixture::open().await;
    let ctx = context(&fixture.scope);
    let space = fixture
        .store
        .read_space(&fixture.scope.space_id)
        .await
        .unwrap();
    let (project_a, _, _) = fixture
        .store
        .create_folder(notarium_canonical::CreateFolderSpec {
            scope: fixture.scope.clone(),
            active_epoch: space.active_epoch,
            folder_id: FolderId::from_bytes([211; 16]),
            parent: None,
            slug: "team".into(),
            display_name: "team".into(),
            is_project: true,
            project_slug: Some("team".into()),
            actor: principal(),
            timestamp: None,
        })
        .await
        .unwrap();
    let (docs, _, _) = fixture
        .store
        .create_folder(notarium_canonical::CreateFolderSpec {
            scope: fixture.scope.clone(),
            active_epoch: space.active_epoch,
            folder_id: FolderId::from_bytes([212; 16]),
            parent: Some(project_a.folder_id.clone()),
            slug: "docs".into(),
            display_name: "docs".into(),
            is_project: false,
            project_slug: None,
            actor: principal(),
            timestamp: None,
        })
        .await
        .unwrap();
    let (archive, _, _) = fixture
        .store
        .create_folder(notarium_canonical::CreateFolderSpec {
            scope: fixture.scope.clone(),
            active_epoch: space.active_epoch,
            folder_id: FolderId::from_bytes([213; 16]),
            parent: None,
            slug: "archive".into(),
            display_name: "archive".into(),
            is_project: false,
            project_slug: None,
            actor: principal(),
            timestamp: None,
        })
        .await
        .unwrap();
    let note = NoteId::from_bytes([214; 16]);
    fixture
        .store
        .create_note(
            ctx.clone(),
            Mutation {
                identity: identity(&fixture.scope, 214),
                preconditions: Preconditions::default(),
                input: CreateNote {
                    folder_page: false,
                    note: note.clone(),
                    parent: Some(docs.folder_id.clone()),
                    slug: "guide".into(),
                    class: DocClass::UserDoc,
                    carrier: "# Guide\n\ninitial\n".into(),
                },
            },
        )
        .await
        .unwrap();

    let worker = fixture.start().await;
    let mut status = worker.status();
    ready(&mut status, |_| {
        disk_id(&fixture.root.join("team/docs/guide.md")) == Some(note.clone())
    })
    .await;
    let binding = fixture.store.vault_binding(&ctx).await.unwrap().unwrap();
    let initial_obs = fixture
        .store
        .vault_observation_for(&ctx, &binding, &note)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        initial_obs.ancestors,
        vec![project_a.folder_id.clone(), docs.folder_id.clone()]
    );
    worker.shutdown().await.unwrap();

    // Move project A under `archive`, create replacement project B at `team`,
    // move `docs` into B, and rename `docs -> manual` (note revision unchanged).
    let proj_a_snap = fixture
        .store
        .resolve_folder_path(
            ctx.clone(),
            Some(project_a.folder_id.clone()),
            String::new(),
        )
        .await
        .unwrap()
        .unwrap();
    fixture
        .store
        .move_folder(
            ctx.clone(),
            Mutation {
                identity: identity(&fixture.scope, 215),
                preconditions: Preconditions {
                    revision: Some(proj_a_snap.revision),
                    ..Default::default()
                },
                input: notarium_core::ports::MoveFolder {
                    folder: project_a.folder_id.clone(),
                    new_parent: Some(archive.folder_id.clone()),
                },
            },
        )
        .await
        .unwrap();
    let (project_b, _, _) = fixture
        .store
        .create_folder(notarium_canonical::CreateFolderSpec {
            scope: fixture.scope.clone(),
            active_epoch: space.active_epoch,
            folder_id: FolderId::from_bytes([216; 16]),
            parent: None,
            slug: "team".into(),
            display_name: "team".into(),
            is_project: true,
            project_slug: Some("team-b".into()),
            actor: principal(),
            timestamp: None,
        })
        .await
        .unwrap();
    let docs_snap = fixture
        .store
        .resolve_folder_path(ctx.clone(), Some(docs.folder_id.clone()), String::new())
        .await
        .unwrap()
        .unwrap();
    let docs_moved = fixture
        .store
        .move_folder(
            ctx.clone(),
            Mutation {
                identity: identity(&fixture.scope, 217),
                preconditions: Preconditions {
                    revision: Some(docs_snap.revision),
                    ..Default::default()
                },
                input: notarium_core::ports::MoveFolder {
                    folder: docs.folder_id.clone(),
                    new_parent: Some(project_b.folder_id.clone()),
                },
            },
        )
        .await
        .unwrap();
    fixture
        .store
        .rename_folder(
            ctx.clone(),
            Mutation {
                identity: identity(&fixture.scope, 218),
                preconditions: Preconditions {
                    revision: Some(docs_moved.into_value().revision),
                    ..Default::default()
                },
                input: notarium_core::ports::RenameFolder {
                    folder: docs.folder_id.clone(),
                    name: "manual".into(),
                },
            },
        )
        .await
        .unwrap();

    // Also verify watch_fence rejection on `rename_vault_folder_for_note`.
    let b_snap = fixture
        .store
        .resolve_folder_path(
            ctx.clone(),
            Some(project_b.folder_id.clone()),
            String::new(),
        )
        .await
        .unwrap()
        .unwrap();
    let live_head = fixture
        .store
        .vault_note_head(&ctx, &note)
        .await
        .unwrap()
        .unwrap();
    let seq_before = fixture
        .store
        .read_space(&fixture.scope.space_id)
        .await
        .unwrap()
        .last_seq;
    // Allow upfront, tx-start, and post-apply checks, then invalidate right before SQL COMMIT.
    let fence_calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let fence_calls_ref = std::sync::Arc::clone(&fence_calls);
    let fence_err = fixture
        .store
        .rename_vault_folder_for_note(
            ctx.clone(),
            &binding,
            note.clone(),
            live_head.revision.clone(),
            vec![project_b.folder_id.clone()],
            live_head.folder_path.clone(),
            Mutation {
                identity: identity(&fixture.scope, 219),
                preconditions: Preconditions {
                    revision: Some(b_snap.revision.clone()),
                    ..Default::default()
                },
                input: notarium_core::ports::RenameFolder {
                    folder: project_b.folder_id.clone(),
                    name: "Team".into(),
                },
            },
            move || fence_calls_ref.fetch_add(1, std::sync::atomic::Ordering::SeqCst) < 3,
        )
        .await
        .unwrap_err();
    assert_eq!(
        fence_calls.load(std::sync::atomic::Ordering::SeqCst),
        4,
        "watch_fence must reach the pre-commit check (upfront + tx-start + post-apply + before_commit)"
    );
    assert!(
        matches!(
            fence_err,
            notarium_core::error::PortError::Domain(
                notarium_core::DomainError::ValidationFailed { ref diagnostic }
            ) if diagnostic.reason == notarium_core::error::ValidationReason::CursorStale
        ),
        "rename_vault_folder_for_note must fail closed on pre-commit watch_fence invalidation: {fence_err:?}"
    );
    let b_after_fence = fixture
        .store
        .vault_folder_at(&ctx, &binding, None, "team")
        .await
        .unwrap()
        .expect("project B must remain untouched after pre-commit fence rollback");
    assert_eq!(b_after_fence.name, "team");
    assert_eq!(b_after_fence.revision, b_snap.revision);
    assert_eq!(
        fixture
            .store
            .read_space(&fixture.scope.space_id)
            .await
            .unwrap()
            .last_seq,
        seq_before,
        "pre-commit watch_fence rollback must not advance Space sequence"
    );

    // Also verify `put_vault_observation` enforces its pre-commit watch_fence
    // and leaves `vault_observations` untouched on CursorStale rollback.
    let existing_obs = fixture
        .store
        .vault_observations(&ctx, &binding, None, None, 64)
        .await
        .unwrap()
        .into_iter()
        .find(|obs| obs.note == note)
        .expect("existing observation for note");
    let mut updated_obs = existing_obs.clone();
    updated_obs.path = notarium_canonical::vault::VaultPath {
        relative: "Team/docs/guide.md".into(),
        key: "team/docs/guide.md".into(),
    };
    let obs_fence_calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let obs_fence_ref = std::sync::Arc::clone(&obs_fence_calls);
    let obs_fence_err = fixture
        .store
        .put_vault_observation(
            ctx.clone(),
            &binding,
            Some(existing_obs.clone()),
            updated_obs,
            Some(std::sync::Arc::new(move || {
                obs_fence_ref.fetch_add(1, std::sync::atomic::Ordering::SeqCst) < 2
            })),
        )
        .await
        .unwrap_err();
    assert_eq!(
        obs_fence_calls.load(std::sync::atomic::Ordering::SeqCst),
        3,
        "put_vault_observation must reach pre-commit watch_fence (upfront + tx-start + before_commit)"
    );
    assert!(
        matches!(
            obs_fence_err,
            notarium_core::error::PortError::Domain(
                notarium_core::DomainError::ValidationFailed { ref diagnostic }
            ) if diagnostic.reason == notarium_core::error::ValidationReason::CursorStale
        ),
        "put_vault_observation must fail closed on pre-commit watch_fence invalidation: {obs_fence_err:?}"
    );
    let obs_after_fence = fixture
        .store
        .vault_observations(&ctx, &binding, None, None, 64)
        .await
        .unwrap()
        .into_iter()
        .find(|obs| obs.note == note)
        .expect("observation must remain after pre-commit fence rollback");
    assert_eq!(obs_after_fence, existing_obs);

    // Offline disk rename `team/docs/guide.md` -> `Team/manual/guide.md`:
    // stale-move spelling must detect that `old.ancestors[0]` (`project_a`) !=
    // `current.ancestors[0]` (`project_b`) and refuse to rename replacement project B.
    fs::rename(
        fixture.root.join("team/docs"),
        fixture.root.join("team/manual"),
    )
    .unwrap();
    fs::rename(fixture.root.join("team"), fixture.root.join("Team")).unwrap();

    let worker = fixture.start().await;
    let mut status = worker.status();
    let _settled = tokio::time::timeout(
        Duration::from_secs(10),
        ready(&mut status, |state| {
            state.conflicts.iter().any(|issue| {
                issue.path == "Team/manual/guide.md"
                    && issue.reason == notarium_vault::ConflictReason::CanonicalDiverged
            })
        }),
    )
    .await
    .unwrap_or_else(|_| panic!("expected CanonicalDiverged conflict: {:?}", status.borrow()));
    let b_after = fixture
        .store
        .vault_folder_at(&ctx, &binding, None, "team")
        .await
        .unwrap()
        .expect("project B must remain at /team");
    assert_eq!(b_after.id, project_b.folder_id);
    assert_eq!(
        b_after.name, "team",
        "stale move must never rename replaced project B to Team"
    );

    worker.shutdown().await.unwrap();
    fixture.runtime.shutdown().await.unwrap();
}
