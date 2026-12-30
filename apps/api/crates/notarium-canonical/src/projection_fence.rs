//! Current canonical visibility for retained and asynchronously built read cuts.

mod source;

#[cfg(feature = "test-support")]
mod census;
#[cfg(feature = "test-support")]
pub use census::FenceCensusFixture;
pub(crate) use source::ensure_postgres_owner_table;

use std::{
    collections::{BTreeMap, HashMap, VecDeque},
    mem::size_of,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

use notarium_core::{
    DomainError,
    auth::{ResourceFacts, Space, SpaceLifecycle},
    classes::DocClass,
    error::{PortError, ValidationReason},
    ids::{
        ChatThreadId, FolderId, HistoryIncarnation, LeaseEpoch, NoteId, ProjectionGeneration,
        SpaceId, SpaceSeq, ThreadEntrySeq,
    },
    model::{HistoryScope, Lifecycle},
    ports::{CallBudget, MaintenanceContext, NotePlacementFilter, ServicePurpose, SpaceContext},
};
use tokio::sync::{OwnedRwLockReadGuard, OwnedRwLockWriteGuard, RwLock};

use crate::{
    CanonicalStore,
    domain::common::MAX_FOLDER_DEPTH,
    runtime::{SpaceRecord, SqlDriverState},
};

use self::source::{DeltaNoteRow, FolderRow, NoteRow};

const MAX_PRIVATE_BYTES: usize = 8 * 1024 * 1024;
const MAX_DELTA_NOTES: usize = 16_384;
const MAX_TRACKED_CHANGES: usize = 4_096;
const PAGE_ROWS: usize = 4_096;
const NO_PARENT: u32 = u32::MAX;
const SLOT_CHUNK: usize = 65_536;
const SPACE_SERVICE: u8 = 0x40;

fn not_ready() -> PortError {
    DomainError::validation(ValidationReason::NotReady).into()
}

/// The immutable note directory belonging to a trusted structural checkpoint.
///
/// A slot must map back to exactly its original identity for the lifetime of
/// the directory. The lookup may use shared file-backed pages.
pub trait LiveDenseLookup: Send + Sync {
    /// The canonical writer lost its admission. Wake the owning publisher even
    /// if rollback means no change notification follows. Must not block or
    /// re-enter the fence while the writer holds the Space gate.
    fn request_rebind(&self) {}

    fn slots(&self) -> u32;
    fn dense_id(&self, note: &NoteId) -> Option<u32>;

    /// Lookup replacements in a generation preserve all previously assigned
    /// slots. Implementations without this guarantee omit the generation.
    fn generation(&self) -> Option<ProjectionGeneration> {
        None
    }

    fn published_seq(&self) -> Option<SpaceSeq> {
        None
    }
}

/// Current-resource metadata classification. This metadata check is untainted.
/// Callers yielding content still use the appropriate authorizing read method.
#[derive(Debug, Clone, Eq, PartialEq)]
pub enum LiveNoteStatus {
    PurgedOrAbsent,
    HiddenByAuth {
        is_active_plain: bool,
    },
    ActiveVisible(ResourceFacts),
    EncryptedVisible {
        facts: ResourceFacts,
        effective_lifecycle: Lifecycle,
    },
    TrashedVisible(ResourceFacts),
}

/// Accounted private fence backing capacity and logical size of an admission.
#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub struct FenceMemoryUsage {
    pub dense_slots: usize,
    pub delta_notes: usize,
    pub folders: usize,
    pub private_bytes: usize,
    pub peak_private_bytes: usize,
}

#[derive(Debug, Clone, Eq, PartialEq)]
pub struct ProjectionRedactedEntry {
    pub thread: ChatThreadId,
    pub entry: ThreadEntrySeq,
    pub redacted_at: SpaceSeq,
}

/// Durable erasures discovered in a canonical command window.
#[derive(Debug, Clone, Eq, PartialEq)]
pub struct ProjectionErasures {
    pub scope: HistoryScope,
    pub through: SpaceSeq,
    pub purged: Vec<NoteId>,
    pub redacted: Vec<ProjectionRedactedEntry>,
}

/// Durable identity of the runtime whose admission must be revoked.
#[derive(Debug, Clone, Eq, PartialEq)]
pub struct ProjectionOwnerIdentity {
    scope: HistoryScope,
    epoch: LeaseEpoch,
    process: String,
}

impl ProjectionOwnerIdentity {
    pub fn scope(&self) -> &HistoryScope {
        &self.scope
    }

    pub fn epoch(&self) -> LeaseEpoch {
        self.epoch
    }

    pub fn process(&self) -> &str {
        &self.process
    }
}

/// Trusted composition may attest that the named process cannot serve again.
/// A disconnected database session or missing heartbeat cannot support this
/// proof. The capability has no transport decoder.
pub struct StoppedProjectionOwner(ProjectionOwnerIdentity);

impl StoppedProjectionOwner {
    pub fn attest(identity: ProjectionOwnerIdentity) -> Self {
        Self(identity)
    }
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub(crate) struct VisibilityChanges {
    // Edits can supersede a revision without changing live placement.
    // Carry their IDs so an edit-only batch still needs no storage refresh.
    edits: Vec<NoteId>,
    pub notes: bool,
    pub folders: bool,
    pub purges: bool,
    pub redactions: bool,
}

impl VisibilityChanges {
    pub(crate) const fn all() -> Self {
        Self {
            edits: Vec::new(),
            notes: true,
            folders: true,
            purges: true,
            redactions: true,
        }
    }

    pub(crate) const fn erasures(&self) -> bool {
        self.purges || self.redactions
    }

    pub(crate) fn from_events(events: &[crate::writer::BatchEventDraft]) -> Self {
        let mut out = Self::default();
        for ev in events {
            match (ev.entity_type.as_str(), ev.op_kind.as_str()) {
                ("note", "edit" | "rename") if !out.notes => match NoteId::parse(&ev.entity_id) {
                    Ok(id) => out.edits.push(id),
                    Err(_) => {
                        out.notes = true;
                        out.edits.clear();
                    }
                },
                ("note", "edit" | "rename") => {}
                ("note", _) => {
                    out.notes = true;
                    out.edits.clear();
                }
                ("folder", _) => out.folders = true,
                _ => {}
            }
            if ev.op_kind == "purge" {
                out.purges = true;
            } else if ev.op_kind == "redact" {
                out.redactions = true;
            }
        }
        out
    }

    pub(crate) fn merge(&mut self, other: Self) {
        self.notes |= other.notes;
        // A storage refresh already reads all note IDs in the window.
        if self.notes {
            self.edits.clear();
        } else {
            self.edits.extend(other.edits);
        }
        self.folders |= other.folders;
        self.purges |= other.purges;
        self.redactions |= other.redactions;
    }
}

#[derive(Clone)]
pub(crate) struct VisibilityWindow {
    pub scope: HistoryScope,
    pub active_epoch: LeaseEpoch,
    pub max_purge_seq: Option<SpaceSeq>,
    pub after: SpaceSeq,
    pub through: SpaceSeq,
    pub changes: VisibilityChanges,
}

struct LiveState {
    record: SpaceRecord,
    readable: bool,
    lookup_retired: bool,
    retired_before: Option<SpaceSeq>,
    required_erasure_seq: SpaceSeq,
    lookup: Option<Arc<dyn LiveDenseLookup>>,
    lookup_generation: Option<ProjectionGeneration>,
    dense: DenseSlots,
    delta: HashMap<NoteId, NoteHead>,
    folder_slots: HashMap<FolderId, u32>,
    folders: Vec<FolderNode>,
    changes_after: SpaceSeq,
    last_folder_change: SpaceSeq,
    note_changes: VecDeque<(SpaceSeq, NoteId)>,
    // Point lookups on a held snapshot must not scan the journal per edge.
    last_revision: HashMap<NoteId, SpaceSeq>,
    peak_private_bytes: usize,
}

// Separate arrays keep each slot at five bytes. Chunks avoid reallocating the
// whole fence when the checkpoint grows by an append-only suffix.
struct DenseChunk {
    parents: Vec<u32>,
    flags: Vec<u8>,
}

#[derive(Default)]
struct DenseSlots {
    chunks: Vec<DenseChunk>,
    len: usize,
}

impl DenseSlots {
    fn extend_to(&mut self, total: usize) {
        while self.len < total {
            let local = self.len % SLOT_CHUNK;
            if local == 0 {
                self.chunks.push(DenseChunk {
                    parents: Vec::new(),
                    flags: Vec::new(),
                });
            }
            let chunk = self.chunks.last_mut().expect("dense append chunk");
            let additional = (total - self.len).min(SLOT_CHUNK - local);
            chunk.parents.reserve_exact(additional);
            chunk.flags.reserve_exact(additional);
            chunk.parents.resize(local + additional, NO_PARENT);
            chunk.flags.resize(local + additional, 0);
            self.len += additional;
        }
    }

    fn get(&self, index: u32) -> Option<NoteHead> {
        let index = index as usize;
        let chunk = self.chunks.get(index / SLOT_CHUNK)?;
        let local = index % SLOT_CHUNK;
        decode_head(*chunk.parents.get(local)?, *chunk.flags.get(local)?)
    }

    fn update(&mut self, index: u32, head: NoteHead) {
        let index = index as usize;
        let chunk = &mut self.chunks[index / SLOT_CHUNK];
        let local = index % SLOT_CHUNK;
        chunk.parents[local] = head.parent;
        chunk.flags[local] = encode_flags(head);
    }

