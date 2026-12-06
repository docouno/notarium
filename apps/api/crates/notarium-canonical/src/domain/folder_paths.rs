use std::collections::BTreeSet;

use notarium_core::{
    DomainError,
    auth::{EngineAuthContext, SpaceLifecycle},
    classes::DocClass,
    error::{PortError, ValidationReason},
    ids::{ContentDigest, FolderId, NoteId, RevisionId, SpaceSeq},
    model::{FolderRef, Lifecycle, NoteRef, PathTarget},
    ports::{
        ChildFolders, CommandSeqRange, ConfirmedChatStep, EnsureFolderPath, FolderSnapshot,
        Mutation, PageLimit, SpaceContext,
    },
    receipt::MutationReceiptToken,
    value::Timestamp,
};

use crate::{
    CanonicalStore, SpaceRecord,
    changes::{EffectBodyV1, StoredAwaitReasonV1, build_effect_payload_draft},
    codec::{
        FolderRevisionMetadata, RevisionMetadataEnvelope, RevisionMetadataPayload,
        doc_class_from_db, encode_timestamp_parts, internal_not_committed, lifecycle_from_db,
        new_prefixed_hex_id, new_revision_id, normalize_slug_key, now_utc_timestamp, ordered_id_16,
    },
    runtime::{
        FolderHeadRow, insert_revision_row, load_folder_head_row, load_space_record,
        read_immutable_revision_tx,
    },
    sql_exec::BackendConn,
    writer::{
        BatchEventDraft, ItemCommitArtifacts, PreparedWriteIntent,
        replay::{ReplayPolicy, ReplayResource},
    },
};

use super::{
    common::{
        CommandDeadline, FolderAncestryCache, MAX_FOLDER_DEPTH, StoredCommittedFolderRefV1,
        derive_command_identity_spec, extract_agent_run_from_auth, load_current_space_schema_tx,
        load_note_head_row_tx, require_empty_preconditions,
    },
    folders::{folder_mutation_class, is_note_live_readable_tx, resolve_folder_component_tx},
};

fn components(path: &str) -> Result<Vec<(String, String)>, PortError> {
    if path.is_empty() {
        return Ok(Vec::new());
    }
    path.split('/')
        .enumerate()
        .map(|(index, slug)| {
            if index >= MAX_FOLDER_DEPTH {
                return Err(DomainError::validation(ValidationReason::InvalidPathComponent).into());
            }
            Ok((slug.to_owned(), normalize_slug_key(slug)?))
        })
        .collect()
}

fn if_visible<T>(result: Result<T, PortError>) -> Result<Option<T>, PortError> {
    match result {
        Ok(value) => Ok(Some(value)),
        Err(PortError::Domain(DomainError::ResourceNotFound)) => Ok(None),
        Err(error) => Err(error),
    }
}

pub(super) async fn resolve(
    store: &CanonicalStore,
    ctx: SpaceContext,
    base: Option<FolderId>,
    path: String,
) -> Result<Option<FolderSnapshot>, PortError> {
    resolve_with_components(store, &ctx, base, components(&path)?, true).await
}

async fn resolve_with_components(
    store: &CanonicalStore,
    ctx: &SpaceContext,
    base: Option<FolderId>,
    components: Vec<(String, String)>,
    aliases: bool,
) -> Result<Option<FolderSnapshot>, PortError> {
    let scope = ctx.scope().clone();
    let auth = ctx.auth().clone();
    let confirmed = ctx.confirmed_chat_step().cloned();
    let (resolved, pending_taint) = store
        .with_read_tx_budget(Some(&ctx.budget), |tx| {
            Box::pin(async move {
                let space = load_space_record(tx, &scope.space_id).await?;
                space.scope.check(&scope)?;
                if let Some(step) = &confirmed {
                    crate::chats::verify_confirmed_chat_step_tx(
                        tx,
                        &auth,
                        &scope,
                        step,
                        "ensure_folder_path",
                        false,
                    )
                    .await?;
                }
                let mut folders = FolderAncestryCache::default();
                let base = base.unwrap_or_else(|| space.root_folder_id.clone());
                let ancestry = if_visible(
                    folders
                        .load_ancestry_tx(tx, &scope.space_id, &base, true)
                        .await,
                )?;
                let Some(ancestry) = ancestry else {
                    return Ok((None, notarium_core::auth::PendingTaint::CLEAN));
                };
                let Ok(base_taint) =
                    auth.check_folder_read(&space.space, &base, &ancestry.ancestors)
                else {
                    return Ok((None, notarium_core::auth::PendingTaint::CLEAN));
                };
                let mut taint = notarium_core::auth::TaintScope::new(&auth);
                taint.stage(base_taint);
                let mut parent = base.clone();
                let mut idx = 0usize;
                while idx < components.len() {
                    if components.len() - idx > 1 {
                        let tail: Vec<&str> = components[idx..]
                            .iter()
                            .map(|(_, folded)| folded.as_str())
                            .collect();
                        let matched = resolve_active_prefix_tx(
                            tx,
                            &space.scope.space_id,
                            &parent,
                            &tail,
                            &mut folders,
                        )
                        .await?;
                        for fid in &matched {
                            let Some(step_anc) = super::common::optional_read(
                                folders
                                    .load_ancestry_tx(tx, &space.scope.space_id, fid, true)
                                    .await,
                            )?
                            else {
                                return Ok((None, taint.into_pending()));
                            };
                            if auth
                                .can_view_folder(&space.space, fid, &step_anc.ancestors)
                                .is_err()
                            {
                                return Ok((None, taint.into_pending()));
                            }
                            parent = fid.clone();
                        }
                        idx += matched.len();
                        if idx == components.len() {
                            break;
                        }
                        if !aliases {
                            return Ok((None, taint.into_pending()));
                        }
                    }
                    let Some((found, step_taint)) = resolve_folder_component_tx(
                        tx,
                        &space,
                        &auth,
                        &parent,
                        &components[idx].1,
                        aliases,
                        &mut folders,
                    )
                    .await?
                    else {
                        return Ok((None, taint.into_pending()));
                    };
                    taint.stage(step_taint);
                    parent = found.folder_id;
                    idx += 1;
                }
                let result = if_visible(
                    snapshot(tx, &space, &auth, &mut folders, &parent, Some(&base), true).await,
                )?;
                let out = result.map(|(snap, snap_taint)| {
                    taint.stage(snap_taint);
                    snap
                });
                Ok((out, taint.into_pending()))
            })
        })
        .await?;
    pending_taint.commit(ctx.auth());
    Ok(resolved)
}

