//! Read-only search carriers over canonical history and live lifecycle fences.

use super::has_post_cutoff_purge_of_prior_note_tx;
use crate::{
    codec::{
        NoteRevisionMetadata, RevisionMetadataEnvelope, RevisionMetadataPayload, i64_to_space_seq,
        internal_not_committed,
    },
    domain::common::{
        CommandDeadline, DeferredOrigin, FolderAncestryCache, HistoricalFolderCache,
        RevisionAccess, SearchHead, extract_note_preview, live_search_batch,
    },
    projection_read::map_notes_at_batch,
    runtime::{
        CanonicalStore, SpaceRecord, load_space_record, pg_read_error, validate_snapshot_cutoff_tx,
    },
    sql_exec::BackendConn,
};
use notarium_core::{
    DomainError,
    auth::{EngineAuthContext, ResourceFacts, SpaceLifecycle},
    classes::{ClassEgressFence, ClassifiedDocument, ClassifiedMetadata, DocClass, SearchMetadata},
    error::{PortError, ValidationReason},
    ids::{ContentDigest, FolderId, NoteId, PrincipalId, RevisionId, SpaceSeq},
    model::{HistoryScope, Lifecycle, NoteRef},
    ports::{CallBudget, NoteRevision, PageLimit, ServiceAuthority, ServicePurpose, SpaceContext},
    query::{FieldObservation, FieldValue},
    receipt::{
        ChangeCursor, OverlayDecision, OverlayRowVersion, ReceiptSet, TrustedMutationEffect,
        plan_overlay,
    },
};
use std::{collections::BTreeMap, sync::Arc, time::Duration};

#[derive(Clone, Copy, Debug)]
enum SearchBatchByteBudget {
    TruncatePrefix(u64),
    StrictReject(u64),
}

#[derive(Clone, Debug)]
pub struct SearchIndexedNote {
    pub note_id: NoteId,
    pub document: ClassifiedDocument,
    pub title: String,
    pub parent_folder_id: FolderId,
    pub enclosing_project: Option<FolderId>,
    pub revision_actor: PrincipalId,
    /// Folder ancestry was active at the indexing cut and the last live check.
    pub remote_indexable: bool,
}

#[derive(Clone, Debug)]
pub struct SearchNotesSeedPage {
    pub cutoff: ChangeCursor,
    pub notes: Vec<SearchIndexedNote>,
    pub next_after: Option<NoteId>,
    pub examined_keys: usize,
    pub truncated_by_budget: bool,
}

#[derive(Clone)]
struct PendingNote {
    access: RevisionAccess,
    meta: NoteRevisionMetadata,
    revision: RevisionId,
    actor: PrincipalId,
    digest: ContentDigest,
    facts: ResourceFacts,
    space_service: bool,
    active_ancestry: bool,
}

#[derive(Clone, Debug)]
pub struct SearchOverlayNote {
    pub note_id: NoteId,
    pub document: ClassifiedDocument,
    pub title: String,
    pub path: String,
    pub preview: String,
    pub parent_folder_id: FolderId,
    /// Receipt-only rows may not yet have a node in the projection's service mask.
    pub space_service: bool,
    pub fields: BTreeMap<String, FieldObservation<FieldValue>>,
}

/// The revision shown by a projected cut, or the exact revision of a receipt.
pub struct SearchDocumentTarget {
    pub note_id: NoteId,
    pub revision: RevisionId,
    pub projected_at: Option<SpaceSeq>,
}

impl SearchIndexedNote {
    fn apply_refreshed_placement(
        &mut self,
        head: &SearchHead,
        original: Option<(ResourceFacts, Lifecycle)>,
    ) -> Result<(), PortError> {
        let is_head = self.document.revision() == &head.revision;
        if !is_head && let Some((facts, lifecycle)) = original {
            self.document.bind_original(facts, lifecycle)?;
        }
        self.remote_indexable &=
            is_head && head.active && head.facts.project == self.enclosing_project;
        self.document
            .bind_current(head.facts.clone(), Lifecycle::Active)?;
        Ok(())
    }

    // A concurrent edit during CAS is not a purge. Keep the selected cut
    // and bind the newly historical revision to its original placement.
    async fn refresh_placement(
        &mut self,
        tx: &mut BackendConn<'_>,
        space: &SpaceRecord,
        live_folders: &FolderAncestryCache,
        head: &SearchHead,
        deferred: Option<&DeferredOrigin>,
        origins: &mut HistoricalFolderCache,
    ) -> Result<(), PortError> {
        let is_head = self.document.revision() == &head.revision;
        let original = if !is_head && let Some(origin) = deferred {
            Some(
                origin
                    .load(
                        tx,
                        space,
                        live_folders,
                        origins,
                        self.document.class(),
                        &self.note_id,
                    )
                    .await?,
            )
        } else {
            None
        };
        self.apply_refreshed_placement(head, original)
    }
}

struct SearchTargetNote {
    deferred: Option<DeferredOrigin>,
    note: SearchIndexedNote,
    path: String,
    space_service: bool,
    fields: BTreeMap<String, FieldObservation<FieldValue>>,
}

enum Notes {
    Seed {
        after: Option<NoteId>,
        limit: PageLimit,
    },
    Selected(Vec<NoteId>),
}

impl CanonicalStore {
    /// A receipt overlay may only reuse the base cut's folder and schema state.
    pub async fn plan_search_overlay(
        &self,
        authority: &ServiceAuthority,
        budget: &CallBudget,
        scope: &HistoryScope,
        base: SpaceSeq,
        receipts: &ReceiptSet,
    ) -> Result<Option<Vec<OverlayRowVersion>>, PortError> {
        authority.require(ServicePurpose::Search)?;
        let selected: Vec<_> = receipts
            .for_scope(scope)?
            .into_iter()
            .filter(|receipt| receipt.seq() > base)
            .cloned()
            .collect();
        let scope = scope.clone();
        let receipts = receipts.clone();
        self.with_read_tx_budget(Some(budget), |tx| {
            Box::pin(async move {
                active_space(tx, &scope).await?;
                let through = selected
                    .iter()
                    .map(|receipt| receipt.seq())
                    .max()
                    .unwrap_or(base);
                if !crate::projection_read::structural_overlay_supported(tx, &scope, base, through)
                    .await?
                {
                    return Ok(None);
                }
                let mut effects = Vec::with_capacity(selected.len());
                for receipt in selected {
                    let (_kind, effect) =
                        super::resolve_receipt_effect_tx(tx, &scope, receipt.seq()).await?;
                    effects.push(TrustedMutationEffect { receipt, effect });
                }
                match plan_overlay(
                    &scope,
                    base,
                    &receipts,
                    &effects,
                    crate::codec::EFFECT_PAYLOAD_BUDGET_BYTES,
                )? {
                    OverlayDecision::Bounded { versions } => Ok(Some(versions)),
                    OverlayDecision::AwaitProjection { .. } => Ok(None),
                }
            })
        })
        .await
    }

