//! Project placement, logical aliases and service scopes in a verified cut.
use super::*;
use notarium_canonical::codec::NoteRevisionMetadata;
use notarium_core::ports::{MAX_ABILITIES_PER_FOLDER, MemorySlotBinding, MemoryTarget};
use notarium_syntax::ability::{
    ABILITIES_FOLDER_SLUG, FolderName, NOTARIUM_FOLDER_SLUG, PROJECT_ABILITIES_FOLDER_SLUG,
};

#[cfg(test)]
mod tests;

pub(super) fn check_folder_revision(
    folder: &FolderRevisionMetadata,
    is_root: bool,
    instance: bool,
    visibility_seq: i64,
    space_seq: i64,
    has_parent_rev: bool,
) -> Result<(), PortError> {
    // The creation record is immutable even when the current root is a project.
    if folder.is_root != is_root
        || instance && folder.is_project
        || space_seq == 0
            && (!is_root || visibility_seq != 0 || folder.is_project || has_parent_rev)
    {
        return Err(invalid_history());
    }
    Ok(())
}

pub(super) fn check_note_revision(
    note: &NoteRevisionMetadata,
    space: &str,
    parent_is_root: bool,
    identity: SpaceIdentity,
) -> Result<(), PortError> {
    if note.is_root_child != parent_is_root {
        return Err(invalid_history());
    }
    let Some(slot) = &note.memory_slot else {
        return Ok(());
    };
    let valid_target = match &slot.target {
        MemoryTarget::User { owner } => {
            parent_is_root
                && identity == SpaceIdentity::Personal(blake3::hash(owner.as_str().as_bytes()))
        }
        MemoryTarget::Project { folder } => {
            identity != SpaceIdentity::Instance
                && folder.space_id.as_str() == space
                && folder.folder_id == note.parent_folder_id
        }
    };
    if !valid_target
        || note.doc_class != DocClass::AgentMemory
        || note.lifecycle == Lifecycle::Purged
        || notarium_canonical::fixed_note_id(&slot.target, &slot.category)
            .map_err(|_| invalid_history())?
            != note.note_id
    {
        return Err(invalid_history());
    }
    Ok(())
}

// Preserve NULL separately from an empty string in both witness formats.
#[derive(PartialEq, Eq, Default)]
pub(super) struct SlotColumns<'a>(pub(super) [Option<&'a str>; 3]);

impl<'a> SlotColumns<'a> {
    pub(super) fn from_binding(slot: Option<&'a MemorySlotBinding>) -> Self {
        let Some(slot) = slot else {
            return Self::default();
        };
        let (kind, owner) = match &slot.target {
            MemoryTarget::User { owner } => ("user", owner.as_str()),
            MemoryTarget::Project { folder } => ("project", folder.folder_id.as_str()),
        };
        Self([Some(kind), Some(owner), Some(&slot.category)])
    }

    pub(super) fn from_spool(r: SpoolRow<'a>) -> Result<Self, PortError> {
        Ok(Self([
            r.opt_text(const { col("note_heads", "memory_slot_kind") })?,
            r.opt_text(const { col("note_heads", "memory_slot_owner") })?,
            r.opt_text(const { col("note_heads", "memory_slot_category") })?,
        ]))
    }

    pub(super) fn witness(&self, fields: &[&str]) -> Key {
        let mut hash = blake3::Hasher::new();
        for field in fields {
            scalar(&mut hash, b't', field.as_bytes());
        }
        for field in self.0 {
            match field {
                Some(text) => scalar(&mut hash, b't', text.as_bytes()),
                None => scalar(&mut hash, b'n', &[]),
            };
        }
        *hash.finalize().as_bytes()
    }
}

fn check_alias(fold: &str) -> Result<(), PortError> {
    if project_slug_key(fold).map_err(|_| invalid_history())? != fold {
        return Err(invalid_history());
    }
    Ok(())
}

