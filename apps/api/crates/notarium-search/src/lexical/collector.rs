use super::{
    HitKey, LexicalError, LexicalHit,
    schema::{CHAT, NOTE, class_ord},
};
use crate::vector::SearchBudget;
use croaring::Bitmap;
use notarium_core::{
    DomainError,
    ids::{ChatThreadId, NoteId, PrincipalId},
    model::DenseNodeId,
    ports::StructuralSnapshot,
};
use std::{
    cmp::Ordering,
    collections::{BTreeSet, BinaryHeap},
    ops::{Bound, RangeBounds},
    sync::Arc,
    time::Instant,
};
use tantivy::{
    DocAddress, DocId, DocSet, Score, Searcher, SegmentReader, TERMINATED,
    columnar::{BytesColumn, Column, TermOrdHit},
    query::{Bm25StatisticsProvider, EnableScoring, Query},
};

const EAGER_NOTE_MASK_LIMIT: u64 = 32;
const SELECTIVE_NOTE_MASK_LIMIT: u64 = 4_096;

#[cfg(test)]
thread_local! {
    pub(super) static SCORED_NOTE_DECODES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[derive(Clone, Copy, Debug)]
pub enum ChatVisibility<'a> {
    SpaceGroupOnly,
    SpaceGroupAndOwner(&'a PrincipalId),
    KeeperLog {
        owner: &'a PrincipalId,
        thread: &'a ChatThreadId,
    },
}

pub struct LexicalFilter<'a> {
    pub snapshot: &'a dyn StructuralSnapshot,
    pub folders: Option<Arc<Bitmap>>,
    pub notes: Option<&'a Bitmap>,
    pub(super) classes: u64,
    pub include_chats: bool,
    pub(super) chat_visibility: ChatVisibility<'a>,
    pub(super) excluded: Option<&'a BTreeSet<NoteId>>,
    pub(super) budget: Option<SearchBudget<'a>>,
}

pub(super) fn check_budget(budget: Option<SearchBudget<'_>>) -> Result<(), LexicalError> {
    if budget.is_some_and(|budget| {
        budget.cancellation.is_cancelled() || Instant::now() >= budget.deadline
    }) {
        return Err(LexicalError::Stopped);
    }
    Ok(())
}

impl LexicalFilter<'_> {
    fn is_empty_match(&self) -> bool {
        if self.classes == 0 && !self.include_chats {
            return true;
        }
        if self
            .folders
            .as_ref()
            .is_some_and(|folders| folders.is_empty())
        {
            return true;
        }
        !self.include_chats && self.notes.is_some_and(Bitmap::is_empty)
    }

    fn admits_note(&self, raw: &[u8]) -> Result<bool, LexicalError> {
        let Ok(raw) = std::str::from_utf8(raw) else {
            return Ok(false);
        };
        let Ok(note) = NoteId::parse(raw) else {
            return Ok(false);
        };
        if self.excluded.is_some_and(|ids| ids.contains(&note)) {
            return Ok(false);
        }
        let Some(node) = self.snapshot.lookup(&note)? else {
            return Ok(false);
        };
        if let Some(mask) = self.notes
            && !mask.contains(node.index(self.snapshot.cut().generation)?)
        {
            return Ok(false);
        }
        let class = match self.snapshot.doc_class(node) {
            Ok(class) => class,
            Err(DomainError::ResourceNotFound) => return Ok(false),
            Err(error) => return Err(error.into()),
        };
        Ok(self.classes & (1 << class_ord(class)) != 0)
    }
}

enum SegmentChatMode {
    SpaceGroupOnly,
    SpaceGroupAndOwner(Option<u64>),
    KeeperLog {
        owner_ord: Option<u64>,
        locator_range: Option<std::ops::Range<u64>>,
    },
}

#[derive(Default)]
struct NoteMaskState {
    mask: Option<Bitmap>,
    rejections: u64,
    attempted: bool,
}

impl NoteMaskState {
    fn admits_ord(&self, ord: u64) -> Option<bool> {
        self.mask
            .as_ref()
            .map(|mask| u32::try_from(ord).is_ok_and(|ord| mask.contains(ord)))
    }

    fn is_empty_mask(&self) -> bool {
        self.mask.as_ref().is_some_and(Bitmap::is_empty)
    }

