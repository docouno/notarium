use std::collections::BTreeSet;

use futures_util::TryStreamExt;
use notarium_core::{
    DomainError,
    auth::{EngineAuthContext, PendingTaint, SpaceKind},
    classes::DocClass,
    document::{MAX_BATCH_METADATA_BYTES, charge_metadata},
    error::{PortError, ValidationReason},
    ids::{ContentDigest, FolderId, NoteId, RevisionId, SpaceSeq},
    model::{FolderRef, Lifecycle, PathTarget},
    ports::{
        ChildFolderContent, ChildFolders, ChildFoldersCursor, ChildFoldersRequest, CommandSeqRange,
        ConfirmedChatStep, EnsureFolderPath, FolderSnapshot, GetNote, Mutation, PageLimit,
        ProjectBootstrapSnapshot, SpaceContext,
    },
    receipt::{CausalBasis, MutationReceiptToken},
    value::Timestamp,
};

use notarium_syntax::ability::{ABILITIES_FOLDER_SLUG, FolderName, project_abilities_folder_slug};

use crate::{
    CanonicalStore, SpaceRecord,
    changes::{EffectBodyV1, StoredAwaitReasonV1, build_effect_payload_draft},
    codec::{
        FolderRevisionMetadata, RevisionMetadataEnvelope, RevisionMetadataPayload,
        encode_timestamp_parts, internal_not_committed, new_prefixed_hex_id, new_revision_id,
        normalize_slug_key, now_utc_timestamp, ordered_id_16,
    },
    runtime::{
        FolderHeadRow, insert_revision_row, load_folder_head_row, load_space_record,
        read_immutable_revision_tx,
    },
    sql_exec::{BackendConn, on_backend},
    writer::{
        BatchEventDraft, ItemCommitArtifacts, PreparedWriteIntent,
        replay::{ReplayPolicy, ReplayResource},
    },
};

