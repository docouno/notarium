#![forbid(unsafe_code)]

mod support;

use notarium_canonical::{
    CanonicalConfig, CanonicalRuntime, CanonicalStore, CreateFolderSpec, CreateSpaceSpec,
    PgConnectConfig, PgTransport, SqlBackendConfig, build_pg_connect_options,
    observe_sqlite_canonical_witness,
};
use notarium_core::{
    DomainError,
    auth::SpaceKind,
    epoch::{DatabaseState, MarkerObservation, SUPPORTED_V1_EPOCH},
    error::{PortError, ValidationReason},
    ids::{LeaseEpoch, SpaceSeq},
    model::{HistoryScope, Lifecycle},
    ports::ServicePurpose,
    value::Timestamp,
};
use sqlx::Connection;

use crate::support::{
    StorageTestFixtures, TempDataRoot, assert_validation_err, maintenance_ctx, sample_folder_id,
    sample_incarnation, sample_installation_id, sample_note_id, sample_principal_id,
    sample_space_id,
};

#[cfg(target_os = "linux")]
#[tokio::test]
async fn sqlite_access_time_policy_applies_to_new_database_files() {
    use rustix::fs::{IFlags, ioctl_getflags, ioctl_setflags};
    use std::fs::{self, File};

    let root = TempDataRoot::new("sqlite-inode-policy");
    let data = root.data_root();
    let probe = data.root().join("probe");
    fs::create_dir_all(&probe).unwrap();
    let dir = File::open(&probe).unwrap();
    let Ok(flags) = ioctl_getflags(&dir) else {
        return;
    };
    if ioctl_setflags(&dir, flags | IFlags::NOATIME).is_err() {
        return;
    }
    let expected = ioctl_getflags(File::create(probe.join("child")).unwrap()).unwrap();
    let db = data.canonical();
    let parent = db.parent().unwrap();
    fs::create_dir_all(parent).unwrap();
    let prior = parent.join("existing-file");
    let original = ioctl_getflags(File::create(&prior).unwrap()).unwrap();
    let config = CanonicalConfig::local_default(sample_installation_id(51), data.clone());
    let (_, runtime) = CanonicalRuntime::open(config).await.unwrap();
    runtime.shutdown().await.unwrap();

    assert!(
        ioctl_getflags(File::open(parent).unwrap())
            .unwrap()
            .contains(IFlags::NOATIME)
    );
    assert_eq!(
        ioctl_getflags(File::open(prior).unwrap()).unwrap(),
        original
    );
    let actual = ioctl_getflags(File::open(db).unwrap()).unwrap();
    assert_eq!(
        actual.contains(IFlags::NOATIME),
        expected.contains(IFlags::NOATIME)
    );
}

#[tokio::test]
async fn postgres_tcp_requires_a_verified_server_and_redacts_credentials() {
    use sqlx::postgres::PgSslMode;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .unwrap();
    let config = PgConnectConfig {
        transport: PgTransport::Tcp {
            host: "127.0.0.1".into(),
            port: listener.local_addr().unwrap().port(),
            root_cert: None,
        },
        username: "fixture-user-marker".into(),
        password: "fixture-password-marker".into(),
        database: "canonical".into(),
    };
    let sql = SqlBackendConfig::postgres_default(config.clone(), "v1_canonical");
    let diagnostic = format!("{sql:?}");
    assert!(!diagnostic.contains(&config.password));
    assert!(!diagnostic.contains(&config.username));
    let options = build_pg_connect_options(&config);
    assert!(matches!(options.get_ssl_mode(), PgSslMode::VerifyFull));
    assert_eq!(options.get_host(), "127.0.0.1");

    // A PostgreSQL server can decline the initial SSL request before authentication.
    let server = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        let mut ssl_request = [0u8; 8];
        stream.read_exact(&mut ssl_request).await.unwrap();
        assert_eq!(ssl_request, [0, 0, 0, 8, 4, 210, 22, 47]);
        stream.write_all(b"N").await.unwrap();
        let mut byte = [0];
        assert_eq!(stream.read(&mut byte).await.unwrap(), 0);
    });
    let connection = sqlx::PgConnection::connect_with(&options).await;
    assert!(matches!(connection, Err(sqlx::Error::Tls(_))));
    server.await.unwrap();
}

#[tokio::test]
async fn postgres_open_rejects_fsync_off_before_creating_the_schema() {
    let mut fixtures = StorageTestFixtures::load_required();
    fixtures.pg_port = fixtures
        .pg_fsync_off_port
        .expect("isolated fsync-off test server");
    fixtures.pg_database = "postgres".into();
    let mut observer = fixtures.open_raw_pg().await;
    let (sync, fsync): (String, String) =
        sqlx::query_as("SELECT current_setting('synchronous_commit'), current_setting('fsync')")
            .fetch_one(&mut observer)
            .await
            .unwrap();
    assert_eq!((sync.as_str(), fsync.as_str()), ("on", "off"));

    let schema = fixtures.fresh_pg_schema();
    let cfg = fixtures
        .open_pg_s3_config(sample_installation_id(53), &schema)
        .await;
    let Err(failure) = CanonicalRuntime::open(cfg).await else {
        panic!("fsync-off startup must fail");
    };
    assert_eq!(
        failure,
        notarium_canonical::codec::internal_not_committed(
            "pg_fsync_disabled",
            "PostgreSQL fsync=off, expected on",
        )
    );
    let created: bool = sqlx::query_scalar("SELECT to_regnamespace($1) IS NOT NULL")
        .bind(&schema)
        .fetch_one(&mut observer)
        .await
        .unwrap();
    assert!(
        !created,
        "durability verification precedes schema migration"
    );
}

#[tokio::test]
async fn l1_sqlite_bootstrap_witness_owner_lock_and_fail_closed_guards() {
    let temp = TempDataRoot::new("l1-sqlite-boot");
    let install = sample_installation_id(1);

    // Before bootstrap, canonical witness is Missing.
    assert_eq!(
        observe_sqlite_canonical_witness(&temp.data_root()).await,
        MarkerObservation::Missing
    );

    let cfg = CanonicalConfig::local_default(install.clone(), temp.data_root());
    let mut invalid_timer = cfg.clone();
    if let SqlBackendConfig::Sqlite {
        wal_reset_cycle_deadline,
        ..
    } = &mut invalid_timer.sql
    {
        *wal_reset_cycle_deadline = std::time::Duration::MAX;
    }
    assert_validation_err(
        &CanonicalRuntime::open(invalid_timer).await.map(|_| ()),
        ValidationReason::InvalidRange,
    );
    assert_eq!(
        observe_sqlite_canonical_witness(&temp.data_root()).await,
        MarkerObservation::Missing
    );
    let (store, runtime) = CanonicalRuntime::open(cfg.clone())
        .await
        .expect("initial SQLite canonical open");

    assert_eq!(runtime.witness().epoch_version, SUPPORTED_V1_EPOCH);
    assert_eq!(runtime.witness().installation_id, install);
    assert_eq!(runtime.witness().state, DatabaseState::Ready);

    // Non-mutating witness classifier agrees while runtime is open.
    let observed = observe_sqlite_canonical_witness(&temp.data_root()).await;
    assert_eq!(
        observed,
        MarkerObservation::Present(runtime.witness().clone())
    );

    // Second instance on the same DataRoot must fail closed due to DataRootOwnerLock.
    let second_open = CanonicalRuntime::open(cfg.clone()).await;
    assert!(
        second_open.is_err(),
        "second runtime on active DataRoot must fail closed"
    );
    drop(store);

    runtime.shutdown().await.expect("clean SQLite shutdown");

    assert_eq!(
        observe_sqlite_canonical_witness(&temp.data_root()).await,
        observed
    );
    let (_, reopened) = CanonicalRuntime::open(cfg.clone())
        .await
        .expect("reopen current SQLite schema");
    reopened.shutdown().await.unwrap();

    // Installation mismatch must fail closed.
    let wrong_install_cfg =
        CanonicalConfig::local_default(sample_installation_id(2), temp.data_root());
    assert!(CanonicalRuntime::open(wrong_install_cfg).await.is_err());

    // Newer schema_version must fail closed and classify witness as Invalid.
    {
        let mut raw = temp.open_raw_sqlite().await;
        sqlx::query("UPDATE schema_meta SET schema_version = 999 WHERE singleton_id = 1")
            .execute(&mut raw)
            .await
            .expect("bump schema_version");
        let _ = raw.close().await;
    }
    assert_eq!(
        observe_sqlite_canonical_witness(&temp.data_root()).await,
        MarkerObservation::Invalid
    );
    assert!(CanonicalRuntime::open(cfg.clone()).await.is_err());

    // Restore schema_version, then test incomplete migration_state = 'migrating'.
    {
        let mut raw = temp.open_raw_sqlite().await;
        sqlx::query(
            "UPDATE schema_meta SET schema_version = $1, migration_state = 'migrating' WHERE singleton_id = 1",
        )
        .bind(i64::from(notarium_canonical::CANONICAL_SCHEMA_VERSION))
        .execute(&mut raw)
        .await
        .expect("set migrating");
        let _ = raw.close().await;
    }
    assert!(CanonicalRuntime::open(cfg.clone()).await.is_err());

    // Restore migration_state = 'ready', then tamper manifest_checksum.
    let orig_checksum: Vec<u8> = {
        let mut raw = temp.open_raw_sqlite().await;
        let cs: Vec<u8> =
            sqlx::query_scalar("SELECT manifest_checksum FROM schema_meta WHERE singleton_id = 1")
                .fetch_one(&mut raw)
                .await
                .expect("read checksum");
        let mut tampered = cs.clone();
        tampered[0] ^= 0xff;
        sqlx::query(
            "UPDATE schema_meta SET migration_state = 'ready', manifest_checksum = ? WHERE singleton_id = 1",
        )
        .bind(&tampered)
        .execute(&mut raw)
        .await
        .expect("tamper checksum");
        let _ = raw.close().await;
        cs
    };
    assert_eq!(
        observe_sqlite_canonical_witness(&temp.data_root()).await,
        MarkerObservation::Invalid
    );
    assert!(CanonicalRuntime::open(cfg.clone()).await.is_err());

    // Restore valid checksum, then inject a forbidden table / virtual table and verify catalog rejection.
    {
        let mut raw = temp.open_raw_sqlite().await;
        sqlx::query("UPDATE schema_meta SET manifest_checksum = ? WHERE singleton_id = 1")
            .bind(&orig_checksum)
            .execute(&mut raw)
            .await
            .expect("restore checksum");
        sqlx::query("CREATE TABLE rogue_shadow (x INTEGER)")
            .execute(&mut raw)
            .await
            .expect("inject rogue table");
        let _ = raw.close().await;
    }
    assert!(
        CanonicalRuntime::open(cfg).await.is_err(),
        "rogue / shadow table in canonical SQLite must fail closed"
    );
}

#[tokio::test]
async fn l1_postgres_bootstrap_idempotence_and_fail_closed_guards() {
    let fixtures = StorageTestFixtures::load_required();
    let schema = fixtures.fresh_pg_schema();
    let install = sample_installation_id(3);

    let cfg = fixtures.open_pg_s3_config(install.clone(), &schema).await;
    let (_store, runtime) = CanonicalRuntime::open(cfg.clone())
        .await
        .expect("initial PostgreSQL 16 canonical open");

    assert_eq!(runtime.witness().epoch_version, SUPPORTED_V1_EPOCH);
    assert_eq!(runtime.witness().installation_id, install);
    assert_eq!(runtime.witness().state, DatabaseState::Ready);
    runtime.shutdown().await.expect("clean PG shutdown");

    // Reopen same schema idempotently.
    let cfg2 = fixtures.open_pg_s3_config(install.clone(), &schema).await;
    let (_store2, runtime2) = CanonicalRuntime::open(cfg2.clone())
        .await
        .expect("idempotent PG reopen");
    runtime2.shutdown().await.expect("second PG shutdown");

    // Verify full blob_references indexes and payload size constraints on clean v1 PG DDL.
    let mut raw = fixtures.open_raw_pg().await;
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "SET search_path TO \"{schema}\""
    )))
    .execute(&mut raw)
    .await
    .unwrap();
    let sliceable: bool = sqlx::query_scalar(
        "SELECT attstorage = 'e' FROM pg_catalog.pg_attribute
         WHERE attrelid = 'collab_sessions'::regclass AND attname = 'yrs_snapshot_blob'",
    )
    .fetch_one(&mut raw)
    .await
    .unwrap();
    assert!(
        sliceable,
        "checkpoint reads must not inflate the entire TOAST value"
    );
    let reference_indexes: Vec<String> = sqlx::query_scalar(
        "SELECT indexdef FROM pg_indexes WHERE schemaname=current_schema()
         AND tablename='blob_references' ORDER BY indexname",
    )
    .fetch_all(&mut raw)
    .await
    .unwrap();
    for key in [
        "(space_id, owner_kind, owner_id)",
        "(space_id, content_blake3)",
    ] {
        assert!(
            reference_indexes.iter().any(|def| def.ends_with(key)),
            "missing full index on {key}"
        );
    }
    sqlx::raw_sql(
        "INSERT INTO spaces VALUES ('sp_00000000000000000000000000000001',decode('00000000000000000000000000000000','hex'),'root','home','home','personal','owner','active',1,0,0,'{}',0,0);
         INSERT INTO content_jobs(space_id,job_id,job_kind,payload_msgpack,state,lease_epoch,artifacts_json,result_msgpack,created_seq,updated_seq)
         VALUES ('sp_00000000000000000000000000000001','j','backup',decode('80','hex'),'queued',0,'[]',decode(repeat('aa',8192),'hex'),1,1);
         INSERT INTO account_catalog_receipts VALUES ('owner','actor','key',decode(repeat('00',32),'hex'),decode(repeat('aa',4096),'hex'))",
    )
    .execute(&mut raw)
    .await
    .unwrap();
    let oversized = sqlx::query(
        "UPDATE account_catalog_receipts SET result_msgpack=decode(repeat('aa',4097),'hex')",
    )
    .execute(&mut raw)
    .await
    .unwrap_err();
    assert_eq!(
        oversized.as_database_error().unwrap().code().as_deref(),
        Some("23514")
    );
    raw.close().await.unwrap();

    // Wrong installation fails closed.
    let wrong_cfg = fixtures
        .open_pg_s3_config(sample_installation_id(4), &schema)
        .await;
    assert!(CanonicalRuntime::open(wrong_cfg).await.is_err());

    // Newer schema_version fails closed on PG.
    {
        let mut raw = fixtures.open_raw_pg().await;
        let sql = format!(
            "UPDATE \"{schema}\".schema_meta SET schema_version = 999 WHERE singleton_id = 1"
        );
        sqlx::query(sqlx::AssertSqlSafe(sql))
            .execute(&mut raw)
            .await
            .expect("bump PG schema_version");
        let _ = raw.close().await;
    }
    assert!(
        CanonicalRuntime::open(fixtures.open_pg_s3_config(install.clone(), &schema).await)
            .await
            .is_err()
    );

    // Restore schema_version, test migration_state = 'migrating' fails closed on PG.
    {
        let mut raw = fixtures.open_raw_pg().await;
        let sql = format!(
            "UPDATE \"{schema}\".schema_meta SET schema_version = $1, migration_state = 'migrating' WHERE singleton_id = 1"
        );
        sqlx::query(sqlx::AssertSqlSafe(sql))
            .bind(notarium_canonical::CANONICAL_SCHEMA_VERSION as i32)
            .execute(&mut raw)
            .await
            .expect("set PG migrating");
        let _ = raw.close().await;
    }
    assert!(
        CanonicalRuntime::open(fixtures.open_pg_s3_config(install, &schema).await)
            .await
            .is_err()
    );

    // A different baseline at the same schema version must stay untouched.
    let mut raw = fixtures.open_raw_pg().await;
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "UPDATE \"{schema}\".schema_meta SET migration_state='ready',
         manifest_checksum=decode(repeat('00',32),'hex') WHERE singleton_id=1"
    )))
    .execute(&mut raw)
    .await
    .unwrap();
    assert!(CanonicalRuntime::open(cfg).await.is_err());
    let checksum: Vec<u8> = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "SELECT manifest_checksum FROM \"{schema}\".schema_meta WHERE singleton_id=1"
    )))
    .fetch_one(&mut raw)
    .await
    .unwrap();
    assert_eq!(checksum, [0; 32]);
    raw.close().await.unwrap();
    fixtures.drop_pg_schema(&schema).await;
}

