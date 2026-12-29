use std::collections::{BTreeMap, HashMap, HashSet};

use notarium_core::{
    DomainError,
    auth::{EngineAuthContext, Space, SpaceKind, SpaceLifecycle},
    classes::DocClass,
    error::{PortError, ValidationReason},
    ids::{
        AgentRunId, ChatThreadId, ContentDigest, FolderId, HistoryIncarnation, NoteId, PrincipalId,
        SpaceId, ThreadEntrySeq,
    },
    model::{HistoryScope, NoteRef},
    ports::{
        BranchEgressScope, ChatBody, ChatBranch, ChatEntry, ChatEntryKind, ChatRead, ChatThread,
        MemorySlotBinding, SpaceContext,
    },
};
use sqlx::Row;

use super::{
    ThreadHeadRow, build_ancestors_vec, entry_kind_from_db, jump_to_ancestor_at_depth_tx,
    load_entry_depth_tx, load_thread_head_tx, parse_thread_head_row, queue,
};
use crate::{
    codec::internal_not_committed,
    runtime::{CanonicalStore, load_space_record},
    sql_exec::BackendConn,
};

pub(super) struct RawChatEntryRow {
    pub entry_seq: i64,
    pub parent_seq: Option<i64>,
    pub kind: String,
    pub tool_call_id: Option<String>,
    pub author_id: String,
    pub agent_run_id: Option<String>,
    pub inline_text: Option<String>,
    pub payload_blake3: Option<Vec<u8>>,
    pub referenced_notes_json: String,
    pub ext_space_tainted: i64,
    pub is_chain_node: i64,
    pub branch_depth: i64,
    pub anc_16_seq: Option<i64>,
    pub anc_256_seq: Option<i64>,
    pub compacts_through: Option<i64>,
}

fn parse_space_header(
    expected_scope: &HistoryScope,
    inc_bytes: &[u8],
    kind_raw: &str,
    lifecycle_raw: &str,
) -> Result<Space, PortError> {
    let inc_arr: [u8; 16] = inc_bytes
        .try_into()
        .map_err(|_| internal_not_committed("corrupt_incarnation", "incarnation not 16 bytes"))?;
    let db_scope = HistoryScope {
        space_id: expected_scope.space_id.clone(),
        incarnation: HistoryIncarnation::from_bytes(inc_arr),
    };
    db_scope.check(expected_scope)?;
    let kind = match kind_raw {
        "personal" => SpaceKind::Personal,
        "shared" => SpaceKind::Shared,
        "instance" => SpaceKind::Instance,
        other => {
            return Err(internal_not_committed(
                "corrupt_space_kind",
                format!("unexpected space_kind '{other}'"),
            ));
        }
    };
    let lifecycle = match lifecycle_raw {
        "active" => SpaceLifecycle::Active,
        "closing" => SpaceLifecycle::Closing,
        "archived" => SpaceLifecycle::Archived,
        other => {
            return Err(internal_not_committed(
                "corrupt_space_lifecycle",
                format!("unexpected space lifecycle '{other}'"),
            ));
        }
    };
    Ok(Space {
        id: expected_scope.space_id.clone(),
        lifecycle,
        kind,
    })
}

fn authorize_chat_thread_header(
    auth: &EngineAuthContext,
    space: &Space,
    thread: ThreadHeadRow,
) -> Result<(ChatThread, notarium_core::auth::PendingTaint), PortError> {
    let taint_mask = thread.taint_mask();
    let taint = auth.check_chat_thread_read_mask(
        space,
        &thread.thread_id,
        thread.kind,
        &thread.owner,
        thread.project_folder.as_ref(),
        taint_mask,
    )?;
    Ok((
        ChatThread {
            id: thread.thread_id,
            space: space.id.clone(),
            kind: thread.kind,
            owner: thread.owner,
            project_folder: thread.project_folder,
            head: thread.head_leaf_seq,
            revision: thread.head_rev_id,
            updated_seq: thread.updated_seq,
            tainted: taint_mask != 0,
            taint_mask,
            title: thread.title.into(),
            active_run: thread.active_run_id,
        },
        taint,
    ))
}

fn handle_zero_leaf(
    request: &ChatRead,
    thread: ChatThread,
) -> Result<Option<ChatBranch>, PortError> {
    if request.after.is_some_and(|after| after > request.leaf) {
        return Err(DomainError::validation(ValidationReason::InvalidRange).into());
    }
    if let (Some(before), Some(after)) = (request.before, request.after)
        && before <= after
    {
        return Err(DomainError::validation(ValidationReason::InvalidRange).into());
    }
    if request.leaf != ThreadEntrySeq::ZERO {
        return Ok(None);
    }
    if request.before.is_some() {
        return Err(DomainError::validation(ValidationReason::InvalidRange).into());
    }
    Ok(Some(ChatBranch {
        thread,
        entries: Vec::new(),
        next_ancestor: None,
        leaf_egress: None,
    }))
}

pub(super) fn decode_chat_entry(
    thread_id: &ChatThreadId,
    row: RawChatEntryRow,
) -> Result<ChatEntry, PortError> {
    let seq = queue::seq_from_db(row.entry_seq)?;
    let parent = row.parent_seq.map(queue::seq_from_db).transpose()?;
    let anc_16 = row.anc_16_seq.map(queue::seq_from_db).transpose()?;
    let anc_256 = row.anc_256_seq.map(queue::seq_from_db).transpose()?;
    let kind = entry_kind_from_db(&row.kind, row.tool_call_id)?;
    let body = if kind == ChatEntryKind::Redacted {
        ChatBody::Redacted
    } else if let Some(txt) = row.inline_text {
        ChatBody::Inline(txt)
    } else if let Some(bytes) = row.payload_blake3 {
        let arr: [u8; 32] = bytes
            .try_into()
            .map_err(|_| internal_not_committed("corrupt_chat_blob", "digest != 32B"))?;
        ChatBody::Blob(ContentDigest::from_bytes(arr))
    } else {
        return Err(internal_not_committed(
            "corrupt_chat_body",
            "entry lacks inline_text and payload_blake3",
        ));
    };
    let author = PrincipalId::parse(&row.author_id)
        .map_err(|_| internal_not_committed("corrupt_chat_author", "invalid PrincipalId"))?;
    let run = row
        .agent_run_id
        .as_deref()
        .map(AgentRunId::parse)
        .transpose()
        .map_err(|_| internal_not_committed("corrupt_chat_run", "invalid AgentRunId"))?;
    let referenced_notes: Vec<NoteRef> =
        if kind == ChatEntryKind::Redacted || row.referenced_notes_json == "[]" {
            Vec::new()
        } else {
            serde_json::from_str(&row.referenced_notes_json)
                .map_err(|err| internal_not_committed("corrupt_chat_refs", err.to_string()))?
        };
    let depth = u32::try_from(row.branch_depth)
        .map_err(|_| internal_not_committed("corrupt_chat_depth", "invalid depth"))?;
    let compacts_through = if kind == ChatEntryKind::Compaction {
        row.compacts_through.map(queue::seq_from_db).transpose()?
    } else {
        None
    };
    Ok(ChatEntry {
        thread: thread_id.clone(),
        seq,
        parent,
        is_chain_node: row.is_chain_node != 0,
        depth,
        ancestors: build_ancestors_vec(anc_16, anc_256),
        author,
        run,
        kind,
        body,
        tainted: row.ext_space_tainted != 0,
        compacts_through,
        referenced_notes,
        thread_revision: None,
    })
}

