use std::{
    collections::{HashMap, HashSet},
    sync::{
        Arc, Mutex, Weak,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

use notarium_canonical::{
    CanonicalStore, CollabRoomState, CommittedTargets, NoteCollabAdmissionMeta, OpenCollabSession,
    SpaceSignal,
};
use notarium_core::{
    DomainError,
    classes::DocClass,
    error::{CommitEffect, OperationalFailure, PortError, RetryAdvice, ValidationReason},
    ids::{ContentDigest, LineageEpoch, NoteId, RequestId, SpaceId},
    model::HistoryScope,
    ports::{
        AuthorityVersion, CallBudget, Cancellation, MaintenanceContext, PortFuture,
        RevocationNotice, RevocationReason, RevocationSelector, RevocationSubscriber,
        ServiceAuthority, ServicePurpose, SessionRevocationPort, SpaceContext,
    },
};
use tokio::{
    sync::{Mutex as AsyncMutex, Semaphore, broadcast, mpsc},
    time::{Instant, timeout},
};

use crate::{
    interceptor::WeakInterceptor,
    room::{EvictedPeerScope, JoinOutcome, Room, RoomCommand, RoomHandle, recover_fenced},
    session::{
        CollabPeerSession, CollabSessionAuth, OutboundAuthority, PeerGuard, PeerOutbound,
        SessionClose,
    },
    wire::{LineageHello, LineageMismatch, PeerRole, decode_hello},
};

const OPEN_ATTEMPTS: usize = 3;
const OPERATION_TIMEOUT: Duration = Duration::from_secs(10);
const DEFAULT_MAX_ACTIVE_ROOMS: usize = 512;
const DEFAULT_MAX_ROOMS_PER_SPACE: usize = 128;
const DEFAULT_MAX_TOTAL_PEERS: usize = 4096;
const LIFECYCLE_DRAIN_CONCURRENCY: usize = 32;

#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct CollabConfig {
    pub idle_checkpoint: Duration,
    pub periodic_checkpoint: Duration,
    pub checkpoint_updates: u64,
    pub wal_coalesce: Duration,
    pub idle_unload: Duration,
    pub handshake_timeout: Duration,
    pub max_active_rooms: usize,
    pub max_rooms_per_space: usize,
    pub max_total_peers: usize,
}

impl Default for CollabConfig {
    fn default() -> Self {
        Self {
            idle_checkpoint: Duration::from_secs(3),
            periodic_checkpoint: Duration::from_secs(60),
            checkpoint_updates: 128,
            wal_coalesce: Duration::from_millis(2),
            idle_unload: Duration::from_secs(30),
            handshake_timeout: Duration::from_secs(10),
            max_active_rooms: DEFAULT_MAX_ACTIVE_ROOMS,
            max_rooms_per_space: DEFAULT_MAX_ROOMS_PER_SPACE,
            max_total_peers: DEFAULT_MAX_TOTAL_PEERS,
        }
    }
}

impl CollabConfig {
    fn valid(&self) -> bool {
        let now = Instant::now();
        self.checkpoint_updates > 0
            && (1..=Semaphore::MAX_PERMITS).contains(&self.max_active_rooms)
            && (1..=Semaphore::MAX_PERMITS).contains(&self.max_rooms_per_space)
            && (1..=Semaphore::MAX_PERMITS).contains(&self.max_total_peers)
            && !self.idle_checkpoint.is_zero()
            && !self.periodic_checkpoint.is_zero()
            && !self.handshake_timeout.is_zero()
            && self.idle_unload >= self.idle_checkpoint
            && self.wal_coalesce < Duration::from_millis(3)
            && [
                self.idle_checkpoint,
                self.periodic_checkpoint,
                self.wal_coalesce,
                self.idle_unload,
                self.handshake_timeout,
            ]
            .into_iter()
            .all(|duration| now.checked_add(duration).is_some())
    }
}

pub(crate) struct SpaceRoomPermit {
    hub: Weak<HubInner>,
    space: SpaceId,
}

impl Drop for SpaceRoomPermit {
    fn drop(&mut self) {
        if let Some(hub) = self.hub.upgrade() {
            let mut counts = hub.space_room_counts.lock().expect("space room counts");
            if let Some(count) = counts.get_mut(&self.space) {
                *count = count.saturating_sub(1);
                if *count == 0 {
                    counts.remove(&self.space);
                }
            }
        }
    }
}

type RoomKey = (SpaceId, NoteId);

pub(crate) struct RoomSlot {
    key: RoomKey,
    hub: Weak<HubInner>,
    state: AsyncMutex<Option<RoomHandle>>,
    #[cfg(test)]
    lock_entered: tokio::sync::Notify,
}

impl Drop for RoomSlot {
    fn drop(&mut self) {
        if let Some(hub) = self.hub.upgrade() {
            let mut slots = hub.slots.lock().expect("room registry");
            if slots
                .get(&self.key)
                .is_some_and(|slot| std::ptr::eq(slot.as_ptr(), self))
            {
                slots.remove(&self.key);
            }
        }
    }
}

pub(crate) struct HubInner {
    pub store: CanonicalStore,
    pub config: CollabConfig,
    pub owner: Arc<str>,
    entropy: u64,
    next_id: AtomicU64,
    slots: Mutex<HashMap<RoomKey, Weak<RoomSlot>>>,
    active: Mutex<HashMap<RoomKey, RoomHandle>>,
    room_capacity: Arc<Semaphore>,
    space_room_counts: Mutex<HashMap<SpaceId, usize>>,
    peer_capacity: Arc<Semaphore>,
    peers: Mutex<HashMap<u64, PeerRegistration>>,
    unsettled_shutdown_rooms: Mutex<HashMap<(HistoryScope, NoteId), UnsettledRoomMeta>>,
    accept_closed: Cancellation,
    shutdown: Cancellation,
    #[cfg(test)]
    admit_error_for_test: Mutex<Option<PortError>>,
    #[cfg(test)]
    on_unsettled_slot_locked_for_test: Mutex<Option<Box<dyn FnOnce() + Send>>>,
    #[cfg(test)]
    on_before_recover_close_for_test: Mutex<Option<Arc<crate::room::BeforeRecoverCloseHook>>>,
}

#[derive(Clone, Debug, Default)]
struct UnsettledRoomMeta {
    policy_evicted_scopes: HashSet<EvictedPeerScope>,
    policy_evictions_overflowed: bool,
    opening_space_epoch: AuthorityVersion,
}

impl UnsettledRoomMeta {
    fn record_policy_eviction(&mut self, evicted: EvictedPeerScope) {
        if self.policy_evicted_scopes.contains(&evicted) {
            return;
        }
        if self.policy_evicted_scopes.len() < crate::room::MAX_TRACKED_POLICY_EVICTIONS {
            self.policy_evicted_scopes.insert(evicted);
        } else {
            self.policy_evictions_overflowed = true;
        }
    }
}

struct PeerRegistration {
    scope: HistoryScope,
    note: NoteId,
    evicted_scope: EvictedPeerScope,
    guard: Weak<PeerGuard>,
    admitted: bool,
}

impl Drop for HubInner {
    fn drop(&mut self) {
        self.accept_closed.cancel();
        self.shutdown.cancel();
    }
}

/// The trusted composition owner keeps one hub for each canonical runtime.
#[derive(Clone)]
pub struct CollabHub(pub(crate) Arc<HubInner>);

impl CollabHub {
    pub fn new(store: CanonicalStore, config: CollabConfig) -> Result<Self, PortError> {
        Self::new_inner(store, config, true)
    }

    #[cfg(test)]
    pub(crate) fn new_without_storage_watcher(
        store: CanonicalStore,
        config: CollabConfig,
    ) -> Result<Self, PortError> {
        Self::new_inner(store, config, false)
    }

    fn new_inner(
        store: CanonicalStore,
        config: CollabConfig,
        spawn_watcher: bool,
    ) -> Result<Self, PortError> {
        if !config.valid() {
            return Err(DomainError::validation(ValidationReason::InvalidRange).into());
        }
        let runtime = tokio::runtime::Handle::try_current()
            .map_err(|_| operation_error(b"collab_runtime_missing", CommitEffect::NotCommitted))?;
        let mut entropy = [0; 16];
        getrandom::fill(&mut entropy)
            .map_err(|_| operation_error(b"collab_owner_entropy", CommitEffect::NotCommitted))?;
        let owner: Arc<str> = Arc::from(format!("collab-{:032x}", u128::from_be_bytes(entropy)));
        let entropy = u64::from_be_bytes(entropy[..8].try_into().expect("fixed entropy length"));
        let signals = spawn_watcher.then(|| store.subscribe_space_signals());
        let inner = Arc::new(HubInner {
            store,
            room_capacity: Arc::new(Semaphore::new(config.max_active_rooms)),
            space_room_counts: Mutex::default(),
            peer_capacity: Arc::new(Semaphore::new(config.max_total_peers)),
            config,
            owner,
            entropy,
            next_id: AtomicU64::new(1),
            slots: Mutex::default(),
            active: Mutex::default(),
            peers: Mutex::default(),
            unsettled_shutdown_rooms: Mutex::default(),
            accept_closed: Cancellation::default(),
            shutdown: Cancellation::default(),
            #[cfg(test)]
            admit_error_for_test: Mutex::default(),
            #[cfg(test)]
            on_unsettled_slot_locked_for_test: Mutex::default(),
            #[cfg(test)]
            on_before_recover_close_for_test: Mutex::default(),
        });
        if let Some(signals) = signals {
            runtime.spawn(watch_storage(
                Arc::downgrade(&inner),
                inner.shutdown.clone(),
                signals,
            ));
        }
        Ok(Self(inner))
    }

    /// Register the hub's interceptor without creating a store-to-hub ownership cycle.
    pub fn register(&self) -> Result<(), PortError> {
        self.0
            .store
            .register_collab_interceptor(Arc::new(WeakInterceptor(Arc::downgrade(&self.0))))
    }

    /// Subscribe this hub to a shared `SessionRevocationPort` so post-commit
    /// revocations evict matching peers and settle affected rooms cleanly.
    pub fn subscribe_revocations(&self, registry: &dyn SessionRevocationPort) {
        registry.subscribe(Arc::new(CollabRevocationSubscriber(Arc::downgrade(
            &self.0,
        ))));
    }

    pub fn active_room_count(&self) -> usize {
        self.0.active.lock().expect("active rooms").len()
    }

    /// Gracefully reject new peers, settle and close all active rooms cleanly
    /// within `budget`, and stop background watchers.
    pub async fn shutdown(&self, budget: &CallBudget) -> Result<(), PortError> {
        let deadline = Instant::now()
            .checked_add(budget.remaining)
            .ok_or_else(|| DomainError::validation(ValidationReason::InvalidRange))?;
        self.0.accept_closed.cancel();

        // Close any peers still waiting on initial handshake or connected.
        let guards: Vec<_> = {
            self.0
                .peers
                .lock()
                .expect("peer registry")
                .values()
                .filter_map(|peer| peer.guard.upgrade())
                .collect()
        };
        for guard in guards {
            guard.close(SessionClose::GOING_AWAY);
        }

        // Wait for any in-flight room opens to register their handles.
        let slots: Vec<_> = {
            self.0
                .slots
                .lock()
                .expect("room registry")
                .values()
                .filter_map(Weak::upgrade)
                .collect()
        };
        for slot in slots {
            let mut slot_budget = budget.clone();
            slot_budget.remaining = deadline.saturating_duration_since(Instant::now());
            drop(lock_slot(&slot, &slot_budget).await?);
        }

        let mut first_error = None;
        let mut pending_rooms = self.0.active_rooms().into_iter();
        let mut draining = tokio::task::JoinSet::new();
        let mut any_room_started_close = false;
        let hub_for_shutdown = Arc::clone(&self.0);
        let spawn_room_shutdown = |set: &mut tokio::task::JoinSet<Result<(), PortError>>,
                                   room: RoomHandle,
                                   budget: CallBudget,
                                   deadline: Instant| {
            let hub = Arc::clone(&hub_for_shutdown);
            set.spawn(async move {
                let cancellation = budget.cancellation.clone();
                let mut room_budget = budget;
                room_budget.remaining = deadline.saturating_duration_since(Instant::now());
                match await_bounded(
                    &cancellation,
                    deadline,
                    b"collab_hub_shutdown",
                    room.shutdown(room_budget.clone()),
                )
                .await
                .map_err(upgrade_effect_unknown)?
                {
                    Ok(true) | Ok(false) => {
                        await_bounded(
                            &cancellation,
                            deadline,
                            b"collab_hub_shutdown_stop",
                            room.stopped().cancelled(),
                        )
                        .await
                        .map_err(upgrade_effect_unknown)?;
                        Ok(())
                    }
                    Err(error) => {
                        await_bounded(
                            &cancellation,
                            deadline,
                            b"collab_hub_shutdown_stop",
                            room.stopped().cancelled(),
                        )
                        .await
                        .map_err(upgrade_effect_unknown)?;
                        if crate::room::scope_has_changed(&error) {
                            hub.clear_unsettled(room.scope(), room.note());
                            return Ok(());
                        }
                        if crate::room::is_fatal_room_metadata_error(&error) {
                            let slot = hub.slot(room.scope(), room.note());
                            let mut rem = room_budget;
                            rem.remaining = deadline.saturating_duration_since(Instant::now());
                            let _held = lock_slot(&slot, &rem)
                                .await
                                .map_err(upgrade_effect_unknown)?;
                            rem.remaining = deadline.saturating_duration_since(Instant::now());
                            return match await_bounded(
                                &cancellation,
                                deadline,
                                b"collab_hub_shutdown_recovery",
                                hub.recover_unhosted(&rem, room.scope(), room.note()),
                            )
                            .await
                            .map_err(upgrade_effect_unknown)?
                            {
                                Ok(_) => Ok(()),
                                Err(rec_err) if crate::room::scope_has_changed(&rec_err) => Ok(()),
                                Err(rec_err) => Err(upgrade_effect_unknown(rec_err)),
                            };
                        }
                        Err(error)
                    }
                }
            });
        };
        for _ in 0..LIFECYCLE_DRAIN_CONCURRENCY {
            if budget.cancellation.is_cancelled() {
                draining.abort_all();
                return Err(shutdown_cancelled_error(
                    b"collab_hub_shutdown",
                    any_room_started_close,
                ));
            }
            let Some(room) = pending_rooms.next() else {
                break;
            };
            if Instant::now() >= deadline {
                first_error.get_or_insert_with(|| {
                    shutdown_deadline_error(b"collab_hub_shutdown", any_room_started_close)
                });
                break;
            }
            any_room_started_close = true;
            spawn_room_shutdown(&mut draining, room, budget.clone(), deadline);
        }
        loop {
            let joined = tokio::select! {
                biased;
                () = budget.cancellation.cancelled() => {
                    draining.abort_all();
                    return Err(shutdown_cancelled_error(
                        b"collab_hub_shutdown",
                        any_room_started_close,
                    ));
                }
                next = draining.join_next() => match next {
                    Some(joined) => joined,
                    None => break,
                }
            };
            match joined {
                Ok(Ok(())) => {}
                Ok(Err(error)) => {
                    first_error.get_or_insert(error);
                }
                Err(_) => {
                    first_error.get_or_insert_with(|| {
                        operation_error(b"collab_hub_shutdown_join", CommitEffect::Unknown)
                    });
                }
            }
            if Instant::now() >= deadline {
                if pending_rooms.next().is_some() {
                    first_error.get_or_insert_with(|| {
                        shutdown_deadline_error(b"collab_hub_shutdown", any_room_started_close)
                    });
                }
                continue;
            }
            if let Some(room) = pending_rooms.next() {
                any_room_started_close = true;
                spawn_room_shutdown(&mut draining, room, budget.clone(), deadline);
            }
        }
        if let Some(error) = first_error {
            return Err(if any_room_started_close {
                upgrade_effect_unknown(error)
            } else {
                error
            });
        }
        // A failed close or unresolved open can outlive its actor. Confirm its
        // durable outcome before a later shutdown call reports success.
        let unsettled: Vec<(HistoryScope, NoteId)> = self
            .0
            .unsettled_shutdown_rooms
            .lock()
            .expect("shutdown rooms")
            .keys()
            .cloned()
            .collect();
        for (scope, note) in unsettled {
            let slot = self.0.slot(&scope, &note);
            let mut remaining = budget.clone();
            remaining.remaining = deadline.saturating_duration_since(Instant::now());
            let _held = lock_slot(&slot, &remaining).await.map_err(|error| {
                if any_room_started_close {
                    upgrade_effect_unknown(error)
                } else {
                    error
                }
            })?;
            #[cfg(test)]
            if let Some(hook) = self
                .0
                .on_unsettled_slot_locked_for_test
                .lock()
                .expect("test hook")
                .take()
            {
                hook();
            }
            if budget.cancellation.is_cancelled() {
                return Err(shutdown_cancelled_error(
                    b"collab_shutdown_recovery",
                    any_room_started_close,
                ));
            }
            if Instant::now() >= deadline {
                return Err(shutdown_deadline_error(
                    b"collab_shutdown_recovery",
                    any_room_started_close,
                ));
            }
            remaining.remaining = deadline.saturating_duration_since(Instant::now());
            any_room_started_close = true;
            match await_bounded(
                &budget.cancellation,
                deadline,
                b"collab_shutdown_recovery",
                Box::pin(self.0.recover_unhosted(&remaining, &scope, &note)),
            )
            .await
            .map_err(upgrade_effect_unknown)?
            {
                Ok(_) => {}
                Err(error) if crate::room::scope_has_changed(&error) => {}
                Err(error) => {
                    return Err(upgrade_effect_unknown(error));
                }
            }
        }
        self.0.shutdown.cancel();
        Ok(())
    }

    pub async fn connect(
        &self,
        ctx: SpaceContext,
        note: NoteId,
        auth: CollabSessionAuth,
    ) -> Result<CollabPeerSession, PortError> {
        let started = Instant::now();
        if self.0.accept_closed.is_cancelled() {
            return Err(operation_error(
                b"collab_hub_shutting_down",
                CommitEffect::NotCommitted,
            ));
        }
        if !ctx.auth().is_external_principal() {
            return Err(DomainError::AccessDenied.into());
        }
        let Ok(peer_permit) = self.0.peer_capacity.clone().try_acquire_owned() else {
            return Err(operation_error(
                b"collab_peer_capacity_exceeded",
                CommitEffect::NotCommitted,
            ));
        };
        let guard = PeerGuard::new_with_permit(auth, Some(peer_permit));
        // Fail fast before running DB admission if credentials are already
        // revoked or expired.
        guard.check().map_err(|_| DomainError::AccessDenied)?;
        let id = self.0.next_id.fetch_add(1, Ordering::Relaxed);
        let registration = PendingPeer {
            guard: guard.clone(),
            id,
            room: None,
        };
        self.0.peers.lock().expect("peer registry").insert(
            id,
            PeerRegistration {
                scope: ctx.scope().clone(),
                note: note.clone(),
                evicted_scope: EvictedPeerScope::from_context(&ctx),
                guard: Arc::downgrade(&guard),
                admitted: false,
            },
        );
        guard.attach_hub_registration(Arc::downgrade(&self.0), id);
        // Room facts verify the history incarnation in the same SQL snapshot.
        let mut admission = ctx.budget.clone();
        admission.remaining = admission.remaining.saturating_sub(started.elapsed());
        let facts = tokio::select! {
            biased;
            () = self.0.accept_closed.cancelled() => {
                return Err(operation_error(
                    b"collab_hub_shutting_down",
                    CommitEffect::NotCommitted,
                ));
            }
            () = guard.stopped().cancelled() => return Err(DomainError::AccessDenied.into()),
            facts = self.0.store.read_room_resource_facts(Some(&admission), ctx.scope(), &note) => facts?,
        };
        guard.check().map_err(|_| DomainError::AccessDenied)?;
        let taint = ctx.auth().check_read(&facts)?;
        if facts.class != DocClass::UserDoc {
            taint.discard();
            return Err(DomainError::validation(ValidationReason::ClassMismatch).into());
        }
        let (session, outbound, ingress) =
            CollabPeerSession::pair(self.0.store.clone(), ctx.clone(), note.clone(), guard);
        // The caller owns admission until handoff. The peer has its own lifetime.
        if ctx.budget.cancellation.is_cancelled() {
            taint.discard();
            return Err(cancelled_error(b"collab_connect"));
        }
        if started.elapsed() >= ctx.budget.remaining {
            taint.discard();
            return Err(deadline_error(b"collab_connect"));
        }
        taint.commit(ctx.auth());
        let deadline = Instant::now() + self.0.config.handshake_timeout;
        tokio::spawn(serve_peer(
            Arc::downgrade(&self.0),
            registration,
            ctx,
            note,
            outbound,
            ingress,
            deadline,
        ));
        Ok(session)
    }

    /// Recover fenced rooms in bounded pages using the same path as a fresh peer.
    pub async fn recover_fenced_rooms(
        &self,
        ctx: &MaintenanceContext,
        scope: &HistoryScope,
    ) -> Result<usize, PortError> {
        // Each close commits independently. A later interruption cannot
        // certify that the whole recovery call left storage unchanged.
        let mut recovered_any = false;
        let result = self
            .recover_fenced_rooms_inner(ctx, scope, &mut recovered_any)
            .await;
        if recovered_any {
            result.map_err(upgrade_effect_unknown)
        } else {
            result
        }
    }

    async fn recover_fenced_rooms_inner(
        &self,
        ctx: &MaintenanceContext,
        scope: &HistoryScope,
        recovered_any: &mut bool,
    ) -> Result<usize, PortError> {
        ctx.authority.require(ServicePurpose::CollabRecovery)?;
        let deadline = Instant::now()
            .checked_add(ctx.budget.remaining)
            .ok_or_else(|| DomainError::validation(ValidationReason::InvalidRange))?;
        let mut recovered = 0;
        loop {
            let mut budget = ctx.budget.clone();
            budget.remaining = deadline.saturating_duration_since(Instant::now());
            let notes = self
                .0
                .store
                .list_fenced_collab_sessions(Some(&budget), scope, 64)
                .await?;
            if notes.is_empty() {
                return Ok(recovered);
            }
            for note in notes {
                let slot = self.0.slot(scope, &note);
                let mut budget = budget.clone();
                budget.remaining = deadline.saturating_duration_since(Instant::now());
                let _held = lock_slot(&slot, &budget).await?;
                budget.remaining = deadline.saturating_duration_since(Instant::now());
                if Box::pin(self.0.recover_fenced_room(&budget, scope, &note)).await? {
                    *recovered_any = true;
                    recovered += 1;
                }
            }
        }
    }

    pub async fn revoke(
        &self,
        ctx: &MaintenanceContext,
        selector: &RevocationSelector,
        authority_version: AuthorityVersion,
        reason: RevocationReason,
    ) -> Result<(), PortError> {
        // A room may finish an enqueued settlement after the subscriber stops
        // waiting. Preserve that uncertainty across the whole drain, including
        // cancellation at join and later failures during archive recovery.
        let mut settlement_started = false;
        let result = self
            .settle_revocation(
                ctx,
                selector,
                authority_version,
                reason,
                &mut settlement_started,
            )
            .await;
        if settlement_started {
            result.map_err(upgrade_effect_unknown)
        } else {
            result
        }
    }

    async fn settle_revocation(
        &self,
        ctx: &MaintenanceContext,
        selector: &RevocationSelector,
        authority_version: AuthorityVersion,
        reason: RevocationReason,
        settlement_started: &mut bool,
    ) -> Result<(), PortError> {
        ctx.authority.require(ServicePurpose::Revocation)?;
        let deadline = Instant::now()
            .checked_add(ctx.budget.remaining)
            .ok_or_else(|| DomainError::validation(ValidationReason::InvalidRange))?;
        let affected = self.0.evict_matching(selector, authority_version);
        let close_space = match (selector, reason) {
            (RevocationSelector::Space(space), RevocationReason::SpaceClosed) => Some(space),
            _ => None,
        };
        if let Some(space) = close_space {
            // Wait for in-flight durable opens to reach their room actor before
            // taking the final snapshot of rooms to close.
            let slots: Vec<_> = {
                self.0
                    .slots
                    .lock()
                    .expect("room registry")
                    .iter()
                    .filter(|((id, _), _)| id == space)
                    .filter_map(|(_, slot)| slot.upgrade())
                    .collect()
            };
            for slot in slots {
                let mut budget = ctx.budget.clone();
                budget.remaining = deadline.saturating_duration_since(Instant::now());
                drop(lock_slot(&slot, &budget).await?);
            }
        }
        let mut stale_space_close = false;
        let targeted_rooms: Vec<(RoomHandle, bool, u64)> = self
            .0
            .active_rooms()
            .into_iter()
            .filter_map(|room| {
                let key = (room.scope().space_id.clone(), room.note().clone());
                let is_target_space = close_space == Some(&room.scope().space_id);
                if is_target_space && room.opening_space_epoch() >= authority_version {
                    // Delayed/replayed SpaceClosed from an earlier archive
                    // epoch must not tear down rooms opened after reactivation.
                    stale_space_close = true;
                }
                let close = is_target_space && room.opening_space_epoch() < authority_version;
                let eviction_gen = room
                    .policy_eviction_matching(|evicted_scope| {
                        evicted_scope.matches_selector_versioned(selector, authority_version)
                    })
                    .unwrap_or(0);
                let targeted = close || affected.contains(&key) || eviction_gen != 0;
                targeted.then_some((room, close, eviction_gen))
            })
            .collect();

        let settle_one_room = |hub: Arc<HubInner>,
                               room: RoomHandle,
                               close: bool,
                               eviction_gen: u64,
                               budget: CallBudget,
                               deadline: Instant| async move {
            let needs_unhosted_recovery = if room.stopped().is_cancelled() {
                !room.was_settled()
            } else {
                match await_bounded(
                    &budget.cancellation,
                    deadline,
                    b"collab_revocation_settle",
                    room.settle_after_revoke(close),
                )
                .await?
                {
                    Ok(true) => {
                        if close {
                            await_bounded(
                                &budget.cancellation,
                                deadline,
                                b"collab_revocation_stop",
                                room.stopped().cancelled(),
                            )
                            .await?;
                            !room.was_settled()
                        } else {
                            false
                        }
                    }
                    Ok(false) => {
                        // The room began stopping naturally (e.g. idle unload)
                        // just before our revocation command arrived. Await
                        // completion and check whether it actually settled.
                        await_bounded(
                            &budget.cancellation,
                            deadline,
                            b"collab_revocation_stop",
                            room.stopped().cancelled(),
                        )
                        .await?;
                        !room.was_settled()
                    }
                    Err(error) if crate::room::is_fatal_room_metadata_error(&error) => {
                        await_bounded(
                            &budget.cancellation,
                            deadline,
                            b"collab_revocation_stop",
                            room.stopped().cancelled(),
                        )
                        .await?;
                        if crate::room::scope_has_changed(&error) {
                            hub.clear_unsettled(room.scope(), room.note());
                            false
                        } else {
                            !room.was_settled()
                        }
                    }
                    Err(error) => return Err(error),
                }
            };
            if needs_unhosted_recovery {
                let scope = room.scope();
                let note = room.note();
                let slot = hub.slot(scope, note);
                let mut rem = budget;
                rem.remaining = deadline.saturating_duration_since(Instant::now());
                let held = lock_slot(&slot, &rem).await?;
                let live_replaced = held
                    .as_ref()
                    .is_some_and(|live| hub.is_live_replacement(live, scope));
                if !live_replaced {
                    rem.remaining = deadline.saturating_duration_since(Instant::now());
                    match await_bounded(
                        &rem.cancellation,
                        deadline,
                        b"collab_revocation_recovery",
                        Box::pin(hub.recover_unhosted(&rem, scope, note)),
                    )
                    .await?
                    {
                        Ok(_) => {}
                        Err(error) if crate::room::scope_has_changed(&error) => {}
                        Err(error) => return Err(error),
                    }
                }
            }
            room.mark_policy_eviction_settled(eviction_gen);
            Ok(())
        };

        if !targeted_rooms.is_empty() {
            if ctx.budget.cancellation.is_cancelled() {
                return Err(cancelled_error(b"collab_revocation_settle"));
            }
            if Instant::now() >= deadline {
                return Err(deadline_error(b"collab_revocation_settle"));
            }
            *settlement_started = true;
        }
        let mut pending_iter = targeted_rooms.into_iter();
        let mut draining = tokio::task::JoinSet::new();
        for _ in 0..LIFECYCLE_DRAIN_CONCURRENCY {
            let Some((room, close, eviction_gen)) = pending_iter.next() else {
                break;
            };
            draining.spawn(settle_one_room(
                Arc::clone(&self.0),
                room,
                close,
                eviction_gen,
                ctx.budget.clone(),
                deadline,
            ));
        }
        let mut first_error = None;
        loop {
            let joined = tokio::select! {
                biased;
                () = ctx.budget.cancellation.cancelled() => {
                    draining.abort_all();
                    return Err(cancelled_error(b"collab_revocation_join"));
                }
                next = draining.join_next() => match next {
                    Some(joined) => joined,
                    None => break,
                }
            };
            match joined {
                Ok(Ok(())) => {}
                Ok(Err(error)) => {
                    first_error.get_or_insert(error);
                }
                Err(_) => {
                    first_error.get_or_insert_with(|| {
                        operation_error(b"collab_revocation_join", CommitEffect::Unknown)
                    });
                }
            }
            if Instant::now() >= deadline {
                if pending_iter.next().is_some() {
                    first_error.get_or_insert_with(|| deadline_error(b"collab_revocation_settle"));
                }
                continue;
            }
            if let Some((room, close, eviction_gen)) = pending_iter.next() {
                draining.spawn(settle_one_room(
                    Arc::clone(&self.0),
                    room,
                    close,
                    eviction_gen,
                    ctx.budget.clone(),
                    deadline,
                ));
            }
        }
        if let Some(error) = first_error {
            return Err(error);
        }

        // Recover only unsettled rooms affected by this revocation (matching
        // Space close, newly evicted peer, or previously recorded policy eviction
        // for this selector/version). Unrelated rooms that failed idle shutdown
        // are recovered via maintenance / hub shutdown instead of blocking
        // unrelated logouts.
        let unsettled: Vec<(HistoryScope, NoteId)> = self
            .0
            .unsettled_shutdown_rooms
            .lock()
            .expect("shutdown rooms")
            .iter()
            .filter(|((scope, note), meta)| {
                let matches_space_close = close_space.is_some_and(|space| {
                    space == &scope.space_id && meta.opening_space_epoch < authority_version
                });
                let matches_evicted_now =
                    affected.contains(&(scope.space_id.clone(), note.clone()));
                let matches_prior_policy = meta.policy_evictions_overflowed
                    || meta.policy_evicted_scopes.iter().any(|evicted_scope| {
                        evicted_scope.matches_selector_versioned(selector, authority_version)
                    });
                matches_space_close || matches_evicted_now || matches_prior_policy
            })
            .map(|(key, _)| key.clone())
            .collect();
        for (scope, note) in unsettled {
            let slot = self.0.slot(&scope, &note);
            let mut rem = ctx.budget.clone();
            rem.remaining = deadline.saturating_duration_since(Instant::now());
            let held = lock_slot(&slot, &rem).await?;
            let live_replaced = held
                .as_ref()
                .is_some_and(|live| self.0.is_live_replacement(live, &scope));
            if !live_replaced {
                rem.remaining = deadline.saturating_duration_since(Instant::now());
                *settlement_started = true;
                match await_bounded(
                    &rem.cancellation,
                    deadline,
                    b"collab_revocation_recovery",
                    Box::pin(self.0.recover_unhosted(&rem, &scope, &note)),
                )
                .await?
                {
                    Ok(_) => {}
                    Err(error) if crate::room::scope_has_changed(&error) => {}
                    Err(error) => return Err(error),
                }
            }
        }
        if let Some(space) = close_space
            && !stale_space_close
        {
            Box::pin(self.settle_unhosted_before_archive(
                space,
                authority_version,
                ctx.budget.clone(),
                deadline,
                settlement_started,
            ))
            .await?;
        }
        Ok(())
    }

    async fn settle_unhosted_before_archive(
        &self,
        space: &SpaceId,
        authority_version: AuthorityVersion,
        mut budget: CallBudget,
        deadline: Instant,
        settlement_started: &mut bool,
    ) -> Result<(), PortError> {
        let mut scope = {
            budget.remaining = deadline.saturating_duration_since(Instant::now());
            self.0
                .store
                .read_current_history_scope(Some(&budget), space)
                .await?
        };
        loop {
            if budget.cancellation.is_cancelled() {
                return Err(cancelled_error(b"collab_revocation_settle"));
            }
            if Instant::now() >= deadline {
                return Err(deadline_error(b"collab_revocation_settle"));
            }
            let mut scope_rotated = false;
            loop {
                budget.remaining = deadline.saturating_duration_since(Instant::now());
                let owned = match self
                    .0
                    .store
                    .list_owned_active_collab_sessions(Some(&budget), &scope, &self.0.owner, 64)
                    .await
                {
                    Ok(owned) => owned,
                    Err(error) if crate::room::scope_has_changed(&error) => {
                        scope_rotated = true;
                        break;
                    }
                    Err(error) => return Err(error),
                };
                if owned.is_empty() {
                    break;
                }
                let mut progressed = false;
                for note in owned {
                    budget.remaining = deadline.saturating_duration_since(Instant::now());
                    let slot = self.0.slot(&scope, &note);
                    let held = lock_slot(&slot, &budget).await?;
                    if let Some(live) = held
                        .as_ref()
                        .filter(|live| self.0.is_live_replacement(live, &scope))
                    {
                        if live.opening_space_epoch() >= authority_version {
                            // A room opened after Space reactivation proves this
                            // SpaceClosed notification is stale; abort archive
                            // recovery without touching any reactivated rooms.
                            return Ok(());
                        }
                        let room = live.clone();
                        drop(held);
                        *settlement_started = true;
                        match await_bounded(
                            &budget.cancellation,
                            deadline,
                            b"collab_revocation_settle",
                            room.settle_after_revoke(true),
                        )
                        .await?
                        {
                            Ok(true) | Ok(false) => {
                                await_bounded(
                                    &budget.cancellation,
                                    deadline,
                                    b"collab_revocation_stop",
                                    room.stopped().cancelled(),
                                )
                                .await?;
                            }
                            Err(error) if crate::room::is_fatal_room_metadata_error(&error) => {
                                await_bounded(
                                    &budget.cancellation,
                                    deadline,
                                    b"collab_revocation_stop",
                                    room.stopped().cancelled(),
                                )
                                .await?;
                                if crate::room::scope_has_changed(&error) {
                                    self.0.clear_unsettled(room.scope(), room.note());
                                    scope_rotated = true;
                                    break;
                                }
                            }
                            Err(error) => return Err(error),
                        }
                        if room.was_settled() {
                            progressed = true;
                            continue;
                        }
                        budget.remaining = deadline.saturating_duration_since(Instant::now());
                        let reheld = lock_slot(&slot, &budget).await?;
                        if let Some(live) = reheld
                            .as_ref()
                            .filter(|live| self.0.is_live_replacement(live, &scope))
                        {
                            if live.opening_space_epoch() >= authority_version {
                                return Ok(());
                            }
                            progressed = true;
                            continue;
                        }
                        budget.remaining = deadline.saturating_duration_since(Instant::now());
                        match await_bounded(
                            &budget.cancellation,
                            deadline,
                            b"collab_revocation_recovery",
                            Box::pin(self.0.recover_unhosted(&budget, &scope, &note)),
                        )
                        .await?
                        {
                            Ok(_) => {}
                            Err(error) if crate::room::scope_has_changed(&error) => {
                                scope_rotated = true;
                                break;
                            }
                            Err(error) => return Err(error),
                        }
                        progressed = true;
                        continue;
                    }
                    budget.remaining = deadline.saturating_duration_since(Instant::now());
                    *settlement_started = true;
                    match await_bounded(
                        &budget.cancellation,
                        deadline,
                        b"collab_revocation_recovery",
                        Box::pin(self.0.recover_unhosted(&budget, &scope, &note)),
                    )
                    .await?
                    {
                        Ok(_) => {}
                        Err(error) if crate::room::scope_has_changed(&error) => {
                            scope_rotated = true;
                            break;
                        }
                        Err(error) => return Err(error),
                    }
                    progressed = true;
                }
                if scope_rotated || !progressed {
                    break;
                }
            }
            if scope_rotated {
                budget.remaining = deadline.saturating_duration_since(Instant::now());
                scope = self
                    .0
                    .store
                    .read_current_history_scope(Some(&budget), space)
                    .await?;
                continue;
            }
            budget.remaining = deadline.saturating_duration_since(Instant::now());
            let recovery = MaintenanceContext {
                authority: ServiceAuthority::admit(ServicePurpose::CollabRecovery),
                budget: budget.clone(),
            };
            match Box::pin(self.recover_fenced_rooms_inner(&recovery, &scope, settlement_started))
                .await
            {
                Ok(_) => return Ok(()),
                Err(error) if crate::room::scope_has_changed(&error) => {
                    budget.remaining = deadline.saturating_duration_since(Instant::now());
                    scope = self
                        .0
                        .store
                        .read_current_history_scope(Some(&budget), space)
                        .await?;
                    continue;
                }
                Err(error) => return Err(error),
            }
        }
    }
}

struct PendingPeer {
    guard: Arc<PeerGuard>,
    id: u64,
    room: Option<RoomHandle>,
}

impl Drop for PendingPeer {
    fn drop(&mut self) {
        // Preserve the terminal frame and status of a session already closing.
        if !self.guard.stopped().is_cancelled() {
            self.guard.close(SessionClose::POLICY);
        }
        if let Some(room) = &self.room {
            room.peer_changed();
        }
        // PeerGuard automatically unregisters `self.id` from `hub.peers` as
        // soon as its revocation lease is released, avoiding a background
        // watcher task per disconnecting peer.
    }
}

impl HubInner {
    pub fn shutdown_token(&self) -> Cancellation {
        self.shutdown.clone()
    }

    pub fn accept_closed_token(&self) -> Cancellation {
        self.accept_closed.clone()
    }

    /// Marks `id` as having entered a room join attempt so subsequent policy
    /// eviction records settlement against that room. Acquires `PeerGuard::state`
    /// via `guard.hold_admission()` before locking `self.peers` to preserve the
    /// acyclic lock order `PeerGuard::state -> HubInner::peers -> HubInner::active`
    /// and prevent self-deadlock if credential validation triggers `close_locked`.
    fn mark_peer_admitted(&self, id: u64, guard: &PeerGuard) -> bool {
        let Ok(_admission) = guard.hold_admission() else {
            return false;
        };
        if guard.stopped().is_cancelled() {
            return false;
        }
        let mut peers = self.peers.lock().expect("peer registry");
        if let Some(peer) = peers.get_mut(&id) {
            peer.admitted = true;
            true
        } else {
            false
        }
    }

    fn clear_peer_admitted(&self, id: u64) {
        if let Some(peer) = self.peers.lock().expect("peer registry").get_mut(&id) {
            peer.admitted = false;
        }
    }

    /// Lock order across `HubInner` is strictly:
    /// `peers` -> `active` -> `unsettled_shutdown_rooms`.
    pub fn unregister_peer(&self, id: u64, revoked: bool) {
        let mut peers = self.peers.lock().expect("peer registry");
        if let Some(peer) = peers.remove(&id)
            && revoked
            && peer.admitted
        {
            self.record_policy_eviction_for_key(&peer.scope, &peer.note, peer.evicted_scope);
        }
    }

    fn record_policy_eviction_for_key(
        &self,
        scope: &HistoryScope,
        note: &NoteId,
        evicted: EvictedPeerScope,
    ) {
        let key = (scope.space_id.clone(), note.clone());
        let active = self.active.lock().expect("active rooms");
        if let Some(room) = active.get(&key)
            && room.scope() == scope
        {
            room.record_policy_eviction(evicted);
            return;
        }
        // Hold `active` while updating `unsettled_shutdown_rooms` so a racing
        // `room_stopped` transition cannot drop the eviction record.
        let mut unsettled = self
            .unsettled_shutdown_rooms
            .lock()
            .expect("shutdown rooms");
        if let Some(meta) = unsettled.get_mut(&(scope.clone(), note.clone())) {
            meta.record_policy_eviction(evicted);
        }
    }

    pub fn has_live_slot(&self, scope: &HistoryScope, note: &NoteId) -> bool {
        let key = (scope.space_id.clone(), note.clone());
        // Check strong_count without upgrading so `RoomSlot::drop` can never
        // execute while `self.slots` is locked.
        self.slots
            .lock()
            .expect("room registry")
            .get(&key)
            .is_some_and(|slot| slot.strong_count() > 0)
    }

    pub fn space_has_live_rooms(&self, space: &SpaceId) -> bool {
        if self
            .active
            .lock()
            .expect("active rooms")
            .keys()
            .any(|(s, _)| s == space)
        {
            return true;
        }
        // Check strong_count without upgrading so `RoomSlot::drop` can never
        // execute while `self.slots` is locked.
        self.slots
            .lock()
            .expect("room registry")
            .iter()
            .any(|((s, _), slot)| s == space && slot.strong_count() > 0)
    }

    pub fn budget(&self) -> CallBudget {
        let sequence = self.next_id.fetch_add(1, Ordering::Relaxed);
        let id = ((self.entropy as u128) << 64) | sequence as u128;
        CallBudget {
            request: RequestId::from_bytes(id.to_be_bytes()),
            cancellation: Cancellation::default(),
            remaining: OPERATION_TIMEOUT,
        }
    }

    pub fn slot(self: &Arc<Self>, scope: &HistoryScope, note: &NoteId) -> Arc<RoomSlot> {
        let mut slots = self.slots.lock().expect("room registry");
        let key = (scope.space_id.clone(), note.clone());
        if let Some(slot) = slots.get(&key).and_then(Weak::upgrade) {
            return slot;
        }
        let slot = Arc::new(RoomSlot {
            key: key.clone(),
            hub: Arc::downgrade(self),
            state: AsyncMutex::new(None),
            #[cfg(test)]
            lock_entered: tokio::sync::Notify::new(),
        });
        slots.insert(key, Arc::downgrade(&slot));
        slot
    }

    fn try_acquire_space_room(self: &Arc<Self>, space: &SpaceId) -> Option<SpaceRoomPermit> {
        let mut counts = self.space_room_counts.lock().expect("space room counts");
        let count = counts.entry(space.clone()).or_insert(0);
        if *count >= self.config.max_rooms_per_space {
            if *count == 0 {
                counts.remove(space);
            }
            return None;
        }
        *count += 1;
        Some(SpaceRoomPermit {
            hub: Arc::downgrade(self),
            space: space.clone(),
        })
    }

    fn active_rooms(&self) -> Vec<RoomHandle> {
        self.active
            .lock()
            .expect("active rooms")
            .values()
            .cloned()
            .collect()
    }

    fn active_rooms_in_space(&self, space: &SpaceId) -> Vec<RoomHandle> {
        self.active
            .lock()
            .expect("active rooms")
            .iter()
            .filter(|((sid, _), _)| sid == space)
            .map(|(_, room)| room.clone())
            .collect()
    }

    fn active_room(&self, space: &SpaceId, note: &NoteId) -> Option<RoomHandle> {
        self.active
            .lock()
            .expect("active rooms")
            .get(&(space.clone(), note.clone()))
            .cloned()
    }

    pub fn room_stopped(&self, room: &RoomHandle, settled: bool) {
        let key = (room.scope().space_id.clone(), room.note().clone());
        let mut active = self.active.lock().expect("active rooms");
        if active
            .get(&key)
            .is_some_and(|registered| registered.same_lease(room))
        {
            active.remove(&key);
            if !settled {
                let (policy_evicted_scopes, policy_evictions_overflowed) =
                    room.unsettled_policy_evictions();
                let meta = UnsettledRoomMeta {
                    policy_evicted_scopes,
                    policy_evictions_overflowed,
                    opening_space_epoch: room.opening_space_epoch(),
                };
                self.unsettled_shutdown_rooms
                    .lock()
                    .expect("shutdown rooms")
                    .insert((room.scope().clone(), room.note().clone()), meta);
            } else {
                self.unsettled_shutdown_rooms
                    .lock()
                    .expect("shutdown rooms")
                    .remove(&(room.scope().clone(), room.note().clone()));
            }
        }
    }

    pub fn room_started(&self, room: &RoomHandle) {
        let key = (room.scope().space_id.clone(), room.note().clone());
        let mut active = self.active.lock().expect("active rooms");
        active.insert(key, room.clone());
        // `admit()` completes any prior fenced/unhosted recovery before spawning
        // a replacement room, so clear any stale unsettled record atomically.
        self.unsettled_shutdown_rooms
            .lock()
            .expect("shutdown rooms")
            .remove(&(room.scope().clone(), room.note().clone()));
    }

    /// Atomically checks whether `live` is still the registered active room for
    /// `scope` (excluding a dying room already removed from `active` before
    /// `stopped.cancel()`) and clears any stale unsettled marker under the same
    /// `active -> unsettled_shutdown_rooms` lock order used by `room_stopped`.
    fn is_live_replacement(&self, live: &RoomHandle, scope: &HistoryScope) -> bool {
        if live.scope() != scope || live.stopped().is_cancelled() {
            return false;
        }
        let key = (scope.space_id.clone(), live.note().clone());
        let active = self.active.lock().expect("active rooms");
        if active
            .get(&key)
            .is_some_and(|registered| registered.same_lease(live))
        {
            self.unsettled_shutdown_rooms
                .lock()
                .expect("shutdown rooms")
                .remove(&(scope.clone(), live.note().clone()));
            true
        } else {
            false
        }
    }

    fn evict_matching(
        &self,
        selector: &RevocationSelector,
        authority_version: AuthorityVersion,
    ) -> HashSet<RoomKey> {
        let selected: Vec<_> = {
            let peers = self.peers.lock().expect("peer registry");
            peers
                .values()
                .filter(|peer| {
                    peer.evicted_scope
                        .matches_selector_versioned(selector, authority_version)
                })
                .map(|peer| {
                    (
                        (peer.scope.space_id.clone(), peer.note.clone()),
                        peer.scope.clone(),
                        peer.evicted_scope.clone(),
                        peer.guard.upgrade(),
                        peer.admitted,
                    )
                })
                .collect()
        };
        let mut affected = HashSet::new();
        for (key, scope, evicted_scope, guard, was_admitted) in selected {
            // Close the peer guard BEFORE recording policy eviction so no
            // further admission/edit can race past settlement. If an unadmitted
            // pending peer became admitted right before `close`, `unregister_peer`
            // records the policy eviction atomically under `peers -> active`.
            if let Some(guard) = guard {
                guard.close(SessionClose::POLICY);
            }
            if was_admitted {
                self.record_policy_eviction_for_key(&scope, &key.1, evicted_scope);
                affected.insert(key);
            }
        }
        affected
    }

    fn clear_unsettled(&self, scope: &HistoryScope, note: &NoteId) {
        self.unsettled_shutdown_rooms
            .lock()
            .expect("shutdown rooms")
            .remove(&(scope.clone(), note.clone()));
    }

    /// Prunes only pre-snapshotted `candidates` whose Space has since moved to
    /// a confirmed different incarnation in `current_scopes`. Snapshotting
    /// candidates BEFORE the linearizable `read_current_history_scope` call
    /// guarantees a stale scope snapshot can never erase an entry inserted for
    /// a newer incarnation after the read began.
    fn prune_unsettled_for_current_scopes(
        &self,
        candidates: &[(HistoryScope, NoteId)],
        current_scopes: &HashMap<SpaceId, HistoryScope>,
    ) {
        let mut unsettled = self
            .unsettled_shutdown_rooms
            .lock()
            .expect("shutdown rooms");
        for key @ (scope, _) in candidates {
            if current_scopes
                .get(&scope.space_id)
                .is_some_and(|current| current != scope)
            {
                unsettled.remove(key);
            }
        }
    }

    async fn recover_fenced_room(
        &self,
        budget: &CallBudget,
        scope: &HistoryScope,
        note: &NoteId,
    ) -> Result<bool, PortError> {
        #[cfg(test)]
        let before_close = self
            .on_before_recover_close_for_test
            .lock()
            .expect("before recover close hook")
            .clone();
        #[cfg(test)]
        let outcome = if let Some(hook) = before_close {
            crate::room::recover_fenced_with_hook(&self.store, budget, scope, note, Some(&*hook))
                .await
        } else {
            recover_fenced(&self.store, budget, scope, note).await
        };
        #[cfg(not(test))]
        let outcome = recover_fenced(&self.store, budget, scope, note).await;
        match outcome {
            Ok(true) => {
                self.clear_unsettled(scope, note);
                Ok(true)
            }
            // Do not clear `unsettled_shutdown_rooms` on `Ok(false)`: `recover_fenced`
            // also returns `Ok(false)` if the durable row is unhosted `Active` (e.g.
            // after a failed `room.fence()`), which still requires `recover_unhosted`.
            Ok(false) => Ok(false),
            Err(PortError::Domain(DomainError::ResourceNotFound)) => {
                self.clear_unsettled(scope, note);
                Ok(false)
            }
            Err(error) if crate::room::scope_has_changed(&error) => {
                self.clear_unsettled(scope, note);
                Err(error)
            }
            Err(error) => Err(error),
        }
    }

    pub async fn recover(
        &self,
        budget: &CallBudget,
        scope: &HistoryScope,
        note: &NoteId,
    ) -> Result<bool, PortError> {
        if self
            .store
            .room_fences()
            .is_room_fenced(&scope.space_id, note)
        {
            return Box::pin(self.recover_unhosted(budget, scope, note)).await;
        }
        match self.store.room_fences().is_room_active(scope, note).await {
            Ok(false) => Ok(false),
            Ok(true) | Err(PortError::Unavailable(_)) => {
                Box::pin(self.recover_unhosted(budget, scope, note)).await
            }
            Err(error) => Err(error),
        }
    }

    async fn owns_writer_lease_or_clear(
        &self,
        budget: &CallBudget,
        scope: &HistoryScope,
        note: &NoteId,
    ) -> Result<bool, PortError> {
        match self
            .store
            .owns_space_writer_lease(Some(budget), scope)
            .await
        {
            Ok(true) => Ok(true),
            Ok(false) | Err(PortError::Domain(DomainError::ResourceNotFound)) => {
                self.clear_unsettled(scope, note);
                Ok(false)
            }
            Err(error) if crate::room::scope_has_changed(&error) => {
                self.clear_unsettled(scope, note);
                Err(error)
            }
            Err(error) => Err(error),
        }
    }

    async fn recover_unhosted(
        &self,
        budget: &CallBudget,
        scope: &HistoryScope,
        note: &NoteId,
    ) -> Result<bool, PortError> {
        let deadline = Instant::now()
            .checked_add(budget.remaining)
            .ok_or_else(|| DomainError::validation(ValidationReason::InvalidRange))?;
        let step_budget = || -> Result<CallBudget, PortError> {
            if budget.cancellation.is_cancelled() {
                return Err(cancelled_error(b"collab_recover_unhosted"));
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(deadline_error(b"collab_recover_unhosted"));
            }
            let mut next = budget.clone();
            next.remaining = remaining;
            Ok(next)
        };
        if !self
            .owns_writer_lease_or_clear(&step_budget()?, scope, note)
            .await?
        {
            return Ok(false);
        }
        for _ in 0..4 {
            let rem = step_budget()?;
            let snapshot = match self
                .store
                .read_collab_session_after_transition(&rem, scope, note)
                .await
            {
                Ok(Some(snapshot)) => snapshot,
                Ok(None) | Err(PortError::Domain(DomainError::ResourceNotFound)) => {
                    self.clear_unsettled(scope, note);
                    return Ok(false);
                }
                Err(error) if crate::room::scope_has_changed(&error) => {
                    self.clear_unsettled(scope, note);
                    return Err(error);
                }
                Err(error) => return Err(error),
            };
            let record = snapshot.session;
            if record.room_state == CollabRoomState::Active
                && record.owner_id.as_deref() == Some(self.owner.as_ref())
            {
                match Room::fence_record(&self.store, &step_budget()?, scope, &record, &self.owner)
                    .await
                {
                    Ok(()) => {}
                    Err(PortError::Domain(DomainError::ResourceNotFound)) => {
                        self.clear_unsettled(scope, note);
                        return Ok(false);
                    }
                    Err(PortError::Domain(DomainError::ValidationFailed { diagnostic }))
                        if matches!(
                            diagnostic.reason,
                            ValidationReason::InvalidState
                                | ValidationReason::InvalidAuthority
                                | ValidationReason::SourceMismatch
                        ) =>
                    {
                        if !self
                            .owns_writer_lease_or_clear(&step_budget()?, scope, note)
                            .await?
                        {
                            return Ok(false);
                        }
                        continue;
                    }
                    Err(error) if crate::room::scope_has_changed(&error) => {
                        self.clear_unsettled(scope, note);
                        return Err(error);
                    }
                    Err(error) => return Err(error),
                }
            } else if record.room_state != CollabRoomState::Fenced {
                self.clear_unsettled(scope, note);
                return Ok(false);
            }
            if Box::pin(self.recover_fenced_room(&step_budget()?, scope, note)).await? {
                return Ok(true);
            }
            if !self
                .owns_writer_lease_or_clear(&step_budget()?, scope, note)
                .await?
            {
                return Ok(false);
            }
        }
        match self
            .store
            .read_collab_session_after_transition(&step_budget()?, scope, note)
            .await
        {
            Ok(None) | Err(PortError::Domain(DomainError::ResourceNotFound)) => {
                self.clear_unsettled(scope, note);
                Ok(false)
            }
            Ok(Some(snap))
                if snap.session.room_state != CollabRoomState::Fenced
                    && !(snap.session.room_state == CollabRoomState::Active
                        && snap.session.owner_id.as_deref() == Some(self.owner.as_ref())) =>
            {
                self.clear_unsettled(scope, note);
                Ok(false)
            }
            Ok(Some(_)) => {
                if !self
                    .owns_writer_lease_or_clear(&step_budget()?, scope, note)
                    .await?
                {
                    return Ok(false);
                }
                Err(operation_error(
                    b"collab_unhosted_recovery_incomplete",
                    CommitEffect::Unknown,
                ))
            }
            Err(error) if crate::room::scope_has_changed(&error) => {
                self.clear_unsettled(scope, note);
                Err(error)
            }
            Err(error) => Err(error),
        }
    }

    async fn admit(
        self: &Arc<Self>,
        ctx: &SpaceContext,
        note: &NoteId,
        hello: &LineageHello,
        outbound: &PeerOutbound,
        deadline: Instant,
    ) -> Result<Option<(RoomHandle, PeerRole)>, PortError> {
        #[cfg(test)]
        if let Some(error) = self
            .admit_error_for_test
            .lock()
            .expect("admit_error_for_test")
            .take()
        {
            return Err(error);
        }
        if self.accept_closed.is_cancelled() {
            outbound.guard.close(SessionClose::GOING_AWAY);
            return Ok(None);
        }
        let slot = self.slot(ctx.scope(), note);
        let mut held = tokio::select! {
            biased;
            () = self.accept_closed.cancelled() => {
                outbound.guard.close(SessionClose::GOING_AWAY);
                return Ok(None);
            }
            () = outbound.guard.stopped().cancelled() => {
                return Err(DomainError::AccessDenied.into());
            }
            res = lock_slot(&slot, &ctx.budget) => res?,
        };
        let mut budget = ctx.budget.clone();
        budget.cancellation = outbound.guard.stopped().clone();
        let mut open_conflicts = 0usize;
        let mut total_steps = 0usize;
        const MAX_ADMIT_STEPS: usize = 8;
        while open_conflicts < OPEN_ATTEMPTS && total_steps < MAX_ADMIT_STEPS {
            total_steps += 1;
            if self.accept_closed.is_cancelled() {
                outbound.guard.close(SessionClose::GOING_AWAY);
                return Ok(None);
            }
            outbound
                .guard
                .check()
                .map_err(|_| DomainError::AccessDenied)?;
            // Drop any already-stopped local room handle before reading storage
            // so a concurrent clean close is never mistaken for an unhosted row.
            if held
                .as_ref()
                .is_some_and(|room| room.stopped().is_cancelled())
            {
                *held = None;
            }
            budget.remaining = deadline.saturating_duration_since(Instant::now());
            let current = tokio::select! {
                biased;
                () = self.accept_closed.cancelled() => {
                    outbound.guard.close(SessionClose::GOING_AWAY);
                    return Ok(None);
                }
                res = self.store.read_current_history_scope(Some(&budget), &ctx.scope().space_id) => res?,
            };
            ctx.check_current(&current)?;
            if let Some(room) = held.as_ref()
                && room.scope() == &current
                && match hello {
                    LineageHello::Fresh => true,
                    LineageHello::Reconnect {
                        client_history_incarnation,
                        client_lineage_epoch,
                        ..
                    } => {
                        *client_history_incarnation == current.incarnation
                            && *client_lineage_epoch == room.lineage()
                    }
                }
            {
                budget.remaining = deadline.saturating_duration_since(Instant::now());
                let active_res = tokio::select! {
                    biased;
                    () = self.accept_closed.cancelled() => {
                        outbound.guard.close(SessionClose::GOING_AWAY);
                        return Ok(None);
                    }
                    res = self.store.read_active_room_facts(
                        Some(&budget),
                        &current,
                        note,
                        room.epoch(),
                        room.lineage(),
                        &self.owner,
                    ) => res,
                };
                match active_res {
                    Ok(facts) => {
                        let taint = ctx.auth().check_read(&facts.resource)?;
                        let role = if ctx
                            .auth()
                            .authorize_direct_write(&facts.resource, &facts.resource)
                            .is_ok()
                        {
                            PeerRole::Editor
                        } else {
                            PeerRole::Viewer
                        };
                        taint.commit(ctx.auth());
                        return Ok(Some((room.clone(), role)));
                    }
                    // A lease or lineage transition needs the durable admission/recovery path.
                    Err(PortError::Domain(_)) => {}
                    Err(error) => return Err(error),
                }
            }
            // Existing actors and their reconnect handshakes do not need a
            // second permit. A cold open reserves global + per-Space capacity
            // before loading any payloads.
            let (capacity, space_capacity) = if held.is_some() {
                (None, None)
            } else {
                let Ok(permit) = self.room_capacity.clone().try_acquire_owned() else {
                    outbound.guard.close(SessionClose::ROOM_CAPACITY);
                    return Ok(None);
                };
                let Some(space_permit) = self.try_acquire_space_room(&current.space_id) else {
                    outbound.guard.close(SessionClose::ROOM_CAPACITY);
                    return Ok(None);
                };
                (Some(permit), Some(space_permit))
            };
            let base = match hello {
                LineageHello::Reconnect {
                    client_history_incarnation,
                    client_base_rev_id,
                    ..
                } if *client_history_incarnation == current.incarnation => {
                    client_base_rev_id.as_ref()
                }
                _ => None,
            };
            budget.remaining = deadline.saturating_duration_since(Instant::now());
            let read_ctx = SpaceContext::new(ctx.auth().clone(), current, budget.clone())?;
            let admission = tokio::select! {
                biased;
                () = self.accept_closed.cancelled() => {
                    outbound.guard.close(SessionClose::GOING_AWAY);
                    return Ok(None);
                }
                res = self.store.read_note_collab_admission_meta(&read_ctx, note, base) => res?,
            };
            ctx.check_current(&admission.scope)?;
            if admission.doc_class != DocClass::UserDoc {
                return Err(DomainError::validation(ValidationReason::ClassMismatch).into());
            }
            // If the previously-live local room stopped while `admission` was
            // being read, `admission.session` may reflect its pre-close `Active`
            // row. Clear `held` and re-read fresh storage state.
            if held
                .as_ref()
                .is_some_and(|room| room.stopped().is_cancelled())
            {
                *held = None;
                continue;
            }
            let stored = admission.session.as_ref().map(|value| &value.session);
            let role = if admission.can_write {
                PeerRole::Editor
            } else {
                PeerRole::Viewer
            };
            // Always retire stale local actors (including from a previous
            // incarnation) before deciding on reuse or reconnect lineage.
            if let Some(room) = held.as_ref() {
                if room.scope() == &admission.scope
                    && stored.is_some_and(|record| room.matches_durable_lease(record))
                {
                    if let LineageHello::Reconnect {
                        client_history_incarnation,
                        client_lineage_epoch,
                        ..
                    } = *hello
                        && (client_history_incarnation != admission.scope.incarnation
                            || stored
                                .is_none_or(|record| record.lineage_epoch != client_lineage_epoch))
                    {
                        send_lineage_mismatch(outbound, admission, role);
                        return Ok(None);
                    }
                    return Ok(Some((room.clone(), role)));
                }
                room.storage_changed();
                tokio::select! {
                    biased;
                    () = self.accept_closed.cancelled() => {
                        outbound.guard.close(SessionClose::GOING_AWAY);
                        return Ok(None);
                    }
                    () = outbound.guard.stopped().cancelled() => {
                        return Err(DomainError::AccessDenied.into());
                    }
                    stopped = tokio::time::timeout_at(deadline, room.stopped().cancelled()) => {
                        stopped.map_err(|_| deadline_error(b"retire_stale_collab_room"))?;
                    }
                }
                *held = None;
                continue;
            }
            // Recover fenced or unhosted same-process rooms BEFORE checking
            // Reconnect lineage mismatch or loading the carrier blob so clients
            // observe settled head/lineage without wasted CAS/S3 reads.
            budget.remaining = deadline.saturating_duration_since(Instant::now());
            if stored.is_some_and(|record| record.room_state == CollabRoomState::Fenced) {
                if !Box::pin(self.recover_fenced_room(&budget, &admission.scope, note)).await? {
                    budget.remaining = deadline.saturating_duration_since(Instant::now());
                    if !self
                        .store
                        .owns_space_writer_lease(Some(&budget), &admission.scope)
                        .await?
                    {
                        return Err(DomainError::validation(ValidationReason::NotReady).into());
                    }
                    open_conflicts += 1;
                }
                continue;
            }
            if let Some(record) = stored.filter(|record| {
                record.room_state == CollabRoomState::Active
                    && record.owner_id.as_deref() == Some(self.owner.as_ref())
            }) {
                match Room::fence_record(
                    &self.store,
                    &budget,
                    &admission.scope,
                    record,
                    &self.owner,
                )
                .await
                {
                    Ok(()) => {
                        budget.remaining = deadline.saturating_duration_since(Instant::now());
                        if !Box::pin(self.recover_fenced_room(&budget, &admission.scope, note))
                            .await?
                        {
                            budget.remaining = deadline.saturating_duration_since(Instant::now());
                            if !self
                                .store
                                .owns_space_writer_lease(Some(&budget), &admission.scope)
                                .await?
                            {
                                return Err(
                                    DomainError::validation(ValidationReason::NotReady).into()
                                );
                            }
                            open_conflicts += 1;
                        }
                        continue;
                    }
                    Err(PortError::Domain(DomainError::ValidationFailed { diagnostic }))
                        if matches!(
                            diagnostic.reason,
                            ValidationReason::InvalidState
                                | ValidationReason::InvalidAuthority
                                | ValidationReason::SourceMismatch
                        ) =>
                    {
                        if diagnostic.reason == ValidationReason::InvalidAuthority {
                            budget.remaining = deadline.saturating_duration_since(Instant::now());
                            if !self
                                .store
                                .owns_space_writer_lease(Some(&budget), &admission.scope)
                                .await?
                            {
                                return Err(
                                    DomainError::validation(ValidationReason::NotReady).into()
                                );
                            }
                        }
                        open_conflicts += 1;
                        continue;
                    }
                    Err(error) => return Err(error),
                }
            }
            if let LineageHello::Reconnect {
                client_history_incarnation,
                client_lineage_epoch,
                ..
            } = *hello
                && (client_history_incarnation != admission.scope.incarnation
                    || stored.is_none_or(|record| record.lineage_epoch != client_lineage_epoch))
            {
                send_lineage_mismatch(outbound, admission, role);
                return Ok(None);
            }
            if self.accept_closed.is_cancelled() {
                outbound.guard.close(SessionClose::GOING_AWAY);
                return Ok(None);
            }
            outbound
                .guard
                .check()
                .map_err(|_| DomainError::AccessDenied)?;
            budget.remaining = deadline.saturating_duration_since(Instant::now());
            let carrier = tokio::select! {
                biased;
                () = self.accept_closed.cancelled() => {
                    outbound.guard.close(SessionClose::GOING_AWAY);
                    return Ok(None);
                }
                res = self.store.load_collab_carrier(
                    &admission.scope,
                    admission.carrier_digest,
                    Some(&budget),
                ) => res?,
            };
            let prepared = Room::prepare_from_meta(&admission, &carrier)?;
            drop(carrier);
            outbound
                .guard
                .check()
                .map_err(|_| DomainError::AccessDenied)?;
            let open = OpenCollabSession {
                scope: admission.scope.clone(),
                note: note.clone(),
                owner_id: self.owner.to_string(),
                expected_carrier_rev: admission.head_rev_id,
                expected_lease: stored.map(|record| record.lease_epoch),
                expected_lineage: stored.map(|record| record.lineage_epoch),
                initial_yrs_snapshot: stored
                    .is_none_or(|record| record.yrs_snapshot_blob.is_none())
                    .then(|| prepared.twin.live_snapshot()),
                allow_fenced_recovery: false,
            };
            budget.remaining = deadline.saturating_duration_since(Instant::now());
            let mut open_budget = budget.clone();
            open_budget.cancellation = outbound.guard.stopped().clone();
            match self.store.open_collab_session(&open_budget, open).await {
                Ok(record) => {
                    let opening_space_epoch =
                        ctx.auth().space_admission_epoch(&admission.scope.space_id);
                    let handle = Room::spawn(
                        self,
                        slot.clone(),
                        admission.scope,
                        admission.slug,
                        record,
                        prepared,
                        opening_space_epoch,
                        capacity.expect("a cold open reserves room capacity"),
                        space_capacity.expect("a cold open reserves per-Space room capacity"),
                    );
                    *held = Some(handle.clone());
                    return Ok(Some((handle, role)));
                }
                Err(PortError::Domain(DomainError::RevisionConflict { .. })) => {
                    open_conflicts += 1;
                }
                Err(PortError::Domain(DomainError::ValidationFailed { diagnostic }))
                    if matches!(
                        diagnostic.reason,
                        ValidationReason::SourceMismatch | ValidationReason::InvalidAuthority
                    ) =>
                {
                    if diagnostic.reason == ValidationReason::InvalidAuthority {
                        budget.remaining = deadline.saturating_duration_since(Instant::now());
                        if !self
                            .store
                            .owns_space_writer_lease(Some(&budget), &admission.scope)
                            .await?
                        {
                            return Err(DomainError::validation(ValidationReason::NotReady).into());
                        }
                    }
                    open_conflicts += 1;
                }
                Err(error) if unknown(&error) => {
                    // The open may finish after the handshake expires. Resolve
                    // any unpublished lease under the same slot; if recovery
                    // fails, record it so shutdown reconciles it before Ok(()).
                    if let Err(rec_err) =
                        Box::pin(self.recover_unhosted(&self.budget(), &admission.scope, note))
                            .await
                    {
                        if !crate::room::scope_has_changed(&rec_err) {
                            self.unsettled_shutdown_rooms
                                .lock()
                                .expect("shutdown rooms")
                                .insert(
                                    (admission.scope.clone(), note.clone()),
                                    UnsettledRoomMeta::default(),
                                );
                        }
                        return Err(rec_err);
                    }
                    return Err(error);
                }
                Err(error) => return Err(error),
            }
        }
        Err(DomainError::validation(ValidationReason::NotReady).into())
    }
}

fn send_lineage_mismatch(
    outbound: &PeerOutbound,
    admission: NoteCollabAdmissionMeta,
    role: PeerRole,
) {
    let current_lineage_epoch = admission
        .session
        .as_ref()
        .map_or(LineageEpoch::ZERO, |record| record.session.lineage_epoch);
    outbound.finish(
        LineageMismatch {
            current_history_incarnation: admission.scope.incarnation,
            current_rev_id: admission.head_rev_id.clone(),
            current_lineage_epoch,
            verified_base_rev_id: admission.verified_base_rev_id,
        }
        .encode(),
        OutboundAuthority::Admission {
            head: admission.head_rev_id,
            scope: admission.scope,
            role,
        },
        SessionClose {
            code: 4409,
            reason: "lineage_mismatch",
        },
    );
}

pub(crate) async fn lock_slot<'a>(
    slot: &'a RoomSlot,
    budget: &CallBudget,
) -> Result<tokio::sync::MutexGuard<'a, Option<RoomHandle>>, PortError> {
    #[cfg(test)]
    slot.lock_entered.notify_waiters();
    tokio::select! {
        biased;
        () = budget.cancellation.cancelled() => Err(cancelled_error(b"collab_slot")),
        result = timeout(budget.remaining, slot.state.lock()) => result.map_err(|_| deadline_error(b"collab_slot")),
    }
}

