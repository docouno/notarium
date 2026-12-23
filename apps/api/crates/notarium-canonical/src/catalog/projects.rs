//! Project handles are Space-wide logical keys. Folder paths are derived only
//! after selecting the current physical node and admitting its live ancestry.
use super::*;
use crate::{
    domain::common::{
        CommandDeadline, FolderAncestryCache, FolderAncestryFacts, load_folder_heads_batch_tx,
    },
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
    let deadline = CommandDeadline::start(&ctx.budget, "lookup_project");
    enum FirstPage {
        Resolved(ProjectInfo),
        Continue {
            key: String,
            seed: ProjectSet,
            after: String,
        },
    }
    let resolved = match &address {
        Address::Slug(slug) => {
            let key = project_slug_key(slug)?;
            let mut budget = ctx.budget.clone();
            budget.remaining = deadline.remaining(&budget)?;
            let ctx_direct = ctx.clone();
            let key_direct = key.clone();
            let page = store
                .with_read_tx_budget(Some(&budget), move |tx| {
                    Box::pin(async move {
                        let space = load_space_record(tx, &ctx_direct.scope().space_id).await?;
                        ctx_direct.check_current(&space.scope)?;
                        if !ctx_direct.auth().spaces().contains_key(&space.space.id) {
                            return Err(DomainError::ResourceNotFound.into());
                        }
                        let current: Option<String> = db!(
                            read tx,
                            sqlx::query_scalar(
                                "SELECT folder_id FROM folder_heads
                                 WHERE space_id=$1 AND project_slug_fold=$2
                                   AND lifecycle_state='active' AND is_project=1"
                            ),
                            fetch_optional,
                            space.space.id.as_str(),
                            key_direct.as_str()
                        )?;
                        if let Some(id) = current {
                            let reference = FolderRef {
                                space_id: space.space.id.clone(),
                                folder_id: FolderId::parse(&id)?,
                            };
                            let (row, ancestry) = live_folder(
                                tx,
                                ctx_direct.auth(),
                                &space,
                                &reference,
                                &mut FolderAncestryCache::default(),
                            )
                            .await?;
                            return Ok(FirstPage::Resolved(project_info(
                                ctx_direct.auth(),
                                &space,
                                &row,
                                &ancestry,
                            )?));
                        }
                        if space.space.lifecycle != SpaceLifecycle::Active
                            || space.space.kind == SpaceKind::Instance
                        {
                            return Err(DomainError::ResourceNotFound.into());
                        }
                        let keys: Vec<String> = db!(
                            read tx,
                            sqlx::query_scalar(
                                "SELECT DISTINCT target_folder_id FROM project_aliases
                                 WHERE space_id=$1 AND old_project_slug_fold=$2
                                 ORDER BY target_folder_id LIMIT $3"
                            ),
                            fetch_all,
                            space.space.id.as_str(),
                            key_direct.as_str(),
                            PROJECT_BATCH as i64
                        )?;
                        let Some(last) = keys.last().cloned() else {
                            return Err(DomainError::ResourceNotFound.into());
                        };
                        let visible = reachable_project_ids_tx(tx, &space, &keys).await?;
                        if visible.len() > 1 {
                            return Err(DomainError::ResourceNotFound.into());
                        }
                        if keys.len() < PROJECT_BATCH {
                            let [id] = visible.as_slice() else {
                                return Err(DomainError::ResourceNotFound.into());
                            };
                            let reference = FolderRef {
                                space_id: space.space.id.clone(),
                                folder_id: id.clone(),
                            };
                            let (row, ancestry) = live_folder(
                                tx,
                                ctx_direct.auth(),
                                &space,
                                &reference,
                                &mut FolderAncestryCache::default(),
                            )
                            .await?;
                            return Ok(FirstPage::Resolved(project_info(
                                ctx_direct.auth(),
                                &space,
                                &row,
                                &ancestry,
                            )?));
                        }
                        Ok(FirstPage::Continue {
                            key: key_direct,
                            seed: ProjectSet {
                                space: space.space,
                                scope: space.scope,
                                through: space.last_seq,
                                ids: visible,
                            },
                            after: last,
                        })
                    })
                })
                .await?;
            match page {
                FirstPage::Resolved(info) => return Ok(info),
                FirstPage::Continue { key, seed, after } => Some(
                    collect_from(
                        store,
                        AccountContext::new(ctx.auth().clone(), ctx.budget.clone()),
                        ctx.scope().space_id.clone(),
                        Selection::Slug(key, ctx.scope().clone()),
                        deadline,
                        Some((seed, after)),
                    )
                    .await?,
                ),
            }
        }
        Address::Folder(_) | Address::Root => None,
    };
    let mut budget = ctx.budget.clone();
    budget.remaining = deadline.remaining(&budget)?;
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
                    Address::Slug(_) => {
                        let found = resolved.ok_or(DomainError::ResourceNotFound)?;
                        found.check(tx, &space).await?;
                        let [id] = found.ids.as_slice() else {
                            return Err(DomainError::ResourceNotFound.into());
                        };
                        FolderRef {
                            space_id: space.space.id.clone(),
                            folder_id: id.clone(),
                        }
                    }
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

// Bound each snapshot even for disjoint deep trees. Share paths within
// the batch. Each step probes a single parent by primary key. A missing
// or hidden parent terminates its path just like a NULL link. Only a
// path that reaches the Space's own root is valid.
const PROJECT_BATCH: usize = 32;
macro_rules! live_projects {
    ($keys:literal) => {
        concat!(
            "WITH RECURSIVE candidates AS MATERIALIZED (
            SELECT folder_id,parent_folder_id FROM folder_heads
            WHERE space_id=$1 AND folder_id IN (",
            $keys,
            ")
              AND lifecycle_state='active' AND is_project=1
        ), paths(id,parent) AS (
            SELECT folder_id,parent_folder_id FROM candidates
            UNION
            SELECT w.parent, (
                SELECT p.parent_folder_id FROM folder_heads p
                WHERE p.space_id=$1 AND p.folder_id=w.parent AND p.lifecycle_state='active'
                  AND (p.parent_folder_id IS NULL OR p.parent_folder_id<>$3 OR p.slug_fold<>$4)
            ) FROM paths w WHERE w.parent IS NOT NULL
        )
        SELECT id,parent,id IN (SELECT folder_id FROM candidates) FROM paths"
        )
    };
}

// PostgreSQL can rescan the entire recursive result for every level of
// a reverse join. Index the distinct parent keys once per batch instead.
type ProjectEdge = (String, Option<String>, bool);
fn reachable_projects<'a>(rows: &'a [ProjectEdge], root: &str) -> Vec<&'a str> {
    let parents = rows
        .iter()
        .map(|(id, parent, _)| (id.as_str(), parent.as_deref()))
        .collect::<std::collections::HashMap<_, _>>();
    let mut visible = Vec::new();
    for (id, _, candidate) in rows {
        if !candidate {
            continue;
        }
        let mut current = id.as_str();
        for _ in 0..=MAX_FOLDER_DEPTH {
            match parents.get(current) {
                Some(Some(parent)) => current = parent,
                Some(None) if current == root => {
                    visible.push(id.as_str());
                    break;
                }
                _ => break,
            }
        }
    }
    visible
}

