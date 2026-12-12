use sqlx::PgPool;

use super::*;

async fn ddl(pool: &PgPool, command: String) {
    sqlx::query(sqlx::AssertSqlSafe(command))
        .execute(pool)
        .await
        .unwrap();
}

pub(super) async fn s3_blob_backend_for_prefix(prefix: &str) -> BlobBackendConfig {
    use notarium_canonical::{
        S3AddressingStyle, S3BucketModePolicy, S3Config, S3Credentials,
        blobs::s3::admin_ensure_bucket,
    };
    #[derive(Deserialize)]
    struct S3Fixture {
        s3_socket_container: PathBuf,
        s3_socket_host: PathBuf,
        s3_endpoint: String,
        s3_region: String,
        s3_access_key: String,
        s3_secret_key: String,
    }
    let fixture: S3Fixture = storage_fixture();
    let socket = [fixture.s3_socket_container, fixture.s3_socket_host]
        .into_iter()
        .find(|path| path.exists())
        .unwrap();
    let mut config = S3Config {
        endpoint: fixture.s3_endpoint,
        region: fixture.s3_region,
        bucket: "notarium-test-shared".to_owned(),
        application_prefix: String::new(),
        addressing: S3AddressingStyle::PathStyle,
        credentials: S3Credentials {
            access_key_id: fixture.s3_access_key,
            secret_access_key: fixture.s3_secret_key,
            session_token: None,
        },
        custom_ca_pem: None,
        unix_socket: Some(socket),
        bucket_mode_policy: S3BucketModePolicy::DetectFromBucket,
        request_timeout: Duration::from_secs(10),
    };
    static BUCKET_READY: tokio::sync::OnceCell<()> = tokio::sync::OnceCell::const_new();
    BUCKET_READY
        .get_or_init(|| async {
            admin_ensure_bucket(&config, Some("Enabled")).await.unwrap();
        })
        .await;
    config.application_prefix = format!("{prefix}/");
    BlobBackendConfig::S3(Box::new(config))
}

fn purge(ctx: &SpaceContext, note: &NoteId) -> Mutation<DeleteNote> {
    Mutation {
        identity: command_identity(ctx),
        preconditions: Preconditions::default(),
        input: DeleteNote {
            note: note.clone(),
            disposition: DeleteDisposition::Purge,
        },
    }
}

#[tokio::test]
async fn pg_purge_advances_required_erasure_seq_and_scrubs_online_and_offline() {
    let storage = Scratch::new();
    let cache = DataRoot::new(storage.0.join("pg-erasure-cache"));
    let (config, pool, canonical_schema, prefix) = postgres_fixture(&storage.root()).await;
    let (canonical, writer) = CanonicalRuntime::open(config.clone()).await.unwrap();
    let ctx = owner(&canonical).await;
    let victim_online = create(&canonical, &ctx, "pg-online", "# Online\n".into()).await;
    let victim_offline = create(&canonical, &ctx, "pg-offline", "# Offline\n".into()).await;
    let survivor = create(&canonical, &ctx, "pg-keep", "# Keep\n".into()).await;
    let initial = ProjectionGeneration::new(GENERATION).unwrap();

    let runtime = ProjectorRuntime::start_postgres_ephemeral(
        canonical.clone(),
        projection_context(),
        pool.clone(),
        &prefix,
        cache.clone(),
        initial,
        ProjectionConfig::default(),
    )
    .await
    .unwrap();
    let engine = runtime.engine();
    engine
        .wait_for_projected(ctx.scope(), survivor.receipt.seq(), &budget())
        .await
        .unwrap();

    // Online purge advances required_erasure_seq immediately and async projector scrubs derived state.
    let purged_online = canonical
        .delete_note(ctx.clone(), purge(&ctx, &victim_online.value.note))
        .await
        .unwrap();
    assert_eq!(
        canonical
            .live_visibility_fence()
            .required_erasure_seq(ctx.scope()),
        purged_online.receipt.seq(),
    );
    let cut = engine
        .wait_for_projected(ctx.scope(), SpaceSeq::ZERO, &budget())
        .await
        .unwrap();
    assert!(cut.projected_seq >= purged_online.receipt.seq());
    let snap = engine
        .acquire_snapshot(ctx.clone(), CausalBasis::Await(Default::default()))
        .await
        .unwrap();
    assert!(snap.lookup(&victim_online.value.note).unwrap().is_none());
    assert!(snap.lookup(&survivor.value.note).unwrap().is_some());
    drop(snap);
    drop(engine);
    runtime.shutdown().await.unwrap();

    // Offline purge while projector is stopped, followed by owner drain + cold restart.
    let purged_offline = canonical
        .delete_note(ctx.clone(), purge(&ctx, &victim_offline.value.note))
        .await
        .unwrap();
    let revocation = MaintenanceContext {
        authority: ServiceAuthority::admit(ServicePurpose::Revocation),
        budget: budget(),
    };
    canonical
        .drain_projection_owner(&revocation, ctx.scope())
        .await
        .unwrap();
    drop(canonical);
    writer.shutdown().await.unwrap();

    let (reopened_canonical, reopened_writer) = CanonicalRuntime::open(config).await.unwrap();
    let next_epoch = reopened_canonical
        .read_space(&ctx.scope().space_id)
        .await
        .unwrap()
        .active_epoch
        .checked_next()
        .unwrap();
    reopened_canonical
        .advance_space_lease(&revocation, ctx.scope(), next_epoch)
        .await
        .unwrap();
    let reopened_runtime = ProjectorRuntime::start_postgres_ephemeral(
        reopened_canonical.clone(),
        projection_context(),
        pool.clone(),
        &prefix,
        cache,
        initial,
        ProjectionConfig::default(),
    )
    .await
    .unwrap();
    let reopened_cut = reopened_runtime
        .engine()
        .wait_for_projected(ctx.scope(), SpaceSeq::ZERO, &budget())
        .await
        .unwrap();
    assert!(reopened_cut.projected_seq >= purged_offline.receipt.seq());
    assert_eq!(
        reopened_canonical
            .live_visibility_fence()
            .required_erasure_seq(ctx.scope()),
        purged_offline.receipt.seq(),
    );
    let reopened_snap = reopened_runtime
        .engine()
        .acquire_snapshot(ctx.clone(), CausalBasis::Await(Default::default()))
        .await
        .unwrap();
    assert!(
        reopened_snap
            .lookup(&victim_offline.value.note)
            .unwrap()
            .is_none()
    );
    assert!(
        reopened_snap
            .lookup(&survivor.value.note)
            .unwrap()
            .is_some()
    );
    drop(reopened_snap);

    reopened_runtime.shutdown().await.unwrap();
    reopened_writer.shutdown().await.unwrap();
    for schema in [
        canonical_schema,
        format!("{prefix}_g1"),
        format!("{prefix}_ctrl"),
    ] {
        ddl(&pool, format!("DROP SCHEMA IF EXISTS {schema} CASCADE")).await;
    }
    pool.close().await;
}

