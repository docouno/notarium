use std::{
    collections::BTreeSet,
    sync::{Arc, Mutex, Weak},
};

use notarium_canonical::{
    LiveNoteStatus, LiveReadPermit,
    codec::{cancelled_not_committed, deadline_not_committed},
    projection_read::ProjectionDelta,
};
use notarium_core::{
    DomainError,
    auth::{ChatAudience, PendingTaint, SpaceKind, SpaceLifecycle},
    classes::DocClass,
    error::{PortError, ValidationReason},
    ids::{NoteId, ProjectionGeneration, SpaceSeq},
    model::{HistoryScope, Lifecycle},
    ports::{
        BoardDelta, CallBudget, Cancellation, Change, ChangeKind, ChangeRead, ChangeReadResult,
        CommandSeqRange, ContentJobKind, ContentJobPort, EntityId, EventBusPort,
        MaintenanceContext, PageLimit, PortFuture, PortStream, ServicePurpose, SpaceContext,
        SpaceEvent, SpaceEventKind,
    },
    receipt::{ChangeCursor, MutationEffect},
};
use tokio::sync::{broadcast, watch};

use super::{
    DeliveryAdmission, DeliveryGuard, ProjectionEngine, PublishedCut, SpaceSlot, apply,
    board_events::{
        BoardAudience, BoardNotice, BoardNoticeData, BoardNoticePayload, MAX_BOARD_EVENT_ITEMS,
        ScrubbableBoardNotice,
    },
};

const MAX_HEAD_RETRIES: usize = 4;

#[derive(Clone)]
pub(super) struct ScrubbableSpaceEvent(Arc<Mutex<Option<SpaceEvent>>>);

impl ScrubbableSpaceEvent {
    pub(super) fn new(event: SpaceEvent) -> Self {
        Self(Arc::new(Mutex::new(Some(event))))
    }

    pub(super) fn downgrade(&self) -> Weak<Mutex<Option<SpaceEvent>>> {
        Arc::downgrade(&self.0)
    }

    pub(super) fn clear(&self) {
        *self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
    }

    pub(super) fn clone_event(&self) -> Option<SpaceEvent> {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }
}

#[derive(Clone)]
pub(super) enum QueuedEvent {
    Space {
        scope: HistoryScope,
        seq: SpaceSeq,
        generation: ProjectionGeneration,
        scrubbable: bool,
        event: ScrubbableSpaceEvent,
    },
    Board(BoardNotice),
    RecoveryReady {
        scope: HistoryScope,
        through: SpaceSeq,
        repeat_at_cut: bool,
        generation: ProjectionGeneration,
    },
    CommandRefresh {
        scope: HistoryScope,
        range: CommandSeqRange,
        generation: ProjectionGeneration,
        allow_unrestricted: bool,
        has_chat: bool,
    },
}

#[derive(Clone)]
pub struct SpaceEventBus {
    engine: Weak<ProjectionEngine>,
}

impl SpaceEventBus {
    pub(super) fn new(engine: &Arc<ProjectionEngine>) -> Self {
        Self {
            engine: Arc::downgrade(engine),
        }
    }

    fn running(&self) -> Result<Arc<ProjectionEngine>, PortError> {
        self.engine
            .upgrade()
            .ok_or_else(|| DomainError::validation(ValidationReason::NotReady).into())
    }
}

impl ProjectionEngine {
    pub(super) fn emit(&self, scope: &HistoryScope, seq: SpaceSeq, kind: SpaceEventKind) {
        let generation = self.generation.load().store.generation();
        self.emit_generation(scope, seq, kind, generation);
    }

    pub(super) fn emit_generation(
        &self,
        scope: &HistoryScope,
        seq: SpaceSeq,
        mut kind: SpaceEventKind,
        generation: ProjectionGeneration,
    ) {
        // The freeze gates delivery. The old worker may still acknowledge and
        // enqueue its durable command, and the tag survives a racing flip.
        if self.generation.load().store.generation() != generation {
            return;
        }
        // A preflight path is private to the submitting credential. Strip it
        // before any shared queue retains the event, even for full-access readers.
        if let SpaceEventKind::Job(job) = &mut kind {
            job.import_diagnostic = None;
        }
        let scrubbable = !matches!(
            kind,
            SpaceEventKind::ResyncRequired
                | SpaceEventKind::Lifecycle(_)
                | SpaceEventKind::GraphSettled { .. }
        );
        let event = SpaceEvent {
            scope: scope.clone(),
            seq,
            kind,
        };
        debug_assert!(valid_envelope(&event).is_ok());
        debug_assert!(!matches!(event.kind, SpaceEventKind::Board(_)));
        self.send_space_event(
            &scope.space_id,
            QueuedEvent::Space {
                scope: scope.clone(),
                seq,
                generation,
                scrubbable,
                event: ScrubbableSpaceEvent::new(event),
            },
        );
    }

    pub(super) fn emit_board(&self, notice: BoardNotice) {
        // Freeze excludes delivery. Queuing an immutable old-generation
        // notice is safe, and the receiver checks the generation on rebind.
        if self.generation.load().store.generation() == notice.generation {
            let space = notice.scope.space_id.clone();
            self.send_space_event(&space, QueuedEvent::Board(notice));
        }
    }

    pub(super) fn emit_recovery_ready(
        &self,
        scope: &HistoryScope,
        through: SpaceSeq,
        repeat_at_cut: bool,
        generation: ProjectionGeneration,
    ) {
        if self.generation.load().store.generation() == generation {
            self.send_space_event(
                &scope.space_id,
                QueuedEvent::RecoveryReady {
                    scope: scope.clone(),
                    through,
                    repeat_at_cut,
                    generation,
                },
            );
        }
    }

    pub(super) fn emit_command_refresh(
        &self,
        scope: &HistoryScope,
        range: CommandSeqRange,
        generation: ProjectionGeneration,
        allow_unrestricted: bool,
        has_chat: bool,
    ) {
        if self.generation.load().store.generation() == generation {
            self.send_space_event(
                &scope.space_id,
                QueuedEvent::CommandRefresh {
                    scope: scope.clone(),
                    range,
                    generation,
                    allow_unrestricted,
                    has_chat,
                },
            );
        }
    }
}

fn valid_envelope(event: &SpaceEvent) -> Result<(), PortError> {
    match &event.kind {
        SpaceEventKind::Changed(change) => {
            event.scope.check(&change.cursor.scope)?;
            if event.seq != change.cursor.after || !change.command_range.contains(event.seq) {
                return Err(DomainError::validation(ValidationReason::InvalidRange).into());
            }
        }
        SpaceEventKind::Board(delta) => {
            event.scope.check(&delta.scope)?;
            if event.seq != delta.seq {
                return Err(DomainError::validation(ValidationReason::InvalidRange).into());
            }
        }
        _ => {}
    }
    Ok(())
}

