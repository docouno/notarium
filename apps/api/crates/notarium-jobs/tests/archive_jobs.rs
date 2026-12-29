#![forbid(unsafe_code)]

use std::{
    io::{Cursor, Read, Seek, SeekFrom, Write},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicI64, AtomicU64, AtomicUsize, Ordering},
    },
    time::Duration,
};

use notarium_canonical::{CanonicalConfig, CanonicalRuntime, CanonicalStore, codec};
use notarium_control::{
    service::{AuthenticationMode, ControlClock, ControlConfig, ControlService, SystemClock},
    store::ControlStore,
};
use notarium_core::{
    DomainError,
    auth::{EngineAuthContext, JobDelegation, SecretString, VerifiedHuman},
    epoch::{DataRoot, EpochClassification, EpochReason, StorageEpochState},
    error::{PortError, ValidationReason},
    ids::*,
    model::{HistoryScope, Lifecycle},
    ports::*,
    receipt::{CausalBasis, CommandIdentity, ReceiptSet},
};
use notarium_jobs::{
    ArchiveDownload, ArchiveInput, ArchiveJobs, ArchiveStorage, BackupOptions, FsckInput,
    ImportLimits, JobWorkerConfig, run_fsck,
};

struct FixtureRoot(DataRoot);

impl Drop for FixtureRoot {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(self.0.root());
    }
}

struct TestClock {
    now: AtomicI64,
    delay_once_ms: AtomicU64,
}

impl ControlClock for TestClock {
    fn now_ms(&self) -> Result<i64, PortError> {
        let delay = self.delay_once_ms.swap(0, Ordering::SeqCst);
        if delay > 0 {
            std::thread::sleep(Duration::from_millis(delay));
        }
        Ok(self.now.load(Ordering::SeqCst))
    }
}

struct TestRegistry {
    clock: Arc<TestClock>,
    handoff_probe: Mutex<Option<HandoffProbe>>,
}

struct HandoffProbe {
    request: RequestId,
    origin: RevocationSelector,
    expires: i64,
    armed: Arc<AtomicBool>,
    registrations: Vec<Vec<VersionedSelector>>,
}

#[derive(Default)]
struct TestLease {
    expiry: Option<(Arc<TestClock>, i64, Arc<AtomicBool>)>,
}

impl RevocationLease for TestLease {
    fn check(&self) -> Result<(), PortError> {
        if let Some((clock, expires, armed)) = &self.expiry
            && armed.load(Ordering::SeqCst)
        {
            clock.now.store(*expires, Ordering::SeqCst);
        }
        Ok(())
    }
}

impl ArchiveRevocationLease for TestLease {
    fn revalidate_archive(&self) -> PortFuture<'_, ()> {
        Box::pin(async { Ok(()) })
    }
}

struct WaitForArtifactExpiry {
    expires_at_ms: i64,
    checked: Arc<AtomicBool>,
    calls: AtomicUsize,
}

impl RevocationLease for WaitForArtifactExpiry {
    fn check(&self) -> Result<(), PortError> {
        // Skip the initial admission check inside `authorize_export_chunk` and
        // wait out the artifact's expiry window at `handoff_export_chunk`.
        if self.calls.fetch_add(1, Ordering::SeqCst) == 0 {
            return Ok(());
        }
        let remaining = self.expires_at_ms - codec::now_unix_ms()?;
        if remaining > 0 {
            std::thread::sleep(Duration::from_millis(remaining as u64 + 1));
        }
        self.checked.store(true, Ordering::SeqCst);
        Ok(())
    }
}

impl ArchiveRevocationLease for WaitForArtifactExpiry {
    fn revalidate_archive(&self) -> PortFuture<'_, ()> {
        Box::pin(async { Ok(()) })
    }
}

