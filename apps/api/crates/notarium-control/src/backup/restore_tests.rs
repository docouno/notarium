use super::{
    tests::{context, fixture},
    *,
};
use crate::{
    service::AuthenticationMode,
    test_support::{budget, command, empty},
};
use notarium_core::auth::{SpaceKind, SpaceLifecycle};
use std::sync::atomic::Ordering;

#[tokio::test]
async fn restore_rebinds_creation_replay_and_preserves_history_bound_commands() {
    let _guard = crate::TEST_RESOURCE_LOCK.lock().await;
    for pg in [false, true] {
        creation_replay(pg).await;
    }
}

async fn creation_replay(pg: bool) {
    let (mut fixture, participant, data) = fixture(pg, "backup_receipts").await;
    fixture.observer.execute("DELETE FROM users").await;
    let owner = PrincipalId::from_bytes([1; 16]);
    let mode = AuthenticationMode::TrustedNone {
        owner: owner.clone(),
    };
    let service = fixture.service(mode.clone()).await.unwrap();
    service
        .bootstrap(
            empty(),
            budget(),
            BootstrapAccount {
                username: "owner".into(),
                email: None,
                display_name: "Owner".into(),
                password: None,
            },
        )
        .await
        .unwrap();
    let perimeter = || PerimeterAttestation::attest_checked().with_human_management();
    let auth = service.trusted_none(perimeter(), budget()).await.unwrap();
    let create = AccountMutation {
        identity: command(&owner, &owner, 1, ControlRevision::ZERO),
        input: CreateSpace {
            id: SpaceId::from_bytes([2; 16]),
            kind: SpaceKind::Shared,
            name: "Shared".into(),
        },
    };
    let created = service
        .create_space(AccountContext::new(auth, budget()), create.clone())
        .await
        .unwrap();
    let auth = service.trusted_none(perimeter(), budget()).await.unwrap();
    let original = SpaceContext::new(auth, created.value.history.clone(), budget()).unwrap();
    let archive = SpaceLifecycleChange {
        command: CommandKey::from_bytes([3; 16]),
        lifecycle: SpaceLifecycle::Archived,
        expected: ControlRevision::ZERO,
    };
    service
        .change_space_lifecycle(original.clone(), archive.clone())
        .await
        .unwrap();
    drop(service);
    const LIFECYCLE: &str =
        "SELECT canonical_receipt FROM control_operations WHERE kind='lifecycle'";
    let saved = fixture.observer.text(LIFECYCLE).await;

    // Model Canonical's new history assignment for the complete catalog.
    let histories: Vec<_> = fixture
        .catalog
        .entries
        .lock()
        .unwrap()
        .values_mut()
        .enumerate()
        .map(|(index, (_, _, catalog))| {
            catalog.history.incarnation = HistoryIncarnation::from_bytes([index as u8 + 2; 16]);
            catalog.last_seq = SpaceSeq::new(42).unwrap();
            ChangeCursor {
                scope: catalog.history.clone(),
                after: catalog.last_seq,
            }
        })
        .collect();
    // Omit the last operation's Space. Earlier rewrites must roll back.
    const FIRST: &str = "SELECT canonical_receipt FROM control_operations
                         WHERE kind='create-space' ORDER BY operation_id LIMIT 1";
    let first = fixture.observer.text(FIRST).await;
    let last = fixture
        .observer
        .text(
            "SELECT target_space FROM control_operations
             WHERE kind='create-space' ORDER BY operation_id DESC LIMIT 1",
        )
        .await;
    let mut incomplete = histories.clone();
    incomplete.retain(|cursor| cursor.scope.space_id.as_str() != last);
    assert!(matches!(
        participant
            .restore_cursors(context(ServicePurpose::Restore), incomplete)
            .await,
        Err(PortError::Domain(DomainError::ValidationFailed { diagnostic }))
            if diagnostic.reason == ValidationReason::InvalidState
    ));
    assert_eq!(fixture.observer.text(FIRST).await, first);
    for _ in 0..2 {
        participant
            .restore_cursors(context(ServicePurpose::Restore), histories.clone())
            .await
            .unwrap();
    }
    assert_ne!(fixture.observer.text(FIRST).await, first);
    assert_eq!(fixture.observer.text(LIFECYCLE).await, saved);
    // A subsequent paired backup must accept both the rotated creation
    // receipts and the lifecycle command bound to the previous history.
    let mut snapshot = fixture
        .store
        .export_target(
            context(ServicePurpose::Backup),
            participant.default_budget(),
        )
        .await
        .unwrap();
    let operations = snapshot
        .page(TargetTable::ControlOperations, None, 10)
        .await
        .unwrap();
    snapshot.close().await.unwrap();
    assert_eq!(operations.records.len(), 4);
    for operation in operations.records {
        assert!(operation.clone().verify_backup_operation(&[]).is_err());
        operation.verify_backup_operation(&histories).unwrap();
    }
    let service = fixture.service(mode).await.unwrap();
    let auth = service.trusted_none(perimeter(), budget()).await.unwrap();
    let actor = AccountContext::new(auth, budget());
    let reads = fixture.catalog.space_reads.load(Ordering::SeqCst);
    let replay = service.create_space(actor.clone(), create).await.unwrap();
    assert_eq!(fixture.catalog.space_reads.load(Ordering::SeqCst), reads);
    assert_eq!(replay.revision, created.revision);
    assert_eq!(replay.value.space, created.value.space);
    assert_eq!(replay.value.slug, created.value.slug);
    assert_eq!(replay.value.last_seq, created.value.last_seq);
    assert_ne!(replay.value.history, created.value.history);
    let current = service
        .admit_space_management(actor, replay.value.history)
        .await
        .unwrap();
    // Neither the old context nor the same key with a different history
    // may replay the archive command into the restored Space.
    assert!(matches!(
        service
            .change_space_lifecycle(original, archive.clone())
            .await,
        Err(PortError::Domain(DomainError::ValidationFailed { diagnostic }))
            if diagnostic.reason == ValidationReason::HistoryIncarnationMismatch
    ));
    assert!(matches!(
        service.change_space_lifecycle(current, archive).await,
        Err(PortError::Domain(DomainError::IdempotencyKeyReused))
    ));
    drop(service);
    drop(participant);
    fixture.close().await;
    if pg {
        std::fs::remove_dir_all(data.root()).unwrap();
    }
}
