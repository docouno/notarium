#![forbid(unsafe_code)]

mod support;

use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::Duration,
};

use notarium_canonical::{
    CanonicalConfig, CanonicalRuntime, CanonicalStore, CreateFolderSpec, CreateSpaceSpec,
    OpenCollabSession, RoomCommandSettlement, SqlBackendConfig,
    vault::{VaultBinding, VaultFileStamp, VaultImport, VaultObservation, VaultPath},
    writer::{ActiveSqlPauseGate, PlannedObservationPause, TestPauseGate},
};
use notarium_core::{
    DomainError,
    auth::{
        AuthenticatedCredential, EngineAuthContext, ProposalHumanAccess, SpaceGrant, SpaceKind,
        SpaceRole, VerifiedHuman,
    },
    classes::DocClass,
    error::{CommitEffect, PortError, ValidationReason},
    ids::{
        ChatThreadId, CommandKey, ContentDigest, FolderId, GrantId, LeaseEpoch, NoteId, RequestId,
        RevisionId, SpaceId, SpaceSeq, ThreadEntrySeq,
    },
    ports::{
        AccountContext, AuthorityGuard, CallBudget, Cancellation, ChatProposalEntryWitness,
        ChatProposalWitness, ConfirmedEffectKind, CreateNote, DeleteDisposition, DeleteNote,
        ExternalObservation, ExternalObservationResult, FilenamePin, InterceptedMutation,
        InterceptedPayload, InterceptionResult, LiveCollabInterceptor, MintAndPurge, MoveNote,
        Mutation, NoteRevision, NoteWritePort, ObservedContent, PortFuture, RenameFolder,
        RevocationLease, RollbackReservation, ServicePurpose, SpaceContext, VaultObservationCommit,
    },
    receipt::CommandIdentity,
    span::ByteSpan,
};
use support::{
    StorageTestFixtures, TempDataRoot, assert_validation_err, maintenance_ctx, random_bytes_16,
    sample_folder_id, sample_incarnation, sample_installation_id, sample_note_id,
    sample_principal_id, sample_space_id,
};

fn verified_human(space_id: SpaceId) -> VerifiedHuman {
    VerifiedHuman::attest(
        sample_principal_id(31),
        GrantId::from_bytes([31; 16]),
        BTreeMap::from([(
            space_id,
            SpaceGrant {
                role: SpaceRole::Owner,
                read_classes: DocClass::all(),
                write_classes: DocClass::all(),
                project_root: None,
            },
        )]),
        true,
    )
    .with_human_management(true)
    .with_credential(AuthenticatedCredential::TrustedNone)
}

struct FlagLease(Arc<AtomicBool>);

impl RevocationLease for FlagLease {
    fn check(&self) -> Result<(), PortError> {
        if self.0.load(Ordering::SeqCst) {
            Ok(())
        } else {
            Err(DomainError::validation(ValidationReason::InvalidAuthority).into())
        }
    }
}

fn with_guard(ctx: &SpaceContext, active: Arc<AtomicBool>) -> SpaceContext {
    let account = AccountContext::new(ctx.auth().clone(), ctx.budget.clone());
    let guard = AuthorityGuard::new(Cancellation::default(), None, Arc::new(FlagLease(active)));
    ctx.clone().with_canonical_effect(&account, guard).unwrap()
}

async fn seed_space(store: &CanonicalStore) -> SpaceContext {
    let owner = sample_principal_id(31);
    let rec = store
        .create_space(CreateSpaceSpec {
            space_id: sample_space_id(31),
            incarnation: sample_incarnation(31),
            root_folder_id: sample_folder_id(1),
            slug: "vault-test".into(),
            kind: SpaceKind::Personal,
            owner,
            active_epoch: LeaseEpoch::new(1).unwrap(),
            initial_last_seq: SpaceSeq::ZERO,
            created_at: None,
        })
        .await
        .unwrap();
    let human = verified_human(rec.scope.space_id.clone());
    SpaceContext::new(
        EngineAuthContext::for_human(human),
        rec.scope,
        CallBudget {
            request: RequestId::from_bytes(random_bytes_16()),
            cancellation: Default::default(),
            remaining: Duration::from_secs(10),
        },
    )
    .unwrap()
}

fn identity(ctx: &SpaceContext) -> CommandIdentity {
    CommandIdentity {
        scope: ctx.scope().clone(),
        actor: ctx.auth().principal().clone(),
        key: CommandKey::from_bytes(random_bytes_16()),
        hash: ContentDigest::from_bytes([17; 32]),
    }
}

fn mutation<T>(ctx: &SpaceContext, input: T) -> Mutation<T> {
    Mutation {
        identity: identity(ctx),
        preconditions: Default::default(),
        input,
    }
}

fn path(relative: &str) -> VaultPath {
    VaultPath {
        relative: relative.into(),
        key: relative.to_lowercase(),
    }
}

fn stamp(bytes: &str, serial: u8) -> VaultFileStamp {
    VaultFileStamp {
        size: bytes.len() as u64,
        identity: ContentDigest::from_bytes([serial; 32]),
        mtime_seconds: 1_800_000_000,
        mtime_nanos: 50,
        digest: notarium_syntax::content_digest(bytes),
    }
}

fn candidate(serial: u8, claimed_note: Option<NoteId>, slug: &str, body: &str) -> VaultImport {
    VaultImport {
        create: CreateNote {
            folder_page: false,
            note: sample_note_id(serial),
            parent: None,
            slug: slug.into(),
            class: DocClass::UserDoc,
            carrier: body.into(),
        },
        claimed_note,
        displaced_owners: Default::default(),
        path: path(&format!("{slug}.md")),
        file: stamp(body, serial),
    }
}

fn observation_request(
    ctx: &SpaceContext,
    expected: &VaultObservation,
    file: &VaultFileStamp,
    carrier: &str,
) -> Mutation<ExternalObservation> {
    mutation(
        ctx,
        ExternalObservation {
            note: expected.note.clone(),
            base_revision: expected.revision.clone(),
            disk_identity: file.identity,
            observed_digest: notarium_syntax::content_digest(carrier),
            content: ObservedContent::Carrier(carrier.into()),
        },
    )
}

async fn edit_body(
    store: &CanonicalStore,
    ctx: &SpaceContext,
    base: &NoteRevision,
    body: &str,
) -> NoteRevision {
    let result = store
        .accept_external_observation(
            ctx.clone(),
            mutation(
                ctx,
                ExternalObservation {
                    note: base.note.clone(),
                    observed_digest: notarium_syntax::content_digest(body),
                    base_revision: base.revision.clone(),
                    disk_identity: ContentDigest::from_bytes([99; 32]),
                    content: ObservedContent::Carrier(body.into()),
                },
            ),
        )
        .await
        .unwrap();
    match result {
        ExternalObservationResult::Committed(result) => result.value,
        other => panic!("expected a committed edit, got {other:?}"),
    }
}

#[tokio::test]
async fn changed_head_is_reread_and_exact_prior_publication_can_be_stamped() {
    let root = TempDataRoot::new("vault-racing-canonical-head");
    let config = CanonicalConfig::local_default(sample_installation_id(31), root.data_root());
    let (store, runtime) = CanonicalRuntime::open(config).await.unwrap();
    let ctx = seed_space(&store).await;
    let binding = store
        .bind_vault(
            ctx.clone(),
            ContentDigest::from_bytes([1; 32]),
            ContentDigest::from_bytes([2; 32]),
            None,
            None,
        )
        .await
        .unwrap();
    let original = store
        .create_note(
            ctx.clone(),
            mutation(&ctx, candidate(41, None, "published", "version one").create),
        )
        .await
        .unwrap()
        .value;
    let unrelated = store
        .create_note(
            ctx.clone(),
            mutation(
                &ctx,
                candidate(42, None, "another-note", "version one").create,
            ),
        )
        .await
        .unwrap()
        .value;
    let mut updated = None;
    let mut checks = 0;
    let read = store
        .read_vault_note_with_recheck_hook(&ctx, &original.note, async || {
            checks += 1;
            if updated.is_none() {
                updated = Some(edit_body(&store, &ctx, &original, "version two").await);
            }
        })
        .await
        .unwrap()
        .unwrap();
    let updated = updated.unwrap();
    assert_eq!(checks, 2);
    assert_eq!(read.note, updated);
    assert_eq!(read.carrier, "version two");

    let file = stamp("version one", 41);
    let old = VaultObservation {
        note: original.note.clone(),
        revision: original.revision.clone(),
        path: path("published.md"),
        ancestors: vec![],
        carrier_digest: file.digest,
        file,
    };
    store
        .put_vault_observation(ctx.clone(), &binding, None, old.clone(), None)
        .await
        .unwrap();
    let mut wrong_digest = old.clone();
    wrong_digest.carrier_digest = read.carrier_digest;
    assert_validation_err(
        &store
            .put_vault_observation(ctx.clone(), &binding, Some(old.clone()), wrong_digest, None)
            .await,
        ValidationReason::InvalidDigest,
    );
    let mut wrong_revision = old.clone();
    wrong_revision.revision = unrelated.revision;
    assert!(matches!(
        store
            .put_vault_observation(
                ctx.clone(),
                &binding,
                Some(old.clone()),
                wrong_revision,
                None
            )
            .await,
        Err(PortError::Domain(DomainError::ResourceNotFound))
    ));
    let mut next = old.clone();
    next.revision = read.note.revision;
    next.carrier_digest = read.carrier_digest;
    next.file = stamp("version two", 43);
    assert_validation_err(
        &store
            .put_vault_observation(ctx.clone(), &binding, None, next.clone(), None)
            .await,
        ValidationReason::CursorStale,
    );
    store
        .put_vault_observation(ctx.clone(), &binding, Some(old.clone()), next.clone(), None)
        .await
        .unwrap();

    let mut changing = updated;
    let mut count = 0;
    let result = store
        .read_vault_note_with_recheck_hook(&ctx, &original.note, async || {
            count += 1;
            changing = edit_body(&store, &ctx, &changing, &format!("concurrent {count}")).await;
        })
        .await;
    assert!(matches!(result, Err(PortError::Unavailable(_))));
    assert_eq!(count, 3);
    store
        .delete_note(
            ctx.clone(),
            mutation(
                &ctx,
                DeleteNote {
                    note: original.note,
                    disposition: DeleteDisposition::Trash,
                },
            ),
        )
        .await
        .unwrap();
    assert!(matches!(
        store
            .put_vault_observation(ctx, &binding, Some(next), old, None)
            .await,
        Err(PortError::Domain(DomainError::ResourceNotFound))
    ));
    runtime.shutdown().await.unwrap();
}

#[tokio::test]
async fn folder_resolution_recovers_after_lost_reply_and_reuses_vacated_name() {
    let root = TempDataRoot::new("vault-folder-resolution");
    let config = CanonicalConfig::local_default(sample_installation_id(31), root.data_root());
    let (store, runtime) = CanonicalRuntime::open(config).await.unwrap();
    let ctx = seed_space(&store).await;
    let binding = store
        .bind_vault(
            ctx.clone(),
            ContentDigest::from_bytes([1; 32]),
            ContentDigest::from_bytes([2; 32]),
            None,
            None,
        )
        .await
        .unwrap();
    store
        .writer_faults()
        .unwrap()
        .drop_commit_response_once
        .store(true, Ordering::SeqCst);
    assert!(
        store
            .resolve_vault_folder(ctx.clone(), &binding, None, "Folder", DocClass::UserDoc)
            .await
            .is_err()
    );
    let cut = store.vault_head(&ctx).await.unwrap();
    let old = store
        .resolve_vault_folder(ctx.clone(), &binding, None, "folder", DocClass::UserDoc)
        .await
        .unwrap();
    assert_eq!(store.vault_head(&ctx).await.unwrap(), cut);
    store
        .rename_folder(
            ctx.clone(),
            mutation(
                &ctx,
                RenameFolder {
                    folder: old.clone(),
                    name: "renamed".into(),
                },
            ),
        )
        .await
        .unwrap();
    let cut = store.vault_head(&ctx).await.unwrap();
    let safe_point = store.acquire_writer_safe_point().await.unwrap();
    let resolving = |name: &'static str| {
        let (store, ctx, binding) = (store.clone(), ctx.clone(), binding.clone());
        tokio::spawn(async move {
            store
                .resolve_vault_folder(ctx, &binding, None, name, DocClass::UserDoc)
                .await
        })
    };
    let first = resolving("Folder");
    tokio::time::timeout(
        Duration::from_secs(5),
        store.wait_for_writer_safe_point_block_for_test(),
    )
    .await
    .unwrap()
    .unwrap();
    let faults = store.writer_faults().unwrap();
    let (enqueued, queued) = tokio::sync::oneshot::channel();
    *faults.single_enqueued_once.lock().unwrap() = Some(enqueued);
    let second = resolving("folder");
    tokio::time::timeout(Duration::from_secs(5), queued)
        .await
        .unwrap()
        .unwrap();
    drop(safe_point);
    let fresh = first.await.unwrap().unwrap();
    assert_eq!(second.await.unwrap().unwrap(), fresh);
    assert_ne!(fresh, old);
    assert_eq!(
        store.vault_head(&ctx).await.unwrap(),
        cut.checked_next().unwrap()
    );
    assert_eq!(
        store
            .resolve_vault_folder(ctx.clone(), &binding, None, "renamed", DocClass::UserDoc)
            .await
            .unwrap(),
        old,
    );
    runtime.shutdown().await.unwrap();
}

#[tokio::test]
async fn sqlite_service_open_refuses_hardlink_aliases() {
    let data = TempDataRoot::new("sqlite-hardlink-alias");
    let outside = TempDataRoot::new("sqlite-service-target");
    let service = data.path().join("v1");
    fs::create_dir(&service).unwrap();
    let target = outside.path().join("sentinel");
    fs::write(&target, b"outside state").unwrap();
    for name in [
        "canonical-owner.lock",
        "canonical.sqlite",
        "canonical.sqlite-wal",
        "canonical.sqlite-shm",
        "canonical.sqlite-journal",
    ] {
        let alias = service.join(name);
        fs::hard_link(&target, &alias).unwrap();
        let config = CanonicalConfig::local_default(sample_installation_id(31), data.data_root());
        assert!(
            CanonicalRuntime::open(config).await.is_err(),
            "{name} was accepted"
        );
        assert_eq!(fs::read(&target).unwrap(), b"outside state");
        fs::remove_file(alias).unwrap();
    }
}

#[cfg(unix)]
#[test]
fn canonical_owner_lock_refuses_aliased_v1_directory() {
    let data = TempDataRoot::new("sqlite-aliased-service-dir");
    let outside = TempDataRoot::new("sqlite-aliased-service-target");
    std::os::unix::fs::symlink(outside.path(), data.path().join("v1")).unwrap();
    assert!(notarium_canonical::DataRootOwnerLock::acquire(&data.data_root()).is_err());
    assert!(!outside.path().join("canonical-owner.lock").exists());
}

#[tokio::test]
async fn vault_move_guard_persists_purge_handoff_and_blocks_delayed_fenced_import() {
    let root = TempDataRoot::new("vault-binding-purge");
    let config = CanonicalConfig::local_default(sample_installation_id(31), root.data_root());
    guarded_purge_roundtrip(config).await;
}

#[tokio::test]
async fn postgres_vault_move_guard_preserves_the_purge_fence() {
    let fixtures = StorageTestFixtures::load_required();
    let schema = fixtures.fresh_pg_schema();
    let config = fixtures
        .open_pg_s3_config(sample_installation_id(31), &schema)
        .await;
    guarded_purge_roundtrip(config).await;
    fixtures.drop_pg_schema(&schema).await;
}

async fn guarded_purge_roundtrip(config: CanonicalConfig) {
    let (store, runtime) = CanonicalRuntime::open(config.clone()).await.unwrap();
    let ctx = seed_space(&store).await;
    let binding = store
        .bind_vault(
            ctx.clone(),
            ContentDigest::from_bytes([1; 32]),
            ContentDigest::from_bytes([2; 32]),
            None,
            None,
        )
        .await
        .unwrap();
    let directory_id = store
        .resolve_vault_folder(ctx.clone(), &binding, None, "Folder", DocClass::UserDoc)
        .await
        .unwrap();
    assert_eq!(
        store
            .resolve_vault_folder(ctx.clone(), &binding, None, "Folder", DocClass::UserDoc)
            .await
            .unwrap(),
        directory_id
    );
    let input = candidate(31, None, "original", "note body");
    let original = input.create.note.clone();
    let import = mutation(&ctx, input);
    let created = store
        .import_vault_note(ctx.clone(), &binding, import.clone())
        .await
        .unwrap();
    let replayed = store
        .import_vault_note(ctx.clone(), &binding, import)
        .await
        .unwrap();
    assert_eq!(replayed.receipt, created.receipt);
    store
        .advance_vault_cursor(ctx.clone(), &binding, binding.cursor, created.receipt.seq())
        .await
        .unwrap();
    let original_stamp = store
        .vault_observation_at(&ctx, &binding, "original.md")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(original_stamp.revision, created.value.revision);

    let moved_path = path("Folder/moved.md");
    let moved = store
        .move_vault_note(
            ctx.clone(),
            &binding,
            original_stamp.clone(),
            Vec::new(),
            moved_path.clone(),
            mutation(
                &ctx,
                MoveNote {
                    note: original.clone(),
                    parent: Some(directory_id.clone()),
                    slug: "moved".into(),
                },
            ),
            || true,
        )
        .await
        .unwrap();
    assert!(
        store
            .vault_observation_at(&ctx, &binding, "original.md")
            .await
            .unwrap()
            .is_none()
    );
    let moved_stamp = store
        .vault_observation_at(&ctx, &binding, &moved_path.key)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(moved_stamp.revision, moved.value.revision);
    assert_eq!(moved_stamp.file, original_stamp.file);
    assert_eq!(
        store
            .vault_observations(&ctx, &binding, Some("folder"), None, 64)
            .await
            .unwrap(),
        vec![moved_stamp.clone()]
    );
    assert!(
        store
            .vault_folder_children(&ctx, &directory_id, None, 64)
            .await
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        store
            .vault_folder_notes(&ctx, &directory_id, None, 64)
            .await
            .unwrap(),
        vec![(original.clone(), DocClass::UserDoc)]
    );

    let changed_body = "note body after external save";
    let fresh_stamp = stamp(changed_body, 36);
    let observe = mutation(
        &ctx,
        ExternalObservation {
            note: original.clone(),
            observed_digest: fresh_stamp.digest,
            base_revision: moved.value.revision,
            disk_identity: fresh_stamp.identity,
            content: ObservedContent::Carrier(changed_body.into()),
        },
    );
    assert_validation_err(
        &store
            .accept_vault_observation(
                ctx.clone(),
                &binding,
                original_stamp,
                fresh_stamp.clone(),
                Some(original.clone()),
                observe.clone(),
            )
            .await,
        ValidationReason::CursorStale,
    );
    let ExternalObservationResult::Committed(edited) = store
        .accept_vault_observation(
            ctx.clone(),
            &binding,
            moved_stamp,
            fresh_stamp.clone(),
            Some(original.clone()),
            observe,
        )
        .await
        .unwrap()
    else {
        panic!("expected committed guarded observation");
    };
    let edited_stamp = VaultObservation {
        note: original.clone(),
        revision: edited.value.revision,
        path: moved_path,
        ancestors: vec![directory_id.clone()],
        file: fresh_stamp.clone(),
        carrier_digest: fresh_stamp.digest,
    };
    assert_eq!(
        store
            .vault_observation_for(&ctx, &binding, &original)
            .await
            .unwrap(),
        Some(edited_stamp.clone()),
    );

    let delayed = mutation(
        &ctx,
        candidate(32, Some(original.clone()), "late-copy", changed_body),
    );
    let released = store
        .delete_note(
            ctx.clone(),
            mutation(
                &ctx,
                DeleteNote {
                    note: original.clone(),
                    disposition: DeleteDisposition::Purge,
                },
            ),
        )
        .await
        .unwrap();
    runtime.shutdown().await.unwrap();

    let postgres = matches!(&config.sql, SqlBackendConfig::Postgres { .. });
    let (store, runtime) = CanonicalRuntime::open(config).await.unwrap();
    if postgres {
        store
            .advance_space_lease(
                &maintenance_ctx(ServicePurpose::Revocation),
                ctx.scope(),
                LeaseEpoch::new(2).unwrap(),
            )
            .await
            .unwrap();
    }
    let saved_binding = store.vault_binding(&ctx).await.unwrap().unwrap();
    assert_eq!(saved_binding.generation, binding.generation);
    assert_eq!(saved_binding.cursor, created.receipt.seq());
    assert!(
        store
            .vault_observation_for(&ctx, &binding, &original)
            .await
            .unwrap()
            .is_none()
    );
    let handoffs = store
        .vault_handoffs_page(&ctx, &binding, None, 256)
        .await
        .unwrap();
    let [handoff] = handoffs.as_slice() else {
        panic!("expected a single withdrawal");
    };
    assert_eq!(handoff.observation, edited_stamp);
    assert_eq!(handoff.purge_seq, released.receipt.seq());
    assert!(
        store
            .vault_purged_since(&ctx, &binding, saved_binding.cursor)
            .await
            .unwrap()
    );
    assert!(
        !store
            .vault_purged_since(&ctx, &binding, handoff.purge_seq)
            .await
            .unwrap()
    );
    assert!(handoff.new_note.is_none());
    assert!(
        store
            .vault_candidate_is_quarantined(
                &ctx,
                &binding,
                &path("moved-externally.md"),
                &edited_stamp.file,
                Some(&original),
            )
            .await
            .unwrap()
    );
    let denied = store
        .import_vault_note(ctx.clone(), &binding, delayed.clone())
        .await;
    assert!(
        matches!(
            denied,
            Err(PortError::Domain(DomainError::ResourceNotFound))
        ),
        "the purged identity must remain fenced: {denied:?}"
    );

    let checks = Arc::new(AtomicUsize::new(0));
    let writer_checks = Arc::clone(&checks);
    // Both checks inside the operation pass. Invalidate the cut at commit.
    let result = store
        .complete_vault_purge(ctx.clone(), &binding, handoff.clone(), move || {
            writer_checks.fetch_add(1, Ordering::SeqCst) < 2
        })
        .await;
    assert_validation_err(&result, ValidationReason::CursorStale);
    assert_eq!(checks.load(Ordering::SeqCst), 3);
    assert_eq!(
        store
            .vault_handoffs_page(&ctx, &binding, None, 256)
            .await
            .unwrap(),
        vec![handoff.clone()]
    );
    store
        .complete_vault_purge(ctx.clone(), &binding, handoff.clone(), || true)
        .await
        .unwrap();
    assert!(
        store
            .vault_handoffs_page(&ctx, &binding, None, 256)
            .await
            .unwrap()
            .is_empty()
    );
    assert!(
        store
            .vault_is_purge_fenced(&ctx, &binding, &original)
            .await
            .unwrap()
    );
    assert!(matches!(
        store
            .import_vault_note(ctx.clone(), &binding, delayed)
            .await,
        Err(PortError::Domain(DomainError::ResourceNotFound))
    ));
    let mut displaced = candidate(34, Some(sample_note_id(35)), "draft", "external edit");
    displaced
        .displaced_owners
        .extend([sample_note_id(30), original]);
    assert!(matches!(
        store
            .import_vault_note(ctx.clone(), &binding, mutation(&ctx, displaced))
            .await,
        Err(PortError::Domain(DomainError::ResourceNotFound))
    ));
    let mut independent = candidate(33, None, "independent", "unrelated");
    independent
        .displaced_owners
        .extend([sample_note_id(30), sample_note_id(36)]);
    store
        .import_vault_note(ctx.clone(), &binding, mutation(&ctx, independent))
        .await
        .unwrap();
    runtime.shutdown().await.unwrap();
}

