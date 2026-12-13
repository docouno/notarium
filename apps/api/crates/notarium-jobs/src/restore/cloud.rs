use std::{
    io::{Read, Seek},
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

use bytes::Bytes;
use http::Method;
use notarium_canonical::{
    CanonicalConfig, CanonicalRuntime, PgConnectConfig, S3Config, SqlBackendConfig, WriterConfig,
    backup::{import_postgres_spool, verify_schema_witness},
    blobs::{
        PreparedBlobPart, S3_MAX_RAW_CHUNK_BYTES,
        s3::{ReqwestS3Transport, S3BlobStore, S3RawRequest, S3Transport, namespace_fingerprint},
    },
    build_pg_connect_options, codec,
};
use notarium_control::{
    backup::{BackupConfig, ControlBackup, SpoolReader},
    keyring::{BackupKeyRow, Keyring, KeyringLocation, verify_backup_keys},
    store::{ControlStore, PostgresConfig, TargetRecord, TargetTable, postgres_migrations_applied},
};
use notarium_core::{
    DomainError,
    epoch::{CLOUD_CANONICAL_SCHEMA, CLOUD_RESTORE_LOCK, DataRoot, SUPPORTED_V1_EPOCH},
    error::{PortError, ValidationReason},
    ids::{ContentDigest, HistoryIncarnation, InstallationId},
    ports::{
        BackupParticipantPort, Cancellation, MAX_BACKUP_KEYS, MaintenanceContext, ServiceAuthority,
        ServicePurpose,
    },
    receipt::ChangeCursor,
};
use sqlx::{Connection, PgConnection, Postgres, Transaction};
use tokio::sync::mpsc;

use super::{RestoreReport, rotated_epoch, same_cuts, verify_revision_count};
use crate::{
    BackupOptions,
    backup_format::{CasRecord, authenticated_payload, invalid, io_error},
    fsck::{FsckInput, SpaceCuts, VerifiedArchive, run_fsck},
    import::check_cancelled,
    maintenance::{MaintenanceDeadline, read_source},
};

/// A dedicated database and initially empty S3 prefix. Backups contain neither
/// the target credentials nor the installation's external key directory.
#[derive(Clone, Debug)]
pub struct CloudRestoreTarget {
    pub database: PgConnectConfig,
    pub object_store: S3Config,
    pub scratch: DataRoot,
    pub external_keyring: PathBuf,
}

struct Gate {
    archive: ContentDigest,
    namespace_owner: Vec<u8>,
    installation: InstallationId,
    histories: Vec<ChangeCursor>,
    reopened: bool,
    canonical_loaded: bool,
    ready: bool,
}

pub(super) async fn restore(
    ctx: MaintenanceContext,
    target: CloudRestoreTarget,
    archive: VerifiedArchive,
    options: BackupOptions,
    deadline: MaintenanceDeadline,
) -> Result<RestoreReport, PortError> {
    let cancellation = ctx.budget.cancellation.clone();
    let publishing = AtomicBool::new(false);
    tokio::select! {
        biased;
        result = restore_inner(ctx, target, archive, options, deadline, &publishing) => result,
        () = cancellation.cancelled() => {
            if publishing.load(Ordering::Acquire) {
                Err(codec::unknown_commit_non_idempotent("cloud_restore_ready", "publication acknowledgement unavailable"))
            } else {
                Err(codec::cancelled_not_committed("cloud_restore", "restore stopped before publication"))
            }
        }
    }
}

async fn restore_inner(
    ctx: MaintenanceContext,
    target: CloudRestoreTarget,
    archive: VerifiedArchive,
    options: BackupOptions,
    deadline: MaintenanceDeadline,
    publishing: &AtomicBool,
) -> Result<RestoreReport, PortError> {
    check_cancelled(&ctx.budget.cancellation)?;
    let archive = Arc::new(archive);
    let timeout = ctx.budget.remaining.as_millis().clamp(1, i32::MAX as u128) as i32;
    let options_pg = build_pg_connect_options(&target.database).options([
        ("statement_timeout", timeout),
        ("lock_timeout", timeout),
        ("idle_in_transaction_session_timeout", timeout),
        ("client_connection_check_interval", 1000),
    ]);
    let mut database = PgConnection::connect_with(&options_pg)
        .await
        .map_err(pg_error)?;
    let acquired: bool = sqlx::query_scalar("SELECT pg_try_advisory_lock($1)")
        .bind(CLOUD_RESTORE_LOCK)
        .fetch_one(&mut database)
        .await
        .map_err(pg_error)?;
    if !acquired {
        return Err(DomainError::MigrationInProgress.into());
    }
    sqlx::raw_sql("SET synchronous_commit=on")
        .execute(&mut database)
        .await
        .map_err(pg_error)?;
    let gate = open_gate(&mut database, &target.object_store, &archive).await?;
    if !gate.ready {
        if gate.canonical_loaded {
            // Both schemas had committed. A missing one must not be bootstrapped anew.
            verify_witnesses(&mut database, &gate).await?;
        }
        let control = ControlStore::postgres_for_restore(
            PostgresConfig::from_connect_options(options_pg),
            &ctx.authority,
        )
        .await?;
        let recover = async {
            if !gate.canonical_loaded {
                restore_control_rows(&mut database, &control, &ctx, &archive).await?;
                let s3 = S3BlobStore::open(target.object_store.clone(), None).await?;
                restore_canonical_rows(&mut database, &gate, &s3, &ctx, &archive, &options).await?;
            }
            rotate(
                &mut database,
                &control,
                &ctx,
                &target,
                &archive,
                &gate,
                options,
            )
            .await
        }
        .await;
        control.close().await;
        recover?;
        deadline.check(&ctx.budget.cancellation)?;
        publishing.store(true, Ordering::Release);
        let changed = sqlx::query(
            "UPDATE notarium_restore.readiness r SET phase='ready'
             FROM pg_catalog.pg_class c
             WHERE c.oid=r.tableoid AND c.relkind='r' AND c.relpersistence='p'
               AND r.singleton=1 AND r.canonical_loaded AND r.phase='loading' AND r.archive_digest=$1",
        )
        .bind(gate.archive.as_bytes().as_slice())
        .execute(&mut database)
        .await
        .map_err(|err| {
            codec::unknown_commit_non_idempotent("cloud_restore_ready", err.to_string())
        })?
        .rows_affected();
        if changed != 1 {
            return Err(invalid(ValidationReason::InvalidState));
        }
    } else {
        verify_restored(&mut database, &gate, &archive.cuts.epochs, false).await?;
        // A ready replay bypasses runtime bootstrap, including its catalog check.
        notarium_canonical::schema::verify_postgres_catalog(&mut database, CLOUD_CANONICAL_SCHEMA)
            .await?;
        // Check the live Control witnesses without bootstrapping either store.
        // A concurrent keyring change during file verification requires a retry.
        let before = current_keys(&mut database).await?;
        let rows = before.clone();
        let budget = ctx.budget.clone();
        read_source(&ctx.budget.cancellation, move || {
            verify_backup_keys(&target.external_keyring, rows, budget).map(|_| ())
        })
        .await?;
        if current_keys(&mut database).await? != before {
            return Err(invalid(ValidationReason::InvalidState));
        }
    }
    Ok(RestoreReport {
        installation: gate.installation,
        archive_digest: gate.archive,
        histories: gate.histories,
    })
}

async fn current_keys(conn: &mut PgConnection) -> Result<Vec<BackupKeyRow>, PortError> {
    let rows = sqlx::query_as::<_, (String, String, i64, String, String)>(
        "SELECT key_id,key_hash,generation,state,canary FROM v1_control.secret_keyring
         WHERE retired_at IS NULL ORDER BY generation LIMIT $1",
    )
    .bind(MAX_BACKUP_KEYS as i64 + 1)
    .fetch_all(conn)
    .await
    .map_err(pg_error)?;
    Ok(rows
        .into_iter()
        .map(
            |(key_id, key_hash, generation, state, canary)| BackupKeyRow {
                key_id,
                key_hash,
                generation,
                state,
                canary,
            },
        )
        .collect())
}

async fn open_gate(
    conn: &mut PgConnection,
    s3: &S3Config,
    archive: &VerifiedArchive,
) -> Result<Gate, PortError> {
    let digest = archive
        .report
        .archive_digest
        .ok_or_else(|| invalid(ValidationReason::InvalidDigest))?;
    let installation = archive.report.installation.clone();
    let prefix = s3.application_prefix.trim_matches('/');
    if prefix.is_empty() || prefix.contains("..") || prefix.contains(['\\', '\0']) {
        return Err(invalid(ValidationReason::InvalidPathComponent));
    }
    let location = namespace_fingerprint(s3)?;
    let (has_gate, valid_gate): (bool, bool) = sqlx::query_as(
        "SELECT gate IS NOT NULL, EXISTS(
            SELECT 1 FROM pg_catalog.pg_class c
            JOIN pg_catalog.pg_attribute a ON a.attrelid=c.oid
            WHERE c.oid=gate AND c.relkind='r' AND c.relpersistence='p'
              AND a.attname='namespace_owner' AND NOT a.attisdropped)
         FROM (SELECT to_regclass('notarium_restore.readiness') AS gate) r",
    )
    .fetch_one(&mut *conn)
    .await
    .map_err(pg_error)?;
    if has_gate {
        if !valid_gate {
            return Err(invalid(ValidationReason::InvalidState));
        }
        type GateRow = (String, Vec<u8>, Vec<u8>, String, bool, String, Vec<u8>);
        let (install, saved, target, histories, canonical_loaded, phase, namespace_owner): GateRow = sqlx::query_as(
             "SELECT installation_id,archive_digest,object_namespace,histories,canonical_loaded,phase,namespace_owner
              FROM notarium_restore.readiness WHERE singleton=1 AND octet_length(histories) <= $1",
        ).bind(super::MAX_BACKUP_METADATA_JSON_BYTES as i32).fetch_optional(&mut *conn).await.map_err(pg_error)?
         .ok_or_else(|| invalid(ValidationReason::InvalidState))?;
        let histories: Vec<ChangeCursor> = serde_json::from_str(&histories)
            .map_err(|_| invalid(ValidationReason::InvalidState))?;
        if install != installation.as_str()
            || saved != digest.as_bytes()
            || target != location.as_bytes()
            || !same_cuts(&histories, &archive.cuts.histories)
            || !matches!(phase.as_str(), "reserving" | "loading" | "ready")
            || (phase == "ready" && !canonical_loaded)
            || namespace_owner.len() != 16
        {
            return Err(invalid(ValidationReason::InvalidAuthority));
        }
        bind_prefix(conn, s3, prefix, &namespace_owner, phase == "reserving").await?;
        return Ok(Gate {
            archive: digest,
            namespace_owner,
            installation,
            histories,
            reopened: true,
            canonical_loaded,
            ready: phase == "ready",
        });
    }
    let empty: bool = sqlx::query_scalar(
        "SELECT NOT EXISTS(SELECT 1 FROM pg_namespace
            WHERE nspname NOT IN ('public','information_schema','pg_catalog','pg_toast')
                AND nspname NOT LIKE 'pg_temp_%' AND nspname NOT LIKE 'pg_toast_temp_%')
         AND NOT EXISTS(SELECT 1 FROM pg_class c JOIN pg_namespace n ON n.oid=c.relnamespace
            WHERE n.nspname='public')",
    )
    .fetch_one(&mut *conn)
    .await
    .map_err(pg_error)?;
    if !empty {
        return Err(invalid(ValidationReason::InvalidState));
    }
    require_empty_prefix(s3, prefix).await?;
    let namespace_owner = codec::csprng_16()?.to_vec();
    let mut histories = archive.cuts.histories.clone();
    for cursor in &mut histories {
        cursor.scope.incarnation = HistoryIncarnation::from_bytes(codec::csprng_16()?);
    }
    let serialized = super::encode_journal(&histories)?;
    let mut tx = conn.begin().await.map_err(pg_error)?;
    sqlx::raw_sql(
        "CREATE SCHEMA notarium_restore;
         CREATE TABLE notarium_restore.readiness (
           singleton INTEGER PRIMARY KEY CHECK(singleton=1),
           installation_id TEXT NOT NULL,
           archive_digest BYTEA NOT NULL CHECK(octet_length(archive_digest)=32),
           object_namespace BYTEA NOT NULL CHECK(octet_length(object_namespace)=32),
           namespace_owner BYTEA NOT NULL CHECK(octet_length(namespace_owner)=16),
           histories TEXT NOT NULL,
           canonical_loaded BOOLEAN NOT NULL DEFAULT FALSE,
           phase TEXT NOT NULL CHECK(phase IN ('reserving','loading','ready'))
         );",
    )
    .execute(&mut *tx)
    .await
    .map_err(pg_error)?;
    sqlx::query(
        "INSERT INTO notarium_restore.readiness(singleton,installation_id,archive_digest,object_namespace,histories,namespace_owner,phase)
         VALUES(1,$1,$2,$3,$4,$5,'reserving')",
    ).bind(installation.as_str()).bind(digest.as_bytes().as_slice())
        .bind(location.as_bytes().as_slice()).bind(serialized).bind(&namespace_owner)
        .execute(&mut *tx).await.map_err(pg_error)?;
    tx.commit().await.map_err(pg_error)?;
    bind_prefix(conn, s3, prefix, &namespace_owner, true).await?;
    Ok(Gate {
        archive: digest,
        namespace_owner,
        installation,
        histories,
        reopened: false,
        canonical_loaded: false,
        ready: false,
    })
}

