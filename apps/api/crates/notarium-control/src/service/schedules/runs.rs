use super::*;

enum ClaimedApproval {
    SpaceUnavailable(Option<Box<dyn ScheduleAbilityLease>>),
    RoleChanged(
        Option<Box<dyn ScheduleAbilityLease>>,
        BTreeSet<AbilityIdentity>,
    ),
    Ready(Box<dyn ScheduleAbilityLease>, BTreeSet<AbilityIdentity>),
}

impl ControlService {
    async fn precheck_schedule_claim(
        &self,
        ctx: &MaintenanceContext,
        budget: &OperationBudget,
        observed: &AgentSchedulesRow,
    ) -> Result<Option<(Option<SpaceId>, ClaimedApproval)>, PortError> {
        let info = schedule_info(observed)?;
        let scope = ScheduleScope::from(&info.definition);
        let probe_run = AgentRunId::from_bytes([0; 16]);
        let mut rtx = self.store.read(budget.clone()).await?;
        let source = budget
            .run(
                async {
                    if matches!(
                        Self::instance_space_state(rtx.inner_mut(), false).await?,
                        InstanceSpaceState::Pending
                    ) {
                        return Err(invalid(ValidationReason::NotReady));
                    }
                    let owner = user_read(rtx.inner_mut(), &observed.owner_id).await?;
                    let resolved = self
                        .schedule_source(
                            rtx.inner_mut(),
                            &owner,
                            scope.space,
                            AuthenticatedCredential::ScheduledRun {
                                schedule: info.id.clone(),
                                run: probe_run.clone(),
                                lease: LeaseEpoch::new(1)?,
                            },
                            grant("scheduled-run-probe", info.id.as_str()),
                            false,
                        )
                        .await?;
                    match resolved {
                        Some((auth, user_row)) => {
                            let mutes =
                                list_ability_mutes_db(rtx.inner_mut(), auth.principal()).await?;
                            Ok(Some((auth, user_row, mutes)))
                        }
                        None => Ok(None),
                    }
                },
                CommitEffect::NotCommitted,
            )
            .await;
        budget.run(rtx.finish(), CommitEffect::NotCommitted).await?;
        let Some((auth, _, mutes)) = source? else {
            return Ok(None);
        };
        let prechecked_instance = auth.instance_space().cloned();
        let keeper = scope.keeper(
            &auth,
            probe_run,
            note_refs(&info.definition.approved_role, &info.approved_skills),
            system_names(&info.definition.approved_role, &info.approved_skills),
        )?;
        let current = AccountContext::new(keeper, budget.context(ctx.budget.request.clone()));
        budget
            .run(
                async {
                    match self
                        .pin_schedule_approval(
                            current,
                            scope,
                            &info.definition.approved_role,
                            &info.approved_skills,
                            mutes.clone(),
                        )
                        .await?
                    {
                        PinnedScheduleApproval::ProjectUnavailable(pin) => Ok(Some((
                            prechecked_instance,
                            ClaimedApproval::SpaceUnavailable(pin),
                        ))),
                        PinnedScheduleApproval::RoleChanged(pin) => Ok(Some((
                            prechecked_instance,
                            ClaimedApproval::RoleChanged(pin, mutes),
                        ))),
                        PinnedScheduleApproval::Ready(pin) => Ok(Some((
                            prechecked_instance,
                            ClaimedApproval::Ready(pin, mutes),
                        ))),
                    }
                },
                CommitEffect::NotCommitted,
            )
            .await
    }

