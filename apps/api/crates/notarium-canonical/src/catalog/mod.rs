//! Canonical-owned metadata consumed by the account and control services.
const LIST_PROJECTS_SQLITE: &str = "SELECT folder_id, created_seq
    FROM folder_heads
    WHERE space_id=$1 AND folder_id>$2 AND lifecycle_state='active' AND is_project=1
    AND ($3='' OR folder_id=$3)
    ORDER BY folder_id
    LIMIT $4";
const LIST_PROJECTS_PG: &str = "SELECT folder_id, created_seq
    FROM folder_heads
    WHERE space_id=$1 AND folder_id COLLATE \"C\" > $2 AND lifecycle_state='active' AND is_project=1
    AND ($3='' OR folder_id=$3)
    ORDER BY folder_id COLLATE \"C\"
    LIMIT $4";

use crate::{
    CanonicalStore, SpaceRecord,
    codec::{internal_not_committed, normalize_slug_key},
    domain::common::{build_resource_facts_tx, load_note_head_row_tx},
    runtime::{load_folder_head_row, load_space_record},
    sql_exec::BackendConn,
};
use notarium_core::{
    DomainError,
    auth::*,
    classes::DocClass,
    error::{PortError, ValidationReason},
    ids::*,
    model::*,
    ports::*,
    receipt::AccountCommandIdentity,
};
use serde::{Deserialize, Serialize};

macro_rules! db {
    (read $($args:tt)*) => {
        db!($($args)*).map_err(|err| crate::runtime::pg_read_error("canonical_catalog_query", err))
    };
    (write $($args:tt)*) => {
        db!($($args)*).map_err(|err| internal_not_committed("canonical_catalog_query", err.to_string()))
    };
    ($tx:expr, $expr:expr, $method:ident $(,$arg:expr)* $(,)?) => {{
        match $tx {
            BackendConn::Sqlite(conn) => $expr$(.bind($arg))*.$method(&mut **conn).await,
            BackendConn::Postgres(conn) => $expr$(.bind($arg))*.$method(&mut **conn).await,
        }
    }}
}
mod abilities;
#[cfg(feature = "test-support")]
pub use memory::MEMORY_UNDONE_SLOT_SQL;
mod commands;
pub(crate) mod egress;
pub(crate) mod memory;

fn catalog_space(record: SpaceRecord) -> CatalogSpace {
    CatalogSpace {
        space: record.space,
        slug: record.slug,
        history: record.scope,
        last_seq: record.last_seq,
    }
}

async fn folder_metadata(
    tx: &mut BackendConn<'_>,
    auth: &EngineAuthContext,
    space: &SpaceRecord,
    reference: FolderRef,
) -> Result<(CatalogFolder, crate::runtime::FolderHeadRow), PortError> {
    let mut ancestry = crate::domain::common::FolderAncestryCache::default();
    folder_metadata_cached(tx, auth, space, reference, &mut ancestry).await
}

async fn folder_metadata_cached(
    tx: &mut BackendConn<'_>,
    auth: &EngineAuthContext,
    space: &SpaceRecord,
    reference: FolderRef,
    ancestry_cache: &mut crate::domain::common::FolderAncestryCache,
) -> Result<(CatalogFolder, crate::runtime::FolderHeadRow), PortError> {
    if !auth.spaces().contains_key(&reference.space_id) || reference.space_id != space.space.id {
        return Err(DomainError::ResourceNotFound.into());
    }
    let row = load_folder_head_row(tx, &reference.space_id, &reference.folder_id).await?;
    ancestry_cache.insert_preloaded_row(space.space.id.clone(), row.clone());
    let ancestry = ancestry_cache
        .load_ancestry_tx(tx, &reference.space_id, &reference.folder_id, true)
        .await?;
    auth.can_view_folder(&space.space, &reference.folder_id, &ancestry.ancestors)?;
    Ok((
        CatalogFolder {
            reference,
            space: space.space.clone(),
            lifecycle: row.lifecycle,
            ancestor_folders: ancestry.ancestors,
            write_locked: ancestry.write_locked,
        },
        row,
    ))
}

fn project_info(
    folder: CatalogFolder,
    row: crate::runtime::FolderHeadRow,
) -> Result<ProjectInfo, PortError> {
    if !row.is_project {
        return Err(DomainError::ResourceNotFound.into());
    }
    let project_slug = row
        .project_slug
        .ok_or_else(|| DomainError::validation(ValidationReason::InvalidState))?;
    Ok(ProjectInfo {
        folder: folder.reference,
        name: row.display_name,
        project_slug,
    })
}

async fn note_metadata(
    tx: &mut BackendConn<'_>,
    auth: &EngineAuthContext,
    space: &SpaceRecord,
    reference: NoteRef,
) -> Result<CatalogNote, PortError> {
    let mut ancestry = crate::domain::common::FolderAncestryCache::default();
    note_metadata_with_digest(tx, auth, space, reference, &mut ancestry)
        .await
        .map(|(note, _)| note)
}

