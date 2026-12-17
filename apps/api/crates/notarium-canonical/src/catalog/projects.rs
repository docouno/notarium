//! Project handles are Space-wide logical keys. Folder paths are derived only
//! after selecting the current physical node and admitting its live ancestry.
use super::*;
use crate::{
    domain::common::{FolderAncestryCache, FolderAncestryFacts, load_folder_heads_batch_tx},
    runtime::FolderHeadRow,
};
use notarium_core::document::{MAX_BATCH_METADATA_BYTES, charge_metadata};
use notarium_syntax::ability::project_slug_key;
use serde::{Deserialize, Serialize};

pub(super) enum Address {
    Folder(FolderRef),
    Root,
    Slug(String),
}

pub(super) async fn lookup(
    store: &CanonicalStore,
    ctx: SpaceContext,
    address: Address,
) -> Result<ProjectInfo, PortError> {
    let budget = ctx.budget.clone();
    store
        .with_read_tx_budget(Some(&budget), move |tx| {
            Box::pin(async move {
                let space = load_space_record(tx, &ctx.scope().space_id).await?;
                ctx.check_current(&space.scope)?;
                let reference = match address {
                    Address::Folder(folder) => folder,
                    Address::Root => FolderRef {
                        space_id: space.space.id.clone(),
                        folder_id: space.root_folder_id.clone(),
                    },
                    Address::Slug(slug) => FolderRef {
                        space_id: space.space.id.clone(),
                        folder_id: by_slug_tx(tx, &space.space.id, &project_slug_key(&slug)?)
                            .await?,
                    },
                };
                let (row, ancestry) = live_folder(
                    tx,
                    ctx.auth(),
                    &space,
                    &reference,
                    &mut FolderAncestryCache::default(),
                )
                .await?;
                project_info(ctx.auth(), &space, &row, &ancestry)
            })
        })
        .await
}

pub(crate) fn project_info(
    auth: &EngineAuthContext,
    space: &SpaceRecord,
    row: &FolderHeadRow,
    ancestry: &FolderAncestryFacts,
) -> Result<ProjectInfo, PortError> {
    if !row.is_project
        || ancestry.project.as_ref() != Some(&row.folder_id)
        || ancestry.folder_lifecycle != Lifecycle::Active
        || space.space.kind == SpaceKind::Instance
    {
        return Err(DomainError::ResourceNotFound.into());
    }
    auth.can_view_folder(&space.space, ancestry.project.as_ref())?;
    let project_slug = row
        .project_slug
        .clone()
        .ok_or_else(|| DomainError::validation(ValidationReason::InvalidState))?;
    let name = if row.is_root {
        row.root_project_display_name
            .as_ref()
            .unwrap_or(&space.slug)
    } else {
        &row.display_name
    };
    Ok(ProjectInfo {
        folder: FolderRef {
            space_id: space.space.id.clone(),
            folder_id: row.folder_id.clone(),
        },
        name: name.clone(),
        project_slug,
        is_root: row.is_root,
        archived: row.project_archived,
        parent_folder_id: row
            .parent_folder_id
            .clone()
            .filter(|_| auth.can_access_space_wide(&space.space.id)),
        path: auth.visible_folder_path(
            &space.space.id,
            &ancestry.ancestors,
            &ancestry.folder_path,
        )?,
        revision: row.head_rev_id.clone(),
    })
}

/// Alias resolution, pages and existence probes all require live ancestors.
/// Archiving affects listing, never the validity of an explicit address.
async fn live_project_ancestry_tx(
    tx: &mut BackendConn<'_>,
    cache: &mut FolderAncestryCache,
    space: &SpaceId,
    id: &FolderId,
) -> Result<Option<FolderAncestryFacts>, PortError> {
    match cache.load_ancestry_tx(tx, space, id, true).await {
        Ok(facts) => Ok((facts.project.as_ref() == Some(id)).then_some(facts)),
        Err(PortError::Domain(DomainError::ResourceNotFound)) => Ok(None),
        Err(error) => Err(error),
    }
}

