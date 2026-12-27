use notarium_agents::revocation::RevocationHub;
use notarium_canonical::CanonicalStore;
use notarium_core::{
    DomainError,
    classes::{ClassEgressFence, ClassifiedMetadata, ContentPart},
    document::ChunkDescriptor,
    error::{CommitEffect, OperationalFailure, PortError, RetryAdvice, ValidationReason},
    ids::*,
    model::{FolderRef, Lifecycle, NoteRef, SnapshotCut},
    ports::*,
    query::*,
    receipt::CausalBasis,
    span::ByteSpan,
    value::ScalarValue,
};
use std::{
    collections::BTreeMap,
    sync::atomic::{AtomicBool, AtomicUsize, Ordering},
    sync::{Arc, Mutex, OnceLock},
};
use tokio::sync::oneshot;

pub struct TestEngine(pub CanonicalStore, pub Arc<ProjectionFixtures>);

pub struct TestRevocations(pub Arc<RevocationHub>, pub Arc<ProjectionFixtures>);

struct ObservingLease {
    inner: Box<dyn RevocationLease>,
    fixtures: Arc<ProjectionFixtures>,
}

impl RevocationLease for ObservingLease {
    fn check(&self) -> Result<(), PortError> {
        self.fixtures
            .admitted_sql_effects
            .fetch_add(1, Ordering::Relaxed);
        self.inner.check()
    }
}

impl SessionRevocationPort for TestRevocations {
    fn register(
        &self,
        ctx: MaintenanceContext,
        selectors: Vec<VersionedSelector>,
        cancellation: Cancellation,
    ) -> PortFuture<'_, Box<dyn RevocationLease>> {
        let fixtures = Arc::clone(&self.1);
        Box::pin(async move {
            let inner = self.0.register(ctx, selectors, cancellation).await?;
            Ok(Box::new(ObservingLease { inner, fixtures }) as Box<dyn RevocationLease>)
        })
    }

    fn is_active(&self, selector: &RevocationSelector) -> bool {
        self.0.is_active(selector)
    }

    fn revoke(
        &self,
        ctx: MaintenanceContext,
        selector: RevocationSelector,
        authority_version: AuthorityVersion,
        reason: RevocationReason,
    ) -> PortFuture<'_, ()> {
        self.0.revoke(ctx, selector, authority_version, reason)
    }

    fn subscribe(&self, subscriber: Arc<dyn RevocationSubscriber>) {
        self.0.subscribe(subscriber);
    }
}

#[derive(Default)]
pub struct ProjectionFixtures {
    pub(super) real: OnceLock<super::real_reads::DerivedReads>,
    pub admitted_sql_effects: AtomicUsize,
    pub(super) get_note_calls: AtomicUsize,
    pub(super) note_metadata_calls: AtomicUsize,
    pub(super) note_metadata_batch_calls: AtomicUsize,
    pub(super) swap_next_note_metadata_batch_for_test: AtomicBool,
    pub(super) override_metadata_batch_scope:
        Mutex<Option<(SpaceId, NoteId, notarium_core::model::HistoryScope)>>,
    pub(super) override_metadata_batch_hits: AtomicUsize,
    pub(super) fail_next_project_counts: Mutex<Option<DomainError>>,
    pub(super) fail_next_query_graph: Mutex<Option<DomainError>>,
    pub(super) fail_next_query_view: Mutex<Option<DomainError>>,
    pub(super) fail_next_search: Mutex<Option<DomainError>>,
    pub(super) note_delete_calls: AtomicUsize,
    pub(super) project_bootstraps: AtomicUsize,
    after_project_bootstrap: Mutex<Option<MutationPause>>,
    before_child_folders: Mutex<Option<MutationPause>>,
    after_child_folders: Mutex<Option<MutationPause>>,
    pub(super) fail_next_child_folders: Mutex<Option<DomainError>>,
    seed: Mutex<Option<ProjectionFixture>>,
    directory: Mutex<BTreeMap<EffectiveReadId, NoteQuery>>,
    before_note_read: Mutex<Option<MutationPause>>,
    before_note_metadata: Mutex<Option<MutationPause>>,
    before_note_metadata_for: Mutex<Option<(NoteId, MutationPause)>>,
    before_note_metadata_batch: Mutex<Option<MutationPause>>,
    before_note_metadata_batch_exact: Mutex<Option<MutationPause>>,
    before_note_delete: Mutex<Option<MutationPause>>,
    before_note_move: Mutex<Option<MutationPause>>,
    before_note_write: Mutex<Option<MutationPause>>,
    after_note_write: Mutex<Option<MutationPause>>,
    before_folder_lookup: Mutex<Option<MutationPause>>,
    before_folder_write: Mutex<Option<MutationPause>>,
    after_folder_write: Mutex<Option<MutationPause>>,
    rejected_note_edit: Mutex<Option<MutationPause>>,
    before_memory_append: Mutex<Option<MutationPause>>,
    after_memory_append: Mutex<Option<MutationPause>>,
    lose_note_edit_ack: Mutex<bool>,
    lose_note_create_acks: Mutex<usize>,
    fail_nth_create_note_not_committed: Mutex<Option<usize>>,
    fail_next_move_note_not_committed: Mutex<bool>,
    fail_next_link_not_committed: Mutex<bool>,
    fail_nth_link_many_not_committed: Mutex<Option<usize>>,
    pub fail_create_at: Mutex<Option<(NoteId, DomainError)>>,
    pub fail_next_create_domain: Mutex<Option<DomainError>>,
    pub fail_next_move_domain: Mutex<Option<DomainError>>,
    pub create_note_at_calls: std::sync::atomic::AtomicUsize,
    pub fail_next_edit_domain: Mutex<Option<DomainError>>,
    pub fail_next_link_domain: Mutex<Option<DomainError>>,
    pub fail_next_folder_domain: Mutex<Option<DomainError>>,
    pub fail_next_memory_domain: Mutex<Option<DomainError>>,
    pub fail_next_delete_domain: Mutex<Option<DomainError>>,
    pub fail_next_resolve_folder_domain: Mutex<Option<DomainError>>,
    pub last_create_at_domain_error: Mutex<Option<DomainError>>,
    pub on_domain_fault: Mutex<Option<Box<dyn FnOnce() + Send>>>,
    pub fail_link_many_item_domain: Mutex<Option<(usize, DomainError)>>,
    pub fail_note_metadata_for: Mutex<Option<(NoteId, DomainError)>>,
    pub fail_get_note_for: Mutex<Option<(NoteId, DomainError)>>,
    lose_chat_append_acks: Mutex<usize>,
    before_chat_consume: Mutex<Option<MutationPause>>,
    before_chat_hydration: Mutex<Option<MutationPause>>,
    chat_consume: Mutex<ChatConsumeFixture>,
    before_chat_submit: Mutex<Option<MutationPause>>,
    before_chat_lookup: Mutex<Option<MutationPause>>,
    before_chat_redact: Mutex<Option<MutationPause>>,
    pub lose_redaction_acks: Mutex<usize>,
    before_chat_rollback: Mutex<Option<MutationPause>>,
    before_chat_claim: Mutex<Option<MutationPause>>,
    after_chat_claim: Mutex<Option<MutationPause>>,
    arm_pause_chat_read_after_cleared: Mutex<Option<MutationPause>>,
    before_chat_read: Mutex<Option<MutationPause>>,
    submit_unknown_then_not_committed: Mutex<u8>,
    lose_claim_acks: Mutex<usize>,
    pub fail_claim_unknown_without_commit: Mutex<usize>,
    lose_finish_acks: Mutex<usize>,
    pub fail_finish_once: Mutex<bool>,
    pub fail_finish_other_run_sleep_deadline: Mutex<Option<AgentRunId>>,
    pub observed_finish_outcomes: Mutex<Vec<(AgentRunId, FinishChatRunOutcome)>>,
    pub list_pending_faults: Mutex<std::collections::VecDeque<Option<PortError>>>,
    pub lose_dismiss_ack_once: Mutex<bool>,
    pub dismiss_calls: std::sync::atomic::AtomicUsize,
}

#[derive(Default)]
struct ChatConsumeFixture {
    attempts: Option<Vec<Mutation<ConsumePending>>>,
    lose_ack_once: bool,
}

struct MutationPause {
    entered: oneshot::Sender<Cancellation>,
    release: oneshot::Receiver<()>,
}

