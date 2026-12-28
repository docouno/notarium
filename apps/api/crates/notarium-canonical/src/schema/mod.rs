pub(crate) mod archive_versions;
pub mod manifest;

use std::collections::{BTreeMap, BTreeSet};

use notarium_core::{
    DomainError,
    epoch::{DatabaseState, DatabaseWitness, SUPPORTED_V1_EPOCH},
    error::{PortError, ValidationReason},
    ids::{ContentDigest, InstallationId},
};
use sqlx::{PgConnection, Row, SqliteConnection};

use crate::{
    codec::{encode_timestamp_parts, internal_not_committed, now_utc_timestamp},
    schema::manifest::{
        CANONICAL_SCHEMA_VERSION, CANONICAL_TABLES, LogicalColKind, PROJECTION_SPACE_OWNERS_SPEC,
        expected_index_names, expected_table_names, manifest_checksum,
    },
};

pub const SQLITE_BASELINE_DDL: &str = include_str!("sqlite_ddl.sql");
pub const POSTGRES_BASELINE_DDL: &str = include_str!("postgres_ddl.sql");

/// Persistent identity written into a local CAS directory (`blobs/.pairing.json`)
/// to bind it to one initialized SQLite canonical database before orphan GC runs.
#[derive(Clone, Debug, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LocalCasPairingIdentity {
    pub version: u32,
    pub installation_id: String,
    pub initialized_at_sec: i64,
    pub initialized_at_nsec: i64,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SqliteBootstrapInfo {
    pub witness: DatabaseWitness,
    pub pairing: LocalCasPairingIdentity,
    pub freshly_bootstrapped: bool,
}

/// Splits embedded SQL scripts into individual top-level statements (`;` outside
/// single-quoted literals, PostgreSQL `$$...$$` dollar-quoted bodies, and
/// `BEGIN`/`CASE`..`END` blocks such as SQLite trigger bodies).
pub fn split_sql_statements(script: &str) -> Vec<String> {
    let bytes = script.as_bytes();
    let mut statements = Vec::new();
    let mut current = String::new();
    let mut in_single_quote = false;
    let mut in_dollar_quote = false;
    let mut block_depth: usize = 0;
    let mut i = 0;

    while i < bytes.len() {
        let b = bytes[i];
        if !in_single_quote && !in_dollar_quote && b == b'-' && bytes.get(i + 1) == Some(&b'-') {
            i += 2;
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
            if i < bytes.len() {
                current.push('\n');
                i += 1;
            }
            continue;
        }
        if !in_single_quote && b == b'$' && bytes.get(i + 1) == Some(&b'$') {
            in_dollar_quote = !in_dollar_quote;
            current.push_str("$$");
            i += 2;
            continue;
        }
        if !in_dollar_quote && b == b'\'' {
            if in_single_quote && bytes.get(i + 1) == Some(&b'\'') {
                current.push_str("''");
                i += 2;
                continue;
            }
            in_single_quote = !in_single_quote;
            current.push('\'');
            i += 1;
            continue;
        }
        if !in_single_quote && !in_dollar_quote {
            if b.is_ascii_alphabetic() || b == b'_' {
                let start = i;
                i += 1;
                while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
                    i += 1;
                }
                let word = &script[start..i];
                current.push_str(word);
                if word.eq_ignore_ascii_case("BEGIN") || word.eq_ignore_ascii_case("CASE") {
                    block_depth += 1;
                } else if word.eq_ignore_ascii_case("END") {
                    block_depth = block_depth.saturating_sub(1);
                }
                continue;
            }
            if b == b';' && block_depth == 0 {
                let trimmed = current.trim();
                if !trimmed.is_empty() {
                    statements.push(trimmed.to_owned());
                }
                current.clear();
                i += 1;
                continue;
            }
        }
        let ch = script[i..].chars().next().expect("valid utf-8 boundary");
        current.push(ch);
        i += ch.len_utf8();
    }
    let tail = current.trim();
    if !tail.is_empty() {
        statements.push(tail.to_owned());
    }
    statements
}

fn expected_sqlite_triggers() -> BTreeMap<String, String> {
    let mut triggers = BTreeMap::new();
    for stmt in split_sql_statements(SQLITE_BASELINE_DDL) {
        let normalized = if let Some(rest) = stmt.strip_prefix("CREATE TRIGGER IF NOT EXISTS ") {
            format!("CREATE TRIGGER {rest}")
        } else if stmt.starts_with("CREATE TRIGGER ") {
            stmt
        } else {
            continue;
        };
        let name = normalized
            .strip_prefix("CREATE TRIGGER ")
            .and_then(|rest| rest.split_whitespace().next())
            .expect("baseline SQLite trigger must declare a name")
            .to_owned();
        let inserted = triggers.insert(name, normalized);
        assert!(
            inserted.is_none(),
            "duplicate SQLite trigger in baseline DDL"
        );
    }
    triggers
}

/// Initializes or validates the SQLite canonical baseline schema inside a write transaction.
///
/// The caller owns the connection's temporary storage mode and TEMP objects.
/// To let large index sorts spill to disk, set `PRAGMA temp_store = FILE` on a
/// fresh connection before creating any TEMP objects or starting a transaction.
pub async fn bootstrap_sqlite_schema(
    conn: &mut SqliteConnection,
    expected_installation: &InstallationId,
) -> Result<SqliteBootstrapInfo, PortError> {
    let expected_checksum = manifest_checksum();

    sqlx::query("BEGIN IMMEDIATE")
        .execute(&mut *conn)
        .await
        .map_err(|err| internal_not_committed("sqlite_bootstrap_begin", err.to_string()))?;

    let outcome = bootstrap_sqlite_inner(conn, expected_installation, expected_checksum).await;

    match outcome {
        Ok(info) => {
            if let Err(err) = sqlx::query("COMMIT").execute(&mut *conn).await {
                let _ = sqlx::query("ROLLBACK").execute(&mut *conn).await;
                return Err(internal_not_committed(
                    "sqlite_bootstrap_commit",
                    err.to_string(),
                ));
            }
            Ok(info)
        }
        Err(err) => {
            let _ = sqlx::query("ROLLBACK").execute(&mut *conn).await;
            Err(err)
        }
    }
}

