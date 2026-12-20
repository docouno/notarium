#![forbid(unsafe_code)]

//! Canonical storage, content-addressed blob persistence, and atomic write-batch runtime.

// Shared fixtures must use the instrumented library in unit tests.
#[cfg(test)]
extern crate self as notarium_canonical;

use std::{future::Future, pin::Pin};

#[cfg(feature = "test-support")]
pub mod test_pause {
    use std::{cell::Cell, future::Future, sync::Arc};
    use tokio::sync::Barrier;

    tokio::task_local! {
        static PAUSE: Cell<Option<Arc<Barrier>>>;
    }

    /// Pause once between transactions so tests can interleave a second operation.
    pub async fn pause_once<T>(barrier: Arc<Barrier>, command: impl Future<Output = T>) -> T {
        PAUSE.scope(Cell::new(Some(barrier)), command).await
    }

    pub(crate) async fn pause() {
        if let Ok(Some(barrier)) = PAUSE.try_with(Cell::take) {
            barrier.wait().await;
            barrier.wait().await;
        }
    }
}

pub mod backup;
pub mod blobs;
mod catalog;
pub mod changes;
pub mod chats;
pub mod codec;
pub mod config;
mod dialect;
pub mod domain;
pub mod peers;
pub mod projection_chat;
pub use projection_chat::{
    ProjectionChatChange, ProjectionChatChangePage, ProjectionChatChangePosition,
    ProjectionChatEntryKey, ProjectionChatHead, ProjectionChatPage, ProjectionChatPosition,
    ProjectionChatRef, ProjectionChatRefLimits, ProjectionChatRefLocator,
};
mod projection_fence;
pub mod projection_read;
pub mod runtime;
pub mod schema;
pub(crate) mod sql_exec;
pub(crate) mod sqlite_fast;
pub mod vault;

#[cfg(test)]
#[path = "../tests/support/mod.rs"]
mod support;
pub mod wal;
pub mod writer;

pub(crate) type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

pub use backup::{
    BackupArtifactEncoding, BackupExporterMemoryStats, DecodedPostgresSpoolTable,
    DecodedPostgresSpoolV1, PostgresSpoolValue, decode_postgres_spool_v1,
};