impl MutationPause {
    fn install(
        slot: &Mutex<Option<Self>>,
    ) -> (oneshot::Receiver<Cancellation>, oneshot::Sender<()>) {
        let (entered, observed) = oneshot::channel();
        let (resume, release) = oneshot::channel();
        assert!(
            slot.lock()
                .unwrap()
                .replace(Self { entered, release })
                .is_none()
        );
        (observed, resume)
    }

    async fn enter(slot: &Mutex<Option<Self>>, cancellation: Cancellation) {
        let pause = slot.lock().unwrap().take();
        if let Some(pause) = pause {
            let _ = pause.entered.send(cancellation);
            let _ = pause.release.await;
        }
    }
}

#[derive(Clone)]
pub struct ProjectionFixture {
    pub view_owner: NoteRef,
    pub notes: Vec<NoteId>,
}

impl ProjectionFixtures {
    pub fn pause_after_project_bootstrap(
        &self,
    ) -> (oneshot::Receiver<Cancellation>, oneshot::Sender<()>) {
        MutationPause::install(&self.after_project_bootstrap)
    }

    pub fn pause_child_folders(&self) -> (oneshot::Receiver<Cancellation>, oneshot::Sender<()>) {
        MutationPause::install(&self.before_child_folders)
    }

    pub fn pause_after_child_folders(
        &self,
    ) -> (oneshot::Receiver<Cancellation>, oneshot::Sender<()>) {
        MutationPause::install(&self.after_child_folders)
    }

    pub fn pause_note_metadata(&self) -> (oneshot::Receiver<Cancellation>, oneshot::Sender<()>) {
        MutationPause::install(&self.before_note_metadata)
    }

    pub fn pause_note_metadata_for(
        &self,
        note: NoteId,
    ) -> (oneshot::Receiver<Cancellation>, oneshot::Sender<()>) {
        let (entered, observed) = oneshot::channel();
        let (resume, release) = oneshot::channel();
        assert!(
            self.before_note_metadata_for
                .lock()
                .unwrap()
                .replace((note, MutationPause { entered, release }))
                .is_none()
        );
        (observed, resume)
    }

    pub fn pause_note_metadata_batch(
        &self,
    ) -> (oneshot::Receiver<Cancellation>, oneshot::Sender<()>) {
        MutationPause::install(&self.before_note_metadata_batch)
    }

    pub fn pause_note_metadata_batch_exact(
        &self,
    ) -> (oneshot::Receiver<Cancellation>, oneshot::Sender<()>) {
        MutationPause::install(&self.before_note_metadata_batch_exact)
    }

    pub fn pause_note_read(&self) -> (oneshot::Receiver<Cancellation>, oneshot::Sender<()>) {
        MutationPause::install(&self.before_note_read)
    }

    pub fn pause_note_delete(&self) -> (oneshot::Receiver<Cancellation>, oneshot::Sender<()>) {
        MutationPause::install(&self.before_note_delete)
    }

    pub fn pause_chat_lookup(&self) -> (oneshot::Receiver<Cancellation>, oneshot::Sender<()>) {
        MutationPause::install(&self.before_chat_lookup)
    }

    pub fn pause_chat_redaction(&self) -> (oneshot::Receiver<Cancellation>, oneshot::Sender<()>) {
        MutationPause::install(&self.before_chat_redact)
    }

    pub fn pause_chat_rollback(&self) -> (oneshot::Receiver<Cancellation>, oneshot::Sender<()>) {
        MutationPause::install(&self.before_chat_rollback)
    }

    pub fn pause_chat_read(&self) -> (oneshot::Receiver<Cancellation>, oneshot::Sender<()>) {
        MutationPause::install(&self.before_chat_read)
    }

    pub fn fail_chat_submit_unknown_then_not_committed(&self) {
        *self.submit_unknown_then_not_committed.lock().unwrap() = 2;
    }

    pub fn pause_peer_head_refresh_after_finish_cleared(
        &self,
    ) -> (oneshot::Receiver<Cancellation>, oneshot::Sender<()>) {
        MutationPause::install(&self.arm_pause_chat_read_after_cleared)
    }

    pub fn pause_rejected_note_edit(
        &self,
    ) -> (oneshot::Receiver<Cancellation>, oneshot::Sender<()>) {
        MutationPause::install(&self.rejected_note_edit)
    }

    pub fn pause_note_move(&self) -> (oneshot::Receiver<Cancellation>, oneshot::Sender<()>) {
        MutationPause::install(&self.before_note_move)
    }

    pub fn pause_before_note_write(
        &self,
    ) -> (oneshot::Receiver<Cancellation>, oneshot::Sender<()>) {
        MutationPause::install(&self.before_note_write)
    }

    pub fn pause_after_note_write(&self) -> (oneshot::Receiver<Cancellation>, oneshot::Sender<()>) {
        MutationPause::install(&self.after_note_write)
    }

    pub fn pause_folder_lookup(&self) -> (oneshot::Receiver<Cancellation>, oneshot::Sender<()>) {
        MutationPause::install(&self.before_folder_lookup)
    }

    pub fn pause_after_folder_write(
        &self,
    ) -> (oneshot::Receiver<Cancellation>, oneshot::Sender<()>) {
        MutationPause::install(&self.after_folder_write)
    }

    pub fn pause_folder_write(&self) -> (oneshot::Receiver<Cancellation>, oneshot::Sender<()>) {
        MutationPause::install(&self.before_folder_write)
    }

    pub fn pause_memory_append(&self) -> (oneshot::Receiver<Cancellation>, oneshot::Sender<()>) {
        MutationPause::install(&self.before_memory_append)
    }

    pub fn pause_after_memory_append(
        &self,
    ) -> (oneshot::Receiver<Cancellation>, oneshot::Sender<()>) {
        MutationPause::install(&self.after_memory_append)
    }

    pub fn lose_next_note_edit_ack(&self) {
        *self.lose_note_edit_ack.lock().unwrap() = true;
    }

    pub fn lose_note_create_acks(&self, count: usize) {
        *self.lose_note_create_acks.lock().unwrap() = count;
    }

    pub fn fail_next_create_note_not_committed(&self) {
        self.fail_nth_create_note_not_committed(1);
    }

    /// Fail the 1-based `nth` `create_note` call with `DeadlineExceeded(NotCommitted)`.
    pub fn fail_nth_create_note_not_committed(&self, nth: usize) {
        assert!(nth >= 1);
        *self.fail_nth_create_note_not_committed.lock().unwrap() = Some(nth);
    }

    /// Fail the next `move_note` call with `DeadlineExceeded(NotCommitted)`.
    pub fn fail_next_move_note_not_committed(&self) {
        *self.fail_next_move_note_not_committed.lock().unwrap() = true;
    }

    pub fn fail_next_link_not_committed(&self) {
        *self.fail_next_link_not_committed.lock().unwrap() = true;
    }

    /// Fail the 1-based `nth` `link_many` call with `DeadlineExceeded(NotCommitted)`.
    pub fn fail_nth_link_many_not_committed(&self, nth: usize) {
        assert!(nth >= 1);
        *self.fail_nth_link_many_not_committed.lock().unwrap() = Some(nth);
    }

    pub fn lose_chat_append_acks(&self, count: usize) {
        *self.lose_chat_append_acks.lock().unwrap() = count;
    }

    pub fn pause_chat_consume(&self) -> (oneshot::Receiver<Cancellation>, oneshot::Sender<()>) {
        MutationPause::install(&self.before_chat_consume)
    }

    pub fn pause_chat_hydration(&self) -> (oneshot::Receiver<Cancellation>, oneshot::Sender<()>) {
        MutationPause::install(&self.before_chat_hydration)
    }

    pub fn trace_chat_consume_with_lost_ack(&self) {
        let mut fixture = self.chat_consume.lock().unwrap();
        assert!(fixture.attempts.replace(Vec::new()).is_none());
        fixture.lose_ack_once = true;
    }

    pub fn chat_consume_attempts(&self) -> Vec<Mutation<ConsumePending>> {
        self.chat_consume.lock().unwrap().attempts.take().unwrap()
    }

    pub fn pause_chat_submit(&self) -> (oneshot::Receiver<Cancellation>, oneshot::Sender<()>) {
        MutationPause::install(&self.before_chat_submit)
    }

