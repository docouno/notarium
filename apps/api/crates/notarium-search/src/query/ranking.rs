use super::{Eligible, hydrate::NoteAdmission, retry_snapshot};
use crate::{
    engine::{Clock, SearchEngine, internal},
    lexical::{HitKey, LexicalHit},
    vector::{ChunkMetadata, VectorHit},
};
use notarium_core::{
    DomainError, DomainResult,
    error::PortError,
    ids::NoteId,
    model::DenseNodeId,
    ports::{PageLimit, RecallQuery, StructuralSnapshot},
    query::Predicate,
};
use std::{
    cmp::Ordering,
    collections::{BTreeMap, HashMap, HashSet},
};

const GRAPH_SEEDS: usize = 16;
const GRAPH_FANOUT: u16 = 64;
// All hops share the same maximum work as two fully populated hops.
const MAX_GRAPH_PAGES: usize = GRAPH_SEEDS * (1 + GRAPH_FANOUT as usize);
const MAX_UNFILTERED_GRAPH_NOTES: usize = MAX_GRAPH_PAGES * 4;
const UNFILTERED_LIVE_BATCH: usize = 256;
const HOP_WEIGHTS: [f64; RecallQuery::MAX_GRAPH_DEPTH as usize] = [0.25, 0.10, 0.04];

#[doc(hidden)]
pub struct Candidate {
    pub note: NoteId,
    pub score: f64,
    pub chunks: Vec<ChunkMetadata>,
    best_rank: usize,
}

impl Candidate {
    fn new(note: NoteId) -> Self {
        Self {
            note,
            score: 0.0,
            chunks: Vec::new(),
            best_rank: usize::MAX,
        }
    }

    #[cfg(test)]
    pub(crate) fn for_test(note: NoteId, score: f64) -> Self {
        Self {
            note,
            score,
            chunks: Vec::new(),
            best_rank: 0,
        }
    }

    fn branch(&mut self, rank: usize) {
        self.score += 1.0 / (60.0 + rank as f64);
        self.best_rank = self.best_rank.min(rank);
    }
}

// Each collector was asked for limit + 1. Vector results contain both the
// leading chunks and a representative per distinct note; only another note
// witnesses an unfinished note window.
pub(crate) fn trim_vector_window(vectors: &mut Vec<VectorHit>, limit: usize) -> bool {
    if vectors.len() <= limit {
        return false;
    }
    let mut notes = HashSet::new();
    let mut rank = 0;
    vectors.retain(|hit| {
        rank += 1;
        let first = notes.insert(hit.metadata.note.clone());
        rank <= limit || (first && notes.len() <= limit)
    });
    notes.len() > limit
}

#[doc(hidden)]
pub fn fuse(
    lexical: Vec<LexicalHit>,
    vectors: Vec<crate::vector::VectorHit>,
    browse: bool,
) -> Vec<Candidate> {
    let mut rows = BTreeMap::new();
    for (index, hit) in lexical.into_iter().enumerate() {
        if let HitKey::Note(note) = hit.key {
            let row = rows
                .entry(note.clone())
                .or_insert_with(|| Candidate::new(note));
            if browse {
                row.score = 1.0;
            } else {
                row.branch(index + 1);
            }
        }
    }
    let mut distinct = 0;
    for hit in vectors {
        let note = &hit.metadata.note;
        let row = rows
            .entry(note.clone())
            .or_insert_with(|| Candidate::new(note.clone()));
        if row.chunks.is_empty() {
            distinct += 1;
            row.branch(distinct);
        }
        row.chunks.push(hit.metadata);
    }
    let mut ranked: Vec<_> = rows.into_values().collect();
    ranked.sort_by(order);
    ranked
}

fn order(left: &Candidate, right: &Candidate) -> Ordering {
    right
        .score
        .total_cmp(&left.score)
        .then_with(|| left.best_rank.cmp(&right.best_rank))
        .then_with(|| left.note.cmp(&right.note))
}