    fn build_mask(
        column: &BytesColumn,
        filter: &LexicalFilter<'_>,
        allowed: &Bitmap,
    ) -> Result<Bitmap, LexicalError> {
        let mut mask = Bitmap::new();
        let generation = filter.snapshot.cut().generation;
        for (position, dense_idx) in allowed.iter().enumerate() {
            if position.is_multiple_of(64) {
                check_budget(filter.budget)?;
            }
            let node = DenseNodeId::new(generation, dense_idx);
            let note_id = match filter.snapshot.note_id(node) {
                Ok(id) => id,
                Err(DomainError::ResourceNotFound) => continue,
                Err(error) => return Err(error.into()),
            };
            if filter.excluded.is_some_and(|ids| ids.contains(&note_id)) {
                continue;
            }
            let class = match filter.snapshot.doc_class(node) {
                Ok(class) => class,
                Err(DomainError::ResourceNotFound) => continue,
                Err(error) => return Err(error.into()),
            };
            if filter.classes & (1 << class_ord(class)) == 0 {
                continue;
            }
            if let Some(ord) = column.dictionary().term_ord(note_id.as_str().as_bytes())?
                && let Ok(ord) = u32::try_from(ord)
            {
                mask.add(ord);
            }
        }
        Ok(mask)
    }

    fn open(
        column: Option<&BytesColumn>,
        filter: &LexicalFilter<'_>,
    ) -> Result<Self, LexicalError> {
        let Some((column, allowed)) = column.zip(filter.notes) else {
            return Ok(Self {
                mask: None,
                rejections: 0,
                attempted: true,
            });
        };
        let cardinality = allowed.cardinality();
        if cardinality <= EAGER_NOTE_MASK_LIMIT {
            return Ok(Self {
                mask: Some(Self::build_mask(column, filter, allowed)?),
                rejections: 0,
                attempted: true,
            });
        }
        Ok(Self {
            mask: None,
            rejections: 0,
            attempted: cardinality > SELECTIVE_NOTE_MASK_LIMIT,
        })
    }

    /// Materialize the per-segment ordinal bitmap lazily once rejected
    /// candidates prove this segment is scanning past excluded notes.
    fn record_rejection(
        &mut self,
        column: &BytesColumn,
        filter: &LexicalFilter<'_>,
        remaining_docs: Option<u64>,
    ) -> Result<(), LexicalError> {
        if self.attempted || self.mask.is_some() {
            return Ok(());
        }
        let Some(allowed) = filter.notes else {
            self.attempted = true;
            return Ok(());
        };
        let cardinality = allowed.cardinality();
        if cardinality > SELECTIVE_NOTE_MASK_LIMIT {
            self.attempted = true;
            return Ok(());
        }
        self.rejections += 1;
        let threshold = (cardinality / 4).clamp(16, 256);
        if self.rejections < threshold {
            return Ok(());
        }
        if remaining_docs.is_some_and(|remaining| remaining <= cardinality) {
            self.attempted = true;
            return Ok(());
        }
        self.attempted = true;
        self.mask = Some(Self::build_mask(column, filter, allowed)?);
        Ok(())
    }
}

struct SegmentFilter {
    kind: Column<u64>,
    class: Column<u64>,
    folder: Column<u64>,
    notes: Option<BytesColumn>,
    chat_owners: Option<Column<u64>>,
    chat_locators: Option<Column<u64>>,
    chat_mode: SegmentChatMode,
    note_bytes: Vec<u8>,
    note_mask: NoteMaskState,
    scored_note_floor: Option<(DocAddress, u64)>,
}