pub(super) async fn existing(
    store: &CanonicalStore,
    ctx: AccountContext,
    projects: Vec<FolderRef>,
) -> Result<Vec<FolderRef>, PortError> {
    let mut by_space = std::collections::BTreeMap::<SpaceId, Vec<FolderId>>::new();
    for project in &projects {
        if ctx
            .auth()
            .can_access_project(&project.space_id, &project.folder_id)
        {
            by_space
                .entry(project.space_id.clone())
                .or_default()
                .push(project.folder_id.clone());
        }
    }
    if by_space.is_empty() {
        return Ok(Vec::new());
    }
    let budget = ctx.budget.clone();
    store
        .with_read_tx_budget(Some(&budget), move |tx| {
            Box::pin(async move {
                let mut visible = std::collections::BTreeSet::new();
                for (space_id, mut ids) in by_space {
                    let space = match load_space_record(tx, &space_id).await {
                        Ok(record)
                            if record.space.lifecycle == SpaceLifecycle::Active
                                && record.space.kind != SpaceKind::Instance =>
                        {
                            record.space
                        }
                        Ok(_)
                        | Err(PortError::Domain(
                            DomainError::ResourceNotFound | DomainError::AccessDenied,
                        )) => continue,
                        Err(error) => return Err(error),
                    };
                    ids.sort();
                    ids.dedup();
                    // Check the tree without loading descriptions.
                    for chunk in ids.chunks(200) {
                        let mut cache = FolderAncestryCache::default();
                        cache.preload_batch_tx(tx, &space_id, chunk).await?;
                        for id in chunk {
                            if live_project_ancestry_tx(tx, &mut cache, &space_id, id)
                                .await?
                                .is_some()
                                && ctx.auth().can_view_folder(&space, Some(id)).is_ok()
                            {
                                visible.insert(FolderRef {
                                    space_id: space_id.clone(),
                                    folder_id: id.clone(),
                                });
                            }
                        }
                    }
                }
                Ok(projects
                    .into_iter()
                    .filter(|project| visible.contains(project))
                    .collect())
            })
        })
        .await
}

