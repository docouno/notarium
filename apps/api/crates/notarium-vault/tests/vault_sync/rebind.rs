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
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rebind_preserves_the_source_of_a_confirmed_move_after_conversion() {
    rebind_confirmed_move(false).await;
}

#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rebind_preserves_the_move_source_when_only_the_withdrawal_survives() {
    rebind_confirmed_move(true).await;
}

#[cfg(target_os = "linux")]
async fn rebind_confirmed_move(withdrawal: bool) {
    let fixture = Fixture::open().await;
    let old = fixture.create("inbox", 41).await;
    let worker = fixture.start().await;
    ready(&mut worker.status(), |_| true).await;
    let through = fixture.rename(&old, "after", 43).await;
    ready(&mut worker.status(), |state| state.cursor == through).await;
    worker.shutdown().await.unwrap();

    // Reconstruct the crash cut after SQL recorded the destination but
    // before the source was withdrawn. Only the child survives the second cut.
    let ctx = context(&fixture.scope);
    let binding = fixture.store.vault_binding(&ctx).await.unwrap().unwrap();
    let observed = fixture
        .store
        .vault_observation_for(&ctx, &binding, &old)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(observed.path.relative, "after.md");
    let vault = fixture.roots.vault().unwrap();
    let target = Path::new("after.md");
    let source = Path::new("inbox.md");
    let installed = vault.read(target, 8192).unwrap().unwrap();
    let inbox = fixture.root.join(source);
    fs::write(&inbox, &installed.bytes).unwrap();
    let previous = vault.read(source, 8192).unwrap().unwrap().stamp;
    assert_ne!(previous.identity, installed.stamp.identity);
    let (path, action) = if withdrawal {
        let action =
            serde_json::json!({"Withdraw": {"expected": previous, "owner": {"Note": old}}});
        (source, action)
    } else {
        let action = serde_json::json!({"Publish": {
            "desired": { "ancestors": [], "note": old, "revision": observed.revision,
                "carrier_digest": observed.carrier_digest, "disk_digest": installed.stamp.digest, "conversion_path": null },
            "purpose": "Note", "expected": null, "staged": installed.stamp,
            "retire": [source, previous], "abandoned": false,
        }});
        (target, action)
    };
    let id = ContentDigest::from_bytes([115; 32]);
    let record = fixture
        .roots
        .data_root()
        .root()
        .join(format!("vault-notes-{}", binding.scope.space_id))
        .join(binding.generation.to_hex())
        .join(format!("{}.intent", id.to_hex()));
    let intent = serde_json::json!({
        "scope": binding.scope, "generation": binding.generation, "id": id, "target": path,
        "disposing": false,
        "action": action,
    });
    fs::write(&record, serde_json::to_vec(&intent).unwrap()).unwrap();

    // Another client converts the note while the vault is still offline.
    let request = local_conversion_request(&fixture, &old).await;
    let committed = fixture.store.mint_and_purge(ctx, request).await.unwrap();
    check_rebound_draft(fixture, &inbox, &record, committed.receipt.seq()).await;
}

#[cfg(target_os = "linux")]
async fn rebind_conversion_move(withdrawal: bool) {
    use notarium_vault::filesystem::{Publication, PublishMode};
    let fixture = Fixture::open().await;
    let old = fixture.create("inbox", 41).await;
    let worker = fixture.start().await;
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
    let committed = fixture
        .store
        .mint_and_purge(ctx.clone(), request)
        .await
        .unwrap();
    if withdrawal {
        let mut intent: serde_json::Value =
            serde_json::from_slice(&fs::read(&record).unwrap()).unwrap();
        intent["action"] =
            serde_json::json!({"Withdraw": { "expected": published, "owner": { "Note": old } }});
        fs::write(&record, serde_json::to_vec(&intent).unwrap()).unwrap();
    }

    check_rebound_draft(fixture, &after, &record, committed.receipt.seq()).await;
}

#[cfg(target_os = "linux")]
async fn check_rebound_draft(mut fixture: Fixture, stale: &Path, record: &Path, cutoff: SpaceSeq) {
    // Crash before a capture record exists. An open editor saved new bytes
    // on that same inode without its header and moved it to another name.
    let draft = fixture.root.join("draft.md");
    fs::write(stale, "# Saved from an old window\n").unwrap();
    fs::rename(stale, &draft).unwrap();
    let ctx = context(&fixture.scope);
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
    .await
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
    let worker = fixture.start().await;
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
            store
                .vault_handoffs_page(&original, &old, None, 256)
                .await
                .unwrap()
                .len(),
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
    .await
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
    let worker = match live {
        Some(worker) => worker,
        None => fixture.start().await,
    };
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

#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn receipt_after_rebind_does_not_certify_an_unpublished_conversion() {
    replay_after_rebind(false).await;
}

#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn receipt_after_rebind_still_reports_retained_plaintext() {
    replay_after_rebind(true).await;
}