fn decode_and_authorize_branch_entries(
    auth: &EngineAuthContext,
    space: &Space,
    thread: &ChatThread,
    rows: Vec<RawChatEntryRow>,
    taint: &mut notarium_core::auth::TaintScope<'_>,
) -> Result<Vec<ChatEntry>, PortError> {
    if rows.is_empty() {
        return Err(DomainError::ResourceNotFound.into());
    }
    let mut entries = Vec::with_capacity(rows.len());
    for row in rows {
        let entry = decode_chat_entry(&thread.id, row)?;
        if entry.tainted && !thread.tainted {
            taint.stage(auth.check_chat_thread_read(
                space,
                &thread.id,
                thread.kind,
                &thread.owner,
                thread.project_folder.as_ref(),
                true,
            )?);
        }
        entries.push(entry);
    }
    Ok(entries)
}

fn finalize_branch(
    thread: ChatThread,
    entries: Vec<ChatEntry>,
    after: Option<ThreadEntrySeq>,
    leaf_egress: Option<BranchEgressScope>,
) -> ChatBranch {
    let next_ancestor = entries
        .first()
        .and_then(|oldest| oldest.parent)
        .filter(|parent| after.is_none_or(|floor| *parent > floor));
    ChatBranch {
        thread,
        entries,
        next_ancestor,
        leaf_egress,
    }
}

pub(super) async fn load_leaf_egress_tx(
    tx: &mut BackendConn<'_>,
    space_id: &SpaceId,
    thread_id: &ChatThreadId,
    leaf: ThreadEntrySeq,
) -> Result<Option<BranchEgressScope>, PortError> {
    if leaf == ThreadEntrySeq::ZERO {
        return Ok(None);
    }
    let anchor_seq: Option<i64> = match tx {
        BackendConn::Sqlite(conn) => sqlx::query_scalar(
            "SELECT egress_anchor_seq FROM chat_entries
             WHERE space_id = ? AND thread_id = ? AND entry_seq = ?",
        )
        .bind(space_id.as_str())
        .bind(thread_id.as_str())
        .bind(leaf.get() as i64)
        .fetch_optional(&mut **conn)
        .await
        .map_err(|err| internal_not_committed("sqlite_chat_leaf_egress", err.to_string()))?
        .ok_or(DomainError::ResourceNotFound)?,
        BackendConn::Postgres(conn) => sqlx::query_scalar(
            "SELECT egress_anchor_seq FROM chat_entries
             WHERE space_id = $1 AND thread_id = $2 AND entry_seq = $3",
        )
        .bind(space_id.as_str())
        .bind(thread_id.as_str())
        .bind(leaf.get() as i64)
        .fetch_optional(&mut **conn)
        .await
        .map_err(|err| crate::runtime::pg_read_error("pg_chat_leaf_egress", err))?
        .ok_or(DomainError::ResourceNotFound)?,
    };
    let Some(anchor_seq) = anchor_seq else {
        return Ok(None);
    };
    let anchor_seq = queue::seq_from_db(anchor_seq)?;
    let anchor =
        super::content::load_egress_anchor_by_seq_tx(tx, space_id, thread_id, anchor_seq).await?;
    Ok(Some((*anchor).clone()))
}

fn collect_referenced_notes_by_space(entries: &[ChatEntry]) -> BTreeMap<SpaceId, Vec<NoteId>> {
    let mut by_space: BTreeMap<SpaceId, Vec<NoteId>> = BTreeMap::new();
    let mut seen: HashSet<(SpaceId, NoteId)> = HashSet::new();
    for entry in entries {
        for note_ref in &entry.referenced_notes {
            if seen.insert((note_ref.space_id.clone(), note_ref.note_id.clone())) {
                by_space
                    .entry(note_ref.space_id.clone())
                    .or_default()
                    .push(note_ref.note_id.clone());
            }
        }
    }
    by_space
}

fn retain_readable_referenced_notes(
    entries: &mut [ChatEntry],
    readable: &HashSet<(SpaceId, NoteId)>,
) {
    for entry in entries.iter_mut() {
        if !entry.referenced_notes.is_empty() {
            entry
                .referenced_notes
                .retain(|nref| readable.contains(&(nref.space_id.clone(), nref.note_id.clone())));
        }
    }
}

type RawChatReference = (
    String,
    String,
    String,
    Option<String>,
    Option<String>,
    Option<String>,
);

struct ChatReference {
    note_id: NoteId,
    parent: FolderId,
    class: DocClass,
    memory_slot: Option<MemorySlotBinding>,
}

fn chat_reference(space: &SpaceId, row: RawChatReference) -> Result<ChatReference, PortError> {
    let (note, parent, class, kind, owner, category) = row;
    Ok(ChatReference {
        note_id: NoteId::parse(&note)
            .map_err(|_| internal_not_committed("corrupt_ref_nid", "invalid note_id"))?,
        parent: FolderId::parse(&parent)
            .map_err(|_| internal_not_committed("corrupt_ref_fid", "invalid folder_id"))?,
        class: crate::codec::doc_class_from_db(&class)?,
        memory_slot: crate::domain::common::decode_memory_slot(space, kind, owner, category)?,
    })
}