async fn bootstrap_sqlite_inner(
    conn: &mut SqliteConnection,
    expected_installation: &InstallationId,
    expected_checksum: ContentDigest,
) -> Result<SqliteBootstrapInfo, PortError> {
    let existing_tables: Vec<String> = sqlx::query_scalar(
        "SELECT name FROM sqlite_master WHERE type = 'table' AND name NOT LIKE 'sqlite_%'",
    )
    .fetch_all(&mut *conn)
    .await
    .map_err(|err| internal_not_committed("sqlite_inspect_tables", err.to_string()))?;

    let has_schema_meta = existing_tables.iter().any(|name| name == "schema_meta");
    if !existing_tables.is_empty() && !has_schema_meta {
        return Err(internal_not_committed(
            "sqlite_unrecognized_schema",
            "tables exist without schema_meta witness",
        ));
    }

    if has_schema_meta {
        let (witness, pairing) =
            inspect_sqlite_schema_meta(conn, expected_installation, expected_checksum).await?;
        verify_sqlite_catalog(conn).await?;
        return Ok(SqliteBootstrapInfo {
            witness,
            pairing,
            freshly_bootstrapped: false,
        });
    }

    let (now_sec, now_nsec) = encode_timestamp_parts(now_utc_timestamp()?);
    for stmt in split_sql_statements(SQLITE_BASELINE_DDL) {
        sqlx::query(sqlx::AssertSqlSafe(stmt))
            .execute(&mut *conn)
            .await
            .map_err(|err| internal_not_committed("sqlite_ddl_exec", err.to_string()))?;
    }

    sqlx::query(
        "INSERT INTO schema_meta (
            singleton_id, schema_version, epoch_version, installation_id,
            migration_state, manifest_checksum,
            initialized_at_sec, initialized_at_nsec, updated_at_sec, updated_at_nsec
        ) VALUES (1, ?, ?, ?, 'migrating', ?, ?, ?, ?, ?)",
    )
    .bind(i64::from(CANONICAL_SCHEMA_VERSION))
    .bind(i64::from(SUPPORTED_V1_EPOCH))
    .bind(expected_installation.as_str())
    .bind(expected_checksum.as_bytes().as_slice())
    .bind(now_sec)
    .bind(now_nsec)
    .bind(now_sec)
    .bind(now_nsec)
    .execute(&mut *conn)
    .await
    .map_err(|err| internal_not_committed("sqlite_insert_schema_meta", err.to_string()))?;

    verify_sqlite_catalog(conn).await?;

    sqlx::query("UPDATE schema_meta SET migration_state = 'ready' WHERE singleton_id = 1")
        .execute(&mut *conn)
        .await
        .map_err(|err| internal_not_committed("sqlite_mark_ready", err.to_string()))?;

    let (witness, pairing) =
        inspect_sqlite_schema_meta(conn, expected_installation, expected_checksum).await?;
    Ok(SqliteBootstrapInfo {
        witness,
        pairing,
        freshly_bootstrapped: true,
    })
}

async fn inspect_sqlite_schema_meta(
    conn: &mut SqliteConnection,
    expected_installation: &InstallationId,
    expected_checksum: ContentDigest,
) -> Result<(DatabaseWitness, LocalCasPairingIdentity), PortError> {
    let row = sqlx::query(
        "SELECT schema_version, epoch_version, installation_id, migration_state, manifest_checksum,
                initialized_at_sec, initialized_at_nsec
         FROM schema_meta WHERE singleton_id = 1",
    )
    .fetch_optional(&mut *conn)
    .await
    .map_err(|err| internal_not_committed("sqlite_read_schema_meta", err.to_string()))?
    .ok_or_else(|| {
        internal_not_committed("sqlite_missing_schema_meta_row", "singleton row 1 absent")
    })?;

    let schema_version: i64 = row.get("schema_version");
    let epoch_version: i64 = row.get("epoch_version");
    let installation_raw: String = row.get("installation_id");
    let migration_state: String = row.get("migration_state");
    let checksum_bytes: Vec<u8> = row.get("manifest_checksum");
    let initialized_at_sec: i64 = row.get("initialized_at_sec");
    let initialized_at_nsec: i64 = row.get("initialized_at_nsec");

    let witness = validate_meta_fields(
        schema_version,
        epoch_version,
        &installation_raw,
        &migration_state,
        &checksum_bytes,
        expected_installation,
        expected_checksum,
    )?;
    let pairing = LocalCasPairingIdentity {
        version: 1,
        installation_id: witness.installation_id.as_str().to_owned(),
        initialized_at_sec,
        initialized_at_nsec,
    };
    Ok((witness, pairing))
}

/// Initializes or validates the PostgreSQL canonical baseline schema inside an advisory-locked transaction.
pub async fn bootstrap_postgres_schema(
    conn: &mut PgConnection,
    schema_name: &str,
    expected_installation: &InstallationId,
) -> Result<DatabaseWitness, PortError> {
    let schema_name = crate::config::validate_pg_schema_name(schema_name)?;
    let expected_checksum = manifest_checksum();

    sqlx::query("BEGIN ISOLATION LEVEL READ COMMITTED")
        .execute(&mut *conn)
        .await
        .map_err(|err| internal_not_committed("pg_bootstrap_begin", err.to_string()))?;

    let outcome =
        bootstrap_postgres_inner(conn, schema_name, expected_installation, expected_checksum).await;

    match outcome {
        Ok(witness) => {
            sqlx::query("COMMIT")
                .execute(&mut *conn)
                .await
                .map_err(|err| internal_not_committed("pg_bootstrap_commit", err.to_string()))?;
            Ok(witness)
        }
        Err(err) => {
            let _ = sqlx::query("ROLLBACK").execute(&mut *conn).await;
            Err(err)
        }
    }
}

async fn bootstrap_postgres_inner(
    conn: &mut PgConnection,
    schema_name: &str,
    expected_installation: &InstallationId,
    expected_checksum: ContentDigest,
) -> Result<DatabaseWitness, PortError> {
    // Serialize concurrent schema bootstrap/validation against the schema-wide writer fence.
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 7311229))")
        .bind(schema_name)
        .execute(&mut *conn)
        .await
        .map_err(|err| internal_not_committed("pg_bootstrap_snapshot_fence", err.to_string()))?;
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 20261115))")
        .bind(schema_name)
        .execute(&mut *conn)
        .await
        .map_err(|err| internal_not_committed("pg_migration_lock", err.to_string()))?;

    let create_schema_sql = format!("CREATE SCHEMA IF NOT EXISTS \"{schema_name}\"");
    sqlx::query(sqlx::AssertSqlSafe(create_schema_sql))
        .execute(&mut *conn)
        .await
        .map_err(|err| internal_not_committed("pg_create_schema", err.to_string()))?;

    let set_path_sql = format!("SET LOCAL search_path TO \"{schema_name}\"");
    sqlx::query(sqlx::AssertSqlSafe(set_path_sql))
        .execute(&mut *conn)
        .await
        .map_err(|err| internal_not_committed("pg_set_search_path", err.to_string()))?;

    let existing_tables: Vec<String> = sqlx::query_scalar(
        "SELECT table_name FROM information_schema.tables
         WHERE table_schema = $1 AND table_type = 'BASE TABLE'",
    )
    .bind(schema_name)
    .fetch_all(&mut *conn)
    .await
    .map_err(|err| internal_not_committed("pg_inspect_tables", err.to_string()))?;

    let has_schema_meta = existing_tables.iter().any(|t| t == "schema_meta");
    if !existing_tables.is_empty() && !has_schema_meta {
        return Err(internal_not_committed(
            "pg_unrecognized_schema",
            "tables exist without schema_meta witness",
        ));
    }

    if has_schema_meta {
        let witness =
            inspect_postgres_schema_meta(conn, expected_installation, expected_checksum).await?;
        crate::projection_fence::ensure_postgres_owner_table(conn).await?;
        verify_postgres_catalog(conn, schema_name).await?;
        return Ok(witness);
    }

    let (now_sec, now_nsec) = encode_timestamp_parts(now_utc_timestamp()?);
    for stmt in split_sql_statements(POSTGRES_BASELINE_DDL) {
        sqlx::query(sqlx::AssertSqlSafe(stmt))
            .execute(&mut *conn)
            .await
            .map_err(|err| internal_not_committed("pg_ddl_exec", err.to_string()))?;
    }
    crate::projection_fence::ensure_postgres_owner_table(conn).await?;

    sqlx::query(
        "INSERT INTO schema_meta (
            singleton_id, schema_version, epoch_version, installation_id,
            migration_state, manifest_checksum,
            initialized_at_sec, initialized_at_nsec, updated_at_sec, updated_at_nsec
        ) VALUES (1, $1, $2, $3, 'migrating', $4, $5, $6, $5, $6)",
    )
    .bind(CANONICAL_SCHEMA_VERSION as i32)
    .bind(SUPPORTED_V1_EPOCH as i32)
    .bind(expected_installation.as_str())
    .bind(expected_checksum.as_bytes().as_slice())
    .bind(now_sec)
    .bind(now_nsec)
    .execute(&mut *conn)
    .await
    .map_err(|err| internal_not_committed("pg_insert_schema_meta", err.to_string()))?;

    verify_postgres_catalog(conn, schema_name).await?;

    sqlx::query("UPDATE schema_meta SET migration_state = 'ready' WHERE singleton_id = 1")
        .execute(&mut *conn)
        .await
        .map_err(|err| internal_not_committed("pg_mark_ready", err.to_string()))?;

    inspect_postgres_schema_meta(conn, expected_installation, expected_checksum).await
}

