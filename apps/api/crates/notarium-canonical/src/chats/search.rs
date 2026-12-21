//! Search admission for active chat entries and bounded historical seed pages.

use super::{
    ThreadAccessRow, jump_to_ancestor_at_depth_tx, load_entry_depth_tx, load_thread_heads_batch_tx,
};
use crate::{
    CanonicalStore,
    changes::list_thread_keys_at_or_below_cutoff_tx,
    codec::{RevisionMetadataPayload, internal_not_committed},
    domain::common::CommandDeadline,
    runtime::{
        SpaceRecord, load_space_record, pg_read_error, read_immutable_revision_tx,
        validate_snapshot_cutoff_tx,
    },
    sql_exec::BackendConn,
};
use futures_util::stream::{self, StreamExt};
use notarium_core::ports::ChatInputBody;
use notarium_core::{
    DomainError,
    auth::{Space, SpaceKind, SpaceLifecycle},
    error::{PortError, ValidationReason},
    ids::{ChatThreadId, ContentDigest, FolderId, PrincipalId, SpaceId, SpaceSeq, ThreadEntrySeq},
    model::HistoryScope,
    ports::{
        CallBudget, ChatThreadKind, PageLimit, ServiceAuthority, ServicePurpose, SpaceContext,
    },
};
use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    sync::Arc,
    time::Duration,
};

#[derive(Clone)]
pub struct PreparedSearchChatHits {
    pub hits: Vec<HydratedChatHit>,
    pub truncated: bool,
    pub overflow_witness: Option<(ChatThreadId, ThreadEntrySeq)>,
    pub lost: bool,
    pub byte_capped: bool,
}

#[derive(Clone)]
pub struct HydratedChatHit {
    pub thread: ChatThreadId,
    pub entry: ThreadEntrySeq,
    pub kind: ChatThreadKind,
    pub project_folder: Option<FolderId>,
    pub owner: PrincipalId,
    pub author: PrincipalId,
    pub text: String,
}

/// The current audience, reachable keys and their branch taint share one canonical read.
pub struct SearchDeliveryAdmission {
    pub space: Space,
    pub head: SpaceSeq,
    pub entries: BTreeMap<(ChatThreadId, ThreadEntrySeq), u32>,
}

pub struct SearchChatEntriesPage {
    pub entries: Vec<HydratedChatHit>,
    /// An inclusive cursor to the next parent on the pinned chain.
    pub next_before: Option<ThreadEntrySeq>,
}

/// Fast-path classification for incremental chat search indexing between two cuts.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SearchChatDeltaPlan {
    /// Active chain tip, metadata, and redaction/compaction state are unchanged.
    Unchanged,
    /// Active chain strictly extended `stop_at` without redaction or compaction.
    /// Walk from the tip and stop at `stop_at`; no previously indexed entries were removed.
    AppendOnly { stop_at: ThreadEntrySeq },
    /// Thread was created, switched branches, compacted, redacted, or changed metadata;
    /// reconcile the full active chain.
    FullReconcile,
}

#[derive(Clone, sqlx::FromRow)]
struct Entry {
    entry_seq: i64,
    parent_seq: Option<i64>,
    branch_depth: i64,
    kind: String,
    author_id: String,
    body_format: i32,
    inline_text: Option<String>,
    payload_blake3: Option<Vec<u8>>,
    checkpoint_stale: i64,
    ext_space_tainted: i64,
}
impl Entry {
    fn searchable(&self) -> bool {
        self.kind != "redacted" && self.checkpoint_stale == 0
    }
    fn tainted(&self) -> bool {
        self.ext_space_tainted != 0
    }
    fn seq(&self) -> Result<ThreadEntrySeq, PortError> {
        entry_seq(self.entry_seq)
    }
    fn depth(&self) -> Result<u32, PortError> {
        u32::try_from(self.branch_depth)
            .map_err(|_| internal_not_committed("search_chat_depth", "invalid branch depth"))
    }
}

#[derive(sqlx::FromRow)]
struct BatchEntry {
    thread_id: String,
    entry_seq: i64,
    parent_seq: Option<i64>,
    branch_depth: i64,
    kind: String,
    author_id: String,
    body_format: i32,
    inline_text: Option<String>,
    payload_blake3: Option<Vec<u8>>,
    checkpoint_stale: i64,
    ext_space_tainted: i64,
}
impl BatchEntry {
    fn into_parts(self) -> Result<(ChatThreadId, Entry), PortError> {
        Ok((
            ChatThreadId::parse(&self.thread_id)?,
            Entry {
                entry_seq: self.entry_seq,
                parent_seq: self.parent_seq,
                branch_depth: self.branch_depth,
                kind: self.kind,
                author_id: self.author_id,
                body_format: self.body_format,
                inline_text: self.inline_text,
                payload_blake3: self.payload_blake3,
                checkpoint_stale: self.checkpoint_stale,
                ext_space_tainted: self.ext_space_tainted,
            },
        ))
    }
}

fn entry_seq(raw: i64) -> Result<ThreadEntrySeq, PortError> {
    Ok(ThreadEntrySeq::new(u64::try_from(raw).map_err(|_| {
        internal_not_committed("search_chat_seq", "negative entry sequence")
    })?)?)
}

impl CanonicalStore {
    pub async fn list_searchable_threads_seed_page(
        &self,
        authority: &ServiceAuthority,
        budget: &CallBudget,
        scope: &HistoryScope,
        cutoff: SpaceSeq,
        after_thread: Option<&ChatThreadId>,
        limit: PageLimit,
    ) -> Result<(Vec<ChatThreadId>, Option<ChatThreadId>), PortError> {
        authority.require(ServicePurpose::Search)?;
        let scope = scope.clone();
        let after = after_thread.cloned();
        let limit = usize::from(limit.get());
        self.with_read_tx_budget(Some(budget), |tx| {
            Box::pin(async move {
                active_space(tx, &scope).await?;
                let cutoff = validate_snapshot_cutoff_tx(tx, &scope, Some(cutoff)).await?;
                let mut keys = list_thread_keys_at_or_below_cutoff_tx(
                    tx,
                    &scope,
                    cutoff,
                    after.as_ref().map(ChatThreadId::as_str),
                    limit as i64 + 1,
                )
                .await?
                .iter()
                .map(|key| ChatThreadId::parse(key))
                .collect::<Result<Vec<_>, _>>()?;
                let next = (keys.len() > limit).then(|| keys[limit - 1].clone());
                keys.truncate(limit);
                Ok((keys, next))
            })
        })
        .await
    }