pub(super) async fn filter_branch_referenced_notes_tx(
    tx: &mut BackendConn<'_>,
    space: &Space,
    auth: &EngineAuthContext,
    entries: &mut [ChatEntry],
) -> Result<(), PortError> {
    let by_space = collect_referenced_notes_by_space(entries);
    if by_space.is_empty() {
        return Ok(());
    }

    let mut readable: HashSet<(SpaceId, NoteId)> = HashSet::new();
    let mut folder_cache = crate::domain::common::FolderAncestryCache::default();

    for (target_space_id, note_ids) in by_space {
        let target_space: Option<Space> = if target_space_id == space.id {
            Some(space.clone())
        } else if auth
            .spaces()
            .get(&target_space_id)
            .is_none_or(|grant| grant.read_classes.is_empty())
        {
            None
        } else {
            crate::domain::common::optional_read(load_space_record(tx, &target_space_id).await)?
                .filter(|rec| rec.space.lifecycle == SpaceLifecycle::Active)
                .map(|rec| rec.space)
        };
        let Some(target_space) = target_space else {
            continue;
        };

        for chunk in note_ids.chunks(200) {
            let rows: Vec<RawChatReference> = match tx {
                BackendConn::Sqlite(conn) => {
                    let mut qb = sqlx::QueryBuilder::<sqlx::Sqlite>::new(
                        "SELECT nh.note_id, nh.parent_folder_id, nh.doc_class,
                                nh.memory_slot_kind, nh.memory_slot_owner, nh.memory_slot_category
                         FROM note_heads nh
                         WHERE nh.space_id = ",
                    );
                    qb.push_bind(target_space.id.as_str())
                        .push(" AND nh.lifecycle_state = 'active' AND nh.note_id IN (");
                    let mut sep = qb.separated(", ");
                    for nid in chunk {
                        sep.push_bind(nid.as_str());
                    }
                    sep.push_unseparated(
                        ") AND NOT EXISTS (
                            SELECT 1 FROM revision_purge_fences pf
                            WHERE pf.space_id = nh.space_id AND pf.note_id = nh.note_id
                         )",
                    );
                    qb.build_query_as()
                        .fetch_all(&mut **conn)
                        .await
                        .map_err(|err| {
                            internal_not_committed("sqlite_batch_chat_refs", err.to_string())
                        })?
                }
                BackendConn::Postgres(conn) => {
                    let ids: Vec<&str> = chunk.iter().map(|n| n.as_str()).collect();
                    sqlx::query_as(
                        "SELECT nh.note_id, nh.parent_folder_id, nh.doc_class,
                                nh.memory_slot_kind, nh.memory_slot_owner, nh.memory_slot_category
                         FROM note_heads nh
                         WHERE nh.space_id = $1
                           AND nh.lifecycle_state = 'active'
                           AND nh.note_id = ANY($2::text[])
                           AND NOT EXISTS (
                               SELECT 1 FROM revision_purge_fences pf
                               WHERE pf.space_id = nh.space_id AND pf.note_id = nh.note_id
                           )",
                    )
                    .bind(target_space.id.as_str())
                    .bind(&ids)
                    .fetch_all(&mut **conn)
                    .await
                    .map_err(|err| crate::runtime::pg_read_error("pg_batch_chat_refs", err))?
                }
            };
            let mut parsed = Vec::with_capacity(rows.len());
            let mut parent_ids = Vec::with_capacity(rows.len());
            for row in rows {
                let reference = chat_reference(&target_space.id, row)?;
                parent_ids.push(reference.parent.clone());
                parsed.push(reference);
            }
            folder_cache
                .preload_batch_tx(tx, &target_space.id, &parent_ids)
                .await?;
            for reference in parsed {
                if let Some((facts, _)) = crate::domain::common::optional_read(
                    folder_cache
                        .build_resource_facts_tx(
                            tx,
                            &target_space,
                            &reference.parent,
                            reference.class,
                            reference.memory_slot.as_ref(),
                            Some(reference.note_id.clone()),
                            true,
                        )
                        .await,
                )? && auth.can_view_resource(&facts).is_ok()
                {
                    readable.insert((target_space.id.clone(), reference.note_id));
                }
            }
        }
    }

    retain_readable_referenced_notes(entries, &readable);
    Ok(())
}

fn filter_branch_referenced_notes_rusqlite(
    conn: &rusqlite::Connection,
    space: &Space,
    auth: &EngineAuthContext,
    entries: &mut [ChatEntry],
) -> Result<(), PortError> {
    let by_space = collect_referenced_notes_by_space(entries);
    if by_space.is_empty() {
        return Ok(());
    }

    let mut readable: HashSet<(SpaceId, NoteId)> = HashSet::new();

    for (target_space_id, note_ids) in by_space {
        let target_space: Option<Space> = if target_space_id == space.id {
            Some(space.clone())
        } else if auth
            .spaces()
            .get(&target_space_id)
            .is_none_or(|grant| grant.read_classes.is_empty())
        {
            None
        } else {
            crate::domain::common::optional_read(crate::sqlite_fast::load_space_record_rusqlite(
                conn,
                &target_space_id,
            ))?
            .filter(|rec| rec.space.lifecycle == SpaceLifecycle::Active)
            .map(|rec| rec.space)
        };
        let Some(target_space) = target_space else {
            continue;
        };

        let mut placement_cache = HashMap::new();
        for chunk in note_ids.chunks(200) {
            let mut sql = String::from(
                "SELECT nh.note_id, nh.parent_folder_id, nh.doc_class,
                        nh.memory_slot_kind, nh.memory_slot_owner, nh.memory_slot_category
                 FROM note_heads nh
                 WHERE nh.space_id = ?1 AND nh.lifecycle_state = 'active' AND nh.note_id IN (",
            );
            for idx in 0..chunk.len() {
                if idx > 0 {
                    sql.push(',');
                }
                sql.push('?');
                sql.push_str(&(idx + 2).to_string());
            }
            sql.push_str(
                ") AND NOT EXISTS (
                    SELECT 1 FROM revision_purge_fences pf
                    WHERE pf.space_id = nh.space_id AND pf.note_id = nh.note_id
                 )",
            );
            let mut params: Vec<&dyn rusqlite::ToSql> = Vec::with_capacity(chunk.len() + 1);
            let sp_str = target_space.id.as_str();
            params.push(&sp_str);
            let id_strs: Vec<&str> = chunk.iter().map(|n| n.as_str()).collect();
            for s in &id_strs {
                params.push(s);
            }
            let mut stmt = conn.prepare(&sql).map_err(|err| {
                internal_not_committed("rusqlite_batch_chat_refs_prep", err.to_string())
            })?;
            let rows = stmt
                .query_map(params.as_slice(), |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, String>(2)?,
                        r.get::<_, Option<String>>(3)?,
                        r.get::<_, Option<String>>(4)?,
                        r.get::<_, Option<String>>(5)?,
                    ))
                })
                .map_err(|err| {
                    internal_not_committed("rusqlite_batch_chat_refs_query", err.to_string())
                })?;
            for row in rows {
                let reference = chat_reference(
                    &target_space.id,
                    row.map_err(|err| {
                        internal_not_committed("rusqlite_batch_chat_refs_row", err.to_string())
                    })?,
                )?;
                let in_keeper_abilities = auth.readonly_abilities().contains(&NoteRef {
                    space_id: target_space.id.clone(),
                    note_id: reference.note_id.clone(),
                });
                // A project slot and personal memory can share both the root
                // folder and the document class without sharing their grant.
                let project_slot = reference
                    .memory_slot
                    .as_ref()
                    .is_some_and(MemorySlotBinding::is_project);
                let pkey = (
                    reference.parent.clone(),
                    reference.class,
                    in_keeper_abilities,
                    project_slot,
                );
                let ok = if let Some(&cached) = placement_cache.get(&pkey) {
                    cached
                } else {
                    let allowed = match crate::domain::common::optional_read(
                        crate::sqlite_fast::build_resource_facts_rusqlite(
                            conn,
                            &target_space,
                            &reference.parent,
                            reference.class,
                            reference.memory_slot.as_ref(),
                            Some(reference.note_id.clone()),
                            true,
                        ),
                    )? {
                        Some((facts, _)) => auth.can_view_resource(&facts).is_ok(),
                        None => false,
                    };
                    placement_cache.insert(pkey, allowed);
                    allowed
                };
                if ok {
                    readable.insert((target_space.id.clone(), reference.note_id));
                }
            }
        }
    }

    retain_readable_referenced_notes(entries, &readable);
    Ok(())
}