impl EventBusPort for SpaceEventBus {
    fn publish(&self, ctx: MaintenanceContext, event: SpaceEvent) -> PortFuture<'_, ()> {
        Box::pin(async move {
            ctx.authority.require(ServicePurpose::EventPublication)?;
            if ctx.budget.cancellation.is_cancelled() {
                return Err(cancelled_not_committed(
                    "space_events_publish",
                    "caller cancelled",
                ));
            }
            if ctx.budget.remaining.is_zero() {
                return Err(deadline_not_committed(
                    "space_events_publish",
                    "caller budget exhausted",
                ));
            }
            valid_envelope(&event)?;
            let engine = self.running()?;
            match event.kind {
                SpaceEventKind::Board(delta) => publish_board(&engine, &ctx, delta).await?,
                kind => engine.emit(&event.scope, event.seq, kind),
            }
            Ok(())
        })
    }

    fn subscribe(
        &self,
        ctx: SpaceContext,
        after: ChangeCursor,
    ) -> PortFuture<'_, Box<dyn PortStream<SpaceEvent>>> {
        Box::pin(async move {
            if ctx.budget.cancellation.is_cancelled() {
                return Err(cancelled_not_committed(
                    "space_events_subscribe",
                    "subscriber cancelled",
                ));
            }
            if ctx.budget.remaining.is_zero() {
                return Err(deadline_not_committed(
                    "space_events_subscribe",
                    "caller budget exhausted",
                ));
            }
            let engine = self.running()?;
            let seq = after.check(ctx.scope())?;
            let scope = ctx.scope();
            if !ctx.auth().spaces().contains_key(&scope.space_id) {
                return Err(DomainError::ResourceNotFound.into());
            }
            // Verify slot existence before inserting a SpaceEventChannel so
            // invalid or unauthorized Space IDs never allocate phantom channels.
            // Never hold `engine.publication.read()` across `.await` of canonical
            // fence admission, so generation rotation cannot starve readers.
            let activation = engine.activation.subscribe();
            let generation = {
                let current_generation = engine.generation.load_full();
                let generation = current_generation.store.generation();
                let _pre = engine.admit_delivery(DeliveryAdmission::Generation(generation))?;
                let _slot = current_generation
                    .slot(&scope.space_id)
                    .ok_or_else(|| DomainError::validation(ValidationReason::NotReady))?;
                generation
            };
            // Register on the verified Space channel before reading the live
            // permit so any concurrent event published during admission is queued.
            let recv = engine.subscribe_space_events(&scope.space_id);
            let fence = engine.canonical.live_visibility_fence();
            let permit = engine
                .await_admission(fence.read_verified_for_projection(scope, &ctx.budget))
                .await?;
            let _admission = engine.admit_delivery(DeliveryAdmission::Generation(generation))?;
            // Re-load the slot AFTER `read_verified_for_projection` so a Space
            // restore (`I1 -> I2`) in the same generation cannot attach the
            // already-cancelled `slot_I1.history_ended` to a live `(S, I2)` stream.
            let history_ended = {
                let current_generation = engine.generation.load_full();
                let slot = current_generation
                    .slot(&scope.space_id)
                    .ok_or_else(|| DomainError::validation(ValidationReason::NotReady))?;
                if slot.is_detached()
                    || slot.scope.get() != Some(scope)
                    || slot
                        .cut
                        .load_full()
                        .is_some_and(|cut| cut.cut.scope != *scope)
                {
                    return Err(DomainError::validation(ValidationReason::NotReady).into());
                }
                slot.history_ended.clone()
            };
            let initial = admitted_seq(&engine, scope);
            authorize_subscription(&ctx, &permit, seq)?;
            let pending = match initial {
                Some(projected) if projected > seq => Some(PendingEvent::Initial(projected)),
                Some(_) => None,
                // A new generation can be active before this Space binds its
                // lookup. Its first admitted cut decides whether to refresh.
                None => Some(PendingEvent::AwaitInitialCut(seq)),
            };
            Ok(Box::new(EventStream {
                engine: self.engine.clone(),
                ctx,
                recv,
                activation,
                history_ended,
                stopped: engine.stopped.clone(),
                terminal: false,
                generation,
                floor: initial.unwrap_or(seq).max(seq),
                delivered: seq,
                pending,
            }) as Box<dyn PortStream<SpaceEvent>>)
        })
    }
}

struct EventStream {
    engine: Weak<ProjectionEngine>,
    ctx: SpaceContext,
    recv: broadcast::Receiver<QueuedEvent>,
    activation: watch::Receiver<u64>,
    history_ended: Cancellation,
    stopped: Cancellation,
    terminal: bool,
    generation: ProjectionGeneration,
    floor: SpaceSeq,
    delivered: SpaceSeq,
    pending: Option<PendingEvent>,
}

impl PortStream<SpaceEvent> for EventStream {
    fn next(&mut self) -> PortFuture<'_, Option<SpaceEvent>> {
        Box::pin(async move {
            let stopped = self.stopped.clone();
            let event = tokio::select! {
                biased;
                _ = stopped.cancelled() => Ok(None),
                event = self.next_event() => event,
            };
            let result = match event {
                Err(error) if apply::is_history_mismatch(&error) => Ok(Some(self.finish_history())),
                result => result,
            };
            if matches!(result, Ok(None) | Err(PortError::Cancelled(_))) {
                self.pending = None;
            }
            result
        })
    }
}

impl EventStream {
    async fn next_event(&mut self) -> Result<Option<SpaceEvent>, PortError> {
        if self.terminal {
            return Ok(None);
        }
        if self.ctx.budget.cancellation.is_cancelled() {
            return Err(cancelled_not_committed(
                "space_events_receive",
                "subscriber cancelled",
            ));
        }
        loop {
            if self.history_ended.is_cancelled() {
                return Ok(Some(self.finish_history()));
            }
            let Some(engine) = self.engine.upgrade() else {
                return Ok(None);
            };
            if engine.admissions_permanently_closed() {
                return Err(DomainError::validation(ValidationReason::NotReady).into());
            }
            if engine.generation.load().store.generation() != self.generation {
                let history_ended = self.history_ended.clone();
                return tokio::select! {
                    biased;
                    _ = history_ended.cancelled() => Ok(Some(self.finish_history())),
                    event = engine.await_admission(self.rebind_generation(&engine)) => event.map(Some),
                };
            }
            if let Some(pending) = &mut self.pending {
                let initial = matches!(
                    &*pending,
                    PendingEvent::Initial(_) | PendingEvent::AwaitInitialCut(_)
                );
                if let PendingEvent::Command(command) = pending {
                    command.page_in_flight = false;
                }
                let timed = tokio::select! {
                    biased;
                    _ = self.ctx.budget.cancellation.cancelled() => {
                        return Err(cancelled_not_committed("space_events_receive", "subscriber cancelled"));
                    }
                    _ = self.history_ended.cancelled() => {
                        return Ok(Some(self.finish_history()));
                    }
                    activated = self.activation.changed() => {
                        if activated.is_err() {
                            return Ok(None);
                        }
                        continue;
                    }
                    result = tokio::time::timeout(
                        self.ctx.budget.remaining,
                        async {
                            let result = pending_delivery(
                                &engine, &self.ctx, self.generation, self.delivered, pending,
                            )
                            .await;
                            confirm_history_on_not_ready(&engine, &self.ctx, result).await
                        },
                    ) => result,
                };
                let result = timed.unwrap_or_else(|_| {
                    if let PendingEvent::Command(command) = pending {
                        command.on_outer_deadline();
                    }
                    Err(deadline_not_committed(
                        "space_events_receive",
                        "event authority unavailable",
                    ))
                });
                let keep_pending = match &result {
                    Err(PortError::DeadlineExceeded(_)) => true,
                    Err(PortError::Domain(DomainError::ValidationFailed { diagnostic }))
                        if diagnostic.reason == ValidationReason::NotReady =>
                    {
                        true
                    }
                    Err(_) => initial,
                    Ok(_) => false,
                };
                if !keep_pending {
                    self.pending = None;
                }
                let Some(verified) = result? else {
                    continue;
                };
                verified.change_taint.commit(self.ctx.auth());
                let seq = verified.seq;
                let kind = verified.kind;
                // Only sequential Change / Resync events certify that all changes up to `seq`
                // were delivered. Out-of-band Job / Lifecycle / GraphSettled / Board notices
                // can carry a canonical head ahead of the projector and must never skip
                // intervening `Changed` events.
                if matches!(
                    kind,
                    SpaceEventKind::Changed(_) | SpaceEventKind::ResyncRequired
                ) {
                    self.delivered = self.delivered.max(seq);
                }
                if matches!(kind, SpaceEventKind::ResyncRequired) {
                    self.floor = self.floor.max(verified.floor);
                }
                return Ok(Some(SpaceEvent {
                    scope: self.ctx.scope().clone(),
                    seq,
                    kind,
                }));
            }
            drop(engine);
            let received = tokio::select! {
                biased;
                _ = self.ctx.budget.cancellation.cancelled() => {
                    return Err(cancelled_not_committed("space_events_receive", "subscriber cancelled"));
                }
                _ = self.history_ended.cancelled() => {
                    return Ok(Some(self.finish_history()));
                }
                activated = self.activation.changed() => {
                    if activated.is_err() {
                        return Ok(None);
                    }
                    continue;
                }
                event = self.recv.recv() => event,
            };
            let Some(engine) = self.engine.upgrade() else {
                return Ok(None);
            };
            if engine.admissions_permanently_closed() {
                return Err(DomainError::validation(ValidationReason::NotReady).into());
            }
            if engine.generation.load().store.generation() != self.generation {
                continue;
            }
            let scope = self.ctx.scope();
            match received {
                Ok(QueuedEvent::Space {
                    scope: event_scope,
                    seq,
                    generation,
                    scrubbable,
                    event,
                }) => {
                    if event_scope != *scope || generation != self.generation {
                        continue;
                    }
                    let Some(peeked) = event.clone_event() else {
                        if scrubbable && seq >= self.delivered && seq > self.floor {
                            let target = engine.erasure_floor(&event_scope).max(seq);
                            self.pending = Some(PendingEvent::ResyncRequired(target));
                        }
                        continue;
                    };
                    // History reset may repeat the last sequence. Graph
                    // settlement, content job notices and Space lifecycle
                    // transitions can arrive at the current floor sequence.
                    let same_seq_allowed = matches!(
                        peeked.kind,
                        SpaceEventKind::GraphSettled { .. }
                            | SpaceEventKind::Job(_)
                            | SpaceEventKind::Lifecycle(_)
                    );
                    if !matches!(peeked.kind, SpaceEventKind::ResyncRequired)
                        && (peeked.seq < self.delivered
                            || (peeked.seq <= self.floor && !same_seq_allowed)
                            || matches!(peeked.kind, SpaceEventKind::GraphSettled { generation } if generation != self.generation))
                    {
                        continue;
                    }
                    if matches!(peeked.kind, SpaceEventKind::ResyncRequired) {
                        self.pending = Some(PendingEvent::ResyncRequired(peeked.seq));
                    } else {
                        self.pending = Some(PendingEvent::Space {
                            scope: event_scope,
                            seq,
                            scrubbable,
                            event,
                        });
                    }
                }
                Ok(QueuedEvent::Board(notice)) => {
                    if notice.scope != *scope
                        || notice.generation != self.generation
                        || notice.seq < self.delivered
                        || notice.seq <= self.floor
                    {
                        continue;
                    }
                    self.pending = Some(PendingEvent::Board(notice));
                    continue;
                }
                Ok(QueuedEvent::RecoveryReady {
                    scope: recovered_scope,
                    through,
                    repeat_at_cut,
                    generation,
                }) => {
                    if recovered_scope == *scope
                        && generation == self.generation
                        && (through > self.delivered
                            || (repeat_at_cut && through == self.delivered))
                    {
                        self.pending = Some(PendingEvent::RecoveryReady(through));
                    }
                }
                Ok(QueuedEvent::CommandRefresh {
                    scope: command_scope,
                    range,
                    generation,
                    allow_unrestricted,
                    has_chat,
                }) => {
                    // Any command touching chat threads (in Personal or Shared
                    // Spaces) must pass canonical per-thread visibility checks
                    // so Personal-thread ownership and ChatAudience::Shared
                    // isolation are enforced uniformly.
                    let direct = !has_chat
                        && has_full_space_access(&self.ctx)
                        && self.ctx.auth().chat_audience() != Some(ChatAudience::Shared);
                    if command_scope != *scope
                        || generation != self.generation
                        || range.last_seq < self.delivered
                        || range.last_seq <= self.floor
                        || (direct && !allow_unrestricted)
                    {
                        continue;
                    }
                    self.pending = Some(PendingEvent::Command(Box::new(PendingCommandRefresh {
                        range,
                        after: SpaceSeq::new(range.first_seq.get() - 1)?,
                        proof: None,
                        page_limit: PageLimit::new(64)?,
                        page_in_flight: false,
                        direct,
                    })));
                    continue;
                }
                Err(broadcast::error::RecvError::Closed) => return Ok(None),
                Err(broadcast::error::RecvError::Lagged(_)) => {
                    self.pending = Some(PendingEvent::Lagged);
                }
            }
        }
    }

