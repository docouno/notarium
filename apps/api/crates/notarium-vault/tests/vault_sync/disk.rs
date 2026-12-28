use super::*;
use notarium_vault::ConflictReason;

fn conflict_at(state: &VaultStatus, path: &str, reason: ConflictReason) -> bool {
    state
        .conflicts
        .iter()
        .any(|issue| issue.path == path && issue.reason == reason)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn idle_worker_does_not_republish_unchanged_conflicts() {
    let fixture = Fixture::open().await;
    let editor = fixture.root.join(".obsidian");
    fs::create_dir(&editor).unwrap();
    for i in 0..300 {
        fs::write(fixture.root.join(format!("pending-{i}.md")), [0xff]).unwrap();
    }
    let worker = fixture.start().await;
    let mut status = worker.status();
    let settled = ready(&mut status, |_| true).await;
    assert_eq!(settled.conflicts.len(), 300);
    // Sample at least two full polling intervals with no events or writes.
    assert!(
        tokio::time::timeout(Duration::from_millis(650), status.changed())
            .await
            .is_err()
    );
    // Editor bookkeeping must not rebuild and resend all 300 conflicts.
    fs::write(editor.join("workspace.json"), "{}").unwrap();
    assert!(
        tokio::time::timeout(Duration::from_millis(650), status.changed())
            .await
            .is_err()
    );
    let git = fixture.root.join(".git");
    fs::create_dir(&git).unwrap();
    let lock = git.join("index.lock");
    fs::write(&lock, "").unwrap();
    tokio::time::timeout(
        Duration::from_secs(8),
        status.wait_for(|state| state.phase == SyncPhase::WaitingForGit),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(status.borrow().conflicts.len(), 300);
    assert!(
        tokio::time::timeout(Duration::from_millis(650), status.changed())
            .await
            .is_err()
    );
    fs::remove_file(lock).unwrap();
    ready(&mut status, |_| true).await;
    // An actual repair still wakes the subscriber.
    fs::remove_file(fixture.root.join("pending-0.md")).unwrap();
    ready(&mut status, |state| state.conflicts.len() == 299).await;
    worker.shutdown().await.unwrap();
    fixture.runtime.shutdown().await.unwrap();
}

#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn saving_unrelated_assets_does_not_rescan_or_republish_conflicts() {
    check_unrelated_asset_saves(None, false).await;
}

#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn atomic_save_of_aux_json_does_not_rescan_or_republish_conflicts() {
    check_unrelated_asset_saves(Some("aux.json"), false).await;
}

#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn atomic_save_of_diagram_canvas_does_not_rescan_or_republish_conflicts() {
    check_unrelated_asset_saves(Some("diagram.canvas"), false).await;
}

#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn atomic_save_of_a_root_asset_does_not_republish_conflicts() {
    check_unrelated_asset_saves(Some("diagram.canvas"), true).await;
}

#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn incomplete_inventory_ignores_unrelated_assets_and_reserved_editor_files() {
    let fixture = Fixture::open().await;
    for folder in ["group", "assets", ".abilities", ".notarium/fields"] {
        fs::create_dir_all(fixture.root.join(folder)).unwrap();
    }
    let unsafe_name = fixture.root.join("group/aux.md");
    fs::write(&unsafe_name, "# Reserved name\n").unwrap();
    for i in 0..300 {
        fs::write(fixture.root.join(format!("pending-{i}.md")), [0xff]).unwrap();
    }
    let worker = fixture.start().await;
    let mut status = worker.status();
    let initial = ready(&mut status, |_| true).await;
    assert_eq!(initial.conflicts.len(), 301);
    assert!(conflict_at(
        &initial,
        "group/aux.md",
        ConflictReason::UnsafePath
    ));

    for name in [
        "diagram.canvas",
        "assets/aux.json",
        ".abilities/.audit.md.swp",
        ".notarium/fields/.schema.yaml.swp",
    ] {
        let target = fixture.root.join(name);
        let temporary = target.with_file_name(".tmp");
        fs::write(&temporary, "{}").unwrap();
        fs::rename(&temporary, &target).unwrap();
        assert!(
            tokio::time::timeout(Duration::from_millis(650), status.changed())
                .await
                .is_err(),
            "unexpected status after writing {name}"
        );
    }
    fs::remove_file(fixture.root.join("assets/aux.json")).unwrap();
    assert!(
        tokio::time::timeout(Duration::from_millis(650), status.changed())
            .await
            .is_err(),
        "removing an unrelated file rebuilt the partial inventory"
    );
    // Replacing the actual blocked entry must restore coverage.
    let fixed = fixture.root.join("group/fixed.md");
    fs::rename(unsafe_name, &fixed).unwrap();
    ready(&mut status, |state| {
        state.conflicts.len() == 300 && disk_id(&fixed).is_some()
    })
    .await;
    worker.shutdown().await.unwrap();
    fixture.runtime.shutdown().await.unwrap();
}

#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn offline_asset_replacement_clears_the_old_directory_diagnostic() {
    let fixture = Fixture::open().await;
    let relative = "assets/aux.json";
    let asset = fixture.root.join(relative);
    fs::create_dir_all(&asset).unwrap();
    let worker = fixture.start().await;
    let blocked = ready(&mut worker.status(), |_| true).await;
    assert!(
        conflict_at(&blocked, relative, ConflictReason::UnsafePath),
        "{blocked:?}"
    );
    worker.shutdown().await.unwrap();
    fs::remove_dir(&asset).unwrap();
    fs::write(&asset, "{}").unwrap();
    let worker = fixture.start().await;
    let settled = ready(&mut worker.status(), |_| true).await;
    assert!(settled.conflicts.is_empty(), "{settled:?}");
    assert_eq!(fs::read_to_string(asset).unwrap(), "{}");
    worker.shutdown().await.unwrap();
    fixture.runtime.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rejected_encrypted_edit_keeps_the_unchanged_canonical_revision_and_user_file() {
    use notarium_syntax::encrypted;
    const ARMOR: &str = include_str!("../../../notarium-syntax/tests/fixtures/age-v1.asc");
    const OTHER: &str = include_str!("../../tests/fixtures/offline-conflict.asc");
    let fixture = Fixture::open().await;
    let ctx = context(&fixture.scope);
    let folder = FolderId::from_bytes([91; 16]);
    fixture
        .store
        .create_folder(notarium_canonical::CreateFolderSpec {
            scope: fixture.scope.clone(),
            active_epoch: LeaseEpoch::new(1).unwrap(),
            folder_id: folder.clone(),
            parent: None,
            slug: "locked".into(),
            display_name: "Locked".into(),
            is_project: false,
            project_slug: None,
            actor: principal(),
            timestamp: None,
        })
        .await
        .unwrap();
    let note = NoteId::from_bytes([92; 16]);
    let original = format!("---\nclass: encrypted-note\n---\n```age\n{ARMOR}```\n");
    fixture
        .store
        .create_note(
            ctx.clone(),
            Mutation {
                identity: identity(&fixture.scope, 92),
                preconditions: Preconditions::default(),
                input: CreateNote {
                    note: note.clone(),
                    parent: Some(folder.clone()),
                    slug: "cipher".into(),
                    class: DocClass::EncryptedNote,
                    carrier: original,
                    folder_page: false,
                },
            },
        )
        .await
        .unwrap();
    let path = fixture.root.join("locked/cipher.md");
    let worker = fixture.start().await;
    let mut status = worker.status();
    let _before = ready(&mut status, |_| disk_id(&path).as_ref() == Some(&note)).await;
    let base = fixture
        .store
        .read_vault_note(&ctx, &note)
        .await
        .unwrap()
        .unwrap();
    fixture
        .store
        .set_folder_write_lock(ctx.clone(), folder, true)
        .await
        .unwrap();
    let head_after_lock = fixture.store.vault_head(&ctx).await.unwrap();
    let edited = fs::read_to_string(&path).unwrap().replace(ARMOR, OTHER);
    let normalized = carrier::for_observation(&edited, &base.carrier, base.class, &note).unwrap();
    assert!(encrypted::validate_for_write(&normalized).is_ok());
    fs::write(&path, &edited).unwrap();

    let rejected = ready(&mut status, |state| {
        conflict_at(state, "locked/cipher.md", ConflictReason::CanonicalDiverged)
    })
    .await;
    assert_eq!(head_after_lock, rejected.cursor);
    assert_eq!(fs::read_to_string(&path).unwrap(), edited);
    assert_eq!(fs::read_dir(path.parent().unwrap()).unwrap().count(), 1);
    let after = fixture
        .store
        .read_vault_note(&ctx, &note)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(after.note.revision, base.note.revision);
    worker.shutdown().await.unwrap();
    fixture.runtime.shutdown().await.unwrap();
}

#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_unrepresentable_path_does_not_stop_unrelated_sync() {
    use cap_std::{ambient_authority, fs::Dir};

    let fixture = Fixture::open().await;
    let mut dir = Dir::open_ambient_dir(&fixture.root, ambient_authority()).unwrap();
    let mut relative = PathBuf::new();
    let component = "x".repeat(240);
    while fixture
        .root
        .join(&relative)
        .as_os_str()
        .as_encoded_bytes()
        .len()
        <= 4096
    {
        dir.create_dir(&component).unwrap();
        dir = dir.open_dir(&component).unwrap();
        relative.push(&component);
    }
    dir.create("deep.md").unwrap();
    let note = fixture.create("independent", 101).await;
    let worker = fixture.start().await;
    let mut status = worker.status();
    let adjacent = fixture.root.join("independent.md");
    let state = ready(&mut status, |_| disk_id(&adjacent) == Some(note.clone())).await;
    assert!(
        state.conflicts.iter().any(|issue| {
            issue.reason == ConflictReason::UnsafePath
                && relative.join("deep.md").starts_with(&issue.path)
        }),
        "{state:?}"
    );
    let edited = fs::read_to_string(&adjacent)
        .unwrap()
        .replace("Initial words.", "Still watching.");
    fs::write(&adjacent, &edited).unwrap();
    let after = ready(&mut status, |next| next.cursor > state.cursor).await;
    assert_eq!(after.cursor.get(), state.cursor.get() + 1);
    let current = fixture
        .store
        .read_vault_note(&context(&fixture.scope), &note)
        .await
        .unwrap()
        .unwrap();
    assert!(current.carrier.contains("Still watching."));
    worker.shutdown().await.unwrap();
    fixture.runtime.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_authored_filename_that_resembles_a_conflict_copy_is_imported() {
    let fixture = Fixture::open().await;
    let relative = "draft.conflict-version-2026.md";
    fs::write(fixture.root.join(relative), "# Draft\n").unwrap();
    let worker = fixture.start().await;
    let state = ready(&mut worker.status(), |state| {
        state.cursor > SpaceSeq::ZERO && disk_id(&fixture.root.join(relative)).is_some()
    })
    .await;
    assert!(state.conflicts.is_empty(), "{state:?}");
    assert_eq!(state.cursor.get(), 1);
    let ctx = context(&fixture.scope);
    let binding = fixture.store.vault_binding(&ctx).await.unwrap().unwrap();
    let observed = fixture
        .store
        .vault_observation_at(&ctx, &binding, relative)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(observed.path.relative, relative);
    assert_eq!(
        disk_id(&fixture.root.join(relative)),
        Some(observed.note.clone())
    );
    let note = fixture
        .store
        .read_vault_note(&ctx, &observed.note)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(note.carrier, "# Draft\n");
    worker.shutdown().await.unwrap();

    let restarted = fixture.start().await;
    let settled = ready(&mut restarted.status(), |_| true).await;
    assert!(settled.conflicts.is_empty(), "{settled:?}");
    assert_eq!(disk_id(&fixture.root.join(relative)), Some(observed.note));
    restarted.shutdown().await.unwrap();
    fixture.runtime.shutdown().await.unwrap();
}

