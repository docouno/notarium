//! Monotonic version-based revocation registry and multi-pod PostgreSQL listener.
//!
//! Registrations carry per-selector monotonic `AuthorityVersion` snapshots
//! observed under Control SQL locks. Revocations advance the per-selector
//! high-water mark, cancel live registrations with strictly older observed
//! versions, and notify attached subscribers asynchronously without ever
//! holding Control database write locks across cancellation or settlement.
use notarium_core::{
    DomainError,
    error::{CommitEffect, OperationalFailure, PortError, RetryAdvice, ValidationReason},
    ids::{ContentDigest, RequestId},
    ports::{
        AuthorityVersion, CallBudget, Cancellation, MaintenanceContext, PortFuture,
        RevocationLease, RevocationNotice, RevocationReason, RevocationSelector,
        RevocationSubscriber, ServiceAuthority, ServicePurpose, SessionRevocationPort,
        VersionedSelector,
    },
};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    sync::{
        Arc, Mutex, RwLock, Weak,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

pub const REVOCATION_PG_CHANNEL: &str = "notarium_revocations";

const MAX_HIGH_WATER_PER_TIER: usize = 65_536;
/// Minimum time a recorded high-water entry is protected from eviction. Exceeds
/// the maximum Control/provider call admission budget (120 s) so no delayed
/// post-SQL snapshot can slip past an evicted revocation mark.
const HIGH_WATER_RETENTION_FLOOR: Duration = Duration::from_secs(300);
const MAX_REGISTRATION_SELECTORS: usize = 16_384;
const PG_POLL_FALLBACK_INTERVAL: Duration = Duration::from_secs(2);
const PG_RECONNECT_BACKOFF: Duration = Duration::from_millis(500);
const PG_LISTENER_LOOKBACK_MS: i64 = 60_000;
/// Overlap window re-scanned on each fallback poll so concurrent out-of-order
/// PostgreSQL commits or minor inter-pod clock skew cannot skip an event.
const PG_FALLBACK_OVERLAP_MS: i64 = 30_000;
const PG_POLL_PAGE_LIMIT: i64 = 200;
const PG_LISTENER_REVOKE_BUDGET: Duration = Duration::from_secs(10);
const PG_LISTENER_OP_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct PgRevocationNotify {
    pub version: u8,
    pub event_id: String,
    pub selector: RevocationSelector,
    pub authority_version: AuthorityVersion,
    pub reason: RevocationReason,
}

#[derive(Clone)]
pub struct CancellationRegistry {
    inner: Arc<RegistryInner>,
}

impl Default for CancellationRegistry {
    fn default() -> Self {
        Self::with_limits(MAX_HIGH_WATER_PER_TIER, HIGH_WATER_RETENTION_FLOOR)
    }
}

enum SubscriberSlot {
    Strong(Arc<dyn RevocationSubscriber>),
    Weak(Weak<dyn RevocationSubscriber>),
}

impl SubscriberSlot {
    fn upgrade(&self) -> Option<Arc<dyn RevocationSubscriber>> {
        match self {
            Self::Strong(sub) if sub.is_alive() => Some(Arc::clone(sub)),
            Self::Strong(_) => None,
            Self::Weak(weak) => weak.upgrade().filter(|sub| sub.is_alive()),
        }
    }

    fn is_live(&self) -> bool {
        match self {
            Self::Strong(sub) => sub.is_alive(),
            Self::Weak(weak) => weak.upgrade().is_some_and(|sub| sub.is_alive()),
        }
    }
}

struct RegistryInner {
    state: Mutex<RegistryState>,
    subscribers: RwLock<Vec<SubscriberSlot>>,
    listener_failures: AtomicU64,
}

struct HighWaterEntry {
    version: AuthorityVersion,
    order_seq: u64,
    recorded_at: Instant,
}

#[derive(Default)]
struct HighWaterTier {
    entries: BTreeMap<RevocationSelector, HighWaterEntry>,
    order: BTreeMap<u64, RevocationSelector>,
    next_seq: u64,
    /// Set if an eviction had to drop an entry younger than `retention_floor`.
    /// New registrations in this tier fail closed until every pre-eviction SQL
    /// snapshot has aged past the retention floor.
    overflowed_until: Option<Instant>,
}

impl HighWaterTier {
    fn get(&self, selector: &RevocationSelector) -> Option<AuthorityVersion> {
        self.entries.get(selector).map(|entry| entry.version)
    }

    fn is_overflowed(&self, now: Instant) -> bool {
        self.overflowed_until.is_some_and(|until| now < until)
    }

    fn check_admissible(&mut self, now: Instant) -> Result<(), PortError> {
        if let Some(until) = self.overflowed_until {
            if now < until {
                return Err(revocation_unavailable());
            }
            self.overflowed_until = None;
        }
        Ok(())
    }

    fn record(
        &mut self,
        selector: &RevocationSelector,
        authority_version: AuthorityVersion,
        now: Instant,
        capacity: usize,
        retention_floor: Duration,
    ) {
        self.next_seq = self.next_seq.saturating_add(1);
        let seq = self.next_seq;
        if let Some(existing) = self.entries.get_mut(selector) {
            if authority_version > existing.version {
                existing.version = authority_version;
            }
            let old_seq = existing.order_seq;
            existing.order_seq = seq;
            existing.recorded_at = now;
            self.order.remove(&old_seq);
            self.order.insert(seq, selector.clone());
            return;
        }
        let cap = capacity.max(1);
        while self.entries.len() >= cap {
            let Some((&oldest_seq, oldest_selector)) = self.order.first_key_value() else {
                break;
            };
            let oldest_selector = oldest_selector.clone();
            self.order.remove(&oldest_seq);
            if let Some(removed) = self.entries.remove(&oldest_selector)
                && now.saturating_duration_since(removed.recorded_at) < retention_floor
            {
                let until = now + retention_floor;
                self.overflowed_until = Some(match self.overflowed_until {
                    Some(prev) => prev.max(until),
                    None => until,
                });
            }
        }
        self.entries.insert(
            selector.clone(),
            HighWaterEntry {
                version: authority_version,
                order_seq: seq,
                recorded_at: now,
            },
        );
        self.order.insert(seq, selector.clone());
    }
}

fn is_transient_selector(selector: &RevocationSelector) -> bool {
    matches!(
        selector,
        RevocationSelector::Session(_)
            | RevocationSelector::OAuthAccess(_)
            | RevocationSelector::AgentRun { .. }
            | RevocationSelector::ProviderCall(_)
            | RevocationSelector::ScheduledRun { .. }
    )
}

struct RegistryState {
    closed: bool,
    authority_lost: bool,
    next_id: u64,
    high_water_capacity: usize,
    high_water_retention_floor: Duration,
    long_lived_high_water: HighWaterTier,
    transient_high_water: HighWaterTier,
    entries: BTreeMap<u64, Entry>,
    by_selector: BTreeMap<RevocationSelector, BTreeSet<u64>>,
}

struct Entry {
    selectors: BTreeMap<RevocationSelector, AuthorityVersion>,
    cancellation: Cancellation,
    revoked: bool,
    authority_lost: bool,
}

struct RegistryLease {
    inner: Arc<RegistryInner>,
    id: u64,
    cancellation: Cancellation,
}

impl RegistryInner {
    fn lock(&self) -> std::sync::MutexGuard<'_, RegistryState> {
        self.state.lock().unwrap_or_else(|err| err.into_inner())
    }
}