pub(super) async fn read_chat_impl(
    store: &CanonicalStore,
    ctx: SpaceContext,
    request: ChatRead,
) -> Result<ChatBranch, PortError> {
    store.ensure_open()?;
    if request.after.is_some_and(|after| after > request.leaf)
        || (request.leaf == ThreadEntrySeq::ZERO && request.before.is_some())
        || matches!((request.before, request.after), (Some(before), Some(after)) if before <= after)
    {
        return Err(DomainError::validation(ValidationReason::InvalidRange).into());
    }
    if let crate::runtime::SqlDriverState::Sqlite { fast_read_pool, .. } = &store.inner.sql {
        let wal = store.inner.wal_coord.get().ok_or_else(|| {
            internal_not_committed(
                "sqlite_wal_coord_missing",
                "SqliteWalCoordinator not initialized",
            )
        })?;
        let scope = ctx.scope().clone();
        let auth = ctx.auth().clone();
        let (tx_result, pending_taint) = fast_read_pool
            .with_read_conn(wal, Some(&ctx.budget), move |conn| {
                read_chat_rusqlite(conn, &scope, &auth, &request)
            })
            .await?;
        return pending_taint.finish_boundary(ctx.auth(), tx_result);
    }

    let started = tokio::time::Instant::now();
    if request.before.is_none() && request.leaf != ThreadEntrySeq::ZERO {
        let scope = ctx.scope().clone();
        let auth = ctx.auth().clone();
        let request = request.clone();
        let (tx_result, pending_taint) = store
            .with_pg_autocommit_read_budget(Some(&ctx.budget), |conn| {
                Box::pin(
                    async move { read_chat_pg_single_query(conn, &scope, &auth, &request).await },
                )
            })
            .await?;
        match tx_result {
            Ok(Some(branch)) => return pending_taint.finish_boundary(ctx.auth(), Ok(branch)),
            Err(error) => return pending_taint.finish_boundary(ctx.auth(), Err(error)),
            Ok(None) => pending_taint.discard(),
        }
    }

    // Reread the entire window when references need filtering. The thread,
    // note heads and folder ancestry must share one repeatable-read snapshot.
    let scope = ctx.scope().clone();
    let auth = ctx.auth().clone();
    let mut budget = ctx.budget.clone();
    budget.remaining = budget.remaining.saturating_sub(started.elapsed());
    let (tx_result, pending_taint) = store
        .with_read_tx_budget_pg_local_sql(
            Some(&budget),
            Some("SET LOCAL enable_seqscan = off"),
            |tx| {
                Box::pin(async move {
                    let srec = load_space_record(tx, &scope.space_id).await?;
                    srec.scope.check(&scope)?;
                    if auth.is_search_indexing() || srec.space.kind == SpaceKind::Instance {
                        return Err(DomainError::ResourceNotFound.into());
                    }
                    let boundary = auth.check_space_boundary(&srec.space)?;
                    let mut taint = notarium_core::auth::TaintScope::new(&auth);
                    taint.stage(boundary);

                    let inner = async {
                        let th = load_thread_head_tx(tx, &scope.space_id, &request.thread).await?;
                        auth.can_view_chat_thread(
                            &srec.space,
                            &request.thread,
                            th.kind,
                            &th.owner,
                            th.project_folder.as_ref(),
                            false,
                        )?;
                        let (thread_out, header_taint) =
                            authorize_chat_thread_header(&auth, &srec.space, th)?;
                        taint.stage(header_taint);
                        let leaf_egress = load_leaf_egress_tx(
                            tx,
                            &scope.space_id,
                            &request.thread,
                            request.leaf,
                        )
                        .await?;

                        if let Some(empty) = handle_zero_leaf(&request, thread_out.clone())? {
                            return Ok(empty);
                        }
                        if request.before.is_none() && request.after == Some(request.leaf) {
                            return Ok(finalize_branch(
                                thread_out,
                                Vec::new(),
                                request.after,
                                leaf_egress,
                            ));
                        }

                    let window_tip = match request.before {
                        None => request.leaf,
                        Some(anc_seq) => {
                            let Some(leaf_depth) = load_entry_depth_tx(
                                tx,
                                &scope.space_id,
                                &request.thread,
                                request.leaf,
                            )
                            .await?
                            else {
                                return Err(DomainError::ResourceNotFound.into());
                            };
                            if anc_seq == ThreadEntrySeq::ZERO {
                                return Err(
                                    DomainError::validation(ValidationReason::InvalidRange).into(),
                                );
                            }
                            let Some(anc_depth) = load_entry_depth_tx(
                                tx,
                                &scope.space_id,
                                &request.thread,
                                anc_seq,
                            )
                            .await?
                            else {
                                return Err(
                                    DomainError::validation(ValidationReason::InvalidRange).into(),
                                );
                            };
                            if anc_depth >= leaf_depth {
                                return Err(
                                    DomainError::validation(ValidationReason::InvalidRange).into(),
                                );
                            }
                            let actual_anc = jump_to_ancestor_at_depth_tx(
                                tx,
                                &scope.space_id,
                                &request.thread,
                                request.leaf,
                                anc_depth,
                            )
                            .await?;
                            if actual_anc != Some(anc_seq) {
                                return Err(
                                    DomainError::validation(ValidationReason::InvalidRange).into(),
                                );
                            }
                            anc_seq
                        }
                    };

                    let BackendConn::Postgres(conn) = tx else {
                        unreachable!("SQLite routes through fast_read_pool above");
                    };
                    let rows = sqlx::query(
                        "WITH RECURSIVE win(
                             entry_seq, parent_seq, kind, tool_call_id, author_id,
                             agent_run_id, inline_text, payload_blake3, referenced_notes_json,
                             ext_space_tainted, is_chain_node, branch_depth, anc_16_seq, anc_256_seq,
                             compacts_through, n
                         ) AS (
                             SELECT entry_seq, parent_seq,
                                    CASE WHEN checkpoint_stale <> 0 THEN 'redacted' ELSE kind END, tool_call_id, author_id,
                                    agent_run_id, inline_text, payload_blake3, referenced_notes_json,
                                    ext_space_tainted::BIGINT, is_chain_node::BIGINT, branch_depth::BIGINT,
                                    anc_16_seq, anc_256_seq,
                                    CASE WHEN checkpoint_stale <> 0 THEN NULL ELSE compacts_through END, 1::BIGINT
                             FROM chat_entries
                             WHERE space_id = $1 AND thread_id = $2 AND entry_seq = $3
                             UNION ALL
                             SELECT e.entry_seq, e.parent_seq,
                                    CASE WHEN e.checkpoint_stale <> 0 THEN 'redacted' ELSE e.kind END, e.tool_call_id, e.author_id,
                                    e.agent_run_id, e.inline_text, e.payload_blake3, e.referenced_notes_json,
                                    e.ext_space_tainted::BIGINT, e.is_chain_node::BIGINT, e.branch_depth::BIGINT,
                                    e.anc_16_seq, e.anc_256_seq,
                                    CASE WHEN e.checkpoint_stale <> 0 THEN NULL ELSE e.compacts_through END, w.n + 1
                             FROM win w
                             CROSS JOIN LATERAL (
                                 SELECT entry_seq, parent_seq, kind, checkpoint_stale, tool_call_id, author_id,
                                        agent_run_id, inline_text, payload_blake3, referenced_notes_json,
                                        ext_space_tainted, is_chain_node, branch_depth, anc_16_seq, anc_256_seq,
                                        compacts_through
                                 FROM chat_entries ce
                                 WHERE ce.space_id = $1 AND ce.thread_id = $2 AND ce.entry_seq = w.parent_seq
                                 LIMIT 1
                             ) e
                             WHERE w.parent_seq IS NOT NULL AND w.parent_seq > $5 AND w.n < $4
                         )
                         SELECT entry_seq, parent_seq, kind, tool_call_id, author_id,
                                agent_run_id, inline_text, payload_blake3, referenced_notes_json,
                                ext_space_tainted, is_chain_node, branch_depth, anc_16_seq, anc_256_seq,
                                compacts_through
                         FROM win
                         ORDER BY branch_depth ASC",
                    )
                    .bind(scope.space_id.as_str())
                    .bind(request.thread.as_str())
                    .bind(window_tip.get() as i64)
                    .bind(i64::from(request.max_entries.get()))
                    .bind(request.after.map_or(0i64, |seq| seq.get() as i64))
                    .fetch_all(&mut **conn)
                    .await
                    .map_err(|err| crate::runtime::pg_read_error("pg_read_chat_win", err))?;

                    let raw_rows = rows
                        .into_iter()
                        .map(|r| RawChatEntryRow {
                            entry_seq: r.get("entry_seq"),
                            parent_seq: r.get("parent_seq"),
                            kind: r.get("kind"),
                            tool_call_id: r.get("tool_call_id"),
                            author_id: r.get("author_id"),
                            agent_run_id: r.get("agent_run_id"),
                            inline_text: r.get("inline_text"),
                            payload_blake3: r.get("payload_blake3"),
                            referenced_notes_json: r.get("referenced_notes_json"),
                            ext_space_tainted: r.get("ext_space_tainted"),
                            is_chain_node: r.get("is_chain_node"),
                            branch_depth: r.get("branch_depth"),
                            anc_16_seq: r.get("anc_16_seq"),
                            anc_256_seq: r.get("anc_256_seq"),
                            compacts_through: r.get("compacts_through"),
                        })
                        .collect();

                    let mut entries = decode_and_authorize_branch_entries(
                        &auth,
                        &srec.space,
                        &thread_out,
                        raw_rows,
                        &mut taint,
                    )?;
                        filter_branch_referenced_notes_tx(tx, &srec.space, &auth, &mut entries)
                            .await?;
                        Ok(finalize_branch(
                            thread_out,
                            entries,
                            request.after,
                            leaf_egress,
                        ))
                    }
                    .await;
                    Ok((inner, taint.into_pending()))
                })
            },
        )
        .await?;
    pending_taint.finish_boundary(ctx.auth(), tx_result)
}

