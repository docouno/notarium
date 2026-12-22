use std::{collections::BTreeMap, sync::atomic::Ordering, time::Duration};

use notarium_canonical::{CanonicalStore, RoomCommandSettlement};
use notarium_core::{
    DomainError,
    auth::PrincipalKind,
    classes::{DocClass, authorize_field_key},
    error::{CommitEffect, PortError, ValidationReason},
    ids::RevisionId,
    patch::{BodyPatchPlan, HeaderMutation},
    ports::{
        CallBudget, EditNote, ExternalObservationResult, InterceptedMutation, InterceptedOutcome,
        InterceptedPayload, InterceptionResult, SpaceContext,
    },
    value::YamlValue,
};
use notarium_syntax::live::{RoomCarrierState as HeaderState, merge_raw_header};

use crate::{
    carrier::{AppliedFm, AppliedFmEntry, authorize_collab_key, project_body},
    hub::{cancelled_error, deadline_error, operation_error, unknown},
    wire::encode_update,
};

use super::{
    InterceptReply, Room,
    persistence::{digest, invalid_state, revision_conflict},
};

pub(super) struct InterceptOutcome {
    pub(super) reply: InterceptReply,
    pub(super) fatal: Option<PortError>,
}

impl Room {
    pub(super) async fn intercept_command(
        &mut self,
        request: InterceptedMutation,
    ) -> InterceptOutcome {
        if let Some(guard) = request.context.canonical_effect()
            && let Err(error) = guard.check()
        {
            let reply = match error {
                PortError::Domain(domain) => Ok(InterceptionResult::Conflict(domain)),
                other => Err(other),
            };
            return InterceptOutcome {
                reply: InterceptReply::Result(reply),
                fatal: None,
            };
        }
        // Canonical callers compute identities from the persisted head. An
        // unrelated metadata commit can have advanced that revision.
        if let Err(error) = request.context.check_current(&self.lease.scope) {
            return InterceptOutcome {
                reply: InterceptReply::Result(Ok(InterceptionResult::Conflict(error))),
                fatal: None,
            };
        }
        let request_start = tokio::time::Instant::now();
        let facts = match self.refresh_metadata(&request.context.budget).await {
            Ok(facts) => facts,
            Err(error) if is_fatal_room_metadata_error(&error) => {
                let reply = if matches!(error, PortError::Domain(DomainError::ResourceNotFound)) {
                    InterceptReply::Result(Ok(InterceptionResult::Conflict(
                        DomainError::ResourceNotFound,
                    )))
                } else {
                    InterceptReply::RoomClosingNotStarted(Box::new(request))
                };
                return InterceptOutcome {
                    reply,
                    fatal: Some(error),
                };
            }
            Err(PortError::Domain(error)) => {
                return InterceptOutcome {
                    reply: InterceptReply::Result(Ok(InterceptionResult::Conflict(error))),
                    fatal: None,
                };
            }
            Err(error) => {
                let fatal = unknown(&error).then(|| error.clone());
                return InterceptOutcome {
                    reply: InterceptReply::Result(Err(error)),
                    fatal,
                };
            }
        };
        let mut fatal = None;
        let reply = match self
            .apply_command(request, facts, request_start, &mut fatal)
            .await
        {
            Ok(outcome) => Ok(InterceptionResult::Applied(Box::new(outcome))),
            Err(PortError::Domain(error)) => Ok(InterceptionResult::Conflict(error)),
            Err(error) => {
                if unknown(&error) && fatal.is_none() {
                    fatal = Some(error.clone());
                }
                Err(error)
            }
        };
        InterceptOutcome {
            reply: InterceptReply::Result(reply),
            fatal,
        }
    }