async fn inspect_postgres_schema_meta(
    conn: &mut PgConnection,
    expected_installation: &InstallationId,
    expected_checksum: ContentDigest,
) -> Result<DatabaseWitness, PortError> {
    let row = sqlx::query(
        "SELECT schema_version, epoch_version, installation_id, migration_state, manifest_checksum
         FROM schema_meta WHERE singleton_id = 1",
    )
    .fetch_optional(&mut *conn)
    .await
    .map_err(|err| internal_not_committed("pg_read_schema_meta", err.to_string()))?
    .ok_or_else(|| {
        internal_not_committed("pg_missing_schema_meta_row", "singleton row 1 absent")
    })?;

    let schema_version: i32 = row.get("schema_version");
    let epoch_version: i32 = row.get("epoch_version");
    let installation_raw: String = row.get("installation_id");
    let migration_state: String = row.get("migration_state");
    let checksum_bytes: Vec<u8> = row.get("manifest_checksum");

    validate_meta_fields(
        i64::from(schema_version),
        i64::from(epoch_version),
        &installation_raw,
        &migration_state,
        &checksum_bytes,
        expected_installation,
        expected_checksum,
    )
}

fn validate_meta_fields(
    schema_version: i64,
    epoch_version: i64,
    installation_raw: &str,
    migration_state: &str,
    checksum_bytes: &[u8],
    expected_installation: &InstallationId,
    expected_checksum: ContentDigest,
) -> Result<DatabaseWitness, PortError> {
    if epoch_version != i64::from(SUPPORTED_V1_EPOCH) {
        return Err(internal_not_committed(
            "unsupported_epoch_version",
            format!("epoch_version={epoch_version}"),
        ));
    }
    if schema_version != i64::from(CANONICAL_SCHEMA_VERSION) {
        return Err(internal_not_committed(
            "unsupported_schema_version",
            format!("schema_version={schema_version}, supported={CANONICAL_SCHEMA_VERSION}"),
        ));
    }
    let installation_id = InstallationId::parse_v1(installation_raw).map_err(|_| {
        internal_not_committed(
            "invalid_installation_id",
            "schema_meta.installation_id malformed",
        )
    })?;
    if &installation_id != expected_installation {
        return Err(internal_not_committed(
            "installation_mismatch",
            format!("expected {expected_installation}, found {installation_id}"),
        ));
    }
    let state = match migration_state {
        "ready" => DatabaseState::Ready,
        "migrating" => {
            return Err(internal_not_committed(
                "incomplete_migration_state",
                "schema_meta.migration_state is still 'migrating'",
            ));
        }
        other => {
            return Err(internal_not_committed(
                "invalid_migration_state",
                format!("unexpected migration_state '{other}'"),
            ));
        }
    };
    if checksum_bytes != expected_checksum.as_bytes() {
        return Err(internal_not_committed(
            "schema_checksum_mismatch",
            "schema_meta.manifest_checksum does not match canonical manifest",
        ));
    }
    Ok(DatabaseWitness {
        epoch_version: SUPPORTED_V1_EPOCH,
        installation_id,
        state,
    })
}