    pub const MAX_OVERLAY_HYDRATE_BYTES: u64 = 16 * 1024 * 1024;

    pub async fn read_note_revisions_for_overlay(
        &self,
        authority: &ServiceAuthority,
        ctx: SpaceContext,
        filter_cut: SpaceSeq,
        targets: Vec<(NoteId, RevisionId)>,
        max_batch_bytes: u64,
    ) -> Result<Vec<(NoteId, Option<SearchOverlayNote>)>, PortError> {
        authority.require(ServicePurpose::Search)?;
        if targets.len() > 8 {
            return Err(DomainError::validation(ValidationReason::InvalidLimit).into());
        }
        let targets = targets
            .into_iter()
            .map(|(note_id, revision)| SearchDocumentTarget {
                note_id,
                revision,
                projected_at: None,
            })
            .collect();
        let scope = ctx.scope().clone();
        let auth = ctx.auth().clone();
        self.read_search_targets(
            ctx.budget,
            scope,
            targets,
            auth,
            Some(filter_cut),
            SearchBatchByteBudget::StrictReject(
                max_batch_bytes.min(Self::MAX_OVERLAY_HYDRATE_BYTES),
            ),
        )
        .await?
        .into_iter()
        .map(|(key, row)| {
            let overlay = row
                .map(|row| {
                    let note = row.note;
                    let content =
                        ClassEgressFence::index_for_search(note.document.clone(), authority)?;
                    Ok::<_, DomainError>(SearchOverlayNote {
                        note_id: note.note_id,
                        preview: extract_note_preview(content.text(), content.provenance().class()),
                        document: note.document,
                        title: note.title,
                        path: row.path,
                        parent_folder_id: note.parent_folder_id,
                        space_service: row.space_service,
                        fields: row.fields,
                    })
                })
                .transpose()?;
            Ok((key, overlay))
        })
        .collect()
    }

    /// Recipient preflight needs the projected and current facts, without opening CAS for previews.
    pub async fn read_search_candidate_metadata(
        &self,
        ctx: &SpaceContext,
        cutoff: SpaceSeq,
        notes: Vec<NoteId>,
    ) -> Result<BTreeMap<NoteId, SearchMetadata>, PortError> {
        crate::domain::common::read_placement_batches(&ctx.budget, &notes, |notes, budget| {
            let scope = ctx.scope().clone();
            let auth = ctx.auth().clone();
            async move {
                self.with_read_tx_budget(Some(&budget), |tx| {
                    Box::pin(async move {
                        let space = active_space(tx, &scope).await?;
                        validate_snapshot_cutoff_tx(tx, &scope, Some(cutoff)).await?;
                        let mut folders = FolderAncestryCache::default();
                        let mut live = live_search_batch(tx, &space, &notes, &mut folders).await?;
                        live.retain(|_, head| {
                            head.active && auth.can_view_resource(&head.facts).is_ok()
                        });
                        let ids: Vec<_> = live.keys().cloned().collect();
                        let mut projected = BTreeMap::new();
                        load_projected_search_rows(
                            tx,
                            &space,
                            cutoff,
                            &ids,
                            &live,
                            &folders,
                            &auth,
                            &mut projected,
                        )
                        .await?;
                        let mut metadata = BTreeMap::new();
                        for ((_, id), row) in projected {
                            let Some(current) = live.remove(&id) else {
                                continue;
                            };
                            let mut card = ClassifiedMetadata::from_canonical(
                                NoteRef {
                                    space_id: scope.space_id.clone(),
                                    note_id: id.clone(),
                                },
                                row.revision,
                                row.facts,
                                Lifecycle::Active,
                                row.digest,
                            )?;
                            if let Some(original) = row.access.original {
                                let (facts, lifecycle) = *original;
                                card.bind_original(facts, lifecycle)?;
                            }
                            card.bind_current(current.facts, Lifecycle::Active)?;
                            if let Ok(card) = ClassEgressFence::search_preflight(card, &auth) {
                                metadata.insert(id, card);
                            }
                        }
                        Ok(metadata)
                    })
                })
                .await
            }
        })
        .await
    }

    pub async fn read_authorized_documents_for_search_bounded(
        &self,
        ctx: SpaceContext,
        targets: Vec<SearchDocumentTarget>,
        max_batch_bytes: u64,
    ) -> Result<Vec<Option<Arc<ClassifiedDocument>>>, PortError> {
        if targets.len() > 200 {
            return Err(DomainError::validation(ValidationReason::InvalidLimit).into());
        }
        let scope = ctx.scope().clone();
        let auth = ctx.auth().clone();
        let rows = self
            .read_search_targets(
                ctx.budget,
                scope,
                targets,
                auth.clone(),
                None,
                SearchBatchByteBudget::TruncatePrefix(max_batch_bytes),
            )
            .await?;
        Ok(rows
            .into_iter()
            .map(|(_, row)| {
                row.and_then(|SearchTargetNote { note, .. }| {
                    ClassEgressFence::check_search(&note.document, &auth).ok()?;
                    Some(Arc::new(note.document))
                })
            })
            .collect())
    }

