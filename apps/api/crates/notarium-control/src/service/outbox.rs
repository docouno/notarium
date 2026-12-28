use super::ControlService;
use crate::{
    auth::token::random,
    error::{database_not_committed, invalid, unavailable},
    revocation::{PgRevocationNotify, REVOCATION_PG_CHANNEL},
    store::{
        Transaction,
        lease::OperationBudget,
        statements::{execute, read_rows, rows},
        target::*,
    },
};
use notarium_core::{
    error::{CommitEffect, PortError, ValidationReason},
    ids::RequestId,
    ports::*,
};
use serde::{Deserialize, Serialize};

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct SelectorEnvelope {
    version: u8,
    selector: RevocationSelector,
}

pub(super) async fn pending(
    tx: &mut Transaction,
    selector: RevocationSelector,
) -> Result<Vec<RequestId>, PortError> {
    let selector = serde_json::to_string(&SelectorEnvelope {
        version: 1,
        selector,
    })
    .map_err(|_| invalid(ValidationReason::InvalidState))?;
    let events = rows!(tx,(String,),fetch_all,
        "SELECT event_id FROM revocation_events WHERE selector=$1 AND delivered_at IS NULL ORDER BY event_id LIMIT 201",
        "SELECT event_id FROM v1_control.revocation_events WHERE selector=$1 AND delivered_at IS NULL ORDER BY event_id LIMIT 201";&selector)?;
    if events.len() > 200 {
        return Err(invalid(ValidationReason::BudgetExceeded));
    }
    events
        .into_iter()
        .map(|(id,)| RequestId::parse_v1(&id).map_err(Into::into))
        .collect()
}

pub(super) async fn has_event_id(tx: &mut Transaction, id: &RequestId) -> Result<bool, PortError> {
    let found = rows!(
        tx,
        (i64,),
        fetch_optional,
        "SELECT 1 FROM revocation_events WHERE event_id=$1 LIMIT 1",
        "SELECT 1::BIGINT FROM v1_control.revocation_events WHERE event_id=$1 LIMIT 1";
        id.as_str()
    )?;
    Ok(found.is_some())
}

pub(super) async fn enqueue(
    tx: &mut Transaction,
    selector: RevocationSelector,
    reason: RevocationReason,
    version: i64,
    now: i64,
) -> Result<RequestId, PortError> {
    let id = RequestId::from_bytes(random()?);
    enqueue_at(tx, id, selector, reason, version, now).await
}

pub(super) async fn enqueue_at(
    tx: &mut Transaction,
    id: RequestId,
    selector: RevocationSelector,
    reason: RevocationReason,
    version: i64,
    now: i64,
) -> Result<RequestId, PortError> {
    if version < 1 {
        return Err(invalid(ValidationReason::InvalidState));
    }
    let authority_version =
        AuthorityVersion::try_from(version).map_err(|_| invalid(ValidationReason::InvalidState))?;
    let selector_json = serde_json::to_string(&SelectorEnvelope {
        version: 1,
        selector: selector.clone(),
    })
    .map_err(|_| invalid(ValidationReason::InvalidState))?;
    let reason_str = match reason {
        RevocationReason::Logout => "logout",
        RevocationReason::Expired => "expired",
        RevocationReason::PermissionChanged => "permission_changed",
        RevocationReason::SpaceClosed => "space_closed",
        RevocationReason::CredentialRemoved => "credential_removed",
    };
    let event_id = id.to_string();
    let record = TargetRecord::from(RevocationEventsRow {
        event_id: event_id.clone(),
        selector: selector_json,
        reason: reason_str.into(),
        authority_version: version,
        committed_at: now,
        delivered_at: None,
        attempts: 0,
    });
    record.validate()?;
    record.insert(tx).await?;
    if let Transaction::Postgres(pg_tx) = tx {
        let payload = serde_json::to_string(&PgRevocationNotify {
            version: 1,
            event_id,
            selector,
            authority_version,
            reason,
        })
        .map_err(|_| invalid(ValidationReason::InvalidState))?;
        sqlx::query("SELECT pg_notify($1, $2)")
            .bind(REVOCATION_PG_CHANNEL)
            .bind(&payload)
            .execute(&mut **pg_tx)
            .await
            .map_err(database_not_committed)?;
    }
    Ok(id)
}

