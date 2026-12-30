use super::{
    Eligible, QueryDelivery, Recall, align::Overlay, blocking_search, lexical_work_with_retry,
    ranking::Candidate,
};
use crate::{
    embed::RemoteConservativeTokenizerBudget,
    engine::{Clock, Published, SearchEngine, internal},
    lexical::{ChatCursor, ChunkRelevance, HitKey, LexicalFilter, RankedLexical},
    model::{Embedder, chunks_for},
    ports::SearchDocumentTarget,
    vector::SearchBudget,
};
use notarium_core::{
    DomainError,
    classes::{ClassEgressFence, ClassifiedDocument, ContentPart, SearchContent, SearchPart},
    error::{PortError, ValidationReason},
    ids::{ChatThreadId, NoteId, SpaceSeq, ThreadEntrySeq},
    model::SnapshotCut,
    ports::{
        ChatSearchHit, GetNote, NoteCard, SearchHit, SearchQuery, SearchRecipient, SpaceContext,
        StructuralSnapshot,
    },
    receipt::CausalBasis,
};
use notarium_syntax::chunk::TokenizerBudget;
use std::{
    cmp::Reverse,
    collections::{BTreeMap, HashMap, HashSet},
    sync::Arc,
};

const MAX_CHAT_PAGES: usize = 8;
// Bound independent folder paths in each canonical read transaction.
const HYDRATE_BATCH: usize = 8;

#[derive(Default)]
pub(super) struct DeliveryLoss {
    pub notes: bool,
    pub chats: bool,
    pub head_advanced: bool,
}

pub(super) struct OverflowNote {
    pub note: NoteId,
    pub cut: SpaceSeq,
    pub overlay: Option<notarium_core::ids::RevisionId>,
}

pub(super) struct NoteAdmission<'a> {
    pub placement: notarium_core::ports::NotePlacementFilter<'a>,
    pub context: &'a SpaceContext,
    pub clock: &'a Clock,
    pub cut: &'a SnapshotCut,
    pub overlay: &'a Overlay,
    pub recipient: Option<&'a dyn SearchRecipient>,
    pub pinned_project: bool,
    /// Canonical admission is needed for a recipient or a lagging project-pinned cut.
    pub preflight: bool,
    /// Recipient decisions made for lexical fallback and graph expansion in this query.
    pub checked: HashMap<NoteId, bool>,
    pub lost_admission: bool,
}

impl NoteAdmission<'_> {
    /// Placement is checked by the live fence even when a separate
    /// canonical metadata lookup is unnecessary.
    pub(super) fn scoped(&self) -> bool {
        self.pinned_project
            || self.preflight
            || self.recipient.is_some()
            || self.placement.folder.is_some()
            || self.placement.exclude_space_service
    }

    /// Only the admitted weak matches needed to complete the floor contribute
    /// lexical votes and graph seeds. Strict and independent vector votes keep
    /// their original rank.
    pub(super) async fn fill_fallback(
        &mut self,
        engine: &SearchEngine,
        ranked: &mut RankedLexical,
        floor: usize,
    ) -> Result<bool, PortError> {
        let notes = ranked.hits.iter().filter_map(|hit| match &hit.key {
            HitKey::Note(note) => Some(note),
            HitKey::Chat { .. } => None,
        });
        let admitted: std::collections::HashSet<NoteId> = self
            .select(engine, notes, |note| *note, floor, true)
            .await?
            .into_iter()
            .cloned()
            .collect();
        let filled = admitted.len() == floor;
        let mut pos = 0;
        let mut kept_strict = 0;
        ranked.hits.retain(|hit| {
            pos += 1;
            let keep = if pos <= ranked.strict_len {
                // Keep all strict hits in place so rejected strict candidates
                // never perturb strict RRF ranks when weak fallback runs.
                true
            } else {
                matches!(&hit.key, HitKey::Note(note) if admitted.contains(note))
            };
            if keep && pos <= ranked.strict_len {
                kept_strict += 1;
            }
            keep
        });
        ranked.strict_len = kept_strict;
        Ok(filled)
    }

    pub(super) async fn select<T>(
        &mut self,
        engine: &SearchEngine,
        ranked: impl Iterator<Item = T>,
        note: impl Fn(&T) -> &NoteId,
        limit: usize,
        remember: bool,
    ) -> Result<Vec<T>, PortError> {
        let mut unmasked =
            ranked.filter(|item| !self.overlay.get(note(item)).is_some_and(Option::is_none));
        let mut selected = Vec::with_capacity(limit);
        let batch_size = if self.preflight {
            limit.clamp(32, 200)
        } else {
            limit.clamp(32, 256)
        };
        loop {
            // A cached rejection cannot contribute to this query. Positive
            // decisions still pass the live visibility check below.
            let batch: Vec<_> = unmasked
                .by_ref()
                .filter(|item| self.checked.get(note(item)) != Some(&false))
                .take(batch_size)
                .collect();
            if batch.is_empty() {
                return Ok(selected);
            }
            let ids: Vec<_> = batch.iter().map(&note).cloned().collect();
            let mut check_ctx = self.context.clone();
            check_ctx.budget = self.clock.remaining()?;
            let flags = engine
                .live_flags(&check_ctx, self.cut, &ids, self.placement)
                .await?;
            // Fallback may have dropped the next weak match on the strength
            // of an admission that a later placement check now rejects.
            self.lost_admission |= ids
                .iter()
                .zip(&flags)
                .any(|(id, visible)| !visible && self.checked.get(id) == Some(&true));
            let visible: Vec<_> = batch
                .into_iter()
                .zip(flags)
                .filter_map(|(candidate, visible)| visible.then_some(candidate))
                .collect();
            let mut metadata = BTreeMap::new();
            if self.preflight {
                let projected: Vec<_> = visible
                    .iter()
                    .map(&note)
                    .filter(|id| !self.overlay.contains_key(*id) && !self.checked.contains_key(*id))
                    .cloned()
                    .collect();
                if !projected.is_empty() {
                    check_ctx.budget = self.clock.remaining()?;
                    metadata = engine
                        .services
                        .deps
                        .canonical
                        .read_search_candidate_metadata(
                            &check_ctx,
                            self.cut.projected_seq,
                            projected,
                        )
                        .await?;
                }
            }
            for candidate in visible {
                if self.preflight {
                    let id = note(&candidate);
                    let allowed = if let Some(allowed) = self.checked.get(id) {
                        *allowed
                    } else {
                        let card = match self.overlay.get(id) {
                            Some(Some(row)) => ClassEgressFence::search_preflight(
                                row.document.metadata(),
                                self.context.auth(),
                            )
                            .ok(),
                            _ => metadata.remove(id),
                        };
                        let allowed = match card {
                            Some(card) => match self.recipient {
                                Some(recipient) => recipient.admit(card.provenance()).await?,
                                None => true,
                            },
                            None => false,
                        };
                        if remember {
                            self.checked.insert(id.clone(), allowed);
                        }
                        allowed
                    };
                    if !allowed {
                        continue;
                    }
                } else if remember {
                    self.checked.insert(note(&candidate).clone(), true);
                }
                selected.push(candidate);
                if selected.len() == limit {
                    return Ok(selected);
                }
            }
        }
    }

    /// Prefetches live projection visibility and canonical candidate metadata for a
    /// batch of graph notes without invoking `recipient.admit`, allowing recipient-
    /// filtered graph walks to amortize SQL/projection round-trips in O(log fanout)
    /// while still calling `recipient.admit` strictly on the minimal notes needed.
    ///
    /// Every requested `id` is guaranteed to receive an entry in `prefetched`:
    /// - previously denied notes (`self.checked[id] == false`) become `Denied`
    ///   with zero I/O;
    /// - previously admitted notes (`self.checked[id] == true`) still re-verify
    ///   live projection visibility without re-fetching metadata or calling
    ///   `recipient.admit` again;
    /// - unchecked notes fetch live visibility + candidate metadata (`Metadata`).
    pub(super) async fn prefetch_graph_candidates(
        &mut self,
        engine: &SearchEngine,
        ids: &[NoteId],
        prefetched: &mut HashMap<NoteId, PrefetchedCandidate>,
    ) -> Result<(), PortError> {
        let mut to_check = Vec::new();
        for id in ids {
            if prefetched.contains_key(id) {
                continue;
            }
            if self.checked.get(id) == Some(&false)
                || self.overlay.get(id).is_some_and(Option::is_none)
            {
                prefetched.insert(id.clone(), PrefetchedCandidate::Denied);
                continue;
            }
            to_check.push(id.clone());
        }
        for chunk in to_check.chunks(200) {
            let mut check_ctx = self.context.clone();
            check_ctx.budget = self.clock.remaining()?;
            let flags = engine
                .live_flags(&check_ctx, self.cut, chunk, self.placement)
                .await?;
            let mut projected = Vec::new();
            let mut visible = Vec::new();
            for (id, is_live) in chunk.iter().zip(flags) {
                if !is_live {
                    self.lost_admission |= self.checked.insert(id.clone(), false) == Some(true);
                    prefetched.insert(id.clone(), PrefetchedCandidate::Denied);
                    continue;
                }
                if !self.preflight || self.checked.get(id) == Some(&true) {
                    prefetched.insert(id.clone(), PrefetchedCandidate::CachedAdmitted);
                    continue;
                }
                if !self.overlay.contains_key(id) {
                    projected.push(id.clone());
                }
                visible.push(id.clone());
            }
            let mut metadata = if !projected.is_empty() {
                check_ctx.budget = self.clock.remaining()?;
                engine
                    .services
                    .deps
                    .canonical
                    .read_search_candidate_metadata(&check_ctx, self.cut.projected_seq, projected)
                    .await?
            } else {
                BTreeMap::new()
            };
            for id in visible {
                let card = match self.overlay.get(&id) {
                    Some(Some(row)) => ClassEgressFence::search_preflight(
                        row.document.metadata(),
                        self.context.auth(),
                    )
                    .ok(),
                    _ => metadata.remove(&id),
                };
                prefetched.insert(
                    id,
                    match card {
                        Some(card) => PrefetchedCandidate::Metadata(Box::new(card)),
                        None => PrefetchedCandidate::Denied,
                    },
                );
            }
        }
        Ok(())
    }

    pub(super) async fn admit_prefetched_note(
        &mut self,
        id: &NoteId,
        prefetched: &mut HashMap<NoteId, PrefetchedCandidate>,
    ) -> Result<bool, PortError> {
        let allowed = match prefetched.remove(id) {
            Some(PrefetchedCandidate::CachedAdmitted) => true,
            Some(PrefetchedCandidate::Metadata(card)) => match self.recipient {
                Some(recipient) => recipient.admit(card.provenance()).await?,
                None => true,
            },
            Some(PrefetchedCandidate::Denied) | None => false,
        };
        self.checked.insert(id.clone(), allowed);
        Ok(allowed)
    }
}

