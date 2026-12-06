//! Detached chat turns and their canonical branch ownership.

pub(crate) mod prompt;
mod queue;
mod run;
pub mod stream;

use std::{
    collections::BTreeMap,
    sync::{
        Arc, Mutex, Weak,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use notarium_core::{
    DomainError,
    auth::{BranchTaint, ChatAudience, EngineAuthContext, PrincipalKind, ProposalHumanAccess},
    classes::DocClass,
    error::{
        BudgetKind, CommitEffect, OperationalFailure, PortError, RetryAdvice, ValidationReason,
    },
    ids::*,
    model::{FolderRef, HistoryScope},
    ports::{schedules::RunLimits, *},
    receipt::CommandIdentity,
};
use tokio::{
    sync::{Mutex as AsyncMutex, OwnedSemaphorePermit, Semaphore, oneshot},
    time::Instant,
};

use crate::{
    mcp::{ToolRegistry, derive_digest, derive_key},
    revocation::{
        PendingCredential, PendingCredentialKey, RevocationHub, RunRevocationLease,
        ThreadRedactionState, ViewerRevocationLease,
    },
};
use stream::{RunFailure, RunStream, StepSubscription, StreamCursor, StreamRead};

const MAINTENANCE_BUDGET: Duration = Duration::from_secs(5);
const MAX_CONCURRENT_CHAT_RUNS: usize = 64;

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct ChatRunOptions {
    pub provider: Option<ProviderResourceId>,
    pub model: Option<ModelProfileId>,
    pub role: Option<String>,
    pub limits: RunLimits,
}

#[derive(Clone, Debug)]
pub struct StartChatRun {
    pub scope: HistoryScope,
    pub thread: ChatThreadId,
    pub expected_leaf: ThreadEntrySeq,
    pub options: ChatRunOptions,
}

pub struct ChatSubmission {
    pub outcome: SubmitUserChatOutcome,
    pub run: Option<AgentRunId>,
}

pub struct ChatSubscription {
    stream: StepSubscription,
    cancellation: Cancellation,
    expires_at: Option<Instant>,
    viewer_taint: BranchTaint,
    _revocation: ViewerRevocationLease,
    _redaction_keepalive: Arc<tokio::sync::watch::Sender<ThreadRedactionState>>,
}

impl ChatSubscription {
    pub async fn next(&mut self) -> StreamRead {
        let next = tokio::select! {
            biased;
            () = self.cancellation.cancelled() => return StreamRead::Closed,
            () = async {
                match self.expires_at {
                    Some(deadline) => tokio::time::sleep_until(deadline).await,
                    None => std::future::pending().await,
                }
            } => return StreamRead::Closed,
            next = self.stream.next() => next,
        };
        if self.cancellation.is_cancelled()
            || self
                .expires_at
                .is_some_and(|deadline| Instant::now() >= deadline)
        {
            StreamRead::Closed
        } else {
            if !matches!(next, StreamRead::Closed) && self.stream.is_tainted() {
                self.viewer_taint.mark_external_read();
            }
            next
        }
    }
}

/// The composition attests that a locally opened data root has one live writer.
pub struct ExclusiveDataRoot {
    _verified: (),
}

impl ExclusiveDataRoot {
    pub fn attest_open_writer() -> Self {
        Self { _verified: () }
    }
}

#[derive(Clone, Debug)]
pub struct RunOwnershipRequest {
    pub scope: HistoryScope,
    pub thread: ChatThreadId,
    pub run: AgentRunId,
    pub transition: RunOwnershipTransition,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum RunOwnershipTransition {
    Vacant,
    Handoff { previous: AgentRunId },
    Recover { previous: AgentRunId },
}

/// Implementations coordinate live Space writer ownership across instances.
/// A handoff may temporarily register both turns under the current writer.
/// Recovery requires a fenced predecessor. Loss of writer ownership cancels
/// the supplied token and closes the old writer's viewer streams, including
/// retained completed runs.
pub trait ClusterRunAuthority: Send + Sync {
    /// Admit a durable chat write on the instance that owns the thread's run,
    /// or on the Space writer when the thread is idle. Cancel the command if
    /// this route loses ownership. An existing receipt can be read separately.
    fn admit_chat_write(
        &self,
        ctx: MaintenanceContext,
        scope: HistoryScope,
        thread: ChatThreadId,
        ownership_lost: Cancellation,
    ) -> PortFuture<'_, Box<dyn RevocationLease>>;

    fn register_owner(
        &self,
        ctx: MaintenanceContext,
        request: RunOwnershipRequest,
        cancellation: Cancellation,
    ) -> PortFuture<'_, Box<dyn LiveRunOwner>>;

    /// Give positive evidence that no live owner can still act for `previous`
    /// on this thread and prevent replacement ownership until the returned
    /// fence drops. Return None when the prior owner is still live or uncertain.
    fn fence_orphan(
        &self,
        ctx: MaintenanceContext,
        scope: HistoryScope,
        thread: ChatThreadId,
        previous: AgentRunId,
    ) -> PortFuture<'_, Option<Box<dyn RevocationLease>>>;
}

pub trait LiveRunOwner: Send + Sync {
    fn is_current(&self) -> bool;
    fn prior_owner_fenced(&self, run: &AgentRunId) -> bool;
}

enum Coordination {
    Local,
    Clustered(Arc<dyn ClusterRunAuthority>),
}

enum OwnerLease {
    Local,
    Clustered(Box<dyn LiveRunOwner>),
}

impl OwnerLease {
    fn check(&self) -> Result<(), PortError> {
        if matches!(self, Self::Clustered(owner) if !owner.is_current()) {
            return Err(owner_unavailable());
        }
        Ok(())
    }

    fn can_recover(&self, previous: &AgentRunId) -> bool {
        match self {
            Self::Local => true,
            Self::Clustered(owner) => owner.is_current() && owner.prior_owner_fenced(previous),
        }
    }
}

#[derive(Clone)]
pub struct AgentRunSupervisor {
    inner: Arc<SupervisorState>,
}

type ThreadKey = (SpaceId, ChatThreadId);

const MAX_ABANDONED_CLAIMS: usize = 512;
const MAX_ABANDONED_PER_THREAD: usize = 4;

struct SupervisorState {
    registry: Arc<ToolRegistry>,
    revocations: Arc<RevocationHub>,
    coordination: Coordination,
    run_slots: Arc<Semaphore>,
    threads: Arc<Mutex<ThreadRuns>>,
    shutdown: Cancellation,
    #[cfg(feature = "test-support")]
    active_tasks: std::sync::atomic::AtomicUsize,
}

#[derive(Clone)]
pub(super) struct ClaimTarget {
    id: AgentRunId,
    scope: HistoryScope,
    thread: ChatThreadId,
    auth: EngineAuthContext,
    request: RequestId,
    owner: Arc<OwnerLease>,
}

impl ClaimTarget {
    fn settlement_context_bounded(&self, remaining: Duration) -> Result<SpaceContext, PortError> {
        let mut budget = cleanup_budget(&self.request);
        budget.remaining = budget.remaining.min(remaining);
        Ok(SpaceContext::new(
            self.auth.clone(),
            self.scope.clone(),
            budget,
        )?)
    }
}

pub(super) struct ThreadGateEntry {
    mutex: Arc<AsyncMutex<()>>,
    threads: Weak<Mutex<ThreadRuns>>,
    key: ThreadKey,
}

impl ThreadGateEntry {
    pub(super) async fn lock(&self) -> tokio::sync::MutexGuard<'_, ()> {
        self.mutex.lock().await
    }
}

impl Drop for ThreadGateEntry {
    fn drop(&mut self) {
        if let Some(threads) = self.threads.upgrade() {
            let mut state = threads.lock().unwrap_or_else(|error| error.into_inner());
            if state
                .gates
                .get(&self.key)
                .is_some_and(|weak| weak.strong_count() == 0)
            {
                state.gates.remove(&self.key);
            }
        }
    }
}

pub(super) struct ThreadGateGuard {
    _entry: Arc<ThreadGateEntry>,
    _guard: tokio::sync::OwnedMutexGuard<()>,
}

#[derive(Default)]
struct ThreadRuns {
    gates: BTreeMap<ThreadKey, Weak<ThreadGateEntry>>,
    #[cfg(feature = "test-support")]
    gate_waiters: BTreeMap<ThreadKey, usize>,
    admitting: BTreeMap<AgentRunId, Cancellation>,
    active: BTreeMap<ThreadKey, Arc<ActiveRun>>,
    abandoned: BTreeMap<ThreadKey, BTreeMap<AgentRunId, ClaimTarget>>,
}

impl ThreadRuns {
    fn abandoned_len(&self) -> usize {
        self.abandoned.values().map(BTreeMap::len).sum()
    }

    fn prune_dead_abandoned(&mut self) {
        self.abandoned.retain(|_, runs| {
            runs.retain(|_, claim| claim.owner.check().is_ok());
            !runs.is_empty()
        });
    }
}

#[cfg(feature = "test-support")]
struct GateWaitGuard<'a> {
    threads: &'a Mutex<ThreadRuns>,
    key: ThreadKey,
}

#[cfg(feature = "test-support")]
impl Drop for GateWaitGuard<'_> {
    fn drop(&mut self) {
        let mut threads = self
            .threads
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if let Some(count) = threads.gate_waiters.get_mut(&self.key) {
            *count = count.saturating_sub(1);
            if *count == 0 {
                threads.gate_waiters.remove(&self.key);
            }
        }
    }
}

/// Track the candidate while its predecessor remains active during admission.
struct RunAdmission<'a> {
    threads: &'a Mutex<ThreadRuns>,
    run: &'a AgentRunId,
}

impl Drop for RunAdmission<'_> {
    fn drop(&mut self) {
        let mut threads = self
            .threads
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        threads.admitting.remove(self.run);
    }
}

struct ActiveRun {
    id: AgentRunId,
    scope: HistoryScope,
    thread: ChatThreadId,
    admitted_seq: SpaceSeq,
    auth: EngineAuthContext,
    owner_auth: EngineAuthContext,
    project: Option<FolderRef>,
    kind: ChatThreadKind,
    request: RequestId,
    options: ChatRunOptions,
    started: Instant,
    stream: Arc<RunStream>,
    cancellation: Cancellation,
    lease: RunRevocationLease,
    owner: Arc<OwnerLease>,
    _slot: Arc<OwnedSemaphorePermit>,
    admitted: AtomicBool,
}

impl ActiveRun {
    pub(super) fn claim_target(&self) -> ClaimTarget {
        ClaimTarget {
            id: self.id.clone(),
            scope: self.scope.clone(),
            thread: self.thread.clone(),
            auth: self.auth.clone(),
            request: self.request.clone(),
            owner: Arc::clone(&self.owner),
        }
    }
}

#[derive(Clone, Copy, Eq, PartialEq)]
pub(super) enum SettlementMode {
    /// Called inline from `launch()` while no detached worker owns the claim yet.
    InlineLaunch,
    /// Called from `run_task()` while holding the thread gate; live retryable
    /// errors return `Uncertain` immediately so `run_task` drops the gate
    /// before sleeping.
    DetachedDrain,
}