    pub fn pause_chat_claim(&self) -> (oneshot::Receiver<Cancellation>, oneshot::Sender<()>) {
        MutationPause::install(&self.before_chat_claim)
    }

    pub fn pause_and_lose_chat_claim_acks(
        &self,
        count: usize,
    ) -> (oneshot::Receiver<Cancellation>, oneshot::Sender<()>) {
        *self.lose_claim_acks.lock().unwrap() = count;
        MutationPause::install(&self.after_chat_claim)
    }

    pub fn lose_chat_finish_acks(&self, count: usize) {
        *self.lose_finish_acks.lock().unwrap() = count;
    }

    pub fn pause_active_sql_effect(
        store: &CanonicalStore,
    ) -> (oneshot::Receiver<Cancellation>, oneshot::Sender<()>) {
        let (entered_tx, entered_rx) = oneshot::channel();
        let (release_tx, release_rx) = oneshot::channel();
        *store
            .writer_faults()
            .expect("writer faults enabled in tests")
            .active_sql_pause_once
            .lock()
            .unwrap() = Some(notarium_canonical::writer::ActiveSqlPauseGate {
            entered: entered_tx,
            release: release_rx,
        });
        (entered_rx, release_tx)
    }

    pub fn install(&self, fixture: ProjectionFixture) {
        *self.seed.lock().unwrap() = Some(fixture);
    }

    pub fn include_notes(&self, notes: impl IntoIterator<Item = NoteId>) {
        if let Some(seed) = self.seed.lock().unwrap().as_mut() {
            seed.notes.extend(notes);
        }
    }

    fn current(&self, ctx: &SpaceContext) -> Option<ProjectionFixture> {
        self.seed
            .lock()
            .unwrap()
            .as_ref()
            .filter(|fixture| fixture.view_owner.space_id == ctx.scope().space_id)
            .cloned()
    }
}

macro_rules! canonical_port {
    ($port:ident; $($method:ident($request:ty) -> $output:ty),+ $(,)? $(; $($custom:item)*)?) => {
        impl $port for TestEngine {
            $(
                fn $method(&self, ctx: SpaceContext, request: $request) -> PortFuture<'_, $output> {
                    $port::$method(&self.0, ctx, request)
                }
            )+
            $($($custom)*)?
        }
    };
}