#[tokio::test]
async fn l1_semantic_parity_sqlite_and_postgres() {
    // 1. Run full L1 semantic suite on SQLite.
    {
        let temp = TempDataRoot::new("l1-sem-sqlite");
        let cfg = CanonicalConfig::local_default(sample_installation_id(10), temp.data_root());
        let (store, runtime) = CanonicalRuntime::open(cfg)
            .await
            .expect("open SQLite for semantic L1");
        run_semantic_l1_suite(&store).await;
        verify_sqlite_mid_command_and_purge_fence(&store, &temp).await;
        runtime.shutdown().await.expect("shutdown SQLite");
    }

    // 2. Run identical L1 semantic suite on PostgreSQL 16.
    {
        let fixtures = StorageTestFixtures::load_required();
        let schema = fixtures.fresh_pg_schema();
        let cfg = fixtures
            .open_pg_s3_config(sample_installation_id(11), &schema)
            .await;
        let (store, runtime) = CanonicalRuntime::open(cfg)
            .await
            .expect("open PostgreSQL 16 for semantic L1");
        run_semantic_l1_suite(&store).await;
        verify_postgres_mid_command_and_purge_fence(&store, &fixtures, &schema).await;
        runtime.shutdown().await.expect("shutdown PG");
        fixtures.drop_pg_schema(&schema).await;
    }
}

async fn run_semantic_l1_suite(store: &CanonicalStore) {
    let owner = sample_principal_id(1);
    let space_a = sample_space_id(1);
    let inc_a = sample_incarnation(1);
    let root_a = sample_folder_id(1);
    let epoch_1 = LeaseEpoch::new(1).unwrap();

    // Nanosecond pre-1970 Timestamp roundtrip!
    let pre_epoch_ts = Timestamp::from_unix_parts(-1, 987_654_321).unwrap();
    let rec_a = store
        .create_space(CreateSpaceSpec {
            space_id: space_a.clone(),
            incarnation: inc_a,
            root_folder_id: root_a.clone(),
            slug: "Caf\u{00e9}-Workspace".to_owned(), // NFC
            kind: SpaceKind::Shared,
            owner: owner.clone(),
            active_epoch: epoch_1,
            initial_last_seq: SpaceSeq::ZERO,
            created_at: Some(pre_epoch_ts),
        })
        .await
        .expect("create space A");

    assert_eq!(rec_a.created_at, pre_epoch_ts);
    let fetched_a = store.get_space(&space_a).await.expect("get space A");
    assert_eq!(fetched_a.created_at, pre_epoch_ts);
    assert_eq!(fetched_a.root_folder_id, root_a);

    // Duplicate Space slug using NFD + uppercase must fail with PathConflict.
    let dup_space = store
        .create_space(CreateSpaceSpec {
            space_id: sample_space_id(99),
            incarnation: sample_incarnation(99),
            root_folder_id: sample_folder_id(99),
            slug: "CAF\u{0045}\u{0301}-WORKSPACE".to_owned(), // NFD + uppercase
            kind: SpaceKind::Personal,
            owner: owner.clone(),
            active_epoch: epoch_1,
            initial_last_seq: SpaceSeq::ZERO,
            created_at: None,
        })
        .await;
    assert!(
        matches!(
            dup_space,
            Err(PortError::Domain(DomainError::PathConflict { .. }))
        ),
        "NFD/case-variant Space slug must collide: {dup_space:?}"
    );

    // Create Space B with year-9999 nanosecond timestamp & test cross-Space parent rejection.
    let space_b = sample_space_id(2);
    let inc_b = sample_incarnation(2);
    let root_b = sample_folder_id(2);
    let far_future_ts = Timestamp::parse("9999-12-31T23:59:59.123456789Z").unwrap();
    let rec_b = store
        .create_space(CreateSpaceSpec {
            space_id: space_b.clone(),
            incarnation: inc_b,
            root_folder_id: root_b.clone(),
            slug: "space-b".to_owned(),
            kind: SpaceKind::Personal,
            owner: owner.clone(),
            active_epoch: epoch_1,
            initial_last_seq: SpaceSeq::ZERO,
            created_at: Some(far_future_ts),
        })
        .await
        .expect("create space B");
    assert_eq!(
        store.get_space(&space_b).await.unwrap().created_at,
        far_future_ts
    );

    let scope_a = HistoryScope {
        space_id: space_a.clone(),
        incarnation: inc_a,
    };
    let _ = rec_b;

    // Cross-Space parent FolderId (passing root_b into Space A) must fail with ResourceNotFound!
    let cross_parent_res = store
        .create_folder(CreateFolderSpec {
            scope: scope_a.clone(),
            active_epoch: epoch_1,
            folder_id: sample_folder_id(10),
            parent: Some(root_b.clone()),
            slug: "cross-leak".to_owned(),
            display_name: "Cross Leak".to_owned(),
            is_project: false,
            project_slug: None,
            actor: owner.clone(),
            timestamp: None,
        })
        .await;
    assert!(
        matches!(
            cross_parent_res,
            Err(PortError::Domain(DomainError::ResourceNotFound))
        ),
        "cross-Space parent folder must return ResourceNotFound, got {cross_parent_res:?}"
    );

    // Root folder protection: cannot trash root folder.
    let root_rev_rec = store
        .read_entity_revision_at_cutoff(&scope_a, "folder", root_a.as_str(), Some(SpaceSeq::ZERO))
        .await
        .expect("read root folder rev")
        .expect("root folder rev present");

    let trash_root_res = store
        .set_folder_lifecycle(
            &scope_a,
            epoch_1,
            &root_a,
            &root_rev_rec.revision_id,
            Lifecycle::Trashed,
            &owner,
            None,
        )
        .await;
    assert_validation_err(&trash_root_res, ValidationReason::InvalidState);

    // Create child folder 1 under root (`parent = None` normalizes to `root_a`), as a project.
    let fld_1 = sample_folder_id(11);
    let (_fld_ref_1, rev_1_create, seq_1) = store
        .create_folder(CreateFolderSpec {
            scope: scope_a.clone(),
            active_epoch: epoch_1,
            folder_id: fld_1.clone(),
            parent: None,
            slug: "Caf\u{00e9}".to_owned(), // NFC
            display_name: "Café Notes".to_owned(),
            is_project: true,
            project_slug: Some("Proj-Alpha".to_owned()),
            actor: owner.clone(),
            timestamp: Some(far_future_ts),
        })
        .await
        .expect("create folder 1");
    assert_eq!(seq_1.get(), 1);

    // Sibling collision under Unicode NFD + casefold ("CAFE\u{0301}" vs "Café").
    let sibling_dup = store
        .create_folder(CreateFolderSpec {
            scope: scope_a.clone(),
            active_epoch: epoch_1,
            folder_id: sample_folder_id(12),
            parent: Some(root_a.clone()),
            slug: "caf\u{0065}\u{0301}".to_owned(), // NFD
            display_name: "Duplicate Café".to_owned(),
            is_project: false,
            project_slug: None,
            actor: owner.clone(),
            timestamp: None,
        })
        .await;
    assert!(matches!(
        sibling_dup,
        Err(PortError::Domain(DomainError::PathConflict { .. }))
    ));

    // Active project_slug collision in another folder ("proj-alpha").
    let proj_dup = store
        .create_folder(CreateFolderSpec {
            scope: scope_a.clone(),
            active_epoch: epoch_1,
            folder_id: sample_folder_id(13),
            parent: Some(root_a.clone()),
            slug: "other-folder".to_owned(),
            display_name: "Other Folder".to_owned(),
            is_project: true,
            project_slug: Some("PROJ-ALPHA".to_owned()),
            actor: owner.clone(),
            timestamp: None,
        })
        .await;
    assert!(matches!(
        proj_dup,
        Err(PortError::Domain(DomainError::PathConflict { .. }))
    ));

    // Trash fld_1 -> frees both its sibling slug and its project_slug!
    let (rev_1_trash, seq_2) = store
        .set_folder_lifecycle(
            &scope_a,
            epoch_1,
            &fld_1,
            &rev_1_create,
            Lifecycle::Trashed,
            &owner,
            None,
        )
        .await
        .expect("trash fld_1");
    assert_eq!(seq_2.get(), 2);

    // Now creating fld_2 with NFD "cafe\u{0301}" succeeds because fld_1 is Trashed!
    let fld_2 = sample_folder_id(14);
    let (_fld_ref_2, rev_2_create, seq_3) = store
        .create_folder(CreateFolderSpec {
            scope: scope_a.clone(),
            active_epoch: epoch_1,
            folder_id: fld_2.clone(),
            parent: None,
            slug: "cafe\u{0301}".to_owned(),
            display_name: "Replacement Café".to_owned(),
            is_project: false,
            project_slug: None,
            actor: owner.clone(),
            timestamp: None,
        })
        .await
        .expect("create replacement sibling while fld_1 trashed");
    assert_eq!(seq_3.get(), 3);

    // Restoring fld_1 while fld_2 occupies the active sibling slug must return PathConflict without data loss!
    let restore_conflict = store
        .set_folder_lifecycle(
            &scope_a,
            epoch_1,
            &fld_1,
            &rev_1_trash,
            Lifecycle::Active,
            &owner,
            None,
        )
        .await;
    assert!(
        matches!(
            restore_conflict,
            Err(PortError::Domain(DomainError::PathConflict { .. }))
        ),
        "restore collision must return PathConflict: {restore_conflict:?}"
    );

    // Trash fld_2, then restore fld_1 -> succeeds cleanly!
    let (_rev_2_trash, seq_4) = store
        .set_folder_lifecycle(
            &scope_a,
            epoch_1,
            &fld_2,
            &rev_2_create,
            Lifecycle::Trashed,
            &owner,
            None,
        )
        .await
        .expect("trash fld_2");
    assert_eq!(seq_4.get(), 4);

    let (rev_1_restore, seq_5) = store
        .set_folder_lifecycle(
            &scope_a,
            epoch_1,
            &fld_1,
            &rev_1_trash,
            Lifecycle::Active,
            &owner,
            None,
        )
        .await
        .expect("restore fld_1 after freeing slug");
    assert_eq!(seq_5.get(), 5);

    // Immutable cutoff reads across fld_1's history:
    // cutoff=0 -> None; cutoff=1 -> rev_1_create; cutoff=2 -> rev_1_trash; cutoff=5 / None -> rev_1_restore.
    assert!(
        store
            .read_entity_revision_at_cutoff(
                &scope_a,
                "folder",
                fld_1.as_str(),
                Some(SpaceSeq::ZERO)
            )
            .await
            .unwrap()
            .is_none()
    );
    assert_eq!(
        store
            .read_entity_revision_at_cutoff(&scope_a, "folder", fld_1.as_str(), Some(seq_1))
            .await
            .unwrap()
            .unwrap()
            .revision_id,
        rev_1_create
    );
    assert_eq!(
        store
            .read_entity_revision_at_cutoff(&scope_a, "folder", fld_1.as_str(), Some(seq_2))
            .await
            .unwrap()
            .unwrap()
            .revision_id,
        rev_1_trash
    );
    assert_eq!(
        store
            .read_entity_revision_at_cutoff(&scope_a, "folder", fld_1.as_str(), None)
            .await
            .unwrap()
            .unwrap()
            .revision_id,
        rev_1_restore
    );

    // Cutoff beyond last_seq returns InvalidCutoff.
    let future_cutoff = store
        .read_entity_revision_at_cutoff(
            &scope_a,
            "folder",
            fld_1.as_str(),
            Some(SpaceSeq::new(999).unwrap()),
        )
        .await;
    assert_validation_err(&future_cutoff, ValidationReason::InvalidCutoff);

    // Query plan certification: must select `idx_revisions_entity_vis_seq` on both SQLite and PostgreSQL 16!
    let plan = store
        .explain_immutable_revision_query_plan(&space_a, "folder", fld_1.as_str(), seq_5)
        .await
        .expect("explain query plan");
    assert!(
        plan.contains("idx_revisions_entity_vis_seq"),
        "expected immutable revision query plan to use idx_revisions_entity_vis_seq, got:\n{plan}"
    );

    // Lease turnover (`advance_space_lease`) & stale lease rejection.
    let wrong_purpose_ctx = maintenance_ctx(ServicePurpose::Projection);
    assert!(
        store
            .advance_space_lease(&wrong_purpose_ctx, &scope_a, LeaseEpoch::new(2).unwrap())
            .await
            .is_err()
    );

    let revoc_ctx = maintenance_ctx(ServicePurpose::Revocation);
    let epoch_2 = store
        .advance_space_lease(&revoc_ctx, &scope_a, LeaseEpoch::new(2).unwrap())
        .await
        .expect("advance space lease to epoch 2");
    assert_eq!(epoch_2.get(), 2);

    let stale_epoch_write = store
        .create_folder(CreateFolderSpec {
            scope: scope_a.clone(),
            active_epoch: epoch_1, // stale!
            folder_id: sample_folder_id(20),
            parent: None,
            slug: "stale-epoch".to_owned(),
            display_name: "Stale Epoch".to_owned(),
            is_project: false,
            project_slug: None,
            actor: owner.clone(),
            timestamp: None,
        })
        .await;
    assert_validation_err(&stale_epoch_write, ValidationReason::InvalidAuthority);

    // SpaceSeq::MAX overflow guard: Space initialized at SpaceSeq::MAX rejects mutation BEFORE any side effect!
    let max_space = sample_space_id(50);
    let max_inc = sample_incarnation(50);
    let max_root = sample_folder_id(50);
    store
        .create_space(CreateSpaceSpec {
            space_id: max_space.clone(),
            incarnation: max_inc,
            root_folder_id: max_root,
            slug: "max-seq-space".to_owned(),
            kind: SpaceKind::Personal,
            owner: owner.clone(),
            active_epoch: epoch_1,
            initial_last_seq: SpaceSeq::MAX,
            created_at: None,
        })
        .await
        .expect("create max-seq space");

    let overflow_res = store
        .create_folder(CreateFolderSpec {
            scope: HistoryScope {
                space_id: max_space.clone(),
                incarnation: max_inc,
            },
            active_epoch: epoch_1,
            folder_id: sample_folder_id(51),
            parent: None,
            slug: "overflow-folder".to_owned(),
            display_name: "Overflow Folder".to_owned(),
            is_project: false,
            project_slug: None,
            actor: owner,
            timestamp: None,
        })
        .await;
    assert_validation_err(&overflow_res, ValidationReason::SequenceOverflow);
    assert_eq!(
        store.get_space(&max_space).await.unwrap().last_seq,
        SpaceSeq::MAX
    );
}