pub(super) enum PrefetchedCandidate {
    Denied,
    CachedAdmitted,
    Metadata(Box<notarium_core::classes::SearchMetadata>),
}

pub(super) struct Hydration<'a> {
    pub admission: NoteAdmission<'a>,
    pub can_retry: bool,
    pub text: &'a str,
    pub selected: Vec<Candidate>,
    pub embedder: Option<Arc<Embedder>>,
    pub top_k: usize,
    pub recall_max_notes: usize,
    pub delivery: QueryDelivery<'a>,
}

pub(super) struct HydratedHit {
    pub hit: SearchHit,
    pub excerpt_truncated: bool,
}

impl SearchEngine {
    pub(super) async fn live_flags(
        &self,
        ctx: &SpaceContext,
        cut: &SnapshotCut,
        ids: &[NoteId],
        placement: notarium_core::ports::NotePlacementFilter<'_>,
    ) -> Result<Vec<bool>, PortError> {
        let flags = self
            .services
            .deps
            .structural
            .filter_live_visible(ctx, ids, placement)
            .await;
        match flags {
            Ok(flags) if flags.len() != ids.len() => Err(internal("projection_live_batch")),
            Ok(flags) => {
                self.ensure_cut_not_purged(cut)?;
                Ok(flags)
            }
            Err(PortError::Domain(error)) if super::is_not_ready(&error) => {
                self.ensure_cut_not_erased(cut)?;
                Err(error.into())
            }
            Err(error) => Err(error),
        }
    }

