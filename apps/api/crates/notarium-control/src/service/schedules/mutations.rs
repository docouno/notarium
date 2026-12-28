use super::*;

/// Maximum serialized request size hashed by `Command::new_with_limit` for
/// schedule mutations. Valid `<= 32 KiB` UTF-8 `init_prompt` strings can
/// expand up to 6x under JSON escaping (~196 KiB) plus up to 32 approved
/// skills (~6 KiB), so a 256 KiB cap accepts every contract-valid prompt.
const SCHEDULE_COMMAND_HASH_LIMIT: usize = 256 * 1024;

/// Content-free schedule command receipt persisted in `control_commands.safe_result`
/// (omitting private `title` and `init_prompt` so deletion erasure holds and
/// `safe_result` stays well within the 64 KiB cap).
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct SavedScheduleReceipt {
    id: ScheduleId,
    owner: PrincipalId,
    approved_skills: Vec<AbilityRef>,
    #[serde(deserialize_with = "notarium_core::ports::control::deserialize_required_option")]
    paused_reason: Option<SchedulePauseReason>,
    revision: ControlRevision,
    config_revision: ControlRevision,
    #[serde(deserialize_with = "notarium_core::ports::control::deserialize_required_option")]
    next_slot: Option<Timestamp>,
}

enum Change {
    Create(CreateSchedule),
    Update(UpdateSchedule),
    Delete(DeleteSchedule),
}

impl ControlCommandsRow {
    // Both restore and replay can check the original owner's receipt without
    // consulting a schedule that may since have advanced or been deleted.
    pub(in crate::service) fn check_schedule_receipt(&self, raw: &str) -> Result<(), PortError> {
        let saved: SavedResult<Option<SavedScheduleReceipt>> =
            crate::store::values::closed_json(raw)?;
        let expected_event = crate::service::commands::command_revocation_event_id(
            &self.owner,
            &self.actor,
            &self.command_key,
            &self.request_hash,
            &self.target,
            0,
        );
        let receipt = match (self.target.as_str(), saved.value, saved.events.as_slice()) {
            ("delete-schedule", None, [event]) if *event == expected_event => return Ok(()),
            ("create-schedule", Some(value), [])
                if value.next_slot.is_some() && value.revision == value.config_revision =>
            {
                value
            }
            ("update-schedule", Some(value), [event])
                if *event == expected_event
                    && value.config_revision > ControlRevision::ZERO
                    && value.config_revision <= value.revision =>
            {
                value
            }
            _ => return Err(invalid(ValidationReason::InvalidState)),
        };
        if !receipt.id.is_v1()
            || receipt.owner.as_str() != self.owner
            || !matches!(
                receipt.paused_reason,
                None | Some(SchedulePauseReason::Manual)
            )
            || receipt.next_slot.is_some_and(|slot| slot.nanosecond() != 0)
            || !approvals::valid_skill_set(&receipt.approved_skills)
        {
            return Err(invalid(ValidationReason::InvalidState));
        }
        Ok(())
    }
}

fn replay_schedule(
    saved: Option<SavedScheduleReceipt>,
    change: Change,
) -> Result<Option<AgentSchedule>, PortError> {
    // The fingerprint covers the request, not the saved response. Check
    // the fields supplied by that request before returning historical pins.
    let (receipt, definition) = match (saved, change) {
        (None, Change::Delete(_)) => return Ok(None),
        (Some(receipt), Change::Create(input))
            if receipt.id == input.id
                && receipt.approved_skills == input.approved_skills
                && receipt.paused_reason == input.paused.then_some(SchedulePauseReason::Manual)
                && receipt.next_slot == Some(input.next_slot) =>
        {
            (receipt, input.definition)
        }
        (Some(receipt), Change::Update(input))
            if receipt.id == input.schedule
                && receipt.revision == input.expected.checked_next()?
                && input
                    .approved_skills
                    .as_ref()
                    .is_none_or(|pins| pins == &receipt.approved_skills)
                && receipt.paused_reason == input.paused.then_some(SchedulePauseReason::Manual)
                && receipt.next_slot == input.next_slot =>
        {
            (receipt, input.definition)
        }
        _ => return Err(invalid(ValidationReason::InvalidState)),
    };
    if receipt.approved_skills.iter().any(|skill| {
        skill.identity == definition.approved_role.identity
            || !definition.approved_role.scope.can_attach(&skill.scope)
    }) {
        return Err(invalid(ValidationReason::InvalidState));
    }
    Ok(Some(AgentSchedule {
        id: receipt.id,
        owner: receipt.owner,
        definition,
        approved_skills: receipt.approved_skills,
        paused_reason: receipt.paused_reason,
        revision: receipt.revision,
        config_revision: receipt.config_revision,
        next_slot: receipt.next_slot,
    }))
}

