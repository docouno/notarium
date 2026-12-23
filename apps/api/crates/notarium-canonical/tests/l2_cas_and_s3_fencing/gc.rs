use super::*;
use notarium_canonical::blobs::{PreparedBlobSource, StagedBlobTicket, gc::MAX_GC_RETIREMENTS};
use notarium_core::error::CommitEffect;
use std::time::Duration;

fn claim(owner: &NoteId, ticket: StagedBlobTicket) -> BlobReferenceClaim {
    BlobReferenceClaim {
        owner_kind: BlobOwnerKind::NoteRevision,
        owner_id: owner.to_string(),
        owner_rev_id: "rev".into(),
        resource_key: "carrier".into(),
        ticket,
    }
}

async fn bind(
    store: &CanonicalStore,
    scope: &HistoryScope,
    epoch: LeaseEpoch,
    owner: &NoteId,
    ticket: StagedBlobTicket,
) {
    store
        .commit_blob_reference_claim(scope, epoch, claim(owner, ticket), None, None)
        .await
        .unwrap();
}

async fn orphan(
    store: &CanonicalStore,
    scope: &HistoryScope,
    epoch: LeaseEpoch,
    seed: u8,
) -> PreparedBlobSource {
    let owner = NoteId::from_bytes([seed; 16]);
    let prepared = store.prepare_blob(&[seed; 512]).unwrap();
    let ticket = store.stage_blob(scope, epoch, &prepared).await.unwrap();
    bind(store, scope, epoch, &owner, ticket).await;
    store
        .release_blob_owner_references(scope, epoch, BlobOwnerKind::NoteRevision, owner.as_str())
        .await
        .unwrap();
    prepared
}

async fn mature(store: &CanonicalStore) {
    store
        .execute_diagnostic_write_sql_for_test(
            "UPDATE blob_catalog SET quarantined_at_ms=0 WHERE ref_count=0",
        )
        .await
        .unwrap();
}

async fn publication_path(
    root: &TempDataRoot,
    store: &CanonicalStore,
    scope: &HistoryScope,
    digest: notarium_core::ids::ContentDigest,
) -> std::path::PathBuf {
    let publication = store
        .active_blob_publication_id_for_test(&scope.space_id, digest)
        .await
        .unwrap()
        .unwrap();
    root.data_root().blob(&scope.space_id, &publication)
}

fn block_cleanup(path: std::path::PathBuf) -> std::path::PathBuf {
    std::fs::remove_file(&path).unwrap();
    std::fs::create_dir(&path).unwrap();
    path
}

