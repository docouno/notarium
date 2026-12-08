//! Agents-local run tracking, pending chat credentials, and thread redaction
//! coordination layered on top of `notarium_control::CancellationRegistry`.
use notarium_control::CancellationRegistry;
use notarium_core::{
    DomainError,
    auth::{EngineAuthContext, PrincipalKind},
    error::{CommitEffect, OperationalFailure, PortError, RetryAdvice, ValidationReason},
    ids::*,
    model::HistoryScope,
    ports::{
        AuthorityVersion, CallBudget, Cancellation, FinishChatRunOutcome, MaintenanceContext,
        PortFuture, ProviderSelection, ReclaimChatRunOutcome, RevocationLease, RevocationNotice,
        RevocationReason, RevocationSelector, RevocationSubscriber, ServiceAuthority,
        ServicePurpose, SessionRevocationPort, VersionedSelector,
    },
    receipt::CommandIdentity,
};
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{Arc, Mutex, Weak},
    time::Duration,
};
use tokio::{sync::watch, time::Instant};

use crate::chats::ChatRunOptions;

type RegistrationId = u64;
const MAX_PENDING_CREDENTIALS: usize = 4096;
const PENDING_CREDENTIAL_TTL: Duration = Duration::from_secs(90 * 60);
const DRAIN_POLL_INTERVAL: Duration = Duration::from_millis(5);

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct RedactionWatermark {
    pub seq: SpaceSeq,
    pub leaf: Option<ThreadEntrySeq>,
    pub revision: RevisionId,
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub(crate) struct ThreadRedactionState {
    pub pending: usize,
    pub generation: u64,
    /// Latest redaction generation that finished with `discard = true` and NO
    /// proven post-redaction `SpaceSeq` watermark (for example, an uncertain
    /// `CommitEffect::Unknown` redaction whose follow-up probe could not confirm
    /// a revision advance). Streams whose `base_redaction_gen < unbounded_generation`
    /// must fail closed even if `watermark` still holds an earlier redaction's seq.
    pub unbounded_generation: u64,
    pub watermark: Option<RedactionWatermark>,
}

#[derive(Clone)]
pub struct RevocationHub {
    registry: CancellationRegistry,
    inner: Arc<Inner>,
}

struct Inner {
    state: Mutex<State>,
    changed: watch::Sender<()>,
    /// Held strongly for this hub's lifetime so the weak callback registered
    /// on `CancellationRegistry` is automatically pruned once the hub drops.
    _cleanup_subscriber: Arc<dyn RevocationSubscriber>,
}

#[derive(Default)]
struct State {
    closed: bool,
    next: RegistrationId,
    runs: BTreeMap<AgentRunId, LocalRun>,
    stopping_runs: BTreeMap<(SpaceId, AgentRunId), usize>,
    pending: BTreeMap<PendingCredentialKey, PendingCredential>,
    thread_redactions:
        BTreeMap<(HistoryScope, ChatThreadId), Weak<watch::Sender<ThreadRedactionState>>>,
}

struct LocalRun {
    space: SpaceId,
    cancellation: Cancellation,
    thread: Option<(HistoryScope, ChatThreadId)>,
    thread_cut: Option<SpaceSeq>,
    run_owner: (PrincipalId, bool),
    leases: Vec<Arc<dyn RevocationLease>>,
}

#[derive(Clone, Debug, Eq, PartialEq, Ord, PartialOrd)]
pub(crate) struct PendingCredentialKey {
    pub(crate) scope: HistoryScope,
    pub(crate) thread: ChatThreadId,
    pub(crate) input: PendingInputId,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum PendingStage {
    /// Registered before `publish_input` completes (`submitters > 0`).
    /// Never retired by queue reconciliation.
    InFlight,
    /// `publish_input` returned `Err(CommitEffect::Unknown)` and has not yet been
    /// observed in `chat_pending_inputs`. Protected from queue reconciliation (it may
    /// still be in flight or may have committed `Appended`); auto-promoted to `Queued`
    /// once observed in `list_pending_chat_inputs` or `lookup_user_chat_input`.
    UnknownCommit,
    /// Durably proven to exist in `chat_pending_inputs` with a monotonic watermark
    /// allocated strictly after DB visibility. Eligible for thread-level retirement
    /// once `settled_seq <= through_seq` and the input is absent from live pending rows.
    Queued { settled_seq: RegistrationId },
    /// Committed as `Appended` (directly or via `ConsumedPending::Appended` handoff).
    /// Protected from queue reconciliation while run-launch handoff is active.
    AppendedHandoff,
}

/// Store the durable enqueue fingerprint alongside the credential. The same
/// input ID cannot be rebound to a new sender or credentials during replay.
#[derive(Clone)]
pub(crate) struct PendingCredential {
    auth: EngineAuthContext,
    options: ChatRunOptions,
    cancellation: Cancellation,
    lease: Arc<dyn RevocationLease>,
    pub(crate) handoff: Arc<tokio::sync::Mutex<()>>,
    registration: RegistrationId,
    registered_at: Instant,
    command_key: CommandKey,
    command_hash: ContentDigest,
    submitters: usize,
    stage: PendingStage,
}

impl PendingCredential {
    pub(crate) fn auth(&self) -> &EngineAuthContext {
        &self.auth
    }

    pub(crate) fn cancellation(&self) -> &Cancellation {
        &self.cancellation
    }

    pub(crate) fn options(&self) -> &ChatRunOptions {
        &self.options
    }
}

/// A failed new enqueue may remove only the entry it installed. The supervisor
/// serializes admissions for one thread and retains the credential if commit
/// status is unknown. Successful consume or dismissal removes by stable key.
pub(crate) struct PendingRegistration {
    key: PendingCredentialKey,
    id: RegistrationId,
}

struct PendingCleanupSubscriber(Weak<Inner>);

impl RevocationSubscriber for PendingCleanupSubscriber {
    fn on_revocation<'a>(
        &'a self,
        _ctx: MaintenanceContext,
        _notice: RevocationNotice,
    ) -> PortFuture<'a, ()> {
        if let Some(inner) = self.0.upgrade() {
            inner
                .lock()
                .pending
                .retain(|_, entry| !entry.cancellation.is_cancelled());
        }
        Box::pin(async { Ok(()) })
    }
}

