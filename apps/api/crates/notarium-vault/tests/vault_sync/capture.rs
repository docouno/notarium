#![cfg(target_os = "linux")]

use super::*;
use notarium_vault::{
    ConflictReason,
    filesystem::{Publication, PublishMode, VaultDir},
};

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn replay_keeps_missing_plaintext_pending_across_the_handoff_commit() {
    const ARMOR: &str = include_str!("../../../notarium-syntax/tests/fixtures/age-v1.asc");
    let fixture = Fixture::open().await;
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
    let vault = fixture.roots.vault().unwrap();
    let plaintext = vault.read(name, 8192).unwrap().unwrap();
    let bytes = carrier::materialize(&cipher, DocClass::EncryptedNote, &successor).unwrap();
    let operation = ContentDigest::from_bytes([103; 32]);
    let slot = VaultDir::operation_slot(name, &operation.to_hex()).unwrap();
    let staged = vault.stage(name, &slot, bytes.as_bytes()).unwrap();
    let journal = fixture
        .roots
        .data_root()
        .root()
        .join(format!("vault-notes-{}", binding.generation.to_hex()));
    let record = journal.join(format!("{}.intent", operation.to_hex()));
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
    let moved = fixture.root.join("old.bak");
    fs::rename(fixture.root.join(&slot), &moved).unwrap();

    // Replay once with an outstanding handoff, then from the cut immediately
    // after its SQL commit, before the capture record was written.
    for after_commit in [false, true] {
        if after_commit {
            fs::write(&record, &encoded).unwrap();
            fs::remove_file(&archived).unwrap();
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
    let worker = fixture.start();
    let state = ready(&mut worker.status(), |_| true).await;
    assert_eq!(disk_id(&target), Some(new));
    let replay = worker.mint_and_purge(request).await.unwrap();
    assert_eq!(state.cursor, replay.committed.receipt.seq());
    assert_eq!(replay.publication, ConversionPublication::Complete);
    worker.shutdown().await.unwrap();
    fixture.runtime.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn restart_retires_the_source_of_a_confirmed_rename_once() {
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
        .join(format!("vault-notes-{}", binding.generation.to_hex()));
    let publish = ContentDigest::from_bytes([111; 32]);
    let withdraw = ContentDigest::from_bytes([112; 32]);
    let parent = journal.join(format!("{}.intent", publish.to_hex()));
    let child = journal.join(format!("{}.intent", withdraw.to_hex()));
    let slot = VaultDir::operation_slot(source, &withdraw.to_hex()).unwrap();

    // Crash before retiring the publication, after retiring it, or after
    // moving the source into the withdrawal slot.
    for (parent_pending, moved) in [(true, false), (false, false), (false, true)] {
        fs::write(fixture.root.join(source), &installed.bytes).unwrap();
        let original = vault.read(source, 8192).unwrap().unwrap().stamp;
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
        if parent_pending {
            let action = serde_json::json!({"Publish": {
                "desired": { "note": note, "revision": observed.revision,
                    "carrier_digest": observed.carrier_digest, "disk_digest": installed.stamp.digest },
                "purpose": "Note", "expected": null, "staged": installed.stamp,
                "retire": [source, original], "abandoned": false,
            }});
            fs::write(&parent, record(publish, target, action)).unwrap();
        }
        let action = serde_json::json!({"Withdraw": {"expected": original}});
        fs::write(&child, record(withdraw, source, action)).unwrap();
        if moved {
            assert!(matches!(
                vault.withdraw(source, &slot, &original).unwrap(),
                Withdrawal::Captured(_)
            ));
        }

        let worker = fixture.start();
        let recovered = ready(&mut worker.status(), |_| true).await;
        assert!(recovered.conflicts.is_empty(), "{recovered:?}");
        assert_eq!(recovered.cursor, state.cursor);
        assert!(!parent.exists() && !child.exists());
        assert!(!fixture.root.join(source).exists() && !fixture.root.join(&slot).exists());
        assert_eq!(
            fs::read(fixture.root.join(target)).unwrap(),
            installed.bytes
        );
        worker.shutdown().await.unwrap();
    }
    fixture.runtime.shutdown().await.unwrap();
}