    fn allocated_capacity(&self) -> usize {
        self.chunks.capacity() * size_of::<DenseChunk>()
            + self
                .chunks
                .iter()
                .map(|chunk| chunk.parents.capacity() * size_of::<u32>() + chunk.flags.capacity())
                .sum::<usize>()
    }
}

#[derive(Clone, Copy)]
struct NoteHead {
    parent: u32,
    class: DocClass,
    lifecycle: Lifecycle,
    space_service: bool,
}

struct FolderNode {
    id: FolderId,
    parent: Option<u32>,
    lifecycle: Lifecycle,
    write_locked: bool,
    is_project: bool,
    space_abilities: bool,
}

impl LiveState {
    fn new(
        record: SpaceRecord,
        lookup: Option<Arc<dyn LiveDenseLookup>>,
    ) -> Result<Self, PortError> {
        let slots = lookup.as_ref().map_or(0, |lookup| lookup.slots()) as usize;
        if slots > MAX_PRIVATE_BYTES / 5 {
            return Err(not_ready());
        }
        let mut dense = DenseSlots::default();
        dense.extend_to(slots);
        let changes_after = record.last_seq;
        let lookup_generation = lookup.as_ref().and_then(|lookup| lookup.generation());
        let mut state = Self {
            record,
            readable: true,
            lookup_retired: false,
            retired_before: None,
            required_erasure_seq: SpaceSeq::ZERO,
            lookup,
            lookup_generation,
            dense,
            delta: HashMap::new(),
            folder_slots: HashMap::new(),
            folders: Vec::new(),
            changes_after,
            last_folder_change: changes_after,
            note_changes: VecDeque::new(),
            last_revision: HashMap::new(),
            peak_private_bytes: 0,
        };
        state.peak_private_bytes = state.allocated_capacity();
        Ok(state)
    }

    fn update_lookup(&mut self, lookup: Arc<dyn LiveDenseLookup>) -> Result<bool, PortError> {
        let Some(generation) = lookup.generation() else {
            return Ok(false);
        };
        if self.lookup.as_ref().and_then(|old| old.generation()) != Some(generation) {
            return Ok(false);
        }
        let slots = lookup.slots() as usize;
        if slots < self.dense.len || slots > MAX_PRIVATE_BYTES / 5 {
            return Err(not_ready());
        }
        self.dense.extend_to(slots);
        self.lookup = Some(lookup.clone());
        self.delta.retain(|note, head| {
            let Some(slot) = lookup.dense_id(note) else {
                return true;
            };
            if (slot as usize) >= slots {
                return true;
            }
            self.dense.update(slot, *head);
            false
        });
        self.delta.shrink_to_fit();
        self.enforce_limit()?;
        self.lookup_retired = false;
        Ok(true)
    }

    fn retire_lookup_before(&mut self, seq: SpaceSeq) {
        self.retired_before = Some(self.retired_before.map_or(seq, |prev| prev.max(seq)));
        if self.lookup.as_ref().is_some_and(|lookup| {
            lookup
                .published_seq()
                .is_none_or(|published| published < seq)
        }) {
            self.lookup_retired = true;
            self.lookup = None;
        }
    }

    fn change_notes(&mut self, head: SpaceSeq, notes: &[DeltaNoteRow], has_folder_changes: bool) {
        if has_folder_changes {
            self.last_folder_change = head;
        }
        self.record_revisions(
            head,
            notes
                .iter()
                .filter(|row| row.supersedes_prior)
                .map(|row| &row.note.id),
        );
    }

    fn record_revisions<'a>(&mut self, head: SpaceSeq, notes: impl Iterator<Item = &'a NoteId>) {
        for note in notes {
            if self.note_changes.len() == MAX_TRACKED_CHANGES
                && let Some((seq, expired)) = self.note_changes.pop_front()
            {
                self.changes_after = self.changes_after.max(seq);
                if self.last_revision.get(&expired) == Some(&seq) {
                    self.last_revision.remove(&expired);
                }
            }
            self.last_revision.insert(note.clone(), head);
            self.note_changes.push_back((head, note.clone()));
        }
    }

    fn revision_unchanged_since(&self, note: &NoteId, cut: SpaceSeq) -> bool {
        self.changes_after <= cut
            && cut <= self.record.last_seq
            && self.last_revision.get(note).is_none_or(|seq| *seq <= cut)
    }

    fn folder_slot(&mut self, id: FolderId) -> Result<u32, PortError> {
        if let Some(slot) = self.folder_slots.get(&id) {
            return Ok(*slot);
        }
        let slot = u32::try_from(self.folders.len()).map_err(|_| not_ready())?;
        self.folder_slots.insert(id.clone(), slot);
        self.folders.push(FolderNode {
            id,
            parent: None,
            lifecycle: Lifecycle::Purged,
            write_locked: false,
            is_project: false,
            space_abilities: false,
        });
        Ok(slot)
    }

    fn apply_folder(&mut self, row: FolderRow) -> Result<(), PortError> {
        let index = self.folder_slot(row.id)?;
        let space_abilities =
            row.named_abilities && row.parent.as_ref() == Some(&self.record.root_folder_id);
        let parent = row
            .parent
            .map(|parent| self.folder_slot(parent))
            .transpose()?;
        self.folders[index as usize] = FolderNode {
            id: self.folders[index as usize].id.clone(),
            parent,
            lifecycle: row.lifecycle,
            write_locked: row.write_locked,
            is_project: row.is_project,
            space_abilities,
        };
        self.enforce_limit()
    }

    fn apply_note(&mut self, row: NoteRow) -> Result<(), PortError> {
        let dense = self
            .lookup
            .as_ref()
            .and_then(|lookup| lookup.dense_id(&row.id));
        if dense.is_some_and(|id| id as usize >= self.dense.len) {
            return Err(not_ready());
        }
        let present = row.lifecycle != Lifecycle::Purged;
        let head = NoteHead {
            // Folder moves never change the identity of the direct parent.
            // Only class and the bound slot can distinguish two memories
            // sharing the root. A rename must not affect this bit.
            space_service: row.class.is_space_service(
                row.parent.as_ref() == Some(&self.record.root_folder_id),
                row.project_memory,
            ),
            parent: if present {
                self.folder_slot(row.parent.ok_or_else(not_ready)?)?
            } else {
                NO_PARENT
            },
            class: row.class,
            lifecycle: row.lifecycle,
        };
        if let Some(dense) = dense {
            self.dense.update(dense, head);
        } else if present {
            self.delta.insert(row.id, head);
        } else {
            self.delta.remove(&row.id);
        }
        self.enforce_limit()
    }

    fn note(&self, id: &NoteId) -> Option<NoteHead> {
        if let Some(slot) = self.lookup.as_ref().and_then(|lookup| lookup.dense_id(id)) {
            self.dense.get(slot)
        } else {
            self.delta.get(id).copied()
        }
    }

    fn resource_facts(
        &self,
        note: Option<&NoteId>,
        start: u32,
        class: DocClass,
        mut space_service: bool,
    ) -> Option<(ResourceFacts, bool, bool)> {
        let mut ancestors = Vec::new();
        let mut project = None;
        let mut slot = start;
        let mut write_locked = false;
        let mut trashed = false;

        // A cycle cannot reach the permanent root. The depth bound also caps
        // accumulation if an invalid folder topology reaches storage.
        for _ in 0..=MAX_FOLDER_DEPTH {
            let node = self.folders.get(slot as usize)?;
            trashed |= node.lifecycle != Lifecycle::Active;
            space_service |= node.space_abilities;
            write_locked |= node.write_locked;
            if node.is_project && project.is_none() {
                project = Some(node.id.clone());
            }
            ancestors.push(node.id.clone());
            match node.parent {
                Some(parent) => slot = parent,
                None if node.id == self.record.root_folder_id => {
                    // Space abilities stay outside the root project, including
                    // ordinary descendants of their directory.
                    if space_service {
                        project = None;
                    }
                    return Some((
                        ResourceFacts {
                            space: self.record.space.clone(),
                            class,
                            project,
                            ancestor_folders: ancestors,
                            space_ability: class == DocClass::Skill
                                && self.folders.get(start as usize)?.space_abilities,
                            folder_write_locked: write_locked,
                            note: note.cloned(),
                        },
                        trashed,
                        space_service,
                    ));
                }
                None => return None,
            }
        }
        None
    }

    fn invalidate(&mut self) {
        self.readable = false;
        if let Some(lookup) = self.lookup.take() {
            lookup.request_rebind();
        }
    }

    fn release_private_memory(&mut self) {
        self.invalidate();
        self.dense = DenseSlots::default();
        self.delta = HashMap::new();
        self.folder_slots = HashMap::new();
        self.folders = Vec::new();
        self.note_changes = VecDeque::new();
        self.last_revision = HashMap::new();
    }

    fn enforce_limit(&mut self) -> Result<(), PortError> {
        let bytes = self.allocated_capacity();
        self.peak_private_bytes = self.peak_private_bytes.max(bytes);
        if self.delta.len() > MAX_DELTA_NOTES || bytes > MAX_PRIVATE_BYTES {
            return Err(not_ready());
        }
        Ok(())
    }

    fn memory_usage(&self) -> FenceMemoryUsage {
        FenceMemoryUsage {
            dense_slots: self.dense.len,
            delta_notes: self.delta.len(),
            folders: self.folders.len(),
            private_bytes: self.allocated_capacity(),
            peak_private_bytes: self.peak_private_bytes,
        }
    }

