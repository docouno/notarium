//! Project placement, logical aliases and service scopes in a verified cut.
use super::*;
use notarium_canonical::codec::NoteRevisionMetadata;
use notarium_core::ports::{MAX_ABILITIES_PER_FOLDER, MemorySlotBinding, MemoryTarget};
use notarium_syntax::ability::{ABILITIES_FOLDER_SLUG, FolderName, PROJECT_ABILITIES_FOLDER_SLUG};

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
                   t.project_blocked OR c.slug_fold IN (?2,?3,'.notarium'), c.is_project, t.root_project
            FROM tree t
            JOIN folder_heads c ON c.space_id=t.space_id AND c.parent_folder_id=t.folder_id
            WHERE t.depth < ?1
              AND (t.depth<>0 OR c.slug_fold<>?3 OR t.root_project=1)
        )
        SELECT (SELECT count(*) FROM tree WHERE is_project=0 OR NOT project_blocked)
                <> (SELECT count(*) FROM folder_heads)
            OR EXISTS (SELECT 1 FROM folder_heads
                       WHERE typeof(is_root)<>'integer' OR typeof(is_project)<>'integer'
                          OR typeof(project_archived)<>'integer')",
        params![MAX_FOLDER_DEPTH as i64, ABILITIES_FOLDER_SLUG, PROJECT_ABILITIES_FOLDER_SLUG],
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
            WHERE d.lifecycle_state='active' AND p.lifecycle_state='active'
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

// Propagate the interval of a revision to its parent, splitting only
// where the parent changes. Siblings with the same requirements can
// share the entire suffix, even if an ancestor moves many times.
#[derive(Clone)]
struct HistoricalWalk<N> {
    node: N,
    cut: i64,
    through: i64,
    depth: usize,
    project_below: bool,
    project_abilities: bool,
}

impl<N> HistoricalWalk<N> {
    fn new(node: N, cut: i64) -> Self {
        Self {
            node,
            cut,
            through: i64::MAX,
            depth: 0,
            project_below: false,
            project_abilities: false,
        }
    }

    fn step(&self, edge: Edge<N>, through: i64) -> Result<Option<Self>, PortError> {
        if self.project_below && edge.name != FolderName::Ordinary {
            return Err(invalid_history());
        }
        let Some(node) = edge.parent else {
            if self.project_abilities && !edge.project {
                return Err(invalid_history());
            }
            return Ok(None);
        };
        if self.depth >= MAX_FOLDER_DEPTH {
            return Err(invalid_history());
        }
        Ok(Some(Self {
            node,
            cut: self.cut,
            through,
            depth: self.depth + 1,
            project_below: self.project_below || edge.project,
            project_abilities: edge.name == FolderName::ProjectAbilities,
        }))
    }

    fn end(&self, next: Option<i64>) -> i64 {
        next.map_or(self.through, |next| self.through.min(next - 1))
    }
}

#[derive(Default)]
pub(super) struct Coverage {
    space: String,
    last: BTreeMap<(FolderId, usize, bool, bool), (i64, i64)>,
}

impl Coverage {
    fn covered(&mut self, walk: &mut HistoricalWalk<FolderId>) -> bool {
        let key = (
            walk.node.clone(),
            walk.depth,
            walk.project_below,
            walk.project_abilities,
        );
        if self.last.len() == MAX_KEYS_PER_PARTITION {
            self.last.clear();
        }
        let range = self.last.entry(key).or_insert((0, -1));
        if range.0 <= walk.cut && range.1 >= walk.through {
            return true;
        }
        let (start, end) = (walk.cut, walk.through);
        if range.0 <= start && start <= range.1 {
            walk.cut = range.1 + 1;
            range.1 = end;
        } else if start < range.0 && range.0 <= end && end <= range.1 {
            walk.through = range.0 - 1;
            range.0 = start;
        } else {
            *range = (start, end);
        }
        false
    }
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
        coverage.last.clear();
        space.clone_into(&mut coverage.space);
    }
    let mut pending = vec![(
        HistoricalWalk::new(FolderId::parse(start).map_err(|_| invalid_history())?, cut),
        false,
    )];
    while let Some((mut walk, resumed)) = pending.pop() {
        check_cancelled(cancellation)?;
        if walk.depth != 0 && !resumed && coverage.covered(&mut walk) {
            continue;
        }
        let mut rows = parent_at
            .query(params![space, walk.node.as_str(), walk.cut])
            .map_err(sql_error)?;
        let row = rows
            .next()
            .map_err(sql_error)?
            .ok_or_else(invalid_history)?;
        if placement == Placement::Document {
            return Ok(());
        }
        let raw = row
            .get_ref(0)
            .map_err(sql_error)?
            .as_blob()
            .map_err(|_| invalid_history())?;
        let RevisionMetadataPayload::Folder(folder) = metadata("folder", walk.node.as_str(), raw)?
        else {
            return Err(invalid_history());
        };
        if placement == Placement::Project {
            return placement.check(folder.is_project);
        }
        let through = walk.end(row.get(1).map_err(sql_error)?);
        let parent = walk.step(Edge::new(&folder, Clone::clone), through)?;
        if walk.depth != 0 && through < walk.through {
            walk.cut = through + 1;
            pending.push((walk, true));
        }
        if let Some(parent) = parent {
            pending.push((parent, false));
        }
    }
    Ok(())
}