pub(super) fn sqlite(db: &Connection, cancellation: &Cancellation) -> Result<(), PortError> {
    // A folder has one parent, so a walk from the declared roots visits
    // each reachable folder at most once. Counting valid visits detects
    // cycles and disconnected paths without materializing a second tree.
    let bad_tree: bool = db.query_row(
        "WITH RECURSIVE tree(space_id, folder_id, depth, project_blocked, is_project, root_project) AS (
            SELECT f.space_id, f.folder_id, 0, s.space_kind='instance', f.is_project, f.is_project
            FROM folder_heads f INDEXED BY uq_folder_heads_root
            JOIN spaces s ON s.space_id=f.space_id AND s.root_folder_id=f.folder_id
            WHERE f.is_root=1 AND f.parent_folder_id IS NULL AND f.lifecycle_state='active'
            UNION ALL
            SELECT c.space_id, c.folder_id, t.depth+1,
                   t.project_blocked OR c.slug_fold IN (?2,?3,?4), c.is_project, t.root_project
            FROM tree t
            JOIN folder_heads c ON c.space_id=t.space_id AND c.parent_folder_id=t.folder_id
            WHERE t.depth < ?1
              AND (t.depth<>0 OR c.slug_fold<>?3 OR t.root_project=1)
        )
        SELECT (SELECT count(*) FROM tree WHERE is_project=0 OR NOT project_blocked)
                <> (SELECT count(*) FROM folder_heads)
            OR EXISTS (SELECT 1 FROM folder_heads
                       WHERE typeof(is_root)<>'integer' OR typeof(is_project)<>'integer'
                          OR typeof(project_archived)<>'integer'
                          OR (is_project=0 AND project_marked_seq IS NOT NULL)
                          OR (is_project=1 AND (typeof(project_marked_seq)<>'integer' OR project_marked_seq < 1)))",
        params![
            MAX_FOLDER_DEPTH as i64,
            ABILITIES_FOLDER_SLUG,
            PROJECT_ABILITIES_FOLDER_SLUG,
            NOTARIUM_FOLDER_SLUG
        ],
        |row| row.get(0),
    ).map_err(sql_error)?;
    if bad_tree {
        return Err(invalid_history());
    }
    check_cancelled(cancellation)?;
    // Stream the partial index in parent order. Only oversized groups need
    // a folder lookup. sqlite_note_heads verifies the purge fences.
    let excess: bool = db
        .query_row(
            "SELECT EXISTS(
            SELECT 1 FROM (
                SELECT space_id,parent_folder_id FROM note_heads INDEXED BY idx_note_heads_active_skills
                WHERE doc_class='skill' AND lifecycle_state='active'
                GROUP BY space_id,parent_folder_id HAVING COUNT(*) > ?3
            ) n
            JOIN folder_heads d ON d.space_id=n.space_id AND d.folder_id=n.parent_folder_id
            JOIN folder_heads p ON p.space_id=d.space_id AND p.folder_id=d.parent_folder_id
            WHERE d.lifecycle_state<>'purged' AND p.lifecycle_state<>'purged'
              AND ((d.slug_fold=?1 AND (p.is_root=1 OR p.is_project=1))
                OR (d.slug_fold=?2 AND p.is_root=1 AND p.is_project=1))
        )",
            params![
                ABILITIES_FOLDER_SLUG,
                PROJECT_ABILITIES_FOLDER_SLUG,
                MAX_ABILITIES_PER_FOLDER as i64
            ],
            |row| row.get(0),
        )
        .map_err(sql_error)?;
    if excess {
        return Err(invalid_history());
    }
    let mut aliases = db
        .prepare(
            "SELECT a.old_project_slug_fold, f.is_project=1 AND f.lifecycle_state<>'purged'
              AND typeof(a.created_seq)='integer' AND a.created_seq<=s.last_seq
         FROM project_aliases a LEFT JOIN spaces s ON s.space_id=a.space_id
         LEFT JOIN folder_heads f ON f.space_id=a.space_id AND f.folder_id=a.target_folder_id",
        )
        .map_err(sql_error)?;
    let mut rows = aliases.query([]).map_err(sql_error)?;
    while let Some(row) = rows.next().map_err(sql_error)? {
        check_cancelled(cancellation)?;
        if row.get::<_, Option<bool>>(1).map_err(sql_error)? != Some(true) {
            return Err(invalid_history());
        }
        check_alias(
            row.get_ref(0)
                .map_err(sql_error)?
                .as_str()
                .map_err(|_| invalid_history())?,
        )?;
    }
    Ok(())
}

// Every child must have a parent at its visibility cut. Project-only
// bindings additionally require that the mark already exists at that cut.
#[derive(Clone, Copy, Eq, PartialEq, Ord, PartialOrd)]
pub(super) enum Placement {
    Folder,
    Document,
    Project,
}

impl Placement {
    pub(super) fn of(value: &RevisionMetadataPayload) -> Self {
        match value {
            RevisionMetadataPayload::Folder(_) => Self::Folder,
            RevisionMetadataPayload::Thread(_) => Self::Project,
            RevisionMetadataPayload::Note(n)
                if n.memory_slot
                    .as_ref()
                    .is_some_and(MemorySlotBinding::is_project) =>
            {
                Self::Project
            }
            _ => Self::Document,
        }
    }