async fn read_chat_pg_single_query(
    conn: &mut sqlx::PgConnection,
    scope: &HistoryScope,
    auth: &EngineAuthContext,
    request: &ChatRead,
) -> Result<
    (
        Result<Option<ChatBranch>, PortError>,
        notarium_core::auth::PendingTaint,
    ),
    PortError,
> {
    if request.after.is_some_and(|after| after > request.leaf) {
        return Err(DomainError::validation(ValidationReason::InvalidRange).into());
    }
    let tip_i64 = request.leaf.get() as i64;
    let after_i64 = request.after.map_or(0i64, |seq| seq.get() as i64);
    let rows = sqlx::query(
        "SELECT
            CASE WHEN COALESCE(w.n, 1) = 1 THEN s.history_incarnation ELSE NULL END,
            CASE WHEN COALESCE(w.n, 1) = 1 THEN s.space_kind ELSE NULL END,
            CASE WHEN COALESCE(w.n, 1) = 1 THEN s.lifecycle_state ELSE NULL END,
            CASE WHEN COALESCE(w.n, 1) = 1 THEN ct.thread_id ELSE NULL END,
            CASE WHEN COALESCE(w.n, 1) = 1 THEN ct.kind ELSE NULL END,
            CASE WHEN COALESCE(w.n, 1) = 1 THEN ct.owner_id ELSE NULL END,
            CASE WHEN COALESCE(w.n, 1) = 1 THEN ct.project_folder_id ELSE NULL END,
            CASE WHEN COALESCE(w.n, 1) = 1 THEN ct.head_leaf_seq ELSE NULL END,
            CASE WHEN COALESCE(w.n, 1) = 1 THEN ct.head_rev_id ELSE NULL END,
            CASE WHEN COALESCE(w.n, 1) = 1 THEN ct.ext_space_tainted_mask ELSE NULL END,
            w.entry_seq,
            w.parent_seq,
            w.kind,
            w.tool_call_id,
            w.author_id,
            w.agent_run_id,
            w.inline_text,
            w.payload_blake3,
            w.referenced_notes_json,
            w.ext_space_tainted,
            w.is_chain_node,
            w.branch_depth,
            w.anc_16_seq,
            w.anc_256_seq,
            CASE WHEN COALESCE(w.n, 1) = 1 THEN ct.title ELSE NULL END,
            CASE WHEN COALESCE(w.n, 1) = 1 THEN ct.active_run_id ELSE NULL END,
            w.compacts_through,
            CASE WHEN COALESCE(w.n, 1) = 1 THEN ct.updated_seq ELSE NULL END,
            CASE WHEN COALESCE(w.n, 1) = 1 THEN anchor.branch_egress_json ELSE NULL END
         FROM spaces s
         LEFT JOIN chat_threads ct
           ON ct.space_id = s.space_id AND ct.thread_id = $2
         LEFT JOIN LATERAL (
             WITH RECURSIVE win AS (
                 SELECT e.entry_seq, e.parent_seq,
                        CASE WHEN e.checkpoint_stale <> 0 THEN 'redacted' ELSE e.kind END AS kind,
                        e.tool_call_id, e.author_id, e.agent_run_id, e.inline_text,
                        e.payload_blake3, e.referenced_notes_json, e.ext_space_tainted,
                        e.is_chain_node, e.branch_depth, e.anc_16_seq, e.anc_256_seq,
                        CASE WHEN e.checkpoint_stale <> 0 THEN NULL ELSE e.compacts_through END AS compacts_through,
                        e.egress_anchor_seq,
                        1::BIGINT AS n
                 FROM chat_entries e
                 WHERE e.space_id = ct.space_id AND e.thread_id = ct.thread_id AND e.entry_seq = $3
                 UNION ALL
                 SELECT parent.*, w.n + 1
                 FROM win w
                 CROSS JOIN LATERAL (
                     SELECT e.entry_seq, e.parent_seq,
                            CASE WHEN e.checkpoint_stale <> 0 THEN 'redacted' ELSE e.kind END AS kind,
                            e.tool_call_id, e.author_id, e.agent_run_id, e.inline_text,
                            e.payload_blake3, e.referenced_notes_json, e.ext_space_tainted,
                            e.is_chain_node, e.branch_depth, e.anc_16_seq, e.anc_256_seq,
                            CASE WHEN e.checkpoint_stale <> 0 THEN NULL ELSE e.compacts_through END AS compacts_through,
                            NULL::BIGINT AS egress_anchor_seq
                     FROM chat_entries e
                     WHERE e.space_id = ct.space_id AND e.thread_id = ct.thread_id AND e.entry_seq = w.parent_seq
                     LIMIT 1
                 ) parent
                 WHERE w.n < $4 AND w.parent_seq IS NOT NULL AND w.parent_seq > $5
             )
             SELECT * FROM win
         ) w ON ct.thread_id IS NOT NULL
         LEFT JOIN chat_entries anchor
           ON w.n = 1
          AND w.egress_anchor_seq IS NOT NULL
          AND anchor.space_id = ct.space_id
          AND anchor.thread_id = ct.thread_id
          AND anchor.entry_seq = w.egress_anchor_seq
         WHERE s.space_id = $1
         ORDER BY w.n DESC",
    )
    .bind(scope.space_id.as_str())
    .bind(request.thread.as_str())
    .bind(tip_i64)
    .bind(i64::from(request.max_entries.get()))
    .bind(after_i64)
    .fetch_all(&mut *conn)
    .await
    .map_err(|err| crate::runtime::pg_read_error("pg_read_chat_single", err))?;

    let hdr = rows.last().ok_or(DomainError::ResourceNotFound)?;
    let inc_bytes: &[u8] = hdr
        .get::<Option<&[u8]>, usize>(0)
        .ok_or_else(|| internal_not_committed("corrupt_incarnation", "missing incarnation"))?;
    let s_kind_raw: &str = hdr
        .get::<Option<&str>, usize>(1)
        .ok_or_else(|| internal_not_committed("corrupt_space_kind", "missing space_kind"))?;
    let s_lc_raw: &str = hdr
        .get::<Option<&str>, usize>(2)
        .ok_or_else(|| internal_not_committed("corrupt_space_lifecycle", "missing lifecycle"))?;
    let space = parse_space_header(scope, inc_bytes, s_kind_raw, s_lc_raw)?;
    if auth.is_search_indexing() || space.kind == SpaceKind::Instance {
        return Err(DomainError::ResourceNotFound.into());
    }
    let boundary = auth.check_space_boundary(&space)?;
    let mut taint = notarium_core::auth::TaintScope::new(auth);
    taint.stage(boundary);

    let inner = (|| {
        if hdr.get::<Option<&str>, usize>(3).is_none() {
            return Err(DomainError::ResourceNotFound.into());
        }
        let th = parse_thread_head_row(
            request.thread.clone(),
            (
                hdr.get::<Option<String>, usize>(4).ok_or_else(|| {
                    internal_not_committed("corrupt_thread_kind", "missing thread kind")
                })?,
                hdr.get::<Option<String>, usize>(5).ok_or_else(|| {
                    internal_not_committed("corrupt_thread_owner", "missing owner_id")
                })?,
                hdr.get::<Option<String>, usize>(6),
                hdr.get::<Option<String>, usize>(24).ok_or_else(|| {
                    internal_not_committed("corrupt_thread_title", "missing title")
                })?,
                hdr.get::<Option<i64>, usize>(7).ok_or_else(|| {
                    internal_not_committed("corrupt_head_leaf", "missing head_leaf_seq")
                })?,
                hdr.get::<Option<String>, usize>(8).ok_or_else(|| {
                    internal_not_committed("corrupt_thread_rev", "missing head_rev_id")
                })?,
                hdr.get::<Option<i64>, usize>(27).ok_or_else(|| {
                    internal_not_committed("corrupt_thread_updated_seq", "missing updated_seq")
                })?,
                1,
                hdr.get::<Option<String>, usize>(25),
                hdr.get::<Option<i64>, usize>(9).unwrap_or(0),
                None,
                None,
            ),
        )?;
        auth.can_view_chat_thread(
            &space,
            &request.thread,
            th.kind,
            &th.owner,
            th.project_folder.as_ref(),
            false,
        )?;

        let (thread_out, header_taint) = authorize_chat_thread_header(auth, &space, th)?;
        taint.stage(header_taint);
        if hdr.get::<Option<i64>, usize>(10) != Some(tip_i64) {
            return Err(DomainError::ResourceNotFound.into());
        }
        let leaf_egress = hdr
            .get::<Option<&str>, usize>(28)
            .map(|raw| super::content::decode_egress_scope(&scope.space_id, raw))
            .transpose()?;
        if request.after == Some(request.leaf) {
            return Ok(Some(finalize_branch(
                thread_out,
                Vec::new(),
                request.after,
                leaf_egress,
            )));
        }

        let raw_rows: Vec<_> = rows
            .iter()
            .map(|r| RawChatEntryRow {
                entry_seq: r.get::<i64, usize>(10),
                parent_seq: r.get::<Option<i64>, usize>(11),
                kind: r.get::<String, usize>(12),
                tool_call_id: r.get::<Option<String>, usize>(13),
                author_id: r.get::<String, usize>(14),
                agent_run_id: r.get::<Option<String>, usize>(15),
                inline_text: r.get::<Option<String>, usize>(16),
                payload_blake3: r.get::<Option<Vec<u8>>, usize>(17),
                referenced_notes_json: r.get::<String, usize>(18),
                ext_space_tainted: i64::from(r.get::<i32, usize>(19)),
                is_chain_node: i64::from(r.get::<i32, usize>(20)),
                branch_depth: i64::from(r.get::<i32, usize>(21)),
                anc_16_seq: r.get::<Option<i64>, usize>(22),
                anc_256_seq: r.get::<Option<i64>, usize>(23),
                compacts_through: r.get::<Option<i64>, usize>(26),
            })
            .collect();

        if raw_rows.iter().any(|row| row.referenced_notes_json != "[]") {
            return Ok(None);
        }
        let entries =
            decode_and_authorize_branch_entries(auth, &space, &thread_out, raw_rows, &mut taint)?;
        Ok(Some(finalize_branch(
            thread_out,
            entries,
            request.after,
            leaf_egress,
        )))
    })();
    Ok((inner, taint.into_pending()))
}

