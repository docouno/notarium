use super::{ChatProposalWitness, ConfirmedEffectKind, RevocationLease};
use crate::{
    DomainError, DomainResult,
    auth::{EngineAuthContext, SecretString},
    error::{CommitEffect, OperationalFailure, PortError, RetryAdvice, ValidationReason},
    ids::*,
    model::{FolderRef, HistoryScope},
    receipt::CommandIdentity,
};
use std::{
    collections::BTreeMap,
    fmt,
    future::Future,
    pin::Pin,
    sync::{
        Arc, Mutex, Weak,
        atomic::{AtomicBool, Ordering},
    },
    task::{Context, Poll, Waker},
    time::Duration,
};

#[derive(Default)]
struct WakerSlab {
    entries: Vec<Option<Waker>>,
    free: Vec<usize>,
    children: Vec<Weak<CancellationState>>,
    parents: Vec<Arc<CancellationState>>,
    propagated: bool,
}

#[derive(Default)]
struct CancellationState {
    cancelled: AtomicBool,
    wakers: Mutex<WakerSlab>,
}

#[derive(Clone, Default)]
pub struct Cancellation(Arc<CancellationState>);
impl Cancellation {
    /// Creates a derived token that is cancelled synchronously whenever `self`
    /// is cancelled (or immediately if `self` is already cancelled), without
    /// cancelling `self` when the child is cancelled independently.
    ///
    /// Retaining the returned child keeps intermediate parent links alive so
    /// transitive chains like `root.child().child()` still propagate `root.cancel()`.
    pub fn child(&self) -> Self {
        let child = Self::default();
        if self.is_cancelled() {
            child.cancel();
            return child;
        }
        {
            let mut guard = self.0.wakers.lock().unwrap_or_else(|e| e.into_inner());
            if self.is_cancelled() {
                drop(guard);
                child.cancel();
                return child;
            }
            guard.children.retain(|weak| weak.strong_count() > 0);
            guard.children.push(Arc::downgrade(&child.0));
        }
        {
            let mut cguard = child.0.wakers.lock().unwrap_or_else(|e| e.into_inner());
            if !child.is_cancelled() {
                cguard.parents.push(Arc::clone(&self.0));
            }
        }
        if self.is_cancelled() {
            child.cancel();
        }
        child
    }

    /// Returns `true` if `candidate` is `self` or an ancestor of `self` in the
    /// parent-retention DAG (preventing strong `Arc` reference cycles).
    fn has_ancestor(&self, candidate: &Arc<CancellationState>) -> bool {
        let mut stack = vec![Arc::clone(&self.0)];
        let mut visited = std::collections::HashSet::new();
        let mut retained = Vec::new();
        while let Some(state) = stack.pop() {
            if Arc::ptr_eq(&state, candidate) {
                return true;
            }
            let addr = Arc::as_ptr(&state) as usize;
            if !visited.insert(addr) {
                continue;
            }
            let parents = {
                let guard = state.wakers.lock().unwrap_or_else(|e| e.into_inner());
                guard.parents.clone()
            };
            retained.push(state);
            stack.extend(parents);
        }
        false
    }