    async fn rebind_generation(
        &mut self,
        engine: &ProjectionEngine,
    ) -> Result<SpaceEvent, PortError> {
        self.pending = None;
        let budget = self.ctx.budget.clone();
        let mut activation = engine.activation.subscribe();
        tokio::select! {
            biased;
            _ = budget.cancellation.cancelled() => {
                Err(cancelled_not_committed("space_events_receive", "subscriber cancelled"))
            }
            result = tokio::time::timeout(budget.remaining, async {
                loop {
                    if engine.admissions_permanently_closed() {
                        return Err(DomainError::validation(ValidationReason::NotReady).into());
                    }
                    let scope = self.ctx.scope();
                    if let Err(error) = engine.canonical.live_visibility_fence().space(scope)
                        && apply::is_history_mismatch(&error)
                    {
                        return Err(error);
                    }
                    let target = engine.generation.load_full();
                    let Some(slot) = target.slot(&scope.space_id) else {
                        let slot_added = target.slot_added.notified();
                        tokio::pin!(slot_added);
                        slot_added.as_mut().enable();
                        engine.notify_discovery();
                        if target.slot(&scope.space_id).is_some() {
                            continue;
                        }
                        tokio::select! {
                            biased;
                            _ = &mut slot_added => {}
                            _ = activation.changed() => {}
                        }
                        continue;
                    };
                    let generation = target.store.generation();
                    let event = tokio::select! {
                        biased;
                        _ = slot.history_ended.cancelled() => {
                            // A detached target can precede an admitted cut in
                            // the replacement history. Confirm it with the owner.
                            confirm_history(engine, &self.ctx).await?;
                            continue;
                        }
                        result = async {
                            let result = self
                                .try_rebind_generation(engine, generation, &slot, &budget, &mut activation)
                                .await;
                            confirm_history_on_not_ready(engine, &self.ctx, result).await
                        } => result?,
                    };
                    if let Some(event) = event {
                        return Ok(event);
                    }
                }
            }) => result.map_err(|_| {
                deadline_not_committed("space_events_receive", "new generation unavailable")
            })?,
        }
    }

    async fn try_rebind_generation(
        &mut self,
        engine: &ProjectionEngine,
        generation: ProjectionGeneration,
        slot: &SpaceSlot,
        budget: &CallBudget,
        activation: &mut watch::Receiver<u64>,
    ) -> Result<Option<SpaceEvent>, PortError> {
        // Activation precedes the new generation's per-Space lookup.
        // Rebind only after that Space can serve the delivered cursor.
        let cut = engine
            .wait_for_cut(self.ctx.scope(), self.delivered, budget, budget.remaining)
            .await?;
        let mut progress = slot.progress.subscribe();
        let still_admitted = || {
            slot.admitted_cut().is_some_and(|current| {
                Arc::ptr_eq(&current, &cut) && !current.base.repair_pending()
            })
        };
        if cut.cut.generation != generation || !still_admitted() {
            return Ok(None);
        }
        #[cfg(test)]
        slot.benchmark_pause
            .pause_at(
                super::benchmark::PausePoint::BeforeRebindAdmission,
                None,
                &budget.cancellation,
            )
            .await;
        let Some(permit) = rebind_permit(&cut, budget, activation, &mut progress).await? else {
            return Ok(None);
        };
        let Ok(_admission) = engine.admit_delivery(DeliveryAdmission::Generation(generation))
        else {
            drop(permit);
            wait_event_publication(engine, generation).await?;
            return Ok(None);
        };
        can_view_entry(&self.ctx, &permit)?;
        // A failed mmap can withdraw the cut. Redaction leaves the same
        // lookup in place but raises the floor while we wait for this permit.
        if !still_admitted() || cut.cut.projected_seq < permit.required_erasure_seq() {
            return Ok(None);
        }
        authorize_entry(&self.ctx, &permit)?;
        let projected = cut.cut.projected_seq;
        // Restricted subscribers keep their previously delivered sequence so
        // generation rotation never discloses global write counts in hidden
        // projects or classes, while advancing the internal duplicate floor.
        let public_seq = if has_full_space_access(&self.ctx) {
            projected
        } else {
            self.delivered
        };
        self.generation = generation;
        self.history_ended = slot.history_ended.clone();
        self.floor = self.floor.max(projected);
        self.delivered = self.delivered.max(public_seq);
        Ok(Some(self.resync(public_seq)))
    }

    fn finish_history(&mut self) -> SpaceEvent {
        self.pending = None;
        self.terminal = true;
        self.resync(self.delivered)
    }

    fn resync(&self, seq: SpaceSeq) -> SpaceEvent {
        SpaceEvent {
            scope: self.ctx.scope().clone(),
            seq,
            kind: SpaceEventKind::ResyncRequired,
        }
    }
}

