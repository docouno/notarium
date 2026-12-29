use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    sync::{Arc, Mutex as StdMutex},
};

use futures_util::TryStreamExt;
use notarium_core::{
    DomainError,
    auth::{EngineAuthContext, PrincipalKind, ResourceFacts, Space},
    classes::DocClass,
    document::charge_metadata,
    error::{PortError, ValidationReason},
    ids::{
        AgentRunId, ContentDigest, FolderId, HistoryIncarnation, LeaseEpoch, LineageEpoch, NoteId,
        PrincipalId, RevisionId, SpaceId, SpaceSeq,
    },
    model::{FolderRef, HistoryScope, Lifecycle},
    ports::{
        AbilityScope, BoardMoveResult, ClosedRoomReservation, Committed, GroupKey,
        MemorySlotBinding, MemoryTarget, MintAndPurgeResult, NoteRevision, Preconditions,
        RollbackReservation, RollbackResult, RoomFenceState, SpaceContext,
    },
    query::FieldSchema,
    receipt::{CommandIdentity, MutationReceiptToken},
    value::Timestamp,
};
use notarium_syntax::ability::FolderName;
use serde::{Deserialize, Serialize};
use sqlx::Row;
use tokio::sync::Mutex;

use crate::{
    codec::{
        AgentRunRevisionMetadata, RevisionMetadataEnvelope, RevisionMetadataPayload,
        decode_schema_descriptor, decode_timestamp_parts, doc_class_from_db,
        encode_timestamp_parts, i64_to_space_seq, internal_not_committed, lifecycle_from_db,
        new_revision_id,
    },
    runtime::{insert_revision_row, load_folder_head_row},
    sql_exec::BackendConn,
    writer::CommandIdentitySpec,
};

#[derive(Clone, Copy)]
pub(crate) struct CommandDeadline {
    pub(crate) at: tokio::time::Instant,
    operation: &'static str,
}

impl CommandDeadline {
    pub(crate) fn start(
        budget: &notarium_core::ports::CallBudget,
        operation: &'static str,
    ) -> Self {
        let at = crate::runtime::deadline_after(tokio::time::Instant::now(), budget.remaining);
        Self { at, operation }
    }

    pub(super) fn at(at: tokio::time::Instant, operation: &'static str) -> Self {
        Self { at, operation }
    }

    fn cancelled(&self) -> PortError {
        crate::codec::cancelled_not_committed(
            &format!("{}_cancelled", self.operation),
            format!("{} cancelled before commit", self.operation),
        )
    }

    fn expired(&self) -> PortError {
        crate::codec::deadline_not_committed(
            &format!("{}_deadline", self.operation),
            format!("{} deadline expired before commit", self.operation),
        )
    }

    pub(crate) fn remaining(
        &self,
        budget: &notarium_core::ports::CallBudget,
    ) -> Result<std::time::Duration, PortError> {
        if budget.cancellation.is_cancelled() {
            return Err(self.cancelled());
        }
        let remaining = self
            .at
            .saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            return Err(self.expired());
        }
        Ok(remaining)
    }

    /// Bounds read-only work or preparation whose mutation has not been admitted.
    pub(crate) async fn prepare<T, F: Future<Output = Result<T, PortError>>>(
        &self,
        budget: &notarium_core::ports::CallBudget,
        operation: impl FnOnce() -> F,
    ) -> Result<T, PortError> {
        let result = self.wait(budget, operation).await?;
        self.remaining(budget)?;
        result
    }

    /// Restart a read-only command phase once if its short snapshot expires.
    /// Both attempts must fit the command's original deadline.
    pub(crate) async fn prepare_read<T, F: Future<Output = Result<T, PortError>>>(
        &self,
        budget: &notarium_core::ports::CallBudget,
        mut read: impl FnMut() -> F,
    ) -> Result<T, PortError> {
        let first = self.prepare(budget, &mut read).await;
        if matches!(first, Err(PortError::DeadlineExceeded(_))) {
            return self.prepare(budget, read).await;
        }
        first
    }

    pub(crate) async fn submit<T: Serialize + serde::de::DeserializeOwned + Send + 'static>(
        &self,
        store: &crate::CanonicalStore,
        budget: &notarium_core::ports::CallBudget,
        intent: crate::writer::PreparedWriteIntent,
    ) -> Result<T, PortError> {
        store
            .submit_write_command_until(budget, self.at, intent, None)
            .await
    }

    pub(crate) async fn submit_with_replay<
        T: Serialize + serde::de::DeserializeOwned + Send + 'static,
    >(
        &self,
        store: &crate::CanonicalStore,
        budget: &notarium_core::ports::CallBudget,
        intent: crate::writer::PreparedWriteIntent,
    ) -> Result<(T, bool), PortError> {
        store
            .submit_write_command_until_with_replay(budget, self.at, intent, None)
            .await
    }

    pub(crate) async fn submit_with_effect<
        T: Serialize + serde::de::DeserializeOwned + Send + 'static,
    >(
        &self,
        store: &crate::CanonicalStore,
        budget: &notarium_core::ports::CallBudget,
        intent: crate::writer::PreparedWriteIntent,
        canonical_effect: Option<notarium_core::ports::AuthorityGuard>,
    ) -> Result<T, PortError> {
        store
            .submit_write_command_until_with_effect(budget, self.at, intent, canonical_effect, None)
            .await
    }

    pub(crate) async fn wait<F: Future>(
        &self,
        budget: &notarium_core::ports::CallBudget,
        operation: impl FnOnce() -> F,
    ) -> Result<F::Output, PortError> {
        self.remaining(budget)?;
        tokio::select! {
            biased;
            _ = budget.cancellation.cancelled() => Err(self.cancelled()),
            _ = tokio::time::sleep_until(self.at) => Err(self.expired()),
            result = operation() => Ok(result),
        }
    }
}

/// Maximum parent edges from the Space root. A complete ancestry also includes the root.
pub use notarium_core::model::MAX_FOLDER_DEPTH;

pub(crate) fn persisted_room_fence(
    note: NoteId,
    scope: HistoryScope,
    epoch: LeaseEpoch,
    active: bool,
) -> Result<RoomFenceState, PortError> {
    if !active {
        return Ok(RoomFenceState::new(note, scope, epoch));
    }
    let base = LeaseEpoch::new(epoch.get().saturating_sub(1))?;
    let mut state = RoomFenceState::new(note, scope, base);
    state.open()?;
    Ok(state)
}

const MAX_IDLE_CLOSED_FENCES: usize = 2048;
const MAX_DEFERRED_IDLE_CLOSED_FENCES: usize = 4096;
const TARGET_IDLE_CLOSED_FENCES: usize = 1024;
const MAX_RECOVERY_ENTRIES: usize = 4096;

struct RoomFenceEntry {
    state: Arc<Mutex<RoomFenceState>>,
    /// Eviction pin carrying this slot's creation `eviction_gen`.
    pin: Arc<u64>,
    touched: u64,
}

struct RoomFenceMapState {
    entries: HashMap<(SpaceId, NoteId), RoomFenceEntry>,
    touch_seq: u64,
    /// Monotonic eviction generation incremented whenever idle closed entries
    /// are pruned, preventing pre-eviction untracked reservations from matching
    /// a recreated zero-epoch slot without distorting durable `LeaseEpoch`.
    eviction_gen: u64,
    /// Shared pin (storing current `eviction_gen`) held by in-flight
    /// reservations minted for notes not yet in `entries`; allows deferring
    /// eviction while an untracked reservation is briefly in flight.
    untracked_pin: Arc<u64>,
    /// Monotonic generation for Space-level takeover / restore / removal
    /// transitions so stale post-commit takeover loops cannot overwrite a
    /// newer lease takeover or restored Space incarnation.
    space_sync_gen: u64,
    space_sync: HashMap<SpaceId, (u64, HistoryIncarnation, LeaseEpoch)>,
}

impl Default for RoomFenceMapState {
    fn default() -> Self {
        Self {
            entries: HashMap::new(),
            touch_seq: 0,
            eviction_gen: 0,
            untracked_pin: Arc::new(0),
            space_sync_gen: 0,
            space_sync: HashMap::new(),
        }
    }
}

impl RoomFenceMapState {
    fn next_touch(&mut self) -> u64 {
        self.touch_seq = self.touch_seq.wrapping_add(1);
        self.touch_seq
    }

    fn advance_eviction_gen(&mut self) {
        self.eviction_gen = self.eviction_gen.saturating_add(1);
        self.untracked_pin = Arc::new(self.eviction_gen);
    }

    fn prune_idle_closed(&mut self, recovery: &StdMutex<RoomRecoveryFences>) {
        let cap = if Arc::strong_count(&self.untracked_pin) > 1 {
            MAX_DEFERRED_IDLE_CLOSED_FENCES
        } else {
            MAX_IDLE_CLOSED_FENCES
        };
        if self.entries.len() <= cap {
            return;
        }
        let fenced = &recovery
            .lock()
            .expect("room recovery fence table mutex")
            .fenced;
        let mut evictable: Vec<(u64, (SpaceId, NoteId))> = self
            .entries
            .iter()
            .filter_map(|(key, entry)| {
                if Arc::strong_count(&entry.state) != 1
                    || Arc::strong_count(&entry.pin) != 1
                    || fenced.contains(key)
                {
                    return None;
                }
                let guard = entry.state.try_lock().ok()?;
                (!guard.is_active()).then(|| (entry.touched, key.clone()))
            })
            .collect();
        if evictable.len() <= TARGET_IDLE_CLOSED_FENCES {
            return;
        }
        let remove_count = evictable.len() - TARGET_IDLE_CLOSED_FENCES;
        evictable.select_nth_unstable_by_key(remove_count, |(touched, _)| *touched);
        for (_, key) in evictable.into_iter().take(remove_count) {
            self.entries.remove(&key);
        }
        self.advance_eviction_gen();
    }
}

#[derive(Default)]
struct RoomRecoveryFences {
    fenced: HashSet<(SpaceId, NoteId)>,
    recovered: HashMap<(SpaceId, NoteId), (RevisionId, RevisionId, u64)>,
    recovery_seq: u64,
}

impl RoomRecoveryFences {
    fn record_recovery(
        &mut self,
        space_id: SpaceId,
        note: NoteId,
        previous: RevisionId,
        revision: RevisionId,
    ) {
        self.recovery_seq = self.recovery_seq.wrapping_add(1);
        let seq = self.recovery_seq;
        self.recovered
            .insert((space_id, note), (previous, revision, seq));
        if self.recovered.len() > MAX_RECOVERY_ENTRIES {
            let mut order: Vec<(u64, (SpaceId, NoteId))> = self
                .recovered
                .iter()
                .map(|(k, (_, _, touched))| (*touched, k.clone()))
                .collect();
            let remove_count = order.len() - (MAX_RECOVERY_ENTRIES / 2);
            order.select_nth_unstable_by_key(remove_count, |(touched, _)| *touched);
            for (_, key) in order.into_iter().take(remove_count) {
                self.recovered.remove(&key);
            }
        }
    }
}

/// Runtime-owned table of per-`(SpaceId, NoteId)` room fences (`tokio::sync::Mutex<RoomFenceState>`).
#[derive(Default)]
pub struct RoomFenceTable {
    fences: StdMutex<RoomFenceMapState>,
    recovery: StdMutex<RoomRecoveryFences>,
}

impl std::fmt::Debug for RoomFenceTable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let len = self.fences.lock().map(|m| m.entries.len()).unwrap_or(0);
        f.debug_struct("RoomFenceTable")
            .field("entry_count", &len)
            .finish()
    }
}

impl RoomFenceTable {
    pub fn is_room_fenced(&self, space_id: &SpaceId, note: &NoteId) -> bool {
        self.recovery
            .lock()
            .expect("room recovery fence table mutex")
            .fenced
            .contains(&(space_id.clone(), note.clone()))
    }

    pub fn has_any_fenced_in_space(&self, space_id: &SpaceId) -> bool {
        self.recovery
            .lock()
            .expect("room recovery fence table mutex")
            .fenced
            .iter()
            .any(|(sid, _)| sid == space_id)
    }

    pub(crate) fn set_room_fenced(&self, space_id: &SpaceId, note: &NoteId, fenced: bool) {
        let mut recovery = self
            .recovery
            .lock()
            .expect("room recovery fence table mutex");
        let key = (space_id.clone(), note.clone());
        if fenced {
            recovery.fenced.insert(key);
        } else {
            recovery.fenced.remove(&key);
        }
    }

    pub(crate) fn publish_persisted_transition(
        &self,
        scope: &HistoryScope,
        note: &NoteId,
        guard: &mut tokio::sync::OwnedMutexGuard<RoomFenceState>,
        next: RoomFenceState,
        fenced: bool,
        recovered: Option<(RevisionId, RevisionId)>,
    ) -> bool {
        let key = (scope.space_id.clone(), note.clone());
        let mut map = self.fences.lock().expect("room fence table mutex");
        let current = tokio::sync::OwnedMutexGuard::mutex(guard);
        // A restore replaces the slot. A new room on the same slot advances
        // its epoch. Late publication must preserve both kinds of progress.
        if guard.epoch() > next.epoch()
            || !map
                .entries
                .get(&key)
                .is_some_and(|slot| Arc::ptr_eq(&slot.state, current))
        {
            return false;
        }
        let touched = map.next_touch();
        if let Some(slot) = map.entries.get_mut(&key) {
            slot.touched = touched;
        }
        let mut recovery = self
            .recovery
            .lock()
            .expect("room recovery fence table mutex");
        if let Some((previous, revision)) = recovered {
            recovery.record_recovery(scope.space_id.clone(), note.clone(), previous, revision);
        } else {
            recovery.recovered.remove(&key);
        }
        if fenced {
            recovery.fenced.insert(key);
        } else {
            recovery.fenced.remove(&key);
        }
        **guard = next;
        true
    }

    pub(crate) fn fenced_recovery_revision(
        &self,
        space_id: &SpaceId,
        note: &NoteId,
        previous: &RevisionId,
    ) -> Option<RevisionId> {
        self.recovery
            .lock()
            .expect("room recovery fence table mutex")
            .recovered
            .get(&(space_id.clone(), note.clone()))
            .and_then(|(prev, rev, _)| (prev == previous).then(|| rev.clone()))
    }

    pub(crate) fn existing_fence(
        &self,
        scope: &HistoryScope,
        note: &NoteId,
    ) -> Option<Arc<Mutex<RoomFenceState>>> {
        let mut map = self.fences.lock().expect("room fence table mutex");
        let touched = map.next_touch();
        let entry = map
            .entries
            .get_mut(&(scope.space_id.clone(), note.clone()))?;
        entry.touched = touched;
        Some(Arc::clone(&entry.state))
    }

    pub(crate) async fn observed_active_lease(
        &self,
        scope: &HistoryScope,
        note: &NoteId,
    ) -> Option<LeaseEpoch> {
        let lock = self.existing_fence(scope, note)?;
        let guard = lock.lock().await;
        guard.is_active().then(|| guard.epoch())
    }

    /// Captures all local `RoomFenceState` locks to synchronize for `scope`
    /// after a PostgreSQL writer-lease takeover at `new_epoch`, while the
    /// caller still holds the writer commit read guard (excluding concurrent
    /// Space restores) and WITHOUT holding any SQL connection or locking any
    /// per-note `Mutex<RoomFenceState>`.
    ///
    /// Returns `None` if a newer or equal takeover epoch for the same
    /// incarnation has already claimed synchronization for this Space.
    #[allow(clippy::type_complexity)]
    pub(crate) fn begin_space_takeover_sync(
        &self,
        scope: &HistoryScope,
        new_epoch: LeaseEpoch,
        fenced_leases: Vec<(NoteId, LeaseEpoch)>,
    ) -> Option<(
        u64,
        BTreeMap<NoteId, (Arc<Mutex<RoomFenceState>>, Option<LeaseEpoch>)>,
    )> {
        let mut fences = self.fences.lock().expect("room fence table mutex");
        if let Some((_, inc, prev_epoch)) = fences.space_sync.get(&scope.space_id)
            && *inc == scope.incarnation
            && *prev_epoch >= new_epoch
        {
            return None;
        }
        fences.advance_eviction_gen();
        let slot_gen = fences.eviction_gen;
        fences.space_sync_gen = fences.space_sync_gen.saturating_add(1);
        let sync_gen = fences.space_sync_gen;
        fences.space_sync.insert(
            scope.space_id.clone(),
            (sync_gen, scope.incarnation, new_epoch),
        );

        let mut targets: BTreeMap<NoteId, (Arc<Mutex<RoomFenceState>>, Option<LeaseEpoch>)> =
            BTreeMap::new();
        for (note, epoch) in fenced_leases {
            let key = (scope.space_id.clone(), note.clone());
            let touched = fences.next_touch();
            let state = if let Some(existing) = fences.entries.get_mut(&key) {
                existing.touched = touched;
                Arc::clone(&existing.state)
            } else {
                let state = Arc::new(Mutex::new(RoomFenceState::new(
                    note.clone(),
                    scope.clone(),
                    LeaseEpoch::ZERO,
                )));
                fences.entries.insert(
                    key,
                    RoomFenceEntry {
                        state: Arc::clone(&state),
                        pin: Arc::new(slot_gen),
                        touched,
                    },
                );
                state
            };
            targets.insert(note, (state, Some(epoch)));
        }
        for ((sid, note), entry) in &fences.entries {
            if sid == &scope.space_id && !targets.contains_key(note) {
                targets.insert(note.clone(), (Arc::clone(&entry.state), None));
            }
        }
        // Clean any orphaned recovery markers for this Space that no longer
        // have a corresponding fence slot.
        let mut recovery = self
            .recovery
            .lock()
            .expect("room recovery fence table mutex");
        recovery
            .fenced
            .retain(|(sid, note)| sid != &scope.space_id || targets.contains_key(note));
        recovery
            .recovered
            .retain(|(sid, note), _| sid != &scope.space_id || targets.contains_key(note));
        Some((sync_gen, targets))
    }

    /// Force-synchronizes one captured local `RoomFenceState` slot with
    /// authoritative PostgreSQL writer-lease takeover state while the caller
    /// holds `guard` (without holding any SQL connection or writer commit guard).
    ///
    /// Rejects stale updates superseded by a newer takeover epoch, Space
    /// restore, or Space removal.
    pub(crate) fn apply_takeover_transition(
        &self,
        scope: &HistoryScope,
        new_epoch: LeaseEpoch,
        sync_gen: u64,
        note: &NoteId,
        guard: &mut tokio::sync::OwnedMutexGuard<RoomFenceState>,
        fenced_epoch: Option<LeaseEpoch>,
    ) -> bool {
        let key = (scope.space_id.clone(), note.clone());
        let mut map = self.fences.lock().expect("room fence table mutex");
        if map.space_sync.get(&scope.space_id) != Some(&(sync_gen, scope.incarnation, new_epoch)) {
            return false;
        }
        let current = tokio::sync::OwnedMutexGuard::mutex(guard);
        // Preserve a concurrent Space restore that replaced the slot entirely.
        if !map
            .entries
            .get(&key)
            .is_some_and(|slot| Arc::ptr_eq(&slot.state, current))
        {
            return false;
        }
        let touched = map.next_touch();
        map.advance_eviction_gen();
        let slot_gen = map.eviction_gen;
        if let Some(slot) = map.entries.get_mut(&key) {
            slot.touched = touched;
            slot.pin = Arc::new(slot_gen);
        }
        let mut recovery = self
            .recovery
            .lock()
            .expect("room recovery fence table mutex");
        recovery.recovered.remove(&key);
        let next = match fenced_epoch {
            Some(epoch) => {
                recovery.fenced.insert(key);
                RoomFenceState::new(note.clone(), scope.clone(), epoch)
            }
            None => {
                recovery.fenced.remove(&key);
                RoomFenceState::new(note.clone(), scope.clone(), LeaseEpoch::ZERO)
            }
        };
        **guard = next;
        true
    }

    pub fn get_or_init(&self, scope: &HistoryScope, note: &NoteId) -> Arc<Mutex<RoomFenceState>> {
        let mut map = self.fences.lock().expect("room fence table mutex");
        let touched = map.next_touch();
        let key = (scope.space_id.clone(), note.clone());
        if let Some(entry) = map.entries.get_mut(&key) {
            entry.touched = touched;
            return Arc::clone(&entry.state);
        }
        map.prune_idle_closed(&self.recovery);
        let pin = Arc::new(map.eviction_gen);
        let state = Arc::new(Mutex::new(RoomFenceState::new(
            note.clone(),
            scope.clone(),
            LeaseEpoch::ZERO,
        )));
        map.entries.insert(
            key,
            RoomFenceEntry {
                state: Arc::clone(&state),
                pin,
                touched,
            },
        );
        state
    }

    /// Non-blocking closed-room reservation without allocating a persistent map
    /// entry for never-opened notes. Returns `None` if active, fenced, or contended.
    pub fn try_reserve_if_closed(
        &self,
        scope: &HistoryScope,
        note: &NoteId,
        identity: CommandIdentity,
    ) -> Option<ClosedRoomReservation> {
        if self.is_room_fenced(&scope.space_id, note) {
            return None;
        }
        let lookup = {
            let mut map = self.fences.lock().expect("room fence table mutex");
            let touched = map.next_touch();
            if let Some(entry) = map.entries.get_mut(&(scope.space_id.clone(), note.clone())) {
                entry.touched = touched;
                Ok((Arc::clone(&entry.state), Arc::clone(&entry.pin)))
            } else {
                Err(Arc::clone(&map.untracked_pin))
            }
        };
        match lookup {
            Err(pin) => {
                match RoomFenceState::new(note.clone(), scope.clone(), LeaseEpoch::ZERO)
                    .reserve(identity)
                {
                    Ok(RollbackReservation::Closed(mut res)) => {
                        res.attach_table_pin(pin);
                        Some(res)
                    }
                    _ => None,
                }
            }
            Ok((lock, pin)) => {
                let guard = lock.try_lock().ok()?;
                match guard.reserve(identity) {
                    Ok(RollbackReservation::Closed(mut res)) => {
                        res.attach_table_pin(pin);
                        Some(res)
                    }
                    _ => None,
                }
            }
        }
    }

    pub async fn open_room(&self, scope: &HistoryScope, note: &NoteId) -> Result<(), PortError> {
        let lock = self.get_or_init(scope, note);
        let mut guard = lock.lock().await;
        guard.open().map_err(PortError::from)
    }

    pub async fn close_room(&self, scope: &HistoryScope, note: &NoteId) -> Result<(), PortError> {
        let lock = self.get_or_init(scope, note);
        let mut guard = lock.lock().await;
        guard.close().map_err(PortError::from)
    }

    pub async fn reserve_rollback(
        &self,
        scope: &HistoryScope,
        note: &NoteId,
        identity: CommandIdentity,
    ) -> Result<RollbackReservation, PortError> {
        let lookup = {
            let mut map = self.fences.lock().expect("room fence table mutex");
            let touched = map.next_touch();
            if let Some(entry) = map.entries.get_mut(&(scope.space_id.clone(), note.clone())) {
                entry.touched = touched;
                Ok((Arc::clone(&entry.state), Arc::clone(&entry.pin)))
            } else {
                Err(Arc::clone(&map.untracked_pin))
            }
        };
        match lookup {
            Ok((lock, pin)) => {
                let guard = lock.lock().await;
                let mut res = guard.reserve(identity)?;
                if let RollbackReservation::Closed(ref mut closed) = res {
                    closed.attach_table_pin(pin);
                }
                Ok(res)
            }
            Err(pin) => {
                let mut res = RoomFenceState::new(note.clone(), scope.clone(), LeaseEpoch::ZERO)
                    .reserve(identity)?;
                if let RollbackReservation::Closed(ref mut closed) = res {
                    closed.attach_table_pin(pin);
                }
                Ok(res)
            }
        }
    }

    pub async fn is_room_active(
        &self,
        scope: &HistoryScope,
        note: &NoteId,
    ) -> Result<bool, PortError> {
        let Some(lock) = self.existing_fence(scope, note) else {
            return Ok(false);
        };
        let probe_id = CommandIdentity {
            scope: scope.clone(),
            actor: PrincipalId::from_bytes([0u8; 16]),
            key: notarium_core::ids::CommandKey::from_bytes([0u8; 16]),
            hash: ContentDigest::from_bytes([0u8; 32]),
        };
        let guard = lock.try_lock().map_err(|_| Self::busy_fence())?;
        match guard.reserve(probe_id) {
            Ok(RollbackReservation::SkippedRoomActive) => Ok(true),
            Ok(RollbackReservation::Closed(_)) => Ok(false),
            Err(err) => Err(err.into()),
        }
    }