#[tokio::test]
async fn long_vault_keys_preserve_exact_ownership_order_and_purge_on_both_dialects() {
    // All keys share an incompressible prefix larger than a PostgreSQL B-tree item.
    let mut common = String::new();
    for index in 0u16..56 {
        common.push_str(&blake3::hash(&index.to_be_bytes()).to_hex());
        common.push('/');
    }
    let folder = format!("{common}inbox");
    let fixtures = StorageTestFixtures::load_required();
    let schema = fixtures.fresh_pg_schema();
    let root = TempDataRoot::new("vault-long-paths");
    let id = sample_installation_id(31);
    for config in [
        CanonicalConfig::local_default(id.clone(), root.data_root()),
        fixtures.open_pg_s3_config(id, &schema).await,
    ] {
        let (store, runtime) = CanonicalRuntime::open(config).await.unwrap();
        let ctx = seed_space(&store).await;
        let binding = store
            .bind_vault(
                ctx.clone(),
                ContentDigest::from_bytes([1; 32]),
                ContentDigest::from_bytes([2; 32]),
                None,
                None,
            )
            .await
            .unwrap();
        let mut observations = Vec::new();
        for (serial, suffix) in [(31, "/a.md"), (32, "/b.md"), (33, "-other/c.md")] {
            let input = candidate(
                serial,
                None,
                &format!("note-{serial}"),
                &format!("body {serial}"),
            );
            let created = store
                .create_note(ctx.clone(), mutation(&ctx, input.create))
                .await
                .unwrap();
            let obs_path = path(&format!("{folder}{suffix}"));
            let depth = obs_path.relative.matches('/').count();
            let ancestors = (0..depth)
                .map(|i| {
                    FolderId::from_bytes([
                        serial, i as u8, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1,
                    ])
                })
                .collect();
            let stamp = VaultObservation {
                note: created.value.note,
                revision: created.value.revision,
                path: obs_path,
                ancestors,
                carrier_digest: input.file.digest,
                file: input.file,
            };
            store
                .put_vault_observation(ctx.clone(), &binding, None, stamp.clone(), None)
                .await
                .unwrap();
            observations.push(stamp);
        }
        let [first, second, sibling] = observations.as_slice() else {
            unreachable!()
        };
        // Only the second observation has this digest. A new path and
        // identity isolate digest matching from path and file witnesses.
        let copy = stamp("body 32", 35);
        let copied_path = path("copy.md");
        assert!(
            !store
                .vault_candidate_is_quarantined(&ctx, &binding, &copied_path, &copy, None)
                .await
                .unwrap()
        );
        assert_eq!(
            store
                .vault_observation_at(&ctx, &binding, &second.path.key)
                .await
                .unwrap()
                .as_ref(),
            Some(second)
        );
        let page = store
            .vault_observations(&ctx, &binding, Some(&folder), None, 1)
            .await
            .unwrap();
        assert_eq!(page.as_slice(), std::slice::from_ref(first));
        let next = store
            .vault_observations(&ctx, &binding, Some(&folder), Some(&page[0].path.key), 64)
            .await
            .unwrap();
        assert_eq!(next.as_slice(), std::slice::from_ref(second));
        let all = store
            .vault_observations(&ctx, &binding, None, None, 64)
            .await
            .unwrap();
        assert_eq!(all, [sibling.clone(), first.clone(), second.clone()]);
        assert!(
            !store
                .has_prior_vault_bindings(&ctx, &binding)
                .await
                .unwrap()
        );

        store
            .delete_note(
                ctx.clone(),
                mutation(
                    &ctx,
                    DeleteNote {
                        note: first.note.clone(),
                        disposition: DeleteDisposition::Purge,
                    },
                ),
            )
            .await
            .unwrap();
        let handoffs = store
            .vault_handoffs_page(&ctx, &binding, None, 256)
            .await
            .unwrap();
        assert_eq!(handoffs.len(), 1);
        assert_eq!(&handoffs[0].observation, first);
        for (path, blocked) in [(&first.path, true), (&second.path, false)] {
            let quarantined = store
                .vault_candidate_is_quarantined(
                    &ctx,
                    &binding,
                    path,
                    &second.file,
                    Some(&second.note),
                )
                .await
                .unwrap();
            assert_eq!(quarantined, blocked);
        }
        // The seed sees a new note, an active publication only once and a
        // trashed publication that must be withdrawn. A purge has its own handoff.
        let fresh = candidate(34, None, "fresh", "fresh body");
        let created = store
            .create_note(ctx.clone(), mutation(&ctx, fresh.create))
            .await
            .unwrap();
        store
            .delete_note(
                ctx.clone(),
                mutation(
                    &ctx,
                    DeleteNote {
                        note: sibling.note.clone(),
                        disposition: DeleteDisposition::Trash,
                    },
                ),
            )
            .await
            .unwrap();
        let mut expected = [
            second.note.clone(),
            sibling.note.clone(),
            created.value.note,
        ];
        expected.sort();
        let page = store
            .vault_publication_ids(&ctx, &binding, None, 2)
            .await
            .unwrap();
        assert_eq!(page, expected[..2]);
        let tail = store
            .vault_publication_ids(&ctx, &binding, page.last(), 2)
            .await
            .unwrap();
        assert_eq!(tail, expected[2..]);
        assert!(
            store
                .vault_publication_ids(&ctx, &binding, tail.last(), 2)
                .await
                .unwrap()
                .is_empty()
        );
        store
            .delete_note(
                ctx.clone(),
                mutation(
                    &ctx,
                    DeleteNote {
                        note: sibling.note.clone(),
                        disposition: DeleteDisposition::Purge,
                    },
                ),
            )
            .await
            .unwrap();
        for limit in [0, 257] {
            assert_validation_err(
                &store.vault_handoffs_page(&ctx, &binding, None, limit).await,
                ValidationReason::InvalidLimit,
            );
        }
        let page = store
            .vault_handoffs_page(&ctx, &binding, None, 1)
            .await
            .unwrap();
        assert_eq!(page.len(), 1);
        assert_eq!(page[0].old_note, first.note);
        let page = store
            .vault_handoffs_page(&ctx, &binding, Some(&page[0].old_note), 1)
            .await
            .unwrap();
        assert_eq!(page.len(), 1);
        assert_eq!(page[0].old_note, sibling.note);
        assert!(
            store
                .vault_handoffs_page(&ctx, &binding, Some(&page[0].old_note), 1)
                .await
                .unwrap()
                .is_empty()
        );
        // A retired generation still identifies its old files. Its path alone
        // cannot veto an edit to a confirmed publication in a new binding.
        let next = store
            .bind_vault(
                ctx.clone(),
                binding.root_identity,
                ContentDigest::from_bytes([3; 32]),
                Some(binding.generation),
                None,
            )
            .await
            .unwrap();
        let mut fresh = second.clone();
        assert!(
            store
                .vault_candidate_is_quarantined(&ctx, &next, &copied_path, &copy, None)
                .await
                .unwrap()
        );
        assert!(store.has_prior_vault_bindings(&ctx, &next).await.unwrap());
        assert!(
            store
                .has_prior_vault_handoff(&ctx, &next, &first.note, &second.note)
                .await
                .unwrap()
        );
        assert!(
            !store
                .has_prior_vault_handoff(&ctx, &next, &second.note, &first.note)
                .await
                .unwrap()
        );
        assert!(
            store
                .has_prior_vault_handoff(&ctx, &binding, &first.note, &second.note)
                .await
                .is_err()
        );
        assert!(
            store
                .vault_publication_ids(&ctx, &binding, None, 2)
                .await
                .is_err()
        );
        fresh.path = first.path.clone();
        fresh.file.identity = ContentDigest::from_bytes([4; 32]);
        store
            .put_vault_observation(ctx.clone(), &next, None, fresh.clone(), None)
            .await
            .unwrap();
        for (file, claim, blocked) in [
            (&fresh.file, Some(&fresh.note), false),
            (&first.file, Some(&fresh.note), true),
            (&fresh.file, Some(&sibling.note), true),
            (&fresh.file, None, true),
        ] {
            assert_eq!(
                store
                    .vault_candidate_is_quarantined(&ctx, &next, &fresh.path, file, claim)
                    .await
                    .unwrap(),
                blocked
            );
        }
        let carrier = "edited through the new binding";
        let file = stamp(carrier, 15);
        let request = observation_request(&ctx, &fresh, &file, carrier);
        assert!(matches!(
            store
                .accept_vault_observation(ctx.clone(), &next, fresh, file, None, request)
                .await,
            Ok(ExternalObservationResult::Committed(_))
        ));
        let other = store
            .bind_vault(
                ctx.clone(),
                ContentDigest::from_bytes([5; 32]),
                ContentDigest::from_bytes([6; 32]),
                Some(next.generation),
                None,
            )
            .await
            .unwrap();
        assert!(
            !store
                .vault_candidate_is_quarantined(&ctx, &other, &copied_path, &copy, None)
                .await
                .unwrap()
        );
        runtime.shutdown().await.unwrap();
    }
    fixtures.drop_pg_schema(&schema).await;
}

#[tokio::test]
async fn vault_import_rejects_a_displaced_owner_purged_in_the_same_batch() {
    assert_vault_import_rejects_coalesced_conversion(true).await;
}

#[tokio::test]
async fn vault_import_rejects_a_file_identity_quarantined_in_the_same_batch() {
    assert_vault_import_rejects_coalesced_conversion(false).await;
}

async fn assert_vault_import_rejects_coalesced_conversion(watch_displaced_owner: bool) {
    let root = TempDataRoot::new("vault-import-mint-batch");
    let mut config = CanonicalConfig::local_default(sample_installation_id(31), root.data_root());
    config.writer.max_batch_items = 2;
    let (store, runtime) = CanonicalRuntime::open(config).await.unwrap();
    let ctx = seed_space(&store).await;
    let binding = store
        .bind_vault(
            ctx.clone(),
            ContentDigest::from_bytes([1; 32]),
            ContentDigest::from_bytes([2; 32]),
            None,
            None,
        )
        .await
        .unwrap();
    let original = candidate(31, None, "original", "original body");
    let original_identity = original.file.identity;
    let owner = store
        .import_vault_note(ctx.clone(), &binding, mutation(&ctx, original))
        .await
        .unwrap();
    let mut input = candidate(32, None, "copy", "plaintext from a replaced file");
    if watch_displaced_owner {
        input.displaced_owners.insert(owner.value.note.clone());
    } else {
        input.file.identity = original_identity;
    }
    let rejected_note = input.create.note.clone();
    let rejected_digest = input.file.digest;
    let successor = sample_note_id(33);
    let armor = include_str!("../../notarium-syntax/tests/fixtures/age-v1.asc");
    let original_note = owner.value.note.clone();
    let mint = mutation(
        &ctx,
        MintAndPurge {
            old_note: owner.value.note,
            expected_revision: owner.value.revision,
            new_note: successor.clone(),
            new_slug: None,
            encrypted_carrier: format!("---\nclass: encrypted-note\n---\n\n```age\n{armor}```\n"),
        },
    );

    let importing = {
        let (store, ctx, binding) = (store.clone(), ctx.clone(), binding.clone());
        async move {
            store
                .import_vault_note(ctx.clone(), &binding, mutation(&ctx, input))
                .await
        }
    };
    let minting = {
        let (store, ctx) = (store.clone(), ctx.clone());
        async move { store.mint_and_purge(ctx, mint).await }
    };
    let (import_result, mint_result) = coalesce_vault_writes(
        &store,
        &ctx,
        &binding,
        owner.receipt.seq(),
        importing,
        minting,
    )
    .await;

    assert!(matches!(
        import_result,
        Err(PortError::Domain(DomainError::ResourceNotFound))
    ));
    let minted = mint_result.unwrap();
    assert_eq!(minted.value.new_note.note, successor);
    assert!(
        store
            .read_vault_note(&ctx, &original_note)
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        store
            .vault_is_purge_fenced(&ctx, &binding, &original_note)
            .await
            .unwrap()
    );
    assert!(
        store
            .read_vault_note(&ctx, &successor)
            .await
            .unwrap()
            .is_some()
    );
    assert!(
        store
            .vault_observation_for(&ctx, &binding, &rejected_note)
            .await
            .unwrap()
            .is_none()
    );
    let mut db = root.open_raw_sqlite().await;
    let persisted: i64 = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM note_heads WHERE space_id = ?1 AND note_id = ?2)
             OR EXISTS(SELECT 1 FROM revisions WHERE space_id = ?1 AND entity_key = ?2)
             OR EXISTS(SELECT 1 FROM blob_catalog WHERE space_id = ?1 AND content_blake3 = ?3)",
    )
    .bind(ctx.scope().space_id.as_str())
    .bind(rejected_note.as_str())
    .bind(rejected_digest.as_bytes().as_slice())
    .fetch_one(&mut db)
    .await
    .unwrap();
    assert_eq!(persisted, 0);
    drop(db);
    runtime.shutdown().await.unwrap();
}

async fn coalesce_vault_writes<T: Send + 'static, U: Send + 'static>(
    store: &CanonicalStore,
    ctx: &SpaceContext,
    binding: &VaultBinding,
    advance_to: SpaceSeq,
    first: impl Future<Output = T> + Send + 'static,
    second: impl Future<Output = U> + Send + 'static,
) -> (T, U) {
    // Hold the actor on a standalone cursor update until both writes are queued in order.
    let safe_point = store.acquire_writer_safe_point().await.unwrap();
    let cursor = tokio::spawn({
        let (store, ctx, binding) = (store.clone(), ctx.clone(), binding.clone());
        async move {
            store
                .advance_vault_cursor(ctx, &binding, binding.cursor, advance_to)
                .await
        }
    });
    tokio::time::timeout(
        Duration::from_secs(5),
        store.wait_for_writer_safe_point_block_for_test(),
    )
    .await
    .unwrap()
    .unwrap();
    let faults = store.writer_faults().unwrap();
    let (enqueued, first_queued) = tokio::sync::oneshot::channel();
    *faults.single_enqueued_once.lock().unwrap() = Some(enqueued);
    let first = tokio::spawn(first);
    tokio::time::timeout(Duration::from_secs(5), first_queued)
        .await
        .unwrap()
        .unwrap();
    let (enqueued, second_queued) = tokio::sync::oneshot::channel();
    *faults.single_enqueued_once.lock().unwrap() = Some(enqueued);
    let second = tokio::spawn(second);
    tokio::time::timeout(Duration::from_secs(5), second_queued)
        .await
        .unwrap()
        .unwrap();
    drop(safe_point);
    cursor.await.unwrap().unwrap();
    (first.await.unwrap(), second.await.unwrap())
}

#[tokio::test]
async fn vault_edit_rejects_anonymous_handoff_evidence_during_and_after_a_coalesced_purge() {
    let root = TempDataRoot::new("vault-edit-purge-batch");
    let mut config = CanonicalConfig::local_default(sample_installation_id(31), root.data_root());
    config.writer.max_batch_items = 2;
    let (store, runtime) = CanonicalRuntime::open(config).await.unwrap();
    let ctx = seed_space(&store).await;
    let binding = store
        .bind_vault(
            ctx.clone(),
            ContentDigest::from_bytes([1; 32]),
            ContentDigest::from_bytes([2; 32]),
            None,
            None,
        )
        .await
        .unwrap();
    let purged_carrier = "withdrawn body";
    let owner = candidate(31, None, "withdrawn", purged_carrier);
    let owner_note = owner.create.note.clone();
    let owner_file = owner.file.clone();
    store
        .import_vault_note(ctx.clone(), &binding, mutation(&ctx, owner))
        .await
        .unwrap();
    let target = store
        .import_vault_note(
            ctx.clone(),
            &binding,
            mutation(&ctx, candidate(32, None, "target", "original target body")),
        )
        .await
        .unwrap();
    let expected = store
        .vault_observation_for(&ctx, &binding, &target.value.note)
        .await
        .unwrap()
        .unwrap();
    let purge = mutation(
        &ctx,
        DeleteNote {
            note: owner_note.clone(),
            disposition: DeleteDisposition::Purge,
        },
    );
    let same_identity_body = "rewritten with a quarantined identity";
    let same_identity = VaultFileStamp {
        identity: owner_file.identity,
        ..stamp(same_identity_body, 33)
    };
    let same_digest = stamp(purged_carrier, 33);
    let editing = {
        let (store, ctx, binding) = (store.clone(), ctx.clone(), binding.clone());
        let (expected, file) = (expected.clone(), same_identity.clone());
        async move {
            let request = observation_request(&ctx, &expected, &file, same_identity_body);
            store
                .accept_vault_observation(ctx, &binding, expected, file, None, request)
                .await
        }
    };
    let purging = {
        let (store, ctx) = (store.clone(), ctx.clone());
        async move { store.delete_note(ctx, purge).await }
    };
    let (edit_result, purge_result) = coalesce_vault_writes(
        &store,
        &ctx,
        &binding,
        target.receipt.seq(),
        editing,
        purging,
    )
    .await;
    assert!(matches!(
        edit_result,
        Err(PortError::Domain(DomainError::ResourceNotFound))
    ));
    purge_result.unwrap();

    for (file, carrier) in [
        (same_identity, same_identity_body),
        (same_digest.clone(), purged_carrier),
    ] {
        let request = observation_request(&ctx, &expected, &file, carrier);
        assert!(matches!(
            store
                .accept_vault_observation(
                    ctx.clone(),
                    &binding,
                    expected.clone(),
                    file,
                    None,
                    request,
                )
                .await,
            Err(PortError::Domain(DomainError::ResourceNotFound))
        ));
    }
    assert_eq!(
        store
            .read_vault_note(&ctx, &expected.note)
            .await
            .unwrap()
            .unwrap()
            .note
            .revision,
        expected.revision,
    );
    assert_eq!(
        store
            .vault_observation_for(&ctx, &binding, &expected.note)
            .await
            .unwrap()
            .as_ref(),
        Some(&expected),
    );

    let legit = observation_request(&ctx, &expected, &same_digest, purged_carrier);
    assert_validation_err(
        &store
            .accept_vault_observation(
                ctx.clone(),
                &binding,
                expected.clone(),
                same_digest.clone(),
                Some(owner_note),
                legit.clone(),
            )
            .await,
        ValidationReason::CursorStale,
    );
    let claimed = Some(expected.note.clone());
    assert!(matches!(
        store
            .accept_vault_observation(ctx.clone(), &binding, expected, same_digest, claimed, legit)
            .await,
        Ok(ExternalObservationResult::Committed(_))
    ));
    runtime.shutdown().await.unwrap();
}

#[tokio::test]
async fn vault_edit_loses_to_purge_of_the_same_note_in_one_batch() {
    assert_vault_write_loses_to_coalesced_purge(true).await;
}

#[tokio::test]
async fn vault_move_loses_to_purge_of_the_same_note_in_one_batch() {
    assert_vault_write_loses_to_coalesced_purge(false).await;
}

async fn assert_vault_write_loses_to_coalesced_purge(edit: bool) {
    let root = TempDataRoot::new("vault-write-purge-batch");
    let mut config = CanonicalConfig::local_default(sample_installation_id(31), root.data_root());
    config.writer.max_batch_items = 2;
    let (store, runtime) = CanonicalRuntime::open(config).await.unwrap();
    let ctx = seed_space(&store).await;
    let binding = store
        .bind_vault(
            ctx.clone(),
            ContentDigest::from_bytes([1; 32]),
            ContentDigest::from_bytes([2; 32]),
            None,
            None,
        )
        .await
        .unwrap();
    let created = store
        .import_vault_note(
            ctx.clone(),
            &binding,
            mutation(&ctx, candidate(31, None, "original", "original body")),
        )
        .await
        .unwrap();
    let note = created.value.note;
    let expected = store
        .vault_observation_for(&ctx, &binding, &note)
        .await
        .unwrap()
        .unwrap();
    let writing = {
        let (store, ctx, binding) = (store.clone(), ctx.clone(), binding.clone());
        async move {
            if edit {
                let carrier = "edited body";
                let file = stamp(carrier, 32);
                let request = observation_request(&ctx, &expected, &file, carrier);
                store
                    .accept_vault_observation(ctx, &binding, expected, file, None, request)
                    .await
                    .map(drop)
            } else {
                let request = mutation(
                    &ctx,
                    MoveNote {
                        note: expected.note.clone(),
                        parent: None,
                        slug: "moved".into(),
                    },
                );
                store
                    .move_vault_note(
                        ctx,
                        &binding,
                        expected,
                        Vec::new(),
                        path("moved.md"),
                        request,
                        || true,
                    )
                    .await
                    .map(drop)
            }
        }
    };
    let purging = {
        let (store, ctx, note) = (store.clone(), ctx.clone(), note.clone());
        async move {
            let request = mutation(
                &ctx,
                DeleteNote {
                    note,
                    disposition: DeleteDisposition::Purge,
                },
            );
            store.delete_note(ctx, request).await
        }
    };
    let (write_result, purge_result) = coalesce_vault_writes(
        &store,
        &ctx,
        &binding,
        created.receipt.seq(),
        writing,
        purging,
    )
    .await;

    purge_result.unwrap();
    assert!(matches!(
        write_result,
        Err(PortError::Domain(DomainError::ResourceNotFound))
    ));
    assert!(store.read_vault_note(&ctx, &note).await.unwrap().is_none());
    assert!(
        store
            .vault_is_purge_fenced(&ctx, &binding, &note)
            .await
            .unwrap()
    );
    runtime.shutdown().await.unwrap();
}

#[derive(Default)]
struct CaptureVaultCommit(Mutex<Option<VaultObservationCommit>>);

