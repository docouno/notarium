//! Schema upgrades run inside the bootstrap transaction. The incoming witness
//! must identify the exact schema this migration understands.
mod chat_refs;
mod compactions;
mod rank_anchors;

use super::{POSTGRES_BASELINE_DDL, SQLITE_BASELINE_DDL, split_sql_statements};
use crate::codec::internal_not_committed;
use crate::schema::manifest::CANONICAL_SCHEMA_VERSION;
use notarium_core::{
    epoch::SUPPORTED_V1_EPOCH,
    error::PortError,
    ids::{ContentDigest, InstallationId},
};
use sqlx::{PgConnection, SqliteConnection};

pub(crate) const V1_HASH: &str = "3992ad6e8c888cc7ed98c9dd45e9463bf3334c5617b9c7c416334bc312398c69";

pub(crate) const V2_HASH: &str = "4375964fa9cf7de29749e52c6387a9f72d1a4538fb9f97240a9fe356061bdbdf";

pub(crate) const V3_HASH: &str = "ca79d3e2db2eed95fb8b0e503340139b3fd166b51340e6676d37ca0411fed4dc";

pub(crate) const V4_HASH: &str = "23fda6322e7820fdb9b60bd67192098e3d472c074f655a9d0edceaa7e3fb66e0";

pub(crate) const V5_HASH: &str = "e32b31f85aeb41b99c19c355bad2f9103eac552a0fe4b9c1ebb149892a7d9774";
pub(crate) const V6_HASH: &str = "f91526e264d8000bf5d72a4efcb4e9701b350636c37da24d2b34bb19f50a8772";
pub(crate) const V7_HASH: &str = "1a3cfcfe1c2d78948310fb1dafb04dba99e243ea821626e2de4d7009c3aa22b9";
pub(crate) const V8_HASH: &str = "085e724d4cf969a85265d36b616fe04bc78a51c3beadf86dee7f1664bee2dcd7";
pub(crate) const V9_HASH: &str = "a906f0cf2dc6d4948cd01b180491c1cbe796160ef88e18a706a96e7f36c8fd84";

pub(crate) fn predecessor(version: i64, hash: &[u8]) -> Option<i64> {
    let hash = hex::encode(hash);
    match (version, hash.as_str()) {
        (1, V1_HASH)
        | (2, V2_HASH)
        | (3, V3_HASH)
        | (4, V4_HASH)
        | (5, V5_HASH)
        | (6, V6_HASH)
        | (7, V7_HASH)
        | (8, V8_HASH)
        | (9, V9_HASH) => Some(version),
        _ => None,
    }
}

const READ_WITNESS: &str = "SELECT CAST(schema_version AS BIGINT), manifest_checksum
    FROM schema_meta
    WHERE singleton_id = 1 AND installation_id = $1 AND epoch_version = $2 AND migration_state = 'ready'";
const WRITE_WITNESS: &str = "UPDATE schema_meta
    SET schema_version = $1, manifest_checksum = $2, updated_at_sec = $3, updated_at_nsec = $4
    WHERE singleton_id = 1";
const MIGRATE_PENDING_INPUTS: [&str; 3] = [
    "ALTER TABLE chat_pending_inputs ADD COLUMN ext_space_tainted INTEGER NOT NULL DEFAULT 0
     CHECK (ext_space_tainted IN (0, 1))",
    "UPDATE chat_pending_inputs SET inline_text = '', payload_blake3 = NULL WHERE status <> 'pending'",
    "UPDATE chat_pending_inputs SET ext_space_tainted = 1 WHERE status = 'pending'
     AND EXISTS (
         SELECT 1 FROM chat_threads t JOIN spaces s ON s.space_id = t.space_id
         WHERE t.space_id = chat_pending_inputs.space_id AND t.thread_id = chat_pending_inputs.thread_id
           AND t.kind <> 'space_group' AND s.space_kind <> 'shared'
     )",
];

const ADD_HOLD_GENERATION: &str =
    "ALTER TABLE backup_holds ADD COLUMN owner_generation TEXT NOT NULL DEFAULT ''";
const MIGRATE_CHAT_HISTORY: [&str; 5] = [
    "ALTER TABLE chat_threads ADD COLUMN active_run_generation TEXT",
    "ALTER TABLE chat_entries ADD COLUMN human_origin INTEGER CHECK (human_origin IN (0, 1))",
    "ALTER TABLE chat_entries ADD COLUMN body_format INTEGER NOT NULL DEFAULT 0 CHECK (body_format IN (0, 1, 2))",
    "ALTER TABLE chat_entries ADD COLUMN provenance_json TEXT",
    "UPDATE chat_entries SET human_origin = CASE WHEN kind = 'human' THEN 1 ELSE 0 END WHERE kind <> 'redacted'",
];

// A legacy snapshot covered an unknown prefix. Keep every delta and require a
// newer lease to establish coverage. A room with only deltas has no snapshot.
const BACKFILL_CHECKPOINTS: &str = "INSERT INTO collab_checkpoints
    (space_id, note_id, snapshot_lease_epoch, snapshot_update_seq, carrier_dirty)
    SELECT s.space_id, s.note_id,
           CASE WHEN s.yrs_snapshot_blob IS NULL THEN 0 ELSE s.lease_epoch END,
           CASE WHEN s.yrs_snapshot_blob IS NULL THEN 0 ELSE 9223372036854775807 END, 1
    FROM collab_sessions s
    WHERE s.yrs_snapshot_blob IS NOT NULL OR EXISTS (
        SELECT 1 FROM collab_update_log u WHERE u.space_id=s.space_id AND u.note_id=s.note_id
    )";

// One earlier PostgreSQL v2 baseline attached the catalog receipt limit to
// job results. The corrected v2 baseline already has the intended constraints.
const NORMALIZE_PG_V2: &str = "DO $migration$
    BEGIN
        IF EXISTS (SELECT 1 FROM pg_constraint
            WHERE conrelid='content_jobs'::regclass AND conname='content_jobs_result_msgpack_check'
              AND contype='c') THEN
            ALTER TABLE content_jobs DROP CONSTRAINT content_jobs_result_msgpack_check;
            ALTER TABLE account_catalog_receipts ADD CONSTRAINT account_catalog_receipts_result_msgpack_check
                CHECK (length(result_msgpack) BETWEEN 1 AND 4096);
        END IF;
    END $migration$";

fn baseline_statement(ddl: &str, prefix: &str) -> Result<String, PortError> {
    split_sql_statements(ddl)
        .into_iter()
        .find(|s| s.starts_with(prefix))
        .ok_or_else(|| internal_not_committed("migration_missing_ddl", prefix))
}

fn create_new_table(ddl: &str, table: &str) -> Result<String, PortError> {
    let prefix = format!("CREATE TABLE IF NOT EXISTS {table} (");
    Ok(baseline_statement(ddl, &prefix)?.replacen("CREATE TABLE IF NOT EXISTS", "CREATE TABLE", 1))
}

const PROJECTION_RANK_DDL: [&str; 7] = [
    "CREATE TABLE IF NOT EXISTS projection_rank_anchors (",
    "CREATE TABLE IF NOT EXISTS projection_rank_anchor_rows (",
    "CREATE INDEX IF NOT EXISTS idx_projection_rank_anchor_target",
    "CREATE INDEX IF NOT EXISTS idx_revisions_projection_rank_key",
    "CREATE INDEX IF NOT EXISTS idx_revisions_projection_rank_target",
    "CREATE INDEX IF NOT EXISTS idx_folder_aliases_projection_seq",
    "CREATE INDEX IF NOT EXISTS idx_note_aliases_projection_seq",
];
const CHECK_RANK_ANCHOR: &str = "SELECT
    (SELECT COUNT(*) FROM projection_rank_anchors) = (SELECT COUNT(*) FROM spaces)
    AND (SELECT COUNT(*) FROM projection_rank_anchor_rows) = (SELECT COUNT(*) FROM view_rank_overlays)
    AND NOT EXISTS (
        SELECT 1 FROM projection_rank_anchor_rows r JOIN projection_rank_anchors a USING (space_id)
        WHERE r.updated_seq > a.anchor_seq
    )";

async fn upgrade_sqlite_catalog(conn: &mut SqliteConnection) -> Result<(), PortError> {
    let create = create_new_table(SQLITE_BASELINE_DDL, "blob_catalog")?;
    let zero_ref = baseline_statement(
        SQLITE_BASELINE_DDL,
        "CREATE INDEX IF NOT EXISTS idx_blob_catalog_zero_ref",
    )?;
    // No foreign key targets blob_catalog. Keep its logical key and every
    // publication, count and lifecycle field while rebuilding the primary tree.
    for sql in [
        "ALTER TABLE blob_catalog RENAME TO blob_catalog_v3", &create,
        "INSERT INTO blob_catalog(space_id, content_blake3, raw_size, compressed_size, ref_count,
            current_publication_id, admission_state, blob_state, touched_at_ms)
         SELECT space_id, content_blake3, raw_size, compressed_size, ref_count,
            current_publication_id, admission_state, blob_state, touched_at_ms FROM blob_catalog_v3",
        "DROP TABLE blob_catalog_v3", &zero_ref,
    ] {
        sqlx::query(sqlx::AssertSqlSafe(sql))
            .execute(&mut *conn).await
            .map_err(|e| internal_not_committed("migration_v4_blob_catalog", e.to_string()))?;
    }
    Ok(())
}