    pub async fn claim_schedule(
        &self,
        ctx: MaintenanceContext,
        request: ClaimSchedule,
    ) -> Result<ScheduleClaim, PortError> {
        Box::pin(async move {
            ctx.authority.require(ServicePurpose::Scheduler)?;
            let slot = ms(request.slot)?;
            let observed_at = self.clock.now_ms()?;
            let fingerprint = blake3::hash(json(&(1, &request))?.as_bytes()).as_bytes().to_vec();
            let budget = OperationBudget::new(ctx.budget.clone());
            let observed = self.observe_schedule(&budget, &request.schedule).await?;
            let prechecked = if slot <= observed_at
                && observed.deleted_at.is_none()
                && observed.paused_reason.is_none()
                && observed.next_slot_utc_ms == Some(slot)
            {
                self.precheck_schedule_claim(&ctx, &budget, &observed).await
            } else {
                Ok(None)
            };

            let (prechecked_claim, mut schedule_pin) = match prechecked {
                Ok(Some((prechecked_instance, ClaimedApproval::Ready(pin, mutes)))) => {
                    let snapshot = (pin.abilities().to_vec(), pin.history().clone(), mutes);
                    (Ok(Some((prechecked_instance, Ok(snapshot)))), Some(pin))
                }
                Ok(Some((prechecked_instance, ClaimedApproval::SpaceUnavailable(pin)))) => (
                    Ok(Some((
                        prechecked_instance,
                        Err((SchedulePauseReason::SpaceUnavailable, None)),
                    ))),
                    pin,
                ),
                Ok(Some((prechecked_instance, ClaimedApproval::RoleChanged(pin, mutes)))) => (
                    Ok(Some((
                        prechecked_instance,
                        Err((SchedulePauseReason::RoleChanged, Some(mutes))),
                    ))),
                    pin,
                ),
                Ok(None) => (Ok(None), None),
                Err(error) => (Err(error), None),
            };
            let write_budget = budget
                .clamped_to_pin(schedule_pin.as_deref().and_then(|pin| pin.pin_deadline()));
            let mut tx = match self.store.write(write_budget.clone()).await {
                Ok(tx) => tx,
                Err(error) => {
                    if let Some(mut pin) = schedule_pin.take() {
                        let _ = pin.close().await;
                    }
                    return Err(error);
                }
            };
            if let Some(pin) = schedule_pin.take() {
                tx.hold_schedule_pin(pin);
            }
            let claim_res = write_budget.run(async {
                let owner = user(tx.inner_mut(), &observed.owner_id).await?;
                let run = AgentRunId::from_bytes(crate::auth::token::random()?);
                let lease = LeaseEpoch::new(1)?;
                let space = SpaceId::parse(&observed.space_id)?;
                let credential = AuthenticatedCredential::ScheduledRun {
                    schedule: request.schedule.clone(),
                    run: run.clone(),
                    lease,
                };
                // Preserve owner -> Space -> schedule lock order. Admission and
                // clock checks apply only to issuance. A retained receipt is
                // inspectable even during provisioning or a backward clock step.
                let source = self.schedule_source(
                    tx.inner_mut(), &owner, &space, credential,
                    grant("scheduled-run", run.as_str()), true,
                ).await;
                let row = schedule(tx.inner_mut(), &request.schedule, true).await?;
                if let Some(previous) = slot_receipt(tx.inner_mut(), &request.schedule, slot).await? {
                    if previous.claim_request_hash == fingerprint {
                        return Ok((ScheduleClaim::AlreadyClaimed(receipt(&previous)?), Vec::new(), Vec::new(), None));
                    }
                    return Err(DomainError::IdempotencyKeyReused.into());
                }
                let locked_now = self.clock.now_ms()?;
                if slot > observed_at || slot > locked_now {
                    return Err(invalid(ValidationReason::InvalidTimestamp));
                }
                let source = source?;
                if row.deleted_at.is_some() {
                    return Err(DomainError::ResourceNotFound.into());
                }
                let mut info = schedule_info(&row)?;
                if let Some(reason) = info.paused_reason {
                    let pending = super::super::outbox::pending(
                        tx.inner_mut(),
                        RevocationSelector::Schedule(request.schedule.clone()),
                    )
                    .await?;
                    return Ok((ScheduleClaim::Paused(reason), pending, Vec::new(), None));
                }
                if request.current_role != info.definition.approved_role {
                    return Err(invalid(ValidationReason::ScopeMismatch));
                }
                expect(&row, request.expected)?;
                if row.next_slot_utc_ms != Some(slot) {
                    return Err(invalid(ValidationReason::ScopeMismatch));
                }

                let calendar = Calendar::parse(&info.definition.cron, &info.definition.timezone)?;
                // Control authoritatively computes the next due slot under the writer lock
                // from its own clock, eliminating cross-clock retries on the scheduler.
                let trusted_instant = Timestamp::from_unix_parts(locked_now.div_euclid(1000), 0)?;
                let next_slot = calendar.next_ms_after_slot(request.slot, trusted_instant)?;
                if next_slot.is_some_and(|next| next <= slot) {
                    return Err(invalid(ValidationReason::InvalidTimestamp));
                }
                let next_slot_ts = next_slot
                    .map(|value| {
                        let secs = value.div_euclid(1000);
                        let nanos = u32::try_from(value.rem_euclid(1000))
                            .map_err(|_| invalid(ValidationReason::InvalidTimestamp))?
                            .saturating_mul(1_000_000);
                        Timestamp::from_unix_parts(secs, nanos).map_err(PortError::from)
                    })
                    .transpose()?;
                validate(&info.definition, next_slot_ts, RunLimits::HARD_CEILING)?;

                let scope = ScheduleScope::from(&info.definition);
                let log_id = schedule_log_id(
                    &request.schedule,
                    &row.owner_id,
                    &space,
                    scope.project.map(|p| &p.folder_id),
                );
                let (reason, admitted) = if !info.definition.limits.fits(self.config.schedule_limits) {
                    (Some(SchedulePauseReason::BudgetExceeded), None)
                } else if let Some((auth, admission)) = source {
                    if observed.config_revision != row.config_revision {
                        return Err(DomainError::ControlRevisionConflict { current: info.revision }.into());
                    }
                    match prechecked_claim.as_ref().map_err(|error| error.clone())? {
                        None => return Err(DomainError::ControlRevisionConflict { current: info.revision }.into()),
                        Some((prechecked_instance, _))
                            if prechecked_instance.as_ref() != auth.instance_space() =>
                        {
                            return Err(DomainError::ControlRevisionConflict {
                                current: info.revision,
                            }
                            .into());
                        }
                        Some((_, Err((reason, prechecked_mutes)))) => {
                            if let Some(expected_mutes) = prechecked_mutes {
                                let current_mutes =
                                    list_ability_mutes_db(tx.inner_mut(), auth.principal()).await?;
                                if current_mutes != *expected_mutes {
                                    // Mute state drifted (e.g., an ability was unmuted)
                                    // after precheck; force a fresh claim retry instead
                                    // of persisting a stale `RoleChanged` pause.
                                    return Err(DomainError::ControlRevisionConflict {
                                        current: info.revision,
                                    }
                                    .into());
                                }
                            }
                            (Some(*reason), None)
                        }
                        Some((_, Ok((abilities, history, prechecked_mutes)))) => {
                            let keeper = scope.keeper(
                                &auth, run.clone(),
                                note_refs(&info.definition.approved_role, &info.approved_skills),
                                system_names(&info.definition.approved_role, &info.approved_skills),
                            )?.with_verified_keeper_log(log_id.clone())?
                            .with_schedule_version(row.config_revision as u64);
                            let current = AccountContext::new(keeper.clone(), budget.context(ctx.budget.request.clone()));
                            match self.verify_schedule_approval_db(tx.inner_mut(), &current, scope, abilities, Some(prechecked_mutes)).await? {
                                ApprovalDbCheck::Valid => (None, Some((keeper, admission, history.clone()))),
                                ApprovalDbCheck::Muted => (Some(SchedulePauseReason::RoleChanged), None),
                                ApprovalDbCheck::MutesDrifted => {
                                    return Err(DomainError::ControlRevisionConflict { current: info.revision }.into());
                                }
                            }
                        }
                    }
                } else {
                    let reason = match super::super::spaces::admission(tx.inner_mut(), &space, false).await {
                        Ok(admission) if admission.state == "active" => {
                            SchedulePauseReason::OwnerRevoked
                        }
                        Ok(_) | Err(PortError::Domain(DomainError::ResourceNotFound)) => {
                            SchedulePauseReason::SpaceUnavailable
                        }
                        Err(error) => return Err(error),
                    };
                    (Some(reason), None)
                };
                let now = locked_now;
                let claimed_at = std::time::Instant::now();
                if let Some(reason) = reason {
                    let label: String = parse(&json(&reason)?)?;
                    let revision = next(row.revision)?;
                    let config_revision = next(row.config_revision)?;
                    let updated_at = row.updated_at.max(now);
                    execute!(tx.inner_mut(),
                        "UPDATE agent_schedules SET paused_reason=$1,revision=$2,config_revision=$3,updated_at=$4 WHERE schedule_id=$5",
                        "UPDATE v1_control.agent_schedules SET paused_reason=$1,revision=$2,config_revision=$3,updated_at=$4 WHERE schedule_id=$5";
                        label,revision,config_revision,updated_at,request.schedule.as_str()
                    )?;
                    let event = super::super::outbox::enqueue(
                        tx.inner_mut(), RevocationSelector::Schedule(request.schedule.clone()),
                        RevocationReason::PermissionChanged, config_revision, now,
                    ).await?;
                    return Ok((ScheduleClaim::Paused(reason), vec![event.clone()], vec![event], None));
                }
                let (keeper, admission, history) = admitted.ok_or_else(|| invalid(ValidationReason::InvalidState))?;
                let expires_at = now.checked_add(info.definition.limits.timeout_ms as i64)
                    .ok_or_else(|| invalid(ValidationReason::InvalidTimestamp))?;
                let record = TargetRecord::from(AgentScheduleRunsRow {
                    run_id: run.to_string(),
                    schedule_id: request.schedule.to_string(),
                    slot_utc_ms: slot,
                    lease_epoch: 1,
                    claim_request_hash: fingerprint,
                    claimed_schedule_revision: row.revision,
                    reserved_next_slot: next_slot,
                    approved_skills: row.approved_skills.clone(),
                    keeper_log_id: Some(log_id.to_string()),
                    keeper_project_folder_id: scope.project.map(|project| project.folder_id.to_string()),
                    status: "claimed".into(),
                    started_at: now,
                    finished_at: None,
                    safe_result: None,
                    owner_auth_version: owner.auth_version,
                    config_revision: row.config_revision,
                    admission_epoch: admission.admission_epoch,
                    history_scope: json(&history)?,
                    expires_at,
                });
                record.validate()?;
                record.insert(tx.inner_mut()).await?;
                info.revision = advance(tx.inner_mut(), &request.schedule, next_slot, &row, now).await?;
                info.next_slot = next_slot_ts;
                let context = SpaceContext::new(keeper, history, CallBudget {
                    request: ctx.budget.request.clone(),
                    cancellation: Cancellation::default(),
                    remaining: Duration::from_millis(info.definition.limits.timeout_ms),
                })?;
                Ok((ScheduleClaim::Claimed {
                    run, lease, schedule: Box::new(info), context: Box::new(context),
                }, Vec::new(), Vec::new(), Some(claimed_at)))
            }, CommitEffect::NotCommitted).await;
            let (mut result, events, enqueued, claimed_at) = match claim_res {
                Ok(values) => values,
                Err(err) => {
                    write_budget.rollback_tx(tx).await;
                    return Err(err);
                }
            };
            if claimed_at.is_none() && enqueued.is_empty() {
                write_budget.rollback_tx(tx).await;
            } else {
                self.commit_revocations(tx, &write_budget, &enqueued)
                    .await?;
            }
            self.flush_pending_events(&budget, &events, &enqueued)
                .await?;
            if let (ScheduleClaim::Claimed { context, .. }, Some(claimed_at)) =
                (&mut result, claimed_at)
            {
                context.budget.remaining = context
                    .budget
                    .remaining
                    .saturating_sub(claimed_at.elapsed());
            }
            Ok(result)
        }).await
    }

