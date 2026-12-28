-- Canonical storage baseline DDL v1 (SQLite dialect).
-- Ordinary B-tree tables only; no virtual or FTS shadow tables.

CREATE TABLE IF NOT EXISTS schema_meta (
    singleton_id INTEGER NOT NULL PRIMARY KEY CHECK (singleton_id = 1),
    schema_version INTEGER NOT NULL CHECK (schema_version >= 1),
    epoch_version INTEGER NOT NULL CHECK (epoch_version >= 1),
    installation_id TEXT NOT NULL,
    migration_state TEXT NOT NULL CHECK (migration_state IN ('migrating', 'ready')),
    manifest_checksum BLOB NOT NULL CHECK (typeof(manifest_checksum) = 'blob' AND length(manifest_checksum) = 32),
    initialized_at_sec INTEGER NOT NULL,
    initialized_at_nsec INTEGER NOT NULL CHECK (initialized_at_nsec >= 0 AND initialized_at_nsec < 1000000000),
    updated_at_sec INTEGER NOT NULL,
    updated_at_nsec INTEGER NOT NULL CHECK (updated_at_nsec >= 0 AND updated_at_nsec < 1000000000),
    open_session_id TEXT
);

CREATE TABLE IF NOT EXISTS spaces (
    space_id TEXT NOT NULL PRIMARY KEY,
    history_incarnation BLOB NOT NULL CHECK (typeof(history_incarnation) = 'blob' AND length(history_incarnation) = 16),
    root_folder_id TEXT NOT NULL,
    slug TEXT NOT NULL,
    slug_fold TEXT NOT NULL,
    space_kind TEXT NOT NULL CHECK (space_kind IN ('personal', 'shared', 'instance')),
    owner_id TEXT NOT NULL,
    lifecycle_state TEXT NOT NULL CHECK (lifecycle_state IN ('active', 'closing', 'archived')),
    active_epoch INTEGER NOT NULL CHECK (active_epoch >= 0),
    last_seq INTEGER NOT NULL CHECK (last_seq >= 0),
    erasure_batch_seq INTEGER NOT NULL DEFAULT 0 CHECK (erasure_batch_seq BETWEEN 0 AND last_seq),
    settings_json TEXT NOT NULL,
    created_at_sec INTEGER NOT NULL,
    created_at_nsec INTEGER NOT NULL CHECK (created_at_nsec >= 0 AND created_at_nsec < 1000000000)
);

CREATE UNIQUE INDEX IF NOT EXISTS uq_spaces_slug_fold
    ON spaces (slug_fold);

CREATE TABLE IF NOT EXISTS archive_privacy (
    space_id TEXT NOT NULL PRIMARY KEY REFERENCES spaces (space_id),
    generation INTEGER NOT NULL CHECK (generation > 0)
);

CREATE INDEX IF NOT EXISTS idx_spaces_personal_owner
    ON spaces (owner_id)
    WHERE space_kind = 'personal' AND lifecycle_state = 'active';

CREATE UNIQUE INDEX IF NOT EXISTS uq_spaces_active_instance
    ON spaces (space_kind)
    WHERE space_kind = 'instance' AND lifecycle_state = 'active';

CREATE TABLE IF NOT EXISTS folder_heads (
    space_id TEXT NOT NULL,
    folder_id TEXT NOT NULL,
    parent_folder_id TEXT,
    is_root INTEGER NOT NULL CHECK (is_root IN (0, 1)),
    slug TEXT NOT NULL,
    slug_fold TEXT NOT NULL,
    display_name TEXT NOT NULL,
    is_project INTEGER NOT NULL CHECK (is_project IN (0, 1)),
    project_slug TEXT,
    project_slug_fold TEXT,
    project_archived INTEGER NOT NULL DEFAULT 0 CHECK (project_archived IN (0, 1)),
    project_marked_seq INTEGER,
    root_project_display_name TEXT,
    description TEXT,
    cover_note_id TEXT,
    write_lock_json TEXT,
    lifecycle_state TEXT NOT NULL CHECK (lifecycle_state IN ('active', 'trashed', 'purged')),
    rev_seq INTEGER NOT NULL CHECK (rev_seq >= 0),
    head_rev_id TEXT NOT NULL,
    created_seq INTEGER NOT NULL CHECK (created_seq >= 0),
    updated_seq INTEGER NOT NULL CHECK (updated_seq >= 0),
    updated_at_sec INTEGER NOT NULL,
    updated_at_nsec INTEGER NOT NULL CHECK (updated_at_nsec >= 0 AND updated_at_nsec < 1000000000),
    PRIMARY KEY (space_id, folder_id),
    CHECK (
        (is_root = 1 AND parent_folder_id IS NULL)
        OR (is_root = 0 AND parent_folder_id IS NOT NULL AND parent_folder_id <> folder_id)
    ),
    CHECK (
        (is_project = 0 AND project_slug IS NULL AND project_slug_fold IS NULL)
        OR (is_project = 1 AND project_slug IS NOT NULL AND project_slug_fold IS NOT NULL)
    ),
    CHECK (is_project = 1 OR project_archived = 0),
    CHECK (
        (is_project = 0 AND project_marked_seq IS NULL)
        OR (is_project = 1 AND project_marked_seq IS NOT NULL AND project_marked_seq >= 1)
    ),
    CHECK (root_project_display_name IS NULL OR (is_root = 1 AND is_project = 1)),
    FOREIGN KEY (space_id) REFERENCES spaces (space_id),
    FOREIGN KEY (space_id, parent_folder_id) REFERENCES folder_heads (space_id, folder_id)
);

CREATE INDEX IF NOT EXISTS idx_folder_heads_export_access
    ON folder_heads (space_id, folder_id, parent_folder_id, is_root)
    WHERE lifecycle_state = 'active';

CREATE UNIQUE INDEX IF NOT EXISTS uq_folder_heads_root
    ON folder_heads (space_id)
    WHERE is_root = 1;

CREATE UNIQUE INDEX IF NOT EXISTS uq_folder_heads_active_sibling
    ON folder_heads (space_id, parent_folder_id, slug_fold)
    WHERE lifecycle_state = 'active' AND is_root = 0;

CREATE UNIQUE INDEX IF NOT EXISTS uq_folder_heads_active_project
    ON folder_heads (space_id, project_slug_fold)
    WHERE lifecycle_state = 'active' AND is_project = 1 AND project_slug_fold IS NOT NULL;

CREATE INDEX IF NOT EXISTS idx_folder_heads_parent_lifecycle
    ON folder_heads (space_id, parent_folder_id, lifecycle_state, folder_id);

CREATE INDEX IF NOT EXISTS idx_folder_heads_cover
    ON folder_heads (space_id, cover_note_id)
    WHERE cover_note_id IS NOT NULL;

CREATE INDEX IF NOT EXISTS idx_folder_heads_active_projects_id
    ON folder_heads (space_id, folder_id)
    WHERE lifecycle_state = 'active' AND is_project = 1;

CREATE INDEX IF NOT EXISTS idx_folder_heads_active_projects_archived_id
    ON folder_heads (space_id, project_archived, folder_id)
    WHERE lifecycle_state = 'active' AND is_project = 1;

CREATE INDEX IF NOT EXISTS idx_folder_heads_reserved_ability_dirs
    ON folder_heads (space_id, parent_folder_id, slug_fold, folder_id)
    WHERE lifecycle_state <> 'purged' AND slug_fold IN ('.abilities', '.project-abilities');

CREATE INDEX IF NOT EXISTS idx_folder_heads_parent_updated
    ON folder_heads (space_id, parent_folder_id, updated_seq);

CREATE TABLE IF NOT EXISTS folder_aliases (
    space_id TEXT NOT NULL,
    old_parent_folder_id TEXT NOT NULL,
    old_slug_fold TEXT NOT NULL,
    target_folder_id TEXT NOT NULL,
    created_seq INTEGER NOT NULL CHECK (created_seq >= 1),
    PRIMARY KEY (space_id, old_parent_folder_id, old_slug_fold, created_seq, target_folder_id),
    FOREIGN KEY (space_id, old_parent_folder_id) REFERENCES folder_heads (space_id, folder_id),
    FOREIGN KEY (space_id, target_folder_id) REFERENCES folder_heads (space_id, folder_id)
);

CREATE INDEX IF NOT EXISTS idx_folder_aliases_lookup
    ON folder_aliases (space_id, old_parent_folder_id, old_slug_fold, created_seq DESC);

CREATE INDEX IF NOT EXISTS idx_folder_aliases_projection_seq
    ON folder_aliases (space_id, created_seq);

CREATE INDEX IF NOT EXISTS idx_folder_aliases_parent_seq
    ON folder_aliases (space_id, old_parent_folder_id, created_seq, target_folder_id, old_slug_fold);

CREATE TABLE IF NOT EXISTS project_aliases (
    space_id TEXT NOT NULL,
    old_project_slug_fold TEXT NOT NULL,
    target_folder_id TEXT NOT NULL,
    created_seq INTEGER NOT NULL CHECK (created_seq >= 1),
    PRIMARY KEY (space_id, old_project_slug_fold, target_folder_id, created_seq),
    FOREIGN KEY (space_id, target_folder_id) REFERENCES folder_heads (space_id, folder_id)
);

