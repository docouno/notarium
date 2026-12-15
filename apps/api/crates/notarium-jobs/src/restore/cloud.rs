use std::{
    fs,
    io::{Read, Seek, SeekFrom, Write},
    path::PathBuf,
    sync::Arc,
    time::Duration,
};

use bytes::Bytes;
use cap_std::{ambient_authority, fs::Dir};
use http::Method;
use notarium_canonical::{
    CanonicalConfig, CanonicalRuntime, PgConnectConfig, S3BucketModePolicy, S3Config,
    SqlBackendConfig, WriterConfig,
    backup::{import_postgres_spool, verify_schema_witness},
    blobs::{
        PreparedBlobPart, S3_MAX_RAW_CHUNK_BYTES,
        s3::{
            ReqwestS3Transport, S3BlobStore, S3RawRequest, S3Transport, namespace_fingerprint,
            require_empty_prefix,
        },
    },
    build_pg_connect_options, codec,
};
use notarium_control::{
    backup::{BackupConfig, ControlBackup, SpoolReader},
    keyring::{BackupKeyRow, Keyring, KeyringLocation, verify_backup_keys},
    store::{
        ControlStore, PostgresConfig, TargetRecord, postgres_control_tables_permanent,
        postgres_migrations_applied,
    },
};
use notarium_core::{
    DomainError,
    epoch::{CLOUD_CANONICAL_SCHEMA, CLOUD_RESTORE_LOCK, DataRoot, SUPPORTED_V1_EPOCH},
    error::{PortError, ValidationReason},
    ids::{ContentDigest, HistoryIncarnation, InstallationId},
    ports::{
        BackupParticipantPort, CallBudget, Cancellation, MAX_BACKUP_KEYS, MaintenanceContext,
        ServiceAuthority, ServicePurpose,
    },
    receipt::ChangeCursor,
};
use sqlx::{Connection, PgConnection};
use tokio::{sync::mpsc, task::JoinSet};