async fn confirm_history(engine: &ProjectionEngine, ctx: &SpaceContext) -> Result<(), PortError> {
    let scope = ctx.scope();
    let header = engine
        .canonical
        .read_projection_space_header(&engine.projection_context_for(ctx), &scope.space_id, None)
        .await?;
    scope.check(&header.scope)?;
    Ok(())
}

async fn confirm_history_on_not_ready<T>(
    engine: &ProjectionEngine,
    ctx: &SpaceContext,
    result: Result<T, PortError>,
) -> Result<T, PortError> {
    // Restore can withdraw the live owner binding before catalog discovery
    // detaches the slot. Only a confirmed history change ends the stream.
    if matches!(&result, Err(PortError::Domain(DomainError::ValidationFailed { diagnostic }))
        if diagnostic.reason == ValidationReason::NotReady)
        && let Err(error) = confirm_history(engine, ctx).await
        && apply::is_history_mismatch(&error)
    {
        return Err(error);
    }
    result
}

async fn rebind_permit(
    cut: &PublishedCut,
    budget: &CallBudget,
    activation: &mut watch::Receiver<u64>,
    progress: &mut watch::Receiver<u64>,
) -> Result<Option<LiveReadPermit>, PortError> {
    match cut.live.read(budget).await {
        Err(PortError::Domain(DomainError::ValidationFailed { diagnostic }))
            if diagnostic.reason == ValidationReason::NotReady =>
        {
            // A pending writer is handled by the budgeted read. An unbound
            // owner instead needs a new admitted cut or generation.
            tokio::select! {
                updated = activation.changed() => updated,
                updated = progress.changed() => updated,
            }
            .map_err(|_| DomainError::validation(ValidationReason::NotReady))?;
            Ok(None)
        }
        result => result.map(Some),
    }
}

fn authorize_subscription(
    ctx: &SpaceContext,
    permit: &LiveReadPermit,
    seq: SpaceSeq,
) -> Result<(), PortError> {
    can_view_entry(ctx, permit)?;
    let boundary = ctx.auth().check_space_boundary(permit.space())?;
    let outcome = if seq > permit.head() {
        Err(DomainError::validation(ValidationReason::InvalidCutoff).into())
    } else {
        Ok(())
    };
    boundary.finish_boundary(ctx.auth(), outcome)
}

pub(super) fn authorize_entry(
    ctx: &SpaceContext,
    permit: &LiveReadPermit,
) -> Result<(), PortError> {
    super::read::authorize_space_entry(permit, ctx, permit.root_folder_id(), true)
}

/// Read-only entry check that never mutates shared branch taint.
fn can_view_entry(ctx: &SpaceContext, permit: &LiveReadPermit) -> Result<(), PortError> {
    super::read::can_view_space_entry(permit, ctx, permit.root_folder_id(), true)
}

/// Lifecycle closing/archiving notices must remain deliverable even after
/// the Space transitions out of `SpaceLifecycle::Active`.
fn can_view_lifecycle_entry(ctx: &SpaceContext, permit: &LiveReadPermit) -> Result<(), PortError> {
    ctx.check_current(permit.scope())?;
    let grant = ctx
        .auth()
        .spaces()
        .get(&ctx.scope().space_id)
        .ok_or(DomainError::ResourceNotFound)?;
    if grant.read_classes.is_empty() {
        return Err(DomainError::ResourceNotFound.into());
    }
    if permit.space().kind == SpaceKind::Instance && !grant.read_classes.contains(&DocClass::Skill)
    {
        return Err(DomainError::ResourceNotFound.into());
    }
    if let Some(root) = &grant.project_root {
        let facts = permit
            .folder_facts_any_space_lifecycle(root, true)
            .ok_or(DomainError::ResourceNotFound)?;
        if facts.project.as_ref() != Some(root) {
            return Err(DomainError::ResourceNotFound.into());
        }
    }
    Ok(())
}

/// Read-only note visibility check that never mutates shared branch taint.
fn can_view_note(
    ctx: &SpaceContext,
    permit: &LiveReadPermit,
    note: &NoteId,
) -> Result<bool, PortError> {
    match permit.classify(ctx, note, true, Default::default())? {
        LiveNoteStatus::ActiveVisible(facts) => Ok(ctx.auth().can_view_resource(&facts).is_ok()),
        LiveNoteStatus::EncryptedVisible {
            facts,
            effective_lifecycle: Lifecycle::Active,
        } => Ok(ctx.auth().can_view_resource(&facts).is_ok()),
        _ => Ok(false),
    }
}

fn can_confirm_change_at_current_head(
    ctx: &SpaceContext,
    permit: &LiveReadPermit,
    change: &Change,
) -> Result<bool, PortError> {
    if has_full_space_access(ctx) && !matches!(change.entity, EntityId::Thread(_)) {
        return Ok(true);
    }
    match &change.entity {
        EntityId::Note(note) => can_view_note(ctx, permit, note),
        EntityId::Folder(folder) => Ok(permit.folder_facts(folder).is_some_and(|facts| {
            ctx.auth()
                .can_view_folder(permit.space(), facts.project.as_ref())
                .is_ok()
        })),
        EntityId::Thread(_) | EntityId::Job(_) => Ok(false),
    }
}

async fn publish_board(
    engine: &ProjectionEngine,
    ctx: &MaintenanceContext,
    delta: BoardDelta,
) -> Result<(), PortError> {
    let cut = engine.published_cut(&delta.scope)?;
    let definition = tokio::select! {
        biased;
        _ = ctx.budget.cancellation.cancelled() => {
            return Err(cancelled_not_committed("space_events_publish", "caller cancelled"));
        }
        result = tokio::time::timeout(
            ctx.budget.remaining,
            engine.board_definition(&cut, delta.seq, &delta.view),
        ) => result.map_err(|_| {
            deadline_not_committed("space_events_publish", "board source unavailable")
        })??,
    };
    if let Some(definition) = definition {
        let payload = if delta.groups.len() + delta.ranks.len() < MAX_BOARD_EVENT_ITEMS {
            BoardNoticePayload::Published(delta.clone())
        } else {
            BoardNoticePayload::ResyncOnly
        };
        engine.emit_board(BoardNotice {
            scope: delta.scope,
            seq: delta.seq,
            generation: cut.cut.generation,
            data: ScrubbableBoardNotice::new(BoardNoticeData {
                view: delta.view,
                source: Arc::new(definition.source),
                affected: Arc::from([]),
                payload,
            }),
        });
    }
    Ok(())
}

struct EventDelivery<'engine> {
    seq: SpaceSeq,
    floor: SpaceSeq,
    kind: SpaceEventKind,
    permit: LiveReadPermit,
    change_taint: PendingTaint,
    _admission: DeliveryGuard<'engine>,
}

impl EventDelivery<'_> {
    fn discard(self) {
        self.change_taint.discard();
    }
}

enum PendingEvent {
    Initial(SpaceSeq),
    AwaitInitialCut(SpaceSeq),
    RecoveryReady(SpaceSeq),
    ResyncRequired(SpaceSeq),
    Board(BoardNotice),
    Command(Box<PendingCommandRefresh>),
    Space {
        scope: HistoryScope,
        seq: SpaceSeq,
        scrubbable: bool,
        event: ScrubbableSpaceEvent,
    },
    Lagged,
}

struct PendingCommandRefresh {
    range: CommandSeqRange,
    after: SpaceSeq,
    proof: Option<Change>,
    page_limit: PageLimit,
    // Kept set if the outer receive deadline drops a page future.
    page_in_flight: bool,
    direct: bool,
}

impl PendingCommandRefresh {
    fn reduce_page(&mut self) -> bool {
        let Ok(limit) = PageLimit::new(self.page_limit.get() / 2) else {
            return false;
        };
        self.page_limit = limit;
        true
    }

    fn on_outer_deadline(&mut self) {
        if std::mem::take(&mut self.page_in_flight) {
            self.reduce_page();
        }
    }
}