    fn allocated_capacity(&self) -> usize {
        // Hash tables reserve control bytes as well as entries. Their bucket
        // count is conservatively rounded up from 7/8 usable capacity. IDs are
        // owned strings, whose supported maximum encoded length is 40 bytes.
        fn table<K, V>(map: &HashMap<K, V>, identifier_heaps: usize) -> usize {
            let buckets = if map.capacity() == 0 {
                0
            } else {
                map.capacity()
                    .saturating_mul(8)
                    .div_ceil(7)
                    .next_power_of_two()
            };
            buckets.saturating_mul(size_of::<(K, V)>() + 1)
                + map.len().saturating_mul(identifier_heaps)
        }
        self.dense.allocated_capacity()
            + self.folders.capacity() * size_of::<FolderNode>()
            + self.folders.len() * 40
            + table(&self.folder_slots, 40)
            + table(&self.delta, 80)
            + self.note_changes.capacity() * size_of::<(SpaceSeq, NoteId)>()
            + self.note_changes.len() * 40
            + table(&self.last_revision, 40)
            + size_of::<Gate>()
            + size_of::<LiveState>()
            + 256
    }
}

fn encode_flags(head: NoteHead) -> u8 {
    let lifecycle_bits = match head.lifecycle {
        Lifecycle::Purged => return 0,
        Lifecycle::Active => 0x10,
        Lifecycle::Trashed => 0x20,
    };
    let class_bits = match head.class {
        DocClass::UserDoc => 0,
        DocClass::EncryptedNote => 1,
        DocClass::AgentMemory => 2,
        DocClass::Skill => 3,
        DocClass::Profile => 4,
    };
    lifecycle_bits | class_bits | if head.space_service { SPACE_SERVICE } else { 0 }
}

fn decode_head(parent: u32, flags: u8) -> Option<NoteHead> {
    let lifecycle = match flags & 0xf0 & !SPACE_SERVICE {
        0x10 => Lifecycle::Active,
        0x20 => Lifecycle::Trashed,
        _ => return None,
    };
    let class = match flags & 0x0f {
        0 => DocClass::UserDoc,
        1 => DocClass::EncryptedNote,
        2 => DocClass::AgentMemory,
        3 => DocClass::Skill,
        4 => DocClass::Profile,
        _ => return None,
    };
    Some(NoteHead {
        parent,
        class,
        lifecycle,
        space_service: flags & SPACE_SERVICE != 0,
    })
}

enum GateData {
    Empty,
    Active(Box<LiveState>),
    Revoked,
}

impl GateData {
    fn state(&self) -> Option<&LiveState> {
        match self {
            Self::Active(state) => Some(state),
            _ => None,
        }
    }

    fn state_mut(&mut self) -> Option<&mut LiveState> {
        match self {
            Self::Active(state) => Some(state),
            _ => None,
        }
    }
}

type Gate = Arc<RwLock<GateData>>;
type Topology = BTreeMap<SpaceId, Gate>;

#[derive(Clone, Debug)]
struct SuspendedWatermark {
    scope: HistoryScope,
    active_epoch: LeaseEpoch,
    lookup_generation: Option<ProjectionGeneration>,
    retired_before: Option<SpaceSeq>,
}

#[derive(Clone, Copy)]
struct ErasureFloors {
    incarnation: HistoryIncarnation,
    epoch: LeaseEpoch,
    required: SpaceSeq,
    retired_before: Option<SpaceSeq>,
}

impl ErasureFloors {
    fn merge(&mut self, next: Self) {
        if self.incarnation == next.incarnation {
            self.epoch = self.epoch.max(next.epoch);
            self.required = self.required.max(next.required);
            self.retired_before = self.retired_before.max(next.retired_before);
        } else if next.epoch > self.epoch {
            // Restore advances the writer epoch. An old receipt can arrive
            // after cutover, and sequence numbers are local to each history.
            *self = next;
        }
    }
}

#[derive(Clone)]
pub struct LiveLifecycleFence {
    topology: Arc<std::sync::RwLock<Topology>>,
    closed: Arc<AtomicBool>,
    process: Arc<str>,
    erasure_floors: Arc<std::sync::Mutex<HashMap<SpaceId, ErasureFloors>>>,
    suspended_watermarks: Arc<std::sync::Mutex<HashMap<SpaceId, SuspendedWatermark>>>,
}

struct CleanupEmptyGateOnDrop<'a> {
    fence: &'a LiveLifecycleFence,
    space: &'a SpaceId,
    gate: Gate,
}

impl Drop for CleanupEmptyGateOnDrop<'_> {
    fn drop(&mut self) {
        self.fence.cleanup_empty_gate(self.space, &self.gate);
    }
}

impl LiveLifecycleFence {
    pub(crate) fn new() -> Result<Self, PortError> {
        Ok(Self {
            topology: Arc::default(),
            closed: Arc::default(),
            process: crate::codec::new_prefixed_hex_id("owner_")?.into(),
            erasure_floors: Arc::default(),
            suspended_watermarks: Arc::default(),
        })
    }

    fn floors(&self, scope: &HistoryScope) -> Option<ErasureFloors> {
        self.erasure_floors
            .lock()
            .expect("projection erasure floors")
            .get(&scope.space_id)
            .copied()
            .filter(|floors| floors.incarnation == scope.incarnation)
    }

    pub fn required_erasure_seq(&self, scope: &HistoryScope) -> SpaceSeq {
        self.floors(scope).map_or(SpaceSeq::ZERO, |f| f.required)
    }

    pub fn retired_floor(&self, scope: &HistoryScope) -> Option<SpaceSeq> {
        self.floors(scope)?.retired_before
    }

    // Writer publication and database hydration hold the Space gate.
    fn publish_floors(
        &self,
        scope: &HistoryScope,
        epoch: LeaseEpoch,
        required: SpaceSeq,
        retired_before: Option<SpaceSeq>,
    ) {
        if required == SpaceSeq::ZERO {
            return;
        }
        let mut floors = self
            .erasure_floors
            .lock()
            .expect("projection erasure floors");
        if !self.closed.load(Ordering::Acquire) {
            let next = ErasureFloors {
                incarnation: scope.incarnation,
                epoch,
                required,
                retired_before,
            };
            floors
                .entry(scope.space_id.clone())
                .and_modify(|f| f.merge(next))
                .or_insert(next);
        }
    }

    /// Gets a handle for the current history at this runtime.
    pub fn space(&self, scope: &HistoryScope) -> Result<LiveSpaceHandle, PortError> {
        let gate = self
            .topology
            .read()
            .expect("projection topology")
            .get(&scope.space_id)
            .cloned()
            .ok_or_else(not_ready)?;
        let guard = gate.try_read().map_err(|_| not_ready())?;
        let state = guard.state().ok_or_else(not_ready)?;
        if !state.readable || self.closed.load(Ordering::Acquire) {
            return Err(not_ready());
        }
        state.record.scope.check(scope)?;
        if state.lookup_retired {
            return Err(not_ready());
        }
        let epoch = state.record.active_epoch;
        drop(guard);
        Ok(self.bind(gate, scope, epoch))
    }

    /// Gets a handle for the current history, waiting within `budget` if a
    /// writer briefly holds the Space gate.
    pub async fn read_space(
        &self,
        scope: &HistoryScope,
        budget: &CallBudget,
    ) -> Result<LiveSpaceHandle, PortError> {
        let gate = self
            .topology
            .read()
            .expect("projection topology")
            .get(&scope.space_id)
            .cloned()
            .ok_or_else(not_ready)?;
        let deadline =
            crate::runtime::deadline_after(tokio::time::Instant::now(), budget.remaining);
        let guard = budgeted(budget, deadline, Arc::clone(&gate).read_owned()).await?;
        let state = guard.state().ok_or_else(not_ready)?;
        if !state.readable || self.closed.load(Ordering::Acquire) {
            return Err(not_ready());
        }
        state.record.scope.check(scope)?;
        if state.lookup_retired {
            return Err(not_ready());
        }
        let epoch = state.record.active_epoch;
        drop(guard);
        Ok(self.bind(gate, scope, epoch))
    }

    fn bind(&self, gate: Gate, scope: &HistoryScope, epoch: LeaseEpoch) -> LiveSpaceHandle {
        LiveSpaceHandle {
            gate,
            scope: scope.clone(),
            epoch,
            closed: Arc::clone(&self.closed),
            process: Arc::clone(&self.process),
        }
    }

    /// Acquires a short verified read permit from a single `OwnedRwLockReadGuard`,
    /// waiting within `budget` across brief writer holds instead of failing/skipping
    /// on `try_read()` contention. Always propagates `HistoryIncarnationMismatch`.
    pub async fn read_verified_for_projection(
        &self,
        scope: &HistoryScope,
        budget: &CallBudget,
    ) -> Result<LiveReadPermit, PortError> {
        let gate = self
            .topology
            .read()
            .expect("projection topology")
            .get(&scope.space_id)
            .cloned()
            .ok_or_else(not_ready)?;
        let deadline =
            crate::runtime::deadline_after(tokio::time::Instant::now(), budget.remaining);
        let guard = budgeted(budget, deadline, Arc::clone(&gate).read_owned()).await?;
        let state = guard.state().ok_or_else(not_ready)?;
        if !state.readable || self.closed.load(Ordering::Acquire) {
            return Err(not_ready());
        }
        state.record.scope.check(scope)?;
        if state.lookup_retired {
            return Err(not_ready());
        }
        Ok(LiveReadPermit {
            guard,
            process: Arc::clone(&self.process),
        })
    }

    /// Acquires a short final-delivery permit, or fails closed during a writer.
    pub fn try_read(&self, scope: &HistoryScope) -> Result<LiveReadPermit, PortError> {
        self.space(scope)?.try_read()
    }