impl RegistryState {
    fn ensure_open(&self) -> Result<(), PortError> {
        if self.closed || self.authority_lost {
            return Err(revocation_unavailable());
        }
        Ok(())
    }

    fn allocate(&mut self) -> Result<u64, PortError> {
        self.next_id = self
            .next_id
            .checked_add(1)
            .ok_or_else(revocation_unavailable)?;
        Ok(self.next_id)
    }

    fn tier(&self, selector: &RevocationSelector) -> &HighWaterTier {
        if is_transient_selector(selector) {
            &self.transient_high_water
        } else {
            &self.long_lived_high_water
        }
    }

    fn tier_mut(&mut self, selector: &RevocationSelector) -> &mut HighWaterTier {
        if is_transient_selector(selector) {
            &mut self.transient_high_water
        } else {
            &mut self.long_lived_high_water
        }
    }

    fn record_high_water(
        &mut self,
        selector: &RevocationSelector,
        authority_version: AuthorityVersion,
        now: Instant,
    ) {
        let cap = self.high_water_capacity;
        let floor = self.high_water_retention_floor;
        self.tier_mut(selector)
            .record(selector, authority_version, now, cap, floor);
    }

    fn high_water_version(&self, selector: &RevocationSelector) -> Option<AuthorityVersion> {
        self.tier(selector).get(selector)
    }
}

impl CancellationRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    fn with_limits(high_water_capacity: usize, high_water_retention_floor: Duration) -> Self {
        Self {
            inner: Arc::new(RegistryInner {
                state: Mutex::new(RegistryState {
                    closed: false,
                    authority_lost: false,
                    next_id: 0,
                    high_water_capacity,
                    high_water_retention_floor,
                    long_lived_high_water: HighWaterTier::default(),
                    transient_high_water: HighWaterTier::default(),
                    entries: BTreeMap::new(),
                    by_selector: BTreeMap::new(),
                }),
                subscribers: RwLock::new(Vec::new()),
                listener_failures: AtomicU64::new(0),
            }),
        }
    }

    pub fn listener_failures(&self) -> u64 {
        self.inner.listener_failures.load(Ordering::Relaxed)
    }

    /// Attach a weak revocation subscriber that is automatically pruned once
    /// its owner drops, preventing leaked callbacks across hub generations.
    pub fn subscribe_weak(&self, subscriber: Weak<dyn RevocationSubscriber>) {
        let mut guard = self
            .inner
            .subscribers
            .write()
            .unwrap_or_else(|err| err.into_inner());
        guard.retain(SubscriberSlot::is_live);
        guard.push(SubscriberSlot::Weak(subscriber));
    }

    fn record_listener_failure(&self) {
        self.inner.listener_failures.fetch_add(1, Ordering::Relaxed);
    }

    /// Permanently close this registry generation and cancel every active registration.
    pub fn close(&self) {
        let cancellations = {
            let mut state = self.inner.lock();
            state.closed = true;
            state
                .entries
                .values()
                .map(|entry| entry.cancellation.clone())
                .collect::<Vec<_>>()
        };
        for cancellation in cancellations {
            cancellation.cancel();
        }
    }

    /// Fail closed when distributed revocation connectivity is lost: cancel
    /// every active lease and reject new admissions until `mark_authority_healthy`
    /// confirms a fresh catch-up from the durable revocation log.
    pub fn mark_authority_lost(&self) {
        let cancellations = {
            let mut state = self.inner.lock();
            state.authority_lost = true;
            state
                .entries
                .values_mut()
                .map(|entry| {
                    entry.authority_lost = true;
                    entry.cancellation.clone()
                })
                .collect::<Vec<_>>()
        };
        for cancellation in cancellations {
            cancellation.cancel();
        }
    }

    /// Re-open admissions after distributed revocation connectivity and catch-up
    /// are restored. Has no effect if the registry has been permanently closed.
    pub fn mark_authority_healthy(&self) {
        let mut state = self.inner.lock();
        if !state.closed {
            state.authority_lost = false;
        }
    }

    pub fn is_closed(&self) -> bool {
        self.inner.lock().closed
    }

    pub fn is_authority_lost(&self) -> bool {
        self.inner.lock().authority_lost
    }

    /// Synchronous helper for callers already holding a validated `MaintenanceContext`.
    pub fn register_sync(
        &self,
        ctx: &MaintenanceContext,
        selectors: Vec<VersionedSelector>,
        cancellation: Cancellation,
    ) -> Result<Box<dyn RevocationLease>, PortError> {
        ctx.authority.require(ServicePurpose::Revocation)?;
        if ctx.budget.cancellation.is_cancelled() {
            return Err(revocation_cancelled());
        }
        if ctx.budget.remaining.is_zero() {
            return Err(revocation_deadline());
        }
        if cancellation.is_cancelled() {
            return Err(revocation_cancelled());
        }
        if selectors.is_empty() || selectors.len() > MAX_REGISTRATION_SELECTORS {
            return Err(DomainError::validation(ValidationReason::InvalidRange).into());
        }
        let mut deduped = BTreeMap::new();
        for vs in selectors {
            if !vs.selector.is_v1() {
                return Err(DomainError::validation(ValidationReason::InvalidId).into());
            }
            // Retain the lowest observed version if a caller passes the same
            // selector twice so revocation checks remain conservative.
            deduped
                .entry(vs.selector)
                .and_modify(|existing: &mut AuthorityVersion| {
                    *existing = (*existing).min(vs.observed_version);
                })
                .or_insert(vs.observed_version);
        }
        let now = Instant::now();
        let mut stale = false;
        let lease = {
            let mut state = self.inner.lock();
            state.ensure_open()?;
            for selector in deduped.keys() {
                state.tier_mut(selector).check_admissible(now)?;
            }
            for (selector, observed) in &deduped {
                if state
                    .high_water_version(selector)
                    .is_some_and(|revoked| *observed < revoked)
                {
                    stale = true;
                    break;
                }
            }
            if stale {
                None
            } else {
                let id = state.allocate()?;
                for selector in deduped.keys() {
                    state
                        .by_selector
                        .entry(selector.clone())
                        .or_default()
                        .insert(id);
                }
                state.entries.insert(
                    id,
                    Entry {
                        selectors: deduped,
                        cancellation: cancellation.clone(),
                        revoked: false,
                        authority_lost: false,
                    },
                );
                Some(Box::new(RegistryLease {
                    inner: Arc::clone(&self.inner),
                    id,
                    cancellation: cancellation.clone(),
                }) as Box<dyn RevocationLease>)
            }
        };
        if stale {
            cancellation.cancel();
            return Err(revocation_cancelled());
        }
        Ok(lease.expect("checked live registration"))
    }

    /// Check whether a selector has already been revoked at a version strictly
    /// newer than `observed_version`, without installing a lease.
    pub fn is_revoked(
        &self,
        selector: &RevocationSelector,
        observed_version: AuthorityVersion,
    ) -> bool {
        let now = Instant::now();
        let state = self.inner.lock();
        state.closed
            || state.authority_lost
            || state.tier(selector).is_overflowed(now)
            || state
                .high_water_version(selector)
                .is_some_and(|revoked| observed_version < revoked)
    }

    fn apply_local_revocation(
        &self,
        selector: &RevocationSelector,
        authority_version: AuthorityVersion,
    ) -> Result<(), PortError> {
        let now = Instant::now();
        let to_cancel = {
            let mut state = self.inner.lock();
            if state.closed {
                return Err(revocation_unavailable());
            }
            state.record_high_water(selector, authority_version, now);
            let mut matched = Vec::new();
            if let Some(ids) = state.by_selector.get(selector).cloned() {
                for id in ids {
                    if let Some(entry) = state.entries.get_mut(&id)
                        && entry
                            .selectors
                            .get(selector)
                            .is_some_and(|&observed| observed < authority_version)
                    {
                        // Mark revoked under `self.inner` before dropping the
                        // mutex so `RegistryLease::check()` cannot observe a
                        // stale uncancelled lease after high-water advances.
                        entry.revoked = true;
                        matched.push(entry.cancellation.clone());
                    }
                }
            }
            matched
        };
        for cancellation in to_cancel {
            cancellation.cancel();
        }
        Ok(())
    }
}

