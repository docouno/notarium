use super::{
    tests::{context, fixture},
    *,
};
use crate::{
    service::AuthenticationMode,
    store::TargetRecord,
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
    let account = service
        .create_account(
            AccountContext::new(auth.clone(), budget()),
            AccountMutation {
                identity: command(&owner, &owner, 4, ControlRevision::ZERO),
                input: NewAccount {
                    username: "member".into(),
                    email: None,
                    display_name: "Member".into(),
                },
            },
        )
        .await
        .unwrap();
    let create = AccountMutation {
        identity: command(&owner, &owner, 1, account.revision),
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
    let commands = snapshot
        .page(TargetTable::ControlCommands, None, 10)
        .await
        .unwrap();
    snapshot.close().await.unwrap();
    assert_eq!(operations.records.len(), 5);
    assert_eq!(commands.records.len(), 3);
    for operation in operations.records {
        let TargetRecord::ControlOperations {
            operation_id,
            target_space,
            ..
        } = &operation
        else {
            unreachable!()
        };
        let space = SpaceId::parse(target_space).unwrap();
        let command = commands.records.iter().find(|row| {
            matches!(row,
            TargetRecord::ControlCommands { operation_id: Some(id), .. } if id == operation_id)
        });
        assert!(operation.clone().verify_backup_operation(&[]).is_err());
        let links = operation.verify_backup_operation(&histories).unwrap();
        let catalog = fixture.catalog.entries.lock().unwrap();
        let (creator, _, entry) = &catalog[&space];
        assert_eq!(links.kind, entry.space.kind);
        assert_eq!(&links.owner, creator);
        assert_eq!(links.command.is_none(), links.kind == SpaceKind::Instance);
        if let Some(command) = command {
            assert_eq!(command.backup_command_binding().unwrap(), links.command);
            check_command_mismatch(command, links.command.unwrap());
        } else {
            // Bootstrap creates no client commands for either Space.
            assert_ne!(links.kind, SpaceKind::Shared);
            assert_eq!(links.owner, owner);
        }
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

// Both rows still validate individually when the saved request or event is
// replaced. Only the cross-page binding can catch the mismatch.
fn check_command_mismatch(command: &TargetRecord, expected: ContentDigest) {
    let mut changed = command.clone();
    let TargetRecord::ControlCommands {
        owner,
        actor,
        command_key,
        target,
        request_hash,
        safe_result: Some(result),
        ..
    } = &mut changed
    else {
        unreachable!()
    };
    match target.as_str() {
        "create-space" => request_hash.fill(0),
        "change-space-lifecycle" => {
            // Unbound revocation event IDs are rejected directly by row validation.
            let mut bad_event = command.clone();
            if let TargetRecord::ControlCommands {
                safe_result: Some(bad_result),
                ..
            } = &mut bad_event
            {
                let mut saved: serde_json::Value = serde_json::from_str(bad_result).unwrap();
                saved["events"][0] = serde_json::json!(RequestId::from_bytes([93; 16]));
                *bad_result = saved.to_string();
            }
            assert!(
                bad_event.validate().is_err(),
                "tampered unbound revocation event ID must fail row validation"
            );
            // Replacing request_hash together with its deterministically derived
            // revocation event ID still passes row validation; cross-page binding
            // catches the mismatch against control_operations.
            request_hash.fill(0);
            let mut saved: serde_json::Value = serde_json::from_str(result).unwrap();
            let derived = crate::service::command_revocation_event_id(
                owner,
                actor,
                command_key,
                request_hash,
                target,
                0,
            );
            saved["events"][0] = serde_json::json!(derived);
            *result = saved.to_string();
        }
        "create-account" => {
            // The provisioning operation belongs to the new user. It never
            // saw the admin's original request and cannot attest its hash.
            request_hash.fill(0);
            assert_eq!(changed.backup_command_binding().unwrap(), Some(expected));
            let TargetRecord::ControlCommands {
                safe_result: Some(result),
                ..
            } = &mut changed
            else {
                unreachable!()
            };
            let mut saved: serde_json::Value = serde_json::from_str(result).unwrap();
            saved["value"]["personal_space"] = serde_json::json!(SpaceId::from_bytes([94; 16]));
            *result = saved.to_string();
            assert!(changed.backup_command_binding().is_err());
            return;
        }
        _ => unreachable!(),
    }
    changed.validate().unwrap();
    assert_ne!(changed.backup_command_binding().unwrap().unwrap(), expected);
}

#[test]
fn sqlite_rebind_creation_receipts_uses_primary_key_without_temp_sort() {
    let db = rusqlite::Connection::open_in_memory().unwrap();
    db.execute_batch(include_str!("../../migrations/sqlite/0001_control.sql"))
        .unwrap();
    db.execute_batch(
        "PRAGMA foreign_keys = OFF;
         WITH RECURSIVE seq(n) AS (VALUES(1) UNION ALL SELECT n+1 FROM seq WHERE n<2000)
         INSERT INTO control_operations(
             operation_id, command_key, kind, target_space, state,
             payload_hash, payload, canonical_receipt, next_action, updated_at
         )
         SELECT printf('op_%06d', n), printf('ck_%06d', n), 'create-space', printf('sp_%06d', n),
                'committed', zeroblob(32), '{}', NULL, 'none', n
         FROM seq;",
    )
    .unwrap();
    for analyze in [false, true] {
        if analyze {
            db.execute_batch("ANALYZE").unwrap();
        }
        let mut plan_stmt = db
            .prepare(&format!(
                "EXPLAIN QUERY PLAN {SQLITE_REBIND_CREATION_RECEIPTS}"
            ))
            .unwrap();
        let details: Vec<String> = plan_stmt
            .query_map(["op_001000"], |row| row.get::<_, String>(3))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert!(
            details
                .iter()
                .any(|d| d.contains("sqlite_autoindex_control_operations_1")),
            "expected PK index scan (analyze={analyze}), got {details:?}"
        );
        assert!(
            details.iter().all(|d| !d.contains("TEMP B-TREE")),
            "unexpected temp sort (analyze={analyze}): {details:?}"
        );
        let mut stmt = db.prepare(SQLITE_REBIND_CREATION_RECEIPTS).unwrap();
        let count = stmt
            .query_map(["op_001000"], |row| row.get::<_, String>(0))
            .unwrap()
            .count();
        assert_eq!(count, 201);
        let steps = stmt.get_status(rusqlite::StatementStatus::VmStep);
        assert!(
            steps < 5_000,
            "expected bounded PK keyset page (analyze={analyze}), got {steps} VM steps"
        );
    }
}
