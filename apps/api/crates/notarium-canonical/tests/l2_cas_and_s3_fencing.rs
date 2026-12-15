#![forbid(unsafe_code)]

mod support;

#[path = "l2_cas_and_s3_fencing/gc.rs"]
mod gc;

#[cfg(unix)]
#[path = "l2_cas_and_s3_fencing/local_directories.rs"]
mod local_directories;

use std::{
    fs,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
};

use bytes::Bytes;
use http::Method;
use notarium_canonical::{
    CanonicalConfig, CanonicalRuntime, CanonicalStore, CreateSpaceSpec, S3BucketMode,
    S3BucketModePolicy,
    blobs::{
        BlobOwnerKind, BlobReferenceClaim, RetirementReason, TerminalMarkerMeta,
        s3::{
            ReqwestS3Transport, S3RawRequest, S3RawResponse, S3Transport, admin_ensure_bucket,
            admin_set_bucket_versioning,
        },
    },
};
use notarium_core::{
    auth::SpaceKind,
    error::{PortError, ValidationReason},
    ids::{LeaseEpoch, NoteId, SpaceSeq},
    model::HistoryScope,
    ports::{ChangeBroadcast, ChangeRead, ChangeReadResult, EntityId, PageLimit, ServicePurpose},
    receipt::ChangeCursor,
};
use tokio::sync::oneshot;

use crate::support::{
    StorageTestFixtures, TempDataRoot, assert_validation_err, maintenance_ctx, sample_folder_id,
    sample_incarnation, sample_installation_id, sample_principal_id, sample_space_id,
};

#[derive(Debug)]
enum VersionReadFault {
    NotFound,
    Deadline,
    MisplacedMarker(TerminalMarkerMeta),
    Pause(oneshot::Sender<()>, oneshot::Receiver<()>),
}

/// Intercepting S3 transport wrapper over live MinIO CE that audits every S3 API call
/// (enforcing 0 multipart/CopyObject calls and `If-None-Match: *` on all data PUTs)
/// and injects deterministic network faults (lost PUT responses, stripped conditional headers).
#[derive(Debug)]
struct AuditingFaultS3Transport {
    inner: ReqwestS3Transport,
    multipart_or_copy_calls: AtomicUsize,
    unconditional_data_puts: AtomicUsize,
    unversioned_cas_deletes: AtomicUsize,
    strip_if_none_match: AtomicBool,
    block_markers: AtomicBool,
    blocked_deletes: Mutex<Option<Vec<String>>>,
    strip_put_version: AtomicBool,
    strip_get_version: AtomicBool,
    drop_next_cas_put_response: AtomicBool,
    interrupted_cas_reads: AtomicUsize,
    truncate_next_versions_list: AtomicBool,
    versioning_on_next_marker: Mutex<Option<notarium_canonical::S3Config>>,
    recorded_cas_put_keys: Mutex<Vec<String>>,
    version_read_fault: Mutex<Option<(String, VersionReadFault)>>,
}

impl AuditingFaultS3Transport {
    fn new(inner: ReqwestS3Transport) -> Arc<Self> {
        Arc::new(Self {
            inner,
            multipart_or_copy_calls: AtomicUsize::new(0),
            unconditional_data_puts: AtomicUsize::new(0),
            unversioned_cas_deletes: AtomicUsize::new(0),
            strip_if_none_match: AtomicBool::new(false),
            block_markers: AtomicBool::new(false),
            blocked_deletes: Mutex::new(None),
            strip_put_version: AtomicBool::new(false),
            strip_get_version: AtomicBool::new(false),
            drop_next_cas_put_response: AtomicBool::new(false),
            interrupted_cas_reads: AtomicUsize::new(0),
            truncate_next_versions_list: AtomicBool::new(false),
            versioning_on_next_marker: Mutex::new(None),
            recorded_cas_put_keys: Mutex::new(Vec::new()),
            version_read_fault: Mutex::new(None),
        })
    }
}

impl S3Transport for AuditingFaultS3Transport {
    fn send<'a>(
        &'a self,
        mut req: S3RawRequest,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = Result<S3RawResponse, PortError>> + Send + 'a>,
    > {
        Box::pin(async move {
            for (qk, _) in &req.query {
                let l = qk.to_ascii_lowercase();
                if l == "uploads" || l == "uploadid" || l == "partnumber" {
                    self.multipart_or_copy_calls.fetch_add(1, Ordering::SeqCst);
                }
            }
            if req
                .headers
                .iter()
                .any(|(hk, _)| hk.eq_ignore_ascii_case("x-amz-copy-source"))
            {
                self.multipart_or_copy_calls.fetch_add(1, Ordering::SeqCst);
            }

            if self.strip_if_none_match.load(Ordering::SeqCst) {
                req.headers
                    .retain(|(hk, _)| !hk.eq_ignore_ascii_case("if-none-match"));
            }

            let is_cas_key = req.key.as_deref().is_some_and(|k| k.contains("/cas-v1/"));

            if is_cas_key && req.method == Method::PUT {
                let is_marker = TerminalMarkerMeta::is_terminal_marker(&req.body);
                if is_marker {
                    if self.block_markers.load(Ordering::SeqCst) {
                        return Err(notarium_canonical::codec::unavailable_retryable(
                            "injected_marker_failure",
                            "simulated temporary marker failure",
                            std::time::Duration::from_millis(50),
                        ));
                    }
                    let change = self.versioning_on_next_marker.lock().unwrap().take();
                    if let Some(cfg) = change {
                        admin_set_bucket_versioning(&cfg, "Enabled").await?;
                    }
                }
                let has_if_none_match = req
                    .headers
                    .iter()
                    .any(|(hk, hv)| hk.eq_ignore_ascii_case("if-none-match") && hv.trim() == "*");
                if !is_marker && !has_if_none_match {
                    self.unconditional_data_puts.fetch_add(1, Ordering::SeqCst);
                }
                if let Some(k) = &req.key {
                    self.recorded_cas_put_keys.lock().unwrap().push(k.clone());
                }
            }

            if is_cas_key && req.method == Method::GET {
                if self
                    .interrupted_cas_reads
                    .try_update(Ordering::SeqCst, Ordering::SeqCst, |n| n.checked_sub(1))
                    .is_ok()
                {
                    return Err(notarium_canonical::codec::unavailable_retryable(
                        "injected_lost_origin_read",
                        "simulated interrupted origin GET",
                        std::time::Duration::from_millis(1),
                    ));
                }
                let fault = self.version_read_fault.lock().unwrap().take_if(|(vid, _)| {
                    req.query.iter().any(|(k, v)| k == "versionId" && v == vid)
                });
                match fault {
                    Some((_, VersionReadFault::Deadline)) => {
                        return Err(notarium_canonical::codec::deadline_not_committed(
                            "version_read_deadline",
                            "simulated version read timeout",
                        ));
                    }
                    Some((_, VersionReadFault::NotFound)) => {
                        return Ok(S3RawResponse {
                            status: 404,
                            headers: Default::default(),
                            body: Bytes::new(),
                        });
                    }
                    Some((vid, VersionReadFault::MisplacedMarker(marker))) => {
                        let mut headers = std::collections::BTreeMap::new();
                        headers.insert("x-amz-version-id".to_owned(), vid);
                        return Ok(S3RawResponse {
                            status: 200,
                            headers,
                            body: marker.encode()?.into(),
                        });
                    }
                    Some((_, VersionReadFault::Pause(reached, resume))) => {
                        reached.send(()).unwrap();
                        resume.await.unwrap();
                    }
                    None => {}
                }
            }

            if is_cas_key && req.method == Method::DELETE {
                let version = req
                    .query
                    .iter()
                    .find(|(qk, qv)| qk == "versionId" && !qv.is_empty());
                if version.is_none() {
                    self.unversioned_cas_deletes.fetch_add(1, Ordering::SeqCst);
                }
                if let Some(blocked) = self.blocked_deletes.lock().unwrap().as_mut() {
                    blocked.push(version.expect("exact DELETE").1.clone());
                    return Ok(S3RawResponse {
                        status: 503,
                        headers: Default::default(),
                        body: Bytes::new(),
                    });
                }
            }

            let should_drop_resp = is_cas_key
                && req.method == Method::PUT
                && !TerminalMarkerMeta::is_terminal_marker(&req.body)
                && self
                    .drop_next_cas_put_response
                    .swap(false, Ordering::SeqCst);

            // Only strip unversioned PUT/GET headers used by upload confirmation
            // and reconciliation; version-pinned retirement GETs (?versionId=...)
            // must echo their requested versionId to verify the returned body.
            let is_versioned_get = req.query.iter().any(|(key, _)| key == "versionId");
            let strip_version = is_cas_key
                && ((req.method == Method::PUT && self.strip_put_version.load(Ordering::SeqCst))
                    || (req.method == Method::GET
                        && !is_versioned_get
                        && self.strip_get_version.load(Ordering::SeqCst)));
            let list_versions = req.query.iter().any(|(key, _)| key == "versions");
            let mut resp = self.inner.send(req).await?;
            if list_versions
                && self
                    .truncate_next_versions_list
                    .swap(false, Ordering::SeqCst)
            {
                assert_eq!(resp.status, 200);
                let end = "</IsTruncated>";
                let offset = std::str::from_utf8(&resp.body).unwrap().find(end).unwrap();
                resp.body.truncate(offset + end.len());
            }
            if strip_version {
                resp.headers.remove("x-amz-version-id");
            }
            if should_drop_resp {
                return Err(notarium_canonical::codec::unavailable_retryable(
                    "injected_lost_put_response",
                    "simulated network drop after MinIO CE accepted PUT",
                    std::time::Duration::from_millis(10),
                ));
            }
            Ok(resp)
        })
    }
}