    pub fn remove_note(&self, space_id: &SpaceId, note: &NoteId) {
        let mut map = self.fences.lock().expect("room fence table mutex");
        let key = (space_id.clone(), note.clone());
        map.entries.remove(&key);
        let mut recovery = self
            .recovery
            .lock()
            .expect("room recovery fence table mutex");
        recovery.fenced.remove(&key);
        recovery.recovered.remove(&key);
    }

    pub fn remove_space(&self, space_id: &SpaceId) {
        let mut map = self.fences.lock().expect("room fence table mutex");
        map.entries.retain(|(sid, _), _| sid != space_id);
        map.advance_eviction_gen();
        map.space_sync_gen = map.space_sync_gen.saturating_add(1);
        map.space_sync.remove(space_id);
        let mut recovery = self
            .recovery
            .lock()
            .expect("room recovery fence table mutex");
        recovery.fenced.retain(|(sid, _)| sid != space_id);
        recovery.recovered.retain(|(sid, _), _| sid != space_id);
    }

    pub(crate) fn replace_restored_spaces(
        &self,
        spaces: &BTreeSet<&SpaceId>,
        restored: RoomFenceTable,
    ) {
        let mut fences = self.fences.lock().expect("room fence table mutex");
        fences.entries.retain(|(id, _), _| !spaces.contains(id));
        fences.advance_eviction_gen();
        fences.space_sync_gen = fences.space_sync_gen.saturating_add(1);
        for id in spaces {
            fences.space_sync.remove(*id);
        }
        let slot_gen = fences.eviction_gen;
        for (key, entry) in restored
            .fences
            .into_inner()
            .expect("restored room fence table")
            .entries
        {
            let touched = fences.next_touch();
            fences.entries.insert(
                key,
                RoomFenceEntry {
                    state: entry.state,
                    pin: Arc::new(slot_gen),
                    touched,
                },
            );
        }
        let mut recovery = self
            .recovery
            .lock()
            .expect("room recovery fence table mutex");
        recovery.fenced.retain(|(sid, _)| !spaces.contains(sid));
        recovery
            .recovered
            .retain(|(sid, _), _| !spaces.contains(sid));
        recovery.fenced.extend(
            restored
                .recovery
                .into_inner()
                .expect("restored room recovery fence table")
                .fenced,
        );
    }

    /// Writer transactions must never wait for a room guard retained by an earlier
    /// item in their own batch. A busy fence can be retried after the batch commits.
    pub(crate) fn lock_for_write(
        &self,
        scope: &HistoryScope,
        note: &NoteId,
    ) -> Result<tokio::sync::OwnedMutexGuard<RoomFenceState>, PortError> {
        self.get_or_init(scope, note)
            .try_lock_owned()
            .map_err(|_| Self::busy_fence())
    }

    fn busy_fence() -> PortError {
        crate::codec::unavailable_retryable(
            "collab_fence_busy",
            "another operation holds the room fence",
            std::time::Duration::from_millis(5),
        )
    }

    pub(crate) fn lock_for_consume(
        &self,
        scope: &HistoryScope,
        note: &NoteId,
        reservation: &mut ClosedRoomReservation,
    ) -> Result<tokio::sync::OwnedMutexGuard<RoomFenceState>, PortError> {
        let res_gen = reservation.table_gen();
        let lock = {
            let mut map = self.fences.lock().expect("room fence table mutex");
            let touched = map.next_touch();
            let key = (scope.space_id.clone(), note.clone());
            if let Some(entry) = map.entries.get_mut(&key) {
                let expected_gen = *entry.pin;
                if res_gen != expected_gen {
                    reservation.release_pin();
                    return Err(DomainError::validation(ValidationReason::SourceMismatch).into());
                }
                entry.touched = touched;
                let state = Arc::clone(&entry.state);
                reservation.release_pin();
                state
            } else {
                let current_gen = map.eviction_gen;
                if res_gen != current_gen {
                    reservation.release_pin();
                    return Err(DomainError::validation(ValidationReason::SourceMismatch).into());
                }
                reservation.release_pin();
                let state = Arc::new(Mutex::new(RoomFenceState::new(
                    note.clone(),
                    scope.clone(),
                    LeaseEpoch::ZERO,
                )));
                map.entries.insert(
                    key,
                    RoomFenceEntry {
                        state: Arc::clone(&state),
                        pin: Arc::new(current_gen),
                        touched,
                    },
                );
                map.prune_idle_closed(&self.recovery);
                state
            }
        };
        lock.try_lock_owned().map_err(|_| {
            crate::codec::unavailable_retryable(
                "collab_room_fence_busy",
                "room fence lock is held by an in-flight writer commit",
                std::time::Duration::from_millis(5),
            )
        })
    }

    /// Validates a closed-room reservation against a clone of the locked fence
    /// and stages the epoch increment on `item_ctx` so failed pre-write checks
    /// or rolled-back SQL batches leave `RoomFenceState::epoch` untouched.
    pub(crate) fn stage_locked_reservation(
        item_ctx: &mut crate::writer::ItemExecCtx,
        guard: tokio::sync::OwnedMutexGuard<RoomFenceState>,
        reservation: ClosedRoomReservation,
        identity: &CommandIdentity,
    ) -> Result<(), PortError> {
        let mut next = (*guard).clone();
        next.consume(reservation, identity)?;
        item_ctx.on_commit_or_unknown(move || {
            let mut guard = guard;
            *guard = next;
        });
        Ok(())
    }

    pub(crate) async fn stage_reservation(
        &self,
        item_ctx: &mut crate::writer::ItemExecCtx,
        scope: &HistoryScope,
        note: &NoteId,
        mut reservation: ClosedRoomReservation,
        identity: &CommandIdentity,
    ) -> Result<(), PortError> {
        let guard = self.lock_for_consume(scope, note, &mut reservation)?;
        Self::stage_locked_reservation(item_ctx, guard, reservation, identity)
    }

    #[cfg(test)]
    async fn consume_for_test(
        &self,
        scope: &HistoryScope,
        note: &NoteId,
        mut reservation: ClosedRoomReservation,
        identity: &CommandIdentity,
    ) -> Result<(), PortError> {
        let mut guard = self.lock_for_consume(scope, note, &mut reservation)?;
        guard.consume(reservation, identity)?;
        Ok(())
    }

    /// Locks the per-note fence in ascending order and reserves a closed-room permit without mutating
    /// the fence epoch until all pre-write validations pass and the batch settles.
    pub async fn try_lock_closed_for_rollback(
        &self,
        scope: &HistoryScope,
        note: &NoteId,
        identity: &CommandIdentity,
    ) -> Result<
        Option<(
            tokio::sync::OwnedMutexGuard<RoomFenceState>,
            ClosedRoomReservation,
        )>,
        PortError,
    > {
        let guard = self.lock_for_write(scope, note)?;
        match guard.reserve(identity.clone())? {
            RollbackReservation::SkippedRoomActive => Ok(None),
            RollbackReservation::Closed(res) => Ok(Some((guard, res))),
        }
    }

    pub async fn seed_persisted_room(
        &self,
        scope: &HistoryScope,
        note: &NoteId,
        epoch: LeaseEpoch,
        active: bool,
    ) -> Result<(), PortError> {
        let state = persisted_room_fence(note.clone(), scope.clone(), epoch, active)?;
        let existing = {
            let mut map = self.fences.lock().expect("room fence table mutex");
            let touched = map.next_touch();
            let slot_gen = map.eviction_gen;
            match map.entries.entry((scope.space_id.clone(), note.clone())) {
                std::collections::hash_map::Entry::Occupied(mut entry) => {
                    entry.get_mut().touched = touched;
                    Arc::clone(&entry.get().state)
                }
                std::collections::hash_map::Entry::Vacant(entry) => {
                    entry.insert(RoomFenceEntry {
                        state: Arc::new(Mutex::new(state)),
                        pin: Arc::new(slot_gen),
                        touched,
                    });
                    return Ok(());
                }
            }
        };
        *existing.lock().await = state;
        Ok(())
    }
}

/// Atomic canonical Space field schema update input.
#[derive(Clone, Debug)]
pub struct UpdateSpaceSchema {
    pub schema_note: NoteId,
    pub parent: Option<FolderId>,
    pub slug: String,
    pub carrier: String,
    pub schema: BTreeMap<String, FieldSchema>,
    pub expected_schema_revision: Option<RevisionId>,
}

/// Committed Space field schema revision summary.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SpaceSchemaRevision {
    pub schema_revision: RevisionId,
    pub schema_note: NoteId,
    pub note_revision: RevisionId,
    pub descriptor_fingerprint: ContentDigest,
}

pub(crate) fn validate_mutation_identity(
    ctx: &SpaceContext,
    identity: &CommandIdentity,
) -> Result<(), PortError> {
    if ctx.confirmed_chat_step().is_some() {
        return Err(DomainError::validation(ValidationReason::InvalidAuthority).into());
    }
    validate_confirmable_mutation_identity(ctx, identity)
}

pub(crate) fn validate_confirmable_mutation_identity(
    ctx: &SpaceContext,
    identity: &CommandIdentity,
) -> Result<(), PortError> {
    ctx.scope().check(&identity.scope)?;
    notarium_core::ids::CommandKey::parse(identity.key.as_str())?;
    if identity.actor != *ctx.auth().principal() {
        return Err(DomainError::validation(ValidationReason::InvalidAuthority).into());
    }
    if let Some(step) = ctx.confirmed_chat_step()
        && step.identity() != identity
    {
        return Err(DomainError::validation(ValidationReason::InvalidAuthority).into());
    }
    Ok(())
}

/// These commands create an identity or carry their own typed predicates.
pub(crate) fn require_empty_preconditions(pre: &Preconditions) -> Result<(), PortError> {
    if pre != &Preconditions::default() {
        return Err(DomainError::validation(ValidationReason::InvalidState).into());
    }
    Ok(())
}

/// Only an edit may predicate a write on the Space field schema.
pub(crate) fn reject_schema_precondition(pre: &Preconditions) -> Result<(), PortError> {
    if pre.schema_revision.is_some() {
        return Err(DomainError::validation(ValidationReason::InvalidState).into());
    }
    Ok(())
}

/// These commands operate on a note and its room, outside ability authoring.
pub(crate) fn require_note_room_preconditions(pre: &Preconditions) -> Result<(), PortError> {
    reject_schema_precondition(pre)?;
    if pre.ability_scope.is_some() {
        return Err(DomainError::validation(ValidationReason::InvalidState).into());
    }
    Ok(())
}

/// Folders and chat threads have revisions, but do not own a collaborative note room.
pub(crate) fn require_revision_only(pre: &Preconditions) -> Result<(), PortError> {
    require_note_room_preconditions(pre)?;
    if pre.lease.is_some() || pre.lineage.is_some() {
        return Err(DomainError::validation(ValidationReason::InvalidState).into());
    }
    Ok(())
}

pub(crate) fn command_identity_hash(
    identity: &CommandIdentity,
    command_kind: &str,
    canonical_payload_fingerprint: &[u8],
) -> ContentDigest {
    let mut hasher = blake3::Hasher::new();
    hasher.update(b"notarium-cmd-v1:");
    hasher.update(command_kind.as_bytes());
    hasher.update(&[0]);
    hasher.update(identity.hash.as_bytes());
    hasher.update(&[0]);
    hasher.update(canonical_payload_fingerprint);
    ContentDigest::from_bytes(*hasher.finalize().as_bytes())
}

/// Derives a forged-hash-safe internal command hash binding `command_kind`, caller `identity.hash`,
/// and the canonicalized mutation input fingerprint, and attaches any live canonical effect
/// admission from `ctx`. Even if two requests share a forged `identity.hash` with the same
/// `CommandKey`, distinct inputs produce distinct `CommandIdentitySpec.command_hash` values and
/// trigger `DomainError::IdempotencyKeyReused`.
pub(crate) fn derive_command_identity_spec(
    ctx: &SpaceContext,
    identity: &CommandIdentity,
    command_kind: &str,
    canonical_payload_fingerprint: &[u8],
) -> crate::writer::replay::UnboundCommand {
    crate::writer::replay::UnboundCommand::new(
        CommandIdentitySpec::new(
            identity.actor.clone(),
            identity.key.clone(),
            command_identity_hash(identity, command_kind, canonical_payload_fingerprint),
        ),
        ctx.canonical_effect().cloned(),
    )
}

pub(crate) fn extract_agent_run_from_auth(auth: &EngineAuthContext) -> Option<AgentRunId> {
    match auth.kind() {
        PrincipalKind::AgentRun(run) | PrincipalKind::Keeper(run) => Some(run.clone()),
        PrincipalKind::DirectHuman
        | PrincipalKind::Pat
        | PrincipalKind::OAuth { .. }
        | PrincipalKind::SearchIndexing => None,
    }
}

pub(crate) fn note_rank_version_digest(
    note_rev: &RevisionId,
    rank_extra: Option<&str>,
) -> ContentDigest {
    let mut hasher = blake3::Hasher::new();
    hasher.update(b"notarium-overlay-row-v1:");
    hasher.update(note_rev.as_str().as_bytes());
    if let Some(extra) = rank_extra {
        hasher.update(&[0]);
        hasher.update(extra.as_bytes());
    }
    ContentDigest::from_bytes(*hasher.finalize().as_bytes())
}

#[allow(dead_code)]
#[derive(Clone, Debug)]
pub(crate) struct NoteHeadRow {
    pub note_id: NoteId,
    pub parent_folder_id: FolderId,
    pub slug: String,
    pub slug_fold: String,
    pub title: String,
    pub title_fold: String,
    pub doc_class: DocClass,
    pub memory_slot: Option<MemorySlotBinding>,
    pub head_rev_id: RevisionId,
    pub content_digest: Option<ContentDigest>,
    pub byte_size: u64,
    pub lifecycle: Lifecycle,
    pub visibility_mask: i32,
    pub settlement_successor_id: Option<NoteId>,
    pub created_seq: SpaceSeq,
    pub updated_seq: SpaceSeq,
    pub created_at: Timestamp,
    pub updated_at: Timestamp,
    pub last_actor_id: PrincipalId,
}

impl NoteHeadRow {
    /// Resolve a head from its stored class, binding and current location.
    /// Both write phases know the Space root. Fetch its live flags and revision
    /// directly for a root child, keeping the full chain for every other parent.
    pub(crate) async fn resource_facts_tx(
        &self,
        tx: &mut BackendConn<'_>,
        space: &Space,
        root_folder_id: &FolderId,
        require_active_folders: bool,
    ) -> Result<(ResourceFacts, FolderAncestryFacts), PortError> {
        let parent = &self.parent_folder_id;
        let ancestry = if parent == root_folder_id {
            let root =
                crate::sql_exec::on_backend!(tx, |conn| sqlx::query_as::<_, RawAncestryRow>(
                    RawAncestryRow::SELECT
                )
                .bind(space.id.as_str())
                .bind(parent.as_str())
                .fetch_optional(&mut **conn)
                .await)
                .map_err(|err| {
                    if tx.is_postgres() {
                        crate::runtime::pg_read_error("pg_note_root_ancestry", err)
                    } else {
                        internal_not_committed("sqlite_note_root_ancestry", err.to_string())
                    }
                })?
                .ok_or(DomainError::ResourceNotFound)?
                .decode()?;
            if !root.is_root
                || root.parent_folder_id.is_some()
                || (require_active_folders && root.lifecycle != Lifecycle::Active)
            {
                return Err(DomainError::ResourceNotFound.into());
            }
            FolderAncestryFacts::root(root)
        } else {
            load_folder_ancestry_tx(tx, &space.id, parent, require_active_folders).await?
        };
        Ok(ancestry.for_resource(
            space,
            self.doc_class,
            self.memory_slot.as_ref(),
            Some(self.note_id.clone()),
        ))
    }
}

// Optional projections omit inaccessible or unavailable values. A cancelled or
// expired request must still interrupt the enclosing page, even in a last slot.
pub(crate) fn optional_read<T>(result: Result<T, PortError>) -> Result<Option<T>, PortError> {
    match result {
        Ok(value) => Ok(Some(value)),
        Err(err @ (PortError::DeadlineExceeded(_) | PortError::Cancelled(_))) => Err(err),
        Err(_) => Ok(None),
    }
}

/// A slot is a writer-owned binding. Its slug and title are ordinary editable
/// fields, so neither is evidence of project or personal scope.
pub(crate) fn decode_memory_slot(
    space: &SpaceId,
    kind: Option<String>,
    owner: Option<String>,
    category: Option<String>,
) -> Result<Option<MemorySlotBinding>, PortError> {
    let invalid = || internal_not_committed("corrupt_memory_slot", "invalid memory slot");
    let (target, category) = match (kind.as_deref(), owner, category) {
        (None, None, None) => return Ok(None),
        (Some("user"), Some(owner), Some(category)) => (
            MemoryTarget::User {
                owner: PrincipalId::parse(&owner).map_err(|_| invalid())?,
            },
            category,
        ),
        (Some("project"), Some(owner), Some(category)) => (
            MemoryTarget::Project {
                folder: FolderRef {
                    space_id: space.clone(),
                    folder_id: FolderId::parse(&owner).map_err(|_| invalid())?,
                },
            },
            category,
        ),
        _ => return Err(invalid()),
    };
    notarium_core::model::validate_memory_category(&category).map_err(|_| invalid())?;
    Ok(Some(MemorySlotBinding { target, category }))
}

fn decode_note_parent(raw: &str) -> Result<FolderId, PortError> {
    FolderId::parse(raw)
        .map_err(|_| internal_not_committed("corrupt_note_parent", "invalid parent_folder_id"))
}

fn decode_note_revision(raw: &str) -> Result<RevisionId, PortError> {
    RevisionId::parse(raw)
        .map_err(|_| internal_not_committed("corrupt_note_rev", "invalid head_rev_id"))
}

#[derive(sqlx::FromRow)]
pub(crate) struct RawNoteHead {
    parent_folder_id: String,
    slug: String,
    slug_fold: String,
    title: String,
    title_fold: String,
    doc_class: String,
    head_rev_id: String,
    content_blake3: Option<Vec<u8>>,
    byte_size: i64,
    lifecycle_state: String,
    visibility_mask: i32,
    settlement_successor_id: Option<String>,
    created_seq: i64,
    updated_seq: i64,
    created_at_sec: i64,
    created_at_nsec: i32,
    updated_at_sec: i64,
    updated_at_nsec: i32,
    last_actor_id: String,
    memory_slot_kind: Option<String>,
    memory_slot_owner: Option<String>,
    memory_slot_category: Option<String>,
}

impl RawNoteHead {
    pub(crate) const SELECT: &str =
        "SELECT parent_folder_id, slug, slug_fold, title, title_fold, doc_class,
                head_rev_id, content_blake3, byte_size, lifecycle_state,
                visibility_mask, settlement_successor_id, created_seq, updated_seq,
                created_at_sec, created_at_nsec, updated_at_sec, updated_at_nsec, last_actor_id,
                memory_slot_kind, memory_slot_owner, memory_slot_category
         FROM note_heads WHERE space_id = $1 AND note_id = $2";

    pub(crate) fn from_sqlite(row: &rusqlite::Row<'_>) -> rusqlite::Result<Self> {
        Ok(Self {
            parent_folder_id: row.get(0)?,
            slug: row.get(1)?,
            slug_fold: row.get(2)?,
            title: row.get(3)?,
            title_fold: row.get(4)?,
            doc_class: row.get(5)?,
            head_rev_id: row.get(6)?,
            content_blake3: row.get(7)?,
            byte_size: row.get(8)?,
            lifecycle_state: row.get(9)?,
            visibility_mask: row.get(10)?,
            settlement_successor_id: row.get(11)?,
            created_seq: row.get(12)?,
            updated_seq: row.get(13)?,
            created_at_sec: row.get(14)?,
            created_at_nsec: row.get(15)?,
            updated_at_sec: row.get(16)?,
            updated_at_nsec: row.get(17)?,
            last_actor_id: row.get(18)?,
            memory_slot_kind: row.get(19)?,
            memory_slot_owner: row.get(20)?,
            memory_slot_category: row.get(21)?,
        })
    }

    pub(crate) fn decode(
        self,
        space_id: &SpaceId,
        note_id: &NoteId,
    ) -> Result<NoteHeadRow, PortError> {
        let parent_folder_id = decode_note_parent(&self.parent_folder_id)?;
        let head_rev_id = decode_note_revision(&self.head_rev_id)?;
        let content_digest = self.content_blake3.map(decode_note_digest).transpose()?;
        let byte_size = u64::try_from(self.byte_size)
            .map_err(|_| internal_not_committed("corrupt_byte_size", "negative byte_size"))?;
        let settlement_successor_id = self
            .settlement_successor_id
            .as_deref()
            .map(NoteId::parse)
            .transpose()
            .map_err(|_| internal_not_committed("corrupt_successor_id", "invalid successor"))?;
        let last_actor_id = PrincipalId::parse(&self.last_actor_id)
            .map_err(|_| internal_not_committed("corrupt_last_actor", "invalid last_actor_id"))?;
        Ok(NoteHeadRow {
            note_id: note_id.clone(),
            parent_folder_id,
            slug: self.slug,
            slug_fold: self.slug_fold,
            title: self.title,
            title_fold: self.title_fold,
            doc_class: doc_class_from_db(&self.doc_class)?,
            memory_slot: decode_memory_slot(
                space_id,
                self.memory_slot_kind,
                self.memory_slot_owner,
                self.memory_slot_category,
            )?,
            head_rev_id,
            content_digest,
            byte_size,
            lifecycle: lifecycle_from_db(&self.lifecycle_state)?,
            visibility_mask: self.visibility_mask,
            settlement_successor_id,
            created_seq: i64_to_space_seq(self.created_seq)?,
            updated_seq: i64_to_space_seq(self.updated_seq)?,
            created_at: decode_timestamp_parts(self.created_at_sec, self.created_at_nsec)?,
            updated_at: decode_timestamp_parts(self.updated_at_sec, self.updated_at_nsec)?,
            last_actor_id,
        })
    }
}

fn decode_note_digest(bytes: Vec<u8>) -> Result<ContentDigest, PortError> {
    Ok(ContentDigest::from_bytes(bytes.try_into().map_err(
        |_| internal_not_committed("corrupt_note_digest", "content_blake3 != 32B"),
    )?))
}

pub(crate) async fn load_note_head_row_opt_tx(
    tx: &mut BackendConn<'_>,
    space_id: &SpaceId,
    note_id: &NoteId,
) -> Result<Option<NoteHeadRow>, PortError> {
    let raw = crate::sql_exec::on_backend!(tx, |conn| sqlx::query_as::<_, RawNoteHead>(
        RawNoteHead::SELECT
    )
    .bind(space_id.as_str())
    .bind(note_id.as_str())
    .fetch_optional(&mut **conn)
    .await)
    .map_err(|err| {
        if tx.is_postgres() {
            crate::runtime::pg_read_error("pg_load_note_head", err)
        } else {
            internal_not_committed("sqlite_load_note_head", err.to_string())
        }
    })?;
    raw.map(|row| row.decode(space_id, note_id)).transpose()
}

pub(crate) async fn load_note_head_row_tx(
    tx: &mut BackendConn<'_>,
    space_id: &SpaceId,
    note_id: &NoteId,
) -> Result<NoteHeadRow, PortError> {
    load_note_head_row_opt_tx(tx, space_id, note_id)
        .await?
        .ok_or_else(|| DomainError::ResourceNotFound.into())
}

/// Shared batch projection for authorization, catalog reads and rollback planning.
/// Titles and title keys can be large even when all referenced revisions were small.
#[derive(Clone, Debug)]
pub(crate) struct BatchNoteHead {
    pub note_id: NoteId,
    pub parent_folder_id: FolderId,
    pub slug: String,
    pub slug_fold: String,
    pub doc_class: DocClass,
    pub memory_slot: Option<MemorySlotBinding>,
    pub head_rev_id: RevisionId,
    pub content_digest: Option<ContentDigest>,
    pub lifecycle: Lifecycle,
    pub updated_seq: SpaceSeq,
}