async fn serve_peer(
    hub: Weak<HubInner>,
    mut peer: PendingPeer,
    ctx: SpaceContext,
    note: NoteId,
    outbound: PeerOutbound,
    mut ingress: mpsc::Receiver<Vec<u8>>,
    deadline: Instant,
) {
    let guard = &outbound.guard;
    let accept_closed = hub.upgrade().map(|owner| owner.accept_closed_token());
    let Some(accept_closed) = accept_closed else {
        guard.close(SessionClose::GOING_AWAY);
        return;
    };
    let first_frame = tokio::select! {
        biased;
        () = accept_closed.cancelled() => {
            guard.close(SessionClose::GOING_AWAY);
            return;
        }
        () = guard.stopped().cancelled() => return,
        result = tokio::time::timeout_at(deadline, ingress.recv()) => match result {
            Ok(Some(frame)) => frame,
            Ok(None) => {
                guard.close(SessionClose::DISCONNECTED);
                return;
            }
            Err(_) => return,
        },
    };
    let hello = match decode_hello(&first_frame) {
        Ok(hello) => hello,
        Err(error) => {
            guard.close(SessionClose {
                code: error.code(),
                reason: error.reason(),
            });
            return;
        }
    };
    let Some(owner) = hub.upgrade() else {
        guard.close(SessionClose::GOING_AWAY);
        return;
    };
    let room = attach_peer(&owner, &mut peer, ctx, &note, &hello, &outbound, deadline).await;
    drop(owner);
    let Some(room) = room else { return };
    loop {
        let frame = tokio::select! {
            biased;
            () = guard.stopped().cancelled() => break,
            () = room.stopped().cancelled() => break,
            frame = ingress.recv() => match frame {
                Some(frame) => frame,
                None => {
                    guard.close(SessionClose::DISCONNECTED);
                    break;
                }
            },
        };
        if !send_until_closed(&room, RoomCommand::Frame { id: peer.id, frame }, guard).await {
            break;
        }
    }
}