async fn verify_sqlite_mid_command_and_purge_fence(store: &CanonicalStore, temp: &TempDataRoot) {
    let space_a = sample_space_id(1);
    let inc_a = sample_incarnation(1);
    let scope_a = HistoryScope {
        space_id: space_a.clone(),
        incarnation: inc_a,
    };
    let fenced_note = sample_note_id(77);

    // Insert a 2-event command (seqs 6..=7) and a revision_purge_fences row via raw SQLite connection,
    // then verify mid-command cutoff (seq 6) returns InvalidCutoff while command-end (seq 7) succeeds,
    // and fenced note read returns ResourceNotFound.
    {
        let mut raw = temp.open_raw_sqlite().await;
        sqlx::query("UPDATE spaces SET last_seq = 7 WHERE space_id = ?")
            .bind(space_a.as_str())
            .execute(&mut raw)
            .await
            .unwrap();
        sqlx::query(
            "INSERT INTO change_commands (space_id, history_incarnation, command_id, first_seq, last_seq, command_kind, payload_id, committed_at_ms)
             VALUES (?, ?, 'cmd_multi', 6, 7, 'batch', NULL, 1000)",
        )
        .bind(space_a.as_str())
        .bind(inc_a.as_bytes().as_slice())
        .execute(&mut raw)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO revision_purge_fences (space_id, history_incarnation, note_id, purge_seq, old_identity_state, successor_note_id, created_at_sec, created_at_nsec, was_project_memory)
             VALUES (?, ?, ?, 7, 'purged', NULL, 1000, 0, 0)",
        )
        .bind(space_a.as_str())
        .bind(inc_a.as_bytes().as_slice())
        .bind(fenced_note.as_str())
        .execute(&mut raw)
        .await
        .unwrap();
        let _ = raw.close().await;
    }

    let mid_cut = store
        .read_entity_revision_at_cutoff(
            &scope_a,
            "folder",
            sample_folder_id(11).as_str(),
            Some(SpaceSeq::new(6).unwrap()),
        )
        .await;
    assert_validation_err(&mid_cut, ValidationReason::InvalidCutoff);

    let end_cut = store
        .read_entity_revision_at_cutoff(
            &scope_a,
            "folder",
            sample_folder_id(11).as_str(),
            Some(SpaceSeq::new(7).unwrap()),
        )
        .await;
    assert!(end_cut.expect("command-end cutoff 7 valid").is_some());

    let fenced_read = store
        .read_entity_revision_at_cutoff(
            &scope_a,
            "note",
            fenced_note.as_str(),
            Some(SpaceSeq::new(5).unwrap()),
        )
        .await;
    assert!(matches!(
        fenced_read,
        Err(PortError::Domain(DomainError::ResourceNotFound))
    ));
}

async fn verify_postgres_mid_command_and_purge_fence(
    store: &CanonicalStore,
    fixtures: &StorageTestFixtures,
    schema: &str,
) {
    let space_a = sample_space_id(1);
    let inc_a = sample_incarnation(1);
    let scope_a = HistoryScope {
        space_id: space_a.clone(),
        incarnation: inc_a,
    };
    let fenced_note = sample_note_id(77);

    {
        let mut raw = fixtures.open_raw_pg().await;
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "SET search_path TO \"{schema}\""
        )))
        .execute(&mut raw)
        .await
        .unwrap();
        sqlx::query("UPDATE spaces SET last_seq = 7 WHERE space_id = $1")
            .bind(space_a.as_str())
            .execute(&mut raw)
            .await
            .unwrap();
        sqlx::query(
            "INSERT INTO change_commands (space_id, history_incarnation, command_id, first_seq, last_seq, command_kind, payload_id, committed_at_ms)
             VALUES ($1, $2, 'cmd_multi', 6, 7, 'batch', NULL, 1000)",
        )
        .bind(space_a.as_str())
        .bind(inc_a.as_bytes().as_slice())
        .execute(&mut raw)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO revision_purge_fences (space_id, history_incarnation, note_id, purge_seq, old_identity_state, successor_note_id, created_at_sec, created_at_nsec, was_project_memory)
             VALUES ($1, $2, $3, 7, 'purged', NULL, 1000, 0, 0)",
        )
        .bind(space_a.as_str())
        .bind(inc_a.as_bytes().as_slice())
        .bind(fenced_note.as_str())
        .execute(&mut raw)
        .await
        .unwrap();
        let _ = raw.close().await;
    }

    let mid_cut = store
        .read_entity_revision_at_cutoff(
            &scope_a,
            "folder",
            sample_folder_id(11).as_str(),
            Some(SpaceSeq::new(6).unwrap()),
        )
        .await;
    assert_validation_err(&mid_cut, ValidationReason::InvalidCutoff);

    let end_cut = store
        .read_entity_revision_at_cutoff(
            &scope_a,
            "folder",
            sample_folder_id(11).as_str(),
            Some(SpaceSeq::new(7).unwrap()),
        )
        .await;
    assert!(end_cut.expect("PG command-end cutoff 7 valid").is_some());

    let fenced_read = store
        .read_entity_revision_at_cutoff(
            &scope_a,
            "note",
            fenced_note.as_str(),
            Some(SpaceSeq::new(5).unwrap()),
        )
        .await;
    assert!(matches!(
        fenced_read,
        Err(PortError::Domain(DomainError::ResourceNotFound))
    ));
}

#[tokio::test]
async fn l1_long_incompressible_title_fold_succeeds_in_sqlite_and_postgres_v9_index() {
    use notarium_core::ids::{CommandKey, ContentDigest, GrantId, RequestId};
    use notarium_core::ports::{CreateNote, Mutation, NoteWritePort, Preconditions, SpaceContext};
    use notarium_core::receipt::CommandIdentity;

    // 8192 incompressible hex characters (128 distinct blake3 chunks): exceeds PG16's 8 KiB
    // B-tree item limit if indexed verbatim, but fits cleanly in the bounded 256-char prefix index.
    let mut long_title = String::with_capacity(8192);
    for i in 0u16..128 {
        let digest = blake3::hash(&i.to_be_bytes());
        long_title.push_str(&digest.to_hex());
    }
    assert_eq!(long_title.len(), 8192);
    let body = format!("# {long_title}\n\nbody\n");

    let run_case = |store: CanonicalStore| {
        let body = body.clone();
        let long_title = long_title.clone();
        async move {
            let owner = sample_principal_id(41);
            let space_id = sample_space_id(41);
            let inc = sample_incarnation(41);
            let root = sample_folder_id(41);
            let scope = HistoryScope {
                space_id: space_id.clone(),
                incarnation: inc,
            };
            store
                .create_space(CreateSpaceSpec {
                    space_id: space_id.clone(),
                    incarnation: inc,
                    root_folder_id: root.clone(),
                    slug: "long-title-space".to_owned(),
                    kind: SpaceKind::Personal,
                    owner: owner.clone(),
                    active_epoch: LeaseEpoch::new(1).unwrap(),
                    initial_last_seq: SpaceSeq::ZERO,
                    created_at: None,
                })
                .await
                .expect("create space");
            let auth = notarium_core::auth::EngineAuthContext::for_human(
                notarium_core::auth::VerifiedHuman::attest(
                    owner.clone(),
                    GrantId::from_bytes([41; 16]),
                    std::collections::BTreeMap::from([(
                        space_id.clone(),
                        notarium_core::auth::SpaceGrant {
                            role: notarium_core::auth::SpaceRole::Owner,
                            read_classes: std::collections::BTreeSet::from([
                                notarium_core::classes::DocClass::UserDoc,
                            ]),
                            write_classes: std::collections::BTreeSet::from([
                                notarium_core::classes::DocClass::UserDoc,
                            ]),
                            project_root: None,
                        },
                    )]),
                    false,
                ),
            );
            let ctx = SpaceContext::new(
                auth,
                scope.clone(),
                notarium_core::ports::CallBudget {
                    request: RequestId::from_bytes([41; 16]),
                    cancellation: notarium_core::ports::Cancellation::default(),
                    remaining: std::time::Duration::from_secs(10),
                },
            )
            .unwrap();
            let created = store
                .create_note(
                    ctx.clone(),
                    Mutation {
                        identity: CommandIdentity {
                            scope: scope.clone(),
                            actor: owner.clone(),
                            key: CommandKey::from_bytes([41; 16]),
                            hash: ContentDigest::from_bytes(
                                *blake3::hash(body.as_bytes()).as_bytes(),
                            ),
                        },
                        preconditions: Preconditions::default(),
                        input: CreateNote {
                            note: sample_note_id(41),
                            parent: None,
                            slug: "long-h1".to_owned(),
                            class: notarium_core::classes::DocClass::UserDoc,
                            carrier: body,
                            folder_page: false,
                        },
                    },
                )
                .await
                .expect("active note with 8 KiB incompressible H1 must fit v9 title_fold index");

            // Retitling the 8 KiB H1 note via external observation must write the full
            // old title into `note_aliases` without triggering PG16 B-tree overflow, and
            // `resolve_note_alias` must match the exact 8 KiB title while rejecting a
            // different title sharing the same 256-char prefix.
            let new_carrier = "# Short Replacement Title\n\nupdated\n";
            let obs_res = store
                .accept_external_observation(
                    ctx.clone(),
                    Mutation {
                        identity: CommandIdentity {
                            scope: scope.clone(),
                            actor: owner,
                            key: CommandKey::from_bytes([42; 16]),
                            hash: ContentDigest::from_bytes(
                                *blake3::hash(new_carrier.as_bytes()).as_bytes(),
                            ),
                        },
                        preconditions: Preconditions::default(),
                        input: notarium_core::ports::ExternalObservation {
                            note: sample_note_id(41),
                            observed_digest: notarium_syntax::content_digest(new_carrier),
                            base_revision: created.value.revision.clone(),
                            disk_identity: ContentDigest::from_bytes([0x42; 32]),
                            content: notarium_core::ports::ObservedContent::Carrier(
                                new_carrier.to_owned(),
                            ),
                        },
                    },
                )
                .await
                .expect("retitling 8 KiB H1 note must record note_aliases on both SQLite and PG16");
            assert!(matches!(
                obs_res,
                notarium_core::ports::ExternalObservationResult::Committed(_)
            ));
            assert_eq!(
                store
                    .resolve_note_alias(ctx.clone(), None, &long_title)
                    .await
                    .expect("resolve_note_alias for full 8 KiB old title"),
                Some(notarium_core::model::NoteRef {
                    space_id: scope.space_id.clone(),
                    note_id: sample_note_id(41),
                })
            );
            let mut same_prefix_different_tail = long_title;
            same_prefix_different_tail.pop();
            same_prefix_different_tail.push('!');
            assert_eq!(
                store
                    .resolve_note_alias(ctx, None, &same_prefix_different_tail)
                    .await
                    .expect("resolve_note_alias prefix collision check"),
                None,
                "prefix-indexed alias lookup must still verify full title equality"
            );
        }
    };

    {
        let temp = TempDataRoot::new("l1-long-title-sqlite");
        let cfg = CanonicalConfig::local_default(sample_installation_id(41), temp.data_root());
        let (store, runtime) = CanonicalRuntime::open(cfg).await.expect("open SQLite");
        run_case(store).await;
        runtime.shutdown().await.expect("shutdown SQLite");
    }
    {
        let fixtures = StorageTestFixtures::load_required();
        let schema = fixtures.fresh_pg_schema();
        let cfg = fixtures
            .open_pg_s3_config(sample_installation_id(42), &schema)
            .await;
        let (store, runtime) = CanonicalRuntime::open(cfg).await.expect("open PG16");
        run_case(store).await;
        runtime.shutdown().await.expect("shutdown PG16");
        fixtures.drop_pg_schema(&schema).await;
    }
}

