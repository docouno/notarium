-- Run under the restore advisory lock before naming any witness columns.
-- The journal must exist throughout recovery. Each store bootstraps separately.
-- Keyring bootstrap and cursor rebinding decode complete Control rows.
-- Ready replay reads a subset, but the same shape must permit both paths.
WITH required(relation_name, column_name, type_name, not_null) AS (VALUES
    ('notarium_restore.readiness', 'singleton', 'int4', TRUE),
    ('notarium_restore.readiness', 'installation_id', 'text', TRUE),
    ('notarium_restore.readiness', 'archive_digest', 'bytea', TRUE),
    ('notarium_restore.readiness', 'object_namespace', 'bytea', TRUE),
    ('notarium_restore.readiness', 'namespace_owner', 'bytea', TRUE),
    ('notarium_restore.readiness', 'histories', 'text', TRUE),
    ('notarium_restore.readiness', 'canonical_loaded', 'bool', TRUE),
    ('notarium_restore.readiness', 'phase', 'text', TRUE),
    ('v1_control.v1_storage_epoch', 'singleton', 'int8', TRUE),
    ('v1_control.v1_storage_epoch', 'epoch_version', 'int8', TRUE),
    ('v1_control.v1_storage_epoch', 'state', 'text', TRUE),
    ('v1_control.v1_storage_epoch', 'installation_id', 'text', TRUE),
    ('v1_control.v1_storage_epoch', 'receipt_sha256', 'bytea', FALSE),
    ('v1_control.v1_storage_epoch', 'receipt_json', 'text', FALSE),
    ('v1_control._sqlx_migrations', 'version', 'int8', TRUE),
    ('v1_control._sqlx_migrations', 'success', 'bool', TRUE),
    ('v1_control._sqlx_migrations', 'checksum', 'bytea', TRUE),
    ('v1_control.secret_keyring', 'key_id', 'text', TRUE),
    ('v1_control.secret_keyring', 'key_hash', 'text', TRUE),
    ('v1_control.secret_keyring', 'generation', 'int8', TRUE),
    ('v1_control.secret_keyring', 'state', 'text', TRUE),
    ('v1_control.secret_keyring', 'canary', 'text', TRUE),
    ('v1_control.secret_keyring', 'created_at', 'int8', TRUE),
    ('v1_control.secret_keyring', 'retired_at', 'int8', FALSE),
    ('v1_control.control_operations', 'operation_id', 'text', TRUE),
    ('v1_control.control_operations', 'command_key', 'text', TRUE),
    ('v1_control.control_operations', 'kind', 'text', TRUE),
    ('v1_control.control_operations', 'target_space', 'text', TRUE),
    ('v1_control.control_operations', 'state', 'text', TRUE),
    ('v1_control.control_operations', 'payload_hash', 'bytea', TRUE),
    ('v1_control.control_operations', 'payload', 'text', TRUE),
    ('v1_control.control_operations', 'canonical_receipt', 'text', FALSE),
    ('v1_control.control_operations', 'next_action', 'text', TRUE),
    ('v1_control.control_operations', 'updated_at', 'int8', TRUE),
    ('v1_canonical.schema_meta', 'singleton_id', 'int4', TRUE),
    ('v1_canonical.schema_meta', 'schema_version', 'int4', TRUE),
    ('v1_canonical.schema_meta', 'epoch_version', 'int4', TRUE),
    ('v1_canonical.schema_meta', 'installation_id', 'text', TRUE),
    ('v1_canonical.schema_meta', 'migration_state', 'text', TRUE),
    ('v1_canonical.schema_meta', 'manifest_checksum', 'bytea', TRUE),
    ('v1_canonical.spaces', 'space_id', 'text', TRUE),
    ('v1_canonical.spaces', 'history_incarnation', 'bytea', TRUE),
    ('v1_canonical.spaces', 'last_seq', 'int8', TRUE),
    ('v1_canonical.spaces', 'active_epoch', 'int8', TRUE)
), checked AS (
    SELECT split_part(r.relation_name, '.', 1) AS schema_name,
           r.relation_name = 'v1_control._sqlx_migrations' AS ledger,
           c.oid IS NOT NULL AS installed,
           a.attnum IS NOT NULL AS valid
      FROM required r
      LEFT JOIN pg_catalog.pg_class c ON c.oid = to_regclass(r.relation_name)
      LEFT JOIN pg_catalog.pg_attribute a ON a.attrelid = c.oid
           AND c.relkind = 'r' AND c.relpersistence = 'p'
           AND a.attname = r.column_name::name AND a.atttypid = r.type_name::regtype
           AND a.attnotnull = r.not_null AND NOT a.attisdropped
), stores AS (
    -- SQLx can create its ledger before committing the Control migration.
    -- Once a store has any non-ledger relation in its schema, all of its
    -- required witnesses must be intact.
    SELECT schema_name, bool_and(valid) AS complete,
           bool_and(NOT installed OR (ledger AND valid))
           AND NOT EXISTS (
               SELECT 1
                 FROM pg_catalog.pg_class c
                 JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace
                WHERE n.nspname = checked.schema_name
                  AND c.relkind IN ('r', 'p', 'v', 'm', 'f')
                  AND NOT (checked.schema_name = 'v1_control' AND c.relname = '_sqlx_migrations')
           ) AS uninitialized
      FROM checked
     GROUP BY schema_name
)
SELECT to_regnamespace('notarium_restore') IS NOT NULL AS reserved,
       bool_and(complete OR (schema_name <> 'notarium_restore' AND uninitialized)) AS consistent,
       bool_and(complete) AS complete
  FROM stores