async fn bind_prefix(
    conn: &mut PgConnection,
    config: &S3Config,
    prefix: &str,
    owner: &[u8],
    reserving: bool,
) -> Result<(), PortError> {
    let transport = ReqwestS3Transport::new(config)?;
    let request = S3RawRequest {
        method: Method::GET,
        key: Some(format!("{prefix}/.notarium-restore-owner")),
        query: Vec::new(),
        headers: Vec::new(),
        body: Bytes::new(),
    };
    let mut object = transport.send_bounded(request.clone(), 8192).await?;
    if object.status == 404 && reserving {
        // Both databases may have observed an empty prefix. The conditional
        // create is the point at which exactly one durable database nonce wins.
        require_empty_prefix(config, prefix).await?;
        let put = S3RawRequest {
            method: Method::PUT,
            headers: vec![("if-none-match".into(), "*".into())],
            body: Bytes::copy_from_slice(owner),
            ..request.clone()
        };
        let response = transport.send_bounded(put, 8192).await?;
        if !matches!(response.status, 200 | 201 | 409 | 412) {
            return Err(invalid(ValidationReason::InvalidState));
        }
        object = transport.send_bounded(request, 8192).await?;
    }
    if object.status != 200 || object.body.as_ref() != owner {
        return Err(invalid(ValidationReason::InvalidAuthority));
    }
    if reserving {
        sqlx::query("UPDATE notarium_restore.readiness SET phase='loading' WHERE singleton=1 AND phase='reserving' AND namespace_owner=$1")
            .bind(owner).execute(conn).await.map_err(pg_error)?;
    }
    Ok(())
}