impl RevocationLease for RegistryLease {
    fn check(&self) -> Result<(), PortError> {
        {
            let state = self.inner.lock();
            state.ensure_open()?;
            match state.entries.get(&self.id) {
                None => return Err(revocation_cancelled()),
                Some(entry) if entry.revoked => return Err(revocation_cancelled()),
                Some(entry) if entry.authority_lost => return Err(revocation_unavailable()),
                Some(_) => {}
            }
        }
        if self.cancellation.is_cancelled() {
            return Err(revocation_cancelled());
        }
        Ok(())
    }
}

impl Drop for RegistryLease {
    fn drop(&mut self) {
        let mut state = self.inner.lock();
        if let Some(entry) = state.entries.remove(&self.id) {
            for selector in entry.selectors.keys() {
                if let Some(ids) = state.by_selector.get_mut(selector) {
                    ids.remove(&self.id);
                    if ids.is_empty() {
                        state.by_selector.remove(selector);
                    }
                }
            }
        }
    }
}

impl SessionRevocationPort for CancellationRegistry {
    fn register(
        &self,
        ctx: MaintenanceContext,
        selectors: Vec<VersionedSelector>,
        cancellation: Cancellation,
    ) -> PortFuture<'_, Box<dyn RevocationLease>> {
        Box::pin(async move { self.register_sync(&ctx, selectors, cancellation) })
    }

    fn is_active(&self, selector: &RevocationSelector) -> bool {
        let state = self.inner.lock();
        state
            .by_selector
            .get(selector)
            .is_some_and(|ids| !ids.is_empty())
    }

    fn revoke(
        &self,
        ctx: MaintenanceContext,
        selector: RevocationSelector,
        authority_version: AuthorityVersion,
        reason: RevocationReason,
    ) -> PortFuture<'_, ()> {
        Box::pin(async move {
            ctx.authority.require(ServicePurpose::Revocation)?;
            if !selector.is_v1() {
                return Err(DomainError::validation(ValidationReason::InvalidId).into());
            }
            if ctx.budget.cancellation.is_cancelled() {
                return Err(revocation_cancelled());
            }
            if ctx.budget.remaining.is_zero() {
                return Err(revocation_deadline());
            }
            let deadline = Instant::now()
                .checked_add(ctx.budget.remaining)
                .ok_or_else(|| DomainError::validation(ValidationReason::InvalidRange))?;
            self.apply_local_revocation(&selector, authority_version)?;
            let (subscribers, has_dead) = {
                let guard = self
                    .inner
                    .subscribers
                    .read()
                    .unwrap_or_else(|err| err.into_inner());
                let mut live = Vec::with_capacity(guard.len());
                let mut dead = false;
                for slot in guard.iter() {
                    if let Some(sub) = slot.upgrade() {
                        live.push(sub);
                    } else {
                        dead = true;
                    }
                }
                (live, dead)
            };
            if has_dead {
                self.inner
                    .subscribers
                    .write()
                    .unwrap_or_else(|err| err.into_inner())
                    .retain(SubscriberSlot::is_live);
            }
            if subscribers.is_empty() {
                return Ok(());
            }
            let notice = RevocationNotice {
                selector,
                authority_version,
                reason,
            };
            let mut first_error: Option<PortError> = None;
            for subscriber in subscribers {
                let remaining = deadline.saturating_duration_since(Instant::now());
                let (child_remaining, child_cancel, fallback_slice) =
                    if ctx.budget.cancellation.is_cancelled() {
                        if first_error.is_none() {
                            first_error = Some(revocation_cancelled());
                        }
                        // Still give remaining in-process cleanup subscribers a
                        // bounded non-zero slice to clear local state without
                        // inheriting an already-cancelled token.
                        (Duration::from_millis(1), Cancellation::default(), true)
                    } else if remaining.is_zero() {
                        if first_error.is_none() {
                            first_error = Some(revocation_deadline());
                        }
                        (Duration::from_millis(1), Cancellation::default(), true)
                    } else {
                        (remaining, ctx.budget.cancellation.clone(), false)
                    };
                let child = MaintenanceContext {
                    authority: ServiceAuthority::admit(ServicePurpose::Revocation),
                    budget: CallBudget {
                        request: ctx.budget.request.clone(),
                        remaining: child_remaining,
                        cancellation: child_cancel,
                    },
                };
                let outcome = if fallback_slice {
                    match tokio::time::timeout(
                        Duration::from_millis(25),
                        subscriber.on_revocation(child, notice.clone()),
                    )
                    .await
                    {
                        Ok(res) => res,
                        Err(_) => Err(revocation_deadline()),
                    }
                } else {
                    subscriber.on_revocation(child, notice.clone()).await
                };
                if let Err(err) = outcome
                    && first_error.is_none()
                {
                    first_error = Some(err);
                }
            }
            if let Some(err) = first_error {
                return Err(err);
            }
            Ok(())
        })
    }

    fn subscribe(&self, subscriber: Arc<dyn RevocationSubscriber>) {
        let mut guard = self
            .inner
            .subscribers
            .write()
            .unwrap_or_else(|err| err.into_inner());
        guard.retain(SubscriberSlot::is_live);
        guard.push(SubscriberSlot::Strong(subscriber));
    }
}

/// Propagate committed PostgreSQL `revocation_events` across service pods via
/// `LISTEN notarium_revocations` with an overlap-window 2-second fallback poll.
///
/// Fails closed via `CancellationRegistry::mark_authority_lost()` whenever the
/// PostgreSQL listener connection or fallback poll fails, and re-enables
/// admissions only after re-establishing `LISTEN` and completing a clean
/// catch-up drain.
pub fn spawn_pg_revocation_listener(
    pool: sqlx::PgPool,
    registry: CancellationRegistry,
    shutdown: Cancellation,
) -> tokio::task::JoinHandle<()> {
    spawn_pg_revocation_listener_with_fallback(pool, registry, shutdown, PG_POLL_FALLBACK_INTERVAL)
}