    pub(super) async fn hydrate_notes(
        &self,
        task: Hydration<'_>,
    ) -> Result<(Vec<HydratedHit>, bool, Option<OverflowNote>), PortError> {
        let Hydration {
            admission,
            can_retry,
            text,
            mut selected,
            embedder,
            top_k,
            recall_max_notes,
            delivery,
        } = task;
        // Truncation is decided only after `finish_hits` validates surviving
        // hits and any `note_overflow` witness against live state.
        let mut early_overflow = None;
        let recheck = admission.recipient;
        selected.truncate(top_k);
        let NoteAdmission {
            context,
            clock,
            cut,
            overlay,
            lost_admission,
            ..
        } = admission;
        let structural = &self.services.deps.structural;
        if selected.is_empty() {
            return Ok((Vec::new(), lost_admission, None));
        }

        let projected: Vec<_> = selected
            .iter()
            .filter(|candidate| !overlay.contains_key(&candidate.note))
            .map(|candidate| candidate.note.clone())
            .collect();
        let mut ctx = context.clone();
        let hydrate_auth = ctx.auth().clone();
        let mut cards: BTreeMap<NoteId, NoteCard> = BTreeMap::new();
        for projected in projected.chunks(usize::from(notarium_core::ports::PageLimit::MAX)) {
            ctx.budget = clock.remaining()?;
            let hydrated = structural
                .hydrate(ctx.clone(), cut.clone(), projected.to_vec())
                .await;
            if let Err(PortError::Domain(DomainError::ValidationFailed { diagnostic })) = &hydrated
                && matches!(
                    diagnostic.reason,
                    ValidationReason::CursorStale | ValidationReason::NotReady
                )
            {
                // A purge can retire the live lookup before the projector rebinds it.
                // Only a stale hydration on a still valid cut can retry selection.
                self.ensure_cut_not_erased(cut)?;
                if can_retry && diagnostic.reason == ValidationReason::CursorStale {
                    return Ok((Vec::new(), true, None));
                }
            }
            let hydrated = hydrated?;
            if hydrated.len() != projected.len() {
                return Err(internal("projection_search_batch"));
            }
            for (id, card) in projected.iter().cloned().zip(hydrated) {
                let Some(card) = card else { continue };
                if card.document.provenance().reference().note_id != id
                    || card.document.provenance().reference().space_id != cut.scope.space_id
                {
                    return Err(internal("projection_search_identity"));
                }
                cards.insert(id, card);
            }
        }
        for candidate in &selected {
            let Some(Some(row)) = overlay.get(&candidate.note) else {
                continue;
            };
            let Ok(document) =
                ClassEgressFence::search_metadata(row.document.metadata(), &hydrate_auth)
            else {
                continue;
            };
            cards.insert(
                candidate.note.clone(),
                NoteCard {
                    document,
                    title: row.title.clone(),
                    path: row.path.clone(),
                    preview: row.preview.clone(),
                },
            );
        }
        let mut lost = lost_admission || selected.len() != cards.len();
        let mut ordered = Vec::with_capacity(selected.len());
        for candidate in selected {
            let Some(card) = cards.remove(&candidate.note) else {
                continue;
            };
            ordered.push((candidate, card));
        }
        if ordered.is_empty() {
            return Ok((Vec::new(), lost, None));
        }

        // Hydrate projected notes in bounded batches (backed by bounded
        // concurrent blob reads in canonical storage) and immediately extract
        // compact excerpts before dropping each full document body. When recall
        // pass-1 packing is already saturated, stop before hydrating further
        // batches.
        const MAX_HYDRATED_BATCH_BYTES: u64 = 16 * 1024 * 1024;
        const MAX_HYDRATED_EXCERPT_BYTES: usize = 16 * 1024 * 1024;
        let mut hits = Vec::new();
        let mut relevance = Some(ChunkRelevance::new(text));
        let mut hydrated_bytes = 0usize;
        let maximum = if delivery.recall.is_some() {
            usize::MAX
        } else {
            3
        };
        let mut recall_budget = delivery.recall.map(|recall| {
            let cap = recall.max_per_source.map_or(recall.tokens, u32::from);
            (recall.tokens, cap, 0usize)
        });
        let mut ordered = std::collections::VecDeque::from(ordered);
        let mut batch_limit = HYDRATE_BATCH;
        'batches: while !ordered.is_empty() && hits.len() < top_k {
            let window_len = batch_limit.min(ordered.len()).min(top_k - hits.len());
            let mut projected_positions = Vec::new();
            let mut projected_ids = Vec::new();
            let mut projected_targets = Vec::new();
            for (pos, (candidate, card)) in ordered.iter().take(window_len).enumerate() {
                if !overlay.contains_key(&candidate.note) {
                    projected_positions.push(pos);
                    projected_ids.push(candidate.note.clone());
                    projected_targets.push(SearchDocumentTarget {
                        note_id: candidate.note.clone(),
                        revision: card.document.provenance().revision().clone(),
                        projected_at: Some(cut.projected_seq),
                    });
                }
            }
            let mut docs: HashMap<NoteId, Arc<ClassifiedDocument>> = HashMap::new();
            let batch_len = if !projected_targets.is_empty() {
                ctx.budget = clock.remaining()?;
                let documents = self
                    .services
                    .deps
                    .carriers
                    .read_authorized_documents_for_search_bounded(
                        ctx.clone(),
                        projected_targets,
                        MAX_HYDRATED_BATCH_BYTES,
                    )
                    .await;
                if matches!(documents, Err(PortError::DeadlineExceeded(_)))
                    && projected_ids.len() > 1
                {
                    batch_limit = 1;
                    continue;
                }
                let documents = documents?;
                if documents.is_empty() || documents.len() > projected_ids.len() {
                    return Err(internal("canonical_search_batch"));
                }
                let processed = documents.len();
                for (note_id, document) in projected_ids.into_iter().zip(documents) {
                    if let Some(document) = document {
                        docs.insert(note_id, document);
                    }
                }
                if processed == projected_positions.len() {
                    window_len
                } else {
                    projected_positions[processed]
                }
            } else {
                window_len
            };
            for (candidate, _) in ordered.iter().take(batch_len) {
                if let Some(Some(row)) = overlay.get(&candidate.note) {
                    docs.insert(candidate.note.clone(), Arc::new(row.document.clone()));
                }
            }
            lost |= docs.len() != batch_len;
            // Preflight already admitted the selected placement, but a move or
            // edit can attach a second boundary during hydration. Recheck
            // recipient admission BEFORE excerpt extraction so rejected notes
            // neither consume `hydrated_bytes` nor trigger byte-budget truncation.
            if let Some(recipient) = recheck {
                let mut rejected = Vec::new();
                for (candidate, card) in ordered.iter_mut().take(batch_len) {
                    let Some(doc) = docs.get(&candidate.note) else {
                        continue;
                    };
                    if doc.reference().note_id != candidate.note
                        || doc.reference().space_id != cut.scope.space_id
                        || doc.revision() != card.document.provenance().revision()
                        || doc.digest() != card.document.provenance().digest()
                    {
                        continue;
                    }
                    let meta = doc.metadata();
                    if !card.document.provenance().covers_revision(&meta) {
                        let Ok(updated) = ClassEgressFence::search_preflight(meta, &hydrate_auth)
                        else {
                            rejected.push(candidate.note.clone());
                            continue;
                        };
                        card.document = updated;
                    }
                    if card.document.provenance().has_multiple_placements()
                        && !recipient.admit(card.document.provenance()).await?
                    {
                        rejected.push(candidate.note.clone());
                    }
                }
                for id in rejected {
                    docs.remove(&id);
                    lost = true;
                }
            }
            let batch_items: Vec<_> = ordered.drain(..batch_len).collect();
            let batch_relevance = relevance
                .take()
                .ok_or_else(|| internal("search_hydrate_worker"))?;
            let batch_embedder = embedder.clone();
            let batch_auth = hydrate_auth.clone();
            let batch_space = cut.scope.space_id.clone();
            let prior_hits_empty = hits.is_empty();
            let start_bytes = hydrated_bytes;
            let extracted = blocking_search(clock, "search_hydrate_worker", move |budget| {
                extract_hydrated_batch(
                    batch_items,
                    docs,
                    batch_embedder.as_deref(),
                    batch_relevance,
                    &batch_auth,
                    &batch_space,
                    maximum,
                    start_bytes,
                    MAX_HYDRATED_EXCERPT_BYTES,
                    prior_hits_empty,
                    budget,
                )
            })
            .await?;
            let Some(extracted) = extracted else {
                clock.remaining()?;
                return Err(internal("search_hydrate_worker"));
            };
            let (
                batch_hits,
                returned_relevance,
                next_hydrated_bytes,
                batch_overflow_note,
                batch_lost,
            ) = extracted?;
            relevance = Some(returned_relevance);
            hydrated_bytes = next_hydrated_bytes;
            lost |= batch_lost;
            let max_note = delivery
                .recipient
                .and_then(notarium_core::ports::SearchRecipient::max_note_tokens);
            let mut hit_excerpt_truncated = false;
            for (card, score, chunks, excerpt_truncated) in batch_hits {
                hit_excerpt_truncated |= excerpt_truncated;
                if let Some((remaining, cap, admitted)) = recall_budget.as_mut()
                    && *admitted < recall_max_notes
                {
                    let note_id = &card.document.provenance().reference().note_id;
                    if chunks.is_empty() {
                        let frame = delivery
                            .recipient
                            .map_or(0, |r| r.title_only_framing_tokens(note_id));
                        if frame <= *remaining && max_note.is_none_or(|limit| frame <= limit) {
                            *remaining -= frame;
                            *admitted += 1;
                        }
                    } else {
                        let frame = delivery
                            .recipient
                            .map_or(0, |r| r.framing_tokens(note_id, true));
                        for part in &chunks {
                            let cost = part.part().tokens();
                            if let Some(charge) = cost.checked_add(frame)
                                && cost <= *cap
                                && charge <= *remaining
                                && max_note.is_none_or(|limit| charge <= limit)
                            {
                                *remaining -= charge;
                                *admitted += 1;
                                break;
                            }
                        }
                    }
                }
                hits.push(HydratedHit {
                    hit: SearchHit {
                        card,
                        score,
                        chunks,
                    },
                    excerpt_truncated,
                });
            }
            if let Some(overflow_id) = batch_overflow_note {
                // Route the dropped whole note through `finish_hits` as a live
                // overflow witness instead of asserting truncation directly.
                early_overflow = Some(OverflowNote {
                    cut: cut.projected_seq,
                    overlay: overlay
                        .get(&overflow_id)
                        .and_then(Option::as_ref)
                        .map(|row| row.document.revision().clone()),
                    note: overflow_id,
                });
                break 'batches;
            }
            if hit_excerpt_truncated {
                break 'batches;
            }
            if !ordered.is_empty()
                && let Some((remaining, _, admitted)) = recall_budget
            {
                let effective_remaining = max_note.map_or(remaining, |limit| remaining.min(limit));
                if admitted >= recall_max_notes
                    || delivery.recipient.is_some_and(|recipient| {
                        ordered.iter().all(|(c, _)| {
                            recipient.title_only_framing_tokens(&c.note) > effective_remaining
                                && recipient.framing_tokens(&c.note, true) > effective_remaining
                        })
                    })
                {
                    // Route the next unhydrated candidate through `finish_hits`
                    // as a live overflow witness instead of asserting truncation
                    // without checking whether it is still live and admitted.
                    if let Some((extra, _)) = ordered.front() {
                        early_overflow = Some(OverflowNote {
                            note: extra.note.clone(),
                            cut: cut.projected_seq,
                            overlay: overlay
                                .get(&extra.note)
                                .and_then(Option::as_ref)
                                .map(|row| row.document.revision().clone()),
                        });
                    }
                    break 'batches;
                }
            }
        }
        Ok((hits, lost, early_overflow))
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) async fn finish_hits(
        &self,
        ctx: &SpaceContext,
        clock: &Clock,
        hits: Vec<HydratedHit>,
        top_k: usize,
        delivery: QueryDelivery<'_>,
        classes: &std::collections::BTreeSet<notarium_core::classes::DocClass>,
        note_overflow: Option<OverflowNote>,
        chats: &mut Vec<ChatSearchHit>,
        chat_overflow_witness: Option<(ChatThreadId, ThreadEntrySeq)>,
        placement: notarium_core::ports::NotePlacementFilter<'_>,
        cut: &SnapshotCut,
    ) -> Result<(Vec<SearchHit>, bool, DeliveryLoss), PortError> {
        if hits.is_empty()
            && note_overflow.is_none()
            && chats.is_empty()
            && chat_overflow_witness.is_none()
        {
            return Ok((Vec::new(), false, DeliveryLoss::default()));
        }
        let ids: Vec<_> = hits
            .iter()
            .map(|item| {
                item.hit
                    .card
                    .document
                    .provenance()
                    .reference()
                    .note_id
                    .clone()
            })
            .chain(note_overflow.as_ref().map(|extra| extra.note.clone()))
            .collect();
        let mut keys: Vec<_> = chats
            .iter()
            .map(|chat| (chat.thread.clone(), chat.entry))
            .collect();
        if let Some(witness) = &chat_overflow_witness
            && !keys.contains(witness)
        {
            keys.push(witness.clone());
        }
        let mut check_ctx = ctx.clone();
        let canonical = &self.services.deps.canonical;
        let initial_head = cut.canonical_seq;
        let mut visibility_head = initial_head;
        let (flags, chat_admission) = loop {
            check_ctx.budget = clock.remaining()?;
            let mut flags = if ids.is_empty() {
                Vec::new()
            } else {
                self.live_flags(&check_ctx, cut, &ids, placement).await?
            };
            if visibility_head != initial_head {
                // The extra match has no hydrated card. Recheck the revision
                // selected at the same indexed cut or exact receipt against
                // classes, egress preflight, and any filtering recipient.
                if let Some(extra) = &note_overflow
                    && flags[hits.len()]
                {
                    check_ctx.budget = clock.remaining()?;
                    let staged = check_ctx.with_staged_taint();
                    let extra_card = if let Some(revision) = &extra.overlay {
                        let query = GetNote {
                            note: extra.note.clone(),
                            revision: Some(revision.clone()),
                            causal: CausalBasis::Await(Default::default()),
                        };
                        let mut rows = canonical
                            .get_note_metadata_batch(staged, vec![query])
                            .await?;
                        if rows.len() != 1 {
                            return Err(internal("canonical_metadata_batch"));
                        }
                        rows.pop().flatten().and_then(|meta| {
                            ClassEgressFence::search_preflight(meta, ctx.auth()).ok()
                        })
                    } else {
                        canonical
                            .read_search_candidate_metadata(
                                &staged,
                                extra.cut,
                                vec![extra.note.clone()],
                            )
                            .await?
                            .remove(&extra.note)
                    };
                    flags[hits.len()] = match extra_card {
                        Some(card)
                            if classes.contains(&card.provenance().class())
                                && classes.contains(&card.provenance().current_class()) =>
                        {
                            match delivery.recipient.filter(|r| r.filters_notes()) {
                                Some(recipient) => recipient.admit(card.provenance()).await?,
                                None => true,
                            }
                        }
                        _ => false,
                    };
                }
                // A former head can become historical after its carrier was
                // read. Recheck exact metadata without tainting rejected hits.
                let mut fresh = Vec::with_capacity(hits.len());
                let mut batch_limit = HYDRATE_BATCH;
                while fresh.len() < hits.len() {
                    let batch = &hits[fresh.len()..(fresh.len() + batch_limit).min(hits.len())];
                    check_ctx.budget = clock.remaining()?;
                    let requests = batch
                        .iter()
                        .map(|item| {
                            let source = item.hit.card.document.provenance();
                            GetNote {
                                note: source.reference().note_id.clone(),
                                revision: Some(source.revision().clone()),
                                causal: CausalBasis::Await(Default::default()),
                            }
                        })
                        .collect();
                    match canonical
                        .get_note_metadata_batch(check_ctx.with_staged_taint(), requests)
                        .await
                    {
                        Err(PortError::DeadlineExceeded(_)) if batch.len() > 1 => batch_limit = 1,
                        Ok(rows) if rows.len() == batch.len() => fresh.extend(rows),
                        Ok(_) => return Err(internal("canonical_metadata_batch")),
                        Err(err) => return Err(err),
                    }
                }
                for ((allowed, item), revision) in flags.iter_mut().zip(&hits).zip(fresh) {
                    *allowed &= revision.is_some_and(|meta| {
                        item.hit.card.document.provenance().covers_revision(&meta)
                            && item
                                .hit
                                .chunks
                                .iter()
                                .all(|part| part.provenance().covers_revision(&meta))
                            && ClassEgressFence::search_preflight(meta, ctx.auth()).is_ok()
                    });
                }
            }
            check_ctx.budget = clock.remaining()?;
            let admission = canonical
                .admit_search_delivery(
                    &self.services.authority,
                    &check_ctx,
                    &keys,
                    placement.folder,
                )
                .await?;
            // A port may read each note separately. An unchanged canonical head
            // proves all flags and chat admissions refer to the same live state.
            if ids.is_empty() || visibility_head == admission.head {
                break (flags, admission);
            }
            visibility_head = admission.head;
        };
        // Losing any selected hit or the overflow witness triggers one retry
        // from the pinned ranking inputs under the caller's original deadline.
        let notes_lost =
            flags[..hits.len()].contains(&false) || flags.get(hits.len()) == Some(&false);
        let lost = DeliveryLoss {
            notes: notes_lost,
            chats: keys
                .iter()
                .any(|key| !chat_admission.entries.contains_key(key)),
            head_advanced: visibility_head != initial_head,
        };
        let note_overflow_truncated = flags.get(hits.len()) == Some(&true);
        let mut excerpt_truncated_ids = HashSet::new();
        let mut visible: Vec<_> = hits
            .into_iter()
            .zip(flags)
            .filter_map(|(item, ok)| {
                if !ok {
                    return None;
                }
                if item.excerpt_truncated {
                    excerpt_truncated_ids.insert(
                        item.hit
                            .card
                            .document
                            .provenance()
                            .reference()
                            .note_id
                            .clone(),
                    );
                }
                Some(item.hit)
            })
            .collect();
        let packed_truncated = delivery
            .recall
            .is_some_and(|recall| pack(&mut visible, recall, delivery.recipient, top_k));
        // Commit cross-space taint onto the caller's live auth ONLY for
        // hits that survived live visibility and recall packing.
        visible.retain(|hit| {
            ClassEgressFence::search_metadata(hit.card.document.provenance().clone(), ctx.auth())
                .is_ok()
        });
        let surviving_excerpt_truncated = !excerpt_truncated_ids.is_empty()
            && visible.iter().any(|hit| {
                excerpt_truncated_ids.contains(&hit.card.document.provenance().reference().note_id)
            });
        let truncated = packed_truncated || note_overflow_truncated || surviving_excerpt_truncated;
        let mut taint_mask = 0u32;
        chats.retain(|chat| {
            if let Some(&entry_mask) = chat_admission
                .entries
                .get(&(chat.thread.clone(), chat.entry))
            {
                taint_mask |= entry_mask;
                true
            } else {
                false
            }
        });
        let mut witness_truncated = false;
        if let Some(witness) = &chat_overflow_witness
            && let Some(&witness_mask) = chat_admission.entries.get(witness)
        {
            taint_mask |= witness_mask;
            witness_truncated = true;
        }
        if !chats.is_empty() || witness_truncated {
            ctx.auth()
                .mark_chat_read_taint_mask(&chat_admission.space, taint_mask);
        }
        Ok((visible, truncated || witness_truncated, lost))
    }

    #[allow(clippy::type_complexity)]
    pub(super) async fn search_chats(
        &self,
        ctx: &SpaceContext,
        clock: &Clock,
        request: &SearchQuery,
        snapshot: Arc<dyn StructuralSnapshot>,
        state: Arc<Published>,
        eligible: Arc<Eligible>,
    ) -> Result<
        (
            Vec<ChatSearchHit>,
            bool,
            Option<(ChatThreadId, ThreadEntrySeq)>,
            bool,
        ),
        PortError,
    > {
        let limit = usize::from(request.top_k.get());
        let mut page_size = (limit * 2).clamp(16, 200);
        let mut selected = Vec::with_capacity(limit + 1);
        let mut scores = BTreeMap::new();
        let mut cursor = ChatCursor::default();
        let mut context = ctx.clone();
        let mut pages = 0usize;
        let mut page_capped = false;
        let mut prechecked = false;
        loop {
            let state_page = state.clone();
            let eligible_page = eligible.clone();
            let snapshot_page = snapshot.clone();
            let text_page = request.text.clone();
            let (hits, next) = lexical_work_with_retry(clock, &snapshot, move |budget| {
                let mut filter = LexicalFilter::new(
                    snapshot_page.as_ref(),
                    eligible_page.chat_folders.clone(),
                    None,
                    [],
                    true,
                )
                .within(budget);
                match &eligible_page.chat_access {
                    super::EligibleChatAccess::None => return Ok((Vec::new(), None)),
                    super::EligibleChatAccess::SpaceGroupOnly => {}
                    super::EligibleChatAccess::SpaceGroupAndOwner(viewer) => {
                        filter = filter.visible_chats_for(viewer);
                    }
                    super::EligibleChatAccess::KeeperLog { owner, thread } => {
                        filter = filter.visible_keeper_log(owner, thread);
                    }
                }
                state_page.lexical.chat_page(
                    &state_page.searcher,
                    &text_page,
                    &filter,
                    page_size,
                    cursor,
                )
            })
            .await?;
            pages += 1;
            let mut keys = Vec::with_capacity(hits.len());
            let mut page_scores = BTreeMap::new();
            for hit in hits {
                if let HitKey::Chat { thread, entry, .. } = hit.key {
                    let key = (thread, entry);
                    page_scores.insert(key.clone(), f64::from(hit.score));
                    keys.push(key);
                }
            }
            // An isolated page can go directly through the final live fence.
            // Otherwise admit keys without reading content or marking branch taint.
            if pages == 1 && next.is_none() && selected.is_empty() && request.folder.is_none() {
                selected = keys;
                scores = page_scores;
                break;
            }
            context.budget = clock.remaining()?;
            prechecked = true;
            keys = self
                .services
                .deps
                .carriers
                .visible_chat_hit_keys(&context, &keys, request.folder.as_ref())
                .await?;
            for key in keys.into_iter().take(limit + 1 - selected.len()) {
                let score = page_scores
                    .remove(&key)
                    .ok_or_else(|| internal("chat_search_identity"))?;
                scores.insert(key.clone(), score);
                selected.push(key);
            }
            if selected.len() > limit {
                break;
            }
            let Some(next) = next else { break };
            if !cursor.relaxed
                && next.relaxed
                && selected.len() >= limit.min(crate::lexical::MAX_FALLBACK_FLOOR)
            {
                break;
            }
            if pages >= MAX_CHAT_PAGES {
                page_capped = true;
                break;
            }
            cursor = next;
            page_size = 200;
        }
        if selected.is_empty() {
            return Ok((Vec::new(), page_capped, None, false));
        }
        context.budget = clock.remaining()?;
        let prepared = self
            .services
            .deps
            .carriers
            .prepare_search_chat_hits(&self.services.authority, &context, &selected, request.top_k)
            .await?;
        let prechecked_lost = prechecked
            && ((selected.len() > limit && prepared.overflow_witness.is_none())
                || (!prepared.byte_capped && prepared.hits.len() < selected.len().min(limit)));
        let chat_lost = prepared.lost || prechecked_lost;
        let hits = prepared
            .hits
            .into_iter()
            .filter_map(|chat| {
                let score = scores.remove(&(chat.thread.clone(), chat.entry))?;
                Some(ChatSearchHit {
                    thread: chat.thread,
                    entry: chat.entry,
                    kind: chat.kind,
                    project_folder: chat.project_folder,
                    author: chat.author,
                    snippet: chat.text.chars().take(240).collect(),
                    score,
                })
            })
            .collect();
        Ok((hits, page_capped, prepared.overflow_witness, chat_lost))
    }
}