async fn require_empty_prefix(config: &S3Config, prefix: &str) -> Result<(), PortError> {
    let transport = ReqwestS3Transport::new(config)?;
    notarium_canonical::blobs::s3::require_empty_prefix(
        &transport,
        config.bucket_mode_policy,
        &format!("{prefix}/"),
    )
    .await
}

async fn restore_control_rows(
    conn: &mut PgConnection,
    control: &ControlStore,
    ctx: &MaintenanceContext,
    archive: &VerifiedArchive,
) -> Result<(), PortError> {
    let persisted: Option<(String, String)> = sqlx::query_as(
        "SELECT installation_id,state FROM v1_control.v1_storage_epoch WHERE singleton=1",
    )
    .fetch_optional(&mut *conn)
    .await
    .map_err(pg_error)?;
    if let Some((id, state)) = persisted {
        if id != archive.report.installation.as_str()
            || !matches!(state.as_str(), "migrating" | "ready")
        {
            return Err(invalid(ValidationReason::InvalidState));
        }
    } else {
        let input = authenticated_payload(archive.control()?, archive.manifest.control);
        let (send, mut rows) = mpsc::channel(1);
        let cancellation = &ctx.budget.cancellation;
        let parsing = read_source(cancellation, move || {
            let mut decoder = SpoolReader::open(input)?;
            while let Some(record) = decoder.next_record()? {
                send.blocking_send(record).map_err(|_| {
                    codec::cancelled_not_committed(
                        "cloud_restore_control",
                        "restore receiver closed",
                    )
                })?;
            }
            Ok(())
        });
        let mut transaction = control.begin_target_import(ctx.clone()).await?;
        let writing = async {
            while let Some(mut record) = rows.recv().await {
                check_cancelled(cancellation)?;
                if let TargetRecord::V1StorageEpoch {
                    state,
                    receipt_json,
                    receipt_sha256,
                    ..
                } = &mut record
                {
                    "migrating".clone_into(state);
                    *receipt_json = None;
                    *receipt_sha256 = None;
                }
                transaction.append(&[record]).await?;
            }
            Ok::<_, PortError>(())
        };
        tokio::try_join!(parsing, writing)?;
        transaction.finish().await?;
    }
    sqlx::query(
        "UPDATE v1_control.v1_storage_epoch SET state='ready' WHERE singleton=1
         AND installation_id=$1 AND state='migrating'",
    )
    .bind(archive.report.installation.as_str())
    .execute(&mut *conn)
    .await
    .map_err(pg_error)?;
    Ok(())
}