impl SegmentFilter {
    fn open(segment: &SegmentReader, filter: &LexicalFilter<'_>) -> Result<Self, LexicalError> {
        let fields = segment.fast_fields();
        let notes = if filter.classes != 0 {
            fields.bytes("note_id_raw")?
        } else {
            None
        };
        let owners = if filter.include_chats {
            fields.bytes("chat_owner")?
        } else {
            None
        };
        let mut chat_locators = None;
        let chat_mode = if !filter.include_chats {
            SegmentChatMode::SpaceGroupOnly
        } else {
            match filter.chat_visibility {
                ChatVisibility::SpaceGroupOnly => SegmentChatMode::SpaceGroupOnly,
                ChatVisibility::SpaceGroupAndOwner(viewer) => {
                    let viewer_ord = match &owners {
                        Some(owners) => owners.dictionary().term_ord(viewer.as_str().as_bytes())?,
                        None => None,
                    };
                    SegmentChatMode::SpaceGroupAndOwner(viewer_ord)
                }
                ChatVisibility::KeeperLog { owner, thread } => {
                    let owner_ord = match &owners {
                        Some(owners) => owners.dictionary().term_ord(owner.as_str().as_bytes())?,
                        None => None,
                    };
                    let locators = fields.bytes("chat_locator")?;
                    let locator_range = match (&locators, owner_ord) {
                        (Some(col), Some(_)) => {
                            let id = thread.as_str().as_bytes();
                            let mut lower = Vec::with_capacity(2 + id.len());
                            lower.extend_from_slice(&(id.len() as u16).to_le_bytes());
                            lower.extend_from_slice(id);
                            let mut upper = lower.clone();
                            upper.extend_from_slice(&[0xFF; 9]);
                            let lo = match col.dictionary().term_ord_or_next(&lower)? {
                                TermOrdHit::Exact(ord) | TermOrdHit::Next(ord) => ord,
                            };
                            let hi = match col.dictionary().term_ord_or_next(&upper)? {
                                TermOrdHit::Exact(ord) | TermOrdHit::Next(ord) => ord,
                            };
                            (lo < hi).then_some(lo..hi)
                        }
                        _ => None,
                    };
                    chat_locators = locators.map(|c| c.ords().clone());
                    SegmentChatMode::KeeperLog {
                        owner_ord,
                        locator_range,
                    }
                }
            }
        };
        let note_mask = NoteMaskState::open(notes.as_ref(), filter)?;
        Ok(Self {
            kind: fields.u64("doc_kind")?,
            class: fields.u64("doc_class_ord")?,
            folder: fields.u64("parent_folder_ord")?,
            notes,
            chat_owners: owners.map(|c| c.ords().clone()),
            chat_locators,
            chat_mode,
            note_bytes: Vec::new(),
            note_mask,
            scored_note_floor: None,
        })
    }

    fn admits_folder(&self, filter: &LexicalFilter<'_>, doc: DocId) -> bool {
        filter.folders.as_ref().is_none_or(|folders| {
            self.folder
                .first(doc)
                .and_then(|id| u32::try_from(id).ok())
                .is_some_and(|id| id != 0 && folders.contains(id))
        })
    }

    fn admits_note_fast_fields(&self, filter: &LexicalFilter<'_>, doc: DocId) -> bool {
        self.admits_folder(filter, doc)
            && self.kind.first(doc) == Some(NOTE)
            && self
                .class
                .first(doc)
                .is_some_and(|class| class < 64 && filter.classes & (1 << class) != 0)
    }

    fn admits_chat(&self, doc: DocId) -> bool {
        let doc_owner = self
            .chat_owners
            .as_ref()
            .and_then(|column| column.first(doc));
        match &self.chat_mode {
            SegmentChatMode::SpaceGroupOnly => doc_owner.is_none(),
            SegmentChatMode::SpaceGroupAndOwner(viewer_ord) => {
                doc_owner.is_none_or(|owner| *viewer_ord == Some(owner))
            }
            SegmentChatMode::KeeperLog {
                owner_ord,
                locator_range,
            } => {
                let (Some(expected_owner), Some(range)) = (*owner_ord, locator_range.as_ref())
                else {
                    return false;
                };
                doc_owner == Some(expected_owner)
                    && self
                        .chat_locators
                        .as_ref()
                        .and_then(|column| column.first(doc))
                        .is_some_and(|ord| range.contains(&ord))
            }
        }
    }