use super::{RestoreReport, rotated_epoch, same_cuts, verify_revision_count};
use crate::{
    BackupOptions,
    artifacts::{ScratchDirectory, child_dir},
    backup_format::{CasRecord, authenticated_payload, check_cas_record_bounds, invalid, io_error},
    fsck::{
        FsckInput, SpaceCuts, VerifiedArchive, classify_zstd_decode_err, finish_range_read,
        finish_tracked_zstd, open_tracked_zstd, run_fsck,
    },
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

fn restore_cancelled() -> PortError {
    codec::cancelled_not_committed("cloud_restore", "restore stopped before publication")
}

fn remaining_budget(ctx: &MaintenanceContext, deadline: MaintenanceDeadline) -> CallBudget {
    CallBudget {
        request: ctx.budget.request.clone(),
        cancellation: ctx.budget.cancellation.clone(),
        remaining: deadline.remaining(),
    }
}

fn ctx_with_remaining(
    ctx: &MaintenanceContext,
    deadline: MaintenanceDeadline,
) -> MaintenanceContext {
    MaintenanceContext {
        authority: ctx.authority.clone(),
        budget: remaining_budget(ctx, deadline),
    }
}

async fn cancellable<T, F: std::future::Future<Output = Result<T, PortError>>>(
    cancellation: &Cancellation,
    fut: F,
) -> Result<T, PortError> {
    tokio::select! {
        biased;
        () = cancellation.cancelled() => Err(restore_cancelled()),
        result = fut => result,
    }
}

pub(super) async fn restore(
    ctx: MaintenanceContext,
    target: CloudRestoreTarget,
    archive: VerifiedArchive,
    options: BackupOptions,
    deadline: MaintenanceDeadline,
) -> Result<RestoreReport, PortError> {
    let cancellation = ctx.budget.cancellation.clone();
    check_cancelled(&cancellation)?;
    let archive = Arc::new(archive);
    let timeout = ctx.budget.remaining.as_millis().clamp(1, i32::MAX as u128) as i32;
    let options_pg = build_pg_connect_options(&target.database).options([
        ("statement_timeout", timeout),
        ("lock_timeout", timeout),
        ("idle_in_transaction_session_timeout", timeout),
        ("client_connection_check_interval", 1000),
    ]);
    let mut database = cancellable(&cancellation, async {
        PgConnection::connect_with(&options_pg)
            .await
            .map_err(pg_error)
    })
    .await?;
    // Keep `database` (and `CLOUD_RESTORE_LOCK`) alive while cooperative
    // cancellation drains `ControlStore`, `CanonicalRuntime`, and live `fsck`,
    // then close the session cleanly before returning.
    let result = Box::pin(restore_locked(
        &mut database,
        options_pg,
        ctx,
        target,
        archive,
        options,
        deadline,
    ))
    .await;
    let _ = tokio::time::timeout(Duration::from_millis(250), database.close()).await;
    result
}

async fn restore_locked(
    database: &mut PgConnection,
    options_pg: sqlx::postgres::PgConnectOptions,
    ctx: MaintenanceContext,
    target: CloudRestoreTarget,
    archive: Arc<VerifiedArchive>,
    options: BackupOptions,
    deadline: MaintenanceDeadline,
) -> Result<RestoreReport, PortError> {
    let cancellation = ctx.budget.cancellation.clone();
    let acquired: bool = cancellable(&cancellation, async {
        sqlx::query_scalar("SELECT pg_try_advisory_lock($1)")
            .bind(CLOUD_RESTORE_LOCK)
            .fetch_one(&mut *database)
            .await
            .map_err(pg_error)
    })
    .await?;
    if !acquired {
        return Err(DomainError::MigrationInProgress.into());
    }
    cancellable(&cancellation, async {
        sqlx::raw_sql("SET synchronous_commit=on")
            .execute(&mut *database)
            .await
            .map_err(pg_error)
    })
    .await?;
    let gate = cancellable(
        &cancellation,
        open_gate(database, &target.object_store, &archive),
    )
    .await?;
    if !gate.ready {
        if gate.canonical_loaded {
            // Both schemas had committed. A missing one must not be bootstrapped anew.
            cancellable(&cancellation, verify_witnesses(database, &gate)).await?;
        }
        deadline.check(&cancellation)?;
        // Await bootstrap to completion under `CLOUD_RESTORE_LOCK` with the
        // remaining wall-clock budget so its owned pool/migration worker is
        // never detached while releasing the lock and never outlives the deadline.
        let control_budget = remaining_budget(&ctx, deadline);
        let control = ControlStore::postgres_for_restore(
            PostgresConfig::from_connect_options(options_pg),
            &ctx.authority,
            &control_budget,
        )
        .await
        .map_err(|err| {
            super::pre_publication_error(err, deadline, &cancellation, "cloud_restore")
        })?;
        let recover = async {
            check_cancelled(&cancellation)?;
            if !gate.canonical_loaded {
                let control_ctx = ctx_with_remaining(&ctx, deadline);
                restore_control_rows(database, &control, &control_ctx, &archive).await?;
                let s3 = Arc::new(
                    cancellable(
                        &cancellation,
                        S3BlobStore::open(target.object_store.clone(), None),
                    )
                    .await?,
                );
                let canonical_ctx = ctx_with_remaining(&ctx, deadline);
                restore_canonical_rows(
                    database,
                    &gate,
                    &s3,
                    &target.scratch,
                    &canonical_ctx,
                    &archive,
                    &options,
                )
                .await?;
            }
            Box::pin(rotate(
                database, &control, &ctx, &target, &archive, &gate, options, deadline,
            ))
            .await
        }
        .await
        .map_err(|err| super::pre_publication_error(err, deadline, &cancellation, "cloud_restore"));
        control.close_bounded(Duration::from_millis(500)).await;
        recover?;
        deadline.check(&ctx.budget.cancellation)?;
        let remaining_ms = deadline.remaining().as_millis().clamp(1, i32::MAX as u128) as i32;
        cancellable(&cancellation, async {
            sqlx::query(
                "SELECT set_config('statement_timeout', $1, false), set_config('lock_timeout', $1, false)",
            )
            .bind(format!("{remaining_ms}ms"))
            .execute(&mut *database)
            .await
            .map_err(pg_error)
        })
        .await?;
        deadline.check(&ctx.budget.cancellation)?;
        // Once the bounded readiness UPDATE is dispatched, wait up to the
        // remaining wall-clock budget for PostgreSQL's actual commit outcome
        // instead of aborting on cooperative cancellation; any timeout or
        // transport error after dispatch leaves the commit outcome Unknown.
        let update = sqlx::query(concat!(
            "UPDATE notarium_restore.readiness r SET phase='ready' FROM (",
            include_str!("../../../../sql/restore_catalog.sql"),
            ") catalog WHERE catalog.complete
               AND (SELECT COUNT(*) FROM notarium_restore.readiness) = 1
               AND r.singleton=1 AND r.canonical_loaded AND r.phase='loading' AND r.archive_digest=$1",
        ))
        .bind(gate.archive.as_bytes().as_slice())
        .execute(&mut *database);
        let changed =
            tokio::time::timeout(deadline.remaining().max(Duration::from_millis(1)), update)
                .await
                .map_err(|_| {
                    codec::unknown_commit_non_idempotent(
                        "cloud_restore_ready",
                        "readiness publication timed out waiting for commit acknowledgement",
                    )
                })?
                .map_err(|err| {
                    codec::unknown_commit_non_idempotent("cloud_restore_ready", err.to_string())
                })?
                .rows_affected();
        if changed != 1 {
            return Err(invalid(ValidationReason::InvalidState));
        }
    } else {
        cancellable(
            &cancellation,
            verify_restored(database, &gate, &archive.cuts.epochs, false),
        )
        .await?;
        // A ready replay bypasses runtime bootstrap, including its catalog check.
        cancellable(
            &cancellation,
            notarium_canonical::schema::verify_postgres_catalog(database, CLOUD_CANONICAL_SCHEMA),
        )
        .await?;
        // Check the live Control witnesses without bootstrapping either store.
        // A concurrent keyring change during file verification requires a retry.
        let before = cancellable(&cancellation, current_keys(database)).await?;
        let rows = before.clone();
        let budget = ctx.budget.clone();
        read_source(&ctx.budget.cancellation, move || {
            verify_backup_keys(&target.external_keyring, rows, budget).map(|_| ())
        })
        .await?;
        if cancellable(&cancellation, current_keys(database)).await? != before {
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
    let (reserved, consistent, complete): (bool, bool, bool) =
        sqlx::query_as(include_str!("../../../../sql/restore_catalog.sql"))
            .fetch_one(&mut *conn)
            .await
            .map_err(pg_error)?;
    if reserved {
        if !consistent {
            return Err(invalid(ValidationReason::InvalidState));
        }
        type GateRow = (String, Vec<u8>, Vec<u8>, String, bool, String, Vec<u8>);
        let (install, saved, target, histories, canonical_loaded, phase, namespace_owner): GateRow = sqlx::query_as(
             "SELECT installation_id,archive_digest,object_namespace,histories,canonical_loaded,phase,namespace_owner
              FROM notarium_restore.readiness WHERE singleton=1 AND octet_length(histories) BETWEEN 1 AND $1
                AND octet_length(namespace_owner)=16 AND octet_length(archive_digest)=32
                AND octet_length(object_namespace)=32",
        ).bind(super::MAX_BACKUP_METADATA_JSON_BYTES as i32).fetch_optional(&mut *conn).await.map_err(pg_error)?
         .ok_or_else(|| invalid(ValidationReason::InvalidState))?;
        // After the load committed, missing witnesses or a reserving phase are
        // installation damage. Never re-reserve S3 or bootstrap replacement schemas.
        if canonical_loaded && (!complete || phase == "reserving") {
            return Err(invalid(ValidationReason::InvalidState));
        }
        let histories: Vec<ChangeCursor> = serde_json::from_str(&histories)
            .map_err(|_| invalid(ValidationReason::InvalidState))?;
        if install != installation.as_str()
            || saved != digest.as_bytes()
            || target != location.as_bytes()
            || !same_cuts(&histories, &archive.cuts.histories)
            || !matches!(phase.as_str(), "reserving" | "loading" | "ready")
            || (phase == "ready" && !canonical_loaded)
        {
            return Err(invalid(ValidationReason::InvalidAuthority));
        }
        if !canonical_loaded {
            let (has_ledger, has_epoch): (bool, bool) = sqlx::query_as(
                "SELECT to_regclass('v1_control._sqlx_migrations') IS NOT NULL,
                        to_regclass('v1_control.v1_storage_epoch') IS NOT NULL",
            )
            .fetch_one(&mut *conn)
            .await
            .map_err(pg_error)?;
            if has_epoch {
                if !postgres_migrations_applied(conn).await? {
                    return Err(invalid(ValidationReason::InvalidState));
                }
            } else if has_ledger {
                let has_rows: bool =
                    sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM v1_control._sqlx_migrations)")
                        .fetch_one(&mut *conn)
                        .await
                        .map_err(pg_error)?;
                if has_rows {
                    return Err(invalid(ValidationReason::InvalidState));
                }
            }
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
                AND nspname !~ '^pg_(toast_)?temp_[0-9]+$')
         AND NOT EXISTS(SELECT 1 FROM pg_class c JOIN pg_namespace n ON n.oid=c.relnamespace
            WHERE n.nspname='public')",
    )
    .fetch_one(&mut *conn)
    .await
    .map_err(pg_error)?;
    if !empty {
        return Err(invalid(ValidationReason::InvalidState));
    }
    require_empty_prefix(
        &ReqwestS3Transport::new(s3)?,
        s3.bucket_mode_policy,
        &format!("{prefix}/"),
    )
    .await?;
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
    check_prefix_owner(
        &ReqwestS3Transport::new(config)?,
        config.bucket_mode_policy,
        prefix,
        owner,
        reserving,
    )
    .await?;
    if reserving {
        sqlx::query("UPDATE notarium_restore.readiness SET phase='loading' WHERE singleton=1 AND phase='reserving' AND namespace_owner=$1")
            .bind(owner).execute(conn).await.map_err(pg_error)?;
    }
    Ok(())
}

async fn check_prefix_owner(
    transport: &dyn S3Transport,
    policy: S3BucketModePolicy,
    prefix: &str,
    owner: &[u8],
    reserving: bool,
) -> Result<(), PortError> {
    let request = S3RawRequest {
        method: Method::GET,
        key: Some(format!("{prefix}/.notarium-restore-owner")),
        query: Vec::new(),
        headers: Vec::new(),
        body: Bytes::new(),
    };
    let mut object = transport
        .send_bounded(request.clone(), 8192)
        .await?
        .check_available()?;
    if object.status == 404 && reserving {
        // Both databases may have observed an empty prefix. The conditional
        // create is the point at which exactly one durable database nonce wins.
        require_empty_prefix(transport, policy, &format!("{prefix}/")).await?;
        let put = S3RawRequest {
            method: Method::PUT,
            headers: vec![("if-none-match".into(), "*".into())],
            body: Bytes::copy_from_slice(owner),
            ..request.clone()
        };
        let response = transport.send_bounded(put, 8192).await?.check_available()?;
        if !matches!(response.status, 200 | 201 | 409 | 412) {
            return Err(invalid(ValidationReason::InvalidState));
        }
        object = transport
            .send_bounded(request, 8192)
            .await?
            .check_available()?;
    }
    if object.status != 200 || object.body.as_ref() != owner {
        return Err(invalid(ValidationReason::InvalidAuthority));
    }
    Ok(())
}

async fn restore_control_rows(
    conn: &mut PgConnection,
    control: &ControlStore,
    ctx: &MaintenanceContext,
    archive: &VerifiedArchive,
) -> Result<(), PortError> {
    let cancellation = &ctx.budget.cancellation;
    let persisted: Option<(String, String)> = cancellable(cancellation, async {
        sqlx::query_as(
            "SELECT installation_id,state FROM v1_control.v1_storage_epoch WHERE singleton=1",
        )
        .fetch_optional(&mut *conn)
        .await
        .map_err(pg_error)
    })
    .await?;
    if let Some((id, state)) = persisted {
        if id != archive.report.installation.as_str()
            || !matches!(state.as_str(), "migrating" | "ready")
        {
            return Err(invalid(ValidationReason::InvalidState));
        }
    } else {
        // Pre-assemble batches on the parser worker bounded by row count and
        // `TargetImport::MAX_BATCH_BYTES` over a two-slot channel so large
        // Control rows stay tightly capped in flight while small rows coalesce
        // up to the full batch size.
        const CONTROL_IMPORT_MAX_BATCH_ROWS: usize = 64;
        const CONTROL_IMPORT_CHANNEL_BATCHES: usize = 2;
        let max_batch_bytes = notarium_control::store::TargetImport::MAX_BATCH_BYTES;
        let control_range = archive.control()?;
        let source = control_range.clone();
        let input = authenticated_payload(control_range, archive.manifest.control);
        let (send, mut batches) =
            mpsc::channel::<Vec<TargetRecord>>(CONTROL_IMPORT_CHANNEL_BATCHES);
        let parser_cancel = cancellation.clone();
        let parsing = read_source(cancellation, move || {
            let result = (|| -> Result<(), PortError> {
                let mut decoder =
                    SpoolReader::open(std::io::BufReader::with_capacity(128 * 1024, input))?;
                let send_batch = |batch: Vec<TargetRecord>| {
                    send.blocking_send(batch).map_err(|_| {
                        codec::cancelled_not_committed(
                            "cloud_restore_control",
                            "restore receiver closed",
                        )
                    })
                };
                let mut batch = Vec::with_capacity(CONTROL_IMPORT_MAX_BATCH_ROWS);
                let mut batch_bytes = 0usize;
                while let Some(mut record) = decoder.next_record()? {
                    check_cancelled(&parser_cancel)?;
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
                    let encoded_bytes = record.encoded_size()?;
                    if !batch.is_empty()
                        && (batch.len() >= CONTROL_IMPORT_MAX_BATCH_ROWS
                            || batch_bytes.saturating_add(encoded_bytes) > max_batch_bytes)
                    {
                        send_batch(std::mem::take(&mut batch))?;
                        batch_bytes = 0;
                    }
                    batch_bytes = batch_bytes.saturating_add(encoded_bytes);
                    batch.push(record);
                    if batch.len() >= CONTROL_IMPORT_MAX_BATCH_ROWS
                        || batch_bytes >= max_batch_bytes
                    {
                        send_batch(std::mem::take(&mut batch))?;
                        batch_bytes = 0;
                    }
                }
                if !batch.is_empty() {
                    send_batch(batch)?;
                }
                Ok(())
            })();
            finish_range_read(&source, &parser_cancel, result)
        });
        let mut transaction =
            cancellable(cancellation, control.begin_target_import(ctx.clone())).await?;
        let writing = async {
            while let Some(batch) = tokio::select! {
                biased;
                () = cancellation.cancelled() => return Err(restore_cancelled()),
                next = batches.recv() => next,
            } {
                check_cancelled(cancellation)?;
                cancellable(cancellation, transaction.append(&batch)).await?;
            }
            Ok::<_, PortError>(())
        };
        tokio::try_join!(parsing, writing)?;
        cancellable(cancellation, transaction.finish()).await?;
    }
    cancellable(cancellation, async {
        sqlx::query(
            "UPDATE v1_control.v1_storage_epoch SET state='ready' WHERE singleton=1
             AND installation_id=$1 AND state='migrating'",
        )
        .bind(archive.report.installation.as_str())
        .execute(&mut *conn)
        .await
        .map_err(pg_error)
    })
    .await?;
    Ok(())
}

const CLOUD_RESTORE_S3_CONCURRENCY: usize = 8;
const CLOUD_RESTORE_PART_CHANNEL_CAPACITY: usize = 2;
const PART_FLUSH_BATCH: usize = 32;

struct StagedPartUpload {
    space_id: String,
    content_blake3: [u8; 32],
    publication_id: String,
    part_count: i32,
    blob_raw_size: i64,
    part: PreparedBlobPart,
}

struct StagedPartRow {
    space_id: String,
    content_blake3: Vec<u8>,
    publication_id: String,
    part_count: i32,
    blob_raw_size: i64,
    part_index: i32,
    part_raw_size: i64,
    part_compressed_size: i64,
    part_blake3: Vec<u8>,
    physical_key: String,
    observed_version_id: Option<String>,
}

async fn flush_staged_parts(
    conn: &mut PgConnection,
    batch: &mut Vec<StagedPartRow>,
) -> Result<(), PortError> {
    if batch.is_empty() {
        return Ok(());
    }
    let len = batch.len();
    let mut space_ids = Vec::with_capacity(len);
    let mut content_hashes = Vec::with_capacity(len);
    let mut pub_ids = Vec::with_capacity(len);
    let mut part_counts = Vec::with_capacity(len);
    let mut blob_raw_sizes = Vec::with_capacity(len);
    let mut part_indices = Vec::with_capacity(len);
    let mut part_raw_sizes = Vec::with_capacity(len);
    let mut part_compressed_sizes = Vec::with_capacity(len);
    let mut part_hashes = Vec::with_capacity(len);
    let mut physical_keys = Vec::with_capacity(len);
    let mut observed_versions = Vec::with_capacity(len);
    for row in batch.drain(..) {
        space_ids.push(row.space_id);
        content_hashes.push(row.content_blake3);
        pub_ids.push(row.publication_id);
        part_counts.push(row.part_count);
        blob_raw_sizes.push(row.blob_raw_size);
        part_indices.push(row.part_index);
        part_raw_sizes.push(row.part_raw_size);
        part_compressed_sizes.push(row.part_compressed_size);
        part_hashes.push(row.part_blake3);
        physical_keys.push(row.physical_key);
        observed_versions.push(row.observed_version_id);
    }
    sqlx::query(
        "INSERT INTO pg_temp.notarium_restored_parts(
             space_id, content_blake3, publication_id, part_count, blob_raw_size,
             part_index, part_raw_size, part_compressed_size, part_blake3,
             physical_key, observed_version_id
         )
         SELECT * FROM UNNEST(
             $1::text[], $2::bytea[], $3::text[], $4::int4[], $5::int8[],
             $6::int4[], $7::int8[], $8::int8[], $9::bytea[],
             $10::text[], $11::text[]
         )",
    )
    .persistent(false)
    .bind(&space_ids)
    .bind(&content_hashes)
    .bind(&pub_ids)
    .bind(&part_counts)
    .bind(&blob_raw_sizes)
    .bind(&part_indices)
    .bind(&part_raw_sizes)
    .bind(&part_compressed_sizes)
    .bind(&part_hashes)
    .bind(&physical_keys)
    .bind(&observed_versions)
    .execute(conn)
    .await
    .map_err(pg_error)?;
    Ok(())
}

/// Verify a multi-part (or oversize-compressed) archived Zstd frame in full
/// before emitting any `PreparedBlobPart`, buffering the recompressed parts in
/// a private scratch file so RAM stays bounded by a single 4 MiB part and a
/// tampered/corrupt archive can never poison a deterministic S3 key.
fn stage_verified_multipart_blob(
    blob: impl Read + Seek,
    record: &CasRecord,
    stage_file: &mut fs::File,
    compressor: &mut zstd::bulk::Compressor<'static>,
    buffer: &mut Vec<u8>,
    cancel: &Cancellation,
    mut emit: impl FnMut(PreparedBlobPart) -> Result<(), PortError>,
) -> Result<(), PortError> {
    check_cas_record_bounds(record)?;
    let part_count = u32::try_from(record.raw.div_ceil(S3_MAX_RAW_CHUNK_BYTES as u64).max(1))
        .map_err(|_| invalid(ValidationReason::BudgetExceeded))?;
    stage_file.set_len(0).map_err(io_error)?;
    stage_file.seek(SeekFrom::Start(0)).map_err(io_error)?;
    let mut input = open_tracked_zstd(blob)?;

    let mut remaining = record.raw;
    let mut hash = blake3::Hasher::new();
    let mut parts_meta: Vec<(u32, u64, ContentDigest, usize)> =
        Vec::with_capacity(part_count as usize);
    for part_index in 0..part_count {
        check_cancelled(cancel)?;
        let size = remaining.min(S3_MAX_RAW_CHUNK_BYTES as u64) as usize;
        buffer.resize(size, 0);
        if input.read_exact(buffer).is_err() {
            return Err(classify_zstd_decode_err(
                input.get_ref().get_ref().io_err(),
                cancel,
            ));
        }
        hash.update(buffer);
        remaining -= size as u64;
        let part_blake3 = ContentDigest::from_bytes(*blake3::hash(buffer).as_bytes());
        let encoded = compressor.compress(buffer).map_err(io_error)?;
        stage_file.write_all(&encoded).map_err(io_error)?;
        parts_meta.push((part_index, size as u64, part_blake3, encoded.len()));
    }
    finish_tracked_zstd(input, record.compressed, cancel)?;
    if hash.finalize().as_bytes() != record.digest.as_bytes() {
        return Err(invalid(ValidationReason::InvalidDigest));
    }

    stage_file.seek(SeekFrom::Start(0)).map_err(io_error)?;
    for (part_index, raw_size, part_blake3, compressed_len) in parts_meta {
        check_cancelled(cancel)?;
        let mut encoded = vec![0_u8; compressed_len];
        stage_file.read_exact(&mut encoded).map_err(io_error)?;
        emit(PreparedBlobPart {
            part_index,
            raw_size,
            part_blake3,
            compressed: Bytes::from(encoded),
        })?;
    }
    stage_file.set_len(0).map_err(io_error)?;
    Ok(())
}

/// Upload and reconcile all S3 parts outside any PostgreSQL transaction with
/// bounded concurrency, staging compact part metadata in `pg_temp.notarium_restored_parts`.
async fn stage_restored_s3_parts(
    conn: &mut PgConnection,
    gate: &Gate,
    store: &Arc<S3BlobStore>,
    scratch_root: &DataRoot,
    archive: &Arc<VerifiedArchive>,
    cancellation: &Cancellation,
) -> Result<(), PortError> {
    cancellable(cancellation, async {
        sqlx::raw_sql(
            "CREATE TEMP TABLE IF NOT EXISTS notarium_restored_parts (
                 space_id TEXT NOT NULL,
                 content_blake3 BYTEA NOT NULL,
                 publication_id TEXT NOT NULL,
                 part_count INTEGER NOT NULL,
                 blob_raw_size BIGINT NOT NULL,
                 part_index INTEGER NOT NULL,
                 part_raw_size BIGINT NOT NULL,
                 part_compressed_size BIGINT NOT NULL,
                 part_blake3 BYTEA NOT NULL,
                 physical_key TEXT NOT NULL,
                 observed_version_id TEXT,
                 PRIMARY KEY (space_id, publication_id, part_index)
             );
             TRUNCATE pg_temp.notarium_restored_parts;",
        )
        .execute(&mut *conn)
        .await
        .map_err(pg_error)
    })
    .await?;

    let (tx, mut rx) = mpsc::channel::<StagedPartUpload>(CLOUD_RESTORE_PART_CHANNEL_CAPACITY);
    let producer = read_source(cancellation, {
        let archive = Arc::clone(archive);
        let namespace_owner = gate.namespace_owner.clone();
        let archive_digest = gate.archive;
        let scratch_root = scratch_root.clone();
        let cancel = cancellation.clone();
        move || {
            let result = (|| -> Result<(), PortError> {
                let (records, mut index) = archive.restore_index()?;
                let mut compressor = zstd::bulk::Compressor::new(3).map_err(io_error)?;
                let mut zstd_dctx = zstd::stream::raw::Decoder::new().map_err(io_error)?;
                let mut zstd_out = vec![0_u8; 64 * 1024];
                let mut buffer = Vec::new();
                // Keep `fs::File` before `ScratchDirectory` so the file handle
                // closes before directory cleanup on Drop (required on Windows).
                let mut multipart_stage: Option<(fs::File, ScratchDirectory)> = None;
                for _ in 0..records {
                    check_cancelled(&cancel)?;
                    let record = CasRecord::read(&mut index)?;
                    check_cas_record_bounds(&record)?;
                    let mut identity = blake3::Hasher::new();
                    identity.update(b"notarium-restored-publication-v1\0");
                    identity.update(&namespace_owner);
                    identity.update(archive_digest.as_bytes());
                    identity.update(record.space.as_str().as_bytes());
                    identity.update(record.digest.as_bytes());
                    let pub_hash = identity.finalize();
                    let publication_id = format!(
                        "pub_{:032x}",
                        u128::from_be_bytes(pub_hash.as_bytes()[..16].try_into().unwrap())
                    );
                    let count = record.raw.div_ceil(S3_MAX_RAW_CHUNK_BYTES as u64).max(1);
                    let part_count = i32::try_from(count)
                        .map_err(|_| invalid(ValidationReason::BudgetExceeded))?;
                    if part_count == 1
                        && record.compressed
                            <= zstd::zstd_safe::compress_bound(S3_MAX_RAW_CHUNK_BYTES) as u64
                    {
                        // Single-part blob: verify the archived Zstd frame directly
                        // in memory with the reusable decoder (single BLAKE3 pass,
                        // zero re-compression) and upload the verified frame as-is.
                        let mut raw_compressed = vec![0_u8; record.compressed as usize];
                        archive
                            .blob(&record)?
                            .read_exact(&mut raw_compressed)
                            .map_err(io_error)?;
                        crate::fsck::verify_frame_slice(
                            &mut zstd_dctx,
                            &mut zstd_out,
                            &raw_compressed,
                            &record,
                            &cancel,
                        )?;
                        let part = PreparedBlobPart {
                            part_index: 0,
                            raw_size: record.raw,
                            part_blake3: record.digest,
                            compressed: Bytes::from(raw_compressed),
                        };
                        tx.blocking_send(StagedPartUpload {
                            space_id: record.space.as_str().to_owned(),
                            content_blake3: *record.digest.as_bytes(),
                            publication_id,
                            part_count: 1,
                            blob_raw_size: record.raw as i64,
                            part,
                        })
                        .map_err(|_| {
                            codec::cancelled_not_committed(
                                "cloud_restore_cas_parts",
                                "S3 restore consumer closed",
                            )
                        })?;
                        continue;
                    }
                    let (stage_file, _) = match &mut multipart_stage {
                        Some(stage) => stage,
                        None => {
                            fs::create_dir_all(scratch_root.root()).map_err(io_error)?;
                            let root_dir =
                                Dir::open_ambient_dir(scratch_root.root(), ambient_authority())
                                    .map_err(io_error)?;
                            let staging = child_dir(&root_dir, "staging", false)?;
                            let restore_dir = child_dir(&staging, "restore", true)?;
                            ScratchDirectory::reap(&restore_dir, &cancel, Duration::ZERO)?;
                            let restore_path = scratch_root.root().join("staging/restore");
                            let dir = ScratchDirectory::create_in(&restore_dir, &restore_path)?;
                            let file = dir.open_new_rw("multipart.parts")?;
                            multipart_stage.insert((file, dir))
                        }
                    };
                    stage_verified_multipart_blob(
                        archive.blob(&record)?,
                        &record,
                        stage_file,
                        &mut compressor,
                        &mut buffer,
                        &cancel,
                        |part| {
                            tx.blocking_send(StagedPartUpload {
                                space_id: record.space.as_str().to_owned(),
                                content_blake3: *record.digest.as_bytes(),
                                publication_id: publication_id.clone(),
                                part_count,
                                blob_raw_size: record.raw as i64,
                                part,
                            })
                            .map_err(|_| {
                                codec::cancelled_not_committed(
                                    "cloud_restore_cas_parts",
                                    "S3 restore consumer closed",
                                )
                            })
                        },
                    )?;
                }
                Ok(())
            })();
            finish_range_read(archive.source(), &cancel, result)
        }
    });

    let upload_and_stage = async {
        let mut inflight: JoinSet<Result<StagedPartRow, PortError>> = JoinSet::new();
        let mut batch = Vec::with_capacity(PART_FLUSH_BATCH);
        let mut closed = false;
        loop {
            check_cancelled(cancellation)?;
            while !closed && inflight.len() < CLOUD_RESTORE_S3_CONCURRENCY {
                match rx.try_recv() {
                    Ok(item) => {
                        let s3 = Arc::clone(store);
                        inflight.spawn(async move { upload_staged_part(s3, item).await });
                    }
                    Err(mpsc::error::TryRecvError::Empty) => break,
                    Err(mpsc::error::TryRecvError::Disconnected) => {
                        closed = true;
                        break;
                    }
                }
            }
            if inflight.is_empty() {
                if closed {
                    break;
                }
                match tokio::select! {
                    biased;
                    () = cancellation.cancelled() => return Err(restore_cancelled()),
                    next = rx.recv() => next,
                } {
                    Some(item) => {
                        let s3 = Arc::clone(store);
                        inflight.spawn(async move { upload_staged_part(s3, item).await });
                    }
                    None => break,
                }
                continue;
            }
            let finished = if closed || inflight.len() >= CLOUD_RESTORE_S3_CONCURRENCY {
                tokio::select! {
                    biased;
                    () = cancellation.cancelled() => return Err(restore_cancelled()),
                    done = inflight.join_next() => done,
                }
            } else {
                tokio::select! {
                    biased;
                    () = cancellation.cancelled() => return Err(restore_cancelled()),
                    done = inflight.join_next() => done,
                    next = rx.recv() => {
                        match next {
                            Some(item) => {
                                let s3 = Arc::clone(store);
                                inflight.spawn(async move { upload_staged_part(s3, item).await });
                            }
                            None => closed = true,
                        }
                        continue;
                    }
                }
            };
            let Some(joined) = finished else { continue };
            let row = joined.map_err(|err| {
                codec::internal_not_committed("cloud_restore_s3_join", err.to_string())
            })??;
            batch.push(row);
            if batch.len() >= PART_FLUSH_BATCH {
                cancellable(cancellation, flush_staged_parts(conn, &mut batch)).await?;
            }
        }
        cancellable(cancellation, flush_staged_parts(conn, &mut batch)).await?;
        Ok::<_, PortError>(())
    };

    tokio::try_join!(producer, upload_and_stage)?;
    Ok(())
}