    async fn read_search_targets(
        &self,
        budget: CallBudget,
        scope: HistoryScope,
        targets: Vec<SearchDocumentTarget>,
        auth: EngineAuthContext,
        filter_cut: Option<SpaceSeq>,
        byte_budget: SearchBatchByteBudget,
    ) -> Result<Vec<(NoteId, Option<SearchTargetNote>)>, PortError> {
        let deadline = CommandDeadline::start(&budget, "read_search_targets");
        let mut tx_budget = budget.clone();
        tx_budget.remaining = deadline.remaining(&budget)?.min(Duration::from_millis(250));
        let scope_for_tx = scope.clone();
        let auth_for_tx = auth.clone();
        let pending = self
            .with_read_tx_budget(Some(&tx_budget), |tx| {
                Box::pin(async move {
                    let space = active_space(tx, &scope_for_tx).await?;
                    let schema = match filter_cut {
                        Some(cut) => {
                            validate_snapshot_cutoff_tx(tx, &scope_for_tx, Some(cut)).await?;
                            crate::projection_read::schema_at(tx, &scope_for_tx, cut).await?
                        }
                        None => None,
                    };
                    let mut unique_ids = Vec::new();
                    let mut seen_ids = std::collections::BTreeSet::new();
                    for target in &targets {
                        if seen_ids.insert(target.note_id.clone()) {
                            unique_ids.push(target.note_id.clone());
                        }
                    }
                    let mut folders = FolderAncestryCache::default();
                    let mut live_visible =
                        live_search_batch(tx, &space, &unique_ids, &mut folders).await?;
                    live_visible.retain(|_, head| {
                        head.active && auth_for_tx.can_view_resource(&head.facts).is_ok()
                    });

                    let mut projected_by_cut = BTreeMap::<SpaceSeq, Vec<NoteId>>::new();
                    for target in &targets {
                        if let Some(cutoff) = target.projected_at
                            && live_visible.contains_key(&target.note_id)
                        {
                            projected_by_cut
                                .entry(cutoff)
                                .or_default()
                                .push(target.note_id.clone());
                        }
                    }
                    let mut projected_rows = BTreeMap::<(SpaceSeq, NoteId), PendingNote>::new();
                    for (cutoff, mut note_ids) in projected_by_cut {
                        validate_snapshot_cutoff_tx(tx, &scope_for_tx, Some(cutoff)).await?;
                        note_ids.sort();
                        note_ids.dedup();
                        load_projected_search_rows(
                            tx,
                            &space,
                            cutoff,
                            &note_ids,
                            &live_visible,
                            &folders,
                            &auth_for_tx,
                            &mut projected_rows,
                        )
                        .await?;
                    }

                    let mut origins = HistoricalFolderCache::default();
                    let mut slots = Vec::with_capacity(targets.len());
                    let mut acc_bytes = 0u64;
                    for target in targets {
                        let mut row = if !live_visible.contains_key(&target.note_id) {
                            None
                        } else if let Some(cutoff) = target.projected_at {
                            projected_rows
                                .get(&(cutoff, target.note_id.clone()))
                                .filter(|pending| pending.revision == target.revision)
                                .cloned()
                                .map(|pending| (pending, String::new()))
                        } else {
                            load_exact_note(
                                tx,
                                &space,
                                &target,
                                &folders,
                                &mut origins,
                                &auth_for_tx,
                                filter_cut,
                                &live_visible[&target.note_id].revision,
                            )
                            .await?
                        };
                        if let Some((pending, _)) = &mut row {
                            if filter_cut.is_some() {
                                refresh_overlay_fields(&mut pending.meta, schema.as_ref());
                            } else {
                                // Outside overlay hydration, `evaluated_fields` are unused;
                                // free their allocation immediately to avoid retaining large
                                // field keys across duplicate/batch entries.
                                let _ = std::mem::take(&mut pending.meta.evaluated_fields);
                            }
                            // Free metadata buffers not needed for search carrier hydration
                            // before accumulating `slots` (using `take` rather than `clear`
                            // so heap capacity is released immediately). Keep `title`
                            // because `SearchIndexedNote.title` feeds search cards and overlay hits.
                            pending.meta.raw_fields = None;
                            let _ = std::mem::take(&mut pending.meta.diagnostics);
                            let _ = std::mem::take(&mut pending.meta.slug);
                            let _ = std::mem::take(&mut pending.meta.slug_fold);
                        }
                        let sz = row.as_ref().map_or(0, |(p, _)| p.meta.byte_size);
                        match byte_budget {
                            SearchBatchByteBudget::TruncatePrefix(limit_bytes) => {
                                if !slots.is_empty() && acc_bytes.saturating_add(sz) > limit_bytes {
                                    break;
                                }
                            }
                            SearchBatchByteBudget::StrictReject(limit_bytes) => {
                                if acc_bytes.saturating_add(sz) > limit_bytes {
                                    return Err(DomainError::validation(
                                        ValidationReason::BudgetExceeded,
                                    )
                                    .into());
                                }
                            }
                        }
                        acc_bytes = acc_bytes.saturating_add(sz);
                        slots.push((target.note_id, row));
                    }
                    Ok(slots)
                })
            })
            .await?;
        use futures_util::stream::{self, StreamExt};
        const BLOB_FETCH_CONCURRENCY: usize = 8;
        const MAX_INFLIGHT_BLOB_KIB: u32 = 16 * 1024;
        let byte_limiter = Arc::new(tokio::sync::Semaphore::new(MAX_INFLIGHT_BLOB_KIB as usize));
        let mut rows: Vec<(NoteId, Option<SearchTargetNote>)> = Vec::with_capacity(pending.len());
        let mut fetched = stream::iter(pending.into_iter().map(|(key, row)| {
            let scope_cl = scope.clone();
            let budget_cl = budget.clone();
            let deadline_ref = &deadline;
            let limiter_cl = Arc::clone(&byte_limiter);
            async move {
                let mut item_budget = budget_cl;
                let loaded = match row {
                    Some((mut pending, path)) => {
                        let permits = (pending.meta.byte_size.div_ceil(1024) as u32)
                            .clamp(1, MAX_INFLIGHT_BLOB_KIB);
                        let _permit = deadline_ref
                            .prepare(&item_budget, || async {
                                limiter_cl.acquire_many_owned(permits).await.map_err(|err| {
                                    internal_not_committed("search_blob_byte_sem", err.to_string())
                                })
                            })
                            .await?;
                        // Recompute remaining budget after permit wait so CAS
                        // hydration cannot overrun the canonical port deadline.
                        item_budget.remaining = deadline_ref.remaining(&item_budget)?;
                        let fields = std::mem::take(&mut pending.meta.evaluated_fields);
                        let space_service = pending.space_service;
                        let deferred = pending.access.defer(
                            &pending.meta.parent_folder_id,
                            pending.meta.memory_slot.as_ref(),
                        );
                        self.load_search_carrier(&scope_cl, &item_budget, pending)
                            .await?
                            .map(|note| SearchTargetNote {
                                deferred,
                                note,
                                path,
                                space_service,
                                fields,
                            })
                    }
                    None => None,
                };
                Ok::<_, PortError>((key, loaded))
            }
        }))
        .buffered(BLOB_FETCH_CONCURRENCY);
        while let Some(item) = fetched.next().await {
            rows.push(item?);
        }
        drop(fetched);
        let mut live_ids = Vec::new();
        let mut seen = std::collections::BTreeSet::new();
        let mut checks = Vec::new();
        for (idx, (key, row)) in rows.iter().enumerate() {
            let Some(SearchTargetNote { note, deferred, .. }) = row else {
                continue;
            };
            if seen.insert(key.clone()) {
                live_ids.push(key.clone());
            }
            checks.push((
                idx,
                key.clone(),
                note.document.revision().clone(),
                note.document.class(),
                deferred.clone(),
            ));
        }
        if checks.is_empty() {
            return Ok(rows);
        }
        // Retry only the short visibility read transaction when its 250 ms
        // slice expires while the caller's overall deadline remains open, so
        // callers never re-read already hydrated CAS blobs past the byte cap.
        let (live, mut resolved_origins) = loop {
            tx_budget.remaining = deadline.remaining(&budget)?.min(Duration::from_millis(250));
            let scope_check = scope.clone();
            let auth_check = auth.clone();
            let ids_check = live_ids.clone();
            let checks_in = checks.clone();
            match self
                .with_read_tx_budget(Some(&tx_budget), |tx| {
                    Box::pin(async move {
                        let space = active_space(tx, &scope_check).await?;
                        let mut folders = FolderAncestryCache::default();
                        let live = live_search_batch(tx, &space, &ids_check, &mut folders).await?;
                        let mut origins = HistoricalFolderCache::default();
                        let mut resolved = BTreeMap::new();
                        for (idx, key, rev, class, deferred) in checks_in {
                            let Some(head) = live.get(&key).filter(|head| {
                                head.active && auth_check.can_view_resource(&head.facts).is_ok()
                            }) else {
                                continue;
                            };
                            if rev != head.revision
                                && let Some(origin) = deferred
                            {
                                let loaded = origin
                                    .load(tx, &space, &folders, &mut origins, class, &key)
                                    .await?;
                                resolved.insert(idx, loaded);
                            }
                        }
                        Ok((live, resolved))
                    })
                })
                .await
            {
                Ok(checked) => break checked,
                Err(PortError::DeadlineExceeded(_)) if deadline.remaining(&budget).is_ok() => {
                    continue;
                }
                Err(err) => return Err(err),
            }
        };
        for (idx, (key, row)) in rows.iter_mut().enumerate() {
            let Some(SearchTargetNote { note, .. }) = row else {
                continue;
            };
            let Some(head) = live
                .get(key)
                .filter(|head| head.active && auth.can_view_resource(&head.facts).is_ok())
            else {
                *row = None;
                continue;
            };
            note.apply_refreshed_placement(head, resolved_origins.remove(&idx))?;
            if note.document.revision() != &head.revision
                && note.document.metadata().can_view(&auth).is_err()
            {
                *row = None;
            }
        }
        Ok(rows)
    }