pub(super) async fn list_children(
    store: &CanonicalStore,
    ctx: SpaceContext,
    base: Option<FolderId>,
    after: Option<FolderId>,
    at_seq: Option<SpaceSeq>,
    limit: PageLimit,
) -> Result<ChildFolders, PortError> {
    let scope = ctx.scope().clone();
    let auth = ctx.auth().clone();
    let (children, pending_taint) = store
        .with_read_tx_budget(Some(&ctx.budget), |tx| {
            Box::pin(async move {
                let space = load_space_record(tx, &scope.space_id).await?;
                space.scope.check(&scope)?;
                let base = base.unwrap_or_else(|| space.root_folder_id.clone());
                let mut folders = FolderAncestryCache::default();
                let mut taint = notarium_core::auth::TaintScope::new(&auth);
                let ancestry = folders.load_ancestry_tx(tx, &scope.space_id, &base, true).await?;
                taint.stage(auth.check_folder_read(&space.space, &base, &ancestry.ancestors)?);

                let cut_seq = if let Some(cut) = at_seq {
                    if space.last_seq < cut {
                        return Err(DomainError::validation(ValidationReason::CursorStale).into());
                    }
                    if space.last_seq > cut {
                        // Every ancestor (including `base`) is already cached with its
                        // `updated_seq` from `load_ancestry_tx` above; verify them in
                        // memory in 0 SQL so the DB check stays a pure indexed range seek
                        // on `idx_folder_heads_parent_updated` + `idx_folder_aliases_parent_seq`.
                        if folders.any_updated_after(&scope.space_id, &ancestry.ancestors, cut) {
                            return Err(
                                DomainError::validation(ValidationReason::CursorStale).into(),
                            );
                        }
                        let cut_i64 = i64::try_from(cut.get())
                            .map_err(|_| DomainError::validation(ValidationReason::InvalidLimit))?;
                        let changed: Option<i32> = match tx {
                            BackendConn::Sqlite(conn) => {
                                sqlx::query_scalar(
                                    "SELECT 1 FROM folder_heads \
                                     WHERE space_id=$1 AND parent_folder_id=$2 AND updated_seq>$3 \
                                     UNION ALL \
                                     SELECT 1 FROM folder_aliases \
                                     WHERE space_id=$1 AND old_parent_folder_id=$2 AND created_seq>$3 \
                                     LIMIT 1",
                                )
                                .bind(scope.space_id.as_str())
                                .bind(base.as_str())
                                .bind(cut_i64)
                                .fetch_optional(&mut **conn)
                                .await
                            }
                            BackendConn::Postgres(conn) => {
                                sqlx::query_scalar(
                                    "SELECT 1 FROM folder_heads \
                                     WHERE space_id=$1 AND parent_folder_id=$2 AND updated_seq>$3 \
                                     UNION ALL \
                                     SELECT 1 FROM folder_aliases \
                                     WHERE space_id=$1 AND old_parent_folder_id=$2 AND created_seq>$3 \
                                     LIMIT 1",
                                )
                                .bind(scope.space_id.as_str())
                                .bind(base.as_str())
                                .bind(cut_i64)
                                .fetch_optional(&mut **conn)
                                .await
                            }
                        }
                        .map_err(|err| crate::runtime::pg_read_error("list_child_folders_cut", err))?;
                        if changed.is_some() {
                            return Err(DomainError::validation(ValidationReason::CursorStale).into());
                        }
                    }
                    cut
                } else {
                    space.last_seq
                };

                let sql_sqlite = "SELECT folder_id, parent_folder_id, CAST(is_root AS INTEGER), slug,
                        slug_fold, display_name, CAST(is_project AS INTEGER), project_slug,
                        project_slug_fold, description, cover_note_id, write_lock_json,
                        lifecycle_state, head_rev_id
                    FROM folder_heads
                    WHERE space_id=$1 AND parent_folder_id=$2 AND folder_id>$3 AND lifecycle_state='active'
                    ORDER BY folder_id LIMIT $4";
                let sql_pg = "SELECT folder_id, parent_folder_id, CAST(is_root AS INTEGER), slug,
                        slug_fold, display_name, CAST(is_project AS INTEGER), project_slug,
                        project_slug_fold, description, cover_note_id, write_lock_json,
                        lifecycle_state, head_rev_id
                    FROM folder_heads
                    WHERE space_id=$1 AND parent_folder_id=$2 AND folder_id COLLATE \"C\" > $3 AND lifecycle_state='active'
                    ORDER BY folder_id COLLATE \"C\" LIMIT $4";
                let after = after.as_ref().map_or("", FolderId::as_str);
                let size = usize::from(limit.get());
                #[allow(clippy::type_complexity)]
                let raw: Vec<(
                    String,
                    Option<String>,
                    i32,
                    String,
                    String,
                    String,
                    i32,
                    Option<String>,
                    Option<String>,
                    Option<String>,
                    Option<String>,
                    Option<String>,
                    String,
                    String,
                )> = match tx {
                    BackendConn::Sqlite(conn) => sqlx::query_as(sql_sqlite)
                        .bind(scope.space_id.as_str()).bind(base.as_str()).bind(after)
                        .bind(i64::from(limit.get()) + 1).fetch_all(&mut **conn).await,
                    BackendConn::Postgres(conn) => sqlx::query_as(sql_pg)
                        .bind(scope.space_id.as_str()).bind(base.as_str()).bind(after)
                        .bind(i64::from(limit.get()) + 1).fetch_all(&mut **conn).await,
                }.map_err(|err| crate::runtime::pg_read_error("list_child_folders", err))?;

                let has_more = raw.len() > size;
                let mut rows = Vec::with_capacity(raw.len().min(size));
                let mut cover_ids = Vec::new();
                for (
                    folder_raw,
                    parent_raw,
                    is_root_raw,
                    slug,
                    slug_fold,
                    display_name,
                    is_proj_raw,
                    project_slug,
                    project_slug_fold,
                    description,
                    cover_raw,
                    write_lock_json,
                    lc_raw,
                    head_rev_raw,
                ) in raw.into_iter().take(size)
                {
                    let folder_id = FolderId::parse(&folder_raw)?;
                    let parent_folder_id = match parent_raw {
                        Some(s) => Some(FolderId::parse(&s).map_err(|_| {
                            internal_not_committed(
                                "corrupt_parent_folder",
                                "invalid parent_folder_id",
                            )
                        })?),
                        None => None,
                    };
                    let cover_note_id = match cover_raw {
                        Some(s) => {
                            let id = NoteId::parse(&s).map_err(|_| {
                                internal_not_committed(
                                    "corrupt_cover_note",
                                    "invalid cover_note_id",
                                )
                            })?;
                            cover_ids.push(id.clone());
                            Some(id)
                        }
                        None => None,
                    };
                    let head_rev_id = RevisionId::parse(&head_rev_raw).map_err(|_| {
                        internal_not_committed("corrupt_folder_rev", "invalid head_rev_id")
                    })?;
                    let lifecycle = lifecycle_from_db(&lc_raw)?;
                    let row = FolderHeadRow {
                        folder_id,
                        parent_folder_id,
                        is_root: is_root_raw != 0,
                        slug,
                        slug_fold,
                        display_name,
                        is_project: is_proj_raw != 0,
                        project_slug,
                        project_slug_fold,
                        description,
                        cover_note_id,
                        write_locked: write_lock_json.is_some(),
                        lifecycle,
                        head_rev_id,
                        updated_seq: None,
                    };
                    folders.insert_preloaded_row(scope.space_id.clone(), row.clone());
                    rows.push(row);
                }

                let mut resolved_children = Vec::with_capacity(rows.len());
                for row in rows {
                    let child_ancestry = folders
                        .load_ancestry_tx(tx, &scope.space_id, &row.folder_id, true)
                        .await?;
                    if !child_ancestry.ancestors.contains(&base) {
                        return Err(DomainError::ResourceNotFound.into());
                    }
                    taint.stage(auth.check_folder_read(
                        &space.space,
                        &row.folder_id,
                        &child_ancestry.ancestors,
                    )?);
                    resolved_children.push((row, child_ancestry));
                }

                let readable_covers = batch_readable_cover_notes_tx(
                    tx,
                    &space.space,
                    &auth,
                    &mut folders,
                    &cover_ids,
                    &mut taint,
                )
                .await?;

                let mut items = Vec::with_capacity(resolved_children.len());
                for (row, child_ancestry) in resolved_children {
                    let cover_note = row
                        .cover_note_id
                        .filter(|note| readable_covers.contains(note));
                    items.push(FolderSnapshot {
                        reference: FolderRef {
                            space_id: space.scope.space_id.clone(),
                            folder_id: row.folder_id,
                        },
                        history: space.scope.clone(),
                        revision: row.head_rev_id,
                        path: child_ancestry.folder_path,
                        ancestor_folders: child_ancestry.ancestors,
                        ancestor_revisions: child_ancestry.ancestor_revisions,
                        name: row.display_name,
                        parent: row.parent_folder_id,
                        project: child_ancestry.project,
                        cover_note,
                    });
                }
                let next = if has_more {
                    items.last().map(|last| last.reference.folder_id.clone())
                } else {
                    None
                };
                Ok((ChildFolders { items, next, cut_seq }, taint.into_pending()))
            })
        })
        .await?;
    pending_taint.commit(ctx.auth());
    Ok(children)
}