CREATE TABLE IF NOT EXISTS note_heads (
    space_id TEXT NOT NULL,
    note_id TEXT NOT NULL,
    parent_folder_id TEXT NOT NULL,
    slug TEXT NOT NULL,
    slug_fold TEXT NOT NULL,
    title TEXT NOT NULL,
    title_fold TEXT NOT NULL,
    doc_class TEXT NOT NULL CHECK (doc_class IN ('user-doc', 'encrypted-note', 'agent-memory', 'skill', 'profile')),
    head_rev_id TEXT NOT NULL,
    content_blake3 BLOB,
    byte_size INTEGER NOT NULL CHECK (byte_size >= 0),
    lifecycle_state TEXT NOT NULL CHECK (lifecycle_state IN ('active', 'trashed', 'purged')),
    visibility_mask INTEGER NOT NULL DEFAULT 0,
    settlement_successor_id TEXT,
    created_seq INTEGER NOT NULL CHECK (created_seq >= 1),
    updated_seq INTEGER NOT NULL CHECK (updated_seq >= 1),
    created_at_sec INTEGER NOT NULL,
    created_at_nsec INTEGER NOT NULL CHECK (created_at_nsec >= 0 AND created_at_nsec < 1000000000),
    updated_at_sec INTEGER NOT NULL,
    updated_at_nsec INTEGER NOT NULL CHECK (updated_at_nsec >= 0 AND updated_at_nsec < 1000000000),
    last_actor_id TEXT NOT NULL,
    memory_slot_kind TEXT CHECK (memory_slot_kind IN ('user', 'project')),
    memory_slot_owner TEXT,
    memory_slot_category TEXT,
    PRIMARY KEY (space_id, note_id),
    CHECK (
        (memory_slot_kind IS NULL AND memory_slot_owner IS NULL AND memory_slot_category IS NULL)
        OR (memory_slot_kind IS NOT NULL AND memory_slot_owner IS NOT NULL AND memory_slot_category IS NOT NULL
            AND doc_class = 'agent-memory' AND lifecycle_state <> 'purged')
    ),
    CHECK (
        (lifecycle_state = 'purged' AND content_blake3 IS NULL AND byte_size = 0)
        OR (lifecycle_state <> 'purged' AND typeof(content_blake3) = 'blob' AND length(content_blake3) = 32)
    ),
    FOREIGN KEY (space_id) REFERENCES spaces (space_id),
    FOREIGN KEY (space_id, parent_folder_id) REFERENCES folder_heads (space_id, folder_id)
);

CREATE INDEX IF NOT EXISTS idx_note_heads_export_access
    ON note_heads (space_id, note_id, parent_folder_id, doc_class)
    WHERE lifecycle_state = 'active';

CREATE INDEX IF NOT EXISTS idx_note_heads_vault_class
    ON note_heads (space_id, doc_class, note_id)
    WHERE lifecycle_state = 'active';

CREATE UNIQUE INDEX IF NOT EXISTS uq_note_heads_active_sibling
    ON note_heads (space_id, parent_folder_id, slug_fold)
    WHERE lifecycle_state = 'active';

CREATE INDEX IF NOT EXISTS idx_note_heads_parent_lifecycle
    ON note_heads (space_id, parent_folder_id, lifecycle_state, note_id);

CREATE INDEX IF NOT EXISTS idx_note_heads_active_skills
    ON note_heads (space_id, parent_folder_id, note_id)
    WHERE doc_class = 'skill' AND lifecycle_state = 'active';

CREATE INDEX IF NOT EXISTS idx_note_heads_non_user_docs
    ON note_heads (space_id, parent_folder_id, doc_class, note_id)
    WHERE lifecycle_state <> 'purged' AND doc_class <> 'user-doc';

CREATE INDEX IF NOT EXISTS idx_note_heads_created_seq
    ON note_heads (space_id, created_seq, note_id);

CREATE INDEX IF NOT EXISTS idx_note_heads_keyset
    ON note_heads (space_id, note_id, created_seq);

CREATE INDEX IF NOT EXISTS idx_note_heads_space_title_fold
    ON note_heads (space_id, parent_folder_id, substr(title_fold, 1, 256), note_id)
    WHERE lifecycle_state = 'active';

CREATE TABLE IF NOT EXISTS note_aliases (
    space_id TEXT NOT NULL,
    old_parent_folder_id TEXT NOT NULL,
    old_slug_fold TEXT NOT NULL,
    old_title_norm TEXT NOT NULL,
    target_note_id TEXT NOT NULL,
    created_seq INTEGER NOT NULL CHECK (created_seq >= 1),
    PRIMARY KEY (space_id, old_parent_folder_id, old_slug_fold, created_seq, target_note_id),
    FOREIGN KEY (space_id, old_parent_folder_id) REFERENCES folder_heads (space_id, folder_id),
    FOREIGN KEY (space_id, target_note_id) REFERENCES note_heads (space_id, note_id)
);

CREATE INDEX IF NOT EXISTS idx_note_aliases_slug_lookup
    ON note_aliases (space_id, old_parent_folder_id, old_slug_fold, created_seq DESC);

CREATE INDEX IF NOT EXISTS idx_note_aliases_title_lookup
    ON note_aliases (space_id, substr(old_title_norm, 1, 256), created_seq DESC);

CREATE INDEX IF NOT EXISTS idx_note_aliases_target
    ON note_aliases (space_id, target_note_id);

CREATE INDEX IF NOT EXISTS idx_note_aliases_projection_seq
    ON note_aliases (space_id, created_seq);

CREATE TABLE IF NOT EXISTS space_field_schemas (
    space_id TEXT NOT NULL,
    schema_rev_id TEXT NOT NULL,
    schema_note_id TEXT NOT NULL,
    is_current INTEGER NOT NULL CHECK (is_current IN (0, 1)),
    descriptor_msgpack BLOB NOT NULL,
    descriptor_fingerprint BLOB NOT NULL CHECK (typeof(descriptor_fingerprint) = 'blob' AND length(descriptor_fingerprint) = 32),
    created_seq INTEGER NOT NULL CHECK (created_seq >= 1),
    visibility_seq INTEGER NOT NULL CHECK (visibility_seq >= created_seq),
    created_at_sec INTEGER NOT NULL,
    created_at_nsec INTEGER NOT NULL CHECK (created_at_nsec >= 0 AND created_at_nsec < 1000000000),
    PRIMARY KEY (space_id, schema_rev_id),
    FOREIGN KEY (space_id, schema_note_id) REFERENCES note_heads (space_id, note_id)
);

CREATE UNIQUE INDEX IF NOT EXISTS uq_space_field_schemas_current
    ON space_field_schemas (space_id)
    WHERE is_current = 1;

CREATE INDEX IF NOT EXISTS idx_space_field_schemas_vis
    ON space_field_schemas (space_id, visibility_seq DESC);

CREATE TABLE IF NOT EXISTS space_schema_clears (
    space_id TEXT NOT NULL,
    history_incarnation BLOB NOT NULL CHECK (typeof(history_incarnation) = 'blob' AND length(history_incarnation) = 16),
    clear_seq INTEGER NOT NULL CHECK (clear_seq >= 1),
    PRIMARY KEY (space_id, history_incarnation, clear_seq),
    FOREIGN KEY (space_id) REFERENCES spaces (space_id)
);

CREATE TABLE IF NOT EXISTS revisions (
    space_id TEXT NOT NULL,
    history_incarnation BLOB NOT NULL CHECK (typeof(history_incarnation) = 'blob' AND length(history_incarnation) = 16),
    rev_id TEXT NOT NULL,
    entity_type TEXT NOT NULL CHECK (entity_type IN ('note', 'folder', 'thread', 'rank', 'agent_run')),
    entity_key TEXT NOT NULL,
    space_seq INTEGER NOT NULL CHECK (space_seq >= 0),
    visibility_seq INTEGER NOT NULL CHECK (visibility_seq >= space_seq),
    parent_rev_id TEXT,
    their_rev_id TEXT,
    restored_from_rev_id TEXT,
    content_blake3 BLOB CHECK (content_blake3 IS NULL OR (typeof(content_blake3) = 'blob' AND length(content_blake3) = 32)),
    metadata_msgpack BLOB NOT NULL,
    patch_meta_json TEXT,
    actor_id TEXT NOT NULL,
    session_id TEXT,
    agent_run_id TEXT,
    quarantine_reason TEXT,
    created_at_sec INTEGER NOT NULL,
    created_at_nsec INTEGER NOT NULL CHECK (created_at_nsec >= 0 AND created_at_nsec < 1000000000),
    PRIMARY KEY (space_id, rev_id)
);

CREATE INDEX IF NOT EXISTS idx_revisions_entity_vis_seq
    ON revisions (space_id, entity_type, entity_key, visibility_seq DESC, space_seq DESC);

CREATE INDEX IF NOT EXISTS idx_revisions_note_entity_space_seq
    ON revisions (space_id, history_incarnation, entity_key, space_seq DESC, rev_id, visibility_seq)
    WHERE entity_type = 'note';

CREATE INDEX IF NOT EXISTS idx_revisions_agent_run
    ON revisions (space_id, agent_run_id, entity_type, entity_key, space_seq)
    WHERE agent_run_id IS NOT NULL;

CREATE INDEX IF NOT EXISTS idx_revisions_parent_rev
    ON revisions (space_id, parent_rev_id)
    WHERE parent_rev_id IS NOT NULL;

-- A separator below every valid ID byte preserves tuple order in a scalar index.
CREATE INDEX IF NOT EXISTS idx_revisions_projection_rank_key
    ON revisions (space_id, history_incarnation,
        replace(entity_key, ':', char(31)),
        visibility_seq DESC, space_seq DESC)
    WHERE entity_type = 'rank';

CREATE INDEX IF NOT EXISTS idx_revisions_projection_rank_target
    ON revisions (space_id, history_incarnation,
        substr(entity_key, instr(entity_key, ':') + instr(substr(entity_key, instr(entity_key, ':') + 1), ':') + 1),
        replace(entity_key, ':', char(31)),
        visibility_seq DESC, space_seq DESC)
    WHERE entity_type = 'rank';