async fn upload_staged_part(
    store: Arc<S3BlobStore>,
    item: StagedPartUpload,
) -> Result<StagedPartRow, PortError> {
    let key = format!(
        "{}{}",
        store.application_prefix(),
        crate::backup_format::cas_s3_part_suffix(
            &item.space_id,
            &item.publication_id,
            item.part.part_index,
        )
    );
    let observed = store
        .put_part_if_absent_or_reconcile(&key, &item.part)
        .await?;
    Ok(StagedPartRow {
        space_id: item.space_id,
        content_blake3: item.content_blake3.to_vec(),
        publication_id: item.publication_id,
        part_count: item.part_count,
        blob_raw_size: item.blob_raw_size,
        part_index: item.part.part_index as i32,
        part_raw_size: item.part.raw_size as i64,
        part_compressed_size: item.part.compressed.len() as i64,
        part_blake3: item.part.part_blake3.as_bytes().to_vec(),
        physical_key: key,
        observed_version_id: observed,
    })
}

async fn restore_canonical_rows(
    conn: &mut PgConnection,
    gate: &Gate,
    store: &Arc<S3BlobStore>,
    scratch_root: &DataRoot,
    ctx: &MaintenanceContext,
    archive: &Arc<VerifiedArchive>,
    options: &BackupOptions,
) -> Result<(), PortError> {
    let cancellation = &ctx.budget.cancellation;
    // Upload and reconcile all S3 parts before opening the canonical PostgreSQL
    // transaction so no PG transaction is ever held open across S3 network I/O.
    stage_restored_s3_parts(conn, gate, store, scratch_root, archive, cancellation).await?;
    cancellable(
        cancellation,
        notarium_canonical::schema::bootstrap_postgres_schema(
            conn,
            CLOUD_CANONICAL_SCHEMA,
            &gate.installation,
        ),
    )
    .await?;
    // The initial gate can admit an uninitialized store. Both schemas must
    // now pass the same check as the ordinary openers before importing rows.
    let (_, _, complete): (bool, bool, bool) = cancellable(cancellation, async {
        sqlx::query_as(include_str!("../../../../sql/restore_catalog.sql"))
            .fetch_one(&mut *conn)
            .await
            .map_err(pg_error)
    })
    .await?;
    if !complete {
        return Err(invalid(ValidationReason::InvalidState));
    }
    let mut tx = cancellable(cancellation, async { conn.begin().await.map_err(pg_error) }).await?;
    cancellable(cancellation, async {
        sqlx::raw_sql("SET LOCAL search_path TO v1_canonical,pg_catalog; DELETE FROM schema_meta")
            .execute(&mut *tx)
            .await
            .map_err(pg_error)
    })
    .await?;
    // Operational and source-generation tables excluded from Cloud restore
    // materialization; restored S3 blob_publications/blob_parts are built
    // directly from `pg_temp.notarium_restored_parts` below.
    const CLOUD_RESTORE_SKIP_TABLES: &[&str] = &[
        "archive_artifacts",
        "archive_export_cuts",
        "archive_export_shadows",
        "archive_uploads",
        "archive_import_sources",
        "account_catalog_receipts",
        "backup_holds",
        "blob_gc_retries",
        "blob_retirements",
        "blob_retirement_targets",
        "blob_publications",
        "blob_parts",
        "pending_purges",
    ];
    let imported = import_postgres_spool(
        authenticated_payload(archive.canonical()?, archive.manifest.canonical),
        archive.manifest.canonical.bytes,
        options.max_pg_row_bytes,
        CLOUD_RESTORE_SKIP_TABLES,
        cancellation.clone(),
        &mut tx,
    )
    .await;
    let witness = finish_range_read(archive.source(), cancellation, imported)?;
    if witness.installation != gate.installation || witness.histories != archive.cuts.histories {
        return Err(invalid(ValidationReason::InvalidDigest));
    }
    cancellable(cancellation, async {
        sqlx::raw_sql("DELETE FROM blob_catalog WHERE ref_count=0;")
            .execute(&mut *tx)
            .await
            .map_err(pg_error)?;
        sqlx::raw_sql(super::RESET_CONTENT_JOBS_SQL)
            .execute(&mut *tx)
            .await
            .map_err(pg_error)?;
        let now = codec::now_unix_ms()?;
        sqlx::query(
            "INSERT INTO blob_publications(
                 space_id, publication_id, content_blake3, owner_epoch, codec, state,
                 manifest_sealed, part_count, raw_size, compressed_size, created_at_ms, updated_at_ms
             )
             SELECT s.space_id, p.publication_id, p.content_blake3, s.active_epoch,
                    's3_chunked_v1', 'active', 1, p.part_count, p.blob_raw_size,
                    SUM(p.part_compressed_size)::BIGINT, $1, $1
             FROM pg_temp.notarium_restored_parts p
             JOIN spaces s ON s.space_id = p.space_id
             GROUP BY s.space_id, s.active_epoch, p.publication_id, p.content_blake3,
                      p.part_count, p.blob_raw_size",
        )
        .bind(now)
        .execute(&mut *tx)
        .await
        .map_err(pg_error)?;
        sqlx::raw_sql(
            "INSERT INTO blob_parts(
                 space_id, publication_id, part_index, raw_size, compressed_size,
                 part_blake3, physical_key, observed_version_id, upload_confirmed
             )
             SELECT space_id, publication_id, part_index, part_raw_size, part_compressed_size,
                    part_blake3, physical_key, observed_version_id, 1
             FROM pg_temp.notarium_restored_parts;
             UPDATE blob_catalog c
             SET current_publication_id = p.publication_id,
                 compressed_size = p.compressed_size,
                 quarantined_at_ms = NULL
             FROM blob_publications p
             WHERE c.space_id = p.space_id
               AND c.content_blake3 = p.content_blake3
               AND c.ref_count > 0;
             UPDATE blob_references r
             SET publication_id = p.publication_id
             FROM blob_publications p
             WHERE r.space_id = p.space_id
               AND r.content_blake3 = p.content_blake3;",
        )
        .execute(&mut *tx)
        .await
        .map_err(pg_error)?;
        let missing: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM blob_references r
              LEFT JOIN blob_publications p ON p.space_id=r.space_id AND p.publication_id=r.publication_id
              WHERE p.publication_id IS NULL OR p.content_blake3<>r.content_blake3)",
        )
        .fetch_one(&mut *tx)
        .await
        .map_err(pg_error)?;
        if missing {
            return Err(invalid(ValidationReason::InvalidDigest));
        }
        sqlx::raw_sql(
            "DROP TABLE IF EXISTS pg_temp.notarium_restored_parts;
             UPDATE notarium_restore.readiness SET canonical_loaded=true WHERE singleton=1;",
        )
        .execute(&mut *tx)
        .await
        .map_err(pg_error)?;
        tx.commit().await.map_err(pg_error)
    })
    .await
}