enum LaunchOutcome {
    Started(AgentRunId),
    Draining(PortError),
    /// A conflicting or already settled claim ends this automatic handoff.
    Settled(PortError),
}

enum ClaimSettlement {
    Cleared,
    Changed,
    Pending,
    Uncertain,
    Abandoned,
    StaleAuthority,
}

#[derive(Clone, Copy, Eq, PartialEq)]
pub(super) enum ReclaimOutcome {
    NotTracked,
    Cleared,
    Changed,
}

pub(super) enum DrainOutcome {
    Settled,
    Changed,
}

enum RunTaskStart {
    Admitted(ThreadEntrySeq),
    DrainOnly {
        error: PortError,
        predecessor: Option<Arc<ActiveRun>>,
    },
}

pub(super) fn refresh_budget(
    budget: &CallBudget,
    deadline: Instant,
) -> Result<CallBudget, PortError> {
    let remaining = deadline.saturating_duration_since(Instant::now());
    if remaining.is_zero() {
        return Err(gate_deadline());
    }
    let mut next = budget.clone();
    next.remaining = remaining;
    Ok(next)
}

pub(super) fn refresh_account(
    account: &mut AccountContext,
    deadline: Instant,
) -> Result<(), PortError> {
    account.budget = refresh_budget(&account.budget, deadline)?;
    Ok(())
}

impl AgentRunSupervisor {
    pub fn new_local(
        registry: Arc<ToolRegistry>,
        revocations: Arc<RevocationHub>,
        _writer: ExclusiveDataRoot,
    ) -> Self {
        Self::new(registry, revocations, Coordination::Local)
    }

    pub fn new_clustered(
        registry: Arc<ToolRegistry>,
        local_revocations: Arc<RevocationHub>,
        authority: Arc<dyn ClusterRunAuthority>,
    ) -> Self {
        Self::new(
            registry,
            local_revocations,
            Coordination::Clustered(authority),
        )
    }

    fn new(
        registry: Arc<ToolRegistry>,
        revocations: Arc<RevocationHub>,
        coordination: Coordination,
    ) -> Self {
        Self {
            inner: Arc::new(SupervisorState {
                registry,
                revocations,
                coordination,
                run_slots: Arc::new(Semaphore::new(MAX_CONCURRENT_CHAT_RUNS)),
                threads: Arc::new(Mutex::new(ThreadRuns::default())),
                shutdown: Cancellation::default(),
                #[cfg(feature = "test-support")]
                active_tasks: std::sync::atomic::AtomicUsize::new(0),
            }),
        }
    }

    /// Explicit activation of an already visible branch. The worker owns its
    /// cancellation once admitted and does not borrow the caller's socket.
    pub async fn start(
        &self,
        account: AccountContext,
        request: StartChatRun,
    ) -> Result<AgentRunId, PortError> {
        let service = self.clone();
        detached(async move {
            let deadline = deadline_from(account.budget.remaining);
            let mut account = service.live_account(account).await?;
            if account.auth().kind() != &PrincipalKind::DirectHuman {
                return Err(DomainError::AccessDenied.into());
            }
            refresh_account(&mut account, deadline)?;
            service
                .authorize_chat_space_write(&account, &request.scope)
                .await?;
            let _admission = service
                .lock_thread_gate(
                    &request.scope,
                    &request.thread,
                    &mut account.budget,
                    deadline,
                )
                .await?;
            refresh_account(&mut account, deadline)?;
            account = service.live_account(account).await?;
            if account.auth().kind() != &PrincipalKind::DirectHuman {
                return Err(DomainError::AccessDenied.into());
            }
            refresh_account(&mut account, deadline)?;
            service
                .authorize_chat_space_write(&account, &request.scope)
                .await?;
            refresh_account(&mut account, deadline)?;
            let owner = service.independent_chat_human(&account).await?;
            refresh_account(&mut account, deadline)?;
            let ctx = SpaceContext::new(
                account.auth().clone(),
                request.scope.clone(),
                account.budget.clone(),
            )?;
            let branch = service
                .thread_at(ctx, &request.thread, request.expected_leaf)
                .await?;
            refresh_account(&mut account, deadline)?;
            match service
                .launch(
                    AccountContext::new(owner, account.budget),
                    request,
                    branch.thread,
                    None,
                    None,
                    deadline,
                )
                .await?
            {
                LaunchOutcome::Started(run) => Ok(run),
                LaunchOutcome::Draining(error) | LaunchOutcome::Settled(error) => Err(error),
            }
        })
        .await
    }

    pub async fn enqueue_input(
        &self,
        account: AccountContext,
        request: SubmitUserChatInput,
        options: ChatRunOptions,
    ) -> Result<ChatSubmission, PortError> {
        let service = self.clone();
        detached(async move { service.submit(account, request, options).await }).await
    }

    pub async fn subscribe(
        &self,
        mut account: AccountContext,
        scope: HistoryScope,
        thread: ChatThreadId,
        cursor: Option<&StreamCursor>,
    ) -> Result<Option<ChatSubscription>, PortError> {
        let op_deadline = deadline_from(account.budget.remaining);
        let viewer_taint = account.auth().taint().clone();
        refresh_account(&mut account, op_deadline)?;
        let (auth, expires_at) = self
            .inner
            .registry
            .control()
            .revalidate_chat_viewer(account.clone())
            .await?;
        let cancellation = Cancellation::default();
        refresh_account(&mut account, op_deadline)?;
        let revocation = self.inner.revocations.register_viewer(
            maintenance(account.budget.clone()),
            &auth,
            &scope.space_id,
            cancellation.clone(),
        )?;
        refresh_account(&mut account, op_deadline)?;
        let mut ctx = SpaceContext::new(auth, scope.clone(), account.budget)?;
        let branch = self
            .thread_at(ctx.clone(), &thread, ThreadEntrySeq::ZERO)
            .await?;
        let active = self.active(&scope, &thread);
        if let Some(run) =
            active.filter(|run| run.scope == scope && run.admitted.load(Ordering::Acquire))
        {
            if run.stream.is_redacted()
                && branch
                    .thread
                    .active_run
                    .as_ref()
                    .is_none_or(|active_id| active_id == &run.id)
            {
                run.stream.reconcile_redaction(
                    branch.thread.updated_seq,
                    None,
                    &branch.thread.revision,
                );
            }
            ctx.budget = refresh_budget(&ctx.budget, op_deadline)?;
            self.refresh_head(&run, Some((ctx, branch.thread.head)), false)
                .await?;
            revocation.check()?;
            Ok(Some(ChatSubscription {
                stream: run.stream.subscribe(cursor),
                cancellation,
                expires_at: expires_at.map(Instant::from_std),
                viewer_taint,
                _revocation: revocation,
                _redaction_keepalive: run.stream.redaction_keepalive(),
            }))
        } else {
            Ok(None)
        }
    }

    pub async fn stop(
        &self,
        mut account: AccountContext,
        scope: HistoryScope,
        thread: ChatThreadId,
        run: AgentRunId,
    ) -> Result<(), PortError> {
        let op_deadline = deadline_from(account.budget.remaining);
        require_write_bearer(account.auth())?;
        refresh_account(&mut account, op_deadline)?;
        let ctx = SpaceContext::new(
            account.auth().clone(),
            scope.clone(),
            account.budget.clone(),
        )?;
        let mut ctx = self
            .inner
            .registry
            .control()
            .fence_canonical_effect(account.auth().clone(), ctx, CanonicalEffect::ChatStop)
            .await?;
        ctx.budget = refresh_budget(&ctx.budget, op_deadline)?;
        let branch = self
            .thread_at(ctx.clone(), &thread, ThreadEntrySeq::ZERO)
            .await?;
        let grant = ctx
            .auth()
            .spaces()
            .get(&branch.thread.space)
            .ok_or(DomainError::ResourceNotFound)?;
        if grant.project_root.is_some() {
            return Err(DomainError::SpaceReadOnly.into());
        }
        if ctx.auth().taint().is_tainted() {
            if branch.thread.kind == ChatThreadKind::SpaceGroup {
                return Err(DomainError::CrossSpaceTainted.into());
            }
            let space_budget = refresh_budget(&ctx.budget, op_deadline)?;
            let space_record = self
                .inner
                .registry
                .catalog()
                .space(space_budget, branch.thread.space.clone())
                .await?;
            if space_record.space.kind == notarium_core::auth::SpaceKind::Shared {
                return Err(DomainError::CrossSpaceTainted.into());
            }
        }
        let permit = ctx
            .canonical_effect()
            .ok_or_else(|| invalid(ValidationReason::InvalidAuthority))?;
        permit.check()?;
        let active = self
            .active(&scope, &thread)
            .filter(|active| {
                active.id == run && active.scope == scope && active.admitted.load(Ordering::Acquire)
            })
            .ok_or(DomainError::ResourceNotFound)?;
        if active.auth.principal() != ctx.auth().principal()
            && !matches!(
                grant.role,
                notarium_core::auth::SpaceRole::Owner | notarium_core::auth::SpaceRole::Editor
            )
        {
            return Err(DomainError::AccessDenied.into());
        }
        permit.check()?;
        active.cancellation.cancel();
        Ok(())
    }