impl State {
    fn ensure_open(&self) -> Result<(), PortError> {
        if self.closed {
            return Err(revocation_unavailable());
        }
        Ok(())
    }

    fn allocate(&mut self) -> Result<RegistrationId, PortError> {
        self.next = self
            .next
            .checked_add(1)
            .ok_or_else(revocation_unavailable)?;
        Ok(self.next)
    }

    fn sweep_expired_pending(&mut self, now: Instant) -> Vec<Cancellation> {
        let mut expired = Vec::new();
        let active_threads: BTreeSet<(&HistoryScope, &ChatThreadId)> = self
            .runs
            .values()
            .filter_map(|run| run.thread.as_ref().map(|(scope, thread)| (scope, thread)))
            .collect();
        self.pending.retain(|key, entry| {
            let live_handoff = entry.handoff.try_lock().is_err();
            let active_thread = active_threads.contains(&(&key.scope, &key.thread));
            if entry.cancellation.is_cancelled()
                || (entry.submitters == 0
                    && !live_handoff
                    && !active_thread
                    && now.saturating_duration_since(entry.registered_at) >= PENDING_CREDENTIAL_TTL)
            {
                expired.push(entry.cancellation.clone());
                false
            } else {
                true
            }
        });
        expired
    }
}

impl Inner {
    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|error| error.into_inner())
    }

    fn notify(&self) {
        self.changed.send_replace(());
    }
}

impl RevocationHub {
    /// Process-local revocation coordinator backed by a fresh `CancellationRegistry`.
    pub fn new_local() -> Self {
        Self::from_registry(CancellationRegistry::new())
    }

    /// Share an existing `CancellationRegistry` (for example one connected to
    /// PostgreSQL `LISTEN/NOTIFY` across service pods).
    pub fn from_registry(registry: CancellationRegistry) -> Self {
        let (changed, _) = watch::channel(());
        let inner = Arc::new_cyclic(|weak| {
            let subscriber: Arc<dyn RevocationSubscriber> =
                Arc::new(PendingCleanupSubscriber(weak.clone()));
            registry.subscribe_weak(Arc::downgrade(&subscriber));
            Inner {
                state: Mutex::new(State::default()),
                changed,
                _cleanup_subscriber: subscriber,
            }
        });
        Self { registry, inner }
    }

    pub fn registry(&self) -> &CancellationRegistry {
        &self.registry
    }

    /// Loss of local owner or shutdown is permanent for this hub generation.
    pub fn close(&self) {
        self.registry.close();
        let cancellations = {
            let mut state = self.inner.lock();
            state.closed = true;
            let mut all: Vec<Cancellation> = state
                .runs
                .values()
                .map(|run| run.cancellation.clone())
                .collect();
            for (_, entry) in std::mem::take(&mut state.pending) {
                all.push(entry.cancellation);
            }
            all
        };
        cancel_all(cancellations);
        self.inner.notify();
    }

    #[cfg(test)]
    pub(crate) fn register_run(
        &self,
        ctx: MaintenanceContext,
        auth: &EngineAuthContext,
        selection: Option<&ProviderSelection>,
        cancellation: Cancellation,
    ) -> Result<RunRevocationLease, PortError> {
        self.register_run_with_sender(ctx, auth, selection, cancellation, None, None)
    }