#[allow(clippy::too_many_arguments, clippy::type_complexity)]
fn extract_hydrated_batch(
    batch_items: Vec<(Candidate, NoteCard)>,
    mut docs: HashMap<NoteId, Arc<ClassifiedDocument>>,
    embedder: Option<&Embedder>,
    mut relevance: ChunkRelevance,
    hydrate_auth: &notarium_core::auth::EngineAuthContext,
    space_id: &notarium_core::ids::SpaceId,
    maximum: usize,
    mut hydrated_bytes: usize,
    max_hydrated_excerpt_bytes: usize,
    prior_hits_empty: bool,
    budget: SearchBudget<'_>,
) -> Option<
    Result<
        (
            Vec<(NoteCard, f64, Vec<SearchPart>, bool)>,
            ChunkRelevance,
            usize,
            Option<NoteId>,
            bool,
        ),
        PortError,
    >,
> {
    let fallback = RemoteConservativeTokenizerBudget::lexical_fallback();
    let tokenizer: &dyn TokenizerBudget = embedder.map(Embedder::tokenizer).unwrap_or(&fallback);
    let mut batch_hits = Vec::with_capacity(batch_items.len());
    let mut overflow_note = None;
    let mut batch_lost = false;
    for (candidate, mut card) in batch_items {
        if budget.cancellation.is_cancelled() || std::time::Instant::now() >= budget.deadline {
            return None;
        }
        let Some(document) = docs.remove(&candidate.note) else {
            continue;
        };
        if document.reference().note_id != candidate.note
            || document.reference().space_id != *space_id
            || document.revision() != card.document.provenance().revision()
            || document.digest() != card.document.provenance().digest()
        {
            return Some(Err(internal("canonical_search_identity")));
        }
        let shared_metadata = Arc::new(document.metadata());
        // Hydration can add a write-time boundary if the selected revision
        // ceased to be the head. Deliver the card with the same proof as its excerpts.
        if !card.document.provenance().covers_revision(&shared_metadata) {
            let Ok(metadata) =
                ClassEgressFence::search_preflight((*shared_metadata).clone(), hydrate_auth)
            else {
                batch_lost = true;
                continue;
            };
            card.document = metadata;
        }
        let owned_doc = Arc::try_unwrap(document).unwrap_or_else(|arc| (*arc).clone());
        let Ok(content) = ClassEgressFence::search(owned_doc, hydrate_auth) else {
            batch_lost = true;
            continue;
        };
        let descriptors = match hit_chunks(&candidate, &content, tokenizer, &mut relevance, budget)
        {
            Some(Ok(descriptors)) => descriptors,
            Some(Err(err)) => return Some(Err(err)),
            None => return None,
        };
        let mut chunks = Vec::new();
        let mut hit_bytes = card.title.len().saturating_add(card.path.len());
        let mut budget_hit = false;
        let has_any_hit = !prior_hits_empty || !batch_hits.is_empty();
        for descriptor in descriptors.into_iter().take(maximum) {
            let Some(part) = ContentPart::from_chunk_shared(
                content.provenance(),
                Arc::clone(&shared_metadata),
                descriptor,
            )
            .ok() else {
                continue;
            };
            let Ok(search_part) = ClassEgressFence::search_part(part, hydrate_auth) else {
                continue;
            };
            let next_bytes = hydrated_bytes
                .saturating_add(hit_bytes)
                .saturating_add(search_part.text().len());
            if next_bytes > max_hydrated_excerpt_bytes && (has_any_hit || !chunks.is_empty()) {
                budget_hit = true;
                break;
            }
            hit_bytes = hit_bytes.saturating_add(search_part.text().len());
            chunks.push(search_part);
        }
        drop(content);
        if (budget_hit && chunks.is_empty())
            || (hydrated_bytes.saturating_add(hit_bytes) > max_hydrated_excerpt_bytes
                && has_any_hit)
        {
            overflow_note = Some(candidate.note);
            break;
        }
        hydrated_bytes = hydrated_bytes.saturating_add(hit_bytes);
        batch_hits.push((card, candidate.score, chunks, budget_hit));
        if budget_hit {
            break;
        }
    }
    Some(Ok((
        batch_hits,
        relevance,
        hydrated_bytes,
        overflow_note,
        batch_lost,
    )))
}