    pub(crate) async fn close_and_drain(&self) {
        self.closed.store(true, Ordering::Release);
        self.erasure_floors
            .lock()
            .expect("projection erasure floors")
            .clear();
        self.suspended_watermarks
            .lock()
            .expect("projection suspended watermarks")
            .clear();
        let gates: Vec<Gate> = {
            let mut topology = self.topology.write().expect("projection topology");
            std::mem::take(&mut *topology).into_values().collect()
        };
        for gate in gates {
            *gate.write().await = GateData::Revoked;
        }
    }

    fn gate_or_insert(&self, space: &SpaceId) -> Gate {
        if let Some(gate) = self
            .topology
            .read()
            .expect("projection topology")
            .get(space)
            .cloned()
        {
            return gate;
        }
        self.topology
            .write()
            .expect("projection topology")
            .entry(space.clone())
            .or_insert_with(|| Arc::new(RwLock::new(GateData::Empty)))
            .clone()
    }

    fn remove_gate_if_same(&self, space: &SpaceId, gate: &Gate) {
        let mut topology = self.topology.write().expect("projection topology");
        if topology
            .get(space)
            .is_some_and(|existing| Arc::ptr_eq(existing, gate))
        {
            topology.remove(space);
        }
    }

    fn cleanup_empty_gate(&self, space: &SpaceId, gate: &Gate) {
        if Arc::strong_count(gate) == 2
            && let Ok(mut topology) = self.topology.write()
            && Arc::strong_count(gate) == 2
            && topology
                .get(space)
                .is_some_and(|existing| Arc::ptr_eq(existing, gate))
            && gate
                .try_read()
                .is_ok_and(|data| matches!(*data, GateData::Empty))
        {
            topology.remove(space);
        }
    }

    fn cleanup_empty_gates(&self, gates: &[(SpaceId, Gate)]) {
        if let Ok(mut topology) = self.topology.write() {
            for (space, gate) in gates {
                if Arc::strong_count(gate) == 2
                    && topology
                        .get(space)
                        .is_some_and(|existing| Arc::ptr_eq(existing, gate))
                    && gate
                        .try_read()
                        .is_ok_and(|data| matches!(*data, GateData::Empty))
                {
                    topology.remove(space);
                }
            }
        }
    }

    async fn lock_current_gate<'a>(
        &'a self,
        space: &'a SpaceId,
        budget: &CallBudget,
        deadline: tokio::time::Instant,
    ) -> Result<(CleanupEmptyGateOnDrop<'a>, OwnedRwLockWriteGuard<GateData>), PortError> {
        loop {
            if self.closed.load(Ordering::Acquire) {
                return Err(not_ready());
            }
            let slot = CleanupEmptyGateOnDrop {
                fence: self,
                space,
                gate: self.gate_or_insert(space),
            };
            let gate = &slot.gate;
            let guard = budgeted(budget, deadline, Arc::clone(gate).write_owned()).await?;
            let current = {
                let topology = self.topology.read().expect("projection topology");
                !matches!(*guard, GateData::Revoked)
                    && topology
                        .get(space)
                        .is_some_and(|existing| Arc::ptr_eq(existing, gate))
            };
            if current {
                return Ok((slot, guard));
            }
            drop(guard);
        }
    }

    pub(crate) fn try_for_write(&self, mut spaces: Vec<SpaceId>) -> Option<LiveWriteSet> {
        spaces.sort_unstable();
        spaces.dedup();
        let gates: Vec<(SpaceId, Gate)> = spaces
            .iter()
            .map(|space| (space.clone(), self.gate_or_insert(space)))
            .collect();
        let mut guards = Vec::with_capacity(gates.len());
        for (_, gate) in &gates {
            let Ok(guard) = Arc::clone(gate).try_write_owned() else {
                drop(guards);
                self.cleanup_empty_gates(&gates);
                return None;
            };
            guards.push(guard);
        }
        let current = {
            let topology = self.topology.read().expect("projection topology");
            gates.iter().zip(&guards).all(|((space, gate), guard)| {
                !matches!(**guard, GateData::Revoked)
                    && topology
                        .get(space)
                        .is_some_and(|existing| Arc::ptr_eq(existing, gate))
            })
        };
        if current || self.closed.load(Ordering::Acquire) {
            Some(LiveWriteSet {
                topology: Arc::clone(&self.topology),
                gates,
                guards,
                preserve: true,
            })
        } else {
            drop(guards);
            self.cleanup_empty_gates(&gates);
            None
        }
    }

    pub(crate) async fn for_write(&self, mut spaces: Vec<SpaceId>) -> LiveWriteSet {
        spaces.sort_unstable();
        spaces.dedup();
        loop {
            let gates: Vec<(SpaceId, Gate)> = spaces
                .iter()
                .map(|space| (space.clone(), self.gate_or_insert(space)))
                .collect();
            let mut guards = Vec::with_capacity(gates.len());
            for (_, gate) in &gates {
                guards.push(Arc::clone(gate).write_owned().await);
            }
            let current = {
                let topology = self.topology.read().expect("projection topology");
                gates.iter().zip(&guards).all(|((space, gate), guard)| {
                    !matches!(**guard, GateData::Revoked)
                        && topology
                            .get(space)
                            .is_some_and(|existing| Arc::ptr_eq(existing, gate))
                })
            };
            if current || self.closed.load(Ordering::Acquire) {
                return LiveWriteSet {
                    topology: Arc::clone(&self.topology),
                    gates,
                    guards,
                    preserve: true,
                };
            }
            drop(guards);
            drop(gates);
        }
    }
}

/// Capability bound to one admission of one history. A new admission creates
/// a distinct gate after release, so an old handle can never bind to it.
#[derive(Clone)]
pub struct LiveSpaceHandle {
    gate: Gate,
    scope: HistoryScope,
    epoch: LeaseEpoch,
    closed: Arc<AtomicBool>,
    process: Arc<str>,
}

impl LiveSpaceHandle {
    pub fn try_read(&self) -> Result<LiveReadPermit, PortError> {
        if self.closed.load(Ordering::Acquire) {
            return Err(not_ready());
        }
        let guard = Arc::clone(&self.gate)
            .try_read_owned()
            .map_err(|_| not_ready())?;
        self.validate_permit(guard)
    }

    pub async fn read(&self, budget: &CallBudget) -> Result<LiveReadPermit, PortError> {
        let deadline =
            crate::runtime::deadline_after(tokio::time::Instant::now(), budget.remaining);
        let guard = budgeted(budget, deadline, Arc::clone(&self.gate).read_owned()).await?;
        self.validate_permit(guard)
    }

    fn validate_permit(
        &self,
        guard: OwnedRwLockReadGuard<GateData>,
    ) -> Result<LiveReadPermit, PortError> {
        let state = guard.state().ok_or_else(not_ready)?;
        state.record.scope.check(&self.scope)?;
        if !state.readable
            || state.lookup_retired
            || state.record.active_epoch != self.epoch
            || self.closed.load(Ordering::Acquire)
        {
            return Err(not_ready());
        }
        Ok(LiveReadPermit {
            guard,
            process: Arc::clone(&self.process),
        })
    }
}

/// Keep this only through bounded validation and final delivery. Holding it
/// while calling a canonical mutator would wait on the caller's own permit.
pub struct LiveReadPermit {
    guard: OwnedRwLockReadGuard<GateData>,
    process: Arc<str>,
}

/// The confirmed Space owner, borrowed from a held final-delivery permit.
pub struct ProjectionOwnerWitness<'a> {
    permit: &'a LiveReadPermit,
}

impl ProjectionOwnerWitness<'_> {
    pub fn scope(&self) -> &HistoryScope {
        self.permit.scope()
    }

    pub fn epoch(&self) -> LeaseEpoch {
        self.permit.state().record.active_epoch
    }

    pub fn process(&self) -> &str {
        self.permit.process.as_ref()
    }
}

impl LiveReadPermit {
    fn state(&self) -> &LiveState {
        self.guard.state().expect("active final read permit")
    }

    pub fn space(&self) -> &Space {
        &self.state().record.space
    }

    pub fn scope(&self) -> &HistoryScope {
        &self.state().record.scope
    }

    pub fn root_folder_id(&self) -> &FolderId {
        &self.state().record.root_folder_id
    }

    pub fn head(&self) -> SpaceSeq {
        self.state().record.last_seq
    }

    pub fn required_erasure_seq(&self) -> SpaceSeq {
        self.state().required_erasure_seq
    }