/// Variant allowing callers (and tests) to configure the fallback poll interval
/// independently of live PostgreSQL `LISTEN/NOTIFY` delivery.
pub fn spawn_pg_revocation_listener_with_fallback(
    pool: sqlx::PgPool,
    registry: CancellationRegistry,
    shutdown: Cancellation,
    fallback_interval: Duration,
) -> tokio::task::JoinHandle<()> {
    const MAX_FALLBACK_INTERVAL: Duration = Duration::from_secs(24 * 3600);
    const LISTENER_POOL_CLOSE_TIMEOUT: Duration = Duration::from_millis(250);
    const MAX_INFLIGHT_ATTEMPT_TEARDOWNS: usize = 4;
    const TEARDOWN_PERMIT_MAX_HOLD: Duration = Duration::from_secs(15);
    const MAX_PG_RECONNECT_BACKOFF: Duration = Duration::from_secs(5);
    let fallback_interval =
        fallback_interval.clamp(Duration::from_millis(1), MAX_FALLBACK_INTERVAL);
    // Fail closed immediately on startup until LISTEN is attached and the
    // initial revocation catch-up drain succeeds.
    registry.mark_authority_lost();
    tokio::spawn(async move {
        struct AuthorityLossGuard(CancellationRegistry);
        impl Drop for AuthorityLossGuard {
            fn drop(&mut self) {
                self.0.mark_authority_lost();
            }
        }
        async fn close_attempt_pool(
            attempt_pool: sqlx::PgPool,
            teardown_permit: tokio::sync::OwnedSemaphorePermit,
            shutdown: Cancellation,
        ) {
            // `Pool::close()` synchronously marks the pool closed so any
            // returning connection closes its socket immediately, then awaits
            // any detached `PgListener::drop` `UNLISTEN *` task. Bound both
            // the inline wait and the maximum time a stalled half-open socket
            // can hold `teardown_permit` so reconnects recover promptly after
            // network partitions while still rate-limiting hung teardowns.
            let close_task = tokio::spawn(async move {
                let close_fut = attempt_pool.close();
                tokio::select! {
                    biased;
                    () = shutdown.cancelled() => {}
                    _ = tokio::time::timeout(TEARDOWN_PERMIT_MAX_HOLD, close_fut) => {}
                }
                drop(teardown_permit);
            });
            let _ = tokio::time::timeout(LISTENER_POOL_CLOSE_TIMEOUT, close_task).await;
        }
        // Fail closed unconditionally on any task exit (shutdown, close, abort,
        // or panic) so admissions can never stay open without a live listener.
        let _exit_guard = AuthorityLossGuard(registry.clone());
        // Separate active listener slot from up to `MAX_INFLIGHT_ATTEMPT_TEARDOWNS`
        // background stalled teardowns.
        let teardown_slots = Arc::new(tokio::sync::Semaphore::new(
            MAX_INFLIGHT_ATTEMPT_TEARDOWNS + 1,
        ));
        let now_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
            .unwrap_or(0);
        let mut watermark_ms = now_ms.saturating_sub(PG_LISTENER_LOOKBACK_MS);
        let mut seen_events = SeenEvents::default();
        let mut reconnect_backoff = PG_RECONNECT_BACKOFF;
        'outer: while !shutdown.is_cancelled() && !registry.is_closed() && !pool.is_closed() {
            let teardown_permit = tokio::select! {
                biased;
                () = shutdown.cancelled() => {
                    registry.mark_authority_lost();
                    break 'outer;
                }
                () = pool_closed(&pool) => {
                    registry.mark_authority_lost();
                    break 'outer;
                }
                res = Arc::clone(&teardown_slots).acquire_owned() => match res {
                    Ok(permit) => permit,
                    Err(_) => break 'outer,
                },
            };
            // Dedicate a fresh single-connection lazy pool per reconnect attempt so
            // listening never consumes a slot from `pool` (even when `pool` has
            // `max_connections == 1`) and a stalled `PgListener::drop` `UNLISTEN *`
            // on a dead socket cannot starve subsequent reconnect attempts.
            // Configure `statement_timeout` so active statements (`LISTEN` /
            // `UNLISTEN *`) abort promptly on stalled servers without affecting
            // idle `NOTIFY` waits.
            let attempt_pool = sqlx::postgres::PgPoolOptions::new()
                .max_connections(1)
                .acquire_timeout(PG_LISTENER_OP_TIMEOUT)
                .after_connect(|conn, _meta| {
                    Box::pin(async move {
                        sqlx::query("SET statement_timeout TO '5s'")
                            .execute(&mut *conn)
                            .await?;
                        Ok(())
                    })
                })
                .connect_lazy_with((*pool.connect_options()).clone());
            let connect_res = tokio::select! {
                biased;
                () = shutdown.cancelled() => {
                    registry.mark_authority_lost();
                    close_attempt_pool(attempt_pool, teardown_permit, shutdown.clone()).await;
                    break 'outer;
                }
                () = pool_closed(&pool) => {
                    registry.mark_authority_lost();
                    close_attempt_pool(attempt_pool, teardown_permit, shutdown.clone()).await;
                    break 'outer;
                }
                res = tokio::time::timeout(
                    PG_LISTENER_OP_TIMEOUT,
                    sqlx::postgres::PgListener::connect_with(&attempt_pool),
                ) => res,
            };
            let mut listener = match connect_res {
                Ok(Ok(listener)) => listener,
                Ok(Err(_)) | Err(_) => {
                    registry.record_listener_failure();
                    registry.mark_authority_lost();
                    close_attempt_pool(attempt_pool, teardown_permit, shutdown.clone()).await;
                    let wait = reconnect_backoff;
                    reconnect_backoff = (reconnect_backoff * 2).min(MAX_PG_RECONNECT_BACKOFF);
                    tokio::select! {
                        biased;
                        () = shutdown.cancelled() => break 'outer,
                        () = pool_closed(&pool) => break 'outer,
                        () = tokio::time::sleep(wait) => continue,
                    }
                }
            };
            // Disable transparent auto-reconnect so any socket EOF surfaces as
            // `Ok(None)` from `try_recv()`, letting us fail closed immediately
            // and run a full catch-up drain before reopening admissions.
            listener.eager_reconnect(false);
            let listen_res = tokio::select! {
                biased;
                () = shutdown.cancelled() => {
                    registry.mark_authority_lost();
                    drop(listener);
                    close_attempt_pool(attempt_pool, teardown_permit, shutdown.clone()).await;
                    break 'outer;
                }
                () = pool_closed(&pool) => {
                    registry.mark_authority_lost();
                    drop(listener);
                    close_attempt_pool(attempt_pool, teardown_permit, shutdown.clone()).await;
                    break 'outer;
                }
                res = tokio::time::timeout(
                    PG_LISTENER_OP_TIMEOUT,
                    listener.listen(REVOCATION_PG_CHANNEL),
                ) => res,
            };
            if !matches!(listen_res, Ok(Ok(()))) {
                registry.record_listener_failure();
                registry.mark_authority_lost();
                drop(listener);
                close_attempt_pool(attempt_pool, teardown_permit, shutdown.clone()).await;
                let wait = reconnect_backoff;
                reconnect_backoff = (reconnect_backoff * 2).min(MAX_PG_RECONNECT_BACKOFF);
                tokio::select! {
                    biased;
                    () = shutdown.cancelled() => break 'outer,
                    () = pool_closed(&pool) => break 'outer,
                    () = tokio::time::sleep(wait) => continue,
                }
            }
            if poll_pg_events(
                &pool,
                &registry,
                &shutdown,
                &mut watermark_ms,
                &mut seen_events,
            )
            .await
            .is_err()
            {
                registry.mark_authority_lost();
                drop(listener);
                close_attempt_pool(attempt_pool, teardown_permit, shutdown.clone()).await;
                let wait = reconnect_backoff;
                reconnect_backoff = (reconnect_backoff * 2).min(MAX_PG_RECONNECT_BACKOFF);
                tokio::select! {
                    biased;
                    () = shutdown.cancelled() => break 'outer,
                    () = pool_closed(&pool) => break 'outer,
                    () = tokio::time::sleep(wait) => continue,
                }
            }
            if shutdown.is_cancelled() || registry.is_closed() || pool.is_closed() {
                registry.mark_authority_lost();
                drop(listener);
                close_attempt_pool(attempt_pool, teardown_permit, shutdown.clone()).await;
                break 'outer;
            }
            reconnect_backoff = PG_RECONNECT_BACKOFF;
            registry.mark_authority_healthy();
            let now = tokio::time::Instant::now();
            let (start, period) = match now.checked_add(fallback_interval) {
                Some(start) => (start, fallback_interval),
                None => (now + PG_POLL_FALLBACK_INTERVAL, PG_POLL_FALLBACK_INTERVAL),
            };
            let mut fallback = tokio::time::interval_at(start, period);
            fallback.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            let mut exiting = false;
            loop {
                tokio::select! {
                    biased;
                    () = shutdown.cancelled() => {
                        exiting = true;
                        break;
                    }
                    () = pool_closed(&pool) => {
                        exiting = true;
                        break;
                    }
                    _ = fallback.tick() => {
                        if registry.is_closed() || pool.is_closed() {
                            exiting = true;
                            break;
                        }
                        if poll_pg_events(
                            &pool,
                            &registry,
                            &shutdown,
                            &mut watermark_ms,
                            &mut seen_events,
                        )
                        .await
                        .is_err()
                        {
                            registry.mark_authority_lost();
                            break;
                        }
                    }
                    received = listener.try_recv() => {
                        match received {
                            Ok(Some(notification)) => {
                                match serde_json::from_str::<PgRevocationNotify>(notification.payload()) {
                                    Ok(payload) => {
                                        if payload.version != 1
                                            || payload.authority_version < 1
                                            || !payload.selector.is_v1()
                                        {
                                            registry.record_listener_failure();
                                            registry.mark_authority_lost();
                                            break;
                                        }
                                        let Ok(request) = RequestId::parse_v1(&payload.event_id) else {
                                            registry.record_listener_failure();
                                            registry.mark_authority_lost();
                                            break;
                                        };
                                        if seen_events.contains(&payload.event_id) {
                                            continue;
                                        }
                                        let revoke_outcome = tokio::select! {
                                            biased;
                                            () = shutdown.cancelled() => {
                                                exiting = true;
                                                break;
                                            }
                                            () = pool_closed(&pool) => {
                                                exiting = true;
                                                break;
                                            }
                                            res = registry.revoke(
                                                MaintenanceContext {
                                                    authority: ServiceAuthority::admit(ServicePurpose::Revocation),
                                                    budget: CallBudget {
                                                        request,
                                                        remaining: PG_LISTENER_REVOKE_BUDGET,
                                                        cancellation: shutdown.clone(),
                                                    },
                                                },
                                                payload.selector,
                                                payload.authority_version,
                                                payload.reason,
                                            ) => res,
                                        };
                                        match revoke_outcome {
                                            Ok(()) => {
                                                let now_seen = std::time::SystemTime::now()
                                                    .duration_since(std::time::UNIX_EPOCH)
                                                    .map(|d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
                                                    .unwrap_or(watermark_ms);
                                                let prune_before = watermark_ms
                                                    .saturating_sub(PG_FALLBACK_OVERLAP_MS.saturating_mul(2));
                                                seen_events.insert(
                                                    payload.event_id,
                                                    now_seen.max(watermark_ms),
                                                    prune_before,
                                                );
                                            }
                                            Err(_) => {
                                                // Leave out of `seen_events`, fail closed, and
                                                // reconnect so the catch-up drain retries this
                                                // event before reopening admissions.
                                                registry.record_listener_failure();
                                                registry.mark_authority_lost();
                                                break;
                                            }
                                        }
                                    }
                                    Err(_) => {
                                        registry.record_listener_failure();
                                        registry.mark_authority_lost();
                                        break;
                                    }
                                }
                            }
                            Ok(None) | Err(_) => {
                                registry.record_listener_failure();
                                registry.mark_authority_lost();
                                break;
                            }
                        }
                    }
                }
            }
            // Fail closed synchronously before any async pool teardown so no
            // admission window stays open if `UNLISTEN *` stalls.
            registry.mark_authority_lost();
            drop(listener);
            close_attempt_pool(attempt_pool, teardown_permit, shutdown.clone()).await;
            if exiting || shutdown.is_cancelled() || registry.is_closed() || pool.is_closed() {
                break 'outer;
            }
            let wait = reconnect_backoff;
            reconnect_backoff = (reconnect_backoff * 2).min(MAX_PG_RECONNECT_BACKOFF);
            tokio::select! {
                biased;
                () = shutdown.cancelled() => break 'outer,
                () = pool_closed(&pool) => break 'outer,
                () = tokio::time::sleep(wait) => {}
            }
        }
    })
}