async fn restore_canonical_rows(
    conn: &mut PgConnection,
    gate: &Gate,
    store: &S3BlobStore,
    ctx: &MaintenanceContext,
    archive: &Arc<VerifiedArchive>,
    options: &BackupOptions,
) -> Result<(), PortError> {
    notarium_canonical::schema::bootstrap_postgres_schema(
        conn,
        CLOUD_CANONICAL_SCHEMA,
        &gate.installation,
    )
    .await?;
    let mut tx = conn.begin().await.map_err(pg_error)?;
    sqlx::raw_sql("SET LOCAL search_path TO v1_canonical,pg_catalog; DELETE FROM schema_meta")
        .execute(&mut *tx)
        .await
        .map_err(pg_error)?;
    let cancellation = &ctx.budget.cancellation;
    let witness = import_postgres_spool(
        authenticated_payload(archive.canonical()?, archive.manifest.canonical),
        archive.manifest.canonical.bytes,
        options.max_pg_row_bytes,
        cancellation.clone(),
        &mut tx,
    )
    .await?;
    if witness.installation != gate.installation || witness.histories != archive.cuts.histories {
        return Err(invalid(ValidationReason::InvalidDigest));
    }
    sqlx::raw_sql(
        "DELETE FROM account_catalog_receipts;
         DELETE FROM blob_parts;
         DELETE FROM blob_publications;
         DELETE FROM blob_catalog WHERE ref_count=0;
         UPDATE content_jobs SET lease_owner=NULL, lease_until_ms=NULL, claim_space_epoch=NULL, artifacts_json='[]',result_msgpack=NULL,
           state=CASE WHEN state IN ('queued','running') THEN 'failed' ELSE state END;",
    ).execute(&mut *tx).await.map_err(pg_error)?;
    let (mut remaining, mut index) = read_source(cancellation, {
        let archive = Arc::clone(archive);
        move || archive.restore_index()
    })
    .await?;
    while remaining > 0 {
        let count = remaining.min(128);
        let (decoded, remainder) = read_source(cancellation, move || {
            let decoded = (0..count)
                .map(|_| CasRecord::read(&mut index))
                .collect::<Result<Vec<_>, _>>()?;
            Ok((decoded, index))
        })
        .await?;
        index = remainder;
        remaining -= count;
        for record in decoded {
            check_cancelled(cancellation)?;
            restore_publication(&mut tx, gate, store, archive, record, cancellation).await?;
        }
    }
    let missing: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM blob_references r
          LEFT JOIN blob_publications p ON p.space_id=r.space_id AND p.publication_id=r.publication_id
          WHERE p.publication_id IS NULL OR p.content_blake3<>r.content_blake3)",
    ).fetch_one(&mut *tx).await.map_err(pg_error)?;
    if missing {
        return Err(invalid(ValidationReason::InvalidDigest));
    }
    sqlx::query("UPDATE notarium_restore.readiness SET canonical_loaded=true WHERE singleton=1")
        .execute(&mut *tx)
        .await
        .map_err(pg_error)?;
    tx.commit().await.map_err(pg_error)
}