async fn check_title_byte_limit(store: &CanonicalStore) {
    use notarium_core::{
        classes::DocClass,
        ids::{CommandKey, ContentDigest},
        patch::CarrierEditOrigin,
        ports::{CreateNote, EditNote, GetNote, Mutation, NoteWritePort, Preconditions},
        receipt::{CausalBasis, CommandIdentity},
        span::ByteSpan,
    };

    const LIMIT: usize = 64 * 1024;
    let (scope, _, owner, ctx) = l1_seed_space(store, 42).await;
    let identity = |key| CommandIdentity {
        scope: scope.clone(),
        actor: owner.clone(),
        key: CommandKey::from_bytes([key; 16]),
        hash: ContentDigest::from_bytes([key; 32]),
    };
    let create = |key, id, carrier| Mutation {
        identity: identity(key),
        preconditions: Preconditions::default(),
        input: CreateNote {
            note: sample_note_id(id),
            parent: None,
            slug: format!("title-{id}"),
            class: DocClass::UserDoc,
            carrier,
            folder_page: false,
        },
    };
    let latest = |id| GetNote {
        note: sample_note_id(id),
        revision: None,
        causal: CausalBasis::Exact(Default::default()),
    };

    let below = "a".repeat(LIMIT - 1);
    let exact = "я".repeat(LIMIT / 2);
    let over = format!("{exact}!");
    let original = format!("# {below}\n\n# {over}\n");
    let created = store
        .create_note(ctx.clone(), create(1, 1, original.clone()))
        .await
        .unwrap();
    let span = ByteSpan::checked(&original, 0, original.len()).unwrap();
    let replace = |key, carrier| Mutation {
        identity: identity(key),
        preconditions: Preconditions {
            revision: Some(created.value.revision.clone()),
            ..Preconditions::default()
        },
        input: EditNote {
            note: sample_note_id(1),
            plan: notarium_syntax::patch::plan(
                &original,
                span,
                vec![(CarrierEditOrigin::Body, span, carrier)],
            )
            .unwrap(),
        },
    };

    // A compact header can still expand to thousands of nested mappings.
    let fields = |tail: &str| {
        format!(
            "---\nitems: [{}{}]\n---\n# Short\n",
            "{x: 1},".repeat(2729),
            tail
        )
    };
    let too_many = fields("{x: 1}");
    let rejected = store
        .create_note(ctx.clone(), create(8, 4, too_many.clone()))
        .await;
    assert_validation_err(&rejected, ValidationReason::BudgetExceeded);
    let rejected = store.edit_note(ctx.clone(), replace(9, too_many)).await;
    assert_validation_err(&rejected, ValidationReason::BudgetExceeded);

    // The title is measured in UTF-8 bytes after choosing its source.
    let rejected_edit = store
        .edit_note(ctx.clone(), replace(2, format!("# {over}\n")))
        .await;
    let oversized_yaml = format!("---\ntitle: '{over}'\n---\n# Short\n");
    let rejected_create = store
        .create_note(ctx.clone(), create(3, 2, oversized_yaml))
        .await;
    assert_validation_err(&rejected_edit, ValidationReason::TitleTooLong);
    assert_validation_err(&rejected_create, ValidationReason::TitleTooLong);
    assert_eq!(
        store.read_space(&scope.space_id).await.unwrap().last_seq,
        created.receipt.seq()
    );
    assert!(matches!(
        store.get_note(ctx.clone(), latest(2)).await,
        Err(PortError::Domain(DomainError::ResourceNotFound))
    ));
    let unchanged = store.get_note(ctx.clone(), latest(1)).await.unwrap();
    assert_eq!(unchanged.document.revision(), &created.value.revision);
    assert!(unchanged.document.explicit_read(ctx.auth()).unwrap() == original);
    assert!(unchanged.provenance.unwrap().title == below);

    store
        .edit_note(ctx.clone(), replace(4, format!("# {exact}\n")))
        .await
        .unwrap();
    let edited = store.get_note(ctx.clone(), latest(1)).await.unwrap();
    assert!(edited.provenance.unwrap().title == exact);

    // Reuse the rejected note ID and slug. Whitespace around a valid title
    // and a longer H1 in the body must both survive the write unchanged.
    let padded = format!("---\ntitle: ' {exact} '\n---\n# {over}\n");
    store
        .create_note(ctx.clone(), create(5, 2, padded.clone()))
        .await
        .unwrap();
    let saved = store.get_note(ctx.clone(), latest(2)).await.unwrap();
    assert!(saved.provenance.unwrap().title == exact);
    assert!(saved.document.explicit_read(ctx.auth()).unwrap() == padded);

    let blank = format!("---\ntitle: '  '\n---\n# {over}\n");
    let fallback = store.create_note(ctx.clone(), create(6, 3, blank)).await;
    assert_validation_err(&fallback, ValidationReason::TitleTooLong);
    let no_heading = "---\ntitle: '  '\n---\nBody\n";
    store
        .create_note(ctx.clone(), create(7, 3, no_heading.into()))
        .await
        .unwrap();
    // Root, key and list, 2729 triples and two scalar values make 8192.
    let header = fields("a, b");
    store
        .create_note(ctx.clone(), create(10, 4, header.clone()))
        .await
        .unwrap();
    let saved = store.get_note(ctx.clone(), latest(4)).await.unwrap();
    assert!(saved.document.explicit_read(ctx.auth()).unwrap() == header);

    let untitled = store.get_note(ctx, latest(3)).await.unwrap();
    assert_eq!(untitled.provenance.unwrap().title, "title-3");
}

#[tokio::test]
async fn sqlite_title_byte_limit_on_create_and_replace() {
    let temp = TempDataRoot::new("title-byte-limit");
    let cfg = CanonicalConfig::local_default(sample_installation_id(42), temp.data_root());
    let (store, runtime) = CanonicalRuntime::open(cfg).await.unwrap();
    check_title_byte_limit(&store).await;
    runtime.shutdown().await.unwrap();
}

#[tokio::test]
async fn postgres_title_byte_limit_on_create_and_replace() {
    let fixtures = StorageTestFixtures::load_required();
    let schema = fixtures.fresh_pg_schema();
    let cfg = fixtures
        .open_pg_s3_config(sample_installation_id(43), &schema)
        .await;
    let (store, runtime) = CanonicalRuntime::open(cfg).await.unwrap();
    check_title_byte_limit(&store).await;
    runtime.shutdown().await.unwrap();
    fixtures.drop_pg_schema(&schema).await;
}

#[tokio::test]
async fn canonical_open_rejects_hybrid_storage_profiles() {
    use notarium_canonical::{
        BlobBackendConfig, S3BucketModePolicy, SqlBackendConfig, WriterConfig,
        config::{default_backup_budget, default_postgres_backup_budget},
    };
    use notarium_core::error::ValidationReason;
    use std::time::Duration;

    let fixtures = StorageTestFixtures::load_required();
    let temp = TempDataRoot::new("hybrid-profiles");
    let schema = fixtures.fresh_pg_schema();

    // Hybrid 1: PostgreSQL + Local CAS must be rejected before opening sockets or locks.
    let pg_local = CanonicalConfig {
        installation_id: sample_installation_id(91),
        sql: SqlBackendConfig::postgres_default(fixtures.pg_connect_config(), &schema),
        blobs: BlobBackendConfig::Local {
            data_root: temp.data_root(),
        },
        writer: WriterConfig::default(),
        snapshot_retention: Duration::from_secs(60),
        default_backup_budget: default_postgres_backup_budget(),
    };
    assert_validation_err(
        &CanonicalRuntime::open(pg_local).await,
        ValidationReason::InvalidState,
    );

    // Hybrid 2: SQLite + S3 CAS must be rejected before opening sockets or locks.
    let s3_cfg = fixtures.s3_config(
        "notarium-hybrid-unused",
        S3BucketModePolicy::DetectFromBucket,
    );
    let sqlite_s3 = CanonicalConfig {
        installation_id: sample_installation_id(92),
        sql: SqlBackendConfig::sqlite_default(temp.data_root()),
        blobs: BlobBackendConfig::S3(Box::new(s3_cfg)),
        writer: WriterConfig::default(),
        snapshot_retention: Duration::from_secs(60),
        default_backup_budget: default_backup_budget(),
    };
    assert_validation_err(
        &CanonicalRuntime::open(sqlite_s3).await,
        ValidationReason::InvalidState,
    );
}

#[tokio::test]
async fn v1_baseline_enforces_32k_inline_limit_and_rejects_staged_chat_both_dialects() {
    use sqlx::Connection;

    let body_32k = "b".repeat(32 * 1024);
    let body_32k_plus_1 = "c".repeat(32 * 1024 + 1);

    // SQLite v1 checks.
    let temp = TempDataRoot::new("v1-baseline-checks");
    let sqlite_install = sample_installation_id(81);
    let (_, runtime) = CanonicalRuntime::open(CanonicalConfig::local_default(
        sqlite_install,
        temp.data_root(),
    ))
    .await
    .unwrap();
    runtime.shutdown().await.unwrap();
    let mut sq = temp.open_raw_sqlite().await;
    let sid_sq = sample_space_id(81);
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "INSERT INTO spaces VALUES('{}',zeroblob(16),'root','home','home','personal','owner','active',1,10,0,'{{}}',0,0);
         INSERT INTO chat_threads(
             space_id, history_incarnation, thread_id, kind, owner_id, project_folder_id,
             title, head_leaf_seq, head_rev_id, next_entry_seq, active_run_id,
             ext_space_tainted_mask, created_seq, updated_seq, created_at_sec,
             created_at_nsec, updated_at_sec, updated_at_nsec
         ) VALUES ('{}',zeroblob(16),'thread','personal','owner',NULL,'Chat',1,'r1',2,NULL,0,1,2,0,0,0,0);",
        sid_sq.as_str(),
        sid_sq.as_str(),
    )))
    .execute(&mut sq)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO chat_entries(
            space_id, thread_id, entry_seq, parent_seq, revision_id, kind, author_id,
            inline_text, referenced_notes_json, ext_space_tainted, is_chain_node,
            branch_depth, created_space_seq, human_origin, body_format
         ) VALUES (?,'thread',1,NULL,'r1','model','owner',?,'[]',0,1,0,1,0,0)",
    )
    .bind(sid_sq.as_str())
    .bind(&body_32k)
    .execute(&mut sq)
    .await
    .expect("SQLite v1 must accept 32 KiB inline chat_entries");
    assert!(
        sqlx::query(
            "INSERT INTO chat_entries(
                space_id, thread_id, entry_seq, parent_seq, revision_id, kind, author_id,
                inline_text, referenced_notes_json, ext_space_tainted, is_chain_node,
                branch_depth, created_space_seq, human_origin, body_format
             ) VALUES (?,'thread',2,1,'r2','model','owner',?,'[]',0,1,1,2,0,0)",
        )
        .bind(sid_sq.as_str())
        .bind(&body_32k_plus_1)
        .execute(&mut sq)
        .await
        .is_err()
    );
    assert!(
        sqlx::query(
            "INSERT INTO blob_references VALUES(?,'staged_chat','lease1','r0','body',zeroblob(32),'pub1',1)",
        )
        .bind(sid_sq.as_str())
        .execute(&mut sq)
        .await
        .is_err(),
        "SQLite v1 must reject obsolete staged_chat owner_kind"
    );
    let assert_sqlite_check_err = |res: Result<sqlx::sqlite::SqliteQueryResult, sqlx::Error>,
                                   msg: &str| {
        let err = res.expect_err(msg).to_string();
        assert!(
            err.contains("CHECK constraint failed"),
            "{msg}: expected CHECK constraint failure, got {err}"
        );
    };
    // First prove a valid `kind='tool'` row with `tool_call_id` and `body_format=0` succeeds,
    // then verify changing ONLY `body_format` to `2` trips the `body_format` CHECK constraint.
    sqlx::query(
        "INSERT INTO chat_entries(
            space_id, thread_id, entry_seq, parent_seq, revision_id, kind, author_id,
            tool_call_id, inline_text, referenced_notes_json, ext_space_tainted, is_chain_node,
            branch_depth, created_space_seq, human_origin, body_format
         ) VALUES (?,'thread',2,1,'r2','tool','owner','call-ok','ok','[]',0,1,1,2,0,0)",
    )
    .bind(sid_sq.as_str())
    .execute(&mut sq)
    .await
    .expect("SQLite v1 must accept valid kind='tool' row with tool_call_id and body_format = 0");
    assert_sqlite_check_err(
        sqlx::query(
            "INSERT INTO chat_entries(
                space_id, thread_id, entry_seq, parent_seq, revision_id, kind, author_id,
                tool_call_id, inline_text, referenced_notes_json, ext_space_tainted, is_chain_node,
                branch_depth, created_space_seq, human_origin, body_format
             ) VALUES (?,'thread',3,2,'r3','tool','owner','call-bad','ok','[]',0,1,2,3,0,2)",
        )
        .bind(sid_sq.as_str())
        .execute(&mut sq)
        .await,
        "SQLite v1 must reject obsolete body_format = 2 on an otherwise valid tool entry",
    );
    assert_sqlite_check_err(
        sqlx::query(
            "INSERT INTO chat_proposals(
                space_id, thread_id, entry_seq, model_entry_seq, call_id,
                effect_kind, envelope_json, envelope_blake3, created_space_seq
             ) VALUES (?,'thread',1,1,'c1','create_note','{}',zeroblob(32),1)",
        )
        .bind(sid_sq.as_str())
        .execute(&mut sq)
        .await,
        "SQLite v1 must reject model_entry_seq >= entry_seq in chat_proposals",
    );
    assert_sqlite_check_err(
        sqlx::query(
            "INSERT INTO chat_entries(
                space_id, thread_id, entry_seq, parent_seq, revision_id, kind, author_id,
                inline_text, referenced_notes_json, ext_space_tainted, is_chain_node,
                branch_depth, created_space_seq, human_origin, body_format, compacts_through
             ) VALUES (?,'thread',3,2,'r3','compaction','owner','ok','[]',0,1,2,3,0,0,NULL)",
        )
        .bind(sid_sq.as_str())
        .execute(&mut sq)
        .await,
        "SQLite v1 must reject compaction entry without compacts_through",
    );
    assert_sqlite_check_err(
        sqlx::query(
            "INSERT INTO chat_entries(
                space_id, thread_id, entry_seq, parent_seq, revision_id, kind, author_id,
                inline_text, referenced_notes_json, ext_space_tainted, is_chain_node,
                branch_depth, created_space_seq, human_origin, body_format, compacts_through
             ) VALUES (?,'thread',4,2,'r4','model','owner','ok','[]',0,1,2,4,0,0,1)",
        )
        .bind(sid_sq.as_str())
        .execute(&mut sq)
        .await,
        "SQLite v1 must reject compacts_through on non-compaction entry",
    );
    let _ = sq.close().await;

    // PostgreSQL v1 checks.
    let fixtures = StorageTestFixtures::load_required();
    let schema = fixtures.fresh_pg_schema();
    let pg_install = sample_installation_id(82);
    let (_, runtime) =
        CanonicalRuntime::open(fixtures.open_pg_s3_config(pg_install, &schema).await)
            .await
            .unwrap();
    runtime.shutdown().await.unwrap();
    let mut raw = fixtures.open_raw_pg().await;
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "SET search_path TO \"{schema}\""
    )))
    .execute(&mut raw)
    .await
    .unwrap();
    let sid_pg = sample_space_id(82);
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "INSERT INTO spaces VALUES('{}',decode('00000000000000000000000000000000','hex'),'root','home','home','personal','owner','active',1,10,0,'{{}}',0,0);
         INSERT INTO chat_threads(
             space_id, history_incarnation, thread_id, kind, owner_id, project_folder_id,
             title, head_leaf_seq, head_rev_id, next_entry_seq, active_run_id,
             ext_space_tainted_mask, created_seq, updated_seq, created_at_sec,
             created_at_nsec, updated_at_sec, updated_at_nsec
         ) VALUES ('{}',decode('00000000000000000000000000000000','hex'),'thread','personal','owner',NULL,'Chat',1,'r1',2,NULL,0,1,2,0,0,0,0);",
        sid_pg.as_str(),
        sid_pg.as_str(),
    )))
    .execute(&mut raw)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO chat_entries(
            space_id, thread_id, entry_seq, parent_seq, revision_id, kind, author_id,
            inline_text, referenced_notes_json, ext_space_tainted, is_chain_node,
            branch_depth, created_space_seq, human_origin, body_format
         ) VALUES ($1,'thread',1,NULL,'r1','model','owner',$2,'[]',0,1,0,1,0,0)",
    )
    .bind(sid_pg.as_str())
    .bind(&body_32k)
    .execute(&mut raw)
    .await
    .expect("PG v1 must accept 32 KiB inline chat_entries");
    assert!(
        sqlx::query(
            "INSERT INTO chat_entries(
                space_id, thread_id, entry_seq, parent_seq, revision_id, kind, author_id,
                inline_text, referenced_notes_json, ext_space_tainted, is_chain_node,
                branch_depth, created_space_seq, human_origin, body_format
             ) VALUES ($1,'thread',2,1,'r2','model','owner',$2,'[]',0,1,1,2,0,0)",
        )
        .bind(sid_pg.as_str())
        .bind(&body_32k_plus_1)
        .execute(&mut raw)
        .await
        .is_err()
    );
    assert!(
        sqlx::query(
            "INSERT INTO blob_references VALUES($1,'staged_chat','lease1','r0','body',decode('0000000000000000000000000000000000000000000000000000000000000000','hex'),'pub1',1)",
        )
        .bind(sid_pg.as_str())
        .execute(&mut raw)
        .await
        .is_err(),
        "PG v1 must reject obsolete staged_chat owner_kind"
    );
    // Positive control: identical tool row with `tool_call_id` and `body_format = 0` succeeds.
    sqlx::query(
        "INSERT INTO chat_entries(
            space_id, thread_id, entry_seq, parent_seq, revision_id, kind, author_id,
            tool_call_id, inline_text, referenced_notes_json, ext_space_tainted, is_chain_node,
            branch_depth, created_space_seq, human_origin, body_format
         ) VALUES ($1,'thread',2,1,'r2','tool','owner','call-ok','ok','[]',0,1,1,2,0,0)",
    )
    .bind(sid_pg.as_str())
    .execute(&mut raw)
    .await
    .expect("PG v1 must accept valid kind='tool' row with tool_call_id and body_format = 0");
    let pg_bf_err = sqlx::query(
        "INSERT INTO chat_entries(
            space_id, thread_id, entry_seq, parent_seq, revision_id, kind, author_id,
            tool_call_id, inline_text, referenced_notes_json, ext_space_tainted, is_chain_node,
            branch_depth, created_space_seq, human_origin, body_format
         ) VALUES ($1,'thread',3,2,'r3','tool','owner','call-bad','ok','[]',0,1,2,3,0,2)",
    )
    .bind(sid_pg.as_str())
    .execute(&mut raw)
    .await
    .expect_err("PG v1 must reject obsolete body_format = 2 on an otherwise valid tool entry");
    let pg_bf_msg = pg_bf_err.to_string();
    assert!(
        pg_bf_msg.contains("body_format"),
        "PG error must come from body_format CHECK constraint, got: {pg_bf_msg}"
    );
    assert!(
        sqlx::query(
            "INSERT INTO chat_proposals(
                space_id, thread_id, entry_seq, model_entry_seq, call_id,
                effect_kind, envelope_json, envelope_blake3, created_space_seq
             ) VALUES ($1,'thread',1,1,'c1','create_note','{}',decode('0000000000000000000000000000000000000000000000000000000000000000','hex'),1)",
        )
        .bind(sid_pg.as_str())
        .execute(&mut raw)
        .await
        .is_err(),
        "PG v1 must reject model_entry_seq >= entry_seq in chat_proposals"
    );
    for (label, sql) in [
        (
            "PG compaction NULL",
            "INSERT INTO chat_entries(
                space_id, thread_id, entry_seq, parent_seq, revision_id, kind, author_id,
                inline_text, referenced_notes_json, ext_space_tainted, is_chain_node,
                branch_depth, created_space_seq, human_origin, body_format, compacts_through
             ) VALUES ($1,'thread',3,2,'r3','compaction','owner','ok','[]',0,1,2,3,0,0,NULL)",
        ),
        (
            "PG non-compaction compacts_through",
            "INSERT INTO chat_entries(
                space_id, thread_id, entry_seq, parent_seq, revision_id, kind, author_id,
                inline_text, referenced_notes_json, ext_space_tainted, is_chain_node,
                branch_depth, created_space_seq, human_origin, body_format, compacts_through
             ) VALUES ($1,'thread',4,2,'r4','model','owner','ok','[]',0,1,2,4,0,0,1)",
        ),
    ] {
        let err = sqlx::query(sql)
            .bind(sid_pg.as_str())
            .execute(&mut raw)
            .await
            .expect_err(label);
        let db_err = err.as_database_error().expect("expected PG database error");
        assert_eq!(
            db_err.code().as_deref(),
            Some("23514"),
            "{label} must fail CHECK violation 23514, got {err}"
        );
        let conname = db_err
            .constraint()
            .expect("CHECK violation must report constraint name");
        let def: String = sqlx::query_scalar(
            "SELECT pg_get_constraintdef(c.oid) FROM pg_constraint c
             JOIN pg_namespace n ON n.oid = c.connamespace
             WHERE n.nspname = $1 AND c.conname = $2",
        )
        .bind(&schema)
        .bind(conname)
        .fetch_one(&mut raw)
        .await
        .unwrap();
        assert!(
            def.contains("compacts_through"),
            "{label} violated unexpected constraint `{conname}` ({def})"
        );
    }
    let _ = raw.close().await;
    fixtures.drop_pg_schema(&schema).await;
}

