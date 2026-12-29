use super::*;
use notarium_canonical::{
    ArchiveJobClass,
    peers::archive_import::{ArchiveCommitAuthority, ArchiveObjectKind},
};
use notarium_core::ports::{ArchiveRevocationLease, RevocationLease};
use std::sync::{
    Mutex,
    atomic::{AtomicBool, AtomicUsize},
    mpsc,
};
use tokio::sync::Notify;

struct HoldFinalCheck {
    calls: AtomicUsize,
    entered: Arc<Notify>,
    release: Mutex<mpsc::Receiver<()>>,
}

impl RevocationLease for HoldFinalCheck {
    fn check(&self) -> Result<(), PortError> {
        // The first check admits the mutation. Hold the final check until the
        // independent reader observes expiry on the backend's own clock.
        if self.calls.fetch_add(1, Ordering::SeqCst) == 1 {
            self.entered.notify_one();
            tokio::task::block_in_place(|| {
                self.release
                    .lock()
                    .unwrap()
                    .recv_timeout(Duration::from_secs(10))
            })
            .unwrap();
        }
        Ok(())
    }
}

impl ArchiveRevocationLease for HoldFinalCheck {
    fn revalidate_archive(&self) -> PortFuture<'_, ()> {
        Box::pin(async { Ok(()) })
    }
}

/// Simulates a remote logout whose notification has not reached this worker.
struct PendingRevocation;

impl RevocationLease for PendingRevocation {
    fn check(&self) -> Result<(), PortError> {
        Ok(())
    }
}

impl ArchiveRevocationLease for PendingRevocation {
    fn revalidate_archive(&self) -> PortFuture<'_, ()> {
        Box::pin(async { Err(DomainError::AccessDenied.into()) })
    }
}

struct SlowRevalidation(Arc<AtomicBool>);

impl RevocationLease for SlowRevalidation {
    fn check(&self) -> Result<(), PortError> {
        Ok(())
    }
}

impl ArchiveRevocationLease for SlowRevalidation {
    fn revalidate_archive(&self) -> PortFuture<'_, ()> {
        Box::pin(async {
            self.0.store(true, Ordering::SeqCst);
            tokio::time::sleep(Duration::from_millis(600)).await;
            Ok(())
        })
    }
}

struct LiveRegistration;

impl RevocationLease for LiveRegistration {
    fn check(&self) -> Result<(), PortError> {
        Ok(())
    }
}

impl ArchiveRevocationLease for LiveRegistration {
    fn revalidate_archive(&self) -> PortFuture<'_, ()> {
        Box::pin(async { Ok(()) })
    }
}

async fn archive_space(store: &CanonicalStore, seed: u8) -> (PrincipalId, HistoryScope) {
    let owner = sample_principal_id(seed);
    let scope = store
        .create_space(CreateSpaceSpec {
            space_id: sample_space_id(seed),
            incarnation: sample_incarnation(seed),
            root_folder_id: sample_folder_id(seed),
            slug: format!("original-lease-{seed}"),
            kind: SpaceKind::Personal,
            owner: owner.clone(),
            // A new Space can start at zero even though the first job
            // lease it grants already has a positive epoch.
            active_epoch: LeaseEpoch::ZERO,
            initial_last_seq: SpaceSeq::ZERO,
            created_at: None,
        })
        .await
        .unwrap()
        .scope;
    (owner, scope)
}

#[tokio::test]
async fn pg_note_save_survives_concurrent_export_hold_release() {
    use sqlx::Connection;

    async fn waiter(conn: &mut sqlx::PgConnection, blocker: i32) -> i32 {
        loop {
            if let Some(pid) = sqlx::query_scalar(
                "SELECT pid FROM pg_locks WHERE NOT granted AND $1=ANY(pg_blocking_pids(pid))",
            )
            .bind(blocker)
            .fetch_optional(&mut *conn)
            .await
            .unwrap()
            {
                return pid;
            }
            tokio::task::yield_now().await;
        }
    }

    let fixtures = StorageTestFixtures::load_required();
    let schema = fixtures.fresh_pg_schema();
    let config = fixtures
        .open_pg_s3_config(sample_installation_id(242), &schema)
        .await;
    let (store, runtime) = CanonicalRuntime::open(config).await.unwrap();
    let (owner, scope) = archive_space(&store, 242).await;
    let ctx = || owner_ctx(&scope, owner.clone());
    let first = sample_note_id(1);
    let second = sample_note_id(2);
    let before = "# Before\n";
    for (note, slug) in [(&first, "first"), (&second, "second")] {
        store
            .create_note(
                ctx(),
                next_mutation(
                    &scope,
                    &owner,
                    CreateNote {
                        folder_page: false,
                        note: note.clone(),
                        parent: None,
                        slug: slug.into(),
                        class: DocClass::UserDoc,
                        carrier: before.into(),
                    },
                ),
            )
            .await
            .unwrap();
    }
    store
        .create_archive_job(
            with_archive_credential(ctx()),
            next_mutation(
                &scope,
                &owner,
                ContentJobKind::ExportSpace { encrypted: false },
            ),
            Box::new(LiveRegistration),
        )
        .await
        .unwrap();
    let claim = store
        .claim_next_job(&make_budget(), &scope, "export", Duration::from_secs(30))
        .await
        .unwrap()
        .unwrap();
    let cut = store
        .capture_archive_export_paged(&ctx(), &claim, async { Ok(()) })
        .await
        .unwrap();
    let plan = patch::plan(
        before,
        frontmatter::analyze(before, DocClass::UserDoc)
            .unwrap()
            .carrier
            .body,
        vec![(
            CarrierEditOrigin::Body,
            ByteSpan::new(before.len(), before.len()).unwrap(),
            "Saved.\n".into(),
        )],
    )
    .unwrap();
    let edit = |note| {
        store.edit_note(
            ctx(),
            next_mutation(
                &scope,
                &owner,
                EditNote {
                    note,
                    plan: plan.clone(),
                },
            ),
        )
    };
    edit(first.clone()).await.unwrap();

    // Lock the first shadow so the real release stalls in ON DELETE CASCADE
    // after deleting the cut. The second note has no shadow yet.
    let mut observer = fixtures.open_raw_pg().await;
    let mut barrier = observer.begin().await.unwrap();
    let blocker = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "SELECT pg_backend_pid() FROM {schema}.archive_export_shadows
         WHERE backup_id=$1 AND entity_kind='note' AND entity_id=$2 FOR UPDATE"
    )))
    .bind(cut.hold_id.as_str())
    .bind(first.as_str())
    .fetch_one(&mut *barrier)
    .await
    .unwrap();
    let release = cut.release();
    tokio::pin!(release);
    let releasing = tokio::select! {
        result = &mut release => panic!("release bypassed the locked shadow: {result:?}"),
        pid = waiter(&mut barrier, blocker) => pid,
    };
    let mut save = edit(second.clone());
    tokio::select! {
        result = &mut release => panic!("release ended before the save: {result:?}"),
        _ = &mut save => panic!("save did not wait for the pending release"),
        _ = waiter(&mut barrier, releasing) => {},
    }
    barrier.rollback().await.unwrap();
    release.await.unwrap();
    save.await.unwrap();

    let saved = store
        .get_note(
            ctx(),
            GetNote {
                note: second,
                revision: None,
                causal: CausalBasis::Exact(ReceiptSet::default()),
            },
        )
        .await
        .unwrap();
    assert_eq!(
        saved.document.explicit_read(ctx().auth()).unwrap(),
        "# Before\nSaved.\n"
    );
    let retained: bool = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "SELECT EXISTS(SELECT FROM {schema}.backup_holds)
             OR EXISTS(SELECT FROM {schema}.archive_export_cuts)
             OR EXISTS(SELECT FROM {schema}.archive_export_shadows)"
    )))
    .fetch_one(&mut observer)
    .await
    .unwrap();
    assert!(!retained);
    runtime.shutdown().await.unwrap();
    fixtures.drop_pg_schema(&schema).await;
}