    /// Check whether a durable search cut still describes retained history.
    /// This needs neither an index reader nor access to any carrier bytes.
    pub async fn validate_search_index_cut(
        &self,
        authority: &ServiceAuthority,
        budget: CallBudget,
        cursor: ChangeCursor,
    ) -> Result<(), PortError> {
        authority.require(ServicePurpose::Search)?;
        self.with_read_tx_budget(Some(&budget), |tx| {
            Box::pin(async move {
                let space = active_space(tx, &cursor.scope).await?;
                let cutoff =
                    validate_snapshot_cutoff_tx(tx, &cursor.scope, Some(cursor.after)).await?;
                check_seed(tx, &space, cutoff).await
            })
        })
        .await
    }

    /// Verify current placement again when an admitted batch leaves the queue.
    /// This read never fetches document bytes.
    pub async fn can_index_remote_search_note(
        &self,
        authority: &ServiceAuthority,
        budget: CallBudget,
        scope: HistoryScope,
        target: NoteRevision,
        project: Option<FolderId>,
    ) -> Result<bool, PortError> {
        authority.require(ServicePurpose::Search)?;
        self.with_read_tx_budget(Some(&budget), |tx| {
            Box::pin(async move {
                let space = active_space(tx, &scope).await?;
                let mut live = FolderAncestryCache::default();
                Ok(live
                    .live_note_facts(tx, &space.space, &target.note, false)
                    .await?
                    .is_some_and(|current| {
                        current.revision == target.revision
                            && current.lifecycle == Lifecycle::Active
                            && current.facts.class != DocClass::EncryptedNote
                            && live.all_active(&space.space.id, &current.facts.ancestor_folders)
                            && current.facts.project == project
                    }))
            })
        })
        .await
    }

    /// Detect chat redactions that a search cut has not applied when its
    /// reader cannot be opened to merge away the old postings.
    pub async fn has_search_redaction_after(
        &self,
        authority: &ServiceAuthority,
        budget: CallBudget,
        cursor: ChangeCursor,
    ) -> Result<bool, PortError> {
        authority.require(ServicePurpose::Search)?;
        self.with_read_tx_budget(Some(&budget), |tx| {
            Box::pin(async move {
                let space = active_space(tx, &cursor.scope).await?;
                if cursor.after >= space.last_seq {
                    return Ok(false);
                }
                let scope = &space.scope;
                let cutoff = cursor.after.get() as i64;
                match tx {
                    BackendConn::Sqlite(conn) => sqlx::query_scalar(SEARCH_REDACTION_AFTER_SQL)
                        .bind(scope.space_id.as_str())
                        .bind(cutoff)
                        .fetch_one(&mut **conn)
                        .await
                        .map_err(|err| {
                            internal_not_committed("sqlite_search_redaction", err.to_string())
                        }),
                    BackendConn::Postgres(conn) => sqlx::query_scalar(SEARCH_REDACTION_AFTER_SQL)
                        .bind(scope.space_id.as_str())
                        .bind(cutoff)
                        .fetch_one(&mut **conn)
                        .await
                        .map_err(|err| pg_read_error("pg_search_redaction", err)),
                }
            })
        })
        .await
    }

    pub async fn read_searchable_notes_seed_page(
        &self,
        authority: &ServiceAuthority,
        budget: CallBudget,
        scope: HistoryScope,
        cutoff: Option<SpaceSeq>,
        after_note: Option<NoteId>,
        limit: PageLimit,
    ) -> Result<SearchNotesSeedPage, PortError> {
        authority.require(ServicePurpose::Search)?;
        if after_note.is_some() && cutoff.is_none() {
            return Err(DomainError::validation(ValidationReason::InvalidCutoff).into());
        }
        let (cutoff, rows, next_after, truncated_by_budget) = self
            .read_search_notes(
                budget,
                scope,
                cutoff,
                Notes::Seed {
                    after: after_note,
                    limit,
                },
            )
            .await?;
        let examined_keys = rows.len();
        Ok(SearchNotesSeedPage {
            cutoff,
            notes: rows.into_iter().filter_map(|(_, row)| row).collect(),
            next_after,
            examined_keys,
            truncated_by_budget,
        })
    }

