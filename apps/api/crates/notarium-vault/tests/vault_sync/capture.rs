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
        "action": { "Withdraw": { "expected": original.stamp, "note": disk_id(&fixture.root.join(target)).unwrap() } },
    });
    fs::write(&record, serde_json::to_vec(&intent).unwrap()).unwrap();
    assert!(matches!(
        vault.withdraw(target, &slot, &original.stamp).unwrap(),
        Withdrawal::Captured(_)
    ));
    (record, slot, original.bytes)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn interrupted_withdrawal_after_capture_republishes_the_restored_child() {
    let fixture = Fixture::open().await;
    let note = fixture.create("restored", 106).await;
    let target = Path::new("restored.md");
    let file = fixture.root.join(target);
    let worker = fixture.start();
    let before = ready(&mut worker.status(), |_| {
        disk_id(&file).as_ref() == Some(&note)
    })
    .await;
    worker.shutdown().await.unwrap();

    // The parent was restored while offline. The child's own revision and
    // SQL binding are unchanged, but withdrawal already captured the file.
    let (record, slot, original) = capture_withdrawal(&fixture, target).await;
    let worker = fixture.start();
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
    replay_with_displaced_plaintext(Replay::EditDisplaced).await;
}

enum Replay {
    EditDisplaced,
    PendingNoteIntent,
    Missing,
    EditCiphertext { offline: bool },
    Restore { already_archived: bool },
}