pub(super) struct GraphBudget {
    depth: u8,
    pages_left: usize,
    new_notes_left: usize,
}

impl GraphBudget {
    pub(super) fn new(filtered: bool, depth: u8) -> Self {
        Self {
            depth,
            pages_left: MAX_GRAPH_PAGES,
            new_notes_left: if filtered {
                MAX_GRAPH_PAGES
            } else {
                MAX_UNFILTERED_GRAPH_NOTES
            },
        }
    }
}

pub(super) async fn expand(
    candidates: &mut Vec<Candidate>,
    snapshot: &dyn StructuralSnapshot,
    engine: &SearchEngine,
    admission: &mut NoteAdmission<'_>,
    eligible: &Eligible,
    predicate: &Predicate,
    budget: &mut GraphBudget,
) -> Result<bool, PortError> {
    let clock = admission.clock;
    let generation = snapshot.cut().generation;
    let filtered = admission.scoped();
    let seed_window = if filtered {
        candidates.len()
    } else {
        candidates.len().min(GRAPH_SEEDS)
    };
    let mut live_cache = HashMap::<NoteId, bool>::new();
    struct SeedState {
        score: f64,
        seen: HashSet<u32>,
        frontier: Vec<DenseNodeId>,
    }
    let mut states = Vec::new();
    // The fused note window is already bounded. Missing projection nodes and
    // recipient rejections do not consume one of the 16 provider graph seeds.
    let mut seed_notes_left = seed_window;
    for batch in candidates[..seed_window].chunks(GRAPH_SEEDS) {
        let mut entries = Vec::new();
        for seed in batch {
            let node = retry_snapshot(snapshot, clock, || match snapshot.lookup(&seed.note) {
                Ok(node) => Ok(node),
                Err(DomainError::ResourceNotFound) => Ok(None),
                Err(error) => Err(error),
            })
            .await?;
            if let Some(node) = node {
                entries.push((seed, node));
            }
        }
        resolve_graph_notes(
            engine,
            admission,
            &mut live_cache,
            entries.iter().map(|(seed, _)| &seed.note),
            &mut seed_notes_left,
        )
        .await?;
        for (seed, node) in entries {
            if live_cache.get(&seed.note) == Some(&true) {
                states.push(SeedState {
                    score: seed.score,
                    seen: HashSet::from([node.index(generation)?]),
                    frontier: vec![node],
                });
                if states.len() == GRAPH_SEEDS {
                    break;
                }
            }
        }
        if states.len() == GRAPH_SEEDS {
            break;
        }
    }
    if states.is_empty() {
        return Ok(false);
    }

    let mut boosts = BTreeMap::<NoteId, f64>::new();
    let mut truncated = false;
    for weight in HOP_WEIGHTS.into_iter().take(usize::from(budget.depth)) {
        let mut layer_edges: Vec<(DenseNodeId, NoteId)> = Vec::new();
        let mut visits = Vec::new();
        'frontier: for (seed_idx, state) in states.iter_mut().enumerate() {
            let frontier = std::mem::take(&mut state.frontier);
            for via in frontier {
                if budget.pages_left == 0 {
                    truncated = true;
                    break 'frontier;
                }
                budget.pages_left -= 1;
                let nbrs = match neighbors(snapshot, via, clock, filtered).await {
                    Ok(neighbors) => neighbors,
                    Err(PortError::Domain(DomainError::ResourceNotFound)) => continue,
                    Err(error) => return Err(error),
                };
                let degree = nbrs.len();
                let start = layer_edges.len();
                let mut seen_neighbors = 0usize;
                for neighbor in nbrs {
                    let index = neighbor.index(generation)?;
                    if filtered {
                        if state.seen.contains(&index) {
                            // Every node in `state.seen` was already admitted on this
                            // snapshot cut, so counting it preserves visible degree
                            // without leaking denied neighbors or consuming fanout.
                            seen_neighbors += 1;
                            continue;
                        }
                    } else if !state.seen.insert(index) {
                        continue;
                    }
                    let Some(note) =
                        retry_snapshot(snapshot, clock, || match snapshot.note_id(neighbor) {
                            Ok(note) => Ok(Some(note)),
                            Err(DomainError::ResourceNotFound) => Ok(None),
                            Err(error) => Err(error),
                        })
                        .await?
                    else {
                        continue;
                    };
                    let eligible = match admission.overlay.get(&note) {
                        Some(None) => false,
                        Some(Some(row)) => eligible.overlay_allowed(predicate, row),
                        None => {
                            retry_snapshot(snapshot, clock, || {
                                match eligible.node_allowed(snapshot, neighbor) {
                                    Ok(allowed) => Ok(allowed),
                                    Err(DomainError::ResourceNotFound) => Ok(false),
                                    Err(error) => Err(error),
                                }
                            })
                            .await?
                        }
                    };
                    if eligible {
                        layer_edges.push((neighbor, note));
                    }
                }
                visits.push((seed_idx, degree, seen_neighbors, start..layer_edges.len()));
            }
        }
        if layer_edges.is_empty() {
            break;
        }
        let (layer_truncated, mut filtered_admitted) = if filtered {
            let (layer_truncated, admitted) = resolve_recipient_visits(
                engine,
                admission,
                &mut live_cache,
                generation,
                states.len(),
                visits
                    .iter()
                    .map(|(seed_idx, _, _, range)| (*seed_idx, &layer_edges[range.clone()])),
                &mut budget.new_notes_left,
            )
            .await?;
            (layer_truncated, Some(admitted.into_iter()))
        } else {
            let layer_truncated = resolve_graph_notes(
                engine,
                admission,
                &mut live_cache,
                layer_edges.iter().map(|(_, note)| note),
                &mut budget.new_notes_left,
            )
            .await?;
            (layer_truncated, None)
        };
        truncated |= layer_truncated;
        for (seed_idx, raw_degree, seen_neighbors, range) in visits {
            let state = &mut states[seed_idx];
            let (admitted, claimed_skipped): (Vec<(DenseNodeId, NoteId)>, usize) =
                if let Some(iter) = filtered_admitted.as_mut() {
                    iter.next().unwrap_or_default()
                } else {
                    (
                        layer_edges[range]
                            .iter()
                            .filter(|(_, note)| live_cache.get(note) == Some(&true))
                            .take(usize::from(GRAPH_FANOUT))
                            .cloned()
                            .collect(),
                        0,
                    )
                };
            let degree = if filtered {
                (seen_neighbors + claimed_skipped + admitted.len()).min(usize::from(GRAPH_FANOUT))
            } else {
                raw_degree
            };
            let delta = state.score * weight / (1.0 + (1.0 + degree as f64).ln());
            for (neighbor, note) in admitted {
                if filtered && !state.seen.insert(neighbor.index(generation)?) {
                    continue;
                }
                *boosts.entry(note).or_default() += delta;
                state.frontier.push(neighbor);
            }
        }
        if truncated {
            break;
        }
    }

    for candidate in candidates.iter_mut() {
        candidate.score += boosts.remove(&candidate.note).unwrap_or(0.0);
    }
    candidates.extend(boosts.into_iter().map(|(note, score)| Candidate {
        score,
        ..Candidate::new(note)
    }));
    candidates.sort_by(order);
    Ok(truncated)
}

