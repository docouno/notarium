use std::{
    process::{Child, Command, Stdio},
    sync::{
        Arc, OnceLock,
        atomic::{AtomicUsize, Ordering},
    },
};

use notarium_canonical::{
    blobs::{
        S3_MAX_RAW_CHUNK_BYTES,
        s3::{ReqwestS3Transport, S3RawRequest, S3RawResponse, S3Transport, admin_ensure_bucket},
    },
    build_pg_connect_options,
    writer::ArchiveAckGate,
};
use notarium_control::{
    service::{AuthenticationMode, ControlConfig, ControlService, SystemClock},
    store::PostgresConfig,
};
use notarium_jobs::{ArchiveJobs, ArchiveStorage, ImportLimits, JobWorkerConfig};
use serde::{Deserialize, Serialize};
use sqlx::{Connection, PgConnection, Postgres, QueryBuilder};

use super::*;

#[derive(Clone, Default)]
struct Registry {
    deadline_on_check: Arc<AtomicUsize>,
}

impl RevocationLease for Registry {
    fn check(&self) -> Result<(), notarium_core::error::PortError> {
        if self
            .deadline_on_check
            .try_update(Ordering::AcqRel, Ordering::Acquire, |n| n.checked_sub(1))
            == Ok(1)
        {
            return Err(codec::deadline_not_committed(
                "archive_test",
                "authority check",
            ));
        }
        Ok(())
    }
}

impl SessionRevocationPort for Registry {
    fn register(
        &self,
        _: MaintenanceContext,
        _: Vec<VersionedSelector>,
        _: Cancellation,
    ) -> PortFuture<'_, Box<dyn RevocationLease>> {
        Box::pin(async move { Ok(Box::new(self.clone()) as Box<dyn RevocationLease>) })
    }
    fn is_active(&self, _: &RevocationSelector) -> bool {
        false
    }

    fn subscribe(&self, _: Arc<dyn RevocationSubscriber>) {}

    fn revoke(
        &self,
        _: MaintenanceContext,
        _: RevocationSelector,
        _: AuthorityVersion,
        _: RevocationReason,
    ) -> PortFuture<'_, ()> {
        Box::pin(async { Ok(()) })
    }
}

async fn control_service(
    store: &CanonicalStore,
    db: ControlStore,
    owner: PrincipalId,
    registry: Registry,
) -> Arc<ControlService> {
    Arc::new(
        ControlService::open(
            db,
            Arc::new(store.clone()),
            Arc::new(registry),
            Arc::new(SystemClock),
            ControlConfig {
                authentication: AuthenticationMode::TrustedNone { owner },
                resource_uri: "https://notarium.example/".into(),
                max_auth_spaces: 10,
                schedule_limits: notarium_core::ports::control::RunLimits::HARD_CEILING,
            },
            budget(),
        )
        .await
        .unwrap(),
    )
}

#[derive(Clone, Serialize, Deserialize)]
struct Worker {
    root: PathBuf,
    database: String,
    bucket: String,
    installation: InstallationId,
    owner: PrincipalId,
    space: SpaceId,
    epoch: u64,
    pause_ack: bool,
}

struct WorkerProcess(Child);
impl WorkerProcess {
    fn start(config: &Worker) -> Self {
        let child = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "cloud_takeover::worker_child", "--nocapture"])
            .env(
                "NOTARIUM_CLOUD_ARCHIVE_WORKER",
                serde_json::to_string(config).unwrap(),
            )
            .stdin(Stdio::null())
            .spawn()
            .unwrap();
        Self(child)
    }
    fn kill(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}
