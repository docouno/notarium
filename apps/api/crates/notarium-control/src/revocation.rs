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
    collections::{BTreeMap, BTreeSet, VecDeque},
    sync::{Arc, Mutex, RwLock},
    time::{Duration, Instant},
};

pub const REVOCATION_PG_CHANNEL: &str = "notarium_revocations";

const MAX_HIGH_WATER: usize = 65_536;
const MAX_REGISTRATION_SELECTORS: usize = 16_384;
const PG_POLL_FALLBACK_INTERVAL: Duration = Duration::from_secs(2);
const PG_RECONNECT_BACKOFF: Duration = Duration::from_millis(500);
const PG_LISTENER_LOOKBACK_MS: i64 = 60_000;
const PG_LISTENER_REVOKE_BUDGET: Duration = Duration::from_secs(10);

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct PgRevocationNotify {
    pub event_id: String,
    pub selector: RevocationSelector,
    pub authority_version: AuthorityVersion,
    pub reason: RevocationReason,
}

#[derive(Clone, Default)]
pub struct CancellationRegistry {
    inner: Arc<RegistryInner>,
}

#[derive(Default)]
struct RegistryInner {
    state: Mutex<RegistryState>,
    subscribers: RwLock<Vec<Arc<dyn RevocationSubscriber>>>,
}

#[derive(Default)]
struct RegistryState {
    closed: bool,
    next_id: u64,
    high_water: BTreeMap<RevocationSelector, AuthorityVersion>,
    high_water_order: VecDeque<RevocationSelector>,
    entries: BTreeMap<u64, Entry>,
    by_selector: BTreeMap<RevocationSelector, BTreeSet<u64>>,
}

