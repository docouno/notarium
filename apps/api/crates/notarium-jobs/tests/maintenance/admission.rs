use super::*;
use notarium_canonical::{
    blobs::s3::admin_ensure_bucket, build_pg_connect_options, writer::ActiveSqlPauseGate,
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
};
use notarium_jobs::{ArchiveJobs, ArchiveStorage, ImportLimits};
use sqlx::{Connection, PgConnection, Postgres, QueryBuilder};
use std::sync::Arc;

fn command(ctx: &SpaceContext, input: ContentJobKind) -> Mutation<ContentJobKind> {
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
    jobs: &ArchiveJobs,
    control: &ControlService,
    ctx: &SpaceContext,
) {
    let delegation = JobDelegation::capture(ctx.auth(), ctx.scope()).unwrap();
    let (_, lease) = control
        .register_archive_job(budget(), &delegation)
        .await
        .unwrap();
    let guarded = ctx
        .clone()
        .with_canonical_effect(
            &AccountContext::new(ctx.auth().clone(), budget()),
            AuthorityGuard::new(Cancellation::default(), None, Arc::from(lease)),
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
        let export = command(ctx, ContentJobKind::ExportSpace { encrypted: false });
        deny(jobs.enqueue(restricted, export).await.unwrap_err());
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

async fn exercise(db: &ControlStore, store: &CanonicalStore, storage: ArchiveStorage, cloud: bool) {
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
    // PostgreSQL logout is delivered only to the other instance's registry.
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
    let management = |session: &IssuedSession| PreAuthContext {
        budget: budget(),
        evidence: AuthEvidence::new(AuthEvidenceKind::Session, session.token.expose().into())
            .with_human_management(),
    };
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
    assert!(!ctx.auth().human_management());
    let manager = control.resolve(management(&session)).await.unwrap();
    let manager = SpaceContext::new(manager, scope.clone(), budget()).unwrap();
    check_restricted_contexts(&jobs, &control, &manager).await;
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
    let new = command(&ctx, ContentJobKind::Import { artifact: source });
    let replay = command(&ctx, ContentJobKind::ExportSpace { encrypted: false });
    let original = jobs.enqueue(ctx.clone(), replay.clone()).await.unwrap();
    assert!(!original.replayed);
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
}

const COUNTS: &str = "SELECT
    (SELECT count(*) FROM content_jobs),
    (SELECT count(*) FROM change_log WHERE entity_type='job'),
    (SELECT count(*) FROM command_receipts),
    (SELECT count(*) FROM archive_import_sources),
    (SELECT count(*) FROM archive_uploads WHERE state='pinned')";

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
    Box::pin(exercise(&db, &store, storage, false)).await;
    let counts: (i64, i64, i64, i64, i64) = rusqlite::Connection::open(root.canonical())
        .unwrap()
        .query_row(COUNTS, [], |row| {
            Ok((
                row.get(0)?,
                row.get(1)?,
                row.get(2)?,
                row.get(3)?,
                row.get(4)?,
            ))
        })
        .unwrap();
    assert_eq!(counts, (1, 1, 1, 0, 1));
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
    Box::pin(exercise(&db, &store, storage, true)).await;
    sqlx::query("SET search_path = v1_canonical")
        .execute(&mut sql)
        .await
        .unwrap();
    let counts: (i64, i64, i64, i64, i64) =
        sqlx::query_as(COUNTS).fetch_one(&mut sql).await.unwrap();
    assert_eq!(counts, (1, 1, 1, 0, 1));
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