async fn attach_peer(
    owner: &Arc<HubInner>,
    peer: &mut PendingPeer,
    mut ctx: SpaceContext,
    note: &NoteId,
    hello: &LineageHello,
    outbound: &PeerOutbound,
    deadline: Instant,
) -> Option<RoomHandle> {
    let guard = &outbound.guard;
    ctx.budget = owner.budget();
    // An accepted open must reach a known outcome even if the peer loses its
    // lease in flight. Its independent guard blocks Ready and drops the lease.
    for _ in 0..OPEN_ATTEMPTS {
        ctx.budget.remaining = deadline.saturating_duration_since(Instant::now());
        let (room, role) = match owner.admit(&ctx, note, hello, outbound, deadline).await {
            Ok(Some(pair)) => pair,
            Ok(None) => return None,
            Err(error) => {
                let close = crate::session::close_for_auth_error(&error);
                if close == SessionClose::UNAVAILABLE {
                    tracing::warn!(
                        code = error.code(),
                        space_id = %ctx.scope().space_id,
                        note_id = %note,
                        "collaboration peer admission unavailable"
                    );
                }
                guard.close(close);
                return None;
            }
        };
        if !owner.mark_peer_admitted(peer.id, guard) {
            return None;
        }
        peer.room = Some(room.clone());
        let (reply, received) = tokio::sync::oneshot::channel();
        let join = RoomCommand::Join {
            id: peer.id,
            ctx: Box::new(ctx.clone()),
            role,
            outbound: outbound.clone(),
            reply,
            deadline,
        };
        if matches!(
            tokio::time::timeout_at(deadline, send_until_closed(&room, join, guard)).await,
            Ok(true)
        ) {
            match tokio::select! {
                biased;
                () = guard.stopped().cancelled() => return None,
                () = tokio::time::sleep_until(deadline) => {
                    guard.close(SessionClose::UNAVAILABLE);
                    return None;
                }
                result = received => result,
            } {
                Ok(JoinOutcome::Accepted) => return Some(room),
                Ok(JoinOutcome::CapacityExceeded) => {
                    owner.clear_peer_admitted(peer.id);
                    guard.close(SessionClose::ROOM_CAPACITY);
                    return None;
                }
                Ok(JoinOutcome::Denied) => {
                    owner.clear_peer_admitted(peer.id);
                    guard.close(SessionClose::POLICY);
                    return None;
                }
                Ok(JoinOutcome::Unavailable) => {
                    owner.clear_peer_admitted(peer.id);
                    guard.close(SessionClose::UNAVAILABLE);
                    return None;
                }
                Ok(JoinOutcome::RoomClosing) | Err(_) => {
                    owner.clear_peer_admitted(peer.id);
                }
            }
        } else {
            owner.clear_peer_admitted(peer.id);
        }
        // The idle-unload timer may have won against a newly enqueued join.
        // Recheck lineage under a new open before returning any setup frames.
        tokio::select! {
            biased;
            () = guard.stopped().cancelled() => return None,
            () = tokio::time::sleep_until(deadline) => {
                guard.close(SessionClose::UNAVAILABLE);
                return None;
            }
            () = room.stopped().cancelled() => {}
        }
    }
    guard.close(SessionClose::UNAVAILABLE);
    None
}