async fn batch_readable_cover_notes_tx(
    tx: &mut BackendConn<'_>,
    space: &notarium_core::auth::Space,
    auth: &EngineAuthContext,
    folders: &mut FolderAncestryCache,
    cover_ids: &[NoteId],
    taint: &mut notarium_core::auth::TaintScope<'_>,
) -> Result<BTreeSet<NoteId>, PortError> {
    if cover_ids.is_empty() {
        return Ok(BTreeSet::new());
    }
    let unique: Vec<String> = cover_ids
        .iter()
        .map(|id| id.as_str().to_owned())
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    let rows: Vec<(String, String, String)> = match tx {
        BackendConn::Sqlite(conn) => {
            let mut qb = sqlx::QueryBuilder::new(
                "SELECT n.note_id, n.parent_folder_id, n.doc_class
                 FROM note_heads n
                 WHERE n.space_id = ",
            );
            qb.push_bind(space.id.as_str());
            qb.push(" AND n.lifecycle_state = 'active' AND n.note_id IN (");
            let mut sep = qb.separated(", ");
            for id in &unique {
                sep.push_bind(id.as_str());
            }
            qb.push(
                ") AND NOT EXISTS (
                    SELECT 1 FROM revision_purge_fences f
                    WHERE f.space_id = n.space_id AND f.note_id = n.note_id
                )",
            );
            qb.build_query_as::<(String, String, String)>()
                .fetch_all(&mut **conn)
                .await
        }
        BackendConn::Postgres(conn) => {
            const PG_SQL: &str = "SELECT n.note_id, n.parent_folder_id, n.doc_class
                FROM note_heads n
                WHERE n.space_id = $1 AND n.lifecycle_state = 'active' AND n.note_id = ANY($2)
                  AND NOT EXISTS (
                      SELECT 1 FROM revision_purge_fences f
                      WHERE f.space_id = n.space_id AND f.note_id = n.note_id
                  )";
            sqlx::query_as(PG_SQL)
                .bind(space.id.as_str())
                .bind(&unique)
                .fetch_all(&mut **conn)
                .await
        }
    }
    .map_err(|err| crate::runtime::pg_read_error("list_child_folders_covers", err))?;

    let mut parsed = Vec::with_capacity(rows.len());
    let mut parent_ids = Vec::with_capacity(rows.len());
    for (note_raw, parent_raw, class_raw) in rows {
        let note_id = NoteId::parse(&note_raw)
            .map_err(|_| internal_not_committed("corrupt_cover_note", "invalid cover note_id"))?;
        let parent_folder_id = FolderId::parse(&parent_raw).map_err(|_| {
            internal_not_committed("corrupt_cover_parent", "invalid cover parent_folder_id")
        })?;
        let doc_class = doc_class_from_db(&class_raw)?;
        parent_ids.push(parent_folder_id.clone());
        parsed.push((note_id, parent_folder_id, doc_class));
    }
    folders.preload_batch_tx(tx, &space.id, &parent_ids).await?;

    let mut readable = BTreeSet::new();
    for (note_id, parent_folder_id, doc_class) in parsed {
        let Some((facts, _)) = super::common::optional_read(
            folders
                .build_resource_facts_tx(
                    tx,
                    space,
                    &parent_folder_id,
                    doc_class,
                    Some(note_id.clone()),
                    true,
                )
                .await,
        )?
        else {
            continue;
        };
        if let Ok(cover_taint) = auth.check_read(&facts) {
            taint.stage(cover_taint);
            readable.insert(note_id);
        }
    }
    Ok(readable)
}