#[cfg(feature = "test-support")]
pub const SQLITE_READ_CHAT_WIN_SQL: &str = SQLITE_READ_CHAT_WIN_SQL_INNER;

const SQLITE_READ_CHAT_WIN_SQL_INNER: &str = "WITH RECURSIVE win(
                 entry_seq, parent_seq, kind, tool_call_id, author_id,
                 agent_run_id, inline_text, payload_blake3, referenced_notes_json,
                 ext_space_tainted, is_chain_node, branch_depth, anc_16_seq, anc_256_seq,
                 compacts_through, n
             ) AS (
                 SELECT entry_seq, parent_seq,
                        CASE WHEN checkpoint_stale <> 0 THEN 'redacted' ELSE kind END, tool_call_id, author_id,
                        agent_run_id, inline_text, payload_blake3, referenced_notes_json,
                        ext_space_tainted, is_chain_node, branch_depth, anc_16_seq, anc_256_seq,
                        CASE WHEN checkpoint_stale <> 0 THEN NULL ELSE compacts_through END, 1
                 FROM chat_entries
                 WHERE space_id = ?1 AND thread_id = ?2 AND entry_seq = ?3
                 UNION ALL
                 SELECT e.entry_seq, e.parent_seq,
                        CASE WHEN e.checkpoint_stale <> 0 THEN 'redacted' ELSE e.kind END, e.tool_call_id, e.author_id,
                        e.agent_run_id, e.inline_text, e.payload_blake3, e.referenced_notes_json,
                        e.ext_space_tainted, e.is_chain_node, e.branch_depth, e.anc_16_seq, e.anc_256_seq,
                        CASE WHEN e.checkpoint_stale <> 0 THEN NULL ELSE e.compacts_through END, w.n + 1
                 FROM win w
                 CROSS JOIN chat_entries e
                 WHERE e.space_id = ?1 AND e.thread_id = ?2 AND e.entry_seq = w.parent_seq
                   AND w.parent_seq IS NOT NULL AND w.parent_seq > ?5 AND w.n < ?4
             )
             SELECT entry_seq, parent_seq, kind, tool_call_id, author_id,
                    agent_run_id, inline_text, payload_blake3, referenced_notes_json,
                    ext_space_tainted, is_chain_node, branch_depth, anc_16_seq, anc_256_seq,
                    compacts_through
             FROM win
             ORDER BY branch_depth ASC";