#[tokio::test]
async fn restore_checks_version_history_even_when_current_keys_are_empty() {
    use notarium_canonical::blobs::s3::require_empty_prefix;
    let fixtures = StorageTestFixtures::load_required();
    let config = fixtures.s3_config(
        fixtures.fresh_s3_bucket("restore-prefix"),
        S3BucketModePolicy::DetectFromBucket,
    );
    admin_ensure_bucket(&config, Some("Enabled")).await.unwrap();
    let audit = AuditingFaultS3Transport::new(ReqwestS3Transport::new(&config).unwrap());
    let check = || require_empty_prefix(audit.as_ref(), config.bucket_mode_policy, "R&D/");
    check().await.unwrap();
    audit
        .truncate_next_versions_list
        .store(true, Ordering::SeqCst);
    assert!(matches!(check().await, Err(PortError::Unavailable(_))));

    // Remove the original version explicitly, leaving only the delete marker.
    let object = |method, query| {
        audit.send(S3RawRequest {
            method,
            key: Some("R&D/old".into()),
            query,
            headers: vec![],
            body: Bytes::new(),
        })
    };
    let original = object(Method::PUT, vec![])
        .await
        .unwrap()
        .version_id()
        .unwrap();
    let marker = object(Method::DELETE, vec![]).await.unwrap();
    assert!(marker.version_id().is_some());
    let removed = object(Method::DELETE, vec![("versionId".into(), original)])
        .await
        .unwrap();
    assert_eq!(removed.status, 204);
    assert_validation_err(&check().await, ValidationReason::InvalidState);
}

async fn init_test_space(store: &CanonicalStore, seed: u8) -> (HistoryScope, LeaseEpoch) {
    let epoch = LeaseEpoch::new(1).unwrap();
    let rec = store
        .create_space(CreateSpaceSpec {
            space_id: sample_space_id(seed),
            incarnation: sample_incarnation(seed),
            root_folder_id: sample_folder_id(seed),
            slug: format!("space-{seed}"),
            kind: SpaceKind::Personal,
            owner: sample_principal_id(seed),
            active_epoch: epoch,
            initial_last_seq: SpaceSeq::ZERO,
            created_at: None,
        })
        .await
        .expect("create space");
    (rec.scope, epoch)
}

fn deterministic_large_payload(len: usize, tag: u8) -> Vec<u8> {
    let mut out = vec![0u8; len];
    let mut state: u64 = 0x9E37_79B9_7F4A_7C15 ^ u64::from(tag);
    for chunk in out.chunks_mut(8) {
        state = state.wrapping_mul(6364136223846793005).wrapping_add(1);
        let bytes = state.to_le_bytes();
        chunk.copy_from_slice(&bytes[..chunk.len()]);
    }
    out
}

async fn run_cas_roundtrip_and_refcount_suite(store: &CanonicalStore, seed: u8) {
    let (scope, epoch) = init_test_space(store, seed).await;

    let (other_scope, _) = init_test_space(store, seed + 100).await;
    let ticket = store
        .stage_blob(&scope, epoch, &store.prepare_blob(b"scoped claim").unwrap())
        .await
        .unwrap();
    let misplaced = store
        .commit_blob_reference_claim(
            &other_scope,
            epoch,
            BlobReferenceClaim {
                owner_kind: BlobOwnerKind::NoteRevision,
                owner_id: notarium_core::ids::NoteId::from_bytes([seed; 16]).to_string(),
                owner_rev_id: "resource-revision".into(),
                resource_key: "carrier".into(),
                ticket: ticket.clone(),
            },
            None,
            None,
        )
        .await;
    assert!(matches!(
        misplaced,
        Err(PortError::Domain(
            notarium_core::DomainError::ResourceNotFound
        ))
    ));
    assert_eq!(
        store
            .get_space(&other_scope.space_id)
            .await
            .unwrap()
            .last_seq,
        SpaceSeq::ZERO
    );
    let note = notarium_core::ids::NoteId::from_bytes([seed; 16]);
    store
        .commit_blob_reference_claim(
            &scope,
            epoch,
            BlobReferenceClaim {
                owner_kind: BlobOwnerKind::NoteRevision,
                owner_id: note.to_string(),
                owner_rev_id: "resource-revision".into(),
                resource_key: "carrier".into(),
                ticket,
            },
            None,
            None,
        )
        .await
        .unwrap();
    let before = store.get_space(&scope.space_id).await.unwrap().last_seq;
    assert!(
        store
            .release_blob_owner_references(&scope, epoch, BlobOwnerKind::NoteRevision, "absent")
            .await
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        store.get_space(&scope.space_id).await.unwrap().last_seq,
        before
    );
    let ChangeReadResult::Log(page) = store
        .catch_up(
            maintenance_ctx(ServicePurpose::Projection),
            ChangeRead::Log {
                after: ChangeCursor {
                    scope: scope.clone(),
                    after: SpaceSeq::ZERO,
                },
                through: before,
                limit: PageLimit::new(8).unwrap(),
            },
        )
        .await
        .unwrap()
    else {
        panic!("expected a change log page")
    };
    assert_eq!(page.changes.len(), 1);
    assert_eq!(page.changes[0].entity, EntityId::Note(note));

    // 1. Empty 0B frame, 511B/512B/513B boundaries, and >4 MiB (9 MiB = 3 S3ChunkedV1 parts).
    let payloads: Vec<(&str, Vec<u8>)> = vec![
        ("empty_0b", Vec::new()),
        ("b511", deterministic_large_payload(511, 1)),
        ("b512", deterministic_large_payload(512, 2)),
        ("b513", deterministic_large_payload(513, 3)),
        (
            "multi_chunk_9mib",
            deterministic_large_payload(9 * 1024 * 1024 + 321, 9),
        ),
    ];

    for (idx, (label, raw)) in payloads.iter().enumerate() {
        let prepared = store.prepare_blob(raw).expect("prepare blob");
        let expected_digest =
            notarium_core::ids::ContentDigest::from_bytes(*blake3::hash(raw).as_bytes());
        assert_eq!(
            prepared.digest(),
            expected_digest,
            "{label} digest mismatch"
        );
        assert_eq!(prepared.raw_size(), raw.len() as u64);

        let ticket = store
            .stage_blob(&scope, epoch, &prepared)
            .await
            .unwrap_or_else(|e| panic!("stage_blob failed for {label}: {e:?}"));

        store
            .commit_blob_reference_claim(
                &scope,
                epoch,
                BlobReferenceClaim {
                    owner_kind: BlobOwnerKind::NoteRevision,
                    owner_id: NoteId::from_bytes([idx as u8; 16]).to_string(),
                    owner_rev_id: format!("rev_{label}_1"),
                    resource_key: "carrier".to_owned(),
                    ticket,
                },
                None,
                None,
            )
            .await
            .expect("bind ref claim");

        let decoded = store
            .read_verified_blob(&scope, expected_digest)
            .await
            .unwrap_or_else(|e| panic!("read_verified_blob failed for {label}: {e:?}"));
        assert_eq!(&decoded, raw, "{label} roundtrip bytes differ");
    }

    // 2. Concurrent duplicate writers + shared refcount preservation + retirement when refs reach 0.
    let shared_payload = deterministic_large_payload(64 * 1024, 42);
    let shared_prepared = store.prepare_blob(&shared_payload).unwrap();
    let shared_digest = shared_prepared.digest();

    let mut handles = Vec::new();
    for idx in 0..8u8 {
        let st = store.clone();
        let sc = scope.clone();
        let prep = shared_prepared.clone();
        handles.push(tokio::spawn(async move {
            let ticket = st
                .stage_blob(&sc, epoch, &prep)
                .await
                .expect("concurrent stage");
            st.commit_blob_reference_claim(
                &sc,
                epoch,
                BlobReferenceClaim {
                    owner_kind: BlobOwnerKind::NoteRevision,
                    owner_id: NoteId::from_bytes([100 + idx; 16]).to_string(),
                    owner_rev_id: format!("rev_{idx}"),
                    resource_key: "carrier".to_owned(),
                    ticket,
                },
                None,
                None,
            )
            .await
            .expect("concurrent commit claim");
        }));
    }
    for h in handles {
        h.await.unwrap();
    }

    // Release 7 of the 8 owners; shared digest still has 1 live ref -> retirement MUST keep it intact!
    for idx in 0..7u8 {
        let zero = store
            .release_blob_owner_references(
                &scope,
                epoch,
                BlobOwnerKind::NoteRevision,
                &NoteId::from_bytes([100 + idx; 16]).to_string(),
            )
            .await
            .unwrap();
        assert!(zero.is_empty(), "digest still has surviving owner(s)");
    }
    let retired_early = store
        .retire_zero_ref_digests(
            &scope,
            epoch,
            &[shared_digest],
            RetirementReason::Purge,
            None,
        )
        .await
        .unwrap();
    assert!(
        retired_early.is_empty(),
        "shared digest with surviving reference must NOT be retired"
    );
    assert_eq!(
        store
            .read_verified_blob(&scope, shared_digest)
            .await
            .unwrap(),
        shared_payload
    );

    // Release final 8th owner -> ref_count drops to 0 -> retirement removes/fences it!
    let zero_final = store
        .release_blob_owner_references(
            &scope,
            epoch,
            BlobOwnerKind::NoteRevision,
            NoteId::from_bytes([107; 16]).as_str(),
        )
        .await
        .unwrap();
    assert_eq!(zero_final, vec![shared_digest]);

    let retired_ids = store
        .retire_zero_ref_digests(&scope, epoch, &zero_final, RetirementReason::Purge, None)
        .await
        .unwrap();
    assert_eq!(retired_ids.len(), 1);
    assert!(
        store
            .retire_zero_ref_digests(&scope, epoch, &zero_final, RetirementReason::Gc, None)
            .await
            .unwrap()
            .is_empty()
    );
    store
        .drive_retirement_to_completion(&scope, epoch, &retired_ids[0])
        .await
        .unwrap();
    assert!(
        matches!(
            store.read_verified_blob(&scope, shared_digest).await,
            Err(PortError::Domain(
                notarium_core::DomainError::ResourceNotFound
            ))
        ),
        "retired zero-ref blob must no longer be readable"
    );
}