async fn restore_publication(
    tx: &mut Transaction<'_, Postgres>,
    gate: &Gate,
    store: &S3BlobStore,
    source: &VerifiedArchive,
    record: CasRecord,
    cancellation: &Cancellation,
) -> Result<(), PortError> {
    let mut identity = blake3::Hasher::new();
    identity.update(b"notarium-restored-publication-v1\0");
    identity.update(&gate.namespace_owner);
    identity.update(gate.archive.as_bytes());
    identity.update(record.space.as_str().as_bytes());
    identity.update(record.digest.as_bytes());
    let digest = identity.finalize();
    let publication = format!(
        "pub_{:032x}",
        u128::from_be_bytes(digest.as_bytes()[..16].try_into().unwrap())
    );
    let count = record.raw.div_ceil(S3_MAX_RAW_CHUNK_BYTES as u64).max(1);
    let part_count = i32::try_from(count).map_err(|_| invalid(ValidationReason::BudgetExceeded))?;
    let now = codec::now_unix_ms()?;
    sqlx::query(
        "INSERT INTO blob_publications(space_id,publication_id,content_blake3,owner_epoch,codec,state,
              manifest_sealed,part_count,raw_size,compressed_size,created_at_ms,updated_at_ms)
         SELECT space_id,$2,$3,active_epoch,'s3_chunked_v1','active',1,$4,$5,0,$6,$6 FROM spaces WHERE space_id=$1",
    ).bind(record.space.as_str()).bind(&publication).bind(record.digest.as_bytes().as_slice())
        .bind(part_count).bind(record.raw as i64).bind(now)
        .execute(&mut **tx).await.map_err(pg_error)?;
    let mut next = Box::new(part_reader(source.blob(&record)?, record.clone())?);
    let mut compressed = 0_i64;
    for position in 0..part_count {
        // Release the blocking worker before S3 reconciliation. A duplicate
        // PUT may need that same worker to verify the existing compressed part.
        let (part, reader) = read_source(cancellation, move || {
            let part = next(position as u32)?;
            Ok((part, next))
        })
        .await?;
        next = reader;
        check_cancelled(cancellation)?;
        let key = format!(
            "{}spaces/{}/cas-v1/{publication}/{}",
            store.application_prefix(),
            record.space,
            part.part_index
        );
        let observed = store.put_part_if_absent_or_reconcile(&key, &part).await?;
        sqlx::query(
            "INSERT INTO blob_parts(space_id,publication_id,part_index,raw_size,compressed_size,
                 part_blake3,physical_key,observed_version_id,upload_confirmed)
             VALUES($1,$2,$3,$4,$5,$6,$7,$8,1)",
        )
        .bind(record.space.as_str())
        .bind(&publication)
        .bind(part.part_index as i32)
        .bind(part.raw_size as i64)
        .bind(part.compressed.len() as i64)
        .bind(part.part_blake3.as_bytes().as_slice())
        .bind(key)
        .bind(observed)
        .execute(&mut **tx)
        .await
        .map_err(pg_error)?;
        compressed += part.compressed.len() as i64;
    }
    sqlx::query(
        "UPDATE blob_publications SET compressed_size=$1 WHERE space_id=$2 AND publication_id=$3",
    )
    .bind(compressed)
    .bind(record.space.as_str())
    .bind(&publication)
    .execute(&mut **tx)
    .await
    .map_err(pg_error)?;
    sqlx::query("UPDATE blob_catalog SET current_publication_id=$1,compressed_size=$2,quarantined_at_ms=NULL
        WHERE space_id=$3 AND content_blake3=$4 AND ref_count>0")
        .bind(&publication).bind(compressed).bind(record.space.as_str()).bind(record.digest.as_bytes().as_slice())
        .execute(&mut **tx).await.map_err(pg_error)?;
    sqlx::query(
        "UPDATE blob_references SET publication_id=$1 WHERE space_id=$2 AND content_blake3=$3",
    )
    .bind(publication)
    .bind(record.space.as_str())
    .bind(record.digest.as_bytes().as_slice())
    .execute(&mut **tx)
    .await
    .map_err(pg_error)?;
    Ok(())
}