fn parse_revocation_event_row(
    event: &RevocationEventsRow,
) -> Result<
    (
        RequestId,
        RevocationSelector,
        AuthorityVersion,
        RevocationReason,
    ),
    PortError,
> {
    let request = RequestId::parse_v1(&event.event_id)?;
    let envelope: SelectorEnvelope = serde_json::from_str(&event.selector)
        .map_err(|_| invalid(ValidationReason::InvalidState))?;
    if envelope.version != 1 || !envelope.selector.is_v1() {
        return Err(invalid(ValidationReason::InvalidState));
    }
    let canonical =
        serde_json::to_string(&envelope).map_err(|_| invalid(ValidationReason::InvalidState))?;
    if event.selector != canonical {
        return Err(invalid(ValidationReason::InvalidState));
    }
    let reason: RevocationReason =
        serde_json::from_value(serde_json::Value::String(event.reason.clone()))
            .map_err(|_| invalid(ValidationReason::InvalidState))?;
    if event.authority_version < 1 {
        return Err(invalid(ValidationReason::InvalidState));
    }
    let authority_version = AuthorityVersion::try_from(event.authority_version)
        .map_err(|_| invalid(ValidationReason::InvalidState))?;
    if event.attempts < 0
        || event
            .delivered_at
            .is_some_and(|delivered| delivered < event.committed_at)
    {
        return Err(invalid(ValidationReason::InvalidState));
    }
    Ok((request, envelope.selector, authority_version, reason))
}

pub(crate) fn validate_revocation_event_row(event: &RevocationEventsRow) -> Result<(), PortError> {
    parse_revocation_event_row(event).map(|_| ())
}

fn decode_event(
    event: RevocationEventsRow,
) -> Result<
    (
        String,
        RequestId,
        RevocationSelector,
        AuthorityVersion,
        RevocationReason,
    ),
    PortError,
> {
    let (request, selector, authority_version, reason) = parse_revocation_event_row(&event)?;
    Ok((event.event_id, request, selector, authority_version, reason))
}

use std::{sync::Arc, time::Duration};

const DETACHED_DELIVERY_BUDGET: Duration = Duration::from_secs(30);
/// Bounded below `MAX_QUEUED_WRITERS` (64) so concurrent detached revocation
/// deliveries and `delivered_at` mark writes can never starve Control writes.
pub(super) const MAX_CONCURRENT_REVOCATION_DELIVERIES: usize = 32;
/// Bounds detached post-commit tasks parked waiting for an active delivery slot
/// under revoker stalls; overflow fails fast as `CommitEffect::Unknown` so
/// retries or startup drain settle the committed outbox row later.
pub(super) const MAX_QUEUED_REVOCATION_WAITERS: usize = 64;

