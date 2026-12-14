-- Run under the restore advisory lock, before naming any journal columns.
-- The reserved schema may exist before the two stores have been loaded.
SELECT to_regnamespace('notarium_restore') IS NOT NULL AS reserved,
       (SELECT count(*) = 8
          FROM pg_catalog.pg_class c
          JOIN pg_catalog.pg_attribute a ON a.attrelid = c.oid
         WHERE c.oid = to_regclass('notarium_restore.readiness')
           AND c.relkind = 'r' AND c.relpersistence = 'p'
           AND a.attnotnull AND NOT a.attisdropped
           AND ((a.attname = 'singleton' AND a.atttypid = 'int4'::regtype)
             OR (a.attname = 'canonical_loaded' AND a.atttypid = 'bool'::regtype)
             OR (a.attname IN ('installation_id', 'histories', 'phase') AND a.atttypid = 'text'::regtype)
             OR (a.attname IN ('archive_digest', 'object_namespace', 'namespace_owner') AND a.atttypid = 'bytea'::regtype))
       ) AS journal,
       (SELECT count(*) = 3
          FROM pg_catalog.pg_class
         WHERE relkind = 'r' AND relpersistence = 'p'
           AND oid IN (to_regclass('v1_control.v1_storage_epoch'),
                       to_regclass('v1_canonical.schema_meta'),
                       to_regclass('v1_canonical.spaces'))
       ) AS witnesses