    pub async fn read_note_documents_at_cutoff(
        &self,
        authority: &ServiceAuthority,
        budget: CallBudget,
        scope: HistoryScope,
        cutoff: SpaceSeq,
        notes: Vec<NoteId>,
    ) -> Result<Vec<(NoteId, Option<SearchIndexedNote>)>, PortError> {
        authority.require(ServicePurpose::Search)?;
        if notes.len() > 200 {
            return Err(DomainError::validation(ValidationReason::InvalidLimit).into());
        }
        let (_, rows, _, _) = self
            .read_search_notes(budget, scope, Some(cutoff), Notes::Selected(notes))
            .await?;
        Ok(rows)
    }

    async fn read_search_notes(
        &self,
        mut budget: CallBudget,
        scope: HistoryScope,
        cutoff: Option<SpaceSeq>,
        notes: Notes,
    ) -> Result<
        (
            ChangeCursor,
            Vec<(NoteId, Option<SearchIndexedNote>)>,
            Option<NoteId>,
            bool,
        ),
        PortError,
    > {
        let seed = matches!(&notes, Notes::Seed { .. });
        let deadline = CommandDeadline::start(&budget, "read_search_notes");
        let mut tx_budget = budget.clone();
        tx_budget.remaining = deadline.remaining(&budget)?.min(Duration::from_millis(250));
        let scope_for_tx = scope.clone();
        let (cutoff, keys, pending, next_after) = self
            .with_read_tx_budget(Some(&tx_budget), |tx| {
                Box::pin(async move {
                    let space = active_space(tx, &scope_for_tx).await?;
                    let cutoff = validate_snapshot_cutoff_tx(tx, &scope_for_tx, cutoff).await?;
                    if seed {
                        check_seed(tx, &space, cutoff).await?;
                    }
                    let (keys, next_after) = match notes {
                        Notes::Seed { after, limit } => {
                            let limit = usize::from(limit.get());
                            let mut keys = list_note_keys_at_or_below_cutoff_tx(
                                tx,
                                &scope_for_tx,
                                cutoff,
                                after.as_ref().map(NoteId::as_str),
                                limit as i64 + 1,
                            )
                            .await?
                            .iter()
                            .map(|key| NoteId::parse(key))
                            .collect::<Result<Vec<_>, _>>()?;
                            let next_after = (keys.len() > limit).then(|| keys[limit - 1].clone());
                            keys.truncate(limit);
                            (keys, next_after)
                        }
                        Notes::Selected(keys) => (keys, None),
                    };
                    let mut folders = FolderAncestryCache::default();
                    let live = live_search_batch(tx, &space, &keys, &mut folders).await?;
                    let visible = live.keys().cloned().collect::<Vec<_>>();
                    let revisions = crate::projection_read::map_notes_at_batch(
                        tx,
                        &scope_for_tx,
                        cutoff,
                        &visible,
                        |mut rev| {
                            rev.metadata.raw_fields = None;
                            let _ = std::mem::take(&mut rev.metadata.evaluated_fields);
                            let _ = std::mem::take(&mut rev.metadata.diagnostics);
                            rev
                        },
                    )
                    .await?;
                    let mut pending = Vec::with_capacity(revisions.len());
                    let mut origins = HistoricalFolderCache::default();
                    let hist_parents: Vec<FolderId> = revisions
                        .values()
                        .filter(|rev| {
                            rev.metadata.lifecycle == Lifecycle::Active
                                && rev.metadata.doc_class != DocClass::EncryptedNote
                        })
                        .map(|rev| rev.metadata.parent_folder_id.clone())
                        .collect();
                    origins
                        .preload_missing_tx(
                            tx,
                            &scope_for_tx.space_id,
                            &folders,
                            &hist_parents,
                            cutoff,
                        )
                        .await?;
                    for revision in revisions.into_values() {
                        let meta = revision.metadata;
                        if meta.lifecycle != Lifecycle::Active
                            || meta.doc_class == DocClass::EncryptedNote
                        {
                            continue;
                        }
                        let digest = meta.content_digest.ok_or_else(|| {
                            internal_not_committed(
                                "search_note_revision",
                                "active note is missing its carrier",
                            )
                        })?;
                        let (facts, ancestry) = origins
                            .build_resource_facts_at_cut_tx(
                                tx,
                                &scope_for_tx,
                                &space.space,
                                cutoff,
                                &folders,
                                &meta.parent_folder_id,
                                meta.doc_class,
                                meta.memory_slot.as_ref(),
                                Some(meta.note_id.clone()),
                                false,
                            )
                            .await?;
                        let head = live
                            .get(&meta.note_id)
                            .ok_or(DomainError::ResourceNotFound)?;
                        let access = origins
                            .revision_access_tx(
                                tx,
                                &space,
                                &folders,
                                cutoff,
                                revision.visibility_seq,
                                revision.revision_id == head.revision,
                                &facts,
                                meta.memory_slot.as_ref(),
                                meta.lifecycle,
                            )
                            .await?;
                        pending.push(PendingNote {
                            access,
                            meta,
                            revision: revision.revision_id,
                            actor: revision.revision_actor,
                            digest,
                            facts,
                            space_service: ancestry.space_service,
                            active_ancestry: ancestry.folder_lifecycle == Lifecycle::Active,
                        });
                    }
                    Ok((cutoff, keys, pending, next_after))
                })
            })
            .await?;

        const MAX_INDEX_BATCH_BYTES: u64 = 16 * 1024 * 1024;
        let pending_by_id: BTreeMap<NoteId, PendingNote> = pending
            .into_iter()
            .map(|note| (note.meta.note_id.clone(), note))
            .collect();
        let mut bounded_keys = Vec::with_capacity(keys.len());
        let mut bounded_pending = Vec::with_capacity(pending_by_id.len());
        let mut included_pending = std::collections::BTreeSet::new();
        let mut acc_bytes = 0u64;
        let mut truncated_at: Option<NoteId> = None;
        for key in &keys {
            // Count every materialized output copy toward the memory budget
            // while still deduplicating CAS blob fetches via `included_pending`.
            let sz = pending_by_id.get(key).map_or(0, |p| p.meta.byte_size);
            if !bounded_keys.is_empty() && acc_bytes.saturating_add(sz) > MAX_INDEX_BATCH_BYTES {
                truncated_at = bounded_keys.last().cloned();
                break;
            }
            acc_bytes = acc_bytes.saturating_add(sz);
            if let Some(p) = pending_by_id.get(key)
                && included_pending.insert(key.clone())
            {
                bounded_pending.push(p.clone());
            }
            bounded_keys.push(key.clone());
        }
        let keys = bounded_keys;
        let pending = bounded_pending;
        let truncated_by_budget = truncated_at.is_some();
        let next_after = if seed {
            truncated_at.or(next_after)
        } else {
            next_after
        };

        let mut loaded = BTreeMap::new();
        let mut deferred = BTreeMap::new();
        for note in pending {
            if let Some(origin) = note
                .access
                .defer(&note.meta.parent_folder_id, note.meta.memory_slot.as_ref())
            {
                deferred.insert(note.meta.note_id.clone(), origin);
            }
            budget.remaining = deadline.remaining(&budget)?;
            if let Some(note) = self.load_search_carrier(&scope, &budget, note).await? {
                loaded.insert(note.note_id.clone(), note);
            }
        }

        let ids = loaded.keys().cloned().collect::<Vec<_>>();
        // Fill missing and duplicate positions before the final live check.
        // Only an explicitly repeated note needs a second copy of the carrier.
        let mut rows: Vec<(NoteId, Option<SearchIndexedNote>)> = Vec::with_capacity(keys.len());
        let mut positions = BTreeMap::<NoteId, usize>::new();
        for key in keys {
            let note = match positions.entry(key.clone()) {
                std::collections::btree_map::Entry::Occupied(first) => rows[*first.get()].1.clone(),
                std::collections::btree_map::Entry::Vacant(first) => {
                    first.insert(rows.len());
                    loaded.remove(&key)
                }
            };
            rows.push((key, note));
        }

        tx_budget.remaining = deadline.remaining(&budget)?.min(Duration::from_millis(250));
        let scope_for_tx = scope.clone();
        let rows = self
            .with_read_tx_budget(Some(&tx_budget), |tx| {
                Box::pin(async move {
                    let space = active_space(tx, &scope_for_tx).await?;
                    if seed {
                        check_seed(tx, &space, cutoff).await?;
                    }
                    let mut folders = FolderAncestryCache::default();
                    let live = live_search_batch(tx, &space, &ids, &mut folders).await?;
                    let mut origins = HistoricalFolderCache::default();
                    for (key, row) in &mut rows {
                        if let Some(note) = row {
                            if let Some(head) = live.get(key) {
                                note.refresh_placement(
                                    tx,
                                    &space,
                                    &folders,
                                    head,
                                    deferred.get(key),
                                    &mut origins,
                                )
                                .await?;
                            } else {
                                *row = None;
                            }
                        }
                    }
                    Ok(rows)
                })
            })
            .await?;
        Ok((
            ChangeCursor {
                scope,
                after: cutoff,
            },
            rows,
            next_after,
            truncated_by_budget,
        ))
    }