    /// Classify whether a thread changed in an append-only way between
    /// `previous_cutoff` and `cutoff` so incremental indexing can walk only
    /// newly appended entries instead of re-reading the entire branch.
    pub async fn plan_searchable_chat_delta(
        &self,
        authority: &ServiceAuthority,
        budget: &CallBudget,
        scope: &HistoryScope,
        thread: &ChatThreadId,
        previous_cutoff: SpaceSeq,
        cutoff: SpaceSeq,
    ) -> Result<SearchChatDeltaPlan, PortError> {
        authority.require(ServicePurpose::Search)?;
        let history = scope.clone();
        let key = thread.clone();
        self.with_read_tx_budget(Some(budget), |tx| {
            Box::pin(async move {
                let space = active_space(tx, &history).await?;
                let previous_cutoff =
                    validate_snapshot_cutoff_tx(tx, &history, Some(previous_cutoff)).await?;
                let cutoff = validate_snapshot_cutoff_tx(tx, &history, Some(cutoff)).await?;
                if previous_cutoff >= cutoff {
                    return Ok(SearchChatDeltaPlan::FullReconcile);
                }
                let Some(prev_rev) = read_immutable_revision_tx(
                    tx,
                    &history,
                    "thread",
                    key.as_str(),
                    previous_cutoff,
                )
                .await?
                else {
                    return Ok(SearchChatDeltaPlan::FullReconcile);
                };
                let Some(curr_rev) =
                    read_immutable_revision_tx(tx, &history, "thread", key.as_str(), cutoff)
                        .await?
                else {
                    return Ok(SearchChatDeltaPlan::FullReconcile);
                };
                let (
                    RevisionMetadataPayload::Thread(prev_meta),
                    RevisionMetadataPayload::Thread(curr_meta),
                ) = (prev_rev.metadata.payload, curr_rev.metadata.payload)
                else {
                    return Err(internal_not_committed(
                        "search_chat_delta_revision",
                        "expected thread metadata",
                    ));
                };
                if prev_meta.kind != curr_meta.kind
                    || prev_meta.owner_id != curr_meta.owner_id
                    || prev_meta.project_folder_id != curr_meta.project_folder_id
                {
                    return Ok(SearchChatDeltaPlan::FullReconcile);
                }
                if thread_has_redaction_or_compaction_after_tx(
                    tx,
                    &space.space.id,
                    &key,
                    previous_cutoff,
                    cutoff,
                )
                .await?
                {
                    return Ok(SearchChatDeltaPlan::FullReconcile);
                }
                if prev_meta.head_leaf_seq == curr_meta.head_leaf_seq {
                    return Ok(SearchChatDeltaPlan::Unchanged);
                }
                if prev_meta.head_leaf_seq == ThreadEntrySeq::ZERO {
                    return Ok(SearchChatDeltaPlan::FullReconcile);
                }
                let loaded = load_entries_for_thread_batch_tx(
                    tx,
                    &space.space.id,
                    &key,
                    &[prev_meta.head_leaf_seq, curr_meta.head_leaf_seq],
                )
                .await?;
                let (Some(prev_tip), Some(curr_tip)) = (
                    loaded.get(&prev_meta.head_leaf_seq),
                    loaded.get(&curr_meta.head_leaf_seq),
                ) else {
                    return Ok(SearchChatDeltaPlan::FullReconcile);
                };
                let tip_depth = curr_tip.depth()?;
                if reachable_with_tip_depth(
                    tx,
                    &space.space.id,
                    &key,
                    curr_meta.head_leaf_seq,
                    Some(tip_depth),
                    prev_tip,
                )
                .await?
                {
                    Ok(SearchChatDeltaPlan::AppendOnly {
                        stop_at: prev_meta.head_leaf_seq,
                    })
                } else {
                    Ok(SearchChatDeltaPlan::FullReconcile)
                }
            })
        })
        .await
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn read_searchable_chat_entries_page(
        &self,
        authority: &ServiceAuthority,
        budget: &CallBudget,
        scope: &HistoryScope,
        thread: &ChatThreadId,
        cutoff: SpaceSeq,
        before: Option<ThreadEntrySeq>,
        limit: PageLimit,
    ) -> Result<SearchChatEntriesPage, PortError> {
        self.read_searchable_chat_entries_page_until(
            authority, budget, scope, thread, cutoff, before, None, limit,
        )
        .await
    }

    /// Walk active chat entries backwards from `before` (defaulting to the
    /// thread's tip at `cutoff`) and stop exclusively before `stop_at`.
    #[allow(clippy::too_many_arguments)]
    pub async fn read_searchable_chat_entries_page_until(
        &self,
        authority: &ServiceAuthority,
        budget: &CallBudget,
        scope: &HistoryScope,
        thread: &ChatThreadId,
        cutoff: SpaceSeq,
        before: Option<ThreadEntrySeq>,
        stop_at: Option<ThreadEntrySeq>,
        limit: PageLimit,
    ) -> Result<SearchChatEntriesPage, PortError> {
        self.read_searchable_chat_entries_page_until_with_cap(
            authority,
            budget,
            scope,
            thread,
            cutoff,
            before,
            stop_at,
            limit,
            super::content::MAX_CHAT_READ_HYDRATE_BYTES,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn read_searchable_chat_entries_page_until_with_cap(
        &self,
        authority: &ServiceAuthority,
        budget: &CallBudget,
        scope: &HistoryScope,
        thread: &ChatThreadId,
        cutoff: SpaceSeq,
        before: Option<ThreadEntrySeq>,
        stop_at: Option<ThreadEntrySeq>,
        limit: PageLimit,
        max_hydrate_bytes: usize,
    ) -> Result<SearchChatEntriesPage, PortError> {
        authority.require(ServicePurpose::Search)?;
        let deadline = CommandDeadline::start(budget, "read_search_chat_chain");
        let key = thread.clone();
        let history = scope.clone();
        let uses_s3 = self.uses_s3_blobs();
        let planned = self
            .with_read_tx_budget(Some(&tx_budget(budget, &deadline)?), |tx| {
                Box::pin(async move {
                    let space = active_space(tx, &history).await?;
                    let cutoff = validate_snapshot_cutoff_tx(tx, &history, Some(cutoff)).await?;
                    let Some(revision) =
                        read_immutable_revision_tx(tx, &history, "thread", key.as_str(), cutoff)
                            .await?
                    else {
                        return Ok(None);
                    };
                    let RevisionMetadataPayload::Thread(meta) = revision.metadata.payload else {
                        return Err(internal_not_committed(
                            "search_chat_revision",
                            "expected thread metadata",
                        ));
                    };
                    let tip = before.unwrap_or(meta.head_leaf_seq);
                    if before.is_some_and(|seq| seq != meta.head_leaf_seq) {
                        let valid = match load_entry(tx, &space.space.id, &key, tip).await? {
                            Some(entry) => {
                                reachable(tx, &space.space.id, &key, meta.head_leaf_seq, &entry)
                                    .await?
                            }
                            None => false,
                        };
                        if !valid {
                            return Err(
                                DomainError::validation(ValidationReason::InvalidRange).into()
                            );
                        }
                    }
                    if stop_at == Some(tip) {
                        return Ok(Some((
                            meta.kind,
                            meta.project_folder_id,
                            meta.owner_id,
                            Vec::new(),
                            HashMap::new(),
                            None,
                        )));
                    }
                    let rows = read_chain(tx, &space.space.id, &key, tip, stop_at, limit).await?;
                    let next = rows
                        .last()
                        .and_then(|entry| entry.parent_seq)
                        .map(entry_seq)
                        .transpose()?
                        .filter(|parent| Some(*parent) != stop_at);
                    let digests = collect_search_blob_digests(&rows)?;
                    let blob_reads = crate::blobs::load_active_blob_reads_batch_tx(
                        tx,
                        &space.space.id,
                        &digests,
                        uses_s3,
                    )
                    .await?;
                    Ok(Some((
                        meta.kind,
                        meta.project_folder_id,
                        meta.owner_id,
                        rows,
                        blob_reads,
                        next,
                    )))
                })
            })
            .await?;
        let Some((kind, project, owner, mut rows, blob_reads, mut next_before)) = planned else {
            return Ok(SearchChatEntriesPage {
                entries: vec![],
                next_before: None,
            });
        };
        let mut hydrated_bytes = 0usize;
        let mut kept_searchable = 0usize;
        let mut cut_index = rows.len();
        for (idx, entry) in rows.iter().enumerate() {
            if !entry.searchable() {
                continue;
            }
            let entry_bytes = search_entry_raw_bytes(entry, &blob_reads)?;
            if kept_searchable > 0 && hydrated_bytes.saturating_add(entry_bytes) > max_hydrate_bytes
            {
                next_before = Some(entry.seq()?);
                cut_index = idx;
                break;
            }
            hydrated_bytes = hydrated_bytes.saturating_add(entry_bytes);
            kept_searchable += 1;
        }
        rows.truncate(cut_index);
        let searchable_rows: Vec<Entry> = rows.into_iter().filter(Entry::searchable).collect();
        let fetched_blobs = self
            .fetch_search_chat_blobs(
                &scope.space_id,
                budget,
                &deadline,
                &searchable_rows,
                &blob_reads,
            )
            .await?;
        let mut entries = Vec::with_capacity(searchable_rows.len());
        for entry in searchable_rows {
            if let Some(text) = decode_search_chat_text(&entry, &fetched_blobs)? {
                entries.push(make_hit(
                    thread,
                    kind,
                    project.clone(),
                    owner.clone(),
                    &entry,
                    text,
                )?);
            }
        }
        if entries.is_empty() {
            return Ok(SearchChatEntriesPage {
                entries,
                next_before,
            });
        }
        let history = scope.clone();
        let key = thread.clone();
        let entries = self
            .with_read_tx_budget(Some(&tx_budget(budget, &deadline)?), |tx| {
                Box::pin(async move {
                    let space = active_space(tx, &history).await?;
                    let seqs: Vec<ThreadEntrySeq> = entries.iter().map(|hit| hit.entry).collect();
                    let live =
                        load_entries_for_thread_batch_tx(tx, &space.space.id, &key, &seqs).await?;
                    Ok(entries
                        .into_iter()
                        .filter(|hit| live.get(&hit.entry).is_some_and(Entry::searchable))
                        .collect())
                })
            })
            .await?;
        Ok(SearchChatEntriesPage {
            entries,
            next_before,
        })
    }

    /// Admit one ranked candidate page without recording a chat read. Only
    /// the final page assembled for delivery may affect the caller's taint.
    pub async fn visible_chat_hit_keys(
        &self,
        ctx: &SpaceContext,
        candidates: &[(ChatThreadId, ThreadEntrySeq)],
        folder: Option<&FolderId>,
    ) -> Result<Vec<(ChatThreadId, ThreadEntrySeq)>, PortError> {
        if candidates.len() > 200 {
            return Err(DomainError::validation(ValidationReason::InvalidLimit).into());
        }
        let deadline = CommandDeadline::start(&ctx.budget, "filter_search_chat");
        let planned = self
            .plan_chat_hits(
                ctx,
                &deadline,
                candidates.to_vec(),
                candidates.len(),
                false,
                folder.cloned(),
            )
            .await?;
        planned
            .rows
            .into_iter()
            .map(|(thread, entry)| Ok((thread.thread_id, entry.seq()?)))
            .collect()
    }

    /// Recheck the supplied keys for final delivery without recording a read.
    pub async fn admit_search_delivery(
        &self,
        authority: &ServiceAuthority,
        ctx: &SpaceContext,
        candidates: &[(ChatThreadId, ThreadEntrySeq)],
        folder: Option<&FolderId>,
    ) -> Result<SearchDeliveryAdmission, PortError> {
        authority.require(ServicePurpose::Search)?;
        if candidates.len() > 201 {
            return Err(DomainError::validation(ValidationReason::InvalidLimit).into());
        }
        if candidates.is_empty() {
            let record = self
                .read_space_fast_or_pool(&ctx.scope().space_id, Some(&ctx.budget))
                .await?;
            ctx.check_current(&record.scope)?;
            if record.space.lifecycle != SpaceLifecycle::Active {
                return Err(DomainError::ResourceNotFound.into());
            }
            return Ok(SearchDeliveryAdmission {
                space: record.space,
                head: record.last_seq,
                entries: BTreeMap::new(),
            });
        }
        let deadline = CommandDeadline::start(&ctx.budget, "admit_search_delivery");
        let planned = self
            .plan_chat_hits(
                ctx,
                &deadline,
                candidates.to_vec(),
                candidates.len(),
                false,
                folder.cloned(),
            )
            .await?;
        let entries = planned
            .rows
            .into_iter()
            .map(|(thread, entry)| {
                let mask = thread.taint_mask();
                Ok(((thread.thread_id, entry.seq()?), mask))
            })
            .collect::<Result<_, PortError>>()?;
        Ok(SearchDeliveryAdmission {
            space: planned.space,
            head: planned.head,
            entries,
        })
    }

    pub async fn hydrate_live_visible_chat_hits(
        &self,
        ctx: &SpaceContext,
        candidates: &[(ChatThreadId, ThreadEntrySeq)],
        limit: PageLimit,
    ) -> Result<(Vec<HydratedChatHit>, bool), PortError> {
        if candidates.len() > 201 {
            return Err(DomainError::validation(ValidationReason::InvalidLimit).into());
        }
        let record = self
            .read_space_fast_or_pool(&ctx.scope().space_id, Some(&ctx.budget))
            .await?;
        ctx.check_current(&record.scope)?;
        if record.space.lifecycle != SpaceLifecycle::Active
            || ctx.auth().is_search_indexing()
            || record.space.kind == SpaceKind::Instance
        {
            return Err(DomainError::ResourceNotFound.into());
        }
        let mut space_boundary = ctx.auth().check_space_boundary(&record.space)?;
        let err_boundary = crate::runtime::taint::BoundaryTaint::new();
        err_boundary.stage_bits(space_boundary.bits());
        let page = match self
            .hydrate_chat_candidates(ctx, candidates, limit, Some(&err_boundary))
            .await
        {
            Ok(page) if page.hits.is_empty() && page.truncated => {
                // Retry once if every kept row vanished between plan and recheck
                // while a surviving overflow candidate remained available.
                match self
                    .hydrate_chat_candidates(ctx, candidates, limit, Some(&err_boundary))
                    .await
                {
                    Ok(retried) => retried,
                    Err(err) => {
                        space_boundary.discard();
                        return err_boundary.finish_err(ctx.auth(), err);
                    }
                }
            }
            Ok(page) => page,
            Err(err) => {
                space_boundary.discard();
                return err_boundary.finish_err(ctx.auth(), err);
            }
        };
        if (!page.hits.is_empty() || page.truncated) && page.taint_mask != 0 {
            space_boundary.merge(notarium_core::auth::PendingTaint::from_bits(
                page.taint_mask,
            ));
        }
        space_boundary.commit(ctx.auth());
        Ok((page.hits, page.truncated))
    }

    /// Prepare authorized snippets for the search service. Disclosure and its
    /// branch taint (including any lookahead truncation witness) are committed
    /// only when the service delivers its final page.
    pub async fn prepare_search_chat_hits(
        &self,
        authority: &ServiceAuthority,
        ctx: &SpaceContext,
        candidates: &[(ChatThreadId, ThreadEntrySeq)],
        limit: PageLimit,
    ) -> Result<PreparedSearchChatHits, PortError> {
        authority.require(ServicePurpose::Search)?;
        let page = self
            .hydrate_chat_candidates(ctx, candidates, limit, None)
            .await?;
        Ok(PreparedSearchChatHits {
            hits: page.hits,
            truncated: page.truncated,
            overflow_witness: page.overflow_witness,
            lost: page.lost,
            byte_capped: page.byte_capped,
        })
    }

    async fn hydrate_chat_candidates(
        &self,
        ctx: &SpaceContext,
        candidates: &[(ChatThreadId, ThreadEntrySeq)],
        limit: PageLimit,
        err_boundary: Option<&crate::runtime::taint::BoundaryTaint>,
    ) -> Result<HydratedChatPage, PortError> {
        self.hydrate_chat_candidates_with_cap(
            ctx,
            candidates,
            limit,
            err_boundary,
            super::content::MAX_CHAT_READ_HYDRATE_BYTES,
        )
        .await
    }

    async fn hydrate_chat_candidates_with_cap(
        &self,
        ctx: &SpaceContext,
        candidates: &[(ChatThreadId, ThreadEntrySeq)],
        limit: PageLimit,
        err_boundary: Option<&crate::runtime::taint::BoundaryTaint>,
        max_hydrate_bytes: usize,
    ) -> Result<HydratedChatPage, PortError> {
        // One additional candidate witnesses truncation at the largest page limit.
        if candidates.len() > 201 {
            return Err(DomainError::validation(ValidationReason::InvalidLimit).into());
        }
        let deadline = CommandDeadline::start(&ctx.budget, "hydrate_search_chat");
        let max = usize::from(limit.get());
        let mut planned = self
            .plan_chat_hits(ctx, &deadline, candidates.to_vec(), max, true, None)
            .await?;
        let mut hydrated_bytes = 0usize;
        let mut kept_rows = Vec::with_capacity(planned.rows.len());
        let mut overflow_from_cap = Vec::new();
        let mut capped = false;
        for (thread, row) in planned.rows {
            if capped {
                overflow_from_cap.push((thread.thread_id, row.seq()?));
                continue;
            }
            let entry_bytes = search_entry_raw_bytes(&row, &planned.blob_reads)?;
            if !kept_rows.is_empty()
                && hydrated_bytes.saturating_add(entry_bytes) > max_hydrate_bytes
            {
                capped = true;
                overflow_from_cap.push((thread.thread_id, row.seq()?));
                continue;
            }
            hydrated_bytes = hydrated_bytes.saturating_add(entry_bytes);
            kept_rows.push((thread, row));
        }
        if !overflow_from_cap.is_empty() {
            overflow_from_cap.append(&mut planned.remaining);
            planned.remaining = overflow_from_cap;
        }
        if let Some(boundary) = err_boundary {
            for (thread, _) in &kept_rows {
                boundary.stage_bits(thread.taint_mask());
            }
        }
        let kept_rows_len = kept_rows.len();
        let had_remaining = !planned.remaining.is_empty();
        let entries_to_fetch: Vec<&Entry> = kept_rows.iter().map(|(_, row)| row).collect();
        let fetched_blobs = self
            .fetch_search_chat_blobs_refs(
                &ctx.scope().space_id,
                &ctx.budget,
                &deadline,
                &entries_to_fetch,
                &planned.blob_reads,
            )
            .await?;
        let mut hydrated = BTreeMap::new();
        let mut keys = Vec::new();
        for (thread, row) in kept_rows {
            if let Some(text) = decode_search_chat_text(&row, &fetched_blobs)? {
                let key = (thread.thread_id, row.seq()?);
                keys.push(key.clone());
                hydrated.insert(key, text);
            }
        }
        let (_space, current, overflow_witness) = self
            .recheck_hydrated_chat_hits(
                ctx,
                &deadline,
                keys,
                planned.remaining,
                planned.verified_tips,
            )
            .await?;
        let mut hits = Vec::with_capacity(current.len());
        let mut taint_mask = 0u32;
        for (thread, row) in current {
            let Some(text) = hydrated.remove(&(thread.thread_id.clone(), row.seq()?)) else {
                continue;
            };
            let mask = thread.taint_mask();
            taint_mask |= mask;
            hits.push(make_hit(
                &thread.thread_id,
                thread.kind,
                thread.project_folder,
                thread.owner,
                &row,
                text,
            )?);
        }
        let truncated = overflow_witness.is_some();
        let lost = hits.len() < kept_rows_len || (overflow_witness.is_none() && had_remaining);
        let witness_key = overflow_witness.map(|(key, mask)| {
            taint_mask |= mask;
            key
        });
        Ok(HydratedChatPage {
            hits,
            truncated,
            overflow_witness: witness_key,
            taint_mask,
            lost,
            byte_capped: capped,
        })
    }

    async fn plan_chat_hits(
        &self,
        ctx: &SpaceContext,
        deadline: &CommandDeadline,
        candidates: Vec<(ChatThreadId, ThreadEntrySeq)>,
        limit: usize,
        load_blobs: bool,
        folder: Option<FolderId>,
    ) -> Result<PlannedChatHits, PortError> {
        let scope = ctx.scope().clone();
        let auth = ctx.auth().clone();
        let uses_s3 = self.uses_s3_blobs();
        self.with_read_tx_budget(Some(&tx_budget(&ctx.budget, deadline)?), |tx| {
            Box::pin(async move {
                let record = active_space(tx, &scope).await?;
                let space = record.space;
                let mut deduped = Vec::with_capacity(candidates.len());
                let mut seen = BTreeSet::new();
                for pair in candidates {
                    if seen.insert(pair.clone()) {
                        deduped.push(pair);
                    }
                }
                let (mut heads, entries_by_thread) =
                    load_chat_candidates_batch_tx(tx, &space.id, &deduped).await?;
                if let Some(folder) = folder {
                    filter_chat_projects(tx, &space, &auth, &folder, &mut heads).await?;
                }
                let mut prefiltered = Vec::with_capacity(deduped.len());
                let mut jump_set = BTreeSet::new();
                let mut verified_count = 0usize;
                for (index, candidate) in deduped.iter().enumerate() {
                    if let Some((head, row, reach)) = prefilter_chat_candidate(
                        &space,
                        &auth,
                        &heads,
                        &entries_by_thread,
                        None,
                        candidate,
                    )? {
                        match reach {
                            ReachCheck::Verified => {
                                verified_count += 1;
                            }
                            ReachCheck::NeedsJump { tip, depth } => {
                                jump_set.insert((candidate.0.clone(), tip, depth));
                            }
                        }
                        prefiltered.push((index, head, row, reach));
                        if verified_count > limit {
                            break;
                        }
                    }
                }
                let jump_requests: Vec<_> = jump_set.into_iter().collect();
                let landed =
                    jump_to_ancestors_at_depth_batch_tx(tx, &space.id, &jump_requests).await?;
                let mut rows = Vec::new();
                let mut verified_tips = BTreeMap::new();
                let mut remaining = Vec::new();
                for (index, head, row, reach) in prefiltered {
                    let seq = row.seq()?;
                    let is_reachable = match reach {
                        ReachCheck::Verified => true,
                        ReachCheck::NeedsJump { tip, depth } => {
                            landed.get(&(head.thread_id.clone(), tip, depth)) == Some(&seq)
                        }
                    };
                    if !is_reachable {
                        continue;
                    }
                    verified_tips.insert((head.thread_id.clone(), seq), head.head_leaf_seq);
                    if rows.len() == limit {
                        remaining = deduped[index..].to_vec();
                        break;
                    }
                    rows.push((head, row));
                }
                let blob_reads = if load_blobs {
                    let entry_refs: Vec<&Entry> = rows.iter().map(|(_, row)| row).collect();
                    let digests = collect_search_blob_digests_refs(&entry_refs)?;
                    crate::blobs::load_active_blob_reads_batch_tx(tx, &space.id, &digests, uses_s3)
                        .await?
                } else {
                    HashMap::new()
                };
                Ok(PlannedChatHits {
                    space,
                    head: record.last_seq,
                    rows,
                    remaining,
                    verified_tips,
                    blob_reads,
                })
            })
        })
        .await
    }

    async fn recheck_hydrated_chat_hits(
        &self,
        ctx: &SpaceContext,
        deadline: &CommandDeadline,
        keys: Vec<(ChatThreadId, ThreadEntrySeq)>,
        remaining: Vec<(ChatThreadId, ThreadEntrySeq)>,
        verified_tips: BTreeMap<(ChatThreadId, ThreadEntrySeq), ThreadEntrySeq>,
    ) -> Result<
        (
            Space,
            Vec<(ThreadAccessRow, Entry)>,
            Option<((ChatThreadId, ThreadEntrySeq), u32)>,
        ),
        PortError,
    > {
        let scope = ctx.scope().clone();
        let auth = ctx.auth().clone();
        self.with_read_tx_budget(Some(&tx_budget(&ctx.budget, deadline)?), |tx| {
            Box::pin(async move {
                let space = active_space(tx, &scope).await?.space;
                let mut all = Vec::with_capacity(keys.len() + remaining.len());
                let mut seen = BTreeSet::new();
                for pair in keys.iter().chain(remaining.iter()) {
                    if seen.insert(pair.clone()) {
                        all.push(pair.clone());
                    }
                }
                let (heads, entries_by_thread) =
                    load_chat_candidates_batch_tx(tx, &space.id, &all).await?;
                let mut jump_set = BTreeSet::new();
                let mut key_candidates = Vec::with_capacity(keys.len());
                for candidate in &keys {
                    if let Some((head, row, reach)) = prefilter_chat_candidate(
                        &space,
                        &auth,
                        &heads,
                        &entries_by_thread,
                        Some(&verified_tips),
                        candidate,
                    )? {
                        if let ReachCheck::NeedsJump { tip, depth } = reach {
                            jump_set.insert((candidate.0.clone(), tip, depth));
                        }
                        key_candidates.push((head, row, reach));
                    }
                }
                let mut verified_overflow: Option<((ChatThreadId, ThreadEntrySeq), u32)> = None;
                let mut remaining_jumps = Vec::new();
                for candidate in &remaining {
                    if let Some((head, row, reach)) = prefilter_chat_candidate(
                        &space,
                        &auth,
                        &heads,
                        &entries_by_thread,
                        Some(&verified_tips),
                        candidate,
                    )? {
                        match reach {
                            ReachCheck::Verified => {
                                let seq = row.seq()?;
                                let mask = head.taint_mask();
                                verified_overflow = Some(((head.thread_id, seq), mask));
                                break;
                            }
                            ReachCheck::NeedsJump { tip, depth } => {
                                remaining_jumps.push((head, row, tip, depth));
                            }
                        }
                    }
                }
                let needs_remaining_jumps = verified_overflow
                    .as_ref()
                    .is_none_or(|(_, mask)| *mask != 0);
                if needs_remaining_jumps {
                    for (head, _, tip, depth) in &remaining_jumps {
                        jump_set.insert((head.thread_id.clone(), *tip, *depth));
                    }
                }
                let jump_requests: Vec<_> = jump_set.into_iter().collect();
                let landed =
                    jump_to_ancestors_at_depth_batch_tx(tx, &space.id, &jump_requests).await?;
                let mut current = Vec::with_capacity(key_candidates.len());
                for (head, row, reach) in key_candidates {
                    let seq = row.seq()?;
                    let is_reachable = match reach {
                        ReachCheck::Verified => true,
                        ReachCheck::NeedsJump { tip, depth } => {
                            landed.get(&(head.thread_id.clone(), tip, depth)) == Some(&seq)
                        }
                    };
                    if is_reachable {
                        current.push((head, row));
                    }
                }
                let mut overflow_witness = None;
                if needs_remaining_jumps {
                    for (head, row, tip, depth) in remaining_jumps {
                        let seq = row.seq()?;
                        if landed.get(&(head.thread_id.clone(), tip, depth)) == Some(&seq) {
                            let mask = head.taint_mask();
                            overflow_witness = Some(((head.thread_id, seq), mask));
                            break;
                        }
                    }
                }
                if overflow_witness.is_none() {
                    overflow_witness = verified_overflow;
                }
                Ok((space, current, overflow_witness))
            })
        })
        .await
    }

    async fn fetch_search_chat_blobs(
        &self,
        space_id: &SpaceId,
        budget: &CallBudget,
        deadline: &CommandDeadline,
        entries: &[Entry],
        blob_reads: &HashMap<ContentDigest, crate::blobs::PreparedBlobRead>,
    ) -> Result<HashMap<ContentDigest, Option<String>>, PortError> {
        let refs: Vec<&Entry> = entries.iter().collect();
        self.fetch_search_chat_blobs_refs(space_id, budget, deadline, &refs, blob_reads)
            .await
    }

    async fn fetch_search_chat_blobs_refs(
        &self,
        space_id: &SpaceId,
        budget: &CallBudget,
        deadline: &CommandDeadline,
        entries: &[&Entry],
        blob_reads: &HashMap<ContentDigest, crate::blobs::PreparedBlobRead>,
    ) -> Result<HashMap<ContentDigest, Option<String>>, PortError> {
        const SEARCH_CHAT_BLOB_FETCH_CONCURRENCY: usize = 8;
        const MAX_INFLIGHT_SEARCH_BLOB_KIB: u32 = 16 * 1024;
        let digests = collect_search_blob_digests_refs(entries)?;
        if digests.is_empty() {
            return Ok(HashMap::new());
        }
        let mut to_fetch = Vec::with_capacity(digests.len());
        let mut out = HashMap::with_capacity(digests.len());
        for digest in digests {
            if let Some(plan) = blob_reads.get(&digest) {
                to_fetch.push((digest, plan.clone()));
            } else {
                out.insert(digest, None);
            }
        }
        let byte_limiter = Arc::new(tokio::sync::Semaphore::new(
            MAX_INFLIGHT_SEARCH_BLOB_KIB as usize,
        ));
        let mut fetched = stream::iter(to_fetch.into_iter().map(|(digest, plan)| {
            let space_id_cl = space_id.clone();
            let budget_cl = budget.clone();
            let limiter_cl = Arc::clone(&byte_limiter);
            async move {
                let permits =
                    (plan.raw_size.div_ceil(1024) as u32).clamp(1, MAX_INFLIGHT_SEARCH_BLOB_KIB);
                let _permit = limiter_cl
                    .acquire_many_owned(permits)
                    .await
                    .map_err(|err| {
                        internal_not_committed("search_chat_blob_byte_sem", err.to_string())
                    })?;
                let mut call_budget = budget_cl;
                call_budget.remaining = deadline.remaining(&call_budget)?;
                match self
                    .read_prepared_blob_bounded(
                        &space_id_cl,
                        &plan,
                        Some(&call_budget),
                        MAX_SEARCH_CHAT_ENTRY_BYTES,
                    )
                    .await
                {
                    Ok(bytes) => {
                        let text = String::from_utf8(bytes).map_err(|_| {
                            internal_not_committed("search_chat_payload", "payload is not UTF-8")
                        })?;
                        Ok::<_, PortError>((digest, Some(text)))
                    }
                    Err(PortError::Domain(DomainError::ResourceNotFound)) => Ok((digest, None)),
                    Err(error) => Err(error),
                }
            }
        }))
        .buffer_unordered(SEARCH_CHAT_BLOB_FETCH_CONCURRENCY);
        while let Some(item) = fetched.next().await {
            let (digest, text) = item?;
            out.insert(digest, text);
        }
        Ok(out)
    }
}

const MAX_SEARCH_CHAT_ENTRY_BYTES: u64 = ChatInputBody::MAX_ENTRY_BYTES as u64;

fn entry_payload_digest(entry: &Entry) -> Result<ContentDigest, PortError> {
    let bytes: [u8; 32] = entry
        .payload_blake3
        .as_deref()
        .and_then(|raw| raw.try_into().ok())
        .ok_or_else(|| internal_not_committed("search_chat_payload", "invalid payload digest"))?;
    Ok(ContentDigest::from_bytes(bytes))
}

fn collect_search_blob_digests(entries: &[Entry]) -> Result<Vec<ContentDigest>, PortError> {
    let refs: Vec<&Entry> = entries.iter().collect();
    collect_search_blob_digests_refs(&refs)
}

fn collect_search_blob_digests_refs(entries: &[&Entry]) -> Result<Vec<ContentDigest>, PortError> {
    let mut seen = BTreeSet::new();
    let mut digests = Vec::new();
    for entry in entries {
        if !entry.searchable() || entry.inline_text.is_some() {
            continue;
        }
        let digest = entry_payload_digest(entry)?;
        if seen.insert(digest) {
            digests.push(digest);
        }
    }
    Ok(digests)
}

fn search_entry_raw_bytes(
    entry: &Entry,
    blob_reads: &HashMap<ContentDigest, crate::blobs::PreparedBlobRead>,
) -> Result<usize, PortError> {
    if let Some(text) = &entry.inline_text {
        return Ok(text.len());
    }
    let digest = entry_payload_digest(entry)?;
    let Some(plan) = blob_reads.get(&digest) else {
        return Ok(0);
    };
    if plan.raw_size > MAX_SEARCH_CHAT_ENTRY_BYTES {
        return Err(DomainError::validation(ValidationReason::BudgetExceeded).into());
    }
    usize::try_from(plan.raw_size)
        .map_err(|_| DomainError::validation(ValidationReason::BudgetExceeded).into())
}

fn decode_search_chat_text(
    entry: &Entry,
    fetched_blobs: &HashMap<ContentDigest, Option<String>>,
) -> Result<Option<String>, PortError> {
    let raw = if let Some(text) = &entry.inline_text {
        text.clone()
    } else {
        let digest = entry_payload_digest(entry)?;
        let Some(Some(text)) = fetched_blobs.get(&digest) else {
            return Ok(None);
        };
        text.clone()
    };
    super::content::decode_turn(entry.body_format, &entry.kind, raw).map(|turn| Some(turn.text))
}

struct HydratedChatPage {
    hits: Vec<HydratedChatHit>,
    truncated: bool,
    overflow_witness: Option<(ChatThreadId, ThreadEntrySeq)>,
    taint_mask: u32,
    lost: bool,
    byte_capped: bool,
}

struct PlannedChatHits {
    space: Space,
    head: SpaceSeq,
    rows: Vec<(ThreadAccessRow, Entry)>,
    remaining: Vec<(ChatThreadId, ThreadEntrySeq)>,
    verified_tips: BTreeMap<(ChatThreadId, ThreadEntrySeq), ThreadEntrySeq>,
    blob_reads: HashMap<ContentDigest, crate::blobs::PreparedBlobRead>,
}

#[derive(Clone, Copy)]
enum ReachCheck {
    Verified,
    NeedsJump { tip: ThreadEntrySeq, depth: u32 },
}

async fn load_chat_candidates_batch_tx(
    tx: &mut BackendConn<'_>,
    space_id: &SpaceId,
    candidates: &[(ChatThreadId, ThreadEntrySeq)],
) -> Result<
    (
        BTreeMap<ChatThreadId, ThreadAccessRow>,
        BTreeMap<ChatThreadId, BTreeMap<ThreadEntrySeq, Entry>>,
    ),
    PortError,
> {
    if candidates.is_empty() {
        return Ok((BTreeMap::new(), BTreeMap::new()));
    }
    let mut thread_ids = Vec::new();
    let mut seen_threads = BTreeSet::new();
    for (thread, _) in candidates {
        if seen_threads.insert(thread.clone()) {
            thread_ids.push(thread.clone());
        }
    }
    let heads = load_thread_heads_batch_tx(tx, space_id, &thread_ids).await?;
    let mut entry_pairs = BTreeSet::new();
    for (thread, seq) in candidates {
        if let Some(head) = heads.get(thread) {
            entry_pairs.insert((thread.clone(), *seq));
            if head.head_leaf_seq != ThreadEntrySeq::ZERO {
                entry_pairs.insert((thread.clone(), head.head_leaf_seq));
            }
        }
    }
    let pairs: Vec<_> = entry_pairs.into_iter().collect();
    let entries_by_thread = load_entries_batch_tx(tx, space_id, &pairs).await?;
    Ok((heads, entries_by_thread))
}

// Folder ordinals describe the ranked snapshot. Apply the same predicate
// to the current project paths, in the transaction that admits the keys.
async fn filter_chat_projects(
    tx: &mut BackendConn<'_>,
    space: &Space,
    auth: &notarium_core::auth::EngineAuthContext,
    folder: &FolderId,
    heads: &mut BTreeMap<ChatThreadId, ThreadAccessRow>,
) -> Result<(), PortError> {
    let mut ancestry = crate::domain::common::FolderAncestryCache::default();
    let mut projects: Vec<_> = heads
        .values()
        .filter_map(|row| row.project_folder.clone())
        .collect();
    projects.push(folder.clone());
    ancestry.preload_batch_tx(tx, &space.id, &projects).await?;
    let entry = match ancestry.load_ancestry_tx(tx, &space.id, folder, true).await {
        Ok(facts) => facts,
        Err(PortError::Domain(DomainError::ResourceNotFound)) => {
            heads.clear();
            return Ok(());
        }
        Err(error) => return Err(error),
    };
    if auth.can_view_folder(space, entry.project.as_ref()).is_err() {
        heads.clear();
        return Ok(());
    }
    let mut admitted = BTreeSet::new();
    for project in projects {
        match ancestry
            .load_ancestry_tx(tx, &space.id, &project, true)
            .await
        {
            Ok(facts) if facts.ancestors.contains(folder) => {
                admitted.insert(project);
            }
            Ok(_) | Err(PortError::Domain(DomainError::ResourceNotFound)) => {}
            Err(error) => return Err(error),
        }
    }
    heads.retain(|_, head| {
        head.project_folder
            .as_ref()
            .is_some_and(|id| admitted.contains(id))
    });
    Ok(())
}

fn prefilter_chat_candidate(
    space: &Space,
    auth: &notarium_core::auth::EngineAuthContext,
    heads: &BTreeMap<ChatThreadId, ThreadAccessRow>,
    entries_by_thread: &BTreeMap<ChatThreadId, BTreeMap<ThreadEntrySeq, Entry>>,
    verified_tips: Option<&BTreeMap<(ChatThreadId, ThreadEntrySeq), ThreadEntrySeq>>,
    candidate: &(ChatThreadId, ThreadEntrySeq),
) -> Result<Option<(ThreadAccessRow, Entry, ReachCheck)>, PortError> {
    let (thread, seq) = candidate;
    let Some(head) = heads.get(thread) else {
        return Ok(None);
    };
    let Some(entries) = entries_by_thread.get(thread) else {
        return Ok(None);
    };
    let Some(row) = entries.get(seq) else {
        return Ok(None);
    };
    if !row.searchable() {
        return Ok(None);
    }
    let tainted = head.taint_mask() != 0 || row.tainted();
    if auth
        .can_view_chat_thread(
            space,
            thread,
            head.kind,
            &head.owner,
            head.project_folder.as_ref(),
            tainted,
        )
        .is_err()
    {
        return Ok(None);
    }
    let tip = head.head_leaf_seq;
    let reach =
        if *seq == tip || verified_tips.is_some_and(|tips| tips.get(candidate) == Some(&tip)) {
            ReachCheck::Verified
        } else if *seq > tip {
            return Ok(None);
        } else {
            let depth = row.depth()?;
            let Some(tip_depth) = entries.get(&tip).map(Entry::depth).transpose()? else {
                return Ok(None);
            };
            if tip_depth <= depth {
                return Ok(None);
            }
            ReachCheck::NeedsJump { tip, depth }
        };
    Ok(Some((head.clone(), row.clone(), reach)))
}

async fn load_entries_batch_tx(
    tx: &mut BackendConn<'_>,
    space_id: &SpaceId,
    pairs: &[(ChatThreadId, ThreadEntrySeq)],
) -> Result<BTreeMap<ChatThreadId, BTreeMap<ThreadEntrySeq, Entry>>, PortError> {
    let mut out: BTreeMap<ChatThreadId, BTreeMap<ThreadEntrySeq, Entry>> = BTreeMap::new();
    if pairs.is_empty() {
        return Ok(out);
    }
    let rows: Vec<BatchEntry> = match tx {
        BackendConn::Sqlite(conn) => {
            let mut acc = Vec::with_capacity(pairs.len());
            for chunk in pairs.chunks(200) {
                let mut qb = sqlx::QueryBuilder::<sqlx::Sqlite>::new("WITH keys(t, s) AS (VALUES ");
                let mut sep = qb.separated(", ");
                for (thread, seq) in chunk {
                    sep.push("(");
                    sep.push_bind_unseparated(thread.as_str());
                    sep.push_unseparated(", ");
                    sep.push_bind_unseparated(seq.get() as i64);
                    sep.push_unseparated(")");
                }
                qb.push(
                    ") SELECT e.thread_id, e.entry_seq, e.parent_seq,
                             CAST(e.branch_depth AS BIGINT) AS branch_depth,
                             e.kind, e.author_id, e.body_format, e.inline_text, e.payload_blake3,
                             CAST(e.checkpoint_stale AS BIGINT) AS checkpoint_stale,
                             CAST(e.ext_space_tainted AS BIGINT) AS ext_space_tainted
                      FROM keys
                      JOIN chat_entries e
                        ON e.space_id = ",
                );
                qb.push_bind(space_id.as_str())
                    .push(" AND e.thread_id = keys.t AND e.entry_seq = keys.s");
                let part = qb
                    .build_query_as::<BatchEntry>()
                    .fetch_all(&mut **conn)
                    .await
                    .map_err(|error| {
                        internal_not_committed(
                            "sqlite_search_chat_entries_pairs_batch",
                            error.to_string(),
                        )
                    })?;
                acc.extend(part);
            }
            acc
        }
        BackendConn::Postgres(conn) => {
            const SQL: &str = "SELECT e.thread_id, e.entry_seq, e.parent_seq,
                        CAST(e.branch_depth AS BIGINT) AS branch_depth,
                        e.kind, e.author_id, e.body_format, e.inline_text, e.payload_blake3,
                        CAST(e.checkpoint_stale AS BIGINT) AS checkpoint_stale,
                        CAST(e.ext_space_tainted AS BIGINT) AS ext_space_tainted
                 FROM UNNEST($2::text[], $3::bigint[]) AS k(t, s)
                 JOIN chat_entries e
                   ON e.space_id = $1 AND e.thread_id = k.t AND e.entry_seq = k.s";
            let threads: Vec<&str> = pairs.iter().map(|(t, _)| t.as_str()).collect();
            let seqs: Vec<i64> = pairs.iter().map(|(_, s)| s.get() as i64).collect();
            sqlx::query_as(SQL)
                .bind(space_id.as_str())
                .bind(&threads)
                .bind(&seqs)
                .fetch_all(&mut **conn)
                .await
                .map_err(|error| pg_read_error("pg_search_chat_entries_pairs_batch", error))?
        }
    };
    for row in rows {
        let (thread, entry) = row.into_parts()?;
        let seq = entry.seq()?;
        out.entry(thread).or_default().insert(seq, entry);
    }
    Ok(out)
}

pub(crate) async fn jump_to_ancestors_at_depth_batch_tx(
    tx: &mut BackendConn<'_>,
    space_id: &SpaceId,
    requests: &[(ChatThreadId, ThreadEntrySeq, u32)],
) -> Result<BTreeMap<(ChatThreadId, ThreadEntrySeq, u32), ThreadEntrySeq>, PortError> {
    let mut out = BTreeMap::new();
    if requests.is_empty() {
        return Ok(out);
    }
    let unique: BTreeSet<&(ChatThreadId, ThreadEntrySeq, u32)> = requests.iter().collect();
    let requests: Vec<(ChatThreadId, ThreadEntrySeq, u32)> = unique.into_iter().cloned().collect();
    let rows: Vec<(String, i64, i64, i64)> = match tx {
        BackendConn::Sqlite(conn) => {
            let mut acc = Vec::with_capacity(requests.len());
            for chunk in requests.chunks(100) {
                let mut qb = sqlx::QueryBuilder::<sqlx::Sqlite>::new(
                    "WITH RECURSIVE reqs(thread_id, start_seq, target_depth) AS (VALUES ",
                );
                let mut sep = qb.separated(", ");
                for (thread, start, depth) in chunk {
                    sep.push("(");
                    sep.push_bind_unseparated(thread.as_str());
                    sep.push_unseparated(", ");
                    sep.push_bind_unseparated(start.get() as i64);
                    sep.push_unseparated(", ");
                    sep.push_bind_unseparated(i64::from(*depth));
                    sep.push_unseparated(")");
                }
                qb.push(
                    "), jump(thread_id, start_seq, target_depth, entry_seq, branch_depth, parent_seq, anc_16_seq, anc_256_seq, hops) AS (
                         SELECT r.thread_id, r.start_seq, r.target_depth,
                                e.entry_seq, e.branch_depth, e.parent_seq, e.anc_16_seq, e.anc_256_seq, 0
                         FROM reqs r
                         CROSS JOIN chat_entries e
                         WHERE e.space_id = ",
                );
                qb.push_bind(space_id.as_str());
                qb.push(
                    " AND e.thread_id = r.thread_id AND e.entry_seq = r.start_seq
                         UNION ALL
                         SELECT j.thread_id, j.start_seq, j.target_depth,
                                e.entry_seq, e.branch_depth, e.parent_seq, e.anc_16_seq, e.anc_256_seq, j.hops + 1
                         FROM jump j
                         CROSS JOIN chat_entries e
                         WHERE e.space_id = ",
                );
                qb.push_bind(space_id.as_str());
                qb.push(
                    " AND e.thread_id = j.thread_id
                          AND e.entry_seq = CASE
                              WHEN j.branch_depth - j.target_depth >= 256 AND j.anc_256_seq IS NOT NULL THEN j.anc_256_seq
                              WHEN j.branch_depth - j.target_depth >= 16 AND j.anc_16_seq IS NOT NULL THEN j.anc_16_seq
                              ELSE j.parent_seq
                          END
                          AND j.branch_depth > j.target_depth AND j.hops < 100000
                     )
                     SELECT thread_id, start_seq, target_depth, entry_seq
                     FROM jump
                     WHERE branch_depth = target_depth",
                );
                let part = qb
                    .build_query_as::<(String, i64, i64, i64)>()
                    .fetch_all(&mut **conn)
                    .await
                    .map_err(|error| {
                        internal_not_committed("sqlite_jump_ancestors_batch", error.to_string())
                    })?;
                acc.extend(part);
            }
            acc
        }
        BackendConn::Postgres(conn) => {
            const SQL: &str =
                "WITH RECURSIVE reqs(thread_id, start_seq, target_depth) AS (
                     SELECT t, s, d
                     FROM UNNEST($2::text[], $3::bigint[], $4::bigint[]) AS k(t, s, d)
                 ),
                 jump(thread_id, start_seq, target_depth, entry_seq, branch_depth, parent_seq, anc_16_seq, anc_256_seq, hops) AS (
                     SELECT r.thread_id, r.start_seq, r.target_depth,
                            e.entry_seq, e.branch_depth::BIGINT, e.parent_seq, e.anc_16_seq, e.anc_256_seq, 0::BIGINT
                     FROM reqs r
                     CROSS JOIN LATERAL (
                         SELECT entry_seq, branch_depth, parent_seq, anc_16_seq, anc_256_seq
                         FROM chat_entries ce
                         WHERE ce.space_id = $1
                           AND ce.thread_id = r.thread_id
                           AND ce.entry_seq = r.start_seq
                         LIMIT 1
                     ) e
                     UNION ALL
                     SELECT j.thread_id, j.start_seq, j.target_depth,
                            e.entry_seq, e.branch_depth::BIGINT, e.parent_seq, e.anc_16_seq, e.anc_256_seq, j.hops + 1
                     FROM jump j
                     CROSS JOIN LATERAL (
                         SELECT entry_seq, branch_depth, parent_seq, anc_16_seq, anc_256_seq
                         FROM chat_entries ce
                         WHERE ce.space_id = $1
                           AND ce.thread_id = j.thread_id
                           AND ce.entry_seq = CASE
                               WHEN j.branch_depth - j.target_depth >= 256 AND j.anc_256_seq IS NOT NULL THEN j.anc_256_seq
                               WHEN j.branch_depth - j.target_depth >= 16 AND j.anc_16_seq IS NOT NULL THEN j.anc_16_seq
                               ELSE j.parent_seq
                           END
                         LIMIT 1
                     ) e
                     WHERE j.branch_depth > j.target_depth AND j.hops < 100000
                 )
                 SELECT thread_id, start_seq, target_depth, entry_seq
                 FROM jump
                 WHERE branch_depth = target_depth";
            let mut acc = Vec::with_capacity(requests.len());
            for chunk in requests.chunks(256) {
                let threads: Vec<&str> = chunk.iter().map(|(t, _, _)| t.as_str()).collect();
                let starts: Vec<i64> = chunk.iter().map(|(_, s, _)| s.get() as i64).collect();
                let targets: Vec<i64> = chunk.iter().map(|(_, _, d)| i64::from(*d)).collect();
                let part = sqlx::query_as::<_, (String, i64, i64, i64)>(SQL)
                    // Use an unnamed statement so PostgreSQL never reuses a cached small-table
                    // `Seq Scan` generic plan prepared under default `enable_seqscan = on` on
                    // earlier tiny-thread callers when a large branch runs under `enable_seqscan = off`.
                    .persistent(false)
                    .bind(space_id.as_str())
                    .bind(&threads)
                    .bind(&starts)
                    .bind(&targets)
                    .fetch_all(&mut **conn)
                    .await
                    .map_err(|error| pg_read_error("pg_jump_ancestors_batch", error))?;
                acc.extend(part);
            }
            acc
        }
    };
    for (thread_raw, start_raw, depth_raw, landed_raw) in rows {
        let thread = ChatThreadId::parse(&thread_raw)?;
        let start = entry_seq(start_raw)?;
        let depth = u32::try_from(depth_raw).map_err(|_| {
            internal_not_committed("search_chat_depth", "invalid target branch depth")
        })?;
        let landed = entry_seq(landed_raw)?;
        out.insert((thread, start, depth), landed);
    }
    Ok(out)
}

async fn thread_has_redaction_or_compaction_after_tx(
    tx: &mut BackendConn<'_>,
    space_id: &SpaceId,
    thread: &ChatThreadId,
    after: SpaceSeq,
    through: SpaceSeq,
) -> Result<bool, PortError> {
    const REDACTION_SQL: &str = "SELECT EXISTS (SELECT 1 FROM chat_entries
        WHERE space_id = $1 AND redacted_at_seq IS NOT NULL AND redacted_at_seq > $2 AND thread_id = $3)";
    const COMPACTION_SQLITE_SQL: &str = "SELECT EXISTS (SELECT 1 FROM chat_entries
        WHERE space_id = $1 AND thread_id = $2 AND kind = 'compaction' AND created_space_seq > $3 AND created_space_seq <= $4)";
    const COMPACTION_PG_SQL: &str = "SELECT EXISTS (SELECT 1 FROM chat_entries
        WHERE space_id = $1 AND thread_id = $2 AND kind = 'compaction' AND created_space_seq > $3 AND created_space_seq <= $4)";
    let after_seq = after.get() as i64;
    let redacted: bool = match tx {
        BackendConn::Sqlite(conn) => sqlx::query_scalar(REDACTION_SQL)
            .bind(space_id.as_str())
            .bind(after_seq)
            .bind(thread.as_str())
            .fetch_one(&mut **conn)
            .await
            .map_err(|err| {
                internal_not_committed("sqlite_search_chat_delta_redact", err.to_string())
            })?,
        BackendConn::Postgres(conn) => sqlx::query_scalar(REDACTION_SQL)
            .bind(space_id.as_str())
            .bind(after_seq)
            .bind(thread.as_str())
            .fetch_one(&mut **conn)
            .await
            .map_err(|err| pg_read_error("pg_search_chat_delta_redact", err))?,
    };
    if redacted {
        return Ok(true);
    }
    match tx {
        BackendConn::Sqlite(conn) => sqlx::query_scalar(COMPACTION_SQLITE_SQL)
            .bind(space_id.as_str())
            .bind(thread.as_str())
            .bind(after_seq)
            .bind(through.get() as i64)
            .fetch_one(&mut **conn)
            .await
            .map_err(|err| {
                internal_not_committed("sqlite_search_chat_delta_compact", err.to_string())
            }),
        BackendConn::Postgres(conn) => sqlx::query_scalar(COMPACTION_PG_SQL)
            .bind(space_id.as_str())
            .bind(thread.as_str())
            .bind(after_seq)
            .bind(through.get() as i64)
            .fetch_one(&mut **conn)
            .await
            .map_err(|err| pg_read_error("pg_search_chat_delta_compact", err)),
    }
}