pub(crate) async fn load_note_heads_batch_tx(
    tx: &mut BackendConn<'_>,
    space_id: &SpaceId,
    note_ids: &[NoteId],
) -> Result<BTreeMap<NoteId, BatchNoteHead>, PortError> {
    type RawHead = (
        String,
        String,
        String,
        String,
        String,
        String,
        Option<Vec<u8>>,
        String,
        i64,
        Option<String>,
        Option<String>,
        Option<String>,
    );
    let mut out = BTreeMap::new();
    for chunk in note_ids.chunks(200) {
        let ids: Vec<_> = chunk.iter().map(NoteId::as_str).collect();
        let rows = match tx {
            BackendConn::Sqlite(conn) => {
                let encoded = serde_json::to_string(&ids).map_err(|err| {
                    internal_not_committed("encode_note_head_ids", err.to_string())
                })?;
                sqlx::query_as::<_, RawHead>(
                    "SELECT note_id, parent_folder_id, slug, slug_fold, doc_class,
                            head_rev_id, content_blake3, lifecycle_state, updated_seq,
                            memory_slot_kind, memory_slot_owner, memory_slot_category
                     FROM note_heads WHERE space_id = ?1
                       AND note_id IN (SELECT value FROM json_each(?2))",
                )
                .bind(space_id.as_str())
                .bind(encoded)
                .fetch_all(&mut **conn)
                .await
                .map_err(|err| {
                    internal_not_committed("sqlite_load_note_heads_batch", err.to_string())
                })?
            }
            BackendConn::Postgres(conn) => sqlx::query_as::<_, RawHead>(
                "SELECT note_id, parent_folder_id, slug, slug_fold, doc_class,
                        head_rev_id, content_blake3, lifecycle_state, updated_seq,
                        memory_slot_kind, memory_slot_owner, memory_slot_category
                 FROM note_heads WHERE space_id = $1 AND note_id = ANY($2)",
            )
            .bind(space_id.as_str())
            .bind(&ids)
            .fetch_all(&mut **conn)
            .await
            .map_err(|err| crate::runtime::pg_read_error("pg_load_note_heads_batch", err))?,
        };
        for (
            nid_raw,
            parent_raw,
            slug,
            slug_fold,
            class_raw,
            rev_raw,
            digest,
            state,
            updated,
            slot_kind,
            slot_owner,
            slot_category,
        ) in rows
        {
            let note_id = NoteId::parse(&nid_raw)
                .map_err(|_| internal_not_committed("corrupt_note_id", "invalid note_id"))?;
            let parent_folder_id = decode_note_parent(&parent_raw)?;
            let head_rev_id = decode_note_revision(&rev_raw)?;
            let content_digest = digest.map(decode_note_digest).transpose()?;
            out.insert(
                note_id.clone(),
                BatchNoteHead {
                    note_id,
                    parent_folder_id,
                    slug,
                    slug_fold,
                    doc_class: doc_class_from_db(&class_raw)?,
                    memory_slot: decode_memory_slot(
                        space_id,
                        slot_kind,
                        slot_owner,
                        slot_category,
                    )?,
                    head_rev_id,
                    content_digest,
                    lifecycle: lifecycle_from_db(&state)?,
                    updated_seq: i64_to_space_seq(updated)?,
                },
            );
        }
    }
    Ok(out)
}

pub(crate) async fn load_purge_fenced_notes_batch_tx(
    tx: &mut BackendConn<'_>,
    space_id: &SpaceId,
    note_ids: &[NoteId],
) -> Result<std::collections::BTreeSet<NoteId>, PortError> {
    let mut fenced = std::collections::BTreeSet::new();
    if note_ids.is_empty() {
        return Ok(fenced);
    }
    for chunk in note_ids.chunks(200) {
        let rows: Vec<String> = match tx {
            BackendConn::Sqlite(conn) => {
                let ids: Vec<&str> = chunk.iter().map(NoteId::as_str).collect();
                let encoded = serde_json::to_string(&ids).map_err(|err| {
                    internal_not_committed("encode_purge_fence_batch", err.to_string())
                })?;
                sqlx::query_scalar(
                    "SELECT note_id FROM revision_purge_fences
                     WHERE space_id = ?1
                       AND note_id IN (SELECT value FROM json_each(?2))",
                )
                .bind(space_id.as_str())
                .bind(encoded)
                .fetch_all(&mut **conn)
                .await
                .map_err(|err| {
                    internal_not_committed("sqlite_purge_fence_batch", err.to_string())
                })?
            }
            BackendConn::Postgres(conn) => {
                let ids: Vec<&str> = chunk.iter().map(NoteId::as_str).collect();
                sqlx::query_scalar(
                    "SELECT note_id FROM revision_purge_fences
                     WHERE space_id = $1 AND note_id = ANY($2::text[])",
                )
                .bind(space_id.as_str())
                .bind(&ids)
                .fetch_all(&mut **conn)
                .await
                .map_err(|err| crate::runtime::pg_read_error("pg_purge_fence_batch", err))?
            }
        };
        for raw in rows {
            fenced.insert(
                NoteId::parse(&raw).map_err(|_| {
                    internal_not_committed("corrupt_fenced_note", "invalid note_id")
                })?,
            );
        }
    }
    Ok(fenced)
}

/// Keep single-folder and batched SQLx reads on the same column contract.
#[derive(sqlx::FromRow)]
pub(crate) struct RawFolderHead {
    folder_id: String,
    parent_folder_id: Option<String>,
    is_root: i32,
    slug: String,
    slug_fold: String,
    display_name: String,
    is_project: i32,
    project_slug: Option<String>,
    project_slug_fold: Option<String>,
    project_archived: i32,
    root_project_display_name: Option<String>,
    description: Option<String>,
    cover_note_id: Option<String>,
    write_lock_json: Option<String>,
    lifecycle_state: String,
    head_rev_id: String,
    updated_seq: i64,
}

impl RawFolderHead {
    pub(super) fn decode_budgeted(
        self,
        remaining: &mut usize,
    ) -> Result<crate::runtime::FolderHeadRow, PortError> {
        charge_metadata(remaining, self.display_name.len())?;
        for text in [
            &self.description,
            &self.project_slug,
            &self.root_project_display_name,
        ]
        .into_iter()
        .flatten()
        {
            charge_metadata(remaining, text.len())?;
        }
        self.decode()
    }

    pub(crate) fn decode(self) -> Result<crate::runtime::FolderHeadRow, PortError> {
        let folder_id = FolderId::parse(&self.folder_id)
            .map_err(|_| internal_not_committed("corrupt_folder_id", "invalid folder_id"))?;
        let parent_folder_id = self
            .parent_folder_id
            .as_deref()
            .map(FolderId::parse)
            .transpose()
            .map_err(|_| {
                internal_not_committed("corrupt_parent_folder", "invalid parent_folder_id")
            })?;
        let cover_note_id = self
            .cover_note_id
            .as_deref()
            .map(NoteId::parse)
            .transpose()
            .map_err(|_| internal_not_committed("corrupt_cover_note", "invalid cover_note_id"))?;
        let head_rev_id = RevisionId::parse(&self.head_rev_id)
            .map_err(|_| internal_not_committed("corrupt_folder_rev", "invalid head_rev_id"))?;
        Ok(crate::runtime::FolderHeadRow {
            folder_id,
            parent_folder_id,
            is_root: self.is_root != 0,
            slug: self.slug,
            slug_fold: self.slug_fold,
            display_name: self.display_name,
            is_project: self.is_project != 0,
            project_slug: self.project_slug,
            project_slug_fold: self.project_slug_fold,
            project_archived: self.project_archived != 0,
            root_project_display_name: self.root_project_display_name,
            description: self.description,
            cover_note_id,
            write_locked: self.write_lock_json.is_some(),
            lifecycle: lifecycle_from_db(&self.lifecycle_state)?,
            head_rev_id,
            updated_seq: Some(i64_to_space_seq(self.updated_seq)?),
        })
    }
}

pub(crate) async fn load_folder_heads_batch_tx(
    tx: &mut BackendConn<'_>,
    space_id: &SpaceId,
    folder_ids: &[FolderId],
    remaining: &mut usize,
) -> Result<BTreeMap<FolderId, crate::runtime::FolderHeadRow>, PortError> {
    let mut out = BTreeMap::new();
    if folder_ids.is_empty() {
        return Ok(out);
    }
    let postgres = tx.is_postgres();
    for chunk in folder_ids.chunks(200) {
        let ids: Vec<&str> = chunk.iter().map(FolderId::as_str).collect();
        let mut rows = match tx {
            BackendConn::Sqlite(conn) => {
                let encoded = serde_json::to_string(&ids).map_err(|err| {
                    internal_not_committed("encode_folder_heads_batch", err.to_string())
                })?;
                sqlx::query_as::<_, RawFolderHead>(
                    "SELECT folder_id, parent_folder_id, is_root, slug, slug_fold, display_name,
                            is_project, project_slug, project_slug_fold, project_archived,
                            root_project_display_name, description,
                            cover_note_id, write_lock_json, lifecycle_state, head_rev_id, updated_seq
                     FROM folder_heads
                     WHERE space_id = ?1
                       AND folder_id IN (SELECT value FROM json_each(?2))",
                )
                .bind(space_id.as_str())
                .bind(encoded)
                .fetch(&mut **conn)
            }
            BackendConn::Postgres(conn) => {
                sqlx::query_as::<_, RawFolderHead>(
                    "SELECT folder_id, parent_folder_id, is_root, slug, slug_fold, display_name,
                            is_project, project_slug, project_slug_fold, project_archived,
                            root_project_display_name, description,
                            cover_note_id, write_lock_json, lifecycle_state, head_rev_id, updated_seq
                     FROM folder_heads
                     WHERE space_id = $1 AND folder_id = ANY($2::text[])",
                )
                .bind(space_id.as_str())
                .bind(&ids)
                .fetch(&mut **conn)
            }
        };
        while let Some(raw) = rows.try_next().await.map_err(|err| {
            if postgres {
                crate::runtime::pg_read_error("pg_folder_heads_batch", err)
            } else {
                internal_not_committed("sqlite_folder_heads_batch", err.to_string())
            }
        })? {
            let row = raw.decode_budgeted(remaining)?;
            out.insert(row.folder_id.clone(), row);
        }
    }
    Ok(out)
}

pub(crate) async fn load_active_abilities_folders_batch_tx(
    tx: &mut BackendConn<'_>,
    space_id: &SpaceId,
    root_folder_id: &FolderId,
    parent_ids: &[FolderId],
) -> Result<BTreeMap<FolderId, AncestryRow>, PortError> {
    use notarium_syntax::ability::{ABILITIES_FOLDER_SLUG, PROJECT_ABILITIES_FOLDER_SLUG};

    let mut out = BTreeMap::new();
    if parent_ids.is_empty() {
        return Ok(out);
    }
    let postgres = tx.is_postgres();
    let ids: Vec<&str> = parent_ids.iter().map(FolderId::as_str).collect();
    let mut rows = match tx {
        BackendConn::Sqlite(conn) => {
            let encoded = serde_json::to_string(&ids).map_err(|err| {
                internal_not_committed("encode_abilities_folders_batch", err.to_string())
            })?;
            sqlx::query_as::<_, RawAncestryRow>(
                "SELECT fh.folder_id, fh.parent_folder_id, fh.is_root, fh.is_project,
                        fh.slug, fh.slug_fold, fh.write_lock_json IS NOT NULL AS write_locked,
                        fh.lifecycle_state, fh.cover_note_id, fh.head_rev_id, fh.updated_seq
                 FROM json_each(?2) AS j
                 CROSS JOIN folder_heads fh
                 WHERE fh.space_id = ?1
                   AND fh.parent_folder_id = j.value
                   AND fh.slug_fold = CASE WHEN j.value = ?3 THEN ?4 ELSE ?5 END
                   AND fh.lifecycle_state = 'active'
                   AND fh.is_root = 0
                   AND fh.is_project = 0",
            )
            .bind(space_id.as_str())
            .bind(encoded)
            .bind(root_folder_id.as_str())
            .bind(PROJECT_ABILITIES_FOLDER_SLUG)
            .bind(ABILITIES_FOLDER_SLUG)
            .fetch(&mut **conn)
        }
        BackendConn::Postgres(conn) => sqlx::query_as::<_, RawAncestryRow>(
            "SELECT fh.folder_id, fh.parent_folder_id, fh.is_root, fh.is_project,
                    fh.slug, fh.slug_fold, fh.write_lock_json IS NOT NULL AS write_locked,
                    fh.lifecycle_state, fh.cover_note_id, fh.head_rev_id, fh.updated_seq
             FROM unnest($2::text[]) AS p(parent_id)
             JOIN folder_heads fh ON fh.parent_folder_id = p.parent_id
             WHERE fh.space_id = $1
               AND fh.slug_fold = CASE WHEN p.parent_id = $3 THEN $4 ELSE $5 END
               AND fh.lifecycle_state = 'active'
               AND fh.is_root = 0
               AND fh.is_project = 0",
        )
        .bind(space_id.as_str())
        .bind(&ids)
        .bind(root_folder_id.as_str())
        .bind(PROJECT_ABILITIES_FOLDER_SLUG)
        .bind(ABILITIES_FOLDER_SLUG)
        .fetch(&mut **conn),
    };
    while let Some(raw) = rows.try_next().await.map_err(|err| {
        if postgres {
            crate::runtime::pg_read_error("pg_abilities_folders_batch", err)
        } else {
            internal_not_committed("sqlite_abilities_folders_batch", err.to_string())
        }
    })? {
        let row = raw.decode()?;
        if let Some(parent_id) = row.parent_folder_id.clone() {
            out.insert(parent_id, row);
        }
    }
    Ok(out)
}

#[derive(Clone, Debug)]
pub(crate) struct NoteRevisionMetaRow {
    pub entity_key: String,
    pub raw_metadata: Vec<u8>,
    pub visibility_seq: i64,
}

#[cfg(feature = "test-support")]
pub const NOTE_REVISIONS_BATCH_WITH_INC_SQLITE_SQL: &str = NOTE_REVISIONS_BATCH_WITH_INC_SQLITE;
#[cfg(feature = "test-support")]
pub const NOTE_REVISIONS_BATCH_SQLITE_SQL: &str = NOTE_REVISIONS_BATCH_SQLITE;

const NOTE_REVISIONS_BATCH_WITH_INC_SQLITE: &str =
    "SELECT rev_id, entity_key, metadata_msgpack, visibility_seq
     FROM revisions
     WHERE space_id = ?1 AND history_incarnation = ?2
       AND +entity_type = 'note'
       AND rev_id IN (SELECT value FROM json_each(?3))";

const NOTE_REVISIONS_BATCH_SQLITE: &str =
    "SELECT rev_id, entity_key, metadata_msgpack, visibility_seq
     FROM revisions
     WHERE space_id = ?1 AND +entity_type = 'note'
       AND rev_id IN (SELECT value FROM json_each(?2))";

pub(crate) struct NoteVisibilitySnapshot {
    pub parent_folder_id: FolderId,
    pub doc_class: DocClass,
    pub memory_slot: Option<MemorySlotBinding>,
    pub lifecycle: Lifecycle,
    pub content_digest: Option<ContentDigest>,
}

pub(crate) struct NoteRevisionFacts {
    pub entity_key: String,
    pub visibility_seq: i64,
    snapshot: Result<Option<NoteVisibilitySnapshot>, PortError>,
}

impl NoteRevisionFacts {
    pub fn snapshot(&self) -> Result<Option<&NoteVisibilitySnapshot>, PortError> {
        self.snapshot
            .as_ref()
            .map(Option::as_ref)
            .map_err(Clone::clone)
    }
}

pub(crate) async fn load_note_revision_facts_batch_tx(
    tx: &mut BackendConn<'_>,
    space_id: &SpaceId,
    rev_ids: &[RevisionId],
    incarnation: Option<&[u8]>,
) -> Result<BTreeMap<RevisionId, NoteRevisionFacts>, PortError> {
    map_note_revisions_batch_tx(tx, space_id, rev_ids, incarnation, |row| {
        // Drop titles and schema fields per row. Report decode and payload errors only
        // after the caller has checked live access and matched the requested note.
        let snapshot =
            RevisionMetadataEnvelope::decode(&row.raw_metadata).map(|env| match env.payload {
                RevisionMetadataPayload::Note(note) => Some(NoteVisibilitySnapshot {
                    parent_folder_id: note.parent_folder_id,
                    doc_class: note.doc_class,
                    memory_slot: note.memory_slot,
                    lifecycle: note.lifecycle,
                    content_digest: note.content_digest,
                }),
                _ => None,
            });
        Ok(NoteRevisionFacts {
            entity_key: row.entity_key,
            visibility_seq: row.visibility_seq,
            snapshot,
        })
    })
    .await
}

pub(crate) async fn load_note_revisions_batch_tx(
    tx: &mut BackendConn<'_>,
    space_id: &SpaceId,
    rev_ids: &[RevisionId],
    incarnation: Option<&[u8]>,
    remaining: &mut usize,
) -> Result<BTreeMap<RevisionId, NoteRevisionMetaRow>, PortError> {
    map_note_revisions_batch_tx(tx, space_id, rev_ids, incarnation, |row| {
        charge_metadata(remaining, row.raw_metadata.len())?;
        Ok(row)
    })
    .await
}

async fn map_note_revisions_batch_tx<T>(
    tx: &mut BackendConn<'_>,
    space_id: &SpaceId,
    rev_ids: &[RevisionId],
    incarnation: Option<&[u8]>,
    mut project: impl FnMut(NoteRevisionMetaRow) -> Result<T, PortError>,
) -> Result<BTreeMap<RevisionId, T>, PortError> {
    let mut out = BTreeMap::new();
    if rev_ids.is_empty() {
        return Ok(out);
    }
    type RawRev = (String, String, Vec<u8>, i64);
    let postgres = tx.is_postgres();
    for chunk in rev_ids.chunks(200) {
        let ids: Vec<&str> = chunk.iter().map(RevisionId::as_str).collect();
        let mut rows = match (&mut *tx, incarnation) {
            (BackendConn::Sqlite(conn), Some(inc)) => {
                let encoded = serde_json::to_string(&ids)
                    .map_err(|err| internal_not_committed("encode_rev_batch", err.to_string()))?;
                sqlx::query_as::<_, RawRev>(NOTE_REVISIONS_BATCH_WITH_INC_SQLITE)
                    .bind(space_id.as_str())
                    .bind(inc)
                    .bind(encoded)
                    .fetch(&mut **conn)
            }
            (BackendConn::Sqlite(conn), None) => {
                let encoded = serde_json::to_string(&ids)
                    .map_err(|err| internal_not_committed("encode_rev_batch", err.to_string()))?;
                sqlx::query_as::<_, RawRev>(NOTE_REVISIONS_BATCH_SQLITE)
                    .bind(space_id.as_str())
                    .bind(encoded)
                    .fetch(&mut **conn)
            }
            (BackendConn::Postgres(conn), Some(inc)) => sqlx::query_as::<_, RawRev>(
                "SELECT rev_id, entity_key, metadata_msgpack, visibility_seq
                     FROM revisions
                     WHERE space_id = $1 AND history_incarnation = $2
                       AND entity_type = 'note'
                       AND rev_id = ANY($3::text[])",
            )
            .bind(space_id.as_str())
            .bind(inc)
            .bind(&ids)
            .fetch(&mut **conn),
            (BackendConn::Postgres(conn), None) => sqlx::query_as::<_, RawRev>(
                "SELECT rev_id, entity_key, metadata_msgpack, visibility_seq
                     FROM revisions
                     WHERE space_id = $1 AND entity_type = 'note'
                       AND rev_id = ANY($2::text[])",
            )
            .bind(space_id.as_str())
            .bind(&ids)
            .fetch(&mut **conn),
        };
        while let Some((rev_raw, entity_key, raw_metadata, visibility_seq)) =
            rows.try_next().await.map_err(|error| {
                if postgres {
                    crate::runtime::pg_read_error("pg_note_revs_batch", error)
                } else {
                    internal_not_committed("sqlite_note_revs_batch", error.to_string())
                }
            })?
        {
            let projected = project(NoteRevisionMetaRow {
                entity_key,
                raw_metadata,
                visibility_seq,
            })?;
            let rev_id = RevisionId::parse(&rev_raw)
                .map_err(|_| internal_not_committed("corrupt_note_rev_batch", "invalid rev_id"))?;
            out.insert(rev_id, projected);
        }
    }
    Ok(out)
}

pub(crate) fn combine_lifecycle(a: Lifecycle, b: Lifecycle) -> Lifecycle {
    match (a, b) {
        (Lifecycle::Purged, _) | (_, Lifecycle::Purged) => Lifecycle::Purged,
        (Lifecycle::Trashed, _) | (_, Lifecycle::Trashed) => Lifecycle::Trashed,
        (Lifecycle::Active, Lifecycle::Active) => Lifecycle::Active,
    }
}

#[derive(Clone, Debug)]
pub(crate) struct FolderAncestryFacts {
    pub ancestors: Vec<FolderId>,
    pub ancestor_revisions: Vec<RevisionId>,
    pub write_locked: bool,
    /// Whether a note placed directly in this folder is a logical root child.
    pub is_root_child: bool,
    pub folder_path: String,
    /// Only unmarked leaf folders can serve as ability directories.
    leaf_name: FolderName,
    pub project: Option<FolderId>,
    /// Disjoint from both project and unassigned ordinary content.
    pub space_service: bool,
    pub cover_note: Option<NoteId>,
    /// Most restrictive lifecycle across this folder and all of its ancestors.
    pub folder_lifecycle: Lifecycle,
}

impl FolderAncestryFacts {
    pub(crate) fn root(row: AncestryRow) -> Self {
        debug_assert!(row.is_root);
        Self {
            ancestors: vec![row.folder_id.clone()],
            ancestor_revisions: vec![row.head_rev_id],
            write_locked: row.write_locked,
            is_root_child: true,
            folder_path: String::new(),
            leaf_name: FolderName::Ordinary,
            project: row.is_project.then_some(row.folder_id),
            space_service: false,
            cover_note: row.cover_note,
            folder_lifecycle: row.lifecycle,
        }
    }

    /// The direct parent of an ability directory must own the scope.
    /// A more distant project does not make an arbitrary subfolder eligible.
    pub(crate) fn ability_scope(&self, space: &Space) -> Option<AbilityScope> {
        use notarium_core::auth::SpaceKind;

        if self.folder_lifecycle != Lifecycle::Active {
            return None;
        }
        let parent = self.ancestors.get(1)?;
        let under_root = self.ancestors.len() == 2;
        match (self.leaf_name, under_root, self.project.as_ref()) {
            (FolderName::Abilities, true, None) => Some(if space.kind == SpaceKind::Instance {
                AbilityScope::Instance
            } else {
                AbilityScope::Space(space.id.clone())
            }),
            (FolderName::ProjectAbilities, true, Some(project))
            | (FolderName::Abilities, false, Some(project))
                if project == parent && space.kind != SpaceKind::Instance =>
            {
                Some(AbilityScope::Project(FolderRef {
                    space_id: space.id.clone(),
                    folder_id: project.clone(),
                }))
            }
            _ => None,
        }
    }

    /// The caller's folder mutation class selects a grant. Even a Profile-only
    /// grant must use the folder's assignment when mutating the folder itself.
    pub(crate) fn for_folder(&self, space: &Space, class: DocClass) -> ResourceFacts {
        ResourceFacts {
            space: space.clone(),
            class,
            project: self.project.clone(),
            ancestor_folders: self.ancestors.clone(),
            space_ability: class == DocClass::Skill
                && self.ancestors.len() == 2
                && self.leaf_name == FolderName::Abilities,
            folder_write_locked: self.write_locked,
            note: None,
        }
    }

    /// Apply document-specific boundaries on a copy of the folder facts. Two
    /// notes in the same root folder can have different authorization scopes.
    pub(crate) fn for_resource(
        self,
        space: &Space,
        class: DocClass,
        memory_slot: Option<&MemorySlotBinding>,
        note: Option<NoteId>,
    ) -> (ResourceFacts, Self) {
        self.for_resource_scope(
            space,
            class,
            memory_slot.is_some_and(MemorySlotBinding::is_project),
            note,
        )
    }

    pub(crate) fn for_resource_scope(
        mut self,
        space: &Space,
        class: DocClass,
        project_memory: bool,
        note: Option<NoteId>,
    ) -> (ResourceFacts, Self) {
        self.space_service |= class.is_space_service(self.is_root_child, project_memory);
        if self.space_service {
            self.project = None;
        }
        let facts = ResourceFacts {
            note,
            ..self.for_folder(space, class)
        };
        (facts, self)
    }

    pub(crate) fn note_provenance(
        &self,
        note: &NoteId,
        slug: &str,
        title: String,
        principal: PrincipalId,
        modified_at: Timestamp,
    ) -> notarium_core::ports::NoteProvenance {
        let path = if self.folder_path.is_empty() {
            format!("{slug}.md")
        } else {
            format!("{}/{slug}.md", self.folder_path)
        };
        notarium_core::ports::NoteProvenance {
            title,
            path,
            project: self.project.clone(),
            principal,
            modified_at,
            folder_page: self.cover_note.as_ref() == Some(note),
        }
    }
}