impl LiveCollabInterceptor for CaptureVaultCommit {
    fn intercept(&self, request: InterceptedMutation) -> PortFuture<'_, InterceptionResult> {
        Box::pin(async move {
            let InterceptedPayload::ExternalObservation { vault_commit, .. } = request.payload
            else {
                panic!("expected a vault observation");
            };
            *self.0.lock().unwrap() = vault_commit;
            Ok(InterceptionResult::Conflict(DomainError::validation(
                ValidationReason::CursorStale,
            )))
        })
    }

    fn reserve_rollback(
        &self,
        _: SpaceContext,
        _: NoteId,
        _: CommandIdentity,
    ) -> PortFuture<'_, RollbackReservation> {
        panic!("this fixture only captures external observations")
    }

    fn filename_pin(&self, _: SpaceContext, _: NoteId) -> PortFuture<'_, FilenamePin> {
        Box::pin(async { Ok(FilenamePin::Unpinned) })
    }
}

#[tokio::test]
async fn room_observation_replay_rejects_a_rebound_vault_in_the_same_incarnation() {
    let root = TempDataRoot::new("vault-room-rebind");
    let config = CanonicalConfig::local_default(sample_installation_id(31), root.data_root());
    let (store, runtime) = CanonicalRuntime::open(config).await.unwrap();
    let ctx = seed_space(&store).await;
    let binding = store
        .bind_vault(
            ctx.clone(),
            ContentDigest::from_bytes([1; 32]),
            ContentDigest::from_bytes([2; 32]),
            None,
            None,
        )
        .await
        .unwrap();
    let created = store
        .import_vault_note(
            ctx.clone(),
            &binding,
            mutation(&ctx, candidate(31, None, "draft", "original body\n")),
        )
        .await
        .unwrap();
    let expected = store
        .vault_observation_for(&ctx, &binding, &created.value.note)
        .await
        .unwrap()
        .unwrap();
    let opened = store
        .open_collab_session(
            &ctx.budget,
            OpenCollabSession {
                scope: ctx.scope().clone(),
                note: created.value.note.clone(),
                owner_id: "room-owner".into(),
                expected_carrier_rev: created.value.revision.clone(),
                expected_lease: None,
                expected_lineage: None,
                initial_yrs_snapshot: Some(vec![0, 0]),
                allow_fenced_recovery: false,
            },
        )
        .await
        .unwrap();
    let interceptor = Arc::new(CaptureVaultCommit::default());
    store
        .register_collab_interceptor(interceptor.clone())
        .unwrap();

    let edited = "edited through the room\n";
    let file = stamp(edited, 31);
    let request = mutation(
        &ctx,
        ExternalObservation {
            note: created.value.note.clone(),
            base_revision: created.value.revision.clone(),
            observed_digest: file.digest,
            disk_identity: file.identity,
            content: ObservedContent::Carrier(edited.into()),
        },
    );
    assert_validation_err(
        &store
            .accept_vault_observation(
                ctx.clone(),
                &binding,
                expected,
                file,
                Some(created.value.note.clone()),
                request.clone(),
            )
            .await,
        ValidationReason::CursorStale,
    );
    let vault_commit = interceptor.0.lock().unwrap().take().unwrap();
    assert!(vault_commit.claimed_note);
    let settlement = RoomCommandSettlement {
        owner_id: "room-owner".into(),
        expected_lease: opened.lease_epoch,
        expected_lineage: opened.lineage_epoch,
        expected_base_rev: created.value.revision,
        final_carrier: edited.into(),
        yrs_snapshot: vec![1, 0],
        compacted_through_update_seq: Some(0),
    };
    let commit = || {
        store.commit_intercepted_external_observation(
            ctx.clone(),
            request.identity.clone(),
            request.preconditions.clone(),
            request.input.clone(),
            settlement.clone(),
            Some(vault_commit.clone()),
        )
    };
    let ExternalObservationResult::Committed(first) = commit().await.unwrap() else {
        panic!("expected a committed vault observation");
    };
    let ExternalObservationResult::Committed(replayed) = commit().await.unwrap() else {
        panic!("expected a replay under the original binding");
    };
    assert!(!first.replayed);
    assert!(replayed.replayed);
    assert_eq!(first.receipt, replayed.receipt);
    let rebound = store
        .bind_vault(
            ctx.clone(),
            binding.root_identity,
            ContentDigest::from_bytes([3; 32]),
            Some(binding.generation),
            None,
        )
        .await
        .unwrap();
    assert_eq!(rebound.scope, binding.scope);
    assert_validation_err(&commit().await, ValidationReason::CursorStale);
    runtime.shutdown().await.unwrap();
}

#[tokio::test]
async fn postgres_mint_purge_handoff_keeps_path_and_completes_with_authenticated_successor() {
    let fixtures = StorageTestFixtures::load_required();
    let schema = fixtures.fresh_pg_schema();
    let config = fixtures
        .open_pg_s3_config(sample_installation_id(31), &schema)
        .await;
    let (store, runtime) = CanonicalRuntime::open(config.clone()).await.unwrap();
    let ctx = seed_space(&store).await;
    let binding = store
        .bind_vault(
            ctx.clone(),
            ContentDigest::from_bytes([1; 32]),
            ContentDigest::from_bytes([2; 32]),
            None,
            None,
        )
        .await
        .unwrap();
    let original = store
        .import_vault_note(
            ctx.clone(),
            &binding,
            mutation(&ctx, candidate(40, None, "same-path", "before")),
        )
        .await
        .unwrap();
    let stamp_before = store
        .vault_observation_for(&ctx, &binding, &original.value.note)
        .await
        .unwrap()
        .unwrap();
    let new_note = sample_note_id(41);
    let armor = include_str!("../../notarium-syntax/tests/fixtures/age-v1.asc");
    let encrypted =
        format!("---\nclass: encrypted-note\n---\n\n\x60\x60\x60age\n{armor}\x60\x60\x60\n");
    let mint_cmd = mutation(
        &ctx,
        MintAndPurge {
            old_note: original.value.note.clone(),
            expected_revision: original.value.revision,
            new_note: new_note.clone(),
            new_slug: Some("different-canonical-name".into()),
            encrypted_carrier: encrypted.clone(),
        },
    );
    let converted = store
        .mint_and_purge(ctx.clone(), mint_cmd.clone())
        .await
        .unwrap();
    assert!(
        store
            .vault_observation_for(&ctx, &binding, &original.value.note)
            .await
            .unwrap()
            .is_none()
    );
    let handoffs = store
        .vault_handoffs_page(&ctx, &binding, None, 256)
        .await
        .unwrap();
    let [handoff] = handoffs.as_slice() else {
        panic!("expected a single conversion");
    };
    assert_eq!(handoff.new_note.as_ref(), Some(&converted.value.new_note));
    assert!(
        store
            .vault_purged_since(&ctx, &binding, SpaceSeq::ZERO)
            .await
            .unwrap()
    );
    assert_eq!(handoff.observation, stamp_before);

    let stamp_after = VaultObservation {
        note: new_note.clone(),
        revision: converted.value.new_note.revision.clone(),
        path: stamp_before.path,
        ancestors: stamp_before.ancestors,
        file: stamp(&encrypted, 41),
        carrier_digest: notarium_syntax::content_digest(&encrypted),
    };
    for _ in 0..2 {
        store
            .complete_vault_handoff(ctx.clone(), &binding, handoff.clone(), stamp_after.clone())
            .await
            .unwrap();
    }
    assert_eq!(
        store
            .vault_observation_for(&ctx, &binding, &new_note)
            .await
            .unwrap(),
        Some(stamp_after),
    );
    assert!(
        store
            .vault_handoffs_page(&ctx, &binding, None, 256)
            .await
            .unwrap()
            .is_empty()
    );
    assert!(
        store
            .vault_is_purge_fenced(&ctx, &binding, &original.value.note)
            .await
            .unwrap()
    );

    // Advance the PG16 Space writer lease on a peer runtime so `store` holds a
    // locally-stale writer epoch; replaying the completed mint_and_purge on the
    // stale runtime must fail closed with InvalidAuthority while the new lease
    // holder replays cleanly.
    let (peer_store, peer_runtime) = CanonicalRuntime::open(config.clone()).await.unwrap();
    let next_epoch = LeaseEpoch::new(2).unwrap();
    peer_store
        .advance_space_lease(
            &maintenance_ctx(ServicePurpose::Revocation),
            ctx.scope(),
            next_epoch,
        )
        .await
        .unwrap();
    let stale_err = store
        .mint_and_purge(ctx.clone(), mint_cmd.clone())
        .await
        .expect_err("stale writer epoch must not replay completed mint_and_purge");
    assert!(
        matches!(
            stale_err,
            PortError::Domain(DomainError::ValidationFailed { ref diagnostic })
                if diagnostic.reason == ValidationReason::InvalidAuthority
        ),
        "expected InvalidAuthority on stale-epoch mint_and_purge replay, got {stale_err:?}"
    );
    let peer_replay = peer_store
        .mint_and_purge(ctx.clone(), mint_cmd)
        .await
        .expect("new writer lease holder must replay completed mint_and_purge");
    assert!(peer_replay.replayed);
    assert_eq!(peer_replay.value.new_note, converted.value.new_note);

    peer_runtime.shutdown().await.unwrap();
    runtime.shutdown().await.unwrap();
    fixtures.drop_pg_schema(&schema).await;
}

#[tokio::test]
async fn case_only_folder_rename_keeps_folder_and_note_identity_and_records_exact_path() {
    let root = TempDataRoot::new("vault-folder-case-change");
    let config = CanonicalConfig::local_default(sample_installation_id(31), root.data_root());
    let (store, runtime) = CanonicalRuntime::open(config).await.unwrap();
    let ctx = seed_space(&store).await;
    let binding = store
        .bind_vault(
            ctx.clone(),
            ContentDigest::from_bytes([1; 32]),
            ContentDigest::from_bytes([2; 32]),
            None,
            None,
        )
        .await
        .unwrap();
    let id = store
        .resolve_vault_folder(ctx.clone(), &binding, None, "alpha", DocClass::UserDoc)
        .await
        .unwrap();
    let initial = store
        .vault_folder_at(&ctx, &binding, None, "Alpha")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(initial.name, "alpha");
    assert_eq!(initial.id, id);
    let mut input = candidate(41, None, "nested", "note body");
    input.create.parent = Some(id.clone());
    input.path = path("alpha/nested.md");
    let created = store
        .import_vault_note(ctx.clone(), &binding, mutation(&ctx, input))
        .await
        .unwrap();
    let previous = store
        .vault_observation_for(&ctx, &binding, &created.value.note)
        .await
        .unwrap()
        .unwrap();

    let mut rename = mutation(
        &ctx,
        RenameFolder {
            folder: id.clone(),
            name: "Alpha".into(),
        },
    );
    rename.preconditions.revision = Some(initial.revision.clone());
    store.rename_folder(ctx.clone(), rename).await.unwrap();
    let renamed = store
        .vault_folder_at(&ctx, &binding, None, "alpha")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(renamed.name, "Alpha");
    assert_eq!(renamed.id, id);
    assert_eq!(renamed.parent, initial.parent);
    assert_ne!(renamed.revision, initial.revision);

    // The note's logical parent ID and slug are both unchanged.
    let updated = store
        .move_vault_note(
            ctx.clone(),
            &binding,
            previous.clone(),
            vec![id.clone()],
            path("Alpha/nested.md"),
            mutation(
                &ctx,
                MoveNote {
                    note: created.value.note.clone(),
                    parent: Some(id),
                    slug: "nested".into(),
                },
            ),
            || true,
        )
        .await
        .unwrap();
    assert_eq!(updated.value.note, created.value.note);
    let current = store
        .vault_observation_at(&ctx, &binding, "alpha/nested.md")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(current.revision, updated.value.revision);
    assert_eq!(current.path.relative, "Alpha/nested.md");
    assert_eq!(current.file, previous.file);
    runtime.shutdown().await.unwrap();
}

#[tokio::test]
async fn watcher_fence_invalidated_at_commit_rolls_back_trash_receipt_and_stamp() {
    let root = TempDataRoot::new("vault-watch-cut-invalidated");
    let config = CanonicalConfig::local_default(sample_installation_id(31), root.data_root());
    let (store, runtime) = CanonicalRuntime::open(config).await.unwrap();
    let ctx = seed_space(&store).await;
    let binding = store
        .bind_vault(
            ctx.clone(),
            ContentDigest::from_bytes([1; 32]),
            ContentDigest::from_bytes([2; 32]),
            None,
            None,
        )
        .await
        .unwrap();
    let created = store
        .import_vault_note(
            ctx.clone(),
            &binding,
            mutation(&ctx, candidate(41, None, "missing", "note body")),
        )
        .await
        .unwrap();
    let stamp = store
        .vault_observation_for(&ctx, &binding, &created.value.note)
        .await
        .unwrap()
        .unwrap();
    let action = mutation(
        &ctx,
        DeleteNote {
            note: created.value.note.clone(),
            disposition: DeleteDisposition::Trash,
        },
    );
    let checks = Arc::new(AtomicUsize::new(0));
    let writer_checks = checks.clone();

    // Admit the mutation through both item checks, then invalidate the watch
    // generation at the writer callback immediately before committing SQL.
    let result = store
        .trash_vault_note(
            ctx.clone(),
            &binding,
            stamp.clone(),
            action.clone(),
            move || writer_checks.fetch_add(1, Ordering::SeqCst) < 2,
        )
        .await;
    assert_validation_err(&result, ValidationReason::CursorStale);
    assert!(checks.load(Ordering::SeqCst) >= 3);
    assert_eq!(store.vault_head(&ctx).await.unwrap(), created.receipt.seq());
    assert_eq!(
        store
            .read_vault_note(&ctx, &created.value.note)
            .await
            .unwrap()
            .unwrap()
            .note,
        created.value,
    );
    assert_eq!(
        store
            .vault_observation_for(&ctx, &binding, &created.value.note)
            .await
            .unwrap(),
        Some(stamp.clone()),
    );

    // A new stable reconciliation can use the same command identity.
    store
        .trash_vault_note(ctx.clone(), &binding, stamp, action, || true)
        .await
        .unwrap();
    assert!(
        store
            .read_vault_note(&ctx, &created.value.note)
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        store
            .vault_observation_for(&ctx, &binding, &created.value.note)
            .await
            .unwrap()
            .is_none()
    );
    runtime.shutdown().await.unwrap();
}

#[tokio::test]
async fn trash_vault_note_preserves_unknown_commit_and_isolates_coalesced_batch() {
    let root = TempDataRoot::new("vault-watch-fence-unknown-and-batch");
    let mut config = CanonicalConfig::local_default(sample_installation_id(31), root.data_root());
    config.writer.max_batch_items = 3;
    let (store, runtime) = CanonicalRuntime::open(config).await.unwrap();
    let ctx = seed_space(&store).await;
    let binding = store
        .bind_vault(
            ctx.clone(),
            ContentDigest::from_bytes([1; 32]),
            ContentDigest::from_bytes([2; 32]),
            None,
            None,
        )
        .await
        .unwrap();

    // 1. A lost commit acknowledgement must stay CommitEffect::Unknown even if
    //    the watcher fence flips immediately after commit.
    let first = store
        .import_vault_note(
            ctx.clone(),
            &binding,
            mutation(&ctx, candidate(51, None, "lost-ack", "body one")),
        )
        .await
        .unwrap();
    let first_obs = store
        .vault_observation_for(&ctx, &binding, &first.value.note)
        .await
        .unwrap()
        .unwrap();
    let checks = Arc::new(AtomicUsize::new(0));
    let writer_checks = Arc::clone(&checks);
    store
        .writer_faults()
        .unwrap()
        .drop_commit_response_once
        .store(true, Ordering::SeqCst);
    let unknown = store
        .trash_vault_note(
            ctx.clone(),
            &binding,
            first_obs,
            mutation(
                &ctx,
                DeleteNote {
                    note: first.value.note.clone(),
                    disposition: DeleteDisposition::Trash,
                },
            ),
            move || writer_checks.fetch_add(1, Ordering::SeqCst) < 3,
        )
        .await;
    assert!(
        matches!(
            unknown,
            Err(PortError::Unavailable(ref failure)) if failure.effect() == CommitEffect::Unknown
        ),
        "lost commit acknowledgement must stay Unknown, got {unknown:?}"
    );
    assert_eq!(checks.load(Ordering::SeqCst), 3);
    assert!(
        store
            .read_vault_note(&ctx, &first.value.note)
            .await
            .unwrap()
            .is_none()
    );

    // 2. When a coalesced batch rolls back on `before_commit`, the fenced slot
    //    gets CursorStale, a peer with a revoked AuthorityGuard keeps its
    //    InvalidAuthority error, and an innocent peer gets retryable NotCommitted.
    let second = store
        .import_vault_note(
            ctx.clone(),
            &binding,
            mutation(&ctx, candidate(52, None, "coalesced-fenced", "body two")),
        )
        .await
        .unwrap();
    let second_obs = store
        .vault_observation_for(&ctx, &binding, &second.value.note)
        .await
        .unwrap()
        .unwrap();
    let peer_lease_active = Arc::new(AtomicBool::new(true));
    let peer_guard_ctx = with_guard(&ctx, Arc::clone(&peer_lease_active));
    let peer_guard_note = sample_note_id(53);
    let peer_normal_note = sample_note_id(54);

    let safe_point = store.acquire_writer_safe_point().await.unwrap();
    let cursor = tokio::spawn({
        let (store, ctx, binding) = (store.clone(), ctx.clone(), binding.clone());
        let target_seq = second.receipt.seq();
        async move {
            store
                .advance_vault_cursor(ctx, &binding, binding.cursor, target_seq)
                .await
        }
    });
    tokio::time::timeout(
        Duration::from_secs(5),
        store.wait_for_writer_safe_point_block_for_test(),
    )
    .await
    .unwrap()
    .unwrap();

    let faults = store.writer_faults().unwrap();
    let batch_checks = Arc::new(AtomicUsize::new(0));
    let batch_checks_cl = Arc::clone(&batch_checks);
    let peer_lease_flip = Arc::clone(&peer_lease_active);

    let (enqueued0, queued0) = tokio::sync::oneshot::channel();
    *faults.single_enqueued_once.lock().unwrap() = Some(enqueued0);
    let slot0 = tokio::spawn({
        let (store, ctx, binding, obs) = (
            store.clone(),
            ctx.clone(),
            binding.clone(),
            second_obs.clone(),
        );
        async move {
            store
                .trash_vault_note(
                    ctx.clone(),
                    &binding,
                    obs,
                    mutation(
                        &ctx,
                        DeleteNote {
                            note: second.value.note,
                            disposition: DeleteDisposition::Trash,
                        },
                    ),
                    move || {
                        let n = batch_checks_cl.fetch_add(1, Ordering::SeqCst);
                        if n == 1 {
                            peer_lease_flip.store(false, Ordering::SeqCst);
                        }
                        n < 2
                    },
                )
                .await
        }
    });
    tokio::time::timeout(Duration::from_secs(5), queued0)
        .await
        .unwrap()
        .unwrap();

    let (enqueued1, queued1) = tokio::sync::oneshot::channel();
    *faults.single_enqueued_once.lock().unwrap() = Some(enqueued1);
    let slot1 = tokio::spawn({
        let (store, ctx) = (store.clone(), peer_guard_ctx);
        async move {
            store
                .create_note(
                    ctx.clone(),
                    mutation(&ctx, candidate(53, None, "peer-guard", "peer one").create),
                )
                .await
        }
    });
    tokio::time::timeout(Duration::from_secs(5), queued1)
        .await
        .unwrap()
        .unwrap();

    let (enqueued2, queued2) = tokio::sync::oneshot::channel();
    *faults.single_enqueued_once.lock().unwrap() = Some(enqueued2);
    let slot2 = tokio::spawn({
        let (store, ctx) = (store.clone(), ctx.clone());
        async move {
            store
                .create_note(
                    ctx.clone(),
                    mutation(&ctx, candidate(54, None, "peer-normal", "peer two").create),
                )
                .await
        }
    });
    tokio::time::timeout(Duration::from_secs(5), queued2)
        .await
        .unwrap()
        .unwrap();

    drop(safe_point);
    cursor.await.unwrap().unwrap();
    let res0 = slot0.await.unwrap();
    let res1 = slot1.await.unwrap();
    let res2 = slot2.await.unwrap();

    assert_validation_err(&res0, ValidationReason::CursorStale);
    assert_validation_err(&res1, ValidationReason::InvalidAuthority);
    assert!(
        matches!(
            res2,
            Err(PortError::Unavailable(ref failure))
                if failure.effect() == CommitEffect::NotCommitted
        ),
        "innocent peer must receive retryable NotCommitted, got {res2:?}"
    );
    assert_eq!(batch_checks.load(Ordering::SeqCst), 3);
    assert_eq!(
        store
            .vault_observation_for(&ctx, &binding, &second_obs.note)
            .await
            .unwrap(),
        Some(second_obs),
    );
    assert!(
        store
            .read_vault_note(&ctx, &peer_guard_note)
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        store
            .read_vault_note(&ctx, &peer_normal_note)
            .await
            .unwrap()
            .is_none()
    );
    runtime.shutdown().await.unwrap();
}

#[tokio::test]
async fn guarded_candidate_handoff_digest_is_scoped_to_root_and_sqlite_path_index_uses_digest() {
    let root = TempDataRoot::new("vault-handoff-digest-root-scope");
    let config = CanonicalConfig::local_default(sample_installation_id(31), root.data_root());
    let (store, runtime) = CanonicalRuntime::open(config).await.unwrap();
    let ctx = seed_space(&store).await;
    let root_a = ContentDigest::from_bytes([1; 32]);
    let root_b = ContentDigest::from_bytes([9; 32]);
    let gen_a1 = store
        .bind_vault(
            ctx.clone(),
            root_a,
            ContentDigest::from_bytes([2; 32]),
            None,
            None,
        )
        .await
        .unwrap();

    let shared_body = "identical headerless template";
    let mut notes = Vec::new();
    for serial in 60u8..80u8 {
        let input = candidate(serial, None, &format!("tpl-{serial}"), shared_body);
        let note = input.create.note.clone();
        store
            .import_vault_note(ctx.clone(), &gen_a1, mutation(&ctx, input))
            .await
            .unwrap();
        notes.push(note);
    }
    for note in notes {
        store
            .delete_note(
                ctx.clone(),
                mutation(
                    &ctx,
                    DeleteNote {
                        note,
                        disposition: DeleteDisposition::Purge,
                    },
                ),
            )
            .await
            .unwrap();
    }

    let copy_path = path("brand-new-copy.md");
    let copy_file = stamp(shared_body, 99);
    // Same root (same generation and rebound generation): headerless digest match is quarantined.
    assert!(
        store
            .vault_candidate_is_quarantined(&ctx, &gen_a1, &copy_path, &copy_file, None)
            .await
            .unwrap()
    );
    let gen_a2 = store
        .bind_vault(
            ctx.clone(),
            root_a,
            ContentDigest::from_bytes([3; 32]),
            Some(gen_a1.generation),
            None,
        )
        .await
        .unwrap();
    assert!(
        store
            .vault_candidate_is_quarantined(&ctx, &gen_a2, &copy_path, &copy_file, None)
            .await
            .unwrap()
    );
    // Claimed candidate is not quarantined by digest alone.
    assert!(
        !store
            .vault_candidate_is_quarantined(
                &ctx,
                &gen_a2,
                &copy_path,
                &copy_file,
                Some(&sample_note_id(100)),
            )
            .await
            .unwrap()
    );
    // Different root: handoffs from root A do not quarantine root B by digest.
    let gen_b1 = store
        .bind_vault(
            ctx.clone(),
            root_b,
            ContentDigest::from_bytes([4; 32]),
            Some(gen_a2.generation),
            None,
        )
        .await
        .unwrap();
    assert!(
        !store
            .vault_candidate_is_quarantined(&ctx, &gen_b1, &copy_path, &copy_file, None)
            .await
            .unwrap()
    );

    // Verify SQLite idx_vault_handoffs_path matches PostgreSQL (path_key_blake3).
    let mut db = root.open_raw_sqlite().await;
    let index_cols: Vec<String> = sqlx::query_scalar(
        "SELECT name FROM pragma_index_info('idx_vault_handoffs_path') ORDER BY seqno",
    )
    .fetch_all(&mut db)
    .await
    .unwrap();
    assert_eq!(
        index_cols,
        ["space_id", "path_key_blake3", "binding_generation"]
    );
    drop(db);
    runtime.shutdown().await.unwrap();
}