fn part_reader(
    reader: impl Read + Seek,
    record: CasRecord,
) -> Result<impl FnMut(u32) -> Result<PreparedBlobPart, PortError>, PortError> {
    let mut input = zstd::stream::read::Decoder::new(reader)
        .map_err(io_error)?
        .single_frame();
    input.window_log_max(23).map_err(io_error)?;
    let mut buffer = Vec::new();
    let mut remaining = record.raw;
    let mut hash = blake3::Hasher::new();
    Ok(move |part_index| {
        let size = remaining.min(S3_MAX_RAW_CHUNK_BYTES as u64) as usize;
        buffer.resize(size, 0);
        input.read_exact(&mut buffer).map_err(io_error)?;
        hash.update(&buffer);
        remaining -= size as u64;
        if remaining == 0
            && (input.read(&mut [0]).map_err(io_error)? != 0
                || input.get_mut().stream_position().map_err(io_error)? != record.compressed
                || hash.finalize().as_bytes() != record.digest.as_bytes())
        {
            return Err(invalid(ValidationReason::InvalidDigest));
        }
        let encoded = zstd::stream::encode_all(buffer.as_slice(), 3).map_err(io_error)?;
        Ok(PreparedBlobPart {
            part_index,
            raw_size: size as u64,
            part_blake3: ContentDigest::from_bytes(*blake3::hash(&buffer).as_bytes()),
            compressed: Arc::from(encoded),
        })
    })
}