async fn l1_seed_space(
    store: &CanonicalStore,
    seed: u8,
) -> (
    HistoryScope,
    LeaseEpoch,
    notarium_core::ids::PrincipalId,
    notarium_core::ports::SpaceContext,
) {
    let owner = sample_principal_id(seed);
    let space_id = sample_space_id(seed);
    let inc = sample_incarnation(seed);
    let root = sample_folder_id(seed);
    let active_epoch = LeaseEpoch::new(1).unwrap();
    let scope = HistoryScope {
        space_id: space_id.clone(),
        incarnation: inc,
    };
    store
        .create_space(CreateSpaceSpec {
            space_id: space_id.clone(),
            incarnation: inc,
            root_folder_id: root,
            slug: format!("l1-space-{seed}"),
            kind: SpaceKind::Personal,
            owner: owner.clone(),
            active_epoch,
            initial_last_seq: SpaceSeq::ZERO,
            created_at: None,
        })
        .await
        .unwrap();
    let auth = notarium_core::auth::EngineAuthContext::for_human(
        notarium_core::auth::VerifiedHuman::attest(
            owner.clone(),
            notarium_core::ids::GrantId::from_bytes([seed; 16]),
            std::collections::BTreeMap::from([(
                space_id,
                notarium_core::auth::SpaceGrant {
                    role: notarium_core::auth::SpaceRole::Owner,
                    read_classes: notarium_core::classes::DocClass::all(),
                    write_classes: notarium_core::classes::DocClass::all(),
                    project_root: None,
                },
            )]),
            false,
        ),
    );
    let ctx = notarium_core::ports::SpaceContext::new(
        auth,
        scope.clone(),
        notarium_core::ports::CallBudget {
            request: notarium_core::ids::RequestId::from_bytes([seed; 16]),
            cancellation: notarium_core::ports::Cancellation::default(),
            remaining: std::time::Duration::from_secs(10),
        },
    )
    .unwrap();
    (scope, active_epoch, owner, ctx)
}

#[tokio::test]
async fn project_heads_aliases_and_memory_slots_enforce_sql_constraints() {
    let temp = TempDataRoot::new("l1-project-constraints");
    let fixtures = StorageTestFixtures::load_required();
    let schema = fixtures.fresh_pg_schema();
    for config in [
        CanonicalConfig::local_default(sample_installation_id(83), temp.data_root()),
        fixtures
            .open_pg_s3_config(sample_installation_id(84), &schema)
            .await,
    ] {
        let (store, runtime) = CanonicalRuntime::open(config).await.unwrap();
        l1_seed_space(&store, 83).await;
        l1_seed_space(&store, 84).await;
        runtime.shutdown().await.unwrap();
    }

    let mut sqlite = temp.open_raw_sqlite().await;
    let mut pg = fixtures.open_raw_pg().await;
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "SET search_path TO \"{schema}\""
    )))
    .execute(&mut pg)
    .await
    .unwrap();

    // Both Spaces can use the same project key. Reuse a 32-byte value for the
    // digest since these probes exercise only the relational constraints.
    let seed = "UPDATE folder_heads SET is_project=1, project_slug='con', project_slug_fold='con',
                    project_archived=1, project_marked_seq=1, root_project_display_name='Home';
                INSERT INTO folder_heads(space_id,folder_id,parent_folder_id,is_root,slug,slug_fold,
                    display_name,is_project,lifecycle_state,rev_seq,head_rev_id,created_seq,updated_seq,
                    updated_at_sec,updated_at_nsec)
                SELECT space_id,'child',root_folder_id,0,'team','team','Team',0,'active',1,'r',1,1,0,0
                    FROM spaces;
                INSERT INTO project_aliases(space_id,old_project_slug_fold,target_folder_id,created_seq)
                    SELECT space_id,'home',root_folder_id,1 FROM spaces;
                INSERT INTO note_heads(space_id,note_id,parent_folder_id,slug,slug_fold,title,title_fold,
                    doc_class,head_rev_id,content_blake3,byte_size,lifecycle_state,created_seq,updated_seq,
                    created_at_sec,created_at_nsec,updated_at_sec,updated_at_nsec,last_actor_id,
                    memory_slot_kind,memory_slot_owner,memory_slot_category)
                SELECT space_id,'note',root_folder_id,'memory','memory','','','agent-memory','r',
                    manifest_checksum,0,'active',1,1,0,0,0,0,owner_id,'user',owner_id,'general'
                    FROM spaces CROSS JOIN schema_meta";
    sqlx::raw_sql(seed).execute(&mut sqlite).await.unwrap();
    sqlx::raw_sql(seed).execute(&mut pg).await.unwrap();

    for sql in [
        "UPDATE folder_heads SET project_archived=2 WHERE is_root=1",
        "UPDATE folder_heads SET project_archived=1 WHERE is_project=0",
        "UPDATE folder_heads SET project_marked_seq=0 WHERE is_project=1",
        "UPDATE folder_heads SET project_marked_seq=NULL WHERE is_project=1",
        "UPDATE folder_heads SET project_marked_seq=1 WHERE is_project=0",
        "UPDATE folder_heads SET root_project_display_name='Other' WHERE is_root=0",
        "UPDATE project_aliases SET created_seq=0",
        "UPDATE note_heads SET memory_slot_kind='space'",
        "UPDATE note_heads SET memory_slot_kind=NULL",
        "UPDATE note_heads SET memory_slot_owner=NULL",
        "UPDATE note_heads SET memory_slot_category=NULL",
        "UPDATE note_heads SET doc_class='user-doc'",
        "UPDATE note_heads SET lifecycle_state='purged',content_blake3=NULL",
    ] {
        for error in [
            sqlx::query(sql).execute(&mut sqlite).await.unwrap_err(),
            sqlx::query(sql).execute(&mut pg).await.unwrap_err(),
        ] {
            assert!(
                error.as_database_error().unwrap().is_check_violation(),
                "{sql}: {error}"
            );
        }
    }
    let foreign = "INSERT INTO project_aliases(space_id,old_project_slug_fold,target_folder_id,created_seq)
        SELECT a.space_id,'other',b.root_folder_id,2 FROM spaces a JOIN spaces b ON b.space_id<>a.space_id";
    for error in [
        sqlx::query(foreign).execute(&mut sqlite).await.unwrap_err(),
        sqlx::query(foreign).execute(&mut pg).await.unwrap_err(),
    ] {
        assert!(
            error
                .as_database_error()
                .unwrap()
                .is_foreign_key_violation(),
            "{error}"
        );
    }

    let purge = "UPDATE note_heads SET lifecycle_state='purged',content_blake3=NULL,
                 memory_slot_kind=NULL,memory_slot_owner=NULL,memory_slot_category=NULL";
    sqlx::query(purge).execute(&mut sqlite).await.unwrap();
    sqlx::query(purge).execute(&mut pg).await.unwrap();
    pg.close().await.unwrap();
    fixtures.drop_pg_schema(&schema).await;
}