fn read_chat_rusqlite(
    conn: &rusqlite::Connection,
    scope: &HistoryScope,
    auth: &EngineAuthContext,
    request: &ChatRead,
) -> Result<
    (
        Result<ChatBranch, PortError>,
        notarium_core::auth::PendingTaint,
    ),
    PortError,
> {
    use rusqlite::{OptionalExtension, params};

    let srec = crate::sqlite_fast::load_space_record_rusqlite(conn, &scope.space_id)?;
    srec.scope.check(scope)?;
    if auth.is_search_indexing() || srec.space.kind == SpaceKind::Instance {
        return Err(DomainError::ResourceNotFound.into());
    }
    let boundary = auth.check_space_boundary(&srec.space)?;
    let mut taint = notarium_core::auth::TaintScope::new(auth);
    taint.stage(boundary);

    let inner = (|| -> Result<ChatBranch, PortError> {
        let th = {
            let mut stmt = conn
                .prepare_cached(
                    "SELECT kind, owner_id, project_folder_id, title, head_leaf_seq,
                            head_rev_id, updated_seq, next_entry_seq, active_run_id, ext_space_tainted_mask
                     FROM chat_threads WHERE space_id = ?1 AND thread_id = ?2",
                )
                .map_err(|err| internal_not_committed("sqlite_load_thread", err.to_string()))?;
            let raw = stmt
                .query_row(
                    params![scope.space_id.as_str(), request.thread.as_str()],
                    |r| {
                        Ok((
                            r.get::<_, String>(0)?,
                            r.get::<_, String>(1)?,
                            r.get::<_, Option<String>>(2)?,
                            r.get::<_, String>(3)?,
                            r.get::<_, i64>(4)?,
                            r.get::<_, String>(5)?,
                            r.get::<_, i64>(6)?,
                            r.get::<_, i64>(7)?,
                            r.get::<_, Option<String>>(8)?,
                            r.get::<_, i64>(9)?,
                            None,
                            None,
                        ))
                    },
                )
                .optional()
                .map_err(|err| {
                    crate::sqlite_fast::map_interrupt_or_internal(err, "sqlite_load_thread")
                })?
                .ok_or(DomainError::ResourceNotFound)?;
            parse_thread_head_row(request.thread.clone(), raw)?
        };

        auth.can_view_chat_thread(
            &srec.space,
            &request.thread,
            th.kind,
            &th.owner,
            th.project_folder.as_ref(),
            false,
        )?;
        let (thread_out, header_taint) = authorize_chat_thread_header(auth, &srec.space, th)?;
        taint.stage(header_taint);
        let leaf_egress = if request.leaf != ThreadEntrySeq::ZERO {
            let anchor_seq: Option<i64> = conn
                .prepare_cached(
                    "SELECT egress_anchor_seq FROM chat_entries
                     WHERE space_id = ?1 AND thread_id = ?2 AND entry_seq = ?3",
                )
                .and_then(|mut statement| {
                    statement.query_row(
                        params![
                            scope.space_id.as_str(),
                            request.thread.as_str(),
                            request.leaf.get() as i64
                        ],
                        |row| row.get::<_, Option<i64>>(0),
                    )
                })
                .optional()
                .map_err(|err| {
                    crate::sqlite_fast::map_interrupt_or_internal(err, "sqlite_chat_leaf_exists")
                })?
                .ok_or(DomainError::ResourceNotFound)?;
            match anchor_seq {
                Some(seq) => {
                    let raw_json: Option<String> = conn
                        .prepare_cached(
                            "SELECT branch_egress_json FROM chat_entries
                             WHERE space_id = ?1 AND thread_id = ?2 AND entry_seq = ?3",
                        )
                        .and_then(|mut statement| {
                            statement.query_row(
                                params![scope.space_id.as_str(), request.thread.as_str(), seq],
                                |row| row.get::<_, Option<String>>(0),
                            )
                        })
                        .optional()
                        .map_err(|err| {
                            crate::sqlite_fast::map_interrupt_or_internal(
                                err,
                                "sqlite_chat_leaf_egress",
                            )
                        })?
                        .flatten();
                    raw_json
                        .as_deref()
                        .map(|raw| super::content::decode_egress_scope(&scope.space_id, raw))
                        .transpose()?
                }
                None => None,
            }
        } else {
            None
        };

        if let Some(empty) = handle_zero_leaf(request, thread_out.clone())? {
            return Ok(empty);
        }
        if request.before.is_none() && request.after == Some(request.leaf) {
            return Ok(finalize_branch(
                thread_out,
                Vec::new(),
                request.after,
                leaf_egress,
            ));
        }

        let load_depth_rusqlite = |seq: ThreadEntrySeq| -> Result<Option<u32>, PortError> {
            let mut dstmt = conn
                .prepare_cached(
                    "SELECT branch_depth FROM chat_entries
                 WHERE space_id = ?1 AND thread_id = ?2 AND entry_seq = ?3",
                )
                .map_err(|err| internal_not_committed("sqlite_entry_depth", err.to_string()))?;
            let d_opt: Option<i64> = dstmt
                .query_row(
                    params![
                        scope.space_id.as_str(),
                        request.thread.as_str(),
                        seq.get() as i64
                    ],
                    |r| r.get(0),
                )
                .optional()
                .map_err(|err| {
                    crate::sqlite_fast::map_interrupt_or_internal(err, "sqlite_entry_depth")
                })?;
            match d_opt {
                Some(d) => Ok(Some(u32::try_from(d).map_err(|_| {
                    internal_not_committed("corrupt_branch_depth", "invalid branch_depth")
                })?)),
                None => Ok(None),
            }
        };

        let window_tip = match request.before {
            None => request.leaf,
            Some(anc_seq) => {
                let Some(leaf_depth) = load_depth_rusqlite(request.leaf)? else {
                    return Err(DomainError::ResourceNotFound.into());
                };
                if anc_seq == ThreadEntrySeq::ZERO {
                    return Err(DomainError::validation(ValidationReason::InvalidRange).into());
                }
                let Some(anc_depth) = load_depth_rusqlite(anc_seq)? else {
                    return Err(DomainError::validation(ValidationReason::InvalidRange).into());
                };
                if anc_depth >= leaf_depth {
                    return Err(DomainError::validation(ValidationReason::InvalidRange).into());
                }
                let mut jstmt = conn
                .prepare_cached(
                    "WITH RECURSIVE jump(entry_seq, branch_depth, parent_seq, anc_16_seq, anc_256_seq, hops) AS (
                         SELECT entry_seq, branch_depth, parent_seq, anc_16_seq, anc_256_seq, 0
                         FROM chat_entries
                         WHERE space_id = ?1 AND thread_id = ?2 AND entry_seq = ?3
                         UNION ALL
                         SELECT e.entry_seq, e.branch_depth, e.parent_seq, e.anc_16_seq, e.anc_256_seq, j.hops + 1
                         FROM jump j
                         CROSS JOIN chat_entries e
                         WHERE e.space_id = ?1
                           AND e.thread_id = ?2
                           AND e.entry_seq = CASE
                               WHEN j.branch_depth - ?4 >= 256 AND j.anc_256_seq IS NOT NULL THEN j.anc_256_seq
                               WHEN j.branch_depth - ?4 >= 16 AND j.anc_16_seq IS NOT NULL THEN j.anc_16_seq
                               ELSE j.parent_seq
                           END
                           AND j.branch_depth > ?4 AND j.hops < 100000
                     )
                     SELECT entry_seq FROM jump WHERE branch_depth = ?4 LIMIT 1",
                )
                .map_err(|err| internal_not_committed("sqlite_jump_ancestor", err.to_string()))?;
                let landed_opt: Option<i64> = jstmt
                    .query_row(
                        params![
                            scope.space_id.as_str(),
                            request.thread.as_str(),
                            request.leaf.get() as i64,
                            i64::from(anc_depth),
                        ],
                        |r| r.get(0),
                    )
                    .optional()
                    .map_err(|err| {
                        crate::sqlite_fast::map_interrupt_or_internal(err, "sqlite_jump_ancestor")
                    })?;
                let actual_anc = landed_opt.map(queue::seq_from_db).transpose()?;
                if actual_anc != Some(anc_seq) {
                    return Err(DomainError::validation(ValidationReason::InvalidRange).into());
                }
                anc_seq
            }
        };

        let mut wstmt = conn
            .prepare_cached(SQLITE_READ_CHAT_WIN_SQL_INNER)
            .map_err(|err| internal_not_committed("sqlite_read_chat_win", err.to_string()))?;

        let rows = wstmt
            .query_map(
                params![
                    scope.space_id.as_str(),
                    request.thread.as_str(),
                    window_tip.get() as i64,
                    i64::from(request.max_entries.get()),
                    request.after.map_or(0i64, |seq| seq.get() as i64),
                ],
                |r| {
                    Ok(RawChatEntryRow {
                        entry_seq: r.get(0)?,
                        parent_seq: r.get(1)?,
                        kind: r.get(2)?,
                        tool_call_id: r.get(3)?,
                        author_id: r.get(4)?,
                        agent_run_id: r.get(5)?,
                        inline_text: r.get(6)?,
                        payload_blake3: r.get(7)?,
                        referenced_notes_json: r.get(8)?,
                        ext_space_tainted: r.get(9)?,
                        is_chain_node: r.get(10)?,
                        branch_depth: r.get(11)?,
                        anc_16_seq: r.get(12)?,
                        anc_256_seq: r.get(13)?,
                        compacts_through: r.get(14)?,
                    })
                },
            )
            .map_err(|err| {
                crate::sqlite_fast::map_interrupt_or_internal(err, "sqlite_read_chat_win")
            })?;

        let mut raw_rows = Vec::with_capacity(usize::from(request.max_entries.get().min(256)));
        for item in rows {
            raw_rows.push(item.map_err(|err| {
                crate::sqlite_fast::map_interrupt_or_internal(err, "sqlite_read_chat_win")
            })?);
        }

        let mut entries = decode_and_authorize_branch_entries(
            auth,
            &srec.space,
            &thread_out,
            raw_rows,
            &mut taint,
        )?;
        filter_branch_referenced_notes_rusqlite(conn, &srec.space, auth, &mut entries)?;
        Ok(finalize_branch(
            thread_out,
            entries,
            request.after,
            leaf_egress,
        ))
    })();
    Ok((inner, taint.into_pending()))
}
