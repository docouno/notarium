//! Canonical state for a Desktop vault binding. File contents and operations
//! are confined to the vault adapter.

use std::collections::{BTreeMap, BTreeSet};

use notarium_core::{
    classes::DocClass,
    ids::{ContentDigest, FolderId, NoteId, RevisionId, SpaceSeq},
    model::HistoryScope,
    ports::{CreateNote, NoteRevision},
    query::FieldSchema,
};
use serde::{Deserialize, Serialize};

// SQLite and PostgreSQL both use positional dollar parameters in these
// statements. Map affected row counts to the same type for both drivers.
macro_rules! query {
    ($tx:expr, $kind:ident, $sql:expr, $method:ident $(, $arg:expr)* $(,)?) => {{
        match $tx {
            crate::sql_exec::BackendConn::Sqlite(conn) =>
                sqlx::$kind($sql)$(.bind($arg))*.$method(&mut **conn)
                    .await
                    .map_err(|err| crate::codec::sql_not_committed("vault_query", err)),
            crate::sql_exec::BackendConn::Postgres(conn) =>
                sqlx::$kind($sql)$(.bind($arg))*.$method(&mut **conn)
                    .await
                    .map_err(|err| crate::runtime::pg_read_error("vault_query", err)),
        }
    }};
}

macro_rules! execute {
    ($tx:expr, $sql:expr $(, $arg:expr)* $(,)?) => {{
        match $tx {
            crate::sql_exec::BackendConn::Sqlite(conn) =>
                sqlx::query($sql)$(.bind($arg))*.execute(&mut **conn)
                    .await
                    .map(|r| r.rows_affected())
                    .map_err(|err| crate::codec::sql_not_committed("vault_update", err)),
            crate::sql_exec::BackendConn::Postgres(conn) =>
                sqlx::query($sql)$(.bind($arg))*.execute(&mut **conn)
                    .await
                    .map(|r| r.rows_affected())
                    .map_err(|err| crate::codec::sql_not_committed("vault_update", err)),
        }
    }};
}

mod content;
mod folders;
mod storage;

pub(crate) use content::VaultWrite;
pub(crate) use content::require_vault_note_ancestors_tx;
#[cfg(feature = "test-support")]
pub use content::{
    PG_VAULT_FOLDER_CHILDREN_SQL, PG_VAULT_FOLDER_NOTES_SQL, SQLITE_VAULT_FOLDER_CHILDREN_SQL,
    SQLITE_VAULT_FOLDER_NOTES_SQL,
};
pub use notarium_core::ports::VaultFileStamp;
pub use storage::{
    MAX_RELATIVE_PATH_BYTES, check_vault_ancestors, parse_vault_ancestors_json, validate_vault_path,
};
pub(crate) use storage::{
    active_binding_tx, check_write_actor, handoff_purged_note_tx, observation_changed,
    require_active_binding_tx, upsert_observation_tx,
};

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VaultBinding {
    pub scope: HistoryScope,
    pub generation: ContentDigest,
    pub root_identity: ContentDigest,
    pub cursor: SpaceSeq,
}

/// The adapter supplies the actual relative path and its volume comparison key.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VaultPath {
    pub relative: String,
    pub key: String,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VaultObservation {
    pub note: NoteId,
    /// Last canonical base known to the file. A pending room merge can leave
    /// this at the prior revision while `file` records the accepted disk edit.
    pub revision: RevisionId,
    pub path: VaultPath,
    /// Active non-root ancestor folders (shallowest to deepest) when this
    /// observation was bound; length matches the parent directory depth of `path`.
    pub ancestors: Vec<FolderId>,
    pub file: VaultFileStamp,
    pub carrier_digest: ContentDigest,
}

/// The minimum evidence needed to withdraw a retired publication or hand its
/// name to the encrypted successor. The old note's carrier is never retained.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VaultHandoff {
    pub old_note: NoteId,
    #[serde(deserialize_with = "notarium_core::ports::control::deserialize_required_option")]
    pub new_note: Option<NoteRevision>,
    pub observation: VaultObservation,
    pub purge_seq: SpaceSeq,
}

#[derive(Clone, Debug)]
pub struct VaultImport {
    pub create: CreateNote,
    pub claimed_note: Option<NoteId>,
    /// Journal witnesses are independent of the editable identity header.
    pub displaced_owners: BTreeSet<NoteId>,
    pub path: VaultPath,
    pub file: VaultFileStamp,
}