    pub fn owner_witness(&self) -> ProjectionOwnerWitness<'_> {
        ProjectionOwnerWitness { permit: self }
    }

    pub fn memory_usage(&self) -> FenceMemoryUsage {
        self.state().memory_usage()
    }

    /// Identity changes may be used to tighten a projected bitmap when there
    /// were no intervening folder cascades. A gap requires full verification.
    pub fn note_changes_since(
        &self,
        cut: SpaceSeq,
    ) -> Option<impl ExactSizeIterator<Item = &NoteId>> {
        if cut < self.state().last_folder_change {
            return None;
        }
        self.revisions_since(cut)
    }

    /// False also covers a gap in the bounded revision history.
    pub fn revision_unchanged_since(&self, note: &NoteId, cut: SpaceSeq) -> bool {
        self.state().revision_unchanged_since(note, cut)
    }

    /// Notes written since a cut, independent of ancestor changes. A gap
    /// means the caller cannot assume a projected revision is still current.
    pub fn revisions_since(&self, cut: SpaceSeq) -> Option<impl ExactSizeIterator<Item = &NoteId>> {
        let state = self.state();
        (state.changes_after <= cut && cut <= state.record.last_seq).then(|| {
            let first = state.note_changes.partition_point(|(seq, _)| *seq <= cut);
            state.note_changes.range(first..).map(|(_, note)| note)
        })
    }

    pub fn folder_facts(&self, folder: &FolderId) -> Option<ResourceFacts> {
        self.active_folder_facts(folder, true)
    }

    pub fn active_folder_facts(
        &self,
        folder: &FolderId,
        active_ancestors_only: bool,
    ) -> Option<ResourceFacts> {
        let state = self.state();
        if state.record.space.lifecycle != SpaceLifecycle::Active {
            return None;
        }
        self.folder_facts_in_space(state, folder, active_ancestors_only)
    }

    /// Resolves folder ancestry even when the Space itself is `Closing` or
    /// `Archived`, so project-scoped lifecycle subscribers can authorize
    /// non-active Space transitions while still validating active folder roots.
    pub fn folder_facts_any_space_lifecycle(
        &self,
        folder: &FolderId,
        active_ancestors_only: bool,
    ) -> Option<ResourceFacts> {
        self.folder_facts_in_space(self.state(), folder, active_ancestors_only)
    }

    fn folder_facts_in_space(
        &self,
        state: &LiveState,
        folder: &FolderId,
        active_ancestors_only: bool,
    ) -> Option<ResourceFacts> {
        let slot = *state.folder_slots.get(folder)?;
        let (facts, trashed, _) = state.resource_facts(None, slot, DocClass::UserDoc, false)?;
        if active_ancestors_only && trashed {
            return None;
        }
        Some(facts)
    }

    pub fn classify(
        &self,
        ctx: &SpaceContext,
        note: &NoteId,
        active_ancestors_only: bool,
        placement: NotePlacementFilter<'_>,
    ) -> Result<LiveNoteStatus, PortError> {
        let Some(verified) =
            self.prepare_placement_filter(ctx, placement, active_ancestors_only)?
        else {
            return Ok(LiveNoteStatus::PurgedOrAbsent);
        };
        verified.classify(note)
    }

    pub fn prepare_placement_filter<'p, 'c, 'a>(
        &'p self,
        ctx: &'c SpaceContext,
        placement: NotePlacementFilter<'a>,
        active_ancestors_only: bool,
    ) -> Result<Option<PreparedPlacementFilter<'p, 'c, 'a>>, PortError> {
        let state = self.state();
        state.record.scope.check(ctx.scope())?;
        if state.record.space.lifecycle != SpaceLifecycle::Active {
            return Ok(None);
        }
        if let Some(id) = placement.folder
            && !ctx.auth().can_access_space_wide(&state.record.space.id)
            && self
                .active_folder_facts(id, active_ancestors_only)
                .is_none_or(|filter| {
                    ctx.auth()
                        .can_view_folder(&state.record.space, filter.project.as_ref())
                        .is_err()
                })
        {
            return Ok(None);
        }
        Ok(Some(PreparedPlacementFilter {
            permit: self,
            ctx,
            placement,
            active_ancestors_only,
        }))
    }
}

/// Borrow-bound placement filter whose optional folder boundary was authorized
/// once against the currently held [`LiveReadPermit`] and [`SpaceContext`].
pub struct PreparedPlacementFilter<'p, 'c, 'a> {
    permit: &'p LiveReadPermit,
    ctx: &'c SpaceContext,
    placement: NotePlacementFilter<'a>,
    active_ancestors_only: bool,
}

impl PreparedPlacementFilter<'_, '_, '_> {
    pub fn classify(&self, note: &NoteId) -> Result<LiveNoteStatus, PortError> {
        let state = self.permit.state();
        state.record.scope.check(self.ctx.scope())?;
        if state.record.space.lifecycle != SpaceLifecycle::Active {
            return Ok(LiveNoteStatus::PurgedOrAbsent);
        }
        let Some(head) = state.note(note) else {
            return Ok(LiveNoteStatus::PurgedOrAbsent);
        };
        let Some((facts, trashed, service)) =
            state.resource_facts(Some(note), head.parent, head.class, head.space_service)
        else {
            return Ok(LiveNoteStatus::PurgedOrAbsent);
        };
        if self.active_ancestors_only && trashed
            || service
                && (self.placement.exclude_space_service
                    || self.placement.folder.is_some()
                        && !self
                            .ctx
                            .auth()
                            .can_access_space_wide(&state.record.space.id))
            || self
                .placement
                .folder
                .is_some_and(|id| !facts.ancestor_folders.contains(id))
        {
            return Ok(LiveNoteStatus::PurgedOrAbsent);
        }
        let effective_lifecycle = if head.lifecycle == Lifecycle::Active && !trashed {
            Lifecycle::Active
        } else {
            Lifecycle::Trashed
        };
        if self.ctx.auth().can_view_resource(&facts).is_err() {
            return Ok(LiveNoteStatus::HiddenByAuth {
                is_active_plain: effective_lifecycle == Lifecycle::Active
                    && head.class != DocClass::EncryptedNote,
            });
        }
        Ok(match (head.class, effective_lifecycle) {
            (DocClass::EncryptedNote, effective_lifecycle) => LiveNoteStatus::EncryptedVisible {
                facts,
                effective_lifecycle,
            },
            (_, Lifecycle::Active) => LiveNoteStatus::ActiveVisible(facts),
            _ => LiveNoteStatus::TrashedVisible(facts),
        })
    }
}

/// Lock ordering is ordered per-Space gates, then storage. Topology is never
/// held across `.await`. An ambiguous SQL result invalidates acquired states.
pub(crate) struct LiveWriteSet {
    topology: Arc<std::sync::RwLock<Topology>>,
    gates: Vec<(SpaceId, Gate)>,
    guards: Vec<OwnedRwLockWriteGuard<GateData>>,
    preserve: bool,
}

impl LiveWriteSet {
    fn guard_refresh_changes(
        state: &LiveState,
        windows: &[VisibilityWindow],
    ) -> Option<(VisibilityChanges, Option<SpaceSeq>)> {
        if !state.readable {
            return None;
        }
        let matching = windows
            .iter()
            .find(|window| window.scope == state.record.scope);
        match matching {
            Some(window)
                if state.record.last_seq == window.after
                    && !window.changes.notes
                    && !window.changes.folders
                    && !window.changes.purges =>
            {
                None
            }
            Some(window) if state.record.last_seq == window.after => {
                Some((window.changes.clone(), Some(window.through)))
            }
            _ => Some((VisibilityChanges::all(), None)),
        }
    }

    pub(crate) fn needs_storage_read(&self, windows: &[VisibilityWindow]) -> bool {
        for guard in &self.guards {
            let Some(state) = guard.state() else {
                continue;
            };
            if Self::guard_refresh_changes(state, windows).is_some() {
                return true;
            }
        }
        false
    }

    pub(crate) fn committing(&mut self) {
        self.preserve = false;
    }

    pub(crate) fn invalidate(mut self) {
        self.committing();
    }

    pub(crate) fn aborted(mut self) {
        self.preserve = true;
    }

    pub(crate) async fn published(mut self, store: &CanonicalStore, windows: &[VisibilityWindow]) {
        for window in windows {
            if window.changes.erasures() {
                // Wait for the complete batch on delivery. Only the actual
                // purge retires mmap checkpoints, so recovery can still bind
                // its replacement before applying unrelated later commands.
                store.inner.live_visibility.publish_floors(
                    &window.scope,
                    window.active_epoch,
                    window.through,
                    window.max_purge_seq,
                );
            }
        }
        for guard in &mut self.guards {
            let Some(state) = guard.state_mut() else {
                continue;
            };
            // Once a LiveState has been invalidated (`!state.readable`), its
            // dense lookup or private buffers may already be dropped (e.g.
            // after a transient refresh failure, UnknownCommit drop, or failed
            // re-admission seed). Never resurrect it via incremental refresh;
            // require a full `admit_live_space` re-seed instead.
            if !state.readable {
                continue;
            }
            if let Some(window) = windows
                .iter()
                .find(|window| window.scope == state.record.scope)
            {
                if state.record.last_seq == window.after && !window.changes.edits.is_empty() {
                    state.record_revisions(window.through, window.changes.edits.iter());
                    if state.enforce_limit().is_err() {
                        state.release_private_memory();
                        continue;
                    }
                }
                if window.changes.erasures() {
                    state.required_erasure_seq = state.required_erasure_seq.max(window.through);
                }
                if let Some(purge_seq) = window.max_purge_seq {
                    state.retire_lookup_before(purge_seq);
                }
            }
            let Some((changes, exact_through)) = Self::guard_refresh_changes(state, windows) else {
                if let Some(window) = windows
                    .iter()
                    .find(|window| window.scope == state.record.scope)
                {
                    state.record.last_seq = window.through;
                }
                continue;
            };
            let budget = source::internal_budget();
            let visibility =
                source::refresh(store, state, &budget, changes, exact_through.is_none()).await;
            if let Err(error) = visibility {
                state.invalidate();
                tracing::warn!(?error, "canonical visibility admission needs a fresh cut");
            } else {
                state.readable = true;
            }
        }
        self.preserve = true;
    }
}