#[tokio::test]
async fn pg_ephemeral_cache_and_single_runtime_guard_work_on_postgres() {
    let storage = Scratch::new();
    let cache = DataRoot::new(storage.0.join("ephemeral-cache"));
    let (config, pool, canonical_schema, prefix) = postgres_fixture(&storage.root()).await;
    let (canonical, writer) = CanonicalRuntime::open(config).await.unwrap();
    let ctx = owner(&canonical).await;
    let first_note = create(&canonical, &ctx, "ephemeral-one", "# Ephemeral 1\n".into()).await;
    let initial = ProjectionGeneration::new(GENERATION).unwrap();

    // Seed a stale leftover marker/file inside the ephemeral directory before boot.
    let stale_file = cache.root().join("v1/stale-leftover.tmp");
    std::fs::create_dir_all(stale_file.parent().unwrap()).unwrap();
    std::fs::write(&stale_file, b"leftover").unwrap();

    let start_ephemeral = || {
        ProjectorRuntime::start_postgres_ephemeral(
            canonical.clone(),
            projection_context(),
            pool.clone(),
            &prefix,
            cache.clone(),
            initial,
            ProjectionConfig::default(),
        )
    };
    let runtime1 = start_ephemeral().await.unwrap();
    assert!(
        !stale_file.exists(),
        "start_postgres_ephemeral must clear stale files on startup"
    );
    let engine1 = runtime1.engine();
    engine1
        .wait_for_projected(ctx.scope(), first_note.receipt.seq(), &budget())
        .await
        .unwrap();

    // A second concurrent runtime in the same process on the same cache root must be rejected.
    assert!(
        start_ephemeral().await.is_err(),
        "concurrent ProjectorRuntime on the same PostgreSQL cache root must be rejected"
    );

    // Drain and reacquire with the projector still idle. No structural
    // change will wake the feed, and the old gate must stay revoked.
    let fence = canonical.live_visibility_fence();
    let revocation = MaintenanceContext {
        authority: ServiceAuthority::admit(ServicePurpose::Revocation),
        budget: budget(),
    };
    for suspend_first in [false, true] {
        let old = fence.space(ctx.scope()).unwrap();
        let next = old
            .try_read()
            .unwrap()
            .owner_witness()
            .epoch()
            .checked_next()
            .unwrap();
        if suspend_first {
            canonical
                .suspend_projection_space(&projection_context(), ctx.scope())
                .await
                .unwrap();
        }
        canonical
            .drain_projection_owner(&revocation, ctx.scope())
            .await
            .unwrap();
        canonical
            .advance_space_lease(&revocation, ctx.scope(), next)
            .await
            .unwrap();
        engine1
            .wait_for_projected(ctx.scope(), first_note.receipt.seq(), &budget())
            .await
            .unwrap();
        assert!(old.try_read().is_err());
        assert_eq!(
            fence.try_read(ctx.scope()).unwrap().owner_witness().epoch(),
            next
        );
    }

    // Hold a retained snapshot across runtime1 shutdown to prove sequential
    // restart succeeds even while the old cache owner Arc is still pinned.
    let retained = engine1
        .acquire_snapshot(ctx.clone(), CausalBasis::Await(Default::default()))
        .await
        .unwrap();
    assert!(retained.lookup(&first_note.value.note).unwrap().is_some());
    drop(engine1);
    runtime1.shutdown().await.unwrap();

    let second_note = create(&canonical, &ctx, "ephemeral-two", "# Ephemeral 2\n".into()).await;
    let runtime2 = start_ephemeral().await.unwrap();
    runtime2
        .engine()
        .wait_for_projected(ctx.scope(), second_note.receipt.seq(), &budget())
        .await
        .unwrap();
    drop(retained);
    runtime2.shutdown().await.unwrap();
    writer.shutdown().await.unwrap();
    for schema in [
        canonical_schema,
        format!("{prefix}_g1"),
        format!("{prefix}_ctrl"),
    ] {
        ddl(&pool, format!("DROP SCHEMA IF EXISTS {schema} CASCADE")).await;
    }
    pool.close().await;
}