/// Verifies that the live SQLite database catalog matches `CANONICAL_TABLES` with zero virtual/shadow tables.
pub async fn verify_sqlite_catalog(conn: &mut SqliteConnection) -> Result<(), PortError> {
    let rows = sqlx::query(
        "SELECT name, sql FROM sqlite_master WHERE type = 'table' AND name NOT LIKE 'sqlite_%'",
    )
    .fetch_all(&mut *conn)
    .await
    .map_err(|err| internal_not_committed("sqlite_catalog_tables", err.to_string()))?;

    let mut observed_tables = BTreeSet::new();
    for row in &rows {
        let name: String = row.get("name");
        let sql: Option<String> = row.get("sql");
        if sql
            .as_deref()
            .is_some_and(|text| text.to_ascii_uppercase().contains("VIRTUAL TABLE"))
        {
            return Err(internal_not_committed(
                "sqlite_forbidden_virtual_table",
                format!("virtual table '{name}' is forbidden"),
            ));
        }
        observed_tables.insert(name);
    }

    let expected_tables: BTreeSet<String> = expected_table_names()
        .into_iter()
        .map(str::to_owned)
        .collect();
    if observed_tables != expected_tables {
        return Err(internal_not_committed(
            "sqlite_table_mismatch",
            format!("expected {expected_tables:?}, observed {observed_tables:?}"),
        ));
    }

    for spec in CANONICAL_TABLES {
        let pragma_sql = format!("PRAGMA table_info(\"{}\")", spec.name);
        let col_rows = sqlx::query(sqlx::AssertSqlSafe(pragma_sql))
            .fetch_all(&mut *conn)
            .await
            .map_err(|err| internal_not_committed("sqlite_table_info", err.to_string()))?;

        if col_rows.len() != spec.columns.len() {
            return Err(internal_not_committed(
                "sqlite_column_count_mismatch",
                format!(
                    "table {} expected {} columns, found {}",
                    spec.name,
                    spec.columns.len(),
                    col_rows.len()
                ),
            ));
        }

        let mut pk_by_pos = BTreeMap::<i64, String>::new();
        for (col_row, col_spec) in col_rows.iter().zip(spec.columns.iter()) {
            let name: String = col_row.get("name");
            let col_type: String = col_row.get("type");
            let notnull: i64 = col_row.get("notnull");
            let pk_pos: i64 = col_row.get("pk");

            if name != col_spec.name {
                return Err(internal_not_committed(
                    "sqlite_column_name_mismatch",
                    format!(
                        "table {}: expected {}, found {name}",
                        spec.name, col_spec.name
                    ),
                ));
            }
            let expected_type = match col_spec.kind {
                LogicalColKind::Int => "INTEGER",
                LogicalColKind::Text => "TEXT",
                LogicalColKind::Bytes => "BLOB",
            };
            if col_type.to_ascii_uppercase() != expected_type {
                return Err(internal_not_committed(
                    "sqlite_column_type_mismatch",
                    format!(
                        "table {}.{}: expected {expected_type}, found {col_type}",
                        spec.name, name
                    ),
                ));
            }
            let is_nullable = notnull == 0 && pk_pos == 0;
            if is_nullable != col_spec.nullable {
                return Err(internal_not_committed(
                    "sqlite_column_nullability_mismatch",
                    format!(
                        "table {}.{}: expected nullable={}, found {is_nullable}",
                        spec.name, name, col_spec.nullable
                    ),
                ));
            }
            if pk_pos > 0 {
                pk_by_pos.insert(pk_pos, name);
            }
        }

        let observed_pk: Vec<&str> = pk_by_pos.values().map(String::as_str).collect();
        if observed_pk.as_slice() != spec.primary_key {
            return Err(internal_not_committed(
                "sqlite_pk_mismatch",
                format!(
                    "table {}: expected PK {:?}, found {observed_pk:?}",
                    spec.name, spec.primary_key
                ),
            ));
        }
    }

    let without_rowid: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM pragma_table_list WHERE schema = 'main' AND name IN ('blob_catalog','payload_owners') AND wr=1",
    )
    .fetch_one(&mut *conn)
    .await
    .map_err(|err| internal_not_committed("sqlite_catalog_layout", err.to_string()))?;
    if without_rowid != 2 {
        return Err(internal_not_committed(
            "sqlite_catalog_layout",
            "blob_catalog and payload_owners require WITHOUT ROWID",
        ));
    }

    let idx_rows: Vec<String> = sqlx::query_scalar(
        "SELECT name FROM sqlite_master WHERE type = 'index' AND name NOT LIKE 'sqlite_autoindex_%'",
    )
    .fetch_all(&mut *conn)
    .await
    .map_err(|err| internal_not_committed("sqlite_catalog_indexes", err.to_string()))?;

    let observed_indexes: BTreeSet<&str> = idx_rows.iter().map(String::as_str).collect();
    let expected_indexes = expected_index_names();
    if observed_indexes != expected_indexes {
        return Err(internal_not_committed(
            "sqlite_index_mismatch",
            format!("expected {expected_indexes:?}, observed {observed_indexes:?}"),
        ));
    }

    let trigger_rows: Vec<(String, String)> = sqlx::query_as(
        "SELECT name, sql FROM sqlite_master WHERE type = 'trigger' AND sql IS NOT NULL",
    )
    .fetch_all(&mut *conn)
    .await
    .map_err(|err| internal_not_committed("sqlite_catalog_triggers", err.to_string()))?;
    let observed_triggers: BTreeMap<String, String> = trigger_rows.into_iter().collect();
    let expected_triggers = expected_sqlite_triggers();
    if observed_triggers != expected_triggers {
        return Err(internal_not_committed(
            "sqlite_trigger_mismatch",
            "SQLite trigger catalog does not match canonical baseline DDL",
        ));
    }

    Ok(())
}