impl Drop for LiveWriteSet {
    fn drop(&mut self) {
        let mut empty_spaces = Vec::new();
        for ((space, _), guard) in self.gates.iter().zip(&mut self.guards) {
            if !self.preserve
                && let Some(state) = guard.state_mut()
            {
                state.invalidate();
            }
            if matches!(**guard, GateData::Empty) {
                empty_spaces.push(space.clone());
            }
        }
        self.guards.clear();
        if !empty_spaces.is_empty()
            && let Ok(mut topology) = self.topology.write()
        {
            for (space, gate) in &self.gates {
                if empty_spaces.contains(space)
                    && Arc::strong_count(gate) == 2
                    && topology
                        .get(space)
                        .is_some_and(|existing| Arc::ptr_eq(existing, gate))
                    && gate
                        .try_read()
                        .is_ok_and(|data| matches!(*data, GateData::Empty))
                {
                    topology.remove(space);
                }
            }
        }
    }
}

impl CanonicalStore {
    pub(crate) fn record_replayed_erasure(
        &self,
        scope: &HistoryScope,
        epoch: LeaseEpoch,
        seq: SpaceSeq,
        is_purge: bool,
    ) {
        // A replay or retirement scan no longer owns the Space gate. Check
        // ownership while holding the same lock that clears floors on drain.
        let fence = &self.inner.live_visibility;
        let mut floors = fence
            .erasure_floors
            .lock()
            .expect("projection erasure floors");
        if fence.closed.load(Ordering::Acquire)
            || self
                .inner
                .check_writer_epoch(&scope.space_id, epoch)
                .is_err()
        {
            return;
        }
        let next = ErasureFloors {
            incarnation: scope.incarnation,
            epoch,
            required: seq,
            retired_before: is_purge.then_some(seq),
        };
        floors
            .entry(scope.space_id.clone())
            .and_modify(|f| f.merge(next))
            .or_insert(next);
    }

    pub fn live_visibility_fence(&self) -> LiveLifecycleFence {
        self.inner.live_visibility.clone()
    }

    pub async fn projection_owner_identity(
        &self,
        ctx: &MaintenanceContext,
        scope: &HistoryScope,
    ) -> Result<Option<ProjectionOwnerIdentity>, PortError> {
        ctx.authority.require(ServicePurpose::Revocation)?;
        source::owner_identity(self, scope, &ctx.budget, false).await
    }

    /// Resolves an active owner for projection read dispatch. The endpoint
    /// acquires a fresh read permit when the requested operation begins.
    pub async fn projection_read_owner_identity(
        &self,
        ctx: &MaintenanceContext,
        scope: &HistoryScope,
    ) -> Result<Option<ProjectionOwnerIdentity>, PortError> {
        ctx.authority.require(ServicePurpose::Projection)?;
        source::owner_identity(self, scope, &ctx.budget, true).await
    }

    /// Records trusted termination proof for an exact former owner and epoch.
    /// A stale attestation cannot authorize takeover of a replacement owner.
    pub async fn confirm_projection_owner_stopped(
        &self,
        ctx: &MaintenanceContext,
        proof: StoppedProjectionOwner,
    ) -> Result<(), PortError> {
        ctx.authority.require(ServicePurpose::Revocation)?;
        self.ensure_open()?;
        let identity = proof.0;
        if self.inner.live_visibility.process.as_ref() == identity.process {
            return Err(not_ready());
        }
        let deadline =
            crate::runtime::deadline_after(tokio::time::Instant::now(), ctx.budget.remaining);
        source::set_owner_phase(self, identity, "drained", &ctx.budget, deadline).await
    }

    pub async fn admit_projection_space(
        &self,
        ctx: &MaintenanceContext,
        scope: &HistoryScope,
    ) -> Result<LiveSpaceHandle, PortError> {
        self.admit_live_space(ctx, scope, None).await
    }

    /// Rejects a worker without a locally held writer epoch before seeding.
    /// Final projection admission still requires the canonical owner permit.
    pub fn check_projection_writer_candidate(
        &self,
        ctx: &MaintenanceContext,
        space: &SpaceId,
    ) -> Result<(), PortError> {
        ctx.authority.require(ServicePurpose::Projection)?;
        self.ensure_open()?;
        if self.is_postgres() {
            self.inner.writer_epoch(space).map_err(|_| not_ready())?;
        }
        Ok(())
    }

    pub async fn admit_projection_space_with_lookup(
        &self,
        ctx: &MaintenanceContext,
        scope: &HistoryScope,
        lookup: Arc<dyn LiveDenseLookup>,
    ) -> Result<LiveSpaceHandle, PortError> {
        self.admit_live_space(ctx, scope, Some(lookup)).await
    }

    async fn admit_live_space(
        &self,
        ctx: &MaintenanceContext,
        scope: &HistoryScope,
        lookup: Option<Arc<dyn LiveDenseLookup>>,
    ) -> Result<LiveSpaceHandle, PortError> {
        ctx.authority.require(ServicePurpose::Projection)?;
        self.ensure_open()?;
        let fence = &self.inner.live_visibility;
        if fence.closed.load(Ordering::Acquire) {
            return Err(not_ready());
        }
        if self.is_postgres() && self.inner.writer_epoch(&scope.space_id).is_err() {
            return Err(not_ready());
        }
        if lookup.is_none()
            && let Ok(handle) = fence.space(scope)
        {
            return Ok(handle);
        }
        let started = tokio::time::Instant::now();
        let deadline = crate::runtime::deadline_after(started, ctx.budget.remaining);
        let gate_slot = CleanupEmptyGateOnDrop {
            fence,
            space: &scope.space_id,
            gate: fence.gate_or_insert(&scope.space_id),
        };
        let gate = &gate_slot.gate;
        let mut old = budgeted(&ctx.budget, deadline, gate.write()).await?;
        if matches!(*old, GateData::Revoked) {
            fence.remove_gate_if_same(&scope.space_id, gate);
            return Err(not_ready());
        }
        let suspended_mark = fence
            .suspended_watermarks
            .lock()
            .expect("projection suspended watermarks")
            .get(&scope.space_id)
            .cloned();
        if let Some(next_lookup) = lookup.as_ref() {
            if let Some(floor) = fence.retired_floor(scope)
                && next_lookup
                    .published_seq()
                    .is_none_or(|published| published < floor)
            {
                return Err(not_ready());
            }
            if let Some(state) = old.state()
                && &state.record.scope == scope
                && self
                    .inner
                    .check_writer_epoch(&scope.space_id, state.record.active_epoch)
                    .is_ok()
            {
                if next_lookup.generation() < state.lookup_generation {
                    // A publisher from before handoff can finish after the new lookup.
                    // Retirement clears the backing file, but keeps this generation.
                    return Err(not_ready());
                }
                if let Some(floor) = state.retired_before
                    && next_lookup
                        .published_seq()
                        .is_none_or(|published| published < floor)
                {
                    // Never re-admit a pre-purge checkpoint directory of the same generation.
                    return Err(not_ready());
                }
            }
            if let Some(mark) = suspended_mark.as_ref()
                && &mark.scope == scope
                && self
                    .inner
                    .check_writer_epoch(&scope.space_id, mark.active_epoch)
                    .is_ok()
            {
                if next_lookup.generation() < mark.lookup_generation {
                    return Err(not_ready());
                }
                if let Some(floor) = mark.retired_before
                    && next_lookup
                        .published_seq()
                        .is_none_or(|published| published < floor)
                {
                    return Err(not_ready());
                }
            }
        }
        if lookup.is_none()
            && let Some(state) = old.state()
            && state.readable
            && !state.lookup_retired
        {
            state.record.scope.check(scope)?;
            let epoch = state.record.active_epoch;
            if fence.closed.load(Ordering::Acquire)
                || self
                    .inner
                    .check_writer_epoch(&scope.space_id, epoch)
                    .is_err()
                || !fence
                    .topology
                    .read()
                    .expect("projection topology")
                    .get(&scope.space_id)
                    .is_some_and(|existing| Arc::ptr_eq(existing, gate))
            {
                return Err(not_ready());
            }
            drop(old);
            return Ok(fence.bind(Arc::clone(gate), scope, epoch));
        }
        if lookup.is_none()
            && let Some(state) = old.state()
            && state.lookup_retired
            && &state.record.scope == scope
        {
            // Once physical cleanup retired these slots, only a newly
            // published byte directory can restore dense admission.
            return Err(not_ready());
        }
        if let (Some(state), Some(next_lookup)) = (old.state_mut(), lookup.as_ref())
            && state.readable
            && &state.record.scope == scope
        {
            let epoch = state.record.active_epoch;
            if fence.closed.load(Ordering::Acquire)
                || self
                    .inner
                    .check_writer_epoch(&scope.space_id, epoch)
                    .is_err()
                || !fence
                    .topology
                    .read()
                    .expect("projection topology")
                    .get(&scope.space_id)
                    .is_some_and(|existing| Arc::ptr_eq(existing, gate))
            {
                return Err(not_ready());
            }
            match state.update_lookup(next_lookup.clone()) {
                Ok(true) => {
                    drop(old);
                    return Ok(fence.bind(Arc::clone(gate), scope, epoch));
                }
                Ok(false) => {}
                Err(error) => {
                    state.invalidate();
                    return Err(error);
                }
            }
        }
        let record =
            source::owner_space_record(self, &fence.process, scope, &ctx.budget, deadline).await?;
        let (db_purge_floor, db_delivery_floor) =
            source::read_erasure_floors(self, scope, &ctx.budget, deadline).await?;
        fence.publish_floors(
            scope,
            record.active_epoch,
            db_delivery_floor,
            (db_purge_floor > SpaceSeq::ZERO).then_some(db_purge_floor),
        );
        let mut retired_floor = fence.retired_floor(scope);
        let required_erasure = fence.required_erasure_seq(scope);
        if let Some(old_state) = old.state_mut()
            && &old_state.record.scope == scope
            && old_state.record.active_epoch == record.active_epoch
            && let Some(prev_retired) = old_state.retired_before
        {
            retired_floor = Some(retired_floor.map_or(prev_retired, |cur| cur.max(prev_retired)));
        }
        if let (Some(floor), Some(next_lookup)) = (retired_floor, lookup.as_ref())
            && next_lookup
                .published_seq()
                .is_none_or(|published| published < floor)
        {
            return Err(not_ready());
        }
        // Release the previous admission's private buffers BEFORE allocating the
        // replacement LiveState so re-admission does not double peak RAM (>8 MiB).
        let previous_meta = if let Some(old_state) = old.state_mut() {
            let meta = (
                old_state.record.scope.clone(),
                old_state.record.active_epoch,
                old_state.lookup_generation,
                old_state.retired_before,
                old_state.required_erasure_seq,
                old_state.peak_private_bytes,
            );
            old_state.release_private_memory();
            Some(meta)
        } else {
            None
        };
        let mut state = LiveState::new(record, lookup)?;
        source::seed(self, &mut state, &ctx.budget, deadline).await?;
        state.required_erasure_seq = state.required_erasure_seq.max(required_erasure);
        if let Some(floor) = retired_floor {
            state.retired_before = Some(state.retired_before.map_or(floor, |cur| cur.max(floor)));
        }
        if let Some((prev_scope, prev_epoch, prev_gen, prev_retired, prev_erasure, prev_peak)) =
            previous_meta
        {
            if prev_scope == state.record.scope && prev_epoch == state.record.active_epoch {
                state.lookup_generation = state.lookup_generation.max(prev_gen);
                state.retired_before = match (state.retired_before, prev_retired) {
                    (Some(a), Some(b)) => Some(a.max(b)),
                    (a, b) => a.or(b),
                };
                state.required_erasure_seq = state.required_erasure_seq.max(prev_erasure);
            }
            state.peak_private_bytes = state.peak_private_bytes.max(prev_peak);
        }
        fence.publish_floors(
            scope,
            state.record.active_epoch,
            state.required_erasure_seq,
            state.retired_before,
        );
        if let Some(mark) = fence
            .suspended_watermarks
            .lock()
            .expect("projection suspended watermarks")
            .remove(&scope.space_id)
            && mark.scope == state.record.scope
            && mark.active_epoch == state.record.active_epoch
        {
            state.lookup_generation = state.lookup_generation.max(mark.lookup_generation);
            state.retired_before = match (state.retired_before, mark.retired_before) {
                (Some(a), Some(b)) => Some(a.max(b)),
                (a, b) => a.or(b),
            };
        }
        let epoch = state.record.active_epoch;
        if fence.closed.load(Ordering::Acquire)
            || self
                .inner
                .check_writer_epoch(&scope.space_id, epoch)
                .is_err()
            || !fence
                .topology
                .read()
                .expect("projection topology")
                .get(&scope.space_id)
                .is_some_and(|existing| Arc::ptr_eq(existing, gate))
        {
            return Err(not_ready());
        }
        *old = GateData::Active(Box::new(state));
        drop(old);
        Ok(fence.bind(Arc::clone(gate), scope, epoch))
    }