    pub(crate) fn register_run_with_sender(
        &self,
        ctx: MaintenanceContext,
        auth: &EngineAuthContext,
        selection: Option<&ProviderSelection>,
        cancellation: Cancellation,
        thread: Option<(HistoryScope, ChatThreadId)>,
        sender: Option<(&PendingCredentialKey, &PendingCredential)>,
    ) -> Result<RunRevocationLease, PortError> {
        let run = match auth.kind() {
            PrincipalKind::AgentRun(run) | PrincipalKind::Keeper(run) => run,
            _ => return Err(invalid(ValidationReason::InvalidAuthority)),
        };
        let primary = auth
            .pinned_write_space()
            .ok_or_else(|| invalid(ValidationReason::ScopeMismatch))?;
        let mut selectors = auth.selectors_for_revocation(auth.spaces().keys())?;
        if !auth.spaces().contains_key(primary) {
            return Err(invalid(ValidationReason::ScopeMismatch));
        }
        if let Some(selection) = selection {
            selectors.extend(selection.revocation_scope.selectors(&selection.provider));
        }
        if cancellation.is_cancelled() {
            return Err(cancelled());
        }
        let reg_lease = self
            .registry
            .register_sync(&ctx, selectors, cancellation.clone())?;
        let mut state = self.inner.lock();
        state.ensure_open()?;
        // A regrant must never revive a revoked input. Validate its original
        // registration and publish the run under the same lock.
        if let Some((key, sender)) = sender
            && state.pending.get(key).is_none_or(|entry| {
                entry.registration != sender.registration
                    || entry.cancellation.is_cancelled()
                    || entry.lease.check().is_err()
            })
        {
            return Err(cancelled());
        }
        if state
            .stopping_runs
            .contains_key(&(primary.clone(), run.clone()))
            || state.runs.contains_key(run)
        {
            return Err(revocation_unavailable());
        }
        let shared_group = matches!(auth.kind(), PrincipalKind::AgentRun(_))
            && auth.chat_audience() == Some(notarium_core::auth::ChatAudience::Shared);
        state.runs.insert(
            run.clone(),
            LocalRun {
                space: primary.clone(),
                cancellation: cancellation.clone(),
                thread,
                thread_cut: None,
                run_owner: (auth.principal().clone(), shared_group),
                leases: vec![Arc::from(reg_lease)],
            },
        );
        Ok(RunRevocationLease {
            hub: self.clone(),
            run: run.clone(),
            cancellation,
        })
    }

    /// Close the viewer's stream when their own credential or membership is
    /// revoked, even when the run belongs to a different principal.
    pub fn register_viewer(
        &self,
        ctx: MaintenanceContext,
        auth: &EngineAuthContext,
        space: &SpaceId,
        cancellation: Cancellation,
    ) -> Result<ViewerRevocationLease, PortError> {
        if !auth.is_external_principal() {
            return Err(invalid(ValidationReason::InvalidAuthority));
        }
        let selectors = auth.selectors_for_revocation([space])?;
        let lease = self.registry.register_sync(&ctx, selectors, cancellation)?;
        Ok(ViewerRevocationLease(lease))
    }

    /// A run chooses a provider after the durable claim. Register that provider's
    /// selectors on the run's cancellation token before dispatch.
    pub(crate) fn bind_run_provider(
        &self,
        lease: &RunRevocationLease,
        selection: &ProviderSelection,
    ) -> Result<(), PortError> {
        if !Arc::ptr_eq(&self.inner, &lease.hub.inner) {
            return Err(invalid(ValidationReason::InvalidAuthority));
        }
        lease.check()?;
        let selectors = selection.revocation_scope.selectors(&selection.provider);
        let ctx = MaintenanceContext {
            authority: ServiceAuthority::admit(ServicePurpose::Revocation),
            budget: CallBudget {
                request: RequestId::from_bytes([0; 16]),
                remaining: Duration::from_secs(5),
                cancellation: lease.cancellation.clone(),
            },
        };
        let provider_lease =
            self.registry
                .register_sync(&ctx, selectors, lease.cancellation.clone())?;
        let leases = {
            let mut state = self.inner.lock();
            state.ensure_open()?;
            let entry = state
                .runs
                .get_mut(&lease.run)
                .ok_or_else(revocation_unavailable)?;
            entry.leases.push(Arc::from(provider_lease));
            entry.leases.clone()
        };
        for item in leases {
            item.check()?;
        }
        if lease.cancellation.is_cancelled() {
            return Err(cancelled());
        }
        Ok(())
    }

    /// Returns true if `run` is currently registered as live in this hub or
    /// still active in the backing `CancellationRegistry`.
    pub(crate) fn is_run_live(&self, space: &SpaceId, run: &AgentRunId) -> bool {
        let local_live = {
            let state = self.inner.lock();
            state.runs.contains_key(run)
        };
        local_live
            || self.registry.is_active(&RevocationSelector::AgentRun {
                space: space.clone(),
                run: run.clone(),
            })
    }

    #[cfg(feature = "test-support")]
    pub fn pending_credential_count(&self) -> usize {
        self.inner.lock().pending.len()
    }