    fn check(self, project: bool) -> Result<(), PortError> {
        if self == Self::Project && !project {
            return Err(invalid_history());
        }
        Ok(())
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct Edge<N> {
    parent: Option<N>,
    project: bool,
    name: FolderName,
}

impl<N> Edge<N> {
    fn new(folder: &FolderRevisionMetadata, id: impl FnOnce(&FolderId) -> N) -> Self {
        Self {
            parent: folder.parent_folder_id.as_ref().map(id),
            project: folder.is_project,
            name: FolderName::classify(&folder.slug_fold),
        }
    }
}

// A proof covers a contiguous interval for one set of restrictions inherited
// from below. Height is an upper bound measured from this ancestor, so the
// proof is reusable for descendants at different depths.
type Constraints<N> = (N, bool, bool);

#[derive(Clone, Copy)]
struct Segment {
    end: i64,
    height: usize,
    work: u64,
}

struct IntervalMap<N> {
    by_key: BTreeMap<Constraints<N>, BTreeMap<i64, Segment>>,
    intervals: usize,
    max_intervals: usize,
}

impl<N> IntervalMap<N> {
    fn new(max_intervals: usize) -> Self {
        Self {
            by_key: BTreeMap::new(),
            intervals: 0,
            max_intervals: max_intervals.max(2),
        }
    }
}

impl<N: Ord + Clone> IntervalMap<N> {
    fn covered(&self, key: &Constraints<N>, at: i64, height: usize) -> Option<(usize, i64, i64)> {
        let ranges = self.by_key.get(key)?;
        let (&start, &seg) = ranges.range(..=at).next_back()?;
        (seg.end >= at && seg.height <= height).then_some((seg.height, start, seg.end))
    }

    fn insert_disjoint(
        ranges: &mut BTreeMap<i64, Segment>,
        intervals: &mut usize,
        mut l: i64,
        mut r: i64,
        height: usize,
        mut work: u64,
    ) {
        if let Some((&left_l, &left_seg)) = ranges.range(..l).next_back()
            && left_seg.end.checked_add(1) == Some(l)
            && left_seg.height == height
        {
            ranges.remove(&left_l);
            *intervals -= 1;
            l = left_l;
            work = work.saturating_add(left_seg.work);
        }
        if let Some(next_start) = r.checked_add(1)
            && let Some(&right_seg) = ranges.get(&next_start)
            && right_seg.height == height
        {
            ranges.remove(&next_start);
            *intervals -= 1;
            r = right_seg.end;
            work = work.saturating_add(right_seg.work);
        }
        ranges.insert(
            l,
            Segment {
                end: r,
                height,
                work,
            },
        );
        *intervals += 1;
    }

    fn evict_half(&mut self) {
        let mut scores: Vec<(u64, u64)> = Vec::with_capacity(self.intervals);
        for ranges in self.by_key.values() {
            for (&start, seg) in ranges {
                scores.push((seg.work, seg.end.abs_diff(start)));
            }
        }
        if scores.is_empty() {
            return;
        }
        let target = self.max_intervals / 2;
        let mid = scores.len() / 2;
        let (_, &mut threshold, _) = scores.select_nth_unstable(mid);
        let above = scores.iter().filter(|&&s| s > threshold).count();
        let mut equal_budget = target.saturating_sub(above);
        let mut kept = 0usize;
        self.by_key.retain(|_, ranges| {
            ranges.retain(|&start, seg| {
                let score = (seg.work, seg.end.abs_diff(start));
                let keep = if score > threshold {
                    true
                } else if score == threshold && equal_budget > 0 {
                    equal_budget -= 1;
                    true
                } else {
                    false
                };
                if keep {
                    kept += 1;
                }
                keep
            });
            !ranges.is_empty()
        });
        self.intervals = kept;
    }

    fn remember(&mut self, key: Constraints<N>, height: usize, start: i64, end: i64, work: u64) {
        if start > end {
            return;
        }
        if self.intervals >= self.max_intervals {
            self.evict_half();
        }
        let ranges = self.by_key.entry(key).or_default();
        let mut overlaps = Vec::new();
        if let Some((&l, &seg)) = ranges.range(..=start).next_back()
            && seg.end >= start
        {
            overlaps.push((l, seg));
        }
        for (&l, &seg) in ranges.range((
            std::ops::Bound::Excluded(start),
            std::ops::Bound::Included(end),
        )) {
            overlaps.push((l, seg));
        }
        if overlaps.is_empty() {
            Self::insert_disjoint(ranges, &mut self.intervals, start, end, height, work);
            return;
        }
        let mut cur = Some(start);
        let mut to_insert = Vec::new();
        for (l, seg) in overlaps {
            let Some(c) = cur else {
                break;
            };
            if l > c {
                to_insert.push((c, l - 1, height, work));
            }
            let ov_l = c.max(l);
            let ov_r = end.min(seg.end);
            if seg.height > height {
                ranges.remove(&l);
                self.intervals -= 1;
                if l < ov_l {
                    to_insert.push((l, ov_l - 1, seg.height, seg.work));
                }
                to_insert.push((ov_l, ov_r, height, work));
                if seg.end > ov_r {
                    to_insert.push((ov_r + 1, seg.end, seg.height, seg.work));
                }
            } else if seg.height == height
                && work > seg.work
                && let Some(entry) = ranges.get_mut(&l)
            {
                entry.work = work;
            }
            cur = ov_r.checked_add(1).filter(|&next| next <= end);
        }
        if let Some(c) = cur {
            to_insert.push((c, end, height, work));
        }
        for (l, r, h, w) in to_insert {
            Self::insert_disjoint(ranges, &mut self.intervals, l, r, h, w);
        }
    }
}

/// Height-bucketed interval union map for multi-segment walk envelopes.
///
/// Within each `(key, height)` bucket all intervals carry the exact same
/// conservative height upper bound, so overlapping and adjacent intervals
/// coalesce unconditionally into a single span. This prevents lower-height
/// short-lived intervals (scanned first under SQLite `entity_key DESC`) from
/// fragmenting a wider higher-height envelope into `O(M)` pieces.
struct EnvelopeMap<N> {
    by_key: BTreeMap<Constraints<N>, BTreeMap<usize, BTreeMap<i64, Segment>>>,
    intervals: usize,
    max_intervals: usize,
}

impl<N> EnvelopeMap<N> {
    fn new(max_intervals: usize) -> Self {
        Self {
            by_key: BTreeMap::new(),
            intervals: 0,
            max_intervals: max_intervals.max(2),
        }
    }
}

impl<N: Ord + Clone> EnvelopeMap<N> {
    fn covered(
        &self,
        key: &Constraints<N>,
        at: i64,
        max_height: usize,
    ) -> Option<(usize, i64, i64)> {
        let by_height = self.by_key.get(key)?;
        let mut best: Option<(usize, i64, i64)> = None;
        for (&height, ranges) in by_height.range(..=max_height) {
            if let Some((&start, &seg)) = ranges.range(..=at).next_back()
                && seg.end >= at
                && best.is_none_or(|(_, _, best_end)| seg.end > best_end)
            {
                best = Some((height, start, seg.end));
            }
        }
        best
    }

    fn evict_half(&mut self) {
        let mut scores: Vec<(u64, u64)> = Vec::with_capacity(self.intervals);
        for by_height in self.by_key.values() {
            for ranges in by_height.values() {
                for (&start, seg) in ranges {
                    scores.push((seg.work, seg.end.abs_diff(start)));
                }
            }
        }
        if scores.is_empty() {
            return;
        }
        let target = self.max_intervals / 2;
        let mid = scores.len() / 2;
        let (_, &mut threshold, _) = scores.select_nth_unstable(mid);
        let above = scores.iter().filter(|&&s| s > threshold).count();
        let mut equal_budget = target.saturating_sub(above);
        let mut kept = 0usize;
        self.by_key.retain(|_, by_height| {
            by_height.retain(|_, ranges| {
                ranges.retain(|&start, seg| {
                    let score = (seg.work, seg.end.abs_diff(start));
                    let keep = if score > threshold {
                        true
                    } else if score == threshold && equal_budget > 0 {
                        equal_budget -= 1;
                        true
                    } else {
                        false
                    };
                    if keep {
                        kept += 1;
                    }
                    keep
                });
                !ranges.is_empty()
            });
            !by_height.is_empty()
        });
        self.intervals = kept;
    }

    fn remember(
        &mut self,
        key: Constraints<N>,
        height: usize,
        mut start: i64,
        mut end: i64,
        mut work: u64,
    ) {
        if start > end {
            return;
        }
        if self.intervals >= self.max_intervals {
            self.evict_half();
        }
        let ranges = self
            .by_key
            .entry(key)
            .or_default()
            .entry(height)
            .or_default();
        if let Some(next_start) = end.checked_add(1)
            && let Some(right) = ranges.remove(&next_start)
        {
            self.intervals -= 1;
            end = right.end;
            work = work.max(right.work);
        }
        while let Some((&l, &seg)) = ranges.range(..=end).next_back() {
            if seg.end.checked_add(1).is_some_and(|next| next < start) {
                break;
            }
            if l <= start && seg.end >= end {
                if work > seg.work
                    && let Some(entry) = ranges.get_mut(&l)
                {
                    entry.work = work;
                }
                return;
            }
            ranges.remove(&l);
            self.intervals -= 1;
            start = start.min(l);
            end = end.max(seg.end);
            work = work.max(seg.work);
        }
        ranges.insert(start, Segment { end, height, work });
        self.intervals += 1;
    }
}

struct Proofs<N> {
    // Disjoint piecewise-constant tight intervals `[start, end] -> (height, work)`.
    // Tighter height bounds overwrite looser ones on overlapping sub-intervals,
    // and adjacent equal-height intervals coalesce.
    exact: IntervalMap<N>,
    // Conservative upper-bound envelopes bucketed by height so multi-segment
    // walks with alternating or fragmented heights coalesce cleanly in O(1).
    envelopes: EnvelopeMap<N>,
    // Per-node existence and `is_project` intervals for `Document`/`Project`
    // placements so note/thread checks avoid repeated folder lookups.
    nodes: BTreeMap<N, BTreeMap<i64, (i64, bool)>>,
    node_intervals: usize,
}

impl<N> Default for Proofs<N> {
    fn default() -> Self {
        Self::with_caps(MAX_KEYS_PER_PARTITION, MAX_KEYS_PER_PARTITION / 4)
    }
}

impl<N> Proofs<N> {
    fn with_caps(exact_cap: usize, envelope_cap: usize) -> Self {
        Self {
            exact: IntervalMap::new(exact_cap),
            envelopes: EnvelopeMap::new(envelope_cap),
            nodes: BTreeMap::new(),
            node_intervals: 0,
        }
    }
}

impl<N: Ord + Clone> Proofs<N> {
    fn node_at(&self, node: &N, at: i64) -> Option<bool> {
        let ranges = self.nodes.get(node)?;
        let (_, &(end, project)) = ranges.range(..=at).next_back()?;
        (end >= at).then_some(project)
    }

    fn remember_node(&mut self, node: N, mut start: i64, mut end: i64, project: bool) {
        if start > end {
            return;
        }
        const MAX_NODE_INTERVALS: usize = MAX_KEYS_PER_PARTITION / 4;
        if self.node_intervals >= MAX_NODE_INTERVALS {
            self.evict_half_nodes(MAX_NODE_INTERVALS / 2);
        }
        let ranges = self.nodes.entry(node).or_default();
        if let Some(next_start) = end.checked_add(1)
            && let Some(&(r_end, r_proj)) = ranges.get(&next_start)
            && r_proj == project
        {
            ranges.remove(&next_start);
            self.node_intervals -= 1;
            end = r_end;
        }
        while let Some((&left, &(right, existing_project))) = ranges.range(..=end).next_back() {
            if right.checked_add(1).is_some_and(|next| next < start) {
                break;
            }
            if existing_project != project {
                if right < start {
                    break;
                }
                return;
            }
            if left <= start && right >= end {
                return;
            }
            ranges.remove(&left);
            self.node_intervals -= 1;
            start = start.min(left);
            end = end.max(right);
        }
        ranges.insert(start, (end, project));
        self.node_intervals += 1;
    }

    fn evict_half_nodes(&mut self, target: usize) {
        let mut spans: Vec<u64> = Vec::with_capacity(self.node_intervals);
        for ranges in self.nodes.values() {
            for (&start, &(end, _)) in ranges {
                spans.push(end.abs_diff(start));
            }
        }
        if spans.is_empty() {
            return;
        }
        let mid = spans.len() / 2;
        let (_, &mut threshold, _) = spans.select_nth_unstable(mid);
        let above = spans.iter().filter(|&&s| s > threshold).count();
        let mut equal_budget = target.saturating_sub(above);
        let mut kept = 0usize;
        self.nodes.retain(|_, ranges| {
            ranges.retain(|&start, &mut (end, _)| {
                let span = end.abs_diff(start);
                let keep = if span > threshold {
                    true
                } else if span == threshold && equal_budget > 0 {
                    equal_budget -= 1;
                    true
                } else {
                    false
                };
                if keep {
                    kept += 1;
                }
                keep
            });
            !ranges.is_empty()
        });
        self.node_intervals = kept;
    }

    fn covered(&self, key: &Constraints<N>, at: i64, height: usize) -> Option<(usize, i64, i64)> {
        let exact = self.exact.covered(key, at, height);
        let env = self.envelopes.covered(key, at, height);
        match (exact, env) {
            (Some(a), Some(b)) => Some(if b.2 > a.2 { b } else { a }),
            (a, b) => a.or(b),
        }
    }

    fn remember(&mut self, key: Constraints<N>, height: usize, start: i64, end: i64, work: u64) {
        self.exact.remember(key, height, start, end, work);
    }

    fn remember_envelope(
        &mut self,
        key: Constraints<N>,
        height: usize,
        start: i64,
        end: i64,
        work: u64,
    ) {
        self.envelopes.remember(key, height, start, end, work);
    }
}

struct HistoricalWalk<N> {
    key: Constraints<N>,
    cut: i64,
    through: i64,
    edge_start: i64,
    edge_end: i64,
    first_from: Option<i64>,
    height: usize,
    work: u64,
    segments: usize,
}

impl<N> HistoricalWalk<N> {
    fn parent(edge: Edge<N>, cut: i64, through: i64, project_below: bool) -> Option<Self> {
        Some(Self {
            key: (
                edge.parent?,
                project_below || edge.project,
                edge.name == FolderName::ProjectAbilities,
            ),
            cut,
            through,
            edge_start: cut,
            edge_end: i64::MAX,
            first_from: None,
            height: 0,
            work: 0,
            segments: 0,
        })
    }
}

// Verify the full lifetime of the starting edge. Split at ancestor changes,
// retaining per-segment tight proofs and propagating maximal intervals back to
// each edge's start so reverse-ordered scans reuse prior ancestor walks.
fn verify_path<N: Ord + Clone>(
    node: &N,
    cut: i64,
    placement: Placement,
    cache: &mut Proofs<N>,
    cancellation: &Cancellation,
    mut lookup: impl FnMut(&N, i64) -> Result<(Edge<N>, i64, i64), PortError>,
) -> Result<(), PortError> {
    check_cancelled(cancellation)?;
    if placement != Placement::Folder {
        if let Some(project) = cache.node_at(node, cut) {
            return placement.check(project);
        }
        let (edge, edge_start, edge_end) = lookup(node, cut)?;
        cache.remember_node(node.clone(), edge_start, edge_end, edge.project);
        return placement.check(edge.project);
    }
    let (edge, _edge_start, edge_end) = lookup(node, cut)?;
    let Some(parent) = HistoricalWalk::parent(edge, cut, edge_end, false) else {
        return Ok(());
    };
    let mut stack = vec![parent];
    loop {
        check_cancelled(cancellation)?;
        let depth = stack.len();
        if depth > MAX_FOLDER_DEPTH {
            return Err(invalid_history());
        }
        let current = stack.last_mut().expect("nonempty path");
        let (mut seg_from, mut seg_to, mut seg_height, mut seg_work, mut from_cache);
        if let Some((height, cov_start, cov_end)) =
            cache.covered(&current.key, current.cut, MAX_FOLDER_DEPTH - depth)
        {
            seg_from = cov_start;
            seg_to = cov_end;
            seg_height = height;
            seg_work = 1;
            from_cache = true;
        } else {
            let (edge, edge_start, edge_end) = lookup(&current.key.0, current.cut)?;
            if current.key.1 && edge.name != FolderName::Ordinary
                || current.key.2 && edge.parent.is_none() && !edge.project
            {
                return Err(invalid_history());
            }
            current.edge_start = edge_start;
            current.edge_end = edge_end;
            if let Some(parent) = HistoricalWalk::parent(
                edge,
                current.cut,
                edge_end.min(current.through),
                current.key.1,
            ) {
                stack.push(parent);
                continue;
            }
            seg_from = edge_start;
            seg_to = edge_end;
            seg_height = 0;
            seg_work = 1;
            from_cache = false;
        }
        loop {
            let current = stack.last_mut().expect("nonempty path");
            if !from_cache {
                cache.remember(current.key.clone(), seg_height, seg_from, seg_to, seg_work);
            }
            current.first_from.get_or_insert(seg_from);
            current.height = current.height.max(seg_height);
            current.work = current.work.saturating_add(seg_work);
            current.segments += 1;
            if seg_to < current.through {
                current.cut = seg_to + 1;
                break;
            }
            let done = stack.pop().expect("verified ancestor");
            let done_from = done.first_from.expect("at least one segment");
            if done.segments > 1 {
                cache.remember_envelope(done.key, done.height, done_from, seg_to, done.work);
            }
            let Some(child) = stack.last_mut() else {
                return Ok(());
            };
            seg_from = child.edge_start.max(done_from);
            seg_to = seg_to.min(child.edge_end);
            seg_height = done.height + 1;
            seg_work = done.work.saturating_add(1);
            from_cache = false;
        }
    }
}

#[derive(Default)]
pub(super) struct Coverage {
    space: String,
    last: Proofs<FolderId>,
}

pub(super) fn check_parent_chain(
    parent_at: &mut rusqlite::Statement<'_>,
    space: &str,
    start: &str,
    cut: i64,
    placement: Placement,
    coverage: &mut Coverage,
    cancellation: &Cancellation,
) -> Result<(), PortError> {
    if space != coverage.space {
        coverage.last = Proofs::default();
        space.clone_into(&mut coverage.space);
    }
    let start = FolderId::parse(start).map_err(|_| invalid_history())?;
    verify_path(
        &start,
        cut,
        placement,
        &mut coverage.last,
        cancellation,
        |node, at| {
            let mut rows = parent_at
                .query(params![space, node.as_str(), at])
                .map_err(sql_error)?;
            let row = rows
                .next()
                .map_err(sql_error)?
                .ok_or_else(invalid_history)?;
            let raw = row
                .get_ref(0)
                .map_err(sql_error)?
                .as_blob()
                .map_err(|_| invalid_history())?;
            let RevisionMetadataPayload::Folder(folder) = metadata("folder", node.as_str(), raw)?
            else {
                return Err(invalid_history());
            };
            let edge_start: i64 = row.get(1).map_err(sql_error)?;
            let next: Option<i64> = row.get(2).map_err(sql_error)?;
            Ok((
                Edge::new(&folder, Clone::clone),
                edge_start,
                next.map_or(i64::MAX, |n| n - 1),
            ))
        },
    )
}

// PostgreSQL spool rows are unordered. Index only hashed folder identities,
// structural flags and sequence numbers, never paths or payloads. The unnamed
// database can spill pages, and SQLite removes it when verification ends.
pub(in crate::db_integrity) struct VerifiedHistoryIndex {
    db: Option<Connection>,
    compacted: bool,
}

#[derive(Default)]
pub(in crate::db_integrity) struct HistoricalParents {
    index: Option<Connection>,
    requests: Vec<(i64, Key, Placement)>,
    complete: bool,
    compacted: bool,
}

impl HistoricalParents {
    fn record(&mut self, node: Key, order: (i64, i64), edge: Edge<Key>) -> Result<(), PortError> {
        if self.index.is_none() {
            let db = Connection::open("").map_err(sql_error)?;
            db.execute_batch(
                "BEGIN;
              CREATE TABLE edges(node BLOB, cut INTEGER, seq INTEGER, parent BLOB,
                project INTEGER, reserved INTEGER, project_abilities INTEGER,
                PRIMARY KEY(node,cut,seq)) WITHOUT ROWID;",
            )
            .map_err(sql_error)?;
            self.index = Some(db);
        }
        let db = self.index.as_ref().expect("initialized history");
        db.prepare_cached("INSERT INTO edges VALUES (?1,?2,?3,?4,?5,?6,?7)")
            .map_err(sql_error)?
            .execute(params![
                node,
                order.0,
                order.1,
                edge.parent,
                edge.project,
                edge.name != FolderName::Ordinary,
                edge.name == FolderName::ProjectAbilities
            ])
            .map_err(sql_error)?;
        Ok(())
    }

    pub(super) fn observe(
        &mut self,
        space: &str,
        order: (i64, i64),
        folder: &FolderRevisionMetadata,
    ) -> Result<(), PortError> {
        if !self.complete {
            self.record(
                node_key(space, folder.folder_id.as_str()),
                order,
                Edge::new(folder, |id| node_key(space, id.as_str())),
            )?;
        }
        Ok(())
    }

    pub(super) fn require(&mut self, space: &str, folder: &str, cut: i64, placement: Placement) {
        self.requests
            .push((cut, node_key(space, folder), placement));
    }

    pub(super) fn is_complete(&self) -> bool {
        self.complete
    }

    pub(in crate::db_integrity) fn mark_complete(&mut self) {
        self.complete = true;
    }

    pub(in crate::db_integrity) fn pending(&self) -> usize {
        self.requests.len()
    }

    pub(in crate::db_integrity) fn verified_index(&mut self) -> Option<VerifiedHistoryIndex> {
        self.complete.then(|| VerifiedHistoryIndex {
            db: self.index.take(),
            compacted: self.compacted,
        })
    }

    pub(in crate::db_integrity) fn reuse(&mut self, index: Option<VerifiedHistoryIndex>) {
        if let Some(verified) = index {
            self.complete = true;
            self.index = verified.db;
            self.compacted = verified.compacted;
        } else {
            self.complete = false;
            self.index = None;
            self.compacted = false;
        }
    }

    pub(in crate::db_integrity) fn verify(
        &mut self,
        cancellation: &Cancellation,
    ) -> Result<(), PortError> {
        self.complete = true;
        if !self.compacted
            && let Some(db) = self.index.as_ref()
        {
            check_cancelled(cancellation)?;
            db.execute_batch(
                "DELETE FROM edges WHERE (node, cut, seq) IN (
                    SELECT node, cut, seq FROM (
                        SELECT node, cut, seq,
                               ROW_NUMBER() OVER (PARTITION BY node, cut ORDER BY seq DESC) AS rn
                        FROM edges
                    ) WHERE rn > 1
                 );
                 DELETE FROM edges WHERE (node, cut, seq) IN (
                    SELECT node, cut, seq FROM (
                        SELECT node, cut, seq, parent, project, reserved, project_abilities,
                               LAG(parent) OVER (PARTITION BY node ORDER BY cut) AS prev_parent,
                               LAG(project) OVER (PARTITION BY node ORDER BY cut) AS prev_project,
                               LAG(reserved) OVER (PARTITION BY node ORDER BY cut) AS prev_reserved,
                               LAG(project_abilities) OVER (PARTITION BY node ORDER BY cut) AS prev_pa,
                               ROW_NUMBER() OVER (PARTITION BY node ORDER BY cut) AS rn
                        FROM edges
                    ) WHERE rn > 1
                      AND parent IS prev_parent
                      AND project = prev_project
                      AND reserved = prev_reserved
                      AND project_abilities = prev_pa
                 );",
            )
            .map_err(sql_error)?;
            self.compacted = true;
        }
        if self.requests.is_empty() {
            return Ok(());
        }
        let db = self.index.as_ref().ok_or_else(invalid_history)?;
        let mut stmt = db
            .prepare(
                "SELECT parent,project,reserved,project_abilities,cut,
                (SELECT min(cut) FROM edges WHERE node=?1 AND cut>?2)
             FROM edges WHERE node=?1 AND cut<=?2 ORDER BY cut DESC,seq DESC LIMIT 1",
            )
            .map_err(sql_error)?;
        let mut cache = Proofs::default();
        self.requests.sort_unstable();
        for (cut, node, placement) in self.requests.drain(..) {
            verify_path(
                &node,
                cut,
                placement,
                &mut cache,
                cancellation,
                |node, at| {
                    let mut rows = stmt.query(params![node, at]).map_err(sql_error)?;
                    let row = rows
                        .next()
                        .map_err(sql_error)?
                        .ok_or_else(invalid_history)?;
                    let name = if row.get(3).map_err(sql_error)? {
                        FolderName::ProjectAbilities
                    } else if row.get(2).map_err(sql_error)? {
                        FolderName::Abilities
                    } else {
                        FolderName::Ordinary
                    };
                    let edge = Edge {
                        parent: row.get(0).map_err(sql_error)?,
                        project: row.get(1).map_err(sql_error)?,
                        name,
                    };
                    let edge_start: i64 = row.get(4).map_err(sql_error)?;
                    let next: Option<i64> = row.get(5).map_err(sql_error)?;
                    Ok((edge, edge_start, next.map_or(i64::MAX, |n| n - 1)))
                },
            )?;
        }
        Ok(())
    }
}

// Spaces precede folders and folders precede notes in the spool. Within
// folder_heads, children can precede their parents.
#[derive(Clone, Copy)]
struct SpaceFacts {
    root: Key,
    identity: SpaceIdentity,
}

fn node_key(space: &str, folder: &str) -> Key {
    key(&[space, "folder_tree", folder])
}

#[derive(Clone, Copy)]
struct Ancestor {
    // None marks a direct child of the already verified Space root.
    parent: Option<Key>,
    reserved: bool,
    non_purged_project: bool,
}

#[derive(Clone, Copy)]
struct Walk {
    remaining: u16,
    project_below: bool,
    excess_skills: bool,
}

impl Walk {
    fn queue(self, queue: &mut BTreeMap<Key, Self>, folder: Key) {
        queue
            .entry(folder)
            .and_modify(|walk| {
                walk.remaining = walk.remaining.min(self.remaining);
                walk.project_below |= self.project_below;
                walk.excess_skills |= self.excess_skills;
            })
            .or_insert(self);
    }