#[tokio::test]
async fn folder_move_and_restore_enforce_max_depth_including_trashed_descendants() {
    use notarium_core::{
        ids::FolderId,
        ports::{MoveFolder, Mutation, NoteWritePort, Preconditions},
    };
    let fixtures = StorageTestFixtures::load_required();
    let schema = fixtures.fresh_pg_schema();
    for pg in [false, true] {
        let root = TempDataRoot::new("l1-trashed-depth");
        let cfg = if pg {
            fixtures
                .open_pg_s3_config(sample_installation_id(16), &schema)
                .await
        } else {
            CanonicalConfig::local_default(sample_installation_id(16), root.data_root())
        };
        let (store, rt) = CanonicalRuntime::open(cfg).await.unwrap();
        let (scope, active_epoch, owner, ctx) = l1_seed_space(&store, 16).await;

        // Build target chain of depth 250 (root = 0, nodes 1..=250; MAX_FOLDER_DEPTH = 256).
        let mut target_parent = None;
        for i in 1u16..=250 {
            let fid = FolderId::from_bytes([
                0xA0,
                (i >> 8) as u8,
                (i & 0xff) as u8,
                0,
                0,
                0,
                0,
                0,
                0,
                0,
                0,
                0,
                0,
                0,
                0,
                1,
            ]);
            store
                .create_folder(CreateFolderSpec {
                    scope: scope.clone(),
                    active_epoch,
                    folder_id: fid.clone(),
                    parent: target_parent,
                    slug: format!("t-{i}"),
                    display_name: format!("T{i}"),
                    is_project: false,
                    project_slug: None,
                    actor: owner.clone(),
                    timestamp: None,
                })
                .await
                .unwrap();
            target_parent = Some(fid);
        }
        let deep_target = target_parent.unwrap();

        // Build source subtree of depth 7 (s1 -> s2 -> ... -> s7), then trash s2..s7 via s2.
        let mut src_ids = Vec::new();
        let mut src_revs = Vec::new();
        let mut src_parent = None;
        for i in 1u8..=7 {
            let fid = FolderId::from_bytes([0xB0, i, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1]);
            let (_, rev, _) = store
                .create_folder(CreateFolderSpec {
                    scope: scope.clone(),
                    active_epoch,
                    folder_id: fid.clone(),
                    parent: src_parent,
                    slug: format!("s-{i}"),
                    display_name: format!("S{i}"),
                    is_project: false,
                    project_slug: None,
                    actor: owner.clone(),
                    timestamp: None,
                })
                .await
                .unwrap();
            src_ids.push(fid.clone());
            src_revs.push(rev);
            src_parent = Some(fid);
        }
        // Trash s2 (making s2..s7 trashed descendants under active s1).
        let (trashed_rev, _) = store
            .set_folder_lifecycle(
                &scope,
                active_epoch,
                &src_ids[1],
                &src_revs[1],
                Lifecycle::Trashed,
                &owner,
                None,
            )
            .await
            .unwrap();

        // Moving active s1 under depth-250 target would place trashed s7 at depth 257 (>256).
        // Must be rejected with InvalidState!
        let mv = store
            .move_folder(
                ctx.clone(),
                Mutation {
                    identity: notarium_core::receipt::CommandIdentity {
                        scope: scope.clone(),
                        actor: owner.clone(),
                        key: notarium_core::ids::CommandKey::from_bytes([0xB1; 16]),
                        hash: notarium_core::ids::ContentDigest::from_bytes([0xB1; 32]),
                    },
                    preconditions: Preconditions::default(),
                    input: MoveFolder {
                        folder: src_ids[0].clone(),
                        new_parent: Some(deep_target),
                    },
                },
            )
            .await;
        assert_validation_err(&mv, ValidationReason::InvalidState);

        // Restoring s2 at its valid original position (depth 7 <= 256) succeeds.
        store
            .set_folder_lifecycle(
                &scope,
                active_epoch,
                &src_ids[1],
                &trashed_rev,
                Lifecycle::Active,
                &owner,
                None,
            )
            .await
            .unwrap();
        let meta = store
            .resolve_folder_path(ctx, Some(src_ids[1].clone()), String::new())
            .await
            .unwrap();
        assert!(
            meta.is_some(),
            "pg={pg}: restored folder s2 must resolve again"
        );

        rt.shutdown().await.unwrap();
    }
    fixtures.drop_pg_schema(&schema).await;
}

#[tokio::test]
async fn purge_change_visibility_respects_project_scoped_in_app_provider_ceiling() {
    use notarium_core::{
        auth::{InAppProviderScope, ProviderSpaceGrant, SpaceGrant, SpaceRole, VerifiedHuman},
        classes::DocClass,
        ids::{FolderId, ModelProfileId, NoteId, ProviderResourceId},
        model::FolderRef,
        ports::{
            ChangeKind, ChangeRead, ChangeReadResult, CreateNote, DeleteDisposition, DeleteNote,
            Mutation, NoteWritePort, PageLimit, Preconditions, SpaceContext,
        },
        receipt::ChangeCursor,
    };
    let fixtures = StorageTestFixtures::load_required();
    let schema = fixtures.fresh_pg_schema();
    for pg in [false, true] {
        let root = TempDataRoot::new("l1-purge-project-ceiling");
        let cfg = if pg {
            fixtures
                .open_pg_s3_config(sample_installation_id(17), &schema)
                .await
        } else {
            CanonicalConfig::local_default(sample_installation_id(17), root.data_root())
        };
        let (store, rt) = CanonicalRuntime::open(cfg).await.unwrap();
        let (scope, active_epoch, owner, ctx) = l1_seed_space(&store, 17).await;
        let sid = scope.space_id.clone();

        let proj_a = FolderId::from_bytes([0xC1; 16]);
        let proj_b = FolderId::from_bytes([0xC2; 16]);
        for (fid, slug) in [(&proj_a, "proj-a"), (&proj_b, "proj-b")] {
            store
                .create_folder(CreateFolderSpec {
                    scope: scope.clone(),
                    active_epoch,
                    folder_id: fid.clone(),
                    parent: None,
                    slug: slug.into(),
                    display_name: slug.into(),
                    is_project: true,
                    project_slug: Some(slug.into()),
                    actor: owner.clone(),
                    timestamp: None,
                })
                .await
                .unwrap();
        }
        let note_b = NoteId::from_bytes([0xC3; 16]);
        let created_b = store
            .create_note(
                ctx.clone(),
                Mutation {
                    identity: notarium_core::receipt::CommandIdentity {
                        scope: scope.clone(),
                        actor: owner.clone(),
                        key: notarium_core::ids::CommandKey::from_bytes([0xC3; 16]),
                        hash: notarium_core::ids::ContentDigest::from_bytes([0xC3; 32]),
                    },
                    preconditions: Preconditions::default(),
                    input: CreateNote {
                        note: note_b.clone(),
                        parent: Some(proj_b.clone()),
                        slug: "secret-b".into(),
                        class: DocClass::UserDoc,
                        carrier: "# Secret B\n".into(),
                        folder_page: false,
                    },
                },
            )
            .await
            .unwrap();
        let purged = store
            .delete_note(
                ctx.clone(),
                Mutation {
                    identity: notarium_core::receipt::CommandIdentity {
                        scope: scope.clone(),
                        actor: owner.clone(),
                        key: notarium_core::ids::CommandKey::from_bytes([0xC4; 16]),
                        hash: notarium_core::ids::ContentDigest::from_bytes([0xC4; 32]),
                    },
                    preconditions: Preconditions::default(),
                    input: DeleteNote {
                        note: note_b.clone(),
                        disposition: DeleteDisposition::Purge,
                    },
                },
            )
            .await
            .unwrap();

        // Build an InAppProviderScope pinned to proj_a (space_wide = None).
        let grant = SpaceGrant {
            role: SpaceRole::Owner,
            read_classes: DocClass::all(),
            write_classes: DocClass::all(),
            project_root: None,
        };
        let verified = VerifiedHuman::attest(
            owner.clone(),
            notarium_core::ids::GrantId::from_bytes([0xC5; 16]),
            std::collections::BTreeMap::from([(sid.clone(), grant)]),
            true,
        );
        let mut allowed = DocClass::all();
        allowed.remove(&DocClass::EncryptedNote);
        let human_auth = notarium_core::auth::EngineAuthContext::for_human(verified);
        let ceiling_auth = human_auth
            .for_agent_run(
                notarium_core::ids::AgentRunId::from_bytes([0xC9; 16]),
                sid.clone(),
                notarium_core::auth::ChatAudience::Personal,
                human_auth.spaces().clone(),
            )
            .unwrap()
            .for_in_app_provider(
                InAppProviderScope {
                    provider: ProviderResourceId::from_bytes([0xC6; 16]),
                    model: ModelProfileId::from_bytes([0xC7; 16]),
                    primary_space: sid.clone(),
                    primary_project: Some(FolderRef {
                        space_id: sid.clone(),
                        folder_id: proj_a.clone(),
                    }),
                    primary_classes: allowed.clone(),
                },
                std::collections::BTreeMap::from([(
                    sid.clone(),
                    ProviderSpaceGrant {
                        read_classes: allowed,
                        project_root: Some(proj_a.clone()),
                    },
                )]),
            )
            .unwrap();
        let ceiling_ctx = SpaceContext::new(
            ceiling_auth,
            scope.clone(),
            notarium_core::ports::CallBudget {
                request: notarium_core::ids::RequestId::from_bytes([0xC8; 16]),
                cancellation: notarium_core::ports::Cancellation::default(),
                remaining: std::time::Duration::from_secs(10),
            },
        )
        .unwrap();
        let log_read = ChangeRead::Log {
            after: ChangeCursor {
                scope: scope.clone(),
                after: created_b.receipt.seq(),
            },
            through: purged.receipt.seq(),
            limit: PageLimit::new(50).unwrap(),
        };
        let ChangeReadResult::Log(owner_page) =
            store.read_changes(ctx, log_read.clone()).await.unwrap()
        else {
            panic!("expected ChangeReadResult::Log");
        };
        assert!(
            owner_page
                .changes
                .iter()
                .any(|c| c.kind == ChangeKind::Purge),
            "pg={pg}: space-wide owner must observe Purge change in (create_seq, purge_seq]: {:?}",
            owner_page.changes
        );

        let ChangeReadResult::Log(page) = store.read_changes(ceiling_ctx, log_read).await.unwrap()
        else {
            panic!("expected ChangeReadResult::Log");
        };
        assert!(
            !page.changes.iter().any(|c| c.kind == ChangeKind::Purge),
            "pg={pg}: project-only provider grant must NOT observe space-wide Purge changes: {:?}",
            page.changes
        );

        rt.shutdown().await.unwrap();
    }
    fixtures.drop_pg_schema(&schema).await;
}

#[tokio::test]
async fn l1_purge_erases_schema_note_rows_and_oversized_slug_rejected_both_dialects() {
    use notarium_core::error::ValidationReason;
    use notarium_core::ids::{CommandKey, ContentDigest, GrantId, RequestId};
    use notarium_core::ports::{
        CreateNote, DeleteDisposition, DeleteNote, Mutation, NoteWritePort, Preconditions,
        SpaceContext,
    };
    use notarium_core::receipt::CommandIdentity;

    let fixtures = StorageTestFixtures::load_required();
    let schema = fixtures.fresh_pg_schema();
    for pg in [false, true] {
        let temp = TempDataRoot::new(if pg {
            "l1-schema-purge-pg"
        } else {
            "l1-schema-purge-sq"
        });
        let cfg = if pg {
            fixtures
                .open_pg_s3_config(sample_installation_id(95), &schema)
                .await
        } else {
            CanonicalConfig::local_default(sample_installation_id(96), temp.data_root())
        };
        let (store, runtime) = CanonicalRuntime::open(cfg).await.expect("open runtime");
        let owner = sample_principal_id(95);
        let space_id = sample_space_id(95);
        let inc = sample_incarnation(95);
        let root = sample_folder_id(95);
        let scope = HistoryScope {
            space_id: space_id.clone(),
            incarnation: inc,
        };
        store
            .create_space(CreateSpaceSpec {
                space_id: space_id.clone(),
                incarnation: inc,
                root_folder_id: root,
                slug: "schema-purge".to_owned(),
                kind: SpaceKind::Personal,
                owner: owner.clone(),
                active_epoch: LeaseEpoch::new(1).unwrap(),
                initial_last_seq: SpaceSeq::ZERO,
                created_at: None,
            })
            .await
            .unwrap();
        let auth = notarium_core::auth::EngineAuthContext::for_human(
            notarium_core::auth::VerifiedHuman::attest(
                owner.clone(),
                GrantId::from_bytes([95; 16]),
                std::collections::BTreeMap::from([(
                    space_id.clone(),
                    notarium_core::auth::SpaceGrant {
                        role: notarium_core::auth::SpaceRole::Owner,
                        read_classes: notarium_core::classes::DocClass::all(),
                        write_classes: notarium_core::classes::DocClass::all(),
                        project_root: None,
                    },
                )]),
                false,
            ),
        );
        let ctx = SpaceContext::new(
            auth,
            scope.clone(),
            notarium_core::ports::CallBudget {
                request: RequestId::from_bytes([95; 16]),
                cancellation: notarium_core::ports::Cancellation::default(),
                remaining: std::time::Duration::from_secs(10),
            },
        )
        .unwrap();

        // Oversized slug (>255 bytes) must fail validation cleanly on both SQLite and PG16.
        let oversized_slug = "a".repeat(300);
        let bad_slug_res = store
            .create_note(
                ctx.clone(),
                Mutation {
                    identity: CommandIdentity {
                        scope: scope.clone(),
                        actor: owner.clone(),
                        key: CommandKey::from_bytes([94; 16]),
                        hash: ContentDigest::from_bytes([94; 32]),
                    },
                    preconditions: Preconditions::default(),
                    input: CreateNote {
                        note: sample_note_id(94),
                        parent: None,
                        slug: oversized_slug,
                        class: notarium_core::classes::DocClass::UserDoc,
                        carrier: "# Too long slug\n".to_owned(),
                        folder_page: false,
                    },
                },
            )
            .await;
        assert_validation_err(&bad_slug_res, ValidationReason::FilenameTooLong);

        // Creating a Space field schema note populates `space_field_schemas`; hard-purging
        // that note MUST erase its `space_field_schemas` row on both SQLite and PG16.
        let schema_note = sample_note_id(95);
        store
            .update_space_schema(
                ctx.clone(),
                Mutation {
                    identity: CommandIdentity {
                        scope: scope.clone(),
                        actor: owner.clone(),
                        key: CommandKey::from_bytes([95; 16]),
                        hash: ContentDigest::from_bytes([95; 32]),
                    },
                    preconditions: Preconditions::default(),
                    input: notarium_canonical::UpdateSpaceSchema {
                        schema_note: schema_note.clone(),
                        parent: None,
                        slug: "schema".to_owned(),
                        carrier: "---\ntitle: Schema\n---\n".to_owned(),
                        schema: std::collections::BTreeMap::from([(
                            "secret_tag".to_owned(),
                            notarium_core::query::FieldSchema {
                                kind: notarium_core::query::FieldType::Scalar(
                                    notarium_core::query::ScalarType::String,
                                ),
                                nullable: true,
                            },
                        )]),
                        expected_schema_revision: None,
                    },
                },
            )
            .await
            .expect("create schema note");

        let count_schemas = || async {
            if pg {
                let mut conn = fixtures.open_raw_pg().await;
                let count: i64 = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
                    "SELECT count(*) FROM \"{schema}\".space_field_schemas WHERE space_id = $1 AND schema_note_id = $2"
                )))
                .bind(space_id.as_str())
                .bind(schema_note.as_str())
                .fetch_one(&mut conn)
                .await
                .unwrap();
                let _ = conn.close().await;
                count
            } else {
                let mut conn = temp.open_raw_sqlite().await;
                let count: i64 = sqlx::query_scalar(
                    "SELECT count(*) FROM space_field_schemas WHERE space_id = ? AND schema_note_id = ?",
                )
                .bind(space_id.as_str())
                .bind(schema_note.as_str())
                .fetch_one(&mut conn)
                .await
                .unwrap();
                let _ = conn.close().await;
                count
            }
        };
        assert_eq!(
            count_schemas().await,
            1,
            "pg={pg}: schema note creation must populate space_field_schemas"
        );

        store
            .delete_note(
                ctx.clone(),
                Mutation {
                    identity: CommandIdentity {
                        scope: scope.clone(),
                        actor: owner.clone(),
                        key: CommandKey::from_bytes([96; 16]),
                        hash: ContentDigest::from_bytes([96; 32]),
                    },
                    preconditions: Preconditions::default(),
                    input: DeleteNote {
                        note: schema_note.clone(),
                        disposition: DeleteDisposition::Trash,
                    },
                },
            )
            .await
            .expect("trash schema note");
        store
            .delete_note(
                ctx,
                Mutation {
                    identity: CommandIdentity {
                        scope,
                        actor: owner,
                        key: CommandKey::from_bytes([97; 16]),
                        hash: ContentDigest::from_bytes([97; 32]),
                    },
                    preconditions: Preconditions::default(),
                    input: DeleteNote {
                        note: schema_note.clone(),
                        disposition: DeleteDisposition::Purge,
                    },
                },
            )
            .await
            .expect("hard purge schema note");

        assert_eq!(
            count_schemas().await,
            0,
            "pg={pg}: hard purge of schema note must delete its space_field_schemas row"
        );
        runtime.shutdown().await.unwrap();
    }
    fixtures.drop_pg_schema(&schema).await;
}