    fn scored_hit(
        &mut self,
        filter: &LexicalFilter<'_>,
        score: Score,
        address: DocAddress,
        tied_floor: Option<&WorstFirst>,
    ) -> Result<Option<WorstFirst>, LexicalError> {
        let doc = address.doc_id;
        if !self.admits_folder(filter, doc)
            || (filter.include_chats && tied_floor.is_some_and(|worst| address >= worst.address))
        {
            return Ok(None);
        }
        let mut hit = WorstFirst {
            score,
            address,
            note: Vec::new(),
        };
        match self.kind.first(doc) {
            Some(CHAT) => Ok((filter.include_chats && self.admits_chat(doc)).then_some(hit)),
            Some(NOTE)
                if self
                    .class
                    .first(doc)
                    .is_some_and(|class| class < 64 && filter.classes & (1 << class) != 0) =>
            {
                let Some(column) = &self.notes else {
                    return Ok(None);
                };
                let Some(ord) = column.ords().first(doc) else {
                    return Ok(None);
                };
                if self.note_mask.admits_ord(ord) == Some(false) {
                    return Ok(None);
                }
                if !filter.include_chats
                    && let Some(worst) = tied_floor
                {
                    // Equal scores use the note ID. Translate the heap floor into
                    // this segment's dictionary only when the boundary changes.
                    let cutoff = match self.scored_note_floor {
                        Some((address, cutoff)) if address == worst.address => cutoff,
                        _ => {
                            let cutoff = if worst.address.segment_ord == address.segment_ord {
                                column
                                    .ords()
                                    .first(worst.address.doc_id)
                                    .ok_or(LexicalError::CorruptIndex)?
                            } else {
                                match column.dictionary().term_ord_or_next(&worst.note)? {
                                    TermOrdHit::Exact(ord) | TermOrdHit::Next(ord) => ord,
                                }
                            };
                            self.scored_note_floor = Some((worst.address, cutoff));
                            cutoff
                        }
                    };
                    if ord >= cutoff {
                        return Ok(None);
                    }
                }
                let masked = self.note_mask.mask.is_some();
                if !filter.include_chats || !masked {
                    #[cfg(test)]
                    SCORED_NOTE_DECODES.set(SCORED_NOTE_DECODES.get() + 1);
                    if !column.ord_to_bytes(ord, &mut self.note_bytes)? {
                        return Ok(None);
                    }
                }
                if !masked && !filter.admits_note(&self.note_bytes)? {
                    self.note_mask.record_rejection(column, filter, None)?;
                    return Ok(None);
                }
                if !filter.include_chats {
                    hit.note = self.note_bytes.clone();
                }
                Ok(Some(hit))
            }
            _ => Ok(None),
        }
    }
}

/// Higher scores and smaller note IDs win. Chat pagination uses its pinned
/// document address to break ties.
struct WorstFirst {
    score: Score,
    address: DocAddress,
    note: Vec<u8>,
}

impl PartialEq for WorstFirst {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other) == Ordering::Equal
    }
}

impl Eq for WorstFirst {}