type RecipientVisitOutcome = (Vec<(DenseNodeId, NoteId)>, usize);

async fn resolve_recipient_visits<'a>(
    engine: &SearchEngine,
    admission: &mut NoteAdmission<'_>,
    cache: &mut HashMap<NoteId, bool>,
    generation: notarium_core::ids::ProjectionGeneration,
    seed_count: usize,
    visits: impl Iterator<Item = (usize, &'a [(DenseNodeId, NoteId)])>,
    remaining: &mut usize,
) -> Result<(bool, Vec<RecipientVisitOutcome>), PortError> {
    // All visits get a first pass before any visit can spend the shared
    // metadata budget on its second half. Already-claimed nodes for the same
    // seed do not consume another visit's fanout quota or metadata budget.
    // Metadata prefetching grows exponentially per visit only after uncached
    // denials (`O(log fanout)` projection/SQL round-trips), while pruning
    // unreferenced entries so `prefetched.len() <= *remaining` at every round
    // and `recipient.admit` runs only for minimal notes filling open slots.
    let mut admitted_by_visit: Vec<RecipientVisitOutcome> = Vec::new();
    let mut pending = Vec::new();
    for (visit_idx, (seed_idx, page)) in visits.enumerate() {
        admitted_by_visit.push((Vec::new(), 0));
        if !page.is_empty() {
            pending.push((visit_idx, seed_idx, page, usize::from(GRAPH_FANOUT), 0usize));
        }
    }
    let mut layer_claimed: Vec<HashSet<u32>> = vec![HashSet::new(); seed_count];
    let mut prefetched: HashMap<NoteId, super::hydrate::PrefetchedCandidate> = HashMap::new();
    let mut truncated = false;
    while !pending.is_empty() {
        admission.clock.remaining()?;
        if *remaining > 0 {
            let mut batch_ids: Vec<NoteId> = Vec::new();
            let mut batch_seen: HashSet<&NoteId> = HashSet::new();
            let mut keep_prefetched: HashSet<&NoteId> = HashSet::new();
            let resident_cap = *remaining;
            for &(_, seed_idx, page, slots, probe_step) in &pending {
                if keep_prefetched.len() + batch_ids.len() >= resident_cap {
                    break;
                }
                let claimed = &layer_claimed[seed_idx];
                let target_probe = slots.max(probe_step);
                let mut probed = 0usize;
                for (node, note) in page {
                    if claimed.contains(&node.index(generation)?) {
                        continue;
                    }
                    match cache.get(note) {
                        Some(&false) => continue,
                        Some(&true) => {
                            probed += 1;
                            if probed >= target_probe {
                                break;
                            }
                            continue;
                        }
                        None => {}
                    }
                    if prefetched.contains_key(note) {
                        if keep_prefetched.insert(note)
                            && keep_prefetched.len() + batch_ids.len() >= resident_cap
                        {
                            break;
                        }
                    } else if batch_seen.insert(note) {
                        batch_ids.push(note.clone());
                        if keep_prefetched.len() + batch_ids.len() >= resident_cap {
                            break;
                        }
                    }
                    probed += 1;
                    if probed >= target_probe {
                        break;
                    }
                }
            }
            if !prefetched.is_empty() {
                prefetched.retain(|note, _| keep_prefetched.contains(note));
            }
            if !batch_ids.is_empty() {
                admission
                    .prefetch_graph_candidates(engine, &batch_ids, &mut prefetched)
                    .await?;
            }
        } else {
            prefetched.clear();
        }
        let mut next_pending = Vec::with_capacity(pending.len());
        for (visit_idx, seed_idx, page, slots, probe_step) in pending {
            let claimed = &mut layer_claimed[seed_idx];
            let (out, claimed_skipped) = &mut admitted_by_visit[visit_idx];
            let target_step = slots.max(probe_step);
            let mut checked_this_round = 0usize;
            let mut consumed = 0usize;
            let mut had_uncached_denial = false;
            for (node, note) in page {
                if out.len() >= usize::from(GRAPH_FANOUT) {
                    break;
                }
                let idx = node.index(generation)?;
                if claimed.contains(&idx) {
                    *claimed_skipped += 1;
                    consumed += 1;
                    continue;
                }
                if let Some(&allowed) = cache.get(note) {
                    consumed += 1;
                    if allowed {
                        claimed.insert(idx);
                        out.push((*node, note.clone()));
                        checked_this_round += 1;
                    }
                    if checked_this_round >= target_step && *remaining > 0 {
                        break;
                    }
                    continue;
                }
                if *remaining == 0 {
                    truncated = true;
                    consumed += 1;
                    continue;
                }
                if !prefetched.contains_key(note) {
                    break;
                }
                *remaining -= 1;
                let allowed = admission
                    .admit_prefetched_note(note, &mut prefetched)
                    .await?;
                cache.insert(note.clone(), allowed);
                consumed += 1;
                checked_this_round += 1;
                if allowed {
                    claimed.insert(idx);
                    out.push((*node, note.clone()));
                } else {
                    had_uncached_denial = true;
                }
                if checked_this_round >= target_step && *remaining > 0 {
                    break;
                }
            }
            let remaining_slots = usize::from(GRAPH_FANOUT).saturating_sub(out.len());
            let rest = &page[consumed..];
            if !rest.is_empty() && remaining_slots > 0 {
                let next_probe_step = if had_uncached_denial {
                    if probe_step == 0 {
                        2
                    } else {
                        (probe_step * 2).min(usize::from(GRAPH_FANOUT))
                    }
                } else {
                    0
                };
                next_pending.push((visit_idx, seed_idx, rest, remaining_slots, next_probe_step));
            }
        }
        pending = next_pending;
    }
    Ok((truncated, admitted_by_visit))
}