    /// Synchronously links an existing `child` token so cancelling `self`
    /// cancels `child` before `self.cancel()` returns, without cancelling
    /// `self` when `child` is cancelled independently.
    ///
    /// Ignores cyclic edges (where `child` is already `self` or an ancestor of
    /// `self`) so parent-retention pointers remain an acyclic DAG without
    /// leaking strong `Arc` cycles.
    pub fn link_child(&self, child: &Self) {
        static LINK_LOCK: Mutex<()> = Mutex::new(());
        if Arc::ptr_eq(&self.0, &child.0) {
            return;
        }
        if self.is_cancelled() {
            child.cancel();
            return;
        }
        let should_cancel_child = {
            // Serialize cycle checks with DAG edge insertion so concurrent
            // bidirectional `link_child` calls (`a -> b` and `b -> a`) cannot
            // both pass `has_ancestor` and form a strong `Arc` parent cycle.
            // Lock hierarchy stays strictly `LINK_LOCK -> single node.wakers`,
            // and `LINK_LOCK` is always released before any `child.cancel()`.
            let _dag_guard = LINK_LOCK.lock().unwrap_or_else(|e| e.into_inner());
            if self.has_ancestor(&child.0) {
                return;
            }
            let child_ptr = Arc::as_ptr(&child.0);
            let parent_cancelled = {
                let mut guard = self.0.wakers.lock().unwrap_or_else(|e| e.into_inner());
                if self.is_cancelled() {
                    true
                } else {
                    guard.children.retain(|weak| weak.strong_count() > 0);
                    if !guard
                        .children
                        .iter()
                        .any(|weak| std::ptr::eq(weak.as_ptr(), child_ptr))
                    {
                        guard.children.push(Arc::downgrade(&child.0));
                    }
                    false
                }
            };
            if !parent_cancelled {
                let mut cguard = child.0.wakers.lock().unwrap_or_else(|e| e.into_inner());
                if !child.is_cancelled() && !cguard.parents.iter().any(|p| Arc::ptr_eq(p, &self.0))
                {
                    cguard.parents.push(Arc::clone(&self.0));
                }
            }
            parent_cancelled
        };
        // Re-check after wiring parent retention in case `self.cancel()` raced
        // between the two locks.
        if should_cancel_child || self.is_cancelled() {
            child.cancel();
        }
    }

    pub fn cancel(&self) {
        let mut stack = vec![Arc::clone(&self.0)];
        let mut wakers: Vec<Waker> = Vec::new();
        let mut to_finalize: Vec<Arc<CancellationState>> = Vec::new();
        // Retain strong `Arc` handles for every visited node across the entire
        // traversal so no freed `CancellationState` address can be ABA-reused
        // by a concurrently attached child before the loop finishes.
        let mut retained: Vec<Arc<CancellationState>> = Vec::new();
        let mut visited = std::collections::HashSet::new();
        while let Some(state) = stack.pop() {
            let addr = Arc::as_ptr(&state) as usize;
            if !visited.insert(addr) {
                continue;
            }
            let live_children = {
                let mut guard = state.wakers.lock().unwrap_or_else(|e| e.into_inner());
                if guard.propagated {
                    drop(guard);
                    retained.push(state);
                    continue;
                }
                state.cancelled.store(true, Ordering::SeqCst);
                guard.free.clear();
                wakers.extend(std::mem::take(&mut guard.entries).into_iter().flatten());
                // Keep `guard.children` intact until every reachable descendant is
                // marked cancelled so a concurrent parent `cancel()` cannot return
                // before grandchildren observe `is_cancelled() == true`.
                let live: Vec<Arc<CancellationState>> =
                    guard.children.iter().filter_map(Weak::upgrade).collect();
                if live.is_empty() {
                    guard.propagated = true;
                    guard.children.clear();
                    guard.parents.clear();
                }
                live
            };
            if !live_children.is_empty() {
                to_finalize.push(state);
                stack.extend(live_children);
            } else {
                retained.push(state);
            }
        }
        for state in to_finalize {
            let mut guard = state.wakers.lock().unwrap_or_else(|e| e.into_inner());
            guard.propagated = true;
            guard.children.clear();
            guard.parents.clear();
        }
        drop(retained);
        // Wake all collected waiters only after every descendant has been marked
        // cancelled so woken tasks never observe a cancelled parent with an
        // uncancelled child.
        for waker in wakers {
            waker.wake();
        }
    }
    pub fn is_cancelled(&self) -> bool {
        self.0.cancelled.load(Ordering::SeqCst)
    }
    pub fn cancelled(&self) -> Cancelled<'_> {
        Cancelled {
            cancellation: self,
            slot: None,
        }
    }
}
impl fmt::Debug for Cancellation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("Cancellation")
            .field(&self.is_cancelled())
            .finish()
    }
}
pub struct Cancelled<'a> {
    cancellation: &'a Cancellation,
    slot: Option<usize>,
}
impl Unpin for Cancelled<'_> {}
impl Future for Cancelled<'_> {
    type Output = ();
    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<()> {
        if self.cancellation.is_cancelled() {
            return Poll::Ready(());
        }
        let mut guard = self
            .cancellation
            .0
            .wakers
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if self.cancellation.is_cancelled() {
            self.slot = None;
            return Poll::Ready(());
        }
        let waker = cx.waker();
        match self.slot {
            Some(idx) => {
                if let Some(entry) = guard.entries.get_mut(idx) {
                    match entry {
                        Some(existing) if existing.will_wake(waker) => {}
                        _ => *entry = Some(waker.clone()),
                    }
                }
            }
            None => {
                let idx = if let Some(free_idx) = guard.free.pop() {
                    guard.entries[free_idx] = Some(waker.clone());
                    free_idx
                } else {
                    let idx = guard.entries.len();
                    guard.entries.push(Some(waker.clone()));
                    idx
                };
                self.slot = Some(idx);
            }
        }
        Poll::Pending
    }
}
impl Drop for Cancelled<'_> {
    fn drop(&mut self) {
        if let Some(idx) = self.slot.take()
            && !self.cancellation.is_cancelled()
        {
            let mut guard = self
                .cancellation
                .0
                .wakers
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if let Some(entry) = guard.entries.get_mut(idx)
                && entry.take().is_some()
            {
                guard.free.push(idx);
            }
        }
    }
}

