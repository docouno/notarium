use notarium_core::{error::PortError, ids::ProjectionGeneration};
use sqlx::PgPool;

use super::{internal, parse_generation};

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