type Position = (i64, i64);
type ParentAt = (Position, Edge<Key>);

#[derive(Default, Clone, Copy)]
struct Window {
    at: Option<ParentAt>,
    next: Option<i64>,
    through: i64,
}

// Split large histories into bounded batches, not one spool pass per edge.
// Each extra split can add at most one waiting interval per ancestor level.
const EXTRA_EDGES: usize = 2048;

fn coalesce(walks: &mut Vec<HistoricalWalk<Key>>) {
    let group = |w: &HistoricalWalk<Key>| (w.node, w.project_below, w.project_abilities);
    walks.sort_unstable_by_key(|w| (group(w), w.cut));
    walks.dedup_by(|b, a| {
        if group(a) != group(b) || a.through.saturating_add(1) < b.cut {
            return false;
        }
        a.through = a.through.max(b.through);
        true
    });
}

#[derive(Default)]
pub(in crate::db_integrity) struct HistoricalParents {
    // At most one walk per partitioned sequence, even for long histories.
    walks: Vec<HistoricalWalk<Key>>,
    deferred: Vec<Vec<HistoricalWalk<Key>>>,
    documents: BTreeSet<(Key, i64, Placement)>,
    changes: BTreeMap<(Key, i64), ParentAt>,
    omitted: Option<(Key, i64)>,
    known: BTreeMap<(Key, Position), Edge<Key>>,
    buckets: BTreeMap<(Key, i64), Window>,
    overflow: bool,
}

impl HistoricalParents {
    pub(super) fn observe(
        &mut self,
        space: &str,
        order: Position,
        folder: &FolderRevisionMetadata,
    ) {
        if !self.overflow {
            if self.known.len() < MAX_KEYS_PER_PARTITION {
                self.known.insert(
                    (node_key(space, folder.folder_id.as_str()), order),
                    Edge::new(folder, |id| node_key(space, id.as_str())),
                );
            } else {
                self.overflow = true;
                self.known.clear();
            }
        }
    }

    pub(super) fn require(&mut self, space: &str, folder: &str, cut: i64, placement: Placement) {
        let node = node_key(space, folder);
        if placement == Placement::Folder {
            self.walks.push(HistoricalWalk::new(node, cut));
        } else {
            self.documents.insert((node, cut, placement));
        }
    }

    pub(in crate::db_integrity) fn pending(&self) -> usize {
        self.walks.len() + self.documents.len()
    }

    pub(in crate::db_integrity) fn prepare_scan(&mut self) -> bool {
        if self.overflow {
            self.buckets.clear();
            self.omitted = None;
            self.changes.clear();
            for w in &self.walks {
                let b = self.buckets.entry((w.node, w.cut)).or_default();
                if w.depth != 0 {
                    b.through = b.through.max(w.through);
                }
            }
            for &(node, cut, _) in &self.documents {
                self.buckets.entry((node, cut)).or_default();
            }
            let mut last = None;
            let mut through = 0;
            for (&(node, _), window) in &mut self.buckets {
                if last.replace(node) != Some(node) {
                    through = 0;
                }
                through = through.max(window.through);
                window.through = through;
            }
        }
        self.overflow
    }

    fn record(&mut self, node: Key, order: Position, edge: Edge<Key>) {
        // For unordered input keep one candidate on either side of each
        // requested cut. Prefix maxima and suffix minima fill the gaps.
        if let Some((_, window)) = self
            .buckets
            .range_mut((node, order.0)..=(node, i64::MAX))
            .next()
            && window.at.is_none_or(|(pos, _)| pos < order)
        {
            window.at = Some((order, edge));
        }
        if let Some((_, window)) = self
            .buckets
            .range_mut((node, i64::MIN)..(node, order.0))
            .next_back()
        {
            if window.next.is_none_or(|next| order.0 < next) {
                window.next = Some(order.0);
            }
            // Also collect interior boundaries of the requested intervals.
            // Keep the first keys in sorted order regardless of spool order.
            let k = (node, order.0);
            if order.0 <= window.through && self.omitted.is_none_or(|end| k < end) {
                let change = self.changes.entry(k).or_insert((order, edge));
                if order > change.0 {
                    *change = (order, edge);
                }
                if self.changes.len() > EXTRA_EDGES {
                    self.omitted = self.changes.pop_last().map(|(key, _)| key);
                }
            }
        }
    }