#[derive(Clone, Debug)]
pub struct CallBudget {
    pub request: RequestId,
    pub cancellation: Cancellation,
    pub remaining: Duration,
}

/// Credentials are consumed by the authentication owner, never formatted in errors.
pub struct AuthEvidence {
    kind: AuthEvidenceKind,
    secret: SecretString,
    human_management: bool,
    ability_write: bool,
}
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AuthEvidenceKind {
    Session,
    Pat,
    OAuth,
    Oidc,
}
impl AuthEvidence {
    pub fn new(kind: AuthEvidenceKind, secret: String) -> Self {
        Self {
            kind,
            secret: SecretString::new(secret),
            human_management: false,
            ability_write: false,
        }
    }
    pub fn kind(&self) -> AuthEvidenceKind {
        self.kind
    }
    pub fn secret(&self) -> &str {
        self.secret.expose()
    }
    /// Trusted interactive transport explicitly admits human management after
    /// checking its perimeter and CSRF policy. Delegated bearers ignore this bit.
    pub fn with_human_management(mut self) -> Self {
        self.human_management = true;
        self
    }
    pub fn human_management(&self) -> bool {
        self.human_management
    }
    /// Trusted interactive transport explicitly admits ability note authoring
    /// independently from ordinary account/Space management mutations.
    pub fn with_ability_write(mut self) -> Self {
        self.ability_write = true;
        self
    }
    pub fn ability_write(&self) -> bool {
        self.ability_write
    }
}
impl fmt::Debug for AuthEvidence {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AuthEvidence")
            .field("kind", &self.kind)
            .finish_non_exhaustive()
    }
}
#[derive(Debug)]
pub struct PreAuthContext {
    pub budget: CallBudget,
    pub evidence: AuthEvidence,
}
#[derive(Clone, Debug)]
pub struct AccountContext {
    auth: EngineAuthContext,
    pub budget: CallBudget,
}
impl AccountContext {
    pub fn new(auth: EngineAuthContext, budget: CallBudget) -> Self {
        Self { auth, budget }
    }
    pub fn auth(&self) -> &EngineAuthContext {
        &self.auth
    }
    pub fn with_preflight_taint(&self) -> Self {
        Self {
            auth: self.auth.with_preflight_taint(),
            budget: self.budget.clone(),
        }
    }
}
#[derive(Clone, Debug)]
/// Account authority cannot stand in for a specific Space/history admission.
/// ```compile_fail
/// use notarium_core::ports::{AccountContext, SpaceContext};
/// fn admit(account: AccountContext) { let _: SpaceContext = account; }
/// ```
pub struct SpaceContext {
    auth: EngineAuthContext,
    scope: HistoryScope,
    confirmed_chat_step: Option<Arc<ConfirmedChatStep>>,
    canonical_effect: Option<AuthorityGuard>,
    pub budget: CallBudget,
}
impl SpaceContext {
    pub fn new(
        auth: EngineAuthContext,
        scope: HistoryScope,
        budget: CallBudget,
    ) -> DomainResult<Self> {
        if !auth.spaces().contains_key(&scope.space_id)
            && auth.inactive_management_space() != Some(&scope.space_id)
        {
            return Err(DomainError::ResourceNotFound);
        }
        Ok(Self {
            auth,
            scope,
            confirmed_chat_step: None,
            canonical_effect: None,
            budget,
        })
    }
    pub fn auth(&self) -> &EngineAuthContext {
        &self.auth
    }
    pub fn scope(&self) -> &HistoryScope {
        &self.scope
    }
    /// Bind one explicitly confirmed step to this independently authenticated
    /// write context. Cloning the proposal read context cannot clear its taint.
    pub fn with_confirmed_chat_step(
        mut self,
        witness: ChatProposalWitness,
        identity: &CommandIdentity,
    ) -> DomainResult<Self> {
        self.scope.check(&identity.scope)?;
        witness.authorize_writer(&self.auth)?;
        if identity.actor != *self.auth.principal() || self.confirmed_chat_step.is_some() {
            return Err(DomainError::validation(ValidationReason::InvalidAuthority));
        }
        self.confirmed_chat_step = Some(Arc::new(ConfirmedChatStep {
            witness,
            identity: identity.clone(),
            destination: None,
            source_project: None,
            link_target_project: None,
            create_link_targets: None,
        }));
        Ok(self)
    }
    pub fn confirmed_chat_step(&self) -> Option<&Arc<ConfirmedChatStep>> {
        self.confirmed_chat_step.as_ref()
    }
    /// Keep explicit create-link targets in the confirmed plan, including
    /// the observed absence of a project. Authored title links are unbound.
    pub fn with_confirmed_create_link_targets(
        mut self,
        targets: BTreeMap<NoteId, ConfirmedProject>,
    ) -> DomainResult<Self> {
        let step = self
            .confirmed_chat_step
            .as_mut()
            .ok_or_else(|| DomainError::validation(ValidationReason::InvalidAuthority))?;
        if !step.witness.effect_kind().is_create() || step.create_link_targets.is_some() {
            return Err(DomainError::validation(ValidationReason::InvalidAuthority));
        }
        Arc::make_mut(step).create_link_targets = Some(targets);
        Ok(self)
    }
    /// Bind the exact project assignments observed for a source note and
    /// an optional stable link target. An unassigned note is a real observation.
    /// Create and move steps carry their assignments in the destination.
    pub fn with_confirmed_note_projects(
        mut self,
        source: ConfirmedProject,
        link_target: Option<ConfirmedProject>,
    ) -> DomainResult<Self> {
        let step = self
            .confirmed_chat_step
            .as_mut()
            .ok_or_else(|| DomainError::validation(ValidationReason::InvalidAuthority))?;
        let kind = step.witness.effect_kind();
        if step.source_project.is_some()
            || !matches!(
                kind,
                ConfirmedEffectKind::EditNote
                    | ConfirmedEffectKind::TrashNote
                    | ConfirmedEffectKind::RenameNote
                    | ConfirmedEffectKind::Link
            )
            || (link_target.is_some() && kind != ConfirmedEffectKind::Link)
        {
            return Err(DomainError::validation(ValidationReason::InvalidAuthority));
        }
        let step = Arc::make_mut(step);
        step.source_project = Some(source);
        step.link_target_project = link_target;
        Ok(self)
    }
    pub fn with_confirmed_note_destination(
        mut self,
        destination: ConfirmedNoteDestination,
    ) -> DomainResult<Self> {
        if self.scope.space_id != destination.anchor.space_id {
            return Err(DomainError::validation(ValidationReason::ScopeMismatch));
        }
        let step = self
            .confirmed_chat_step
            .as_mut()
            .ok_or_else(|| DomainError::validation(ValidationReason::InvalidAuthority))?;
        let step = Arc::make_mut(step);
        let kind = step.witness.effect_kind();
        if step.destination.is_some()
            || !(kind.is_create() || kind.is_move())
            || kind.is_move() != destination.move_source.is_some()
        {
            return Err(DomainError::validation(ValidationReason::InvalidAuthority));
        }
        step.destination = Some(destination);
        Ok(self)
    }
    /// Bind freshly revalidated Control authority for one bounded operation.
    /// Canonical checks this guard synchronously at each storage boundary.
    pub fn with_canonical_effect(
        mut self,
        current: &AccountContext,
        guard: AuthorityGuard,
    ) -> DomainResult<Self> {
        if self.canonical_effect.is_some() {
            return Err(DomainError::validation(ValidationReason::InvalidAuthority));
        }
        self.auth = self.auth.intersect_current(current.auth())?;
        if !self.auth.spaces().contains_key(&self.scope.space_id) {
            return Err(DomainError::ResourceNotFound);
        }
        self.budget = current.budget.clone();
        self.canonical_effect = Some(guard);
        Ok(self)
    }
    pub fn canonical_effect(&self) -> Option<&AuthorityGuard> {
        self.canonical_effect.as_ref()
    }
    pub fn restrict_to_project(mut self, project: &FolderRef) -> DomainResult<Self> {
        if self.scope.space_id != project.space_id {
            return Err(DomainError::validation(ValidationReason::ScopeMismatch));
        }
        self.auth = self.auth.restrict_to_project(project)?;
        if !self.auth.spaces().contains_key(&self.scope.space_id) {
            return Err(DomainError::ResourceNotFound);
        }
        Ok(self)
    }
    pub fn restrict_read_classes(
        mut self,
        allowed: &std::collections::BTreeSet<crate::classes::DocClass>,
    ) -> DomainResult<Self> {
        self.auth = self
            .auth
            .restrict_read_classes(&self.scope.space_id, allowed)?;
        if !self.auth.spaces().contains_key(&self.scope.space_id) {
            return Err(DomainError::ResourceNotFound);
        }
        Ok(self)
    }
    pub fn with_preflight_taint(&self) -> Self {
        Self {
            auth: self.auth.with_preflight_taint(),
            scope: self.scope.clone(),
            confirmed_chat_step: None,
            canonical_effect: None,
            budget: self.budget.clone(),
        }
    }
    pub fn with_staged_taint(&self) -> Self {
        Self {
            auth: self.auth.with_staged_taint(),
            scope: self.scope.clone(),
            confirmed_chat_step: self.confirmed_chat_step.clone(),
            canonical_effect: self.canonical_effect.clone(),
            budget: self.budget.clone(),
        }
    }
    pub fn commit_staged_taint(&self, staged: &Self) {
        self.auth.taint().merge(staged.auth.taint());
    }
    pub fn check_current(&self, current: &HistoryScope) -> DomainResult<()> {
        current.check(&self.scope)
    }
}