async fn by_slug_tx(
    tx: &mut BackendConn<'_>,
    space: &SpaceId,
    key: &str,
) -> Result<FolderId, PortError> {
    let current: Option<String> = db!(
        read tx,
        sqlx::query_scalar("SELECT folder_id FROM folder_heads
            WHERE space_id=$1 AND project_slug_fold=$2
              AND lifecycle_state='active' AND is_project=1"),
        fetch_optional,
        space.as_str(),
        key
    )?;
    // The current holder always wins, even under a trashed ancestor. Never
    // redirect a caller to a former holder when the current one is hidden.
    if let Some(id) = current {
        return Ok(FolderId::parse(&id)?);
    }

    // Test uniqueness before authorization, including archived projects.
    // Keyset over distinct targets so repeated renames of one folder do not
    // create ambiguity or cause unbounded allocations.
    const BATCH: usize = 64;
    let mut after = String::new();
    let mut found = None;
    loop {
        let ids: Vec<String> = db!(
            read tx,
            sqlx::query_scalar("SELECT DISTINCT target_folder_id FROM project_aliases
                WHERE space_id=$1 AND old_project_slug_fold=$2 AND target_folder_id>$3
                ORDER BY target_folder_id LIMIT $4"),
            fetch_all,
            space.as_str(),
            key,
            &after,
            BATCH as i64
        )?;
        let folders: Vec<_> = ids
            .iter()
            .map(|id| FolderId::parse(id))
            .collect::<Result<_, _>>()?;
        let mut cache = FolderAncestryCache::default();
        cache.preload_batch_tx(tx, space, &folders).await?;
        for id in folders {
            if live_project_ancestry_tx(tx, &mut cache, space, &id)
                .await?
                .is_some()
                && found.replace(id).is_some()
            {
                return Err(DomainError::ResourceNotFound.into());
            }
        }
        if ids.len() < BATCH {
            return found.ok_or_else(|| DomainError::ResourceNotFound.into());
        }
        after = ids
            .into_iter()
            .next_back()
            .ok_or(DomainError::ResourceNotFound)?;
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Cursor {
    scope: String,
    after: ProjectPosition,
}

// The root has no creation event. Other positions use the indexed event
// sequence instead of including entity IDs in opaque account continuations.
#[derive(Serialize, Deserialize)]
pub(super) enum ProjectPosition {
    Root,
    Created(i64),
}

fn continuation(
    page: &ControlPageRequest,
    scope: &str,
) -> Result<Option<ProjectPosition>, PortError> {
    page.continuation()
        .map(|raw| {
            let stale = || DomainError::validation(ValidationReason::CursorStale);
            if raw.len() > 2048 {
                return Err(stale().into());
            }
            let value: Cursor = serde_json::from_str(raw).map_err(|_| stale())?;
            if value.scope != scope {
                return Err(stale().into());
            }
            Ok(value.after)
        })
        .transpose()
}

pub(super) async fn list(
    store: &CanonicalStore,
    ctx: SpaceContext,
    visibility: ProjectVisibility,
    page: ControlPageRequest,
) -> Result<ControlPage<ProjectInfo>, PortError> {
    let budget = ctx.budget.clone();
    store
        .with_read_tx_budget(Some(&budget), move |tx| {
            Box::pin(async move {
                let rec = load_space_record(tx, &ctx.scope().space_id).await?;
                ctx.check_current(&rec.scope)?;
                let grant = ctx
                    .auth()
                    .spaces()
                    .get(&rec.space.id)
                    .ok_or(DomainError::ResourceNotFound)?;
                if rec.space.lifecycle != SpaceLifecycle::Active || grant.read_classes.is_empty() {
                    return Err(DomainError::ResourceNotFound.into());
                }
                let provider_scope = ctx.auth().in_app_provider().map(|iap| {
                    (
                        &iap.provider,
                        &iap.model,
                        &iap.primary_space,
                        &iap.primary_project,
                        &iap.primary_classes,
                    )
                });
                let scope = blake3::hash(&crate::codec::encode_msgpack(&(
                    "visible-projects-v3",
                    &rec.scope,
                    rec.last_seq,
                    visibility,
                    ctx.auth().grant(),
                    ctx.auth().principal(),
                    &grant.project_root,
                    &grant.read_classes,
                    provider_scope,
                ))?)
                .to_hex()
                .to_string();
                let after = continuation(&page, &scope)?;
                let (items, next) = project_page_tx(
                    tx,
                    ctx.auth(),
                    &rec,
                    visibility,
                    after,
                    usize::from(page.limit()),
                )
                .await?;
                let continuation = next
                    .map(|after| serde_json::to_string(&Cursor { scope, after }))
                    .transpose()
                    .map_err(|e| internal_not_committed("catalog_cursor", e.to_string()))?;
                Ok(ControlPage {
                    items,
                    continuation,
                })
            })
        })
        .await
}

const LIST_PROJECTS_SQLITE: &str = "SELECT folder_id, created_seq
    FROM folder_heads
    WHERE space_id=$1 AND folder_id>$2 AND lifecycle_state='active' AND is_project=1
    AND ($3=-1 OR project_archived=$3)
    ORDER BY folder_id LIMIT $4";
const LIST_PROJECTS_PG: &str = "SELECT folder_id, created_seq
    FROM folder_heads
    WHERE space_id=$1 AND folder_id COLLATE \"C\" > $2 AND lifecycle_state='active' AND is_project=1
    AND ($3=-1 OR project_archived=$3)
    ORDER BY folder_id COLLATE \"C\" LIMIT $4";

/// Shared by the paged catalog and the bounded SpaceProjects disclosure.
/// Read ahead to the next visible project, even through trashed ancestors.
pub(super) async fn project_page_tx(
    tx: &mut BackendConn<'_>,
    auth: &EngineAuthContext,
    space: &SpaceRecord,
    visibility: ProjectVisibility,
    after: Option<ProjectPosition>,
    limit: usize,
) -> Result<(Vec<ProjectInfo>, Option<ProjectPosition>), PortError> {
    let id = &space.space.id;
    let pin = auth
        .spaces()
        .get(id)
        .ok_or(DomainError::ResourceNotFound)?
        .project_root
        .as_ref();
    if pin.is_some() && after.is_some() {
        // A pinned catalog contains at most one result and never paginates.
        return Err(DomainError::validation(ValidationReason::CursorStale).into());
    }
    let mut key = match after {
        Some(ProjectPosition::Root) => space.root_folder_id.to_string(),
        Some(ProjectPosition::Created(seq)) => db!(
            read tx,
            sqlx::query_scalar("SELECT entity_id FROM change_log WHERE space_id=$1
                AND space_seq=$2 AND entity_type='folder' AND op_kind='create'"),
            fetch_optional,
            id.as_str(),
            seq
        )?
        .ok_or_else(|| DomainError::validation(ValidationReason::CursorStale))?,
        None => String::new(),
    };
    let archive: i32 = match visibility {
        ProjectVisibility::ActiveOnly => 0,
        ProjectVisibility::ArchivedOnly => 1,
        ProjectVisibility::IncludeArchived => -1,
    };
    let mut remaining = MAX_BATCH_METADATA_BYTES;
    let mut items = Vec::new();
    let mut position = None;
    let mut batch = (limit + 1).min(200);
    loop {
        let rows: Vec<(String, i64)> = if let Some(pin) = pin {
            // A project token has only one candidate. Seek it by primary key
            // instead of scanning the Space's projects to find the same ID.
            db!(
                read tx,
                sqlx::query_as("SELECT folder_id, created_seq FROM folder_heads
                    WHERE space_id=$1 AND folder_id=$2 AND is_project=1
                      AND lifecycle_state='active' AND ($3=-1 OR project_archived=$3)"),
                fetch_all,
                id.as_str(),
                pin.as_str(),
                archive
            )?
        } else {
            let sql = if tx.is_postgres() {
                LIST_PROJECTS_PG
            } else {
                LIST_PROJECTS_SQLITE
            };
            db!(read tx, sqlx::query_as(sql), fetch_all, id.as_str(), &key, archive, batch as i64)?
        };
        let Some((last, _)) = rows.last() else { break };
        key.clone_from(last);
        let mut cache = FolderAncestryCache::default();
        let candidates: Vec<_> = rows
            .iter()
            .map(|(raw, _)| FolderId::parse(raw))
            .collect::<Result<_, _>>()?;
        cache.preload_batch_tx(tx, id, &candidates).await?;
        let mut visible = Vec::new();
        let mut ancestries = Vec::new();
        let mut more = false;
        for (folder, (_, seq)) in candidates.into_iter().zip(&rows) {
            let Some(ancestor) = live_project_ancestry_tx(tx, &mut cache, id, &folder).await?
            else {
                continue;
            };
            if items.len() + visible.len() == limit {
                more = true;
                break;
            }
            position = Some(if folder == space.root_folder_id {
                ProjectPosition::Root
            } else {
                ProjectPosition::Created(*seq)
            });
            visible.push(folder);
            ancestries.push(ancestor);
        }
        let mut heads = load_folder_heads_batch_tx(tx, id, &visible, &mut remaining).await?;
        for (folder, ancestry) in visible.into_iter().zip(ancestries) {
            let row = heads.remove(&folder).ok_or(DomainError::ResourceNotFound)?;
            let info = project_info(auth, space, &row, &ancestry)?;
            charge_metadata(
                &mut remaining,
                info.path.len()
                    + info.folder.folder_id.as_str().len()
                    + info.revision.as_str().len(),
            )?;
            items.push(info);
        }
        if more {
            return Ok((items, position));
        }
        if pin.is_some() || rows.len() < batch {
            break;
        }
        // A sparse page may traverse many hidden projects. Keep those
        // subsequent seeks batched even for a one-item public page.
        batch = batch.max(32);
    }
    Ok((items, None))
}