/// An individual Space skill approval does not grant access to its directory.
pub(crate) fn note_folders_visible(auth: &EngineAuthContext, facts: &ResourceFacts) -> bool {
    facts.project.is_some() || auth.can_access_space_wide(&facts.space.id)
}

pub(crate) fn note_parent(
    auth: Option<&EngineAuthContext>,
    facts: &ResourceFacts,
    parent: FolderId,
    root: &FolderId,
) -> Option<FolderId> {
    (&parent != root && auth.is_none_or(|a| note_folders_visible(a, facts))).then_some(parent)
}

/// Transaction-scoped memoization cache for `folder_heads` rows and computed `FolderAncestryFacts`
/// so multi-item read transactions (`recent_activity`, `read_changes`, `hydrate_cards`, `ChangeSeed`)
/// resolve 256-deep folder chains in `O(unique folders)` instead of `O(items * depth)` SQL queries.
#[derive(Default)]
pub(crate) struct FolderAncestryCache {
    rows: HashMap<(SpaceId, FolderId), AncestryRow>,
    missing: HashSet<(SpaceId, FolderId)>,
    snapshot: Option<(HistoryScope, SpaceSeq)>,
    resolved: HashMap<(SpaceId, FolderId, bool), FolderAncestryFacts>,
}

#[derive(Clone)]
pub(crate) struct AncestryRow {
    pub(crate) folder_id: FolderId,
    pub(crate) parent_folder_id: Option<FolderId>,
    pub(crate) is_root: bool,
    pub(crate) is_project: bool,
    pub(crate) slug: String,
    pub(crate) slug_fold: String,
    pub(crate) write_locked: bool,
    pub(crate) lifecycle: Lifecycle,
    pub(crate) cover_note: Option<NoteId>,
    pub(crate) head_rev_id: RevisionId,
    pub(crate) updated_seq: Option<SpaceSeq>,
}

/// Access checks need the same narrow projection for a single folder and for
/// a batch. Descriptions and display names can be large on every ancestor.
#[derive(sqlx::FromRow)]
pub(crate) struct RawAncestryRow {
    folder_id: String,
    parent_folder_id: Option<String>,
    is_root: i32,
    is_project: i32,
    slug: String,
    slug_fold: String,
    write_locked: bool,
    lifecycle_state: String,
    cover_note_id: Option<String>,
    head_rev_id: String,
    updated_seq: i64,
}

impl RawAncestryRow {
    pub(crate) const SELECT: &str =
        "SELECT folder_id, parent_folder_id, is_root, is_project, slug, slug_fold,
                write_lock_json IS NOT NULL AS write_locked, lifecycle_state, cover_note_id,
                head_rev_id, updated_seq
         FROM folder_heads WHERE space_id = $1 AND folder_id = $2";

    pub(crate) fn from_sqlite(row: &rusqlite::Row<'_>) -> rusqlite::Result<Self> {
        Ok(Self {
            folder_id: row.get(0)?,
            parent_folder_id: row.get(1)?,
            is_root: row.get(2)?,
            is_project: row.get(3)?,
            slug: row.get(4)?,
            slug_fold: row.get(5)?,
            write_locked: row.get(6)?,
            lifecycle_state: row.get(7)?,
            cover_note_id: row.get(8)?,
            head_rev_id: row.get(9)?,
            updated_seq: row.get(10)?,
        })
    }

    pub(crate) fn decode(self) -> Result<AncestryRow, PortError> {
        Ok(AncestryRow {
            folder_id: FolderId::parse(&self.folder_id)
                .map_err(|_| internal_not_committed("corrupt_folder_id", "invalid folder_id"))?,
            parent_folder_id: self
                .parent_folder_id
                .as_deref()
                .map(FolderId::parse)
                .transpose()
                .map_err(|_| {
                    internal_not_committed("corrupt_parent_folder", "invalid parent_folder_id")
                })?,
            is_root: self.is_root != 0,
            is_project: self.is_project != 0,
            slug: self.slug,
            slug_fold: self.slug_fold,
            write_locked: self.write_locked,
            lifecycle: lifecycle_from_db(&self.lifecycle_state)?,
            cover_note: self
                .cover_note_id
                .as_deref()
                .map(NoteId::parse)
                .transpose()
                .map_err(|_| {
                    internal_not_committed("corrupt_cover_note", "invalid cover_note_id")
                })?,
            head_rev_id: RevisionId::parse(&self.head_rev_id)
                .map_err(|_| internal_not_committed("corrupt_folder_rev", "invalid head_rev_id"))?,
            updated_seq: Some(i64_to_space_seq(self.updated_seq)?),
        })
    }
}

impl AncestryRow {
    pub(crate) fn from_revision(
        rev: crate::runtime::StoredRevisionRecord,
    ) -> Result<Self, PortError> {
        Self::from_metadata(rev.revision_id, rev.visibility_seq, rev.metadata)
    }

    fn from_metadata(
        revision_id: RevisionId,
        visibility_seq: SpaceSeq,
        metadata: RevisionMetadataEnvelope,
    ) -> Result<Self, PortError> {
        let RevisionMetadataPayload::Folder(row) = metadata.payload else {
            return Err(internal_not_committed(
                "corrupt_folder_revision",
                "expected folder metadata",
            ));
        };
        Ok(Self {
            folder_id: row.folder_id,
            parent_folder_id: row.parent_folder_id,
            is_root: row.is_root,
            is_project: row.is_project,
            slug: row.slug,
            slug_fold: row.slug_fold,
            write_locked: row.write_locked,
            lifecycle: row.lifecycle,
            cover_note: row.cover_note_id,
            head_rev_id: revision_id,
            updated_seq: Some(visibility_seq),
        })
    }
}

impl From<&crate::runtime::FolderHeadRow> for AncestryRow {
    fn from(row: &crate::runtime::FolderHeadRow) -> Self {
        Self {
            folder_id: row.folder_id.clone(),
            parent_folder_id: row.parent_folder_id.clone(),
            is_root: row.is_root,
            is_project: row.is_project,
            slug: row.slug.clone(),
            slug_fold: row.slug_fold.clone(),
            write_locked: row.write_locked,
            lifecycle: row.lifecycle,
            cover_note: row.cover_note_id.clone(),
            head_rev_id: row.head_rev_id.clone(),
            updated_seq: row.updated_seq,
        }
    }
}

/// Shared by the SQLx, native SQLite and historical readers. Walk from the
/// leaf up to the root (or a cached ancestor), then resolve project boundaries
/// in path order without materializing intermediate paths.
#[derive(Default)]
pub(crate) struct FolderChain {
    rows: Vec<AncestryRow>,
    visited: HashSet<FolderId>,
}

impl FolderChain {
    pub(crate) fn push(&mut self, row: AncestryRow) -> Result<FolderId, PortError> {
        if self.rows.len() >= MAX_FOLDER_DEPTH {
            return Err(internal_not_committed(
                "folder_depth_exceeded",
                "folder tree exceeded MAX_FOLDER_DEPTH",
            ));
        }
        if !self.visited.insert(row.folder_id.clone()) {
            return Err(internal_not_committed(
                "folder_cycle_detected",
                "corrupt cycle in folder_heads",
            ));
        }
        let parent = row.parent_folder_id.clone().ok_or_else(|| {
            internal_not_committed(
                "non_root_missing_parent",
                "non-root folder missing parent_folder_id",
            )
        })?;
        self.rows.push(row);
        Ok(parent)
    }

    pub(crate) fn resolve(
        self,
        mut base: FolderAncestryFacts,
    ) -> Result<FolderAncestryFacts, PortError> {
        let Some(leaf) = self.rows.first() else {
            return Ok(base);
        };
        if self.rows.len() + base.ancestors.len() > MAX_FOLDER_DEPTH + 1 {
            return Err(internal_not_committed(
                "folder_depth_exceeded",
                "folder tree exceeded MAX_FOLDER_DEPTH",
            ));
        }
        if base.ancestors.iter().any(|id| self.visited.contains(id)) {
            return Err(internal_not_committed(
                "folder_cycle_detected",
                "corrupt cycle in folder_heads",
            ));
        }
        // Only the Space-level .abilities interrupts inheritance. A project's
        // .abilities directory (or .project-abilities at the root) stays in it.
        if base.is_root_child
            && self
                .rows
                .last()
                .is_some_and(|row| row.slug_fold == notarium_syntax::ability::ABILITIES_FOLDER_SLUG)
        {
            base.space_service = true;
            base.project = None;
        }
        base.leaf_name = if leaf.is_project {
            FolderName::Ordinary
        } else {
            FolderName::classify(&leaf.slug_fold)
        };
        base.cover_note = leaf.cover_note.clone();
        base.is_root_child = false;
        base.folder_path
            .reserve(self.rows.iter().map(|row| row.slug.len() + 1).sum());
        for row in self.rows.iter().rev() {
            if !base.folder_path.is_empty() {
                base.folder_path.push('/');
            }
            base.folder_path.push_str(&row.slug);
            if row.is_project && !base.space_service {
                base.project = Some(row.folder_id.clone());
            }
            base.write_locked |= row.write_locked;
            base.folder_lifecycle = combine_lifecycle(base.folder_lifecycle, row.lifecycle);
        }
        (base.ancestors, base.ancestor_revisions) = self
            .rows
            .into_iter()
            .map(|row| (row.folder_id, row.head_rev_id))
            .chain(base.ancestors.into_iter().zip(base.ancestor_revisions))
            .unzip();
        Ok(base)
    }
}

/// Resolve current visibility in one head/fence batch, sharing ancestry
/// across every note in the same folder and keeping historical facts separate.
pub(crate) struct SearchHead {
    pub facts: ResourceFacts,
    pub revision: RevisionId,
    pub active: bool,
}

pub(crate) async fn live_search_batch(
    tx: &mut BackendConn<'_>,
    space: &crate::SpaceRecord,
    notes: &[NoteId],
    folders: &mut FolderAncestryCache,
) -> Result<BTreeMap<NoteId, SearchHead>, PortError> {
    if notes.is_empty() {
        return Ok(BTreeMap::new());
    }
    let fenced = load_purge_fenced_notes_batch_tx(tx, &space.scope.space_id, notes).await?;
    let unfenced: Vec<_> = notes
        .iter()
        .filter(|id| !fenced.contains(*id))
        .cloned()
        .collect();
    let heads = load_note_heads_batch_tx(tx, &space.scope.space_id, &unfenced).await?;
    let parent_folders: Vec<FolderId> = heads
        .values()
        .filter(|head| {
            head.lifecycle == Lifecycle::Active && head.doc_class != DocClass::EncryptedNote
        })
        .map(|head| head.parent_folder_id.clone())
        .collect();
    folders
        .preload_batch_tx(tx, &space.scope.space_id, &parent_folders)
        .await?;
    let mut live = BTreeMap::new();
    for (id, head) in heads {
        if head.lifecycle != Lifecycle::Active || head.doc_class == DocClass::EncryptedNote {
            continue;
        }
        let (facts, ancestry) = folders
            .build_resource_facts_tx(
                tx,
                &space.space,
                &head.parent_folder_id,
                head.doc_class,
                head.memory_slot.as_ref(),
                Some(id.clone()),
                false,
            )
            .await?;
        live.insert(
            id,
            SearchHead {
                facts,
                revision: head.head_rev_id,
                active: folders.all_active(&space.space.id, &ancestry.ancestors),
            },
        );
    }
    Ok(live)
}

// Read-only placement queries keep the same selected cut across short
// transactions. A full history of independent moves can require a lookup
// at every level of one path. If a batch outlives its snapshot, finish
// one path at a time under the original caller deadline.
pub(crate) async fn read_placement_batches<K: Ord, V, F>(
    budget: &notarium_core::ports::CallBudget,
    ids: &[NoteId],
    mut read: impl FnMut(Vec<NoteId>, notarium_core::ports::CallBudget) -> F,
) -> Result<BTreeMap<K, V>, PortError>
where
    F: Future<Output = Result<BTreeMap<K, V>, PortError>>,
{
    if ids.len() > 200 {
        return Err(DomainError::validation(ValidationReason::InvalidLimit).into());
    }
    let deadline = CommandDeadline::start(budget, "read_placements");
    let mut result = BTreeMap::new();
    let mut pending = ids;
    let mut limit = if budget.remaining >= crate::runtime::PG_READ_SNAPSHOT_LIMIT * 2 {
        ids.len().clamp(1, 200)
    } else {
        8
    };
    loop {
        let (batch, rest) = pending.split_at(pending.len().min(limit));
        let mut attempt = budget.clone();
        attempt.remaining = deadline.remaining(budget)?;
        match read(batch.to_vec(), attempt).await {
            Err(PortError::DeadlineExceeded(_)) if batch.len() > 1 => {
                limit = if limit > 8 { 8 } else { 1 };
                continue;
            }
            rows => result.extend(rows?),
        }
        if rest.is_empty() {
            return Ok(result);
        }
        pending = rest;
    }
}

type HistoricalFolderInterval = (SpaceSeq, Option<SpaceSeq>, Option<AncestryRow>);
type ResolvedHistoricalAncestry = (SpaceSeq, Option<SpaceSeq>, FolderAncestryFacts);

/// Cross-cut memoization cache for historical folder ancestry queries.
/// Reuses live `FolderAncestryCache` rows when `updated_seq <= cutoff`, caches
/// historical revision validity intervals `[rev_vis_seq, next_change_seq)` (including
/// negative intervals for missing folders), and caches resolved ancestry chains
/// across their intersected validity intervals so multi-item pages across distinct
/// publication cuts avoid repeated ancestor walks.
#[derive(Default)]
pub(crate) struct HistoricalFolderCache {
    // When a folder moved, its old parent may be absent from every
    // preloaded live chain. Fetch that branch once, not once per level.
    other_branches: FolderAncestryCache,
    intervals: HashMap<(SpaceId, FolderId), Vec<HistoricalFolderInterval>>,
    resolved: HashMap<(SpaceId, FolderId), Vec<ResolvedHistoricalAncestry>>,
}

/// A revision still at the head follows folder moves. Once superseded it
/// also requires access at write time, even when the requested cut is later.
#[derive(Clone, Default)]
pub(crate) struct RevisionAccess {
    /// Resolve this placement if the selected head changes during hydration.
    pub deferred_origin: Option<SpaceSeq>,
    pub original: Option<Box<(ResourceFacts, Lifecycle)>>,
}

/// Only resolve the write-time placement if a selected head actually
/// becomes historical between reading its metadata and loading the blob.
#[derive(Clone)]
pub(crate) struct DeferredOrigin {
    at: SpaceSeq,
    parent: FolderId,
    slot: Option<MemorySlotBinding>,
}

impl DeferredOrigin {
    pub async fn load(
        &self,
        tx: &mut BackendConn<'_>,
        space: &crate::SpaceRecord,
        live: &FolderAncestryCache,
        origins: &mut HistoricalFolderCache,
        class: DocClass,
        note: &NoteId,
    ) -> Result<(ResourceFacts, Lifecycle), PortError> {
        let (facts, ancestry) = origins
            .build_resource_facts_at_cut_tx(
                tx,
                &space.scope,
                &space.space,
                self.at,
                live,
                &self.parent,
                class,
                self.slot.as_ref(),
                Some(note.clone()),
                false,
            )
            .await?;
        Ok((facts, ancestry.folder_lifecycle))
    }
}

impl RevisionAccess {
    pub fn defer(
        &self,
        parent: &FolderId,
        slot: Option<&MemorySlotBinding>,
    ) -> Option<DeferredOrigin> {
        self.deferred_origin.map(|at| DeferredOrigin {
            at,
            parent: parent.clone(),
            slot: slot.cloned(),
        })
    }

    pub fn visible_to(&self, auth: &EngineAuthContext) -> bool {
        self.original.as_deref().is_none_or(|(facts, lifecycle)| {
            *lifecycle != Lifecycle::Purged && auth.can_view_resource(facts).is_ok()
        })
    }
}

impl HistoricalFolderCache {
    pub(crate) async fn preload_missing_tx(
        &mut self,
        tx: &mut BackendConn<'_>,
        space_id: &SpaceId,
        live: &FolderAncestryCache,
        folder_ids: &[FolderId],
        cutoff: SpaceSeq,
    ) -> Result<(), PortError> {
        let missing: Vec<FolderId> = folder_ids
            .iter()
            .filter(|folder| {
                let key = (space_id.clone(), (*folder).clone());
                !live.rows.contains_key(&key) && !self.other_branches.rows.contains_key(&key)
            })
            .cloned()
            .collect();
        if !missing.is_empty() {
            self.other_branches
                .preload_until_tx(tx, space_id, &missing, cutoff.get() as i64)
                .await?;
        }
        Ok(())
    }