impl ControlService {
    /// Commit the Control SQL transaction first, then deliver all newly enqueued
    /// revocation events post-commit without holding any SQL locks across
    /// cancellation or subscriber settlement.
    ///
    /// Both the SQL commit and the subsequent local revocation delivery run in a
    /// detached task once started so cancelling or dropping the caller future on
    /// the `COMMIT` boundary cannot orphan durable SQLite revocations undelivered.
    /// Concurrency is bounded by `outbox_delivery`, gives commit and post-commit
    /// delivery independent bounded budgets (never abandoning an in-flight local
    /// SQLite `COMMIT` before completion unless shutting down, and reconciling
    /// committed rows if a PostgreSQL commit times out), and honours service
    /// shutdown cancellation.
    pub(super) async fn commit_revocations(
        &self,
        mut tx: crate::store::WriteTransaction,
        budget: &OperationBudget,
        events: &[RequestId],
    ) -> Result<(), PortError> {
        if events.is_empty() {
            return budget.commit_tx(tx).await;
        }
        let mut to_revoke = Vec::with_capacity(events.len());
        for id in events {
            let event = match budget
                .run(
                    async {
                        rows!(tx.inner_mut(), RevocationEventsRow, fetch_one,
                            "SELECT * FROM revocation_events WHERE event_id=$1",
                            "SELECT * FROM v1_control.revocation_events WHERE event_id=$1";
                            id.as_str())
                    },
                    CommitEffect::NotCommitted,
                )
                .await
            {
                Ok(event) => event,
                Err(err) => {
                    budget.rollback_tx(tx).await;
                    return Err(err);
                }
            };
            if event.delivered_at.is_none() {
                match decode_event(event) {
                    Ok(decoded) => to_revoke.push(decoded),
                    Err(err) => {
                        budget.rollback_tx(tx).await;
                        return Err(err);
                    }
                }
            }
        }
        if to_revoke.is_empty() {
            return budget.commit_tx(tx).await;
        }
        if let Err(err) = budget.check(CommitEffect::NotCommitted) {
            budget.rollback_tx(tx).await;
            return Err(err);
        }
        let waiter = match Arc::clone(&self.outbox_waiters).try_acquire_owned() {
            Ok(waiter) => waiter,
            Err(_) => {
                budget.rollback_tx(tx).await;
                return Err(unavailable(
                    "control revocation delivery queue full",
                    CommitEffect::NotCommitted,
                ));
            }
        };
        let is_sqlite = matches!(tx.inner_mut(), Transaction::Sqlite(_));
        let store = self.store.clone();
        let revoker = Arc::clone(&self.revoker);
        let clock = Arc::clone(&self.clock);
        let outbox_delivery = Arc::clone(&self.outbox_delivery);
        let shutdown = self.shutdown.clone();
        let handle = tokio::spawn(async move {
            let mut commit_timed_out = false;
            if is_sqlite {
                // On SQLite, `sqlx`'s worker thread cannot cancel a queued COMMIT
                // once dispatched; spawn the commit so any attached `schedule_pin`
                // and OS `file_fence` stay held until DB completion even if
                // service shutdown interrupts our wait.
                let commit_handle = tx.spawn_commit();
                tokio::select! {
                    biased;
                    () = shutdown.cancelled() => {
                        return Err(unavailable(
                            "control revocation commit interrupted by shutdown",
                            CommitEffect::Unknown,
                        ));
                    }
                    res = commit_handle => {
                        res.map_err(|_| unavailable(
                            "control revocation commit worker failed",
                            CommitEffect::Unknown,
                        ))??;
                    }
                }
            } else {
                let pin_deadline = tx.pin_deadline();
                let pg_commit_budget = match pin_deadline {
                    Some(dl) => {
                        let rem = dl.saturating_duration_since(std::time::Instant::now());
                        if rem <= Duration::from_millis(150) {
                            let rollback_handle = tx.spawn_rollback();
                            let _ =
                                tokio::time::timeout(Duration::from_millis(500), rollback_handle)
                                    .await;
                            return Err(unavailable(
                                "canonical schedule pin expired before control commit",
                                CommitEffect::NotCommitted,
                            ));
                        }
                        // Strictly longer than `WriteResources::commit`'s PG
                        // `statement_timeout` (at most `min(rem - 125ms, 29s)`),
                        // so server-side timeout aborts cleanly before client wait.
                        rem.min(DETACHED_DELIVERY_BUDGET)
                    }
                    None => DETACHED_DELIVERY_BUDGET,
                };
                // Detach DB commit onto its own task so timing out or shutting
                // down never drops `WriteResources` (and its held canonical
                // `schedule_pin` `FOR SHARE` lock) while PG `COMMIT` is in flight.
                let commit_handle = tx.spawn_commit();
                let commit_outcome = tokio::select! {
                    biased;
                    () = shutdown.cancelled() => {
                        return Err(unavailable(
                            "control revocation commit interrupted by shutdown",
                            CommitEffect::Unknown,
                        ));
                    }
                    res = tokio::time::timeout(pg_commit_budget, commit_handle) => res,
                };
                match commit_outcome {
                    Ok(Ok(Ok(()))) => {}
                    Ok(Ok(Err(err))) => return Err(err),
                    Ok(Err(_)) => {
                        return Err(unavailable(
                            "control revocation commit worker failed",
                            CommitEffect::Unknown,
                        ));
                    }
                    Err(_) => {
                        commit_timed_out = true;
                    }
                }
            }

            // Grant post-commit delivery (and optional timeout reconciliation) its
            // own bounded budget independent of how long `tx.commit()` took.
            let delivery_deadline = tokio::time::Instant::now() + DETACHED_DELIVERY_BUDGET;
            let remaining =
                || delivery_deadline.saturating_duration_since(tokio::time::Instant::now());

            let pending_to_revoke = if commit_timed_out {
                // On an uncertain PG commit timeout, reconcile which events
                // actually landed in `revocation_events` before touching `revoker`
                // so rolled-back commits never advance high-water versions while
                // committed events still get delivered.
                let probe_request = to_revoke
                    .first()
                    .map(|(_, req, ..)| req.clone())
                    .unwrap_or_else(|| RequestId::from_bytes([0u8; 16]));
                let probe_budget = OperationBudget::new(CallBudget {
                    request: probe_request,
                    cancellation: shutdown.clone(),
                    remaining: remaining(),
                });
                let mut confirmed = Vec::new();
                if let Ok(mut rtx) = store.read(probe_budget.clone()).await {
                    for item in to_revoke {
                        let found: Result<Option<(String,)>, PortError> = probe_budget
                            .run(
                                async {
                                    rows!(
                                        rtx.inner_mut(),
                                        (String,),
                                        fetch_optional,
                                        "SELECT event_id FROM revocation_events WHERE event_id=$1 AND delivered_at IS NULL",
                                        "SELECT event_id FROM v1_control.revocation_events WHERE event_id=$1 AND delivered_at IS NULL";
                                        item.0.as_str()
                                    )
                                },
                                CommitEffect::Unknown,
                            )
                            .await;
                        if matches!(found, Ok(Some(_))) {
                            confirmed.push(item);
                        }
                    }
                    let _ = probe_budget.run(rtx.finish(), CommitEffect::Unknown).await;
                }
                confirmed
            } else {
                to_revoke
            };

            if pending_to_revoke.is_empty() {
                drop(waiter);
                if commit_timed_out {
                    return Err(unavailable(
                        "control revocation commit timed out",
                        CommitEffect::Unknown,
                    ));
                }
                return Ok(());
            }

            let gate_request = pending_to_revoke
                .first()
                .map(|(_, req, ..)| req.clone())
                .unwrap_or_else(|| RequestId::from_bytes([0u8; 16]));
            let gate_budget = OperationBudget::new(CallBudget {
                request: gate_request,
                cancellation: shutdown.clone(),
                remaining: remaining(),
            });
            let _permit = gate_budget
                .run(
                    async {
                        outbox_delivery.acquire_owned().await.map_err(|_| {
                            unavailable(
                                "control revocation delivery gate closed",
                                CommitEffect::Unknown,
                            )
                        })
                    },
                    CommitEffect::Unknown,
                )
                .await?;
            drop(waiter);

            let mut delivered_ids = Vec::with_capacity(pending_to_revoke.len());
            let mut first_error: Option<PortError> = None;
            for (event_id, request, selector, authority_version, reason) in pending_to_revoke {
                let delivery_budget = OperationBudget::new(CallBudget {
                    request: request.clone(),
                    cancellation: shutdown.clone(),
                    remaining: remaining(),
                });
                let step = delivery_budget
                    .run(
                        revoker.revoke(
                            MaintenanceContext {
                                authority: ServiceAuthority::admit(ServicePurpose::Revocation),
                                budget: delivery_budget.context(request),
                            },
                            selector,
                            authority_version,
                            reason,
                        ),
                        CommitEffect::Unknown,
                    )
                    .await;
                match step {
                    Ok(()) => delivered_ids.push(event_id),
                    Err(error) => {
                        if first_error.is_none() {
                            first_error = Some(unknown_after_revocation(
                                error,
                                "control revocation delivery",
                            ));
                        }
                    }
                }
            }
            if !delivered_ids.is_empty() {
                let mark_request = RequestId::parse_v1(&delivered_ids[0])
                    .unwrap_or_else(|_| RequestId::from_bytes([0u8; 16]));
                let mark_budget = OperationBudget::new(CallBudget {
                    request: mark_request,
                    cancellation: shutdown,
                    remaining: remaining(),
                });
                let mark: Result<(), PortError> = async {
                    let mut mark_tx = store.write(mark_budget.clone()).await?;
                    let now = clock.now_ms()?;
                    mark_budget
                        .run(
                            async {
                                settle_archive_effects(mark_tx.inner_mut()).await?;
                                for event_id in &delivered_ids {
                                    execute!(
                                        mark_tx.inner_mut(),
                                        "UPDATE revocation_events SET attempts=attempts+1, delivered_at=MAX(committed_at,$1) WHERE event_id=$2 AND delivered_at IS NULL",
                                        "UPDATE v1_control.revocation_events SET attempts=attempts+1, delivered_at=GREATEST(committed_at,$1) WHERE event_id=$2 AND delivered_at IS NULL";
                                        now,
                                        event_id
                                    )?;
                                }
                                Ok(())
                            },
                            CommitEffect::Unknown,
                        )
                        .await?;
                    mark_budget.commit_tx(mark_tx).await
                }
                .await;
                if let Err(error) = mark
                    && first_error.is_none()
                {
                    first_error = Some(unknown_after_revocation(
                        error,
                        "control revocation mark delivered",
                    ));
                }
            }
            if commit_timed_out {
                return Err(unavailable(
                    "control revocation commit timed out",
                    CommitEffect::Unknown,
                ));
            }
            if let Some(error) = first_error {
                return Err(error);
            }
            Ok(())
        });
        budget
            .await_spawned(handle, "control revocation commit")
            .await
    }