    async fn load_search_carrier(
        &self,
        scope: &HistoryScope,
        budget: &CallBudget,
        pending: PendingNote,
    ) -> Result<Option<SearchIndexedNote>, PortError> {
        let expected_size = pending.meta.byte_size;
        if expected_size > notarium_core::document::MAX_BLOB_BYTES as u64 {
            return Err(DomainError::validation(ValidationReason::BudgetExceeded).into());
        }
        let bytes = match self
            .read_verified_blob_bounded(scope, pending.digest, Some(budget), expected_size)
            .await
        {
            Ok(bytes) => bytes,
            Err(PortError::Domain(DomainError::ResourceNotFound)) => return Ok(None),
            Err(error) => return Err(error),
        };
        if bytes.len() as u64 != expected_size {
            return Err(internal_not_committed(
                "search_note_byte_size",
                format!(
                    "note carrier byte size mismatch (expected {expected_size}, got {})",
                    bytes.len()
                ),
            ));
        }
        let text = String::from_utf8(bytes)
            .map_err(|_| internal_not_committed("search_note_utf8", "note carrier is not UTF-8"))?;
        let enclosing_project = pending.facts.project.clone();
        let mut document = ClassifiedDocument::from_canonical(
            NoteRef {
                space_id: scope.space_id.clone(),
                note_id: pending.meta.note_id.clone(),
            },
            pending.revision,
            pending.facts,
            pending.meta.lifecycle,
            text,
            pending.digest,
        )?;
        if let Some(original) = pending.access.original {
            let (facts, lifecycle) = *original;
            document.bind_original(facts, lifecycle)?;
        }
        Ok(Some(SearchIndexedNote {
            note_id: pending.meta.note_id,
            document,
            title: pending.meta.title,
            parent_folder_id: pending.meta.parent_folder_id,
            enclosing_project,
            revision_actor: pending.actor,
            remote_indexable: pending.active_ancestry,
        }))
    }
}

// Moves and restores can carry field observations from an earlier schema.
fn refresh_overlay_fields(
    meta: &mut NoteRevisionMetadata,
    schema: Option<&crate::projection_read::ProjectedSchemaSnapshot>,
) {
    if meta.schema_revision.as_ref() != schema.map(|schema| &schema.schema_rev_id) {
        meta.evaluated_fields = crate::codec::evaluate_fields_with_schema(
            meta.raw_fields.as_ref(),
            meta.diagnostics.first(),
            schema.map(|schema| &schema.fields),
        );
    }
}

const SEARCH_REDACTION_AFTER_SQL: &str = "SELECT EXISTS (SELECT 1 FROM chat_entries
    WHERE space_id = $1 AND redacted_at_seq IS NOT NULL AND redacted_at_seq > $2)";

async fn list_note_keys_at_or_below_cutoff_tx(
    tx: &mut BackendConn<'_>,
    scope: &HistoryScope,
    cutoff: SpaceSeq,
    after_key: Option<&str>,
    limit: i64,
) -> Result<Vec<String>, PortError> {
    // The enclosing snapshot has checked the space incarnation. Head identity and
    // creation sequence survive edits, trash and purge; revisions supply the state at the cut.
    const PAGE_SQLITE: &str = "SELECT note_id FROM note_heads
        WHERE space_id = $1 AND note_id > $2 AND created_seq <= $3
        ORDER BY note_id LIMIT $4";
    const PAGE_PG: &str = "SELECT note_id FROM note_heads
        WHERE space_id = $1 AND note_id COLLATE \"C\" > $2 AND created_seq <= $3
        ORDER BY note_id COLLATE \"C\" LIMIT $4";
    let after = after_key.unwrap_or(""); // All NoteIds are nonempty.
    let cut = cutoff.get() as i64;
    match tx {
        BackendConn::Sqlite(conn) => sqlx::query_scalar(PAGE_SQLITE)
            .bind(scope.space_id.as_str())
            .bind(after)
            .bind(cut)
            .bind(limit)
            .fetch_all(&mut **conn)
            .await
            .map_err(|err| internal_not_committed("sqlite_seed_note_keys", err.to_string())),
        BackendConn::Postgres(conn) => sqlx::query_scalar(PAGE_PG)
            .bind(scope.space_id.as_str())
            .bind(after)
            .bind(cut)
            .bind(limit)
            .fetch_all(&mut **conn)
            .await
            .map_err(|err| crate::runtime::pg_read_error("pg_seed_note_keys", err)),
    }
}

