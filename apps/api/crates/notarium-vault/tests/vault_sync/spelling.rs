#![cfg(target_os = "linux")]

use super::*;
use notarium_core::ports::RenameNote;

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
    let worker = fixture.start();
    let mut status = worker.status();
    let old = fixture.root.join("alpha.md");
    ready(&mut status, |_| disk_id(&old).as_ref() == Some(&note)).await;
    let committed = fixture
        .store
        .rename_note(
            context(&fixture.scope),
            Mutation {
                identity: identity(&fixture.scope, 72),
                preconditions: Preconditions::default(),
                input: RenameNote {
                    plan: None,
                    note: note.clone(),
                    slug: "Alpha".into(),
                    title: None,
                },
            },
        )
        .await
        .unwrap();
    let state = ready(&mut status, |state| state.cursor >= committed.receipt.seq()).await;
    assert!(state.conflicts.is_empty(), "{state:?}");
    assert!(!old.exists());
    assert_observed(&fixture, &note, "Alpha.md").await;
    worker.shutdown().await.unwrap();

    let worker = fixture.start();
    let state = ready(&mut worker.status(), |_| true).await;
    assert!(state.conflicts.is_empty(), "{state:?}");
    assert!(!old.exists());
    assert_observed(&fixture, &note, "Alpha.md").await;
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
    let worker = fixture.start();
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
    let state = ready(&mut status, |state| state.cursor >= committed.receipt.seq()).await;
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
    let worker = fixture.start();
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
    fixture
        .store
        .rename_note(
            ctx,
            Mutation {
                identity: identity(&fixture.scope, 75),
                preconditions: Preconditions::default(),
                input: RenameNote {
                    plan: None,
                    note: note.clone(),
                    slug: "two".into(),
                    title: None,
                },
            },
        )
        .await
        .unwrap();

    let worker = fixture.start();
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
        let worker = fixture.start();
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

        let worker = fixture.start();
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
        let worker = fixture.start();
        let state = ready(&mut worker.status(), |_| true).await;
        assert!(state.conflicts.is_empty(), "{state:?}");
        assert_observed(&fixture, &note, "fixed.md").await;
        worker.shutdown().await.unwrap();
        fixture.runtime.shutdown().await.unwrap();
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pending_replacement_binds_after_purge_of_a_blocked_rename_on_restart() {
    use notarium_vault::ConflictReason;

    let fixture = Fixture::open().await;
    let ctx = context(&fixture.scope);
    let original = fixture.create("inbox", 77).await;
    let blocker = fixture.root.join("busy.md");
    fs::create_dir(&blocker).unwrap();
    let worker = fixture.start();
    let mut status = worker.status();
    ready(&mut status, |_| true).await;
    assert_observed(&fixture, &original, "inbox.md").await;

    // The canonical rename frees the slug while the old file still owns it on disk.
    let renamed = fixture
        .store
        .rename_note(
            ctx.clone(),
            Mutation {
                identity: identity(&fixture.scope, 78),
                preconditions: Preconditions::default(),
                input: RenameNote {
                    plan: None,
                    note: original.clone(),
                    slug: "busy".into(),
                    title: None,
                },
            },
        )
        .await
        .unwrap();
    let blocked = ready(&mut status, |state| state.cursor >= renamed.receipt.seq()).await;
    let collision = |state: &VaultStatus, path: &str| {
        state
            .conflicts
            .iter()
            .any(|issue| issue.path == path && issue.reason == ConflictReason::NameCollision)
    };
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
    let handoffs = fixture.store.vault_handoffs(&ctx, &binding).await.unwrap();
    assert_eq!(handoffs.len(), 1);
    assert_eq!(handoffs[0].observation.path.relative, "inbox.md");

    let worker = fixture.start();
    let settled = ready(&mut worker.status(), |_| true).await;
    assert!(settled.conflicts.is_empty(), "{settled:?}");
    assert!(
        fixture
            .store
            .vault_handoffs(&ctx, &binding)
            .await
            .unwrap()
            .is_empty()
    );
    assert_observed(&fixture, &replacement, "inbox.md").await;
    assert!(!blocker.exists());
    worker.shutdown().await.unwrap();
    fixture.runtime.shutdown().await.unwrap();
}