    pub async fn rollback_run(
        &self,
        account: AccountContext,
        scope: HistoryScope,
        run: AgentRunId,
        key: CommandKey,
    ) -> Result<Committed<RollbackResult>, PortError> {
        let service = self.clone();
        detached(async move {
            let started = tokio::time::Instant::now();
            let remaining_budget = || {
                let mut budget = account.budget.clone();
                budget.remaining = budget.remaining.saturating_sub(started.elapsed());
                budget
            };
            account.auth().authorize_human_management()?;
            if account.auth().taint().is_tainted() {
                return Err(DomainError::CrossSpaceTainted.into());
            }
            let live_auth = service
                .inner
                .registry
                .control()
                .revalidate_auth(AccountContext::new(
                    account.auth().clone(),
                    remaining_budget(),
                ))
                .await?;
            live_auth.authorize_human_management()?;
            if live_auth.taint().is_tainted() {
                return Err(DomainError::CrossSpaceTainted.into());
            }
            let grant = live_auth
                .spaces()
                .get(&scope.space_id)
                .ok_or(DomainError::ResourceNotFound)?;
            if grant.role == notarium_core::auth::SpaceRole::Viewer || grant.project_root.is_some()
            {
                return Err(DomainError::AccessDenied.into());
            }
            let space_record = service
                .inner
                .registry
                .catalog()
                .space(remaining_budget(), scope.space_id.clone())
                .await?;
            if space_record.space.lifecycle != notarium_core::auth::SpaceLifecycle::Active {
                return Err(DomainError::ResourceNotFound.into());
            }
            scope.check(&space_record.history)?;
            let ctx = SpaceContext::new(live_auth.clone(), scope.clone(), remaining_budget())?;
            let mut ctx = service
                .inner
                .registry
                .control()
                .fence_canonical_effect(live_auth.clone(), ctx, CanonicalEffect::ChatRollback)
                .await?;
            let permit = ctx
                .canonical_effect()
                .ok_or_else(|| invalid(ValidationReason::InvalidAuthority))?;
            permit.check()?;
            let _drain = service
                .inner
                .revocations
                .stop_and_drain_run(
                    &scope.space_id,
                    &run,
                    live_auth.principal(),
                    &remaining_budget(),
                )
                .await?;
            service
                .inner
                .registry
                .control()
                .ensure_run_inactive(
                    AccountContext::new(live_auth.clone(), remaining_budget()),
                    scope.space_id.clone(),
                    run.clone(),
                )
                .await?;
            if !service
                .inner
                .registry
                .catalog()
                .agent_run_has_head(remaining_budget(), scope.space_id.clone(), run.clone())
                .await?
            {
                return Err(DomainError::ResourceNotFound.into());
            }
            // Re-check liveness after observing `agent_run_heads` so a foreign
            // zero-edit Keeper that committed edit #1 in the window cannot be
            // rolled back while still active.
            service
                .inner
                .registry
                .control()
                .ensure_run_inactive(
                    AccountContext::new(live_auth.clone(), remaining_budget()),
                    scope.space_id.clone(),
                    run.clone(),
                )
                .await?;
            ctx.canonical_effect()
                .ok_or_else(|| invalid(ValidationReason::InvalidAuthority))?
                .check()?;
            ctx.budget = remaining_budget();
            service
                .inner
                .registry
                .engine()
                .rollback_agent_run_by_id(
                    ctx,
                    Mutation {
                        identity: CommandIdentity {
                            scope,
                            actor: live_auth.principal().clone(),
                            key,
                            hash: derive_digest(
                                "notarium.chats.rollback.v1",
                                &[run.as_str().as_bytes()],
                            ),
                        },
                        preconditions: Preconditions::default(),
                        input: run,
                    },
                )
                .await
        })
        .await
    }

    pub(super) async fn authorize_chat_space_write(
        &self,
        account: &AccountContext,
        scope: &HistoryScope,
    ) -> Result<(), PortError> {
        let grant = account
            .auth()
            .spaces()
            .get(&scope.space_id)
            .ok_or(DomainError::ResourceNotFound)?;
        if grant.role == notarium_core::auth::SpaceRole::Viewer || grant.project_root.is_some() {
            return Err(DomainError::SpaceReadOnly.into());
        }
        let space_record = self
            .inner
            .registry
            .catalog()
            .space(account.budget.clone(), scope.space_id.clone())
            .await?;
        if space_record.space.lifecycle != notarium_core::auth::SpaceLifecycle::Active
            || space_record.space.kind == notarium_core::auth::SpaceKind::Instance
        {
            return Err(DomainError::ResourceNotFound.into());
        }
        scope.check(&space_record.history)?;
        if account.auth().taint().is_tainted()
            && space_record.space.kind == notarium_core::auth::SpaceKind::Shared
        {
            return Err(DomainError::CrossSpaceTainted.into());
        }
        Ok(())
    }

    /// Redact an entry and stop the local owner of any turn using this branch.
    pub async fn redact_chat_entry(
        &self,
        account: AccountContext,
        request: Mutation<RedactChatEntry>,
    ) -> Result<Committed<RedactedChat>, PortError> {
        let service = self.clone();
        detached(async move {
            let scope = request.identity.scope.clone();
            let thread = request.input.thread.clone();
            let deadline = deadline_from(account.budget.remaining);
            require_write_bearer(account.auth())?;
            let mut account = service.live_account(account).await?;
            require_write_bearer(account.auth())?;
            refresh_account(&mut account, deadline)?;
            service.authorize_chat_space_write(&account, &scope).await?;
            let _admission = service
                .lock_thread_gate(&scope, &thread, &mut account.budget, deadline)
                .await?;
            refresh_account(&mut account, deadline)?;
            account = service.live_account(account).await?;
            require_write_bearer(account.auth())?;
            refresh_account(&mut account, deadline)?;
            service.authorize_chat_space_write(&account, &scope).await?;
            refresh_account(&mut account, deadline)?;
            let caller_cancellation = account.budget.cancellation.clone();
            let ownership_lost = Cancellation::default();
            let _cancel_bridge = CancelBridge::link(caller_cancellation, ownership_lost.clone());
            account.budget = bounded(&account.budget, MAINTENANCE_BUDGET, ownership_lost);
            let op_deadline = deadline_from(account.budget.remaining);
            let route = service
                .admit_chat_route(&scope, &thread, &account.budget)
                .await?;
            refresh_account(&mut account, op_deadline)?;
            let ctx = SpaceContext::new(
                account.auth().clone(),
                scope.clone(),
                account.budget.clone(),
            )?;
            let mut ctx = service
                .inner
                .registry
                .control()
                .fence_canonical_effect(account.auth().clone(), ctx, CanonicalEffect::ChatRedaction)
                .await?;
            ctx.budget = refresh_budget(&ctx.budget, op_deadline)?;
            // A redaction changes the thread revision. Once this precondition
            // is stale, the writer can only replay a receipt or reject the
            // command. Runs admitted since that commit use the scrubbed history.
            let current = service
                .thread_at(ctx.clone(), &thread, ThreadEntrySeq::ZERO)
                .await?;
            ctx.budget = refresh_budget(&ctx.budget, op_deadline)?;
            let can_change = current.thread.revision == request.input.expected_thread_revision;
            let mut hold = can_change.then(|| {
                service
                    .inner
                    .revocations
                    .begin_thread_redaction(&scope, &thread)
            });
            let result = match route.as_ref().map_or(Ok(()), |lease| lease.check()) {
                Ok(()) => {
                    service
                        .inner
                        .registry
                        .engine()
                        .redact_chat_entry(ctx, request)
                        .await
                }
                Err(error) => Err(error),
            };
            if can_change && (result.is_ok() || result.as_ref().is_err_and(queue::unknown_commit)) {
                if let Ok(committed) = &result {
                    let redaction_seq = committed.receipt.seq();
                    service.inner.revocations.cancel_thread_runs(
                        &scope,
                        &thread,
                        Some(redaction_seq),
                    );
                    if let Some(hold) = hold.as_mut() {
                        hold.record_watermark(
                            redaction_seq,
                            Some(current.thread.head),
                            committed.value.thread_revision.clone(),
                        );
                    }
                    if let Some(active) = service.active(&scope, &thread)
                        && active.scope == scope
                        && active.admitted_seq < redaction_seq
                    {
                        active.stream.reconcile_redaction(
                            redaction_seq,
                            Some(current.thread.head),
                            &committed.value.thread_revision,
                        );
                        active.cancellation.cancel();
                    }
                } else {
                    service
                        .inner
                        .revocations
                        .cancel_thread_runs(&scope, &thread, None);
                    let active = service
                        .active(&scope, &thread)
                        .filter(|active| active.scope == scope);
                    let latest_ctx = SpaceContext::new(
                        account.auth().clone(),
                        scope.clone(),
                        cleanup_budget(&account.budget.request),
                    )
                    .map_err(PortError::from)
                    .or_else(|_| {
                        active
                            .as_ref()
                            .ok_or_else(owner_unavailable)
                            .and_then(|run| run.cleanup_context())
                    });
                    if let Ok(latest_ctx) = latest_ctx
                        && let Ok(latest) = service
                            .thread_at(latest_ctx, &thread, ThreadEntrySeq::ZERO)
                            .await
                        && latest.thread.revision != current.thread.revision
                        && latest.thread.updated_seq > current.thread.updated_seq
                    {
                        if let Some(hold) = hold.as_mut() {
                            hold.record_watermark(
                                latest.thread.updated_seq,
                                None,
                                latest.thread.revision.clone(),
                            );
                        }
                        if let Some(active) = active.as_ref()
                            && latest
                                .thread
                                .active_run
                                .as_ref()
                                .is_none_or(|active_id| active_id == &active.id)
                        {
                            active.stream.reconcile_redaction(
                                latest.thread.updated_seq,
                                None,
                                &latest.thread.revision,
                            );
                        }
                    }
                    if let Some(active) = active {
                        active.cancellation.cancel();
                    }
                }
            } else if let Some(hold) = hold.as_mut() {
                hold.keep_history();
            }
            drop(hold);
            result
        })
        .await
    }