    pub(in crate::db_integrity) fn advance(&mut self) -> Result<(), PortError> {
        let mut previous = None;
        let mut best = None;
        for (&(node, _), window) in &mut self.buckets {
            if previous.replace(node) != Some(node) || window.at.is_some() {
                best = window.at;
            }
            window.at = best;
        }
        let mut previous = None;
        let mut next = None;
        for (&(node, _), window) in self.buckets.iter_mut().rev() {
            if previous.replace(node) != Some(node) || window.next.is_some() {
                next = window.next;
            }
            window.next = next;
        }
        let mut following = self.omitted;
        for (&(node, cut), &at) in self.changes.iter().rev() {
            self.buckets.entry((node, cut)).or_insert(Window {
                at: Some(at),
                next: following.filter(|(id, _)| *id == node).map(|(_, cut)| cut),
                through: 0,
            });
            following = Some((node, cut));
        }
        let lookup = |node: Key, cut: i64| -> Result<_, PortError> {
            if self.overflow {
                let w = self.buckets.get(&(node, cut)).ok_or_else(invalid_history)?;
                return Ok((w.at.ok_or_else(invalid_history)?.1, w.next));
            }
            let edge = *self
                .known
                .range((node, (i64::MIN, i64::MIN))..=(node, (cut, i64::MAX)))
                .next_back()
                .ok_or_else(invalid_history)?
                .1;
            let next = cut.checked_add(1).and_then(|after| {
                self.known
                    .range((node, (after, i64::MIN))..=(node, (i64::MAX, i64::MAX)))
                    .next()
                    .map(|((_, pos), _)| pos.0)
            });
            Ok((edge, next))
        };
        for (node, cut, placement) in std::mem::take(&mut self.documents) {
            placement.check(lookup(node, cut)?.0.project)?;
        }
        let mut parents = Vec::new();
        let mut deferred = Vec::new();
        let mut splits = 0;
        let mut work = std::mem::take(&mut self.walks).into_iter();
        while let Some(mut walk) = work.next() {
            loop {
                let (edge, next) = lookup(walk.node, walk.cut)?;
                let through = walk.end(next);
                parents.extend(walk.step(edge, through)?);
                if walk.depth == 0 || through == walk.through {
                    break;
                }
                splits += 1;
                walk.cut = through + 1;
                if splits == EXTRA_EDGES
                    || self.overflow && !self.buckets.contains_key(&(walk.node, walk.cut))
                {
                    deferred.push(walk);
                    break;
                }
            }
            if splits == EXTRA_EDGES {
                deferred.extend(work);
                break;
            }
        }
        if !deferred.is_empty() {
            self.deferred.push(deferred);
        }
        coalesce(&mut parents);
        self.walks = parents;
        if self.walks.is_empty() {
            self.walks = self.deferred.pop().unwrap_or_default();
        }
        Ok(())
    }
}

impl Partition<'_> {
    pub(in crate::db_integrity) fn replay_ancestry(
        &mut self,
        row: &[PostgresSpoolValue],
    ) -> Result<(), PortError> {
        let r = SpoolRow(row);
        if r.text(const { col("revisions", "entity_type") })? != "folder" {
            return Ok(());
        }
        let space = r.text(const { col("revisions", "space_id") })?;
        let owner = r.text(const { col("revisions", "entity_key") })?;
        let order = (
            r.int(const { col("revisions", "visibility_seq") })?,
            r.int(const { col("revisions", "space_seq") })?,
        );
        let RevisionMetadataPayload::Folder(folder) = metadata(
            "folder",
            owner,
            r.bytes(const { col("revisions", "metadata_msgpack") })?,
        )?
        else {
            return Err(invalid_history());
        };
        self.history.ancestry.record(
            node_key(space, owner),
            order,
            Edge::new(&folder, |id| node_key(space, id.as_str())),
        );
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
    active_project: bool,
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
            || self.excess_skills && node.active_project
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
            active_project: self.project && self.lifecycle == "active",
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
        if f.lifecycle == "active" && (f.name == FolderName::Abilities || root_project_dir) {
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
            "folder_heads" => self.observe_folder_tree(row)?,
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
                if r.opt_text(const { col("note_heads", "memory_slot_kind") })? == Some("project") {
                    self.domain_key("project_folder", &[space, parent], &[], REQUIRED);
                }
                if r.text(const { col("note_heads", "doc_class") })? == "skill"
                    && r.text(const { col("note_heads", "lifecycle_state") })? == "active"
                {
                    self.history.folders.observe_skill(space, parent)?;
                }
            }
            _ => {}
        }
        Ok(())
    }
}