impl SessionRevocationPort for TestRegistry {
    fn register(
        &self,
        ctx: MaintenanceContext,
        selectors: Vec<VersionedSelector>,
        _: Cancellation,
    ) -> PortFuture<'_, Box<dyn RevocationLease>> {
        let advance = self
            .handoff_probe
            .lock()
            .unwrap()
            .as_mut()
            .filter(|probe| ctx.budget.request == probe.request)
            .and_then(|probe| {
                let origin_matches = selectors.iter().any(|entry| entry.selector == probe.origin);
                probe.registrations.push(selectors);
                origin_matches.then(|| (probe.expires, probe.armed.clone()))
            });
        Box::pin(async move {
            Ok(Box::new(TestLease {
                expiry: advance.map(|(time, armed)| (self.clock.clone(), time, armed)),
            }) as Box<dyn RevocationLease>)
        })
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

fn budget() -> CallBudget {
    CallBudget {
        request: RequestId::from_bytes(codec::ordered_id_16().unwrap()),
        cancellation: Cancellation::default(),
        remaining: Duration::from_secs(10),
    }
}

fn mutation<T>(ctx: &SpaceContext, input: T) -> Mutation<T> {
    Mutation {
        identity: CommandIdentity {
            scope: ctx.scope().clone(),
            actor: ctx.auth().principal().clone(),
            key: CommandKey::from_bytes(codec::ordered_id_16().unwrap()),
            hash: ContentDigest::from_bytes([0; 32]),
        },
        preconditions: Preconditions::default(),
        input,
    }
}

fn zip(entries: impl IntoIterator<Item = (String, String)>) -> Vec<u8> {
    let mut zip = zip::ZipWriter::new(Cursor::new(Vec::new()));
    for (path, content) in entries {
        zip.start_file(path, zip::write::SimpleFileOptions::default())
            .unwrap();
        zip.write_all(content.as_bytes()).unwrap();
    }
    zip.finish().unwrap().into_inner()
}

async fn terminal(store: &CanonicalStore, ctx: &SpaceContext, job: &ContentJob) -> ContentJob {
    let mut read_timeouts = 0;
    tokio::time::timeout(Duration::from_secs(900), async {
        loop {
            let current = match store.get_job(ctx.clone(), job.id.clone()).await {
                Ok(current) => current,
                Err(PortError::DeadlineExceeded(_) | PortError::Unavailable(_)) => {
                    read_timeouts += 1;
                    tokio::time::sleep(Duration::from_millis(25)).await;
                    continue;
                }
                Err(err) => panic!("cannot observe {}: {err:?}", job.id),
            };
            if !matches!(current.state, JobState::Queued | JobState::Running) {
                eprintln!("job {} read timeouts: {read_timeouts}", job.id);
                break current;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .unwrap_or_else(|_| {
        panic!(
            "job did not finish: {} ({read_timeouts} read timeouts)",
            job.id
        )
    })
}

async fn import(
    jobs: &ArchiveJobs,
    store: &CanonicalStore,
    ctx: &SpaceContext,
    zip: &[u8],
) -> ContentJob {
    let artifact = jobs.stage_import(ctx.clone(), zip).await.unwrap();
    let job = jobs
        .enqueue(
            ctx.clone(),
            mutation(ctx, ContentJobKind::Import { artifact }),
        )
        .await
        .unwrap()
        .value;
    terminal(store, ctx, &job).await
}

async fn drain_prequeued_exports(
    jobs: &Arc<ArchiveJobs>,
    store: &CanonicalStore,
    ctx: &SpaceContext,
) {
    let mut queued = Vec::new();
    for _ in 0..3 {
        let job = jobs
            .enqueue(
                ctx.clone(),
                mutation(ctx, ContentJobKind::ExportSpace { encrypted: false }),
            )
            .await
            .unwrap();
        queued.push(job.value);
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
    let drained = tokio::time::timeout(Duration::from_secs(15), async {
        for job in &queued {
            assert_eq!(terminal(store, ctx, job).await.state, JobState::Succeeded);
        }
    })
    .await;
    stop.cancel();
    running.await.unwrap().unwrap();
    drained.expect("a worker must drain a ready Space before its idle poll");
}

async fn export_with_busy_blocking_slot(
    jobs: &Arc<ArchiveJobs>,
    store: &CanonicalStore,
    control: &Arc<ControlService>,
    ctx: &SpaceContext,
) {
    use notarium_canonical::JobCompletionOutcome;
    use notarium_jobs::{ArchiveOperation, ArchiveRunner, JobExecution};

    struct BusySlot(Arc<ArchiveJobs>);

    impl ArchiveOperation for BusySlot {
        fn execute<'a>(&'a self, job: &'a JobExecution) -> PortFuture<'a, JobCompletionOutcome> {
            Box::pin(async move {
                // Reserve the only slot before polling export, as a concurrent
                // import preflight can do for longer than the Local CAS budget.
                let preflight = job.blocking(|_| {
                    std::thread::sleep(Duration::from_secs(4));
                    Ok(())
                });
                let (held, exported) = tokio::join!(biased; preflight, self.0.execute(job));
                held?;
                exported
            })
        }
    }

    let note = NoteId::from_bytes(codec::ordered_id_16().unwrap());
    store
        .create_note(
            ctx.clone(),
            mutation(
                ctx,
                CreateNote {
                    folder_page: false,
                    note: note.clone(),
                    parent: None,
                    slug: "queued-export".into(),
                    class: notarium_core::classes::DocClass::UserDoc,
                    // The decoded blob cannot fit in two buffered 64 KiB chunks.
                    carrier: format!("# Queued export\n\n{}", "x".repeat(256 * 1024)),
                },
            ),
        )
        .await
        .unwrap();
    let job = jobs
        .enqueue(
            ctx.clone(),
            mutation(
                ctx,
                ContentJobKind::Export {
                    notes: vec![note],
                    encrypted: false,
                },
            ),
        )
        .await
        .unwrap()
        .value;
    let runner = ArchiveRunner::new(
        store.clone(),
        control.clone(),
        Arc::new(BusySlot(jobs.clone())),
        JobWorkerConfig {
            imports: 0,
            blocking_threads: 1,
            // The first lease must renew while the only slot is busy for 4 s.
            lease: Duration::from_secs(3),
            heartbeat: Duration::from_millis(500),
            ..Default::default()
        },
    )
    .unwrap();
    let stop = Cancellation::default();
    let running = tokio::spawn(runner.run(stop.clone()));
    let done = tokio::time::timeout(Duration::from_secs(15), terminal(store, ctx, &job)).await;
    stop.cancel();
    running.await.unwrap().unwrap();
    let done = done.expect("the first lease must survive waiting for the ZIP writer");
    assert_eq!((done.state, done.completed_units), (JobState::Succeeded, 1));
    // Exactly one claim and one completion.
    assert_eq!(done.lease.get(), job.lease.get() + 2);
}

fn note_count(root: &DataRoot, scope: &HistoryScope) -> i64 {
    rusqlite::Connection::open(root.canonical())
        .unwrap()
        .query_row(
            "SELECT count(*) FROM note_heads WHERE space_id=?1",
            [scope.space_id.as_str()],
            |row| row.get(0),
        )
        .unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn local_archive_worker_preflights_and_revokes_downloads() {
    let entries = match std::env::var("NOTARIUM_LOCAL_ARCHIVE_ENTRIES").as_deref() {
        Err(std::env::VarError::NotPresent) | Ok("201") => 201,
        Ok("10000") => 10_000,
        Ok("50000") => 50_000,
        _ => panic!("NOTARIUM_LOCAL_ARCHIVE_ENTRIES must be 201, 10000 or 50000"),
    };
    exercise_local_archive_worker(entries).await;
}

async fn sample_foreground(
    store: CanonicalStore,
    mut ctx: SpaceContext,
    limit: usize,
) -> serde_json::Value {
    const CARRIER: &str = "# Foreground save\n\nNote saved through the canonical writer.\n";
    let mut saves = Vec::with_capacity(limit);
    let mut reads = Vec::with_capacity(limit);
    let mut save_errors = 0;
    let mut read_errors = 0;
    for _ in 0..limit {
        let id = NoteId::from_bytes(codec::ordered_id_16().unwrap());
        ctx.budget = budget();
        let request = mutation(
            &ctx,
            CreateNote {
                folder_page: false,
                note: id.clone(),
                parent: None,
                slug: format!("foreground-{}", id.as_str()),
                class: notarium_core::classes::DocClass::UserDoc,
                carrier: CARRIER.into(),
            },
        );
        let start = std::time::Instant::now();
        let saved = store.create_note(ctx.clone(), request).await;
        saves.push(start.elapsed().as_nanos() as u64);
        if let Ok(saved) = saved {
            ctx.budget = budget();
            let request = GetNote {
                note: id,
                revision: None,
                causal: CausalBasis::Exact(ReceiptSet::new(vec![saved.receipt]).unwrap()),
            };
            let start = std::time::Instant::now();
            let verified = store
                .get_note(ctx.clone(), request)
                .await
                .is_ok_and(|snapshot| {
                    snapshot
                        .document
                        .explicit_read(ctx.auth())
                        .is_ok_and(|body| body == CARRIER)
                });
            reads.push(start.elapsed().as_nanos() as u64);
            read_errors += usize::from(!verified);
        } else {
            save_errors += 1;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    let distribution = |mut samples: Vec<u64>, errors| {
        samples.sort_unstable();
        let rank = |p: usize| samples.get((samples.len() * p).div_ceil(100).saturating_sub(1));
        serde_json::json!({
            "count": samples.len(), "errors": errors, "p50_ns": rank(50), "p95_ns": rank(95),
            "p99_ns": rank(99), "max_ns": samples.last(),
        })
    };
    let mut saves = distribution(saves, save_errors);
    saves["read"] = distribution(reads, read_errors);
    saves
}

fn without_user_docs(ctx: &SpaceContext) -> SpaceContext {
    without_class(ctx, notarium_core::classes::DocClass::UserDoc)
}

fn without_class(ctx: &SpaceContext, class: notarium_core::classes::DocClass) -> SpaceContext {
    let source = ctx.auth();
    let mut grants = source.spaces().clone();
    let restricted = grants.get_mut(&ctx.scope().space_id).unwrap();
    restricted.read_classes.remove(&class);
    restricted.write_classes.remove(&class);
    let human = VerifiedHuman::attest(
        source.principal().clone(),
        source.grant().clone(),
        grants,
        false,
    )
    .with_credential(source.credential().unwrap().clone());
    SpaceContext::new(
        EngineAuthContext::for_human(human),
        ctx.scope().clone(),
        budget(),
    )
    .unwrap()
}

async fn exercise_local_archive_worker(entries: usize) {
    let fixture = FixtureRoot(DataRoot::new(
        std::env::temp_dir()
            .join(codec::new_prefixed_hex_id("notarium_archive_worker_test_").unwrap()),
    ));
    let root = &fixture.0;
    std::fs::create_dir_all(root.root().join("v1")).unwrap();
    let installation = InstallationId::from_bytes([11; 16]);
    let control = ControlStore::sqlite(root).await.unwrap();
    rusqlite::Connection::open(root.control()).unwrap().execute(
        "INSERT INTO v1_storage_epoch(singleton, epoch_version, state, installation_id) VALUES(1,1,'ready',?1)",
        [installation.as_str()],
    ).unwrap();
    let mut config = CanonicalConfig::local_default(installation.clone(), root.clone());
    if entries == 201 {
        config.writer.max_staged_bytes = 4096;
    }
    let (store, runtime) = CanonicalRuntime::open(config).await.unwrap();
    let password = codec::new_prefixed_hex_id("archive-test-").unwrap();
    let clock = Arc::new(TestClock {
        now: AtomicI64::new(SystemClock.now_ms().unwrap()),
        delay_once_ms: AtomicU64::new(0),
    });
    let registry = Arc::new(TestRegistry {
        clock: clock.clone(),
        handoff_probe: Mutex::new(None),
    });
    let control_service = Arc::new(
        ControlService::open(
            control.clone(),
            Arc::new(store.clone()),
            registry.clone(),
            clock.clone(),
            ControlConfig {
                authentication: AuthenticationMode::Password,
                resource_uri: "https://notarium.example/".into(),
                max_auth_spaces: 10,
                schedule_limits: notarium_core::ports::control::RunLimits::HARD_CEILING,
            },
            budget(),
        )
        .await
        .unwrap(),
    );
    let bootstrap = control_service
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
                username: "operator".into(),
                email: None,
                display_name: "Operator".into(),
                password: Some(SecretString::new(password.clone())),
            },
        )
        .await
        .unwrap();
    let account = bootstrap.account;
    let session = bootstrap.session.unwrap();
    let scope = store
        .read_space(account.personal_space.as_ref().unwrap())
        .await
        .unwrap()
        .scope;
    let resolve = async |session: &IssuedSession| {
        let auth = control_service
            .resolve(PreAuthContext {
                budget: budget(),
                evidence: AuthEvidence::new(
                    AuthEvidenceKind::Session,
                    session.token.expose().into(),
                )
                .with_human_management()
                .with_ability_write(),
            })
            .await
            .unwrap();
        SpaceContext::new(auth, scope.clone(), budget()).unwrap()
    };
    let ctx = resolve(&session).await;
    let other = DataRoot::new(root.root().join("other"));
    std::fs::create_dir(other.root()).unwrap();
    assert!(matches!(
        ArchiveJobs::new(
            store.clone(),
            control_service.clone(),
            ArchiveStorage::local(&other, installation.clone()).unwrap(),
            ImportLimits::default(),
        ),
        Err(PortError::Domain(DomainError::ValidationFailed { diagnostic }))
            if diagnostic.reason == ValidationReason::InvalidAuthority
    ));
    std::fs::remove_dir_all(other.root()).unwrap();
    let jobs = Arc::new(
        ArchiveJobs::new(
            store.clone(),
            control_service.clone(),
            ArchiveStorage::local(root, installation).unwrap(),
            ImportLimits::default(),
        )
        .unwrap(),
    );
    if entries == 201 {
        drain_prequeued_exports(&jobs, &store, &ctx).await;
        // A live session with a narrowed document grant cannot start an upload.
        let mut input = Cursor::new(b"private".as_slice());
        assert!(matches!(
            jobs.stage_import(without_user_docs(&ctx), &mut input).await,
            Err(PortError::Domain(DomainError::AccessDenied))
        ));
        assert_eq!(input.position(), 0);
        Box::pin(source_upload_admission_precedes_read(&jobs, &ctx, root)).await;
        stage_import_shares_the_upload_deadline(&jobs, &ctx, &clock, root).await;
        Box::pin(check_pinned_source_cleanup(&jobs, &store, &ctx, root)).await;
    }
    let stop = Cancellation::default();
    let running = tokio::spawn(
        jobs.runner(JobWorkerConfig {
            idle_poll: Duration::from_millis(15),
            ..Default::default()
        })
        .unwrap()
        .run(stop.clone()),
    );

    let (input, command, accepted) =
        Box::pin(import_documents(entries, root, &jobs, &store, &ctx)).await;
    if entries == 50_000 {
        stop.cancel();
        running.await.unwrap().unwrap();
        control.close().await;
        runtime.shutdown().await.unwrap();
        return;
    }

    let (thread, retained_body) =
        Box::pin(seed_archive_sections(&store, &ctx, entries == 201)).await;
    let started = std::time::Instant::now();
    let artifact = jobs
        .enqueue(
            ctx.clone(),
            mutation(&ctx, ContentJobKind::ExportSpace { encrypted: false }),
        )
        .await
        .unwrap()
        .value;
    let exported = terminal(&store, &ctx, &artifact).await;
    eprintln!("export of {entries} linked notes: {:?}", started.elapsed());
    assert_eq!(exported.state, JobState::Succeeded);
    let id = &exported.artifacts[0];
    let encoded_len = |artifact: &ArtifactId| -> u64 {
        let bytes: i64 = rusqlite::Connection::open(root.canonical()).unwrap().query_row(
            "SELECT length(object_msgpack) FROM archive_artifacts WHERE space_id=?1 AND artifact_id=?2",
            rusqlite::params![scope.space_id.as_str(), artifact.as_str()], |row| row.get(0),
        ).unwrap();
        u64::try_from(bytes).unwrap()
    };
    let descriptor_before = store.export_descriptor_bytes_read_for_test();
    let reader = resolve(&session).await;
    let download = open_export_during_stalled_fsck(&jobs, reader.clone(), id, root).await;
    assert_eq!(
        store.export_descriptor_bytes_read_for_test() - descriptor_before,
        encoded_len(id)
    );
    let check_sessions = async {
        // Bearer grants cannot access deferred content, even with full write consent.
        let pat = control_service
            .create_pat(
                AccountContext::new(ctx.auth().clone(), budget()),
                CreatePat {
                    name: "archive bearer".into(),
                    scope: BearerScope::Write,
                    ability_write: false,
                    selected_spaces: None,
                    expires_at_ms: None,
                    expected: account.revision,
                },
            )
            .await
            .unwrap();
        let bearer = control_service
            .resolve(PreAuthContext {
                budget: budget(),
                evidence: AuthEvidence::new(AuthEvidenceKind::Pat, pat.value.token.expose().into()),
            })
            .await
            .unwrap();
        let bearer = SpaceContext::new(bearer, scope.clone(), budget()).unwrap();
        assert!(JobDelegation::capture(bearer.auth(), &scope).is_none());
        let mut input = Cursor::new(b"private".as_slice());
        assert!(jobs.stage_import(bearer.clone(), &mut input).await.is_err());
        assert_eq!(input.position(), 0);
        assert!(jobs.open_export(bearer.clone(), id).await.is_err());
        assert!(
            jobs.enqueue(
                bearer.clone(),
                mutation(&bearer, ContentJobKind::ExportSpace { encrypted: false })
            )
            .await
            .is_err()
        );

        // Advance the clock before issuing the second session so only the
        // earlier credential expires during each handoff.
        clock.now.fetch_add(60_000, Ordering::SeqCst);
        let later_session = control_service
            .login(
                budget(),
                PasswordLogin {
                    identifier: account.username,
                    password: SecretString::new(password),
                },
            )
            .await
            .unwrap();
        let expires = session.expires_at_ms;
        assert!(later_session.expires_at_ms > expires);
        let later = resolve(&later_session).await;
        // An empty thread contributes its own mask only to the next ZIP.
        let external = resolve(&later_session).await;
        external.auth().taint().mark_external_read();
        store
            .create_chat(
                external.clone(),
                mutation(
                    &external,
                    CreateChat {
                        thread: ChatThreadId::from_bytes(codec::ordered_id_16().unwrap()),
                        kind: ChatThreadKind::Personal,
                        owner: external.auth().principal().clone(),
                        project_folder: None,
                        title: "Another conversation".into(),
                    },
                ),
            )
            .await
            .unwrap();
        let submitted = jobs
            .enqueue(
                later.clone(),
                mutation(&later, ContentJobKind::ExportSpace { encrypted: false }),
            )
            .await
            .unwrap()
            .value;
        let later_export = terminal(&store, &later, &submitted).await.artifacts[0].clone();
        let before_expiry = clock.now.load(Ordering::SeqCst);
        for (caller, origin, artifact) in [(&ctx, &later, &later_export), (&later, &ctx, id)] {
            let descriptor_before = store.export_descriptor_bytes_read_for_test();
            let mut open_ctx = caller.clone();
            open_ctx.budget = budget();
            let origin_grant = RevocationSelector::Grant(origin.auth().grant().clone());
            let armed = Arc::new(AtomicBool::new(false));
            // `open_export` registers both caller and origin readers once for
            // the lifetime of the download; arm expiry right before the chunk
            // read so zero per-chunk Control registrations occur.
            *registry.handoff_probe.lock().unwrap() = Some(HandoffProbe {
                request: open_ctx.budget.request.clone(),
                origin: origin_grant.clone(),
                expires,
                armed: armed.clone(),
                registrations: Vec::new(),
            });
            let reader = jobs.open_export(open_ctx, artifact).await.unwrap();
            let admitted_bytes = store.export_descriptor_bytes_read_for_test();
            assert_eq!(admitted_bytes - descriptor_before, encoded_len(artifact));
            armed.store(true, Ordering::SeqCst);
            let call = budget();
            let (out, mut recv) = tokio::sync::mpsc::channel(1);
            let chunk = reader
                .read_chunk_into(call, 0, 1, out.reserve_owned().await.unwrap())
                .await;
            let observed = clock.now.swap(before_expiry, Ordering::SeqCst);
            assert_eq!(observed, expires, "handoff probe did not run: {chunk:?}");
            assert!(
                matches!(
                    chunk,
                    Err(PortError::Domain(DomainError::AuthenticationFailed))
                ),
                "expired handoff: {chunk:?}"
            );
            assert!(recv.try_recv().is_err());
            assert_eq!(caller.auth().taint().bits(), 0);
            let batches = registry
                .handoff_probe
                .lock()
                .unwrap()
                .take()
                .unwrap()
                .registrations;
            assert_eq!(batches.len(), 1);
            let mut expected = caller
                .auth()
                .selectors_for_revocation([&scope.space_id])
                .unwrap();
            expected.extend(
                origin
                    .auth()
                    .selectors_for_revocation([&scope.space_id])
                    .unwrap(),
            );
            expected.sort();
            expected.dedup();
            assert_eq!(batches[0].len(), expected.len());
            assert!(
                expected
                    .iter()
                    .all(|selector| batches[0].contains(selector))
            );
            assert_eq!(
                store.export_descriptor_bytes_read_for_test(),
                admitted_bytes
            );
        }

        let consumer = resolve(&session).await;
        let combined = jobs
            .open_export(consumer.clone(), &later_export)
            .await
            .unwrap();
        combined.read_chunk(budget(), 0, 1).await.unwrap();
        assert_eq!(
            consumer.auth().taint().bits(),
            notarium_core::auth::TAINT_EXTERNAL_SPACE | notarium_core::auth::TAINT_SECRET_CONTENT
        );
        assert_eq!(later.auth().taint().bits(), 0);

        // A single credential may have different stored ceilings on the
        // submission and download. Sharing its lease must preserve both.
        let restricted = without_user_docs(&ctx);
        let wide = JobDelegation::capture(ctx.auth(), &scope).unwrap();
        let narrow = JobDelegation::capture(restricted.auth(), &scope).unwrap();
        for (caller, origin, caller_can_read) in [(&wide, &narrow, true), (&narrow, &wide, false)] {
            let RegisteredArchiveReaders {
                caller: current,
                origin: source,
                ..
            } = control_service
                .register_archive_readers(budget(), caller, origin)
                .await
                .unwrap();
            let can_read = |ctx: &SpaceContext| {
                ctx.auth().spaces()[&scope.space_id]
                    .read_classes
                    .contains(&notarium_core::classes::DocClass::UserDoc)
            };
            assert_eq!(can_read(&current), caller_can_read);
            assert_eq!(can_read(&source.unwrap()), !caller_can_read);
        }
        later
    };
    let selected_caller = if entries == 201 {
        Some(Box::pin(check_sessions).await)
    } else {
        None
    };
    let direct = resolve(&session).await;
    let second = jobs.open_export(direct.clone(), id).await.unwrap();
    let admitted_bytes = store.export_descriptor_bytes_read_for_test();
    let metadata = download.metadata();
    assert!(
        second
            .read_chunk(budget(), metadata.bytes, 1)
            .await
            .unwrap()
            .is_empty()
    );
    assert_eq!(direct.auth().taint().bits(), 0);
    let secret = notarium_core::auth::TAINT_SECRET_CONTENT;
    assert_eq!(second.read_chunk(budget(), 0, 1).await.unwrap().len(), 1);
    assert_eq!(direct.auth().taint().bits(), secret);
    assert_eq!(reader.auth().taint().bits(), 0);
    let (sender, mut chunks) = tokio::sync::mpsc::channel(1);
    let delivered = download
        .read_chunk_into(
            budget(),
            metadata.bytes - 5,
            5,
            sender.reserve_owned().await.unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(delivered, 5);
    let last = chunks.try_recv().unwrap();
    assert_eq!(reader.auth().taint().bits(), secret);
    assert_eq!(ctx.auth().taint().bits(), 0);
    let mut bytes = Vec::new();
    while (bytes.len() as u64) < metadata.bytes {
        let part = download
            .read_chunk(budget(), bytes.len() as u64, 128 * 1024)
            .await
            .unwrap();
        assert!(!part.is_empty());
        bytes.extend_from_slice(&part);
    }
    assert_eq!(
        store.export_descriptor_bytes_read_for_test(),
        admitted_bytes
    );
    assert!(bytes.ends_with(&last));
    assert_eq!(reader.auth().taint().bits(), secret);
    assert_eq!(metadata.etag.as_bytes(), blake3::hash(&bytes).as_bytes());
    check_export_contents(bytes, &thread, &retained_body, entries);
    let db = rusqlite::Connection::open(root.canonical()).unwrap();
    let note = db
        .query_row(
            "SELECT note_id FROM note_heads WHERE space_id=?1 AND slug LIKE 'entry-%' LIMIT 1",
            [scope.space_id.as_str()],
            |row| row.get::<_, String>(0),
        )
        .unwrap();
    let check_selection = async |other_session: SpaceContext| {
        db.execute(
            "WITH RECURSIVE counts(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM counts WHERE i<10000)
             INSERT INTO folder_heads(space_id,folder_id,parent_folder_id,is_root,slug,slug_fold,display_name,
               is_project,lifecycle_state,rev_seq,head_rev_id,created_seq,updated_seq,updated_at_sec,updated_at_nsec)
             SELECT space_id,printf('fld_%032x',i),root_folder_id,0,'sibling-' || i,'sibling-' || i,'',0,
               'active',0,printf('rev_%032x',i),0,0,0,0 FROM spaces CROSS JOIN counts WHERE space_id=?1",
            [scope.space_id.as_str()],
        ).unwrap();
        let selected = jobs
            .enqueue(
                ctx.clone(),
                mutation(
                    &ctx,
                    ContentJobKind::Export {
                        notes: vec![NoteId::parse(&note).unwrap(); 2],
                        encrypted: true,
                    },
                ),
            )
            .await
            .unwrap()
            .value;
        let completed =
            tokio::time::timeout(Duration::from_secs(10), terminal(&store, &ctx, &selected))
                .await
                .expect("one selected note must finish regardless of unrelated sibling folders");
        assert_eq!(
            (completed.state, completed.completed_units),
            (JobState::Succeeded, 1)
        );
        // The job requested ciphertext rights even though this selection
        // contains only a plain document.
        let restricted = |ctx| without_class(ctx, notarium_core::classes::DocClass::EncryptedNote);
        assert!(matches!(
            jobs.open_export(restricted(&other_session), &completed.artifacts[0])
                .await,
            Err(PortError::Domain(DomainError::ResourceNotFound))
        ));
        // A maximum-sized title preserves the active class and ancestry.
        let old_title: (String, String) = db
            .query_row(
                "SELECT title,title_fold FROM note_heads WHERE space_id=?1 AND note_id=?2",
                rusqlite::params![scope.space_id.as_str(), &note],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        let title = "a".repeat(notarium_core::document::MAX_NOTE_TITLE_BYTES);
        db.execute(
            "UPDATE note_heads SET title=?1,title_fold=?1 WHERE space_id=?2 AND note_id=?3",
            rusqlite::params![&title, scope.space_id.as_str(), &note],
        )
        .unwrap();
        let publication = store
            .open_committed_export(
                other_session.clone(),
                &completed.artifacts[0],
                async |origin| control_service.refresh_archive_job(budget(), origin).await,
            )
            .await
            .unwrap();
        assert!(
            store
                .authorize_export_chunk(
                    &publication,
                    &budget(),
                    &RegisteredArchiveReaders {
                        caller: other_session.clone(),
                        origin: None,
                        lease: Arc::new(TestLease::default()),
                    },
                )
                .await
                .is_err()
        );
        assert!(
            store
                .authorize_export_chunk(
                    &publication,
                    &budget(),
                    &RegisteredArchiveReaders {
                        caller: other_session.clone(),
                        origin: Some(other_session.clone()),
                        lease: Arc::new(TestLease::default()),
                    },
                )
                .await
                .is_err()
        );
        for (caller, source) in [
            (without_user_docs(&other_session), ctx.clone()),
            (other_session.clone(), without_user_docs(&ctx)),
            (restricted(&other_session), ctx.clone()),
            (other_session.clone(), restricted(&ctx)),
        ] {
            assert!(matches!(
                store
                    .authorize_export_chunk(
                        &publication,
                        &budget(),
                        &RegisteredArchiveReaders {
                            caller,
                            origin: Some(source),
                            lease: Arc::new(TestLease::default()),
                        },
                    )
                    .await,
                Err(PortError::Domain(DomainError::ResourceNotFound))
            ));
        }
        let descriptor_before = store.export_descriptor_bytes_read_for_test();
        let (payload_before, _) = store.export_policy_reads_for_test();
        let policy_bytes: i64 = db
            .query_row(
                "SELECT length(payload_msgpack) FROM content_jobs WHERE space_id=?1 AND job_id=?2",
                rusqlite::params![scope.space_id.as_str(), selected.id.as_str()],
                |row| row.get(0),
            )
            .unwrap();
        let selected_download = jobs
            .open_export(other_session, &completed.artifacts[0])
            .await
            .unwrap();
        let opened_descriptor = store.export_descriptor_bytes_read_for_test();
        assert_eq!(
            opened_descriptor - descriptor_before,
            encoded_len(&completed.artifacts[0])
        );
        let (opened_policy, opened_selection_reads) = store.export_policy_reads_for_test();
        assert_eq!(opened_policy - payload_before, policy_bytes as u64);
        for offset in 0..3 {
            selected_download
                .read_chunk(budget(), offset, 1)
                .await
                .unwrap();
        }
        assert_eq!(
            store.export_descriptor_bytes_read_for_test(),
            opened_descriptor
        );
        assert_eq!(
            store.export_policy_reads_for_test(),
            (opened_policy, opened_selection_reads)
        );
        let bytes = selected_download
            .read_chunk(budget(), 0, 16 * 1024)
            .await
            .unwrap();
        let mut selected_archive = zip::ZipArchive::new(Cursor::new(bytes)).unwrap();
        let slug: String = db
            .query_row(
                "SELECT slug FROM note_heads WHERE space_id=?1 AND note_id=?2",
                rusqlite::params![scope.space_id.as_str(), note],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(selected_archive.len(), 1);
        assert!(
            selected_archive
                .by_name(&format!("documents/{slug}.md"))
                .is_ok()
        );
        db.execute(
            "UPDATE note_heads SET title=?1,title_fold=?2 WHERE space_id=?3 AND note_id=?4",
            rusqlite::params![old_title.0, old_title.1, scope.space_id.as_str(), &note],
        )
        .unwrap();
        // Exercise the end of a published archive's seven-day window without
        // advancing the Control clock or changing the credential's validity.
        let expiring_job = jobs
            .enqueue(
                ctx.clone(),
                mutation(
                    &ctx,
                    ContentJobKind::Export {
                        notes: vec![NoteId::parse(&note).unwrap()],
                        encrypted: false,
                    },
                ),
            )
            .await
            .unwrap()
            .value;
        let expiring_job = terminal(&store, &ctx, &expiring_job).await;
        let artifact = &expiring_job.artifacts[0];
        let expires_at_ms = codec::now_unix_ms().unwrap() + 2_000;
        db.execute(
            "UPDATE archive_artifacts SET expires_at_ms=?1 WHERE space_id=?2 AND artifact_id=?3",
            rusqlite::params![expires_at_ms, scope.space_id.as_str(), artifact.as_str()],
        )
        .unwrap();
        let near_expiry = store
            .open_committed_export(ctx.clone(), artifact, async |_| {
                Err(DomainError::AccessDenied.into())
            })
            .await
            .unwrap();
        let checked = Arc::new(AtomicBool::new(false));
        let permit = store
            .authorize_export_chunk(
                &near_expiry,
                &budget(),
                &RegisteredArchiveReaders {
                    caller: ctx.clone(),
                    origin: None,
                    lease: Arc::new(WaitForArtifactExpiry {
                        expires_at_ms,
                        checked: checked.clone(),
                        calls: AtomicUsize::new(0),
                    }),
                },
            )
            .await
            .unwrap();
        let before_move = store.export_policy_reads_for_test();
        // A note move advances the Space sequence while this ZIP remains
        // valid. Both credentials share one check of its new ancestry.
        store
            .move_note(
                ctx.clone(),
                mutation(
                    &ctx,
                    MoveNote {
                        note: NoteId::parse(&note).unwrap(),
                        parent: None,
                        slug,
                    },
                ),
            )
            .await
            .unwrap();
        let (send, mut received) = tokio::sync::oneshot::channel();
        let result = store
            .handoff_export_chunk(&budget(), permit, move || {
                send.send(b'x').unwrap();
                Ok(())
            })
            .await;
        assert!(checked.load(Ordering::SeqCst));
        assert!(matches!(
            result,
            Err(PortError::Domain(DomainError::ResourceNotFound))
        ));
        assert!(matches!(
            received.try_recv(),
            Err(tokio::sync::oneshot::error::TryRecvError::Closed)
        ));
        assert_eq!(
            store.export_policy_reads_for_test(),
            (before_move.0, before_move.1 + 1)
        );
        for offset in 1..=2 {
            selected_download
                .read_chunk(budget(), offset, 1)
                .await
                .unwrap();
        }
        assert_eq!(
            store.export_policy_reads_for_test(),
            (before_move.0, before_move.1 + 2)
        );
        selected_download
    };
    let selected_reader = if let Some(other_session) = selected_caller {
        Some(Box::pin(check_selection(other_session)).await)
    } else {
        None
    };
    store
        .delete_note(
            ctx.clone(),
            mutation(
                &ctx,
                DeleteNote {
                    note: NoteId::parse(&note).unwrap(),
                    disposition: DeleteDisposition::Trash,
                },
            ),
        )
        .await
        .unwrap();
    assert!(matches!(
        download.read_chunk(budget(), 0, 1).await,
        Err(PortError::Domain(DomainError::ResourceNotFound))
    ));
    if let Some(selected) = selected_reader {
        assert!(matches!(
            selected.read_chunk(budget(), 0, 1).await,
            Err(PortError::Domain(DomainError::ResourceNotFound))
        ));
    }
    assert!(jobs.open_export(ctx.clone(), id).await.is_err());

    // A copied descriptor in an expired row must not retire the live ZIP.
    let zip_exists = || {
        std::fs::read_dir(root.root().join("staging/archives/objects"))
            .unwrap()
            .flatten()
            .any(|entry| entry.file_name().to_string_lossy().contains(id.as_str()))
    };
    assert!(zip_exists());
    assert_eq!(
        db.execute(
            "INSERT INTO archive_artifacts
         SELECT space_id, 'stale-copy',job_id,privacy_generation,-1,object_msgpack,object_namespace
         FROM archive_artifacts WHERE artifact_id=?1",
            [id.as_str()],
        )
        .unwrap(),
        1
    );
    jobs.sweep_maintenance(&stop).await.unwrap_err();
    assert!(zip_exists());

    // A malformed descriptor before a valid one must not starve other
    // expired exports on the page or uploads in a separate journal.
    db.execute(
        "UPDATE archive_artifacts SET object_msgpack=x'C1' WHERE artifact_id='stale-copy'",
        [],
    )
    .unwrap();
    db.execute(
        "UPDATE archive_artifacts SET expires_at_ms=0 WHERE artifact_id=?1",
        [id.as_str()],
    )
    .unwrap();
    db.execute(
        "UPDATE archive_uploads SET source_deadline_ms=0 WHERE artifact_id=?1",
        [input.as_str()],
    )
    .unwrap();
    jobs.sweep_maintenance(&stop).await.unwrap_err();
    assert_eq!(
        db.query_row(
            "SELECT count(*) FROM archive_uploads WHERE artifact_id=?1",
            [input.as_str()],
            |row| row.get::<_, i64>(0)
        )
        .unwrap(),
        0,
    );
    assert!(!zip_exists());
    assert_eq!(
        db.execute(
            "DELETE FROM archive_artifacts WHERE artifact_id='stale-copy'",
            [],
        )
        .unwrap(),
        1
    );
    jobs.sweep_maintenance(&stop).await.unwrap();
    assert_eq!(
        jobs.enqueue(ctx.clone(), command).await.unwrap().value.id,
        accepted.id
    );
    assert!(
        jobs.enqueue(
            ctx.clone(),
            mutation(&ctx, ContentJobKind::Import { artifact: input })
        )
        .await
        .is_err()
    );
    assert_eq!(
        db.query_row(
            "SELECT count(*) FROM archive_artifacts WHERE artifact_id=?1",
            [id.as_str()],
            |row| row.get::<_, i64>(0)
        )
        .unwrap(),
        0
    );
    assert!(
        !std::fs::read_dir(root.root().join("staging/archives/objects"))
            .unwrap()
            .flatten()
            .any(|entry| entry.file_name().to_string_lossy().contains(id.as_str()))
    );
    if entries == 201 {
        Box::pin(check_import_admission(&jobs, &store, &ctx, root)).await;
    }
    stop.cancel();
    running.await.unwrap().unwrap();
    if entries == 201 {
        Box::pin(export_with_busy_blocking_slot(
            &jobs,
            &store,
            &control_service,
            &ctx,
        ))
        .await;
    }
    if entries == 10_000 {
        Box::pin(probe_slow_cut(&jobs, &store, &ctx, root)).await;
    }
    control.close().await;
    runtime.shutdown().await.unwrap();
}

async fn import_documents(
    entries: usize,
    root: &DataRoot,
    jobs: &ArchiveJobs,
    store: &CanonicalStore,
    ctx: &SpaceContext,
) -> (ArtifactId, Mutation<ContentJobKind>, ContentJob) {
    let scope = ctx.scope();
    let valid = || {
        (0..entries).map(|index| {
            (
                format!("documents/entry-{index:05}.md"),
                format!(
                    "# Note {index}\n\nSee [[entry-{:05}]].\n",
                    (index + 1) % entries
                ),
            )
        })
    };
    if entries < 50_000 {
        let invalid = zip(valid().chain(std::iter::once((
            "../last.md".to_owned(),
            "# Forbidden\n".to_owned(),
        ))));
        let rejected = import(jobs, store, ctx, &invalid).await;
        assert_eq!(
            (rejected.state, rejected.completed_units),
            (JobState::Failed, 0)
        );
        assert_eq!(
            rejected.import_diagnostic,
            Some(ImportDiagnostic {
                reason: ValidationReason::InvalidPathComponent,
                path: None,
            })
        );
    }
    if entries == 201 {
        let invalid = zip(valid().chain(std::iter::once((
            "documents/last.md".into(),
            "---\ntitle: \"last\\0title\"\n---\n".into(),
        ))));
        let rejected = import(jobs, store, ctx, &invalid).await;
        assert_eq!(
            (rejected.state, rejected.completed_units),
            (JobState::Failed, 0)
        );
        assert_eq!(
            rejected.import_diagnostic,
            Some(ImportDiagnostic {
                reason: ValidationReason::DisallowedCodePoint,
                path: Some("documents/last.md".into()),
            })
        );
        let folders: i64 = rusqlite::Connection::open(root.canonical())
            .unwrap()
            .query_row(
                "SELECT count(*) FROM folder_heads WHERE space_id=?1 AND slug='documents'",
                [scope.space_id.as_str()],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(folders, 0);
        let rejected = import(
            jobs,
            store,
            ctx,
            &zip([
                ("first.md".into(), "# First".into()),
                ("Folder/Cafe\u{301}.TXT".into(), "private content".into()),
            ]),
        )
        .await;
        assert_eq!(rejected.completed_units, 0);
        assert_eq!(
            rejected.import_diagnostic,
            Some(ImportDiagnostic {
                reason: ValidationReason::UnsupportedArchiveEntry,
                path: Some("Folder/Café.TXT".into()),
            })
        );

        let reader = VerifiedHuman::attest(
            PrincipalId::from_bytes([90; 16]),
            GrantId::from_bytes([91; 16]),
            ctx.auth().spaces().clone(),
            false,
        );
        let reader = SpaceContext::new(
            EngineAuthContext::for_human(reader),
            scope.clone(),
            budget(),
        )
        .unwrap();
        let derived = ctx
            .auth()
            .for_agent_run(
                AgentRunId::from_bytes([92; 16]),
                scope.space_id.clone(),
                notarium_core::auth::ChatAudience::Shared,
                ctx.auth().spaces().clone(),
            )
            .unwrap();
        let derived = SpaceContext::new(derived, scope.clone(), budget()).unwrap();
        assert!(matches!(
            store.get_job(derived, rejected.id.clone()).await,
            Err(PortError::Domain(DomainError::ResourceNotFound))
        ));
        let observed = store.get_job(reader, rejected.id).await.unwrap();
        assert_eq!(observed.state, JobState::Failed);
        assert!(observed.import_diagnostic.is_none());
    }
    assert_eq!(note_count(root, scope), 0);

    let baseline = if entries == 50_000 {
        Some(sample_foreground(store.clone(), ctx.clone(), 1000).await)
    } else {
        None
    };
    let baseline_notes = if baseline.is_some() {
        note_count(root, scope)
    } else {
        0
    };
    let started = std::time::Instant::now();
    let input = jobs
        .stage_import(ctx.clone(), zip(valid()).as_slice())
        .await
        .unwrap();
    let command = mutation(
        ctx,
        ContentJobKind::Import {
            artifact: input.clone(),
        },
    );
    let accepted_job = jobs
        .enqueue(ctx.clone(), command.clone())
        .await
        .unwrap()
        .value;
    let foreground = if baseline.is_some() {
        // Bracket all 1,000 pairs with committed import progress. A sample
        // that runs into idle time cannot represent foreground load.
        let running = async |minimum| {
            tokio::time::timeout(Duration::from_secs(120), async {
                loop {
                    match store.get_job(ctx.clone(), accepted_job.id.clone()).await {
                        Ok(job)
                            if job.state == JobState::Running && job.completed_units >= minimum =>
                        {
                            break job.completed_units;
                        }
                        Ok(job) => assert!(
                            matches!(job.state, JobState::Queued | JobState::Running),
                            "import ended outside the measurement window: {:?}",
                            job.state
                        ),
                        Err(PortError::DeadlineExceeded(_) | PortError::Unavailable(_)) => {}
                        Err(err) => panic!("cannot observe active import: {err:?}"),
                    }
                    tokio::time::sleep(Duration::from_millis(25)).await;
                }
            })
            .await
            .expect("import must reach the measurement window")
        };
        let before = running(2).await;
        let during = sample_foreground(store.clone(), ctx.clone(), 1000).await;
        let after = running(0).await;
        assert!(after > before, "import made no progress during the sample");
        Some(during)
    } else {
        None
    };
    let accepted = terminal(store, ctx, &accepted_job).await;
    let elapsed = started.elapsed();
    eprintln!("import of {entries} linked notes: {elapsed:?}");
    assert_eq!(accepted.state, JobState::Succeeded);
    let remaining: i64 = rusqlite::Connection::open(root.canonical())
        .unwrap()
        .query_row(
            "SELECT count(*) FROM archive_import_sources WHERE space_id=?1 AND job_id=?2",
            rusqlite::params![scope.space_id.as_str(), accepted.id.as_str()],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(remaining, 0);
    if let (Some(baseline), Some(during)) = (baseline, foreground) {
        let memory = std::fs::read_to_string("/proc/self/status")
            .ok()
            .and_then(|status| {
                status
                    .lines()
                    .find(|line| line.starts_with("VmHWM:"))
                    .map(str::to_owned)
            });
        let wal = rusqlite::Connection::open(root.canonical())
            .unwrap()
            .query_row("PRAGMA wal_checkpoint(RESTART)", [], |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, i64>(1)?,
                    row.get::<_, i64>(2)?,
                ))
            })
            .unwrap();
        eprintln!(
            "{}",
            serde_json::json!({
                "import_notes": entries, "baseline": baseline, "during_import": during,
                "memory": memory, "restart_checkpoint": wal, "seconds": elapsed.as_secs_f64(),
            })
        );
        assert_eq!(baseline["errors"], 0);
        assert_eq!(during["errors"], 0);
        assert_eq!(baseline["read"]["errors"], 0);
        assert_eq!(during["read"]["errors"], 0);
        assert_eq!(baseline["read"]["count"], 1000);
        assert_eq!(during["read"]["count"], 1000);
        assert_eq!(
            note_count(root, scope),
            entries as i64 + baseline_notes + 1000
        );
        assert_eq!(wal.0, 0);
    } else {
        assert_eq!(note_count(root, scope), entries as i64);
    }
    (input, command, accepted)
}

fn exported_title() -> String {
    format!("{}💬\n{}", "x".repeat(80_000), "\u{1}\"\\".repeat(16_384))
}

fn escaped_threads() -> [ChatThreadId; 2] {
    [254, 255].map(|id| ChatThreadId::from_bytes([id; 16]))
}

fn check_export_contents(
    bytes: Vec<u8>,
    thread: &ChatThreadId,
    retained_body: &str,
    entries: usize,
) {
    let mut archive = zip::ZipArchive::new(Cursor::new(bytes)).unwrap();
    let mut carrier = String::new();
    archive
        .by_name("documents/entry-00000.md")
        .unwrap()
        .read_to_string(&mut carrier)
        .unwrap();
    assert!(carrier.contains("[["));
    assert!(!carrier.contains("[[entry-00001]]"));
    {
        let read_entry = |archive: &mut zip::ZipArchive<Cursor<Vec<u8>>>, name: &str| {
            let mut result = String::new();
            archive
                .by_name(name)
                .unwrap()
                .read_to_string(&mut result)
                .unwrap();
            result
        };
        assert_eq!(
            read_entry(&mut archive, ".notarium/fields/schema.yaml"),
            "# Archived field schema\n",
        );
        assert_eq!(
            read_entry(&mut archive, "archive-project/.abilities/archive-skill.md"),
            SKILL_CARRIER,
        );
        let chat = read_entry(&mut archive, &format!("chats/{thread}.jsonl"));
        let rows = chat
            .lines()
            .map(|line| serde_json::from_str::<serde_json::Value>(line).unwrap())
            .collect::<Vec<_>>();
        assert_eq!(rows.len(), 8);
        assert_eq!(rows[0]["type"], "thread");
        assert_eq!(rows[0]["version"], 1);
        assert_eq!(rows[0]["header"]["thread"], thread.as_str());
        assert!(rows[0]["header"]["title"] == exported_title());
        assert!(chat.starts_with(&serde_json::to_string(&rows[0]).unwrap()));
        assert_eq!(rows[1]["body"], retained_body);
        assert_eq!(rows[2]["parent_seq"], rows[1]["entry_seq"]);
        assert_eq!(rows[2]["kind"], "redacted");
        assert_eq!(rows[2]["body"], serde_json::Value::Null);
        assert_eq!(rows[3]["parent_seq"], rows[1]["entry_seq"]);
        assert_eq!(rows[3]["body"], "alternate branch");
        for pair in rows[3..].windows(2) {
            assert_eq!(pair[1]["parent_seq"], pair[0]["entry_seq"]);
        }
        assert_eq!(rows[4]["kind"], "model");
        assert_eq!(rows[4]["body"], retained_body);
        assert_eq!(rows[4]["tool_calls"][0]["name"], "get_note");
        assert_eq!(rows[5]["kind"], "tool");
        assert_eq!(
            rows[5]["tool_call_id"],
            CommandKey::from_bytes([42; 16]).as_str()
        );
        assert_eq!(rows[5]["tool_call_id"], rows[4]["tool_calls"][0]["id"]);
        assert_eq!(rows[5]["body"], "tool output");
        assert_eq!(rows[6]["interruption"], "Length");
        assert_eq!(rows[6]["body"], "partial answer");
        assert_eq!(rows[7]["kind"], "compaction");
        assert_eq!(rows[7]["compacts_through"], rows[1]["entry_seq"]);
        assert_eq!(rows[7]["body"], "summary");
        if entries == 201 {
            let body = "\u{1}".repeat(ChatInputBody::MAX_ENTRY_BYTES);
            for id in escaped_threads() {
                let chat = read_entry(&mut archive, &format!("chats/{id}.jsonl"));
                let mut lines = chat
                    .split_terminator('\n')
                    .map(|line| serde_json::from_str::<serde_json::Value>(line).unwrap());
                assert_eq!(lines.next().unwrap()["header"]["thread"], id.as_str());
                for seq in 1..=3 {
                    let line = lines.next().unwrap();
                    assert_eq!(line["entry_seq"], seq);
                    assert!(line["body"] == body);
                }
                assert!(lines.next().is_none());
                assert!(chat.ends_with('\n'));
            }
        }
        assert_eq!(
            archive
                .file_names()
                .filter(|name| name.as_ref().unwrap().starts_with("documents/entry-"))
                .count(),
            entries
        );
    }
}

async fn check_import_admission(
    jobs: &ArchiveJobs,
    store: &CanonicalStore,
    ctx: &SpaceContext,
    root: &DataRoot,
) {
    let initial = note_count(root, ctx.scope());
    let mut archive = zip::ZipWriter::new(Cursor::new(Vec::new()));
    let stored =
        zip::write::SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored);
    archive.start_file("budget/first.md", stored).unwrap();
    archive.write_all(b"# First").unwrap();
    archive.start_file("budget/last.md", stored).unwrap();
    archive.write_all(b"# ").unwrap();
    archive
        .write_all(&vec![
            b'a';
            notarium_core::document::MAX_NOTE_TITLE_BYTES + 1
        ])
        .unwrap();
    let bytes = archive.finish().unwrap().into_inner();
    let job = import(jobs, store, ctx, &bytes).await;
    assert_eq!((job.state, job.completed_units), (JobState::Failed, 0));
    assert_eq!(
        job.import_diagnostic.unwrap().reason,
        ValidationReason::TitleTooLong
    );
    assert_eq!(note_count(root, ctx.scope()), initial);
    for (path, body) in [
        ("budget/Index.md", "# Reserved"),
        ("budget/.Abilities/unsafe.md", "# Reserved"),
        (".PROJECT-abilities/unsafe.md", "# Reserved"),
        ("budget/profile.md", "---\nclass: profile\n---\n# Profile"),
        (
            "budget/memory.md",
            "---\nclass: agent-memory\n---\n# Memory",
        ),
    ] {
        let job = import(
            jobs,
            store,
            ctx,
            &zip([
                ("budget/first.md".into(), "# First".into()),
                (path.into(), body.into()),
            ]),
        )
        .await;
        assert_eq!((job.state, job.completed_units), (JobState::Failed, 0));
        assert_eq!(job.import_diagnostic.unwrap().path.as_deref(), Some(path));
        assert_eq!(note_count(root, ctx.scope()), initial);
    }
    let db = rusqlite::Connection::open(root.canonical()).unwrap();
    assert_eq!(
        db.query_row(
            "SELECT count(*) FROM folder_heads WHERE slug='budget'",
            [],
            |row| row.get::<_, i64>(0)
        )
        .unwrap(),
        0
    );

    // Each note fits the configured writer capacity on its own.
    let body = |name: &str, len| {
        let mut data = vec![0; len];
        blake3::Hasher::new()
            .update(name.as_bytes())
            .finalize_xof()
            .fill(&mut data);
        let text: String = data
            .into_iter()
            .map(|b| char::from(b'a' + b % 16))
            .collect();
        format!("# {name}\n\n{text}")
    };
    let mut notes = Vec::new();
    for slug in ["writer-a", "writer-b"] {
        let carrier = body(slug, 5000);
        assert!(
            (2049..=4096).contains(
                &store
                    .prepare_blob(carrier.as_bytes())
                    .unwrap()
                    .compressed_size()
            )
        );
        notes.push((format!("{slug}.md"), carrier));
    }
    let job = import(jobs, store, ctx, &zip(notes)).await;
    assert_eq!((job.state, job.completed_units), (JobState::Succeeded, 2));
    let oversized = body("writer-limit", 16_000);
    assert!(
        store
            .prepare_blob(oversized.as_bytes())
            .unwrap()
            .compressed_size()
            > 4096
    );
    let job = import(
        jobs,
        store,
        ctx,
        &zip([("writer-limit.md".into(), oversized)]),
    )
    .await;
    assert_eq!((job.state, job.completed_units), (JobState::Failed, 0));
    assert_eq!(
        job.import_diagnostic.unwrap().reason,
        ValidationReason::BudgetExceeded
    );

    // Preflight must bind an existing folder before checking its children.
    let job = import(
        jobs,
        store,
        ctx,
        &zip([("reuse/Seed.md".into(), "# Seed".into())]),
    )
    .await;
    assert_eq!((job.state, job.completed_units), (JobState::Succeeded, 2));
    let before = note_count(root, ctx.scope());
    let job = import(
        jobs,
        store,
        ctx,
        &zip([
            ("early.md".into(), "# Early".into()),
            ("reuse/Seed.md".into(), "# Duplicate".into()),
        ]),
    )
    .await;
    assert_eq!((job.state, job.completed_units), (JobState::Failed, 0));
    let failure = job.import_diagnostic.unwrap();
    assert_eq!(failure.reason, ValidationReason::ArchivePathConflict);
    assert_eq!(failure.path.as_deref(), Some("reuse/Seed.md"));
    assert_eq!(note_count(root, ctx.scope()), before);

    // Hidden Profile note collisions during ZIP import must fail closed without
    // exposing `ArchivePathConflict` or the entry path in `import_diagnostic`
    // to a Space-wide DirectHuman who lacks Profile read access, while a visible
    // collision later in the archive still reports `ArchivePathConflict` and an
    // owner with Profile access still observes `ArchivePathConflict`.
    // Use `a-secret-profile` so `ORDER BY key` places it strictly BEFORE `reuse`
    // on page 1, proving cross-page deferral across folder binding into page 2.
    store
        .create_note(
            ctx.clone(),
            mutation(
                ctx,
                CreateNote {
                    folder_page: false,
                    note: NoteId::from_bytes(codec::ordered_id_16().unwrap()),
                    parent: None,
                    slug: "a-secret-profile".into(),
                    class: notarium_core::classes::DocClass::Profile,
                    carrier: "# Secret Profile\n".into(),
                },
            ),
        )
        .await
        .unwrap();
    let without_profile = without_class(ctx, notarium_core::classes::DocClass::Profile);
    let before_hidden = note_count(root, ctx.scope());
    for entries in [
        vec![("a-secret-profile.md".into(), "# Probe\n".into())],
        vec![(
            "a-secret-profile.md/child.md".into(),
            "# Probe Dir\n".into(),
        )],
    ] {
        let job = import(jobs, store, &without_profile, &zip(entries)).await;
        assert_eq!((job.state, job.completed_units), (JobState::Failed, 0));
        assert!(
            job.import_diagnostic.is_none(),
            "hidden Profile collision must not leak path diagnostic: {:?}",
            job.import_diagnostic
        );
        assert_eq!(note_count(root, ctx.scope()), before_hidden);
    }
    let cross_page = import(
        jobs,
        store,
        &without_profile,
        &zip([
            ("a-secret-profile.md".into(), "# Hidden Probe\n".into()),
            ("reuse/Seed.md".into(), "# Visible Conflict\n".into()),
        ]),
    )
    .await;
    assert_eq!(
        (cross_page.state, cross_page.completed_units),
        (JobState::Failed, 0)
    );
    let cross_diag = cross_page.import_diagnostic.unwrap();
    assert_eq!(cross_diag.reason, ValidationReason::ArchivePathConflict);
    assert_eq!(cross_diag.path.as_deref(), Some("reuse/Seed.md"));
    assert_eq!(note_count(root, ctx.scope()), before_hidden);

    for (entries, expected_path) in [
        (
            vec![("a-secret-profile.md".into(), "# Owner Probe\n".into())],
            "a-secret-profile.md",
        ),
        (
            vec![(
                "a-secret-profile.md/child.md".into(),
                "# Owner Dir\n".into(),
            )],
            "a-secret-profile.md",
        ),
    ] {
        let job = import(jobs, store, ctx, &zip(entries)).await;
        assert_eq!((job.state, job.completed_units), (JobState::Failed, 0));
        let diag = job.import_diagnostic.unwrap();
        assert_eq!(diag.reason, ValidationReason::ArchivePathConflict);
        assert_eq!(diag.path.as_deref(), Some(expected_path));
        assert_eq!(note_count(root, ctx.scope()), before_hidden);
    }

    check_imported_lifecycle_boundary(jobs, store, ctx, &db).await;
}

async fn check_pinned_source_cleanup(
    jobs: &ArchiveJobs,
    store: &CanonicalStore,
    ctx: &SpaceContext,
    root: &DataRoot,
) {
    use notarium_canonical::peers::{
        archive_import::ArchiveObjectKind, archive_uploads::AbandonedArchiveUpload,
    };

    let input = zip([("shared.md".into(), "# Shared".into())]);
    let artifact = jobs
        .stage_import(ctx.clone(), input.as_slice())
        .await
        .unwrap();
    let mut queued = Vec::new();
    for _ in 0..2 {
        let kind = ContentJobKind::Import {
            artifact: artifact.clone(),
        };
        let job = jobs
            .enqueue(ctx.clone(), mutation(ctx, kind))
            .await
            .unwrap();
        queued.push(job.value);
    }

    // A stale cleanup callback cannot erase the locators of either queued import.
    let db = rusqlite::Connection::open(root.canonical()).unwrap();
    let namespace: Vec<u8> = db
        .query_row(
            "SELECT object_namespace FROM archive_uploads
             WHERE artifact_id=?1 AND state='pinned'",
            [artifact.as_str()],
            |row| row.get(0),
        )
        .unwrap();
    let namespace = ContentDigest::from_bytes(namespace.try_into().unwrap());
    store
        .finish_archive_upload_cleanup(
            &budget(),
            AbandonedArchiveUpload {
                scope: ctx.scope().clone(),
                id: artifact.clone(),
                namespace,
                bytes: input.len() as u64,
                kind: ArchiveObjectKind::Source,
            },
        )
        .await
        .unwrap();
    let locators = || {
        db.query_row(
            "SELECT count(*) FROM archive_import_sources WHERE space_id=?1 AND artifact_id=?2",
            [ctx.scope().space_id.as_str(), artifact.as_str()],
            |row| row.get::<_, i64>(0),
        )
        .unwrap()
    };
    assert_eq!(locators(), queued.len() as i64);
    while let Some(job) = queued.pop() {
        let cancel = CancelJob {
            job: job.id,
            expected_lease: job.lease,
        };
        store
            .cancel_job(ctx.clone(), mutation(ctx, cancel))
            .await
            .unwrap();
        assert_eq!(locators(), queued.len() as i64);
    }

    // The bad generation sorts ahead of 16 abandoned attempts. Leave both
    // its journal state and its file alone while reclaiming the full backlog.
    db.execute(
        "UPDATE archive_uploads SET created_at_ms=0,source_deadline_ms=0,object_bytes=68719476737
         WHERE artifact_id=?1",
        [artifact.as_str()],
    )
    .unwrap();
    for value in 1..=16 {
        let id = ArtifactId::from_bytes([value; 16]);
        store
            .reserve_archive_source_upload(ctx, id.clone(), 1, namespace)
            .await
            .unwrap();
        db.execute(
            "UPDATE archive_uploads SET created_at_ms=1,source_deadline_ms=0 WHERE artifact_id=?1",
            [id.as_str()],
        )
        .unwrap();
    }
    let stop = Cancellation::default();
    assert_eq!(
        jobs.sweep_maintenance(&stop).await,
        Err(DomainError::validation(ValidationReason::InvalidLimit).into())
    );
    assert_eq!(
        db.query_row(
            "SELECT count(*) FROM archive_uploads WHERE created_at_ms=1",
            [],
            |row| row.get::<_, i64>(0)
        )
        .unwrap(),
        0
    );
    let source = std::fs::read_dir(root.root().join("staging/archives/objects"))
        .unwrap()
        .flatten()
        .find(|entry| {
            entry
                .file_name()
                .to_string_lossy()
                .ends_with(artifact.as_str())
        })
        .unwrap();
    assert_eq!(std::fs::read(source.path()).unwrap(), input);
    assert_eq!(
        db.execute(
            "UPDATE archive_uploads SET object_bytes=?1 WHERE artifact_id=?2 AND state='pinned'",
            rusqlite::params![input.len() as i64, artifact.as_str()],
        )
        .unwrap(),
        1
    );
    jobs.sweep_maintenance(&stop).await.unwrap();
}

async fn check_imported_lifecycle_boundary(
    jobs: &ArchiveJobs,
    store: &CanonicalStore,
    ctx: &SpaceContext,
    db: &rusqlite::Connection,
) {
    // A new note exactly at the title limit must survive later lifecycle edits.
    let carrier = format!(
        "# {}a",
        "漢".repeat(notarium_core::document::MAX_NOTE_TITLE_BYTES / 3)
    );
    let mut archive = zip::ZipWriter::new(Cursor::new(Vec::new()));
    archive
        .start_file(
            "boundary.md",
            zip::write::SimpleFileOptions::default()
                .compression_method(zip::CompressionMethod::Stored),
        )
        .unwrap();
    archive.write_all(carrier.as_bytes()).unwrap();
    let job = import(jobs, store, ctx, &archive.finish().unwrap().into_inner()).await;
    assert_eq!((job.state, job.completed_units), (JobState::Succeeded, 1));
    let (id, revision): (String, String) = db
        .query_row(
            "SELECT note_id, head_rev_id FROM note_heads WHERE space_id=?1 AND slug='boundary'",
            [ctx.scope().space_id.as_str()],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    let id = NoteId::parse(&id).unwrap();
    let mut current = RevisionId::parse(&revision).unwrap();
    for (disposition, expected) in [
        (None, Lifecycle::Active),
        (Some(DeleteDisposition::Trash), Lifecycle::Trashed),
        (Some(DeleteDisposition::Restore), Lifecycle::Active),
    ] {
        if let Some(disposition) = disposition {
            current = store
                .delete_note(
                    ctx.clone(),
                    mutation(
                        ctx,
                        DeleteNote {
                            note: id.clone(),
                            disposition,
                        },
                    ),
                )
                .await
                .unwrap()
                .value
                .revision;
        }
        let snapshot = store
            .get_note(
                ctx.clone(),
                GetNote {
                    note: id.clone(),
                    revision: Some(current.clone()),
                    causal: CausalBasis::Exact(ReceiptSet::default()),
                },
            )
            .await
            .unwrap();
        assert_eq!(snapshot.document.lifecycle(), expected);
        assert_eq!(
            snapshot.document.explicit_read(ctx.auth()).unwrap(),
            carrier
        );
    }
}

async fn source_upload_admission_precedes_read(
    jobs: &Arc<ArchiveJobs>,
    ctx: &SpaceContext,
    root: &DataRoot,
) {
    use tokio::io::AsyncWriteExt;

    let work = root.root().join("staging/archives/work");
    // The completed exports must already have released their scratch files.
    assert_eq!(std::fs::read_dir(&work).unwrap().count(), 0);
    let (dropped, cancelled) = tokio::sync::oneshot::channel();
    let (release, stalled) = std::sync::mpsc::channel();
    let uploads = tokio::task::spawn_blocking({
        let jobs = jobs.clone();
        let ctx = ctx.clone();
        let work = work.clone();
        move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .max_blocking_threads(1)
                .enable_all()
                .build()
                .unwrap();
            runtime.block_on(async {
                let (mut first, first_input) = tokio::io::duplex(1);
                let (mut second, second_input) = tokio::io::duplex(1);
                let mut blocking = tokio::task::JoinSet::new();
                let mut first_ctx = ctx.clone();
                first_ctx.budget.cancellation = Cancellation::default();
                let cancel_first = first_ctx.budget.cancellation.clone();
                let mut first_job = Box::pin(jobs.stage_import(first_ctx, first_input));
                tokio::select! {
                    result = &mut first_job => panic!("first ended early: {result:?}"),
                    result = jobs.stage_import(ctx.clone(), second_input) => panic!("second ended early: {result:?}"),
                    () = async {
                        while std::fs::read_dir(&work).unwrap()
                            .filter(|entry| entry.as_ref().unwrap().path().join("source.zip").exists())
                            .count() < 2 {
                            tokio::time::sleep(Duration::from_millis(5)).await;
                        }
                        blocking.spawn_blocking(move || {
                            stalled.recv_timeout(Duration::from_secs(15)).unwrap()
                        });
                        // The second byte fits only after the first read has queued a write.
                        first.write_all(b"ab").await.unwrap();
                        second.write_all(b"ab").await.unwrap();
                    } => (),
                };
                // Drop the second request and explicitly cancel the first.
                // Neither path can wait for cleanup on the occupied thread.
                cancel_first.cancel();
                let result = tokio::time::timeout(Duration::from_secs(2), first_job)
                    .await.expect("cancellation waited for blocked scratch cleanup");
                assert!(matches!(result, Err(PortError::Cancelled(_))));
                dropped.send(()).unwrap();
                blocking.join_all().await;
            });
        }
    });
    cancelled.await.unwrap();
    let mut third = Cursor::new(b"private".as_slice());
    assert!(matches!(
        jobs.stage_import(ctx.clone(), &mut third).await,
        Err(PortError::Domain(DomainError::ValidationFailed { diagnostic }))
            if diagnostic.reason == ValidationReason::BudgetExceeded
    ));
    assert_eq!(third.position(), 0);
    assert_eq!(std::fs::read_dir(&work).unwrap().count(), 2);
    for entry in std::fs::read_dir(&work).unwrap() {
        let lock = std::fs::File::open(entry.unwrap().path().join(".owner")).unwrap();
        assert!(matches!(
            lock.try_lock(),
            Err(std::fs::TryLockError::WouldBlock)
        ));
    }
    release.send(()).unwrap();
    uploads.await.unwrap();
}

async fn stage_import_shares_the_upload_deadline(
    jobs: &ArchiveJobs,
    ctx: &SpaceContext,
    clock: &Arc<TestClock>,
    root: &DataRoot,
) {
    use tokio::io::AsyncWriteExt;

    let mut ctx = ctx.clone();
    ctx.budget.remaining = Duration::from_millis(500);
    let (mut sender, input) = tokio::io::duplex(1);
    let stream = async {
        // The second byte cannot enter the pipe until the worker has polled
        // the first read, after its initial authority check.
        sender
            .write_all(b"ab")
            .await
            .expect("upload reached the input");
        tokio::time::sleep(Duration::from_millis(300)).await;
        clock.delay_once_ms.store(300, Ordering::SeqCst);
        sender.shutdown().await.unwrap();
    };
    let (result, ()) = tokio::join!(jobs.stage_import(ctx, input), stream);
    assert_eq!(
        clock.delay_once_ms.load(Ordering::SeqCst),
        0,
        "the second authority check must run"
    );
    assert!(matches!(result, Err(PortError::DeadlineExceeded(_))));
    let db = rusqlite::Connection::open(root.canonical()).unwrap();
    let pinned: i64 = db
        .query_row(
            "SELECT count(*) FROM archive_uploads WHERE object_kind='input' AND state='pinned'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(pinned, 0);
}

async fn open_export_during_stalled_fsck(
    jobs: &Arc<ArchiveJobs>,
    mut ctx: SpaceContext,
    artifact: &ArtifactId,
    root: &DataRoot,
) -> ArchiveDownload {
    struct StalledSource {
        started: Option<tokio::sync::oneshot::Sender<()>>,
        release: std::sync::mpsc::Receiver<()>,
    }
    impl Read for StalledSource {
        fn read(&mut self, _out: &mut [u8]) -> std::io::Result<usize> {
            if let Some(started) = self.started.take() {
                let _ = started.send(());
                let _ = self.release.recv();
            }
            Ok(0)
        }
    }
    impl Seek for StalledSource {
        fn seek(&mut self, _from: SeekFrom) -> std::io::Result<u64> {
            Ok(0)
        }
    }
    let start = || {
        let (started, reading) = tokio::sync::oneshot::channel();
        let (release, wait) = std::sync::mpsc::channel();
        let keys = root.keyring();
        let budget = budget();
        let cancel = budget.cancellation.clone();
        let call = tokio::spawn(async move {
            run_fsck(
                MaintenanceContext {
                    authority: ServiceAuthority::admit(ServicePurpose::Fsck),
                    budget,
                },
                FsckInput::Archive(ArchiveInput::with_length(
                    StalledSource {
                        started: Some(started),
                        release: wait,
                    },
                    4096,
                )),
                &keys,
                BackupOptions::default(),
            )
            .await
        });
        (reading, cancel, release, call)
    };
    // Occupy all four read worker slots before opening an export to prove
    // export admission is independent of saturated archive-maintenance reads.
    let mut readies = Vec::new();
    let mut cancels = Vec::new();
    let mut releases = Vec::new();
    let mut calls = Vec::new();
    for _ in 0..4 {
        let (ready, cancel, release, call) = start();
        readies.push(ready);
        cancels.push(cancel);
        releases.push(release);
        calls.push(call);
    }
    for ready in readies {
        ready.await.unwrap();
    }
    for cancel in &cancels {
        cancel.cancel();
    }
    for call in calls {
        assert!(matches!(call.await.unwrap(), Err(PortError::Cancelled(_))));
    }
    ctx.budget = budget();
    ctx.budget.remaining = Duration::from_secs(2);
    let opened = jobs.open_export(ctx, artifact).await;
    drop(releases);
    opened.expect("opening an export has its own read admission")
}

async fn probe_slow_cut(
    jobs: &ArchiveJobs,
    store: &CanonicalStore,
    ctx: &SpaceContext,
    root: &DataRoot,
) {
    use notarium_canonical::ArchiveJobClass;
    use notarium_canonical::peers::archive_export::ExportData;

    let note = NoteId::from_bytes(codec::ordered_id_16().unwrap());
    let carrier = format!(
        "# Slow sink\n\n{}",
        "A bounded carrier line.\n".repeat(16_000)
    );
    let digest = notarium_syntax::content_digest(&carrier);
    store
        .create_note(
            ctx.clone(),
            mutation(
                ctx,
                CreateNote {
                    folder_page: false,
                    note: note.clone(),
                    parent: None,
                    slug: "slow-sink".into(),
                    class: notarium_core::classes::DocClass::UserDoc,
                    carrier,
                },
            ),
        )
        .await
        .unwrap();
    let queued = jobs
        .enqueue(
            ctx.clone(),
            mutation(ctx, ContentJobKind::ExportSpace { encrypted: false }),
        )
        .await
        .unwrap()
        .value;
    let claimed = store
        .claim_next_archive_job(
            &budget(),
            ctx.scope(),
            "checkpoint-probe",
            Duration::from_secs(30),
            ArchiveJobClass::Export,
        )
        .await
        .unwrap()
        .unwrap();
    assert_eq!(claimed.job.id, queued.id);
    let began = std::time::Instant::now();
    let cut = store.capture_archive_export(ctx, &claimed).await.unwrap();
    let capture = began.elapsed();
    let snapshot = cut.snapshot_elapsed;
    assert!(snapshot < Duration::from_millis(50));
    assert_eq!(
        cut.entries
            .iter()
            .filter(|entry| entry.path.starts_with("documents/entry-"))
            .count(),
        9_999,
    );
    assert!(cut.entries.iter().any(|entry| {
        entry.path == "slow-sink.md"
            && matches!(entry.data, ExportData::Blob(hash) if hash == digest)
    }));
    let (sink, mut output) = tokio::sync::mpsc::channel(1);
    let call = budget();
    let cancel = call.cancellation.clone();
    let store_for_copy = store.clone();
    let hold = cut.hold_id.clone();
    let scope = ctx.scope().clone();
    let streaming = tokio::spawn(async move {
        store_for_copy
            .stream_held_blob(&call, &hold, &scope, digest, &sink)
            .await
    });
    assert!(output.recv().await.is_some());
    assert!(!streaming.is_finished());
    store
        .delete_note(
            ctx.clone(),
            mutation(
                ctx,
                DeleteNote {
                    note,
                    disposition: DeleteDisposition::Trash,
                },
            ),
        )
        .await
        .unwrap();
    assert!(
        store
            .check_export_generation(&budget(), ctx.scope(), cut.generation)
            .await
            .is_err()
    );

    let image = root.canonical();
    let (passive, restart) = tokio::task::spawn_blocking(move || {
        let db = rusqlite::Connection::open(image).unwrap();
        let check = |sql| {
            db.query_row(sql, [], |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, i64>(1)?,
                    row.get::<_, i64>(2)?,
                ))
            })
            .unwrap()
        };
        (
            check("PRAGMA wal_checkpoint(PASSIVE)"),
            check("PRAGMA wal_checkpoint(RESTART)"),
        )
    })
    .await
    .unwrap();
    assert_eq!(passive.1, passive.2);
    assert_eq!(restart.0, 0);
    assert_eq!(restart.1, restart.2);
    cancel.cancel();
    drop(output);
    assert!(streaming.await.unwrap().is_err());
    cut.release().await.unwrap();
    eprintln!(
        "10k export capture complete {capture:?}, SQL {snapshot:?}, WAL passive {passive:?}, restart {restart:?}"
    );
}

const SKILL_CARRIER: &str = "---\nclass: skill\nkind: skill\nname: archive-skill\ndescription: Archive test\n---\n# Archive skill\n";

async fn seed_archive_sections(
    store: &CanonicalStore,
    ctx: &SpaceContext,
    include_escaped: bool,
) -> (ChatThreadId, String) {
    use notarium_canonical::{CreateFolderSpec, UpdateSpaceSchema};
    use notarium_core::classes::DocClass;

    let owner = ctx.auth().principal().clone();
    let space = &ctx.scope().space_id;
    let project = FolderId::from_bytes(codec::ordered_id_16().unwrap());
    let entrypoint = NoteId::from_bytes(codec::ordered_id_16().unwrap());
    store
        .update_space_schema(
            ctx.clone(),
            mutation(
                ctx,
                UpdateSpaceSchema {
                    schema_note: NoteId::from_bytes(codec::ordered_id_16().unwrap()),
                    parent: None,
                    slug: "export-schema".into(),
                    carrier: "# Archived field schema\n".into(),
                    schema: Default::default(),
                    expected_schema_revision: None,
                },
            ),
        )
        .await
        .unwrap();
    store
        .create_folder(CreateFolderSpec {
            scope: ctx.scope().clone(),
            active_epoch: store.read_space(space).await.unwrap().active_epoch,
            folder_id: project.clone(),
            parent: None,
            slug: "archive-project".into(),
            display_name: "Archive project".into(),
            is_project: true,
            project_slug: Some("archive-project".into()),
            actor: owner.clone(),
            timestamp: None,
        })
        .await
        .unwrap();
    store
        .create_note_at(
            ctx.clone(),
            mutation(
                ctx,
                CreateNoteAt {
                    folder_page: false,
                    note: entrypoint,
                    destination: NoteDestination::EnsureSuffix {
                        base: Some(project),
                        suffix: ".abilities".to_owned(),
                    },
                    class: DocClass::Skill,
                    slug: "archive-skill".into(),
                    carrier: SKILL_CARRIER.into(),
                },
            ),
        )
        .await
        .unwrap();

    let create = async |thread, title| {
        store
            .create_chat(
                ctx.clone(),
                mutation(
                    ctx,
                    CreateChat {
                        thread,
                        kind: ChatThreadKind::Personal,
                        owner: owner.clone(),
                        project_folder: None,
                        title,
                    },
                ),
            )
            .await
            .unwrap();
    };
    let thread = ChatThreadId::from_bytes(codec::ordered_id_16().unwrap());
    create(thread.clone(), exported_title()).await;
    let retained = "A staged chat body with a quote \" and a newline.\n".repeat(800);
    assert!(retained.len() as u64 > ChatInputBody::INLINE_MAX_BYTES);
    let append = |parent, body| {
        mutation(
            ctx,
            AppendChat {
                thread: thread.clone(),
                parent,
                kind: ChatEntryKind::Human,
                body,
                tool_calls: Vec::new(),
                compacts_through: None,
                egress_delta: None,
                interruption: None,
                proposed_diff: None,
                proposed_effect: None,
                referenced_notes: Vec::new(),
                tainted: false,
            },
        )
    };
    if include_escaped {
        // Six valid turns in adjacent files expand to over 9 MiB of JSONL.
        for id in escaped_threads() {
            create(id.clone(), "Escaped chat".into()).await;
            let mut parent = ThreadEntrySeq::ZERO;
            for _ in 0..3 {
                let body = "\u{1}".repeat(ChatInputBody::MAX_ENTRY_BYTES);
                let mut request = append(parent, ChatInputBody::Text(body));
                request.input.thread = id.clone();
                parent = store
                    .append_chat(ctx.clone(), request)
                    .await
                    .unwrap()
                    .value
                    .seq;
            }
        }
    }
    let parent = store
        .append_chat(
            ctx.clone(),
            append(ThreadEntrySeq::ZERO, ChatInputBody::Text(retained.clone())),
        )
        .await
        .unwrap()
        .value
        .seq;
    let removed = store
        .append_chat(
            ctx.clone(),
            append(parent, ChatInputBody::Text("removed body".into())),
        )
        .await
        .unwrap()
        .value
        .seq;
    store
        .fork_chat(
            ctx.clone(),
            mutation(
                ctx,
                ForkChat {
                    thread: thread.clone(),
                    parent,
                },
            ),
        )
        .await
        .unwrap();
    let alternate = store
        .append_chat(
            ctx.clone(),
            append(parent, ChatInputBody::Text("alternate branch".into())),
        )
        .await
        .unwrap()
        .value
        .seq;
    let head = store
        .read_chat(
            ctx.clone(),
            ChatRead {
                thread: thread.clone(),
                leaf: alternate,
                before: None,
                after: None,
                max_entries: PageLimit::new(1).unwrap(),
            },
        )
        .await
        .unwrap()
        .thread
        .revision;
    store
        .redact_chat_entry(
            ctx.clone(),
            mutation(
                ctx,
                RedactChatEntry {
                    thread: thread.clone(),
                    entry: removed,
                    expected_thread_revision: head,
                },
            ),
        )
        .await
        .unwrap();

    // Both the inline and CAS-backed model envelopes must become structured
    // JSONL entries, with call identities and the compaction boundary intact.
    let run = AgentRunId::from_bytes(codec::ordered_id_16().unwrap());
    let agent = ctx
        .auth()
        .for_agent_run(
            run.clone(),
            space.clone(),
            notarium_core::auth::ChatAudience::Personal,
            ctx.auth().spaces().clone(),
        )
        .unwrap();
    let agent = SpaceContext::new(agent, ctx.scope().clone(), budget()).unwrap();
    assert_eq!(
        store
            .claim_active_run(
                agent.clone(),
                ClaimChatRun {
                    thread: thread.clone(),
                    run: run.clone(),
                    expected_leaf: alternate,
                    previous_run: None,
                },
            )
            .await
            .unwrap(),
        ClaimChatRunOutcome::Claimed,
    );
    let call_id = CommandKey::from_bytes([42; 16]);
    let mut model = append(alternate, ChatInputBody::Text(retained.clone()));
    model.input.kind = ChatEntryKind::Model;
    model.input.tool_calls.push(ProviderToolCall {
        id: ProviderToolCallId::new(call_id.to_string()).unwrap(),
        name: "get_note".into(),
        arguments: Default::default(),
    });
    let model = store.append_chat(agent.clone(), model).await.unwrap().value;
    assert!(matches!(model.body, ChatBody::Blob(_)));
    let mut tool = append(model.seq, ChatInputBody::Text("tool output".into()));
    tool.input.kind = ChatEntryKind::Tool { call_id };
    let tool = store.append_chat(agent.clone(), tool).await.unwrap().value;
    let mut partial = append(tool.seq, ChatInputBody::Text("partial answer".into()));
    partial.input.kind = ChatEntryKind::Model;
    partial.input.interruption = Some(CompletionFinish::Length);
    let partial = store
        .append_chat(agent.clone(), partial)
        .await
        .unwrap()
        .value;
    let mut summary = append(partial.seq, ChatInputBody::Text("summary".into()));
    summary.input.kind = ChatEntryKind::Compaction;
    summary.input.compacts_through = Some(parent);
    agent
        .auth()
        .taint()
        .mark_bits(notarium_core::auth::TAINT_SECRET_CONTENT);
    store.append_chat(agent.clone(), summary).await.unwrap();
    assert_eq!(
        store
            .finish_run_if_queue_empty(
                agent,
                ChatRunRequest {
                    thread: thread.clone(),
                    expected_run: run,
                },
            )
            .await
            .unwrap()
            .outcome,
        FinishChatRunOutcome::Cleared,
    );
    (thread, retained)
}

#[tokio::test]
async fn content_job_port_shared_space_foreign_chats_and_chunked_streaming() {
    use notarium_core::{
        auth::SpaceKind, classes::DocClass, query::ReadRequest, receipt::AccountCommandIdentity,
    };

    let root = FixtureRoot(DataRoot::new(std::env::temp_dir().join(format!(
        "notarium-archive-port-{}",
        codec::new_prefixed_hex_id("jobs-").unwrap()
    ))));
    std::fs::create_dir_all(root.0.root().join("v1")).unwrap();
    let installation = InstallationId::from_bytes([0x61; 16]);
    let control = ControlStore::sqlite(&root.0).await.unwrap();
    rusqlite::Connection::open(root.0.control()).unwrap().execute(
        "INSERT INTO v1_storage_epoch(singleton, epoch_version, state, installation_id) VALUES(1,1,'ready',?1)",
        [installation.as_str()],
    ).unwrap();
    let (store, runtime) = CanonicalRuntime::open(CanonicalConfig::local_default(
        installation.clone(),
        root.0.clone(),
    ))
    .await
    .unwrap();
    let password = codec::new_prefixed_hex_id("port-test-").unwrap();
    let clock = Arc::new(TestClock {
        now: AtomicI64::new(SystemClock.now_ms().unwrap()),
        delay_once_ms: AtomicU64::new(0),
    });
    let registry = Arc::new(TestRegistry {
        clock: clock.clone(),
        handoff_probe: Mutex::new(None),
    });
    let control_service = Arc::new(
        ControlService::open(
            control.clone(),
            Arc::new(store.clone()),
            registry,
            clock,
            ControlConfig {
                authentication: AuthenticationMode::Password,
                resource_uri: "https://notarium.example/".into(),
                max_auth_spaces: 10,
                schedule_limits: notarium_core::ports::control::RunLimits::HARD_CEILING,
            },
            budget(),
        )
        .await
        .unwrap(),
    );
    let bootstrap = control_service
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
                username: "owner".into(),
                email: None,
                display_name: "Owner".into(),
                password: Some(SecretString::new(password)),
            },
        )
        .await
        .unwrap();
    let session = bootstrap.session.unwrap();
    let account = bootstrap.account;
    let resolve_account = async || {
        control_service
            .resolve(PreAuthContext {
                budget: budget(),
                evidence: AuthEvidence::new(
                    AuthEvidenceKind::Session,
                    session.token.expose().into(),
                )
                .with_human_management()
                .with_ability_write(),
            })
            .await
            .unwrap()
    };
    let shared_id = SpaceId::from_bytes(codec::ordered_id_16().unwrap());
    control_service
        .create_space(
            AccountContext::new(resolve_account().await, budget()),
            AccountMutation {
                identity: AccountCommandIdentity {
                    actor: account.id.clone(),
                    owner: account.id.clone(),
                    key: CommandKey::from_bytes(codec::ordered_id_16().unwrap()),
                    hash: ContentDigest::from_bytes([0; 32]),
                    expected: account.revision,
                },
                input: CreateSpace {
                    id: shared_id.clone(),
                    kind: SpaceKind::Shared,
                    name: "Shared Archive".into(),
                },
            },
        )
        .await
        .unwrap();
    let shared_scope = store.read_space(&shared_id).await.unwrap().scope;
    let owner_ctx =
        SpaceContext::new(resolve_account().await, shared_scope.clone(), budget()).unwrap();

    // Seed another member's private Personal chat inside the same Shared Space:
    // ExportSpace by `owner` must succeed and omit the foreign personal chat.
    let other_member = PrincipalId::from_bytes([0x62; 16]);
    let other_grant = owner_ctx.auth().spaces()[&shared_id].clone();
    let other_auth = EngineAuthContext::for_human(VerifiedHuman::attest(
        other_member.clone(),
        GrantId::from_bytes([0x63; 16]),
        std::collections::BTreeMap::from([(shared_id.clone(), other_grant)]),
        true,
    ));
    let other_ctx = SpaceContext::new(other_auth, shared_scope.clone(), budget()).unwrap();
    let foreign_thread = ChatThreadId::from_bytes(codec::ordered_id_16().unwrap());
    store
        .create_chat(
            other_ctx.clone(),
            mutation(
                &other_ctx,
                CreateChat {
                    thread: foreign_thread.clone(),
                    kind: ChatThreadKind::Personal,
                    owner: other_member.clone(),
                    project_folder: None,
                    title: "Foreign Secret Chat".into(),
                },
            ),
        )
        .await
        .unwrap();
    store
        .append_chat(
            other_ctx.clone(),
            mutation(
                &other_ctx,
                AppendChat {
                    thread: foreign_thread.clone(),
                    parent: ThreadEntrySeq::ZERO,
                    kind: ChatEntryKind::Human,
                    body: ChatInputBody::Text("private foreign body".into()),
                    tool_calls: Vec::new(),
                    compacts_through: None,
                    egress_delta: None,
                    interruption: None,
                    proposed_diff: None,
                    proposed_effect: None,
                    referenced_notes: Vec::new(),
                    tainted: false,
                },
            ),
        )
        .await
        .unwrap();
    let own_thread = ChatThreadId::from_bytes(codec::ordered_id_16().unwrap());
    store
        .create_chat(
            owner_ctx.clone(),
            mutation(
                &owner_ctx,
                CreateChat {
                    thread: own_thread.clone(),
                    kind: ChatThreadKind::Personal,
                    owner: account.id.clone(),
                    project_folder: None,
                    title: "Owner Chat".into(),
                },
            ),
        )
        .await
        .unwrap();
    store
        .append_chat(
            owner_ctx.clone(),
            mutation(
                &owner_ctx,
                AppendChat {
                    thread: own_thread.clone(),
                    parent: ThreadEntrySeq::ZERO,
                    kind: ChatEntryKind::Human,
                    body: ChatInputBody::Text("owner message".into()),
                    tool_calls: Vec::new(),
                    compacts_through: None,
                    egress_delta: None,
                    interruption: None,
                    proposed_diff: None,
                    proposed_effect: None,
                    referenced_notes: Vec::new(),
                    tainted: false,
                },
            ),
        )
        .await
        .unwrap();

    // Seed incompressible notes totaling > 4.5 MiB so the exported ZIP crosses
    // the 4 MiB storage segment boundary.
    let mut rng = 0x9e37_79b9_7f4a_7c15_u64;
    let alphabet = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    for idx in 0..7_usize {
        let mut body = String::with_capacity(960 * 1024 + 32);
        body.push_str(&format!("# Segment {idx}\n\n"));
        for _ in 0..(960 * 1024) {
            rng ^= rng << 13;
            rng ^= rng >> 7;
            rng ^= rng << 17;
            body.push(alphabet[(rng as usize) & 63] as char);
        }
        store
            .create_note(
                owner_ctx.clone(),
                mutation(
                    &owner_ctx,
                    CreateNote {
                        folder_page: false,
                        note: NoteId::from_bytes(codec::ordered_id_16().unwrap()),
                        parent: None,
                        slug: format!("segment-{idx}"),
                        class: DocClass::UserDoc,
                        carrier: body,
                    },
                ),
            )
            .await
            .unwrap();
    }

    let storage = ArchiveStorage::local(&root.0, installation).unwrap();
    let jobs = Arc::new(
        ArchiveJobs::new(
            store.clone(),
            control_service.clone(),
            storage,
            ImportLimits::default(),
        )
        .unwrap(),
    );
    let port: &dyn ContentJobPort = jobs.as_ref();

    // Submit & cancel an export job through ContentJobPort before starting workers.
    let cancelled = port
        .create_job(
            owner_ctx.clone(),
            mutation(&owner_ctx, ContentJobKind::ExportSpace { encrypted: false }),
        )
        .await
        .unwrap()
        .value;
    let cancelled = port
        .cancel_job(
            owner_ctx.clone(),
            mutation(
                &owner_ctx,
                CancelJob {
                    job: cancelled.id.clone(),
                    expected_lease: cancelled.lease,
                },
            ),
        )
        .await
        .unwrap()
        .value;
    assert_eq!(cancelled.state, JobState::Cancelled);

    // Submit a live ExportSpace through ContentJobPort and run the worker.
    let submitted = port
        .create_job(
            owner_ctx.clone(),
            mutation(&owner_ctx, ContentJobKind::ExportSpace { encrypted: false }),
        )
        .await
        .unwrap()
        .value;
    let stop = Cancellation::default();
    let runner = tokio::spawn(
        jobs.runner(JobWorkerConfig::default())
            .unwrap()
            .run(stop.clone()),
    );
    let done = terminal(&store, &owner_ctx, &submitted).await;
    stop.cancel();
    runner.await.unwrap().unwrap();
    assert_eq!(
        done.state,
        JobState::Succeeded,
        "ExportSpace failed: {done:?}"
    );
    assert_eq!(
        port.get_job(owner_ctx.clone(), done.id.clone())
            .await
            .unwrap()
            .state,
        JobState::Succeeded
    );
    let page = port
        .list_jobs(
            owner_ctx.clone(),
            ReadRequest::Open {
                query: JobQuery {
                    states: Vec::new(),
                    limit: PageLimit::new(10).unwrap(),
                },
                causal: CausalBasis::Exact(ReceiptSet::default()),
            },
        )
        .await
        .unwrap();
    assert!(page.items.iter().any(|item| item.id == done.id));

    // Stream the > 4 MiB ZIP exclusively through `read_chunk_into` and verify
    // the returned byte count advances cleanly across the 4 MiB segment seam.
    let download = jobs
        .open_export(owner_ctx.clone(), &done.artifacts[0])
        .await
        .unwrap();
    let meta = download.metadata();
    assert!(
        meta.bytes > 4 * 1024 * 1024,
        "expected multi-segment ZIP > 4 MiB, got {} bytes",
        meta.bytes
    );
    // Start with a 100-byte unaligned prefix so subsequent `MAX_CHUNK_BYTES`
    // reads straddle the 4 MiB segment seam and prove the returned count
    // advances cleanly across segment boundaries.
    let mut assembled = Vec::with_capacity(meta.bytes as usize);
    let mut offset = 0_u64;
    let mut saw_short_segment_boundary = false;
    while offset < meta.bytes {
        let want = if offset == 0 {
            100
        } else {
            ArchiveDownload::MAX_CHUNK_BYTES
        };
        let (tx, mut rx) = tokio::sync::mpsc::channel(1);
        let written = download
            .read_chunk_into(budget(), offset, want, tx.reserve_owned().await.unwrap())
            .await
            .unwrap();
        let chunk = rx.try_recv().unwrap();
        assert_eq!(written, chunk.len());
        assert!(written > 0);
        if offset > 0 && offset + (written as u64) < meta.bytes && written < want {
            saw_short_segment_boundary = true;
        }
        assembled.extend_from_slice(&chunk);
        offset += written as u64;
    }
    assert!(
        saw_short_segment_boundary,
        "multi-segment ZIP stream must exercise a short read_chunk_into return at a segment seam"
    );
    assert_eq!(meta.etag.as_bytes(), blake3::hash(&assembled).as_bytes());

    let mut archive = zip::ZipArchive::new(Cursor::new(assembled)).unwrap();
    let mut names = Vec::new();
    for i in 0..archive.len() {
        names.push(archive.by_index(i).unwrap().name().unwrap().into_owned());
    }
    assert!(
        names.iter().any(|n| n.contains(own_thread.as_str())),
        "owner's chat must be exported: {names:?}"
    );
    assert!(
        names.iter().all(|n| !n.contains(foreign_thread.as_str())),
        "foreign member's personal chat must not appear in export: {names:?}"
    );
    drop(jobs);
    control.close().await;
    runtime.shutdown().await.unwrap();
}

#[tokio::test]
async fn untrusted_zstd_window_crc_reserved_index_and_dos_attributes() {
    let root = FixtureRoot(DataRoot::new(std::env::temp_dir().join(format!(
        "notarium-archive-zstd-{}",
        codec::new_prefixed_hex_id("jobs-").unwrap()
    ))));
    std::fs::create_dir_all(root.0.root().join("v1")).unwrap();
    let installation = InstallationId::from_bytes([0x64; 16]);
    let control = ControlStore::sqlite(&root.0).await.unwrap();
    rusqlite::Connection::open(root.0.control()).unwrap().execute(
        "INSERT INTO v1_storage_epoch(singleton, epoch_version, state, installation_id) VALUES(1,1,'ready',?1)",
        [installation.as_str()],
    ).unwrap();
    let (store, runtime) = CanonicalRuntime::open(CanonicalConfig::local_default(
        installation.clone(),
        root.0.clone(),
    ))
    .await
    .unwrap();
    let password = codec::new_prefixed_hex_id("zstd-test-").unwrap();
    let clock = Arc::new(TestClock {
        now: AtomicI64::new(SystemClock.now_ms().unwrap()),
        delay_once_ms: AtomicU64::new(0),
    });
    let registry = Arc::new(TestRegistry {
        clock: clock.clone(),
        handoff_probe: Mutex::new(None),
    });
    let control_service = Arc::new(
        ControlService::open(
            control.clone(),
            Arc::new(store.clone()),
            registry,
            clock,
            ControlConfig {
                authentication: AuthenticationMode::Password,
                resource_uri: "https://notarium.example/".into(),
                max_auth_spaces: 10,
                schedule_limits: notarium_core::ports::control::RunLimits::HARD_CEILING,
            },
            budget(),
        )
        .await
        .unwrap(),
    );
    let bootstrap = control_service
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
                username: "zstd-owner".into(),
                email: None,
                display_name: "Zstd Owner".into(),
                password: Some(SecretString::new(password)),
            },
        )
        .await
        .unwrap();
    let session = bootstrap.session.unwrap();
    let scope = store
        .read_space(bootstrap.account.personal_space.as_ref().unwrap())
        .await
        .unwrap()
        .scope;
    let auth = control_service
        .resolve(PreAuthContext {
            budget: budget(),
            evidence: AuthEvidence::new(AuthEvidenceKind::Session, session.token.expose().into())
                .with_human_management()
                .with_ability_write(),
        })
        .await
        .unwrap();
    let ctx = SpaceContext::new(auth, scope, budget()).unwrap();
    let storage = ArchiveStorage::local(&root.0, installation).unwrap();
    let jobs = Arc::new(
        ArchiveJobs::new(
            store.clone(),
            control_service.clone(),
            storage,
            ImportLimits::default(),
        )
        .unwrap(),
    );
    let stop = Cancellation::default();
    let runner = tokio::spawn(
        jobs.runner(JobWorkerConfig::default())
            .unwrap()
            .run(stop.clone()),
    );

    // Helper to build a valid single-entry Stored/Zstd ZIP with custom method,
    // CRC-32, version_made_by, and external attributes.
    fn raw_single_entry_zip(
        name: &str,
        method: u16,
        compressed: &[u8],
        uncompressed_len: u32,
        crc32: u32,
        version_made_by: u16,
        external_attr: u32,
    ) -> Vec<u8> {
        let name_bytes = name.as_bytes();
        let mut out = Vec::new();
        // Local file header
        out.extend_from_slice(&0x0403_4b50_u32.to_le_bytes());
        out.extend_from_slice(&20_u16.to_le_bytes()); // version needed
        out.extend_from_slice(&0x0800_u16.to_le_bytes()); // UTF-8 flag
        out.extend_from_slice(&method.to_le_bytes());
        out.extend_from_slice(&0_u16.to_le_bytes()); // time
        out.extend_from_slice(&0_u16.to_le_bytes()); // date
        out.extend_from_slice(&crc32.to_le_bytes());
        out.extend_from_slice(&(compressed.len() as u32).to_le_bytes());
        out.extend_from_slice(&uncompressed_len.to_le_bytes());
        out.extend_from_slice(&(name_bytes.len() as u16).to_le_bytes());
        out.extend_from_slice(&0_u16.to_le_bytes()); // extra len
        out.extend_from_slice(name_bytes);
        out.extend_from_slice(compressed);
        let cd_offset = out.len() as u32;
        // Central directory header
        out.extend_from_slice(&0x0201_4b50_u32.to_le_bytes());
        out.extend_from_slice(&version_made_by.to_le_bytes());
        out.extend_from_slice(&20_u16.to_le_bytes());
        out.extend_from_slice(&0x0800_u16.to_le_bytes());
        out.extend_from_slice(&method.to_le_bytes());
        out.extend_from_slice(&0_u16.to_le_bytes());
        out.extend_from_slice(&0_u16.to_le_bytes());
        out.extend_from_slice(&crc32.to_le_bytes());
        out.extend_from_slice(&(compressed.len() as u32).to_le_bytes());
        out.extend_from_slice(&uncompressed_len.to_le_bytes());
        out.extend_from_slice(&(name_bytes.len() as u16).to_le_bytes());
        out.extend_from_slice(&0_u16.to_le_bytes()); // extra len
        out.extend_from_slice(&0_u16.to_le_bytes()); // comment len
        out.extend_from_slice(&0_u16.to_le_bytes()); // disk number
        out.extend_from_slice(&0_u16.to_le_bytes()); // internal attr
        out.extend_from_slice(&external_attr.to_le_bytes());
        out.extend_from_slice(&0_u32.to_le_bytes()); // local header offset
        out.extend_from_slice(name_bytes);
        let cd_size = (out.len() as u32) - cd_offset;
        // EOCD
        out.extend_from_slice(&0x0605_4b50_u32.to_le_bytes());
        out.extend_from_slice(&0_u16.to_le_bytes());
        out.extend_from_slice(&0_u16.to_le_bytes());
        out.extend_from_slice(&1_u16.to_le_bytes());
        out.extend_from_slice(&1_u16.to_le_bytes());
        out.extend_from_slice(&cd_size.to_le_bytes());
        out.extend_from_slice(&cd_offset.to_le_bytes());
        out.extend_from_slice(&0_u16.to_le_bytes());
        out
    }

    // 1. Valid Zstd (method 93) import succeeds.
    let mut zstd_zip = zip::ZipWriter::new(Cursor::new(Vec::new()));
    zstd_zip
        .start_file(
            "zstd-ok.md",
            zip::write::SimpleFileOptions::default()
                .compression_method(zip::CompressionMethod::Zstd),
        )
        .unwrap();
    zstd_zip.write_all(b"# Zstd OK\n\nValid body.\n").unwrap();
    let ok_job = import(
        &jobs,
        &store,
        &ctx,
        &zstd_zip.finish().unwrap().into_inner(),
    )
    .await;
    assert_eq!(ok_job.state, JobState::Succeeded);

    // 2. Zstd method 93 with window_log=25 (> 23 = 8 MiB limit) is rejected.
    let payload = b"# Oversized Zstd Window\n\nBody.\n";
    let mut encoder = zstd::stream::write::Encoder::new(Vec::new(), 3).unwrap();
    encoder.window_log(25).unwrap();
    encoder.write_all(payload).unwrap();
    let large_win_frame = encoder.finish().unwrap();
    let mut valid_for_crc = zip::ZipWriter::new(Cursor::new(Vec::new()));
    valid_for_crc
        .start_file(
            "crc.md",
            zip::write::SimpleFileOptions::default()
                .compression_method(zip::CompressionMethod::Stored),
        )
        .unwrap();
    valid_for_crc.write_all(payload).unwrap();
    let crc_bytes = valid_for_crc.finish().unwrap().into_inner();
    let payload_crc = zip::ZipArchive::new(Cursor::new(crc_bytes))
        .unwrap()
        .by_index(0)
        .unwrap()
        .crc32();
    let bad_window_zip = raw_single_entry_zip(
        "big-window.md",
        93,
        &large_win_frame,
        payload.len() as u32,
        payload_crc,
        0x0314,
        0o100644 << 16,
    );
    let bad_win_job = import(&jobs, &store, &ctx, &bad_window_zip).await;
    assert_eq!(bad_win_job.state, JobState::Failed);

    // 3. Zstd method 93 with bad CRC-32 is rejected.
    let mut small_enc = zstd::stream::write::Encoder::new(Vec::new(), 3).unwrap();
    small_enc.write_all(payload).unwrap();
    let small_frame = small_enc.finish().unwrap();
    let bad_crc_zip = raw_single_entry_zip(
        "bad-crc.md",
        93,
        &small_frame,
        payload.len() as u32,
        payload_crc ^ 0xffff_ffff,
        0x0314,
        0o100644 << 16,
    );
    let bad_crc_job = import(&jobs, &store, &ctx, &bad_crc_zip).await;
    assert_eq!(bad_crc_job.state, JobState::Failed);

    // 4. Reserved folder cover `index.md` / `docs/INDEX.md` rejected upfront.
    for reserved in ["index.md", "docs/INDEX.md"] {
        let reserved_zip = zip([(reserved.to_owned(), "# Cover\n".to_owned())]);
        let job = import(&jobs, &store, &ctx, &reserved_zip).await;
        assert_eq!(
            job.state,
            JobState::Failed,
            "{reserved} must fail preflight"
        );
    }

    // 5. DOS/NTFS reparse point (0x0400), DOS directory bit (0x10), and Unix
    // symlink mode bits in upper 16 bits are rejected across DOS, Unix, and NTFS
    // `version_made_by` origins.
    for version_made_by in [0x0014_u16, 0x0314_u16, 0x0A14_u16] {
        for (name, attr) in [
            ("reparse.md", 0x0400_u32),
            ("dosdir.md", 0x0010_u32),
            ("symlink.md", 0o120777_u32 << 16),
        ] {
            let bad_attr_zip = raw_single_entry_zip(
                name,
                0,
                payload,
                payload.len() as u32,
                payload_crc,
                version_made_by,
                attr,
            );
            let job = import(&jobs, &store, &ctx, &bad_attr_zip).await;
            assert_eq!(
                job.state,
                JobState::Failed,
                "{name} (vmb={version_made_by:#x}, attr={attr:#x}) must fail"
            );
        }
    }

    stop.cancel();
    runner.await.unwrap().unwrap();
    drop(jobs);
    control.close().await;
    runtime.shutdown().await.unwrap();
}

#[tokio::test]
async fn resumed_import_skips_source_zip_materialization_when_plan_is_pinned() {
    let root = FixtureRoot(DataRoot::new(std::env::temp_dir().join(format!(
        "notarium-archive-resume-{}",
        codec::new_prefixed_hex_id("jobs-").unwrap()
    ))));
    std::fs::create_dir_all(root.0.root().join("v1")).unwrap();
    let installation = InstallationId::from_bytes([0x65; 16]);
    let control = ControlStore::sqlite(&root.0).await.unwrap();
    rusqlite::Connection::open(root.0.control()).unwrap().execute(
        "INSERT INTO v1_storage_epoch(singleton, epoch_version, state, installation_id) VALUES(1,1,'ready',?1)",
        [installation.as_str()],
    ).unwrap();
    let (store, runtime) = CanonicalRuntime::open(CanonicalConfig::local_default(
        installation.clone(),
        root.0.clone(),
    ))
    .await
    .unwrap();
    let password = codec::new_prefixed_hex_id("resume-test-").unwrap();
    let clock = Arc::new(TestClock {
        now: AtomicI64::new(SystemClock.now_ms().unwrap()),
        delay_once_ms: AtomicU64::new(0),
    });
    let registry = Arc::new(TestRegistry {
        clock: clock.clone(),
        handoff_probe: Mutex::new(None),
    });
    let control_service = Arc::new(
        ControlService::open(
            control.clone(),
            Arc::new(store.clone()),
            registry,
            clock,
            ControlConfig {
                authentication: AuthenticationMode::Password,
                resource_uri: "https://notarium.example/".into(),
                max_auth_spaces: 10,
                schedule_limits: notarium_core::ports::control::RunLimits::HARD_CEILING,
            },
            budget(),
        )
        .await
        .unwrap(),
    );
    let bootstrap = control_service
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
                username: "resume-owner".into(),
                email: None,
                display_name: "Resume Owner".into(),
                password: Some(SecretString::new(password)),
            },
        )
        .await
        .unwrap();
    let session = bootstrap.session.unwrap();
    let scope = store
        .read_space(bootstrap.account.personal_space.as_ref().unwrap())
        .await
        .unwrap()
        .scope;
    let auth = control_service
        .resolve(PreAuthContext {
            budget: budget(),
            evidence: AuthEvidence::new(AuthEvidenceKind::Session, session.token.expose().into())
                .with_human_management()
                .with_ability_write(),
        })
        .await
        .unwrap();
    let ctx = SpaceContext::new(auth, scope.clone(), budget()).unwrap();
    let storage = ArchiveStorage::local(&root.0, installation).unwrap();
    let jobs = Arc::new(
        ArchiveJobs::new(
            store.clone(),
            control_service.clone(),
            storage,
            ImportLimits::default(),
        )
        .unwrap(),
    );