async fn send_until_closed(room: &RoomHandle, command: RoomCommand, guard: &PeerGuard) -> bool {
    tokio::select! {
        biased;
        () = guard.stopped().cancelled() => false,
        () = room.stopped().cancelled() => false,
        result = room.send(command) => result.is_ok(),
    }
}

async fn watch_storage(
    hub: Weak<HubInner>,
    shutdown: Cancellation,
    mut signals: broadcast::Receiver<SpaceSignal>,
) {
    loop {
        let signal = tokio::select! {
            biased;
            () = shutdown.cancelled() => return,
            result = signals.recv() => result,
        };
        let Some(hub) = hub.upgrade() else { return };
        match &signal {
            Ok(SpaceSignal::Committed {
                scope,
                new_last_seq,
                targets,
            }) => match targets {
                CommittedTargets::Notes(notes) => {
                    if notes.len() == 1 {
                        if let Some(room) = hub.active_room(&scope.space_id, &notes[0]) {
                            room.note_solo_committed(new_last_seq.get());
                        }
                    } else {
                        for note in notes.iter() {
                            if let Some(room) = hub.active_room(&scope.space_id, note) {
                                room.storage_changed();
                            }
                        }
                    }
                }
                CommittedTargets::All => {
                    for room in hub.active_rooms_in_space(&scope.space_id) {
                        room.storage_changed();
                    }
                }
            },
            Ok(
                SpaceSignal::CatalogChanged { scope, .. }
                | SpaceSignal::Purged { scope, .. }
                | SpaceSignal::WriterLeaseChanged { scope },
            ) => {
                for room in hub.active_rooms_in_space(&scope.space_id) {
                    room.storage_changed();
                }
            }
            Ok(SpaceSignal::IncarnationChanged { new_scope, .. }) => {
                let unsettled_candidates: Vec<(HistoryScope, NoteId)> = {
                    let unsettled = hub.unsettled_shutdown_rooms.lock().expect("shutdown rooms");
                    unsettled
                        .keys()
                        .filter(|(scope, _)| {
                            scope.space_id == new_scope.space_id && scope != new_scope
                        })
                        .cloned()
                        .collect()
                };
                if !unsettled_candidates.is_empty() {
                    let budget = hub.budget();
                    if let Ok(current) = hub
                        .store
                        .read_current_history_scope(Some(&budget), &new_scope.space_id)
                        .await
                    {
                        let current_scopes = HashMap::from([(new_scope.space_id.clone(), current)]);
                        hub.prune_unsettled_for_current_scopes(
                            &unsettled_candidates,
                            &current_scopes,
                        );
                    }
                }
                let stale_guards: Vec<_> = {
                    let peers = hub.peers.lock().expect("peer registry");
                    peers
                        .values()
                        .filter(|peer| {
                            let scope = &peer.scope;
                            scope.space_id == new_scope.space_id && scope != new_scope
                        })
                        .filter_map(|peer| peer.guard.upgrade())
                        .collect()
                };
                for guard in stale_guards {
                    guard.close(SessionClose::POLICY);
                }
                for room in hub.active_rooms_in_space(&new_scope.space_id) {
                    room.storage_changed();
                }
            }
            Err(broadcast::error::RecvError::Lagged(_)) => {
                // Re-verify all registered peer history incarnations and prune
                // stale unsettled entries after a broadcast lag.
                let peer_scopes: Vec<(HistoryScope, Arc<PeerGuard>)> = {
                    let peers = hub.peers.lock().expect("peer registry");
                    peers
                        .values()
                        .filter_map(|peer| Some((peer.scope.clone(), peer.guard.upgrade()?)))
                        .collect()
                };
                let unsettled_candidates: Vec<(HistoryScope, NoteId)> = {
                    let unsettled = hub.unsettled_shutdown_rooms.lock().expect("shutdown rooms");
                    unsettled.keys().cloned().collect()
                };
                let mut unique_spaces: HashSet<SpaceId> = peer_scopes
                    .iter()
                    .map(|(scope, _)| scope.space_id.clone())
                    .collect();
                unique_spaces.extend(
                    unsettled_candidates
                        .iter()
                        .map(|(scope, _)| scope.space_id.clone()),
                );
                let mut current_scopes = HashMap::with_capacity(unique_spaces.len());
                let mut scope_errors: HashMap<SpaceId, SessionClose> = HashMap::new();
                for space_id in unique_spaces {
                    let budget = hub.budget();
                    match hub
                        .store
                        .read_current_history_scope(Some(&budget), &space_id)
                        .await
                    {
                        Ok(current) => {
                            current_scopes.insert(space_id, current);
                        }
                        Err(error) => {
                            scope_errors
                                .insert(space_id, crate::session::close_for_auth_error(&error));
                        }
                    }
                }
                hub.prune_unsettled_for_current_scopes(&unsettled_candidates, &current_scopes);
                for (peer_scope, guard) in peer_scopes {
                    match current_scopes.get(&peer_scope.space_id) {
                        Some(current) if current == &peer_scope => {}
                        Some(_) => guard.close(SessionClose::POLICY),
                        None => {
                            let close = scope_errors
                                .get(&peer_scope.space_id)
                                .copied()
                                .unwrap_or(SessionClose::POLICY);
                            guard.close(close);
                        }
                    }
                }
                for room in hub.active_rooms() {
                    room.storage_changed();
                }
            }
            Err(broadcast::error::RecvError::Closed) => return,
        }
    }
}

#[cfg(test)]
fn matches_selector_versioned(
    ctx: &SpaceContext,
    selector: &RevocationSelector,
    authority_version: AuthorityVersion,
) -> bool {
    EvictedPeerScope::from_context(ctx).matches_selector_versioned(selector, authority_version)
}

pub(crate) fn operation_error(operation: &[u8], effect: CommitEffect) -> PortError {
    let digest = ContentDigest::from_bytes(*blake3::hash(operation).as_bytes());
    PortError::Unavailable(
        OperationalFailure::new(digest, effect, RetryAdvice::Never, false)
            .expect("valid non-retryable operational failure"),
    )
}

pub(crate) fn deadline_error(operation: &[u8]) -> PortError {
    shutdown_deadline_error(operation, false)
}

fn shutdown_deadline_error(operation: &[u8], started_close: bool) -> PortError {
    let digest = ContentDigest::from_bytes(*blake3::hash(operation).as_bytes());
    let effect = if started_close {
        CommitEffect::Unknown
    } else {
        CommitEffect::NotCommitted
    };
    PortError::DeadlineExceeded(
        OperationalFailure::new(digest, effect, RetryAdvice::Never, false)
            .expect("valid non-retryable operational failure"),
    )
}

pub(crate) fn cancelled_error(operation: &[u8]) -> PortError {
    shutdown_cancelled_error(operation, false)
}

fn shutdown_cancelled_error(operation: &[u8], started_close: bool) -> PortError {
    let digest = ContentDigest::from_bytes(*blake3::hash(operation).as_bytes());
    let effect = if started_close {
        CommitEffect::Unknown
    } else {
        CommitEffect::NotCommitted
    };
    PortError::Cancelled(
        OperationalFailure::new(digest, effect, RetryAdvice::Never, false)
            .expect("valid non-retryable operational failure"),
    )
}

fn upgrade_effect_unknown(error: PortError) -> PortError {
    let upgrade = |failure: OperationalFailure| {
        if failure.effect() == CommitEffect::NotCommitted {
            OperationalFailure::new(
                failure.diagnostic_ref(),
                CommitEffect::Unknown,
                failure.retry(),
                failure.retry() != RetryAdvice::Never,
            )
            .unwrap_or(failure)
        } else {
            failure
        }
    };
    match error {
        PortError::Cancelled(failure) => PortError::Cancelled(upgrade(failure)),
        PortError::DeadlineExceeded(failure) => PortError::DeadlineExceeded(upgrade(failure)),
        PortError::Unavailable(failure) => PortError::Unavailable(upgrade(failure)),
        PortError::Internal(failure) => PortError::Internal(upgrade(failure)),
        other => other,
    }
}

async fn await_bounded<F, T>(
    cancellation: &notarium_core::ports::Cancellation,
    deadline: Instant,
    operation: &[u8],
    fut: F,
) -> Result<T, PortError>
where
    F: std::future::Future<Output = T>,
{
    if cancellation.is_cancelled() {
        return Err(cancelled_error(operation));
    }
    let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
        return Err(deadline_error(operation));
    };
    if remaining.is_zero() {
        return Err(deadline_error(operation));
    }
    tokio::select! {
        biased;
        () = cancellation.cancelled() => Err(cancelled_error(operation)),
        res = timeout(remaining, fut) => res.map_err(|_| deadline_error(operation)),
    }
}

pub(crate) fn unknown(error: &PortError) -> bool {
    match error {
        PortError::Cancelled(failure)
        | PortError::DeadlineExceeded(failure)
        | PortError::Unavailable(failure)
        | PortError::Internal(failure) => failure.effect() == CommitEffect::Unknown,
        PortError::Domain(_) => false,
    }
}

struct CollabRevocationSubscriber(Weak<HubInner>);