    pub(crate) fn register_pending(
        &self,
        ctx: MaintenanceContext,
        key: PendingCredentialKey,
        auth: EngineAuthContext,
        identity: &CommandIdentity,
        options: ChatRunOptions,
    ) -> Result<PendingRegistration, PortError> {
        key.scope.check(&identity.scope)?;
        if auth.principal() != &identity.actor {
            return Err(invalid(ValidationReason::InvalidAuthority));
        }
        if !auth.is_external_principal() {
            return Err(invalid(ValidationReason::InvalidAuthority));
        }
        let selectors = auth.selectors_for_revocation(std::iter::once(&key.scope.space_id))?;
        let pending_cancel = Cancellation::default();
        let reg_lease = self
            .registry
            .register_sync(&ctx, selectors, pending_cancel.clone())?;
        let now = Instant::now();
        let (expired, result) = {
            let mut state = self.inner.lock();
            state.ensure_open()?;
            let expired = state.sweep_expired_pending(now);
            let outcome = if let Some(existing) = state.pending.get_mut(&key) {
                if (auth.taint().bits() & !existing.auth.taint().bits()) != 0 {
                    Err(DomainError::CrossSpaceTainted.into())
                } else if existing.command_key != identity.key
                    || existing.command_hash != identity.hash
                    || existing.options != options
                    || existing.auth.principal() != auth.principal()
                    || existing.auth.grant() != auth.grant()
                    || existing.auth.credential() != auth.credential()
                    || existing.auth.spaces() != auth.spaces()
                    || existing.auth.instance_space() != auth.instance_space()
                    || existing.auth.human_management() != auth.human_management()
                    || existing.auth.ability_write() != auth.ability_write()
                    || existing.auth.bearer_scope() != auth.bearer_scope()
                {
                    Err(DomainError::IdempotencyKeyReused.into())
                } else {
                    existing.submitters = existing.submitters.saturating_add(1);
                    Ok(PendingRegistration {
                        key,
                        id: existing.registration,
                    })
                }
            } else if state.pending.len() >= MAX_PENDING_CREDENTIALS {
                Err(invalid(ValidationReason::BudgetExceeded))
            } else {
                let registration = state.allocate()?;
                state.pending.insert(
                    key.clone(),
                    PendingCredential {
                        auth,
                        options,
                        cancellation: pending_cancel,
                        lease: Arc::from(reg_lease),
                        command_key: identity.key.clone(),
                        command_hash: identity.hash,
                        registration,
                        registered_at: now,
                        handoff: Arc::default(),
                        submitters: 1,
                        stage: PendingStage::InFlight,
                    },
                );
                Ok(PendingRegistration {
                    key,
                    id: registration,
                })
            };
            (expired, outcome)
        };
        cancel_all(expired);
        result
    }