#[allow(clippy::too_many_arguments)]
async fn load_exact_note(
    tx: &mut BackendConn<'_>,
    space: &SpaceRecord,
    target: &SearchDocumentTarget,
    folders: &FolderAncestryCache,
    origins: &mut HistoricalFolderCache,
    auth: &EngineAuthContext,
    filter_cut: Option<SpaceSeq>,
    head: &RevisionId,
) -> Result<Option<(PendingNote, String)>, PortError> {
    let note = &target.note_id;
    let revision = target.revision.clone();
    const SQL: &str =
        "SELECT metadata_msgpack, visibility_seq, actor_id, content_blake3 FROM revisions
        WHERE space_id = $1 AND rev_id = $2 AND entity_type = 'note' AND entity_key = $3
          AND history_incarnation = $4";
    type ExactNoteRow = (Vec<u8>, i64, String, Option<Vec<u8>>);
    let row: Option<ExactNoteRow> = match tx {
        BackendConn::Sqlite(conn) => sqlx::query_as(SQL)
            .bind(space.scope.space_id.as_str())
            .bind(revision.as_str())
            .bind(note.as_str())
            .bind(space.scope.incarnation.as_bytes().as_slice())
            .fetch_optional(&mut **conn)
            .await
            .map_err(|err| internal_not_committed("sqlite_search_exact", err.to_string()))?,
        BackendConn::Postgres(conn) => sqlx::query_as(SQL)
            .bind(space.scope.space_id.as_str())
            .bind(revision.as_str())
            .bind(note.as_str())
            .bind(space.scope.incarnation.as_bytes().as_slice())
            .fetch_optional(&mut **conn)
            .await
            .map_err(|err| pg_read_error("pg_search_exact", err))?,
    };
    let Some((bytes, visibility, actor, content_blake3)) = row else {
        return Ok(None);
    };
    let RevisionMetadataPayload::Note(meta) = RevisionMetadataEnvelope::decode(&bytes)?.payload
    else {
        return Err(internal_not_committed(
            "search_exact_revision",
            "expected note metadata",
        ));
    };
    if meta.note_id != *note {
        return Err(internal_not_committed(
            "search_exact_revision",
            "note revision identity does not match target",
        ));
    }
    if meta.doc_class == DocClass::EncryptedNote || meta.lifecycle != Lifecycle::Active {
        return Ok(None);
    }
    let digest = meta.content_digest.ok_or_else(|| {
        internal_not_committed(
            "search_exact_revision",
            "active note is missing its carrier",
        )
    })?;
    if content_blake3.as_deref() != Some(digest.as_bytes().as_slice()) {
        return Err(internal_not_committed(
            "search_exact_revision",
            "note metadata digest does not match revisions.content_blake3",
        ));
    }
    let recorded_at = i64_to_space_seq(visibility)?;
    // A rank-only receipt may select text older than the structural cut.
    // Overlay planning excludes folder changes from that cut to the receipt.
    let cutoff = match filter_cut {
        Some(cut) => cut.max(recorded_at),
        None if &revision == head => space.last_seq,
        None => recorded_at,
    };
    let (facts, ancestry) = origins
        .build_resource_facts_at_cut_tx(
            tx,
            &space.scope,
            &space.space,
            cutoff,
            folders,
            &meta.parent_folder_id,
            meta.doc_class,
            meta.memory_slot.as_ref(),
            Some(meta.note_id.clone()),
            false,
        )
        .await?;
    if ancestry.folder_lifecycle != Lifecycle::Active || auth.can_view_resource(&facts).is_err() {
        return Ok(None);
    }
    let access = origins
        .revision_access_tx(
            tx,
            space,
            folders,
            cutoff,
            recorded_at,
            &revision == head,
            &facts,
            meta.memory_slot.as_ref(),
            meta.lifecycle,
        )
        .await?;
    if !access.visible_to(auth) {
        return Ok(None);
    }
    let mut path = if ancestry.folder_path.is_empty() {
        format!("{}.md", meta.slug)
    } else {
        format!("{}/{}.md", ancestry.folder_path, meta.slug)
    };
    if !auth.can_access_space_wide(&space.space.id) {
        path = auth.visible_note_path(&facts, &path)?;
    }
    Ok(Some((
        PendingNote {
            access,
            meta,
            revision,
            actor: PrincipalId::parse(&actor)?,
            digest,
            facts,
            space_service: ancestry.space_service,
            active_ancestry: true,
        },
        path,
    )))
}