    fn advance(mut self, node: Ancestor) -> Result<Self, PortError> {
        if self.remaining == 0
            || self.project_below && node.reserved
            || self.excess_skills && node.non_purged_project
        {
            return Err(invalid_history());
        }
        self.remaining -= 1;
        // Only the immediate owner determines whether this is an ability folder.
        self.excess_skills = false;
        Ok(self)
    }
}

struct AbilityDirectory {
    parent: Option<Key>,
    active_skills: usize,
}

pub(in crate::db_integrity) struct FolderTree {
    spaces: BTreeMap<Key, SpaceFacts>,
    known_parents: BTreeMap<Key, Ancestor>,
    pub(in crate::db_integrity) known_complete: bool,
    frontier: BTreeMap<Key, Walk>,
    next_frontier: BTreeMap<Key, Walk>,
    abilities: BTreeMap<Key, AbilityDirectory>,
}

impl Default for FolderTree {
    fn default() -> Self {
        Self {
            spaces: BTreeMap::new(),
            known_parents: BTreeMap::new(),
            known_complete: true,
            frontier: BTreeMap::new(),
            next_frontier: BTreeMap::new(),
            abilities: BTreeMap::new(),
        }
    }
}

impl FolderTree {
    pub(in crate::db_integrity) fn register_space(
        &mut self,
        space: &str,
        root: &str,
        identity: SpaceIdentity,
    ) {
        // The outer Space cut bounds this map to MAX_BACKUP_SPACES.
        self.spaces.insert(
            key(&[space]),
            SpaceFacts {
                root: node_key(space, root),
                identity,
            },
        );
    }