async fn replay_with_displaced_plaintext(scenario: Replay) {
    const ARMOR: &str = include_str!("../../../notarium-syntax/tests/fixtures/age-v1.asc");
    let mut fixture = Fixture::open().await;
    let old = fixture.create("before", 101).await;
    let name = Path::new("before.md");
    let target = fixture.root.join(name);
    let worker = fixture.start();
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
            "target": name, "action": { "Publish": {
                "desired": { "note": old, "revision": original.revision,
                    "carrier_digest": original.carrier_digest, "disk_digest": plaintext.stamp.digest },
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
        let pending = fixture.store.vault_handoffs(&ctx, &binding).await.unwrap();
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].observation.file, original.file);
        let worker = fixture.start();
        let state = ready(&mut worker.status(), |_| true).await;
        assert_eq!(state.cursor, committed.receipt.seq());
        assert!(
            fixture
                .store
                .vault_handoffs(&ctx, &binding)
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
        "action": { "Publish": {
            "desired": { "note": successor, "revision": committed.value.new_note.revision,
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
    if let Replay::EditDisplaced = scenario {
        // A late save reached the previous inode after the exchange.
        let saved = fixture.root.join(&slot);
        fs::write(&saved, "# Late save\n").unwrap();
        for _ in 0..2 {
            let worker = fixture.start();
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
                fixture.start()
            } else {
                fs::remove_file(&target).unwrap();
                let worker = fixture.start();
                let mut status = worker.status();
                let before = ready(&mut status, |_| true).await;
                let replay = worker.mint_and_purge(request.clone()).await.unwrap();
                assert_eq!(replay.publication, ConversionPublication::Pending);
                assert!(record.exists() && fixture.root.join(&slot).exists());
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
        let worker = fixture.start();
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
                .vault_handoffs(&ctx, &binding)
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
    let worker = fixture.start();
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
    let worker = fixture.start();
    ready(&mut worker.status(), |_| archived.exists()).await;
    worker.shutdown().await.unwrap();

    // Both journal entries can survive a crash between archiving the
    // capture and retiring the intent. Clean the returned inode just once.
    fs::write(&record, &encoded).unwrap();
    fs::rename(&moved, fixture.root.join(&slot)).unwrap();
    let worker = fixture.start();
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
    let supervisor = fixture.start();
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
    let worker = fixture.start();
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
    let mut prepared: serde_json::Value =
        serde_json::from_slice(&fs::read(&saved).unwrap()).unwrap();
    let worker = fixture.start();
    let state = ready(&mut worker.status(), |_| true).await;
    assert_eq!(disk_id(&target), Some(new.clone()));
    let replay = worker.mint_and_purge(request.clone()).await.unwrap();
    assert_eq!(state.cursor, replay.committed.receipt.seq());
    assert_eq!(replay.publication, ConversionPublication::Complete);
    worker.shutdown().await.unwrap();
    assert!(!saved.exists());

    // Crash between removal of the temporary ciphertext and journal cleanup.
    prepared["retiring"] = true.into();
    fs::write(&saved, serde_json::to_vec(&prepared).unwrap()).unwrap();
    let worker = fixture.start();
    let settled = ready(&mut worker.status(), |_| true).await;
    assert!(settled.conflicts.is_empty(), "{settled:?}");
    assert_eq!(settled.cursor, state.cursor);
    assert!(!saved.exists());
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
    let worker = fixture.start();
    let before = ready(&mut worker.status(), |_| {
        disk_id(&target).as_ref() == Some(&old)
    })
    .await;
    worker.shutdown().await.unwrap();

    // Crash after the ciphertext stage was recorded, before writer admission.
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
    let operation = ContentDigest::from_bytes([103; 32]);
    let slot = VaultDir::operation_slot(name, &operation.to_hex()).unwrap();
    let cipher = format!("---\nclass: encrypted-note\n---\n```age\n{ARMOR}```\n");
    let staged = vault.stage(name, &slot, cipher.as_bytes()).unwrap();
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
        "hash": command.hash, "operation": operation, "old": old,
        "new": NoteId::from_bytes([102; 16]), "base": original.revision,
        "requested_slug": null, "revision": original.revision, "lease": null,
        "lineage": null, "target": name, "old_file": plaintext.stamp,
        "cipher_digest": staged.digest, "staged": staged, "retiring": false,
    });
    fs::write(&record, serde_json::to_vec(&prepared).unwrap()).unwrap();

    // A changed timestamp invalidates the prepared command. The bound file
    // still has its original identity and bytes.
    fs::File::open(&target)
        .unwrap()
        .set_modified(std::time::UNIX_EPOCH + Duration::from_secs(10_000))
        .unwrap();
    let worker = fixture.start();
    let rejected = ready(&mut worker.status(), |_| true).await;
    worker.shutdown().await.unwrap();
    assert_eq!(rejected.cursor, before.cursor);
    assert_eq!(fs::read(&target).unwrap(), plaintext.bytes);
    assert!(!record.exists() && !fixture.root.join(slot).exists());

    let text = fs::read_to_string(&target).unwrap();
    fs::write(&target, text.replace("Initial words.", "Later edit.")).unwrap();
    let worker = fixture.start();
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
async fn purging_an_unpublished_conversion_releases_the_old_path() {
    const ARMOR: &str = include_str!("../../../notarium-syntax/tests/fixtures/age-v1.asc");
    let fixture = Fixture::open().await;
    let old = fixture.create("before", 101).await;
    let target = fixture.root.join("before.md");
    let worker = fixture.start();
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
    let worker = fixture.start();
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
    let worker = fixture.start();
    let settled = ready(&mut worker.status(), |_| true).await;
    assert!(
        fixture
            .store
            .vault_handoffs(&ctx, &binding)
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
    let worker = fixture.start();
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
        let worker = fixture.start_with_collaboration(Some(gate.clone()));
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
                // Privileged runners may bypass the mode bits.
                fs::set_permissions(&moved, fs::Permissions::from_mode(0o600)).unwrap();
                fixture.runtime.shutdown().await.unwrap();
                return;
            }
        }
    }
    let mut worker = fixture.start();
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
        worker = fixture.start();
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
                .vault_handoffs(&ctx, &binding)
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
    let worker = fixture.start();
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

async fn replay_diverged_replacement(staged: bool) {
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

    for _ in 0..2 {
        let worker = fixture.start();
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
    let worker = fixture.start();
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
        "action": { "Publish": {
            "desired": { "note": note, "revision": committed.value.revision,
                "carrier_digest": carrier_digest, "disk_digest": content_digest(&projected) },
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
    let worker = fixture.start();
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
                "desired": { "note": note, "revision": observed.revision,
                    "carrier_digest": observed.carrier_digest, "disk_digest": installed.stamp.digest },
                "purpose": "Note", "expected": expected, "staged": installed.stamp,
                "retire": original.as_ref().map(|stamp| (source, stamp)), "abandoned": false,
            }});
            fs::write(&parent, record(publish, target, action)).unwrap();
        }
        let action = serde_json::json!({"Withdraw": {"expected": original, "note": note}});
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

        let worker = fixture.start();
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
