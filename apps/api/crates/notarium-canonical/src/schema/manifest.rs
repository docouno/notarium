use std::{collections::BTreeSet, sync::LazyLock};

use notarium_core::ids::ContentDigest;

pub const CANONICAL_SCHEMA_VERSION: u32 = 1;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum LogicalColKind {
    Int,
    Text,
    Bytes,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ColumnSpec {
    pub name: &'static str,
    pub kind: LogicalColKind,
    pub nullable: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum HistoryIncarnationPolicy {
    /// Table has no `history_incarnation` column.
    None,
    /// Physical vault evidence stays tied to the original history until explicit rebinding.
    PreserveOnRestore,
    /// Authoritative `spaces` root updated together with `active_epoch` on restore.
    SpaceRoot,
    /// Space-scoped history table rebound to the new `history_incarnation` on restore.
    RebindOnRestore,
    /// Clear ephemeral job uploads and idempotency receipts on history rotation.
    DeleteOnRestore,
    /// Active hold table (`backup_holds`) verified empty before cursor rotation.
    MustBeEmptyOnRestore,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct TableSpec {
    pub name: &'static str,
    pub primary_key: &'static [&'static str],
    pub columns: &'static [ColumnSpec],
    pub indexes: &'static [&'static str],
    pub history_incarnation: HistoryIncarnationPolicy,
}

const fn col(name: &'static str, kind: LogicalColKind, nullable: bool) -> ColumnSpec {
    ColumnSpec {
        name,
        kind,
        nullable,
    }
}

use LogicalColKind::{Bytes, Int, Text};

pub const CANONICAL_TABLES: &[TableSpec] = &[
    TableSpec {
        name: "schema_meta",
        primary_key: &["singleton_id"],
        columns: &[
            col("singleton_id", Int, false),
            col("schema_version", Int, false),
            col("epoch_version", Int, false),
            col("installation_id", Text, false),
            col("migration_state", Text, false),
            col("manifest_checksum", Bytes, false),
            col("initialized_at_sec", Int, false),
            col("initialized_at_nsec", Int, false),
            col("updated_at_sec", Int, false),
            col("updated_at_nsec", Int, false),
            col("open_session_id", Text, true),
        ],
        indexes: &[],
        history_incarnation: HistoryIncarnationPolicy::None,
    },
    TableSpec {
        name: "spaces",
        primary_key: &["space_id"],
        columns: &[
            col("space_id", Text, false),
            col("history_incarnation", Bytes, false),
            col("root_folder_id", Text, false),
            col("slug", Text, false),
            col("slug_fold", Text, false),
            col("space_kind", Text, false),
            col("owner_id", Text, false),
            col("lifecycle_state", Text, false),
            col("active_epoch", Int, false),
            col("last_seq", Int, false),
            col("erasure_batch_seq", Int, false),
            col("settings_json", Text, false),
            col("created_at_sec", Int, false),
            col("created_at_nsec", Int, false),
        ],
        indexes: &[
            "uq_spaces_slug_fold",
            "idx_spaces_personal_owner",
            "uq_spaces_active_instance",
        ],
        history_incarnation: HistoryIncarnationPolicy::SpaceRoot,
    },
    TableSpec {
        name: "archive_privacy",
        primary_key: &["space_id"],
        columns: &[col("space_id", Text, false), col("generation", Int, false)],
        indexes: &[],
        history_incarnation: HistoryIncarnationPolicy::None,
    },
    TableSpec {
        name: "folder_heads",
        primary_key: &["space_id", "folder_id"],
        columns: &[
            col("space_id", Text, false),
            col("folder_id", Text, false),
            col("parent_folder_id", Text, true),
            col("is_root", Int, false),
            col("slug", Text, false),
            col("slug_fold", Text, false),
            col("display_name", Text, false),
            col("is_project", Int, false),
            col("project_slug", Text, true),
            col("project_slug_fold", Text, true),
            col("project_archived", Int, false),
            col("project_marked_seq", Int, true),
            col("root_project_display_name", Text, true),
            col("description", Text, true),
            col("cover_note_id", Text, true),
            col("write_lock_json", Text, true),
            col("lifecycle_state", Text, false),
            col("rev_seq", Int, false),
            col("head_rev_id", Text, false),
            col("created_seq", Int, false),
            col("updated_seq", Int, false),
            col("updated_at_sec", Int, false),
            col("updated_at_nsec", Int, false),
        ],
        indexes: &[
            "uq_folder_heads_root",
            "uq_folder_heads_active_sibling",
            "uq_folder_heads_active_project",
            "idx_folder_heads_parent_lifecycle",
            "idx_folder_heads_cover",
            "idx_folder_heads_export_access",
            "idx_folder_heads_active_projects_id",
            "idx_folder_heads_active_projects_archived_id",
            "idx_folder_heads_reserved_ability_dirs",
            "idx_folder_heads_parent_updated",
        ],
        history_incarnation: HistoryIncarnationPolicy::None,
    },
    TableSpec {
        name: "folder_aliases",
        primary_key: &[
            "space_id",
            "old_parent_folder_id",
            "old_slug_fold",
            "created_seq",
            "target_folder_id",
        ],
        columns: &[
            col("space_id", Text, false),
            col("old_parent_folder_id", Text, false),
            col("old_slug_fold", Text, false),
            col("target_folder_id", Text, false),
            col("created_seq", Int, false),
        ],
        indexes: &[
            "idx_folder_aliases_lookup",
            "idx_folder_aliases_projection_seq",
            "idx_folder_aliases_parent_seq",
        ],
        history_incarnation: HistoryIncarnationPolicy::None,
    },
    TableSpec {
        name: "project_aliases",
        primary_key: &[
            "space_id",
            "old_project_slug_fold",
            "target_folder_id",
            "created_seq",
        ],
        columns: &[
            col("space_id", Text, false),
            col("old_project_slug_fold", Text, false),
            col("target_folder_id", Text, false),
            col("created_seq", Int, false),
        ],
        indexes: &[],
        history_incarnation: HistoryIncarnationPolicy::None,
    },
    TableSpec {
        name: "note_heads",
        primary_key: &["space_id", "note_id"],
        columns: &[
            col("space_id", Text, false),
            col("note_id", Text, false),
            col("parent_folder_id", Text, false),
            col("slug", Text, false),
            col("slug_fold", Text, false),
            col("title", Text, false),
            col("title_fold", Text, false),
            col("doc_class", Text, false),
            col("head_rev_id", Text, false),
            col("content_blake3", Bytes, true),
            col("byte_size", Int, false),
            col("lifecycle_state", Text, false),
            col("visibility_mask", Int, false),
            col("settlement_successor_id", Text, true),
            col("created_seq", Int, false),
            col("updated_seq", Int, false),
            col("created_at_sec", Int, false),
            col("created_at_nsec", Int, false),
            col("updated_at_sec", Int, false),
            col("updated_at_nsec", Int, false),
            col("last_actor_id", Text, false),
            col("memory_slot_kind", Text, true),
            col("memory_slot_owner", Text, true),
            col("memory_slot_category", Text, true),
        ],
        indexes: &[
            "uq_note_heads_active_sibling",
            "idx_note_heads_parent_lifecycle",
            "idx_note_heads_active_skills",
            "idx_note_heads_non_user_docs",
            "idx_note_heads_created_seq",
            "idx_note_heads_export_access",
            "idx_note_heads_vault_class",
            "idx_note_heads_keyset",
            "idx_note_heads_space_title_fold",
        ],
        history_incarnation: HistoryIncarnationPolicy::None,
    },
    TableSpec {
        name: "note_aliases",
        primary_key: &[
            "space_id",
            "old_parent_folder_id",
            "old_slug_fold",
            "created_seq",
            "target_note_id",
        ],
        columns: &[
            col("space_id", Text, false),
            col("old_parent_folder_id", Text, false),
            col("old_slug_fold", Text, false),
            col("old_title_norm", Text, false),
            col("target_note_id", Text, false),
            col("created_seq", Int, false),
        ],
        indexes: &[
            "idx_note_aliases_slug_lookup",
            "idx_note_aliases_title_lookup",
            "idx_note_aliases_target",
            "idx_note_aliases_projection_seq",
        ],
        history_incarnation: HistoryIncarnationPolicy::None,
    },
    TableSpec {
        name: "space_field_schemas",
        primary_key: &["space_id", "schema_rev_id"],
        columns: &[
            col("space_id", Text, false),
            col("schema_rev_id", Text, false),
            col("schema_note_id", Text, false),
            col("is_current", Int, false),
            col("descriptor_msgpack", Bytes, false),
            col("descriptor_fingerprint", Bytes, false),
            col("created_seq", Int, false),
            col("visibility_seq", Int, false),
            col("created_at_sec", Int, false),
            col("created_at_nsec", Int, false),
        ],
        indexes: &[
            "uq_space_field_schemas_current",
            "idx_space_field_schemas_vis",
        ],
        history_incarnation: HistoryIncarnationPolicy::None,
    },
    TableSpec {
        name: "space_schema_clears",
        primary_key: &["space_id", "history_incarnation", "clear_seq"],
        columns: &[
            col("space_id", Text, false),
            col("history_incarnation", Bytes, false),
            col("clear_seq", Int, false),
        ],
        indexes: &[],
        history_incarnation: HistoryIncarnationPolicy::RebindOnRestore,
    },
    TableSpec {
        name: "revisions",
        primary_key: &["space_id", "rev_id"],
        columns: &[
            col("space_id", Text, false),
            col("history_incarnation", Bytes, false),
            col("rev_id", Text, false),
            col("entity_type", Text, false),
            col("entity_key", Text, false),
            col("space_seq", Int, false),
            col("visibility_seq", Int, false),
            col("parent_rev_id", Text, true),
            col("their_rev_id", Text, true),
            col("restored_from_rev_id", Text, true),
            col("content_blake3", Bytes, true),
            col("metadata_msgpack", Bytes, false),
            col("patch_meta_json", Text, true),
            col("actor_id", Text, false),
            col("session_id", Text, true),
            col("agent_run_id", Text, true),
            col("quarantine_reason", Text, true),
            col("created_at_sec", Int, false),
            col("created_at_nsec", Int, false),
        ],
        indexes: &[
            "idx_revisions_entity_vis_seq",
            "idx_revisions_note_entity_space_seq",
            "idx_revisions_agent_run",
            "idx_revisions_parent_rev",
            "idx_revisions_projection_rank_key",
            "idx_revisions_projection_rank_target",
        ],
        history_incarnation: HistoryIncarnationPolicy::RebindOnRestore,
    },
    TableSpec {
        name: "revision_purge_fences",
        primary_key: &["space_id", "note_id"],
        columns: &[
            col("space_id", Text, false),
            col("history_incarnation", Bytes, false),
            col("note_id", Text, false),
            col("purge_seq", Int, false),
            col("old_identity_state", Text, false),
            col("successor_note_id", Text, true),
            col("created_at_sec", Int, false),
            col("created_at_nsec", Int, false),
            col("was_project_memory", Int, false),
        ],
        indexes: &["idx_revision_purge_fences_seq"],
        history_incarnation: HistoryIncarnationPolicy::RebindOnRestore,
    },
    TableSpec {
        name: "view_rank_overlays",
        primary_key: &["space_id", "view_note_id", "view_key", "target_note_id"],
        columns: &[
            col("space_id", Text, false),
            col("view_note_id", Text, false),
            col("view_key", Text, false),
            col("target_note_id", Text, false),
            col("group_key_msgpack", Bytes, false),
            col("group_key_hex", Text, false),
            col("sort_rank_lexo", Text, false),
            col("rank_rev_id", Text, false),
            col("placement_revision", Text, false),
            col("placement_actor_id", Text, false),
            col("placement_run_id", Text, true),
            col("updated_seq", Int, false),
        ],
        indexes: &[
            "idx_view_rank_overlays_order",
            "idx_view_rank_overlays_target",
        ],
        history_incarnation: HistoryIncarnationPolicy::None,
    },
    TableSpec {
        name: "blob_catalog",
        primary_key: &["space_id", "content_blake3"],
        columns: &[
            col("space_id", Text, false),
            col("content_blake3", Bytes, false),
            col("raw_size", Int, false),
            col("compressed_size", Int, false),
            col("ref_count", Int, false),
            col("current_publication_id", Text, true),
            col("admission_state", Text, false),
            col("blob_state", Text, false),
            col("touched_at_ms", Int, false),
            col("quarantined_at_ms", Int, true),
        ],
        indexes: &["idx_blob_catalog_zero_ref"],
        history_incarnation: HistoryIncarnationPolicy::None,
    },
    TableSpec {
        name: "blob_publications",
        primary_key: &["space_id", "publication_id"],
        columns: &[
            col("space_id", Text, false),
            col("publication_id", Text, false),
            col("content_blake3", Bytes, false),
            col("owner_epoch", Int, false),
            col("codec", Text, false),
            col("state", Text, false),
            col("manifest_sealed", Int, false),
            col("part_count", Int, false),
            col("raw_size", Int, false),
            col("compressed_size", Int, false),
            col("created_at_ms", Int, false),
            col("updated_at_ms", Int, false),
        ],
        indexes: &[
            "uq_blob_publications_active_digest",
            "idx_blob_publications_digest_state",
        ],
        history_incarnation: HistoryIncarnationPolicy::None,
    },
    TableSpec {
        name: "blob_parts",
        primary_key: &["space_id", "publication_id", "part_index"],
        columns: &[
            col("space_id", Text, false),
            col("publication_id", Text, false),
            col("part_index", Int, false),
            col("raw_size", Int, false),
            col("compressed_size", Int, false),
            col("part_blake3", Bytes, false),
            col("physical_key", Text, false),
            col("observed_version_id", Text, true),
            col("upload_confirmed", Int, false),
        ],
        indexes: &["uq_blob_parts_physical_key"],
        history_incarnation: HistoryIncarnationPolicy::None,
    },
    TableSpec {
        name: "blob_references",
        primary_key: &[
            "space_id",
            "owner_kind",
            "owner_rev_id",
            "owner_id",
            "resource_key",
        ],
        columns: &[
            col("space_id", Text, false),
            col("owner_kind", Text, false),
            col("owner_id", Text, false),
            col("owner_rev_id", Text, false),
            col("resource_key", Text, false),
            col("content_blake3", Bytes, false),
            col("publication_id", Text, false),
            col("created_seq", Int, false),
        ],
        indexes: &["idx_blob_references_owner", "idx_blob_references_digest"],
        history_incarnation: HistoryIncarnationPolicy::None,
    },
    TableSpec {
        name: "blob_retirements",
        primary_key: &["space_id", "retirement_id"],
        columns: &[
            col("space_id", Text, false),
            col("retirement_id", Text, false),
            col("history_incarnation", Bytes, false),
            col("owner_epoch", Int, false),
            col("reason", Text, false),
            col("purge_id", Text, true),
            col("status", Text, false),
            col("created_at_ms", Int, false),
            col("completed_at_ms", Int, true),
        ],
        indexes: &[
            "idx_blob_retirements_recovery",
            "idx_blob_retirements_pending_live",
            "idx_blob_retirements_purge_status",
        ],
        history_incarnation: HistoryIncarnationPolicy::RebindOnRestore,
    },
    TableSpec {
        name: "blob_gc_retries",
        primary_key: &["space_id", "retirement_id"],
        columns: &[
            col("space_id", Text, false),
            col("retirement_id", Text, false),
            col("retry_at_ms", Int, false),
            col("backoff_ms", Int, false),
        ],
        indexes: &["idx_blob_gc_retries_due"],
        history_incarnation: HistoryIncarnationPolicy::None,
    },
    TableSpec {
        name: "blob_retirement_targets",
        primary_key: &["space_id", "retirement_id", "publication_id", "part_index"],
        columns: &[
            col("space_id", Text, false),
            col("retirement_id", Text, false),
            col("publication_id", Text, false),
            col("part_index", Int, false),
            col("content_blake3", Bytes, false),
            col("codec", Text, false),
            col("physical_key", Text, false),
            col("marker_verified", Int, false),
            col("data_version_ids_json", Text, true),
            col("versions_deleted", Int, false),
            col("target_completed", Int, false),
        ],
        indexes: &["idx_blob_retirement_targets_digest"],
        history_incarnation: HistoryIncarnationPolicy::None,
    },
    TableSpec {
        name: "backup_holds",
        primary_key: &["backup_id", "space_id"],
        columns: &[
            col("backup_id", Text, false),
            col("space_id", Text, false),
            col("history_incarnation", Bytes, false),
            col("owner_installation_id", Text, false),
            col("phase", Text, false),
            col("cutoff_seq", Int, false),
            col("witness_json", Text, false),
            col("created_at_ms", Int, false),
            col("owner_generation", Text, false),
            col("scoped_export", Int, false),
        ],
        indexes: &["idx_backup_holds_space"],
        history_incarnation: HistoryIncarnationPolicy::MustBeEmptyOnRestore,
    },
    TableSpec {
        name: "archive_export_cuts",
        primary_key: &["backup_id", "space_id"],
        columns: &[
            col("backup_id", Text, false),
            col("space_id", Text, false),
            col("cutoff_seq", Int, false),
        ],
        indexes: &["idx_archive_export_cuts_space"],
        history_incarnation: HistoryIncarnationPolicy::None,
    },
    TableSpec {
        name: "archive_export_shadows",
        primary_key: &["backup_id", "space_id", "entity_kind", "entity_id"],
        columns: &[
            col("backup_id", Text, false),
            col("space_id", Text, false),
            col("entity_kind", Text, false),
            col("entity_id", Text, false),
            col("payload", Text, false),
            col("thread_title", Text, true),
        ],
        indexes: &[],
        history_incarnation: HistoryIncarnationPolicy::None,
    },
    TableSpec {
        name: "command_receipts",
        primary_key: &[
            "space_id",
            "history_incarnation",
            "actor_id",
            "idempotency_key",
        ],
        columns: &[
            col("space_id", Text, false),
            col("history_incarnation", Bytes, false),
            col("actor_id", Text, false),
            col("idempotency_key", Text, false),
            col("command_hash", Bytes, false),
            col("status", Text, false),
            col("envelope_version", Int, false),
            col("response_payload_id", Text, true),
            col("sanitized_envelope_msgpack", Bytes, false),
            col("canonical_seq", Int, false),
            col("expires_at_ms", Int, false),
        ],
        indexes: &[
            "idx_command_receipts_expires",
            "idx_receipt_exception_pointer",
            "idx_command_receipts_seq",
        ],
        history_incarnation: HistoryIncarnationPolicy::DeleteOnRestore,
    },
    TableSpec {
        name: "change_commands",
        primary_key: &["space_id", "history_incarnation", "command_id"],
        columns: &[
            col("space_id", Text, false),
            col("history_incarnation", Bytes, false),
            col("command_id", Text, false),
            col("first_seq", Int, false),
            col("last_seq", Int, false),
            col("command_kind", Text, false),
            col("payload_id", Text, true),
            col("committed_at_ms", Int, false),
        ],
        indexes: &["uq_change_commands_last_seq"],
        history_incarnation: HistoryIncarnationPolicy::RebindOnRestore,
    },
    TableSpec {
        name: "change_log",
        primary_key: &["space_id", "space_seq"],
        columns: &[
            col("space_id", Text, false),
            col("space_seq", Int, false),
            col("history_incarnation", Bytes, false),
            col("command_id", Text, false),
            col("command_first_seq", Int, false),
            col("command_last_seq", Int, false),
            col("entity_type", Text, false),
            col("entity_id", Text, false),
            col("op_kind", Text, false),
            col("rev_id", Text, false),
            col("lifecycle_state", Text, false),
            col("doc_class", Text, true),
            col("payload_id", Text, true),
            col("committed_at_ms", Int, false),
            col("folder_effects", Int, false),
        ],
        indexes: &["idx_change_log_folder_cuts"],
        history_incarnation: HistoryIncarnationPolicy::RebindOnRestore,
    },
    TableSpec {
        name: "change_payloads",
        primary_key: &["space_id", "payload_id"],
        columns: &[
            col("space_id", Text, false),
            col("payload_id", Text, false),
            col("codec", Text, false),
            col("erased_by_purge", Int, false),
            col("effect_msgpack", Bytes, true),
            col("created_seq", Int, false),
        ],
        indexes: &[],
        history_incarnation: HistoryIncarnationPolicy::None,
    },
    TableSpec {
        name: "payload_owners",
        primary_key: &["space_id", "note_id", "payload_kind", "payload_id"],
        columns: &[
            col("space_id", Text, false),
            col("payload_kind", Text, false),
            col("payload_id", Text, false),
            col("note_id", Text, false),
        ],
        indexes: &["idx_payload_owners_job"],
        history_incarnation: HistoryIncarnationPolicy::None,
    },
    TableSpec {
        name: "agent_run_heads",
        primary_key: &["space_id", "run_id"],
        columns: &[
            col("space_id", Text, false),
            col("history_incarnation", Bytes, false),
            col("run_id", Text, false),
            col("run_revision", Text, false),
            col("last_seq", Int, false),
            col("updated_at_sec", Int, false),
            col("updated_at_nsec", Int, false),
        ],
        indexes: &[],
        history_incarnation: HistoryIncarnationPolicy::RebindOnRestore,
    },
    TableSpec {
        name: "chat_threads",
        primary_key: &["space_id", "thread_id"],
        columns: &[
            col("space_id", Text, false),
            col("history_incarnation", Bytes, false),
            col("thread_id", Text, false),
            col("kind", Text, false),
            col("owner_id", Text, false),
            col("project_folder_id", Text, true),
            col("title", Text, false),
            col("head_leaf_seq", Int, false),
            col("head_rev_id", Text, false),
            col("next_entry_seq", Int, false),
            col("active_run_id", Text, true),
            col("ext_space_tainted_mask", Int, false),
            col("created_seq", Int, false),
            col("updated_seq", Int, false),
            col("created_at_sec", Int, false),
            col("created_at_nsec", Int, false),
            col("updated_at_sec", Int, false),
            col("updated_at_nsec", Int, false),
            col("active_run_epoch", Int, true),
            col("active_run_generation", Text, true),
        ],
        indexes: &[
            "idx_chat_threads_created_seq",
            "idx_chat_threads_keyset",
            "idx_chat_threads_active_run",
        ],
        history_incarnation: HistoryIncarnationPolicy::RebindOnRestore,
    },
    TableSpec {
        name: "chat_entries",
        primary_key: &["space_id", "thread_id", "entry_seq"],
        columns: &[
            col("space_id", Text, false),
            col("thread_id", Text, false),
            col("entry_seq", Int, false),
            col("parent_seq", Int, true),
            col("revision_id", Text, false),
            col("kind", Text, false),
            col("tool_call_id", Text, true),
            col("author_id", Text, false),
            col("agent_run_id", Text, true),
            col("inline_text", Text, true),
            col("payload_blake3", Bytes, true),
            col("referenced_notes_json", Text, false),
            col("ext_space_tainted", Int, false),
            col("is_chain_node", Int, false),
            col("branch_depth", Int, false),
            col("anc_16_seq", Int, true),
            col("anc_256_seq", Int, true),
            col("created_space_seq", Int, false),
            col("redacted_at_seq", Int, true),
            col("checkpoint_stale", Int, false),
            col("human_origin", Int, false),
            col("body_format", Int, false),
            col("compacts_through", Int, true),
            col("branch_egress_json", Text, true),
            col("egress_anchor_seq", Int, true),
        ],
        indexes: &[
            "idx_chat_entries_parent",
            "idx_chat_entries_compaction",
            "idx_chat_entries_projection",
            "idx_chat_entries_created_change",
            "idx_chat_entries_redacted_change",
            "idx_chat_entries_thread_redacted",
            "idx_chat_entries_thread_compaction_created",
        ],
        history_incarnation: HistoryIncarnationPolicy::None,
    },
    TableSpec {
        name: "chat_entry_note_refs",
        primary_key: &["space_id", "thread_id", "entry_seq", "ref_ordinal"],
        columns: &[
            col("space_id", Text, false),
            col("thread_id", Text, false),
            col("entry_seq", Int, false),
            col("ref_ordinal", Int, false),
            col("target_space_id", Text, false),
            col("target_note_id", Text, false),
            col("created_space_seq", Int, false),
        ],
        indexes: &[
            "idx_chat_entry_note_refs_created",
            "idx_chat_entry_note_refs_target",
        ],
        history_incarnation: HistoryIncarnationPolicy::None,
    },
    TableSpec {
        name: "chat_proposals",
        primary_key: &["space_id", "thread_id", "entry_seq"],
        columns: &[
            col("space_id", Text, false),
            col("thread_id", Text, false),
            col("entry_seq", Int, false),
            col("model_entry_seq", Int, false),
            col("call_id", Text, false),
            col("effect_kind", Text, false),
            col("envelope_json", Text, false),
            col("envelope_blake3", Bytes, false),
            col("created_space_seq", Int, false),
        ],
        indexes: &["idx_chat_proposals_model_entry"],
        history_incarnation: HistoryIncarnationPolicy::None,
    },
    TableSpec {
        name: "chat_pending_inputs",
        primary_key: &["space_id", "thread_id", "input_id"],
        columns: &[
            col("space_id", Text, false),
            col("thread_id", Text, false),
            col("input_id", Text, false),
            col("ordinal", Int, false),
            col("author_id", Text, false),
            col("inline_text", Text, true),
            col("payload_blake3", Bytes, true),
            col("queued_base_leaf_seq", Int, false),
            col("in_flight_run_id", Text, false),
            col("mentions_agent", Int, false),
            col("status", Text, false),
            col("enqueued_seq", Int, false),
            col("consumed_entry_seq", Int, true),
            col("cancelled_by_run_id", Text, true),
        ],
        indexes: &[
            "uq_chat_pending_inputs_ordinal",
            "idx_chat_pending_inputs_active",
            "idx_chat_pending_inputs_consumed",
            "idx_chat_pending_inputs_cancelled_by_run",
        ],
        history_incarnation: HistoryIncarnationPolicy::None,
    },
    TableSpec {
        name: "collab_sessions",
        primary_key: &["space_id", "note_id"],
        columns: &[
            col("space_id", Text, false),
            col("note_id", Text, false),
            col("lease_epoch", Int, false),
            col("lineage_epoch", Int, false),
            col("carrier_rev_id", Text, false),
            col("yrs_snapshot_blake3", Bytes, true),
            col("room_state", Text, false),
            col("owner_id", Text, true),
            col("updated_seq", Int, false),
            col("yrs_snapshot_blob", Bytes, true),
        ],
        indexes: &["idx_collab_sessions_unclosed"],
        history_incarnation: HistoryIncarnationPolicy::None,
    },
    TableSpec {
        name: "collab_update_log",
        primary_key: &["space_id", "note_id", "lease_epoch", "update_seq"],
        columns: &[
            col("space_id", Text, false),
            col("note_id", Text, false),
            col("lease_epoch", Int, false),
            col("update_seq", Int, false),
            col("update_bytes", Bytes, false),
            col("created_at_ms", Int, false),
        ],
        indexes: &[],
        history_incarnation: HistoryIncarnationPolicy::None,
    },
    TableSpec {
        name: "content_jobs",
        primary_key: &["space_id", "job_id"],
        columns: &[
            col("space_id", Text, false),
            col("job_id", Text, false),
            col("job_kind", Text, false),
            col("payload_msgpack", Bytes, true),
            col("delegation_msgpack", Bytes, true),
            col("import_plan_digest", Bytes, true),
            col("import_plan_msgpack", Bytes, true),
            col("payload_erased_by_purge", Int, false),
            col("required_classes_mask", Int, false),
            col("state", Text, false),
            col("lease_owner", Text, true),
            col("lease_epoch", Int, false),
            col("lease_until_ms", Int, true),
            col("attempts", Int, false),
            col("completed_units", Int, false),
            col("total_units", Int, true),
            col("artifacts_json", Text, false),
            col("result_msgpack", Bytes, true),
            col("error_ref", Bytes, true),
            col("created_seq", Int, false),
            col("updated_seq", Int, false),
            col("claim_space_epoch", Int, true),
        ],
        indexes: &[
            "idx_content_jobs_queued",
            "idx_content_jobs_running_lease",
            "idx_content_jobs_running_created",
            "idx_content_jobs_created_seq",
            "idx_content_jobs_state_created_seq",
            "idx_content_jobs_mask_created_seq",
            "idx_content_jobs_state_mask_created_seq",
            "idx_content_jobs_claim",
            "idx_content_jobs_export_access",
            "idx_content_jobs_reclaim",
        ],
        history_incarnation: HistoryIncarnationPolicy::None,
    },
    TableSpec {
        name: "archive_artifacts",
        primary_key: &["space_id", "artifact_id"],
        columns: &[
            col("space_id", Text, false),
            col("artifact_id", Text, false),
            col("job_id", Text, false),
            col("privacy_generation", Int, false),
            col("expires_at_ms", Int, false),
            col("object_msgpack", Bytes, false),
            col("object_namespace", Bytes, false),
        ],
        indexes: &["idx_archive_artifacts_expiry"],
        history_incarnation: HistoryIncarnationPolicy::None,
    },
    TableSpec {
        name: "archive_import_sources",
        primary_key: &["space_id", "job_id"],
        columns: &[
            col("space_id", Text, false),
            col("job_id", Text, false),
            col("artifact_id", Text, false),
            col("object_msgpack", Bytes, false),
        ],
        indexes: &["idx_archive_import_sources_artifact"],
        history_incarnation: HistoryIncarnationPolicy::None,
    },
    TableSpec {
        name: "archive_uploads",
        primary_key: &["space_id", "artifact_id"],
        columns: &[
            col("space_id", Text, false),
            col("artifact_id", Text, false),
            col("job_id", Text, true),
            col("history_incarnation", Bytes, false),
            col("lease_epoch", Int, true),
            col("object_kind", Text, false),
            col("object_bytes", Int, false),
            col("state", Text, false),
            col("created_at_ms", Int, false),
            col("object_namespace", Bytes, false),
            col("put_until_ms", Int, true),
            col("source_deadline_ms", Int, true),
            col("source_owner", Text, true),
            col("source_object", Bytes, true),
        ],
        indexes: &["idx_archive_uploads_created"],
        history_incarnation: HistoryIncarnationPolicy::DeleteOnRestore,
    },
    TableSpec {
        name: "space_job_progress_versions",
        primary_key: &["space_id", "required_classes_mask"],
        columns: &[
            col("space_id", Text, false),
            col("required_classes_mask", Int, false),
            col("progress_version", Int, false),
        ],
        indexes: &[],
        history_incarnation: HistoryIncarnationPolicy::None,
    },
    TableSpec {
        name: "pending_purges",
        primary_key: &["space_id", "purge_id"],
        columns: &[
            col("space_id", Text, false),
            col("purge_id", Text, false),
            col("history_incarnation", Bytes, false),
            col("actor_id", Text, false),
            col("idempotency_key", Text, false),
            col("command_hash", Bytes, false),
            col("old_note_id", Text, false),
            col("new_note_id", Text, true),
            col("new_note_rev_id", Text, true),
            col("canonical_seq", Int, false),
            col("phase", Text, false),
            col("retirement_ids_json", Text, false),
            col("sanitized_response_msgpack", Bytes, false),
            col("last_safe_error", Text, true),
            col("created_at_ms", Int, false),
            col("updated_at_ms", Int, false),
        ],
        indexes: &[
            "idx_pending_purges_phase",
            "idx_pending_purges_incomplete",
            "idx_pending_purges_successor",
        ],
        history_incarnation: HistoryIncarnationPolicy::RebindOnRestore,
    },
    TableSpec {
        name: "account_catalog_receipts",
        primary_key: &["owner_id", "actor_id", "command_key"],
        columns: &[
            col("owner_id", Text, false),
            col("actor_id", Text, false),
            col("command_key", Text, false),
            col("request_hash", Bytes, false),
            col("result_msgpack", Bytes, true),
        ],
        indexes: &[],
        history_incarnation: HistoryIncarnationPolicy::None,
    },
    TableSpec {
        name: "collab_checkpoints",
        primary_key: &["space_id", "note_id"],
        columns: &[
            col("space_id", Text, false),
            col("note_id", Text, false),
            col("snapshot_lease_epoch", Int, false),
            col("snapshot_update_seq", Int, false),
            col("carrier_dirty", Int, false),
        ],
        indexes: &[],
        history_incarnation: HistoryIncarnationPolicy::None,
    },
    TableSpec {
        name: "vault_bindings",
        history_incarnation: HistoryIncarnationPolicy::PreserveOnRestore,
        primary_key: &["space_id", "binding_generation"],
        columns: &[
            col("space_id", Text, false),
            col("binding_generation", Bytes, false),
            col("history_incarnation", Bytes, false),
            col("root_identity", Bytes, false),
            col("actor_id", Text, false),
            col("acknowledged_seq", Int, false),
            col("active", Int, false),
        ],
        indexes: &["uq_vault_bindings_active", "idx_vault_bindings_root"],
    },
    TableSpec {
        name: "vault_observations",
        history_incarnation: HistoryIncarnationPolicy::None,
        primary_key: &["space_id", "binding_generation", "note_id"],
        columns: &[
            col("space_id", Text, false),
            col("binding_generation", Bytes, false),
            col("note_id", Text, false),
            col("rel_path", Text, false),
            col("path_key", Text, false),
            col("path_key_blake3", Bytes, false),
            col("disk_identity", Bytes, false),
            col("byte_size", Int, false),
            col("mtime_seconds", Int, false),
            col("mtime_nanos", Int, false),
            col("disk_digest", Bytes, false),
            col("observed_revision", Text, false),
            col("carrier_digest", Bytes, false),
            col("ancestors_json", Text, false),
        ],
        indexes: &[
            "uq_vault_observations_path",
            "idx_vault_observations_note",
            "idx_vault_observations_path_digest",
            "idx_vault_observations_identity",
            "idx_vault_observations_digest",
        ],
    },
    TableSpec {
        name: "vault_handoffs",
        history_incarnation: HistoryIncarnationPolicy::None,
        primary_key: &["space_id", "binding_generation", "note_id"],
        columns: &[
            col("space_id", Text, false),
            col("binding_generation", Bytes, false),
            col("note_id", Text, false),
            col("rel_path", Text, false),
            col("path_key", Text, false),
            col("path_key_blake3", Bytes, false),
            col("disk_identity", Bytes, false),
            col("byte_size", Int, false),
            col("mtime_seconds", Int, false),
            col("mtime_nanos", Int, false),
            col("disk_digest", Bytes, false),
            col("observed_revision", Text, false),
            col("carrier_digest", Bytes, false),
            col("ancestors_json", Text, false),
            col("successor_note_id", Text, true),
            col("successor_revision", Text, true),
            col("purge_seq", Int, false),
        ],
        indexes: &[
            "idx_vault_handoffs_note",
            "idx_vault_handoffs_successor",
            "idx_vault_handoffs_path",
            "idx_vault_handoffs_identity",
            "idx_vault_handoffs_digest",
        ],
    },
];

const fn str_eq(a: &str, b: &str) -> bool {
    let a = a.as_bytes();
    let b = b.as_bytes();
    if a.len() != b.len() {
        return false;
    }
    let mut i = 0;
    while i < a.len() {
        if a[i] != b[i] {
            return false;
        }
        i += 1;
    }
    true
}

const fn find_col(table: &TableSpec, name: &str) -> Option<ColumnSpec> {
    let mut i = 0;
    while i < table.columns.len() {
        if str_eq(table.columns[i].name, name) {
            return Some(table.columns[i]);
        }
        i += 1;
    }
    None
}

// Compile-time SSOT gate: every canonical table with a `history_incarnation`
// column MUST declare a non-`None` `HistoryIncarnationPolicy` (and vice versa),
// with non-null `Bytes` type and a `space_id` column, and exactly one `SpaceRoot`.
const _: () = {
    let mut i = 0;
    let mut roots = 0usize;
    while i < CANONICAL_TABLES.len() {
        let table = &CANONICAL_TABLES[i];
        let inc_col = find_col(table, "history_incarnation");
        let has_inc = inc_col.is_some();
        let has_policy = !matches!(table.history_incarnation, HistoryIncarnationPolicy::None);
        assert!(
            has_inc == has_policy,
            "CANONICAL_TABLES history_incarnation policy must match history_incarnation column"
        );
        if let Some(col) = inc_col {
            assert!(
                matches!(col.kind, LogicalColKind::Bytes) && !col.nullable,
                "history_incarnation column must be NOT NULL Bytes"
            );
            assert!(
                find_col(table, "space_id").is_some(),
                "history_incarnation table must also carry space_id"
            );
        }
        if matches!(
            table.history_incarnation,
            HistoryIncarnationPolicy::SpaceRoot
        ) {
            assert!(str_eq(table.name, "spaces"), "only spaces may be SpaceRoot");
            roots += 1;
        }
        i += 1;
    }
    assert!(
        roots == 1,
        "CANONICAL_TABLES must declare exactly one SpaceRoot"
    );
};

pub fn manifest_checksum() -> ContentDigest {
    static CHECKSUM: LazyLock<ContentDigest> = LazyLock::new(|| {
        checksum_tables(CANONICAL_SCHEMA_VERSION, CANONICAL_TABLES.iter().copied())
    });
    *CHECKSUM
}

pub(crate) fn checksum_tables(
    version: u32,
    tables: impl Iterator<Item = TableSpec>,
) -> ContentDigest {
    let mut hasher = blake3::Hasher::new();
    hasher.update(b"notarium-canonical-schema-manifest-v1\n");
    hasher.update(&version.to_be_bytes());
    for table in tables {
        hasher.update(b"T:");
        hasher.update(table.name.as_bytes());
        hasher.update(b"\nPK:");
        for pk in table.primary_key {
            hasher.update(pk.as_bytes());
            hasher.update(b",");
        }
        hasher.update(b"\nCOLS:");
        for col in table.columns {
            hasher.update(col.name.as_bytes());
            hasher.update(b":");
            hasher.update(match col.kind {
                Int => b"int",
                Text => b"text",
                Bytes => b"bytes",
            });
            hasher.update(if col.nullable { b"?" } else { b"!" });
            hasher.update(b",");
        }
        hasher.update(b"\nIDX:");
        for idx in table.indexes {
            hasher.update(idx.as_bytes());
            hasher.update(b",");
        }
        hasher.update(b"\n");
    }
    ContentDigest::from_bytes(*hasher.finalize().as_bytes())
}

/// Runtime-only PostgreSQL projection lease table. Excluded from
/// `CANONICAL_TABLES` (and backup archives/manifest checksum), but verified
/// structurally alongside canonical tables on PostgreSQL.
pub const PROJECTION_SPACE_OWNERS_SPEC: TableSpec = TableSpec {
    name: "projection_space_owners",
    primary_key: &["space_id"],
    columns: &[
        col("space_id", Text, false),
        col("history_incarnation", Bytes, false),
        col("active_epoch", Int, false),
        col("process_id", Text, false),
        col("phase", Text, false),
    ],
    indexes: &[],
    history_incarnation: HistoryIncarnationPolicy::None,
};

pub fn expected_table_names() -> BTreeSet<&'static str> {
    CANONICAL_TABLES.iter().map(|t| t.name).collect()
}