    pub(super) async fn flush_pending_events(
        &self,
        budget: &OperationBudget,
        events: &[RequestId],
        already_delivered: &[RequestId],
    ) -> Result<(), PortError> {
        for event in events {
            if !already_delivered.contains(event) {
                let _ = self.flush_event(budget, event).await?;
            }
        }
        Ok(())
    }

    /// Flushes a single committed revocation event if it has not yet been
    /// delivered. Returns `Ok(true)` only when this call actually delivered
    /// the event locally, or `Ok(false)` when it was already delivered (or
    /// pruned after prior delivery by telemetry retention cleanup).
    pub(super) async fn flush_event(
        &self,
        budget: &OperationBudget,
        id: &RequestId,
    ) -> Result<bool, PortError> {
        let mut read_tx = self
            .store
            .read(budget.clone())
            .await
            .map_err(|_: PortError| {
                unavailable(
                    "control committed revocation pending",
                    CommitEffect::Unknown,
                )
            })?;
        let event = budget
            .run(
                async {
                    rows!(read_tx.inner_mut(), RevocationEventsRow, fetch_optional,
                        "SELECT * FROM revocation_events WHERE event_id=$1",
                        "SELECT * FROM v1_control.revocation_events WHERE event_id=$1";
                        id.as_str())
                },
                CommitEffect::Unknown,
            )
            .await
            .map_err(|_: PortError| {
                unavailable(
                    "control committed revocation pending",
                    CommitEffect::Unknown,
                )
            })?;
        let _ = budget.run(read_tx.finish(), CommitEffect::Unknown).await;
        let Some(event) = event else {
            return Ok(false);
        };
        if event.delivered_at.is_some() {
            return Ok(false);
        }
        let permit = budget
            .run(
                async {
                    Arc::clone(&self.outbox_delivery)
                        .acquire_owned()
                        .await
                        .map_err(|_| {
                            unavailable(
                                "control revocation delivery gate closed",
                                CommitEffect::Unknown,
                            )
                        })
                },
                CommitEffect::Unknown,
            )
            .await
            .map_err(|_: PortError| {
                unavailable(
                    "control committed revocation pending",
                    CommitEffect::Unknown,
                )
            })?;
        let store = self.store.clone();
        let revoker = Arc::clone(&self.revoker);
        let clock = Arc::clone(&self.clock);
        let shutdown = self.shutdown.clone();
        let event_id = id.clone();
        let handle = tokio::spawn(async move {
            let _permit = permit;
            let detached = OperationBudget::new(CallBudget {
                request: event_id.clone(),
                cancellation: shutdown,
                remaining: DETACHED_DELIVERY_BUDGET,
            });
            deliver_revocation_parts(&store, &revoker, &clock, &detached, event).await
        });
        budget
            .await_spawned(handle, "control revocation flush")
            .await
            .map_err(|_: PortError| {
                unavailable(
                    "control committed revocation pending",
                    CommitEffect::Unknown,
                )
            })
    }