async fn pending_delivery<'engine>(
    engine: &'engine ProjectionEngine,
    ctx: &SpaceContext,
    generation: ProjectionGeneration,
    delivered: SpaceSeq,
    pending: &mut PendingEvent,
) -> Result<Option<EventDelivery<'engine>>, PortError> {
    loop {
        let Some(delivery) = prepare_delivery(engine, ctx, generation, delivered, pending).await?
        else {
            return Ok(None);
        };
        if matches!(delivery.kind, SpaceEventKind::ResyncRequired) {
            // A redaction can raise the live floor without replacing the lookup.
            // Only initial sync and recovery promise a specific projected cut.
            // An external transport cursor may still be ahead of projection.
            let through = match pending {
                PendingEvent::Initial(seq) | PendingEvent::RecoveryReady(seq) => *seq,
                _ => SpaceSeq::ZERO,
            };
            let required = through.max(delivery.permit.required_erasure_seq());
            if admitted_seq(engine, ctx.scope()).is_none_or(|seq| seq < required) {
                // Release both gates before waiting. Recompute the event and
                // its authority under the original receive deadline.
                delivery.discard();
                let cut = engine
                    .wait_for_cut(ctx.scope(), required, &ctx.budget, ctx.budget.remaining)
                    .await?;
                if cut.cut.generation != generation {
                    return Ok(None);
                }
                continue;
            }
        }
        if matches!(
            delivery.kind,
            SpaceEventKind::Lifecycle(SpaceLifecycle::Closing | SpaceLifecycle::Archived)
        ) && delivery.permit.space().lifecycle != SpaceLifecycle::Active
        {
            can_view_lifecycle_entry(ctx, &delivery.permit)?;
        } else {
            authorize_entry(ctx, &delivery.permit)?;
        }
        return Ok(Some(delivery));
    }
}

async fn prepare_delivery<'engine>(
    engine: &'engine ProjectionEngine,
    ctx: &SpaceContext,
    generation: ProjectionGeneration,
    delivered: SpaceSeq,
    pending: &mut PendingEvent,
) -> Result<Option<EventDelivery<'engine>>, PortError> {
    match pending {
        PendingEvent::Initial(through) => {
            initial_refresh(engine, ctx, generation, delivered, *through).await
        }
        PendingEvent::RecoveryReady(through) => {
            // The target gates readiness, but the public event repeats the
            // reader's cursor instead of exposing the recovered cut.
            direct_refresh(engine, ctx, generation, delivered, *through, Some(*through)).await
        }
        PendingEvent::AwaitInitialCut(after) => {
            let cut = engine
                .wait_for_cut(
                    ctx.scope(),
                    SpaceSeq::ZERO,
                    &ctx.budget,
                    ctx.budget.remaining,
                )
                .await?;
            let seq = cut.cut.projected_seq;
            if cut.cut.generation != generation || seq <= *after {
                return Ok(None);
            }
            *pending = PendingEvent::Initial(seq);
            initial_refresh(engine, ctx, generation, delivered, seq).await
        }
        PendingEvent::ResyncRequired(seq) => {
            transport_refresh(engine, ctx, generation, delivered, Some(*seq)).await
        }
        PendingEvent::Space {
            scope,
            seq,
            scrubbable,
            event,
        } => {
            let Some(live) = event.clone_event() else {
                return if *scrubbable {
                    let target = engine.erasure_floor(scope).max(*seq);
                    transport_refresh(engine, ctx, generation, delivered, Some(target)).await
                } else {
                    Ok(None)
                };
            };
            if matches!(live.kind, SpaceEventKind::ResyncRequired) {
                transport_refresh(engine, ctx, generation, delivered, Some(live.seq)).await
            } else {
                space_delivery(engine, ctx, generation, delivered, &live).await
            }
        }
        PendingEvent::Lagged => transport_refresh(engine, ctx, generation, delivered, None).await,
        PendingEvent::Board(notice) => board_delivery(engine, ctx, delivered, notice).await,
        PendingEvent::Command(command) if command.direct => {
            direct_refresh(
                engine,
                ctx,
                generation,
                command.range.last_seq,
                command.range.last_seq,
                None,
            )
            .await
        }
        PendingEvent::Command(command) => command_refresh(engine, ctx, generation, command).await,
    }
}

async fn initial_refresh<'engine>(
    engine: &'engine ProjectionEngine,
    ctx: &SpaceContext,
    generation: ProjectionGeneration,
    delivered: SpaceSeq,
    through: SpaceSeq,
) -> Result<Option<EventDelivery<'engine>>, PortError> {
    let seq = if has_full_space_access(ctx) {
        through
    } else {
        delivered
    };
    direct_refresh(engine, ctx, generation, seq, through, Some(through)).await
}

async fn wait_event_publication(
    engine: &ProjectionEngine,
    generation: ProjectionGeneration,
) -> Result<bool, PortError> {
    let mut activation = engine.activation.subscribe();
    loop {
        if engine.admissions_permanently_closed() {
            return Err(DomainError::validation(ValidationReason::NotReady).into());
        }
        // An aborted handoff can reopen the same generation. Do not hold a
        // canonical permit while waiting for the publication lock or activation.
        let publication = engine.publication.read().await;
        if engine.admissions_permanently_closed() {
            return Err(DomainError::validation(ValidationReason::NotReady).into());
        }
        if engine.generation.load().store.generation() != generation {
            return Ok(false);
        }
        if engine.is_publication_serving() {
            return Ok(true);
        }
        drop(publication);
        activation
            .changed()
            .await
            .map_err(|_| DomainError::validation(ValidationReason::NotReady))?;
    }
}

// Callers hold publication admission for the active generation.
fn admitted_seq(engine: &ProjectionEngine, scope: &HistoryScope) -> Option<SpaceSeq> {
    engine
        .generation
        .load()
        .slot(&scope.space_id)
        .and_then(|slot| slot.admitted_cut())
        .filter(|cut| cut.cut.scope == *scope && !cut.base.repair_pending())
        .map(|cut| cut.cut.projected_seq)
}

fn has_full_space_access(ctx: &SpaceContext) -> bool {
    !matches!(
        ctx.auth().kind(),
        notarium_core::auth::PrincipalKind::Keeper(_)
    ) && ctx
        .auth()
        .spaces()
        .get(&ctx.scope().space_id)
        .is_some_and(|grant| grant.project_root.is_none() && grant.read_classes == DocClass::all())
}