    pub(crate) fn pending(&self, key: &PendingCredentialKey) -> Option<PendingCredential> {
        self.inner
            .lock()
            .pending
            .get(key)
            .filter(|entry| !entry.cancellation.is_cancelled())
            .cloned()
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn has_pending(
        &self,
        scope: &HistoryScope,
        thread: &ChatThreadId,
        input: &PendingInputId,
    ) -> bool {
        self.inner
            .lock()
            .pending
            .get(&PendingCredentialKey {
                scope: scope.clone(),
                thread: thread.clone(),
                input: input.clone(),
            })
            .is_some_and(|entry| !entry.cancellation.is_cancelled())
    }

    pub(crate) fn finish_pending(&self, key: &PendingCredentialKey) {
        self.remove_pending_when(key, |_| true);
    }

    pub(crate) fn pending_submission(
        &self,
        key: &PendingCredentialKey,
        identity: &CommandIdentity,
        auth: &EngineAuthContext,
    ) -> Option<PendingCredential> {
        self.pending(key).filter(|entry| {
            key.scope == identity.scope
                && entry.auth.principal() == &identity.actor
                && entry.command_key == identity.key
                && entry.command_hash == identity.hash
                && entry.auth.credential() == auth.credential()
                && entry.auth.grant() == auth.grant()
        })
    }

    /// Recheck the registration after acquiring its handoff lock. Concurrent
    /// receipt readers and revocation can settle it while the caller waits.
    pub(crate) fn submission_live(
        &self,
        key: &PendingCredentialKey,
        selected: &PendingCredential,
    ) -> Result<bool, PortError> {
        let state = self.inner.lock();
        let Some(entry) = state.pending.get(key) else {
            return Ok(false);
        };
        if entry.registration != selected.registration {
            return Ok(false);
        }
        state.ensure_open()?;
        if entry.cancellation.is_cancelled() || entry.lease.check().is_err() {
            return Ok(false);
        }
        Ok(true)
    }

    pub(crate) fn finish_submission(
        &self,
        key: &PendingCredentialKey,
        selected: &PendingCredential,
    ) {
        self.remove_pending_when(key, |entry| entry.registration == selected.registration);
    }

    pub(crate) fn finish_registered_pending(&self, registration: PendingRegistration) {
        let removed = {
            let mut state = self.inner.lock();
            if let Some(entry) = state.pending.get_mut(&registration.key)
                && entry.registration == registration.id
            {
                entry.submitters = entry.submitters.saturating_sub(1);
                if entry.submitters == 0 && entry.stage == PendingStage::InFlight {
                    state.pending.remove(&registration.key)
                } else {
                    None
                }
            } else {
                None
            }
        };
        if let Some(entry) = removed {
            entry.cancellation.cancel();
        }
    }

    pub(crate) fn mark_pending_queued(&self, registration: PendingRegistration) {
        let mut state = self.inner.lock();
        let should_promote = state.pending.get(&registration.key).is_some_and(|entry| {
            entry.registration == registration.id
                && matches!(
                    entry.stage,
                    PendingStage::InFlight | PendingStage::UnknownCommit
                )
        });
        let settled_seq = if should_promote {
            state.allocate().ok()
        } else {
            None
        };
        if let Some(entry) = state.pending.get_mut(&registration.key)
            && entry.registration == registration.id
        {
            entry.submitters = entry.submitters.saturating_sub(1);
            if should_promote {
                entry.stage = match settled_seq {
                    Some(seq) => PendingStage::Queued { settled_seq: seq },
                    None => PendingStage::UnknownCommit,
                };
            }
        }
    }

    pub(crate) fn mark_pending_appended(&self, registration: PendingRegistration) {
        let mut state = self.inner.lock();
        if let Some(entry) = state.pending.get_mut(&registration.key)
            && entry.registration == registration.id
        {
            entry.submitters = entry.submitters.saturating_sub(1);
            if matches!(
                entry.stage,
                PendingStage::InFlight | PendingStage::UnknownCommit
            ) {
                entry.stage = PendingStage::AppendedHandoff;
            }
        }
    }

    pub(crate) fn mark_pending_unknown(&self, registration: PendingRegistration) {
        let mut state = self.inner.lock();
        if let Some(entry) = state.pending.get_mut(&registration.key)
            && entry.registration == registration.id
        {
            entry.submitters = entry.submitters.saturating_sub(1);
            if entry.stage == PendingStage::InFlight {
                entry.stage = PendingStage::UnknownCommit;
            }
        }
    }

    pub(crate) fn mark_pending_appended_by_key(&self, key: &PendingCredentialKey) {
        let mut state = self.inner.lock();
        if let Some(entry) = state.pending.get_mut(key) {
            entry.stage = PendingStage::AppendedHandoff;
        }
    }

    pub(crate) fn promote_replayed_queued(
        &self,
        key: &PendingCredentialKey,
        identity: &CommandIdentity,
    ) {
        let mut state = self.inner.lock();
        let should_promote = state.pending.get(key).is_some_and(|entry| {
            entry.command_key == identity.key
                && entry.command_hash == identity.hash
                && matches!(
                    entry.stage,
                    PendingStage::InFlight | PendingStage::UnknownCommit
                )
        });
        if should_promote
            && let Ok(settled_seq) = state.allocate()
            && let Some(entry) = state.pending.get_mut(key)
        {
            entry.stage = PendingStage::Queued { settled_seq };
        }
    }

    pub(crate) fn promote_replayed_appended(
        &self,
        key: &PendingCredentialKey,
        identity: &CommandIdentity,
    ) {
        let mut state = self.inner.lock();
        if let Some(entry) = state.pending.get_mut(key)
            && entry.command_key == identity.key
            && entry.command_hash == identity.hash
            && matches!(
                entry.stage,
                PendingStage::InFlight | PendingStage::UnknownCommit
            )
        {
            entry.stage = PendingStage::AppendedHandoff;
        }
    }

    pub(crate) fn pending_watermark(&self) -> RegistrationId {
        self.inner.lock().next
    }

    /// Reconcile local `PendingCredential` entries for `(scope, thread)` against a
    /// canonical `list_pending_chat_inputs` snapshot whose query began strictly after
    /// `through_seq` was captured via `pending_watermark()`.
    pub(crate) fn reconcile_thread_pending(
        &self,
        scope: &HistoryScope,
        thread: &ChatThreadId,
        live_inputs: &BTreeSet<PendingInputId>,
        through_seq: RegistrationId,
    ) {
        let to_cancel = {
            let mut state = self.inner.lock();
            let promote_keys: Vec<PendingCredentialKey> = state
                .pending
                .iter()
                .filter(|(key, entry)| {
                    key.scope == *scope
                        && key.thread == *thread
                        && entry.stage == PendingStage::UnknownCommit
                        && live_inputs.contains(&key.input)
                })
                .map(|(key, _)| key.clone())
                .collect();
            for key in promote_keys {
                if let Ok(settled_seq) = state.allocate()
                    && let Some(entry) = state.pending.get_mut(&key)
                {
                    entry.stage = PendingStage::Queued { settled_seq };
                }
            }
            let mut cancelled = Vec::new();
            state.pending.retain(|key, entry| {
                if key.scope == *scope
                    && key.thread == *thread
                    && let PendingStage::Queued { settled_seq } = entry.stage
                    && settled_seq <= through_seq
                    && !live_inputs.contains(&key.input)
                {
                    cancelled.push(entry.cancellation.clone());
                    false
                } else {
                    true
                }
            });
            cancelled
        };
        cancel_all(to_cancel);
    }

    /// Retire pending credentials proved dead by a canonical `finish_run_if_queue_empty` /
    /// `recover_active_run` / `reclaim_local_abandoned_run` result whose query began
    /// strictly after `through_seq` was captured via `pending_watermark()`.
    pub(crate) fn settle_reclaimed_pending(
        &self,
        scope: &HistoryScope,
        thread: &ChatThreadId,
        reclaimed: &ReclaimChatRunOutcome,
        through_seq: RegistrationId,
    ) {
        if !matches!(
            reclaimed.outcome,
            FinishChatRunOutcome::Cleared | FinishChatRunOutcome::Changed
        ) {
            return;
        }
        let to_cancel = {
            let mut state = self.inner.lock();
            let mut cancelled = Vec::new();
            for input in &reclaimed.cancelled_inputs {
                let key = PendingCredentialKey {
                    scope: scope.clone(),
                    thread: thread.clone(),
                    input: input.clone(),
                };
                if let Some(entry) = state.pending.remove(&key) {
                    cancelled.push(entry.cancellation);
                }
            }
            if reclaimed.outcome == FinishChatRunOutcome::Cleared {
                state.pending.retain(|key, entry| {
                    if key.scope == *scope
                        && key.thread == *thread
                        && let PendingStage::Queued { settled_seq } = entry.stage
                        && settled_seq <= through_seq
                    {
                        cancelled.push(entry.cancellation.clone());
                        false
                    } else {
                        true
                    }
                });
            }
            cancelled
        };
        cancel_all(to_cancel);
    }

    fn remove_pending_when(
        &self,
        key: &PendingCredentialKey,
        matches: impl FnOnce(&PendingCredential) -> bool,
    ) {
        let removed = {
            let mut state = self.inner.lock();
            if state.pending.get(key).is_some_and(matches) {
                state.pending.remove(key)
            } else {
                None
            }
        };
        if let Some(entry) = removed {
            entry.cancellation.cancel();
        }
    }

    pub(crate) fn rollback_pending(&self, registration: PendingRegistration) {
        let removed = {
            let mut state = self.inner.lock();
            if let Some(entry) = state.pending.get_mut(&registration.key)
                && entry.registration == registration.id
            {
                entry.submitters = entry.submitters.saturating_sub(1);
                if entry.submitters == 0 && entry.stage == PendingStage::InFlight {
                    state.pending.remove(&registration.key)
                } else {
                    None
                }
            } else {
                None
            }
        };
        if let Some(entry) = removed {
            entry.cancellation.cancel();
        }
    }

    pub(crate) fn thread_redaction_signal(
        &self,
        scope: HistoryScope,
        thread: ChatThreadId,
    ) -> Arc<watch::Sender<ThreadRedactionState>> {
        let mut state = self.inner.lock();
        let prune_threshold = state.runs.len().saturating_mul(2).max(16);
        if state.thread_redactions.len() > prune_threshold {
            state
                .thread_redactions
                .retain(|_, existing| existing.strong_count() > 0);
        }
        let key = (scope, thread);
        if let Some(existing) = state.thread_redactions.get(&key).and_then(Weak::upgrade) {
            return existing;
        }
        let (sender, _receiver) = watch::channel(ThreadRedactionState::default());
        let signal = Arc::new(sender);
        state.thread_redactions.insert(key, Arc::downgrade(&signal));
        signal
    }

    pub(crate) fn begin_thread_redaction(
        &self,
        scope: &HistoryScope,
        thread: &ChatThreadId,
    ) -> ThreadRedactionGuard {
        let key = (scope.clone(), thread.clone());
        let signal = self.thread_redaction_signal(key.0.clone(), key.1.clone());
        signal.send_modify(|state| {
            state.pending = state.pending.saturating_add(1);
        });
        ThreadRedactionGuard {
            hub: self.clone(),
            key,
            signal: Some(signal),
            discard: true,
            watermark: None,
        }
    }

    /// Broadcast an already-committed redaction watermark (for example from an
    /// idempotent replay where no live `ThreadRedactionGuard` was held) to any
    /// active subscribers on `(scope, thread)` so pre-redaction streams advance
    /// their generation, mark themselves redacted, and discard unread deltas
    /// without disturbing post-redaction streams.
    pub(crate) fn record_committed_redaction(
        &self,
        scope: &HistoryScope,
        thread: &ChatThreadId,
        seq: SpaceSeq,
        leaf: Option<ThreadEntrySeq>,
        revision: RevisionId,
    ) {
        let key = (scope.clone(), thread.clone());
        let signal = {
            let mut state = self.inner.lock();
            match state.thread_redactions.get(&key) {
                Some(weak) => match weak.upgrade() {
                    Some(signal) => Some(signal),
                    None => {
                        state.thread_redactions.remove(&key);
                        None
                    }
                },
                None => None,
            }
        };
        if let Some(signal) = signal {
            signal.send_modify(|state| {
                state.generation = state.generation.saturating_add(1);
                merge_redaction_watermark(
                    &mut state.watermark,
                    RedactionWatermark {
                        seq,
                        leaf,
                        revision,
                    },
                );
            });
        }
    }

    pub(crate) fn cancel_thread_runs(
        &self,
        scope: &HistoryScope,
        thread: &ChatThreadId,
        redaction_seq: Option<SpaceSeq>,
    ) {
        let cancellations: Vec<Cancellation> = {
            let state = self.inner.lock();
            state
                .runs
                .values()
                .filter(|entry| {
                    entry
                        .thread
                        .as_ref()
                        .is_some_and(|(s, t)| s == scope && t == thread)
                        && redaction_seq
                            .is_none_or(|seq| entry.thread_cut.is_none_or(|cut| cut < seq))
                })
                .map(|entry| entry.cancellation.clone())
                .collect()
        };
        cancel_all(cancellations);
    }

    /// Stop, cancel, and wait for any local in-flight chat or Keeper run
    /// matching `(space, run)` that `caller` is authorized to stop (either a
    /// Shared-Space group run or the run's own principal) to drop its run lease
    /// and any associated provider/canonical registrations before rollback.
    pub(crate) async fn stop_and_drain_run(
        &self,
        space: &SpaceId,
        run: &AgentRunId,
        caller: &PrincipalId,
        budget: &CallBudget,
    ) -> Result<Option<RollbackRunGuard>, PortError> {
        if budget.cancellation.is_cancelled() {
            return Err(cancelled());
        }
        if budget.remaining.is_zero() {
            return Err(deadline_exceeded());
        }
        let deadline = Instant::now()
            .checked_add(budget.remaining)
            .ok_or_else(deadline_exceeded)?;
        let selector = RevocationSelector::AgentRun {
            space: space.clone(),
            run: run.clone(),
        };
        let (guard, run_cancellation) = {
            let mut state = self.inner.lock();
            state.ensure_open()?;
            let Some(entry) = state.runs.get(run).filter(|entry| &entry.space == space) else {
                // Only locally tracked runs authorized for `caller` may be
                // cancelled or added to `stopping_runs`; never poison
                // `CancellationRegistry` high-water marks for absent/foreign runs.
                return Ok(None);
            };
            let (owner, shared_group) = &entry.run_owner;
            if !*shared_group && owner != caller {
                return Ok(None);
            }
            let cancel = entry.cancellation.clone();
            let key = (space.clone(), run.clone());
            *state.stopping_runs.entry(key.clone()).or_insert(0) += 1;
            (
                RollbackRunGuard {
                    hub: self.clone(),
                    key,
                },
                cancel,
            )
        };
        run_cancellation.cancel();
        let rem = deadline.saturating_duration_since(Instant::now());
        if rem.is_zero() {
            return Err(rollback_drain_deadline());
        }
        self.registry
            .revoke(
                MaintenanceContext {
                    authority: ServiceAuthority::admit(ServicePurpose::Revocation),
                    budget: CallBudget {
                        request: budget.request.clone(),
                        remaining: rem,
                        cancellation: budget.cancellation.clone(),
                    },
                },
                selector.clone(),
                1,
                RevocationReason::PermissionChanged,
            )
            .await?;
        let mut updates = self.inner.changed.subscribe();
        loop {
            let drained = {
                let state = self.inner.lock();
                state.ensure_open()?;
                let run_active = state
                    .runs
                    .get(run)
                    .is_some_and(|entry| &entry.space == space);
                !run_active && !self.registry.is_active(&selector)
            };
            if drained {
                return Ok(Some(guard));
            }
            if budget.cancellation.is_cancelled() {
                return Err(cancelled());
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(rollback_drain_deadline());
            }
            let poll_for = remaining.min(DRAIN_POLL_INTERVAL);
            tokio::select! {
                biased;
                () = budget.cancellation.cancelled() => return Err(cancelled()),
                () = tokio::time::sleep(poll_for) => {
                    if Instant::now() >= deadline {
                        return Err(rollback_drain_deadline());
                    }
                }
                changed = updates.changed() => {
                    if changed.is_err() {
                        return Err(revocation_unavailable());
                    }
                }
            }
        }
    }
}

pub(crate) struct ThreadRedactionGuard {
    hub: RevocationHub,
    key: (HistoryScope, ChatThreadId),
    signal: Option<Arc<watch::Sender<ThreadRedactionState>>>,
    discard: bool,
    watermark: Option<RedactionWatermark>,
}

impl ThreadRedactionGuard {
    pub(crate) fn keep_history(&mut self) {
        self.discard = false;
    }

