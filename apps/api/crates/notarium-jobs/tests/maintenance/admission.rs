use super::*;
use notarium_canonical::{
    blobs::s3::admin_ensure_bucket,
    build_pg_connect_options,
    writer::{ActiveSqlPauseGate, ArchiveAckGate},
};
use notarium_control::{
    CancellationRegistry,
    service::{AuthenticationMode, ControlConfig, ControlService, SystemClock},
    store::PostgresConfig,
};
use notarium_core::{
    DomainError,
    auth::{JobDelegation, ProposalHumanAccess, SecretString},
    error::{PortError, ValidationReason},
    receipt::AccountCommandIdentity,
};
use notarium_jobs::{ArchiveJobs, ArchiveStorage, ImportLimits, JobWorkerConfig};
use sqlx::{Connection, PgConnection, Postgres, QueryBuilder};
use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};

fn command<T>(ctx: &SpaceContext, input: T) -> Mutation<T> {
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

fn confirmed_step(ctx: &SpaceContext) -> SpaceContext {
    let auth = ctx.auth();
    let live = VerifiedHuman::attest(
        auth.principal().clone(),
        auth.grant().clone(),
        auth.spaces().clone(),
        false,
    )
    .with_human_management(true)
    .with_credential(auth.credential().unwrap().clone());
    let reader =
        EngineAuthContext::for_proposal_human(auth, live, ProposalHumanAccess::ReadOnly).unwrap();
    let entry = |n| ChatProposalEntryWitness {
        seq: ThreadEntrySeq::new(n).unwrap(),
        revision: RevisionId::from_bytes([n as u8; 16]),
        digest: ContentDigest::from_bytes([n as u8; 32]),
    };
    let witness = ChatProposalWitness::attest_canonical(
        ctx.scope().clone(),
        &reader,
        ChatThreadId::from_bytes([1; 16]),
        CommandKey::from_bytes([2; 16]),
        "create_note".into(),
        ConfirmedEffectKind::CreateNote,
        ContentDigest::from_bytes([3; 32]),
        entry(1),
        entry(2),
    )
    .unwrap();
    ctx.clone()
        .with_confirmed_chat_step(witness, &command(ctx, ContentJobKind::Reindex).identity)
        .unwrap()
}

async fn check_restricted_contexts(
    jobs: &Arc<ArchiveJobs>,
    control: &ControlService,
    ctx: &SpaceContext,
    artifact: &ArtifactId,
) {
    let download = jobs.open_export(ctx.clone(), artifact).await.unwrap();
    assert_eq!(&download.metadata().id, artifact);
    let delegation = JobDelegation::capture(ctx.auth(), ctx.scope()).unwrap();
    let (_, lease) = control
        .register_archive_job(budget(), &delegation)
        .await
        .unwrap();
    let guarded = ctx
        .clone()
        .with_canonical_effect(
            &AccountContext::new(ctx.auth().clone(), budget()),
            AuthorityGuard::new(
                Cancellation::default(),
                None,
                Arc::from(lease as Box<dyn RevocationLease>),
            ),
        )
        .unwrap();
    for restricted in [confirmed_step(ctx), guarded] {
        let deny = |error| {
            assert!(matches!(error,
                PortError::Domain(DomainError::ValidationFailed { diagnostic })
                    if diagnostic.reason == ValidationReason::InvalidAuthority));
        };
        let mut input = Cursor::new(b"private".as_slice());
        deny(
            jobs.stage_import(restricted.clone(), &mut input)
                .await
                .unwrap_err(),
        );
        assert_eq!(input.position(), 0);
        let Err(error) = jobs.open_export(restricted.clone(), artifact).await else {
            panic!("an operation-bound admission must not open a reader");
        };
        deny(error);
        let export = command(ctx, ContentJobKind::ExportSpace { encrypted: false });
        deny(jobs.enqueue(restricted, export).await.unwrap_err());
    }
}

async fn wait_for_terminal(
    store: &CanonicalStore,
    ctx: &SpaceContext,
    id: &JobId,
) -> Result<ContentJob, tokio::time::error::Elapsed> {
    tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            let job = store.get_job(ctx.clone(), id.clone()).await.unwrap();
            if !matches!(job.state, JobState::Queued | JobState::Running) {
                break job;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
}

async fn publish_export(
    jobs: &Arc<ArchiveJobs>,
    store: &CanonicalStore,
    ctx: &SpaceContext,
    id: &JobId,
) -> ArtifactId {
    let stop = Cancellation::default();
    let worker = tokio::spawn(
        jobs.runner(JobWorkerConfig {
            imports: 0,
            ..Default::default()
        })
        .unwrap()
        .run(stop.clone()),
    );
    let result = wait_for_terminal(store, ctx, id).await;
    stop.cancel();
    worker.await.unwrap().unwrap();
    let job = result.unwrap();
    assert_eq!(job.state, JobState::Succeeded);
    job.artifacts[0].clone()
}

async fn check_archive_port(
    jobs: &ArchiveJobs,
    store: &CanonicalStore,
    ctx: &SpaceContext,
    source: &ArtifactId,
) {
    let import = command(
        ctx,
        ContentJobKind::Import {
            artifact: source.clone(),
        },
    );
    for request in [
        import.clone(),
        command(ctx, ContentJobKind::ExportSpace { encrypted: false }),
        command(
            ctx,
            ContentJobKind::Export {
                notes: vec![],
                encrypted: false,
            },
        ),
    ] {
        assert!(matches!(
            store.create_job(ctx.clone(), request).await,
            Err(PortError::Domain(DomainError::ValidationFailed { diagnostic }))
                if diagnostic.reason == ValidationReason::InvalidAuthority
        ));
    }
    let accepted = jobs.enqueue(ctx.clone(), import.clone()).await.unwrap();
    assert!(!accepted.replayed);
    let retry = jobs.enqueue(ctx.clone(), import).await.unwrap();
    assert!(retry.replayed);
    assert_eq!(retry.value.id, accepted.value.id);
    let claim = store
        .claim_next_archive_job(
            &budget(),
            ctx.scope(),
            "admission-test",
            Duration::from_secs(30),
            ArchiveJobClass::Import,
        )
        .await
        .unwrap()
        .unwrap();
    assert_eq!(claim.job.id, accepted.value.id);
    assert_eq!(
        &store.pinned_import_source(ctx, &claim).await.unwrap().id,
        source
    );

    // Clean-slate v1 has no inert archive jobs: `create_job` rejects archive
    // kinds even when called without an executable credential.
    let local = auth(ctx.scope(), ctx.auth().principal());
    let request = command(ctx, ContentJobKind::ExportSpace { encrypted: false });
    assert!(matches!(
        store.create_job(local, request).await,
        Err(PortError::Domain(DomainError::ValidationFailed { diagnostic }))
            if diagnostic.reason == ValidationReason::InvalidAuthority
    ));
}

async fn check_cancelled_selection(
    jobs: &ArchiveJobs,
    store: &CanonicalStore,
    control: &ControlService,
    ctx: &SpaceContext,
) {
    let select = |note| {
        command(
            ctx,
            ContentJobKind::Export {
                notes: vec![note; 4096],
                encrypted: false,
            },
        )
    };
    let delegation = JobDelegation::capture(ctx.auth(), ctx.scope()).unwrap();
    let registration = budget();
    let cancel = registration.cancellation.clone();
    let (_, lease) = control
        .register_archive_job(registration, &delegation)
        .await
        .unwrap();
    let gate = store.acquire_writer_safe_point().await.unwrap();
    let interrupt = async {
        tokio::time::timeout(
            Duration::from_secs(10),
            store.wait_for_writer_safe_point_block_for_test(),
        )
        .await
        .unwrap()
        .unwrap();
        cancel.cancel();
        drop(gate);
    };
    // Looking up the missing note before checking the lease would return ResourceNotFound.
    let missing = select(NoteId::from_bytes([71; 16]));
    let (result, ()) = tokio::join!(
        store.create_archive_job(ctx.clone(), missing, lease),
        interrupt
    );
    assert!(matches!(result, Err(PortError::Cancelled(_))));

    // Allow setup and the first pages. Both a new command and an exact replay
    // must recheck the registration throughout the selection.
    struct StopDuringScan(AtomicUsize);
    impl RevocationLease for StopDuringScan {
        fn check(&self) -> Result<(), PortError> {
            if self.0.fetch_add(1, Ordering::Relaxed) >= 10 {
                return Err(DomainError::AuthenticationFailed.into());
            }
            Ok(())
        }
    }
    impl notarium_core::ports::ArchiveRevocationLease for StopDuringScan {
        fn revalidate_archive(&self) -> notarium_core::ports::PortFuture<'_, ()> {
            Box::pin(async { Ok(()) })
        }
    }
    let note = NoteId::from_bytes([72; 16]);
    store
        .create_note(
            ctx.clone(),
            command(
                ctx,
                CreateNote {
                    note: note.clone(),
                    parent: None,
                    folder_page: false,
                    slug: "selected".into(),
                    class: DocClass::UserDoc,
                    carrier: "# Selected\n".into(),
                },
            ),
        )
        .await
        .unwrap();
    let replay = select(note.clone());
    jobs.enqueue(ctx.clone(), replay.clone()).await.unwrap();
    for request in [select(note), replay] {
        let lease = Box::new(StopDuringScan(AtomicUsize::new(0)));
        assert!(matches!(
            store.create_archive_job(ctx.clone(), request, lease).await,
            Err(PortError::Domain(DomainError::AuthenticationFailed))
        ));
    }
}

async fn interrupt_submission<T: std::fmt::Debug>(
    store: &CanonicalStore,
    submit: impl Future<Output = Result<T, PortError>>,
    interrupt: impl Future<Output = ()>,
) -> PortError {
    let (entered, wait) = tokio::sync::oneshot::channel();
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
    let race = async {
        tokio::time::timeout(Duration::from_secs(10), wait)
            .await
            .expect("writer must reach settlement")
            .unwrap();
        interrupt.await;
        release.send(()).unwrap();
    };
    let (result, ()) = tokio::join!(submit, race);
    result.expect_err("revoked submission was admitted")
}

fn management(session: &IssuedSession) -> PreAuthContext {
    PreAuthContext {
        budget: budget(),
        evidence: AuthEvidence::new(AuthEvidenceKind::Session, session.token.expose().into())
            .with_human_management(),
    }
}

async fn check_worker_membership_changes(
    jobs: &Arc<ArchiveJobs>,
    store: &CanonicalStore,
    revoker: &ControlService,
    session: &IssuedSession,
    cloud: bool,
) {
    let actor = &session.account.id;
    let identity = |expected| AccountCommandIdentity {
        actor: actor.clone(),
        owner: actor.clone(),
        key: CommandKey::from_bytes(codec::ordered_id_16().unwrap()),
        hash: ContentDigest::from_bytes([0; 32]),
        expected,
    };
    let manager = async || revoker.resolve(management(session)).await.unwrap();
    let account = AccountContext::new(manager().await, budget());
    let other = revoker
        .create_account(
            account.clone(),
            AccountMutation {
                identity: identity(session.account.revision),
                input: NewAccount {
                    username: "participant".into(),
                    email: None,
                    display_name: "Participant".into(),
                },
            },
        )
        .await
        .unwrap();
    let shared = revoker
        .create_space(
            account,
            AccountMutation {
                identity: identity(other.revision),
                input: CreateSpace {
                    id: SpaceId::from_bytes(codec::ordered_id_16().unwrap()),
                    kind: SpaceKind::Shared,
                    name: "Shared".into(),
                },
            },
        )
        .await
        .unwrap();
    let scope = shared.value.history;
    let change = async |member: &PrincipalId, role, expected| {
        revoker
            .change_membership(
                SpaceContext::new(manager().await, scope.clone(), budget()).unwrap(),
                MembershipChange {
                    command: CommandKey::from_bytes(codec::ordered_id_16().unwrap()),
                    member: member.clone(),
                    role,
                    expected,
                },
            )
            .await
            .unwrap()
            .revision
    };
    let other = &other.value.id;
    let mut revision = change(other, Some(SpaceRole::Viewer), ControlRevision::ZERO).await;
    for (name, member, role, expected) in [
        (
            "promote.md",
            other,
            Some(SpaceRole::Owner),
            JobState::Succeeded,
        ),
        ("remove.md", actor, None, JobState::Failed),
    ] {
        let ctx = SpaceContext::new(manager().await, scope.clone(), budget()).unwrap();
        let mut zip = zip::ZipWriter::new(Cursor::new(Vec::new()));
        zip.start_file(name, zip::write::SimpleFileOptions::default())
            .unwrap();
        zip.write_all(b"# Imported\n").unwrap();
        let bytes = zip.finish().unwrap().into_inner();
        let artifact = jobs
            .stage_import(ctx.clone(), bytes.as_slice())
            .await
            .unwrap();
        let queued = jobs
            .enqueue(
                ctx.clone(),
                command(&ctx, ContentJobKind::Import { artifact }),
            )
            .await
            .unwrap()
            .value;

        // Change membership after the only note commits, before the runner
        // can publish the terminal result using the original registration.
        let gate = Arc::new(ArchiveAckGate::new(1));
        *store.writer_faults().unwrap().archive_ack.lock().await = Some(gate.clone());
        let stop = Cancellation::default();
        let worker = tokio::spawn(
            jobs.runner(JobWorkerConfig {
                exports: 0,
                lease: Duration::from_secs(3),
                heartbeat: Duration::from_secs(1),
                idle_poll: Duration::from_millis(25),
                ..Default::default()
            })
            .unwrap()
            .run(stop.clone()),
        );
        tokio::time::timeout(Duration::from_secs(15), gate.wait_until_durable())
            .await
            .unwrap();
        let progress = store.get_job(ctx, queued.id.clone()).await.unwrap();
        assert_eq!(
            (progress.state, progress.completed_units),
            (JobState::Running, 1)
        );
        revision = change(member, role, revision).await;
        gate.resume();
        let result = wait_for_terminal(store, &auth(&scope, other), &queued.id).await;
        stop.cancel();
        worker.await.unwrap().unwrap();
        *store.writer_faults().unwrap().archive_ack.lock().await = None;
        let done = result.unwrap();
        assert_eq!(
            (done.state, done.completed_units, done.total_units),
            (expected, 1, Some(1))
        );
        // Local revocation targets the changed member. PostgreSQL also
        // rejects an unrelated Space epoch change at writer settlement.
        let reclaimed = cloud || member == actor;
        assert_eq!(
            done.lease.get(),
            progress.lease.get() + 1 + u64::from(reclaimed)
        );
    }
}

async fn exercise(
    db: &ControlStore,
    store: &CanonicalStore,
    storage: ArchiveStorage,
    cloud: bool,
) -> SpaceId {
    let open = async || {
        Arc::new(
            ControlService::open(
                db.clone(),
                Arc::new(store.clone()),
                Arc::new(CancellationRegistry::new()),
                Arc::new(SystemClock),
                ControlConfig {
                    authentication: AuthenticationMode::Password,
                    resource_uri: "https://notarium.example/".into(),
                    max_auth_spaces: 10,
                    schedule_limits: control::RunLimits::HARD_CEILING,
                },
                budget(),
            )
            .await
            .unwrap(),
        )
    };
    let control = open().await;
    // PostgreSQL revocations are delivered only to the other instance's registry.
    let revoker = if cloud { open().await } else { control.clone() };
    let password = codec::new_prefixed_hex_id("archive-test-").unwrap();
    let account = control
        .bootstrap(
            EmptyRootAuthorization::from_classification(
                store.installation_id().clone(),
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
    let session = account.session.unwrap();
    let space = account.account.personal_space.unwrap();
    let scope = store.read_space(&space).await.unwrap().scope;
    let resolve = async |session: &IssuedSession| {
        let auth = control
            .resolve(PreAuthContext {
                budget: budget(),
                evidence: AuthEvidence::new(
                    AuthEvidenceKind::Session,
                    session.token.expose().into(),
                ),
            })
            .await
            .unwrap();
        SpaceContext::new(auth, scope.clone(), budget()).unwrap()
    };
    let ctx = resolve(&session).await;
    let jobs = ArchiveJobs::new(
        store.clone(),
        control.clone(),
        storage,
        ImportLimits::default(),
    )
    .unwrap();
    let jobs = Arc::new(jobs);
    Box::pin(check_worker_membership_changes(
        &jobs, store, &revoker, &session, cloud,
    ))
    .await;
    assert!(!ctx.auth().human_management());
    let manager = control.resolve(management(&session)).await.unwrap();
    let manager = SpaceContext::new(manager, scope.clone(), budget()).unwrap();
    let uploader = resolve(&session).await;
    let error = interrupt_submission(
        store,
        jobs.stage_import(uploader.clone(), b"private".as_slice()),
        async { uploader.auth().taint().mark_external_read() },
    )
    .await;
    assert!(matches!(
        error,
        PortError::Domain(DomainError::CrossSpaceTainted)
    ));
    let source = jobs
        .stage_import(ctx.clone(), b"private".as_slice())
        .await
        .unwrap();
    let replay = command(&ctx, ContentJobKind::ExportSpace { encrypted: false });
    let original = jobs.enqueue(ctx.clone(), replay.clone()).await.unwrap();
    assert!(!original.replayed);
    let artifact = publish_export(&jobs, store, &ctx, &original.value.id).await;
    check_restricted_contexts(&jobs, &control, &manager, &artifact).await;
    check_archive_port(&jobs, store, &ctx, &source).await;
    check_cancelled_selection(&jobs, store, &control, &ctx).await;
    let new = command(&ctx, ContentJobKind::Import { artifact: source });
    let cut = store.read_space(&space).await.unwrap().last_seq;

    for request in [&new, &replay] {
        let caller = resolve(&session).await;
        let err = interrupt_submission(
            store,
            jobs.enqueue(caller.clone(), request.clone()),
            async { caller.auth().taint().mark_external_read() },
        )
        .await;
        assert!(matches!(
            err,
            PortError::Domain(DomainError::CrossSpaceTainted)
        ));
    }
    let retry = jobs.enqueue(ctx.clone(), replay.clone()).await.unwrap();
    assert!(retry.replayed);
    assert_eq!(retry.value.id, original.value.id);

    let other = control
        .login(
            budget(),
            PasswordLogin {
                identifier: "operator".into(),
                password: SecretString::new(password),
            },
        )
        .await
        .unwrap();
    for (request, session) in [(new, other), (replay, session)] {
        let caller = resolve(&session).await;
        let err = interrupt_submission(store, jobs.enqueue(caller.clone(), request), async {
            revoker.logout(management(&session)).await.unwrap()
        })
        .await;
        assert!(!caller.budget.cancellation.is_cancelled());
        if cloud {
            assert!(matches!(
                err,
                PortError::Domain(DomainError::AuthenticationFailed)
            ));
        } else {
            assert!(matches!(err, PortError::Cancelled(_)));
        }
        assert_eq!(store.read_space(&space).await.unwrap().last_seq, cut);
    }
    space
}

const COUNTS: &str = "SELECT
    (SELECT count(*) FROM content_jobs WHERE space_id=$1),
    (SELECT count(*) FROM change_log WHERE space_id=$1 AND entity_type='job'),
    (SELECT count(*) FROM command_receipts WHERE space_id=$1),
    (SELECT count(*) FROM archive_import_sources WHERE space_id=$1),
    (SELECT count(*) FROM archive_uploads WHERE space_id=$1 AND state='pinned')";

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn archive_submission_rechecks_live_session_and_branch_before_commit_and_replay() {
    let scratch = Scratch::new();
    let root = DataRoot::new(scratch.0.join("local"));
    fs::create_dir_all(root.root().join("v1")).unwrap();
    let installation = InstallationId::from_bytes([81; 16]);
    let db = ControlStore::sqlite(&root).await.unwrap();
    rusqlite::Connection::open(root.control()).unwrap().execute(
        "INSERT INTO v1_storage_epoch(singleton,epoch_version,state,installation_id) VALUES(1,1,'ready',?1)",
        [installation.as_str()],
    ).unwrap();
    let (store, runtime) = CanonicalRuntime::open(CanonicalConfig::local_default(
        installation.clone(),
        root.clone(),
    ))
    .await
    .unwrap();
    let storage = ArchiveStorage::local(&root, installation.clone()).unwrap();
    let space = Box::pin(exercise(&db, &store, storage, false)).await;
    let counts: (i64, i64, i64, i64, i64) = rusqlite::Connection::open(root.canonical())
        .unwrap()
        .query_row(COUNTS, [space.as_str()], |row| {
            Ok((
                row.get(0)?,
                row.get(1)?,
                row.get(2)?,
                row.get(3)?,
                row.get(4)?,
            ))
        })
        .unwrap();
    assert_eq!(counts, (3, 6, 4, 1, 1));
    db.close().await;
    runtime.shutdown().await.unwrap();

    let fixture = StorageFixture::load();
    let mut pg = fixture.database();
    let mut admin = PgConnection::connect_with(&build_pg_connect_options(&pg))
        .await
        .unwrap();
    pg.database = codec::new_prefixed_hex_id("jobs_admission_").unwrap();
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
    sqlx::query("INSERT INTO v1_control.v1_storage_epoch(singleton,epoch_version,state,installation_id) VALUES(1,1,'ready',$1)")
        .bind(installation.as_str())
        .execute(&mut sql)
        .await
        .unwrap();
    let bucket = codec::new_prefixed_hex_id("jobs-admission-").unwrap();
    let content = fixture.s3("content", bucket.clone());
    admin_ensure_bucket(&content, Some("Enabled"))
        .await
        .unwrap();
    let (store, runtime) =
        CanonicalRuntime::open(cloud_config(installation.clone(), pg.clone(), content))
            .await
            .unwrap();
    let root = DataRoot::new(scratch.0.join("cloud"));
    fs::create_dir(root.root()).unwrap();
    let storage = ArchiveStorage::cloud(&root, installation, fixture.s3("archive", bucket))
        .await
        .unwrap();
    let space = Box::pin(exercise(&db, &store, storage, true)).await;
    sqlx::query("SET search_path = v1_canonical")
        .execute(&mut sql)
        .await
        .unwrap();
    let counts: (i64, i64, i64, i64, i64) = sqlx::query_as(COUNTS)
        .bind(space.as_str())
        .fetch_one(&mut sql)
        .await
        .unwrap();
    assert_eq!(counts, (3, 6, 4, 1, 1));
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