async fn space_delivery<'engine>(
    engine: &'engine ProjectionEngine,
    ctx: &SpaceContext,
    generation: ProjectionGeneration,
    delivered: SpaceSeq,
    event: &SpaceEvent,
) -> Result<Option<EventDelivery<'engine>>, PortError> {
    if matches!(event.kind, SpaceEventKind::GraphSettled { .. }) && !has_full_space_access(ctx) {
        return Ok(None);
    }
    let lifecycle_closing = matches!(
        event.kind,
        SpaceEventKind::Lifecycle(SpaceLifecycle::Closing | SpaceLifecycle::Archived)
    );
    let mut head_retries = 0usize;
    while wait_event_publication(engine, generation).await? {
        let live = engine.live_handle_async(ctx.scope(), &ctx.budget).await?;
        let mut permit = live.read(&ctx.budget).await?;
        if lifecycle_closing {
            can_view_lifecycle_entry(ctx, &permit)?;
        } else {
            can_view_entry(ctx, &permit)?;
        }
        if event.seq > permit.head() {
            return Ok(None);
        }

        let mut pending_change_taint = PendingTaint::CLEAN;
        let kind = if let SpaceEventKind::Changed(change) = &event.kind {
            let floor = engine.erasure_floor(&event.scope);
            if event.seq <= floor {
                drop(permit);
                let target = floor.max(event.seq);
                return transport_refresh(engine, ctx, generation, delivered, Some(target)).await;
            }
            if has_full_space_access(ctx)
                && matches!(change.entity, EntityId::Note(_) | EntityId::Folder(_))
            {
                // Full-Space grants see all note and folder metadata changes
                // above the erasure floor without modifying MutationEffect;
                // skip the canonical DB trip.
                SpaceEventKind::Changed(change.clone())
            } else {
                let head = permit.head();
                drop(permit);
                let visible = engine
                    .canonical()
                    .filter_projection_event_change(
                        &engine.projection_context_for(ctx),
                        ctx,
                        change.clone(),
                    )
                    .await?;
                permit = live.read(&ctx.budget).await?;
                can_view_entry(ctx, &permit)?;
                let Some((change, change_taint)) = visible else {
                    if permit.head() != head && head_retries < MAX_HEAD_RETRIES {
                        head_retries += 1;
                        continue;
                    }
                    return Ok(None);
                };
                if permit.head() != head {
                    head_retries += 1;
                    if head_retries < MAX_HEAD_RETRIES {
                        change_taint.discard();
                        continue;
                    }
                    if can_confirm_change_at_current_head(ctx, &permit, &change)? {
                        pending_change_taint = change_taint;
                        SpaceEventKind::ResyncRequired
                    } else {
                        change_taint.discard();
                        return Ok(None);
                    }
                } else {
                    pending_change_taint = change_taint;
                    SpaceEventKind::Changed(change)
                }
            }
        } else {
            if let SpaceEventKind::Job(job) = &event.kind {
                if ctx
                    .auth()
                    .can_view_job_kind(permit.space(), &job.kind)
                    .is_err()
                {
                    return Ok(None);
                }
                if !has_full_space_access(ctx) {
                    let staged_ctx = ctx.with_staged_taint();
                    drop(permit);
                    let visible = match engine.canonical().get_job(staged_ctx, job.id.clone()).await
                    {
                        Ok(_) => true,
                        Err(PortError::Domain(DomainError::ResourceNotFound)) => false,
                        Err(err) => return Err(err),
                    };
                    if !visible {
                        return Ok(None);
                    }
                    permit = live.read(&ctx.budget).await?;
                    can_view_entry(ctx, &permit)?;
                    if event.seq > permit.head() {
                        return Ok(None);
                    }
                    if ctx
                        .auth()
                        .can_view_job_kind(permit.space(), &job.kind)
                        .is_err()
                    {
                        return Ok(None);
                    }
                }
                if let ContentJobKind::Export { notes, .. } = &job.kind {
                    for note in notes {
                        if !can_view_note(ctx, &permit, note)? {
                            return Ok(None);
                        }
                    }
                }
                let floor = engine.erasure_floor(&event.scope);
                if event.seq <= floor {
                    drop(permit);
                    let target = floor.max(event.seq);
                    return transport_refresh(engine, ctx, generation, delivered, Some(target))
                        .await;
                }
            }
            event.kind.clone()
        };
        let Ok(admission) = engine.admit_delivery(DeliveryAdmission::Generation(generation)) else {
            pending_change_taint.discard();
            continue;
        };
        let seq = if matches!(kind, SpaceEventKind::Lifecycle(_) | SpaceEventKind::Job(_))
            && !has_full_space_access(ctx)
        {
            delivered
        } else {
            event.seq
        };
        return Ok(Some(EventDelivery {
            seq,
            floor: event.seq,
            kind,
            permit,
            change_taint: pending_change_taint,
            _admission: admission,
        }));
    }
    Ok(None)
}

async fn transport_refresh<'engine>(
    engine: &'engine ProjectionEngine,
    ctx: &SpaceContext,
    generation: ProjectionGeneration,
    delivered: SpaceSeq,
    requested: Option<SpaceSeq>,
) -> Result<Option<EventDelivery<'engine>>, PortError> {
    while wait_event_publication(engine, generation).await? {
        let permit = engine
            .live_handle_async(ctx.scope(), &ctx.budget)
            .await?
            .read(&ctx.budget)
            .await?;
        can_view_entry(ctx, &permit)?;
        let Ok(admission) = engine.admit_delivery(DeliveryAdmission::Generation(generation)) else {
            continue;
        };
        // A transport notification may lead projection. Refreshing at a newer
        // canonical cursor would suppress the delivery when its cut catches up.
        let projected = admitted_seq(engine, ctx.scope()).unwrap_or(delivered);
        let floor = match requested {
            Some(seq) => seq.min(permit.head()).min(projected),
            None => projected,
        }
        .max(delivered);
        let seq = if has_full_space_access(ctx) {
            floor
        } else {
            delivered
        };
        return Ok(Some(EventDelivery {
            seq,
            floor,
            kind: SpaceEventKind::ResyncRequired,
            permit,
            change_taint: PendingTaint::CLEAN,
            _admission: admission,
        }));
    }
    Ok(None)
}

async fn direct_refresh<'engine>(
    engine: &'engine ProjectionEngine,
    ctx: &SpaceContext,
    generation: ProjectionGeneration,
    seq: SpaceSeq,
    floor: SpaceSeq,
    ready_through: Option<SpaceSeq>,
) -> Result<Option<EventDelivery<'engine>>, PortError> {
    while wait_event_publication(engine, generation).await? {
        if let Some(through) = ready_through {
            let cut = engine
                .wait_for_cut(ctx.scope(), through, &ctx.budget, ctx.budget.remaining)
                .await?;
            if cut.cut.generation != generation {
                return Ok(None);
            }
        }
        let permit = engine
            .live_handle_async(ctx.scope(), &ctx.budget)
            .await?
            .read(&ctx.budget)
            .await?;
        can_view_entry(ctx, &permit)?;
        if seq > permit.head() {
            return Ok(None);
        }
        let Ok(admission) = engine.admit_delivery(DeliveryAdmission::Generation(generation)) else {
            continue;
        };
        return Ok(Some(EventDelivery {
            seq,
            floor: floor.max(seq),
            kind: SpaceEventKind::ResyncRequired,
            permit,
            change_taint: PendingTaint::CLEAN,
            _admission: admission,
        }));
    }
    Ok(None)
}

async fn command_refresh<'engine>(
    engine: &'engine ProjectionEngine,
    ctx: &SpaceContext,
    generation: ProjectionGeneration,
    command: &mut PendingCommandRefresh,
) -> Result<Option<EventDelivery<'engine>>, PortError> {
    let mut head_retries = 0usize;
    while wait_event_publication(engine, generation).await? {
        if let Some(proof) = &command.proof {
            let live = engine.live_handle_async(ctx.scope(), &ctx.budget).await?;
            let head = {
                let permit = live.read(&ctx.budget).await?;
                can_view_entry(ctx, &permit)?;
                if command.range.last_seq > permit.head() {
                    return Ok(None);
                }
                permit.head()
            };
            let visible = engine
                .canonical()
                .filter_projection_event_change(
                    &engine.projection_context_for(ctx),
                    ctx,
                    proof.clone(),
                )
                .await?;
            let permit = live.read(&ctx.budget).await?;
            can_view_entry(ctx, &permit)?;
            let Some((_change, change_taint)) = visible else {
                if permit.head() != head && head_retries < MAX_HEAD_RETRIES {
                    head_retries += 1;
                    continue;
                }
                command.proof = None;
                continue;
            };
            if permit.head() != head {
                head_retries += 1;
                if head_retries < MAX_HEAD_RETRIES {
                    change_taint.discard();
                    continue;
                }
                if !can_confirm_change_at_current_head(ctx, &permit, proof)? {
                    change_taint.discard();
                    command.proof = None;
                    return Ok(None);
                }
            }
            let Ok(admission) = engine.admit_delivery(DeliveryAdmission::Generation(generation))
            else {
                change_taint.discard();
                continue;
            };
            return Ok(Some(EventDelivery {
                seq: command.range.last_seq,
                floor: command.range.last_seq,
                kind: SpaceEventKind::ResyncRequired,
                permit,
                change_taint,
                _admission: admission,
            }));
        }

        if command.after == command.range.last_seq {
            return Ok(None);
        }
        command.page_in_flight = true;
        let page = scan_command_changes(engine, ctx, command).await;
        command.page_in_flight = false;
        if let Err(error) = page {
            if matches!(error, PortError::DeadlineExceeded(_)) && command.reduce_page() {
                continue;
            }
            return Err(error);
        }
    }
    Ok(None)
}