CREATE TABLE IF NOT EXISTS revision_purge_fences (
    space_id TEXT NOT NULL,
    history_incarnation BLOB NOT NULL CHECK (typeof(history_incarnation) = 'blob' AND length(history_incarnation) = 16),
    note_id TEXT NOT NULL,
    purge_seq INTEGER NOT NULL CHECK (purge_seq >= 1),
    old_identity_state TEXT NOT NULL,
    successor_note_id TEXT,
    created_at_sec INTEGER NOT NULL,
    created_at_nsec INTEGER NOT NULL CHECK (created_at_nsec >= 0 AND created_at_nsec < 1000000000),
    was_project_memory INTEGER NOT NULL CHECK (was_project_memory IN (0, 1)),
    PRIMARY KEY (space_id, note_id),
    FOREIGN KEY (space_id) REFERENCES spaces (space_id)
);

CREATE INDEX IF NOT EXISTS idx_revision_purge_fences_seq
    ON revision_purge_fences (space_id, history_incarnation, purge_seq);

CREATE TABLE IF NOT EXISTS view_rank_overlays (
    space_id TEXT NOT NULL,
    view_note_id TEXT NOT NULL,
    view_key TEXT NOT NULL,
    target_note_id TEXT NOT NULL,
    group_key_msgpack BLOB NOT NULL,
    group_key_hex TEXT NOT NULL,
    sort_rank_lexo TEXT NOT NULL CHECK (length(CAST(sort_rank_lexo AS BLOB)) BETWEEN 1 AND 16),
    rank_rev_id TEXT NOT NULL,
    placement_revision TEXT NOT NULL,
    placement_actor_id TEXT NOT NULL,
    placement_run_id TEXT,
    updated_seq INTEGER NOT NULL CHECK (updated_seq >= 1),
    PRIMARY KEY (space_id, view_note_id, view_key, target_note_id),
    FOREIGN KEY (space_id, view_note_id) REFERENCES note_heads (space_id, note_id),
    FOREIGN KEY (space_id, target_note_id) REFERENCES note_heads (space_id, note_id)
);

CREATE INDEX IF NOT EXISTS idx_view_rank_overlays_order
    ON view_rank_overlays (space_id, view_note_id, view_key, group_key_hex, sort_rank_lexo, target_note_id);

CREATE INDEX IF NOT EXISTS idx_view_rank_overlays_target
    ON view_rank_overlays (space_id, target_note_id);

CREATE TABLE IF NOT EXISTS blob_catalog (
    space_id TEXT NOT NULL,
    content_blake3 BLOB NOT NULL CHECK (typeof(content_blake3) = 'blob' AND length(content_blake3) = 32),
    raw_size INTEGER NOT NULL CHECK (raw_size >= 0),
    compressed_size INTEGER NOT NULL CHECK (compressed_size >= 0),
    ref_count INTEGER NOT NULL CHECK (ref_count >= 0),
    current_publication_id TEXT,
    admission_state TEXT NOT NULL CHECK (admission_state IN ('open', 'retiring')),
    blob_state TEXT NOT NULL CHECK (blob_state IN ('staging', 'active', 'quarantined', 'retired', 'corrupt')),
    touched_at_ms INTEGER NOT NULL,
    quarantined_at_ms INTEGER,
    PRIMARY KEY (space_id, content_blake3)
) WITHOUT ROWID;

CREATE INDEX IF NOT EXISTS idx_blob_catalog_zero_ref
    ON blob_catalog (space_id, touched_at_ms, content_blake3)
    WHERE ref_count = 0 AND admission_state = 'open' AND blob_state = 'active';

CREATE TABLE IF NOT EXISTS blob_publications (
    space_id TEXT NOT NULL,
    publication_id TEXT NOT NULL,
    content_blake3 BLOB NOT NULL CHECK (typeof(content_blake3) = 'blob' AND length(content_blake3) = 32),
    owner_epoch INTEGER NOT NULL CHECK (owner_epoch >= 0),
    codec TEXT NOT NULL CHECK (codec IN ('local_zstd_v1', 's3_chunked_v1')),
    state TEXT NOT NULL CHECK (state IN ('staging', 'active', 'retiring', 'retired', 'corrupt')),
    manifest_sealed INTEGER NOT NULL CHECK (manifest_sealed IN (0, 1)),
    part_count INTEGER NOT NULL CHECK (part_count >= 0),
    raw_size INTEGER NOT NULL CHECK (raw_size >= 0),
    compressed_size INTEGER NOT NULL CHECK (compressed_size >= 0),
    created_at_ms INTEGER NOT NULL,
    updated_at_ms INTEGER NOT NULL,
    PRIMARY KEY (space_id, publication_id)
);

CREATE UNIQUE INDEX IF NOT EXISTS uq_blob_publications_active_digest
    ON blob_publications (space_id, content_blake3)
    WHERE state = 'active';

CREATE INDEX IF NOT EXISTS idx_blob_publications_digest_state
    ON blob_publications (space_id, content_blake3, state)
    WHERE state <> 'active' AND state <> 'retired';

CREATE TABLE IF NOT EXISTS blob_parts (
    space_id TEXT NOT NULL,
    publication_id TEXT NOT NULL,
    part_index INTEGER NOT NULL CHECK (part_index >= 0),
    raw_size INTEGER NOT NULL CHECK (raw_size >= 0 AND raw_size <= 4194304),
    compressed_size INTEGER NOT NULL CHECK (compressed_size > 0 AND compressed_size < 8388608),
    part_blake3 BLOB NOT NULL CHECK (typeof(part_blake3) = 'blob' AND length(part_blake3) = 32),
    physical_key TEXT NOT NULL,
    observed_version_id TEXT,
    upload_confirmed INTEGER NOT NULL CHECK (upload_confirmed IN (0, 1)),
    PRIMARY KEY (space_id, publication_id, part_index),
    FOREIGN KEY (space_id, publication_id) REFERENCES blob_publications (space_id, publication_id)
);

CREATE UNIQUE INDEX IF NOT EXISTS uq_blob_parts_physical_key
    ON blob_parts (space_id, physical_key);

CREATE TABLE IF NOT EXISTS blob_references (
    space_id TEXT NOT NULL,
    owner_kind TEXT NOT NULL CHECK (owner_kind IN ('note_revision', 'chat_entry', 'chat_pending_input', 'collab_snapshot')),
    owner_id TEXT NOT NULL,
    owner_rev_id TEXT NOT NULL,
    resource_key TEXT NOT NULL,
    content_blake3 BLOB NOT NULL CHECK (typeof(content_blake3) = 'blob' AND length(content_blake3) = 32),
    publication_id TEXT NOT NULL,
    created_seq INTEGER NOT NULL CHECK (created_seq >= 0),
    PRIMARY KEY (space_id, owner_kind, owner_rev_id, owner_id, resource_key)
);

CREATE INDEX IF NOT EXISTS idx_blob_references_owner
    ON blob_references (space_id, owner_kind, owner_id);

CREATE INDEX IF NOT EXISTS idx_blob_references_digest
    ON blob_references (space_id, content_blake3);

CREATE TABLE IF NOT EXISTS blob_retirements (
    space_id TEXT NOT NULL,
    retirement_id TEXT NOT NULL,
    history_incarnation BLOB NOT NULL CHECK (typeof(history_incarnation) = 'blob' AND length(history_incarnation) = 16),
    owner_epoch INTEGER NOT NULL CHECK (owner_epoch >= 0),
    reason TEXT NOT NULL CHECK (reason IN ('purge', 'gc')),
    purge_id TEXT,
    status TEXT NOT NULL CHECK (status IN ('pending', 'completed')),
    created_at_ms INTEGER NOT NULL,
    completed_at_ms INTEGER,
    PRIMARY KEY (space_id, retirement_id),
    FOREIGN KEY (space_id) REFERENCES spaces (space_id)
);

CREATE INDEX IF NOT EXISTS idx_blob_retirements_recovery
    ON blob_retirements (space_id, retirement_id)
    WHERE status = 'pending';

CREATE INDEX IF NOT EXISTS idx_blob_retirements_pending_live
    ON blob_retirements (space_id)
    WHERE status = 'pending' AND (reason <> 'gc' OR substr(retirement_id,1,4) <> 'pub_');

CREATE INDEX IF NOT EXISTS idx_blob_retirements_purge_status
    ON blob_retirements (space_id, purge_id, status, retirement_id);

CREATE TABLE IF NOT EXISTS blob_gc_retries (
    space_id TEXT NOT NULL,
    retirement_id TEXT NOT NULL,
    retry_at_ms INTEGER NOT NULL,
    backoff_ms INTEGER NOT NULL DEFAULT 250 CHECK (backoff_ms BETWEEN 250 AND 5000),
    PRIMARY KEY (space_id, retirement_id),
    FOREIGN KEY (space_id, retirement_id) REFERENCES blob_retirements (space_id, retirement_id) ON DELETE CASCADE
);

CREATE INDEX IF NOT EXISTS idx_blob_gc_retries_due
    ON blob_gc_retries (retry_at_ms, space_id, retirement_id);

CREATE TABLE IF NOT EXISTS blob_retirement_targets (
    space_id TEXT NOT NULL,
    retirement_id TEXT NOT NULL,
    publication_id TEXT NOT NULL,
    part_index INTEGER NOT NULL CHECK (part_index >= 0),
    content_blake3 BLOB NOT NULL CHECK (typeof(content_blake3) = 'blob' AND length(content_blake3) = 32),
    codec TEXT NOT NULL CHECK (codec IN ('local_zstd_v1', 's3_chunked_v1')),
    physical_key TEXT NOT NULL,
    marker_verified INTEGER NOT NULL CHECK (marker_verified IN (0, 1)),
    data_version_ids_json TEXT,
    versions_deleted INTEGER NOT NULL CHECK (versions_deleted IN (0, 1)),
    target_completed INTEGER NOT NULL CHECK (target_completed IN (0, 1)),
    PRIMARY KEY (space_id, retirement_id, publication_id, part_index),
    FOREIGN KEY (space_id, retirement_id) REFERENCES blob_retirements (space_id, retirement_id)
);