/// Closes the lost-wakeup TOCTOU in `sqlx-core 0.9.0` `Pool::close_event()` by
/// registering the listener first and re-checking `is_closed()` before awaiting.
async fn pool_closed(pool: &sqlx::PgPool) {
    let closed = pool.close_event();
    if pool.is_closed() {
        return;
    }
    closed.await;
}

const MAX_SEEN_EVENTS: usize = 65_536;

/// Bounded timestamp-indexed deduplication set for PostgreSQL revocation events.
/// Expired entries are popped from the front of `order` in O(expired log N)
/// without rescanning live entries inside the overlap window.
#[derive(Default)]
struct SeenEvents {
    entries: HashMap<String, (i64, u64)>,
    order: BTreeMap<(i64, u64), String>,
    next_seq: u64,
}

impl SeenEvents {
    fn contains(&self, event_id: &str) -> bool {
        self.entries.contains_key(event_id)
    }

    fn prune_before(&mut self, cutoff_ms: i64) {
        while let Some((&(ts, seq), _)) = self.order.first_key_value() {
            if ts >= cutoff_ms {
                break;
            }
            if let Some(id) = self.order.remove(&(ts, seq)) {
                self.entries.remove(&id);
            }
        }
        let target_cap = self.entries.len().max(1024);
        if self.entries.capacity() > target_cap.saturating_mul(4) {
            self.entries.shrink_to(target_cap);
        }
    }

    fn insert(&mut self, event_id: String, ts: i64, cutoff_ms: i64) {
        self.prune_before(cutoff_ms);
        if let Some((old_ts, old_seq)) = self.entries.remove(&event_id) {
            self.order.remove(&(old_ts, old_seq));
        }
        while self.entries.len() >= MAX_SEEN_EVENTS {
            let Some((&oldest_key, _)) = self.order.first_key_value() else {
                break;
            };
            if let Some(evicted) = self.order.remove(&oldest_key) {
                self.entries.remove(&evicted);
            }
        }
        self.next_seq = self.next_seq.wrapping_add(1);
        let seq = self.next_seq;
        self.entries.insert(event_id.clone(), (ts, seq));
        self.order.insert((ts, seq), event_id);
    }
}