    /// Releases private lookup and fence state for an idle space. A running
    /// publisher may readmit it. In Cloud the durable owner is unchanged
    /// and must still confirm a transfer.
    /// Advances the bounded live revision journal watermark to `head`,
    /// simulating a cold re-seed or journal overflow (`revisions_since == None`)
    /// while preserving the active Space gate and dense lookup.
    #[cfg(feature = "test-support")]
    pub async fn clear_revision_journal_for_test(&self, scope: &HistoryScope) {
        let gate = self
            .inner
            .live_visibility
            .topology
            .read()
            .expect("projection topology")
            .get(&scope.space_id)
            .cloned()
            .expect("active projection gate");
        let mut guard = gate.write().await;
        let state = guard.state_mut().expect("active projection live state");
        assert_eq!(&state.record.scope, scope);
        state.changes_after = state.record.last_seq;
        state.note_changes.clear();
        state.last_revision.clear();
    }

    pub async fn suspend_projection_space(
        &self,
        ctx: &MaintenanceContext,
        scope: &HistoryScope,
    ) -> Result<(), PortError> {
        ctx.authority.require(ServicePurpose::Projection)?;
        let fence = &self.inner.live_visibility;
        let deadline =
            crate::runtime::deadline_after(tokio::time::Instant::now(), ctx.budget.remaining);
        let (slot, mut guard) = fence
            .lock_current_gate(&scope.space_id, &ctx.budget, deadline)
            .await?;
        if let Some(state) = guard.state_mut() {
            if state.readable {
                state.record.scope.check(scope)?;
            } else if !fence.closed.load(Ordering::Acquire) {
                let check_scope = scope.clone();
                let check_budget = source::page_budget(&ctx.budget, deadline);
                self.with_read_tx_budget(Some(&check_budget), move |tx| {
                    Box::pin(async move {
                        match crate::runtime::load_space_record(tx, &check_scope.space_id).await {
                            Ok(record) => record.scope.check(&check_scope).map_err(PortError::from),
                            Err(PortError::Domain(DomainError::ResourceNotFound)) => Ok(()),
                            Err(err) => Err(err),
                        }
                    })
                })
                .await?;
            }
            if state.record.scope == *scope
                && (state.lookup_generation.is_some() || state.retired_before.is_some())
            {
                fence
                    .suspended_watermarks
                    .lock()
                    .expect("projection suspended watermarks")
                    .insert(
                        scope.space_id.clone(),
                        SuspendedWatermark {
                            scope: state.record.scope.clone(),
                            active_epoch: state.record.active_epoch,
                            lookup_generation: state.lookup_generation,
                            retired_before: state.retired_before,
                        },
                    );
            }
            // This may be the last reference to the running publisher's
            // lookup. A subsequent drain can only see the empty gate.
            state.invalidate();
        }
        *guard = GateData::Revoked;
        fence.remove_gate_if_same(&scope.space_id, &slot.gate);
        drop(guard);
        Ok(())
    }

    /// Revokes this runtime's admission and confirms the drain durably. The
    /// next writer epoch can then be acquired by another runtime. Reopening
    /// admission under the drained epoch is forbidden.
    pub async fn drain_projection_owner(
        &self,
        ctx: &MaintenanceContext,
        scope: &HistoryScope,
    ) -> Result<(), PortError> {
        struct RemoveGateOnDrop<'a> {
            fence: &'a LiveLifecycleFence,
            space: &'a SpaceId,
            gate: &'a Gate,
        }

        impl Drop for RemoveGateOnDrop<'_> {
            fn drop(&mut self) {
                self.fence.remove_gate_if_same(self.space, self.gate);
            }
        }

        ctx.authority.require(ServicePurpose::Revocation)?;
        self.ensure_open()?;
        let fence = &self.inner.live_visibility;
        let deadline =
            crate::runtime::deadline_after(tokio::time::Instant::now(), ctx.budget.remaining);
        let (slot, mut guard) = fence
            .lock_current_gate(&scope.space_id, &ctx.budget, deadline)
            .await?;
        if let Some(state) = guard.state()
            && state.readable
        {
            state.record.scope.check(scope)?;
        }
        let drained_identity = if matches!(&self.inner.sql, SqlDriverState::Postgres { .. }) {
            let check_budget = source::page_budget(&ctx.budget, deadline);
            let identity = source::owner_identity(self, scope, &check_budget, false)
                .await?
                .ok_or_else(not_ready)?;
            if identity.process != *fence.process {
                return Err(not_ready());
            }
            Some(identity)
        } else {
            if guard.state().is_none_or(|state| !state.readable) {
                let check_scope = scope.clone();
                let check_budget = source::page_budget(&ctx.budget, deadline);
                self.with_read_tx_budget(Some(&check_budget), move |tx| {
                    Box::pin(async move {
                        match crate::runtime::load_space_record(tx, &check_scope.space_id).await {
                            Ok(record) => record.scope.check(&check_scope).map_err(PortError::from),
                            Err(PortError::Domain(DomainError::ResourceNotFound)) => Ok(()),
                            Err(err) => Err(err),
                        }
                    })
                })
                .await?;
            }
            None
        };
        fence
            .suspended_watermarks
            .lock()
            .expect("projection suspended watermarks")
            .remove(&scope.space_id);
        // A PostgreSQL worker can regain ownership in a new epoch without
        // another change to its feed. Retire its binding under the old gate
        // so it waits for the grant before opening the replacement.
        if drained_identity.is_some()
            && let Some(state) = guard.state_mut()
        {
            state.invalidate();
        }
        *guard = GateData::Revoked;
        // Remove the revoked gate from topology while still holding its write lock
        // (including on cancellation/error) so concurrent writers/admissions cannot
        // spin on a dead gate or reopen admission before epoch revocation finishes.
        let remove_gate = RemoveGateOnDrop {
            fence,
            space: &scope.space_id,
            gate: &slot.gate,
        };
        if let Some(identity) = &drained_identity {
            source::set_owner_phase(self, identity.clone(), "draining", &ctx.budget, deadline)
                .await?;
            self.inner
                .revoke_writer_epoch(&scope.space_id, identity.epoch);
        }
        fence
            .erasure_floors
            .lock()
            .expect("projection erasure floors")
            .remove(&scope.space_id);
        drop(remove_gate);
        drop(guard);
        if let Some(identity) = drained_identity {
            source::set_owner_phase(self, identity, "drained", &ctx.budget, deadline).await?;
        }
        Ok(())
    }

    pub(crate) async fn check_projection_owner_advance(
        &self,
        tx: &mut crate::sql_exec::BackendConn<'_>,
        scope: &HistoryScope,
    ) -> Result<(), PortError> {
        source::remove_drained(tx, scope).await
    }

    pub(crate) async fn bind_projection_owner_restore(
        &self,
        tx: &mut crate::sql_exec::BackendConn<'_>,
        scope: &HistoryScope,
        epoch: LeaseEpoch,
    ) -> Result<(), PortError> {
        source::restore(tx, &self.inner.live_visibility.process, scope, epoch).await
    }
}