/// Carry the freshly registered revocation lease and deadline to each
/// Canonical storage boundary for synchronous O(1) validity checks.
#[derive(Clone)]
pub struct AuthorityGuard {
    cancellation: Cancellation,
    deadline: Option<std::time::Instant>,
    lease: Arc<dyn RevocationLease>,
}

impl AuthorityGuard {
    pub fn new(
        cancellation: Cancellation,
        deadline: Option<std::time::Instant>,
        lease: Arc<dyn RevocationLease>,
    ) -> Self {
        Self {
            cancellation,
            deadline,
            lease,
        }
    }

    pub fn cancellation(&self) -> &Cancellation {
        &self.cancellation
    }

    /// Check authority synchronously without blocking on cross-service locks.
    pub fn check(&self) -> Result<(), PortError> {
        self.lease.check()?;
        if self.cancellation.is_cancelled() {
            return Err(PortError::Cancelled(
                OperationalFailure::new(
                    ContentDigest::from_bytes([0xA1; 32]),
                    CommitEffect::NotCommitted,
                    RetryAdvice::Never,
                    false,
                )
                .expect("non-retryable operational failure"),
            ));
        }
        if self
            .deadline
            .is_some_and(|at| std::time::Instant::now() >= at)
        {
            return Err(PortError::DeadlineExceeded(
                OperationalFailure::new(
                    ContentDigest::from_bytes([0xA2; 32]),
                    CommitEffect::NotCommitted,
                    RetryAdvice::Never,
                    false,
                )
                .expect("non-retryable operational failure"),
            ));
        }
        Ok(())
    }
}

