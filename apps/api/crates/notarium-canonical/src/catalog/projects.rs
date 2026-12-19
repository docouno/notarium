//! Project handles are Space-wide logical keys. Folder paths are derived only
//! after selecting the current physical node and admitting its live ancestry.
use super::*;
use crate::{
    domain::common::{FolderAncestryCache, FolderAncestryFacts, load_folder_heads_batch_tx},
    runtime::FolderHeadRow,
};
use notarium_core::document::{MAX_BATCH_METADATA_BYTES, charge_metadata};
use notarium_syntax::ability::{ABILITIES_FOLDER_SLUG, project_slug_key};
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
                        folder_id: by_slug_tx(tx, &space, &project_slug_key(&slug)?).await?,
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

pub(super) fn project_name<'a>(
    root: bool,
    logical: Option<&'a str>,
    space: &'a str,
    folder: &'a str,
) -> &'a str {
    if root {
        logical.unwrap_or(space)
    } else {
        folder
    }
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
    let name = project_name(
        row.is_root,
        row.root_project_display_name.as_deref(),
        &space.slug,
        &row.display_name,
    );
    Ok(ProjectInfo {
        folder: FolderRef {
            space_id: space.space.id.clone(),
            folder_id: row.folder_id.clone(),
        },
        name: name.to_owned(),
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

/// Pages need full ancestry for the visible path of each selected project.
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

// Existence, aliases and provider headers must fit one snapshot. Walk
// parent keys in the database, without transporting paths or descriptions.
// Share direct parent edges and up to 4096 more (one disclosure page)
// across candidates. Completing long disjoint paths by point lookup keeps the
// temporary table bounded. The limit never truncates the results. Each
// unresolved parent supplies its depth only if it can reach the root.
// Descend through the shared edges to propagate that proof to candidates.
// As in FolderChain, only the Space-level .abilities interrupts inheritance.
macro_rules! live_projects {
    ($from:literal, $tail:literal) => {
        concat!("WITH RECURSIVE candidates AS MATERIALIZED (
            SELECT f.folder_id, f.parent_folder_id FROM ", $from, "
            AND f.lifecycle_state='active' AND f.is_project=1
        ), parents AS MATERIALIZED (
            SELECT DISTINCT parent_folder_id AS id FROM candidates WHERE parent_folder_id IS NOT NULL
        ), paths(id,parent) AS MATERIALIZED (
            WITH RECURSIVE walk(id,parent) AS NOT MATERIALIZED (
                SELECT p.folder_id,p.parent_folder_id FROM parents c CROSS JOIN folder_heads p
                WHERE p.space_id=$1 AND p.folder_id=c.id AND p.lifecycle_state='active'
                  AND (p.parent_folder_id IS NULL OR p.parent_folder_id<>$3 OR p.slug_fold<>$4)
                UNION
                SELECT p.folder_id,p.parent_folder_id FROM walk w CROSS JOIN folder_heads p
                WHERE p.space_id=$1 AND p.folder_id=w.parent AND p.lifecycle_state='active'
                  AND (p.parent_folder_id IS NULL OR p.parent_folder_id<>$3 OR p.slug_fold<>$4)
            )
            SELECT id,parent FROM walk LIMIT (4096 + (SELECT count(*) FROM parents))
        ), boundary(id) AS (
            SELECT id FROM parents UNION SELECT parent FROM paths EXCEPT SELECT id FROM paths
        ), lengths AS MATERIALIZED (
            SELECT c.id, (
                WITH RECURSIVE ancestors(parent,depth) AS (
                    SELECT c.id,0
                    UNION ALL
                    SELECT p.parent_folder_id,a.depth+1 FROM ancestors a CROSS JOIN folder_heads p
                    WHERE p.space_id=$1 AND p.folder_id=a.parent AND p.lifecycle_state='active'
                      AND (p.parent_folder_id IS NULL OR p.parent_folder_id<>$3 OR p.slug_fold<>$4)
                      AND a.depth<$5
                )
                SELECT depth FROM ancestors WHERE parent IS NULL
            ) AS depth FROM boundary c WHERE c.id IS NOT NULL
        ), live(id, depth) AS (
            SELECT id,depth FROM lengths WHERE depth IS NOT NULL
            UNION ALL SELECT id,1 FROM paths WHERE parent IS NULL
            UNION ALL SELECT p.id,l.depth+1 FROM live l JOIN paths p ON p.parent=l.id
            WHERE l.depth<$5
        )
        SELECT folder_id FROM candidates
        WHERE parent_folder_id IS NULL OR parent_folder_id IN (SELECT id FROM live) ", $tail)
    };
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
                            record
                        }
                        Ok(_)
                        | Err(PortError::Domain(
                            DomainError::ResourceNotFound | DomainError::AccessDenied,
                        )) => continue,
                        Err(error) => return Err(error),
                    };
                    ids.sort();
                    ids.dedup();
                    let sql = if tx.is_postgres() {
                        live_projects!("folder_heads f
                            WHERE f.space_id=$1 AND f.folder_id IN (SELECT json_array_elements_text($2::json))", "")
                    } else {
                        live_projects!("folder_heads f
                            WHERE f.space_id=$1 AND f.folder_id IN (SELECT value FROM json_each($2))", "")
                    };
                    for chunk in ids.chunks(200) {
                        let keys = serde_json::to_string(chunk)
                            .map_err(|_| DomainError::validation(ValidationReason::InvalidState))?;
                        let rows: Vec<String> = db!(read tx, sqlx::query_scalar(sql), fetch_all,
                            space_id.as_str(), &keys, space.root_folder_id.as_str(),
                            ABILITIES_FOLDER_SLUG, MAX_FOLDER_DEPTH as i64)?;
                        for raw in rows {
                            let id = FolderId::parse(&raw)?;
                            if ctx.auth().can_view_folder(&space.space, Some(&id)).is_ok() {
                                visible.insert(FolderRef {
                                    space_id: space_id.clone(),
                                    folder_id: id,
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
    space: &SpaceRecord,
    key: &str,
) -> Result<FolderId, PortError> {
    let current: Option<String> = db!(
        read tx,
        sqlx::query_scalar("SELECT folder_id FROM folder_heads
            WHERE space_id=$1 AND project_slug_fold=$2
              AND lifecycle_state='active' AND is_project=1"),
        fetch_optional,
        space.space.id.as_str(),
        key
    )?;
    // The current holder always wins, even under a trashed ancestor. Never
    // redirect a caller to a former holder when the current one is hidden.
    if let Some(id) = current {
        return Ok(FolderId::parse(&id)?);
    }

    // Test uniqueness before authorization, including archived projects.
    const ALIASES: &str = live_projects!(
        "(
            SELECT DISTINCT target_folder_id FROM project_aliases
            WHERE space_id=$1 AND old_project_slug_fold=$2
        ) a CROSS JOIN folder_heads f
        WHERE f.space_id=$1 AND f.folder_id=a.target_folder_id",
        "LIMIT 2"
    );
    let ids: Vec<String> = db!(read tx, sqlx::query_scalar(ALIASES), fetch_all,
        space.space.id.as_str(), key, space.root_folder_id.as_str(),
        ABILITIES_FOLDER_SLUG, MAX_FOLDER_DEPTH as i64)?;
    match ids.as_slice() {
        [id] => Ok(FolderId::parse(id)?),
        _ => Err(DomainError::ResourceNotFound.into()),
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
    let deadline = crate::domain::common::CommandDeadline::start(&ctx.budget, "list_projects");
    let mut scan = ProjectScan::new(usize::from(page.limit()));
    let mut opened = None;
    loop {
        let mut budget = ctx.budget.clone();
        budget.remaining = deadline.remaining(&ctx.budget)?;
        let ctx = ctx.clone();
        let page = page.clone();
        let (next_scan, scope, more) = store
            .with_read_tx_budget(Some(&budget), move |tx| {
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
                    // The public cursor records the last visible project. Within
                    // this call we can seek past hidden candidates too, provided
                    // each short read sees the exact same history and sequence.
                    match opened {
                        None => scan.seek(tx, &rec, continuation(&page, &scope)?).await?,
                        Some(previous) if previous != scope => {
                            return Err(
                                DomainError::validation(ValidationReason::CursorStale).into()
                            );
                        }
                        Some(_) => (),
                    }
                    let more = scan.batch(tx, ctx.auth(), &rec, visibility).await?;
                    Ok((scan, scope, more))
                })
            })
            .await?;
        scan = next_scan;
        if more {
            opened = Some(scope);
            continue;
        }
        let continuation = scan
            .position
            .map(|after| serde_json::to_string(&Cursor { scope, after }))
            .transpose()
            .map_err(|e| internal_not_committed("catalog_cursor", e.to_string()))?;
        return Ok(ControlPage {
            items: scan.items,
            continuation,
        });
    }
}

const LIST_PROJECTS_SQLITE: &str = "SELECT folder_id, created_seq
    FROM folder_heads
    WHERE space_id=$1 AND folder_id>$2 AND lifecycle_state='active' AND is_project=1
    AND ($3=-1 OR project_archived=$3)
    AND (parent_folder_id IS NULL OR EXISTS (
        SELECT 1 FROM folder_heads p WHERE p.space_id=$1 AND p.folder_id=folder_heads.parent_folder_id
        AND p.lifecycle_state='active'))
    ORDER BY folder_id LIMIT $4";
const LIST_PROJECTS_PG: &str = "SELECT folder_id, created_seq
    FROM folder_heads
    WHERE space_id=$1 AND folder_id COLLATE \"C\" > $2 AND lifecycle_state='active' AND is_project=1
    AND ($3=-1 OR project_archived=$3)
    AND (parent_folder_id IS NULL OR EXISTS (
        SELECT 1 FROM folder_heads p WHERE p.space_id=$1 AND p.folder_id=folder_heads.parent_folder_id
        AND p.lifecycle_state='active'))
    ORDER BY folder_id COLLATE \"C\" LIMIT $4";

#[derive(sqlx::FromRow)]
pub(super) struct ProjectHeader {
    pub folder_id: String,
    pub head_rev_id: String,
    pub display_name: String,
    pub root_project_display_name: Option<String>,
    pub project_slug: String,
    pub is_root: bool,
}

/// Called after Space-wide authorization, including on the pinned recheck.
pub(super) async fn active_headers(
    tx: &mut BackendConn<'_>,
    space: &SpaceRecord,
    limit: usize,
) -> Result<Vec<ProjectHeader>, PortError> {
    const SQL: &str = concat!(
        "SELECT f.folder_id, f.head_rev_id, f.display_name,
                f.root_project_display_name, f.project_slug, f.is_root<>0 AS is_root
         FROM folder_heads f WHERE f.space_id=$1 AND f.folder_id IN (",
        live_projects!(
            "folder_heads f WHERE f.space_id=$1 AND f.project_archived=$2",
            "LIMIT $6"
        ),
        ")"
    );
    let mut rows: Vec<ProjectHeader> = db!(read tx, sqlx::query_as(SQL), fetch_all,
        space.space.id.as_str(), 0_i32, space.root_folder_id.as_str(),
        ABILITIES_FOLDER_SLUG, MAX_FOLDER_DEPTH as i64, limit as i64 + 1)?;
    if rows.len() > limit {
        return Err(DomainError::validation(ValidationReason::BudgetExceeded).into());
    }
    // Use identical byte order for disclosure and revalidation regardless
    // of the database collation.
    rows.sort_unstable_by(|a, b| a.folder_id.cmp(&b.folder_id));
    Ok(rows)
}

struct ProjectScan {
    key: String,
    items: Vec<ProjectInfo>,
    limit: usize,
    remaining: usize,
    position: Option<ProjectPosition>,
}

impl ProjectScan {
    fn new(limit: usize) -> Self {
        Self {
            key: String::new(),
            items: Vec::new(),
            limit,
            remaining: MAX_BATCH_METADATA_BYTES,
            position: None,
        }
    }

    async fn seek(
        &mut self,
        tx: &mut BackendConn<'_>,
        space: &SpaceRecord,
        after: Option<ProjectPosition>,
    ) -> Result<(), PortError> {
        let id = &space.space.id;
        self.key = match after {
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
        Ok(())
    }

    /// Return true only if we still need another batch to find a visible
    /// successor. Bound the number of independent deep chains per read.
    async fn batch(
        &mut self,
        tx: &mut BackendConn<'_>,
        auth: &EngineAuthContext,
        space: &SpaceRecord,
        visibility: ProjectVisibility,
    ) -> Result<bool, PortError> {
        let id = &space.space.id;
        let pin = auth
            .spaces()
            .get(id)
            .ok_or(DomainError::ResourceNotFound)?
            .project_root
            .as_ref();
        if pin.is_some() && !self.key.is_empty() {
            // A pinned catalog contains at most one result and never paginates.
            return Err(DomainError::validation(ValidationReason::CursorStale).into());
        }
        let archive: i32 = match visibility {
            ProjectVisibility::ActiveOnly => 0,
            ProjectVisibility::ArchivedOnly => 1,
            ProjectVisibility::IncludeArchived => -1,
        };
        const MAX_CHAINS: usize = 16;
        let batch = if self.key.is_empty() {
            (self.limit + 1).min(MAX_CHAINS)
        } else {
            MAX_CHAINS
        };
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
            db!(read tx, sqlx::query_as(sql), fetch_all, id.as_str(), &self.key, archive, batch as i64)?
        };
        let Some((last, _)) = rows.last() else {
            self.position = None;
            return Ok(false);
        };
        self.key.clone_from(last);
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
            if self.items.len() + visible.len() == self.limit {
                more = true;
                break;
            }
            self.position = Some(if folder == space.root_folder_id {
                ProjectPosition::Root
            } else {
                ProjectPosition::Created(*seq)
            });
            visible.push(folder);
            ancestries.push(ancestor);
        }
        let mut heads = load_folder_heads_batch_tx(tx, id, &visible, &mut self.remaining).await?;
        for (folder, ancestry) in visible.into_iter().zip(ancestries) {
            let row = heads.remove(&folder).ok_or(DomainError::ResourceNotFound)?;
            let info = project_info(auth, space, &row, &ancestry)?;
            charge_metadata(
                &mut self.remaining,
                info.path.len()
                    + info.folder.folder_id.as_str().len()
                    + info.revision.as_str().len(),
            )?;
            self.items.push(info);
        }
        if more {
            return Ok(false);
        }
        if pin.is_some() || rows.len() < batch {
            self.position = None;
            return Ok(false);
        }
        Ok(true)
    }
}

#[test]
fn shared_project_prefix_is_visited_once_per_catalog_scan() {
    use rusqlite::{Connection, StatementStatus, params};

    let db = Connection::open_in_memory().unwrap();
    db.execute_batch(crate::schema::SQLITE_BASELINE_DDL)
        .unwrap();
    db.execute_batch(
        "PRAGMA foreign_keys=OFF;
         WITH RECURSIVE n(i) AS (
           VALUES (1) UNION ALL SELECT i+1 FROM n WHERE i<1024
         ), folders(id, parent, project) AS (
           VALUES ('root', NULL, 0), ('visible', 'root', 1)
           UNION ALL SELECT 'p'||i, CASE WHEN i=1 THEN 'root' ELSE 'p'||(i-1) END, 0
               FROM n WHERE i<=250
           UNION ALL SELECT 'child'||i, 'p250', 0 FROM n
           UNION ALL SELECT 'project'||i, 'child'||i, 1 FROM n
         )
         INSERT INTO folder_heads(space_id,folder_id,parent_folder_id,is_root,
             slug,slug_fold,display_name,is_project,project_slug,project_slug_fold,
             lifecycle_state,rev_seq,head_rev_id,created_seq,updated_seq,updated_at_sec,updated_at_nsec)
         SELECT 's',id,parent,parent IS NULL,id,id,id,project,
             CASE WHEN project THEN id END,CASE WHEN project THEN id END,
             'active',1,'rev',0,0,0,0 FROM folders;",
    ).unwrap();
    let scan = |max_steps| {
        let mut stmt = db
            .prepare(live_projects!(
                "folder_heads f WHERE f.space_id=$1 AND f.project_archived=$2",
                ""
            ))
            .unwrap();
        let ids = stmt
            .query_map(
                params![
                    "s",
                    0,
                    "root",
                    ABILITIES_FOLDER_SLUG,
                    MAX_FOLDER_DEPTH as i64
                ],
                |r| r.get::<_, String>(0),
            )
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        let steps = stmt.get_status(StatementStatus::VmStep);
        // Walking the same 250 ancestors 1024 times takes millions of steps.
        assert!(steps < max_steps, "{steps} steps");
        ids
    };
    assert_eq!(scan(500_000).len(), 1025);
    db.execute(
        "UPDATE folder_heads SET lifecycle_state='trashed' WHERE folder_id='p1'",
        [],
    )
    .unwrap();
    assert_eq!(scan(500_000), ["visible"]);
    // Ordinary siblings of the hidden subtree are outside every candidate path.
    db.execute_batch(
        "WITH RECURSIVE n(i) AS (
           VALUES (1) UNION ALL SELECT i+1 FROM n WHERE i<99000
         )
         INSERT INTO folder_heads(space_id,folder_id,parent_folder_id,is_root,
             slug,slug_fold,display_name,is_project,lifecycle_state,rev_seq,
             head_rev_id,created_seq,updated_seq,updated_at_sec,updated_at_nsec)
         SELECT 's','other'||i,'root',0,'other'||i,'other'||i,'Other',0,
             'active',1,'rev',0,0,0,0 FROM n;
         ANALYZE;",
    )
    .unwrap();
    assert_eq!(scan(500_000), ["visible"]);
    // The shared edge limit must not become a limit on candidates.
    db.execute_batch(
        "UPDATE folder_heads SET parent_folder_id='other'||(CAST(substr(folder_id,6) AS INTEGER)+5000),
             is_project=1,project_slug=slug,project_slug_fold=slug_fold
         WHERE folder_id LIKE 'other%' AND CAST(substr(folder_id,6) AS INTEGER)<=4097;
        UPDATE folder_heads SET parent_folder_id='other'||(CAST(substr(folder_id,6) AS INTEGER)+5000)
         WHERE folder_id LIKE 'other%' AND CAST(substr(folder_id,6) AS INTEGER) BETWEEN 5001 AND 9097;",
    ).unwrap();
    assert_eq!(scan(1_500_000).len(), 4098);
}
