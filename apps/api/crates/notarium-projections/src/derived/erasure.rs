use std::sync::Arc;

use notarium_canonical::ProjectionErasures;
use notarium_core::{epoch::DataRoot, error::PortError, ids::ProjectionGeneration};
use sqlx::PgPool;

use super::{
    Database, DerivedStore, GenerationFiles, internal, invalid_row, parse_generation,
    schema::{MetadataState, lock_space_guard_with_origin, metadata_present, metadata_state},
    sql::value,
    write::erase_guarded,
};

impl DerivedStore {
    /// Sweep retained and in-progress generations without creating a database
    /// or initializing a schema that reclamation has already removed.
    pub(crate) async fn erase_related(
        &self,
        root: &DataRoot,
        erasures: &ProjectionErasures,
        maintenance: impl Clone + Send + 'static,
    ) -> Result<(), PortError> {
        for generation in self.related_generations(root).await? {
            if generation == self.generation() {
                continue;
            }
            let (database, schema, lease) = if let Some((pool, name)) =
                self.database.postgres_config()
            {
                let (prefix, _) = name.rsplit_once("_g").ok_or_else(invalid_row)?;
                let schema = format!("{prefix}_g{}", generation.get());
                (
                    Database::existing_postgres(pool, &schema)?,
                    Some(schema),
                    None,
                )
            } else {
                let lease = GenerationFiles::hold(root, generation).await?;
                let database = Database::existing_sqlite_writer(root.derived(generation)).await?;
                (database, None, Some(lease))
            };
            let erasures = erasures.clone();
            Arc::new(database)
                .write_adaptive((lease, maintenance.clone()), move |mut tx| {
                    Box::pin(async move {
                        if let Some(schema) = schema {
                            // Share the lifetime lock with schema reclamation.
                            tx.execute(
                                "SELECT pg_advisory_xact_lock_shared(hashtextextended(?, 251850))",
                                vec![value(&schema)],
                            )
                            .await?;
                        }
                        // Only the current format can use guarded erasure SQL.
                        // Obsolete generations cannot be opened for reads and
                        // are reclaimed whole after promotion releases their
                        // durable selection and the last retained lease closes.
                        if !metadata_present(&mut tx).await?
                            || metadata_state(&mut tx, "derived_schema_meta", generation).await?
                                != MetadataState::Current
                        {
                            return Ok(((), false));
                        }
                        let (guard, _) =
                            lock_space_guard_with_origin(&mut tx, &erasures.scope).await?;
                        if guard.incarnation != erasures.scope.incarnation {
                            return Ok(((), false));
                        }
                        let redacted = erasures
                            .redacted
                            .into_iter()
                            .map(|row| (row.thread, row.entry))
                            .collect::<Vec<_>>();
                        erase_guarded(
                            &mut tx,
                            &erasures.scope,
                            erasures.through,
                            &erasures.purged,
                            &redacted,
                        )
                        .await?;
                        Ok(((), true))
                    })
                })
                .await?;
        }
        Ok(())
    }
}

pub(super) async fn postgres_generation_inventory(
    pool: &PgPool,
    prefix: &str,
) -> Result<Vec<ProjectionGeneration>, PortError> {
    let prefix = format!("{prefix}_g");
    let schemas: Vec<String> = sqlx::query_scalar(
        "SELECT nspname::TEXT FROM pg_catalog.pg_namespace
         WHERE left(nspname::TEXT, length($1)) = $1 ORDER BY nspname",
    )
    .bind(&prefix)
    .fetch_all(pool)
    .await
    .map_err(|_| internal("projection_generation_inventory"))?;
    let mut generations = schemas
        .iter()
        .filter_map(|schema| parse_generation(&prefix, schema))
        .collect::<Vec<_>>();
    generations.sort_unstable();
    Ok(generations)
}
