#![cfg(target_os = "linux")]

use super::*;
use notarium_vault::{
    ConflictReason,
    filesystem::{Publication, PublishMode, VaultDir},
};

pub(super) async fn capture_withdrawal(
    fixture: &Fixture,
    target: &Path,
) -> (PathBuf, PathBuf, Vec<u8>) {
    use notarium_vault::filesystem::Withdrawal;

    let ctx = context(&fixture.scope);
    let binding = fixture.store.vault_binding(&ctx).await.unwrap().unwrap();
    let vault = fixture.roots.vault().unwrap();
    let original = vault.read(target, 8192).unwrap().unwrap();
    let id = ContentDigest::from_bytes([107; 32]);
    let slot = VaultDir::operation_slot(target, &id.to_hex()).unwrap();
    let record = fixture
        .roots
        .data_root()
        .root()
        .join(format!("vault-notes-{}", binding.scope.space_id))
        .join(binding.generation.to_hex())
        .join(format!("{}.intent", id.to_hex()));
    let intent = serde_json::json!({
        "scope": binding.scope, "generation": binding.generation, "id": id, "target": target,
        "disposing": false,
        "action": { "Withdraw": { "expected": original.stamp, "owner": { "Note": disk_id(&fixture.root.join(target)).unwrap() } } },
    });
    fs::write(&record, serde_json::to_vec(&intent).unwrap()).unwrap();
    assert!(matches!(
        vault.withdraw(target, &slot, &original.stamp).unwrap(),
        Withdrawal::Captured(_)
    ));
    (record, slot, original.bytes)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn durable_disposition_recovers_on_both_sides_of_unlink() {
    use std::os::unix::fs::DirBuilderExt;

    for (already_unlinked, retain) in [(false, false), (true, false), (false, true)] {
        let fixture = Fixture::open().await;
        let note = fixture.create("retired", 106).await;
        let target = Path::new("retired.md");
        let worker = fixture.start().await;
        ready(&mut worker.status(), |_| {
            disk_id(&fixture.root.join(target)) == Some(note.clone())
        })
        .await;
        worker.shutdown().await.unwrap();

        let (record, slot, _) = capture_withdrawal(&fixture, target).await;
        let recovery = fixture.roots.data_root().root().join("vault-recovery");
        fs::DirBuilder::new().mode(0o700).create(&recovery).unwrap();
        let private = recovery.join(slot.file_name().unwrap());
        fs::rename(fixture.root.join(&slot), &private).unwrap();
        let mut intent: serde_json::Value =
            serde_json::from_slice(&fs::read(&record).unwrap()).unwrap();
        intent["disposing"] = true.into();
        fs::write(&record, serde_json::to_vec(&intent).unwrap()).unwrap();
        if already_unlinked {
            fs::remove_file(&private).unwrap();
        }

        // A writer can keep the parked inode alive through a failed retry.
        let writer = retain.then(|| fs::OpenOptions::new().write(true).open(&private).unwrap());
        let worker = fixture.start().await;
        let after = ready(&mut worker.status(), |_| {
            disk_id(&fixture.root.join(target)) == Some(note.clone())
        })
        .await;
        worker.shutdown().await.unwrap();
        if retain {
            assert!(
                after
                    .conflicts
                    .iter()
                    .any(|issue| issue.reason == ConflictReason::CaptureUnverified)
            );
            drop(writer);
            fs::rename(&private, private.with_file_name("saved")).unwrap();
            let worker = fixture.start().await;
            let replayed = ready(&mut worker.status(), |_| true).await;
            assert!(
                replayed
                    .conflicts
                    .iter()
                    .any(|issue| issue.reason == ConflictReason::CaptureUnverified),
                "{replayed:?}"
            );
            worker.shutdown().await.unwrap();
        } else {
            assert!(after.conflicts.is_empty(), "{after:?}");
            assert!(!record.exists() && !private.exists());
        }
        fixture.runtime.shutdown().await.unwrap();
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn interrupted_withdrawal_after_capture_republishes_the_restored_child() {
    let fixture = Fixture::open().await;
    let note = fixture.create("restored", 106).await;
    let target = Path::new("restored.md");
    let file = fixture.root.join(target);
    let worker = fixture.start().await;
    let before = ready(&mut worker.status(), |_| {
        disk_id(&file).as_ref() == Some(&note)
    })
    .await;
    worker.shutdown().await.unwrap();

    // The parent was restored while offline. The child's own revision and
    // SQL binding are unchanged, but withdrawal already captured the file.
    let (record, slot, original) = capture_withdrawal(&fixture, target).await;
    let worker = fixture.start().await;
    let after = ready(&mut worker.status(), |_| true).await;
    assert_eq!(after.cursor, before.cursor);
    assert!(after.conflicts.is_empty(), "{after:?}");
    assert!(!record.exists() && !fixture.root.join(slot).exists());
    assert_eq!(fs::read(&file).unwrap(), original);
    assert_eq!(disk_id(&file), Some(note));
    worker.shutdown().await.unwrap();
    fixture.runtime.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_confirmed_note_intent_preserves_the_path_for_a_later_conversion() {
    replay_with_displaced_plaintext(Replay::PendingNoteIntent).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn replay_keeps_missing_plaintext_pending_across_the_handoff_commit() {
    replay_with_displaced_plaintext(Replay::Missing).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ciphertext_saved_after_handoff_commit_survives_conversion_cleanup() {
    for offline in [true, false] {
        replay_with_displaced_plaintext(Replay::EditCiphertext { offline }).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn restore_cannot_import_a_previous_generations_displaced_plaintext() {
    for already_archived in [true, false] {
        replay_with_displaced_plaintext(Replay::Restore { already_archived }).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_edited_displaced_file_stays_locatable_during_conversion_replay() {
    for superseded in [false, true] {
        replay_with_displaced_plaintext(Replay::EditDisplaced { superseded }).await;
    }
}

enum Replay {
    EditDisplaced { superseded: bool },
    PendingNoteIntent,
    Missing,
    EditCiphertext { offline: bool },
    Restore { already_archived: bool },
}

async fn check_lost_conversion_slot(fixture: &Fixture, target: &Path, saved: &Path) {
    fs::remove_file(target).unwrap();
    fs::rename(saved, fixture.root.join("lost.bak")).unwrap();
    let worker = fixture.start().await;
    let state = ready(&mut worker.status(), |_| true).await;
    assert!(
        state.conflicts.iter().any(|issue| issue.path == "before.md"
            && issue.reason == ConflictReason::UnresolvedPublication
            && issue.preserved_path.is_none()),
        "{state:?}"
    );
    worker.shutdown().await.unwrap();
}

async fn replay_with_displaced_plaintext(scenario: Replay) {
    const ARMOR: &str = include_str!("../../../notarium-syntax/tests/fixtures/age-v1.asc");
    let mut fixture = Fixture::open().await;
    let old = fixture.create("before", 101).await;
    let name = Path::new("before.md");
    let target = fixture.root.join(name);
    let worker = fixture.start().await;
    ready(&mut worker.status(), |_| {
        disk_id(&target) == Some(old.clone())
    })
    .await;
    worker.shutdown().await.unwrap();

    let ctx = context(&fixture.scope);
    let binding = fixture.store.vault_binding(&ctx).await.unwrap().unwrap();
    let original = fixture
        .store
        .vault_observation_for(&ctx, &binding, &old)
        .await
        .unwrap()
        .unwrap();
    let vault = fixture.roots.vault().unwrap();
    let plaintext = vault.read(name, 8192).unwrap().unwrap();
    let operation = ContentDigest::from_bytes([103; 32]);
    let journal = fixture
        .roots
        .data_root()
        .root()
        .join(format!("vault-notes-{}", binding.scope.space_id))
        .join(binding.generation.to_hex());
    let record = journal.join(format!("{}.intent", operation.to_hex()));
    if let Replay::PendingNoteIntent = scenario {
        // The worker stopped after confirming its first publication in SQL.
        // A different client converts the same note before recovery.
        let intent = serde_json::json!({
            "scope": binding.scope, "generation": binding.generation, "id": operation,
            "target": name, "disposing": false, "action": { "Publish": {
                "desired": { "ancestors": [], "note": old, "revision": original.revision,
                    "carrier_digest": original.carrier_digest, "disk_digest": plaintext.stamp.digest, "conversion_path": null },
                "purpose": "Note", "expected": null, "staged": plaintext.stamp,
                "retire": null, "abandoned": false,
            }}
        });
        fs::write(&record, serde_json::to_vec(&intent).unwrap()).unwrap();
    }
    let successor = NoteId::from_bytes([102; 16]);
    let cipher = format!("---\nclass: encrypted-note\n---\n```age\n{ARMOR}```\n");
    let request = Mutation {
        identity: identity(&fixture.scope, 102),
        preconditions: Preconditions {
            revision: Some(original.revision.clone()),
            ..Default::default()
        },
        input: MintAndPurge {
            old_note: old,
            expected_revision: original.revision,
            new_note: successor.clone(),
            new_slug: None,
            encrypted_carrier: cipher.clone(),
        },
    };
    let committed = fixture
        .store
        .mint_and_purge(ctx.clone(), request.clone())
        .await
        .unwrap();
    let bytes = carrier::materialize(&cipher, DocClass::EncryptedNote, &successor).unwrap();
    if let Replay::PendingNoteIntent = scenario {
        let pending = fixture
            .store
            .vault_handoffs_page(&ctx, &binding, None, 256)
            .await
            .unwrap();
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].observation.file, original.file);
        let worker = fixture.start().await;
        let state = ready(&mut worker.status(), |_| true).await;
        assert_eq!(state.cursor, committed.receipt.seq());
        assert!(
            fixture
                .store
                .vault_handoffs_page(&ctx, &binding, None, 256)
                .await
                .unwrap()
                .is_empty(),
            "{state:?}"
        );
        assert_eq!(disk_id(&target), Some(successor));
        assert_eq!(fs::read_to_string(&target).unwrap(), bytes);
        assert!(!record.exists());
        assert!(state.conflicts.is_empty(), "{state:?}");
        worker.shutdown().await.unwrap();
        fixture.runtime.shutdown().await.unwrap();
        return;
    }
    let slot = VaultDir::operation_slot(name, &operation.to_hex()).unwrap();
    let staged = vault.stage(name, &slot, bytes.as_bytes()).unwrap();
    let archived = record.with_extension("capture");
    let intent = serde_json::json!({
        "scope": binding.scope,
        "generation": binding.generation,
        "id": operation,
        "target": name,
        "disposing": false,
        "action": { "Publish": {
            "desired": { "ancestors": [], "note": successor, "revision": committed.value.new_note.revision,
                "carrier_digest": ContentDigest::from_bytes(*blake3::hash(cipher.as_bytes()).as_bytes()),
                "disk_digest": staged.digest, "conversion_path": name },
            "purpose": "Conversion", "expected": plaintext.stamp, "staged": staged,
            "retire": null, "abandoned": false,
        }}
    });
    let encoded = serde_json::to_vec(&intent).unwrap();
    fs::write(&record, &encoded).unwrap();
    let outcome = vault
        .publish(
            name,
            &slot,
            Some(&plaintext.stamp),
            &staged,
            PublishMode::Conversion,
        )
        .unwrap();
    assert!(matches!(
        outcome,
        Publication::Applied {
            displaced: Some(_),
            ..
        }
    ));
    if let Replay::EditDisplaced { superseded } = scenario {
        // A late save reached the previous inode after the exchange.
        let saved = fixture.root.join(&slot);
        fs::write(&saved, "# Late save\n").unwrap();
        for _ in 0..2 {
            let worker = fixture.start().await;
            let state = ready(&mut worker.status(), |_| true).await;
            assert!(
                state.conflicts.iter().any(|issue| issue.path == "before.md"
                    && issue.reason == ConflictReason::ChangedWhilePublishing
                    && issue.preserved_path.as_ref() == Some(&slot)),
                "{state:?}"
            );
            assert_eq!(fs::read_to_string(&saved).unwrap(), "# Late save\n");
            assert_eq!(fs::read_to_string(&target).unwrap(), bytes);
            assert!(record.exists());
            worker.shutdown().await.unwrap();
        }
        if superseded {
            let revision = committed.value.new_note.revision.clone();
            fixture
                .store
                .mint_and_purge(
                    ctx.clone(),
                    Mutation {
                        identity: identity(&fixture.scope, 104),
                        preconditions: Preconditions {
                            revision: Some(revision.clone()),
                            ..Default::default()
                        },
                        input: MintAndPurge {
                            old_note: successor,
                            expected_revision: revision,
                            new_note: NoteId::from_bytes([104; 16]),
                            new_slug: None,
                            encrypted_carrier: cipher,
                        },
                    },
                )
                .await
                .unwrap();
        }
        check_lost_conversion_slot(&fixture, &target, &saved).await;
        fixture.runtime.shutdown().await.unwrap();
        return;
    }
    let moved = fixture.root.join("old.bak");
    fs::rename(fixture.root.join(&slot), &moved).unwrap();

    // Replay once with an outstanding handoff, then from the cut immediately
    // after its SQL commit, before the capture record was written.
    for after_commit in [false, true] {
        if after_commit {
            fs::write(&record, &encoded).unwrap();
            fs::remove_file(&archived).unwrap();
        }
        if after_commit && let Replay::EditCiphertext { offline } = scenario {
            // The SQL stamp already belongs to the successor. Restore the exact
            // displaced inode and simulate an editor save before cleanup.
            fs::rename(&moved, fixture.root.join(&slot)).unwrap();
            let later = cipher.replace(ARMOR, include_str!("../fixtures/offline-conflict.asc"));
            let edited = carrier::materialize(&later, DocClass::EncryptedNote, &successor).unwrap();
            let worker = if offline {
                fs::write(&target, &edited).unwrap();
                fixture.start().await
            } else {
                let saved = fixture.root.join(&slot);
                fs::write(&saved, "# Late save\n").unwrap();
                let worker = fixture.start().await;
                let state = ready(&mut worker.status(), |_| true).await;
                assert!(
                    state.conflicts.iter().any(|issue| issue.reason
                        == ConflictReason::ChangedWhilePublishing
                        && issue.preserved_path.as_ref() == Some(&slot)),
                    "{state:?}"
                );
                worker.shutdown().await.unwrap();
                check_lost_conversion_slot(&fixture, &target, &saved).await;
                fs::rename(fixture.root.join("lost.bak"), &saved).unwrap();
                fs::write(&saved, &plaintext.bytes).unwrap();
                let worker = fixture.start().await;
                let mut status = worker.status();
                let before = ready(&mut status, |_| true).await;
                let replay = worker.mint_and_purge(request.clone()).await.unwrap();
                assert_eq!(replay.publication, ConversionPublication::Pending);
                assert!(record.exists() && fixture.root.join(&slot).exists());
                assert!(
                    before.conflicts.iter().any(|issue| {
                        issue.reason == ConflictReason::UnresolvedPublication
                            && issue.preserved_path.as_ref() == Some(&slot)
                    }),
                    "{before:?}"
                );
                worker.shutdown().await.unwrap();
                fs::rename(fixture.root.join(&slot), &moved).unwrap();
                let worker = fixture.start().await;
                let mut status = worker.status();
                let before = ready(&mut status, |_| true).await;
                assert!(
                    before.conflicts.iter().any(|issue| {
                        issue.reason == ConflictReason::UnresolvedPublication
                            && issue.preserved_path.is_none()
                    }),
                    "{before:?}"
                );
                fs::rename(&moved, fixture.root.join(&slot)).unwrap();
                fs::write(&target, &edited).unwrap();
                ready(&mut status, |state| {
                    state.work.parsed_carriers > before.work.parsed_carriers
                })
                .await;
                worker
            };
            let state = ready(&mut worker.status(), |_| true).await;
            assert!(state.conflicts.is_empty(), "{state:?}");
            assert_eq!(state.cursor.get(), committed.receipt.seq().get() + 1);
            let current = fixture
                .store
                .read_vault_note(&ctx, &successor)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(current.carrier, later);
            assert!(!record.exists() && !archived.exists());
            assert!(!fixture.root.join(&slot).exists());
            assert!(vault.recovered_capture(&slot).unwrap().is_none());
            let replay = worker.mint_and_purge(request).await.unwrap();
            assert_eq!(replay.committed.receipt.seq(), committed.receipt.seq());
            assert_eq!(replay.publication, ConversionPublication::Complete);
            assert_eq!(fs::read_to_string(&target).unwrap(), edited);
            assert_eq!(fs::read_dir(&fixture.root).unwrap().count(), 1);
            worker.shutdown().await.unwrap();
            fixture.runtime.shutdown().await.unwrap();
            return;
        }
        let worker = fixture.start().await;
        let state = ready(&mut worker.status(), |_| true).await;
        assert!(
            state.conflicts.iter().any(|issue| {
                issue.path == "before.md"
                    && issue.reason == ConflictReason::CaptureUnverified
                    && issue.preserved_path.is_none()
            }),
            "{state:?}"
        );
        assert!(!record.exists() && archived.exists());
        assert!(
            fixture
                .store
                .vault_handoffs_page(&ctx, &binding, None, 256)
                .await
                .unwrap()
                .is_empty()
        );
        let replay = worker.mint_and_purge(request.clone()).await.unwrap();
        assert_eq!(replay.publication, ConversionPublication::CleanupPending);
        assert_eq!(replay.committed.receipt.seq(), committed.receipt.seq());
        assert_eq!(fs::read_to_string(&target).unwrap(), bytes);
        assert_eq!(fs::read(&moved).unwrap(), plaintext.bytes);
        if after_commit {
            let draft = fixture.root.join("draft.md");
            let mut status = worker.status();
            fs::write(&moved, "# Saved from an old editor window\n").unwrap();
            fs::rename(&moved, &draft).unwrap();
            let blocked = ready(&mut status, |state| {
                state.conflicts.iter().any(|issue| issue.path == "draft.md")
                    || disk_id(&draft).is_some()
            })
            .await;
            assert!(disk_id(&draft).is_none());
            assert_eq!(blocked.cursor, state.cursor);
            fs::rename(&draft, &moved).unwrap();
            fs::write(&moved, &plaintext.bytes).unwrap();
            ready(&mut status, |state| {
                !state.conflicts.iter().any(|issue| issue.path == "draft.md")
            })
            .await;
        }
        worker.shutdown().await.unwrap();
    }

    if let Replay::Restore { already_archived } = scenario {
        use notarium_core::{
            ports::{BackupParticipantPort, MaintenanceContext, ServiceAuthority, ServicePurpose},
            receipt::ChangeCursor,
        };
        let draft = fixture.root.join("draft.md");
        let text = "# Saved from an old window\n";
        fs::write(&moved, text).unwrap();
        fs::rename(&moved, &draft).unwrap();
        fixture.scope.incarnation = HistoryIncarnation::from_bytes([105; 16]);
        let cursor = committed.receipt.seq();
        fixture
            .store
            .restore_cursors(
                MaintenanceContext {
                    authority: ServiceAuthority::admit(ServicePurpose::Restore),
                    budget: ctx.budget,
                },
                vec![ChangeCursor {
                    scope: fixture.scope.clone(),
                    after: cursor,
                }],
            )
            .await
            .unwrap();
        // Both crash cuts matter: the capture can already have been
        // archived, or the publishing intent can be the sole witness.
        for replace_binding in [true, false] {
            if replace_binding && !already_archived {
                fs::write(&record, &encoded).unwrap();
                fs::remove_file(&archived).unwrap();
            }
            let worker = VaultSupervisor::start(
                fixture.roots.clone(),
                fixture.store.clone(),
                VaultConfig {
                    context: context(&fixture.scope),
                    owned_abilities: vec![],
                    live_collaboration: None,
                    replace_binding,
                },
            )
            .await
            .unwrap();
            let state = ready(&mut worker.status(), |_| true).await;
            assert_eq!(state.cursor, cursor, "{state:?}");
            assert!(
                state.conflicts.iter().any(|issue| issue.path == "draft.md"
                    && issue.reason == ConflictReason::ClaimedPurgedIdentity),
                "{state:?}"
            );
            assert_eq!(fs::read_to_string(&draft).unwrap(), text);
            assert_eq!(fs::read_to_string(&target).unwrap(), bytes);
            worker.shutdown().await.unwrap();
            assert!(if already_archived {
                archived.exists()
            } else {
                record.exists()
            });
        }
        fixture.runtime.shutdown().await.unwrap();
        return;
    }

    // Lose the installed name between the SQL handoff and capture archival.
    // The intent is now the only witness to an ID-less save of the old inode.
    fs::write(&record, &encoded).unwrap();
    fs::remove_file(&archived).unwrap();
    let hidden = fixture.root.join("cipher.bak");
    fs::rename(&target, &hidden).unwrap();
    let draft = fixture.root.join("draft.md");
    fs::write(&moved, "# Saved from an old editor window\n").unwrap();
    fs::rename(&moved, &draft).unwrap();
    let worker = fixture.start().await;
    let state = ready(&mut worker.status(), |_| true).await;
    assert!(
        state.conflicts.iter().any(|issue| issue.path == "draft.md"
            && issue.reason == ConflictReason::ClaimedPurgedIdentity),
        "{state:?}"
    );
    assert_eq!(state.cursor, committed.receipt.seq());
    assert_eq!(
        fs::read_to_string(&draft).unwrap(),
        "# Saved from an old editor window\n"
    );
    let replay = worker.mint_and_purge(request.clone()).await.unwrap();
    assert_eq!(replay.publication, ConversionPublication::Pending);
    worker.shutdown().await.unwrap();
    fs::rename(&draft, &moved).unwrap();
    fs::write(&moved, &plaintext.bytes).unwrap();
    fs::rename(&hidden, &target).unwrap();
    let worker = fixture.start().await;
    ready(&mut worker.status(), |_| archived.exists()).await;
    worker.shutdown().await.unwrap();

    // Both journal entries can survive a crash between archiving the
    // capture and retiring the intent. Clean the returned inode just once.
    fs::write(&record, &encoded).unwrap();
    fs::rename(&moved, fixture.root.join(&slot)).unwrap();
    let worker = fixture.start().await;
    let state = ready(&mut worker.status(), |_| true).await;
    assert!(state.conflicts.is_empty(), "{state:?}");
    let replay = worker.mint_and_purge(request).await.unwrap();
    assert_eq!(replay.publication, ConversionPublication::Complete);
    assert!(!record.exists() && !archived.exists() && !fixture.root.join(&slot).exists());
    assert_eq!(fs::read_to_string(target).unwrap(), bytes);
    worker.shutdown().await.unwrap();
    fixture.runtime.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_declined_conversion_stays_declined_but_a_lost_reply_is_recovered() {
    use notarium_core::{DomainError, error::PortError, ports::RenameNote};
    use notarium_vault::sync::VaultError;
    use std::sync::atomic::Ordering;
    const ARMOR: &str = include_str!("../../../notarium-syntax/tests/fixtures/age-v1.asc");
    let fixture = Fixture::open().await;
    let old = fixture.create("checked-name", 41).await;
    let other = fixture.create("busy", 40).await;
    let supervisor = fixture.start().await;
    let mut state = supervisor.status();
    let target = fixture.root.join("checked-name.md");
    ready(&mut state, |_| disk_id(&target) == Some(old.clone())).await;
    let ctx = context(&fixture.scope);
    let before = fixture
        .store
        .read_vault_note(&ctx, &old)
        .await
        .unwrap()
        .unwrap();
    let new = NoteId::from_bytes([42; 16]);
    let mut request = Mutation {
        identity: identity(&fixture.scope, 42),
        preconditions: Preconditions {
            revision: Some(before.note.revision.clone()),
            ..Default::default()
        },
        input: MintAndPurge {
            old_note: old.clone(),
            expected_revision: before.note.revision,
            new_note: new.clone(),
            new_slug: Some("busy".into()),
            encrypted_carrier: format!(
                "---\nclass: encrypted-note\n---\n\x60\x60\x60age\n{ARMOR}\x60\x60\x60\n"
            ),
        },
    };
    let mut oversized = request.clone();
    oversized.identity = identity(&fixture.scope, 104);
    oversized.input.new_slug = Some("x".repeat(32 * 1024));
    assert!(supervisor.mint_and_purge(oversized).await.is_err());
    assert!(matches!(
        supervisor.mint_and_purge(request.clone()).await,
        Err(VaultError::Canonical(PortError::Domain(
            DomainError::PathConflict { .. }
        )))
    ));
    assert_eq!(fs::read_dir(&fixture.root).unwrap().count(), 2);
    supervisor.shutdown().await.unwrap();

    let renamed = fixture
        .store
        .rename_note(
            ctx.clone(),
            Mutation {
                identity: identity(&fixture.scope, 105),
                preconditions: Preconditions::default(),
                input: RenameNote {
                    note: other,
                    slug: "free".into(),
                    plan: None,
                    title: None,
                },
            },
        )
        .await
        .unwrap();
    let worker = fixture.start().await;
    let state = ready(&mut worker.status(), |_| true).await;
    assert_eq!(state.cursor, renamed.receipt.seq());
    assert_eq!(disk_id(&target), Some(old));
    assert!(
        fixture
            .store
            .read_vault_note(&ctx, &new)
            .await
            .unwrap()
            .is_none()
    );

    request.identity = identity(&fixture.scope, 106);
    fixture
        .store
        .writer_faults()
        .unwrap()
        .drop_commit_response_once
        .store(true, Ordering::SeqCst);
    assert!(worker.mint_and_purge(request.clone()).await.is_err());
    worker.shutdown().await.unwrap();
    let binding = fixture.store.vault_binding(&ctx).await.unwrap().unwrap();
    let journal = fixture
        .roots
        .data_root()
        .root()
        .join(format!("vault-notes-{}", binding.scope.space_id))
        .join(binding.generation.to_hex());
    let saved = fs::read_dir(&journal)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .find(|path| path.extension().is_some_and(|ext| ext == "mint"))
        .unwrap();
    let carrier_path = saved.with_extension("mint-carrier");
    assert_eq!(
        fs::read_to_string(&carrier_path).unwrap(),
        request.input.encrypted_carrier
    );
    assert!(!fs::read_dir(&fixture.root).unwrap().any(|entry| {
        entry
            .unwrap()
            .file_name()
            .to_string_lossy()
            .starts_with(".notarium-stage-")
    }));
    let worker = fixture.start().await;
    let state = ready(&mut worker.status(), |_| true).await;
    assert_eq!(disk_id(&target), Some(new.clone()));
    let replay = worker.mint_and_purge(request.clone()).await.unwrap();
    assert_eq!(state.cursor, replay.committed.receipt.seq());
    assert_eq!(replay.publication, ConversionPublication::Complete);
    worker.shutdown().await.unwrap();
    assert!(!saved.exists());

    // A crash between publishing the carrier and its record leaves no
    // admitted command. Restart removes the orphan without touching the vault.
    fs::write(&carrier_path, &request.input.encrypted_carrier).unwrap();
    let worker = fixture.start().await;
    let settled = ready(&mut worker.status(), |_| true).await;
    assert!(settled.conflicts.is_empty(), "{settled:?}");
    assert_eq!(settled.cursor, state.cursor);
    assert!(!saved.exists() && !carrier_path.exists());
    assert_eq!(disk_id(&target), Some(new));
    assert_eq!(
        worker.mint_and_purge(request).await.unwrap().publication,
        ConversionPublication::Complete
    );
    worker.shutdown().await.unwrap();
    fixture.runtime.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rejected_mint_recovery_allows_the_next_edit_to_the_bound_file() {
    const ARMOR: &str = include_str!("../../../notarium-syntax/tests/fixtures/age-v1.asc");
    let fixture = Fixture::open().await;
    let old = fixture.create("before", 101).await;
    let name = Path::new("before.md");
    let target = fixture.root.join(name);
    let worker = fixture.start().await;
    let before = ready(&mut worker.status(), |_| {
        disk_id(&target).as_ref() == Some(&old)
    })
    .await;
    worker.shutdown().await.unwrap();

    // Crash after the private request and ciphertext were saved, before writer admission.
    let ctx = context(&fixture.scope);
    let binding = fixture.store.vault_binding(&ctx).await.unwrap().unwrap();
    let original = fixture
        .store
        .vault_observation_for(&ctx, &binding, &old)
        .await
        .unwrap()
        .unwrap();
    let vault = fixture.roots.vault().unwrap();
    let plaintext = vault.read(name, 8192).unwrap().unwrap();
    let command = identity(&fixture.scope, 102);
    let cipher = format!("---\nclass: encrypted-note\n---\n```age\n{ARMOR}```\n");
    let key = blake3::hash(command.key.as_str().as_bytes()).to_hex();
    let record = fixture
        .roots
        .data_root()
        .root()
        .join(format!("vault-notes-{}", binding.scope.space_id))
        .join(binding.generation.to_hex())
        .join(format!("{key}.mint"));
    let prepared = serde_json::json!({
        "key": command.key, "scope": command.scope, "actor": command.actor,
        "hash": command.hash, "old": old,
        "new": NoteId::from_bytes([102; 16]), "base": original.revision,
        "requested_slug": null, "revision": original.revision, "lease": null,
        "lineage": null, "target": name, "old_file": plaintext.stamp,
        "cipher_digest": notarium_syntax::content_digest(&cipher),
    });
    let carrier_path = record.with_extension("mint-carrier");
    fs::write(&carrier_path, &cipher).unwrap();
    fs::write(&record, serde_json::to_vec(&prepared).unwrap()).unwrap();

    // A changed timestamp invalidates the prepared command. The bound file
    // still has its original identity and bytes.
    fs::File::open(&target)
        .unwrap()
        .set_modified(std::time::UNIX_EPOCH + Duration::from_secs(10_000))
        .unwrap();
    let worker = fixture.start().await;
    let rejected = ready(&mut worker.status(), |_| true).await;
    worker.shutdown().await.unwrap();
    assert_eq!(rejected.cursor, before.cursor);
    assert_eq!(fs::read(&target).unwrap(), plaintext.bytes);
    assert!(!record.exists() && !carrier_path.exists());

    let text = fs::read_to_string(&target).unwrap();
    fs::write(&target, text.replace("Initial words.", "Later edit.")).unwrap();
    let worker = fixture.start().await;
    let edited = ready(&mut worker.status(), |_| true).await;
    assert!(edited.conflicts.is_empty(), "{edited:?}");
    assert_eq!(edited.cursor.get(), before.cursor.get() + 1);
    let current = fixture
        .store
        .read_vault_note(&ctx, &old)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(current.carrier, "# Start\n\nLater edit.\n");
    assert_eq!(disk_id(&target), Some(old));
    worker.shutdown().await.unwrap();
    fixture.runtime.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn restart_submits_a_private_preparation_and_replays_its_receipt() {
    const ARMOR: &str = include_str!("../../../notarium-syntax/tests/fixtures/age-v1.asc");
    let fixture = Fixture::open().await;
    let old = fixture.create("before", 101).await;
    let target = Path::new("before.md");
    let worker = fixture.start().await;
    ready(&mut worker.status(), |_| {
        disk_id(&fixture.root.join(target)) == Some(old.clone())
    })
    .await;
    worker.shutdown().await.unwrap();

    let ctx = context(&fixture.scope);
    let binding = fixture.store.vault_binding(&ctx).await.unwrap().unwrap();
    let observation = fixture
        .store
        .vault_observation_for(&ctx, &binding, &old)
        .await
        .unwrap()
        .unwrap();
    let old_file = fixture
        .roots
        .vault()
        .unwrap()
        .read(target, 8192)
        .unwrap()
        .unwrap()
        .stamp;
    let new = NoteId::from_bytes([102; 16]);
    let command = identity(&fixture.scope, 102);
    let cipher = format!("---\nclass: encrypted-note\n---\n```age\n{ARMOR}```\n");
    let journal = fixture
        .roots
        .data_root()
        .root()
        .join(format!("vault-notes-{}", binding.scope.space_id))
        .join(binding.generation.to_hex());
    let key = blake3::hash(command.key.as_str().as_bytes()).to_hex();
    let record = journal.join(format!("{key}.mint"));
    let carrier_path = record.with_extension("mint-carrier");
    let prepared = serde_json::json!({
        "key": command.key, "scope": command.scope, "actor": command.actor, "hash": command.hash,
        "old": old, "new": new, "base": observation.revision, "requested_slug": null,
        "revision": observation.revision, "lease": null, "lineage": null, "target": target,
        "old_file": old_file, "cipher_digest": notarium_syntax::content_digest(&cipher),
    });
    fs::write(&carrier_path, &cipher).unwrap();
    fs::write(&record, serde_json::to_vec(&prepared).unwrap()).unwrap();
    assert_eq!(fs::read_dir(&fixture.root).unwrap().count(), 1);

    // A restart must recheck the recovery volume before submitting the
    // prepared command, even when the source stamp has not changed.
    use std::os::unix::fs::PermissionsExt;
    let recovery = fixture.roots.data_root().root().join("vault-recovery");
    fs::create_dir_all(&recovery).unwrap();
    fs::set_permissions(&recovery, fs::Permissions::from_mode(0o755)).unwrap();
    let before = fixture.store.vault_head(&ctx).await.unwrap();
    let worker = fixture.start().await;
    ready(&mut worker.status(), |_| true).await;
    worker.shutdown().await.unwrap();
    assert_eq!(fixture.store.vault_head(&ctx).await.unwrap(), before);
    assert!(
        fixture
            .store
            .read_vault_note(&ctx, &old)
            .await
            .unwrap()
            .is_some()
    );
    assert!(record.exists() && carrier_path.exists());
    fs::set_permissions(&recovery, fs::Permissions::from_mode(0o700)).unwrap();

    let worker = fixture.start().await;
    let state = ready(&mut worker.status(), |_| {
        disk_id(&fixture.root.join(target)) == Some(new.clone())
    })
    .await;
    assert!(!record.exists() && !carrier_path.exists());
    let replay = worker
        .mint_and_purge(Mutation {
            identity: command,
            preconditions: Preconditions {
                revision: Some(observation.revision.clone()),
                ..Default::default()
            },
            input: MintAndPurge {
                old_note: old,
                new_note: new,
                expected_revision: observation.revision,
                new_slug: None,
                encrypted_carrier: cipher,
            },
        })
        .await
        .unwrap();
    assert!(replay.committed.replayed);
    assert_eq!(replay.committed.receipt.seq(), state.cursor);
    assert_eq!(replay.publication, ConversionPublication::Complete);
    worker.shutdown().await.unwrap();
    fixture.runtime.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn conversion_refuses_a_readable_file_under_a_read_only_directory() {
    use std::os::unix::fs::PermissionsExt;
    const ARMOR: &str = include_str!("../../../notarium-syntax/tests/fixtures/age-v1.asc");
    let fixture = Fixture::open().await;
    let parent = fixture.root.join("restricted");
    fs::create_dir(&parent).unwrap();
    let target = parent.join("source.md");
    fs::write(&target, "# Source\n").unwrap();
    let worker = fixture.start().await;
    let before = ready(&mut worker.status(), |_| disk_id(&target).is_some()).await;
    let note = disk_id(&target).unwrap();
    let ctx = context(&fixture.scope);
    let base = fixture
        .store
        .read_vault_note(&ctx, &note)
        .await
        .unwrap()
        .unwrap();
    fs::set_permissions(&parent, fs::Permissions::from_mode(0o555)).unwrap();
    let probe = parent.join(".permission-probe");
    if fs::write(&probe, "").is_ok() {
        eprintln!("Skipping permission test: the process can write to a chmod-0555 directory");
        fs::set_permissions(&parent, fs::Permissions::from_mode(0o700)).unwrap();
        fs::remove_file(probe).unwrap();
        worker.shutdown().await.unwrap();
        fixture.runtime.shutdown().await.unwrap();
        return;
    }
    let new = NoteId::from_bytes([105; 16]);
    let result = worker
        .mint_and_purge(Mutation {
            identity: identity(&fixture.scope, 105),
            preconditions: Preconditions::default(),
            input: MintAndPurge {
                old_note: note.clone(),
                new_note: new.clone(),
                expected_revision: base.note.revision,
                new_slug: None,
                encrypted_carrier: format!("---\nclass: encrypted-note\n---\n```age\n{ARMOR}```\n"),
            },
        })
        .await;
    fs::set_permissions(&parent, fs::Permissions::from_mode(0o700)).unwrap();
    assert!(
        matches!(result, Err(notarium_vault::sync::VaultError::Filesystem(error))
        if error.kind() == std::io::ErrorKind::PermissionDenied)
    );
    assert_eq!(fixture.store.vault_head(&ctx).await.unwrap(), before.cursor);
    assert_eq!(disk_id(&target), Some(note));
    assert!(
        fixture
            .store
            .read_vault_note(&ctx, &new)
            .await
            .unwrap()
            .is_none()
    );
    worker.shutdown().await.unwrap();
    fixture.runtime.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn purging_an_unpublished_conversion_releases_the_old_path() {
    const ARMOR: &str = include_str!("../../../notarium-syntax/tests/fixtures/age-v1.asc");
    let fixture = Fixture::open().await;
    let old = fixture.create("before", 101).await;
    let target = fixture.root.join("before.md");
    let worker = fixture.start().await;
    ready(&mut worker.status(), |_| {
        disk_id(&target).as_ref() == Some(&old)
    })
    .await;
    worker.shutdown().await.unwrap();

    let saved = fixture.root.with_file_name("saved.md");
    fs::rename(&target, &saved).unwrap();
    let original = fs::read(&saved).unwrap();
    let ctx = context(&fixture.scope);
    let binding = fixture.store.vault_binding(&ctx).await.unwrap().unwrap();
    let base = fixture
        .store
        .vault_observation_for(&ctx, &binding, &old)
        .await
        .unwrap()
        .unwrap();
    let successor = NoteId::from_bytes([102; 16]);
    let cipher = format!("---\nclass: encrypted-note\n---\n```age\n{ARMOR}```\n");
    fixture
        .store
        .mint_and_purge(
            ctx.clone(),
            Mutation {
                identity: identity(&fixture.scope, 102),
                preconditions: Preconditions::default(),
                input: MintAndPurge {
                    old_note: old,
                    expected_revision: base.revision,
                    new_note: successor.clone(),
                    new_slug: None,
                    encrypted_carrier: cipher,
                },
            },
        )
        .await
        .unwrap();
    let worker = fixture.start().await;
    let blocked = ready(&mut worker.status(), |_| true).await;
    assert!(
        blocked
            .conflicts
            .iter()
            .any(|issue| issue.path == "before.md"
                && issue.reason == ConflictReason::UnresolvedPublication),
        "{blocked:?}"
    );
    assert!(!target.exists());
    worker.shutdown().await.unwrap();

    // Purging the successor turns the outstanding conversion into an
    // ordinary purge. The old name can be reused after a complete inventory.
    fixture
        .store
        .delete_note(
            ctx.clone(),
            Mutation {
                identity: identity(&fixture.scope, 103),
                preconditions: Preconditions::default(),
                input: DeleteNote {
                    note: successor,
                    disposition: DeleteDisposition::Purge,
                },
            },
        )
        .await
        .unwrap();
    let replacement = fixture.create("before", 104).await;
    let worker = fixture.start().await;
    let settled = ready(&mut worker.status(), |_| true).await;
    assert!(
        fixture
            .store
            .vault_handoffs_page(&ctx, &binding, None, 256)
            .await
            .unwrap()
            .is_empty()
    );
    assert_eq!(disk_id(&target), Some(replacement), "{settled:?}");
    assert!(settled.conflicts.is_empty(), "{settled:?}");
    assert_eq!(fs::read(&saved).unwrap(), original);
    worker.shutdown().await.unwrap();
    fixture.runtime.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn trash_before_publication_stamp_releases_a_new_file_for_its_successor() {
    replay_before_stamp(Install::Create, BeforeStamp::Trash).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn trash_before_publication_stamp_releases_a_replaced_file_for_its_successor() {
    replay_before_stamp(Install::Replace, BeforeStamp::Trash).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn converting_before_the_sql_stamp_replaces_the_installed_revision() {
    replay_before_stamp(Install::Replace, BeforeStamp::Convert).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn converting_before_the_sql_stamp_keeps_the_bound_source_of_a_move() {
    replay_before_stamp(Install::Move, BeforeStamp::Convert).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn conversion_before_the_sql_stamp_waits_for_the_original_writer() {
    replay_before_stamp(Install::Replace, BeforeStamp::ConvertWithWriter).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn conversion_before_the_sql_stamp_waits_for_the_moved_copy_writer() {
    replay_before_stamp(Install::Move, BeforeStamp::ConvertWithWriter).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn conversion_before_the_sql_stamp_waits_for_the_unreadable_moved_copy() {
    replay_before_stamp(Install::Move, BeforeStamp::ConvertWithUnreadableCopy).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn conversion_before_the_sql_stamp_waits_for_the_renamed_copy_to_return() {
    replay_before_stamp(Install::Move, BeforeStamp::ConvertWithRenamedCopy).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_displaced_replacement_cannot_be_imported_while_conversion_is_pending() {
    replay_before_stamp(Install::Replace, BeforeStamp::ConvertWithEditedCopy).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_displaced_move_cannot_be_imported_while_its_destination_is_occupied() {
    replay_before_stamp(Install::Move, BeforeStamp::ConvertWithEditedCopy).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn displaced_owner_is_rechecked_when_conversion_follows_disk_admission() {
    replay_before_stamp(Install::Move, BeforeStamp::ConvertDuringImport).await;
}

enum BeforeStamp {
    ConvertDuringImport,
    ConvertWithEditedCopy,
    Trash,
    Convert,
    ConvertWithWriter,
    ConvertWithUnreadableCopy,
    ConvertWithRenamedCopy,
}

async fn replay_before_stamp(kind: Install, change: BeforeStamp) {
    use notarium_core::ports::RenameNote;
    use notarium_core::ports::{ExternalObservation, ExternalObservationResult, ObservedContent};
    use std::os::unix::fs::PermissionsExt;

    let fixture = Fixture::open().await;
    let ctx = context(&fixture.scope);
    let target = Path::new("inbox.md");
    let vault = fixture.roots.vault().unwrap();
    let old = if !matches!(kind, Install::Create) {
        Some(fixture.create("inbox", 113).await)
    } else {
        None
    };
    let gate = if matches!(change, BeforeStamp::ConvertDuringImport) {
        let neighbor = fixture.create("neighbor", 119).await;
        Some(Arc::new(room_cases::PauseFirstPin::for_note(neighbor)))
    } else {
        None
    };
    let worker = fixture.start().await;
    ready(&mut worker.status(), |_| true).await;
    worker.shutdown().await.unwrap();
    let binding = fixture.store.vault_binding(&ctx).await.unwrap().unwrap();
    let original = vault.read(target, 8192).unwrap();
    let previous = original.as_ref().map(|file| &file.stamp);
    assert_eq!(previous.is_some(), old.is_some());
    let note = if let (Install::Move, Some(note)) = (&kind, &old) {
        fixture
            .store
            .rename_note(
                ctx.clone(),
                Mutation {
                    identity: identity(&fixture.scope, 114),
                    preconditions: Preconditions::default(),
                    input: RenameNote {
                        note: note.clone(),
                        slug: "after".into(),
                        plan: None,
                        title: None,
                    },
                },
            )
            .await
            .unwrap();
        note.clone()
    } else if let Some(note) = old {
        let prior = fixture
            .store
            .vault_observation_for(&ctx, &binding, &note)
            .await
            .unwrap()
            .unwrap();
        let body = "# Updated before confirmation\n";
        let result = fixture
            .store
            .accept_external_observation(
                ctx.clone(),
                Mutation {
                    identity: identity(&fixture.scope, 114),
                    preconditions: Preconditions::default(),
                    input: ExternalObservation {
                        note: note.clone(),
                        base_revision: prior.revision,
                        observed_digest: notarium_syntax::content_digest(body),
                        disk_identity: prior.file.identity,
                        content: ObservedContent::Carrier(body.into()),
                    },
                },
            )
            .await
            .unwrap();
        assert!(matches!(result, ExternalObservationResult::Committed(_)));
        note
    } else {
        fixture.create("inbox", 113).await
    };
    let head = fixture
        .store
        .read_vault_note(&ctx, &note)
        .await
        .unwrap()
        .unwrap();
    let (destination, expected, retire, mode) = match kind {
        Install::Move => {
            let prior = previous.unwrap();
            (
                Path::new("after.md"),
                None,
                Some((target, prior)),
                PublishMode::Retiring(target, prior),
            )
        }
        _ => (target, previous, None, PublishMode::Regular),
    };
    let (record, slot, staged) =
        stage_note(&fixture, &binding, destination, &head, expected, retire);
    let open_editor = || {
        fs::File::options()
            .write(true)
            .open(fixture.root.join(destination))
            .unwrap()
    };
    let with_writer = matches!(change, BeforeStamp::ConvertWithWriter);
    let mut editor = (with_writer && matches!(kind, Install::Replace)).then(open_editor);
    let installed = vault
        .publish(destination, &slot, expected, &staged, mode)
        .unwrap();
    let Publication::Applied { displaced, .. } = installed else {
        panic!("expected installation before the simulated crash");
    };
    assert_eq!(displaced.is_some(), expected.is_some());
    if with_writer && matches!(kind, Install::Move) {
        editor = Some(open_editor());
    }

    // Crash after the rename, before SQL acknowledges the installed inode.
    let moved = fixture.root.join(destination);
    let draft = fixture.root.join("draft.md");
    let edited = "# Unsaved changes in an older editor window\n";
    if let Some(gate) = gate {
        fs::write(&moved, edited).unwrap();
        fs::rename(&moved, &draft).unwrap();
        fs::write(&moved, "# Already occupied\n").unwrap();
        // All candidates have been checked before the first move. Its
        // name sorts before draft.md, so the import is still outstanding.
        fs::rename(fixture.root.join("neighbor.md"), fixture.root.join("a.md")).unwrap();
        let request = local_conversion_request(&fixture, &note).await;
        let worker = fixture.start_with_collaboration(Some(gate.clone())).await;
        gate.wait().await;
        fixture
            .store
            .mint_and_purge(ctx.clone(), request)
            .await
            .unwrap();
        gate.release();
        let state = ready(&mut worker.status(), |_| true).await;
        assert!(
            fixture
                .store
                .vault_observation_at(&ctx, &binding, "draft.md")
                .await
                .unwrap()
                .is_none(),
            "{state:?}"
        );
        assert!(
            state.conflicts.iter().any(|issue| issue.path == "draft.md"
                && issue.reason == ConflictReason::ClaimedPurgedIdentity),
            "{state:?}"
        );
        assert_eq!(fs::read_to_string(&draft).unwrap(), edited);
        worker.shutdown().await.unwrap();
        fixture.runtime.shutdown().await.unwrap();
        return;
    }
    let convert = !matches!(change, BeforeStamp::Trash);
    let (successor, replay) = if convert {
        const ARMOR: &str = include_str!("../../../notarium-syntax/tests/fixtures/age-v1.asc");
        let successor = NoteId::from_bytes([118; 16]);
        let cipher = format!("---\nclass: encrypted-note\n---\n```age\n{ARMOR}```\n");
        let request = Mutation {
            identity: identity(&fixture.scope, 118),
            preconditions: Preconditions::default(),
            input: MintAndPurge {
                old_note: note,
                expected_revision: head.note.revision,
                new_note: successor.clone(),
                new_slug: None,
                encrypted_carrier: cipher,
            },
        };
        fixture
            .store
            .mint_and_purge(ctx.clone(), request.clone())
            .await
            .unwrap();
        (successor, Some(request))
    } else {
        fixture
            .store
            .delete_note(
                ctx.clone(),
                Mutation {
                    identity: identity(&fixture.scope, 116),
                    preconditions: Preconditions::default(),
                    input: DeleteNote {
                        note,
                        disposition: DeleteDisposition::Trash,
                    },
                },
            )
            .await
            .unwrap();
        (fixture.create("inbox", 117).await, None)
    };
    let through = fixture.store.vault_head(&ctx).await.unwrap();
    if matches!(change, BeforeStamp::ConvertWithEditedCopy) {
        fs::write(&moved, edited).unwrap();
        fs::rename(&moved, &draft).unwrap();
        if matches!(kind, Install::Move) {
            fs::write(&moved, "# Already occupied\n").unwrap();
        }
    } else if matches!(change, BeforeStamp::ConvertWithRenamedCopy) {
        // The installed plaintext left its destination before the first recovery.
        fs::rename(&moved, &draft).unwrap();
    } else if matches!(change, BeforeStamp::ConvertWithUnreadableCopy) {
        assert_eq!(fs::read(&moved).unwrap(), original.as_ref().unwrap().bytes);
        fs::set_permissions(&moved, fs::Permissions::from_mode(0o000)).unwrap();
        match fs::read(&moved) {
            Err(error) => assert_eq!(error.kind(), std::io::ErrorKind::PermissionDenied),
            Ok(_) => {
                eprintln!("Skipping permission test: the process can read a chmod-000 file");
                fs::set_permissions(&moved, fs::Permissions::from_mode(0o600)).unwrap();
                fixture.runtime.shutdown().await.unwrap();
                return;
            }
        }
    }
    let mut worker = fixture.start().await;
    let mut status = worker.status();
    let state = tokio::time::timeout(Duration::from_secs(8), ready(&mut status, |_| true))
        .await
        .expect("recovery should settle with the successor in place");
    if matches!(change, BeforeStamp::ConvertWithEditedCopy) {
        assert!(
            state.conflicts.iter().any(|issue| issue.path == "draft.md"
                && issue.reason == ConflictReason::ClaimedPurgedIdentity),
            "{state:?}"
        );
        assert_eq!(fs::read_to_string(&draft).unwrap(), edited);
        assert_eq!(state.cursor, through);
        assert_eq!(fixture.store.vault_head(&ctx).await.unwrap(), through);
        assert!(record.exists());
        worker.shutdown().await.unwrap();
        fixture.runtime.shutdown().await.unwrap();
        return;
    }
    assert_eq!(state.cursor, through);
    if matches!(change, BeforeStamp::ConvertWithRenamedCopy) {
        let request = replay.unwrap();
        let pending = worker.mint_and_purge(request.clone()).await.unwrap();
        assert_eq!(pending.committed.receipt.seq(), through);
        assert_eq!(pending.publication, ConversionPublication::CleanupPending);
        assert_eq!(disk_id(&fixture.root.join(target)), Some(successor.clone()));
        let retained = vault.read(Path::new("draft.md"), 8192).unwrap().unwrap();
        assert_eq!(retained.stamp, staged);
        assert_eq!(retained.bytes, original.unwrap().bytes);
        assert!(record.with_extension("capture").exists());

        // Return the same inode to its journaled slot. Receipt replay can
        // now verify disposal without a second canonical mutation.
        fs::rename(&draft, fixture.root.join(&slot)).unwrap();
        let complete = worker.mint_and_purge(request).await.unwrap();
        assert_eq!(complete.committed.receipt.seq(), through);
        assert_eq!(complete.publication, ConversionPublication::Complete);
        assert_eq!(fixture.store.vault_head(&ctx).await.unwrap(), through);
        assert!(!record.with_extension("capture").exists());
        assert_eq!(fs::read_dir(&fixture.root).unwrap().count(), 1);
    } else if matches!(change, BeforeStamp::ConvertWithUnreadableCopy) {
        let request = replay.unwrap();
        let pending = worker.mint_and_purge(request.clone()).await.unwrap();
        assert_eq!(pending.committed.receipt.seq(), through);
        assert_ne!(pending.publication, ConversionPublication::Complete);
        wait_for_quiet(&mut status).await;
        assert!(moved.exists());

        // The permission change alone must resume cleanup before the next receipt replay.
        fs::set_permissions(&moved, fs::Permissions::from_mode(0o600)).unwrap();
        let settled = tokio::time::timeout(
            Duration::from_secs(8),
            ready(&mut status, |state| {
                state.conflicts.is_empty()
                    && !moved.exists()
                    && disk_id(&fixture.root.join(target)).as_ref() == Some(&successor)
            }),
        )
        .await
        .unwrap_or_else(|_| panic!("the moved copy was not retired: {:?}", status.borrow()));
        assert_eq!(settled.cursor, through);
        let complete = worker.mint_and_purge(request).await.unwrap();
        assert_eq!(complete.committed.receipt.seq(), through);
        assert_eq!(complete.publication, ConversionPublication::Complete);
    } else if let (Some(writer), Some(request)) = (editor, replay) {
        let [issue] = state.conflicts.as_slice() else {
            panic!("expected only the original plaintext capture: {state:?}");
        };
        assert_eq!(issue.reason, ConflictReason::CaptureUnverified);
        let parked = issue.preserved_path.as_ref().unwrap();
        assert_eq!(fs::read(parked).unwrap(), original.unwrap().bytes);
        if matches!(kind, Install::Replace) {
            assert_eq!(
                vault.recovered_capture(&slot).unwrap().as_ref(),
                Some(parked)
            );
        }

        let pending = worker.mint_and_purge(request.clone()).await.unwrap();
        assert_eq!(pending.committed.receipt.seq(), through);
        assert_eq!(pending.publication, ConversionPublication::CleanupPending);
        assert!(parked.exists());
        worker.shutdown().await.unwrap();
        worker = fixture.start().await;
        let restarted = ready(&mut worker.status(), |_| true).await;
        assert_eq!(restarted.conflicts, state.conflicts);
        drop(writer);
        let complete = worker.mint_and_purge(request).await.unwrap();
        assert_eq!(complete.committed.receipt.seq(), through);
        assert_eq!(complete.publication, ConversionPublication::Complete);
        assert!(!parked.exists() && !record.with_extension("capture").exists());
        assert_eq!(fs::read_dir(&fixture.root).unwrap().count(), 1);
    } else {
        assert!(state.conflicts.is_empty(), "{state:?}");
    }
    assert_eq!(disk_id(&fixture.root.join(target)), Some(successor.clone()));
    let current = fixture
        .store
        .vault_observation_at(&ctx, &binding, "inbox.md")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(current.note, successor);
    let published = vault.read(target, 8192).unwrap().unwrap();
    assert_eq!(current.file.digest, published.stamp.digest);
    if convert {
        assert!(
            fixture
                .store
                .vault_handoffs_page(&ctx, &binding, None, 256)
                .await
                .unwrap()
                .is_empty()
        );
        let head = fixture
            .store
            .read_vault_note(&ctx, &successor)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(head.class, DocClass::EncryptedNote);
        assert_eq!(
            published.bytes,
            carrier::materialize(&head.carrier, head.class, &successor)
                .unwrap()
                .as_bytes()
        );
        assert!(!fixture.root.join("after.md").exists());
    }
    assert!(!record.exists() && !fixture.root.join(&slot).exists());
    assert!(vault.recovered_capture(&slot).unwrap().is_none());
    worker.shutdown().await.unwrap();
    fixture.runtime.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unstaged_replacement_releases_a_matching_file_for_the_next_edit() {
    replay_matching_replacement(false).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn staged_replacement_releases_a_matching_file_for_the_next_edit() {
    replay_matching_replacement(true).await;
}

async fn replay_matching_replacement(staged: bool) {
    let fixture = Fixture::open().await;
    let (head, projected, record) = interrupted_replacement(&fixture, "# Original\n", staged).await;
    let file = fixture.root.join("inbox.md");
    fs::write(&file, &projected).unwrap();
    let worker = fixture.start().await;
    let mut status = worker.status();
    let recovered = ready(&mut status, |_| true).await;
    assert!(recovered.conflicts.is_empty(), "{recovered:?}");
    assert_eq!(fs::read_to_string(&file).unwrap(), projected);

    fs::write(&file, projected.replace("Canonical", "Later edit")).unwrap();
    let edited = ready(&mut status, |state| {
        state.work.parsed_carriers > recovered.work.parsed_carriers
    })
    .await;
    assert_eq!(
        edited.cursor.get(),
        recovered.cursor.get() + 1,
        "{edited:?}"
    );
    assert!(edited.conflicts.is_empty(), "{edited:?}");
    let current = fixture
        .store
        .read_vault_note(&context(&fixture.scope), &head.note)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(current.carrier, "# Later edit\n");
    assert_eq!(disk_id(&file), Some(head.note));
    assert!(!record.exists());
    assert_eq!(fs::read_dir(&fixture.root).unwrap().count(), 1);
    worker.shutdown().await.unwrap();
    fixture.runtime.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unstaged_replacement_preserves_diverged_ciphertext_and_publishes_the_head() {
    replay_diverged_replacement(false).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn staged_replacement_preserves_diverged_ciphertext_and_publishes_the_head() {
    replay_diverged_replacement(true).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unstamped_conflict_copy_stage_is_reused() {
    replay_diverged_replacement_with_copy(false, Some(false)).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn missing_conflict_copy_stage_is_replaced_without_an_unlocated_capture() {
    replay_diverged_replacement_with_copy(false, Some(true)).await;
}

async fn replay_diverged_replacement(staged: bool) {
    replay_diverged_replacement_with_copy(staged, None).await;
}

async fn replay_diverged_replacement_with_copy(staged: bool, interrupted_copy: Option<bool>) {
    const ARMOR: &str = include_str!("../../../notarium-syntax/tests/fixtures/age-v1.asc");
    const OTHER: &str = include_str!("../fixtures/offline-conflict.asc");
    let fixture = Fixture::open().await;
    let original = format!("---\nclass: encrypted-note\n---\n# Original\n\n```age\n{ARMOR}```\n");
    let (head, projected, record) = interrupted_replacement(&fixture, &original, staged).await;
    let file = fixture.root.join("inbox.md");
    let external = fs::read_to_string(&file).unwrap().replace(ARMOR, OTHER);
    fs::write(&file, &external).unwrap();
    let copy = carrier::conflict_filename("inbox", &head.revision).unwrap();
    let conflict = fixture.root.join(copy.as_str());

    let prior_stage = if let Some(missing) = interrupted_copy {
        let ctx = context(&fixture.scope);
        let binding = fixture.store.vault_binding(&ctx).await.unwrap().unwrap();
        let current = fixture
            .store
            .read_vault_note(&ctx, &head.note)
            .await
            .unwrap()
            .unwrap();
        let operation = ContentDigest::from_bytes([27; 32]);
        let name = Path::new(copy.as_str());
        let slot = VaultDir::operation_slot(name, &operation.to_hex()).unwrap();
        let stage = fixture
            .roots
            .vault()
            .unwrap()
            .stage(name, &slot, external.as_bytes())
            .unwrap();
        let intent = serde_json::json!({
            "scope": binding.scope, "generation": binding.generation, "id": operation,
            "target": name, "disposing": false, "action": { "Publish": {
                "desired": { "ancestors": [], "note": head.note, "revision": head.revision,
                    "carrier_digest": current.carrier_digest, "disk_digest": stage.digest, "conversion_path": null },
                "purpose": "ConflictCopy", "expected": null,
                "staged": missing.then_some(&stage), "retire": null, "abandoned": false,
            }}
        });
        let path = record.with_file_name(format!("{}.intent", operation.to_hex()));
        fs::write(&path, serde_json::to_vec(&intent).unwrap()).unwrap();
        if missing {
            fs::remove_file(fixture.root.join(slot)).unwrap();
        }
        Some((missing, stage.identity, path))
    } else {
        None
    };

    for _ in 0..2 {
        let worker = fixture.start().await;
        let recovered = ready(&mut worker.status(), |_| true).await;
        assert_eq!(fs::read_to_string(&conflict).unwrap(), external);
        assert_eq!(
            fs::read_to_string(&file).unwrap(),
            projected,
            "{recovered:?}"
        );
        let [issue] = recovered.conflicts.as_slice() else {
            panic!("expected only the ciphertext conflict: {recovered:?}");
        };
        assert_eq!(issue.path, "inbox.md");
        assert_eq!(issue.reason, ConflictReason::CiphertextConflict);
        assert_eq!(
            issue.preserved_path.as_deref(),
            Some(Path::new(copy.as_str()))
        );
        if let Some((missing, identity, path)) = &prior_stage {
            assert!(!path.exists());
            if !missing {
                let copied = fixture
                    .roots
                    .vault()
                    .unwrap()
                    .read(Path::new(copy.as_str()), 8192)
                    .unwrap()
                    .unwrap();
                assert_eq!(&copied.stamp.identity, identity);
            }
        }
        assert!(!record.exists());
        assert_eq!(fs::read_dir(&fixture.root).unwrap().count(), 2);
        worker.shutdown().await.unwrap();
    }
    fixture.runtime.shutdown().await.unwrap();
}

async fn interrupted_replacement(
    fixture: &Fixture,
    original: &str,
    staged: bool,
) -> (notarium_core::ports::NoteRevision, String, PathBuf) {
    use notarium_core::ports::{ExternalObservation, ExternalObservationResult, ObservedContent};
    use notarium_syntax::content_digest;

    let target = Path::new("inbox.md");
    let file = fixture.root.join(target);
    fs::write(&file, original).unwrap();
    let worker = fixture.start().await;
    ready(&mut worker.status(), |_| disk_id(&file).is_some()).await;
    worker.shutdown().await.unwrap();
    let note = disk_id(&file).unwrap();
    let ctx = context(&fixture.scope);
    let binding = fixture.store.vault_binding(&ctx).await.unwrap().unwrap();
    let prior = fixture
        .store
        .vault_observation_for(&ctx, &binding, &note)
        .await
        .unwrap()
        .unwrap();
    let vault = fixture.roots.vault().unwrap();
    let expected = vault.read(target, 8192).unwrap().unwrap().stamp;
    let updated = original.replace("Original", "Canonical");
    let class = carrier::inspect(&updated).unwrap().class;
    let projected = carrier::materialize(&updated, class, &note).unwrap();
    let carrier_digest = content_digest(&updated);
    let result = fixture
        .store
        .accept_external_observation(
            ctx,
            Mutation {
                identity: identity(&fixture.scope, 114),
                preconditions: Preconditions::default(),
                input: ExternalObservation {
                    note: note.clone(),
                    base_revision: prior.revision,
                    observed_digest: carrier_digest,
                    disk_identity: prior.file.identity,
                    content: ObservedContent::Carrier(updated),
                },
            },
        )
        .await
        .unwrap();
    let ExternalObservationResult::Committed(committed) = result else {
        panic!("expected a new canonical revision");
    };

    // Crash before creating the stage or after recording its exact stamp.
    // In both cases an editor can still save the original file before exchange.
    let operation = ContentDigest::from_bytes([115; 32]);
    let stage = staged.then(|| {
        let slot = VaultDir::operation_slot(target, &operation.to_hex()).unwrap();
        vault.stage(target, &slot, projected.as_bytes()).unwrap()
    });
    let record = fixture
        .roots
        .data_root()
        .root()
        .join(format!("vault-notes-{}", binding.scope.space_id))
        .join(binding.generation.to_hex())
        .join(format!("{}.intent", operation.to_hex()));
    let intent = serde_json::json!({
        "scope": binding.scope, "generation": binding.generation, "id": operation, "target": target,
        "disposing": false,
        "action": { "Publish": {
            "desired": { "ancestors": [], "note": note, "revision": committed.value.revision,
                "carrier_digest": carrier_digest, "disk_digest": content_digest(&projected), "conversion_path": null },
            "purpose": "Note", "expected": expected, "staged": stage,
            "retire": null, "abandoned": false,
        }}
    });
    fs::write(&record, serde_json::to_vec(&intent).unwrap()).unwrap();
    (committed.value, projected, record)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn restart_retires_the_source_of_a_confirmed_rename_once() {
    replay_confirmed_publication(Install::Move).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_edit_after_the_first_publication_commit_is_not_blocked_by_its_intent() {
    replay_confirmed_publication(Install::Create).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_edit_after_a_replacement_commit_also_retires_the_displaced_file() {
    replay_confirmed_publication(Install::Replace).await;
}

enum Install {
    Create,
    Move,
    Replace,
}

async fn replay_confirmed_publication(kind: Install) {
    use notarium_vault::filesystem::Withdrawal;

    let fixture = Fixture::open().await;
    let note = fixture.create("after", 110).await;
    let source = Path::new("before.md");
    let target = Path::new("after.md");
    let worker = fixture.start().await;
    let state = ready(&mut worker.status(), |_| {
        disk_id(&fixture.root.join(target)).as_ref() == Some(&note)
    })
    .await;
    worker.shutdown().await.unwrap();

    // The destination is installed and its observation has committed in SQL.
    // Reconstruct the two durable intents at the handoff to source cleanup.
    let ctx = context(&fixture.scope);
    let binding = fixture.store.vault_binding(&ctx).await.unwrap().unwrap();
    let observed = fixture
        .store
        .vault_observation_for(&ctx, &binding, &note)
        .await
        .unwrap()
        .unwrap();
    let vault = fixture.roots.vault().unwrap();
    let installed = vault.read(target, 8192).unwrap().unwrap();
    let journal = fixture
        .roots
        .data_root()
        .root()
        .join(format!("vault-notes-{}", binding.scope.space_id))
        .join(binding.generation.to_hex());
    let publish = ContentDigest::from_bytes([111; 32]);
    let withdraw = ContentDigest::from_bytes([112; 32]);
    let parent = journal.join(format!("{}.intent", publish.to_hex()));
    let child = journal.join(format!("{}.intent", withdraw.to_hex()));
    let slot = VaultDir::operation_slot(source, &withdraw.to_hex()).unwrap();

    // Crash before retiring the publication, after retiring it, or after
    // moving the source into the withdrawal slot.
    for (parent_pending, moved, edited) in [
        (true, false, false),
        (false, false, false),
        (false, true, false),
        (true, false, true),
    ] {
        let original = if matches!(kind, Install::Move) {
            fs::write(fixture.root.join(source), &installed.bytes).unwrap();
            Some(vault.read(source, 8192).unwrap().unwrap().stamp)
        } else if edited {
            None
        } else {
            continue;
        };
        let record = |id, path: &Path, action| {
            serde_json::to_vec(&serde_json::json!({
                "scope": binding.scope,
                "generation": binding.generation,
                "id": id,
                "target": path,
                "disposing": false,
                "action": action,
            }))
            .unwrap()
        };
        let stage_slot = VaultDir::operation_slot(target, &publish.to_hex()).unwrap();
        let expected = if matches!(kind, Install::Replace) {
            Some(
                vault
                    .stage(target, &stage_slot, b"# Prior version")
                    .unwrap(),
            )
        } else {
            None
        };
        if parent_pending {
            let action = serde_json::json!({"Publish": {
                "desired": { "ancestors": [], "note": note, "revision": observed.revision,
                    "carrier_digest": observed.carrier_digest, "disk_digest": installed.stamp.digest, "conversion_path": null },
                "purpose": "Note", "expected": expected, "staged": installed.stamp,
                "retire": original.as_ref().map(|stamp| (source, stamp)), "abandoned": false,
            }});
            fs::write(&parent, record(publish, target, action)).unwrap();
        }
        let action =
            serde_json::json!({"Withdraw": {"expected": original, "owner": {"Note": note}}});
        if edited {
            // A user saved the destination after the SQL stamp committed
            // but before publication cleanup began.
            let text = fs::read_to_string(fixture.root.join(target)).unwrap();
            fs::write(
                fixture.root.join(target),
                text.replace("Initial words.", "Later edit."),
            )
            .unwrap();
        } else {
            fs::write(&child, record(withdraw, source, action)).unwrap();
        }
        if moved {
            assert!(matches!(
                vault
                    .withdraw(source, &slot, original.as_ref().unwrap())
                    .unwrap(),
                Withdrawal::Captured(_)
            ));
        }

        let worker = fixture.start().await;
        let recovered = ready(&mut worker.status(), |_| true).await;
        assert!(recovered.conflicts.is_empty(), "{recovered:?}");
        if edited {
            assert_eq!(recovered.cursor.get(), state.cursor.get() + 1);
            let current = fixture
                .store
                .read_vault_note(&ctx, &note)
                .await
                .unwrap()
                .unwrap();
            assert!(current.carrier.contains("Later edit."));
        } else {
            assert_eq!(recovered.cursor, state.cursor);
        }
        assert!(!parent.exists() && !child.exists());
        assert!(!fixture.root.join(&stage_slot).exists());
        assert!(!fixture.root.join(source).exists() && !fixture.root.join(&slot).exists());
        if !edited {
            assert_eq!(
                fs::read(fixture.root.join(target)).unwrap(),
                installed.bytes
            );
        }
        assert_eq!(disk_id(&fixture.root.join(target)).as_ref(), Some(&note));
        worker.shutdown().await.unwrap();
    }
    fixture.runtime.shutdown().await.unwrap();
}

#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unstamped_no_replace_stage_is_cleaned_after_offline_purge() {
    use notarium_vault::filesystem::VaultDir;

    let fixture = Fixture::open().await;
    let old = fixture.create("secret", 220).await;
    let ctx = context(&fixture.scope);
    let head = fixture
        .store
        .read_vault_note(&ctx, &old)
        .await
        .unwrap()
        .unwrap();
    let worker = fixture.start().await;
    let target = Path::new("secret.md");
    ready(&mut worker.status(), |_| {
        disk_id(&fixture.root.join(target)) == Some(old.clone())
    })
    .await;
    worker.shutdown().await.unwrap();

    // Simulate a crash after staging a new copy (`expected: None`) before
    // `save_intent` recorded `staged: Some(...)`, followed by an offline purge.
    let binding = fixture.store.vault_binding(&ctx).await.unwrap().unwrap();
    let vault = fixture.roots.vault().unwrap();
    let copy_target = Path::new("moved-secret.md");
    let operation = ContentDigest::from_bytes([221; 32]);
    let slot = VaultDir::operation_slot(copy_target, &operation.to_hex()).unwrap();
    let projected = carrier::materialize(&head.carrier, DocClass::UserDoc, &old).unwrap();
    let staged = vault
        .stage(copy_target, &slot, projected.as_bytes())
        .unwrap();
    let record = fixture
        .roots
        .data_root()
        .root()
        .join(format!("vault-notes-{}", binding.scope.space_id))
        .join(binding.generation.to_hex())
        .join(format!("{}.intent", operation.to_hex()));
    let intent = serde_json::json!({
        "scope": binding.scope,
        "generation": binding.generation,
        "id": operation,
        "target": copy_target,
        "disposing": false,
        "action": { "Publish": {
            "desired": { "ancestors": [], "note": old, "revision": head.note.revision,
                "carrier_digest": head.carrier_digest, "disk_digest": staged.digest, "conversion_path": null },
            "purpose": "Note", "expected": null, "staged": null,
            "retire": null, "abandoned": false,
        }}
    });
    fs::write(&record, serde_json::to_vec(&intent).unwrap()).unwrap();

    fixture
        .store
        .delete_note(
            ctx.clone(),
            Mutation {
                identity: identity(&fixture.scope, 222),
                preconditions: Preconditions::default(),
                input: DeleteNote {
                    note: old,
                    disposition: DeleteDisposition::Purge,
                },
            },
        )
        .await
        .unwrap();

    let worker = fixture.start().await;
    let recovered = ready(&mut worker.status(), |state| state.conflicts.is_empty()).await;
    assert!(recovered.conflicts.is_empty(), "{recovered:?}");
    assert!(!record.exists());
    assert!(!fixture.root.join(&slot).exists());
    assert!(!fixture.root.join(target).exists());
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

#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unstamped_replacement_stage_completes_offline_conversion_on_first_restart() {
    use notarium_core::ports::{ExternalObservation, ExternalObservationResult, ObservedContent};
    use notarium_vault::filesystem::VaultDir;

    const ARMOR: &str = include_str!("../../../notarium-syntax/tests/fixtures/age-v1.asc");
    let fixture = Fixture::open().await;
    let old = fixture.create("before", 223).await;
    let worker = fixture.start().await;
    let target = Path::new("before.md");
    ready(&mut worker.status(), |_| {
        disk_id(&fixture.root.join(target)) == Some(old.clone())
    })
    .await;
    worker.shutdown().await.unwrap();

    let ctx = context(&fixture.scope);
    let binding = fixture.store.vault_binding(&ctx).await.unwrap().unwrap();
    let vault = fixture.roots.vault().unwrap();
    let original = vault.read(target, 8192).unwrap().unwrap();
    let base = fixture
        .store
        .read_vault_note(&ctx, &old)
        .await
        .unwrap()
        .unwrap();

    // Advance rev 2, stage rev 2 without recording `staged`, then convert rev 2 offline.
    let rev2_body = "# Revised plaintext\n";
    let rev2_digest = ContentDigest::from_bytes(*blake3::hash(rev2_body.as_bytes()).as_bytes());
    let ExternalObservationResult::Committed(rev2) = fixture
        .store
        .accept_external_observation(
            ctx.clone(),
            Mutation {
                identity: identity(&fixture.scope, 224),
                preconditions: Preconditions::default(),
                input: ExternalObservation {
                    note: old.clone(),
                    base_revision: base.note.revision,
                    observed_digest: rev2_digest,
                    disk_identity: ContentDigest::from_bytes([224; 32]),
                    content: ObservedContent::Carrier(rev2_body.into()),
                },
            },
        )
        .await
        .unwrap()
    else {
        panic!("expected rev 2 commit");
    };
    let projected = carrier::materialize(rev2_body, DocClass::UserDoc, &old).unwrap();
    let operation = ContentDigest::from_bytes([225; 32]);
    let slot = VaultDir::operation_slot(target, &operation.to_hex()).unwrap();
    let staged = vault.stage(target, &slot, projected.as_bytes()).unwrap();
    let record = fixture
        .roots
        .data_root()
        .root()
        .join(format!("vault-notes-{}", binding.scope.space_id))
        .join(binding.generation.to_hex())
        .join(format!("{}.intent", operation.to_hex()));
    let intent = serde_json::json!({
        "scope": binding.scope,
        "generation": binding.generation,
        "id": operation,
        "target": target,
        "disposing": false,
        "action": { "Publish": {
            "desired": { "ancestors": [], "note": old, "revision": rev2.value.revision,
                "carrier_digest": rev2_digest, "disk_digest": staged.digest, "conversion_path": null },
            "purpose": "Note", "expected": original.stamp, "staged": null,
            "retire": null, "abandoned": false,
        }}
    });
    fs::write(&record, serde_json::to_vec(&intent).unwrap()).unwrap();

    let successor = NoteId::from_bytes([226; 16]);
    let cipher = format!("---\nclass: encrypted-note\n---\n```age\n{ARMOR}```\n");
    fixture
        .store
        .mint_and_purge(
            ctx.clone(),
            Mutation {
                identity: identity(&fixture.scope, 226),
                preconditions: Preconditions {
                    revision: Some(rev2.value.revision.clone()),
                    ..Default::default()
                },
                input: MintAndPurge {
                    old_note: old,
                    expected_revision: rev2.value.revision,
                    new_note: successor.clone(),
                    new_slug: None,
                    encrypted_carrier: cipher.clone(),
                },
            },
        )
        .await
        .unwrap();

    // A single restart must clean the unstamped stage and finish conversion without stalling.
    let worker = fixture.start().await;
    let recovered = ready(&mut worker.status(), |state| {
        state.conflicts.is_empty() && disk_id(&fixture.root.join(target)) == Some(successor.clone())
    })
    .await;
    assert!(recovered.conflicts.is_empty(), "{recovered:?}");
    assert!(!record.exists());
    assert!(!fixture.root.join(&slot).exists());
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

#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn abandoned_conversion_transfers_installed_witness_to_withdrawal_on_offline_purge() {
    use notarium_vault::filesystem::VaultDir;

    const ARMOR: &str = include_str!("../../../notarium-syntax/tests/fixtures/age-v1.asc");
    let fixture = Fixture::open().await;
    let old = fixture.create("secret", 227).await;
    let worker = fixture.start().await;
    let target = Path::new("secret.md");
    let file = fixture.root.join(target);
    ready(&mut worker.status(), |_| {
        disk_id(&file) == Some(old.clone())
    })
    .await;
    worker.shutdown().await.unwrap();

    let ctx = context(&fixture.scope);
    let binding = fixture.store.vault_binding(&ctx).await.unwrap().unwrap();
    let base = fixture
        .store
        .read_vault_note(&ctx, &old)
        .await
        .unwrap()
        .unwrap();

    // Replace secret.md on disk with a newer plaintext inode S1 (while SQL still
    // holds S0), convert old -> successor, persist the Conversion intent holding
    // transferred expected=S1, then purge successor offline.
    let s1_body =
        carrier::materialize("# Updated secret plaintext\n", DocClass::UserDoc, &old).unwrap();
    let tmp = fixture.root.join("s1.tmp");
    fs::write(&tmp, &s1_body).unwrap();
    fs::rename(&tmp, &file).unwrap();
    let vault = fixture.roots.vault().unwrap();
    let s1 = vault.read(target, 8192).unwrap().unwrap().stamp;

    let successor = NoteId::from_bytes([228; 16]);
    let cipher = format!("---\nclass: encrypted-note\n---\n```age\n{ARMOR}```\n");
    let converted = fixture
        .store
        .mint_and_purge(
            ctx.clone(),
            Mutation {
                identity: identity(&fixture.scope, 228),
                preconditions: Preconditions {
                    revision: Some(base.note.revision.clone()),
                    ..Default::default()
                },
                input: MintAndPurge {
                    old_note: old.clone(),
                    expected_revision: base.note.revision,
                    new_note: successor.clone(),
                    new_slug: None,
                    encrypted_carrier: cipher.clone(),
                },
            },
        )
        .await
        .unwrap();

    let conv_bytes = carrier::materialize(&cipher, DocClass::EncryptedNote, &successor).unwrap();
    let operation = ContentDigest::from_bytes([229; 32]);
    let slot = VaultDir::operation_slot(target, &operation.to_hex()).unwrap();
    let staged = vault.stage(target, &slot, conv_bytes.as_bytes()).unwrap();
    let record = fixture
        .roots
        .data_root()
        .root()
        .join(format!("vault-notes-{}", binding.scope.space_id))
        .join(binding.generation.to_hex())
        .join(format!("{}.intent", operation.to_hex()));
    let intent = serde_json::json!({
        "scope": binding.scope,
        "generation": binding.generation,
        "id": operation,
        "target": target,
        "disposing": false,
        "action": { "Publish": {
            "desired": { "ancestors": [], "note": successor, "revision": converted.value.new_note.revision,
                "carrier_digest": ContentDigest::from_bytes(*blake3::hash(cipher.as_bytes()).as_bytes()),
                "disk_digest": staged.digest, "conversion_path": target },
            "purpose": "Conversion", "expected": s1, "staged": staged,
            "retire": null, "abandoned": false,
        }}
    });
    fs::write(&record, serde_json::to_vec(&intent).unwrap()).unwrap();

    // Purge successor offline so the handoff becomes a pure purge (new_note = None).
    fixture
        .store
        .delete_note(
            ctx.clone(),
            Mutation {
                identity: identity(&fixture.scope, 230),
                preconditions: Preconditions::default(),
                input: DeleteNote {
                    note: successor,
                    disposition: DeleteDisposition::Purge,
                },
            },
        )
        .await
        .unwrap();

    // Recovery must transfer S1 to a durable withdrawal, erase S1 and the stage,
    // and complete the purge handoff with zero leaked plaintext.
    let worker = fixture.start().await;
    let recovered = ready(&mut worker.status(), |state| state.conflicts.is_empty()).await;
    assert!(recovered.conflicts.is_empty(), "{recovered:?}");
    assert!(!file.exists(), "transferred plaintext S1 must be erased");
    assert!(!fixture.root.join(&slot).exists());
    assert!(!record.exists());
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

#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn abandoned_conversion_retires_staged_ciphertext_when_target_is_gone() {
    use notarium_vault::filesystem::VaultDir;

    const ARMOR: &str = include_str!("../../../notarium-syntax/tests/fixtures/age-v1.asc");
    let fixture = Fixture::open().await;
    let old = fixture.create("ephemeral", 231).await;
    let worker = fixture.start().await;
    let target = Path::new("ephemeral.md");
    let file = fixture.root.join(target);
    ready(&mut worker.status(), |_| {
        disk_id(&file) == Some(old.clone())
    })
    .await;
    worker.shutdown().await.unwrap();

    let ctx = context(&fixture.scope);
    let binding = fixture.store.vault_binding(&ctx).await.unwrap().unwrap();
    let vault = fixture.roots.vault().unwrap();
    let original = vault.read(target, 8192).unwrap().unwrap().stamp;
    let base = fixture
        .store
        .read_vault_note(&ctx, &old)
        .await
        .unwrap()
        .unwrap();
    let successor = NoteId::from_bytes([232; 16]);
    let cipher = format!("---\nclass: encrypted-note\n---\n```age\n{ARMOR}```\n");
    let converted = fixture
        .store
        .mint_and_purge(
            ctx.clone(),
            Mutation {
                identity: identity(&fixture.scope, 232),
                preconditions: Preconditions {
                    revision: Some(base.note.revision.clone()),
                    ..Default::default()
                },
                input: MintAndPurge {
                    old_note: old,
                    expected_revision: base.note.revision,
                    new_note: successor.clone(),
                    new_slug: None,
                    encrypted_carrier: cipher.clone(),
                },
            },
        )
        .await
        .unwrap();
    let conv_bytes = carrier::materialize(&cipher, DocClass::EncryptedNote, &successor).unwrap();
    let operation = ContentDigest::from_bytes([233; 32]);
    let slot = VaultDir::operation_slot(target, &operation.to_hex()).unwrap();
    let staged = vault.stage(target, &slot, conv_bytes.as_bytes()).unwrap();
    let record = fixture
        .roots
        .data_root()
        .root()
        .join(format!("vault-notes-{}", binding.scope.space_id))
        .join(binding.generation.to_hex())
        .join(format!("{}.intent", operation.to_hex()));
    let intent = serde_json::json!({
        "scope": binding.scope,
        "generation": binding.generation,
        "id": operation,
        "target": target,
        "disposing": false,
        "action": { "Publish": {
            "desired": { "ancestors": [], "note": successor, "revision": converted.value.new_note.revision,
                "carrier_digest": ContentDigest::from_bytes(*blake3::hash(cipher.as_bytes()).as_bytes()),
                "disk_digest": staged.digest, "conversion_path": target },
            "purpose": "Conversion", "expected": original, "staged": staged,
            "retire": null, "abandoned": false,
        }}
    });
    fs::write(&record, serde_json::to_vec(&intent).unwrap()).unwrap();

    // Purge successor AND remove target offline while the staged file stays intact.
    fixture
        .store
        .delete_note(
            ctx.clone(),
            Mutation {
                identity: identity(&fixture.scope, 234),
                preconditions: Preconditions::default(),
                input: DeleteNote {
                    note: successor,
                    disposition: DeleteDisposition::Purge,
                },
            },
        )
        .await
        .unwrap();
    fs::remove_file(&file).unwrap();

    let worker = fixture.start().await;
    let recovered = ready(&mut worker.status(), |state| state.conflicts.is_empty()).await;
    assert!(recovered.conflicts.is_empty(), "{recovered:?}");
    assert!(!fixture.root.join(&slot).exists());
    assert!(!record.exists());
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

#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unresolved_withdrawal_at_renamed_path_holds_purge_handoff() {
    let fixture = Fixture::open().await;
    let old = fixture.create("before", 235).await;
    let worker = fixture.start().await;
    let before = Path::new("before.md");
    ready(&mut worker.status(), |_| {
        disk_id(&fixture.root.join(before)) == Some(old.clone())
    })
    .await;
    worker.shutdown().await.unwrap();

    let ctx = context(&fixture.scope);
    let binding = fixture.store.vault_binding(&ctx).await.unwrap().unwrap();
    let after = Path::new("after.md");
    let after_file = fixture.root.join(after);
    fs::write(&after_file, "# Duplicate copy at renamed path\n").unwrap();
    let vault = fixture.roots.vault().unwrap();
    let after_stamp = vault.read(after, 8192).unwrap().unwrap().stamp;
    let operation = ContentDigest::from_bytes([236; 32]);
    let record = fixture
        .roots
        .data_root()
        .root()
        .join(format!("vault-notes-{}", binding.scope.space_id))
        .join(binding.generation.to_hex())
        .join(format!("{}.intent", operation.to_hex()));
    let withdraw = serde_json::json!({
        "scope": binding.scope,
        "generation": binding.generation,
        "id": operation,
        "target": after,
        "disposing": false,
        "action": { "Withdraw": { "expected": after_stamp, "owner": { "Note": old } } },
    });
    fs::write(&record, serde_json::to_vec(&withdraw).unwrap()).unwrap();
    // Modify after.md so its withdrawal reports ChangedWhilePublishing and stays unresolved.
    fs::write(&after_file, "# Edited duplicate copy\n").unwrap();

    fixture
        .store
        .delete_note(
            ctx.clone(),
            Mutation {
                identity: identity(&fixture.scope, 237),
                preconditions: Preconditions::default(),
                input: DeleteNote {
                    note: old,
                    disposition: DeleteDisposition::Purge,
                },
            },
        )
        .await
        .unwrap();

    let worker = fixture.start().await;
    let blocked = ready(&mut worker.status(), |state| !state.conflicts.is_empty()).await;
    assert!(!fixture.root.join(before).exists());
    assert!(
        blocked
            .conflicts
            .iter()
            .any(|issue| issue.path == "after.md"),
        "{blocked:?}"
    );
    assert_eq!(
        fixture
            .store
            .vault_handoffs_page(&ctx, &binding, None, 256)
            .await
            .unwrap()
            .len(),
        1,
        "purge handoff must not retire while a renamed-path withdrawal for old_note is unresolved"
    );
    worker.shutdown().await.unwrap();
    fixture.runtime.shutdown().await.unwrap();
}

#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn partial_mid_stage_file_holds_purge_until_removed_and_clears_conflict() {
    use notarium_vault::filesystem::VaultDir;

    let fixture = Fixture::open().await;
    let old = fixture.create("partial", 238).await;
    let ctx = context(&fixture.scope);
    let head = fixture
        .store
        .read_vault_note(&ctx, &old)
        .await
        .unwrap()
        .unwrap();
    let worker = fixture.start().await;
    let target = Path::new("partial.md");
    ready(&mut worker.status(), |_| {
        disk_id(&fixture.root.join(target)) == Some(old.clone())
    })
    .await;
    worker.shutdown().await.unwrap();

    let binding = fixture.store.vault_binding(&ctx).await.unwrap().unwrap();
    let copy_target = Path::new("partial-copy.md");
    let operation = ContentDigest::from_bytes([239; 32]);
    let slot = VaultDir::operation_slot(copy_target, &operation.to_hex()).unwrap();
    let slot_path = fixture.root.join(&slot);
    // Write truncated bytes whose digest does not match desired.disk_digest.
    fs::write(&slot_path, "# Truncated mid-stage plaintext").unwrap();
    let record = fixture
        .roots
        .data_root()
        .root()
        .join(format!("vault-notes-{}", binding.scope.space_id))
        .join(binding.generation.to_hex())
        .join(format!("{}.intent", operation.to_hex()));
    let intent = serde_json::json!({
        "scope": binding.scope,
        "generation": binding.generation,
        "id": operation,
        "target": copy_target,
        "disposing": false,
        "action": { "Publish": {
            "desired": { "ancestors": [], "note": old, "revision": head.note.revision,
                "carrier_digest": head.carrier_digest,
                "disk_digest": ContentDigest::from_bytes([240; 32]), "conversion_path": null },
            "purpose": "Note", "expected": null, "staged": null,
            "retire": null, "abandoned": false,
        }}
    });
    fs::write(&record, serde_json::to_vec(&intent).unwrap()).unwrap();

    fixture
        .store
        .delete_note(
            ctx.clone(),
            Mutation {
                identity: identity(&fixture.scope, 241),
                preconditions: Preconditions::default(),
                input: DeleteNote {
                    note: old,
                    disposition: DeleteDisposition::Purge,
                },
            },
        )
        .await
        .unwrap();

    let worker = fixture.start().await;
    let held = ready(&mut worker.status(), |state| !state.conflicts.is_empty()).await;
    assert!(
        held.conflicts
            .iter()
            .any(|issue| issue.reason == ConflictReason::UnresolvedPublication),
        "{held:?}"
    );
    assert!(
        record.exists(),
        "intent must remain durable while partial stage exists"
    );
    assert_eq!(
        fixture
            .store
            .vault_handoffs_page(&ctx, &binding, None, 256)
            .await
            .unwrap()
            .len(),
        1,
        "purge handoff must stay open while partial plaintext stage exists"
    );
    worker.shutdown().await.unwrap();

    // Once the user deletes the partial stage file, recovery must clear both
    // the UnresolvedPublication conflict and the purge handoff.
    fs::remove_file(&slot_path).unwrap();
    let worker = fixture.start().await;
    let cleared = ready(&mut worker.status(), |state| state.conflicts.is_empty()).await;
    assert!(cleared.conflicts.is_empty(), "{cleared:?}");
    assert!(!record.exists());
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

#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn partial_stage_with_absent_target_reports_conflict_and_clears_live() {
    use notarium_core::ports::{ExternalObservation, ExternalObservationResult, ObservedContent};
    use notarium_vault::filesystem::VaultDir;

    let fixture = Fixture::open().await;
    let note = fixture.create("livepartial", 242).await;
    let worker = fixture.start().await;
    let target = Path::new("livepartial.md");
    let file = fixture.root.join(target);
    ready(&mut worker.status(), |_| {
        disk_id(&file) == Some(note.clone())
    })
    .await;
    worker.shutdown().await.unwrap();

    let ctx = context(&fixture.scope);
    let binding = fixture.store.vault_binding(&ctx).await.unwrap().unwrap();
    let vault = fixture.roots.vault().unwrap();
    let original = vault.read(target, 8192).unwrap().unwrap();
    let base = fixture
        .store
        .read_vault_note(&ctx, &note)
        .await
        .unwrap()
        .unwrap();

    // Advance canonical head to rev 2 while deleting the target file on disk
    // and leaving a truncated unstamped stage for rev 1 (expected = Some(S0)).
    let rev2_body = "# Live partial recovery\n";
    let rev2_digest = ContentDigest::from_bytes(*blake3::hash(rev2_body.as_bytes()).as_bytes());
    let ExternalObservationResult::Committed(_) = fixture
        .store
        .accept_external_observation(
            ctx.clone(),
            Mutation {
                identity: identity(&fixture.scope, 243),
                preconditions: Preconditions::default(),
                input: ExternalObservation {
                    note: note.clone(),
                    base_revision: base.note.revision.clone(),
                    observed_digest: rev2_digest,
                    disk_identity: ContentDigest::from_bytes([243; 32]),
                    content: ObservedContent::Carrier(rev2_body.into()),
                },
            },
        )
        .await
        .unwrap()
    else {
        panic!("expected rev 2 commit");
    };

    fs::remove_file(&file).unwrap();
    let operation = ContentDigest::from_bytes([244; 32]);
    let slot = VaultDir::operation_slot(target, &operation.to_hex()).unwrap();
    let slot_path = fixture.root.join(&slot);
    fs::write(&slot_path, "# Truncated unstamped stage").unwrap();
    let record = fixture
        .roots
        .data_root()
        .root()
        .join(format!("vault-notes-{}", binding.scope.space_id))
        .join(binding.generation.to_hex())
        .join(format!("{}.intent", operation.to_hex()));
    let intent = serde_json::json!({
        "scope": binding.scope,
        "generation": binding.generation,
        "id": operation,
        "target": target,
        "disposing": false,
        "action": { "Publish": {
            "desired": { "ancestors": [], "note": note, "revision": base.note.revision,
                "carrier_digest": base.carrier_digest,
                "disk_digest": ContentDigest::from_bytes([245; 32]), "conversion_path": null },
            "purpose": "Note", "expected": original.stamp, "staged": null,
            "retire": null, "abandoned": false,
        }}
    });
    fs::write(&record, serde_json::to_vec(&intent).unwrap()).unwrap();

    // Startup with no purge handoff (inventory_incomplete == false) must still
    // mark the partial stage at slot and keep the abandoned intent durable.
    let worker = fixture.start().await;
    let mut status = worker.status();
    let held = ready(&mut status, |state| !state.conflicts.is_empty()).await;
    let slot_str = slot.to_string_lossy().into_owned();
    assert!(
        held.conflicts.iter().any(|issue| {
            issue.path == slot_str
                && issue.reason == ConflictReason::UnresolvedPublication
                && issue.preserved_path.as_deref() == Some(slot.as_path())
        }),
        "{held:?}"
    );
    assert!(
        !held
            .conflicts
            .iter()
            .any(|issue| issue.path == "livepartial.md"),
        "partial stage conflict must not be duplicated onto target: {held:?}"
    );
    assert!(record.exists());
    assert!(
        fixture
            .store
            .read_vault_note(&ctx, &note)
            .await
            .unwrap()
            .is_some(),
        "deletion of target must stay deferred while the abandoned partial stage holds it"
    );

    // Live deletion of the partial stage without restarting the worker must
    // trigger recovery, clear the slot conflict, retire the intent, and resume
    // reconciling the deleted target against canonical rev 2.
    fs::remove_file(&slot_path).unwrap();
    let cleared = tokio::time::timeout(
        Duration::from_secs(10),
        ready(&mut status, |state| {
            !state.conflicts.iter().any(|issue| issue.path == slot_str)
                && state.conflicts.iter().any(|issue| {
                    issue.path == "livepartial.md"
                        && issue.reason == ConflictReason::CanonicalDiverged
                })
        }),
    )
    .await
    .expect(
        "live removal of partial stage must clear slot conflict and resume target reconciliation",
    );
    assert!(
        !cleared.conflicts.iter().any(|issue| issue.path == slot_str),
        "{cleared:?}"
    );
    assert!(!record.exists());
    worker.shutdown().await.unwrap();
    fixture.runtime.shutdown().await.unwrap();
}

#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn coexisting_note_and_stale_conversion_drains_all_priors_without_orphan() {
    use notarium_core::ports::{ExternalObservation, ExternalObservationResult, ObservedContent};
    use notarium_vault::filesystem::VaultDir;

    const ARMOR: &str = include_str!("../../../notarium-syntax/tests/fixtures/age-v1.asc");
    let fixture = Fixture::open().await;
    let old = fixture.create("drain", 246).await;
    let worker = fixture.start().await;
    let target = Path::new("drain.md");
    let file = fixture.root.join(target);
    ready(&mut worker.status(), |_| {
        disk_id(&file) == Some(old.clone())
    })
    .await;
    worker.shutdown().await.unwrap();

    let ctx = context(&fixture.scope);
    let binding = fixture.store.vault_binding(&ctx).await.unwrap().unwrap();
    let vault = fixture.roots.vault().unwrap();
    let s0 = vault.read(target, 8192).unwrap().unwrap();
    let base = fixture
        .store
        .read_vault_note(&ctx, &old)
        .await
        .unwrap()
        .unwrap();

    // Simulate applied Note intent I_Note (S1 at target, S0 displaced in slot)
    // plus an earlier Conversion intent I_Conv1 (B rev 1) left by a crash
    // before finish_publication(I_Note), followed by an offline edit of B to rev 2.
    let s1_body = carrier::materialize("# S1 plaintext\n", DocClass::UserDoc, &old).unwrap();
    let op_note = ContentDigest::from_bytes([0x10; 32]);
    let slot_note = VaultDir::operation_slot(target, &op_note.to_hex()).unwrap();
    fs::rename(&file, fixture.root.join(&slot_note)).unwrap();
    fs::write(&file, &s1_body).unwrap();
    let s1 = vault.read(target, 8192).unwrap().unwrap();

    let successor = NoteId::from_bytes([247; 16]);
    let cipher1 = format!("---\nclass: encrypted-note\n---\n```age\n{ARMOR}```\n");
    let minted = fixture
        .store
        .mint_and_purge(
            ctx.clone(),
            Mutation {
                identity: identity(&fixture.scope, 247),
                preconditions: Preconditions {
                    revision: Some(base.note.revision.clone()),
                    ..Default::default()
                },
                input: MintAndPurge {
                    old_note: old.clone(),
                    expected_revision: base.note.revision.clone(),
                    new_note: successor.clone(),
                    new_slug: None,
                    encrypted_carrier: cipher1.clone(),
                },
            },
        )
        .await
        .unwrap();

    let cipher2 = format!("---\nclass: encrypted-note\ntitle: rev2\n---\n```age\n{ARMOR}```\n");
    let cipher2_digest = ContentDigest::from_bytes(*blake3::hash(cipher2.as_bytes()).as_bytes());
    let ExternalObservationResult::Committed(_) = fixture
        .store
        .accept_external_observation(
            ctx.clone(),
            Mutation {
                identity: identity(&fixture.scope, 248),
                preconditions: Preconditions::default(),
                input: ExternalObservation {
                    note: successor.clone(),
                    base_revision: minted.value.new_note.revision.clone(),
                    observed_digest: cipher2_digest,
                    disk_identity: ContentDigest::from_bytes([248; 32]),
                    content: ObservedContent::Carrier(cipher2.clone()),
                },
            },
        )
        .await
        .unwrap()
    else {
        panic!("expected successor rev 2 commit");
    };

    let journal_dir = fixture
        .roots
        .data_root()
        .root()
        .join(format!("vault-notes-{}", binding.scope.space_id))
        .join(binding.generation.to_hex());
    fs::create_dir_all(&journal_dir).unwrap();
    let i_note = serde_json::json!({
        "scope": binding.scope,
        "generation": binding.generation,
        "id": op_note,
        "target": target,
        "disposing": false,
        "action": { "Publish": {
            "desired": { "ancestors": [], "note": old, "revision": base.note.revision,
                "carrier_digest": base.carrier_digest, "disk_digest": s1.stamp.digest, "conversion_path": null },
            "purpose": "Note", "expected": s0.stamp, "staged": s1.stamp,
            "retire": null, "abandoned": false,
        }}
    });
    fs::write(
        journal_dir.join(format!("{}.intent", op_note.to_hex())),
        serde_json::to_vec(&i_note).unwrap(),
    )
    .unwrap();

    let op_conv1 = ContentDigest::from_bytes([0x01; 32]);
    let conv1_bytes = carrier::materialize(&cipher1, DocClass::EncryptedNote, &successor).unwrap();
    let i_conv1 = serde_json::json!({
        "scope": binding.scope,
        "generation": binding.generation,
        "id": op_conv1,
        "target": target,
        "disposing": false,
        "action": { "Publish": {
            "desired": { "ancestors": [], "note": successor, "revision": minted.value.new_note.revision,
                "carrier_digest": ContentDigest::from_bytes(*blake3::hash(cipher1.as_bytes()).as_bytes()),
                "disk_digest": ContentDigest::from_bytes(*blake3::hash(conv1_bytes.as_bytes()).as_bytes()), "conversion_path": null },
            "purpose": "Conversion", "expected": s1.stamp, "staged": null,
            "retire": null, "abandoned": false,
        }}
    });
    fs::write(
        journal_dir.join(format!("{}.intent", op_conv1.to_hex())),
        serde_json::to_vec(&i_conv1).unwrap(),
    )
    .unwrap();

    let worker = fixture.start().await;
    let recovered = ready(&mut worker.status(), |state| {
        state.conflicts.is_empty() && disk_id(&file) == Some(successor.clone())
    })
    .await;
    assert!(recovered.conflicts.is_empty(), "{recovered:?}");
    assert!(fs::read_to_string(&file).unwrap().contains("title: rev2"));
    assert!(
        fixture
            .store
            .vault_handoffs_page(&ctx, &binding, None, 256)
            .await
            .unwrap()
            .is_empty()
    );
    let remaining_intents: Vec<_> = fs::read_dir(&journal_dir)
        .unwrap()
        .filter_map(Result::ok)
        .filter(|e| e.path().extension().and_then(|s| s.to_str()) == Some("intent"))
        .collect();
    assert!(
        remaining_intents.is_empty(),
        "no orphaned Conversion intent may remain: {remaining_intents:?}"
    );
    worker.shutdown().await.unwrap();
    fixture.runtime.shutdown().await.unwrap();
}

#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn chained_conversion_retains_original_plaintext_owner_for_cleanup_pending() {
    check_chained_conversion(false).await;
    check_chained_conversion(true).await;
}

#[cfg(target_os = "linux")]
async fn check_chained_conversion(temporarily_missing: bool) {
    use notarium_vault::filesystem::VaultDir;

    const ARMOR: &str = include_str!("../../../notarium-syntax/tests/fixtures/age-v1.asc");
    let fixture = Fixture::open().await;
    let note_a = fixture.create("chain", 249).await;
    let worker = fixture.start().await;
    let target = Path::new("chain.md");
    let file = fixture.root.join(target);
    ready(&mut worker.status(), |_| {
        disk_id(&file) == Some(note_a.clone())
    })
    .await;
    worker.shutdown().await.unwrap();

    let ctx = context(&fixture.scope);
    let binding = fixture.store.vault_binding(&ctx).await.unwrap().unwrap();
    let vault = fixture.roots.vault().unwrap();
    let s0 = vault.read(target, 8192).unwrap().unwrap();
    let base_a = fixture
        .store
        .read_vault_note(&ctx, &note_a)
        .await
        .unwrap()
        .unwrap();

    // A -> B applied on disk (S_B at target, plaintext S0 of A in slot_b), then
    // offline chained B -> C in canonical store.
    let note_b = NoteId::from_bytes([250; 16]);
    let cipher_b = format!("---\nclass: encrypted-note\ntitle: b\n---\n```age\n{ARMOR}```\n");
    let mint_b = fixture
        .store
        .mint_and_purge(
            ctx.clone(),
            Mutation {
                identity: identity(&fixture.scope, 250),
                preconditions: Preconditions {
                    revision: Some(base_a.note.revision.clone()),
                    ..Default::default()
                },
                input: MintAndPurge {
                    old_note: note_a.clone(),
                    expected_revision: base_a.note.revision,
                    new_note: note_b.clone(),
                    new_slug: None,
                    encrypted_carrier: cipher_b.clone(),
                },
            },
        )
        .await
        .unwrap();

    let note_c = NoteId::from_bytes([251; 16]);
    let cipher_c = format!("---\nclass: encrypted-note\ntitle: c\n---\n```age\n{ARMOR}```\n");
    let mint_c_req = MintAndPurge {
        old_note: note_b.clone(),
        expected_revision: mint_b.value.new_note.revision.clone(),
        new_note: note_c.clone(),
        new_slug: None,
        encrypted_carrier: cipher_c.clone(),
    };
    let mint_c_mutation = Mutation {
        identity: identity(&fixture.scope, 251),
        preconditions: Preconditions {
            revision: Some(mint_b.value.new_note.revision.clone()),
            ..Default::default()
        },
        input: mint_c_req,
    };
    fixture
        .store
        .mint_and_purge(ctx.clone(), mint_c_mutation.clone())
        .await
        .unwrap();

    let op_b = ContentDigest::from_bytes([0x20; 32]);
    let slot_b = VaultDir::operation_slot(target, &op_b.to_hex()).unwrap();
    let slot_b_path = fixture.root.join(&slot_b);
    fs::rename(&file, &slot_b_path).unwrap();
    let bytes_b = carrier::materialize(&cipher_b, DocClass::EncryptedNote, &note_b).unwrap();
    fs::write(&file, &bytes_b).unwrap();
    let s_b = vault.read(target, 8192).unwrap().unwrap();

    let journal_dir = fixture
        .roots
        .data_root()
        .root()
        .join(format!("vault-notes-{}", binding.scope.space_id))
        .join(binding.generation.to_hex());
    fs::create_dir_all(&journal_dir).unwrap();
    let i_b = serde_json::json!({
        "scope": binding.scope,
        "generation": binding.generation,
        "id": op_b,
        "target": target,
        "disposing": false,
        "action": { "Publish": {
            "desired": { "ancestors": [], "note": note_b, "revision": mint_b.value.new_note.revision,
                "carrier_digest": ContentDigest::from_bytes(*blake3::hash(cipher_b.as_bytes()).as_bytes()),
                "disk_digest": s_b.stamp.digest, "conversion_path": null },
            "purpose": "Conversion", "expected": s0.stamp, "staged": s_b.stamp,
            "retire": null, "abandoned": false,
        }}
    });
    fs::write(
        journal_dir.join(format!("{}.intent", op_b.to_hex())),
        serde_json::to_vec(&i_b).unwrap(),
    )
    .unwrap();

    if temporarily_missing {
        // The successor can be planned while the installed intermediate
        // ciphertext is temporarily absent. Restore the exact file on restart.
        let saved = file.with_extension("bak");
        fs::rename(&file, &saved).unwrap();
        let worker = fixture.start().await;
        let blocked = ready(&mut worker.status(), |_| true).await;
        assert!(!blocked.conflicts.is_empty(), "{blocked:?}");
        assert!(!file.exists());
        assert!(slot_b_path.exists());
        worker.shutdown().await.unwrap();
        fs::rename(&saved, &file).unwrap();
    }

    // Hold slot_b writable so Linux read-lease cleanup retains plaintext A.
    let held_plaintext = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(&slot_b_path)
        .unwrap();

    let worker = fixture.start().await;
    let state = ready(&mut worker.status(), |_| true).await;
    assert_eq!(disk_id(&file), Some(note_c.clone()), "{state:?}");
    assert!(
        state
            .conflicts
            .iter()
            .any(|issue| issue.reason == ConflictReason::CaptureUnverified),
        "retained plaintext of A must report CaptureUnverified: {state:?}"
    );
    let capture_files: Vec<_> = fs::read_dir(&journal_dir)
        .unwrap()
        .filter_map(Result::ok)
        .filter(|e| e.path().extension().and_then(|s| s.to_str()) == Some("capture"))
        .collect();
    assert_eq!(capture_files.len(), 1);
    let capture_json: serde_json::Value =
        serde_json::from_slice(&fs::read(capture_files[0].path()).unwrap()).unwrap();
    assert_eq!(
        capture_json["owner"],
        serde_json::json!({ "Conversion": { "old": note_a, "successor": note_c } }),
        "chained transfer capture must be attributed to current successor C while preserving origin A"
    );
    let pending = worker
        .mint_and_purge(mint_c_mutation.clone())
        .await
        .unwrap();
    assert_eq!(
        pending.publication,
        ConversionPublication::CleanupPending,
        "RPC replay B -> C must report CleanupPending while plaintext A is held"
    );

    // Release the held handle; RPC replay B -> C must now clean up and report Complete.
    drop(held_plaintext);
    let complete = worker.mint_and_purge(mint_c_mutation).await.unwrap();
    assert_eq!(complete.publication, ConversionPublication::Complete);
    let cleared = ready(&mut worker.status(), |state| state.conflicts.is_empty()).await;
    assert!(cleared.conflicts.is_empty(), "{cleared:?}");
    worker.shutdown().await.unwrap();
    fixture.runtime.shutdown().await.unwrap();
}

#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn coexisting_applied_note_and_transferred_conversion_on_offline_purge_has_no_phantom_conflict()
 {
    use notarium_vault::filesystem::VaultDir;

    const ARMOR: &str = include_str!("../../../notarium-syntax/tests/fixtures/age-v1.asc");
    let fixture = Fixture::open().await;
    let old = fixture.create("phantom", 252).await;
    let worker = fixture.start().await;
    let target = Path::new("phantom.md");
    let file = fixture.root.join(target);
    ready(&mut worker.status(), |_| {
        disk_id(&file) == Some(old.clone())
    })
    .await;
    worker.shutdown().await.unwrap();

    let ctx = context(&fixture.scope);
    let binding = fixture.store.vault_binding(&ctx).await.unwrap().unwrap();
    let vault = fixture.roots.vault().unwrap();
    let s0 = vault.read(target, 8192).unwrap().unwrap();
    let base = fixture
        .store
        .read_vault_note(&ctx, &old)
        .await
        .unwrap()
        .unwrap();

    // Force I_Note.id < I_Conv.id so recovery visits I_Note before I_Conv.
    let op_note = ContentDigest::from_bytes([0x01; 32]);
    let slot_note = VaultDir::operation_slot(target, &op_note.to_hex()).unwrap();
    fs::rename(&file, fixture.root.join(&slot_note)).unwrap();
    let s1_body = carrier::materialize("# S1 replacement\n", DocClass::UserDoc, &old).unwrap();
    fs::write(&file, &s1_body).unwrap();
    let s1 = vault.read(target, 8192).unwrap().unwrap();

    let successor = NoteId::from_bytes([253; 16]);
    let cipher = format!("---\nclass: encrypted-note\n---\n```age\n{ARMOR}```\n");
    let minted = fixture
        .store
        .mint_and_purge(
            ctx.clone(),
            Mutation {
                identity: identity(&fixture.scope, 253),
                preconditions: Preconditions {
                    revision: Some(base.note.revision.clone()),
                    ..Default::default()
                },
                input: MintAndPurge {
                    old_note: old.clone(),
                    expected_revision: base.note.revision.clone(),
                    new_note: successor.clone(),
                    new_slug: None,
                    encrypted_carrier: cipher.clone(),
                },
            },
        )
        .await
        .unwrap();

    // Purge successor offline so the handoff becomes (old -> None, obs = S0).
    fixture
        .store
        .delete_note(
            ctx.clone(),
            Mutation {
                identity: identity(&fixture.scope, 254),
                preconditions: Preconditions::default(),
                input: DeleteNote {
                    note: successor.clone(),
                    disposition: DeleteDisposition::Purge,
                },
            },
        )
        .await
        .unwrap();

    let journal_dir = fixture
        .roots
        .data_root()
        .root()
        .join(format!("vault-notes-{}", binding.scope.space_id))
        .join(binding.generation.to_hex());
    fs::create_dir_all(&journal_dir).unwrap();
    let i_note = serde_json::json!({
        "scope": binding.scope,
        "generation": binding.generation,
        "id": op_note,
        "target": target,
        "disposing": false,
        "action": { "Publish": {
            "desired": { "ancestors": [], "note": old, "revision": base.note.revision,
                "carrier_digest": base.carrier_digest, "disk_digest": s1.stamp.digest, "conversion_path": null },
            "purpose": "Note", "expected": s0.stamp, "staged": s1.stamp,
            "retire": null, "abandoned": false,
        }}
    });
    fs::write(
        journal_dir.join(format!("{}.intent", op_note.to_hex())),
        serde_json::to_vec(&i_note).unwrap(),
    )
    .unwrap();

    let op_conv = ContentDigest::from_bytes([0xff; 32]);
    let conv_bytes = carrier::materialize(&cipher, DocClass::EncryptedNote, &successor).unwrap();
    let i_conv = serde_json::json!({
        "scope": binding.scope,
        "generation": binding.generation,
        "id": op_conv,
        "target": target,
        "disposing": false,
        "action": { "Publish": {
            "desired": { "ancestors": [], "note": successor, "revision": minted.value.new_note.revision,
                "carrier_digest": ContentDigest::from_bytes(*blake3::hash(cipher.as_bytes()).as_bytes()),
                "disk_digest": ContentDigest::from_bytes(*blake3::hash(conv_bytes.as_bytes()).as_bytes()), "conversion_path": null },
            "purpose": "Conversion", "expected": s1.stamp, "staged": null,
            "retire": null, "abandoned": false,
        }}
    });
    fs::write(
        journal_dir.join(format!("{}.intent", op_conv.to_hex())),
        serde_json::to_vec(&i_conv).unwrap(),
    )
    .unwrap();

    let worker = fixture.start().await;
    let settled = ready(&mut worker.status(), |state| {
        state.conflicts.is_empty() && !file.exists() && !fixture.root.join(&slot_note).exists()
    })
    .await;
    assert!(settled.conflicts.is_empty(), "{settled:?}");
    assert!(
        fixture
            .store
            .vault_handoffs_page(&ctx, &binding, None, 256)
            .await
            .unwrap()
            .is_empty()
    );
    let leftover: Vec<_> = fs::read_dir(&journal_dir)
        .unwrap()
        .filter_map(Result::ok)
        .filter(|e| {
            matches!(
                e.path().extension().and_then(|s| s.to_str()),
                Some("intent" | "capture")
            )
        })
        .collect();
    assert!(
        leftover.is_empty(),
        "leftover journal records: {leftover:?}"
    );
    worker.shutdown().await.unwrap();
    fixture.runtime.shutdown().await.unwrap();
}

#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn release_changed_source_with_partial_stage_does_not_deadlock_renamed_target() {
    use notarium_core::ports::RenameNote;
    use notarium_vault::filesystem::VaultDir;

    let fixture = Fixture::open().await;
    let note = fixture.create("before-rename", 255).await;
    let worker = fixture.start().await;
    let old_rel = Path::new("before-rename.md");
    let old_file = fixture.root.join(old_rel);
    ready(&mut worker.status(), |_| {
        disk_id(&old_file) == Some(note.clone())
    })
    .await;
    worker.shutdown().await.unwrap();

    let ctx = context(&fixture.scope);
    let binding = fixture.store.vault_binding(&ctx).await.unwrap().unwrap();
    let vault = fixture.roots.vault().unwrap();
    let s0 = vault.read(old_rel, 8192).unwrap().unwrap();
    let base = fixture
        .store
        .read_vault_note(&ctx, &note)
        .await
        .unwrap()
        .unwrap();

    // Leave an unstamped Note intent for old.md with a partial stage file,
    // touch old.md offline (changing its stamp), and rename the note in SQL to after-rename.md.
    let operation = ContentDigest::from_bytes([255; 32]);
    let slot = VaultDir::operation_slot(old_rel, &operation.to_hex()).unwrap();
    let slot_path = fixture.root.join(&slot);
    fs::write(&slot_path, "# Partial stage bytes").unwrap();
    let record = fixture
        .roots
        .data_root()
        .root()
        .join(format!("vault-notes-{}", binding.scope.space_id))
        .join(binding.generation.to_hex())
        .join(format!("{}.intent", operation.to_hex()));
    let intent = serde_json::json!({
        "scope": binding.scope,
        "generation": binding.generation,
        "id": operation,
        "target": old_rel,
        "disposing": false,
        "action": { "Publish": {
            "desired": { "ancestors": [], "note": note, "revision": base.note.revision,
                "carrier_digest": base.carrier_digest,
                "disk_digest": ContentDigest::from_bytes([254; 32]), "conversion_path": null },
            "purpose": "Note", "expected": s0.stamp, "staged": null,
            "retire": null, "abandoned": false,
        }}
    });
    fs::write(&record, serde_json::to_vec(&intent).unwrap()).unwrap();

    let edited_body = carrier::materialize("# Offline edit\n", DocClass::UserDoc, &note).unwrap();
    let tmp = fixture.root.join("touch.tmp");
    fs::write(&tmp, &edited_body).unwrap();
    fs::rename(&tmp, &old_file).unwrap();

    fixture
        .store
        .rename_note(
            ctx.clone(),
            Mutation {
                identity: identity(&fixture.scope, 253),
                preconditions: Preconditions::default(),
                input: RenameNote {
                    note: note.clone(),
                    slug: "after-rename".into(),
                    plan: None,
                    title: None,
                },
            },
        )
        .await
        .unwrap();

    let worker = fixture.start().await;
    let mut status = worker.status();
    let held = ready(&mut status, |state| !state.conflicts.is_empty()).await;
    let slot_str = slot.to_string_lossy().into_owned();
    assert!(
        held.conflicts.iter().any(|issue| {
            issue.path == slot_str && issue.reason == ConflictReason::UnresolvedPublication
        }),
        "{held:?}"
    );
    assert!(
        !held
            .conflicts
            .iter()
            .any(|issue| issue.path == "after-rename.md"),
        "partial stage conflict at old.md must not poison renamed target after-rename.md: {held:?}"
    );

    // Live deletion of the partial stage must clear the slot conflict without
    // leaving a permanent deadlock on after-rename.md.
    fs::remove_file(&slot_path).unwrap();
    let settled = tokio::time::timeout(
        Duration::from_secs(10),
        ready(&mut status, |state| {
            !state.conflicts.iter().any(|issue| issue.path == slot_str)
        }),
    )
    .await
    .expect("live removal of partial stage must clear slot conflict");
    assert!(
        !settled
            .conflicts
            .iter()
            .any(|issue| issue.path == "after-rename.md"
                && issue.reason == ConflictReason::UnresolvedPublication),
        "{settled:?}"
    );
    assert!(!record.exists());
    worker.shutdown().await.unwrap();
    fixture.runtime.shutdown().await.unwrap();
}

#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn worker_cleanup_retries_retain_private_capture_across_source_barrier_failures() {
    use std::os::unix::fs::PermissionsExt;

    use notarium_vault::filesystem::VaultDir;

    if rustix::process::geteuid().as_raw() == 0 {
        return;
    }

    let fixture = Fixture::open().await;
    let drafts = fixture.root.join("Drafts");
    fs::create_dir(&drafts).unwrap();
    let target = Path::new("Drafts/barrier.md");
    let file = fixture.root.join(target);
    fs::write(&file, "# Barrier plaintext\n").unwrap();

    let worker = fixture.start().await;
    ready(&mut worker.status(), |_| disk_id(&file).is_some()).await;
    let note = disk_id(&file).unwrap();
    worker.shutdown().await.unwrap();

    let ctx = context(&fixture.scope);
    let binding = fixture.store.vault_binding(&ctx).await.unwrap().unwrap();
    let vault = fixture.roots.vault().unwrap();
    let expected = vault.read(target, 8192).unwrap().unwrap().stamp;

    // Purge offline and stage a captured withdrawal slot in Drafts/.
    fixture
        .store
        .delete_note(
            ctx.clone(),
            Mutation {
                identity: identity(&fixture.scope, 240),
                preconditions: Preconditions::default(),
                input: DeleteNote {
                    note: note.clone(),
                    disposition: DeleteDisposition::Purge,
                },
            },
        )
        .await
        .unwrap();

    let operation = ContentDigest::from_bytes([0x99; 32]);
    let slot = VaultDir::operation_slot(target, &operation.to_hex()).unwrap();
    let slot_path = fixture.root.join(&slot);
    fs::rename(&file, &slot_path).unwrap();

    let journal_dir = fixture
        .roots
        .data_root()
        .root()
        .join(format!("vault-notes-{}", binding.scope.space_id))
        .join(binding.generation.to_hex());
    fs::create_dir_all(&journal_dir).unwrap();
    let parked = fixture
        .roots
        .data_root()
        .root()
        .join("vault-recovery")
        .join(slot.file_name().unwrap());
    let capture_record = journal_dir.join(format!("{}.capture", operation.to_hex()));
    let initial_capture = serde_json::json!({
        "operation": operation,
        "target": target,
        "slot": slot,
        "expected": expected,
        "retained_at": slot_path,
        "unlocated": false,
        "parked": false,
        "disposing": false,
        "owner": { "Note": note },
    });
    fs::write(
        &capture_record,
        serde_json::to_vec(&initial_capture).unwrap(),
    )
    .unwrap();

    // Set Drafts to 0o300 so park_private_capture succeeds but sync_dir(&Drafts)
    // fails with EACCES. Subsequent worker retries across 0o300/0o200/0o000
    // must keep parked=false, retain the private capture, and hold the purge handoff.
    fs::set_permissions(&drafts, fs::Permissions::from_mode(0o300)).unwrap();
    let worker = fixture.start().await;
    let mut status = worker.status();
    let initial_state = ready(&mut status, |_| parked.exists()).await;
    let mut dirs = initial_state.work.enumerated_directories;
    let mut polled = initial_state.work.polled_handoffs;
    assert!(
        parked.exists(),
        "capture must be relocated to vault-recovery"
    );

    for mode in [0o300, 0o200, 0o000] {
        fs::set_permissions(&drafts, fs::Permissions::from_mode(mode)).unwrap();
        worker.reconcile().await.unwrap();
        let next = ready(&mut status, |state| {
            state.work.polled_handoffs > polled && state.work.enumerated_directories > dirs
        })
        .await;
        dirs = next.work.enumerated_directories;
        polled = next.work.polled_handoffs;
        assert!(
            parked.exists(),
            "worker retry under source mode {mode:#o} must not unlink unverified capture"
        );
        assert!(
            capture_record.exists(),
            "capture record must survive retry under source mode {mode:#o}"
        );
        let json: serde_json::Value =
            serde_json::from_slice(&fs::read(&capture_record).unwrap()).unwrap();
        assert_eq!(
            json["parked"],
            serde_json::json!(false),
            "source barrier is still unverified under mode {mode:#o}: {json}"
        );
        assert_eq!(
            json["retained_at"],
            serde_json::json!(parked),
            "capture record must point to private recovery path under mode {mode:#o}: {json}"
        );
        assert_eq!(
            fixture
                .store
                .vault_handoffs_page(&ctx, &binding, None, 256)
                .await
                .unwrap()
                .len(),
            1,
            "purge handoff must stay open while source barrier is unverified under mode {mode:#o}"
        );
    }

    // Restoring 0o700 lets the source sync_dir barrier succeed, unlinking the
    // private capture and retiring the purge handoff cleanly.
    fs::set_permissions(&drafts, fs::Permissions::from_mode(0o700)).unwrap();
    worker.reconcile().await.unwrap();
    let cleared = tokio::time::timeout(
        Duration::from_secs(10),
        ready(&mut status, |state| {
            state.work.enumerated_directories > dirs
                && state.conflicts.is_empty()
                && !parked.exists()
                && !capture_record.exists()
        }),
    )
    .await
    .expect("restoring source permissions must allow barrier verification and cleanup");
    assert!(cleared.conflicts.is_empty(), "{cleared:?}");
    // Because Drafts started inaccessible, the watcher entered polling fallback
    // and restores native coverage on its next retry interval before retiring
    // the purge handoff.
    tokio::time::timeout(Duration::from_secs(8), async {
        loop {
            if fixture
                .store
                .vault_handoffs_page(&ctx, &binding, None, 256)
                .await
                .unwrap()
                .is_empty()
            {
                break;
            }
            status.changed().await.unwrap();
        }
    })
    .await
    .expect("purge handoff must retire once native coverage restores after 0o700");
    worker.shutdown().await.unwrap();
    fixture.runtime.shutdown().await.unwrap();
}

#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn chained_conversion_unapplied_note_intent_keeps_cleanup_pending_for_rpc_replay() {
    use notarium_vault::filesystem::VaultDir;

    const ARMOR: &str = include_str!("../../../notarium-syntax/tests/fixtures/age-v1.asc");
    let fixture = Fixture::open().await;
    let note_a = fixture.create("chain-note", 241).await;
    let worker = fixture.start().await;
    let target = Path::new("chain-note.md");
    let file = fixture.root.join(target);
    ready(&mut worker.status(), |_| {
        disk_id(&file) == Some(note_a.clone())
    })
    .await;
    worker.shutdown().await.unwrap();

    let ctx = context(&fixture.scope);
    let binding = fixture.store.vault_binding(&ctx).await.unwrap().unwrap();
    let vault = fixture.roots.vault().unwrap();
    let s0 = vault.read(target, 8192).unwrap().unwrap();
    let base_a = fixture
        .store
        .read_vault_note(&ctx, &note_a)
        .await
        .unwrap()
        .unwrap();

    // Stage an unapplied PublishPurpose::Note intent for A and hold its stage
    // file open writable so recovery retains the plaintext stage.
    let op_note = ContentDigest::from_bytes([0x77; 32]);
    let slot_note = VaultDir::operation_slot(target, &op_note.to_hex()).unwrap();
    let staged_body =
        carrier::materialize("# Unapplied A stage\n", DocClass::UserDoc, &note_a).unwrap();
    let staged = vault
        .stage(target, &slot_note, staged_body.as_bytes())
        .unwrap();
    let slot_note_path = fixture.root.join(&slot_note);
    let held_stage = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(&slot_note_path)
        .unwrap();

    let journal_dir = fixture
        .roots
        .data_root()
        .root()
        .join(format!("vault-notes-{}", binding.scope.space_id))
        .join(binding.generation.to_hex());
    fs::create_dir_all(&journal_dir).unwrap();
    let i_note = serde_json::json!({
        "scope": binding.scope,
        "generation": binding.generation,
        "id": op_note,
        "target": target,
        "disposing": false,
        "action": { "Publish": {
            "desired": { "ancestors": [], "note": note_a, "revision": base_a.note.revision,
                "carrier_digest": base_a.carrier_digest, "disk_digest": staged.digest, "conversion_path": null },
            "purpose": "Note", "expected": s0.stamp, "staged": staged,
            "retire": null, "abandoned": false,
        }}
    });
    fs::write(
        journal_dir.join(format!("{}.intent", op_note.to_hex())),
        serde_json::to_vec(&i_note).unwrap(),
    )
    .unwrap();

    // Offline chained conversions A -> B -> C.
    let note_b = NoteId::from_bytes([242; 16]);
    let cipher_b = format!("---\nclass: encrypted-note\ntitle: b\n---\n```age\n{ARMOR}```\n");
    let mint_b = fixture
        .store
        .mint_and_purge(
            ctx.clone(),
            Mutation {
                identity: identity(&fixture.scope, 242),
                preconditions: Preconditions {
                    revision: Some(base_a.note.revision.clone()),
                    ..Default::default()
                },
                input: MintAndPurge {
                    old_note: note_a.clone(),
                    expected_revision: base_a.note.revision,
                    new_note: note_b.clone(),
                    new_slug: None,
                    encrypted_carrier: cipher_b,
                },
            },
        )
        .await
        .unwrap();

    let note_c = NoteId::from_bytes([243; 16]);
    let cipher_c = format!("---\nclass: encrypted-note\ntitle: c\n---\n```age\n{ARMOR}```\n");
    let mint_c_mutation = Mutation {
        identity: identity(&fixture.scope, 243),
        preconditions: Preconditions {
            revision: Some(mint_b.value.new_note.revision.clone()),
            ..Default::default()
        },
        input: MintAndPurge {
            old_note: note_b,
            expected_revision: mint_b.value.new_note.revision,
            new_note: note_c.clone(),
            new_slug: None,
            encrypted_carrier: cipher_c,
        },
    };
    fixture
        .store
        .mint_and_purge(ctx.clone(), mint_c_mutation.clone())
        .await
        .unwrap();

    let worker = fixture.start().await;
    let state = ready(&mut worker.status(), |state| {
        disk_id(&file) == Some(note_c.clone()) && !state.conflicts.is_empty()
    })
    .await;
    assert!(
        state
            .conflicts
            .iter()
            .any(|issue| issue.reason == ConflictReason::CaptureUnverified),
        "{state:?}"
    );

    // Public RPC replay B -> C must report CleanupPending while A's stage is held.
    let pending = worker
        .mint_and_purge(mint_c_mutation.clone())
        .await
        .unwrap();
    assert_eq!(pending.publication, ConversionPublication::CleanupPending);

    drop(held_stage);
    let complete = worker.mint_and_purge(mint_c_mutation).await.unwrap();
    assert_eq!(complete.publication, ConversionPublication::Complete);
    let cleared = ready(&mut worker.status(), |state| state.conflicts.is_empty()).await;
    assert!(cleared.conflicts.is_empty(), "{cleared:?}");
    worker.shutdown().await.unwrap();
    fixture.runtime.shutdown().await.unwrap();
}

#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn conversion_moved_copy_withdrawal_still_holds_purge_handoff_when_successor_is_purged() {
    const ARMOR: &str = include_str!("../../../notarium-syntax/tests/fixtures/age-v1.asc");
    let fixture = Fixture::open().await;
    let note_a = fixture.create("before-purge", 220).await;
    let worker = fixture.start().await;
    let before = Path::new("before-purge.md");
    let before_file = fixture.root.join(before);
    ready(&mut worker.status(), |_| {
        disk_id(&before_file) == Some(note_a.clone())
    })
    .await;
    worker.shutdown().await.unwrap();

    let ctx = context(&fixture.scope);
    let binding = fixture.store.vault_binding(&ctx).await.unwrap().unwrap();
    let vault = fixture.roots.vault().unwrap();
    let s0 = vault.read(before, 8192).unwrap().unwrap();
    let base_a = fixture
        .store
        .read_vault_note(&ctx, &note_a)
        .await
        .unwrap()
        .unwrap();

    // Commit A -> B in SQL while an unconfirmed applied move of A exists at after.md.
    let note_b = NoteId::from_bytes([221; 16]);
    let cipher_b = format!("---\nclass: encrypted-note\ntitle: b\n---\n```age\n{ARMOR}```\n");
    fixture
        .store
        .mint_and_purge(
            ctx.clone(),
            Mutation {
                identity: identity(&fixture.scope, 221),
                preconditions: Preconditions {
                    revision: Some(base_a.note.revision.clone()),
                    ..Default::default()
                },
                input: MintAndPurge {
                    old_note: note_a.clone(),
                    expected_revision: base_a.note.revision.clone(),
                    new_note: note_b.clone(),
                    new_slug: None,
                    encrypted_carrier: cipher_b,
                },
            },
        )
        .await
        .unwrap();

    let after = Path::new("after-purge.md");
    let after_file = fixture.root.join(after);
    let after_body =
        carrier::materialize("# Moved plaintext copy of A\n", DocClass::UserDoc, &note_a).unwrap();
    fs::write(&after_file, &after_body).unwrap();
    let after_stamp = vault.read(after, 8192).unwrap().unwrap().stamp;
    let op_move = ContentDigest::from_bytes([0x81; 32]);
    let journal_dir = fixture
        .roots
        .data_root()
        .root()
        .join(format!("vault-notes-{}", binding.scope.space_id))
        .join(binding.generation.to_hex());
    fs::create_dir_all(&journal_dir).unwrap();
    let i_move = serde_json::json!({
        "scope": binding.scope,
        "generation": binding.generation,
        "id": op_move,
        "target": after,
        "disposing": false,
        "action": { "Publish": {
            "desired": { "ancestors": [], "note": note_a, "revision": base_a.note.revision,
                "carrier_digest": base_a.carrier_digest, "disk_digest": after_stamp.digest, "conversion_path": null },
            "purpose": "Note", "expected": null, "staged": after_stamp,
            "retire": [before, s0.stamp], "abandoned": false,
        }}
    });
    fs::write(
        journal_dir.join(format!("{}.intent", op_move.to_hex())),
        serde_json::to_vec(&i_move).unwrap(),
    )
    .unwrap();
    // Hold after.md open writable and temporarily move before.md aside so
    // confirm_installation withdraws after.md under Conversion { old: Some(A), successor: B }
    // without completing A -> B yet.
    let held_after = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(&after_file)
        .unwrap();
    let before_backup = fixture.root.join(".before-backup.tmp");
    fs::rename(&before_file, &before_backup).unwrap();

    let worker = fixture.start().await;
    ready(&mut worker.status(), |state| {
        !after_file.exists()
            && state
                .conflicts
                .iter()
                .any(|issue| issue.reason == ConflictReason::CaptureUnverified)
    })
    .await;
    worker.shutdown().await.unwrap();
    drop(held_after);

    let capture_files: Vec<_> = fs::read_dir(&journal_dir)
        .unwrap()
        .filter_map(Result::ok)
        .filter(|e| e.path().extension().and_then(|s| s.to_str()) == Some("capture"))
        .collect();
    assert_eq!(capture_files.len(), 1);
    let capture_json: serde_json::Value =
        serde_json::from_slice(&fs::read(capture_files[0].path()).unwrap()).unwrap();
    assert_eq!(
        capture_json["owner"],
        serde_json::json!({ "Conversion": { "old": note_a, "successor": note_b } }),
        "moved-copy withdrawal must preserve origin note A alongside successor B"
    );
    fs::remove_file(capture_files[0].path()).unwrap();

    // Now test an unresolved Conversion { old: Some(A), successor: B } withdrawal at
    // after.md when B is purged (mutating vault_handoffs to old_note: A, new_note: None).
    fs::rename(&before_backup, &before_file).unwrap();
    fs::write(&after_file, "# Duplicate copy at renamed path\n").unwrap();
    let disputed_stamp = vault.read(after, 8192).unwrap().unwrap().stamp;
    let op_withdraw = ContentDigest::from_bytes([0x82; 32]);
    let withdraw = serde_json::json!({
        "scope": binding.scope,
        "generation": binding.generation,
        "id": op_withdraw,
        "target": after,
        "disposing": false,
        "action": { "Withdraw": {
            "expected": disputed_stamp,
            "owner": { "Conversion": { "old": note_a, "successor": note_b } },
        }},
    });
    fs::write(
        journal_dir.join(format!("{}.intent", op_withdraw.to_hex())),
        serde_json::to_vec(&withdraw).unwrap(),
    )
    .unwrap();
    // Overwrite after.md so take_withdrawal records ChangedWhilePublishing and keeps the intent.
    fs::write(&after_file, "# Edited duplicate copy without header\n").unwrap();

    // Purge successor B -> SQL mutates A's handoff in place to (old_note: A, new_note: None).
    fixture
        .store
        .delete_note(
            ctx.clone(),
            Mutation {
                identity: identity(&fixture.scope, 222),
                preconditions: Preconditions::default(),
                input: DeleteNote {
                    note: note_b,
                    disposition: DeleteDisposition::Purge,
                },
            },
        )
        .await
        .unwrap();

    let worker = fixture.start().await;
    let blocked = ready(&mut worker.status(), |state| {
        !before_file.exists()
            && state
                .conflicts
                .iter()
                .any(|issue| issue.path == "after-purge.md")
    })
    .await;
    assert!(!before_file.exists(), "{blocked:?}");
    assert_eq!(
        fixture
            .store
            .vault_handoffs_page(&ctx, &binding, None, 256)
            .await
            .unwrap()
            .len(),
        1,
        "purge handoff for A must stay open while Conversion {{ old: A, successor: B }} withdrawal is unresolved"
    );
    worker.shutdown().await.unwrap();
    fixture.runtime.shutdown().await.unwrap();
}

#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn chained_conversion_unapplied_moved_note_intent_keeps_cleanup_pending_for_rpc_replay() {
    use notarium_vault::filesystem::VaultDir;

    const ARMOR: &str = include_str!("../../../notarium-syntax/tests/fixtures/age-v1.asc");
    let fixture = Fixture::open().await;
    let note_a = fixture.create("chain-origin", 223).await;
    let worker = fixture.start().await;
    let origin = Path::new("chain-origin.md");
    let origin_file = fixture.root.join(origin);
    ready(&mut worker.status(), |_| {
        disk_id(&origin_file) == Some(note_a.clone())
    })
    .await;
    worker.shutdown().await.unwrap();

    let ctx = context(&fixture.scope);
    let binding = fixture.store.vault_binding(&ctx).await.unwrap().unwrap();
    let vault = fixture.roots.vault().unwrap();
    let s0 = vault.read(origin, 8192).unwrap().unwrap();
    let base_a = fixture
        .store
        .read_vault_note(&ctx, &note_a)
        .await
        .unwrap()
        .unwrap();

    // Stage an unapplied PublishPurpose::Note move intent at moved.md (different path
    // from handoff origin.md) and hold its plaintext stage open writable.
    let moved = Path::new("chain-moved.md");
    let op_move = ContentDigest::from_bytes([0x83; 32]);
    let slot_move = VaultDir::operation_slot(moved, &op_move.to_hex()).unwrap();
    let staged_body =
        carrier::materialize("# Unapplied moved stage of A\n", DocClass::UserDoc, &note_a).unwrap();
    let staged = vault
        .stage(moved, &slot_move, staged_body.as_bytes())
        .unwrap();
    let held_stage = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(fixture.root.join(&slot_move))
        .unwrap();

    let journal_dir = fixture
        .roots
        .data_root()
        .root()
        .join(format!("vault-notes-{}", binding.scope.space_id))
        .join(binding.generation.to_hex());
    fs::create_dir_all(&journal_dir).unwrap();
    let i_move = serde_json::json!({
        "scope": binding.scope,
        "generation": binding.generation,
        "id": op_move,
        "target": moved,
        "disposing": false,
        "action": { "Publish": {
            "desired": { "ancestors": [], "note": note_a, "revision": base_a.note.revision,
                "carrier_digest": base_a.carrier_digest, "disk_digest": staged.digest, "conversion_path": null },
            "purpose": "Note", "expected": null, "staged": staged,
            "retire": [origin, s0.stamp], "abandoned": false,
        }}
    });
    fs::write(
        journal_dir.join(format!("{}.intent", op_move.to_hex())),
        serde_json::to_vec(&i_move).unwrap(),
    )
    .unwrap();

    // Offline chained conversions A -> B -> C keyed at origin.md.
    let note_b = NoteId::from_bytes([224; 16]);
    let cipher_b = format!("---\nclass: encrypted-note\ntitle: b\n---\n```age\n{ARMOR}```\n");
    let mint_b = fixture
        .store
        .mint_and_purge(
            ctx.clone(),
            Mutation {
                identity: identity(&fixture.scope, 224),
                preconditions: Preconditions {
                    revision: Some(base_a.note.revision.clone()),
                    ..Default::default()
                },
                input: MintAndPurge {
                    old_note: note_a.clone(),
                    expected_revision: base_a.note.revision,
                    new_note: note_b.clone(),
                    new_slug: None,
                    encrypted_carrier: cipher_b,
                },
            },
        )
        .await
        .unwrap();

    let note_c = NoteId::from_bytes([225; 16]);
    let cipher_c = format!("---\nclass: encrypted-note\ntitle: c\n---\n```age\n{ARMOR}```\n");
    let mint_c_mutation = Mutation {
        identity: identity(&fixture.scope, 225),
        preconditions: Preconditions {
            revision: Some(mint_b.value.new_note.revision.clone()),
            ..Default::default()
        },
        input: MintAndPurge {
            old_note: note_b,
            expected_revision: mint_b.value.new_note.revision,
            new_note: note_c.clone(),
            new_slug: None,
            encrypted_carrier: cipher_c,
        },
    };
    fixture
        .store
        .mint_and_purge(ctx.clone(), mint_c_mutation.clone())
        .await
        .unwrap();

    let worker = fixture.start().await;
    let state = ready(&mut worker.status(), |state| {
        disk_id(&origin_file) == Some(note_c.clone()) && !state.conflicts.is_empty()
    })
    .await;
    assert!(
        state
            .conflicts
            .iter()
            .any(|issue| issue.reason == ConflictReason::CaptureUnverified),
        "{state:?}"
    );
    let pending = worker
        .mint_and_purge(mint_c_mutation.clone())
        .await
        .unwrap();
    assert_eq!(
        pending.publication,
        ConversionPublication::CleanupPending,
        "RPC replay B -> C must report CleanupPending while moved plaintext stage of A is held"
    );

    drop(held_stage);
    let complete = worker.mint_and_purge(mint_c_mutation).await.unwrap();
    assert_eq!(complete.publication, ConversionPublication::Complete);
    let cleared = ready(&mut worker.status(), |state| state.conflicts.is_empty()).await;
    assert!(cleared.conflicts.is_empty(), "{cleared:?}");
    worker.shutdown().await.unwrap();
    fixture.runtime.shutdown().await.unwrap();
}

#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn live_conversion_unblocks_when_applied_move_intent_was_unresolved() {
    const ARMOR: &str = include_str!("../../../notarium-syntax/tests/fixtures/age-v1.asc");
    let fixture = Fixture::open().await;
    let note_a = fixture.create("live-before", 226).await;
    let worker = fixture.start().await;
    let before = Path::new("live-before.md");
    let after = Path::new("live-after.md");
    let before_file = fixture.root.join(before);
    let after_file = fixture.root.join(after);
    ready(&mut worker.status(), |_| {
        disk_id(&before_file) == Some(note_a.clone())
    })
    .await;
    worker.shutdown().await.unwrap();

    let ctx = context(&fixture.scope);
    let binding = fixture.store.vault_binding(&ctx).await.unwrap().unwrap();
    let vault = fixture.roots.vault().unwrap();
    let s0 = vault.read(before, 8192).unwrap().unwrap();
    let rev1 = fixture
        .store
        .read_vault_note(&ctx, &note_a)
        .await
        .unwrap()
        .unwrap();

    // Seed an applied PublishPurpose::Note move intent for A at live-after.md with a
    // mismatched carrier digest so confirm_observation fails with PortError::Domain(_)
    // (InvalidDigest) while A is live, leaving op_move active in Watching with
    // UnresolvedPublication while live-after.md has no SQL owner.
    let after_body =
        carrier::materialize("# Applied move copy of A\n", DocClass::UserDoc, &note_a).unwrap();
    fs::write(&after_file, &after_body).unwrap();
    let after_stamp = vault.read(after, 8192).unwrap().unwrap().stamp;
    let op_move = ContentDigest::from_bytes([0x84; 32]);
    let journal_dir = fixture
        .roots
        .data_root()
        .root()
        .join(format!("vault-notes-{}", binding.scope.space_id))
        .join(binding.generation.to_hex());
    fs::create_dir_all(&journal_dir).unwrap();
    let i_move = serde_json::json!({
        "scope": binding.scope,
        "generation": binding.generation,
        "id": op_move,
        "target": after,
        "disposing": false,
        "action": { "Publish": {
            "desired": { "ancestors": [], "note": note_a, "revision": rev1.note.revision,
                "carrier_digest": ContentDigest::from_bytes([0xee; 32]),
                "disk_digest": after_stamp.digest, "conversion_path": null },
            "purpose": "Note", "expected": null, "staged": after_stamp,
            "retire": [before, s0.stamp], "abandoned": false,
        }}
    });
    fs::write(
        journal_dir.join(format!("{}.intent", op_move.to_hex())),
        serde_json::to_vec(&i_move).unwrap(),
    )
    .unwrap();

    let worker = fixture.start().await;
    let mut status = worker.status();
    let stalled = tokio::time::timeout(
        Duration::from_secs(10),
        ready(&mut status, |state| {
            state.conflicts.iter().any(|issue| {
                issue.path == "live-after.md"
                    && issue.reason == ConflictReason::UnresolvedPublication
            })
        }),
    )
    .await
    .unwrap_or_else(|_| panic!("did not stall: {:?}", *status.borrow()));
    assert!(before_file.exists(), "{stalled:?}");
    assert_eq!(disk_id(&after_file), Some(note_a.clone()), "{stalled:?}");

    // While the worker remains live and idle in Watching (no restart, no manual
    // reconcile), commit A -> B in SQL. apply_conversion must resolve the moved
    // intent inline without a full-vault reconcile_all, withdraw A's moved copy
    // at live-after.md, and install B at live-before.md.
    let note_b = NoteId::from_bytes([228; 16]);
    let cipher_b = format!("---\nclass: encrypted-note\ntitle: b\n---\n```age\n{ARMOR}```\n");
    fixture
        .store
        .mint_and_purge(
            ctx.clone(),
            Mutation {
                identity: identity(&fixture.scope, 228),
                preconditions: Preconditions {
                    revision: Some(rev1.note.revision.clone()),
                    ..Default::default()
                },
                input: MintAndPurge {
                    old_note: note_a,
                    expected_revision: rev1.note.revision,
                    new_note: note_b.clone(),
                    new_slug: None,
                    encrypted_carrier: cipher_b,
                },
            },
        )
        .await
        .unwrap();

    let settled = tokio::time::timeout(
        Duration::from_secs(10),
        ready(&mut status, |state| {
            disk_id(&before_file) == Some(note_b.clone())
                && !after_file.exists()
                && state.conflicts.is_empty()
        }),
    )
    .await
    .expect("live conversion must unblock an applied unresolved move intent without restart");
    assert!(settled.conflicts.is_empty(), "{settled:?}");
    assert_eq!(
        settled.work.enumerated_directories, stalled.work.enumerated_directories,
        "inline moved-intent recovery must not trigger a full-vault directory scan"
    );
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

#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn materialize_does_not_cancel_foreign_conversion_withdrawal_at_path() {
    const ARMOR: &str = include_str!("../../../notarium-syntax/tests/fixtures/age-v1.asc");
    let fixture = Fixture::open().await;
    let note_a = fixture.create("foreign-before", 214).await;
    let note_blocker = fixture.create("foreign-after", 215).await;
    let worker = fixture.start().await;
    let before = Path::new("foreign-before.md");
    let after = Path::new("foreign-after.md");
    let before_file = fixture.root.join(before);
    let after_file = fixture.root.join(after);
    ready(&mut worker.status(), |_| {
        disk_id(&before_file) == Some(note_a.clone())
            && disk_id(&after_file) == Some(note_blocker.clone())
    })
    .await;
    worker.shutdown().await.unwrap();

    let ctx = context(&fixture.scope);
    let binding = fixture.store.vault_binding(&ctx).await.unwrap().unwrap();
    let vault = fixture.roots.vault().unwrap();
    let s0 = vault.read(before, 8192).unwrap().unwrap();
    let base_a = fixture
        .store
        .read_vault_note(&ctx, &note_a)
        .await
        .unwrap()
        .unwrap();

    // Overwrite foreign-after.md (owned in SQL by note_blocker) with an applied
    // move copy of note_a so A -> B plans a Conversion withdrawal at foreign-after.md
    // that conflicts with note_blocker's SQL observation.
    let after_body =
        carrier::materialize("# Applied move copy of A\n", DocClass::UserDoc, &note_a).unwrap();
    fs::write(&after_file, &after_body).unwrap();
    let after_stamp = vault.read(after, 8192).unwrap().unwrap().stamp;
    let op_move = ContentDigest::from_bytes([0x85; 32]);
    let journal_dir = fixture
        .roots
        .data_root()
        .root()
        .join(format!("vault-notes-{}", binding.scope.space_id))
        .join(binding.generation.to_hex());
    fs::create_dir_all(&journal_dir).unwrap();
    let i_move = serde_json::json!({
        "scope": binding.scope,
        "generation": binding.generation,
        "id": op_move,
        "target": after,
        "disposing": false,
        "action": { "Publish": {
            "desired": { "ancestors": [], "note": note_a, "revision": base_a.note.revision,
                "carrier_digest": base_a.carrier_digest, "disk_digest": after_stamp.digest, "conversion_path": null },
            "purpose": "Note", "expected": null, "staged": after_stamp,
            "retire": [before, s0.stamp], "abandoned": false,
        }}
    });
    fs::write(
        journal_dir.join(format!("{}.intent", op_move.to_hex())),
        serde_json::to_vec(&i_move).unwrap(),
    )
    .unwrap();

    let note_b = NoteId::from_bytes([216; 16]);
    let cipher_b = format!("---\nclass: encrypted-note\ntitle: b\n---\n```age\n{ARMOR}```\n");
    let mint_b_mutation = Mutation {
        identity: identity(&fixture.scope, 216),
        preconditions: Preconditions {
            revision: Some(base_a.note.revision.clone()),
            ..Default::default()
        },
        input: MintAndPurge {
            old_note: note_a.clone(),
            expected_revision: base_a.note.revision,
            new_note: note_b.clone(),
            new_slug: None,
            encrypted_carrier: cipher_b,
        },
    };
    fixture
        .store
        .mint_and_purge(ctx.clone(), mint_b_mutation.clone())
        .await
        .unwrap();

    let worker = fixture.start().await;
    let mut status = worker.status();
    let state = tokio::time::timeout(
        Duration::from_secs(10),
        ready(&mut status, |state| {
            disk_id(&before_file) == Some(note_b.clone())
                && state
                    .conflicts
                    .iter()
                    .any(|issue| issue.path == "foreign-after.md")
        }),
    )
    .await
    .expect("foreign-after.md conflict must remain reported after materialize(note_blocker)");
    assert!(
        state
            .conflicts
            .iter()
            .any(|issue| issue.path == "foreign-after.md"),
        "materialize(note_blocker) must not cancel A's conversion withdrawal: {state:?}"
    );
    let intent_files: Vec<_> = fs::read_dir(&journal_dir)
        .unwrap()
        .filter_map(Result::ok)
        .filter(|e| e.path().extension().and_then(|s| s.to_str()) == Some("intent"))
        .collect();
    assert_eq!(
        intent_files.len(),
        1,
        "conversion withdrawal intent must survive materialize(note_blocker)"
    );
    let intent_json: serde_json::Value =
        serde_json::from_slice(&fs::read(intent_files[0].path()).unwrap()).unwrap();
    assert_eq!(
        intent_json["action"]["Withdraw"]["owner"],
        serde_json::json!({ "Conversion": { "old": note_a, "successor": note_b } }),
    );
    let replay = worker.mint_and_purge(mint_b_mutation).await.unwrap();
    assert_eq!(
        replay.publication,
        ConversionPublication::CleanupPending,
        "retained conversion withdrawal must keep RPC replay in CleanupPending"
    );
    worker.shutdown().await.unwrap();
    fixture.runtime.shutdown().await.unwrap();
}

#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn chained_conversion_promotes_preexisting_note_capture_for_rpc_replay() {
    use notarium_vault::filesystem::VaultDir;

    const ARMOR: &str = include_str!("../../../notarium-syntax/tests/fixtures/age-v1.asc");
    let fixture = Fixture::open().await;
    let note_a = fixture.create("promote-cap", 210).await;
    let worker = fixture.start().await;
    let target = Path::new("promote-cap.md");
    let file = fixture.root.join(target);
    ready(&mut worker.status(), |_| {
        disk_id(&file) == Some(note_a.clone())
    })
    .await;
    worker.shutdown().await.unwrap();

    let ctx = context(&fixture.scope);
    let binding = fixture.store.vault_binding(&ctx).await.unwrap().unwrap();
    let vault = fixture.roots.vault().unwrap();
    let base_a = fixture
        .store
        .read_vault_note(&ctx, &note_a)
        .await
        .unwrap()
        .unwrap();

    // Seed a pre-existing Note(A) retained capture from before conversion started
    // and hold it open writable so finish_conversion_handoff must promote it to
    // Conversion { old: Some(A), successor: C }.
    let op_prior = ContentDigest::from_bytes([0x86; 32]);
    let slot = VaultDir::operation_slot(target, &op_prior.to_hex()).unwrap();
    let staged_old = vault
        .stage(target, &slot, b"# Prior displaced plaintext of A\n")
        .unwrap();
    let held_capture = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(fixture.root.join(&slot))
        .unwrap();
    let journal_dir = fixture
        .roots
        .data_root()
        .root()
        .join(format!("vault-notes-{}", binding.scope.space_id))
        .join(binding.generation.to_hex());
    fs::create_dir_all(&journal_dir).unwrap();
    let capture_record = journal_dir.join(format!("{}.capture", op_prior.to_hex()));
    let prior_capture = serde_json::json!({
        "operation": op_prior,
        "target": target,
        "slot": slot,
        "expected": staged_old,
        "retained_at": fixture.root.join(&slot),
        "unlocated": false,
        "parked": false,
        "disposing": false,
        "owner": { "Note": note_a },
    });
    fs::write(&capture_record, serde_json::to_vec(&prior_capture).unwrap()).unwrap();

    // Offline chained conversions A -> B -> C.
    let note_b = NoteId::from_bytes([211; 16]);
    let cipher_b = format!("---\nclass: encrypted-note\ntitle: b\n---\n```age\n{ARMOR}```\n");
    let mint_b = fixture
        .store
        .mint_and_purge(
            ctx.clone(),
            Mutation {
                identity: identity(&fixture.scope, 211),
                preconditions: Preconditions {
                    revision: Some(base_a.note.revision.clone()),
                    ..Default::default()
                },
                input: MintAndPurge {
                    old_note: note_a.clone(),
                    expected_revision: base_a.note.revision,
                    new_note: note_b.clone(),
                    new_slug: None,
                    encrypted_carrier: cipher_b,
                },
            },
        )
        .await
        .unwrap();

    let note_c = NoteId::from_bytes([212; 16]);
    let cipher_c = format!("---\nclass: encrypted-note\ntitle: c\n---\n```age\n{ARMOR}```\n");
    let mint_c_mutation = Mutation {
        identity: identity(&fixture.scope, 212),
        preconditions: Preconditions {
            revision: Some(mint_b.value.new_note.revision.clone()),
            ..Default::default()
        },
        input: MintAndPurge {
            old_note: note_b,
            expected_revision: mint_b.value.new_note.revision,
            new_note: note_c.clone(),
            new_slug: None,
            encrypted_carrier: cipher_c,
        },
    };
    fixture
        .store
        .mint_and_purge(ctx.clone(), mint_c_mutation.clone())
        .await
        .unwrap();

    let worker = fixture.start().await;
    let state = ready(&mut worker.status(), |state| {
        disk_id(&file) == Some(note_c.clone()) && !state.conflicts.is_empty()
    })
    .await;
    assert!(
        state
            .conflicts
            .iter()
            .any(|issue| issue.reason == ConflictReason::CaptureUnverified),
        "{state:?}"
    );
    let promoted: serde_json::Value =
        serde_json::from_slice(&fs::read(&capture_record).unwrap()).unwrap();
    assert_eq!(
        promoted["owner"],
        serde_json::json!({ "Conversion": { "old": note_a, "successor": note_c } }),
        "pre-existing Note(A) capture must be promoted to Conversion {{ old: A, successor: C }}"
    );
    let pending = worker
        .mint_and_purge(mint_c_mutation.clone())
        .await
        .unwrap();
    assert_eq!(
        pending.publication,
        ConversionPublication::CleanupPending,
        "RPC replay B -> C must report CleanupPending while promoted Note(A) capture is held"
    );

    drop(held_capture);
    let complete = worker.mint_and_purge(mint_c_mutation).await.unwrap();
    assert_eq!(complete.publication, ConversionPublication::Complete);
    let cleared = ready(&mut worker.status(), |state| state.conflicts.is_empty()).await;
    assert!(cleared.conflicts.is_empty(), "{cleared:?}");
    worker.shutdown().await.unwrap();
    fixture.runtime.shutdown().await.unwrap();
}

#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn sequential_conversion_retains_promoted_capture_across_superseded_hop() {
    const ARMOR: &str = include_str!("../../../notarium-syntax/tests/fixtures/age-v1.asc");
    let fixture = Fixture::open().await;
    let note_a = fixture.create("seq-hop", 190).await;
    let worker = fixture.start().await;
    let target = Path::new("seq-hop.md");
    let file = fixture.root.join(target);
    ready(&mut worker.status(), |_| {
        disk_id(&file) == Some(note_a.clone())
    })
    .await;

    let ctx = context(&fixture.scope);
    let binding = fixture.store.vault_binding(&ctx).await.unwrap().unwrap();
    let base_a = fixture
        .store
        .read_vault_note(&ctx, &note_a)
        .await
        .unwrap()
        .unwrap();

    // Hold A's plaintext open writable so A -> B completes with a retained capture.
    let held_a = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(&file)
        .unwrap();
    let note_b = NoteId::from_bytes([191; 16]);
    let cipher_b = format!("---\nclass: encrypted-note\ntitle: b\n---\n```age\n{ARMOR}```\n");
    let mint_b = worker
        .mint_and_purge(Mutation {
            identity: identity(&fixture.scope, 191),
            preconditions: Preconditions {
                revision: Some(base_a.note.revision.clone()),
                ..Default::default()
            },
            input: MintAndPurge {
                old_note: note_a.clone(),
                expected_revision: base_a.note.revision,
                new_note: note_b.clone(),
                new_slug: None,
                encrypted_carrier: cipher_b,
            },
        })
        .await
        .unwrap();
    assert_eq!(mint_b.publication, ConversionPublication::CleanupPending);
    assert_eq!(disk_id(&file), Some(note_b.clone()));

    // Sequential B -> C completes; promote_conversion_cleanup must re-key the
    // retained capture to { old: B, successor: C } (not detach from active key B).
    let note_c = NoteId::from_bytes([192; 16]);
    let cipher_c = format!("---\nclass: encrypted-note\ntitle: c\n---\n```age\n{ARMOR}```\n");
    let mint_c = worker
        .mint_and_purge(Mutation {
            identity: identity(&fixture.scope, 192),
            preconditions: Preconditions {
                revision: Some(mint_b.committed.value.new_note.revision.clone()),
                ..Default::default()
            },
            input: MintAndPurge {
                old_note: note_b.clone(),
                expected_revision: mint_b.committed.value.new_note.revision.clone(),
                new_note: note_c.clone(),
                new_slug: None,
                encrypted_carrier: cipher_c,
            },
        })
        .await
        .unwrap();
    assert_eq!(mint_c.publication, ConversionPublication::CleanupPending);
    worker.shutdown().await.unwrap();

    let journal_dir = fixture
        .roots
        .data_root()
        .root()
        .join(format!("vault-notes-{}", binding.scope.space_id))
        .join(binding.generation.to_hex());
    let capture_files: Vec<_> = fs::read_dir(&journal_dir)
        .unwrap()
        .filter_map(Result::ok)
        .filter(|e| e.path().extension().and_then(|s| s.to_str()) == Some("capture"))
        .collect();
    assert_eq!(capture_files.len(), 1);
    let capture_path = capture_files[0].path();
    let cap_json: serde_json::Value =
        serde_json::from_slice(&fs::read(&capture_path).unwrap()).unwrap();
    assert_eq!(
        cap_json["owner"],
        serde_json::json!({ "Conversion": { "old": note_b, "successor": note_c } }),
        "sequential promotion must keep active handoff key B alongside successor C"
    );

    // Simulate C -> D having promoted to { old: C, successor: D } before
    // CursorStale when D -> E raced ahead; restarting must still promote and
    // keep CleanupPending across C -> E.
    let note_d = NoteId::from_bytes([193; 16]);
    let cipher_d = format!("---\nclass: encrypted-note\ntitle: d\n---\n```age\n{ARMOR}```\n");
    let mint_d = fixture
        .store
        .mint_and_purge(
            ctx.clone(),
            Mutation {
                identity: identity(&fixture.scope, 193),
                preconditions: Preconditions {
                    revision: Some(mint_c.committed.value.new_note.revision.clone()),
                    ..Default::default()
                },
                input: MintAndPurge {
                    old_note: note_c.clone(),
                    expected_revision: mint_c.committed.value.new_note.revision,
                    new_note: note_d.clone(),
                    new_slug: None,
                    encrypted_carrier: cipher_d,
                },
            },
        )
        .await
        .unwrap();
    let mut mid_hop = cap_json;
    mid_hop["owner"] = serde_json::json!({ "Conversion": { "old": note_c, "successor": note_d } });
    fs::write(&capture_path, serde_json::to_vec(&mid_hop).unwrap()).unwrap();

    let note_e = NoteId::from_bytes([194; 16]);
    let cipher_e = format!("---\nclass: encrypted-note\ntitle: e\n---\n```age\n{ARMOR}```\n");
    let mint_e_mutation = Mutation {
        identity: identity(&fixture.scope, 194),
        preconditions: Preconditions {
            revision: Some(mint_d.value.new_note.revision.clone()),
            ..Default::default()
        },
        input: MintAndPurge {
            old_note: note_d,
            expected_revision: mint_d.value.new_note.revision,
            new_note: note_e.clone(),
            new_slug: None,
            encrypted_carrier: cipher_e,
        },
    };
    fixture
        .store
        .mint_and_purge(ctx.clone(), mint_e_mutation.clone())
        .await
        .unwrap();

    let worker = fixture.start().await;
    ready(&mut worker.status(), |state| {
        disk_id(&file) == Some(note_e.clone())
            && state
                .conflicts
                .iter()
                .any(|issue| issue.reason == ConflictReason::CaptureUnverified)
    })
    .await;
    let final_cap: serde_json::Value =
        serde_json::from_slice(&fs::read(&capture_path).unwrap()).unwrap();
    assert_eq!(
        final_cap["owner"],
        serde_json::json!({ "Conversion": { "old": note_c, "successor": note_e } }),
    );
    let pending = worker
        .mint_and_purge(mint_e_mutation.clone())
        .await
        .unwrap();
    assert_eq!(pending.publication, ConversionPublication::CleanupPending);

    drop(held_a);
    let complete = worker.mint_and_purge(mint_e_mutation).await.unwrap();
    assert_eq!(complete.publication, ConversionPublication::Complete);
    let cleared = ready(&mut worker.status(), |state| state.conflicts.is_empty()).await;
    assert!(cleared.conflicts.is_empty(), "{cleared:?}");
    worker.shutdown().await.unwrap();
    fixture.runtime.shutdown().await.unwrap();
}

#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn live_conversion_and_rpc_unblock_moved_intent_under_incomplete_inventory() {
    const ARMOR: &str = include_str!("../../../notarium-syntax/tests/fixtures/age-v1.asc");
    let fixture = Fixture::open().await;
    let note_a = fixture.create("incomp-before", 195).await;
    let note_held = fixture.create("incomp-held", 180).await;
    let worker = fixture.start().await;
    let before = Path::new("incomp-before.md");
    let after = Path::new("incomp-after.md");
    let held = Path::new("incomp-held.md");
    let before_file = fixture.root.join(before);
    let after_file = fixture.root.join(after);
    let held_file = fixture.root.join(held);
    ready(&mut worker.status(), |_| {
        disk_id(&before_file) == Some(note_a.clone())
            && disk_id(&held_file) == Some(note_held.clone())
    })
    .await;
    worker.shutdown().await.unwrap();

    let ctx = context(&fixture.scope);
    let binding = fixture.store.vault_binding(&ctx).await.unwrap().unwrap();
    let vault = fixture.roots.vault().unwrap();
    let s0 = vault.read(before, 8192).unwrap().unwrap();
    let rev1 = fixture
        .store
        .read_vault_note(&ctx, &note_a)
        .await
        .unwrap()
        .unwrap();

    // Place a non-portable Windows reserved filename so inventory_incomplete == true
    // regardless of process privileges, and verify UnsafePath explicitly below.
    let aux_file = fixture.root.join("aux.md");
    fs::write(&aux_file, "# Reserved non-portable filename\n").unwrap();

    // Also keep one unrelated open purge handoff (modified file -> ClaimedPurgedIdentity)
    // so any unintended handoff reload after completed RPC replay bumps polled_handoffs.
    fs::write(&held_file, "# Modified before purge\n").unwrap();
    fixture
        .store
        .delete_note(
            ctx.clone(),
            Mutation {
                identity: identity(&fixture.scope, 181),
                preconditions: Preconditions::default(),
                input: DeleteNote {
                    note: note_held,
                    disposition: DeleteDisposition::Purge,
                },
            },
        )
        .await
        .unwrap();

    let after_body = carrier::materialize(
        "# Applied move under incomplete inventory\n",
        DocClass::UserDoc,
        &note_a,
    )
    .unwrap();
    fs::write(&after_file, &after_body).unwrap();
    let after_stamp = vault.read(after, 8192).unwrap().unwrap().stamp;
    let op_move = ContentDigest::from_bytes([0x91; 32]);
    let journal_dir = fixture
        .roots
        .data_root()
        .root()
        .join(format!("vault-notes-{}", binding.scope.space_id))
        .join(binding.generation.to_hex());
    fs::create_dir_all(&journal_dir).unwrap();
    let i_move = serde_json::json!({
        "scope": binding.scope,
        "generation": binding.generation,
        "id": op_move,
        "target": after,
        "disposing": false,
        "action": { "Publish": {
            "desired": { "ancestors": [], "note": note_a, "revision": rev1.note.revision,
                "carrier_digest": ContentDigest::from_bytes([0xee; 32]),
                "disk_digest": after_stamp.digest, "conversion_path": null },
            "purpose": "Note", "expected": null, "staged": after_stamp,
            "retire": [before, s0.stamp], "abandoned": false,
        }}
    });
    fs::write(
        journal_dir.join(format!("{}.intent", op_move.to_hex())),
        serde_json::to_vec(&i_move).unwrap(),
    )
    .unwrap();

    let worker = fixture.start().await;
    let mut status = worker.status();
    let stalled = ready(&mut status, |state| {
        state.conflicts.iter().any(|issue| {
            issue.path == "incomp-after.md" && issue.reason == ConflictReason::UnresolvedPublication
        }) && state
            .conflicts
            .iter()
            .any(|issue| issue.path == "aux.md" && issue.reason == ConflictReason::UnsafePath)
            && state.conflicts.iter().any(|issue| {
                issue.path == "incomp-held.md"
                    && issue.reason == ConflictReason::ClaimedPurgedIdentity
            })
    })
    .await;
    assert_eq!(
        fixture
            .store
            .vault_handoffs_page(&ctx, &binding, None, 256)
            .await
            .unwrap()
            .len(),
        1,
        "{stalled:?}"
    );

    // Direct worker.mint_and_purge RPC must resolve the moved intent and install B
    // immediately even while inventory_incomplete is true.
    let note_b = NoteId::from_bytes([196; 16]);
    let cipher_b = format!("---\nclass: encrypted-note\ntitle: b\n---\n```age\n{ARMOR}```\n");
    let mint_b_mutation = Mutation {
        identity: identity(&fixture.scope, 196),
        preconditions: Preconditions {
            revision: Some(rev1.note.revision.clone()),
            ..Default::default()
        },
        input: MintAndPurge {
            old_note: note_a,
            expected_revision: rev1.note.revision,
            new_note: note_b.clone(),
            new_slug: None,
            encrypted_carrier: cipher_b,
        },
    };
    let converted = worker
        .mint_and_purge(mint_b_mutation.clone())
        .await
        .unwrap();
    assert_eq!(
        converted.publication,
        ConversionPublication::Complete,
        "apply_conversion must unblock moved intent directly even with incomplete inventory"
    );
    assert_eq!(disk_id(&before_file), Some(note_b));
    assert!(!after_file.exists());
    // Wait for the post-conversion sync_step to settle (only note_held's handoff remains).
    let quiet_before = ready(&mut status, |state| {
        !state
            .conflicts
            .iter()
            .any(|issue| issue.path == "incomp-after.md")
            && state.work.polled_handoffs > stalled.work.polled_handoffs
    })
    .await;
    assert_eq!(
        fixture
            .store
            .vault_handoffs_page(&ctx, &binding, None, 256)
            .await
            .unwrap()
            .len(),
        1,
        "unrelated open handoff must stay present during replay poll check"
    );

    // Replaying the already-completed RPC must NOT invalidate handoffs.through,
    // so the subsequent sync_step triggered by Control::Convert neither polls
    // the non-empty vault_handoffs table nor rescans directories.
    let replay = worker.mint_and_purge(mint_b_mutation).await.unwrap();
    assert_eq!(replay.publication, ConversionPublication::Complete);
    // Touch an unrelated scratch note and wait for its canonical import so we
    // observe a full sync_step after the replay rather than the RPC's own read.
    let probe = fixture.root.join("probe.md");
    fs::write(&probe, "# Probe\n").unwrap();
    let quiet_after = ready(&mut status, |state| {
        disk_id(&probe).is_some() && state.cursor > quiet_before.cursor
    })
    .await;
    assert_eq!(
        quiet_after.work.polled_handoffs, quiet_before.work.polled_handoffs,
        "completed RPC replay must not trigger extra handoff table polls"
    );
    assert_eq!(
        quiet_after.work.enumerated_directories, quiet_before.work.enumerated_directories,
        "completed RPC replay must not trigger extra directory scans"
    );
    worker.shutdown().await.unwrap();
    fixture.runtime.shutdown().await.unwrap();
}

#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn plan_withdrawal_as_keeps_distinct_stamps_separate_on_same_path() {
    const ARMOR: &str = include_str!("../../../notarium-syntax/tests/fixtures/age-v1.asc");
    let fixture = Fixture::open().await;
    let note_a = fixture.create("alias-origin", 197).await;
    let note_other = fixture.create("alias-other", 198).await;
    let worker = fixture.start().await;
    let origin = Path::new("alias-origin.md");
    let shared = Path::new("alias-shared.md");
    let origin_file = fixture.root.join(origin);
    ready(&mut worker.status(), |_| {
        disk_id(&origin_file) == Some(note_a.clone())
    })
    .await;
    worker.shutdown().await.unwrap();

    let ctx = context(&fixture.scope);
    let binding = fixture.store.vault_binding(&ctx).await.unwrap().unwrap();
    let vault = fixture.roots.vault().unwrap();
    let s0 = vault.read(origin, 8192).unwrap().unwrap();
    let base_a = fixture
        .store
        .read_vault_note(&ctx, &note_a)
        .await
        .unwrap()
        .unwrap();

    // First write an unrelated file at shared.md to record a stale Withdraw W_other,
    // then replace shared.md with note_a's applied move copy (different FileStamp).
    let shared_file = fixture.root.join(shared);
    fs::write(&shared_file, "# Unrelated stale withdrawal target\n").unwrap();
    let other_stamp = vault.read(shared, 8192).unwrap().unwrap().stamp;
    fs::remove_file(&shared_file).unwrap();

    let after_body =
        carrier::materialize("# Applied move copy of A\n", DocClass::UserDoc, &note_a).unwrap();
    fs::write(&shared_file, &after_body).unwrap();
    let after_stamp = vault.read(shared, 8192).unwrap().unwrap().stamp;
    assert_ne!(other_stamp, after_stamp);

    let journal_dir = fixture
        .roots
        .data_root()
        .root()
        .join(format!("vault-notes-{}", binding.scope.space_id))
        .join(binding.generation.to_hex());
    fs::create_dir_all(&journal_dir).unwrap();
    let op_other = ContentDigest::from_bytes([0x92; 32]);
    let w_other = serde_json::json!({
        "scope": binding.scope,
        "generation": binding.generation,
        "id": op_other,
        "target": shared,
        "disposing": false,
        "action": { "Withdraw": { "expected": other_stamp, "owner": { "Note": note_other } } },
    });
    fs::write(
        journal_dir.join(format!("{}.intent", op_other.to_hex())),
        serde_json::to_vec(&w_other).unwrap(),
    )
    .unwrap();
    let op_move = ContentDigest::from_bytes([0x93; 32]);
    let i_move = serde_json::json!({
        "scope": binding.scope,
        "generation": binding.generation,
        "id": op_move,
        "target": shared,
        "disposing": false,
        "action": { "Publish": {
            "desired": { "ancestors": [], "note": note_a, "revision": base_a.note.revision,
                "carrier_digest": base_a.carrier_digest, "disk_digest": after_stamp.digest, "conversion_path": null },
            "purpose": "Note", "expected": null, "staged": after_stamp,
            "retire": [origin, s0.stamp], "abandoned": false,
        }}
    });
    fs::write(
        journal_dir.join(format!("{}.intent", op_move.to_hex())),
        serde_json::to_vec(&i_move).unwrap(),
    )
    .unwrap();

    let note_b = NoteId::from_bytes([199; 16]);
    let cipher_b = format!("---\nclass: encrypted-note\ntitle: b\n---\n```age\n{ARMOR}```\n");
    fixture
        .store
        .mint_and_purge(
            ctx.clone(),
            Mutation {
                identity: identity(&fixture.scope, 199),
                preconditions: Preconditions {
                    revision: Some(base_a.note.revision.clone()),
                    ..Default::default()
                },
                input: MintAndPurge {
                    old_note: note_a,
                    expected_revision: base_a.note.revision,
                    new_note: note_b.clone(),
                    new_slug: None,
                    encrypted_carrier: cipher_b,
                },
            },
        )
        .await
        .unwrap();

    // Recovery must plan a separate Conversion withdrawal for after_stamp instead
    // of aliasing W_other, withdraw A's plaintext copy at shared.md, and install B.
    let worker = fixture.start().await;
    let settled = ready(&mut worker.status(), |_| {
        disk_id(&origin_file) == Some(note_b.clone()) && !shared_file.exists()
    })
    .await;
    assert!(
        !shared_file.exists(),
        "A's moved plaintext copy must be withdrawn rather than aliased onto W_other: {settled:?}"
    );
    assert_eq!(disk_id(&origin_file), Some(note_b));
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

#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mtime_touch_on_pending_withdrawal_reuses_intent_without_phantom_capture() {
    use std::os::unix::fs::PermissionsExt;
    use std::time::SystemTime;

    if rustix::process::geteuid().as_raw() == 0 {
        return;
    }
    let fixture = Fixture::open().await;
    let target = Path::new("Sub/touched.md");
    let file = fixture.root.join(target);
    let dir = fixture.root.join("Sub");
    fs::create_dir(&dir).unwrap();
    fs::write(&file, "# Touched withdrawal note\n").unwrap();
    let worker = fixture.start().await;
    let mut status = worker.status();
    ready(&mut status, |_| disk_id(&file).is_some()).await;
    let note = disk_id(&file).unwrap();

    let ctx = context(&fixture.scope);
    let binding = fixture.store.vault_binding(&ctx).await.unwrap().unwrap();
    let journal_dir = fixture
        .roots
        .data_root()
        .root()
        .join(format!("vault-notes-{}", binding.scope.space_id))
        .join(binding.generation.to_hex());

    // Make Sub read-only (0o555) so withdrawal fails with EACCES while the file
    // remains owner-writable for mtime updates.
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o555)).unwrap();
    fixture
        .store
        .delete_note(
            ctx.clone(),
            Mutation {
                identity: identity(&fixture.scope, 184),
                preconditions: Preconditions::default(),
                input: DeleteNote {
                    note,
                    disposition: DeleteDisposition::Purge,
                },
            },
        )
        .await
        .unwrap();

    let blocked = tokio::time::timeout(
        Duration::from_secs(10),
        ready(&mut status, |state| {
            state
                .conflicts
                .iter()
                .any(|issue| issue.path == "Sub/touched.md")
        }),
    )
    .await
    .unwrap_or_else(|_| panic!("mtime test did not block: {:?}", *status.borrow()));
    let intents_before: Vec<_> = fs::read_dir(&journal_dir)
        .unwrap()
        .filter_map(Result::ok)
        .filter(|e| e.path().extension().and_then(|s| s.to_str()) == Some("intent"))
        .collect();
    assert_eq!(intents_before.len(), 1, "{blocked:?}");

    // Touch mtime on the pending withdrawal target without changing content or inode.
    fs::OpenOptions::new()
        .write(true)
        .open(&file)
        .unwrap()
        .set_modified(SystemTime::now() + Duration::from_secs(5))
        .unwrap();
    worker.reconcile().await.unwrap();
    ready(&mut status, |state| {
        state.work.polled_handoffs > blocked.work.polled_handoffs
    })
    .await;
    let intents_after: Vec<_> = fs::read_dir(&journal_dir)
        .unwrap()
        .filter_map(Result::ok)
        .filter(|e| e.path().extension().and_then(|s| s.to_str()) == Some("intent"))
        .collect();
    assert_eq!(
        intents_after.len(),
        1,
        "mtime touch must reuse the existing withdrawal intent instead of creating a duplicate"
    );

    // Restoring 0o755 must cleanly withdraw the file and retire the purge handoff
    // with zero phantom CaptureUnverified captures.
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o755)).unwrap();
    worker.reconcile().await.unwrap();
    let cleared = tokio::time::timeout(
        Duration::from_secs(10),
        ready(&mut status, |state| {
            !file.exists() && state.conflicts.is_empty()
        }),
    )
    .await
    .expect("withdrawal must finish cleanly without phantom capture after mtime touch");
    assert!(cleared.conflicts.is_empty(), "{cleared:?}");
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

#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn clearing_unsafe_path_on_moved_note_intent_unblocks_live_conversion() {
    use notarium_vault::filesystem::VaultDir;

    const ARMOR: &str = include_str!("../../../notarium-syntax/tests/fixtures/age-v1.asc");
    let fixture = Fixture::open().await;
    let note_a = fixture.create("obst-before", 185).await;
    let worker = fixture.start().await;
    let before = Path::new("obst-before.md");
    let after = Path::new("obst-dir/obst-after.md");
    let before_file = fixture.root.join(before);
    ready(&mut worker.status(), |_| {
        disk_id(&before_file) == Some(note_a.clone())
    })
    .await;
    worker.shutdown().await.unwrap();

    let ctx = context(&fixture.scope);
    let binding = fixture.store.vault_binding(&ctx).await.unwrap().unwrap();
    let vault = fixture.roots.vault().unwrap();
    let s0 = vault.read(before, 8192).unwrap().unwrap();
    let base_a = fixture
        .store
        .read_vault_note(&ctx, &note_a)
        .await
        .unwrap()
        .unwrap();

    // Stage an unapplied moved Publish(Note) intent at obst-dir/obst-after.md, then replace
    // parent obst-dir with a regular non-note file so vault.entry_kind fails with path_error
    // (recording UnsafePath in resolve_moved_note_intents while inventory_incomplete stays false).
    let op_move = ContentDigest::from_bytes([0x94; 32]);
    let slot = VaultDir::operation_slot(after, &op_move.to_hex()).unwrap();
    let staged_body =
        carrier::materialize("# Unapplied moved stage of A\n", DocClass::UserDoc, &note_a).unwrap();
    fs::create_dir(fixture.root.join("obst-dir")).unwrap();
    let staged = vault.stage(after, &slot, staged_body.as_bytes()).unwrap();
    let obst_dir = fixture.root.join("obst-dir");
    let obst_saved = fixture.root.join("obst-dir-saved");
    fs::rename(&obst_dir, &obst_saved).unwrap();
    fs::write(&obst_dir, b"not a directory").unwrap();

    let journal_dir = fixture
        .roots
        .data_root()
        .root()
        .join(format!("vault-notes-{}", binding.scope.space_id))
        .join(binding.generation.to_hex());
    fs::create_dir_all(&journal_dir).unwrap();
    let i_move = serde_json::json!({
        "scope": binding.scope,
        "generation": binding.generation,
        "id": op_move,
        "target": after,
        "disposing": false,
        "action": { "Publish": {
            "desired": { "ancestors": [FolderId::from_bytes([185; 16])], "note": note_a, "revision": base_a.note.revision,
                "carrier_digest": base_a.carrier_digest, "disk_digest": staged.digest, "conversion_path": null },
            "purpose": "Note", "expected": null, "staged": staged,
            "retire": [before, s0.stamp], "abandoned": false,
        }}
    });
    fs::write(
        journal_dir.join(format!("{}.intent", op_move.to_hex())),
        serde_json::to_vec(&i_move).unwrap(),
    )
    .unwrap();

    let note_b = NoteId::from_bytes([186; 16]);
    let cipher_b = format!("---\nclass: encrypted-note\ntitle: b\n---\n```age\n{ARMOR}```\n");
    fixture
        .store
        .mint_and_purge(
            ctx.clone(),
            Mutation {
                identity: identity(&fixture.scope, 186),
                preconditions: Preconditions {
                    revision: Some(base_a.note.revision.clone()),
                    ..Default::default()
                },
                input: MintAndPurge {
                    old_note: note_a.clone(),
                    expected_revision: base_a.note.revision,
                    new_note: note_b.clone(),
                    new_slug: None,
                    encrypted_carrier: cipher_b,
                },
            },
        )
        .await
        .unwrap();

    let worker = fixture.start().await;
    let mut status = worker.status();
    let blocked = tokio::time::timeout(
        Duration::from_secs(10),
        ready(&mut status, |state| {
            state.conflicts.iter().any(|issue| {
                issue.path == "obst-dir/obst-after.md" && issue.reason == ConflictReason::UnsafePath
            })
        }),
    )
    .await
    .unwrap_or_else(|_| {
        panic!(
            "obstruction test did not block: status={:?} before={:?}",
            *status.borrow(),
            disk_id(&before_file),
        )
    });
    assert_eq!(disk_id(&before_file), Some(note_a), "{blocked:?}");

    // Removing the obstructing file and restoring obst-dir live (no restart, no manual
    // reconcile) must wake apply_handoffs, clean the moved intent, and complete A -> B.
    fs::remove_file(&obst_dir).unwrap();
    fs::rename(&obst_saved, &obst_dir).unwrap();
    let settled = tokio::time::timeout(
        Duration::from_secs(10),
        ready(&mut status, |state| {
            disk_id(&before_file) == Some(note_b.clone()) && state.conflicts.is_empty()
        }),
    )
    .await
    .expect("removing UnsafePath obstruction on moved note intent must unblock live conversion");
    assert!(settled.conflicts.is_empty(), "{settled:?}");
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

#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn conversion_target_obstructed_by_directory_keeps_unsafe_path_conflict() {
    const ARMOR: &str = include_str!("../../../notarium-syntax/tests/fixtures/age-v1.asc");
    let fixture = Fixture::open().await;
    let note_a = fixture.create("dir-conv", 170).await;
    let worker = fixture.start().await;
    let target = Path::new("dir-conv.md");
    let file = fixture.root.join(target);
    ready(&mut worker.status(), |_| {
        disk_id(&file) == Some(note_a.clone())
    })
    .await;
    worker.shutdown().await.unwrap();

    let ctx = context(&fixture.scope);
    let base_a = fixture
        .store
        .read_vault_note(&ctx, &note_a)
        .await
        .unwrap()
        .unwrap();
    let note_b = NoteId::from_bytes([171; 16]);
    let cipher_b = format!("---\nclass: encrypted-note\ntitle: b\n---\n```age\n{ARMOR}```\n");
    fixture
        .store
        .mint_and_purge(
            ctx.clone(),
            Mutation {
                identity: identity(&fixture.scope, 171),
                preconditions: Preconditions {
                    revision: Some(base_a.note.revision.clone()),
                    ..Default::default()
                },
                input: MintAndPurge {
                    old_note: note_a,
                    expected_revision: base_a.note.revision,
                    new_note: note_b,
                    new_slug: None,
                    encrypted_carrier: cipher_b,
                },
            },
        )
        .await
        .unwrap();

    // Replace the conversion source file with a readable directory; inventory
    // must not wipe the UnsafePath diagnostic recorded by apply_conversion.
    fs::remove_file(&file).unwrap();
    fs::create_dir(&file).unwrap();

    let worker = fixture.start().await;
    let state = ready(&mut worker.status(), |_| true).await;
    assert!(
        state
            .conflicts
            .iter()
            .any(|issue| issue.path == "dir-conv.md" && issue.reason == ConflictReason::UnsafePath),
        "inventory must preserve UnsafePath on a directory obstructing a conversion source: {state:?}"
    );
    worker.shutdown().await.unwrap();
    fixture.runtime.shutdown().await.unwrap();
}

#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn polling_fallback_recovers_abandoned_partial_stage_after_slot_removal() {
    use notarium_vault::filesystem::VaultDir;
    use std::os::unix::fs::PermissionsExt;

    let fixture = Fixture::open().await;
    let note_a = fixture.create("poll-stage", 172).await;
    let worker = fixture.start().await;
    let target = Path::new("poll-stage.md");
    let file = fixture.root.join(target);
    ready(&mut worker.status(), |_| {
        disk_id(&file) == Some(note_a.clone())
    })
    .await;
    worker.shutdown().await.unwrap();

    let ctx = context(&fixture.scope);
    let binding = fixture.store.vault_binding(&ctx).await.unwrap().unwrap();
    let vault = fixture.roots.vault().unwrap();
    let s0 = vault.read(target, 8192).unwrap().unwrap();
    let base_a = fixture
        .store
        .read_vault_note(&ctx, &note_a)
        .await
        .unwrap()
        .unwrap();

    // Force polling fallback via an unrelated 0o000 directory.
    let Some(blocked) = block_native_watch(&fixture) else {
        fixture.runtime.shutdown().await.unwrap();
        return;
    };

    // Seed an orphan unstamped Publish(Conversion) intent with a partial stage file
    // so recovery sets abandoned=true and keys UnresolvedPublication on the slot.
    let op_orphan = ContentDigest::from_bytes([0x95; 32]);
    let slot = VaultDir::operation_slot(target, &op_orphan.to_hex()).unwrap();
    let slot_path = fixture.root.join(&slot);
    fs::write(&slot_path, b"partial-stage-bytes").unwrap();
    let journal_dir = fixture
        .roots
        .data_root()
        .root()
        .join(format!("vault-notes-{}", binding.scope.space_id))
        .join(binding.generation.to_hex());
    fs::create_dir_all(&journal_dir).unwrap();
    let i_orphan = serde_json::json!({
        "scope": binding.scope,
        "generation": binding.generation,
        "id": op_orphan,
        "target": target,
        "disposing": false,
        "action": { "Publish": {
            "desired": { "ancestors": [], "note": NoteId::from_bytes([173; 16]), "revision": base_a.note.revision,
                "carrier_digest": base_a.carrier_digest, "disk_digest": ContentDigest::from_bytes([0xaa; 32]), "conversion_path": null },
            "purpose": "Conversion", "expected": s0.stamp, "staged": null,
            "retire": null, "abandoned": false,
        }}
    });
    let intent_path = journal_dir.join(format!("{}.intent", op_orphan.to_hex()));
    fs::write(&intent_path, serde_json::to_vec(&i_orphan).unwrap()).unwrap();

    let worker = fixture.start().await;
    let mut status = worker.status();
    let slot_key = slot.to_string_lossy().into_owned();
    let before = ready(&mut status, |state| {
        state
            .conflicts
            .iter()
            .any(|issue| issue.path == "blocked" && issue.reason == ConflictReason::UnsafePath)
            && state.conflicts.iter().any(|issue| {
                issue.path == slot_key && issue.reason == ConflictReason::UnresolvedPublication
            })
    })
    .await;

    // Without touching the filesystem, prove Coverage::Poll actually ticked
    // (enumerated_directories advances only in polling fallback, never under
    // an idle native watch) while preserving the unresolved partial stage.
    let polled = tokio::time::timeout(
        Duration::from_secs(10),
        ready(&mut status, |state| {
            state.work.enumerated_directories > before.work.enumerated_directories
        }),
    )
    .await
    .expect("worker must be in polling fallback and advance enumerated_directories");
    assert!(
        intent_path.exists()
            && polled.conflicts.iter().any(|issue| {
                issue.path == slot_key && issue.reason == ConflictReason::UnresolvedPublication
            }),
        "polling must keep the abandoned partial-stage conflict until removed: {polled:?}"
    );

    // Remove the partial stage file while still in polling fallback (no manual reconcile).
    fs::remove_file(&slot_path).unwrap();
    let cleared = tokio::time::timeout(
        Duration::from_secs(10),
        ready(&mut status, |state| {
            !intent_path.exists() && !state.conflicts.iter().any(|issue| issue.path == slot_key)
        }),
    )
    .await
    .expect("polling fallback must clear abandoned partial-stage intent after slot removal");
    assert!(
        cleared
            .conflicts
            .iter()
            .any(|issue| issue.path == "blocked" && issue.reason == ConflictReason::UnsafePath),
        "polling lock should remain active throughout recovery: {cleared:?}"
    );

    fs::set_permissions(&blocked, fs::Permissions::from_mode(0o700)).unwrap();
    worker.shutdown().await.unwrap();
    fixture.runtime.shutdown().await.unwrap();
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn conversion_source_under_symlink_parent_keeps_unsafe_path_conflict() {
    use std::os::unix::fs::symlink;

    const ARMOR: &str = include_str!("../../../notarium-syntax/tests/fixtures/age-v1.asc");
    let fixture = Fixture::open().await;
    let sub_dir = fixture.root.join("sub");
    fs::create_dir(&sub_dir).unwrap();
    let file = sub_dir.join("dir-conv.md");
    fs::write(&file, "# Symlink parent conversion\n").unwrap();

    let worker = fixture.start().await;
    ready(&mut worker.status(), |_| disk_id(&file).is_some()).await;
    let note_a = disk_id(&file).unwrap();
    worker.shutdown().await.unwrap();

    let ctx = context(&fixture.scope);
    let base_a = fixture
        .store
        .read_vault_note(&ctx, &note_a)
        .await
        .unwrap()
        .unwrap();
    let note_b = NoteId::from_bytes([174; 16]);
    let cipher_b = format!("---\nclass: encrypted-note\ntitle: b\n---\n```age\n{ARMOR}```\n");
    fixture
        .store
        .mint_and_purge(
            ctx.clone(),
            Mutation {
                identity: identity(&fixture.scope, 174),
                preconditions: Preconditions {
                    revision: Some(base_a.note.revision.clone()),
                    ..Default::default()
                },
                input: MintAndPurge {
                    old_note: note_a,
                    expected_revision: base_a.note.revision,
                    new_note: note_b,
                    new_slug: None,
                    encrypted_carrier: cipher_b,
                },
            },
        )
        .await
        .unwrap();

    // Replace the parent folder with a symlink; inventory unseen cleanup must
    // preserve UnsafePath for the blocked conversion source.
    let outside = tempfile::tempdir().unwrap();
    fs::remove_dir_all(&sub_dir).unwrap();
    symlink(outside.path(), &sub_dir).unwrap();

    let worker = fixture.start().await;
    let state = ready(&mut worker.status(), |_| true).await;
    assert!(
        state.conflicts.iter().any(|issue| {
            issue.path == "sub/dir-conv.md" && issue.reason == ConflictReason::UnsafePath
        }),
        "inventory unseen cleanup must preserve UnsafePath for conversion sources: {state:?}"
    );
    worker.shutdown().await.unwrap();
    fixture.runtime.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn withdraw_handoff_preserves_unsafe_path_and_recovers_orphan_conversion_on_rmdir() {
    let fixture = Fixture::open().await;
    let ctx = context(&fixture.scope);
    let sibling = fixture.create("sibling-trash", 176).await;
    let parent_dir = fixture.root.join("purge-sub");
    fs::create_dir(&parent_dir).unwrap();
    let target = Path::new("purge-sub/purge-dir.md");
    let file = fixture.root.join(target);
    fs::write(&file, "# Purged in subdir\n").unwrap();
    let worker = fixture.start().await;
    let sibling_file = fixture.root.join("sibling-trash.md");
    ready(&mut worker.status(), |_| {
        disk_id(&file).is_some() && disk_id(&sibling_file) == Some(sibling.clone())
    })
    .await;
    let note_a = disk_id(&file).unwrap();
    worker.shutdown().await.unwrap();

    let binding = fixture.store.vault_binding(&ctx).await.unwrap().unwrap();
    let vault = fixture.roots.vault().unwrap();
    let s0 = vault.read(target, 8192).unwrap().unwrap();
    let base_a = fixture
        .store
        .read_vault_note(&ctx, &note_a)
        .await
        .unwrap()
        .unwrap();
    fixture
        .store
        .delete_note(
            ctx.clone(),
            Mutation {
                identity: identity(&fixture.scope, 177),
                preconditions: Preconditions {
                    revision: Some(base_a.note.revision.clone()),
                    ..Default::default()
                },
                input: DeleteNote {
                    note: note_a,
                    disposition: DeleteDisposition::Purge,
                },
            },
        )
        .await
        .unwrap();

    // Seed a staged orphan Publish(Conversion) intent under purge-sub, then replace
    // purge-sub with a regular non-note file so recover_published records UnsafePath
    // while read_retired_file treats purge-sub/purge-dir.md as absent (Ok(None)).
    use notarium_vault::filesystem::VaultDir;
    fs::remove_file(&file).unwrap();
    let op_orphan = ContentDigest::from_bytes([0x96; 32]);
    let stage_slot = VaultDir::operation_slot(target, &op_orphan.to_hex()).unwrap();
    let stage_stamp = vault
        .stage(target, &stage_slot, b"staged-orphan-conversion")
        .unwrap();
    let saved_dir = fixture.root.join("purge-sub-saved");
    fs::rename(&parent_dir, &saved_dir).unwrap();
    fs::write(&parent_dir, b"obstructing parent file").unwrap();
    let journal_dir = fixture
        .roots
        .data_root()
        .root()
        .join(format!("vault-notes-{}", binding.scope.space_id))
        .join(binding.generation.to_hex());
    fs::create_dir_all(&journal_dir).unwrap();
    let i_orphan = serde_json::json!({
        "scope": binding.scope,
        "generation": binding.generation,
        "id": op_orphan,
        "target": target,
        "disposing": false,
        "action": { "Publish": {
            "desired": { "ancestors": [FolderId::from_bytes([178; 16])], "note": NoteId::from_bytes([178; 16]), "revision": base_a.note.revision,
                "carrier_digest": base_a.carrier_digest, "disk_digest": stage_stamp.digest, "conversion_path": null },
            "purpose": "Conversion", "expected": s0.stamp, "staged": stage_stamp,
            "retire": null, "abandoned": false,
        }}
    });
    let intent_path = journal_dir.join(format!("{}.intent", op_orphan.to_hex()));
    fs::write(&intent_path, serde_json::to_vec(&i_orphan).unwrap()).unwrap();

    let worker = fixture.start().await;
    let mut status = worker.status();
    let blocked = ready(&mut status, |_| true).await;
    assert!(
        blocked.conflicts.iter().any(|issue| {
            issue.path == "purge-sub/purge-dir.md" && issue.reason == ConflictReason::UnsafePath
        }),
        "withdraw_handoff must preserve UnsafePath while an intent blocks the path: {blocked:?}"
    );
    assert!(intent_path.exists());

    // Removing the obstructing file and restoring purge-sub under native watch must
    // trigger publication recovery, clear UnsafePath, finish the purge handoff, and
    // restore full inventory coverage so subsequent deletions move notes to Trash.
    fs::remove_file(&parent_dir).unwrap();
    fs::rename(&saved_dir, &parent_dir).unwrap();
    let after_rmdir = tokio::time::timeout(
        Duration::from_secs(10),
        ready(&mut status, |state| {
            !intent_path.exists()
                && !state
                    .conflicts
                    .iter()
                    .any(|issue| issue.path == "purge-sub/purge-dir.md")
        }),
    )
    .await
    .expect("restoring parent dir must recover orphan conversion intent and clear UnsafePath");

    let remaining = fixture
        .store
        .vault_handoffs_page(&ctx, &binding, None, 256)
        .await
        .unwrap();
    assert!(
        remaining.is_empty(),
        "purge handoff must complete after intent clears: {remaining:?}"
    );

    fs::remove_file(&sibling_file).unwrap();
    tokio::time::timeout(
        Duration::from_secs(10),
        ready(&mut status, |state| state.cursor > after_rmdir.cursor),
    )
    .await
    .expect("inventory_incomplete must clear so sibling deletion trashes the note");
    assert!(
        fixture
            .store
            .read_vault_note(&ctx, &sibling)
            .await
            .unwrap()
            .is_none(),
        "sibling deletion must move note to Trash once inventory coverage is restored"
    );

    worker.shutdown().await.unwrap();
    fixture.runtime.shutdown().await.unwrap();
}

#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn polling_fallback_recovers_confirmed_staged_note_intent_after_unsafe_path() {
    use std::os::unix::fs::PermissionsExt;

    let fixture = Fixture::open().await;
    let sub_dir = fixture.root.join("sub");
    fs::create_dir(&sub_dir).unwrap();
    let target = Path::new("sub/moved.md");
    let new_file = fixture.root.join(target);
    fs::write(&new_file, "# Confirmed staged note\n").unwrap();

    let worker = fixture.start().await;
    ready(&mut worker.status(), |_| disk_id(&new_file).is_some()).await;
    let note_n = disk_id(&new_file).unwrap();
    worker.shutdown().await.unwrap();

    let ctx = context(&fixture.scope);
    let binding = fixture.store.vault_binding(&ctx).await.unwrap().unwrap();
    let vault = fixture.roots.vault().unwrap();
    let s_new = vault.read(target, 8192).unwrap().unwrap();
    let old_rel = Path::new("old.md");
    let old_file = fixture.root.join(old_rel);
    fs::write(&old_file, "# Stale retired plaintext\n").unwrap();
    let s_old = vault.read(old_rel, 8192).unwrap().unwrap();
    let base_n = fixture
        .store
        .read_vault_note(&ctx, &note_n)
        .await
        .unwrap()
        .unwrap();

    // Seed an already-confirmed staged Publish(Note) intent with a retired old path.
    let op_move = ContentDigest::from_bytes([0x97; 32]);
    let journal_dir = fixture
        .roots
        .data_root()
        .root()
        .join(format!("vault-notes-{}", binding.scope.space_id))
        .join(binding.generation.to_hex());
    fs::create_dir_all(&journal_dir).unwrap();
    let i_move = serde_json::json!({
        "scope": binding.scope,
        "generation": binding.generation,
        "id": op_move,
        "target": target,
        "disposing": false,
        "action": { "Publish": {
            "desired": { "ancestors": base_n.ancestors, "note": note_n, "revision": base_n.note.revision,
                "carrier_digest": base_n.carrier_digest, "disk_digest": s_new.stamp.digest, "conversion_path": null },
            "purpose": "Note", "expected": null, "staged": s_new.stamp,
            "retire": [old_rel, s_old.stamp], "abandoned": false,
        }}
    });
    let intent_path = journal_dir.join(format!("{}.intent", op_move.to_hex()));
    fs::write(&intent_path, serde_json::to_vec(&i_move).unwrap()).unwrap();

    let Some(blocked) = block_native_watch(&fixture) else {
        fixture.runtime.shutdown().await.unwrap();
        return;
    };
    fs::set_permissions(&sub_dir, fs::Permissions::from_mode(0o000)).unwrap();

    let worker = fixture.start().await;
    let mut status = worker.status();
    ready(&mut status, |state| {
        state
            .conflicts
            .iter()
            .any(|issue| issue.path == "blocked" && issue.reason == ConflictReason::UnsafePath)
            && state.conflicts.iter().any(|issue| {
                issue.path == "sub/moved.md" && issue.reason == ConflictReason::UnsafePath
            })
    })
    .await;
    assert!(intent_path.exists() && old_file.exists());

    // Restore sub/ permissions while remaining in polling fallback.
    fs::set_permissions(&sub_dir, fs::Permissions::from_mode(0o700)).unwrap();
    let recovered = tokio::time::timeout(
        Duration::from_secs(10),
        ready(&mut status, |state| {
            !intent_path.exists()
                && !old_file.exists()
                && !state
                    .conflicts
                    .iter()
                    .any(|issue| issue.path == "sub/moved.md")
        }),
    )
    .await
    .expect("polling fallback must finish confirmed staged note intent and retire old.md");
    assert!(
        recovered
            .conflicts
            .iter()
            .any(|issue| issue.path == "blocked" && issue.reason == ConflictReason::UnsafePath),
        "polling lock should remain active throughout recovery: {recovered:?}"
    );

    fs::set_permissions(&blocked, fs::Permissions::from_mode(0o700)).unwrap();
    worker.shutdown().await.unwrap();
    fixture.runtime.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn offline_purge_removes_the_converted_name_from_the_journal() {
    check_converted_name_removal(true).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn offline_file_removal_releases_the_converted_name_on_the_first_seed() {
    check_converted_name_removal(false).await;
}

async fn check_converted_name_removal(purge: bool) {
    let fixture = Fixture::open().await;
    let ctx = context(&fixture.scope);
    let old = fixture.create("before", 41).await;
    let worker = fixture.start().await;
    ready(&mut worker.status(), |_| {
        disk_id(&fixture.root.join("before.md")).is_some()
    })
    .await;
    let request = local_conversion_request(&fixture, &old).await;
    let successor = request.input.new_note.clone();
    let result = worker.mint_and_purge(request).await.unwrap();
    assert_eq!(result.publication, ConversionPublication::Complete);
    worker.shutdown().await.unwrap();
    let binding = fixture.store.vault_binding(&ctx).await.unwrap().unwrap();
    let record = fixture
        .roots
        .data_root()
        .root()
        .join(format!("vault-notes-{}", binding.scope.space_id))
        .join(binding.generation.to_hex())
        .join(format!(
            "{}.conversion-name",
            blake3::hash(successor.as_str().as_bytes()).to_hex()
        ));
    assert!(record.exists());
    if purge {
        fixture
            .store
            .delete_note(
                ctx.clone(),
                Mutation {
                    identity: identity(&fixture.scope, 43),
                    preconditions: Preconditions {
                        revision: Some(result.committed.value.new_note.revision),
                        ..Default::default()
                    },
                    input: DeleteNote {
                        note: successor,
                        disposition: DeleteDisposition::Purge,
                    },
                },
            )
            .await
            .unwrap();
    } else {
        fs::remove_file(fixture.root.join("before.md")).unwrap();
    }
    let worker = fixture.start().await;
    ready(&mut worker.status(), |_| true).await;
    assert!(!fixture.root.join("before.md").exists());
    assert!(!record.exists());
    worker.shutdown().await.unwrap();
    fixture.runtime.shutdown().await.unwrap();
}

#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn returning_historical_conversion_revision_delivers_newer_head_on_first_seed() {
    use notarium_core::ports::{ExternalObservation, ExternalObservationResult, ObservedContent};
    use notarium_vault::filesystem::VaultDir;

    const ARMOR: &str = include_str!("../../../notarium-syntax/tests/fixtures/age-v1.asc");
    let fixture = Fixture::open().await;
    let ctx = context(&fixture.scope);
    let note_a = fixture.create("secret", 211).await;
    let target = Path::new("secret.md");
    let file = fixture.root.join(target);

    let worker = fixture.start().await;
    ready(&mut worker.status(), |_| {
        disk_id(&file) == Some(note_a.clone())
    })
    .await;
    worker.shutdown().await.unwrap();

    let binding = fixture.store.vault_binding(&ctx).await.unwrap().unwrap();
    let vault = fixture.roots.vault().unwrap();
    let s0 = vault.read(target, 8192).unwrap().unwrap();
    let base_a = fixture
        .store
        .read_vault_note(&ctx, &note_a)
        .await
        .unwrap()
        .unwrap();

    let note_b = NoteId::from_bytes([212; 16]);
    let encrypted =
        |title| format!("---\nclass: encrypted-note\n---\n# {title}\n\n```age\n{ARMOR}```\n");
    let cipher_b1 = encrypted("B1");
    let mint_b1 = fixture
        .store
        .mint_and_purge(
            ctx.clone(),
            Mutation {
                identity: identity(&fixture.scope, 212),
                preconditions: Preconditions {
                    revision: Some(base_a.note.revision.clone()),
                    ..Default::default()
                },
                input: MintAndPurge {
                    old_note: note_a.clone(),
                    expected_revision: base_a.note.revision,
                    new_note: note_b.clone(),
                    new_slug: None,
                    encrypted_carrier: cipher_b1.clone(),
                },
            },
        )
        .await
        .unwrap();

    let cipher_b2 = encrypted("B2 latest");
    let digest = |body: &str| ContentDigest::from_bytes(*blake3::hash(body.as_bytes()).as_bytes());
    let ExternalObservationResult::Committed(rev_b2) = fixture
        .store
        .accept_external_observation(
            ctx.clone(),
            Mutation {
                identity: identity(&fixture.scope, 213),
                preconditions: Preconditions::default(),
                input: ExternalObservation {
                    note: note_b.clone(),
                    observed_digest: digest(&cipher_b2),
                    base_revision: mint_b1.value.new_note.revision.clone(),
                    disk_identity: ContentDigest::from_bytes([213; 32]),
                    content: ObservedContent::Carrier(cipher_b2.clone()),
                },
            },
        )
        .await
        .unwrap()
    else {
        panic!("expected B2 commit");
    };

    // Simulate B1 applied on disk with plaintext A in its slot before a crash.
    let op_b1 = ContentDigest::from_bytes([0x61; 32]);
    let slot_b1 = VaultDir::operation_slot(target, &op_b1.to_hex()).unwrap();
    let slot_b1_path = fixture.root.join(&slot_b1);
    fs::rename(&file, &slot_b1_path).unwrap();
    let bytes_b1 = carrier::materialize(&cipher_b1, DocClass::EncryptedNote, &note_b).unwrap();
    fs::write(&file, &bytes_b1).unwrap();
    let s_b1 = vault.read(target, 8192).unwrap().unwrap();

    let journal_dir = fixture
        .roots
        .data_root()
        .root()
        .join(format!("vault-notes-{}", binding.scope.space_id))
        .join(binding.generation.to_hex());
    fs::create_dir_all(&journal_dir).unwrap();
    let intent_b1 = serde_json::json!({
        "scope": binding.scope,
        "generation": binding.generation,
        "id": op_b1,
        "target": target,
        "disposing": false,
        "action": { "Publish": {
            "desired": { "ancestors": [],
                "note": note_b,
                "revision": mint_b1.value.new_note.revision,
                "carrier_digest": digest(&cipher_b1),
                "disk_digest": s_b1.stamp.digest, "conversion_path": null },
            "purpose": "Conversion",
            "expected": s0.stamp,
            "staged": s_b1.stamp,
            "retire": null,
            "abandoned": false,
        }}
    });
    fs::write(
        journal_dir.join(format!("{}.intent", op_b1.to_hex())),
        serde_json::to_vec(&intent_b1).unwrap(),
    )
    .unwrap();

    // Move B1 aside so the first restart plans B2 against the same note_b ID.
    let saved = file.with_extension("bak");
    fs::rename(&file, &saved).unwrap();
    let worker = fixture.start().await;
    let blocked = ready(&mut worker.status(), |_| true).await;
    assert!(!blocked.conflicts.is_empty(), "{blocked:?}");
    worker.shutdown().await.unwrap();

    // Restore historical revision B1 on disk while plan B2 is already in the journal.
    fs::rename(&saved, &file).unwrap();
    let worker = fixture.start().await;
    let state = ready(&mut worker.status(), |_| true).await;
    let expected_b2 = carrier::materialize(&cipher_b2, DocClass::EncryptedNote, &note_b).unwrap();
    assert_eq!(
        fs::read_to_string(&file).unwrap(),
        expected_b2,
        "first seed must deliver B2 instead of stopping at historical B1: {state:?}"
    );
    assert!(state.conflicts.is_empty(), "{state:?}");
    assert!(!slot_b1_path.exists());
    assert!(
        fixture
            .store
            .vault_handoffs_page(&ctx, &binding, None, 256)
            .await
            .unwrap()
            .is_empty()
    );
    let obs = fixture
        .store
        .vault_observation_for(&ctx, &binding, &note_b)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(obs.revision, rev_b2.value.revision);
    let remaining_intents: Vec<_> = fs::read_dir(&journal_dir)
        .unwrap()
        .filter_map(Result::ok)
        .filter(|entry| entry.path().extension().is_some_and(|ext| ext == "intent"))
        .collect();
    assert!(remaining_intents.is_empty(), "{remaining_intents:?}");

    worker.shutdown().await.unwrap();
    fixture.runtime.shutdown().await.unwrap();
}

#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn returned_displaced_copy_restores_address_on_readable_target() {
    use notarium_vault::filesystem::VaultDir;

    let fixture = Fixture::open().await;
    let ctx = context(&fixture.scope);
    let note = fixture.create("live", 214).await;
    let target = Path::new("live.md");
    let file = fixture.root.join(target);

    let worker = fixture.start().await;
    ready(&mut worker.status(), |_| {
        disk_id(&file) == Some(note.clone())
    })
    .await;
    worker.shutdown().await.unwrap();

    let binding = fixture.store.vault_binding(&ctx).await.unwrap().unwrap();
    let vault = fixture.roots.vault().unwrap();
    let old_stamp = vault.read(target, 8192).unwrap().unwrap().stamp;
    let current = fixture
        .store
        .read_vault_note(&ctx, &note)
        .await
        .unwrap()
        .unwrap();

    // Seed an active Note replacement intent whose slot holds a displaced editor copy
    // while live.md itself stays readable with a third version.
    let op = ContentDigest::from_bytes([0x62; 32]);
    let slot = VaultDir::operation_slot(target, &op.to_hex()).unwrap();
    let slot_path = fixture.root.join(&slot);
    let staged_bytes = carrier::materialize(&current.carrier, current.class, &note).unwrap();
    let staged = vault.stage(target, &slot, staged_bytes.as_bytes()).unwrap();
    fs::write(&slot_path, "# Displaced third version\n").unwrap();
    fs::write(&file, "# Readable edited live target\n").unwrap();

    let journal_dir = fixture
        .roots
        .data_root()
        .root()
        .join(format!("vault-notes-{}", binding.scope.space_id))
        .join(binding.generation.to_hex());
    fs::create_dir_all(&journal_dir).unwrap();
    let intent = serde_json::json!({
        "scope": binding.scope,
        "generation": binding.generation,
        "id": op,
        "target": target,
        "disposing": false,
        "action": { "Publish": {
            "desired": { "ancestors": [],
                "note": note,
                "revision": current.note.revision,
                "carrier_digest": current.carrier_digest,
                "disk_digest": staged.digest, "conversion_path": null },
            "purpose": "Note",
            "expected": old_stamp,
            "staged": staged,
            "retire": null,
            "abandoned": false,
        }}
    });
    fs::write(
        journal_dir.join(format!("{}.intent", op.to_hex())),
        serde_json::to_vec(&intent).unwrap(),
    )
    .unwrap();

    // 1. Displaced copy present on readable target -> conflict carries slot path.
    let worker = fixture.start().await;
    let first = ready(&mut worker.status(), |_| true).await;
    let issue = first
        .conflicts
        .iter()
        .find(|issue| issue.path == "live.md")
        .expect("expected live.md conflict");
    assert_eq!(
        issue.preserved_path.as_deref(),
        Some(slot.as_path()),
        "{first:?}"
    );
    worker.shutdown().await.unwrap();

    // 2. Displaced copy moves aside -> slot address is revoked, conflict stays blocking.
    let parked = fixture.root.join("displaced.bak");
    fs::rename(&slot_path, &parked).unwrap();
    let worker = fixture.start().await;
    let revoked = ready(&mut worker.status(), |_| true).await;
    let issue = revoked
        .conflicts
        .iter()
        .find(|issue| issue.path == "live.md")
        .expect("conflict must remain blocking");
    assert_eq!(issue.preserved_path, None, "{revoked:?}");
    worker.shutdown().await.unwrap();

    // 3. Displaced copy returns while live.md is still readable -> address is restored.
    fs::rename(&parked, &slot_path).unwrap();
    let worker = fixture.start().await;
    let restored = ready(&mut worker.status(), |_| true).await;
    let issue = restored
        .conflicts
        .iter()
        .find(|issue| issue.path == "live.md")
        .expect("conflict must remain blocking");
    assert_eq!(
        issue.preserved_path.as_deref(),
        Some(slot.as_path()),
        "returned displaced copy address must be restored on readable target: {restored:?}"
    );
    worker.shutdown().await.unwrap();
    fixture.runtime.shutdown().await.unwrap();
}

#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn missing_withdraw_slot_revokes_only_its_own_address_and_keeps_block() {
    use notarium_vault::filesystem::VaultDir;

    let fixture = Fixture::open().await;
    let ctx = context(&fixture.scope);
    let note = fixture.create("retire", 215).await;
    let target = Path::new("retire.md");
    let file = fixture.root.join(target);

    let worker = fixture.start().await;
    ready(&mut worker.status(), |_| {
        disk_id(&file) == Some(note.clone())
    })
    .await;
    worker.shutdown().await.unwrap();

    let binding = fixture.store.vault_binding(&ctx).await.unwrap().unwrap();
    let vault = fixture.roots.vault().unwrap();
    let old_stamp = vault.read(target, 8192).unwrap().unwrap().stamp;

    // Trash the note offline so recover_withdrawal attempts withdrawal, while
    // retire.md has changed bytes and its withdraw slot holds a foreign copy.
    let current = fixture
        .store
        .read_vault_note(&ctx, &note)
        .await
        .unwrap()
        .unwrap();
    fixture
        .store
        .delete_note(
            ctx.clone(),
            Mutation {
                identity: identity(&fixture.scope, 216),
                preconditions: Preconditions {
                    revision: Some(current.note.revision),
                    ..Default::default()
                },
                input: DeleteNote {
                    note: note.clone(),
                    disposition: DeleteDisposition::Trash,
                },
            },
        )
        .await
        .unwrap();
    fs::write(&file, "# User changed retired file\n").unwrap();

    let op = ContentDigest::from_bytes([0x63; 32]);
    let w_slot = VaultDir::operation_slot(target, &op.to_hex()).unwrap();
    let w_slot_path = fixture.root.join(&w_slot);
    fs::write(&w_slot_path, "# Foreign withdraw slot contents\n").unwrap();

    let journal_dir = fixture
        .roots
        .data_root()
        .root()
        .join(format!("vault-notes-{}", binding.scope.space_id))
        .join(binding.generation.to_hex());
    fs::create_dir_all(&journal_dir).unwrap();
    let withdraw = serde_json::json!({
        "scope": binding.scope,
        "generation": binding.generation,
        "id": op,
        "target": target,
        "disposing": false,
        "action": { "Withdraw": {
            "expected": old_stamp,
            "owner": { "Note": note },
        }}
    });
    fs::write(
        journal_dir.join(format!("{}.intent", op.to_hex())),
        serde_json::to_vec(&withdraw).unwrap(),
    )
    .unwrap();

    // 1. With withdraw slot present -> conflict records w_slot.
    let worker = fixture.start().await;
    let first = ready(&mut worker.status(), |_| true).await;
    let issue = first
        .conflicts
        .iter()
        .find(|issue| issue.path == "retire.md")
        .expect("expected retire.md conflict");
    assert_eq!(issue.reason, ConflictReason::ChangedWhilePublishing);
    assert_eq!(
        issue.preserved_path.as_deref(),
        Some(w_slot.as_path()),
        "{first:?}"
    );
    worker.shutdown().await.unwrap();

    // 2. Remove w_slot -> address is revoked without lifting the blocking conflict.
    fs::remove_file(&w_slot_path).unwrap();
    let worker = fixture.start().await;
    let revoked = ready(&mut worker.status(), |_| true).await;
    let issue = revoked
        .conflicts
        .iter()
        .find(|issue| issue.path == "retire.md")
        .expect("blocking conflict must remain after withdraw slot vanishes");
    assert_eq!(issue.reason, ConflictReason::ChangedWhilePublishing);
    assert_eq!(issue.preserved_path, None, "{revoked:?}");
    assert!(
        fs::read_to_string(&file).unwrap().contains("User changed"),
        "changed user bytes must stay untouched"
    );
    worker.shutdown().await.unwrap();

    // 3. A different preserved_path on retire.md must not be erased by this Withdraw.
    let foreign = PathBuf::from("retire.conflict-foreign.md");
    let conflict_file =
        journal_dir.join(format!("{}.conflict", blake3::hash(b"retire.md").to_hex()));
    let other_conflict = serde_json::json!({
        "path": "retire.md",
        "reason": "ChangedWhilePublishing",
        "preserved_path": foreign,
    });
    fs::write(&conflict_file, serde_json::to_vec(&other_conflict).unwrap()).unwrap();
    let worker = fixture.start().await;
    let preserved = ready(&mut worker.status(), |_| true).await;
    let issue = preserved
        .conflicts
        .iter()
        .find(|issue| issue.path == "retire.md")
        .expect("conflict must remain");
    assert_eq!(
        issue.preserved_path.as_deref(),
        Some(foreign.as_path()),
        "missing Withdraw slot must not erase another preserved address: {preserved:?}"
    );
    worker.shutdown().await.unwrap();
    fixture.runtime.shutdown().await.unwrap();
}

#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn no_replace_staged_intent_updates_and_revokes_slot_address_across_recovery() {
    use notarium_vault::filesystem::VaultDir;
    use std::os::unix::fs::DirBuilderExt;

    let fixture = Fixture::open().await;
    let ctx = context(&fixture.scope);
    let note = fixture.create("fresh", 217).await;
    let target = Path::new("fresh.md");
    let file = fixture.root.join(target);

    // Initialize binding then unbind fresh.md to seed a no-replace staged intent.
    let worker = fixture.start().await;
    ready(&mut worker.status(), |_| {
        disk_id(&file) == Some(note.clone())
    })
    .await;
    worker.shutdown().await.unwrap();

    let binding = fixture.store.vault_binding(&ctx).await.unwrap().unwrap();
    let current = fixture
        .store
        .read_vault_note(&ctx, &note)
        .await
        .unwrap()
        .unwrap();
    let obs = fixture
        .store
        .vault_observation_for(&ctx, &binding, &note)
        .await
        .unwrap()
        .unwrap();
    fixture
        .store
        .remove_vault_observation(ctx.clone(), &binding, obs)
        .await
        .unwrap();

    // Replace target with an external colliding file and stage a no-replace intent
    // whose slot holds displaced bytes.
    fs::write(&file, "# External colliding fresh file\n").unwrap();
    let vault = fixture.roots.vault().unwrap();
    let op = ContentDigest::from_bytes([0x64; 32]);
    let slot = VaultDir::operation_slot(target, &op.to_hex()).unwrap();
    let slot_path = fixture.root.join(&slot);
    let staged_bytes = carrier::materialize(&current.carrier, current.class, &note).unwrap();
    let staged = vault.stage(target, &slot, staged_bytes.as_bytes()).unwrap();
    fs::write(&slot_path, "# Modified stage bytes\n").unwrap();

    let journal_dir = fixture
        .roots
        .data_root()
        .root()
        .join(format!("vault-notes-{}", binding.scope.space_id))
        .join(binding.generation.to_hex());
    fs::create_dir_all(&journal_dir).unwrap();
    let intent = serde_json::json!({
        "scope": binding.scope,
        "generation": binding.generation,
        "id": op,
        "target": target,
        "disposing": false,
        "action": { "Publish": {
            "desired": { "ancestors": [],
                "note": note,
                "revision": current.note.revision,
                "carrier_digest": current.carrier_digest,
                "disk_digest": staged.digest, "conversion_path": null },
            "purpose": "Note",
            "expected": null,
            "staged": staged,
            "retire": null,
            "abandoned": false,
        }}
    });
    fs::write(
        journal_dir.join(format!("{}.intent", op.to_hex())),
        serde_json::to_vec(&intent).unwrap(),
    )
    .unwrap();
    let conflict_file =
        journal_dir.join(format!("{}.conflict", blake3::hash(b"fresh.md").to_hex()));
    let initial_conflict = serde_json::json!({
        "path": "fresh.md",
        "reason": "ChangedWhilePublishing",
        "preserved_path": slot,
    });
    fs::write(
        &conflict_file,
        serde_json::to_vec(&initial_conflict).unwrap(),
    )
    .unwrap();

    // 1. Move slot into private recovery -> preserved_path must update to private path.
    let recovery_dir = fixture.roots.data_root().root().join("vault-recovery");
    fs::DirBuilder::new()
        .mode(0o700)
        .create(&recovery_dir)
        .unwrap();
    let parked = recovery_dir.join(slot.file_name().unwrap());
    fs::rename(&slot_path, &parked).unwrap();

    let worker = fixture.start().await;
    let state = ready(&mut worker.status(), |_| true).await;
    let issue = state
        .conflicts
        .iter()
        .find(|issue| issue.path == "fresh.md")
        .expect("blocking conflict must remain");
    assert_eq!(
        issue.preserved_path.as_deref(),
        Some(parked.as_path()),
        "no-replace staged intent must update preserved_path to parked recovery: {state:?}"
    );
    worker.shutdown().await.unwrap();

    // 2. Remove parked slot -> preserved_path must be revoked to None while keeping block.
    let saved = fixture._temp.0.path().join("no-replace-saved.md");
    fs::rename(&parked, &saved).unwrap();
    let worker = fixture.start().await;
    let state = ready(&mut worker.status(), |_| true).await;
    let issue = state
        .conflicts
        .iter()
        .find(|issue| issue.path == "fresh.md")
        .expect("blocking conflict must remain after slot vanishes");
    assert_eq!(
        issue.preserved_path, None,
        "missing no-replace slot must be revoked from preserved_path: {state:?}"
    );
    worker.shutdown().await.unwrap();

    // 3. Return displaced copy to shared slot -> preserved_path must be restored.
    fs::rename(&saved, &slot_path).unwrap();
    let worker = fixture.start().await;
    let state = ready(&mut worker.status(), |_| true).await;
    let issue = state
        .conflicts
        .iter()
        .find(|issue| issue.path == "fresh.md")
        .expect("blocking conflict must remain");
    assert_eq!(
        issue.preserved_path.as_deref(),
        Some(slot.as_path()),
        "returning displaced copy must restore preserved_path on no-replace staged intent: {state:?}"
    );
    worker.shutdown().await.unwrap();

    // 4. Restore the exact staged bytes in-place (preserving inode) while the
    //    conflict is UnresolvedPublication and move the colliding target aside:
    //    StageStatus::Unapplied must clear the sole intent's slot conflict and publish.
    fs::write(&slot_path, staged_bytes.as_bytes()).unwrap();
    fs::remove_file(&file).unwrap();
    let worker = fixture.start().await;
    let published = ready(&mut worker.status(), |_| {
        disk_id(&file) == Some(note.clone())
    })
    .await;
    assert!(
        published.conflicts.is_empty(),
        "restoring intact stage on sole no-replace intent must clear conflict and publish: {published:?}"
    );
    worker.shutdown().await.unwrap();
    fixture.runtime.shutdown().await.unwrap();
}

#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn finishing_sibling_intent_revokes_its_retired_slot_from_target_conflict() {
    use notarium_vault::filesystem::VaultDir;

    let fixture = Fixture::open().await;
    let ctx = context(&fixture.scope);
    let note = fixture.create("shared", 218).await;
    let target = Path::new("shared.md");
    let file = fixture.root.join(target);

    let worker = fixture.start().await;
    ready(&mut worker.status(), |_| {
        disk_id(&file) == Some(note.clone())
    })
    .await;
    worker.shutdown().await.unwrap();

    let binding = fixture.store.vault_binding(&ctx).await.unwrap().unwrap();
    let vault = fixture.roots.vault().unwrap();
    let old_stamp = vault.read(target, 8192).unwrap().unwrap().stamp;
    let current = fixture
        .store
        .read_vault_note(&ctx, &note)
        .await
        .unwrap()
        .unwrap();

    // Seed two sibling intents at shared.md:
    // - intent_b1: unstamped partial stage whose slot_b1 is already gone, and whose
    //   slot_b1 is currently recorded in shared.md's blocking conflict;
    // - intent_b2: active staged replacement whose target changed and slot_b2 vanished,
    //   so intent_b2 remains in the journal after intent_b1 retires via finish_intent.
    let op_b1 = ContentDigest::from_bytes([0x65; 32]);
    let op_b2 = ContentDigest::from_bytes([0x66; 32]);
    let slot_b1 = VaultDir::operation_slot(target, &op_b1.to_hex()).unwrap();
    let slot_b2 = VaultDir::operation_slot(target, &op_b2.to_hex()).unwrap();
    let staged_bytes = carrier::materialize(&current.carrier, current.class, &note).unwrap();
    let staged_b2 = vault
        .stage(target, &slot_b2, staged_bytes.as_bytes())
        .unwrap();
    fs::remove_file(fixture.root.join(&slot_b2)).unwrap();
    fs::write(&file, "# User edited shared target\n").unwrap();

    let journal_dir = fixture
        .roots
        .data_root()
        .root()
        .join(format!("vault-notes-{}", binding.scope.space_id))
        .join(binding.generation.to_hex());
    fs::create_dir_all(&journal_dir).unwrap();

    let intent_b1 = serde_json::json!({
        "scope": binding.scope,
        "generation": binding.generation,
        "id": op_b1,
        "target": target,
        "disposing": false,
        "action": { "Publish": {
            "desired": { "ancestors": [],
                "note": note,
                "revision": current.note.revision,
                "carrier_digest": current.carrier_digest,
                "disk_digest": staged_b2.digest, "conversion_path": null },
            "purpose": "Note",
            "expected": null,
            "staged": null,
            "retire": null,
            "abandoned": false,
        }}
    });
    let intent_b2 = serde_json::json!({
        "scope": binding.scope,
        "generation": binding.generation,
        "id": op_b2,
        "target": target,
        "disposing": false,
        "action": { "Publish": {
            "desired": { "ancestors": [],
                "note": note,
                "revision": current.note.revision,
                "carrier_digest": current.carrier_digest,
                "disk_digest": staged_b2.digest, "conversion_path": null },
            "purpose": "Note",
            "expected": old_stamp,
            "staged": staged_b2,
            "retire": null,
            "abandoned": false,
        }}
    });
    let conflict = serde_json::json!({
        "path": "shared.md",
        "reason": "ChangedWhilePublishing",
        "preserved_path": slot_b1,
    });
    fs::write(
        journal_dir.join(format!("{}.intent", op_b1.to_hex())),
        serde_json::to_vec(&intent_b1).unwrap(),
    )
    .unwrap();
    fs::write(
        journal_dir.join(format!("{}.intent", op_b2.to_hex())),
        serde_json::to_vec(&intent_b2).unwrap(),
    )
    .unwrap();
    fs::write(
        journal_dir.join(format!("{}.conflict", blake3::hash(b"shared.md").to_hex())),
        serde_json::to_vec(&conflict).unwrap(),
    )
    .unwrap();

    let worker = fixture.start().await;
    let state = ready(&mut worker.status(), |_| true).await;
    assert!(
        !journal_dir
            .join(format!("{}.intent", op_b1.to_hex()))
            .exists(),
        "empty partial-stage sibling intent_b1 must retire"
    );
    assert!(
        journal_dir
            .join(format!("{}.intent", op_b2.to_hex()))
            .exists(),
        "active sibling intent_b2 must remain durable"
    );
    let issue = state
        .conflicts
        .iter()
        .find(|issue| issue.path == "shared.md")
        .expect("blocking conflict must remain for sibling intent_b2");
    assert_eq!(
        issue.preserved_path, None,
        "retiring intent_b1 must revoke its stale slot_b1 address from target conflict: {state:?}"
    );
    worker.shutdown().await.unwrap();
    fixture.runtime.shutdown().await.unwrap();
}

#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unapplied_no_replace_stage_preserves_sibling_intent_blocking_conflict() {
    use notarium_vault::filesystem::VaultDir;

    let fixture = Fixture::open().await;
    let ctx = context(&fixture.scope);
    let note_1 = fixture.create("sibling-a", 219).await;
    let note_2 = fixture.create("sibling-b", 220).await;
    let target = Path::new("sibling-a.md");
    let file = fixture.root.join(target);

    let worker = fixture.start().await;
    ready(&mut worker.status(), |_| {
        disk_id(&file) == Some(note_1.clone())
    })
    .await;
    worker.shutdown().await.unwrap();

    let binding = fixture.store.vault_binding(&ctx).await.unwrap().unwrap();
    let obs_1 = fixture
        .store
        .vault_observation_for(&ctx, &binding, &note_1)
        .await
        .unwrap()
        .unwrap();
    fixture
        .store
        .remove_vault_observation(ctx.clone(), &binding, obs_1)
        .await
        .unwrap();
    if let Some(obs_2) = fixture
        .store
        .vault_observation_for(&ctx, &binding, &note_2)
        .await
        .unwrap()
    {
        fixture
            .store
            .remove_vault_observation(ctx.clone(), &binding, obs_2)
            .await
            .unwrap();
    }
    let _ = fs::remove_file(fixture.root.join("sibling-b.md"));
    // Keep note_2 unpublished so seed does not cancel its ConflictCopy intent.
    fs::create_dir(fixture.root.join("sibling-b.md")).unwrap();
    let cur_1 = fixture
        .store
        .read_vault_note(&ctx, &note_1)
        .await
        .unwrap()
        .unwrap();
    let cur_2 = fixture
        .store
        .read_vault_note(&ctx, &note_2)
        .await
        .unwrap()
        .unwrap();

    fs::write(&file, "# Colliding sibling file\n").unwrap();
    let vault = fixture.roots.vault().unwrap();

    // op_2 < op_1 so recovery visits intent_2 (missing slot_2) before intent_1 (intact stage_1).
    let op_2 = ContentDigest::from_bytes([0x67; 32]);
    let op_1 = ContentDigest::from_bytes([0x68; 32]);
    let slot_2 = VaultDir::operation_slot(target, &op_2.to_hex()).unwrap();
    let slot_1 = VaultDir::operation_slot(target, &op_1.to_hex()).unwrap();
    let bytes_1 = carrier::materialize(&cur_1.carrier, cur_1.class, &note_1).unwrap();
    let bytes_2 = carrier::materialize(&cur_2.carrier, cur_2.class, &note_2).unwrap();
    let staged_1 = vault.stage(target, &slot_1, bytes_1.as_bytes()).unwrap();
    let staged_2 = vault.stage(target, &slot_2, bytes_2.as_bytes()).unwrap();
    fs::remove_file(fixture.root.join(&slot_2)).unwrap();

    let journal_dir = fixture
        .roots
        .data_root()
        .root()
        .join(format!("vault-notes-{}", binding.scope.space_id))
        .join(binding.generation.to_hex());
    fs::create_dir_all(&journal_dir).unwrap();
    let intent_2 = serde_json::json!({
        "scope": binding.scope,
        "generation": binding.generation,
        "id": op_2,
        "target": target,
        "disposing": false,
        "action": { "Publish": {
            "desired": { "ancestors": [],
                "note": note_2,
                "revision": cur_2.note.revision,
                "carrier_digest": cur_2.carrier_digest,
                "disk_digest": staged_2.digest, "conversion_path": null },
            "purpose": "ConflictCopy",
            "expected": null,
            "staged": staged_2,
            "retire": null,
            "abandoned": false,
        }}
    });
    let intent_1 = serde_json::json!({
        "scope": binding.scope,
        "generation": binding.generation,
        "id": op_1,
        "target": target,
        "disposing": false,
        "action": { "Publish": {
            "desired": { "ancestors": [],
                "note": note_1,
                "revision": cur_1.note.revision,
                "carrier_digest": cur_1.carrier_digest,
                "disk_digest": staged_1.digest, "conversion_path": null },
            "purpose": "Note",
            "expected": null,
            "staged": staged_1,
            "retire": null,
            "abandoned": false,
        }}
    });
    let conflict = serde_json::json!({
        "path": "sibling-a.md",
        "reason": "ChangedWhilePublishing",
        "preserved_path": slot_1,
    });
    fs::write(
        journal_dir.join(format!("{}.intent", op_2.to_hex())),
        serde_json::to_vec(&intent_2).unwrap(),
    )
    .unwrap();
    fs::write(
        journal_dir.join(format!("{}.intent", op_1.to_hex())),
        serde_json::to_vec(&intent_1).unwrap(),
    )
    .unwrap();
    fs::write(
        journal_dir.join(format!(
            "{}.conflict",
            blake3::hash(b"sibling-a.md").to_hex()
        )),
        serde_json::to_vec(&conflict).unwrap(),
    )
    .unwrap();

    let worker = fixture.start().await;
    let state = ready(&mut worker.status(), |_| true).await;
    let issue = state
        .conflicts
        .iter()
        .find(|issue| issue.path == "sibling-a.md")
        .expect(
            "StageStatus::Unapplied on intent_1 must not wipe sibling intent_2's blocking conflict",
        );
    assert_eq!(issue.reason, ConflictReason::ChangedWhilePublishing);
    assert_eq!(
        issue.preserved_path, None,
        "Unapplied stage must revoke its own stale slot_1 address while keeping the sibling block: {state:?}"
    );
    worker.shutdown().await.unwrap();
    fixture.runtime.shutdown().await.unwrap();
}

#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn claimed_purged_identity_preserves_slot_and_reason_with_active_intent() {
    use notarium_vault::filesystem::VaultDir;

    let fixture = Fixture::open().await;
    let ctx = context(&fixture.scope);
    let note = fixture.create("fenced", 221).await;
    let target = Path::new("fenced.md");
    let file = fixture.root.join(target);

    let worker = fixture.start().await;
    ready(&mut worker.status(), |_| {
        disk_id(&file) == Some(note.clone())
    })
    .await;
    worker.shutdown().await.unwrap();

    let binding = fixture.store.vault_binding(&ctx).await.unwrap().unwrap();
    let current = fixture
        .store
        .read_vault_note(&ctx, &note)
        .await
        .unwrap()
        .unwrap();
    let obs = fixture
        .store
        .vault_observation_for(&ctx, &binding, &note)
        .await
        .unwrap()
        .unwrap();
    fixture
        .store
        .remove_vault_observation(ctx.clone(), &binding, obs)
        .await
        .unwrap();

    let vault = fixture.roots.vault().unwrap();
    let op = ContentDigest::from_bytes([0x69; 32]);
    let slot = VaultDir::operation_slot(target, &op.to_hex()).unwrap();
    let slot_path = fixture.root.join(&slot);
    let staged_bytes = carrier::materialize(&current.carrier, current.class, &note).unwrap();
    let staged = vault.stage(target, &slot, staged_bytes.as_bytes()).unwrap();
    fs::write(&slot_path, "# Displaced copy under quarantined conflict\n").unwrap();
    fs::write(&file, "# Quarantined file\n").unwrap();

    let journal_dir = fixture
        .roots
        .data_root()
        .root()
        .join(format!("vault-notes-{}", binding.scope.space_id))
        .join(binding.generation.to_hex());
    fs::create_dir_all(&journal_dir).unwrap();
    let intent = serde_json::json!({
        "scope": binding.scope,
        "generation": binding.generation,
        "id": op,
        "target": target,
        "disposing": false,
        "action": { "Publish": {
            "desired": { "ancestors": [],
                "note": note,
                "revision": current.note.revision,
                "carrier_digest": current.carrier_digest,
                "disk_digest": staged.digest, "conversion_path": null },
            "purpose": "Note",
            "expected": null,
            "staged": staged,
            "retire": null,
            "abandoned": false,
        }}
    });
    let conflict = serde_json::json!({
        "path": "fenced.md",
        "reason": "ClaimedPurgedIdentity",
        "preserved_path": null,
    });
    fs::write(
        journal_dir.join(format!("{}.intent", op.to_hex())),
        serde_json::to_vec(&intent).unwrap(),
    )
    .unwrap();
    fs::write(
        journal_dir.join(format!("{}.conflict", blake3::hash(b"fenced.md").to_hex())),
        serde_json::to_vec(&conflict).unwrap(),
    )
    .unwrap();

    // 1. Recovery attaches slot to ClaimedPurgedIdentity without losing reason.
    //    Removing fenced.md while slot + intent exist must NOT clear the conflict or drop slot.
    fs::remove_file(&file).unwrap();
    let worker = fixture.start().await;
    let state = ready(&mut worker.status(), |_| true).await;
    let issue = state
        .conflicts
        .iter()
        .find(|issue| issue.path == "fenced.md")
        .expect(
            "ClaimedPurgedIdentity with active intent/slot must not be cleared on missing target",
        );
    assert_eq!(issue.reason, ConflictReason::ClaimedPurgedIdentity);
    assert_eq!(
        issue.preserved_path.as_deref(),
        Some(slot.as_path()),
        "{state:?}"
    );
    worker.shutdown().await.unwrap();

    // 2. Removing the slot revokes preserved_path to None while preserving ClaimedPurgedIdentity.
    fs::write(&file, "# Quarantined file\n").unwrap();
    fs::remove_file(&slot_path).unwrap();
    let worker = fixture.start().await;
    let state = ready(&mut worker.status(), |_| true).await;
    let issue = state
        .conflicts
        .iter()
        .find(|issue| issue.path == "fenced.md")
        .expect("ClaimedPurgedIdentity must remain after slot vanishes");
    assert_eq!(
        issue.reason,
        ConflictReason::ClaimedPurgedIdentity,
        "revoke_missing_slot must preserve ClaimedPurgedIdentity: {state:?}"
    );
    assert_eq!(issue.preserved_path, None, "{state:?}");
    worker.shutdown().await.unwrap();
    fixture.runtime.shutdown().await.unwrap();
}

#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn abandoned_intent_on_quarantined_path_preserves_quarantine_and_blocks_waiting_note() {
    use notarium_vault::filesystem::VaultDir;

    let fixture = Fixture::open().await;
    let ctx = context(&fixture.scope);
    let note_a = fixture.create("shared", 240).await;
    let target = Path::new("shared.md");
    let file = fixture.root.join(target);

    let worker = fixture.start().await;
    ready(&mut worker.status(), |_| {
        disk_id(&file) == Some(note_a.clone())
    })
    .await;
    worker.shutdown().await.unwrap();

    let binding = fixture.store.vault_binding(&ctx).await.unwrap().unwrap();
    let obs = fixture
        .store
        .vault_observation_for(&ctx, &binding, &note_a)
        .await
        .unwrap()
        .unwrap();
    fixture
        .store
        .remove_vault_observation(ctx.clone(), &binding, obs)
        .await
        .unwrap();
    let old_head = fixture
        .store
        .read_vault_note(&ctx, &note_a)
        .await
        .unwrap()
        .unwrap();
    // Move note_a to another slug and create note_b competing for "shared.md".
    fixture
        .store
        .rename_note(
            ctx.clone(),
            Mutation {
                identity: identity(&fixture.scope, 241),
                preconditions: Preconditions::default(),
                input: notarium_core::ports::RenameNote {
                    plan: None,
                    note: note_a.clone(),
                    slug: "moved-a".into(),
                    title: None,
                },
            },
        )
        .await
        .unwrap();
    let note_b = fixture.create("shared", 242).await;

    // Seed a quarantined file at shared.md together with an unapplied superseded intent
    // for note_a whose slot is no longer present.
    let quarantined_body = "# Quarantined plaintext that must stay protected\n";
    fs::write(&file, quarantined_body).unwrap();
    let op = ContentDigest::from_bytes([0x7a; 32]);
    let slot = VaultDir::operation_slot(target, &op.to_hex()).unwrap();
    let journal_dir = fixture
        .roots
        .data_root()
        .root()
        .join(format!("vault-notes-{}", binding.scope.space_id))
        .join(binding.generation.to_hex());
    fs::create_dir_all(&journal_dir).unwrap();
    let intent = serde_json::json!({
        "scope": binding.scope,
        "generation": binding.generation,
        "id": op,
        "target": target,
        "disposing": false,
        "action": { "Publish": {
            "desired": { "ancestors": [],
                "note": note_a,
                "revision": old_head.note.revision,
                "carrier_digest": old_head.carrier_digest,
                "disk_digest": ContentDigest::from_bytes([0x7b; 32]), "conversion_path": null },
            "purpose": "Note",
            "expected": null,
            "staged": null,
            "retire": null,
            "abandoned": false,
        }}
    });
    let conflict = serde_json::json!({
        "path": "shared.md",
        "reason": "ClaimedPurgedIdentity",
        "preserved_path": slot,
    });
    let intent_file = journal_dir.join(format!("{}.intent", op.to_hex()));
    fs::write(&intent_file, serde_json::to_vec(&intent).unwrap()).unwrap();
    fs::write(
        journal_dir.join(format!("{}.conflict", blake3::hash(b"shared.md").to_hex())),
        serde_json::to_vec(&conflict).unwrap(),
    )
    .unwrap();

    let worker = fixture.start().await;
    let state = ready(&mut worker.status(), |_| true).await;
    assert!(
        !intent_file.exists(),
        "superseded unapplied intent for moved note_a must be abandoned"
    );
    let issue = state
        .conflicts
        .iter()
        .find(|issue| issue.path == "shared.md")
        .expect("ClaimedPurgedIdentity must survive abandoning an unapplied intent");
    assert_eq!(issue.reason, ConflictReason::ClaimedPurgedIdentity);
    assert_eq!(
        issue.preserved_path, None,
        "abandoning intent must revoke its own stale slot while preserving quarantine: {state:?}"
    );
    assert_eq!(
        fs::read_to_string(&file).unwrap(),
        quarantined_body,
        "competing note_b must not overwrite the quarantined file"
    );
    assert_ne!(
        disk_id(&file),
        Some(note_b),
        "note_b must remain blocked from publishing onto quarantined shared.md"
    );
    worker.shutdown().await.unwrap();
    fixture.runtime.shutdown().await.unwrap();
}