    async fn apply_command(
        &mut self,
        mut request: InterceptedMutation,
        facts: notarium_core::auth::ResourceFacts,
        request_start: tokio::time::Instant,
        fatal: &mut Option<PortError>,
    ) -> Result<InterceptedOutcome, PortError> {
        if let Some(guard) = request.context.canonical_effect() {
            guard.check()?;
        }
        self.recheck_peer_access(&facts);
        request
            .context
            .auth()
            .authorize_direct_write(&facts, &facts)?;
        let (body, header, board_fields, entity_revision) = match &request.payload {
            InterceptedPayload::EditNote { body, header, .. } => {
                (Some(body), Some(header), None, None)
            }
            InterceptedPayload::ExternalObservation {
                observation,
                body,
                header,
                ..
            } => {
                if request.context.confirmed_chat_step().is_some() {
                    return Err(DomainError::validation(ValidationReason::InvalidAuthority).into());
                }
                (
                    Some(body),
                    Some(header),
                    None,
                    Some(&observation.base_revision),
                )
            }
            InterceptedPayload::MoveBoardCard { card, .. } => {
                if request.context.confirmed_chat_step().is_some() {
                    return Err(DomainError::validation(ValidationReason::InvalidAuthority).into());
                }
                (None, None, Some(&card.fields), Some(&card.expected_note))
            }
        };
        // Lease mismatch uses `InvalidAuthority` for parity with closed rooms.
        if request
            .preconditions
            .lease
            .is_some_and(|lease| lease != self.lease.epoch)
        {
            return Err(DomainError::validation(ValidationReason::InvalidAuthority).into());
        }
        let revision = &self.carrier.carrier_rev_id;
        let (body_id, header_id) = CanonicalStore::derive_carrier_identities(revision);
        if request
            .preconditions
            .revision
            .as_ref()
            .is_some_and(|rev| rev != revision)
            || entity_revision.is_some_and(|rev| rev != revision)
            || request
                .preconditions
                .lineage
                .is_some_and(|lineage| lineage != self.lease.lineage)
            || body.is_some_and(|body| body.body_identity != body_id)
            || matches!(header, Some(HeaderMutation::RawHeader(raw)) if raw.header_identity != header_id)
        {
            return Err(self.conflict().into());
        }
        let live_body = self.twin.live_body();
        let live_fm = self.twin.live_overrides().map_err(invalid_state)?;
        let mut pending = self.carrier.pending_fields(&live_fm);
        let automated = matches!(
            request.context.auth().kind(),
            PrincipalKind::AgentRun(_) | PrincipalKind::Keeper(_)
        );
        // Compute full-carrier change detection at most once and only when
        // board eligibility or autonomous-run separation actually needs it.
        let mut live_changed_cache: Option<bool> = None;
        let check_live_changed = |carrier: &crate::carrier::RoomCarrierState,
                                  first_dirty: bool,
                                  cache: &mut Option<bool>|
         -> Result<bool, PortError> {
            if !first_dirty {
                return Ok(false);
            }
            if let Some(changed) = *cache {
                return Ok(changed);
            }
            let changed = !carrier.matches_base(&carrier.materialize(&live_body, &live_fm)?);
            *cache = Some(changed);
            Ok(changed)
        };
        // Board facts cover the persisted view cut. Live edits can change
        // the target's group or eligibility without advancing that cut.
        if board_fields.is_some()
            && check_live_changed(
                &self.carrier,
                self.first_dirty.is_some(),
                &mut live_changed_cache,
            )?
        {
            self.checkpoint_for_command(&request.context, request_start, fatal)
                .await?;
            return Err(self.conflict().into());
        }
        let body_mismatch = body.is_some_and(|body| {
            !body.edits.is_empty() && body.base_body_hash != digest(&live_body)
        });
        if body_mismatch || header_conflict(header, board_fields, &pending) {
            let before_rev = self.carrier.carrier_rev_id.clone();
            self.checkpoint_for_command(&request.context, request_start, fatal)
                .await?;
            live_changed_cache = None;
            // If checkpoint was a no-op (for example, a peer set and reverted
            // an override back to the base value), re-evaluate pending fields
            // instead of returning a spurious self-conflict on the same head.
            pending = self.carrier.pending_fields(&live_fm);
            if self.carrier.carrier_rev_id != before_rev
                || body_mismatch
                || header_conflict(header, board_fields, &pending)
            {
                return Err(self.conflict().into());
            }
        }

        let projection =
            self.header_projection(header, board_fields, &live_fm, pending, header_id)?;
        let mut body = body.filter(|body| !body.edits.is_empty()).cloned();

        // An autonomous run must never adopt earlier human keystrokes as its
        // own revision, because rolling it back would remove those keystrokes.
        if automated
            && check_live_changed(
                &self.carrier,
                self.first_dirty.is_some(),
                &mut live_changed_cache,
            )?
        {
            self.checkpoint_for_command(&request.context, request_start, fatal)
                .await?;
            if request.preconditions.revision.is_some() || entity_revision.is_some() {
                return Err(self.conflict().into());
            }
            if let Some(body) = &mut body {
                // The hash was checked against the live text that the human
                // checkpoint just saved. Rebind only the verified body spans.
                body.body_identity =
                    CanonicalStore::derive_carrier_identities(&self.carrier.carrier_rev_id).0;
            }
        }
        drop(live_body);

        let staged = self.prepare_command(body.as_ref(), projection);
        let (staged_update, materialized, fm) = match staged {
            Ok(value) => value,
            Err(error) => {
                if self.reset_staging(&[]).is_err() {
                    let err = operation_error(
                        b"collab_command_reset_staging",
                        CommitEffect::NotCommitted,
                    );
                    *fatal = Some(err.clone());
                    return Err(err);
                }
                return Err(error);
            }
        };
        let final_digest = digest(&materialized);
        let build_settlement = |this: &Self, carrier: &str| RoomCommandSettlement {
            owner_id: this.lease.owner.to_string(),
            expected_lease: this.lease.epoch,
            expected_lineage: this.lease.lineage,
            expected_base_rev: this.carrier.carrier_rev_id.clone(),
            final_carrier: carrier.to_owned(),
            yrs_snapshot: this.twin.staging_snapshot(),
            compacted_through_update_seq: Some(this.last_seq),
        };
        // Copying the command and encoding a snapshot both spend the caller's budget.
        let mut first = request.clone();
        let settlement = build_settlement(self, &materialized);
        let budget = &request.context.budget;
        first.context.budget.remaining = budget.remaining.saturating_sub(request_start.elapsed());
        let result = commit(&self.store, first, settlement).await;
        let mut retried = false;
        let result = if let Some((settlement, remaining)) = prepare_retry(
            &result,
            budget,
            request.context.canonical_effect(),
            || request_start.elapsed(),
            || build_settlement(self, &materialized),
        ) {
            retried = true;
            request.context.budget.remaining = remaining;
            commit(&self.store, request, settlement)
                .await
                .map_err(|error| {
                    if unknown(&error) {
                        error
                    } else {
                        operation_error(b"collab_command_retry_unresolved", CommitEffect::Unknown)
                    }
                })
        } else {
            result
        };
        let (revision, seq, replayed, outcome) = match result {
            Ok(value) => value,
            Err(error) if unknown(&error) => {
                *fatal = Some(error.clone());
                return Err(error);
            }
            Err(error) => {
                if self.reset_staging(&[]).is_err() {
                    let reset_err = operation_error(
                        b"collab_command_reset_staging",
                        CommitEffect::NotCommitted,
                    );
                    *fatal = Some(reset_err.clone());
                    return Err(reset_err);
                }
                return Err(error);
            }
        };
        if !retried && replayed {
            // Canonical returned an already-committed receipt without applying
            // our settlement; discard staged changes and preserve room state.
            if self.reset_staging(&[]).is_err() {
                let reset_err =
                    operation_error(b"collab_command_reset_staging", CommitEffect::NotCommitted);
                *fatal = Some(reset_err.clone());
                return Err(reset_err);
            }
            return Ok(outcome);
        }
        if retried && replayed && revision == self.carrier.carrier_rev_id {
            // A same-revision replay after an uncertain first attempt cannot
            // distinguish whether the first attempt settled this room's staged
            // update/dirty WAL or replayed an older receipt. Fence if anything
            // was staged or dirty so recovery reconciles from canonical DB.
            if staged_update != [0, 0] || self.first_dirty.is_some() {
                *fatal = Some(operation_error(
                    b"collab_command_replay_uncertain",
                    CommitEffect::Unknown,
                ));
            }
            return Ok(outcome);
        }
        // All fallible post-commit work now refers to a durable outcome. Fence
        // on an unexpected internal mismatch instead of running with two bases.
        self.last_self_seq.store(seq, Ordering::Release);
        let installed = self
            .twin
            .publish(&staged_update)
            .map_err(invalid_state)
            .and_then(|()| {
                self.carrier
                    .advance(revision, final_digest, &materialized, fm)
                    .map_err(Into::into)
            });
        if installed.is_err() {
            let install_err = operation_error(b"collab_command_install", CommitEffect::Unknown);
            *fatal = Some(install_err.clone());
            return Err(install_err);
        }
        self.settled();
        if staged_update != [0, 0] {
            self.broadcast(encode_update(&staged_update));
        }
        Ok(outcome)
    }