#[tokio::test]
async fn l1_mismatched_sqlite_cas_pair_does_not_bootstrap_tables_or_clean_staging() {
    // Prepare a valid non-empty SQLite DB that has zero tables (e.g. created then dropped)
    // alongside a foreign populated CAS directory containing a `.staging` file and `.pairing.json`.
    let temp = TempDataRoot::new("l1-pairing-no-mutate");
    let root = temp.data_root();
    std::fs::create_dir_all(root.canonical().parent().unwrap()).unwrap();
    {
        let opts = sqlx::sqlite::SqliteConnectOptions::new()
            .filename(root.canonical())
            .create_if_missing(true);
        let mut conn = sqlx::SqliteConnection::connect_with(&opts).await.unwrap();
        sqlx::query("CREATE TABLE dummy(x INT); DROP TABLE dummy;")
            .execute(&mut conn)
            .await
            .unwrap();
        let _ = conn.close().await;
    }
    assert!(
        std::fs::metadata(root.canonical()).unwrap().len() > 0,
        "precondition: empty-table SQLite file must have non-zero size"
    );

    let blobs_root = root.root().join("blobs");
    let staging_dir = blobs_root.join(".staging");
    std::fs::create_dir_all(&staging_dir).unwrap();
    let staging_sentinel = staging_dir.join("keep-me.tmp");
    std::fs::write(&staging_sentinel, b"staging-data").unwrap();
    let foreign_blob_dir = blobs_root.join("ForeignSpace").join("00");
    std::fs::create_dir_all(&foreign_blob_dir).unwrap();
    std::fs::write(foreign_blob_dir.join("pub_foreign.zst"), b"foreign-blob").unwrap();
    std::fs::write(
        blobs_root.join(".pairing.json"),
        br#"{"installation_id":"00000000-0000-0000-0000-000000000099"}"#,
    )
    .unwrap();

    let cfg = CanonicalConfig::local_default(sample_installation_id(98), root.clone());
    let opened = CanonicalRuntime::open(cfg).await;
    assert!(
        opened.is_err(),
        "mismatched empty-table SQLite + populated foreign CAS must fail pairing check"
    );

    // Neither the SQLite schema nor the CAS `.staging` directory may have been mutated!
    assert!(
        staging_sentinel.exists(),
        "failed pairing check must NOT delete CAS .staging files"
    );
    let mut conn = temp.open_raw_sqlite().await;
    let table_count: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM sqlite_master WHERE type = 'table' AND name NOT LIKE 'sqlite_%'",
    )
    .fetch_one(&mut conn)
    .await
    .unwrap();
    let _ = conn.close().await;
    assert_eq!(
        table_count, 0,
        "failed pairing check must NOT bootstrap schema tables into SQLite"
    );
}

#[tokio::test]
async fn schema_clear_timeline_preserves_other_schema_notes_and_project_recent_depth_and_fences() {
    use notarium_core::{
        auth::{EngineAuthContext, SpaceGrant, SpaceRole, VerifiedHuman},
        classes::DocClass,
        ids::{CommandKey, ContentDigest, GrantId, PrincipalId, RequestId},
        ports::{
            CallBudget, Cancellation, DeleteDisposition, DeleteNote, Mutation, NoteWritePort,
            Preconditions, SpaceContext,
        },
        query::{FieldSchema, FieldType, ScalarType},
        receipt::CommandIdentity,
    };
    use std::{collections::BTreeMap, time::Duration};

    let fixtures = StorageTestFixtures::load_required();
    for postgres in [false, true] {
        let temp = TempDataRoot::new(if postgres {
            "schema-clear-and-project-recent-pg"
        } else {
            "schema-clear-and-project-recent-sq"
        });
        let pg_schema = if postgres {
            Some(fixtures.fresh_pg_schema())
        } else {
            None
        };
        let cfg = if let Some(schema) = &pg_schema {
            fixtures
                .open_pg_s3_config(sample_installation_id(101), schema)
                .await
        } else {
            CanonicalConfig::local_default(sample_installation_id(101), temp.data_root())
        };
        let (store, runtime) = CanonicalRuntime::open(cfg).await.unwrap();
        let owner = sample_principal_id(101);
        let space_id = sample_space_id(101);
        let inc = sample_incarnation(101);
        let root_id = sample_folder_id(101);
        let scope = HistoryScope {
            space_id: space_id.clone(),
            incarnation: inc,
        };
        let lease_epoch = LeaseEpoch::new(1).unwrap();
        store
            .create_space(CreateSpaceSpec {
                space_id: space_id.clone(),
                incarnation: inc,
                root_folder_id: root_id.clone(),
                slug: "timeline-space".into(),
                kind: SpaceKind::Shared,
                owner: owner.clone(),
                active_epoch: lease_epoch,
                initial_last_seq: SpaceSeq::ZERO,
                created_at: None,
            })
            .await
            .unwrap();
        let make_auth = |project_root: Option<notarium_core::ids::FolderId>, grant_byte: u8| {
            EngineAuthContext::for_human(VerifiedHuman::attest(
                owner.clone(),
                GrantId::from_bytes([grant_byte; 16]),
                BTreeMap::from([(
                    space_id.clone(),
                    SpaceGrant {
                        role: SpaceRole::Owner,
                        read_classes: DocClass::all(),
                        write_classes: DocClass::all(),
                        project_root,
                    },
                )]),
                false,
            ))
        };
        let ctx = SpaceContext::new(
            make_auth(None, 101),
            scope.clone(),
            CallBudget {
                request: RequestId::from_bytes([1; 16]),
                remaining: Duration::from_secs(10),
                cancellation: Cancellation::default(),
            },
        )
        .unwrap();
        let mut key_seq = 1u64;
        let mut next_id = |actor: &PrincipalId| {
            key_seq += 1;
            let mut b = [0u8; 16];
            b[8..].copy_from_slice(&key_seq.to_be_bytes());
            CommandIdentity {
                scope: scope.clone(),
                actor: actor.clone(),
                key: CommandKey::from_bytes(b),
                hash: ContentDigest::from_bytes([key_seq as u8; 32]),
            }
        };
        let field_str = || FieldSchema {
            kind: FieldType::Scalar(ScalarType::String),
            nullable: true,
        };
        let field_num = || FieldSchema {
            kind: FieldType::Scalar(ScalarType::Number),
            nullable: true,
        };

        // 1. Append-only `space_schema_clears` + per-note purge:
        //    Create Schema A -> Purge A -> Create Schema B -> Create Schema C -> Purge C.
        //    Purging C must delete ONLY C's rows (preserving living Schema B's row),
        //    while append-only `space_schema_clears` keeps BOTH purge-A and purge-C events
        //    so historical cuts at purge-A (None), B (Some(B)), and purge-C (None) stay exact.
        let schema_a = sample_note_id(101);
        let schema_b = sample_note_id(102);
        let schema_c = sample_note_id(103);
        let ca = store
            .update_space_schema(
                ctx.clone(),
                Mutation {
                    identity: next_id(&owner),
                    preconditions: Preconditions::default(),
                    input: notarium_canonical::UpdateSpaceSchema {
                        schema_note: schema_a.clone(),
                        parent: None,
                        slug: "schema-a".into(),
                        carrier: "---\ntitle: Schema A\n---\n".into(),
                        schema: BTreeMap::from([("status".into(), field_str())]),
                        expected_schema_revision: None,
                    },
                },
            )
            .await
            .unwrap();
        store
            .delete_note(
                ctx.clone(),
                Mutation {
                    identity: next_id(&owner),
                    preconditions: Preconditions::default(),
                    input: DeleteNote {
                        note: schema_a.clone(),
                        disposition: DeleteDisposition::Trash,
                    },
                },
            )
            .await
            .unwrap();
        let purge_a = store
            .delete_note(
                ctx.clone(),
                Mutation {
                    identity: next_id(&owner),
                    preconditions: Preconditions::default(),
                    input: DeleteNote {
                        note: schema_a.clone(),
                        disposition: DeleteDisposition::Purge,
                    },
                },
            )
            .await
            .unwrap();
        let cb = store
            .update_space_schema(
                ctx.clone(),
                Mutation {
                    identity: next_id(&owner),
                    preconditions: Preconditions::default(),
                    input: notarium_canonical::UpdateSpaceSchema {
                        schema_note: schema_b.clone(),
                        parent: None,
                        slug: "schema-b".into(),
                        carrier: "---\ntitle: Schema B\n---\n".into(),
                        schema: BTreeMap::from([("priority".into(), field_num())]),
                        expected_schema_revision: None,
                    },
                },
            )
            .await
            .unwrap();
        let _cc = store
            .update_space_schema(
                ctx.clone(),
                Mutation {
                    identity: next_id(&owner),
                    preconditions: Preconditions::default(),
                    input: notarium_canonical::UpdateSpaceSchema {
                        schema_note: schema_c.clone(),
                        parent: None,
                        slug: "schema-c".into(),
                        carrier: "---\ntitle: Schema C\n---\n".into(),
                        schema: BTreeMap::from([("tier".into(), field_str())]),
                        expected_schema_revision: Some(cb.value.schema_revision.clone()),
                    },
                },
            )
            .await
            .unwrap();
        store
            .delete_note(
                ctx.clone(),
                Mutation {
                    identity: next_id(&owner),
                    preconditions: Preconditions::default(),
                    input: DeleteNote {
                        note: schema_c.clone(),
                        disposition: DeleteDisposition::Trash,
                    },
                },
            )
            .await
            .unwrap();
        let purge_c = store
            .delete_note(
                ctx.clone(),
                Mutation {
                    identity: next_id(&owner),
                    preconditions: Preconditions::default(),
                    input: DeleteNote {
                        note: schema_c.clone(),
                        disposition: DeleteDisposition::Purge,
                    },
                },
            )
            .await
            .unwrap();
        let _ = ca;

        let b_rows = store
            .execute_diagnostic_read_sql_for_test(
                None,
                &format!(
                    "SELECT count(*) FROM space_field_schemas WHERE schema_note_id = '{}'",
                    schema_b.as_str()
                ),
            )
            .await
            .unwrap();
        assert_eq!(
            b_rows, 1,
            "pg={postgres}: purging schema note C must preserve living schema note B's rows"
        );
        let ac_rows = store
            .execute_diagnostic_read_sql_for_test(
                None,
                &format!(
                    "SELECT count(*) FROM space_field_schemas WHERE schema_note_id IN ('{}', '{}')",
                    schema_a.as_str(),
                    schema_c.as_str()
                ),
            )
            .await
            .unwrap();
        assert_eq!(
            ac_rows, 0,
            "pg={postgres}: purged schema notes A and C must have 0 rows in space_field_schemas"
        );
        let clear_events = store
            .execute_diagnostic_read_sql_for_test(None, "SELECT count(*) FROM space_schema_clears")
            .await
            .unwrap();
        assert_eq!(
            clear_events, 2,
            "pg={postgres}: double purge must record 2 append-only clear events"
        );

        let proj_ctx = maintenance_ctx(ServicePurpose::Projection);
        let cut_purge_a = store
            .read_projection_space_header(&proj_ctx, &space_id, Some(purge_a.receipt.seq()))
            .await
            .unwrap();
        assert!(
            cut_purge_a.schema.is_none(),
            "pg={postgres}: historical cut at purge A must remain cleared after later purge C"
        );
        let cut_b = store
            .read_projection_space_header(&proj_ctx, &space_id, Some(cb.receipt.seq()))
            .await
            .unwrap();
        assert_eq!(
            cut_b.schema.as_ref().map(|s| s.schema_rev_id.clone()),
            Some(cb.value.schema_revision.clone()),
            "pg={postgres}: historical cut at Schema B must preserve living Schema B"
        );
        let cut_purge_c = store
            .read_projection_space_header(&proj_ctx, &space_id, Some(purge_c.receipt.seq()))
            .await
            .unwrap();
        assert!(
            cut_purge_c.schema.is_none(),
            "pg={postgres}: historical cut at purge C must be cleared"
        );
        let head_after_c = store
            .space_schema_snapshot(ctx.clone(), None)
            .await
            .unwrap();
        assert!(
            head_after_c.fields.is_empty(),
            "pg={postgres}: head schema after purging C must be empty"
        );
        let b_snap = store
            .space_schema_snapshot(ctx.clone(), Some(cb.value.schema_revision))
            .await
            .unwrap();
        assert!(
            b_snap.fields.contains_key("priority"),
            "pg={postgres}: explicit lookup of living schema note B revision must still resolve"
        );

        runtime.shutdown().await.unwrap();
        if let Some(schema) = &pg_schema {
            fixtures.drop_pg_schema(schema).await;
        }
    }
}

