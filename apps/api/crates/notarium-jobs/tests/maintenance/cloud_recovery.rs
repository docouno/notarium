use super::*;
use http::Method;
use notarium_canonical::{
    SqlBackendConfig,
    blobs::s3::{ReqwestS3Transport, S3RawRequest, S3Transport},
    build_pg_connect_options,
};
use notarium_control::store::PostgresConfig;
use notarium_core::{
    DomainError,
    epoch::CLOUD_RESTORE_LOCK,
    error::{CommitEffect, PortError, ValidationReason},
};
use notarium_jobs::CloudRestoreTarget;
use sqlx::{Connection, PgConnection};

pub(super) async fn assert_openers_blocked(
    options: &sqlx::postgres::PgConnectOptions,
    config: &CanonicalConfig,
) {
    assert!(matches!(
        ControlStore::postgres(PostgresConfig::from_connect_options(options.clone())).await,
        Err(PortError::Domain(DomainError::MigrationInProgress))
    ));
    assert!(matches!(
        CanonicalRuntime::open(config.clone()).await,
        Err(PortError::Domain(DomainError::MigrationInProgress))
    ));
}

pub(super) async fn exercise(
    store: &CanonicalStore,
    control: &ControlBackup,
    scratch: &Path,
    empty_database: &notarium_canonical::PgConnectConfig,
    target: CloudRestoreTarget,
) {
    let path = scratch.join("recovery.zip");
    run_backup(
        authority(ServicePurpose::Backup),
        store,
        control,
        &path,
        BackupOptions::default(),
    )
    .await
    .unwrap();

    let options = build_pg_connect_options(&target.database);
    let mut db = PgConnection::connect_with(&options).await.unwrap();
    let config = cloud_config(
        store.installation_id().clone(),
        target.database.clone(),
        target.object_store.clone(),
    );
    // A user schema whose name matches the unescaped LIKE wildcard `pg_temp_%`
    // (e.g. `pgxtemp_data`) must NOT be treated as an empty target database.
    sqlx::query("CREATE SCHEMA pgxtemp_data")
        .execute(&mut db)
        .await
        .unwrap();
    let non_empty_err = run_restore(
        authority(ServicePurpose::Restore),
        open(&path),
        RestoreTarget::Cloud(Box::new(target.clone())),
        BackupOptions::default(),
    )
    .await
    .unwrap_err();
    assert!(
        matches!(
            &non_empty_err,
            PortError::Domain(DomainError::ValidationFailed { diagnostic })
                if diagnostic.reason == ValidationReason::InvalidState
        ),
        "user schema pgxtemp_data must fail empty-target check with InvalidState, got {non_empty_err:?}"
    );
    sqlx::query("DROP SCHEMA pgxtemp_data")
        .execute(&mut db)
        .await
        .unwrap();

    // The exclusive owner has not committed the journal yet.
    sqlx::query("SELECT pg_advisory_lock($1)")
        .bind(CLOUD_RESTORE_LOCK)
        .execute(&mut db)
        .await
        .unwrap();
    assert_openers_blocked(&options, &config).await;
    sqlx::query("SELECT pg_advisory_unlock($1)")
        .bind(CLOUD_RESTORE_LOCK)
        .execute(&mut db)
        .await
        .unwrap();

    // Roll back the canonical transaction after S3 has accepted every part.
    sqlx::raw_sql(
        "CREATE FUNCTION public.interrupt_load() RETURNS trigger LANGUAGE plpgsql AS $$
           BEGIN RAISE EXCEPTION 'interrupt restore'; END; $$;
         CREATE FUNCTION public.install_interrupt() RETURNS event_trigger LANGUAGE plpgsql AS $$
           BEGIN
             IF EXISTS(SELECT 1 FROM pg_event_trigger_ddl_commands()
                       WHERE schema_name='notarium_restore') THEN
               CREATE TRIGGER interrupt_load BEFORE UPDATE ON notarium_restore.readiness
                 FOR EACH ROW WHEN (NEW.canonical_loaded)
                 EXECUTE FUNCTION public.interrupt_load();
             END IF;
           END; $$;
         CREATE EVENT TRIGGER install_interrupt ON ddl_command_end WHEN TAG IN ('CREATE TABLE')
           EXECUTE FUNCTION public.install_interrupt();",
    )
    .execute(&mut db)
    .await
    .unwrap();
    let retry = || {
        run_restore(
            authority(ServicePurpose::Restore),
            open(&path),
            RestoreTarget::Cloud(Box::new(target.clone())),
            BackupOptions::default(),
        )
    };
    let interrupted = retry().await.unwrap_err();
    assert!(
        matches!(&interrupted, PortError::Internal(failure) if failure.effect() == CommitEffect::NotCommitted),
        "expected the canonical transaction to roll back, got {interrupted:?}"
    );
    let transport = ReqwestS3Transport::new(&target.object_store).unwrap();
    let listed = transport
        .send(S3RawRequest {
            method: Method::GET,
            key: None,
            query: vec![
                ("list-type".into(), "2".into()),
                (
                    "prefix".into(),
                    format!("{}/spaces/", target.object_store.application_prefix),
                ),
            ],
            headers: vec![],
            body: Default::default(),
        })
        .await
        .unwrap();
    assert_eq!(listed.status, 200);
    assert!(
        std::str::from_utf8(&listed.body)
            .unwrap()
            .contains("/2</Key>")
    );

    let histories = pending(&mut db, false).await;
    let installation: String = sqlx::query_scalar(
        "SELECT installation_id FROM v1_control.v1_storage_epoch WHERE singleton=1 AND state='ready'",
    )
    .fetch_one(&mut db)
    .await
    .unwrap();
    assert_eq!(installation, store.installation_id().as_str());

    // Both schema bootstraps committed, but Canonical is still empty. Losing
    // the journal table must not expose either store while its schema exists.
    let empty: bool = sqlx::query_scalar("SELECT NOT EXISTS(SELECT 1 FROM v1_canonical.spaces)")
        .fetch_one(&mut db)
        .await
        .unwrap();
    assert!(empty);
    sqlx::query("ALTER TABLE notarium_restore.readiness RENAME TO saved_readiness")
        .execute(&mut db)
        .await
        .unwrap();
    assert_openers_blocked(&options, &config).await;
    sqlx::query("ALTER TABLE notarium_restore.saved_readiness RENAME TO readiness")
        .execute(&mut db)
        .await
        .unwrap();

    // Missing `v1_canonical.schema_meta` (restore interrupted during reserving,
    // Control import, or S3 part upload) must also report `MigrationInProgress`.
    sqlx::query("ALTER TABLE v1_canonical.schema_meta RENAME TO saved_schema_meta")
        .execute(&mut db)
        .await
        .unwrap();
    assert_openers_blocked(&options, &config).await;
    sqlx::query("ALTER TABLE v1_canonical.saved_schema_meta RENAME TO schema_meta")
        .execute(&mut db)
        .await
        .unwrap();

    sqlx::raw_sql(
        "DROP EVENT TRIGGER install_interrupt;
         DROP TRIGGER interrupt_load ON notarium_restore.readiness;",
    )
    .execute(&mut db)
    .await
    .unwrap();
    // A committed Control schema must be valid even before Canonical loads.
    // Nullable created_at keeps all values readable, so a row check alone
    // would allow publication of an installation that neither store opens.
    for (damage, repair) in [
        (
            "ALTER TABLE v1_control.secret_keyring ALTER COLUMN created_at DROP NOT NULL",
            "ALTER TABLE v1_control.secret_keyring ALTER COLUMN created_at SET NOT NULL",
        ),
        (
            "ALTER TABLE v1_control.v1_storage_epoch RENAME COLUMN state TO missing",
            "ALTER TABLE v1_control.v1_storage_epoch RENAME COLUMN missing TO state",
        ),
        (
            "ALTER TABLE v1_canonical.spaces RENAME COLUMN active_epoch TO missing",
            "ALTER TABLE v1_canonical.spaces RENAME COLUMN missing TO active_epoch",
        ),
        (
            "ALTER TABLE v1_canonical.schema_meta RENAME TO missing_meta; ALTER TABLE v1_canonical.spaces RENAME TO missing_spaces",
            "ALTER TABLE v1_canonical.missing_meta RENAME TO schema_meta; ALTER TABLE v1_canonical.missing_spaces RENAME TO spaces",
        ),
    ] {
        sqlx::raw_sql(damage).execute(&mut db).await.unwrap();
        assert_openers_blocked(&options, &config).await;
        let error = retry().await.unwrap_err();
        assert!(
            matches!(&error, PortError::Domain(DomainError::ValidationFailed { diagnostic })
                if diagnostic.reason == ValidationReason::InvalidState),
            "{damage}: {error:?}",
        );
        assert_eq!(pending(&mut db, false).await, histories);
        sqlx::raw_sql(repair).execute(&mut db).await.unwrap();
    }

    // An orphan non-empty `v1_control._sqlx_migrations` without `v1_storage_epoch`
    // must be rejected as InvalidState before ControlStore::open runs migrations.
    sqlx::raw_sql(
        "ALTER SCHEMA v1_control RENAME TO saved_v1_control;
         CREATE SCHEMA v1_control;
         CREATE TABLE v1_control._sqlx_migrations (LIKE saved_v1_control._sqlx_migrations INCLUDING ALL);
         INSERT INTO v1_control._sqlx_migrations SELECT * FROM saved_v1_control._sqlx_migrations;",
    )
    .execute(&mut db)
    .await
    .unwrap();
    let orphan_ledger_err = retry().await.unwrap_err();
    assert!(
        matches!(
            &orphan_ledger_err,
            PortError::Domain(DomainError::ValidationFailed { diagnostic })
                if diagnostic.reason == ValidationReason::InvalidState
        ),
        "non-empty _sqlx_migrations without v1_storage_epoch must fail InvalidState, got {orphan_ledger_err:?}"
    );
    sqlx::raw_sql(
        "DROP SCHEMA v1_control CASCADE;
         ALTER SCHEMA saved_v1_control RENAME TO v1_control;",
    )
    .execute(&mut db)
    .await
    .unwrap();

    // When `v1_storage_epoch` already exists during `canonical_loaded=false`,
    // clearing `_sqlx_migrations` must fail with InvalidState before ControlStore
    // re-runs migrations.
    sqlx::raw_sql(
        "CREATE TEMP TABLE saved_sqlx_migrations AS SELECT * FROM v1_control._sqlx_migrations;
         DELETE FROM v1_control._sqlx_migrations;",
    )
    .execute(&mut db)
    .await
    .unwrap();
    let empty_ledger_err = retry().await.unwrap_err();
    assert!(
        matches!(
            &empty_ledger_err,
            PortError::Domain(DomainError::ValidationFailed { diagnostic })
                if diagnostic.reason == ValidationReason::InvalidState
        ),
        "cleared _sqlx_migrations with existing v1_storage_epoch must fail InvalidState, got {empty_ledger_err:?}"
    );
    sqlx::raw_sql(
        "INSERT INTO v1_control._sqlx_migrations SELECT * FROM saved_sqlx_migrations;
         DROP TABLE saved_sqlx_migrations;",
    )
    .execute(&mut db)
    .await
    .unwrap();

    // Only Control committed. Move one table aside without changing the epoch.
    sqlx::query("ALTER TABLE v1_control.oidc_transactions RENAME TO saved_oidc_transactions")
        .execute(&mut db)
        .await
        .unwrap();
    // Reconcile all three duplicate PUTs with a single blocking worker.
    // The missing table must still prevent publication after Canonical commits.
    let retry_on_one_worker = || {
        let restore = retry();
        async move {
            tokio::task::spawn_blocking(move || {
                tokio::runtime::Builder::new_current_thread()
                    .max_blocking_threads(1)
                    .enable_all()
                    .build()
                    .unwrap()
                    .block_on(async {
                        tokio::time::timeout(Duration::from_secs(30), restore).await
                    })
            })
            .await
            .unwrap()
            .expect("multipart reconciliation must make progress with one blocking worker")
        }
    };
    let missing = retry_on_one_worker().await.unwrap_err();
    assert!(
        matches!(
            &missing,
            PortError::Domain(DomainError::ValidationFailed { diagnostic })
                if diagnostic.reason == ValidationReason::InvalidState
        ),
        "expected the missing Control table to block publication with InvalidState, got {missing:?}"
    );
    assert_eq!(pending(&mut db, true).await, histories);

    // Restore the table, then interrupt the final publication.
    sqlx::raw_sql(
        "ALTER TABLE v1_control.saved_oidc_transactions RENAME TO oidc_transactions;
         CREATE TRIGGER interrupt_ready BEFORE UPDATE ON notarium_restore.readiness
           FOR EACH ROW WHEN (NEW.phase='ready') EXECUTE FUNCTION public.interrupt_load();",
    )
    .execute(&mut db)
    .await
    .unwrap();
    let interrupted = retry_on_one_worker().await.unwrap_err();
    assert!(
        matches!(&interrupted, PortError::Internal(failure) if failure.effect() == CommitEffect::Unknown),
        "expected interruption at the readiness update, got {interrupted:?}"
    );
    sqlx::query("DROP TRIGGER interrupt_ready ON notarium_restore.readiness")
        .execute(&mut db)
        .await
        .unwrap();
    assert_eq!(pending(&mut db, true).await, histories);
    // Keeping the rotated cursor but changing only its writer epoch must
    // neither publish the installation nor apply the rotation a second time.
    let adjust = "UPDATE v1_canonical.spaces SET active_epoch=active_epoch+$1 WHERE space_id=$2";
    for delta in [-1_i64, 1] {
        let space = histories[0].scope.space_id.as_str();
        assert_eq!(
            sqlx::query(adjust)
                .bind(delta)
                .bind(space)
                .execute(&mut db)
                .await
                .unwrap()
                .rows_affected(),
            1
        );
        assert!(retry().await.is_err());
        assert_eq!(pending(&mut db, true).await, histories);
        sqlx::query(adjust)
            .bind(-delta)
            .bind(space)
            .execute(&mut db)
            .await
            .unwrap();
    }
    // A previously copied message may still have the right CAS digest but
    // an incompatible decoder selected by the pending database.
    let model = ability_history::ModelFixture::Postgres(&target.database);
    model.set_format(0, 1).await;
    assert!(retry().await.is_err());
    assert_eq!(pending(&mut db, true).await, histories);
    model.set_format(1, 0).await;
    // A lost historical revision can leave the entire current cut intact.
    // First, leaving a broken parent_rev_id chain must be caught by fsck as InvalidArchive.
    // Next, splicing the successor's parent_rev_id restores chain integrity while still
    // failing the restored revision-count check as InvalidDigest.
    sqlx::query(
        "CREATE TEMP TABLE saved_revision AS
           SELECT r.* FROM v1_canonical.revisions r JOIN v1_canonical.chat_threads t
             ON t.space_id=r.space_id AND t.thread_id=r.entity_key
           WHERE r.entity_type='thread' AND r.space_seq>t.created_seq AND r.rev_id<>t.head_rev_id LIMIT 1",
    )
    .execute(&mut db)
    .await
    .unwrap();
    let deleted = sqlx::query(
        "DELETE FROM v1_canonical.revisions r USING saved_revision s
         WHERE r.space_id=s.space_id AND r.rev_id=s.rev_id",
    )
    .execute(&mut db)
    .await
    .unwrap();
    assert_eq!(deleted.rows_affected(), 1);
    assert!(matches!(
        retry().await,
        Err(PortError::Domain(DomainError::ValidationFailed { diagnostic }))
            if diagnostic.reason == ValidationReason::InvalidArchive
    ));
    let spliced = sqlx::query(
        "UPDATE v1_canonical.revisions r
         SET parent_rev_id = s.parent_rev_id
         FROM saved_revision s
         WHERE r.space_id = s.space_id AND r.parent_rev_id = s.rev_id",
    )
    .execute(&mut db)
    .await
    .unwrap();
    assert_eq!(spliced.rows_affected(), 1);
    assert!(matches!(
        retry().await,
        Err(PortError::Domain(DomainError::ValidationFailed { diagnostic }))
            if diagnostic.reason == ValidationReason::InvalidDigest
    ));
    assert_eq!(pending(&mut db, true).await, histories);
    sqlx::query("INSERT INTO v1_canonical.revisions SELECT * FROM saved_revision")
        .execute(&mut db)
        .await
        .unwrap();
    let restored_link = sqlx::query(
        "UPDATE v1_canonical.revisions r
         SET parent_rev_id = s.rev_id
         FROM saved_revision s
         WHERE r.space_id = s.space_id
           AND r.entity_type = s.entity_type
           AND r.entity_key = s.entity_key
           AND r.space_seq > s.space_seq
           AND r.parent_rev_id IS NOT DISTINCT FROM s.parent_rev_id",
    )
    .execute(&mut db)
    .await
    .unwrap();
    assert_eq!(restored_link.rows_affected(), 1);
    let (key, replacement) = replace_pinned_version(&mut db, &transport).await;
    assert!(retry().await.is_err());
    assert_eq!(pending(&mut db, true).await, histories);
    // Repair the fixture explicitly. Retry must keep the original history assignment.
    sqlx::query("UPDATE v1_canonical.blob_parts SET observed_version_id=$1 WHERE physical_key=$2")
        .bind(replacement)
        .bind(key)
        .execute(&mut db)
        .await
        .unwrap();
    // A contradictory journal (`canonical_loaded = true` with `phase = 'reserving'`)
    // must be rejected as InvalidState before `bind_prefix` can mutate the phase.
    sqlx::query("UPDATE notarium_restore.readiness SET phase='reserving' WHERE singleton=1")
        .execute(&mut db)
        .await
        .unwrap();
    let reserving_err = retry().await.unwrap_err();
    assert!(
        matches!(
            &reserving_err,
            PortError::Domain(DomainError::ValidationFailed { diagnostic })
                if diagnostic.reason == ValidationReason::InvalidState
        ),
        "canonical_loaded=true with phase='reserving' must fail InvalidState, got {reserving_err:?}"
    );
    let unchanged_phase: String =
        sqlx::query_scalar("SELECT phase FROM notarium_restore.readiness WHERE singleton=1")
            .fetch_one(&mut db)
            .await
            .unwrap();
    assert_eq!(unchanged_phase, "reserving");
    sqlx::query("UPDATE notarium_restore.readiness SET phase='loading' WHERE singleton=1")
        .execute(&mut db)
        .await
        .unwrap();

    // The rows remain readable, but crash recovery would clear an unlogged
    // table. Both publication and replay must reject it without rotating again.
    for phase in ["loading", "ready"] {
        // Loading decodes the complete keyring and operation records, even
        // though replay uses only part of each record after publication.
        for (damage, repair) in [
            (
                "ALTER TABLE v1_control.secret_keyring RENAME COLUMN created_at TO missing",
                "ALTER TABLE v1_control.secret_keyring RENAME COLUMN missing TO created_at",
            ),
            (
                "ALTER TABLE v1_control.control_operations RENAME COLUMN canonical_receipt TO missing",
                "ALTER TABLE v1_control.control_operations RENAME COLUMN missing TO canonical_receipt",
            ),
            (
                "ALTER TABLE v1_control.v1_storage_epoch RENAME COLUMN receipt_json TO missing",
                "ALTER TABLE v1_control.v1_storage_epoch RENAME COLUMN missing TO receipt_json",
            ),
            (
                "ALTER TABLE v1_control.v1_storage_epoch RENAME COLUMN state TO missing",
                "ALTER TABLE v1_control.v1_storage_epoch RENAME COLUMN missing TO state",
            ),
            (
                "ALTER TABLE v1_control._sqlx_migrations RENAME COLUMN checksum TO missing",
                "ALTER TABLE v1_control._sqlx_migrations RENAME COLUMN missing TO checksum",
            ),
            (
                "ALTER TABLE v1_control.secret_keyring RENAME COLUMN canary TO missing",
                "ALTER TABLE v1_control.secret_keyring RENAME COLUMN missing TO canary",
            ),
            (
                "ALTER TABLE v1_control.secret_keyring RENAME COLUMN retired_at TO missing",
                "ALTER TABLE v1_control.secret_keyring RENAME COLUMN missing TO retired_at",
            ),
            (
                "ALTER TABLE v1_canonical.schema_meta RENAME COLUMN manifest_checksum TO missing",
                "ALTER TABLE v1_canonical.schema_meta RENAME COLUMN missing TO manifest_checksum",
            ),
            (
                "ALTER TABLE v1_canonical.spaces ALTER COLUMN history_incarnation DROP NOT NULL",
                "ALTER TABLE v1_canonical.spaces ALTER COLUMN history_incarnation SET NOT NULL",
            ),
            (
                "ALTER TABLE v1_canonical.spaces ALTER COLUMN active_epoch TYPE numeric",
                "ALTER TABLE v1_canonical.spaces ALTER COLUMN active_epoch TYPE bigint",
            ),
        ] {
            sqlx::query(damage).execute(&mut db).await.unwrap();
            assert_openers_blocked(&options, &config).await;
            let error = retry().await.unwrap_err();
            assert!(
                matches!(&error, PortError::Domain(DomainError::ValidationFailed { diagnostic })
                    if diagnostic.reason == ValidationReason::InvalidState),
                "{phase} after {damage}: {error:?}",
            );
            assert_eq!(journal(&mut db, phase, true).await, histories);
            sqlx::query(repair).execute(&mut db).await.unwrap();
        }
        for (unlog, repair, is_journal) in [
            (
                "ALTER TABLE v1_control.control_operations SET UNLOGGED",
                "ALTER TABLE v1_control.control_operations SET LOGGED",
                false,
            ),
            (
                "ALTER TABLE v1_canonical.revisions SET UNLOGGED",
                "ALTER TABLE v1_canonical.revisions SET LOGGED",
                false,
            ),
            (
                "ALTER TABLE notarium_restore.readiness SET UNLOGGED",
                "ALTER TABLE notarium_restore.readiness SET LOGGED",
                true,
            ),
        ] {
            sqlx::query(unlog).execute(&mut db).await.unwrap();
            let error = retry().await.unwrap_err();
            assert!(
                matches!(&error, PortError::Domain(DomainError::ValidationFailed { diagnostic })
                    if diagnostic.reason == ValidationReason::InvalidState),
                "{phase} after {unlog}: {error:?}",
            );
            assert_eq!(journal(&mut db, phase, true).await, histories);
            if phase == "ready" && is_journal {
                assert_openers_blocked(&options, &config).await;
            }
            sqlx::query(repair).execute(&mut db).await.unwrap();
        }
        assert_eq!(retry().await.unwrap().histories, histories);
    }

    Box::pin(reject_invalid_receipts(
        &mut db,
        &target,
        config.clone(),
        empty_database,
        scratch,
    ))
    .await;

    let mut alternate = config.clone();
    alternate.sql = SqlBackendConfig::postgres_default(target.database.clone(), "other_canonical");
    assert!(CanonicalRuntime::open(alternate).await.is_err());
    // Both witnesses must belong to this installation before either store opens.
    let update = "UPDATE v1_control.v1_storage_epoch SET installation_id=$1 WHERE singleton=1";
    sqlx::query(update)
        .bind(InstallationId::from_bytes([0x42; 16]).as_str())
        .execute(&mut db)
        .await
        .unwrap();
    assert!(CanonicalRuntime::open(config.clone()).await.is_err());
    sqlx::query(update)
        .bind(store.installation_id().as_str())
        .execute(&mut db)
        .await
        .unwrap();
    sqlx::query("DROP SCHEMA v1_canonical CASCADE")
        .execute(&mut db)
        .await
        .unwrap();
    assert!(matches!(
        retry().await,
        Err(PortError::Domain(DomainError::ValidationFailed { diagnostic }))
            if diagnostic.reason == ValidationReason::InvalidState
    ));
    assert_openers_blocked(&options, &config).await;
    let absent: bool = sqlx::query_scalar(
        "SELECT NOT EXISTS(SELECT 1 FROM pg_namespace WHERE nspname IN ('other_canonical','v1_canonical'))",
    )
    .fetch_one(&mut db)
    .await
    .unwrap();
    assert!(absent);
    db.close().await.unwrap();
}