    // Stage and enqueue a 40-note ZIP, stop the first worker as soon as the
    // import plan is pinned (with some or zero notes left), delete the staged
    // `source.zip` file on disk, and verify a second worker finishes strictly
    // from the pinned plan without reading `source.zip`.
    let archive_bytes = zip((0..40).map(|i| {
        (
            format!("batch/note-{i:02}.md"),
            format!("# Note {i}\n\nBody for resume test {i}.\n"),
        )
    }));
    let source_artifact = jobs
        .stage_import(ctx.clone(), archive_bytes.as_slice())
        .await
        .unwrap();
    let queued = jobs
        .enqueue(
            ctx.clone(),
            mutation(
                &ctx,
                ContentJobKind::Import {
                    artifact: source_artifact.clone(),
                },
            ),
        )
        .await
        .unwrap()
        .value;

    // Deterministically halt the writer after 2 batched archive commits
    // (`apply_import_folder` plus the first `apply_import_notes` batch;
    // `install_import_plan` is standalone and already durable), so the first
    // worker stops mid-import with a pinned plan and unapplied notes remaining.
    let gate = Arc::new(notarium_canonical::writer::ArchiveAckGate::new(2));
    let faults = store.writer_faults().unwrap();
    *faults.archive_ack.lock().await = Some(gate.clone());