    pub(super) fn is_root(&self, space: &str, owner: &str) -> Result<bool, PortError> {
        Ok(self.space(space)?.root == node_key(space, owner))
    }

    fn space(&self, space: &str) -> Result<SpaceFacts, PortError> {
        self.spaces
            .get(&key(&[space]))
            .copied()
            .ok_or_else(invalid_history)
    }

    pub(super) fn check_revision(
        &self,
        space: &str,
        value: &RevisionMetadataPayload,
        visibility_seq: i64,
        space_seq: i64,
        has_parent_rev: bool,
    ) -> Result<(), PortError> {
        match value {
            RevisionMetadataPayload::Folder(f) => {
                let info = self.space(space)?;
                check_folder_revision(
                    f,
                    node_key(space, f.folder_id.as_str()) == info.root,
                    info.identity == SpaceIdentity::Instance,
                    visibility_seq,
                    space_seq,
                    has_parent_rev,
                )
            }
            RevisionMetadataPayload::Note(n) => {
                let info = self.space(space)?;
                check_note_revision(
                    n,
                    space,
                    node_key(space, n.parent_folder_id.as_str()) == info.root,
                    info.identity,
                )
            }
            _ => Ok(()),
        }
    }

    pub(in crate::db_integrity) fn pending(&self) -> usize {
        self.frontier.len() + self.next_frontier.len()
    }