/// Resolve the longest matching active folder chain starting at `base` along
/// `folded_slugs` in 1 recursive CTE, populating `folders` with every matched
/// `FolderHeadRow` so subsequent readability and ancestry checks hit memory.
async fn resolve_active_prefix_tx(
    tx: &mut BackendConn<'_>,
    space_id: &notarium_core::ids::SpaceId,
    base: &FolderId,
    folded_slugs: &[&str],
    folders: &mut FolderAncestryCache,
) -> Result<Vec<FolderId>, PortError> {
    if folded_slugs.is_empty() {
        return Ok(Vec::new());
    }
    #[allow(clippy::type_complexity)]
    type PrefixRow = (
        i64,
        String,
        Option<String>,
        i32,
        String,
        String,
        String,
        i32,
        Option<String>,
        Option<String>,
        Option<String>,
        Option<String>,
        Option<String>,
        String,
        String,
        i64,
    );
    let slug_count = folded_slugs.len() as i64;
    let raw: Vec<PrefixRow> = match tx {
        BackendConn::Sqlite(conn) => {
            let slugs_json = serde_json::to_string(folded_slugs)
                .map_err(|_| DomainError::validation(ValidationReason::InvalidState))?;
            sqlx::query_as(
                "WITH RECURSIVE walk(
                     idx, folder_id, parent_folder_id, is_root, slug, slug_fold, display_name,
                     is_project, project_slug, project_slug_fold, description, cover_note_id,
                     write_lock_json, lifecycle_state, head_rev_id, updated_seq
                 ) AS (
                     SELECT 0, f.folder_id, f.parent_folder_id, CAST(f.is_root AS INTEGER),
                            f.slug, f.slug_fold, f.display_name, CAST(f.is_project AS INTEGER),
                            f.project_slug, f.project_slug_fold, f.description, f.cover_note_id,
                            f.write_lock_json, f.lifecycle_state, f.head_rev_id, f.updated_seq
                     FROM folder_heads f
                     WHERE f.space_id = ?1
                       AND f.parent_folder_id = ?2
                       AND f.slug_fold = json_extract(?3, '$[0]')
                       AND f.lifecycle_state = 'active'
                       AND f.is_root = 0
                     UNION ALL
                     SELECT w.idx + 1, f.folder_id, f.parent_folder_id, CAST(f.is_root AS INTEGER),
                            f.slug, f.slug_fold, f.display_name, CAST(f.is_project AS INTEGER),
                            f.project_slug, f.project_slug_fold, f.description, f.cover_note_id,
                            f.write_lock_json, f.lifecycle_state, f.head_rev_id, f.updated_seq
                     FROM walk w
                     CROSS JOIN folder_heads f
                     WHERE w.idx + 1 < ?4
                       AND f.space_id = ?1
                       AND f.parent_folder_id = w.folder_id
                       AND f.slug_fold = json_extract(?3, '$[' || (w.idx + 1) || ']')
                       AND f.lifecycle_state = 'active'
                       AND f.is_root = 0
                 )
                 SELECT idx, folder_id, parent_folder_id, is_root, slug, slug_fold, display_name,
                        is_project, project_slug, project_slug_fold, description, cover_note_id,
                        write_lock_json, lifecycle_state, head_rev_id, updated_seq
                 FROM walk
                 ORDER BY idx ASC",
            )
            .bind(space_id.as_str())
            .bind(base.as_str())
            .bind(&slugs_json)
            .bind(slug_count)
            .fetch_all(&mut **conn)
            .await
            .map_err(|err| {
                internal_not_committed("sqlite_resolve_active_prefix", err.to_string())
            })?
        }
        BackendConn::Postgres(conn) => sqlx::query_as(
            "WITH RECURSIVE walk(
                 idx, folder_id, parent_folder_id, is_root, slug, slug_fold, display_name,
                 is_project, project_slug, project_slug_fold, description, cover_note_id,
                 write_lock_json, lifecycle_state, head_rev_id, updated_seq
             ) AS (
                 SELECT 0::BIGINT, f.folder_id, f.parent_folder_id, CAST(f.is_root AS INTEGER),
                        f.slug, f.slug_fold, f.display_name, CAST(f.is_project AS INTEGER),
                        f.project_slug, f.project_slug_fold, f.description, f.cover_note_id,
                        f.write_lock_json, f.lifecycle_state, f.head_rev_id, f.updated_seq
                 FROM folder_heads f
                 WHERE f.space_id = $1
                   AND f.parent_folder_id = $2
                   AND f.slug_fold = ($3::text[])[1]
                   AND f.lifecycle_state = 'active'
                   AND f.is_root = 0
                 UNION ALL
                 SELECT w.idx + 1, f.folder_id, f.parent_folder_id, CAST(f.is_root AS INTEGER),
                        f.slug, f.slug_fold, f.display_name, CAST(f.is_project AS INTEGER),
                        f.project_slug, f.project_slug_fold, f.description, f.cover_note_id,
                        f.write_lock_json, f.lifecycle_state, f.head_rev_id, f.updated_seq
                 FROM walk w
                 JOIN folder_heads f
                   ON f.space_id = $1
                  AND f.parent_folder_id = w.folder_id
                  AND f.slug_fold = ($3::text[])[w.idx + 2]
                  AND f.lifecycle_state = 'active'
                  AND f.is_root = 0
                 WHERE w.idx + 1 < $4
             )
             SELECT idx, folder_id, parent_folder_id, is_root, slug, slug_fold, display_name,
                    is_project, project_slug, project_slug_fold, description, cover_note_id,
                    write_lock_json, lifecycle_state, head_rev_id, updated_seq
             FROM walk
             ORDER BY idx ASC",
        )
        .bind(space_id.as_str())
        .bind(base.as_str())
        .bind(folded_slugs)
        .bind(slug_count)
        .fetch_all(&mut **conn)
        .await
        .map_err(|err| crate::runtime::pg_read_error("pg_resolve_active_prefix", err))?,
    };
    let mut out = Vec::with_capacity(raw.len());
    for (
        expected_idx,
        (
            step_idx,
            fid_raw,
            parent_raw,
            is_root_raw,
            slug,
            slug_fold,
            display_name,
            is_project_raw,
            project_slug,
            project_slug_fold,
            description,
            cover_raw,
            write_lock_json,
            lc_raw,
            head_rev_raw,
            updated_seq_raw,
        ),
    ) in raw.into_iter().enumerate()
    {
        if step_idx != expected_idx as i64 {
            break;
        }
        let folder_id = FolderId::parse(&fid_raw)
            .map_err(|_| internal_not_committed("corrupt_folder_id", "invalid prefix folder_id"))?;
        let parent_folder_id = parent_raw
            .as_deref()
            .map(FolderId::parse)
            .transpose()
            .map_err(|_| {
                internal_not_committed("corrupt_parent_folder_id", "invalid prefix parent")
            })?;
        let cover_note_id = cover_raw
            .as_deref()
            .map(NoteId::parse)
            .transpose()
            .map_err(|_| {
                internal_not_committed("corrupt_cover_note_id", "invalid prefix cover_note_id")
            })?;
        let head_rev_id = RevisionId::parse(&head_rev_raw)
            .map_err(|_| internal_not_committed("corrupt_folder_rev_id", "invalid prefix rev"))?;
        let lifecycle = lifecycle_from_db(&lc_raw)?;
        let updated_seq = Some(crate::codec::i64_to_space_seq(updated_seq_raw)?);
        let row = FolderHeadRow {
            folder_id: folder_id.clone(),
            parent_folder_id,
            is_root: is_root_raw != 0,
            slug,
            slug_fold,
            display_name,
            is_project: is_project_raw != 0,
            project_slug,
            project_slug_fold,
            description,
            cover_note_id,
            write_locked: write_lock_json.is_some(),
            lifecycle,
            head_rev_id,
            updated_seq,
        };
        folders.insert_preloaded_row(space_id.clone(), row);
        out.push(folder_id);
    }
    Ok(out)
}

async fn snapshot(
    tx: &mut BackendConn<'_>,
    space: &SpaceRecord,
    auth: &EngineAuthContext,
    folders: &mut FolderAncestryCache,
    id: &FolderId,
    base: Option<&FolderId>,
    require_all_active: bool,
) -> Result<(FolderSnapshot, notarium_core::auth::PendingTaint), PortError> {
    let ancestry = folders
        .load_ancestry_tx(tx, &space.scope.space_id, id, require_all_active)
        .await?;
    if !require_all_active && ancestry.folder_lifecycle == Lifecycle::Purged {
        return Err(DomainError::ResourceNotFound.into());
    }
    if base.is_some_and(|base| !ancestry.ancestors.contains(base)) {
        return Err(DomainError::ResourceNotFound.into());
    }
    let mut folder_taint = auth.check_folder_read(&space.space, id, &ancestry.ancestors)?;
    let row = match load_folder_head_row(tx, &space.scope.space_id, id).await {
        Ok(row) => row,
        Err(err) => {
            folder_taint.discard();
            return Err(err);
        }
    };
    let cover_note = match row.cover_note_id {
        Some(note) => match is_note_live_readable_tx(tx, &space.space, auth, &note).await {
            Ok(Some(cover_taint)) => {
                folder_taint.merge(cover_taint);
                Some(note)
            }
            Ok(None) => None,
            Err(err) => {
                folder_taint.discard();
                return Err(err);
            }
        },
        _ => None,
    };
    Ok((
        FolderSnapshot {
            reference: FolderRef {
                space_id: space.scope.space_id.clone(),
                folder_id: row.folder_id,
            },
            history: space.scope.clone(),
            revision: row.head_rev_id,
            path: ancestry.folder_path,
            ancestor_folders: ancestry.ancestors,
            ancestor_revisions: ancestry.ancestor_revisions,
            name: row.display_name,
            parent: row.parent_folder_id,
            project: ancestry.project,
            cover_note,
        },
        folder_taint,
    ))
}