fn tx_budget(budget: &CallBudget, deadline: &CommandDeadline) -> Result<CallBudget, PortError> {
    let mut budget = budget.clone();
    budget.remaining = deadline.remaining(&budget)?.min(Duration::from_millis(250));
    Ok(budget)
}

async fn active_space(
    tx: &mut BackendConn<'_>,
    scope: &HistoryScope,
) -> Result<SpaceRecord, PortError> {
    let space = load_space_record(tx, &scope.space_id).await?;
    scope.check(&space.scope)?;
    if space.space.lifecycle != SpaceLifecycle::Active {
        return Err(DomainError::ResourceNotFound.into());
    }
    Ok(space)
}

fn make_hit(
    thread: &ChatThreadId,
    kind: ChatThreadKind,
    project_folder: Option<FolderId>,
    owner: PrincipalId,
    row: &Entry,
    text: String,
) -> Result<HydratedChatHit, PortError> {
    Ok(HydratedChatHit {
        thread: thread.clone(),
        entry: row.seq()?,
        kind,
        project_folder,
        owner,
        author: PrincipalId::parse(&row.author_id)?,
        text,
    })
}

async fn reachable(
    tx: &mut BackendConn<'_>,
    space: &SpaceId,
    thread: &ChatThreadId,
    tip: ThreadEntrySeq,
    entry: &Entry,
) -> Result<bool, PortError> {
    let tip_depth = if entry.seq()? == tip || entry.seq()? > tip {
        None
    } else {
        load_entry_depth_tx(tx, space, thread, tip).await?
    };
    reachable_with_tip_depth(tx, space, thread, tip, tip_depth, entry).await
}

