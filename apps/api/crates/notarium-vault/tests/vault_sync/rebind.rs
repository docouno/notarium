use super::*;
use notarium_core::{
    DomainError,
    error::{PortError, ValidationReason},
    ports::{BackupParticipantPort, MaintenanceContext, ServiceAuthority, ServicePurpose},
    receipt::ChangeCursor,
};
use notarium_vault::ConflictReason;

enum RebindCase {
    Restored,
    Purged,
    TemporaryHeaderLoss,
    ReturningOwner,
}

#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rebind_preserves_a_conversion_withdrawal_before_capture_archival() {
    rebind_conversion_move(true).await;
}

#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rebind_preserves_the_installed_copy_before_conversion_recovery() {
    rebind_conversion_move(false).await;
}

#[cfg(target_os = "linux")]
async fn rebind_conversion_move(withdrawal: bool) {
    use notarium_vault::filesystem::{Publication, PublishMode};
    let mut fixture = Fixture::open().await;
    let old = fixture.create("inbox", 41).await;
    let worker = fixture.start();
    ready(&mut worker.status(), |_| true).await;
    worker.shutdown().await.unwrap();

    // The new copy was installed before SQL confirmed the move. Conversion
    // takes over the old name and schedules withdrawal of the installed copy.
    let ctx = context(&fixture.scope);
    let binding = fixture.store.vault_binding(&ctx).await.unwrap().unwrap();
    let target = Path::new("after.md");
    let after = fixture.root.join(target);
    fixture.rename(&old, "after", 43).await;
    let head = fixture
        .store
        .read_vault_note(&ctx, &old)
        .await
        .unwrap()
        .unwrap();
    let vault = fixture.roots.vault().unwrap();
    let source = Path::new("inbox.md");
    let previous = vault.read(source, 8192).unwrap().unwrap().stamp;
    let (record, slot, staged) = stage_note(
        &fixture,
        &binding,
        target,
        &head,
        None,
        Some((source, &previous)),
    );
    let Publication::Applied { published, .. } = vault
        .publish(
            target,
            &slot,
            None,
            &staged,
            PublishMode::Retiring(source, &previous),
        )
        .unwrap()
    else {
        panic!("the pending move must have installed a second copy");
    };
    let request = local_conversion_request(&fixture, &old).await;
    let successor = request.input.new_note.clone();
    let committed = fixture
        .store
        .mint_and_purge(ctx.clone(), request)
        .await
        .unwrap();
    if withdrawal {
        let mut intent: serde_json::Value =
            serde_json::from_slice(&fs::read(&record).unwrap()).unwrap();
        intent["action"] =
            serde_json::json!({"Withdraw": { "expected": published, "successor": successor }});
        fs::write(&record, serde_json::to_vec(&intent).unwrap()).unwrap();
    }

    // Crash before a capture record exists. An open editor saved new bytes
    // on that same inode without its header and moved it to another name.
    let draft = fixture.root.join("draft.md");
    fs::write(&after, "# Saved from an old window\n").unwrap();
    fs::rename(&after, &draft).unwrap();
    let cutoff = committed.receipt.seq();
    fixture.scope.incarnation = HistoryIncarnation::from_bytes([91; 16]);
    fixture
        .store
        .restore_cursors(
            MaintenanceContext {
                authority: ServiceAuthority::admit(ServicePurpose::Restore),
                budget: ctx.budget,
            },
            vec![ChangeCursor {
                scope: fixture.scope.clone(),
                after: cutoff,
            }],
        )
        .await
        .unwrap();
    let worker = VaultSupervisor::start(
        fixture.roots.clone(),
        fixture.store.clone(),
        VaultConfig {
            context: context(&fixture.scope),
            owned_abilities: vec![],
            live_collaboration: None,
            replace_binding: true,
        },
    )
    .unwrap();
    let state = ready(&mut worker.status(), |_| true).await;
    assert!(
        state.conflicts.iter().any(|issue| issue.path == "draft.md"
            && issue.reason == ConflictReason::ClaimedPurgedIdentity),
        "{state:?}"
    );
    assert_eq!(state.cursor, cutoff);
    assert_eq!(
        fs::read_to_string(draft).unwrap(),
        "# Saved from an old window\n"
    );
    assert!(record.exists());
    worker.shutdown().await.unwrap();
    fixture.runtime.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn restored_vault_accepts_edits_to_a_fresh_publication_at_the_old_path() {
    for offline in [false, true] {
        rebind_after_removing_the_old_file(offline, RebindCase::Restored, &[]).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn restored_vault_accepts_the_new_owner_of_a_name_held_by_a_prior_purge() {
    for offline in [false, true] {
        rebind_after_removing_the_old_file(offline, RebindCase::Purged, &[]).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn restoring_the_active_file_after_removing_its_id_resumes_edits() {
    rebind_after_removing_the_old_file(false, RebindCase::TemporaryHeaderLoss, &[]).await;
}

#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn restored_vault_accepts_a_case_only_rename_of_the_new_publication() {
    for case in [RebindCase::Restored, RebindCase::Purged] {
        rebind_after_removing_the_old_file(false, case, &["Again"]).await;
    }
}

#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn restored_vault_accepts_a_move_back_to_the_previous_name() {
    for case in [RebindCase::Restored, RebindCase::Purged] {
        rebind_after_removing_the_old_file(false, case, &["away", "again"]).await;
    }
}

#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn returning_owner_replaces_a_quarantined_file_at_the_previous_name() {
    rebind_after_removing_the_old_file(false, RebindCase::ReturningOwner, &["away", "again"]).await;
}

async fn next_change(status: &mut watch::Receiver<VaultStatus>, cursor: SpaceSeq) -> SpaceSeq {
    let updated = tokio::time::timeout(
        Duration::from_secs(6),
        ready(status, |state| {
            state.cursor > cursor || !state.conflicts.is_empty()
        }),
    )
    .await
    .expect("the next change must reach the active note");
    assert!(updated.conflicts.is_empty(), "{updated:?}");
    updated.cursor
}

async fn rebind_after_removing_the_old_file(offline: bool, case: RebindCase, moves: &[&str]) {
    let mut fixture = Fixture::open().await;
    let note = fixture.create("again", 90).await;
    let mut path = fixture.root.join("again.md");
    let worker = fixture.start();
    ready(&mut worker.status(), |_| {
        disk_id(&path) == Some(note.clone())
    })
    .await;
    worker.shutdown().await.unwrap();

    let store = &fixture.store;
    let original = context(&fixture.scope);
    let old = store.vault_binding(&original).await.unwrap().unwrap();
    let previous = store
        .vault_observation_for(&original, &old, &note)
        .await
        .unwrap()
        .unwrap();
    let note = if matches!(case, RebindCase::Purged) {
        store
            .delete_note(
                original.clone(),
                Mutation {
                    identity: identity(&fixture.scope, 94),
                    preconditions: Preconditions::default(),
                    input: DeleteNote {
                        note,
                        disposition: DeleteDisposition::Purge,
                    },
                },
            )
            .await
            .unwrap();
        let next = fixture.create("again", 95).await;
        assert_eq!(
            store.vault_handoffs(&original, &old).await.unwrap().len(),
            1
        );
        next
    } else {
        note
    };
    let cutoff = store.vault_head(&original).await.unwrap();
    fixture.scope.incarnation = HistoryIncarnation::from_bytes([91; 16]);
    store
        .restore_cursors(
            MaintenanceContext {
                authority: ServiceAuthority::admit(ServicePurpose::Restore),
                budget: original.budget,
            },
            vec![ChangeCursor {
                scope: fixture.scope.clone(),
                after: cutoff,
            }],
        )
        .await
        .unwrap();
    let ctx = context(&fixture.scope);
    assert_eq!(store.vault_binding(&ctx).await.unwrap(), Some(old.clone()));
    let worker = VaultSupervisor::start(
        fixture.roots.clone(),
        store.clone(),
        VaultConfig {
            context: ctx.clone(),
            owned_abilities: Vec::new(),
            live_collaboration: None,
            replace_binding: true,
        },
    )
    .unwrap();
    let quarantined = |state: &VaultStatus| {
        state.conflicts.iter().any(|issue| {
            issue.path == "again.md" && issue.reason == ConflictReason::ClaimedPurgedIdentity
        })
    };
    let blocked = ready(&mut worker.status(), |_| true).await;
    assert!(quarantined(&blocked), "{blocked:?}");
    let live = if offline {
        worker.shutdown().await.unwrap();
        None
    } else {
        Some(worker)
    };
    // Keep the old inode allocated outside the watched root during restore.
    let saved = fixture.root.with_file_name("previous.md");
    fs::rename(&path, &saved).unwrap();
    let worker = live.unwrap_or_else(|| fixture.start());
    let mut status = worker.status();
    let seeded = ready(&mut status, |_| disk_id(&path) == Some(note.clone())).await;
    let active = store.vault_binding(&ctx).await.unwrap().unwrap();
    assert_eq!(active.scope, fixture.scope);
    assert_ne!(active.generation, old.generation);
    assert_eq!(active.root_identity, old.root_identity);
    let fresh = store
        .vault_observation_for(&ctx, &active, &note)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(fresh.path, previous.path);
    assert_ne!(fresh.file.identity, previous.file.identity);
    assert!(matches!(
        store.vault_observation_for(&ctx, &old, &note).await,
        Err(PortError::Domain(DomainError::ValidationFailed { diagnostic }))
            if diagnostic.reason == ValidationReason::HistoryIncarnationMismatch
    ));
    let other = NoteId::from_bytes([92; 16]);
    let mut changed = fresh.file.clone();
    changed.digest = ContentDigest::from_bytes([93; 32]);
    for (file, claim) in [
        (&previous.file, Some(&note)),
        (&changed, None),
        (&changed, Some(&other)),
    ] {
        assert!(
            store
                .vault_candidate_is_quarantined(&ctx, &active, &fresh.path, file, claim)
                .await
                .unwrap()
        );
    }

    let text = fs::read_to_string(&path).unwrap();
    if matches!(case, RebindCase::TemporaryHeaderLoss) {
        assert!(seeded.conflicts.is_empty(), "{seeded:?}");
        let body = carrier::for_import(&text, DocClass::UserDoc).unwrap();
        fs::write(&path, &body).unwrap();
        let blocked = tokio::time::timeout(Duration::from_secs(6), ready(&mut status, quarantined))
            .await
            .expect("a missing identity at the previous generation's path must be quarantined");
        assert_eq!(blocked.cursor, seeded.cursor);
        assert_eq!(fs::read_to_string(&path).unwrap(), body);

        // Undo the temporary save in place, keeping the active publication's inode.
        fs::write(&path, &text).unwrap();
        let restored = tokio::time::timeout(
            Duration::from_secs(6),
            ready(&mut status, |state| state.conflicts.is_empty()),
        )
        .await
        .expect("the exact active publication must clear the quarantine");
        assert_eq!(restored.cursor, seeded.cursor);
        assert_eq!(fs::read_to_string(&path).unwrap(), text);
        let restored = store
            .vault_observation_for(&ctx, &active, &note)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(restored.revision, fresh.revision);
        assert_eq!(restored.file.identity, fresh.file.identity);
        assert_eq!(restored.file.digest, fresh.file.digest);
    }
    let mut cursor = seeded.cursor;
    for &slug in moves {
        let name = format!("{slug}.md");
        let target = fixture.root.join(&name);
        let replacing =
            matches!(case, RebindCase::ReturningOwner) && name == previous.path.relative;
        if replacing {
            fs::rename(&saved, &target).unwrap();
            let blocked =
                tokio::time::timeout(Duration::from_secs(6), ready(&mut status, quarantined))
                    .await
                    .expect("the old inode must remain quarantined while the owner is away");
            assert_eq!(blocked.cursor, cursor);
        }
        fs::rename(&path, &target).unwrap();
        if replacing {
            tokio::time::timeout(
                Duration::from_secs(6),
                ready(&mut status, |state| state.conflicts.is_empty()),
            )
            .await
            .expect("the returning owner must clear the old inode's quarantine");
        }
        cursor = next_change(&mut status, cursor).await;
        let moved = store
            .vault_observation_for(&ctx, &active, &note)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(moved.path.relative, name);
        assert_eq!(moved.file.identity, fresh.file.identity);
        let current = store.read_vault_note(&ctx, &note).await.unwrap().unwrap();
        assert_eq!(current.slug, slug);
        assert_eq!(current.note.revision, moved.revision);
        assert!(!path.exists());
        assert_eq!(fs::read_to_string(&target).unwrap(), text);
        path = target;
    }
    fs::write(&path, text.replace("Initial words.", "After restore.")).unwrap();
    next_change(&mut status, cursor).await;
    let current = store.read_vault_note(&ctx, &note).await.unwrap().unwrap();
    assert_ne!(current.note.revision, fresh.revision);
    assert_eq!(current.carrier, "# Start\n\nAfter restore.\n");
    assert_eq!(disk_id(&path), Some(note));
    worker.shutdown().await.unwrap();
    fixture.runtime.shutdown().await.unwrap();
}