pub fn expected_index_names() -> BTreeSet<&'static str> {
    CANONICAL_TABLES
        .iter()
        .flat_map(|t| t.indexes.iter().copied())
        .collect()
}

/// 32-bit `INTEGER` columns in the PostgreSQL canonical baseline schema.
/// Kept in parity with `POSTGRES_BASELINE_DDL` by unit test below.
pub const NARROW_PG_INTEGERS: &[(&str, &str)] = &[
    ("schema_meta", "singleton_id"),
    ("schema_meta", "schema_version"),
    ("schema_meta", "epoch_version"),
    ("schema_meta", "initialized_at_nsec"),
    ("schema_meta", "updated_at_nsec"),
    ("spaces", "created_at_nsec"),
    ("folder_heads", "is_root"),
    ("folder_heads", "is_project"),
    ("folder_heads", "project_archived"),
    ("folder_heads", "updated_at_nsec"),
    ("note_heads", "visibility_mask"),
    ("note_heads", "created_at_nsec"),
    ("note_heads", "updated_at_nsec"),
    ("space_field_schemas", "is_current"),
    ("space_field_schemas", "created_at_nsec"),
    ("revisions", "created_at_nsec"),
    ("revision_purge_fences", "created_at_nsec"),
    ("revision_purge_fences", "was_project_memory"),
    ("blob_publications", "manifest_sealed"),
    ("blob_publications", "part_count"),
    ("blob_parts", "part_index"),
    ("blob_parts", "upload_confirmed"),
    ("blob_retirement_targets", "part_index"),
    ("blob_retirement_targets", "marker_verified"),
    ("blob_retirement_targets", "versions_deleted"),
    ("blob_retirement_targets", "target_completed"),
    ("backup_holds", "scoped_export"),
    ("command_receipts", "envelope_version"),
    ("change_log", "folder_effects"),
    ("change_payloads", "erased_by_purge"),
    ("agent_run_heads", "updated_at_nsec"),
    ("chat_threads", "created_at_nsec"),
    ("chat_threads", "updated_at_nsec"),
    ("chat_entries", "ext_space_tainted"),
    ("chat_entries", "is_chain_node"),
    ("chat_entries", "branch_depth"),
    ("chat_entries", "checkpoint_stale"),
    ("chat_entries", "human_origin"),
    ("chat_entries", "body_format"),
    ("chat_pending_inputs", "mentions_agent"),
    ("content_jobs", "payload_erased_by_purge"),
    ("content_jobs", "required_classes_mask"),
    ("content_jobs", "attempts"),
    ("space_job_progress_versions", "required_classes_mask"),
    ("vault_bindings", "active"),
    ("vault_observations", "mtime_nanos"),
    ("vault_handoffs", "mtime_nanos"),
];

