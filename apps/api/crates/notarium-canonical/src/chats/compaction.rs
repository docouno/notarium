//! A prefix checkpoint changes the prompt view while leaving the audit DAG alone.
use super::*;

// Historical empty human entries remain readable in the audit branch. Omit them
// from both live prompts and compaction windows before hydration adds group attribution.
fn empty_human(entry: &ChatEntry) -> bool {
    entry.kind == ChatEntryKind::Human
        && matches!(&entry.body, ChatBody::Inline(text) if text.is_empty())
}

pub(super) async fn context(
    store: &CanonicalStore,
    ctx: SpaceContext,
    request: ChatRead,
) -> Result<ChatBranch, PortError> {
    let mut branch = store.read_chat(ctx, request).await?;
    branch.entries.retain(|entry| !empty_human(entry));
    let Some(index) = branch
        .entries
        .iter()
        .rposition(|e| e.kind == ChatEntryKind::Compaction)
    else {
        return Ok(branch);
    };
    let through = branch.entries[index].compacts_through;
    if let Some(through) = through {
        let checkpoint = branch.entries.remove(index);
        branch
            .entries
            .retain(|entry| entry.seq > through && entry.kind != ChatEntryKind::Compaction);
        branch.entries.insert(0, checkpoint);
        branch.next_ancestor = branch.next_ancestor.filter(|next| *next > through);
    } else {
        branch.entries.drain(..index);
        branch.next_ancestor = None;
    }
    Ok(branch)
}

// A thread may accumulate more than a prompt window between AI activations.
// Walk only its parent chain inside one read snapshot. Keep the oldest page of
// live entries after the latest checkpoint together with their payload headers.
struct PrefixWindow {
    space: crate::runtime::SpaceRecord,
    thread_head: ThreadHeadRow,
    branch: ChatBranch,
    payloads: Vec<content::PayloadRow>,
    egress_scopes:
        std::collections::HashMap<i64, std::sync::Arc<notarium_core::ports::BranchEgressScope>>,
    blob_reads: std::collections::HashMap<
        notarium_core::ids::ContentDigest,
        crate::blobs::PreparedBlobRead,
    >,
    has_tail: bool,
    pending_taint: notarium_core::auth::PendingTaint,
}

#[derive(sqlx::FromRow)]
struct PrefixChainRow {
    entry_seq: i64,
    parent_seq: Option<i64>,
    revision_id: String,
    kind: String,
    human_origin: i32,
    tool_call_id: Option<String>,
    author_id: String,
    agent_run_id: Option<String>,
    inline_text: Option<String>,
    payload_blake3: Option<Vec<u8>>,
    referenced_notes_json: String,
    ext_space_tainted: i32,
    is_chain_node: i32,
    branch_depth: i32,
    anc_16_seq: Option<i64>,
    anc_256_seq: Option<i64>,
    created_space_seq: i64,
    body_format: i32,
    compacts_through: Option<i64>,
    has_branch_egress_json: i32,
    egress_anchor_seq: Option<i64>,
}

const MAX_PREFIX_SCAN_CHUNK: i32 = 512;

struct PrefixScanResult {
    checkpoint_seq: Option<i64>,
    any_tainted: bool,
    oldest_seqs: Vec<i64>,
    has_tail: bool,
    next_parent_seq: Option<i64>,
}

#[derive(Clone, Copy)]
struct PrefixScanQuery<'a> {
    space_id: &'a SpaceId,
    thread_id: &'a ChatThreadId,
    leaf: ThreadEntrySeq,
    min_exclusive: ThreadEntrySeq,
    keeper: Option<&'a AgentRunId>,
    stop_at_compaction: bool,
    limit: usize,
}

async fn entry_depth_tx(
    tx: &mut BackendConn<'_>,
    space_id: &SpaceId,
    thread_id: &ChatThreadId,
    seq: ThreadEntrySeq,
) -> Result<Option<i32>, PortError> {
    const SQL: &str = "SELECT CAST(branch_depth AS INTEGER) FROM chat_entries
                       WHERE space_id = $1 AND thread_id = $2 AND entry_seq = $3";
    match tx {
        BackendConn::Sqlite(conn) => {
            sqlx::query_scalar(SQL)
                .bind(space_id.as_str())
                .bind(thread_id.as_str())
                .bind(seq.get() as i64)
                .fetch_optional(&mut **conn)
                .await
        }
        BackendConn::Postgres(conn) => {
            sqlx::query_scalar(SQL)
                .bind(space_id.as_str())
                .bind(thread_id.as_str())
                .bind(seq.get() as i64)
                .fetch_optional(&mut **conn)
                .await
        }
    }
    .map_err(|error| crate::runtime::pg_read_error("chat_compaction_depth", error))
}

async fn latest_compaction_candidates_tx(
    tx: &mut BackendConn<'_>,
    space_id: &SpaceId,
    thread_id: &ChatThreadId,
    max_seq: i64,
    limit: i64,
) -> Result<Vec<(i64, i32)>, PortError> {
    const SQLITE_SQL: &str = include_str!("latest_compaction_candidates.sqlite.sql");
    const PG_SQL: &str = "SELECT entry_seq, CAST(branch_depth AS INTEGER)
                          FROM chat_entries
                          WHERE space_id = $1 AND thread_id = $2
                            AND kind = 'compaction' AND checkpoint_stale = 0
                            AND entry_seq <= $3
                          ORDER BY entry_seq DESC
                          LIMIT $4";
    match tx {
        BackendConn::Sqlite(conn) => {
            sqlx::query_as(SQLITE_SQL)
                .bind(space_id.as_str())
                .bind(thread_id.as_str())
                .bind(max_seq)
                .bind(limit)
                .fetch_all(&mut **conn)
                .await
        }
        BackendConn::Postgres(conn) => {
            sqlx::query_as(PG_SQL)
                .bind(space_id.as_str())
                .bind(thread_id.as_str())
                .bind(max_seq)
                .bind(limit)
                .fetch_all(&mut **conn)
                .await
        }
    }
    .map_err(|error| crate::runtime::pg_read_error("chat_compaction_candidates", error))
}