    pub(super) fn partition_keys(&self) -> usize {
        self.pending() + self.abilities.len()
    }

    pub(in crate::db_integrity) fn frontier_empty(&self) -> bool {
        self.frontier.is_empty()
    }

    pub(super) fn resolve_in_memory(&mut self) -> Result<(), PortError> {
        self.abilities.clear();
        if !self.known_complete {
            return Ok(());
        }
        let frontier = std::mem::take(&mut self.frontier);
        for (mut ancestor, mut walk) in frontier {
            loop {
                let node = *self
                    .known_parents
                    .get(&ancestor)
                    .ok_or_else(invalid_history)?;
                walk = walk.advance(node)?;
                let Some(next) = node.parent else { break };
                ancestor = next;
            }
        }
        self.known_parents.clear();
        Ok(())
    }

    pub(in crate::db_integrity) fn finish_replay_pass(&mut self) -> Result<(), PortError> {
        if !self.frontier_empty() {
            return Err(invalid_history());
        }
        self.frontier = std::mem::take(&mut self.next_frontier);
        Ok(())
    }

    fn observe_skill(&mut self, space: &str, parent: &str) -> Result<(), PortError> {
        let Some(dir) = self
            .abilities
            .get_mut(&key(&[space, "ability_dir", parent]))
        else {
            return Ok(());
        };
        dir.active_skills += 1;
        if dir.active_skills == MAX_ABILITIES_PER_FOLDER + 1 {
            // Both directories at the root are structural. Elsewhere a
            // similarly named folder is structural only inside a project.
            let parent = dir.parent.ok_or_else(invalid_history)?;
            Walk {
                remaining: (MAX_FOLDER_DEPTH - 1) as u16,
                project_below: false,
                excess_skills: true,
            }
            .queue(&mut self.frontier, parent);
        }
        Ok(())
    }
}

/// A single view of the current folder head for both spool passes.
struct Folder<'a> {
    space: &'a str,
    id: &'a str,
    parent: Option<&'a str>,
    root: bool,
    project: bool,
    lifecycle: &'a str,
    name: FolderName,
}