// Keep testing restore with a well-framed but unpaired Control spool even
// though the paired backup coordinator now refuses to publish such a ZIP.
async fn replace_control_spool(path: &Path, backup: &ControlBackup) -> ArchiveInput {
    let limits = backup.default_budget();
    let mut prepared = backup
        .prepare(
            authority(ServicePurpose::Backup),
            BackupId::from_bytes(codec::ordered_id_16().unwrap()),
            limits,
        )
        .await
        .unwrap();
    let hold = prepared.acquire_hold().await.unwrap();
    let mut pause = prepared.pause_writes().await.unwrap();
    let mut cut = pause.open_cut().await.unwrap();
    pause.resume().await.unwrap();
    let spool = cut.spool(limits, Cancellation::default()).await.unwrap();
    let spool_bytes = fs::read(spool.path()).unwrap();
    spool.close().await.unwrap();
    cut.close().await.unwrap();
    hold.release().await.unwrap();
    ArchiveInput::new(repackage_database(path, "control", |payload| {
        *payload = spool_bytes;
    }))
    .unwrap()
}

async fn reject_invalid_receipts(
    db: &mut PgConnection,
    source: &CloudRestoreTarget,
    config: CanonicalConfig,
    empty_database: &notarium_canonical::PgConnectConfig,
    scratch: &Path,
) {
    let control = ControlStore::postgres(PostgresConfig::from_connect_options(
        build_pg_connect_options(&source.database),
    ))
    .await
    .unwrap();
    let keys = Keyring::open(
        control.clone(),
        KeyringLocation::External(source.external_keyring.clone()),
        budget(),
    )
    .await
    .unwrap();
    let backup = ControlBackup::new(
        control.clone(),
        keys,
        source.scratch.clone(),
        BackupConfig::default(),
    )
    .unwrap();
    let (store, runtime) = CanonicalRuntime::open(config).await.unwrap();
    let (space, owner) = bootstrap_spaces(&store, &control).await;
    let change_space = async |conn: &mut PgConnection, sql: &'static str, old: &str, new: &str| {
        let changed = sqlx::query(sql)
            .bind(new)
            .bind(space.as_str())
            .bind(old)
            .execute(conn)
            .await
            .unwrap();
        assert_eq!(changed.rows_affected(), 1, "{sql}");
    };
    let original: String = sqlx::query_scalar(
        "SELECT canonical_receipt FROM v1_control.control_operations WHERE target_space=$1",
    )
    .bind(space.as_str())
    .fetch_one(&mut *db)
    .await
    .unwrap();
    let mut target = source.clone();
    target.database = empty_database.clone();
    target.object_store.application_prefix = "reject-receipts".into();

    // Seed 20 valid Control rows (~512 KiB each = ~10 MiB total, well above
    // `TargetImport::MAX_BATCH_BYTES` of 8 MiB yet below 64 rows) so Cloud
    // restore must split Control import batches by encoded byte size.
    const LARGE_ROW_COUNT: usize = 20;
    const LARGE_ISSUER_BYTES: usize = 512 * 1024;
    let large_issuer = "d".repeat(LARGE_ISSUER_BYTES);
    let large_client_id = "batch-split-client";
    let key_id: String = sqlx::query_scalar("SELECT key_id FROM v1_control.secret_keyring LIMIT 1")
        .fetch_one(&mut *db)
        .await
        .unwrap();
    for i in 0..LARGE_ROW_COUNT {
        let tx_id = notarium_core::ids::RequestId::from_bytes([
            0xB4, i as u8, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1,
        ]);
        let state_hash = [i as u8; 32];
        let nonce_hash = [0x10u8.wrapping_add(i as u8); 32];
        let flow_hash = [0x20u8.wrapping_add(i as u8); 32];
        let browser_hash = [0x30u8.wrapping_add(i as u8); 32];
        sqlx::query(
            "INSERT INTO v1_control.oidc_transactions(
                transaction_id, state_hash, nonce_hash, flow_context_hash,
                key_id, issuer, client_id, redirect_uri, purpose, bound_user,
                browser_binding_hash, expires_at, consumed_at, created_at
             ) VALUES (
                $1, $2, $3, $4,
                $5, $6, $7, 'https://app.example/cb', 'login', NULL,
                $8, 2000, NULL, 1000
             )",
        )
        .bind(tx_id.as_str())
        .bind(state_hash.as_slice())
        .bind(nonce_hash.as_slice())
        .bind(flow_hash.as_slice())
        .bind(&key_id)
        .bind(&large_issuer)
        .bind(large_client_id)
        .bind(browser_hash.as_slice())
        .execute(&mut *db)
        .await
        .unwrap();
    }

    let archive = scratch.join("receipts.zip");
    run_backup(
        authority(ServicePurpose::Backup),
        &store,
        &backup,
        &archive,
        BackupOptions::default(),
    )
    .await
    .unwrap();
    sqlx::query("DELETE FROM v1_control.oidc_transactions WHERE client_id = $1")
        .bind(large_client_id)
        .execute(&mut *db)
        .await
        .unwrap();
    let mut fresh = PgConnection::connect_with(&build_pg_connect_options(empty_database))
        .await
        .unwrap();
    let mut reject = async |reason: ValidationReason| {
        let path = scratch.join(codec::new_prefixed_hex_id("invalid-control-").unwrap());
        let error = run_backup(
            authority(ServicePurpose::Backup),
            &store,
            &backup,
            &path,
            BackupOptions::default(),
        )
        .await
        .unwrap_err();
        assert!(
            matches!(&error, PortError::Domain(DomainError::ValidationFailed { diagnostic })
                if diagnostic.reason == reason),
            "unexpected backup validation error {error:?}",
        );
        assert!(!path.exists());
        let error = run_restore(
            authority(ServicePurpose::Restore),
            replace_control_spool(&archive, &backup).await,
            RestoreTarget::Cloud(Box::new(target.clone())),
            BackupOptions::default(),
        )
        .await
        .unwrap_err();
        assert!(
            matches!(&error, PortError::Domain(DomainError::ValidationFailed { diagnostic })
                if diagnostic.reason == reason),
            "unexpected restore validation error {error:?}",
        );
        let untouched: bool = sqlx::query_scalar(
            "SELECT NOT EXISTS (SELECT 1 FROM pg_namespace WHERE nspname IN ('notarium_restore','v1_canonical','v1_control'))",
        ).fetch_one(&mut fresh).await.unwrap();
        assert!(untouched);
    };
    let update =
        "UPDATE v1_control.control_operations SET canonical_receipt=$1 WHERE target_space=$2";
    for (forged, reason) in invalid_receipts(&original) {
        let changed = sqlx::query(update)
            .bind(forged)
            .bind(space.as_str())
            .execute(&mut *db)
            .await
            .unwrap();
        assert_eq!(changed.rows_affected(), 1);
        reject(reason).await;
    }
    sqlx::query(update)
        .bind(original)
        .bind(space.as_str())
        .execute(&mut *db)
        .await
        .unwrap();
    let save = async |conn: &mut PgConnection| {
        sqlx::query("SET search_path = v1_control, v1_canonical")
            .execute(&mut *conn)
            .await
            .unwrap();
        sqlx::raw_sql(SAVE_CREATION_ROWS)
            .execute(conn)
            .await
            .unwrap();
    };
    let change = async |conn: &mut PgConnection, sql: &'static str| {
        let changed = sqlx::query(sql).execute(conn).await.unwrap();
        assert_eq!(changed.rows_affected(), 1, "{sql}");
    };
    save(db).await;
    for (fault, repair) in CREATION_FAULTS {
        change(db, fault).await;
        let live_err = run_fsck(
            authority(ServicePurpose::Fsck),
            FsckInput::Live {
                canonical: &store,
                control: &backup,
            },
            &source.external_keyring,
            BackupOptions::default(),
        )
        .await
        .unwrap_err();
        assert!(
            matches!(&live_err, PortError::Domain(DomainError::ValidationFailed { diagnostic })
                if diagnostic.reason == ValidationReason::InvalidArchive),
            "unexpected live fsck error for {fault}: {live_err:?}",
        );
        let restore_err = run_restore(
            authority(ServicePurpose::Restore),
            replace_control_spool(&archive, &backup).await,
            RestoreTarget::Cloud(Box::new(target.clone())),
            BackupOptions::default(),
        )
        .await
        .unwrap_err();
        assert!(
            matches!(&restore_err, PortError::Domain(DomainError::ValidationFailed { diagnostic })
                if diagnostic.reason == ValidationReason::InvalidArchive),
            "unexpected restore validation error for {fault}: {restore_err:?}",
        );
        let untouched: bool = sqlx::query_scalar(
            "SELECT NOT EXISTS (SELECT 1 FROM pg_namespace WHERE nspname IN ('notarium_restore','v1_canonical','v1_control'))",
        ).fetch_one(&mut fresh).await.unwrap();
        assert!(untouched);
        change(db, repair).await;
    }
    let invalid = scratch.join("invalid-space.zip");
    for (sql, original, changed) in personal_space_faults(&owner) {
        change_space(db, sql, &original, &changed).await;
        Box::pin(reject_mismatched_space(
            &store,
            &backup,
            &invalid,
            &source.external_keyring,
            BackupOptions::default(),
        ))
        .await;
        change_space(db, sql, &changed, &original).await;
    }
    notarium_canonical::blobs::s3::require_empty_prefix(
        &ReqwestS3Transport::new(&target.object_store).unwrap(),
        target.object_store.bucket_mode_policy,
        &format!("{}/", target.object_store.application_prefix),
    )
    .await
    .unwrap();
    let target = RestoreTarget::Cloud(Box::new(target));
    let retry = || {
        run_restore(
            authority(ServicePurpose::Restore),
            open(&archive),
            target.clone(),
            BackupOptions::default(),
        )
    };
    let restored = retry().await.unwrap();
    let (restored_rows, restored_bytes): (i64, i64) = sqlx::query_as(
        "SELECT COUNT(*)::bigint, COALESCE(SUM(octet_length(issuer)), 0)::bigint
         FROM v1_control.oidc_transactions
         WHERE client_id = $1",
    )
    .bind(large_client_id)
    .fetch_one(&mut fresh)
    .await
    .unwrap();
    assert_eq!(restored_rows, LARGE_ROW_COUNT as i64);
    assert_eq!(
        restored_bytes,
        (LARGE_ROW_COUNT * LARGE_ISSUER_BYTES) as i64
    );
    // Reconstruct the durable state just before publication, after rotation.
    change(
        &mut fresh,
        "UPDATE notarium_restore.readiness SET phase='loading' WHERE phase='ready'",
    )
    .await;
    save(&mut fresh).await;
    let reject_pending = async |conn: &mut PgConnection, fault: &str| {
        let error = retry().await.unwrap_err();
        assert!(
            matches!(&error, PortError::Domain(DomainError::ValidationFailed { diagnostic })
                if diagnostic.reason == ValidationReason::InvalidArchive),
            "{fault}: {error:?}",
        );
        assert_eq!(pending(conn, true).await, restored.histories);
    };
    for (fault, repair) in CREATION_FAULTS {
        change(&mut fresh, fault).await;
        reject_pending(&mut fresh, fault).await;
        change(&mut fresh, repair).await;
    }
    for (sql, original, changed) in personal_space_faults(&owner) {
        change_space(&mut fresh, sql, &original, &changed).await;
        reject_pending(&mut fresh, sql).await;
        change_space(&mut fresh, sql, &changed, &original).await;
    }
    assert_eq!(retry().await.unwrap().histories, restored.histories);
    fresh.close().await.unwrap();
    change(db, EXPIRE_CREATION_COMMAND).await;
    Box::pin(capture_verified_archive(
        &store,
        &backup,
        &scratch.join("expired-command.zip"),
        &target,
    ))
    .await;
    // Live fsck on an already-open PostgreSQL runtime must reject durability,
    // physical column-type, and Control ledger tampering, then succeed again
    // once restored.
    let RestoreTarget::Cloud(cloud_target) = &target else {
        unreachable!("expected cloud restore target");
    };
    for (damage, repair) in [
        (
            "ALTER TABLE v1_canonical.revisions SET UNLOGGED",
            "ALTER TABLE v1_canonical.revisions SET LOGGED",
        ),
        (
            "ALTER TABLE v1_canonical.revisions ALTER COLUMN created_at_nsec TYPE BIGINT",
            "ALTER TABLE v1_canonical.revisions ALTER COLUMN created_at_nsec TYPE INTEGER",
        ),
        (
            "ALTER TABLE v1_control.oidc_transactions SET UNLOGGED",
            "ALTER TABLE v1_control.oidc_transactions SET LOGGED",
        ),
        (
            "ALTER TABLE v1_control._sqlx_migrations SET UNLOGGED",
            "ALTER TABLE v1_control._sqlx_migrations SET LOGGED",
        ),
        (
            "ALTER TABLE v1_control._sqlx_migrations ALTER COLUMN checksum DROP NOT NULL",
            "ALTER TABLE v1_control._sqlx_migrations ALTER COLUMN checksum SET NOT NULL",
        ),
        (
            "ALTER TABLE v1_control.secret_keyring ALTER COLUMN created_at DROP NOT NULL",
            "ALTER TABLE v1_control.secret_keyring ALTER COLUMN created_at SET NOT NULL",
        ),
        (
            "DROP INDEX v1_canonical.uq_spaces_slug_fold; CREATE INDEX uq_spaces_slug_fold ON v1_canonical.spaces (slug_fold)",
            "DROP INDEX v1_canonical.uq_spaces_slug_fold; CREATE UNIQUE INDEX uq_spaces_slug_fold ON v1_canonical.spaces (slug_fold)",
        ),
        (
            "DROP INDEX v1_canonical.uq_spaces_slug_fold; CREATE UNIQUE INDEX uq_spaces_slug_fold ON v1_canonical.spaces ((slug_fold::name))",
            "DROP INDEX v1_canonical.uq_spaces_slug_fold; CREATE UNIQUE INDEX uq_spaces_slug_fold ON v1_canonical.spaces (slug_fold)",
        ),
        (
            "ALTER TABLE v1_canonical.revisions DROP CONSTRAINT revisions_pkey",
            "ALTER TABLE v1_canonical.revisions ADD CONSTRAINT revisions_pkey PRIMARY KEY (space_id, rev_id)",
        ),
        (
            "ALTER TABLE v1_canonical.projection_space_owners RENAME COLUMN process_id TO moved_process_id",
            "ALTER TABLE v1_canonical.projection_space_owners RENAME COLUMN moved_process_id TO process_id",
        ),
    ] {
        sqlx::raw_sql(damage).execute(&mut *db).await.unwrap();
        let tamper_err = run_fsck(
            authority(ServicePurpose::Fsck),
            FsckInput::Live {
                canonical: &store,
                control: &backup,
            },
            &cloud_target.external_keyring,
            BackupOptions::default(),
        )
        .await
        .unwrap_err();
        assert!(
            matches!(
                &tamper_err,
                PortError::Domain(DomainError::ValidationFailed { diagnostic })
                    if diagnostic.reason == ValidationReason::InvalidState
            ),
            "live fsck must reject `{damage}` with InvalidState, got {tamper_err:?}"
        );
        sqlx::raw_sql(repair).execute(&mut *db).await.unwrap();
    }
    run_fsck(
        authority(ServicePurpose::Fsck),
        FsckInput::Live {
            canonical: &store,
            control: &backup,
        },
        &cloud_target.external_keyring,
        BackupOptions::default(),
    )
    .await
    .unwrap();
    sqlx::query("RESET search_path")
        .execute(&mut *db)
        .await
        .unwrap();
    Box::pin(check_restored_backup_pair(
        &backup, &restored, target, scratch,
    ))
    .await;
    drop(backup);
    control.close().await;
    runtime.shutdown().await.unwrap();
}