impl fmt::Debug for AuthorityGuard {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AuthorityGuard").finish_non_exhaustive()
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum CanonicalEffect {
    ExternalCorpusWrite,
    AgentRuntimeWrite,
    AbilityAuthoring,
    ConfirmedProposal,
    ChatInput,
    ChatInputWithSpaces(Vec<SpaceId>),
    ChatClaim,
    ChatRollback,
    ChatRedaction,
    ChatStop,
}

/// Observed project membership for a confirmed chat step target.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ConfirmedProject {
    Unassigned,
    Project(FolderId),
}
impl ConfirmedProject {
    pub fn from_option(project: Option<FolderId>) -> Self {
        match project {
            Some(id) => Self::Project(id),
            None => Self::Unassigned,
        }
    }
    pub fn as_option(&self) -> Option<&FolderId> {
        match self {
            Self::Unassigned => None,
            Self::Project(id) => Some(id),
        }
    }
}

/// The step identity and source witness travel together on the trusted writer
/// context. Neither is accepted from transport payloads.
#[derive(Clone, Debug)]
pub struct ConfirmedChatStep {
    witness: ChatProposalWitness,
    identity: CommandIdentity,
    destination: Option<ConfirmedNoteDestination>,
    source_project: Option<ConfirmedProject>,
    link_target_project: Option<ConfirmedProject>,
    create_link_targets: Option<BTreeMap<NoteId, ConfirmedProject>>,
}
impl ConfirmedChatStep {
    pub fn witness(&self) -> &ChatProposalWitness {
        &self.witness
    }
    pub fn identity(&self) -> &CommandIdentity {
        &self.identity
    }
    pub fn destination(&self) -> Option<&ConfirmedNoteDestination> {
        self.destination.as_ref()
    }
    pub fn move_source(&self) -> Option<&ConfirmedMoveSource> {
        self.destination()?.move_source.as_ref()
    }
    /// Absent when the step does not target a pre-existing source note.
    pub fn source_project(&self) -> Option<&ConfirmedProject> {
        self.source_project
            .as_ref()
            .or_else(|| self.move_source().map(|source| &source.project))
    }
    /// Absent for authored names without a stable target.
    pub fn link_target_project(&self) -> Option<&ConfirmedProject> {
        self.link_target_project.as_ref()
    }
    pub fn create_link_targets(&self) -> Option<&BTreeMap<NoteId, ConfirmedProject>> {
        self.create_link_targets.as_ref()
    }
}