#[tokio::test]
async fn local_ticket_survives_retirement_of_the_preceding_publication() {
    #[cfg(unix)]
    use std::os::unix::fs::MetadataExt;

    let root = TempDataRoot::new("gc-replay-ticket");
    let config = CanonicalConfig::local_default(sample_installation_id(44), root.data_root());
    let (store, runtime) = CanonicalRuntime::open(config).await.unwrap();
    let (scope, epoch) = init_test_space(&store, 44).await;
    let prepared = orphan(&store, &scope, epoch, 40).await;
    let path = publication_path(&root, &store, &scope, prepared.digest()).await;
    #[cfg(unix)]
    let original = std::fs::File::open(&path).unwrap();
    #[cfg(unix)]
    assert_eq!(original.metadata().unwrap().nlink(), 1);
    let ticket = store.stage_blob(&scope, epoch, &prepared).await.unwrap();
    let next = root
        .data_root()
        .blob(&scope.space_id, ticket.publication_id());
    assert_ne!(next, path);
    assert_eq!(
        store
            .advance_space_lease(&maintenance_ctx(ServicePurpose::Revocation), &scope, epoch)
            .await
            .unwrap(),
        epoch
    );
    assert!(path.exists());
    mature(&store).await;
    let budget = maintenance_ctx(ServicePurpose::Backup).budget;
    assert_eq!(
        store
            .sweep_blob_gc(&budget, &scope, epoch, None)
            .await
            .unwrap()
            .retirements,
        1
    );
    tokio::time::timeout(Duration::from_secs(5), async {
        while path.exists() || !store.storage_cleanup_idle_for_test() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("retirement removes only the preceding publication");
    #[cfg(unix)]
    assert_eq!(original.metadata().unwrap().nlink(), 0);
    assert!(next.is_file());
    bind(&store, &scope, epoch, &NoteId::from_bytes([41; 16]), ticket).await;
    assert_eq!(
        store
            .read_verified_blob(&scope, prepared.digest())
            .await
            .unwrap(),
        [40; 512]
    );
    runtime.shutdown().await.unwrap();
}

#[tokio::test]
async fn s3_confirmation_recovers_missing_put_versions_and_pins_the_held_read() {
    use notarium_canonical::blobs::s3::S3BlobStore;
    use notarium_core::{ids::BackupId, ports::BackupParticipantPort};

    let fixtures = StorageTestFixtures::load_required();
    let schema = fixtures.fresh_pg_schema();
    let s3 = fixtures.s3_config(
        fixtures.fresh_s3_bucket("cas-versions"),
        S3BucketModePolicy::DetectFromBucket,
    );
    admin_ensure_bucket(&s3, Some("Enabled")).await.unwrap();
    let audit = AuditingFaultS3Transport::new(ReqwestS3Transport::new(&s3).unwrap());
    let origin = S3BlobStore::open(s3.clone(), Some(audit.clone()))
        .await
        .unwrap();
    let config = fixtures.pg_s3_config(sample_installation_id(57), &schema, s3);
    let (store, runtime) = CanonicalRuntime::open_with_s3_transport(config, Some(audit.clone()))
        .await
        .unwrap();
    let (scope, epoch) = init_test_space(&store, 57).await;
    let body = b"versioned CAS part";
    let prepared = store.prepare_blob(body).unwrap();
    audit.strip_put_version.store(true, Ordering::SeqCst);
    audit.strip_get_version.store(true, Ordering::SeqCst);
    let stage = || store.stage_blob(&scope, epoch, &prepared);
    assert_validation_err(&stage().await, ValidationReason::InvalidAuthority);
    audit
        .drop_next_cas_put_response
        .store(true, Ordering::SeqCst);
    assert!(matches!(stage().await, Err(PortError::Unavailable(_))));
    assert_eq!(
        store
            .execute_diagnostic_read_sql_for_test(
                None,
                "SELECT COUNT(*) FROM blob_parts WHERE upload_confirmed=1"
            )
            .await
            .unwrap(),
        0
    );
    // Both failed attempts are fenced asynchronously by retirement handoff
    // even though neither returned a ticket.
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let retired = store
                .execute_diagnostic_read_sql_for_test(
                    None,
                    "SELECT COUNT(*) FROM blob_publications WHERE state='retired'",
                )
                .await
                .unwrap();
            if retired == 2 && store.storage_cleanup_idle_for_test() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("both failed staging publications must retire");
    let failed_key = audit.recorded_cas_put_keys.lock().unwrap()[0].clone();
    assert!(matches!(
        origin
            .put_part_if_absent_or_reconcile(&failed_key, &prepared.s3_parts()[0])
            .await,
        Err(PortError::Unavailable(_))
    ));

    audit.strip_get_version.store(false, Ordering::SeqCst);
    let ticket = stage().await.unwrap();
    let key = format!(
        "spaces/{}/cas-v1/{}/0",
        scope.space_id,
        ticket.publication_id()
    );
    let versions = origin.list_exact_key_versions(&key).await.unwrap();
    assert_eq!(versions.len(), 1);
    let version = versions[0].version_id.clone();
    assert_ne!(version, "null");
    // A 412 against a live key cannot turn a stripped header into a
    // fictional null version of a newly versioned object.
    let retry = || origin.put_part_if_absent_or_reconcile(&key, &prepared.s3_parts()[0]);
    audit.strip_get_version.store(true, Ordering::SeqCst);
    assert_validation_err(&retry().await, ValidationReason::InvalidAuthority);
    audit.strip_get_version.store(false, Ordering::SeqCst);
    // Reconcile a rejected duplicate PUT even if the first GET loses its
    // connection. A continuing outage stops after the second GET.
    let puts = || audit.recorded_cas_put_keys.lock().unwrap().len();
    let before = puts();
    audit.interrupted_cas_reads.store(1, Ordering::SeqCst);
    assert_eq!(retry().await.unwrap().as_ref(), Some(&version));
    assert_eq!(puts(), before + 1);
    audit.interrupted_cas_reads.store(3, Ordering::SeqCst);
    assert!(matches!(retry().await, Err(PortError::Unavailable(_))));
    assert_eq!(audit.interrupted_cas_reads.swap(0, Ordering::SeqCst), 1);
    assert_eq!(puts(), before + 2);
    let owner = NoteId::from_bytes([57; 16]);
    bind(&store, &scope, epoch, &owner, ticket.clone()).await;
    assert!(!ticket.discard_armed_for_test());
    let reused = stage().await.unwrap();
    assert_eq!(reused.publication_id(), ticket.publication_id());
    assert!(!reused.discard_armed_for_test());
    let id = BackupId::from_bytes([57; 16]);
    let ctx = maintenance_ctx(ServicePurpose::Backup);
    let mut source = store
        .prepare(ctx.clone(), id.clone(), store.default_backup_budget())
        .await
        .unwrap();
    let hold = source.acquire_hold().await.unwrap();
    *audit.version_read_fault.lock().unwrap() = Some((version.clone(), VersionReadFault::NotFound));
    let (output, mut reader) = tokio::sync::mpsc::channel(1);
    let read = || store.stream_held_blob(&ctx.budget, &id, &scope, prepared.digest(), &output);
    assert!(read().await.is_err());
    assert!(audit.version_read_fault.lock().unwrap().is_none());
    assert!(reader.is_empty());
    assert_eq!(read().await.unwrap(), body.len() as u64);
    assert_eq!(reader.try_recv().unwrap().as_ref(), body);
    hold.release().await.unwrap();
    source.abort().await.unwrap();

    // The ticket was issued while the publication still had a reference.
    store
        .release_blob_owner_references(&scope, epoch, BlobOwnerKind::NoteRevision, owner.as_str())
        .await
        .unwrap();
    let sweep = || store.sweep_blob_gc(&ctx.budget, &scope, epoch, None);
    let page = sweep().await.unwrap();
    assert!(page.failure.is_none());
    assert_eq!(
        (page.inspected, page.quarantined, page.retirements),
        (1, 0, 0)
    );
    drop(reused);
    assert_eq!(sweep().await.unwrap().quarantined, 1);
    mature(&store).await;
    // The first LIST ends early. The next attempt times out reading the data
    // version. The same writer must finish without another sweep or restart.
    audit
        .truncate_next_versions_list
        .store(true, Ordering::SeqCst);
    *audit.version_read_fault.lock().unwrap() = Some((version, VersionReadFault::Deadline));
    assert_eq!(sweep().await.unwrap().retirements, 1);
    tokio::time::timeout(Duration::from_secs(10), async {
        while !store.storage_cleanup_idle_for_test() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    assert!(!audit.truncate_next_versions_list.load(Ordering::SeqCst));
    assert!(audit.version_read_fault.lock().unwrap().is_none());
    assert!(
        store
            .blob_publication_physically_removed_for_test(
                &scope.space_id,
                ticket.publication_id(),
                prepared.digest(),
                prepared.raw_size(),
            )
            .await
            .unwrap()
    );
    runtime.shutdown().await.unwrap();
    fixtures.drop_pg_schema(&schema).await;
}

#[tokio::test]
async fn s3_reused_ticket_clones_survive_gc_until_confirmed_bind() {
    let fixtures = StorageTestFixtures::load_required();
    let schema = fixtures.fresh_pg_schema();
    let config = fixtures
        .open_pg_s3_config(sample_installation_id(62), &schema)
        .await;
    let (store, runtime) = CanonicalRuntime::open(config).await.unwrap();
    let (scope, epoch) = init_test_space(&store, 62).await;
    let prepared = orphan(&store, &scope, epoch, 62).await;
    let budget = maintenance_ctx(ServicePurpose::Backup).budget;
    let sweep = || store.sweep_blob_gc(&budget, &scope, epoch, None);
    assert_eq!(sweep().await.unwrap().quarantined, 1);
    let stage = || store.stage_blob(&scope, epoch, &prepared);
    let first = stage().await.unwrap();
    let retained = first.clone();
    let second = store
        .stage_batch_blob_for_test(&scope, epoch, &prepared)
        .await
        .unwrap();
    assert_eq!(first.publication_id(), second.publication_id());
    drop((first, second));
    let page = sweep().await.unwrap();
    assert!(page.failure.is_none());
    assert_eq!(
        (page.inspected, page.quarantined, page.retirements),
        (1, 0, 0)
    );

    // A failed bind must not release the retry's pin, even past the grace period.
    let owner = NoteId::from_bytes([63; 16]);
    store
        .writer_faults()
        .unwrap()
        .rollback_commit_response_once
        .store(true, Ordering::SeqCst);
    let error = store
        .commit_blob_reference_claim(&scope, epoch, claim(&owner, retained.clone()), None, None)
        .await
        .unwrap_err();
    assert!(matches!(error, PortError::Internal(e) if e.effect() == CommitEffect::Unknown));
    mature(&store).await;
    let page = sweep().await.unwrap();
    assert!(page.failure.is_none());
    assert_eq!(
        (page.inspected, page.quarantined, page.retirements),
        (1, 0, 0)
    );
    bind(&store, &scope, epoch, &owner, retained.clone()).await;
    store
        .release_blob_owner_references(&scope, epoch, BlobOwnerKind::NoteRevision, owner.as_str())
        .await
        .unwrap();
    assert_eq!(sweep().await.unwrap().quarantined, 1);

    // A fresh pin protects against the sweep only. Privacy erasure takes priority.
    let pinned = stage().await.unwrap();
    assert_eq!(pinned.publication_id(), retained.publication_id());
    let retired = store
        .retire_zero_ref_digests(
            &scope,
            epoch,
            &[pinned.digest()],
            RetirementReason::Purge,
            None,
        )
        .await
        .unwrap();
    assert_eq!(retired.len(), 1);
    assert!(
        store
            .blob_publication_physically_removed_for_test(
                &scope.space_id,
                pinned.publication_id(),
                pinned.digest(),
                pinned.raw_size()
            )
            .await
            .unwrap()
    );
    runtime.shutdown().await.unwrap();
    fixtures.drop_pg_schema(&schema).await;
}

#[tokio::test]
async fn s3_live_ticket_holds_back_gc_only_until_writer_takeover() {
    let fixtures = StorageTestFixtures::load_required();
    let schema = fixtures.fresh_pg_schema();
    let config = fixtures
        .open_pg_s3_config(sample_installation_id(60), &schema)
        .await;
    let (store, runtime) = CanonicalRuntime::open(config).await.unwrap();
    let (scope, epoch) = init_test_space(&store, 60).await;
    let prepared = store.prepare_blob(&[60; 512]).unwrap();
    let held = store.stage_blob(&scope, epoch, &prepared).await.unwrap();
    let active = orphan(&store, &scope, epoch, 60).await;
    assert_eq!(held.digest(), active.digest());

    // Rechecking the same lease must leave the live private upload alone.
    let revocation = maintenance_ctx(ServicePurpose::Revocation);
    let budget = maintenance_ctx(ServicePurpose::Backup).budget;
    let sweep = |epoch| store.sweep_blob_gc(&budget, &scope, epoch, None);
    store
        .advance_space_lease(&revocation, &scope, epoch)
        .await
        .unwrap();
    let page = sweep(epoch).await.unwrap();
    assert_eq!((page.inspected, page.quarantined), (1, 0));
    assert!(page.failure.is_none());

    // The new lease recovers the private keys and ignores stale pins on the winner.
    let reused = store.stage_blob(&scope, epoch, &active).await.unwrap();
    assert_ne!(reused.publication_id(), held.publication_id());
    let next = store
        .advance_space_lease(&revocation, &scope, epoch.checked_next().unwrap())
        .await
        .unwrap();
    assert!(
        store
            .blob_publication_physically_removed_for_test(
                &scope.space_id,
                held.publication_id(),
                held.digest(),
                held.raw_size(),
            )
            .await
            .unwrap()
    );
    let owner = NoteId::from_bytes([61; 16]);
    assert_validation_err(
        &store
            .commit_blob_reference_claim(&scope, next, claim(&owner, held), None, None)
            .await,
        ValidationReason::InvalidAuthority,
    );
    assert_eq!(sweep(next).await.unwrap().quarantined, 1);
    assert_validation_err(
        &store
            .commit_blob_reference_claim(&scope, next, claim(&owner, reused), None, None)
            .await,
        ValidationReason::InvalidAuthority,
    );
    runtime.shutdown().await.unwrap();
    fixtures.drop_pg_schema(&schema).await;
}

#[tokio::test]
async fn s3_duplicate_after_enabling_versions_fails_closed_without_null_fallback() {
    use notarium_canonical::blobs::{BlobCodecTag, s3::S3BlobStore};

    let fixtures = StorageTestFixtures::load_required();
    let s3 = fixtures.s3_config(
        fixtures.fresh_s3_bucket("cas-upgrade"),
        S3BucketModePolicy::DetectFromBucket,
    );
    admin_ensure_bucket(&s3, None).await.unwrap();
    let audit = AuditingFaultS3Transport::new(ReqwestS3Transport::new(&s3).unwrap());
    let first = S3BlobStore::open(s3.clone(), Some(audit.clone()))
        .await
        .unwrap();
    let key = format!("spaces/{}/cas-v1/pub_{:032x}/0", sample_space_id(58), 58);
    let source = PreparedBlobSource::prepare(b"old part", BlobCodecTag::S3ChunkedV1).unwrap();
    let part = &source.s3_parts()[0];
    assert_eq!(
        first
            .put_part_if_absent_or_reconcile(&key, part)
            .await
            .unwrap(),
        None
    );
    admin_set_bucket_versioning(&s3, "Enabled").await.unwrap();
    let resumed = S3BlobStore::open(s3, Some(audit)).await.unwrap();
    // Enabled buckets never reconcile against pre-versioning `null` objects.
    assert!(
        resumed
            .put_part_if_absent_or_reconcile(&key, part)
            .await
            .is_err()
    );
    let other = PreparedBlobSource::prepare(b"new part", BlobCodecTag::S3ChunkedV1).unwrap();
    assert!(
        resumed
            .put_part_if_absent_or_reconcile(&key, &other.s3_parts()[0])
            .await
            .is_err()
    );
}

#[tokio::test]
async fn postgres_only_disarms_the_upload_selected_by_a_confirmed_commit() {
    let fixtures = StorageTestFixtures::load_required();
    let schema = fixtures.fresh_pg_schema();
    let config = fixtures
        .open_pg_s3_config(sample_installation_id(52), &schema)
        .await;
    let (store, runtime) = CanonicalRuntime::open(config).await.unwrap();
    let (scope, epoch) = init_test_space(&store, 52).await;
    let body = b"two private uploads of the same content";
    let prepared = store.prepare_blob(body).unwrap();
    let first = store.stage_blob(&scope, epoch, &prepared).await.unwrap();
    let winner = store
        .stage_batch_blob_for_test(&scope, epoch, &prepared)
        .await
        .unwrap();
    assert_ne!(first.publication_id(), winner.publication_id());
    assert!(first.discard_armed_for_test() && winner.discard_armed_for_test());

    // The writer reached activation but received no confirmation of COMMIT.
    let owner = NoteId::from_bytes([52; 16]);
    store
        .writer_faults()
        .unwrap()
        .rollback_commit_response_once
        .store(true, Ordering::SeqCst);
    let error = store
        .commit_blob_reference_claim(&scope, epoch, claim(&owner, first.clone()), None, None)
        .await
        .unwrap_err();
    assert!(matches!(error, PortError::Internal(e) if e.effect() == CommitEffect::Unknown));
    assert!(first.discard_armed_for_test());

    let other = NoteId::from_bytes([53; 16]);
    bind(&store, &scope, epoch, &other, winner.clone()).await;
    assert!(!winner.discard_armed_for_test());
    // The retry commits a reference to the winner. Its own upload still needs cleanup.
    bind(&store, &scope, epoch, &owner, first.clone()).await;
    assert!(first.discard_armed_for_test());
    let unused = first.publication_id().to_owned();
    drop((first, winner));
    tokio::time::timeout(Duration::from_secs(10), async {
        while !store.storage_cleanup_idle_for_test() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("discard completes without lease takeover");
    assert!(
        store
            .blob_publication_physically_removed_for_test(
                &scope.space_id,
                &unused,
                prepared.digest(),
                prepared.raw_size(),
            )
            .await
            .unwrap()
    );
    assert_eq!(
        store
            .read_verified_blob(&scope, prepared.digest())
            .await
            .unwrap(),
        body
    );
    runtime.shutdown().await.unwrap();
    fixtures.drop_pg_schema(&schema).await;
}

#[tokio::test]
async fn s3_discard_and_digest_purge_reuse_the_same_part_marker_across_delete_failures() {
    use notarium_canonical::blobs::s3::S3BlobStore;

    let fixtures = StorageTestFixtures::load_required();
    let schema = fixtures.fresh_pg_schema();
    let mut s3 = fixtures.s3_config(
        fixtures.fresh_s3_bucket("cas-shared-marker"),
        S3BucketModePolicy::DetectFromBucket,
    );
    s3.application_prefix = "R&D Lab".into();
    admin_ensure_bucket(&s3, Some("Enabled")).await.unwrap();
    let audit = AuditingFaultS3Transport::new(ReqwestS3Transport::new(&s3).unwrap());
    let origin = S3BlobStore::open(s3.clone(), Some(audit.clone()))
        .await
        .unwrap();
    let config = fixtures.pg_s3_config(sample_installation_id(59), &schema, s3);
    let (store, runtime) = CanonicalRuntime::open_with_s3_transport(config, Some(audit.clone()))
        .await
        .unwrap();
    let (scope, epoch) = init_test_space(&store, 59).await;
    let prepared = store.prepare_blob(b"two uploads, one digest").unwrap();
    let stage = || store.stage_batch_blob_for_test(&scope, epoch, &prepared);
    // Purge visits targets in publication order. Fail its first DELETE on
    // the same part that the unused ticket's discard is trying to remove.
    let mut tickets = [stage().await.unwrap(), stage().await.unwrap()];
    tickets.sort_unstable_by(|a, b| a.publication_id().cmp(b.publication_id()));
    let [unused, winner] = tickets;
    let owner = NoteId::from_bytes([59; 16]);
    bind(&store, &scope, epoch, &owner, winner).await;
    store
        .release_blob_owner_references(&scope, epoch, BlobOwnerKind::NoteRevision, owner.as_str())
        .await
        .unwrap();
    let key = format!(
        "{}spaces/{}/cas-v1/{}/0",
        origin.application_prefix(),
        scope.space_id,
        unused.publication_id()
    );
    let data = origin.list_exact_key_versions(&key).await.unwrap();
    assert_eq!(data.len(), 1);
    let discard = || store.drive_retirement_to_completion(&scope, epoch, unused.publication_id());
    let digests = [prepared.digest()];
    let purge =
        || store.retire_zero_ref_digests(&scope, epoch, &digests, RetirementReason::Purge, None);
    *audit.blocked_deletes.lock().unwrap() = Some(Vec::new());
    for _ in 0..3 {
        assert!(matches!(discard().await, Err(PortError::Unavailable(_))));
        assert!(matches!(purge().await, Err(PortError::Unavailable(_))));
    }
    let versions = origin.list_exact_key_versions(&key).await.unwrap();
    assert_eq!(versions.len(), 2);
    let fence = versions.iter().find(|entry| entry.is_latest).unwrap();
    assert_ne!(fence.version_id, data[0].version_id);

    // A marker from another part cannot authorize deletion of this version.
    *audit.version_read_fault.lock().unwrap() = Some((
        fence.version_id.clone(),
        VersionReadFault::MisplacedMarker(TerminalMarkerMeta {
            space_id: scope.space_id.to_string(),
            publication_id: unused.publication_id().to_owned(),
            part_index: 1,
            retirement_id: unused.publication_id().to_owned(),
            reason: RetirementReason::Gc,
        }),
    ));
    let expected_diag = notarium_canonical::codec::diagnostic_digest(
        "s3_invalid_terminal_marker",
        "terminal marker does not identify the registered S3 part",
    );
    assert!(matches!(
        purge().await,
        Err(PortError::Internal(ref failure)) if failure.diagnostic_ref() == expected_diag
    ));
    assert_eq!(
        audit.blocked_deletes.lock().unwrap().take(),
        Some(vec![data[0].version_id.clone(); 6])
    );
    purge().await.unwrap();
    discard().await.unwrap();
    let remaining = origin.list_exact_key_versions(&key).await.unwrap();
    assert_eq!(remaining.as_slice(), std::slice::from_ref(fence));
    drop(unused);
    runtime.shutdown().await.unwrap();
    fixtures.drop_pg_schema(&schema).await;
}

#[tokio::test]
async fn postgres_gc_owns_a_retirement_after_losing_the_commit_acknowledgement() {
    let fixtures = StorageTestFixtures::load_required();
    let schema = fixtures.fresh_pg_schema();
    let s3 = fixtures.s3_config(
        fixtures.fresh_s3_bucket("gc-commit-ack"),
        S3BucketModePolicy::DetectFromBucket,
    );
    admin_ensure_bucket(&s3, Some("Enabled")).await.unwrap();
    let audit = AuditingFaultS3Transport::new(ReqwestS3Transport::new(&s3).unwrap());
    let config = fixtures.pg_s3_config(sample_installation_id(45), &schema, s3);
    let (store, runtime) = CanonicalRuntime::open_with_s3_transport(config, Some(audit.clone()))
        .await
        .unwrap();
    let (scope, epoch) = init_test_space(&store, 45).await;
    let prepared = orphan(&store, &scope, epoch, 42).await;
    let publication = store
        .active_blob_publication_id_for_test(&scope.space_id, prepared.digest())
        .await
        .unwrap()
        .unwrap();
    audit.block_markers.store(true, Ordering::SeqCst);
    mature(&store).await;
    store
        .writer_faults()
        .unwrap()
        .drop_auxiliary_commit_response_once
        .store(true, Ordering::SeqCst);
    let page = store
        .sweep_blob_gc(
            &maintenance_ctx(ServicePurpose::Backup).budget,
            &scope,
            epoch,
            None,
        )
        .await
        .unwrap();
    assert!(
        matches!(page.failure, Some(PortError::Internal(e)) if e.effect() == CommitEffect::Unknown)
    );
    tokio::time::timeout(Duration::from_secs(5), async {
        while store
            .execute_diagnostic_read_sql_for_test(
                None,
                "SELECT count(*) FROM blob_gc_retries WHERE backoff_ms>250",
            )
            .await
            .unwrap()
            == 0
        {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("lost acknowledgement must hand physical retry to the durable queue");
    audit.block_markers.store(false, Ordering::SeqCst);
    tokio::time::timeout(Duration::from_secs(5), async {
        while !store.storage_cleanup_idle_for_test() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the committed retirement must finish without a restart or lease change");
    assert!(
        store
            .blob_publication_physically_removed_for_test(
                &scope.space_id,
                &publication,
                prepared.digest(),
                prepared.raw_size()
            )
            .await
            .unwrap()
    );
    let ticket = store.stage_blob(&scope, epoch, &prepared).await.unwrap();
    bind(&store, &scope, epoch, &NoteId::from_bytes([43; 16]), ticket).await;
    runtime.shutdown().await.unwrap();
    fixtures.drop_pg_schema(&schema).await;
}

#[tokio::test]
async fn postgres_gc_retries_interrupted_target_confirmation_without_restart() {
    use notarium_core::{ids::BackupId, ports::BackupParticipantPort};

    let fixtures = StorageTestFixtures::load_required();
    let schema = fixtures.fresh_pg_schema();
    let config = fixtures
        .open_pg_s3_config(sample_installation_id(66), &schema)
        .await;
    let (store, runtime) = CanonicalRuntime::open(config).await.unwrap();
    let (scope, epoch) = init_test_space(&store, 66).await;
    let prepared = orphan(&store, &scope, epoch, 66).await;
    let publication = store
        .active_blob_publication_id_for_test(&scope.space_id, prepared.digest())
        .await
        .unwrap()
        .unwrap();
    mature(&store).await;

    // Sequence increments survive rollback. Interrupt only the first confirmation,
    // after the exact S3 data version has already been deleted.
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "CREATE SEQUENCE {schema}.confirmation_attempts;
         CREATE FUNCTION {schema}.interrupt_confirmation() RETURNS trigger LANGUAGE plpgsql AS $$
         BEGIN
            IF nextval('{schema}.confirmation_attempts') = 1 THEN
                RAISE EXCEPTION 'interrupted confirmation' USING ERRCODE = '57014';
            END IF;
            RETURN NEW;
         END; $$;
         CREATE TRIGGER interrupt_confirmation BEFORE UPDATE OF target_completed
         ON {schema}.blob_retirement_targets FOR EACH ROW WHEN (NEW.target_completed = 1)
         EXECUTE FUNCTION {schema}.interrupt_confirmation()"
    )))
    .execute(&mut fixtures.open_raw_pg().await)
    .await
    .unwrap();
    let ctx = maintenance_ctx(ServicePurpose::Backup);
    let page = store
        .sweep_blob_gc(&ctx.budget, &scope, epoch, None)
        .await
        .unwrap();
    assert!(page.failure.is_none());
    assert_eq!(page.retirements, 1);
    tokio::time::timeout(Duration::from_secs(10), async {
        while !store.storage_cleanup_idle_for_test() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the same writer must finish GC without another sweep");
    assert_eq!(
        store
            .execute_diagnostic_read_sql_for_test(
                None,
                "SELECT last_value FROM confirmation_attempts"
            )
            .await
            .unwrap(),
        2
    );
    assert_eq!(
        store
            .execute_diagnostic_read_sql_for_test(None, "SELECT count(*) FROM blob_gc_retries")
            .await
            .unwrap(),
        0
    );
    assert!(
        store
            .blob_publication_physically_removed_for_test(
                &scope.space_id,
                &publication,
                prepared.digest(),
                prepared.raw_size()
            )
            .await
            .unwrap()
    );
    let mut source = store
        .prepare(
            ctx,
            BackupId::from_bytes([66; 16]),
            store.default_backup_budget(),
        )
        .await
        .unwrap();
    source
        .acquire_hold()
        .await
        .unwrap()
        .release()
        .await
        .unwrap();
    source.abort().await.unwrap();
    let ticket = store.stage_blob(&scope, epoch, &prepared).await.unwrap();
    bind(&store, &scope, epoch, &NoteId::from_bytes([67; 16]), ticket).await;
    runtime.shutdown().await.unwrap();
    fixtures.drop_pg_schema(&schema).await;
}

#[tokio::test]
async fn local_gc_retries_sealed_and_immediate_retirements_after_reader_timeout() {
    use notarium_core::{error::RetryAdvice, ids::BackupId, ports::BackupParticipantPort};

    let root = TempDataRoot::new("gc-reader-timeout");
    let mut config = CanonicalConfig::local_default(sample_installation_id(64), root.data_root());
    let notarium_canonical::SqlBackendConfig::Sqlite { read_pool_size, .. } = &mut config.sql
    else {
        unreachable!();
    };
    *read_pool_size = 1;
    let (store, runtime) = CanonicalRuntime::open(config).await.unwrap();
    let (scope, epoch) = init_test_space(&store, 64).await;
    let swept = orphan(&store, &scope, epoch, 64).await.digest();
    let swept_path = publication_path(&root, &store, &scope, swept).await;
    mature(&store).await;
    let immediate = orphan(&store, &scope, epoch, 65).await.digest();
    let immediate_path = publication_path(&root, &store, &scope, immediate).await;
    let ctx = maintenance_ctx(ServicePurpose::Backup);

    // Take the only reader after candidate selection, before the writer seals the plan.
    let writer = store.acquire_writer_safe_point().await.unwrap();
    let (page, reader) = tokio::join!(
        store.sweep_blob_gc(&ctx.budget, &scope, epoch, None),
        async {
            tokio::time::timeout(
                Duration::from_secs(5),
                store.wait_for_writer_safe_point_block_for_test(),
            )
            .await
            .unwrap()
            .unwrap();
            let reader = store.hold_sqlite_reader_for_test().await;
            drop(writer);
            reader
        }
    );
    let page = page.unwrap();
    assert!(page.failure.is_none());
    assert_eq!((page.quarantined, page.retirements), (1, 1));
    let observer = rusqlite::Connection::open(root.data_root().canonical()).unwrap();
    let count = |sql: &str| {
        observer
            .query_row(sql, [], |row| row.get::<_, i64>(0))
            .unwrap()
    };
    tokio::time::timeout(Duration::from_secs(5), async {
        while count("SELECT count(*) FROM blob_gc_retries WHERE backoff_ms>250") != 1 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the sealed sweep must keep its retry after the reader deadline");
    assert!(store.wal_telemetry().unwrap().timed_out_reads > 0);

    // Immediate cleanup uses the same worker as chat redaction, without a sweep slot.
    let error = store
        .retire_zero_ref_digests(&scope, epoch, &[immediate], RetirementReason::Gc, None)
        .await
        .unwrap_err();
    assert!(
        matches!(error, PortError::DeadlineExceeded(f) if f.retry() == RetryAdvice::RetrySameCommand)
    );
    assert!(swept_path.is_file() && immediate_path.is_file());
    assert_eq!(
        count("SELECT count(*) FROM blob_retirements WHERE status='pending'"),
        2
    );
    drop(reader);
    tokio::time::timeout(Duration::from_secs(10), async {
        while !store.storage_cleanup_idle_for_test() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("both retirements must finish on the same writer without another sweep");
    assert_eq!(
        store.get_space(&scope.space_id).await.unwrap().active_epoch,
        epoch
    );
    assert!(!swept_path.exists() && !immediate_path.exists());
    assert_eq!(count("SELECT count(*) FROM blob_gc_retries"), 0);
    assert_eq!(
        count("SELECT count(*) FROM blob_retirements WHERE status='completed'"),
        2
    );
    let mut source = store
        .prepare(
            ctx,
            BackupId::from_bytes([64; 16]),
            store.default_backup_budget(),
        )
        .await
        .unwrap();
    source
        .acquire_hold()
        .await
        .unwrap()
        .release()
        .await
        .unwrap();
    source.abort().await.unwrap();
    runtime.shutdown().await.unwrap();
}

#[tokio::test]
async fn failing_retirements_release_capacity_for_other_spaces_and_recover_after_restart() {
    let root = TempDataRoot::new("gc-bounded");
    let config = CanonicalConfig::local_default(sample_installation_id(46), root.data_root());
    let (store, runtime) = CanonicalRuntime::open(config.clone()).await.unwrap();
    let (scope, epoch) = init_test_space(&store, 46).await;
    let (healthy, healthy_epoch) = init_test_space(&store, 47).await;
    let observer = rusqlite::Connection::open(root.data_root().canonical()).unwrap();
    let count = |sql| {
        let rows: i64 = observer.query_row(sql, [], |row| row.get(0)).unwrap();
        usize::try_from(rows).unwrap()
    };
    let mut blockers = Vec::new();
    for n in 0..MAX_GC_RETIREMENTS {
        let digest = orphan(&store, &scope, epoch, u8::try_from(n).unwrap())
            .await
            .digest();
        blockers.push(block_cleanup(
            publication_path(&root, &store, &scope, digest).await,
        ));
    }
    let intermittent = orphan(&store, &healthy, healthy_epoch, 99).await.digest();
    let first = publication_path(&root, &store, &healthy, intermittent).await;
    let repaired_first = block_cleanup(first.clone());
    let mut healthy_paths = vec![first];
    for n in 0..(2 * MAX_GC_RETIREMENTS) {
        let digest = orphan(&store, &healthy, healthy_epoch, u8::try_from(n).unwrap())
            .await
            .digest();
        healthy_paths.push(publication_path(&root, &store, &healthy, digest).await);
    }
    mature(&store).await;
    let budget = maintenance_ctx(ServicePurpose::Backup).budget;
    store
        .advance_space_lease(&maintenance_ctx(ServicePurpose::Revocation), &scope, epoch)
        .await
        .unwrap();
    assert_eq!(store.active_retirement_workers_for_test(), 0);
    assert!(healthy_paths.iter().all(|path| path.exists()));

    const BACKOFF: &str = "SELECT COUNT(*) FROM blob_gc_retries WHERE backoff_ms>250";
    tokio::time::timeout(Duration::from_secs(10), async {
        // Wait for all four independent physical attempts to fail while the blockers remain.
        while count(BACKOFF) != MAX_GC_RETIREMENTS {
            store
                .sweep_blob_gc(&budget, &scope, epoch, None)
                .await
                .unwrap();
            assert!(store.active_retirement_workers_for_test() <= MAX_GC_RETIREMENTS);
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        while count(BACKOFF) != MAX_GC_RETIREMENTS + 1 {
            store
                .sweep_blob_gc(&budget, &healthy, healthy_epoch, None)
                .await
                .unwrap();
            assert!(store.active_retirement_workers_for_test() <= MAX_GC_RETIREMENTS);
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        std::fs::remove_dir(repaired_first).unwrap();
        while healthy_paths.iter().any(|path| path.exists())
            || count("SELECT COUNT(*) FROM blob_retirements WHERE status='completed'")
                != healthy_paths.len()
        {
            store
                .sweep_blob_gc(&budget, &healthy, healthy_epoch, None)
                .await
                .unwrap();
            assert!(store.active_retirement_workers_for_test() <= MAX_GC_RETIREMENTS);
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("unrelated healthy retirements must finish with all four blockers still present");
    assert_eq!(
        count("SELECT COUNT(*) FROM blob_gc_retries"),
        MAX_GC_RETIREMENTS
    );
    runtime.shutdown().await.unwrap();
    drop(store);

    let (store, runtime) = CanonicalRuntime::open(config).await.unwrap();
    store
        .advance_space_lease(&maintenance_ctx(ServicePurpose::Revocation), &scope, epoch)
        .await
        .unwrap();
    assert_eq!(
        count("SELECT COUNT(*) FROM blob_gc_retries"),
        MAX_GC_RETIREMENTS
    );
    for blocker in blockers {
        std::fs::remove_dir(blocker).unwrap();
    }
    tokio::time::timeout(Duration::from_secs(10), async {
        while count("SELECT COUNT(*) FROM blob_retirements WHERE status='pending'") != 0
            || !store.storage_cleanup_idle_for_test()
        {
            assert!(store.active_retirement_workers_for_test() <= MAX_GC_RETIREMENTS);
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("durable retries must drain after repair without another sweep or epoch change");
    assert_eq!(count("SELECT COUNT(*) FROM blob_gc_retries"), 0);
    runtime.shutdown().await.unwrap();
}

#[test]
fn export_backpressure_leaves_the_only_blocking_thread_available_for_reads() {
    tokio::runtime::Builder::new_current_thread()
        .max_blocking_threads(1)
        .enable_all()
        .build()
        .unwrap()
        .block_on(async {
            let root = TempDataRoot::new("export-backpressure");
            let local =
                CanonicalConfig::local_default(sample_installation_id(65), root.data_root());
            check_export_backpressure(local).await;

            let fixtures = StorageTestFixtures::load_required();
            let schema = fixtures.fresh_pg_schema();
            let cloud = fixtures
                .open_pg_s3_config(sample_installation_id(65), &schema)
                .await;
            check_export_backpressure(cloud).await;
            fixtures.drop_pg_schema(&schema).await;
        });
}

async fn check_export_backpressure(config: CanonicalConfig) {
    use notarium_core::{ids::BackupId, ports::BackupParticipantPort};

    let (store, runtime) = CanonicalRuntime::open(config).await.unwrap();
    let (scope, epoch) = init_test_space(&store, 65).await;
    let body = deterministic_large_payload(256 * 1024 + 97, 65);
    let prepared = store.prepare_blob(&body).unwrap();
    let ticket = store.stage_blob(&scope, epoch, &prepared).await.unwrap();
    bind(&store, &scope, epoch, &NoteId::from_bytes([65; 16]), ticket).await;
    let id = BackupId::from_bytes([65; 16]);
    let ctx = maintenance_ctx(ServicePurpose::Backup);
    let mut source = store
        .prepare(ctx.clone(), id.clone(), store.default_backup_budget())
        .await
        .unwrap();
    let hold = source.acquire_hold().await.unwrap();

    let (output, mut chunks) = tokio::sync::mpsc::channel(1);
    let send = async {
        let result = store
            .stream_export_blob(&ctx.budget, &id, &scope, prepared.digest(), &output)
            .await;
        drop(output);
        result
    };
    let receive = async {
        // After the first chunk the remainder cannot fit in the channel.
        // SQLite's fast reader and the S3 decoder both need the same pool.
        let mut bytes = chunks.recv().await.unwrap().to_vec();
        tokio::time::timeout(Duration::from_secs(2), async {
            let space = store
                .read_space_with_budget(&scope.space_id, &ctx.budget)
                .await
                .unwrap();
            assert_eq!(space.scope, scope);
            assert_eq!(
                store
                    .read_verified_blob(&scope, prepared.digest())
                    .await
                    .unwrap(),
                body
            );
        })
        .await
        .expect("interactive reads must finish before the export consumer resumes");
        while let Some(chunk) = chunks.recv().await {
            bytes.extend_from_slice(&chunk);
        }
        bytes
    };
    let (sent, received) = tokio::join!(send, receive);
    assert_eq!(sent.unwrap(), body.len() as u64);
    assert_eq!(received, body);
    hold.release().await.unwrap();
    source.abort().await.unwrap();
    runtime.shutdown().await.unwrap();
}

#[tokio::test]
async fn held_stream_stops_on_deadline_with_full_output_and_releases_shutdown() {
    use notarium_core::{ids::BackupId, ports::BackupParticipantPort};
    let root = TempDataRoot::new("held-stream-deadline");
    let config = CanonicalConfig::local_default(sample_installation_id(49), root.data_root());
    let (store, runtime) = CanonicalRuntime::open(config).await.unwrap();
    let (scope, epoch) = init_test_space(&store, 49).await;
    let prepared = store.prepare_blob(&vec![42; 256 * 1024]).unwrap();
    let ticket = store.stage_blob(&scope, epoch, &prepared).await.unwrap();
    bind(&store, &scope, epoch, &NoteId::from_bytes([49; 16]), ticket).await;
    let id = BackupId::from_bytes([49; 16]);
    let mut source = store
        .prepare(
            maintenance_ctx(ServicePurpose::Backup),
            id.clone(),
            store.default_backup_budget(),
        )
        .await
        .unwrap();
    let hold = source.acquire_hold().await.unwrap();
    let (output, mut unread) = tokio::sync::mpsc::channel(1);
    let mut budget = maintenance_ctx(ServicePurpose::Backup).budget;
    budget.remaining = Duration::from_millis(500);
    let result = tokio::time::timeout(
        Duration::from_secs(3),
        store.stream_held_blob(&budget, &id, &scope, prepared.digest(), &output),
    )
    .await
    .unwrap();
    assert!(matches!(result, Err(PortError::DeadlineExceeded(_))));
    assert_eq!(unread.len(), 1);
    hold.release().await.unwrap();
    source.abort().await.unwrap();
    tokio::time::timeout(Duration::from_secs(5), runtime.shutdown())
        .await
        .unwrap()
        .unwrap();
    assert!((1..=64 * 1024).contains(&unread.try_recv().unwrap().len()));
    assert!(unread.is_empty());
}

#[tokio::test]
async fn young_quarantine_skips_the_writer_but_advances_the_page() {
    let root = TempDataRoot::new("gc-young-page");
    let config = CanonicalConfig::local_default(sample_installation_id(51), root.data_root());
    let (store, runtime) = CanonicalRuntime::open(config).await.unwrap();
    let (scope, epoch) = init_test_space(&store, 51).await;
    orphan(&store, &scope, epoch, 51).await;
    store
        .execute_diagnostic_write_sql_for_test(
            "WITH RECURSIVE seq(n) AS (VALUES(1) UNION ALL SELECT n+1 FROM seq WHERE n<128)
             INSERT INTO blob_catalog (space_id, content_blake3, raw_size, compressed_size,
                ref_count, current_publication_id, admission_state, blob_state, touched_at_ms, quarantined_at_ms)
             SELECT space_id, randomblob(32), 1, 1, 0, printf('pub_%032x', n), 'open', 'active', 0,
                CAST(unixepoch('subsec')*1000 AS INTEGER) FROM spaces CROSS JOIN seq",
        )
        .await
        .unwrap();
    let budget = maintenance_ctx(ServicePurpose::Backup).budget;
    let first = store
        .sweep_blob_gc(&budget, &scope, epoch, None)
        .await
        .unwrap();
    assert_eq!(first.inspected, 0);
    assert!(first.next.is_some());
    // Newly arriving unquarantined zero-ref candidates above the first page's
    // upper bound must not be inspected or keep this Space's sweep looping past
    // the original snapshot boundary.
    store
        .execute_diagnostic_write_sql_for_test(
            "WITH RECURSIVE seq(n) AS (VALUES(1) UNION ALL SELECT n+1 FROM seq WHERE n<128)
             INSERT INTO blob_catalog (space_id, content_blake3, raw_size, compressed_size,
                ref_count, current_publication_id, admission_state, blob_state, touched_at_ms, quarantined_at_ms)
             SELECT space_id, randomblob(32), 1, 1, 0, printf('pub_new_%032x', n), 'open', 'active', 9999999999999,
                NULL FROM spaces CROSS JOIN seq",
        )
        .await
        .unwrap();
    let second = store
        .sweep_blob_gc(&budget, &scope, epoch, first.next)
        .await
        .unwrap();
    assert_eq!(second.inspected, 1);
    assert_eq!(second.quarantined, 1);
    assert!(second.next.is_none());
    runtime.shutdown().await.unwrap();
}

#[tokio::test]
async fn local_lease_and_restore_recovery_retry_initial_page_read_after_reader_timeout() {
    use notarium_core::{
        ids::{BackupId, HistoryIncarnation},
        ports::BackupParticipantPort,
        receipt::ChangeCursor,
    };

    let root = TempDataRoot::new("gc-recovery-reader-timeout");
    let mut config = CanonicalConfig::local_default(sample_installation_id(68), root.data_root());
    let notarium_canonical::SqlBackendConfig::Sqlite { read_pool_size, .. } = &mut config.sql
    else {
        unreachable!();
    };
    *read_pool_size = 1;
    let (store, runtime) = CanonicalRuntime::open(config).await.unwrap();
    let (lease_scope, lease_epoch) = init_test_space(&store, 68).await;
    let (restore_scope, restore_epoch) = init_test_space(&store, 69).await;

    // Seed a pending unscheduled retirement in lease_scope by sealing under a
    // hold and then releasing the hold before lease turnover.
    let lease_digest = orphan(&store, &lease_scope, lease_epoch, 68).await.digest();
    let lease_path = publication_path(&root, &store, &lease_scope, lease_digest).await;
    let mut prepared = store
        .prepare(
            maintenance_ctx(ServicePurpose::Backup),
            BackupId::from_bytes([68; 16]),
            store.default_backup_budget(),
        )
        .await
        .unwrap();
    let hold = prepared.acquire_hold().await.unwrap();
    assert!(
        store
            .retire_zero_ref_digests(
                &lease_scope,
                lease_epoch,
                &[lease_digest],
                RetirementReason::Gc,
                None,
            )
            .await
            .is_err()
    );
    hold.release().await.unwrap();
    prepared.abort().await.unwrap();
    assert_eq!(
        store
            .execute_diagnostic_read_sql_for_test(
                None,
                "SELECT COUNT(*) FROM blob_retirements WHERE status='pending'"
            )
            .await
            .unwrap(),
        1
    );
    assert!(lease_path.is_file());

    // Hold the sole SQLite reader while advancing the lease so recovery hits a
    // reader timeout on its initial pending-retirement page scan.
    let reader = store.hold_sqlite_reader_for_test().await;
    let before = store.wal_telemetry().unwrap().timed_out_reads;
    let next_epoch = LeaseEpoch::new(lease_epoch.get() + 1).unwrap();
    let mut lease_ctx = maintenance_ctx(ServicePurpose::Revocation);
    lease_ctx.budget.remaining = Duration::from_secs(15);
    let lease_store = store.clone();
    let lease_target = lease_scope.clone();
    let advance = tokio::spawn(async move {
        lease_store
            .advance_space_lease(&lease_ctx, &lease_target, next_epoch)
            .await
    });
    tokio::time::timeout(Duration::from_secs(5), async {
        while store.wal_telemetry().unwrap().timed_out_reads <= before {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("lease recovery must hit the reader timeout on the initial page scan");
    drop(reader);
    assert_eq!(advance.await.unwrap().unwrap(), next_epoch);
    assert!(!lease_path.exists());

    // Repeat for restore_cursors -> recover_restored_gc with a pending GC row
    // outside blob_gc_retries.
    let restore_digest = orphan(&store, &restore_scope, restore_epoch, 69)
        .await
        .digest();
    let restore_path = publication_path(&root, &store, &restore_scope, restore_digest).await;
    let blocked_dir = block_cleanup(restore_path.clone());
    assert!(
        store
            .retire_zero_ref_digests(
                &restore_scope,
                restore_epoch,
                &[restore_digest],
                RetirementReason::Gc,
                None,
            )
            .await
            .is_err()
    );
    let lease_last = store
        .get_space(&lease_scope.space_id)
        .await
        .unwrap()
        .last_seq;
    let restore_last = store
        .get_space(&restore_scope.space_id)
        .await
        .unwrap()
        .last_seq;
    let reader = store.hold_sqlite_reader_for_test().await;
    let before = store.wal_telemetry().unwrap().timed_out_reads;
    let rotated_lease = HistoryScope {
        space_id: lease_scope.space_id.clone(),
        incarnation: HistoryIncarnation::from_bytes([0x68; 16]),
    };
    let rotated_restore = HistoryScope {
        space_id: restore_scope.space_id.clone(),
        incarnation: HistoryIncarnation::from_bytes([0x69; 16]),
    };
    store
        .restore_cursors(
            maintenance_ctx(ServicePurpose::Restore),
            vec![
                ChangeCursor {
                    scope: rotated_lease,
                    after: lease_last,
                },
                ChangeCursor {
                    scope: rotated_restore,
                    after: restore_last,
                },
            ],
        )
        .await
        .unwrap();
    std::fs::remove_dir(&blocked_dir).unwrap();
    std::fs::write(&restore_path, b"orphan").unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        while store.wal_telemetry().unwrap().timed_out_reads <= before {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("restore recovery must hit the reader timeout on the initial page scan");
    drop(reader);
    tokio::time::timeout(Duration::from_secs(10), async {
        while restore_path.exists() || !store.storage_cleanup_idle_for_test() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("restore GC recovery must complete after the reader is released");

    let mut check = store
        .prepare(
            maintenance_ctx(ServicePurpose::Backup),
            BackupId::from_bytes([69; 16]),
            store.default_backup_budget(),
        )
        .await
        .unwrap();
    check.acquire_hold().await.unwrap().release().await.unwrap();
    check.abort().await.unwrap();
    runtime.shutdown().await.unwrap();
}

#[tokio::test]
async fn cloud_gc_quarantine_cutoff_and_two_holds_require_full_release() {
    use notarium_canonical::blobs::s3::S3BlobStore;
    use notarium_core::{ids::BackupId, ports::BackupParticipantPort};

    const EXPECTED_QUARANTINE_MS: i64 = 86_700_000;
    let fixtures = StorageTestFixtures::load_required();
    let schema = fixtures.fresh_pg_schema();
    let s3 = fixtures.s3_config(
        fixtures.fresh_s3_bucket("gc-holds"),
        S3BucketModePolicy::DetectFromBucket,
    );
    admin_ensure_bucket(&s3, Some("Enabled")).await.unwrap();
    let origin = S3BlobStore::open(s3.clone(), None).await.unwrap();
    let config = fixtures.pg_s3_config(sample_installation_id(70), &schema, s3);
    let (store, runtime) = CanonicalRuntime::open(config).await.unwrap();
    let (scope, epoch) = init_test_space(&store, 70).await;
    let prepared = orphan(&store, &scope, epoch, 70).await;
    let publication = store
        .active_blob_publication_id_for_test(&scope.space_id, prepared.digest())
        .await
        .unwrap()
        .unwrap();
    let key = format!("spaces/{}/cas-v1/{publication}/0", scope.space_id);
    let initial = origin.list_exact_key_versions(&key).await.unwrap();
    assert_eq!(initial.len(), 1);
    let data_version = initial[0].version_id.clone();
    let budget = maintenance_ctx(ServicePurpose::Backup).budget;
    assert_eq!(
        store
            .sweep_blob_gc(&budget, &scope, epoch, None)
            .await
            .unwrap()
            .quarantined,
        1
    );

    // At 24h without any hold, the blob is still within the 5-minute safety margin.
    store
        .execute_diagnostic_write_sql_for_test(
            "UPDATE blob_catalog
             SET quarantined_at_ms = (EXTRACT(EPOCH FROM clock_timestamp()) * 1000)::BIGINT - 86400000
             WHERE ref_count = 0",
        )
        .await
        .unwrap();
    assert_eq!(
        store
            .sweep_blob_gc(&budget, &scope, epoch, None)
            .await
            .unwrap()
            .retirements,
        0
    );
    assert_eq!(origin.list_exact_key_versions(&key).await.unwrap().len(), 1);

    // Mature the candidate past 86_700_000 ms while two independent holds protect it.
    let mut source_a = store
        .prepare(
            maintenance_ctx(ServicePurpose::Backup),
            BackupId::from_bytes([70; 16]),
            store.default_backup_budget(),
        )
        .await
        .unwrap();
    let hold_a = source_a.acquire_hold().await.unwrap();
    let mut source_b = store
        .prepare(
            maintenance_ctx(ServicePurpose::Backup),
            BackupId::from_bytes([71; 16]),
            store.default_backup_budget(),
        )
        .await
        .unwrap();
    let hold_b = source_b.acquire_hold().await.unwrap();
    store
        .execute_diagnostic_write_sql_for_test(&format!(
            "UPDATE blob_catalog
             SET quarantined_at_ms = (EXTRACT(EPOCH FROM clock_timestamp()) * 1000)::BIGINT - {EXPECTED_QUARANTINE_MS}
             WHERE ref_count = 0"
        ))
        .await
        .unwrap();
    assert_eq!(
        store
            .sweep_blob_gc(&budget, &scope, epoch, None)
            .await
            .unwrap()
            .retirements,
        0
    );
    hold_a.release().await.unwrap();
    source_a.abort().await.unwrap();
    assert_eq!(
        store
            .sweep_blob_gc(&budget, &scope, epoch, None)
            .await
            .unwrap()
            .retirements,
        0
    );
    assert_eq!(origin.list_exact_key_versions(&key).await.unwrap().len(), 1);

    hold_b.release().await.unwrap();
    source_b.abort().await.unwrap();
    assert_eq!(
        store
            .sweep_blob_gc(&budget, &scope, epoch, None)
            .await
            .unwrap()
            .retirements,
        1
    );
    tokio::time::timeout(Duration::from_secs(10), async {
        while !store.storage_cleanup_idle_for_test() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("cloud retirement must finish once both holds are released");
    let remaining = origin.list_exact_key_versions(&key).await.unwrap();
    assert!(
        remaining.iter().all(|v| v.version_id != data_version),
        "retired data version {data_version} must be deleted from S3"
    );
    assert!(
        store
            .active_blob_publication_id_for_test(&scope.space_id, prepared.digest())
            .await
            .unwrap()
            .is_none()
    );
    runtime.shutdown().await.unwrap();
    fixtures.drop_pg_schema(&schema).await;
}