pub struct VaultNote {
    pub note: NoteRevision,
    pub class: DocClass,
    pub parent: FolderId,
    pub ancestors: Vec<FolderId>,
    pub folders: Vec<String>,
    pub slug: String,
    pub carrier: String,
    pub carrier_digest: ContentDigest,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VaultNoteHead {
    pub class: DocClass,
    pub revision: RevisionId,
    pub folder_path: String,
    pub ancestors: Vec<FolderId>,
    pub slug: String,
    pub folder_page: bool,
    pub writable: bool,
}

/// A live canonical folder at a binding-relative sibling name.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct VaultFolder {
    pub id: FolderId,
    pub parent: FolderId,
    pub name: String,
    pub revision: RevisionId,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct VaultSchema {
    pub revision: RevisionId,
    pub fingerprint: ContentDigest,
    pub fields: BTreeMap<String, FieldSchema>,
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use notarium_core::error::{CommitEffect, PortError};
    use sqlx::{Connection as _, SqliteConnection, sqlite::SqliteConnectOptions};

    use crate::sql_exec::BackendConn;

    #[tokio::test]
    async fn vault_sql_macros_classify_sqlite_busy_as_unavailable_not_internal() {
        let id = crate::codec::csprng_16().unwrap();
        let dir = std::env::temp_dir().join(format!("notarium-vault-sql-err-{}", hex::encode(id)));
        std::fs::create_dir_all(&dir).unwrap();
        let db_path = dir.join("busy.sqlite");

        let options = SqliteConnectOptions::new()
            .filename(&db_path)
            .create_if_missing(true)
            .busy_timeout(Duration::ZERO);
        let mut conn = SqliteConnection::connect_with(&options).await.unwrap();
        let mode: String = sqlx::query_scalar("PRAGMA journal_mode = DELETE")
            .fetch_one(&mut conn)
            .await
            .unwrap();
        assert_eq!(mode, "delete");
        sqlx::query("CREATE TABLE probe (id INTEGER PRIMARY KEY)")
            .execute(&mut conn)
            .await
            .unwrap();

        let blocker = rusqlite::Connection::open(&db_path).unwrap();
        blocker
            .execute_batch("BEGIN EXCLUSIVE; INSERT INTO probe (id) VALUES (1);")
            .unwrap();

        let mut backend = BackendConn::Sqlite(&mut conn);
        let read_err: Result<Option<i64>, PortError> = query!(
            &mut backend,
            query_scalar,
            "SELECT id FROM probe LIMIT 1",
            fetch_optional
        );
        assert!(
            matches!(
                read_err,
                Err(PortError::Unavailable(ref failure))
                    if failure.effect() == CommitEffect::NotCommitted
            ),
            "expected Unavailable(NotCommitted) on SQLITE_BUSY query, got {read_err:?}"
        );
        let write_err: Result<u64, PortError> =
            execute!(&mut backend, "INSERT INTO probe (id) VALUES (2)");
        assert!(
            matches!(
                write_err,
                Err(PortError::Unavailable(ref failure))
                    if failure.effect() == CommitEffect::NotCommitted
            ),
            "expected Unavailable(NotCommitted) on SQLITE_BUSY execute, got {write_err:?}"
        );

        drop(blocker);

        let schema_read_err: Result<Option<i64>, PortError> = query!(
            &mut backend,
            query_scalar,
            "SELECT id FROM missing_vault_probe_table LIMIT 1",
            fetch_optional
        );
        assert!(
            matches!(
                schema_read_err,
                Err(PortError::Internal(ref failure))
                    if failure.effect() == CommitEffect::NotCommitted
            ),
            "expected Internal(NotCommitted) on non-transient query error, got {schema_read_err:?}"
        );
        let schema_write_err: Result<u64, PortError> = execute!(
            &mut backend,
            "INSERT INTO missing_vault_probe_table (id) VALUES (1)"
        );
        assert!(
            matches!(
                schema_write_err,
                Err(PortError::Internal(ref failure))
                    if failure.effect() == CommitEffect::NotCommitted
            ),
            "expected Internal(NotCommitted) on non-transient execute error, got {schema_write_err:?}"
        );

        drop(conn);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn vault_sql_macros_classify_postgres_cancel_and_schema_errors() {
        let mut pg = crate::support::StorageTestFixtures::load_required()
            .open_raw_pg()
            .await;
        sqlx::query("SET statement_timeout = '10ms'")
            .execute(&mut pg)
            .await
            .unwrap();

        let mut backend = BackendConn::Postgres(&mut pg);
        let read_err: Result<Option<i64>, PortError> = query!(
            &mut backend,
            query_scalar,
            "SELECT 1::bigint FROM pg_sleep(2)",
            fetch_optional
        );
        assert!(
            matches!(
                read_err,
                Err(PortError::DeadlineExceeded(ref failure))
                    if failure.effect() == CommitEffect::NotCommitted
            ),
            "expected DeadlineExceeded(NotCommitted) on PostgreSQL statement_timeout query, got {read_err:?}"
        );
        let write_err: Result<u64, PortError> = execute!(&mut backend, "SELECT pg_sleep(2)");
        assert!(
            matches!(
                write_err,
                Err(PortError::DeadlineExceeded(ref failure))
                    if failure.effect() == CommitEffect::NotCommitted
            ),
            "expected DeadlineExceeded(NotCommitted) on PostgreSQL statement_timeout execute, got {write_err:?}"
        );

        sqlx::query("RESET statement_timeout")
            .execute(&mut pg)
            .await
            .unwrap();
        let mut backend = BackendConn::Postgres(&mut pg);
        let schema_read_err: Result<Option<i64>, PortError> = query!(
            &mut backend,
            query_scalar,
            "SELECT id FROM missing_vault_probe_table LIMIT 1",
            fetch_optional
        );
        assert!(
            matches!(
                schema_read_err,
                Err(PortError::Internal(ref failure))
                    if failure.effect() == CommitEffect::NotCommitted
            ),
            "expected Internal(NotCommitted) on non-transient PostgreSQL query error, got {schema_read_err:?}"
        );
        let schema_write_err: Result<u64, PortError> = execute!(
            &mut backend,
            "INSERT INTO missing_vault_probe_table (id) VALUES (1)"
        );
        assert!(
            matches!(
                schema_write_err,
                Err(PortError::Internal(ref failure))
                    if failure.effect() == CommitEffect::NotCommitted
            ),
            "expected Internal(NotCommitted) on non-transient PostgreSQL execute error, got {schema_write_err:?}"
        );

        let _ = pg.close().await;
    }
}