/// The exact approved folder anchor and the path components observed absent.
/// A move also guards its source before any missing folders can be created.
#[derive(Clone, Debug)]
pub struct ConfirmedNoteDestination {
    pub anchor: FolderRef,
    pub anchor_revision: RevisionId,
    pub anchor_path: String,
    pub anchor_ancestors: Vec<FolderId>,
    pub anchor_ancestor_revisions: Vec<RevisionId>,
    pub anchor_project: Option<FolderId>,
    pub missing_suffix: String,
    pub move_source: Option<ConfirmedMoveSource>,
}

/// A move may keep its revision while a new project changes its scope.
#[derive(Clone, Debug)]
pub struct ConfirmedMoveSource {
    pub note: NoteId,
    pub revision: RevisionId,
    pub project: ConfirmedProject,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ServicePurpose {
    Projection,
    Search,
    EventPublication,
    Revocation,
    ProviderRecovery,
    Scheduler,
    Telemetry,
    Backup,
    Restore,
    Fsck,
    CollabRecovery,
    ChatRecovery,
}
#[derive(Clone, Debug)]
/// Service authority is never parsed from an external request.
/// ```compile_fail
/// use notarium_core::ports::ServiceAuthority;
/// let _: ServiceAuthority = serde_json::from_str("{}").unwrap();
/// ```
pub struct ServiceAuthority {
    purpose: ServicePurpose,
}
impl ServiceAuthority {
    /// Trusted composition/admission owner only; not an external request constructor.
    pub fn admit(purpose: ServicePurpose) -> Self {
        Self { purpose }
    }
    pub fn require(&self, purpose: ServicePurpose) -> DomainResult<()> {
        if self.purpose == purpose {
            Ok(())
        } else {
            Err(DomainError::validation(ValidationReason::InvalidAuthority))
        }
    }
}
#[derive(Clone, Debug)]
pub struct MaintenanceContext {
    pub authority: ServiceAuthority,
    pub budget: CallBudget,
}

#[cfg(test)]
mod tests {
    use super::Cancellation;