CREATE INDEX IF NOT EXISTS idx_blob_retirement_targets_digest
    ON blob_retirement_targets (space_id, content_blake3, retirement_id)
    WHERE retirement_id <> publication_id;

CREATE TABLE IF NOT EXISTS backup_holds (
    backup_id TEXT NOT NULL,
    space_id TEXT NOT NULL,
    history_incarnation BLOB NOT NULL CHECK (typeof(history_incarnation) = 'blob' AND length(history_incarnation) = 16),
    owner_installation_id TEXT NOT NULL,
    phase TEXT NOT NULL CHECK (phase IN ('holding', 'pinned', 'spooling', 'spooled')),
    cutoff_seq INTEGER NOT NULL CHECK (cutoff_seq >= 0),
    witness_json TEXT NOT NULL,
    created_at_ms INTEGER NOT NULL,
    owner_generation TEXT NOT NULL DEFAULT '',
    scoped_export INTEGER NOT NULL DEFAULT 0 CHECK (scoped_export IN (0, 1)),
    PRIMARY KEY (backup_id, space_id),
    FOREIGN KEY (space_id) REFERENCES spaces (space_id)
);

CREATE INDEX IF NOT EXISTS idx_backup_holds_space
    ON backup_holds (space_id, backup_id);

CREATE TABLE IF NOT EXISTS archive_export_cuts (
    backup_id TEXT NOT NULL,
    space_id TEXT NOT NULL,
    cutoff_seq INTEGER NOT NULL CHECK (cutoff_seq >= 0),
    PRIMARY KEY (backup_id, space_id),
    FOREIGN KEY (backup_id, space_id) REFERENCES backup_holds (backup_id, space_id) ON DELETE CASCADE
);

CREATE INDEX IF NOT EXISTS idx_archive_export_cuts_space
    ON archive_export_cuts (space_id, backup_id);

CREATE TABLE IF NOT EXISTS archive_export_shadows (
    backup_id TEXT NOT NULL,
    space_id TEXT NOT NULL,
    entity_kind TEXT NOT NULL CHECK (entity_kind IN ('folder', 'note', 'thread')),
    entity_id TEXT NOT NULL,
    payload TEXT NOT NULL,
    thread_title TEXT CHECK ((entity_kind = 'thread') = (thread_title IS NOT NULL)),
    PRIMARY KEY (backup_id, space_id, entity_kind, entity_id),
    FOREIGN KEY (backup_id, space_id) REFERENCES archive_export_cuts (backup_id, space_id) ON DELETE CASCADE
);

CREATE TABLE IF NOT EXISTS command_receipts (
    space_id TEXT NOT NULL,
    history_incarnation BLOB NOT NULL CHECK (typeof(history_incarnation) = 'blob' AND length(history_incarnation) = 16),
    actor_id TEXT NOT NULL,
    idempotency_key TEXT NOT NULL,
    command_hash BLOB NOT NULL CHECK (typeof(command_hash) = 'blob' AND length(command_hash) = 32),
    status TEXT NOT NULL CHECK (status IN ('pending_purge', 'completed')),
    envelope_version INTEGER NOT NULL CHECK (envelope_version >= 1),
    response_payload_id TEXT,
    sanitized_envelope_msgpack BLOB NOT NULL,
    canonical_seq INTEGER NOT NULL CHECK (canonical_seq >= 0),
    expires_at_ms INTEGER NOT NULL,
    PRIMARY KEY (space_id, history_incarnation, actor_id, idempotency_key)
);

CREATE INDEX IF NOT EXISTS idx_command_receipts_expires
    ON command_receipts (space_id, expires_at_ms);

CREATE INDEX IF NOT EXISTS idx_command_receipts_seq
    ON command_receipts (space_id, history_incarnation, canonical_seq);

CREATE INDEX IF NOT EXISTS idx_receipt_exception_pointer ON command_receipts (space_id, response_payload_id) WHERE response_payload_id IS NOT NULL AND
            (response_payload_id <> 'rcpt_pay:' || actor_id || ':' || idempotency_key
             OR actor_id LIKE '%:%');

CREATE TABLE IF NOT EXISTS change_commands (
    space_id TEXT NOT NULL,
    history_incarnation BLOB NOT NULL CHECK (typeof(history_incarnation) = 'blob' AND length(history_incarnation) = 16),
    command_id TEXT NOT NULL,
    first_seq INTEGER NOT NULL CHECK (first_seq >= 1),
    last_seq INTEGER NOT NULL CHECK (last_seq >= first_seq),
    command_kind TEXT NOT NULL,
    payload_id TEXT,
    committed_at_ms INTEGER NOT NULL,
    PRIMARY KEY (space_id, history_incarnation, command_id)
);

CREATE UNIQUE INDEX IF NOT EXISTS uq_change_commands_last_seq
    ON change_commands (space_id, history_incarnation, last_seq);

CREATE TABLE IF NOT EXISTS change_log (
    space_id TEXT NOT NULL,
    space_seq INTEGER NOT NULL CHECK (space_seq >= 1),
    history_incarnation BLOB NOT NULL CHECK (typeof(history_incarnation) = 'blob' AND length(history_incarnation) = 16),
    command_id TEXT NOT NULL,
    command_first_seq INTEGER NOT NULL CHECK (command_first_seq >= 1),
    command_last_seq INTEGER NOT NULL CHECK (command_last_seq >= command_first_seq AND space_seq BETWEEN command_first_seq AND command_last_seq),
    entity_type TEXT NOT NULL CHECK (entity_type IN ('note', 'folder', 'thread', 'job')),
    entity_id TEXT NOT NULL,
    op_kind TEXT NOT NULL CHECK (op_kind IN ('create', 'edit', 'move', 'rename', 'trash', 'restore', 'purge', 'redact')),
    rev_id TEXT NOT NULL,
    lifecycle_state TEXT NOT NULL CHECK (lifecycle_state IN ('active', 'trashed', 'purged')),
    doc_class TEXT CHECK (doc_class IS NULL OR doc_class IN ('user-doc', 'encrypted-note', 'agent-memory', 'skill', 'profile')),
    payload_id TEXT,
    committed_at_ms INTEGER NOT NULL,
    PRIMARY KEY (space_id, space_seq)
);

CREATE INDEX IF NOT EXISTS idx_change_log_egress_fence
    ON change_log (space_id, space_seq)
    WHERE (entity_type = 'note' AND op_kind IN ('move', 'trash', 'restore', 'purge'))
       OR (entity_type = 'folder' AND op_kind IN ('edit', 'move', 'rename', 'trash', 'restore', 'purge'));

CREATE INDEX IF NOT EXISTS idx_change_log_folder_cuts
    ON change_log (space_id, history_incarnation, space_seq, command_last_seq)
    WHERE entity_type = 'folder';

CREATE TABLE IF NOT EXISTS change_payloads (
    space_id TEXT NOT NULL,
    payload_id TEXT NOT NULL,
    codec TEXT NOT NULL CHECK (codec IN ('effect_v1', 'receipt_detail_v1')),
    erased_by_purge INTEGER NOT NULL DEFAULT 0 CHECK (erased_by_purge IN (0, 1)),
    effect_msgpack BLOB,
    created_seq INTEGER NOT NULL CHECK (created_seq >= 1),
    PRIMARY KEY (space_id, payload_id),
    CHECK (
        (erased_by_purge = 0 AND effect_msgpack IS NOT NULL)
        OR (erased_by_purge = 1 AND effect_msgpack IS NULL)
    )
);

CREATE TABLE IF NOT EXISTS payload_owners (
    space_id TEXT NOT NULL,
    payload_kind TEXT NOT NULL CHECK (payload_kind IN ('change_payload', 'command_receipt', 'content_job')),
    payload_id TEXT NOT NULL,
    note_id TEXT NOT NULL,
    PRIMARY KEY (space_id, note_id, payload_kind, payload_id)
) WITHOUT ROWID;

CREATE INDEX IF NOT EXISTS idx_payload_owners_job
    ON payload_owners (space_id, payload_id, note_id) WHERE payload_kind = 'content_job';

CREATE TABLE IF NOT EXISTS agent_run_heads (
    space_id TEXT NOT NULL,
    history_incarnation BLOB NOT NULL CHECK (typeof(history_incarnation) = 'blob' AND length(history_incarnation) = 16),
    run_id TEXT NOT NULL,
    run_revision TEXT NOT NULL,
    last_seq INTEGER NOT NULL CHECK (last_seq >= 1),
    updated_at_sec INTEGER NOT NULL,
    updated_at_nsec INTEGER NOT NULL CHECK (updated_at_nsec >= 0 AND updated_at_nsec < 1000000000),
    PRIMARY KEY (space_id, run_id)
);

CREATE TABLE IF NOT EXISTS chat_threads (
    space_id TEXT NOT NULL,
    history_incarnation BLOB NOT NULL CHECK (typeof(history_incarnation) = 'blob' AND length(history_incarnation) = 16),
    thread_id TEXT NOT NULL,
    kind TEXT NOT NULL CHECK (kind IN ('personal', 'space_group', 'keeper_log')),
    owner_id TEXT NOT NULL,
    project_folder_id TEXT,
    title TEXT NOT NULL,
    head_leaf_seq INTEGER NOT NULL CHECK (head_leaf_seq >= 0),
    head_rev_id TEXT NOT NULL,
    next_entry_seq INTEGER NOT NULL CHECK (next_entry_seq >= 1),
    active_run_id TEXT,
    ext_space_tainted_mask INTEGER NOT NULL CHECK (ext_space_tainted_mask >= 0 AND ext_space_tainted_mask <= 4294967295),
    created_seq INTEGER NOT NULL CHECK (created_seq >= 1),
    updated_seq INTEGER NOT NULL CHECK (updated_seq >= 1),
    created_at_sec INTEGER NOT NULL,
    created_at_nsec INTEGER NOT NULL CHECK (created_at_nsec >= 0 AND created_at_nsec < 1000000000),
    updated_at_sec INTEGER NOT NULL,
    updated_at_nsec INTEGER NOT NULL CHECK (updated_at_nsec >= 0 AND updated_at_nsec < 1000000000),
    active_run_epoch INTEGER CHECK (active_run_epoch IS NULL OR active_run_epoch >= 0),
    active_run_generation TEXT,
    PRIMARY KEY (space_id, thread_id),
    FOREIGN KEY (space_id) REFERENCES spaces (space_id),
    FOREIGN KEY (space_id, project_folder_id) REFERENCES folder_heads (space_id, folder_id)
);