async fn budgeted<T>(
    budget: &CallBudget,
    deadline: tokio::time::Instant,
    operation: impl Future<Output = T>,
) -> Result<T, PortError> {
    tokio::select! {
        biased;
        () = budget.cancellation.cancelled() => Err(crate::codec::cancelled_not_committed(
            "live_visibility_cancelled", "visibility work cancelled")),
        () = tokio::time::sleep_until(deadline) => Err(crate::codec::deadline_not_committed(
            "live_visibility_deadline", "visibility work exceeded its budget")),
        result = operation => Ok(result),
    }
}

#[cfg(test)]
mod fence_concurrency_tests {
    use std::{future::poll_fn, pin::pin, task::Poll};

    use super::*;

    #[tokio::test]
    async fn for_write_retries_onto_fresh_gate_after_concurrent_revocation() {
        let fence = LiveLifecycleFence::new().unwrap();
        let space = SpaceId::from_bytes([0xA1; 16]);
        let gate1 = fence.gate_or_insert(&space);
        let read_guard = Arc::clone(&gate1).read_owned().await;

        // Queue revocation on gate1 (simulating suspend/drain), then queue for_write behind it
        // on the EXACT same gate1 before releasing the reader.
        let fence_rev = fence.clone();
        let space_rev = space.clone();
        let gate1_rev = Arc::clone(&gate1);
        let mut revoke = pin!(async move {
            let mut guard = gate1_rev.write().await;
            *guard = GateData::Revoked;
            fence_rev.remove_gate_if_same(&space_rev, &gate1_rev);
        });
        poll_fn(|cx| {
            assert!(revoke.as_mut().poll(cx).is_pending());
            Poll::Ready(())
        })
        .await;

        let mut writer = pin!(fence.for_write(vec![space.clone()]));
        poll_fn(|cx| {
            assert!(writer.as_mut().poll(cx).is_pending());
            Poll::Ready(())
        })
        .await;

        // While gate1 is contended, try_for_write must immediately fail without blocking.
        assert!(fence.try_for_write(vec![space.clone()]).is_none());

        drop(read_guard);
        revoke.await;
        let write_set = writer.await;

        // for_write must NOT have proceeded on revoked gate1; it must hold the new live gate2.
        assert!(!Arc::ptr_eq(&write_set.gates[0].1, &gate1));
        assert!(!matches!(*write_set.guards[0], GateData::Revoked));
        {
            let topology = fence.topology.read().unwrap();
            assert!(
                topology
                    .get(&space)
                    .is_some_and(|live| Arc::ptr_eq(live, &write_set.gates[0].1))
            );
        }
        drop(write_set);
        assert!(!fence.topology.read().unwrap().contains_key(&space));
    }

    #[tokio::test]
    async fn abandoned_drain_does_not_keep_an_empty_gate() {
        let fence = LiveLifecycleFence::new().unwrap();
        let space = SpaceId::from_bytes([0xA6; 16]);
        let budget = source::internal_budget();
        let deadline = tokio::time::Instant::now() + budget.remaining;
        {
            // Validate ownership only after locking. An error here returns
            // without revoking the gate or removing it explicitly.
            let (_slot, guard) = fence
                .lock_current_gate(&space, &budget, deadline)
                .await
                .unwrap();
            assert!(matches!(*guard, GateData::Empty));
        }
        assert!(!fence.topology.read().unwrap().contains_key(&space));
    }

    #[tokio::test]
    async fn cleanup_empty_gate_removes_orphaned_empty_slot_on_error_without_evicting_active() {
        let fence = LiveLifecycleFence::new().unwrap();
        let space = SpaceId::from_bytes([0xA2; 16]);
        let gate = fence.gate_or_insert(&space);
        assert!(fence.topology.read().unwrap().contains_key(&space));

        // Extra Arc holder (strong_count > 2): must NOT evict.
        let extra = Arc::clone(&gate);
        fence.cleanup_empty_gate(&space, &gate);
        assert!(fence.topology.read().unwrap().contains_key(&space));
        drop(extra);

        // Held exclusive write guard (try_read fails): must NOT evict.
        let write_guard = gate.write().await;
        fence.cleanup_empty_gate(&space, &gate);
        assert!(fence.topology.read().unwrap().contains_key(&space));
        drop(write_guard);

        // Orphaned unlocked GateData::Empty with strong_count == 2: MUST evict.
        fence.cleanup_empty_gate(&space, &gate);
        assert!(!fence.topology.read().unwrap().contains_key(&space));
        drop(gate);

        // Active gate with strong_count == 2: must NOT evict.
        let active_gate = fence.gate_or_insert(&space);
        let record = active_record(&space);
        *active_gate.write().await =
            GateData::Active(Box::new(LiveState::new(record, None).unwrap()));
        fence.cleanup_empty_gate(&space, &active_gate);
        assert!(
            fence
                .topology
                .read()
                .unwrap()
                .get(&space)
                .is_some_and(|existing| Arc::ptr_eq(existing, &active_gate))
        );
    }

    fn active_record(space: &SpaceId) -> SpaceRecord {
        SpaceRecord {
            space: Space {
                id: space.clone(),
                kind: notarium_core::auth::SpaceKind::Shared,
                lifecycle: SpaceLifecycle::Active,
            },
            scope: HistoryScope {
                space_id: space.clone(),
                incarnation: notarium_core::ids::HistoryIncarnation::from_bytes([0xA3; 16]),
            },
            root_folder_id: FolderId::from_bytes([0xA4; 16]),
            slug: "active-cleanup-test".into(),
            owner: notarium_core::ids::PrincipalId::from_bytes([0xA5; 16]),
            active_epoch: LeaseEpoch::new(1).unwrap(),
            last_seq: SpaceSeq::ZERO,
            created_at: notarium_core::value::Timestamp::from_unix_parts(1, 0).unwrap(),
        }
    }

    #[test]
    fn bounded_revision_index_preserves_newer_edits_and_rejects_gaps() {
        let mut state = LiveState::new(active_record(&SpaceId::from_bytes([1; 16])), None).unwrap();
        let initial = state.allocated_capacity();
        let repeated = NoteId::from_bytes([0xff; 16]);
        let first = SpaceSeq::new(1).unwrap();
        let second = SpaceSeq::new(2).unwrap();
        state.record_revisions(first, [&repeated].into_iter());
        state.record_revisions(second, [&repeated].into_iter());
        let others: Vec<_> = (0..MAX_TRACKED_CHANGES)
            .map(|id| NoteId::from_bytes((id as u128).to_be_bytes()))
            .collect();
        state.record_revisions(second, others[1..].iter());
        state.record.last_seq = second;
        assert_eq!(state.last_revision.len(), MAX_TRACKED_CHANGES);
        assert!(!state.revision_unchanged_since(&others[0], SpaceSeq::ZERO));
        assert!(state.revision_unchanged_since(&others[0], first));
        assert!(!state.revision_unchanged_since(&repeated, first));
        assert!(state.revision_unchanged_since(&repeated, second));
        assert!(state.allocated_capacity() > initial);
        state.enforce_limit().unwrap();
        state.record_revisions(second, others[..1].iter());
        assert!(!state.last_revision.contains_key(&repeated));
        state.release_private_memory();
        assert_eq!(state.allocated_capacity(), initial);
    }

    #[test]
    fn brand_new_creates_do_not_evict_prior_modified_notes_from_change_journal() {
        let mut state = LiveState::new(active_record(&SpaceId::from_bytes([2; 16])), None).unwrap();
        let existing = NoteId::from_bytes([0xee; 16]);
        let cut = SpaceSeq::new(1).unwrap();
        let edited_seq = SpaceSeq::new(2).unwrap();
        let imported_seq = SpaceSeq::new(10_002).unwrap();

        let edited = vec![DeltaNoteRow {
            note: NoteRow {
                id: existing.clone(),
                parent: None,
                class: DocClass::UserDoc,
                lifecycle: Lifecycle::Active,
                project_memory: false,
            },
            supersedes_prior: true,
        }];
        state.change_notes(edited_seq, &edited, false);

        let created: Vec<DeltaNoteRow> = (0..(MAX_TRACKED_CHANGES + 100))
            .map(|i| DeltaNoteRow {
                note: NoteRow {
                    id: NoteId::from_bytes(((i + 1) as u128).to_be_bytes()),
                    parent: None,
                    class: DocClass::UserDoc,
                    lifecycle: Lifecycle::Active,
                    project_memory: false,
                },
                supersedes_prior: false,
            })
            .collect();
        state.change_notes(imported_seq, &created, false);
        state.record.last_seq = imported_seq;

        assert_eq!(state.changes_after, SpaceSeq::ZERO);
        assert!(!state.revision_unchanged_since(&existing, cut));
        assert!(state.revision_unchanged_since(&existing, edited_seq));
        assert_eq!(state.note_changes.len(), 1);
    }
}