async fn scan_prefix_chain_tx(
    tx: &mut BackendConn<'_>,
    query: PrefixScanQuery<'_>,
    max_steps: i32,
) -> Result<PrefixScanResult, PortError> {
    let PrefixScanQuery {
        space_id,
        thread_id,
        leaf,
        min_exclusive,
        keeper,
        stop_at_compaction,
        limit,
    } = query;
    const SQLITE_SQL: &str = "WITH RECURSIVE chain(
            entry_seq, parent_seq, kind, is_empty_human, ext_space_tainted, n
        ) AS MATERIALIZED (
            SELECT entry_seq, parent_seq,
                   CASE WHEN checkpoint_stale <> 0 THEN 'redacted' ELSE kind END,
                   CASE WHEN checkpoint_stale = 0 AND kind = 'human' AND inline_text = '' THEN 1 ELSE 0 END,
                   CAST(ext_space_tainted AS INTEGER),
                   1
            FROM chat_entries
            WHERE space_id = $1 AND thread_id = $2 AND entry_seq = $3
              AND entry_seq > $4
              AND ($5 = '' OR agent_run_id = $5)
            UNION ALL
            SELECT e.entry_seq, e.parent_seq,
                   CASE WHEN e.checkpoint_stale <> 0 THEN 'redacted' ELSE e.kind END,
                   CASE WHEN e.checkpoint_stale = 0 AND e.kind = 'human' AND e.inline_text = '' THEN 1 ELSE 0 END,
                   CAST(e.ext_space_tainted AS INTEGER),
                   c.n + 1
            FROM chain c
            CROSS JOIN chat_entries e
            WHERE e.space_id = $1 AND e.thread_id = $2 AND e.entry_seq = c.parent_seq
              AND c.parent_seq IS NOT NULL
              AND c.parent_seq > $4
              AND ($6 = 0 OR c.kind <> 'compaction')
              AND ($5 = '' OR e.agent_run_id = $5)
              AND c.n < $8
        )
        SELECT 0 AS tag,
               COALESCE(MAX(CASE WHEN kind = 'compaction' THEN entry_seq END), 0) AS val,
               COALESCE(MAX(ext_space_tainted), 0) AS extra
        FROM chain
        UNION ALL
        SELECT 1 AS tag, entry_seq AS val, n AS extra
        FROM (
            SELECT entry_seq, n
            FROM chain
            WHERE kind <> 'redacted' AND kind <> 'compaction' AND is_empty_human = 0
            ORDER BY n DESC
            LIMIT $7
        ) oldest
        UNION ALL
        SELECT 2 AS tag, parent_seq AS val, 0 AS extra
        FROM chain
        WHERE n = $8
          AND parent_seq IS NOT NULL
          AND parent_seq > $4
          AND ($6 = 0 OR kind <> 'compaction')";
    const PG_SQL: &str = "WITH RECURSIVE chain(
            entry_seq, parent_seq, kind, is_empty_human, ext_space_tainted, n
        ) AS MATERIALIZED (
            SELECT entry_seq, parent_seq,
                   CASE WHEN checkpoint_stale <> 0 THEN 'redacted' ELSE kind END,
                   CASE WHEN checkpoint_stale = 0 AND kind = 'human' AND inline_text = '' THEN 1 ELSE 0 END,
                   CAST(ext_space_tainted AS INTEGER),
                   1
            FROM chat_entries
            WHERE space_id = $1 AND thread_id = $2 AND entry_seq = $3
              AND entry_seq > $4
              AND ($5 = '' OR agent_run_id = $5)
            UNION ALL
            SELECT e.entry_seq, e.parent_seq,
                   CASE WHEN e.checkpoint_stale <> 0 THEN 'redacted' ELSE e.kind END,
                   CASE WHEN e.checkpoint_stale = 0 AND e.kind = 'human' AND e.inline_text = '' THEN 1 ELSE 0 END,
                   CAST(e.ext_space_tainted AS INTEGER),
                   c.n + 1
            FROM chain c
            JOIN LATERAL (
                SELECT entry_seq, parent_seq, checkpoint_stale, kind, inline_text, ext_space_tainted, agent_run_id
                FROM chat_entries
                WHERE space_id = $1 AND thread_id = $2 AND entry_seq = c.parent_seq
                LIMIT 1
            ) e ON true
            WHERE c.parent_seq IS NOT NULL
              AND c.parent_seq > $4
              AND ($6 = 0 OR c.kind <> 'compaction')
              AND ($5 = '' OR e.agent_run_id = $5)
              AND c.n < $8
        )
        SELECT 0 AS tag,
               COALESCE(MAX(CASE WHEN kind = 'compaction' THEN entry_seq END), 0) AS val,
               COALESCE(MAX(ext_space_tainted), 0) AS extra
        FROM chain
        UNION ALL
        SELECT 1 AS tag, entry_seq AS val, n AS extra
        FROM (
            SELECT entry_seq, n
            FROM chain
            WHERE kind <> 'redacted' AND kind <> 'compaction' AND is_empty_human = 0
            ORDER BY n DESC
            LIMIT $7
        ) oldest
        UNION ALL
        SELECT 2 AS tag, parent_seq AS val, 0 AS extra
        FROM chain
        WHERE n = $8
          AND parent_seq IS NOT NULL
          AND parent_seq > $4
          AND ($6 = 0 OR kind <> 'compaction')";
    let keeper_str = keeper.map_or("", AgentRunId::as_str);
    let stop_flag: i32 = i32::from(stop_at_compaction);
    let fetch_limit = i64::try_from(limit + 1)
        .map_err(|_| DomainError::validation(ValidationReason::InvalidLimit))?;
    let rows: Vec<(i32, i64, i32)> = match tx {
        BackendConn::Sqlite(conn) => {
            sqlx::query_as(SQLITE_SQL)
                .bind(space_id.as_str())
                .bind(thread_id.as_str())
                .bind(leaf.get() as i64)
                .bind(min_exclusive.get() as i64)
                .bind(keeper_str)
                .bind(stop_flag)
                .bind(fetch_limit)
                .bind(max_steps)
                .fetch_all(&mut **conn)
                .await
        }
        BackendConn::Postgres(conn) => {
            sqlx::query_as(PG_SQL)
                .bind(space_id.as_str())
                .bind(thread_id.as_str())
                .bind(leaf.get() as i64)
                .bind(min_exclusive.get() as i64)
                .bind(keeper_str)
                .bind(stop_flag)
                .bind(fetch_limit)
                .bind(max_steps)
                .fetch_all(&mut **conn)
                .await
        }
    }
    .map_err(|error| crate::runtime::pg_read_error("chat_compaction_prefix_scan", error))?;

    let mut checkpoint_seq = None;
    let mut any_tainted = false;
    let mut next_parent_seq = None;
    let mut seqs_with_depth: Vec<(i64, i32)> = Vec::with_capacity(limit + 1);
    for (tag, val, extra) in rows {
        match tag {
            0 => {
                if val > 0 {
                    checkpoint_seq = Some(val);
                }
                if extra != 0 {
                    any_tainted = true;
                }
            }
            1 => {
                seqs_with_depth.push((val, extra));
            }
            2 => {
                next_parent_seq = Some(val);
            }
            _ => {}
        }
    }
    // Sort oldest-first (highest recursion depth `n` first) to keep ordering
    // independent of SQL UNION ALL row emission order.
    seqs_with_depth.sort_by_key(|a| std::cmp::Reverse(a.1));
    let has_tail = seqs_with_depth.len() > limit;
    seqs_with_depth.truncate(limit);
    let oldest_seqs = seqs_with_depth.into_iter().map(|(seq, _)| seq).collect();
    Ok(PrefixScanResult {
        checkpoint_seq,
        any_tainted,
        oldest_seqs,
        has_tail,
        next_parent_seq,
    })
}