async fn note_metadata_with_digest(
    tx: &mut BackendConn<'_>,
    auth: &EngineAuthContext,
    space: &SpaceRecord,
    reference: NoteRef,
    ancestry: &mut crate::domain::common::FolderAncestryCache,
) -> Result<(CatalogNote, Option<ContentDigest>), PortError> {
    if !auth.spaces().contains_key(&reference.space_id) || reference.space_id != space.space.id {
        return Err(DomainError::ResourceNotFound.into());
    }
    if crate::runtime::is_note_purge_fenced_tx(tx, &reference.space_id, reference.note_id.as_str())
        .await?
    {
        return Err(DomainError::ResourceNotFound.into());
    }
    let row = load_note_head_row_tx(tx, &reference.space_id, &reference.note_id).await?;
    if row.lifecycle != Lifecycle::Active {
        return Err(DomainError::ResourceNotFound.into());
    }
    let (facts, _) = ancestry
        .build_resource_facts_tx(
            tx,
            &space.space,
            &row.parent_folder_id,
            row.doc_class,
            Some(reference.note_id.clone()),
            true,
            Some(auth),
        )
        .await?;
    auth.can_view_resource(&facts)?;
    Ok((
        CatalogNote {
            reference,
            lifecycle: row.lifecycle,
            facts,
        },
        row.content_digest,
    ))
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Cursor<K> {
    scope: String,
    after: K,
}

fn continuation<K: serde::de::DeserializeOwned>(
    page: &ControlPageRequest,
    scope: &str,
) -> Result<Option<K>, PortError> {
    page.continuation()
        .map(|raw| {
            let stale = || DomainError::validation(ValidationReason::CursorStale);
            if raw.len() > 2048 {
                return Err(stale().into());
            }
            let value: Cursor<K> = serde_json::from_str(raw).map_err(|_| stale())?;
            if value.scope != scope {
                return Err(stale().into());
            }
            Ok(value.after)
        })
        .transpose()
}
fn encode_cursor<K: Serialize>(scope: String, after: K) -> Result<String, PortError> {
    serde_json::to_string(&Cursor { scope, after })
        .map_err(|e| internal_not_committed("catalog_cursor", e.to_string()))
}
// A catalog candidate can still be filtered by the consumer. Its creation
// event is a stable, indexed cursor position without exposing the entity ID.
async fn cursor_entity(
    tx: &mut BackendConn<'_>,
    space: &SpaceId,
    kind: &str,
    seq: i64,
) -> Result<String, PortError> {
    db!(
        read tx,
        sqlx::query_scalar("SELECT entity_id FROM change_log WHERE space_id=$1 AND space_seq=$2 AND entity_type=$3 AND op_kind='create'"),
        fetch_optional,
        space.as_str(),
        seq,
        kind
    )?.ok_or_else(|| DomainError::validation(ValidationReason::CursorStale).into())
}
fn digest(value: impl Serialize) -> Result<String, PortError> {
    let bytes = crate::codec::encode_msgpack(&value)?;
    Ok(blake3::hash(&bytes).to_hex().to_string())
}

impl ControlCatalogPort for CanonicalStore {
    fn disclosure(
        &self,
        ctx: AccountContext,
        source: CatalogDisclosure,
    ) -> PortFuture<'_, notarium_core::classes::CanonicalMetadataContent> {
        Box::pin(egress::metadata(self, ctx, source))
    }
    fn folder_disclosures(
        &self,
        ctx: AccountContext,
        folders: Vec<FolderRef>,
    ) -> PortFuture<'_, Vec<notarium_core::classes::CanonicalMetadataContent>> {
        Box::pin(egress::folder_disclosures(self, ctx, folders))
    }
    fn existing_projects(
        &self,
        ctx: AccountContext,
        projects: Vec<FolderRef>,
    ) -> PortFuture<'_, Vec<FolderRef>> {
        Box::pin(async move {
            if projects.is_empty() {
                return Ok(Vec::new());
            }
            let budget = ctx.budget.clone();
            self.with_read_tx_budget(Some(&budget), move |tx| {
                Box::pin(async move {
                    let mut spaces =
                        std::collections::BTreeMap::<SpaceId, Option<SpaceRecord>>::new();
                    let mut by_space = std::collections::BTreeMap::<SpaceId, Vec<FolderId>>::new();
                    for reference in &projects {
                        if ctx
                            .auth()
                            .spaces()
                            .get(&reference.space_id)
                            .is_some_and(|grant| !grant.read_classes.is_empty())
                        {
                            by_space
                                .entry(reference.space_id.clone())
                                .or_default()
                                .push(reference.folder_id.clone());
                        }
                    }
                    let mut ancestry = crate::domain::common::FolderAncestryCache::default();
                    let mut preloaded = std::collections::BTreeMap::<
                        (SpaceId, FolderId),
                        crate::runtime::FolderHeadRow,
                    >::new();
                    for (space_id, mut folder_ids) in by_space {
                        match load_space_record(tx, &space_id).await {
                            Ok(record) if record.space.lifecycle == SpaceLifecycle::Active => {
                                spaces.insert(space_id.clone(), Some(record));
                            }
                            Ok(_)
                            | Err(PortError::Domain(
                                DomainError::ResourceNotFound | DomainError::AccessDenied,
                            )) => {
                                spaces.insert(space_id, None);
                                continue;
                            }
                            Err(error) => return Err(error),
                        }
                        folder_ids.sort();
                        folder_ids.dedup();
                        for chunk in folder_ids.chunks(200) {
                            let rows = crate::domain::common::load_folder_heads_batch_tx(
                                tx, &space_id, chunk,
                            )
                            .await?;
                            for (fid, row) in rows {
                                ancestry.insert_preloaded_row(space_id.clone(), row.clone());
                                preloaded.insert((space_id.clone(), fid), row);
                            }
                        }
                    }
                    let mut out = Vec::with_capacity(projects.len());
                    for reference in projects {
                        let Some(Some(space)) = spaces.get(&reference.space_id) else {
                            continue;
                        };
                        let Some(row) = preloaded
                            .get(&(reference.space_id.clone(), reference.folder_id.clone()))
                        else {
                            continue;
                        };
                        if !row.is_project || row.project_slug.is_none() {
                            continue;
                        }
                        match ancestry
                            .load_ancestry_tx(tx, &reference.space_id, &reference.folder_id, true)
                            .await
                        {
                            Ok(info) => {
                                if ctx
                                    .auth()
                                    .can_view_folder(
                                        &space.space,
                                        &reference.folder_id,
                                        &info.ancestors,
                                    )
                                    .is_ok()
                                {
                                    out.push(reference);
                                }
                            }
                            Err(PortError::Domain(
                                DomainError::ResourceNotFound | DomainError::AccessDenied,
                            )) => {}
                            Err(error) => return Err(error),
                        }
                    }
                    Ok(out)
                })
            })
            .await
        })
    }
    fn space(&self, budget: CallBudget, id: SpaceId) -> PortFuture<'_, CatalogSpace> {
        Box::pin(async move {
            self.with_read_tx_budget(Some(&budget), move |tx| {
                Box::pin(async move { Ok(catalog_space(load_space_record(tx, &id).await?)) })
            })
            .await
        })
    }
    fn agent_run_has_head(
        &self,
        budget: CallBudget,
        space: SpaceId,
        run: AgentRunId,
    ) -> PortFuture<'_, bool> {
        Box::pin(async move {
            self.with_read_tx_budget(Some(&budget), move |tx| {
                Box::pin(async move {
                    let exists: bool = match tx {
                        BackendConn::Sqlite(conn) => sqlx::query_scalar(
                            "SELECT EXISTS(SELECT 1 FROM agent_run_heads WHERE space_id = ? AND run_id = ?)",
                        )
                        .bind(space.as_str())
                        .bind(run.as_str())
                        .fetch_one(&mut **conn)
                        .await
                        .map_err(|err| {
                            crate::codec::internal_not_committed(
                                "sqlite_catalog_run_head",
                                err.to_string(),
                            )
                        })?,
                        BackendConn::Postgres(conn) => sqlx::query_scalar(
                            "SELECT EXISTS(SELECT 1 FROM agent_run_heads WHERE space_id = $1 AND run_id = $2)",
                        )
                        .bind(space.as_str())
                        .bind(run.as_str())
                        .fetch_one(&mut **conn)
                        .await
                        .map_err(|err| {
                            crate::runtime::pg_read_error("pg_catalog_run_head", err)
                        })?,
                    };
                    Ok(exists)
                })
            })
            .await
        })
    }
    fn project(&self, ctx: SpaceContext, reference: FolderRef) -> PortFuture<'_, ProjectInfo> {
        Box::pin(async move {
            let budget = ctx.budget.clone();
            self.with_read_tx_budget(Some(&budget), move |tx| {
                Box::pin(async move {
                    let space = load_space_record(tx, &ctx.scope().space_id).await?;
                    ctx.check_current(&space.scope)?;
                    let (folder, row) = folder_metadata(tx, ctx.auth(), &space, reference).await?;
                    project_info(folder, row)
                })
            })
            .await
        })
    }
    fn project_by_slug(&self, ctx: SpaceContext, slug: String) -> PortFuture<'_, ProjectInfo> {
        Box::pin(async move {
            let slug = normalize_slug_key(&slug)?;
            let budget = ctx.budget.clone();
            self.with_read_tx_budget(Some(&budget), move |tx| {
                Box::pin(async move {
                    let space = load_space_record(tx, &ctx.scope().space_id).await?;
                    ctx.check_current(&space.scope)?;
                    let id: Option<String> = db!(
                        read tx,
                        sqlx::query_scalar("SELECT folder_id FROM folder_heads
                            WHERE space_id=$1 AND project_slug_fold=$2
                              AND lifecycle_state='active' AND is_project=1"),
                        fetch_optional,
                        space.space.id.as_str(),
                        &slug
                    )?;
                    let id: String = if let Some(id) = id {
                        id
                    } else {
                        db!(
                            read tx,
                            sqlx::query_scalar("SELECT h.folder_id FROM folder_aliases a
                                JOIN folder_heads h ON h.space_id=a.space_id AND h.folder_id=a.target_folder_id
                                WHERE a.space_id=$1 AND a.old_parent_folder_id=$2 AND a.old_slug_fold=$3
                                  AND h.parent_folder_id=$2 AND h.lifecycle_state='active' AND h.is_project=1
                                ORDER BY a.created_seq DESC LIMIT 1"),
                            fetch_optional,
                            space.space.id.as_str(),
                            space.root_folder_id.as_str(),
                            &slug
                        )?.ok_or(DomainError::ResourceNotFound)?
                    };
                    let reference = FolderRef {
                        space_id: space.space.id.clone(),
                        folder_id: FolderId::parse(&id)?,
                    };
                    let (folder, row) = folder_metadata(tx, ctx.auth(), &space, reference).await?;
                    project_info(folder, row)
                })
            })
            .await
        })
    }
    fn projects(
        &self,
        ctx: SpaceContext,
        page: ControlPageRequest,
    ) -> PortFuture<'_, ControlPage<ProjectInfo>> {
        Box::pin(async move {
            let budget = ctx.budget.clone();
            self.with_read_tx_budget(Some(&budget), move |tx| {
                Box::pin(async move {
                    let rec = load_space_record(tx, &ctx.scope().space_id).await?;
                    ctx.check_current(&rec.scope)?;
                    let grant = ctx
                        .auth()
                        .spaces()
                        .get(&rec.space.id)
                        .ok_or(DomainError::ResourceNotFound)?;
                    if rec.space.lifecycle != SpaceLifecycle::Active
                        || grant.read_classes.is_empty()
                    {
                        return Err(DomainError::ResourceNotFound.into());
                    }
                    let provider_scope = ctx.auth().in_app_provider().map(|iap| {
                        let ceilings: Vec<_> = iap
                            .spaces
                            .iter()
                            .map(|(space, ceiling)| (space, &ceiling.space_wide, &ceiling.projects))
                            .collect();
                        (
                            &iap.provider,
                            &iap.model,
                            &iap.primary_space,
                            &iap.primary_project,
                            &iap.primary_classes,
                            ceilings,
                        )
                    });
                    let scope = digest((
                        "visible-projects-v2",
                        &rec.scope,
                        rec.last_seq,
                        ctx.auth().grant(),
                        ctx.auth().principal(),
                        &grant.project_root,
                        &grant.read_classes,
                        provider_scope,
                    ))?;
                    let after = match continuation::<i64>(&page, &scope)? {
                        Some(seq) => cursor_entity(tx, &rec.space.id, "folder", seq).await?,
                        None => String::new(),
                    };
                    let confined_projects = ctx.auth().confined_projects_in_space(&rec.space.id);
                    if confined_projects.as_deref().is_some_and(|p| p.is_empty()) {
                        return Ok(ControlPage {
                            items: Vec::new(),
                            continuation: None,
                        });
                    }
                    let mut rows: Vec<(String, i64)> = if let Some(confined) =
                        confined_projects.as_deref()
                    {
                        let allowed_ids: Vec<&str> = confined
                            .iter()
                            .filter(|id| *id != &rec.root_folder_id)
                            .map(FolderId::as_str)
                            .filter(|id| *id > after.as_str())
                            .collect();
                        if allowed_ids.is_empty() {
                            Vec::new()
                        } else if allowed_ids.len() == 1 {
                            match tx {
                                BackendConn::Sqlite(conn) => sqlx::query_as(LIST_PROJECTS_SQLITE)
                                    .bind(rec.space.id.as_str())
                                    .bind(&after)
                                    .bind(allowed_ids[0])
                                    .bind(i64::from(page.limit()) + 1)
                                    .fetch_all(&mut **conn)
                                    .await
                                    .map_err(|err| {
                                        crate::runtime::pg_read_error(
                                            "canonical_catalog_query",
                                            err,
                                        )
                                    })?,
                                BackendConn::Postgres(conn) => sqlx::query_as(LIST_PROJECTS_PG)
                                    .bind(rec.space.id.as_str())
                                    .bind(&after)
                                    .bind(allowed_ids[0])
                                    .bind(i64::from(page.limit()) + 1)
                                    .fetch_all(&mut **conn)
                                    .await
                                    .map_err(|err| {
                                        crate::runtime::pg_read_error(
                                            "canonical_catalog_query",
                                            err,
                                        )
                                    })?,
                            }
                        } else {
                            match tx {
                                BackendConn::Sqlite(conn) => {
                                    let encoded =
                                        serde_json::to_string(&allowed_ids).map_err(|err| {
                                            internal_not_committed(
                                                "encode_confined_projects",
                                                err.to_string(),
                                            )
                                        })?;
                                    sqlx::query_as(
                                        "SELECT fh.folder_id, fh.created_seq \
                                         FROM json_each(?2) j \
                                         CROSS JOIN folder_heads fh \
                                         WHERE fh.space_id=?1 \
                                           AND fh.folder_id=j.value \
                                           AND fh.lifecycle_state='active' \
                                           AND fh.is_project=1 \
                                         ORDER BY fh.folder_id \
                                         LIMIT ?3",
                                    )
                                    .bind(rec.space.id.as_str())
                                    .bind(&encoded)
                                    .bind(i64::from(page.limit()) + 1)
                                    .fetch_all(&mut **conn)
                                    .await
                                    .map_err(|err| {
                                        crate::runtime::pg_read_error(
                                            "canonical_catalog_query",
                                            err,
                                        )
                                    })?
                                }
                                BackendConn::Postgres(conn) => sqlx::query_as(
                                    "SELECT folder_id, created_seq \
                                     FROM folder_heads \
                                     WHERE space_id=$1 \
                                       AND folder_id=ANY($2::text[]) \
                                       AND lifecycle_state='active' \
                                       AND is_project=1 \
                                     ORDER BY folder_id COLLATE \"C\" \
                                     LIMIT $3",
                                )
                                .bind(rec.space.id.as_str())
                                .bind(&allowed_ids)
                                .bind(i64::from(page.limit()) + 1)
                                .fetch_all(&mut **conn)
                                .await
                                .map_err(|err| {
                                    crate::runtime::pg_read_error("canonical_catalog_query", err)
                                })?,
                            }
                        }
                    } else {
                        match tx {
                            BackendConn::Sqlite(conn) => sqlx::query_as(LIST_PROJECTS_SQLITE)
                                .bind(rec.space.id.as_str())
                                .bind(&after)
                                .bind("")
                                .bind(i64::from(page.limit()) + 1)
                                .fetch_all(&mut **conn)
                                .await
                                .map_err(|err| {
                                    crate::runtime::pg_read_error("canonical_catalog_query", err)
                                })?,
                            BackendConn::Postgres(conn) => sqlx::query_as(LIST_PROJECTS_PG)
                                .bind(rec.space.id.as_str())
                                .bind(&after)
                                .bind("")
                                .bind(i64::from(page.limit()) + 1)
                                .fetch_all(&mut **conn)
                                .await
                                .map_err(|err| {
                                    crate::runtime::pg_read_error("canonical_catalog_query", err)
                                })?,
                        }
                    };
                    let next = if rows.len() > usize::from(page.limit()) {
                        rows.pop();
                        Some(encode_cursor(scope, rows.last().expect("nonempty page").1)?)
                    } else {
                        None
                    };
                    let mut items = Vec::with_capacity(rows.len());
                    let mut ancestry_cache = crate::domain::common::FolderAncestryCache::default();
                    for (id, _) in rows {
                        let reference = FolderRef {
                            space_id: rec.space.id.clone(),
                            folder_id: FolderId::parse(&id)?,
                        };
                        match folder_metadata_cached(
                            tx,
                            ctx.auth(),
                            &rec,
                            reference,
                            &mut ancestry_cache,
                        )
                        .await
                        {
                            Ok((folder, row)) => items.push(project_info(folder, row)?),
                            Err(PortError::Domain(DomainError::ResourceNotFound)) => (),
                            Err(error) => return Err(error),
                        }
                    }
                    Ok(ControlPage {
                        items,
                        continuation: next,
                    })
                })
            })
            .await
        })
    }
    fn folder(&self, ctx: AccountContext, reference: FolderRef) -> PortFuture<'_, CatalogFolder> {
        Box::pin(async move {
            let budget = ctx.budget.clone();
            self.with_read_tx_budget(Some(&budget), move |tx| {
                Box::pin(async move {
                    let rec = load_space_record(tx, &reference.space_id).await?;
                    Ok(folder_metadata(tx, ctx.auth(), &rec, reference).await?.0)
                })
            })
            .await
        })
    }
    fn visible_folders_batch(
        &self,
        ctx: AccountContext,
        folders: Vec<FolderRef>,
    ) -> PortFuture<'_, std::collections::BTreeSet<FolderRef>> {
        Box::pin(async move {
            let mut by_space: std::collections::BTreeMap<SpaceId, Vec<FolderId>> =
                std::collections::BTreeMap::new();
            for reference in folders {
                if ctx
                    .auth()
                    .spaces()
                    .get(&reference.space_id)
                    .is_some_and(|grant| !grant.read_classes.is_empty())
                {
                    by_space
                        .entry(reference.space_id)
                        .or_default()
                        .push(reference.folder_id);
                }
            }
            let mut visible = std::collections::BTreeSet::new();
            if by_space.is_empty() {
                return Ok(visible);
            }
            let budget = ctx.budget.clone();
            let auth = ctx.auth().clone();
            for (space_id, mut folder_ids) in by_space {
                folder_ids.sort();
                folder_ids.dedup();
                for chunk in folder_ids.chunks(200) {
                    let space_id = space_id.clone();
                    let chunk = chunk.to_vec();
                    let auth = auth.clone();
                    let chunk_visible = self
                        .with_read_tx_budget(Some(&budget), move |tx| {
                            Box::pin(async move {
                                let rec = match load_space_record(tx, &space_id).await {
                                    Ok(rec) if rec.space.lifecycle == SpaceLifecycle::Active => rec,
                                    Ok(_)
                                    | Err(PortError::Domain(
                                        DomainError::ResourceNotFound | DomainError::AccessDenied,
                                    )) => return Ok(Vec::new()),
                                    Err(error) => return Err(error),
                                };
                                let rows = crate::domain::common::load_folder_heads_batch_tx(
                                    tx, &space_id, &chunk,
                                )
                                .await?;
                                let mut ancestry =
                                    crate::domain::common::FolderAncestryCache::default();
                                let mut active_ids = Vec::with_capacity(rows.len());
                                for (folder_id, row) in rows {
                                    let is_active = row.lifecycle == Lifecycle::Active;
                                    ancestry.insert_preloaded_row(space_id.clone(), row);
                                    if is_active {
                                        active_ids.push(folder_id);
                                    }
                                }
                                let mut out = Vec::with_capacity(active_ids.len());
                                for folder_id in active_ids {
                                    let loaded = match ancestry
                                        .load_ancestry_tx(tx, &space_id, &folder_id, true)
                                        .await
                                    {
                                        Ok(loaded) => loaded,
                                        Err(PortError::Domain(
                                            DomainError::ResourceNotFound
                                            | DomainError::AccessDenied,
                                        )) => continue,
                                        Err(error) => return Err(error),
                                    };
                                    if auth
                                        .can_view_folder(&rec.space, &folder_id, &loaded.ancestors)
                                        .is_ok()
                                    {
                                        out.push(FolderRef {
                                            space_id: space_id.clone(),
                                            folder_id,
                                        });
                                    }
                                }
                                Ok(out)
                            })
                        })
                        .await?;
                    visible.extend(chunk_visible);
                }
            }
            Ok(visible)
        })
    }
    fn trashed_folder_ancestry(
        &self,
        ctx: AccountContext,
        reference: FolderRef,
    ) -> PortFuture<'_, TrashedFolderAncestry> {
        Box::pin(async move {
            let budget = ctx.budget.clone();
            self.with_read_tx_budget(Some(&budget), move |tx| {
                Box::pin(async move {
                    if !ctx.auth().spaces().contains_key(&reference.space_id) {
                        return Err(DomainError::ResourceNotFound.into());
                    }
                    let rec = load_space_record(tx, &reference.space_id).await?;
                    if reference.space_id != rec.space.id {
                        return Err(DomainError::ResourceNotFound.into());
                    }
                    let row =
                        load_folder_head_row(tx, &reference.space_id, &reference.folder_id).await?;
                    if row.lifecycle == Lifecycle::Purged {
                        return Err(DomainError::ResourceNotFound.into());
                    }
                    let mut ancestry_cache = crate::domain::common::FolderAncestryCache::default();
                    ancestry_cache.insert_preloaded_row(rec.space.id.clone(), row.clone());
                    let ancestry = ancestry_cache
                        .load_ancestry_tx(tx, &reference.space_id, &reference.folder_id, false)
                        .await?;
                    let mut has_trashed = row.lifecycle == Lifecycle::Trashed;
                    for anc_id in &ancestry.ancestors {
                        if anc_id == &reference.folder_id {
                            continue;
                        }
                        let anc_row = load_folder_head_row(tx, &reference.space_id, anc_id).await?;
                        if anc_row.lifecycle == Lifecycle::Purged {
                            return Err(DomainError::ResourceNotFound.into());
                        }
                        has_trashed |= anc_row.lifecycle == Lifecycle::Trashed;
                    }
                    if !has_trashed {
                        return Err(DomainError::ResourceNotFound.into());
                    }
                    ctx.auth().can_view_folder(
                        &rec.space,
                        &reference.folder_id,
                        &ancestry.ancestors,
                    )?;
                    Ok(TrashedFolderAncestry {
                        reference,
                        project: ancestry.project,
                        ancestors: ancestry.ancestors,
                        write_locked: ancestry.write_locked,
                    })
                })
            })
            .await
        })
    }
    fn authorize_folder_subtree_write(
        &self,
        ctx: SpaceContext,
        folder: FolderId,
        expected: RevisionId,
    ) -> PortFuture<'_, ()> {
        Box::pin(async move {
            let budget = ctx.budget.clone();
            self.with_read_tx_budget(Some(&budget), move |tx| {
                Box::pin(async move {
                    let space = load_space_record(tx, &ctx.scope().space_id).await?;
                    ctx.check_current(&space.scope)?;
                    let row = load_folder_head_row(tx, &space.space.id, &folder).await?;
                    if row.lifecycle != Lifecycle::Active {
                        return Err(DomainError::ResourceNotFound.into());
                    }
                    let mut cache = crate::domain::common::FolderAncestryCache::default();
                    cache.insert_preloaded_row(space.space.id.clone(), row.clone());
                    let anc = cache
                        .load_ancestry_tx(tx, &space.space.id, &folder, true)
                        .await?;
                    ctx.auth()
                        .can_view_folder(&space.space, &folder, &anc.ancestors)?;
                    let class =
                        crate::domain::folders::folder_mutation_class(ctx.auth(), &space.space.id)?;
                    let facts = ResourceFacts {
                        space: space.space.clone(),
                        class,
                        project: anc.project,
                        ancestor_folders: anc.ancestors,
                        folder_write_locked: anc.write_locked,
                        note: None,
                        in_space_abilities: false,
                    };
                    ctx.auth().authorize_direct_write(&facts, &facts)?;
                    crate::domain::folders::authorize_folder_subtree_tx(
                        tx,
                        &space.space.id,
                        &folder,
                        ctx.auth(),
                        true,
                    )
                    .await?;
                    if row.head_rev_id != expected {
                        return Err(DomainError::RevisionConflict {
                            current: row.head_rev_id,
                            lineage: None,
                        }
                        .into());
                    }
                    Ok(())
                })
            })
            .await
        })
    }
    fn note(&self, ctx: AccountContext, reference: NoteRef) -> PortFuture<'_, CatalogNote> {
        Box::pin(async move {
            let budget = ctx.budget.clone();
            self.with_read_tx_budget(Some(&budget), move |tx| {
                Box::pin(async move {
                    let rec = load_space_record(tx, &reference.space_id).await?;
                    note_metadata(tx, ctx.auth(), &rec, reference).await
                })
            })
            .await
        })
    }
    fn visible_notes_batch(
        &self,
        ctx: AccountContext,
        notes: Vec<NoteRef>,
    ) -> PortFuture<'_, std::collections::BTreeSet<NoteRef>> {
        Box::pin(async move {
            let mut by_space: std::collections::BTreeMap<SpaceId, Vec<NoteId>> =
                std::collections::BTreeMap::new();
            for reference in notes {
                if ctx
                    .auth()
                    .spaces()
                    .get(&reference.space_id)
                    .is_some_and(|grant| !grant.read_classes.is_empty())
                {
                    by_space
                        .entry(reference.space_id)
                        .or_default()
                        .push(reference.note_id);
                }
            }
            let mut visible = std::collections::BTreeSet::new();
            if by_space.is_empty() {
                return Ok(visible);
            }
            let budget = ctx.budget.clone();
            let auth = ctx.auth().clone();
            for (space_id, mut note_ids) in by_space {
                note_ids.sort();
                note_ids.dedup();
                for chunk in note_ids.chunks(200) {
                    let space_id = space_id.clone();
                    let chunk = chunk.to_vec();
                    let auth = auth.clone();
                    let chunk_visible = self
                        .with_read_tx_budget(Some(&budget), move |tx| {
                            Box::pin(async move {
                                let rec = match load_space_record(tx, &space_id).await {
                                    Ok(rec) if rec.space.lifecycle == SpaceLifecycle::Active => rec,
                                    Ok(_)
                                    | Err(PortError::Domain(
                                        DomainError::ResourceNotFound | DomainError::AccessDenied,
                                    )) => return Ok(Vec::new()),
                                    Err(error) => return Err(error),
                                };
                                let fenced =
                                    crate::domain::common::load_purge_fenced_notes_batch_tx(
                                        tx, &space_id, &chunk,
                                    )
                                    .await?;
                                let heads = crate::domain::common::load_note_heads_batch_tx(
                                    tx, &space_id, &chunk,
                                )
                                .await?;
                                let mut parent_ids: Vec<FolderId> = heads
                                    .iter()
                                    .filter(|(nid, head)| {
                                        !fenced.contains(*nid)
                                            && head.lifecycle == Lifecycle::Active
                                    })
                                    .map(|(_, head)| head.parent_folder_id.clone())
                                    .collect();
                                parent_ids.sort();
                                parent_ids.dedup();
                                let mut ancestry =
                                    crate::domain::common::FolderAncestryCache::default();
                                if !parent_ids.is_empty() {
                                    let folder_rows =
                                        crate::domain::common::load_folder_heads_batch_tx(
                                            tx,
                                            &space_id,
                                            &parent_ids,
                                        )
                                        .await?;
                                    for (_, row) in folder_rows {
                                        ancestry.insert_preloaded_row(space_id.clone(), row);
                                    }
                                }
                                let mut out = Vec::with_capacity(heads.len());
                                for (note_id, head) in heads {
                                    if fenced.contains(&note_id)
                                        || head.lifecycle != Lifecycle::Active
                                    {
                                        continue;
                                    }
                                    let (facts, _) = match ancestry
                                        .build_resource_facts_tx(
                                            tx,
                                            &rec.space,
                                            &head.parent_folder_id,
                                            head.doc_class,
                                            Some(note_id.clone()),
                                            true,
                                            Some(&auth),
                                        )
                                        .await
                                    {
                                        Ok(built) => built,
                                        Err(PortError::Domain(
                                            DomainError::ResourceNotFound
                                            | DomainError::AccessDenied,
                                        )) => continue,
                                        Err(error) => return Err(error),
                                    };
                                    if auth.can_view_resource(&facts).is_ok() {
                                        out.push(NoteRef {
                                            space_id: space_id.clone(),
                                            note_id,
                                        });
                                    }
                                }
                                Ok(out)
                            })
                        })
                        .await?;
                    visible.extend(chunk_visible);
                }
            }
            Ok(visible)
        })
    }
    fn locate_note(&self, ctx: AccountContext, note: NoteId) -> PortFuture<'_, CatalogNote> {
        Box::pin(async move {
            let spaces: Vec<String> = ctx
                .auth()
                .spaces()
                .keys()
                .map(|id| id.as_str().to_owned())
                .collect();
            if spaces.is_empty() {
                return Err(DomainError::ResourceNotFound.into());
            }
            let budget = ctx.budget.clone();
            self.with_read_tx_budget(Some(&budget), move |tx| {
                Box::pin(async move {
                    let matched: Vec<String> = match tx {
                        BackendConn::Sqlite(conn) => {
                            let encoded = serde_json::to_string(&spaces).map_err(|err| {
                                internal_not_committed("encode_locate_note_spaces", err.to_string())
                            })?;
                            sqlx::query_scalar(
                                "SELECT space_id FROM note_heads
                                 WHERE space_id IN (SELECT value FROM json_each($1))
                                   AND note_id = $2
                                   AND lifecycle_state = 'active'
                                 ORDER BY space_id",
                            )
                            .bind(encoded)
                            .bind(note.as_str())
                            .fetch_all(&mut **conn)
                            .await
                        }
                        BackendConn::Postgres(conn) => {
                            sqlx::query_scalar(
                                "SELECT space_id FROM note_heads
                                 WHERE space_id = ANY($1)
                                   AND note_id = $2
                                   AND lifecycle_state = 'active'
                                 ORDER BY space_id COLLATE \"C\"",
                            )
                            .bind(&spaces)
                            .bind(note.as_str())
                            .fetch_all(&mut **conn)
                            .await
                        }
                    }
                    .map_err(|err| crate::runtime::pg_read_error("locate_note", err))?;
                    let mut visible: Option<CatalogNote> = None;
                    for raw_space in matched {
                        let space_id = SpaceId::parse(&raw_space)?;
                        let rec = match load_space_record(tx, &space_id).await {
                            Ok(rec) => rec,
                            Err(PortError::Domain(DomainError::ResourceNotFound)) => continue,
                            Err(err) => return Err(err),
                        };
                        let reference = NoteRef {
                            space_id,
                            note_id: note.clone(),
                        };
                        match note_metadata(tx, ctx.auth(), &rec, reference).await {
                            Ok(found) => {
                                if visible.is_some() {
                                    return Err(DomainError::validation(
                                        ValidationReason::ScopeMismatch,
                                    )
                                    .into());
                                }
                                visible = Some(found);
                            }
                            Err(PortError::Domain(DomainError::ResourceNotFound)) => continue,
                            Err(err) => return Err(err),
                        }
                    }
                    visible.ok_or_else(|| DomainError::ResourceNotFound.into())
                })
            })
            .await
        })
    }
    fn list_space_abilities(
        &self,
        ctx: SpaceContext,
        project: Option<FolderId>,
    ) -> PortFuture<'_, Vec<AbilitySummary>> {
        Box::pin(abilities::list_space_abilities(self, ctx, project))
    }

    fn list_project_abilities(
        &self,
        ctx: SpaceContext,
        projects: Vec<FolderId>,
    ) -> PortFuture<'_, Vec<AbilitySummary>> {
        Box::pin(abilities::list_project_abilities(self, ctx, projects))
    }
    fn ability_summary(
        &self,
        ctx: AccountContext,
        identity: AbilityIdentity,
    ) -> PortFuture<'_, AbilitySummary> {
        Box::pin(abilities::ability_summary(self, ctx, identity))
    }
    fn pin_schedule_abilities(
        &self,
        ctx: AccountContext,
        refs: Vec<AbilityRef>,
        muted: std::collections::BTreeSet<AbilityIdentity>,
    ) -> PortFuture<'_, Box<dyn ScheduleAbilityLease>> {
        Box::pin(abilities::pin_schedule(self, ctx, refs, muted))
    }
    fn ensure_space(
        &self,
        budget: CallBudget,
        r: EnsureCatalogSpace,
    ) -> PortFuture<'_, CatalogSpace> {
        Box::pin(commands::ensure(self, budget, r))
    }
    fn change_lifecycle(
        &self,
        budget: CallBudget,
        id: AccountCommandIdentity,
        scope: HistoryScope,
        lifecycle: SpaceLifecycle,
    ) -> PortFuture<'_, CatalogSpace> {
        Box::pin(commands::lifecycle(self, budget, id, scope, lifecycle))
    }
    fn resolve_or_ensure_memory_target(
        &self,
        ctx: AccountContext,
        target: MemoryTarget,
        category: String,
    ) -> PortFuture<'_, ResolvedMemoryTarget> {
        Box::pin(memory::resolve(self, ctx, target, category))
    }

    fn inspect_memory_target(
        &self,
        ctx: AccountContext,
        target: MemoryTarget,
        category: String,
    ) -> PortFuture<'_, MemoryTargetSnapshot> {
        Box::pin(async move { memory::inspect(self, &ctx, target, category, true).await })
    }
}