#[allow(clippy::too_many_arguments)]
async fn load_projected_search_rows(
    tx: &mut BackendConn<'_>,
    space: &SpaceRecord,
    cutoff: SpaceSeq,
    notes: &[NoteId],
    live: &BTreeMap<NoteId, SearchHead>,
    folders: &FolderAncestryCache,
    auth: &EngineAuthContext,
    rows: &mut BTreeMap<(SpaceSeq, NoteId), PendingNote>,
) -> Result<(), PortError> {
    let revisions = map_notes_at_batch(tx, &space.scope, cutoff, notes, |revision| {
        // Projected hits already have their card. Both recipient preflight
        // and carrier hydration need only placement, identity and size.
        // Exact receipt overlays load their own title and fields separately.
        let mut meta = revision.metadata;
        meta.title = String::new();
        meta.slug = String::new();
        meta.slug_fold = String::new();
        meta.raw_fields = None;
        let _ = std::mem::take(&mut meta.evaluated_fields);
        meta.diagnostics = Vec::new();
        (
            meta,
            revision.revision_id,
            revision.revision_actor,
            revision.visibility_seq,
        )
    })
    .await?;
    let mut origins = HistoricalFolderCache::default();
    let hist_parents: Vec<FolderId> = revisions
        .values()
        .filter(|(meta, ..)| {
            meta.lifecycle == Lifecycle::Active && meta.doc_class != DocClass::EncryptedNote
        })
        .map(|(meta, ..)| meta.parent_folder_id.clone())
        .collect();
    origins
        .preload_missing_tx(tx, &space.scope.space_id, folders, &hist_parents, cutoff)
        .await?;
    for (note_id, (meta, revision, actor, recorded_at)) in revisions {
        if meta.lifecycle != Lifecycle::Active || meta.doc_class == DocClass::EncryptedNote {
            continue;
        }
        let digest = meta.content_digest.ok_or_else(|| {
            internal_not_committed("search_note_revision", "active note is missing its carrier")
        })?;
        let (facts, ancestry) = origins
            .build_resource_facts_at_cut_tx(
                tx,
                &space.scope,
                &space.space,
                cutoff,
                folders,
                &meta.parent_folder_id,
                meta.doc_class,
                meta.memory_slot.as_ref(),
                Some(meta.note_id.clone()),
                false,
            )
            .await?;
        if ancestry.folder_lifecycle != Lifecycle::Active || auth.can_view_resource(&facts).is_err()
        {
            continue;
        }
        let Some(head) = live.get(&note_id) else {
            continue;
        };
        let access = origins
            .revision_access_tx(
                tx,
                space,
                folders,
                cutoff,
                recorded_at,
                revision == head.revision,
                &facts,
                meta.memory_slot.as_ref(),
                meta.lifecycle,
            )
            .await?;
        if !access.visible_to(auth) {
            continue;
        }
        rows.insert(
            (cutoff, note_id),
            PendingNote {
                access,
                meta,
                revision,
                actor,
                digest,
                facts,
                space_service: ancestry.space_service,
                active_ancestry: true,
            },
        );
    }
    Ok(())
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

async fn check_seed(
    tx: &mut BackendConn<'_>,
    space: &SpaceRecord,
    cutoff: SpaceSeq,
) -> Result<(), PortError> {
    if has_post_cutoff_purge_of_prior_note_tx(tx, &space.scope, cutoff, space.last_seq).await? {
        return Err(DomainError::validation(ValidationReason::CursorStale).into());
    }
    Ok(())
}

#[cfg(test)]
mod query_plan_tests {
    use super::SEARCH_REDACTION_AFTER_SQL;

    #[test]
    fn sqlite_search_redaction_uses_redacted_change_index() {
        let db = rusqlite::Connection::open_in_memory().unwrap();
        db.execute_batch(crate::schema::SQLITE_BASELINE_DDL)
            .unwrap();
        let sql = format!("EXPLAIN QUERY PLAN {SEARCH_REDACTION_AFTER_SQL}");
        let mut statement = db.prepare(&sql).unwrap();
        let mut rows = statement.raw_query();
        let mut plan = Vec::new();
        while let Some(row) = rows.next().unwrap() {
            plan.push(row.get::<_, String>(3).unwrap());
        }
        assert!(
            plan.iter()
                .any(|step| step.contains("idx_chat_entries_redacted_change")),
            "{plan:?}"
        );
    }
}

#[tokio::test]
async fn projected_search_candidates_drop_carrier_fields_before_admission() {
    use crate::{CanonicalConfig, CanonicalRuntime, CreateSpaceSpec};
    use notarium_core::{
        auth::{SpaceGrant, SpaceKind, SpaceRole, VerifiedHuman},
        epoch::DataRoot,
        ids::{
            CommandKey, GrantId, HistoryIncarnation, InstallationId, LeaseEpoch, RequestId, SpaceId,
        },
        ports::{Cancellation, CreateNote, Mutation, NoteWritePort, Preconditions},
        receipt::CommandIdentity,
    };

    let id = crate::codec::csprng_16().unwrap();
    let path = std::env::temp_dir().join(format!("notarium-search-candidates-{}", hex::encode(id)));
    let (store, runtime) = CanonicalRuntime::open(CanonicalConfig::local_default(
        InstallationId::from_bytes(id),
        DataRoot::new(&path),
    ))
    .await
    .unwrap();
    let space = store
        .create_space(CreateSpaceSpec {
            space_id: SpaceId::from_bytes(id),
            incarnation: HistoryIncarnation::from_bytes(id),
            root_folder_id: FolderId::from_bytes(id),
            slug: "candidates".into(),
            kind: SpaceKind::Personal,
            owner: PrincipalId::from_bytes(id),
            active_epoch: LeaseEpoch::new(1).unwrap(),
            initial_last_seq: SpaceSeq::ZERO,
            created_at: None,
        })
        .await
        .unwrap();
    let auth = EngineAuthContext::for_human(VerifiedHuman::attest(
        space.owner.clone(),
        GrantId::from_bytes(id),
        BTreeMap::from([(
            space.scope.space_id.clone(),
            SpaceGrant {
                role: SpaceRole::Owner,
                read_classes: DocClass::all(),
                write_classes: DocClass::all(),
                project_root: None,
            },
        )]),
        true,
    ));
    let ctx = SpaceContext::new(
        auth.clone(),
        space.scope.clone(),
        CallBudget {
            request: RequestId::from_bytes(id),
            remaining: Duration::from_secs(10),
            cancellation: Cancellation::default(),
        },
    )
    .unwrap();
    // A 200-candidate window would retain 150 MiB in raw and evaluated
    // summaries alone. Inspect the row shape with a small representative batch.
    let carrier = format!("---\nsummary: {}\n---\n# Quartz\n", "x".repeat(384 * 1024));
    let mut notes = Vec::new();
    let mut cutoff = SpaceSeq::ZERO;
    for seed in 1..=2 {
        let note = NoteId::from_bytes([seed; 16]);
        let committed = store
            .create_note(
                ctx.clone(),
                Mutation {
                    identity: CommandIdentity {
                        scope: space.scope.clone(),
                        actor: space.owner.clone(),
                        key: CommandKey::from_bytes([seed; 16]),
                        hash: ContentDigest::from_bytes([seed; 32]),
                    },
                    preconditions: Preconditions::default(),
                    input: CreateNote {
                        note: note.clone(),
                        class: DocClass::UserDoc,
                        parent: None,
                        slug: format!("candidate-{seed}"),
                        carrier: carrier.clone(),
                        folder_page: false,
                    },
                },
            )
            .await
            .unwrap();
        cutoff = committed.receipt.seq();
        notes.push(note);
    }
    let cards = store
        .read_search_candidate_metadata(&ctx, cutoff, notes.clone())
        .await
        .unwrap();
    let rows = store
        .with_read_tx(|tx| {
            Box::pin(async move {
                let mut rows = BTreeMap::new();
                let mut folders = FolderAncestryCache::default();
                let live = live_search_batch(tx, &space, &notes, &mut folders).await?;
                load_projected_search_rows(
                    tx, &space, cutoff, &notes, &live, &folders, &auth, &mut rows,
                )
                .await?;
                Ok(rows)
            })
        })
        .await
        .unwrap();
    runtime.shutdown().await.unwrap();
    let _ = std::fs::remove_dir_all(&path);
    assert_eq!(cards.len(), 2);
    assert_eq!(rows.len(), 2);
    for ((_, id), row) in rows {
        assert_eq!(cards[&id].provenance().revision(), &row.revision);
        assert_eq!(row.meta.byte_size, carrier.len() as u64);
        assert!(row.meta.raw_fields.is_none());
        assert!(row.meta.evaluated_fields.is_empty());
        assert_eq!(row.meta.title.capacity(), 0);
    }
}