canonical_port!(NoteWritePort;
    replay_create_note_at(Mutation<notarium_core::ports::CreateNoteAtProof>) -> Option<Committed<NotePlacement>>,
    replay_note_placement_parent(Mutation<notarium_core::ports::NotePlacementReplayProof>) -> Option<FolderRef>,
    mint_and_purge(Mutation<MintAndPurge>) -> Committed<MintAndPurgeResult>,
    mark_project(Mutation<MarkProject>) -> Committed<FolderRevision>,
    set_project_archived(Mutation<SetProjectArchived>) -> Committed<FolderRevision>,
    accept_batch(AcceptBatch) -> BatchResult<NoteRevision>,
    accept_external_observation(Mutation<ExternalObservation>) -> ExternalObservationResult;

    fn rename_note(
        &self,
        ctx: SpaceContext,
        request: Mutation<RenameNote>,
    ) -> PortFuture<'_, Committed<NoteRevision>> {
        Box::pin(async move {
            let cancel = ctx.budget.cancellation.clone();
            let committed = NoteWritePort::rename_note(&self.0, ctx, request).await?;
            MutationPause::enter(&self.1.after_note_write, cancel).await;
            Ok(committed)
        })
    }

    fn replay_note_write(
        &self,
        ctx: SpaceContext,
        request: Mutation<NoteWriteProof>,
    ) -> PortFuture<'_, Option<Committed<NoteRevision>>> {
        Box::pin(async move {
            let cancellation = ctx.budget.cancellation.clone();
            let result = NoteWritePort::replay_note_write(&self.0, ctx, request).await;
            MutationPause::enter(&self.1.after_note_write, cancellation).await;
            result
        })
    }

    fn rename_project(
        &self,
        ctx: SpaceContext,
        request: Mutation<RenameProject>,
    ) -> PortFuture<'_, Committed<FolderRevision>> {
        Box::pin(async move {
            let cancellation = ctx.budget.cancellation.clone();
            MutationPause::enter(&self.1.before_folder_write, cancellation.clone()).await;
            let result = NoteWritePort::rename_project(&self.0, ctx, request).await;
            MutationPause::enter(&self.1.after_folder_write, cancellation).await;
            result
        })
    }

    fn move_folder(
        &self,
        ctx: SpaceContext,
        request: Mutation<MoveFolder>,
    ) -> PortFuture<'_, Committed<FolderRevision>> {
        Box::pin(async move {
            let cancellation = ctx.budget.cancellation.clone();
            MutationPause::enter(&self.1.before_folder_write, cancellation.clone()).await;
            let result = NoteWritePort::move_folder(&self.0, ctx, request).await;
            MutationPause::enter(&self.1.after_folder_write, cancellation).await;
            result
        })
    }

    fn rename_folder(
        &self,
        ctx: SpaceContext,
        request: Mutation<RenameFolder>,
    ) -> PortFuture<'_, Committed<FolderRevision>> {
        Box::pin(async move {
            let cancellation = ctx.budget.cancellation.clone();
            MutationPause::enter(&self.1.before_folder_write, cancellation.clone()).await;
            if let Some(err) = self.1.fail_next_folder_domain.lock().unwrap().take() {
                if let Some(hook) = self.1.on_domain_fault.lock().unwrap().take() {
                    hook();
                }
                return Err(err.into());
            }
            let result = NoteWritePort::rename_folder(&self.0, ctx, request).await;
            MutationPause::enter(&self.1.after_folder_write, cancellation).await;
            result
        })
    }

    fn link(
        &self,
        ctx: SpaceContext,
        request: Mutation<Link>,
    ) -> PortFuture<'_, Committed<NoteRevision>> {
        Box::pin(async move {
            if std::mem::take(&mut *self.1.fail_next_link_not_committed.lock().unwrap()) {
                return Err(PortError::DeadlineExceeded(
                    OperationalFailure::new(
                        ContentDigest::from_bytes([173; 32]),
                        CommitEffect::NotCommitted,
                        RetryAdvice::RetrySameCommand,
                        true,
                    )
                    .unwrap(),
                ));
            }
            if let Some(err) = self.1.fail_next_link_domain.lock().unwrap().take() {
                if let Some(hook) = self.1.on_domain_fault.lock().unwrap().take() {
                    hook();
                }
                return Err(err.into());
            }
            let cancellation = ctx.budget.cancellation.clone();
            MutationPause::enter(&self.1.before_note_write, cancellation.clone()).await;
            let result = NoteWritePort::link(&self.0, ctx, request).await;
            MutationPause::enter(&self.1.after_note_write, cancellation).await;
            result
        })
    }

    fn delete_note(
        &self,
        ctx: SpaceContext,
        request: Mutation<DeleteNote>,
    ) -> PortFuture<'_, Committed<NoteRevision>> {
        Box::pin(async move {
            self.1.note_delete_calls.fetch_add(1, Ordering::SeqCst);
            MutationPause::enter(&self.1.before_note_delete, ctx.budget.cancellation.clone()).await;
            if let Some(err) = self.1.fail_next_delete_domain.lock().unwrap().take() {
                if let Some(hook) = self.1.on_domain_fault.lock().unwrap().take() {
                    hook();
                }
                return Err(err.into());
            }
            NoteWritePort::delete_note(&self.0, ctx, request).await
        })
    }

    fn link_many(
        &self,
        ctx: SpaceContext,
        request: LinkBatch,
    ) -> PortFuture<'_, BatchResult<NoteRevision>> {
        Box::pin(async move {
            let should_fail = {
                let mut slot = self.1.fail_nth_link_many_not_committed.lock().unwrap();
                match *slot {
                    Some(1) => {
                        *slot = None;
                        true
                    }
                    Some(n) => {
                        *slot = Some(n - 1);
                        false
                    }
                    None => false,
                }
            };
            if should_fail {
                return Err(PortError::DeadlineExceeded(
                    OperationalFailure::new(
                        ContentDigest::from_bytes([173; 32]),
                        CommitEffect::NotCommitted,
                        RetryAdvice::Never,
                        false,
                    )
                    .unwrap(),
                ));
            }
            let injected_item = self.1.fail_link_many_item_domain.lock().unwrap().take();
            if let Some((fail_idx, domain_err)) = injected_item
                && fail_idx < request.items.len()
            {
                let mut filtered = request.items;
                filtered.remove(fail_idx);
                if filtered.is_empty() {
                    let space = self.0.read_space(&ctx.scope().space_id).await?;
                    return Ok(BatchResult {
                        items: vec![Err(domain_err)],
                        committed_high_watermark: space.last_seq,
                    });
                }
                let mut batch = NoteWritePort::link_many(
                    &self.0,
                    ctx,
                    LinkBatch { items: filtered },
                )
                .await?;
                batch.items.insert(fail_idx, Err(domain_err));
                return Ok(batch);
            }
            let cancellation = ctx.budget.cancellation.clone();
            MutationPause::enter(&self.1.before_note_write, cancellation.clone()).await;
            let result = NoteWritePort::link_many(&self.0, ctx, request).await;
            MutationPause::enter(&self.1.after_note_write, cancellation).await;
            result
        })
    }

    fn create_note(
        &self,
        ctx: SpaceContext,
        request: Mutation<CreateNote>,
    ) -> PortFuture<'_, Committed<NoteRevision>> {
        Box::pin(async move {
            let should_fail = {
                let mut slot = self.1.fail_nth_create_note_not_committed.lock().unwrap();
                match *slot {
                    Some(1) => {
                        *slot = None;
                        true
                    }
                    Some(n) => {
                        *slot = Some(n - 1);
                        false
                    }
                    None => false,
                }
            };
            if should_fail {
                return Err(PortError::DeadlineExceeded(
                    OperationalFailure::new(
                        ContentDigest::from_bytes([172; 32]),
                        CommitEffect::NotCommitted,
                        RetryAdvice::Never,
                        false,
                    )
                    .unwrap(),
                ));
            }
            let committed = NoteWritePort::create_note(&self.0, ctx, request).await?;
            if lose_ack(&self.1.lose_note_create_acks) {
                return Err(PortError::Unavailable(
                    OperationalFailure::new(
                        ContentDigest::from_bytes([171; 32]),
                        CommitEffect::Unknown,
                        RetryAdvice::RetrySameCommand,
                        true,
                    )
                    .unwrap(),
                ));
            }
            Ok(committed)
        })
    }

    fn create_note_at(
        &self,
        ctx: SpaceContext,
        request: Mutation<CreateNoteAt>,
    ) -> PortFuture<'_, Committed<NotePlacement>> {
        Box::pin(async move {
            self.1
                .create_note_at_calls
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            if let Some(error) = self.1.fail_next_create_domain.lock().unwrap().take() {
                if let Some(hook) = self.1.on_domain_fault.lock().unwrap().take() {
                    hook();
                }
                return Err(error.into());
            }
            if let Some((note, error)) = self.1.fail_create_at.lock().unwrap().take() {
                assert_eq!(request.input.note, note);
                return Err(error.into());
            }
            let should_fail = {
                let mut slot = self.1.fail_nth_create_note_not_committed.lock().unwrap();
                match *slot {
                    Some(1) => {
                        *slot = None;
                        true
                    }
                    Some(n) => {
                        *slot = Some(n - 1);
                        false
                    }
                    None => false,
                }
            };
            if should_fail {
                return Err(PortError::DeadlineExceeded(
                    OperationalFailure::new(
                        ContentDigest::from_bytes([172; 32]),
                        CommitEffect::NotCommitted,
                        RetryAdvice::Never,
                        false,
                    )
                    .unwrap(),
                ));
            }
            let cancellation = ctx.budget.cancellation.clone();
            MutationPause::enter(&self.1.before_note_write, cancellation.clone()).await;
            let result = NoteWritePort::create_note_at(&self.0, ctx, request).await;
            *self.1.last_create_at_domain_error.lock().unwrap() = match &result {
                Err(PortError::Domain(err)) => Some(err.clone()),
                _ => None,
            };
            MutationPause::enter(&self.1.after_note_write, cancellation).await;
            let committed = result?;
            if lose_ack(&self.1.lose_note_create_acks) {
                return Err(PortError::Unavailable(
                    OperationalFailure::new(
                        ContentDigest::from_bytes([171; 32]),
                        CommitEffect::Unknown,
                        RetryAdvice::RetrySameCommand,
                        true,
                    )
                    .unwrap(),
                ));
            }
            Ok(committed)
        })
    }

    fn ensure_folder_path(
        &self,
        ctx: SpaceContext,
        request: Mutation<EnsureFolderPath>,
    ) -> PortFuture<'_, EnsuredFolder> {
        self.0.ensure_folder_path(ctx, request)
    }

    fn move_note(
        &self,
        ctx: SpaceContext,
        request: Mutation<MoveNote>,
    ) -> PortFuture<'_, Committed<NoteRevision>> {
        Box::pin(async move {
            MutationPause::enter(&self.1.before_note_move, ctx.budget.cancellation.clone()).await;
            if std::mem::take(&mut *self.1.fail_next_move_note_not_committed.lock().unwrap()) {
                return Err(PortError::DeadlineExceeded(
                    OperationalFailure::new(
                        ContentDigest::from_bytes([174; 32]),
                        CommitEffect::NotCommitted,
                        RetryAdvice::Never,
                        false,
                    )
                    .unwrap(),
                ));
            }
            NoteWritePort::move_note(&self.0, ctx, request).await
        })
    }

    fn move_note_to(
        &self,
        ctx: SpaceContext,
        request: Mutation<MoveNoteTo>,
    ) -> PortFuture<'_, Committed<NotePlacement>> {
        Box::pin(async move {
            MutationPause::enter(&self.1.before_note_move, ctx.budget.cancellation.clone()).await;
            if let Some(error) = self.1.fail_next_move_domain.lock().unwrap().take() {
                if let Some(hook) = self.1.on_domain_fault.lock().unwrap().take() {
                    hook();
                }
                return Err(error.into());
            }
            if std::mem::take(&mut *self.1.fail_next_move_note_not_committed.lock().unwrap()) {
                return Err(PortError::DeadlineExceeded(
                    OperationalFailure::new(
                        ContentDigest::from_bytes([174; 32]),
                        CommitEffect::NotCommitted,
                        RetryAdvice::Never,
                        false,
                    )
                    .unwrap(),
                ));
            }
            let cancellation = ctx.budget.cancellation.clone();
            let result = NoteWritePort::move_note_to(&self.0, ctx, request).await;
            MutationPause::enter(&self.1.after_note_write, cancellation).await;
            result
        })
    }

    fn rollback_agent_run_by_id(
        &self,
        ctx: SpaceContext,
        request: Mutation<AgentRunId>,
    ) -> PortFuture<'_, Committed<RollbackResult>> {
        Box::pin(async move {
            MutationPause::enter(&self.1.before_chat_rollback, ctx.budget.cancellation.clone()).await;
            NoteWritePort::rollback_agent_run_by_id(&self.0, ctx, request).await
        })
    }

    fn edit_note(
        &self,
        ctx: SpaceContext,
        request: Mutation<EditNote>,
    ) -> PortFuture<'_, Committed<NoteRevision>> {
        Box::pin(async move {
            let rejected = self.1.rejected_note_edit.lock().unwrap().take();
            if let Some(pause) = rejected {
                let cancel = ctx.budget.cancellation.clone();
                drop(ctx);
                let _ = pause.entered.send(cancel);
                let _ = pause.release.await;
                return Err(DomainError::SpaceReadOnly.into());
            }
            if let Some(error) = self.1.fail_next_edit_domain.lock().unwrap().take() {
                if let Some(hook) = self.1.on_domain_fault.lock().unwrap().take() {
                    hook();
                }
                drop(ctx);
                return Err(error.into());
            }
            let cancel = ctx.budget.cancellation.clone();
            let committed = NoteWritePort::edit_note(&self.0, ctx, request).await?;
            MutationPause::enter(&self.1.after_note_write, cancel).await;
            if std::mem::take(&mut *self.1.lose_note_edit_ack.lock().unwrap()) {
                return Err(PortError::Unavailable(
                    OperationalFailure::new(
                        ContentDigest::from_bytes([169; 32]),
                        CommitEffect::Unknown,
                        RetryAdvice::RetrySameCommand,
                        true,
                    )
                    .unwrap(),
                ));
            }
            Ok(committed)
        })
    }

    fn append_memory(&self, ctx: SpaceContext, request: Mutation<AppendMemory>) -> PortFuture<'_, Committed<MemoryAppendResult>> {
        Box::pin(async move {
            let cancel = ctx.budget.cancellation.clone();
            MutationPause::enter(&self.1.before_memory_append, cancel.clone()).await;
            if let Some(err) = self.1.fail_next_memory_domain.lock().unwrap().take() {
                if let Some(hook) = self.1.on_domain_fault.lock().unwrap().take() {
                    hook();
                }
                return Err(err.into());
            }
            let result = NoteWritePort::append_memory(&self.0, ctx, request).await;
            MutationPause::enter(&self.1.after_memory_append, cancel).await;
            result
        })
    }
);