pub(super) async fn resolve_note(
    store: &CanonicalStore,
    ctx: SpaceContext,
    parent: Option<FolderId>,
    target: String,
) -> Result<Option<NoteRef>, PortError> {
    let scope = ctx.scope().clone();
    let auth = ctx.auth().clone();
    let found = store
        .with_read_tx_budget(Some(&ctx.budget), |tx| {
            Box::pin(async move {
                let space = load_space_record(tx, &scope.space_id).await?;
                space.scope.check(&scope)?;
                if space.space.lifecycle != SpaceLifecycle::Active {
                    return Err(DomainError::ResourceNotFound.into());
                }
                // Mirror projection wikilink classification:
                // - v1 `NoteId` (`note_...`): stable ID lookup only.
                // - legacy `NoteId` (raw 32-hex): try ID lookup first, then alias/slug fallback.
                // - other authored targets (including `.md`-suffixed legacy-ID-shaped names):
                //   normalize leaf (stripping `.md` when no `/` is present) and resolve strictly
                //   by alias/slug/title, never by `NoteId`.
                if let Ok(note_id) = NoteId::parse_v1(&target) {
                    let Some(read_taint) = super::folders::is_note_live_readable_filtered_tx(
                        tx,
                        &space.space,
                        &auth,
                        &note_id,
                        true,
                    )
                    .await?
                    else {
                        return Ok(None);
                    };
                    Ok(Some((
                        NoteRef {
                            space_id: scope.space_id,
                            note_id,
                        },
                        read_taint,
                    )))
                } else if let Ok(note_id) = NoteId::parse(&target) {
                    if let Some(read_taint) = super::folders::is_note_live_readable_filtered_tx(
                        tx,
                        &space.space,
                        &auth,
                        &note_id,
                        true,
                    )
                    .await?
                    {
                        return Ok(Some((
                            NoteRef {
                                space_id: scope.space_id,
                                note_id,
                            },
                            read_taint,
                        )));
                    }
                    super::folders::resolve_note_alias_tx(tx, &space, &auth, parent, &target, true)
                        .await
                } else {
                    let lookup = if target.contains('/') {
                        target
                    } else {
                        match notarium_syntax::extract::normalize_wikilink_leaf(&target) {
                            Some(normalized) => normalized,
                            None => return Ok(None),
                        }
                    };
                    super::folders::resolve_note_alias_tx(tx, &space, &auth, parent, &lookup, true)
                        .await
                }
            })
        })
        .await?;
    Ok(found.map(|(note_ref, taint)| {
        taint.commit(ctx.auth());
        note_ref
    }))
}

pub(super) async fn space_schema_snapshot(
    store: &CanonicalStore,
    ctx: SpaceContext,
    revision: Option<RevisionId>,
) -> Result<notarium_core::ports::SpaceSchemaSnapshot, PortError> {
    let scope = ctx.scope().clone();
    let auth = ctx.auth().clone();
    let (schema, pending_taint) = store
        .with_read_tx_budget(Some(&ctx.budget), |tx| {
            Box::pin(async move {
                let space = load_space_record(tx, &scope.space_id).await?;
                space.scope.check(&scope)?;
                let grant = auth
                    .spaces()
                    .get(&scope.space_id)
                    .ok_or(DomainError::ResourceNotFound)?;
                let base = grant.project_root.as_ref().unwrap_or(&space.root_folder_id);
                let require_all_active = revision.is_none();
                let facts = FolderAncestryCache::default()
                    .load_ancestry_tx(tx, &scope.space_id, base, require_all_active)
                    .await?;
                if !require_all_active && facts.folder_lifecycle == Lifecycle::Purged {
                    return Err(DomainError::ResourceNotFound.into());
                }
                let mut taint = notarium_core::auth::TaintScope::new(&auth);
                taint.stage(auth.check_folder_read(&space.space, base, &facts.ancestors)?);
                let loaded = match revision {
                    Some(rev) => {
                        super::common::load_space_schema_revision_tx(tx, &scope.space_id, &rev)
                            .await?
                            .ok_or(DomainError::ResourceNotFound)?
                    }
                    None => match load_current_space_schema_tx(tx, &scope.space_id).await? {
                        Some(schema) => schema,
                        None => {
                            return Ok((
                                notarium_core::ports::SpaceSchemaSnapshot::default(),
                                taint.into_pending(),
                            ));
                        }
                    },
                };
                Ok((
                    notarium_core::ports::SpaceSchemaSnapshot {
                        revision: Some(loaded.schema_revision),
                        fields: loaded.fields,
                    },
                    taint.into_pending(),
                ))
            })
        })
        .await?;
    pending_taint.commit(ctx.auth());
    Ok(schema)
}