    /// Drives local revocation subscribers under the `outbox_delivery`
    /// concurrency gate without mutating `revocation_events` (used when
    /// replaying or resuming a pending archive whose outbox row already had
    /// `delivered_at` stamped or was pruned after prior delivery).
    pub(super) async fn redrive_local_revocation(
        &self,
        budget: &OperationBudget,
        request: RequestId,
        selector: RevocationSelector,
        authority_version: u64,
        reason: RevocationReason,
    ) -> Result<(), PortError> {
        let _permit = budget
            .run(
                async {
                    Arc::clone(&self.outbox_delivery)
                        .acquire_owned()
                        .await
                        .map_err(|_| {
                            unavailable(
                                "control revocation delivery gate closed",
                                CommitEffect::Unknown,
                            )
                        })
                },
                CommitEffect::Unknown,
            )
            .await
            .map_err(|_: PortError| {
                unavailable(
                    "control committed revocation pending",
                    CommitEffect::Unknown,
                )
            })?;
        budget
            .run(
                self.revoker.revoke(
                    MaintenanceContext {
                        authority: ServiceAuthority::admit(ServicePurpose::Revocation),
                        budget: budget.context(request),
                    },
                    selector,
                    authority_version,
                    reason,
                ),
                CommitEffect::Unknown,
            )
            .await
            .map_err(|_| unavailable("control revocation delivery", CommitEffect::Unknown))
    }