#[tokio::test]
async fn vault_observation_no_change_and_put_observation_enforce_handoff_quarantine() {
    let root = TempDataRoot::new("vault-no-change-and-put-quarantine");
    let config = CanonicalConfig::local_default(sample_installation_id(31), root.data_root());
    let (store, runtime) = CanonicalRuntime::open(config).await.unwrap();
    let ctx = seed_space(&store).await;
    let binding = store
        .bind_vault(
            ctx.clone(),
            ContentDigest::from_bytes([1; 32]),
            ContentDigest::from_bytes([2; 32]),
            None,
            None,
        )
        .await
        .unwrap();

    let note_a = store
        .import_vault_note(
            ctx.clone(),
            &binding,
            mutation(&ctx, candidate(70, None, "purged-a", "body a")),
        )
        .await
        .unwrap();
    let obs_a = store
        .vault_observation_for(&ctx, &binding, &note_a.value.note)
        .await
        .unwrap()
        .unwrap();
    let note_b = store
        .import_vault_note(
            ctx.clone(),
            &binding,
            mutation(&ctx, candidate(71, None, "target-b", "body b")),
        )
        .await
        .unwrap();
    let obs_b = store
        .vault_observation_for(&ctx, &binding, &note_b.value.note)
        .await
        .unwrap()
        .unwrap();
    let note_c = store
        .import_vault_note(
            ctx.clone(),
            &binding,
            mutation(&ctx, candidate(72, None, "race-c", "body c")),
        )
        .await
        .unwrap();
    let obs_c = store
        .vault_observation_for(&ctx, &binding, &note_c.value.note)
        .await
        .unwrap()
        .unwrap();

    store
        .delete_note(
            ctx.clone(),
            mutation(
                &ctx,
                DeleteNote {
                    note: note_a.value.note,
                    disposition: DeleteDisposition::Purge,
                },
            ),
        )
        .await
        .unwrap();

    // 1. Carrier NoChange with a quarantined disk_identity must be rejected.
    let quarantined_no_change = VaultFileStamp {
        identity: obs_a.file.identity,
        ..stamp("body b", 73)
    };
    let carrier_req = observation_request(&ctx, &obs_b, &quarantined_no_change, "body b");
    assert!(matches!(
        store
            .accept_vault_observation(
                ctx.clone(),
                &binding,
                obs_b.clone(),
                quarantined_no_change,
                Some(obs_b.note.clone()),
                carrier_req,
            )
            .await,
        Err(PortError::Domain(DomainError::ResourceNotFound))
    ));

    // 2. Planned NoChange racing with a concurrent purge of note C must reject
    //    on the atomic re-check instead of returning NoChange.
    let racing_stamp = VaultFileStamp {
        identity: obs_c.file.identity,
        ..stamp("body b", 74)
    };
    let noop_plan = notarium_syntax::patch::plan(
        "body b",
        ByteSpan::new(0, "body b".len()).unwrap(),
        Vec::new(),
    )
    .unwrap();
    let planned_req = mutation(
        &ctx,
        ExternalObservation {
            note: obs_b.note.clone(),
            base_revision: obs_b.revision.clone(),
            disk_identity: racing_stamp.identity,
            observed_digest: racing_stamp.digest,
            content: ObservedContent::Planned(noop_plan),
        },
    );
    let (entered, waiting) = tokio::sync::oneshot::channel();
    let (release, resume) = tokio::sync::oneshot::channel();
    *store
        .writer_faults()
        .unwrap()
        .planned_observation_pause_once
        .lock()
        .unwrap() = Some(PlannedObservationPause {
        entered,
        release: resume,
    });
    let observing = tokio::spawn({
        let (store, ctx, binding, obs_b) =
            (store.clone(), ctx.clone(), binding.clone(), obs_b.clone());
        async move {
            store
                .accept_vault_observation(
                    ctx,
                    &binding,
                    obs_b.clone(),
                    racing_stamp,
                    Some(obs_b.note),
                    planned_req,
                )
                .await
        }
    });
    tokio::time::timeout(Duration::from_secs(5), waiting)
        .await
        .unwrap()
        .unwrap();
    store
        .delete_note(
            ctx.clone(),
            mutation(
                &ctx,
                DeleteNote {
                    note: note_c.value.note,
                    disposition: DeleteDisposition::Purge,
                },
            ),
        )
        .await
        .unwrap();
    release.send(()).unwrap();
    let raced = observing.await.unwrap();
    assert!(matches!(
        raced,
        Err(PortError::Domain(DomainError::ResourceNotFound))
    ));

    // 3. A clean NoChange still succeeds.
    let clean_stamp = stamp("body b", 75);
    let clean_req = observation_request(&ctx, &obs_b, &clean_stamp, "body b");
    assert!(matches!(
        store
            .accept_vault_observation(
                ctx.clone(),
                &binding,
                obs_b.clone(),
                clean_stamp,
                Some(obs_b.note.clone()),
                clean_req,
            )
            .await
            .unwrap(),
        ExternalObservationResult::NoChange { revision } if revision == obs_b.revision
    ));

    // 4. put_vault_observation must reject an active-generation quarantined disk_identity.
    let mut poisoned_put = obs_b.clone();
    poisoned_put.file.identity = obs_a.file.identity;
    assert_validation_err(
        &store
            .put_vault_observation(
                ctx.clone(),
                &binding,
                Some(obs_b.clone()),
                poisoned_put,
                None,
            )
            .await,
        ValidationReason::CursorStale,
    );
    assert_eq!(
        store
            .vault_observation_for(&ctx, &binding, &obs_b.note)
            .await
            .unwrap(),
        Some(obs_b),
    );
    runtime.shutdown().await.unwrap();
}

#[tokio::test]
async fn write_vault_state_enforces_canonical_effect_guard_and_rejects_confirmed_chat_step() {
    let root = TempDataRoot::new("vault-state-authority-guard");
    let config = CanonicalConfig::local_default(sample_installation_id(31), root.data_root());
    let (store, runtime) = CanonicalRuntime::open(config).await.unwrap();
    let ctx = seed_space(&store).await;

    // 1. Pre-revoked AuthorityGuard is rejected before mutating vault state.
    let revoked_ctx = with_guard(&ctx, Arc::new(AtomicBool::new(false)));
    assert_validation_err(
        &store
            .bind_vault(
                revoked_ctx,
                ContentDigest::from_bytes([1; 32]),
                ContentDigest::from_bytes([2; 32]),
                None,
                None,
            )
            .await,
        ValidationReason::InvalidAuthority,
    );
    assert!(store.vault_binding(&ctx).await.unwrap().is_none());

    // 2. Confirmed chat step is rejected by write_vault_state.
    let reader = EngineAuthContext::for_proposal_human(
        ctx.auth(),
        verified_human(ctx.scope().space_id.clone()),
        ProposalHumanAccess::ReadOnly,
    )
    .unwrap();
    let witness = ChatProposalWitness::attest_canonical(
        ctx.scope().clone(),
        &reader,
        ChatThreadId::from_bytes([7; 16]),
        CommandKey::from_bytes([8; 16]),
        "create_note".into(),
        ConfirmedEffectKind::CreateNote,
        ContentDigest::from_bytes([9; 32]),
        ChatProposalEntryWitness {
            seq: ThreadEntrySeq::new(1).unwrap(),
            revision: RevisionId::from_bytes([10; 16]),
            digest: ContentDigest::from_bytes([11; 32]),
        },
        ChatProposalEntryWitness {
            seq: ThreadEntrySeq::new(2).unwrap(),
            revision: RevisionId::from_bytes([12; 16]),
            digest: ContentDigest::from_bytes([13; 32]),
        },
    )
    .unwrap();
    let confirmed_ctx = ctx
        .clone()
        .with_confirmed_chat_step(witness, &identity(&ctx))
        .unwrap();
    assert_validation_err(
        &store
            .bind_vault(
                confirmed_ctx.clone(),
                ContentDigest::from_bytes([1; 32]),
                ContentDigest::from_bytes([2; 32]),
                None,
                None,
            )
            .await,
        ValidationReason::InvalidAuthority,
    );

    let binding = store
        .bind_vault(
            ctx.clone(),
            ContentDigest::from_bytes([1; 32]),
            ContentDigest::from_bytes([2; 32]),
            None,
            None,
        )
        .await
        .unwrap();
    let created = store
        .create_note(
            ctx.clone(),
            mutation(&ctx, candidate(80, None, "cursor-note", "body").create),
        )
        .await
        .unwrap();
    assert_validation_err(
        &store
            .advance_vault_cursor(
                confirmed_ctx,
                &binding,
                SpaceSeq::ZERO,
                created.receipt.seq(),
            )
            .await,
        ValidationReason::InvalidAuthority,
    );

    // 3. Mid-flight AuthorityGuard revocation inside standalone write_vault_state
    //    rolls back before COMMIT.
    let active = Arc::new(AtomicBool::new(true));
    let guarded_ctx = with_guard(&ctx, Arc::clone(&active));
    let (entered, waiting) = tokio::sync::oneshot::channel();
    let (release, resume) = tokio::sync::oneshot::channel();
    *store
        .writer_faults()
        .unwrap()
        .active_sql_pause_once
        .lock()
        .unwrap() = Some(ActiveSqlPauseGate {
        entered,
        release: resume,
    });
    let advancing = tokio::spawn({
        let (store, binding) = (store.clone(), binding.clone());
        let next_seq = created.receipt.seq();
        async move {
            store
                .advance_vault_cursor(guarded_ctx, &binding, SpaceSeq::ZERO, next_seq)
                .await
        }
    });
    tokio::time::timeout(Duration::from_secs(5), waiting)
        .await
        .unwrap()
        .unwrap();
    active.store(false, Ordering::SeqCst);
    release.send(()).unwrap();
    assert_validation_err(
        &advancing.await.unwrap(),
        ValidationReason::InvalidAuthority,
    );
    assert_eq!(
        store.vault_binding(&ctx).await.unwrap().unwrap().cursor,
        SpaceSeq::ZERO
    );
    runtime.shutdown().await.unwrap();
}

#[tokio::test]
async fn vault_command_replay_rejects_rebound_generation_in_same_incarnation() {
    let root = TempDataRoot::new("vault-command-replay-rebind");
    let config = CanonicalConfig::local_default(sample_installation_id(31), root.data_root());
    let (store, runtime) = CanonicalRuntime::open(config).await.unwrap();
    let ctx = seed_space(&store).await;
    let root_id = ContentDigest::from_bytes([1; 32]);
    let g1 = store
        .bind_vault(
            ctx.clone(),
            root_id,
            ContentDigest::from_bytes([11; 32]),
            None,
            None,
        )
        .await
        .unwrap();
    let live_guard = Arc::new(AtomicBool::new(true));

    // 1. import_vault_note TOCTOU: inflight call passes pre-flight under G1,
    //    original commits under G1, vault rebinds G1 -> G2 in same incarnation,
    //    and the queued replay MUST fail with GenerationMismatch.
    let import_cmd = mutation(&ctx, candidate(90, None, "rebind-import", "import body"));
    let (entered, waiting) = tokio::sync::oneshot::channel();
    let (release, resume) = tokio::sync::oneshot::channel();
    *store
        .writer_faults()
        .unwrap()
        .guarded_admission_pause_once
        .lock()
        .unwrap() = Some(TestPauseGate {
        entered,
        release: resume,
    });
    let inflight_import = tokio::spawn({
        let (store, binding, cmd) = (store.clone(), g1.clone(), import_cmd.clone());
        let guarded = with_guard(&ctx, Arc::clone(&live_guard));
        async move { store.import_vault_note(guarded, &binding, cmd).await }
    });
    tokio::time::timeout(Duration::from_secs(5), waiting)
        .await
        .unwrap()
        .unwrap();
    let first_import = store
        .import_vault_note(ctx.clone(), &g1, import_cmd)
        .await
        .unwrap();
    let g2 = store
        .bind_vault(
            ctx.clone(),
            root_id,
            ContentDigest::from_bytes([12; 32]),
            Some(g1.generation),
            None,
        )
        .await
        .unwrap();
    assert_eq!(g2.scope, g1.scope);
    release.send(()).unwrap();
    assert_validation_err(
        &inflight_import.await.unwrap(),
        ValidationReason::GenerationMismatch,
    );
    assert!(!first_import.replayed);

    // 2. move_vault_note TOCTOU: legitimate replay works under active G2, but
    //    an inflight replay queued before rebind G2 -> G3 is rejected atomically.
    let move_seed = store
        .import_vault_note(
            ctx.clone(),
            &g2,
            mutation(&ctx, candidate(91, None, "rebind-move-src", "move body")),
        )
        .await
        .unwrap();
    let move_obs = store
        .vault_observation_for(&ctx, &g2, &move_seed.value.note)
        .await
        .unwrap()
        .unwrap();
    let move_cmd = mutation(
        &ctx,
        MoveNote {
            note: move_seed.value.note,
            parent: None,
            slug: "rebind-move-dst".into(),
        },
    );
    let (entered, waiting) = tokio::sync::oneshot::channel();
    let (release, resume) = tokio::sync::oneshot::channel();
    *store
        .writer_faults()
        .unwrap()
        .guarded_admission_pause_once
        .lock()
        .unwrap() = Some(TestPauseGate {
        entered,
        release: resume,
    });
    let inflight_move = tokio::spawn({
        let (store, binding, obs, cmd) = (
            store.clone(),
            g2.clone(),
            move_obs.clone(),
            move_cmd.clone(),
        );
        let guarded = with_guard(&ctx, Arc::clone(&live_guard));
        async move {
            store
                .move_vault_note(
                    guarded,
                    &binding,
                    obs,
                    Vec::new(),
                    path("rebind-move-dst.md"),
                    cmd,
                    || true,
                )
                .await
        }
    });
    tokio::time::timeout(Duration::from_secs(5), waiting)
        .await
        .unwrap()
        .unwrap();
    let first_move = store
        .move_vault_note(
            ctx.clone(),
            &g2,
            move_obs.clone(),
            Vec::new(),
            path("rebind-move-dst.md"),
            move_cmd.clone(),
            || true,
        )
        .await
        .unwrap();
    let replayed_move = store
        .move_vault_note(
            ctx.clone(),
            &g2,
            move_obs,
            Vec::new(),
            path("rebind-move-dst.md"),
            move_cmd,
            || true,
        )
        .await
        .unwrap();
    assert!(replayed_move.replayed);
    assert_eq!(replayed_move.receipt, first_move.receipt);
    let g3 = store
        .bind_vault(
            ctx.clone(),
            root_id,
            ContentDigest::from_bytes([13; 32]),
            Some(g2.generation),
            None,
        )
        .await
        .unwrap();
    assert_eq!(g3.scope, g2.scope);
    release.send(()).unwrap();
    assert_validation_err(
        &inflight_move.await.unwrap(),
        ValidationReason::GenerationMismatch,
    );

    // 3. trash_vault_note TOCTOU: legitimate replay works under G3,
    //    but an inflight replay queued before rebind G3 -> G4 is rejected.
    let trash_seed = store
        .import_vault_note(
            ctx.clone(),
            &g3,
            mutation(&ctx, candidate(92, None, "rebind-trash", "trash body")),
        )
        .await
        .unwrap();
    let trash_obs = store
        .vault_observation_for(&ctx, &g3, &trash_seed.value.note)
        .await
        .unwrap()
        .unwrap();
    let trash_cmd = mutation(
        &ctx,
        DeleteNote {
            note: trash_seed.value.note,
            disposition: DeleteDisposition::Trash,
        },
    );
    let (entered, waiting) = tokio::sync::oneshot::channel();
    let (release, resume) = tokio::sync::oneshot::channel();
    *store
        .writer_faults()
        .unwrap()
        .guarded_admission_pause_once
        .lock()
        .unwrap() = Some(TestPauseGate {
        entered,
        release: resume,
    });
    let inflight_trash = tokio::spawn({
        let (store, binding, obs, cmd) = (
            store.clone(),
            g3.clone(),
            trash_obs.clone(),
            trash_cmd.clone(),
        );
        let guarded = with_guard(&ctx, Arc::clone(&live_guard));
        async move {
            store
                .trash_vault_note(guarded, &binding, obs, cmd, || true)
                .await
        }
    });
    tokio::time::timeout(Duration::from_secs(5), waiting)
        .await
        .unwrap()
        .unwrap();
    let first_trash = store
        .trash_vault_note(
            ctx.clone(),
            &g3,
            trash_obs.clone(),
            trash_cmd.clone(),
            || true,
        )
        .await
        .unwrap();
    let replayed_trash = store
        .trash_vault_note(ctx.clone(), &g3, trash_obs, trash_cmd, || true)
        .await
        .unwrap();
    assert!(replayed_trash.replayed);
    assert_eq!(replayed_trash.receipt, first_trash.receipt);
    let g4 = store
        .bind_vault(
            ctx.clone(),
            root_id,
            ContentDigest::from_bytes([14; 32]),
            Some(g3.generation),
            None,
        )
        .await
        .unwrap();
    assert_eq!(g4.scope, g3.scope);
    release.send(()).unwrap();
    assert_validation_err(
        &inflight_trash.await.unwrap(),
        ValidationReason::GenerationMismatch,
    );
    runtime.shutdown().await.unwrap();
}

#[tokio::test]
async fn vault_publication_ids_paginates_bounded_union_and_ignores_tombstones() {
    let root = TempDataRoot::new("vault-publication-ids-union");
    let config = CanonicalConfig::local_default(sample_installation_id(31), root.data_root());
    let (store, runtime) = CanonicalRuntime::open(config).await.unwrap();
    let ctx = seed_space(&store).await;
    let binding = store
        .bind_vault(
            ctx.clone(),
            ContentDigest::from_bytes([1; 32]),
            ContentDigest::from_bytes([2; 32]),
            None,
            None,
        )
        .await
        .unwrap();

    // Seed purged and unobserved-trashed tombstones that must never appear.
    for serial in 100u8..125u8 {
        let created = store
            .create_note(
                ctx.clone(),
                mutation(
                    &ctx,
                    candidate(serial, None, &format!("tomb-{serial}"), "tomb body").create,
                ),
            )
            .await
            .unwrap();
        let disposition = if serial < 120 {
            DeleteDisposition::Purge
        } else {
            DeleteDisposition::Trash
        };
        store
            .delete_note(
                ctx.clone(),
                mutation(
                    &ctx,
                    DeleteNote {
                        note: created.value.note,
                        disposition,
                    },
                ),
            )
            .await
            .unwrap();
    }

    // Active observed, active unobserved, and trashed observed notes.
    let active_obs_1 = store
        .import_vault_note(
            ctx.clone(),
            &binding,
            mutation(&ctx, candidate(130, None, "active-obs-1", "a1")),
        )
        .await
        .unwrap()
        .value
        .note;
    let active_obs_2 = store
        .import_vault_note(
            ctx.clone(),
            &binding,
            mutation(&ctx, candidate(131, None, "active-obs-2", "a2")),
        )
        .await
        .unwrap()
        .value
        .note;
    let active_unobs_1 = store
        .create_note(
            ctx.clone(),
            mutation(&ctx, candidate(132, None, "active-unobs-1", "u1").create),
        )
        .await
        .unwrap()
        .value
        .note;
    let active_unobs_2 = store
        .create_note(
            ctx.clone(),
            mutation(&ctx, candidate(133, None, "active-unobs-2", "u2").create),
        )
        .await
        .unwrap()
        .value
        .note;
    let trashed_obs_1 = store
        .import_vault_note(
            ctx.clone(),
            &binding,
            mutation(&ctx, candidate(134, None, "trashed-obs-1", "t1")),
        )
        .await
        .unwrap()
        .value
        .note;
    let trashed_obs_2 = store
        .import_vault_note(
            ctx.clone(),
            &binding,
            mutation(&ctx, candidate(135, None, "trashed-obs-2", "t2")),
        )
        .await
        .unwrap()
        .value
        .note;
    for note in [&trashed_obs_1, &trashed_obs_2] {
        store
            .delete_note(
                ctx.clone(),
                mutation(
                    &ctx,
                    DeleteNote {
                        note: note.clone(),
                        disposition: DeleteDisposition::Trash,
                    },
                ),
            )
            .await
            .unwrap();
    }

    let collect_all = |query_ctx: SpaceContext| {
        let (store, binding) = (store.clone(), binding.clone());
        async move {
            let mut all = Vec::new();
            let mut after: Option<NoteId> = None;
            loop {
                let page = store
                    .vault_publication_ids(&query_ctx, &binding, after.as_ref(), 2)
                    .await
                    .unwrap();
                assert!(page.len() <= 2);
                if page.is_empty() {
                    break;
                }
                after = page.last().cloned();
                all.extend(page);
            }
            all
        }
    };

    let mut expected_all = vec![
        active_obs_1.clone(),
        active_obs_2.clone(),
        active_unobs_1,
        active_unobs_2,
        trashed_obs_1.clone(),
        trashed_obs_2.clone(),
    ];
    expected_all.sort();
    assert_eq!(collect_all(ctx.clone()).await, expected_all);

    // When read classes hide UserDoc and EncryptedNote, only previously observed
    // notes are returned so the vault can withdraw them.
    let hidden = ctx
        .clone()
        .restrict_read_classes(&BTreeSet::from([DocClass::Skill]))
        .unwrap();
    let mut expected_observed = vec![active_obs_1, active_obs_2, trashed_obs_1, trashed_obs_2];
    expected_observed.sort();
    assert_eq!(collect_all(hidden).await, expected_observed);
    let encrypted_only = ctx
        .clone()
        .restrict_read_classes(&BTreeSet::from([DocClass::EncryptedNote]))
        .unwrap();
    assert_eq!(collect_all(encrypted_only).await, expected_observed);
    let plain_only = ctx
        .restrict_read_classes(&BTreeSet::from([DocClass::UserDoc]))
        .unwrap();
    assert_eq!(collect_all(plain_only).await, expected_all);

    runtime.shutdown().await.unwrap();
}