struct Entry {
    selectors: BTreeMap<RevocationSelector, AuthorityVersion>,
    cancellation: Cancellation,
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
        if self.closed {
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

    fn record_high_water(
        &mut self,
        selector: &RevocationSelector,
        authority_version: AuthorityVersion,
    ) {
        if let Some(existing) = self.high_water.get_mut(selector) {
            if authority_version > *existing {
                *existing = authority_version;
            }
            return;
        }
        self.high_water.insert(selector.clone(), authority_version);
        self.high_water_order.push_back(selector.clone());
        while self.high_water_order.len() > MAX_HIGH_WATER {
            if let Some(oldest) = self.high_water_order.pop_front() {
                self.high_water.remove(&oldest);
            }
        }
    }
}

impl CancellationRegistry {
    pub fn new() -> Self {
        Self::default()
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

    pub fn is_closed(&self) -> bool {
        self.inner.lock().closed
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
        if selectors.is_empty() {
            return Err(DomainError::validation(ValidationReason::InvalidAuthority).into());
        }
        let mut deduped = BTreeMap::new();
        for item in selectors {
            deduped
                .entry(item.selector)
                .and_modify(|existing: &mut AuthorityVersion| {
                    *existing = (*existing).min(item.observed_version);
                })
                .or_insert(item.observed_version);
        }
        if deduped.len() > MAX_REGISTRATION_SELECTORS {
            return Err(DomainError::validation(ValidationReason::BudgetExceeded).into());
        }
        let mut stale = false;
        let lease = {
            let mut state = self.inner.lock();
            state.ensure_open()?;
            for (selector, observed) in &deduped {
                if state
                    .high_water
                    .get(selector)
                    .is_some_and(|&revoked| *observed < revoked)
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
        let state = self.inner.lock();
        state.closed
            || state
                .high_water
                .get(selector)
                .is_some_and(|&revoked| observed_version < revoked)
    }

    fn apply_local_revocation(
        &self,
        selector: &RevocationSelector,
        authority_version: AuthorityVersion,
    ) -> Result<(), PortError> {
        let to_cancel = {
            let mut state = self.inner.lock();
            state.ensure_open()?;
            state.record_high_water(selector, authority_version);
            let mut matched = Vec::new();
            if let Some(ids) = state.by_selector.get(selector) {
                for id in ids {
                    if let Some(entry) = state.entries.get(id)
                        && entry
                            .selectors
                            .get(selector)
                            .is_some_and(|&observed| observed < authority_version)
                    {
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
        self.inner.lock().ensure_open()?;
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
            let subscribers = self
                .inner
                .subscribers
                .read()
                .unwrap_or_else(|err| err.into_inner())
                .clone();
            if subscribers.is_empty() {
                return Ok(());
            }
            let notice = RevocationNotice {
                selector,
                authority_version,
                reason,
            };
            for subscriber in subscribers {
                if ctx.budget.cancellation.is_cancelled() {
                    return Err(revocation_cancelled());
                }
                let remaining = deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    return Err(revocation_deadline());
                }
                let child = MaintenanceContext {
                    authority: ServiceAuthority::admit(ServicePurpose::Revocation),
                    budget: CallBudget {
                        request: ctx.budget.request.clone(),
                        remaining,
                        cancellation: ctx.budget.cancellation.clone(),
                    },
                };
                subscriber.on_revocation(child, notice.clone()).await?;
            }
            Ok(())
        })
    }

    fn subscribe(&self, subscriber: Arc<dyn RevocationSubscriber>) {
        self.inner
            .subscribers
            .write()
            .unwrap_or_else(|err| err.into_inner())
            .push(subscriber);
    }
}

/// Propagate committed PostgreSQL `revocation_events` across service pods via
/// `LISTEN notarium_revocations` with a 2-second fallback poll on reconnect or
/// missed notifications.
pub fn spawn_pg_revocation_listener(
    pool: sqlx::PgPool,
    registry: CancellationRegistry,
    shutdown: Cancellation,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let now_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
            .unwrap_or(0);
        let mut since_ms = now_ms.saturating_sub(PG_LISTENER_LOOKBACK_MS);
        let mut last_event_id = String::new();
        while !shutdown.is_cancelled() && !registry.is_closed() {
            let mut listener = match sqlx::postgres::PgListener::connect_with(&pool).await {
                Ok(listener) => listener,
                Err(_) => {
                    poll_pg_events(
                        &pool,
                        &registry,
                        &shutdown,
                        &mut since_ms,
                        &mut last_event_id,
                    )
                    .await;
                    tokio::select! {
                        biased;
                        () = shutdown.cancelled() => break,
                        () = tokio::time::sleep(PG_RECONNECT_BACKOFF) => continue,
                    }
                }
            };
            if listener.listen(REVOCATION_PG_CHANNEL).await.is_err() {
                tokio::select! {
                    biased;
                    () = shutdown.cancelled() => break,
                    () = tokio::time::sleep(PG_RECONNECT_BACKOFF) => continue,
                }
            }
            poll_pg_events(
                &pool,
                &registry,
                &shutdown,
                &mut since_ms,
                &mut last_event_id,
            )
            .await;
            let mut fallback = tokio::time::interval(PG_POLL_FALLBACK_INTERVAL);
            fallback.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            loop {
                tokio::select! {
                    biased;
                    () = shutdown.cancelled() => return,
                    _ = fallback.tick() => {
                        if registry.is_closed() {
                            return;
                        }
                        poll_pg_events(
                            &pool,
                            &registry,
                            &shutdown,
                            &mut since_ms,
                            &mut last_event_id,
                        )
                        .await;
                    }
                    received = listener.recv() => {
                        match received {
                            Ok(notification) => {
                                if let Ok(payload) = serde_json::from_str::<PgRevocationNotify>(notification.payload()) {
                                    let request = RequestId::parse(&payload.event_id)
                                        .unwrap_or_else(|_| RequestId::from_bytes([0; 16]));
                                    let _ = registry
                                        .revoke(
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
                                        )
                                        .await;
                                }
                            }
                            Err(_) => break,
                        }
                    }
                }
            }
        }
    })
}

async fn poll_pg_events(
    pool: &sqlx::PgPool,
    registry: &CancellationRegistry,
    shutdown: &Cancellation,
    since_ms: &mut i64,
    last_event_id: &mut String,
) {
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct SelectorEnvelope {
        version: u8,
        selector: RevocationSelector,
    }
    let rows = sqlx::query_as::<_, (String, String, String, i64, i64)>(
        "SELECT event_id, selector, reason, authority_version, committed_at \
         FROM v1_control.revocation_events \
         WHERE (committed_at, event_id) > ($1, $2) \
         ORDER BY committed_at, event_id LIMIT 200",
    )
    .bind(*since_ms)
    .bind(last_event_id.as_str())
    .fetch_all(pool)
    .await;
    let Ok(rows) = rows else {
        return;
    };
    for (event_id, selector_json, reason_str, version, committed_at) in rows {
        if shutdown.is_cancelled() || registry.is_closed() {
            return;
        }
        *since_ms = committed_at;
        *last_event_id = event_id.clone();
        let Ok(envelope) = serde_json::from_str::<SelectorEnvelope>(&selector_json) else {
            continue;
        };
        if envelope.version != 1 {
            continue;
        }
        let Ok(reason) =
            serde_json::from_value::<RevocationReason>(serde_json::Value::String(reason_str))
        else {
            continue;
        };
        let Ok(authority_version) = AuthorityVersion::try_from(version) else {
            continue;
        };
        let request =
            RequestId::parse(&event_id).unwrap_or_else(|_| RequestId::from_bytes([0; 16]));
        let _ = registry
            .revoke(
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
            )
            .await;
    }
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
    use notarium_core::ids::PrincipalId;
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
    async fn subscribers_receive_notices_and_close_cancels_all() {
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
        let counter = Arc::new(Counter(AtomicUsize::new(0)));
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

        registry
            .revoke(
                ctx(2),
                RevocationSelector::Principal(PrincipalId::from_bytes([2; 16])),
                1,
                RevocationReason::Logout,
            )
            .await
            .unwrap();
        assert_eq!(counter.0.load(Ordering::SeqCst), 1);
        assert!(!cancel.is_cancelled());

        registry.close();
        assert!(cancel.is_cancelled());
        assert!(matches!(lease.check(), Err(PortError::Unavailable(_))));
    }
}