#[tokio::test]
async fn l2_local_cas_sqlite_and_pg_parity_corruption_and_symlinks() {
    // 1. SQLite + Local CAS
    let sqlite_root = TempDataRoot::new("l2-sqlite-local");
    let sqlite_cfg =
        CanonicalConfig::local_default(sample_installation_id(10), sqlite_root.data_root());
    let (sqlite_store, sqlite_rt) = CanonicalRuntime::open(sqlite_cfg.clone()).await.unwrap();
    run_cas_roundtrip_and_refcount_suite(&sqlite_store, 10).await;

    // Test corruption detection, missing file detection, write-once publication isolation, and symlink rejection.
    let (scope, epoch) = init_test_space(&sqlite_store, 11).await;
    let payload = b"important canonical note payload for corruption & symlink test".to_vec();
    let prep = sqlite_store.prepare_blob(&payload).unwrap();
    let ticket = sqlite_store.stage_blob(&scope, epoch, &prep).await.unwrap();
    let pub_id = ticket.publication_id().to_owned();
    sqlite_store
        .commit_blob_reference_claim(
            &scope,
            epoch,
            BlobReferenceClaim {
                owner_kind: BlobOwnerKind::NoteRevision,
                owner_id: NoteId::from_bytes([43; 16]).to_string(),
                owner_rev_id: "rev_1".to_owned(),
                resource_key: "carrier".to_owned(),
                ticket,
            },
            None,
            None,
        )
        .await
        .unwrap();

    let physical_path = sqlite_root.data_root().blob(&scope.space_id, &pub_id);
    assert!(physical_path.exists());

    // Tamper physical .zst bytes -> read_verified_blob MUST fail closed!
    let good_compressed = fs::read(&physical_path).unwrap();
    fs::write(&physical_path, b"corrupted-not-zstd").unwrap();
    assert!(
        sqlite_store
            .read_verified_blob(&scope, prep.digest())
            .await
            .is_err(),
        "corrupted local .zst must fail verification"
    );

    // Re-staging the same digest mints a fresh publication_id without mutating the active publication file.
    let restaged = sqlite_store.stage_blob(&scope, epoch, &prep).await.unwrap();
    let restaged_pub_id = restaged.publication_id().to_owned();
    assert_ne!(restaged_pub_id, pub_id);
    let restaged_path = sqlite_root
        .data_root()
        .blob(&scope.space_id, &restaged_pub_id);
    assert!(restaged_path.is_file());
    drop(restaged);

    // Missing file -> fails closed!
    fs::remove_file(&physical_path).unwrap();
    assert!(
        sqlite_store
            .read_verified_blob(&scope, prep.digest())
            .await
            .is_err(),
        "missing physical local .zst must fail closed"
    );

    // Plant symlink at target path -> rejected without following!
    #[cfg(unix)]
    {
        let decoy = sqlite_root.path().join("decoy.zst");
        fs::write(&decoy, &good_compressed).unwrap();
        std::os::unix::fs::symlink(&decoy, &physical_path).unwrap();
        assert!(
            sqlite_store
                .read_verified_blob(&scope, prep.digest())
                .await
                .is_err(),
            "symlinked CAS blob must be rejected"
        );
        let local_store =
            notarium_canonical::blobs::local::LocalBlobStore::open(&sqlite_root.data_root())
                .unwrap();
        assert!(
            local_store
                .stage_physical_file(&scope.space_id, &pub_id, &good_compressed)
                .is_err(),
            "staging over a planted symlink must fail closed"
        );
        fs::remove_file(&physical_path).unwrap();
    }

    let zero = sqlite_store
        .release_blob_owner_references(
            &scope,
            epoch,
            BlobOwnerKind::NoteRevision,
            NoteId::from_bytes([43; 16]).as_str(),
        )
        .await
        .unwrap();
    fs::create_dir(&physical_path).unwrap();
    assert!(
        sqlite_store
            .retire_zero_ref_digests(&scope, epoch, &zero, RetirementReason::Gc, None)
            .await
            .is_err()
    );
    fs::remove_dir(&physical_path).unwrap();
    fs::write(&physical_path, &good_compressed).unwrap();
    drop(sqlite_store);
    sqlite_rt.shutdown().await.unwrap();
    let (recovered, runtime) = CanonicalRuntime::open(sqlite_cfg).await.unwrap();
    assert_eq!(
        recovered
            .execute_diagnostic_read_sql_for_test(
                None,
                "SELECT COUNT(*) FROM blob_retirements WHERE status = 'pending'"
            )
            .await
            .unwrap(),
        0
    );
    assert!(!physical_path.exists());
    assert!(
        !restaged_path.exists(),
        "startup orphan GC must sweep uncommitted local CAS publications"
    );
    runtime.shutdown().await.unwrap();

    // 2. PostgreSQL 16 + S3 CAS parity
    let fixtures = StorageTestFixtures::load_required();
    let pg_schema = fixtures.fresh_pg_schema();
    let pg_cfg = fixtures
        .open_pg_s3_config(sample_installation_id(12), &pg_schema)
        .await;
    let (pg_store, pg_rt) = CanonicalRuntime::open(pg_cfg).await.unwrap();
    run_cas_roundtrip_and_refcount_suite(&pg_store, 12).await;
    drop(pg_store);
    pg_rt.shutdown().await.unwrap();
    fixtures.drop_pg_schema(&pg_schema).await;
}