    pub fn shutdown(&self) {
        self.inner.shutdown.cancel();
        let abandoned: Vec<ClaimTarget> = {
            let mut state = self
                .inner
                .threads
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            for cancellation in state.admitting.values() {
                cancellation.cancel();
            }
            for run in state.active.values() {
                run.cancellation.cancel();
            }
            std::mem::take(&mut state.abandoned)
                .into_values()
                .flat_map(BTreeMap::into_values)
                .collect()
        };
        if abandoned.is_empty() {
            return;
        }
        let Ok(handle) = tokio::runtime::Handle::try_current() else {
            return;
        };
        #[cfg(feature = "test-support")]
        self.inner
            .active_tasks
            .fetch_add(1, std::sync::atomic::Ordering::AcqRel);
        let supervisor = self.clone();
        struct ShutdownDrainGuard {
            #[cfg(feature = "test-support")]
            inner: Arc<SupervisorState>,
        }
        impl Drop for ShutdownDrainGuard {
            fn drop(&mut self) {
                #[cfg(feature = "test-support")]
                self.inner
                    .active_tasks
                    .fetch_sub(1, std::sync::atomic::Ordering::AcqRel);
            }
        }
        let guard = ShutdownDrainGuard {
            #[cfg(feature = "test-support")]
            inner: Arc::clone(&self.inner),
        };
        handle.spawn(async move {
            let _guard = guard;
            let deadline = deadline_from(MAINTENANCE_BUDGET);
            for claim in abandoned {
                if claim.owner.check().is_err() {
                    continue;
                }
                let remaining = deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    break;
                }
                let per_claim_deadline =
                    deadline.min(deadline_from(remaining.min(Duration::from_secs(2))));
                let mut retries = 0u8;
                let _ = supervisor
                    .settle_claim_target(
                        &claim,
                        per_claim_deadline,
                        SettlementPolicy::DismissBlockingPending,
                        SettlementMode::InlineLaunch,
                        &mut retries,
                    )
                    .await;
            }
        });
    }

    #[cfg(feature = "test-support")]
    pub fn available_run_slots(&self) -> usize {
        self.inner.run_slots.available_permits()
    }

    #[cfg(feature = "test-support")]
    pub fn active_task_count(&self) -> usize {
        self.inner
            .active_tasks
            .load(std::sync::atomic::Ordering::Acquire)
    }

    #[cfg(feature = "test-support")]
    pub fn try_acquire_test_run_slots(&self, count: u32) -> Option<OwnedSemaphorePermit> {
        Arc::clone(&self.inner.run_slots)
            .try_acquire_many_owned(count)
            .ok()
    }

    async fn live_account(&self, account: AccountContext) -> Result<AccountContext, PortError> {
        if !account.auth().is_external_principal() {
            return Err(DomainError::AccessDenied.into());
        }
        let auth = self
            .inner
            .registry
            .control()
            .revalidate_auth(account.clone())
            .await?;
        if !auth.is_external_principal() {
            return Err(DomainError::AccessDenied.into());
        }
        Ok(AccountContext::new(auth, account.budget))
    }

    // A detached turn may prepare a proposal on behalf of its interactive owner.
    // Keep that credential separate from reads that observe the branch's taint.
    async fn independent_chat_human(
        &self,
        account: &AccountContext,
    ) -> Result<EngineAuthContext, PortError> {
        if account.auth().authorize_proposal_confirmation().is_err() {
            return Ok(account.auth().with_staged_taint());
        }
        self.inner
            .registry
            .control()
            .revalidate_proposal_human(account.clone(), ProposalHumanAccess::Write)
            .await
    }

    async fn detached_input_writer(
        &self,
        owner: &AccountContext,
        scope: &HistoryScope,
    ) -> Result<SpaceContext, PortError> {
        let dl = DeadlineContext::from_budget(&owner.budget);
        let checked_owner = dl.account(owner.auth().clone())?;
        let independent = self.independent_chat_human(&checked_owner).await?;
        let writer = dl.space(independent, scope.clone())?;
        self.inner
            .registry
            .control()
            .fence_canonical_effect(owner.auth().clone(), writer, CanonicalEffect::ChatInput)
            .await
    }

    async fn admit_chat_route(
        &self,
        scope: &HistoryScope,
        thread: &ChatThreadId,
        budget: &CallBudget,
    ) -> Result<Option<Box<dyn RevocationLease>>, PortError> {
        let Coordination::Clustered(authority) = &self.inner.coordination else {
            return Ok(None);
        };
        let lease = authority
            .admit_chat_write(
                maintenance(budget.clone()),
                scope.clone(),
                thread.clone(),
                budget.cancellation.clone(),
            )
            .await?;
        lease.check()?;
        Ok(Some(lease))
    }

    async fn thread_at(
        &self,
        ctx: SpaceContext,
        thread: &ChatThreadId,
        leaf: ThreadEntrySeq,
    ) -> Result<ChatBranch, PortError> {
        let branch = self
            .inner
            .registry
            .engine()
            .read_chat_context(
                ctx.clone(),
                ChatRead {
                    thread: thread.clone(),
                    leaf,
                    before: None,
                    after: None,
                    max_entries: PageLimit::new(1)?,
                },
            )
            .await?;
        if branch.thread.space != ctx.scope().space_id || branch.thread.id != *thread {
            return Err(invalid(ValidationReason::SourceMismatch));
        }
        Ok(branch)
    }

    async fn refresh_head(
        &self,
        run: &ActiveRun,
        provided: Option<(SpaceContext, ThreadEntrySeq)>,
        include_own: bool,
    ) -> Result<(), PortError> {
        if run.kind != ChatThreadKind::SpaceGroup && !include_own && !run.stream.is_redacted() {
            return Ok(());
        }
        let (ctx, head) = match provided {
            Some((ctx, head)) => {
                if head == ThreadEntrySeq::ZERO {
                    return Ok(());
                }
                let dl = DeadlineContext::from_budget(&ctx.budget);
                let fresh_ctx = dl.space(ctx.auth().clone(), ctx.scope().clone())?;
                (fresh_ctx, head)
            }
            None => {
                run.owner.check()?;
                let dl = DeadlineContext::from_budget(&cleanup_budget(&run.request));
                let account = self
                    .live_account(dl.account(run.owner_auth.clone())?)
                    .await?;
                let probe_ctx = dl.space(account.auth().clone(), run.scope.clone())?;
                let branch = self
                    .thread_at(probe_ctx, &run.thread, ThreadEntrySeq::ZERO)
                    .await?;
                if branch.thread.head == ThreadEntrySeq::ZERO {
                    return Ok(());
                }
                let tail_ctx = dl.space(account.auth().clone(), run.scope.clone())?;
                (tail_ctx, branch.thread.head)
            }
        };
        let tail = self.thread_at(ctx, &run.thread, head).await?;
        if tail
            .thread
            .active_run
            .as_ref()
            .is_some_and(|active_id| active_id != &run.id)
        {
            return Ok(());
        }
        if tail.thread.head == head {
            if let Some(entry) = tail.entries.iter().find(|entry| {
                entry.seq == head
                    && ((run.kind == ChatThreadKind::SpaceGroup
                        && matches!(entry.kind, ChatEntryKind::Human | ChatEntryKind::Redacted))
                        || (include_own
                            && entry.run.as_ref() == Some(&run.id)
                            && matches!(
                                entry.kind,
                                ChatEntryKind::Model
                                    | ChatEntryKind::Tool { .. }
                                    | ChatEntryKind::Compaction
                                    | ChatEntryKind::Redacted
                            )))
            }) {
                run.stream.reconcile_committed(
                    entry,
                    Some(&tail.thread.revision),
                    tail.thread.updated_seq,
                )?;
            } else if include_own || run.stream.is_redacted() {
                run.stream.reconcile_redaction(
                    tail.thread.updated_seq,
                    include_own.then_some(tail.thread.head),
                    &tail.thread.revision,
                );
            }
        }
        Ok(())
    }

    fn thread_gate(&self, scope: &HistoryScope, thread: &ChatThreadId) -> Arc<ThreadGateEntry> {
        let mut state = self
            .inner
            .threads
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let key = (scope.space_id.clone(), thread.clone());
        if let Some(entry) = state.gates.get(&key).and_then(Weak::upgrade) {
            return entry;
        }
        let entry = Arc::new(ThreadGateEntry {
            mutex: Arc::new(AsyncMutex::new(())),
            threads: Arc::downgrade(&self.inner.threads),
            key: key.clone(),
        });
        state.gates.insert(key, Arc::downgrade(&entry));
        entry
    }

    fn record_abandoned_claim(&self, run: &ActiveRun) {
        if self.inner.shutdown.is_cancelled() || run.owner.check().is_err() {
            return;
        }
        let key = (run.scope.space_id.clone(), run.thread.clone());
        let mut state = self
            .inner
            .threads
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if self.inner.shutdown.is_cancelled() {
            return;
        }
        let already_tracked = state
            .abandoned
            .get(&key)
            .is_some_and(|runs| runs.contains_key(&run.id));
        if !already_tracked
            && (state.abandoned_len() >= MAX_ABANDONED_CLAIMS
                || state.abandoned.get(&key).map_or(0, BTreeMap::len) >= MAX_ABANDONED_PER_THREAD)
        {
            state.prune_dead_abandoned();
        }
        let target = run.claim_target();
        let total = state.abandoned_len();
        if let Some(runs) = state.abandoned.get_mut(&key) {
            let mut total = total;
            if !runs.contains_key(&run.id) {
                while runs.len() >= MAX_ABANDONED_PER_THREAD {
                    if runs.pop_first().is_some() {
                        total = total.saturating_sub(1);
                    }
                }
            }
            if runs.contains_key(&run.id) || total < MAX_ABANDONED_CLAIMS {
                runs.insert(run.id.clone(), target);
            } else if !runs.is_empty() {
                let _ = runs.pop_first();
                runs.insert(run.id.clone(), target);
            }
        } else if total < MAX_ABANDONED_CLAIMS {
            state
                .abandoned
                .entry(key)
                .or_default()
                .insert(run.id.clone(), target);
        }
    }

    pub(super) fn clear_abandoned_claim(
        &self,
        scope: &HistoryScope,
        thread: &ChatThreadId,
        run_id: Option<&AgentRunId>,
    ) {
        let key = (scope.space_id.clone(), thread.clone());
        let mut state = self
            .inner
            .threads
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        match run_id {
            Some(id) => {
                if let Some(runs) = state.abandoned.get_mut(&key) {
                    runs.remove(id);
                    if runs.is_empty() {
                        state.abandoned.remove(&key);
                    }
                }
            }
            None => {
                state.abandoned.remove(&key);
            }
        }
    }

    /// Reclaims a same-generation claim previously abandoned by this supervisor
    /// after transient `Internal` cleanup exhaustion so the thread cannot wedge
    /// waiting for a writer generation turnover.
    pub(super) async fn reclaim_abandoned_claim(
        &self,
        scope: &HistoryScope,
        thread: &ChatThreadId,
        orphaned: &AgentRunId,
        deadline: Instant,
    ) -> Result<ReclaimOutcome, PortError> {
        let key = (scope.space_id.clone(), thread.clone());
        let claim = {
            let mut state = self
                .inner
                .threads
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            let Some(runs) = state.abandoned.get_mut(&key) else {
                return Ok(ReclaimOutcome::NotTracked);
            };
            let Some(existing) = runs.get(orphaned) else {
                return Ok(ReclaimOutcome::NotTracked);
            };
            if existing.scope != *scope {
                return Ok(ReclaimOutcome::NotTracked);
            }
            if existing.owner.check().is_err() {
                runs.remove(orphaned);
                if runs.is_empty() {
                    state.abandoned.remove(&key);
                }
                return Ok(ReclaimOutcome::NotTracked);
            }
            existing.clone()
        };
        let mut retries = 0u8;
        match self
            .settle_claim_target(
                &claim,
                deadline,
                SettlementPolicy::DismissBlockingPending,
                SettlementMode::InlineLaunch,
                &mut retries,
            )
            .await
        {
            ClaimSettlement::Cleared => {
                self.clear_abandoned_claim(scope, thread, None);
                Ok(ReclaimOutcome::Cleared)
            }
            ClaimSettlement::Changed => {
                self.clear_abandoned_claim(scope, thread, Some(orphaned));
                Ok(ReclaimOutcome::Changed)
            }
            ClaimSettlement::StaleAuthority => {
                self.clear_abandoned_claim(scope, thread, Some(orphaned));
                Ok(ReclaimOutcome::NotTracked)
            }
            ClaimSettlement::Pending | ClaimSettlement::Uncertain | ClaimSettlement::Abandoned => {
                if claim.owner.check().is_err() {
                    self.clear_abandoned_claim(scope, thread, Some(orphaned));
                    Ok(ReclaimOutcome::NotTracked)
                } else {
                    Err(owner_unavailable())
                }
            }
        }
    }

    #[cfg(feature = "test-support")]
    pub fn thread_gate_waiters(&self, scope: &HistoryScope, thread: &ChatThreadId) -> usize {
        self.inner
            .threads
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .gate_waiters
            .get(&(scope.space_id.clone(), thread.clone()))
            .copied()
            .unwrap_or(0)
    }

    async fn lock_thread_gate(
        &self,
        scope: &HistoryScope,
        thread: &ChatThreadId,
        budget: &mut CallBudget,
        deadline: Instant,
    ) -> Result<ThreadGateGuard, PortError> {
        let entry = self.thread_gate(scope, thread);
        if let Ok(guard) = entry.mutex.clone().try_lock_owned() {
            return Ok(ThreadGateGuard {
                _entry: entry,
                _guard: guard,
            });
        }
        #[cfg(feature = "test-support")]
        let _wait_guard = {
            let key = (scope.space_id.clone(), thread.clone());
            {
                let mut threads = self
                    .inner
                    .threads
                    .lock()
                    .unwrap_or_else(|error| error.into_inner());
                *threads.gate_waiters.entry(key.clone()).or_insert(0) += 1;
            }
            GateWaitGuard {
                threads: &self.inner.threads,
                key,
            }
        };
        let guard = lock_gate(entry.mutex.clone(), &self.inner.shutdown, budget, deadline).await?;
        Ok(ThreadGateGuard {
            _entry: entry,
            _guard: guard,
        })
    }

    fn active(&self, scope: &HistoryScope, thread: &ChatThreadId) -> Option<Arc<ActiveRun>> {
        self.inner
            .threads
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .active
            .get(&(scope.space_id.clone(), thread.clone()))
            .cloned()
    }

    async fn launch(
        &self,
        mut account: AccountContext,
        request: StartChatRun,
        mut thread: ChatThread,
        predecessor: Option<&ActiveRun>,
        sender: Option<(&PendingCredentialKey, &PendingCredential)>,
        deadline: Instant,
    ) -> Result<LaunchOutcome, PortError> {
        refresh_account(&mut account, deadline)?;
        let predecessor_id = predecessor.map(|previous| &previous.id);
        if self.inner.shutdown.is_cancelled() {
            return Err(owner_unavailable());
        }
        if !request.options.limits.fits(RunLimits::HARD_CEILING) {
            return Err(invalid(ValidationReason::BudgetExceeded));
        }
        if thread.head != request.expected_leaf
            || thread.id != request.thread
            || thread.space != request.scope.space_id
        {
            return Err(invalid(ValidationReason::SourceMismatch));
        }
        let audience = match thread.kind {
            ChatThreadKind::Personal => ChatAudience::Personal,
            ChatThreadKind::SpaceGroup => ChatAudience::Shared,
            ChatThreadKind::KeeperLog => return Err(DomainError::AccessDenied.into()),
        };
        if let Some(existing) = self.active(&request.scope, &request.thread)
            && Some(&existing.id) != predecessor_id
        {
            return Ok(LaunchOutcome::Settled(owner_unavailable()));
        }
        let target_grant = account
            .auth()
            .spaces()
            .get(&request.scope.space_id)
            .ok_or(DomainError::ResourceNotFound)?;
        if target_grant.project_root.is_some()
            || !matches!(
                target_grant.role,
                notarium_core::auth::SpaceRole::Owner | notarium_core::auth::SpaceRole::Editor
            )
        {
            return Err(DomainError::SpaceReadOnly.into());
        }
        let slot = match predecessor {
            Some(previous) => Arc::clone(&previous._slot),
            None => Arc::new(
                Arc::clone(&self.inner.run_slots)
                    .try_acquire_owned()
                    .map_err(|_| {
                        PortError::Domain(DomainError::RateLimited {
                            retry_after_ms: 1_000,
                            budget: BudgetKind::Concurrency,
                        })
                    })?,
            ),
        };
        let run = new_run()?;
        let mut requested = account.auth().spaces().clone();
        for (space_id, grant) in &mut requested {
            grant
                .write_classes
                .retain(|class| matches!(class, DocClass::UserDoc | DocClass::AgentMemory));
            if space_id == &request.scope.space_id
                && let Some(project) = &thread.project_folder
            {
                if let Some(existing) = &grant.project_root
                    && existing != project
                {
                    return Err(DomainError::ResourceNotFound.into());
                }
                grant.project_root = Some(project.clone());
            }
        }
        let auth = account.auth().for_agent_run(
            run.clone(),
            request.scope.space_id.clone(),
            audience,
            requested,
        )?;
        let cancellation = Cancellation::default();
        let admission = bounded(
            &refresh_budget(&account.budget, deadline)?,
            MAINTENANCE_BUDGET,
            cancellation.clone(),
        );
        let launch_deadline = deadline.min(deadline_from(admission.remaining));
        let lease = self.inner.revocations.register_run_with_sender(
            maintenance(refresh_budget(&admission, launch_deadline)?),
            &auth,
            None,
            cancellation.clone(),
            Some((request.scope.clone(), request.thread.clone())),
            sender,
        )?;
        lease.check()?;
        let key = (request.scope.space_id.clone(), request.thread.clone());
        let registration = {
            let mut threads = self
                .inner
                .threads
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            if self.inner.shutdown.is_cancelled() {
                return Ok(LaunchOutcome::Settled(owner_unavailable()));
            }
            let thread_abandoned = threads.abandoned.get(&key).map_or(0, BTreeMap::len);
            if threads.abandoned_len() >= MAX_ABANDONED_CLAIMS
                || thread_abandoned >= MAX_ABANDONED_PER_THREAD
            {
                threads.prune_dead_abandoned();
                let thread_abandoned = threads.abandoned.get(&key).map_or(0, BTreeMap::len);
                let will_reclaim_tracked = predecessor_id.is_none()
                    && thread.active_run.as_ref().is_some_and(|previous| {
                        threads
                            .abandoned
                            .get(&key)
                            .is_some_and(|runs| runs.contains_key(previous))
                    });
                if !will_reclaim_tracked
                    && predecessor_id.is_none()
                    && (threads.abandoned_len() >= MAX_ABANDONED_CLAIMS
                        || thread_abandoned >= MAX_ABANDONED_PER_THREAD)
                {
                    return Ok(LaunchOutcome::Settled(owner_unavailable()));
                }
            }
            threads.admitting.insert(run.clone(), cancellation.clone());
            RunAdmission {
                threads: &self.inner.threads,
                run: &run,
            }
        };
        if predecessor_id.is_none()
            && let Some(previous) = thread.active_run.clone()
        {
            match self
                .reclaim_abandoned_claim(
                    &request.scope,
                    &request.thread,
                    &previous,
                    launch_deadline,
                )
                .await?
            {
                ReclaimOutcome::Cleared => {
                    thread.active_run = None;
                    let saturated = {
                        let mut threads = self
                            .inner
                            .threads
                            .lock()
                            .unwrap_or_else(|error| error.into_inner());
                        if threads.abandoned_len() >= MAX_ABANDONED_CLAIMS
                            || threads.abandoned.get(&key).map_or(0, BTreeMap::len)
                                >= MAX_ABANDONED_PER_THREAD
                        {
                            threads.prune_dead_abandoned();
                        }
                        threads.abandoned_len() >= MAX_ABANDONED_CLAIMS
                            || threads.abandoned.get(&key).map_or(0, BTreeMap::len)
                                >= MAX_ABANDONED_PER_THREAD
                    };
                    if saturated {
                        return Ok(LaunchOutcome::Settled(owner_unavailable()));
                    }
                }
                ReclaimOutcome::Changed => {
                    return Ok(LaunchOutcome::Settled(owner_unavailable()));
                }
                ReclaimOutcome::NotTracked => {}
            }
            lease.check()?;
        }
        let owner = match &self.inner.coordination {
            Coordination::Local => OwnerLease::Local,
            Coordination::Clustered(authority) => {
                let transition = match (predecessor_id, thread.active_run.as_ref()) {
                    (Some(previous), _) => RunOwnershipTransition::Handoff {
                        previous: previous.clone(),
                    },
                    (None, Some(previous)) => RunOwnershipTransition::Recover {
                        previous: previous.clone(),
                    },
                    (None, None) => RunOwnershipTransition::Vacant,
                };
                OwnerLease::Clustered(
                    authority
                        .register_owner(
                            maintenance(refresh_budget(&admission, launch_deadline)?),
                            RunOwnershipRequest {
                                scope: request.scope.clone(),
                                thread: request.thread.clone(),
                                run: run.clone(),
                                transition,
                            },
                            cancellation.clone(),
                        )
                        .await?,
                )
            }
        };
        if self.inner.shutdown.is_cancelled() {
            return Ok(LaunchOutcome::Settled(owner_unavailable()));
        }
        lease.check()?;
        let mut account = self
            .live_account(AccountContext::new(
                account.auth().clone(),
                refresh_budget(&admission, launch_deadline)?,
            ))
            .await?;
        refresh_account(&mut account, launch_deadline)?;
        let auth = auth.intersect_current(account.auth())?;
        let mut ctx = SpaceContext::new(auth, request.scope.clone(), account.budget.clone())?;
        let leaf = self
            .thread_at(ctx.clone(), &request.thread, request.expected_leaf)
            .await?;
        lease.set_thread_cut(leaf.thread.updated_seq);
        owner.check()?;
        lease.check()?;
        if let Some(previous) = leaf.thread.active_run.as_ref()
            && predecessor_id.is_none()
        {
            match self
                .reclaim_abandoned_claim(&request.scope, &request.thread, previous, launch_deadline)
                .await?
            {
                ReclaimOutcome::Cleared => {}
                ReclaimOutcome::Changed => {
                    return Ok(LaunchOutcome::Settled(owner_unavailable()));
                }
                ReclaimOutcome::NotTracked => {
                    if thread.active_run.as_ref() != Some(previous) || !owner.can_recover(previous)
                    {
                        return Ok(LaunchOutcome::Settled(owner_unavailable()));
                    }
                    refresh_account(&mut account, launch_deadline)?;
                    let recovered = self
                        .recover_orphaned_run(
                            &account,
                            &request.scope,
                            &request.thread,
                            previous,
                            || {
                                owner.check()?;
                                lease.check()
                            },
                        )
                        .await?;
                    if recovered != FinishChatRunOutcome::Cleared {
                        return Err(owner_unavailable());
                    }
                }
            }
            owner.check()?;
            lease.check()?;
        }
        ctx.budget = refresh_budget(&ctx.budget, launch_deadline)?;
        ctx = self
            .inner
            .registry
            .control()
            .fence_canonical_effect(account.auth().clone(), ctx, CanonicalEffect::ChatClaim)
            .await?;
        owner.check()?;
        lease.check()?;
        ctx.budget = refresh_budget(&ctx.budget, launch_deadline)?;
        let state = Arc::new(ActiveRun {
            id: run.clone(),
            scope: request.scope.clone(),
            thread: request.thread.clone(),
            admitted_seq: leaf.thread.updated_seq,
            project: thread.project_folder.map(|folder_id| FolderRef {
                space_id: request.scope.space_id.clone(),
                folder_id,
            }),
            kind: thread.kind,
            auth: ctx.auth().clone(),
            owner_auth: account.auth().clone(),
            request: admission.request.clone(),
            options: request.options,
            started: Instant::now(),
            stream: Arc::new(RunStream::new(
                run.clone(),
                request.thread.clone(),
                request.expected_leaf,
                leaf.thread.revision.clone(),
                leaf.thread.updated_seq,
                ctx.auth().taint().clone(),
                self.inner
                    .revocations
                    .thread_redaction_signal(request.scope.clone(), request.thread.clone()),
            )),
            cancellation,
            lease,
            owner: Arc::new(owner),
            _slot: slot,
            admitted: AtomicBool::new(false),
        });
        let previous = {
            let mut threads = self
                .inner
                .threads
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            // Shutdown cancels every published candidate under this same lock.
            if self.inner.shutdown.is_cancelled() {
                return Ok(LaunchOutcome::Settled(owner_unavailable()));
            }
            threads.active.insert(key.clone(), state.clone())
        };
        struct ActiveCandidateGuard<'a> {
            supervisor: &'a AgentRunSupervisor,
            key: ThreadKey,
            run: Arc<ActiveRun>,
            previous: Option<Arc<ActiveRun>>,
            disarmed: bool,
        }
        impl Drop for ActiveCandidateGuard<'_> {
            fn drop(&mut self) {
                if !self.disarmed {
                    self.run.cancellation.cancel();
                    self.supervisor
                        .restore_predecessor(self.key.clone(), self.previous.take());
                }
            }
        }
        let mut candidate_guard = ActiveCandidateGuard {
            supervisor: self,
            key: key.clone(),
            run: Arc::clone(&state),
            previous,
            disarmed: false,
        };
        drop(registration);
        let claim_request = ClaimChatRun {
            thread: request.thread,
            run: run.clone(),
            expected_leaf: request.expected_leaf,
            previous_run: predecessor_id.cloned(),
        };
        // The canonical executor owns the effect lease through commit. A
        // delayed response must not keep a subsequent logout waiting on it.
        let claim = self
            .inner
            .registry
            .engine()
            .claim_active_run(ctx, claim_request.clone())
            .await;
        let claim = match claim {
            Err(first) if queue::unknown_commit(&first) => {
                match self
                    .retry_claim(&state, claim_request, launch_deadline)
                    .await
                {
                    Err(retry) if !queue::unknown_commit(&retry) => Err(first),
                    settled => settled,
                }
            }
            known => known,
        };
        let error = match claim {
            Ok(ClaimChatRunOutcome::Claimed) => {
                self.clear_abandoned_claim(&state.scope, &state.thread, None);
                if let Err(error) = state.owner.check().and_then(|_| state.lease.check()) {
                    error
                } else {
                    candidate_guard.disarmed = true;
                    state.admitted.store(true, Ordering::Release);
                    self.spawn_run(state, RunTaskStart::Admitted(request.expected_leaf));
                    return Ok(LaunchOutcome::Started(run));
                }
            }
            Err(error) if queue::unknown_commit(&error) => error,
            Ok(ClaimChatRunOutcome::Busy(_) | ClaimChatRunOutcome::Changed) => {
                candidate_guard.disarmed = true;
                self.restore_predecessor(key, candidate_guard.previous.take());
                return Ok(LaunchOutcome::Settled(owner_unavailable()));
            }
            Err(error) => {
                candidate_guard.disarmed = true;
                self.restore_predecessor(key, candidate_guard.previous.take());
                return Err(error);
            }
        };

        state.cancellation.cancel();
        let mut launch_internal_retries = 0u8;
        match self
            .settle_unpublished_claim(
                &state,
                launch_deadline,
                SettlementPolicy::PreservePending,
                SettlementMode::InlineLaunch,
                &mut launch_internal_retries,
            )
            .await
        {
            ClaimSettlement::Pending => {
                candidate_guard.disarmed = true;
                self.spawn_run(
                    state,
                    RunTaskStart::DrainOnly {
                        error: error.clone(),
                        predecessor: None,
                    },
                );
                Ok(LaunchOutcome::Draining(error))
            }
            ClaimSettlement::Uncertain => {
                candidate_guard.disarmed = true;
                // Storage has not confirmed whether `state.id` replaced
                // `predecessor` or `predecessor` still owns `active_run_id`.
                // Hand `predecessor` to the background drain worker so if
                // `state.id` observes `Changed`, `predecessor` is drained and
                // cleared rather than permanently stranding `active_run_id`.
                let predecessor = candidate_guard.previous.take();
                self.spawn_run(
                    state,
                    RunTaskStart::DrainOnly {
                        error: error.clone(),
                        predecessor,
                    },
                );
                Ok(LaunchOutcome::Draining(error))
            }
            ClaimSettlement::Changed => {
                candidate_guard.disarmed = true;
                self.restore_predecessor(key, candidate_guard.previous.take());
                Ok(LaunchOutcome::Settled(error))
            }
            ClaimSettlement::Cleared => {
                candidate_guard.disarmed = true;
                self.remove_run(&state);
                Ok(LaunchOutcome::Settled(error))
            }
            ClaimSettlement::Abandoned => {
                candidate_guard.disarmed = true;
                self.record_abandoned_claim(&state);
                if let Some(previous) = candidate_guard.previous.take() {
                    self.restore_predecessor(key, Some(previous));
                } else {
                    self.remove_run(&state);
                }
                Ok(LaunchOutcome::Settled(error))
            }
            ClaimSettlement::StaleAuthority => {
                candidate_guard.disarmed = true;
                self.clear_abandoned_claim(&state.scope, &state.thread, Some(&state.id));
                if let Some(previous) = candidate_guard.previous.take() {
                    self.restore_predecessor(key, Some(previous));
                } else {
                    self.remove_run(&state);
                }
                Ok(LaunchOutcome::Settled(error))
            }
        }
    }

    async fn retry_claim(
        &self,
        run: &ActiveRun,
        request: ClaimChatRun,
        deadline: Instant,
    ) -> Result<ClaimChatRunOutcome, PortError> {
        let remaining = deadline
            .saturating_duration_since(Instant::now())
            .min(MAINTENANCE_BUDGET);
        if remaining.is_zero() {
            return Err(gate_deadline());
        }
        let ctx = run.context(remaining)?;
        let mut ctx = self
            .inner
            .registry
            .control()
            .fence_canonical_effect(run.owner_auth.clone(), ctx, CanonicalEffect::ChatClaim)
            .await?;
        run.owner.check()?;
        run.lease.check()?;
        ctx.budget = refresh_budget(&ctx.budget, deadline)?;
        self.inner
            .registry
            .engine()
            .claim_active_run(ctx, request)
            .await
    }

    /// The thread gate remains held until an uncertain candidate is either
    /// cleared or has proved its claim, bounded by the caller's deadline so
    /// unfinished cleanup is handed off to the detached drain worker instead of
    /// blocking the thread gate past caller budget.
    async fn settle_unpublished_claim(
        &self,
        run: &ActiveRun,
        deadline: Instant,
        policy: SettlementPolicy,
        mode: SettlementMode,
        internal_retries: &mut u8,
    ) -> ClaimSettlement {
        let target = run.claim_target();
        self.settle_claim_target(&target, deadline, policy, mode, internal_retries)
            .await
    }

    async fn settle_claim_target(
        &self,
        run: &ClaimTarget,
        deadline: Instant,
        policy: SettlementPolicy,
        mode: SettlementMode,
        internal_retries: &mut u8,
    ) -> ClaimSettlement {
        const MAX_DRAIN_INTERNAL_RETRIES: u8 = 8;
        fn is_invalid_authority(error: &PortError) -> bool {
            matches!(
                error,
                PortError::Domain(DomainError::ValidationFailed { diagnostic })
                    if diagnostic.reason == ValidationReason::InvalidAuthority
            )
        }
        fn should_retry_cleanup(error: &PortError, internal_retries: &mut u8) -> bool {
            if !queue::retry_cleanup(error) {
                return false;
            }
            if matches!(error, PortError::Internal(_)) {
                if *internal_retries >= MAX_DRAIN_INTERNAL_RETRIES {
                    return false;
                }
                *internal_retries = internal_retries.saturating_add(1);
            }
            true
        }

        let engine = self.inner.registry.engine();
        let request = ChatRunRequest {
            thread: run.thread.clone(),
            expected_run: run.id.clone(),
        };
        let mut delay = Duration::from_millis(25);
        let mut dismiss_rounds = 0u8;
        let mut empty_rechecks = 0u8;
        loop {
            let owner_live = run.owner.check().is_ok();
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return if owner_live && !self.inner.shutdown.is_cancelled() {
                    ClaimSettlement::Uncertain
                } else {
                    ClaimSettlement::Abandoned
                };
            }
            let result = match run.settlement_context_bounded(remaining) {
                Ok(ctx) => engine.finish_run_if_queue_empty(ctx, request.clone()).await,
                Err(error) => Err(error),
            };
            match result {
                // Queue is empty; do not wipe newer submissions registered on another
                // supervisor after `active_run_id` cleared.
                Ok(FinishChatRunOutcome::Cleared) => return ClaimSettlement::Cleared,
                Ok(FinishChatRunOutcome::Changed) => return ClaimSettlement::Changed,
                Ok(FinishChatRunOutcome::Pending)
                    if owner_live
                        && !self.inner.shutdown.is_cancelled()
                        && policy == SettlementPolicy::PreservePending =>
                {
                    return ClaimSettlement::Pending;
                }
                Ok(FinishChatRunOutcome::Pending) if owner_live && dismiss_rounds < 8 => {
                    // Dismiss blocking pending inputs bounded by caller deadline so
                    // `finish_run_if_queue_empty` can clear this live-generation claim
                    // instead of stranding `active_run_id` in storage.
                    dismiss_rounds += 1;
                    let Ok(list_ctx) = run.settlement_context_bounded(
                        deadline.saturating_duration_since(Instant::now()),
                    ) else {
                        return if !self.inner.shutdown.is_cancelled() && run.owner.check().is_ok() {
                            ClaimSettlement::Uncertain
                        } else {
                            ClaimSettlement::Abandoned
                        };
                    };
                    let (items, list_succeeded) = match engine
                        .list_pending_chat_inputs(list_ctx, run.thread.clone())
                        .await
                    {
                        Ok(items) => (items, true),
                        Err(error) => {
                            if is_invalid_authority(&error) {
                                return ClaimSettlement::StaleAuthority;
                            }
                            if should_retry_cleanup(&error, internal_retries)
                                && run.owner.check().is_ok()
                            {
                                if !self.inner.shutdown.is_cancelled() {
                                    // Release the thread gate so `run_task` backs off
                                    // and retries `drain_locked` before dismissing.
                                    return ClaimSettlement::Uncertain;
                                }
                                // During shutdown, `run_task` does not retry `Uncertain`;
                                // fall through to bounded backoff retry until `deadline`.
                                (Vec::new(), false)
                            } else {
                                return ClaimSettlement::Abandoned;
                            }
                        }
                    };
                    if !list_succeeded {
                        // Fall through to bounded exponential backoff below.
                    } else if items.is_empty() {
                        if empty_rechecks < 2 {
                            empty_rechecks += 1;
                            continue;
                        }
                        if run.owner.check().is_err() {
                            return ClaimSettlement::Abandoned;
                        }
                        if !self.inner.shutdown.is_cancelled() {
                            return ClaimSettlement::Uncertain;
                        }
                    } else {
                        empty_rechecks = 0;
                        let mut dismissed_any = false;
                        let mut saw_retryable_err = false;
                        for item in items {
                            if run.owner.check().is_err() {
                                return ClaimSettlement::Abandoned;
                            }
                            let rem = deadline.saturating_duration_since(Instant::now());
                            if rem.is_zero() {
                                return if self.inner.shutdown.is_cancelled() {
                                    ClaimSettlement::Abandoned
                                } else {
                                    ClaimSettlement::Uncertain
                                };
                            }
                            let key = PendingCredentialKey {
                                scope: run.scope.clone(),
                                thread: run.thread.clone(),
                                input: item.id,
                            };
                            let Ok(dismiss_ctx) = run.settlement_context_bounded(rem) else {
                                return if !self.inner.shutdown.is_cancelled()
                                    && run.owner.check().is_ok()
                                {
                                    ClaimSettlement::Uncertain
                                } else {
                                    ClaimSettlement::Abandoned
                                };
                            };
                            match engine
                                .dismiss_chat_input(
                                    dismiss_ctx,
                                    DismissPending {
                                        thread: run.thread.clone(),
                                        input: key.input.clone(),
                                    },
                                )
                                .await
                            {
                                Ok(_) | Err(PortError::Domain(DomainError::ResourceNotFound)) => {
                                    self.inner.revocations.finish_pending(&key);
                                    dismissed_any = true;
                                }
                                Err(err) if is_invalid_authority(&err) => {
                                    return ClaimSettlement::StaleAuthority;
                                }
                                Err(err) if should_retry_cleanup(&err, internal_retries) => {
                                    saw_retryable_err = true;
                                }
                                Err(_) => {}
                            }
                        }
                        if dismissed_any {
                            continue;
                        }
                        if !saw_retryable_err || run.owner.check().is_err() {
                            // Every remaining pending item failed with a non-retryable (or
                            // internal-retry-exhausted) error; abandon instead of looping
                            // indefinitely on `Pending`.
                            return ClaimSettlement::Abandoned;
                        }
                        if !self.inner.shutdown.is_cancelled() {
                            return ClaimSettlement::Uncertain;
                        }
                    }
                }
                Ok(FinishChatRunOutcome::Pending) => {
                    return if self.inner.shutdown.is_cancelled() || !owner_live {
                        ClaimSettlement::Abandoned
                    } else {
                        ClaimSettlement::Pending
                    };
                }
                Err(error) if is_invalid_authority(&error) => {
                    return ClaimSettlement::StaleAuthority;
                }
                Err(error) if !should_retry_cleanup(&error, internal_retries) || !owner_live => {
                    return ClaimSettlement::Abandoned;
                }
                Err(_) => {
                    if mode == SettlementMode::DetachedDrain && !self.inner.shutdown.is_cancelled()
                    {
                        // Release the thread gate in `run_task` before sleeping so
                        // concurrent submissions/redactions are never blocked by
                        // live backoff sleeps on `finish_run_if_queue_empty`.
                        return ClaimSettlement::Uncertain;
                    }
                }
            }
            let wait = delay.min(deadline.saturating_duration_since(Instant::now()));
            if wait.is_zero() {
                return if run.owner.check().is_ok() && !self.inner.shutdown.is_cancelled() {
                    ClaimSettlement::Uncertain
                } else {
                    ClaimSettlement::Abandoned
                };
            }
            if self.inner.shutdown.is_cancelled() {
                tokio::time::sleep(wait).await;
            } else {
                tokio::select! {
                    () = tokio::time::sleep(wait) => (),
                    () = self.inner.shutdown.cancelled() => continue,
                }
            }
            delay = (delay * 2).min(Duration::from_secs(2));
        }
    }

    pub(super) async fn recover_orphaned_run(
        &self,
        account: &AccountContext,
        scope: &HistoryScope,
        thread: &ChatThreadId,
        previous: &AgentRunId,
        mut check_live: impl FnMut() -> Result<(), PortError>,
    ) -> Result<FinishChatRunOutcome, PortError> {
        let op_deadline = deadline_from(account.budget.remaining);
        check_live()?;
        let engine = self.inner.registry.engine();
        let mut bounded_account = account.clone();
        refresh_account(&mut bounded_account, op_deadline)?;
        let mut human = self.detached_input_writer(&bounded_account, scope).await?;
        check_live()?;
        let recovery = ChatRunRequest {
            thread: thread.clone(),
            expected_run: previous.clone(),
        };
        human.budget = refresh_budget(&human.budget, op_deadline)?;
        let first = engine
            .recover_active_run(human.clone(), recovery.clone())
            .await;
        match first {
            Err(error) if queue::unknown_commit(&error) => {
                let retry: Result<FinishChatRunOutcome, PortError> = async {
                    check_live()?;
                    if let Some(effect) = human.canonical_effect() {
                        effect.check()?;
                    }
                    human.budget = refresh_budget(&human.budget, op_deadline)?;
                    engine.recover_active_run(human, recovery).await
                }
                .await;
                match retry {
                    Ok(outcome) => Ok(outcome),
                    Err(retry_err) if queue::unknown_commit(&retry_err) => Err(retry_err),
                    Err(_) => Err(error),
                }
            }
            other => other,
        }
    }

    fn spawn_run(&self, run: Arc<ActiveRun>, start: RunTaskStart) {
        struct RunTaskGuard {
            worker: AgentRunSupervisor,
            run: Arc<ActiveRun>,
            completed: bool,
        }
        impl Drop for RunTaskGuard {
            fn drop(&mut self) {
                if !self.completed {
                    self.run.cancellation.cancel();
                    self.worker
                        .finish_and_remove_run(&self.run, Some(owner_unavailable()));
                }
                #[cfg(feature = "test-support")]
                self.worker
                    .inner
                    .active_tasks
                    .fetch_sub(1, std::sync::atomic::Ordering::AcqRel);
            }
        }
        #[cfg(feature = "test-support")]
        self.inner
            .active_tasks
            .fetch_add(1, std::sync::atomic::Ordering::AcqRel);
        let worker = self.clone();
        // Construct guard BEFORE spawning so dropping the unpolled task on
        // runtime shutdown still releases `active_tasks` and removes `run`.
        let mut guard = RunTaskGuard {
            worker: worker.clone(),
            run,
            completed: false,
        };
        tokio::spawn(async move {
            worker.run_task(&mut guard.run, start).await;
            guard.completed = true;
            drop(guard);
        });
    }

    fn restore_predecessor(&self, key: ThreadKey, predecessor: Option<Arc<ActiveRun>>) {
        let mut threads = self
            .inner
            .threads
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if let Some(predecessor) = predecessor {
            if self.inner.shutdown.is_cancelled() {
                predecessor.cancellation.cancel();
            }
            threads.active.insert(key, predecessor);
        } else {
            threads.active.remove(&key);
        }
    }

    fn remove_run(&self, run: &ActiveRun) {
        let key = (run.scope.space_id.clone(), run.thread.clone());
        let mut state = self
            .inner
            .threads
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if state
            .active
            .get(&key)
            .is_some_and(|active| active.id == run.id)
        {
            state.active.remove(&key);
        }
    }
}