canonical_port!(ChatPort;
    read_chat(ChatRead) -> ChatBranch,
    read_chat_compaction_prefix(ChatRead) -> ChatCompactionPrefix,
    read_chat_proposal(ChatProposalRead) -> CanonicalChatProposal,
    create_chat(Mutation<CreateChat>) -> Committed<ChatThread>,
    fork_chat(Mutation<ForkChat>) -> Committed<ChatThread>,
    recover_active_run(ChatRunRequest) -> notarium_core::ports::ReclaimChatRunOutcome;
    fn list_pending_chat_inputs(
        &self,
        ctx: SpaceContext,
        thread: ChatThreadId,
    ) -> PortFuture<'_, Vec<QueuedChatInput>> {
        Box::pin(async move {
            if let Some(Some(err)) = self.1.list_pending_faults.lock().unwrap().pop_front() {
                return Err(err);
            }
            ChatPort::list_pending_chat_inputs(&self.0, ctx, thread).await
        })
    }
    fn dismiss_chat_input(
        &self,
        ctx: SpaceContext,
        request: DismissPending,
    ) -> PortFuture<'_, bool> {
        Box::pin(async move {
            self.1
                .dismiss_calls
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let dismissed = ChatPort::dismiss_chat_input(&self.0, ctx, request).await?;
            if std::mem::take(&mut *self.1.lose_dismiss_ack_once.lock().unwrap()) {
                return Err(PortError::Unavailable(
                    OperationalFailure::new(
                        ContentDigest::from_bytes([173; 32]),
                        CommitEffect::Unknown,
                        RetryAdvice::RetrySameCommand,
                        true,
                    )
                    .unwrap(),
                ));
            }
            Ok(dismissed)
        })
    }
    fn append_chat(
        &self,
        ctx: SpaceContext,
        request: Mutation<AppendChat>,
    ) -> PortFuture<'_, Committed<ChatEntry>> {
        Box::pin(async move {
            let committed = ChatPort::append_chat(&self.0, ctx, request).await?;
            if lose_ack(&self.1.lose_chat_append_acks) {
                return Err(PortError::Unavailable(
                    OperationalFailure::new(
                        ContentDigest::from_bytes([172; 32]),
                        CommitEffect::Unknown,
                        RetryAdvice::RetrySameCommand,
                        true,
                    )
                    .unwrap(),
                ));
            }
            Ok(committed)
        })
    }
    fn read_chat_contents(&self, ctx: SpaceContext, request: ChatContentRead) -> PortFuture<'_, Vec<HydratedChatEntry>> {
        Box::pin(async move {
            MutationPause::enter(&self.1.before_chat_hydration, ctx.budget.cancellation.clone()).await;
            ChatPort::read_chat_contents(&self.0, ctx, request).await
        })
    }
    fn read_chat_context(
        &self,
        ctx: SpaceContext,
        request: ChatRead,
    ) -> PortFuture<'_, ChatBranch> {
        Box::pin(async move {
            MutationPause::enter(&self.1.before_chat_read, ctx.budget.cancellation.clone()).await;
            ChatPort::read_chat_context(&self.0, ctx, request).await
        })
    }
    fn redact_chat_entry(
        &self,
        ctx: SpaceContext,
        request: Mutation<RedactChatEntry>,
    ) -> PortFuture<'_, Committed<RedactedChat>> {
        Box::pin(async move {
            MutationPause::enter(&self.1.before_chat_redact, ctx.budget.cancellation.clone()).await;
            let result = ChatPort::redact_chat_entry(&self.0, ctx, request).await?;
            if lose_ack(&self.1.lose_redaction_acks) {
                return Err(lost_chat_ack());
            }
            Ok(result)
        })
    }
    fn lookup_user_chat_input(
        &self,
        ctx: SpaceContext,
        request: &SubmitUserChatInput,
    ) -> PortFuture<'_, Option<SubmitUserChatOutcome>> {
        let request = request.clone();
        Box::pin(async move {
            MutationPause::enter(&self.1.before_chat_lookup, ctx.budget.cancellation.clone()).await;
            ChatPort::lookup_user_chat_input(&self.0, ctx, &request).await
        })
    }
    fn submit_user_chat_input(&self, ctx: SpaceContext, request: SubmitUserChatInput) -> PortFuture<'_, SubmitUserChatOutcome> {
        Box::pin(async move {
            MutationPause::enter(&self.1.before_chat_submit, ctx.budget.cancellation.clone()).await;
            let fault_stage = {
                let mut stage = self.1.submit_unknown_then_not_committed.lock().unwrap();
                let current = *stage;
                if current > 0 {
                    *stage = current - 1;
                }
                current
            };
            if fault_stage == 1 {
                return Err(PortError::Unavailable(
                    OperationalFailure::new(
                        ContentDigest::from_bytes([0xae; 32]),
                        CommitEffect::NotCommitted,
                        RetryAdvice::RetrySameCommand,
                        true,
                    )
                    .unwrap(),
                ));
            }
            let outcome = ChatPort::submit_user_chat_input(&self.0, ctx, request).await?;
            if fault_stage == 2 {
                return Err(lost_chat_ack());
            }
            Ok(outcome)
        })
    }
    fn consume_chat_input(&self, ctx: SpaceContext, request: Mutation<ConsumePending>) -> PortFuture<'_, Committed<ConsumedPending>> {
        Box::pin(async move {
            if let Some(attempts) = &mut self.1.chat_consume.lock().unwrap().attempts {
                attempts.push(request.clone());
            }
            MutationPause::enter(&self.1.before_chat_consume, ctx.budget.cancellation.clone()).await;
            let committed = ChatPort::consume_chat_input(&self.0, ctx, request).await?;
            if matches!(&committed.value, ConsumedPending::Appended { .. })
                && std::mem::take(&mut self.1.chat_consume.lock().unwrap().lose_ack_once)
            {
                return Err(lost_chat_ack());
            }
            Ok(committed)
        })
    }
    fn claim_active_run(&self, ctx: SpaceContext, request: ClaimChatRun) -> PortFuture<'_, ClaimChatRunOutcome> {
        Box::pin(async move {
            let cancellation = ctx.budget.cancellation.clone();
            MutationPause::enter(&self.1.before_chat_claim, cancellation.clone()).await;
            if lose_ack(&self.1.fail_claim_unknown_without_commit) {
                return Err(lost_chat_ack());
            }
            let claim = ChatPort::claim_active_run(&self.0, ctx, request).await?;
            if claim == ClaimChatRunOutcome::Claimed && lose_ack(&self.1.lose_claim_acks) {
                MutationPause::enter(&self.1.after_chat_claim, cancellation).await;
                return Err(lost_chat_ack());
            }
            Ok(claim)
        })
    }
    fn finish_run_if_queue_empty(&self, ctx: SpaceContext, request: ChatRunRequest) -> PortFuture<'_, notarium_core::ports::ReclaimChatRunOutcome> {
        Box::pin(async move {
            let should_sleep_other = {
                let mut slot = self.1.fail_finish_other_run_sleep_deadline.lock().unwrap();
                if slot.as_ref().is_some_and(|pred| pred != &request.expected_run) {
                    *slot = None;
                    true
                } else {
                    false
                }
            };
            if should_sleep_other {
                tokio::time::sleep(ctx.budget.remaining).await;
                return Err(lost_chat_ack());
            }
            if std::mem::take(&mut *self.1.fail_finish_once.lock().unwrap()) {
                return Err(PortError::Internal(OperationalFailure::new(
                    ContentDigest::from_bytes([191; 32]), CommitEffect::NotCommitted, RetryAdvice::Never, false,
                ).unwrap()));
            }
            let expected_run = request.expected_run.clone();
            let finished = ChatPort::finish_run_if_queue_empty(&self.0, ctx, request).await?;
            self.1
                .observed_finish_outcomes
                .lock()
                .unwrap()
                .push((expected_run, finished.outcome));
            if finished.outcome == FinishChatRunOutcome::Cleared {
                if let Some(pause) = self
                    .1
                    .arm_pause_chat_read_after_cleared
                    .lock()
                    .unwrap()
                    .take()
                {
                    assert!(
                        self.1
                            .before_chat_read
                            .lock()
                            .unwrap()
                            .replace(pause)
                            .is_none()
                    );
                }
                if lose_ack(&self.1.lose_finish_acks) {
                    return Err(lost_chat_ack());
                }
            }
            Ok(finished)
        })
    }
    fn reclaim_local_abandoned_run(&self, authority: ServiceAuthority, ctx: SpaceContext, request: ChatRunRequest) -> PortFuture<'_, notarium_core::ports::ReclaimChatRunOutcome> {
        Box::pin(async move {
            ChatPort::reclaim_local_abandoned_run(&self.0, authority, ctx, request).await
        })
    }
);