async fn scan_command_changes(
    engine: &ProjectionEngine,
    ctx: &SpaceContext,
    command: &mut PendingCommandRefresh,
) -> Result<(), PortError> {
    let limit = command.page_limit;
    let span = command.range;
    let after = ChangeCursor {
        scope: ctx.scope().clone(),
        after: command.after,
    };
    let ChangeReadResult::Log(page) = engine
        .canonical()
        .read_changes(
            ctx.with_staged_taint(),
            ChangeRead::Log {
                after,
                through: span.last_seq,
                limit,
            },
        )
        .await?
    else {
        return Err(DomainError::validation(ValidationReason::InvalidState).into());
    };
    page.next.check(ctx.scope())?;
    if page.cutoff != span.last_seq
        || page.next.after <= command.after
        || page.next.after > span.last_seq
        || page
            .changes
            .iter()
            .any(|change| change.command_range != span)
    {
        return Err(DomainError::validation(ValidationReason::InvalidState).into());
    }

    // Classless note moves can be physical rank updates for an unchanged
    // neighbor. Only consult the exact canonical page when an already-visible
    // candidate needs this distinction, and retain no unfiltered revision.
    let mut rank_changes = BTreeSet::new();
    if page.changes.first().is_some_and(needs_rank_proof) {
        let effects = engine
            .canonical()
            .read_projection_delta_batch(
                &engine.projection_context_for(ctx),
                ctx.scope(),
                SpaceSeq::new(span.first_seq.get() - 1)?,
                span.last_seq,
                Some(command.after),
                limit,
            )
            .await?;
        rank_changes.extend(effects.rows.into_iter().filter_map(|effect| match effect {
            ProjectionDelta::Rank {
                rank,
                changes_placement: true,
            } => Some(rank.revision_id),
            _ => None,
        }));
    }

    if let Some(mut proof) = page
        .changes
        .into_iter()
        .find(|change| !needs_rank_proof(change) || rank_changes.contains(&change.revision))
    {
        command.after = proof.cursor.after;
        proof.effect = MutationEffect::NoRelevantEffect;
        command.proof = Some(proof);
    } else {
        // Empty authorization-filtered pages still advance the physical cursor.
        command.after = page.next.after;
    }
    Ok(())
}

fn needs_rank_proof(change: &Change) -> bool {
    matches!(change.entity, EntityId::Note(_))
        && change.kind == ChangeKind::Move
        && change.class.is_none()
}

async fn board_delivery<'engine>(
    engine: &'engine ProjectionEngine,
    ctx: &SpaceContext,
    delivered: SpaceSeq,
    notice: &mut BoardNotice,
) -> Result<Option<EventDelivery<'engine>>, PortError> {
    let mut head_retries = 0usize;
    let mut resync_only = false;
    loop {
        if !wait_event_publication(engine, notice.generation).await? {
            return Ok(None);
        }
        let early_floor = engine.erasure_floor(&notice.scope);
        if notice.seq <= early_floor {
            resync_only = true;
        }
        let live = engine.live_handle_async(&notice.scope, &ctx.budget).await?;
        let (head, view, source, lazy_compute) = {
            let permit = live.read(&ctx.budget).await?;
            can_view_entry(ctx, &permit)?;
            if notice.seq > permit.head() {
                return Ok(None);
            }
            let Some(data) = notice.data.clone_data() else {
                drop(permit);
                let floor = engine.erasure_floor(&notice.scope);
                return transport_refresh(
                    engine,
                    ctx,
                    notice.generation,
                    delivered,
                    Some(floor.max(notice.seq)),
                )
                .await;
            };
            let Some(audience) = board_audience_now(ctx, &permit, &data)? else {
                return Ok(None);
            };
            if audience == BoardAudience::Scoped
                && !data.affected_visible(ctx, &permit, &data.source)?
            {
                return Ok(None);
            }
            let floor = engine.erasure_floor(&notice.scope);
            if notice.seq <= floor {
                drop(permit);
                return transport_refresh(
                    engine,
                    ctx,
                    notice.generation,
                    delivered,
                    Some(floor.max(notice.seq)),
                )
                .await;
            }
            if permit.head() == notice.seq {
                let payload = if resync_only {
                    BoardNoticePayload::ResyncOnly
                } else {
                    resync_only = true;
                    data.payload
                };
                match (audience, payload) {
                    (BoardAudience::Full, BoardNoticePayload::Lazy { descriptor, budget }) => (
                        permit.head(),
                        data.view,
                        data.source,
                        Some((descriptor, budget)),
                    ),
                    (BoardAudience::Full, BoardNoticePayload::Published(delta)) => {
                        let Ok(admission) =
                            engine.admit_delivery(DeliveryAdmission::Generation(notice.generation))
                        else {
                            continue;
                        };
                        if !board_ranks_visible(ctx, &permit, &delta)? {
                            return Ok(None);
                        }
                        let kind = SpaceEventKind::Board(delta);
                        return Ok(Some(EventDelivery {
                            seq: notice.seq,
                            floor: notice.seq,
                            kind,
                            permit,
                            change_taint: PendingTaint::CLEAN,
                            _admission: admission,
                        }));
                    }
                    _ => {
                        let Ok(admission) =
                            engine.admit_delivery(DeliveryAdmission::Generation(notice.generation))
                        else {
                            continue;
                        };
                        return Ok(Some(EventDelivery {
                            seq: notice.seq,
                            floor: notice.seq,
                            kind: SpaceEventKind::ResyncRequired,
                            permit,
                            change_taint: PendingTaint::CLEAN,
                            _admission: admission,
                        }));
                    }
                }
            } else {
                (permit.head(), data.view, data.source, None)
            }
        };

        if let Some((descriptor, budget)) = lazy_compute {
            let delta = engine
                .compute_board_delta(
                    &notice.scope,
                    notice.generation,
                    notice.seq,
                    &view,
                    source.folder(),
                    &descriptor,
                    budget,
                )
                .await?;
            let floor = engine.erasure_floor(&notice.scope);
            let Some(data) = notice.data.clone_data() else {
                return transport_refresh(
                    engine,
                    ctx,
                    notice.generation,
                    delivered,
                    Some(floor.max(notice.seq)),
                )
                .await;
            };
            if notice.seq <= floor {
                return transport_refresh(
                    engine,
                    ctx,
                    notice.generation,
                    delivered,
                    Some(floor.max(notice.seq)),
                )
                .await;
            }
            let permit = live.read(&ctx.budget).await?;
            can_view_entry(ctx, &permit)?;
            if permit.head() != notice.seq {
                // Canonical head moved while materializing the board payload.
                // Re-enter the loop with `resync_only = true` to validate the current source.
                continue;
            }
            let Some(audience) = board_audience_now(ctx, &permit, &data)? else {
                return Ok(None);
            };
            let Ok(admission) =
                engine.admit_delivery(DeliveryAdmission::Generation(notice.generation))
            else {
                continue;
            };
            let kind = match (audience, delta) {
                (BoardAudience::Full, Some(delta)) => {
                    if !board_ranks_visible(ctx, &permit, &delta)? {
                        return Ok(None);
                    }
                    SpaceEventKind::Board(delta)
                }
                _ => SpaceEventKind::ResyncRequired,
            };
            return Ok(Some(EventDelivery {
                seq: notice.seq,
                floor: notice.seq,
                kind,
                permit,
                change_taint: PendingTaint::CLEAN,
                _admission: admission,
            }));
        }

        // Counts may include now-hidden contributors. Keep only the immutable
        // source facts while the projection catches up to the canonical head.
        resync_only = true;

        let cut = engine
            .wait_for_cut(&notice.scope, head, &ctx.budget, ctx.budget.remaining)
            .await?;
        if cut.cut.generation != notice.generation {
            return Ok(None);
        }
        let definition = engine
            .board_definition(&cut, cut.cut.projected_seq, &view)
            .await;
        let permit = live.read(&ctx.budget).await?;
        can_view_entry(ctx, &permit)?;
        let floor = engine.erasure_floor(&notice.scope);
        let Some(data) = notice.data.clone_data() else {
            drop(permit);
            return transport_refresh(
                engine,
                ctx,
                notice.generation,
                delivered,
                Some(floor.max(notice.seq)),
            )
            .await;
        };
        if notice.seq <= floor {
            drop(permit);
            return transport_refresh(
                engine,
                ctx,
                notice.generation,
                delivered,
                Some(floor.max(notice.seq)),
            )
            .await;
        }
        if permit.head() != cut.cut.projected_seq {
            if head_retries < MAX_HEAD_RETRIES {
                head_retries += 1;
                continue;
            }
            return Ok(None);
        }

        let definition = match definition {
            Ok(Some(definition)) => definition,
            Ok(None) => return Ok(None),
            Err(PortError::Domain(ref error)) if error.requires_resync() => return Ok(None),
            Err(error) => return Err(error),
        };
        let Some(previous) = board_audience_now(ctx, &permit, &data)? else {
            return Ok(None);
        };
        let Some(current) = definition.source.audience(ctx, &permit) else {
            return Ok(None);
        };
        if (previous == BoardAudience::Scoped || current == BoardAudience::Scoped)
            && !data.affected_visible(ctx, &permit, &definition.source)?
        {
            return Ok(None);
        }
        let Ok(admission) = engine.admit_delivery(DeliveryAdmission::Generation(notice.generation))
        else {
            continue;
        };
        return Ok(Some(EventDelivery {
            seq: notice.seq,
            floor: notice.seq,
            kind: SpaceEventKind::ResyncRequired,
            permit,
            change_taint: PendingTaint::CLEAN,
            _admission: admission,
        }));
    }
}