impl<'a> Folder<'a> {
    fn read(r: SpoolRow<'a>) -> Result<Self, PortError> {
        Ok(Self {
            space: r.text(const { col("folder_heads", "space_id") })?,
            id: r.text(const { col("folder_heads", "folder_id") })?,
            parent: r.opt_text(const { col("folder_heads", "parent_folder_id") })?,
            root: r.int(const { col("folder_heads", "is_root") })? == 1,
            project: r.int(const { col("folder_heads", "is_project") })? == 1,
            lifecycle: r.text(const { col("folder_heads", "lifecycle_state") })?,
            name: FolderName::classify(r.text(const { col("folder_heads", "slug_fold") })?),
        })
    }

    fn ancestor(&self, root: Key) -> Result<Ancestor, PortError> {
        let parent = node_key(self.space, self.parent.ok_or_else(invalid_history)?);
        Ok(Ancestor {
            parent: (parent != root).then_some(parent),
            reserved: self.name != FolderName::Ordinary,
            non_purged_project: self.project && self.lifecycle != "purged",
        })
    }
}

impl Partition<'_> {
    pub(in crate::db_integrity) fn observe_folder_tree(
        &mut self,
        row: &[PostgresSpoolValue],
    ) -> Result<(), PortError> {
        let f = Folder::read(SpoolRow(row))?;
        let info = self.history.folders.space(f.space)?;
        let node = node_key(f.space, f.id);
        if f.project {
            if info.identity == SpaceIdentity::Instance || f.name != FolderName::Ordinary {
                return Err(invalid_history());
            }
            if f.lifecycle != "purged" {
                self.domain_key("project_folder", &[f.space, f.id], &[], PRESENT);
            }
        }
        if f.root {
            if f.parent.is_some() || f.lifecycle != "active" || node != info.root {
                return Err(invalid_history());
            }
            return Ok(());
        }
        let ancestor = f.ancestor(info.root)?;
        let root_project_dir = f.name == FolderName::ProjectAbilities && ancestor.parent.is_none();
        if root_project_dir {
            self.domain_key(
                "project_folder",
                &[f.space, f.parent.ok_or_else(invalid_history)?],
                &[],
                REQUIRED,
            );
        }
        if f.lifecycle != "purged" && (f.name == FolderName::Abilities || root_project_dir) {
            let dir = key(&[f.space, "ability_dir", f.id]);
            if self.includes(&dir) {
                self.history.folders.abilities.insert(
                    dir,
                    AbilityDirectory {
                        parent: ancestor.parent,
                        active_skills: 0,
                    },
                );
            }
        }
        let included = self.includes(&node);
        let tree = &mut self.history.folders;
        if tree.known_complete {
            if tree.known_parents.len() < MAX_KEYS_PER_PARTITION {
                tree.known_parents.insert(node, ancestor);
            } else {
                tree.known_complete = false;
                tree.known_parents.clear();
            }
        }
        if included && let Some(parent) = ancestor.parent {
            Walk {
                remaining: (MAX_FOLDER_DEPTH - 1) as u16,
                project_below: f.project,
                excess_skills: false,
            }
            .queue(&mut tree.frontier, parent);
        }
        Ok(())
    }

    pub(in crate::db_integrity) fn folder_replay_row(
        &mut self,
        row: &[PostgresSpoolValue],
    ) -> Result<(), PortError> {
        let r = SpoolRow(row);
        let space = r.text(const { col("folder_heads", "space_id") })?;
        let node = node_key(space, r.text(const { col("folder_heads", "folder_id") })?);
        let tree = &mut self.history.folders;
        let Some(walk) = tree.frontier.remove(&node) else {
            return Ok(());
        };
        let ancestor = Folder::read(r)?.ancestor(tree.space(space)?.root)?;
        let walk = walk.advance(ancestor)?;
        if let Some(parent) = ancestor.parent {
            walk.queue(&mut tree.next_frontier, parent);
        }
        Ok(())
    }

    pub(super) fn project_references(
        &mut self,
        table: &str,
        row: &[PostgresSpoolValue],
    ) -> Result<(), PortError> {
        let r = SpoolRow(row);
        match table {
            "folder_heads" => {
                self.observe_folder_tree(row)?;
                if r.int(const { col("folder_heads", "is_root") })? == 0
                    && r.text(const { col("folder_heads", "lifecycle_state") })? == "active"
                    && let Some(parent) =
                        r.opt_text(const { col("folder_heads", "parent_folder_id") })?
                    && let Some(note_fold) = r
                        .text(const { col("folder_heads", "slug_fold") })?
                        .strip_suffix(".md")
                    && !note_fold.is_empty()
                {
                    let space = r.text(const { col("folder_heads", "space_id") })?;
                    self.domain_key(
                        "portable_sibling",
                        &[space, parent, note_fold],
                        &[],
                        FORBIDDEN,
                    );
                }
            }
            "project_aliases" => {
                check_alias(r.text(const { col("project_aliases", "old_project_slug_fold") })?)?;
                self.domain_key(
                    "project_folder",
                    &[
                        r.text(const { col("project_aliases", "space_id") })?,
                        r.text(const { col("project_aliases", "target_folder_id") })?,
                    ],
                    &[],
                    REQUIRED,
                );
            }
            "note_heads" => {
                let space = r.text(const { col("note_heads", "space_id") })?;
                let parent = r.text(const { col("note_heads", "parent_folder_id") })?;
                let active = r.text(const { col("note_heads", "lifecycle_state") })? == "active";
                if active {
                    let slug_fold = r.text(const { col("note_heads", "slug_fold") })?;
                    self.domain_key(
                        "portable_sibling",
                        &[space, parent, slug_fold],
                        &[],
                        PRESENT,
                    );
                }
                if r.opt_text(const { col("note_heads", "memory_slot_kind") })? == Some("project") {
                    self.domain_key("project_folder", &[space, parent], &[], REQUIRED);
                }
                if r.text(const { col("note_heads", "doc_class") })? == "skill" && active {
                    self.history.folders.observe_skill(space, parent)?;
                }
            }
            _ => {}
        }
        Ok(())
    }
}