    async fn checkpoint_for_command(
        &mut self,
        context: &SpaceContext,
        request_start: tokio::time::Instant,
        fatal: &mut Option<PortError>,
    ) -> Result<(), PortError> {
        let outcome = self.checkpoint(&self.budget()).await;
        self.checkpoint_result(context, request_start, fatal, outcome)
            .await
    }

    async fn checkpoint_result(
        &mut self,
        context: &SpaceContext,
        request_start: tokio::time::Instant,
        fatal: &mut Option<PortError>,
        outcome: Result<(), PortError>,
    ) -> Result<(), PortError> {
        match outcome {
            // Even the last failed settlement can name a new revision. Never
            // forward that identity before checking the command's own grant.
            Ok(()) | Err(PortError::Domain(DomainError::RevisionConflict { .. })) => {}
            Err(error) => {
                if is_fatal_room_error(&error) {
                    *fatal = Some(error.clone());
                    return Err(operation_error(
                        b"collab_command_checkpoint_fatal",
                        if unknown(&error) {
                            CommitEffect::Unknown
                        } else {
                            CommitEffect::NotCommitted
                        },
                    ));
                }
                return Err(error);
            }
        }
        // Accepted peer edits settle under the room budget. Recheck the
        // command separately before disclosing the resulting revision.
        // A move or project mark can change access during checkpoint.
        let budget = command_budget(context, request_start)?;
        let facts = match self.refresh_metadata(&budget).await {
            Ok(facts) => facts,
            Err(error) => {
                if is_fatal_room_metadata_error(&error) {
                    *fatal = Some(error.clone());
                    if matches!(
                        error,
                        PortError::Domain(DomainError::ValidationFailed { ref diagnostic })
                            if matches!(
                                diagnostic.reason,
                                ValidationReason::InvalidState
                                    | ValidationReason::InvalidAuthority
                                    | ValidationReason::SourceMismatch
                            )
                    ) {
                        return Err(operation_error(
                            b"collab_command_checkpoint_fatal",
                            CommitEffect::NotCommitted,
                        ));
                    }
                }
                return Err(error);
            }
        };
        command_budget(context, request_start)?;
        self.recheck_peer_access(&facts);
        context.auth().authorize_direct_write(&facts, &facts)?;
        outcome.map_err(|_| self.conflict().into())
    }