use super::{
    common::{
        AncestryRow, CommandDeadline, FolderAncestryCache, FolderAncestryFacts, MAX_FOLDER_DEPTH,
        RawFolderHead, StoredCommittedFolderRefV1, derive_command_identity_spec,
        extract_agent_run_from_auth, load_current_space_schema_tx, require_empty_preconditions,
    },
    folders::resolve_folder_component_tx,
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

async fn authorize_folder_write_tx(
    tx: &mut BackendConn<'_>,
    space: &SpaceRecord,
    auth: &EngineAuthContext,
    folders: &mut FolderAncestryCache,
    folder: &FolderId,
    class: DocClass,
) -> Result<FolderAncestryFacts, PortError> {
    let ancestry = folders
        .load_ancestry_tx(tx, &space.space.id, folder, true)
        .await?;
    let facts = ancestry.for_folder(&space.space, class);
    auth.authorize_direct_write(&facts, &facts)?;
    Ok(ancestry)
}

pub(super) async fn resolve(
    store: &CanonicalStore,
    ctx: SpaceContext,
    base: Option<FolderId>,
    path: String,
) -> Result<Option<FolderSnapshot>, PortError> {
    let path_components = components(&path)?;
    let scope = ctx.scope().clone();
    let auth = ctx.auth().clone();
    if !auth.spaces().contains_key(&scope.space_id) {
        return Ok(None);
    }
    let confirmed = ctx.confirmed_chat_step().cloned();
    let (resolved, pending_taint) = store
        .with_read_tx_budget(Some(&ctx.budget), |tx| {
            Box::pin(async move {
                let space = load_space_record(tx, &scope.space_id).await?;
                space.scope.check(&scope)?;
                if let Some(step) = &confirmed {
                    let command_kind = if step.witness().effect_kind().is_move() {
                        "move_note"
                    } else {
                        "create_note"
                    };
                    crate::chats::verify_confirmed_chat_step_tx(
                        tx,
                        &auth,
                        &scope,
                        step,
                        command_kind,
                        false,
                    )
                    .await?;
                }
                let Ok(boundary) = auth.check_space_boundary(&space.space) else {
                    return Ok((None, notarium_core::auth::PendingTaint::CLEAN));
                };
                let mut taint = notarium_core::auth::TaintScope::new(&auth);
                taint.stage(boundary);
                let mut folders = FolderAncestryCache::default();
                let base = base.unwrap_or_else(|| space.root_folder_id.clone());
                // A proposal preview reads its anchor without writing the suffix.
                // Reject a prefix taken by another writer, but allow directories
                // created by earlier confirmed steps from this very proposal.
                if let Some(step) = &confirmed
                    && let Some(destination) = step.destination()
                    && destination.anchor.folder_id == base
                    && !destination.missing_suffix.is_empty()
                {
                    let parts = components(&destination.missing_suffix)?;
                    confirmed_prefix_tx(tx, &space, &auth, &mut folders, step, &parts).await?;
                }
                let ancestry = if_visible(
                    folders
                        .load_ancestry_tx(tx, &scope.space_id, &base, true)
                        .await,
                )?;
                let Some(ancestry) = ancestry else {
                    return Ok((None, taint.into_pending()));
                };
                let Ok(base_taint) =
                    auth.check_folder_read(&space.space, ancestry.project.as_ref())
                else {
                    return Ok((None, taint.into_pending()));
                };
                taint.stage(base_taint);
                let components = path_components;
                let mut parent = base.clone();
                let mut idx = 0usize;
                while idx < components.len() {
                    if components.len() - idx > 1 {
                        let mut matched = match walk_visible_prefix_tx(
                            tx,
                            &space,
                            &auth,
                            &parent,
                            &components[idx..],
                            &mut folders,
                        )
                        .await?
                        {
                            PrefixWalk::Visible(matched) => matched,
                            PrefixWalk::HiddenAfter { .. } => {
                                return Ok((None, taint.into_pending()));
                            }
                        };
                        idx += matched.len();
                        if let Some(last) = matched.pop() {
                            parent = last;
                        }
                        if idx == components.len() {
                            break;
                        }
                    }
                    let Some((found, step_taint)) = resolve_folder_component_tx(
                        tx,
                        &space,
                        &auth,
                        &parent,
                        &components[idx].1,
                        true,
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
    request: ChildFoldersRequest,
) -> Result<ChildFolders, PortError> {
    let scope = ctx.scope().clone();
    let auth = ctx.auth().clone();
    if !auth.spaces().contains_key(&scope.space_id) {
        return Err(DomainError::ResourceNotFound.into());
    }
    if let ChildFoldersRequest::Continue { cursor, .. } = &request {
        scope.check(&cursor.scope)?;
    }
    let (result, boundary) = store
        .with_read_tx_budget(Some(&ctx.budget), |tx| {
            Box::pin(async move {
                let space = load_space_record(tx, &scope.space_id).await?;
                space.scope.check(&scope)?;
                let mut boundary = auth.check_space_boundary(&space.space)?;
                let result = async {
                    let (base, content, after, at_seq, limit) = match request {
                        ChildFoldersRequest::Open {
                            at_seq,
                            folder,
                            content,
                            limit,
                        } => (
                            folder.unwrap_or_else(|| space.root_folder_id.clone()),
                            content,
                            None,
                            at_seq,
                            limit,
                        ),
                        ChildFoldersRequest::Continue { cursor, limit } => {
                            space.scope.check(&cursor.scope)?;
                            (
                                cursor.folder,
                                cursor.content,
                                Some(cursor.after),
                                Some(cursor.cut_seq),
                                limit,
                            )
                        }
                    };
                    children_tx(
                        tx,
                        &space,
                        &auth,
                        &mut FolderAncestryCache::default(),
                        ChildWindow {
                            base: &base,
                            after: after.as_ref(),
                            at_seq,
                            limit,
                            content,
                        },
                        &mut boundary,
                    )
                    .await
                }
                .await;
                Ok((result, boundary))
            })
        })
        .await?;
    boundary.finish_boundary(ctx.auth(), result)
}

impl CanonicalStore {
    /// Read the project and its optional index from one canonical snapshot.
    pub async fn project_bootstrap_snapshot(
        &self,
        ctx: SpaceContext,
        reference: FolderRef,
        children_limit: PageLimit,
    ) -> Result<ProjectBootstrapSnapshot, PortError> {
        let scope = ctx.scope().clone();
        let auth = ctx.auth().clone();
        if reference.space_id != scope.space_id
            || !auth.can_access_project(&reference.space_id, &reference.folder_id)
        {
            return Err(DomainError::ResourceNotFound.into());
        }
        let (result, boundary) = self
            .with_read_tx_budget(Some(&ctx.budget), |tx| {
                Box::pin(async move {
                    let space = load_space_record(tx, &scope.space_id).await?;
                    space.scope.check(&scope)?;
                    let mut boundary = auth.check_space_boundary(&space.space)?;
                    let result = async {
                        let mut folders = FolderAncestryCache::default();
                        let (row, ancestry) = crate::catalog::live_folder(
                            tx,
                            &auth,
                            &space,
                            &reference,
                            &mut folders,
                        )
                        .await?;
                        let project = crate::catalog::project_info(&auth, &space, &row, &ancestry)?;
                        let children = match children_tx(
                            tx,
                            &space,
                            &auth,
                            &mut folders,
                            ChildWindow {
                                base: &reference.folder_id,
                                after: None,
                                at_seq: None,
                                limit: children_limit,
                                content: ChildFolderContent::Project,
                            },
                            &mut boundary,
                        )
                        .await
                        {
                            Ok(children) => Some(children),
                            Err(PortError::Domain(DomainError::ValidationFailed {
                                diagnostic,
                            })) if diagnostic.reason == ValidationReason::BudgetExceeded => None,
                            Err(error) => return Err(error),
                        };
                        let cover = if let Some(note) = &row.cover_note_id {
                            let request = GetNote {
                                note: note.clone(),
                                revision: None,
                                causal: CausalBasis::Await(Default::default()),
                            };
                            if_visible(
                                super::notes::get_note_metadata_tx(
                                    tx,
                                    &space,
                                    &auth,
                                    &request,
                                    &mut boundary,
                                )
                                .await,
                            )?
                            .filter(|meta| {
                                meta.metadata.lifecycle() == Lifecycle::Active
                                    && meta.metadata.class() == DocClass::UserDoc
                                    && meta.parent.as_ref().unwrap_or(&space.root_folder_id)
                                        == &reference.folder_id
                                    && meta.provenance.as_ref().is_some_and(|p| p.folder_page)
                            })
                        } else {
                            None
                        };
                        let cover_id = cover
                            .as_ref()
                            .map(|m| m.metadata.reference().note_id.clone());
                        let folder = folder_snapshot(&space, &auth, row, ancestry, cover_id)?;
                        Ok(ProjectBootstrapSnapshot {
                            project,
                            folder,
                            children,
                            cover,
                            cut_seq: space.last_seq,
                        })
                    }
                    .await;
                    Ok((result, boundary))
                })
            })
            .await?;
        boundary.finish_boundary(ctx.auth(), result)
    }

    /// Reject changes to folder structure or the cover metadata between
    /// a bootstrap and its optional projected counts. Ordinary edits in other projects need not restart it.
    pub async fn check_project_folder_cut(
        &self,
        ctx: SpaceContext,
        folder: FolderId,
        from: SpaceSeq,
        through: SpaceSeq,
    ) -> Result<(), PortError> {
        let scope = ctx.scope().clone();
        let auth = ctx.auth().clone();
        if !auth.can_access_project(&scope.space_id, &folder) {
            return Err(DomainError::ResourceNotFound.into());
        }
        let stale = || DomainError::validation(ValidationReason::CursorStale);
        if from > through || i64::try_from(through.get()).is_err() {
            return Err(stale().into());
        }
        let (result, boundary) = self
            .with_read_tx_budget(Some(&ctx.budget), |tx| {
                Box::pin(async move {
                    let space = load_space_record(tx, &scope.space_id).await?;
                    space.scope.check(&scope)?;
                    let mut boundary = auth.check_space_boundary(&space.space)?;
                    let result = async {
                        let reference = FolderRef {
                            space_id: scope.space_id.clone(),
                            folder_id: folder.clone(),
                        };
                        let mut folders = FolderAncestryCache::default();
                        let (row, ancestry) = crate::catalog::live_folder(
                            tx,
                            &auth,
                            &space,
                            &reference,
                            &mut folders,
                        )
                        .await?;
                        if !row.is_project
                            || ancestry.project.as_ref() != Some(&folder)
                            || space.space.kind == SpaceKind::Instance
                        {
                            return Err(DomainError::ResourceNotFound.into());
                        }
                        boundary.merge(
                            auth.check_folder_read(&space.space, ancestry.project.as_ref())?,
                        );
                        if through > space.last_seq {
                            return Err(stale().into());
                        }
                        if from == through {
                            return Ok(());
                        }
                        let from_i64 = i64::try_from(from.get()).map_err(|_| stale())?;
                        let through_i64 = i64::try_from(through.get()).map_err(|_| stale())?;
                        let space_wide = auth.can_access_space_wide(&scope.space_id);
                        if !space_wide && row.updated_seq.is_some_and(|seq| seq > from) {
                            return Err(stale().into());
                        }

                        // Step 1: O(1) probe on the partial covering index idx_change_log_folder_cuts.
                        // Space-wide callers check the exact (from, through] cut window.
                        // Project-pinned callers gate on (from, live] so hidden-folder activity
                        // inside (from, through] cannot alter whether own post-through edits are seen.
                        let any_folder_event: Option<i32> = if space_wide {
                            on_backend!(tx, |conn| sqlx::query_scalar(
                                "SELECT 1 FROM change_log
                                     WHERE space_id=$1 AND history_incarnation=$2
                                       AND space_seq>$3 AND space_seq<=$4
                                       AND entity_type='folder'
                                     LIMIT 1"
                            )
                            .bind(scope.space_id.as_str())
                            .bind(scope.incarnation.as_bytes().as_slice())
                            .bind(from_i64)
                            .bind(through_i64)
                            .fetch_optional(&mut **conn)
                            .await)
                        } else {
                            on_backend!(tx, |conn| sqlx::query_scalar(
                                "SELECT 1 FROM change_log
                                     WHERE space_id=$1 AND history_incarnation=$2
                                       AND space_seq>$3
                                       AND entity_type='folder'
                                     LIMIT 1"
                            )
                            .bind(scope.space_id.as_str())
                            .bind(scope.incarnation.as_bytes().as_slice())
                            .bind(from_i64)
                            .fetch_optional(&mut **conn)
                            .await)
                        }
                        .map_err(|error| {
                            crate::runtime::pg_read_error("project_folder_cut", error)
                        })?;
                        if any_folder_event.is_some() {
                            if space_wide {
                                return Err(stale().into());
                            }
                            // A project-pinned caller only observes changes inside its own
                            // exact project subtree (excluding Space R/.abilities and
                            // external projects moved underneath after `from`).
                            let is_root = folder == space.root_folder_id;
                            let own_sql = if tx.is_postgres() {
                                OWN_FOLDER_CUT_CHANGED_PG
                            } else {
                                OWN_FOLDER_CUT_CHANGED_SQLITE
                            };
                            let own_rows: Vec<(Option<String>, Option<i64>, Option<i64>)> =
                                on_backend!(tx, |conn| sqlx::query_as(own_sql)
                                    .bind(scope.space_id.as_str())
                                    .bind(from_i64)
                                    .bind(folder.as_str())
                                    .bind(is_root)
                                    .bind(ABILITIES_FOLDER_SLUG)
                                    .fetch_all(&mut **conn)
                                    .await)
                                .map_err(|error| {
                                    crate::runtime::pg_read_error("project_folder_cut_own", error)
                                })?;
                            check_pinned_cut_rows_tx(
                                tx,
                                &scope,
                                from,
                                own_rows,
                                PinnedCutProbe::Subtree {
                                    root: &folder,
                                    expected_project: ancestry.project.as_ref(),
                                },
                            )
                            .await?;
                        }

                        // Step 2: Check cover edits only when the caller can read UserDoc covers.
                        // If the project folder itself changed after `through`, its cover binding
                        // at `through` may already differ from the live `cover_note_id`.
                        let can_read_cover_class = auth
                            .spaces()
                            .get(&scope.space_id)
                            .is_some_and(|grant| grant.read_classes.contains(&DocClass::UserDoc));
                        if can_read_cover_class {
                            if row.updated_seq.is_some_and(|seq| seq > through) {
                                return Err(stale().into());
                            }
                            if let Some(cover_id) = &row.cover_note_id {
                                let cover_req = GetNote {
                                    note: cover_id.clone(),
                                    revision: None,
                                    causal: CausalBasis::Await(Default::default()),
                                };
                                let cover_visible = if_visible(
                                    super::notes::get_note_metadata_tx(
                                        tx,
                                        &space,
                                        &auth,
                                        &cover_req,
                                        &mut boundary,
                                    )
                                    .await,
                                )?
                                .is_some_and(|meta| {
                                    meta.metadata.lifecycle() == Lifecycle::Active
                                        && meta.metadata.class() == DocClass::UserDoc
                                        && meta.parent.as_ref().unwrap_or(&space.root_folder_id)
                                            == &folder
                                        && meta.provenance.as_ref().is_some_and(|p| p.folder_page)
                                });
                                if cover_visible {
                                    let cover_changed: Option<i32> =
                                        on_backend!(tx, |conn| sqlx::query_scalar(
                                            "SELECT 1 FROM revisions
                                             WHERE space_id=$1 AND history_incarnation=$2
                                               AND entity_type='note' AND entity_key=$3
                                               AND space_seq>$4 AND space_seq<=$5
                                             LIMIT 1"
                                        )
                                        .bind(scope.space_id.as_str())
                                        .bind(scope.incarnation.as_bytes().as_slice())
                                        .bind(cover_id.as_str())
                                        .bind(from_i64)
                                        .bind(through_i64)
                                        .fetch_optional(&mut **conn)
                                        .await)
                                        .map_err(|error| {
                                            crate::runtime::pg_read_error(
                                                "project_folder_cut_cover",
                                                error,
                                            )
                                        })?;
                                    if cover_changed.is_some() {
                                        return Err(stale().into());
                                    }
                                }
                            }
                        }
                        Ok(())
                    }
                    .await;
                    Ok((result, boundary))
                })
            })
            .await?;
        boundary.finish_boundary(ctx.auth(), result)
    }
}

struct ChildWindow<'a> {
    base: &'a FolderId,
    after: Option<&'a FolderId>,
    at_seq: Option<SpaceSeq>,
    limit: PageLimit,
    content: ChildFolderContent,
}

async fn children_tx(
    tx: &mut BackendConn<'_>,
    space: &SpaceRecord,
    auth: &EngineAuthContext,
    folders: &mut FolderAncestryCache,
    window: ChildWindow<'_>,
    boundary: &mut PendingTaint,
) -> Result<ChildFolders, PortError> {
    let ChildWindow {
        base,
        after,
        at_seq,
        limit,
        content,
    } = window;
    let scope = &space.scope;
    let ancestry = folders
        .load_ancestry_tx(tx, &space.space.id, base, true)
        .await?;
    boundary.merge(auth.check_folder_read(&space.space, ancestry.project.as_ref())?);
    if content == ChildFolderContent::Project && ancestry.space_service {
        return Err(DomainError::ResourceNotFound.into());
    }
    // Only a new project or the Space ability directory can change the
    // assignment one edge below an admitted parent. Filter before lookahead
    // and in the cut check so hidden ancestors/siblings never form an oracle.
    let include_projects = auth.can_access_space_wide(&scope.space_id);
    let include_space_abilities =
        base != &space.root_folder_id || (include_projects && content == ChildFolderContent::All);
    let cut_seq = at_seq.unwrap_or(space.last_seq);
    if cut_seq > space.last_seq {
        return Err(DomainError::validation(ValidationReason::CursorStale).into());
    }
    if cut_seq < space.last_seq {
        let visible = auth.visible_ancestor_count(&space.space.id, &ancestry.ancestors)?;
        if folders.any_updated_after(&scope.space_id, &ancestry.ancestors[..visible], cut_seq) {
            return Err(DomainError::validation(ValidationReason::CursorStale).into());
        }
        let cut_i64 = i64::try_from(cut_seq.get())
            .map_err(|_| DomainError::validation(ValidationReason::InvalidLimit))?;
        if include_projects {
            let sql = "SELECT 1 FROM folder_heads f
                       WHERE f.space_id=$1 AND f.parent_folder_id=$2 AND f.updated_seq>$3
                         AND ($4 OR f.slug_fold<>$5)
                       UNION ALL
                       SELECT 1 FROM folder_aliases a
                       WHERE a.space_id=$1 AND a.old_parent_folder_id=$2 AND a.created_seq>$3
                         AND ($4 OR a.old_slug_fold<>$5)
                       LIMIT 1";
            let changed: Option<i32> = on_backend!(tx, |conn| sqlx::query_scalar(sql)
                .bind(scope.space_id.as_str())
                .bind(base.as_str())
                .bind(cut_i64)
                .bind(include_space_abilities)
                .bind(ABILITIES_FOLDER_SLUG)
                .fetch_optional(&mut **conn)
                .await)
            .map_err(|err| crate::runtime::pg_read_error("list_child_folders_cut", err))?;
            if changed.is_some() {
                return Err(DomainError::validation(ValidationReason::CursorStale).into());
            }
        } else {
            let child_sql = if tx.is_postgres() {
                CHILD_FOLDERS_CUT_PINNED_PG
            } else {
                CHILD_FOLDERS_CUT_PINNED_SQLITE
            };
            let rows: Vec<(Option<String>, Option<i64>, Option<i64>)> =
                on_backend!(tx, |conn| sqlx::query_as(child_sql)
                    .bind(scope.space_id.as_str())
                    .bind(base.as_str())
                    .bind(cut_i64)
                    .bind(include_space_abilities)
                    .bind(ABILITIES_FOLDER_SLUG)
                    .fetch_all(&mut **conn)
                    .await)
                .map_err(|err| crate::runtime::pg_read_error("list_child_folders_cut", err))?;
            check_pinned_cut_rows_tx(
                tx,
                scope,
                cut_seq,
                rows,
                PinnedCutProbe::Child {
                    base,
                    include_space_abilities,
                },
            )
            .await?;
        }
    }
    let sql_sqlite = "SELECT folder_id, parent_folder_id, is_root, slug, slug_fold, display_name,
            is_project, project_slug, project_slug_fold, project_archived, root_project_display_name,
            description, cover_note_id, write_lock_json, lifecycle_state, head_rev_id, updated_seq
        FROM folder_heads
        WHERE space_id=$1 AND parent_folder_id=$2 AND folder_id>$3 AND lifecycle_state='active'
          AND ($4 OR is_project=0) AND ($5 OR slug_fold<>$6)
        ORDER BY folder_id LIMIT $7";
    let sql_pg = "SELECT folder_id, parent_folder_id, is_root, slug, slug_fold, display_name,
            is_project, project_slug, project_slug_fold, project_archived, root_project_display_name,
            description, cover_note_id, write_lock_json, lifecycle_state, head_rev_id, updated_seq
        FROM folder_heads
        WHERE space_id=$1 AND parent_folder_id=$2 AND folder_id COLLATE \"C\" > $3 AND lifecycle_state='active'
          AND ($4 OR is_project=0) AND ($5 OR slug_fold<>$6)
        ORDER BY folder_id COLLATE \"C\" LIMIT $7";
    let after = after.map_or("", FolderId::as_str);
    let size = usize::from(limit.get());
    let sql = if tx.is_postgres() { sql_pg } else { sql_sqlite };
    let mut stream = on_backend!(tx, |conn| sqlx::query_as::<_, RawFolderHead>(sql)
        .bind(scope.space_id.as_str())
        .bind(base.as_str())
        .bind(after)
        .bind(include_projects)
        .bind(include_space_abilities)
        .bind(ABILITIES_FOLDER_SLUG)
        .bind(i64::from(limit.get()) + 1)
        .fetch(&mut **conn));
    let mut remaining = MAX_BATCH_METADATA_BYTES;
    let mut rows = Vec::with_capacity(size);
    let mut cover_ids = Vec::new();
    let mut has_more = false;
    while let Some(raw) = stream
        .try_next()
        .await
        .map_err(|err| crate::runtime::pg_read_error("list_child_folders", err))?
    {
        // The lookahead belongs to the next page's budget.
        if rows.len() == size {
            has_more = true;
            break;
        }
        let row = raw.decode_budgeted(&mut remaining)?;
        if let Some(id) = &row.cover_note_id {
            cover_ids.push(id.clone());
        }
        folders.insert_preloaded_row(scope.space_id.clone(), &row);
        rows.push(row);
    }
    drop(stream);
    let readable_covers =
        batch_readable_cover_notes_tx(tx, &space.space, auth, folders, &cover_ids, boundary)
            .await?;
    let mut items = Vec::with_capacity(rows.len());
    for row in rows {
        let ancestry = folders
            .load_ancestry_tx(tx, &scope.space_id, &row.folder_id, true)
            .await?;
        boundary.merge(auth.check_folder_read(&space.space, ancestry.project.as_ref())?);
        let cover = row
            .cover_note_id
            .as_ref()
            .filter(|note| readable_covers.contains(*note))
            .cloned();
        let child = folder_snapshot(space, auth, row, ancestry, cover)?;
        charge_metadata(&mut remaining, child.path.len())?;
        items.push(child);
    }
    let next = if has_more {
        items.last().map(|last| ChildFoldersCursor {
            scope: scope.clone(),
            folder: base.clone(),
            content,
            after: last.reference.folder_id.clone(),
            cut_seq,
        })
    } else {
        None
    };
    Ok(ChildFolders {
        items,
        next,
        cut_seq,
    })
}

async fn batch_readable_cover_notes_tx(
    tx: &mut BackendConn<'_>,
    space: &notarium_core::auth::Space,
    auth: &EngineAuthContext,
    folders: &mut FolderAncestryCache,
    cover_ids: &[NoteId],
    taint: &mut PendingTaint,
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
    let rows: Vec<(String, String)> = match tx {
        BackendConn::Sqlite(conn) => {
            let mut qb = sqlx::QueryBuilder::new(
                "SELECT n.note_id, n.parent_folder_id
                 FROM note_heads n
                 WHERE n.space_id = ",
            );
            qb.push_bind(space.id.as_str());
            qb.push(" AND n.lifecycle_state = 'active' AND n.doc_class = 'user-doc' AND n.note_id IN (");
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
            qb.build_query_as::<(String, String)>()
                .fetch_all(&mut **conn)
                .await
        }
        BackendConn::Postgres(conn) => {
            const PG_SQL: &str = "SELECT n.note_id, n.parent_folder_id
                FROM note_heads n
                WHERE n.space_id = $1 AND n.lifecycle_state = 'active' AND n.doc_class = 'user-doc' AND n.note_id = ANY($2)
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
    for (note_raw, parent_raw) in rows {
        let note_id = NoteId::parse(&note_raw)
            .map_err(|_| internal_not_committed("corrupt_cover_note", "invalid cover note_id"))?;
        let parent_folder_id = FolderId::parse(&parent_raw).map_err(|_| {
            internal_not_committed("corrupt_cover_parent", "invalid cover parent_folder_id")
        })?;
        parent_ids.push(parent_folder_id.clone());
        parsed.push((note_id, parent_folder_id));
    }
    folders.preload_batch_tx(tx, &space.id, &parent_ids).await?;

    let mut readable = BTreeSet::new();
    for (note_id, parent_folder_id) in parsed {
        let Some((facts, _)) = super::common::optional_read(
            folders
                .build_resource_facts_tx(
                    tx,
                    space,
                    &parent_folder_id,
                    DocClass::UserDoc,
                    None,
                    Some(note_id.clone()),
                    true,
                )
                .await,
        )?
        else {
            continue;
        };
        if let Ok(cover_taint) = auth.check_read(&facts) {
            taint.merge(cover_taint);
            readable.insert(note_id);
        }
    }
    Ok(readable)
}

enum PrefixWalk {
    Visible(Vec<FolderId>),
    HiddenAfter {
        matched: Vec<FolderId>,
        parent: FolderAncestryFacts,
    },
}

async fn walk_visible_prefix_tx(
    tx: &mut BackendConn<'_>,
    space: &SpaceRecord,
    auth: &EngineAuthContext,
    base: &FolderId,
    parts: &[(String, String)],
    folders: &mut FolderAncestryCache,
) -> Result<PrefixWalk, PortError> {
    let folded: Vec<_> = parts.iter().map(|(_, key)| key.as_str()).collect();
    let space_id = &space.scope.space_id;
    let matched = resolve_active_prefix_tx(tx, space_id, base, &folded, folders).await?;
    let mut prev = folders.load_ancestry_tx(tx, space_id, base, true).await?;
    let mut visible = Vec::with_capacity(matched.len());
    // Callers have authorized the base. Inspect matched prefixes in order so
    // the caller can apply the exact same authorization policy to a hidden
    // child as to a missing child under `prev`.
    for folder in matched {
        let ancestry = folders
            .load_ancestry_tx(tx, space_id, &folder, true)
            .await?;
        if auth
            .can_view_folder(&space.space, ancestry.project.as_ref())
            .is_err()
        {
            return Ok(PrefixWalk::HiddenAfter {
                matched: visible,
                parent: prev,
            });
        }
        visible.push(folder);
        prev = ancestry;
    }
    Ok(PrefixWalk::Visible(visible))
}

/// Resolve the longest active prefix in one query. Only the final snapshot
/// needs the display name, so keep the recursive rows to ancestry facts.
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
    #[derive(sqlx::FromRow)]
    struct PrefixRow {
        idx: i64,
        folder_id: String,
        parent_folder_id: String,
        slug: String,
        slug_fold: String,
        is_project: bool,
        cover_note_id: Option<String>,
        write_locked: bool,
        head_rev_id: String,
        updated_seq: i64,
    }
    let slug_count = folded_slugs.len() as i64;
    let raw: Vec<PrefixRow> = match tx {
        BackendConn::Sqlite(conn) => {
            let slugs_json = serde_json::to_string(folded_slugs)
                .map_err(|_| DomainError::validation(ValidationReason::InvalidState))?;
            sqlx::query_as(
                "WITH RECURSIVE walk(
                     idx, folder_id, parent_folder_id, slug, slug_fold, is_project,
                     cover_note_id, write_locked, head_rev_id, updated_seq
                 ) AS (
                     SELECT 0, f.folder_id, f.parent_folder_id, f.slug, f.slug_fold,
                            f.is_project <> 0, f.cover_note_id, f.write_lock_json IS NOT NULL,
                            f.head_rev_id, f.updated_seq
                     FROM folder_heads f
                     WHERE f.space_id = ?1
                       AND f.parent_folder_id = ?2
                       AND f.slug_fold = json_extract(?3, '$[0]')
                       AND f.lifecycle_state = 'active'
                       AND f.is_root = 0
                     UNION ALL
                     SELECT w.idx + 1, f.folder_id, f.parent_folder_id, f.slug, f.slug_fold,
                            f.is_project <> 0, f.cover_note_id, f.write_lock_json IS NOT NULL,
                            f.head_rev_id, f.updated_seq
                     FROM walk w
                     CROSS JOIN folder_heads f
                     WHERE w.idx + 1 < ?4
                       AND f.space_id = ?1
                       AND f.parent_folder_id = w.folder_id
                       AND f.slug_fold = json_extract(?3, '$[' || (w.idx + 1) || ']')
                       AND f.lifecycle_state = 'active'
                       AND f.is_root = 0
                 )
                 SELECT * FROM walk ORDER BY idx ASC",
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
                 idx, folder_id, parent_folder_id, slug, slug_fold, is_project,
                 cover_note_id, write_locked, head_rev_id, updated_seq
             ) AS (
                 SELECT 0::BIGINT, f.folder_id, f.parent_folder_id, f.slug, f.slug_fold,
                        f.is_project <> 0, f.cover_note_id, f.write_lock_json IS NOT NULL,
                        f.head_rev_id, f.updated_seq
                 FROM folder_heads f
                 WHERE f.space_id = $1
                   AND f.parent_folder_id = $2
                   AND f.slug_fold = ($3::text[])[1]
                   AND f.lifecycle_state = 'active'
                   AND f.is_root = 0
                 UNION ALL
                 SELECT w.idx + 1, f.folder_id, f.parent_folder_id, f.slug, f.slug_fold,
                        f.is_project <> 0, f.cover_note_id, f.write_lock_json IS NOT NULL,
                        f.head_rev_id, f.updated_seq
                 FROM walk w
                 JOIN folder_heads f
                   ON f.space_id = $1
                  AND f.parent_folder_id = w.folder_id
                  AND f.slug_fold = ($3::text[])[w.idx + 2]
                  AND f.lifecycle_state = 'active'
                  AND f.is_root = 0
                 WHERE w.idx + 1 < $4
             )
             SELECT * FROM walk ORDER BY idx ASC",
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
    for (expected_idx, row) in raw.into_iter().enumerate() {
        if row.idx != expected_idx as i64 {
            return Err(internal_not_committed(
                "corrupt_folder_prefix",
                "unexpected prefix order",
            ));
        }
        let folder_id = FolderId::parse(&row.folder_id)
            .map_err(|_| internal_not_committed("corrupt_folder_id", "invalid prefix folder_id"))?;
        let parent = FolderId::parse(&row.parent_folder_id).map_err(|_| {
            internal_not_committed("corrupt_parent_folder_id", "invalid prefix parent")
        })?;
        let cover_note = row
            .cover_note_id
            .as_deref()
            .map(NoteId::parse)
            .transpose()
            .map_err(|_| {
                internal_not_committed("corrupt_cover_note_id", "invalid prefix cover_note_id")
            })?;
        let head_rev_id = RevisionId::parse(&row.head_rev_id)
            .map_err(|_| internal_not_committed("corrupt_folder_rev_id", "invalid prefix rev"))?;
        folders.insert_preloaded_row(
            space_id.clone(),
            AncestryRow {
                folder_id: folder_id.clone(),
                parent_folder_id: Some(parent),
                is_root: false,
                is_project: row.is_project,
                slug: row.slug,
                slug_fold: row.slug_fold,
                write_locked: row.write_locked,
                lifecycle: Lifecycle::Active,
                cover_note,
                head_rev_id,
                updated_seq: Some(crate::codec::i64_to_space_seq(row.updated_seq)?),
            },
        );
        out.push(folder_id);
    }
    Ok(out)
}

fn folder_snapshot(
    space: &SpaceRecord,
    auth: &EngineAuthContext,
    row: FolderHeadRow,
    mut ancestry: FolderAncestryFacts,
    cover_note: Option<NoteId>,
) -> Result<FolderSnapshot, PortError> {
    let path =
        auth.visible_folder_path(&space.space.id, &ancestry.ancestors, &ancestry.folder_path)?;
    let visible = auth.visible_ancestor_count(&space.space.id, &ancestry.ancestors)?;
    let depth = ancestry.ancestors.len().saturating_sub(1) as u16;
    ancestry.ancestors.truncate(visible);
    ancestry.ancestor_revisions.truncate(visible);
    let project_meta = if row.is_project {
        let slug = row
            .project_slug
            .ok_or_else(|| DomainError::validation(ValidationReason::InvalidState))?;
        Some(notarium_core::ports::FolderProjectMeta {
            slug,
            archived: row.project_archived,
        })
    } else {
        None
    };
    Ok(FolderSnapshot {
        is_root: row.is_root,
        project_meta,
        depth,
        reference: FolderRef {
            space_id: space.scope.space_id.clone(),
            folder_id: row.folder_id,
        },
        history: space.scope.clone(),
        revision: row.head_rev_id,
        path,
        ancestor_folders: ancestry.ancestors,
        ancestor_revisions: ancestry.ancestor_revisions,
        name: row.display_name,
        parent: row.parent_folder_id.filter(|_| visible > 1),
        project: ancestry.project,
        cover_note,
    })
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
        .load_ancestry_tx(tx, &space.space.id, id, require_all_active)
        .await?;
    if !require_all_active && ancestry.folder_lifecycle == Lifecycle::Purged {
        return Err(DomainError::ResourceNotFound.into());
    }
    if base.is_some_and(|base| !ancestry.ancestors.contains(base)) {
        return Err(DomainError::ResourceNotFound.into());
    }
    let mut folder_taint = auth.check_folder_read(&space.space, ancestry.project.as_ref())?;
    let mut row = match load_folder_head_row(tx, &space.scope.space_id, id).await {
        Ok(row) => row,
        Err(err) => {
            folder_taint.discard();
            return Err(err);
        }
    };
    let readable = batch_readable_cover_notes_tx(
        tx,
        &space.space,
        auth,
        folders,
        row.cover_note_id.as_slice(),
        &mut folder_taint,
    )
    .await?;
    let cover_note = row
        .cover_note_id
        .take()
        .filter(|note| readable.contains(note));
    Ok((
        folder_snapshot(space, auth, row, ancestry, cover_note)?,
        folder_taint,
    ))
}

pub(super) async fn space_schema_snapshot(
    store: &CanonicalStore,
    ctx: SpaceContext,
    revision: Option<RevisionId>,
) -> Result<notarium_core::ports::SpaceSchemaSnapshot, PortError> {
    let scope = ctx.scope().clone();
    let auth = ctx.auth().clone();
    if !auth.spaces().contains_key(&scope.space_id) {
        return Err(DomainError::ResourceNotFound.into());
    }
    let (tx_result, boundary) = store
        .with_read_tx_budget(Some(&ctx.budget), |tx| {
            Box::pin(async move {
                let space = load_space_record(tx, &scope.space_id).await?;
                space.scope.check(&scope)?;
                let mut boundary = auth.check_space_boundary(&space.space)?;
                let inner = async {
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
                    boundary.merge(auth.check_folder_read(&space.space, facts.project.as_ref())?);
                    let loaded = match revision {
                        Some(rev) => {
                            super::common::load_space_schema_revision_tx(tx, &scope.space_id, &rev)
                                .await?
                                .ok_or(DomainError::ResourceNotFound)?
                        }
                        None => match load_current_space_schema_tx(tx, &scope.space_id).await? {
                            Some(schema) => schema,
                            None => {
                                return Ok(notarium_core::ports::SpaceSchemaSnapshot::default());
                            }
                        },
                    };
                    Ok(notarium_core::ports::SpaceSchemaSnapshot {
                        revision: Some(loaded.schema_revision),
                        fields: loaded.fields,
                    })
                }
                .await;
                Ok((inner, boundary))
            })
        })
        .await?;
    boundary.finish_boundary(ctx.auth(), tx_result)
}

pub(super) async fn ensure(
    store: &CanonicalStore,
    mut ctx: SpaceContext,
    request: Mutation<EnsureFolderPath>,
) -> Result<notarium_core::ports::EnsuredFolder, PortError> {
    super::common::validate_mutation_identity(&ctx, &request.identity)?;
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
    let hash = format!("{}\0{}", base.as_str(), request.input.path);
    let idemp = derive_command_identity_spec(
        &ctx,
        &request.identity,
        "ensure_folder_path",
        hash.as_bytes(),
    )
    .with_policy(
        ctx.auth(),
        ReplayPolicy::Documents(vec![ReplayResource::EnsureFolder(base.clone())]),
    );
    let base_cl = base.clone();
    let parts_cl = parts.clone();
    let auth_cl = ctx.auth().clone();
    match deadline
        .prepare(&budget, || {
            super::notes::preflight_or_replay_tx::<StoredCommittedFolderRefV1, _, _>(
                store,
                &ctx,
                &idemp,
                move |tx, live| {
                    Box::pin(async move {
                        authorize_existing_folder_ensure_tx(
                            tx, &live, &auth_cl, &base_cl, &parts_cl,
                        )
                        .await
                    })
                },
            )
        })
        .await?
    {
        super::notes::PreflightOrReplay::Replayed(replay) => {
            return Ok(notarium_core::ports::EnsuredFolder {
                folder: replay.value,
                created: true,
            });
        }
        super::notes::PreflightOrReplay::Proceed(Some(found)) => {
            return Ok(notarium_core::ports::EnsuredFolder {
                folder: found,
                created: false,
            });
        }
        super::notes::PreflightOrReplay::Proceed(None) => {}
    }
    ctx.budget.remaining = deadline.remaining(&budget)?;

    let idemp_conflict = idemp.clone();
    let intent = {
        let scope = space.scope.clone();
        let auth = ctx.auth().clone();
        let base = base.clone();
        let parts = parts.clone();
        PreparedWriteIntent {
            scope: space.scope.clone(),
            active_epoch: space.active_epoch,
            idempotency: Some(idemp),
            source_note_ids: Vec::new(),
            staged_bytes: 0,
            required_semantic_cut: None,
            execute: Box::new(move |tx, item| {
                Box::pin(async move {
                    let live = load_space_record(tx, &scope.space_id).await?;
                    live.scope.check(&scope)?;
                    auth.authorize_space_write(&live.space)?;
                    let class = auth.folder_mutation_class(&scope.space_id)?;
                    let mut folders = FolderAncestryCache::default();
                    let (mut folder, existing_count) = resolve_unconfirmed_suffix_tx(
                        tx,
                        &live,
                        &auth,
                        &mut folders,
                        &base,
                        &parts,
                        class,
                        false,
                        false,
                    )
                    .await?;
                    let missing = &parts[existing_count..];
                    authorize_folder_write_tx(tx, &live, &auth, &mut folders, &folder, class)
                        .await?;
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

                    let (first, last) = item.preview_seq_range(missing.len() as u64)?;
                    let mut events = Vec::with_capacity(missing.len());
                    let now = now_utc_timestamp()?;
                    let run = extract_agent_run_from_auth(&auth);
                    for (slug, folded) in missing {
                        let id = FolderId::from_bytes(ordered_id_16()?);
                        let seq = item.alloc_next_seq()?;
                        events.push(
                            insert_child(
                                tx, &live, &auth, &folder, &id, slug, folded, seq, last, now, None,
                                false,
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
        Ok(result) => Ok(notarium_core::ports::EnsuredFolder {
            folder: result.value,
            created: true,
        }),
        Err(PortError::Domain(DomainError::PathConflict { .. })) => {
            ctx.budget.remaining = deadline.remaining(&budget)?;
            let base_cl = base.clone();
            let parts_cl = parts.clone();
            let auth_cl = ctx.auth().clone();
            match deadline
                .prepare(&budget, || {
                    super::notes::preflight_or_replay_tx::<StoredCommittedFolderRefV1, _, _>(
                        store,
                        &ctx,
                        &idemp_conflict,
                        move |tx, live| {
                            Box::pin(async move {
                                authorize_existing_folder_ensure_tx(
                                    tx, &live, &auth_cl, &base_cl, &parts_cl,
                                )
                                .await
                            })
                        },
                    )
                })
                .await?
            {
                super::notes::PreflightOrReplay::Replayed(replay) => {
                    Ok(notarium_core::ports::EnsuredFolder {
                        folder: replay.value,
                        created: true,
                    })
                }
                super::notes::PreflightOrReplay::Proceed(Some(folder)) => {
                    Ok(notarium_core::ports::EnsuredFolder {
                        folder,
                        created: false,
                    })
                }
                super::notes::PreflightOrReplay::Proceed(None) => {
                    Err(DomainError::ResourceNotFound.into())
                }
            }
        }
        Err(err) => Err(err),
    }
}

async fn authorize_existing_folder_ensure_tx(
    tx: &mut BackendConn<'_>,
    space: &SpaceRecord,
    auth: &EngineAuthContext,
    base: &FolderId,
    parts: &[(String, String)],
) -> Result<Option<FolderRef>, PortError> {
    auth.authorize_space_write(&space.space)?;
    let class = auth.folder_mutation_class(&space.scope.space_id)?;
    let mut folders = FolderAncestryCache::default();
    let (folder, matched) = resolve_unconfirmed_suffix_tx(
        tx,
        space,
        auth,
        &mut folders,
        base,
        parts,
        class,
        false,
        false,
    )
    .await?;
    if matched != parts.len() {
        return Ok(None);
    }
    authorize_folder_write_tx(tx, space, auth, &mut folders, &folder, class).await?;
    Ok(Some(FolderRef {
        space_id: space.scope.space_id.clone(),
        folder_id: folder,
    }))
}

fn is_valid_ability_container_child(
    space: &SpaceRecord,
    auth: &EngineAuthContext,
    parent: &FolderId,
    parent_ancestry: &FolderAncestryFacts,
    folded: &str,
) -> bool {
    if parent == &space.root_folder_id
        && folded == ABILITIES_FOLDER_SLUG
        && auth.can_access_space_wide(&space.space.id)
    {
        return true;
    }
    space.space.kind != SpaceKind::Instance
        && parent_ancestry.project.as_ref() == Some(parent)
        && folded == project_abilities_folder_slug(parent == &space.root_folder_id)
}

#[allow(clippy::too_many_arguments)]
fn resolve_missing_folder_write_class(
    space: &SpaceRecord,
    auth: &EngineAuthContext,
    parent: &FolderId,
    parent_ancestry: &FolderAncestryFacts,
    missing: &[(String, String)],
    total_parts_len: usize,
    note_class: DocClass,
    is_create: bool,
) -> Result<DocClass, DomainError> {
    match auth.folder_mutation_class(&space.scope.space_id) {
        Ok(class) => Ok(class),
        Err(DomainError::SpaceReadOnly)
            if is_create
                && note_class == DocClass::Skill
                && total_parts_len == 1
                && missing.len() == 1
                && is_valid_ability_container_child(
                    space,
                    auth,
                    parent,
                    parent_ancestry,
                    &missing[0].1,
                )
                && auth.authorize_ability_mutation().is_ok() =>
        {
            Ok(DocClass::Skill)
        }
        Err(err) => Err(err),
    }
}

#[allow(clippy::too_many_arguments)]
async fn preflight_ensure_suffix_base_tx(
    tx: &mut BackendConn<'_>,
    space: &SpaceRecord,
    auth: &EngineAuthContext,
    folders: &mut FolderAncestryCache,
    base: &FolderId,
    parts: &[(String, String)],
    write_class: DocClass,
    for_note: bool,
    is_create: bool,
) -> Result<FolderAncestryFacts, PortError> {
    let base_ancestry = folders
        .load_ancestry_tx(tx, &space.space.id, base, true)
        .await?;
    auth.can_view_folder(&space.space, base_ancestry.project.as_ref())?;
    let base_facts = if for_note {
        let mut note_ancestry = base_ancestry.clone();
        // `EnsureSuffix` always places the note in a strict child of `base`.
        note_ancestry.is_root_child = false;
        note_ancestry
            .for_resource_scope(&space.space, write_class, false, None)
            .0
    } else {
        base_ancestry.for_folder(&space.space, write_class)
    };
    auth.authorize_direct_write(&base_facts, &base_facts)?;
    if base_ancestry.ancestors.len().saturating_sub(1) + parts.len() > MAX_FOLDER_DEPTH {
        return Err(DomainError::validation(ValidationReason::InvalidPathComponent).into());
    }
    if base == &space.root_folder_id
        && let Some((_, first)) = parts.first()
    {
        match FolderName::classify(first) {
            FolderName::Notarium => {
                return Err(DomainError::validation(ValidationReason::InvalidPathComponent).into());
            }
            FolderName::Abilities if !auth.can_access_space_wide(&space.space.id) => {
                if for_note {
                    auth.folder_mutation_class(&space.scope.space_id)?;
                }
                return Err(DomainError::ResourceNotFound.into());
            }
            FolderName::ProjectAbilities
                if space.space.kind == SpaceKind::Instance
                    || base_ancestry.project.as_ref() != Some(&space.root_folder_id) =>
            {
                let create_project_abilities =
                    for_note && is_create && write_class == DocClass::Skill && parts.len() == 1;
                check_new_child(space, auth, base, first, create_project_abilities)?;
                return Err(DomainError::validation(ValidationReason::InvalidState).into());
            }
            _ => {}
        }
    }
    Ok(base_ancestry)
}

#[derive(Clone, Copy)]
struct SuffixWritePolicy {
    for_note: bool,
    write_class: DocClass,
    is_create: bool,
    confirmed_create: bool,
}

#[allow(clippy::too_many_arguments)]
async fn resolve_unconfirmed_suffix_tx(
    tx: &mut BackendConn<'_>,
    space: &SpaceRecord,
    auth: &EngineAuthContext,
    folders: &mut FolderAncestryCache,
    base: &FolderId,
    parts: &[(String, String)],
    write_class: DocClass,
    for_note: bool,
    is_create: bool,
) -> Result<(FolderId, usize), PortError> {
    preflight_ensure_suffix_base_tx(
        tx,
        space,
        auth,
        folders,
        base,
        parts,
        write_class,
        for_note,
        is_create,
    )
    .await?;
    existing_prefix_tx(
        tx,
        space,
        auth,
        folders,
        base.clone(),
        parts,
        None,
        SuffixWritePolicy {
            for_note,
            write_class,
            is_create,
            confirmed_create: false,
        },
    )
    .await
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

#[allow(clippy::too_many_arguments)]
async fn existing_prefix_tx(
    tx: &mut BackendConn<'_>,
    space: &SpaceRecord,
    auth: &EngineAuthContext,
    folders: &mut FolderAncestryCache,
    parent: FolderId,
    parts: &[(String, String)],
    confirmation: Option<ContentDigest>,
    policy: SuffixWritePolicy,
) -> Result<(FolderId, usize), PortError> {
    let base_ancestry = folders
        .load_ancestry_tx(tx, &space.space.id, &parent, true)
        .await?;
    auth.can_view_folder(&space.space, base_ancestry.project.as_ref())?;
    let mut matched = match walk_visible_prefix_tx(tx, space, auth, &parent, parts, folders).await?
    {
        PrefixWalk::Visible(matched) => matched,
        PrefixWalk::HiddenAfter {
            matched,
            parent: parent_ancestry,
        } => {
            let nearest = matched.last().unwrap_or(&parent);
            let remaining = &parts[matched.len()..];
            if parent_ancestry.write_locked {
                if policy.for_note {
                    authorize_missing_note_folders_tx(
                        tx,
                        space,
                        auth,
                        folders,
                        nearest,
                        remaining,
                        parts.len(),
                        policy.write_class,
                        policy.is_create,
                        policy.confirmed_create,
                    )
                    .await?;
                    return Err(DomainError::ResourceNotFound.into());
                }
                return Err(DomainError::SpaceReadOnly.into());
            }
            if policy.for_note && !policy.confirmed_create {
                resolve_missing_folder_write_class(
                    space,
                    auth,
                    nearest,
                    &parent_ancestry,
                    remaining,
                    parts.len(),
                    policy.write_class,
                    policy.is_create,
                )?;
            }
            return Err(DomainError::ResourceNotFound.into());
        }
    };
    if let Some(confirmation) = confirmation {
        for folder in &matched {
            let head = folders
                .cached_row(&space.scope.space_id, folder)
                .ok_or(DomainError::ResourceNotFound)?;
            let revision = read_immutable_revision_tx(
                tx,
                &space.scope,
                "folder",
                folder.as_str(),
                SpaceSeq::MAX,
            )
            .await?;
            if !revision.is_some_and(|revision| {
                revision.revision_id == head.head_rev_id
                    && matches!(revision.metadata.payload, RevisionMetadataPayload::Folder(folder)
                        if folder.confirmation == Some(confirmation))
            }) {
                return Err(DomainError::RevisionConflict {
                    current: head.head_rev_id.clone(),
                    lineage: None,
                }
                .into());
            }
        }
    }
    let count = matched.len();
    Ok((matched.pop().unwrap_or(parent), count))
}

async fn verify_confirmed_anchor_tx(
    tx: &mut BackendConn<'_>,
    space: &SpaceRecord,
    auth: &EngineAuthContext,
    folders: &mut FolderAncestryCache,
    step: &ConfirmedChatStep,
    parts: &[(String, String)],
) -> Result<(FolderId, ContentDigest), PortError> {
    let approved = step.destination().ok_or_else(invalid_destination)?;
    let id = &approved.anchor.folder_id;
    let ancestry = folders
        .load_ancestry_tx(tx, &space.space.id, id, true)
        .await?;
    auth.can_view_folder(&space.space, ancestry.project.as_ref())?;
    // Create links use the owner's full read authority, but placement remains
    // limited to the project selected when the draft was prepared.
    if step.witness().effect_kind().is_create() && ancestry.project != approved.anchor_project {
        return Err(DomainError::ResourceNotFound.into());
    }
    let visible = auth.visible_ancestor_count(&space.space.id, &ancestry.ancestors)?;
    let path =
        auth.visible_folder_path(&space.space.id, &ancestry.ancestors, &ancestry.folder_path)?;
    let current = ancestry
        .ancestor_revisions
        .first()
        .ok_or(DomainError::ResourceNotFound)?;
    // An ordinary proposal must not leave the approved root project by
    // creating a Space-level ability directory as a missing suffix.
    if id == &space.root_folder_id
        && ancestry.project.is_some()
        && parts
            .first()
            .is_some_and(|(_, key)| key == ABILITIES_FOLDER_SLUG)
    {
        return Err(invalid_destination());
    }
    if current != &approved.anchor_revision
        || ancestry.project != approved.anchor_project
        || path != approved.anchor_path
        || ancestry.ancestors[..visible] != approved.anchor_ancestors
        || ancestry.ancestor_revisions[..visible] != approved.anchor_ancestor_revisions
    {
        return Err(DomainError::RevisionConflict {
            current: current.clone(),
            lineage: None,
        }
        .into());
    }
    Ok((id.clone(), confirmation_marker(step)))
}

async fn confirmed_prefix_tx(
    tx: &mut BackendConn<'_>,
    space: &SpaceRecord,
    auth: &EngineAuthContext,
    folders: &mut FolderAncestryCache,
    step: &ConfirmedChatStep,
    parts: &[(String, String)],
) -> Result<(FolderId, usize), PortError> {
    let (id, marker) = verify_confirmed_anchor_tx(tx, space, auth, folders, step, parts).await?;
    if parts.is_empty() {
        return Ok((id, 0));
    }
    let is_create = step.witness().effect_kind().is_create();
    existing_prefix_tx(
        tx,
        space,
        auth,
        folders,
        id,
        parts,
        Some(marker),
        SuffixWritePolicy {
            for_note: true,
            write_class: DocClass::UserDoc,
            is_create,
            confirmed_create: is_create,
        },
    )
    .await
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
    confirmation: Option<ContentDigest>,
    create_project_abilities: bool,
}

impl PlannedNoteDestination {
    pub(super) fn existing(folder: FolderId) -> Self {
        Self {
            nearest_folder: folder,
            missing: Vec::new(),
            confirmation: None,
            create_project_abilities: false,
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn authorize_missing_note_folders_tx(
    tx: &mut BackendConn<'_>,
    space: &SpaceRecord,
    auth: &EngineAuthContext,
    folders: &mut FolderAncestryCache,
    nearest_folder: &FolderId,
    missing: &[(String, String)],
    total_parts_len: usize,
    note_class: DocClass,
    is_create: bool,
    confirmed_create: bool,
) -> Result<bool, PortError> {
    let create_project_abilities = is_create
        && note_class == DocClass::Skill
        && nearest_folder == &space.root_folder_id
        && matches!(missing, [(_, key)] if FolderName::classify(key) == FolderName::ProjectAbilities);
    if missing.is_empty() {
        return Ok(create_project_abilities);
    }
    check_new_child(
        space,
        auth,
        nearest_folder,
        &missing[0].1,
        create_project_abilities,
    )?;
    let nearest_ancestry = folders
        .load_ancestry_tx(tx, &space.space.id, nearest_folder, true)
        .await?;
    let folder_class = if confirmed_create {
        DocClass::UserDoc
    } else {
        resolve_missing_folder_write_class(
            space,
            auth,
            nearest_folder,
            &nearest_ancestry,
            missing,
            total_parts_len,
            note_class,
            is_create,
        )?
    };
    let facts = nearest_ancestry.for_folder(&space.space, folder_class);
    auth.authorize_direct_write(&facts, &facts)?;
    if create_project_abilities && nearest_ancestry.project.as_ref() != Some(&space.root_folder_id)
    {
        return Err(DomainError::validation(ValidationReason::InvalidState).into());
    }
    if nearest_ancestry.ancestors.len().saturating_sub(1) + missing.len() > MAX_FOLDER_DEPTH {
        return Err(DomainError::validation(ValidationReason::InvalidPathComponent).into());
    }
    Ok(create_project_abilities)
}

pub(super) enum VerifiedDestinationBase {
    Unconfirmed,
    Confirmed {
        anchor: FolderId,
        marker: ContentDigest,
    },
}

/// Phase A of note-destination planning (zero suffix descent): validates base
/// folder write authority, depth, reserved root children, and confirmed anchor
/// invariants once per transaction.
#[allow(clippy::too_many_arguments)]
pub(super) async fn preflight_destination_base_tx(
    tx: &mut BackendConn<'_>,
    space: &SpaceRecord,
    auth: &EngineAuthContext,
    folders: &mut FolderAncestryCache,
    destination: &ResolvedNoteDestination,
    confirmed: Option<&ConfirmedChatStep>,
    note_class: DocClass,
    is_create: bool,
) -> Result<VerifiedDestinationBase, PortError> {
    auth.authorize_space_write(&space.space)?;
    if let Some(step) = confirmed {
        let approved = step.destination().ok_or_else(invalid_destination)?;
        let parts = match destination {
            ResolvedNoteDestination::Existing(_) => components(&approved.missing_suffix)?,
            ResolvedNoteDestination::EnsureSuffix { parts, .. } => parts.clone(),
        };
        let (anchor, marker) =
            verify_confirmed_anchor_tx(tx, space, auth, folders, step, &parts).await?;
        if let ResolvedNoteDestination::Existing(parent) = destination
            && parts.is_empty()
            && &anchor != parent
        {
            return Err(DomainError::ResourceNotFound.into());
        }
        return Ok(VerifiedDestinationBase::Confirmed { anchor, marker });
    }
    if let ResolvedNoteDestination::EnsureSuffix { base, parts, .. } = destination {
        preflight_ensure_suffix_base_tx(
            tx, space, auth, folders, base, parts, note_class, true, is_create,
        )
        .await?;
    }
    Ok(VerifiedDestinationBase::Unconfirmed)
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn plan_note_destination_tx(
    tx: &mut BackendConn<'_>,
    space: &SpaceRecord,
    auth: &EngineAuthContext,
    folders: &mut FolderAncestryCache,
    destination: &ResolvedNoteDestination,
    verified_base: Option<VerifiedDestinationBase>,
    confirmed: Option<&ConfirmedChatStep>,
    note_class: DocClass,
    is_create: bool,
) -> Result<PlannedNoteDestination, PortError> {
    let verified = match verified_base {
        Some(v) => v,
        None => {
            preflight_destination_base_tx(
                tx,
                space,
                auth,
                folders,
                destination,
                confirmed,
                note_class,
                is_create,
            )
            .await?
        }
    };
    let confirmed_create = confirmed.is_some() && is_create;
    let policy = SuffixWritePolicy {
        for_note: true,
        write_class: note_class,
        is_create,
        confirmed_create,
    };
    let (nearest_folder, missing, total_parts_len, confirmation) = match (destination, verified) {
        (
            ResolvedNoteDestination::Existing(parent),
            VerifiedDestinationBase::Confirmed { anchor, marker },
        ) => {
            let step = confirmed.ok_or_else(invalid_destination)?;
            let approved = step.destination().ok_or_else(invalid_destination)?;
            let parts = components(&approved.missing_suffix)?;
            if !parts.is_empty() {
                let (folder, matched) = existing_prefix_tx(
                    tx,
                    space,
                    auth,
                    folders,
                    anchor,
                    &parts,
                    Some(marker),
                    policy,
                )
                .await?;
                if matched != parts.len() || &folder != parent {
                    return Err(DomainError::ResourceNotFound.into());
                }
            } else if &anchor != parent {
                return Err(DomainError::ResourceNotFound.into());
            }
            (parent.clone(), Vec::new(), 0, None)
        }
        (ResolvedNoteDestination::Existing(parent), VerifiedDestinationBase::Unconfirmed) => {
            (parent.clone(), Vec::new(), 0, None)
        }
        (
            ResolvedNoteDestination::EnsureSuffix { parts, .. },
            VerifiedDestinationBase::Confirmed { anchor, marker },
        ) => {
            let (folder, count) = existing_prefix_tx(
                tx,
                space,
                auth,
                folders,
                anchor,
                parts,
                Some(marker),
                policy,
            )
            .await?;
            (folder, parts[count..].to_vec(), parts.len(), Some(marker))
        }
        (
            ResolvedNoteDestination::EnsureSuffix { base, parts, .. },
            VerifiedDestinationBase::Unconfirmed,
        ) => {
            let (folder, count) =
                existing_prefix_tx(tx, space, auth, folders, base.clone(), parts, None, policy)
                    .await?;
            (folder, parts[count..].to_vec(), parts.len(), None)
        }
    };
    let create_project_abilities = authorize_missing_note_folders_tx(
        tx,
        space,
        auth,
        folders,
        &nearest_folder,
        &missing,
        total_parts_len,
        note_class,
        is_create,
        confirmed_create,
    )
    .await?;
    Ok(PlannedNoteDestination {
        nearest_folder,
        missing,
        confirmation,
        create_project_abilities,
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
                planned.create_project_abilities,
            )
            .await?,
        );
        folder = id;
    }
    Ok((folder, events))
}

fn check_new_child(
    space: &SpaceRecord,
    auth: &EngineAuthContext,
    parent: &FolderId,
    folded: &str,
    create_project_abilities: bool,
) -> Result<(), PortError> {
    if parent != &space.root_folder_id {
        return Ok(());
    }
    match FolderName::classify(folded) {
        FolderName::Abilities if !auth.can_access_space_wide(&space.space.id) => {
            Err(DomainError::ResourceNotFound.into())
        }
        FolderName::ProjectAbilities
            if create_project_abilities && space.space.kind != SpaceKind::Instance =>
        {
            auth.authorize_ability_mutation().map_err(Into::into)
        }
        FolderName::ProjectAbilities | FolderName::Notarium => {
            Err(DomainError::validation(ValidationReason::InvalidPathComponent).into())
        }
        _ => Ok(()),
    }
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
    create_project_abilities: bool,
) -> Result<BatchEventDraft, PortError> {
    try_insert_child(
        tx,
        space,
        auth,
        parent,
        id,
        slug,
        folded,
        seq,
        visibility,
        now,
        confirmation,
        create_project_abilities,
    )
    .await?
    .ok_or_else(|| internal_not_committed("insert_ensured_folder", "active sibling exists"))
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn try_insert_child(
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
    create_project_abilities: bool,
) -> Result<Option<BatchEventDraft>, PortError> {
    check_new_child(space, auth, parent, folded, create_project_abilities)?;
    // The physical leaf becomes the new folder's display name.
    notarium_syntax::ability::validate_project_display_name(slug)?;
    let revision = new_revision_id()?;
    let (sec, nsec) = encode_timestamp_parts(now);
    let scope = &space.scope;
    let sql = "INSERT INTO folder_heads (
        space_id, folder_id, parent_folder_id, is_root, slug, slug_fold, display_name,
        is_project, lifecycle_state, rev_seq, head_rev_id, created_seq, updated_seq,
        updated_at_sec, updated_at_nsec
    ) VALUES ($1, $2, $3, 0, $4, $5, $4, 0, 'active', $6, $7, $6, $8, $9, $10)
      ON CONFLICT (space_id, parent_folder_id, slug_fold)
      WHERE lifecycle_state = 'active' AND is_root = 0 DO NOTHING";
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
                .rows_affected()
        };
    }
    let inserted = match tx {
        BackendConn::Sqlite(conn) => insert!(&mut **conn),
        BackendConn::Postgres(conn) => insert!(&mut **conn),
    };
    if inserted == 0 {
        return Ok(None);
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
            project_archived: false,
            root_project_display_name: None,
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
    Ok(Some(BatchEventDraft {
        space_seq: seq,
        entity_type: "folder".to_owned(),
        entity_id: id.as_str().to_owned(),
        op_kind: "create".to_owned(),
        rev_id: revision,
        lifecycle: Lifecycle::Active,
        doc_class: None,
    }))
}

const OWN_FOLDER_CUT_CHANGED_SQLITE: &str = "WITH RECURSIVE own(folder_id) AS MATERIALIZED (
        SELECT CAST($3 AS TEXT)
        UNION ALL
        SELECT f.folder_id
        FROM own o
        CROSS JOIN folder_heads f
          ON f.space_id=$1 AND f.parent_folder_id=o.folder_id
        WHERE f.lifecycle_state IN ('active', 'trashed')
          AND f.is_project=0
          AND NOT ($4 AND f.parent_folder_id=$3 AND f.slug_fold=$5)
    ),
    direct AS MATERIALIZED (
        SELECT 1 FROM own o
        CROSS JOIN folder_heads f
          ON f.space_id=$1 AND f.folder_id=o.folder_id
        WHERE f.updated_seq>$2
        UNION ALL
        SELECT 1 FROM own o
        CROSS JOIN folder_aliases a
          ON a.space_id=$1 AND a.old_parent_folder_id=o.folder_id
        CROSS JOIN folder_heads f
          ON f.space_id=$1 AND f.folder_id=a.target_folder_id
        WHERE a.created_seq>$2
          AND NOT ($4 AND a.old_parent_folder_id=$3 AND a.old_slug_fold=$5)
          AND f.is_project=0
        LIMIT 1
    ),
    gate AS (
        SELECT 1 WHERE NOT EXISTS (SELECT 1 FROM direct)
    ),
    touched(folder_id, mark_seq, alias_seq) AS (
        SELECT f.folder_id, f.project_marked_seq, CAST(NULL AS BIGINT)
        FROM gate
        CROSS JOIN own o
        CROSS JOIN folder_heads f INDEXED BY idx_folder_heads_parent_updated
          ON f.space_id=$1 AND f.parent_folder_id=o.folder_id
        WHERE f.updated_seq>$2 AND f.is_project=1
          AND f.project_marked_seq>$2 AND f.project_marked_seq>f.created_seq
        UNION ALL
        SELECT a.target_folder_id, f.project_marked_seq, a.created_seq
        FROM gate
        CROSS JOIN own o
        CROSS JOIN folder_aliases a
          ON a.space_id=$1 AND a.old_parent_folder_id=o.folder_id
        CROSS JOIN folder_heads f
          ON f.space_id=$1 AND f.folder_id=a.target_folder_id
        WHERE a.created_seq>$2 AND f.is_project=1
          AND f.project_marked_seq>$2 AND f.project_marked_seq>f.created_seq
          AND NOT ($4 AND a.old_parent_folder_id=$3 AND a.old_slug_fold=$5)
    )
    SELECT CAST(NULL AS TEXT) AS folder_id,
           CAST(NULL AS BIGINT) AS mark_seq,
           CAST(NULL AS BIGINT) AS min_alias_seq
    FROM direct
    UNION ALL
    SELECT t.folder_id, MIN(t.mark_seq) AS mark_seq, MIN(t.alias_seq) AS min_alias_seq
    FROM touched t
    GROUP BY t.folder_id";

const OWN_FOLDER_CUT_CHANGED_PG: &str = "WITH RECURSIVE own(folder_id) AS MATERIALIZED (
        SELECT CAST($3 AS TEXT)
        UNION ALL
        SELECT f.folder_id
        FROM own o
        CROSS JOIN LATERAL (
            SELECT f.folder_id
            FROM folder_heads f
            WHERE f.space_id=$1 AND f.parent_folder_id=o.folder_id
              AND f.lifecycle_state IN ('active', 'trashed')
              AND f.is_project=0
              AND NOT ($4 AND f.parent_folder_id=$3 AND f.slug_fold=$5)
            OFFSET 0
        ) f
    ),
    direct AS MATERIALIZED (
        SELECT 1 FROM own o
        CROSS JOIN LATERAL (
            SELECT 1
            FROM folder_heads f
            WHERE f.space_id=$1 AND f.folder_id=o.folder_id
              AND f.updated_seq>$2
            OFFSET 0
        ) hit
        UNION ALL
        SELECT 1 FROM own o
        CROSS JOIN LATERAL (
            SELECT 1
            FROM folder_aliases a
            JOIN folder_heads f
              ON f.space_id=$1 AND f.folder_id=a.target_folder_id
            WHERE a.space_id=$1 AND a.old_parent_folder_id=o.folder_id
              AND a.created_seq>$2
              AND NOT ($4 AND a.old_parent_folder_id=$3 AND a.old_slug_fold=$5)
              AND f.is_project=0
            OFFSET 0
        ) hit
        LIMIT 1
    ),
    touched(folder_id, mark_seq, alias_seq) AS (
        SELECT f.folder_id, f.project_marked_seq, CAST(NULL AS BIGINT)
        FROM own o
        CROSS JOIN LATERAL (
            SELECT f.folder_id, f.project_marked_seq
            FROM folder_heads f
            WHERE f.space_id=$1 AND f.parent_folder_id=o.folder_id
              AND f.updated_seq>$2 AND f.is_project=1
              AND f.project_marked_seq>$2 AND f.project_marked_seq>f.created_seq
            OFFSET 0
        ) f
        UNION ALL
        SELECT a.target_folder_id, a.project_marked_seq, a.created_seq
        FROM own o
        CROSS JOIN LATERAL (
            SELECT a.target_folder_id, f.project_marked_seq, a.created_seq
            FROM folder_aliases a
            JOIN folder_heads f
              ON f.space_id=$1 AND f.folder_id=a.target_folder_id
            WHERE a.space_id=$1 AND a.old_parent_folder_id=o.folder_id
              AND a.created_seq>$2 AND f.is_project=1
              AND f.project_marked_seq>$2 AND f.project_marked_seq>f.created_seq
              AND NOT ($4 AND a.old_parent_folder_id=$3 AND a.old_slug_fold=$5)
            OFFSET 0
        ) a
    )
    SELECT CAST(NULL AS TEXT) AS folder_id,
           CAST(NULL AS BIGINT) AS mark_seq,
           CAST(NULL AS BIGINT) AS min_alias_seq
    FROM direct
    UNION ALL
    SELECT t.folder_id, MIN(t.mark_seq) AS mark_seq, MIN(t.alias_seq) AS min_alias_seq
    FROM touched t
    WHERE NOT EXISTS (SELECT 1 FROM direct)
    GROUP BY t.folder_id";

const CHILD_FOLDERS_CUT_PINNED_SQLITE: &str = "WITH direct AS MATERIALIZED (
        SELECT 1 FROM folder_heads f INDEXED BY idx_folder_heads_parent_updated
        WHERE f.space_id=$1 AND f.parent_folder_id=$2 AND f.updated_seq>$3
          AND ($4 OR f.slug_fold<>$5)
          AND f.is_project=0
        UNION ALL
        SELECT 1 FROM folder_aliases a CROSS JOIN folder_heads f
          ON f.space_id=a.space_id AND f.folder_id=a.target_folder_id
        WHERE a.space_id=$1 AND a.old_parent_folder_id=$2 AND a.created_seq>$3
          AND ($4 OR a.old_slug_fold<>$5)
          AND f.is_project=0
        LIMIT 1
    ),
    gate AS (
        SELECT 1 WHERE NOT EXISTS (SELECT 1 FROM direct)
    )
    SELECT CAST(NULL AS TEXT) AS folder_id,
           CAST(NULL AS BIGINT) AS mark_seq,
           CAST(NULL AS BIGINT) AS min_alias_seq
    FROM direct
    UNION ALL
    SELECT u.folder_id, MIN(u.mark_seq) AS mark_seq, MIN(u.alias_seq) AS min_alias_seq
    FROM (
        SELECT f.folder_id, f.project_marked_seq AS mark_seq, CAST(NULL AS BIGINT) AS alias_seq
        FROM gate
        CROSS JOIN folder_heads f INDEXED BY idx_folder_heads_parent_updated
        WHERE f.space_id=$1 AND f.parent_folder_id=$2 AND f.updated_seq>$3
          AND ($4 OR f.slug_fold<>$5)
          AND f.is_project=1
          AND f.project_marked_seq>$3 AND f.project_marked_seq>f.created_seq
        UNION ALL
        SELECT a.target_folder_id, f.project_marked_seq AS mark_seq, a.created_seq AS alias_seq
        FROM gate
        CROSS JOIN folder_aliases a
        CROSS JOIN folder_heads f
          ON f.space_id=a.space_id AND f.folder_id=a.target_folder_id
        WHERE a.space_id=$1 AND a.old_parent_folder_id=$2 AND a.created_seq>$3
          AND ($4 OR a.old_slug_fold<>$5)
          AND f.is_project=1
          AND f.project_marked_seq>$3 AND f.project_marked_seq>f.created_seq
    ) u
    GROUP BY u.folder_id";

const CHILD_FOLDERS_CUT_PINNED_PG: &str = "WITH direct AS MATERIALIZED (
        SELECT 1 FROM folder_heads f
        WHERE f.space_id=$1 AND f.parent_folder_id=$2 AND f.updated_seq>$3
          AND ($4 OR f.slug_fold<>$5)
          AND f.is_project=0
        UNION ALL
        SELECT 1 FROM folder_aliases a JOIN folder_heads f
          ON f.space_id=a.space_id AND f.folder_id=a.target_folder_id
        WHERE a.space_id=$1 AND a.old_parent_folder_id=$2 AND a.created_seq>$3
          AND ($4 OR a.old_slug_fold<>$5)
          AND f.is_project=0
        LIMIT 1
    )
    SELECT CAST(NULL AS TEXT) AS folder_id,
           CAST(NULL AS BIGINT) AS mark_seq,
           CAST(NULL AS BIGINT) AS min_alias_seq
    FROM direct
    UNION ALL
    SELECT u.folder_id, MIN(u.mark_seq) AS mark_seq, MIN(u.alias_seq) AS min_alias_seq
    FROM (
        SELECT f.folder_id, f.project_marked_seq AS mark_seq, CAST(NULL AS BIGINT) AS alias_seq
        FROM folder_heads f
        WHERE f.space_id=$1 AND f.parent_folder_id=$2 AND f.updated_seq>$3
          AND ($4 OR f.slug_fold<>$5)
          AND f.is_project=1
          AND f.project_marked_seq>$3 AND f.project_marked_seq>f.created_seq
        UNION ALL
        SELECT a.target_folder_id, f.project_marked_seq AS mark_seq, a.created_seq AS alias_seq
        FROM folder_aliases a JOIN folder_heads f
          ON f.space_id=a.space_id AND f.folder_id=a.target_folder_id
        WHERE a.space_id=$1 AND a.old_parent_folder_id=$2 AND a.created_seq>$3
          AND ($4 OR a.old_slug_fold<>$5)
          AND f.is_project=1
          AND f.project_marked_seq>$3 AND f.project_marked_seq>f.created_seq
    ) u
    WHERE NOT EXISTS (SELECT 1 FROM direct)
    GROUP BY u.folder_id";

#[derive(Clone, Copy)]
enum PinnedCutProbe<'a> {
    Subtree {
        root: &'a FolderId,
        expected_project: Option<&'a FolderId>,
    },
    Child {
        base: &'a FolderId,
        include_space_abilities: bool,
    },
}

impl PinnedCutProbe<'_> {
    async fn matches_at_seq_tx(
        self,
        tx: &mut BackendConn<'_>,
        scope: &notarium_core::model::HistoryScope,
        candidate: &FolderId,
        seq: SpaceSeq,
    ) -> Result<bool, PortError> {
        let Some(rev) =
            read_immutable_revision_tx(tx, scope, "folder", candidate.as_str(), seq).await?
        else {
            return Ok(false);
        };
        let row = AncestryRow::from_revision(rev)?;
        if row.is_project || row.lifecycle == Lifecycle::Purged {
            return Ok(false);
        }
        match self {
            Self::Subtree {
                root,
                expected_project,
            } => {
                let mut at_cut = FolderAncestryCache::at_cut(scope, seq);
                at_cut.insert_preloaded_row(scope.space_id.clone(), row);
                match at_cut
                    .load_ancestry_tx(tx, &scope.space_id, candidate, false)
                    .await
                {
                    Ok(anc) => Ok(anc.project.as_ref() == expected_project
                        && !anc.space_service
                        && anc.ancestors.iter().any(|id| id == root)),
                    Err(PortError::Domain(DomainError::ResourceNotFound)) => Ok(false),
                    Err(PortError::Domain(DomainError::ValidationFailed { ref diagnostic }))
                        if diagnostic.reason == ValidationReason::CursorStale =>
                    {
                        Ok(false)
                    }
                    Err(err) => Err(err),
                }
            }
            Self::Child {
                base,
                include_space_abilities,
            } => Ok(row.parent_folder_id.as_ref() == Some(base)
                && (include_space_abilities || row.slug_fold != ABILITIES_FOLDER_SLUG)),
        }
    }
}

async fn check_pinned_cut_rows_tx(
    tx: &mut BackendConn<'_>,
    scope: &notarium_core::model::HistoryScope,
    cut_seq: SpaceSeq,
    rows: Vec<(Option<String>, Option<i64>, Option<i64>)>,
    probe: PinnedCutProbe<'_>,
) -> Result<(), PortError> {
    let stale = || DomainError::validation(ValidationReason::CursorStale);
    for (candidate_raw, mark_seq_raw, min_alias_seq_raw) in rows {
        let Some(candidate_raw) = candidate_raw else {
            return Err(stale().into());
        };
        let mark_seq = mark_seq_raw
            .and_then(|seq| u64::try_from(seq).ok())
            .and_then(|seq| SpaceSeq::new(seq).ok())
            .ok_or_else(stale)?;
        if min_alias_seq_raw
            .and_then(|seq| u64::try_from(seq).ok())
            .is_some_and(|alias_seq| alias_seq < mark_seq.get())
        {
            return Err(stale().into());
        }
        let candidate = FolderId::parse(&candidate_raw)?;
        if probe
            .matches_at_seq_tx(tx, scope, &candidate, cut_seq)
            .await?
        {
            return Err(stale().into());
        }
        if let Ok(before_mark) = SpaceSeq::new(mark_seq.get().saturating_sub(1))
            && before_mark > SpaceSeq::ZERO
            && before_mark != cut_seq
            && probe
                .matches_at_seq_tx(tx, scope, &candidate, before_mark)
                .await?
        {
            return Err(stale().into());
        }
    }
    Ok(())
}

#[tokio::test]
async fn own_folder_cut_plan_uses_indexes_before_and_after_analyze() {
    use sqlx::{Connection, Row};

    let mut conn = sqlx::SqliteConnection::connect("sqlite::memory:")
        .await
        .unwrap();
    sqlx::raw_sql(include_str!("../schema/sqlite_ddl.sql"))
        .execute(&mut conn)
        .await
        .unwrap();
    let inc = [1u8; 16];
    sqlx::query(
        "INSERT INTO spaces(space_id, history_incarnation, root_folder_id, slug, slug_fold,
            space_kind, owner_id, lifecycle_state, active_epoch, last_seq, erasure_batch_seq,
            settings_json, created_at_sec, created_at_nsec)
         VALUES('s1', ?1, 'root', 's1', 's1', 'shared', 'u1', 'active', 1, 20000, 0, '{}', 1, 0)",
    )
    .bind(inc.as_slice())
    .execute(&mut conn)
    .await
    .unwrap();
    sqlx::query(
        "WITH RECURSIVE seq(n) AS (SELECT 1 UNION ALL SELECT n+1 FROM seq WHERE n < 2000)
         INSERT INTO folder_heads(space_id, folder_id, parent_folder_id, is_root, slug, slug_fold,
            display_name, is_project, project_slug, project_slug_fold, project_archived,
            project_marked_seq, lifecycle_state, head_rev_id, rev_seq, created_seq, updated_seq,
            updated_at_sec, updated_at_nsec)
         SELECT 's1', 'root', NULL, 1, 'root', 'root', 'root', 1, 'root', 'root', 0, 1,
                'active', 'r_root', 1, 0, 1, 1, 0
         UNION ALL
         SELECT 's1', 'P', 'root', 0, 'p', 'p', 'p', 1, 'p', 'p', 0, 2,
                'active', 'r_p', 1, 2, 2, 1, 0
         UNION ALL
         SELECT 's1', 'Q', 'root', 0, 'q', 'q', 'q', 1, 'q', 'q', 0, 3,
                'active', 'r_q', 1, 3, 3, 1, 0
         UNION ALL
         SELECT 's1', 'q_' || n, 'Q', 0, 'q_' || n, 'q_' || n, 'q_' || n, 0, NULL, NULL, 0, NULL,
                'active', 'r_q_' || n, 1, 100 + n, 100 + n, 1, 0
         FROM seq",
    )
    .execute(&mut conn)
    .await
    .unwrap();

    for analyze in [false, true] {
        if analyze {
            sqlx::query("ANALYZE").execute(&mut conn).await.unwrap();
        }
        let explain = format!("EXPLAIN QUERY PLAN {OWN_FOLDER_CUT_CHANGED_SQLITE}");
        let rows = sqlx::query(sqlx::AssertSqlSafe(explain))
            .bind("s1")
            .bind(50i64)
            .bind("P")
            .bind(false)
            .bind(ABILITIES_FOLDER_SLUG)
            .fetch_all(&mut conn)
            .await
            .unwrap();
        let details: Vec<String> = rows.iter().map(|r| r.get::<String, _>(3)).collect();
        for line in &details {
            assert!(
                !line.contains("SCAN f") && !line.contains("SCAN a") && !line.contains("SCAN r"),
                "analyze={analyze}: unexpected full scan in own cut plan: {details:#?}"
            );
        }
        let explain_child = format!("EXPLAIN QUERY PLAN {CHILD_FOLDERS_CUT_PINNED_SQLITE}");
        let child_rows = sqlx::query(sqlx::AssertSqlSafe(explain_child))
            .bind("s1")
            .bind("Q")
            .bind(50i64)
            .bind(false)
            .bind(ABILITIES_FOLDER_SLUG)
            .fetch_all(&mut conn)
            .await
            .unwrap();
        let child_details: Vec<String> = child_rows.iter().map(|r| r.get::<String, _>(3)).collect();
        for line in &child_details {
            assert!(
                !line.contains("SCAN f") && !line.contains("SCAN a") && !line.contains("SCAN r"),
                "analyze={analyze}: unexpected full scan in child cut plan: {child_details:#?}"
            );
        }
    }

    // Functional check: `P` and `Q` were originally created as projects at
    // seq=2..3 (`project_marked_seq == created_seq`), so querying `root`
    // (updated_seq=1) after cut=1 must NOT flag them via `mark_project`.
    // By contrast, an ordinary child `q_1` created at seq=101 and later marked
    // at seq=1500 (`project_marked_seq > created_seq`) IS flagged after cut=50.
    let before_mark: Vec<(Option<String>, Option<i64>, Option<i64>)> =
        sqlx::query_as(OWN_FOLDER_CUT_CHANGED_SQLITE)
            .bind("s1")
            .bind(1i64)
            .bind("root")
            .bind(false)
            .bind(ABILITIES_FOLDER_SLUG)
            .fetch_all(&mut conn)
            .await
            .unwrap();
    assert!(
        before_mark.is_empty(),
        "folder originally created as a project must not trigger mark_project cut check: {before_mark:?}"
    );
    sqlx::query(
        "UPDATE folder_heads
         SET is_project=1, project_slug='marked', project_slug_fold='marked',
             project_marked_seq=3000, updated_seq=3000
         WHERE space_id='s1' AND folder_id='q_1'",
    )
    .execute(&mut conn)
    .await
    .unwrap();
    let after_mark: Vec<(Option<String>, Option<i64>, Option<i64>)> =
        sqlx::query_as(CHILD_FOLDERS_CUT_PINNED_SQLITE)
            .bind("s1")
            .bind("Q")
            .bind(2500i64)
            .bind(false)
            .bind(ABILITIES_FOLDER_SLUG)
            .fetch_all(&mut conn)
            .await
            .unwrap();
    assert_eq!(
        after_mark,
        vec![(Some("q_1".to_owned()), Some(3000), None)],
        "child folder marked as a project after cut_seq must return mark_seq=3000"
    );

    // When an ordinary child also changed after cut_seq, the `gate` CTE must
    // short-circuit `touched`/`u` and return only the direct `(NULL, NULL, NULL)` hit.
    sqlx::query("UPDATE folder_heads SET updated_seq=3001 WHERE space_id='s1' AND folder_id='q_2'")
        .execute(&mut conn)
        .await
        .unwrap();
    let direct_hit: Vec<(Option<String>, Option<i64>, Option<i64>)> =
        sqlx::query_as(CHILD_FOLDERS_CUT_PINNED_SQLITE)
            .bind("s1")
            .bind("Q")
            .bind(2500i64)
            .bind(false)
            .bind(ABILITIES_FOLDER_SLUG)
            .fetch_all(&mut conn)
            .await
            .unwrap();
    assert_eq!(direct_hit, vec![(None, None, None)]);
}

#[tokio::test]
async fn active_prefix_loads_only_ancestry_fields() {
    use notarium_core::ids::SpaceId;
    use sqlx::Connection;

    let space = SpaceId::from_bytes([1; 16]);
    let root = FolderId::from_bytes([2; 16]);
    let project = FolderId::from_bytes([3; 16]);
    let child = FolderId::from_bytes([4; 16]);
    let cover = NoteId::from_bytes([5; 16]);
    let revision = RevisionId::from_bytes([6; 16]);
    let mut conn = sqlx::SqliteConnection::connect("sqlite::memory:")
        .await
        .unwrap();
    // A deep path can cross many large display names. Only the final
    // snapshot needs the name, so the prefix walk must work without it.
    sqlx::query(
        "CREATE TEMP TABLE folder_heads AS
         SELECT ?1 AS space_id, ?2 AS folder_id, ?3 AS parent_folder_id, 0 AS is_root,
                'Work' AS slug, 'work' AS slug_fold, 1 AS is_project, NULL AS cover_note_id,
                NULL AS write_lock_json, 'active' AS lifecycle_state, ?4 AS head_rev_id, 7 AS updated_seq
         UNION ALL
         SELECT ?1, ?5, ?2, 0, 'Notes', 'notes', 0, ?6, '{}', 'active', ?7, 8",
    )
    .bind(space.as_str())
    .bind(project.as_str())
    .bind(root.as_str())
    .bind(RevisionId::from_bytes([7; 16]).as_str())
    .bind(child.as_str())
    .bind(cover.as_str())
    .bind(revision.as_str())
    .execute(&mut conn)
    .await
    .unwrap();

    let mut folders = FolderAncestryCache::default();
    let matched = resolve_active_prefix_tx(
        &mut BackendConn::Sqlite(&mut conn),
        &space,
        &root,
        &["work", "notes", "missing"],
        &mut folders,
    )
    .await
    .unwrap();
    assert_eq!(matched, [project.clone(), child.clone()]);
    let first = folders.cached_row(&space, &project).unwrap();
    assert!(first.is_project);
    assert!(!first.write_locked);
    assert_eq!(first.parent_folder_id.as_ref(), Some(&root));
    let second = folders.cached_row(&space, &child).unwrap();
    assert_eq!(second.parent_folder_id, Some(project));
    assert_eq!(second.slug, "Notes");
    assert_eq!(second.slug_fold, "notes");
    assert!(second.write_locked);
    assert_eq!(second.cover_note, Some(cover));
    assert_eq!(second.head_rev_id, revision);
    assert_eq!(second.updated_seq, Some(SpaceSeq::new(8).unwrap()));
}