async fn upgrade_owners_v5(conn: &mut crate::sql_exec::BackendConn<'_>) -> Result<(), PortError> {
    use crate::sql_exec::BackendConn;
    let fail = |e: sqlx::Error| internal_not_committed("migration_v5_ownership", e.to_string());
    match conn {
        BackendConn::Sqlite(c) => {
            let create = create_new_table(SQLITE_BASELINE_DDL, "payload_owners")?;
            let job = baseline_statement(
                SQLITE_BASELINE_DDL,
                "CREATE INDEX IF NOT EXISTS idx_payload_owners_job",
            )?;
            let odd = baseline_statement(
                SQLITE_BASELINE_DDL,
                "CREATE INDEX IF NOT EXISTS idx_receipt_exception_pointer",
            )?;
            for statement in [
                "ALTER TABLE payload_owners RENAME TO payload_owners_v4",
                &create,
                "INSERT INTO payload_owners(space_id,payload_kind,payload_id,note_id)
                 SELECT space_id,payload_kind,payload_id,note_id FROM payload_owners_v4",
                "DROP TABLE payload_owners_v4",
                &job,
                &odd,
            ] {
                sqlx::query(sqlx::AssertSqlSafe(statement))
                    .execute(&mut **c)
                    .await
                    .map_err(fail)?;
            }
        }
        BackendConn::Postgres(c) => {
            sqlx::query(
                "ALTER TABLE payload_owners DROP CONSTRAINT payload_owners_pkey,
                         ADD PRIMARY KEY (space_id, note_id, payload_kind, payload_id)",
            )
            .execute(&mut **c)
            .await
            .map_err(fail)?;
            let odd = baseline_statement(
                POSTGRES_BASELINE_DDL,
                "CREATE INDEX IF NOT EXISTS idx_receipt_exception_pointer",
            )?;
            sqlx::query(sqlx::AssertSqlSafe(odd))
                .execute(&mut **c)
                .await
                .map_err(fail)?;
            let job = baseline_statement(
                POSTGRES_BASELINE_DDL,
                "CREATE INDEX IF NOT EXISTS idx_payload_owners_job",
            )?;
            sqlx::query(sqlx::AssertSqlSafe(job))
                .execute(&mut **c)
                .await
                .map_err(fail)?;
        }
    }
    Ok(())
}

const PG_UPGRADE_CHAT_INLINE_LIMIT_V10: &str = "DO $migration$
    DECLARE
        cname TEXT;
    BEGIN
        FOR cname IN
            SELECT conname FROM pg_constraint
            WHERE conrelid = 'chat_entries'::regclass AND contype = 'c'
              AND (conname = 'chat_entries_body_check' OR pg_get_constraintdef(oid) LIKE '%inline_text IS NOT NULL%')
        LOOP
            EXECUTE format('ALTER TABLE chat_entries DROP CONSTRAINT %I', cname);
        END LOOP;
        ALTER TABLE chat_entries ADD CONSTRAINT chat_entries_body_check CHECK (
            (kind = 'redacted' AND inline_text IS NULL AND payload_blake3 IS NULL AND redacted_at_seq IS NOT NULL)
            OR (
                kind <> 'redacted'
                AND redacted_at_seq IS NULL
                AND (
                    (inline_text IS NOT NULL AND octet_length(inline_text) <= 32768 AND payload_blake3 IS NULL)
                    OR (inline_text IS NULL AND payload_blake3 IS NOT NULL)
                )
            )
        );
        FOR cname IN
            SELECT conname FROM pg_constraint
            WHERE conrelid = 'chat_pending_inputs'::regclass AND contype = 'c'
              AND (conname = 'chat_pending_inputs_body_check' OR pg_get_constraintdef(oid) LIKE '%inline_text IS NOT NULL%')
        LOOP
            EXECUTE format('ALTER TABLE chat_pending_inputs DROP CONSTRAINT %I', cname);
        END LOOP;
        ALTER TABLE chat_pending_inputs ADD CONSTRAINT chat_pending_inputs_body_check CHECK (
            (inline_text IS NOT NULL AND octet_length(inline_text) <= 32768 AND payload_blake3 IS NULL)
            OR (inline_text IS NULL AND payload_blake3 IS NOT NULL)
        );
        FOR cname IN
            SELECT conname FROM pg_constraint
            WHERE conrelid = 'spaces'::regclass AND contype = 'c'
              AND pg_get_constraintdef(oid) LIKE '%space_kind%'
        LOOP
            EXECUTE format('ALTER TABLE spaces DROP CONSTRAINT %I', cname);
        END LOOP;
        ALTER TABLE spaces ADD CONSTRAINT spaces_space_kind_check
            CHECK (space_kind IN ('personal', 'shared', 'instance'));
        CREATE UNIQUE INDEX IF NOT EXISTS uq_spaces_active_instance
            ON spaces (space_kind)
            WHERE space_kind = 'instance' AND lifecycle_state = 'active';
        DROP TABLE IF EXISTS ability_packages;
        ALTER TABLE note_heads DROP COLUMN IF EXISTS ability_id;
        DELETE FROM change_log WHERE entity_type = 'ability';
        DELETE FROM revisions WHERE entity_type = 'ability';
        FOR cname IN
            SELECT conname FROM pg_constraint
            WHERE conrelid = 'revisions'::regclass AND contype = 'c'
              AND pg_get_constraintdef(oid) LIKE '%entity_type%'
        LOOP
            EXECUTE format('ALTER TABLE revisions DROP CONSTRAINT %I', cname);
        END LOOP;
        ALTER TABLE revisions ADD CONSTRAINT revisions_entity_type_check
            CHECK (entity_type IN ('note', 'folder', 'thread', 'rank', 'agent_run'));
        FOR cname IN
            SELECT conname FROM pg_constraint
            WHERE conrelid = 'change_log'::regclass AND contype = 'c'
              AND pg_get_constraintdef(oid) LIKE '%entity_type%'
        LOOP
            EXECUTE format('ALTER TABLE change_log DROP CONSTRAINT %I', cname);
        END LOOP;
        ALTER TABLE change_log ADD CONSTRAINT change_log_entity_type_check
            CHECK (entity_type IN ('note', 'folder', 'thread', 'job'));
        FOR cname IN
            SELECT conname FROM pg_constraint
            WHERE conrelid = 'blob_references'::regclass AND contype = 'c'
              AND pg_get_constraintdef(oid) LIKE '%owner_kind%'
        LOOP
            EXECUTE format('ALTER TABLE blob_references DROP CONSTRAINT %I', cname);
        END LOOP;
        ALTER TABLE blob_references ADD CONSTRAINT blob_references_owner_kind_check
            CHECK (owner_kind IN ('note_revision', 'chat_entry', 'chat_pending_input', 'collab_snapshot', 'staged_chat'));
    END $migration$";

async fn retire_legacy_staged_chat_refs(
    conn: &mut crate::sql_exec::BackendConn<'_>,
) -> Result<(), PortError> {
    use crate::blobs::{RetirementReason, initiate_digest_retirement_tx};
    use crate::sql_exec::BackendConn;
    use notarium_core::{
        ids::{HistoryIncarnation, LeaseEpoch, SpaceId},
        model::HistoryScope,
    };

    let fail = |e: sqlx::Error| internal_not_committed("migration_v10_staged_chat", e.to_string());
    let exec = async |tx: &mut BackendConn<'_>, sql: &'static str| -> Result<(), PortError> {
        match tx {
            BackendConn::Sqlite(c) => sqlx::query(sql).execute(&mut **c).await.map(|_| ()),
            BackendConn::Postgres(c) => sqlx::query(sql).execute(&mut **c).await.map(|_| ()),
        }
        .map_err(fail)
    };

    for sql in [
        "CREATE TEMP TABLE migrating_staged_digests AS
         SELECT DISTINCT space_id, content_blake3
         FROM blob_references
         WHERE owner_kind IN ('staged_chat', 'ability_resource')",
        "CREATE UNIQUE INDEX migrating_staged_digest_key
         ON migrating_staged_digests (space_id, content_blake3)",
        "DELETE FROM blob_references WHERE owner_kind IN ('staged_chat', 'ability_resource')",
        "UPDATE blob_catalog
         SET ref_count = (
             SELECT COUNT(*) FROM blob_references b
             WHERE b.space_id = blob_catalog.space_id
               AND b.content_blake3 = blob_catalog.content_blake3
         )
         WHERE (space_id, content_blake3) IN (
             SELECT space_id, content_blake3 FROM migrating_staged_digests
         )",
    ] {
        exec(conn, sql).await?;
    }

    const PAGE: &str = "SELECT d.space_id, d.content_blake3, s.history_incarnation, s.active_epoch
        FROM migrating_staged_digests d
        JOIN spaces s ON s.space_id = d.space_id
        JOIN blob_catalog b ON b.space_id = d.space_id AND b.content_blake3 = d.content_blake3
        WHERE b.ref_count = 0 AND b.blob_state = 'active' AND (d.space_id, d.content_blake3) > ($1, $2)
        ORDER BY d.space_id, d.content_blake3 LIMIT 128";
    let mut after = (String::new(), Vec::<u8>::new());
    loop {
        let rows: Vec<(String, Vec<u8>, Vec<u8>, i64)> = match conn {
            BackendConn::Sqlite(c) => {
                sqlx::query_as(PAGE)
                    .bind(&after.0)
                    .bind(&after.1)
                    .fetch_all(&mut **c)
                    .await
            }
            BackendConn::Postgres(c) => {
                sqlx::query_as(PAGE)
                    .bind(&after.0)
                    .bind(&after.1)
                    .fetch_all(&mut **c)
                    .await
            }
        }
        .map_err(fail)?;
        if rows.is_empty() {
            break;
        }
        for (space, bytes, incarnation, epoch) in rows {
            let scope = HistoryScope {
                space_id: SpaceId::parse(&space)?,
                incarnation: HistoryIncarnation::from_bytes(incarnation.try_into().map_err(
                    |_| {
                        internal_not_committed(
                            "migrate_staged_history",
                            "invalid history incarnation",
                        )
                    },
                )?),
            };
            let digest = ContentDigest::from_bytes(bytes.as_slice().try_into().map_err(|_| {
                internal_not_committed("migrate_staged_digest", "invalid content digest")
            })?);
            let epoch = LeaseEpoch::new(u64::try_from(epoch).map_err(|_| {
                internal_not_committed("migrate_staged_epoch", "negative active epoch")
            })?)?;
            let _ = initiate_digest_retirement_tx(
                conn,
                &scope,
                epoch,
                digest,
                RetirementReason::Gc,
                None,
                None,
            )
            .await?;
            after = (space, bytes);
        }
    }
    exec(conn, "DROP TABLE migrating_staged_digests").await
}