fn pause_only(input: &UpdateSchedule, previous: &AgentSchedule) -> bool {
    input.paused
        && input.approved_skills.is_none()
        && input.definition == previous.definition
        && input.next_slot == previous.next_slot
}

impl ControlService {
    fn mutate_schedule<'a>(
        &'a self,
        ctx: AccountContext,
        command: Command,
        change: Change,
    ) -> PortFuture<'a, ControlCommit<Option<AgentSchedule>>> {
        Box::pin(async move {
            match &change {
                Change::Create(input) => ScheduleId::parse_v1(input.id.as_str())?,
                Change::Update(input) => ScheduleId::parse_v1(input.schedule.as_str())?,
                Change::Delete(input) => ScheduleId::parse_v1(input.schedule.as_str())?,
            };
            ctx.auth().authorize_human_management()?;
            command.require(ctx.auth().principal(), ctx.auth().principal())?;
            let budget = OperationBudget::new(ctx.budget.clone());
            let (observed_revs, approved, mut schedule_pin) = match &change {
                Change::Create(input) => {
                    let res = async {
                        validate(
                            &input.definition,
                            Some(input.next_slot),
                            self.config.schedule_limits,
                        )?;
                        self.precheck_schedule_definition(
                            &ctx,
                            &budget,
                            &input.definition,
                            &input.approved_skills,
                        )
                        .await
                    }
                    .await;
                    match res {
                        Ok((pin, mutes, prechecked_instance)) => (
                            None,
                            Ok(Some((pin.abilities().to_vec(), mutes, prechecked_instance))),
                            Some(pin),
                        ),
                        Err(error) => (None, Err(error), None),
                    }
                }
                Change::Update(input) => {
                    match self.observe_schedule(&budget, &input.schedule).await {
                        Err(error) => (None, Err(error), None),
                        Ok(row) => {
                            if row.owner_id != ctx.auth().principal().as_str()
                                || row.deleted_at.is_some()
                            {
                                (None, Err(DomainError::ResourceNotFound.into()), None)
                            } else {
                                let observed_revs = Some((row.revision, row.config_revision));
                                match schedule_info(&row) {
                                    Err(error) => (observed_revs, Err(error), None),
                                    Ok(previous) if pause_only(input, &previous) => {
                                        (observed_revs, Ok(None), None)
                                    }
                                    Ok(previous) => {
                                        if let Err(error) = validate(
                                            &input.definition,
                                            input.next_slot,
                                            self.config.schedule_limits,
                                        ) {
                                            (observed_revs, Err(error), None)
                                        } else {
                                            let skills = input
                                                .approved_skills
                                                .as_deref()
                                                .unwrap_or(&previous.approved_skills);
                                            match self
                                                .precheck_schedule_definition(
                                                    &ctx,
                                                    &budget,
                                                    &input.definition,
                                                    skills,
                                                )
                                                .await
                                            {
                                                Ok((pin, mutes, prechecked_instance)) => (
                                                    observed_revs,
                                                    Ok(Some((
                                                        pin.abilities().to_vec(),
                                                        mutes,
                                                        prechecked_instance,
                                                    ))),
                                                    Some(pin),
                                                ),
                                                Err(error) => (observed_revs, Err(error), None),
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
                Change::Delete(_) => (None, Ok(None), None),
            };
            let write_budget =
                budget.clamped_to_pin(schedule_pin.as_deref().and_then(|pin| pin.pin_deadline()));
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
            let body_res = write_budget.run(async {
            let (owner,_) = self.scoped_manager(tx.inner_mut(),ctx.auth(),ctx.auth().principal()).await?;
            let auth = self.revalidate(tx.inner_mut(),ctx.auth()).await?;
            let instance_state = Self::instance_space_state(tx.inner_mut(), true).await?;
            let current = AccountContext::new(auth,budget.context(ctx.budget.request.clone()));
            let locked_row = match &change {
                Change::Create(input) => {
                    ScheduleScope::from(&input.definition).check(current.auth())?;
                    None
                }
                Change::Update(input) => {
                    ScheduleScope::from(&input.definition).check(current.auth())?;
                    // All current memberships were locked before this schedule.
                    let row = schedule(tx.inner_mut(),&input.schedule,true).await?;
                    if row.owner_id!=owner.user_id {return Err(DomainError::ResourceNotFound.into());}
                    let prev_space = SpaceId::parse(&row.space_id)?;
                    let prev_project = row
                        .project_folder_id
                        .as_deref()
                        .map(|folder| {
                            Ok::<_, PortError>(FolderRef {
                                space_id: prev_space.clone(),
                                folder_id: FolderId::parse(folder)?,
                            })
                        })
                        .transpose()?;
                    ScheduleScope {
                        space: &prev_space,
                        project: prev_project.as_ref(),
                    }
                    .check_existing(current.auth())?;
                    Some(row)
                }
                Change::Delete(input) => {
                    // Deletion of one's known schedule remains possible after a
                    // project or role disappears, without loading its content,
                    // while still enforcing space role, write class, project_root,
                    // and cross-space taint before replay or commit.
                    let row = schedule(tx.inner_mut(),&input.schedule,true).await?;
                    if row.owner_id!=owner.user_id {return Err(DomainError::ResourceNotFound.into());}
                    let space = SpaceId::parse(&row.space_id)?;
                    let project = row
                        .project_folder_id
                        .as_deref()
                        .map(|folder| {
                            Ok::<_, PortError>(FolderRef {
                                space_id: space.clone(),
                                folder_id: FolderId::parse(folder)?,
                            })
                        })
                        .transpose()?;
                    ScheduleScope {
                        space: &space,
                        project: project.as_ref(),
                    }
                    .check_existing(current.auth())?;
                    Some(row)
                }
            };
            if let Some((revision, saved)) =
                command.replay::<Option<SavedScheduleReceipt>>(tx.inner_mut()).await?
            {
                let replayed = replay_schedule(saved.value, change)?;
                return Ok((revision, replayed, saved.events, Vec::new(), true));
            }
            expect_revision(&owner,command.identity.expected)?;
            let now = self.clock.now_ms()?;
            let (id, committed_schedule, revoke) = match change {
                Change::Create(input) => {
                    validate(&input.definition,Some(input.next_slot),self.config.schedule_limits)?;
                    let active_instance = match &instance_state {
                        InstanceSpaceState::Active { space_id, .. } => {
                            Some(space_id.clone())
                        }
                        InstanceSpaceState::Pending => {
                            return Err(invalid(ValidationReason::NotReady));
                        }
                        InstanceSpaceState::None => None,
                    };
                    let scope = ScheduleScope::from(&input.definition);
                    scope.check_mint(
                        current.auth(),
                        owner.personal_space_id.as_deref(),
                        active_instance.as_ref(),
                    )?;
                    let (descriptors, prechecked_mutes, prechecked_instance) = approved
                        .as_ref()
                        .map_err(Clone::clone)?
                        .as_ref()
                        .ok_or_else(|| invalid(ValidationReason::InvalidState))?;
                    if *prechecked_instance != active_instance
                        || prechecked_instance.as_ref() != current.auth().instance_space()
                    {
                        return Err(DomainError::ControlRevisionConflict {
                            current: ControlRevision::new(owner.revision as u64)?,
                        }
                        .into());
                    }
                    match self
                        .verify_schedule_approval_db(
                            tx.inner_mut(),
                            &current,
                            scope,
                            descriptors,
                            Some(prechecked_mutes),
                        )
                        .await?
                    {
                        ApprovalDbCheck::Valid => {}
                        ApprovalDbCheck::Muted => {
                            return Err(invalid(ValidationReason::InvalidState));
                        }
                        ApprovalDbCheck::MutesDrifted => {
                            return Err(DomainError::ControlRevisionConflict {
                                current: ControlRevision::new(owner.revision as u64)?,
                            }
                            .into());
                        }
                    }
                    // Retention can free this ID while a registry still holds
                    // its revocation. Sample the floor with the absence check.
                    let (retired,) = rows!(
                        tx.inner_mut(), (Option<i64>,), fetch_optional,
                        "SELECT (SELECT retired_revision FROM schedule_revision_floor WHERE singleton=1)
                         WHERE NOT EXISTS (SELECT 1 FROM agent_schedules WHERE schedule_id=$1)",
                        "SELECT (SELECT retired_revision FROM v1_control.schedule_revision_floor WHERE singleton=1)
                         WHERE NOT EXISTS (SELECT 1 FROM v1_control.agent_schedules WHERE schedule_id=$1)";
                        input.id.as_str()
                    )?.ok_or(DomainError::IdempotencyKeyReused)?;
                    let initial = retired.map(next).transpose()?.unwrap_or(0);
                    let row = AgentSchedulesRow {
                        schedule_id:input.id.to_string(),owner_id:owner.user_id.clone(),space_id:input.definition.space.to_string(),
                        project_folder_id:input.definition.project.as_ref().map(|p|p.folder_id.to_string()),title:input.definition.title,init_prompt:input.definition.init_prompt,
                        cron_expr:input.definition.cron,timezone:input.definition.timezone,approved_role:json(&input.definition.approved_role)?,
                        approved_skills:json(&input.approved_skills)?,
                        paused_reason:input.paused.then(||"manual".into()),write_class_mask:1,budgets:json(&input.definition.limits)?,misfire_policy:"coalesce_latest".into(),
                        next_slot_utc_ms:Some(ms(input.next_slot)?),deleted_at:None,revision:initial,config_revision:initial,created_at:now,updated_at:now,
                    };
                    let info = schedule_info(&row)?;
                    let record = TargetRecord::from(row);
                    record.validate()?;
                    record
                        .insert_or_conflict(tx.inner_mut())
                        .await
                        .map_err(|err| {
                            if matches!(
                                &err,
                                PortError::Domain(DomainError::ValidationFailed { diagnostic })
                                    if diagnostic.reason == ValidationReason::DuplicateKey
                            ) {
                                DomainError::IdempotencyKeyReused.into()
                            } else {
                                err
                            }
                        })?;
                    (input.id, Some(info), None)
                }
                Change::Update(input) => {
                    let row = locked_row.expect("update pre-locked schedule");
                    if row.owner_id!=owner.user_id || row.deleted_at.is_some() {return Err(DomainError::ResourceNotFound.into());}
                    expect(&row,input.expected)?;
                    match observed_revs {
                        Some(revs) if revs != (row.revision, row.config_revision) => {
                            return Err(DomainError::ControlRevisionConflict {
                                current: ControlRevision::new(row.revision as u64)?,
                            }
                            .into());
                        }
                        None => {
                            if let Err(err) = &approved
                                && !matches!(err, PortError::Domain(DomainError::ResourceNotFound))
                            {
                                return Err(err.clone());
                            }
                            return Err(DomainError::ControlRevisionConflict {
                                current: ControlRevision::new(row.revision as u64)?,
                            }
                            .into());
                        }
                        Some(_) => {}
                    }
                    if row.space_id!=input.definition.space.as_str() {return Err(invalid(ValidationReason::ScopeMismatch));}
                    let previous = schedule_info(&row)?;
                    let scope = ScheduleScope::from(&input.definition);
                    scope.check(current.auth())?;
                    let calendar_unchanged = input.definition.cron == previous.definition.cron
                        && input.definition.timezone == previous.definition.timezone;
                    if !pause_only(&input, &previous) {
                        let active_instance = match &instance_state {
                            InstanceSpaceState::Active { space_id, .. } => {
                                Some(space_id.clone())
                            }
                            InstanceSpaceState::Pending => {
                                return Err(invalid(ValidationReason::NotReady));
                            }
                            InstanceSpaceState::None => None,
                        };
                        scope.check_mint(
                        current.auth(),
                        owner.personal_space_id.as_deref(),
                        active_instance.as_ref(),
                    )?;
                        // Only a claim can exhaust a calendar. Ordinary
                        // updates may preserve its already exhausted state.
                        if input.next_slot.is_none() && (previous.next_slot.is_some() || !calendar_unchanged) {
                            return Err(invalid(ValidationReason::InvalidTimestamp));
                        }
                        if input.approved_skills.is_none() && input.definition.approved_role != previous.definition.approved_role {
                            return Err(invalid(ValidationReason::InvalidState));
                        }
                        validate(&input.definition,input.next_slot,self.config.schedule_limits)?;
                        if input.next_slot != previous.next_slot && let Some(slot) = input.next_slot {
                            let slot = ms(slot)?;
                            // Only a successful claim advances revision alone. From then on,
                            // monotonic updated_at bounds every issued slot, including a
                            // claim exactly on time whose receipt has since expired. A clock
                            // rollback must not let a new calendar step back into that range.
                            let has_claims = row.revision > row.config_revision;
                            if slot < now
                                || (has_claims && slot <= row.updated_at)
                                || runs::slot_receipt(tx.inner_mut(), &input.schedule, slot).await?.is_some()
                            {
                                return Err(invalid(ValidationReason::InvalidTimestamp));
                            }
                        }
                        let (descriptors, prechecked_mutes, prechecked_instance) = approved
                            .as_ref()
                            .map_err(Clone::clone)?
                            .as_ref()
                            .ok_or_else(|| invalid(ValidationReason::InvalidState))?;
                        if *prechecked_instance != active_instance
                            || prechecked_instance.as_ref() != current.auth().instance_space()
                        {
                            return Err(DomainError::ControlRevisionConflict {
                                current: ControlRevision::new(owner.revision as u64)?,
                            }
                            .into());
                        }
                        match self
                            .verify_schedule_approval_db(
                                tx.inner_mut(),
                                &current,
                                scope,
                                descriptors,
                                Some(prechecked_mutes),
                            )
                            .await?
                        {
                            ApprovalDbCheck::Valid => {}
                            ApprovalDbCheck::Muted => {
                                return Err(invalid(ValidationReason::InvalidState));
                            }
                            ApprovalDbCheck::MutesDrifted => {
                                return Err(DomainError::ControlRevisionConflict {
                                    current: ControlRevision::new(owner.revision as u64)?,
                                }
                                .into());
                            }
                        }
                    }
                    let project = input.definition.project.as_ref().map(|p|p.folder_id.to_string());
                    let approved = json(&input.definition.approved_role)?;
                    let skills = json(input.approved_skills.as_ref().unwrap_or(&previous.approved_skills))?;
                    let limits = json(&input.definition.limits)?;
                    let next_slot_ms = input.next_slot.map(ms).transpose()?;
                    let reason:Option<&str> = input.paused.then_some("manual");
                    let next_rev = next(row.revision)?;
                    let next_config_rev = next(row.config_revision)?;
                    let updated_row = AgentSchedulesRow {
                        schedule_id: row.schedule_id.clone(),
                        owner_id: row.owner_id.clone(),
                        space_id: row.space_id.clone(),
                        project_folder_id: project.clone(),
                        title: input.definition.title.clone(),
                        init_prompt: input.definition.init_prompt.clone(),
                        cron_expr: input.definition.cron.clone(),
                        timezone: input.definition.timezone.clone(),
                        approved_role: approved.clone(),
                        approved_skills: skills.clone(),
                        paused_reason: reason.map(str::to_owned),
                        write_class_mask: row.write_class_mask,
                        budgets: limits.clone(),
                        misfire_policy: row.misfire_policy.clone(),
                        next_slot_utc_ms: next_slot_ms,
                        deleted_at: None,
                        revision: next_rev,
                        config_revision: next_config_rev,
                        created_at: row.created_at,
                        updated_at: row.updated_at.max(now),
                    };
                    let updated_at = updated_row.updated_at;
                    let info = schedule_info(&updated_row)?;
                    execute!(tx.inner_mut(),
                        "UPDATE agent_schedules SET project_folder_id=$1,title=$2,init_prompt=$3,cron_expr=$4,timezone=$5,approved_role=$6,approved_skills=$7,budgets=$8,next_slot_utc_ms=$9,paused_reason=$10,revision=$11,config_revision=$12,updated_at=$13 WHERE schedule_id=$14",
                        "UPDATE v1_control.agent_schedules SET project_folder_id=$1,title=$2,init_prompt=$3,cron_expr=$4,timezone=$5,approved_role=$6,approved_skills=$7,budgets=$8,next_slot_utc_ms=$9,paused_reason=$10,revision=$11,config_revision=$12,updated_at=$13 WHERE schedule_id=$14";
                        project,&input.definition.title,&input.definition.init_prompt,&input.definition.cron,&input.definition.timezone,approved,skills,limits,next_slot_ms,reason,next_rev,next_config_rev,updated_at,input.schedule.as_str())?;
                    (input.schedule, Some(info), Some(next_config_rev))
                }
                Change::Delete(input) => {
                    let row = locked_row.expect("delete pre-locked schedule");
                    if row.owner_id!=owner.user_id || row.deleted_at.is_some() {return Err(DomainError::ResourceNotFound.into());}
                    expect(&row,input.expected)?;
                    let next_config_rev = next(row.config_revision)?;
                    let deleted_at = row.updated_at.max(now);
                    execute!(tx.inner_mut(),"UPDATE agent_schedules SET title='',init_prompt='',deleted_at=$1,revision=$2,config_revision=$3,updated_at=$1 WHERE schedule_id=$4","UPDATE v1_control.agent_schedules SET title='',init_prompt='',deleted_at=$1,revision=$2,config_revision=$3,updated_at=$1 WHERE schedule_id=$4";deleted_at,next(row.revision)?,next_config_rev,input.schedule.as_str())?;
                    (input.schedule, None, Some(next_config_rev))
                }
            };
            let revision = next(owner.revision)?;
            execute!(tx.inner_mut(),"UPDATE users SET revision=$1 WHERE user_id=$2","UPDATE v1_control.users SET revision=$1 WHERE user_id=$2";revision,&owner.user_id)?;
            let mut events = Vec::new();
            if let Some(schedule_version) = revoke {
                events.push(
                    super::super::outbox::enqueue_at(
                        tx.inner_mut(),
                        command.revocation_event_id(0),
                        RevocationSelector::Schedule(id.clone()),
                        RevocationReason::PermissionChanged,
                        schedule_version,
                        now,
                    )
                    .await?,
                );
            }
            let revision = ControlRevision::new(revision as u64)?;
            let saved_receipt = committed_schedule.as_ref().map(|info| SavedScheduleReceipt {
                id: info.id.clone(),
                owner: info.owner.clone(),
                approved_skills: info.approved_skills.clone(),
                paused_reason: info.paused_reason,
                revision: info.revision,
                config_revision: info.config_revision,
                next_slot: info.next_slot,
            });
            let saved = SavedResult {
                value: saved_receipt,
                events: events.clone(),
            };
            command.save(tx.inner_mut(),revision,&saved,now).await?;
            let enqueued = events.clone();
            Ok((revision,committed_schedule,events,enqueued,false))
        },CommitEffect::NotCommitted).await;
            let (revision, committed_value, events, enqueued, replayed) = match body_res {
                Ok(values) => values,
                Err(err) => {
                    write_budget.rollback_tx(tx).await;
                    return Err(err);
                }
            };
            if replayed {
                write_budget.rollback_tx(tx).await;
            } else {
                self.commit_revocations(tx, &write_budget, &enqueued)
                    .await?;
            }
            self.flush_pending_events(&budget, &events, &enqueued)
                .await?;
            Ok(ControlCommit {
                revision,
                value: committed_value,
                replayed,
            })
        })
    }
    pub async fn create_schedule(
        &self,
        ctx: AccountContext,
        request: AccountMutation<CreateSchedule>,
    ) -> Result<ControlCommit<AgentSchedule>, PortError> {
        let command = Command::new_with_limit(
            request.identity,
            "create-schedule",
            &request.input,
            SCHEDULE_COMMAND_HASH_LIMIT,
        )?;
        let commit = self
            .mutate_schedule(ctx, command, Change::Create(request.input))
            .await?;
        Ok(ControlCommit {
            revision: commit.revision,
            value: commit
                .value
                .ok_or_else(|| invalid(ValidationReason::InvalidState))?,
            replayed: commit.replayed,
        })
    }
    pub async fn update_schedule(
        &self,
        ctx: AccountContext,
        request: AccountMutation<UpdateSchedule>,
    ) -> Result<ControlCommit<AgentSchedule>, PortError> {
        let command = Command::new_with_limit(
            request.identity,
            "update-schedule",
            &request.input,
            SCHEDULE_COMMAND_HASH_LIMIT,
        )?;
        let commit = self
            .mutate_schedule(ctx, command, Change::Update(request.input))
            .await?;
        Ok(ControlCommit {
            revision: commit.revision,
            value: commit
                .value
                .ok_or_else(|| invalid(ValidationReason::InvalidState))?,
            replayed: commit.replayed,
        })
    }
    pub async fn delete_schedule(
        &self,
        ctx: AccountContext,
        request: AccountMutation<DeleteSchedule>,
    ) -> Result<ControlCommit<()>, PortError> {
        let command = Command::new(request.identity, "delete-schedule", &request.input)?;
        let commit = self
            .mutate_schedule(ctx, command, Change::Delete(request.input))
            .await?;
        Ok(ControlCommit {
            revision: commit.revision,
            value: (),
            replayed: commit.replayed,
        })
    }
}