    let first_stop = Cancellation::default();
    let first_runner = tokio::spawn(
        jobs.runner(JobWorkerConfig {
            imports: 1,
            exports: 0,
            lease: Duration::from_secs(10),
            heartbeat: Duration::from_secs(2),
            ..Default::default()
        })
        .unwrap()
        .run(first_stop.clone()),
    );
    tokio::time::timeout(Duration::from_secs(10), gate.wait_until_durable())
        .await
        .expect("import plan and root folder must reach durable commit");
    first_stop.cancel();
    *faults.archive_ack.lock().await = None;
    gate.resume();
    first_runner.await.unwrap().unwrap();

    let db = rusqlite::Connection::open(root.0.canonical()).unwrap();
    let (state, has_plan, completed): (String, bool, i64) = db
        .query_row(
            "SELECT state, import_plan_msgpack IS NOT NULL, completed_units
             FROM content_jobs WHERE space_id=?1 AND job_id=?2",
            rusqlite::params![scope.space_id.as_str(), queued.id.as_str()],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .unwrap();
    assert_eq!(state, "running", "first worker must stop mid-import");
    assert!(has_plan, "import plan must have been pinned");
    assert!(
        (1..41).contains(&completed),
        "expected partial progress after folder commit, got {completed}"
    );
    assert!(
        note_count(&root.0, &scope) < 40,
        "notes must still be unapplied before resume"
    );

    // Expire the lease immediately so the second runner reclaims right away,
    // and move the read-only source object so any attempt to materialize
    // it would fail.
    db.execute(
        "UPDATE content_jobs SET lease_until_ms=0 WHERE space_id=?1 AND job_id=?2",
        rusqlite::params![scope.space_id.as_str(), queued.id.as_str()],
    )
    .unwrap();

    let objects_dir = root.0.root().join("staging/archives/objects");
    let mut removed_source = 0usize;
    for entry in std::fs::read_dir(&objects_dir).unwrap().flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.contains(source_artifact.as_str()) {
            std::fs::rename(entry.path(), root.0.root().join(entry.file_name())).unwrap();
            removed_source += 1;
        }
    }
    assert!(
        removed_source > 0,
        "expected staged source.zip file for {} in {}",
        source_artifact.as_str(),
        objects_dir.display()
    );