async fn upgrade_chat_inline_limit_v10(
    conn: &mut crate::sql_exec::BackendConn<'_>,
) -> Result<(), PortError> {
    use crate::sql_exec::BackendConn;
    retire_legacy_staged_chat_refs(conn).await?;
    let fail =
        |e: sqlx::Error| internal_not_committed("migration_v10_chat_inline_limit", e.to_string());
    match conn {
        BackendConn::Sqlite(c) => {
            let create_spaces = create_new_table(SQLITE_BASELINE_DDL, "spaces")?;
            let create_entries = create_new_table(SQLITE_BASELINE_DDL, "chat_entries")?;
            let create_pending = create_new_table(SQLITE_BASELINE_DDL, "chat_pending_inputs")?;
            for statement in [
                "DROP TABLE IF EXISTS ability_packages",
                "DELETE FROM change_log WHERE entity_type = 'ability'",
                "DELETE FROM revisions WHERE entity_type = 'ability'",
                "ALTER TABLE spaces RENAME TO spaces_v9",
                &create_spaces,
                "INSERT INTO spaces(
                    space_id, history_incarnation, root_folder_id, slug, slug_fold,
                    space_kind, owner_id, lifecycle_state, active_epoch, last_seq,
                    settings_json, created_at_sec, created_at_nsec
                 )
                 SELECT space_id, history_incarnation, root_folder_id, slug, slug_fold,
                    space_kind, owner_id, lifecycle_state, active_epoch, last_seq,
                    settings_json, created_at_sec, created_at_nsec
                 FROM spaces_v9",
                "DROP TABLE spaces_v9",
                "ALTER TABLE chat_entries RENAME TO chat_entries_v9",
                &create_entries,
                "INSERT INTO chat_entries(
                    space_id, thread_id, entry_seq, parent_seq, revision_id, kind, tool_call_id,
                    author_id, agent_run_id, inline_text, payload_blake3, referenced_notes_json,
                    ext_space_tainted, is_chain_node, branch_depth, anc_16_seq, anc_256_seq,
                    created_space_seq, redacted_at_seq, checkpoint_stale, human_origin,
                    body_format, provenance_json
                 )
                 SELECT space_id, thread_id, entry_seq, parent_seq, revision_id, kind, tool_call_id,
                    author_id, agent_run_id, inline_text, payload_blake3, referenced_notes_json,
                    ext_space_tainted, is_chain_node, branch_depth, anc_16_seq, anc_256_seq,
                    created_space_seq, redacted_at_seq, checkpoint_stale, human_origin,
                    body_format, provenance_json
                 FROM chat_entries_v9",
                "DROP TABLE chat_entries_v9",
                "ALTER TABLE chat_pending_inputs RENAME TO chat_pending_inputs_v9",
                &create_pending,
                "INSERT INTO chat_pending_inputs(
                    space_id, thread_id, input_id, ordinal, author_id, inline_text, payload_blake3,
                    queued_base_leaf_seq, in_flight_run_id, mentions_agent, status, enqueued_seq,
                    consumed_entry_seq, ext_space_tainted
                 )
                 SELECT space_id, thread_id, input_id, ordinal, author_id, inline_text, payload_blake3,
                    queued_base_leaf_seq, in_flight_run_id, mentions_agent, status, enqueued_seq,
                    consumed_entry_seq, ext_space_tainted
                 FROM chat_pending_inputs_v9",
                "DROP TABLE chat_pending_inputs_v9",
            ] {
                sqlx::query(sqlx::AssertSqlSafe(statement))
                    .execute(&mut **c)
                    .await
                    .map_err(fail)?;
            }
            let has_ability_col: Option<i64> = sqlx::query_scalar(
                "SELECT 1 FROM pragma_table_info('note_heads') WHERE name = 'ability_id' LIMIT 1",
            )
            .fetch_optional(&mut **c)
            .await
            .map_err(fail)?;
            if has_ability_col.is_some() {
                sqlx::query("ALTER TABLE note_heads DROP COLUMN ability_id")
                    .execute(&mut **c)
                    .await
                    .map_err(fail)?;
            }
            for prefix in [
                "CREATE UNIQUE INDEX IF NOT EXISTS uq_spaces_slug_fold",
                "CREATE INDEX IF NOT EXISTS idx_spaces_personal_owner",
                "CREATE UNIQUE INDEX IF NOT EXISTS uq_spaces_active_instance",
                "CREATE INDEX IF NOT EXISTS idx_chat_entries_parent",
                "CREATE INDEX IF NOT EXISTS idx_chat_entries_compaction",
                "CREATE INDEX IF NOT EXISTS idx_chat_entries_tainted",
                "CREATE INDEX IF NOT EXISTS idx_chat_entries_projection",
                "CREATE INDEX IF NOT EXISTS idx_chat_entries_created_change",
                "CREATE INDEX IF NOT EXISTS idx_chat_entries_redacted_change",
                "CREATE UNIQUE INDEX IF NOT EXISTS uq_chat_pending_inputs_ordinal",
                "CREATE INDEX IF NOT EXISTS idx_chat_pending_inputs_active",
                "CREATE INDEX IF NOT EXISTS idx_chat_pending_inputs_consumed",
            ] {
                let sql = baseline_statement(SQLITE_BASELINE_DDL, prefix)?;
                sqlx::query(sqlx::AssertSqlSafe(sql))
                    .execute(&mut **c)
                    .await
                    .map_err(fail)?;
            }
        }
        BackendConn::Postgres(c) => {
            sqlx::raw_sql(PG_UPGRADE_CHAT_INLINE_LIMIT_V10)
                .execute(&mut **c)
                .await
                .map_err(fail)?;
        }
    }

    // Fail closed before stamping schema version 10 if any reachable blob exceeds
    // the 64 MiB decode ceiling so operators can export or purge oversized carriers
    // on the predecessor version instead of silently losing read access after upgrade.
    let oversized_exists: Option<i64> = match conn {
        BackendConn::Sqlite(c) => sqlx::query_scalar(
            "SELECT 1 FROM blob_catalog WHERE ref_count > 0 AND raw_size > ? LIMIT 1",
        )
        .bind(crate::blobs::MAX_BLOB_DECODE_BYTES as i64)
        .fetch_optional(&mut **c)
        .await
        .map_err(fail)?,
        BackendConn::Postgres(c) => sqlx::query_scalar(
            "SELECT 1::BIGINT FROM blob_catalog WHERE ref_count > 0 AND raw_size > $1 LIMIT 1",
        )
        .bind(crate::blobs::MAX_BLOB_DECODE_BYTES as i64)
        .fetch_optional(&mut **c)
        .await
        .map_err(fail)?,
    };
    if oversized_exists.is_some() {
        return Err(internal_not_committed(
            "migration_v10_blob_exceeds_64mib",
            "reachable blob exceeds 64 MiB decode cap; export or purge oversized carriers before upgrading",
        ));
    }
    Ok(())
}

