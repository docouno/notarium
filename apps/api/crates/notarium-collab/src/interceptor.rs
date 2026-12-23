use std::sync::Weak;

use notarium_core::{
    DomainError,
    error::{CommitEffect, PortError, ValidationReason},
    ids::{NoteId, SpaceId},
    model::HistoryScope,
    ports::{
        ClosedRoomReservation, FilenamePin, InterceptedMutation, InterceptedPayload,
        InterceptionResult, LiveCollabInterceptor, PortFuture, RollbackReservation, SpaceContext,
    },
    receipt::CommandIdentity,
};
use tokio::{sync::oneshot, time::Instant};

use crate::{
    hub::{CollabHub, HubInner, cancelled_error, deadline_error, lock_slot, operation_error},
    room::{InterceptReply, RoomCommand},
};

const MAX_INTERCEPT_RETRIES: usize = 3;

fn check_canonical_effect(ctx: &SpaceContext) -> Result<(), PortError> {
    if let Some(guard) = ctx.canonical_effect() {
        guard.check()?;
    }
    Ok(())
}

async fn guard_cancelled(ctx: &SpaceContext) {
    match ctx.canonical_effect() {
        Some(guard) => guard.cancellation().cancelled().await,
        None => std::future::pending().await,
    }
}

async fn lock_slot_checked<'a>(
    slot: &'a crate::hub::RoomSlot,
    ctx: &SpaceContext,
) -> Result<tokio::sync::MutexGuard<'a, Option<crate::room::RoomHandle>>, PortError> {
    check_canonical_effect(ctx)?;
    let held = tokio::select! {
        biased;
        () = guard_cancelled(ctx) => {
            check_canonical_effect(ctx)?;
            return Err(cancelled_error(b"collab_slot"));
        }
        held = lock_slot(slot, &ctx.budget) => held?,
    };
    check_canonical_effect(ctx)?;
    Ok(held)
}

async fn recover_checked(
    hub: &HubInner,
    ctx: &SpaceContext,
    budget: &notarium_core::ports::CallBudget,
    scope: &HistoryScope,
    note: &NoteId,
) -> Result<bool, PortError> {
    check_canonical_effect(ctx)?;
    let recovered = tokio::select! {
        biased;
        () = guard_cancelled(ctx) => {
            check_canonical_effect(ctx)?;
            return Err(cancelled_error(b"collab_recover_unhosted"));
        }
        recovered = hub.recover(budget, scope, note) => recovered?,
    };
    check_canonical_effect(ctx)?;
    Ok(recovered)
}

async fn reserve_rollback_checked(
    hub: &HubInner,
    ctx: &SpaceContext,
    note: &NoteId,
    identity: CommandIdentity,
    deadline: Instant,
) -> Result<RollbackReservation, PortError> {
    check_canonical_effect(ctx)?;
    let cancellation = ctx.budget.cancellation.clone();
    let reserved = tokio::select! {
        biased;
        () = guard_cancelled(ctx) => {
            check_canonical_effect(ctx)?;
            return Err(cancelled_error(b"collab_reserve_rollback"));
        }
        () = cancellation.cancelled() => {
            return Err(cancelled_error(b"collab_reserve_rollback"));
        }
        result = tokio::time::timeout_at(
            deadline,
            hub.store.room_fences().reserve_rollback(ctx.scope(), note, identity),
        ) => match result {
            Ok(res) => res?,
            Err(_) => return Err(deadline_error(b"collab_reserve_rollback")),
        },
    };
    check_canonical_effect(ctx)?;
    Ok(reserved)
}

impl LiveCollabInterceptor for CollabHub {
    fn try_closed_room_reservation(
        &self,
        scope: &HistoryScope,
        note: &NoteId,
        identity: &CommandIdentity,
    ) -> Option<ClosedRoomReservation> {
        if self.0.has_live_slot(scope, note) {
            return None;
        }
        self.0
            .store
            .room_fences()
            .try_reserve_if_closed(scope, note, identity.clone())
    }

    fn space_has_live_rooms(&self, space: &SpaceId) -> bool {
        self.0.space_has_live_rooms(space)
    }