#[tokio::test]
async fn rejected_batch_does_not_trigger_visibility_commit_or_refresh() {
    let root = TempDataRoot::new("vault-rejected-batch-visibility");
    let mut config = CanonicalConfig::local_default(sample_installation_id(31), root.data_root());
    config.writer.max_batch_items = 2;
    let (store, runtime) = CanonicalRuntime::open(config).await.unwrap();
    let ctx = seed_space(&store).await;
    let binding = store
        .bind_vault(
            ctx.clone(),
            ContentDigest::from_bytes([1; 32]),
            ContentDigest::from_bytes([2; 32]),
            None,
            None,
        )
        .await
        .unwrap();
    let first = store
        .import_vault_note(
            ctx.clone(),
            &binding,
            mutation(&ctx, candidate(140, None, "fenced-vis", "body")),
        )
        .await
        .unwrap();
    let first_obs = store
        .vault_observation_for(&ctx, &binding, &first.value.note)
        .await
        .unwrap()
        .unwrap();

    let live = store
        .admit_projection_space(&maintenance_ctx(ServicePurpose::Projection), ctx.scope())
        .await
        .unwrap();
    assert_eq!(live.try_read().unwrap().head(), first.receipt.seq());

    let (mut observed_commit, resume) = store.pause_next_visibility_commit_for_test();

    // Hold a safe point so the fenced trash and peer create coalesce into one batch.
    let safe_point = store.acquire_writer_safe_point().await.unwrap();
    let cursor = tokio::spawn({
        let (store, ctx, binding) = (store.clone(), ctx.clone(), binding.clone());
        let target_seq = first.receipt.seq();
        async move {
            store
                .advance_vault_cursor(ctx, &binding, binding.cursor, target_seq)
                .await
        }
    });
    tokio::time::timeout(
        Duration::from_secs(5),
        store.wait_for_writer_safe_point_block_for_test(),
    )
    .await
    .unwrap()
    .unwrap();

    let faults = store.writer_faults().unwrap();
    let checks = Arc::new(AtomicUsize::new(0));
    let checks_cl = Arc::clone(&checks);

    let (enqueued0, queued0) = tokio::sync::oneshot::channel();
    *faults.single_enqueued_once.lock().unwrap() = Some(enqueued0);
    let slot0 = tokio::spawn({
        let (store, ctx, binding, obs) = (
            store.clone(),
            ctx.clone(),
            binding.clone(),
            first_obs.clone(),
        );
        let note = first.value.note.clone();
        async move {
            store
                .trash_vault_note(
                    ctx.clone(),
                    &binding,
                    obs,
                    mutation(
                        &ctx,
                        DeleteNote {
                            note,
                            disposition: DeleteDisposition::Trash,
                        },
                    ),
                    move || checks_cl.fetch_add(1, Ordering::SeqCst) < 2,
                )
                .await
        }
    });
    tokio::time::timeout(Duration::from_secs(5), queued0)
        .await
        .unwrap()
        .unwrap();

    let (enqueued1, queued1) = tokio::sync::oneshot::channel();
    *faults.single_enqueued_once.lock().unwrap() = Some(enqueued1);
    let slot1 = tokio::spawn({
        let (store, ctx) = (store.clone(), ctx.clone());
        async move {
            store
                .create_note(
                    ctx.clone(),
                    mutation(&ctx, candidate(141, None, "peer-vis", "peer body").create),
                )
                .await
        }
    });
    tokio::time::timeout(Duration::from_secs(5), queued1)
        .await
        .unwrap()
        .unwrap();

    drop(safe_point);
    tokio::time::timeout(Duration::from_secs(5), cursor)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    let res0 = tokio::time::timeout(Duration::from_secs(5), slot0)
        .await
        .unwrap()
        .unwrap();
    let res1 = tokio::time::timeout(Duration::from_secs(5), slot1)
        .await
        .unwrap()
        .unwrap();
    assert_validation_err(&res0, ValidationReason::CursorStale);
    assert!(matches!(
        res1,
        Err(PortError::Unavailable(ref failure))
            if failure.effect() == CommitEffect::NotCommitted
    ));
    assert!(
        matches!(
            observed_commit.try_recv(),
            Err(tokio::sync::oneshot::error::TryRecvError::Empty)
        ),
        "rolled-back coalesced batch must not enter visibility commit pause"
    );
    {
        let view = live.try_read().unwrap();
        assert_eq!(view.head(), first.receipt.seq());
        assert!(matches!(
            view.classify(&ctx, &first.value.note, true, Default::default())
                .unwrap(),
            notarium_canonical::LiveNoteStatus::ActiveVisible(_)
        ));
    }

    // A single-item rolled-back failure must also bypass visibility commit pause.
    let missing = tokio::time::timeout(
        Duration::from_secs(5),
        store.delete_note(
            ctx.clone(),
            mutation(
                &ctx,
                DeleteNote {
                    note: sample_note_id(142),
                    disposition: DeleteDisposition::Trash,
                },
            ),
        ),
    )
    .await
    .unwrap();
    assert!(matches!(
        missing,
        Err(PortError::Domain(DomainError::ResourceNotFound))
    ));
    assert!(matches!(
        observed_commit.try_recv(),
        Err(tokio::sync::oneshot::error::TryRecvError::Empty)
    ));

    // A real commit still arms and fires the visibility pause and advances the fence.
    let committing = tokio::spawn({
        let (store, ctx) = (store.clone(), ctx.clone());
        async move {
            store
                .create_note(
                    ctx.clone(),
                    mutation(
                        &ctx,
                        candidate(143, None, "real-commit", "committed").create,
                    ),
                )
                .await
        }
    });
    tokio::time::timeout(Duration::from_secs(5), observed_commit)
        .await
        .unwrap()
        .unwrap();
    resume.send(()).unwrap();
    let committed = committing.await.unwrap().unwrap();
    assert_eq!(live.try_read().unwrap().head(), committed.receipt.seq());

    runtime.shutdown().await.unwrap();
}

#[tokio::test]
async fn vault_read_budget_exhaustion_and_cancellation_do_not_return_internal() {
    let root = TempDataRoot::new("vault-read-budget-errors");
    let config = CanonicalConfig::local_default(sample_installation_id(31), root.data_root());
    let (store, runtime) = CanonicalRuntime::open(config).await.unwrap();
    let ctx = seed_space(&store).await;
    let folder = sample_folder_id(1);

    let mut cancelled_ctx = ctx.clone();
    cancelled_ctx.budget.cancellation = Cancellation::default();
    cancelled_ctx.budget.cancellation.cancel();
    let cancelled_head = store.vault_head(&cancelled_ctx).await;
    assert!(
        matches!(
            cancelled_head,
            Err(PortError::Cancelled(ref failure))
                if failure.effect() == CommitEffect::NotCommitted
        ),
        "expected Cancelled(NotCommitted), got {cancelled_head:?}"
    );
    let cancelled_binding = store.vault_binding(&cancelled_ctx).await;
    assert!(
        matches!(
            cancelled_binding,
            Err(PortError::Cancelled(ref failure))
                if failure.effect() == CommitEffect::NotCommitted
        ),
        "expected Cancelled(NotCommitted), got {cancelled_binding:?}"
    );

    let mut expired_ctx = ctx.clone();
    expired_ctx.budget.cancellation = Cancellation::default();
    expired_ctx.budget.remaining = Duration::ZERO;
    let expired_head = store.vault_head(&expired_ctx).await;
    assert!(
        matches!(
            expired_head,
            Err(PortError::DeadlineExceeded(ref failure))
                if failure.effect() == CommitEffect::NotCommitted
        ),
        "expected DeadlineExceeded(NotCommitted), got {expired_head:?}"
    );
    let expired_children = store
        .vault_folder_children(&expired_ctx, &folder, None, 64)
        .await;
    assert!(
        matches!(
            expired_children,
            Err(PortError::DeadlineExceeded(ref failure))
                if failure.effect() == CommitEffect::NotCommitted
        ),
        "expected DeadlineExceeded(NotCommitted), got {expired_children:?}"
    );
    let expired_notes = store
        .vault_folder_notes(&expired_ctx, &folder, None, 64)
        .await;
    assert!(
        matches!(
            expired_notes,
            Err(PortError::DeadlineExceeded(ref failure))
                if failure.effect() == CommitEffect::NotCommitted
        ),
        "expected DeadlineExceeded(NotCommitted), got {expired_notes:?}"
    );

    runtime.shutdown().await.unwrap();
}

#[tokio::test]
async fn vault_folder_children_and_notes_paginate_filter_and_use_indexes() {
    let root = TempDataRoot::new("vault-folder-traversal-sqlite");
    let config = CanonicalConfig::local_default(sample_installation_id(31), root.data_root());
    let (space_id, parent_folder) = vault_folder_traversal_roundtrip(config).await;

    let mut db = root.open_raw_sqlite().await;
    for analyzed in [false, true] {
        if analyzed {
            sqlx::query("ANALYZE").execute(&mut db).await.unwrap();
        }
        let children_explain = format!(
            "EXPLAIN QUERY PLAN {}",
            notarium_canonical::vault::SQLITE_VAULT_FOLDER_CHILDREN_SQL
        );
        let children_plan: Vec<(i64, i64, i64, String)> =
            sqlx::query_as(sqlx::AssertSqlSafe(children_explain))
                .bind(space_id.as_str())
                .bind(parent_folder.as_str())
                .bind("")
                .bind(64i64)
                .fetch_all(&mut db)
                .await
                .unwrap();
        let children_plan_text = children_plan
            .into_iter()
            .map(|(_, _, _, detail)| detail)
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            children_plan_text.contains("idx_folder_heads_parent_lifecycle"),
            "SQLite vault_folder_children (analyzed={analyzed}) must use idx_folder_heads_parent_lifecycle:\n{children_plan_text}"
        );
        assert!(
            !children_plan_text
                .to_ascii_uppercase()
                .contains("TEMP B-TREE"),
            "SQLite vault_folder_children (analyzed={analyzed}) must not use TEMP B-TREE:\n{children_plan_text}"
        );

        let notes_explain = format!(
            "EXPLAIN QUERY PLAN {}",
            notarium_canonical::vault::SQLITE_VAULT_FOLDER_NOTES_SQL
        );
        let notes_plan: Vec<(i64, i64, i64, String)> =
            sqlx::query_as(sqlx::AssertSqlSafe(notes_explain))
                .bind(space_id.as_str())
                .bind(parent_folder.as_str())
                .bind("")
                .bind(1i32)
                .bind(1i32)
                .bind(1i32)
                .bind(64i64)
                .fetch_all(&mut db)
                .await
                .unwrap();
        let notes_plan_text = notes_plan
            .into_iter()
            .map(|(_, _, _, detail)| detail)
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            notes_plan_text.contains("idx_note_heads_parent_lifecycle"),
            "SQLite vault_folder_notes (analyzed={analyzed}) must use idx_note_heads_parent_lifecycle:\n{notes_plan_text}"
        );
        assert!(
            !notes_plan_text.to_ascii_uppercase().contains("TEMP B-TREE"),
            "SQLite vault_folder_notes (analyzed={analyzed}) must not use TEMP B-TREE:\n{notes_plan_text}"
        );
    }
    drop(db);
}

#[tokio::test]
async fn postgres_vault_folder_children_and_notes_paginate_and_filter() {
    use sqlx::Connection as _;

    let fixtures = StorageTestFixtures::load_required();
    let schema = fixtures.fresh_pg_schema();
    let config = fixtures
        .open_pg_s3_config(sample_installation_id(31), &schema)
        .await;
    let (space_id, parent_folder) = vault_folder_traversal_roundtrip(config).await;

    let mut conn = fixtures.open_raw_pg().await;
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "SET search_path TO \"{schema}\""
    )))
    .execute(&mut conn)
    .await
    .unwrap();
    sqlx::query("ANALYZE folder_heads")
        .execute(&mut conn)
        .await
        .unwrap();
    sqlx::query("ANALYZE note_heads")
        .execute(&mut conn)
        .await
        .unwrap();
    sqlx::query("SET enable_seqscan = off")
        .execute(&mut conn)
        .await
        .unwrap();

    let children_explain = format!(
        "EXPLAIN (COSTS OFF) {}",
        notarium_canonical::vault::PG_VAULT_FOLDER_CHILDREN_SQL
    );
    let children_plan: Vec<String> = sqlx::query_scalar(sqlx::AssertSqlSafe(children_explain))
        .bind(space_id.as_str())
        .bind(parent_folder.as_str())
        .bind("")
        .bind(2i64)
        .fetch_all(&mut conn)
        .await
        .unwrap();
    let children_plan_text = children_plan.join("\n");
    assert!(
        children_plan_text.contains("idx_folder_heads_parent_lifecycle"),
        "PostgreSQL vault_folder_children must use idx_folder_heads_parent_lifecycle:\n{children_plan_text}"
    );
    assert!(
        !children_plan_text.contains("Sort"),
        "PostgreSQL vault_folder_children must not require Sort:\n{children_plan_text}"
    );

    let notes_explain = format!(
        "EXPLAIN (COSTS OFF) {}",
        notarium_canonical::vault::PG_VAULT_FOLDER_NOTES_SQL
    );
    let notes_plan: Vec<String> = sqlx::query_scalar(sqlx::AssertSqlSafe(notes_explain))
        .bind(space_id.as_str())
        .bind(parent_folder.as_str())
        .bind("")
        .bind(1i32)
        .bind(1i32)
        .bind(1i32)
        .bind(2i64)
        .fetch_all(&mut conn)
        .await
        .unwrap();
    let notes_plan_text = notes_plan.join("\n");
    assert!(
        notes_plan_text.contains("idx_note_heads_parent_lifecycle"),
        "PostgreSQL vault_folder_notes must use idx_note_heads_parent_lifecycle:\n{notes_plan_text}"
    );
    assert!(
        !notes_plan_text.contains("Sort"),
        "PostgreSQL vault_folder_notes must not require Sort:\n{notes_plan_text}"
    );

    conn.close().await.unwrap();
    fixtures.drop_pg_schema(&schema).await;
}

async fn vault_folder_traversal_roundtrip(config: CanonicalConfig) -> (SpaceId, FolderId) {
    let (store, runtime) = CanonicalRuntime::open(config).await.unwrap();
    let ctx = seed_space(&store).await;
    let binding = store
        .bind_vault(
            ctx.clone(),
            ContentDigest::from_bytes([1; 32]),
            ContentDigest::from_bytes([2; 32]),
            None,
            None,
        )
        .await
        .unwrap();

    let parent_folder = store
        .resolve_vault_folder(
            ctx.clone(),
            &binding,
            None,
            "tree-parent",
            DocClass::UserDoc,
        )
        .await
        .unwrap();
    let child_a = store
        .resolve_vault_folder(
            ctx.clone(),
            &binding,
            Some(parent_folder.clone()),
            "tree-child-a",
            DocClass::UserDoc,
        )
        .await
        .unwrap();
    let child_b = store
        .resolve_vault_folder(
            ctx.clone(),
            &binding,
            Some(parent_folder.clone()),
            "tree-child-b",
            DocClass::UserDoc,
        )
        .await
        .unwrap();
    let child_c = store
        .resolve_vault_folder(
            ctx.clone(),
            &binding,
            Some(parent_folder.clone()),
            "tree-child-c",
            DocClass::UserDoc,
        )
        .await
        .unwrap();
    let trashed_folder = store
        .resolve_vault_folder(
            ctx.clone(),
            &binding,
            Some(parent_folder.clone()),
            "tree-trashed",
            DocClass::UserDoc,
        )
        .await
        .unwrap();
    let active_under_trashed = store
        .resolve_vault_folder(
            ctx.clone(),
            &binding,
            Some(trashed_folder.clone()),
            "active-below-trashed",
            DocClass::UserDoc,
        )
        .await
        .unwrap();

    let armor = include_str!("../../notarium-syntax/tests/fixtures/age-v1.asc");
    let encrypted =
        format!("---\nclass: encrypted-note\n---\n\n\x60\x60\x60age\n{armor}\x60\x60\x60\n");
    let u1 = sample_note_id(150);
    let u2 = sample_note_id(151);
    let u3 = sample_note_id(152);
    let e1 = sample_note_id(153);
    let s1 = sample_note_id(154);
    let s2 = sample_note_id(155);
    let trashed_note = sample_note_id(156);
    let in_trashed_folder = sample_note_id(157);
    let in_child_a = sample_note_id(158);
    let in_active_under_trashed = sample_note_id(159);

    for (note, parent, slug, class, carrier) in [
        (
            u1.clone(),
            parent_folder.clone(),
            "u1",
            DocClass::UserDoc,
            "user one".to_owned(),
        ),
        (
            u2.clone(),
            parent_folder.clone(),
            "u2",
            DocClass::UserDoc,
            "user two".to_owned(),
        ),
        (
            u3.clone(),
            parent_folder.clone(),
            "u3",
            DocClass::UserDoc,
            "user three".to_owned(),
        ),
        (
            e1.clone(),
            parent_folder.clone(),
            "e1",
            DocClass::EncryptedNote,
            encrypted,
        ),
        (
            s1.clone(),
            parent_folder.clone(),
            "s1",
            DocClass::Skill,
            "---\nclass: skill\ntitle: Skill One\n---\n# Skill One\n".to_owned(),
        ),
        (
            s2.clone(),
            parent_folder.clone(),
            "s2",
            DocClass::Skill,
            "---\nclass: skill\ntitle: Skill Two\n---\n# Skill Two\n".to_owned(),
        ),
        (
            trashed_note.clone(),
            parent_folder.clone(),
            "trashed-note",
            DocClass::UserDoc,
            "trashed".to_owned(),
        ),
        (
            in_trashed_folder.clone(),
            trashed_folder.clone(),
            "under-trashed",
            DocClass::UserDoc,
            "under trashed folder".to_owned(),
        ),
        (
            in_child_a.clone(),
            child_a.clone(),
            "in-child-a",
            DocClass::UserDoc,
            "in child a".to_owned(),
        ),
        (
            in_active_under_trashed.clone(),
            active_under_trashed.clone(),
            "in-active-under-trashed",
            DocClass::UserDoc,
            "in active child under trashed folder".to_owned(),
        ),
    ] {
        store
            .create_note(
                ctx.clone(),
                mutation(
                    &ctx,
                    CreateNote {
                        folder_page: false,
                        note,
                        parent: Some(parent),
                        slug: slug.into(),
                        class,
                        carrier,
                    },
                ),
            )
            .await
            .unwrap();
    }
    store
        .delete_note(
            ctx.clone(),
            mutation(
                &ctx,
                DeleteNote {
                    note: trashed_note,
                    disposition: DeleteDisposition::Trash,
                },
            ),
        )
        .await
        .unwrap();
    let trashed_folder_meta = store
        .vault_folder_at(&ctx, &binding, Some(&parent_folder), "tree-trashed")
        .await
        .unwrap()
        .unwrap();
    store
        .set_folder_lifecycle(
            ctx.scope(),
            LeaseEpoch::new(1).unwrap(),
            &trashed_folder_meta.id,
            &trashed_folder_meta.revision,
            notarium_core::model::Lifecycle::Trashed,
            ctx.auth().principal(),
            None,
        )
        .await
        .unwrap();

    // Limit bounds validation on both folder-traversal queries.
    for bad_limit in [0u16, 257] {
        assert_validation_err(
            &store
                .vault_folder_children(&ctx, &parent_folder, None, bad_limit)
                .await,
            ValidationReason::InvalidLimit,
        );
        assert_validation_err(
            &store
                .vault_folder_notes(&ctx, &parent_folder, None, bad_limit)
                .await,
            ValidationReason::InvalidLimit,
        );
    }

    // Multi-page keyset pagination of direct active child folders excludes trashed children.
    let mut collected_children = Vec::new();
    let mut after_folder: Option<FolderId> = None;
    let mut folder_pages = 0usize;
    loop {
        let page = store
            .vault_folder_children(&ctx, &parent_folder, after_folder.as_ref(), 2)
            .await
            .unwrap();
        assert!(page.len() <= 2);
        if page.is_empty() {
            break;
        }
        folder_pages += 1;
        after_folder = page.last().cloned();
        collected_children.extend(page);
    }
    assert_eq!(folder_pages, 2);
    assert!(collected_children.windows(2).all(|w| w[0] < w[1]));
    let mut expected_children = vec![child_a.clone(), child_b, child_c];
    expected_children.sort();
    assert_eq!(collected_children, expected_children);

    // Multi-page keyset pagination of direct active notes excludes trashed and descendant notes.
    let mut collected_notes = Vec::new();
    let mut after_note: Option<NoteId> = None;
    let mut note_pages = 0usize;
    loop {
        let page = store
            .vault_folder_notes(&ctx, &parent_folder, after_note.as_ref(), 2)
            .await
            .unwrap();
        assert!(page.len() <= 2);
        if page.is_empty() {
            break;
        }
        note_pages += 1;
        after_note = page.last().map(|(id, _)| id.clone());
        collected_notes.extend(page);
    }
    assert_eq!(note_pages, 3);
    assert!(collected_notes.windows(2).all(|w| w[0].0 < w[1].0));
    let mut expected_direct = vec![
        (u1, DocClass::UserDoc),
        (u2, DocClass::UserDoc),
        (u3, DocClass::UserDoc),
        (e1, DocClass::EncryptedNote),
        (s1.clone(), DocClass::Skill),
        (s2.clone(), DocClass::Skill),
    ];
    expected_direct.sort_by(|a, b| a.0.cmp(&b.0));
    assert_eq!(collected_notes, expected_direct);
    assert_eq!(
        store
            .vault_folder_notes(&ctx, &child_a, None, 64)
            .await
            .unwrap(),
        vec![(in_child_a, DocClass::UserDoc)]
    );

    // SQL-side class filtering must not stop early when earlier pages contain filtered classes.
    let skills_only = ctx
        .clone()
        .restrict_read_classes(&BTreeSet::from([DocClass::Skill]))
        .unwrap();
    let mut expected_skills = vec![(s1, DocClass::Skill), (s2, DocClass::Skill)];
    expected_skills.sort_by(|a, b| a.0.cmp(&b.0));
    let first_skill_page = store
        .vault_folder_notes(&skills_only, &parent_folder, None, 2)
        .await
        .unwrap();
    assert_eq!(first_skill_page, expected_skills);
    let next_skill_page = store
        .vault_folder_notes(
            &skills_only,
            &parent_folder,
            first_skill_page.last().map(|(id, _)| id),
            2,
        )
        .await
        .unwrap();
    assert!(next_skill_page.is_empty());

    let no_vault_classes = ctx
        .clone()
        .restrict_read_classes(&BTreeSet::from([DocClass::AgentMemory]))
        .unwrap();
    assert!(
        store
            .vault_folder_notes(&no_vault_classes, &parent_folder, None, 64)
            .await
            .unwrap()
            .is_empty()
    );

    // A trashed root still exposes its direct active children and active notes for withdrawal.
    assert_eq!(
        store
            .vault_folder_children(&ctx, &trashed_folder, None, 64)
            .await
            .unwrap(),
        vec![active_under_trashed.clone()]
    );
    assert_eq!(
        store
            .vault_folder_notes(&ctx, &trashed_folder, None, 64)
            .await
            .unwrap(),
        vec![(in_trashed_folder, DocClass::UserDoc)]
    );
    assert_eq!(
        store
            .vault_folder_notes(&ctx, &active_under_trashed, None, 64)
            .await
            .unwrap(),
        vec![(in_active_under_trashed, DocClass::UserDoc)]
    );

    // SpaceKind::Instance exposes only DocClass::Skill even when the actor grant carries all classes.
    let instance_root = sample_folder_id(32);
    let instance_rec = store
        .create_space(CreateSpaceSpec {
            space_id: sample_space_id(32),
            incarnation: sample_incarnation(32),
            root_folder_id: instance_root.clone(),
            slug: "vault-instance-test".into(),
            kind: SpaceKind::Instance,
            owner: sample_principal_id(31),
            active_epoch: LeaseEpoch::new(1).unwrap(),
            initial_last_seq: SpaceSeq::ZERO,
            created_at: None,
        })
        .await
        .unwrap();
    let instance_admin_ctx = SpaceContext::new(
        EngineAuthContext::for_human(
            verified_human(instance_rec.scope.space_id.clone())
                .with_instance_space(Some(instance_rec.scope.space_id.clone())),
        ),
        instance_rec.scope.clone(),
        CallBudget {
            request: RequestId::from_bytes(random_bytes_16()),
            cancellation: Default::default(),
            remaining: Duration::from_secs(10),
        },
    )
    .unwrap();
    let instance_ctx = SpaceContext::new(
        EngineAuthContext::for_human(verified_human(instance_rec.scope.space_id.clone())),
        instance_rec.scope,
        CallBudget {
            request: RequestId::from_bytes(random_bytes_16()),
            cancellation: Default::default(),
            remaining: Duration::from_secs(10),
        },
    )
    .unwrap();
    let instance_binding = store
        .bind_vault(
            instance_admin_ctx.clone(),
            ContentDigest::from_bytes([32; 32]),
            ContentDigest::from_bytes([33; 32]),
            None,
            None,
        )
        .await
        .unwrap();
    assert!(matches!(
        store
            .resolve_vault_folder(
                instance_admin_ctx.clone(),
                &instance_binding,
                None,
                "instance-child",
                DocClass::UserDoc,
            )
            .await,
        Err(PortError::Domain(DomainError::SpaceReadOnly))
    ));
    let instance_child = FolderId::from_bytes([167; 16]);
    store
        .create_folder(CreateFolderSpec {
            scope: instance_admin_ctx.scope().clone(),
            active_epoch: instance_rec.active_epoch,
            folder_id: instance_child.clone(),
            parent: None,
            slug: "instance-child".into(),
            display_name: "instance-child".into(),
            is_project: false,
            project_slug: None,
            actor: instance_admin_ctx.auth().principal().clone(),
            timestamp: None,
        })
        .await
        .unwrap();
    let instance_skill = sample_note_id(166);
    store
        .create_note(
            instance_ctx.clone(),
            mutation(
                &instance_ctx,
                CreateNote {
                    folder_page: false,
                    note: instance_skill.clone(),
                    parent: None,
                    slug: "instance-skill".into(),
                    class: DocClass::Skill,
                    carrier: "---\nclass: skill\ntitle: Instance Skill\n---\n# Instance Skill\n"
                        .to_owned(),
                },
            ),
        )
        .await
        .unwrap();
    assert_eq!(
        store
            .vault_folder_notes(&instance_ctx, &instance_root, None, 64)
            .await
            .unwrap(),
        vec![(instance_skill, DocClass::Skill)]
    );
    assert_eq!(
        store
            .vault_folder_children(&instance_ctx, &instance_root, None, 64)
            .await
            .unwrap(),
        vec![instance_child]
    );
    let instance_non_skill = instance_ctx
        .clone()
        .restrict_read_classes(&BTreeSet::from([
            DocClass::UserDoc,
            DocClass::EncryptedNote,
        ]))
        .unwrap();
    assert!(matches!(
        store
            .vault_folder_notes(&instance_non_skill, &instance_root, None, 64)
            .await,
        Err(PortError::Domain(DomainError::ResourceNotFound))
    ));
    assert!(matches!(
        store
            .vault_folder_children(&instance_non_skill, &instance_root, None, 64)
            .await,
        Err(PortError::Domain(DomainError::ResourceNotFound))
    ));
    assert!(matches!(
        store.vault_binding(&instance_non_skill).await,
        Err(PortError::Domain(DomainError::ResourceNotFound))
    ));
    assert!(matches!(
        store
            .bind_vault(
                instance_non_skill.clone(),
                ContentDigest::from_bytes([34; 32]),
                ContentDigest::from_bytes([35; 32]),
                None,
                None,
            )
            .await,
        Err(PortError::Domain(DomainError::ResourceNotFound))
    ));

    let space_id = ctx.scope().space_id.clone();
    runtime.shutdown().await.unwrap();
    (space_id, parent_folder)
}