    fn conflict(&self) -> DomainError {
        revision_conflict(self.carrier.carrier_rev_id.clone(), &self.lease)
    }

    fn prepare_command(
        &mut self,
        body: Option<&BodyPatchPlan>,
        projection: HeaderProjection,
    ) -> Result<(Vec<u8>, String, AppliedFm), PortError> {
        let (staged, staged_body, current_fm) = self
            .twin
            .stage_command(body, &projection.overrides, &self.carrier)
            .map_err(invalid_state)?;
        let final_body = staged_body.unwrap_or_else(|| self.twin.staging_body());
        let carrier = if let Some(header) = projection.raw_carrier {
            project_body(&header, &final_body)?
        } else {
            self.carrier.materialize(&final_body, &current_fm)?
        };
        Ok((staged, carrier, current_fm))
    }

    fn header_projection(
        &self,
        header: Option<&HeaderMutation>,
        board_fields: Option<&BTreeMap<String, Option<YamlValue>>>,
        live_fm: &AppliedFm,
        pending_fields: BTreeMap<String, Option<YamlValue>>,
        header_identity: notarium_core::ids::HeaderIdentity,
    ) -> Result<HeaderProjection, PortError> {
        let (fields, raw) = match header {
            Some(HeaderMutation::RawHeader(raw)) => (Some(&raw.semantic_delta), Some(raw)),
            Some(HeaderMutation::SemanticFields(fields)) => (Some(fields), None),
            _ => (board_fields, None),
        };
        if (raw.is_some() || fields.is_some_and(|fields| !fields.is_empty()))
            && !self.carrier.fm_writable
        {
            return Err(DomainError::validation(ValidationReason::FmNotWritable).into());
        }
        let mut overrides = AppliedFm::new();
        for (key, field) in fields.into_iter().flatten() {
            if raw.is_some() {
                // Raw header mutations may edit non-collab YAML keys (such as
                // `title` or `slug`) just as on closed notes; only keys
                // permitted in `fm_overrides` are mirrored into the CRDT map.
                authorize_field_key(key)?;
                if authorize_collab_key(key).is_err() {
                    continue;
                }
            } else {
                authorize_collab_key(key)?;
            }
            match AppliedFmEntry::from_field(field.clone()) {
                Ok(entry) => {
                    overrides.insert(key.clone(), entry);
                }
                Err(_) if raw.is_some() && !live_fm.contains_key(key) => {}
                Err(error) => return Err(error.into()),
            }
        }
        let raw_carrier = raw
            .map(|raw| {
                let state = HeaderState {
                    header_identity: header_identity.clone(),
                    base_carrier: self.carrier.header_merge_source(raw).to_owned(),
                    pending_fields,
                };
                merge_raw_header(&state, raw, DocClass::UserDoc, header_identity)
                    .map(|merged| merged.final_carrier)
            })
            .transpose()?;
        Ok(HeaderProjection {
            overrides,
            raw_carrier,
        })
    }
}