#[tokio::test]
async fn l2_s3_minio_ce_modes_negative_controls_and_fencing_races() {
    let fixtures = StorageTestFixtures::load_required();

    // --- A. Negative Control 1: Suspended bucket mode fails closed at startup ---
    {
        let susp_bucket = fixtures.fresh_s3_bucket("suspended");
        let susp_s3 = fixtures.s3_config(&susp_bucket, S3BucketModePolicy::DetectFromBucket);
        admin_ensure_bucket(&susp_s3, Some("Suspended"))
            .await
            .expect("create suspended bucket");

        let pg_schema = fixtures.fresh_pg_schema();
        let cfg = fixtures.pg_s3_config(sample_installation_id(20), &pg_schema, susp_s3);
        let res = CanonicalRuntime::open(cfg).await;
        assert_validation_err(&res, ValidationReason::InvalidState);
        fixtures.drop_pg_schema(&pg_schema).await;
    }

    // --- B. Negative Control 2: Stripped/ignored If-None-Match:* fails closed at startup conformance probe ---
    {
        let bad_bucket = fixtures.fresh_s3_bucket("strip-cond");
        let bad_s3 = fixtures.s3_config(&bad_bucket, S3BucketModePolicy::DetectFromBucket);
        admin_ensure_bucket(&bad_s3, None)
            .await
            .expect("create bucket");

        let bad_transport =
            AuditingFaultS3Transport::new(ReqwestS3Transport::new(&bad_s3).unwrap());
        bad_transport
            .strip_if_none_match
            .store(true, Ordering::SeqCst);

        let pg_schema = fixtures.fresh_pg_schema();
        let cfg = fixtures.pg_s3_config(sample_installation_id(21), &pg_schema, bad_s3);
        let res = CanonicalRuntime::open_with_s3_transport(cfg, Some(bad_transport)).await;
        assert!(
            res.is_err(),
            "S3 backend ignoring If-None-Match:* MUST fail closed during conformance probe"
        );
        fixtures.drop_pg_schema(&pg_schema).await;
    }

    // --- C. Full Fencing & Parity Matrix on BOTH NeverVersioned and Enabled MinIO CE Buckets ---
    for (mode_idx, versioning_xml, expected_mode) in [
        (0u8, None, S3BucketMode::NeverVersioned),
        (1u8, Some("Enabled"), S3BucketMode::Enabled),
    ] {
        let bucket = fixtures.fresh_s3_bucket(match expected_mode {
            S3BucketMode::NeverVersioned => "never-ver",
            S3BucketMode::Enabled => "ver-enabled",
        });
        let s3_cfg = fixtures.s3_config(&bucket, S3BucketModePolicy::DetectFromBucket);
        admin_ensure_bucket(&s3_cfg, versioning_xml)
            .await
            .expect("create MinIO CE test bucket");

        let audit_transport =
            AuditingFaultS3Transport::new(ReqwestS3Transport::new(&s3_cfg).unwrap());
        let pg_schema = fixtures.fresh_pg_schema();
        let cfg = fixtures.pg_s3_config(
            sample_installation_id(30 + mode_idx),
            &pg_schema,
            s3_cfg.clone(),
        );
        let (store, rt) =
            CanonicalRuntime::open_with_s3_transport(cfg.clone(), Some(audit_transport.clone()))
                .await
                .expect("open PG + MinIO CE canonical runtime");

        // 1. Full roundtrip (>4 MiB multi-part, 0B empty frame, shared refcounts, retirement).
        run_cas_roundtrip_and_refcount_suite(&store, 40 + mode_idx).await;

        let (scope, epoch1) = init_test_space(&store, 50 + mode_idx).await;

        // 2. Lost PUT response reconciliation via cryptographic origin GET!
        let lost_payload =
            b"payload surviving lost HTTP PUT response via origin GET reconcile".to_vec();
        let lost_prep = store.prepare_blob(&lost_payload).unwrap();
        audit_transport
            .drop_next_cas_put_response
            .store(true, Ordering::SeqCst);
        let lost_ticket = store
            .stage_blob(&scope, epoch1, &lost_prep)
            .await
            .expect("lost PUT response must reconcile cleanly from origin GET");
        store
            .commit_blob_reference_claim(
                &scope,
                epoch1,
                BlobReferenceClaim {
                    owner_kind: BlobOwnerKind::NoteRevision,
                    owner_id: NoteId::from_bytes([44; 16]).to_string(),
                    owner_rev_id: "rev_lost_1".to_owned(),
                    resource_key: "carrier".to_owned(),
                    ticket: lost_ticket,
                },
                None,
                None,
            )
            .await
            .unwrap();
        assert_eq!(
            store
                .read_verified_blob(&scope, lost_prep.digest())
                .await
                .unwrap(),
            lost_payload
        );

        // 3. Registered-but-unsent part + delayed stale PUT before/after marker + takeover + same-digest restage!
        let secret_payload = deterministic_large_payload(5 * 1024 * 1024 + 128, 77 + mode_idx); // 2 parts!
        let secret_prep = store.prepare_blob(&secret_payload).unwrap();
        assert_eq!(secret_prep.s3_parts().len(), 2);

        // Simulate a crashed staging attempt that registered publication + 2 parts in PG, uploaded part 0,
        // and NEVER uploaded part 1 (`upload_confirmed = 0`).
        let manual_pub_id = format!("pub_{mode_idx:032x}");
        let part0_key = format!(
            "spaces/{}/cas-v1/{manual_pub_id}/0",
            scope.space_id.as_str()
        );
        let part1_key = format!(
            "spaces/{}/cas-v1/{manual_pub_id}/1",
            scope.space_id.as_str()
        );
        {
            let mut pg = fixtures.open_raw_pg().await;
            let set_sp = format!("SET search_path TO \"{pg_schema}\"");
            sqlx::query(sqlx::AssertSqlSafe(set_sp))
                .execute(&mut pg)
                .await
                .unwrap();

            sqlx::query(
                "INSERT INTO blob_catalog (
                    space_id, content_blake3, raw_size, compressed_size, ref_count,
                    current_publication_id, admission_state, blob_state, touched_at_ms
                ) VALUES ($1, $2, $3, $4, 0, NULL, 'open', 'staging', 1000)",
            )
            .bind(scope.space_id.as_str())
            .bind(secret_prep.digest().as_bytes().as_slice())
            .bind(secret_prep.raw_size() as i64)
            .bind(secret_prep.compressed_size() as i64)
            .execute(&mut pg)
            .await
            .unwrap();

            sqlx::query(
                "INSERT INTO blob_publications (
                    space_id, publication_id, content_blake3, owner_epoch, codec,
                    state, manifest_sealed, part_count, raw_size, compressed_size,
                    created_at_ms, updated_at_ms
                ) VALUES ($1, $2, $3, 1, 's3_chunked_v1', 'staging', 1, 2, $4, $5, 1000, 1000)",
            )
            .bind(scope.space_id.as_str())
            .bind(&manual_pub_id)
            .bind(secret_prep.digest().as_bytes().as_slice())
            .bind(secret_prep.raw_size() as i64)
            .bind(secret_prep.compressed_size() as i64)
            .execute(&mut pg)
            .await
            .unwrap();

            for (part, key) in [
                (&secret_prep.s3_parts()[0], &part0_key),
                (&secret_prep.s3_parts()[1], &part1_key),
            ] {
                sqlx::query(
                    "INSERT INTO blob_parts (
                        space_id, publication_id, part_index, raw_size, compressed_size,
                        part_blake3, physical_key, observed_version_id, upload_confirmed
                    ) VALUES ($1, $2, $3, $4, $5, $6, $7, NULL, 0)",
                )
                .bind(scope.space_id.as_str())
                .bind(&manual_pub_id)
                .bind(part.part_index as i32)
                .bind(part.raw_size as i64)
                .bind(part.compressed.len() as i64)
                .bind(part.part_blake3.as_bytes().as_slice())
                .bind(key)
                .execute(&mut pg)
                .await
                .unwrap();
            }
            let _ = sqlx::Connection::close(pg).await;
        }

        // Delayed data PUT on part 0 lands BEFORE retirement marker, while part 1 remains unsent!
        let put0_resp = audit_transport
            .send(S3RawRequest {
                method: Method::PUT,
                key: Some(part0_key.clone()),
                query: Vec::new(),
                headers: vec![("if-none-match".to_owned(), "*".to_owned())],
                body: Bytes::copy_from_slice(&secret_prep.s3_parts()[0].compressed),
            })
            .await
            .unwrap();
        assert_eq!(put0_resp.status, 200);
        let stale_part0_vid = put0_resp.version_id();

        // Advance Space lease epoch (takeover to epoch 2) and retire the digest!
        let epoch2 = store
            .advance_space_lease(
                &maintenance_ctx(ServicePurpose::Revocation),
                &scope,
                LeaseEpoch::new(2).unwrap(),
            )
            .await
            .unwrap();

        let digests = [secret_prep.digest()];
        let retire = || {
            store.retire_zero_ref_digests(&scope, epoch2, &digests, RetirementReason::Purge, None)
        };
        if expected_mode == S3BucketMode::Enabled {
            let vid = stale_part0_vid.as_ref().expect("versioned data PUT");
            *audit_transport.version_read_fault.lock().unwrap() =
                Some((vid.clone(), VersionReadFault::NotFound));
            assert!(
                retire().await.is_err(),
                "a still-listed unreadable version must block retirement"
            );
            let query = format!(
                "SELECT retirement_id, data_version_ids_json, target_completed
                 FROM \"{pg_schema}\".blob_retirement_targets WHERE physical_key = $1"
            );
            let (ret_id, saved, completed): (String, Option<String>, i32) =
                sqlx::query_as(sqlx::AssertSqlSafe(query))
                    .bind(&part0_key)
                    .fetch_one(&mut fixtures.open_raw_pg().await)
                    .await
                    .unwrap();
            assert_eq!((saved, completed), (None, 0));

            // Repeat failed exact DELETEs after the fence is in place. The first
            // attempt above lost its read before the version journal committed.
            let drive = || store.drive_retirement_to_completion(&scope, epoch2, &ret_id);
            *audit_transport.blocked_deletes.lock().unwrap() = Some(Vec::new());
            for _ in 0..3 {
                assert!(matches!(drive().await, Err(PortError::Unavailable(_))));
            }
            assert_eq!(
                audit_transport.blocked_deletes.lock().unwrap().take(),
                Some(vec![vid.clone(); 3])
            );
            assert_eq!(
                audit_transport
                    .recorded_cas_put_keys
                    .lock()
                    .unwrap()
                    .iter()
                    .filter(|key| **key == part0_key)
                    .count(),
                2,
                "one data PUT and one marker PUT across all attempts"
            );

            // Pause the first driver at the listed data GET. The peer journals and deletes
            // that exact version, then the first driver receives the real MinIO 404.
            let (reached, paused) = oneshot::channel();
            let (release, resume) = oneshot::channel();
            *audit_transport.version_read_fault.lock().unwrap() =
                Some((vid.clone(), VersionReadFault::Pause(reached, resume)));
            let peer = async {
                paused.await.unwrap();
                drive().await.expect("peer retirement");
                release.send(()).unwrap();
            };
            let (first, ()) = tokio::time::timeout(std::time::Duration::from_secs(30), async {
                tokio::join!(drive(), peer)
            })
            .await
            .expect("overlapping retirement drivers");
            first.expect("retirement after a peer removed the listed version");
        } else {
            assert_eq!(
                retire()
                    .await
                    .expect("retire incomplete staging publication")
                    .len(),
                1
            );
        }

        // Now a delayed old-worker data PUT for unsent part 1 arrives AFTER marker: MUST get 412!
        let late_put1_resp = audit_transport
            .send(S3RawRequest {
                method: Method::PUT,
                key: Some(part1_key.clone()),
                query: Vec::new(),
                headers: vec![("if-none-match".to_owned(), "*".to_owned())],
                body: Bytes::copy_from_slice(&secret_prep.s3_parts()[1].compressed),
            })
            .await
            .unwrap();
        assert_eq!(
            late_put1_resp.status, 412,
            "delayed data PUT after terminal marker MUST be fenced with 412"
        );

        // Verify both part0_key and part1_key hold permanent nonsecret terminal markers (zero secret bytes!),
        // and in Enabled mode the old data versionId on part0_key was permanently deleted!
        for k in [&part0_key, &part1_key] {
            let get_k = audit_transport
                .send(S3RawRequest {
                    method: Method::GET,
                    key: Some(k.clone()),
                    query: Vec::new(),
                    headers: Vec::new(),
                    body: Bytes::new(),
                })
                .await
                .unwrap();
            assert_eq!(get_k.status, 200);
            assert!(
                TerminalMarkerMeta::is_terminal_marker(&get_k.body),
                "retired S3 key '{k}' must permanently serve terminal marker"
            );
        }
        if expected_mode == S3BucketMode::Enabled
            && let Some(vid0) = &stale_part0_vid
        {
            let get_old_ver = audit_transport
                .send(S3RawRequest {
                    method: Method::GET,
                    key: Some(part0_key.clone()),
                    query: vec![("versionId".to_owned(), vid0.clone())],
                    headers: Vec::new(),
                    body: Bytes::new(),
                })
                .await
                .unwrap();
            assert_eq!(
                get_old_ver.status, 404,
                "retired data versionId on Enabled bucket must be deleted"
            );
        }

        // Now re-stage the EXACT SAME logical digest under epoch2!
        // It must get a brand-new publication_id + keys; stale marker PUT / exact DELETE on old keys cannot touch it!
        let restaged_ticket = store
            .stage_blob(&scope, epoch2, &secret_prep)
            .await
            .expect("re-stage same digest after retirement");
        assert_ne!(
            restaged_ticket.publication_id(),
            manual_pub_id,
            "new lifetime of same digest must never reuse retired publication_id"
        );
        store
            .commit_blob_reference_claim(
                &scope,
                epoch2,
                BlobReferenceClaim {
                    owner_kind: BlobOwnerKind::NoteRevision,
                    owner_id: NoteId::from_bytes([45; 16]).to_string(),
                    owner_rev_id: "rev_fresh_1".to_owned(),
                    resource_key: "carrier".to_owned(),
                    ticket: restaged_ticket,
                },
                None,
                None,
            )
            .await
            .unwrap();

        // Simulate stale old cleanup replaying marker PUT + exact-version DELETE on old `part0_key`:
        if expected_mode == S3BucketMode::Enabled
            && let Some(vid0) = &stale_part0_vid
        {
            let _ = audit_transport
                .send(S3RawRequest {
                    method: Method::DELETE,
                    key: Some(part0_key.clone()),
                    query: vec![("versionId".to_owned(), vid0.clone())],
                    headers: Vec::new(),
                    body: Bytes::new(),
                })
                .await
                .unwrap();
        }
        // New live publication remains 100% intact!
        assert_eq!(
            store
                .read_verified_blob(&scope, secret_prep.digest())
                .await
                .unwrap(),
            secret_payload
        );

        // Runtime mode drift check: suspending a live Enabled bucket during serving MUST fail closed!
        if expected_mode == S3BucketMode::Enabled {
            admin_set_bucket_versioning(&s3_cfg, "Suspended")
                .await
                .unwrap();
            let drift_prep = store.prepare_blob(b"post-drift write").unwrap();
            let drift_res = store.stage_blob(&scope, epoch2, &drift_prep).await;
            assert_validation_err(&drift_res, ValidationReason::InvalidState);
        }

        // Audit transport invariants: ZERO multipart/CopyObject, ZERO unconditional data PUTs,
        // and in Enabled mode ZERO unversioned CAS deletes!
        assert_eq!(
            audit_transport
                .multipart_or_copy_calls
                .load(Ordering::SeqCst),
            0,
            "S3 CAS must make zero multipart or CopyObject calls"
        );
        assert_eq!(
            audit_transport
                .unconditional_data_puts
                .load(Ordering::SeqCst),
            0,
            "every S3 CAS data PUT must carry If-None-Match: *"
        );
        if expected_mode == S3BucketMode::Enabled {
            assert_eq!(
                audit_transport
                    .unversioned_cas_deletes
                    .load(Ordering::SeqCst),
                0,
                "Enabled bucket retirement must never issue unversioned DeleteObject on CAS keys"
            );
        }

        if expected_mode == S3BucketMode::NeverVersioned {
            let zero = store
                .release_blob_owner_references(
                    &scope,
                    epoch2,
                    BlobOwnerKind::NoteRevision,
                    NoteId::from_bytes([44; 16]).as_str(),
                )
                .await
                .unwrap();
            assert_eq!(zero, vec![lost_prep.digest()]);
            *audit_transport.versioning_on_next_marker.lock().unwrap() = Some(s3_cfg.clone());
            assert!(
                store
                    .retire_zero_ref_digests(&scope, epoch2, &zero, RetirementReason::Gc, None)
                    .await
                    .is_err()
            );
            assert_eq!(
                store
                    .execute_diagnostic_read_sql_for_test(
                        None,
                        "SELECT COUNT(*) FROM blob_retirements WHERE status = 'pending'"
                    )
                    .await
                    .unwrap(),
                1
            );
            drop(store);
            rt.shutdown().await.unwrap();
            // v1.0 bucket mode is immutable: switching an unversioned bucket to
            // Enabled fails closed on retiring/reading parts that lack a real
            // S3 version ID (no live `?versionId=null` upgrade path).
            let (reopened, runtime) =
                CanonicalRuntime::open_with_s3_transport(cfg, Some(audit_transport.clone()))
                    .await
                    .unwrap();
            assert!(
                reopened
                    .advance_space_lease(
                        &maintenance_ctx(ServicePurpose::Revocation),
                        &scope,
                        epoch2.checked_next().unwrap(),
                    )
                    .await
                    .is_err(),
                "Enabled bucket must fail closed on pending retirement lacking an s3_version_id"
            );
            assert_eq!(
                audit_transport
                    .unversioned_cas_deletes
                    .load(Ordering::SeqCst),
                0
            );
            runtime.shutdown().await.unwrap();
        } else {
            drop(store);
            rt.shutdown().await.unwrap();
        }
        fixtures.drop_pg_schema(&pg_schema).await;
    }
}