fn lose_ack(slot: &Mutex<usize>) -> bool {
    let mut remaining = slot.lock().unwrap();
    if *remaining == 0 {
        return false;
    }
    *remaining -= 1;
    true
}

fn lost_chat_ack() -> PortError {
    PortError::Unavailable(
        OperationalFailure::new(
            ContentDigest::from_bytes([0xad; 32]),
            CommitEffect::Unknown,
            RetryAdvice::RetrySameCommand,
            true,
        )
        .unwrap(),
    )
}

canonical_port!(ContentJobPort;
    create_job(Mutation<ContentJobKind>) -> Committed<ContentJob>,
    get_job(JobId) -> ContentJob,
    list_jobs(ReadRequest<JobQuery, JobId>) -> CursorPage<ContentJob, JobId>,
    cancel_job(Mutation<CancelJob>) -> Committed<ContentJob>,
);

impl NoteReadPort for TestEngine {
    fn resolve_folder_path(
        &self,
        ctx: SpaceContext,
        base: Option<FolderId>,
        path: String,
    ) -> PortFuture<'_, Option<FolderSnapshot>> {
        Box::pin(async move {
            MutationPause::enter(
                &self.1.before_folder_lookup,
                ctx.budget.cancellation.clone(),
            )
            .await;
            if let Some(error) = self
                .1
                .fail_next_resolve_folder_domain
                .lock()
                .unwrap()
                .take()
            {
                return Err(error.into());
            }
            self.0.resolve_folder_path(ctx, base, path).await
        })
    }

    fn list_child_folders(
        &self,
        ctx: SpaceContext,
        request: notarium_core::ports::ChildFoldersRequest,
    ) -> PortFuture<'_, ChildFolders> {
        if let Some(error) = self.1.fail_next_child_folders.lock().unwrap().take() {
            return Box::pin(async move { Err(error.into()) });
        }
        Box::pin(async move {
            MutationPause::enter(
                &self.1.before_child_folders,
                ctx.budget.cancellation.clone(),
            )
            .await;
            let cancellation = ctx.budget.cancellation.clone();
            let page = self.0.list_child_folders(ctx, request).await?;
            MutationPause::enter(&self.1.after_child_folders, cancellation).await;
            Ok(page)
        })
    }

    fn note_claims_authored_link(
        &self,
        ctx: SpaceContext,
        note: NoteId,
        revision: Option<RevisionId>,
        name: String,
    ) -> PortFuture<'_, bool> {
        Box::pin(self.0.note_claims_authored_link(ctx, note, revision, name))
    }

    fn space_schema_snapshot(
        &self,
        ctx: SpaceContext,
        revision: Option<RevisionId>,
    ) -> PortFuture<'_, SpaceSchemaSnapshot> {
        Box::pin(self.0.space_schema_snapshot(ctx, revision))
    }

    fn project_bootstrap_snapshot(
        &self,
        ctx: SpaceContext,
        project: FolderRef,
        children_limit: PageLimit,
    ) -> PortFuture<'_, ProjectBootstrapSnapshot> {
        Box::pin(async move {
            let cancellation = ctx.budget.cancellation.clone();
            self.1.project_bootstraps.fetch_add(1, Ordering::Relaxed);
            let mut snapshot = if let Some(real) = self.1.real.get() {
                real.notes
                    .project_bootstrap_snapshot(ctx, project, children_limit)
                    .await?
            } else {
                self.0
                    .project_bootstrap_snapshot(ctx, project, children_limit)
                    .await?
            };
            if let Some(error) = self.1.fail_next_child_folders.lock().unwrap().take() {
                match error {
                    DomainError::ValidationFailed { diagnostic }
                        if diagnostic.reason == ValidationReason::BudgetExceeded =>
                    {
                        snapshot.children = None;
                    }
                    error => return Err(error.into()),
                }
            }
            MutationPause::enter(&self.1.after_project_bootstrap, cancellation).await;
            Ok(snapshot)
        })
    }

    fn project_note_counts(
        &self,
        ctx: SpaceContext,
        project: FolderRef,
        causal: CausalBasis,
        expected_folder_cut: Option<SpaceSeq>,
    ) -> PortFuture<'_, ProjectNoteCounts> {
        if let Some(error) = self.1.fail_next_project_counts.lock().unwrap().take() {
            return Box::pin(async move { Err(error.into()) });
        }
        if let Some(real) = self.1.real.get() {
            return real
                .notes
                .project_note_counts(ctx, project, causal, expected_folder_cut);
        }
        Box::pin(async {
            Err(PortError::Unavailable(
                OperationalFailure::new(
                    ContentDigest::from_bytes([175; 32]),
                    CommitEffect::NotCommitted,
                    RetryAdvice::RetrySameCommand,
                    true,
                )
                .unwrap(),
            ))
        })
    }

    fn get_note(&self, ctx: SpaceContext, request: GetNote) -> PortFuture<'_, NoteSnapshot> {
        let store = self.0.clone();
        let fixtures = Arc::clone(&self.1);
        Box::pin(async move {
            fixtures.get_note_calls.fetch_add(1, Ordering::Relaxed);
            MutationPause::enter(&fixtures.before_note_read, ctx.budget.cancellation.clone()).await;
            {
                let mut guard = fixtures.fail_get_note_for.lock().unwrap();
                if guard
                    .as_ref()
                    .is_some_and(|(note, _)| *note == request.note)
                {
                    let (_, error) = guard.take().unwrap();
                    return Err(error.into());
                }
            }
            if let Some(real) = fixtures.real.get() {
                return real.notes.get_note(ctx, request).await;
            }
            store.get_note(ctx, request).await
        })
    }

    fn get_note_metadata(
        &self,
        ctx: SpaceContext,
        request: GetNote,
    ) -> PortFuture<'_, NoteMetadataSnapshot> {
        Box::pin(async move {
            self.1.note_metadata_calls.fetch_add(1, Ordering::Relaxed);
            MutationPause::enter(
                &self.1.before_note_metadata,
                ctx.budget.cancellation.clone(),
            )
            .await;
            let note_pause = {
                let mut slot = self.1.before_note_metadata_for.lock().unwrap();
                if slot.as_ref().is_some_and(|(id, _)| *id == request.note) {
                    slot.take().map(|(_, pause)| pause)
                } else {
                    None
                }
            };
            if let Some(pause) = note_pause {
                let _ = pause.entered.send(ctx.budget.cancellation.clone());
                let _ = pause.release.await;
            }
            {
                let mut guard = self.1.fail_note_metadata_for.lock().unwrap();
                if guard
                    .as_ref()
                    .is_some_and(|(note, _)| *note == request.note)
                {
                    let (_, error) = guard.take().unwrap();
                    return Err(error.into());
                }
            }
            if let Some(real) = self.1.real.get() {
                return real.notes.get_note_metadata(ctx, request).await;
            }
            self.0.get_note_metadata(ctx, request).await
        })
    }

    fn get_note_metadata_batch(
        &self,
        ctx: SpaceContext,
        requests: Vec<GetNote>,
    ) -> PortFuture<'_, Vec<Option<ClassifiedMetadata>>> {
        Box::pin(async move {
            MutationPause::enter(
                &self.1.before_note_metadata_batch,
                ctx.budget.cancellation.clone(),
            )
            .await;
            if requests
                .iter()
                .any(|req| matches!(req.causal, CausalBasis::Exact(_)))
            {
                MutationPause::enter(
                    &self.1.before_note_metadata_batch_exact,
                    ctx.budget.cancellation.clone(),
                )
                .await;
            }
            self.1
                .note_metadata_batch_calls
                .fetch_add(1, Ordering::Relaxed);
            let mut overridden_target = None;
            let ctx = if let Some((target_space, target_note, real_scope)) =
                self.1.override_metadata_batch_scope.lock().unwrap().clone()
                && ctx.scope().space_id == target_space
                && ctx.scope() != &real_scope
            {
                overridden_target = Some(target_note);
                SpaceContext::new(ctx.auth().clone(), real_scope, ctx.budget).unwrap()
            } else {
                ctx
            };
            let mut rows = if let Some(real) = self.1.real.get() {
                real.notes.get_note_metadata_batch(ctx, requests).await?
            } else {
                self.0.get_note_metadata_batch(ctx, requests).await?
            };
            if let Some(target_note) = overridden_target
                && rows.iter().any(|row| {
                    row.as_ref()
                        .is_some_and(|meta| meta.reference().note_id == target_note)
                })
            {
                self.1
                    .override_metadata_batch_hits
                    .fetch_add(1, Ordering::SeqCst);
            }
            if self
                .1
                .swap_next_note_metadata_batch_for_test
                .swap(false, Ordering::SeqCst)
            {
                rows.swap(0, 1);
            }
            Ok(rows)
        })
    }

    fn list_notes(
        &self,
        ctx: SpaceContext,
        request: ReadRequest<NoteQuery>,
    ) -> PortFuture<'_, FolderPage> {
        if let Some(real) = self.1.real.get() {
            return real.notes.list_notes(ctx, request);
        }
        Box::pin(async move { self.directory_page(&ctx, request).await })
    }

    fn recent_activity(
        &self,
        ctx: SpaceContext,
        request: ChangeRead,
    ) -> PortFuture<'_, ChangeReadResult> {
        Box::pin(self.0.recent_activity(ctx, request))
    }

    fn read_changes(
        &self,
        ctx: SpaceContext,
        request: ChangeRead,
    ) -> PortFuture<'_, ChangeReadResult> {
        Box::pin(self.0.read_changes(ctx, request))
    }
}