#[tokio::test]
async fn unsealed_source_deadline_includes_the_writer_wait() {
    use tokio::time::Instant;

    let fixtures = StorageTestFixtures::load_required();
    let local = TempDataRoot::new("archive-source-deadline");
    let schema = fixtures.fresh_pg_schema();
    let installation = sample_installation_id(241);
    let sqlite = CanonicalConfig::local_default(installation.clone(), local.data_root());
    let pg = fixtures.open_pg_s3_config(installation, &schema).await;
    for (config, cloud) in [(sqlite, false), (pg, true)] {
        let (store, runtime) = CanonicalRuntime::open(config).await.unwrap();
        let (owner, scope) = archive_space(&store, 239).await;
        let namespace = ContentDigest::from_bytes([41; 32]);
        let id = ArtifactId::from_bytes([41; 16]);
        let ctx = owner_ctx(&scope, owner);
        let reserve = async |remaining| {
            let mut request = ctx.clone();
            request.budget.remaining = remaining;
            store
                .reserve_archive_source_upload(&request, id.clone(), 1, namespace)
                .await
        };
        assert_validation_err(
            &reserve(Duration::MAX).await,
            ValidationReason::InvalidLimit,
        );
        assert_validation_err(
            &reserve(Duration::from_millis(i64::MAX as u64)).await,
            ValidationReason::InvalidTimestamp,
        );
        assert!(matches!(
            reserve(Duration::ZERO).await,
            Err(PortError::DeadlineExceeded(_))
        ));

        let budget = ctx.budget.remaining;
        let pause = store.acquire_writer_safe_point().await.unwrap();
        let start = Instant::now();
        let mut pending = Box::pin(reserve(budget));
        tokio::select! {
            _ = &mut pending => panic!("a paused writer reserved an upload"),
            result = tokio::time::timeout(
                Duration::from_secs(5), store.wait_for_writer_safe_point_block_for_test()
            ) => result.unwrap().unwrap(),
        }
        let blocked = Instant::now();
        tokio::time::sleep(Duration::from_millis(10)).await;
        let wait = blocked.elapsed();
        drop(pause);
        pending.await.unwrap();

        // The reservation took at least the observed wait and at most the
        // entire call. Use those bounds instead of comparing wall clocks.
        let minimum = budget.saturating_sub(start.elapsed()).as_millis() as i64;
        let maximum = (budget.as_millis() - wait.as_millis()) as i64;
        let live = store
            .take_abandoned_archive_uploads(&make_budget(), namespace, None)
            .await
            .unwrap();
        assert!(live.uploads.is_empty());

        if cloud {
            // The UPDATE has run when Control revalidation starts. An expired
            // command must leave the pending row eligible for cleanup below.
            let mut short = with_archive_credential(ctx.clone());
            short.budget.remaining = Duration::from_millis(300);
            let entered = Arc::new(AtomicBool::new(false));
            let object = notarium_canonical::peers::archive_import::ArchiveObject {
                installation: store.installation_id().clone(),
                namespace,
                scope: scope.clone(),
                id: id.clone(),
                kind: ArchiveObjectKind::Source,
                digest: ContentDigest::from_bytes([17; 32]),
                bytes: 1,
                segments: Vec::new(),
            };
            let result = store
                .finish_archive_source_upload(
                    &short,
                    object,
                    Box::new(SlowRevalidation(entered.clone())),
                )
                .await;
            assert!(entered.load(Ordering::SeqCst));
            assert!(
                matches!(result, Err(PortError::DeadlineExceeded(_))),
                "{result:?}"
            );
        }

        // Age the row by the longest possible remaining lifetime. Move both
        // timestamps together to preserve the interval chosen by the writer.
        let table = if cloud {
            format!("\"{schema}\".archive_uploads")
        } else {
            "archive_uploads".to_owned()
        };
        let age = sqlx::AssertSqlSafe(format!(
            "UPDATE {table} SET source_deadline_ms=source_deadline_ms-$1, created_at_ms=created_at_ms-$1
             WHERE artifact_id=$2
             RETURNING source_deadline_ms-created_at_ms"
        ));
        let lifetime: i64 = if cloud {
            sqlx::query_scalar(age)
                .bind(maximum)
                .bind(id.as_str())
                .fetch_one(&mut fixtures.open_raw_pg().await)
                .await
                .unwrap()
        } else {
            sqlx::query_scalar(age)
                .bind(maximum)
                .bind(id.as_str())
                .fetch_one(&mut local.open_raw_sqlite().await)
                .await
                .unwrap()
        };
        assert!(
            (minimum..=maximum).contains(&lifetime),
            "{lifetime} outside {minimum}..={maximum}"
        );
        let expired = store
            .take_abandoned_archive_uploads(&make_budget(), namespace, None)
            .await
            .unwrap();
        assert_eq!(expired.uploads.len(), 1);
        assert_eq!(expired.uploads[0].id, id);
        runtime.shutdown().await.unwrap();
    }
    fixtures.drop_pg_schema(&schema).await;
}