    pub(crate) fn record_watermark(
        &mut self,
        seq: SpaceSeq,
        leaf: Option<ThreadEntrySeq>,
        revision: RevisionId,
    ) {
        self.watermark = Some(RedactionWatermark {
            seq,
            leaf,
            revision,
        });
    }
}

impl Drop for ThreadRedactionGuard {
    fn drop(&mut self) {
        if let Some(signal) = self.signal.take() {
            let discard = self.discard;
            let watermark = self.watermark.take();
            signal.send_modify(|state| {
                state.pending = state.pending.saturating_sub(1);
                if discard {
                    state.generation = state.generation.saturating_add(1);
                    if watermark.is_none() {
                        state.unbounded_generation = state.generation;
                    }
                }
                if let Some(incoming) = watermark {
                    merge_redaction_watermark(&mut state.watermark, incoming);
                }
            });
            drop(signal);
        }
        let mut state = self.hub.inner.lock();
        if state
            .thread_redactions
            .get(&self.key)
            .is_some_and(|weak| weak.strong_count() == 0)
        {
            state.thread_redactions.remove(&self.key);
        }
    }
}

fn merge_redaction_watermark(
    target: &mut Option<RedactionWatermark>,
    incoming: RedactionWatermark,
) {
    match target {
        Some(existing) if incoming.seq > existing.seq => {
            // Never carry a prior branch's higher `leaf` across a strictly
            // newer `SpaceSeq` (e.g. after `fork_chat` moved `head_leaf_seq`
            // back to an ancestor).
            *existing = incoming;
        }
        Some(existing) if incoming.seq == existing.seq => {
            if existing.leaf.is_none() {
                existing.leaf = incoming.leaf;
            }
        }
        Some(_) => {}
        None => *target = Some(incoming),
    }
}

pub(crate) struct RollbackRunGuard {
    hub: RevocationHub,
    key: (SpaceId, AgentRunId),
}

impl Drop for RollbackRunGuard {
    fn drop(&mut self) {
        let mut state = self.hub.inner.lock();
        if let Some(count) = state.stopping_runs.get_mut(&self.key) {
            *count = count.saturating_sub(1);
            if *count == 0 {
                state.stopping_runs.remove(&self.key);
            }
        }
        drop(state);
        self.hub.inner.notify();
    }
}

pub(crate) struct RunRevocationLease {
    hub: RevocationHub,
    run: AgentRunId,
    cancellation: Cancellation,
}

impl RunRevocationLease {
    pub(crate) fn set_thread_cut(&self, seq: SpaceSeq) {
        let mut state = self.hub.inner.lock();
        if let Some(entry) = state.runs.get_mut(&self.run) {
            entry.thread_cut = Some(seq);
        }
    }
}

impl RunRevocationLease {
    /// Deterministically unregister this run from `RevocationHub` and release
    /// its backing `CancellationRegistry` leases outside the hub mutex.
    pub(crate) fn release(&self) {
        let removed = {
            let mut state = self.hub.inner.lock();
            let removed = state.runs.remove(&self.run);
            if let Some(ref entry) = removed
                && let Some(ref key) = entry.thread
                && state
                    .thread_redactions
                    .get(key)
                    .is_some_and(|weak| weak.strong_count() == 0)
            {
                state.thread_redactions.remove(key);
            }
            removed
        };
        drop(removed);
        self.cancellation.cancel();
        self.hub.inner.notify();
    }
}

#[cfg(test)]
impl RunRevocationLease {
    pub(crate) fn cancellation(&self) -> &Cancellation {
        &self.cancellation
    }
}

impl RevocationLease for RunRevocationLease {
    fn check(&self) -> Result<(), PortError> {
        let leases = {
            let state = self.hub.inner.lock();
            state.ensure_open()?;
            let entry = state.runs.get(&self.run).ok_or_else(cancelled)?;
            entry.leases.clone()
        };
        if self.hub.registry.is_closed() || self.hub.registry.is_authority_lost() {
            return Err(revocation_unavailable());
        }
        if leases.is_empty() {
            return Err(revocation_unavailable());
        }
        for lease in leases {
            lease.check()?;
        }
        if self.cancellation.is_cancelled() {
            return Err(cancelled());
        }
        Ok(())
    }
}

impl Drop for RunRevocationLease {
    fn drop(&mut self) {
        self.release();
    }
}

pub struct ViewerRevocationLease(Box<dyn RevocationLease>);

#[cfg(test)]
impl ViewerRevocationLease {
    pub(crate) fn from_lease(lease: Box<dyn RevocationLease>) -> Self {
        Self(lease)
    }
}

impl RevocationLease for ViewerRevocationLease {
    fn check(&self) -> Result<(), PortError> {
        self.0.check()
    }
}

impl SessionRevocationPort for RevocationHub {
    fn register(
        &self,
        ctx: MaintenanceContext,
        selectors: Vec<VersionedSelector>,
        cancellation: Cancellation,
    ) -> PortFuture<'_, Box<dyn RevocationLease>> {
        self.registry.register(ctx, selectors, cancellation)
    }