    pub(crate) fn read_historical_rows(&self) -> bool {
        !self.intervals.is_empty()
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn revision_access_tx(
        &mut self,
        tx: &mut BackendConn<'_>,
        space: &crate::SpaceRecord,
        folders: &FolderAncestryCache,
        cutoff: SpaceSeq,
        recorded_at: SpaceSeq,
        is_head: bool,
        selected: &ResourceFacts,
        slot: Option<&MemorySlotBinding>,
        lifecycle: Lifecycle,
    ) -> Result<RevisionAccess, PortError> {
        if recorded_at == cutoff || is_head {
            return Ok(RevisionAccess {
                deferred_origin: (recorded_at != cutoff).then_some(recorded_at),
                original: None,
            });
        }
        let parent = selected
            .ancestor_folders
            .first()
            .ok_or(DomainError::ResourceNotFound)?;
        let (original, ancestry) = self
            .build_resource_facts_at_cut_tx(
                tx,
                &space.scope,
                &space.space,
                recorded_at,
                folders,
                parent,
                selected.class,
                slot,
                selected.note.clone(),
                false,
            )
            .await?;
        Ok(RevisionAccess {
            deferred_origin: None,
            original: Some(Box::new((
                original,
                combine_lifecycle(lifecycle, ancestry.folder_lifecycle),
            ))),
        })
    }

    async fn load_row_with_bounds_at_cut_opt(
        &mut self,
        tx: &mut BackendConn<'_>,
        scope: &HistoryScope,
        cutoff: SpaceSeq,
        live: &FolderAncestryCache,
        folder: &FolderId,
    ) -> Result<Option<(AncestryRow, SpaceSeq, Option<SpaceSeq>)>, PortError> {
        let key = (scope.space_id.clone(), folder.clone());
        if let Some(row) = live.rows.get(&key)
            && let Some(seq) = row.updated_seq
            && seq <= cutoff
        {
            return Ok(Some((row.clone(), seq, None)));
        }
        if let Some(entries) = self.intervals.get(&key)
            && let Some((lo, hi, row)) = entries
                .iter()
                .find(|(lo, hi, _)| *lo <= cutoff && hi.is_none_or(|next| cutoff < next))
        {
            return Ok(row.clone().map(|r| (r, *lo, *hi)));
        }
        if !live.rows.contains_key(&key) {
            if !self.other_branches.rows.contains_key(&key) {
                self.other_branches
                    .preload_until_tx(
                        tx,
                        &scope.space_id,
                        std::slice::from_ref(folder),
                        cutoff.get() as i64,
                    )
                    .await?;
            }
            if let Some(row) = self.other_branches.rows.get(&key)
                && let Some(seq) = row.updated_seq
                && seq <= cutoff
            {
                return Ok(Some((row.clone(), seq, None)));
            }
        }
        let interval = folder_interval_tx(tx, scope, folder, cutoff).await?;
        let (lo, hi, row) = (interval.0, interval.1, interval.2.clone());
        self.intervals.entry(key).or_default().push(interval);
        Ok(row.map(|r| (r, lo, hi)))
    }

    async fn load_row_with_bounds_at_cut(
        &mut self,
        tx: &mut BackendConn<'_>,
        scope: &HistoryScope,
        cutoff: SpaceSeq,
        live: &FolderAncestryCache,
        folder: &FolderId,
    ) -> Result<(AncestryRow, SpaceSeq, Option<SpaceSeq>), PortError> {
        self.load_row_with_bounds_at_cut_opt(tx, scope, cutoff, live, folder)
            .await?
            .ok_or_else(|| DomainError::validation(ValidationReason::CursorStale).into())
    }

    pub(crate) async fn load_ancestry_at_cut_tx(
        &mut self,
        tx: &mut BackendConn<'_>,
        scope: &HistoryScope,
        cutoff: SpaceSeq,
        live: &FolderAncestryCache,
        folder_id: &FolderId,
        require_active_folders: bool,
    ) -> Result<FolderAncestryFacts, PortError> {
        let combine_hi = |a: Option<SpaceSeq>, b: Option<SpaceSeq>| match (a, b) {
            (Some(x), Some(y)) => Some(x.min(y)),
            (x, y) => x.or(y),
        };
        let mut chain = FolderChain::default();
        let mut current = folder_id.clone();
        let mut max_lo = SpaceSeq::ZERO;
        let mut min_hi: Option<SpaceSeq> = None;
        let facts = loop {
            if let Some(entries) = self
                .resolved
                .get(&(scope.space_id.clone(), current.clone()))
                && let Some((lo, hi, base)) = entries
                    .iter()
                    .find(|(lo, hi, _)| *lo <= cutoff && hi.is_none_or(|next| cutoff < next))
            {
                max_lo = max_lo.max(*lo);
                min_hi = combine_hi(min_hi, *hi);
                let resolved = chain.resolve(base.clone())?;
                if current != *folder_id {
                    self.resolved
                        .entry((scope.space_id.clone(), folder_id.clone()))
                        .or_default()
                        .push((max_lo, min_hi, resolved.clone()));
                }
                break resolved;
            }
            let (row, lo, hi) = self
                .load_row_with_bounds_at_cut(tx, scope, cutoff, live, &current)
                .await?;
            max_lo = max_lo.max(lo);
            min_hi = combine_hi(min_hi, hi);
            if row.is_root {
                let resolved = chain.resolve(FolderAncestryFacts::root(row))?;
                self.resolved
                    .entry((scope.space_id.clone(), folder_id.clone()))
                    .or_default()
                    .push((max_lo, min_hi, resolved.clone()));
                break resolved;
            }
            current = chain.push(row)?;
        };
        if require_active_folders && facts.folder_lifecycle != Lifecycle::Active {
            return Err(DomainError::ResourceNotFound.into());
        }
        Ok(facts)
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn build_resource_facts_at_cut_tx(
        &mut self,
        tx: &mut BackendConn<'_>,
        scope: &HistoryScope,
        space: &Space,
        cutoff: SpaceSeq,
        live: &FolderAncestryCache,
        parent_folder_id: &FolderId,
        class: DocClass,
        memory_slot: Option<&MemorySlotBinding>,
        note: Option<NoteId>,
        require_active_folders: bool,
    ) -> Result<(ResourceFacts, FolderAncestryFacts), PortError> {
        if scope.space_id != space.id {
            return Err(DomainError::validation(ValidationReason::ScopeMismatch).into());
        }
        let anc = self
            .load_ancestry_at_cut_tx(
                tx,
                scope,
                cutoff,
                live,
                parent_folder_id,
                require_active_folders,
            )
            .await?;
        Ok(anc.for_resource(space, class, memory_slot, note))
    }
}

// Both ends of the interval use the same history and indexed sequence.
// A missing predecessor is cached from zero through the first change.
async fn folder_interval_tx(
    tx: &mut BackendConn<'_>,
    scope: &HistoryScope,
    folder: &FolderId,
    cutoff: SpaceSeq,
) -> Result<HistoricalFolderInterval, PortError> {
    const SQL: &str = "SELECT r.rev_id, r.visibility_seq, r.metadata_msgpack, n.next_seq
        FROM (SELECT MIN(visibility_seq) AS next_seq FROM revisions
              WHERE space_id=$1 AND history_incarnation=$2 AND entity_type='folder'
                AND entity_key=$3 AND visibility_seq>$4) n
        LEFT JOIN (SELECT rev_id, visibility_seq, metadata_msgpack FROM revisions
                   WHERE space_id=$1 AND history_incarnation=$2 AND entity_type='folder'
                     AND entity_key=$3 AND visibility_seq<=$4
                   ORDER BY visibility_seq DESC, space_seq DESC LIMIT 1) r ON TRUE";
    type IntervalRow = (Option<String>, Option<i64>, Option<Vec<u8>>, Option<i64>);
    let (id, seq, bytes, next): IntervalRow =
        crate::sql_exec::on_backend!(tx, |conn| sqlx::query_as(SQL)
            .bind(scope.space_id.as_str())
            .bind(scope.incarnation.as_bytes().as_slice())
            .bind(folder.as_str())
            .bind(cutoff.get() as i64)
            .fetch_one(&mut **conn)
            .await)
        .map_err(|err| crate::runtime::pg_read_error("folder_interval", err))?;
    let next = next.map(i64_to_space_seq).transpose()?;
    match (id, seq, bytes) {
        (Some(id), Some(seq), Some(bytes)) => {
            let at = i64_to_space_seq(seq)?;
            let row = AncestryRow::from_metadata(
                RevisionId::parse(&id)?,
                at,
                RevisionMetadataEnvelope::decode(&bytes)?,
            )?;
            Ok((at, next, Some(row)))
        }
        (None, None, None) => Ok((SpaceSeq::ZERO, next, None)),
        _ => Err(internal_not_committed(
            "folder_interval",
            "incomplete folder revision",
        )),
    }
}

pub(crate) struct LiveNoteFacts {
    pub facts: ResourceFacts,
    pub lifecycle: Lifecycle,
    pub revision: RevisionId,
    pub ability_scope: Option<AbilityScope>,
}

#[cfg(feature = "test-support")]
tokio::task_local! {
    static FOLDER_REVISION_QUERIES: std::cell::Cell<usize>;
}

#[cfg(feature = "test-support")]
pub async fn count_folder_revision_queries<T>(read: impl Future<Output = T>) -> (T, usize) {
    FOLDER_REVISION_QUERIES
        .scope(std::cell::Cell::new(0), async {
            (
                read.await,
                FOLDER_REVISION_QUERIES.with(std::cell::Cell::get),
            )
        })
        .await
}

impl FolderAncestryCache {
    pub(crate) fn at_cut(scope: &HistoryScope, cutoff: SpaceSeq) -> Self {
        Self {
            snapshot: Some((scope.clone(), cutoff)),
            ..Self::default()
        }
    }

    /// One indexed predecessor per (cut, folder), batched across all cuts at
    /// each level. A child listing only needs the candidates themselves.
    pub(super) async fn preload_at_cuts_tx(
        tx: &mut BackendConn<'_>,
        scope: &HistoryScope,
        caches: &mut BTreeMap<SpaceSeq, Self>,
        mut pending: BTreeSet<(SpaceSeq, FolderId)>,
        ancestors: bool,
    ) -> Result<(), PortError> {
        // Share ancestor rows across chunks without retaining a full path
        // and revision vector for every previously checked candidate.
        for cache in caches.values_mut() {
            cache.resolved.clear();
        }
        for depth in 0..=MAX_FOLDER_DEPTH {
            if pending.is_empty() {
                break;
            }
            let keys: Vec<_> = pending
                .iter()
                .map(|(seq, id)| (seq.get(), id.as_str()))
                .collect();
            let keys = serde_json::to_string(&keys)
                .map_err(|err| internal_not_committed("folder_cut_keys", err.to_string()))?;
            let sql = if tx.is_postgres() {
                "SELECT (k.value->>0)::bigint, r.entity_key, r.rev_id,
                        r.visibility_seq, r.metadata_msgpack
                 FROM jsonb_array_elements($3::text::jsonb) k
                 CROSS JOIN LATERAL (
                     SELECT entity_key, rev_id, visibility_seq, metadata_msgpack FROM revisions
                     WHERE space_id=$1 AND history_incarnation=$2 AND entity_type='folder'
                       AND entity_key=(k.value->>1) AND visibility_seq<=(k.value->>0)::bigint
                     ORDER BY visibility_seq DESC, space_seq DESC LIMIT 1
                 ) r"
            } else {
                "SELECT json_extract(k.value, '$[0]'), r.entity_key, r.rev_id,
                        r.visibility_seq, r.metadata_msgpack
                 FROM json_each($3) k CROSS JOIN revisions r
                 WHERE r.space_id=$1 AND r.rev_id=(
                     SELECT rev_id FROM revisions
                     WHERE space_id=$1 AND history_incarnation=$2 AND entity_type='folder'
                       AND entity_key=json_extract(k.value, '$[1]')
                       AND visibility_seq<=json_extract(k.value, '$[0]')
                     ORDER BY visibility_seq DESC, space_seq DESC LIMIT 1
                 )"
            };
            #[cfg(feature = "test-support")]
            let _ = FOLDER_REVISION_QUERIES.try_with(|count| count.set(count.get() + 1));
            let rows: Vec<(i64, String, String, i64, Vec<u8>)> =
                crate::sql_exec::on_backend!(tx, |conn| sqlx::query_as(sql)
                    .bind(scope.space_id.as_str())
                    .bind(scope.incarnation.as_bytes().as_slice())
                    .bind(&keys)
                    .fetch_all(&mut **conn)
                    .await)
                .map_err(|err| crate::runtime::pg_read_error("folder_cut_revisions", err))?;
            let mut parents = BTreeSet::new();
            for (cut, key, revision, visibility, metadata) in rows {
                let seq = i64_to_space_seq(cut)?;
                let row = AncestryRow::from_metadata(
                    RevisionId::parse(&revision)?,
                    i64_to_space_seq(visibility)?,
                    RevisionMetadataEnvelope::decode(&metadata)?,
                )?;
                if row.folder_id.as_str() != key || !pending.remove(&(seq, row.folder_id.clone())) {
                    return Err(internal_not_committed(
                        "folder_cut_revisions",
                        "invalid key",
                    ));
                }
                if ancestors
                    && (depth > 0 || (!row.is_project && row.lifecycle != Lifecycle::Purged))
                    && let Some(parent) = &row.parent_folder_id
                {
                    parents.insert((seq, parent.clone()));
                }
                caches
                    .entry(seq)
                    .or_insert_with(|| Self::at_cut(scope, seq))
                    .insert_preloaded_row(scope.space_id.clone(), row);
            }
            for (seq, id) in pending {
                caches
                    .entry(seq)
                    .or_insert_with(|| Self::at_cut(scope, seq))
                    .missing
                    .insert((scope.space_id.clone(), id));
            }
            parents.retain(|(seq, id)| {
                let cache = &caches[seq];
                cache.cached_row(&scope.space_id, id).is_none()
                    && !cache
                        .missing
                        .contains(&(scope.space_id.clone(), id.clone()))
            });
            pending = parents;
        }
        Ok(())
    }

    pub(crate) fn insert_preloaded_row(&mut self, space_id: SpaceId, row: impl Into<AncestryRow>) {
        let row = row.into();
        let key = (space_id, row.folder_id.clone());
        self.missing.remove(&key);
        self.rows.insert(key, row);
    }

    pub(crate) async fn get_or_load_row_opt_tx(
        &mut self,
        tx: &mut BackendConn<'_>,
        space_id: &SpaceId,
        folder_id: &FolderId,
    ) -> Result<Option<AncestryRow>, PortError> {
        let key = (space_id.clone(), folder_id.clone());
        if let Some(existing) = self.rows.get(&key) {
            return Ok(Some(existing.clone()));
        }
        if self.missing.contains(&key) {
            return Ok(None);
        }
        let Some((scope, cutoff)) = &self.snapshot else {
            // Load the rest of the live chain in one database round trip,
            // including when the caller supplied only the leaf row.
            self.preload_batch_tx(tx, space_id, std::slice::from_ref(folder_id))
                .await?;
            return Ok(self.rows.get(&key).cloned());
        };
        if &scope.space_id != space_id {
            return Err(DomainError::validation(ValidationReason::ScopeMismatch).into());
        }
        #[cfg(feature = "test-support")]
        let _ = FOLDER_REVISION_QUERIES.try_with(|count| count.set(count.get() + 1));
        let rev = crate::runtime::read_immutable_revision_tx(
            tx,
            scope,
            "folder",
            folder_id.as_str(),
            *cutoff,
        )
        .await?
        .ok_or_else(|| DomainError::validation(ValidationReason::CursorStale))?;
        let row = AncestryRow::from_revision(rev)?;
        self.rows.insert(key, row.clone());
        Ok(Some(row))
    }

    pub(crate) fn any_updated_after(
        &self,
        space_id: &SpaceId,
        folders: &[FolderId],
        cut: SpaceSeq,
    ) -> bool {
        folders.iter().any(|folder_id| {
            self.rows
                .get(&(space_id.clone(), folder_id.clone()))
                .is_none_or(|row| row.updated_seq.is_none_or(|seq| seq > cut))
        })
    }

    /// Preload all live `folder_heads` rows along the ancestor chains of
    /// `folder_ids` in one deduplicating recursive CTE per chunk so batched
    /// multi-note/multi-folder loops never perform `O(items * depth)` SQL
    /// roundtrips.
    pub(crate) async fn preload_batch_tx(
        &mut self,
        tx: &mut BackendConn<'_>,
        space_id: &SpaceId,
        folder_ids: &[FolderId],
    ) -> Result<(), PortError> {
        self.preload_until_tx(tx, space_id, folder_ids, i64::MAX)
            .await
    }

    // A changed ancestor can point into an entirely unrelated live tree.
    // Keep that one row for later cuts, but never expand through it.
    async fn preload_until_tx(
        &mut self,
        tx: &mut BackendConn<'_>,
        space_id: &SpaceId,
        folder_ids: &[FolderId],
        cutoff: i64,
    ) -> Result<(), PortError> {
        if self.snapshot.is_some() || folder_ids.is_empty() {
            return Ok(());
        }
        let mut missing: Vec<String> = Vec::new();
        let mut seen: BTreeSet<&str> = BTreeSet::new();
        for fid in folder_ids {
            let key = (space_id.clone(), fid.clone());
            if seen.insert(fid.as_str())
                && !self.rows.contains_key(&key)
                && !self.missing.contains(&key)
            {
                missing.push(fid.as_str().to_owned());
            }
        }
        if missing.is_empty() {
            return Ok(());
        }
        for chunk in missing.chunks(200) {
            let rows: Vec<RawAncestryRow> = match tx {
                BackendConn::Sqlite(conn) => {
                    let seed_json = serde_json::to_string(chunk)
                        .map_err(|_| DomainError::validation(ValidationReason::InvalidState))?;
                    sqlx::query_as(
                        "WITH RECURSIVE anc(
                             folder_id, parent_folder_id, is_root, is_project, slug, slug_fold,
                             write_locked, lifecycle_state, cover_note_id, head_rev_id, updated_seq
                         ) AS (
                             SELECT f.folder_id, f.parent_folder_id, CAST(f.is_root AS INTEGER),
                                    CAST(f.is_project AS INTEGER), f.slug, f.slug_fold, f.write_lock_json IS NOT NULL,
                                    f.lifecycle_state, f.cover_note_id, f.head_rev_id, f.updated_seq
                             FROM json_each(?2) s
                             CROSS JOIN folder_heads f
                             WHERE f.space_id = ?1 AND f.folder_id = s.value
                             UNION
                             SELECT p.folder_id, p.parent_folder_id, CAST(p.is_root AS INTEGER),
                                    CAST(p.is_project AS INTEGER), p.slug, p.slug_fold, p.write_lock_json IS NOT NULL,
                                    p.lifecycle_state, p.cover_note_id, p.head_rev_id, p.updated_seq
                             FROM anc a
                             CROSS JOIN folder_heads p
                             WHERE p.space_id = ?1 AND p.folder_id = a.parent_folder_id
                               AND a.parent_folder_id IS NOT NULL AND a.is_root = 0 AND a.updated_seq <= ?3
                         )
                         SELECT folder_id, parent_folder_id, is_root, is_project, slug, slug_fold,
                                write_locked, lifecycle_state, cover_note_id, head_rev_id, updated_seq
                         FROM anc",
                    )
                    .bind(space_id.as_str())
                    .bind(&seed_json)
                    .bind(cutoff)
                    .fetch_all(&mut **conn)
                    .await
                    .map_err(|err| {
                        internal_not_committed("sqlite_preload_folder_ancestry", err.to_string())
                    })?
                }
                BackendConn::Postgres(conn) => sqlx::query_as(
                    "WITH RECURSIVE anc(
                         folder_id, parent_folder_id, is_root, is_project, slug, slug_fold,
                         write_locked, lifecycle_state, cover_note_id, head_rev_id, updated_seq
                     ) AS (
                         SELECT f.folder_id, f.parent_folder_id, CAST(f.is_root AS INTEGER),
                                CAST(f.is_project AS INTEGER), f.slug, f.slug_fold, f.write_lock_json IS NOT NULL,
                                f.lifecycle_state, f.cover_note_id, f.head_rev_id, f.updated_seq
                         FROM folder_heads f
                         WHERE f.space_id = $1 AND f.folder_id = ANY($2::text[])
                         UNION
                         SELECT p.folder_id, p.parent_folder_id, CAST(p.is_root AS INTEGER),
                                CAST(p.is_project AS INTEGER), p.slug, p.slug_fold, p.write_lock_json IS NOT NULL,
                                p.lifecycle_state, p.cover_note_id, p.head_rev_id, p.updated_seq
                         FROM anc a
                         JOIN folder_heads p
                           ON p.space_id = $1 AND p.folder_id = a.parent_folder_id
                         WHERE a.parent_folder_id IS NOT NULL AND a.is_root = 0 AND a.updated_seq <= $3
                     )
                     SELECT folder_id, parent_folder_id, is_root, is_project, slug, slug_fold,
                            write_locked, lifecycle_state, cover_note_id, head_rev_id, updated_seq
                     FROM anc",
                )
                .bind(space_id.as_str())
                .bind(chunk)
                .bind(cutoff)
                .fetch_all(&mut **conn)
                .await
                .map_err(|err| crate::runtime::pg_read_error("pg_preload_folder_ancestry", err))?,
            };
            for row in rows {
                self.insert_preloaded_row(space_id.clone(), row.decode()?);
            }
            for raw_id in chunk {
                if let Ok(fid) = FolderId::parse(raw_id) {
                    let key = (space_id.clone(), fid);
                    if !self.rows.contains_key(&key) {
                        self.missing.insert(key);
                    }
                }
            }
        }
        Ok(())
    }

    pub(crate) fn cached_row(
        &self,
        space_id: &SpaceId,
        folder_id: &FolderId,
    ) -> Option<&AncestryRow> {
        self.rows.get(&(space_id.clone(), folder_id.clone()))
    }

    pub(crate) async fn load_ancestry_tx(
        &mut self,
        tx: &mut BackendConn<'_>,
        space_id: &SpaceId,
        folder_id: &FolderId,
        require_all_active: bool,
    ) -> Result<FolderAncestryFacts, PortError> {
        if let Some((scope, _)) = &self.snapshot
            && &scope.space_id != space_id
        {
            return Err(DomainError::validation(ValidationReason::ScopeMismatch).into());
        }
        let mut chain = FolderChain::default();
        let mut current = folder_id.clone();
        let base = loop {
            let key = (space_id.clone(), current.clone(), require_all_active);
            if let Some(cached) = self.resolved.get(&key) {
                break cached.clone();
            }
            let Some(row) = self.get_or_load_row_opt_tx(tx, space_id, &current).await? else {
                return Err(DomainError::ResourceNotFound.into());
            };
            if require_all_active && row.lifecycle != Lifecycle::Active {
                return Err(DomainError::ResourceNotFound.into());
            }
            if row.is_root {
                let root = FolderAncestryFacts::root(row);
                self.resolved.insert(key, root.clone());
                break root;
            }
            current = chain.push(row)?;
        };

        if chain.rows.is_empty() {
            return Ok(base);
        }
        let facts = chain.resolve(base)?;
        self.resolved.insert(
            (space_id.clone(), folder_id.clone(), require_all_active),
            facts.clone(),
        );
        Ok(facts)
    }

    pub(crate) async fn live_note_facts(
        &mut self,
        tx: &mut BackendConn<'_>,
        space: &Space,
        note: &NoteId,
        active_only: bool,
    ) -> Result<Option<LiveNoteFacts>, PortError> {
        // Rechecks after blob reads or before event delivery need the current placement
        // and revision together with the purge fence, without large title keys.
        #[derive(sqlx::FromRow)]
        struct AccessRow {
            parent_folder_id: String,
            doc_class: String,
            head_rev_id: String,
            lifecycle_state: String,
            memory_slot_kind: Option<String>,
            memory_slot_owner: Option<String>,
            memory_slot_category: Option<String>,
        }
        let row = crate::sql_exec::on_backend!(tx, |conn| sqlx::query_as::<_, AccessRow>(
            "SELECT parent_folder_id, doc_class, head_rev_id, lifecycle_state,
                    memory_slot_kind, memory_slot_owner, memory_slot_category
             FROM note_heads WHERE space_id = $1 AND note_id = $2
               AND NOT EXISTS (SELECT 1 FROM revision_purge_fences
                               WHERE space_id = $1 AND note_id = $2)",
        )
        .bind(space.id.as_str())
        .bind(note.as_str())
        .fetch_optional(&mut **conn)
        .await)
        .map_err(|err| {
            if tx.is_postgres() {
                crate::runtime::pg_read_error("pg_live_note_facts", err)
            } else {
                internal_not_committed("sqlite_live_note_facts", err.to_string())
            }
        })?;
        let Some(row) = row else {
            return Ok(None);
        };
        let lifecycle = lifecycle_from_db(&row.lifecycle_state)?;
        if lifecycle == Lifecycle::Purged || (active_only && lifecycle != Lifecycle::Active) {
            return Ok(None);
        }
        let parent = decode_note_parent(&row.parent_folder_id)?;
        let revision = decode_note_revision(&row.head_rev_id)?;
        let slot = decode_memory_slot(
            &space.id,
            row.memory_slot_kind,
            row.memory_slot_owner,
            row.memory_slot_category,
        )?;
        let (facts, anc) = self
            .build_resource_facts_tx(
                tx,
                space,
                &parent,
                doc_class_from_db(&row.doc_class)?,
                slot.as_ref(),
                Some(note.clone()),
                active_only,
            )
            .await?;
        let effective = combine_lifecycle(lifecycle, anc.folder_lifecycle);
        if effective == Lifecycle::Purged || (active_only && effective != Lifecycle::Active) {
            return Ok(None);
        }
        let ability_scope = if facts.class == DocClass::Skill {
            anc.ability_scope(space)
        } else {
            None
        };
        Ok(Some(LiveNoteFacts {
            facts,
            lifecycle: effective,
            revision,
            ability_scope,
        }))
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn build_resource_facts_tx(
        &mut self,
        tx: &mut BackendConn<'_>,
        space: &Space,
        parent_folder_id: &FolderId,
        class: DocClass,
        memory_slot: Option<&MemorySlotBinding>,
        note: Option<NoteId>,
        require_active_folders: bool,
    ) -> Result<(ResourceFacts, FolderAncestryFacts), PortError> {
        let anc = self
            .load_ancestry_tx(tx, &space.id, parent_folder_id, require_active_folders)
            .await?;
        Ok(anc.for_resource(space, class, memory_slot, note))
    }

    /// Check the lineage already loaded while resolving the resource facts.
    pub(crate) fn all_active(&self, space_id: &SpaceId, ancestors: &[FolderId]) -> bool {
        ancestors.iter().all(|id| {
            self.rows
                .get(&(space_id.clone(), id.clone()))
                .is_some_and(|row| row.lifecycle == Lifecycle::Active)
        })
    }
}

/// Walks `folder_heads` from `folder_id` up to the Space root (`O(depth)`), returning
/// `[folder_id, parent, ..., root]`, aggregated `write_locked`, and normalized path prefix.
pub(crate) async fn load_folder_ancestry_tx(
    tx: &mut BackendConn<'_>,
    space_id: &SpaceId,
    folder_id: &FolderId,
    require_all_active: bool,
) -> Result<FolderAncestryFacts, PortError> {
    FolderAncestryCache::default()
        .load_ancestry_tx(tx, space_id, folder_id, require_all_active)
        .await
}

pub(crate) async fn build_resource_facts_tx(
    tx: &mut BackendConn<'_>,
    space: &Space,
    parent_folder_id: &FolderId,
    class: DocClass,
    memory_slot: Option<&MemorySlotBinding>,
    note: Option<NoteId>,
    require_active_folders: bool,
) -> Result<(ResourceFacts, FolderAncestryFacts), PortError> {
    let anc =
        load_folder_ancestry_tx(tx, &space.id, parent_folder_id, require_active_folders).await?;
    Ok(anc.for_resource(space, class, memory_slot, note))
}

pub(crate) async fn authorized_collision_revision_tx(
    tx: &mut BackendConn<'_>,
    space: &Space,
    auth: &notarium_core::auth::EngineAuthContext,
    note: &NoteId,
) -> Result<Option<RevisionId>, PortError> {
    let Some(head) = load_note_head_row_opt_tx(tx, &space.id, note).await? else {
        return Ok(None);
    };
    if head.lifecycle == Lifecycle::Purged {
        return Err(DomainError::ResourceNotFound.into());
    }
    let (facts, _) = build_resource_facts_tx(
        tx,
        space,
        &head.parent_folder_id,
        head.doc_class,
        head.memory_slot.as_ref(),
        Some(head.note_id.clone()),
        false,
    )
    .await?;
    auth.authorize_direct_write(&facts, &facts)?;
    Ok(Some(head.head_rev_id))
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum NoteIdPrecheck {
    /// Neither `revision_purge_fences` nor `note_heads` contains `note` in this TX.
    Available,
    /// `note` is purge-fenced, purged, or unreadable to `auth` — defer the
    /// `ResourceNotFound` rejection until after sibling/destination checks.
    DeferredUnavailable,
}

/// Pre-descent collision check for unconfirmed `EnsureSuffix` creates:
/// rejects ONLY when `note` already exists as a live unpurged note visible
/// to `auth`, so a known visible collision cannot probe hidden/locked suffixes
/// while hidden/purged IDs behave identically to fresh IDs before sibling checks.
/// Returns `NoteIdPrecheck` so callers avoid repeating PK lookups in the same TX.
pub(crate) async fn check_visible_note_id_collision_tx(
    tx: &mut BackendConn<'_>,
    space: &Space,
    auth: &notarium_core::auth::EngineAuthContext,
    note: &NoteId,
) -> Result<NoteIdPrecheck, PortError> {
    if crate::runtime::is_note_purge_fenced_tx(tx, &space.id, note.as_str()).await? {
        return Ok(NoteIdPrecheck::DeferredUnavailable);
    }
    let Some(head) = load_note_head_row_opt_tx(tx, &space.id, note).await? else {
        return Ok(NoteIdPrecheck::Available);
    };
    if head.lifecycle == Lifecycle::Purged {
        return Ok(NoteIdPrecheck::DeferredUnavailable);
    }
    let (facts, _) = match build_resource_facts_tx(
        tx,
        space,
        &head.parent_folder_id,
        head.doc_class,
        head.memory_slot.as_ref(),
        Some(head.note_id.clone()),
        false,
    )
    .await
    {
        Ok(res) => res,
        Err(PortError::Domain(DomainError::ResourceNotFound)) => {
            return Ok(NoteIdPrecheck::DeferredUnavailable);
        }
        Err(err) => return Err(err),
    };
    if auth.can_view_resource(&facts).is_err() {
        return Ok(NoteIdPrecheck::DeferredUnavailable);
    }
    auth.authorize_direct_write(&facts, &facts)?;
    Err(DomainError::RevisionConflict {
        current: head.head_rev_id,
        lineage: None,
    }
    .into())
}

pub(crate) async fn check_new_note_id_available_tx(
    tx: &mut BackendConn<'_>,
    space: &Space,
    auth: &notarium_core::auth::EngineAuthContext,
    note: &NoteId,
) -> Result<(), PortError> {
    if crate::runtime::is_note_purge_fenced_tx(tx, &space.id, note.as_str()).await? {
        return Err(DomainError::ResourceNotFound.into());
    }
    if let Some(current) = authorized_collision_revision_tx(tx, space, auth, note).await? {
        return Err(DomainError::RevisionConflict {
            current,
            lineage: None,
        }
        .into());
    }
    Ok(())
}

pub(crate) async fn active_note_sibling_exists_tx(
    tx: &mut BackendConn<'_>,
    space_id: &SpaceId,
    parent_folder_id: &FolderId,
    slug_fold: &str,
    exclude_note_id: Option<&NoteId>,
) -> Result<bool, PortError> {
    let excl = exclude_note_id.map(NoteId::as_str).unwrap_or("");
    let found: Option<i64> = match tx {
        BackendConn::Sqlite(conn) => sqlx::query_scalar(
            "SELECT 1 FROM note_heads
             WHERE space_id = ? AND parent_folder_id = ? AND slug_fold = ?
               AND lifecycle_state = 'active' AND note_id <> ?
             LIMIT 1",
        )
        .bind(space_id.as_str())
        .bind(parent_folder_id.as_str())
        .bind(slug_fold)
        .bind(excl)
        .fetch_optional(&mut **conn)
        .await
        .map_err(|err| internal_not_committed("sqlite_note_sibling_check", err.to_string()))?,
        BackendConn::Postgres(conn) => sqlx::query_scalar(
            "SELECT 1::BIGINT FROM note_heads
             WHERE space_id = $1 AND parent_folder_id = $2 AND slug_fold = $3
               AND lifecycle_state = 'active' AND note_id <> $4
             LIMIT 1",
        )
        .bind(space_id.as_str())
        .bind(parent_folder_id.as_str())
        .bind(slug_fold)
        .bind(excl)
        .fetch_optional(&mut **conn)
        .await
        .map_err(|err| internal_not_committed("pg_note_sibling_check", err.to_string()))?,
    };
    Ok(found.is_some())
}

pub(crate) struct ActiveNoteSiblingInfo {
    pub(crate) note_id: NoteId,
    pub(crate) doc_class: DocClass,
    pub(crate) memory_slot: Option<MemorySlotBinding>,
}

pub(crate) async fn active_note_sibling_info_tx(
    tx: &mut BackendConn<'_>,
    space_id: &SpaceId,
    parent_folder_id: &FolderId,
    slug_fold: &str,
) -> Result<Option<ActiveNoteSiblingInfo>, PortError> {
    type Row = (
        String,
        String,
        Option<String>,
        Option<String>,
        Option<String>,
    );
    let found: Option<Row> = match tx {
        BackendConn::Sqlite(conn) => sqlx::query_as(
            "SELECT note_id, doc_class, memory_slot_kind, memory_slot_owner, memory_slot_category
             FROM note_heads
             WHERE space_id = ? AND parent_folder_id = ? AND slug_fold = ?
               AND lifecycle_state = 'active'
             LIMIT 1",
        )
        .bind(space_id.as_str())
        .bind(parent_folder_id.as_str())
        .bind(slug_fold)
        .fetch_optional(&mut **conn)
        .await
        .map_err(|err| internal_not_committed("sqlite_note_sibling_info", err.to_string()))?,
        BackendConn::Postgres(conn) => sqlx::query_as(
            "SELECT note_id, doc_class, memory_slot_kind, memory_slot_owner, memory_slot_category
             FROM note_heads
             WHERE space_id = $1 AND parent_folder_id = $2 AND slug_fold = $3
               AND lifecycle_state = 'active'
             LIMIT 1",
        )
        .bind(space_id.as_str())
        .bind(parent_folder_id.as_str())
        .bind(slug_fold)
        .fetch_optional(&mut **conn)
        .await
        .map_err(|err| internal_not_committed("pg_note_sibling_info", err.to_string()))?,
    };
    let Some((note_id, doc_class, slot_kind, slot_owner, slot_category)) = found else {
        return Ok(None);
    };
    let note_id = NoteId::parse(&note_id)
        .map_err(|_| internal_not_committed("corrupt_note_id", "invalid note_id"))?;
    let doc_class = doc_class_from_db(&doc_class)?;
    let memory_slot = decode_memory_slot(space_id, slot_kind, slot_owner, slot_category)?;
    Ok(Some(ActiveNoteSiblingInfo {
        note_id,
        doc_class,
        memory_slot,
    }))
}

/// Rejects an active note `<base>` when writing an active folder `<base>.md`
/// in the same parent (portable physical namespace invariant). When the
/// colliding note is hidden from `auth`, fails with `ResourceNotFound` instead
/// of leaking its existence via `PathConflict`.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn check_folder_portable_note_collision_tx(
    tx: &mut BackendConn<'_>,
    space: &Space,
    root_folder_id: &FolderId,
    auth: Option<&EngineAuthContext>,
    parent: &FolderId,
    slug: &str,
    slug_fold: &str,
    report_root_as_none: bool,
) -> Result<(), PortError> {
    let Some(note_fold) = slug_fold.strip_suffix(".md") else {
        return Ok(());
    };
    if note_fold.is_empty() {
        return Ok(());
    }
    let Some(sibling) = active_note_sibling_info_tx(tx, &space.id, parent, note_fold).await? else {
        return Ok(());
    };
    if let Some(auth) = auth {
        let (facts, _) = build_resource_facts_tx(
            tx,
            space,
            parent,
            sibling.doc_class,
            sibling.memory_slot.as_ref(),
            Some(sibling.note_id),
            true,
        )
        .await?;
        if auth.can_view_resource(&facts).is_err() {
            return Err(DomainError::ResourceNotFound.into());
        }
    }
    Err(DomainError::PathConflict {
        target: notarium_core::model::PathTarget {
            space_id: space.id.clone(),
            parent: if report_root_as_none && parent == root_folder_id {
                None
            } else {
                Some(parent.clone())
            },
            component: slug.to_owned(),
        },
    }
    .into())
}

/// Rejects an active folder `<note_slug_fold>.md` when writing an active note
/// `<note_slug_fold>` in the same parent. When the colliding folder is a
/// project hidden from `auth`, fails with `ResourceNotFound` instead of
/// leaking its existence via `PathConflict`.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn check_note_portable_folder_collision_tx(
    tx: &mut BackendConn<'_>,
    space: &Space,
    root_folder_id: &FolderId,
    auth: Option<&EngineAuthContext>,
    parent: &FolderId,
    slug: &str,
    slug_fold: &str,
    report_root_as_none: bool,
) -> Result<(), PortError> {
    let folder_fold = format!("{slug_fold}.md");
    let Some((sibling, is_project)) =
        crate::runtime::active_folder_sibling_info(tx, &space.id, parent, &folder_fold).await?
    else {
        return Ok(());
    };
    if is_project
        && let Some(auth) = auth
        && auth.can_view_folder(space, Some(&sibling)).is_err()
    {
        return Err(DomainError::ResourceNotFound.into());
    }
    Err(DomainError::PathConflict {
        target: notarium_core::model::PathTarget {
            space_id: space.id.clone(),
            parent: if report_root_as_none && parent == root_folder_id {
                None
            } else {
                Some(parent.clone())
            },
            component: slug.to_owned(),
        },
    }
    .into())
}