macro_rules! upgrade {
    ($name:ident, $connection:ty, $variant:ident, $ddl:ident, $pg_v2:expr $(, $catalog:ident)?) => {
        pub(super) async fn $name(
            conn: &mut $connection,
            installation: &InstallationId,
            checksum: ContentDigest,
        ) -> Result<(), PortError> {
            let previous: Option<(i64, Vec<u8>)> = sqlx::query_as(READ_WITNESS)
                .bind(installation.as_str())
                .bind(SUPPORTED_V1_EPOCH as i32)
                .fetch_optional(&mut *conn)
                .await
                .map_err(|e| internal_not_committed("migration_read_witness", e.to_string()))?;
            let Some((version, hash)) = previous else {
                return Ok(());
            };
            let Some(version) = predecessor(version, &hash) else {
                return Ok(());
            };
            if version == 1 {
                sqlx::query(sqlx::AssertSqlSafe(create_new_table(
                    $ddl,
                    "account_catalog_receipts",
                )?))
                .execute(&mut *conn)
                .await
                .map_err(|e| internal_not_committed("migration_add_table", e.to_string()))?;
                for sql in MIGRATE_PENDING_INPUTS {
                    sqlx::query(sql).execute(&mut *conn).await.map_err(|e| {
                        internal_not_committed("migration_pending_input_provenance", e.to_string())
                    })?;
                }
            } else if version == 2 && let Some(sql) = $pg_v2 {
                sqlx::query(sql).execute(&mut *conn).await.map_err(|e| {
                    internal_not_committed("migration_v2_receipt_constraint", e.to_string())
                })?;
            }
            if version < 3 {
                sqlx::query(sqlx::AssertSqlSafe(create_new_table(
                    $ddl,
                    "collab_checkpoints",
                )?))
                .execute(&mut *conn)
                .await
                .map_err(|e| internal_not_committed("migration_add_table", e.to_string()))?;
                for sql in [ADD_HOLD_GENERATION, BACKFILL_CHECKPOINTS] {
                    sqlx::query(sql).execute(&mut *conn).await.map_err(|e| {
                        internal_not_committed("migration_v3_runtime_state", e.to_string())
                    })?;
                }
            }
            if version < 4 {
                $($catalog(&mut *conn).await?;)?
                sqlx::query("DROP INDEX IF EXISTS idx_blob_references_non_note_owner")
                    .execute(&mut *conn).await
                    .map_err(|e| internal_not_committed("migration_v4_drop_index", e.to_string()))?;
                for prefix in [
                    "CREATE INDEX IF NOT EXISTS idx_blob_references_owner",
                    "CREATE INDEX IF NOT EXISTS idx_blob_references_digest",
                ] {
                    let sql = baseline_statement($ddl, prefix)?;
                    sqlx::query(sqlx::AssertSqlSafe(sql)).execute(&mut *conn).await
                        .map_err(|e| internal_not_committed("migration_v4_reference_index", e.to_string()))?;
                }
                compactions::scrub(&mut crate::sql_exec::BackendConn::$variant(conn)).await?;
            }
            if version < 5 {
                upgrade_owners_v5(&mut crate::sql_exec::BackendConn::$variant(conn)).await?;
            }
            if version < 6 {
                // Both global and per-Space pending checks can seek by status.
                let index = baseline_statement($ddl, "CREATE INDEX IF NOT EXISTS idx_blob_retirements_status")?;
                sqlx::query("DROP INDEX idx_blob_retirements_status")
                    .execute(&mut *conn).await
                    .map_err(|e| internal_not_committed("migration_v6_drop_retirement_index", e.to_string()))?;
                sqlx::query(sqlx::AssertSqlSafe(index)).execute(&mut *conn).await
                    .map_err(|e| internal_not_committed("migration_v6_retirement_index", e.to_string()))?;
            }
            if version < 7 {
                let rank_error = |e: sqlx::Error| {
                    internal_not_committed("migration_v7_rank_anchor", e.to_string())
                };
                for prefix in PROJECTION_RANK_DDL {
                    let sql = baseline_statement($ddl, prefix)?;
                    sqlx::query(sqlx::AssertSqlSafe(sql)).execute(&mut *conn).await.map_err(rank_error)?;
                }
                // Capture actual overlays without advancing SpaceSeq or reviving a placement
                // deleted before rank tombstones were available.
                rank_anchors::copy(&mut crate::sql_exec::BackendConn::$variant(conn))
                    .await.map_err(rank_error)?;
                if !sqlx::query_scalar::<_, bool>(CHECK_RANK_ANCHOR)
                    .fetch_one(&mut *conn).await.map_err(rank_error)?
                {
                    return Err(internal_not_committed(
                        "migration_v7_rank_anchor",
                        "the rank anchor does not capture all live view ranks at the Space command end",
                    ));
                }
            }
            if version < 8 {
                chat_refs::$name(&mut *conn, version).await?;
            }
            if version < 9 {
                let (add_epoch, add_redaction_epoch) = if stringify!($variant) == "Sqlite" {
                    (
                        "ALTER TABLE chat_threads ADD COLUMN active_run_epoch INTEGER CHECK (active_run_epoch IS NULL OR active_run_epoch >= 0)",
                        "ALTER TABLE chat_threads ADD COLUMN redaction_epoch INTEGER NOT NULL DEFAULT 0 CHECK (redaction_epoch >= 0)",
                    )
                } else {
                    (
                        "ALTER TABLE chat_threads ADD COLUMN active_run_epoch BIGINT CHECK (active_run_epoch IS NULL OR active_run_epoch >= 0)",
                        "ALTER TABLE chat_threads ADD COLUMN redaction_epoch BIGINT NOT NULL DEFAULT 0 CHECK (redaction_epoch >= 0)",
                    )
                };
                for sql in [add_epoch]
                    .into_iter()
                    .chain(MIGRATE_CHAT_HISTORY)
                    .chain([add_redaction_epoch])
                {
                    sqlx::query(sql).execute(&mut *conn).await.map_err(|e| {
                        internal_not_committed("migration_v9_chat_history", e.to_string())
                    })?;
                }
                sqlx::query("DROP INDEX IF EXISTS uq_ability_packages_active_slug")
                    .execute(&mut *conn)
                    .await
                    .map_err(|e| internal_not_committed("migration_v9_ability_slot_drop", e.to_string()))?;
                if stringify!($variant) == "Postgres" {
                    sqlx::query("DROP INDEX IF EXISTS idx_folder_heads_parent_lifecycle")
                        .execute(&mut *conn)
                        .await
                        .map_err(|e| {
                            internal_not_committed(
                                "migration_v9_folder_parent_index_drop",
                                e.to_string(),
                            )
                        })?;
                    sqlx::query(sqlx::AssertSqlSafe(baseline_statement(
                        $ddl,
                        "CREATE INDEX IF NOT EXISTS idx_folder_heads_parent_lifecycle",
                    )?))
                    .execute(&mut *conn)
                    .await
                    .map_err(|e| {
                        internal_not_committed(
                            "migration_v9_folder_parent_index_create",
                            e.to_string(),
                        )
                    })?;
                }
                for prefix in [
                    "CREATE INDEX IF NOT EXISTS idx_chat_entries_tainted",
                    "CREATE INDEX IF NOT EXISTS idx_chat_pending_inputs_consumed",
                    "CREATE INDEX IF NOT EXISTS idx_chat_threads_active_run",
                    "CREATE INDEX IF NOT EXISTS idx_chat_threads_keyset",
                    "CREATE INDEX IF NOT EXISTS idx_note_heads_keyset",
                    "CREATE INDEX IF NOT EXISTS idx_spaces_personal_owner",
                    "CREATE INDEX IF NOT EXISTS idx_folder_heads_active_projects_id",
                    "CREATE INDEX IF NOT EXISTS idx_folder_heads_space_updated",
                    "CREATE INDEX IF NOT EXISTS idx_command_receipts_seq",
                    "CREATE INDEX IF NOT EXISTS idx_folder_aliases_parent_seq",
                    "CREATE INDEX IF NOT EXISTS idx_note_heads_space_title_fold",
                    "CREATE INDEX IF NOT EXISTS idx_revision_purge_fences_seq",
                    "CREATE INDEX IF NOT EXISTS idx_pending_purges_successor",
                ] {
                    sqlx::query(sqlx::AssertSqlSafe(baseline_statement($ddl, prefix)?))
                        .execute(&mut *conn)
                        .await
                        .map_err(|e| {
                            internal_not_committed("migration_v9_indexes", e.to_string())
                        })?;
                }
            }
            if version < 10 {
                upgrade_chat_inline_limit_v10(&mut crate::sql_exec::BackendConn::$variant(conn))
                    .await?;
            }
            let (sec, nsec) =
                crate::codec::encode_timestamp_parts(crate::codec::now_utc_timestamp()?);
            sqlx::query(WRITE_WITNESS)
                .bind(CANONICAL_SCHEMA_VERSION as i32)
                .bind(checksum.as_bytes().as_slice())
                .bind(sec)
                .bind(nsec)
                .execute(&mut *conn)
                .await
                .map_err(|e| internal_not_committed("migration_update_witness", e.to_string()))?;
            Ok(())
        }
    };
}
upgrade!(
    sqlite,
    SqliteConnection,
    Sqlite,
    SQLITE_BASELINE_DDL,
    None::<&'static str>,
    upgrade_sqlite_catalog
);
upgrade!(
    postgres,
    PgConnection,
    Postgres,
    POSTGRES_BASELINE_DDL,
    Some(NORMALIZE_PG_V2)
);

#[cfg(test)]
mod tests {
    use super::*;
    use crate::schema::bootstrap_sqlite_schema;
    use sqlx::{Connection, Row};

    async fn restore_schema_v6(db: &mut SqliteConnection) {
        sqlx::raw_sql(concat!(
            include_str!("../../tests/fixtures/schema-v6-remove-projection.sql"),
            include_str!("../../tests/fixtures/schema-v8-remove-agents.sql")
        ))
        .execute(db)
        .await
        .unwrap();
    }

    mod fixture {
        include!("../../tests/fixtures/schema-history.rs");
    }