pub(super) enum Selection {
    Slug(String, HistoryScope),
    Active {
        limit: usize,
        primary: HistoryScope,
        history: HistoryScope,
        boundary: crate::runtime::taint::BoundaryTaint,
    },
    Keys(std::vec::IntoIter<FolderId>),
}

pub(super) struct ProjectSet {
    space: Space,
    scope: HistoryScope,
    through: SpaceSeq,
    ids: Vec<FolderId>,
}

impl ProjectSet {
    // All folder changes, including project aliases and placement, publish
    // folder events. Unrelated note writes need not invalidate a long read.
    async fn check(&self, tx: &mut BackendConn<'_>, space: &SpaceRecord) -> Result<(), PortError> {
        space.scope.check(&self.scope)?;
        if self.space != space.space {
            return Err(DomainError::validation(ValidationReason::CursorStale).into());
        }
        if self.through > space.last_seq {
            return Err(DomainError::validation(ValidationReason::CursorStale).into());
        }
        if self.through == space.last_seq {
            return Ok(());
        }
        let changed: Option<i32> = db!(read tx, sqlx::query_scalar(
            "SELECT 1 FROM change_log WHERE space_id=$1 AND history_incarnation=$2 AND space_seq>$3 AND entity_type='folder' LIMIT 1"),
            fetch_optional, space.space.id.as_str(), space.scope.incarnation.as_bytes().as_slice(), self.through.get() as i64)?;
        if changed.is_some() {
            return Err(DomainError::validation(ValidationReason::CursorStale).into());
        }
        Ok(())
    }
}

const ACTIVE_IDS_SQLITE: &str = "SELECT folder_id FROM folder_heads
    WHERE space_id=$1 AND folder_id>$2 AND lifecycle_state='active' AND is_project=1 AND project_archived=0
    ORDER BY folder_id LIMIT $3";
const ACTIVE_IDS_PG: &str = "SELECT folder_id FROM folder_heads
    WHERE space_id=$1 AND folder_id COLLATE \"C\">$2 AND lifecycle_state='active' AND is_project=1 AND project_archived=0
    ORDER BY folder_id COLLATE \"C\" LIMIT $3";

