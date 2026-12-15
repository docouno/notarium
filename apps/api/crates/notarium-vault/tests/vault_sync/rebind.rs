use super::*;
use notarium_core::{
    DomainError,
    error::{PortError, ValidationReason},
    ports::{BackupParticipantPort, MaintenanceContext, ServiceAuthority, ServicePurpose},
    receipt::ChangeCursor,
};

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn restored_vault_accepts_edits_to_a_fresh_publication_at_the_old_path() {
    for offline in [false, true] {
        rebind_after_removing_the_old_file(offline, false).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn restored_vault_accepts_the_new_owner_of_a_name_held_by_a_prior_purge() {
    for offline in [false, true] {
        rebind_after_removing_the_old_file(offline, true).await;
    }
}

async fn rebind_after_removing_the_old_file(offline: bool, purge: bool) {
    let mut fixture = Fixture::open().await;
    let note = fixture.create("again", 90).await;
    let path = fixture.root.join("again.md");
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
    let note = if purge {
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
    let blocked = ready(&mut worker.status(), |_| true).await;
    assert!(
        blocked
            .conflicts
            .iter()
            .any(|issue| issue.path == "again.md"
                && issue.reason == notarium_vault::ConflictReason::ClaimedPurgedIdentity),
        "{blocked:?}"
    );
    let live = if offline {
        worker.shutdown().await.unwrap();
        None
    } else {
        Some(worker)
    };
    // Keep the old inode allocated outside the watched root during restore.
    fs::rename(&path, fixture.root.with_file_name("previous.md")).unwrap();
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
    fs::write(&path, text.replace("Initial words.", "After restore.")).unwrap();
    let edited = ready(&mut status, |state| {
        state.cursor > seeded.cursor || !state.conflicts.is_empty()
    })
    .await;
    assert!(edited.conflicts.is_empty(), "{edited:?}");
    let current = store.read_vault_note(&ctx, &note).await.unwrap().unwrap();
    assert_eq!(current.carrier, "# Start\n\nAfter restore.\n");
    assert_eq!(disk_id(&path), Some(note));
    worker.shutdown().await.unwrap();
    fixture.runtime.shutdown().await.unwrap();
}