impl PartialOrd for WorstFirst {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for WorstFirst {
    fn cmp(&self, other: &Self) -> Ordering {
        other
            .score
            .total_cmp(&self.score)
            .then_with(|| self.note.cmp(&other.note))
            .then_with(|| self.address.cmp(&other.address))
    }
}

pub(super) fn collect_top_scored(
    searcher: &Searcher,
    statistics: &dyn Bm25StatisticsProvider,
    query: &dyn Query,
    filter: &LexicalFilter<'_>,
    limit: usize,
    after: Option<(Score, DocAddress)>,
) -> Result<Vec<(Score, DocAddress)>, LexicalError> {
    check_budget(filter.budget)?;
    if limit == 0 || filter.is_empty_match() {
        return Ok(Vec::new());
    }
    let weight = query.weight(EnableScoring::enabled_from_statistics_provider(
        statistics, searcher,
    ))?;
    let mut heap = BinaryHeap::<WorstFirst>::with_capacity(limit);
    for (ord, reader) in searcher.segment_readers().iter().enumerate() {
        check_budget(filter.budget)?;
        let ord = ord as u32;
        let mut scorer = weight.scorer(reader, 1.0)?;
        let mut doc = scorer.doc();
        if doc == TERMINATED {
            continue;
        }
        let mut fields = SegmentFilter::open(reader, filter)?;
        let mut visited = 0_u32;
        while doc != TERMINATED {
            if visited.is_multiple_of(64) {
                check_budget(filter.budget)?;
            }
            visited += 1;
            if !reader.is_deleted(doc) {
                let score = scorer.score();
                let address = DocAddress::new(ord, doc);
                let after_cursor = after.is_none_or(|(last_score, last_address)| {
                    score.total_cmp(&last_score) == Ordering::Less
                        || (score.total_cmp(&last_score) == Ordering::Equal
                            && address > last_address)
                });
                let floor = heap.peek().filter(|_| heap.len() == limit);
                if after_cursor
                    && floor.is_none_or(|worst| score.total_cmp(&worst.score) != Ordering::Less)
                {
                    if let Some(candidate) = fields.scored_hit(
                        filter,
                        score,
                        address,
                        floor.filter(|worst| score.total_cmp(&worst.score) == Ordering::Equal),
                    )? {
                        if heap.len() < limit {
                            heap.push(candidate);
                        } else if let Some(mut worst) = heap.peek_mut() {
                            *worst = candidate;
                        }
                    } else if !filter.include_chats && fields.note_mask.is_empty_mask() {
                        break;
                    }
                }
            }
            doc = scorer.advance();
        }
    }
    check_budget(filter.budget)?;
    Ok(heap
        .into_sorted_vec()
        .into_iter()
        .map(|item| (item.score, item.address))
        .collect())
}

pub(super) fn collect_browse(
    searcher: &Searcher,
    filter: &LexicalFilter<'_>,
    limit: usize,
) -> Result<Vec<LexicalHit>, LexicalError> {
    check_budget(filter.budget)?;
    if limit == 0 || filter.classes == 0 || filter.is_empty_match() {
        return Ok(Vec::new());
    }
    // The first dictionary term bounds every note, including when its own
    // document is deleted or filtered. Segment order in the reader is arbitrary.
    let mut segments = Vec::new();
    for reader in searcher.segment_readers() {
        check_budget(filter.budget)?;
        if reader.num_docs() != 0
            && let Some(notes) = reader.fast_fields().bytes("note_id_raw")?
            && notes.num_terms() != 0
        {
            let mut first = Vec::new();
            if !notes.ord_to_bytes(0, &mut first)? {
                return Err(LexicalError::CorruptIndex);
            }
            segments.push((first, reader));
        }
    }
    segments.sort_unstable_by(|left, right| left.0.cmp(&right.0));
    let mut candidates: Vec<Vec<u8>> = Vec::new();
    let mut lower_bound: Option<Vec<u8>> = None;
    let mut remaining_limit = limit;

    // When browsing across multiple overlapping segments without a pre-built
    // note bitmap, find the global top-`limit` fast-field candidates first so
    // `snapshot.lookup` is paid once per global winner instead of per segment.
    if segments.len() > 1 && filter.notes.is_none() {
        let mut fast_candidates: Vec<Vec<u8>> = Vec::new();
        let mut overflowed = false;
        for (first, reader) in &segments {
            check_budget(filter.budget)?;
            let worst = fast_candidates
                .last()
                .filter(|_| fast_candidates.len() == limit);
            if worst.is_some_and(|worst| first >= worst) {
                overflowed = true;
                break;
            }
            let mut fields = SegmentFilter::open(reader, filter)?;
            let notes = fields.notes.take().ok_or(LexicalError::CorruptIndex)?;
            let ords = notes.ords();
            let ord_range = match worst {
                Some(worst) => notes
                    .dictionary()
                    .term_bounds_to_ord(Bound::Unbounded, Bound::Excluded(worst.as_slice()))?,
                None => (Bound::Unbounded, Bound::Unbounded),
            };
            let mut segment_best = BinaryHeap::<u64>::with_capacity(limit);
            for doc in 0..reader.max_doc() {
                if doc.is_multiple_of(64) {
                    check_budget(filter.budget)?;
                }
                if reader.is_deleted(doc) || !fields.admits_note_fast_fields(filter, doc) {
                    continue;
                }
                let Some(ord) = ords.first(doc) else {
                    continue;
                };
                if !ord_range.contains(&ord) {
                    overflowed = true;
                    continue;
                }
                if segment_best.len() == limit {
                    overflowed = true;
                    if segment_best.peek().is_some_and(|worst| ord >= *worst) {
                        continue;
                    }
                    if let Some(mut worst) = segment_best.peek_mut() {
                        *worst = ord;
                    }
                } else {
                    segment_best.push(ord);
                }
            }
            for ord in segment_best {
                let mut bytes = Vec::new();
                if !notes.ord_to_bytes(ord, &mut bytes)? {
                    return Err(LexicalError::CorruptIndex);
                }
                fast_candidates.push(bytes);
            }
            fast_candidates.sort_unstable();
            fast_candidates.dedup();
            if fast_candidates.len() > limit {
                fast_candidates.truncate(limit);
                overflowed = true;
            }
        }
        let cutoff = fast_candidates.last().cloned();
        for (idx, bytes) in fast_candidates.into_iter().enumerate() {
            if idx.is_multiple_of(64) {
                check_budget(filter.budget)?;
            }
            if filter.admits_note(&bytes)? {
                candidates.push(bytes);
            }
        }
        if candidates.len() == limit || !overflowed {
            return decode_browse_hits(candidates, filter.budget);
        }
        remaining_limit = limit - candidates.len();
        lower_bound = cutoff;
    }

    let mut tail: Vec<Vec<u8>> = Vec::new();
    let mut scratch = Vec::new();
    for (first, reader) in segments {
        check_budget(filter.budget)?;
        let worst = tail.last().filter(|_| tail.len() == remaining_limit);
        if worst.is_some_and(|worst| &first >= worst) {
            break;
        }
        let mut fields = SegmentFilter::open(reader, filter)?;
        let notes = fields.notes.take().ok_or(LexicalError::CorruptIndex)?;
        let ords = notes.ords();
        // Translate the global cutoff once. The local heap can narrow it
        // further using ordinals without decoding IDs or probing the snapshot.
        let lower = match lower_bound.as_deref() {
            Some(bound) => Bound::Excluded(bound),
            None => Bound::Unbounded,
        };
        let upper = match worst {
            Some(worst) => Bound::Excluded(worst.as_slice()),
            None => Bound::Unbounded,
        };
        let ord_range = notes.dictionary().term_bounds_to_ord(lower, upper)?;
        if matches!(ord_range.0, Bound::Included(lo) if lo >= notes.num_terms() as u64) {
            continue;
        }
        let mut segment_best = BinaryHeap::<u64>::with_capacity(remaining_limit);
        for doc in 0..reader.max_doc() {
            if doc.is_multiple_of(64) {
                check_budget(filter.budget)?;
            }
            if reader.is_deleted(doc) || !fields.admits_note_fast_fields(filter, doc) {
                continue;
            }
            let Some(ord) = ords.first(doc) else {
                continue;
            };
            if !ord_range.contains(&ord)
                || (segment_best.len() == remaining_limit
                    && segment_best.peek().is_some_and(|worst| ord >= *worst))
            {
                continue;
            }
            let admitted = if let Some(admitted) = fields.note_mask.admits_ord(ord) {
                admitted
            } else {
                let ok = notes.ord_to_bytes(ord, &mut scratch)? && filter.admits_note(&scratch)?;
                if !ok {
                    let remaining = u64::from(reader.max_doc().saturating_sub(doc + 1));
                    fields
                        .note_mask
                        .record_rejection(&notes, filter, Some(remaining))?;
                    if fields.note_mask.is_empty_mask() {
                        break;
                    }
                }
                ok
            };
            if !admitted {
                continue;
            }
            if segment_best.len() < remaining_limit {
                segment_best.push(ord);
            } else if let Some(mut worst) = segment_best.peek_mut() {
                *worst = ord;
            }
        }
        for ord in segment_best {
            let mut bytes = Vec::new();
            if !notes.ord_to_bytes(ord, &mut bytes)? {
                return Err(LexicalError::CorruptIndex);
            }
            tail.push(bytes);
        }
        tail.sort_unstable();
        tail.dedup();
        tail.truncate(remaining_limit);
    }
    candidates.extend(tail);
    decode_browse_hits(candidates, filter.budget)
}

fn decode_browse_hits(
    candidates: Vec<Vec<u8>>,
    budget: Option<SearchBudget<'_>>,
) -> Result<Vec<LexicalHit>, LexicalError> {
    check_budget(budget)?;
    candidates
        .into_iter()
        .map(|bytes| {
            let raw = std::str::from_utf8(&bytes).map_err(|_| LexicalError::CorruptIndex)?;
            let note = NoteId::parse(raw).map_err(|_| LexicalError::CorruptIndex)?;
            Ok(LexicalHit {
                key: HitKey::Note(note),
                score: 1.0,
            })
        })
        .collect()
}