/// Verifies the permanent PostgreSQL tables, their layout, indexes and fill factors.
pub async fn verify_postgres_catalog(
    conn: &mut PgConnection,
    schema_name: &str,
) -> Result<(), PortError> {
    // BASE TABLE also includes unlogged tables. Keep them in the inventory so
    // that an unexpected table cannot disappear from the schema comparison.
    let tables: Vec<(String, bool)> = sqlx::query_as(
        "SELECT t.table_name, c.relkind='r' AND c.relpersistence='p'
         FROM information_schema.tables t
         JOIN pg_catalog.pg_namespace n ON n.nspname=t.table_schema
         JOIN pg_catalog.pg_class c ON c.relnamespace=n.oid AND c.relname=t.table_name
         WHERE t.table_schema=$1 AND t.table_type='BASE TABLE'",
    )
    .bind(schema_name)
    .fetch_all(&mut *conn)
    .await
    .map_err(|err| internal_not_committed("pg_catalog_tables", err.to_string()))?;

    let observed_tables: BTreeSet<&str> = tables.iter().map(|(name, _)| name.as_str()).collect();
    let mut expected_tables = expected_table_names();
    expected_tables.insert(PROJECTION_SPACE_OWNERS_SPEC.name);
    if observed_tables != expected_tables {
        return Err(DomainError::validation(ValidationReason::InvalidState).into());
    }
    if tables.iter().any(|(_, permanent)| !permanent) {
        return Err(DomainError::validation(ValidationReason::InvalidState).into());
    }

    for spec in CANONICAL_TABLES
        .iter()
        .chain(std::iter::once(&PROJECTION_SPACE_OWNERS_SPEC))
    {
        let col_rows = sqlx::query(
            "SELECT column_name, data_type, is_nullable
             FROM information_schema.columns
             WHERE table_schema = $1 AND table_name = $2
             ORDER BY ordinal_position ASC",
        )
        .bind(schema_name)
        .bind(spec.name)
        .fetch_all(&mut *conn)
        .await
        .map_err(|err| internal_not_committed("pg_table_columns", err.to_string()))?;

        if col_rows.len() != spec.columns.len() {
            return Err(DomainError::validation(ValidationReason::InvalidState).into());
        }

        for (col_row, col_spec) in col_rows.iter().zip(spec.columns.iter()) {
            let name: String = col_row.get("column_name");
            let data_type: String = col_row.get("data_type");
            let is_nullable_raw: String = col_row.get("is_nullable");
            if name != col_spec.name {
                return Err(DomainError::validation(ValidationReason::InvalidState).into());
            }
            let type_ok = data_type == manifest::expected_pg_column_type(spec.name, col_spec);
            if !type_ok {
                return Err(DomainError::validation(ValidationReason::InvalidState).into());
            }
            let is_nullable = is_nullable_raw == "YES";
            if is_nullable != col_spec.nullable {
                return Err(DomainError::validation(ValidationReason::InvalidState).into());
            }
        }
    }

    // Verify primary keys (key columns only, valid & ready, no INCLUDE) and
    // all explicit non-PK indexes in two bounded catalog queries.
    let pk_rows = fetch_postgres_primary_keys(conn, Some(schema_name))
        .await
        .map_err(|err| internal_not_committed("pg_table_pk", err.to_string()))?;
    check_postgres_primary_keys(&pk_rows)?;
    let idx_rows = fetch_postgres_indexes(conn, Some(schema_name))
        .await
        .map_err(|err| internal_not_committed("pg_catalog_indexes", err.to_string()))?;
    check_postgres_indexes(&idx_rows)?;

    // Verify HOT-friendly fillfactor settings on spaces and note_heads.
    for (relname, expected_opt) in [("spaces", "fillfactor=70"), ("note_heads", "fillfactor=80")] {
        let reloptions: Option<Vec<String>> = sqlx::query_scalar(
            "SELECT c.reloptions
             FROM pg_class c
             JOIN pg_namespace n ON n.oid = c.relnamespace
             WHERE n.nspname = $1 AND c.relname = $2",
        )
        .bind(schema_name)
        .bind(relname)
        .fetch_one(&mut *conn)
        .await
        .map_err(|err| internal_not_committed("pg_table_reloptions", err.to_string()))?;

        let has_expected = reloptions
            .unwrap_or_default()
            .iter()
            .any(|opt| opt == expected_opt);
        if !has_expected {
            return Err(DomainError::validation(ValidationReason::InvalidState).into());
        }
    }

    #[derive(sqlx::FromRow)]
    struct PgTriggerRow {
        relname: String,
        tgname: String,
        func_schema: String,
        proname: String,
        tgenabled: String,
        tgnargs: i16,
        lanname: String,
        prosecdef: bool,
        provolatile: String,
        proconfig: Option<Vec<String>>,
        prosrc: String,
        tgdef: String,
        quoted_schema: String,
    }

    const EXPECTED_PG_TRIGGERS: &[(&str, &str, &str, &str, Option<&str>)] = &[
        (
            "chat_entries",
            "archive_privacy_chat_entries",
            "notarium_bump_archive_privacy",
            "AFTER UPDATE OF kind, checkpoint_stale, ext_space_tainted",
            Some(
                "(((old.kind <> 'redacted'::text) AND (new.kind = 'redacted'::text)) OR ((old.checkpoint_stale = 0) AND (new.checkpoint_stale <> 0)) OR ((old.ext_space_tainted = 0) AND (new.ext_space_tainted <> 0)))",
            ),
        ),
        (
            "chat_threads",
            "archive_cut_chat_threads",
            "notarium_archive_copy_chat_threads",
            "BEFORE DELETE OR UPDATE OF owner_id, kind, title, project_folder_id, ext_space_tainted_mask, head_leaf_seq, next_entry_seq",
            None,
        ),
        (
            "chat_threads",
            "archive_privacy_chat_threads",
            "notarium_bump_archive_privacy",
            "AFTER UPDATE OF ext_space_tainted_mask, project_folder_id, kind, owner_id",
            Some(
                "((old.ext_space_tainted_mask <> new.ext_space_tainted_mask) OR (old.kind <> new.kind) OR (old.owner_id <> new.owner_id) OR (COALESCE(old.project_folder_id, ''::text) <> COALESCE(new.project_folder_id, ''::text)))",
            ),
        ),
        (
            "folder_heads",
            "archive_cut_folder_heads",
            "notarium_archive_copy_folder_heads",
            "BEFORE DELETE OR UPDATE OF parent_folder_id, is_root, slug, lifecycle_state",
            None,
        ),
        (
            "folder_heads",
            "archive_privacy_folder_heads",
            "notarium_bump_archive_privacy",
            "AFTER UPDATE OF lifecycle_state",
            Some(
                "((old.lifecycle_state = 'active'::text) AND (new.lifecycle_state <> 'active'::text))",
            ),
        ),
        (
            "note_heads",
            "archive_cut_note_heads",
            "notarium_archive_copy_note_heads",
            "BEFORE DELETE OR UPDATE OF parent_folder_id, slug, doc_class, content_blake3, lifecycle_state",
            None,
        ),
        (
            "note_heads",
            "archive_privacy_note_heads",
            "notarium_bump_archive_privacy",
            "AFTER UPDATE OF lifecycle_state, doc_class, visibility_mask",
            Some(
                "(((old.lifecycle_state <> 'purged'::text) AND (new.lifecycle_state = 'purged'::text)) OR ((old.lifecycle_state = 'active'::text) AND ((new.lifecycle_state <> 'active'::text) OR (old.doc_class <> new.doc_class) OR (old.visibility_mask <> new.visibility_mask))))",
            ),
        ),
        (
            "spaces",
            "archive_privacy_spaces",
            "notarium_bump_archive_privacy",
            "AFTER UPDATE OF lifecycle_state, history_incarnation",
            Some(
                "(((old.lifecycle_state = 'active'::text) AND (new.lifecycle_state <> 'active'::text)) OR (old.history_incarnation <> new.history_incarnation))",
            ),
        ),
    ];
    let expected_fn_bodies = expected_postgres_trigger_functions();
    let trigger_rows: Vec<PgTriggerRow> = sqlx::query_as(
        "SELECT c.relname, t.tgname, pn.nspname AS func_schema, p.proname,
                t.tgenabled::text AS tgenabled, t.tgnargs, l.lanname,
                p.prosecdef, p.provolatile::text AS provolatile, p.proconfig, p.prosrc,
                pg_catalog.pg_get_triggerdef(t.oid) AS tgdef,
                pg_catalog.quote_ident($1) AS quoted_schema
         FROM pg_catalog.pg_trigger t
         JOIN pg_catalog.pg_class c ON c.oid = t.tgrelid
         JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace
         JOIN pg_catalog.pg_proc p ON p.oid = t.tgfoid
         JOIN pg_catalog.pg_namespace pn ON pn.oid = p.pronamespace
         JOIN pg_catalog.pg_language l ON l.oid = p.prolang
         WHERE n.nspname = $1 AND NOT t.tgisinternal
         ORDER BY c.relname, t.tgname",
    )
    .bind(schema_name)
    .fetch_all(&mut *conn)
    .await
    .map_err(|err| internal_not_committed("pg_catalog_triggers", err.to_string()))?;
    if trigger_rows.len() != EXPECTED_PG_TRIGGERS.len() {
        return Err(DomainError::validation(ValidationReason::InvalidState).into());
    }
    for (row, (exp_t, exp_tg, exp_fn, exp_events, exp_when)) in
        trigger_rows.iter().zip(EXPECTED_PG_TRIGGERS.iter())
    {
        let body_matches = expected_fn_bodies
            .get(*exp_fn)
            .is_some_and(|expected| row.prosrc.trim() == expected.as_str());
        let expected_search_path = format!("search_path={}", row.quoted_schema);
        let config_matches = row
            .proconfig
            .as_deref()
            .is_some_and(|cfg| cfg == [expected_search_path.as_str()]);
        let when_fragment = exp_when.map_or_else(String::new, |cond| format!("WHEN ({cond}) "));
        let qualified_table = format!("{}.{exp_t}", row.quoted_schema);
        let qualified_fn = format!("{}.{exp_fn}", row.quoted_schema);
        let def_matches = [*exp_fn, qualified_fn.as_str()].iter().any(|fn_ref| {
            let expected_def = format!(
                "CREATE TRIGGER {exp_tg} {exp_events} ON {qualified_table} FOR EACH ROW {when_fragment}EXECUTE FUNCTION {fn_ref}()"
            );
            row.tgdef == expected_def
        });
        if row.relname != *exp_t
            || row.tgname != *exp_tg
            || row.func_schema != schema_name
            || row.proname != *exp_fn
            || row.tgenabled != "O"
            || row.tgnargs != 0
            || row.lanname != "plpgsql"
            || row.prosecdef
            || row.provolatile != "v"
            || !config_matches
            || !body_matches
            || !def_matches
        {
            return Err(DomainError::validation(ValidationReason::InvalidState).into());
        }
    }

    Ok(())
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct ExpectedPgIndex {
    table: String,
    unique: bool,
    normalized_def: String,
}

fn expected_postgres_indexes() -> &'static BTreeMap<String, ExpectedPgIndex> {
    static EXPECTED: std::sync::LazyLock<BTreeMap<String, ExpectedPgIndex>> =
        std::sync::LazyLock::new(|| {
            let mut map = BTreeMap::new();
            for stmt in split_sql_statements(POSTGRES_BASELINE_DDL) {
                let (unique, rest) = if let Some(r) = stmt.strip_prefix("CREATE UNIQUE INDEX ") {
                    (true, r)
                } else if let Some(r) = stmt.strip_prefix("CREATE INDEX ") {
                    (false, r)
                } else {
                    continue;
                };
                let rest = rest.strip_prefix("IF NOT EXISTS ").unwrap_or(rest).trim();
                let mut words = rest.split_ascii_whitespace();
                let name = words
                    .next()
                    .expect("baseline index must have a name")
                    .to_owned();
                let on_kw = words.next().expect("baseline index must have ON");
                assert!(on_kw.eq_ignore_ascii_case("ON"));
                let table_tok = words.next().expect("baseline index must have a table");
                let table = table_tok
                    .split_once('(')
                    .map_or(table_tok, |(t, _)| t)
                    .to_owned();
                let normalized_def = normalize_pg_indexdef(&stmt, None);
                let prev = map.insert(
                    name,
                    ExpectedPgIndex {
                        table,
                        unique,
                        normalized_def,
                    },
                );
                assert!(prev.is_none(), "duplicate baseline index definition");
            }
            map
        });
    &EXPECTED
}