    #[tokio::test]
    async fn linear_v7_and_v8_upgrade_using_the_manifest_witness() {
        for (version, hash) in [(7, V7_HASH), (8, V8_HASH), (9, V9_HASH)] {
            let mut db = SqliteConnection::connect(":memory:").await.unwrap();
            let installation = InstallationId::from_bytes([7; 16]);
            bootstrap_sqlite_schema(&mut db, &installation)
                .await
                .unwrap();
            for ddl in fixture::remove_later_features(version, hash) {
                sqlx::raw_sql(*ddl).execute(&mut db).await.unwrap();
            }
            sqlx::query("UPDATE schema_meta SET schema_version=$1, manifest_checksum=$2")
                .bind(i64::from(version))
                .bind(hex::decode(hash).unwrap())
                .execute(&mut db)
                .await
                .unwrap();
            bootstrap_sqlite_schema(&mut db, &installation)
                .await
                .unwrap();
            let witness: (i64, Vec<u8>) =
                sqlx::query_as("SELECT schema_version, manifest_checksum FROM schema_meta")
                    .fetch_one(&mut db)
                    .await
                    .unwrap();
            assert_eq!(
                witness,
                (
                    i64::from(CANONICAL_SCHEMA_VERSION),
                    crate::manifest_checksum().as_bytes().to_vec()
                )
            );
        }
    }