async fn poll_pg_events(
    pool: &sqlx::PgPool,
    registry: &CancellationRegistry,
    shutdown: &Cancellation,
    watermark_ms: &mut i64,
    seen_events: &mut SeenEvents,
) -> Result<(), ()> {
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct SelectorEnvelope {
        version: u8,
        selector: RevocationSelector,
    }
    let scan_from_ms = watermark_ms.saturating_sub(PG_FALLBACK_OVERLAP_MS);
    let mut page_ms = scan_from_ms;
    let mut page_event_id = String::new();
    let mut max_delivered_ms = *watermark_ms;

    // Fix a finite snapshot upper bound before paging so sustained revocation
    // writes cannot trap catch-up in an infinite tail before
    // `mark_authority_healthy()`. Newer events arrive via LISTEN or the next
    // fallback tick (which re-scans with `PG_FALLBACK_OVERLAP_MS`).
    let upper_fut = sqlx::query_as::<_, (i64, String)>(
        "SELECT committed_at, event_id \
         FROM v1_control.revocation_events \
         ORDER BY committed_at DESC, event_id DESC LIMIT 1",
    )
    .fetch_optional(pool);
    let upper_res = tokio::select! {
        biased;
        () = shutdown.cancelled() => return Err(()),
        () = pool_closed(pool) => return Err(()),
        res = tokio::time::timeout(PG_LISTENER_OP_TIMEOUT, upper_fut) => res,
    };
    let Some((upper_ms, upper_event_id)) = (match upper_res {
        Ok(Ok(bound)) => bound,
        Ok(Err(_)) | Err(_) => {
            registry.record_listener_failure();
            return Err(());
        }
    }) else {
        let prune_before = watermark_ms.saturating_sub(PG_FALLBACK_OVERLAP_MS.saturating_mul(2));
        seen_events.prune_before(prune_before);
        return Ok(());
    };

    loop {
        if shutdown.is_cancelled() || registry.is_closed() || pool.is_closed() {
            return Err(());
        }
        let query_fut = sqlx::query_as::<_, (String, String, String, i64, i64)>(
            "SELECT event_id, selector, reason, authority_version, committed_at \
             FROM v1_control.revocation_events \
             WHERE committed_at >= $1 \
               AND (committed_at, event_id) > ($2, $3) \
               AND (committed_at, event_id) <= ($5, $6) \
             ORDER BY committed_at, event_id LIMIT $4",
        )
        .bind(scan_from_ms)
        .bind(page_ms)
        .bind(page_event_id.as_str())
        .bind(PG_POLL_PAGE_LIMIT)
        .bind(upper_ms)
        .bind(upper_event_id.as_str())
        .fetch_all(pool);
        let rows = tokio::select! {
            biased;
            () = shutdown.cancelled() => return Err(()),
            () = pool_closed(pool) => return Err(()),
            res = tokio::time::timeout(PG_LISTENER_OP_TIMEOUT, query_fut) => res,
        };
        let rows = match rows {
            Ok(Ok(rows)) => rows,
            Ok(Err(_)) | Err(_) => {
                registry.record_listener_failure();
                return Err(());
            }
        };
        let row_count = rows.len();
        for (event_id, selector_json, reason_str, version, committed_at) in rows {
            if shutdown.is_cancelled() || registry.is_closed() || pool.is_closed() {
                return Err(());
            }
            page_ms = committed_at;
            page_event_id = event_id.clone();
            let Ok(envelope) = serde_json::from_str::<SelectorEnvelope>(&selector_json) else {
                registry.record_listener_failure();
                return Err(());
            };
            if envelope.version != 1 || !envelope.selector.is_v1() {
                registry.record_listener_failure();
                return Err(());
            }
            let Ok(reason) =
                serde_json::from_value::<RevocationReason>(serde_json::Value::String(reason_str))
            else {
                registry.record_listener_failure();
                return Err(());
            };
            let Ok(authority_version) = AuthorityVersion::try_from(version) else {
                registry.record_listener_failure();
                return Err(());
            };
            if authority_version < 1 {
                registry.record_listener_failure();
                return Err(());
            }
            let Ok(request) = RequestId::parse_v1(&event_id) else {
                registry.record_listener_failure();
                return Err(());
            };
            if seen_events.contains(&event_id) {
                max_delivered_ms = max_delivered_ms.max(committed_at);
                continue;
            }
            let revoke_outcome = tokio::select! {
                biased;
                () = shutdown.cancelled() => return Err(()),
                () = pool_closed(pool) => return Err(()),
                res = registry.revoke(
                    MaintenanceContext {
                        authority: ServiceAuthority::admit(ServicePurpose::Revocation),
                        budget: CallBudget {
                            request,
                            remaining: PG_LISTENER_REVOKE_BUDGET,
                            cancellation: shutdown.clone(),
                        },
                    },
                    envelope.selector,
                    authority_version,
                    reason,
                ) => res,
            };
            if revoke_outcome.is_err() {
                registry.record_listener_failure();
                return Err(());
            }
            let prune_before = max_delivered_ms
                .max(committed_at)
                .saturating_sub(PG_FALLBACK_OVERLAP_MS.saturating_mul(2));
            seen_events.insert(event_id, committed_at, prune_before);
            max_delivered_ms = max_delivered_ms.max(committed_at);
        }
        *watermark_ms = max_delivered_ms;
        let prune_before = watermark_ms.saturating_sub(PG_FALLBACK_OVERLAP_MS.saturating_mul(2));
        seen_events.prune_before(prune_before);
        if (row_count as i64) < PG_POLL_PAGE_LIMIT {
            break;
        }
    }

    Ok(())
}

fn failure(label: &str) -> OperationalFailure {
    OperationalFailure::new(
        ContentDigest::from_bytes(*blake3::hash(label.as_bytes()).as_bytes()),
        CommitEffect::NotCommitted,
        RetryAdvice::Never,
        false,
    )
    .expect("non-retryable operational failure")
}

fn revocation_cancelled() -> PortError {
    PortError::Cancelled(failure("notarium:revocation:cancelled"))
}

fn revocation_deadline() -> PortError {
    PortError::DeadlineExceeded(failure("notarium:revocation:deadline"))
}