/// Canonicalizes a PostgreSQL `CREATE [UNIQUE] INDEX` definition (from either
/// `POSTGRES_BASELINE_DDL` or `pg_get_indexdef`) into a uniform token sequence
/// preserving table, uniqueness, key/include columns, sort order, collations,
/// expressions, and `WHERE` predicate precedence.
fn normalize_pg_indexdef(raw: &str, quoted_schema: Option<&str>) -> String {
    #[derive(Clone, Debug, Eq, PartialEq)]
    enum Tok {
        Word(String),
        Quote(String),
        LParen,
        RParen,
        LBracket,
        RBracket,
        Comma,
        Op(String),
    }

    // 1. Lex into SQL tokens while preserving string and quoted-identifier literals.
    let mut tokens: Vec<Tok> = Vec::new();
    let bytes = raw.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        if b.is_ascii_whitespace() {
            i += 1;
            continue;
        }
        if b == b'\'' || b == b'"' {
            let quote = b;
            let start = i;
            i += 1;
            while i < bytes.len() {
                if bytes[i] == quote {
                    if bytes.get(i + 1) == Some(&quote) {
                        i += 2;
                        continue;
                    }
                    i += 1;
                    break;
                }
                i += 1;
            }
            let lit = raw[start..i].to_owned();
            tokens.push(Tok::Quote(lit));
            continue;
        }
        match b {
            b'(' => {
                tokens.push(Tok::LParen);
                i += 1;
            }
            b')' => {
                tokens.push(Tok::RParen);
                i += 1;
            }
            b'[' => {
                tokens.push(Tok::LBracket);
                i += 1;
            }
            b']' => {
                tokens.push(Tok::RBracket);
                i += 1;
            }
            b',' => {
                tokens.push(Tok::Comma);
                i += 1;
            }
            b':' if bytes.get(i + 1) == Some(&b':') => {
                // PostgreSQL's `pg_get_indexdef` annotates single-quoted string
                // literals with `::text`. Skip only that exact literal cast so any
                // explicit type cast on a column or expression causes a mismatch.
                let after_cast = raw[i + 2..].trim_start();
                let literal_text_cast = matches!(tokens.last(), Some(Tok::Quote(q)) if q.starts_with('\''))
                    && after_cast.starts_with("text")
                    && !after_cast
                        .as_bytes()
                        .get(4)
                        .is_some_and(|b| b.is_ascii_alphanumeric() || *b == b'_' || *b == b'[');
                if literal_text_cast {
                    i = raw.len() - after_cast.len() + 4;
                } else {
                    tokens.push(Tok::Op("::".to_owned()));
                    i += 2;
                }
            }
            b'<' | b'>' | b'=' | b'!' | b'|' | b'~' => {
                let start = i;
                i += 1;
                if i < bytes.len() && matches!(bytes[i], b'=' | b'>' | b'|' | b'~') {
                    i += 1;
                }
                let op = &raw[start..i];
                if op == "~~" {
                    tokens.push(Tok::Word("like".to_owned()));
                } else {
                    tokens.push(Tok::Op(op.to_owned()));
                }
            }
            b'.' => {
                tokens.push(Tok::Op(".".to_owned()));
                i += 1;
            }
            _ => {
                let start = i;
                let ch = raw[i..].chars().next().expect("valid utf-8 boundary");
                i += ch.len_utf8();
                if ch.is_ascii_alphanumeric() || ch == '_' {
                    while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_')
                    {
                        i += 1;
                    }
                }
                tokens.push(Tok::Word(raw[start..i].to_ascii_lowercase()));
            }
        }
    }

    // 2. Strip DDL / pg_get_indexdef syntactic variations:
    //    - `IF NOT EXISTS`
    //    - `<quoted_schema>.` qualifier after `ON`
    //    - `USING btree`
    //    - default `ASC` sort direction
    //    - `= ANY (ARRAY[...])` -> `IN (...)`
    let mut cleaned: Vec<Tok> = Vec::with_capacity(tokens.len());
    let mut k = 0;
    while k < tokens.len() {
        if matches!(
            (&tokens[k], tokens.get(k + 1), tokens.get(k + 2)),
            (Tok::Word(a), Some(Tok::Word(b)), Some(Tok::Word(c)))
                if a == "if" && b == "not" && c == "exists"
        ) {
            k += 3;
            continue;
        }
        if matches!(
            (&tokens[k], tokens.get(k + 1)),
            (Tok::Word(a), Some(Tok::Word(b))) if a == "using" && b == "btree"
        ) {
            k += 2;
            continue;
        }
        if matches!(&tokens[k], Tok::Word(w) if w == "asc") {
            k += 1;
            continue;
        }
        if let Some(qs) = quoted_schema
            && matches!(cleaned.last(), Some(Tok::Word(w)) if w == "on")
            && matches!(tokens.get(k + 1), Some(Tok::Op(op)) if op == ".")
        {
            let matches_schema = match &tokens[k] {
                Tok::Word(w) => w.as_str() == qs,
                Tok::Quote(q) => q.as_str() == qs,
                _ => false,
            };
            if matches_schema {
                k += 2;
                continue;
            }
        }
        if matches!(
            (
                &tokens[k],
                tokens.get(k + 1),
                tokens.get(k + 2),
                tokens.get(k + 3),
                tokens.get(k + 4),
            ),
            (
                Tok::Op(eq),
                Some(Tok::Word(any_kw)),
                Some(Tok::LParen),
                Some(Tok::Word(arr_kw)),
                Some(Tok::LBracket),
            ) if eq == "=" && any_kw == "any" && arr_kw == "array"
        ) {
            cleaned.push(Tok::Word("in".to_owned()));
            cleaned.push(Tok::LParen);
            k += 5;
            while k < tokens.len() && tokens[k] != Tok::RBracket {
                cleaned.push(tokens[k].clone());
                k += 1;
            }
            if k < tokens.len() && tokens[k] == Tok::RBracket {
                k += 1;
            }
            if k < tokens.len() && tokens[k] == Tok::RParen {
                k += 1;
            }
            cleaned.push(Tok::RParen);
            continue;
        }
        cleaned.push(tokens[k].clone());
        k += 1;
    }

    // 3. Unwrap redundant grouping parens added by PostgreSQL's decompiler
    //    (e.g. `(a = 1)`, `((a || b) || c)`, `WHERE (...)`, `(substr(...) COLLATE "C")`)
    //    while keeping parens for function calls, column lists, `IN (...)`, and
    //    boolean precedence groups containing `AND`/`OR`.
    fn strip_redundant_parens(toks: &[Tok]) -> Vec<Tok> {
        let mut out: Vec<Tok> = Vec::with_capacity(toks.len());
        let mut idx = 0;
        while idx < toks.len() {
            if toks[idx] != Tok::LParen {
                out.push(toks[idx].clone());
                idx += 1;
                continue;
            }
            let mut depth = 1usize;
            let mut end = idx + 1;
            while end < toks.len() && depth > 0 {
                match toks[end] {
                    Tok::LParen => depth += 1,
                    Tok::RParen => depth -= 1,
                    _ => {}
                }
                end += 1;
            }
            let inner = strip_redundant_parens(&toks[idx + 1..end - 1]);
            let prev_is_where = matches!(out.last(), Some(Tok::Word(w)) if w == "where");
            let is_full_where_wrap = prev_is_where && end == toks.len();
            let prev_is_call_or_list = matches!(
                out.last(),
                Some(Tok::Word(w))
                    if !matches!(w.as_str(), "and" | "or" | "not" | "where" | "on")
            );
            let has_top_bool = {
                let mut d = 0usize;
                let mut found = false;
                for t in &inner {
                    match t {
                        Tok::LParen => d += 1,
                        Tok::RParen => d = d.saturating_sub(1),
                        Tok::Word(w) if d == 0 && (w == "and" || w == "or") => {
                            found = true;
                            break;
                        }
                        _ => {}
                    }
                }
                found
            };
            let is_single_ident = inner.len() == 1 && matches!(inner[0], Tok::Word(_));
            let keep =
                prev_is_call_or_list || is_single_ident || (has_top_bool && !is_full_where_wrap);
            if keep {
                out.push(Tok::LParen);
                out.extend(inner);
                out.push(Tok::RParen);
            } else {
                out.extend(inner);
            }
            idx = end;
        }
        out
    }

    let final_toks = strip_redundant_parens(&cleaned);
    let mut rendered = String::new();
    for tok in final_toks {
        if !rendered.is_empty() {
            rendered.push(' ');
        }
        match tok {
            Tok::Word(w) | Tok::Quote(w) | Tok::Op(w) => rendered.push_str(&w),
            Tok::LParen => rendered.push('('),
            Tok::RParen => rendered.push(')'),
            Tok::LBracket => rendered.push('['),
            Tok::RBracket => rendered.push(']'),
            Tok::Comma => rendered.push(','),
        }
    }
    rendered
}