    #[tokio::test]
    async fn v9_to_v10_retires_legacy_ability_rows_and_blob_refs() {
        let mut db = SqliteConnection::connect(":memory:").await.unwrap();
        let installation = InstallationId::from_bytes([9; 16]);
        // Build a v9-compatible schema where legacy 'ability' / 'ability_resource' rows exist.
        let v9_ddl = SQLITE_BASELINE_DDL
            .replace(
                "entity_type TEXT NOT NULL CHECK (entity_type IN ('note', 'folder', 'thread', 'rank', 'agent_run'))",
                "entity_type TEXT NOT NULL CHECK (entity_type IN ('note', 'folder', 'thread', 'rank', 'agent_run', 'ability'))",
            )
            .replace(
                "entity_type TEXT NOT NULL CHECK (entity_type IN ('note', 'folder', 'thread', 'job'))",
                "entity_type TEXT NOT NULL CHECK (entity_type IN ('note', 'folder', 'thread', 'job', 'ability'))",
            )
            .replace(
                "owner_kind TEXT NOT NULL CHECK (owner_kind IN ('note_revision', 'chat_entry', 'chat_pending_input', 'collab_snapshot', 'staged_chat'))",
                "owner_kind TEXT NOT NULL CHECK (owner_kind IN ('note_revision', 'chat_entry', 'chat_pending_input', 'collab_snapshot', 'staged_chat', 'ability_resource'))",
            );
        for sql in split_sql_statements(&v9_ddl) {
            sqlx::query(sqlx::AssertSqlSafe(sql))
                .execute(&mut db)
                .await
                .unwrap();
        }
        sqlx::raw_sql(include_str!(
            "../../tests/fixtures/schema-v9-restore-abilities.sql"
        ))
        .execute(&mut db)
        .await
        .unwrap();
        sqlx::query("INSERT INTO schema_meta VALUES(1,9,1,$1,'ready',$2,0,0,0,0)")
            .bind(installation.as_str())
            .bind(hex::decode(V9_HASH).unwrap())
            .execute(&mut db)
            .await
            .unwrap();
        let space_id = notarium_core::ids::SpaceId::from_bytes([9; 16]);
        let sp = space_id.as_str();
        sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
            "INSERT INTO spaces VALUES('{sp}',zeroblob(16),'root','s','s','personal','owner','active',1,1,'{{}}',0,0);
             INSERT INTO blob_catalog VALUES('{sp}',zeroblob(32),16,16,1,'pub1','open','active',0);
             INSERT INTO blob_publications VALUES('{sp}','pub1',zeroblob(32),1,'local_zstd_v1','active',1,1,16,16,1,1);
             INSERT INTO blob_references VALUES('{sp}','ability_resource','ab1','rev1','aux',zeroblob(32),'pub1',1);
             INSERT INTO revisions(
                 space_id, history_incarnation, rev_id, entity_type, entity_key,
                 space_seq, visibility_seq, metadata_msgpack, actor_id,
                 created_at_sec, created_at_nsec
             ) VALUES('{sp}',zeroblob(16),'rev1','ability','ab1',1,1,X'80','owner',0,0);
             INSERT INTO change_log(
                 space_id, space_seq, history_incarnation, command_id,
                 command_first_seq, command_last_seq, entity_type, entity_id,
                 op_kind, rev_id, lifecycle_state, doc_class, payload_id, committed_at_ms
             ) VALUES('{sp}',1,zeroblob(16),'cmd1',1,1,'ability','ab1','create','rev1','active',NULL,NULL,0);"
        )))
        .execute(&mut db)
        .await
        .unwrap();

        bootstrap_sqlite_schema(&mut db, &installation)
            .await
            .unwrap();

        let (rev_ab, log_ab, ref_ab, ret_cnt): (i64, i64, i64, i64) = sqlx::query_as(
            "SELECT
                (SELECT COUNT(*) FROM revisions WHERE entity_type='ability'),
                (SELECT COUNT(*) FROM change_log WHERE entity_type='ability'),
                (SELECT COUNT(*) FROM blob_references WHERE owner_kind='ability_resource'),
                (SELECT COUNT(*) FROM blob_retirements WHERE space_id=$1)",
        )
        .bind(sp)
        .fetch_one(&mut db)
        .await
        .unwrap();
        assert_eq!((rev_ab, log_ab, ref_ab), (0, 0, 0));
        assert!(
            ret_cnt >= 1,
            "legacy ability_resource blob must be scheduled for retirement"
        );
    }

    #[tokio::test]
    async fn v6_upgrade_backfills_live_authorship_without_guessing_tombstones() {
        let mut db = SqliteConnection::connect(":memory:").await.unwrap();
        let installation = InstallationId::from_bytes([6; 16]);
        bootstrap_sqlite_schema(&mut db, &installation)
            .await
            .unwrap();
        restore_schema_v6(&mut db).await;
        sqlx::query("UPDATE schema_meta SET schema_version=6, manifest_checksum=$1")
            .bind(hex::decode(V6_HASH).unwrap())
            .execute(&mut db)
            .await
            .unwrap();
        sqlx::raw_sql(
            "INSERT INTO spaces VALUES('space',zeroblob(16),'root','home','home','personal','owner','active',1,4,'{}',0,0);
             INSERT INTO chat_threads VALUES('space',zeroblob(16),'thread','personal','owner',NULL,'Chat',3,'rev',4,NULL,0,1,4,0,0,0,0);
             INSERT INTO chat_entries(
                 space_id, thread_id, entry_seq, parent_seq, revision_id, kind, author_id,
                 inline_text, referenced_notes_json, ext_space_tainted, is_chain_node,
                 branch_depth, created_space_seq, redacted_at_seq
             ) VALUES
                 ('space','thread',1,NULL,'a','human','owner','hello','[]',0,1,0,1,NULL),
                 ('space','thread',2,1,'b','model','owner','answer','[]',0,1,1,2,NULL),
                 ('space','thread',3,2,'c','redacted','owner',NULL,'[]',0,1,2,3,4);",
        ).execute(&mut db).await.unwrap();
        bootstrap_sqlite_schema(&mut db, &installation)
            .await
            .unwrap();
        let entries: Vec<(String, Option<i32>, i32, Option<String>)> = sqlx::query_as(
            "SELECT kind, human_origin, body_format, provenance_json FROM chat_entries ORDER BY entry_seq",
        ).fetch_all(&mut db).await.unwrap();
        assert_eq!(
            entries,
            [
                ("human".into(), Some(1), 0, None),
                ("model".into(), Some(0), 0, None),
                ("redacted".into(), None, 0, None),
            ]
        );
        // Verify upgraded v10 table enforces the 32 KiB inline threshold (not the old 512B cap).
        let ten_kib = "x".repeat(10 * 1024);
        sqlx::query(
            "INSERT INTO chat_entries(
                space_id, thread_id, entry_seq, parent_seq, revision_id, kind, author_id,
                inline_text, referenced_notes_json, ext_space_tainted, is_chain_node,
                branch_depth, created_space_seq, human_origin, body_format
             ) VALUES ('space','thread',4,2,'d','model','owner',$1,'[]',0,1,2,5,0,0)",
        )
        .bind(&ten_kib)
        .execute(&mut db)
        .await
        .expect("upgraded v10 chat_entries must accept 10 KiB inline body");
        let over_32k = "y".repeat(32 * 1024 + 1);
        assert!(
            sqlx::query(
                "INSERT INTO chat_entries(
                    space_id, thread_id, entry_seq, parent_seq, revision_id, kind, author_id,
                    inline_text, referenced_notes_json, ext_space_tainted, is_chain_node,
                    branch_depth, created_space_seq, human_origin, body_format
                 ) VALUES ('space','thread',5,4,'e','model','owner',$1,'[]',0,1,3,6,0,0)",
            )
            .bind(&over_32k)
            .execute(&mut db)
            .await
            .is_err(),
            "upgraded v10 chat_entries must reject > 32 KiB inline body"
        );
    }

    #[tokio::test]
    async fn v5_retirement_upgrade_preserves_rows_and_indexes_global_pending_work() {
        let mut db = SqliteConnection::connect(":memory:").await.unwrap();
        let installation = InstallationId::from_bytes([5; 16]);
        bootstrap_sqlite_schema(&mut db, &installation)
            .await
            .unwrap();
        restore_schema_v6(&mut db).await;
        sqlx::raw_sql(
            "DROP INDEX idx_blob_retirements_status;
             CREATE INDEX idx_blob_retirements_status ON blob_retirements(space_id, status);
             UPDATE schema_meta SET schema_version=5,
                 manifest_checksum=X'E32B31F85AEB41B99C19C355BAD2F9103EAC552A0FE4B9C1EBB149892A7D9774';
             INSERT INTO spaces VALUES('space',zeroblob(16),'root','s','s','personal',
                 'owner','active',0,0,'{}',0,0);",
        )
        .execute(&mut db).await.unwrap();
        sqlx::raw_sql(
            "WITH RECURSIVE ids(n) AS (VALUES(1) UNION ALL SELECT n+1 FROM ids WHERE n<256)
             INSERT INTO blob_retirements SELECT 'space',printf('retirement-%d',n),zeroblob(16),0,
                 'gc',NULL,'completed',0,1 FROM ids;
             INSERT INTO blob_retirements VALUES('space','last',zeroblob(16),0,'gc',NULL,'pending',0,NULL);",
        ).execute(&mut db).await.unwrap();

        bootstrap_sqlite_schema(&mut db, &installation)
            .await
            .unwrap();
        let counts: (i64, i64) = sqlx::query_as(
            "SELECT COUNT(*), COUNT(*) FILTER (WHERE status='pending') FROM blob_retirements",
        )
        .fetch_one(&mut db)
        .await
        .unwrap();
        assert_eq!(counts, (257, 1));
        let columns: Vec<String> = sqlx::query_scalar(
            "SELECT name FROM pragma_index_info('idx_blob_retirements_status') ORDER BY seqno",
        )
        .fetch_all(&mut db)
        .await
        .unwrap();
        assert_eq!(columns, ["status", "space_id"]);
        let plan = sqlx::query(
            "EXPLAIN QUERY PLAN SELECT 1 FROM blob_retirements WHERE status='pending' LIMIT 1",
        )
        .fetch_one(&mut db)
        .await
        .unwrap();
        let detail: String = plan.get("detail");
        assert!(
            detail.contains("SEARCH") && detail.contains("idx_blob_retirements_status (status=?)"),
            "{detail}"
        );
    }

    #[tokio::test]
    async fn v4_owner_lookup_upgrade_preserves_explicit_rows_and_receipts() {
        let mut db = SqliteConnection::connect(":memory:").await.unwrap();
        let installation = InstallationId::from_bytes([4; 16]);
        for sql in split_sql_statements(SQLITE_BASELINE_DDL) {
            if sql.starts_with("CREATE INDEX IF NOT EXISTS idx_payload_owners_job")
                || sql.starts_with("CREATE INDEX IF NOT EXISTS idx_receipt_exception_pointer")
            {
                continue;
            }
            let sql = if sql.starts_with("CREATE TABLE IF NOT EXISTS payload_owners (") {
                sql.replace(
                    "space_id, note_id, payload_kind, payload_id",
                    "space_id, payload_kind, payload_id, note_id",
                )
                .replace(" WITHOUT ROWID", "")
            } else {
                sql
            };
            sqlx::query(sqlx::AssertSqlSafe(sql))
                .execute(&mut db)
                .await
                .unwrap();
        }
        restore_schema_v6(&mut db).await;
        sqlx::query("INSERT INTO schema_meta VALUES(1,4,1,$1,'ready',$2,0,0,0,0)")
            .bind(installation.as_str())
            .bind(hex::decode(V4_HASH).unwrap())
            .execute(&mut db)
            .await
            .unwrap();
        sqlx::raw_sql("INSERT INTO payload_owners VALUES
            ('s','change_payload','e','n'), ('s','command_receipt','p:k','n'), ('s','content_job','j','other');
            INSERT INTO command_receipts VALUES ('s',zeroblob(16),'p','k',zeroblob(32),'completed',1,'historic-pointer',X'05',1,1);
            CREATE TEMP TABLE before_owners AS SELECT * FROM payload_owners;
            CREATE TEMP TABLE before_receipts AS SELECT * FROM command_receipts;")
            .execute(&mut db).await.unwrap();
        bootstrap_sqlite_schema(&mut db, &installation)
            .await
            .unwrap();
        for (live, snapshot) in [
            ("payload_owners", "before_owners"),
            ("command_receipts", "before_receipts"),
        ] {
            for (a, b) in [(live, snapshot), (snapshot, live)] {
                let sql =
                    format!("SELECT COUNT(*) FROM (SELECT * FROM {a} EXCEPT SELECT * FROM {b})");
                assert_eq!(
                    sqlx::query_scalar::<_, i64>(sqlx::AssertSqlSafe(sql))
                        .fetch_one(&mut db)
                        .await
                        .unwrap(),
                    0
                );
            }
        }
        let plan=sqlx::query("EXPLAIN QUERY PLAN SELECT payload_id FROM payload_owners WHERE space_id='s' AND note_id='n'")
            .fetch_one(&mut db).await.unwrap();
        assert!(
            plan.get::<String, _>(3)
                .contains("PRIMARY KEY (space_id=? AND note_id=?)")
        );
        bootstrap_sqlite_schema(&mut db, &installation)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn v3_catalog_rebuild_preserves_rows_and_uses_selective_reference_indexes() {
        let mut db = SqliteConnection::connect(":memory:").await.unwrap();
        let installation = InstallationId::from_bytes([3; 16]);
        for sql in split_sql_statements(SQLITE_BASELINE_DDL) {
            let sql = if sql.starts_with("CREATE TABLE IF NOT EXISTS blob_catalog (") {
                sql.replace(" WITHOUT ROWID", "")
            } else {
                sql
            };
            sqlx::query(sqlx::AssertSqlSafe(sql))
                .execute(&mut db)
                .await
                .unwrap();
        }
        restore_schema_v6(&mut db).await;
        sqlx::raw_sql(include_str!(
            "../../tests/fixtures/schema-v3-reference-index.sql"
        ))
        .execute(&mut db)
        .await
        .unwrap();
        sqlx::query("INSERT INTO schema_meta VALUES(1,3,1,$1,'ready',$2,0,0,0,0)")
            .bind(installation.as_str())
            .bind(hex::decode(V3_HASH).unwrap())
            .execute(&mut db)
            .await
            .unwrap();
        sqlx::raw_sql("INSERT INTO blob_catalog VALUES
            ('s',zeroblob(32),1024,63,2,'pub','open','active',391),
            ('t',zeroblob(32),1024,63,0,NULL,'retiring','quarantined',492);
            INSERT INTO blob_references VALUES
            ('s','note_revision','note','r1','',zeroblob(32),'pub',11),
            ('s','note_revision','note','r2','',zeroblob(32),'pub',12);
            CREATE TEMP TABLE old_catalog AS SELECT * FROM blob_catalog;
            CREATE TEMP TABLE old_refs AS SELECT * FROM blob_references;
            CREATE TRIGGER abort_witness BEFORE UPDATE ON schema_meta BEGIN SELECT RAISE(ABORT,'fault'); END;")
            .execute(&mut db).await.unwrap();
        assert!(
            bootstrap_sqlite_schema(&mut db, &installation)
                .await
                .is_err()
        );
        let layout = "SELECT wr FROM pragma_table_list WHERE schema='main' AND name='blob_catalog'";
        assert_eq!(
            sqlx::query_scalar::<_, i64>(layout)
                .fetch_one(&mut db)
                .await
                .unwrap(),
            0
        );
        sqlx::query("DROP TRIGGER abort_witness")
            .execute(&mut db)
            .await
            .unwrap();
        bootstrap_sqlite_schema(&mut db, &installation)
            .await
            .unwrap();
        assert_eq!(
            sqlx::query_scalar::<_, i64>(layout)
                .fetch_one(&mut db)
                .await
                .unwrap(),
            1
        );
        for (actual, before) in [
            ("blob_catalog", "old_catalog"),
            ("blob_references", "old_refs"),
        ] {
            for (lhs, rhs) in [(actual, before), (before, actual)] {
                let sql = format!(
                    "SELECT count(*) FROM (SELECT * FROM {lhs} EXCEPT SELECT * FROM {rhs})"
                );
                assert_eq!(
                    sqlx::query_scalar::<_, i64>(sqlx::AssertSqlSafe(sql))
                        .fetch_one(&mut db)
                        .await
                        .unwrap(),
                    0
                );
            }
        }
        for (statement, lookup) in [
            (
                "EXPLAIN QUERY PLAN DELETE FROM blob_references WHERE space_id='s' AND owner_kind='note_revision' AND owner_id='note' RETURNING content_blake3",
                "idx_blob_references_owner (space_id=? AND owner_kind=? AND owner_id=?)",
            ),
            (
                "EXPLAIN QUERY PLAN SELECT COUNT(*) FROM blob_references WHERE space_id='s' AND content_blake3=zeroblob(32)",
                "idx_blob_references_digest (space_id=? AND content_blake3=?)",
            ),
        ] {
            let rows = sqlx::query(statement).fetch_all(&mut db).await.unwrap();
            assert!(
                rows.iter()
                    .any(|r| r.get::<String, _>("detail").contains(lookup)),
                "missing indexed lookup {lookup}"
            );
        }
        bootstrap_sqlite_schema(&mut db, &installation)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn previous_schema_upgrades_atomically_and_preserves_queue_provenance() {
        let mut db = SqliteConnection::connect(":memory:").await.unwrap();
        for sql in split_sql_statements(SQLITE_BASELINE_DDL) {
            if sql.starts_with("CREATE TABLE IF NOT EXISTS account_catalog_receipts")
                || sql.starts_with("CREATE TABLE IF NOT EXISTS collab_checkpoints")
            {
                continue;
            }
            let old = if sql.starts_with("CREATE TABLE IF NOT EXISTS chat_pending_inputs")
                || sql.starts_with("CREATE TABLE IF NOT EXISTS backup_holds")
            {
                sql.lines()
                    .filter(|l| !l.contains("ext_space_tainted") && !l.contains("owner_generation"))
                    .collect::<Vec<_>>()
                    .join("\n")
            } else {
                sql
            };
            sqlx::query(sqlx::AssertSqlSafe(old))
                .execute(&mut db)
                .await
                .unwrap();
        }
        restore_schema_v6(&mut db).await;
        let install = InstallationId::from_bytes([4; 16]);
        sqlx::query("INSERT INTO schema_meta VALUES(1,1,1,$1,'ready',$2,0,0,0,0)")
            .bind(install.as_str())
            .bind(hex::decode(V1_HASH).unwrap())
            .execute(&mut db)
            .await
            .unwrap();
        sqlx::query("INSERT INTO spaces VALUES('space',zeroblob(16),'root','home','home','personal','owner','active',1,2,'{}',0,0)").execute(&mut db).await.unwrap();
        sqlx::query("INSERT INTO chat_threads VALUES ('space',zeroblob(16),'thread','personal','owner',NULL,'',0,'rev',1,NULL,0,1,2,0,0,0,0)").execute(&mut db).await.unwrap();
        sqlx::query("INSERT INTO chat_pending_inputs VALUES ('space','thread','input1',1,'owner','keep',NULL,0,'run',0,'pending',1,NULL),('space','thread','input2',2,'owner','erase',NULL,0,'run',0,'consumed',2,1)").execute(&mut db).await.unwrap();
        sqlx::query("INSERT INTO command_receipts VALUES ('space',zeroblob(16),'owner','legacy',zeroblob(32),'completed',1,NULL,X'8181',2,9999)").execute(&mut db).await.unwrap();
        sqlx::raw_sql(include_str!("../../tests/fixtures/legacy-collab.sql"))
            .execute(&mut db)
            .await
            .unwrap();
        sqlx::query("CREATE TRIGGER fail_upgrade BEFORE UPDATE ON schema_meta BEGIN SELECT RAISE(ABORT,'fault'); END").execute(&mut db).await.unwrap();
        assert!(bootstrap_sqlite_schema(&mut db, &install).await.is_err());
        let count: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM sqlite_master WHERE name='account_catalog_receipts'",
        )
        .fetch_one(&mut db)
        .await
        .unwrap();
        assert_eq!(count, 0);
        sqlx::query("DROP TRIGGER fail_upgrade")
            .execute(&mut db)
            .await
            .unwrap();
        bootstrap_sqlite_schema(&mut db, &install).await.unwrap();
        let rows: Vec<(String, i64)> = sqlx::query_as(
            "SELECT inline_text,ext_space_tainted FROM chat_pending_inputs ORDER BY ordinal",
        )
        .fetch_all(&mut db)
        .await
        .unwrap();
        let receipt: (Vec<u8>, Vec<u8>, i64) = sqlx::query_as(
            "SELECT command_hash,sanitized_envelope_msgpack,canonical_seq FROM command_receipts WHERE idempotency_key='legacy'",
        ).fetch_one(&mut db).await.unwrap();
        assert_eq!(receipt, (vec![0; 32], vec![0x81, 0x81], 2));
        assert_eq!(rows, vec![("keep".to_owned(), 1), ("".to_owned(), 0)]);
        let checkpoints: Vec<(String,i64,i64,i64)> = sqlx::query_as(
            "SELECT note_id,snapshot_lease_epoch,snapshot_update_seq,carrier_dirty FROM collab_checkpoints ORDER BY note_id"
        ).fetch_all(&mut db).await.unwrap();
        assert_eq!(
            checkpoints,
            vec![
                ("checkpoint".into(), 7, i64::MAX, 1),
                ("delta-only".into(), 0, 0, 1)
            ]
        );
        let deltas: i64 = sqlx::query_scalar("SELECT count(*) FROM collab_update_log")
            .fetch_one(&mut db)
            .await
            .unwrap();
        assert_eq!(deltas, 2);
        let generation: String = sqlx::query_scalar("SELECT owner_generation FROM backup_holds")
            .fetch_one(&mut db)
            .await
            .unwrap();
        assert!(generation.is_empty());
        sqlx::raw_sql("INSERT INTO content_jobs (space_id,job_id,job_kind,state,lease_epoch,artifacts_json,result_msgpack,created_seq,updated_seq)
            VALUES ('legacy-collab','job','backup','queued',0,'[]',zeroblob(8192),1,1);
            INSERT INTO account_catalog_receipts VALUES ('owner','actor','key',zeroblob(32),zeroblob(4096))")
            .execute(&mut db).await.unwrap();
        assert!(
            sqlx::query("UPDATE account_catalog_receipts SET result_msgpack=zeroblob(4097)")
                .execute(&mut db)
                .await
                .unwrap_err()
                .as_database_error()
                .unwrap()
                .is_check_violation()
        );

        bootstrap_sqlite_schema(&mut db, &install).await.unwrap();
    }

    #[tokio::test]
    async fn v8_and_v9_512b_upgrade_lifts_inline_limit_preserves_refs_and_retires_staged_chat() {
        for (version, hash) in [(8u32, V8_HASH), (9u32, V9_HASH)] {
            let mut db = SqliteConnection::connect(":memory:").await.unwrap();
            let installation = InstallationId::from_bytes([version as u8; 16]);
            sqlx::query("PRAGMA foreign_keys = ON")
                .execute(&mut db)
                .await
                .unwrap();
            for sql in split_sql_statements(SQLITE_BASELINE_DDL) {
                let downgraded = if sql.starts_with("CREATE TABLE IF NOT EXISTS chat_entries (")
                    || sql.starts_with("CREATE TABLE IF NOT EXISTS chat_pending_inputs (")
                {
                    sql.replace("<= 32768", "<= 512")
                } else {
                    sql
                };
                sqlx::query(sqlx::AssertSqlSafe(downgraded))
                    .execute(&mut db)
                    .await
                    .unwrap();
            }
            for ddl in fixture::remove_later_features(version, hash) {
                sqlx::raw_sql(*ddl).execute(&mut db).await.unwrap();
            }
            sqlx::query("INSERT INTO schema_meta VALUES(1,$1,1,$2,'ready',$3,0,0,0,0)")
                .bind(i64::from(version))
                .bind(installation.as_str())
                .bind(hex::decode(hash).unwrap())
                .execute(&mut db)
                .await
                .unwrap();
            let space_id = notarium_core::ids::SpaceId::from_bytes([0x11; 16]);
            let sid = space_id.as_str();
            sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
                "INSERT INTO spaces VALUES('{sid}',zeroblob(16),'root','home','home','personal','owner','active',1,10,'{{}}',0,0);
                 INSERT INTO chat_threads(
                     space_id, history_incarnation, thread_id, kind, owner_id, project_folder_id,
                     title, head_leaf_seq, head_rev_id, next_entry_seq, active_run_id,
                     ext_space_tainted_mask, created_seq, updated_seq, created_at_sec,
                     created_at_nsec, updated_at_sec, updated_at_nsec
                 ) VALUES ('{sid}',zeroblob(16),'thread','personal','owner',NULL,'Chat',1,'r1',2,NULL,0,1,2,0,0,0,0);
                 INSERT INTO chat_entries(
                     space_id, thread_id, entry_seq, parent_seq, revision_id, kind, author_id,
                     inline_text, referenced_notes_json, ext_space_tainted, is_chain_node,
                     branch_depth, created_space_seq, redacted_at_seq
                 ) VALUES ('{sid}','thread',1,NULL,'r1','human','owner','hello','[]',0,1,0,1,NULL);
                 INSERT INTO chat_entry_note_refs(
                     space_id, thread_id, entry_seq, ref_ordinal, target_space_id,
                     target_note_id, created_space_seq
                 ) VALUES ('{sid}','thread',1,0,'{sid}','note1',1);
                 INSERT INTO chat_pending_inputs(
                     space_id, thread_id, input_id, ordinal, author_id, inline_text,
                     queued_base_leaf_seq, in_flight_run_id, mentions_agent, status,
                     enqueued_seq, ext_space_tainted
                 ) VALUES ('{sid}','thread','in1',1,'owner','pending',1,'run1',0,'pending',2,0);
                 INSERT INTO blob_catalog VALUES('{sid}',zeroblob(32),600,120,1,'pub_staged','open','active',1);
                 INSERT INTO blob_publications VALUES('{sid}','pub_staged',zeroblob(32),1,'local_zstd_v1','active',1,1,600,120,1,1);
                 INSERT INTO blob_references VALUES('{sid}','staged_chat','lease1','r0','body',zeroblob(32),'pub_staged',1);"
            )))
            .execute(&mut db)
            .await
            .unwrap();

            // Pre-upgrade 513B inline insert must fail under the old <= 512 CHECK.
            let body_513 = "a".repeat(513);
            assert!(
                sqlx::query(
                    "INSERT INTO chat_entries(
                        space_id, thread_id, entry_seq, parent_seq, revision_id, kind, author_id,
                        inline_text, referenced_notes_json, ext_space_tainted, is_chain_node,
                        branch_depth, created_space_seq
                     ) VALUES ($1,'thread',2,1,'r2','model','owner',$2,'[]',0,1,1,3)",
                )
                .bind(sid)
                .bind(&body_513)
                .execute(&mut db)
                .await
                .is_err(),
                "v{version} fixture must enforce old <= 512 CHECK before upgrade"
            );

            bootstrap_sqlite_schema(&mut db, &installation)
                .await
                .unwrap();

            // Pragmas must be restored cleanly after upgrade.
            let fk_on: i64 = sqlx::query_scalar("PRAGMA foreign_keys")
                .fetch_one(&mut db)
                .await
                .unwrap();
            let legacy_alter: i64 = sqlx::query_scalar("PRAGMA legacy_alter_table")
                .fetch_one(&mut db)
                .await
                .unwrap();
            assert_eq!((fk_on, legacy_alter), (1, 0));

            // 513B and 32768B inline inserts must now succeed; 32769B must fail on both tables.
            let body_32k = "b".repeat(32 * 1024);
            let body_32k_plus_1 = "c".repeat(32 * 1024 + 1);
            sqlx::query(
                "INSERT INTO chat_entries(
                    space_id, thread_id, entry_seq, parent_seq, revision_id, kind, author_id,
                    inline_text, referenced_notes_json, ext_space_tainted, is_chain_node,
                    branch_depth, created_space_seq, human_origin, body_format
                 ) VALUES ($1,'thread',2,1,'r2','model','owner',$2,'[]',0,1,1,3,0,0)",
            )
            .bind(sid)
            .bind(&body_32k)
            .execute(&mut db)
            .await
            .expect("upgraded chat_entries must accept 32 KiB inline body");
            assert!(
                sqlx::query(
                    "INSERT INTO chat_entries(
                        space_id, thread_id, entry_seq, parent_seq, revision_id, kind, author_id,
                        inline_text, referenced_notes_json, ext_space_tainted, is_chain_node,
                        branch_depth, created_space_seq, human_origin, body_format
                     ) VALUES ($1,'thread',3,2,'r3','model','owner',$2,'[]',0,1,2,4,0,0)",
                )
                .bind(sid)
                .bind(&body_32k_plus_1)
                .execute(&mut db)
                .await
                .is_err()
            );
            sqlx::query(
                "INSERT INTO chat_pending_inputs(
                    space_id, thread_id, input_id, ordinal, author_id, inline_text,
                    queued_base_leaf_seq, in_flight_run_id, mentions_agent, status,
                    enqueued_seq, ext_space_tainted
                 ) VALUES ($1,'thread','in2',2,'owner',$2,2,'run1',0,'pending',4,0)",
            )
            .bind(sid)
            .bind(&body_32k)
            .execute(&mut db)
            .await
            .expect("upgraded chat_pending_inputs must accept 32 KiB inline body");
            assert!(
                sqlx::query(
                    "INSERT INTO chat_pending_inputs(
                        space_id, thread_id, input_id, ordinal, author_id, inline_text,
                        queued_base_leaf_seq, in_flight_run_id, mentions_agent, status,
                        enqueued_seq, ext_space_tainted
                     ) VALUES ($1,'thread','in3',3,'owner',$2,2,'run1',0,'pending',5,0)",
                )
                .bind(sid)
                .bind(&body_32k_plus_1)
                .execute(&mut db)
                .await
                .is_err()
            );

            // Populated chat_entry_note_refs must survive rebuild and still CASCADE delete.
            let ref_count: i64 = sqlx::query_scalar(
                "SELECT COUNT(*) FROM chat_entry_note_refs WHERE space_id=$1 AND entry_seq=1",
            )
            .bind(sid)
            .fetch_one(&mut db)
            .await
            .unwrap();
            assert_eq!(ref_count, 1);
            // Child entry_seq=2 references parent entry_seq=1, so delete child first.
            sqlx::query("DELETE FROM chat_entries WHERE space_id=$1 AND entry_seq=2")
                .bind(sid)
                .execute(&mut db)
                .await
                .unwrap();
            sqlx::query("DELETE FROM chat_entries WHERE space_id=$1 AND entry_seq=1")
                .bind(sid)
                .execute(&mut db)
                .await
                .unwrap();
            let after_cascade: i64 = sqlx::query_scalar(
                "SELECT COUNT(*) FROM chat_entry_note_refs WHERE space_id=$1 AND entry_seq=1",
            )
            .bind(sid)
            .fetch_one(&mut db)
            .await
            .unwrap();
            assert_eq!(after_cascade, 0);

            // Legacy staged_chat ref must be removed, ref_count decremented to 0, and retirement queued.
            let remaining_staged: i64 = sqlx::query_scalar(
                "SELECT COUNT(*) FROM blob_references WHERE owner_kind='staged_chat'",
            )
            .fetch_one(&mut db)
            .await
            .unwrap();
            let catalog_refs: i64 = sqlx::query_scalar(
                "SELECT ref_count FROM blob_catalog WHERE space_id=$1 AND content_blake3=zeroblob(32)",
            )
            .bind(sid)
            .fetch_one(&mut db)
            .await
            .unwrap();
            let pending_rets: i64 = sqlx::query_scalar(
                "SELECT COUNT(*) FROM blob_retirements WHERE space_id=$1 AND reason='gc' AND status='pending'",
            )
            .bind(sid)
            .fetch_one(&mut db)
            .await
            .unwrap();
            assert_eq!((remaining_staged, catalog_refs, pending_rets), (0, 0, 1));
        }

        // Reachable >64 MiB note_revision blob must fail-closed and roll back v9->v10 cleanly
        // (preserving schema_version=9 and restoring SQLite pragmas), whereas an oversized blob
        // referenced ONLY by obsolete staged_chat retires first and does not block upgrade.
        let mut db = SqliteConnection::connect(":memory:").await.unwrap();
        let installation = InstallationId::from_bytes([0x99; 16]);
        let space_id = notarium_core::ids::SpaceId::from_bytes([0x99; 16]);
        let sid = space_id.as_str();
        sqlx::query("PRAGMA foreign_keys = ON")
            .execute(&mut db)
            .await
            .unwrap();
        for sql in split_sql_statements(SQLITE_BASELINE_DDL) {
            sqlx::query(sqlx::AssertSqlSafe(sql))
                .execute(&mut db)
                .await
                .unwrap();
        }
        sqlx::query("INSERT INTO schema_meta VALUES(1,9,1,$1,'ready',$2,0,0,0,0)")
            .bind(installation.as_str())
            .bind(hex::decode(V9_HASH).unwrap())
            .execute(&mut db)
            .await
            .unwrap();
        let over_64m = crate::blobs::MAX_BLOB_DECODE_BYTES as i64 + 1;
        sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
            "INSERT INTO spaces VALUES('{sid}',zeroblob(16),'root','home','home','personal','owner','active',1,10,'{{}}',0,0);
             INSERT INTO blob_catalog VALUES('{sid}',zeroblob(32),{over_64m},120,1,'pub_big','open','active',1);
             INSERT INTO blob_publications VALUES('{sid}','pub_big',zeroblob(32),1,'local_zstd_v1','active',1,1,{over_64m},120,1,1);
             INSERT INTO blob_references VALUES('{sid}','note_revision','note1','r1','body',zeroblob(32),'pub_big',1);"
        )))
        .execute(&mut db)
        .await
        .unwrap();
        assert!(
            bootstrap_sqlite_schema(&mut db, &installation)
                .await
                .is_err(),
            "v10 upgrade must fail closed when a reachable blob exceeds 64 MiB"
        );
        let ver_after_abort: i64 =
            sqlx::query_scalar("SELECT schema_version FROM schema_meta WHERE singleton_id=1")
                .fetch_one(&mut db)
                .await
                .unwrap();
        let fk_after_abort: i64 = sqlx::query_scalar("PRAGMA foreign_keys")
            .fetch_one(&mut db)
            .await
            .unwrap();
        let legacy_after_abort: i64 = sqlx::query_scalar("PRAGMA legacy_alter_table")
            .fetch_one(&mut db)
            .await
            .unwrap();
        assert_eq!(
            (ver_after_abort, fk_after_abort, legacy_after_abort),
            (9, 1, 0)
        );

        // Convert the oversized reference to obsolete staged_chat: v10 must retire it and succeed.
        sqlx::query("UPDATE blob_references SET owner_kind='staged_chat'")
            .execute(&mut db)
            .await
            .unwrap();
        bootstrap_sqlite_schema(&mut db, &installation)
            .await
            .expect("staged_chat-only >64 MiB blob must retire before the reachability check");
        let ver_after_ok: i64 =
            sqlx::query_scalar("SELECT schema_version FROM schema_meta WHERE singleton_id=1")
                .fetch_one(&mut db)
                .await
                .unwrap();
        assert_eq!(ver_after_ok, i64::from(CANONICAL_SCHEMA_VERSION));
    }
}