async fn reachable_project_ids_tx(
    tx: &mut BackendConn<'_>,
    space: &SpaceRecord,
    keys: &[String],
) -> Result<Vec<FolderId>, PortError> {
    let sql = if tx.is_postgres() {
        live_projects!("SELECT json_array_elements_text($2::json)")
    } else {
        live_projects!("SELECT value FROM json_each($2)")
    };
    let encoded = serde_json::to_string(keys)
        .map_err(|_| DomainError::validation(ValidationReason::InvalidState))?;
    let rows: Vec<ProjectEdge> = db!(
        read tx, sqlx::query_as(sql), fetch_all,
        space.space.id.as_str(), &encoded,
        space.root_folder_id.as_str(), ABILITIES_FOLDER_SLUG
    )?;
    reachable_projects(&rows, space.root_folder_id.as_str())
        .into_iter()
        .map(FolderId::parse)
        .collect::<Result<Vec<_>, _>>()
        .map_err(Into::into)
}

pub(super) async fn collect(
    store: &CanonicalStore,
    ctx: AccountContext,
    space_id: SpaceId,
    selection: Selection,
    deadline: CommandDeadline,
) -> Result<ProjectSet, PortError> {
    collect_from(store, ctx, space_id, selection, deadline, None).await
}

async fn collect_from(
    store: &CanonicalStore,
    ctx: AccountContext,
    space_id: SpaceId,
    mut selection: Selection,
    deadline: CommandDeadline,
    initial: Option<(ProjectSet, String)>,
) -> Result<ProjectSet, PortError> {
    let (mut opened, mut after) = match initial {
        Some((seed, cursor)) => (Some(seed), cursor),
        None => (None, String::new()),
    };
    loop {
        let mut budget = ctx.budget.clone();
        budget.remaining = deadline.remaining(&budget)?;
        let space_id = space_id.clone();
        let auth = ctx.auth().clone();
        let (found, next, last, done) = store
            .with_read_tx_budget(Some(&budget), move |tx| {
                Box::pin(async move {
                    // Validate the request before a foreign lifecycle or
                    // pagination error can depend on the current incarnation.
                    if let Selection::Active { primary, .. } = &selection
                        && primary.space_id != space_id
                    {
                        let record = load_space_record(tx, &primary.space_id).await?;
                        record.scope.check(primary)?;
                        if record.space.lifecycle != SpaceLifecycle::Active {
                            return Err(DomainError::ResourceNotFound.into());
                        }
                    }
                    let space = load_space_record(tx, &space_id).await?;
                    if let Selection::Slug(_, expected) = &selection {
                        space.scope.check(expected)?;
                    }
                    if let Selection::Active { primary, history, boundary, .. } = &selection {
                        if primary.space_id == space_id {
                            space.scope.check(primary)?;
                        }
                        space.scope.check(history)?;
                        if opened.is_none() && space.space.lifecycle == SpaceLifecycle::Active {
                            boundary.stage(auth.check_space_boundary(&space.space)?);
                        }
                    }
                    let mut found = if let Some(mut found) = opened {
                        found.check(tx, &space).await?;
                        found.through = space.last_seq;
                        found
                    } else {
                        ProjectSet {
                            space: space.space.clone(),
                            scope: space.scope.clone(),
                            through: space.last_seq,
                            ids: Vec::new(),
                        }
                    };
                    if space.space.lifecycle != SpaceLifecycle::Active
                        || space.space.kind == SpaceKind::Instance
                    {
                        found.ids.clear();
                        return Ok((found, selection, after, true));
                    }
                    let keys: Vec<String> = match &mut selection {
                        Selection::Keys(ids) => {
                            ids.take(PROJECT_BATCH).map(|id| id.to_string()).collect()
                        }
                        Selection::Active { .. } => {
                            // The disclosure snapshot rechecks authorization before delivery.
                            if auth.can_view_folder(&space.space, None).is_err() {
                                return Ok((found, selection, after, true));
                            }
                            let sql = if tx.is_postgres() {
                                ACTIVE_IDS_PG
                            } else {
                                ACTIVE_IDS_SQLITE
                            };
                            db!(read tx, sqlx::query_scalar(sql), fetch_all,
                                space_id.as_str(), &after, PROJECT_BATCH as i64)?
                        }
                        Selection::Slug(key, _) => {
                            db!(
                                read tx, sqlx::query_scalar(
                                    "SELECT DISTINCT target_folder_id FROM project_aliases
                                     WHERE space_id=$1 AND old_project_slug_fold=$2 AND target_folder_id>$3
                                     ORDER BY target_folder_id LIMIT $4"),
                                fetch_all, space_id.as_str(), key.as_str(), &after, PROJECT_BATCH as i64
                            )?
                        }
                    };
                    let Some(last) = keys.last() else {
                        return Ok((found, selection, after, true));
                    };
                    for id in reachable_project_ids_tx(tx, &space, &keys).await? {
                        // Slug uniqueness is Space-wide, including archived projects.
                        if !matches!(selection, Selection::Keys(_))
                            || auth.can_view_folder(&space.space, Some(&id)).is_ok()
                        {
                            found.ids.push(id);
                        }
                    }
                    let done = keys.len() < PROJECT_BATCH
                        || match &selection {
                            Selection::Slug(..) => found.ids.len() > 1,
                            Selection::Active { limit, .. } => found.ids.len() > *limit,
                            Selection::Keys(ids) => ids.len() == 0,
                        };
                    Ok((found, selection, last.clone(), done))
                })
            })
            .await?;
        if done {
            return Ok(found);
        }
        opened = Some(found);
        selection = next;
        after = last;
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
    let deadline = CommandDeadline::start(&ctx.budget, "existing_projects");
    let multiple = by_space.len() > 1;
    let mut cuts = Vec::new();
    let mut visible = std::collections::BTreeSet::new();
    for (space_id, mut ids) in by_space {
        ids.sort();
        ids.dedup();
        let mut found = match collect(
            store,
            ctx.clone(),
            space_id.clone(),
            Selection::Keys(ids.into_iter()),
            deadline,
        )
        .await
        {
            Ok(found) => found,
            Err(PortError::Domain(DomainError::ResourceNotFound | DomainError::AccessDenied)) => {
                cuts.push((space_id, None));
                continue;
            }
            Err(error) => return Err(error),
        };
        visible.extend(found.ids.drain(..).map(|folder_id| FolderRef {
            space_id: space_id.clone(),
            folder_id,
        }));
        cuts.push((space_id, Some(found)));
    }
    // A cross-Space result must still describe one snapshot, including
    // negative lookups. A single Space was checked in the last batch.
    if multiple {
        let mut budget = ctx.budget.clone();
        budget.remaining = deadline.remaining(&budget)?;
        store
            .with_read_tx_budget(Some(&budget), move |tx| {
                Box::pin(async move {
                    for (id, cut) in cuts {
                        match (cut, load_space_record(tx, &id).await) {
                            (Some(found), Ok(space)) => found.check(tx, &space).await?,
                            (
                                None,
                                Err(PortError::Domain(
                                    DomainError::ResourceNotFound | DomainError::AccessDenied,
                                )),
                            ) => (),
                            (None, Ok(_)) => {
                                return Err(
                                    DomainError::validation(ValidationReason::CursorStale).into()
                                );
                            }
                            (_, Err(error)) => return Err(error),
                        }
                    }
                    Ok(())
                })
            })
            .await?;
    }
    Ok(projects
        .into_iter()
        .filter(|project| visible.contains(project))
        .collect())
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Cursor {
    scope: String,
    after: ProjectPosition,
}

// The root has no creation event. Other positions use the indexed event
// sequence instead of including entity IDs in opaque account continuations.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(super) enum ProjectPosition {
    Root,
    Created(i64),
}

fn cursor_scope(base_scope: &str, after: &ProjectPosition) -> Result<String, PortError> {
    Ok(blake3::hash(&crate::codec::encode_msgpack(&(
        "visible-projects-cursor-v1",
        base_scope,
        after,
    ))?)
    .to_hex()
    .to_string())
}

fn continuation(
    page: &ControlPageRequest,
    base_scope: &str,
) -> Result<Option<ProjectPosition>, PortError> {
    page.continuation()
        .map(|raw| {
            let stale = || DomainError::validation(ValidationReason::CursorStale);
            if raw.len() > 2048 {
                return Err(stale().into());
            }
            let value: Cursor = serde_json::from_str(raw).map_err(|_| stale())?;
            if value.scope != cursor_scope(base_scope, &value.after)? {
                return Err(stale().into());
            }
            Ok(value.after)
        })
        .transpose()
}

const FOLDER_HAS_NESTED_PROJECT_SQLITE: &str = "
WITH RECURSIVE subtree(folder_id, depth, is_project) AS (
    SELECT folder_id, 0, is_project
    FROM folder_heads WHERE space_id = ?1 AND folder_id = ?2
    UNION ALL
    SELECT child.folder_id, parent.depth + 1, child.is_project
    FROM subtree AS parent
    CROSS JOIN folder_heads AS child INDEXED BY idx_folder_heads_parent_lifecycle
    WHERE child.space_id = ?1 AND child.parent_folder_id = parent.folder_id
      AND child.lifecycle_state IN ('active', 'trashed')
)
SELECT EXISTS(SELECT 1 FROM subtree WHERE depth > 0 AND is_project = 1)";

const FOLDER_HAS_NESTED_PROJECT_PG: &str = "
WITH RECURSIVE subtree(folder_id, depth, is_project) AS (
    SELECT folder_id, 0, is_project
    FROM folder_heads WHERE space_id = $1 AND folder_id = $2
    UNION ALL
    SELECT child.folder_id, parent.depth + 1, child.is_project
    FROM subtree AS parent
    CROSS JOIN LATERAL (
        SELECT folder_id, is_project FROM folder_heads
        WHERE space_id = $1 AND parent_folder_id = parent.folder_id
          AND lifecycle_state IN ('active', 'trashed')
        OFFSET 0
    ) AS child
)
SELECT EXISTS(SELECT 1 FROM subtree WHERE depth > 0 AND is_project = 1)";

pub(super) async fn folder_has_nested_project(
    store: &CanonicalStore,
    ctx: SpaceContext,
    folder: FolderRef,
) -> Result<bool, PortError> {
    if folder.space_id != ctx.scope().space_id {
        return Err(DomainError::ResourceNotFound.into());
    }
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
                if rec.space.lifecycle != SpaceLifecycle::Active
                    || grant.read_classes.is_empty()
                    || !ctx.auth().can_access_space_wide(&rec.space.id)
                {
                    return Err(DomainError::ResourceNotFound.into());
                }
                let exists: bool = match tx {
                    BackendConn::Sqlite(conn) => {
                        sqlx::query_scalar(FOLDER_HAS_NESTED_PROJECT_SQLITE)
                            .bind(rec.space.id.as_str())
                            .bind(folder.folder_id.as_str())
                            .fetch_one(&mut **conn)
                            .await
                            .map_err(|err| {
                                internal_not_committed(
                                    "sqlite_folder_has_nested_project",
                                    err.to_string(),
                                )
                            })?
                    }
                    BackendConn::Postgres(conn) => sqlx::query_scalar(FOLDER_HAS_NESTED_PROJECT_PG)
                        .bind(rec.space.id.as_str())
                        .bind(folder.folder_id.as_str())
                        .fetch_one(&mut **conn)
                        .await
                        .map_err(|err| {
                            crate::runtime::pg_read_error("pg_folder_has_nested_project", err)
                        })?,
                };
                Ok(exists)
            })
        })
        .await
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
                        None => {
                            scan.seek(
                                tx,
                                ctx.auth(),
                                &rec,
                                visibility,
                                continuation(&page, &scope)?,
                            )
                            .await?
                        }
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
            .map(|after| -> Result<String, PortError> {
                let bound_scope = cursor_scope(&scope, &after)?;
                serde_json::to_string(&Cursor {
                    scope: bound_scope,
                    after,
                })
                .map_err(|e| internal_not_committed("catalog_cursor", e.to_string()))
            })
            .transpose()?;
        return Ok(ControlPage {
            items: scan.items,
            continuation,
        });
    }
}