/// `container_id` is the proposed parent of the ability directory. Only the
/// Space root can host the separate directory for its own project.
pub(crate) async fn is_abilities_container_tx(
    tx: &mut BackendConn<'_>,
    live_space: &crate::SpaceRecord,
    container_id: &FolderId,
    slug_fold: &str,
) -> Result<bool, PortError> {
    use notarium_syntax::ability::{ABILITIES_FOLDER_SLUG, project_abilities_folder_slug};

    let root = container_id == &live_space.root_folder_id;
    if root && slug_fold == ABILITIES_FOLDER_SLUG {
        return Ok(true);
    }
    if slug_fold != project_abilities_folder_slug(root)
        || live_space.space.kind == notarium_core::auth::SpaceKind::Instance
    {
        return Ok(false);
    }
    let container = match load_folder_head_row(tx, &live_space.scope.space_id, container_id).await {
        Ok(row) => row,
        Err(PortError::Domain(DomainError::ResourceNotFound)) => return Ok(false),
        Err(err) => return Err(err),
    };
    Ok(container.lifecycle == Lifecycle::Active && container.is_project)
}

pub(crate) async fn count_active_skill_notes_capped_tx(
    tx: &mut BackendConn<'_>,
    space_id: &SpaceId,
    folder_id: &FolderId,
    exclude_note_id: Option<&NoteId>,
    limit: usize,
) -> Result<usize, PortError> {
    let excl = exclude_note_id.map(NoteId::as_str).unwrap_or("");
    let cap = limit as i64;
    let count: i64 = match tx {
        BackendConn::Sqlite(conn) => sqlx::query_scalar(
            "SELECT COUNT(*) FROM (
                SELECT 1 FROM note_heads nh INDEXED BY idx_note_heads_active_skills
                 WHERE nh.space_id = ?1 AND nh.parent_folder_id = ?2
                   AND nh.doc_class = 'skill' AND nh.lifecycle_state = 'active'
                   AND nh.note_id <> ?3
                   AND NOT EXISTS (
                       SELECT 1 FROM revision_purge_fences pf
                        WHERE pf.space_id = nh.space_id AND pf.note_id = nh.note_id
                   )
                 LIMIT ?4
             )",
        )
        .bind(space_id.as_str())
        .bind(folder_id.as_str())
        .bind(excl)
        .bind(cap)
        .fetch_one(&mut **conn)
        .await
        .map_err(|err| internal_not_committed("sqlite_abilities_cap_count", err.to_string()))?,
        BackendConn::Postgres(conn) => sqlx::query_scalar(
            "SELECT COUNT(*)::BIGINT FROM (
                SELECT 1 FROM note_heads nh
                 WHERE nh.space_id = $1 AND nh.parent_folder_id = $2
                   AND nh.doc_class = 'skill' AND nh.lifecycle_state = 'active'
                   AND nh.note_id <> $3
                   AND NOT EXISTS (
                       SELECT 1 FROM revision_purge_fences pf
                        WHERE pf.space_id = nh.space_id AND pf.note_id = nh.note_id
                   )
                 LIMIT $4
             ) t",
        )
        .bind(space_id.as_str())
        .bind(folder_id.as_str())
        .bind(excl)
        .bind(cap)
        .fetch_one(&mut **conn)
        .await
        .map_err(|err| internal_not_committed("pg_abilities_cap_count", err.to_string()))?,
    };
    Ok(count.max(0) as usize)
}

/// Atomically prevents inserting, moving, or restoring a `DocClass::Skill` note
/// into an ability directory once `MAX_ABILITIES_PER_FOLDER` active
/// ability notes are already present, keeping catalog reads and `start_session`
/// bootstrap healthy.
pub(crate) async fn enforce_abilities_folder_note_cap_tx(
    tx: &mut BackendConn<'_>,
    live_space: &crate::SpaceRecord,
    parent: &FolderAncestryFacts,
    doc_class: DocClass,
    exclude_note_id: Option<&NoteId>,
) -> Result<(), PortError> {
    if doc_class != DocClass::Skill || parent.ability_scope(&live_space.space).is_none() {
        return Ok(());
    }
    let cap = notarium_core::ports::MAX_ABILITIES_PER_FOLDER;
    let existing = count_active_skill_notes_capped_tx(
        tx,
        &live_space.scope.space_id,
        &parent.ancestors[0],
        exclude_note_id,
        cap,
    )
    .await?;
    if existing >= cap {
        return Err(DomainError::validation(ValidationReason::BudgetExceeded).into());
    }
    Ok(())
}

#[allow(dead_code)]
#[derive(Clone, Debug)]
pub(crate) struct CurrentSpaceSchema {
    pub schema_revision: RevisionId,
    pub schema_note_id: NoteId,
    pub descriptor_fingerprint: ContentDigest,
    pub fields: BTreeMap<String, FieldSchema>,
}

pub(crate) async fn load_current_space_schema_tx(
    tx: &mut BackendConn<'_>,
    space_id: &SpaceId,
) -> Result<Option<CurrentSpaceSchema>, PortError> {
    load_space_schema_tx(tx, space_id, None).await
}

pub(crate) async fn load_space_schema_revision_tx(
    tx: &mut BackendConn<'_>,
    space_id: &SpaceId,
    schema_rev_id: &RevisionId,
) -> Result<Option<CurrentSpaceSchema>, PortError> {
    load_space_schema_tx(tx, space_id, Some(schema_rev_id)).await
}

async fn load_space_schema_tx(
    tx: &mut BackendConn<'_>,
    space_id: &SpaceId,
    schema_rev_id: Option<&RevisionId>,
) -> Result<Option<CurrentSpaceSchema>, PortError> {
    read_space_schema_tx(tx, space_id, schema_rev_id)
        .await?
        .map(decode_space_schema)
        .transpose()
}

pub(crate) type SpaceSchemaRow = (String, String, Vec<u8>, Vec<u8>);

pub(crate) async fn read_space_schema_tx(
    tx: &mut BackendConn<'_>,
    space_id: &SpaceId,
    schema_rev_id: Option<&RevisionId>,
) -> Result<Option<SpaceSchemaRow>, PortError> {
    let raw = match (tx, schema_rev_id) {
        (BackendConn::Sqlite(conn), None) => {
            let row = sqlx::query(
                "SELECT schema_rev_id, schema_note_id, descriptor_msgpack, descriptor_fingerprint
                 FROM space_field_schemas
                 WHERE space_id = ? AND is_current = 1
                 LIMIT 1",
            )
            .bind(space_id.as_str())
            .fetch_optional(&mut **conn)
            .await
            .map_err(|err| internal_not_committed("sqlite_load_space_schema", err.to_string()))?;
            row.map(|r| {
                (
                    r.get("schema_rev_id"),
                    r.get("schema_note_id"),
                    r.get("descriptor_msgpack"),
                    r.get("descriptor_fingerprint"),
                )
            })
        }
        (BackendConn::Sqlite(conn), Some(rev)) => {
            let row = sqlx::query(
                "SELECT schema_rev_id, schema_note_id, descriptor_msgpack, descriptor_fingerprint
                 FROM space_field_schemas
                 WHERE space_id = ?1 AND schema_rev_id = ?2
                 LIMIT 1",
            )
            .bind(space_id.as_str())
            .bind(rev.as_str())
            .fetch_optional(&mut **conn)
            .await
            .map_err(|err| {
                internal_not_committed("sqlite_load_space_schema_rev", err.to_string())
            })?;
            row.map(|r| {
                (
                    r.get("schema_rev_id"),
                    r.get("schema_note_id"),
                    r.get("descriptor_msgpack"),
                    r.get("descriptor_fingerprint"),
                )
            })
        }
        (BackendConn::Postgres(conn), None) => {
            let row = sqlx::query(
                "SELECT schema_rev_id, schema_note_id, descriptor_msgpack, descriptor_fingerprint
                 FROM space_field_schemas
                 WHERE space_id = $1 AND is_current = 1
                 LIMIT 1",
            )
            .bind(space_id.as_str())
            .fetch_optional(&mut **conn)
            .await
            .map_err(|err| crate::runtime::pg_read_error("pg_load_space_schema", err))?;
            row.map(|r| {
                (
                    r.get("schema_rev_id"),
                    r.get("schema_note_id"),
                    r.get("descriptor_msgpack"),
                    r.get("descriptor_fingerprint"),
                )
            })
        }
        (BackendConn::Postgres(conn), Some(rev)) => {
            let row = sqlx::query(
                "SELECT schema_rev_id, schema_note_id, descriptor_msgpack, descriptor_fingerprint
                 FROM space_field_schemas
                 WHERE space_id = $1 AND schema_rev_id = $2
                 LIMIT 1",
            )
            .bind(space_id.as_str())
            .bind(rev.as_str())
            .fetch_optional(&mut **conn)
            .await
            .map_err(|err| crate::runtime::pg_read_error("pg_load_space_schema_rev", err))?;
            row.map(|r| {
                (
                    r.get("schema_rev_id"),
                    r.get("schema_note_id"),
                    r.get("descriptor_msgpack"),
                    r.get("descriptor_fingerprint"),
                )
            })
        }
    };

    Ok(raw)
}

pub(crate) fn decode_space_schema(
    (rev_raw, note_raw, msgpack, fp_bytes): SpaceSchemaRow,
) -> Result<CurrentSpaceSchema, PortError> {
    let schema_revision = RevisionId::parse(&rev_raw)
        .map_err(|_| internal_not_committed("corrupt_schema_rev", "invalid schema_rev_id"))?;
    let schema_note_id = NoteId::parse(&note_raw)
        .map_err(|_| internal_not_committed("corrupt_schema_note", "invalid schema_note_id"))?;
    let (fields, descriptor_fingerprint) = decode_schema_descriptor(&msgpack, &fp_bytes)?;

    Ok(CurrentSpaceSchema {
        schema_revision,
        schema_note_id,
        descriptor_fingerprint,
        fields,
    })
}

pub(crate) fn extract_note_preview(carrier: &str, class: DocClass) -> String {
    if class == DocClass::EncryptedNote {
        return String::new();
    }
    let body = match notarium_syntax::frontmatter::analyze(carrier, class) {
        Ok(hdr) => hdr.carrier.body.slice(carrier).unwrap_or(carrier),
        Err(_) => carrier,
    };
    let mut out = String::new();
    for line in body.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with("```") {
            continue;
        }
        let cleaned = trimmed.trim_start_matches('#').trim();
        if cleaned.is_empty() {
            continue;
        }
        if !out.is_empty() {
            out.push(' ');
        }
        out.push_str(cleaned);
        if out.len() >= 180 {
            break;
        }
    }
    if out.chars().count() > 160 {
        out.chars().take(160).collect()
    } else {
        out
    }
}

pub(crate) async fn upsert_agent_run_head_tx(
    tx: &mut BackendConn<'_>,
    scope: &HistoryScope,
    run_id: &AgentRunId,
    actor_id: &PrincipalId,
    space_seq: SpaceSeq,
    visibility_seq: SpaceSeq,
    now_ts: Timestamp,
) -> Result<RevisionId, PortError> {
    let run_rev = new_revision_id()?;
    let meta = RevisionMetadataEnvelope::v1(RevisionMetadataPayload::AgentRun(
        AgentRunRevisionMetadata {
            run_id: run_id.clone(),
            last_seq: visibility_seq,
        },
    ))
    .encode()?;
    insert_revision_row(
        tx,
        scope,
        &run_rev,
        "agent_run",
        run_id.as_str(),
        space_seq,
        visibility_seq,
        None,
        None,
        None,
        &meta,
        actor_id,
        Some(run_id),
        now_ts,
    )
    .await?;

    let (sec, nsec) = encode_timestamp_parts(now_ts);
    let last_i64 = visibility_seq.get() as i64;

    match tx {
        BackendConn::Sqlite(conn) => {
            sqlx::query(
                "INSERT INTO agent_run_heads (
                    space_id, history_incarnation, run_id, run_revision, last_seq, updated_at_sec, updated_at_nsec
                 ) VALUES (?, ?, ?, ?, ?, ?, ?)
                 ON CONFLICT (space_id, run_id) DO UPDATE SET
                    history_incarnation = excluded.history_incarnation,
                    run_revision = excluded.run_revision,
                    last_seq = excluded.last_seq,
                    updated_at_sec = excluded.updated_at_sec,
                    updated_at_nsec = excluded.updated_at_nsec",
            )
            .bind(scope.space_id.as_str())
            .bind(scope.incarnation.as_bytes().as_slice())
            .bind(run_id.as_str())
            .bind(run_rev.as_str())
            .bind(last_i64)
            .bind(sec)
            .bind(nsec)
            .execute(&mut **conn)
            .await
            .map_err(|err| internal_not_committed("sqlite_upsert_agent_run", err.to_string()))?;
        }
        BackendConn::Postgres(conn) => {
            sqlx::query(
                "INSERT INTO agent_run_heads (
                    space_id, history_incarnation, run_id, run_revision, last_seq, updated_at_sec, updated_at_nsec
                 ) VALUES ($1, $2, $3, $4, $5, $6, $7)
                 ON CONFLICT (space_id, run_id) DO UPDATE SET
                    history_incarnation = EXCLUDED.history_incarnation,
                    run_revision = EXCLUDED.run_revision,
                    last_seq = EXCLUDED.last_seq,
                    updated_at_sec = EXCLUDED.updated_at_sec,
                    updated_at_nsec = EXCLUDED.updated_at_nsec",
            )
            .bind(scope.space_id.as_str())
            .bind(scope.incarnation.as_bytes().as_slice())
            .bind(run_id.as_str())
            .bind(run_rev.as_str())
            .bind(last_i64)
            .bind(sec)
            .bind(nsec)
            .execute(&mut **conn)
            .await
            .map_err(|err| internal_not_committed("pg_upsert_agent_run", err.to_string()))?;
        }
    }
    Ok(run_rev)
}