pub(super) async fn ensure(
    store: &CanonicalStore,
    mut ctx: SpaceContext,
    request: Mutation<EnsureFolderPath>,
) -> Result<notarium_core::ports::EnsuredFolder, PortError> {
    super::common::validate_confirmable_mutation_identity(&ctx, &request.identity)?;
    require_empty_preconditions(&request.preconditions)?;
    let parts = components(&request.input.path)?;
    let budget = ctx.budget.clone();
    let deadline = CommandDeadline::start(&budget, "ensure_folder_path");
    let space = deadline
        .prepare(&budget, || {
            store.read_space_fast_or_pool(&ctx.scope().space_id, Some(&budget))
        })
        .await?;
    space.scope.check(ctx.scope())?;
    let base = request
        .input
        .base
        .unwrap_or_else(|| space.root_folder_id.clone());
    let confirmed = ctx.confirmed_chat_step().cloned();
    if let Some(step) = &confirmed {
        let approved = step.destination().ok_or_else(invalid_destination)?;
        if approved.anchor.folder_id != base
            || approved.missing_suffix != request.input.path
            || parts.is_empty()
            || step.witness().effect_kind().is_move() != approved.move_source.is_some()
        {
            return Err(invalid_destination());
        }
    }
    let hash = format!("{}\0{}", base.as_str(), request.input.path);
    let idemp = derive_command_identity_spec(
        &ctx,
        &request.identity,
        "ensure_folder_path",
        hash.as_bytes(),
    )
    .with_confirmed_chat_step(&ctx, "ensure_folder_path")
    .with_policy(
        ctx.auth(),
        ReplayPolicy::Documents(vec![ReplayResource::WriteFolder(Some(base.clone()))]),
    );
    let replay = deadline
        .prepare(&budget, || {
            super::notes::try_replay_completed_receipt::<StoredCommittedFolderRefV1>(
                store,
                &space.scope,
                &idemp,
                Some(&budget),
            )
        })
        .await?;
    if let Some(replay) = replay {
        ctx.budget.remaining = deadline.remaining(&budget)?;
        let folder = verify_ensured_folder(store, &ctx, replay.into_committed().value).await?;
        return Ok(notarium_core::ports::EnsuredFolder {
            folder,
            created: true,
        });
    }
    ctx.budget.remaining = deadline.remaining(&budget)?;
    if confirmed.is_none()
        && let Some(found) = authorize_existing_folder_ensure(store, &ctx, &base, &parts).await?
    {
        return Ok(notarium_core::ports::EnsuredFolder {
            folder: found,
            created: false,
        });
    }
    ctx.budget.remaining = deadline.remaining(&budget)?;

    let executed = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let intent = {
        let scope = space.scope.clone();
        let auth = ctx.auth().clone();
        let base = base.clone();
        let parts = parts.clone();
        let confirmed = confirmed.clone();
        let move_source = confirmed
            .as_ref()
            .and_then(|step| step.destination()?.move_source.clone());
        let executed_cl = std::sync::Arc::clone(&executed);
        PreparedWriteIntent {
            scope: space.scope.clone(),
            active_epoch: space.active_epoch,
            idempotency: Some(idemp),
            source_note_ids: move_source.iter().map(|(note, _)| note.clone()).collect(),
            staged_bytes: 0,
            required_semantic_cut: None,
            execute: Box::new(move |tx, item| {
                Box::pin(async move {
                    executed_cl.store(true, std::sync::atomic::Ordering::SeqCst);
                    let live = load_space_record(tx, &scope.space_id).await?;
                    live.scope.check(&scope)?;
                    if live.space.lifecycle != SpaceLifecycle::Active {
                        return Err(DomainError::ResourceNotFound.into());
                    }
                    let (mut folder, existing_count) = if let Some(step) = &confirmed {
                        confirmed_prefix_tx(tx, &live, &auth, step, &parts).await?
                    } else {
                        existing_prefix_tx(tx, &live, &auth, base.clone(), &parts, None).await?
                    };
                    let missing = &parts[existing_count..];
                    let class = if confirmed.is_some() && move_source.is_none() {
                        DocClass::UserDoc
                    } else {
                        folder_mutation_class(&auth, &scope.space_id)?
                    };
                    if let Some(source) = &move_source {
                        check_move_source_tx(tx, &live, &auth, source).await?;
                    }
                    let (facts, ancestry) = FolderAncestryCache::default()
                        .build_resource_facts_tx(tx, &live.space, &folder, class, None, true)
                        .await?;
                    auth.authorize_direct_write(&facts, &facts)?;
                    if missing.is_empty() {
                        return Err(DomainError::PathConflict {
                            target: PathTarget {
                                space_id: scope.space_id,
                                parent: Some(base),
                                component: String::new(),
                            },
                        }
                        .into());
                    }
                    if ancestry.ancestors.len().saturating_sub(1) + missing.len() > MAX_FOLDER_DEPTH
                    {
                        return Err(DomainError::validation(
                            ValidationReason::InvalidPathComponent,
                        )
                        .into());
                    }

                    let (first, last) = item.preview_seq_range(missing.len() as u64)?;
                    let mut events = Vec::with_capacity(missing.len());
                    let now = now_utc_timestamp()?;
                    let run = extract_agent_run_from_auth(&auth);
                    let confirmation = confirmed.as_deref().map(confirmation_marker);
                    for (slug, folded) in missing {
                        let id = FolderId::from_bytes(ordered_id_16()?);
                        let seq = item.alloc_next_seq()?;
                        events.push(
                            insert_child(
                                tx,
                                &live,
                                &auth,
                                &folder,
                                &id,
                                slug,
                                folded,
                                seq,
                                last,
                                now,
                                confirmation,
                            )
                            .await?,
                        );
                        folder = id;
                    }
                    if let Some(run) = run {
                        super::common::upsert_agent_run_head_tx(
                            tx,
                            &scope,
                            &run,
                            auth.principal(),
                            first,
                            last,
                            now,
                        )
                        .await?;
                    }
                    let command_id = new_prefixed_hex_id("cmd_")?;
                    let payload = build_effect_payload_draft(
                        format!("eff:{command_id}"),
                        scope.clone(),
                        CommandSeqRange::new(first, last)?,
                        "ensure_folder_path",
                        EffectBodyV1::AwaitProjection {
                            reason: StoredAwaitReasonV1::Structural,
                        },
                        vec![],
                    )?;
                    let response = StoredCommittedFolderRefV1 {
                        value: FolderRef {
                            space_id: scope.space_id.clone(),
                            folder_id: folder,
                        },
                        receipt: MutationReceiptToken::new(scope, last)?,
                    };
                    let bytes = CanonicalStore::encode_command_outcome(&response)?;
                    Ok(ItemCommitArtifacts {
                        command_id,
                        command_kind: "ensure_folder_path".to_owned(),
                        events,
                        change_payload: Some(payload),
                        receipt_detail_blob: None,
                        receipt_sanitized_blob: bytes.clone(),
                        receipt_owner_note_ids: vec![],
                        response_bytes: bytes,
                    })
                })
            }),
        }
    };
    match deadline
        .submit::<StoredCommittedFolderRefV1>(store, &ctx.budget, intent)
        .await
    {
        Ok(result) => {
            let reference = result.into_committed().value;
            let folder = if !executed.load(std::sync::atomic::Ordering::SeqCst) {
                ctx.budget.remaining = deadline.remaining(&budget)?;
                verify_ensured_folder(store, &ctx, reference).await?
            } else {
                reference
            };
            Ok(notarium_core::ports::EnsuredFolder {
                folder,
                created: true,
            })
        }
        Err(PortError::Domain(DomainError::PathConflict { .. })) => {
            ctx.budget.remaining = deadline.remaining(&budget)?;
            let folder = if let Some(step) = confirmed {
                confirmed_existing(store, &ctx, step.as_ref(), &parts).await?
            } else {
                authorize_existing_folder_ensure(store, &ctx, &base, &parts)
                    .await?
                    .ok_or(DomainError::ResourceNotFound)?
            };
            Ok(notarium_core::ports::EnsuredFolder {
                folder,
                created: false,
            })
        }
        Err(err) => Err(err),
    }
}

async fn authorize_existing_folder_ensure(
    store: &CanonicalStore,
    ctx: &SpaceContext,
    base: &FolderId,
    parts: &[(String, String)],
) -> Result<Option<FolderRef>, PortError> {
    let scope = ctx.scope().clone();
    let auth = ctx.auth().clone();
    let base = base.clone();
    let parts = parts.to_vec();
    store
        .with_read_tx_budget(Some(&ctx.budget), |tx| {
            Box::pin(async move {
                let space = load_space_record(tx, &scope.space_id).await?;
                space.scope.check(&scope)?;
                if space.space.lifecycle != SpaceLifecycle::Active {
                    return Err(DomainError::ResourceNotFound.into());
                }
                let (folder, matched) =
                    existing_prefix_tx(tx, &space, &auth, base, &parts, None).await?;
                if matched != parts.len() {
                    return Ok(None);
                }
                let class = folder_mutation_class(&auth, &scope.space_id)?;
                let (facts, _) = FolderAncestryCache::default()
                    .build_resource_facts_tx(tx, &space.space, &folder, class, None, true)
                    .await?;
                auth.authorize_direct_write(&facts, &facts)?;
                Ok(Some(FolderRef {
                    space_id: scope.space_id,
                    folder_id: folder,
                }))
            })
        })
        .await
}

async fn verify_ensured_folder(
    store: &CanonicalStore,
    ctx: &SpaceContext,
    reference: FolderRef,
) -> Result<FolderRef, PortError> {
    let scope = ctx.scope().clone();
    let auth = ctx.auth().clone();
    let confirmed = ctx.confirmed_chat_step().cloned();
    let (reference, pending_taint) = store
        .with_read_tx_budget(Some(&ctx.budget), |tx| {
            Box::pin(async move {
                let space = load_space_record(tx, &scope.space_id).await?;
                space.scope.check(&scope)?;
                if let Some(step) = &confirmed {
                    crate::chats::verify_confirmed_chat_step_tx(
                        tx,
                        &auth,
                        &scope,
                        step,
                        "ensure_folder_path",
                        false,
                    )
                    .await?;
                }
                if reference.space_id != scope.space_id {
                    return Err(DomainError::ResourceNotFound.into());
                }
                let mut folders = FolderAncestryCache::default();
                let (_, snap_taint) = snapshot(
                    tx,
                    &space,
                    &auth,
                    &mut folders,
                    &reference.folder_id,
                    None,
                    false,
                )
                .await?;
                Ok((reference, snap_taint))
            })
        })
        .await?;
    pending_taint.commit(ctx.auth());
    Ok(reference)
}

fn invalid_destination() -> PortError {
    DomainError::validation(ValidationReason::InvalidAuthority).into()
}

fn confirmation_marker(step: &ConfirmedChatStep) -> ContentDigest {
    let tool = step.witness().tool();
    let mut hash = blake3::Hasher::new_derive_key("notarium confirmed folder creation v1");
    hash.update(tool.revision.as_str().as_bytes());
    hash.update(tool.digest.as_bytes());
    ContentDigest::from_bytes(*hash.finalize().as_bytes())
}