pub fn is_pg_narrow_int(table: &str, column: &str) -> bool {
    NARROW_PG_INTEGERS.contains(&(table, column))
}

pub fn expected_pg_column_type(table: &str, col: &ColumnSpec) -> &'static str {
    match col.kind {
        LogicalColKind::Int if is_pg_narrow_int(table, col.name) => "integer",
        LogicalColKind::Int => "bigint",
        LogicalColKind::Text => "text",
        LogicalColKind::Bytes => "bytea",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::schema::POSTGRES_BASELINE_DDL;

    #[test]
    fn narrow_pg_integers_match_postgres_baseline_ddl() {
        let mut from_ddl = BTreeSet::new();
        for table in CANONICAL_TABLES {
            let pg_start = format!("CREATE TABLE IF NOT EXISTS {} (", table.name);
            let (_, rest) = POSTGRES_BASELINE_DDL
                .split_once(&pg_start)
                .unwrap_or_else(|| panic!("missing table {}", table.name));
            let (body, _) = rest.split_once("\n)").unwrap();
            for line in body.lines() {
                let mut words = line.split_ascii_whitespace();
                let Some(name) = words.next() else { continue };
                if words.next().map(|t| t.trim_end_matches(',')) == Some("INTEGER") {
                    from_ddl.insert((table.name, name));
                }
            }
        }
        let compiled: BTreeSet<(&str, &str)> = NARROW_PG_INTEGERS.iter().copied().collect();
        assert_eq!(compiled, from_ddl);
    }
}