fn hit_chunks(
    candidate: &Candidate,
    content: &SearchContent,
    tokenizer: &dyn TokenizerBudget,
    relevance: &mut ChunkRelevance,
    budget: SearchBudget<'_>,
) -> Option<Result<Vec<notarium_core::document::ChunkDescriptor>, PortError>> {
    let profile = tokenizer.profile();
    let mut seen = HashSet::new();
    let descriptors: Vec<_> = candidate
        .chunks
        .iter()
        .filter(|chunk| chunk.source == content.provenance().digest() && seen.insert(chunk.key))
        .filter_map(|chunk| chunk.descriptor(content.text(), profile.clone()).ok())
        .collect();
    if !descriptors.is_empty() {
        return Some(Ok(descriptors));
    }
    let chunks = match chunks_for(content, tokenizer).or_else(|_| {
        chunks_for(
            content,
            &RemoteConservativeTokenizerBudget::lexical_fallback(),
        )
    }) {
        Ok(chunks) => chunks,
        Err(err) => return Some(Err(err.into())),
    };
    if chunks.len() <= 1 || relevance.is_empty() {
        return Some(Ok(chunks));
    }
    let mut ranked = Vec::with_capacity(chunks.len());
    for chunk in chunks {
        if budget.cancellation.is_cancelled() || std::time::Instant::now() >= budget.deadline {
            return None;
        }
        ranked.push((Reverse(relevance.score(&chunk.text)), chunk));
    }
    ranked.sort_by_key(|(score, _)| *score);
    Some(Ok(ranked.into_iter().map(|(_, chunk)| chunk).collect()))
}