impl RevocationSubscriber for CollabRevocationSubscriber {
    fn on_revocation<'a>(
        &'a self,
        ctx: MaintenanceContext,
        notice: RevocationNotice,
    ) -> PortFuture<'a, ()> {
        Box::pin(async move {
            if let Some(hub) = self.0.upgrade() {
                CollabHub(hub)
                    .revoke(
                        &ctx,
                        &notice.selector,
                        notice.authority_version,
                        notice.reason,
                    )
                    .await?;
            }
            Ok(())
        })
    }

    fn is_alive(&self) -> bool {
        self.0.strong_count() > 0
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use notarium_canonical::{CanonicalConfig, CanonicalRuntime};
    use notarium_core::{
        auth::{AuthenticatedCredential, EngineAuthContext, SpaceGrant, SpaceRole, VerifiedHuman},
        ids::{AuthSessionId, GrantId, HistoryIncarnation, InstallationId, PrincipalId},
    };

    use super::*;
    use crate::session::SessionEvent;

    struct NoopLease;
    impl notarium_core::ports::RevocationLease for NoopLease {
        fn check(&self) -> Result<(), PortError> {
            Ok(())
        }
    }

    fn session_ctx(
        scope: &HistoryScope,
        seed: u8,
        principal: PrincipalId,
        session: AuthSessionId,
    ) -> SpaceContext {
        session_with_role(scope, seed, principal, session, SpaceRole::Editor)
    }

    fn session_with_role(
        scope: &HistoryScope,
        seed: u8,
        principal: PrincipalId,
        session: AuthSessionId,
        role: SpaceRole,
    ) -> SpaceContext {
        let grant = SpaceGrant {
            role,
            read_classes: DocClass::all(),
            write_classes: DocClass::all(),
            project_root: None,
        };
        let verified = VerifiedHuman::attest(
            principal,
            GrantId::from_bytes([seed; 16]),
            BTreeMap::from([(scope.space_id.clone(), grant)]),
            role == SpaceRole::Owner,
        )
        .with_human_management(role == SpaceRole::Owner)
        .with_credential(AuthenticatedCredential::Session(session));
        SpaceContext::new(
            EngineAuthContext::for_human(verified),
            scope.clone(),
            CallBudget {
                request: RequestId::from_bytes([seed; 16]),
                cancellation: Cancellation::default(),
                remaining: Duration::from_secs(5),
            },
        )
        .unwrap()
    }

    struct TestDir(std::path::PathBuf);
    impl TestDir {
        fn new(tag: &str) -> Self {
            let mut rnd = [0u8; 8];
            let _ = getrandom::fill(&mut rnd);
            let path = std::env::temp_dir()
                .join(format!("notarium-{tag}-{:016x}", u64::from_le_bytes(rnd)));
            std::fs::create_dir_all(&path).unwrap();
            Self(path)
        }
    }
    impl Drop for TestDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[tokio::test]
    async fn admit_closes_with_going_away_when_accept_closed_and_transient_slots_do_not_leak_pending_revokes()
     {
        let dir = TestDir::new("hub-admit");
        let (store, runtime) = CanonicalRuntime::open(CanonicalConfig::local_default(
            InstallationId::from_bytes([89; 16]),
            notarium_core::epoch::DataRoot::new(&dir.0),
        ))
        .await
        .unwrap();
        let hub = CollabHub::new(store.clone(), CollabConfig::default()).unwrap();
        let scope = HistoryScope {
            space_id: SpaceId::from_bytes([11; 16]),
            incarnation: HistoryIncarnation::from_bytes([12; 16]),
        };
        let note_a = NoteId::from_bytes([21; 16]);
        let p_a = PrincipalId::from_bytes([31; 16]);
        let s_a = AuthSessionId::from_bytes([41; 16]);
        let ctx_a = session_ctx(&scope, 1, p_a, s_a.clone());

        // 1. Transient RoomSlot without an active room unregisters cleanly on peer cancellation.
        let _transient_slot = hub.0.slot(&scope, &note_a);
        let cancel_a = Cancellation::default();
        let guard_a = PeerGuard::new(CollabSessionAuth::new(
            Box::new(NoopLease),
            cancel_a.clone(),
            None,
        ));
        hub.0.peers.lock().unwrap().insert(
            101,
            PeerRegistration {
                scope: ctx_a.scope().clone(),
                note: note_a.clone(),
                evicted_scope: EvictedPeerScope::from_context(&ctx_a),
                guard: Arc::downgrade(&guard_a),
                admitted: true,
            },
        );
        guard_a.attach_hub_registration(Arc::downgrade(&hub.0), 101);
        cancel_a.cancel();
        guard_a.close(SessionClose::POLICY);
        assert!(!hub.0.peers.lock().unwrap().contains_key(&101));
        let _ = s_a;
        drop(_transient_slot);

        // 2. Direct call into HubInner::admit() after `accept_closed` is
        //    cancelled must close the peer with 1001 GOING_AWAY and return Ok(None).
        hub.0.accept_closed.cancel();
        let guard_b = PeerGuard::new(CollabSessionAuth::new(
            Box::new(NoopLease),
            Cancellation::default(),
            None,
        ));
        let (mut sess_b, outbound_b, _ingress_b) =
            CollabPeerSession::pair(store.clone(), ctx_a.clone(), note_a.clone(), guard_b);
        let admitted = hub
            .0
            .admit(
                &ctx_a,
                &note_a,
                &LineageHello::Fresh,
                &outbound_b,
                Instant::now() + Duration::from_secs(5),
            )
            .await
            .unwrap();
        assert!(admitted.is_none());
        let ev = sess_b.recv().await;
        assert_eq!(ev, Some(SessionEvent::Close(SessionClose::GOING_AWAY)));

        drop(hub);
        runtime.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn live_slot_queries_do_not_deadlock_under_concurrent_slot_drop() {
        let dir = TestDir::new("hub-slots-race");
        let (store, runtime) = CanonicalRuntime::open(CanonicalConfig::local_default(
            InstallationId::from_bytes([90; 16]),
            notarium_core::epoch::DataRoot::new(&dir.0),
        ))
        .await
        .unwrap();
        let hub = CollabHub::new(store, CollabConfig::default()).unwrap();
        let scope = HistoryScope {
            space_id: SpaceId::from_bytes([13; 16]),
            incarnation: HistoryIncarnation::from_bytes([14; 16]),
        };
        let note_a = NoteId::from_bytes([23; 16]);
        let note_b = NoteId::from_bytes([24; 16]);

        assert!(!hub.0.has_live_slot(&scope, &note_a));
        assert!(!hub.0.space_has_live_rooms(&scope.space_id));
        let held = hub.0.slot(&scope, &note_a);
        assert!(hub.0.has_live_slot(&scope, &note_a));
        assert!(hub.0.space_has_live_rooms(&scope.space_id));
        drop(held);
        assert!(!hub.0.has_live_slot(&scope, &note_a));
        assert!(!hub.0.space_has_live_rooms(&scope.space_id));

        // Stress concurrent slot drop against `has_live_slot` and
        // `space_has_live_rooms` on separate OS threads; upgrading `Weak` under
        // `HubInner::slots` would self-deadlock in `RoomSlot::drop`.
        let inner = Arc::clone(&hub.0);
        let done = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let scope_r = scope.clone();
        let note_a_r = note_a.clone();
        let note_b_r = note_b.clone();
        let inner_r = Arc::clone(&inner);
        let done_r = Arc::clone(&done);
        let reader = std::thread::spawn(move || {
            let mut spins = 0u64;
            while !done_r.load(Ordering::Acquire) {
                let _ = inner_r.has_live_slot(&scope_r, &note_a_r);
                let _ = inner_r.has_live_slot(&scope_r, &note_b_r);
                let _ = inner_r.space_has_live_rooms(&scope_r.space_id);
                spins = spins.wrapping_add(1);
            }
            spins
        });
        for i in 0..4_000u32 {
            let note = if i & 1 == 0 { &note_a } else { &note_b };
            let slot = inner.slot(&scope, note);
            std::hint::black_box(&slot);
            drop(slot);
        }
        done.store(true, Ordering::Release);
        let _ = reader.join().expect("reader thread must not panic");

        assert!(!hub.0.has_live_slot(&scope, &note_a));
        assert!(!hub.0.has_live_slot(&scope, &note_b));
        assert!(!hub.0.space_has_live_rooms(&scope.space_id));
        drop(inner);
        drop(hub);
        runtime.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn shutdown_reports_stop_timeout_when_closing_room_does_not_finish_stopping() {
        let dir = TestDir::new("hub-shutdown-stop");
        let (store, runtime) = CanonicalRuntime::open(CanonicalConfig::local_default(
            InstallationId::from_bytes([91; 16]),
            notarium_core::epoch::DataRoot::new(&dir.0),
        ))
        .await
        .unwrap();
        let hub = CollabHub::new(store, CollabConfig::default()).unwrap();
        let scope = HistoryScope {
            space_id: SpaceId::from_bytes([15; 16]),
            incarnation: HistoryIncarnation::from_bytes([16; 16]),
        };
        let note = NoteId::from_bytes([25; 16]);

        // Mailbox is already closed (`room.shutdown()` immediately returns
        // `Ok(false)`), while `room.stopped()` stays pending. `CollabHub::shutdown`
        // must surface `collab_hub_shutdown_stop` rather than returning `Ok(())`.
        let detached = RoomHandle::detached_for_test(scope, note, Arc::clone(&hub.0.owner));
        hub.0.room_started(&detached);

        // Pre-start cancelled shutdown must still report CommitEffect::NotCommitted.
        let pre_cancelled = hub.0.budget();
        pre_cancelled.cancellation.cancel();
        match hub.shutdown(&pre_cancelled).await.unwrap_err() {
            PortError::Cancelled(failure) => {
                assert_eq!(
                    failure.effect(),
                    CommitEffect::NotCommitted,
                    "pre-start cancelled shutdown has not initiated any room close"
                );
            }
            other => panic!("expected Cancelled before room close start, got {other:?}"),
        }

        let mut short_budget = hub.0.budget();
        short_budget.remaining = Duration::from_millis(25);
        let err = hub.shutdown(&short_budget).await.unwrap_err();
        match err {
            PortError::DeadlineExceeded(failure) => {
                assert_eq!(
                    failure.effect(),
                    CommitEffect::Unknown,
                    "timeout after starting room shutdown must report CommitEffect::Unknown"
                );
                assert_eq!(
                    failure.diagnostic_ref(),
                    ContentDigest::from_bytes(
                        *blake3::hash(b"collab_hub_shutdown_stop").as_bytes()
                    ),
                    "expected collab_hub_shutdown_stop diagnostic ref"
                );
            }
            other => panic!("expected DeadlineExceeded(collab_hub_shutdown_stop), got {other:?}"),
        }

        assert!(!hub.0.shutdown.is_cancelled());
        // Once the closing room cancels `stopped`, shutdown completes cleanly.
        detached.stopped().cancel();
        let mut ok_budget = hub.0.budget();
        ok_budget.remaining = Duration::from_millis(200);
        hub.shutdown(&ok_budget).await.unwrap();

        drop(hub);
        runtime.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn shutdown_unsettled_recovery_and_upgrade_effect_unknown_cover_all_variants() {
        let dir = TestDir::new("hub-unsettled-shutdown-recovery");
        let (store, runtime) = CanonicalRuntime::open(CanonicalConfig::local_default(
            InstallationId::from_bytes([93; 16]),
            notarium_core::epoch::DataRoot::new(&dir.0),
        ))
        .await
        .unwrap();
        let hub = CollabHub::new(store, CollabConfig::default()).unwrap();
        let scope = HistoryScope {
            space_id: SpaceId::from_bytes([17; 16]),
            incarnation: HistoryIncarnation::from_bytes([18; 16]),
        };
        let note = NoteId::from_bytes([27; 16]);

        // Direct check that `upgrade_effect_unknown` upgrades Unavailable and Internal.
        for err in [
            PortError::Unavailable(
                OperationalFailure::new(
                    ContentDigest::from_bytes(*blake3::hash(b"test_unavail").as_bytes()),
                    CommitEffect::NotCommitted,
                    RetryAdvice::After(Duration::from_millis(10)),
                    true,
                )
                .unwrap(),
            ),
            PortError::Internal(
                OperationalFailure::new(
                    ContentDigest::from_bytes(*blake3::hash(b"test_internal").as_bytes()),
                    CommitEffect::NotCommitted,
                    RetryAdvice::Never,
                    false,
                )
                .unwrap(),
            ),
        ] {
            let upgraded = upgrade_effect_unknown(err);
            let effect = match upgraded {
                PortError::Unavailable(f) | PortError::Internal(f) => f.effect(),
                other => panic!("unexpected variant after upgrade: {other:?}"),
            };
            assert_eq!(effect, CommitEffect::Unknown);
        }

        // Seed `unsettled_shutdown_rooms` with zero active rooms.
        hub.0.unsettled_shutdown_rooms.lock().unwrap().insert(
            (scope.clone(), note.clone()),
            UnsettledRoomMeta {
                policy_evicted_scopes: HashSet::new(),
                policy_evictions_overflowed: false,
                opening_space_epoch: 0,
            },
        );

        // Pre-start cancelled shutdown (before entering `recover_unhosted`):
        // cancel right after acquiring the unsettled room slot so we reach the
        // `collab_shutdown_recovery` boundary at line 456 rather than exiting
        // in the active-rooms loop, and verify `CommitEffect::NotCommitted`.
        let post_slot_cancelled = hub.0.budget();
        let cancel_trigger = post_slot_cancelled.cancellation.clone();
        *hub.0.on_unsettled_slot_locked_for_test.lock().unwrap() =
            Some(Box::new(move || cancel_trigger.cancel()));
        match hub.shutdown(&post_slot_cancelled).await.unwrap_err() {
            PortError::Cancelled(failure) => {
                assert_eq!(failure.effect(), CommitEffect::NotCommitted);
                assert_eq!(
                    failure.diagnostic_ref(),
                    ContentDigest::from_bytes(
                        *blake3::hash(b"collab_shutdown_recovery").as_bytes()
                    ),
                    "cancellation at unsettled recovery boundary must report collab_shutdown_recovery"
                );
            }
            other => panic!("expected post-slot pre-recovery Cancelled, got {other:?}"),
        }

        // Shut down canonical storage so `recover_unhosted` fails operationally; because
        // recovery started, `CollabHub::shutdown` must report CommitEffect::Unknown.
        runtime.shutdown().await.unwrap();
        let mut budget = hub.0.budget();
        budget.remaining = Duration::from_secs(2);
        let err = hub.shutdown(&budget).await.unwrap_err();
        let effect = match err {
            PortError::Cancelled(f)
            | PortError::DeadlineExceeded(f)
            | PortError::Unavailable(f)
            | PortError::Internal(f) => f.effect(),
            other => {
                panic!("expected operational PortError from unsettled recovery, got {other:?}")
            }
        };
        assert_eq!(
            effect,
            CommitEffect::Unknown,
            "failure after initiating unsettled room recovery must report CommitEffect::Unknown"
        );
    }

    #[tokio::test]
    async fn live_replacement_room_lifecycle_and_unsettled_cleanup_invariants() {
        let dir = TestDir::new("hub-unsettled-invariants");
        let (store, runtime) = CanonicalRuntime::open(CanonicalConfig::local_default(
            InstallationId::from_bytes([92; 16]),
            notarium_core::epoch::DataRoot::new(&dir.0),
        ))
        .await
        .unwrap();
        let hub = CollabHub::new(store.clone(), CollabConfig::default()).unwrap();
        let space_id = SpaceId::from_bytes([35; 16]);
        let scope_v1 = HistoryScope {
            space_id: space_id.clone(),
            incarnation: HistoryIncarnation::from_bytes([36; 16]),
        };
        let scope_v2 = HistoryScope {
            space_id: space_id.clone(),
            incarnation: HistoryIncarnation::from_bytes([37; 16]),
        };
        let note = NoteId::from_bytes([38; 16]);
        let owner = PrincipalId::from_bytes([39; 16]);
        store
            .create_space(notarium_canonical::CreateSpaceSpec {
                space_id: space_id.clone(),
                incarnation: scope_v1.incarnation,
                root_folder_id: notarium_core::ids::FolderId::from_bytes([40; 16]),
                slug: "hub-inv".to_owned(),
                kind: notarium_core::auth::SpaceKind::Shared,
                owner: owner.clone(),
                active_epoch: notarium_core::ids::LeaseEpoch::new(1).unwrap(),
                initial_last_seq: notarium_core::ids::SpaceSeq::ZERO,
                created_at: None,
            })
            .await
            .unwrap();

        // 1. A dying room R1 removed from `active` by `room_stopped(R1, false)`
        //    BEFORE `R1.stopped.cancel()` must NOT count as `is_live_replacement`
        //    and must keep `(scope_v1, note)` in `unsettled_shutdown_rooms`.
        let r1 =
            RoomHandle::detached_for_test(scope_v1.clone(), note.clone(), Arc::clone(&hub.0.owner));
        hub.0.room_started(&r1);
        hub.0.room_stopped(&r1, false);
        assert!(!r1.stopped().is_cancelled());
        assert!(!hub.0.is_live_replacement(&r1, &scope_v1));
        assert!(
            hub.0
                .unsettled_shutdown_rooms
                .lock()
                .unwrap()
                .contains_key(&(scope_v1.clone(), note.clone()))
        );

        // 2. Starting a genuine replacement R2 clears the stale unsettled marker
        //    atomically, and `is_live_replacement(&r2, &scope_v1)` returns true.
        let r2 =
            RoomHandle::detached_for_test(scope_v1.clone(), note.clone(), Arc::clone(&hub.0.owner));
        hub.0.room_started(&r2);
        assert!(
            !hub.0
                .unsettled_shutdown_rooms
                .lock()
                .unwrap()
                .contains_key(&(scope_v1.clone(), note.clone()))
        );
        assert!(hub.0.is_live_replacement(&r2, &scope_v1));

        // 3. After R2 exits unsettled, a stale `room_stopped(&r1, true)` must NOT
        //    erase R2's fresh unsettled entry; and a stale `room_stopped(&r1, false)`
        //    while R2 is active must NOT re-insert over live R2.
        hub.0.room_stopped(&r2, false);
        assert!(
            hub.0
                .unsettled_shutdown_rooms
                .lock()
                .unwrap()
                .contains_key(&(scope_v1.clone(), note.clone()))
        );
        hub.0.room_stopped(&r1, true);
        assert!(
            hub.0
                .unsettled_shutdown_rooms
                .lock()
                .unwrap()
                .contains_key(&(scope_v1.clone(), note.clone())),
            "stale R1 settled exit must not erase R2's unsettled record"
        );
        let r3 =
            RoomHandle::detached_for_test(scope_v1.clone(), note.clone(), Arc::clone(&hub.0.owner));
        hub.0.room_started(&r3);
        hub.0.room_stopped(&r1, false);
        assert!(
            !hub.0
                .unsettled_shutdown_rooms
                .lock()
                .unwrap()
                .contains_key(&(scope_v1.clone(), note.clone())),
            "stale R1 unsettled exit must not pollute live R3"
        );
        hub.0.room_stopped(&r3, false);

        // 4. `recover_fenced_room` returning `Ok(false)` when the durable row
        //    is unhosted `Active` rather than `Fenced` must NOT clear `unsettled_shutdown_rooms`.
        let grant = notarium_core::auth::SpaceGrant {
            role: notarium_core::auth::SpaceRole::Owner,
            read_classes: DocClass::all(),
            write_classes: DocClass::all(),
            project_root: None,
        };
        let verified = notarium_core::auth::VerifiedHuman::attest(
            owner.clone(),
            notarium_core::ids::GrantId::from_bytes([43; 16]),
            std::collections::BTreeMap::from([(space_id.clone(), grant)]),
            true,
        );
        let ctx = SpaceContext::new(
            notarium_core::auth::EngineAuthContext::for_human(verified),
            scope_v1.clone(),
            hub.0.budget(),
        )
        .unwrap();
        let created = notarium_core::ports::NoteWritePort::create_note(
            &store,
            ctx,
            notarium_core::ports::Mutation {
                identity: notarium_core::receipt::CommandIdentity {
                    scope: scope_v1.clone(),
                    actor: owner.clone(),
                    key: notarium_core::ids::CommandKey::from_bytes([44; 16]),
                    hash: ContentDigest::from_bytes([45; 32]),
                },
                preconditions: notarium_core::ports::Preconditions::default(),
                input: notarium_core::ports::CreateNote {
                    folder_page: false,
                    note: note.clone(),
                    parent: None,
                    slug: "unhosted-active".to_owned(),
                    class: DocClass::UserDoc,
                    carrier: "Active.\n".to_owned(),
                },
            },
        )
        .await
        .unwrap()
        .value;
        store
            .open_collab_session(
                &hub.0.budget(),
                notarium_canonical::OpenCollabSession {
                    scope: scope_v1.clone(),
                    note: note.clone(),
                    owner_id: hub.0.owner.to_string(),
                    expected_carrier_rev: created.revision,
                    expected_lease: Some(notarium_core::ids::LeaseEpoch::ZERO),
                    expected_lineage: None,
                    initial_yrs_snapshot: Some(vec![0, 0]),
                    allow_fenced_recovery: false,
                },
            )
            .await
            .unwrap();
        let budget = hub.0.budget();
        let rec = hub
            .0
            .recover_fenced_room(&budget, &scope_v1, &note)
            .await
            .unwrap();
        assert!(!rec);
        assert!(
            hub.0
                .unsettled_shutdown_rooms
                .lock()
                .unwrap()
                .contains_key(&(scope_v1.clone(), note.clone())),
            "recover_fenced_room Ok(false) over unhosted Active must preserve unsettled marker"
        );

        // 5. `prune_unsettled_for_current_scopes` removes only pre-snapshotted
        //    confirmed stale incarnations while preserving current scopes,
        //    spaces whose scope could not be read, and entries inserted for a
        //    newer incarnation AFTER the candidate snapshot.
        let other_space = SpaceId::from_bytes([41; 16]);
        let other_scope = HistoryScope {
            space_id: other_space.clone(),
            incarnation: HistoryIncarnation::from_bytes([42; 16]),
        };
        let scope_v3 = HistoryScope {
            space_id: space_id.clone(),
            incarnation: HistoryIncarnation::from_bytes([46; 16]),
        };
        let note_b = NoteId::from_bytes([47; 16]);
        let note_c = NoteId::from_bytes([48; 16]);
        {
            let mut unsettled = hub.0.unsettled_shutdown_rooms.lock().unwrap();
            unsettled.insert(
                (other_scope.clone(), note.clone()),
                UnsettledRoomMeta::default(),
            );
            unsettled.insert(
                (scope_v2.clone(), note_b.clone()),
                UnsettledRoomMeta::default(),
            );
        }
        let candidates: Vec<_> = hub
            .0
            .unsettled_shutdown_rooms
            .lock()
            .unwrap()
            .keys()
            .cloned()
            .collect();
        // Simulate a concurrent restore to `scope_v3` + unsettled exit AFTER
        // candidates were snapshotted and `current_scopes` read `scope_v2`.
        hub.0.unsettled_shutdown_rooms.lock().unwrap().insert(
            (scope_v3.clone(), note_c.clone()),
            UnsettledRoomMeta::default(),
        );
        let current = HashMap::from([(space_id.clone(), scope_v2.clone())]);
        hub.0
            .prune_unsettled_for_current_scopes(&candidates, &current);
        let remaining = hub.0.unsettled_shutdown_rooms.lock().unwrap().clone();
        assert!(!remaining.contains_key(&(scope_v1, note.clone())));
        assert!(remaining.contains_key(&(scope_v2, note_b)));
        assert!(remaining.contains_key(&(other_scope, note)));
        assert!(remaining.contains_key(&(scope_v3, note_c)));

        drop(hub);
        runtime.shutdown().await.unwrap();
    }

    #[test]
    fn stale_version_revocation_does_not_match_newer_peer_context() {
        let scope = HistoryScope {
            space_id: SpaceId::from_bytes([11; 16]),
            incarnation: HistoryIncarnation::from_bytes([12; 16]),
        };
        let principal = PrincipalId::from_bytes([31; 16]);
        let session = AuthSessionId::from_bytes([41; 16]);
        let grant = SpaceGrant {
            role: SpaceRole::Editor,
            read_classes: DocClass::all(),
            write_classes: DocClass::all(),
            project_root: None,
        };
        let verified = VerifiedHuman::attest(
            principal.clone(),
            GrantId::from_bytes([51; 16]),
            BTreeMap::from([(scope.space_id.clone(), grant)]),
            false,
        )
        .with_credential(AuthenticatedCredential::Session(session.clone()))
        .with_principal_version(2)
        .with_space_versions(BTreeMap::from([(scope.space_id.clone(), (3, 1))]));
        let ctx = SpaceContext::new(
            EngineAuthContext::for_human(verified),
            scope.clone(),
            CallBudget {
                request: RequestId::from_bytes([1; 16]),
                cancellation: Cancellation::default(),
                remaining: Duration::from_secs(5),
            },
        )
        .unwrap();
        let membership = RevocationSelector::Membership {
            space: scope.space_id.clone(),
            principal: principal.clone(),
        };
        assert!(!matches_selector_versioned(&ctx, &membership, 2));
        assert!(!matches_selector_versioned(&ctx, &membership, 3));
        assert!(matches_selector_versioned(&ctx, &membership, 4));
        assert!(!matches_selector_versioned(
            &ctx,
            &RevocationSelector::Principal(principal.clone()),
            2
        ));
        assert!(matches_selector_versioned(
            &ctx,
            &RevocationSelector::Principal(principal),
            3
        ));
        assert!(matches_selector_versioned(
            &ctx,
            &RevocationSelector::Session(session),
            1
        ));
    }

    #[tokio::test]
    async fn policy_eviction_tracking_deduplicates_without_aba_and_records_unsettled_rooms() {
        let dir = TestDir::new("hub-policy-eviction");
        let cfg = CanonicalConfig::local_default(
            InstallationId::from_bytes([0x61; 16]),
            notarium_core::epoch::DataRoot::new(&dir.0),
        );
        let (store, runtime) = CanonicalRuntime::open(cfg).await.unwrap();
        let hub = CollabHub::new(store, CollabConfig::default()).unwrap();
        let sub = CollabRevocationSubscriber(Arc::downgrade(&hub.0));
        assert!(
            sub.is_alive(),
            "CollabRevocationSubscriber must report alive while CollabHub exists"
        );

        let scope = HistoryScope {
            space_id: SpaceId::from_bytes([0x62; 16]),
            incarnation: HistoryIncarnation::from_bytes([0x63; 16]),
        };
        let note = NoteId::from_bytes([0x64; 16]);
        let make_ctx = |p_byte: u8, ver: AuthorityVersion| {
            let principal = PrincipalId::from_bytes([p_byte; 16]);
            let grant = SpaceGrant {
                role: SpaceRole::Editor,
                read_classes: DocClass::all(),
                write_classes: DocClass::all(),
                project_root: None,
            };
            let verified = VerifiedHuman::attest(
                principal,
                GrantId::from_bytes([p_byte; 16]),
                BTreeMap::from([(scope.space_id.clone(), grant)]),
                false,
            )
            .with_principal_version(ver)
            .with_space_versions(BTreeMap::from([(scope.space_id.clone(), (ver, 1))]));
            SpaceContext::new(
                EngineAuthContext::for_human(verified),
                scope.clone(),
                CallBudget {
                    request: RequestId::from_bytes([p_byte; 16]),
                    cancellation: Cancellation::default(),
                    remaining: Duration::from_secs(5),
                },
            )
            .unwrap()
        };

        // 1. Overlapping policy evictions on a RoomHandle: deduplicated, ABA-free,
        //    max-gen overwrite preserved, and bounded at `MAX_TRACKED_POLICY_EVICTIONS`.
        let room =
            RoomHandle::detached_for_test(scope.clone(), note.clone(), Arc::from("test-owner"));
        let ctx_a = make_ctx(0xA1, 1);
        let ctx_b = make_ctx(0xB2, 1);
        let scope_a = EvictedPeerScope::from_context(&ctx_a);
        let scope_b = EvictedPeerScope::from_context(&ctx_b);
        let g1 = room.record_policy_eviction(scope_a.clone());
        let g1_dup = room.record_policy_eviction(scope_a.clone());
        assert!(g1_dup > g1);
        let g2 = room.record_policy_eviction(scope_b.clone());
        assert_eq!(
            room.tracked_policy_eviction_len(),
            2,
            "internal map must deduplicate duplicate scope_a entries"
        );
        let (unsettled_initial, overflow_initial) = room.unsettled_policy_evictions();
        assert_eq!(unsettled_initial.len(), 2);
        assert!(!overflow_initial);
        // Settle only `g1` first: `scope_a` MUST remain unsettled at `g1_dup` (proving max-gen overwrite).
        room.mark_policy_eviction_settled(g1);
        assert_eq!(
            room.policy_eviction_matching(|s| {
                s.matches_selector_versioned(
                    &RevocationSelector::Principal(PrincipalId::from_bytes([0xA1; 16])),
                    2,
                )
            }),
            Some(g1_dup),
            "settling stale g1 must retain scope_a at newer generation g1_dup"
        );
        room.mark_policy_eviction_settled(g1_dup);
        let (after_partial, _) = room.unsettled_policy_evictions();
        assert!(
            !after_partial.contains(&scope_a) && after_partial.contains(&scope_b),
            "settling gen <= g1_dup must retain newer scope_b eviction"
        );
        assert_eq!(
            room.policy_eviction_matching(|s| {
                s.matches_selector_versioned(
                    &RevocationSelector::Principal(PrincipalId::from_bytes([0xB2; 16])),
                    2,
                )
            }),
            Some(g2)
        );
        room.mark_policy_eviction_settled(g2);
        let (empty_scopes, empty_overflow) = room.unsettled_policy_evictions();
        assert!(empty_scopes.is_empty() && !empty_overflow);

        // 1b. Descending-generation ABA check: re-recording `scope_a` at `g3 > g2`
        //     after `scope_b` at `g2` must survive settling `g2`.
        let g_b = room.record_policy_eviction(scope_b.clone());
        let g_a_new = room.record_policy_eviction(scope_a.clone());
        assert!(g_a_new > g_b);
        room.mark_policy_eviction_settled(g_b);
        let (remaining_after_b, _) = room.unsettled_policy_evictions();
        assert!(
            remaining_after_b.contains(&scope_a) && !remaining_after_b.contains(&scope_b),
            "settling older g_b must preserve re-recorded scope_a at g_a_new"
        );
        room.mark_policy_eviction_settled(g_a_new);

        // 1c. `PeerGuard::policy_closed` without `Cancellation::cancel` (e.g.
        //     expired token closed with POLICY) records eviction on an admitted
        //     peer, while an unadmitted `PendingPeer` (`admitted: false`) NEVER
        //     pollutes an active room for the same `(scope, note)`.
        let active_room =
            RoomHandle::detached_for_test(scope.clone(), note.clone(), Arc::from("active-owner"));
        hub.0
            .active
            .lock()
            .unwrap()
            .insert((scope.space_id.clone(), note.clone()), active_room.clone());

        let pending_cancel = Cancellation::default();
        let pending_guard = PeerGuard::new(CollabSessionAuth::new(
            Box::new(NoopLease),
            pending_cancel,
            None,
        ));
        hub.0.peers.lock().unwrap().insert(
            201,
            PeerRegistration {
                scope: scope.clone(),
                note: note.clone(),
                evicted_scope: scope_a.clone(),
                guard: Arc::downgrade(&pending_guard),
                admitted: false,
            },
        );
        pending_guard.attach_hub_registration(Arc::downgrade(&hub.0), 201);
        pending_guard.close(SessionClose::POLICY);
        assert_eq!(
            active_room.tracked_policy_eviction_len(),
            0,
            "unadmitted PendingPeer closing with POLICY must not pollute active room evictions"
        );

        // Unadmitted `PendingPeer` evicted via `evict_matching` (`CollabHub::revoke`)
        // must also leave `affected` empty and avoid polluting active room evictions.
        let pending_revoke_cancel = Cancellation::default();
        let pending_revoke_guard = PeerGuard::new(CollabSessionAuth::new(
            Box::new(NoopLease),
            pending_revoke_cancel,
            None,
        ));
        hub.0.peers.lock().unwrap().insert(
            204,
            PeerRegistration {
                scope: scope.clone(),
                note: note.clone(),
                evicted_scope: scope_a.clone(),
                guard: Arc::downgrade(&pending_revoke_guard),
                admitted: false,
            },
        );
        pending_revoke_guard.attach_hub_registration(Arc::downgrade(&hub.0), 204);
        let affected_pending = hub
            .0
            .evict_matching(&RevocationSelector::Space(scope.space_id.clone()), 2);
        assert!(
            pending_revoke_guard.policy_closed(),
            "evict_matching at authority_version=2 must actually close the matching PendingPeer guard"
        );
        assert!(
            !hub.0.peers.lock().unwrap().contains_key(&204),
            "evict_matching must remove the evicted PendingPeer registration from HubInner::peers"
        );
        assert!(
            affected_pending.is_empty(),
            "evict_matching on unadmitted PendingPeer must not report affected rooms"
        );
        assert_eq!(
            active_room.tracked_policy_eviction_len(),
            0,
            "evict_matching on unadmitted PendingPeer must not pollute active room evictions"
        );

        // `mark_peer_admitted` on an already-expired guard (where `hold_admission()`
        // invokes `close_locked -> unregister_peer`) must return `false` without
        // self-deadlocking on `HubInner::peers` and without recording a policy eviction.
        let stale_admit_guard = PeerGuard::new(CollabSessionAuth::new(
            Box::new(NoopLease),
            Cancellation::default(),
            Some(tokio::time::Instant::now() - Duration::from_secs(1)),
        ));
        hub.0.peers.lock().unwrap().insert(
            205,
            PeerRegistration {
                scope: scope.clone(),
                note: note.clone(),
                evicted_scope: scope_a.clone(),
                guard: Arc::downgrade(&stale_admit_guard),
                admitted: false,
            },
        );
        stale_admit_guard.attach_hub_registration(Arc::downgrade(&hub.0), 205);
        assert!(
            !hub.0.mark_peer_admitted(205, &stale_admit_guard),
            "mark_peer_admitted must reject expired guard without deadlocking"
        );
        assert!(
            !hub.0.peers.lock().unwrap().contains_key(&205),
            "expired guard rejected in mark_peer_admitted must be unregistered cleanly"
        );
        assert_eq!(
            active_room.tracked_policy_eviction_len(),
            0,
            "unadmitted expired peer rejected during mark_peer_admitted must not record policy eviction"
        );

        let expired_cancel = Cancellation::default();
        let expired_guard = PeerGuard::new(CollabSessionAuth::new(
            Box::new(NoopLease),
            expired_cancel.clone(),
            Some(tokio::time::Instant::now() - Duration::from_secs(1)),
        ));
        hub.0.peers.lock().unwrap().insert(
            202,
            PeerRegistration {
                scope: scope.clone(),
                note: note.clone(),
                evicted_scope: scope_a.clone(),
                guard: Arc::downgrade(&expired_guard),
                admitted: true,
            },
        );
        expired_guard.attach_hub_registration(Arc::downgrade(&hub.0), 202);
        assert!(
            !expired_cancel.is_cancelled(),
            "test must exercise policy_closed without Cancellation::cancel"
        );
        expired_guard.close(SessionClose::POLICY);
        assert!(expired_guard.policy_closed());
        assert_eq!(
            active_room.tracked_policy_eviction_len(),
            1,
            "admitted peer closing with POLICY (without Cancellation::cancel) must record eviction"
        );
        hub.0
            .active
            .lock()
            .unwrap()
            .remove(&(scope.space_id.clone(), note.clone()));

        // Overflow bound on RoomHandle: >128 distinct scopes cap storage at 128 and
        // conservatively match any selector until settled.
        let mut last_overflow_gen = 0u64;
        for idx in 0..=(crate::room::MAX_TRACKED_POLICY_EVICTIONS as u64 + 4) {
            let mut p = [0u8; 16];
            p[..8].copy_from_slice(&(idx + 1).to_le_bytes());
            let ver = 1;
            let mut grant = SpaceGrant {
                role: SpaceRole::Editor,
                read_classes: DocClass::all(),
                write_classes: DocClass::all(),
                project_root: None,
            };
            let _ = &mut grant;
            let verified = VerifiedHuman::attest(
                PrincipalId::from_bytes(p),
                GrantId::from_bytes(p),
                BTreeMap::from([(scope.space_id.clone(), grant)]),
                false,
            )
            .with_principal_version(ver)
            .with_space_versions(BTreeMap::from([(scope.space_id.clone(), (ver, 1))]));
            let ctx_i = SpaceContext::new(
                EngineAuthContext::for_human(verified),
                scope.clone(),
                CallBudget {
                    request: RequestId::from_bytes(p),
                    cancellation: Cancellation::default(),
                    remaining: Duration::from_secs(5),
                },
            )
            .unwrap();
            last_overflow_gen = room.record_policy_eviction(EvictedPeerScope::from_context(&ctx_i));
        }
        assert_eq!(
            room.tracked_policy_eviction_len(),
            crate::room::MAX_TRACKED_POLICY_EVICTIONS,
            "RoomHandle eviction tracking must stay capped at MAX_TRACKED_POLICY_EVICTIONS"
        );
        assert_eq!(
            room.policy_eviction_matching(|_| false),
            Some(last_overflow_gen),
            "overflowed RoomHandle must conservatively match any revocation selector"
        );
        let (_, overflowed_flag) = room.unsettled_policy_evictions();
        assert!(overflowed_flag);
        room.mark_policy_eviction_settled(last_overflow_gen);
        assert!(room.policy_eviction_matching(|_| false).is_none());

        // 2. Fallback into `unsettled_shutdown_rooms` even when `active` holds a
        //    replacement room for a DIFFERENT HistoryIncarnation (proving incarnation guard).
        let replacement_scope = HistoryScope {
            space_id: scope.space_id.clone(),
            incarnation: HistoryIncarnation::from_bytes([0xEE; 16]),
        };
        let replacement_room = RoomHandle::detached_for_test(
            replacement_scope,
            note.clone(),
            Arc::from("replacement-owner"),
        );
        hub.0.active.lock().unwrap().insert(
            (scope.space_id.clone(), note.clone()),
            replacement_room.clone(),
        );
        hub.0.unsettled_shutdown_rooms.lock().unwrap().insert(
            (scope.clone(), note.clone()),
            UnsettledRoomMeta {
                policy_evicted_scopes: HashSet::new(),
                policy_evictions_overflowed: false,
                opening_space_epoch: 1,
            },
        );
        hub.0
            .record_policy_eviction_for_key(&scope, &note, scope_a.clone());
        assert_eq!(
            replacement_room.tracked_policy_eviction_len(),
            0,
            "old-incarnation eviction must not pollute active replacement room"
        );
        {
            let map = hub.0.unsettled_shutdown_rooms.lock().unwrap();
            let meta = map.get(&(scope.clone(), note.clone())).unwrap();
            assert!(
                meta.policy_evicted_scopes.contains(&scope_a),
                "eviction on unsettled room must be recorded into unsettled_shutdown_rooms"
            );
            assert!(meta.policy_evicted_scopes.iter().any(|s| {
                s.matches_selector_versioned(
                    &RevocationSelector::Principal(PrincipalId::from_bytes([0xA1; 16])),
                    2,
                )
            }));
            assert!(!meta.policy_evicted_scopes.iter().any(|s| {
                s.matches_selector_versioned(
                    &RevocationSelector::Principal(PrincipalId::from_bytes([0xFF; 16])),
                    2,
                )
            }));
        }
        // Overflow `unsettled_shutdown_rooms` (> MAX_TRACKED_POLICY_EVICTIONS distinct scopes)
        // and verify `CollabHub::revoke` conservatively matches/waits on the overflowed entry.
        for idx in 0..=(crate::room::MAX_TRACKED_POLICY_EVICTIONS as u64 + 4) {
            let mut p = [0u8; 16];
            p[..8].copy_from_slice(&(idx + 500).to_le_bytes());
            let grant = SpaceGrant {
                role: SpaceRole::Editor,
                read_classes: DocClass::all(),
                write_classes: DocClass::all(),
                project_root: None,
            };
            let verified = VerifiedHuman::attest(
                PrincipalId::from_bytes(p),
                GrantId::from_bytes(p),
                BTreeMap::from([(scope.space_id.clone(), grant)]),
                false,
            )
            .with_principal_version(1)
            .with_space_versions(BTreeMap::from([(scope.space_id.clone(), (1, 1))]));
            let ctx_i = SpaceContext::new(
                EngineAuthContext::for_human(verified),
                scope.clone(),
                CallBudget {
                    request: RequestId::from_bytes(p),
                    cancellation: Cancellation::default(),
                    remaining: Duration::from_secs(5),
                },
            )
            .unwrap();
            hub.0.record_policy_eviction_for_key(
                &scope,
                &note,
                EvictedPeerScope::from_context(&ctx_i),
            );
        }
        {
            let map = hub.0.unsettled_shutdown_rooms.lock().unwrap();
            let meta = map.get(&(scope.clone(), note.clone())).unwrap();
            assert_eq!(
                meta.policy_evicted_scopes.len(),
                crate::room::MAX_TRACKED_POLICY_EVICTIONS,
                "unsettled_shutdown_rooms must cap policy_evicted_scopes at MAX_TRACKED_POLICY_EVICTIONS"
            );
            assert!(
                meta.policy_evictions_overflowed,
                "overflowing unsettled_shutdown_rooms must flip policy_evictions_overflowed"
            );
        }
        // Hold the room slot so conservative recovery genuinely waits and times
        // out on the short budget when `policy_evictions_overflowed == true`.
        let overflow_slot = hub.0.slot(&scope, &note);
        let held_overflow_slot = overflow_slot.state.lock().await;
        let short_revoke = hub
            .revoke(
                &MaintenanceContext {
                    authority: ServiceAuthority::admit(ServicePurpose::Revocation),
                    budget: CallBudget {
                        request: RequestId::from_bytes([0xD0; 16]),
                        cancellation: Cancellation::default(),
                        remaining: Duration::from_millis(20),
                    },
                },
                &RevocationSelector::Principal(PrincipalId::from_bytes([0xEE; 16])),
                2,
                RevocationReason::PermissionChanged,
            )
            .await;
        drop(held_overflow_slot);
        assert!(
            matches!(short_revoke, Err(PortError::DeadlineExceeded(_))),
            "CollabHub::revoke must conservatively wait (and time out on short budget) when unsettled_shutdown_rooms has policy_evictions_overflowed == true, got {short_revoke:?}"
        );
        hub.0
            .unsettled_shutdown_rooms
            .lock()
            .unwrap()
            .remove(&(scope.clone(), note.clone()));
        hub.0
            .active
            .lock()
            .unwrap()
            .remove(&(scope.space_id.clone(), note.clone()));

        drop(hub);
        assert!(
            !sub.is_alive(),
            "CollabRevocationSubscriber must report dead once CollabHub is dropped"
        );
        runtime.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn attach_peer_maps_not_ready_to_unavailable_and_policy_errors_to_policy() {
        let dir = TestDir::new("hub-attach-peer-close");
        let (store, runtime) = CanonicalRuntime::open(CanonicalConfig::local_default(
            InstallationId::from_bytes([93; 16]),
            notarium_core::epoch::DataRoot::new(&dir.0),
        ))
        .await
        .unwrap();
        let hub = CollabHub::new(store.clone(), CollabConfig::default()).unwrap();
        let scope = HistoryScope {
            space_id: SpaceId::from_bytes([15; 16]),
            incarnation: HistoryIncarnation::from_bytes([16; 16]),
        };
        let note = NoteId::from_bytes([25; 16]);
        let ctx = session_ctx(
            &scope,
            1,
            PrincipalId::from_bytes([35; 16]),
            AuthSessionId::from_bytes([45; 16]),
        );
        let cases: [(u64, PortError, SessionClose); 3] = [
            (
                1,
                DomainError::validation(ValidationReason::NotReady).into(),
                SessionClose::UNAVAILABLE,
            ),
            (2, DomainError::AccessDenied.into(), SessionClose::POLICY),
            (
                3,
                DomainError::validation(ValidationReason::ClassMismatch).into(),
                SessionClose::POLICY,
            ),
        ];
        for (peer_id, injected, expected_close) in cases {
            *hub.0.admit_error_for_test.lock().unwrap() = Some(injected);
            let guard = PeerGuard::new(CollabSessionAuth::new(
                Box::new(NoopLease),
                Cancellation::default(),
                None,
            ));
            let (mut session, outbound, _ingress) = CollabPeerSession::pair(
                store.clone(),
                ctx.clone(),
                note.clone(),
                Arc::clone(&guard),
            );
            let mut pending = PendingPeer {
                guard,
                id: peer_id,
                room: None,
            };
            let attached = attach_peer(
                &hub.0,
                &mut pending,
                ctx.clone(),
                &note,
                &LineageHello::Fresh,
                &outbound,
                Instant::now() + Duration::from_secs(5),
            )
            .await;
            assert!(attached.is_none());
            assert_eq!(
                session.recv().await,
                Some(SessionEvent::Close(expected_close))
            );
        }
        drop(hub);
        runtime.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn lock_slot_maps_cancellation_to_cancelled_not_access_denied() {
        let slot = RoomSlot {
            key: (
                SpaceId::from_bytes([0xC0; 16]),
                NoteId::from_bytes([0xC0; 16]),
            ),
            hub: Weak::new(),
            state: tokio::sync::Mutex::new(None),
            lock_entered: tokio::sync::Notify::new(),
        };
        let held = slot.state.lock().await;
        let cancellation = Cancellation::default();
        cancellation.cancel();
        let budget = CallBudget {
            request: RequestId::from_bytes([0xC1; 16]),
            cancellation,
            remaining: Duration::from_secs(5),
        };
        match lock_slot(&slot, &budget).await {
            Err(PortError::Cancelled(_)) => {}
            Err(other) => panic!(
                "cancelled lock_slot must return PortError::Cancelled (not AccessDenied), got {other:?}"
            ),
            Ok(_) => panic!("cancelled lock_slot must fail"),
        }
        drop(held);
    }

    #[tokio::test]
    async fn presence_checks_project_membership_before_the_storage_signal() {
        use notarium_canonical::{CreateFolderSpec, CreateSpaceSpec};
        use notarium_core::{
            auth::SpaceKind,
            ids::{CommandKey, FolderId, LeaseEpoch, SpaceSeq},
            ports::{CreateNote, MarkProject, Mutation, NoteWritePort, Preconditions},
            receipt::CommandIdentity,
        };
        use yrs::{
            ClientID,
            sync::{AwarenessUpdate, awareness::AwarenessUpdateEntry},
        };

        let dir = TestDir::new("presence-mark");
        let (store, runtime) = CanonicalRuntime::open(CanonicalConfig::local_default(
            InstallationId::from_bytes([1; 16]),
            notarium_core::epoch::DataRoot::new(&dir.0),
        ))
        .await
        .unwrap();
        let owner = PrincipalId::from_bytes([2; 16]);
        let space = store
            .create_space(CreateSpaceSpec {
                space_id: SpaceId::from_bytes([3; 16]),
                incarnation: HistoryIncarnation::from_bytes([4; 16]),
                root_folder_id: FolderId::from_bytes([5; 16]),
                slug: "presence".into(),
                kind: SpaceKind::Shared,
                owner: owner.clone(),
                active_epoch: LeaseEpoch::new(1).unwrap(),
                initial_last_seq: SpaceSeq::ZERO,
                created_at: None,
            })
            .await
            .unwrap();
        let folder = |id, parent, name: &str, project: bool| CreateFolderSpec {
            scope: space.scope.clone(),
            active_epoch: space.active_epoch,
            folder_id: FolderId::from_bytes([id; 16]),
            parent,
            slug: name.into(),
            display_name: name.into(),
            is_project: project,
            project_slug: project.then(|| name.into()),
            actor: owner.clone(),
            timestamp: None,
        };
        let (team, _, _) = store
            .create_folder(folder(6, None, "team", true))
            .await
            .unwrap();
        let (docs, revision, _) = store
            .create_folder(folder(7, Some(team.folder_id.clone()), "docs", false))
            .await
            .unwrap();
        let ctx = session_with_role(
            &space.scope,
            8,
            owner.clone(),
            AuthSessionId::from_bytes([8; 16]),
            SpaceRole::Owner,
        );
        let identity = |id| CommandIdentity {
            scope: space.scope.clone(),
            actor: owner.clone(),
            key: CommandKey::from_bytes([id; 16]),
            hash: ContentDigest::from_bytes([id; 32]),
        };
        let note = NoteId::from_bytes([9; 16]);
        store
            .create_note(
                ctx.clone(),
                Mutation {
                    identity: identity(10),
                    preconditions: Preconditions::default(),
                    input: CreateNote {
                        note: note.clone(),
                        parent: Some(docs.folder_id.clone()),
                        slug: "guide".into(),
                        class: DocClass::UserDoc,
                        carrier: "Guide.\n".into(),
                        folder_page: false,
                    },
                },
            )
            .await
            .unwrap();
        let hub =
            CollabHub::new_without_storage_watcher(store.clone(), CollabConfig::default()).unwrap();
        hub.register().unwrap();
        let mut peer = hub
            .connect(
                session_ctx(
                    &space.scope,
                    12,
                    PrincipalId::from_bytes([12; 16]),
                    AuthSessionId::from_bytes([12; 16]),
                )
                .restrict_to_project(&team)
                .unwrap(),
                note,
                CollabSessionAuth::new(Box::new(NoopLease), Cancellation::default(), None),
            )
            .await
            .unwrap();
        peer.send(LineageHello::Fresh.encode()).await.unwrap();
        assert!(matches!(peer.recv().await, Some(SessionEvent::Binary(_))));
        let guard = hub
            .0
            .peers
            .lock()
            .unwrap()
            .values()
            .next()
            .unwrap()
            .guard
            .upgrade()
            .unwrap();
        store
            .mark_project(
                ctx.clone(),
                Mutation {
                    identity: identity(11),
                    preconditions: Preconditions {
                        revision: Some(revision),
                        ..Preconditions::default()
                    },
                    input: MarkProject {
                        folder: docs.folder_id,
                        project_slug: "docs".into(),
                        display_name: None,
                    },
                },
            )
            .await
            .unwrap();
        assert!(!guard.stopped().is_cancelled());
        peer.send(crate::wire::encode_awareness(&AwarenessUpdate {
            clients: HashMap::from([(
                ClientID::new(12),
                AwarenessUpdateEntry {
                    clock: 1,
                    json: "{}".into(),
                },
            )]),
        }))
        .await
        .unwrap();
        // Inspect ingress without polling the independently guarded outbound path.
        timeout(ctx.budget.remaining, guard.stopped().cancelled())
            .await
            .unwrap();
        assert!(guard.policy_closed());
        drop(peer);
        hub.shutdown(&ctx.budget).await.unwrap();
        runtime.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn fatal_room_metadata_join_intercept_revoke_shutdown_and_buffered_waiters() {
        use crate::room::{ControlReply, InterceptReply};
        use notarium_core::{
            auth::SpaceKind,
            ids::{BodyIdentity, CommandKey, ContentDigest, FolderId, LeaseEpoch, SpaceSeq},
            patch::{BodyPatchPlan, HeaderMutation},
            ports::{
                BackupParticipantPort, CreateNote, InterceptedMutation, InterceptedPayload,
                Mutation, NoteWritePort, Preconditions,
            },
            receipt::{ChangeCursor, CommandIdentity},
        };
        use yrs::{Text as _, Transact as _};

        let cfg = CollabConfig {
            idle_checkpoint: Duration::from_secs(60),
            periodic_checkpoint: Duration::from_secs(60),
            idle_unload: Duration::from_secs(60),
            ..CollabConfig::default()
        };
        let dir = TestDir::new("fatal-room-no-watcher");
        let (store, runtime) = CanonicalRuntime::open(CanonicalConfig::local_default(
            InstallationId::from_bytes([0xD1; 16]),
            notarium_core::epoch::DataRoot::new(&dir.0),
        ))
        .await
        .unwrap();
        let owner_id = PrincipalId::from_bytes([0xD2; 16]);
        let make_budget = || CallBudget {
            request: RequestId::from_bytes([0xD3; 16]),
            cancellation: Cancellation::default(),
            remaining: Duration::from_secs(5),
        };
        let maint = |purpose| MaintenanceContext {
            authority: ServiceAuthority::admit(purpose),
            budget: make_budget(),
        };

        async fn next_close(session: &mut CollabPeerSession) -> SessionClose {
            tokio::time::timeout(Duration::from_secs(5), async {
                loop {
                    match session.recv().await {
                        Some(SessionEvent::Close(close)) => return close,
                        Some(_) => {}
                        None => panic!("peer stream ended without SessionEvent::Close"),
                    }
                }
            })
            .await
            .expect("peer must receive SessionEvent::Close")
        }

        // Helper to create a fresh Shared Space + 1 active UserDoc note + open a live room
        // on a hub WITHOUT `watch_storage`, ensuring `restore_cursors` never pre-closes peers
        // or invokes `room.storage_changed()` ahead of our deterministic triggers.
        let open_live_room = |hub: &CollabHub, seed: u8| {
            let store = store.clone();
            let hub = hub.clone();
            let owner_id = owner_id.clone();
            async move {
                let scope = HistoryScope {
                    space_id: SpaceId::from_bytes([seed; 16]),
                    incarnation: HistoryIncarnation::from_bytes([seed; 16]),
                };
                store
                    .create_space(notarium_canonical::CreateSpaceSpec {
                        space_id: scope.space_id.clone(),
                        incarnation: scope.incarnation,
                        root_folder_id: FolderId::from_bytes([seed; 16]),
                        slug: format!("fatal-space-{seed}"),
                        kind: SpaceKind::Shared,
                        owner: owner_id.clone(),
                        active_epoch: LeaseEpoch::new(1).unwrap(),
                        initial_last_seq: SpaceSeq::ZERO,
                        created_at: None,
                    })
                    .await
                    .unwrap();
                let ctx = session_ctx(
                    &scope,
                    seed,
                    owner_id,
                    AuthSessionId::from_bytes([seed; 16]),
                );
                let note = NoteId::from_bytes([seed.wrapping_add(1); 16]);
                store
                    .create_note(
                        ctx.clone(),
                        Mutation {
                            identity: CommandIdentity {
                                scope: scope.clone(),
                                actor: ctx.auth().principal().clone(),
                                key: CommandKey::from_bytes([seed.wrapping_add(2); 16]),
                                hash: ContentDigest::from_bytes([seed; 32]),
                            },
                            preconditions: Preconditions::default(),
                            input: CreateNote {
                                note: note.clone(),
                                parent: None,
                                slug: format!("note-{seed}"),
                                class: DocClass::UserDoc,
                                carrier: "Live collab body.\n".into(),
                                folder_page: false,
                            },
                        },
                    )
                    .await
                    .unwrap();
                let guard = PeerGuard::new(CollabSessionAuth::new(
                    Box::new(NoopLease),
                    Cancellation::default(),
                    None,
                ));
                let (session, outbound, _ingress) = CollabPeerSession::pair(
                    store.clone(),
                    ctx.clone(),
                    note.clone(),
                    Arc::clone(&guard),
                );
                hub.0.peers.lock().unwrap().insert(
                    u64::from(seed),
                    PeerRegistration {
                        scope: ctx.scope().clone(),
                        note: note.clone(),
                        evicted_scope: EvictedPeerScope::from_context(&ctx),
                        guard: Arc::downgrade(&guard),
                        admitted: true,
                    },
                );
                guard.attach_hub_registration(Arc::downgrade(&hub.0), u64::from(seed));
                let mut pending = PendingPeer {
                    guard: Arc::clone(&guard),
                    id: u64::from(seed),
                    room: None,
                };
                let room = attach_peer(
                    &hub.0,
                    &mut pending,
                    ctx.clone(),
                    &note,
                    &LineageHello::Fresh,
                    &outbound,
                    Instant::now() + Duration::from_secs(5),
                )
                .await
                .expect("initial peer must attach and open live room");
                (scope, note, ctx, room, session, guard, pending)
            }
        };

        let rotate_incarnation = |scope: &HistoryScope, new_seed: u8| {
            let store = store.clone();
            let scope = scope.clone();
            async move {
                let cut = store.read_space(&scope.space_id).await.unwrap().last_seq;
                store
                    .restore_cursors(
                        maint(ServicePurpose::Restore),
                        vec![ChangeCursor {
                            scope: HistoryScope {
                                space_id: scope.space_id,
                                incarnation: HistoryIncarnation::from_bytes([new_seed; 16]),
                            },
                            after: cut,
                        }],
                    )
                    .await
                    .unwrap();
            }
        };

        // 1. `Room::join` fatal `HistoryIncarnationMismatch` + buffered `Revoked`/`Shutdown`
        //    waiters receiving `ControlReply::RoomClosingNotStarted` (`Ok(false)`, not `Unknown`).
        let hub = CollabHub::new_without_storage_watcher(store.clone(), cfg.clone()).unwrap();
        let (scope_a, note_a, ctx_a, room_a, mut peer_a, guard_a, _pending_a) =
            open_live_room(&hub, 0xE1).await;
        assert!(!guard_a.stopped().is_cancelled());
        rotate_incarnation(&scope_a, 0xF1).await;
        assert_eq!(
            hub.active_room_count(),
            1,
            "without watch_storage, room must remain live until Room::join observes mismatch"
        );
        let guard_b = PeerGuard::new(CollabSessionAuth::new(
            Box::new(NoopLease),
            Cancellation::default(),
            None,
        ));
        let (_peer_b, outbound_b, _ingress_b) = CollabPeerSession::pair(
            store.clone(),
            ctx_a.clone(),
            note_a.clone(),
            Arc::clone(&guard_b),
        );
        let (join_tx, join_rx) = tokio::sync::oneshot::channel();
        let (rev_tx, rev_rx) = tokio::sync::oneshot::channel();
        let (shut_tx, shut_rx) = tokio::sync::oneshot::channel();
        let (permit_shut_tx, permit_shut_rx) = tokio::sync::oneshot::channel();
        // Hold a reserved Tokio `mpsc` permit across `Room::join`'s fatal exit so
        // `drain_on_close` must await the permit via `recv().await` instead of
        // terminating early on `try_recv() == Empty`.
        let held_permit = room_a
            .reserve_for_test()
            .await
            .expect("room_a must grant permit before closing");
        // Enqueue `Join`, `Revoked`, and `Shutdown` synchronously with `try_send`
        // (no `.await` yield between them) so all buffered waiters deterministically
        // reach `drain_on_close`.
        room_a
            .try_send(RoomCommand::Join {
                id: 9001,
                ctx: Box::new(ctx_a.clone()),
                role: PeerRole::Editor,
                outbound: outbound_b,
                reply: join_tx,
                deadline: Instant::now() + Duration::from_secs(5),
            })
            .expect("Join must enqueue synchronously");
        room_a
            .try_send(RoomCommand::Revoked {
                close: true,
                reply: rev_tx,
            })
            .expect("Revoked must enqueue behind Join");
        room_a
            .try_send(RoomCommand::Shutdown {
                budget: make_budget(),
                reply: shut_tx,
            })
            .expect("Shutdown must enqueue behind Join");
        assert_eq!(
            join_rx.await.unwrap(),
            JoinOutcome::RoomClosing,
            "fatal HistoryIncarnationMismatch from Room::join must return JoinOutcome::RoomClosing"
        );
        // Yield so the room reaches `drain_on_close` and pauses waiting on `held_permit`.
        tokio::task::yield_now().await;
        assert!(
            !room_a.stopped().is_cancelled(),
            "drain_on_close must await held mpsc permit before closing room"
        );
        held_permit.send(RoomCommand::Shutdown {
            budget: make_budget(),
            reply: permit_shut_tx,
        });
        for (label, rx) in [
            ("Revoked", rev_rx),
            ("Shutdown", shut_rx),
            ("PermitShutdown", permit_shut_rx),
        ] {
            let reply = rx.await.unwrap_or_else(|_| {
                panic!("buffered {label} must receive ControlReply, not dropped oneshot")
            });
            assert!(
                matches!(reply, ControlReply::RoomClosingNotStarted),
                "buffered {label} behind fatal Room::join must receive RoomClosingNotStarted, got {}",
                match reply {
                    ControlReply::RoomClosingNotStarted => "RoomClosingNotStarted",
                    ControlReply::Settled(_) => "Settled",
                }
            );
        }
        assert_eq!(
            next_close(&mut peer_a).await,
            SessionClose::POLICY,
            "fatal Room::join must exit room and close live peer with 1008 POLICY"
        );
        tokio::time::timeout(Duration::from_secs(5), room_a.stopped().cancelled())
            .await
            .expect("room_a must stop after fatal Room::join");
        assert_eq!(hub.active_room_count(), 0);
        assert!(hub.0.unsettled_shutdown_rooms.lock().unwrap().is_empty());

        // 2. `Room::intercept_command` fatal `HistoryIncarnationMismatch` returns
        //    `RoomClosingNotStarted` and exits the room with `1008 POLICY`.
        let (scope_b, note_b, ctx_b, room_b, mut peer_b, guard_b2, _pending_b) =
            open_live_room(&hub, 0xE2).await;
        assert!(!guard_b2.stopped().is_cancelled());
        rotate_incarnation(&scope_b, 0xF2).await;
        assert_eq!(hub.active_room_count(), 1);
        let (int_tx, int_rx) = tokio::sync::oneshot::channel();
        let plan = notarium_syntax::patch::plan(
            "Live collab body.\n",
            notarium_core::span::ByteSpan::new(0, 18).unwrap(),
            vec![(
                notarium_core::patch::CarrierEditOrigin::Body,
                notarium_core::span::ByteSpan::new(0, 4).unwrap(),
                "Dead".into(),
            )],
        )
        .unwrap();
        room_b
            .send(RoomCommand::Intercept {
                request: Box::new(InterceptedMutation {
                    context: ctx_b.clone(),
                    identity: CommandIdentity {
                        scope: scope_b.clone(),
                        actor: ctx_b.auth().principal().clone(),
                        key: CommandKey::from_bytes([0xE9; 16]),
                        hash: ContentDigest::from_bytes([0xE9; 32]),
                    },
                    preconditions: Preconditions::default(),
                    payload: InterceptedPayload::EditNote {
                        note: note_b,
                        plan,
                        body: BodyPatchPlan {
                            body_identity: BodyIdentity::from_bytes([0xE9; 16]),
                            base_body_hash: ContentDigest::from_bytes([0xE9; 32]),
                            edits: Vec::new(),
                        },
                        header: HeaderMutation::Preserve,
                    },
                }),
                reply: int_tx,
                deadline: Instant::now() + Duration::from_secs(5),
            })
            .await
            .unwrap();
        assert!(
            matches!(
                int_rx.await.unwrap(),
                InterceptReply::RoomClosingNotStarted(_)
            ),
            "fatal Room::intercept_command must return RoomClosingNotStarted"
        );
        assert_eq!(
            next_close(&mut peer_b).await,
            SessionClose::POLICY,
            "fatal Room::intercept_command must close live peer with 1008 POLICY"
        );
        tokio::time::timeout(Duration::from_secs(5), room_b.stopped().cancelled())
            .await
            .expect("room_b must stop after fatal intercept");
        assert_eq!(hub.active_room_count(), 0);
        assert!(hub.0.unsettled_shutdown_rooms.lock().unwrap().is_empty());

        // 3. `RoomCommand::Revoked` (`close = false`) + `CollabHub::revoke` on active
        //    stale-incarnation room: revoking a secondary peer (`Logout`) forces a live
        //    `checkpoint()` that hits `HistoryIncarnationMismatch`; the un-evicted editor
        //    must close with `1008 POLICY` (not `1011 UNAVAILABLE`), and `CollabHub::revoke`
        //    must await `room.stopped()`, clear unsettled state, and return `Ok(())`.
        let (scope_c, note_c, _ctx_c, room_c, mut peer_c, guard_c, _pending_c) =
            open_live_room(&hub, 0xE3).await;
        assert!(!guard_c.stopped().is_cancelled());
        let second_sess = AuthSessionId::from_bytes([0xE5; 16]);
        let second_ctx = session_ctx(
            &scope_c,
            0xE5,
            PrincipalId::from_bytes([0xE5; 16]),
            second_sess.clone(),
        );
        let guard_c2 = PeerGuard::new(CollabSessionAuth::new(
            Box::new(NoopLease),
            Cancellation::default(),
            None,
        ));
        let (mut peer_c2, outbound_c2, _ingress_c2) = CollabPeerSession::pair(
            store.clone(),
            second_ctx.clone(),
            note_c.clone(),
            Arc::clone(&guard_c2),
        );
        hub.0.peers.lock().unwrap().insert(
            0xE5,
            PeerRegistration {
                scope: second_ctx.scope().clone(),
                note: note_c.clone(),
                evicted_scope: EvictedPeerScope::from_context(&second_ctx),
                guard: Arc::downgrade(&guard_c2),
                admitted: true,
            },
        );
        guard_c2.attach_hub_registration(Arc::downgrade(&hub.0), 0xE5);
        let mut pending_c2 = PendingPeer {
            guard: Arc::clone(&guard_c2),
            id: 0xE5,
            room: None,
        };
        let _ = attach_peer(
            &hub.0,
            &mut pending_c2,
            second_ctx,
            &note_c,
            &LineageHello::Fresh,
            &outbound_c2,
            Instant::now() + Duration::from_secs(5),
        )
        .await
        .expect("second peer must attach to room_c");
        // Make `room_c` dirty via a live CRDT update so `RoomCommand::Revoked(close=false)`
        // triggers a real `checkpoint()` -> `settle(false)` against canonical storage.
        let doc = yrs::Doc::new();
        let text = doc.get_or_insert_text("body");
        let update = {
            let mut txn = doc.transact_mut();
            text.insert(&mut txn, 0, "Dirty ");
            txn.encode_update_v1()
        };
        let mut crdt_frame = Vec::new();
        crate::wire::encode_update_into(&mut crdt_frame, &update);
        room_c
            .send(RoomCommand::Frame {
                id: 0xE5,
                frame: crdt_frame,
            })
            .await
            .unwrap();
        // Wait for the server broadcast+ACK compound frame confirming `room_c`
        // persisted the dirty update to WAL and called `mark_dirty()`.
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                match peer_c2.recv().await {
                    Some(SessionEvent::Binary(frame))
                        if frame.first() == Some(&crate::wire::SERVER_ACK_WATERMARK)
                            || (frame.starts_with(&[
                                yrs::sync::protocol::MSG_SYNC,
                                yrs::sync::protocol::MSG_SYNC_UPDATE,
                            ]) && frame.contains(&crate::wire::SERVER_ACK_WATERMARK)) =>
                    {
                        break;
                    }
                    Some(SessionEvent::Binary(frame))
                        if frame.first() == Some(&crate::wire::POLICY_REJECTED) =>
                    {
                        panic!("dirty CRDT update was policy-rejected: {frame:?}");
                    }
                    Some(SessionEvent::Binary(_)) => {}
                    other => panic!("unexpected peer_c2 event while awaiting ACK: {other:?}"),
                }
            }
        })
        .await
        .expect("room_c must ACK dirty CRDT update before incarnation rotation");
        rotate_incarnation(&scope_c, 0xF3).await;
        assert_eq!(hub.active_room_count(), 1);
        hub.revoke(
            &maint(ServicePurpose::Revocation),
            &RevocationSelector::Session(second_sess),
            2,
            RevocationReason::Logout,
        )
        .await
        .expect("CollabHub::revoke must converge cleanly to Ok(()) on HistoryIncarnationMismatch");
        assert_eq!(
            next_close(&mut peer_c2).await,
            SessionClose::POLICY,
            "revoked peer_c2 must close with 1008 POLICY"
        );
        assert_eq!(
            next_close(&mut peer_c).await,
            SessionClose::POLICY,
            "fatal Revoked checkpoint on stale incarnation must close surviving editor with 1008 POLICY (not 1011 UNAVAILABLE)"
        );
        assert!(room_c.stopped().is_cancelled());
        assert_eq!(hub.active_room_count(), 0);
        assert!(hub.0.unsettled_shutdown_rooms.lock().unwrap().is_empty());

        // 4. `CollabHub::settle_unhosted_before_archive` on mid-drain incarnation
        //    rotation: hold `slot.state` so `list_owned_active_collab_sessions` reads
        //    `inc_1` and returns `[note_e]`, rotate to `inc_2` before releasing the slot,
        //    and verify `settle_unhosted_before_archive` refreshes `scope` and converges `Ok(())`.
        let (scope_e, note_e, _ctx_e, room_e, mut peer_e, guard_e, _pending_e) =
            open_live_room(&hub, 0xE6).await;
        assert!(!guard_e.stopped().is_cancelled());
        let slot_e = hub.0.slot(&scope_e, &note_e);
        let held_e = slot_e.state.lock().await;
        let lock_entered = slot_e.lock_entered.notified();
        tokio::pin!(lock_entered);
        lock_entered.as_mut().enable();
        let settle_hub = hub.clone();
        let settle_space = scope_e.space_id.clone();
        let settle_task = tokio::spawn(async move {
            settle_hub
                .settle_unhosted_before_archive(
                    &settle_space,
                    2,
                    make_budget(),
                    Instant::now() + Duration::from_secs(5),
                    &mut false,
                )
                .await
        });
        // Wait deterministically until `settle_unhosted_before_archive` has read `inc_1`
        // from `list_owned_active_collab_sessions` and reached `lock_slot(&slot_e)`.
        tokio::time::timeout(Duration::from_secs(5), lock_entered)
            .await
            .expect("settle_unhosted_before_archive must reach lock_slot(&slot_e)");
        rotate_incarnation(&scope_e, 0xF6).await;
        drop(held_e);
        settle_task
            .await
            .unwrap()
            .expect("settle_unhosted_before_archive must converge cleanly on mid-drain incarnation rotation");
        assert_eq!(
            next_close(&mut peer_e).await,
            SessionClose::POLICY,
            "mid-drain rotation during settle_unhosted_before_archive must close live peer with 1008 POLICY"
        );
        assert!(room_e.stopped().is_cancelled());
        assert_eq!(hub.active_room_count(), 0);
        assert!(hub.0.unsettled_shutdown_rooms.lock().unwrap().is_empty());

        // A reserved permit keeps drain_on_close pending after the actor has
        // accepted the revocation. Dropping the subscriber cannot undo it.
        for (seed, cancel) in [(0xE7, true), (0xE8, false)] {
            let (scope, note, _ctx, room, _peer, _guard, _pending) =
                open_live_room(&hub, seed).await;
            let permit = room.reserve_for_test().await.unwrap();
            let selector = RevocationSelector::Space(scope.space_id.clone());
            let mut ctx = maint(ServicePurpose::Revocation);
            let epoch = room.opening_space_epoch() + 1;
            let stopped = maint(ServicePurpose::Revocation);
            stopped.budget.cancellation.cancel();
            assert!(matches!(
                hub.revoke(&stopped, &selector, epoch, RevocationReason::SpaceClosed).await,
                Err(PortError::Cancelled(failure)) if failure.effect() == CommitEffect::NotCommitted
            ));
            if !cancel {
                ctx.budget.remaining = Duration::from_millis(250);
            }
            let revoke = hub.revoke(&ctx, &selector, epoch, RevocationReason::SpaceClosed);
            tokio::pin!(revoke);
            let closing = async {
                while room.reserve_for_test().await.is_ok() {
                    tokio::task::yield_now().await;
                }
            };
            tokio::select! {
                result = &mut revoke => panic!("expected an enqueued revocation, got {result:?}"),
                () = closing => {}
            }
            if cancel {
                ctx.budget.cancellation.cancel();
            }
            let failure = match revoke.await.unwrap_err() {
                PortError::Cancelled(failure) if cancel => failure,
                PortError::DeadlineExceeded(failure) if !cancel => failure,
                other => panic!("unexpected interrupted revocation: {other:?}"),
            };
            assert_eq!(failure.effect(), CommitEffect::Unknown);
            assert!(!room.stopped().is_cancelled());
            drop(permit);
            timeout(Duration::from_secs(5), room.stopped().cancelled())
                .await
                .expect("the actor must finish closing after the subscriber leaves");
            let stored = store
                .read_collab_session(None, &scope, &note)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(stored.session.room_state, CollabRoomState::Closed);
        }

        // 5. `CollabHub::shutdown` on active stale-incarnation room: must await
        //    `room.stopped()`, clear unsettled state, cancel `hub.0.shutdown`, and return `Ok(())`.
        let (scope_d, _note_d, _ctx_d, room_d, mut peer_d, guard_d, _pending_d) =
            open_live_room(&hub, 0xE4).await;
        assert!(!guard_d.stopped().is_cancelled());
        rotate_incarnation(&scope_d, 0xF4).await;
        assert_eq!(hub.active_room_count(), 1);
        hub.shutdown(&make_budget()).await.expect(
            "CollabHub::shutdown must converge cleanly to Ok(()) on active stale-incarnation room",
        );
        let close_d = next_close(&mut peer_d).await;
        assert!(
            matches!(close_d, SessionClose::GOING_AWAY | SessionClose::POLICY),
            "shutdown on stale room must close peer cleanly, got {close_d:?}"
        );
        assert!(room_d.stopped().is_cancelled());
        assert_eq!(hub.active_room_count(), 0);
        assert!(hub.0.unsettled_shutdown_rooms.lock().unwrap().is_empty());
        assert!(hub.0.shutdown.is_cancelled());

        drop(hub);
        runtime.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn fenced_room_recovery_reports_partial_commit_on_cancellation() {
        use std::sync::atomic::AtomicUsize;

        use notarium_canonical::CreateSpaceSpec;
        use notarium_core::{
            auth::SpaceKind,
            ids::{CommandKey, FolderId, LeaseEpoch, SpaceSeq},
            ports::{CreateNote, Mutation, NoteWritePort, Preconditions},
            receipt::CommandIdentity,
        };

        let dir = TestDir::new("partial-room-recovery");
        let (store, runtime) = CanonicalRuntime::open(CanonicalConfig::local_default(
            InstallationId::from_bytes([1; 16]),
            notarium_core::epoch::DataRoot::new(&dir.0),
        ))
        .await
        .unwrap();
        let hub = CollabHub::new(store.clone(), CollabConfig::default()).unwrap();
        let scope = HistoryScope {
            space_id: SpaceId::from_bytes([2; 16]),
            incarnation: HistoryIncarnation::from_bytes([3; 16]),
        };
        let owner = PrincipalId::from_bytes([4; 16]);
        store
            .create_space(CreateSpaceSpec {
                space_id: scope.space_id.clone(),
                incarnation: scope.incarnation,
                root_folder_id: FolderId::from_bytes([5; 16]),
                slug: "partial-recovery".into(),
                kind: SpaceKind::Shared,
                owner: owner.clone(),
                active_epoch: LeaseEpoch::new(1).unwrap(),
                initial_last_seq: SpaceSeq::ZERO,
                created_at: None,
            })
            .await
            .unwrap();
        let session = AuthSessionId::from_bytes([7; 16]);
        let ctx = session_ctx(&scope, 6, owner.clone(), session);
        for seed in [8, 9] {
            let note = NoteId::from_bytes([seed; 16]);
            let created = store
                .create_note(
                    ctx.clone(),
                    Mutation {
                        identity: CommandIdentity {
                            scope: scope.clone(),
                            actor: owner.clone(),
                            key: CommandKey::from_bytes([seed; 16]),
                            hash: ContentDigest::from_bytes([seed; 32]),
                        },
                        preconditions: Preconditions::default(),
                        input: CreateNote {
                            note: note.clone(),
                            parent: None,
                            slug: format!("note-{seed}"),
                            class: DocClass::UserDoc,
                            carrier: "Base body.\n".into(),
                            folder_page: false,
                        },
                    },
                )
                .await
                .unwrap();
            let opened = store
                .open_collab_session(
                    &hub.0.budget(),
                    OpenCollabSession {
                        scope: scope.clone(),
                        note,
                        owner_id: hub.0.owner.to_string(),
                        expected_carrier_rev: created.value.revision,
                        expected_lease: None,
                        expected_lineage: None,
                        initial_yrs_snapshot: None,
                        allow_fenced_recovery: false,
                    },
                )
                .await
                .unwrap();
            Room::fence_record(&store, &hub.0.budget(), &scope, &opened, &hub.0.owner)
                .await
                .unwrap();
        }
        let recovery = || MaintenanceContext {
            authority: ServiceAuthority::admit(ServicePurpose::CollabRecovery),
            budget: hub.0.budget(),
        };
        let notes = store
            .list_fenced_collab_sessions(None, &scope, 64)
            .await
            .unwrap();
        assert_eq!(notes.len(), 2);

        // Cancel immediately before the first close, then before the second.
        // The latter call has already committed the first room's transition.
        for (index, effect) in [(0, CommitEffect::NotCommitted), (1, CommitEffect::Unknown)] {
            let call = recovery();
            let cancel = call.budget.cancellation.clone();
            let attempts = AtomicUsize::new(0);
            *hub.0.on_before_recover_close_for_test.lock().unwrap() = Some(Arc::new(move || {
                if attempts.fetch_add(1, Ordering::Relaxed) == index {
                    cancel.cancel();
                }
                Box::pin(async {})
            }));
            assert!(matches!(
                hub.recover_fenced_rooms(&call, &scope).await,
                Err(PortError::Cancelled(failure)) if failure.effect() == effect
            ));
            let pending = store
                .list_fenced_collab_sessions(None, &scope, 64)
                .await
                .unwrap();
            assert_eq!(pending.as_slice(), &notes[index..]);
        }
        *hub.0.on_before_recover_close_for_test.lock().unwrap() = None;
        let first = store
            .read_collab_session(None, &scope, &notes[0])
            .await
            .unwrap()
            .unwrap();
        assert_eq!(first.session.room_state, CollabRoomState::Closed);
        let resumed = hub.recover_fenced_rooms(&recovery(), &scope).await.unwrap();
        assert_eq!(resumed, 1);
        hub.shutdown(&hub.0.budget()).await.unwrap();
        runtime.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn shutdown_reconciles_live_stale_actor_and_recover_races_converge_deterministically() {
        use std::sync::atomic::AtomicUsize;

        use notarium_canonical::{CanonicalConfig, CanonicalRuntime, CreateSpaceSpec};
        use notarium_core::{
            auth::SpaceKind,
            epoch::DataRoot,
            ids::{
                AuthSessionId, CommandKey, FolderId, HistoryIncarnation, InstallationId,
                LeaseEpoch, PrincipalId, SpaceSeq,
            },
            ports::{
                ControlCatalogPort, CreateNote, GetNote, Mutation, NoteWritePort, Preconditions,
            },
            receipt::{CausalBasis, CommandIdentity, ReceiptSet},
        };
        use tokio::sync::Notify;
        use yrs::{Text as _, Transact as _};

        let dir = TestDir::new("det-shutdown-recover");
        let config = CanonicalConfig::local_default(
            InstallationId::from_bytes([0xE9; 16]),
            DataRoot::new(&dir.0),
        );
        let (store, runtime) = CanonicalRuntime::open(config).await.unwrap();
        let owner_id = PrincipalId::from_bytes([0xE8; 16]);
        let cfg = CollabConfig {
            idle_checkpoint: Duration::from_secs(120),
            periodic_checkpoint: Duration::from_secs(120),
            idle_unload: Duration::from_secs(120),
            ..CollabConfig::default()
        };
        let make_budget = || CallBudget {
            request: RequestId::from_bytes([0xE7; 16]),
            cancellation: Cancellation::default(),
            remaining: Duration::from_secs(5),
        };
        let maint = |purpose| MaintenanceContext {
            authority: ServiceAuthority::admit(purpose),
            budget: make_budget(),
        };
        let read_body = |ctx: SpaceContext, note: NoteId| {
            let store = store.clone();
            async move {
                let auth = ctx.auth().clone();
                store
                    .get_note(
                        ctx,
                        GetNote {
                            note,
                            revision: None,
                            causal: CausalBasis::Exact(ReceiptSet::default()),
                        },
                    )
                    .await
                    .unwrap()
                    .document
                    .explicit_read(&auth)
                    .unwrap()
                    .to_owned()
            }
        };

        let open_live_room_no_watcher = |hub: &CollabHub, seed: u8| {
            let store = store.clone();
            let hub = hub.clone();
            let owner_id = owner_id.clone();
            async move {
                let scope = HistoryScope {
                    space_id: SpaceId::from_bytes([seed; 16]),
                    incarnation: HistoryIncarnation::from_bytes([seed; 16]),
                };
                store
                    .create_space(CreateSpaceSpec {
                        space_id: scope.space_id.clone(),
                        incarnation: scope.incarnation,
                        root_folder_id: FolderId::from_bytes([seed; 16]),
                        slug: format!("det-space-{seed}"),
                        kind: SpaceKind::Shared,
                        owner: owner_id.clone(),
                        active_epoch: LeaseEpoch::new(1).unwrap(),
                        initial_last_seq: SpaceSeq::ZERO,
                        created_at: None,
                    })
                    .await
                    .unwrap();
                let ctx = session_ctx(
                    &scope,
                    seed,
                    owner_id,
                    AuthSessionId::from_bytes([seed; 16]),
                );
                let note = NoteId::from_bytes([seed.wrapping_add(1); 16]);
                store
                    .create_note(
                        ctx.clone(),
                        Mutation {
                            identity: CommandIdentity {
                                scope: scope.clone(),
                                actor: ctx.auth().principal().clone(),
                                key: CommandKey::from_bytes([seed.wrapping_add(2); 16]),
                                hash: ContentDigest::from_bytes([seed; 32]),
                            },
                            preconditions: Preconditions::default(),
                            input: CreateNote {
                                note: note.clone(),
                                parent: None,
                                slug: format!("note-{seed}"),
                                class: DocClass::UserDoc,
                                carrier: "Base body.\n".into(),
                                folder_page: false,
                            },
                        },
                    )
                    .await
                    .unwrap();
                let guard = PeerGuard::new(CollabSessionAuth::new(
                    Box::new(NoopLease),
                    Cancellation::default(),
                    None,
                ));
                let (mut session, outbound, _ingress) = CollabPeerSession::pair(
                    store.clone(),
                    ctx.clone(),
                    note.clone(),
                    Arc::clone(&guard),
                );
                hub.0.peers.lock().unwrap().insert(
                    u64::from(seed),
                    PeerRegistration {
                        scope: ctx.scope().clone(),
                        note: note.clone(),
                        evicted_scope: EvictedPeerScope::from_context(&ctx),
                        guard: Arc::downgrade(&guard),
                        admitted: true,
                    },
                );
                guard.attach_hub_registration(Arc::downgrade(&hub.0), u64::from(seed));
                let mut pending = PendingPeer {
                    guard: Arc::clone(&guard),
                    id: u64::from(seed),
                    room: None,
                };
                let room = attach_peer(
                    &hub.0,
                    &mut pending,
                    ctx.clone(),
                    &note,
                    &LineageHello::Fresh,
                    &outbound,
                    Instant::now() + Duration::from_secs(5),
                )
                .await
                .expect("initial peer must open live room");
                // Append a confirmed dirty CRDT update so the room has WAL edits.
                let doc = yrs::Doc::new();
                let text = doc.get_or_insert_text("body");
                let update = {
                    let mut txn = doc.transact_mut();
                    text.insert(&mut txn, 0, "Dirty ");
                    txn.encode_update_v1()
                };
                let mut frame = Vec::new();
                crate::wire::encode_update_into(&mut frame, &update);
                room.send(RoomCommand::Frame {
                    id: u64::from(seed),
                    frame,
                })
                .await
                .unwrap();
                tokio::time::timeout(Duration::from_secs(5), async {
                    loop {
                        match session.recv().await {
                            Some(SessionEvent::Binary(buf))
                                if buf.first() == Some(&crate::wire::SERVER_ACK_WATERMARK)
                                    || (buf.starts_with(&[
                                        yrs::sync::protocol::MSG_SYNC,
                                        yrs::sync::protocol::MSG_SYNC_UPDATE,
                                    ]) && buf.contains(&crate::wire::SERVER_ACK_WATERMARK)) =>
                            {
                                break;
                            }
                            Some(SessionEvent::Binary(_)) => {}
                            other => panic!("unexpected event waiting for ACK: {other:?}"),
                        }
                    }
                })
                .await
                .expect("room must ACK dirty CRDT update");
                (scope, note, ctx, room, session, guard, pending)
            }
        };

        // 1. Deterministic coverage of `spawn_room_shutdown` reconciling
        //    `is_fatal_room_metadata_error` (`InvalidState`) on a LIVE stale room
        //    actor on an `Active` Space (and after archive -> reactivate) without
        //    any `watch_storage` race.
        for (seed, reactivate) in [(0x71_u8, false), (0x75_u8, true)] {
            let hub = CollabHub::new_without_storage_watcher(store.clone(), cfg.clone()).unwrap();
            let (scope, note, ctx, room, _session, _guard, _pending) =
                open_live_room_no_watcher(&hub, seed).await;
            let snap = store
                .read_collab_session(None, &scope, &note)
                .await
                .unwrap()
                .unwrap();
            let fenced = store
                .fence_collab_session(
                    &make_budget(),
                    notarium_canonical::FenceCollabSession {
                        scope: scope.clone(),
                        note: note.clone(),
                        owner_id: snap.session.owner_id.clone().unwrap(),
                        expected_lease: snap.session.lease_epoch,
                        expected_lineage: snap.session.lineage_epoch,
                    },
                )
                .await
                .unwrap();
            store
                .close_collab_session(
                    &make_budget(),
                    notarium_canonical::CloseCollabSession {
                        scope: scope.clone(),
                        note: note.clone(),
                        owner_id: None,
                        expected_lease: fenced.lease_epoch,
                        expected_lineage: fenced.lineage_epoch,
                        final_yrs_snapshot: snap.session.yrs_snapshot_blob.clone(),
                        compacted_through_update_seq: Some(0),
                        carrier_settlement: None,
                        unchanged_carrier_digest: None,
                    },
                )
                .await
                .unwrap();
            if reactivate {
                store
                    .change_lifecycle(
                        make_budget(),
                        notarium_core::receipt::AccountCommandIdentity {
                            owner: ctx.auth().principal().clone(),
                            actor: ctx.auth().principal().clone(),
                            key: CommandKey::from_bytes([seed.wrapping_add(10); 16]),
                            hash: ContentDigest::from_bytes([seed.wrapping_add(10); 32]),
                            expected: notarium_core::ids::ControlRevision::ZERO,
                        },
                        scope.clone(),
                        notarium_core::auth::SpaceLifecycle::Archived,
                    )
                    .await
                    .unwrap();
                store
                    .change_lifecycle(
                        make_budget(),
                        notarium_core::receipt::AccountCommandIdentity {
                            owner: ctx.auth().principal().clone(),
                            actor: ctx.auth().principal().clone(),
                            key: CommandKey::from_bytes([seed.wrapping_add(11); 16]),
                            hash: ContentDigest::from_bytes([seed.wrapping_add(11); 32]),
                            expected: notarium_core::ids::ControlRevision::ZERO,
                        },
                        scope.clone(),
                        notarium_core::auth::SpaceLifecycle::Active,
                    )
                    .await
                    .unwrap();
            }
            assert_eq!(
                hub.active_room_count(),
                1,
                "watcher-disabled hub must still hold the live stale room actor right before shutdown (reactivate={reactivate})"
            );
            hub.shutdown(&make_budget()).await.expect(
                "shutdown must reconcile live stale room actor via is_fatal_room_metadata_error",
            );
            assert!(room.stopped().is_cancelled());
            assert_eq!(hub.active_room_count(), 0);
            assert!(hub.0.unsettled_shutdown_rooms.lock().unwrap().is_empty());
        }

        // 2. Deterministic overlap of concurrent `recover_fenced` callers:
        //    caller 1 pauses after `read_fenced_collab_recovery` right before
        //    `close_collab_session` while caller 2 commits `close_collab_session`;
        //    caller 1 must converge cleanly with `Ok(false)` instead of erroring.
        let hub1 = CollabHub::new_without_storage_watcher(store.clone(), cfg.clone()).unwrap();
        let hub2 = CollabHub::new_without_storage_watcher(store.clone(), cfg.clone()).unwrap();
        let (scope_race, note_race, ctx_race, _room_r, _sess_r, _guard_r, _pend_r) =
            open_live_room_no_watcher(&hub1, 0x79).await;
        let race_snap = store
            .read_collab_session(None, &scope_race, &note_race)
            .await
            .unwrap()
            .unwrap();
        store
            .fence_collab_session(
                &make_budget(),
                notarium_canonical::FenceCollabSession {
                    scope: scope_race.clone(),
                    note: note_race.clone(),
                    owner_id: race_snap.session.owner_id.clone().unwrap(),
                    expected_lease: race_snap.session.lease_epoch,
                    expected_lineage: race_snap.session.lineage_epoch,
                },
            )
            .await
            .unwrap();
        let entered = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());
        {
            let entered = Arc::clone(&entered);
            let release = Arc::clone(&release);
            *hub1.0.on_before_recover_close_for_test.lock().unwrap() = Some(Arc::new(move || {
                let entered = Arc::clone(&entered);
                let release = Arc::clone(&release);
                Box::pin(async move {
                    entered.notify_one();
                    release.notified().await;
                })
            }));
        }
        let entered_wait = entered.notified();
        tokio::pin!(entered_wait);
        entered_wait.as_mut().enable();
        let h1 = hub1.clone();
        let s1 = scope_race.clone();
        let n1 = note_race.clone();
        let b1 = make_budget();
        let caller1 = tokio::spawn(async move { h1.0.recover_fenced_room(&b1, &s1, &n1).await });
        tokio::time::timeout(Duration::from_secs(5), entered_wait)
            .await
            .expect("caller1 must reach pre-close hook after read_fenced_collab_recovery");
        let rec2 = hub2
            .recover_fenced_rooms(&maint(ServicePurpose::CollabRecovery), &scope_race)
            .await
            .expect("caller2 must settle fenced room cleanly");
        assert_eq!(rec2, 1);
        release.notify_one();
        let rec1 = caller1
            .await
            .unwrap()
            .expect("overlapping caller1 must reconcile concurrent close to Ok(false)");
        assert!(!rec1, "second overlapping caller must return Ok(false)");
        assert!(hub1.0.unsettled_shutdown_rooms.lock().unwrap().is_empty());
        let settled_body = read_body(ctx_race.clone(), note_race.clone()).await;
        assert!(
            settled_body.contains("Dirty ") && settled_body.contains("Base body."),
            "settled body must contain both base text and dirty edit, got {settled_body:?}"
        );
        *hub1.0.on_before_recover_close_for_test.lock().unwrap() = None;
        hub1.shutdown(&make_budget()).await.unwrap();
        hub2.shutdown(&make_budget()).await.unwrap();

        // 3. `recover_unhosted` retry exhaustion while room remains `Fenced`:
        //    a concurrent close + reopen + fence advances `lease_epoch` before
        //    each close attempt -> `shutdown()` MUST return `Err(...)` and preserve
        //    `unsettled_shutdown_rooms`, then succeed once contention clears.
        let hub3 = CollabHub::new_without_storage_watcher(store.clone(), cfg.clone()).unwrap();
        let (scope_exh, note_exh, ctx_exh, _room_e, _sess_e, _guard_e, _pend_e) =
            open_live_room_no_watcher(&hub3, 0x7D).await;
        let exh_snap = store
            .read_collab_session(None, &scope_exh, &note_exh)
            .await
            .unwrap()
            .unwrap();
        store
            .fence_collab_session(
                &make_budget(),
                notarium_canonical::FenceCollabSession {
                    scope: scope_exh.clone(),
                    note: note_exh.clone(),
                    owner_id: exh_snap.session.owner_id.clone().unwrap(),
                    expected_lease: exh_snap.session.lease_epoch,
                    expected_lineage: exh_snap.session.lineage_epoch,
                },
            )
            .await
            .unwrap();
        let hub_exh = CollabHub::new_without_storage_watcher(store.clone(), cfg).unwrap();
        hub_exh.0.unsettled_shutdown_rooms.lock().unwrap().insert(
            (scope_exh.clone(), note_exh.clone()),
            UnsettledRoomMeta::default(),
        );
        let churn_counter = Arc::new(AtomicUsize::new(0));
        {
            let store_hook = store.clone();
            let ctx_hook = ctx_exh.clone();
            let note_hook = note_exh.clone();
            let scope_hook = scope_exh.clone();
            let counter = Arc::clone(&churn_counter);
            *hub_exh.0.on_before_recover_close_for_test.lock().unwrap() =
                Some(Arc::new(move || {
                    let store_hook = store_hook.clone();
                    let ctx_hook = ctx_hook.clone();
                    let note_hook = note_hook.clone();
                    let scope_hook = scope_hook.clone();
                    let seq = counter.fetch_add(1, Ordering::SeqCst) + 1;
                    Box::pin(async move {
                        let hook_budget = CallBudget {
                            request: RequestId::from_bytes([0x80_u8.wrapping_add(seq as u8); 16]),
                            cancellation: Cancellation::default(),
                            remaining: Duration::from_secs(5),
                        };
                        let cur = store_hook
                            .read_collab_session(None, &scope_hook, &note_hook)
                            .await
                            .unwrap()
                            .unwrap();
                        let updates: Vec<notarium_canonical::RoomWalEntry> = cur
                            .updates
                            .iter()
                            .enumerate()
                            .map(|(idx, u)| notarium_canonical::RoomWalEntry {
                                update_seq: (idx + 1) as u64,
                                update_bytes: u.update_bytes.clone(),
                                auth: ctx_hook.auth().clone(),
                            })
                            .collect();
                        store_hook
                            .close_collab_session(
                                &hook_budget,
                                notarium_canonical::CloseCollabSession {
                                    scope: scope_hook.clone(),
                                    note: note_hook.clone(),
                                    owner_id: None,
                                    expected_lease: cur.session.lease_epoch,
                                    expected_lineage: cur.session.lineage_epoch,
                                    final_yrs_snapshot: cur.session.yrs_snapshot_blob.clone(),
                                    compacted_through_update_seq: Some(0),
                                    carrier_settlement: None,
                                    unchanged_carrier_digest: None,
                                },
                            )
                            .await
                            .unwrap();
                        let owner = format!("churn-owner-{seq}");
                        let reopened = store_hook
                            .open_collab_session(
                                &hook_budget,
                                OpenCollabSession {
                                    scope: scope_hook.clone(),
                                    note: note_hook.clone(),
                                    owner_id: owner.clone(),
                                    expected_lease: None,
                                    expected_lineage: None,
                                    expected_carrier_rev: cur.session.carrier_rev_id.clone(),
                                    initial_yrs_snapshot: cur.session.yrs_snapshot_blob.clone(),
                                    allow_fenced_recovery: false,
                                },
                            )
                            .await
                            .unwrap();
                        if !updates.is_empty() {
                            store_hook
                                .append_collab_updates(
                                    &hook_budget,
                                    notarium_canonical::AppendCollabUpdates {
                                        scope: scope_hook.clone(),
                                        note: note_hook.clone(),
                                        owner_id: owner.clone(),
                                        expected_lease: reopened.lease_epoch,
                                        expected_lineage: reopened.lineage_epoch,
                                        updates,
                                    },
                                )
                                .await
                                .unwrap();
                        }
                        store_hook
                            .fence_collab_session(
                                &hook_budget,
                                notarium_canonical::FenceCollabSession {
                                    scope: scope_hook,
                                    note: note_hook,
                                    owner_id: owner,
                                    expected_lease: reopened.lease_epoch,
                                    expected_lineage: reopened.lineage_epoch,
                                },
                            )
                            .await
                            .unwrap();
                    })
                }));
        }
        let exhausted_err = hub_exh.shutdown(&make_budget()).await.expect_err(
            "shutdown must fail when recover_unhosted exhausts retries on a still-Fenced room",
        );
        assert!(
            matches!(exhausted_err, PortError::Unavailable(_)),
            "expected retryable Unavailable error on exhaustion, got {exhausted_err:?}"
        );
        assert_eq!(churn_counter.load(Ordering::SeqCst), 4);
        assert!(
            hub_exh
                .0
                .unsettled_shutdown_rooms
                .lock()
                .unwrap()
                .contains_key(&(scope_exh.clone(), note_exh.clone())),
            "unsettled_shutdown_rooms must NOT be cleared when recover_unhosted exhausts retries"
        );
        *hub_exh.0.on_before_recover_close_for_test.lock().unwrap() = None;
        hub_exh
            .shutdown(&make_budget())
            .await
            .expect("subsequent shutdown must settle the preserved unsettled room cleanly");
        assert!(
            hub_exh
                .0
                .unsettled_shutdown_rooms
                .lock()
                .unwrap()
                .is_empty()
        );
        let exh_body = read_body(ctx_exh, note_exh).await;
        assert!(
            exh_body.contains("Dirty ") && exh_body.contains("Base body."),
            "settled body after retry must contain both base text and dirty edit, got {exh_body:?}"
        );

        hub3.shutdown(&make_budget()).await.unwrap();
        drop((hub1, hub2, hub3, hub_exh));
        runtime.shutdown().await.unwrap();
    }
}