impl ActiveRun {
    fn context(&self, remaining: Duration) -> Result<SpaceContext, PortError> {
        self.owner.check()?;
        self.lease.check()?;
        Ok(SpaceContext::new(
            self.auth.clone(),
            self.scope.clone(),
            CallBudget {
                request: self.request.clone(),
                cancellation: self.cancellation.clone(),
                remaining,
            },
        )?)
    }

    fn cleanup_context(&self) -> Result<SpaceContext, PortError> {
        self.owner.check()?;
        self.settlement_context()
    }

    fn settlement_context(&self) -> Result<SpaceContext, PortError> {
        self.settlement_context_bounded(MAINTENANCE_BUDGET)
    }

    fn settlement_context_bounded(&self, remaining: Duration) -> Result<SpaceContext, PortError> {
        let mut budget = cleanup_budget(&self.request);
        budget.remaining = budget.remaining.min(remaining);
        Ok(SpaceContext::new(
            self.auth.clone(),
            self.scope.clone(),
            budget,
        )?)
    }

    fn command<T>(&self, label: &str, step: u32, input: T) -> Mutation<T> {
        let parts = [
            self.id.as_str().as_bytes(),
            label.as_bytes(),
            &step.to_be_bytes(),
        ];
        Mutation {
            identity: CommandIdentity {
                scope: self.scope.clone(),
                actor: self.auth.principal().clone(),
                key: derive_key("notarium.chats.command.v1", &parts),
                hash: derive_digest("notarium.chats.command-hash.v1", &parts),
            },
            preconditions: Preconditions::default(),
            input,
        }
    }
}