    pub async fn record_schedule_result(
        &self,
        ctx: MaintenanceContext,
        result: ScheduleResult,
    ) -> Result<ScheduleRunReceipt, PortError> {
        ctx.authority.require(ServicePurpose::Scheduler)?;
        let budget = OperationBudget::new(ctx.budget);
        let observed = self.observe_schedule(&budget, &result.schedule).await?;
        let mut tx = self.store.write(budget.clone()).await?;
        let record_res = budget.run(async {
            // Terminal audit is independent of the old credential's expiration
            // or deletion, but uses the same owner -> schedule -> run lock order.
            user(tx.inner_mut(),&observed.owner_id).await?;
            schedule(tx.inner_mut(),&result.schedule,false).await?;
            let mut row=rows!(tx.inner_mut(),AgentScheduleRunsRow,fetch_optional,"SELECT * FROM agent_schedule_runs WHERE run_id=$1 AND schedule_id=$2","SELECT * FROM v1_control.agent_schedule_runs WHERE run_id=$1 AND schedule_id=$2 FOR UPDATE";result.run.as_str(),result.schedule.as_str())?.ok_or(DomainError::ResourceNotFound)?;
            if row.lease_epoch as u64!=result.lease.get() {return Err(invalid(ValidationReason::GenerationMismatch));}
            let status:String=parse(&json(&result.outcome)?)?;
            if !matches!(row.status.as_str(),"claimed"|"running") {
                if row.status!=status {return Err(invalid(ValidationReason::InvalidState));}
                let events=super::super::outbox::pending(tx.inner_mut(),RevocationSelector::ScheduledRun(result.run.clone())).await?;
                return Ok((receipt(&row)?,events,Vec::new()));
            }
            let now=self.clock.now_ms()?;
            execute!(tx.inner_mut(),"UPDATE agent_schedule_runs SET status=$1,finished_at=$2 WHERE run_id=$3","UPDATE v1_control.agent_schedule_runs SET status=$1,finished_at=$2 WHERE run_id=$3";&status,now,result.run.as_str())?;
            row.status=status;row.finished_at=Some(now);
            let event=super::super::outbox::enqueue(tx.inner_mut(),RevocationSelector::ScheduledRun(result.run.clone()),RevocationReason::Expired,row.lease_epoch.max(1),now).await?;
            Ok((receipt(&row)?,vec![event.clone()],vec![event]))
        },CommitEffect::NotCommitted).await;
        let (receipt, events, enqueued) = match record_res {
            Ok(values) => values,
            Err(err) => {
                budget.rollback_tx(tx).await;
                return Err(err);
            }
        };
        if enqueued.is_empty() {
            budget.rollback_tx(tx).await;
        } else {
            self.commit_revocations(tx, &budget, &enqueued).await?;
        }
        self.flush_pending_events(&budget, &events, &enqueued)
            .await?;
        Ok(receipt)
    }
}