#[tokio::test]
async fn vault_quarantine_rejects_prior_generation_and_handoff_identities() {
    let root = TempDataRoot::new("vault-quarantine-identities");
    let config = CanonicalConfig::local_default(sample_installation_id(31), root.data_root());
    let (store, runtime) = CanonicalRuntime::open(config).await.unwrap();
    let ctx = seed_space(&store).await;
    let root_id = ContentDigest::from_bytes([1; 32]);

    // Generation 1 leaves one purged handoff witness and one live observation witness.
    let g1 = store
        .bind_vault(
            ctx.clone(),
            root_id,
            ContentDigest::from_bytes([11; 32]),
            None,
            None,
        )
        .await
        .unwrap();
    let prior_purged = store
        .import_vault_note(
            ctx.clone(),
            &g1,
            mutation(&ctx, candidate(160, None, "prior-purged", "prior purged")),
        )
        .await
        .unwrap();
    let obs_prior_purged = store
        .vault_observation_for(&ctx, &g1, &prior_purged.value.note)
        .await
        .unwrap()
        .unwrap();
    let prior_live = store
        .import_vault_note(
            ctx.clone(),
            &g1,
            mutation(&ctx, candidate(161, None, "prior-live", "prior live")),
        )
        .await
        .unwrap();
    let obs_prior_live = store
        .vault_observation_for(&ctx, &g1, &prior_live.value.note)
        .await
        .unwrap()
        .unwrap();
    store
        .delete_note(
            ctx.clone(),
            mutation(
                &ctx,
                DeleteNote {
                    note: prior_purged.value.note,
                    disposition: DeleteDisposition::Purge,
                },
            ),
        )
        .await
        .unwrap();

    // Generation 2 in the same Space must reject prior-generation quarantined identities.
    let g2 = store
        .bind_vault(
            ctx.clone(),
            root_id,
            ContentDigest::from_bytes([12; 32]),
            Some(g1.generation),
            None,
        )
        .await
        .unwrap();
    let target = store
        .create_note(
            ctx.clone(),
            mutation(
                &ctx,
                candidate(162, None, "target-g2", "target body").create,
            ),
        )
        .await
        .unwrap();
    let base_target_obs = VaultObservation {
        note: target.value.note.clone(),
        revision: target.value.revision,
        path: path("target-g2.md"),
        ancestors: vec![],
        file: stamp("target body", 162),
        carrier_digest: notarium_syntax::content_digest("target body"),
    };

    // 1. put_vault_observation rejects a prior-generation vault_handoffs disk_identity.
    let mut poisoned_prior_handoff = base_target_obs.clone();
    poisoned_prior_handoff.file.identity = obs_prior_purged.file.identity;
    assert_validation_err(
        &store
            .put_vault_observation(ctx.clone(), &g2, None, poisoned_prior_handoff, None)
            .await,
        ValidationReason::CursorStale,
    );

    // 2. put_vault_observation rejects a prior-generation vault_observations disk_identity.
    let mut poisoned_prior_obs = base_target_obs.clone();
    poisoned_prior_obs.file.identity = obs_prior_live.file.identity;
    assert_validation_err(
        &store
            .put_vault_observation(ctx.clone(), &g2, None, poisoned_prior_obs, None)
            .await,
        ValidationReason::CursorStale,
    );

    // 3. put_vault_observation succeeds with an unquarantined identity.
    store
        .put_vault_observation(ctx.clone(), &g2, None, base_target_obs.clone(), None)
        .await
        .unwrap();
    assert_eq!(
        store
            .vault_observation_for(&ctx, &g2, &target.value.note)
            .await
            .unwrap(),
        Some(base_target_obs),
    );

    // 4. complete_vault_handoff rejects reused source identity and quarantined identities.
    let active_purged = store
        .import_vault_note(
            ctx.clone(),
            &g2,
            mutation(&ctx, candidate(163, None, "active-purged", "active purged")),
        )
        .await
        .unwrap();
    let obs_active_purged = store
        .vault_observation_for(&ctx, &g2, &active_purged.value.note)
        .await
        .unwrap()
        .unwrap();
    store
        .delete_note(
            ctx.clone(),
            mutation(
                &ctx,
                DeleteNote {
                    note: active_purged.value.note,
                    disposition: DeleteDisposition::Purge,
                },
            ),
        )
        .await
        .unwrap();

    let to_convert = store
        .import_vault_note(
            ctx.clone(),
            &g2,
            mutation(&ctx, candidate(164, None, "to-convert", "plain body")),
        )
        .await
        .unwrap();
    let obs_convert = store
        .vault_observation_for(&ctx, &g2, &to_convert.value.note)
        .await
        .unwrap()
        .unwrap();
    let successor_note = sample_note_id(165);
    let armor = include_str!("../../notarium-syntax/tests/fixtures/age-v1.asc");
    let encrypted =
        format!("---\nclass: encrypted-note\n---\n\n\x60\x60\x60age\n{armor}\x60\x60\x60\n");
    let converted = store
        .mint_and_purge(
            ctx.clone(),
            mutation(
                &ctx,
                MintAndPurge {
                    old_note: to_convert.value.note.clone(),
                    expected_revision: to_convert.value.revision,
                    new_note: successor_note.clone(),
                    new_slug: Some("converted-successor".into()),
                    encrypted_carrier: encrypted.clone(),
                },
            ),
        )
        .await
        .unwrap();
    let handoff = store
        .vault_handoff_for(&ctx, &g2, &to_convert.value.note)
        .await
        .unwrap()
        .unwrap();

    let base_successor = VaultObservation {
        note: successor_note.clone(),
        revision: converted.value.new_note.revision,
        path: obs_convert.path.clone(),
        ancestors: obs_convert.ancestors.clone(),
        file: stamp(&encrypted, 165),
        carrier_digest: notarium_syntax::content_digest(&encrypted),
    };

    // 4a. Reject successor reusing the retired source file's disk_identity.
    let mut same_identity = base_successor.clone();
    same_identity.file.identity = obs_convert.file.identity;
    assert_validation_err(
        &store
            .complete_vault_handoff(ctx.clone(), &g2, handoff.clone(), same_identity)
            .await,
        ValidationReason::InvalidState,
    );

    // 4b. Reject successor colliding with another active-generation handoff's disk_identity.
    let mut active_handoff_collision = base_successor.clone();
    active_handoff_collision.file.identity = obs_active_purged.file.identity;
    assert_validation_err(
        &store
            .complete_vault_handoff(ctx.clone(), &g2, handoff.clone(), active_handoff_collision)
            .await,
        ValidationReason::CursorStale,
    );

    // 4c. Reject successor colliding with a prior-generation handoff's disk_identity.
    let mut prior_handoff_collision = base_successor.clone();
    prior_handoff_collision.file.identity = obs_prior_purged.file.identity;
    assert_validation_err(
        &store
            .complete_vault_handoff(ctx.clone(), &g2, handoff.clone(), prior_handoff_collision)
            .await,
        ValidationReason::CursorStale,
    );

    // 4d. Reject successor colliding with a prior-generation observation's disk_identity.
    let mut prior_obs_collision = base_successor.clone();
    prior_obs_collision.file.identity = obs_prior_live.file.identity;
    assert_validation_err(
        &store
            .complete_vault_handoff(ctx.clone(), &g2, handoff.clone(), prior_obs_collision)
            .await,
        ValidationReason::CursorStale,
    );

    // Handoff must remain pending and successor observation must not be installed yet.
    assert_eq!(
        store
            .vault_handoff_for(&ctx, &g2, &to_convert.value.note)
            .await
            .unwrap(),
        Some(handoff.clone()),
    );
    assert!(
        store
            .vault_observation_for(&ctx, &g2, &successor_note)
            .await
            .unwrap()
            .is_none()
    );

    // 4e. Succeeds once given a fresh unquarantined disk_identity.
    store
        .complete_vault_handoff(ctx.clone(), &g2, handoff, base_successor.clone())
        .await
        .unwrap();
    assert!(
        store
            .vault_handoff_for(&ctx, &g2, &to_convert.value.note)
            .await
            .unwrap()
            .is_none()
    );
    assert_eq!(
        store
            .vault_observation_for(&ctx, &g2, &successor_note)
            .await
            .unwrap(),
        Some(base_successor),
    );

    runtime.shutdown().await.unwrap();
}

#[tokio::test]
async fn move_vault_note_aborts_when_watch_fence_trips() {
    let root = TempDataRoot::new("vault-move-fence");
    let config = CanonicalConfig::local_default(sample_installation_id(31), root.data_root());
    let (store, runtime) = CanonicalRuntime::open(config).await.unwrap();
    let ctx = seed_space(&store).await;
    let binding = store
        .bind_vault(
            ctx.clone(),
            ContentDigest::from_bytes([1; 32]),
            ContentDigest::from_bytes([2; 32]),
            None,
            None,
        )
        .await
        .unwrap();
    let note = NoteId::from_bytes([91; 16]);
    let created = store
        .import_vault_note(
            ctx.clone(),
            &binding,
            mutation(
                &ctx,
                VaultImport {
                    create: CreateNote {
                        folder_page: false,
                        note: note.clone(),
                        parent: None,
                        slug: "source".into(),
                        class: DocClass::UserDoc,
                        carrier: "# Source\n".into(),
                    },
                    claimed_note: None,
                    displaced_owners: Default::default(),
                    path: path("source.md"),
                    file: stamp("# Source\n", 91),
                },
            ),
        )
        .await
        .unwrap();
    let expected = store
        .vault_observation_for(&ctx, &binding, &note)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(expected.revision, created.value.revision);

    let err = store
        .move_vault_note(
            ctx.clone(),
            &binding,
            expected.clone(),
            Vec::new(),
            path("target.md"),
            mutation(
                &ctx,
                MoveNote {
                    note: note.clone(),
                    parent: None,
                    slug: "target".into(),
                },
            ),
            || false,
        )
        .await;
    assert_validation_err(&err, ValidationReason::CursorStale);
    assert_eq!(
        store
            .vault_observation_for(&ctx, &binding, &note)
            .await
            .unwrap(),
        Some(expected),
    );
    assert!(
        store
            .vault_observation_at(&ctx, &binding, "target.md")
            .await
            .unwrap()
            .is_none()
    );

    runtime.shutdown().await.unwrap();
}

#[tokio::test]
async fn move_vault_note_with_collab_interceptor_checks_vault_guard_and_watch_fence_before_revision_conflict()
 {
    let root = TempDataRoot::new("vault-move-collab-preflight");
    let config = CanonicalConfig::local_default(sample_installation_id(31), root.data_root());
    let (store, runtime) = CanonicalRuntime::open(config).await.unwrap();
    store
        .register_collab_interceptor(Arc::new(CaptureVaultCommit::default()))
        .unwrap();
    let ctx = seed_space(&store).await;
    let binding = store
        .bind_vault(
            ctx.clone(),
            ContentDigest::from_bytes([1; 32]),
            ContentDigest::from_bytes([2; 32]),
            None,
            None,
        )
        .await
        .unwrap();

    // Seed note A at a.md (rev1) and a purged note P with a pending handoff at quarantined.md.
    let note_a = NoteId::from_bytes([92; 16]);
    store
        .import_vault_note(
            ctx.clone(),
            &binding,
            mutation(
                &ctx,
                VaultImport {
                    create: CreateNote {
                        folder_page: false,
                        note: note_a.clone(),
                        parent: None,
                        slug: "a".into(),
                        class: DocClass::UserDoc,
                        carrier: "# A v1\n".into(),
                    },
                    claimed_note: None,
                    displaced_owners: Default::default(),
                    path: path("a.md"),
                    file: stamp("# A v1\n", 92),
                },
            ),
        )
        .await
        .unwrap();
    let expected_a = store
        .vault_observation_for(&ctx, &binding, &note_a)
        .await
        .unwrap()
        .unwrap();

    let note_p = NoteId::from_bytes([93; 16]);
    store
        .import_vault_note(
            ctx.clone(),
            &binding,
            mutation(
                &ctx,
                VaultImport {
                    create: CreateNote {
                        folder_page: false,
                        note: note_p.clone(),
                        parent: None,
                        slug: "quarantined".into(),
                        class: DocClass::UserDoc,
                        carrier: "# Purged\n".into(),
                    },
                    claimed_note: None,
                    displaced_owners: Default::default(),
                    path: path("quarantined.md"),
                    file: stamp("# Purged\n", 93),
                },
            ),
        )
        .await
        .unwrap();
    store
        .delete_note(
            ctx.clone(),
            mutation(
                &ctx,
                DeleteNote {
                    note: note_p.clone(),
                    disposition: DeleteDisposition::Purge,
                },
            ),
        )
        .await
        .unwrap();

    // Advance note A to rev2 in canonical so expected_a.revision is now stale.
    store
        .move_note(
            ctx.clone(),
            mutation(
                &ctx,
                MoveNote {
                    note: note_a.clone(),
                    parent: None,
                    slug: "a-renamed".into(),
                },
            ),
        )
        .await
        .unwrap();

    // 1. Quarantined destination must return ResourceNotFound before RevisionConflict.
    let quarantined_err = store
        .move_vault_note(
            ctx.clone(),
            &binding,
            expected_a.clone(),
            Vec::new(),
            path("quarantined.md"),
            mutation(
                &ctx,
                MoveNote {
                    note: note_a.clone(),
                    parent: None,
                    slug: "quarantined".into(),
                },
            ),
            || true,
        )
        .await;
    assert!(
        matches!(
            quarantined_err,
            Err(PortError::Domain(DomainError::ResourceNotFound))
        ),
        "quarantined destination must fail with ResourceNotFound before RevisionConflict under collab interceptor: {quarantined_err:?}"
    );

    // 2. Tripped watch fence must return CursorStale before RevisionConflict.
    let fenced_err = store
        .move_vault_note(
            ctx.clone(),
            &binding,
            expected_a,
            Vec::new(),
            path("clean.md"),
            mutation(
                &ctx,
                MoveNote {
                    note: note_a,
                    parent: None,
                    slug: "clean".into(),
                },
            ),
            || false,
        )
        .await;
    assert_validation_err(&fenced_err, ValidationReason::CursorStale);

    runtime.shutdown().await.unwrap();
}

