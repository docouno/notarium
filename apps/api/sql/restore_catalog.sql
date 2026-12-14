-- Run under the restore advisory lock before naming any witness columns.
-- During a new restore only the journal is required until both stores load.
WITH required(relation_name, column_name, type_name) AS (VALUES
    ('notarium_restore.readiness', 'singleton', 'int4'),
    ('notarium_restore.readiness', 'installation_id', 'text'),
    ('notarium_restore.readiness', 'archive_digest', 'bytea'),
    ('notarium_restore.readiness', 'object_namespace', 'bytea'),
    ('notarium_restore.readiness', 'namespace_owner', 'bytea'),
    ('notarium_restore.readiness', 'histories', 'text'),
    ('notarium_restore.readiness', 'canonical_loaded', 'bool'),
    ('notarium_restore.readiness', 'phase', 'text'),
    ('v1_control.v1_storage_epoch', 'singleton', 'int8'),
    ('v1_control.v1_storage_epoch', 'epoch_version', 'int8'),
    ('v1_control.v1_storage_epoch', 'state', 'text'),
    ('v1_control.v1_storage_epoch', 'installation_id', 'text'),
    ('v1_control._sqlx_migrations', 'version', 'int8'),
    ('v1_control._sqlx_migrations', 'success', 'bool'),
    ('v1_control._sqlx_migrations', 'checksum', 'bytea'),
    ('v1_control.secret_keyring', 'key_id', 'text'),
    ('v1_control.secret_keyring', 'key_hash', 'text'),
    ('v1_control.secret_keyring', 'generation', 'int8'),
    ('v1_control.secret_keyring', 'state', 'text'),
    ('v1_control.secret_keyring', 'canary', 'text'),
    ('v1_control.secret_keyring', 'retired_at', 'int8'),
    ('v1_canonical.schema_meta', 'singleton_id', 'int4'),
    ('v1_canonical.schema_meta', 'schema_version', 'int4'),
    ('v1_canonical.schema_meta', 'epoch_version', 'int4'),
    ('v1_canonical.schema_meta', 'installation_id', 'text'),
    ('v1_canonical.schema_meta', 'migration_state', 'text'),
    ('v1_canonical.schema_meta', 'manifest_checksum', 'bytea'),
    ('v1_canonical.spaces', 'space_id', 'text'),
    ('v1_canonical.spaces', 'history_incarnation', 'bytea'),
    ('v1_canonical.spaces', 'last_seq', 'int8'),
    ('v1_canonical.spaces', 'active_epoch', 'int8')
), checked AS (
    SELECT r.relation_name = 'notarium_restore.readiness' AS is_journal,
           a.attnum IS NOT NULL AS present
      FROM required r
      LEFT JOIN pg_catalog.pg_class c ON c.oid = to_regclass(r.relation_name)
           AND c.relkind = 'r' AND c.relpersistence = 'p'
      LEFT JOIN pg_catalog.pg_attribute a ON a.attrelid = c.oid
           AND a.attname = r.column_name::name AND a.atttypid = r.type_name::regtype
           AND a.attnotnull = (r.column_name <> 'retired_at')
           AND NOT a.attisdropped
)
SELECT to_regnamespace('notarium_restore') IS NOT NULL AS reserved,
       bool_and(present) FILTER (WHERE is_journal) AS journal,
       bool_and(present) FILTER (WHERE NOT is_journal) AS witnesses
  FROM checked