async fn reachable_with_tip_depth(
    tx: &mut BackendConn<'_>,
    space: &SpaceId,
    thread: &ChatThreadId,
    tip: ThreadEntrySeq,
    tip_depth: Option<u32>,
    entry: &Entry,
) -> Result<bool, PortError> {
    let seq = entry.seq()?;
    if seq == tip {
        return Ok(true);
    }
    if seq > tip {
        return Ok(false);
    }
    let depth = entry.depth()?;
    let Some(tip_depth) = tip_depth else {
        return Ok(false);
    };
    if tip_depth <= depth {
        return Ok(false);
    }
    Ok(jump_to_ancestor_at_depth_tx(tx, space, thread, tip, depth).await? == Some(seq))
}

async fn load_entry(
    tx: &mut BackendConn<'_>,
    space: &SpaceId,
    thread: &ChatThreadId,
    seq: ThreadEntrySeq,
) -> Result<Option<Entry>, PortError> {
    const SQL: &str = "SELECT entry_seq, parent_seq, CAST(branch_depth AS BIGINT) AS branch_depth,
        kind, author_id, body_format, inline_text, payload_blake3, CAST(checkpoint_stale AS BIGINT) AS checkpoint_stale,
        CAST(ext_space_tainted AS BIGINT) AS ext_space_tainted FROM chat_entries
        WHERE space_id = $1 AND thread_id = $2 AND entry_seq = $3";
    match tx {
        BackendConn::Sqlite(conn) => sqlx::query_as(SQL)
            .bind(space.as_str())
            .bind(thread.as_str())
            .bind(seq.get() as i64)
            .fetch_optional(&mut **conn)
            .await
            .map_err(|error| internal_not_committed("sqlite_search_chat_entry", error.to_string())),
        BackendConn::Postgres(conn) => sqlx::query_as(SQL)
            .bind(space.as_str())
            .bind(thread.as_str())
            .bind(seq.get() as i64)
            .fetch_optional(&mut **conn)
            .await
            .map_err(|error| pg_read_error("pg_search_chat_entry", error)),
    }
}