CREATE INDEX IF NOT EXISTS idx_chat_threads_created_seq
    ON chat_threads (space_id, created_seq, thread_id);

CREATE INDEX IF NOT EXISTS idx_chat_threads_keyset
    ON chat_threads (space_id, thread_id, created_seq);

CREATE INDEX IF NOT EXISTS idx_chat_threads_active_run
    ON chat_threads (space_id, active_run_id)
    WHERE active_run_id IS NOT NULL;

CREATE TABLE IF NOT EXISTS chat_entries (
    space_id TEXT NOT NULL,
    thread_id TEXT NOT NULL,
    entry_seq INTEGER NOT NULL CHECK (entry_seq >= 1),
    parent_seq INTEGER CHECK (parent_seq IS NULL OR (parent_seq >= 1 AND parent_seq < entry_seq)),
    revision_id TEXT NOT NULL,
    kind TEXT NOT NULL CHECK (kind IN ('human', 'model', 'tool', 'compaction', 'redacted')),
    tool_call_id TEXT CHECK ((kind = 'tool' AND tool_call_id IS NOT NULL) OR (kind <> 'tool' AND tool_call_id IS NULL)),
    author_id TEXT NOT NULL,
    agent_run_id TEXT,
    inline_text TEXT,
    payload_blake3 BLOB CHECK (payload_blake3 IS NULL OR (typeof(payload_blake3) = 'blob' AND length(payload_blake3) = 32)),
    referenced_notes_json TEXT NOT NULL,
    ext_space_tainted INTEGER NOT NULL CHECK (ext_space_tainted IN (0, 1)),
    is_chain_node INTEGER NOT NULL CHECK (is_chain_node IN (0, 1)),
    branch_depth INTEGER NOT NULL CHECK (branch_depth >= 0),
    anc_16_seq INTEGER CHECK (anc_16_seq IS NULL OR (anc_16_seq >= 1 AND anc_16_seq < entry_seq)),
    anc_256_seq INTEGER CHECK (anc_256_seq IS NULL OR (anc_256_seq >= 1 AND anc_256_seq < entry_seq)),
    created_space_seq INTEGER NOT NULL CHECK (created_space_seq >= 1),
    redacted_at_seq INTEGER,
    checkpoint_stale INTEGER NOT NULL DEFAULT 0 CHECK (checkpoint_stale IN (0, 1)),
    human_origin INTEGER NOT NULL CHECK (human_origin IN (0, 1)),
    body_format INTEGER NOT NULL DEFAULT 0 CHECK (body_format IN (0, 1)),
    compacts_through INTEGER CHECK (
        (kind = 'compaction' AND compacts_through IS NOT NULL AND compacts_through >= 1 AND compacts_through < entry_seq)
        OR (kind <> 'compaction' AND compacts_through IS NULL)
    ),
    branch_egress_json TEXT,
    egress_anchor_seq INTEGER CHECK (egress_anchor_seq IS NULL OR (egress_anchor_seq >= 1 AND egress_anchor_seq <= entry_seq)),
    PRIMARY KEY (space_id, thread_id, entry_seq),
    CHECK (branch_egress_json IS NULL OR egress_anchor_seq = entry_seq),
    CHECK (
        (kind = 'redacted' AND inline_text IS NULL AND payload_blake3 IS NULL AND redacted_at_seq IS NOT NULL)
        OR (
            kind <> 'redacted'
            AND redacted_at_seq IS NULL
            AND (
                (inline_text IS NOT NULL AND length(CAST(inline_text AS BLOB)) <= 32768 AND payload_blake3 IS NULL)
                OR (inline_text IS NULL AND payload_blake3 IS NOT NULL)
            )
        )
    ),
    FOREIGN KEY (space_id, thread_id) REFERENCES chat_threads (space_id, thread_id),
    FOREIGN KEY (space_id, thread_id, parent_seq) REFERENCES chat_entries (space_id, thread_id, entry_seq),
    FOREIGN KEY (space_id, thread_id, anc_16_seq) REFERENCES chat_entries (space_id, thread_id, entry_seq),
    FOREIGN KEY (space_id, thread_id, anc_256_seq) REFERENCES chat_entries (space_id, thread_id, entry_seq),
    FOREIGN KEY (space_id, thread_id, compacts_through) REFERENCES chat_entries (space_id, thread_id, entry_seq),
    FOREIGN KEY (space_id, thread_id, egress_anchor_seq) REFERENCES chat_entries (space_id, thread_id, entry_seq)
);

CREATE INDEX IF NOT EXISTS idx_chat_entries_parent
    ON chat_entries (space_id, thread_id, parent_seq)
    WHERE parent_seq IS NOT NULL;

CREATE INDEX IF NOT EXISTS idx_chat_entries_compaction
    ON chat_entries (space_id, thread_id, entry_seq)
    WHERE kind = 'compaction' AND checkpoint_stale = 0;

CREATE INDEX IF NOT EXISTS idx_chat_entries_projection
    ON chat_entries (space_id, thread_id, entry_seq, revision_id, created_space_seq,
                     redacted_at_seq, kind, checkpoint_stale);

CREATE INDEX IF NOT EXISTS idx_chat_entries_created_change
    ON chat_entries (space_id, created_space_seq, thread_id, entry_seq);

CREATE INDEX IF NOT EXISTS idx_chat_entries_redacted_change
    ON chat_entries (space_id, redacted_at_seq, thread_id, entry_seq)
    WHERE redacted_at_seq IS NOT NULL;

CREATE INDEX IF NOT EXISTS idx_chat_entries_thread_redacted
    ON chat_entries (space_id, thread_id, redacted_at_seq, entry_seq)
    WHERE redacted_at_seq IS NOT NULL;

CREATE INDEX IF NOT EXISTS idx_chat_entries_thread_compaction_created
    ON chat_entries (space_id, thread_id, created_space_seq)
    WHERE kind = 'compaction';

CREATE TABLE IF NOT EXISTS chat_entry_note_refs (
    space_id TEXT NOT NULL,
    thread_id TEXT NOT NULL,
    entry_seq INTEGER NOT NULL,
    ref_ordinal INTEGER NOT NULL CHECK (ref_ordinal >= 0),
    target_space_id TEXT NOT NULL,
    target_note_id TEXT NOT NULL,
    created_space_seq INTEGER NOT NULL CHECK (created_space_seq >= 1),
    PRIMARY KEY (space_id, thread_id, entry_seq, ref_ordinal),
    FOREIGN KEY (space_id, thread_id, entry_seq)
        REFERENCES chat_entries (space_id, thread_id, entry_seq) ON DELETE CASCADE
) WITHOUT ROWID;

CREATE INDEX IF NOT EXISTS idx_chat_entry_note_refs_created
    ON chat_entry_note_refs (space_id, created_space_seq, thread_id, entry_seq, ref_ordinal);

CREATE INDEX IF NOT EXISTS idx_chat_entry_note_refs_target
    ON chat_entry_note_refs (space_id, target_space_id, created_space_seq, thread_id, entry_seq, ref_ordinal);

CREATE TABLE IF NOT EXISTS chat_proposals (
    space_id TEXT NOT NULL,
    thread_id TEXT NOT NULL,
    entry_seq INTEGER NOT NULL CHECK (entry_seq >= 1),
    model_entry_seq INTEGER NOT NULL CHECK (model_entry_seq >= 1 AND model_entry_seq < entry_seq),
    call_id TEXT NOT NULL,
    effect_kind TEXT NOT NULL CHECK (effect_kind IN (
        'create_note', 'move_note', 'edit_note', 'rename_note',
        'trash_note', 'link', 'append_memory'
    )),
    envelope_json TEXT NOT NULL CHECK (
        length(CAST(envelope_json AS BLOB)) > 0
        AND length(CAST(envelope_json AS BLOB)) <= 262144
    ),
    envelope_blake3 BLOB NOT NULL CHECK (
        typeof(envelope_blake3) = 'blob' AND length(envelope_blake3) = 32
    ),
    created_space_seq INTEGER NOT NULL CHECK (created_space_seq >= 1),
    PRIMARY KEY (space_id, thread_id, entry_seq),
    FOREIGN KEY (space_id, thread_id, entry_seq)
        REFERENCES chat_entries (space_id, thread_id, entry_seq) ON DELETE CASCADE,
    FOREIGN KEY (space_id, thread_id, model_entry_seq)
        REFERENCES chat_entries (space_id, thread_id, entry_seq) ON DELETE CASCADE
);

CREATE INDEX IF NOT EXISTS idx_chat_proposals_model_entry
    ON chat_proposals (space_id, thread_id, model_entry_seq, entry_seq);