fn recovery_backup_budgets(
    options: &BackupOptions,
    remaining: Duration,
) -> (notarium_core::ports::BackupBudget, BackupConfig) {
    let mut canonical = notarium_canonical::config::default_postgres_backup_budget();
    let canonical_deadline = canonical.deadline.max(remaining);
    canonical.deadline = canonical_deadline;
    canonical.max_spool_bytes = canonical.max_spool_bytes.max(options.max_archive_bytes);
    canonical.retention = notarium_core::ports::BackupRetentionBudget::PostgresSnapshot {
        max_age: canonical_deadline,
    };
    let mut control = BackupConfig::default();
    control.deadline = control.deadline.max(remaining);
    control.max_spool_bytes = control.max_spool_bytes.max(options.max_archive_bytes);
    control.max_snapshot_age = control.max_snapshot_age.max(remaining);
    (canonical, control)
}

#[allow(clippy::too_many_arguments)]
async fn rotate(
    conn: &mut PgConnection,
    control: &ControlStore,
    ctx: &MaintenanceContext,
    target: &CloudRestoreTarget,
    archive: &VerifiedArchive,
    gate: &Gate,
    options: BackupOptions,
    deadline: MaintenanceDeadline,
) -> Result<(), PortError> {
    let (canonical_budget, control_budget) =
        recovery_backup_budgets(&options, deadline.remaining());
    let config = CanonicalConfig {
        installation_id: gate.installation.clone(),
        sql: SqlBackendConfig::postgres_default(target.database.clone(), CLOUD_CANONICAL_SCHEMA),
        blobs: notarium_canonical::BlobBackendConfig::S3(Box::new(target.object_store.clone())),
        writer: WriterConfig::default(),
        snapshot_retention: std::time::Duration::from_secs(300),
        default_backup_budget: canonical_budget,
    };
    let cancellation = &ctx.budget.cancellation;
    deadline.check(cancellation)?;
    // Await runtime bootstrap to completion under `CLOUD_RESTORE_LOCK` with the
    // remaining budget so background shutdown never outlives lock release or the deadline.
    let open_budget = remaining_budget(ctx, deadline);
    let (store, runtime) =
        CanonicalRuntime::open_for_restore(config, &ctx.authority, &open_budget).await?;
    let result = async {
        check_cancelled(cancellation)?;
        let current = cancellable(cancellation, read_histories(conn, None)).await?;
        if !matches_restored(&current, gate, &archive.cuts.epochs, true) {
            if current.histories != archive.cuts.histories || current.epochs != archive.cuts.epochs
            {
                return Err(invalid(ValidationReason::HistoryIncarnationMismatch));
            }
            let rotated = store
                .restore_cursors(ctx_with_remaining(ctx, deadline), gate.histories.clone())
                .await;
            if rotated.is_err() {
                let already_rotated = !cancellation.is_cancelled()
                    && matches!(
                        cancellable(cancellation, read_histories(conn, None)).await,
                        Ok(actual) if matches_restored(&actual, gate, &archive.cuts.epochs, true)
                    );
                if !already_rotated {
                    rotated?;
                }
            }
        }
        let keyring = Keyring::open(
            control.clone(),
            KeyringLocation::External(target.external_keyring.clone()),
            remaining_budget(ctx, deadline),
        )
        .await?;
        let backup = ControlBackup::new(
            control.clone(),
            keyring,
            target.scratch.clone(),
            control_budget,
        )?;
        backup
            .restore_cursors(ctx_with_remaining(ctx, deadline), gate.histories.clone())
            .await?;
        if gate.reopened {
            // Control can commit before the canonical transaction rolls back.
            // Recheck both stores and the exact CAS versions on every resume.
            let live = Box::pin(run_fsck(
                MaintenanceContext {
                    authority: ServiceAuthority::admit(ServicePurpose::Fsck),
                    budget: remaining_budget(ctx, deadline),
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
            let count = cancellable(cancellation, async {
                sqlx::query_scalar("SELECT count(*) FROM v1_canonical.revisions")
                    .fetch_one(&mut *conn)
                    .await
                    .map_err(pg_error)
            })
            .await?;
            verify_revision_count(count, archive.report.revisions)?;
        }
        Ok::<_, PortError>(())
    }
    .await;
    drop(store);
    let shutdown = runtime.shutdown_bounded(Duration::from_millis(500)).await;
    result?;
    shutdown?;
    cancellable(
        cancellation,
        verify_restored(conn, gate, &archive.cuts.epochs, true),
    )
    .await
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
    if !postgres_control_tables_permanent(conn).await? {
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
    if !postgres_migrations_applied(conn).await? {
        return Err(invalid(ValidationReason::InvalidState));
    }
    Ok(())
}

fn pg_error(error: sqlx::Error) -> PortError {
    codec::internal_not_committed("cloud_restore_database", error.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use notarium_core::ids::SpaceId;
    use std::io::Cursor;

    #[tokio::test]
    async fn prefix_owner_retries_transient_responses_without_overwriting_an_owner() {
        use notarium_canonical::blobs::s3::S3RawResponse;
        use notarium_core::{error::RetryAdvice, ports::PortFuture};
        use std::{collections::VecDeque, sync::Mutex};

        #[derive(Debug)]
        struct Replies(Mutex<VecDeque<S3RawResponse>>);

        impl S3Transport for Replies {
            fn send(&self, req: S3RawRequest) -> PortFuture<'_, S3RawResponse> {
                if req.method == Method::PUT {
                    assert_eq!(req.headers, [("if-none-match".into(), "*".into())]);
                    assert_eq!(req.body.as_ref(), &[1; 16]);
                }
                Box::pin(async { Ok(self.0.lock().unwrap().pop_front().unwrap()) })
            }
        }

        let reply = |status, body| S3RawResponse {
            status,
            body: Bytes::from_static(body),
            headers: Default::default(),
        };
        let success = [
            reply(404, b""),
            reply(200, b"<ListBucketResult><Prefix>p/</Prefix><KeyCount>0</KeyCount><IsTruncated>false</IsTruncated></ListBucketResult>"),
            reply(200, b"<VersioningConfiguration><Status>Enabled</Status></VersioningConfiguration>"),
            reply(200, b"<ListVersionsResult><Prefix>p/</Prefix><IsTruncated>false</IsTruncated></ListVersionsResult>"),
            reply(200, b""),
            reply(200, &[1; 16]),
        ];
        let policy = S3BucketModePolicy::RequireEnabled;
        for status in [408, 429, 503] {
            for step in 0..success.len() {
                let mut script = VecDeque::from(success[..step].to_vec());
                script.push_back(reply(status, b""));
                // A failed PUT response may still have installed our marker.
                let retry = if step >= 4 {
                    &success[5..]
                } else {
                    &success[..]
                };
                script.extend(retry.iter().cloned());
                let transport = Replies(Mutex::new(script));
                let attempt = || check_prefix_owner(&transport, policy, "p", &[1; 16], true);
                assert!(
                    matches!(
                        attempt().await,
                        Err(PortError::Unavailable(failure))
                            if matches!(failure.retry(), RetryAdvice::After(_))
                    ),
                    "status {status} at step {step}"
                );
                attempt().await.unwrap();
                assert!(transport.0.lock().unwrap().is_empty());
            }
        }
        for response in [reply(404, b""), reply(200, &[2; 16])] {
            let transport = Replies(Mutex::new([response].into()));
            assert!(matches!(
                check_prefix_owner(&transport, policy, "p", &[1; 16], false).await,
                Err(PortError::Domain(DomainError::ValidationFailed { diagnostic }))
                    if diagnostic.reason == ValidationReason::InvalidAuthority
            ));
        }
    }

    #[test]
    fn multipart_blob_staging_verifies_full_digest_before_emitting_any_part() {
        let root = std::env::temp_dir().join(codec::new_prefixed_hex_id("mp_stage_test_").unwrap());
        fs::create_dir(&root).unwrap();
        let root_dir = Dir::open_ambient_dir(&root, ambient_authority()).unwrap();
        let scratch = ScratchDirectory::create_in(&root_dir, &root).unwrap();
        let mut stage_file = scratch.open_new_rw("multipart.parts").unwrap();
        let mut compressor = zstd::bulk::Compressor::new(3).unwrap();
        let mut buffer = Vec::new();
        let cancel = Cancellation::default();

        // Build a 2-part (>4 MiB) payload so part 0 would otherwise upload before
        // part 1 finishes hashing.
        let total_len = S3_MAX_RAW_CHUNK_BYTES + 1024;
        let payload: Vec<u8> = (0..total_len).map(|i| (i % 251) as u8).collect();
        let compressed = zstd::stream::encode_all(payload.as_slice(), 1).unwrap();
        let expected_digest = ContentDigest::from_bytes(*blake3::hash(&payload).as_bytes());
        let valid_record = CasRecord {
            space: SpaceId::from_bytes([1; 16]),
            digest: expected_digest,
            offset: 0,
            compressed: compressed.len() as u64,
            raw: payload.len() as u64,
        };

        // 1. Happy path: both parts emitted and reconstruct the exact payload.
        let mut emitted = Vec::new();
        stage_verified_multipart_blob(
            Cursor::new(compressed.clone()),
            &valid_record,
            &mut stage_file,
            &mut compressor,
            &mut buffer,
            &cancel,
            |part| {
                emitted.push(part);
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(emitted.len(), 2);
        let mut reconstructed = Vec::with_capacity(total_len);
        for (idx, part) in emitted.iter().enumerate() {
            assert_eq!(part.part_index, idx as u32);
            let raw = zstd::stream::decode_all(part.compressed.as_ref()).unwrap();
            assert_eq!(raw.len() as u64, part.raw_size);
            assert_eq!(
                ContentDigest::from_bytes(*blake3::hash(&raw).as_bytes()),
                part.part_blake3
            );
            reconstructed.extend_from_slice(&raw);
        }
        assert_eq!(reconstructed, payload);

        // 2. Post-verification tampering in part 2 (digest mismatch): ZERO parts emitted.
        let mut tampered_payload = payload.clone();
        tampered_payload[total_len - 1] ^= 0xff;
        let tampered_compressed = zstd::stream::encode_all(tampered_payload.as_slice(), 1).unwrap();
        let tampered_record = CasRecord {
            compressed: tampered_compressed.len() as u64,
            ..valid_record.clone()
        };
        let mut count = 0;
        let err = stage_verified_multipart_blob(
            Cursor::new(tampered_compressed),
            &tampered_record,
            &mut stage_file,
            &mut compressor,
            &mut buffer,
            &cancel,
            |_| {
                count += 1;
                Ok(())
            },
        )
        .unwrap_err();
        assert_eq!(count, 0, "no part may be emitted before full digest check");
        assert_eq!(err, invalid(ValidationReason::InvalidDigest));

        // 3. Corrupt Zstd frame: ZERO parts emitted, classified as InvalidDigest (not Internal).
        let mut corrupt = compressed.clone();
        let tail = corrupt.len() - 4;
        corrupt[tail] ^= 0xff;
        let mut count = 0;
        let err = stage_verified_multipart_blob(
            Cursor::new(corrupt),
            &valid_record,
            &mut stage_file,
            &mut compressor,
            &mut buffer,
            &cancel,
            |_| {
                count += 1;
                Ok(())
            },
        )
        .unwrap_err();
        assert_eq!(count, 0);
        assert_eq!(err, invalid(ValidationReason::InvalidDigest));

        // 4. Genuine source Read I/O error: ZERO parts emitted, stays PortError::Internal.
        struct FailingMidway {
            data: Vec<u8>,
            pos: usize,
            fail_at: usize,
        }
        impl Read for FailingMidway {
            fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
                if self.pos >= self.fail_at {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::ConnectionReset,
                        "reset",
                    ));
                }
                let n = (self.fail_at - self.pos).min(buf.len());
                buf[..n].copy_from_slice(&self.data[self.pos..self.pos + n]);
                self.pos += n;
                Ok(n)
            }
        }
        impl Seek for FailingMidway {
            fn seek(&mut self, pos: SeekFrom) -> std::io::Result<u64> {
                let next = match pos {
                    SeekFrom::Start(p) => p as usize,
                    SeekFrom::End(off) => (self.data.len() as i64 + off) as usize,
                    SeekFrom::Current(off) => (self.pos as i64 + off) as usize,
                };
                self.pos = next;
                Ok(next as u64)
            }
        }
        let mut count = 0;
        let err = stage_verified_multipart_blob(
            FailingMidway {
                fail_at: compressed.len() / 2,
                data: compressed,
                pos: 0,
            },
            &valid_record,
            &mut stage_file,
            &mut compressor,
            &mut buffer,
            &cancel,
            |_| {
                count += 1;
                Ok(())
            },
        )
        .unwrap_err();
        assert_eq!(count, 0);
        assert!(matches!(err, PortError::Internal(_)));

        // 5. Tampered CasRecord sizes exceeding per-blob bounds are rejected
        //    before allocating `parts_meta` or staging any bytes.
        let mut count = 0;
        let huge_record = CasRecord {
            raw: (i32::MAX as u64) * (S3_MAX_RAW_CHUNK_BYTES as u64),
            ..valid_record.clone()
        };
        let err = stage_verified_multipart_blob(
            Cursor::new(Vec::<u8>::new()),
            &huge_record,
            &mut stage_file,
            &mut compressor,
            &mut buffer,
            &cancel,
            |_| {
                count += 1;
                Ok(())
            },
        )
        .unwrap_err();
        assert_eq!(count, 0);
        assert_eq!(err, invalid(ValidationReason::BudgetExceeded));

        let zero_compressed = CasRecord {
            compressed: 0,
            ..valid_record
        };
        let err = stage_verified_multipart_blob(
            Cursor::new(Vec::<u8>::new()),
            &zero_compressed,
            &mut stage_file,
            &mut compressor,
            &mut buffer,
            &cancel,
            |_| {
                count += 1;
                Ok(())
            },
        )
        .unwrap_err();
        assert_eq!(count, 0);
        assert_eq!(err, invalid(ValidationReason::InvalidDigest));

        drop(stage_file);
        drop(scratch);
        drop(root_dir);
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn recovery_backup_budgets_scale_with_archive_limit_and_remaining_deadline() {
        let options = BackupOptions {
            max_archive_bytes: 32 * 1024 * 1024 * 1024,
            ..BackupOptions::default()
        };
        let remaining = Duration::from_secs(900);
        let (canonical, control) = recovery_backup_budgets(&options, remaining);
        assert_eq!(canonical.max_spool_bytes, options.max_archive_bytes);
        assert_eq!(canonical.deadline, remaining);
        assert!(matches!(
            canonical.retention,
            notarium_core::ports::BackupRetentionBudget::PostgresSnapshot { max_age }
                if max_age == remaining
        ));
        assert_eq!(control.max_spool_bytes, options.max_archive_bytes);
        assert_eq!(control.deadline, remaining);
        assert_eq!(control.max_snapshot_age, remaining);

        // Smaller options / zero remaining time still keep valid non-zero minimums.
        let small = BackupOptions {
            max_archive_bytes: 1024,
            ..BackupOptions::default()
        };
        let (canonical_small, control_small) = recovery_backup_budgets(&small, Duration::ZERO);
        assert!(canonical_small.max_spool_bytes >= small.max_archive_bytes);
        assert!(!canonical_small.deadline.is_zero());
        assert!(control_small.max_spool_bytes >= small.max_archive_bytes);
        assert!(!control_small.deadline.is_zero());
        assert!(!control_small.max_snapshot_age.is_zero());
    }
}