#[tokio::test]
async fn vault_replay_policy_rejects_instance_space_and_non_vault_write_classes_before_receipt_lookup()
 {
    let root = TempDataRoot::new("vault-replay-phase1");
    let config = CanonicalConfig::local_default(sample_installation_id(39), root.data_root());
    let (store, runtime) = CanonicalRuntime::open(config).await.unwrap();
    let owner = sample_principal_id(39);

    // 1. Instance Space must fail Phase 1 with SpaceReadOnly before binding/receipt lookup.
    let inst_rec = store
        .create_space(CreateSpaceSpec {
            space_id: sample_space_id(39),
            incarnation: sample_incarnation(39),
            root_folder_id: sample_folder_id(39),
            slug: "instance-vault-reject".into(),
            kind: SpaceKind::Instance,
            owner: owner.clone(),
            active_epoch: LeaseEpoch::new(1).unwrap(),
            initial_last_seq: SpaceSeq::ZERO,
            created_at: None,
        })
        .await
        .unwrap();
    let inst_human = VerifiedHuman::attest(
        owner.clone(),
        GrantId::from_bytes([39; 16]),
        BTreeMap::from([(
            inst_rec.scope.space_id.clone(),
            SpaceGrant {
                role: SpaceRole::Owner,
                read_classes: DocClass::all(),
                write_classes: DocClass::all(),
                project_root: None,
            },
        )]),
        true,
    )
    .with_human_management(true)
    .with_credential(AuthenticatedCredential::TrustedNone);
    let inst_ctx = SpaceContext::new(
        EngineAuthContext::for_human(inst_human),
        inst_rec.scope.clone(),
        CallBudget {
            request: RequestId::from_bytes(random_bytes_16()),
            cancellation: Default::default(),
            remaining: Duration::from_secs(10),
        },
    )
    .unwrap();
    let dummy_binding = VaultBinding {
        scope: inst_rec.scope.clone(),
        generation: ContentDigest::from_bytes([1; 32]),
        root_identity: ContentDigest::from_bytes([2; 32]),
        cursor: SpaceSeq::ZERO,
    };
    let inst_err = store
        .import_vault_note(
            inst_ctx.clone(),
            &dummy_binding,
            mutation(&inst_ctx, candidate(39, None, "inst-note", "# Inst\n")),
        )
        .await;
    assert!(
        matches!(inst_err, Err(PortError::Domain(DomainError::SpaceReadOnly))),
        "vault mutation on Instance Space must fail Phase 1 SpaceReadOnly before binding lookup, got {inst_err:?}"
    );

    // 2. Personal Space with a committed vault receipt under CommandKey K1, then retried
    //    with a different hash by a caller whose write_classes exclude UserDoc and EncryptedNote:
    //    must fail Phase 1 SpaceReadOnly (never IdempotencyKeyReused).
    let ctx = seed_space(&store).await;
    let binding = store
        .bind_vault(
            ctx.clone(),
            ContentDigest::from_bytes([3; 32]),
            ContentDigest::from_bytes([4; 32]),
            None,
            None,
        )
        .await
        .unwrap();
    let shared_key = CommandKey::from_bytes([0x39; 16]);
    let mut first = mutation(&ctx, candidate(40, None, "vault-seed", "# Seed\n"));
    first.identity.key = shared_key.clone();
    store
        .import_vault_note(ctx.clone(), &binding, first)
        .await
        .unwrap();

    let restricted_human = VerifiedHuman::attest(
        sample_principal_id(31),
        GrantId::from_bytes([41; 16]),
        BTreeMap::from([(
            ctx.scope().space_id.clone(),
            SpaceGrant {
                role: SpaceRole::Owner,
                read_classes: DocClass::all(),
                write_classes: BTreeSet::from([DocClass::AgentMemory, DocClass::Profile]),
                project_root: None,
            },
        )]),
        true,
    )
    .with_human_management(true)
    .with_credential(AuthenticatedCredential::TrustedNone);
    let restricted_ctx = SpaceContext::new(
        EngineAuthContext::for_human(restricted_human),
        ctx.scope().clone(),
        CallBudget {
            request: RequestId::from_bytes(random_bytes_16()),
            cancellation: Default::default(),
            remaining: Duration::from_secs(10),
        },
    )
    .unwrap();
    let mut conflict_probe = mutation(
        &restricted_ctx,
        candidate(41, None, "vault-other", "# Other\n"),
    );
    conflict_probe.identity.key = shared_key.clone();
    conflict_probe.identity.hash = ContentDigest::from_bytes([0x99; 32]);
    let restricted_err = store
        .import_vault_note(restricted_ctx.clone(), &binding, conflict_probe)
        .await;
    assert!(
        matches!(
            restricted_err,
            Err(PortError::Domain(DomainError::SpaceReadOnly))
        ),
        "vault mutation without UserDoc/EncryptedNote write class must fail Phase 1 SpaceReadOnly before receipt lookup, got {restricted_err:?}"
    );

    // 3. UserDoc-only caller importing DocClass::EncryptedNote with BOTH a stale
    //    VaultBinding generation and a conflicting CommandKey must fail SpaceReadOnly
    //    before binding generation or receipt lookup.
    let user_doc_only_human = VerifiedHuman::attest(
        sample_principal_id(31),
        GrantId::from_bytes([42; 16]),
        BTreeMap::from([(
            ctx.scope().space_id.clone(),
            SpaceGrant {
                role: SpaceRole::Owner,
                read_classes: DocClass::all(),
                write_classes: BTreeSet::from([DocClass::UserDoc]),
                project_root: None,
            },
        )]),
        true,
    )
    .with_human_management(true)
    .with_credential(AuthenticatedCredential::TrustedNone);
    let user_doc_only_ctx = SpaceContext::new(
        EngineAuthContext::for_human(user_doc_only_human),
        ctx.scope().clone(),
        CallBudget {
            request: RequestId::from_bytes(random_bytes_16()),
            cancellation: Default::default(),
            remaining: Duration::from_secs(10),
        },
    )
    .unwrap();
    let stale_binding = VaultBinding {
        generation: ContentDigest::from_bytes([0xEE; 32]),
        ..binding.clone()
    };
    let mut enc_import = candidate(42, None, "vault-enc", "# Enc\n");
    enc_import.create.class = DocClass::EncryptedNote;
    let mut enc_mut = mutation(&user_doc_only_ctx, enc_import);
    enc_mut.identity.key = shared_key.clone();
    enc_mut.identity.hash = ContentDigest::from_bytes([0x98; 32]);
    let enc_err = store
        .import_vault_note(user_doc_only_ctx.clone(), &stale_binding, enc_mut)
        .await;
    assert!(
        matches!(enc_err, Err(PortError::Domain(DomainError::SpaceReadOnly))),
        "UserDoc-only caller importing EncryptedNote must fail SpaceReadOnly before binding/receipt check, got {enc_err:?}"
    );
    let head_before_folder_probes = store.vault_head(&ctx).await.unwrap();
    assert!(
        matches!(
            store
                .resolve_vault_folder(
                    restricted_ctx.clone(),
                    &binding,
                    None,
                    "blocked-non-vault-class",
                    DocClass::UserDoc,
                )
                .await,
            Err(PortError::Domain(DomainError::SpaceReadOnly))
        ),
        "resolve_vault_folder without UserDoc/EncryptedNote write class must fail SpaceReadOnly"
    );
    assert!(
        matches!(
            store
                .resolve_vault_folder(
                    user_doc_only_ctx.clone(),
                    &binding,
                    None,
                    "blocked-enc-folder",
                    DocClass::EncryptedNote,
                )
                .await,
            Err(PortError::Domain(DomainError::SpaceReadOnly))
        ),
        "UserDoc-only caller calling resolve_vault_folder for EncryptedNote must fail SpaceReadOnly"
    );
    assert!(
        matches!(
            store
                .resolve_vault_folder(
                    ctx.clone(),
                    &binding,
                    None,
                    "blocked-skill-folder",
                    DocClass::Skill,
                )
                .await,
            Err(PortError::Domain(DomainError::ValidationFailed { diagnostic }))
                if diagnostic.reason == ValidationReason::ClassMismatch
        ),
        "resolve_vault_folder for non-vault DocClass::Skill must fail ClassMismatch"
    );
    assert_eq!(
        store.vault_head(&ctx).await.unwrap(),
        head_before_folder_probes,
        "rejected resolve_vault_folder probes must not create empty canonical folders"
    );

    // 4. Direct ReplayPolicy::Vault exercise via commit_intercepted_external_observation(..., Some(vault_commit))
    //    on SpaceKind::Instance and on {AgentMemory, Profile} write_classes with conflicting CommandKey.
    let dummy_settlement = RoomCommandSettlement {
        owner_id: "room-owner".into(),
        expected_lease: LeaseEpoch::new(1).unwrap(),
        expected_lineage: notarium_core::ids::LineageEpoch::new(1).unwrap(),
        expected_base_rev: RevisionId::from_bytes([0x43; 16]),
        final_carrier: "# Obs\n".into(),
        yrs_snapshot: vec![1, 0],
        compacted_through_update_seq: Some(0),
    };
    let inst_obs = ExternalObservation {
        note: sample_note_id(43),
        base_revision: RevisionId::from_bytes([0x43; 16]),
        observed_digest: notarium_syntax::content_digest("# Obs\n"),
        disk_identity: ContentDigest::from_bytes([0x43; 32]),
        content: ObservedContent::Carrier("# Obs\n".into()),
    };
    let inst_vault_commit = VaultObservationCommit {
        prior: ContentDigest::from_bytes([0x43; 32]),
        observed: stamp("# Obs\n", 43),
        claimed_note: false,
    };
    let inst_obs_err = store
        .commit_intercepted_external_observation(
            inst_ctx.clone(),
            CommandIdentity {
                scope: inst_ctx.scope().clone(),
                actor: owner.clone(),
                key: CommandKey::from_bytes([0x43; 16]),
                hash: ContentDigest::from_bytes([0x43; 32]),
            },
            notarium_core::ports::Preconditions::default(),
            inst_obs.clone(),
            dummy_settlement.clone(),
            Some(inst_vault_commit),
        )
        .await;
    assert!(
        matches!(
            inst_obs_err,
            Err(PortError::Domain(DomainError::SpaceReadOnly))
        ),
        "commit_intercepted_external_observation with vault_commit on Instance Space must fail SpaceReadOnly, got {inst_obs_err:?}"
    );
    let restricted_vault_commit = VaultObservationCommit {
        prior: ContentDigest::from_bytes([0x44; 32]),
        observed: stamp("# Obs\n", 44),
        claimed_note: false,
    };
    let restricted_obs_err = store
        .commit_intercepted_external_observation(
            restricted_ctx.clone(),
            CommandIdentity {
                scope: restricted_ctx.scope().clone(),
                actor: sample_principal_id(31),
                key: shared_key,
                hash: ContentDigest::from_bytes([0x97; 32]),
            },
            notarium_core::ports::Preconditions::default(),
            inst_obs,
            dummy_settlement,
            Some(restricted_vault_commit),
        )
        .await;
    assert!(
        matches!(
            restricted_obs_err,
            Err(PortError::Domain(DomainError::SpaceReadOnly))
        ),
        "commit_intercepted_external_observation with vault_commit and non-vault write_classes must fail Phase 1 SpaceReadOnly before receipt lookup, got {restricted_obs_err:?}"
    );

    runtime.shutdown().await.unwrap();
}