#[tokio::test]
async fn local_gc_quarantine_survives_restart_and_reacquisition() {
    use notarium_core::{ids::BackupId, ports::BackupParticipantPort};

    let fixture = TempDataRoot::new("quarantine");
    let config = CanonicalConfig::local_default(sample_installation_id(98), fixture.data_root());
    let (store, runtime) = CanonicalRuntime::open(config.clone()).await.unwrap();
    let (scope, epoch) = init_test_space(&store, 98).await;
    let raw = b"A refcounted blob with an ordinary orphan lifecycle";
    let prepared = store.prepare_blob(raw).unwrap();
    let digest = prepared.digest();
    let note = NoteId::from_bytes([99; 16]);
    let bind = |store: CanonicalStore| {
        let (scope, prepared, note) = (scope.clone(), prepared.clone(), note.clone());
        async move {
            let ticket = store.stage_blob(&scope, epoch, &prepared).await.unwrap();
            store
                .commit_blob_reference_claim(
                    &scope,
                    epoch,
                    BlobReferenceClaim {
                        owner_kind: BlobOwnerKind::NoteRevision,
                        owner_id: note.to_string(),
                        owner_rev_id: "quarantine-reacquisition".into(),
                        resource_key: "carrier".into(),
                        ticket,
                    },
                    None,
                    None,
                )
                .await
                .unwrap();
        }
    };
    let sweep = |store: CanonicalStore| {
        let scope = scope.clone();
        async move {
            store
                .sweep_blob_gc(
                    &maintenance_ctx(ServicePurpose::Backup).budget,
                    &scope,
                    epoch,
                    None,
                )
                .await
                .unwrap()
        }
    };
    bind(store.clone()).await;
    let publication = store
        .active_blob_publication_id_for_test(&scope.space_id, digest)
        .await
        .unwrap()
        .unwrap();
    let path = fixture.data_root().blob(&scope.space_id, &publication);
    let physical = || zstd::stream::decode_all(std::fs::File::open(&path).unwrap()).unwrap();
    store
        .release_blob_owner_references(&scope, epoch, BlobOwnerKind::NoteRevision, note.as_str())
        .await
        .unwrap();
    assert_eq!(sweep(store.clone()).await.quarantined, 1);
    assert_eq!(sweep(store.clone()).await.inspected, 0);
    assert_eq!(physical(), raw);

    runtime.shutdown().await.unwrap();
    let (store, runtime) = CanonicalRuntime::open(config).await.unwrap();
    let observer = rusqlite::Connection::open(fixture.data_root().canonical()).unwrap();
    observer
        .busy_timeout(std::time::Duration::from_secs(3))
        .unwrap();
    let stamp = || {
        observer.query_row("SELECT quarantined_at_ms FROM blob_catalog WHERE space_id=?1 AND content_blake3=?2",
        rusqlite::params![scope.space_id.as_str(), digest.as_bytes().as_slice()], |row| row.get::<_, Option<i64>>(0)).unwrap()
    };
    assert!(stamp().is_some());
    assert_eq!(physical(), raw);
    bind(store.clone()).await;
    assert_eq!(stamp(), None);
    assert_eq!(store.read_verified_blob(&scope, digest).await.unwrap(), raw);
    assert_eq!(sweep(store.clone()).await.inspected, 0);
    store
        .release_blob_owner_references(&scope, epoch, BlobOwnerKind::NoteRevision, note.as_str())
        .await
        .unwrap();
    assert_eq!(sweep(store.clone()).await.quarantined, 1);

    // An old stamp is seeded explicitly so the wait stays deterministic. First
    // confirm 24h stays inside the 5-minute safety margin without any hold.
    const EXPECTED_QUARANTINE_MS: i64 = 86_700_000;
    let age = |millis| {
        observer.execute("UPDATE blob_catalog SET quarantined_at_ms=CAST(unixepoch('subsec')*1000 AS INTEGER)-?1 WHERE space_id=?2 AND content_blake3=?3",
            rusqlite::params![millis, scope.space_id.as_str(), digest.as_bytes().as_slice()]).unwrap();
    };
    age(86_400_000);
    assert_eq!(sweep(store.clone()).await.retirements, 0);
    assert_eq!(physical(), raw);

    // Take two independent holds on the mature candidate and release them one by one.
    let mut prepared_a = store
        .prepare(
            maintenance_ctx(ServicePurpose::Backup),
            BackupId::from_bytes([4; 16]),
            store.default_backup_budget(),
        )
        .await
        .unwrap();
    let hold_a = prepared_a.acquire_hold().await.unwrap();
    let mut prepared_b = store
        .prepare(
            maintenance_ctx(ServicePurpose::Backup),
            BackupId::from_bytes([5; 16]),
            store.default_backup_budget(),
        )
        .await
        .unwrap();
    let hold_b = prepared_b.acquire_hold().await.unwrap();
    age(EXPECTED_QUARANTINE_MS);
    assert_eq!(sweep(store.clone()).await.retirements, 0);
    assert_eq!(physical(), raw);
    hold_a.release().await.unwrap();
    prepared_a.abort().await.unwrap();
    assert_eq!(sweep(store.clone()).await.retirements, 0);
    assert_eq!(physical(), raw);
    hold_b.release().await.unwrap();
    prepared_b.abort().await.unwrap();
    assert_eq!(sweep(store.clone()).await.retirements, 1);
    // Wait for both physical unlink and catalog retirement finalization so
    // the setup UPDATE deterministically mutates the retired catalog row.
    tokio::time::timeout(std::time::Duration::from_secs(3), async {
        loop {
            let finalized: bool = observer
                .query_row(
                    "SELECT EXISTS (
                         SELECT 1 FROM blob_catalog
                         WHERE space_id = ?1 AND content_blake3 = ?2
                           AND admission_state = 'open' AND blob_state = 'retired'
                           AND current_publication_id IS NULL
                     )",
                    rusqlite::params![scope.space_id.as_str(), digest.as_bytes().as_slice()],
                    |row| row.get(0),
                )
                .unwrap();
            if !path.exists() && finalized {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();

    // Simulate a retired catalog row whose historical compressed_size differs
    // from fresh bulk Zstd (e.g. after streaming restore), then re-publish the
    // same digest and verify blob_catalog.compressed_size tracks the new file.
    let updated = observer
        .execute(
            "UPDATE blob_catalog SET compressed_size = 999999
             WHERE space_id = ?1 AND content_blake3 = ?2
               AND admission_state = 'open' AND blob_state = 'retired'
               AND current_publication_id IS NULL",
            rusqlite::params![scope.space_id.as_str(), digest.as_bytes().as_slice()],
        )
        .unwrap();
    assert_eq!(updated, 1, "expected retired catalog row to be updated");
    bind(store.clone()).await;
    let (catalog_compressed, pub_compressed): (i64, i64) = observer
        .query_row(
            "SELECT c.compressed_size, p.compressed_size
             FROM blob_catalog c
             JOIN blob_publications p
               ON p.space_id = c.space_id AND p.publication_id = c.current_publication_id
             WHERE c.space_id = ?1 AND c.content_blake3 = ?2",
            rusqlite::params![scope.space_id.as_str(), digest.as_bytes().as_slice()],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!(
        catalog_compressed, pub_compressed,
        "re-publishing over a retired catalog row must refresh compressed_size"
    );
    assert_ne!(catalog_compressed, 999_999);

    runtime.shutdown().await.unwrap();
}

#[test]
fn decode_zstd_verified_rejects_raw_size_over_64mib_before_decompression() {
    use notarium_canonical::blobs::{MAX_BLOB_DECODE_BYTES, decode_zstd_verified};
    use notarium_core::error::CommitEffect;
    // Pass garbage compressed bytes: the raw_size cap must trigger BEFORE Zstd header parsing.
    let raw_size = MAX_BLOB_DECODE_BYTES + 1;
    let err = decode_zstd_verified(
        b"not-valid-zstd-bytes",
        None,
        raw_size,
        notarium_core::ids::ContentDigest::from_bytes([0xAB; 32]),
    )
    .expect_err("oversized raw_size must be rejected before decompression");
    let mut hasher = blake3::Hasher::new();
    hasher.update(b"notarium-canonical-diag-v1:");
    hasher.update(b"blob_decode_limit_exceeded");
    hasher.update(b":");
    hasher.update(
        format!("raw_size {raw_size} exceeds decode cap {MAX_BLOB_DECODE_BYTES}").as_bytes(),
    );
    let expected_digest =
        notarium_core::ids::ContentDigest::from_bytes(*hasher.finalize().as_bytes());
    let PortError::Internal(failure) = err else {
        panic!("expected PortError::Internal for oversized raw_size, got {err:?}");
    };
    assert_eq!(failure.effect(), CommitEffect::NotCommitted);
    assert_eq!(
        failure.diagnostic_ref(),
        expected_digest,
        "must fail with exact blob_decode_limit_exceeded diagnostic digest before Zstd decode"
    );
}

#[tokio::test]
async fn prepare_blob_rejects_raw_size_over_64mib() {
    use notarium_canonical::blobs::{BlobCodecTag, MAX_BLOB_DECODE_BYTES, PreparedBlobSource};

    let oversized = vec![b'a'; MAX_BLOB_DECODE_BYTES as usize + 1];
    for codec in [BlobCodecTag::LocalZstdV1, BlobCodecTag::S3ChunkedV1] {
        assert_validation_err(
            &PreparedBlobSource::prepare(&oversized, codec),
            ValidationReason::InvalidRange,
        );
    }
}

#[tokio::test]
async fn local_shutdown_does_not_deadlock_with_held_staged_blob_ticket() {
    let temp = TempDataRoot::new("l2-shutdown-held-ticket");
    let cfg = CanonicalConfig::local_default(sample_installation_id(0x93), temp.data_root());
    let (store, runtime) = CanonicalRuntime::open(cfg.clone()).await.unwrap();
    let scope = HistoryScope {
        space_id: sample_space_id(0x93),
        incarnation: sample_incarnation(0x93),
    };
    store
        .create_space(CreateSpaceSpec {
            space_id: scope.space_id.clone(),
            incarnation: scope.incarnation,
            root_folder_id: sample_folder_id(0x93),
            slug: "shutdown-ticket".to_owned(),
            kind: SpaceKind::Personal,
            owner: sample_principal_id(0x93),
            active_epoch: LeaseEpoch::new(1).unwrap(),
            initial_last_seq: SpaceSeq::ZERO,
            created_at: None,
        })
        .await
        .unwrap();

    let payload = b"held ticket payload that must not deadlock shutdown ".repeat(64);
    let prepared = store.prepare_blob(&payload).unwrap();
    let held_ticket = store
        .stage_blob(&scope, LeaseEpoch::new(1).unwrap(), &prepared)
        .await
        .unwrap();
    let orphan_path = temp
        .data_root()
        .blob(&scope.space_id, held_ticket.publication_id());
    assert!(
        orphan_path.is_file(),
        "staged local publication must exist before shutdown"
    );

    tokio::time::timeout(std::time::Duration::from_secs(3), runtime.shutdown())
        .await
        .expect("runtime.shutdown must not deadlock when an uncommitted staging ticket is alive")
        .expect("clean shutdown");
    drop(held_ticket);
    drop(store);

    let (_reopened, reopened_rt) = CanonicalRuntime::open(cfg).await.unwrap();
    assert!(
        !orphan_path.exists(),
        "startup orphan GC must sweep uncommitted local publications left across restart"
    );
    reopened_rt.shutdown().await.unwrap();
}

#[tokio::test]
async fn local_cas_startup_retries_blocked_orphan_before_rotating_session() {
    let temp = TempDataRoot::new("l2-orphan-retry");
    let cfg = CanonicalConfig::local_default(sample_installation_id(0x94), temp.data_root());
    let (store, runtime) = CanonicalRuntime::open(cfg.clone()).await.unwrap();
    let (scope, epoch) = init_test_space(&store, 0x94).await;
    let prepared = store
        .prepare_blob(b"uncommitted local publication")
        .unwrap();
    let ticket = store.stage_blob(&scope, epoch, &prepared).await.unwrap();
    let publication = ticket.publication_id();
    let blob = temp.data_root().blob(&scope.space_id, publication);
    let marker = temp.path().join(format!(
        "blobs/.staging/pub.{}.{publication}.inflight",
        scope.space_id.as_str()
    ));
    let session = fs::read_to_string(&marker).unwrap();
    assert!(!session.is_empty());
    drop(ticket);
    runtime.shutdown().await.unwrap();
    drop(store);

    // A directory blocks unlink even when the test runs with elevated privileges.
    let saved = blob.with_extension("saved");
    fs::rename(&blob, &saved).unwrap();
    fs::create_dir(&blob).unwrap();
    let error = CanonicalRuntime::open(cfg.clone())
        .await
        .expect_err("orphan cleanup must finish before session rotation");
    assert!(matches!(error, PortError::Unavailable(_)));
    assert_eq!(fs::read_to_string(&marker).unwrap(), session);
    let current: String =
        sqlx::query_scalar("SELECT open_session_id FROM schema_meta WHERE singleton_id = 1")
            .fetch_one(&mut temp.open_raw_sqlite().await)
            .await
            .unwrap();
    assert_eq!(current, session);

    fs::remove_dir(&blob).unwrap();
    fs::rename(&saved, &blob).unwrap();
    let (_store, runtime) = CanonicalRuntime::open(cfg).await.unwrap();
    assert!(!blob.exists());
    assert!(!marker.exists());
    runtime.shutdown().await.unwrap();
}

#[tokio::test]
async fn local_cas_mismatched_sqlite_pair_refuses_open_without_deleting_blobs() {
    use notarium_canonical::BlobBackendConfig;
    use notarium_core::{
        auth::{EngineAuthContext, SpaceGrant, SpaceRole, VerifiedHuman},
        classes::DocClass,
        ids::{CommandKey, ContentDigest, GrantId, RequestId},
        ports::{
            CallBudget, Cancellation, CreateNote, GetNote, Mutation, NoteWritePort, Preconditions,
            SpaceContext,
        },
        receipt::{CausalBasis, CommandIdentity},
    };
    use std::{collections::BTreeMap, time::Duration};

    let sql_a = TempDataRoot::new("l2-pair-sql-a");
    let blob_a = TempDataRoot::new("l2-pair-blob-a");
    let sql_empty = TempDataRoot::new("l2-pair-sql-empty");
    let sql_other = TempDataRoot::new("l2-pair-sql-other");
    let blob_other = TempDataRoot::new("l2-pair-blob-other");
    let sql_legacy = TempDataRoot::new("l2-pair-sql-legacy");

    let installation = sample_installation_id(0x95);
    let make_pair = |sql_root: &TempDataRoot, blob_root: &TempDataRoot| {
        let mut cfg = CanonicalConfig::local_default(installation.clone(), sql_root.data_root());
        cfg.blobs = BlobBackendConfig::Local {
            data_root: blob_root.data_root(),
        };
        cfg
    };

    // 1. Create a real Space + note in (sql_a, blob_a).
    let (store_a, runtime_a) = CanonicalRuntime::open(make_pair(&sql_a, &blob_a))
        .await
        .unwrap();
    let scope = HistoryScope {
        space_id: sample_space_id(0x95),
        incarnation: sample_incarnation(0x95),
    };
    let owner = sample_principal_id(0x95);
    store_a
        .create_space(CreateSpaceSpec {
            space_id: scope.space_id.clone(),
            incarnation: scope.incarnation,
            root_folder_id: sample_folder_id(0x95),
            slug: "pairing-space".to_owned(),
            kind: SpaceKind::Personal,
            owner: owner.clone(),
            active_epoch: LeaseEpoch::new(1).unwrap(),
            initial_last_seq: SpaceSeq::ZERO,
            created_at: None,
        })
        .await
        .unwrap();
    let note_id = NoteId::from_bytes([0x95; 16]);
    let grant = SpaceGrant {
        role: SpaceRole::Owner,
        read_classes: DocClass::all(),
        write_classes: DocClass::all(),
        project_root: None,
    };
    let verified = VerifiedHuman::attest(
        owner.clone(),
        GrantId::from_bytes([0x95; 16]),
        BTreeMap::from([(scope.space_id.clone(), grant)]),
        true,
    );
    let owner_ctx = SpaceContext::new(
        EngineAuthContext::for_human(verified),
        scope.clone(),
        CallBudget {
            request: RequestId::from_bytes([0x95; 16]),
            cancellation: Cancellation::default(),
            remaining: Duration::from_secs(10),
        },
    )
    .unwrap();
    let body_text = "# Paired Note\n\npersistent-body-sentinel-95\n";
    store_a
        .create_note(
            owner_ctx.clone(),
            Mutation {
                identity: CommandIdentity {
                    scope: scope.clone(),
                    actor: owner.clone(),
                    key: CommandKey::from_bytes([0x95; 16]),
                    hash: ContentDigest::from_bytes([0x95; 32]),
                },
                preconditions: Preconditions::default(),
                input: CreateNote {
                    note: note_id.clone(),
                    parent: None,
                    slug: "paired-note".into(),
                    class: DocClass::UserDoc,
                    carrier: body_text.into(),
                    folder_page: false,
                },
            },
        )
        .await
        .unwrap();
    runtime_a.shutdown().await.unwrap();

    // Locate the physical `.zst` publication file in `blob_a` and verify `.pairing.json` exists.
    let pairing_file = blob_a.data_root().root().join("blobs/.pairing.json");
    assert!(
        pairing_file.is_file(),
        "local CAS pairing marker must be written on open"
    );
    let local_probe =
        notarium_canonical::blobs::local::LocalBlobStore::open(&blob_a.data_root()).unwrap();
    let pubs_before = local_probe.list_all_publications().unwrap();
    assert_eq!(
        pubs_before.len(),
        1,
        "expected exactly 1 physical note blob"
    );
    let blob_path = blob_a
        .data_root()
        .blob(&pubs_before[0].0, &pubs_before[0].1);
    assert!(blob_path.is_file());
    drop(local_probe);

    // 2. Opening populated `blob_a` with an EMPTY `sql_empty` directory (same installation_id!)
    //    must fail closed before creating/sweeping and leave the physical blob untouched.
    let err_empty = CanonicalRuntime::open(make_pair(&sql_empty, &blob_a))
        .await
        .expect_err("empty SQL dir paired with populated local CAS must fail closed");
    assert!(matches!(err_empty, PortError::Internal(_)));
    assert!(
        blob_path.is_file(),
        "mismatched empty SQL open must NEVER delete physical CAS blobs"
    );

    // 3. Opening populated `blob_a` with a DIFFERENT already-initialized SQLite DB (`sql_other`)
    //    with the same installation_id must also fail closed and preserve `blob_a`.
    let (_store_other, rt_other) = CanonicalRuntime::open(make_pair(&sql_other, &blob_other))
        .await
        .unwrap();
    rt_other.shutdown().await.unwrap();
    let err_other = CanonicalRuntime::open(make_pair(&sql_other, &blob_a))
        .await
        .expect_err("different SQLite DB paired with populated local CAS must fail closed");
    assert!(matches!(err_other, PortError::Internal(_)));
    assert!(
        blob_path.is_file(),
        "mismatched existing SQL open must NEVER delete physical CAS blobs"
    );

    // 4. Removing `.pairing.json` from a populated local CAS fails closed for
    //    every opener (including the original DB; v1 never silently adopts an
    //    unmarked populated CAS) without deleting any blob files.
    let saved_pairing = fs::read(&pairing_file).unwrap();
    fs::remove_file(&pairing_file).unwrap();
    assert!(
        CanonicalRuntime::open(make_pair(&sql_legacy, &blob_a))
            .await
            .is_err()
    );
    assert!(
        CanonicalRuntime::open(make_pair(&sql_other, &blob_a))
            .await
            .is_err()
    );
    assert!(
        CanonicalRuntime::open(make_pair(&sql_a, &blob_a))
            .await
            .is_err(),
        "populated local CAS without .pairing.json must fail closed"
    );
    assert!(
        !pairing_file.exists(),
        "failed open must never recreate .pairing.json"
    );
    assert!(
        blob_path.is_file(),
        "unmarked populated CAS must survive rejected opens intact"
    );

    // 5. Restoring `.pairing.json` on the original `(sql_a, blob_a)` pair
    //    succeeds and reads the original note body cleanly.
    fs::write(&pairing_file, &saved_pairing).unwrap();
    let (reopened, reopened_rt) = CanonicalRuntime::open(make_pair(&sql_a, &blob_a))
        .await
        .expect("restoring original SQLite + CAS pair must succeed");
    assert!(pairing_file.is_file());
    let snap = reopened
        .get_note(
            owner_ctx.clone(),
            GetNote {
                note: note_id,
                revision: None,
                causal: CausalBasis::Await(Default::default()),
            },
        )
        .await
        .expect("note body must remain readable after returning original pair");
    assert_eq!(
        snap.document.explicit_read(owner_ctx.auth()).unwrap(),
        body_text
    );
    reopened_rt.shutdown().await.unwrap();
}

#[tokio::test]
async fn local_cas_pairing_rejects_empty_cas_unreadable_dir_and_partial_unmarked_cas() {
    use notarium_canonical::BlobBackendConfig;
    use notarium_core::{
        auth::{EngineAuthContext, SpaceGrant, SpaceRole, VerifiedHuman},
        classes::DocClass,
        ids::{CommandKey, ContentDigest, GrantId, RequestId},
        ports::{
            CallBudget, Cancellation, CreateNote, GetNote, Mutation, NoteWritePort, Preconditions,
            SpaceContext,
        },
        receipt::{CausalBasis, CommandIdentity},
    };
    use std::{collections::BTreeMap, time::Duration};

    let sql_a = TempDataRoot::new("l2-pair2-sql-a");
    let blob_a = TempDataRoot::new("l2-pair2-blob-a");
    let blob_empty = TempDataRoot::new("l2-pair2-blob-empty");
    let blob_partial = TempDataRoot::new("l2-pair2-blob-partial");
    let sql_fresh = TempDataRoot::new("l2-pair2-sql-fresh");

    let installation = sample_installation_id(0x96);
    let make_pair = |sql_root: &TempDataRoot, blob_root: &TempDataRoot| {
        let mut cfg = CanonicalConfig::local_default(installation.clone(), sql_root.data_root());
        cfg.blobs = BlobBackendConfig::Local {
            data_root: blob_root.data_root(),
        };
        cfg
    };

    let (store_a, runtime_a) = CanonicalRuntime::open(make_pair(&sql_a, &blob_a))
        .await
        .unwrap();
    let scope = HistoryScope {
        space_id: sample_space_id(0x96),
        incarnation: sample_incarnation(0x96),
    };
    let owner = sample_principal_id(0x96);
    store_a
        .create_space(CreateSpaceSpec {
            space_id: scope.space_id.clone(),
            incarnation: scope.incarnation,
            root_folder_id: sample_folder_id(0x96),
            slug: "pairing-space-2".to_owned(),
            kind: SpaceKind::Personal,
            owner: owner.clone(),
            active_epoch: LeaseEpoch::new(1).unwrap(),
            initial_last_seq: SpaceSeq::ZERO,
            created_at: None,
        })
        .await
        .unwrap();
    let grant = SpaceGrant {
        role: SpaceRole::Owner,
        read_classes: DocClass::all(),
        write_classes: DocClass::all(),
        project_root: None,
    };
    let owner_ctx = SpaceContext::new(
        EngineAuthContext::for_human(VerifiedHuman::attest(
            owner.clone(),
            GrantId::from_bytes([0x96; 16]),
            BTreeMap::from([(scope.space_id.clone(), grant)]),
            true,
        )),
        scope.clone(),
        CallBudget {
            request: RequestId::from_bytes([0x96; 16]),
            cancellation: Cancellation::default(),
            remaining: Duration::from_secs(10),
        },
    )
    .unwrap();
    let note_1 = NoteId::from_bytes([0x96; 16]);
    let note_2 = NoteId::from_bytes([0x97; 16]);
    for (idx, (id, slug, body)) in [
        (note_1.clone(), "note-one", "# One\n\nbody-one-sentinel\n"),
        (note_2.clone(), "note-two", "# Two\n\nbody-two-sentinel\n"),
    ]
    .into_iter()
    .enumerate()
    {
        let tag = 0xA0_u8 + idx as u8;
        store_a
            .create_note(
                owner_ctx.clone(),
                Mutation {
                    identity: CommandIdentity {
                        scope: scope.clone(),
                        actor: owner.clone(),
                        key: CommandKey::from_bytes([tag; 16]),
                        hash: ContentDigest::from_bytes([tag; 32]),
                    },
                    preconditions: Preconditions::default(),
                    input: CreateNote {
                        note: id,
                        parent: None,
                        slug: slug.into(),
                        class: DocClass::UserDoc,
                        carrier: body.into(),
                        folder_page: false,
                    },
                },
            )
            .await
            .unwrap();
    }
    runtime_a.shutdown().await.unwrap();

    // Case A: Populated SQLite paired with an empty/missing local CAS must fail closed
    // without writing `.pairing.json`.
    let err_empty = CanonicalRuntime::open(make_pair(&sql_a, &blob_empty))
        .await
        .expect_err("populated SQLite + empty CAS must fail closed");
    assert!(matches!(err_empty, PortError::Internal(_)));
    assert!(
        !blob_empty
            .data_root()
            .root()
            .join("blobs/.pairing.json")
            .exists(),
        "empty CAS must not be stamped with .pairing.json"
    );

    // Case B: Partial unmarked CAS containing only 1 of 2 live publications must fail closed
    // without writing `.pairing.json` or deleting the surviving blob.
    let local_probe =
        notarium_canonical::blobs::local::LocalBlobStore::open(&blob_a.data_root()).unwrap();
    let pubs = local_probe.list_all_publications().unwrap();
    assert_eq!(pubs.len(), 2, "expected 2 physical note blobs");
    drop(local_probe);
    let src_blob_1 = blob_a.data_root().blob(&pubs[0].0, &pubs[0].1);
    let dst_blob_1 = blob_partial.data_root().blob(&pubs[0].0, &pubs[0].1);
    fs::create_dir_all(dst_blob_1.parent().unwrap()).unwrap();
    fs::copy(&src_blob_1, &dst_blob_1).unwrap();
    let err_partial = CanonicalRuntime::open(make_pair(&sql_a, &blob_partial))
        .await
        .expect_err("partial unmarked CAS missing a live publication must fail closed");
    assert!(matches!(err_partial, PortError::Internal(_)));
    assert!(
        !blob_partial
            .data_root()
            .root()
            .join("blobs/.pairing.json")
            .exists(),
        "partial unmarked CAS must not be stamped with .pairing.json"
    );
    assert!(
        dst_blob_1.is_file(),
        "rejected partial CAS open must preserve existing blob files"
    );

    // Case C (Unix): Unreadable space directory in an unmarked CAS must fail closed
    // when opening a fresh SQLite dir instead of treating I/O error as empty CAS.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let pairing_file = blob_a.data_root().root().join("blobs/.pairing.json");
        let saved_pairing = fs::read(&pairing_file).unwrap();
        fs::remove_file(&pairing_file).unwrap();
        let space_dir = blob_a
            .data_root()
            .root()
            .join("blobs")
            .join(scope.space_id.as_str());
        let saved_mode = fs::metadata(&space_dir).unwrap().permissions().mode();
        fs::set_permissions(&space_dir, fs::Permissions::from_mode(0o000)).unwrap();
        let open_res = CanonicalRuntime::open(make_pair(&sql_fresh, &blob_a)).await;
        // Restore permissions immediately before assertions so TempDataRoot cleanup always succeeds.
        fs::set_permissions(&space_dir, fs::Permissions::from_mode(saved_mode)).unwrap();
        assert!(
            open_res.is_err(),
            "unreadable unmarked CAS directory must fail closed on fresh SQLite open"
        );
        assert!(
            !sql_fresh.data_root().canonical().exists(),
            "failed pre-open scan must not create canonical.sqlite"
        );
        assert!(
            !pairing_file.exists(),
            "failed pre-open scan must not stamp .pairing.json"
        );
        // Clean-slate v1: populated CAS without `.pairing.json` fails closed even with its own SQLite DB.
        assert!(
            CanonicalRuntime::open(make_pair(&sql_a, &blob_a))
                .await
                .is_err(),
            "populated local CAS missing .pairing.json must fail closed"
        );
        fs::write(&pairing_file, &saved_pairing).unwrap();

        // Case 4: Leaf `.zst` symlink in an otherwise empty unmarked CAS must fail
        // closed during pre-open scan instead of being treated as an empty CAS.
        let sym_blob = TempDataRoot::new("cas-sym-blob");
        let sym_sql = TempDataRoot::new("cas-sym-sql");
        let sym_pub = "aa00000000000000";
        let sym_shard = sym_blob
            .data_root()
            .root()
            .join("blobs")
            .join(scope.space_id.as_str())
            .join(notarium_core::epoch::local_blob_shard(sym_pub));
        fs::create_dir_all(&sym_shard).unwrap();
        let outside_target = sym_blob.data_root().root().join("outside.txt");
        fs::write(&outside_target, b"not-a-cas-blob").unwrap();
        std::os::unix::fs::symlink(&outside_target, sym_shard.join(format!("{sym_pub}.zst")))
            .unwrap();
        let sym_open = CanonicalRuntime::open(make_pair(&sym_sql, &sym_blob)).await;
        assert!(
            sym_open.is_err(),
            "leaf .zst symlink in unmarked CAS must fail closed"
        );
        assert!(
            !sym_sql.data_root().canonical().exists(),
            "failed symlink scan must not create canonical.sqlite"
        );
    }

    // Positive control: original (sql_a, blob_a) pair still opens cleanly and reads both notes.
    let (reopened, reopened_rt) = CanonicalRuntime::open(make_pair(&sql_a, &blob_a))
        .await
        .expect("restoring original SQLite + CAS pair must succeed");
    for (id, expected) in [
        (note_1, "# One\n\nbody-one-sentinel\n"),
        (note_2, "# Two\n\nbody-two-sentinel\n"),
    ] {
        let snap = reopened
            .get_note(
                owner_ctx.clone(),
                GetNote {
                    note: id,
                    revision: None,
                    causal: CausalBasis::Await(Default::default()),
                },
            )
            .await
            .unwrap();
        assert_eq!(
            snap.document.explicit_read(owner_ctx.auth()).unwrap(),
            expected
        );
    }
    reopened_rt.shutdown().await.unwrap();
}

#[tokio::test]
async fn local_cas_startup_gc_preserves_blobs_committed_after_older_sqlite_snapshot() {
    use notarium_canonical::BlobBackendConfig;
    use notarium_core::{
        auth::{EngineAuthContext, SpaceGrant, SpaceRole, VerifiedHuman},
        classes::DocClass,
        ids::{CommandKey, ContentDigest, GrantId, RequestId},
        ports::{
            CallBudget, Cancellation, CreateNote, GetNote, Mutation, NoteWritePort, Preconditions,
            SpaceContext,
        },
        receipt::{CausalBasis, CommandIdentity},
    };
    use std::{collections::BTreeMap, time::Duration};

    let sql_a = TempDataRoot::new("l2-snap-sql-a");
    let sql_snap = TempDataRoot::new("l2-snap-sql-older");
    let blob_a = TempDataRoot::new("l2-snap-blob-a");

    let installation = sample_installation_id(0x98);
    let make_pair = |sql_root: &TempDataRoot, blob_root: &TempDataRoot| {
        let mut cfg = CanonicalConfig::local_default(installation.clone(), sql_root.data_root());
        cfg.blobs = BlobBackendConfig::Local {
            data_root: blob_root.data_root(),
        };
        cfg
    };

    let (store_a, runtime_a) = CanonicalRuntime::open(make_pair(&sql_a, &blob_a))
        .await
        .unwrap();
    let scope = HistoryScope {
        space_id: sample_space_id(0x98),
        incarnation: sample_incarnation(0x98),
    };
    let owner = sample_principal_id(0x98);
    store_a
        .create_space(CreateSpaceSpec {
            space_id: scope.space_id.clone(),
            incarnation: scope.incarnation,
            root_folder_id: sample_folder_id(0x98),
            slug: "snapshot-pair-space".to_owned(),
            kind: SpaceKind::Personal,
            owner: owner.clone(),
            active_epoch: LeaseEpoch::new(1).unwrap(),
            initial_last_seq: SpaceSeq::ZERO,
            created_at: None,
        })
        .await
        .unwrap();
    let owner_ctx = SpaceContext::new(
        EngineAuthContext::for_human(VerifiedHuman::attest(
            owner.clone(),
            GrantId::from_bytes([0x98; 16]),
            BTreeMap::from([(
                scope.space_id.clone(),
                SpaceGrant {
                    role: SpaceRole::Owner,
                    read_classes: DocClass::all(),
                    write_classes: DocClass::all(),
                    project_root: None,
                },
            )]),
            true,
        )),
        scope.clone(),
        CallBudget {
            request: RequestId::from_bytes([0x98; 16]),
            cancellation: Cancellation::default(),
            remaining: Duration::from_secs(10),
        },
    )
    .unwrap();
    let note_1 = NoteId::from_bytes([0x98; 16]);
    let note_2 = NoteId::from_bytes([0x99; 16]);
    store_a
        .create_note(
            owner_ctx.clone(),
            Mutation {
                identity: CommandIdentity {
                    scope: scope.clone(),
                    actor: owner.clone(),
                    key: CommandKey::from_bytes([0x98; 16]),
                    hash: ContentDigest::from_bytes([0x98; 32]),
                },
                preconditions: Preconditions::default(),
                input: CreateNote {
                    note: note_1.clone(),
                    parent: None,
                    slug: "snap-note-one".into(),
                    class: DocClass::UserDoc,
                    carrier: "# Snap One\n\nbefore-snapshot\n".into(),
                    folder_page: false,
                },
            },
        )
        .await
        .unwrap();
    runtime_a.shutdown().await.unwrap();

    // Snapshot canonical.sqlite BEFORE note_2 is written (same installation_id + initialized_at).
    fs::create_dir_all(sql_snap.data_root().canonical().parent().unwrap()).unwrap();
    fs::copy(
        sql_a.data_root().canonical(),
        sql_snap.data_root().canonical(),
    )
    .unwrap();

    // Reopen live DB and commit note_2 into the shared CAS directory.
    let (store_a2, runtime_a2) = CanonicalRuntime::open(make_pair(&sql_a, &blob_a))
        .await
        .unwrap();
    let note_2_digest = ContentDigest::from_bytes(
        *blake3::hash(b"# Snap Two\n\nafter-snapshot-must-survive\n").as_bytes(),
    );
    store_a2
        .create_note(
            owner_ctx.clone(),
            Mutation {
                identity: CommandIdentity {
                    scope: scope.clone(),
                    actor: owner.clone(),
                    key: CommandKey::from_bytes([0x99; 16]),
                    hash: ContentDigest::from_bytes([0x99; 32]),
                },
                preconditions: Preconditions::default(),
                input: CreateNote {
                    note: note_2.clone(),
                    parent: None,
                    slug: "snap-note-two".into(),
                    class: DocClass::UserDoc,
                    carrier: "# Snap Two\n\nafter-snapshot-must-survive\n".into(),
                    folder_page: false,
                },
            },
        )
        .await
        .unwrap();
    let note_2_pub = store_a2
        .active_blob_publication_id_for_test(&scope.space_id, note_2_digest)
        .await
        .unwrap()
        .expect("committed note_2 must have an active publication_id");
    runtime_a2.shutdown().await.unwrap();

    // Simulate a crash right after SQLite COMMIT of note_2, before best-effort
    // `.inflight` cleanup ran, by restoring note_2's session-scoped `.inflight`
    // marker with `sql_a`'s recorded `open_session_id`.
    let live_session_id: String = {
        let mut raw = sql_a.open_raw_sqlite().await;
        let sid: String =
            sqlx::query_scalar("SELECT open_session_id FROM schema_meta WHERE singleton_id = 1")
                .fetch_one(&mut raw)
                .await
                .unwrap();
        let _ = sqlx::Connection::close(raw).await;
        sid
    };
    let inflight_path = blob_a.data_root().root().join(format!(
        "blobs/.staging/pub.{}.{note_2_pub}.inflight",
        scope.space_id.as_str()
    ));
    fs::create_dir_all(inflight_path.parent().unwrap()).unwrap();
    fs::write(&inflight_path, live_session_id.as_bytes()).unwrap();

    // Opening the older SQLite snapshot against the live CAS must NOT unlink
    // note_2's blob or clear its `.inflight` marker (its open_session_id differs).
    let (_snap_store, snap_rt) = CanonicalRuntime::open(make_pair(&sql_snap, &blob_a))
        .await
        .expect("opening older SQLite snapshot against paired CAS succeeds");
    snap_rt.shutdown().await.unwrap();
    assert!(
        inflight_path.is_file(),
        "older SQLite snapshot open must preserve unresolved foreign-session .inflight marker"
    );

    // Returning to the up-to-date SQLite DB must still read BOTH note_1 and note_2 cleanly,
    // and resolve note_2's leftover `.inflight` marker now that SQLite confirms commitment.
    let (live_store, live_rt) = CanonicalRuntime::open(make_pair(&sql_a, &blob_a))
        .await
        .expect("reopening up-to-date SQLite DB after snapshot open succeeds");
    assert!(
        !inflight_path.exists(),
        "reopening live SQLite DB must clear resolved .inflight marker for committed note_2"
    );
    for (id, expected) in [
        (note_1, "# Snap One\n\nbefore-snapshot\n"),
        (note_2, "# Snap Two\n\nafter-snapshot-must-survive\n"),
    ] {
        let snap = live_store
            .get_note(
                owner_ctx.clone(),
                GetNote {
                    note: id,
                    revision: None,
                    causal: CausalBasis::Await(Default::default()),
                },
            )
            .await
            .expect("committed blob after older snapshot must remain intact");
        assert_eq!(
            snap.document.explicit_read(owner_ctx.auth()).unwrap(),
            expected
        );
    }
    live_rt.shutdown().await.unwrap();
}