#[derive(sqlx::FromRow)]
pub(crate) struct PgIndexRow {
    table_name: String,
    index_name: String,
    is_unique: bool,
    is_valid: bool,
    is_ready: bool,
    am_name: String,
    index_def: String,
    quoted_schema: String,
}

/// Fetch all explicit non-PK PostgreSQL indexes in one bounded `pg_catalog` query.
pub(crate) async fn fetch_postgres_indexes(
    conn: &mut PgConnection,
    schema_name: Option<&str>,
) -> Result<Vec<PgIndexRow>, sqlx::Error> {
    let expected = expected_postgres_indexes();
    sqlx::query_as(
        "SELECT ct.relname::text AS table_name,
                ci.relname::text AS index_name,
                i.indisunique AS is_unique,
                i.indisvalid AS is_valid,
                i.indisready AS is_ready,
                am.amname::text AS am_name,
                pg_catalog.pg_get_indexdef(ci.oid) AS index_def,
                pg_catalog.quote_ident(n.nspname) AS quoted_schema
         FROM pg_catalog.pg_index i
         JOIN pg_catalog.pg_class ct ON ct.oid = i.indrelid
         JOIN pg_catalog.pg_class ci ON ci.oid = i.indexrelid
         JOIN pg_catalog.pg_namespace n ON n.oid = ct.relnamespace
         JOIN pg_catalog.pg_am am ON am.oid = ci.relam
         WHERE n.nspname = COALESCE($1, current_schema())
           AND NOT i.indisprimary
         ORDER BY ci.relname
         LIMIT $2",
    )
    .bind(schema_name)
    .bind((expected.len() + 1) as i64)
    .persistent(false)
    .fetch_all(&mut *conn)
    .await
}

/// Validate fetched PostgreSQL non-PK indexes against `POSTGRES_BASELINE_DDL`.
pub(crate) fn check_postgres_indexes(rows: &[PgIndexRow]) -> Result<(), PortError> {
    let expected = expected_postgres_indexes();
    if rows.len() != expected.len() {
        return Err(DomainError::validation(ValidationReason::InvalidState).into());
    }
    for row in rows {
        let Some(exp) = expected.get(&row.index_name) else {
            return Err(DomainError::validation(ValidationReason::InvalidState).into());
        };
        if row.table_name != exp.table
            || row.is_unique != exp.unique
            || !row.is_valid
            || !row.is_ready
            || row.am_name != "btree"
            || normalize_pg_indexdef(&row.index_def, Some(&row.quoted_schema)) != exp.normalized_def
        {
            return Err(DomainError::validation(ValidationReason::InvalidState).into());
        }
    }
    Ok(())
}