CREATE TABLE IF NOT EXISTS chat_pending_inputs (
    space_id TEXT NOT NULL,
    thread_id TEXT NOT NULL,
    input_id TEXT NOT NULL,
    ordinal INTEGER NOT NULL CHECK (ordinal >= 1),
    author_id TEXT NOT NULL,
    inline_text TEXT,
    payload_blake3 BLOB CHECK (payload_blake3 IS NULL OR (typeof(payload_blake3) = 'blob' AND length(payload_blake3) = 32)),
    queued_base_leaf_seq INTEGER NOT NULL CHECK (queued_base_leaf_seq >= 0),
    in_flight_run_id TEXT NOT NULL,
    mentions_agent INTEGER NOT NULL CHECK (mentions_agent IN (0, 1)),
    status TEXT NOT NULL CHECK (status IN ('pending', 'consumed', 'cancelled')),
    enqueued_seq INTEGER NOT NULL CHECK (enqueued_seq >= 1),
    consumed_entry_seq INTEGER,
    cancelled_by_run_id TEXT,
    PRIMARY KEY (space_id, thread_id, input_id),
    CHECK (
        (inline_text IS NOT NULL AND length(CAST(inline_text AS BLOB)) <= 32768 AND payload_blake3 IS NULL)
        OR (inline_text IS NULL AND payload_blake3 IS NOT NULL)
    ),
    FOREIGN KEY (space_id, thread_id) REFERENCES chat_threads (space_id, thread_id)
);

CREATE UNIQUE INDEX IF NOT EXISTS uq_chat_pending_inputs_ordinal
    ON chat_pending_inputs (space_id, thread_id, ordinal);

CREATE INDEX IF NOT EXISTS idx_chat_pending_inputs_active
    ON chat_pending_inputs (space_id, thread_id, ordinal)
    WHERE status = 'pending';

CREATE INDEX IF NOT EXISTS idx_chat_pending_inputs_consumed
    ON chat_pending_inputs (space_id, thread_id, consumed_entry_seq)
    WHERE status = 'consumed';

CREATE INDEX IF NOT EXISTS idx_chat_pending_inputs_cancelled_by_run
    ON chat_pending_inputs (space_id, thread_id, cancelled_by_run_id, ordinal)
    WHERE cancelled_by_run_id IS NOT NULL;

CREATE TABLE IF NOT EXISTS collab_sessions (
    space_id TEXT NOT NULL,
    note_id TEXT NOT NULL,
    lease_epoch INTEGER NOT NULL CHECK (lease_epoch >= 0),
    lineage_epoch INTEGER NOT NULL CHECK (lineage_epoch >= 0),
    carrier_rev_id TEXT NOT NULL,
    yrs_snapshot_blake3 BLOB CHECK (yrs_snapshot_blake3 IS NULL OR (typeof(yrs_snapshot_blake3) = 'blob' AND length(yrs_snapshot_blake3) = 32)),
    room_state TEXT NOT NULL CHECK (room_state IN ('closed', 'active', 'fenced')),
    owner_id TEXT,
    updated_seq INTEGER NOT NULL CHECK (updated_seq >= 1),
    yrs_snapshot_blob BLOB,
    PRIMARY KEY (space_id, note_id),
    FOREIGN KEY (space_id, note_id) REFERENCES note_heads (space_id, note_id)
);

CREATE INDEX IF NOT EXISTS idx_collab_sessions_unclosed
    ON collab_sessions (space_id, room_state, note_id)
    WHERE room_state <> 'closed';

CREATE TABLE IF NOT EXISTS collab_update_log (
    space_id TEXT NOT NULL,
    note_id TEXT NOT NULL,
    lease_epoch INTEGER NOT NULL CHECK (lease_epoch >= 0),
    update_seq INTEGER NOT NULL CHECK (update_seq >= 1),
    update_bytes BLOB NOT NULL,
    created_at_ms INTEGER NOT NULL,
    PRIMARY KEY (space_id, note_id, lease_epoch, update_seq),
    FOREIGN KEY (space_id, note_id) REFERENCES collab_sessions (space_id, note_id)
);

CREATE TABLE IF NOT EXISTS content_jobs (
    space_id TEXT NOT NULL,
    job_id TEXT NOT NULL,
    job_kind TEXT NOT NULL CHECK (job_kind IN ('import', 'export', 'backup', 'restore', 'reindex', 'reembed')),
    payload_msgpack BLOB CHECK (payload_msgpack IS NULL OR (typeof(payload_msgpack) = 'blob' AND length(payload_msgpack) <= 4194304)),
    delegation_msgpack BLOB CHECK (delegation_msgpack IS NULL OR (typeof(delegation_msgpack) = 'blob' AND length(delegation_msgpack) <= 65536)),
    import_plan_digest BLOB CHECK (import_plan_digest IS NULL OR (job_kind = 'import' AND typeof(import_plan_digest) = 'blob' AND length(import_plan_digest) = 32)),
    import_plan_msgpack BLOB CHECK (import_plan_msgpack IS NULL OR (job_kind = 'import' AND typeof(import_plan_msgpack) = 'blob' AND length(import_plan_msgpack) <= 4194304)),
    payload_erased_by_purge INTEGER NOT NULL DEFAULT 0 CHECK (payload_erased_by_purge IN (0, 1)),
    required_classes_mask INTEGER NOT NULL DEFAULT 0 CHECK (required_classes_mask >= 0 AND required_classes_mask <= 31),
    state TEXT NOT NULL CHECK (state IN ('queued', 'running', 'succeeded', 'failed', 'cancelled')),
    lease_owner TEXT,
    lease_epoch INTEGER NOT NULL CHECK (lease_epoch >= 0),
    lease_until_ms INTEGER,
    attempts INTEGER NOT NULL DEFAULT 0 CHECK (attempts >= 0),
    completed_units INTEGER NOT NULL DEFAULT 0 CHECK (completed_units >= 0),
    total_units INTEGER CHECK (total_units IS NULL OR total_units >= 0),
    artifacts_json TEXT NOT NULL,
    result_msgpack BLOB,
    error_ref BLOB CHECK (error_ref IS NULL OR (typeof(error_ref) = 'blob' AND length(error_ref) = 32)),
    created_seq INTEGER NOT NULL CHECK (created_seq >= 1),
    updated_seq INTEGER NOT NULL CHECK (updated_seq >= 1),
    claim_space_epoch INTEGER CHECK (claim_space_epoch IS NULL OR claim_space_epoch >= 0),
    PRIMARY KEY (space_id, job_id),
    CHECK ((state = 'running') = (claim_space_epoch IS NOT NULL)),
    CHECK ((import_plan_digest IS NULL) = (import_plan_msgpack IS NULL)),
    CHECK (
        (payload_erased_by_purge = 1 AND payload_msgpack IS NULL AND delegation_msgpack IS NULL)
        OR (payload_erased_by_purge = 0 AND payload_msgpack IS NOT NULL
            AND ((job_kind IN ('import', 'export')) = (delegation_msgpack IS NOT NULL)))
    ),
    FOREIGN KEY (space_id) REFERENCES spaces (space_id)
);

CREATE INDEX IF NOT EXISTS idx_content_jobs_export_access
    ON content_jobs (space_id, job_id)
    WHERE job_kind = 'export' AND state = 'succeeded' AND payload_erased_by_purge = 0;

CREATE INDEX IF NOT EXISTS idx_content_jobs_claim
    ON content_jobs (job_kind, space_id, created_seq, job_id)
    WHERE state = 'queued';

CREATE INDEX IF NOT EXISTS idx_content_jobs_reclaim
    ON content_jobs (job_kind, space_id, claim_space_epoch, lease_until_ms, created_seq, job_id)
    WHERE state = 'running';

CREATE TABLE IF NOT EXISTS archive_artifacts (
    space_id TEXT NOT NULL,
    artifact_id TEXT NOT NULL,
    job_id TEXT NOT NULL,
    privacy_generation INTEGER NOT NULL CHECK (privacy_generation >= 0),
    expires_at_ms INTEGER NOT NULL,
    object_msgpack BLOB NOT NULL
        CHECK (typeof(object_msgpack) = 'blob' AND length(object_msgpack) <= 4194304),
    object_namespace BLOB NOT NULL CHECK (length(object_namespace) = 32),
    PRIMARY KEY (space_id, artifact_id),
    FOREIGN KEY (space_id, job_id) REFERENCES content_jobs (space_id, job_id)
);

CREATE INDEX IF NOT EXISTS idx_archive_artifacts_expiry
    ON archive_artifacts (object_namespace, expires_at_ms, space_id, artifact_id);

CREATE TABLE IF NOT EXISTS archive_import_sources (
    space_id TEXT NOT NULL,
    job_id TEXT NOT NULL,
    artifact_id TEXT NOT NULL,
    object_msgpack BLOB NOT NULL
        CHECK (typeof(object_msgpack) = 'blob' AND length(object_msgpack) <= 4194304),
    PRIMARY KEY (space_id, job_id),
    FOREIGN KEY (space_id, job_id) REFERENCES content_jobs (space_id, job_id)
);

CREATE INDEX IF NOT EXISTS idx_archive_import_sources_artifact
    ON archive_import_sources (space_id, artifact_id);

CREATE TABLE IF NOT EXISTS archive_uploads (
    space_id TEXT NOT NULL,
    artifact_id TEXT NOT NULL,
    job_id TEXT,
    history_incarnation BLOB NOT NULL CHECK (length(history_incarnation) = 16),
    lease_epoch INTEGER CHECK (lease_epoch >= 1),
    object_kind TEXT NOT NULL CHECK (object_kind IN ('input', 'plan', 'export')),
    object_bytes INTEGER NOT NULL CHECK (object_bytes > 0),
    state TEXT NOT NULL CHECK (state IN ('pending', 'pinned', 'retiring')),
    created_at_ms INTEGER NOT NULL,
    object_namespace BLOB NOT NULL CHECK (length(object_namespace) = 32),
    put_until_ms INTEGER CHECK (put_until_ms >= 0),
    source_deadline_ms INTEGER,
    source_owner TEXT,
    source_object BLOB
        CHECK (source_object IS NULL OR (typeof(source_object) = 'blob' AND length(source_object) <= 4194304)),
    PRIMARY KEY (space_id, artifact_id),
    CHECK ((object_kind = 'input' AND job_id IS NULL AND lease_epoch IS NULL AND source_deadline_ms IS NOT NULL
          AND source_owner IS NOT NULL AND (state <> 'pinned' OR source_object IS NOT NULL))
        OR (object_kind <> 'input' AND job_id IS NOT NULL AND lease_epoch IS NOT NULL
          AND source_deadline_ms IS NULL AND source_owner IS NULL AND source_object IS NULL)),
    FOREIGN KEY (space_id, job_id) REFERENCES content_jobs (space_id, job_id)
);

