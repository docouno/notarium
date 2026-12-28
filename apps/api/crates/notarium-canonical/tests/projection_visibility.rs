#![forbid(unsafe_code)]

mod support;

use std::{
    collections::BTreeMap,
    future::poll_fn,
    pin::pin,
    sync::{Arc, atomic::Ordering},
    task::Poll,
    time::Duration,
};

use notarium_canonical::{
    CanonicalConfig, CanonicalRuntime, CanonicalStore, CreateFolderSpec, CreateSpaceSpec,
    LiveDenseLookup, LiveNoteStatus, SpaceRecord, StoppedProjectionOwner,
    changes::SyntheticNoteSpec,
    writer::{BatchEventDraft, ItemCommitArtifacts, PreparedWriteIntent},
};
use notarium_core::{
    DomainError,
    auth::{EngineAuthContext, SpaceGrant, SpaceKind, SpaceRole, VerifiedHuman},
    classes::DocClass,
    error::{CommitEffect, PortError, ValidationReason},
    ids::{CommandKey, ContentDigest, GrantId, LeaseEpoch, NoteId, ProjectionGeneration, SpaceSeq},
    model::Lifecycle,
    ports::{
        ChangeBroadcast, ChangeNotice, DeleteDisposition, DeleteNote, Mutation, NoteWritePort,
        Preconditions, ServicePurpose, SpaceContext,
    },
    receipt::{ChangeCursor, CommandIdentity},
};

use support::{
    StorageTestFixtures, TempDataRoot, assert_validation_err, maintenance_ctx, sample_folder_id,
    sample_incarnation, sample_installation_id, sample_note_id, sample_principal_id,
    sample_space_id,
};

struct OneNote(NoteId, Option<ProjectionGeneration>);

impl LiveDenseLookup for OneNote {
    fn slots(&self) -> u32 {
        1
    }

    fn dense_id(&self, note: &NoteId) -> Option<u32> {
        (note == &self.0).then_some(0)
    }

    fn generation(&self) -> Option<ProjectionGeneration> {
        self.1
    }
}

struct SeqLookup {
    note: NoteId,
    generation: ProjectionGeneration,
    seq: SpaceSeq,
}

impl LiveDenseLookup for SeqLookup {
    fn slots(&self) -> u32 {
        1
    }

    fn dense_id(&self, note: &NoteId) -> Option<u32> {
        (note == &self.note).then_some(0)
    }

    fn generation(&self) -> Option<ProjectionGeneration> {
        Some(self.generation)
    }

    fn published_seq(&self) -> Option<SpaceSeq> {
        Some(self.seq)
    }
}

async fn create_space(store: &CanonicalStore, seed: u8) -> SpaceRecord {
    store
        .create_space(CreateSpaceSpec {
            space_id: sample_space_id(seed),
            incarnation: sample_incarnation(seed),
            root_folder_id: sample_folder_id(seed),
            slug: format!("visibility-space-{seed}"),
            kind: SpaceKind::Shared,
            owner: sample_principal_id(seed),
            active_epoch: LeaseEpoch::new(1).unwrap(),
            initial_last_seq: SpaceSeq::ZERO,
            created_at: None,
        })
        .await
        .unwrap()
}

fn owner_ctx(record: &SpaceRecord) -> SpaceContext {
    let auth = EngineAuthContext::for_human(VerifiedHuman::attest(
        record.owner.clone(),
        GrantId::from_bytes([18; 16]),
        BTreeMap::from([(
            record.space.id.clone(),
            SpaceGrant {
                role: SpaceRole::Owner,
                read_classes: DocClass::all(),
                write_classes: DocClass::all(),
                project_root: None,
            },
        )]),
        false,
    ));
    SpaceContext::new(
        auth,
        record.scope.clone(),
        maintenance_ctx(ServicePurpose::Projection).budget,
    )
    .unwrap()
}

async fn folder_and_note(
    store: &CanonicalStore,
    record: &SpaceRecord,
) -> (
    notarium_core::ids::FolderId,
    notarium_core::ids::RevisionId,
    NoteId,
) {
    let folder = sample_folder_id(21);
    let (_, revision, _) = store
        .create_folder(CreateFolderSpec {
            scope: record.scope.clone(),
            active_epoch: record.active_epoch,
            folder_id: folder.clone(),
            parent: Some(record.root_folder_id.clone()),
            slug: "projection".to_owned(),
            display_name: "Projection".to_owned(),
            is_project: false,
            project_slug: None,
            actor: record.owner.clone(),
            timestamp: None,
        })
        .await
        .unwrap();
    let note = sample_note_id(22);
    store
        .commit_synthetic_note_batch_for_test(
            &record.scope,
            record.active_epoch,
            &record.owner,
            vec![SyntheticNoteSpec {
                note_id: note.clone(),
                parent_folder: Some(folder.clone()),
                slug: "member".to_owned(),
                title: "Member".to_owned(),
                doc_class: DocClass::UserDoc,
                lifecycle: Lifecycle::Active,
                carrier: "# Member\nBody".to_owned(),
                fields: BTreeMap::new(),
            }],
        )
        .await
        .unwrap();
    (folder, revision, note)
}