    fn is_active(&self, selector: &RevocationSelector) -> bool {
        self.registry.is_active(selector)
    }

    fn revoke(
        &self,
        ctx: MaintenanceContext,
        selector: RevocationSelector,
        authority_version: AuthorityVersion,
        reason: RevocationReason,
    ) -> PortFuture<'_, ()> {
        self.registry
            .revoke(ctx, selector, authority_version, reason)
    }

    fn subscribe(&self, subscriber: Arc<dyn RevocationSubscriber>) {
        self.registry.subscribe(subscriber);
    }
}

fn cancel_all(cancellations: Vec<Cancellation>) {
    for cancellation in cancellations {
        cancellation.cancel();
    }
}

fn invalid(reason: ValidationReason) -> PortError {
    DomainError::validation(reason).into()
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

fn cancelled() -> PortError {
    PortError::Cancelled(failure("revocation cancelled"))
}

fn deadline_exceeded() -> PortError {
    PortError::DeadlineExceeded(failure("revocation deadline"))
}

fn rollback_drain_deadline() -> PortError {
    PortError::DeadlineExceeded(
        OperationalFailure::new(
            ContentDigest::from_bytes(*blake3::hash(b"rollback run drain deadline").as_bytes()),
            CommitEffect::NotCommitted,
            RetryAdvice::RetrySameCommand,
            true,
        )
        .expect("valid deadline failure"),
    )
}

fn revocation_unavailable() -> PortError {
    PortError::Unavailable(failure("revocation authority unavailable"))
}

#[cfg(test)]
mod tests;