async fn pending(db: &mut PgConnection, canonical_loaded: bool) -> Vec<ChangeCursor> {
    journal(db, "loading", canonical_loaded).await
}

async fn journal(
    db: &mut PgConnection,
    expected_phase: &str,
    canonical_loaded: bool,
) -> Vec<ChangeCursor> {
    let (phase, loaded, histories): (String, bool, String) = sqlx::query_as(
        "SELECT phase,canonical_loaded,histories FROM notarium_restore.readiness WHERE singleton=1",
    )
    .fetch_one(db)
    .await
    .unwrap();
    assert_eq!(phase, expected_phase);
    assert_eq!(loaded, canonical_loaded);
    serde_json::from_str(&histories).unwrap()
}

async fn replace_pinned_version(
    db: &mut PgConnection,
    transport: &ReqwestS3Transport,
) -> (String, String) {
    let (key, version): (String, String) = sqlx::query_as(
        "SELECT physical_key,observed_version_id FROM v1_canonical.blob_parts WHERE part_index=2",
    )
    .fetch_one(db)
    .await
    .unwrap();
    // A GET of the latest version still succeeds with identical bytes.
    let request = S3RawRequest {
        method: Method::GET,
        key: Some(key.clone()),
        query: vec![],
        headers: vec![],
        body: Default::default(),
    };
    let original = transport.send(request.clone()).await.unwrap();
    assert_eq!(original.version_id().unwrap(), version);
    let replacement = transport
        .send(S3RawRequest {
            method: Method::PUT,
            body: original.body,
            ..request.clone()
        })
        .await
        .unwrap()
        .version_id()
        .unwrap();
    assert_ne!(replacement, version);
    let removed = transport
        .send(S3RawRequest {
            method: Method::DELETE,
            query: vec![("versionId".into(), version)],
            ..request
        })
        .await
        .unwrap();
    assert_eq!(removed.status, 204);
    (key, replacement)
}
