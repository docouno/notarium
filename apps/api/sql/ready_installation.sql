-- Both stores must observe the same ready installation before bootstrap.
SELECT r.installation_id, r.object_namespace
  FROM notarium_restore.readiness r
  JOIN v1_control.v1_storage_epoch e ON e.installation_id = r.installation_id
  JOIN v1_canonical.schema_meta c ON c.installation_id = r.installation_id
 WHERE r.singleton = 1 AND r.canonical_loaded AND r.phase = 'ready'
   AND octet_length(r.namespace_owner) = 16 AND octet_length(r.archive_digest) = 32
   AND octet_length(r.object_namespace) = 32 AND octet_length(r.histories) BETWEEN 1 AND 32 * 1024 * 1024
   AND e.singleton = 1 AND e.state = 'ready' AND e.epoch_version = $1
   AND c.singleton_id = 1 AND c.migration_state = 'ready' AND c.epoch_version = $1