    pub async fn drain_revocations(
        &self,
        ctx: MaintenanceContext,
        limit: u16,
    ) -> Result<RevocationDrain, PortError> {
        ctx.authority.require(ServicePurpose::Revocation)?;
        if !(1..=200).contains(&limit) {
            return Err(invalid(ValidationReason::InvalidLimit));
        }
        let budget = OperationBudget::new(ctx.budget);
        let rows = budget
            .run(
                async {
                    read_rows!(&self.store.backend, RevocationEventsRow, fetch_all,
                        "SELECT event_id,selector,reason,authority_version,committed_at,delivered_at,attempts FROM revocation_events WHERE delivered_at IS NULL ORDER BY committed_at,event_id LIMIT $1",
                        "SELECT event_id,selector,reason,authority_version,committed_at,delivered_at,attempts FROM v1_control.revocation_events WHERE delivered_at IS NULL ORDER BY committed_at,event_id LIMIT $1";
                        i64::from(limit) + 1)
                },
                CommitEffect::NotCommitted,
            )
            .await?;
        let has_more = rows.len() > usize::from(limit);
        let mut delivered = 0;
        for event in rows.into_iter().take(usize::from(limit)) {
            self.deliver_revocation(&budget, event)
                .await
                .map_err(|err| {
                    if delivered > 0 {
                        unknown_after_revocation(err, "control revocation drain")
                    } else {
                        err
                    }
                })?;
            delivered += 1;
        }
        Ok(RevocationDrain {
            delivered,
            has_more,
        })
    }

    async fn deliver_revocation(
        &self,
        budget: &OperationBudget,
        event: RevocationEventsRow,
    ) -> Result<(), PortError> {
        let _ = deliver_revocation_parts(&self.store, &self.revoker, &self.clock, budget, event)
            .await?;
        Ok(())
    }
}