/// Walk a parent chain in bounded `MAX_PREFIX_SCAN_CHUNK`-row CTE segments,
/// checking the command deadline between segments and keeping O(`limit + 1`)
/// oldest entries in memory instead of materializing an unbounded branch CTE.
async fn scan_prefix_chain_chunked_tx(
    tx: &mut BackendConn<'_>,
    deadline: &crate::domain::common::CommandDeadline,
    budget: &notarium_core::ports::CallBudget,
    query: PrefixScanQuery<'_>,
) -> Result<PrefixScanResult, PortError> {
    let mut cursor = Some(query.leaf);
    let mut checkpoint_seq = None;
    let mut any_tainted = false;
    let mut kept: Vec<i64> = Vec::new();
    let mut has_tail = false;
    let cap = query.limit + 1;
    while let Some(leaf) = cursor {
        deadline.remaining(budget)?;
        let chunk =
            scan_prefix_chain_tx(tx, PrefixScanQuery { leaf, ..query }, MAX_PREFIX_SCAN_CHUNK)
                .await?;
        if chunk.any_tainted {
            any_tainted = true;
        }
        if chunk.has_tail {
            has_tail = true;
        }
        if !chunk.oldest_seqs.is_empty() {
            // Every entry in this older chunk precedes all entries already in `kept`.
            let mut merged = chunk.oldest_seqs;
            if merged.len() < cap {
                let take = cap - merged.len();
                if kept.len() > take {
                    has_tail = true;
                }
                merged.extend(kept.into_iter().take(take));
            } else if !kept.is_empty() {
                has_tail = true;
            }
            if merged.len() > query.limit {
                has_tail = true;
                merged.truncate(query.limit);
            }
            kept = merged;
        }
        if let Some(cp) = chunk.checkpoint_seq {
            if checkpoint_seq.is_none() {
                checkpoint_seq = Some(cp);
            }
            if query.stop_at_compaction {
                break;
            }
        }
        cursor = chunk.next_parent_seq.map(queue::seq_from_db).transpose()?;
    }
    Ok(PrefixScanResult {
        checkpoint_seq,
        any_tainted,
        oldest_seqs: kept,
        has_tail,
        next_parent_seq: None,
    })
}

async fn load_prefix_rows_by_seq_tx(
    tx: &mut BackendConn<'_>,
    space_id: &SpaceId,
    thread_id: &ChatThreadId,
    seqs: &[i64],
) -> Result<std::collections::HashMap<i64, PrefixChainRow>, PortError> {
    if seqs.is_empty() {
        return Ok(std::collections::HashMap::new());
    }
    let rows: Vec<PrefixChainRow> = match tx {
        BackendConn::Sqlite(conn) => {
            let mut qb = sqlx::QueryBuilder::new(
                "SELECT e.entry_seq, e.parent_seq, e.revision_id,
                        CASE WHEN e.checkpoint_stale <> 0 THEN 'redacted' ELSE e.kind END AS kind,
                        CAST(e.human_origin AS INTEGER) AS human_origin, e.tool_call_id, e.author_id, e.agent_run_id, e.inline_text, e.payload_blake3,
                        e.referenced_notes_json, CAST(e.ext_space_tainted AS INTEGER) AS ext_space_tainted,
                        CAST(e.is_chain_node AS INTEGER) AS is_chain_node,
                        CAST(e.branch_depth AS INTEGER) AS branch_depth,
                        e.anc_16_seq, e.anc_256_seq, e.created_space_seq,
                        CAST(e.body_format AS INTEGER) AS body_format,
                        CASE WHEN e.checkpoint_stale <> 0 THEN NULL ELSE e.compacts_through END AS compacts_through,
                        CASE WHEN e.branch_egress_json IS NOT NULL THEN 1 ELSE 0 END AS has_branch_egress_json,
                        e.egress_anchor_seq
                 FROM chat_entries e
                 WHERE e.space_id = ",
            );
            qb.push_bind(space_id.as_str());
            qb.push(" AND e.thread_id = ");
            qb.push_bind(thread_id.as_str());
            qb.push(" AND e.entry_seq IN (");
            let mut sep = qb.separated(", ");
            for seq in seqs {
                sep.push_bind(*seq);
            }
            qb.push(")");
            qb.build_query_as::<PrefixChainRow>()
                .fetch_all(&mut **conn)
                .await
        }
        BackendConn::Postgres(conn) => {
            const PG_SQL: &str = "SELECT e.entry_seq, e.parent_seq, e.revision_id,
                        CASE WHEN e.checkpoint_stale <> 0 THEN 'redacted' ELSE e.kind END AS kind,
                        CAST(e.human_origin AS INTEGER) AS human_origin, e.tool_call_id, e.author_id, e.agent_run_id, e.inline_text, e.payload_blake3,
                        e.referenced_notes_json, CAST(e.ext_space_tainted AS INTEGER) AS ext_space_tainted,
                        CAST(e.is_chain_node AS INTEGER) AS is_chain_node,
                        CAST(e.branch_depth AS INTEGER) AS branch_depth,
                        e.anc_16_seq, e.anc_256_seq, e.created_space_seq,
                        CAST(e.body_format AS INTEGER) AS body_format,
                        CASE WHEN e.checkpoint_stale <> 0 THEN NULL ELSE e.compacts_through END AS compacts_through,
                        CASE WHEN e.branch_egress_json IS NOT NULL THEN 1 ELSE 0 END AS has_branch_egress_json,
                        e.egress_anchor_seq
                 FROM unnest($3::BIGINT[]) AS req(entry_seq)
                 JOIN LATERAL (
                     SELECT entry_seq, parent_seq, revision_id, checkpoint_stale, kind,
                            human_origin, tool_call_id, author_id, agent_run_id, inline_text, payload_blake3,
                            referenced_notes_json, ext_space_tainted, is_chain_node, branch_depth,
                            anc_16_seq, anc_256_seq, created_space_seq, body_format,
                            compacts_through, branch_egress_json, egress_anchor_seq
                     FROM chat_entries
                     WHERE space_id = $1 AND thread_id = $2 AND entry_seq = req.entry_seq
                     LIMIT 1
                 ) e ON true";
            sqlx::query_as(PG_SQL)
                .bind(space_id.as_str())
                .bind(thread_id.as_str())
                .bind(seqs)
                .fetch_all(&mut **conn)
                .await
        }
    }
    .map_err(|error| crate::runtime::pg_read_error("chat_compaction_prefix_rows", error))?;
    Ok(rows.into_iter().map(|row| (row.entry_seq, row)).collect())
}