    let second_stop = Cancellation::default();
    let second_runner = tokio::spawn(
        jobs.runner(JobWorkerConfig {
            imports: 1,
            exports: 0,
            idle_poll: Duration::from_millis(20),
            ..Default::default()
        })
        .unwrap()
        .run(second_stop.clone()),
    );
    let finished = terminal(&store, &ctx, &queued).await;
    second_stop.cancel();
    second_runner.await.unwrap().unwrap();
    assert_eq!(
        finished.state,
        JobState::Succeeded,
        "resumed import must finish from pinned plan without reading source.zip: {finished:?}"
    );
    assert_eq!(finished.completed_units, 41);
    assert_eq!(finished.total_units, Some(41));
    assert_eq!(note_count(&root.0, &scope), 40);
    drop(jobs);
    control.close().await;
    runtime.shutdown().await.unwrap();
}

#[test]
fn single_blocking_thread_export_completes_with_notes_and_out_of_line_chat_blobs() {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .max_blocking_threads(1)
        .build()
        .unwrap();
    rt.block_on(async {
        let root = FixtureRoot(DataRoot::new(std::env::temp_dir().join(format!(
            "notarium-export-1thread-{}",
            codec::new_prefixed_hex_id("jobs-").unwrap()
        ))));
        std::fs::create_dir_all(root.0.root().join("v1")).unwrap();
        let installation = InstallationId::from_bytes([0x66; 16]);
        let control = ControlStore::sqlite(&root.0).await.unwrap();
        rusqlite::Connection::open(root.0.control())
            .unwrap()
            .execute(
                "INSERT INTO v1_storage_epoch(singleton, epoch_version, state, installation_id) VALUES(1,1,'ready',?1)",
                [installation.as_str()],
            )
            .unwrap();
        let (store, runtime) = CanonicalRuntime::open(CanonicalConfig::local_default(
            installation.clone(),
            root.0.clone(),
        ))
        .await
        .unwrap();
        let owner = PrincipalId::from_bytes([0x67; 16]);
        let clock = Arc::new(TestClock {
            now: AtomicI64::new(SystemClock.now_ms().unwrap()),
            delay_once_ms: AtomicU64::new(0),
        });
        let registry = Arc::new(TestRegistry {
            clock: clock.clone(),
            handoff_probe: Mutex::new(None),
        });
        let control_service = Arc::new(
            ControlService::open(
                control.clone(),
                Arc::new(store.clone()),
                registry,
                clock,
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
        );
        let bootstrap = control_service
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
                    username: "single-thread-owner".into(),
                    email: None,
                    display_name: "Single Thread Owner".into(),
                    password: None,
                },
            )
            .await
            .unwrap();
        let scope = store
            .read_space(bootstrap.account.personal_space.as_ref().unwrap())
            .await
            .unwrap()
            .scope;
        let auth = control_service
            .trusted_none(
                PerimeterAttestation::attest_checked()
                    .with_human_management()
                    .with_ability_write(),
                budget(),
            )
            .await
            .unwrap();
        let ctx = SpaceContext::new(auth, scope.clone(), budget()).unwrap();
        let storage = ArchiveStorage::local(&root.0, installation).unwrap();
        let jobs = Arc::new(
            ArchiveJobs::new(
                store.clone(),
                control_service.clone(),
                storage,
                ImportLimits::default(),
            )
            .unwrap(),
        );

        // Seed both a Markdown note and a chat thread containing an out-of-line
        // CAS chat body (> INLINE_MAX_BYTES) so export exercises both Blob and
        // Chat CAS streaming while competing for the sole Tokio blocking thread.
        let folder = store.read_space(&scope.space_id).await.unwrap().root_folder_id;
        let root_before = store
            .resolve_folder_path(ctx.clone(), Some(folder.clone()), String::new())
            .await
            .unwrap()
            .unwrap();
        let mut mark_root = mutation(
            &ctx,
            MarkProject {
                folder: folder.clone(),
                project_slug: "root-export-proj".into(),
                display_name: Some("Root Export Project".into()),
            },
        );
        mark_root.preconditions.revision = Some(root_before.revision);
        store.mark_project(ctx.clone(), mark_root).await.unwrap();
        store
            .create_note_at(
                ctx.clone(),
                mutation(
                    &ctx,
                    CreateNoteAt {
                        folder_page: false,
                        note: NoteId::from_bytes(codec::ordered_id_16().unwrap()),
                        destination: NoteDestination::EnsureSuffix {
                            base: Some(folder.clone()),
                            suffix: ".project-abilities".to_owned(),
                        },
                        class: notarium_core::classes::DocClass::Skill,
                        slug: "root-skill".into(),
                        carrier: SKILL_CARRIER.into(),
                    },
                ),
            )
            .await
            .unwrap();
        store
            .create_note(
                ctx.clone(),
                mutation(
                    &ctx,
                    CreateNote {
                        note: NoteId::from_bytes(codec::ordered_id_16().unwrap()),
                        parent: Some(folder),
                        slug: "single-thread-note".into(),
                        class: notarium_core::classes::DocClass::UserDoc,
                        carrier: "# Single Thread Note\n\nBody text.\n".into(),
                        folder_page: false,
                    },
                ),
            )
            .await
            .unwrap();
        let thread = ChatThreadId::from_bytes(codec::ordered_id_16().unwrap());
        let owner = ctx.auth().principal().clone();
        store
            .create_chat(
                ctx.clone(),
                mutation(
                    &ctx,
                    CreateChat {
                        thread: thread.clone(),
                        kind: ChatThreadKind::Personal,
                        owner,
                        project_folder: None,
                        title: "Single Thread Chat".into(),
                    },
                ),
            )
            .await
            .unwrap();
        let out_of_line = "Out-of-line chat payload line.\n".repeat(1200);
        assert!(out_of_line.len() as u64 > ChatInputBody::INLINE_MAX_BYTES);
        store
            .append_chat(
                ctx.clone(),
                mutation(
                    &ctx,
                    AppendChat {
                        thread: thread.clone(),
                        parent: ThreadEntrySeq::ZERO,
                        kind: ChatEntryKind::Human,
                        body: ChatInputBody::Text(out_of_line.clone()),
                        tool_calls: Vec::new(),
                        compacts_through: None,
                        egress_delta: None,
                        interruption: None,
                        proposed_diff: None,
                        proposed_effect: None,
                        referenced_notes: Vec::new(),
                        tainted: false,
                    },
                ),
            )
            .await
            .unwrap();

        let stop = Cancellation::default();
        let runner = tokio::spawn(
            jobs.runner(JobWorkerConfig {
                imports: 0,
                exports: 1,
                blocking_threads: 1,
                idle_poll: Duration::from_millis(10),
                ..Default::default()
            })
            .unwrap()
            .run(stop.clone()),
        );
        let queued = jobs
            .enqueue(
                ctx.clone(),
                mutation(&ctx, ContentJobKind::ExportSpace { encrypted: false }),
            )
            .await
            .unwrap()
            .value;
        let finished = tokio::time::timeout(Duration::from_secs(10), terminal(&store, &ctx, &queued))
            .await
            .expect("export must complete without deadlocking on max_blocking_threads(1)");
        stop.cancel();
        runner.await.unwrap().unwrap();
        assert_eq!(finished.state, JobState::Succeeded);
        let artifact = &finished.artifacts[0];
        let download = jobs.open_export(ctx.clone(), artifact).await.unwrap();
        let total = download.metadata().bytes;
        let mut bytes = Vec::with_capacity(total as usize);
        let mut offset = 0_u64;
        while offset < total {
            let chunk = download
                .read_chunk(budget(), offset, (total - offset).min(64 * 1024) as usize)
                .await
                .unwrap();
            assert!(!chunk.is_empty());
            offset += chunk.len() as u64;
            bytes.extend_from_slice(&chunk);
        }
        let mut archive = zip::ZipArchive::new(Cursor::new(bytes)).unwrap();
        let mut chat_entry = archive
            .by_name(&format!("chats/{thread}.jsonl"))
            .expect("exported chat jsonl");
        let mut chat_text = String::new();
        chat_entry.read_to_string(&mut chat_text).unwrap();
        assert!(chat_text.contains("Out-of-line chat payload line."));
        drop(chat_entry);
        let mut note_entry = archive
            .by_name("single-thread-note.md")
            .expect("exported note");
        let mut note_text = String::new();
        note_entry.read_to_string(&mut note_text).unwrap();
        assert!(note_text.contains("Body text."));
        drop(note_entry);
        let mut root_skill_entry = archive
            .by_name(".project-abilities/root-skill.md")
            .expect("exported root project ability under .project-abilities/");
        let mut root_skill_text = String::new();
        root_skill_entry.read_to_string(&mut root_skill_text).unwrap();
        assert_eq!(root_skill_text, SKILL_CARRIER);

        drop(jobs);
        control.close().await;
        runtime.shutdown().await.unwrap();
    });
}