fn command_budget(
    context: &SpaceContext,
    request_start: tokio::time::Instant,
) -> Result<CallBudget, PortError> {
    if let Some(guard) = context.canonical_effect() {
        guard.check()?;
    }
    let mut budget = context.budget.clone();
    if budget.cancellation.is_cancelled() {
        return Err(cancelled_error(b"collab_command_recheck"));
    }
    budget.remaining = budget.remaining.saturating_sub(request_start.elapsed());
    if budget.remaining.is_zero() {
        return Err(deadline_error(b"collab_command_recheck"));
    }
    Ok(budget)
}

pub(crate) fn is_fatal_room_metadata_error(error: &PortError) -> bool {
    matches!(
        error,
        PortError::Domain(
            DomainError::ResourceNotFound
                | DomainError::ValidationFailed {
                    diagnostic: notarium_core::error::Diagnostic {
                        reason: ValidationReason::InvalidAuthority
                            | ValidationReason::SourceMismatch
                            | ValidationReason::InvalidState
                            | ValidationReason::HistoryIncarnationMismatch,
                        ..
                    },
                }
        )
    )
}

fn is_fatal_room_error(error: &PortError) -> bool {
    unknown(error) || is_fatal_room_metadata_error(error)
}

struct HeaderProjection {
    overrides: AppliedFm,
    raw_carrier: Option<String>,
}

fn header_conflict(
    header: Option<&HeaderMutation>,
    board: Option<&BTreeMap<String, Option<YamlValue>>>,
    pending: &BTreeMap<String, Option<YamlValue>>,
) -> bool {
    match header {
        Some(HeaderMutation::RawHeader(raw)) => raw
            .semantic_delta
            .keys()
            .any(|key| pending.contains_key(key)),
        Some(HeaderMutation::SemanticFields(fields)) => fields_conflict(pending, fields),
        _ => board.is_some_and(|fields| fields_conflict(pending, fields)),
    }
}

fn fields_conflict(
    pending: &BTreeMap<String, Option<YamlValue>>,
    fields: &BTreeMap<String, Option<YamlValue>>,
) -> bool {
    fields.iter().any(|(key, value)| {
        pending
            .get(key)
            .is_some_and(|peer_value| peer_value != value)
    })
}

// A stopped caller keeps the original uncertain outcome. Avoid encoding
// another snapshot if the budget is gone, then charge the time spent encoding.
fn prepare_retry<T, S>(
    first: &Result<T, PortError>,
    budget: &CallBudget,
    effect: Option<&notarium_core::ports::AuthorityGuard>,
    elapsed: impl Fn() -> Duration,
    build_settlement: impl FnOnce() -> S,
) -> Option<(S, Duration)> {
    if !first.as_ref().is_err_and(unknown) {
        return None;
    }
    let remaining = || {
        let left = budget.remaining.saturating_sub(elapsed());
        (!budget.cancellation.is_cancelled()
            && !left.is_zero()
            && effect.is_none_or(|guard| guard.check().is_ok()))
        .then_some(left)
    };
    remaining()?;
    let settlement = build_settlement();
    Some((settlement, remaining()?))
}

