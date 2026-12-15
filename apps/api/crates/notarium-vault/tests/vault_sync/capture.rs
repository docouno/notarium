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
        worker.shutdown().await.unwrap();
    }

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