async fn existing_prefix_tx(
    tx: &mut BackendConn<'_>,
    space: &SpaceRecord,
    auth: &EngineAuthContext,
    mut parent: FolderId,
    parts: &[(String, String)],
    confirmation: Option<ContentDigest>,
) -> Result<(FolderId, usize), PortError> {
    let mut folders = FolderAncestryCache::default();
    let base_ancestry = folders
        .load_ancestry_tx(tx, &space.scope.space_id, &parent, true)
        .await?;
    auth.can_view_folder(&space.space, &parent, &base_ancestry.ancestors)?;
    for (index, (_, folded)) in parts.iter().enumerate() {
        let Some((found, step_taint)) =
            resolve_folder_component_tx(tx, space, auth, &parent, folded, false, &mut folders)
                .await?
        else {
            return Ok((parent, index));
        };
        step_taint.discard();
        if let Some(confirmation) = confirmation {
            let head = load_folder_head_row(tx, &space.scope.space_id, &found.folder_id).await?;
            let revision = read_immutable_revision_tx(
                tx,
                &space.scope,
                "folder",
                found.folder_id.as_str(),
                SpaceSeq::MAX,
            )
            .await?;
            if !revision.is_some_and(|revision| {
                revision.revision_id == head.head_rev_id
                    && matches!(revision.metadata.payload, RevisionMetadataPayload::Folder(folder)
                        if folder.confirmation == Some(confirmation))
            }) {
                return Err(DomainError::RevisionConflict {
                    current: head.head_rev_id,
                    lineage: None,
                }
                .into());
            }
        }
        parent = found.folder_id;
    }
    Ok((parent, parts.len()))
}

async fn confirmed_prefix_tx(
    tx: &mut BackendConn<'_>,
    space: &SpaceRecord,
    auth: &EngineAuthContext,
    step: &ConfirmedChatStep,
    parts: &[(String, String)],
) -> Result<(FolderId, usize), PortError> {
    let approved = step.destination().ok_or_else(invalid_destination)?;
    let id = &approved.anchor.folder_id;
    let ancestry = FolderAncestryCache::default()
        .load_ancestry_tx(tx, &space.scope.space_id, id, true)
        .await?;
    auth.can_view_folder(&space.space, id, &ancestry.ancestors)?;
    let anchor = load_folder_head_row(tx, &space.scope.space_id, id).await?;
    if anchor.head_rev_id != approved.anchor_revision
        || ancestry.folder_path != approved.anchor_path
        || ancestry.ancestors != approved.anchor_ancestors
    {
        return Err(DomainError::RevisionConflict {
            current: anchor.head_rev_id,
            lineage: None,
        }
        .into());
    }
    existing_prefix_tx(
        tx,
        space,
        auth,
        id.clone(),
        parts,
        Some(confirmation_marker(step)),
    )
    .await
}

async fn confirmed_existing(
    store: &CanonicalStore,
    ctx: &SpaceContext,
    step: &ConfirmedChatStep,
    parts: &[(String, String)],
) -> Result<FolderRef, PortError> {
    let scope = ctx.scope().clone();
    let auth = ctx.auth().clone();
    let step = step.clone();
    let parts = parts.to_vec();
    store
        .with_read_tx_budget(Some(&ctx.budget), |tx| {
            Box::pin(async move {
                let space = load_space_record(tx, &scope.space_id).await?;
                space.scope.check(&scope)?;
                if space.space.lifecycle != SpaceLifecycle::Active {
                    return Err(DomainError::ResourceNotFound.into());
                }
                crate::chats::verify_confirmed_chat_step_tx(
                    tx,
                    &auth,
                    &scope,
                    &step,
                    "ensure_folder_path",
                    false,
                )
                .await?;
                let (folder_id, matched) =
                    confirmed_prefix_tx(tx, &space, &auth, &step, &parts).await?;
                if matched != parts.len() {
                    return Err(DomainError::ResourceNotFound.into());
                }
                let move_source = step.destination().and_then(|d| d.move_source.as_ref());
                let class = if move_source.is_none() {
                    DocClass::UserDoc
                } else {
                    folder_mutation_class(&auth, &scope.space_id)?
                };
                if let Some(source) = move_source {
                    check_move_source_tx(tx, &space, &auth, source).await?;
                }
                let (facts, _) = FolderAncestryCache::default()
                    .build_resource_facts_tx(tx, &space.space, &folder_id, class, None, true)
                    .await?;
                auth.authorize_direct_write(&facts, &facts)?;
                Ok(FolderRef {
                    space_id: scope.space_id,
                    folder_id,
                })
            })
        })
        .await
}

pub(super) async fn check_confirmed_note_destination_tx(
    tx: &mut BackendConn<'_>,
    space: &SpaceRecord,
    auth: &EngineAuthContext,
    step: &ConfirmedChatStep,
    destination: &FolderId,
) -> Result<(), PortError> {
    let approved = step.destination().ok_or_else(invalid_destination)?;
    let parts = components(&approved.missing_suffix)?;
    let (folder, matched) = confirmed_prefix_tx(tx, space, auth, step, &parts).await?;
    if matched != parts.len() || &folder != destination {
        return Err(DomainError::ResourceNotFound.into());
    }
    Ok(())
}

#[derive(Clone, Debug)]
pub(super) enum ResolvedNoteDestination {
    Existing(FolderId),
    EnsureSuffix {
        base: FolderId,
        suffix: String,
        parts: Vec<(String, String)>,
    },
}

impl ResolvedNoteDestination {
    pub(super) fn base_option(&self, root: &FolderId) -> Option<FolderId> {
        let base = match self {
            Self::Existing(id) | Self::EnsureSuffix { base: id, .. } => id,
        };
        (base != root).then(|| base.clone())
    }
}

pub(super) fn parse_note_destination(
    destination: &notarium_core::ports::NoteDestination,
    root: &FolderId,
) -> Result<ResolvedNoteDestination, PortError> {
    match destination {
        notarium_core::ports::NoteDestination::Existing(parent) => Ok(
            ResolvedNoteDestination::Existing(parent.clone().unwrap_or_else(|| root.clone())),
        ),
        notarium_core::ports::NoteDestination::EnsureSuffix { base, suffix } => {
            let base = base.clone().unwrap_or_else(|| root.clone());
            let parts = components(suffix)?;
            if parts.is_empty() {
                Ok(ResolvedNoteDestination::Existing(base))
            } else {
                Ok(ResolvedNoteDestination::EnsureSuffix {
                    base,
                    suffix: suffix.clone(),
                    parts,
                })
            }
        }
    }
}

pub(super) fn validate_confirmed_note_destination(
    step: &ConfirmedChatStep,
    destination: &ResolvedNoteDestination,
    is_move: bool,
) -> Result<(), PortError> {
    let approved = step.destination().ok_or_else(invalid_destination)?;
    if step.witness().effect_kind().is_move() != approved.move_source.is_some()
        || approved.move_source.is_some() != is_move
    {
        return Err(invalid_destination());
    }
    let valid = if approved.missing_suffix.is_empty() {
        matches!(
            destination,
            ResolvedNoteDestination::Existing(id) if id == &approved.anchor.folder_id
        )
    } else {
        matches!(
            destination,
            ResolvedNoteDestination::EnsureSuffix { base, suffix, parts }
                if base == &approved.anchor.folder_id
                    && suffix == &approved.missing_suffix
                    && !parts.is_empty()
        )
    };
    if !valid {
        return Err(invalid_destination());
    }
    Ok(())
}

pub(super) struct PlannedNoteDestination {
    pub nearest_folder: FolderId,
    pub missing: Vec<(String, String)>,
    pub confirmation: Option<ContentDigest>,
}