async fn detached<T: Send + 'static>(
    work: impl std::future::Future<Output = Result<T, PortError>> + Send + 'static,
) -> Result<T, PortError> {
    let (reply, receive) = oneshot::channel();
    tokio::spawn(async move {
        let _ = reply.send(work.await);
    });
    receive.await.map_err(|_| owner_unavailable())?
}

pub(super) struct CancelBridge(tokio::task::JoinHandle<()>);

impl CancelBridge {
    pub(super) fn link(source: Cancellation, target: Cancellation) -> Self {
        if source.is_cancelled() {
            target.cancel();
        }
        Self(tokio::spawn(async move {
            source.cancelled().await;
            target.cancel();
        }))
    }
}

impl Drop for CancelBridge {
    fn drop(&mut self) {
        self.0.abort();
    }
}

fn bounded(budget: &CallBudget, limit: Duration, cancellation: Cancellation) -> CallBudget {
    CallBudget {
        request: budget.request.clone(),
        remaining: budget.remaining.min(limit),
        cancellation,
    }
}

fn cleanup_budget(request: &RequestId) -> CallBudget {
    CallBudget {
        request: request.clone(),
        remaining: MAINTENANCE_BUDGET,
        cancellation: Cancellation::default(),
    }
}

fn maintenance(budget: CallBudget) -> MaintenanceContext {
    MaintenanceContext {
        authority: ServiceAuthority::admit(ServicePurpose::Revocation),
        budget,
    }
}