async fn load_entries_for_thread_batch_tx(
    tx: &mut BackendConn<'_>,
    space: &SpaceId,
    thread: &ChatThreadId,
    seqs: &[ThreadEntrySeq],
) -> Result<BTreeMap<ThreadEntrySeq, Entry>, PortError> {
    let mut out = BTreeMap::new();
    if seqs.is_empty() {
        return Ok(out);
    }
    let rows: Vec<Entry> = match tx {
        BackendConn::Sqlite(conn) => {
            let mut acc = Vec::with_capacity(seqs.len());
            for chunk in seqs.chunks(200) {
                let mut qb = sqlx::QueryBuilder::<sqlx::Sqlite>::new(
                    "SELECT entry_seq, parent_seq, CAST(branch_depth AS BIGINT) AS branch_depth,
                        kind, author_id, body_format, inline_text, payload_blake3,
                        CAST(checkpoint_stale AS BIGINT) AS checkpoint_stale,
                        CAST(ext_space_tainted AS BIGINT) AS ext_space_tainted
                     FROM chat_entries WHERE space_id = ",
                );
                qb.push_bind(space.as_str());
                qb.push(" AND thread_id = ");
                qb.push_bind(thread.as_str());
                qb.push(" AND entry_seq IN (");
                let mut sep = qb.separated(", ");
                for seq in chunk {
                    sep.push_bind(seq.get() as i64);
                }
                qb.push(")");
                let part = qb
                    .build_query_as::<Entry>()
                    .fetch_all(&mut **conn)
                    .await
                    .map_err(|error| {
                        internal_not_committed(
                            "sqlite_search_chat_entries_batch",
                            error.to_string(),
                        )
                    })?;
                acc.extend(part);
            }
            acc
        }
        BackendConn::Postgres(conn) => {
            const SQL: &str =
                "SELECT entry_seq, parent_seq, CAST(branch_depth AS BIGINT) AS branch_depth,
                kind, author_id, body_format, inline_text, payload_blake3,
                CAST(checkpoint_stale AS BIGINT) AS checkpoint_stale,
                CAST(ext_space_tainted AS BIGINT) AS ext_space_tainted
                FROM chat_entries WHERE space_id = $1 AND thread_id = $2 AND entry_seq = ANY($3)";
            let seq_vals: Vec<i64> = seqs.iter().map(|s| s.get() as i64).collect();
            sqlx::query_as(SQL)
                .bind(space.as_str())
                .bind(thread.as_str())
                .bind(&seq_vals)
                .fetch_all(&mut **conn)
                .await
                .map_err(|error| pg_read_error("pg_search_chat_entries_batch", error))?
        }
    };
    for entry in rows {
        out.insert(entry.seq()?, entry);
    }
    Ok(out)
}