async fn verify_folder_lifecycle(
    store: &CanonicalStore,
    record: &SpaceRecord,
) -> notarium_canonical::LiveSpaceHandle {
    let (folder, revision, note) = folder_and_note(store, record).await;
    let projection = maintenance_ctx(ServicePurpose::Projection);
    let held = store
        .admit_projection_space_with_lookup(
            &projection,
            &record.scope,
            Arc::new(OneNote(note.clone(), None)),
        )
        .await
        .unwrap();
    let ctx = owner_ctx(record);
    {
        let view = held.try_read().unwrap();
        assert!(matches!(
            view.classify(&ctx, &note, true, Default::default())
                .unwrap(),
            LiveNoteStatus::ActiveVisible(_)
        ));
        assert_eq!(view.memory_usage().dense_slots, 1);
        assert_eq!(view.memory_usage().delta_notes, 0);
    }

    let initial_cut = held.try_read().unwrap().head();
    let mut changes = store
        .subscribe(
            projection.clone(),
            ChangeCursor {
                scope: record.scope.clone(),
                after: initial_cut,
            },
        )
        .await
        .unwrap();
    let (observed_commit, resume) = store.pause_next_visibility_commit_for_test();
    let worker = store.clone();
    let scope = record.scope.clone();
    let active_epoch = record.active_epoch;
    let folder_to_trash = folder.clone();
    let actor = record.owner.clone();
    let caller = tokio::spawn(async move {
        worker
            .set_folder_lifecycle(
                &scope,
                active_epoch,
                &folder_to_trash,
                &revision,
                Lifecycle::Trashed,
                &actor,
                None,
            )
            .await
    });
    tokio::time::timeout(Duration::from_secs(3), observed_commit)
        .await
        .unwrap()
        .unwrap();
    let trashed_cut = initial_cut.checked_next().unwrap();
    assert_eq!(
        store
            .get_space(&record.scope.space_id)
            .await
            .unwrap()
            .last_seq,
        trashed_cut
    );
    assert!(
        held.try_read().is_err(),
        "the confirmed SQL change still holds the delivery gate"
    );
    assert!(!caller.is_finished());
    caller.abort();
    assert!(caller.await.unwrap_err().is_cancelled());
    resume.send(()).unwrap();

    let notice = tokio::time::timeout(Duration::from_secs(3), changes.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert!(matches!(notice, ChangeNotice::Advanced(cursor) if cursor.after == trashed_cut));
    let trashed_revision = store
        .read_entity_revision_at_cutoff(&record.scope, "folder", folder.as_str(), Some(trashed_cut))
        .await
        .unwrap()
        .unwrap()
        .revision_id;
    {
        let view = held.read(&projection.budget).await.unwrap();
        assert_eq!(view.head(), trashed_cut);
        assert_eq!(
            view.classify(&ctx, &note, true, Default::default())
                .unwrap(),
            LiveNoteStatus::PurgedOrAbsent
        );
        assert!(matches!(
            view.classify(&ctx, &note, false, Default::default())
                .unwrap(),
            LiveNoteStatus::TrashedVisible(_)
        ));
    }
    store
        .set_folder_lifecycle(
            &record.scope,
            record.active_epoch,
            &folder,
            &trashed_revision,
            Lifecycle::Active,
            &record.owner,
            None,
        )
        .await
        .unwrap();
    assert!(matches!(
        held.try_read()
            .unwrap()
            .classify(&ctx, &note, true, Default::default())
            .unwrap(),
        LiveNoteStatus::ActiveVisible(_)
    ));
    held
}

#[tokio::test]
async fn sqlite_fence_remains_current_and_releases_old_handles() {
    let root = TempDataRoot::new("projection-visibility-sqlite");
    let config = CanonicalConfig::local_default(sample_installation_id(23), root.data_root());
    let (store, runtime) = CanonicalRuntime::open(config).await.unwrap();
    let space = create_space(&store, 24).await;
    let held = verify_folder_lifecycle(&store, &space).await;

    let projection = maintenance_ctx(ServicePurpose::Projection);
    store
        .suspend_projection_space(&projection, &space.scope)
        .await
        .unwrap();
    assert!(held.try_read().is_err());
    let reopened = store
        .admit_projection_space(&projection, &space.scope)
        .await
        .unwrap();
    assert!(reopened.try_read().is_ok());
    assert!(held.try_read().is_err());

    let note = sample_note_id(22);
    store
        .commit_synthetic_note_purge_for_test(&space.scope, space.active_epoch, &note)
        .await
        .unwrap();
    assert_eq!(
        reopened
            .try_read()
            .unwrap()
            .classify(&owner_ctx(&space), &note, true, Default::default())
            .unwrap(),
        LiveNoteStatus::PurgedOrAbsent,
    );

    runtime.shutdown().await.unwrap();
    assert!(reopened.try_read().is_err());
}

#[tokio::test]
async fn a_late_lookup_cannot_replace_a_promoted_or_retired_generation() {
    let root = TempDataRoot::new("projection-lookup-monotonicity");
    let config = CanonicalConfig::local_default(sample_installation_id(37), root.data_root());
    let (store, runtime) = CanonicalRuntime::open(config).await.unwrap();
    let space = create_space(&store, 37).await;
    let (_, _, note) = folder_and_note(&store, &space).await;
    let projection = maintenance_ctx(ServicePurpose::Projection);
    let bind = |generation| {
        store.admit_projection_space_with_lookup(
            &projection,
            &space.scope,
            Arc::new(OneNote(
                note.clone(),
                Some(ProjectionGeneration::new(generation).unwrap()),
            )),
        )
    };

    let serving = bind(2).await.unwrap();
    assert_validation_err(&bind(1).await.map(|_| ()), ValidationReason::NotReady);
    assert!(serving.try_read().is_ok());

    store
        .commit_synthetic_note_purge_for_test(&space.scope, space.active_epoch, &note)
        .await
        .unwrap();
    assert!(serving.try_read().is_err());
    assert_validation_err(&bind(1).await.map(|_| ()), ValidationReason::NotReady);
    assert!(serving.try_read().is_err());

    // Pre-purge snapshots must not be re-admitted once purge retired the fence.
    struct StaleSeqLookup(NoteId);
    impl LiveDenseLookup for StaleSeqLookup {
        fn generation(&self) -> Option<ProjectionGeneration> {
            Some(ProjectionGeneration::new(2).unwrap())
        }
        fn published_seq(&self) -> Option<SpaceSeq> {
            Some(SpaceSeq::ZERO)
        }
        fn slots(&self) -> u32 {
            1
        }
        fn dense_id(&self, note: &NoteId) -> Option<u32> {
            (*note == self.0).then_some(0)
        }
    }
    assert_validation_err(
        &store
            .admit_projection_space_with_lookup(
                &projection,
                &space.scope,
                Arc::new(StaleSeqLookup(note.clone())),
            )
            .await
            .map(|_| ()),
        ValidationReason::NotReady,
    );
    runtime.shutdown().await.unwrap();
}

#[tokio::test]
async fn purge_advances_required_erasure_seq_even_when_space_is_suspended() {
    let root = TempDataRoot::new("projection-erase-sqlite");
    let config = CanonicalConfig::local_default(sample_installation_id(31), root.data_root());
    let (store, runtime) = CanonicalRuntime::open(config).await.unwrap();
    let space = create_space(&store, 31).await;
    let (_, _, note) = folder_and_note(&store, &space).await;
    let projection = maintenance_ctx(ServicePurpose::Projection);
    let held = store
        .admit_projection_space(&projection, &space.scope)
        .await
        .unwrap();
    store
        .suspend_projection_space(&projection, &space.scope)
        .await
        .unwrap();
    assert!(held.try_read().is_err());

    let purge_seq = store
        .commit_synthetic_note_purge_for_test(&space.scope, space.active_epoch, &note)
        .await
        .unwrap();
    assert_eq!(
        store
            .live_visibility_fence()
            .required_erasure_seq(&space.scope),
        purge_seq
    );

    let fresh = store
        .admit_projection_space(&projection, &space.scope)
        .await
        .unwrap();
    let permit = fresh.try_read().unwrap();
    assert_eq!(permit.required_erasure_seq(), purge_seq);
    assert_eq!(
        permit
            .classify(&owner_ctx(&space), &note, true, Default::default())
            .unwrap(),
        LiveNoteStatus::PurgedOrAbsent,
    );
    drop(permit);
    runtime.shutdown().await.unwrap();
}

#[tokio::test]
async fn cold_purge_receipt_records_required_erasure_seq_after_lost_commit_reply() {
    let root = TempDataRoot::new("projection-erase-unknown-sqlite");
    let config = CanonicalConfig::local_default(sample_installation_id(34), root.data_root());
    let (store, runtime) = CanonicalRuntime::open(config.clone()).await.unwrap();
    let space = create_space(&store, 34).await;
    let (_, _, note) = folder_and_note(&store, &space).await;
    let revision = store
        .read_entity_revision_at_cutoff(&space.scope, "note", note.as_str(), None)
        .await
        .unwrap()
        .unwrap()
        .revision_id;
    let mutation = Mutation {
        identity: CommandIdentity {
            scope: space.scope.clone(),
            actor: space.owner.clone(),
            key: CommandKey::from_bytes([35; 16]),
            hash: ContentDigest::from_bytes([36; 32]),
        },
        preconditions: Preconditions {
            revision: Some(revision),
            ..Default::default()
        },
        input: DeleteNote {
            note: note.clone(),
            disposition: DeleteDisposition::Purge,
        },
    };
    store
        .writer_faults()
        .unwrap()
        .drop_commit_response_once
        .store(true, Ordering::SeqCst);
    let initial = store.delete_note(owner_ctx(&space), mutation.clone()).await;
    assert!(matches!(
        initial,
        Err(PortError::Unavailable(failure)) if failure.effect() == CommitEffect::Unknown
    ));

    let replayed = store
        .delete_note(owner_ctx(&space), mutation)
        .await
        .unwrap();
    assert_eq!(
        store
            .live_visibility_fence()
            .required_erasure_seq(&space.scope),
        replayed.receipt.seq(),
    );
    drop(store);
    runtime.shutdown().await.unwrap();

    // Cold reopen must hydrate `required_erasure_seq` from canonical purge fences on admission.
    let (reopened, reopened_runtime) = CanonicalRuntime::open(config).await.unwrap();
    let projection = maintenance_ctx(ServicePurpose::Projection);
    let admitted = reopened
        .admit_projection_space(&projection, &space.scope)
        .await
        .unwrap();
    assert_eq!(
        admitted.try_read().unwrap().required_erasure_seq(),
        replayed.receipt.seq(),
    );
    reopened_runtime.shutdown().await.unwrap();
}

fn queued_owner_write(space: &SpaceRecord) -> PreparedWriteIntent {
    let root = space.root_folder_id.clone();
    PreparedWriteIntent {
        scope: space.scope.clone(),
        active_epoch: space.active_epoch,
        idempotency: None,
        source_note_ids: Vec::new(),
        staged_bytes: 0,
        required_semantic_cut: None,
        execute: Box::new(move |_, ctx| {
            Box::pin(async move {
                let seq = ctx.alloc_next_seq()?;
                Ok(ItemCommitArtifacts {
                    command_id: notarium_canonical::codec::new_prefixed_hex_id("cmd_")?,
                    command_kind: "projection_owner_drain_test".to_owned(),
                    events: vec![BatchEventDraft {
                        space_seq: seq,
                        entity_type: "folder".to_owned(),
                        entity_id: root.to_string(),
                        op_kind: "edit".to_owned(),
                        rev_id: notarium_canonical::codec::new_revision_id()?,
                        lifecycle: Lifecycle::Active,
                        doc_class: None,
                        folder_effects: notarium_core::ports::FolderChangeEffects::none(),
                    }],
                    change_payload: None,
                    receipt_detail_blob: None,
                    receipt_sanitized_blob: Vec::new(),
                    receipt_owner_note_ids: Vec::new(),
                    response_bytes: CanonicalStore::encode_command_outcome(&seq.get())?,
                    receipt_only: false,
                })
            })
        }),
    }
}

#[tokio::test]
async fn postgres_next_epoch_requires_the_previous_runtime_to_drain() {
    let fixtures = StorageTestFixtures::load_required();
    let schema = fixtures.fresh_pg_schema();
    let installation = sample_installation_id(25);
    let first_config = fixtures
        .open_pg_s3_config(installation.clone(), &schema)
        .await;
    let second_config = fixtures.open_pg_s3_config(installation, &schema).await;
    let (first, first_runtime) = CanonicalRuntime::open(first_config).await.unwrap();
    let (second, second_runtime) = CanonicalRuntime::open(second_config).await.unwrap();
    let space = create_space(&first, 26).await;
    let handle = verify_folder_lifecycle(&first, &space).await;
    let projection = maintenance_ctx(ServicePurpose::Projection);
    let revocation = maintenance_ctx(ServicePurpose::Revocation);
    let next_epoch = space.active_epoch.checked_next().unwrap();
    let old_identity = first
        .projection_owner_identity(&revocation, &space.scope)
        .await
        .unwrap()
        .unwrap();

    let denied = second
        .admit_projection_space(&projection, &space.scope)
        .await;
    assert!(matches!(
        denied,
        Err(PortError::Domain(DomainError::ValidationFailed { diagnostic }))
            if diagnostic.reason == ValidationReason::NotReady
    ));
    let safe_point = first.acquire_writer_safe_point().await.unwrap();
    let permit = handle.try_read().unwrap();
    let old_head = permit.head();
    let mut drain = pin!(first.drain_projection_owner(&revocation, &space.scope));
    poll_fn(|cx| {
        assert!(drain.as_mut().poll(cx).is_pending());
        Poll::Ready(())
    })
    .await;
    assert!(first.live_visibility_fence().space(&space.scope).is_err());

    // Zero staged bytes and an empty mailbox make the first pending poll the
    // reply wait. The command has passed its early local lease check while
    // drain holds the topology gate and waits for the old delivery permit.
    let budget = maintenance_ctx(ServicePurpose::Projection).budget;
    let mut queued = pin!(first.submit_fixture_write_command(&budget, queued_owner_write(&space)));
    poll_fn(|cx| {
        assert!(queued.as_mut().poll(cx).is_pending());
        Poll::Ready(())
    })
    .await;

    let before_ack = second
        .advance_space_lease(&revocation, &space.scope, next_epoch)
        .await;
    assert_validation_err(&before_ack, ValidationReason::NotReady);
    drop(permit);
    tokio::time::timeout(Duration::from_secs(3), drain)
        .await
        .unwrap()
        .unwrap();
    drop(safe_point);
    let denied = tokio::time::timeout(Duration::from_secs(3), queued)
        .await
        .unwrap();
    assert_validation_err(&denied, ValidationReason::InvalidAuthority);
    let drained = second.get_space(&space.space.id).await.unwrap();
    assert_eq!(drained.last_seq, old_head);
    assert_eq!(drained.active_epoch, space.active_epoch);
    assert!(handle.try_read().is_err());

    second
        .advance_space_lease(&revocation, &space.scope, next_epoch)
        .await
        .unwrap();
    let new_owner = second
        .admit_projection_space(&projection, &space.scope)
        .await
        .unwrap();
    assert!(new_owner.try_read().is_ok());
    assert!(handle.try_read().is_err());
    assert!(
        first
            .admit_projection_space(&projection, &space.scope)
            .await
            .is_err()
    );

    assert!(
        second
            .confirm_projection_owner_stopped(
                &revocation,
                StoppedProjectionOwner::attest(old_identity),
            )
            .await
            .is_err()
    );
    let replacement_identity = first
        .projection_owner_identity(&revocation, &space.scope)
        .await
        .unwrap()
        .unwrap();
    second_runtime.shutdown().await.unwrap();
    assert!(new_owner.try_read().is_err());
    let third_epoch = next_epoch.checked_next().unwrap();
    assert_validation_err(
        &first
            .advance_space_lease(&revocation, &space.scope, third_epoch)
            .await,
        ValidationReason::NotReady,
    );
    first
        .confirm_projection_owner_stopped(
            &revocation,
            StoppedProjectionOwner::attest(replacement_identity),
        )
        .await
        .unwrap();
    first
        .advance_space_lease(&revocation, &space.scope, third_epoch)
        .await
        .unwrap();
    first_runtime.shutdown().await.unwrap();
    fixtures.drop_pg_schema(&schema).await;
}

#[tokio::test]
async fn suspend_revokes_queued_writer_gate_and_re_admission_observes_post_write_state() {
    let dir = TempDataRoot::new("projection-suspend-race");
    let config = CanonicalConfig::local_default(sample_installation_id(31), dir.data_root());
    let (store, runtime) = CanonicalRuntime::open(config).await.unwrap();
    let space = create_space(&store, 31).await;
    let projection = maintenance_ctx(ServicePurpose::Projection);
    let handle = store
        .admit_projection_space(&projection, &space.scope)
        .await
        .unwrap();
    let actor = sample_principal_id(31);
    let owner = SpaceContext::new(
        EngineAuthContext::for_human(VerifiedHuman::attest(
            actor.clone(),
            GrantId::from_bytes([31; 16]),
            BTreeMap::from([(
                space.space.id.clone(),
                SpaceGrant {
                    role: SpaceRole::Owner,
                    read_classes: DocClass::all(),
                    write_classes: DocClass::all(),
                    project_root: None,
                },
            )]),
            true,
        )),
        space.scope.clone(),
        projection.budget.clone(),
    )
    .unwrap();
    let note = sample_note_id(31);
    store
        .create_note(
            owner.clone(),
            Mutation {
                identity: CommandIdentity {
                    scope: space.scope.clone(),
                    actor: actor.clone(),
                    key: CommandKey::from_bytes([30; 16]),
                    hash: ContentDigest::from_bytes([30; 32]),
                },
                preconditions: Preconditions::default(),
                input: notarium_core::ports::CreateNote {
                    folder_page: false,
                    note: note.clone(),
                    parent: None,
                    slug: "race-note".into(),
                    class: DocClass::UserDoc,
                    carrier: "# Race Note\n".into(),
                },
            },
        )
        .await
        .unwrap();

    // Hold a live read permit so suspend_projection_space queues on the old gate,
    // then submit a purge that queues behind suspend on that same gate.
    let permit = handle.try_read().unwrap();
    let mut suspend = pin!(store.suspend_projection_space(&projection, &space.scope));
    poll_fn(|cx| {
        assert!(suspend.as_mut().poll(cx).is_pending());
        Poll::Ready(())
    })
    .await;

    let mut purge = pin!(store.delete_note(
        owner.clone(),
        Mutation {
            identity: CommandIdentity {
                scope: space.scope.clone(),
                actor: actor.clone(),
                key: CommandKey::from_bytes([31; 16]),
                hash: ContentDigest::from_bytes([31; 32]),
            },
            preconditions: Preconditions::default(),
            input: DeleteNote {
                note: note.clone(),
                disposition: DeleteDisposition::Purge,
            },
        },
    ));
    poll_fn(|cx| {
        let _ = purge.as_mut().poll(cx);
        Poll::Ready(())
    })
    .await;

    drop(permit);
    tokio::time::timeout(Duration::from_secs(3), suspend)
        .await
        .unwrap()
        .unwrap();
    let purged = tokio::time::timeout(Duration::from_secs(3), purge)
        .await
        .unwrap()
        .unwrap();

    // Re-admitting after suspend + purge must observe the purged state, never stale pre-purge state.
    let fresh = store
        .admit_projection_space(&projection, &space.scope)
        .await
        .unwrap();
    let fresh_permit = fresh.try_read().unwrap();
    assert!(fresh_permit.head() >= purged.receipt.seq());
    assert!(matches!(
        fresh_permit
            .classify(&owner, &note, false, Default::default())
            .unwrap(),
        LiveNoteStatus::PurgedOrAbsent
    ));
    drop(fresh_permit);
    runtime.shutdown().await.unwrap();
}

#[tokio::test]
async fn postgres_drain_blocks_concurrent_re_admission_and_single_conn_pool_never_deadlocks() {
    let fixtures = StorageTestFixtures::load_required();
    let schema = fixtures.fresh_pg_schema();
    let mut config = fixtures
        .open_pg_s3_config(sample_installation_id(32), &schema)
        .await;
    if let notarium_canonical::SqlBackendConfig::Postgres {
        ref mut pool_size, ..
    } = config.sql
    {
        *pool_size = 1;
    }
    let (store, runtime) = CanonicalRuntime::open(config).await.unwrap();
    let space = create_space(&store, 32).await;
    let projection = maintenance_ctx(ServicePurpose::Projection);
    let revocation = maintenance_ctx(ServicePurpose::Revocation);
    let actor = sample_principal_id(32);
    let owner = SpaceContext::new(
        EngineAuthContext::for_human(VerifiedHuman::attest(
            actor.clone(),
            GrantId::from_bytes([32; 16]),
            BTreeMap::from([(
                space.space.id.clone(),
                SpaceGrant {
                    role: SpaceRole::Owner,
                    read_classes: DocClass::all(),
                    write_classes: DocClass::all(),
                    project_root: None,
                },
            )]),
            true,
        )),
        space.scope.clone(),
        projection.budget.clone(),
    )
    .unwrap();

    let handle = store
        .admit_projection_space(&projection, &space.scope)
        .await
        .unwrap();

    // 1. Failing single-item write on pool_size = 1 must return ResourceNotFound, never UnknownCommit.
    let missing = sample_note_id(99);
    let err = store
        .delete_note(
            owner.clone(),
            Mutation {
                identity: CommandIdentity {
                    scope: space.scope.clone(),
                    actor: actor.clone(),
                    key: CommandKey::from_bytes([33; 16]),
                    hash: ContentDigest::from_bytes([33; 32]),
                },
                preconditions: Preconditions::default(),
                input: DeleteNote {
                    note: missing,
                    disposition: DeleteDisposition::Trash,
                },
            },
        )
        .await
        .unwrap_err();
    assert!(
        matches!(err, PortError::Domain(DomainError::ResourceNotFound)),
        "expected ResourceNotFound on pool_size=1 failed write, got {err:?}"
    );

    // 2. Idempotent replay on pool_size = 1 must succeed cleanly without UnknownCommit.
    let note_a = sample_note_id(34);
    let create_cmd = Mutation {
        identity: CommandIdentity {
            scope: space.scope.clone(),
            actor: actor.clone(),
            key: CommandKey::from_bytes([34; 16]),
            hash: ContentDigest::from_bytes([34; 32]),
        },
        preconditions: Preconditions::default(),
        input: notarium_core::ports::CreateNote {
            folder_page: false,
            note: note_a.clone(),
            parent: None,
            slug: "pool-one-a".into(),
            class: DocClass::UserDoc,
            carrier: "# Pool One A\n".into(),
        },
    };
    let created = store
        .create_note(owner.clone(), create_cmd.clone())
        .await
        .unwrap();
    let replayed = store.create_note(owner.clone(), create_cmd).await.unwrap();
    assert_eq!(created.receipt.seq(), replayed.receipt.seq());

    // 3. Suspend space, purge note_a (advances required_erasure_seq immediately),
    //    then commit note_b on pool_size = 1 without self-deadlock.
    store
        .suspend_projection_space(&projection, &space.scope)
        .await
        .unwrap();
    let purged = store
        .delete_note(
            owner.clone(),
            Mutation {
                identity: CommandIdentity {
                    scope: space.scope.clone(),
                    actor: actor.clone(),
                    key: CommandKey::from_bytes([35; 16]),
                    hash: ContentDigest::from_bytes([35; 32]),
                },
                preconditions: Preconditions::default(),
                input: DeleteNote {
                    note: note_a,
                    disposition: DeleteDisposition::Purge,
                },
            },
        )
        .await
        .expect("suspended purge on pool_size=1 must commit cleanly");
    assert_eq!(
        store
            .live_visibility_fence()
            .required_erasure_seq(&space.scope),
        purged.receipt.seq()
    );

    let note_b = sample_note_id(36);
    store
        .create_note(
            owner.clone(),
            Mutation {
                identity: CommandIdentity {
                    scope: space.scope.clone(),
                    actor: actor.clone(),
                    key: CommandKey::from_bytes([36; 16]),
                    hash: ContentDigest::from_bytes([36; 32]),
                },
                preconditions: Preconditions::default(),
                input: notarium_core::ports::CreateNote {
                    folder_page: false,
                    note: note_b,
                    parent: None,
                    slug: "pool-one-b".into(),
                    class: DocClass::UserDoc,
                    carrier: "# Pool One B\n".into(),
                },
            },
        )
        .await
        .expect("subsequent write after suspended purge on pool_size=1 must not self-deadlock");

    // 4. Re-admit the suspended space concurrently with another write on pool_size = 1.
    drop(handle);
    let note_c = sample_note_id(37);
    let (admit_live, write_c) = tokio::join!(
        store.admit_projection_space(&projection, &space.scope),
        store.create_note(
            owner.clone(),
            Mutation {
                identity: CommandIdentity {
                    scope: space.scope.clone(),
                    actor: actor.clone(),
                    key: CommandKey::from_bytes([37; 16]),
                    hash: ContentDigest::from_bytes([37; 32]),
                },
                preconditions: Preconditions::default(),
                input: notarium_core::ports::CreateNote {
                    folder_page: false,
                    note: note_c,
                    parent: None,
                    slug: "pool-one-c".into(),
                    class: DocClass::UserDoc,
                    carrier: "# Pool One C\n".into(),
                },
            },
        ),
    );
    let live_handle =
        admit_live.expect("admit racing write on pool_size=1 must not AB-BA deadlock");
    write_c.expect("write racing admit on pool_size=1 must not AB-BA deadlock");

    // 5. Race fresh admit_projection_space attempts across the entire drain_projection_owner
    //    window (including after gate revocation while set_owner_phase("draining") runs).
    let permit = live_handle.try_read().unwrap();
    let mut drain = pin!(store.drain_projection_owner(&revocation, &space.scope));
    poll_fn(|cx| {
        assert!(drain.as_mut().poll(cx).is_pending());
        Poll::Ready(())
    })
    .await;
    drop(permit);
    let store_admit = store.clone();
    let scope_admit = space.scope.clone();
    let proj_admit = projection.clone();
    let drain_done = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let drain_done_bg = Arc::clone(&drain_done);
    let racer = tokio::spawn(async move {
        let mut reopened = false;
        while !drain_done_bg.load(Ordering::Acquire) {
            if store_admit
                .admit_projection_space(&proj_admit, &scope_admit)
                .await
                .is_ok()
            {
                reopened = true;
            }
            tokio::task::yield_now().await;
        }
        reopened
    });
    drain.await.unwrap();
    drain_done.store(true, Ordering::Release);
    let reopened = racer.await.unwrap();
    assert!(
        !reopened,
        "concurrent admit_projection_space must never reopen admission during drain_projection_owner"
    );
    assert!(store.live_visibility_fence().space(&space.scope).is_err());

    runtime.shutdown().await.unwrap();
    fixtures.drop_pg_schema(&schema).await;
}

#[tokio::test]
async fn postgres_multi_space_pool_size_two_concurrent_purges_never_self_deadlock() {
    let fixtures = StorageTestFixtures::load_required();
    let schema = fixtures.fresh_pg_schema();
    let mut config = fixtures
        .open_pg_s3_config(sample_installation_id(38), &schema)
        .await;
    if let notarium_canonical::SqlBackendConfig::Postgres {
        ref mut pool_size, ..
    } = config.sql
    {
        *pool_size = 2;
    }
    let (store, runtime) = CanonicalRuntime::open(config).await.unwrap();
    let projection = maintenance_ctx(ServicePurpose::Projection);

    let space_a = create_space(&store, 38).await;
    let space_b = create_space(&store, 39).await;
    let _handle_a = store
        .admit_projection_space(&projection, &space_a.scope)
        .await
        .unwrap();
    let _handle_b = store
        .admit_projection_space(&projection, &space_b.scope)
        .await
        .unwrap();

    let make_owner = |space: &SpaceRecord, seed: u8| {
        let actor = sample_principal_id(seed);
        (
            actor.clone(),
            SpaceContext::new(
                EngineAuthContext::for_human(VerifiedHuman::attest(
                    actor,
                    GrantId::from_bytes([seed; 16]),
                    BTreeMap::from([(
                        space.space.id.clone(),
                        SpaceGrant {
                            role: SpaceRole::Owner,
                            read_classes: DocClass::all(),
                            write_classes: DocClass::all(),
                            project_root: None,
                        },
                    )]),
                    true,
                )),
                space.scope.clone(),
                projection.budget.clone(),
            )
            .unwrap(),
        )
    };
    let (actor_a, owner_a) = make_owner(&space_a, 38);
    let (actor_b, owner_b) = make_owner(&space_b, 39);

    for round in 0u8..6 {
        let note_a = sample_note_id(100 + round);
        let note_b = sample_note_id(150 + round);
        let (ca, cb) = tokio::join!(
            store.create_note(
                owner_a.clone(),
                Mutation {
                    identity: CommandIdentity {
                        scope: space_a.scope.clone(),
                        actor: actor_a.clone(),
                        key: CommandKey::from_bytes([100 + round; 16]),
                        hash: ContentDigest::from_bytes([100 + round; 32]),
                    },
                    preconditions: Preconditions::default(),
                    input: notarium_core::ports::CreateNote {
                        folder_page: false,
                        note: note_a.clone(),
                        parent: None,
                        slug: format!("p2-a-{round}"),
                        class: DocClass::UserDoc,
                        carrier: "# A\n".into(),
                    },
                },
            ),
            store.create_note(
                owner_b.clone(),
                Mutation {
                    identity: CommandIdentity {
                        scope: space_b.scope.clone(),
                        actor: actor_b.clone(),
                        key: CommandKey::from_bytes([150 + round; 16]),
                        hash: ContentDigest::from_bytes([150 + round; 32]),
                    },
                    preconditions: Preconditions::default(),
                    input: notarium_core::ports::CreateNote {
                        folder_page: false,
                        note: note_b.clone(),
                        parent: None,
                        slug: format!("p2-b-{round}"),
                        class: DocClass::UserDoc,
                        carrier: "# B\n".into(),
                    },
                },
            ),
        );
        ca.expect("concurrent create on space A with pool_size=2 must succeed");
        cb.expect("concurrent create on space B with pool_size=2 must succeed");

        let (pa, pb) = tokio::join!(
            store.delete_note(
                owner_a.clone(),
                Mutation {
                    identity: CommandIdentity {
                        scope: space_a.scope.clone(),
                        actor: actor_a.clone(),
                        key: CommandKey::from_bytes([200 + round; 16]),
                        hash: ContentDigest::from_bytes([200 + round; 32]),
                    },
                    preconditions: Preconditions::default(),
                    input: DeleteNote {
                        note: note_a,
                        disposition: DeleteDisposition::Purge,
                    },
                },
            ),
            store.delete_note(
                owner_b.clone(),
                Mutation {
                    identity: CommandIdentity {
                        scope: space_b.scope.clone(),
                        actor: actor_b.clone(),
                        key: CommandKey::from_bytes([220 + round; 16]),
                        hash: ContentDigest::from_bytes([220 + round; 32]),
                    },
                    preconditions: Preconditions::default(),
                    input: DeleteNote {
                        note: note_b,
                        disposition: DeleteDisposition::Purge,
                    },
                },
            ),
        );
        let pa = pa.expect("concurrent purge on space A with pool_size=2 must not self-deadlock");
        let pb = pb.expect("concurrent purge on space B with pool_size=2 must not self-deadlock");
        assert!(
            store
                .live_visibility_fence()
                .required_erasure_seq(&space_a.scope)
                >= pa.receipt.seq()
        );
        assert!(
            store
                .live_visibility_fence()
                .required_erasure_seq(&space_b.scope)
                >= pb.receipt.seq()
        );
        assert!(
            store
                .live_visibility_fence()
                .try_read(&space_a.scope)
                .is_ok(),
            "space A fence dropped readable after round {round}"
        );
        assert!(
            store
                .live_visibility_fence()
                .try_read(&space_b.scope)
                .is_ok(),
            "space B fence dropped readable after round {round}"
        );
    }

    runtime.shutdown().await.unwrap();
    fixtures.drop_pg_schema(&schema).await;
}

#[tokio::test]
async fn postgres_pool_size_one_back_to_back_writes_racing_admit_never_abba_deadlock() {
    let fixtures = StorageTestFixtures::load_required();
    let schema = fixtures.fresh_pg_schema();
    let mut config = fixtures
        .open_pg_s3_config(sample_installation_id(42), &schema)
        .await;
    if let notarium_canonical::SqlBackendConfig::Postgres {
        ref mut pool_size, ..
    } = config.sql
    {
        *pool_size = 1;
    }
    // max_batch_items = 1 with zero flush window guarantees back-to-back writes
    // enter flush_single_batch with !rx.is_empty() and cached_pg_conn = Some(...).
    config.writer.max_batch_items = 1;
    config.writer.batch_flush_window = Duration::ZERO;

    let (store, runtime) = CanonicalRuntime::open(config).await.unwrap();
    let projection = maintenance_ctx(ServicePurpose::Projection);

    for round in 0u8..4 {
        let space = create_space(&store, 50 + round).await;

        // Queue 6 direct WriteBatchActor commands alongside admit_projection_space on a
        // non-admitted space (needs_storage_read == false, zero pre-enqueue pool reads).
        // Batch #1 retains cached_pg_conn across the non-empty queue while admit acquires
        // gate.write() and awaits pool.acquire().
        let outcome = tokio::time::timeout(Duration::from_secs(3), async {
            let mut writers = Vec::with_capacity(6);
            for _ in 0..6 {
                let store = store.clone();
                let budget = projection.budget.clone();
                let space_rec = space.clone();
                writers.push(tokio::spawn(async move {
                    store
                        .submit_fixture_write_command(&budget, queued_owner_write(&space_rec))
                        .await
                }));
            }
            tokio::task::yield_now().await;
            let admit = store
                .admit_projection_space(&projection, &space.scope)
                .await;
            let mut results = Vec::with_capacity(6);
            for w in writers {
                results.push(w.await.unwrap());
            }
            (admit, results)
        })
        .await
        .unwrap_or_else(|_| {
            panic!("round {round} AB-BA deadlocked between cached_pg_conn and admit")
        });

        let handle = outcome
            .0
            .expect("admit racing back-to-back writes on pool_size=1 must succeed");
        for (idx, res) in outcome.1.into_iter().enumerate() {
            res.unwrap_or_else(|err| {
                panic!("round {round} write {idx} racing admit on pool_size=1 failed: {err:?}")
            });
        }
        assert!(handle.try_read().is_ok());
    }

    runtime.shutdown().await.unwrap();
    fixtures.drop_pg_schema(&schema).await;
}

#[tokio::test]
async fn postgres_multi_space_trickle_writes_never_starve_admit() {
    let fixtures = StorageTestFixtures::load_required();
    let schema = fixtures.fresh_pg_schema();
    let mut config = fixtures
        .open_pg_s3_config(sample_installation_id(60), &schema)
        .await;
    if let notarium_canonical::SqlBackendConfig::Postgres {
        ref mut pool_size, ..
    } = config.sql
    {
        // pool_size = 3 (> 2): 3 per-Space WriteBatchActor workers = 100% of the pool if
        // idle workers retain cached_pg_conn across the 50ms idle receive timeout.
        *pool_size = 3;
    }
    let (store, runtime) = CanonicalRuntime::open(config).await.unwrap();
    let projection = maintenance_ctx(ServicePurpose::Projection);
    let revocation = maintenance_ctx(ServicePurpose::Revocation);

    let trickle_spaces = [
        create_space(&store, 61).await,
        create_space(&store, 62).await,
        create_space(&store, 63).await,
    ];
    let target_spaces = [
        create_space(&store, 64).await,
        create_space(&store, 65).await,
        create_space(&store, 66).await,
    ];

    // Start 3 trickle writers (one per space, every 15ms < 50ms idle worker timeout) using
    // direct WriteBatchActor submissions (no pre-enqueue pool read). If idle workers retained
    // cached_pg_conn on pool_size >= 3, all 3 sockets would remain pinned indefinitely and
    // starve admit/drain on target_spaces past the 1s timeout.
    let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let ready = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let mut handles = Vec::new();
    for (idx, space) in trickle_spaces.iter().enumerate() {
        let space_rec = space.clone();
        let store = store.clone();
        let budget = projection.budget.clone();
        let stop = Arc::clone(&stop);
        let ready = Arc::clone(&ready);
        handles.push(tokio::spawn(async move {
            let mut seq = 0u32;
            while !stop.load(Ordering::Acquire) {
                seq += 1;
                store
                    .submit_fixture_write_command(&budget, queued_owner_write(&space_rec))
                    .await
                    .unwrap_or_else(|err| panic!("trickle writer {idx} seq {seq} failed: {err:?}"));
                if seq == 1 {
                    ready.fetch_add(1, Ordering::Release);
                }
                tokio::time::sleep(Duration::from_millis(15)).await;
            }
        }));
    }

    tokio::time::timeout(Duration::from_secs(2), async {
        while ready.load(Ordering::Acquire) < 3 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("all 3 trickle workers must complete initial commit");

    for (idx, target) in target_spaces.iter().enumerate() {
        let handle = tokio::time::timeout(
            Duration::from_secs(1),
            store.admit_projection_space(&projection, &target.scope),
        )
        .await
        .unwrap_or_else(|_| panic!("target {idx} admit starved under pool_size=3 trickle writes"))
        .expect("admit must succeed under pool_size=3 trickle writes");
        assert!(handle.try_read().is_ok());
        drop(handle);
        tokio::time::timeout(
            Duration::from_secs(1),
            store.drain_projection_owner(&revocation, &target.scope),
        )
        .await
        .unwrap_or_else(|_| panic!("target {idx} drain starved under pool_size=3 trickle writes"))
        .expect("drain must succeed under pool_size=3 trickle writes");
    }

    stop.store(true, Ordering::Release);
    for h in handles {
        h.await.unwrap();
    }

    runtime.shutdown().await.unwrap();
    fixtures.drop_pg_schema(&schema).await;
}

#[tokio::test]
async fn mixed_batch_retires_lookups_at_the_purge_but_waits_for_the_tail_on_delivery() {
    let root = TempDataRoot::new("visibility-mixed-purge");
    let config = CanonicalConfig::local_default(sample_installation_id(76), root.data_root());
    let (store, runtime) = CanonicalRuntime::open(config.clone()).await.unwrap();
    let projection = maintenance_ctx(ServicePurpose::Projection);
    let space = create_space(&store, 76).await;
    let (_, _, note) = folder_and_note(&store, &space).await;
    let admitted = store
        .admit_projection_space(&projection, &space.scope)
        .await
        .unwrap();
    let before = admitted.try_read().unwrap().head();

    // Hold a separate command after batch assembly so the actor sees the
    // purge and ordinary write together on the next mailbox drain.
    let hold = store.acquire_writer_safe_point().await.unwrap();
    tokio::select! {
        result = store.submit_fixture_write_command(&projection.budget, queued_owner_write(&space)) =>
            panic!("writer bypassed safe point: {result:?}"),
        blocked = store.wait_for_writer_safe_point_block_for_test() => blocked.unwrap(),
        _ = tokio::time::sleep(Duration::from_secs(3)) => panic!("writer did not reach safe point"),
    }
    assert!(!store.has_active_sqlite_writes_for_test().unwrap());
    let mutation = Mutation {
        identity: CommandIdentity {
            scope: space.scope.clone(),
            actor: space.owner.clone(),
            key: CommandKey::from_bytes([76; 16]),
            hash: ContentDigest::from_bytes([76; 32]),
        },
        preconditions: Preconditions::default(),
        input: DeleteNote {
            note,
            disposition: DeleteDisposition::Purge,
        },
    };
    let mut purge = pin!(store.delete_note(owner_ctx(&space), mutation.clone()));
    poll_fn(|cx| {
        assert!(purge.as_mut().poll(cx).is_pending());
        if store.has_active_sqlite_writes_for_test().unwrap() {
            Poll::Ready(())
        } else {
            Poll::Pending
        }
    })
    .await;
    let mut tail =
        pin!(store.submit_fixture_write_command(&projection.budget, queued_owner_write(&space)));
    poll_fn(|cx| {
        assert!(tail.as_mut().poll(cx).is_pending());
        Poll::Ready(())
    })
    .await;
    drop(hold);

    let purge_seq = purge.await.unwrap().receipt.seq();
    let through = SpaceSeq::new(tail.await.unwrap()).unwrap();
    assert_eq!(through, purge_seq.checked_next().unwrap());
    assert_eq!(admitted.try_read().unwrap().required_erasure_seq(), through);
    assert_eq!(
        store
            .live_visibility_fence()
            .required_erasure_seq(&space.scope),
        through
    );
    let lookup = |seq| {
        Arc::new(SeqLookup {
            note: sample_note_id(78),
            generation: ProjectionGeneration::new(1).unwrap(),
            seq,
        })
    };
    let stale = store
        .admit_projection_space_with_lookup(&projection, &space.scope, lookup(before))
        .await
        .map(|_| ());
    assert_validation_err(&stale, ValidationReason::NotReady);
    let recovered = store
        .admit_projection_space_with_lookup(&projection, &space.scope, lookup(purge_seq))
        .await
        .unwrap();
    assert_eq!(
        recovered.try_read().unwrap().required_erasure_seq(),
        through
    );

    // A later ordinary batch must neither clear the delivery floor nor
    // force recovery to wait for unrelated commands at the current head.
    let later = store
        .submit_fixture_write_command(&projection.budget, queued_owner_write(&space))
        .await
        .unwrap();
    assert!(later > through.get());
    store
        .drain_projection_owner(&maintenance_ctx(ServicePurpose::Revocation), &space.scope)
        .await
        .unwrap();
    assert!(recovered.try_read().is_err());
    let readmitted = store
        .admit_projection_space_with_lookup(&projection, &space.scope, lookup(purge_seq))
        .await
        .unwrap();
    assert_eq!(
        readmitted.try_read().unwrap().required_erasure_seq(),
        through
    );
    runtime.shutdown().await.unwrap();

    let (fresh, runtime) = CanonicalRuntime::open(config).await.unwrap();
    let replay = fresh
        .delete_note(owner_ctx(&space), mutation)
        .await
        .unwrap();
    assert_eq!(replay.receipt.seq(), purge_seq);
    let floor = fresh
        .live_visibility_fence()
        .required_erasure_seq(&space.scope);
    assert!((purge_seq..=through).contains(&floor));
    let cold = fresh
        .admit_projection_space_with_lookup(&projection, &space.scope, lookup(purge_seq))
        .await
        .unwrap();
    assert_eq!(cold.try_read().unwrap().required_erasure_seq(), through);
    runtime.shutdown().await.unwrap();
}

#[tokio::test]
async fn admit_rejects_stale_lookup_across_repeated_retries_after_unadmitted_purge() {
    let root = TempDataRoot::new("visibility-retired-floor");
    let config = CanonicalConfig::local_default(sample_installation_id(77), root.data_root());
    let (store, runtime) = CanonicalRuntime::open(config.clone()).await.unwrap();
    let projection = maintenance_ctx(ServicePurpose::Projection);

    let space = create_space(&store, 77).await;
    let ctx = owner_ctx(&space);
    let note_id = sample_note_id(77);
    store
        .commit_synthetic_note_batch_for_test(
            &space.scope,
            space.active_epoch,
            &space.owner,
            vec![SyntheticNoteSpec {
                note_id: note_id.clone(),
                parent_folder: None,
                slug: "ephemeral".into(),
                title: "Ephemeral".into(),
                doc_class: DocClass::UserDoc,
                lifecycle: Lifecycle::Active,
                carrier: "# Ephemeral\n".into(),
                fields: BTreeMap::new(),
            }],
        )
        .await
        .unwrap();
    let pre_purge_seq = store
        .read_space(&space.scope.space_id)
        .await
        .unwrap()
        .last_seq;

    // Purge while the Space is unadmitted (GateData::Empty).
    let purged = store
        .delete_note(
            ctx.clone(),
            Mutation {
                identity: CommandIdentity {
                    scope: space.scope.clone(),
                    actor: space.owner.clone(),
                    key: CommandKey::from_bytes([77; 16]),
                    hash: ContentDigest::from_bytes([77; 32]),
                },
                preconditions: Preconditions::default(),
                input: DeleteNote {
                    note: note_id.clone(),
                    disposition: DeleteDisposition::Purge,
                },
            },
        )
        .await
        .unwrap();

    let post_purge_seq = store
        .read_space(&space.scope.space_id)
        .await
        .unwrap()
        .last_seq;
    assert_eq!(post_purge_seq, purged.receipt.seq());
    assert!(post_purge_seq > pre_purge_seq);
    assert_eq!(
        store
            .live_visibility_fence()
            .required_erasure_seq(&space.scope),
        post_purge_seq
    );

    let gen1 = ProjectionGeneration::new(1).unwrap();
    let stale_lookup: Arc<dyn LiveDenseLookup> = Arc::new(SeqLookup {
        note: note_id.clone(),
        generation: gen1,
        seq: pre_purge_seq,
    });

    // Repeated retries MUST reject the pre-purge lookup.
    for _ in 0..2 {
        let res = store
            .admit_projection_space_with_lookup(
                &projection,
                &space.scope,
                Arc::clone(&stale_lookup),
            )
            .await
            .map(|_| ());
        assert_validation_err(&res, ValidationReason::NotReady);
    }

    // Reopening from cold storage MUST also reject the pre-purge lookup using
    // canonical `revision_purge_fences` and accept a fresh post-purge lookup.
    drop(store);
    runtime.shutdown().await.unwrap();
    let (reopened, reopened_runtime) = CanonicalRuntime::open(config).await.unwrap();
    let res_cold = reopened
        .admit_projection_space_with_lookup(&projection, &space.scope, stale_lookup)
        .await
        .map(|_| ());
    assert_validation_err(&res_cold, ValidationReason::NotReady);

    let fresh_lookup: Arc<dyn LiveDenseLookup> = Arc::new(SeqLookup {
        note: note_id,
        generation: gen1,
        seq: post_purge_seq,
    });
    let admitted = reopened
        .admit_projection_space_with_lookup(&projection, &space.scope, fresh_lookup)
        .await
        .unwrap();
    assert_eq!(
        admitted.try_read().unwrap().required_erasure_seq(),
        post_purge_seq
    );

    reopened_runtime.shutdown().await.unwrap();
}

#[tokio::test]
async fn restore_rotation_returns_not_ready_for_new_incarnation_and_releases_old_lookup() {
    use notarium_core::{model::HistoryScope, ports::BackupParticipantPort, receipt::ChangeCursor};

    let temp = TempDataRoot::new("visibility-restore-rotation");
    let config = CanonicalConfig::local_default(sample_installation_id(95), temp.data_root());
    let (store, runtime) = CanonicalRuntime::open(config).await.unwrap();
    let projection = maintenance_ctx(ServicePurpose::Projection);
    let space = create_space(&store, 95).await;
    let note_id = NoteId::from_bytes([95; 16]);
    let gen1 = ProjectionGeneration::new(1).unwrap();
    let old_lookup: Arc<dyn LiveDenseLookup> = Arc::new(SeqLookup {
        note: note_id,
        generation: gen1,
        seq: space.last_seq,
    });
    let weak_old_lookup = Arc::downgrade(&old_lookup);
    let _admitted_i1 = store
        .admit_projection_space_with_lookup(&projection, &space.scope, old_lookup)
        .await
        .unwrap();
    assert!(
        weak_old_lookup.upgrade().is_some(),
        "admitted LiveState must hold lookup before restore"
    );

    let scope_i2 = HistoryScope {
        space_id: space.scope.space_id.clone(),
        incarnation: sample_incarnation(195),
    };
    let cursor = ChangeCursor {
        scope: scope_i2.clone(),
        after: space.last_seq,
    };
    store
        .restore_cursors(maintenance_ctx(ServicePurpose::Restore), vec![cursor])
        .await
        .unwrap();

    // Stale pre-restore lookup must be released immediately on visibility invalidation.
    assert!(
        weak_old_lookup.upgrade().is_none(),
        "restore invalidation must drop pre-restore DenseLookup rather than pinning old generation handles"
    );

    // Valid post-restore scope (S, I2) must see NotReady (not HistoryIncarnationMismatch)
    // across all three LiveLifecycleFence read entrypoints until (S, I2) is admitted.
    let fence = store.live_visibility_fence();
    let read_budget = projection.budget.clone();
    assert_validation_err(
        &fence.space(&scope_i2).map(|_| ()),
        ValidationReason::NotReady,
    );
    assert_validation_err(
        &fence.read_space(&scope_i2, &read_budget).await.map(|_| ()),
        ValidationReason::NotReady,
    );
    assert_validation_err(
        &fence
            .read_verified_for_projection(&scope_i2, &read_budget)
            .await
            .map(|_| ()),
        ValidationReason::NotReady,
    );

    // Once (S, I2) is admitted, (S, I2) succeeds and stale (S, I1) is rejected as
    // HistoryIncarnationMismatch.
    let _admitted_i2 = store
        .admit_projection_space(&projection, &scope_i2)
        .await
        .unwrap();
    assert!(fence.space(&scope_i2).is_ok());
    assert_validation_err(
        &fence.space(&space.scope).map(|_| ()),
        ValidationReason::HistoryIncarnationMismatch,
    );

    runtime.shutdown().await.unwrap();
}

#[tokio::test]
async fn invalidated_dense_lookup_state_never_resurrects_readable_on_subsequent_write() {
    let temp = TempDataRoot::new("visibility-no-resurrect");
    let config = CanonicalConfig::local_default(sample_installation_id(96), temp.data_root());
    let (store, runtime) = CanonicalRuntime::open(config).await.unwrap();
    let projection = maintenance_ctx(ServicePurpose::Projection);
    let space = create_space(&store, 96).await;
    let ctx = owner_ctx(&space);

    let note_1 = sample_note_id(96);
    let cmd_id = |b: u8| CommandIdentity {
        scope: space.scope.clone(),
        actor: space.owner.clone(),
        key: CommandKey::from_bytes([b; 16]),
        hash: ContentDigest::from_bytes([b; 32]),
    };
    store
        .create_note(
            ctx.clone(),
            Mutation {
                identity: cmd_id(0x60),
                preconditions: Preconditions::default(),
                input: notarium_core::ports::CreateNote {
                    folder_page: false,
                    note: note_1.clone(),
                    parent: None,
                    slug: "dense-one".into(),
                    class: DocClass::UserDoc,
                    carrier: "# Dense One\n".into(),
                },
            },
        )
        .await
        .unwrap();

    // Admit with dense lookup so `note_1` is stored ONLY in `state.dense`, not `state.delta`.
    let lookup: Arc<dyn LiveDenseLookup> = Arc::new(OneNote(
        note_1.clone(),
        Some(ProjectionGeneration::new(1).unwrap()),
    ));
    let admitted = store
        .admit_projection_space_with_lookup(&projection, &space.scope, lookup)
        .await
        .unwrap();
    {
        let permit = admitted.try_read().unwrap();
        assert!(matches!(
            permit
                .classify(&ctx, &note_1, false, Default::default())
                .unwrap(),
            LiveNoteStatus::ActiveVisible(_)
        ));
    }

    // Trigger `LiveWriteSet::drop` invalidation (`readable = false`, `lookup = None`)
    // via a rolled-back unknown commit while `state.dense` still holds `note_1`.
    store
        .writer_faults()
        .unwrap()
        .rollback_commit_response_once
        .store(true, Ordering::SeqCst);
    let note_rb = sample_note_id(97);
    let unknown_err = store
        .create_note(
            ctx.clone(),
            Mutation {
                identity: cmd_id(0x61),
                preconditions: Preconditions::default(),
                input: notarium_core::ports::CreateNote {
                    folder_page: false,
                    note: note_rb,
                    parent: None,
                    slug: "dense-rb".into(),
                    class: DocClass::UserDoc,
                    carrier: "# Rolled Back\n".into(),
                },
            },
        )
        .await
        .expect_err("fault-injected rollback must report UnknownCommit");
    assert!(matches!(
        unknown_err,
        PortError::Unavailable(ref f) if f.effect() == CommitEffect::Unknown
    ));

    let fence = store.live_visibility_fence();
    assert_validation_err(
        &fence.space(&space.scope).map(|_| ()),
        ValidationReason::NotReady,
    );

    // A subsequent normal write runs `LiveWriteSet::published`. It must NOT
    // flip the invalidated `LiveState` back to `readable = true` with dropped lookup!
    let note_2 = sample_note_id(98);
    store
        .create_note(
            ctx.clone(),
            Mutation {
                identity: cmd_id(0x62),
                preconditions: Preconditions::default(),
                input: notarium_core::ports::CreateNote {
                    folder_page: false,
                    note: note_2.clone(),
                    parent: None,
                    slug: "dense-two".into(),
                    class: DocClass::UserDoc,
                    carrier: "# Dense Two\n".into(),
                },
            },
        )
        .await
        .unwrap();

    assert_validation_err(
        &fence.space(&space.scope).map(|_| ()),
        ValidationReason::NotReady,
    );
    assert_validation_err(&admitted.try_read().map(|_| ()), ValidationReason::NotReady);

    // Full re-admission re-seeds all notes so both `note_1` and `note_2` stay ActiveVisible.
    let re_admitted = store
        .admit_projection_space(&projection, &space.scope)
        .await
        .unwrap();
    {
        let permit = re_admitted.try_read().unwrap();
        assert!(matches!(
            permit
                .classify(&ctx, &note_1, false, Default::default())
                .unwrap(),
            LiveNoteStatus::ActiveVisible(_)
        ));
        assert!(matches!(
            permit
                .classify(&ctx, &note_2, false, Default::default())
                .unwrap(),
            LiveNoteStatus::ActiveVisible(_)
        ));
    }

    runtime.shutdown().await.unwrap();
}

#[tokio::test]
async fn post_restore_unadmitted_space_allows_suspend_and_pg_drain_and_preserves_erasure_floors() {
    use notarium_core::{model::HistoryScope, ports::BackupParticipantPort};

    // Part 1 (SQLite): verify post-restore `(S, I2)` erasure floors are not
    // clobbered by stale `(S, I1)` state, and `suspend_projection_space` rejects
    // stale `(S, I1)` while accepting valid `(S, I2)` before re-admission.
    {
        let temp = TempDataRoot::new("visibility-restore-suspend-floors");
        let config = CanonicalConfig::local_default(sample_installation_id(99), temp.data_root());
        let (store, runtime) = CanonicalRuntime::open(config).await.unwrap();
        let projection = maintenance_ctx(ServicePurpose::Projection);
        let space = create_space(&store, 99).await;
        let ctx_i1 = owner_ctx(&space);

        let n1 = sample_note_id(199);
        let n2 = sample_note_id(200);
        let n3 = sample_note_id(201);
        for (idx, (id, slug)) in [(&n1, "n1"), (&n2, "n2"), (&n3, "n3")]
            .into_iter()
            .enumerate()
        {
            store
                .create_note(
                    ctx_i1.clone(),
                    Mutation {
                        identity: CommandIdentity {
                            scope: space.scope.clone(),
                            actor: space.owner.clone(),
                            key: CommandKey::from_bytes([0x70 + idx as u8; 16]),
                            hash: ContentDigest::from_bytes([0x70 + idx as u8; 32]),
                        },
                        preconditions: Preconditions::default(),
                        input: notarium_core::ports::CreateNote {
                            folder_page: false,
                            note: id.clone(),
                            parent: None,
                            slug: slug.into(),
                            class: DocClass::UserDoc,
                            carrier: format!("# {slug}\n"),
                        },
                    },
                )
                .await
                .unwrap();
        }
        let _admitted_i1 = store
            .admit_projection_space(&projection, &space.scope)
            .await
            .unwrap();
        let first_purge = Mutation {
            identity: CommandIdentity {
                scope: space.scope.clone(),
                actor: space.owner.clone(),
                key: CommandKey::from_bytes([0x75; 16]),
                hash: ContentDigest::from_bytes([0x75; 32]),
            },
            preconditions: Preconditions::default(),
            input: DeleteNote {
                note: n1,
                disposition: DeleteDisposition::Purge,
            },
        };
        let initial = store
            .delete_note(ctx_i1.clone(), first_purge.clone())
            .await
            .unwrap();

        // Leave the replay reply queued until the next incarnation has
        // committed its own purge. The caller no longer owns the Space gate.
        let (committed, resume) = store.pause_next_visibility_commit_for_test();
        let mut replay = pin!(store.delete_note(ctx_i1, first_purge));
        tokio::select! {
            result = &mut replay => panic!("replay finished before writer pause: {result:?}"),
            observed = committed => observed.unwrap(),
            _ = tokio::time::sleep(Duration::from_secs(3)) => panic!("writer did not reach replay commit"),
        }
        resume.send(()).unwrap();

        let after_seq = store
            .read_space(&space.scope.space_id)
            .await
            .unwrap()
            .last_seq;
        let scope_i2 = HistoryScope {
            space_id: space.scope.space_id.clone(),
            incarnation: sample_incarnation(209),
        };
        store
            .restore_cursors(
                maintenance_ctx(ServicePurpose::Restore),
                vec![ChangeCursor {
                    scope: scope_i2.clone(),
                    after: after_seq,
                }],
            )
            .await
            .unwrap();

        let rec_i2 = store.read_space(&scope_i2.space_id).await.unwrap();
        let ctx_i2 = owner_ctx(&rec_i2);
        // Purge a note under `(S, I2)` before `(S, I2)` is re-admitted, then perform
        // another write: `(S, I2)` required_erasure_seq must remain monotonic and
        // must not be wiped by stale `(S, I1)` state.
        let purge_i2 = store
            .delete_note(
                ctx_i2.clone(),
                Mutation {
                    identity: CommandIdentity {
                        scope: scope_i2.clone(),
                        actor: rec_i2.owner.clone(),
                        key: CommandKey::from_bytes([0x76; 16]),
                        hash: ContentDigest::from_bytes([0x76; 32]),
                    },
                    preconditions: Preconditions::default(),
                    input: DeleteNote {
                        note: n2,
                        disposition: DeleteDisposition::Purge,
                    },
                },
            )
            .await
            .unwrap();
        let n4 = sample_note_id(202);
        store
            .create_note(
                ctx_i2.clone(),
                Mutation {
                    identity: CommandIdentity {
                        scope: scope_i2.clone(),
                        actor: rec_i2.owner.clone(),
                        key: CommandKey::from_bytes([0x77; 16]),
                        hash: ContentDigest::from_bytes([0x77; 32]),
                    },
                    preconditions: Preconditions::default(),
                    input: notarium_core::ports::CreateNote {
                        folder_page: false,
                        note: n4,
                        parent: None,
                        slug: "n4".into(),
                        class: DocClass::UserDoc,
                        carrier: "# n4\n".into(),
                    },
                },
            )
            .await
            .unwrap();

        let fence = store.live_visibility_fence();
        assert!(
            fence.required_erasure_seq(&scope_i2) >= purge_i2.receipt.seq(),
            "subsequent write on unadmitted (S, I2) must not clobber (S, I2) erasure floor with stale (S, I1)"
        );

        let replayed = replay.await.unwrap();
        assert!(replayed.replayed);
        assert_eq!(replayed.receipt.seq(), initial.receipt.seq());
        assert_eq!(
            fence.required_erasure_seq(&scope_i2),
            purge_i2.receipt.seq()
        );
        assert_eq!(fence.required_erasure_seq(&space.scope), SpaceSeq::ZERO);

        // Stale `(S, I1)` suspend must fail with HistoryIncarnationMismatch;
        // valid `(S, I2)` suspend before re-admission must succeed.
        assert_validation_err(
            &store
                .suspend_projection_space(&projection, &space.scope)
                .await,
            ValidationReason::HistoryIncarnationMismatch,
        );
        store
            .suspend_projection_space(&projection, &scope_i2)
            .await
            .expect("suspend_projection_space on valid post-restore (S, I2) must succeed");

        runtime.shutdown().await.unwrap();
    }

    // Part 2 (PostgreSQL): post-restore `drain_projection_owner(&scope_i2)` must
    // reject stale `(S, I1)` without wiping state, succeed on valid `(S, I2)` before
    // re-admission, and unblock Pod B's `advance_space_lease` takeover.
    {
        let fixtures = StorageTestFixtures::load_required();
        let schema = fixtures.fresh_pg_schema();
        let install = sample_installation_id(102);
        let (pod_a, rt_a) =
            CanonicalRuntime::open(fixtures.open_pg_s3_config(install.clone(), &schema).await)
                .await
                .unwrap();
        let (pod_b, rt_b) =
            CanonicalRuntime::open(fixtures.open_pg_s3_config(install, &schema).await)
                .await
                .unwrap();
        let projection = maintenance_ctx(ServicePurpose::Projection);
        let revocation = maintenance_ctx(ServicePurpose::Revocation);

        let space = create_space(&pod_a, 102).await;
        let _admitted_i1 = pod_a
            .admit_projection_space(&projection, &space.scope)
            .await
            .unwrap();

        let scope_i2 = HistoryScope {
            space_id: space.scope.space_id.clone(),
            incarnation: sample_incarnation(212),
        };
        pod_a
            .restore_cursors(
                maintenance_ctx(ServicePurpose::Restore),
                vec![ChangeCursor {
                    scope: scope_i2.clone(),
                    after: space.last_seq,
                }],
            )
            .await
            .unwrap();
        let rec_i2 = pod_a.read_space(&scope_i2.space_id).await.unwrap();

        // Stale `(S, I1)` drain must fail HistoryIncarnationMismatch without breaking `(S, I2)` drain.
        assert_validation_err(
            &pod_a
                .drain_projection_owner(&revocation, &space.scope)
                .await,
            ValidationReason::HistoryIncarnationMismatch,
        );
        // Valid `(S, I2)` drain before re-admission must succeed and release PG ownership.
        pod_a
            .drain_projection_owner(&revocation, &scope_i2)
            .await
            .expect("drain_projection_owner on valid post-restore (S, I2) must succeed before re-admission");

        let next_epoch = rec_i2.active_epoch.checked_next().unwrap();
        assert_eq!(
            pod_b
                .advance_space_lease(&revocation, &scope_i2, next_epoch)
                .await
                .expect(
                    "Pod B advance_space_lease must succeed after Pod A drains post-restore (S, I2)"
                ),
            next_epoch
        );

        rt_a.shutdown().await.unwrap();
        rt_b.shutdown().await.unwrap();
        fixtures.drop_pg_schema(&schema).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn folder_page_create_does_not_classify_as_superseding_prior_revision() {
    use notarium_core::ports::CreateNote;

    async fn verify(store: &CanonicalStore, seed: u8) {
        let space = create_space(store, seed).await;
        let (folder, _rev, existing) = folder_and_note(store, &space).await;
        let projection = maintenance_ctx(ServicePurpose::Projection);
        let held = store
            .admit_projection_space(&projection, &space.scope)
            .await
            .unwrap();
        let initial_cut = held.try_read().unwrap().head();
        let ctx = owner_ctx(&space);

        // Mutate the existing note so it enters the live supersession journal.
        let edited = store
            .delete_note(
                ctx.clone(),
                Mutation {
                    identity: CommandIdentity {
                        scope: space.scope.clone(),
                        actor: space.owner.clone(),
                        key: CommandKey::from_bytes([
                            seed, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1,
                        ]),
                        hash: ContentDigest::from_bytes([seed; 32]),
                    },
                    preconditions: Preconditions::default(),
                    input: DeleteNote {
                        note: existing.clone(),
                        disposition: DeleteDisposition::Trash,
                    },
                },
            )
            .await
            .unwrap();
        let edited_seq = edited.receipt.seq();
        assert!(
            !held
                .try_read()
                .unwrap()
                .revision_unchanged_since(&existing, initial_cut)
        );
        assert!(
            held.try_read()
                .unwrap()
                .revision_unchanged_since(&existing, edited_seq)
        );

        // Create a brand-new folder page (`folder_page: true`), which allocates
        // two sequences (`created_seq = S`, `updated_seq = S + 1`). Because its
        // sole note event is `op_kind='create'`, `NOTES_DELTA` must emit
        // `supersedes_prior = false` and must NOT record `cover_note` as
        // superseding a prior revision.
        let cover_note = sample_note_id(seed.wrapping_add(50));
        let created_cover = store
            .create_note(
                ctx.clone(),
                Mutation {
                    identity: CommandIdentity {
                        scope: space.scope.clone(),
                        actor: space.owner.clone(),
                        key: CommandKey::from_bytes([
                            seed, 2, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 2,
                        ]),
                        hash: ContentDigest::from_bytes([seed.wrapping_add(1); 32]),
                    },
                    preconditions: Preconditions::default(),
                    input: CreateNote {
                        note: cover_note.clone(),
                        parent: Some(folder.clone()),
                        slug: "index".into(),
                        class: DocClass::UserDoc,
                        carrier: "# Folder Cover\nIntro".into(),
                        folder_page: true,
                    },
                },
            )
            .await
            .unwrap();
        let cover_seq = created_cover.receipt.seq();
        assert!(cover_seq > edited_seq);
        assert!(
            held.try_read()
                .unwrap()
                .revision_unchanged_since(&cover_note, edited_seq),
            "brand-new CreateNote(folder_page=true) must NOT be recorded as superseding a prior revision"
        );
        assert!(
            !held
                .try_read()
                .unwrap()
                .revision_unchanged_since(&existing, initial_cut)
        );

        // Positive control: a subsequent non-create mutation on the folder cover
        // MUST record `supersedes_prior = true` so `revision_unchanged_since(cover, cover_seq)` flips to false.
        let trashed_cover = store
            .delete_note(
                ctx,
                Mutation {
                    identity: CommandIdentity {
                        scope: space.scope.clone(),
                        actor: space.owner.clone(),
                        key: CommandKey::from_bytes([
                            seed, 3, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 3,
                        ]),
                        hash: ContentDigest::from_bytes([seed.wrapping_add(2); 32]),
                    },
                    preconditions: Preconditions::default(),
                    input: DeleteNote {
                        note: cover_note.clone(),
                        disposition: DeleteDisposition::Trash,
                    },
                },
            )
            .await
            .unwrap();
        assert!(trashed_cover.receipt.seq() > cover_seq);
        assert!(
            !held
                .try_read()
                .unwrap()
                .revision_unchanged_since(&cover_note, cover_seq),
            "subsequent non-create mutation on folder cover must mark prior revision superseded"
        );
    }

    // SQLite
    {
        let root = TempDataRoot::new("folder-page-fence-sqlite");
        let (store, rt) = CanonicalRuntime::open(CanonicalConfig::local_default(
            sample_installation_id(103),
            root.data_root(),
        ))
        .await
        .unwrap();
        verify(&store, 103).await;
        rt.shutdown().await.unwrap();
    }

    // PostgreSQL + S3
    {
        let fixtures = StorageTestFixtures::load_required();
        let schema = fixtures.fresh_pg_schema();
        let (store, rt) = CanonicalRuntime::open(
            fixtures
                .open_pg_s3_config(sample_installation_id(104), &schema)
                .await,
        )
        .await
        .unwrap();
        verify(&store, 104).await;
        rt.shutdown().await.unwrap();
        fixtures.drop_pg_schema(&schema).await;
    }
}