fn decode_prefix_row(
    thread_id: &ChatThreadId,
    row: PrefixChainRow,
) -> Result<(ChatEntry, content::PayloadRow), PortError> {
    let entry = read::decode_chat_entry(
        thread_id,
        read::RawChatEntryRow {
            entry_seq: row.entry_seq,
            parent_seq: row.parent_seq,
            kind: row.kind.clone(),
            tool_call_id: row.tool_call_id.clone(),
            author_id: row.author_id.clone(),
            agent_run_id: row.agent_run_id.clone(),
            inline_text: row.inline_text.clone(),
            payload_blake3: row.payload_blake3.clone(),
            referenced_notes_json: row.referenced_notes_json,
            ext_space_tainted: i64::from(row.ext_space_tainted),
            is_chain_node: i64::from(row.is_chain_node),
            branch_depth: i64::from(row.branch_depth),
            anc_16_seq: row.anc_16_seq,
            anc_256_seq: row.anc_256_seq,
            compacts_through: row.compacts_through,
        },
    )?;
    let payload = content::PayloadRow {
        entry_seq: row.entry_seq,
        parent_seq: row.parent_seq,
        revision_id: row.revision_id,
        kind: row.kind,
        human_origin: row.human_origin,
        author_id: row.author_id,
        agent_run_id: row.agent_run_id,
        tool_call_id: row.tool_call_id,
        inline_text: row.inline_text,
        payload_blake3: row.payload_blake3,
        ext_space_tainted: row.ext_space_tainted,
        body_format: row.body_format,
        created_space_seq: row.created_space_seq,
        branch_depth: row.branch_depth,
        has_branch_egress_json: row.has_branch_egress_json,
        egress_anchor_seq: row.egress_anchor_seq,
    };
    Ok((entry, payload))
}

