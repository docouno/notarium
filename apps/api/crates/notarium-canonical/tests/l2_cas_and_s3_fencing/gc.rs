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
    let stage = || store.stage_batch_blob_for_test(&scope, epoch, &prepared);
    let first = stage().await.unwrap();
    let winner = stage().await.unwrap();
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
    let second = store
        .sweep_blob_gc(&budget, &scope, epoch, first.next)
        .await
        .unwrap();
    assert_eq!(second.inspected, 1);
    assert_eq!(second.quarantined, 1);
    assert!(second.next.is_none());
    runtime.shutdown().await.unwrap();
}