/// Request shape is checked before receipt lookup. Lease and lineage
/// depend on the authoritative room state inside the transaction.
pub(crate) async fn check_collab_preconditions_tx(
    tx: &mut BackendConn<'_>,
    space_id: &SpaceId,
    note_id: &NoteId,
    preconditions: &Preconditions,
) -> Result<(), PortError> {
    if preconditions.lease.is_none() && preconditions.lineage.is_none() {
        return Ok(());
    }
    let session_opt: Option<(i64, i64)> = match tx {
        BackendConn::Sqlite(conn) => {
            let row = sqlx::query(
                "SELECT lease_epoch, lineage_epoch FROM collab_sessions
                 WHERE space_id = ? AND note_id = ?",
            )
            .bind(space_id.as_str())
            .bind(note_id.as_str())
            .fetch_optional(&mut **conn)
            .await
            .map_err(|err| internal_not_committed("sqlite_check_collab_prec", err.to_string()))?;
            row.map(|r| (r.get("lease_epoch"), r.get("lineage_epoch")))
        }
        BackendConn::Postgres(conn) => {
            let row = sqlx::query(
                "SELECT lease_epoch, lineage_epoch FROM collab_sessions
                 WHERE space_id = $1 AND note_id = $2",
            )
            .bind(space_id.as_str())
            .bind(note_id.as_str())
            .fetch_optional(&mut **conn)
            .await
            .map_err(|err| crate::runtime::pg_read_error("pg_check_collab_prec", err))?;
            row.map(|r| (r.get("lease_epoch"), r.get("lineage_epoch")))
        }
    };

    let (actual_lease, actual_lineage) = match session_opt {
        Some((le, li)) => (
            LeaseEpoch::new(u64::try_from(le).unwrap_or(0))?,
            LineageEpoch::new(u64::try_from(li).unwrap_or(0))?,
        ),
        None => (LeaseEpoch::ZERO, LineageEpoch::ZERO),
    };

    if let Some(expected_lease) = preconditions.lease
        && expected_lease != actual_lease
    {
        return Err(DomainError::validation(ValidationReason::InvalidAuthority).into());
    }
    if let Some(expected_lineage) = preconditions.lineage
        && expected_lineage != actual_lineage
    {
        return Err(DomainError::validation(ValidationReason::SourceMismatch).into());
    }
    Ok(())
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum NoteRoomDirectWriteState {
    NoSessionRow,
    ClosedSessionRow,
    NeedsSettlement,
    ActiveOrFenced,
}

impl NoteRoomDirectWriteState {
    pub(crate) fn from_row(row: Option<(String, i64)>) -> Self {
        match row {
            None => Self::NoSessionRow,
            Some((state, dirty)) if state == "closed" => {
                if dirty == 0 {
                    Self::ClosedSessionRow
                } else {
                    Self::NeedsSettlement
                }
            }
            Some(_) => Self::ActiveOrFenced,
        }
    }

    /// Returns whether a closed lineage must be advanced with the carrier.
    pub(crate) fn require_writable(self) -> Result<bool, PortError> {
        match self {
            Self::NoSessionRow => Ok(false),
            Self::ClosedSessionRow => Ok(true),
            Self::NeedsSettlement => Err(crate::codec::unavailable_retryable(
                "collab_carrier_needs_settlement",
                "reconcile the closed room snapshot and remaining updates before replacing its carrier",
                std::time::Duration::from_millis(50),
            )),
            Self::ActiveOrFenced => Err(crate::codec::unavailable_retryable(
                "collab_room_not_closed",
                "note collaborative session is active or fenced awaiting recovery",
                std::time::Duration::from_millis(50),
            )),
        }
    }
}

pub(crate) async fn check_note_room_direct_write_tx(
    tx: &mut BackendConn<'_>,
    room_fences: &RoomFenceTable,
    scope: &HistoryScope,
    note_id: &NoteId,
) -> Result<NoteRoomDirectWriteState, PortError> {
    if room_fences.is_room_active(scope, note_id).await? {
        return Ok(NoteRoomDirectWriteState::ActiveOrFenced);
    }
    durable_note_room_state_tx(tx, &scope.space_id, note_id).await
}

pub(crate) async fn durable_note_room_state_tx(
    tx: &mut BackendConn<'_>,
    space_id: &SpaceId,
    note_id: &NoteId,
) -> Result<NoteRoomDirectWriteState, PortError> {
    let row = match tx {
        BackendConn::Sqlite(conn) => sqlx::query_as::<_, (String, i64)>(
            "SELECT room_state, COALESCE(carrier_dirty, 0) FROM collab_sessions LEFT JOIN collab_checkpoints USING (space_id, note_id)
             WHERE space_id = ? AND note_id = ?",
        )
        .bind(space_id.as_str())
        .bind(note_id.as_str())
        .fetch_optional(&mut **conn)
        .await,
        BackendConn::Postgres(conn) => sqlx::query_as::<_, (String, i64)>(
            "SELECT room_state, COALESCE(carrier_dirty, 0) FROM collab_sessions LEFT JOIN collab_checkpoints USING (space_id, note_id)
             WHERE space_id = $1 AND note_id = $2",
        )
        .bind(space_id.as_str())
        .bind(note_id.as_str())
        .fetch_optional(&mut **conn)
        .await,
    }.map_err(|err| internal_not_committed("check_durable_room", err.to_string()))?;
    Ok(NoteRoomDirectWriteState::from_row(row))
}

pub(crate) async fn is_note_room_active_tx(
    tx: &mut BackendConn<'_>,
    room_fences: &RoomFenceTable,
    scope: &HistoryScope,
    note_id: &NoteId,
) -> Result<bool, PortError> {
    Ok(matches!(
        check_note_room_direct_write_tx(tx, room_fences, scope, note_id).await?,
        NoteRoomDirectWriteState::ActiveOrFenced
    ))
}

pub(crate) async fn sync_closed_collab_session_on_direct_write_tx(
    tx: &mut BackendConn<'_>,
    space_id: &SpaceId,
    note_id: &NoteId,
    new_carrier_rev: &RevisionId,
    updated_seq: SpaceSeq,
) -> Result<(), PortError> {
    if !durable_note_room_state_tx(tx, space_id, note_id)
        .await?
        .require_writable()?
    {
        return Ok(());
    }
    let seq_i64 = updated_seq.get() as i64;
    let affected = match tx {
        BackendConn::Sqlite(conn) => {
            sqlx::query("DELETE FROM collab_checkpoints WHERE space_id = ? AND note_id = ?")
                .bind(space_id.as_str())
                .bind(note_id.as_str())
                .execute(&mut **conn)
                .await
                .map_err(|err| {
                    internal_not_committed("sqlite_sync_clear_collab_checkpoint", err.to_string())
                })?;
            sqlx::query(
                "UPDATE collab_sessions
                 SET lineage_epoch = lineage_epoch + 1,
                     carrier_rev_id = ?,
                     yrs_snapshot_blob = NULL,
                     yrs_snapshot_blake3 = NULL,
                     updated_seq = ?
                 WHERE space_id = ? AND note_id = ? AND room_state = 'closed'",
            )
            .bind(new_carrier_rev.as_str())
            .bind(seq_i64)
            .bind(space_id.as_str())
            .bind(note_id.as_str())
            .execute(&mut **conn)
            .await
            .map_err(|err| internal_not_committed("sqlite_sync_collab_lineage", err.to_string()))?
            .rows_affected()
        }
        BackendConn::Postgres(conn) => {
            sqlx::query("DELETE FROM collab_checkpoints WHERE space_id = $1 AND note_id = $2")
                .bind(space_id.as_str())
                .bind(note_id.as_str())
                .execute(&mut **conn)
                .await
                .map_err(|err| {
                    internal_not_committed("pg_sync_clear_collab_checkpoint", err.to_string())
                })?;
            sqlx::query(
                "UPDATE collab_sessions
                 SET lineage_epoch = lineage_epoch + 1,
                     carrier_rev_id = $1,
                     yrs_snapshot_blob = NULL,
                     yrs_snapshot_blake3 = NULL,
                     updated_seq = $2
                 WHERE space_id = $3 AND note_id = $4 AND room_state = 'closed'",
            )
            .bind(new_carrier_rev.as_str())
            .bind(seq_i64)
            .bind(space_id.as_str())
            .bind(note_id.as_str())
            .execute(&mut **conn)
            .await
            .map_err(|err| internal_not_committed("pg_sync_collab_lineage", err.to_string()))?
            .rows_affected()
        }
    };
    if affected > 0 {
        let _ = crate::blobs::release_owner_blob_refs_tx(
            tx,
            space_id,
            crate::blobs::BlobOwnerKind::CollabSnapshot,
            note_id.as_str(),
        )
        .await?;
    }
    Ok(())
}

pub(crate) async fn insert_note_alias_tx(
    tx: &mut BackendConn<'_>,
    space_id: &SpaceId,
    old_parent_folder_id: &FolderId,
    old_slug_fold: &str,
    old_title_norm: &str,
    target_note_id: &NoteId,
    created_seq: SpaceSeq,
) -> Result<(), PortError> {
    let seq_i64 = created_seq.get() as i64;
    match tx {
        BackendConn::Sqlite(conn) => {
            sqlx::query(
                "INSERT OR IGNORE INTO note_aliases (
                    space_id, old_parent_folder_id, old_slug_fold, old_title_norm, target_note_id, created_seq
                 ) VALUES (?, ?, ?, ?, ?, ?)",
            )
            .bind(space_id.as_str())
            .bind(old_parent_folder_id.as_str())
            .bind(old_slug_fold)
            .bind(old_title_norm)
            .bind(target_note_id.as_str())
            .bind(seq_i64)
            .execute(&mut **conn)
            .await
            .map_err(|err| internal_not_committed("sqlite_insert_note_alias", err.to_string()))?;
        }
        BackendConn::Postgres(conn) => {
            sqlx::query(
                "INSERT INTO note_aliases (
                    space_id, old_parent_folder_id, old_slug_fold, old_title_norm, target_note_id, created_seq
                 ) VALUES ($1, $2, $3, $4, $5, $6)
                 ON CONFLICT DO NOTHING",
            )
            .bind(space_id.as_str())
            .bind(old_parent_folder_id.as_str())
            .bind(old_slug_fold)
            .bind(old_title_norm)
            .bind(target_note_id.as_str())
            .bind(seq_i64)
            .execute(&mut **conn)
            .await
            .map_err(|err| internal_not_committed("pg_insert_note_alias", err.to_string()))?;
        }
    }
    Ok(())
}

pub(crate) async fn insert_folder_alias_tx(
    tx: &mut BackendConn<'_>,
    space_id: &SpaceId,
    old_parent_folder_id: &FolderId,
    old_slug_fold: &str,
    target_folder_id: &FolderId,
    created_seq: SpaceSeq,
) -> Result<(), PortError> {
    let seq_i64 = created_seq.get() as i64;
    match tx {
        BackendConn::Sqlite(conn) => {
            sqlx::query(
                "INSERT OR IGNORE INTO folder_aliases (
                    space_id, old_parent_folder_id, old_slug_fold, target_folder_id, created_seq
                 ) VALUES (?, ?, ?, ?, ?)",
            )
            .bind(space_id.as_str())
            .bind(old_parent_folder_id.as_str())
            .bind(old_slug_fold)
            .bind(target_folder_id.as_str())
            .bind(seq_i64)
            .execute(&mut **conn)
            .await
            .map_err(|err| internal_not_committed("sqlite_insert_folder_alias", err.to_string()))?;
        }
        BackendConn::Postgres(conn) => {
            sqlx::query(
                "INSERT INTO folder_aliases (
                    space_id, old_parent_folder_id, old_slug_fold, target_folder_id, created_seq
                 ) VALUES ($1, $2, $3, $4, $5)
                 ON CONFLICT DO NOTHING",
            )
            .bind(space_id.as_str())
            .bind(old_parent_folder_id.as_str())
            .bind(old_slug_fold)
            .bind(target_folder_id.as_str())
            .bind(seq_i64)
            .execute(&mut **conn)
            .await
            .map_err(|err| internal_not_committed("pg_insert_folder_alias", err.to_string()))?;
        }
    }
    Ok(())
}

// ============================================================================
// Serializable Receipt Wire Envelopes (MessagePack-safe, adjacently tagged)
// ============================================================================

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct StoredCommittedNoteRevV1 {
    pub value: NoteRevision,
    pub receipt: MutationReceiptToken,
    #[serde(deserialize_with = "notarium_core::ports::control::deserialize_required_option")]
    pub originating_grant: Option<notarium_core::ids::GrantId>,
}