CREATE INDEX IF NOT EXISTS idx_archive_uploads_created
    ON archive_uploads (object_namespace, created_at_ms, space_id, artifact_id);

CREATE INDEX IF NOT EXISTS idx_content_jobs_queued
    ON content_jobs (space_id, created_seq ASC, job_id ASC)
    WHERE state = 'queued';

CREATE INDEX IF NOT EXISTS idx_content_jobs_running_lease
    ON content_jobs (space_id, lease_until_ms ASC, created_seq ASC, job_id ASC)
    WHERE state = 'running' AND lease_until_ms IS NOT NULL;

CREATE INDEX IF NOT EXISTS idx_content_jobs_running_created
    ON content_jobs (space_id, created_seq ASC, job_id ASC, lease_until_ms)
    WHERE state = 'running' AND lease_until_ms IS NOT NULL;

CREATE INDEX IF NOT EXISTS idx_content_jobs_created_seq
    ON content_jobs (space_id, created_seq DESC, job_id ASC);

CREATE INDEX IF NOT EXISTS idx_content_jobs_state_created_seq
    ON content_jobs (space_id, state, created_seq DESC, job_id ASC);

CREATE INDEX IF NOT EXISTS idx_content_jobs_mask_created_seq
    ON content_jobs (space_id, required_classes_mask, created_seq DESC, job_id ASC);

CREATE INDEX IF NOT EXISTS idx_content_jobs_state_mask_created_seq
    ON content_jobs (space_id, state, required_classes_mask, created_seq DESC, job_id ASC);

CREATE TABLE IF NOT EXISTS space_job_progress_versions (
    space_id TEXT NOT NULL,
    required_classes_mask INTEGER NOT NULL CHECK (required_classes_mask >= 0 AND required_classes_mask <= 31),
    progress_version INTEGER NOT NULL DEFAULT 0 CHECK (progress_version >= 0),
    PRIMARY KEY (space_id, required_classes_mask),
    FOREIGN KEY (space_id) REFERENCES spaces (space_id)
) WITHOUT ROWID;

CREATE TABLE IF NOT EXISTS pending_purges (
    space_id TEXT NOT NULL,
    purge_id TEXT NOT NULL,
    history_incarnation BLOB NOT NULL CHECK (typeof(history_incarnation) = 'blob' AND length(history_incarnation) = 16),
    actor_id TEXT NOT NULL,
    idempotency_key TEXT NOT NULL,
    command_hash BLOB NOT NULL CHECK (typeof(command_hash) = 'blob' AND length(command_hash) = 32),
    old_note_id TEXT NOT NULL,
    new_note_id TEXT,
    new_note_rev_id TEXT,
    canonical_seq INTEGER NOT NULL CHECK (canonical_seq >= 1),
    phase TEXT NOT NULL CHECK (phase IN ('sql_erased', 'cas_retired', 'completed')),
    retirement_ids_json TEXT NOT NULL,
    sanitized_response_msgpack BLOB NOT NULL,
    last_safe_error TEXT,
    created_at_ms INTEGER NOT NULL,
    updated_at_ms INTEGER NOT NULL,
    PRIMARY KEY (space_id, purge_id),
    FOREIGN KEY (space_id) REFERENCES spaces (space_id)
);

CREATE INDEX IF NOT EXISTS idx_pending_purges_phase
    ON pending_purges (space_id, phase);

CREATE INDEX IF NOT EXISTS idx_pending_purges_incomplete
    ON pending_purges (space_id)
    WHERE phase <> 'completed';

CREATE INDEX IF NOT EXISTS idx_pending_purges_successor
    ON pending_purges (space_id, new_note_id)
    WHERE new_note_id IS NOT NULL;

CREATE TABLE IF NOT EXISTS account_catalog_receipts (
    owner_id TEXT NOT NULL,
    actor_id TEXT NOT NULL,
    command_key TEXT NOT NULL,
    request_hash BLOB NOT NULL CHECK (typeof(request_hash) = 'blob' AND length(request_hash) = 32),
    result_msgpack BLOB CHECK (result_msgpack IS NULL OR (typeof(result_msgpack) = 'blob' AND length(result_msgpack) BETWEEN 1 AND 4096)),
    PRIMARY KEY (owner_id, actor_id, command_key)
);

CREATE TABLE IF NOT EXISTS collab_checkpoints (
    space_id TEXT NOT NULL,
    note_id TEXT NOT NULL,
    snapshot_lease_epoch INTEGER NOT NULL DEFAULT 0 CHECK (snapshot_lease_epoch >= 0),
    snapshot_update_seq INTEGER NOT NULL DEFAULT 0 CHECK (snapshot_update_seq >= 0),
    carrier_dirty INTEGER NOT NULL DEFAULT 0 CHECK (carrier_dirty IN (0, 1)),
    PRIMARY KEY (space_id, note_id),
    FOREIGN KEY (space_id, note_id) REFERENCES collab_sessions (space_id, note_id) ON DELETE CASCADE
);

CREATE TABLE IF NOT EXISTS vault_bindings (
    space_id TEXT NOT NULL,
    binding_generation BLOB NOT NULL CHECK (typeof(binding_generation) = 'blob' AND length(binding_generation) = 32),
    history_incarnation BLOB NOT NULL CHECK (typeof(history_incarnation) = 'blob' AND length(history_incarnation) = 16),
    root_identity BLOB NOT NULL CHECK (typeof(root_identity) = 'blob' AND length(root_identity) = 32),
    actor_id TEXT NOT NULL,
    acknowledged_seq INTEGER NOT NULL CHECK (acknowledged_seq >= 0),
    active INTEGER NOT NULL CHECK (active IN (0, 1)),
    PRIMARY KEY (space_id, binding_generation),
    FOREIGN KEY (space_id) REFERENCES spaces (space_id)
);

CREATE UNIQUE INDEX IF NOT EXISTS uq_vault_bindings_active
    ON vault_bindings (space_id) WHERE active = 1;

CREATE INDEX IF NOT EXISTS idx_vault_bindings_root
    ON vault_bindings (space_id, root_identity, binding_generation);

CREATE TABLE IF NOT EXISTS vault_observations (
    space_id TEXT NOT NULL,
    binding_generation BLOB NOT NULL CHECK (typeof(binding_generation) = 'blob' AND length(binding_generation) = 32),
    note_id TEXT NOT NULL,
    rel_path TEXT NOT NULL,
    path_key TEXT COLLATE BINARY NOT NULL,
    path_key_blake3 BLOB NOT NULL CHECK (typeof(path_key_blake3) = 'blob' AND length(path_key_blake3) = 32),
    disk_identity BLOB NOT NULL CHECK (typeof(disk_identity) = 'blob' AND length(disk_identity) = 32),
    byte_size INTEGER NOT NULL CHECK (byte_size >= 0),
    mtime_seconds INTEGER NOT NULL,
    mtime_nanos INTEGER NOT NULL CHECK (mtime_nanos BETWEEN 0 AND 999999999),
    disk_digest BLOB NOT NULL CHECK (typeof(disk_digest) = 'blob' AND length(disk_digest) = 32),
    observed_revision TEXT NOT NULL,
    carrier_digest BLOB NOT NULL CHECK (typeof(carrier_digest) = 'blob' AND length(carrier_digest) = 32),
    ancestors_json TEXT NOT NULL,
    PRIMARY KEY (space_id, binding_generation, note_id),
    FOREIGN KEY (space_id, binding_generation) REFERENCES vault_bindings (space_id, binding_generation),
    FOREIGN KEY (space_id, note_id) REFERENCES note_heads (space_id, note_id)
);

CREATE UNIQUE INDEX IF NOT EXISTS uq_vault_observations_path
    ON vault_observations (space_id, binding_generation, path_key);

CREATE INDEX IF NOT EXISTS idx_vault_observations_note
    ON vault_observations (space_id, note_id);

CREATE INDEX IF NOT EXISTS idx_vault_observations_path_digest
    ON vault_observations (space_id, path_key_blake3, binding_generation);

CREATE INDEX IF NOT EXISTS idx_vault_observations_identity
    ON vault_observations (space_id, disk_identity, binding_generation);

CREATE INDEX IF NOT EXISTS idx_vault_observations_digest
    ON vault_observations (space_id, disk_digest, binding_generation);

CREATE TABLE IF NOT EXISTS vault_handoffs (
    space_id TEXT NOT NULL,
    binding_generation BLOB NOT NULL CHECK (typeof(binding_generation) = 'blob' AND length(binding_generation) = 32),
    note_id TEXT NOT NULL,
    rel_path TEXT NOT NULL,
    path_key TEXT COLLATE BINARY NOT NULL,
    path_key_blake3 BLOB NOT NULL CHECK (typeof(path_key_blake3) = 'blob' AND length(path_key_blake3) = 32),
    disk_identity BLOB NOT NULL CHECK (typeof(disk_identity) = 'blob' AND length(disk_identity) = 32),
    byte_size INTEGER NOT NULL CHECK (byte_size >= 0),
    mtime_seconds INTEGER NOT NULL,
    mtime_nanos INTEGER NOT NULL CHECK (mtime_nanos BETWEEN 0 AND 999999999),
    disk_digest BLOB NOT NULL CHECK (typeof(disk_digest) = 'blob' AND length(disk_digest) = 32),
    observed_revision TEXT NOT NULL,
    carrier_digest BLOB NOT NULL CHECK (typeof(carrier_digest) = 'blob' AND length(carrier_digest) = 32),
    ancestors_json TEXT NOT NULL,
    successor_note_id TEXT,
    successor_revision TEXT,
    purge_seq INTEGER NOT NULL CHECK (purge_seq >= 1),
    PRIMARY KEY (space_id, binding_generation, note_id),
    FOREIGN KEY (space_id, binding_generation) REFERENCES vault_bindings (space_id, binding_generation),
    CHECK ((successor_note_id IS NULL) = (successor_revision IS NULL))
);