fn board_audience_now(
    ctx: &SpaceContext,
    permit: &LiveReadPermit,
    data: &BoardNoticeData,
) -> Result<Option<BoardAudience>, PortError> {
    let LiveNoteStatus::ActiveVisible(facts) =
        permit.classify(ctx, &data.view.note, true, Default::default())?
    else {
        return Ok(None);
    };
    if ctx.auth().can_view_resource(&facts).is_err() {
        return Ok(None);
    }
    Ok(data.source.audience(ctx, permit))
}

fn board_ranks_visible(
    ctx: &SpaceContext,
    permit: &LiveReadPermit,
    delta: &BoardDelta,
) -> Result<bool, PortError> {
    for (note, _) in &delta.ranks {
        if !can_view_note(ctx, permit, note)? {
            return Ok(false);
        }
    }
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn outer_deadline_reduces_only_an_in_flight_command_page() {
        let after = SpaceSeq::new(4).unwrap();
        let mut command = PendingCommandRefresh {
            range: CommandSeqRange::new(SpaceSeq::new(1).unwrap(), SpaceSeq::new(8).unwrap())
                .unwrap(),
            after,
            proof: None,
            page_limit: PageLimit::new(64).unwrap(),
            page_in_flight: false,
            direct: false,
        };
        command.on_outer_deadline();
        assert_eq!(command.page_limit.get(), 64);
        for expected in [32, 16, 8, 4, 2, 1, 1] {
            command.page_in_flight = true;
            command.on_outer_deadline();
            assert_eq!(command.page_limit.get(), expected);
            assert_eq!(command.after, after);
            assert!(!command.page_in_flight);
        }
    }

    #[tokio::test]
    async fn scan_command_changes_uses_staged_taint_without_mutating_caller() {
        use notarium_canonical::{CanonicalConfig, CanonicalRuntime, CreateSpaceSpec};
        use notarium_core::{
            auth::{EngineAuthContext, SpaceGrant, SpaceKind, SpaceRole, VerifiedHuman},
            epoch::DataRoot,
            ids::{
                AgentRunId, CommandKey, ContentDigest, FolderId, GrantId, HistoryIncarnation,
                InstallationId, LeaseEpoch, NoteId, PrincipalId, ProjectionGeneration, RequestId,
                SpaceId,
            },
            ports::{CreateNote, Mutation, NoteWritePort, Preconditions, ServiceAuthority},
            receipt::CommandIdentity,
        };
        use std::{collections::BTreeMap, time::Duration};

        let dir =
            std::env::temp_dir().join(format!("notarium-scan-staged-taint-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let root = DataRoot::new(&dir);
        let budget = || CallBudget {
            request: RequestId::from_bytes([0x60; 16]),
            remaining: Duration::from_secs(10),
            cancellation: Cancellation::default(),
        };
        let (canonical, runtime) = CanonicalRuntime::open(CanonicalConfig::local_default(
            InstallationId::from_bytes([0x61; 16]),
            root.clone(),
        ))
        .await
        .unwrap();
        let owner = PrincipalId::from_bytes([0x62; 16]);
        let primary_id = SpaceId::from_bytes([0x63; 16]);
        let foreign_id = SpaceId::from_bytes([0x64; 16]);
        let primary_scope = canonical
            .create_space(CreateSpaceSpec {
                space_id: primary_id.clone(),
                incarnation: HistoryIncarnation::from_bytes([0x63; 16]),
                root_folder_id: FolderId::from_bytes([0x63; 16]),
                slug: "scan-primary".into(),
                kind: SpaceKind::Personal,
                owner: owner.clone(),
                active_epoch: LeaseEpoch::new(1).unwrap(),
                initial_last_seq: SpaceSeq::ZERO,
                created_at: None,
            })
            .await
            .unwrap()
            .scope;
        let foreign_scope = canonical
            .create_space(CreateSpaceSpec {
                space_id: foreign_id.clone(),
                incarnation: HistoryIncarnation::from_bytes([0x64; 16]),
                root_folder_id: FolderId::from_bytes([0x64; 16]),
                slug: "scan-foreign".into(),
                kind: SpaceKind::Shared,
                owner: owner.clone(),
                active_epoch: LeaseEpoch::new(1).unwrap(),
                initial_last_seq: SpaceSeq::ZERO,
                created_at: None,
            })
            .await
            .unwrap()
            .scope;
        let grants = BTreeMap::from([
            (
                primary_scope.space_id.clone(),
                SpaceGrant {
                    role: SpaceRole::Owner,
                    read_classes: DocClass::all(),
                    write_classes: DocClass::all(),
                    project_root: None,
                },
            ),
            (
                foreign_scope.space_id.clone(),
                SpaceGrant {
                    role: SpaceRole::Owner,
                    read_classes: DocClass::all(),
                    write_classes: DocClass::all(),
                    project_root: None,
                },
            ),
        ]);
        let owner_auth = EngineAuthContext::for_human(VerifiedHuman::attest(
            owner.clone(),
            GrantId::from_bytes([0x65; 16]),
            grants.clone(),
            true,
        ));
        let created = canonical
            .create_note(
                SpaceContext::new(owner_auth.clone(), foreign_scope.clone(), budget()).unwrap(),
                Mutation {
                    identity: CommandIdentity {
                        scope: foreign_scope.clone(),
                        actor: owner,
                        key: CommandKey::from_bytes([0x68; 16]),
                        hash: ContentDigest::from_bytes([0x69; 32]),
                    },
                    preconditions: Preconditions::default(),
                    input: CreateNote {
                        folder_page: false,
                        note: NoteId::from_bytes([0x66; 16]),
                        parent: None,
                        slug: "foreign-note".into(),
                        class: DocClass::UserDoc,
                        carrier: "# Foreign\n".into(),
                    },
                },
            )
            .await
            .unwrap();
        let proj_runtime = crate::ProjectorRuntime::start_sqlite(
            canonical.clone(),
            MaintenanceContext {
                authority: ServiceAuthority::admit(ServicePurpose::Projection),
                budget: budget(),
            },
            root,
            ProjectionGeneration::new(1).unwrap(),
            crate::ProjectionConfig::default(),
        )
        .await
        .unwrap();
        let proj_engine = proj_runtime.engine();
        // Pinned to `primary_scope`, scanning `foreign_scope`: `read_changes` on
        // a foreign Space commits `TAINT_EXTERNAL_SPACE` to the passed context.
        // Because `scan_command_changes` passes `ctx.with_staged_taint()`, the
        // caller's live `BranchTaint` MUST remain clean (0) until delivery admission.
        let foreign_run_auth = owner_auth
            .for_agent_run(
                AgentRunId::from_bytes([0x67; 16]),
                primary_scope.space_id.clone(),
                ChatAudience::Personal,
                grants,
            )
            .unwrap();
        let foreign_run_ctx =
            SpaceContext::new(foreign_run_auth, foreign_scope.clone(), budget()).unwrap();
        let seq = created.receipt.seq();
        let mut cmd = PendingCommandRefresh {
            range: CommandSeqRange::new(seq, seq).unwrap(),
            after: SpaceSeq::ZERO,
            proof: None,
            page_limit: PageLimit::new(64).unwrap(),
            page_in_flight: false,
            direct: false,
        };
        scan_command_changes(&proj_engine, &foreign_run_ctx, &mut cmd)
            .await
            .unwrap();
        assert_eq!(
            foreign_run_ctx.auth().taint().bits(),
            0,
            "scan_command_changes must not mutate caller live taint before delivery admission"
        );
        assert!(cmd.proof.is_some());
        proj_runtime.shutdown().await.unwrap();
        runtime.shutdown().await.unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }
}