impl Drop for WorkerProcess {
    fn drop(&mut self) {
        self.kill();
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn worker_child() {
    let Ok(config) = std::env::var("NOTARIUM_CLOUD_ARCHIVE_WORKER") else {
        return;
    };
    let config: Worker = serde_json::from_str(&config).unwrap();
    let root = DataRoot::new(config.root);
    fs::create_dir(root.root()).unwrap();
    let fixture = StorageFixture::load();
    let mut database = fixture.database();
    database.database = config.database;
    let sql = notarium_canonical::build_pg_connect_options(&database);
    let (canonical, _runtime) = CanonicalRuntime::open(cloud_config(
        config.installation.clone(),
        database,
        fixture.s3("source-content", config.bucket.clone()),
    ))
    .await
    .unwrap();
    let scope = canonical.read_space(&config.space).await.unwrap().scope;
    canonical
        .advance_space_lease(
            &authority(ServicePurpose::Revocation),
            &scope,
            LeaseEpoch::new(config.epoch).unwrap(),
        )
        .await
        .unwrap();
    let db = ControlStore::postgres(PostgresConfig::from_connect_options(sql))
        .await
        .unwrap();
    let control = control_service(&canonical, db, config.owner, Registry::default()).await;
    let storage = ArchiveStorage::cloud(
        &root,
        config.installation,
        fixture.s3("archive-operations", config.bucket),
    )
    .await
    .unwrap();
    if config.pause_ack {
        let gate = Arc::new(ArchiveAckGate::new(200));
        *canonical.writer_faults().unwrap().archive_ack.lock().await = Some(gate.clone());
        let witness = root.root().join("durable-before-ack");
        tokio::spawn(async move {
            gate.wait_until_durable().await;
            fs::write(witness, b"durable").unwrap();
        });
    }
    Arc::new(ArchiveJobs::new(canonical, control, storage, ImportLimits::default()).unwrap())
        .runner(JobWorkerConfig {
            exports: usize::from(!config.pause_ack),
            idle_poll: Duration::from_millis(25),
            ..Default::default()
        })
        .unwrap()
        .run(Cancellation::default())
        .await
        .unwrap();
}

async fn enqueue_import(jobs: &ArchiveJobs, ctx: &SpaceContext, zip: &[u8]) -> ContentJob {
    let artifact = jobs.stage_import(ctx.clone(), zip).await.unwrap();
    jobs.enqueue(
        ctx.clone(),
        Mutation {
            identity: CommandIdentity {
                scope: ctx.scope().clone(),
                actor: ctx.auth().principal().clone(),
                key: CommandKey::from_bytes(codec::ordered_id_16().unwrap()),
                hash: ContentDigest::from_bytes([0; 32]),
            },
            preconditions: Preconditions::default(),
            input: ContentJobKind::Import { artifact },
        },
    )
    .await
    .unwrap()
    .value
}

fn deadline_zip(count: u8) -> Vec<u8> {
    let mut zip = zip::ZipWriter::new(Cursor::new(Vec::new()));
    for index in 0..count {
        zip.start_file(
            format!("slow-{index}.md"),
            zip::write::SimpleFileOptions::default(),
        )
        .unwrap();
        writeln!(zip, "# Slow {index}\n").unwrap();
        for line in 0..18 {
            writeln!(zip, "{}", blake3::hash(&[index, line])).unwrap();
        }
    }
    zip.finish().unwrap().into_inner()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn local_deadline_resumes_after_the_last_durable_writer_group() {
    check_local_writer_retry(false).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn local_reclaim_halves_the_group_after_a_lost_commit_reply() {
    check_local_writer_retry(true).await;
}

async fn check_local_writer_retry(lose_reply: bool) {
    let scratch = Scratch::new();
    let root = DataRoot::new(scratch.0.clone());
    fs::create_dir_all(root.root().join("v1")).unwrap();
    let installation = InstallationId::from_bytes([32; 16]);
    let db = ControlStore::sqlite(&root).await.unwrap();
    rusqlite::Connection::open(root.control()).unwrap().execute(
        "INSERT INTO v1_storage_epoch(singleton,epoch_version,state,installation_id) VALUES(1,1,'ready',?1)",
        [installation.as_str()],
    ).unwrap();
    let mut config = CanonicalConfig::local_default(installation.clone(), root.clone());
    if !lose_reply {
        // Force multiple physical commits within the worker's four-note group.
        config.writer.max_staged_bytes = 1024;
    }
    let (canonical, runtime) = CanonicalRuntime::open(config).await.unwrap();
    let registry = Registry::default();
    let control = control_service(
        &canonical,
        db.clone(),
        PrincipalId::from_bytes([90; 16]),
        registry.clone(),
    )
    .await;
    let ctx = worker_context(&canonical, &control, &installation).await;
    let storage = ArchiveStorage::local(&root, installation).unwrap();
    let jobs = Arc::new(
        ArchiveJobs::new(canonical.clone(), control, storage, ImportLimits::default()).unwrap(),
    );
    let entries = if lose_reply { 8 } else { 4 };
    let job = enqueue_import(&jobs, &ctx, &deadline_zip(entries)).await;
    let observer = rusqlite::Connection::open(root.canonical()).unwrap();
    let gate = Arc::new(ArchiveAckGate::new(1));
    let faults = canonical.writer_faults().unwrap();
    *faults.archive_ack.lock().await = Some(gate.clone());
    let stop = Cancellation::default();
    let mut worker = JobWorkerConfig {
        exports: 0,
        ..Default::default()
    };
    if lose_reply {
        worker.lease = Duration::from_secs(2);
        worker.heartbeat = Duration::from_millis(500);
    }
    let running = tokio::spawn(jobs.runner(worker).unwrap().run(stop.clone()));
    let first = tokio::time::timeout(Duration::from_secs(10), gate.wait_until_durable()).await;
    let progress = || {
        observer.query_row(
            "SELECT completed_units FROM content_jobs WHERE job_id=?1",
            [job.id.as_str()],
            |row| row.get::<_, i64>(0),
        )
    };
    let prefix = progress();
    if lose_reply {
        let next = Arc::new(ArchiveAckGate::new(1));
        *faults.archive_ack.lock().await = Some(next.clone());
        faults
            .drop_commit_response_once
            .store(true, Ordering::SeqCst);
        gate.resume();
        let resumed =
            tokio::time::timeout(Duration::from_secs(10), next.wait_until_durable()).await;
        let after = progress();
        next.resume();
        resumed.expect("another claim must resume the pinned plan");
        assert_eq!(
            after.unwrap(),
            6,
            "the new claim must commit only two notes"
        );
    } else {
        // Allow the next item's check, then fail its pre-commit check. The failed
        // call returns no outcomes, including the first committed item's ordinal.
        registry.deadline_on_check.store(2, Ordering::Release);
        gate.resume();
    }
    let done = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let current = canonical
                .get_job(ctx.clone(), job.id.clone())
                .await
                .unwrap();
            if !matches!(current.state, JobState::Queued | JobState::Running) {
                break current;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await;
    stop.cancel();
    running.await.unwrap().unwrap();
    first.expect("the first physical group must commit");
    assert_eq!(prefix.unwrap(), if lose_reply { 4 } else { 1 });
    assert_eq!(registry.deadline_on_check.load(Ordering::Acquire), 0);
    let done = done.expect("the worker must finish the pinned plan");
    assert_eq!(
        (done.state, done.completed_units),
        (JobState::Succeeded, u64::from(entries))
    );
    assert_eq!(
        done.lease.get(),
        job.lease.get() + 2 + u64::from(lose_reply)
    );
    let notes: i64 = observer
        .query_row(
            "SELECT count(*) FROM note_heads WHERE slug LIKE 'slow-%'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(notes, i64::from(entries));
    db.close().await;
    runtime.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn cloud_reclaims_an_import_after_writer_timeout_and_lost_commit_reply() {
    // Keep CAS requests at normal speed. The writer delay belongs in SQL.
    with_slow_cas(http::Method::OPTIONS, check_writer_reclaim).await;
}

async fn check_writer_reclaim(
    canonical: &CanonicalStore,
    jobs: &Arc<ArchiveJobs>,
    ctx: &SpaceContext,
    db: &mut PgConnection,
    _: &SlowCas,
) {
    // The seventeenth insert holds the admitted transaction past both the
    // command deadline and lease expiry. Only the sequence survives rollback.
    sqlx::raw_sql(
        "CREATE SEQUENCE public.delayed_groups;
         CREATE TABLE public.writer_groups (id xid8 PRIMARY KEY, items integer);
         CREATE FUNCTION public.delay_writer() RETURNS trigger LANGUAGE plpgsql AS $$
             DECLARE n integer;
             BEGIN
                 INSERT INTO public.writer_groups AS g VALUES (pg_current_xact_id(), 1)
                 ON CONFLICT (id) DO UPDATE SET items=g.items+1 RETURNING items INTO n;
                 IF n=17 THEN
                     PERFORM nextval('public.delayed_groups');
                     PERFORM pg_sleep(5);
                 END IF;
                 RETURN NEW;
             END; $$;
         CREATE TRIGGER slow_writer BEFORE INSERT ON v1_canonical.note_heads
             FOR EACH ROW EXECUTE FUNCTION public.delay_writer();",
    )
    .execute(&mut *db)
    .await
    .unwrap();
    let job = enqueue_import(jobs, ctx, &deadline_zip(32)).await;
    let faults = canonical.writer_faults().unwrap();
    let gate = Arc::new(ArchiveAckGate::new(1));
    *faults.archive_ack.lock().await = Some(gate.clone());
    let stop = Cancellation::default();
    let running = tokio::spawn(
        jobs.runner(JobWorkerConfig {
            exports: 0,
            lease: Duration::from_secs(4),
            heartbeat: Duration::from_secs(1),
            ..Default::default()
        })
        .unwrap()
        .run(stop.clone()),
    );
    let space = &ctx.scope().space_id;
    let ids = async |db: &mut PgConnection| -> Vec<String> {
        sqlx::query_scalar(
            "SELECT note_id FROM v1_canonical.note_heads
             WHERE space_id=$1 AND slug LIKE 'slow-%' ORDER BY created_seq",
        )
        .bind(space.as_str())
        .fetch_all(db)
        .await
        .unwrap()
    };
    let committed = tokio::time::timeout(Duration::from_secs(20), gate.wait_until_durable()).await;
    let prefix = ids(db).await;
    // Lose the reply to a successful smaller transaction too. The next
    // claimant must retain its IDs and start at the following ordinal.
    faults
        .drop_commit_response_once
        .store(true, Ordering::SeqCst);
    gate.resume();
    let done = tokio::time::timeout(
        Duration::from_secs(15),
        wait_for(db, space, &job.id, 32, true),
    )
    .await;
    stop.cancel();
    running.await.unwrap().unwrap();
    committed.expect("a smaller group must commit after rollback");
    assert_eq!(prefix.len(), 16);
    assert_eq!(done.unwrap(), ("succeeded".into(), 32));
    let counts: (i32, i64, Vec<i32>) = sqlx::query_as(
        "SELECT attempts,
                (SELECT last_value FROM public.delayed_groups WHERE is_called),
                ARRAY(SELECT items FROM public.writer_groups ORDER BY id)
         FROM v1_canonical.content_jobs WHERE space_id=$1 AND job_id=$2",
    )
    .bind(space.as_str())
    .bind(job.id.as_str())
    .fetch_one(&mut *db)
    .await
    .unwrap();
    assert_eq!(counts, (3, 1, vec![16, 8, 8]));
    let all = ids(db).await;
    assert_eq!(all.len(), 32);
    assert_eq!(&all[..16], prefix.as_slice());
    let changes: Vec<String> = sqlx::query_scalar(
        "SELECT entity_id FROM v1_canonical.change_log
         WHERE space_id=$1 AND entity_type='note' ORDER BY space_seq",
    )
    .bind(space.as_str())
    .fetch_all(db)
    .await
    .unwrap();
    assert_eq!(changes, all);
}

async fn check_slow_staging(jobs: &Arc<ArchiveJobs>, ctx: &SpaceContext, db: &mut PgConnection) {
    // Each staging registration holds FOR UPDATE on the Space for longer than
    // a heartbeat interval. The 32 registrations exceed one command budget.
    sqlx::raw_sql(
        "CREATE SEQUENCE public.staging_calls;
         CREATE FUNCTION public.delay_staging() RETURNS trigger LANGUAGE plpgsql AS $$
             BEGIN
                 PERFORM nextval('public.staging_calls');
                 PERFORM pg_sleep(0.1);
                 RETURN NEW;
             END; $$;
         CREATE TRIGGER slow_staging BEFORE INSERT ON v1_canonical.blob_publications
             FOR EACH ROW WHEN (NEW.state='staging') EXECUTE FUNCTION public.delay_staging();",
    )
    .execute(&mut *db)
    .await
    .unwrap();
    let job = enqueue_import(jobs, ctx, &deadline_zip(32)).await;
    let space = &ctx.scope().space_id;
    let stop = Cancellation::default();
    let running = tokio::spawn(
        jobs.runner(JobWorkerConfig {
            exports: 0,
            lease: Duration::from_secs(3),
            heartbeat: Duration::from_millis(40),
            ..Default::default()
        })
        .unwrap()
        .run(stop.clone()),
    );
    let done = tokio::time::timeout(
        Duration::from_secs(30),
        wait_for(db, space, &job.id, 32, true),
    )
    .await;
    stop.cancel();
    running.await.unwrap().unwrap();
    let calls: i64 = sqlx::query_scalar("SELECT last_value FROM public.staging_calls")
        .fetch_one(&mut *db)
        .await
        .unwrap();
    sqlx::raw_sql(
        "DROP TRIGGER slow_staging ON v1_canonical.blob_publications;
         DROP FUNCTION public.delay_staging();
         DROP SEQUENCE public.staging_calls;",
    )
    .execute(&mut *db)
    .await
    .unwrap();
    assert_eq!(
        done.expect("staging and renewal must both make progress"),
        ("succeeded".into(), 32)
    );
    assert!(calls > 32, "the first group must exhaust its deadline");
    let counts: (i64, i64) = sqlx::query_as(
        "SELECT attempts::bigint,
            (SELECT count(*) FROM v1_canonical.note_heads WHERE space_id=$1 AND slug LIKE 'slow-%')
         FROM v1_canonical.content_jobs WHERE space_id=$1 AND job_id=$2",
    )
    .bind(space.as_str())
    .bind(job.id.as_str())
    .fetch_one(db)
    .await
    .unwrap();
    assert_eq!(counts, (1, 32), "one lease must cover the entire import");
}

async fn check_busy_space(
    canonical: &CanonicalStore,
    jobs: &Arc<ArchiveJobs>,
    ctx: &SpaceContext,
    db: &mut PgConnection,
) {
    let owner = ctx.auth().principal();
    let blocked = canonical
        .create_space(CreateSpaceSpec {
            space_id: SpaceId::from_bytes([0; 16]),
            incarnation: HistoryIncarnation::from_bytes([91; 16]),
            root_folder_id: FolderId::from_bytes([91; 16]),
            slug: "busy-export".into(),
            kind: SpaceKind::Shared,
            owner: owner.clone(),
            active_epoch: LeaseEpoch::ZERO,
            initial_last_seq: SpaceSeq::ZERO,
            created_at: None,
        })
        .await
        .unwrap()
        .scope;
    assert!(blocked.space_id < ctx.scope().space_id);
    let identity = |scope: &HistoryScope| CommandIdentity {
        scope: scope.clone(),
        actor: owner.clone(),
        key: CommandKey::from_bytes(codec::ordered_id_16().unwrap()),
        hash: ContentDigest::from_bytes([0; 32]),
    };
    let export = |scope: &HistoryScope| Mutation {
        identity: identity(scope),
        preconditions: Preconditions::default(),
        input: ContentJobKind::ExportSpace { encrypted: false },
    };
    let a = canonical
        .create_archive_job(
            archive_auth(&blocked, owner),
            export(&blocked),
            Box::new(TestArchiveLease),
        )
        .await
        .unwrap()
        .value;
    let faults = canonical.writer_faults().unwrap();
    for sql_lock in [true, false] {
        let b = jobs
            .enqueue(ctx.clone(), export(ctx.scope()))
            .await
            .unwrap()
            .value;
        let mut tx = db.begin().await.unwrap();
        if sql_lock {
            sqlx::query("SELECT 1 FROM v1_canonical.spaces WHERE space_id=$1 FOR UPDATE")
                .bind(blocked.space_id.as_str())
                .fetch_one(&mut *tx)
                .await
                .unwrap();
        } else {
            // Exceed the claim budget even after acquiring the Space lock.
            faults
                .pre_commit_space_delays
                .lock()
                .await
                .insert(blocked.space_id.clone(), Duration::from_secs(4));
        }
        let stop = Cancellation::default();
        let running = tokio::spawn(
            jobs.runner(JobWorkerConfig {
                imports: 0,
                exports: 1,
                idle_poll: Duration::from_secs(60),
                ..Default::default()
            })
            .unwrap()
            .run(stop.clone()),
        );
        let result = tokio::time::timeout(
            Duration::from_secs(15),
            wait_for(&mut tx, &ctx.scope().space_id, &b.id, 0, true),
        )
        .await;
        stop.cancel();
        running.await.unwrap().unwrap();
        tx.rollback().await.unwrap();
        faults
            .pre_commit_space_delays
            .lock()
            .await
            .remove(&blocked.space_id);
        assert_eq!(
            result.expect("the next Space must run before idle").0,
            "succeeded"
        );
    }
    // A sequenced write on A also waits for any admitted claim to settle.
    canonical
        .cancel_job(
            auth(&blocked, owner),
            Mutation {
                identity: identity(&blocked),
                preconditions: Preconditions::default(),
                input: CancelJob {
                    job: a.id,
                    expected_lease: a.lease,
                },
            },
        )
        .await
        .expect("no late claim changed the blocked job");
}

async fn worker_context(
    canonical: &CanonicalStore,
    control: &ControlService,
    installation: &InstallationId,
) -> SpaceContext {
    let account = control
        .bootstrap(
            EmptyRootAuthorization::from_classification(
                installation.clone(),
                EpochClassification {
                    state: StorageEpochState::EmptyRoot,
                    reason: EpochReason::ConfirmedEmpty,
                },
            )
            .unwrap(),
            budget(),
            BootstrapAccount {
                username: "archive-runner".into(),
                email: None,
                display_name: "Archive worker".into(),
                password: None,
            },
        )
        .await
        .unwrap()
        .account;
    let space = account.personal_space.unwrap();
    let scope = canonical.read_space(&space).await.unwrap().scope;
    let auth = control
        .trusted_none(PerimeterAttestation::attest_checked(), budget())
        .await
        .unwrap();
    SpaceContext::new(auth, scope, budget()).unwrap()
}

#[derive(Debug)]
struct SlowCas {
    origin: ReqwestS3Transport,
    method: http::Method,
    requests: AtomicUsize,
    slow_bucket_check: OnceLock<tokio::sync::Notify>,
}

impl S3Transport for SlowCas {
    fn send(&self, request: S3RawRequest) -> PortFuture<'_, S3RawResponse> {
        Box::pin(async move {
            if request.method == http::Method::GET
                && request.key.is_none()
                && request.query.iter().any(|(key, _)| key == "versioning")
                && let Some(started) = self.slow_bucket_check.get()
            {
                self.requests.fetch_add(1, Ordering::Relaxed);
                started.notify_one();
                // Longer than a worker command, shorter than the CAS request timeout.
                tokio::time::sleep(Duration::from_millis(3200)).await;
            } else if request.method == self.method
                && request.key.as_ref().is_some_and(|k| k.contains("/cas-v1/"))
            {
                self.requests.fetch_add(1, Ordering::Relaxed);
                // Stand in for a cold connection's DNS task. By the second
                // GET the ZIP writer has drained the first part and holds
                // the worker's only archive permit.
                tokio::task::spawn_blocking(|| ()).await.unwrap();
                tokio::time::sleep(Duration::from_millis(1600)).await;
            }
            self.origin.send(request).await
        })
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn slow_multipart_export_renews_a_single_lease_with_one_blocking_slot() {
    with_slow_cas(http::Method::GET, slow_multipart_transfer).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn slow_multipart_import_renews_a_single_lease_with_one_blocking_slot() {
    with_slow_cas(http::Method::PUT, slow_multipart_transfer).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn gc_quarantines_after_a_slow_bucket_check_and_respects_caller_deadlines() {
    with_slow_cas(http::Method::GET, slow_gc_probe).await;
}

async fn with_slow_cas(
    method: http::Method,
    exercise: impl AsyncFnOnce(
        &CanonicalStore,
        &Arc<ArchiveJobs>,
        &SpaceContext,
        &mut PgConnection,
        &SlowCas,
    ),
) {
    let fixture = StorageFixture::load();
    let mut pg = fixture.database();
    let mut admin = PgConnection::connect_with(&build_pg_connect_options(&pg))
        .await
        .unwrap();
    pg.database = codec::new_prefixed_hex_id("jobs_transfer_").unwrap();
    QueryBuilder::<Postgres>::new("CREATE DATABASE ")
        .push(&pg.database)
        .build()
        .execute(&mut admin)
        .await
        .unwrap();
    let options = build_pg_connect_options(&pg);
    let db = ControlStore::postgres(PostgresConfig::from_connect_options(options.clone()))
        .await
        .unwrap();
    let mut sql = PgConnection::connect_with(&options).await.unwrap();
    let installation = InstallationId::from_bytes([32; 16]);
    sqlx::query("INSERT INTO v1_control.v1_storage_epoch(singleton,epoch_version,state,installation_id) VALUES(1,1,'ready',$1)")
        .bind(installation.as_str())
        .execute(&mut sql)
        .await
        .unwrap();
    let bucket = codec::new_prefixed_hex_id("jobs-transfer-").unwrap();
    let content = fixture.s3("content", bucket.clone());
    admin_ensure_bucket(&content, Some("Enabled"))
        .await
        .unwrap();
    let transport = Arc::new(SlowCas {
        origin: ReqwestS3Transport::new(&content).unwrap(),
        method,
        requests: AtomicUsize::new(0),
        slow_bucket_check: OnceLock::new(),
    });
    let (canonical, runtime) = CanonicalRuntime::open_with_s3_transport(
        cloud_config(installation.clone(), pg.clone(), content),
        Some(transport.clone()),
    )
    .await
    .unwrap();
    let owner = PrincipalId::from_bytes([90; 16]);
    let control = control_service(&canonical, db.clone(), owner, Registry::default()).await;
    let ctx = worker_context(&canonical, &control, &installation).await;
    let scratch = Scratch::new();
    let root = DataRoot::new(scratch.0.clone());
    let storage = ArchiveStorage::cloud(&root, installation, fixture.s3("archive", bucket))
        .await
        .unwrap();
    let jobs = Arc::new(
        ArchiveJobs::new(canonical.clone(), control, storage, ImportLimits::default()).unwrap(),
    );
    exercise(&canonical, &jobs, &ctx, &mut sql, &transport).await;
    sql.close().await.unwrap();
    db.close().await;
    runtime.shutdown().await.unwrap();
    QueryBuilder::<Postgres>::new("DROP DATABASE ")
        .push(&pg.database)
        .build()
        .execute(&mut admin)
        .await
        .unwrap();
}

async fn gc_candidate(canonical: &CanonicalStore) -> (HistoryScope, LeaseEpoch, ContentDigest) {
    use notarium_canonical::blobs::{BlobOwnerKind, BlobReferenceClaim};

    let epoch = LeaseEpoch::new(1).unwrap();
    let scope = canonical
        .create_space(CreateSpaceSpec {
            space_id: SpaceId::from_bytes([61; 16]),
            incarnation: HistoryIncarnation::from_bytes([61; 16]),
            root_folder_id: FolderId::from_bytes([61; 16]),
            slug: "gc-page".into(),
            kind: SpaceKind::Shared,
            owner: PrincipalId::from_bytes([90; 16]),
            active_epoch: epoch,
            initial_last_seq: SpaceSeq::ZERO,
            created_at: None,
        })
        .await
        .unwrap()
        .scope;
    let owner = NoteId::from_bytes([61; 16]);
    let prepared = canonical.prepare_blob(b"gc candidate").unwrap();
    let ticket = canonical
        .stage_blob(&scope, epoch, &prepared)
        .await
        .unwrap();
    let claim = BlobReferenceClaim {
        owner_kind: BlobOwnerKind::NoteRevision,
        owner_id: owner.to_string(),
        owner_rev_id: "rev".into(),
        resource_key: "carrier".into(),
        ticket,
    };
    canonical
        .commit_blob_reference_claim(&scope, epoch, claim, None, None)
        .await
        .unwrap();
    canonical
        .release_blob_owner_references(&scope, epoch, BlobOwnerKind::NoteRevision, owner.as_str())
        .await
        .unwrap();
    (scope, epoch, prepared.digest())
}

#[tokio::test]
async fn local_archive_gc_keeps_the_sql_page_deadline() {
    let scratch = Scratch::new();
    let root = DataRoot::new(scratch.0.clone());
    let config = CanonicalConfig::local_default(InstallationId::from_bytes([32; 16]), root);
    let (canonical, runtime) = CanonicalRuntime::open(config).await.unwrap();
    let (scope, epoch, _) = gc_candidate(&canonical).await;
    let expired = CallBudget {
        remaining: Duration::ZERO,
        ..budget()
    };
    assert!(matches!(
        canonical.sweep_blob_gc(&expired, &scope, epoch, None).await,
        Err(notarium_core::error::PortError::DeadlineExceeded(_))
    ));
    let page = canonical
        .sweep_blob_gc(&budget(), &scope, epoch, None)
        .await
        .unwrap();
    assert_eq!(page.quarantined, 1);
    runtime.shutdown().await.unwrap();
}

async fn slow_gc_probe(
    canonical: &CanonicalStore,
    jobs: &Arc<ArchiveJobs>,
    _: &SpaceContext,
    sql: &mut PgConnection,
    transport: &SlowCas,
) {
    use notarium_core::error::PortError;

    let (scope, epoch, digest) = gc_candidate(canonical).await;
    transport.requests.store(0, Ordering::Relaxed);
    let started = transport
        .slow_bucket_check
        .get_or_init(tokio::sync::Notify::new);
    let stop = Cancellation::default();
    let (result, ()) = tokio::time::timeout(Duration::from_secs(2), async {
        tokio::join!(jobs.sweep_maintenance(&stop), async {
            started.notified().await;
            stop.cancel();
        })
    })
    .await
    .expect("shutdown interrupts the pending mode check");
    assert!(matches!(result, Err(PortError::Cancelled(_))));

    let short = CallBudget {
        remaining: Duration::from_millis(500),
        ..budget()
    };
    let result = tokio::time::timeout(
        Duration::from_secs(2),
        canonical.sweep_blob_gc(&short, &scope, epoch, None),
    )
    .await
    .expect("the direct sweep must not borrow the S3 timeout");
    assert!(matches!(result, Err(PortError::DeadlineExceeded(_))));

    let quarantined = async |db: &mut PgConnection| -> bool {
        sqlx::query_scalar(
            "SELECT quarantined_at_ms IS NOT NULL FROM v1_canonical.blob_catalog
             WHERE space_id=$1 AND content_blake3=$2 AND ref_count=0",
        )
        .bind(scope.space_id.as_str())
        .bind(digest.as_bytes().as_slice())
        .fetch_one(db)
        .await
        .unwrap()
    };
    assert!(!quarantined(sql).await);
    jobs.sweep_maintenance(&Cancellation::default())
        .await
        .unwrap();
    assert!(quarantined(sql).await);
    assert_eq!(transport.requests.load(Ordering::Relaxed), 3);
}

async fn slow_multipart_transfer(
    canonical: &CanonicalStore,
    jobs: &Arc<ArchiveJobs>,
    ctx: &SpaceContext,
    sql: &mut PgConnection,
    transport: &SlowCas,
) {
    let import = transport.method == http::Method::PUT;
    let carrier = format!("# Multipart\n\n{}", "x".repeat(S3_MAX_RAW_CHUNK_BYTES));
    let job = if import {
        let mut zip = zip::ZipWriter::new(Cursor::new(Vec::new()));
        zip.start_file(
            "multipart.md",
            zip::write::SimpleFileOptions::default()
                .compression_method(zip::CompressionMethod::Stored),
        )
        .unwrap();
        zip.write_all(carrier.as_bytes()).unwrap();
        let bytes = zip.finish().unwrap().into_inner();
        enqueue_import(jobs, ctx, &bytes).await
    } else {
        enqueue_multipart_export(canonical, jobs, ctx, carrier).await
    };
    transport.requests.store(0, Ordering::Relaxed);
    let stop = Cancellation::default();
    let running = tokio::spawn(
        jobs.runner(JobWorkerConfig {
            imports: usize::from(import),
            exports: usize::from(!import),
            blocking_threads: 1,
            lease: Duration::from_secs(3),
            heartbeat: Duration::from_millis(250),
            ..Default::default()
        })
        .unwrap()
        .run(stop.clone()),
    );
    let done = tokio::time::timeout(
        Duration::from_secs(15),
        wait_for(sql, &ctx.scope().space_id, &job.id, 1, true),
    )
    .await;
    stop.cancel();
    running.await.unwrap().unwrap();
    let counts: (i32, i64) = sqlx::query_as(
        "SELECT attempts,
            (SELECT count(*) FROM v1_canonical.note_heads WHERE space_id=$1 AND slug='multipart')
         FROM v1_canonical.content_jobs WHERE space_id=$1 AND job_id=$2",
    )
    .bind(ctx.scope().space_id.as_str())
    .bind(job.id.as_str())
    .fetch_one(&mut *sql)
    .await
    .unwrap();
    assert_eq!(
        done.expect("both CAS parts must finish within the same renewable lease"),
        ("succeeded".into(), 1)
    );
    assert_eq!(counts, (1, 1));
    assert_eq!(transport.requests.load(Ordering::Relaxed), 2);
    if !import {
        let export = canonical.get_job(ctx.clone(), job.id).await.unwrap();
        let reader = jobs
            .open_export(ctx.clone(), &export.artifacts[0])
            .await
            .unwrap();
        check_export_handoff(&reader, &ctx.scope().space_id, sql).await;
    }
}

async fn check_export_handoff(
    reader: &notarium_jobs::ArchiveDownload,
    space: &SpaceId,
    db: &mut PgConnection,
) {
    use notarium_core::{DomainError, error::PortError};
    use tokio::time::timeout;

    enum Settlement {
        Unrelated,
        Timeout,
        Revoked,
    }
    for event in [
        Settlement::Unrelated,
        Settlement::Timeout,
        Settlement::Revoked,
    ] {
        let mut fence = db.begin().await.unwrap();
        sqlx::query("SELECT pg_advisory_xact_lock($1)")
            .bind(ARCHIVE_REVOCATION_FENCE)
            .execute(&mut *fence)
            .await
            .unwrap();
        let mut call = budget();
        if matches!(event, Settlement::Timeout) {
            call.remaining = Duration::from_secs(1);
        }
        let (send, mut received) = tokio::sync::mpsc::channel(1);
        let chunk = reader.read_chunk_into(call, 0, 4, send.reserve_owned().await.unwrap());
        tokio::pin!(chunk);
        tokio::select! {
            result = &mut chunk => panic!("handoff finished while settlement was pending: {result:?}"),
            () = wait_for_revocation_fence(&mut fence) => {}
        }
        assert!(received.try_recv().is_err());
        let limit = Duration::from_secs(5);
        match event {
            Settlement::Unrelated => {
                fence.commit().await.unwrap();
                assert_eq!(timeout(limit, chunk).await.unwrap().unwrap(), 4);
                assert_eq!(&received.try_recv().unwrap()[..], b"PK\x03\x04");
            }
            Settlement::Timeout => {
                assert!(matches!(
                    timeout(limit, chunk).await.unwrap(),
                    Err(PortError::DeadlineExceeded(_))
                ));
                fence.commit().await.unwrap();
            }
            Settlement::Revoked => {
                // This node has no listener. Only a fresh authority read after
                // settlement can see the change made while it was waiting.
                change_admission(&mut fence, space).await;
                fence.commit().await.unwrap();
                assert!(matches!(
                    timeout(limit, chunk).await.unwrap(),
                    Err(PortError::Domain(DomainError::AuthenticationFailed))
                ));
            }
        }
        assert!(timeout(limit, received.recv()).await.unwrap().is_none());
    }
}

async fn change_admission(db: &mut PgConnection, space: &SpaceId) {
    let changed = sqlx::query(
        "UPDATE v1_control.space_admission SET admission_epoch=admission_epoch+1 WHERE space_id=$1",
    )
    .bind(space.as_str())
    .execute(db)
    .await
    .unwrap();
    assert_eq!(changed.rows_affected(), 1);
}

async fn wait_for_revocation_fence(holder: &mut PgConnection) {
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let waiting: bool = sqlx::query_scalar(
                "SELECT EXISTS(SELECT 1 FROM pg_locks
                   WHERE locktype='advisory' AND NOT granted
                     AND classid=$1::bigint::oid AND objid=$2::bigint::oid
                     AND pg_backend_pid()=ANY(pg_blocking_pids(pid)))",
            )
            .bind(ARCHIVE_REVOCATION_FENCE >> 32)
            .bind(ARCHIVE_REVOCATION_FENCE & 0xffff_ffff)
            .fetch_one(&mut *holder)
            .await
            .unwrap();
            if waiting {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("another connection must wait on the archive revocation fence");
}

async fn enqueue_multipart_export(
    canonical: &CanonicalStore,
    jobs: &ArchiveJobs,
    ctx: &SpaceContext,
    carrier: String,
) -> ContentJob {
    let identity = || CommandIdentity {
        scope: ctx.scope().clone(),
        actor: ctx.auth().principal().clone(),
        key: CommandKey::from_bytes(codec::ordered_id_16().unwrap()),
        hash: ContentDigest::from_bytes([0; 32]),
    };
    let note = NoteId::from_bytes(codec::ordered_id_16().unwrap());
    canonical
        .create_note(
            ctx.clone(),
            Mutation {
                identity: identity(),
                preconditions: Preconditions::default(),
                input: CreateNote {
                    folder_page: false,
                    note: note.clone(),
                    parent: None,
                    slug: "multipart".into(),
                    class: DocClass::UserDoc,
                    carrier,
                },
            },
        )
        .await
        .unwrap();
    jobs.enqueue(
        ctx.clone(),
        Mutation {
            identity: identity(),
            preconditions: Preconditions::default(),
            input: ContentJobKind::Export {
                notes: vec![note],
                encrypted: false,
            },
        },
    )
    .await
    .unwrap()
    .value
}

pub(super) async fn exercise(
    canonical: &CanonicalStore,
    control: ControlStore,
    source: &notarium_canonical::PgConnectConfig,
    installation: &InstallationId,
    bucket: &str,
    root: &Path,
) {
    let owner = PrincipalId::from_bytes([90; 16]);
    let control = control_service(canonical, control, owner.clone(), Registry::default()).await;
    let ctx = worker_context(canonical, &control, installation).await;
    let scope = ctx.scope().clone();
    let space = scope.space_id.clone();
    let gateway = DataRoot::new(root.join("archive-gateway"));
    fs::create_dir(gateway.root()).unwrap();
    let staged = ArchiveStorage::cloud(
        &gateway,
        installation.clone(),
        StorageFixture::load().s3("archive-operations", bucket.to_owned()),
    )
    .await
    .unwrap();
    let jobs = Arc::new(
        ArchiveJobs::new(
            canonical.clone(),
            control.clone(),
            staged,
            ImportLimits::default(),
        )
        .unwrap(),
    );
    let mut backstop =
        PgConnection::connect_with(&notarium_canonical::build_pg_connect_options(source))
            .await
            .unwrap();
    Box::pin(check_slow_staging(&jobs, &ctx, &mut backstop)).await;
    Box::pin(check_busy_space(canonical, &jobs, &ctx, &mut backstop)).await;
    // Exercise the shared PostgreSQL revocation fence ordering and sanitized
    // `import_diagnostic` in every default test run (not only behind opt-in
    // `NOTARIUM_CLOUD_ARCHIVE_TAKEOVER`).
    let event = RequestId::from_bytes(codec::ordered_id_16().unwrap());
    let selector = format!(
        r#"{{"version":1,"selector":{}}}"#,
        serde_json::to_string(&RevocationSelector::Principal(owner.clone())).unwrap()
    );
    sqlx::query(
        "INSERT INTO v1_control.revocation_events
            (event_id,selector,reason,authority_version,committed_at,attempts)
         VALUES($1,$2,'permission_changed',1,1,0)",
    )
    .bind(event.as_str())
    .bind(selector)
    .execute(&mut backstop)
    .await
    .unwrap();
    let mut effect = backstop.begin().await.unwrap();
    sqlx::query("SELECT pg_advisory_xact_lock_shared($1)")
        .bind(ARCHIVE_REVOCATION_FENCE)
        .execute(&mut *effect)
        .await
        .unwrap();
    let delivery_control = control.clone();
    let mut delivery = tokio::spawn(async move {
        delivery_control
            .drain_revocations(authority(ServicePurpose::Revocation), 1)
            .await
    });
    wait_for_revocation_fence(&mut effect).await;
    assert!(!delivery.is_finished());
    effect.commit().await.unwrap();
    let settled = tokio::time::timeout(Duration::from_secs(5), &mut delivery)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(settled.delivered, 1);

    let mut invalid = zip::ZipWriter::new(Cursor::new(Vec::new()));
    for (name, carrier) in [
        ("invalid/first.md", "# First\n"),
        ("invalid/last.md", "---\ntitle: \"last\\0title\"\n---\n"),
    ] {
        invalid
            .start_file(name, zip::write::SimpleFileOptions::default())
            .unwrap();
        invalid.write_all(carrier.as_bytes()).unwrap();
    }
    let invalid = invalid.finish().unwrap().into_inner();
    let rejected = enqueue_import(&jobs, &ctx, &invalid).await;
    let diag_stop = Cancellation::default();
    let diag_runner = tokio::spawn(
        jobs.runner(JobWorkerConfig {
            imports: 1,
            exports: 0,
            idle_poll: Duration::from_millis(50),
            ..Default::default()
        })
        .unwrap()
        .run(diag_stop.clone()),
    );
    assert_eq!(
        wait_for(&mut backstop, &space, &rejected.id, 0, true).await,
        ("failed".into(), 0)
    );
    diag_stop.cancel();
    diag_runner.await.unwrap().unwrap();
    let rejected = canonical.get_job(ctx.clone(), rejected.id).await.unwrap();
    assert_eq!(
        rejected.import_diagnostic,
        Some(ImportDiagnostic {
            reason: notarium_core::error::ValidationReason::DisallowedCodePoint,
            path: Some("invalid/last.md".into()),
        })
    );
    let partial: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM v1_canonical.folder_heads WHERE space_id=$1 AND slug='invalid')
             OR EXISTS(SELECT 1 FROM v1_canonical.note_heads WHERE space_id=$1 AND slug IN ('first','last'))",
    )
    .bind(space.as_str())
    .fetch_one(&mut backstop)
    .await
    .unwrap();
    assert!(!partial);

    let Ok(entries) = std::env::var("NOTARIUM_CLOUD_ARCHIVE_TAKEOVER") else {
        backstop.close().await.unwrap();
        return;
    };
    let entries: usize = entries.parse().unwrap();
    assert!((201..=10_000).contains(&entries));
    let exported_note = NoteId::from_bytes(codec::ordered_id_16().unwrap());
    let export_bytes = "# Opened from a separate node\n";
    let mut zip = zip::ZipWriter::new(Cursor::new(Vec::new()));
    for index in 0..entries {
        zip.start_file(
            format!("linked/entry-{index:05}.md"),
            zip::write::SimpleFileOptions::default(),
        )
        .unwrap();
        writeln!(
            zip,
            "# Entry {index}\n\n[[entry-{:05}]]",
            (index + 1) % entries
        )
        .unwrap();
    }
    let zip = zip.finish().unwrap().into_inner();
    let job = enqueue_import(&jobs, &ctx, &zip).await;
    canonical
        .create_note(
            ctx.clone(),
            Mutation {
                identity: CommandIdentity {
                    scope: scope.clone(),
                    actor: owner.clone(),
                    key: CommandKey::from_bytes(codec::ordered_id_16().unwrap()),
                    hash: ContentDigest::from_bytes([0; 32]),
                },
                preconditions: Preconditions::default(),
                input: CreateNote {
                    folder_page: false,
                    note: exported_note.clone(),
                    parent: None,
                    slug: "cross-node".into(),
                    class: DocClass::UserDoc,
                    carrier: export_bytes.into(),
                },
            },
        )
        .await
        .unwrap();
    let export_job = jobs
        .enqueue(
            ctx.clone(),
            Mutation {
                identity: CommandIdentity {
                    scope: scope.clone(),
                    actor: owner.clone(),
                    key: CommandKey::from_bytes(codec::ordered_id_16().unwrap()),
                    hash: ContentDigest::from_bytes([0; 32]),
                },
                preconditions: Preconditions::default(),
                input: ContentJobKind::Export {
                    notes: vec![exported_note],
                    encrypted: false,
                },
            },
        )
        .await
        .unwrap()
        .value;

    let first = Worker {
        root: root.join("archive-worker-a"),
        database: source.database.clone(),
        bucket: bucket.to_owned(),
        installation: installation.clone(),
        owner,
        space: space.clone(),
        epoch: 2,
        pause_ack: true,
    };
    let mut a = WorkerProcess::start(&first);
    let first_job = wait_for(&mut backstop, &space, &job.id, 201, false).await;
    assert_eq!(first_job, ("running".into(), 201));
    tokio::time::timeout(Duration::from_secs(10), async {
        while !first.root.join("durable-before-ack").exists() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the first process paused before the commit reply");
    let read_notes = async |db: &mut PgConnection| -> Vec<(String, String)> {
        sqlx::query_as(
            "SELECT slug,note_id FROM v1_canonical.note_heads
             WHERE space_id=$1 AND slug LIKE 'entry-%' ORDER BY slug",
        )
        .bind(space.as_str())
        .fetch_all(db)
        .await
        .unwrap()
    };
    let committed = read_notes(&mut backstop).await;
    assert_eq!(committed.len(), 200);
    a.kill();
    fs::remove_dir_all(&first.root).unwrap();
    let second = Worker {
        root: root.join("archive-worker-b"),
        epoch: 3,
        pause_ack: false,
        ..first
    };
    assert!(!second.root.exists());
    // Only the second process runs an export worker. Bracket publication
    // with the same database clock on both sides of the process boundary.
    let database_time = async |db: &mut PgConnection| {
        sqlx::query_scalar::<_, i64>(
            "SELECT floor(extract(epoch from clock_timestamp()) * 1000)::BIGINT",
        )
        .fetch_one(db)
        .await
        .unwrap()
    };
    let before_export = database_time(&mut backstop).await;
    let mut b = WorkerProcess::start(&second);
    assert_eq!(
        wait_for(&mut backstop, &space, &job.id, entries as i64 + 1, true).await,
        ("succeeded".into(), entries as i64 + 1)
    );
    let all = read_notes(&mut backstop).await;
    assert_eq!(all.len(), entries);
    assert_eq!(&all[..200], committed.as_slice());
    for index in [0, 199, entries - 1] {
        let digest: Vec<u8> = sqlx::query_scalar(
            "SELECT content_blake3 FROM v1_canonical.note_heads WHERE space_id=$1 AND note_id=$2",
        )
        .bind(space.as_str())
        .bind(&all[index].1)
        .fetch_one(&mut backstop)
        .await
        .unwrap();
        let digest = ContentDigest::from_bytes(digest.try_into().unwrap());
        let carrier = canonical.read_verified_blob(&scope, digest).await.unwrap();
        let target = &all[(index + 1) % entries].1;
        assert!(
            std::str::from_utf8(&carrier)
                .unwrap()
                .contains(&format!("[[{target}]]"))
        );
    }
    assert_eq!(
        wait_for(&mut backstop, &space, &export_job.id, 1, true)
            .await
            .0,
        "succeeded",
    );
    let export = canonical.get_job(ctx.clone(), export_job.id).await.unwrap();
    let after_export = database_time(&mut backstop).await;
    b.kill();
    fs::remove_dir_all(&second.root).unwrap();
    let output = jobs
        .open_export(ctx.clone(), &export.artifacts[0])
        .await
        .unwrap();
    let metadata = output.metadata();
    let seven_days_ms = 7 * 24 * 60 * 60 * 1_000_i64;
    assert!((before_export..=after_export).contains(&(metadata.expires_at_ms - seven_days_ms)));
    let first = output.read_chunk(budget(), 0, 4).await.unwrap();
    let last = output
        .read_chunk(budget(), metadata.bytes - 5, 5)
        .await
        .unwrap();
    let bytes = output.read_chunk(budget(), 0, 64 * 1024).await.unwrap();
    assert_eq!(bytes.len() as u64, metadata.bytes);
    assert_eq!(&first[..], &bytes[..4]);
    assert_eq!(&last[..], &bytes[bytes.len() - 5..]);
    assert_eq!(metadata.etag.as_bytes(), blake3::hash(&bytes).as_bytes());
    let mut zip = zip::ZipArchive::new(Cursor::new(bytes)).unwrap();
    let mut read = String::new();
    zip.by_name("cross-node.md")
        .unwrap()
        .read_to_string(&mut read)
        .unwrap();
    assert_eq!(read, export_bytes);

    // Simulate another node changing admission after the chunk was authorized
    // but before its bytes reach the transport. This registry has no listener.
    let publication = canonical
        .open_committed_export(ctx, &export.artifacts[0], async |origin| {
            control.refresh_archive_job(budget(), origin).await
        })
        .await
        .unwrap();
    let readers = control
        .register_archive_readers(budget(), publication.caller(), publication.origin())
        .await
        .unwrap();
    let permit = canonical
        .authorize_export_chunk(&publication, &budget(), &readers)
        .await
        .unwrap();
    change_admission(&mut backstop, &space).await;
    let (send, mut receive) = tokio::sync::oneshot::channel();
    let denied = canonical
        .handoff_export_chunk(&budget(), permit, move || {
            send.send(()).unwrap();
            Ok(())
        })
        .await;
    assert!(matches!(
        denied,
        Err(notarium_core::error::PortError::Domain(
            notarium_core::DomainError::AuthenticationFailed
        ))
    ));
    assert!(receive.try_recv().is_err());
    backstop.close().await.unwrap();
    eprintln!(
        "Cloud takeover retained {} committed note IDs through loss of worker storage and finished {entries} linked notes",
        committed.len()
    );
}

async fn wait_for(
    db: &mut PgConnection,
    space: &SpaceId,
    job: &JobId,
    ordinal: i64,
    terminal: bool,
) -> (String, i64) {
    tokio::time::timeout(Duration::from_secs(900), async {
        loop {
            let state: (String, i64) = sqlx::query_as(
                "SELECT state,completed_units FROM v1_canonical.content_jobs WHERE space_id=$1 AND job_id=$2",
            ).bind(space.as_str()).bind(job.as_str()).fetch_one(&mut *db).await.unwrap();
            let settled = !matches!(state.0.as_str(), "queued" | "running");
            if settled || (!terminal && state.1 >= ordinal) {
                return state;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }).await.expect("Cloud import did not reach its durable boundary")
}