#[cfg(target_os = "linux")]
async fn check_unrelated_asset_saves(atomic_target: Option<&str>, at_root: bool) {
    let fixture = Fixture::open().await;
    let assets = fixture.root.join("assets");
    fs::create_dir(&assets).unwrap();
    // Replace an existing asset. A newly occupied name could have been a directory.
    let directory = if at_root { &fixture.root } else { &assets };
    fs::write(
        directory.join(atomic_target.unwrap_or("diagram.canvas")),
        "{}",
    )
    .unwrap();
    for i in 0..300 {
        fs::write(assets.join(format!("pending-{i}.md")), [0xff]).unwrap();
    }

    let worker = fixture.start().await;
    let mut status = worker.status();
    let initial = ready(&mut status, |_| true).await;
    assert_eq!(initial.conflicts.len(), 300);
    let writes: &[(&str, &str)] = match atomic_target {
        Some(name) => &[(name, r#"{"updated":true}"#)],
        None => &[
            ("aux.json", "{}"),
            ("aux.json", r#"{"version":2}"#),
            ("diagram.canvas", r#"{"nodes":[]}"#),
        ],
    };
    for &(name, body) in writes {
        let path = directory.join(name);
        if atomic_target.is_some() {
            let temporary = directory.join(".tmp");
            fs::write(&temporary, body).unwrap();
            fs::rename(&temporary, &path).unwrap();
        } else {
            fs::write(&path, body).unwrap();
        }
        assert!(
            tokio::time::timeout(Duration::from_millis(650), status.changed())
                .await
                .is_err(),
            "unexpected status after writing {path:?} with {body}"
        );
        assert_eq!(fs::read_to_string(&path).unwrap(), body);
    }

    // The same directory must still deliver a real Markdown repair.
    let repaired = assets.join("pending-0.md");
    fs::write(&repaired, "# Repaired\n").unwrap();
    let after = ready(&mut status, |state| {
        state.cursor > initial.cursor
            && state.conflicts.len() == 299
            && disk_id(&repaired).is_some()
    })
    .await;
    assert_eq!(
        after.work.enumerated_directories,
        initial.work.enumerated_directories
    );
    let imported = disk_id(&repaired).unwrap();
    assert_binding(&fixture, &imported, "assets/pending-0.md").await;
    worker.shutdown().await.unwrap();
    fixture.runtime.shutdown().await.unwrap();
}

async fn assert_binding(fixture: &Fixture, id: &NoteId, path: &str) {
    let ctx = context(&fixture.scope);
    let binding = fixture.store.vault_binding(&ctx).await.unwrap().unwrap();
    let observed = fixture
        .store
        .vault_observation_for(&ctx, &binding, id)
        .await
        .unwrap()
        .unwrap();
    let current = fixture
        .store
        .read_vault_note(&ctx, id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(observed.path.relative, path);
    assert_eq!(observed.revision, current.note.revision);
}

#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn offline_extension_case_change_keeps_the_original_note_editable() {
    let fixture = Fixture::open().await;
    let note = fixture.create("a", 20).await;
    let original = fixture.root.join("a.md");
    let worker = fixture.start().await;
    ready(&mut worker.status(), |_| {
        disk_id(&original).as_ref() == Some(&note)
    })
    .await;
    worker.shutdown().await.unwrap();

    fs::rename(&original, fixture.root.join("a.MD")).unwrap();
    let worker = fixture.start().await;
    let mut status = worker.status();
    let seeded = ready(&mut status, |_| true).await;
    assert!(seeded.conflicts.is_empty(), "{seeded:?}");
    let only_name = || {
        assert_eq!(fs::read_dir(&fixture.root).unwrap().count(), 1);
        if original.exists() { "a.md" } else { "a.MD" }
    };
    let name = only_name();
    assert_binding(&fixture, &note, name).await;
    let path = fixture.root.join(name);
    assert_eq!(disk_id(&path).as_ref(), Some(&note));
    let text = fs::read_to_string(&path).unwrap();
    fs::write(&path, text.replace("Initial words.", "After rename.")).unwrap();
    let edited = ready(&mut status, |state| state.cursor > seeded.cursor).await;
    assert!(edited.conflicts.is_empty(), "{edited:?}");
    assert_binding(&fixture, &note, only_name()).await;
    let current = fixture
        .store
        .read_vault_note(&context(&fixture.scope), &note)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(current.carrier, "# Start\n\nAfter rename.\n");
    worker.shutdown().await.unwrap();
    fixture.runtime.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cold_ambiguous_move_keeps_the_source_until_one_claim_remains() {
    let fixture = Fixture::open().await;
    let note = fixture.create("original", 21).await;
    let unrelated = fixture.create("unrelated", 22).await;
    let original = fixture.root.join("original.md");
    let other = fixture.root.join("unrelated.md");
    let moved = fixture.root.join("moved.md");
    let copy = fixture.root.join("copy.md");
    let worker = fixture.start().await;
    ready(&mut worker.status(), |_| {
        original.exists() && other.exists()
    })
    .await;
    worker.shutdown().await.unwrap();

    fs::rename(&original, &moved).unwrap();
    fs::copy(&moved, &copy).unwrap();
    let worker = fixture.start().await;
    let mut status = worker.status();
    let blocked = ready(&mut status, |state| {
        conflict_at(state, "moved.md", ConflictReason::NameCollision)
            && conflict_at(state, "copy.md", ConflictReason::NameCollision)
    })
    .await;
    assert_binding(&fixture, &note, "original.md").await;

    // Only the disputed source is protected from inferred Trash.
    fs::remove_file(other).unwrap();
    let deleted = ready(&mut status, |state| state.cursor > blocked.cursor).await;
    assert!(
        fixture
            .store
            .read_vault_note(&context(&fixture.scope), &unrelated)
            .await
            .unwrap()
            .is_none()
    );
    assert_binding(&fixture, &note, "original.md").await;

    fs::remove_file(copy).unwrap();
    let settled = ready(&mut status, |state| state.cursor > deleted.cursor).await;
    assert!(settled.conflicts.is_empty(), "{settled:?}");
    assert_binding(&fixture, &note, "moved.md").await;
    assert_eq!(disk_id(&moved), Some(note));
    worker.shutdown().await.unwrap();
    fixture.runtime.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pending_publication_keeps_an_offline_move_claim_across_restart() {
    let fixture = Fixture::open().await;
    let source = fixture.create("source", 28).await;
    let original = fixture.root.join("source.md");
    let worker = fixture.start().await;
    ready(&mut worker.status(), |_| {
        disk_id(&original) == Some(source.clone())
    })
    .await;
    worker.shutdown().await.unwrap();

    let owner = fixture.create("busy", 29).await;
    let busy = fixture.root.join("busy.md");
    fs::rename(&original, &busy).unwrap();
    #[cfg(target_os = "linux")]
    fs::write(fixture.root.join("diagram.canvas"), "{}").unwrap();
    // The first seed records a publication intent for the occupied name.
    let worker = fixture.start().await;
    let blocked = ready(&mut worker.status(), |_| true).await;
    assert!(conflict_at(
        &blocked,
        "busy.md",
        ConflictReason::NameCollision
    ));
    assert_binding(&fixture, &source, "source.md").await;
    worker.shutdown().await.unwrap();

    let worker = fixture.start().await;
    let mut status = worker.status();
    let restarted = ready(&mut status, |_| true).await;
    assert_eq!(restarted.cursor, blocked.cursor);
    assert_eq!(disk_id(&busy), Some(source.clone()));
    assert_binding(&fixture, &source, "source.md").await;

    // Saving an unrelated asset must not republish the blocked move.
    #[cfg(target_os = "linux")]
    {
        let temporary = fixture.root.join(".tmp");
        fs::write(&temporary, r#"{"updated":true}"#).unwrap();
        fs::rename(&temporary, fixture.root.join("diagram.canvas")).unwrap();
        assert!(
            tokio::time::timeout(Duration::from_millis(650), status.changed())
                .await
                .is_err()
        );
    }

    let free = fixture.root.join("free.md");
    fs::rename(&busy, &free).unwrap();
    ready(&mut status, |state| {
        state.cursor > restarted.cursor && disk_id(&busy) == Some(owner.clone())
    })
    .await;
    assert_eq!(disk_id(&free), Some(source.clone()));
    assert_binding(&fixture, &source, "free.md").await;
    assert_binding(&fixture, &owner, "busy.md").await;
    worker.shutdown().await.unwrap();
    fixture.runtime.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn markdown_named_directory_does_not_block_independent_trash() {
    let fixture = Fixture::open().await;
    let note = fixture.create("unrelated", 30).await;
    let path = fixture.root.join("unrelated.md");
    let worker = fixture.start().await;
    let mut status = worker.status();
    let initial = ready(&mut status, |_| path.exists()).await;
    let directory = fixture.root.join("Guide.md");
    fs::create_dir(&directory).unwrap();
    let scanned = ready(&mut status, |state| {
        state.work.enumerated_directories > initial.work.enumerated_directories
    })
    .await;
    assert!(scanned.conflicts.is_empty(), "{scanned:?}");
    fs::remove_file(path).unwrap();
    ready(&mut status, |state| state.cursor > scanned.cursor).await;
    assert!(
        fixture
            .store
            .read_vault_note(&context(&fixture.scope), &note)
            .await
            .unwrap()
            .is_none()
    );
    assert!(directory.is_dir());
    worker.shutdown().await.unwrap();
    fixture.runtime.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_directory_replacing_a_published_note_does_not_block_independent_trash() {
    replace_published_note_with_directory(false).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_directory_replacing_a_purged_note_releases_the_handoff_and_allows_trash() {
    replace_published_note_with_directory(true).await;
}

async fn replace_published_note_with_directory(purge: bool) {
    let fixture = Fixture::open().await;
    let guide = fixture.create("Guide", 51).await;
    let other = fixture.create("other", 52).await;
    let path = fixture.root.join("Guide.md");
    let other_path = fixture.root.join("other.md");
    let worker = fixture.start().await;
    ready(&mut worker.status(), |_| {
        path.exists() && other_path.exists()
    })
    .await;
    worker.shutdown().await.unwrap();

    let saved = fixture.root.with_file_name("saved.md");
    fs::rename(&path, &saved).unwrap();
    fs::create_dir(&path).unwrap();
    let asset = path.join("asset.txt");
    fs::write(&asset, "external").unwrap();
    if purge {
        let ctx = context(&fixture.scope);
        fixture
            .store
            .delete_note(
                ctx.clone(),
                Mutation {
                    identity: identity(&fixture.scope, 53),
                    preconditions: Preconditions::default(),
                    input: DeleteNote {
                        note: guide.clone(),
                        disposition: DeleteDisposition::Purge,
                    },
                },
            )
            .await
            .unwrap();
        let binding = fixture.store.vault_binding(&ctx).await.unwrap().unwrap();
        let pending = fixture
            .store
            .vault_handoffs_page(&ctx, &binding, None, 256)
            .await
            .unwrap();
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].old_note, guide);
        let worker = fixture.start().await;
        let mut status = worker.status();
        ready(&mut status, |_| true).await;
        assert_later_trash(&fixture, &mut status, &other).await;
        assert!(
            fixture
                .store
                .vault_handoffs_page(&ctx, &binding, None, 256)
                .await
                .unwrap()
                .is_empty()
        );
        assert_eq!(fs::read_to_string(asset).unwrap(), "external");
        worker.shutdown().await.unwrap();
        fixture.runtime.shutdown().await.unwrap();
        return;
    }
    let worker = fixture.start().await;
    let mut status = worker.status();
    let before = ready(&mut status, |_| true).await;
    assert!(
        before
            .conflicts
            .iter()
            .any(|issue| issue.path == "Guide.md"),
        "{before:?}"
    );
    fs::remove_file(&other_path).unwrap();
    let after = tokio::time::timeout(
        Duration::from_secs(8),
        ready(&mut status, |state| state.cursor > before.cursor),
    )
    .await
    .unwrap_or_else(|_| panic!("the directory held unrelated Trash: {:?}", status.borrow()));
    assert!(
        fixture
            .store
            .read_vault_note(&context(&fixture.scope), &other)
            .await
            .unwrap()
            .is_none()
    );
    assert_binding(&fixture, &guide, "Guide.md").await;
    assert!(
        after.conflicts.iter().any(|issue| issue.path == "Guide.md"),
        "{after:?}"
    );
    assert_eq!(fs::read_to_string(asset).unwrap(), "external");
    fs::rename(&path, fixture.root.with_file_name("assets")).unwrap();
    fs::rename(saved, &path).unwrap();
    ready(&mut status, |state| state.conflicts.is_empty()).await;
    assert_eq!(disk_id(&path), Some(guide));
    worker.shutdown().await.unwrap();
    fixture.runtime.shutdown().await.unwrap();
}

async fn assert_later_trash(
    fixture: &Fixture,
    status: &mut watch::Receiver<VaultStatus>,
    other: &NoteId,
) {
    let path = fixture.root.join("other.md");
    assert_eq!(disk_id(&path).as_ref(), Some(other));
    let before = status.borrow().cursor;
    fs::remove_file(path).unwrap();
    let settled = tokio::time::timeout(
        Duration::from_secs(8),
        ready(status, |state| state.cursor > before),
    )
    .await
    .unwrap_or_else(|_| panic!("independent Trash was blocked: {:?}", status.borrow()));
    assert!(settled.conflicts.is_empty(), "{settled:?}");
    assert!(
        fixture
            .store
            .read_vault_note(&context(&fixture.scope), other)
            .await
            .unwrap()
            .is_none()
    );
}

#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn moving_a_directory_with_a_nonportable_child_resumes_trash() {
    let fixture = Fixture::open().await;
    let other = fixture.create("other", 54).await;
    let group = fixture.root.join("group");
    let trash = fixture.root.join(".trash");
    fs::create_dir(&group).unwrap();
    fs::create_dir(&trash).unwrap();
    fs::write(group.join("aux.md"), "# External\n").unwrap();
    let worker = fixture.start().await;
    let mut status = worker.status();
    let blocked = ready(&mut status, |_| true).await;
    assert!(conflict_at(
        &blocked,
        "group/aux.md",
        ConflictReason::UnsafePath
    ));

    // The watcher sees the parent rename, with no event for aux.md.
    fs::rename(group, trash.join("group")).unwrap();
    let marker = fixture.root.join("marker.md");
    fs::write(&marker, "# Marker\n").unwrap();
    ready(&mut status, |state| {
        state.cursor > blocked.cursor && disk_id(&marker).is_some()
    })
    .await;
    assert_later_trash(&fixture, &mut status, &other).await;
    let saved = trash.join("group/aux.md");
    assert_eq!(fs::read(saved).unwrap(), b"# External\n");
    worker.shutdown().await.unwrap();
    fixture.runtime.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn removing_an_invalid_purge_carrier_releases_the_handoff_and_resumes_trash() {
    let fixture = Fixture::open().await;
    let old = fixture.create("purged", 55).await;
    let other = fixture.create("other", 56).await;
    let path = fixture.root.join("purged.md");
    let worker = fixture.start().await;
    ready(&mut worker.status(), |_| {
        disk_id(&path).as_ref() == Some(&old)
    })
    .await;
    worker.shutdown().await.unwrap();

    fs::write(&path, [0xff, 0x80]).unwrap();
    let ctx = context(&fixture.scope);
    fixture
        .store
        .delete_note(
            ctx.clone(),
            Mutation {
                identity: identity(&fixture.scope, 57),
                preconditions: Preconditions::default(),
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
    let blocked = ready(&mut status, |_| true).await;
    assert!(conflict_at(
        &blocked,
        "purged.md",
        ConflictReason::ClaimedPurgedIdentity
    ));
    assert_eq!(fs::read(&path).unwrap(), [0xff, 0x80]);
    let binding = fixture.store.vault_binding(&ctx).await.unwrap().unwrap();
    let pending = fixture
        .store
        .vault_handoffs_page(&ctx, &binding, None, 256)
        .await
        .unwrap();
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].old_note, old);

    fs::remove_file(path).unwrap();
    tokio::time::timeout(
        Duration::from_secs(8),
        ready(&mut status, |state| state.conflicts.is_empty()),
    )
    .await
    .expect("removing the invalid file should clear the conflict");
    assert_later_trash(&fixture, &mut status, &other).await;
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
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn independent_disk_edit_does_not_rehash_blocked_purges_on_the_next_tick() {
    const PURGES: u8 = 16;
    let fixture = Fixture::open().await;
    let independent = fixture.create("independent", 48).await;
    let path = fixture.root.join("independent.md");
    let mut retired = Vec::new();
    for tag in 1..=PURGES {
        let slug = format!("retired-{tag}");
        let note = fixture.create(&slug, tag).await;
        retired.push((tag, note, fixture.root.join(format!("{slug}.md"))));
    }
    let worker = fixture.start().await;
    ready(&mut worker.status(), |_| true).await;
    worker.shutdown().await.unwrap();

    let ctx = context(&fixture.scope);
    for (tag, note, retired_path) in retired {
        assert_eq!(disk_id(&retired_path).as_ref(), Some(&note));
        fs::write(retired_path, "# Preserved external edit\n").unwrap();
        fixture
            .store
            .delete_note(
                ctx.clone(),
                Mutation {
                    identity: identity(&fixture.scope, tag + PURGES),
                    preconditions: Preconditions::default(),
                    input: DeleteNote {
                        note,
                        disposition: DeleteDisposition::Purge,
                    },
                },
            )
            .await
            .unwrap();
    }
    let worker = fixture.start().await;
    let mut status = worker.status();
    let before = ready(&mut status, |_| true).await;
    assert_eq!(before.conflicts.len(), usize::from(PURGES));
    for issue in &before.conflicts {
        assert_eq!(issue.reason, ConflictReason::ClaimedPurgedIdentity);
    }
    let binding = fixture.store.vault_binding(&ctx).await.unwrap().unwrap();
    let pending = fixture
        .store
        .vault_handoffs_page(&ctx, &binding, None, 256)
        .await
        .unwrap();
    assert_eq!(pending.len(), usize::from(PURGES));

    let original = fs::read_to_string(&path).unwrap();
    let edited = original.replace("Initial words.", "Independent edit.");
    fs::write(&path, edited).unwrap();
    let (accepted, after) = tokio::time::timeout(Duration::from_secs(5), async {
        let accepted = ready(&mut status, |state| state.cursor > before.cursor).await;
        // The next poll sees the new canonical head even after the feed caught up.
        wait_for_quiet(&mut status).await;
        (accepted, status.borrow().clone())
    })
    .await
    .expect("the independent edit and the following poll should settle");
    assert_eq!(after.phase, SyncPhase::Watching);
    assert_eq!(after.conflicts, before.conflicts);
    assert_binding(&fixture, &independent, "independent.md").await;
    let edit_hashes = accepted.work.hashed_files - before.work.hashed_files;
    let total_hashes = after.work.hashed_files - before.work.hashed_files;
    let edit_rows = accepted.work.polled_handoffs - before.work.polled_handoffs;
    let total_rows = after.work.polled_handoffs - before.work.polled_handoffs;
    eprintln!(
        "independent edit with {PURGES} blocked purges: edit={edit_hashes}, after poll={total_hashes}, \
         handoff rows on edit={edit_rows}, after poll={total_rows}"
    );
    assert!(
        total_hashes < u64::from(PURGES),
        "one edit hashed {edit_hashes} files and reached {total_hashes} after the next poll"
    );
    assert_eq!(
        total_rows, 0,
        "one edit reloaded {edit_rows} handoff rows and reached {total_rows} after the next poll"
    );
    worker.shutdown().await.unwrap();
    fixture.runtime.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn move_into_an_occupied_folder_name_is_a_local_recoverable_conflict() {
    let fixture = Fixture::open().await;
    let note = fixture.create("source", 23).await;
    let coexist = fixture.create("coexist", 25).await;
    // Canonical AgentMemory note `taken` occupies the portable `taken.md` physical slot
    // without materializing a file on disk, so a local `taken.md/` directory collides on
    // all filesystems (while `coexist/` alongside `coexist.md` coexists cleanly).
    let sibling = NoteId::from_bytes([24; 16]);
    fixture
        .store
        .create_note(
            context(&fixture.scope),
            Mutation {
                identity: identity(&fixture.scope, 24),
                preconditions: Preconditions::default(),
                input: CreateNote {
                    folder_page: false,
                    note: sibling.clone(),
                    parent: None,
                    slug: "taken".into(),
                    class: DocClass::AgentMemory,
                    carrier: "---\nclass: agent-memory\ntitle: Taken\n---\nbody\n".into(),
                },
            },
        )
        .await
        .unwrap();
    let original = fixture.root.join("source.md");
    let coexist_file = fixture.root.join("coexist.md");
    let worker = fixture.start().await;
    ready(&mut worker.status(), |_| {
        original.exists() && coexist_file.exists()
    })
    .await;
    worker.shutdown().await.unwrap();

    // Folder `coexist/` alongside note `coexist.md` is valid in the portable namespace;
    // folder `taken.md/` alongside canonical note `taken` collides.
    fs::create_dir(fixture.root.join("coexist")).unwrap();
    let companion = fixture.root.join("coexist/inside.md");
    fs::write(&companion, "# Companion\n").unwrap();
    let blocked = fixture.root.join("taken.md/source.md");
    fs::create_dir(fixture.root.join("taken.md")).unwrap();
    fs::rename(original, &blocked).unwrap();
    let worker = fixture.start().await;
    let mut status = worker.status();
    let collision = ready(&mut status, |state| {
        conflict_at(state, "taken.md/source.md", ConflictReason::NameCollision)
            && disk_id(&companion).is_some()
    })
    .await;
    assert_binding(&fixture, &note, "source.md").await;
    assert_eq!(disk_id(&blocked), Some(note.clone()));
    assert_eq!(disk_id(&coexist_file), Some(coexist));
    worker.shutdown().await.unwrap();

    fs::rename(blocked, fixture.root.join("free.md")).unwrap();
    let worker = fixture.start().await;
    let settled = ready(&mut worker.status(), |_| true).await;
    assert!(settled.cursor > collision.cursor);
    assert!(settled.conflicts.is_empty(), "{settled:?}");
    assert_binding(&fixture, &note, "free.md").await;
    worker.shutdown().await.unwrap();
    fixture.runtime.shutdown().await.unwrap();
}

#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn lost_first_move_reply_preserves_the_next_headerless_rename() {
    use std::sync::atomic::Ordering;

    let fixture = Fixture::open().await;
    let first = fixture.create("x", 35).await;
    let second = fixture.create("y", 36).await;
    let a = fixture.root.join("a.md");
    let b = fixture.root.join("b.md");
    let lock = fixture.root.join(".git/index.lock");
    fs::create_dir(fixture.root.join(".git")).unwrap();
    let worker = fixture.start().await;
    let mut status = worker.status();
    let before = ready(&mut status, |_| true).await;

    fs::write(&lock, "").unwrap();
    tokio::time::timeout(
        Duration::from_secs(10),
        status.wait_for(|state| state.phase == SyncPhase::WaitingForGit),
    )
    .await
    .unwrap()
    .unwrap();
    // Both pairs enter the same backlog. The worker processes a.md first.
    fs::rename(fixture.root.join("x.md"), &a).unwrap();
    fs::rename(fixture.root.join("y.md"), &b).unwrap();
    fs::write(&b, "# Start\n\nInitial words.\n").unwrap();
    wait_for_quiet(&mut status).await;
    fixture
        .store
        .writer_faults()
        .unwrap()
        .drop_commit_response_once
        .store(true, Ordering::SeqCst);
    fs::remove_file(lock).unwrap();

    let settled = ready(&mut status, |state| {
        state.work.enumerated_directories > before.work.enumerated_directories
            && disk_id(&b).is_some()
    })
    .await;
    assert!(settled.conflicts.is_empty(), "{settled:?}");
    assert_eq!(disk_id(&a), Some(first.clone()));
    assert_eq!(disk_id(&b), Some(second.clone()));
    assert_binding(&fixture, &first, "a.md").await;
    assert_binding(&fixture, &second, "b.md").await;
    worker.shutdown().await.unwrap();
    fixture.runtime.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn offline_encrypted_move_waits_for_complete_armor() {
    use std::io::Write;

    const ARMOR: &str = include_str!("../../../notarium-syntax/tests/fixtures/age-v1.asc");
    let fixture = Fixture::open().await;
    let source = fixture.root.join("source.md");
    let target = fixture.root.join("moved.md");
    let initial = format!("---\nclass: encrypted-note\n---\n```age\n{ARMOR}```\n");
    fs::write(&source, &initial).unwrap();
    let worker = fixture.start().await;
    let before = ready(&mut worker.status(), |_| disk_id(&source).is_some()).await;
    let note = disk_id(&source).unwrap();
    worker.shutdown().await.unwrap();

    fs::rename(&source, &target).unwrap();
    let full = fs::read_to_string(&target).unwrap();
    let (partial, suffix) = full.split_at(full.find("-----END AGE ENCRYPTED FILE-----").unwrap());
    fs::write(&target, partial).unwrap();
    let worker = fixture.start().await;
    let mut status = worker.status();
    let blocked = ready(&mut status, |_| true).await;
    assert!(conflict_at(
        &blocked,
        "moved.md",
        ConflictReason::InvalidCarrier
    ));
    assert_eq!(blocked.cursor, before.cursor);
    assert_eq!(fs::read_to_string(&target).unwrap(), partial);
    assert_binding(&fixture, &note, "source.md").await;

    fs::OpenOptions::new()
        .append(true)
        .open(&target)
        .unwrap()
        .write_all(suffix.as_bytes())
        .unwrap();
    let settled = tokio::time::timeout(
        Duration::from_secs(8),
        ready(&mut status, |state| state.cursor > before.cursor),
    )
    .await
    .expect("completing the armor must resume the offline move");
    assert!(settled.conflicts.is_empty(), "{settled:?}");
    assert_eq!(settled.cursor.get(), before.cursor.get() + 1);
    assert_binding(&fixture, &note, "moved.md").await;
    assert_eq!(disk_id(&target), Some(note));
    assert_eq!(fs::read_to_string(&target).unwrap(), full);
    assert!(!source.exists());
    worker.shutdown().await.unwrap();
    fixture.runtime.shutdown().await.unwrap();
}

#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn headerless_move_waits_for_a_valid_save_across_restart() {
    check_headerless_move_after_invalid_save(&[0xff, 0xfe]).await;
    check_headerless_move_after_invalid_save(full_header().as_bytes()).await;
}

#[cfg(target_os = "linux")]
async fn check_headerless_move_after_invalid_save(invalid: &[u8]) {
    let fixture = Fixture::open().await;
    let note = fixture.create("source", 39).await;
    let target = fixture.root.join("edited.md");
    let worker = fixture.start().await;
    let mut status = worker.status();
    let before = ready(&mut status, |_| true).await;
    fs::rename(fixture.root.join("source.md"), &target).unwrap();
    fs::write(&target, invalid).unwrap();
    let blocked = ready(&mut status, |state| {
        conflict_at(state, "edited.md", ConflictReason::InvalidCarrier)
    })
    .await;
    assert_eq!(blocked.cursor, before.cursor);
    worker.shutdown().await.unwrap();

    let worker = fixture.start().await;
    let mut status = worker.status();
    let restarted = ready(&mut status, |_| true).await;
    assert_eq!(restarted.cursor, before.cursor);
    assert_eq!(fs::read(&target).unwrap(), invalid);
    assert_binding(&fixture, &note, "source.md").await;
    fs::write(&target, "# Edited\n").unwrap();
    let settled = ready(&mut status, |_| disk_id(&target).is_some()).await;
    assert!(settled.conflicts.is_empty(), "{settled:?}");
    assert_eq!(disk_id(&target), Some(note.clone()));
    assert_binding(&fixture, &note, "edited.md").await;
    let current = fixture
        .store
        .read_vault_note(&context(&fixture.scope), &note)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(current.carrier, "# Edited\n");
    worker.shutdown().await.unwrap();
    fixture.runtime.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn headerless_move_keeps_its_identity_through_a_folder_name_collision() {
    let fixture = Fixture::open().await;
    let note = fixture.create("source", 37).await;
    // Canonical AgentMemory note `taken` occupies the portable `taken.md` physical slot
    // without creating a disk file, avoiding a local case-fold UnsafePath conflict.
    let sibling = NoteId::from_bytes([38; 16]);
    fixture
        .store
        .create_note(
            context(&fixture.scope),
            Mutation {
                identity: identity(&fixture.scope, 38),
                preconditions: Preconditions::default(),
                input: CreateNote {
                    folder_page: false,
                    note: sibling.clone(),
                    parent: None,
                    slug: "taken".into(),
                    class: DocClass::AgentMemory,
                    carrier: "---\nclass: agent-memory\ntitle: Taken\n---\nbody\n".into(),
                },
            },
        )
        .await
        .unwrap();
    fs::create_dir(fixture.root.join("taken.md")).unwrap();
    let blocked = fixture.root.join("taken.md/source.md");
    let free = fixture.root.join("free.md");
    let worker = fixture.start().await;
    let mut status = worker.status();
    ready(&mut status, |_| true).await;

    fs::rename(fixture.root.join("source.md"), &blocked).unwrap();
    fs::write(&blocked, "# Start\n\nInitial words.\n").unwrap();
    let collision = ready(&mut status, |state| {
        conflict_at(state, "taken.md/source.md", ConflictReason::NameCollision)
    })
    .await;
    assert_eq!(disk_id(&blocked), None);
    assert_binding(&fixture, &note, "source.md").await;

    fs::rename(blocked, &free).unwrap();
    let settled = ready(&mut status, |state| {
        state.cursor > collision.cursor && disk_id(&free).is_some()
    })
    .await;
    assert!(settled.conflicts.is_empty(), "{settled:?}");
    assert_eq!(disk_id(&free), Some(note.clone()));
    assert_binding(&fixture, &note, "free.md").await;
    worker.shutdown().await.unwrap();
    fixture.runtime.shutdown().await.unwrap();
}

fn full_header() -> String {
    // The mapping, key, sequence and 8189 values fit the 8192-node
    // field budget, but a newly projected identity would exceed it.
    format!("---\nvalues: [0{}]\n---\nbody\n", ",0".repeat(8188))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unpatchable_edits_keep_the_old_revision_until_the_file_is_repaired() {
    let fixture = Fixture::open().await;
    let note = fixture.create("bound", 25).await;
    let path = fixture.root.join("bound.md");
    let worker = fixture.start().await;
    let mut status = worker.status();
    let before = ready(&mut status, |_| disk_id(&path).as_ref() == Some(&note)).await;
    let full = full_header();
    fs::write(&path, &full).unwrap();
    let blocked = ready(&mut status, |state| {
        conflict_at(state, "bound.md", ConflictReason::InvalidCarrier)
    })
    .await;
    assert_eq!(fs::read_to_string(&path).unwrap(), full);
    let ctx = context(&fixture.scope);
    let head = fixture.store.vault_head(&ctx).await.unwrap();
    fs::write(&path, "# Fixed\n").unwrap();
    let repaired = tokio::time::timeout(
        Duration::from_secs(5),
        ready(&mut status, |state| {
            state.conflicts.is_empty()
                && state.cursor > before.cursor
                && disk_id(&path).as_ref() == Some(&note)
        }),
    )
    .await;
    assert_eq!(head, before.cursor, "an unpublishable edit was committed");
    assert_eq!(blocked.cursor, before.cursor);
    repaired.expect("a valid save must recover without restarting the worker");
    assert_binding(&fixture, &note, "bound.md").await;
    let current = fixture
        .store
        .read_vault_note(&ctx, &note)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(current.carrier, "# Fixed\n");
    worker.shutdown().await.unwrap();
    fixture.runtime.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unpatchable_user_edit_stays_in_place_across_restart() {
    repair_after_restart("# Initial\n", &full_header(), "# Fixed\n").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unpatchable_encrypted_edit_stays_in_place_across_restart() {
    const FIRST: &str = include_str!("../../../notarium-syntax/tests/fixtures/age-v1.asc");
    const SECOND: &str = include_str!("../fixtures/offline-conflict.asc");
    let initial = format!("---\nclass: encrypted-note\n---\n```age\n{FIRST}```\n");
    let fixed = initial.replace(FIRST, SECOND);
    // The class key and value use two of the 8192 nodes, leaving 8187
    // sequence items before projecting the identity exceeds the budget.
    let full = fixed.replace(
        "class: encrypted-note\n",
        &format!("class: encrypted-note\nvalues: [0{}]\n", ",0".repeat(8186)),
    );
    repair_after_restart(&initial, &full, &fixed).await;
}

#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn encrypted_edit_after_a_blocked_identity_write_is_imported_on_restart() {
    use std::os::unix::fs::PermissionsExt;

    const FIRST: &str = include_str!("../../../notarium-syntax/tests/fixtures/age-v1.asc");
    const SECOND: &str = include_str!("../fixtures/offline-conflict.asc");
    let initial = format!("---\nclass: encrypted-note\n---\n```age\n{FIRST}```\n");
    let edited = initial.replace(FIRST, SECOND);
    let fixture = Fixture::open().await;
    let ctx = context(&fixture.scope);
    let directory = fixture.root.join("inbox");
    let relative = "inbox/private.md";
    let target = fixture.root.join(relative);
    fs::create_dir(&directory).unwrap();
    fs::write(&target, &initial).unwrap();
    fs::set_permissions(&directory, fs::Permissions::from_mode(0o555)).unwrap();
    let probe = directory.join(".permission-probe");
    if fs::write(&probe, b"probe").is_ok() {
        eprintln!("Skipping permission test: the process can write to the restricted directory");
        fs::remove_file(probe).unwrap();
        fs::set_permissions(&directory, fs::Permissions::from_mode(0o700)).unwrap();
        fixture.runtime.shutdown().await.unwrap();
        return;
    }

    // Import succeeds, but the worker cannot stage the projected identity.
    let worker = fixture.start().await;
    let blocked = ready(&mut worker.status(), |_| true).await;
    worker.shutdown().await.unwrap();
    fs::set_permissions(&directory, fs::Permissions::from_mode(0o700)).unwrap();
    assert!(conflict_at(&blocked, relative, ConflictReason::UnsafePath));
    assert_eq!(fs::read_to_string(&target).unwrap(), initial);
    let binding = fixture.store.vault_binding(&ctx).await.unwrap().unwrap();
    let prior = fixture
        .store
        .vault_observation_at(&ctx, &binding, relative)
        .await
        .unwrap()
        .unwrap();
    assert_binding(&fixture, &prior.note, relative).await;

    // The disk edit still has the same canonical base as the failed publication.
    fs::write(&target, &edited).unwrap();
    let worker = fixture.start().await;
    let restarted = ready(&mut worker.status(), |_| true).await;
    assert!(restarted.conflicts.is_empty(), "{restarted:?}");
    assert_eq!(restarted.cursor.get(), blocked.cursor.get() + 1);
    assert_binding(&fixture, &prior.note, relative).await;
    let current = fixture
        .store
        .read_vault_note(&ctx, &prior.note)
        .await
        .unwrap()
        .unwrap();
    assert_ne!(current.note.revision, prior.revision);
    assert_eq!(current.carrier, edited);
    assert_eq!(
        fs::read_to_string(&target).unwrap(),
        carrier::materialize(&edited, DocClass::EncryptedNote, &prior.note).unwrap()
    );
    assert_eq!(fs::read_dir(&directory).unwrap().count(), 1);
    worker.shutdown().await.unwrap();
    fixture.runtime.shutdown().await.unwrap();
}

async fn repair_after_restart(initial: &str, full: &str, fixed: &str) {
    let fixture = Fixture::open().await;
    let ctx = context(&fixture.scope);
    let path = fixture.root.join("bound.md");
    fs::write(&path, initial).unwrap();
    let worker = fixture.start().await;
    let mut status = worker.status();
    let before = ready(&mut status, |_| disk_id(&path).is_some()).await;
    let note = disk_id(&path).unwrap();
    let binding = fixture.store.vault_binding(&ctx).await.unwrap().unwrap();
    let original = fixture
        .store
        .vault_observation_for(&ctx, &binding, &note)
        .await
        .unwrap()
        .unwrap();
    let class = carrier::inspect(initial).unwrap().class;
    let normalized = carrier::for_observation(full, initial, class, &note).unwrap();
    assert_eq!(normalized, full);
    assert!(carrier::materialize(full, class, &note).is_err());
    fs::write(&path, full).unwrap();
    ready(&mut status, |state| {
        conflict_at(state, "bound.md", ConflictReason::InvalidCarrier)
    })
    .await;
    worker.shutdown().await.unwrap();

    let worker = fixture.start().await;
    let mut status = worker.status();
    let restarted = ready(&mut status, |_| true).await;
    assert_eq!(restarted.cursor, before.cursor);
    assert_eq!(fixture.store.vault_head(&ctx).await.unwrap(), before.cursor);
    let copy = carrier::conflict_filename("bound", &original.revision).unwrap();
    assert!(!fixture.root.join(copy.as_str()).exists(), "{restarted:?}");
    assert_eq!(fs::read_to_string(&path).unwrap(), full);
    assert!(
        conflict_at(&restarted, "bound.md", ConflictReason::InvalidCarrier),
        "{restarted:?}"
    );
    assert_eq!(
        fixture
            .store
            .vault_observation_for(&ctx, &binding, &note)
            .await
            .unwrap(),
        Some(original)
    );

    fs::write(&path, fixed).unwrap();
    let repaired = ready(&mut status, |state| {
        state.cursor > before.cursor && disk_id(&path).as_ref() == Some(&note)
    })
    .await;
    assert!(repaired.conflicts.is_empty(), "{repaired:?}");
    assert_eq!(repaired.cursor.get(), before.cursor.get() + 1);
    assert_binding(&fixture, &note, "bound.md").await;
    let current = fixture
        .store
        .read_vault_note(&ctx, &note)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(current.carrier, fixed);
    worker.shutdown().await.unwrap();
    fixture.runtime.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unpatchable_imports_do_not_create_bindings_or_block_other_notes() {
    let fixture = Fixture::open().await;
    let opaque = "---\nnull\n---\nbody\n";
    let full = full_header();
    assert!(carrier::for_import(&full, DocClass::UserDoc).is_ok());
    assert!(carrier::materialize(&full, DocClass::UserDoc, &NoteId::from_bytes([25; 16])).is_err());
    fs::write(fixture.root.join("opaque.md"), opaque).unwrap();
    fs::write(fixture.root.join("full.md"), &full).unwrap();
    let valid = fixture.root.join("valid.md");
    fs::write(&valid, "# Valid\n").unwrap();
    let worker = fixture.start().await;
    let state = ready(&mut worker.status(), |_| disk_id(&valid).is_some()).await;
    assert_eq!(state.cursor.get(), 1);
    let ctx = context(&fixture.scope);
    let binding = fixture.store.vault_binding(&ctx).await.unwrap().unwrap();
    for (name, bytes) in [("opaque.md", opaque), ("full.md", full.as_str())] {
        assert!(
            conflict_at(&state, name, ConflictReason::InvalidCarrier),
            "{state:?}"
        );
        assert_eq!(fs::read_to_string(fixture.root.join(name)).unwrap(), bytes);
        assert!(
            fixture
                .store
                .vault_observation_at(&ctx, &binding, name)
                .await
                .unwrap()
                .is_none()
        );
    }
    worker.shutdown().await.unwrap();
    fixture.runtime.shutdown().await.unwrap();
}

#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn releasing_a_pending_withdrawal_publishes_the_new_owner_of_the_same_path() {
    use std::os::unix::fs::PermissionsExt;

    let fixture = Fixture::open().await;
    let ctx = context(&fixture.scope);
    let directory = fixture.root.join("inbox");
    let relative = "inbox/a.md";
    let target = fixture.root.join(relative);
    fs::create_dir(&directory).unwrap();
    fs::write(&target, "# Original\n").unwrap();
    let worker = fixture.start().await;
    let mut status = worker.status();
    ready(&mut status, |_| disk_id(&target).is_some()).await;
    let original = disk_id(&target).unwrap();
    let current = fixture
        .store
        .read_vault_note(&ctx, &original)
        .await
        .unwrap()
        .unwrap();

    fs::set_permissions(&directory, fs::Permissions::from_mode(0o555)).unwrap();
    let probe = directory.join(".permission-probe");
    if fs::write(&probe, b"probe").is_ok() {
        eprintln!("Skipping permission test: the process can write to the restricted directory");
        fs::remove_file(probe).unwrap();
        fs::set_permissions(&directory, fs::Permissions::from_mode(0o700)).unwrap();
        worker.shutdown().await.unwrap();
        fixture.runtime.shutdown().await.unwrap();
        return;
    }
    let trashed = fixture
        .store
        .delete_note(
            ctx.clone(),
            Mutation {
                identity: identity(&fixture.scope, 41),
                preconditions: Preconditions::default(),
                input: DeleteNote {
                    note: original.clone(),
                    disposition: DeleteDisposition::Trash,
                },
            },
        )
        .await
        .unwrap();
    let blocked = ready(&mut status, |state| state.cursor >= trashed.receipt.seq()).await;
    assert!(conflict_at(&blocked, relative, ConflictReason::UnsafePath));

    let replacement = NoteId::from_bytes([42; 16]);
    let created = fixture
        .store
        .create_note(
            ctx,
            Mutation {
                identity: identity(&fixture.scope, 42),
                preconditions: Preconditions::default(),
                input: CreateNote {
                    folder_page: false,
                    note: replacement.clone(),
                    parent: Some(current.parent),
                    slug: current.slug,
                    class: DocClass::UserDoc,
                    carrier: "# Replacement\n".into(),
                },
            },
        )
        .await
        .unwrap();
    ready(&mut status, |state| state.cursor >= created.receipt.seq()).await;
    assert_eq!(disk_id(&target), Some(original));

    // The marker proves the watcher processed the permission change even
    // if it forgot the new owner when it retired the previous publication.
    fs::set_permissions(&directory, fs::Permissions::from_mode(0o700)).unwrap();
    let marker = fixture.root.join("marker.md");
    fs::write(&marker, "# Marker\n").unwrap();
    let settled = ready(&mut status, |_| disk_id(&marker).is_some()).await;
    assert_eq!(disk_id(&target), Some(replacement.clone()), "{settled:?}");
    assert!(settled.conflicts.is_empty(), "{settled:?}");
    assert_binding(&fixture, &replacement, relative).await;
    worker.shutdown().await.unwrap();
    fixture.runtime.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn restart_after_purge_binds_the_new_owner_of_a_reused_path() {
    restart_with_reused_path(DeleteDisposition::Purge, PriorFile::Published).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn restart_after_trash_binds_the_new_owner_when_the_old_file_is_missing() {
    restart_with_reused_path(DeleteDisposition::Trash, PriorFile::Missing).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn restart_after_trash_binds_the_new_owner_when_the_old_file_remains() {
    restart_with_reused_path(DeleteDisposition::Trash, PriorFile::Published).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn restart_after_trash_publishes_the_successor_when_a_directory_is_removed() {
    restart_with_reused_path(DeleteDisposition::Trash, PriorFile::Directory).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn restart_after_trash_resumes_once_the_user_moves_their_edited_file_aside() {
    for offline in [false, true] {
        restart_with_reused_path(DeleteDisposition::Trash, PriorFile::Edited { offline }).await;
    }
}

#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn moving_the_edited_parent_releases_the_successor_without_a_full_scan() {
    let fixture = Fixture::open().await;
    let relative = "before/inbox.md";
    let target = fixture.root.join(relative);
    let source = fixture.root.join("before");
    let moved = fixture.root.join("after");
    let saved = moved.join("inbox.md");
    fs::create_dir_all(fixture.root.join("unrelated/nested/tree")).unwrap();
    fs::create_dir(fixture.root.join(".git")).unwrap();
    let create = async |tag: u8| {
        let note = NoteId::from_bytes([tag; 16]);
        fixture
            .store
            .create_note_at(
                context(&fixture.scope),
                Mutation {
                    identity: identity(&fixture.scope, tag),
                    preconditions: Preconditions::default(),
                    input: CreateNoteAt {
                        note: note.clone(),
                        destination: NoteDestination::EnsureSuffix {
                            base: None,
                            suffix: "before".into(),
                        },
                        slug: "inbox".into(),
                        class: DocClass::UserDoc,
                        carrier: "# Canonical\n".into(),
                        folder_page: false,
                    },
                },
            )
            .await
            .unwrap();
        note
    };
    let original = create(51).await;
    let worker = fixture.start().await;
    ready(&mut worker.status(), |_| {
        disk_id(&target).as_ref() == Some(&original)
    })
    .await;
    worker.shutdown().await.unwrap();

    let manual = "# My external changes\n";
    fs::write(&target, manual).unwrap();
    fixture
        .store
        .delete_note(
            context(&fixture.scope),
            Mutation {
                identity: identity(&fixture.scope, 52),
                preconditions: Preconditions::default(),
                input: DeleteNote {
                    note: original.clone(),
                    disposition: DeleteDisposition::Trash,
                },
            },
        )
        .await
        .unwrap();
    let successor = create(53).await;
    let worker = fixture.start().await;
    let mut status = worker.status();
    let blocked = ready(&mut status, |_| true).await;
    assert!(
        conflict_at(&blocked, relative, ConflictReason::ChangedWhilePublishing),
        "{blocked:?}"
    );
    assert_eq!(fs::read_to_string(&target).unwrap(), manual);

    // Only the parent moves. No event names the former owner's file.
    let lock = fixture.root.join(".git/index.lock");
    fs::write(&lock, "").unwrap();
    tokio::time::timeout(
        Duration::from_secs(10),
        status.wait_for(|state| state.phase == SyncPhase::WaitingForGit),
    )
    .await
    .unwrap()
    .unwrap();
    fs::rename(&source, &moved).unwrap();
    fs::create_dir(&source).unwrap();
    fs::remove_file(lock).unwrap();

    let settled = tokio::time::timeout(
        Duration::from_secs(8),
        ready(&mut status, |_| {
            disk_id(&saved).is_some() && disk_id(&target).as_ref() == Some(&successor)
        }),
    )
    .await
    .expect("moving the edited directory must release its previous path");
    assert!(settled.conflicts.is_empty(), "{settled:?}");
    assert!(settled.work.enumerated_directories <= blocked.work.enumerated_directories + 3);
    let independent = disk_id(&saved).unwrap();
    assert_ne!(independent, original);
    assert_ne!(independent, successor);
    assert!(fs::read_to_string(&saved).unwrap().ends_with(manual));
    assert_binding(&fixture, &independent, "after/inbox.md").await;
    assert_binding(&fixture, &successor, relative).await;
    worker.shutdown().await.unwrap();
    fixture.runtime.shutdown().await.unwrap();
}

enum PriorFile {
    Published,
    Missing,
    Directory,
    Edited { offline: bool },
}

async fn restart_with_reused_path(disposition: DeleteDisposition, prior: PriorFile) {
    for slug in ["inbox", "Inbox"] {
        let fixture = Fixture::open().await;
        let ctx = context(&fixture.scope);
        let original = fixture.create("inbox", 43).await;
        let path = fixture.root.join("inbox.md");
        let worker = fixture.start().await;
        ready(&mut worker.status(), |_| {
            disk_id(&path).as_ref() == Some(&original)
        })
        .await;
        worker.shutdown().await.unwrap();

        // Both commands commit before the worker can retire the old path.
        let manual = "# My external changes\n";
        match prior {
            PriorFile::Missing => fs::remove_file(&path).unwrap(),
            PriorFile::Directory => {
                fs::remove_file(&path).unwrap();
                fs::create_dir(&path).unwrap();
            }
            PriorFile::Edited { .. } => fs::write(&path, manual).unwrap(),
            PriorFile::Published => {}
        }
        fixture
            .store
            .delete_note(
                ctx.clone(),
                Mutation {
                    identity: identity(&fixture.scope, 44),
                    preconditions: Preconditions::default(),
                    input: DeleteNote {
                        note: original.clone(),
                        disposition,
                    },
                },
            )
            .await
            .unwrap();
        let replacement = fixture.create(slug, 45).await;
        let binding = fixture.store.vault_binding(&ctx).await.unwrap().unwrap();
        let handoffs = fixture
            .store
            .vault_handoffs_page(&ctx, &binding, None, 256)
            .await
            .unwrap();
        if disposition == DeleteDisposition::Purge {
            assert_eq!(handoffs.len(), 1);
            assert_eq!(handoffs[0].old_note, original);
            assert!(handoffs[0].new_note.is_none());
        } else {
            assert!(handoffs.is_empty());
        }

        let relative = format!("{slug}.md");
        let target = fixture.root.join(&relative);
        let worker = fixture.start().await;
        if matches!(prior, PriorFile::Directory) {
            let blocked = ready(&mut worker.status(), |_| true).await;
            assert!(path.is_dir());
            assert!(!blocked.conflicts.is_empty(), "{blocked:?}");
            fs::remove_dir(&path).unwrap();
            tokio::time::timeout(
                Duration::from_secs(8),
                ready(&mut worker.status(), |state| {
                    state.conflicts.is_empty() && disk_id(&target).as_ref() == Some(&replacement)
                }),
            )
            .await
            .expect("removing the directory should release the previous owner's path");
        }
        let worker = if let PriorFile::Edited { offline } = prior {
            let blocked = ready(&mut worker.status(), |_| true).await;
            assert!(
                conflict_at(&blocked, "inbox.md", ConflictReason::ChangedWhilePublishing),
                "{blocked:?}"
            );
            assert_eq!(fs::read_to_string(&path).unwrap(), manual);
            let saved = fixture.root.with_file_name("manual.md");
            let worker = if offline {
                worker.shutdown().await.unwrap();
                fs::rename(&path, &saved).unwrap();
                fixture.start().await
            } else {
                fs::rename(&path, &saved).unwrap();
                worker
            };
            tokio::time::timeout(
                Duration::from_secs(8),
                ready(&mut worker.status(), |state| {
                    state.conflicts.is_empty() && disk_id(&target).as_ref() == Some(&replacement)
                }),
            )
            .await
            .expect("freeing the edited file should allow its successor to publish");
            assert_eq!(fs::read_to_string(&saved).unwrap(), manual);
            worker
        } else {
            worker
        };
        let mut status = worker.status();
        let seeded = ready(&mut status, |_| true).await;
        assert!(seeded.conflicts.is_empty(), "{seeded:?}");
        assert_eq!(disk_id(&target).as_ref(), Some(&replacement));
        assert_binding(&fixture, &replacement, &relative).await;
        assert!(
            fixture
                .store
                .vault_handoffs_page(&ctx, &binding, None, 256)
                .await
                .unwrap()
                .is_empty()
        );

        let text = fs::read_to_string(&target).unwrap();
        fs::write(&target, text.replace("Initial words.", "After reuse.")).unwrap();
        let edited = ready(&mut status, |state| state.cursor > seeded.cursor).await;
        assert!(edited.conflicts.is_empty(), "{edited:?}");
        let current = fixture
            .store
            .read_vault_note(&ctx, &replacement)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(current.carrier, "# Start\n\nAfter reuse.\n");
        assert_binding(&fixture, &replacement, &relative).await;
        worker.shutdown().await.unwrap();
        fixture.runtime.shutdown().await.unwrap();
    }
}

#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn freeing_a_case_alias_retries_a_blocked_note() {
    let fixture = Fixture::open().await;
    let note = fixture.create("busy", 40).await;
    let target = fixture.root.join("busy.md");
    let blocker = fixture.root.join("BUSY.md");
    let external = "---\nclass: skill\n---\n# External\n";
    fs::write(&blocker, external).unwrap();
    let worker = fixture.start().await;
    let mut status = worker.status();
    let blocked = ready(&mut status, |_| true).await;
    assert!(!blocked.conflicts.is_empty());
    assert_eq!(fs::read_to_string(&blocker).unwrap(), external);
    fs::remove_file(&blocker).unwrap();
    let marker = fixture.root.join("marker.md");
    fs::write(&marker, "# Marker\n").unwrap();
    let settled = ready(&mut status, |_| disk_id(&marker).is_some()).await;
    assert!(settled.conflicts.is_empty(), "{settled:?}");
    assert_eq!(disk_id(&target), Some(note.clone()));
    assert_binding(&fixture, &note, "busy.md").await;
    worker.shutdown().await.unwrap();
    fixture.runtime.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn freeing_an_occupied_path_retries_publication_without_a_new_revision() {
    let fixture = Fixture::open().await;
    let note = fixture.create("busy", 26).await;
    let target = fixture.root.join("busy.md");
    let external = "---\nclass: skill\n---\n# External\n";
    fs::write(&target, external).unwrap();
    let worker = fixture.start().await;
    let mut status = worker.status();
    let blocked = ready(&mut status, |state| {
        conflict_at(state, "busy.md", ConflictReason::NameCollision)
    })
    .await;
    assert_eq!(fs::read_to_string(&target).unwrap(), external);
    // A second invalid save still leaves the same pending publication.
    fs::write(&target, "---\nclass: profile\n---\n# Changed\n").unwrap();
    ready(&mut status, |state| {
        state.work.parsed_carriers > blocked.work.parsed_carriers
    })
    .await;
    fs::remove_file(&target).unwrap();
    let settled = ready(&mut status, |state| {
        state.conflicts.is_empty() && disk_id(&target) == Some(note.clone())
    })
    .await;
    assert_eq!(settled.cursor, blocked.cursor);
    assert_binding(&fixture, &note, "busy.md").await;
    worker.shutdown().await.unwrap();
    fixture.runtime.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn returning_a_diverged_move_to_its_original_name_publishes_the_new_body() {
    let fixture = Fixture::open().await;
    let note = fixture.create("original", 31).await;
    let original = fixture.root.join("original.md");
    let moved = fixture.root.join("moved.md");
    let worker = fixture.start().await;
    ready(&mut worker.status(), |_| {
        disk_id(&original).as_ref() == Some(&note)
    })
    .await;
    worker.shutdown().await.unwrap();

    fs::rename(&original, &moved).unwrap();
    let body = "# Changed in canonical\n";
    let through = replace_canonical_body(&fixture, &note, body).await;
    let worker = fixture.start().await;
    let mut status = worker.status();
    let blocked = ready(&mut status, |_| true).await;
    assert!(
        conflict_at(&blocked, "moved.md", ConflictReason::CanonicalDiverged),
        "{blocked:?}"
    );

    fs::rename(&moved, &original).unwrap();
    let settled = ready(&mut status, |state| state.conflicts.is_empty()).await;
    assert_eq!(settled.cursor, through);
    assert_eq!(
        fs::read_to_string(&original).unwrap(),
        carrier::materialize(body, DocClass::UserDoc, &note).unwrap()
    );
    assert_binding(&fixture, &note, "original.md").await;
    worker.shutdown().await.unwrap();
    fixture.runtime.shutdown().await.unwrap();
}

async fn replace_canonical_body(fixture: &Fixture, note: &NoteId, body: &str) -> SpaceSeq {
    use notarium_core::ports::{ExternalObservation, ExternalObservationResult, ObservedContent};

    let ctx = context(&fixture.scope);
    let current = fixture
        .store
        .read_vault_note(&ctx, note)
        .await
        .unwrap()
        .unwrap();
    let result = fixture
        .store
        .accept_external_observation(
            ctx,
            Mutation {
                identity: identity(&fixture.scope, 32),
                preconditions: Preconditions::default(),
                input: ExternalObservation {
                    note: note.clone(),
                    base_revision: current.note.revision,
                    observed_digest: notarium_syntax::content_digest(body),
                    disk_identity: ContentDigest::from_bytes([32; 32]),
                    content: ObservedContent::Carrier(body.into()),
                },
            },
        )
        .await
        .unwrap();
    let ExternalObservationResult::Committed(updated) = result else {
        panic!("expected the newer canonical revision");
    };
    updated.receipt.seq()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn atomic_save_of_the_unchanged_base_allows_a_new_canonical_body() {
    let fixture = Fixture::open().await;
    let note = fixture.create("base", 31).await;
    let path = fixture.root.join("base.md");
    let worker = fixture.start().await;
    ready(&mut worker.status(), |_| path.exists()).await;
    worker.shutdown().await.unwrap();

    // Replace the inode without changing any bytes of the published base.
    let replacement = path.with_extension("tmp");
    fs::copy(&path, &replacement).unwrap();
    fs::rename(replacement, &path).unwrap();
    let body = "# Canonical edit\n";
    let through = replace_canonical_body(&fixture, &note, body).await;
    let worker = fixture.start().await;
    let settled = ready(&mut worker.status(), |_| true).await;
    assert!(settled.conflicts.is_empty(), "{settled:?}");
    assert_eq!(settled.cursor, through);
    assert_eq!(
        fs::read_to_string(&path).unwrap(),
        carrier::materialize(body, DocClass::UserDoc, &note).unwrap()
    );
    assert_binding(&fixture, &note, "base.md").await;
    worker.shutdown().await.unwrap();
    fixture.runtime.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn freeing_an_occupied_path_publishes_the_superseding_revision() {
    let fixture = Fixture::open().await;
    let note = fixture.create("busy", 31).await;
    let target = fixture.root.join("busy.md");
    let external = "---\nclass: skill\n---\n# External\n";
    fs::write(&target, external).unwrap();
    let worker = fixture.start().await;
    let mut status = worker.status();
    ready(&mut status, |state| {
        conflict_at(state, "busy.md", ConflictReason::NameCollision)
    })
    .await;
    let body = "# Updated while occupied\n";
    let through = replace_canonical_body(&fixture, &note, body).await;
    let blocked = ready(&mut status, |state| state.cursor >= through).await;
    assert!(conflict_at(
        &blocked,
        "busy.md",
        ConflictReason::NameCollision
    ));
    assert_eq!(fs::read_to_string(&target).unwrap(), external);
    fs::remove_file(&target).unwrap();
    let settled = ready(&mut status, |state| {
        state.conflicts.is_empty() && disk_id(&target) == Some(note.clone())
    })
    .await;
    assert_eq!(settled.cursor, blocked.cursor);
    assert!(fs::read_to_string(&target).unwrap().ends_with(body));
    assert_binding(&fixture, &note, "busy.md").await;
    worker.shutdown().await.unwrap();
    fixture.runtime.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn folder_rename_releases_a_blocked_publication_live_and_on_restart() {
    check_blocked_publication_after_folder_rename("filed").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hiding_a_folder_releases_a_blocked_publication_live_and_on_restart() {
    check_blocked_publication_after_folder_rename(".filed").await;
}

async fn rename_folder(fixture: &Fixture, folder: FolderId, name: &str) {
    fixture
        .store
        .rename_folder(
            context(&fixture.scope),
            Mutation {
                identity: identity(&fixture.scope, 34),
                preconditions: Preconditions::default(),
                input: RenameFolder {
                    folder,
                    name: name.into(),
                },
            },
        )
        .await
        .unwrap();
}

#[derive(Clone, Copy)]
enum RenameBlocker {
    TargetDirectory,
    ParentFile,
}

async fn block_folder_rename(
    fixture: &Fixture,
    blocker: RenameBlocker,
) -> (VaultSupervisor, NoteId, VaultStatus) {
    let source = fixture.root.join("inbox/first.md");
    fs::create_dir(fixture.root.join("inbox")).unwrap();
    fs::write(&source, "# Original\n").unwrap();
    let reason = match blocker {
        RenameBlocker::TargetDirectory => {
            fs::create_dir_all(fixture.root.join("filed/first.md")).unwrap();
            ConflictReason::NameCollision
        }
        RenameBlocker::ParentFile => {
            fs::write(fixture.root.join("filed"), "External file").unwrap();
            ConflictReason::UnsafePath
        }
    };
    let worker = fixture.start().await;
    let mut status = worker.status();
    ready(&mut status, |_| disk_id(&source).is_some()).await;
    let note = disk_id(&source).unwrap();
    let original = fixture
        .store
        .read_vault_note(&context(&fixture.scope), &note)
        .await
        .unwrap()
        .unwrap();
    rename_folder(fixture, original.parent, "filed").await;
    let blocked = ready(&mut status, |state| {
        conflict_at(state, "filed/first.md", reason)
    })
    .await;
    assert_binding(fixture, &note, "inbox/first.md").await;
    (worker, note, blocked)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn blocked_folder_rename_keeps_a_source_edit_live_and_on_restart() {
    check_blocked_folder_edit(RenameBlocker::TargetDirectory).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn freeing_a_blocked_parent_retries_the_source_edit_after_a_folder_rename() {
    check_blocked_folder_edit(RenameBlocker::ParentFile).await;
}

async fn check_blocked_folder_edit(blocker: RenameBlocker) {
    for restart in [false, true] {
        let fixture = Fixture::open().await;
        let ctx = context(&fixture.scope);
        let source = fixture.root.join("inbox/first.md");
        let target = fixture.root.join("filed/first.md");
        let (worker, note, blocked) = block_folder_rename(&fixture, blocker).await;
        let mut status = worker.status();

        // The folder changed, but the edit still has the published note as its base.
        let body = "# Edited while blocked\n";
        let edited = carrier::materialize(body, DocClass::UserDoc, &note).unwrap();
        let worker = if restart {
            worker.shutdown().await.unwrap();
            None
        } else {
            Some(worker)
        };
        fs::write(&source, &edited).unwrap();
        if !restart {
            ready(&mut status, |state| {
                state.work.parsed_carriers > blocked.work.parsed_carriers
            })
            .await;
        }
        match blocker {
            RenameBlocker::TargetDirectory => fs::remove_dir(&target).unwrap(),
            RenameBlocker::ParentFile => fs::remove_file(fixture.root.join("filed")).unwrap(),
        }
        let worker = match worker {
            Some(worker) => worker,
            None => fixture.start().await,
        };
        let mut status = worker.status();
        let settled = tokio::time::timeout(
            Duration::from_secs(8),
            ready(&mut status, |state| {
                state.conflicts.is_empty() && target.is_file() && !source.exists()
            }),
        )
        .await
        .unwrap_or_else(|_| panic!("folder move stalled: {:?}", status.borrow()));
        assert_eq!(settled.cursor.get(), blocked.cursor.get() + 1);
        assert_eq!(fs::read_to_string(&target).unwrap(), edited);
        assert_binding(&fixture, &note, "filed/first.md").await;
        let current = fixture
            .store
            .read_vault_note(&ctx, &note)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(current.carrier, body);
        worker.shutdown().await.unwrap();
        fixture.runtime.shutdown().await.unwrap();
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn deleting_the_source_during_a_blocked_folder_rename_trashes_the_note() {
    use notarium_core::{
        ports::{ChangeKind, ChangeRead, ChangeReadResult, EntityId, PageLimit},
        receipt::ChangeCursor,
    };

    let fixture = Fixture::open().await;
    let source = fixture.root.join("inbox/first.md");
    let target = fixture.root.join("filed/first.md");
    let (worker, note, blocked) =
        block_folder_rename(&fixture, RenameBlocker::TargetDirectory).await;
    let mut status = worker.status();
    wait_for_quiet(&mut status).await;
    // Let the watcher process the missing source in its own window.
    let checks = status.borrow().work.path_checks;
    fs::remove_file(&source).unwrap();
    ready(&mut status, |state| state.work.path_checks > checks).await;
    fs::remove_dir(&target).unwrap();
    wait_for_quiet(&mut status).await;
    let settled = status.borrow().clone();
    assert!(settled.conflicts.is_empty(), "{settled:?}");
    assert!(!source.exists() && !target.exists());
    assert_eq!(settled.cursor.get(), blocked.cursor.get() + 1);

    let ctx = context(&fixture.scope);
    let log = ChangeRead::Log {
        after: ChangeCursor {
            scope: fixture.scope.clone(),
            after: blocked.cursor,
        },
        through: settled.cursor,
        limit: PageLimit::new(1).unwrap(),
    };
    let changes = fixture.store.read_changes(ctx.clone(), log).await.unwrap();
    let ChangeReadResult::Log(page) = changes else {
        panic!("expected the Trash event");
    };
    assert_eq!(page.changes.len(), 1);
    assert_eq!(page.changes[0].kind, ChangeKind::Trash);
    assert_eq!(page.changes[0].entity, EntityId::Note(note.clone()));
    let binding = fixture.store.vault_binding(&ctx).await.unwrap().unwrap();
    assert!(
        fixture
            .store
            .vault_observation_for(&ctx, &binding, &note)
            .await
            .unwrap()
            .is_none()
    );
    worker.shutdown().await.unwrap();
    fixture.runtime.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn deleting_the_source_imports_an_independent_file_at_the_blocked_target() {
    let fixture = Fixture::open().await;
    let source = fixture.root.join("inbox/first.md");
    let target = fixture.root.join("filed/first.md");
    let (worker, original, blocked) =
        block_folder_rename(&fixture, RenameBlocker::TargetDirectory).await;
    let mut status = worker.status();
    wait_for_quiet(&mut status).await;

    // Consume the independent file's only notification while the rename owns the name.
    let parsed = status.borrow().work.parsed_carriers;
    let body = "# Independent\n";
    fs::remove_dir(&target).unwrap();
    fs::write(&target, body).unwrap();
    ready(&mut status, |state| state.work.parsed_carriers > parsed).await;
    wait_for_quiet(&mut status).await;
    assert_eq!(fs::read_to_string(&target).unwrap(), body);
    assert_eq!(status.borrow().cursor, blocked.cursor);

    fs::remove_file(&source).unwrap();
    ready(&mut status, |state| state.cursor > blocked.cursor).await;
    wait_for_quiet(&mut status).await;
    let settled = status.borrow().clone();
    assert!(settled.conflicts.is_empty(), "{settled:?}");
    let imported = disk_id(&target).expect("the released target was not imported");
    assert_ne!(imported, original);
    assert_binding(&fixture, &imported, "filed/first.md").await;
    let ctx = context(&fixture.scope);
    let current = fixture
        .store
        .read_vault_note(&ctx, &imported)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(current.carrier, body);
    assert!(
        fixture
            .store
            .read_vault_note(&ctx, &original)
            .await
            .unwrap()
            .is_none()
    );
    assert!(!source.exists());
    worker.shutdown().await.unwrap();
    fixture.runtime.shutdown().await.unwrap();
}

async fn check_blocked_publication_after_folder_rename(folder: &str) {
    for restart in [false, true] {
        let fixture = Fixture::open().await;
        let ctx = context(&fixture.scope);
        let note = NoteId::from_bytes([33; 16]);
        let original = fixture
            .store
            .create_note_at(
                ctx.clone(),
                Mutation {
                    identity: identity(&fixture.scope, 33),
                    preconditions: Preconditions::default(),
                    input: CreateNoteAt {
                        note: note.clone(),
                        destination: NoteDestination::EnsureSuffix {
                            base: None,
                            suffix: "inbox".into(),
                        },
                        slug: "first".into(),
                        class: DocClass::UserDoc,
                        carrier: "# Original\n".into(),
                        folder_page: false,
                    },
                },
            )
            .await
            .unwrap();
        let relative = "inbox/first.md";
        let occupied = fixture.root.join(relative);
        let destination = format!("{folder}/first.md");
        let filed = fixture.root.join(&destination);
        fs::create_dir(fixture.root.join("inbox")).unwrap();
        fs::write(&occupied, "---\nclass: skill\n---\n# External\n").unwrap();
        let worker = fixture.start().await;
        let mut status = worker.status();
        let blocked = ready(&mut status, |state| {
            conflict_at(state, relative, ConflictReason::NameCollision)
        })
        .await;

        // Consume the edit while the original publication still owns its
        // pending name. No later disk event will request a second import.
        let body = "# Independent\n";
        fs::write(&occupied, body).unwrap();
        ready(&mut status, |state| {
            state.work.parsed_carriers > blocked.work.parsed_carriers
        })
        .await;
        assert_eq!(disk_id(&occupied), None);
        let worker = if restart {
            worker.shutdown().await.unwrap();
            None
        } else {
            Some(worker)
        };
        rename_folder(&fixture, original.value.parent, folder).await;
        let worker = match worker {
            Some(worker) => worker,
            None => fixture.start().await,
        };
        let mut status = worker.status();
        let settled = tokio::time::timeout(
            Duration::from_secs(5),
            ready(&mut status, |_| {
                disk_id(&occupied).is_some()
                    && (folder.starts_with('.') || disk_id(&filed).as_ref() == Some(&note))
            }),
        )
        .await
        .unwrap_or_else(|_| panic!("the old path stayed blocked: {:?}", status.borrow()));
        if folder.starts_with('.') {
            assert!(!filed.exists());
            assert_eq!(settled.conflicts.len(), 1, "{settled:?}");
            assert!(
                conflict_at(&settled, &destination, ConflictReason::UnsafePath),
                "{settled:?}"
            );
        } else {
            assert!(settled.conflicts.is_empty(), "{settled:?}");
            assert_eq!(disk_id(&filed).as_ref(), Some(&note));
            assert_binding(&fixture, &note, &destination).await;
        }
        let independent = disk_id(&occupied).unwrap();
        assert_ne!(independent, note);
        assert_binding(&fixture, &independent, relative).await;
        let current = fixture
            .store
            .read_vault_note(&ctx, &note)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(current.note.revision, original.value.revision);
        assert!(fs::read_to_string(&occupied).unwrap().ends_with(body));
        worker.shutdown().await.unwrap();
        fixture.runtime.shutdown().await.unwrap();
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reversing_offline_renames_clears_the_occupied_path_conflict() {
    let fixture = Fixture::open().await;
    let first = fixture.create("a", 71).await;
    let second = fixture.create("b", 72).await;
    let a = fixture.root.join("a.md");
    let b = fixture.root.join("b.md");
    let worker = fixture.start().await;
    ready(&mut worker.status(), |_| true).await;
    assert_binding(&fixture, &first, "a.md").await;
    assert_binding(&fixture, &second, "b.md").await;
    worker.shutdown().await.unwrap();

    fixture.rename(&first, ".draft", 73).await;
    let through = fixture.rename(&second, "a", 74).await;
    let worker = fixture.start().await;
    let mut status = worker.status();
    let blocked = ready(&mut status, |state| state.cursor >= through).await;
    assert!(
        conflict_at(&blocked, "a.md", ConflictReason::NameCollision),
        "{blocked:?}"
    );
    assert_eq!(disk_id(&a).as_ref(), Some(&first));
    assert_eq!(disk_id(&b).as_ref(), Some(&second));

    fixture.rename(&second, "b", 75).await;
    let through = fixture.rename(&first, "a", 76).await;
    let settled = tokio::time::timeout(
        Duration::from_secs(5),
        ready(&mut status, |state| {
            state.cursor >= through && state.conflicts.is_empty()
        }),
    )
    .await
    .unwrap_or_else(|_| panic!("the collision outlived the renames: {:?}", status.borrow()));
    assert_eq!(settled.cursor, through);
    assert_eq!(disk_id(&a).as_ref(), Some(&first));
    assert_eq!(disk_id(&b).as_ref(), Some(&second));
    assert_binding(&fixture, &first, "a.md").await;
    assert_binding(&fixture, &second, "b.md").await;
    worker.shutdown().await.unwrap();
    fixture.runtime.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn renaming_a_hidden_note_clears_the_path_conflict_across_restart() {
    let fixture = Fixture::open().await;
    let note = fixture.create(".draft", 61).await;
    let hidden = fixture.root.join(".draft.md");
    let visible = fixture.root.join("draft.md");
    let worker = fixture.start().await;
    let initial = ready(&mut worker.status(), |_| true).await;
    assert!(
        conflict_at(&initial, ".draft.md", ConflictReason::UnsafePath),
        "{initial:?}"
    );
    assert!(!hidden.exists());
    worker.shutdown().await.unwrap();

    let worker = fixture.start().await;
    let mut status = worker.status();
    let blocked = ready(&mut status, |_| true).await;
    assert!(
        conflict_at(&blocked, ".draft.md", ConflictReason::UnsafePath),
        "{blocked:?}"
    );
    assert!(!hidden.exists() && !visible.exists());

    let through = fixture.rename(&note, "draft", 62).await;
    let published = ready(&mut status, |state| state.cursor >= through).await;
    assert!(published.conflicts.is_empty(), "{published:?}");
    assert_eq!(disk_id(&visible).as_ref(), Some(&note));
    assert_binding(&fixture, &note, "draft.md").await;
    worker.shutdown().await.unwrap();

    let worker = fixture.start().await;
    let restarted = ready(&mut worker.status(), |_| true).await;
    assert!(restarted.conflicts.is_empty(), "{restarted:?}");
    assert!(!hidden.exists());
    assert_eq!(disk_id(&visible).as_ref(), Some(&note));
    assert_binding(&fixture, &note, "draft.md").await;
    worker.shutdown().await.unwrap();
    fixture.runtime.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reverting_invalid_bytes_in_place_clears_the_diagnostic_across_restart() {
    repair_invalid_note(false).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn moving_a_repaired_note_offline_clears_the_old_diagnostic_on_restart() {
    repair_invalid_note(true).await;
}

async fn repair_invalid_note(move_offline: bool) {
    let fixture = Fixture::open().await;
    let note = fixture.create("restore", 27).await;
    let path = fixture.root.join("restore.md");
    let worker = fixture.start().await;
    let before = ready(&mut worker.status(), |_| {
        disk_id(&path) == Some(note.clone())
    })
    .await;
    let original = fs::read(&path).unwrap();
    worker.shutdown().await.unwrap();

    fs::write(&path, [0xff, 0xfe]).unwrap();
    let worker = fixture.start().await;
    let mut status = worker.status();
    let invalid = ready(&mut status, |_| true).await;
    assert!(
        conflict_at(&invalid, "restore.md", ConflictReason::InvalidCarrier),
        "{invalid:?}"
    );
    assert_eq!(fs::read(&path).unwrap(), [0xff, 0xfe]);
    let relative = if move_offline {
        worker.shutdown().await.unwrap();
        fs::write(&path, original).unwrap();
        fs::rename(&path, fixture.root.join("fixed.md")).unwrap();
        "fixed.md"
    } else {
        fs::write(&path, original).unwrap();
        let settled = ready(&mut status, |state| state.conflicts.is_empty()).await;
        assert_eq!(settled.cursor, before.cursor);
        worker.shutdown().await.unwrap();
        "restore.md"
    };

    let worker = fixture.start().await;
    let restarted = ready(&mut worker.status(), |_| true).await;
    assert!(restarted.conflicts.is_empty(), "{restarted:?}");
    assert_eq!(disk_id(&fixture.root.join(relative)).as_ref(), Some(&note));
    assert_binding(&fixture, &note, relative).await;
    if move_offline {
        assert!(!path.exists());
    }
    worker.shutdown().await.unwrap();
    fixture.runtime.shutdown().await.unwrap();
}

#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn offline_deletion_releases_a_folder_name_for_a_move_and_an_import() {
    let fixture = Fixture::open().await;
    // Different case spelling (`Taken.md` removed offline, `taken.md/` created) lets
    // Vault verify exact-path absence and Trash `Taken` instead of treating an exact-spelling
    // directory replacement as `directory_in_place_of_note` UnsafePath.
    let sibling = fixture.create("Taken", 46).await;
    let source = fixture.create("source", 47).await;
    let occupied = fixture.root.join("Taken.md");
    let original = fixture.root.join("source.md");
    let worker = fixture.start().await;
    let before = ready(&mut worker.status(), |_| {
        disk_id(&occupied).as_ref() == Some(&sibling)
            && disk_id(&original).as_ref() == Some(&source)
    })
    .await;
    worker.shutdown().await.unwrap();

    // Both destinations need the portable `taken.md` name released by Trash in this same inventory.
    fs::remove_file(&occupied).unwrap();
    let folder = fixture.root.join("taken.md");
    fs::create_dir(&folder).unwrap();
    let moved = folder.join("source.md");
    let added = folder.join("new.md");
    fs::rename(&original, &moved).unwrap();
    fs::write(&added, "# New\n").unwrap();

    let worker = fixture.start().await;
    let mut status = worker.status();
    tokio::time::timeout(
        Duration::from_secs(10),
        ready(&mut status, |state| {
            state.cursor > before.cursor && state.conflicts.is_empty() && disk_id(&added).is_some()
        }),
    )
    .await
    .expect("the released name must be retried without another disk event");
    assert!(folder.is_dir() && !occupied.exists() && !original.exists());
    assert!(
        fixture
            .store
            .read_vault_note(&context(&fixture.scope), &sibling)
            .await
            .unwrap()
            .is_none()
    );
    assert_eq!(disk_id(&moved).as_ref(), Some(&source));
    assert_binding(&fixture, &source, "taken.md/source.md").await;
    let imported = disk_id(&added).unwrap();
    assert_ne!(imported, sibling);
    assert_ne!(imported, source);
    assert_binding(&fixture, &imported, "taken.md/new.md").await;
    worker.shutdown().await.unwrap();
    fixture.runtime.shutdown().await.unwrap();
}

#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn renaming_a_headerless_note_over_an_occupied_binding_reports_collision() {
    let fixture = Fixture::open().await;
    let first = fixture.create("first", 210).await;
    let second = fixture.create("second", 211).await;
    let first_path = fixture.root.join("first.md");
    let second_path = fixture.root.join("second.md");
    let worker = fixture.start().await;
    let mut status = worker.status();
    let before = ready(&mut status, |_| {
        disk_id(&first_path) == Some(first.clone()) && disk_id(&second_path) == Some(second.clone())
    })
    .await;
    let ctx = context(&fixture.scope);
    let second_before = fixture
        .store
        .read_vault_note(&ctx, &second)
        .await
        .unwrap()
        .unwrap();

    // Hold .git/index.lock so the strip-in-place and rename arrive deterministically
    // in one reconciliation window regardless of scheduler pauses.
    let git_dir = fixture.root.join(".git");
    fs::create_dir(&git_dir).unwrap();
    let lock = git_dir.join("index.lock");
    fs::write(&lock, "").unwrap();
    tokio::time::timeout(
        Duration::from_secs(10),
        status.wait_for(|state| state.phase == SyncPhase::WaitingForGit),
    )
    .await
    .expect("worker must observe the Git lock")
    .unwrap();
    fs::write(&first_path, "# First without header\n").unwrap();
    fs::rename(&first_path, &second_path).unwrap();
    fs::remove_file(&lock).unwrap();

    let blocked = tokio::time::timeout(
        Duration::from_secs(8),
        ready(&mut status, |state| {
            conflict_at(state, "second.md", ConflictReason::NameCollision)
        }),
    )
    .await
    .expect("renaming another bound inode over second.md must report NameCollision");
    assert_eq!(blocked.cursor, before.cursor);
    assert!(
        fixture
            .store
            .read_vault_note(&ctx, &first)
            .await
            .unwrap()
            .is_some(),
        "source note must not be trashed while its moved inode collides with second.md"
    );
    let second_after = fixture
        .store
        .read_vault_note(&ctx, &second)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(second_after.note.revision, second_before.note.revision);
    worker.shutdown().await.unwrap();
    fixture.runtime.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn replacing_a_quarantined_unbound_file_with_independent_markdown_imports_and_clears_conflict()
 {
    let fixture = Fixture::open().await;
    let purged = fixture.create("secret", 212).await;
    let secret_path = fixture.root.join("secret.md");
    let worker = fixture.start().await;
    let mut status = worker.status();
    ready(&mut status, |_| {
        disk_id(&secret_path) == Some(purged.clone())
    })
    .await;
    let leaked_copy = fs::read_to_string(&secret_path).unwrap();
    let ctx = context(&fixture.scope);
    fixture
        .store
        .delete_note(
            ctx.clone(),
            Mutation {
                identity: identity(&fixture.scope, 213),
                preconditions: Preconditions::default(),
                input: DeleteNote {
                    note: purged.clone(),
                    disposition: DeleteDisposition::Purge,
                },
            },
        )
        .await
        .unwrap();
    ready(&mut status, |state| {
        !secret_path.exists() && state.conflicts.is_empty()
    })
    .await;

    let draft = fixture.root.join("draft.md");
    fs::write(&draft, &leaked_copy).unwrap();
    let quarantined = ready(&mut status, |state| {
        conflict_at(state, "draft.md", ConflictReason::ClaimedPurgedIdentity)
    })
    .await;

    // Atomically replace the quarantined file with an independent headerless document.
    let staged = fixture.root.join("replacement.tmp");
    fs::write(&staged, "# Brand new independent note\n").unwrap();
    fs::rename(&staged, &draft).unwrap();
    let imported = tokio::time::timeout(
        Duration::from_secs(8),
        ready(&mut status, |state| {
            state.cursor > quarantined.cursor
                && state.conflicts.is_empty()
                && disk_id(&draft).is_some()
        }),
    )
    .await
    .expect("replacing a quarantined file with clean Markdown must clear the quarantine");
    let new_note = disk_id(&draft).unwrap();
    assert_ne!(new_note, purged);
    assert!(imported.conflicts.is_empty(), "{imported:?}");
    worker.shutdown().await.unwrap();
    fixture.runtime.shutdown().await.unwrap();
}

#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn offline_move_waits_for_an_unreadable_source_directory() {
    use std::os::unix::fs::PermissionsExt;

    let fixture = Fixture::open().await;
    let source = fixture.root.join("blocked");
    fs::create_dir(&source).unwrap();
    let from = source.join("a.md");
    let to = fixture.root.join("b.md");
    fs::write(&from, "# Moved\n").unwrap();
    let worker = fixture.start().await;
    let before = ready(&mut worker.status(), |_| disk_id(&from).is_some()).await;
    let id = disk_id(&from).unwrap();
    worker.shutdown().await.unwrap();

    fs::rename(from, &to).unwrap();
    fs::set_permissions(&source, fs::Permissions::from_mode(0o000)).unwrap();
    if fs::read_dir(&source).is_ok() {
        fs::set_permissions(&source, fs::Permissions::from_mode(0o700)).unwrap();
        fixture.runtime.shutdown().await.unwrap();
        return;
    }
    let worker = fixture.start().await;
    let mut status = worker.status();
    let held = ready(&mut status, |_| true).await;
    fs::set_permissions(&source, fs::Permissions::from_mode(0o700)).unwrap();
    assert_eq!(
        held.cursor, before.cursor,
        "an ambiguous move must not create a copy"
    );
    assert!(conflict_at(
        &held,
        "blocked/a.md",
        ConflictReason::UnsafePath
    ));
    let after = ready(&mut status, |s| {
        s.cursor > held.cursor && s.conflicts.is_empty()
    })
    .await;
    assert_eq!(after.cursor.get(), before.cursor.get() + 1);
    assert_eq!(disk_id(&to), Some(id.clone()));
    let note = fixture
        .store
        .read_vault_note(&context(&fixture.scope), &id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(note.slug, "b");
    worker.shutdown().await.unwrap();
    fixture.runtime.shutdown().await.unwrap();
}

#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn checkout_keeps_headerless_move_into_an_unreadable_subtree_across_restart() {
    use std::os::unix::fs::PermissionsExt;

    for move_directory in [false, true] {
        let fixture = Fixture::open().await;
        let source = fixture.root.join("source");
        let destination = fixture.root.join("target");
        let git = fixture.root.join(".git");
        fs::create_dir(&git).unwrap();
        fs::create_dir(&source).unwrap();
        if !move_directory {
            fs::create_dir(&destination).unwrap();
        }
        let from = source.join("note.md");
        let to = destination.join("note.md");
        fs::write(&from, "# Before\n").unwrap();
        let worker = fixture.start().await;
        let mut status = worker.status();
        let before = ready(&mut status, |_| disk_id(&from).is_some()).await;
        let id = disk_id(&from).unwrap();
        let lock = git.join("index.lock");
        fs::write(&lock, "").unwrap();
        tokio::time::timeout(
            Duration::from_secs(8),
            status.wait_for(|state| state.phase == SyncPhase::WaitingForGit),
        )
        .await
        .unwrap()
        .unwrap();
        if move_directory {
            fs::rename(source, &destination).unwrap();
        } else {
            fs::rename(from, &to).unwrap();
        }
        fs::write(&to, "# After\n").unwrap();
        fs::set_permissions(&destination, fs::Permissions::from_mode(0o000)).unwrap();
        if fs::read_dir(&destination).is_ok() {
            fs::set_permissions(&destination, fs::Permissions::from_mode(0o700)).unwrap();
            worker.shutdown().await.unwrap();
            fixture.runtime.shutdown().await.unwrap();
            return;
        }
        fs::remove_file(lock).unwrap();
        let held = ready(&mut status, |state| {
            conflict_at(state, "target/note.md", ConflictReason::UnsafePath)
        })
        .await;
        assert_eq!(held.cursor, before.cursor);
        worker.shutdown().await.unwrap();

        fs::set_permissions(&destination, fs::Permissions::from_mode(0o700)).unwrap();
        let worker = fixture.start().await;
        ready(&mut worker.status(), |_| disk_id(&to).is_some()).await;
        assert_eq!(disk_id(&to), Some(id.clone()));
        assert_binding(&fixture, &id, "target/note.md").await;
        assert!(fs::read_to_string(to).unwrap().ends_with("# After\n"));
        worker.shutdown().await.unwrap();
        fixture.runtime.shutdown().await.unwrap();
    }
}

#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn one_dirty_window_coalesces_recursive_directory_work() {
    use std::os::unix::fs::PermissionsExt;

    const DEPTH: u64 = 12;
    let fixture = Fixture::open().await;
    let git = fixture.root.join(".git");
    fs::create_dir(&git).unwrap();
    let dirs: Vec<_> = (1..=DEPTH)
        .map(|depth| fixture.root.join("d/".repeat(depth as usize)))
        .collect();
    let dir = dirs.last().unwrap();
    fs::create_dir_all(dir).unwrap();
    let file = dir.join("note.md");
    fs::write(&file, "# Before\n").unwrap();
    let worker = fixture.start().await;
    let mut status = worker.status();
    ready(&mut status, |_| disk_id(&file).is_some()).await;
    wait_for_quiet(&mut status).await;
    let before = status.borrow().clone();
    let lock = git.join("index.lock");
    fs::write(&lock, "").unwrap();
    tokio::time::timeout(
        Duration::from_secs(8),
        status.wait_for(|state| state.phase == SyncPhase::WaitingForGit),
    )
    .await
    .unwrap()
    .unwrap();
    for directory in &dirs {
        fs::set_permissions(directory, fs::Permissions::from_mode(0o700)).unwrap();
    }
    let original = fs::read_to_string(&file).unwrap();
    fs::write(&file, original.replace("# Before", "# After")).unwrap();
    fs::remove_file(lock).unwrap();
    let after = ready(&mut status, |state| state.cursor > before.cursor).await;
    assert_eq!(
        after.work.enumerated_directories - before.work.enumerated_directories,
        DEPTH
    );
    worker.shutdown().await.unwrap();
    fixture.runtime.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn inventory_handles_wide_vault_with_bounded_descriptors() {
    const DIRS: usize = 300;
    let fixture = Fixture::open().await;
    for index in 0..DIRS {
        let dir = fixture.root.join(format!("dir-{index:03}"));
        fs::create_dir(&dir).unwrap();
        fs::write(dir.join("note.md"), format!("# Note {index}\n")).unwrap();
    }
    let worker = fixture.start().await;
    let mut status = worker.status();
    let settled = ready(&mut status, |state| state.cursor.get() >= DIRS as u64).await;
    assert!(settled.conflicts.is_empty(), "{settled:?}");
    assert!(
        settled.work.enumerated_directories > DIRS as u64,
        "{settled:?}"
    );
    for index in 0..DIRS {
        let path = fixture.root.join(format!("dir-{index:03}/note.md"));
        assert!(disk_id(&path).is_some(), "missing id for {path:?}");
    }
    worker.shutdown().await.unwrap();
    fixture.runtime.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reconcile_all_reads_unchanged_notes_once_and_still_trashes_offline_deletions() {
    const NOTES: u64 = 24;
    let fixture = Fixture::open().await;
    let mut ids = Vec::new();
    for index in 0..NOTES {
        ids.push(
            fixture
                .create(&format!("note-{index:02}"), (150 + index) as u8)
                .await,
        );
    }
    let worker = fixture.start().await;
    let mut status = worker.status();
    ready(&mut status, |_| {
        (0..NOTES).all(|index| disk_id(&fixture.root.join(format!("note-{index:02}.md"))).is_some())
    })
    .await;
    worker.shutdown().await.unwrap();

    // Restart with all notes unchanged: Pass 1 reads each once, Pass 2 must NOT
    // re-read unchanged notes, and seed verifies each once (2 * NOTES total, not 3 * NOTES).
    let worker = fixture.start().await;
    let mut status = worker.status();
    let restarted = ready(&mut status, |_| true).await;
    assert!(restarted.conflicts.is_empty(), "{restarted:?}");
    assert_eq!(restarted.work.hashed_files, 2 * NOTES, "{restarted:?}");
    worker.shutdown().await.unwrap();

    // Delete one note offline and restart: Pass 2 must still classify and trash it
    // without re-reading the remaining unchanged notes.
    fs::remove_file(fixture.root.join("note-00.md")).unwrap();
    let worker = fixture.start().await;
    let mut status = worker.status();
    let after_delete = ready(&mut status, |state| state.cursor > restarted.cursor).await;
    assert!(after_delete.conflicts.is_empty(), "{after_delete:?}");
    assert!(
        fixture
            .store
            .read_vault_note(&context(&fixture.scope), &ids[0])
            .await
            .unwrap()
            .is_none(),
        "offline-deleted note must be trashed"
    );
    assert_eq!(
        after_delete.work.hashed_files,
        2 * (NOTES - 1),
        "{after_delete:?}"
    );
    worker.shutdown().await.unwrap();
    fixture.runtime.shutdown().await.unwrap();
}

#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn canonical_trash_clears_unresolved_move_claims_for_target_note() {
    let fixture = Fixture::open().await;
    let alpha_id = fixture.create("alpha", 220).await;
    let alpha = fixture.root.join("alpha.md");
    let beta = fixture.root.join("beta.md");
    let worker = fixture.start().await;
    let mut status = worker.status();
    ready(&mut status, |_| disk_id(&alpha) == Some(alpha_id.clone())).await;

    let ctx = context(&fixture.scope);
    let binding = fixture.store.vault_binding(&ctx).await.unwrap().unwrap();
    let journal_dir = fixture
        .roots
        .data_root()
        .root()
        .join(format!("vault-notes-{}", binding.scope.space_id))
        .join(binding.generation.to_hex());
    let move_count = || -> usize {
        fs::read_dir(&journal_dir)
            .unwrap()
            .filter_map(Result::ok)
            .filter(|entry| entry.path().extension().and_then(|ext| ext.to_str()) == Some("move"))
            .count()
    };

    // Hold Git lock so canonical edit to alpha and disk rename alpha.md -> beta.md
    // meet in one cut, recording CanonicalDiverged + durable .move + unresolved_moves[alpha].
    let git_dir = fixture.root.join(".git");
    fs::create_dir(&git_dir).unwrap();
    let lock = git_dir.join("index.lock");
    fs::write(&lock, "").unwrap();
    tokio::time::timeout(
        Duration::from_secs(10),
        status.wait_for(|state| state.phase == SyncPhase::WaitingForGit),
    )
    .await
    .unwrap()
    .unwrap();
    replace_canonical_body(&fixture, &alpha_id, "# Canonical alpha v2\n").await;
    fs::rename(&alpha, &beta).unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        while !worker.has_queued_event(Path::new("beta.md"), false) {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    fs::remove_file(&lock).unwrap();

    let diverged = ready(&mut status, |state| {
        conflict_at(state, "beta.md", ConflictReason::CanonicalDiverged)
    })
    .await;
    assert!(move_count() > 0, "expected persisted move claim for alpha");

    // Canonically trash alpha: both the durable .move and in-memory unresolved_moves
    // targeting beta.md must be cleared immediately.
    fixture
        .store
        .delete_note(
            ctx,
            Mutation {
                identity: identity(&fixture.scope, 221),
                preconditions: Preconditions::default(),
                input: DeleteNote {
                    note: alpha_id.clone(),
                    disposition: DeleteDisposition::Trash,
                },
            },
        )
        .await
        .unwrap();
    let trashed = ready(&mut status, |state| state.cursor > diverged.cursor).await;
    assert_eq!(move_count(), 0, "move claims must clear on canonical trash");

    // Creating B at slug `beta` must NOT be silently blocked by stale foreign_move_targets:
    // materialize(B) proceeds to place_note and surfaces NameCollision on the leftover file.
    let beta_id = fixture.create("beta", 222).await;
    ready(&mut status, |state| {
        state.cursor > trashed.cursor
            && conflict_at(state, "beta.md", ConflictReason::NameCollision)
    })
    .await;
    fs::remove_file(&beta).unwrap();
    ready(&mut status, |state| {
        state.conflicts.is_empty() && disk_id(&beta) == Some(beta_id.clone())
    })
    .await;
    assert_binding(&fixture, &beta_id, "beta.md").await;
    worker.shutdown().await.unwrap();
    fixture.runtime.shutdown().await.unwrap();
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn replacing_a_tracked_folder_with_a_symlink_records_unsafe_path_without_trashing() {
    use std::os::unix::fs::symlink;

    let fixture = Fixture::open().await;
    let dir = fixture.root.join("dir");
    fs::create_dir(&dir).unwrap();
    let note_file = dir.join("a.md");
    fs::write(&note_file, "# Tracked original\n").unwrap();

    let worker = fixture.start().await;
    let mut status = worker.status();
    ready(&mut status, |_| disk_id(&note_file).is_some()).await;
    let note_id = disk_id(&note_file).unwrap();
    wait_for_quiet(&mut status).await;
    let before = status.borrow().clone();

    let outside = fixture.base.join("outside");
    fs::create_dir(&outside).unwrap();
    fs::write(outside.join("a.md"), "# Outside target\n").unwrap();
    let backup = fixture.base.join("backup-dir");

    fs::rename(&dir, &backup).unwrap();
    symlink(&outside, &dir).unwrap();

    let blocked = ready(&mut status, |state| {
        conflict_at(state, "dir/a.md", ConflictReason::UnsafePath)
    })
    .await;
    assert_eq!(blocked.cursor, before.cursor);
    let stored = fixture
        .store
        .read_vault_note(&context(&fixture.scope), &note_id)
        .await
        .unwrap()
        .expect("tracked note behind symlinked folder must not be trashed");
    assert_eq!(stored.carrier, "# Tracked original\n");

    fs::remove_file(&dir).unwrap();
    fs::rename(&backup, &dir).unwrap();
    ready(&mut status, |state| state.conflicts.is_empty()).await;
    worker.shutdown().await.unwrap();
    fixture.runtime.shutdown().await.unwrap();
}

#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn offline_physical_move_breaks_tie_against_unreadable_prior_target() {
    use std::os::unix::fs::PermissionsExt;

    let fixture = Fixture::open().await;
    let git = fixture.root.join(".git");
    let blocked = fixture.root.join("blocked");
    fs::create_dir(&git).unwrap();
    fs::create_dir(&blocked).unwrap();
    let original = fixture.root.join("a.md");
    fs::write(&original, "# Physical move\n").unwrap();

    let worker = fixture.start().await;
    let mut status = worker.status();
    ready(&mut status, |_| disk_id(&original).is_some()).await;
    let note_id = disk_id(&original).unwrap();

    let lock = git.join("index.lock");
    fs::write(&lock, "").unwrap();
    tokio::time::timeout(
        Duration::from_secs(8),
        status.wait_for(|state| state.phase == SyncPhase::WaitingForGit),
    )
    .await
    .unwrap()
    .unwrap();
    let other = blocked.join("other.md");
    fs::rename(&original, &other).unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        while !worker.has_queued_event(Path::new("blocked/other.md"), false) {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    fs::set_permissions(&blocked, fs::Permissions::from_mode(0o000)).unwrap();
    if fs::read_dir(&blocked).is_ok() {
        fs::set_permissions(&blocked, fs::Permissions::from_mode(0o700)).unwrap();
        fs::remove_file(&lock).unwrap();
        worker.shutdown().await.unwrap();
        fixture.runtime.shutdown().await.unwrap();
        return;
    }
    fs::remove_file(&lock).unwrap();
    let held = ready(&mut status, |state| {
        conflict_at(state, "blocked/other.md", ConflictReason::UnsafePath)
    })
    .await;
    worker.shutdown().await.unwrap();

    // Move the exact physical inode offline to moved.md while blocked/ remains unreadable.
    fs::set_permissions(&blocked, fs::Permissions::from_mode(0o700)).unwrap();
    let moved = fixture.root.join("moved.md");
    fs::rename(&other, &moved).unwrap();
    fs::set_permissions(&blocked, fs::Permissions::from_mode(0o000)).unwrap();

    let worker = fixture.start().await;
    let mut status = worker.status();
    let settled = ready(&mut status, |state| state.cursor > held.cursor).await;
    fs::set_permissions(&blocked, fs::Permissions::from_mode(0o700)).unwrap();
    assert!(!conflict_at(
        &settled,
        "moved.md",
        ConflictReason::NameCollision
    ));
    assert_eq!(disk_id(&moved), Some(note_id.clone()));
    assert_binding(&fixture, &note_id, "moved.md").await;
    worker.shutdown().await.unwrap();
    fixture.runtime.shutdown().await.unwrap();
}

#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn returning_unchanged_inode_after_unmaterialized_import_and_trash_mints_new_note() {
    use std::os::unix::fs::PermissionsExt;

    if rustix::process::geteuid().as_raw() == 0 {
        return;
    }
    let fixture = Fixture::open().await;
    let ctx = context(&fixture.scope);
    let sub = fixture.root.join("sub");
    fs::create_dir(&sub).unwrap();
    let file = sub.join("reuse.md");
    fs::write(&file, "# Same inode twice\n").unwrap();

    // Make sub/ read+execute only so SQL import commits N1 + vault_observations
    // while materialize cannot stage a file to write notarium-id into reuse.md.
    fs::set_permissions(&sub, fs::Permissions::from_mode(0o500)).unwrap();
    let worker = fixture.start().await;
    let mut status = worker.status();
    ready(&mut status, |state| {
        conflict_at(state, "sub/reuse.md", ConflictReason::UnsafePath)
    })
    .await;
    let binding = fixture.store.vault_binding(&ctx).await.unwrap().unwrap();
    let first_obs = fixture
        .store
        .vault_observation_at(&ctx, &binding, "sub/reuse.md")
        .await
        .unwrap()
        .expect("SQL import must have committed before materialize failed");
    let first_id = first_obs.note.clone();
    assert_eq!(
        disk_id(&file),
        None,
        "reuse.md must still have no notarium-id header on disk"
    );
    worker.shutdown().await.unwrap();

    // Restore permissions, move reuse.md outside the vault on the same filesystem
    // (preserving exact inode, digest, and mtime), and let the worker trash N1.
    fs::set_permissions(&sub, fs::Permissions::from_mode(0o700)).unwrap();
    let outside = fixture._temp.0.path().join("preserved-inode.md");
    fs::rename(&file, &outside).unwrap();

    let worker = fixture.start().await;
    let mut status = worker.status();
    ready(&mut status, |_| true).await;
    // Wait until N1 is trashed and its observation removed.
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            if fixture
                .store
                .vault_observation_for(&ctx, &binding, &first_id)
                .await
                .unwrap()
                .is_none()
                && fixture
                    .store
                    .vault_note_head(&ctx, &first_id)
                    .await
                    .unwrap()
                    .is_none()
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("removing reuse.md must trash N1");

    // Move the exact unchanged inode back to sub/reuse.md.
    fs::rename(&outside, &file).unwrap();
    let settled = tokio::time::timeout(
        Duration::from_secs(10),
        ready(&mut status, |_| disk_id(&file).is_some()),
    )
    .await
    .expect("returning unchanged inode must mint and materialize a new note");
    assert!(settled.conflicts.is_empty(), "{settled:?}");
    let second_id = disk_id(&file).unwrap();
    assert_ne!(
        second_id, first_id,
        "must not replay trashed receipt N1 instead of importing a new note"
    );
    let second_obs = fixture
        .store
        .vault_observation_for(&ctx, &binding, &second_id)
        .await
        .unwrap()
        .expect("new note must be bound at sub/reuse.md");
    assert_eq!(second_obs.path.relative, "sub/reuse.md");

    // Recovery check: when an active unmaterialized note regains directory write
    // access, restart must converge to its original ID without minting a duplicate.
    let genuine = sub.join("genuine.md");
    fs::write(&genuine, "# Genuine replay\n").unwrap();
    fs::set_permissions(&sub, fs::Permissions::from_mode(0o500)).unwrap();
    worker.shutdown().await.unwrap();

    let worker = fixture.start().await;
    let mut status = worker.status();
    ready(&mut status, |state| {
        conflict_at(state, "sub/genuine.md", ConflictReason::UnsafePath)
    })
    .await;
    let genuine_obs = fixture
        .store
        .vault_observation_at(&ctx, &binding, "sub/genuine.md")
        .await
        .unwrap()
        .expect("SQL import must commit for sub/genuine.md");
    let genuine_id = genuine_obs.note.clone();
    assert_eq!(disk_id(&genuine), None);
    worker.shutdown().await.unwrap();

    fs::set_permissions(&sub, fs::Permissions::from_mode(0o700)).unwrap();
    let worker = fixture.start().await;
    let mut status = worker.status();
    let recovered = ready(&mut status, |_| disk_id(&genuine).is_some()).await;
    assert!(recovered.conflicts.is_empty(), "{recovered:?}");
    assert_eq!(
        disk_id(&genuine),
        Some(genuine_id),
        "active unmaterialized note must converge to its original ID without duplicating"
    );

    worker.shutdown().await.unwrap();
    fixture.runtime.shutdown().await.unwrap();
}

#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn returning_unchanged_inode_after_parent_folder_recreation_mints_new_note() {
    use std::os::unix::fs::PermissionsExt;

    if rustix::process::geteuid().as_raw() == 0 {
        return;
    }
    let fixture = Fixture::open().await;
    let ctx = context(&fixture.scope);
    let sub = fixture.root.join("sub");
    fs::create_dir(&sub).unwrap();
    let file = sub.join("reuse.md");
    fs::write(&file, "# Same inode new folder\n").unwrap();

    // Commit SQL import N1 in folder F1 while materialization fails on mode 0500.
    fs::set_permissions(&sub, fs::Permissions::from_mode(0o500)).unwrap();
    let worker = fixture.start().await;
    let mut status = worker.status();
    ready(&mut status, |state| {
        conflict_at(state, "sub/reuse.md", ConflictReason::UnsafePath)
    })
    .await;
    let binding = fixture.store.vault_binding(&ctx).await.unwrap().unwrap();
    let first_obs = fixture
        .store
        .vault_observation_at(&ctx, &binding, "sub/reuse.md")
        .await
        .unwrap()
        .expect("SQL import must commit before materialize failed");
    let first_id = first_obs.note.clone();
    let first_note = fixture
        .store
        .read_vault_note(&ctx, &first_id)
        .await
        .unwrap()
        .expect("first note must exist");
    let first_folder = first_note.parent.clone();
    assert_eq!(disk_id(&file), None);
    worker.shutdown().await.unwrap();

    // Move unchanged inode out so N1 is trashed, then rename canonical folder F1
    // aside so recreating sub/ mints a distinct FolderId F2 != F1.
    fs::set_permissions(&sub, fs::Permissions::from_mode(0o700)).unwrap();
    let outside = fixture._temp.0.path().join("preserved-inode-new-folder.md");
    fs::rename(&file, &outside).unwrap();

    let worker = fixture.start().await;
    let mut status = worker.status();
    ready(&mut status, |_| true).await;
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            if fixture
                .store
                .vault_observation_for(&ctx, &binding, &first_id)
                .await
                .unwrap()
                .is_none()
                && fixture
                    .store
                    .vault_note_head(&ctx, &first_id)
                    .await
                    .unwrap()
                    .is_none()
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("removing reuse.md must trash N1");

    rename_folder(&fixture, first_folder.clone(), "archived-sub").await;
    fs::remove_dir(&sub).unwrap();
    fs::create_dir(&sub).unwrap();

    // Return the exact unchanged inode under the new folder F2 != F1.
    fs::rename(&outside, &file).unwrap();
    let settled = tokio::time::timeout(
        Duration::from_secs(10),
        ready(&mut status, |_| disk_id(&file).is_some()),
    )
    .await
    .expect("returning unchanged inode under recreated folder must import cleanly");
    assert!(
        settled.conflicts.is_empty(),
        "must not hit IdempotencyKeyReused / NameCollision when parent folder changes: {settled:?}"
    );
    let second_id = disk_id(&file).unwrap();
    assert_ne!(second_id, first_id);
    let second_note = fixture
        .store
        .read_vault_note(&ctx, &second_id)
        .await
        .unwrap()
        .expect("second note must exist");
    assert_ne!(
        second_note.parent, first_folder,
        "new import must live in recreated folder F2 != F1"
    );

    worker.shutdown().await.unwrap();
    fixture.runtime.shutdown().await.unwrap();
}