#[cfg(target_os = "linux")]
async fn replay_after_rebind(publish: bool) {
    let fixture = Fixture::open().await;
    let old = fixture.create("before", 41).await;
    let source = fixture.root.join("before.md");
    let worker = fixture.start().await;
    ready(&mut worker.status(), |_| {
        disk_id(&source).as_ref() == Some(&old)
    })
    .await;
    let request = local_conversion_request(&fixture, &old).await;
    let editor = fs::OpenOptions::new().write(true).open(&source).unwrap();
    let (committed, retained, expected) = if publish {
        let result = worker.mint_and_purge(request.clone()).await.unwrap();
        assert_eq!(result.publication, ConversionPublication::CleanupPending);
        let state = ready(&mut worker.status(), |s| !s.conflicts.is_empty()).await;
        let capture = state
            .conflicts
            .into_iter()
            .find_map(|issue| issue.preserved_path)
            .unwrap();
        worker.shutdown().await.unwrap();
        (
            result.committed,
            capture,
            ConversionPublication::CleanupPending,
        )
    } else {
        worker.shutdown().await.unwrap();
        let committed = fixture
            .store
            .mint_and_purge(context(&fixture.scope), request.clone())
            .await
            .unwrap();
        (committed, source, ConversionPublication::Pending)
    };
    let other = fixture.base.join("other");
    fs::create_dir(&other).unwrap();
    let roots = ValidatedRoots::open(fixture.roots.data_root(), Some(&other)).unwrap();
    let worker = VaultSupervisor::start(
        Arc::new(roots),
        fixture.store.clone(),
        VaultConfig {
            context: context(&fixture.scope),
            owned_abilities: vec![],
            live_collaboration: None,
            replace_binding: true,
        },
    )
    .await
    .unwrap();
    ready(&mut worker.status(), |_| {
        disk_id(&other.join("new-slug.md")).as_ref() == Some(&request.input.new_note)
    })
    .await;
    let replay = worker.mint_and_purge(request).await.unwrap();
    assert_eq!(replay.committed.receipt.seq(), committed.receipt.seq());
    assert!(
        fs::read_to_string(retained)
            .unwrap()
            .contains("Initial words.")
    );
    assert_eq!(replay.publication, expected);
    drop(editor);
    worker.shutdown().await.unwrap();
    fixture.runtime.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn malformed_saved_vault_json_fails_before_replacing_active_binding() {
    let fixture = Fixture::open().await;
    let worker = fixture.start().await;
    worker.shutdown().await.unwrap();

    let original_binding = fixture
        .store
        .vault_binding(&context(&fixture.scope))
        .await
        .unwrap()
        .expect("initial vault binding must exist");

    // Corrupt `vault-selection.json` with an unknown field rejected by strict serde.
    let selection_path = fixture
        .roots
        .data_root()
        .root()
        .join("vault-selection.json");
    let mut selection_json: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&selection_path).unwrap()).unwrap();
    selection_json
        .as_object_mut()
        .unwrap()
        .insert("unexpected".into(), serde_json::json!(true));
    let saved_bad = serde_json::to_string(&selection_json).unwrap();
    fs::write(&selection_path, saved_bad).unwrap();

    // Attempt to rebind to a second vault directory with `replace_binding: true`.
    let other = fixture.base.join("other-malformed");
    fs::create_dir(&other).unwrap();
    let other_roots = ValidatedRoots::open(fixture.roots.data_root(), Some(&other)).unwrap();
    let err = VaultSupervisor::start(
        Arc::new(other_roots),
        fixture.store.clone(),
        VaultConfig {
            context: context(&fixture.scope),
            owned_abilities: vec![],
            live_collaboration: None,
            replace_binding: true,
        },
    )
    .await
    .err()
    .expect("malformed vault-selection.json must fail startup before bind_vault");
    assert!(
        matches!(
            err,
            notarium_vault::sync::VaultError::Filesystem(ref io)
                if io.kind() == std::io::ErrorKind::InvalidData
        ),
        "expected VaultError::Filesystem(InvalidData), got {err:?}"
    );

    // Active SQL binding generation must remain untouched so original vault A can still start
    // once the malformed selection file is repaired.
    let after_binding = fixture
        .store
        .vault_binding(&context(&fixture.scope))
        .await
        .unwrap()
        .expect("original vault binding must remain active");
    assert_eq!(after_binding.generation, original_binding.generation);
    assert_eq!(after_binding.root_identity, original_binding.root_identity);

    selection_json.as_object_mut().unwrap().remove("unexpected");
    fs::write(
        &selection_path,
        serde_json::to_string(&selection_json).unwrap(),
    )
    .unwrap();
    let restarted = fixture.start().await;
    restarted.shutdown().await.unwrap();
    fixture.runtime.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn corrupt_prior_intent_fails_before_replacing_active_binding() {
    let fixture = Fixture::open().await;
    let worker = fixture.start().await;
    worker.shutdown().await.unwrap();

    let original_binding = fixture
        .store
        .vault_binding(&context(&fixture.scope))
        .await
        .unwrap()
        .expect("initial vault binding must exist");

    // Inject a corrupt `.intent` with mismatched ancestor depth into generation A's journal dir.
    let gen_dir = fixture
        .roots
        .data_root()
        .root()
        .join(format!("vault-notes-{}", fixture.scope.space_id))
        .join(original_binding.generation.to_hex());
    let bad_id = ContentDigest::from_bytes([0xAB; 16].repeat(2).try_into().unwrap());
    let bad_intent = serde_json::json!({
        "scope": fixture.scope,
        "generation": original_binding.generation,
        "id": bad_id,
        "target": "Notes/a.md",
        "action": {
            "Publish": {
                "desired": {
                    "note": NoteId::from_bytes([0x42; 16]),
                    "revision": notarium_core::ids::RevisionId::from_bytes([0x43; 16]),
                    "ancestors": [],
                    "carrier_digest": ContentDigest::from_bytes([0x44; 32]),
                    "disk_digest": ContentDigest::from_bytes([0x45; 32]),
                    "conversion_path": null
                },
                "purpose": "Note",
                "expected": null,
                "staged": null,
                "retire": null,
                "abandoned": false
            }
        },
        "disposing": false
    });
    let intent_path = gen_dir.join(format!("{}.intent", bad_id.to_hex()));
    fs::write(&intent_path, serde_json::to_vec(&bad_intent).unwrap()).unwrap();

    let other = fixture.base.join("other-corrupt-prior");
    fs::create_dir(&other).unwrap();
    let other_roots = ValidatedRoots::open(fixture.roots.data_root(), Some(&other)).unwrap();
    let err = VaultSupervisor::start(
        Arc::new(other_roots),
        fixture.store.clone(),
        VaultConfig {
            context: context(&fixture.scope),
            owned_abilities: vec![],
            live_collaboration: None,
            replace_binding: true,
        },
    )
    .await
    .err()
    .expect("corrupt prior-generation intent must fail startup before bind_vault");
    assert!(
        matches!(
            err,
            notarium_vault::sync::VaultError::Journal(ref io)
                if io.kind() == std::io::ErrorKind::InvalidData
                    && io.to_string().contains("vault ancestor depth mismatch")
        ),
        "expected VaultError::Journal(InvalidData: vault ancestor depth mismatch), got {err:?}"
    );

    let after_binding = fixture
        .store
        .vault_binding(&context(&fixture.scope))
        .await
        .unwrap()
        .expect("original vault binding must remain active");
    assert_eq!(after_binding.generation, original_binding.generation);
    assert_eq!(after_binding.root_identity, original_binding.root_identity);

    fs::remove_file(&intent_path).unwrap();
    let restarted = fixture.start().await;
    restarted.shutdown().await.unwrap();
    fixture.runtime.shutdown().await.unwrap();
}