// Bound the key range before checking parents. A full page ends with a
// continuation row even when every key is hidden. Order it after the last
// eligible key so stopping early never skips an eligible project.
macro_rules! list_project_keys {
    ($index:literal, $id:literal, $archived_filter:literal, $limit_param:literal) => {
        concat!(
            "WITH page AS MATERIALIZED (
                SELECT ",
            $id,
            " AS id,created_seq,parent_folder_id FROM folder_heads",
            $index,
            "
                WHERE space_id=$1 AND ",
            $id,
            ">$2
                  AND lifecycle_state='active' AND is_project=1",
            $archived_filter,
            "
                ORDER BY ",
            $id,
            " LIMIT ",
            $limit_param,
            "
            )
            SELECT id,created_seq,TRUE FROM page
            WHERE parent_folder_id IS NULL OR EXISTS (
                SELECT 1 FROM folder_heads p WHERE p.space_id=$1
                  AND p.folder_id=page.parent_folder_id AND p.lifecycle_state='active')
            UNION ALL
            SELECT MAX(id),0,FALSE FROM page HAVING COUNT(*)=",
            $limit_param,
            "
            ORDER BY 1,3 DESC"
        )
    };
}
const LIST_PROJECTS_ALL_SQLITE: &str = list_project_keys!(
    " INDEXED BY idx_folder_heads_active_projects_id",
    "folder_id",
    "",
    "$3"
);
const LIST_PROJECTS_ALL_PG: &str = list_project_keys!("", "folder_id COLLATE \"C\"", "", "$3");
const LIST_PROJECTS_ARCHIVED_SQLITE: &str = list_project_keys!(
    " INDEXED BY idx_folder_heads_active_projects_archived_id",
    "folder_id",
    " AND project_archived=$3",
    "$4"
);
const LIST_PROJECTS_ARCHIVED_PG: &str = list_project_keys!(
    "",
    "folder_id COLLATE \"C\"",
    " AND project_archived=$3",
    "$4"
);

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
    found: &ProjectSet,
) -> Result<Vec<ProjectHeader>, PortError> {
    found.check(tx, space).await?;
    if found.ids.len() > limit {
        return Err(DomainError::validation(ValidationReason::BudgetExceeded).into());
    }
    let ids = serde_json::to_string(&found.ids)
        .map_err(|_| DomainError::validation(ValidationReason::InvalidState))?;
    macro_rules! headers {
        ($keys:literal) => {
            concat!(
                "SELECT folder_id,head_rev_id,display_name,
            root_project_display_name,project_slug,is_root<>0 AS is_root
            FROM folder_heads WHERE space_id=$1 AND folder_id IN (",
                $keys,
                ")"
            )
        };
    }
    let sql = if tx.is_postgres() {
        headers!("SELECT json_array_elements_text($2::json)")
    } else {
        headers!("SELECT value FROM json_each($2)")
    };
    let mut rows: Vec<ProjectHeader> =
        db!(read tx, sqlx::query_as(sql), fetch_all, space.space.id.as_str(), &ids)?;
    // Use identical byte order for disclosure and revalidation regardless
    // of the database collation.
    rows.sort_unstable_by(|a, b| a.folder_id.cmp(&b.folder_id));
    Ok(rows)
}

struct ProjectScan {
    key: String,
    sparse: bool,
    items: Vec<ProjectInfo>,
    limit: usize,
    remaining: usize,
    position: Option<ProjectPosition>,
}

impl ProjectScan {
    fn new(limit: usize) -> Self {
        Self {
            key: String::new(),
            sparse: false,
            items: Vec::new(),
            limit,
            remaining: MAX_BATCH_METADATA_BYTES,
            position: None,
        }
    }

    async fn seek(
        &mut self,
        tx: &mut BackendConn<'_>,
        auth: &EngineAuthContext,
        space: &SpaceRecord,
        visibility: ProjectVisibility,
        after: Option<ProjectPosition>,
    ) -> Result<(), PortError> {
        let stale = || DomainError::validation(ValidationReason::CursorStale);
        let id = &space.space.id;
        let Some(after) = after else {
            self.key = String::new();
            return Ok(());
        };
        let archive: i32 = match visibility {
            ProjectVisibility::ActiveOnly => 0,
            ProjectVisibility::ArchivedOnly => 1,
            ProjectVisibility::IncludeArchived => -1,
        };
        let (candidate, raw) = match after {
            ProjectPosition::Root => (
                space.root_folder_id.clone(),
                space.root_folder_id.to_string(),
            ),
            ProjectPosition::Created(seq) => {
                let raw: String = db!(
                    read tx,
                    sqlx::query_scalar(
                        "SELECT entity_id FROM change_log WHERE space_id=$1
                         AND space_seq=$2 AND entity_type='folder' AND op_kind='create'"
                    ),
                    fetch_optional,
                    id.as_str(),
                    seq
                )?
                .ok_or_else(stale)?;
                (FolderId::parse(&raw).map_err(|_| stale())?, raw)
            }
        };
        let live_project: Option<i32> = db!(
            read tx,
            sqlx::query_scalar(
                "SELECT 1 FROM folder_heads
                 WHERE space_id=$1 AND folder_id=$2 AND is_project=1
                   AND lifecycle_state='active' AND ($3=-1 OR project_archived=$3)"
            ),
            fetch_optional,
            id.as_str(),
            candidate.as_str(),
            archive
        )?;
        if live_project.is_none() {
            return Err(stale().into());
        }
        let reachable = reachable_project_ids_tx(tx, space, std::slice::from_ref(&raw)).await?;
        if !reachable.contains(&candidate)
            || auth
                .can_view_folder(&space.space, Some(&candidate))
                .is_err()
        {
            return Err(stale().into());
        }
        self.key = raw;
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
        } else if self.sparse {
            512
        } else {
            MAX_CHAINS
        };
        let rows: Vec<(String, i64, bool)> = if let Some(pin) = pin {
            // A project token has only one candidate. Seek it by primary key
            // instead of scanning the Space's projects to find the same ID.
            db!(
                read tx,
                sqlx::query_as("SELECT folder_id, created_seq, TRUE FROM folder_heads
                    WHERE space_id=$1 AND folder_id=$2 AND is_project=1
                      AND lifecycle_state='active' AND ($3=-1 OR project_archived=$3)"),
                fetch_all,
                id.as_str(),
                pin.as_str(),
                archive
            )?
        } else if archive == -1 {
            let sql = if tx.is_postgres() {
                LIST_PROJECTS_ALL_PG
            } else {
                LIST_PROJECTS_ALL_SQLITE
            };
            db!(read tx, sqlx::query_as(sql), fetch_all, id.as_str(), &self.key, batch as i64)?
        } else {
            let sql = if tx.is_postgres() {
                LIST_PROJECTS_ARCHIVED_PG
            } else {
                LIST_PROJECTS_ARCHIVED_SQLITE
            };
            db!(read tx, sqlx::query_as(sql), fetch_all, id.as_str(), &self.key, archive, batch as i64)?
        };
        let mut candidates = Vec::new();
        let mut more_keys = false;
        for (raw, seq, eligible) in &rows {
            self.key.clone_from(raw);
            if !eligible {
                more_keys = true;
                break;
            }
            candidates.push((FolderId::parse(raw)?, *seq));
            if candidates.len() == MAX_CHAINS {
                more_keys = rows.len() > MAX_CHAINS;
                break;
            }
        }
        self.sparse = more_keys && candidates.len() < MAX_CHAINS;
        let mut cache = FolderAncestryCache::default();
        let ids: Vec<_> = candidates.iter().map(|(id, _)| id.clone()).collect();
        cache.preload_batch_tx(tx, id, &ids).await?;
        let mut visible = Vec::new();
        let mut ancestries = Vec::new();
        let mut more = false;
        for (folder, seq) in candidates {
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
                ProjectPosition::Created(seq)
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
        if !more_keys {
            self.position = None;
            return Ok(false);
        }
        Ok(true)
    }
}

#[test]
fn shared_project_prefix_rejects_missing_parents_cycles_and_excess_depth() {
    let mut rows = vec![("root".to_owned(), None, true)];
    for n in 1..=MAX_FOLDER_DEPTH + 1 {
        rows.push((
            n.to_string(),
            Some(rows.last().unwrap().0.clone()),
            n >= MAX_FOLDER_DEPTH,
        ));
    }
    rows.push(("orphan".to_owned(), Some("missing".to_owned()), true));
    rows.push(("cycle".to_owned(), Some("cycle".to_owned()), true));
    assert_eq!(reachable_projects(&rows, "root"), ["root", "256"]);
}

#[test]
fn shared_project_prefix_is_visited_once_per_catalog_batch() {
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
             slug,slug_fold,display_name,is_project,project_slug,project_slug_fold,project_marked_seq,
             lifecycle_state,rev_seq,head_rev_id,created_seq,updated_seq,updated_at_sec,updated_at_nsec)
         SELECT 's',id,parent,parent IS NULL,id,id,id,project,
             CASE WHEN project THEN id END,CASE WHEN project THEN id END,CASE WHEN project THEN 1 END,
             'active',1,'rev',0,0,0,0 FROM folders;",
    ).unwrap();
    let scan = || {
        let mut ids = Vec::new();
        let mut after = String::new();
        loop {
            let mut list = db.prepare(ACTIVE_IDS_SQLITE).unwrap();
            let keys = list
                .query_map(params!["s", &after, PROJECT_BATCH as i64], |r| {
                    r.get::<_, String>(0)
                })
                .unwrap()
                .collect::<Result<Vec<_>, _>>()
                .unwrap();
            let Some(last) = keys.last() else {
                break;
            };
            after = last.clone();
            let mut stmt = db
                .prepare(live_projects!("SELECT value FROM json_each($2)"))
                .unwrap();
            let rows = stmt
                .query_map(
                    params![
                        "s",
                        serde_json::to_string(&keys).unwrap(),
                        "root",
                        ABILITIES_FOLDER_SLUG
                    ],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                )
                .unwrap()
                .collect::<Result<Vec<ProjectEdge>, _>>()
                .unwrap();
            ids.extend(
                reachable_projects(&rows, "root")
                    .into_iter()
                    .map(str::to_owned),
            );
            let steps =
                stmt.get_status(StatementStatus::VmStep) + list.get_status(StatementStatus::VmStep);
            assert!(steps < 500_000, "{steps} steps in a single read");
        }
        ids
    };
    assert_eq!(scan().len(), 1025);
    // The internal seek must advance even when all immediate parents
    // are trashed. Count only the keys examined inside this snapshot.
    db.execute(
        "UPDATE folder_heads SET lifecycle_state='trashed' WHERE folder_id LIKE 'child%'",
        [],
    )
    .unwrap();
    let mut list = db.prepare(LIST_PROJECTS_ARCHIVED_SQLITE).unwrap();
    let mut after = String::new();
    let mut pages = 0;
    let mut visible = Vec::new();
    loop {
        let page = list
            .query_map(params!["s", &after, 0, 16], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, bool>(2)?))
            })
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        assert_eq!(page.len(), 1);
        pages += 1;
        let (id, eligible) = &page[0];
        assert!(*id > after);
        if *eligible {
            visible.push(id.clone());
            break;
        }
        after.clone_from(id);
    }
    assert_eq!(pages, 65);
    assert_eq!(visible, ["visible"]);
    db.execute(
        "UPDATE folder_heads SET lifecycle_state='active' WHERE folder_id LIKE 'child%'",
        [],
    )
    .unwrap();
    db.execute(
        "UPDATE folder_heads SET project_archived=1 WHERE folder_id LIKE 'project%'",
        [],
    )
    .unwrap();
    assert_eq!(scan(), ["visible"]);
    db.execute("UPDATE folder_heads SET project_archived=0", [])
        .unwrap();
    db.execute(
        "UPDATE folder_heads SET lifecycle_state='trashed' WHERE folder_id='p1'",
        [],
    )
    .unwrap();
    assert_eq!(scan(), ["visible"]);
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
    assert_eq!(scan(), ["visible"]);
    // The next three independent levels must not multiply the common prefix.
    db.execute_batch(
        "UPDATE folder_heads SET parent_folder_id='other'||(CAST(substr(folder_id,6) AS INTEGER)+5000),
             is_project=1,project_slug=slug,project_slug_fold=slug_fold,project_marked_seq=1
         WHERE folder_id LIKE 'other%' AND CAST(substr(folder_id,6) AS INTEGER)<=4097;
        UPDATE folder_heads SET parent_folder_id='other'||(CAST(substr(folder_id,6) AS INTEGER)+5000)
         WHERE folder_id LIKE 'other%' AND CAST(substr(folder_id,6) AS INTEGER) BETWEEN 5001 AND 9097;
        UPDATE folder_heads SET parent_folder_id='p250'
         WHERE folder_id LIKE 'other%' AND CAST(substr(folder_id,6) AS INTEGER) BETWEEN 10001 AND 14097;",
    ).unwrap();
    assert_eq!(scan(), ["visible"]);
    db.execute(
        "UPDATE folder_heads SET lifecycle_state='active' WHERE folder_id='p1'",
        [],
    )
    .unwrap();
    assert_eq!(scan().len(), 5122);
    // Thousands of independent branches can converge just below the
    // maximum depth. A single hidden ancestor still leaves one live key.
    db.execute_batch(
        "UPDATE folder_heads SET lifecycle_state='trashed' WHERE folder_id='p1';
         UPDATE folder_heads SET parent_folder_id='other'||(CAST(substr(folder_id,6) AS INTEGER)+8192),
             is_project=1,project_slug=slug,project_slug_fold=slug_fold,project_marked_seq=1
         WHERE folder_id LIKE 'other%' AND CAST(substr(folder_id,6) AS INTEGER)<=8192;
         UPDATE folder_heads SET parent_folder_id='other'||(CAST(substr(folder_id,6) AS INTEGER)+8192)
         WHERE folder_id LIKE 'other%' AND CAST(substr(folder_id,6) AS INTEGER) BETWEEN 8193 AND 16384;
         UPDATE folder_heads SET parent_folder_id='p242'
         WHERE folder_id LIKE 'other%' AND CAST(substr(folder_id,6) AS INTEGER) BETWEEN 16385 AND 24576;
         ANALYZE;",
    ).unwrap();
    assert_eq!(scan(), ["visible"]);
    for (label, sql, expected_index) in [
        (
            "archived-filtered",
            LIST_PROJECTS_ARCHIVED_SQLITE,
            "idx_folder_heads_active_projects_archived_id",
        ),
        (
            "all-visibility",
            LIST_PROJECTS_ALL_SQLITE,
            "idx_folder_heads_active_projects_id",
        ),
        (
            "nested-project-subtree",
            FOLDER_HAS_NESTED_PROJECT_SQLITE,
            "idx_folder_heads_parent_lifecycle",
        ),
    ] {
        let explain = format!("EXPLAIN QUERY PLAN {sql}");
        let mut stmt = db.prepare(&explain).unwrap();
        let lines: Vec<String> = if label == "archived-filtered" {
            stmt.query_map(params!["s", "", 0, 16], |r| r.get(3))
                .unwrap()
                .collect::<Result<_, _>>()
                .unwrap()
        } else if label == "nested-project-subtree" {
            stmt.query_map(params!["s", "f"], |r| r.get(3))
                .unwrap()
                .collect::<Result<_, _>>()
                .unwrap()
        } else {
            stmt.query_map(params!["s", "", 16], |r| r.get(3))
                .unwrap()
                .collect::<Result<_, _>>()
                .unwrap()
        };
        assert!(
            lines.iter().any(|line| line.contains(expected_index)),
            "{label}: expected {expected_index} in plan: {lines:#?}"
        );
    }
}

#[test]
fn cursor_scope_binds_after_position() {
    let valid_pos = ProjectPosition::Created(42);
    let base_scope = "base-scope-hash";
    let valid_cursor = serde_json::to_string(&Cursor {
        scope: cursor_scope(base_scope, &valid_pos).unwrap(),
        after: valid_pos.clone(),
    })
    .unwrap();
    let req = ControlPageRequest::new(10, Some(valid_cursor)).unwrap();
    assert_eq!(continuation(&req, base_scope).unwrap(), Some(valid_pos));

    // Tampering `after` while reusing the original cursor's `scope` digest MUST fail CursorStale.
    let tampered_cursor = serde_json::to_string(&Cursor {
        scope: cursor_scope(base_scope, &ProjectPosition::Created(42)).unwrap(),
        after: ProjectPosition::Created(99),
    })
    .unwrap();
    let tampered_req = ControlPageRequest::new(10, Some(tampered_cursor)).unwrap();
    assert!(matches!(
        continuation(&tampered_req, base_scope),
        Err(PortError::Domain(DomainError::ValidationFailed { diagnostic }))
            if diagnostic.reason == ValidationReason::CursorStale
    ));
}
