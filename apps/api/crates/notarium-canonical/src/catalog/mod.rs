//! Canonical-owned metadata consumed by the account and control services.
use crate::{
    CanonicalStore, SpaceRecord,
    codec::internal_not_committed,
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
pub(crate) use projects::project_info;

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
pub(crate) mod abilities;
#[cfg(feature = "test-support")]
pub use memory::MEMORY_UNDONE_SLOT_SQL;
mod commands;
pub(crate) mod egress;
pub(crate) mod memory;
mod projects;

// A single projection of an account's references can span multiple
// transactions. Do not mix two placements in the same Space.
async fn batch_space(
    tx: &mut BackendConn<'_>,
    id: &SpaceId,
    opened: Option<SpaceRecord>,
    notes: &[NoteId],
) -> Result<Option<SpaceRecord>, PortError> {
    let current = match load_space_record(tx, id).await {
        Ok(record) if record.space.lifecycle == SpaceLifecycle::Active => Some(record),
        Ok(_)
        | Err(PortError::Domain(DomainError::ResourceNotFound | DomainError::AccessDenied)) => None,
        Err(error) => return Err(error),
    };
    if let Some(first) = opened {
        let stale = || DomainError::validation(ValidationReason::CursorStale);
        let live = current.as_ref().ok_or_else(stale)?;
        live.scope.check(&first.scope)?;
        if first.space != live.space
            || first.last_seq > live.last_seq
            || live.last_seq.get() - first.last_seq.get() > 1024
        {
            return Err(stale().into());
        }
        // Unrelated note edits need not restart a long batch. Every
        // placement change has either a folder event or a note revision.
        if first.last_seq != live.last_seq {
            let changes: Vec<(String, String)> = db!(read tx, sqlx::query_as(
                "SELECT entity_type,entity_id FROM change_log WHERE space_id=$1 AND space_seq>$2 AND entity_type IN ('note','folder')"),
                fetch_all, id.as_str(), first.last_seq.get() as i64)?;
            for (kind, key) in changes {
                if kind == "folder" || notes.binary_search(&NoteId::parse(&key)?).is_ok() {
                    return Err(stale().into());
                }
            }
        }
    }
    Ok(current)
}

fn catalog_space(record: SpaceRecord) -> CatalogSpace {
    CatalogSpace {
        space: record.space,
        slug: record.slug,
        history: record.scope,
        last_seq: record.last_seq,
    }
}

pub(crate) async fn live_folder(
    tx: &mut BackendConn<'_>,
    auth: &EngineAuthContext,
    space: &SpaceRecord,
    reference: &FolderRef,
    cache: &mut crate::domain::common::FolderAncestryCache,
) -> Result<
    (
        crate::runtime::FolderHeadRow,
        crate::domain::common::FolderAncestryFacts,
    ),
    PortError,
> {
    if !auth.spaces().contains_key(&reference.space_id) || reference.space_id != space.space.id {
        return Err(DomainError::ResourceNotFound.into());
    }
    let row = load_folder_head_row(tx, &reference.space_id, &reference.folder_id).await?;
    cache.insert_preloaded_row(space.space.id.clone(), &row);
    let ancestry = cache
        .load_ancestry_tx(tx, &reference.space_id, &reference.folder_id, true)
        .await?;
    auth.can_view_folder(&space.space, ancestry.project.as_ref())?;
    Ok((row, ancestry))
}

async fn folder_metadata(
    tx: &mut BackendConn<'_>,
    auth: &EngineAuthContext,
    space: &SpaceRecord,
    reference: FolderRef,
) -> Result<(CatalogFolder, crate::runtime::FolderHeadRow), PortError> {
    let (row, mut ancestry) = live_folder(
        tx,
        auth,
        space,
        &reference,
        &mut crate::domain::common::FolderAncestryCache::default(),
    )
    .await?;
    let visible = auth.visible_ancestor_count(&reference.space_id, &ancestry.ancestors)?;
    ancestry.ancestors.truncate(visible);
    Ok((
        CatalogFolder {
            reference,
            space: space.space.clone(),
            lifecycle: row.lifecycle,
            ancestor_folders: ancestry.ancestors,
            project: ancestry.project,
            write_locked: ancestry.write_locked,
        },
        row,
    ))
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
    let (mut facts, _) = ancestry
        .build_resource_facts_tx(
            tx,
            &space.space,
            &row.parent_folder_id,
            row.doc_class,
            row.memory_slot.as_ref(),
            Some(reference.note_id.clone()),
            true,
        )
        .await?;
    auth.can_view_resource(&facts)?;
    let visible = if crate::domain::common::note_folders_visible(auth, &facts) {
        auth.visible_ancestor_count(&space.space.id, &facts.ancestor_folders)?
    } else {
        0
    };
    facts.ancestor_folders.truncate(visible);
    Ok((
        CatalogNote {
            reference,
            lifecycle: row.lifecycle,
            facts,
            fixed_memory: row.memory_slot.is_some(),
        },
        row.content_digest,
    ))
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
        Box::pin(egress::folder_disclosures(
            self,
            ctx,
            folders,
            notarium_core::document::MAX_BATCH_METADATA_BYTES,
        ))
    }
    fn existing_projects(
        &self,
        ctx: AccountContext,
        projects: Vec<FolderRef>,
    ) -> PortFuture<'_, Vec<FolderRef>> {
        Box::pin(projects::existing(self, ctx, projects))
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
        Box::pin(projects::lookup(
            self,
            ctx,
            projects::Address::Folder(reference),
        ))
    }
    fn root_project(&self, ctx: SpaceContext) -> PortFuture<'_, ProjectInfo> {
        Box::pin(projects::lookup(self, ctx, projects::Address::Root))
    }
    fn project_by_slug(&self, ctx: SpaceContext, slug: String) -> PortFuture<'_, ProjectInfo> {
        Box::pin(projects::lookup(self, ctx, projects::Address::Slug(slug)))
    }
    fn projects(
        &self,
        ctx: SpaceContext,
        visibility: ProjectVisibility,
        page: ControlPageRequest,
    ) -> PortFuture<'_, ControlPage<ProjectInfo>> {
        Box::pin(projects::list(self, ctx, visibility, page))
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
            if folders.len() > MAX_CATALOG_VISIBILITY_BATCH {
                return Err(DomainError::validation(ValidationReason::InvalidLimit).into());
            }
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
            let deadline =
                crate::domain::common::CommandDeadline::start(&ctx.budget, "visible_folders_batch");
            let auth = ctx.auth().clone();
            for (space_id, mut folder_ids) in by_space {
                folder_ids.sort();
                folder_ids.dedup();
                let mut opened = None;
                for chunk in folder_ids.chunks(200) {
                    #[cfg(feature = "test-support")]
                    if opened.is_some() {
                        crate::test_pause::pause().await;
                    }
                    let mut iter_budget = ctx.budget.clone();
                    iter_budget.remaining = deadline.remaining(&ctx.budget)?;
                    let space_id = space_id.clone();
                    let chunk = chunk.to_vec();
                    let auth = auth.clone();
                    let chunk_result = self
                        .with_read_tx_budget(Some(&iter_budget), move |tx| {
                            Box::pin(async move {
                                let Some(rec) = batch_space(tx, &space_id, opened, &[]).await?
                                else {
                                    return Ok(None);
                                };
                                let mut ancestry =
                                    crate::domain::common::FolderAncestryCache::default();
                                ancestry.preload_batch_tx(tx, &space_id, &chunk).await?;
                                let mut out = Vec::with_capacity(chunk.len());
                                for folder_id in chunk {
                                    if !ancestry
                                        .cached_row(&space_id, &folder_id)
                                        .is_some_and(|row| row.lifecycle == Lifecycle::Active)
                                    {
                                        continue;
                                    }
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
                                        .can_view_folder(&rec.space, loaded.project.as_ref())
                                        .is_ok()
                                    {
                                        out.push(FolderRef {
                                            space_id: space_id.clone(),
                                            folder_id,
                                        });
                                    }
                                }
                                Ok(Some((rec, out)))
                            })
                        })
                        .await?;
                    let Some((record, chunk_visible)) = chunk_result else {
                        break;
                    };
                    opened = Some(record);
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
                    let mut ancestry_cache = crate::domain::common::FolderAncestryCache::default();
                    ancestry_cache
                        .preload_batch_tx(
                            tx,
                            &reference.space_id,
                            std::slice::from_ref(&reference.folder_id),
                        )
                        .await?;
                    let row = ancestry_cache
                        .cached_row(&reference.space_id, &reference.folder_id)
                        .ok_or(DomainError::ResourceNotFound)?;
                    if row.lifecycle == Lifecycle::Purged {
                        return Err(DomainError::ResourceNotFound.into());
                    }
                    let ancestry = ancestry_cache
                        .load_ancestry_tx(tx, &reference.space_id, &reference.folder_id, false)
                        .await?;
                    if ancestry.folder_lifecycle != Lifecycle::Trashed {
                        return Err(DomainError::ResourceNotFound.into());
                    }
                    ctx.auth()
                        .can_view_folder(&rec.space, ancestry.project.as_ref())?;
                    let visible = ctx
                        .auth()
                        .visible_ancestor_count(&rec.space.id, &ancestry.ancestors)?;
                    // A trashed folder hides its entire subtree, even above a project pin.
                    let mut deepest_active = None;
                    for (index, id) in ancestry.ancestors.iter().enumerate().rev() {
                        let row = ancestry_cache
                            .cached_row(&reference.space_id, id)
                            .ok_or(DomainError::ResourceNotFound)?;
                        if row.lifecycle != Lifecycle::Active {
                            break;
                        }
                        deepest_active = Some(index);
                    }
                    let nearest_active_ancestor = deepest_active
                        .filter(|&index| index > 0 && index < visible)
                        .map(|index| ancestry.ancestors[index].clone());
                    let mut ancestors = ancestry.ancestors;
                    ancestors.truncate(visible);
                    Ok(TrashedFolderAncestry {
                        reference,
                        project: ancestry.project,
                        ancestors,
                        nearest_active_ancestor,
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
        check: FolderWriteCheck,
    ) -> PortFuture<'_, bool> {
        Box::pin(async move {
            let effect = ctx.canonical_effect().cloned();
            if let Some(effect) = &effect {
                effect.check()?;
            }
            let inner = std::sync::Arc::clone(&self.inner);
            let budget = ctx.budget.clone();
            let result = self
                .with_read_tx_budget(Some(&budget), move |tx| {
                    Box::pin(async move {
                        let space = load_space_record(tx, &ctx.scope().space_id).await?;
                        ctx.check_current(&space.scope)?;
                        inner.check_writer_epoch(&space.scope.space_id, space.active_epoch)?;
                        ctx.auth().authorize_space_write(&space.space)?;
                        let class = ctx.auth().folder_mutation_class(&space.space.id)?;
                        let anc = crate::domain::common::load_folder_ancestry_tx(
                            tx,
                            &space.space.id,
                            &folder,
                            matches!(check, FolderWriteCheck::Live(_)),
                        )
                        .await?;
                        if anc.folder_lifecycle == Lifecycle::Purged {
                            return Err(DomainError::ResourceNotFound.into());
                        }
                        ctx.auth()
                            .can_view_folder(&space.space, anc.project.as_ref())?;
                        if anc.project.as_ref() == Some(&folder) {
                            crate::domain::folders::authorize_project_space_write(
                                ctx.auth(),
                                &space.space,
                            )?;
                        }
                        let facts = anc.for_folder(&space.space, class);
                        ctx.auth().authorize_direct_write(&facts, &facts)?;
                        let current = anc
                            .ancestor_revisions
                            .into_iter()
                            .next()
                            .ok_or(DomainError::ResourceNotFound)?;
                        if let FolderWriteCheck::Live(expected) = check
                            && current != expected
                        {
                            return Err(DomainError::RevisionConflict {
                                current,
                                lineage: None,
                            }
                            .into());
                        }
                        let subtree = crate::domain::folders::authorize_folder_subtree_tx(
                            tx,
                            &space,
                            &folder,
                            ctx.auth(),
                            true,
                        )
                        .await?;
                        Ok(subtree.contains_project)
                    })
                })
                .await;
            if let Some(effect) = &effect {
                effect.check()?;
            }
            result
        })
    }
    fn preflight_folder_change(
        &self,
        ctx: SpaceContext,
        folder: FolderId,
        expected_revision: RevisionId,
        change: FolderChangePreflight,
    ) -> PortFuture<'_, FolderPreflightOutcome> {
        Box::pin(async move {
            let effect = ctx.canonical_effect().cloned();
            if let Some(effect) = &effect {
                effect.check()?;
            }
            let budget = ctx.budget.clone();
            let result = self
                .with_read_tx_budget(Some(&budget), move |tx| {
                    Box::pin(async move {
                        let space = load_space_record(tx, &ctx.scope().space_id).await?;
                        ctx.check_current(&space.scope)?;
                        crate::domain::folders::preflight_folder_change_tx(
                            tx,
                            &space,
                            ctx.auth(),
                            &folder,
                            expected_revision,
                            change,
                        )
                        .await
                    })
                })
                .await;
            if let Some(effect) = &effect {
                effect.check()?;
            }
            result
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
            if notes.len() > MAX_CATALOG_VISIBILITY_BATCH {
                return Err(DomainError::validation(ValidationReason::InvalidLimit).into());
            }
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
            let deadline =
                crate::domain::common::CommandDeadline::start(&ctx.budget, "visible_notes_batch");
            let auth = ctx.auth().clone();
            for (space_id, mut note_ids) in by_space {
                note_ids.sort();
                note_ids.dedup();
                // Each note may need an independent maximum-depth ancestry.
                // Keep one caller deadline across bounded read transactions.
                let mut opened = None;
                let note_ids = std::sync::Arc::new(note_ids);
                for chunk in note_ids.chunks(8) {
                    let watched = note_ids.clone();
                    #[cfg(feature = "test-support")]
                    if opened.is_some() {
                        crate::test_pause::pause().await;
                    }
                    let mut iter_budget = ctx.budget.clone();
                    iter_budget.remaining = deadline.remaining(&ctx.budget)?;
                    let space_id = space_id.clone();
                    let chunk = chunk.to_vec();
                    let auth = auth.clone();
                    let chunk_result = self
                        .with_read_tx_budget(Some(&iter_budget), move |tx| {
                            Box::pin(async move {
                                let Some(rec) =
                                    batch_space(tx, &space_id, opened, &watched).await?
                                else {
                                    return Ok(None);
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
                                    ancestry
                                        .preload_batch_tx(tx, &space_id, &parent_ids)
                                        .await?;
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
                                            head.memory_slot.as_ref(),
                                            Some(note_id.clone()),
                                            true,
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
                                Ok(Some((rec, out)))
                            })
                        })
                        .await?;
                    let Some((record, chunk_visible)) = chunk_result else {
                        break;
                    };
                    opened = Some(record);
                    visible.extend(chunk_visible);
                }
            }
            Ok(visible)
        })
    }
    fn locate_notes(&self, ctx: AccountContext, note: NoteId) -> PortFuture<'_, Vec<CatalogNote>> {
        Box::pin(async move {
            let spaces: Vec<String> = ctx
                .auth()
                .spaces()
                .keys()
                .map(|id| id.as_str().to_owned())
                .collect();
            if spaces.is_empty() {
                return Ok(Vec::new());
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
                    .map_err(|err| crate::runtime::pg_read_error("locate_notes", err))?;
                    let mut visible = Vec::new();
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
                            Ok(found) => visible.push(found),
                            Err(PortError::Domain(DomainError::ResourceNotFound)) => continue,
                            Err(err) => return Err(err),
                        }
                    }
                    Ok(visible)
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
    fn ability_summaries(
        &self,
        ctx: AccountContext,
        identities: Vec<AbilityIdentity>,
    ) -> PortFuture<'_, Vec<AbilitySummary>> {
        Box::pin(abilities::ability_summaries(self, ctx, identities))
    }
    fn locate_ability_summaries(
        &self,
        ctx: AccountContext,
        note: NoteId,
    ) -> PortFuture<'_, Vec<AbilitySummary>> {
        Box::pin(abilities::locate_ability_summaries(self, ctx, note))
    }
    fn pin_schedule_abilities_checked(
        &self,
        ctx: AccountContext,
        refs: Vec<AbilityRef>,
        muted: std::collections::BTreeSet<AbilityIdentity>,
    ) -> PortFuture<'_, notarium_core::ports::ScheduleAbilityPin> {
        Box::pin(abilities::pin_schedule_checked(self, ctx, refs, muted))
    }
    fn pin_ability_revision(
        &self,
        ctx: AccountContext,
        note: NoteRef,
        expected: RevisionId,
    ) -> PortFuture<'_, Box<dyn ScheduleAbilityLease>> {
        Box::pin(abilities::pin_ability_revision(self, ctx, note, expected))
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
    fn inspect_memory_target(
        &self,
        ctx: AccountContext,
        target: MemoryTarget,
        category: String,
    ) -> PortFuture<'_, MemoryTargetSnapshot> {
        Box::pin(async move { memory::inspect(self, &ctx, target, category).await })
    }
}