#[cfg(unix)]
#[test]
fn non_utf8_vault_root_path_rejected_by_selection_json() {
    use notarium_vault::sync::SavedVault;
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt;
    use std::path::PathBuf;

    let scope = HistoryScope {
        space_id: SpaceId::from_bytes([0x11; 16]),
        incarnation: HistoryIncarnation::from_bytes([0x22; 16]),
    };
    let root_identity = ContentDigest::from_bytes([0x33; 32]);
    let valid = SavedVault {
        scope: scope.clone(),
        root: PathBuf::from("/tmp/valid-utf8-vault"),
        root_identity,
        selection_generation: 1,
    };
    let encoded = serde_json::to_vec(&valid).expect("valid UTF-8 SavedVault must serialize");
    assert_eq!(
        serde_json::from_slice::<SavedVault>(&encoded).unwrap(),
        valid
    );

    let invalid = SavedVault {
        scope,
        root: PathBuf::from(OsStr::from_bytes(b"/tmp/vault-non-utf8-\xff")),
        root_identity,
        selection_generation: 1,
    };
    assert!(
        serde_json::to_vec(&invalid).is_err(),
        "SavedVault serialization must reject non-UTF-8 vault paths before bind_vault"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stray_vault_tmp_dir_in_private_root_fails_before_replacing_active_binding() {
    let fixture = Fixture::open().await;
    let worker = fixture.start().await;
    worker.shutdown().await.unwrap();

    let original_binding = fixture
        .store
        .vault_binding(&context(&fixture.scope))
        .await
        .unwrap()
        .expect("initial vault binding must exist");

    let replacement = fixture.base.join("replacement-vault-tmp-dir");
    fs::create_dir(&replacement).unwrap();
    let stray_dir = fixture
        .roots
        .data_root()
        .root()
        .join(format!(".vault-{}.tmp", "aa".repeat(32)));
    fs::create_dir(&stray_dir).unwrap();

    let roots = ValidatedRoots::open(fixture.roots.data_root(), Some(&replacement)).unwrap();
    let err = VaultSupervisor::start(
        Arc::new(roots),
        fixture.store.clone(),
        VaultConfig {
            context: context(&fixture.scope),
            owned_abilities: vec![],
            live_collaboration: None,
            replace_binding: true,
        },
    )
    .await
    .err()
    .expect("stray .vault-<hex>.tmp directory must fail before bind_vault");
    assert!(
        matches!(err, notarium_vault::sync::VaultError::Journal(_)),
        "expected VaultError::Journal, got {err:?}"
    );

    let after_binding = fixture
        .store
        .vault_binding(&context(&fixture.scope))
        .await
        .unwrap()
        .expect("original vault binding must remain active after pre-bind cleanup failure");
    assert_eq!(after_binding.generation, original_binding.generation);
    assert_eq!(after_binding.root_identity, original_binding.root_identity);

    fs::remove_dir(&stray_dir).unwrap();
    let restarted = fixture.start().await;
    restarted.shutdown().await.unwrap();
    fixture.runtime.shutdown().await.unwrap();
}

#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn non_utf8_vault_path_fails_before_replacing_active_binding() {
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt;

    let fixture = Fixture::open().await;
    let worker = fixture.start().await;
    worker.shutdown().await.unwrap();

    let original_binding = fixture
        .store
        .vault_binding(&context(&fixture.scope))
        .await
        .unwrap()
        .expect("initial vault binding must exist");

    let non_utf8 = fixture.base.join(OsStr::from_bytes(b"vault-non-utf8-\xff"));
    fs::create_dir(&non_utf8).unwrap();
    let other_roots = ValidatedRoots::open(fixture.roots.data_root(), Some(&non_utf8)).unwrap();
    let err = VaultSupervisor::start(
        Arc::new(other_roots),
        fixture.store.clone(),
        VaultConfig {
            context: context(&fixture.scope),
            owned_abilities: vec![],
            live_collaboration: None,
            replace_binding: true,
        },
    )
    .await
    .err()
    .expect("non-UTF-8 vault root path must fail JSON selection precheck before bind_vault");
    assert!(
        matches!(
            err,
            notarium_vault::sync::VaultError::Journal(ref io)
                if io.kind() == std::io::ErrorKind::InvalidData
                    && io.to_string().contains("UTF-8")
        ),
        "expected VaultError::Journal(InvalidData: UTF-8), got {err:?}"
    );

    let after_binding = fixture
        .store
        .vault_binding(&context(&fixture.scope))
        .await
        .unwrap()
        .expect("original vault binding must remain active");
    assert_eq!(after_binding.generation, original_binding.generation);
    assert_eq!(after_binding.root_identity, original_binding.root_identity);

    let restarted = fixture.start().await;
    restarted.shutdown().await.unwrap();
    fixture.runtime.shutdown().await.unwrap();
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pre_commit_generation_dir_mode_change_fails_before_replacing_active_binding() {
    use notarium_canonical::writer::ActiveSqlPauseGate;
    use std::os::unix::fs::PermissionsExt;

    let fixture = Fixture::open().await;
    let worker = fixture.start().await;
    worker.shutdown().await.unwrap();

    let original_binding = fixture
        .store
        .vault_binding(&context(&fixture.scope))
        .await
        .unwrap()
        .expect("initial vault binding must exist");
    let notes_space_dir = fixture
        .roots
        .data_root()
        .root()
        .join(format!("vault-notes-{}", fixture.scope.space_id));
    let before_gens: std::collections::BTreeSet<String> = fs::read_dir(&notes_space_dir)
        .unwrap()
        .filter_map(|e| e.ok())
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();

    let other = fixture.base.join("other-precommit-chmod");
    fs::create_dir(&other).unwrap();
    let other_roots =
        Arc::new(ValidatedRoots::open(fixture.roots.data_root(), Some(&other)).unwrap());

    let (entered, waiting) = tokio::sync::oneshot::channel();
    let (release, resume) = tokio::sync::oneshot::channel();
    *fixture
        .store
        .writer_faults()
        .unwrap()
        .active_sql_pause_once
        .lock()
        .unwrap() = Some(ActiveSqlPauseGate {
        entered,
        release: resume,
    });

    struct ActiveLease;
    impl notarium_core::ports::RevocationLease for ActiveLease {
        fn check(&self) -> Result<(), notarium_core::error::PortError> {
            Ok(())
        }
    }

    let rebind_handle = tokio::spawn({
        let store = fixture.store.clone();
        let scope = fixture.scope.clone();
        async move {
            let base_ctx = context(&scope);
            let auth = notarium_core::auth::EngineAuthContext::for_human(
                notarium_core::auth::VerifiedHuman::attest(
                    principal(),
                    notarium_core::ids::GrantId::from_bytes([15; 16]),
                    std::collections::BTreeMap::from([(
                        scope.space_id.clone(),
                        notarium_core::auth::SpaceGrant {
                            role: notarium_core::auth::SpaceRole::Owner,
                            read_classes: notarium_core::classes::DocClass::all(),
                            write_classes: notarium_core::classes::DocClass::all(),
                            project_root: None,
                        },
                    )]),
                    false,
                )
                .with_credential(notarium_core::auth::AuthenticatedCredential::TrustedNone),
            );
            let cred_ctx = notarium_core::ports::SpaceContext::new(
                auth.clone(),
                scope.clone(),
                base_ctx.budget.clone(),
            )
            .unwrap();
            let account = notarium_core::ports::AccountContext::new(auth, base_ctx.budget);
            let guard = notarium_core::ports::AuthorityGuard::new(
                notarium_core::ports::Cancellation::default(),
                None,
                Arc::new(ActiveLease),
            );
            let guarded_ctx = cred_ctx.with_canonical_effect(&account, guard).unwrap();
            VaultSupervisor::start(
                other_roots,
                store,
                VaultConfig {
                    context: guarded_ctx,
                    owned_abilities: vec![],
                    live_collaboration: None,
                    replace_binding: true,
                },
            )
            .await
        }
    });

    tokio::time::timeout(std::time::Duration::from_secs(5), waiting)
        .await
        .unwrap()
        .unwrap();

    // Locate the newly prepared generation directory and widen its mode to 0755
    // while bind_vault is paused before COMMIT.
    let new_gen_dir = fs::read_dir(&notes_space_dir)
        .unwrap()
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .find(|p| {
            let name = p.file_name().unwrap().to_string_lossy().into_owned();
            !before_gens.contains(&name)
        })
        .expect("new prepared generation dir must exist before bind_vault commits");
    fs::set_permissions(&new_gen_dir, fs::Permissions::from_mode(0o755)).unwrap();
    release.send(()).unwrap();

    let err = rebind_handle
        .await
        .unwrap()
        .err()
        .expect("widening prepared generation dir mode before commit must fail bind_vault");
    assert!(
        matches!(err, notarium_vault::sync::VaultError::Canonical(_)),
        "expected pre-commit Canonical failure, got {err:?}"
    );

    // Active SQL binding must remain on original generation A!
    let after_binding = fixture
        .store
        .vault_binding(&context(&fixture.scope))
        .await
        .unwrap()
        .expect("original vault binding must remain active after pre-commit failure");
    assert_eq!(after_binding.generation, original_binding.generation);
    assert_eq!(after_binding.root_identity, original_binding.root_identity);

    // Both notes and materials generation directories prepared for the aborted
    // rebind must have been cleaned up automatically (even after chmod 0755).
    assert!(
        !new_gen_dir.exists(),
        "aborted notes generation dir must be removed by cleanup_empty without manual cleanup"
    );
    let new_gen_name = new_gen_dir.file_name().unwrap().to_owned();
    let materials_gen_dir = fixture
        .roots
        .data_root()
        .root()
        .join(format!("vault-materials-{}", fixture.scope.space_id))
        .join(&new_gen_name);
    assert!(
        !materials_gen_dir.exists(),
        "aborted materials generation dir must be removed by cleanup_empty"
    );
    let restarted = fixture.start().await;
    restarted.shutdown().await.unwrap();
    fixture.runtime.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn dropped_bind_response_recovers_seamlessly_and_persists_selection() {
    use std::sync::atomic::Ordering;

    let fixture = Fixture::open().await;
    let worker = fixture.start().await;
    worker.shutdown().await.unwrap();

    let original_binding = fixture
        .store
        .vault_binding(&context(&fixture.scope))
        .await
        .unwrap()
        .expect("initial vault binding must exist");

    let other = fixture.base.join("other-dropped-ack");
    fs::create_dir(&other).unwrap();
    let other_roots =
        Arc::new(ValidatedRoots::open(fixture.roots.data_root(), Some(&other)).unwrap());

    fixture
        .store
        .writer_faults()
        .unwrap()
        .drop_auxiliary_commit_response_once
        .store(true, Ordering::SeqCst);

    let rebound = VaultSupervisor::start(
        Arc::clone(&other_roots),
        fixture.store.clone(),
        VaultConfig {
            context: context(&fixture.scope),
            owned_abilities: vec![],
            live_collaboration: None,
            replace_binding: true,
        },
    )
    .await
    .expect("rebind must recover seamlessly when bind_vault commits before response is dropped");
    rebound.shutdown().await.unwrap();

    let active_binding = fixture
        .store
        .vault_binding(&context(&fixture.scope))
        .await
        .unwrap()
        .expect("rebound binding must be active in SQL");
    assert_ne!(active_binding.generation, original_binding.generation);

    let saved = notarium_vault::sync::saved_vault(&other_roots)
        .unwrap()
        .expect("vault-selection.json must be updated to the rebound vault");
    assert_eq!(saved.root, other);
    assert_eq!(saved.root_identity, active_binding.root_identity);
    let pending_name = format!(
        "vault-selection-pending-{}.json",
        blake3::hash(fixture.scope.space_id.as_str().as_bytes()).to_hex()
    );
    assert!(
        !fixture
            .roots
            .data_root()
            .root()
            .join(&pending_name)
            .exists(),
        "pending rebind intent must be removed after selection commit"
    );
    fixture.runtime.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reconcile_saved_vault_heals_first_bind_and_deleted_prior_root_crash() {
    let fixture = Fixture::open().await;
    let ctx = context(&fixture.scope);
    let selection_path = fixture
        .roots
        .data_root()
        .root()
        .join("vault-selection.json");
    let pending_path = fixture.roots.data_root().root().join(format!(
        "vault-selection-pending-{}.json",
        blake3::hash(fixture.scope.space_id.as_str().as_bytes()).to_hex()
    ));

    // 1. First-bind crash: SQL committed binding A and per-Space pending file
    //    was written, but process died before vault-selection.json was persisted.
    let worker = fixture.start().await;
    worker.shutdown().await.unwrap();
    let binding_a = fixture
        .store
        .vault_binding(&ctx)
        .await
        .unwrap()
        .expect("initial binding A must exist");
    let saved_a = notarium_vault::sync::saved_vault(&fixture.roots)
        .unwrap()
        .expect("initial saved selection A must exist");
    fs::write(
        &pending_path,
        serde_json::to_vec(&serde_json::json!({
            "generation": binding_a.generation,
            "selection": saved_a,
        }))
        .unwrap(),
    )
    .unwrap();
    fs::remove_file(&selection_path).unwrap();

    // Host opens private root WITHOUT a vault directory and reconciles first.
    let no_vault_roots = ValidatedRoots::open(fixture.roots.data_root(), None).unwrap();
    let healed_first =
        notarium_vault::sync::reconcile_saved_vault(&no_vault_roots, &fixture.store, &ctx)
            .await
            .expect("first-bind crash reconciliation must succeed without vault_dir")
            .expect("first-bind crash must recover saved selection A");
    assert_eq!(healed_first, saved_a);
    assert!(selection_path.exists());
    assert!(!pending_path.exists());

    // 2. Rebind A -> B crash where old directory A was subsequently deleted:
    //    SQL committed B, vault-selection.json still points to deleted A, and
    //    vault-selection-pending.json holds B.
    let dir_b = fixture.base.join("reconcile-vault-b");
    fs::create_dir(&dir_b).unwrap();
    let roots_b = Arc::new(ValidatedRoots::open(fixture.roots.data_root(), Some(&dir_b)).unwrap());
    let worker_b = VaultSupervisor::start(
        Arc::clone(&roots_b),
        fixture.store.clone(),
        VaultConfig {
            context: ctx.clone(),
            owned_abilities: vec![],
            live_collaboration: None,
            replace_binding: true,
        },
    )
    .await
    .unwrap();
    worker_b.shutdown().await.unwrap();
    let binding_b = fixture
        .store
        .vault_binding(&ctx)
        .await
        .unwrap()
        .expect("rebound binding B must exist");
    let saved_b = notarium_vault::sync::saved_vault(&roots_b)
        .unwrap()
        .expect("saved selection B must exist");
    assert_eq!(saved_b.root, dir_b);

    // Simulate crash state: vault-selection.json still points to A, pending points to B,
    // and old vault directory A is deleted from disk.
    fs::write(&selection_path, serde_json::to_vec(&saved_a).unwrap()).unwrap();
    fs::write(
        &pending_path,
        serde_json::to_vec(&serde_json::json!({
            "generation": binding_b.generation,
            "selection": saved_b,
        }))
        .unwrap(),
    )
    .unwrap();
    fs::remove_dir_all(&fixture.root).unwrap();

    // Opening ValidatedRoots with deleted A would fail NotFound; host instead opens
    // ValidatedRoots(data, None) and reconciles directly to B.
    let no_vault_roots = ValidatedRoots::open(fixture.roots.data_root(), None).unwrap();
    let healed_rebind =
        notarium_vault::sync::reconcile_saved_vault(&no_vault_roots, &fixture.store, &ctx)
            .await
            .expect("rebind crash reconciliation must succeed even when prior dir A is deleted")
            .expect("rebind crash must recover saved selection B");
    assert_eq!(healed_rebind, saved_b);
    assert!(!pending_path.exists());
    assert_eq!(
        notarium_vault::sync::saved_vault(&no_vault_roots).unwrap(),
        Some(saved_b.clone())
    );

    // 2b. A pending file whose embedded `selection.scope.space_id` does not
    //     match the requested Space must fail closed with `InvalidData`.
    let foreign_space_id = SpaceId::from_bytes([0xdc; 16]);
    let mut wrong_space_sel = saved_b.clone();
    wrong_space_sel.scope.space_id = foreign_space_id;
    fs::write(
        &pending_path,
        serde_json::to_vec(&serde_json::json!({
            "generation": binding_b.generation,
            "selection": wrong_space_sel,
        }))
        .unwrap(),
    )
    .unwrap();
    let mismatch_err =
        notarium_vault::sync::reconcile_saved_vault(&no_vault_roots, &fixture.store, &ctx)
            .await
            .expect_err("pending selection with mismatched space_id must fail closed");
    assert!(
        matches!(
            mismatch_err,
            notarium_vault::sync::VaultError::Journal(ref io_err) if io_err.kind() == std::io::ErrorKind::InvalidData
        ),
        "expected InvalidData on mismatched space_id in pending selection, got {mismatch_err:?}"
    );
    fs::remove_file(&pending_path).unwrap();

    // 3. Per-Space pending isolation under a REAL rebind: create a second real
    //    Space S2, place a pending file for S1, then perform a real
    //    `replace_binding: true` rebind on S2 (which writes and removes S2's
    //    own hashed pending file) and verify S1's pending file survives intact.
    let space2_rec = fixture
        .store
        .create_space(notarium_canonical::CreateSpaceSpec {
            space_id: SpaceId::from_bytes([0xdd; 16]),
            incarnation: HistoryIncarnation::from_bytes([0xde; 16]),
            root_folder_id: FolderId::from_bytes([0xdf; 16]),
            slug: "second-rebind-space".into(),
            kind: notarium_core::auth::SpaceKind::Personal,
            owner: principal(),
            active_epoch: LeaseEpoch::new(1).unwrap(),
            initial_last_seq: SpaceSeq::ZERO,
            created_at: None,
        })
        .await
        .unwrap();
    let ctx_s2 = context(&space2_rec.scope);
    let dir_s2_a = fixture.base.join("reconcile-s2-a");
    let dir_s2_b = fixture.base.join("reconcile-s2-b");
    fs::create_dir(&dir_s2_a).unwrap();
    fs::create_dir(&dir_s2_b).unwrap();
    let roots_s2_a =
        Arc::new(ValidatedRoots::open(fixture.roots.data_root(), Some(&dir_s2_a)).unwrap());
    let w_s2_a = VaultSupervisor::start(
        roots_s2_a,
        fixture.store.clone(),
        VaultConfig {
            context: ctx_s2.clone(),
            owned_abilities: vec![],
            live_collaboration: None,
            replace_binding: false,
        },
    )
    .await
    .expect("initial bind of Space S2 must succeed");
    w_s2_a.shutdown().await.unwrap();

    let s1_pending_sentinel = serde_json::to_vec(&serde_json::json!({
        "generation": binding_b.generation,
        "selection": saved_b,
    }))
    .unwrap();
    fs::write(&pending_path, &s1_pending_sentinel).unwrap();

    let roots_s2_b =
        Arc::new(ValidatedRoots::open(fixture.roots.data_root(), Some(&dir_s2_b)).unwrap());
    let w_s2_b = VaultSupervisor::start(
        roots_s2_b,
        fixture.store.clone(),
        VaultConfig {
            context: ctx_s2.clone(),
            owned_abilities: vec![],
            live_collaboration: None,
            replace_binding: true,
        },
    )
    .await
    .expect("real rebind of Space S2 must succeed");
    w_s2_b.shutdown().await.unwrap();

    let s2_pending_path = fixture.roots.data_root().root().join(format!(
        "vault-selection-pending-{}.json",
        blake3::hash(space2_rec.scope.space_id.as_str().as_bytes()).to_hex()
    ));
    assert!(
        !s2_pending_path.exists(),
        "S2 rebind must remove S2's own hashed pending file"
    );
    assert_eq!(
        fs::read(&pending_path).unwrap(),
        s1_pending_sentinel,
        "real rebind of Space S2 must never clobber or delete Space S1's pending file"
    );
    let saved_s2_b = notarium_vault::sync::saved_vault(&no_vault_roots)
        .unwrap()
        .expect("saved selection S2 B must exist");
    assert_eq!(saved_s2_b.scope, space2_rec.scope);
    assert_eq!(saved_s2_b.root, dir_s2_b);
    assert!(
        saved_s2_b.selection_generation > saved_b.selection_generation,
        "S2 selection generation ({}) must advance past S1 ({})",
        saved_s2_b.selection_generation,
        saved_b.selection_generation
    );

    // Reconciling S1's older committed pending file must delete S1's pending file
    // WITHOUT clobbering S2's newer `vault-selection.json`.
    let after_stale_reconcile =
        notarium_vault::sync::reconcile_saved_vault(&no_vault_roots, &fixture.store, &ctx)
            .await
            .expect("reconciling older S1 pending file must succeed")
            .expect("saved selection must remain present");
    assert_eq!(after_stale_reconcile, saved_s2_b);
    assert!(!pending_path.exists());

    // Reopening S2 B with no higher pending generation reuses its selection_generation.
    let roots_s2_b_reopen =
        Arc::new(ValidatedRoots::open(fixture.roots.data_root(), Some(&dir_s2_b)).unwrap());
    let w_s2_b_reopen = VaultSupervisor::start(
        roots_s2_b_reopen,
        fixture.store.clone(),
        VaultConfig {
            context: ctx_s2.clone(),
            owned_abilities: vec![],
            live_collaboration: None,
            replace_binding: false,
        },
    )
    .await
    .expect("reopening S2 B must succeed");
    w_s2_b_reopen.shutdown().await.unwrap();
    assert_eq!(
        notarium_vault::sync::saved_vault(&no_vault_roots).unwrap(),
        Some(saved_s2_b.clone())
    );

    // If a higher-generation pending file for S1 exists, reopening S2 B (even while
    // reusing its SQL binding) advances past that pending generation so reconciling S1
    // later cannot roll `vault-selection.json` back to S1.
    let mut higher_s1 = saved_b.clone();
    higher_s1.selection_generation = saved_s2_b.selection_generation + 5;
    fs::write(
        &pending_path,
        serde_json::to_vec(&serde_json::json!({
            "generation": binding_b.generation,
            "selection": higher_s1,
        }))
        .unwrap(),
    )
    .unwrap();
    let roots_s2_b_bump =
        Arc::new(ValidatedRoots::open(fixture.roots.data_root(), Some(&dir_s2_b)).unwrap());
    let w_s2_b_bump = VaultSupervisor::start(
        roots_s2_b_bump,
        fixture.store.clone(),
        VaultConfig {
            context: ctx_s2.clone(),
            owned_abilities: vec![],
            live_collaboration: None,
            replace_binding: false,
        },
    )
    .await
    .expect("reopening S2 B with higher foreign pending gen must succeed");
    w_s2_b_bump.shutdown().await.unwrap();
    let bumped_s2_b = notarium_vault::sync::saved_vault(&no_vault_roots)
        .unwrap()
        .expect("bumped saved selection S2 B must exist");
    assert_eq!(
        bumped_s2_b.selection_generation,
        higher_s1.selection_generation + 1
    );
    let after_reconcile =
        notarium_vault::sync::reconcile_saved_vault(&no_vault_roots, &fixture.store, &ctx)
            .await
            .expect("reconciling superseded S1 pending file must succeed")
            .expect("saved selection must stay at bumped S2 B");
    assert_eq!(after_reconcile, bumped_s2_b);
    assert!(!pending_path.exists());

    // 4. `vault_binding_consistent` must honor mid-wait cancellation AND
    //    deadline expiry while blocked behind an active writer transaction.
    let (tx_entered_tx, tx_entered_rx) = tokio::sync::oneshot::channel::<()>();
    let (tx_release_tx, tx_release_rx) = std::sync::mpsc::channel::<()>();
    let entered_cell = std::sync::Mutex::new(Some(tx_entered_tx));
    let release_cell = std::sync::Mutex::new(tx_release_rx);
    let blocker_store = fixture.store.clone();
    let blocker_ctx = ctx_s2.clone();
    let blocker_binding = fixture
        .store
        .vault_binding(&ctx_s2)
        .await
        .unwrap()
        .expect("S2 binding must exist");
    let blocker = tokio::spawn(async move {
        blocker_store
            .bind_vault(
                blocker_ctx,
                ContentDigest::from_bytes([0xe1; 16].repeat(2).try_into().unwrap()),
                ContentDigest::from_bytes([0xe2; 16].repeat(2).try_into().unwrap()),
                Some(blocker_binding.generation),
                Some(Box::new(move || {
                    if let Some(tx) = entered_cell.lock().unwrap().take() {
                        let _ = tx.send(());
                    }
                    let _ = release_cell.lock().unwrap().recv();
                    Ok(())
                })),
            )
            .await
    });
    tokio::time::timeout(Duration::from_secs(5), tx_entered_rx)
        .await
        .expect("blocker bind_vault must enter write transaction")
        .unwrap();

    // (a) Mid-wait cancellation while blocked on the writer tx lock.
    let mut cancel_ctx = ctx_s2.clone();
    cancel_ctx.budget.cancellation = notarium_core::ports::Cancellation::default();
    let cancel_trigger = cancel_ctx.budget.cancellation.clone();
    let cancel_fut = fixture.store.vault_binding_consistent(&cancel_ctx);
    let (cancel_res, ()) = tokio::join!(cancel_fut, async {
        tokio::time::sleep(Duration::from_millis(40)).await;
        cancel_trigger.cancel();
    });
    let cancel_err = cancel_res
        .expect_err("mid-wait cancellation must interrupt blocked vault_binding_consistent");
    assert!(
        matches!(cancel_err, PortError::Cancelled(_)),
        "expected Cancelled from blocked vault_binding_consistent, got {cancel_err:?}"
    );

    // (b) Deadline expiry while blocked on the writer tx lock.
    let mut short_ctx = ctx_s2.clone();
    short_ctx.budget.cancellation = notarium_core::ports::Cancellation::default();
    short_ctx.budget.remaining = Duration::from_millis(80);
    let deadline_err = fixture
        .store
        .vault_binding_consistent(&short_ctx)
        .await
        .expect_err("short deadline must interrupt blocked vault_binding_consistent");
    assert!(
        matches!(deadline_err, PortError::DeadlineExceeded(_)),
        "expected DeadlineExceeded from blocked vault_binding_consistent, got {deadline_err:?}"
    );

    // Release blocker and confirm subsequent consistent read succeeds.
    tx_release_tx.send(()).unwrap();
    blocker.await.unwrap().unwrap();
    assert!(
        fixture
            .store
            .vault_binding_consistent(&ctx_s2)
            .await
            .unwrap()
            .is_some()
    );
    fixture.runtime.shutdown().await.unwrap();
}