#[cfg(feature = "test-support")]
pub use catalog::MEMORY_UNDONE_SLOT_SQL;
pub use catalog::memory::fixed_note_id;
pub use changes::{
    BroadcastSignal as SpaceSignal, ChangedNoteSummaryV1, CommittedTargets, EFFECT_CODEC_V1,
    EffectBodyV1, EffectEnvelopeV1, ProjectionCatalogSubscription, StoredAwaitReasonV1,
    build_effect_payload_draft,
};
#[cfg(feature = "test-support")]
pub use chats::OTHER_HUMAN_ON_BRANCH_SQL;
#[cfg(feature = "test-support")]
pub use chats::{
    PG_DESC_COMPACTIONS_DOWNWARD_SQL, SQLITE_DESC_COMPACTIONS_DOWNWARD_SQL,
    SQLITE_READ_CHAT_WIN_SQL,
};
pub use config::{
    BlobBackendConfig, CanonicalConfig, PgConnectConfig, PgTransport, S3AddressingStyle,
    S3BucketMode, S3BucketModePolicy, S3Config, S3Credentials, SqlBackendConfig, WriterConfig,
    default_backup_budget, validate_pg_schema_name,
};
pub use dialect::postgres::build_pg_connect_options;
pub use dialect::{DataRootOwnerLock, sqlite::observe_sqlite_canonical_witness};
pub use domain::{RoomCommandSettlement, RoomFenceTable, SpaceSchemaRevision, UpdateSpaceSchema};
#[cfg(feature = "test-support")]
pub use domain::{
    common::{NOTE_REVISIONS_BATCH_SQLITE_SQL, NOTE_REVISIONS_BATCH_WITH_INC_SQLITE_SQL},
    purge::{
        PURGE_DEL_OVERLAYS_TARGET_PG_SQL, PURGE_DEL_OVERLAYS_TARGET_SQLITE_SQL,
        PURGE_DEL_OVERLAYS_VIEW_PG_SQL, PURGE_DEL_OVERLAYS_VIEW_SQLITE_SQL,
        PURGE_DEL_RANK_REVS_TARGET_PG_SQL, PURGE_DEL_RANK_REVS_TARGET_SQLITE_SQL,
        PURGE_DEL_RANK_REVS_VIEW_PG_SQL, PURGE_DEL_RANK_REVS_VIEW_SQLITE_SQL,
    },
    rollback::{ROLLBACK_ACTIVE_COLLISION_CHECK_SQLITE_SQL, sqlite_rank_removal_delete_sql},
};
#[cfg(any(test, feature = "test-support"))]
pub use peers::AppendCollabUpdate;
pub use peers::{
    ActiveRoomFacts, AppendCollabUpdates, ArchiveJobClass, CheckpointCollabSession,
    ClaimedContentJob, CloseCollabSession, CollabCarrierSettlement, CollabRoomState,
    CollabSessionRecord, CollabSessionSnapshot, CollabSettlementActor, CollabUpdateEntry,
    FenceCollabSession, FencedCollabRecovery, JobCompletionOutcome, NoteCollabAdmission,
    NoteCollabAdmissionMeta, OpenCollabSession, RoomWalEntry,
};
#[cfg(feature = "test-support")]
pub use projection_fence::FenceCensusFixture;
pub use projection_fence::{
    FenceMemoryUsage, LiveDenseLookup, LiveLifecycleFence, LiveNoteStatus, LiveReadPermit,
    LiveSpaceHandle, PreparedPlacementFilter, ProjectionErasures, ProjectionOwnerIdentity,
    ProjectionOwnerWitness, ProjectionRedactedEntry, StoppedProjectionOwner,
};
#[cfg(feature = "test-support")]
pub use projection_read::{PROJECTION_RANKS_BATCH_PG_SQL, PROJECTION_RANKS_BATCH_SQLITE_SQL};
pub use runtime::{
    CanonicalRuntime, CanonicalStore, CreateFolderSpec, CreateSpaceSpec, DirectoryIdentity,
    SpaceRecord, StoredRevisionRecord,
};
pub use schema::manifest::{CANONICAL_SCHEMA_VERSION, CANONICAL_TABLES, manifest_checksum};
pub use wal::WalTelemetrySnapshot;

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use crate::{
        config::validate_pg_schema_name,
        schema::{
            POSTGRES_BASELINE_DDL, SQLITE_BASELINE_DDL,
            manifest::{expected_index_names, expected_table_names},
            split_sql_statements,
        },
    };

    #[test]
    fn package_identity_and_schema_manifest_parity() {
        assert_eq!(env!("CARGO_PKG_NAME"), "notarium-canonical");
        assert!(validate_pg_schema_name("v1_canonical").is_ok());
        assert!(validate_pg_schema_name("test_a1b2c3").is_ok());
        assert!(validate_pg_schema_name("public").is_err());
        assert!(validate_pg_schema_name("test-bad;drop").is_err());

        for (label, ddl) in [
            ("sqlite", SQLITE_BASELINE_DDL),
            ("postgres", POSTGRES_BASELINE_DDL),
        ] {
            let stmts = split_sql_statements(ddl);
            let mut tables = BTreeSet::new();
            let mut indexes = BTreeSet::new();
            let mut triggers = BTreeSet::new();
            let mut functions = BTreeSet::new();
            for stmt in &stmts {
                let upper = stmt.to_ascii_uppercase();
                if let Some(rest) = upper.strip_prefix("CREATE TABLE IF NOT EXISTS ") {
                    let name_len = rest
                        .find(|c: char| c.is_ascii_whitespace() || c == '(')
                        .expect("table name boundary");
                    let raw_rest = &stmt["CREATE TABLE IF NOT EXISTS ".len()..];
                    tables.insert(raw_rest[..name_len].to_owned());
                } else if let Some(rest) = upper
                    .strip_prefix("CREATE UNIQUE INDEX IF NOT EXISTS ")
                    .or_else(|| upper.strip_prefix("CREATE INDEX IF NOT EXISTS "))
                {
                    let prefix_len = stmt.len() - rest.len();
                    let name_len = rest
                        .find(|c: char| c.is_ascii_whitespace())
                        .expect("index name boundary");
                    indexes.insert(stmt[prefix_len..prefix_len + name_len].to_owned());
                } else if let Some(rest) = upper
                    .strip_prefix("CREATE TRIGGER IF NOT EXISTS ")
                    .or_else(|| upper.strip_prefix("CREATE OR REPLACE TRIGGER "))
                {
                    let prefix_len = stmt.len() - rest.len();
                    let name_len = rest
                        .find(|c: char| c.is_ascii_whitespace())
                        .expect("trigger name boundary");
                    triggers.insert(stmt[prefix_len..prefix_len + name_len].to_owned());
                } else if let Some(rest) = upper.strip_prefix("CREATE OR REPLACE FUNCTION ") {
                    let prefix_len = stmt.len() - rest.len();
                    let name_len = rest
                        .find(|c: char| c.is_ascii_whitespace() || c == '(')
                        .expect("function name boundary");
                    functions.insert(stmt[prefix_len..prefix_len + name_len].to_owned());
                } else {
                    panic!("unexpected top-level statement in {label} DDL: {stmt}");
                }
            }
            let expected_tables: BTreeSet<String> = expected_table_names()
                .into_iter()
                .map(str::to_owned)
                .collect();
            let expected_indexes: BTreeSet<String> = expected_index_names()
                .into_iter()
                .map(str::to_owned)
                .collect();
            assert_eq!(
                tables, expected_tables,
                "{label} tables differ from manifest"
            );
            assert_eq!(
                indexes, expected_indexes,
                "{label} indexes differ from manifest"
            );
            if label == "sqlite" {
                assert_eq!(triggers.len(), 11, "sqlite triggers: {triggers:?}");
                assert!(functions.is_empty());
            } else {
                assert_eq!(triggers.len(), 8, "postgres triggers: {triggers:?}");
                assert_eq!(functions.len(), 4, "postgres functions: {functions:?}");
            }
        }
        assert!(expected_table_names().contains("account_catalog_receipts"));
    }
}