impl ViewGraphPort for TestEngine {
    fn query_view(
        &self,
        ctx: SpaceContext,
        request: ReadRequest<ViewQuery>,
    ) -> PortFuture<'_, ViewResult> {
        if let Some(error) = self.1.fail_next_query_view.lock().unwrap().take() {
            return Box::pin(async move { Err(error.into()) });
        }
        if let Some(real) = self.1.real.get() {
            let required = match &request {
                ReadRequest::Open {
                    causal: CausalBasis::Await(watermarks),
                    ..
                } => Some(watermarks.required(ctx.scope()).unwrap()),
                _ => None,
            };
            real.projection_calls
                .lock()
                .unwrap()
                .push((ctx.budget.remaining, required));
            return real.projection.query_view(ctx, request);
        }
        Box::pin(async move {
            let fixture = self.1.current(&ctx).ok_or(DomainError::ResourceNotFound)?;
            let ReadRequest::Open { query, .. } = request else {
                return Err(DomainError::ResourceNotFound.into());
            };
            if query.view.note != fixture.view_owner.note_id {
                return Err(DomainError::ResourceNotFound.into());
            }
            let cut = self.cut(&ctx).await?;
            let limit = usize::from(query.limit.get());
            let mut items = Vec::new();
            let read = EffectiveReadId::from_bytes([9; 16]);
            for note in fixture.notes.iter().take(limit) {
                let (card, _) = self.card(&ctx, note.clone()).await?;
                items.push(ViewRow {
                    card,
                    group: GroupKey::Absent,
                    rank: None,
                });
            }
            let next = if fixture.notes.len() > limit {
                Some(KeysetCursor {
                    version: 1,
                    scope: cut.scope.clone(),
                    fingerprint: ContentDigest::from_bytes([9; 32]),
                    effective_read: read.clone(),
                    generation: cut.generation,
                    base_cut: cut.projected_seq,
                    last: SortTuple {
                        cells: vec![SortCell::Absent],
                        entity_id: fixture.notes[limit - 1].clone(),
                    },
                })
            } else {
                None
            };
            let view_meta = self
                .0
                .get_note_metadata(
                    ctx.clone(),
                    GetNote {
                        note: fixture.view_owner.note_id.clone(),
                        revision: None,
                        causal: CausalBasis::Await(Default::default()),
                    },
                )
                .await?;
            let grant = ctx
                .auth()
                .spaces()
                .get(&cut.scope.space_id)
                .ok_or(DomainError::ResourceNotFound)?;
            let source_folder_id = match &grant.project_root {
                Some(pin) => pin.clone(),
                None => self.0.read_space(&cut.scope.space_id).await?.root_folder_id,
            };
            let source_folder = FolderRef {
                space_id: cut.scope.space_id.clone(),
                folder_id: source_folder_id,
            };
            let source_project = self
                .0
                .resolve_folder_path(
                    ctx.clone(),
                    Some(source_folder.folder_id.clone()),
                    String::new(),
                )
                .await?
                .and_then(|snap| snap.project);
            Ok(ViewResult {
                rows: CursorPage {
                    items,
                    next,
                    scope: cut.scope,
                    canonical_seq: cut.canonical_seq,
                    projected_seq: cut.projected_seq,
                    incomplete: false,
                    diagnostics: vec![],
                },
                groups: vec![GroupCount {
                    group: GroupKey::Absent,
                    count: fixture.notes.len() as u64,
                }],
                effective_read: read,
                view_revision: view_meta.metadata.revision().clone(),
                source_folder,
                source_project,
            })
        })
    }

    fn move_board_card(
        &self,
        _: SpaceContext,
        _: Mutation<MoveBoardCard>,
    ) -> PortFuture<'_, Committed<BoardMoveResult>> {
        unavailable()
    }

    fn query_graph(&self, ctx: SpaceContext, request: GraphQuery) -> PortFuture<'_, GraphResult> {
        if let Some(err) = self.1.fail_next_query_graph.lock().unwrap().take() {
            return Box::pin(async move { Err(err.into()) });
        }
        if let Some(real) = self.1.real.get() {
            let required = match request.causal.as_ref() {
                Some(CausalBasis::Await(watermarks)) => watermarks.required(ctx.scope()).ok(),
                _ => None,
            };
            real.projection_calls
                .lock()
                .unwrap()
                .push((ctx.budget.remaining, required));
            return real.projection.query_graph(ctx, request);
        }
        Box::pin(async move {
            let fixture = self.1.current(&ctx).ok_or(DomainError::ResourceNotFound)?;
            let GraphTier::Neighborhood { note, hops: 1 } = request.tier else {
                return Err(DomainError::ResourceNotFound.into());
            };
            if note != fixture.view_owner.note_id {
                return Err(DomainError::ResourceNotFound.into());
            }
            let neighbor = fixture
                .notes
                .iter()
                .find(|candidate| **candidate != note)
                .cloned()
                .ok_or(DomainError::ResourceNotFound)?;
            let (card, _) = self.card(&ctx, neighbor.clone()).await?;
            let target = GraphNodeId::Note(neighbor);
            Ok(GraphResult {
                nodes: vec![GraphNode {
                    id: target.clone(),
                    card: Some(card),
                    member_count: 1,
                }],
                edges: vec![GraphEdge {
                    source: GraphNodeId::Note(note),
                    target,
                    weight: 1.0,
                }],
                hidden_count: 0,
                truncated: false,
                cut: self.cut(&ctx).await?,
            })
        })
    }
}

impl SearchPort for TestEngine {
    fn search_for<'a>(
        &'a self,
        ctx: SpaceContext,
        request: SearchQuery,
        recipient: Option<&'a dyn SearchRecipient>,
    ) -> PortFuture<'a, SearchResult> {
        if let Some(error) = self.1.fail_next_search.lock().unwrap().take() {
            return Box::pin(async move { Err(error.into()) });
        }
        if let Some(real) = self.1.real.get() {
            return real.search.search_for(ctx, request, recipient);
        }
        Box::pin(async move { self.retrieve(&ctx, request, recipient).await })
    }

    fn recall_for<'a>(
        &'a self,
        ctx: SpaceContext,
        request: RecallQuery,
        recipient: Option<&'a dyn SearchRecipient>,
    ) -> PortFuture<'a, SearchResult> {
        if let Some(real) = self.1.real.get() {
            return real.search.recall_for(ctx, request, recipient);
        }
        Box::pin(async move { self.retrieve(&ctx, request.query, recipient).await })
    }
}