#[tokio::test]
async fn archive_cleanup_preserves_a_renewed_upload_and_reclaims_its_neighbor() {
    use notarium_canonical::peers::{
        archive_export::{ExportPublication, StoredExport},
        archive_import::ArchiveObject,
    };
    use sqlx::{AssertSqlSafe, Connection};

    let fixtures = StorageTestFixtures::load_required();
    let local = TempDataRoot::new("archive-cleanup-renewal");
    let schema = fixtures.fresh_pg_schema();
    let installation = sample_installation_id(242);
    let sqlite = CanonicalConfig::local_default(installation.clone(), local.data_root());
    let pg = fixtures.open_pg_s3_config(installation, &schema).await;
    for (config, cloud) in [(sqlite, false), (pg, true)] {
        let (store, runtime) = CanonicalRuntime::open(config).await.unwrap();
        let namespace = ContentDigest::from_bytes([44; 32]);
        let reserve = async |seed| {
            let (owner, scope) = archive_space(&store, seed).await;
            let ctx = owner_ctx(&scope, owner.clone());
            store
                .create_archive_job(
                    with_archive_credential(ctx.clone()),
                    next_mutation(
                        &scope,
                        &owner,
                        ContentJobKind::ExportSpace { encrypted: false },
                    ),
                    Box::new(LiveRegistration),
                )
                .await
                .unwrap();
            let claim = store
                .claim_next_job(&make_budget(), &scope, "worker", Duration::from_secs(60))
                .await
                .unwrap()
                .unwrap();
            let id = ArtifactId::from_bytes([seed; 16]);
            store
                .reserve_archive_upload(
                    &ctx,
                    &claim,
                    id.clone(),
                    ArchiveObjectKind::Export,
                    1,
                    namespace,
                )
                .await
                .unwrap();
            (scope, claim, id)
        };
        let (scope, claim, id) = reserve(1).await;
        let (other, _, abandoned) = reserve(2).await;
        let (put_scope, _, put_id) = reserve(3).await;
        let publishing = ArchiveObject {
            installation: store.installation_id().clone(),
            namespace,
            scope: put_scope,
            id: put_id,
            kind: ArchiveObjectKind::Export,
            digest: ContentDigest::from_bytes([46; 32]),
            bytes: 1,
            segments: Vec::new(),
        };
        let admit = async || {
            store
                .admit_archive_put(&make_budget(), &publishing, Duration::from_secs(30))
                .await
        };
        admit().await.unwrap();
        let sweep = async || {
            let mut budget = make_budget();
            budget.remaining = Duration::from_secs(2);
            let page = store
                .take_abandoned_archive_uploads(&budget, namespace, None)
                .await
                .unwrap();
            assert!(page.failure.is_none() && page.next.is_none());
            assert_eq!(page.uploads.len(), 1);
            assert_eq!(page.uploads[0].id, abandoned);
        };
        if cloud {
            let mut db = fixtures.open_raw_pg().await;
            sqlx::query(AssertSqlSafe(format!("SET search_path TO \"{schema}\"")))
                .execute(&mut db)
                .await
                .unwrap();
            // Reproduce the two versions visible during heartbeat commit
            // without racing a wall clock. Only the writer sees the renewal.
            sqlx::query("UPDATE content_jobs SET lease_until_ms=0")
                .execute(&mut db)
                .await
                .unwrap();
            let mut heartbeat = db.begin().await.unwrap();
            sqlx::query("SELECT 1 FROM spaces WHERE space_id=$1 FOR NO KEY UPDATE")
                .bind(scope.space_id.as_str())
                .fetch_one(&mut *heartbeat)
                .await
                .unwrap();
            sqlx::query("UPDATE content_jobs SET lease_until_ms=$1 WHERE space_id=$2 AND job_id=$3 RETURNING 1")
                .bind(claim.lease_until_ms)
                .bind(scope.space_id.as_str())
                .bind(claim.job.id.as_str())
                .fetch_one(&mut *heartbeat)
                .await
                .unwrap();
            sweep().await;
            heartbeat.commit().await.unwrap();
        } else {
            sqlx::query("UPDATE content_jobs SET lease_until_ms=0 WHERE space_id IN ($1,$2)")
                .bind(other.space_id.as_str())
                .bind(publishing.scope.space_id.as_str())
                .execute(&mut local.open_raw_sqlite().await)
                .await
                .unwrap();
            store
                .heartbeat_archive_job(
                    &make_budget(),
                    &scope,
                    &claim,
                    Duration::from_secs(60),
                    (0, None),
                    ArchiveCommitAuthority::new(Box::new(LiveRegistration)),
                )
                .await
                .unwrap();
        }
        // The retiring neighbor can be replayed. The renewed upload can still publish.
        sweep().await;
        let object = ArchiveObject {
            installation: store.installation_id().clone(),
            namespace,
            scope: scope.clone(),
            id: id.clone(),
            kind: ArchiveObjectKind::Export,
            digest: ContentDigest::from_bytes([45; 32]),
            bytes: 1,
            segments: Vec::new(),
        };
        let completed = store
            .complete_archive_job(
                &make_budget(),
                &scope,
                &claim,
                JobCompletionOutcome::Exported(ExportPublication {
                    descriptor: StoredExport {
                        object,
                        chat_taint_mask: 0,
                    },
                    cut: store.read_space(&scope.space_id).await.unwrap().last_seq,
                    privacy_generation: 0,
                    files: 1,
                }),
                ArchiveCommitAuthority::new(Box::new(LiveRegistration)),
            )
            .await
            .unwrap();
        assert_eq!(completed.value.artifacts, [id]);
        // The expired worker cannot start another PUT. Cleanup has to
        // preserve the journal for a request that was already admitted.
        assert!(admit().await.is_err());
        sweep().await;
        if cloud {
            let mut db = fixtures.open_raw_pg().await;
            sqlx::query(AssertSqlSafe(format!(
                "UPDATE \"{schema}\".archive_uploads SET put_until_ms=0"
            )))
            .execute(&mut db)
            .await
            .unwrap();
        } else {
            sqlx::query("UPDATE archive_uploads SET put_until_ms=0")
                .execute(&mut local.open_raw_sqlite().await)
                .await
                .unwrap();
        }
        let page = store
            .take_abandoned_archive_uploads(&make_budget(), namespace, None)
            .await
            .unwrap();
        assert_eq!(page.uploads.len(), 2);
        let upload = page
            .uploads
            .into_iter()
            .find(|upload| upload.id == publishing.id)
            .unwrap();
        assert!(admit().await.is_err());
        store
            .finish_archive_upload_cleanup(&make_budget(), upload)
            .await
            .unwrap();
        assert!(admit().await.is_err());
        if cloud {
            let (drained_scope, _, drained_id) = reserve(4).await;
            let drained_obj = ArchiveObject {
                installation: store.installation_id().clone(),
                namespace,
                scope: drained_scope.clone(),
                id: drained_id,
                kind: ArchiveObjectKind::Export,
                digest: ContentDigest::from_bytes([47; 32]),
                bytes: 1,
                segments: Vec::new(),
            };
            let proj_maint = notarium_core::ports::MaintenanceContext {
                authority: ServiceAuthority::admit(ServicePurpose::Projection),
                budget: make_budget(),
            };
            let _admitted = store
                .admit_projection_space(&proj_maint, &drained_scope)
                .await
                .unwrap();
            let maint = notarium_core::ports::MaintenanceContext {
                authority: ServiceAuthority::admit(ServicePurpose::Revocation),
                budget: make_budget(),
            };
            store
                .drain_projection_owner(&maint, &drained_scope)
                .await
                .unwrap();
            let denied = store
                .admit_archive_put(&make_budget(), &drained_obj, Duration::from_secs(30))
                .await;
            assert_validation_err(&denied, ValidationReason::InvalidAuthority);
        }
        runtime.shutdown().await.unwrap();
    }
    fixtures.drop_pg_schema(&schema).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn archive_commit_rechecks_the_original_lease_at_admission() {
    let fixtures = StorageTestFixtures::load_required();
    let local = TempDataRoot::new("archive-commit-lease");
    let schema = fixtures.fresh_pg_schema();
    let installation = sample_installation_id(239);
    let sqlite = CanonicalConfig::local_default(installation.clone(), local.data_root());
    let pg = fixtures.open_pg_s3_config(installation, &schema).await;
    for (config, mut pg_clock) in [(sqlite, None), (pg, Some(fixtures.open_raw_pg().await))] {
        let backend = if pg_clock.is_some() {
            "PostgreSQL"
        } else {
            "SQLite"
        };
        let (store, runtime) = CanonicalRuntime::open(config).await.unwrap();
        let (owner, scope) = archive_space(&store, 239).await;
        let ctx = || owner_ctx(&scope, owner.clone());
        let namespace = ContentDigest::from_bytes([42; 32]);
        let expired = ArtifactId::from_bytes([17; 16]);
        for value in 1..=17 {
            store
                .reserve_archive_source_upload(
                    &ctx(),
                    ArtifactId::from_bytes([value; 16]),
                    1,
                    namespace,
                )
                .await
                .unwrap();
        }
        // This upload sorts after a full page of live, jobless sources.
        if let Some(conn) = &mut pg_clock {
            let mark = format!(
                "UPDATE \"{schema}\".archive_uploads SET source_deadline_ms=0, created_at_ms=9223372036854775807 WHERE artifact_id=$1"
            );
            sqlx::query(sqlx::AssertSqlSafe(mark))
                .bind(expired.as_str())
                .execute(conn)
                .await
                .unwrap();
        } else {
            sqlx::query("UPDATE archive_uploads SET source_deadline_ms=0, created_at_ms=9223372036854775807 WHERE artifact_id=$1")
                .bind(expired.as_str()).execute(&mut local.open_raw_sqlite().await).await.unwrap();
        }
        let first = store
            .take_abandoned_archive_uploads(&make_budget(), namespace, None)
            .await
            .unwrap();
        assert!(
            first.uploads.is_empty(),
            "{backend} retired a live jobless input"
        );
        assert!(first.next.is_some());
        let second = store
            .take_abandoned_archive_uploads(&make_budget(), namespace, first.next.as_ref())
            .await
            .unwrap();
        assert!(second.next.is_none());
        assert_eq!(
            second
                .uploads
                .iter()
                .map(|upload| &upload.id)
                .collect::<Vec<_>>(),
            [&expired]
        );
        // Leave the last generation retiring for replay. A corrupt first
        // record must not block its 15 neighbors or the next page.
        let corrupt = ArtifactId::from_bytes([1; 16]);
        let table = if pg_clock.is_some() {
            format!("\"{schema}\".archive_uploads")
        } else {
            "archive_uploads".to_owned()
        };
        let spoil = sqlx::AssertSqlSafe(format!(
            "UPDATE {table} SET source_deadline_ms=0,
             created_at_ms=CASE WHEN artifact_id=$1 THEN 0 ELSE created_at_ms END,
             object_bytes=CASE WHEN artifact_id=$1 THEN 68719476737 ELSE object_bytes END"
        ));
        if let Some(conn) = &mut pg_clock {
            sqlx::query(spoil)
                .bind(corrupt.as_str())
                .execute(conn)
                .await
                .unwrap();
        } else {
            sqlx::query(spoil)
                .bind(corrupt.as_str())
                .execute(&mut local.open_raw_sqlite().await)
                .await
                .unwrap();
        }
        let first = store
            .take_abandoned_archive_uploads(&make_budget(), namespace, None)
            .await
            .unwrap();
        assert_eq!(
            first.failure,
            Some(DomainError::validation(ValidationReason::InvalidLimit).into())
        );
        assert_eq!(first.uploads.len(), 15);
        assert!(first.uploads.iter().all(|upload| upload.id != corrupt));
        assert!(first.next.is_some());
        let second = store
            .take_abandoned_archive_uploads(&make_budget(), namespace, first.next.as_ref())
            .await
            .unwrap();
        assert!(second.next.is_none() && second.failure.is_none());
        assert_eq!(second.uploads.len(), 1);
        assert_eq!(second.uploads[0].id, expired);
        store
            .finish_archive_upload_cleanup(
                &make_budget(),
                second.uploads.into_iter().next().unwrap(),
            )
            .await
            .unwrap();

        let enqueue = async || {
            store
                .create_archive_job(
                    with_archive_credential(ctx()),
                    next_mutation(
                        &scope,
                        &owner,
                        ContentJobKind::ExportSpace { encrypted: false },
                    ),
                    Box::new(LiveRegistration),
                )
                .await
                .unwrap()
                .value
        };
        let claim = async |duration| {
            store
                .claim_next_archive_job(
                    &make_budget(),
                    &scope,
                    "worker",
                    duration,
                    ArchiveJobClass::Export,
                )
                .await
                .unwrap()
                .unwrap()
        };
        let mut db_clock = async || {
            match &mut pg_clock {
                Some(conn) => sqlx::query_scalar::<_, i64>(
                    "SELECT floor(extract(epoch from clock_timestamp())*1000)::bigint",
                )
                .fetch_one(conn)
                .await
                .unwrap(),
                // Local job leases use the process wall clock.
                None => notarium_canonical::codec::now_unix_ms().unwrap(),
            }
        };
        let failure = ContentDigest::from_bytes([239; 32]);
        let succeeded = || JobCompletionOutcome::Succeeded {
            completed_units: 1,
            total_units: Some(1),
            artifacts: Vec::new(),
            result_msgpack: None,
        };

        let job = enqueue().await;
        for heartbeat in [true, false] {
            let attempt = claim(Duration::from_secs(2)).await;
            assert_eq!(attempt.job.id, job.id);
            if heartbeat {
                let namespace = ContentDigest::from_bytes([43; 32]);
                store
                    .reserve_archive_upload(
                        &ctx(),
                        &attempt,
                        ArtifactId::from_bytes([43; 16]),
                        ArchiveObjectKind::Export,
                        1,
                        namespace,
                    )
                    .await
                    .unwrap();
                let live_export = store
                    .take_abandoned_archive_uploads(&make_budget(), namespace, None)
                    .await
                    .unwrap();
                assert!(live_export.uploads.is_empty());
                assert!(live_export.next.is_none());
            }
            let cut = store.read_space(&scope.space_id).await.unwrap().last_seq;
            let entered = Arc::new(Notify::new());
            let (release, wait) = mpsc::channel();
            let authority = ArchiveCommitAuthority::new(Box::new(HoldFinalCheck {
                calls: AtomicUsize::new(0),
                entered: entered.clone(),
                release: Mutex::new(wait),
            }));
            let effect = async {
                if heartbeat {
                    store
                        .heartbeat_archive_job(
                            &make_budget(),
                            &scope,
                            &attempt,
                            Duration::from_secs(30),
                            (10, Some(10)),
                            authority,
                        )
                        .await
                        .map(drop)
                } else {
                    store
                        .complete_archive_job(
                            &make_budget(),
                            &scope,
                            &attempt,
                            succeeded(),
                            authority,
                        )
                        .await
                        .map(drop)
                }
            };
            let expire = async {
                tokio::time::timeout(Duration::from_secs(5), entered.notified())
                    .await
                    .unwrap();
                let now = db_clock().await;
                assert!(
                    now < attempt.lease_until_ms,
                    "the final callback started with a live lease"
                );
                tokio::time::sleep(Duration::from_millis(
                    attempt.lease_until_ms.abs_diff(now) + 2,
                ))
                .await;
                let after = db_clock().await;
                eprintln!(
                    "{backend} heartbeat={heartbeat} before_ms={now} lease_until_ms={} after_ms={after}",
                    attempt.lease_until_ms
                );
                assert!(after >= attempt.lease_until_ms);
                release.send(()).unwrap();
            };
            let (result, ()) = tokio::join!(effect, expire);
            assert_validation_err(&result, ValidationReason::InvalidAuthority);
            let current = store.get_job(ctx(), job.id.clone()).await.unwrap();
            assert_eq!(
                (current.state, current.lease, current.completed_units),
                (JobState::Running, attempt.job.lease, 0)
            );
            assert_eq!(
                store.read_space(&scope.space_id).await.unwrap().last_seq,
                cut
            );
        }

        // The general worker APIs and a failure before Control admission
        // have no registration. Expire each lease after its SQL mutation.
        let faults = store.writer_faults().unwrap();
        enum Effect {
            Heartbeat,
            Completion,
            Rejection,
        }
        let mut last_lease = job.lease;
        for effect in [Effect::Heartbeat, Effect::Completion, Effect::Rejection] {
            let short = claim(Duration::from_secs(1)).await;
            assert_eq!(short.job.id, job.id);
            assert!(short.job.lease > last_lease);
            last_lease = short.job.lease;
            let cut = store.read_space(&scope.space_id).await.unwrap().last_seq;
            faults
                .pre_commit_space_delays
                .lock()
                .await
                .insert(scope.space_id.clone(), Duration::from_millis(1200));
            let denied = match effect {
                Effect::Heartbeat => store
                    .heartbeat_job_lease(
                        &make_budget(),
                        &scope,
                        &job.id,
                        &short.lease_owner,
                        short.job.lease,
                        Duration::from_secs(30),
                        1,
                        Some(2),
                    )
                    .await
                    .map(drop),
                Effect::Completion => store
                    .complete_job(
                        &make_budget(),
                        &scope,
                        &job.id,
                        &short.lease_owner,
                        short.job.lease,
                        succeeded(),
                    )
                    .await
                    .map(drop),
                Effect::Rejection => {
                    store
                        .fail_unadmitted_archive_job(&make_budget(), &scope, &short, failure)
                        .await
                }
            };
            faults
                .pre_commit_space_delays
                .lock()
                .await
                .remove(&scope.space_id);
            assert_validation_err(&denied, ValidationReason::InvalidAuthority);
            let current = store.get_job(ctx(), job.id.clone()).await.unwrap();
            assert_eq!(
                (current.state, current.lease, current.completed_units),
                (JobState::Running, last_lease, 0)
            );
            assert_eq!(
                store.read_space(&scope.space_id).await.unwrap().last_seq,
                cut
            );
        }
        let taken = claim(Duration::from_secs(30)).await;
        assert_eq!(taken.job.id, job.id);
        assert!(taken.job.lease > last_lease);
        store
            .heartbeat_archive_job(
                &make_budget(),
                &scope,
                &taken,
                Duration::from_secs(30),
                (2, Some(3)),
                ArchiveCommitAuthority::new(Box::new(LiveRegistration)),
            )
            .await
            .unwrap();
        store
            .fail_unadmitted_archive_job(&make_budget(), &scope, &taken, failure)
            .await
            .unwrap();
        let denied = store.get_job(ctx(), job.id.clone()).await.unwrap();
        assert_eq!(
            (denied.state, denied.completed_units, denied.total_units),
            (JobState::Failed, 2, Some(3))
        );
        assert!(denied.artifacts.is_empty() && denied.import_diagnostic.is_none());

        let healthy = enqueue().await;
        let taken = claim(Duration::from_secs(30)).await;
        assert_eq!(taken.job.id, healthy.id);
        if pg_clock.is_some() {
            let cut = store.read_space(&scope.space_id).await.unwrap().last_seq;
            let denied = store
                .complete_archive_job(
                    &make_budget(),
                    &scope,
                    &taken,
                    succeeded(),
                    ArchiveCommitAuthority::new(Box::new(PendingRevocation)),
                )
                .await;
            assert!(matches!(
                denied,
                Err(PortError::Domain(DomainError::AccessDenied))
            ));
            assert_eq!(
                store.read_space(&scope.space_id).await.unwrap().last_seq,
                cut
            );
            assert_eq!(
                store
                    .get_job(ctx(), healthy.id.clone())
                    .await
                    .unwrap()
                    .state,
                JobState::Running
            );
        }
        let completed = store
            .complete_archive_job(
                &make_budget(),
                &scope,
                &taken,
                succeeded(),
                ArchiveCommitAuthority::new(Box::new(LiveRegistration)),
            )
            .await
            .unwrap()
            .value;
        assert_eq!(completed.state, JobState::Succeeded);

        let pending = enqueue().await;
        let poll = async || {
            store
                .claim_next_archive_job(
                    &make_budget(),
                    &scope,
                    "poller",
                    Duration::from_secs(30),
                    ArchiveJobClass::Export,
                )
                .await
                .unwrap()
        };
        if let Some(conn) = &mut pg_clock {
            sqlx::query("BEGIN").execute(&mut *conn).await.unwrap();
            sqlx::query(sqlx::AssertSqlSafe(format!(
                "SELECT 1 FROM \"{schema}\".spaces WHERE space_id=$1 FOR UPDATE"
            )))
            .bind(scope.space_id.as_str())
            .fetch_one(&mut *conn)
            .await
            .unwrap();
            assert!(
                tokio::time::timeout(Duration::from_secs(2), poll())
                    .await
                    .expect("skip a locked parent Space")
                    .is_none()
            );
            sqlx::query("ROLLBACK").execute(conn).await.unwrap();
        }

        // Drop the first waiter after mailbox admission. A second poll must
        // not queue behind it, and releasing the writer must not grant either.
        let pause = store.acquire_writer_safe_point().await.unwrap();
        let mut first = Box::pin(poll());
        tokio::select! {
            _ = &mut first => panic!("a paused writer granted a lease"),
            result = tokio::time::timeout(
                Duration::from_secs(5), store.wait_for_writer_safe_point_block_for_test()
            ) => result.unwrap().unwrap(),
        }
        drop(first);
        assert!(
            tokio::time::timeout(Duration::from_secs(2), poll())
                .await
                .expect("an abandoned poll must not accumulate retries")
                .is_none()
        );
        drop(pause);
        let taken = store
            .claim_next_job(&make_budget(), &scope, "successor", Duration::from_secs(30))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(taken.job.id, pending.id);
        assert_eq!(taken.attempts, 1);
        runtime.shutdown().await.unwrap();
    }
    fixtures.drop_pg_schema(&schema).await;
}

#[tokio::test]
async fn archive_cleanup_continues_across_unreadable_registry_keys() {
    use notarium_canonical::{
        codec::encode_msgpack,
        peers::{archive_export::StoredExport, archive_import::ArchiveObject},
    };
    use sqlx::{AssertSqlSafe, Connection};

    let fixtures = StorageTestFixtures::load_required();
    let local = TempDataRoot::new("archive-cleanup-keys");
    let schema = fixtures.fresh_pg_schema();
    let installation = sample_installation_id(240);
    let sqlite = CanonicalConfig::local_default(installation.clone(), local.data_root());
    let pg = fixtures.open_pg_s3_config(installation, &schema).await;
    for (config, cloud) in [(sqlite, false), (pg, true)] {
        let (store, runtime) = CanonicalRuntime::open(config).await.unwrap();
        let (owner, scope) = archive_space(&store, 239).await;
        let job = store
            .create_archive_job(
                with_archive_credential(owner_ctx(&scope, owner.clone())),
                next_mutation(
                    &scope,
                    &owner,
                    ContentJobKind::ExportSpace { encrypted: false },
                ),
                Box::new(LiveRegistration),
            )
            .await
            .unwrap()
            .value;
        let namespace = ContentDigest::from_bytes([32; 32]);
        let id = |n| ArtifactId::from_bytes([n; 16]);

        // Damage the first and last row, the page boundary and a whole page.
        // PostgreSQL guarantees UTF-8 so use an invalid but readable ID there.
        macro_rules! seed {
            ($db:expr, $rows:expr) => {{
                let mut tx = $db.begin().await.unwrap();
                for (n, expires, created) in $rows {
                    let key = match n {
                        1 | 16..=32 | 35 if cloud => "'!' || $2",
                        18 => "CAST($2 AS BLOB)",
                        1 | 16 | 19..=32 | 35 => "CAST(X'FF' || $2 AS TEXT)",
                        _ => "$2",
                    };
                    let time = if !cloud && n == 17 { "$3 + 0.5" } else { "$3" };
                    let artifact = id(n);
                    let descriptor = StoredExport {
                        object: ArchiveObject {
                            installation: store.installation_id().clone(),
                            namespace,
                            scope: scope.clone(),
                            id: artifact.clone(),
                            kind: ArchiveObjectKind::Export,
                            digest: ContentDigest::from_bytes([n; 32]),
                            bytes: 1,
                            segments: Vec::new(),
                        },
                        chat_taint_mask: 0,
                    };
                    sqlx::query(AssertSqlSafe(format!(
                        "INSERT INTO archive_artifacts(space_id,artifact_id,expires_at_ms,object_namespace,
                              job_id,privacy_generation,object_msgpack)
                         VALUES($1,{key},{time},$4,$5,0,$6)"
                    )))
                    .bind(scope.space_id.as_str())
                    .bind(artifact.as_str())
                    .bind(expires)
                    .bind(namespace.as_bytes().as_slice())
                    .bind(job.id.as_str())
                    .bind(encode_msgpack(&descriptor).unwrap())
                    .execute(&mut *tx).await.unwrap();
                    sqlx::query(AssertSqlSafe(format!(
                        "INSERT INTO archive_uploads(space_id,artifact_id,created_at_ms,object_namespace,
                              history_incarnation,object_kind,object_bytes,state,source_deadline_ms,source_owner)
                         VALUES($1,{key},{time},$4,$5,'input',1,'pending',0,$6)"
                    )))
                    .bind(scope.space_id.as_str())
                    .bind(artifact.as_str())
                    .bind(created)
                    .bind(namespace.as_bytes().as_slice())
                    .bind(scope.incarnation.as_bytes().as_slice())
                    .bind(owner.as_str())
                    .execute(&mut *tx).await.unwrap();
                }
                tx.commit().await.unwrap();
            }};
        }
        let insert = async |rows: Vec<(u8, i64, i64)>| {
            if cloud {
                let mut db = fixtures.open_raw_pg().await;
                sqlx::query(AssertSqlSafe(format!("SET search_path TO \"{schema}\"")))
                    .execute(&mut db)
                    .await
                    .unwrap();
                seed!(db, rows);
            } else {
                let mut db = local.open_raw_sqlite().await;
                seed!(db, rows);
                assert_eq!(
                    sqlx::query_scalar::<_, String>("PRAGMA integrity_check")
                        .fetch_one(&mut db)
                        .await
                        .unwrap(),
                    "ok"
                );
            }
        };
        insert((1..=35).map(|n| (n, i64::from(n), i64::from(n))).collect()).await;

        // Append work between pages. Only the next pass should see it, even
        // when an upload shares the previous tail's millisecond. Eventually
        // the sweep should encounter all 19 damaged rows, and only those.
        for (mut append, pages) in [
            (Some(36), vec![(16, 2..16), (16, 0..0), (3, 33..35)]),
            (Some(37), vec![(16, 0..0), (4, 36..37)]),
            (None, vec![(16, 0..0), (4, 37..38)]),
            (None, vec![(16, 0..0), (3, 0..0)]),
        ] {
            let mut exports = None;
            let mut uploads = None;
            for (size, valid) in pages {
                let expected = valid.map(id).collect::<Vec<_>>();
                let expired = store
                    .expired_export_objects(&make_budget(), namespace, exports.as_ref())
                    .await
                    .unwrap();
                assert_eq!(expired.len(), size);
                let mut retired = Vec::new();
                for (cursor, descriptor) in expired {
                    assert!(exports.as_ref().is_none_or(|last| last < &cursor));
                    exports = Some(cursor);
                    if let Ok(descriptor) = descriptor {
                        store
                            .forget_expired_export(&make_budget(), &descriptor)
                            .await
                            .unwrap();
                        retired.push(descriptor.object.id);
                    }
                }
                assert_eq!(retired, expected);
                let page = store
                    .take_abandoned_archive_uploads(&make_budget(), namespace, uploads.as_ref())
                    .await
                    .unwrap();
                assert!(page.failure.is_some());
                assert_eq!(page.next.is_some(), size == 16);
                uploads = page.next;
                let mut retired = Vec::new();
                for upload in page.uploads {
                    retired.push(upload.id.clone());
                    store
                        .finish_archive_upload_cleanup(&make_budget(), upload)
                        .await
                        .unwrap();
                }
                assert_eq!(retired, expected);
                if let Some(n) = append.take() {
                    // Set expiry on the backend's clock after the first page.
                    tokio::time::sleep(Duration::from_millis(5)).await;
                    let expires = if cloud {
                        sqlx::query_scalar::<_, i64>(
                            "SELECT floor(extract(epoch from clock_timestamp())*1000)::bigint",
                        )
                        .fetch_one(&mut fixtures.open_raw_pg().await)
                        .await
                        .unwrap()
                    } else {
                        notarium_canonical::codec::now_unix_ms().unwrap()
                    };
                    insert(vec![(n, expires, 36)]).await;
                }
            }
            assert!(
                store
                    .expired_export_objects(&make_budget(), namespace, exports.as_ref())
                    .await
                    .unwrap()
                    .is_empty()
            );
        }
        runtime.shutdown().await.unwrap();
    }
    fixtures.drop_pg_schema(&schema).await;
}