fn pack(
    hits: &mut Vec<SearchHit>,
    recall: Recall,
    recipient: Option<&dyn notarium_core::ports::SearchRecipient>,
    max_notes: usize,
) -> bool {
    let mut keep_title_only = vec![false; hits.len()];
    let mut admitted_note = vec![false; hits.len()];
    let mut remaining = recall.tokens;
    let cap = recall.max_per_source.map_or(remaining, u32::from);
    let max_note = recipient.and_then(notarium_core::ports::SearchRecipient::max_note_tokens);
    let mut source_remaining = vec![cap; hits.len()];
    let mut note_spent = vec![0u32; hits.len()];
    let mut selected: Vec<Vec<bool>> = hits
        .iter()
        .map(|hit| vec![false; hit.chunks.len()])
        .collect();
    let framing = |hit: &SearchHit, first| {
        recipient.map_or(0, |recipient| {
            recipient.framing_tokens(&hit.card.document.provenance().reference().note_id, first)
        })
    };
    let title_only_framing = |hit: &SearchHit| {
        recipient.map_or(0, |recipient| {
            recipient.title_only_framing_tokens(&hit.card.document.provenance().reference().note_id)
        })
    };
    let mut truncated = false;
    let mut admitted_notes = 0usize;
    for (((((hit, mask), source), spent), keep_title), is_admitted) in hits
        .iter()
        .zip(&mut selected)
        .zip(&mut source_remaining)
        .zip(&mut note_spent)
        .zip(&mut keep_title_only)
        .zip(&mut admitted_note)
    {
        if admitted_notes >= max_notes {
            truncated = true;
            continue;
        }
        if hit.chunks.is_empty() {
            let frame = title_only_framing(hit);
            if frame <= remaining && max_note.is_none_or(|limit| frame <= limit) {
                remaining -= frame;
                *spent = frame;
                *keep_title = true;
                *is_admitted = true;
                admitted_notes += 1;
            } else {
                truncated = true;
            }
            continue;
        }
        let mut admitted = false;
        for (idx, part) in hit.chunks.iter().enumerate() {
            if choose(
                part,
                framing(hit, true),
                &mut mask[idx],
                &mut remaining,
                source,
                spent,
                max_note,
            ) {
                admitted = true;
                break;
            }
            truncated = true;
        }
        if admitted {
            *is_admitted = true;
            admitted_notes += 1;
        } else {
            truncated = true;
        }
    }
    let mut tail = Vec::new();
    for (note_rank, hit) in hits.iter().enumerate() {
        if !admitted_note[note_rank] {
            continue;
        }
        for (rank, &chosen) in selected[note_rank].iter().enumerate() {
            if chosen {
                continue;
            }
            tail.push((hit.score / (rank + 1) as f64, note_rank, rank));
        }
    }
    tail.sort_by(|left, right| {
        right
            .0
            .total_cmp(&left.0)
            .then_with(|| (left.1, left.2).cmp(&(right.1, right.2)))
    });
    for (_, note, rank) in tail {
        truncated |= !choose(
            &hits[note].chunks[rank],
            framing(&hits[note], source_remaining[note] == cap),
            &mut selected[note][rank],
            &mut remaining,
            &mut source_remaining[note],
            &mut note_spent[note],
            max_note,
        );
    }
    for (hit, mask) in hits.iter_mut().zip(selected) {
        let mut keep = mask.into_iter();
        hit.chunks.retain(|_| keep.next().unwrap_or(false));
    }
    // Preserve title-only notes admitted within the framing budget while
    // dropping notes whose chunks or framing were excluded by the token budget.
    let mut keep_title = keep_title_only.into_iter();
    hits.retain(|hit| keep_title.next().unwrap_or(false) || !hit.chunks.is_empty());
    truncated
}