CREATE INDEX IF NOT EXISTS idx_vault_handoffs_note
    ON vault_handoffs (space_id, note_id, binding_generation);

CREATE INDEX IF NOT EXISTS idx_vault_handoffs_successor
    ON vault_handoffs (space_id, successor_note_id, binding_generation);

CREATE INDEX IF NOT EXISTS idx_vault_handoffs_path
    ON vault_handoffs (space_id, path_key_blake3, binding_generation);

CREATE INDEX IF NOT EXISTS idx_vault_handoffs_identity
    ON vault_handoffs (space_id, disk_identity, binding_generation);

CREATE INDEX IF NOT EXISTS idx_vault_handoffs_digest
    ON vault_handoffs (space_id, disk_digest, binding_generation);

-- Archive privacy invalidation triggers: share the commit of privacy mutations.
CREATE TRIGGER IF NOT EXISTS archive_privacy_note_heads
AFTER UPDATE OF lifecycle_state, doc_class, visibility_mask ON note_heads
WHEN (
    (OLD.lifecycle_state <> 'purged' AND NEW.lifecycle_state = 'purged')
    OR (OLD.lifecycle_state = 'active' AND (
        NEW.lifecycle_state <> 'active'
        OR OLD.doc_class <> NEW.doc_class
        OR OLD.visibility_mask <> NEW.visibility_mask
    ))
)
BEGIN
    INSERT INTO archive_privacy(space_id, generation) VALUES (NEW.space_id, 1)
        ON CONFLICT(space_id) DO UPDATE SET generation = archive_privacy.generation + 1;
    DELETE FROM archive_export_cuts WHERE space_id = NEW.space_id;
END;

CREATE TRIGGER IF NOT EXISTS archive_privacy_folder_heads
AFTER UPDATE OF lifecycle_state ON folder_heads
WHEN (OLD.lifecycle_state = 'active' AND NEW.lifecycle_state <> 'active')
BEGIN
    INSERT INTO archive_privacy(space_id, generation) VALUES (NEW.space_id, 1)
        ON CONFLICT(space_id) DO UPDATE SET generation = archive_privacy.generation + 1;
    DELETE FROM archive_export_cuts WHERE space_id = NEW.space_id;
END;

CREATE TRIGGER IF NOT EXISTS archive_privacy_chat_entries
AFTER UPDATE OF kind, checkpoint_stale, ext_space_tainted ON chat_entries
WHEN (
    (OLD.kind <> 'redacted' AND NEW.kind = 'redacted')
    OR (OLD.checkpoint_stale = 0 AND NEW.checkpoint_stale <> 0)
    OR (OLD.ext_space_tainted = 0 AND NEW.ext_space_tainted <> 0)
)
BEGIN
    INSERT INTO archive_privacy(space_id, generation) VALUES (NEW.space_id, 1)
        ON CONFLICT(space_id) DO UPDATE SET generation = archive_privacy.generation + 1;
    DELETE FROM archive_export_cuts WHERE space_id = NEW.space_id;
END;

CREATE TRIGGER IF NOT EXISTS archive_privacy_chat_threads
AFTER UPDATE OF ext_space_tainted_mask, project_folder_id, kind, owner_id ON chat_threads
WHEN (
    OLD.ext_space_tainted_mask <> NEW.ext_space_tainted_mask
    OR OLD.kind <> NEW.kind
    OR OLD.owner_id <> NEW.owner_id
    OR COALESCE(OLD.project_folder_id, '') <> COALESCE(NEW.project_folder_id, '')
)
BEGIN
    INSERT INTO archive_privacy(space_id, generation) VALUES (NEW.space_id, 1)
        ON CONFLICT(space_id) DO UPDATE SET generation = archive_privacy.generation + 1;
    DELETE FROM archive_export_cuts WHERE space_id = NEW.space_id;
END;

CREATE TRIGGER IF NOT EXISTS archive_privacy_spaces
AFTER UPDATE OF lifecycle_state, history_incarnation ON spaces
WHEN (
    (OLD.lifecycle_state = 'active' AND NEW.lifecycle_state <> 'active')
    OR OLD.history_incarnation <> NEW.history_incarnation
)
BEGIN
    INSERT INTO archive_privacy(space_id, generation) VALUES (NEW.space_id, 1)
        ON CONFLICT(space_id) DO UPDATE SET generation = archive_privacy.generation + 1;
    DELETE FROM archive_export_cuts WHERE space_id = NEW.space_id;
END;

-- Archive versioned export shadow triggers: capture first pre-image while a cut holds the Space.
CREATE TRIGGER IF NOT EXISTS archive_cut_update_folder_heads
BEFORE UPDATE OF parent_folder_id, is_root, slug, lifecycle_state ON folder_heads
BEGIN
    INSERT INTO archive_export_shadows(backup_id, space_id, entity_kind, entity_id, payload, thread_title)
    SELECT c.backup_id, OLD.space_id, 'folder', OLD.folder_id,
           json_array(OLD.parent_folder_id, OLD.is_root, OLD.slug, OLD.lifecycle_state), NULL
    FROM archive_export_cuts c
    WHERE c.space_id = OLD.space_id AND OLD.created_seq <= c.cutoff_seq
    ON CONFLICT(backup_id, space_id, entity_kind, entity_id) DO NOTHING;
END;

CREATE TRIGGER IF NOT EXISTS archive_cut_delete_folder_heads
BEFORE DELETE ON folder_heads
BEGIN
    INSERT INTO archive_export_shadows(backup_id, space_id, entity_kind, entity_id, payload, thread_title)
    SELECT c.backup_id, OLD.space_id, 'folder', OLD.folder_id,
           json_array(OLD.parent_folder_id, OLD.is_root, OLD.slug, OLD.lifecycle_state), NULL
    FROM archive_export_cuts c
    WHERE c.space_id = OLD.space_id AND OLD.created_seq <= c.cutoff_seq
    ON CONFLICT(backup_id, space_id, entity_kind, entity_id) DO NOTHING;
END;

CREATE TRIGGER IF NOT EXISTS archive_cut_update_note_heads
BEFORE UPDATE OF parent_folder_id, slug, doc_class, content_blake3, lifecycle_state ON note_heads
BEGIN
    INSERT INTO archive_export_shadows(backup_id, space_id, entity_kind, entity_id, payload, thread_title)
    SELECT c.backup_id, OLD.space_id, 'note', OLD.note_id,
           json_array(
               OLD.parent_folder_id,
               OLD.slug,
               OLD.doc_class,
               CASE WHEN OLD.content_blake3 IS NULL THEN NULL ELSE lower(hex(OLD.content_blake3)) END,
               OLD.lifecycle_state
           ),
           NULL
    FROM archive_export_cuts c
    WHERE c.space_id = OLD.space_id AND OLD.created_seq <= c.cutoff_seq
    ON CONFLICT(backup_id, space_id, entity_kind, entity_id) DO NOTHING;
END;

CREATE TRIGGER IF NOT EXISTS archive_cut_delete_note_heads
BEFORE DELETE ON note_heads
BEGIN
    INSERT INTO archive_export_shadows(backup_id, space_id, entity_kind, entity_id, payload, thread_title)
    SELECT c.backup_id, OLD.space_id, 'note', OLD.note_id,
           json_array(
               OLD.parent_folder_id,
               OLD.slug,
               OLD.doc_class,
               CASE WHEN OLD.content_blake3 IS NULL THEN NULL ELSE lower(hex(OLD.content_blake3)) END,
               OLD.lifecycle_state
           ),
           NULL
    FROM archive_export_cuts c
    WHERE c.space_id = OLD.space_id AND OLD.created_seq <= c.cutoff_seq
    ON CONFLICT(backup_id, space_id, entity_kind, entity_id) DO NOTHING;
END;

CREATE TRIGGER IF NOT EXISTS archive_cut_update_chat_threads
BEFORE UPDATE OF owner_id, kind, title, project_folder_id, ext_space_tainted_mask, head_leaf_seq, next_entry_seq ON chat_threads
BEGIN
    INSERT INTO archive_export_shadows(backup_id, space_id, entity_kind, entity_id, payload, thread_title)
    SELECT c.backup_id, OLD.space_id, 'thread', OLD.thread_id,
           json_array(OLD.owner_id, OLD.kind, OLD.project_folder_id, OLD.ext_space_tainted_mask, OLD.head_leaf_seq, OLD.next_entry_seq),
           OLD.title
    FROM archive_export_cuts c
    WHERE c.space_id = OLD.space_id AND OLD.created_seq <= c.cutoff_seq
    ON CONFLICT(backup_id, space_id, entity_kind, entity_id) DO NOTHING;
END;

CREATE TRIGGER IF NOT EXISTS archive_cut_delete_chat_threads
BEFORE DELETE ON chat_threads
BEGIN
    INSERT INTO archive_export_shadows(backup_id, space_id, entity_kind, entity_id, payload, thread_title)
    SELECT c.backup_id, OLD.space_id, 'thread', OLD.thread_id,
           json_array(OLD.owner_id, OLD.kind, OLD.project_folder_id, OLD.ext_space_tainted_mask, OLD.head_leaf_seq, OLD.next_entry_seq),
           OLD.title
    FROM archive_export_cuts c
    WHERE c.space_id = OLD.space_id AND OLD.created_seq <= c.cutoff_seq
    ON CONFLICT(backup_id, space_id, entity_kind, entity_id) DO NOTHING;
END;