impl StoredCommittedNoteRevV1 {
    pub fn into_committed(self, replayed: bool) -> Committed<NoteRevision> {
        Committed {
            value: self.value,
            receipt: self.receipt,
            replayed,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct StoredCommittedNotePlacementV1 {
    pub value: notarium_core::ports::NotePlacement,
    pub receipt: MutationReceiptToken,
}

impl StoredCommittedNotePlacementV1 {
    pub fn into_committed(self, replayed: bool) -> Committed<notarium_core::ports::NotePlacement> {
        Committed {
            value: self.value,
            receipt: self.receipt,
            replayed,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct StoredCommittedFolderRefV1 {
    pub value: FolderRef,
    pub receipt: MutationReceiptToken,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct StoredCommittedFolderRevV1 {
    pub value: notarium_core::ports::FolderRevision,
    pub receipt: MutationReceiptToken,
}

impl StoredCommittedFolderRevV1 {
    pub fn into_committed(self, replayed: bool) -> Committed<notarium_core::ports::FolderRevision> {
        Committed {
            value: self.value,
            receipt: self.receipt,
            replayed,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) enum StoredFolderWriteOutcomeV1 {
    Applied(StoredCommittedFolderRevV1),
    Unchanged(notarium_core::ports::FolderRevision),
}

impl StoredFolderWriteOutcomeV1 {
    pub fn value(&self) -> &notarium_core::ports::FolderRevision {
        match self {
            Self::Applied(committed) => &committed.value,
            Self::Unchanged(value) => value,
        }
    }

    pub fn value_mut(&mut self) -> &mut notarium_core::ports::FolderRevision {
        match self {
            Self::Applied(committed) => &mut committed.value,
            Self::Unchanged(value) => value,
        }
    }

    pub fn into_outcome(self, replayed: bool) -> notarium_core::ports::FolderWriteOutcome {
        match self {
            Self::Applied(committed) => notarium_core::ports::FolderWriteOutcome::Applied(
                committed.into_committed(replayed),
            ),
            Self::Unchanged(value) => {
                notarium_core::ports::FolderWriteOutcome::Unchanged { value, replayed }
            }
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct StoredCommittedMintAndPurgeV1 {
    pub old_note: NoteId,
    pub new_note: NoteRevision,
    pub receipt: MutationReceiptToken,
}

impl StoredCommittedMintAndPurgeV1 {
    pub fn into_committed(self, replayed: bool) -> Committed<MintAndPurgeResult> {
        Committed {
            value: MintAndPurgeResult {
                old_note: self.old_note,
                new_note: self.new_note,
            },
            receipt: self.receipt,
            replayed,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct StoredCommittedBoardMoveV1 {
    pub revision: NoteRevision,
    pub rank_revision: RevisionId,
    pub group: GroupKey,
    pub rank: String,
    pub receipt: MutationReceiptToken,
    #[serde(deserialize_with = "notarium_core::ports::control::deserialize_required_option")]
    pub originating_grant: Option<notarium_core::ids::GrantId>,
}

impl StoredCommittedBoardMoveV1 {
    pub fn into_committed(self, replayed: bool) -> Committed<BoardMoveResult> {
        Committed {
            value: BoardMoveResult {
                revision: self.revision,
                rank_revision: self.rank_revision,
                group: self.group,
                rank: self.rank,
            },
            receipt: self.receipt,
            replayed,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct StoredCommittedRollbackV1 {
    pub restored: Vec<NoteRevision>,
    pub trashed: Vec<NoteRevision>,
    pub skipped_manual_edits: Vec<NoteId>,
    pub skipped_room_active: Vec<NoteId>,
    pub receipt: MutationReceiptToken,
}

impl StoredCommittedRollbackV1 {
    pub(crate) fn sanitized(receipt: MutationReceiptToken) -> Self {
        Self {
            restored: Vec::new(),
            trashed: Vec::new(),
            skipped_manual_edits: Vec::new(),
            skipped_room_active: Vec::new(),
            receipt,
        }
    }

    pub(crate) fn disclosed_notes(&self) -> impl Iterator<Item = &NoteId> {
        self.restored
            .iter()
            .chain(&self.trashed)
            .map(|head| &head.note)
            .chain(&self.skipped_manual_edits)
            .chain(&self.skipped_room_active)
    }

    /// Effect pointers retain their original owners. A receipt can also disclose
    /// notes whose history was skipped.
    pub(crate) fn receipt_owners(&self, mut changed: Vec<NoteId>) -> Vec<NoteId> {
        if !(self.skipped_manual_edits.is_empty() && self.skipped_room_active.is_empty()) {
            changed.extend(
                self.skipped_manual_edits
                    .iter()
                    .chain(&self.skipped_room_active)
                    .cloned(),
            );
            changed.sort_unstable();
            changed.dedup();
        }
        changed
    }

    pub fn into_committed(self, replayed: bool) -> Committed<RollbackResult> {
        Committed {
            value: RollbackResult {
                restored: self.restored,
                trashed: self.trashed,
                skipped_manual_edits: self.skipped_manual_edits,
                skipped_room_active: self.skipped_room_active,
            },
            receipt: self.receipt,
            replayed,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct StoredCommittedSchemaRevV1 {
    pub value: SpaceSchemaRevision,
    pub receipt: MutationReceiptToken,
}

impl StoredCommittedSchemaRevV1 {
    pub fn into_committed(self, replayed: bool) -> Committed<SpaceSchemaRevision> {
        Committed {
            value: self.value,
            receipt: self.receipt,
            replayed,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct StoredExternalObsReceiptV1 {
    pub value: NoteRevision,
    pub receipt: MutationReceiptToken,
    #[serde(deserialize_with = "notarium_core::ports::control::deserialize_required_option")]
    pub verified_plan: Option<ContentDigest>,
    /// Generation and root identity of the binding that accepted the file.
    #[serde(deserialize_with = "notarium_core::ports::control::deserialize_required_option")]
    pub vault_binding: Option<(ContentDigest, ContentDigest)>,
    #[serde(deserialize_with = "notarium_core::ports::control::deserialize_required_option")]
    pub originating_grant: Option<notarium_core::ids::GrantId>,
}

#[cfg(test)]
mod room_fence_bounds_tests {
    use super::*;
    use notarium_core::ids::{CommandKey, HistoryIncarnation};

    #[tokio::test]
    async fn room_fence_table_bounds_idle_closed_and_recovery_entries() {
        let table = RoomFenceTable::default();
        let scope = HistoryScope {
            space_id: SpaceId::from_bytes([1; 16]),
            incarnation: HistoryIncarnation::from_bytes([2; 16]),
        };
        let actor = PrincipalId::from_bytes([3; 16]);
        let lease = LeaseEpoch::new(1).unwrap();

        // Opening and closing >2048 distinct notes evicts idle closed entries.
        for i in 0..2500u32 {
            let mut bytes = [0u8; 16];
            bytes[..4].copy_from_slice(&i.to_le_bytes());
            let note = NoteId::from_bytes(bytes);
            table.open_room(&scope, &note).await.unwrap();
            table.close_room(&scope, &note).await.unwrap();
        }
        assert!(
            table.fences.lock().unwrap().entries.len() <= 2048,
            "idle closed room fences must be bounded"
        );

        // Closed-note reservations on never-opened notes do not insert entries.
        let before = table.fences.lock().unwrap().entries.len();
        for i in 5000..5200u32 {
            let mut bytes = [0u8; 16];
            bytes[..4].copy_from_slice(&i.to_le_bytes());
            let note = NoteId::from_bytes(bytes);
            let id = CommandIdentity {
                scope: scope.clone(),
                actor: actor.clone(),
                key: CommandKey::from_bytes(bytes),
                hash: ContentDigest::from_bytes([9; 32]),
            };
            let _res = table.try_reserve_if_closed(&scope, &note, id).unwrap();
        }
        assert_eq!(table.fences.lock().unwrap().entries.len(), before);

        // Writer-side consumption of >2048 never-opened notes stays bounded.
        for i in 6000..8500u32 {
            let mut bytes = [0u8; 16];
            bytes[..4].copy_from_slice(&i.to_le_bytes());
            let note = NoteId::from_bytes(bytes);
            let id = CommandIdentity {
                scope: scope.clone(),
                actor: actor.clone(),
                key: CommandKey::from_bytes(bytes),
                hash: ContentDigest::from_bytes([9; 32]),
            };
            let res = table
                .try_reserve_if_closed(&scope, &note, id.clone())
                .unwrap();
            assert!(
                table
                    .consume_for_test(&scope, &note, res, &id)
                    .await
                    .is_ok()
            );
        }
        assert!(table.fences.lock().unwrap().entries.len() <= 2048);

        // Tracked reservation pinned against eviction survives >2500 idle churn.
        let pinned_note = NoteId::from_bytes([0xaa; 16]);
        table.open_room(&scope, &pinned_note).await.unwrap();
        table.close_room(&scope, &pinned_note).await.unwrap();
        let pinned_id = CommandIdentity {
            scope: scope.clone(),
            actor: actor.clone(),
            key: CommandKey::from_bytes([0xaa; 16]),
            hash: ContentDigest::from_bytes([7; 32]),
        };
        let pinned_res = table
            .try_reserve_if_closed(&scope, &pinned_note, pinned_id.clone())
            .unwrap();
        for i in 10_000..12_600u32 {
            let mut bytes = [0u8; 16];
            bytes[..4].copy_from_slice(&i.to_le_bytes());
            let note = NoteId::from_bytes(bytes);
            table.open_room(&scope, &note).await.unwrap();
            table.close_room(&scope, &note).await.unwrap();
        }
        assert!(
            table
                .consume_for_test(&scope, &pinned_note, pinned_res, &pinned_id)
                .await
                .is_ok(),
            "pinned in-flight reservation must not suffer spurious SourceMismatch on eviction"
        );

        // Stale reservation captured before open+close+eviction MUST be rejected
        // (eviction_gen prevents matching a recreated zero-epoch slot).
        let stale_table = RoomFenceTable::default();
        let victim = NoteId::from_bytes([0xbb; 16]);
        let victim_id = CommandIdentity {
            scope: scope.clone(),
            actor: actor.clone(),
            key: CommandKey::from_bytes([0xbb; 16]),
            hash: ContentDigest::from_bytes([8; 32]),
        };
        let stale_res = stale_table
            .try_reserve_if_closed(&scope, &victim, victim_id.clone())
            .unwrap();
        stale_table.open_room(&scope, &victim).await.unwrap();
        stale_table.close_room(&scope, &victim).await.unwrap();
        // Force eviction past deferred cap while stale_res is held.
        for i in 20_000..24_500u32 {
            let mut bytes = [0u8; 16];
            bytes[..4].copy_from_slice(&i.to_le_bytes());
            let note = NoteId::from_bytes(bytes);
            stale_table.open_room(&scope, &note).await.unwrap();
            stale_table.close_room(&scope, &note).await.unwrap();
        }
        assert!(
            !stale_table
                .fences
                .lock()
                .unwrap()
                .entries
                .contains_key(&(scope.space_id.clone(), victim.clone())),
            "victim entry should have been evicted"
        );
        let stale_err = stale_table
            .consume_for_test(&scope, &victim, stale_res, &victim_id)
            .await
            .unwrap_err();
        assert!(
            matches!(
                &stale_err,
                PortError::Domain(DomainError::ValidationFailed { diagnostic })
                    if diagnostic.reason == ValidationReason::SourceMismatch
            ),
            "stale pre-eviction reservation must be rejected, got {stale_err:?}"
        );

        // Recovery cache stays bounded even across >4096 fenced recoveries.
        for i in 0..4300u32 {
            let mut bytes = [0u8; 16];
            bytes[..4].copy_from_slice(&i.to_le_bytes());
            let note = NoteId::from_bytes(bytes);
            let lock = table.get_or_init(&scope, &note);
            let mut guard = lock.lock_owned().await;
            let prev = RevisionId::from_bytes(bytes);
            let mut next_bytes = bytes;
            next_bytes[15] = 1;
            let rev = RevisionId::from_bytes(next_bytes);
            let next_state = RoomFenceState::new(note.clone(), scope.clone(), lease);
            assert!(table.publish_persisted_transition(
                &scope,
                &note,
                &mut guard,
                next_state,
                false,
                Some((prev, rev)),
            ));
        }
        assert!(
            table.recovery.lock().unwrap().recovered.len() <= 4096,
            "recovered fence cache must stay bounded"
        );
    }

    #[tokio::test]
    async fn takeover_sync_rejects_stale_restore_and_older_epoch_interleavings() {
        let table = RoomFenceTable::default();
        let space_id = SpaceId::from_bytes([0x41; 16]);
        let scope_i1 = HistoryScope {
            space_id: space_id.clone(),
            incarnation: HistoryIncarnation::from_bytes([0x01; 16]),
        };
        let scope_i2 = HistoryScope {
            space_id: space_id.clone(),
            incarnation: HistoryIncarnation::from_bytes([0x02; 16]),
        };
        let n1 = NoteId::from_bytes([0x51; 16]);
        let n2 = NoteId::from_bytes([0x52; 16]);

        // 1. Stale takeover(I1) paused before apply_takeover_transition must not
        //    overwrite a concurrent Space restore(I2).
        let (sync_i1, targets_i1) = table
            .begin_space_takeover_sync(
                &scope_i1,
                LeaseEpoch::new(2).unwrap(),
                vec![(n1.clone(), LeaseEpoch::new(1).unwrap())],
            )
            .expect("initial takeover sync");

        let restored = RoomFenceTable::default();
        restored.set_room_fenced(&space_id, &n2, true);
        let restored_lock = restored.get_or_init(&scope_i2, &n2);
        {
            let mut g = restored_lock.lock_owned().await;
            let _ = restored.publish_persisted_transition(
                &scope_i2,
                &n2,
                &mut g,
                RoomFenceState::new(n2.clone(), scope_i2.clone(), LeaseEpoch::new(4).unwrap()),
                true,
                None,
            );
        }
        let spaces = BTreeSet::from([&space_id]);
        table.replace_restored_spaces(&spaces, restored);

        for (note, (lock, fenced_epoch)) in targets_i1 {
            let mut guard = lock.lock_owned().await;
            assert!(
                !table.apply_takeover_transition(
                    &scope_i1,
                    LeaseEpoch::new(2).unwrap(),
                    sync_i1,
                    &note,
                    &mut guard,
                    fenced_epoch,
                ),
                "stale pre-restore takeover must be rejected"
            );
        }
        assert!(table.is_room_fenced(&space_id, &n2));
        assert!(!table.is_room_fenced(&space_id, &n1));

        // 2. Stale takeover(epoch=2) superseded by takeover(epoch=3) must not
        //    clobber epoch=3's live active or fenced slots, and a late epoch=2
        //    begin_space_takeover_sync must return None.
        let (sync_e2, targets_e2) = table
            .begin_space_takeover_sync(
                &scope_i2,
                LeaseEpoch::new(2).unwrap(),
                vec![(n1.clone(), LeaseEpoch::new(1).unwrap())],
            )
            .expect("epoch 2 sync");
        let (sync_e3, targets_e3) = table
            .begin_space_takeover_sync(
                &scope_i2,
                LeaseEpoch::new(3).unwrap(),
                vec![(n2.clone(), LeaseEpoch::new(2).unwrap())],
            )
            .expect("epoch 3 sync supersedes epoch 2");
        assert!(
            table
                .begin_space_takeover_sync(
                    &scope_i2,
                    LeaseEpoch::new(2).unwrap(),
                    vec![(n1.clone(), LeaseEpoch::new(1).unwrap())],
                )
                .is_none(),
            "older epoch takeover must not supersede newer epoch sync"
        );
        for (note, (lock, fenced_epoch)) in targets_e3 {
            let mut guard = lock.lock_owned().await;
            assert!(table.apply_takeover_transition(
                &scope_i2,
                LeaseEpoch::new(3).unwrap(),
                sync_e3,
                &note,
                &mut guard,
                fenced_epoch,
            ));
        }
        table.open_room(&scope_i2, &n1).await.unwrap();
        for (note, (lock, fenced_epoch)) in targets_e2 {
            let mut guard = lock.lock_owned().await;
            assert!(
                !table.apply_takeover_transition(
                    &scope_i2,
                    LeaseEpoch::new(2).unwrap(),
                    sync_e2,
                    &note,
                    &mut guard,
                    fenced_epoch,
                ),
                "superseded epoch 2 takeover must be rejected"
            );
        }
        assert!(table.is_room_active(&scope_i2, &n1).await.unwrap());
        assert!(table.is_room_fenced(&space_id, &n2));
        assert!(!table.is_room_fenced(&space_id, &n1));
    }
}

#[tokio::test]
async fn ancestry_caches_only_requested_paths_and_roots_per_visibility_mode() {
    use sqlx::Connection;

    let mut conn = sqlx::SqliteConnection::connect("sqlite::memory:")
        .await
        .unwrap();
    let mut tx = BackendConn::Sqlite(&mut conn);
    let mut cache = FolderAncestryCache::default();
    let space = SpaceId::from_bytes([1; 16]);
    let folder = |i: usize| FolderId::from_bytes((i as u128).to_be_bytes());
    let revision = |i: usize| RevisionId::from_bytes((i as u128).to_be_bytes());
    let cover = NoteId::from_bytes([2; 16]);
    let leaf = MAX_FOLDER_DEPTH;
    let sibling = leaf + 1;
    let too_deep = leaf + 2;
    let cycle = leaf + 3;
    for (i, parent) in (0..=leaf).map(|i| (i, i.checked_sub(1))).chain([
        (sibling, Some(leaf - 1)),
        (too_deep, Some(leaf)),
        (cycle, Some(cycle)),
    ]) {
        cache.rows.insert(
            (space.clone(), folder(i)),
            AncestryRow {
                folder_id: folder(i),
                parent_folder_id: parent.map(folder),
                is_root: i == 0,
                is_project: i == 1,
                slug: i.to_string(),
                slug_fold: i.to_string(),
                write_locked: i == 2,
                lifecycle: if i == sibling {
                    Lifecycle::Trashed
                } else {
                    Lifecycle::Active
                },
                cover_note: (i == leaf).then(|| cover.clone()),
                head_rev_id: revision(i),
                updated_seq: None,
            },
        );
    }

    let parent = cache
        .load_ancestry_tx(&mut tx, &space, &folder(leaf - 1), false)
        .await
        .unwrap();
    assert_eq!(cache.resolved.len(), 2);
    for _ in 0..2 {
        let facts = cache
            .load_ancestry_tx(&mut tx, &space, &folder(leaf), false)
            .await
            .unwrap();
        assert_eq!(facts.folder_path, format!("{}/{leaf}", parent.folder_path));
        assert_eq!(
            facts.ancestors,
            (0..=leaf).rev().map(folder).collect::<Vec<_>>()
        );
        assert_eq!(
            facts.ancestor_revisions,
            (0..=leaf).rev().map(revision).collect::<Vec<_>>()
        );
        assert_eq!(facts.project, Some(folder(1)));
        assert!(facts.write_locked);
        assert_eq!(facts.cover_note.as_ref(), Some(&cover));
        assert_eq!(cache.resolved.len(), 3);
    }

    let side = cache
        .load_ancestry_tx(&mut tx, &space, &folder(sibling), false)
        .await
        .unwrap();
    assert_eq!(
        side.folder_path,
        format!("{}/{sibling}", parent.folder_path)
    );
    assert_eq!(side.folder_lifecycle, Lifecycle::Trashed);
    assert_eq!(side.cover_note, None);
    assert!(matches!(
        cache
            .load_ancestry_tx(&mut tx, &space, &folder(sibling), true)
            .await,
        Err(PortError::Domain(DomainError::ResourceNotFound))
    ));
    for invalid in [too_deep, cycle] {
        assert!(matches!(
            cache
                .load_ancestry_tx(&mut tx, &space, &folder(invalid), false)
                .await,
            Err(PortError::Internal(_))
        ));
    }
    assert_eq!(cache.resolved.len(), 4);
    cache
        .load_ancestry_tx(&mut tx, &space, &folder(leaf), true)
        .await
        .unwrap();
    assert_eq!(cache.resolved.len(), 6);
}

#[tokio::test]
async fn live_note_facts_need_only_placement_revision_and_purge_fence() {
    use notarium_core::auth::{SpaceKind, SpaceLifecycle};
    use sqlx::Connection;

    let mut conn = sqlx::SqliteConnection::connect("sqlite::memory:")
        .await
        .unwrap();
    let space = Space {
        id: SpaceId::from_bytes([1; 16]),
        kind: SpaceKind::Personal,
        lifecycle: SpaceLifecycle::Active,
    };
    let note = NoteId::from_bytes([2; 16]);
    let root = FolderId::from_bytes([3; 16]);
    let revision = RevisionId::from_bytes([4; 16]);
    sqlx::query(
        "CREATE TEMP TABLE folder_heads AS SELECT ?1 AS space_id, ?2 AS folder_id,
                NULL AS parent_folder_id, 1 AS is_root, 1 AS is_project, 'root' AS slug,
                'root' AS slug_fold, NULL AS write_lock_json, 'active' AS lifecycle_state,
                NULL AS cover_note_id, ?3 AS head_rev_id, 1 AS updated_seq",
    )
    .bind(space.id.as_str())
    .bind(root.as_str())
    .bind(RevisionId::from_bytes([5; 16]).as_str())
    .execute(&mut conn)
    .await
    .unwrap();
    // A project memory at the root needs its binding even for a visibility recheck.
    sqlx::query(
        "CREATE TEMP TABLE note_heads AS SELECT ?1 AS space_id, ?2 AS note_id,
                ?3 AS parent_folder_id, 'agent-memory' AS doc_class, ?4 AS head_rev_id,
                'active' AS lifecycle_state, 'project' AS memory_slot_kind,
                ?3 AS memory_slot_owner, 'topic' AS memory_slot_category",
    )
    .bind(space.id.as_str())
    .bind(note.as_str())
    .bind(root.as_str())
    .bind(revision.as_str())
    .execute(&mut conn)
    .await
    .unwrap();
    sqlx::query("CREATE TEMP TABLE revision_purge_fences AS SELECT ?1 AS space_id, ?2 AS note_id")
        .bind(SpaceId::from_bytes([6; 16]).as_str())
        .bind(note.as_str())
        .execute(&mut conn)
        .await
        .unwrap();
    let mut cache = FolderAncestryCache::default();
    let live = cache
        .live_note_facts(&mut BackendConn::Sqlite(&mut conn), &space, &note, true)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(live.facts.project, Some(root));
    assert_eq!(live.lifecycle, Lifecycle::Active);
    assert_eq!(live.revision, revision);

    sqlx::query("INSERT INTO revision_purge_fences SELECT space_id, note_id FROM note_heads")
        .execute(&mut conn)
        .await
        .unwrap();
    let mut tx = BackendConn::Sqlite(&mut conn);
    assert!(
        cache
            .live_note_facts(&mut tx, &space, &note, false)
            .await
            .unwrap()
            .is_none()
    );
}

#[tokio::test]
async fn batch_note_heads_read_only_placement_and_revision_fields() {
    use sqlx::Connection;

    let mut conn = sqlx::SqliteConnection::connect("sqlite::memory:")
        .await
        .unwrap();
    let space = SpaceId::from_bytes([1; 16]);
    let note = NoteId::from_bytes([2; 16]);
    let parent = FolderId::from_bytes([3; 16]);
    let revision = RevisionId::from_bytes([4; 16]);
    let digest = ContentDigest::from_bytes([5; 32]);
    // A replay can reference many notes whose titles grew after the command.
    // The visibility check must work without fetching titles or their folded keys.
    sqlx::query(
        "CREATE TEMP TABLE note_heads AS SELECT ?1 AS space_id, ?2 AS note_id,
                ?3 AS parent_folder_id, 'Test' AS slug, 'test' AS slug_fold,
                'user-doc' AS doc_class, ?4 AS head_rev_id, ?5 AS content_blake3,
                'active' AS lifecycle_state, 9 AS updated_seq, NULL AS memory_slot_kind,
                NULL AS memory_slot_owner, NULL AS memory_slot_category",
    )
    .bind(space.as_str())
    .bind(note.as_str())
    .bind(parent.as_str())
    .bind(revision.as_str())
    .bind(digest.as_bytes().as_slice())
    .execute(&mut conn)
    .await
    .unwrap();

    let mut tx = BackendConn::Sqlite(&mut conn);
    let mut ids = vec![NoteId::from_bytes([6; 16]); 200];
    ids.push(note.clone());
    let heads = load_note_heads_batch_tx(&mut tx, &space, &ids)
        .await
        .unwrap();
    assert_eq!(heads.len(), 1);
    let head = &heads[&note];
    assert_eq!(head.note_id, note);
    assert_eq!(head.parent_folder_id, parent);
    assert_eq!(head.slug, "Test");
    assert_eq!(head.slug_fold, "test");
    assert_eq!(head.doc_class, DocClass::UserDoc);
    assert_eq!(head.head_rev_id, revision);
    assert_eq!(head.content_digest, Some(digest));
    assert_eq!(head.lifecycle, Lifecycle::Active);
    assert_eq!(head.updated_seq.get(), 9);
    assert!(head.memory_slot.is_none());

    sqlx::query(
        "UPDATE note_heads SET doc_class = 'agent-memory',
                 memory_slot_kind = 'project', memory_slot_owner = parent_folder_id,
                 memory_slot_category = 'topic'",
    )
    .execute(&mut conn)
    .await
    .unwrap();
    let mut tx = BackendConn::Sqlite(&mut conn);
    let heads = load_note_heads_batch_tx(&mut tx, &space, std::slice::from_ref(&note))
        .await
        .unwrap();
    assert_eq!(
        heads[&note].memory_slot,
        Some(MemorySlotBinding {
            target: MemoryTarget::Project {
                folder: FolderRef {
                    space_id: space,
                    folder_id: parent
                }
            },
            category: "topic".into(),
        })
    );
}

#[tokio::test]
async fn batch_metadata_survives_revision_query_boundaries() {
    use sqlx::Connection;

    let mut conn = sqlx::SqliteConnection::connect("sqlite::memory:")
        .await
        .unwrap();
    let space = SpaceId::from_bytes([1; 16]);
    let rev = RevisionId::from_bytes([2; 16]);
    sqlx::query(
        "CREATE TABLE revisions AS SELECT ?1 AS space_id, ?2 AS rev_id,
                 'note' AS entity_type, 'n' AS entity_key, x'0102' AS metadata_msgpack,
                 1 AS visibility_seq",
    )
    .bind(space.as_str())
    .bind(rev.as_str())
    .execute(&mut conn)
    .await
    .unwrap();
    let mut tx = BackendConn::Sqlite(&mut conn);
    let mut remaining = 3;
    // A second query in the same operation must not reset the allowance.
    load_note_revisions_batch_tx(
        &mut tx,
        &space,
        std::slice::from_ref(&rev),
        None,
        &mut remaining,
    )
    .await
    .unwrap();
    assert_eq!(remaining, 1);
    assert!(matches!(
        load_note_revisions_batch_tx(&mut tx, &space, &[rev], None, &mut remaining).await,
        Err(PortError::Domain(DomainError::ValidationFailed { diagnostic }))
            if diagnostic.reason == ValidationReason::BudgetExceeded
    ));
}

#[tokio::test]
async fn receipt_and_egress_metadata_survive_large_evaluated_fields() {
    use notarium_core::{document::MAX_BATCH_METADATA_BYTES, query::FieldObservation};
    use sqlx::Connection;

    let mut conn = sqlx::SqliteConnection::connect("sqlite::memory:")
        .await
        .unwrap();
    let space = SpaceId::from_bytes([1; 16]);
    let incarnation = [2_u8; 16];
    let note = NoteId::from_bytes([3; 16]);
    let revs: Vec<_> = (1..=33)
        .map(|id| RevisionId::from_bytes([id; 16]))
        .collect();
    let metadata = RevisionMetadataEnvelope::v1(RevisionMetadataPayload::Note(
        crate::codec::NoteRevisionMetadata {
            folder_page: false,
            note_id: note.clone(),
            parent_folder_id: FolderId::from_bytes([4; 16]),
            is_root_child: true,
            slug: "note".into(),
            slug_fold: "note".into(),
            title: "Note".into(),
            doc_class: DocClass::UserDoc,
            memory_slot: None,
            lifecycle: Lifecycle::Active,
            visibility_mask: 0,
            byte_size: 10,
            content_digest: Some(ContentDigest::from_bytes([5; 32])),
            schema_revision: Some(RevisionId::from_bytes([40; 16])),
            raw_fields: Some(BTreeMap::new()),
            evaluated_fields: BTreeMap::from([(
                "k".repeat(MAX_BATCH_METADATA_BYTES / revs.len() + 1),
                FieldObservation::Absent,
            )]),
            diagnostics: Vec::new(),
            logical_updated_at: None,
        },
    ))
    .encode()
    .unwrap();
    assert!(metadata.len() * revs.len() > MAX_BATCH_METADATA_BYTES);
    // Store one payload while yielding a full snapshot for each revision.
    sqlx::query(
        "CREATE TABLE snapshot AS SELECT ?1 AS space_id, ?2 AS history_incarnation,
                 'note' AS entity_type, ?3 AS entity_key, ?4 AS metadata_msgpack,
                 1 AS visibility_seq",
    )
    .bind(space.as_str())
    .bind(incarnation.as_slice())
    .bind(note.as_str())
    .bind(metadata)
    .execute(&mut conn)
    .await
    .unwrap();
    sqlx::query("CREATE TABLE ids (rev_id TEXT)")
        .execute(&mut conn)
        .await
        .unwrap();
    for rev in &revs {
        sqlx::query("INSERT INTO ids VALUES (?1)")
            .bind(rev.as_str())
            .execute(&mut conn)
            .await
            .unwrap();
    }
    sqlx::query("CREATE VIEW revisions AS SELECT * FROM snapshot CROSS JOIN ids")
        .execute(&mut conn)
        .await
        .unwrap();
    let mut tx = BackendConn::Sqlite(&mut conn);
    for scope in [None, Some(incarnation.as_slice())] {
        let rows = load_note_revision_facts_batch_tx(&mut tx, &space, &revs, scope)
            .await
            .unwrap();
        assert_eq!(rows.len(), revs.len());
        assert_eq!(rows[&revs[0]].entity_key, note.as_str());
        let facts = rows[&revs[0]].snapshot().unwrap().unwrap();
        assert_eq!(facts.parent_folder_id, FolderId::from_bytes([4; 16]));
        assert_eq!(facts.doc_class, DocClass::UserDoc);
        assert_eq!(facts.lifecycle, Lifecycle::Active);
        assert_eq!(
            facts.content_digest,
            Some(ContentDigest::from_bytes([5; 32]))
        );
    }
}

#[tokio::test]
async fn placement_batches_resume_only_the_expired_suffix() {
    let ids: Vec<_> = (1..=11).map(|id| NoteId::from_bytes([id; 16])).collect();
    let ample_budget = notarium_core::ports::CallBudget {
        request: notarium_core::ids::RequestId::from_bytes([7; 16]),
        cancellation: Default::default(),
        remaining: std::time::Duration::from_secs(3),
    };
    // With ample budget, a normal batch finishes in a single transaction, and
    // snapshot deadlines step down 11 -> 8 -> 1 resuming only the unfinished suffix.
    let mut full_sizes = Vec::new();
    let full = read_placement_batches(&ample_budget, &ids, |batch, attempt| {
        assert!(attempt.remaining <= ample_budget.remaining);
        full_sizes.push(batch.len());
        async move { Ok(batch.into_iter().map(|id| (id, ())).collect()) }
    })
    .await
    .unwrap();
    assert_eq!(full_sizes, [11]);
    assert_eq!(full.into_keys().collect::<Vec<_>>(), ids);

    let mut step_sizes = Vec::new();
    let stepped = read_placement_batches(&ample_budget, &ids, |batch, attempt| {
        assert!(attempt.remaining <= ample_budget.remaining);
        step_sizes.push(batch.len());
        let expired = step_sizes.len() == 1 || step_sizes.len() == 3;
        async move {
            if expired {
                return Err(crate::codec::deadline_not_committed(
                    "placement",
                    "short snapshot",
                ));
            }
            Ok(batch.into_iter().map(|id| (id, ())).collect())
        }
    })
    .await
    .unwrap();
    assert_eq!(step_sizes, [11, 8, 3, 1, 1, 1]);
    assert_eq!(stepped.into_keys().collect::<Vec<_>>(), ids);

    // Under a tight budget (< 2 * PG_READ_SNAPSHOT_LIMIT), start conservatively at 8.
    let tight_budget = notarium_core::ports::CallBudget {
        request: notarium_core::ids::RequestId::from_bytes([8; 16]),
        cancellation: Default::default(),
        remaining: std::time::Duration::from_millis(400),
    };
    let mut tight_sizes = Vec::new();
    let tight = read_placement_batches(&tight_budget, &ids, |batch, attempt| {
        assert!(attempt.remaining <= tight_budget.remaining);
        tight_sizes.push(batch.len());
        let expired = tight_sizes.len() == 2;
        async move {
            if expired {
                return Err(crate::codec::deadline_not_committed(
                    "placement",
                    "short snapshot",
                ));
            }
            Ok(batch.into_iter().map(|id| (id, ())).collect())
        }
    })
    .await
    .unwrap();
    assert_eq!(tight_sizes, [8, 3, 1, 1, 1]);
    assert_eq!(tight.into_keys().collect::<Vec<_>>(), ids);
}

#[tokio::test]
async fn cached_and_historical_facts_keep_root_services_out_of_projects() {
    use notarium_core::auth::{SpaceKind, SpaceLifecycle};
    use sqlx::Connection;

    let mut conn = sqlx::SqliteConnection::connect("sqlite::memory:")
        .await
        .unwrap();
    sqlx::query(
        "CREATE TABLE folder_heads (
            space_id TEXT, folder_id TEXT, parent_folder_id TEXT, is_root INTEGER,
            is_project INTEGER, slug TEXT, slug_fold TEXT, write_lock_json TEXT,
            lifecycle_state TEXT, cover_note_id TEXT, head_rev_id TEXT, updated_seq INTEGER
        )",
    )
    .execute(&mut conn)
    .await
    .unwrap();
    let mut cache = FolderAncestryCache::default();
    let mut history = HistoricalFolderCache::default();
    let space = Space {
        id: SpaceId::from_bytes([1; 16]),
        kind: SpaceKind::Personal,
        lifecycle: SpaceLifecycle::Active,
    };
    let scope = HistoryScope {
        space_id: space.id.clone(),
        incarnation: HistoryIncarnation::from_bytes([1; 16]),
    };
    let folder = |i| FolderId::from_bytes([i; 16]);
    for (id, parent, slug, is_project) in [
        (1, None, "root", true),
        (2, Some(1), ".Abilities", false),
        (3, Some(2), "extra", false),
        (4, Some(1), ".project-abilities", false),
        (5, Some(1), "team", true),
        (6, Some(5), "docs", true),
        (7, Some(6), ".abilities", false),
    ] {
        sqlx::query(
            "INSERT INTO folder_heads VALUES (?, ?, ?, ?, ?, ?, ?, NULL, 'active', NULL, ?, ?)",
        )
        .bind(space.id.as_str())
        .bind(folder(id).to_string())
        .bind(parent.map(|i| folder(i).to_string()))
        .bind(parent.is_none())
        .bind(is_project)
        .bind(slug)
        .bind(slug.to_ascii_lowercase())
        .bind(RevisionId::from_bytes([id; 16]).to_string())
        .bind(i64::from(id))
        .execute(&mut conn)
        .await
        .unwrap();
    }
    let mut tx = BackendConn::Sqlite(&mut conn);
    // A single row miss preloads the complete chain, excluding siblings.
    cache
        .get_or_load_row_opt_tx(&mut tx, &space.id, &folder(7))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(cache.rows.len(), 4);
    let root_row = cache.cached_row(&space.id, &folder(1)).unwrap();
    assert!(cache.cached_row(&space.id, &folder(2)).is_none());
    // An earlier parent outside the preloaded chain has not changed since
    // this cut. No revision table is needed to reconstruct its whole branch.
    let (_, prior) = history
        .build_resource_facts_at_cut_tx(
            &mut tx,
            &scope,
            &space,
            SpaceSeq::new(7).unwrap(),
            &cache,
            &folder(3),
            DocClass::UserDoc,
            None,
            None,
            true,
        )
        .await
        .unwrap();
    assert!(prior.space_service);
    assert_eq!(prior.ancestors, [folder(3), folder(2), folder(1)]);
    assert_eq!(history.other_branches.rows.len(), 3);
    // A more recent parent cannot lead to the branch at the requested
    // cut. Stop there, even when its new live ancestors are numerous.
    let mut detached = FolderAncestryCache::default();
    detached
        .preload_until_tx(&mut tx, &space.id, &[folder(7)], 6)
        .await
        .unwrap();
    assert_eq!(detached.rows.len(), 1);
    assert!(detached.cached_row(&space.id, &folder(6)).is_none());
    let unmarked = FolderAncestryFacts::root(AncestryRow {
        is_project: false,
        ..root_row.clone()
    });
    let (ordinary, placement) = unmarked.for_resource(&space, DocClass::UserDoc, None, None);
    assert_eq!(ordinary.project, None);
    assert!(!placement.space_service);

    let abilities = load_active_abilities_folders_batch_tx(
        &mut tx,
        &space.id,
        &folder(1),
        &[folder(1), folder(5), folder(6)],
    )
    .await
    .unwrap();
    assert_eq!(abilities.len(), 2);
    assert_eq!(abilities[&folder(1)].folder_id, folder(4));
    assert_eq!(abilities[&folder(6)].folder_id, folder(7));

    let slot = |kind: &str, owner: String| {
        decode_memory_slot(
            &space.id,
            Some(kind.to_owned()),
            Some(owner),
            Some("topic".to_owned()),
        )
        .unwrap()
        .unwrap()
    };
    let user = slot("user", PrincipalId::from_bytes([9; 16]).to_string());
    let root = slot("project", folder(1).to_string());
    let root_folder = cache
        .load_ancestry_tx(&mut tx, &space.id, &folder(1), true)
        .await
        .unwrap();
    assert_eq!(
        root_folder.for_folder(&space, DocClass::Profile).project,
        Some(folder(1))
    );
    for (id, class, binding, project) in [
        (1, DocClass::Profile, None, None),
        (1, DocClass::AgentMemory, Some(&user), None),
        (1, DocClass::AgentMemory, None, None),
        (1, DocClass::AgentMemory, Some(&root), Some(1)),
        (1, DocClass::UserDoc, None, Some(1)),
        (2, DocClass::Skill, None, None),
        (3, DocClass::UserDoc, None, None),
        (4, DocClass::Skill, None, Some(1)),
        (5, DocClass::UserDoc, None, Some(5)),
        (6, DocClass::UserDoc, None, Some(6)),
        (7, DocClass::Skill, None, Some(6)),
    ] {
        let parent = folder(id);
        let head = NoteHeadRow {
            note_id: NoteId::from_bytes([9; 16]),
            parent_folder_id: parent.clone(),
            slug: "note".into(),
            slug_fold: "note".into(),
            title: "Note".into(),
            title_fold: "note".into(),
            doc_class: class,
            memory_slot: binding.cloned(),
            head_rev_id: RevisionId::from_bytes([8; 16]),
            content_digest: None,
            byte_size: 0,
            lifecycle: Lifecycle::Active,
            visibility_mask: 0,
            settlement_successor_id: None,
            created_seq: SpaceSeq::new(1).unwrap(),
            updated_seq: SpaceSeq::new(1).unwrap(),
            created_at: decode_timestamp_parts(1, 0).unwrap(),
            updated_at: decode_timestamp_parts(1, 0).unwrap(),
            last_actor_id: PrincipalId::from_bytes([9; 16]),
        };
        let single = head
            .resource_facts_tx(&mut tx, &space, &folder(1), true)
            .await
            .unwrap();
        let live = cache
            .build_resource_facts_tx(
                &mut tx,
                &space,
                &parent,
                class,
                binding,
                Some(head.note_id.clone()),
                true,
            )
            .await
            .unwrap();
        let historical = history
            .build_resource_facts_at_cut_tx(
                &mut tx,
                &scope,
                &space,
                SpaceSeq::new(7).unwrap(),
                &cache,
                &parent,
                class,
                binding,
                Some(head.note_id),
                true,
            )
            .await
            .unwrap();
        assert_eq!(single.0, live.0);
        assert_eq!(single.1.ancestor_revisions, live.1.ancestor_revisions);
        assert_eq!(live.0, historical.0);
        for (facts, ancestry) in [single, live, historical] {
            assert_eq!(facts.project, project.map(folder), "{class:?} under {id}");
            assert_eq!(ancestry.project, facts.project);
            assert_eq!(ancestry.space_service, project.is_none());
        }
    }
}

#[test]
fn memory_slot_decoding_rejects_partial_or_ambiguous_bindings() {
    let space = SpaceId::from_bytes([1; 16]);
    let owner = FolderId::from_bytes([2; 16]).to_string();
    assert_eq!(decode_memory_slot(&space, None, None, None).unwrap(), None);
    for (kind, owner, category) in [
        (None, Some(owner.as_str()), Some("topic")),
        (Some("project"), None, Some("topic")),
        (Some("project"), Some(owner.as_str()), None),
        (Some("project"), Some(owner.as_str()), Some("Topic")),
        (Some("project"), Some("unknown"), Some("topic")),
        (Some("user"), Some(owner.as_str()), Some("topic")),
        (Some("ordinary"), Some(owner.as_str()), Some("topic")),
    ] {
        assert!(
            decode_memory_slot(
                &space,
                kind.map(str::to_owned),
                owner.map(str::to_owned),
                category.map(str::to_owned)
            )
            .is_err()
        );
    }
}