    #[test]
    fn child_cancellation_propagates_synchronously_without_cancelling_parent() {
        let root = Cancellation::default();
        let mid = root.child();
        let leaf = mid.child();
        let sibling = root.child();

        sibling.cancel();
        assert!(sibling.is_cancelled());
        assert!(!root.is_cancelled());
        assert!(!mid.is_cancelled());
        assert!(!leaf.is_cancelled());

        root.cancel();
        assert!(root.is_cancelled());
        assert!(mid.is_cancelled());
        assert!(leaf.is_cancelled());

        let late_child = root.child();
        assert!(late_child.is_cancelled());
    }

    #[test]
    fn child_chain_survives_dropped_intermediate_and_supports_multi_parent_link() {
        let root = Cancellation::default();
        let leaf = root.child().child();
        assert!(!leaf.is_cancelled());
        root.cancel();
        assert!(
            leaf.is_cancelled(),
            "dropping intermediate token in root.child().child() must not break propagation"
        );

        let p1 = Cancellation::default();
        let p2 = Cancellation::default();
        let shared = p1.child();
        p2.link_child(&shared);
        p2.cancel();
        assert!(shared.is_cancelled());
        assert!(!p1.is_cancelled());
    }

    #[test]
    fn parent_waker_observes_child_already_cancelled() {
        use std::future::Future;
        use std::pin::Pin;
        use std::sync::{
            Arc,
            atomic::{AtomicBool, Ordering},
        };
        use std::task::{Context, Wake, Waker};

        struct CheckWaker {
            child: Cancellation,
            saw_child_cancelled: AtomicBool,
        }
        impl Wake for CheckWaker {
            fn wake(self: Arc<Self>) {
                self.saw_child_cancelled
                    .store(self.child.is_cancelled(), Ordering::SeqCst);
            }
        }

        let root = Cancellation::default();
        let leaf = root.child().child();
        let check = Arc::new(CheckWaker {
            child: leaf.clone(),
            saw_child_cancelled: AtomicBool::new(false),
        });
        let waker = Waker::from(Arc::clone(&check));
        let mut cx = Context::from_waker(&waker);
        let mut fut = root.cancelled();
        assert!(Pin::new(&mut fut).poll(&mut cx).is_pending());

        root.cancel();
        assert!(
            check.saw_child_cancelled.load(Ordering::SeqCst),
            "parent waiter must observe descendants already cancelled when woken"
        );
    }

    #[test]
    fn link_child_rejects_multi_hop_cycles_without_leaking_arcs() {
        let a = Cancellation::default();
        let b = a.child();
        let c = b.child();
        // Attempting to close a length-2 or length-3 cycle must be ignored so
        // strong parent-retention Arcs cannot leak when tokens drop uncancelled.
        b.link_child(&a);
        c.link_child(&a);
        let weak_a = std::sync::Arc::downgrade(&a.0);
        let weak_b = std::sync::Arc::downgrade(&b.0);
        let weak_c = std::sync::Arc::downgrade(&c.0);
        drop((a, b, c));
        assert!(
            weak_a.upgrade().is_none() && weak_b.upgrade().is_none() && weak_c.upgrade().is_none(),
            "rejected cyclic link_child must not leak CancellationState Arcs"
        );
    }

    #[test]
    fn link_child_concurrent_bidirectional_never_leaks_arcs() {
        for _ in 0..64 {
            let a = Cancellation::default();
            let b = Cancellation::default();
            let weak_a = std::sync::Arc::downgrade(&a.0);
            let weak_b = std::sync::Arc::downgrade(&b.0);
            let barrier = std::sync::Arc::new(std::sync::Barrier::new(2));
            let a1 = a.clone();
            let b1 = b.clone();
            let bar1 = std::sync::Arc::clone(&barrier);
            let t1 = std::thread::spawn(move || {
                bar1.wait();
                a1.link_child(&b1);
            });
            let a2 = a.clone();
            let b2 = b.clone();
            let bar2 = std::sync::Arc::clone(&barrier);
            let t2 = std::thread::spawn(move || {
                bar2.wait();
                b2.link_child(&a2);
            });
            t1.join().unwrap();
            t2.join().unwrap();
            drop((a, b));
            assert!(
                weak_a.upgrade().is_none() && weak_b.upgrade().is_none(),
                "concurrent bidirectional link_child must never form a strong Arc cycle"
            );
        }
    }
}