#[tokio::test]
async fn postgres_collab_unclosed_partial_index_used_by_production_queries() {
    use sqlx::Connection;

    let fixtures = StorageTestFixtures::load_required();
    let pg_schema = fixtures.fresh_pg_schema();
    let cfg = fixtures
        .open_pg_s3_config(sample_installation_id(94), &pg_schema)
        .await;
    let (store, runtime) = CanonicalRuntime::open(cfg).await.unwrap();
    let space = sample_space_id(94);
    let root = sample_folder_id(94);
    store
        .create_space(CreateSpaceSpec {
            space_id: space.clone(),
            incarnation: sample_incarnation(94),
            slug: "pg-collab-plan".to_owned(),
            root_folder_id: root.clone(),
            kind: SpaceKind::Shared,
            owner: sample_principal_id(94),
            active_epoch: LeaseEpoch::new(1).unwrap(),
            initial_last_seq: SpaceSeq::ZERO,
            created_at: None,
        })
        .await
        .unwrap();

    // Seed realistic closed + active + fenced rows and ANALYZE on PostgreSQL so the
    // planner reflects realistic table cardinality.
    let mut pg_conn = fixtures.open_raw_pg().await;
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "SET search_path TO \"{pg_schema}\""
    )))
    .execute(&mut pg_conn)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO note_heads(
            space_id, note_id, parent_folder_id, slug, slug_fold, title, title_fold,
            doc_class, head_rev_id, content_blake3, byte_size, lifecycle_state,
            visibility_mask, settlement_successor_id, created_seq, updated_seq,
            created_at_sec, created_at_nsec, updated_at_sec, updated_at_nsec, last_actor_id
         )
         SELECT $1, 'note_' || lpad(to_hex(g), 32, '0'), $2, 'n-' || g, 'n-' || g,
                'T', 't', 'user-doc', 'rev1', decode(repeat('00', 32), 'hex'), 1, 'active',
                1, NULL, 1, 1, 0, 0, 0, 0, 'owner'
         FROM generate_series(1, 500) AS g",
    )
    .bind(space.as_str())
    .bind(root.as_str())
    .execute(&mut pg_conn)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO collab_sessions(
            space_id, note_id, lease_epoch, lineage_epoch, carrier_rev_id,
            yrs_snapshot_blake3, room_state, owner_id, updated_seq, yrs_snapshot_blob
         )
         SELECT $1, 'note_' || lpad(to_hex(g), 32, '0'), 1, 1, 'rev1', NULL,
                CASE WHEN g <= 2 THEN 'active' WHEN g <= 4 THEN 'fenced' ELSE 'closed' END,
                CASE WHEN g <= 2 THEN 'owner-1' ELSE NULL END,
                1, NULL
         FROM generate_series(1, 500) AS g",
    )
    .bind(space.as_str())
    .execute(&mut pg_conn)
    .await
    .unwrap();
    sqlx::query("ANALYZE collab_sessions")
        .execute(&mut pg_conn)
        .await
        .unwrap();
    pg_conn.close().await.unwrap();

    let plans = store
        .explain_collab_unclosed_plans_for_test(&space)
        .await
        .unwrap();
    assert_eq!(plans.len(), 3);
    for (label, plan) in plans {
        assert!(
            plan.contains("idx_collab_sessions_unclosed")
                && !plan.contains("Seq Scan")
                && !plan.contains("Sort"),
            "PG {label} must use idx_collab_sessions_unclosed without Seq Scan or Sort, got:\n{plan}"
        );
    }

    runtime.shutdown().await.unwrap();
    fixtures.drop_pg_schema(&pg_schema).await;
}

#[tokio::test]
async fn oversized_project_rename_preserves_revision_and_command_key() {
    use notarium_canonical::codec::MAX_MSGPACK_DECODE_BYTES;
    use notarium_core::{
        ids::{CommandKey, ContentDigest},
        ports::{
            MAX_PROJECT_DISPLAY_NAME_BYTES, Mutation, NoteWritePort, Preconditions, RenameProject,
        },
        receipt::CommandIdentity,
    };

    let temp = TempDataRoot::new("project-envelope-limit");
    let cfg = CanonicalConfig::local_default(sample_installation_id(44), temp.data_root());
    let (store, runtime) = CanonicalRuntime::open(cfg).await.unwrap();
    let (scope, active_epoch, owner, ctx) = l1_seed_space(&store, 44).await;
    let folder = sample_folder_id(45);
    let (_, revision, seq) = store
        .create_folder(CreateFolderSpec {
            scope: scope.clone(),
            active_epoch,
            folder_id: folder.clone(),
            parent: None,
            slug: "project".into(),
            display_name: "Project".into(),
            is_project: true,
            project_slug: Some("project".into()),
            actor: owner.clone(),
            timestamp: None,
        })
        .await
        .unwrap();
    let rename = |display_name| Mutation {
        identity: CommandIdentity {
            scope: scope.clone(),
            actor: owner.clone(),
            key: CommandKey::from_bytes([1; 16]),
            hash: ContentDigest::from_bytes([1; 32]),
        },
        preconditions: Preconditions {
            revision: Some(revision.clone()),
            ..Preconditions::default()
        },
        input: RenameProject {
            folder: folder.clone(),
            project_slug: Some("renamed".into()),
            display_name: Some(display_name),
        },
    };
    // Exceeding the name budget must fail even before the envelope limit is reached.
    for size in [MAX_PROJECT_DISPLAY_NAME_BYTES + 1, MAX_MSGPACK_DECODE_BYTES] {
        let rejected = store
            .rename_project(ctx.clone(), rename("x".repeat(size)))
            .await;
        assert_validation_err(&rejected, ValidationReason::InvalidRange);
        assert_eq!(
            store.read_space(&scope.space_id).await.unwrap().last_seq,
            seq
        );
    }

    // Neither the old revision nor the command key was consumed.
    let saved = store
        .rename_project(ctx, rename("Renamed".into()))
        .await
        .unwrap();
    assert!(!saved.replayed());
    runtime.shutdown().await.unwrap();
}

#[tokio::test]
async fn sqlite_space_projects_budget_preserves_the_public_proof() {
    use notarium_core::{
        classes::ClassEgressFence,
        ports::{AccountContext, CatalogDisclosure, ControlCatalogPort},
    };

    let temp = TempDataRoot::new("space-projects-budget");
    let cfg = CanonicalConfig::local_default(sample_installation_id(45), temp.data_root());
    let (store, runtime) = CanonicalRuntime::open(cfg).await.unwrap();
    let (scope, active_epoch, owner, ctx) = l1_seed_space(&store, 45).await;
    let account = AccountContext::new(ctx.auth().clone(), ctx.budget.clone());
    let source = CatalogDisclosure::SpaceProjects(scope.clone());
    let id = 46;
    let name = "Alpha \"β\"";
    let first = CreateFolderSpec {
        scope: scope.clone(),
        active_epoch,
        folder_id: sample_folder_id(id),
        parent: None,
        slug: format!("project-{id}"),
        display_name: name.to_owned(),
        is_project: true,
        project_slug: Some(format!("project-{id}")),
        actor: owner.clone(),
        timestamp: None,
    };
    let expected = serde_json::json!({
        "id": scope.space_id,
        "slug": "l1-space-45",
        "kind": SpaceKind::Personal,
        "projects": [{
            "folderId": first.folder_id, "projectSlug": first.slug, "name": name,
            "isRoot": false, "projectArchived": false,
        }],
    });
    store.create_folder(first).await.unwrap();
    let proof = store.disclosure(account.clone(), source).await.unwrap();
    assert_eq!(
        ClassEgressFence::mcp_metadata(&proof, account.auth()).unwrap(),
        expected.to_string()
    );

    // A public page can span multiple internal read transactions. The
    // continuation belongs to its last visible row, never the lookahead.
    use notarium_core::ports::{ControlPageRequest, ProjectVisibility};
    for id in 47..=80 {
        store
            .create_folder(CreateFolderSpec {
                scope: scope.clone(),
                active_epoch,
                folder_id: sample_folder_id(id),
                parent: None,
                slug: format!("project-{id}"),
                display_name: format!("Project {id}"),
                is_project: true,
                project_slug: Some(format!("project-{id}")),
                actor: owner.clone(),
                timestamp: None,
            })
            .await
            .unwrap();
    }
    let mut ids = Vec::new();
    let mut next = None;
    for expected in [17, 17, 1] {
        let page = store
            .projects(
                ctx.clone(),
                ProjectVisibility::ActiveOnly,
                ControlPageRequest::new(17, next.take()).unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(page.items.len(), expected);
        ids.extend(page.items.into_iter().map(|p| p.folder.folder_id));
        next = page.continuation;
        assert_eq!(next.is_some(), expected == 17);
    }
    assert!(ids.windows(2).all(|pair| pair[0] < pair[1]));
    runtime.shutdown().await.unwrap();
}

#[tokio::test]
async fn postgres_catalog_rejects_tampered_triggers_and_function_attributes() {
    let fixtures = StorageTestFixtures::load_required();
    let schema = fixtures.fresh_pg_schema();
    let cfg = fixtures
        .open_pg_s3_config(sample_installation_id(54), &schema)
        .await;
    let (_, runtime) = CanonicalRuntime::open(cfg.clone()).await.unwrap();
    runtime.shutdown().await.unwrap();

    let mut admin = fixtures.open_raw_pg().await;
    let rogue_fn = format!("rogue_trigger_fn_{schema}");
    let cases: &[(&str, String, String)] = &[
        (
            "cross-schema rogue trigger",
            format!(
                "CREATE FUNCTION public.\"{rogue_fn}\"() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN RETURN NEW; END; $$;
                 CREATE TRIGGER rogue_cross_schema AFTER INSERT ON \"{schema}\".note_heads
                 FOR EACH ROW EXECUTE FUNCTION public.\"{rogue_fn}\"();"
            ),
            format!(
                "DROP TRIGGER rogue_cross_schema ON \"{schema}\".note_heads;
                 DROP FUNCTION public.\"{rogue_fn}\"();"
            ),
        ),
        (
            "disabled WHEN (false) clause",
            format!(
                "CREATE OR REPLACE TRIGGER archive_privacy_folder_heads
                 AFTER UPDATE OF lifecycle_state ON \"{schema}\".folder_heads
                 FOR EACH ROW WHEN (false)
                 EXECUTE FUNCTION \"{schema}\".notarium_bump_archive_privacy();"
            ),
            format!(
                "CREATE OR REPLACE TRIGGER archive_privacy_folder_heads
                 AFTER UPDATE OF lifecycle_state ON \"{schema}\".folder_heads
                 FOR EACH ROW WHEN (OLD.lifecycle_state = 'active' AND NEW.lifecycle_state <> 'active')
                 EXECUTE FUNCTION \"{schema}\".notarium_bump_archive_privacy();"
            ),
        ),
        (
            "RESET search_path on trigger function",
            format!("ALTER FUNCTION \"{schema}\".notarium_bump_archive_privacy() RESET search_path"),
            format!(
                "ALTER FUNCTION \"{schema}\".notarium_bump_archive_privacy() SET search_path = \"{schema}\""
            ),
        ),
        (
            "SECURITY DEFINER on trigger function",
            format!("ALTER FUNCTION \"{schema}\".notarium_bump_archive_privacy() SECURITY DEFINER"),
            format!("ALTER FUNCTION \"{schema}\".notarium_bump_archive_privacy() SECURITY INVOKER"),
        ),
        (
            "non-volatile STABLE trigger function",
            format!("ALTER FUNCTION \"{schema}\".notarium_bump_archive_privacy() STABLE"),
            format!("ALTER FUNCTION \"{schema}\".notarium_bump_archive_privacy() VOLATILE"),
        ),
        (
            "DISABLE TRIGGER",
            format!(
                "ALTER TABLE \"{schema}\".folder_heads DISABLE TRIGGER archive_privacy_folder_heads"
            ),
            format!(
                "ALTER TABLE \"{schema}\".folder_heads ENABLE TRIGGER archive_privacy_folder_heads"
            ),
        ),
        (
            "widened INTEGER column to BIGINT",
            format!("ALTER TABLE \"{schema}\".note_heads ALTER COLUMN created_at_nsec TYPE BIGINT"),
            format!(
                "ALTER TABLE \"{schema}\".note_heads ALTER COLUMN created_at_nsec TYPE INTEGER"
            ),
        ),
        (
            "non-unique replacement of uq_spaces_slug_fold",
            format!(
                "DROP INDEX \"{schema}\".uq_spaces_slug_fold; \
                 CREATE INDEX uq_spaces_slug_fold ON \"{schema}\".spaces (slug_fold)"
            ),
            format!(
                "DROP INDEX \"{schema}\".uq_spaces_slug_fold; \
                 CREATE UNIQUE INDEX uq_spaces_slug_fold ON \"{schema}\".spaces (slug_fold)"
            ),
        ),
        (
            "same-uniqueness expression-cast replacement of uq_spaces_slug_fold",
            format!(
                "DROP INDEX \"{schema}\".uq_spaces_slug_fold; \
                 CREATE UNIQUE INDEX uq_spaces_slug_fold ON \"{schema}\".spaces ((slug_fold::name))"
            ),
            format!(
                "DROP INDEX \"{schema}\".uq_spaces_slug_fold; \
                 CREATE UNIQUE INDEX uq_spaces_slug_fold ON \"{schema}\".spaces (slug_fold)"
            ),
        ),
        (
            "revisions primary key with INCLUDE column",
            format!(
                "ALTER TABLE \"{schema}\".revisions DROP CONSTRAINT revisions_pkey; \
                 ALTER TABLE \"{schema}\".revisions ADD CONSTRAINT revisions_pkey PRIMARY KEY (space_id) INCLUDE (rev_id)"
            ),
            format!(
                "ALTER TABLE \"{schema}\".revisions DROP CONSTRAINT revisions_pkey; \
                 ALTER TABLE \"{schema}\".revisions ADD CONSTRAINT revisions_pkey PRIMARY KEY (space_id, rev_id)"
            ),
        ),
        (
            "renamed projection_space_owners.process_id column",
            format!(
                "ALTER TABLE \"{schema}\".projection_space_owners \
                 RENAME COLUMN process_id TO moved_process_id"
            ),
            format!(
                "ALTER TABLE \"{schema}\".projection_space_owners \
                 RENAME COLUMN moved_process_id TO process_id"
            ),
        ),
    ];

    for (label, tamper_sql, restore_sql) in cases {
        sqlx::raw_sql(sqlx::AssertSqlSafe(tamper_sql.clone()))
            .execute(&mut admin)
            .await
            .unwrap();
        let rejected = CanonicalRuntime::open(cfg.clone()).await;
        assert!(
            matches!(
                &rejected,
                Err(PortError::Domain(DomainError::ValidationFailed { diagnostic }))
                    if diagnostic.reason == ValidationReason::InvalidState
            ),
            "verify_postgres_catalog must reject {label} with InvalidState, got {rejected:?}"
        );
        sqlx::raw_sql(sqlx::AssertSqlSafe(restore_sql.clone()))
            .execute(&mut admin)
            .await
            .unwrap();
    }

    // Confirm catalog re-opens cleanly once restored.
    let (_, runtime) = CanonicalRuntime::open(cfg).await.unwrap();
    runtime.shutdown().await.unwrap();
    fixtures.drop_pg_schema(&schema).await;
}