fn choose(
    chunk: &SearchPart,
    framing: u32,
    selected: &mut bool,
    remaining: &mut u32,
    source: &mut u32,
    note_spent: &mut u32,
    max_note: Option<u32>,
) -> bool {
    let cost = chunk.part().tokens();
    let Some(charge) = cost.checked_add(framing) else {
        return false;
    };
    let Some(next_note_spent) = note_spent.checked_add(charge) else {
        return false;
    };
    if cost > *source
        || charge > *remaining
        || max_note.is_some_and(|limit| next_note_spent > limit)
    {
        return false;
    }
    *remaining -= charge;
    *source -= cost;
    *note_spent = next_note_spent;
    *selected = true;
    true
}

#[cfg(test)]
mod pack_tests {
    use super::*;
    use notarium_core::{
        auth::{
            EngineAuthContext, ResourceFacts, Space, SpaceGrant, SpaceKind, SpaceLifecycle,
            SpaceRole, VerifiedHuman,
        },
        classes::{ClassifiedMetadata, DocClass},
        document::ChunkDescriptor,
        ids::{ContentDigest, GrantId, ModelProfileId, PrincipalId, RevisionId, SpaceId},
        model::{Lifecycle, NoteRef},
        span::ByteSpan,
    };
    use std::collections::BTreeSet;

    fn make_hit(tag: u8, score: f64, token_sizes: &[u32]) -> SearchHit {
        let space_id = SpaceId::from_bytes([1; 16]);
        let note_id = NoteId::from_bytes([tag; 16]);
        let revision = RevisionId::from_bytes([tag; 16]);
        let reference = NoteRef {
            space_id: space_id.clone(),
            note_id: note_id.clone(),
        };
        let facts = ResourceFacts {
            space: Space {
                id: space_id.clone(),
                kind: SpaceKind::Personal,
                lifecycle: SpaceLifecycle::Active,
            },
            class: DocClass::UserDoc,
            project: None,
            ancestor_folders: vec![],
            space_ability: false,
            folder_write_locked: false,
            note: Some(note_id.clone()),
        };
        let content = "alpha beta gamma delta".to_owned();
        let digest = ContentDigest::from_bytes(*blake3::hash(content.as_bytes()).as_bytes());
        let doc = Arc::new(
            ClassifiedDocument::from_canonical(
                reference.clone(),
                revision.clone(),
                facts.clone(),
                Lifecycle::Active,
                content,
                digest,
            )
            .unwrap(),
        );
        let meta = ClassifiedMetadata::from_canonical(
            reference,
            revision,
            facts,
            Lifecycle::Active,
            digest,
        )
        .unwrap();
        let auth = EngineAuthContext::for_human(VerifiedHuman::attest(
            PrincipalId::from_bytes([9; 16]),
            GrantId::from_bytes([9; 16]),
            BTreeMap::from([(
                space_id,
                SpaceGrant {
                    role: SpaceRole::Owner,
                    read_classes: BTreeSet::from([DocClass::UserDoc]),
                    write_classes: BTreeSet::from([DocClass::UserDoc]),
                    project_root: None,
                },
            )]),
            false,
        ));
        let card = NoteCard {
            document: ClassEgressFence::search_metadata(meta, &auth).unwrap(),
            title: format!("Note {tag}"),
            path: format!("note-{tag}"),
            preview: String::new(),
        };
        let model = ModelProfileId::from_bytes([1; 16]);
        let chunks = token_sizes
            .iter()
            .enumerate()
            .map(|(idx, &tokens)| {
                let part = ContentPart::from_chunk(
                    doc.clone(),
                    ChunkDescriptor {
                        source: digest,
                        model: model.clone(),
                        key: ContentDigest::from_bytes([tag.wrapping_add(idx as u8); 32]),
                        tokens,
                        text: "alpha".into(),
                        context: vec![],
                        spans: vec![ByteSpan::new(0, 5).unwrap()],
                    },
                )
                .unwrap();
                ClassEgressFence::search_part(part, &auth).unwrap()
            })
            .collect();
        SearchHit {
            card,
            score,
            chunks,
        }
    }

    #[test]
    fn pack_pass_one_scans_past_oversized_lead_chunk_and_preserves_title_only_hit() {
        let mut hits = vec![
            make_hit(1, 10.0, &[160]),
            make_hit(2, 9.0, &[180, 40]),
            make_hit(3, 8.0, &[]),
        ];
        let truncated = pack(
            &mut hits,
            Recall {
                graph_depth: 1,
                tokens: 210,
                max_per_source: Some(200),
            },
            None,
            usize::MAX,
        );
        assert!(truncated);
        assert_eq!(
            hits.len(),
            3,
            "title-only hit and fallback chunk hit must survive"
        );
        assert_eq!(hits[0].chunks.len(), 1);
        assert_eq!(hits[0].chunks[0].part().tokens(), 160);
        assert_eq!(hits[1].chunks.len(), 1);
        assert_eq!(
            hits[1].chunks[0].part().tokens(),
            40,
            "Pass 1 must admit second chunk when lead chunk exceeds remaining budget"
        );
        assert!(hits[2].chunks.is_empty());
    }