async fn rotate(
    conn: &mut PgConnection,
    control: &ControlStore,
    ctx: &MaintenanceContext,
    target: &CloudRestoreTarget,
    archive: &VerifiedArchive,
    gate: &Gate,
    options: BackupOptions,
) -> Result<(), PortError> {
    let config = CanonicalConfig {
        installation_id: gate.installation.clone(),
        sql: SqlBackendConfig::postgres_default(target.database.clone(), CLOUD_CANONICAL_SCHEMA),
        blobs: notarium_canonical::BlobBackendConfig::S3(Box::new(target.object_store.clone())),
        writer: WriterConfig::default(),
        snapshot_retention: std::time::Duration::from_secs(300),
        default_backup_budget: notarium_canonical::config::default_postgres_backup_budget(),
    };
    let (store, runtime) = CanonicalRuntime::open_for_restore(config, &ctx.authority).await?;
    let result = async {
        let current = read_histories(conn, None).await?;
        if !matches_restored(&current, gate, &archive.cuts.epochs, true) {
            if current.histories != archive.cuts.histories || current.epochs != archive.cuts.epochs
            {
                return Err(invalid(ValidationReason::HistoryIncarnationMismatch));
            }
            let rotated = store
                .restore_cursors(ctx.clone(), gate.histories.clone())
                .await;
            if rotated.is_err()
                && !matches_restored(
                    &read_histories(conn, None).await?,
                    gate,
                    &archive.cuts.epochs,
                    true,
                )
            {
                rotated?;
            }
        }
        let keyring = Keyring::open(
            control.clone(),
            KeyringLocation::External(target.external_keyring.clone()),
            ctx.budget.clone(),
        )
        .await?;
        let backup = ControlBackup::new(
            control.clone(),
            keyring,
            target.scratch.clone(),
            BackupConfig::default(),
        )?;
        backup
            .restore_cursors(ctx.clone(), gate.histories.clone())
            .await?;
        if gate.reopened {
            // Control can commit before the canonical transaction rolls back.
            // Recheck both stores and the exact CAS versions on every resume.
            let live = Box::pin(run_fsck(
                MaintenanceContext {
                    authority: ServiceAuthority::admit(ServicePurpose::Fsck),
                    budget: ctx.budget.clone(),
                },
                FsckInput::Live {
                    canonical: &store,
                    control: &backup,
                },
                &target.external_keyring,
                options,
            ))
            .await?;
            if live.installation != gate.installation
                || live.revisions != archive.report.revisions
                || live.blobs != archive.report.blobs
                || live.raw_blob_bytes != archive.report.raw_blob_bytes
                || live.readable_keys != archive.report.readable_keys
            {
                return Err(invalid(ValidationReason::InvalidDigest));
            }
        } else {
            let count = sqlx::query_scalar("SELECT count(*) FROM v1_canonical.revisions")
                .fetch_one(&mut *conn)
                .await
                .map_err(pg_error)?;
            verify_revision_count(count, archive.report.revisions)?;
        }
        Ok::<_, PortError>(())
    }
    .await;
    drop(store);
    let shutdown = runtime.shutdown().await;
    result?;
    shutdown?;
    verify_restored(conn, gate, &archive.cuts.epochs, true).await
}