    fn intercept(&self, mut request: InterceptedMutation) -> PortFuture<'_, InterceptionResult> {
        Box::pin(async move {
            check_canonical_effect(&request.context)?;
            let note = match &request.payload {
                InterceptedPayload::EditNote { note, .. } => note.clone(),
                InterceptedPayload::MoveBoardCard { card, .. } => card.note.clone(),
                InterceptedPayload::ExternalObservation { observation, .. } => {
                    observation.note.clone()
                }
            };
            let scope = request.context.scope().clone();
            let cancellation = request.context.budget.cancellation.clone();
            let deadline = Instant::now()
                .checked_add(request.context.budget.remaining)
                .ok_or_else(|| DomainError::validation(ValidationReason::InvalidRange))?;

            for _ in 0..MAX_INTERCEPT_RETRIES {
                check_canonical_effect(&request.context)?;
                request.context.budget.remaining =
                    deadline.saturating_duration_since(Instant::now());
                let slot = self.0.slot(&scope, &note);
                let held = lock_slot_checked(&slot, &request.context).await?;
                let room = held
                    .as_ref()
                    .filter(|room| room.scope() == &scope && !room.stopped().is_cancelled())
                    .cloned();
                if let Some(room) = room {
                    drop(held);
                    let guard = request.context.canonical_effect().cloned();
                    let (reply, result) = oneshot::channel();
                    let send = tokio::select! {
                        biased;
                        () = async {
                            match guard.as_ref() {
                                Some(guard) => guard.cancellation().cancelled().await,
                                None => std::future::pending().await,
                            }
                        } => {
                            if let Some(guard) = guard.as_ref() {
                                guard.check()?;
                            }
                            return Err(operation_error(
                                b"collab_intercept_cancelled_before_enqueue",
                                CommitEffect::NotCommitted,
                            ));
                        }
                        () = cancellation.cancelled() => {
                            return Err(operation_error(
                                b"collab_intercept_cancelled_before_enqueue",
                                CommitEffect::NotCommitted,
                            ));
                        }
                        send = tokio::time::timeout_at(
                            deadline,
                            room.send(RoomCommand::Intercept {
                                request: Box::new(request),
                                reply,
                                deadline,
                            }),
                        ) => send,
                    };
                    match send {
                        Ok(Ok(())) => {}
                        Ok(Err(tokio::sync::mpsc::error::SendError(RoomCommand::Intercept {
                            request: returned,
                            ..
                        }))) => {
                            // Room closed its mailbox before servicing this mutation.
                            // Wait for it to finish stopping and retry on closed-room path.
                            request = *returned;
                            tokio::select! {
                                biased;
                                () = guard_cancelled(&request.context) => {
                                    check_canonical_effect(&request.context)?;
                                    return Err(operation_error(
                                        b"collab_intercept_cancelled_waiting_close",
                                        CommitEffect::NotCommitted,
                                    ));
                                }
                                () = cancellation.cancelled() => {
                                    return Err(operation_error(
                                        b"collab_intercept_cancelled_waiting_close",
                                        CommitEffect::NotCommitted,
                                    ));
                                }
                                waited = tokio::time::timeout_at(deadline, room.stopped().cancelled()) => {
                                    if waited.is_err() {
                                        return Err(operation_error(
                                            b"collab_intercept_wait_close_timeout",
                                            CommitEffect::NotCommitted,
                                        ));
                                    }
                                }
                            }
                            continue;
                        }
                        Ok(Err(_)) => unreachable!("sent RoomCommand::Intercept"),
                        Err(_) => {
                            return Err(operation_error(
                                b"collab_intercept_not_enqueued",
                                CommitEffect::NotCommitted,
                            ));
                        }
                    }
                    match result.await {
                        Ok(InterceptReply::Result(res)) => return res,
                        Ok(InterceptReply::RoomClosingNotStarted(returned)) => {
                            request = *returned;
                            tokio::select! {
                                biased;
                                () = guard_cancelled(&request.context) => {
                                    check_canonical_effect(&request.context)?;
                                    return Err(operation_error(
                                        b"collab_intercept_cancelled_waiting_close",
                                        CommitEffect::NotCommitted,
                                    ));
                                }
                                () = cancellation.cancelled() => {
                                    return Err(operation_error(
                                        b"collab_intercept_cancelled_waiting_close",
                                        CommitEffect::NotCommitted,
                                    ));
                                }
                                waited = tokio::time::timeout_at(deadline, room.stopped().cancelled()) => {
                                    if waited.is_err() {
                                        return Err(operation_error(
                                            b"collab_intercept_wait_close_timeout",
                                            CommitEffect::NotCommitted,
                                        ));
                                    }
                                }
                            }
                            continue;
                        }
                        Err(_) => {
                            return Err(operation_error(
                                b"collab_intercept_reply_lost",
                                CommitEffect::Unknown,
                            ));
                        }
                    }
                }
                request.context.budget.remaining =
                    deadline.saturating_duration_since(Instant::now());
                let step_budget = request.context.budget.clone();
                recover_checked(&self.0, &request.context, &step_budget, &scope, &note).await?;
                return match reserve_rollback_checked(
                    &self.0,
                    &request.context,
                    &note,
                    request.identity,
                    deadline,
                )
                .await?
                {
                    RollbackReservation::Closed(reservation) => {
                        Ok(InterceptionResult::ClosedRoomReservation(reservation))
                    }
                    // Another process owns the durable room lease. A local direct
                    // write cannot acquire a reservation across that lease.
                    RollbackReservation::SkippedRoomActive => Ok(InterceptionResult::Conflict(
                        DomainError::validation(ValidationReason::NotReady),
                    )),
                };
            }
            Err(operation_error(
                b"collab_intercept_retries_exhausted",
                CommitEffect::NotCommitted,
            ))
        })
    }

    fn reserve_rollback(
        &self,
        ctx: SpaceContext,
        note: NoteId,
        identity: CommandIdentity,
    ) -> PortFuture<'_, RollbackReservation> {
        Box::pin(async move {
            check_canonical_effect(&ctx)?;
            let deadline = Instant::now()
                .checked_add(ctx.budget.remaining)
                .ok_or_else(|| DomainError::validation(ValidationReason::InvalidRange))?;
            let slot = self.0.slot(ctx.scope(), &note);
            let held = lock_slot_checked(&slot, &ctx).await?;
            if !held
                .as_ref()
                .is_some_and(|room| room.scope() == ctx.scope() && !room.stopped().is_cancelled())
            {
                let mut step_budget = ctx.budget.clone();
                step_budget.remaining = deadline.saturating_duration_since(Instant::now());
                recover_checked(&self.0, &ctx, &step_budget, ctx.scope(), &note).await?;
            }
            reserve_rollback_checked(&self.0, &ctx, &note, identity, deadline).await
        })
    }

    fn filename_pin(&self, ctx: SpaceContext, note: NoteId) -> PortFuture<'_, FilenamePin> {
        Box::pin(async move {
            check_canonical_effect(&ctx)?;
            let deadline = Instant::now()
                .checked_add(ctx.budget.remaining)
                .ok_or_else(|| DomainError::validation(ValidationReason::InvalidRange))?;
            let slot = self.0.slot(ctx.scope(), &note);
            let held = lock_slot_checked(&slot, &ctx).await?;
            if let Some(room) = held
                .as_ref()
                .filter(|room| room.scope() == ctx.scope() && !room.stopped().is_cancelled())
            {
                return Ok(FilenamePin::Pinned {
                    note,
                    filename: room.slug(),
                    lease: room.epoch(),
                });
            }
            // Fast path on local single-process SQLite: if local fences report
            // neither fenced nor active, no active room exists anywhere.
            let local_fast_unpinned = self.0.store.is_local_sqlite()
                && !self
                    .0
                    .store
                    .room_fences()
                    .is_room_fenced(&ctx.scope().space_id, &note)
                && matches!(
                    self.0
                        .store
                        .room_fences()
                        .is_room_active(ctx.scope(), &note)
                        .await,
                    Ok(false)
                );
            if local_fast_unpinned {
                check_canonical_effect(&ctx)?;
                return Ok(FilenamePin::Unpinned);
            }
            // Recover any fenced/unhosted lease owned by this process, then
            // check durable storage so rooms active on another node still pin
            // their filename.
            let mut step_budget = ctx.budget.clone();
            step_budget.remaining = deadline.saturating_duration_since(Instant::now());
            recover_checked(&self.0, &ctx, &step_budget, ctx.scope(), &note).await?;
            step_budget.remaining = deadline.saturating_duration_since(Instant::now());
            let pin_info = tokio::select! {
                biased;
                () = guard_cancelled(&ctx) => {
                    check_canonical_effect(&ctx)?;
                    return Err(cancelled_error(b"collab_filename_pin"));
                }
                pin_info = self.0.store.read_active_room_pin_info(
                    Some(&step_budget),
                    ctx.scope(),
                    &note,
                ) => pin_info?,
            };
            check_canonical_effect(&ctx)?;
            if let Some((filename, lease)) = pin_info {
                return Ok(FilenamePin::Pinned {
                    note,
                    filename,
                    lease,
                });
            }
            Ok(FilenamePin::Unpinned)
        })
    }
}