async fn read_chain(
    tx: &mut BackendConn<'_>,
    space: &SpaceId,
    thread: &ChatThreadId,
    tip: ThreadEntrySeq,
    stop_at: Option<ThreadEntrySeq>,
    limit: PageLimit,
) -> Result<Vec<Entry>, PortError> {
    const SQL: &str = "WITH RECURSIVE chain(
        entry_seq, parent_seq, branch_depth, kind, author_id, body_format,
        inline_text, payload_blake3, checkpoint_stale, ext_space_tainted, hops
    ) AS (
        SELECT entry_seq, parent_seq, CAST(branch_depth AS BIGINT), kind, author_id, body_format,
               inline_text, payload_blake3, CAST(checkpoint_stale AS BIGINT), CAST(ext_space_tainted AS BIGINT), 1
        FROM chat_entries
        WHERE space_id = $1 AND thread_id = $2 AND entry_seq = $3 AND entry_seq <> $5
        UNION ALL
        SELECT p.entry_seq, p.parent_seq, CAST(p.branch_depth AS BIGINT), p.kind, p.author_id, p.body_format,
               p.inline_text, p.payload_blake3, CAST(p.checkpoint_stale AS BIGINT), CAST(p.ext_space_tainted AS BIGINT), c.hops + 1
        FROM chain c
        CROSS JOIN chat_entries p
        WHERE c.hops < $4
          AND p.space_id = $1 AND p.thread_id = $2 AND p.entry_seq = c.parent_seq
          AND p.entry_seq <> $5
    ) SELECT entry_seq, parent_seq, branch_depth, kind, author_id, body_format,
             inline_text, payload_blake3, checkpoint_stale, ext_space_tainted
      FROM chain
      ORDER BY hops ASC";
    let stop_seq = stop_at.map_or(-1_i64, |seq| seq.get() as i64);
    match tx {
        BackendConn::Sqlite(conn) => sqlx::query_as(SQL)
            .bind(space.as_str())
            .bind(thread.as_str())
            .bind(tip.get() as i64)
            .bind(i32::from(limit.get()))
            .bind(stop_seq)
            .fetch_all(&mut **conn)
            .await
            .map_err(|error| internal_not_committed("sqlite_search_chat_chain", error.to_string())),
        BackendConn::Postgres(conn) => sqlx::query_as(SQL)
            .bind(space.as_str())
            .bind(thread.as_str())
            .bind(tip.get() as i64)
            .bind(i32::from(limit.get()))
            .bind(stop_seq)
            .fetch_all(&mut **conn)
            .await
            .map_err(|error| pg_read_error("pg_search_chat_chain", error)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{CanonicalConfig, CanonicalRuntime, CreateSpaceSpec};
    use notarium_core::{
        auth::{
            EngineAuthContext, PendingTaint, SpaceGrant, SpaceRole, TAINT_SECRET_CONTENT,
            VerifiedHuman,
        },
        classes::DocClass,
        epoch::DataRoot,
        ids::{
            CommandKey, FolderId, GrantId, HistoryIncarnation, InstallationId, LeaseEpoch,
            PrincipalId, RequestId, SpaceId,
        },
        ports::{
            AppendChat, Cancellation, ChatEntryKind, ChatPort, CreateChat, Mutation, Preconditions,
        },
        receipt::CommandIdentity,
    };
    use std::sync::atomic::{AtomicU8, Ordering};

    static TEST_COUNTER: AtomicU8 = AtomicU8::new(1);

    fn temp_root(tag: &str) -> DataRoot {
        let dir = std::env::temp_dir().join(format!(
            "notarium-chat-search-unit-{tag}-{}-{}",
            std::process::id(),
            TEST_COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        DataRoot::new(dir)
    }

    fn owner_ctx(scope: &HistoryScope, owner: &PrincipalId, seed: u8) -> SpaceContext {
        let grant = SpaceGrant {
            role: SpaceRole::Owner,
            read_classes: DocClass::all(),
            write_classes: DocClass::all(),
            project_root: None,
        };
        let auth = EngineAuthContext::for_human(VerifiedHuman::attest(
            owner.clone(),
            GrantId::from_bytes([seed; 16]),
            BTreeMap::from([(scope.space_id.clone(), grant)]),
            true,
        ));
        SpaceContext::new(
            auth,
            scope.clone(),
            CallBudget {
                request: RequestId::from_bytes([seed; 16]),
                remaining: Duration::from_secs(10),
                cancellation: Cancellation::default(),
            },
        )
        .unwrap()
    }

    fn mut_req<T>(scope: &HistoryScope, actor: &PrincipalId, seed: u8, input: T) -> Mutation<T> {
        Mutation {
            identity: CommandIdentity {
                scope: scope.clone(),
                actor: actor.clone(),
                key: CommandKey::from_bytes([seed; 16]),
                hash: ContentDigest::from_bytes([seed; 32]),
            },
            preconditions: Preconditions::default(),
            input,
        }
    }

    async fn create_thread(
        store: &CanonicalStore,
        ctx: &SpaceContext,
        owner: &PrincipalId,
        thread: &ChatThreadId,
        seed: u8,
    ) {
        store
            .create_chat(
                ctx.clone(),
                mut_req(
                    ctx.scope(),
                    owner,
                    seed,
                    CreateChat {
                        thread: thread.clone(),
                        kind: ChatThreadKind::Personal,
                        owner: owner.clone(),
                        project_folder: None,
                        title: format!("Thread {seed}"),
                    },
                ),
            )
            .await
            .unwrap();
    }

    #[allow(clippy::too_many_arguments)]
    async fn append_text(
        store: &CanonicalStore,
        ctx: &SpaceContext,
        owner: &PrincipalId,
        thread: &ChatThreadId,
        parent: ThreadEntrySeq,
        text: String,
        tainted: bool,
        seed: u8,
    ) -> ThreadEntrySeq {
        store
            .append_chat(
                ctx.clone(),
                mut_req(
                    ctx.scope(),
                    owner,
                    seed,
                    AppendChat {
                        thread: thread.clone(),
                        parent,
                        kind: ChatEntryKind::Human,
                        body: ChatInputBody::Text(text),
                        referenced_notes: Vec::new(),
                        tool_calls: Vec::new(),
                        compacts_through: None,
                        egress_delta: None,
                        interruption: None,
                        proposed_diff: None,
                        proposed_effect: None,
                        tainted,
                    },
                ),
            )
            .await
            .unwrap()
            .value
            .seq
    }

    #[tokio::test]
    async fn recheck_hydrated_chat_hits_preserves_rank_order_and_clean_overflow_witness() {
        let root = temp_root("recheck-rank");
        let (store, runtime) = CanonicalRuntime::open(CanonicalConfig::local_default(
            InstallationId::from_bytes([0x61; 16]),
            root.clone(),
        ))
        .await
        .unwrap();

        let owner = PrincipalId::from_bytes([0x61; 16]);
        let scope = store
            .create_space(CreateSpaceSpec {
                space_id: SpaceId::from_bytes([0x61; 16]),
                incarnation: HistoryIncarnation::from_bytes([0x61; 16]),
                root_folder_id: FolderId::from_bytes([0x61; 16]),
                slug: "recheck-rank".into(),
                kind: SpaceKind::Personal,
                owner: owner.clone(),
                active_epoch: LeaseEpoch::new(1).unwrap(),
                initial_last_seq: SpaceSeq::ZERO,
                created_at: None,
            })
            .await
            .unwrap()
            .scope;
        let ctx = owner_ctx(&scope, &owner, 0x61);

        // 1. Clean thread with non-tip active ancestor `clean_non_tip` (NeedsJump when omitted from `verified_tips`)
        let clean_thread = ChatThreadId::from_bytes([0x71; 16]);
        create_thread(&store, &ctx, &owner, &clean_thread, 1).await;
        let clean_non_tip = append_text(
            &store,
            &ctx,
            &owner,
            &clean_thread,
            ThreadEntrySeq::ZERO,
            "clean ancestor".into(),
            false,
            2,
        )
        .await;
        let clean_tip = append_text(
            &store,
            &ctx,
            &owner,
            &clean_thread,
            clean_non_tip,
            "clean tip".into(),
            false,
            3,
        )
        .await;

        // 2. Tainted thread (exact TAINT_SECRET_CONTENT) with both non-tip ancestor and tip
        let tainted_thread = ChatThreadId::from_bytes([0x72; 16]);
        create_thread(&store, &ctx, &owner, &tainted_thread, 4).await;
        let secret_ctx = owner_ctx(&scope, &owner, 0x62);
        PendingTaint::from_bits(TAINT_SECRET_CONTENT).commit(secret_ctx.auth());
        let tainted_non_tip = append_text(
            &store,
            &secret_ctx,
            &owner,
            &tainted_thread,
            ThreadEntrySeq::ZERO,
            "tainted ancestor".into(),
            false,
            5,
        )
        .await;
        let tainted_tip = append_text(
            &store,
            &secret_ctx,
            &owner,
            &tainted_thread,
            tainted_non_tip,
            "tainted tip".into(),
            false,
            6,
        )
        .await;

        // 3. Thread with an unreachable sibling branch entry `detached_entry` (fails NeedsJump)
        let detached_thread = ChatThreadId::from_bytes([0x73; 16]);
        create_thread(&store, &ctx, &owner, &detached_thread, 7).await;
        let detached_entry = append_text(
            &store,
            &ctx,
            &owner,
            &detached_thread,
            ThreadEntrySeq::ZERO,
            "stale sibling".into(),
            false,
            8,
        )
        .await;
        let _active_sibling = append_text(
            &store,
            &ctx,
            &owner,
            &detached_thread,
            ThreadEntrySeq::ZERO,
            "active sibling tip".into(),
            false,
            9,
        )
        .await;

        let deadline = CommandDeadline::start(&ctx.budget, "recheck_unit");

        // Case A (rank-order inversion test): `[clean_non_tip (NeedsJump), tainted_tip (Verified)]`
        // Passing empty `verified_tips` forces `clean_non_tip` through `NeedsJump` while `tainted_tip`
        // takes `ReachCheck::Verified`. `clean_non_tip` MUST win with zero taint mask!
        let (_, _, overflow_a) = store
            .recheck_hydrated_chat_hits(
                &ctx,
                &deadline,
                Vec::new(),
                vec![
                    (clean_thread.clone(), clean_non_tip),
                    (tainted_thread.clone(), tainted_tip),
                ],
                BTreeMap::new(),
            )
            .await
            .unwrap();
        assert_eq!(
            overflow_a,
            Some(((clean_thread.clone(), clean_non_tip), 0)),
            "higher-ranked reachable clean NeedsJump must beat lower-ranked tainted Verified overflow"
        );

        // Case B (unreachable control): `[detached_entry (NeedsJump, unreachable), tainted_tip (Verified)]`
        // Must fall back to `tainted_tip` with exact `TAINT_SECRET_CONTENT` mask.
        let (_, _, overflow_b) = store
            .recheck_hydrated_chat_hits(
                &ctx,
                &deadline,
                Vec::new(),
                vec![
                    (detached_thread, detached_entry),
                    (tainted_thread.clone(), tainted_tip),
                ],
                BTreeMap::new(),
            )
            .await
            .unwrap();
        assert_eq!(
            overflow_b,
            Some(((tainted_thread.clone(), tainted_tip), TAINT_SECRET_CONTENT)),
            "unreachable NeedsJump must fall back to verified tainted overflow with exact mask"
        );

        // Case C (clean Verified short-circuit): `[tainted_non_tip (NeedsJump), clean_tip (Verified)]`
        // Clean verified overflow witness avoids unnecessary tainted-jump over-tainting.
        let (_, _, overflow_c) = store
            .recheck_hydrated_chat_hits(
                &ctx,
                &deadline,
                Vec::new(),
                vec![
                    (tainted_thread, tainted_non_tip),
                    (clean_thread.clone(), clean_tip),
                ],
                BTreeMap::new(),
            )
            .await
            .unwrap();
        assert_eq!(
            overflow_c,
            Some(((clean_thread, clean_tip), 0)),
            "clean Verified overflow must short-circuit tainted NeedsJump without leaking taint"
        );

        runtime.shutdown().await.unwrap();
        let _ = std::fs::remove_dir_all(root.root());
    }

    #[tokio::test]
    async fn search_chat_hydration_enforces_parameterized_byte_cap_for_inline_and_cas_blobs() {
        let root = temp_root("byte-cap");
        let (store, runtime) = CanonicalRuntime::open(CanonicalConfig::local_default(
            InstallationId::from_bytes([0x64; 16]),
            root.clone(),
        ))
        .await
        .unwrap();

        let owner = PrincipalId::from_bytes([0x64; 16]);
        let scope = store
            .create_space(CreateSpaceSpec {
                space_id: SpaceId::from_bytes([0x64; 16]),
                incarnation: HistoryIncarnation::from_bytes([0x64; 16]),
                root_folder_id: FolderId::from_bytes([0x64; 16]),
                slug: "byte-cap".into(),
                kind: SpaceKind::Personal,
                owner: owner.clone(),
                active_epoch: LeaseEpoch::new(1).unwrap(),
                initial_last_seq: SpaceSeq::ZERO,
                created_at: None,
            })
            .await
            .unwrap()
            .scope;
        let ctx = owner_ctx(&scope, &owner, 0x64);
        let thread = ChatThreadId::from_bytes([0x74; 16]);
        create_thread(&store, &ctx, &owner, &thread, 11).await;

        // Entry 1: inline 200B; Entry 2: CAS blob (>32 KiB); Entry 3: inline 200B.
        let e1 = append_text(
            &store,
            &ctx,
            &owner,
            &thread,
            ThreadEntrySeq::ZERO,
            "a".repeat(200),
            false,
            12,
        )
        .await;
        let blob_len = (ChatInputBody::INLINE_MAX_BYTES as usize) + 4096;
        let e2 = append_text(
            &store,
            &ctx,
            &owner,
            &thread,
            e1,
            "b".repeat(blob_len),
            false,
            13,
        )
        .await;
        let e3 = append_text(
            &store,
            &ctx,
            &owner,
            &thread,
            e2,
            "c".repeat(200),
            false,
            14,
        )
        .await;
        let cutoff = store.read_space(&scope.space_id).await.unwrap().last_seq;
        let search_auth = ServiceAuthority::admit(ServicePurpose::Search);

        // 1. Seed reader (`read_searchable_chat_entries_page_until_with_cap`):
        // Walks backwards from tip `e3` (200B), then hits CAS blob `e2` (~36 KiB) > cap 1024B ->
        // keeps `e3`, sets `next_before = Some(e2)`.
        let page1 = store
            .read_searchable_chat_entries_page_until_with_cap(
                &search_auth,
                &ctx.budget,
                &scope,
                &thread,
                cutoff,
                None,
                None,
                PageLimit::new(10).unwrap(),
                1024,
            )
            .await
            .unwrap();
        assert_eq!(page1.entries.len(), 1);
        assert_eq!(page1.entries[0].entry, e3);
        assert_eq!(page1.next_before, Some(e2));

        // Second page starts at oversized CAS blob `e2`: first entry is always admitted even when
        // exceeding cap, while `e1` is deferred to `next_before = Some(e1)`.
        let page2 = store
            .read_searchable_chat_entries_page_until_with_cap(
                &search_auth,
                &ctx.budget,
                &scope,
                &thread,
                cutoff,
                page1.next_before,
                None,
                PageLimit::new(10).unwrap(),
                1024,
            )
            .await
            .unwrap();
        assert_eq!(page2.entries.len(), 1);
        assert_eq!(page2.entries[0].entry, e2);
        assert_eq!(page2.entries[0].text.len(), blob_len);
        assert_eq!(page2.next_before, Some(e1));

        // 2. Candidate hydration (`hydrate_chat_candidates_with_cap`):
        // With cap 1024B over `[e3 (200B), e2 (~36 KiB CAS blob), e1 (200B)]`,
        // only `e3` fits, `e2` triggers truncation and becomes the overflow witness.
        let hydrated = store
            .hydrate_chat_candidates_with_cap(
                &ctx,
                &[
                    (thread.clone(), e3),
                    (thread.clone(), e2),
                    (thread.clone(), e1),
                ],
                PageLimit::new(10).unwrap(),
                None,
                1024,
            )
            .await
            .unwrap();
        assert_eq!(hydrated.hits.len(), 1);
        assert_eq!(hydrated.hits[0].entry, e3);
        assert!(hydrated.truncated);
        assert_eq!(hydrated.overflow_witness, Some((thread.clone(), e2)));

        // Control: raising cap above `blob_len + 400` hydrates all 3 entries without truncation.
        let full = store
            .hydrate_chat_candidates_with_cap(
                &ctx,
                &[
                    (thread.clone(), e3),
                    (thread.clone(), e2),
                    (thread.clone(), e1),
                ],
                PageLimit::new(10).unwrap(),
                None,
                blob_len + 1024,
            )
            .await
            .unwrap();
        assert_eq!(full.hits.len(), 3);
        assert!(!full.truncated);
        assert_eq!(full.overflow_witness, None);

        runtime.shutdown().await.unwrap();
        let _ = std::fs::remove_dir_all(root.root());
    }
}