#[tokio::test]
async fn pinned_import_heartbeat_preserves_monotonic_progress() {
    use notarium_canonical::peers::archive_import::{
        ArchiveObject, ImportParent, PinnedImportPlan, PlannedImportFolder,
    };

    let fixtures = StorageTestFixtures::load_required();
    let local = TempDataRoot::new("pinned-import-heartbeat");
    let schema = fixtures.fresh_pg_schema();
    let installation = sample_installation_id(241);
    let sqlite = CanonicalConfig::local_default(installation.clone(), local.data_root());
    let pg = fixtures
        .open_pg_s3_config(installation.clone(), &schema)
        .await;
    for (config, cloud) in [(sqlite, false), (pg, true)] {
        let (store, runtime) = CanonicalRuntime::open(config).await.unwrap();
        let (owner, scope) = archive_space(&store, 241).await;
        let root_folder = sample_folder_id(241);
        let ctx = || with_archive_credential(owner_ctx(&scope, owner.clone()));
        let namespace = ContentDigest::from_bytes([41; 32]);
        let source_id = ArtifactId::from_bytes([1; 16]);
        let source_digest = ContentDigest::from_bytes([2; 32]);
        let source_object = ArchiveObject {
            installation: installation.clone(),
            namespace,
            scope: scope.clone(),
            id: source_id.clone(),
            kind: ArchiveObjectKind::Source,
            digest: source_digest,
            bytes: 16,
            segments: Vec::new(),
        };
        store
            .reserve_archive_source_upload(&ctx(), source_id.clone(), 16, namespace)
            .await
            .unwrap();
        store
            .finish_archive_source_upload(&ctx(), source_object, Box::new(LiveRegistration))
            .await
            .unwrap();
        let job = store
            .create_archive_job(
                ctx(),
                next_mutation(
                    &scope,
                    &owner,
                    ContentJobKind::Import {
                        artifact: source_id.clone(),
                    },
                ),
                Box::new(LiveRegistration),
            )
            .await
            .unwrap()
            .value;
        let claim = store
            .claim_next_job(
                &make_budget(),
                &scope,
                "import-worker",
                Duration::from_secs(30),
            )
            .await
            .unwrap()
            .unwrap();
        assert_eq!(claim.job.id, job.id);

        // Even before the import plan is pinned, a heartbeat must renew the lease
        // without setting total_units or completed_units on an import job.
        store
            .heartbeat_job_lease(
                &make_budget(),
                &scope,
                &job.id,
                &claim.lease_owner,
                claim.job.lease,
                Duration::from_secs(30),
                1,
                Some(1),
            )
            .await
            .unwrap();
        let pre_plan = store.get_job(ctx(), job.id.clone()).await.unwrap();
        assert_eq!(pre_plan.completed_units, 0);
        assert_eq!(pre_plan.total_units, None);

        let plan_id = ArtifactId::from_bytes([3; 16]);
        let plan_digest = ContentDigest::from_bytes([4; 32]);
        let plan_object = ArchiveObject {
            installation: installation.clone(),
            namespace,
            scope: scope.clone(),
            id: plan_id.clone(),
            kind: ArchiveObjectKind::ImportPlan,
            digest: plan_digest,
            bytes: 32,
            segments: Vec::new(),
        };
        store
            .reserve_archive_upload(
                &ctx(),
                &claim,
                plan_id,
                ArchiveObjectKind::ImportPlan,
                32,
                namespace,
            )
            .await
            .unwrap();
        store
            .install_import_plan(
                &ctx(),
                &claim,
                PinnedImportPlan {
                    source: source_id,
                    source_digest,
                    object: plan_object,
                    entries: 10,
                },
                ArchiveCommitAuthority::new(Box::new(LiveRegistration)),
            )
            .await
            .unwrap();
        let folder = |ordinal, reuse| PlannedImportFolder {
            ordinal,
            parent: ImportParent {
                root: root_folder.clone(),
                ancestors: Vec::new(),
            },
            id: sample_folder_id(242),
            slug: "pinned-dir".into(),
            reuse,
        };
        let slow_folder = async |ordinal, reuse| {
            // Each wait fits the budget on its own. Reading the Space and
            // committing the ordinal must consume the same allowance.
            let mut reader = fixtures.open_raw_pg().await;
            sqlx::query("BEGIN").execute(&mut reader).await.unwrap();
            sqlx::query(sqlx::AssertSqlSafe(format!(
                "LOCK TABLE {schema}.spaces IN ACCESS EXCLUSIVE MODE"
            )))
            .execute(&mut reader)
            .await
            .unwrap();
            let entered = Arc::new(AtomicBool::new(false));
            let unlocked = Arc::new(std::sync::Mutex::new(None::<std::time::Instant>));
            let unlocked_writer = unlocked.clone();
            let mut short = ctx();
            // The read itself has a separate 240 ms snapshot ceiling.
            // 180 ms read wait + 600 ms revalidation = 780 ms > 700 ms budget,
            // while each phase alone fits with >= 100 ms headroom.
            short.budget.remaining = Duration::from_millis(700);
            let (result, ()) = tokio::join!(
                store.apply_import_folder(
                    &short,
                    &claim,
                    plan_digest,
                    folder(ordinal, reuse),
                    ArchiveCommitAuthority::new(Box::new(SlowRevalidation(entered.clone()))),
                ),
                async {
                    tokio::time::sleep(Duration::from_millis(180)).await;
                    *unlocked_writer.lock().unwrap() = Some(std::time::Instant::now());
                    sqlx::query("ROLLBACK").execute(&mut reader).await.unwrap();
                },
            );
            let since_unlock = unlocked.lock().unwrap().unwrap().elapsed();
            assert!(
                since_unlock < Duration::from_millis(700),
                "ordinal {ordinal}: elapsed after unlock ({since_unlock:?}) must stay below a fresh budget",
            );
            assert!(
                entered.load(Ordering::SeqCst),
                "ordinal {ordinal}: {result:?}"
            );
            if reuse {
                // A standalone mutation can still revoke commit permission.
                assert!(
                    matches!(result, Err(PortError::DeadlineExceeded(_))),
                    "{result:?}"
                );
            } else {
                // The batch actor owns creation after admission. The caller
                // times out, then observes the durable ordinal on a fresh read.
                assert!(
                    matches!(&result, Err(PortError::Internal(failure))
                    if failure.effect() == notarium_core::error::CommitEffect::Unknown),
                    "{result:?}"
                );
            }
        };
        if cloud {
            slow_folder(1, false).await;
            tokio::time::timeout(Duration::from_secs(5), async {
                while store
                    .get_job(ctx(), job.id.clone())
                    .await
                    .unwrap()
                    .completed_units
                    == 0
                {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .unwrap();
            slow_folder(2, true).await;
        } else {
            store
                .apply_import_folder(
                    &ctx(),
                    &claim,
                    plan_digest,
                    folder(1, false),
                    ArchiveCommitAuthority::new(Box::new(LiveRegistration)),
                )
                .await
                .unwrap();
        }

        let before = store.get_job(ctx(), job.id.clone()).await.unwrap();
        assert_eq!(before.completed_units, 1);
        assert_eq!(before.total_units, Some(10));

        // Both a stale rollback heartbeat (0/999) and a higher-progress heartbeat
        // (2/999) must renew the lease without overwriting durable progress (1/10).
        for (completed, total) in [(0_u64, Some(999_u64)), (2_u64, Some(999_u64))] {
            store
                .heartbeat_job_lease(
                    &make_budget(),
                    &scope,
                    &job.id,
                    &claim.lease_owner,
                    claim.job.lease,
                    Duration::from_secs(30),
                    completed,
                    total,
                )
                .await
                .unwrap();
            let after = store.get_job(ctx(), job.id.clone()).await.unwrap();
            assert_eq!(after.completed_units, 1);
            assert_eq!(after.total_units, Some(10));
        }

        // Commit-time archive import paths (`apply_import_folder` and
        // `apply_import_notes`) must enforce visibility on colliding notes:
        // a Space-wide DirectHuman without Profile read access must observe
        // `ResourceNotFound` (never `PathConflict`) while a full owner observes
        // `PathConflict`.
        {
            use notarium_canonical::peers::archive_import::PlannedImportNote;
            use notarium_core::{
                auth::{EngineAuthContext, VerifiedHuman},
                classes::DocClass,
                ports::{CreateNote, NoteWritePort},
            };

            store
                .create_note(
                    ctx(),
                    next_mutation(
                        &scope,
                        &owner,
                        CreateNote {
                            folder_page: false,
                            note: sample_note_id(244),
                            parent: None,
                            slug: "hidden-import-profile".into(),
                            class: DocClass::Profile,
                            carrier: "# Hidden Profile\n".into(),
                        },
                    ),
                )
                .await
                .unwrap();

            let mut no_profile_grants = ctx().auth().spaces().clone();
            let g = no_profile_grants.get_mut(&scope.space_id).unwrap();
            g.read_classes.remove(&DocClass::Profile);
            g.write_classes.remove(&DocClass::Profile);
            let no_profile_ctx = SpaceContext::new(
                EngineAuthContext::for_human(VerifiedHuman::attest(
                    owner.clone(),
                    GrantId::from_bytes([244; 16]),
                    no_profile_grants,
                    false,
                )),
                scope.clone(),
                make_budget(),
            )
            .unwrap();

            let hidden_folder = PlannedImportFolder {
                ordinal: 2,
                parent: ImportParent {
                    root: root_folder.clone(),
                    ancestors: Vec::new(),
                },
                id: sample_folder_id(245),
                slug: "hidden-import-profile.md".into(),
                reuse: false,
            };
            let folder_err = store
                .apply_import_folder(
                    &no_profile_ctx,
                    &claim,
                    plan_digest,
                    hidden_folder.clone(),
                    ArchiveCommitAuthority::new(Box::new(LiveRegistration)),
                )
                .await
                .unwrap_err();
            assert_eq!(
                folder_err,
                PortError::Domain(DomainError::ResourceNotFound),
                "apply_import_folder must fail closed with ResourceNotFound on hidden Profile note"
            );
            let owner_folder_err = store
                .apply_import_folder(
                    &ctx(),
                    &claim,
                    plan_digest,
                    hidden_folder,
                    ArchiveCommitAuthority::new(Box::new(LiveRegistration)),
                )
                .await
                .unwrap_err();
            assert!(
                matches!(
                    owner_folder_err,
                    PortError::Domain(DomainError::PathConflict { .. })
                ),
                "owner apply_import_folder must still observe PathConflict: {owner_folder_err:?}"
            );

            let make_note = || PlannedImportNote {
                ordinal: 2,
                parent: ImportParent {
                    root: root_folder.clone(),
                    ancestors: Vec::new(),
                },
                note: CreateNote {
                    folder_page: false,
                    note: sample_note_id(246),
                    parent: Some(root_folder.clone()),
                    slug: "hidden-import-profile".into(),
                    class: DocClass::UserDoc,
                    carrier: "# Colliding Import Note\n".into(),
                },
            };
            let blocking = Arc::new(tokio::sync::Semaphore::new(2));
            let note_outcomes = store
                .apply_import_notes(
                    no_profile_ctx,
                    &claim,
                    plan_digest,
                    vec![make_note()],
                    ArchiveCommitAuthority::new(Box::new(LiveRegistration)),
                    blocking.clone(),
                )
                .await
                .unwrap();
            assert_eq!(
                note_outcomes,
                vec![Err(PortError::Domain(DomainError::ResourceNotFound))],
                "apply_import_notes must fail closed with ResourceNotFound on hidden Profile note"
            );
            let owner_note_outcomes = store
                .apply_import_notes(
                    ctx(),
                    &claim,
                    plan_digest,
                    vec![make_note()],
                    ArchiveCommitAuthority::new(Box::new(LiveRegistration)),
                    blocking,
                )
                .await
                .unwrap();
            assert!(
                matches!(
                    owner_note_outcomes.as_slice(),
                    [Err(PortError::Domain(DomainError::PathConflict { .. }))]
                ),
                "owner apply_import_notes must still observe PathConflict: {owner_note_outcomes:?}"
            );
        }

        runtime.shutdown().await.unwrap();
    }
    fixtures.drop_pg_schema(&schema).await;
}