pub(crate) struct WeakInterceptor(pub Weak<HubInner>);

impl WeakInterceptor {
    fn hub(&self) -> Result<CollabHub, PortError> {
        self.0
            .upgrade()
            .map(CollabHub)
            .ok_or_else(|| operation_error(b"collab_hub_unavailable", CommitEffect::NotCommitted))
    }
}

impl LiveCollabInterceptor for WeakInterceptor {
    fn try_closed_room_reservation(
        &self,
        scope: &HistoryScope,
        note: &NoteId,
        identity: &CommandIdentity,
    ) -> Option<ClosedRoomReservation> {
        self.0
            .upgrade()
            .map(CollabHub)?
            .try_closed_room_reservation(scope, note, identity)
    }

    fn space_has_live_rooms(&self, space: &SpaceId) -> bool {
        self.0
            .upgrade()
            .map(CollabHub)
            .is_some_and(|hub| hub.space_has_live_rooms(space))
    }

    fn intercept(&self, request: InterceptedMutation) -> PortFuture<'_, InterceptionResult> {
        Box::pin(async move { self.hub()?.intercept(request).await })
    }

    fn reserve_rollback(
        &self,
        ctx: SpaceContext,
        note: NoteId,
        identity: CommandIdentity,
    ) -> PortFuture<'_, RollbackReservation> {
        Box::pin(async move { self.hub()?.reserve_rollback(ctx, note, identity).await })
    }

    fn filename_pin(&self, ctx: SpaceContext, note: NoteId) -> PortFuture<'_, FilenamePin> {
        Box::pin(async move { self.hub()?.filename_pin(ctx, note).await })
    }
}