    #[test]
    fn pack_pass_one_enforces_framing_budget_on_title_only_hits() {
        struct FixedFraming(u32);
        impl notarium_core::ports::SearchRecipient for FixedFraming {
            fn admit<'a>(
                &'a self,
                _card: &'a notarium_core::classes::ClassifiedMetadata,
            ) -> notarium_core::ports::PortFuture<'a, bool> {
                Box::pin(async { Ok(true) })
            }
            fn framing_tokens(&self, _note: &NoteId, _first_chunk: bool) -> u32 {
                self.0
            }
        }

        let mut hits = vec![
            make_hit(11, 10.0, &[]),
            make_hit(12, 9.0, &[]),
            make_hit(13, 8.0, &[]),
        ];
        let recipient = FixedFraming(10);
        let truncated = pack(
            &mut hits,
            Recall {
                graph_depth: 1,
                tokens: 25,
                max_per_source: None,
            },
            Some(&recipient),
            usize::MAX,
        );
        assert!(truncated, "3rd title-only hit exceeds framing token budget");
        assert_eq!(
            hits.len(),
            2,
            "only title-only hits fitting framing token budget must survive"
        );

        // Skipping an oversized lead hit must still admit the next eligible hit up to max_notes.
        let mut recall_hits = vec![make_hit(21, 10.0, &[300]), make_hit(22, 9.0, &[80, 70])];
        let recall_trunc = pack(
            &mut recall_hits,
            Recall {
                graph_depth: 1,
                tokens: 200,
                max_per_source: Some(200),
            },
            None,
            1,
        );
        assert!(recall_trunc);
        assert_eq!(recall_hits.len(), 1);
        assert_eq!(
            recall_hits[0]
                .card
                .document
                .provenance()
                .reference()
                .note_id,
            NoteId::from_bytes([22; 16])
        );
        assert_eq!(recall_hits[0].chunks.len(), 2);
    }

    #[test]
    fn pack_respects_max_note_tokens_with_framing_across_multi_space_budget() {
        struct MultiSpaceFraming {
            first: u32,
            tail: u32,
            budget: u32,
        }
        impl notarium_core::ports::SearchRecipient for MultiSpaceFraming {
            fn admit<'a>(
                &'a self,
                _card: &'a notarium_core::classes::ClassifiedMetadata,
            ) -> notarium_core::ports::PortFuture<'a, bool> {
                Box::pin(async { Ok(true) })
            }
            fn framing_tokens(&self, _note: &NoteId, first_chunk: bool) -> u32 {
                if first_chunk { self.first } else { self.tail }
            }
            fn max_note_tokens(&self) -> Option<u32> {
                Some(self.budget)
            }
        }

        // Caller budget is 40 tokens, framing(first) = 32, framing(tail) = 2.
        // Local multi-Space recall opens `tokens = 131_072`, `max_per_source = 40`,
        // `max_notes = 1`.
        // Hit 31 (`[30]`) fits `max_per_source=40` alone but `30 + 32 = 62 > 40` and
        // MUST NOT consume the single `max_notes` slot.
        // Hit 32 (`[35, 6, 5]`) skips `35` (`35 + 32 > 40`), admits `6` (`6 + 32 = 38 <= 40`),
        // and skips secondary `5` (`38 + (5 + 2) = 45 > 40`).
        let mut hits = vec![
            make_hit(31, 10.0, &[30]),
            make_hit(32, 9.0, &[35, 6, 5]),
            make_hit(33, 8.0, &[5]),
        ];
        let recipient = MultiSpaceFraming {
            first: 32,
            tail: 2,
            budget: 40,
        };
        let truncated = pack(
            &mut hits,
            Recall {
                graph_depth: 1,
                tokens: 131_072,
                max_per_source: Some(40),
            },
            Some(&recipient),
            1,
        );
        assert!(truncated);
        assert_eq!(hits.len(), 1);
        assert_eq!(
            hits[0].card.document.provenance().reference().note_id,
            NoteId::from_bytes([32; 16]),
            "oversized hit 31 must not crowd out hit 32 that fits after framing"
        );
        assert_eq!(hits[0].chunks.len(), 1);
        assert_eq!(hits[0].chunks[0].part().tokens(), 6);
    }

    #[test]
    fn extract_hydrated_batch_separates_excerpt_truncation_and_overflow_note() {
        use std::collections::HashMap;
        use std::sync::Arc;
        use std::time::{Duration, Instant};

        let space_id = SpaceId::from_bytes([7; 16]);
        let space = Space {
            id: space_id.clone(),
            kind: SpaceKind::Personal,
            lifecycle: SpaceLifecycle::Active,
        };
        let auth = EngineAuthContext::for_human(VerifiedHuman::attest(
            PrincipalId::from_bytes([9; 16]),
            GrantId::from_bytes([9; 16]),
            BTreeMap::from([(
                space_id.clone(),
                SpaceGrant {
                    role: SpaceRole::Owner,
                    read_classes: BTreeSet::from([DocClass::UserDoc]),
                    write_classes: BTreeSet::from([DocClass::UserDoc]),
                    project_root: None,
                },
            )]),
            false,
        ));
        let make_pair = |tag: u8, body: &str| {
            let note_id = NoteId::from_bytes([tag; 16]);
            let rev = RevisionId::from_bytes([tag; 16]);
            let digest = ContentDigest::from_bytes(*blake3::hash(body.as_bytes()).as_bytes());
            let doc = ClassifiedDocument::from_canonical(
                NoteRef {
                    space_id: space_id.clone(),
                    note_id: note_id.clone(),
                },
                rev,
                ResourceFacts {
                    space: space.clone(),
                    class: DocClass::UserDoc,
                    project: None,
                    ancestor_folders: vec![],
                    space_ability: false,
                    folder_write_locked: false,
                    note: Some(note_id.clone()),
                },
                Lifecycle::Active,
                body.to_owned(),
                digest,
            )
            .unwrap();
            let card = NoteCard {
                document: ClassEgressFence::search_metadata(doc.metadata(), &auth).unwrap(),
                title: format!("T{tag}"),
                path: format!("p{tag}"),
                preview: String::new(),
            };
            let cand = Candidate::for_test(note_id.clone(), 10.0 - tag as f64);
            (cand, card, note_id, Arc::new(doc))
        };
        let cancel = notarium_core::ports::Cancellation::default();
        let budget = SearchBudget {
            cancellation: &cancel,
            deadline: Instant::now() + Duration::from_secs(10),
        };

        // Case 1: first hit fits completely; second hit overflows whole-note budget -> `overflow_note`.
        let (c1, card1, id1, d1) = make_pair(1, "alpha one");
        let (c2, card2, id2, d2) = make_pair(2, "alpha two extra bytes");
        let tight = ("T1".len() + "p1".len() + "alpha one".len()) + 2;
        let (hits, _, used, overflow, lost) = extract_hydrated_batch(
            vec![(c1, card1)],
            HashMap::from([(id1, d1)]),
            None,
            ChunkRelevance::new("alpha"),
            &auth,
            &space_id,
            2,
            0,
            tight,
            true,
            budget,
        )
        .unwrap()
        .unwrap();
        assert!(!lost);
        assert!(overflow.is_none());
        assert_eq!(hits.len(), 1);
        assert!(!hits[0].3);

        let (hits2, _, _, overflow2, lost2) = extract_hydrated_batch(
            vec![(c2, card2)],
            HashMap::from([(id2.clone(), d2)]),
            None,
            ChunkRelevance::new("alpha"),
            &auth,
            &space_id,
            2,
            used,
            tight,
            false,
            budget,
        )
        .unwrap()
        .unwrap();
        assert!(!lost2);
        assert!(hits2.is_empty());
        assert_eq!(overflow2, Some(id2));

        // Case 2: single multi-chunk hit whose second chunk exceeds `max_hydrated_excerpt_bytes`
        // keeps chunk 1 and marks `excerpt_truncated = true` (no `overflow_note`).
        let long_body = format!(
            "# Section A\n\n{}\n\n# Section B\n\n{}\n",
            "alpha ".repeat(120),
            "alpha ".repeat(120)
        );
        let (c3, card3, id3, d3) = make_pair(3, &long_body);
        let (hits3, _, _, overflow3, lost3) = extract_hydrated_batch(
            vec![(c3, card3)],
            HashMap::from([(id3, d3)]),
            None,
            ChunkRelevance::new("alpha"),
            &auth,
            &space_id,
            4,
            0,
            800,
            true,
            budget,
        )
        .unwrap()
        .unwrap();
        assert!(!lost3);
        assert!(overflow3.is_none());
        assert_eq!(hits3.len(), 1);
        assert!(
            hits3[0].3,
            "second chunk overflowing byte budget must set excerpt_truncated"
        );
        assert_eq!(hits3[0].2.len(), 1);
    }
}