async fn oldest_prefix(
    store: &CanonicalStore,
    ctx: SpaceContext,
    request: ChatRead,
) -> Result<PrefixWindow, PortError> {
    let floor = request.after.unwrap_or(ThreadEntrySeq::ZERO);
    if request.before.is_some() || request.leaf == ThreadEntrySeq::ZERO || floor > request.leaf {
        return Err(DomainError::validation(ValidationReason::InvalidRange).into());
    }
    let deadline = crate::domain::common::CommandDeadline::start(&ctx.budget, "chat_prompt_prefix");
    let limit = usize::from(request.max_entries.get());
    let budget = ctx.budget.clone();
    let tx_budget = budget.clone();
    let scope = ctx.scope().clone();
    let auth = ctx.auth().clone();
    let uses_s3 = store.uses_s3_blobs();
    let keeper = match auth.kind() {
        PrincipalKind::Keeper(run) => Some(run.clone()),
        _ => None,
    };

    let (tx_result, pending_taint) = store
        .with_read_tx_budget_pg_local_sql(
            Some(&tx_budget),
            Some("SET LOCAL enable_seqscan = off"),
            move |tx| {
                Box::pin(async move {
                    let space = load_space_record(tx, &scope.space_id).await?;
                    space.scope.check(&scope)?;
                    if auth.is_search_indexing() || space.space.kind == SpaceKind::Instance {
                        return Err(DomainError::ResourceNotFound.into());
                    }
                    let boundary = auth.check_space_boundary(&space.space)?;
                    let mut taint = notarium_core::auth::TaintScope::new(&auth);
                    taint.stage(boundary);

                    let inner = async {
                        let th = load_thread_head_tx(tx, &scope.space_id, &request.thread).await?;
                        auth.can_view_chat_thread(
                            &space.space,
                            &request.thread,
                            th.kind,
                            &th.owner,
                            th.project_folder.as_ref(),
                            false,
                        )?;
                        let thread_taint_mask = th.taint_mask();
                        let thread_tainted = thread_taint_mask != 0;
                        taint.stage(auth.check_chat_thread_read_mask(
                            &space.space,
                            &request.thread,
                            th.kind,
                            &th.owner,
                            th.project_folder.as_ref(),
                            thread_taint_mask,
                        )?);
                        require_leaf_exists_tx(tx, &scope.space_id, &request.thread, request.leaf)
                            .await?;

                        deadline.remaining(&budget)?;
                        let mut any_tainted = thread_tainted;
                        let mut checkpoint: Option<(ChatEntry, content::PayloadRow)> = None;
                        let leaf_depth = if keeper.is_none() {
                            entry_depth_tx(tx, &scope.space_id, &request.thread, request.leaf)
                                .await?
                        } else {
                            None
                        };

                        // Keyset-paged skip-list jump for long non-keeper branches: batches
                        // distinct candidate depths per page and scans disjoint fixed bands
                        // to stay bounded within the read snapshot deadline.
                        let fast_plan = if let Some(leaf_depth) = leaf_depth
                            && leaf_depth > (limit as i32) + 64
                        {
                            const CANDIDATE_PAGE: i64 = 64;
                            const MAX_FAST_CANDIDATE_PAGES: usize = 32;
                            let mut matched_cp: Option<(i64, i32)> = None;
                            let mut cursor_max = request.leaf.get() as i64;
                            let mut depth_ancestors: std::collections::BTreeMap<i32, Option<i64>> =
                                std::collections::BTreeMap::new();
                            depth_ancestors.insert(leaf_depth, Some(request.leaf.get() as i64));
                            let mut spine_cached_floor: Option<i32> = None;
                            let mut candidate_pages = 0usize;
                            let mut fast_aborted = false;
                            loop {
                                deadline.remaining(&budget)?;
                                if candidate_pages >= MAX_FAST_CANDIDATE_PAGES {
                                    fast_aborted = true;
                                    break;
                                }
                                candidate_pages += 1;
                                let candidates = latest_compaction_candidates_tx(
                                    tx,
                                    &scope.space_id,
                                    &request.thread,
                                    cursor_max,
                                    CANDIDATE_PAGE,
                                )
                                .await?;
                                let page_len = candidates.len();
                                // Check the newest live compaction candidate first: when the
                                // active branch owns a checkpoint, this hits in a single jump
                                // without probing older candidates on the page.
                                if let Some(&(first_seq, first_depth)) = candidates.first()
                                    && first_seq > floor.get() as i64
                                    && first_depth >= 0
                                    && first_depth <= leaf_depth
                                {
                                    let anc_seq = if let Some(&cached) =
                                        depth_ancestors.get(&first_depth)
                                    {
                                        cached
                                    } else {
                                        deadline.remaining(&budget)?;
                                        let start_seq = depth_ancestors
                                            .range((first_depth + 1)..)
                                            .find_map(|(_, seq)| *seq)
                                            .map(queue::seq_from_db)
                                            .transpose()?
                                            .unwrap_or(request.leaf);
                                        let resolved = super::jump_to_ancestor_at_depth_tx(
                                            tx,
                                            &scope.space_id,
                                            &request.thread,
                                            start_seq,
                                            first_depth as u32,
                                        )
                                        .await?
                                        .map(|seq| seq.get() as i64);
                                        depth_ancestors.insert(first_depth, resolved);
                                        resolved
                                    };
                                    if anc_seq == Some(first_seq) {
                                        matched_cp = Some((first_seq, first_depth));
                                        break;
                                    }
                                }
                                let mut needed_depths: std::collections::BTreeSet<i32> =
                                    std::collections::BTreeSet::new();
                                for &(cand_seq, cand_depth) in &candidates {
                                    if cand_seq <= floor.get() as i64 {
                                        break;
                                    }
                                    if cand_depth >= 0
                                        && cand_depth <= leaf_depth
                                        && !depth_ancestors.contains_key(&cand_depth)
                                    {
                                        needed_depths.insert(cand_depth);
                                    }
                                }
                                // Extend the mod-256 spine lazily down to the lowest depth needed
                                // on this page (O((leaf_depth - min_needed) / 256) hops), then
                                // resolve all uncached depths in one batched CTE query.
                                if !needed_depths.is_empty() {
                                    let min_needed = needed_depths.first().copied().unwrap_or(0);
                                    let needed_floor = (min_needed.max(0) / 256) * 256;
                                    if spine_cached_floor.is_none_or(|f| f > needed_floor)
                                        && (needed_depths.len() > 1 || candidate_pages > 1)
                                    {
                                        deadline.remaining(&budget)?;
                                        ensure_leaf_spine_cached_tx(
                                            tx,
                                            &scope.space_id,
                                            &request.thread,
                                            request.leaf,
                                            leaf_depth,
                                            min_needed,
                                            &mut depth_ancestors,
                                            &mut spine_cached_floor,
                                        )
                                        .await?;
                                    }
                                    let mut batch_reqs: Vec<(ChatThreadId, ThreadEntrySeq, u32)> =
                                        Vec::new();
                                    let mut batch_depths: Vec<(i32, ThreadEntrySeq)> = Vec::new();
                                    for d in needed_depths {
                                        if depth_ancestors.contains_key(&d) {
                                            continue;
                                        }
                                        let start_seq = depth_ancestors
                                            .range((d + 1)..)
                                            .find_map(|(_, seq)| *seq)
                                            .map(queue::seq_from_db)
                                            .transpose()?
                                            .unwrap_or(request.leaf);
                                        batch_reqs.push((request.thread.clone(), start_seq, d as u32));
                                        batch_depths.push((d, start_seq));
                                    }
                                    if !batch_reqs.is_empty() {
                                        deadline.remaining(&budget)?;
                                        let resolved_map =
                                            super::search::jump_to_ancestors_at_depth_batch_tx(
                                                tx,
                                                &scope.space_id,
                                                &batch_reqs,
                                            )
                                            .await?;
                                        for (d, start_seq) in batch_depths {
                                            let resolved = resolved_map
                                                .get(&(request.thread.clone(), start_seq, d as u32))
                                                .map(|seq| seq.get() as i64);
                                            depth_ancestors.insert(d, resolved);
                                        }
                                    }
                                }
                                let mut last_seq = cursor_max;
                                for (cand_seq, cand_depth) in candidates {
                                    last_seq = cand_seq;
                                    if cand_seq <= floor.get() as i64 {
                                        break;
                                    }
                                    if cand_depth > leaf_depth || cand_depth < 0 {
                                        continue;
                                    }
                                    let anc_seq =
                                        depth_ancestors.get(&cand_depth).copied().flatten();
                                    if anc_seq == Some(cand_seq) {
                                        matched_cp = Some((cand_seq, cand_depth));
                                        break;
                                    }
                                }
                                if matched_cp.is_some()
                                    || page_len < CANDIDATE_PAGE as usize
                                    || last_seq <= 1
                                    || last_seq <= floor.get() as i64
                                {
                                    break;
                                }
                                cursor_max = last_seq - 1;
                            }
                            if fast_aborted {
                                None
                            } else {
                                let (through, through_depth) = if let Some((cp_seq, cp_depth)) =
                                    matched_cp
                                {
                                    deadline.remaining(&budget)?;
                                    let mut cp_map = load_prefix_rows_by_seq_tx(
                                        tx,
                                        &scope.space_id,
                                        &request.thread,
                                        &[cp_seq],
                                    )
                                    .await?;
                                    let cp_raw = cp_map.remove(&cp_seq).ok_or_else(|| {
                                        internal_not_committed(
                                            "missing_compaction_checkpoint",
                                            "compaction checkpoint disappeared inside read snapshot",
                                        )
                                    })?;
                                    let (cp_entry, cp_payload) =
                                        decode_prefix_row(&request.thread, cp_raw)?;
                                    if cp_entry.tainted {
                                        any_tainted = true;
                                    }
                                    let through = cp_entry.compacts_through.unwrap_or(cp_entry.seq);
                                    let through_depth = if through == cp_entry.seq {
                                        cp_depth
                                    } else {
                                        entry_depth_tx(
                                            tx,
                                            &scope.space_id,
                                            &request.thread,
                                            through,
                                        )
                                        .await?
                                        .unwrap_or(-1)
                                    };
                                    checkpoint = Some((cp_entry, cp_payload));
                                    if floor > through {
                                        let floor_depth = entry_depth_tx(
                                            tx,
                                            &scope.space_id,
                                            &request.thread,
                                            floor,
                                        )
                                        .await?
                                        .filter(|&d| d >= 0 && d <= leaf_depth);
                                        let floor_on_branch = if let Some(fd) = floor_depth {
                                            super::jump_to_ancestor_at_depth_tx(
                                                tx,
                                                &scope.space_id,
                                                &request.thread,
                                                request.leaf,
                                                fd as u32,
                                            )
                                            .await?
                                                == Some(floor)
                                        } else {
                                            false
                                        };
                                        let eff_depth = if floor_on_branch {
                                            through_depth.max(floor_depth.unwrap_or(through_depth))
                                        } else {
                                            through_depth
                                        };
                                        (floor, eff_depth)
                                    } else {
                                        (through, through_depth)
                                    }
                                } else if floor > ThreadEntrySeq::ZERO {
                                    let floor_depth =
                                        entry_depth_tx(tx, &scope.space_id, &request.thread, floor)
                                            .await?
                                            .filter(|&d| d >= 0 && d <= leaf_depth);
                                    let floor_on_branch = if let Some(fd) = floor_depth {
                                        super::jump_to_ancestor_at_depth_tx(
                                            tx,
                                            &scope.space_id,
                                            &request.thread,
                                            request.leaf,
                                            fd as u32,
                                        )
                                        .await?
                                            == Some(floor)
                                    } else {
                                        false
                                    };
                                    (
                                        floor,
                                        if floor_on_branch {
                                            floor_depth.unwrap_or(-1)
                                        } else {
                                            -1
                                        },
                                    )
                                } else {
                                    (ThreadEntrySeq::ZERO, -1)
                                };
                                let mut band_floor = through;
                                let mut band_depth = through_depth;
                                let mut collected: Vec<i64> = Vec::with_capacity(limit);
                                let mut band_has_tail = false;
                                loop {
                                    deadline.remaining(&budget)?;
                                    let is_first_band = band_depth == through_depth;
                                    if !is_first_band && band_depth < leaf_depth {
                                        let desired_floor = band_depth.max(0);
                                        let desired_aligned = (desired_floor / 256) * 256;
                                        if spine_cached_floor.is_none_or(|f| f > desired_aligned) {
                                            ensure_leaf_spine_cached_tx(
                                                tx,
                                                &scope.space_id,
                                                &request.thread,
                                                request.leaf,
                                                leaf_depth,
                                                desired_floor,
                                                &mut depth_ancestors,
                                                &mut spine_cached_floor,
                                            )
                                            .await?;
                                        }
                                    }
                                    // Fast-forward past `band_floor` in memory using already-cached
                                    // spine ancestors (entry_seq increases strictly with branch_depth
                                    // along any single branch).
                                    if band_floor > ThreadEntrySeq::ZERO && band_depth < leaf_depth
                                    {
                                        let floor_raw = band_floor.get() as i64;
                                        if let Some(skipped_depth) = depth_ancestors
                                            .range((band_depth + 1)..=leaf_depth)
                                            .filter_map(|(&d, seq)| {
                                                seq.and_then(|s| (s <= floor_raw).then_some(d))
                                            })
                                            .next_back()
                                        {
                                            band_depth = skipped_depth;
                                        }
                                    }
                                    let step = if is_first_band {
                                        ((limit as i32) + 64).min(MAX_PREFIX_SCAN_CHUNK)
                                    } else {
                                        MAX_PREFIX_SCAN_CHUNK
                                    };
                                    let mut target_depth =
                                        band_depth.saturating_add(step).min(leaf_depth);
                                    // Align subsequent band boundaries onto cached mod-256 spine
                                    // nodes (step in [257, 512] <= MAX_PREFIX_SCAN_CHUNK) to avoid
                                    // per-band ancestor jump SQL calls.
                                    if !is_first_band
                                        && target_depth < leaf_depth
                                        && !depth_ancestors.contains_key(&target_depth)
                                    {
                                        let snapped = ((band_depth.max(0) / 256) + 2) * 256;
                                        if snapped > band_depth
                                            && snapped < leaf_depth
                                            && depth_ancestors.contains_key(&snapped)
                                        {
                                            target_depth = snapped;
                                        }
                                    }
                                    let anchor = if target_depth >= leaf_depth {
                                        request.leaf
                                    } else if let Some(&cached) =
                                        depth_ancestors.get(&target_depth)
                                    {
                                        match cached {
                                            Some(raw) => queue::seq_from_db(raw)?,
                                            None => {
                                                checkpoint = None;
                                                break None;
                                            }
                                        }
                                    } else {
                                        let start_seq = depth_ancestors
                                            .range((target_depth + 1)..)
                                            .find_map(|(_, seq)| *seq)
                                            .map(queue::seq_from_db)
                                            .transpose()?
                                            .unwrap_or(request.leaf);
                                        let Some(seq) = super::jump_to_ancestor_at_depth_tx(
                                            tx,
                                            &scope.space_id,
                                            &request.thread,
                                            start_seq,
                                            target_depth.max(0) as u32,
                                        )
                                        .await?
                                        else {
                                            checkpoint = None;
                                            break None;
                                        };
                                        depth_ancestors
                                            .insert(target_depth, Some(seq.get() as i64));
                                        seq
                                    };
                                    if anchor > band_floor {
                                        let need = limit.saturating_sub(collected.len());
                                        let scan = scan_prefix_chain_chunked_tx(
                                            tx,
                                            &deadline,
                                            &budget,
                                            PrefixScanQuery {
                                                space_id: &scope.space_id,
                                                thread_id: &request.thread,
                                                leaf: anchor,
                                                min_exclusive: band_floor,
                                                keeper: None,
                                                stop_at_compaction: false,
                                                limit: need,
                                            },
                                        )
                                        .await?;
                                        if scan.any_tainted {
                                            any_tainted = true;
                                        }
                                        collected.extend(scan.oldest_seqs);
                                        if scan.has_tail {
                                            band_has_tail = true;
                                        }
                                    }
                                    // When a compaction checkpoint occupies slot 0, `limit`
                                    // post-checkpoint entries already guarantee `retained.len()
                                    // = 1 + limit > limit` (`has_tail = true`), so stop now.
                                    if (checkpoint.is_some() && collected.len() >= limit)
                                        || (collected.len() >= limit && band_has_tail)
                                        || target_depth >= leaf_depth
                                    {
                                        break Some((collected, band_has_tail));
                                    }
                                    band_floor = band_floor.max(anchor);
                                    band_depth = target_depth;
                                }
                            }
                        } else {
                            None
                        };

                        let (selected_seqs, mut has_tail) = if let Some(pair) = fast_plan {
                            pair
                        } else {
                            let first_scan = scan_prefix_chain_chunked_tx(
                                tx,
                                &deadline,
                                &budget,
                                PrefixScanQuery {
                                    space_id: &scope.space_id,
                                    thread_id: &request.thread,
                                    leaf: request.leaf,
                                    min_exclusive: floor,
                                    keeper: keeper.as_ref(),
                                    stop_at_compaction: true,
                                    limit,
                                },
                            )
                            .await?;
                            if first_scan.any_tainted {
                                any_tainted = true;
                            }
                            if let Some(cp_seq) = first_scan.checkpoint_seq {
                                deadline.remaining(&budget)?;
                                let mut cp_map = load_prefix_rows_by_seq_tx(
                                    tx,
                                    &scope.space_id,
                                    &request.thread,
                                    &[cp_seq],
                                )
                                .await?;
                                let cp_raw = cp_map.remove(&cp_seq).ok_or_else(|| {
                                    internal_not_committed(
                                        "missing_compaction_checkpoint",
                                        "compaction checkpoint disappeared inside read snapshot",
                                    )
                                })?;
                                let (cp_entry, cp_payload) =
                                    decode_prefix_row(&request.thread, cp_raw)?;
                                if cp_entry.tainted {
                                    any_tainted = true;
                                }
                                let through = cp_entry.compacts_through.unwrap_or(cp_entry.seq);
                                let cp_entry_seq = cp_entry.seq;
                                checkpoint = Some((cp_entry, cp_payload));
                                if through < cp_entry_seq {
                                    deadline.remaining(&budget)?;
                                    let second_scan = scan_prefix_chain_chunked_tx(
                                        tx,
                                        &deadline,
                                        &budget,
                                        PrefixScanQuery {
                                            space_id: &scope.space_id,
                                            thread_id: &request.thread,
                                            leaf: request.leaf,
                                            min_exclusive: through.max(floor),
                                            keeper: keeper.as_ref(),
                                            stop_at_compaction: false,
                                            limit,
                                        },
                                    )
                                    .await?;
                                    if second_scan.any_tainted {
                                        any_tainted = true;
                                    }
                                    (second_scan.oldest_seqs, second_scan.has_tail)
                                } else {
                                    (first_scan.oldest_seqs, first_scan.has_tail)
                                }
                            } else {
                                (first_scan.oldest_seqs, first_scan.has_tail)
                            }
                        };

                        if any_tainted && thread_taint_mask == 0 {
                            taint.stage(auth.check_chat_thread_read(
                                &space.space,
                                &request.thread,
                                th.kind,
                                &th.owner,
                                th.project_folder.as_ref(),
                                true,
                            )?);
                        }

                        deadline.remaining(&budget)?;
                        let mut row_map = load_prefix_rows_by_seq_tx(
                            tx,
                            &scope.space_id,
                            &request.thread,
                            &selected_seqs,
                        )
                        .await?;
                        let mut retained: Vec<(ChatEntry, content::PayloadRow)> =
                            Vec::with_capacity(
                                selected_seqs.len() + usize::from(checkpoint.is_some()),
                            );
                        if let Some(cp) = checkpoint {
                            retained.push(cp);
                        }
                        for seq in selected_seqs {
                            let raw = row_map.remove(&seq).ok_or_else(|| {
                                internal_not_committed(
                                    "missing_prefix_entry",
                                    "chat prefix entry disappeared inside read snapshot",
                                )
                            })?;
                            retained.push(decode_prefix_row(&request.thread, raw)?);
                        }
                        if retained.len() > limit {
                            retained.truncate(limit);
                            has_tail = true;
                        }
                        let thread = ChatThread {
                            id: th.thread_id.clone(),
                            space: scope.space_id.clone(),
                            kind: th.kind,
                            owner: th.owner.clone(),
                            project_folder: th.project_folder.clone(),
                            head: th.head_leaf_seq,
                            revision: th.head_rev_id.clone(),
                            updated_seq: th.updated_seq,
                            tainted: thread_tainted,
                            taint_mask: thread_taint_mask,
                            title: Arc::from(th.title.as_str()),
                            active_run: th.active_run_id.clone(),
                        };
                        let mut entries = Vec::with_capacity(retained.len());
                        let mut payloads = Vec::with_capacity(retained.len());
                        for (entry, payload) in retained {
                            entries.push(entry);
                            payloads.push(payload);
                        }
                        super::filter_branch_referenced_notes_tx(
                            tx,
                            &space.space,
                            &auth,
                            &mut entries,
                        )
                        .await?;
                        let mut anchor_bytes = 0usize;
                        let egress_scopes = content::load_egress_scopes_for_rows_tx(
                            tx,
                            &scope.space_id,
                            &request.thread,
                            &payloads,
                            &mut anchor_bytes,
                        )
                        .await?;
                        let digests = content::collect_payload_digests(&payloads)?;
                        let blob_reads = crate::blobs::load_active_blob_reads_batch_tx(
                            tx,
                            &scope.space_id,
                            &digests,
                            uses_s3,
                        )
                        .await?;
                        let leaf_egress = super::read::load_leaf_egress_tx(
                            tx,
                            &scope.space_id,
                            &request.thread,
                            request.leaf,
                        )
                        .await?;
                        Ok((
                            space,
                            th,
                            ChatBranch {
                                thread,
                                entries,
                                next_ancestor: None,
                                leaf_egress,
                            },
                            payloads,
                            egress_scopes,
                            blob_reads,
                            has_tail,
                        ))
                    }
                    .await;
                    Ok((inner, taint.into_pending()))
                })
            },
        )
        .await?;
    let (space, thread_head, branch, payloads, egress_scopes, blob_reads, has_tail) =
        match tx_result {
            Ok(found) => found,
            Err(err) => {
                if let Err(deadline_err) = deadline.remaining(&ctx.budget) {
                    pending_taint.discard();
                    return Err(deadline_err);
                }
                return pending_taint.finish_boundary(ctx.auth(), Err(err));
            }
        };
    Ok(PrefixWindow {
        space,
        thread_head,
        branch,
        payloads,
        egress_scopes,
        blob_reads,
        has_tail,
        pending_taint,
    })
}