async fn commit(
    store: &CanonicalStore,
    request: InterceptedMutation,
    settlement: RoomCommandSettlement,
) -> Result<(RevisionId, u64, bool, InterceptedOutcome), PortError> {
    let InterceptedMutation {
        context,
        identity,
        preconditions,
        payload,
    } = request;
    match payload {
        InterceptedPayload::EditNote { note, plan, .. } => {
            let edit = store
                .commit_intercepted_edit_note(
                    context,
                    identity,
                    preconditions,
                    EditNote { note, plan },
                    settlement,
                )
                .await?;
            let revision = edit.value.revision.clone();
            let seq = edit.receipt.seq().get();
            let replayed = edit.replayed;
            Ok((
                revision,
                seq,
                replayed,
                InterceptedOutcome::NoteRevision(edit),
            ))
        }
        InterceptedPayload::ExternalObservation {
            observation,
            vault_commit,
            ..
        } => {
            let lineage = settlement.expected_lineage;
            match store
                .commit_intercepted_external_observation(
                    context,
                    identity,
                    preconditions,
                    observation,
                    settlement,
                    vault_commit,
                )
                .await?
            {
                ExternalObservationResult::Committed(edit) => {
                    let revision = edit.value.revision.clone();
                    let seq = edit.receipt.seq().get();
                    let replayed = edit.replayed;
                    Ok((
                        revision,
                        seq,
                        replayed,
                        InterceptedOutcome::ExternalObservation(
                            ExternalObservationResult::Committed(edit),
                        ),
                    ))
                }
                ExternalObservationResult::Conflict { current } => {
                    Err(DomainError::RevisionConflict {
                        current,
                        lineage: Some(lineage),
                    }
                    .into())
                }
                ExternalObservationResult::NoChange { .. } => Err(operation_error(
                    b"collab_external_receipt_missing",
                    CommitEffect::Unknown,
                )),
            }
        }
        InterceptedPayload::MoveBoardCard { card, facts } => {
            let moved = store
                .commit_intercepted_board_move(
                    context,
                    identity,
                    preconditions,
                    card,
                    *facts,
                    settlement,
                )
                .await?;
            let revision = moved.value.revision.revision.clone();
            let seq = moved.receipt.seq().get();
            let replayed = moved.replayed;
            Ok((
                revision,
                seq,
                replayed,
                InterceptedOutcome::BoardMove(moved),
            ))
        }
    }
}

#[cfg(test)]
mod checkpoint_tests;

#[cfg(test)]
mod tests {
    use std::cell::Cell;

    use notarium_core::{ids::RequestId, ports::Cancellation};

    use super::*;

    #[test]
    fn only_uncertain_commands_with_time_left_can_prepare_a_retry() {
        let budget = CallBudget {
            request: RequestId::from_bytes([1; 16]),
            cancellation: Cancellation::default(),
            remaining: Duration::from_secs(5),
        };
        let clock = Cell::new(Duration::from_secs(1));
        let elapsed = || clock.get();
        let unexpected = || panic!("prepared an ineligible retry");
        let rejected = Err::<(), _>(operation_error(b"first", CommitEffect::NotCommitted));
        assert!(prepare_retry(&Ok(()), &budget, None, elapsed, unexpected).is_none());
        assert!(prepare_retry(&rejected, &budget, None, elapsed, unexpected).is_none());

        let first = Err::<(), _>(operation_error(b"first", CommitEffect::Unknown));
        let retry = prepare_retry(&first, &budget, None, elapsed, || {
            clock.set(Duration::from_secs(3))
        });
        assert_eq!(retry, Some(((), Duration::from_secs(2))));

        // Stop during snapshot encoding, then try again with an already
        // exhausted budget. The latter must not invoke the builder at all.
        let expired = prepare_retry(&first, &budget, None, elapsed, || {
            clock.set(budget.remaining)
        });
        assert!(expired.is_none());
        assert!(prepare_retry(&first, &budget, None, elapsed, unexpected).is_none());

        clock.set(Duration::from_secs(1));
        let cancelled = prepare_retry(&first, &budget, None, elapsed, || {
            budget.cancellation.cancel()
        });
        assert!(cancelled.is_none());
        assert!(prepare_retry(&first, &budget, None, elapsed, unexpected).is_none());

        // A revoked AuthorityGuard must suppress retry before encoding a snapshot.
        struct RevokedLease;
        impl notarium_core::ports::RevocationLease for RevokedLease {
            fn check(&self) -> Result<(), PortError> {
                Err(DomainError::AuthenticationFailed.into())
            }
        }
        let live_budget = CallBudget {
            request: RequestId::from_bytes([2; 16]),
            cancellation: Cancellation::default(),
            remaining: Duration::from_secs(5),
        };
        let revoked = notarium_core::ports::AuthorityGuard::new(
            Cancellation::default(),
            None,
            std::sync::Arc::new(RevokedLease),
        );
        assert!(prepare_retry(&first, &live_budget, Some(&revoked), elapsed, unexpected).is_none());
    }
}