fn invalid(reason: ValidationReason) -> PortError {
    DomainError::validation(reason).into()
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum SettlementPolicy {
    PreservePending,
    DismissBlockingPending,
}

#[derive(Clone)]
pub(super) struct DeadlineContext {
    request: RequestId,
    deadline: Instant,
    cancellation: Cancellation,
}

impl DeadlineContext {
    pub(super) fn from_budget(budget: &CallBudget) -> Self {
        Self {
            request: budget.request.clone(),
            deadline: deadline_from(budget.remaining),
            cancellation: budget.cancellation.clone(),
        }
    }

    pub(super) fn budget(&self) -> Result<CallBudget, PortError> {
        if self.cancellation.is_cancelled() {
            return Err(gate_cancelled());
        }
        let remaining = self.deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(gate_deadline());
        }
        Ok(CallBudget {
            request: self.request.clone(),
            cancellation: self.cancellation.clone(),
            remaining,
        })
    }

    pub(super) fn account(&self, auth: EngineAuthContext) -> Result<AccountContext, PortError> {
        Ok(AccountContext::new(auth, self.budget()?))
    }

    pub(super) fn space(
        &self,
        auth: EngineAuthContext,
        scope: HistoryScope,
    ) -> Result<SpaceContext, PortError> {
        Ok(SpaceContext::new(auth, scope, self.budget()?)?)
    }
}