pub(super) async fn slot_receipt(
    tx: &mut Transaction,
    schedule: &ScheduleId,
    slot: i64,
) -> Result<Option<AgentScheduleRunsRow>, PortError> {
    rows!(tx,AgentScheduleRunsRow,fetch_optional,
        "SELECT * FROM agent_schedule_runs WHERE schedule_id=$1 AND slot_utc_ms=$2",
        "SELECT * FROM v1_control.agent_schedule_runs WHERE schedule_id=$1 AND slot_utc_ms=$2";
        schedule.as_str(),slot)
}

async fn advance(
    tx: &mut Transaction,
    schedule: &ScheduleId,
    next_slot: Option<i64>,
    row: &AgentSchedulesRow,
    now: i64,
) -> Result<ControlRevision, PortError> {
    let revision = next(row.revision)?;
    let updated_at = row.updated_at.max(now);
    execute!(tx,
        "UPDATE agent_schedules SET next_slot_utc_ms=$1,revision=$2,updated_at=$3 WHERE schedule_id=$4",
        "UPDATE v1_control.agent_schedules SET next_slot_utc_ms=$1,revision=$2,updated_at=$3 WHERE schedule_id=$4";
        next_slot,revision,updated_at,schedule.as_str()
    )?;
    Ok(ControlRevision::new(revision as u64)?)
}