#[tokio::test]
async fn rename_vault_folder_for_note_replays_cleanly_and_interrupted_mint_and_purge_rejects_seq_mismatch()
 {
    let root = TempDataRoot::new("vault-folder-replay-and-mint-seq");
    let config = CanonicalConfig::local_default(sample_installation_id(31), root.data_root());
    let (store, runtime) = CanonicalRuntime::open(config).await.unwrap();
    let ctx = seed_space(&store).await;
    let binding = store
        .bind_vault(
            ctx.clone(),
            ContentDigest::from_bytes([11; 32]),
            ContentDigest::from_bytes([12; 32]),
            None,
            None,
        )
        .await
        .unwrap();
    let folder = store
        .resolve_vault_folder(ctx.clone(), &binding, None, "docs", DocClass::UserDoc)
        .await
        .unwrap();
    let folder_snap = store
        .vault_folder_at(&ctx, &binding, None, "docs")
        .await
        .unwrap()
        .unwrap();
    let mut input = candidate(51, None, "note", "body");
    input.create.parent = Some(folder.clone());
    input.path = path("docs/note.md");
    let created = store
        .import_vault_note(ctx.clone(), &binding, mutation(&ctx, input))
        .await
        .unwrap();

    // 1. Replay identical `rename_vault_folder_for_note` command: must succeed
    //    via `ReplayPolicy::Vault` with `replayed == true` and no sequence advance.
    let mut rename_cmd = mutation(
        &ctx,
        RenameFolder {
            folder: folder.clone(),
            name: "Docs".into(),
        },
    );
    rename_cmd.preconditions.revision = Some(folder_snap.revision.clone());
    let first = store
        .rename_vault_folder_for_note(
            ctx.clone(),
            &binding,
            created.value.note.clone(),
            created.value.revision.clone(),
            vec![folder.clone()],
            "docs".into(),
            rename_cmd.clone(),
            || true,
        )
        .await
        .unwrap();
    assert!(!first.replayed);
    let seq_after_first = store
        .read_space(&ctx.scope().space_id)
        .await
        .unwrap()
        .last_seq;
    let replay = store
        .rename_vault_folder_for_note(
            ctx.clone(),
            &binding,
            created.value.note.clone(),
            created.value.revision.clone(),
            vec![folder.clone()],
            "docs".into(),
            rename_cmd,
            || true,
        )
        .await
        .unwrap();
    assert!(replay.replayed);
    assert_eq!(replay.receipt, first.receipt);
    assert_eq!(replay.value, first.value);
    assert_eq!(
        store
            .read_space(&ctx.scope().space_id)
            .await
            .unwrap()
            .last_seq,
        seq_after_first
    );

    // 2. Interrupted `mint_and_purge` with tampered `pending_purges.canonical_seq`:
    //    must fail closed BEFORE completing `pending_purges` or retiring blobs.
    let mut mint_target = candidate(52, None, "secret", "plain secret");
    mint_target.create.parent = Some(folder.clone());
    mint_target.path = path("Docs/secret.md");
    let old = store
        .import_vault_note(ctx.clone(), &binding, mutation(&ctx, mint_target))
        .await
        .unwrap();
    let armor = include_str!("../../notarium-syntax/tests/fixtures/age-v1.asc");
    let encrypted =
        format!("---\nclass: encrypted-note\n---\n\n\x60\x60\x60age\n{armor}\x60\x60\x60\n");
    let mint_cmd = mutation(
        &ctx,
        notarium_core::ports::MintAndPurge {
            old_note: old.value.note.clone(),
            expected_revision: old.value.revision.clone(),
            new_note: NoteId::from_bytes([0x53; 16]),
            new_slug: Some("secret-enc".into()),
            encrypted_carrier: encrypted,
        },
    );
    store
        .writer_faults()
        .unwrap()
        .drop_commit_response_once
        .store(true, std::sync::atomic::Ordering::SeqCst);
    let _ = store
        .mint_and_purge(ctx.clone(), mint_cmd.clone())
        .await
        .expect_err("simulated crash after Step 1 must leave pending_purges row");

    let db_path = root.data_root().canonical();
    let conn = rusqlite::Connection::open(&db_path).unwrap();
    let updated = conn
        .execute(
            "UPDATE pending_purges SET canonical_seq = canonical_seq + 1
             WHERE space_id = ?1 AND idempotency_key = ?2",
            rusqlite::params![
                ctx.scope().space_id.as_str(),
                mint_cmd.identity.key.as_str()
            ],
        )
        .unwrap();
    assert_eq!(
        updated, 1,
        "pending_purges row must exist after Step 1 pause"
    );
    drop(conn);

    let err = store
        .mint_and_purge(ctx.clone(), mint_cmd.clone())
        .await
        .expect_err("tampered pending_purges.canonical_seq must fail before completing purge");
    assert!(
        matches!(
            err,
            PortError::Internal(ref f)
                if f.effect() == notarium_core::error::CommitEffect::NotCommitted
        ),
        "expected Internal(NotCommitted) on tampered pending_purges.canonical_seq, got {err:?}"
    );
    let conn = rusqlite::Connection::open(&db_path).unwrap();
    let pending_phase: String = conn
        .query_row(
            "SELECT phase FROM pending_purges WHERE space_id = ?1 AND idempotency_key = ?2",
            rusqlite::params![
                ctx.scope().space_id.as_str(),
                mint_cmd.identity.key.as_str()
            ],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(
        pending_phase, "sql_erased",
        "tampered pending_purges row must remain in sql_erased before receipt verification"
    );
    // Restore canonical_seq and verify mint_and_purge now resumes and completes cleanly.
    conn.execute(
        "UPDATE pending_purges SET canonical_seq = canonical_seq - 1
         WHERE space_id = ?1 AND idempotency_key = ?2",
        rusqlite::params![
            ctx.scope().space_id.as_str(),
            mint_cmd.identity.key.as_str()
        ],
    )
    .unwrap();
    drop(conn);
    let resumed = store
        .mint_and_purge(ctx.clone(), mint_cmd.clone())
        .await
        .expect("restored canonical_seq must resume and complete mint_and_purge");
    assert_eq!(resumed.value.new_note.note, mint_cmd.input.new_note);
    let conn = rusqlite::Connection::open(&db_path).unwrap();
    let completed_phase: String = conn
        .query_row(
            "SELECT phase FROM pending_purges WHERE space_id = ?1 AND idempotency_key = ?2",
            rusqlite::params![
                ctx.scope().space_id.as_str(),
                mint_cmd.identity.key.as_str()
            ],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(completed_phase, "completed");

    // 3. Interrupted `purge_note` with tampered `retirement_ids_json = '[]'` while
    //    `blob_retirements` still has pending rows must fail closed on both replay
    //    and startup recovery without marking `pending_purges` completed.
    let mut purge_target = candidate(54, None, "to-purge", "secret to purge");
    purge_target.create.parent = Some(folder.clone());
    purge_target.path = path("Docs/to-purge.md");
    let to_purge = store
        .import_vault_note(ctx.clone(), &binding, mutation(&ctx, purge_target))
        .await
        .unwrap();
    let purge_cmd = mutation(
        &ctx,
        notarium_core::ports::DeleteNote {
            note: to_purge.value.note.clone(),
            disposition: notarium_core::ports::DeleteDisposition::Purge,
        },
    );
    store
        .writer_faults()
        .unwrap()
        .drop_commit_response_once
        .store(true, std::sync::atomic::Ordering::SeqCst);
    let _ = store
        .delete_note(ctx.clone(), purge_cmd.clone())
        .await
        .expect_err("simulated crash after Step 1 must leave pending_purges row for purge_note");
    let updated_ret = conn
        .execute(
            "UPDATE pending_purges SET retirement_ids_json = '[]'
             WHERE space_id = ?1 AND idempotency_key = ?2",
            rusqlite::params![
                ctx.scope().space_id.as_str(),
                purge_cmd.identity.key.as_str()
            ],
        )
        .unwrap();
    assert_eq!(updated_ret, 1);
    let pending_blobs: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM blob_retirements
             WHERE space_id = ?1 AND status <> 'completed'
               AND purge_id = (SELECT purge_id FROM pending_purges WHERE space_id = ?1 AND idempotency_key = ?2)",
            rusqlite::params![
                ctx.scope().space_id.as_str(),
                purge_cmd.identity.key.as_str()
            ],
            |r| r.get(0),
        )
        .unwrap();
    assert!(pending_blobs >= 1, "expected pending blob_retirements row");
    drop(conn);

    let purge_replay_err = store
        .delete_note(ctx.clone(), purge_cmd.clone())
        .await
        .expect_err("tampered retirement_ids_json = '[]' must fail purge_note replay closed");
    assert!(
        matches!(
            purge_replay_err,
            PortError::Internal(ref f)
                if f.effect() == notarium_core::error::CommitEffect::NotCommitted
        ),
        "expected Internal(NotCommitted) on tampered retirement_ids_json, got {purge_replay_err:?}"
    );
    let conn = rusqlite::Connection::open(&db_path).unwrap();
    let purge_phase: String = conn
        .query_row(
            "SELECT phase FROM pending_purges WHERE space_id = ?1 AND idempotency_key = ?2",
            rusqlite::params![
                ctx.scope().space_id.as_str(),
                purge_cmd.identity.key.as_str()
            ],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(
        purge_phase, "sql_erased",
        "tampered retirement_ids_json must leave pending_purges in sql_erased"
    );
    drop(conn);

    runtime.shutdown().await.unwrap();
    // Reopening CanonicalRuntime runs startup drain_pending_purges; tampered
    // retirement_ids_json must fail startup closed with Internal(NotCommitted)
    // and leave pending_purges in sql_erased.
    let reopen_cfg = CanonicalConfig::local_default(sample_installation_id(31), root.data_root());
    let reopen_err = match CanonicalRuntime::open(reopen_cfg).await {
        Ok((_, rt)) => {
            rt.shutdown().await.unwrap();
            panic!("startup drain_pending_purges must fail closed on tampered retirement_ids_json");
        }
        Err(err) => err,
    };
    assert!(
        matches!(
            reopen_err,
            PortError::Internal(ref f)
                if f.effect() == notarium_core::error::CommitEffect::NotCommitted
        ),
        "expected Internal(NotCommitted) on startup drain of tampered retirement_ids_json, got {reopen_err:?}"
    );
    let conn = rusqlite::Connection::open(&db_path).unwrap();
    let after_reopen_phase: String = conn
        .query_row(
            "SELECT phase FROM pending_purges WHERE space_id = ?1 AND idempotency_key = ?2",
            rusqlite::params![
                ctx.scope().space_id.as_str(),
                purge_cmd.identity.key.as_str()
            ],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(
        after_reopen_phase, "sql_erased",
        "startup drain_pending_purges must refuse to complete purge when retirement_ids_json omits pending blob_retirements"
    );
    drop(conn);
}

#[tokio::test]
async fn ensure_suffix_replay_rejects_tampered_revision_parent_and_incarnation() {
    use notarium_core::ports::{CreateNoteAt, NoteDestination};

    let root = TempDataRoot::new("ensure-suffix-replay-parent-verify");
    let config = CanonicalConfig::local_default(sample_installation_id(32), root.data_root());
    let (store, runtime) = CanonicalRuntime::open(config).await.unwrap();
    let ctx = seed_space(&store).await;
    let note_id = NoteId::from_bytes([0x61; 16]);
    let cmd = mutation(
        &ctx,
        CreateNoteAt {
            folder_page: false,
            note: note_id.clone(),
            destination: NoteDestination::EnsureSuffix {
                base: None,
                suffix: "alpha/beta".into(),
            },
            slug: "placed".into(),
            class: DocClass::UserDoc,
            carrier: "# Placed\n".into(),
        },
    );
    let created = store
        .create_note_at(ctx.clone(), cmd.clone())
        .await
        .expect("initial EnsureSuffix create_note_at must succeed");
    assert!(!created.replayed);

    // 1. Corrupt `revisions.history_incarnation` for the committed revision so
    //    `verify_placement_replay_revision_tx` fails closed on incarnation mismatch.
    let db_path = root.data_root().canonical();
    let conn = rusqlite::Connection::open(&db_path).unwrap();
    let orig_inc: Vec<u8> = conn
        .query_row(
            "SELECT history_incarnation FROM revisions WHERE space_id = ?1 AND rev_id = ?2",
            rusqlite::params![
                ctx.scope().space_id.as_str(),
                created.value.revision.as_str()
            ],
            |r| r.get(0),
        )
        .unwrap();
    let bad_inc = [0xeeu8; 16];
    let updated = conn
        .execute(
            "UPDATE revisions SET history_incarnation = ?3 WHERE space_id = ?1 AND rev_id = ?2",
            rusqlite::params![
                ctx.scope().space_id.as_str(),
                created.value.revision.as_str(),
                bad_inc.as_slice()
            ],
        )
        .unwrap();
    assert_eq!(updated, 1);
    drop(conn);

    let inc_err = store
        .create_note_at(ctx.clone(), cmd.clone())
        .await
        .expect_err(
            "EnsureSuffix replay with mismatched revision history_incarnation must fail closed",
        );
    assert!(
        matches!(inc_err, PortError::Internal(_)),
        "expected Internal on EnsureSuffix replay incarnation mismatch, got {inc_err:?}"
    );

    // 2. Restore incarnation, then tamper `revisions.metadata_msgpack` so its
    //    `parent_folder_id` disagrees with `stored.value.parent` in `command_receipts`.
    let conn = rusqlite::Connection::open(&db_path).unwrap();
    conn.execute(
        "UPDATE revisions SET history_incarnation = ?3 WHERE space_id = ?1 AND rev_id = ?2",
        rusqlite::params![
            ctx.scope().space_id.as_str(),
            created.value.revision.as_str(),
            orig_inc.as_slice()
        ],
    )
    .unwrap();
    let orig_meta_bytes: Vec<u8> = conn
        .query_row(
            "SELECT metadata_msgpack FROM revisions WHERE space_id = ?1 AND rev_id = ?2",
            rusqlite::params![
                ctx.scope().space_id.as_str(),
                created.value.revision.as_str()
            ],
            |r| r.get(0),
        )
        .unwrap();
    let mut env =
        notarium_canonical::codec::RevisionMetadataEnvelope::decode(&orig_meta_bytes).unwrap();
    if let notarium_canonical::codec::RevisionMetadataPayload::Note(ref mut note_meta) = env.payload
    {
        note_meta.parent_folder_id = FolderId::from_bytes([0xef; 16]);
    } else {
        panic!("expected Note revision metadata");
    }
    let tampered_bytes = env.encode().unwrap();
    conn.execute(
        "UPDATE revisions SET metadata_msgpack = ?3 WHERE space_id = ?1 AND rev_id = ?2",
        rusqlite::params![
            ctx.scope().space_id.as_str(),
            created.value.revision.as_str(),
            tampered_bytes.as_slice()
        ],
    )
    .unwrap();
    drop(conn);

    let parent_err = store
        .create_note_at(ctx.clone(), cmd.clone())
        .await
        .expect_err("EnsureSuffix replay with tampered revision parent_folder_id must fail closed");
    assert!(
        matches!(parent_err, PortError::Internal(_)),
        "expected Internal on EnsureSuffix replay parent mismatch, got {parent_err:?}"
    );
    // Directly invoke `replay_note_placement_parent` with the same proof while
    // `metadata_msgpack` is corrupted so removing its independent verification
    // in `replay_note_placement_parent_tx` cannot go unnoticed.
    let proof_req = Mutation {
        identity: cmd.identity.clone(),
        preconditions: cmd.preconditions.clone(),
        input: notarium_core::ports::NotePlacementReplayProof::CreateAt(
            notarium_core::ports::CreateNoteAtProof {
                note: cmd.input.note.clone(),
                destination: cmd.input.destination.clone(),
                slug: cmd.input.slug.clone(),
                class: cmd.input.class,
                carrier_digest: notarium_core::ids::ContentDigest::from_bytes(
                    *blake3::hash(cmd.input.carrier.as_bytes()).as_bytes(),
                ),
                folder_page: cmd.input.folder_page,
            },
        ),
    };
    let direct_parent_err = store
        .replay_note_placement_parent(ctx.clone(), proof_req.clone())
        .await
        .expect_err(
            "direct replay_note_placement_parent with tampered parent_folder_id must fail closed",
        );
    assert!(
        matches!(direct_parent_err, PortError::Internal(_)),
        "expected Internal from direct replay_note_placement_parent on tampered metadata, got {direct_parent_err:?}"
    );

    // 3. Restoring original `metadata_msgpack` lets both `replay_note_placement_parent`
    //    and `create_note_at` replay succeed cleanly.
    let conn = rusqlite::Connection::open(&db_path).unwrap();
    conn.execute(
        "UPDATE revisions SET metadata_msgpack = ?3 WHERE space_id = ?1 AND rev_id = ?2",
        rusqlite::params![
            ctx.scope().space_id.as_str(),
            created.value.revision.as_str(),
            orig_meta_bytes.as_slice()
        ],
    )
    .unwrap();
    drop(conn);
    let direct_parent_ok = store
        .replay_note_placement_parent(ctx.clone(), proof_req)
        .await
        .expect("direct replay_note_placement_parent with intact metadata must succeed");
    assert_eq!(
        direct_parent_ok,
        Some(notarium_core::model::FolderRef {
            space_id: ctx.scope().space_id.clone(),
            folder_id: created.value.parent.clone(),
        })
    );
    let replayed = store
        .create_note_at(ctx.clone(), cmd)
        .await
        .expect("EnsureSuffix replay with intact revision metadata must succeed");
    assert!(replayed.replayed);
    assert_eq!(replayed.value, created.value);

    // 4. `NoteDestination::Existing` replay must ALSO run
    //    `verify_placement_replay_revision_tx` and reject tampered revision metadata.
    let existing_note_id = NoteId::from_bytes([0x62; 16]);
    let existing_cmd = mutation(
        &ctx,
        CreateNoteAt {
            folder_page: false,
            note: existing_note_id,
            destination: NoteDestination::Existing(None),
            slug: "placed-existing".into(),
            class: DocClass::UserDoc,
            carrier: "# Placed Existing\n".into(),
        },
    );
    let existing_created = store
        .create_note_at(ctx.clone(), existing_cmd.clone())
        .await
        .expect("initial Existing create_note_at must succeed");
    assert!(!existing_created.replayed);
    let conn = rusqlite::Connection::open(&db_path).unwrap();
    let orig_existing_meta: Vec<u8> = conn
        .query_row(
            "SELECT metadata_msgpack FROM revisions WHERE space_id = ?1 AND rev_id = ?2",
            rusqlite::params![
                ctx.scope().space_id.as_str(),
                existing_created.value.revision.as_str()
            ],
            |r| r.get(0),
        )
        .unwrap();
    let mut env =
        notarium_canonical::codec::RevisionMetadataEnvelope::decode(&orig_existing_meta).unwrap();
    if let notarium_canonical::codec::RevisionMetadataPayload::Note(ref mut note_meta) = env.payload
    {
        note_meta.parent_folder_id = FolderId::from_bytes([0xee; 16]);
    } else {
        panic!("expected Note revision metadata");
    }
    conn.execute(
        "UPDATE revisions SET metadata_msgpack = ?3 WHERE space_id = ?1 AND rev_id = ?2",
        rusqlite::params![
            ctx.scope().space_id.as_str(),
            existing_created.value.revision.as_str(),
            env.encode().unwrap().as_slice()
        ],
    )
    .unwrap();
    drop(conn);
    let existing_proof = Mutation {
        identity: existing_cmd.identity.clone(),
        preconditions: existing_cmd.preconditions.clone(),
        input: notarium_core::ports::NotePlacementReplayProof::CreateAt(
            notarium_core::ports::CreateNoteAtProof {
                note: existing_cmd.input.note.clone(),
                destination: existing_cmd.input.destination.clone(),
                slug: existing_cmd.input.slug.clone(),
                class: existing_cmd.input.class,
                carrier_digest: notarium_core::ids::ContentDigest::from_bytes(
                    *blake3::hash(existing_cmd.input.carrier.as_bytes()).as_bytes(),
                ),
                folder_page: existing_cmd.input.folder_page,
            },
        ),
    };
    let existing_direct_err = store
        .replay_note_placement_parent(ctx.clone(), existing_proof.clone())
        .await
        .expect_err(
            "Existing direct replay_note_placement_parent with tampered parent must fail closed",
        );
    assert!(
        matches!(existing_direct_err, PortError::Internal(_)),
        "expected Internal from Existing replay_note_placement_parent, got {existing_direct_err:?}"
    );
    let existing_err = store
        .create_note_at(ctx.clone(), existing_cmd.clone())
        .await
        .expect_err(
            "Existing create_note_at replay with tampered parent_folder_id must fail closed",
        );
    assert!(
        matches!(existing_err, PortError::Internal(_)),
        "expected Internal on Existing replay parent mismatch, got {existing_err:?}"
    );
    let conn = rusqlite::Connection::open(&db_path).unwrap();
    conn.execute(
        "UPDATE revisions SET metadata_msgpack = ?3 WHERE space_id = ?1 AND rev_id = ?2",
        rusqlite::params![
            ctx.scope().space_id.as_str(),
            existing_created.value.revision.as_str(),
            orig_existing_meta.as_slice()
        ],
    )
    .unwrap();
    drop(conn);
    assert_eq!(
        store
            .replay_note_placement_parent(ctx.clone(), existing_proof)
            .await
            .unwrap(),
        Some(notarium_core::model::FolderRef {
            space_id: ctx.scope().space_id.clone(),
            folder_id: existing_created.value.parent.clone(),
        })
    );

    // 5. Folder replay (`WriteFolderSubtree`) must verify historical `revisions`
    //    (`entity_type='folder'`, `visibility_seq = canonical_seq`).
    let replay_folder_id = FolderId::from_bytes([0x63; 16]);
    store
        .create_folder(notarium_canonical::CreateFolderSpec {
            scope: ctx.scope().clone(),
            active_epoch: LeaseEpoch::new(1).unwrap(),
            folder_id: replay_folder_id.clone(),
            parent: None,
            slug: "replay-folder-check".into(),
            display_name: "Replay Folder Check".into(),
            is_project: false,
            project_slug: None,
            actor: ctx.auth().principal().clone(),
            timestamp: None,
        })
        .await
        .expect("seed folder for replay revision check");
    let rename_cmd = mutation(
        &ctx,
        notarium_core::ports::RenameFolder {
            folder: replay_folder_id.clone(),
            name: "Replay Folder Renamed".into(),
        },
    );
    let renamed = store
        .rename_folder(ctx.clone(), rename_cmd.clone())
        .await
        .expect("initial rename_folder must succeed");
    let conn = rusqlite::Connection::open(&db_path).unwrap();
    let updated_rev = conn
        .execute(
            "UPDATE revisions SET visibility_seq = visibility_seq + 1
             WHERE space_id = ?1 AND entity_type = 'folder' AND entity_key = ?2 AND rev_id = ?3",
            rusqlite::params![
                ctx.scope().space_id.as_str(),
                replay_folder_id.as_str(),
                renamed.value.revision.as_str()
            ],
        )
        .unwrap();
    assert_eq!(updated_rev, 1);
    drop(conn);
    let folder_replay_err = store
        .rename_folder(ctx, rename_cmd)
        .await
        .expect_err("folder replay with mismatched revision visibility_seq must fail closed");
    assert!(
        matches!(folder_replay_err, PortError::Internal(_)),
        "expected Internal on folder replay revision mismatch, got {folder_replay_err:?}"
    );

    runtime.shutdown().await.unwrap();
}

#[tokio::test]
async fn interrupted_mint_and_purge_recovers_live_and_scrubbed_and_rejects_out_of_bounds() {
    let root = TempDataRoot::new("mint-and-purge-recovery");
    let config = CanonicalConfig::local_default(sample_installation_id(33), root.data_root());
    let (store, runtime) = CanonicalRuntime::open(config.clone()).await.unwrap();
    let ctx = seed_space(&store).await;
    let armor = include_str!("../../notarium-syntax/tests/fixtures/age-v1.asc");
    let encrypted =
        format!("---\nclass: encrypted-note\n---\n\n\x60\x60\x60age\n{armor}\x60\x60\x60\n");

    // 1. Live-successor recovery: interrupt mint_and_purge right after Step 1
    //    (pending_purges has full detail bytes with live new_note_rev while
    //    command_receipts.sanitized_envelope_msgpack has zeroed RevisionId).
    //    Reopening CanonicalRuntime must recover and complete the pending purge.
    let old_live = store
        .create_note(
            ctx.clone(),
            mutation(
                &ctx,
                CreateNote {
                    folder_page: false,
                    note: sample_note_id(70),
                    parent: None,
                    slug: "mint-recover-live".into(),
                    class: DocClass::UserDoc,
                    carrier: "# Recover Live\n".into(),
                },
            ),
        )
        .await
        .unwrap();
    let new_live_id = sample_note_id(71);
    let mint_live_cmd = mutation(
        &ctx,
        MintAndPurge {
            old_note: old_live.value.note.clone(),
            expected_revision: old_live.value.revision.clone(),
            new_note: new_live_id.clone(),
            new_slug: Some("mint-recover-live-enc".into()),
            encrypted_carrier: encrypted.clone(),
        },
    );
    store
        .writer_faults()
        .unwrap()
        .drop_commit_response_once
        .store(true, std::sync::atomic::Ordering::SeqCst);
    let _ = store
        .mint_and_purge(ctx.clone(), mint_live_cmd.clone())
        .await
        .expect_err("simulated crash after Step 1 must interrupt mint_and_purge");
    runtime.shutdown().await.unwrap();

    let (store2, runtime2) = CanonicalRuntime::open(config.clone()).await.expect(
        "CanonicalRuntime::open must recover interrupted mint_and_purge with live successor",
    );
    // Verify BEFORE replay that startup recovery itself completed the pending
    // purge, marked command_receipts 'completed', and finished blob retirements.
    let db_path = root.data_root().canonical();
    {
        let conn = rusqlite::Connection::open(&db_path).unwrap();
        let (phase, receipt_status, unretired): (Option<String>, String, i64) = (
            conn.query_row(
                "SELECT phase FROM pending_purges WHERE space_id = ?1 AND idempotency_key = ?2",
                rusqlite::params![
                    ctx.scope().space_id.as_str(),
                    mint_live_cmd.identity.key.as_str()
                ],
                |r| r.get(0),
            )
            .ok(),
            conn.query_row(
                "SELECT status FROM command_receipts WHERE space_id = ?1 AND idempotency_key = ?2",
                rusqlite::params![
                    ctx.scope().space_id.as_str(),
                    mint_live_cmd.identity.key.as_str()
                ],
                |r| r.get(0),
            )
            .unwrap(),
            conn.query_row(
                "SELECT COUNT(*) FROM blob_retirements WHERE space_id = ?1 AND status <> 'completed'",
                rusqlite::params![ctx.scope().space_id.as_str()],
                |r| r.get(0),
            )
            .unwrap(),
        );
        assert!(
            matches!(phase.as_deref(), None | Some("completed")),
            "startup recovery must complete pending_purges before replay, got phase={phase:?}"
        );
        assert_eq!(
            receipt_status, "completed",
            "startup recovery must mark mint_and_purge receipt completed before replay"
        );
        assert_eq!(
            unretired, 0,
            "startup recovery must retire all pending blobs before replay"
        );
    }
    let replayed_live = store2
        .mint_and_purge(ctx.clone(), mint_live_cmd.clone())
        .await
        .expect("replaying recovered mint_and_purge must succeed");
    assert!(replayed_live.replayed);
    assert_eq!(replayed_live.value.new_note.note, new_live_id);
    assert_ne!(
        replayed_live.value.new_note.revision,
        notarium_core::ids::RevisionId::from_bytes([0u8; 16])
    );

    // 1b. Inconsistent state where `command_receipts.status = 'completed'` while
    //     `pending_purges` is still incomplete (`phase = 'sql_erased'`) must fail
    //     replay closed with `Internal`.
    {
        let conn = rusqlite::Connection::open(&db_path).unwrap();
        let (canonical_seq, sanitized): (i64, Vec<u8>) = conn
            .query_row(
                "SELECT canonical_seq, sanitized_envelope_msgpack
                 FROM command_receipts WHERE space_id = ?1 AND idempotency_key = ?2",
                rusqlite::params![
                    ctx.scope().space_id.as_str(),
                    mint_live_cmd.identity.key.as_str()
                ],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        conn.execute(
            "INSERT INTO pending_purges (
                purge_id, space_id, history_incarnation, actor_id, idempotency_key,
                command_hash, old_note_id, canonical_seq, phase, retirement_ids_json,
                sanitized_response_msgpack, created_at_ms, updated_at_ms
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, 'sql_erased', '[]', ?9, 1, 1)",
            rusqlite::params![
                notarium_core::ids::RequestId::from_bytes([0x99; 16]).as_str(),
                ctx.scope().space_id.as_str(),
                ctx.scope().incarnation.as_bytes().as_slice(),
                ctx.auth().principal().as_str(),
                mint_live_cmd.identity.key.as_str(),
                mint_live_cmd.identity.hash.as_bytes().as_slice(),
                old_live.value.note.as_str(),
                canonical_seq,
                sanitized.as_slice()
            ],
        )
        .unwrap();
    }
    let inconsistent_err = store2
        .mint_and_purge(ctx.clone(), mint_live_cmd.clone())
        .await
        .expect_err("completed receipt with incomplete pending_purges row must fail replay closed");
    assert!(
        matches!(inconsistent_err, PortError::Internal(_)),
        "expected Internal for completed receipt with pending_purges sql_erased, got {inconsistent_err:?}"
    );
    {
        let conn = rusqlite::Connection::open(&db_path).unwrap();
        conn.execute(
            "DELETE FROM pending_purges WHERE space_id = ?1 AND idempotency_key = ?2",
            rusqlite::params![
                ctx.scope().space_id.as_str(),
                mint_live_cmd.identity.key.as_str()
            ],
        )
        .unwrap();
    }

    // 2. Step 5c scrubbed-successor recovery: interrupt mint_and_purge #2, then
    //    purge its successor (scrubbing command_receipts.response_payload_id,
    //    pending_purges.sanitized_response_msgpack, and new_note_rev_id), then
    //    reopen CanonicalRuntime; recovery must still complete cleanly.
    let old_scrub = store2
        .create_note(
            ctx.clone(),
            mutation(
                &ctx,
                CreateNote {
                    folder_page: false,
                    note: sample_note_id(72),
                    parent: None,
                    slug: "mint-recover-scrub".into(),
                    class: DocClass::UserDoc,
                    carrier: "# Recover Scrub\n".into(),
                },
            ),
        )
        .await
        .unwrap();
    let new_scrub_id = sample_note_id(73);
    let mint_scrub_cmd = mutation(
        &ctx,
        MintAndPurge {
            old_note: old_scrub.value.note.clone(),
            expected_revision: old_scrub.value.revision.clone(),
            new_note: new_scrub_id.clone(),
            new_slug: Some("mint-recover-scrub-enc".into()),
            encrypted_carrier: encrypted.clone(),
        },
    );
    store2
        .writer_faults()
        .unwrap()
        .drop_commit_response_once
        .store(true, std::sync::atomic::Ordering::SeqCst);
    let _ = store2
        .mint_and_purge(ctx.clone(), mint_scrub_cmd.clone())
        .await
        .expect_err("simulated crash after Step 1 must interrupt second mint_and_purge");
    let _ = store2
        .delete_note(
            ctx.clone(),
            mutation(
                &ctx,
                DeleteNote {
                    note: new_scrub_id.clone(),
                    disposition: notarium_core::ports::DeleteDisposition::Purge,
                },
            ),
        )
        .await
        .expect("purging successor note must succeed and scrub Step 5c receipt");
    runtime2.shutdown().await.unwrap();

    let (store3, runtime3) = CanonicalRuntime::open(config.clone())
        .await
        .expect("CanonicalRuntime::open must recover interrupted mint_and_purge after Step 5c successor scrub");
    // Verify BEFORE replay that Step 5c scrubbed recovery also completed
    // `pending_purges`, `command_receipts.status`, and `blob_retirements`.
    {
        let conn = rusqlite::Connection::open(&db_path).unwrap();
        let phase: Option<String> = conn
            .query_row(
                "SELECT phase FROM pending_purges WHERE space_id = ?1 AND idempotency_key = ?2",
                rusqlite::params![
                    ctx.scope().space_id.as_str(),
                    mint_scrub_cmd.identity.key.as_str()
                ],
                |r| r.get(0),
            )
            .ok();
        let status: String = conn
            .query_row(
                "SELECT status FROM command_receipts WHERE space_id = ?1 AND idempotency_key = ?2",
                rusqlite::params![
                    ctx.scope().space_id.as_str(),
                    mint_scrub_cmd.identity.key.as_str()
                ],
                |r| r.get(0),
            )
            .unwrap();
        let unretired: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM blob_retirements WHERE space_id = ?1 AND status <> 'completed'",
                rusqlite::params![ctx.scope().space_id.as_str()],
                |r| r.get(0),
            )
            .unwrap();
        assert!(
            matches!(phase.as_deref(), None | Some("completed")),
            "Step 5c startup recovery must complete pending_purges before replay, got phase={phase:?}"
        );
        assert_eq!(status, "completed");
        assert_eq!(unretired, 0);
    }

    // 3. Unsupported `envelope_version = 2` on a pending purge receipt must fail
    //    startup recovery BEFORE retiring its blobs, and out-of-bounds
    //    `canonical_seq > space.last_seq` must likewise fail closed.
    let old_oob = store3
        .create_note(
            ctx.clone(),
            mutation(
                &ctx,
                CreateNote {
                    folder_page: false,
                    note: sample_note_id(74),
                    parent: None,
                    slug: "mint-oob".into(),
                    class: DocClass::UserDoc,
                    carrier: "# Out Of Bounds\n".into(),
                },
            ),
        )
        .await
        .unwrap();
    let oob_purge = mutation(
        &ctx,
        DeleteNote {
            note: old_oob.value.note.clone(),
            disposition: notarium_core::ports::DeleteDisposition::Purge,
        },
    );
    store3
        .writer_faults()
        .unwrap()
        .drop_commit_response_once
        .store(true, std::sync::atomic::Ordering::SeqCst);
    let _ = store3
        .delete_note(ctx.clone(), oob_purge.clone())
        .await
        .expect_err("simulated crash after Step 1 must leave pending_purges row");
    runtime3.shutdown().await.unwrap();

    let db_path = root.data_root().canonical();
    let conn = rusqlite::Connection::open(&db_path).unwrap();
    // First test unsupported envelope_version = 2 on the pending purge receipt.
    assert_eq!(
        conn.execute(
            "UPDATE command_receipts SET envelope_version = 2
             WHERE space_id = ?1 AND idempotency_key = ?2",
            rusqlite::params![
                ctx.scope().space_id.as_str(),
                oob_purge.identity.key.as_str()
            ],
        )
        .unwrap(),
        1
    );
    drop(conn);
    let ver_err = match CanonicalRuntime::open(config.clone()).await {
        Ok((_, rt)) => {
            rt.shutdown().await.unwrap();
            panic!("pending purge with envelope_version=2 must fail startup recovery closed");
        }
        Err(err) => err,
    };
    assert!(
        matches!(ver_err, PortError::Internal(_)),
        "expected Internal on envelope_version=2 pending purge, got {ver_err:?}"
    );
    let conn = rusqlite::Connection::open(&db_path).unwrap();
    let ver_unretired: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM blob_retirements
             WHERE space_id = ?1 AND status <> 'completed'
               AND purge_id = (SELECT purge_id FROM pending_purges WHERE space_id = ?1 AND idempotency_key = ?2)",
            rusqlite::params![ctx.scope().space_id.as_str(), oob_purge.identity.key.as_str()],
            |r| r.get(0),
        )
        .unwrap();
    assert!(
        ver_unretired >= 1,
        "envelope_version=2 pending purge must fail BEFORE retiring its blobs"
    );
    conn.execute(
        "UPDATE command_receipts SET envelope_version = 1
         WHERE space_id = ?1 AND idempotency_key = ?2",
        rusqlite::params![
            ctx.scope().space_id.as_str(),
            oob_purge.identity.key.as_str()
        ],
    )
    .unwrap();
    let updated = conn
        .execute(
            "UPDATE pending_purges SET canonical_seq = canonical_seq + 100
             WHERE space_id = ?1 AND idempotency_key = ?2",
            rusqlite::params![
                ctx.scope().space_id.as_str(),
                oob_purge.identity.key.as_str()
            ],
        )
        .unwrap();
    assert_eq!(updated, 1);
    drop(conn);

    let oob_err = match CanonicalRuntime::open(config).await {
        Ok((_, rt)) => {
            rt.shutdown().await.unwrap();
            panic!("out-of-bounds pending_purges row must fail recovery closed");
        }
        Err(err) => err,
    };
    assert!(
        matches!(oob_err, PortError::Internal(_)),
        "expected Internal on out-of-bounds pending_purges row, got {oob_err:?}"
    );
    let conn = rusqlite::Connection::open(&db_path).unwrap();
    let pending_blobs: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM blob_retirements
             WHERE space_id = ?1 AND status <> 'completed'
               AND purge_id = (SELECT purge_id FROM pending_purges WHERE space_id = ?1 AND idempotency_key = ?2)",
            rusqlite::params![ctx.scope().space_id.as_str(), oob_purge.identity.key.as_str()],
            |r| r.get(0),
        )
        .unwrap();
    assert!(
        pending_blobs >= 1,
        "out-of-bounds pending_purges must fail BEFORE RetirementSelection::All retires its blobs"
    );
}