pub(super) async fn hydrated_prefix(
    store: &CanonicalStore,
    ctx: SpaceContext,
    request: ChatRead,
) -> Result<notarium_core::ports::ChatCompactionPrefix, PortError> {
    const COMPACTION_HYDRATION_BYTE_LIMIT: usize = 9 * 1024 * 1024;
    let deadline =
        crate::domain::common::CommandDeadline::start(&ctx.budget, "hydrate_prompt_prefix");
    let started = tokio::time::Instant::now();
    let mut window = oldest_prefix(store, ctx.clone(), request).await?;
    let pending_taint = window.pending_taint;
    let hydrated = content::hydrate_payloads_bounded(
        store,
        ctx.auth(),
        &window.space,
        &window.thread_head,
        window.payloads,
        &window.egress_scopes,
        &window.blob_reads,
        &ctx.budget,
        started,
        deadline,
        Some(COMPACTION_HYDRATION_BYTE_LIMIT),
    )
    .await;
    let (contents, truncated_len) = match hydrated {
        Ok(ok) => ok,
        Err(err) => {
            if let Err(deadline_err) = deadline.remaining(&ctx.budget) {
                pending_taint.discard();
                return Err(deadline_err);
            }
            return pending_taint.finish_boundary(ctx.auth(), Err(err));
        }
    };
    if let Some(kept_len) = truncated_len {
        window.branch.entries.truncate(kept_len);
        window.has_tail = true;
    }
    pending_taint.commit(ctx.auth());
    Ok(notarium_core::ports::ChatCompactionPrefix {
        branch: window.branch,
        contents,
        has_tail: window.has_tail,
    })
}