impl TestEngine {
    async fn directory_page(
        &self,
        ctx: &SpaceContext,
        request: ReadRequest<NoteQuery>,
    ) -> Result<FolderPage, PortError> {
        let fixture = self.1.current(ctx).ok_or(DomainError::ResourceNotFound)?;
        let cut = self.cut(ctx).await?;
        let stale = || DomainError::validation(ValidationReason::CursorStale);
        let (query, read, after) = match request {
            ReadRequest::Open { query, .. } => {
                let mut nonce = [0; 16];
                getrandom::fill(&mut nonce).unwrap();
                (query, EffectiveReadId::from_bytes(nonce), None)
            }
            ReadRequest::Continue { cursor } => {
                ctx.scope().check(&cursor.scope)?;
                if cursor.base_cut != cut.projected_seq {
                    return Err(stale().into());
                }
                let query = self
                    .1
                    .directory
                    .lock()
                    .unwrap()
                    .get(&cursor.effective_read)
                    .cloned()
                    .ok_or_else(stale)?;
                (query, cursor.effective_read, Some(cursor.last.entity_id))
            }
        };
        let folder = FolderRef {
            space_id: ctx.scope().space_id.clone(),
            folder_id: query.folder.clone().ok_or(DomainError::ResourceNotFound)?,
        };
        let mut cards = Vec::new();
        for note in fixture.notes {
            let snapshot = match self
                .0
                .get_note(
                    ctx.clone(),
                    GetNote {
                        note,
                        revision: None,
                        causal: CausalBasis::Await(Default::default()),
                    },
                )
                .await
            {
                Ok(snapshot) => snapshot,
                Err(PortError::Domain(DomainError::ResourceNotFound)) => continue,
                Err(error) => return Err(error),
            };
            let Some(meta) = snapshot.provenance else {
                continue;
            };
            let document = snapshot.document.metadata();
            let selected = if query.recursive {
                document.in_project_subtree(&folder, ctx.auth())
            } else {
                snapshot.parent.as_ref() == Some(&folder.folder_id)
            };
            if !selected
                || meta.folder_page
                || document.lifecycle() != Lifecycle::Active
                || !query.classes.contains(&document.class())
            {
                continue;
            }
            cards.push((
                meta.modified_at,
                NoteListCard {
                    document: document.listing(ctx.auth())?,
                    title: meta.title,
                    path: meta.path,
                    tags: vec![],
                    view_type: None,
                },
            ));
        }
        cards.sort_by(|(time, card), (other, second)| {
            other.cmp(time).then_with(|| {
                card.document
                    .reference()
                    .note_id
                    .cmp(&second.document.reference().note_id)
            })
        });
        let start = match after {
            Some(after) => {
                1 + cards
                    .iter()
                    .position(|(_, card)| card.document.reference().note_id == after)
                    .ok_or_else(stale)?
            }
            None => 0,
        };
        let total = cards.len() as u64;
        let end = (start + usize::from(query.limit.get())).min(cards.len());
        let next = if end < cards.len() {
            let (updated, tail) = &cards[end - 1];
            self.1.directory.lock().unwrap().insert(read.clone(), query);
            Some(KeysetCursor {
                version: 1,
                scope: cut.scope.clone(),
                fingerprint: ContentDigest::from_bytes([8; 32]),
                effective_read: read,
                generation: cut.generation,
                base_cut: cut.projected_seq,
                last: SortTuple {
                    cells: vec![SortCell::Value(ScalarValue::Timestamp(*updated))],
                    entity_id: tail.document.reference().note_id.clone(),
                },
            })
        } else {
            None
        };
        Ok(FolderPage {
            folder,
            page: None,
            children: CursorPage {
                items: cards
                    .into_iter()
                    .skip(start)
                    .take(end - start)
                    .map(|(_, row)| row)
                    .collect(),
                next,
                scope: cut.scope,
                canonical_seq: cut.canonical_seq,
                projected_seq: cut.projected_seq,
                incomplete: false,
                diagnostics: vec![],
            },
            total,
        })
    }

    async fn cut(
        &self,
        ctx: &SpaceContext,
    ) -> Result<SnapshotCut, notarium_core::error::PortError> {
        let space = self.0.read_space(&ctx.scope().space_id).await?;
        ctx.check_current(&space.scope)?;
        Ok(SnapshotCut {
            scope: space.scope,
            generation: ProjectionGeneration::new(1)?,
            canonical_seq: space.last_seq,
            projected_seq: space.last_seq,
        })
    }

    async fn card(
        &self,
        ctx: &SpaceContext,
        note: NoteId,
    ) -> Result<(NoteCard, NoteSnapshot), notarium_core::error::PortError> {
        let snapshot = self
            .0
            .get_note(
                ctx.clone(),
                GetNote {
                    note,
                    revision: None,
                    causal: CausalBasis::Await(Default::default()),
                },
            )
            .await?;
        let provenance = snapshot
            .provenance
            .as_ref()
            .ok_or(DomainError::ResourceNotFound)?;
        let document = ClassEgressFence::search_metadata(snapshot.document.metadata(), ctx.auth())?;
        Ok((
            NoteCard {
                document,
                title: provenance.title.clone(),
                path: provenance.path.clone(),
                preview: String::new(),
            },
            snapshot,
        ))
    }

    async fn retrieve(
        &self,
        ctx: &SpaceContext,
        request: SearchQuery,
        recipient: Option<&dyn SearchRecipient>,
    ) -> Result<SearchResult, notarium_core::error::PortError> {
        if request.text.split_whitespace().count() > 64 {
            return Err(DomainError::validation(ValidationReason::InvalidQuery).into());
        }
        let fixture = self.1.current(ctx).ok_or(DomainError::ResourceNotFound)?;
        let mut hits = Vec::new();
        let recipient = recipient.filter(|recipient| recipient.filters_notes());
        let query_lower = request.text.to_lowercase();
        let match_all = request.text == "runtime fixture";
        for note in fixture.notes {
            let (card, snapshot) = match self.card(ctx, note).await {
                Ok(pair) => pair,
                Err(PortError::Domain(DomainError::ResourceNotFound)) => continue,
                Err(error) => return Err(error),
            };
            if request.folder.as_ref().is_some_and(|folder| {
                !card.document.provenance().in_project_subtree(
                    &FolderRef {
                        space_id: ctx.scope().space_id.clone(),
                        folder_id: folder.clone(),
                    },
                    ctx.auth(),
                )
            }) {
                continue;
            }
            if let Some(recipient) = recipient
                && !recipient.admit(card.document.provenance()).await?
            {
                continue;
            }
            let carrier = snapshot.document.explicit_read(ctx.auth())?.to_owned();
            if !match_all
                && !card.title.to_lowercase().contains(&query_lower)
                && !card.path.to_lowercase().contains(&query_lower)
                && !carrier.to_lowercase().contains(&query_lower)
            {
                continue;
            }
            let digest = snapshot.document.digest();
            let part = ContentPart::from_chunk(
                Arc::new(snapshot.document),
                ChunkDescriptor {
                    source: digest,
                    key: digest,
                    model: ModelProfileId::from_bytes([9; 16]),
                    context: vec![],
                    spans: vec![ByteSpan::new(0, carrier.len())?],
                    text: carrier,
                    tokens: 16,
                },
            )?;
            hits.push(SearchHit {
                card,
                score: 1.0,
                chunks: vec![ClassEgressFence::search_part(part, ctx.auth())?],
            });
            if hits.len() == usize::from(request.top_k.get()) {
                break;
            }
        }
        Ok(SearchResult {
            hits,
            chat_hits: Vec::new(),
            cut: self.cut(ctx).await?,
            degraded: None,
            truncated: false,
        })
    }
}

fn unavailable<T: 'static>() -> PortFuture<'static, T> {
    Box::pin(async { Err(DomainError::ResourceNotFound.into()) })
}