pub(super) async fn resolve_destination_preflight_tx(
    tx: &mut BackendConn<'_>,
    space: &SpaceRecord,
    auth: &EngineAuthContext,
    destination: &ResolvedNoteDestination,
) -> Result<FolderId, PortError> {
    if space.space.lifecycle != SpaceLifecycle::Active {
        auth.authorize_space_write(&space.space)?;
    }
    match destination {
        ResolvedNoteDestination::Existing(parent) => Ok(parent.clone()),
        ResolvedNoteDestination::EnsureSuffix { base, parts, .. } => {
            let (nearest, _) =
                existing_prefix_tx(tx, space, auth, base.clone(), parts, None).await?;
            Ok(nearest)
        }
    }
}

pub(super) async fn plan_note_destination_tx(
    tx: &mut BackendConn<'_>,
    space: &SpaceRecord,
    auth: &EngineAuthContext,
    destination: &ResolvedNoteDestination,
    confirmed: Option<&ConfirmedChatStep>,
    note_class: DocClass,
    is_create: bool,
) -> Result<PlannedNoteDestination, PortError> {
    let (nearest_folder, missing, confirmation) = match destination {
        ResolvedNoteDestination::Existing(parent) => {
            if let Some(step) = confirmed {
                check_confirmed_note_destination_tx(tx, space, auth, step, parent).await?;
            }
            (parent.clone(), Vec::new(), None)
        }
        ResolvedNoteDestination::EnsureSuffix { base, parts, .. } => {
            if space.space.lifecycle != SpaceLifecycle::Active {
                auth.authorize_space_write(&space.space)?;
            }
            let (folder, existing_count, confirmation) = if let Some(step) = confirmed {
                let (folder, count) = confirmed_prefix_tx(tx, space, auth, step, parts).await?;
                (folder, count, Some(confirmation_marker(step)))
            } else {
                let (folder, count) =
                    existing_prefix_tx(tx, space, auth, base.clone(), parts, None).await?;
                (folder, count, None)
            };
            (folder, parts[existing_count..].to_vec(), confirmation)
        }
    };
    if !missing.is_empty() {
        let folder_class = if confirmed.is_some() && is_create {
            DocClass::UserDoc
        } else if note_class == DocClass::Skill
            && missing.len() == 1
            && missing[0].1 == ".abilities"
        {
            match folder_mutation_class(auth, &space.scope.space_id) {
                Ok(class) => class,
                Err(DomainError::SpaceReadOnly) if auth.authorize_ability_mutation().is_ok() => {
                    DocClass::Skill
                }
                Err(err) => return Err(err.into()),
            }
        } else {
            folder_mutation_class(auth, &space.scope.space_id)?
        };
        let (facts, ancestry) = FolderAncestryCache::default()
            .build_resource_facts_tx(tx, &space.space, &nearest_folder, folder_class, None, true)
            .await?;
        auth.authorize_direct_write(&facts, &facts)?;
        if ancestry.ancestors.len().saturating_sub(1) + missing.len() > MAX_FOLDER_DEPTH {
            return Err(DomainError::validation(ValidationReason::InvalidPathComponent).into());
        }
    }
    Ok(PlannedNoteDestination {
        nearest_folder,
        missing,
        confirmation,
    })
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn materialize_missing_folders_tx(
    tx: &mut BackendConn<'_>,
    space: &SpaceRecord,
    auth: &EngineAuthContext,
    planned: &PlannedNoteDestination,
    item_ctx: &mut crate::writer::ItemExecCtx,
    visibility_seq: SpaceSeq,
    now: notarium_core::value::Timestamp,
) -> Result<(FolderId, Vec<BatchEventDraft>), PortError> {
    let mut folder = planned.nearest_folder.clone();
    if planned.missing.is_empty() {
        return Ok((folder, Vec::new()));
    }
    let mut events = Vec::with_capacity(planned.missing.len());
    for (slug, folded) in &planned.missing {
        let id = FolderId::from_bytes(ordered_id_16()?);
        let seq = item_ctx.alloc_next_seq()?;
        events.push(
            insert_child(
                tx,
                space,
                auth,
                &folder,
                &id,
                slug,
                folded,
                seq,
                visibility_seq,
                now,
                planned.confirmation,
            )
            .await?,
        );
        folder = id;
    }
    Ok((folder, events))
}

async fn check_move_source_tx(
    tx: &mut BackendConn<'_>,
    space: &SpaceRecord,
    auth: &EngineAuthContext,
    (note, revision): &(NoteId, RevisionId),
) -> Result<(), PortError> {
    let head = load_note_head_row_tx(tx, &space.scope.space_id, note).await?;
    if head.lifecycle != Lifecycle::Active {
        return Err(DomainError::ResourceNotFound.into());
    }
    super::notes::authorize_note_placement_tx(tx, space, auth, &head, &head.parent_folder_id)
        .await?;
    if &head.head_rev_id != revision {
        return Err(DomainError::RevisionConflict {
            current: head.head_rev_id,
            lineage: None,
        }
        .into());
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn insert_child(
    tx: &mut BackendConn<'_>,
    space: &SpaceRecord,
    auth: &EngineAuthContext,
    parent: &FolderId,
    id: &FolderId,
    slug: &str,
    folded: &str,
    seq: SpaceSeq,
    visibility: SpaceSeq,
    now: Timestamp,
    confirmation: Option<ContentDigest>,
) -> Result<BatchEventDraft, PortError> {
    let revision = new_revision_id()?;
    let (sec, nsec) = encode_timestamp_parts(now);
    let scope = &space.scope;
    let sql = "INSERT INTO folder_heads (
        space_id, folder_id, parent_folder_id, is_root, slug, slug_fold, display_name,
        is_project, lifecycle_state, rev_seq, head_rev_id, created_seq, updated_seq,
        updated_at_sec, updated_at_nsec
    ) VALUES ($1, $2, $3, 0, $4, $5, $4, 0, 'active', $6, $7, $6, $8, $9, $10)";
    macro_rules! insert {
        ($conn:expr) => {
            sqlx::query(sql)
                .bind(scope.space_id.as_str())
                .bind(id.as_str())
                .bind(parent.as_str())
                .bind(slug)
                .bind(folded)
                .bind(seq.get() as i64)
                .bind(revision.as_str())
                .bind(visibility.get() as i64)
                .bind(sec)
                .bind(nsec)
                .execute($conn)
                .await
                .map_err(|err| internal_not_committed("insert_ensured_folder", err.to_string()))?
        };
    }
    match tx {
        BackendConn::Sqlite(conn) => {
            insert!(&mut **conn);
        }
        BackendConn::Postgres(conn) => {
            insert!(&mut **conn);
        }
    }
    let metadata =
        RevisionMetadataEnvelope::v1(RevisionMetadataPayload::Folder(FolderRevisionMetadata {
            confirmation,
            folder_id: id.clone(),
            parent_folder_id: Some(parent.clone()),
            is_root: false,
            slug: slug.to_owned(),
            slug_fold: folded.to_owned(),
            display_name: slug.to_owned(),
            is_project: false,
            project_slug: None,
            description: None,
            cover_note_id: None,
            write_locked: false,
            lifecycle: Lifecycle::Active,
        }))
        .encode()?;
    let run = extract_agent_run_from_auth(auth);
    insert_revision_row(
        tx,
        scope,
        &revision,
        "folder",
        id.as_str(),
        seq,
        visibility,
        None,
        None,
        None,
        &metadata,
        auth.principal(),
        run.as_ref(),
        now,
    )
    .await?;
    Ok(BatchEventDraft {
        space_seq: seq,
        entity_type: "folder".to_owned(),
        entity_id: id.as_str().to_owned(),
        op_kind: "create".to_owned(),
        rev_id: revision,
        lifecycle: Lifecycle::Active,
        doc_class: None,
    })
}