fn deadline_from(remaining: Duration) -> Instant {
    let now = Instant::now();
    now.checked_add(remaining)
        .unwrap_or_else(|| now + Duration::from_secs(86_400))
}

async fn lock_gate(
    gate: Arc<AsyncMutex<()>>,
    shutdown: &Cancellation,
    budget: &mut CallBudget,
    deadline: Instant,
) -> Result<tokio::sync::OwnedMutexGuard<()>, PortError> {
    if shutdown.is_cancelled() {
        return Err(owner_unavailable());
    }
    if budget.cancellation.is_cancelled() {
        return Err(gate_cancelled());
    }
    if deadline <= Instant::now() {
        return Err(gate_deadline());
    }
    let guard = tokio::select! {
        biased;
        () = shutdown.cancelled() => return Err(owner_unavailable()),
        () = budget.cancellation.cancelled() => return Err(gate_cancelled()),
        () = tokio::time::sleep_until(deadline) => return Err(gate_deadline()),
        guard = gate.lock_owned() => guard,
    };
    if shutdown.is_cancelled() {
        return Err(owner_unavailable());
    }
    if budget.cancellation.is_cancelled() {
        return Err(gate_cancelled());
    }
    let remaining = deadline.saturating_duration_since(Instant::now());
    if remaining.is_zero() {
        return Err(gate_deadline());
    }
    budget.remaining = remaining;
    Ok(guard)
}

fn owner_unavailable() -> PortError {
    PortError::Unavailable(
        OperationalFailure::new(
            derive_digest("notarium.chats.owner-unavailable.v1", &[]),
            CommitEffect::NotCommitted,
            RetryAdvice::Never,
            false,
        )
        .expect("valid retryable owner failure"),
    )
}

fn gate_cancelled() -> PortError {
    PortError::Cancelled(
        OperationalFailure::new(
            derive_digest("notarium.chats.gate-cancelled.v1", &[]),
            CommitEffect::NotCommitted,
            RetryAdvice::Never,
            false,
        )
        .expect("valid gate cancellation failure"),
    )
}

fn gate_deadline() -> PortError {
    PortError::DeadlineExceeded(
        OperationalFailure::new(
            derive_digest("notarium.chats.gate-deadline.v1", &[]),
            CommitEffect::NotCommitted,
            RetryAdvice::Never,
            false,
        )
        .expect("valid gate deadline failure"),
    )
}

fn new_run() -> Result<AgentRunId, PortError> {
    let mut bytes = [0; 16];
    getrandom::fill(&mut bytes).map_err(|_| owner_unavailable())?;
    Ok(AgentRunId::from_bytes(bytes))
}

fn stream_failure(error: &PortError) -> RunFailure {
    match error {
        PortError::Cancelled(_) => RunFailure::Cancelled,
        PortError::DeadlineExceeded(_) => RunFailure::DeadlineExceeded,
        PortError::Domain(DomainError::AuthenticationFailed | DomainError::SpaceReadOnly) => {
            RunFailure::AuthorityRevoked
        }
        PortError::Domain(DomainError::AccessDenied | DomainError::ResourceNotFound) => {
            RunFailure::HistoryUnavailable
        }
        PortError::Domain(DomainError::ValidationFailed { diagnostic })
            if diagnostic.reason == ValidationReason::ProviderContentFiltered =>
        {
            RunFailure::ContentFiltered
        }
        PortError::Domain(DomainError::Provider { .. }) => RunFailure::ProviderUnavailable,
        PortError::Domain(DomainError::ValidationFailed { diagnostic })
            if matches!(
                diagnostic.reason,
                ValidationReason::ProviderConsentRequired
                    | ValidationReason::ClassEgressForbidden
                    | ValidationReason::SourceMismatch
                    | ValidationReason::HistoryIncarnationMismatch
            ) =>
        {
            RunFailure::HistoryUnavailable
        }
        PortError::Domain(DomainError::ValidationFailed { diagnostic })
            if matches!(
                diagnostic.reason,
                ValidationReason::BudgetExceeded | ValidationReason::TokenBudgetExceeded
            ) =>
        {
            RunFailure::BudgetExceeded
        }
        _ => RunFailure::Internal,
    }
}

fn require_write_bearer(auth: &EngineAuthContext) -> Result<(), PortError> {
    if matches!(
        auth.kind(),
        PrincipalKind::Pat | PrincipalKind::OAuth { .. }
    ) && auth.bearer_scope() != Some(BearerScope::Write)
    {
        return Err(DomainError::AccessDenied.into());
    }
    Ok(())
}

#[cfg(test)]
mod gate_tests {
    use super::*;

    #[tokio::test]
    async fn thread_gate_wait_enforces_deadline_deterministically() {
        let gate = Arc::new(AsyncMutex::new(()));
        let shutdown = Cancellation::default();
        let _held = gate.clone().lock_owned().await;

        let mut short_budget = CallBudget {
            request: RequestId::from_bytes([1; 16]),
            cancellation: Cancellation::default(),
            remaining: Duration::from_millis(40),
        };
        let short_deadline = deadline_from(short_budget.remaining);
        let err = tokio::time::timeout(
            Duration::from_secs(2),
            lock_gate(gate, &shutdown, &mut short_budget, short_deadline),
        )
        .await
        .expect("lock_gate deadline branch must fire within bounded timeout")
        .unwrap_err();
        assert!(matches!(err, PortError::DeadlineExceeded(_)), "{err:?}");
    }

    #[tokio::test]
    async fn thread_gate_wait_respects_cancellation_immediately() {
        let gate = Arc::new(AsyncMutex::new(()));
        let shutdown = Cancellation::default();
        let _held = gate.clone().lock_owned().await;

        let cancel = Cancellation::default();
        let mut cancel_budget = CallBudget {
            request: RequestId::from_bytes([2; 16]),
            cancellation: cancel.clone(),
            remaining: Duration::from_secs(5),
        };
        let cancel_deadline = deadline_from(cancel_budget.remaining);
        let wait_fut = lock_gate(gate, &shutdown, &mut cancel_budget, cancel_deadline);
        tokio::pin!(wait_fut);
        // Yield once so `lock_gate` polls and registers its waiter on the contended
        // mutex, then cancel and assert immediate exit inside an explicit timeout.
        let cancel_trigger = cancel.clone();
        let err = tokio::time::timeout(Duration::from_secs(2), async {
            let task = tokio::spawn(async move {
                tokio::task::yield_now().await;
                cancel_trigger.cancel();
            });
            let res = (&mut wait_fut).await;
            task.await.unwrap();
            res
        })
        .await
        .expect("lock_gate cancel branch must fire immediately")
        .unwrap_err();
        assert!(matches!(err, PortError::Cancelled(_)), "{err:?}");
    }

    #[tokio::test]
    async fn thread_gate_wait_subtracts_elapsed_wait_time_from_budget() {
        let gate = Arc::new(AsyncMutex::new(()));
        let shutdown = Cancellation::default();
        let held = gate.clone().lock_owned().await;

        let mut wait_budget = CallBudget {
            request: RequestId::from_bytes([3; 16]),
            cancellation: Cancellation::default(),
            remaining: Duration::from_secs(5),
        };
        let wait_deadline = deadline_from(wait_budget.remaining);
        let release = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(80)).await;
            drop(held);
        });
        let _guard = tokio::time::timeout(
            Duration::from_secs(2),
            lock_gate(gate, &shutdown, &mut wait_budget, wait_deadline),
        )
        .await
        .expect("lock_gate must acquire once holder releases")
        .unwrap();
        release.await.unwrap();
        assert!(
            wait_budget.remaining <= Duration::from_millis(4_940),
            "remaining budget must subtract mutex wait time: {:?}",
            wait_budget.remaining
        );
    }

    #[test]
    fn thread_runs_abandoned_keeps_multiple_runs_per_thread_and_prunes_dead_owners() {
        struct ToggleOwner(std::sync::atomic::AtomicBool);
        impl LiveRunOwner for ToggleOwner {
            fn is_current(&self) -> bool {
                self.0.load(Ordering::Acquire)
            }
            fn prior_owner_fenced(&self, _: &AgentRunId) -> bool {
                false
            }
        }
        let scope = HistoryScope {
            space_id: SpaceId::from_bytes([0x41; 16]),
            incarnation: HistoryIncarnation::from_bytes([0x42; 16]),
        };
        let thread = ChatThreadId::from_bytes([0x43; 16]);
        let key = (scope.space_id.clone(), thread.clone());
        let auth = EngineAuthContext::for_human(notarium_core::auth::VerifiedHuman::attest(
            PrincipalId::from_bytes([0x44; 16]),
            GrantId::from_bytes([0x45; 16]),
            std::collections::BTreeMap::new(),
            false,
        ));
        let owner_r2 = Arc::new(ToggleOwner(std::sync::atomic::AtomicBool::new(true)));
        let owner_p = Arc::new(ToggleOwner(std::sync::atomic::AtomicBool::new(true)));
        struct SharedOwner(Arc<ToggleOwner>);
        impl LiveRunOwner for SharedOwner {
            fn is_current(&self) -> bool {
                self.0.is_current()
            }
            fn prior_owner_fenced(&self, run: &AgentRunId) -> bool {
                self.0.prior_owner_fenced(run)
            }
        }
        let r2 = AgentRunId::from_bytes([0x46; 16]);
        let pred = AgentRunId::from_bytes([0x47; 16]);
        let mut runs = ThreadRuns::default();
        runs.abandoned.entry(key.clone()).or_default().insert(
            r2.clone(),
            ClaimTarget {
                id: r2.clone(),
                scope: scope.clone(),
                thread: thread.clone(),
                auth: auth.clone(),
                request: RequestId::from_bytes([0x48; 16]),
                owner: Arc::new(OwnerLease::Clustered(Box::new(SharedOwner(Arc::clone(
                    &owner_r2,
                ))))),
            },
        );
        runs.abandoned.entry(key.clone()).or_default().insert(
            pred.clone(),
            ClaimTarget {
                id: pred.clone(),
                scope,
                thread,
                auth,
                request: RequestId::from_bytes([0x49; 16]),
                owner: Arc::new(OwnerLease::Clustered(Box::new(SharedOwner(Arc::clone(
                    &owner_p,
                ))))),
            },
        );
        assert_eq!(runs.abandoned_len(), 2);
        assert!(runs.abandoned[&key].contains_key(&r2));
        assert!(runs.abandoned[&key].contains_key(&pred));

        owner_p.0.store(false, Ordering::Release);
        runs.prune_dead_abandoned();
        assert_eq!(runs.abandoned_len(), 1);
        assert!(runs.abandoned[&key].contains_key(&r2));
        assert!(!runs.abandoned[&key].contains_key(&pred));
    }
}