/// Fetch all primary key columns across `CANONICAL_TABLES` and
/// `projection_space_owners` in one bounded `pg_catalog` query, requiring
/// valid, ready PK indexes without `INCLUDE` columns (`indnkeyatts = indnatts`).
pub(crate) async fn fetch_postgres_primary_keys(
    conn: &mut PgConnection,
    schema_name: Option<&str>,
) -> Result<Vec<(String, String)>, sqlx::Error> {
    let expected_pk_cols: usize = CANONICAL_TABLES
        .iter()
        .chain(std::iter::once(&PROJECTION_SPACE_OWNERS_SPEC))
        .map(|table| table.primary_key.len())
        .sum();
    sqlx::query_as(
        "SELECT c.relname::text, a.attname::text
         FROM pg_catalog.pg_index i
         JOIN pg_catalog.pg_class c ON c.oid = i.indrelid
         JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace
         JOIN unnest(i.indkey) WITH ORDINALITY AS k(attnum, ord) ON true
         JOIN pg_catalog.pg_attribute a ON a.attrelid = c.oid AND a.attnum = k.attnum
         WHERE n.nspname = COALESCE($1, current_schema())
           AND i.indisprimary
           AND i.indisvalid
           AND i.indisready
           AND i.indnkeyatts = i.indnatts
         ORDER BY c.relname, k.ord ASC
         LIMIT $2",
    )
    .bind(schema_name)
    .bind((expected_pk_cols + 1) as i64)
    .persistent(false)
    .fetch_all(&mut *conn)
    .await
}

/// Validate fetched PostgreSQL primary key columns against `CANONICAL_TABLES`
/// and `PROJECTION_SPACE_OWNERS_SPEC`.
pub(crate) fn check_postgres_primary_keys(rows: &[(String, String)]) -> Result<(), PortError> {
    let expected_pk_cols: usize = CANONICAL_TABLES
        .iter()
        .chain(std::iter::once(&PROJECTION_SPACE_OWNERS_SPEC))
        .map(|table| table.primary_key.len())
        .sum();
    if rows.len() != expected_pk_cols {
        return Err(DomainError::validation(ValidationReason::InvalidState).into());
    }
    let mut observed: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
    for (table, col) in rows {
        observed
            .entry(table.as_str())
            .or_default()
            .push(col.as_str());
    }
    for spec in CANONICAL_TABLES
        .iter()
        .chain(std::iter::once(&PROJECTION_SPACE_OWNERS_SPEC))
    {
        if observed.get(spec.name).map(Vec::as_slice) != Some(spec.primary_key) {
            return Err(DomainError::validation(ValidationReason::InvalidState).into());
        }
    }
    Ok(())
}

fn expected_postgres_trigger_functions() -> BTreeMap<&'static str, String> {
    let mut map = BTreeMap::new();
    for stmt in split_sql_statements(POSTGRES_BASELINE_DDL) {
        let Some(rest) = stmt.strip_prefix("CREATE OR REPLACE FUNCTION ") else {
            continue;
        };
        let Some(paren) = rest.find('(') else {
            continue;
        };
        let name = rest[..paren].trim();
        let Some(start) = rest.find("AS $$") else {
            continue;
        };
        let after = &rest[start + 5..];
        let Some(end) = after.rfind("$$") else {
            continue;
        };
        let expected_name: &'static str = match name {
            "notarium_bump_archive_privacy" => "notarium_bump_archive_privacy",
            "notarium_archive_copy_folder_heads" => "notarium_archive_copy_folder_heads",
            "notarium_archive_copy_note_heads" => "notarium_archive_copy_note_heads",
            "notarium_archive_copy_chat_threads" => "notarium_archive_copy_chat_threads",
            _ => continue,
        };
        map.insert(expected_name, after[..end].trim().to_owned());
    }
    map
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sqlite_baseline_ddl_splits_and_installs_all_triggers() {
        let db = rusqlite::Connection::open_in_memory().unwrap();
        let statements = split_sql_statements(SQLITE_BASELINE_DDL);
        for stmt in &statements {
            db.execute_batch(stmt)
                .unwrap_or_else(|err| panic!("failed statement `{stmt}`: {err}"));
        }
        let expected = expected_sqlite_triggers();
        assert_eq!(expected.len(), 11);
        let mut query = db
            .prepare("SELECT name, sql FROM sqlite_schema WHERE type = 'trigger'")
            .unwrap();
        let observed: BTreeMap<String, String> = query
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert_eq!(observed, expected);
    }

    #[test]
    fn postgres_baseline_ddl_splits_functions_and_triggers_cleanly() {
        let statements = split_sql_statements(POSTGRES_BASELINE_DDL);
        let functions = statements
            .iter()
            .filter(|s| s.starts_with("CREATE OR REPLACE FUNCTION "))
            .count();
        let triggers = statements
            .iter()
            .filter(|s| s.starts_with("CREATE OR REPLACE TRIGGER "))
            .count();
        assert_eq!(functions, 4);
        assert_eq!(triggers, 8);
    }

    #[test]
    fn normalize_pg_indexdef_preserves_expression_casts_wrappers_and_utf8() {
        let expected = expected_postgres_indexes();
        let slug_exp = &expected["uq_spaces_slug_fold"].normalized_def;
        assert_eq!(
            normalize_pg_indexdef(
                "CREATE UNIQUE INDEX uq_spaces_slug_fold ON v1_canonical.spaces USING btree (slug_fold)",
                Some("v1_canonical"),
            ),
            *slug_exp
        );
        // Unquoted non-ASCII UTF-8 identifiers must not panic and must fail comparison.
        assert_ne!(
            normalize_pg_indexdef(
                "CREATE UNIQUE INDEX uq_spaces_slug_fold ON v1_canonical.spaces USING btree (café(slug_fold))",
                Some("v1_canonical"),
            ),
            *slug_exp
        );
        // Explicit casts on columns and expression wrappers `((col))` must fail comparison.
        assert_ne!(
            normalize_pg_indexdef(
                "CREATE UNIQUE INDEX uq_spaces_slug_fold ON v1_canonical.spaces USING btree (((slug_fold)::name))",
                Some("v1_canonical"),
            ),
            *slug_exp
        );
        assert_ne!(
            normalize_pg_indexdef(
                "CREATE UNIQUE INDEX uq_spaces_slug_fold ON v1_canonical.spaces USING btree ((slug_fold))",
                Some("v1_canonical"),
            ),
            *slug_exp
        );
        // Predicate casts on columns must fail comparison while literal `'...'::text` matches.
        let root_exp = &expected["uq_folder_heads_root"].normalized_def;
        assert_ne!(
            normalize_pg_indexdef(
                "CREATE UNIQUE INDEX uq_folder_heads_root ON v1_canonical.folder_heads USING btree (space_id) WHERE (((is_root)::smallint = 1))",
                Some("v1_canonical"),
            ),
            *root_exp
        );
        // Verify cast preservation independently of extra parentheses around the column.
        let bare_cast = normalize_pg_indexdef(
            "CREATE UNIQUE INDEX uq_folder_heads_root ON v1_canonical.folder_heads USING btree (space_id) WHERE (is_root::smallint = 1)",
            Some("v1_canonical"),
        );
        assert_ne!(bare_cast, *root_exp);
        assert!(bare_cast.contains(":: smallint"), "got {bare_cast}");
        let pub_exp = &expected["uq_blob_publications_active_digest"].normalized_def;
        assert_eq!(
            normalize_pg_indexdef(
                "CREATE UNIQUE INDEX uq_blob_publications_active_digest ON v1_canonical.blob_publications USING btree (space_id, content_blake3) WHERE (state = 'active'::text)",
                Some("v1_canonical"),
            ),
            *pub_exp
        );
    }
}