async fn resolve_graph_notes<'a>(
    engine: &SearchEngine,
    admission: &mut NoteAdmission<'_>,
    cache: &mut HashMap<NoteId, bool>,
    notes: impl Iterator<Item = &'a NoteId>,
    remaining: &mut usize,
) -> Result<bool, PortError> {
    let mut missing = Vec::new();
    let mut truncated = false;
    for note in notes {
        if cache.contains_key(note) {
            continue;
        }
        if *remaining == 0 {
            truncated = true;
            continue;
        }
        *remaining -= 1;
        cache.insert(note.clone(), false);
        missing.push(note.clone());
    }
    if missing.is_empty() {
        return Ok(truncated);
    }
    if admission.scoped() {
        let count = missing.len();
        for id in admission
            .select(engine, missing.into_iter(), |id| id, count, true)
            .await?
        {
            cache.insert(id, true);
        }
    } else {
        for chunk in missing.chunks(UNFILTERED_LIVE_BATCH) {
            let mut ctx = admission.context.clone();
            ctx.budget = admission.clock.remaining()?;
            let flags = engine
                .services
                .deps
                .structural
                .filter_live_visible(&ctx, chunk, admission.placement)
                .await?;
            if flags.len() != chunk.len() {
                return Err(internal("projection_live_batch"));
            }
            for (note, visible) in chunk.iter().zip(flags) {
                cache.insert(note.clone(), visible);
            }
        }
    }
    Ok(truncated)
}

async fn neighbors(
    snapshot: &dyn StructuralSnapshot,
    node: DenseNodeId,
    clock: &Clock,
    filtered: bool,
) -> Result<Vec<DenseNodeId>, PortError> {
    let generation = snapshot.cut().generation;
    let source = node.index(generation)?;
    let page = loop {
        match clock
            .within(snapshot.neighbor_page(node, PageLimit::new(GRAPH_FANOUT)?))
            .await
        {
            Err(PortError::Domain(error)) if super::is_not_ready(&error) => {
                clock.within(snapshot.wait_ready()).await?;
            }
            result => break result?,
        }
    };
    let mut positions = page
        .into_iter()
        .map(|neighbor| neighbor.index(generation))
        .collect::<DomainResult<Vec<_>>>()?;
    positions.retain(|&position| position != source);
    positions.sort_unstable();
    positions.dedup();
    Ok(positions
        .into_iter()
        .take(usize::from(GRAPH_FANOUT) * if filtered { 2 } else { 1 })
        .map(|position| DenseNodeId::new(generation, position))
        .collect())
}