/// Lazily extends `depth_ancestors` along `leaf`'s mod-256 spine down to
/// `min_depth` (`O((start_depth - target_floor) / 256)` hops) so deep threads
/// with recent checkpoints avoid walking all the way to depth 0 while still
/// guaranteeing `<= 16` `anc_16_seq` hops for every probed depth above `min_depth`.
#[allow(clippy::too_many_arguments)]
async fn ensure_leaf_spine_cached_tx(
    tx: &mut BackendConn<'_>,
    space_id: &SpaceId,
    thread_id: &ChatThreadId,
    leaf: ThreadEntrySeq,
    leaf_depth: i32,
    min_depth: i32,
    depth_ancestors: &mut std::collections::BTreeMap<i32, Option<i64>>,
    spine_cached_floor: &mut Option<i32>,
) -> Result<(), PortError> {
    if leaf_depth < 256 {
        *spine_cached_floor = Some(0);
        return Ok(());
    }
    let target_floor = (min_depth.max(0) / 256) * 256;
    if spine_cached_floor.is_some_and(|cached| cached <= target_floor) {
        return Ok(());
    }
    let (start_depth, start_seq) = if let Some(prev_floor) = *spine_cached_floor
        && prev_floor > target_floor
        && let Some(Some(prev_seq)) = depth_ancestors.get(&prev_floor).copied()
    {
        (prev_floor, prev_seq)
    } else {
        let aligned_depth = (leaf_depth / 256) * 256;
        let aligned_seq = if aligned_depth == leaf_depth {
            leaf.get() as i64
        } else if let Some(&cached) = depth_ancestors.get(&aligned_depth) {
            let Some(seq) = cached else {
                return Ok(());
            };
            seq
        } else {
            let Some(seq) = super::jump_to_ancestor_at_depth_tx(
                tx,
                space_id,
                thread_id,
                leaf,
                aligned_depth as u32,
            )
            .await?
            else {
                return Ok(());
            };
            let raw = seq.get() as i64;
            depth_ancestors.insert(aligned_depth, Some(raw));
            raw
        };
        (aligned_depth, aligned_seq)
    };
    if start_depth <= target_floor {
        *spine_cached_floor = Some(start_depth);
        return Ok(());
    }
    if let Some(spine_edges) = super::walk_anc_256_spine_tx(
        tx,
        space_id,
        thread_id,
        &[start_seq],
        target_floor as u32,
        None,
    )
    .await?
    {
        for (seq, (depth, _)) in spine_edges {
            if let Ok(d_i32) = i32::try_from(depth) {
                depth_ancestors.entry(d_i32).or_insert(Some(seq));
            }
        }
        *spine_cached_floor = Some(target_floor);
    }
    Ok(())
}