async fn read_histories(
    conn: &mut PgConnection,
    published: Option<&[ChangeCursor]>,
) -> Result<SpaceCuts, PortError> {
    // Only the archived Spaces are relevant once new Spaces can be created.
    let ids = published.map(|saved| {
        saved
            .iter()
            .map(|c| c.scope.space_id.as_str())
            .collect::<Vec<_>>()
    });
    let rows = sqlx::query_as::<_, (String, Vec<u8>, i64, i64)>(
        r#"SELECT space_id,history_incarnation,last_seq,active_epoch FROM v1_canonical.spaces
        WHERE $1::text[] IS NULL OR space_id=ANY($1) ORDER BY space_id COLLATE "C" LIMIT $2"#,
    )
    .bind(ids)
    .bind(notarium_core::ports::MAX_BACKUP_SPACES as i64 + 1)
    .fetch_all(conn)
    .await
    .map_err(pg_error)?;
    let mut actual = SpaceCuts::default();
    for (space, history, last, epoch) in rows {
        actual.push(crate::fsck::cursor(&space, &history, last)?, epoch)?;
    }
    Ok(actual)
}

fn matches_restored(actual: &SpaceCuts, gate: &Gate, epochs: &[i64], require_cut: bool) -> bool {
    let count = gate.histories.len();
    actual.histories.len() == count
        && epochs.len() == count
        && actual.epochs.len() == count
        && gate
            .histories
            .iter()
            .zip(&actual.histories)
            .enumerate()
            .all(|(i, (saved, current))| {
                current.scope == saved.scope
                    && (current.after == saved.after
                        || (!require_cut && current.after > saved.after))
                    && rotated_epoch(epochs[i], actual.epochs[i], require_cut)
            })
}

async fn verify_restored(
    conn: &mut PgConnection,
    gate: &Gate,
    epochs: &[i64],
    require_cut: bool,
) -> Result<(), PortError> {
    let actual = read_histories(conn, (!require_cut).then_some(gate.histories.as_slice())).await?;
    if !matches_restored(&actual, gate, epochs, require_cut) {
        return Err(invalid(ValidationReason::HistoryIncarnationMismatch));
    }
    verify_witnesses(conn, gate).await?;
    // The ledger and snapshot can both pass with an unlogged Control table.
    let required = TargetTable::ALL
        .iter()
        .map(|t| t.name())
        .collect::<Vec<_>>();
    let count: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM pg_catalog.pg_class
         WHERE relnamespace='v1_control'::regnamespace AND relkind='r' AND relpersistence='p'
           AND relname::text=ANY($1::text[])",
    )
    .bind(&required)
    .fetch_one(conn)
    .await
    .map_err(pg_error)?;
    if count != required.len() as i64 {
        return Err(invalid(ValidationReason::InvalidState));
    }
    Ok(())
}

async fn verify_witnesses(conn: &mut PgConnection, gate: &Gate) -> Result<(), PortError> {
    let (version, checksum): (i32, Vec<u8>) = sqlx::query_as(
        "SELECT c.schema_version,c.manifest_checksum
         FROM v1_canonical.schema_meta c JOIN v1_control.v1_storage_epoch t
          ON t.installation_id=c.installation_id WHERE c.installation_id=$1
           AND c.singleton_id=1 AND c.migration_state='ready' AND c.epoch_version=$2
           AND t.singleton=1 AND t.state='ready' AND t.epoch_version=$2",
    )
    .bind(gate.installation.as_str())
    .bind(SUPPORTED_V1_EPOCH as i32)
    .fetch_optional(&mut *conn)
    .await
    .map_err(pg_error)?
    .ok_or_else(|| invalid(ValidationReason::InvalidState))?;
    verify_schema_witness(
        u32::try_from(version).map_err(|_| invalid(ValidationReason::InvalidState))?,
        &checksum,
    )?;
    if !postgres_migrations_applied(conn).await.map_err(pg_error)? {
        return Err(invalid(ValidationReason::InvalidState));
    }
    Ok(())
}

fn pg_error(error: sqlx::Error) -> PortError {
    codec::internal_not_committed("cloud_restore_database", error.to_string())
}