// A PostgreSQL archive COMMIT can still be in flight after a registry
// lease is cancelled. Wait for the database effect before marking delivery.
async fn settle_archive_effects(tx: &mut Transaction) -> Result<(), PortError> {
    if let Transaction::Postgres(conn) = tx {
        sqlx::query("SELECT pg_advisory_xact_lock($1)")
            .bind(ARCHIVE_REVOCATION_FENCE)
            .execute(&mut **conn)
            .await
            .map_err(|_| unavailable("archive revocation settlement", CommitEffect::Unknown))?;
    }
    Ok(())
}

async fn deliver_revocation_parts(
    store: &crate::store::ControlStore,
    revoker: &Arc<dyn SessionRevocationPort>,
    clock: &Arc<dyn super::ControlClock>,
    budget: &OperationBudget,
    event: RevocationEventsRow,
) -> Result<bool, PortError> {
    let (event_id, request, selector, authority_version, reason) = decode_event(event)?;
    let mut tx = store.write(budget.clone()).await?;
    let changed = budget
        .run(
            async {
                execute!(tx.inner_mut(),
                    "UPDATE revocation_events SET attempts=attempts+1 WHERE event_id=$1 AND delivered_at IS NULL",
                    "UPDATE v1_control.revocation_events SET attempts=attempts+1 WHERE event_id=$1 AND delivered_at IS NULL";
                    &event_id)
            },
            CommitEffect::NotCommitted,
        )
        .await?;
    budget.commit_tx(tx).await?;
    if changed == 0 {
        return Ok(false);
    }
    budget
        .run(
            revoker.revoke(
                MaintenanceContext {
                    authority: ServiceAuthority::admit(ServicePurpose::Revocation),
                    budget: budget.context(request),
                },
                selector,
                authority_version,
                reason,
            ),
            CommitEffect::Unknown,
        )
        .await
        .map_err(|_| unavailable("control revocation delivery", CommitEffect::Unknown))?;
    async {
        let mut tx = store.write(budget.clone()).await?;
        let now = clock.now_ms()?;
        budget
            .run(
                async {
                    settle_archive_effects(tx.inner_mut()).await?;
                    execute!(tx.inner_mut(),
                        "UPDATE revocation_events SET delivered_at=MAX(committed_at,$1) WHERE event_id=$2 AND delivered_at IS NULL",
                        "UPDATE v1_control.revocation_events SET delivered_at=GREATEST(committed_at,$1) WHERE event_id=$2 AND delivered_at IS NULL";
                        now,
                        &event_id)
                },
                CommitEffect::Unknown,
            )
            .await?;
        budget.commit_tx(tx).await
    }
    .await
    .map_err(|err| unknown_after_revocation(err, "control revocation mark delivered"))?;
    Ok(true)
}

fn unknown_after_revocation(error: PortError, label: &'static str) -> PortError {
    let make = || {
        notarium_core::error::OperationalFailure::new(
            notarium_core::ids::ContentDigest::from_bytes(
                *blake3::hash(label.as_bytes()).as_bytes(),
            ),
            CommitEffect::Unknown,
            notarium_core::error::RetryAdvice::Never,
            false,
        )
        .expect("non-retryable failure")
    };
    match error {
        PortError::Cancelled(f) if f.effect() == CommitEffect::Unknown => PortError::Cancelled(f),
        PortError::DeadlineExceeded(f) if f.effect() == CommitEffect::Unknown => {
            PortError::DeadlineExceeded(f)
        }
        PortError::Unavailable(f) if f.effect() == CommitEffect::Unknown => {
            PortError::Unavailable(f)
        }
        PortError::Internal(f) if f.effect() == CommitEffect::Unknown => PortError::Internal(f),
        PortError::Cancelled(_) => PortError::Cancelled(make()),
        PortError::DeadlineExceeded(_) => PortError::DeadlineExceeded(make()),
        PortError::Unavailable(_) => PortError::Unavailable(make()),
        PortError::Internal(_) => PortError::Internal(make()),
        PortError::Domain(_) => unavailable(label, CommitEffect::Unknown),
    }
}