fn revocation_unavailable() -> PortError {
    PortError::Unavailable(failure("notarium:revocation:unavailable"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use notarium_core::ids::{AgentRunId, AuthSessionId, PrincipalId, SpaceId};
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn ctx(seed: u8) -> MaintenanceContext {
        MaintenanceContext {
            authority: ServiceAuthority::admit(ServicePurpose::Revocation),
            budget: CallBudget {
                request: RequestId::from_bytes([seed; 16]),
                remaining: Duration::from_secs(5),
                cancellation: Cancellation::default(),
            },
        }
    }

    #[tokio::test]
    async fn monotonic_versions_cancel_older_and_ignore_stale_replays() {
        let registry = CancellationRegistry::new();
        let principal = RevocationSelector::Principal(PrincipalId::from_bytes([1; 16]));

        let old_cancel = Cancellation::default();
        let old_lease = registry
            .register(
                ctx(1),
                vec![VersionedSelector::new(principal.clone(), 1)],
                old_cancel.clone(),
            )
            .await
            .unwrap();
        assert!(registry.is_active(&principal));

        // Revoke at version 2 cancels observed_version=1.
        registry
            .revoke(
                ctx(2),
                principal.clone(),
                2,
                RevocationReason::PermissionChanged,
            )
            .await
            .unwrap();
        assert!(old_cancel.is_cancelled());
        assert!(matches!(old_lease.check(), Err(PortError::Cancelled(_))));
        drop(old_lease);
        assert!(!registry.is_active(&principal));

        // Late registration with stale observed_version=1 fails immediately.
        let stale_cancel = Cancellation::default();
        assert!(matches!(
            registry
                .register(
                    ctx(3),
                    vec![VersionedSelector::new(principal.clone(), 1)],
                    stale_cancel.clone(),
                )
                .await,
            Err(PortError::Cancelled(_))
        ));
        assert!(stale_cancel.is_cancelled());

        // Fresh registration at observed_version=2 is admitted.
        let fresh_cancel = Cancellation::default();
        let fresh_lease = registry
            .register(
                ctx(4),
                vec![VersionedSelector::new(principal.clone(), 2)],
                fresh_cancel.clone(),
            )
            .await
            .unwrap();
        assert!(fresh_lease.check().is_ok());

        // Stale replay at version 2 (or 1) MUST NOT cancel observed_version=2.
        registry
            .revoke(
                ctx(5),
                principal.clone(),
                2,
                RevocationReason::PermissionChanged,
            )
            .await
            .unwrap();
        registry
            .revoke(
                ctx(6),
                principal.clone(),
                1,
                RevocationReason::PermissionChanged,
            )
            .await
            .unwrap();
        assert!(!fresh_cancel.is_cancelled());
        assert!(fresh_lease.check().is_ok());

        // Newer revocation at version 3 cancels observed_version=2.
        registry
            .revoke(ctx(7), principal, 3, RevocationReason::PermissionChanged)
            .await
            .unwrap();
        assert!(fresh_cancel.is_cancelled());
        assert!(matches!(fresh_lease.check(), Err(PortError::Cancelled(_))));
    }

    #[tokio::test]
    async fn subscribers_receive_notices_and_continue_past_first_error() {
        struct FailingSubscriber(AtomicUsize);
        impl RevocationSubscriber for FailingSubscriber {
            fn on_revocation<'a>(
                &'a self,
                _ctx: MaintenanceContext,
                _notice: RevocationNotice,
            ) -> PortFuture<'a, ()> {
                self.0.fetch_add(1, Ordering::SeqCst);
                Box::pin(async { Err(revocation_unavailable()) })
            }
        }
        struct Counter(AtomicUsize);
        impl RevocationSubscriber for Counter {
            fn on_revocation<'a>(
                &'a self,
                _ctx: MaintenanceContext,
                _notice: RevocationNotice,
            ) -> PortFuture<'a, ()> {
                self.0.fetch_add(1, Ordering::SeqCst);
                Box::pin(async { Ok(()) })
            }
        }

        let registry = CancellationRegistry::new();
        let failing = Arc::new(FailingSubscriber(AtomicUsize::new(0)));
        let counter = Arc::new(Counter(AtomicUsize::new(0)));
        registry.subscribe(failing.clone());
        registry.subscribe(counter.clone());

        let call = RevocationSelector::ProviderCall(RequestId::from_bytes([9; 16]));
        let cancel = Cancellation::default();
        let lease = registry
            .register(
                ctx(1),
                vec![VersionedSelector::terminal(call.clone())],
                cancel.clone(),
            )
            .await
            .unwrap();
        assert!(registry.is_active(&call));

        let res = registry
            .revoke(
                ctx(2),
                RevocationSelector::Principal(PrincipalId::from_bytes([2; 16])),
                1,
                RevocationReason::Logout,
            )
            .await;
        assert!(matches!(res, Err(PortError::Unavailable(_))));
        assert_eq!(failing.0.load(Ordering::SeqCst), 1);
        assert_eq!(
            counter.0.load(Ordering::SeqCst),
            1,
            "second subscriber must still run after earlier subscriber error"
        );
        assert!(!cancel.is_cancelled());

        registry.close();
        assert!(cancel.is_cancelled());
        assert!(matches!(lease.check(), Err(PortError::Unavailable(_))));
    }

    #[tokio::test]
    async fn transient_flood_never_evicts_long_lived_and_young_overflow_fails_closed() {
        let registry = CancellationRegistry::with_limits(2, Duration::from_secs(60));
        let principal = RevocationSelector::Principal(PrincipalId::from_bytes([10; 16]));
        let space = SpaceId::from_bytes([11; 16]);

        // Revoke a long-lived principal at version 2.
        registry
            .revoke(
                ctx(1),
                principal.clone(),
                2,
                RevocationReason::PermissionChanged,
            )
            .await
            .unwrap();

        // Flood transient tier well past its 2-entry capacity.
        for i in 0..8u8 {
            let run = RevocationSelector::AgentRun {
                space: space.clone(),
                run: AgentRunId::from_bytes([i; 16]),
            };
            registry
                .revoke(ctx(2), run, 1, RevocationReason::PermissionChanged)
                .await
                .unwrap();
        }

        // Long-lived principal high-water mark MUST still reject stale version 1.
        assert!(matches!(
            registry
                .register(
                    ctx(3),
                    vec![VersionedSelector::new(principal.clone(), 1)],
                    Cancellation::default(),
                )
                .await,
            Err(PortError::Cancelled(_))
        ));
        // Long-lived fresh version 2 is still admissible (transient overflow did
        // not poison the long-lived tier).
        assert!(!registry.is_revoked(&principal, 2));
        assert!(
            registry
                .register(
                    ctx(4),
                    vec![VersionedSelector::new(principal, 2)],
                    Cancellation::default(),
                )
                .await
                .is_ok()
        );

        // Transient tier overflowed with young entries, so new transient
        // registrations and synchronous `is_revoked` checks fail closed rather
        // than allowing an evicted stale snapshot to slip through.
        let session = RevocationSelector::Session(AuthSessionId::from_bytes([99; 16]));
        assert!(registry.is_revoked(&session, 0));
        assert!(matches!(
            registry
                .register(
                    ctx(5),
                    vec![VersionedSelector::terminal(session)],
                    Cancellation::default(),
                )
                .await,
            Err(PortError::Unavailable(_))
        ));
    }

    #[tokio::test]
    async fn authority_loss_cancels_active_leases_and_recovers_when_healthy() {
        let registry = CancellationRegistry::new();
        let principal = RevocationSelector::Principal(PrincipalId::from_bytes([21; 16]));
        let revoked_principal = RevocationSelector::Principal(PrincipalId::from_bytes([22; 16]));
        let cancel = Cancellation::default();
        let lease = registry
            .register(
                ctx(1),
                vec![VersionedSelector::new(principal.clone(), 1)],
                cancel.clone(),
            )
            .await
            .unwrap();
        let revoked_during_outage = registry
            .register(
                ctx(11),
                vec![VersionedSelector::new(revoked_principal.clone(), 1)],
                Cancellation::default(),
            )
            .await
            .unwrap();
        assert!(lease.check().is_ok());
        assert!(revoked_during_outage.check().is_ok());

        registry.mark_authority_lost();
        assert!(cancel.is_cancelled());
        assert!(matches!(lease.check(), Err(PortError::Unavailable(_))));
        assert!(matches!(
            registry
                .register(
                    ctx(2),
                    vec![VersionedSelector::new(principal.clone(), 1)],
                    Cancellation::default(),
                )
                .await,
            Err(PortError::Unavailable(_))
        ));

        // Catch-up delivers a real revocation for the second lease during the outage.
        registry
            .apply_local_revocation(&revoked_principal, 2)
            .unwrap();

        registry.mark_authority_healthy();
        // Pre-outage leases invalidated solely by transient authority loss must
        // keep reporting Unavailable (never Cancelled / AuthenticationFailed).
        assert!(matches!(lease.check(), Err(PortError::Unavailable(_))));
        // A lease genuinely revoked during the outage still reports Cancelled.
        assert!(matches!(
            revoked_during_outage.check(),
            Err(PortError::Cancelled(_))
        ));

        let recovered = registry
            .register(
                ctx(3),
                vec![VersionedSelector::new(principal, 1)],
                Cancellation::default(),
            )
            .await
            .unwrap();
        assert!(recovered.check().is_ok());
    }

    #[tokio::test]
    async fn pg_listener_fails_closed_on_startup_and_on_shutdown_exit() {
        let registry = CancellationRegistry::new();
        let shutdown = Cancellation::default();
        let pool = sqlx::postgres::PgPoolOptions::new()
            .acquire_timeout(Duration::from_millis(50))
            .connect_lazy("postgres://127.0.0.1:1/unused")
            .unwrap();
        let handle = spawn_pg_revocation_listener(pool, registry.clone(), shutdown.clone());
        // Synchronous startup fail-closed guarantee before the task even polls.
        assert!(registry.is_authority_lost());
        // Simulate a healthy post-catch-up state and verify cancelling shutdown
        // marks authority lost on task exit rather than leaving admissions open.
        registry.mark_authority_healthy();
        assert!(!registry.is_authority_lost());
        shutdown.cancel();
        handle.await.unwrap();
        assert!(registry.is_authority_lost());
    }

    #[tokio::test]
    async fn dropped_weak_subscribers_are_pruned_on_revoke() {
        struct NoopSub;
        impl RevocationSubscriber for NoopSub {
            fn on_revocation<'a>(
                &'a self,
                _ctx: MaintenanceContext,
                _notice: RevocationNotice,
            ) -> PortFuture<'a, ()> {
                Box::pin(async { Ok(()) })
            }
        }
        let registry = CancellationRegistry::new();
        for _ in 0..16 {
            let sub: Arc<dyn RevocationSubscriber> = Arc::new(NoopSub);
            registry.subscribe_weak(Arc::downgrade(&sub));
            drop(sub);
        }
        assert!(!registry.inner.subscribers.read().unwrap().is_empty());
        registry
            .revoke(
                ctx(9),
                RevocationSelector::Space(SpaceId::from_bytes([0x55; 16])),
                1,
                RevocationReason::PermissionChanged,
            )
            .await
            .unwrap();
        assert!(
            registry.inner.subscribers.read().unwrap().is_empty(),
            "dead weak subscribers must be pruned on revoke"
        );
    }

    #[tokio::test]
    async fn dead_is_alive_subscribers_are_pruned_on_revoke() {
        use std::sync::atomic::{AtomicBool, Ordering};

        struct ToggleAliveSub(Arc<AtomicBool>);
        impl RevocationSubscriber for ToggleAliveSub {
            fn on_revocation<'a>(
                &'a self,
                _ctx: MaintenanceContext,
                _notice: RevocationNotice,
            ) -> PortFuture<'a, ()> {
                Box::pin(async { Ok(()) })
            }
            fn is_alive(&self) -> bool {
                self.0.load(Ordering::Acquire)
            }
        }
        let registry = CancellationRegistry::new();
        let alive = Arc::new(AtomicBool::new(true));
        let sub: Arc<dyn RevocationSubscriber> = Arc::new(ToggleAliveSub(Arc::clone(&alive)));
        registry.subscribe(Arc::clone(&sub));
        assert_eq!(registry.inner.subscribers.read().unwrap().len(), 1);
        alive.store(false, Ordering::Release);
        registry
            .revoke(
                ctx(10),
                RevocationSelector::Space(SpaceId::from_bytes([0x56; 16])),
                1,
                RevocationReason::PermissionChanged,
            )
            .await
            .unwrap();
        assert!(
            registry.inner.subscribers.read().unwrap().is_empty(),
            "strong subscriber returning is_alive() == false must be pruned on revoke"
        );
    }

    #[test]
    fn seen_events_prunes_by_cutoff_and_enforces_hard_cap() {
        let mut seen = SeenEvents::default();
        for idx in 0..(MAX_SEEN_EVENTS + 32) {
            seen.insert(format!("ev-{idx:06}"), idx as i64, 0);
        }
        assert_eq!(
            seen.entries.len(),
            MAX_SEEN_EVENTS,
            "SeenEvents must enforce MAX_SEEN_EVENTS cap"
        );
        assert_eq!(seen.entries.len(), seen.order.len());
        assert!(
            !seen.contains("ev-000000"),
            "oldest entries must be evicted"
        );
        assert!(seen.contains(&format!("ev-{:06}", MAX_SEEN_EVENTS + 31)));

        seen.prune_before((MAX_SEEN_EVENTS + 16) as i64);
        assert_eq!(seen.entries.len(), 16);
        assert_eq!(seen.order.len(), 16);
        assert!(!seen.contains(&format!("ev-{:06}", MAX_SEEN_EVENTS + 15)));
        assert!(seen.contains(&format!("ev-{:06}", MAX_SEEN_EVENTS + 16)));
    }

    #[tokio::test]
    async fn apply_local_revocation_marks_entry_revoked_synchronously() {
        let registry = CancellationRegistry::new();
        let space = SpaceId::from_bytes([0x57; 16]);
        let cancel = Cancellation::default();
        let lease = registry
            .register_sync(
                &ctx(11),
                vec![VersionedSelector {
                    selector: RevocationSelector::Space(space.clone()),
                    observed_version: 0,
                }],
                cancel,
            )
            .unwrap();
        assert!(lease.check().is_ok());
        // Mark the entry revoked under `self.inner.lock()` BEFORE firing
        // cancellation so `RegistryLease::check()` never slips through the gap.
        registry
            .apply_local_revocation(&RevocationSelector::Space(space), 1)
            .unwrap();
        assert!(
            lease.check().is_err(),
            "RegistryLease::check must observe Entry::revoked after apply_local_revocation"
        );
        assert!(
            registry
                .inner
                .lock()
                .entries
                .values()
                .all(|entry| entry.revoked),
            "apply_local_revocation must set Entry::revoked = true under self.inner"
        );

        // Mutation-sensitive check: `RegistryLease::check()` must fail when
        // `Entry::revoked == true` even BEFORE `cancellation.cancel()` fires.
        let cancel2 = Cancellation::default();
        let lease2 = registry
            .register_sync(
                &ctx(12),
                vec![VersionedSelector {
                    selector: RevocationSelector::Space(SpaceId::from_bytes([0x58; 16])),
                    observed_version: 0,
                }],
                cancel2.clone(),
            )
            .unwrap();
        assert!(lease2.check().is_ok());
        {
            let mut state = registry.inner.lock();
            for entry in state.entries.values_mut() {
                entry.revoked = true;
            }
        }
        assert!(
            !cancel2.is_cancelled(),
            "test setup requires cancel2 to remain uncancelled"
        );
        assert!(
            lease2.check().is_err(),
            "RegistryLease::check must reject Entry::revoked == true even before Cancellation fires"
        );
    }
}
