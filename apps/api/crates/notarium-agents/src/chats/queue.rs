use super::*;
use crate::revocation::PendingRegistration;
use notarium_core::auth::{SpaceLifecycle, SpaceRole};

#[must_use = "settle PendingSlotGuard once publish outcome is known"]
struct PendingSlotGuard<'a> {
    revocations: &'a RevocationHub,
    token: Option<PendingRegistration>,
}

impl<'a> PendingSlotGuard<'a> {
    fn new(revocations: &'a RevocationHub, token: PendingRegistration) -> Self {
        Self {
            revocations,
            token: Some(token),
        }
    }

    fn mark_queued(mut self) {
        if let Some(token) = self.token.take() {
            self.revocations.mark_pending_queued(token);
        }
    }

    fn mark_appended(mut self) {
        if let Some(token) = self.token.take() {
            self.revocations.mark_pending_appended(token);
        }
    }

    fn mark_unknown(mut self) {
        if let Some(token) = self.token.take() {
            self.revocations.mark_pending_unknown(token);
        }
    }

    fn finish(mut self) {
        if let Some(token) = self.token.take() {
            self.revocations.finish_registered_pending(token);
        }
    }
}

impl Drop for PendingSlotGuard<'_> {
    fn drop(&mut self) {
        if let Some(token) = self.token.take() {
            self.revocations.rollback_pending(token);
        }
    }
}

pub(super) struct ConsumeAttempt {
    item: QueuedChatInput,
    pub(super) key: PendingCredentialKey,
    command: Mutation<ConsumePending>,
    pub(super) in_handoff: bool,
}

impl AgentRunSupervisor {
    pub(super) async fn submit(
        &self,
        account: AccountContext,
        input: SubmitUserChatInput,
        options: ChatRunOptions,
    ) -> Result<ChatSubmission, PortError> {
        if self.inner.shutdown.is_cancelled() {
            return Err(owner_unavailable());
        }
        if !options.limits.fits(RunLimits::HARD_CEILING) {
            return Err(invalid(ValidationReason::BudgetExceeded));
        }
        let deadline = deadline_from(account.budget.remaining);
        let mut account = self.live_account(account).await?;
        if account.auth().kind() != &PrincipalKind::DirectHuman {
            return Err(DomainError::AccessDenied.into());
        }
        let scope = input.identity.scope.clone();
        let thread = input.thread.clone();
        refresh_account(&mut account, deadline)?;
        self.authorize_chat_space_write(&account, &scope).await?;
        let _admission = self
            .lock_thread_gate(&scope, &thread, &mut account.budget, deadline)
            .await?;
        refresh_account(&mut account, deadline)?;
        account = self.live_account(account).await?;
        if account.auth().kind() != &PrincipalKind::DirectHuman {
            return Err(DomainError::AccessDenied.into());
        }
        refresh_account(&mut account, deadline)?;
        self.authorize_chat_space_write(&account, &scope).await?;
        refresh_account(&mut account, deadline)?;
        let caller_cancellation = account.budget.cancellation.clone();
        let ownership_lost = Cancellation::default();
        let _cancel_bridge = CancelBridge::link(caller_cancellation, ownership_lost.clone());
        account.budget = bounded(&account.budget, MAINTENANCE_BUDGET, ownership_lost.clone());
        let op_deadline = deadline.min(deadline_from(account.budget.remaining));
        let mut route = self
            .admit_chat_route(&scope, &thread, &account.budget)
            .await?;
        refresh_account(&mut account, op_deadline)?;
        let mut ctx = SpaceContext::new(
            account.auth().clone(),
            scope.clone(),
            account.budget.clone(),
        )?;
        let engine = self.inner.registry.engine();
        let key = PendingCredentialKey {
            scope: scope.clone(),
            thread: thread.clone(),
            input: input.id.clone(),
        };
        let mut lookup = self
            .inner
            .registry
            .control()
            .fence_canonical_effect(
                account.auth().clone(),
                ctx.clone(),
                CanonicalEffect::ChatInput,
            )
            .await?;
        lookup.budget = refresh_budget(&lookup.budget, op_deadline)?;
        let identity = input.identity.clone();
        let mentions_agent = input.mentions_agent;
        let (outcome, may_start) = if let Some(outcome) =
            engine.lookup_user_chat_input(lookup, &input).await?
        {
            match &outcome {
                SubmitUserChatOutcome::Queued(_) => {
                    self.inner
                        .revocations
                        .promote_replayed_queued(&key, &identity);
                }
                SubmitUserChatOutcome::Appended(_) => {
                    self.inner
                        .revocations
                        .promote_replayed_appended(&key, &identity);
                }
                SubmitUserChatOutcome::Full { .. } | SubmitUserChatOutcome::Changed => {}
            }
            (outcome, true)
        } else {
            refresh_account(&mut account, op_deadline)?;
            let owner = self.independent_chat_human(&account).await?;
            ctx.budget = refresh_budget(&ctx.budget, op_deadline)?;
            let latest = self
                .thread_at(ctx.clone(), &thread, ThreadEntrySeq::ZERO)
                .await?;
            if latest.thread.kind == ChatThreadKind::KeeperLog {
                return Err(DomainError::SpaceReadOnly.into());
            }
            if self.inner.shutdown.is_cancelled() {
                return Err(owner_unavailable());
            }
            if let Some(orphaned) = latest.thread.active_run.as_ref()
                && self.active(&scope, &thread).is_none()
                && !self
                    .inner
                    .revocations
                    .is_run_live(&scope.space_id, orphaned)
            {
                refresh_account(&mut account, op_deadline)?;
                let local_reclaimed = self
                    .recover_active_claim(
                        &account,
                        &scope,
                        &thread,
                        orphaned,
                        OrphanRecovery::LocalAbandoned,
                        &ownership_lost,
                        || {
                            if self.inner.shutdown.is_cancelled() || ownership_lost.is_cancelled() {
                                return Err(owner_unavailable());
                            }
                            if let Some(lease) = route.as_mut() {
                                lease.check()?;
                            }
                            Ok(())
                        },
                    )
                    .await;
                let try_prior_owner =
                    match local_reclaimed {
                        Ok(FinishChatRunOutcome::Cleared) => false,
                        Ok(FinishChatRunOutcome::Changed | FinishChatRunOutcome::Pending) => {
                            return Err(owner_unavailable());
                        }
                        Err(PortError::Domain(DomainError::ValidationFailed {
                            ref diagnostic,
                        })) if diagnostic.reason == ValidationReason::InvalidAuthority => true,
                        Err(error) => return Err(error),
                    };
                if try_prior_owner {
                    let (can_recover, mut recovery_fence) = match &self.inner.coordination {
                        Coordination::Local => (true, None),
                        Coordination::Clustered(authority) => match authority
                            .fence_orphan(
                                maintenance(refresh_budget(&account.budget, op_deadline)?),
                                scope.clone(),
                                thread.clone(),
                                orphaned.clone(),
                            )
                            .await
                        {
                            Ok(Some(fence)) if fence.check().is_ok() => (true, Some(fence)),
                            Ok(_) | Err(_) => (false, None),
                        },
                    };
                    if can_recover {
                        refresh_account(&mut account, op_deadline)?;
                        let recovered = self
                            .recover_active_claim(
                                &account,
                                &scope,
                                &thread,
                                orphaned,
                                OrphanRecovery::PriorOwner,
                                &ownership_lost,
                                || {
                                    if self.inner.shutdown.is_cancelled()
                                        || ownership_lost.is_cancelled()
                                    {
                                        return Err(owner_unavailable());
                                    }
                                    if let Some(lease) = route.as_mut() {
                                        lease.check()?;
                                    }
                                    if let Some(fence) = recovery_fence.as_mut() {
                                        fence.check()?;
                                    }
                                    Ok(())
                                },
                            )
                            .await;
                        match recovered {
                            Ok(
                                FinishChatRunOutcome::Cleared
                                | FinishChatRunOutcome::Changed
                                | FinishChatRunOutcome::Pending,
                            ) => {}
                            Err(PortError::Domain(DomainError::ValidationFailed {
                                diagnostic,
                            })) if diagnostic.reason == ValidationReason::InvalidAuthority => {
                                // The claim still belongs to this live writer generation or epoch;
                                // fall through to queue input onto the active run.
                            }
                            Err(error) => return Err(error),
                        }
                    }
                }
            }
            refresh_account(&mut account, op_deadline)?;
            ctx.budget = refresh_budget(&ctx.budget, op_deadline)?;
            let pending_guard = PendingSlotGuard::new(
                &self.inner.revocations,
                self.inner.revocations.register_pending(
                    maintenance(account.budget.clone()),
                    key.clone(),
                    owner,
                    &input.identity,
                    options,
                )?,
            );
            ctx.budget = refresh_budget(&ctx.budget, op_deadline)?;
            let mut submitted = self
                .publish_input(ctx.clone(), input.clone(), &mut route)
                .await;
            let mut saw_unknown = matches!(&submitted, Err(first) if unknown_commit(first));
            if saw_unknown
                && !ownership_lost.is_cancelled()
                && route.as_ref().is_none_or(|lease| lease.check().is_ok())
                && let Ok(retry_budget) = refresh_budget(&ctx.budget, op_deadline)
            {
                ctx.budget = retry_budget;
                match self.publish_input(ctx.clone(), input, &mut route).await {
                    Ok(outcome) => submitted = Ok(outcome),
                    Err(retry) if unknown_commit(&retry) => {
                        saw_unknown = true;
                        submitted = Err(retry);
                    }
                    Err(_) => (),
                }
            }
            let outcome = match submitted {
                Ok(outcome) => outcome,
                Err(error) => {
                    if unknown_commit(&error) || saw_unknown {
                        pending_guard.mark_unknown();
                    }
                    return Err(error);
                }
            };
            match &outcome {
                SubmitUserChatOutcome::Full { .. } | SubmitUserChatOutcome::Changed => {
                    if saw_unknown {
                        pending_guard.mark_unknown();
                    } else {
                        pending_guard.finish();
                    }
                }
                SubmitUserChatOutcome::Queued(_) => {
                    pending_guard.mark_queued();
                }
                SubmitUserChatOutcome::Appended(_) => {
                    pending_guard.mark_appended();
                }
            }
            (
                outcome,
                latest.thread.kind == ChatThreadKind::Personal || mentions_agent,
            )
        };
        let mut run = None;
        if let SubmitUserChatOutcome::Appended(entry) = &outcome
            && let Some(sender) =
                self.inner
                    .revocations
                    .pending_submission(&key, &identity, account.auth())
        {
            if let Some(lease) = &route
                && let Err(error) = lease.check().map_err(after_append)
            {
                if !unknown_commit(&error) && concurrency_retry_delay(&error).is_none() {
                    self.inner.revocations.finish_submission(&key, &sender);
                }
                return Err(error);
            }
            drop(route);
            // A peer can resolve the same receipt through the shared hub. Keep
            // its sender revocable until the claim has a definitive outcome.
            let handoff_remaining = deadline.saturating_duration_since(Instant::now());
            if handoff_remaining.is_zero() {
                return Err(after_append(gate_deadline()));
            }
            let _handoff = tokio::select! {
                biased;
                () = account.budget.cancellation.cancelled() => {
                    return Err(after_append(gate_cancelled()));
                }
                () = tokio::time::sleep(handoff_remaining) => {
                    return Err(after_append(gate_deadline()));
                }
                guard = sender.handoff.lock() => guard,
            };
            let sender_live = || {
                self.inner
                    .revocations
                    .submission_live(&key, &sender)
                    .map_err(after_append)
            };
            if sender_live()? {
                let handoff_result: Result<(), PortError> = async {
                    let active = self.active(&scope, &thread);
                    let need_canonical_taint = active.as_ref().is_some_and(|active| {
                        entry.value.tainted && entry.receipt.seq() >= active.admitted_seq
                    });
                    let branch = if (active.is_none() && may_start) || need_canonical_taint {
                        ctx.budget = refresh_budget(&ctx.budget, deadline).map_err(after_append)?;
                        let leaf = if active.is_none() {
                            entry.value.seq
                        } else {
                            ThreadEntrySeq::ZERO
                        };
                        Some(
                            self.thread_at(ctx, &thread, leaf)
                                .await
                                .map_err(after_append)?,
                        )
                    } else {
                        None
                    };
                    if let Some(active) = active {
                        if need_canonical_taint
                            && let Some(branch) = &branch
                            && branch.thread.taint_mask != 0
                        {
                            active.auth.taint().mark_bits(branch.thread.taint_mask);
                        }
                        active
                            .stream
                            .committed(
                                &entry.value,
                                None,
                                entry.value.thread_revision.as_ref(),
                                entry.receipt.seq(),
                            )
                            .map_err(|_| after_append(owner_unavailable()))?;
                    } else if let Some(branch) = branch
                        && branch.thread.active_run.is_none()
                        && branch.thread.head == entry.value.seq
                        && (branch.thread.kind == ChatThreadKind::Personal || mentions_agent)
                        && branch.entries.iter().any(|current| {
                            current.seq == entry.value.seq && current.kind == ChatEntryKind::Human
                        })
                        && sender_live()?
                    {
                        let start = StartChatRun {
                            scope,
                            thread,
                            expected_leaf: entry.value.seq,
                            options: sender.options().clone(),
                        };
                        let launch_budget =
                            refresh_budget(&account.budget, deadline).map_err(after_append)?;
                        let owner = AccountContext::new(sender.auth().clone(), launch_budget);
                        match self
                            .launch(
                                owner,
                                start,
                                branch.thread,
                                None,
                                None,
                                Some((&key, &sender)),
                                deadline,
                            )
                            .await
                        {
                            Ok(LaunchOutcome::Started(id)) => run = Some(id),
                            Err(error)
                                if !self.inner.shutdown.is_cancelled()
                                    && !sender.cancellation().is_cancelled()
                                    && let Some(retry) = retry_handoff(&error) =>
                            {
                                return Err(retry);
                            }
                            _ => (),
                        }
                    }
                    Ok(())
                }
                .await;
                match handoff_result {
                    Ok(()) => {
                        self.inner.revocations.finish_submission(&key, &sender);
                    }
                    Err(error) => {
                        // Only retain the pending sender when the caller can
                        // retry the same command to claim the run.
                        if !unknown_commit(&error) && concurrency_retry_delay(&error).is_none() {
                            self.inner.revocations.finish_submission(&key, &sender);
                        }
                        return Err(error);
                    }
                }
            }
        }
        Ok(ChatSubmission { outcome, run })
    }

    async fn publish_input(
        &self,
        mut ctx: SpaceContext,
        input: SubmitUserChatInput,
        route: &mut Option<Box<dyn RevocationLease>>,
    ) -> Result<SubmitUserChatOutcome, PortError> {
        let op_deadline = deadline_from(ctx.budget.remaining);
        ctx.budget = refresh_budget(&ctx.budget, op_deadline)?;
        let mut writer = self
            .inner
            .registry
            .control()
            .fence_canonical_effect(ctx.auth().clone(), ctx, CanonicalEffect::ChatInput)
            .await?;
        if let Some(lease) = route {
            lease.check()?;
        }
        writer.budget = refresh_budget(&writer.budget, op_deadline)?;
        self.inner
            .registry
            .engine()
            .submit_user_chat_input(writer, input)
            .await
    }

    pub(super) async fn drain_locked(
        &self,
        run: &ActiveRun,
        run_error: Option<&PortError>,
        unsettled: &mut Option<ConsumeAttempt>,
    ) -> Result<DrainOutcome, PortError> {
        let engine = self.inner.registry.engine();
        for _ in 0..32 {
            if unsettled.is_none() {
                let through_seq = self.inner.revocations.pending_watermark();
                let finished = engine
                    .finish_run_if_queue_empty(
                        run.cleanup_context()?,
                        ChatRunRequest {
                            thread: run.thread.clone(),
                            expected_run: run.id.clone(),
                        },
                    )
                    .await?;
                self.inner.revocations.settle_reclaimed_pending(
                    &run.scope,
                    &run.thread,
                    &finished,
                    through_seq,
                );
                match finished.outcome {
                    FinishChatRunOutcome::Cleared => return Ok(DrainOutcome::Settled),
                    FinishChatRunOutcome::Changed => return Ok(DrainOutcome::Changed),
                    FinishChatRunOutcome::Pending => (),
                }
                let list_through_seq = self.inner.revocations.pending_watermark();
                let queue = engine
                    .list_pending_chat_inputs(run.cleanup_context()?, run.thread.clone())
                    .await?;
                let live_ids: BTreeSet<PendingInputId> =
                    queue.iter().map(|item| item.id.clone()).collect();
                self.inner.revocations.reconcile_thread_pending(
                    &run.scope,
                    &run.thread,
                    &live_ids,
                    list_through_seq,
                );
                let Some(item) = queue.into_iter().next() else {
                    continue;
                };
                let current = self
                    .thread_at(run.cleanup_context()?, &run.thread, ThreadEntrySeq::ZERO)
                    .await?;
                if current.thread.active_run.as_ref() != Some(&run.id) {
                    return Ok(DrainOutcome::Changed);
                }
                let parts = [run.id.as_str().as_bytes(), item.id.as_str().as_bytes()];
                let command = Mutation {
                    identity: CommandIdentity {
                        scope: run.scope.clone(),
                        actor: item.sender.clone(),
                        key: derive_key("notarium.chats.consume-key.v1", &parts),
                        hash: derive_digest("notarium.chats.consume-hash.v1", &parts),
                    },
                    preconditions: Preconditions::default(),
                    input: ConsumePending {
                        thread: run.thread.clone(),
                        input: item.id.clone(),
                        current_leaf: current.thread.head,
                        expected_run: item.in_flight_run.clone(),
                        expected_active_run: run.id.clone(),
                    },
                };
                let key = PendingCredentialKey {
                    scope: run.scope.clone(),
                    thread: run.thread.clone(),
                    input: item.id.clone(),
                };
                *unsettled = Some(ConsumeAttempt {
                    item,
                    key,
                    command,
                    in_handoff: false,
                });
            }

            // An admitted consume can commit before the caller receives its reply.
            // Resolve that same command before consulting the now-shorter FIFO.
            let attempt = unsettled.as_ref().expect("an input was selected");
            let pending = self.inner.revocations.pending(&attempt.key);
            let account = if let Some(credential) =
                pending.filter(|_| !self.inner.shutdown.is_cancelled())
            {
                match self.live_pending(run, &attempt.item, credential).await {
                    Ok(account) => account,
                    Err(error)
                        if !retry_cleanup(&error) && concurrency_retry_delay(&error).is_none() =>
                    {
                        None
                    }
                    Err(error) => return Err(error),
                }
            } else {
                None
            };
            let Some((account, sender)) = account else {
                self.dismiss(run, &attempt.key).await?;
                *unsettled = None;
                continue;
            };
            let writer = match self.detached_input_writer(&account, &run.scope).await {
                Ok(writer) => writer,
                Err(error)
                    if no_authority(&error)
                        || (!retry_cleanup(&error)
                            && concurrency_retry_delay(&error).is_none()) =>
                {
                    self.dismiss(run, &attempt.key).await?;
                    *unsettled = None;
                    continue;
                }
                Err(error) => return Err(error),
            };
            let reader = writer.auth().clone();
            run.owner.check()?;
            let (status, status_seq) = match engine
                .consume_chat_input(writer, attempt.command.clone())
                .await
            {
                Ok(content) => (content.value, content.receipt.seq()),
                Err(error) if unknown_commit(&error) => return Err(error),
                Err(PortError::Domain(DomainError::RevisionConflict { .. })) => {
                    *unsettled = None;
                    continue;
                }
                Err(PortError::Cancelled(_)) => {
                    self.dismiss(run, &attempt.key).await?;
                    *unsettled = None;
                    continue;
                }
                Err(error) if queue_row_changed(&error) => {
                    let list_through_seq = self.inner.revocations.pending_watermark();
                    let remaining = engine
                        .list_pending_chat_inputs(run.cleanup_context()?, run.thread.clone())
                        .await?;
                    let live_ids: BTreeSet<PendingInputId> =
                        remaining.iter().map(|item| item.id.clone()).collect();
                    self.inner.revocations.reconcile_thread_pending(
                        &run.scope,
                        &run.thread,
                        &live_ids,
                        list_through_seq,
                    );
                    if remaining
                        .first()
                        .is_some_and(|item| item.id == attempt.item.id)
                    {
                        self.dismiss(run, &attempt.key).await?;
                        *unsettled = None;
                        continue;
                    }
                    *unsettled = None;
                    continue;
                }
                Err(error)
                    if !retry_cleanup(&error) && concurrency_retry_delay(&error).is_none() =>
                {
                    // Dismiss a definitely rejected head-of-line item so it
                    // cannot livelock the thread's FIFO queue.
                    self.dismiss(run, &attempt.key).await?;
                    *unsettled = None;
                    continue;
                }
                Err(error) => return Err(error),
            };
            match status {
                ConsumedPending::BranchChanged { .. } => {
                    self.dismiss(run, &attempt.key).await?;
                }
                ConsumedPending::AlreadyConsumed => {
                    self.inner.revocations.finish_pending(&attempt.key);
                }
                ConsumedPending::Appended {
                    entry,
                    intervening_human,
                } => {
                    let mentions_agent = attempt.item.mentions_agent;
                    let attempt_key = attempt.key.clone();
                    run.auth.taint().merge(reader.taint());
                    run.stream.committed(
                        &entry,
                        None,
                        entry.thread_revision.as_ref(),
                        status_seq,
                    )?;
                    if !intervening_human
                        && (run.kind == ChatThreadKind::Personal || mentions_agent)
                    {
                        self.inner
                            .revocations
                            .mark_pending_appended_by_key(&attempt_key);
                        if let Some(current_attempt) = unsettled.as_mut() {
                            current_attempt.in_handoff = true;
                        }
                        let next = StartChatRun {
                            scope: run.scope.clone(),
                            thread: run.thread.clone(),
                            expected_leaf: entry.seq,
                            options: sender.options().clone(),
                        };
                        let follow = AccountContext::new(
                            account.auth().clone(),
                            cleanup_budget(&run.request),
                        );
                        let follow_deadline = deadline_from(follow.budget.remaining);
                        let next_context =
                            SpaceContext::new(reader, run.scope.clone(), follow.budget.clone())?;
                        match self.thread_at(next_context, &run.thread, entry.seq).await {
                            Ok(branch) => {
                                match self
                                    .launch(
                                        follow,
                                        next,
                                        branch.thread,
                                        Some(run),
                                        run_error.cloned(),
                                        Some((&attempt_key, &sender)),
                                        follow_deadline,
                                    )
                                    .await
                                {
                                    Ok(
                                        LaunchOutcome::Started(_)
                                        | LaunchOutcome::Draining(_)
                                        | LaunchOutcome::Cleared(_),
                                    ) => {
                                        self.inner.revocations.finish_pending(&attempt_key);
                                        *unsettled = None;
                                        return Ok(DrainOutcome::Settled);
                                    }
                                    Ok(LaunchOutcome::DrainingWithPredecessor(_)) => {
                                        self.inner.revocations.finish_pending(&attempt_key);
                                        *unsettled = None;
                                        return Ok(DrainOutcome::HandedOffUncertain);
                                    }
                                    Err(error)
                                        if !self.inner.shutdown.is_cancelled()
                                            && !sender.cancellation().is_cancelled()
                                            && (retry_cleanup(&error)
                                                || concurrency_retry_delay(&error).is_some()) =>
                                    {
                                        return Err(error);
                                    }
                                    _ => (),
                                }
                            }
                            Err(error)
                                if !self.inner.shutdown.is_cancelled()
                                    && !sender.cancellation().is_cancelled()
                                    && (retry_cleanup(&error)
                                        || concurrency_retry_delay(&error).is_some()) =>
                            {
                                return Err(error);
                            }
                            Err(_) => (),
                        }
                    }
                    self.inner.revocations.finish_pending(&attempt_key);
                }
            }
            *unsettled = None;
        }
        // Release the gate and try again under a fresh cleanup budget.
        Err(owner_unavailable())
    }

    pub(super) async fn dismiss(
        &self,
        run: &ActiveRun,
        key: &PendingCredentialKey,
    ) -> Result<(), PortError> {
        self.inner
            .registry
            .engine()
            .dismiss_chat_input(
                run.cleanup_context()?,
                DismissPending {
                    thread: run.thread.clone(),
                    input: key.input.clone(),
                },
            )
            .await?;
        self.inner.revocations.finish_pending(key);
        Ok(())
    }

    async fn live_pending(
        &self,
        run: &ActiveRun,
        item: &QueuedChatInput,
        credential: PendingCredential,
    ) -> Result<Option<(AccountContext, PendingCredential)>, PortError> {
        if credential.auth().principal() != &item.sender || credential.cancellation().is_cancelled()
        {
            return Ok(None);
        }
        let dl = DeadlineContext::from_budget(&CallBudget {
            cancellation: credential.cancellation().clone(),
            ..cleanup_budget(&run.request)
        });
        let account = match self
            .live_account(dl.account(credential.auth().clone())?)
            .await
        {
            Ok(account) => account,
            Err(error) if no_authority(&error) => return Ok(None),
            Err(error) => return Err(error),
        };
        let Some(grant) = account.auth().spaces().get(&run.scope.space_id) else {
            return Ok(None);
        };
        if !matches!(grant.role, SpaceRole::Owner | SpaceRole::Editor) {
            return Ok(None);
        }
        let space = match self
            .inner
            .registry
            .catalog()
            .space(dl.budget()?, run.scope.space_id.clone())
            .await
        {
            Ok(space) => space,
            Err(error) if no_authority(&error) => return Ok(None),
            Err(error) => return Err(error),
        };
        let fresh_account = dl.account(account.auth().clone())?;
        Ok((space.history == run.scope
            && space.space.lifecycle == SpaceLifecycle::Active
            && !credential.cancellation().is_cancelled())
        .then_some((fresh_account, credential)))
    }
}

fn queue_row_changed(error: &PortError) -> bool {
    matches!(error, PortError::Domain(DomainError::ResourceNotFound))
        || matches!(error, PortError::Domain(DomainError::ValidationFailed { diagnostic })
            if diagnostic.reason == ValidationReason::InvalidState)
}

fn no_authority(error: &PortError) -> bool {
    matches!(
        error,
        PortError::Cancelled(_)
            | PortError::Domain(
                DomainError::AuthenticationFailed
                    | DomainError::AccessDenied
                    | DomainError::ResourceNotFound
                    | DomainError::SpaceReadOnly
            )
    )
}

fn retry_handoff(error: &PortError) -> Option<PortError> {
    if concurrency_retry_delay(error).is_some() {
        return Some(error.clone());
    }
    let (PortError::Unavailable(failure)
    | PortError::DeadlineExceeded(failure)
    | PortError::Cancelled(failure)
    | PortError::Internal(failure)) = error
    else {
        return None;
    };
    if failure.effect() != CommitEffect::NotCommitted {
        return None;
    }
    // The input is already durable. The public retry resolves its same receipt
    // and may retry only the unclaimed run with the retained sender.
    Some(PortError::Unavailable(
        OperationalFailure::new(
            failure.diagnostic_ref(),
            CommitEffect::Unknown,
            RetryAdvice::RetrySameCommand,
            true,
        )
        .expect("the input has a durable receipt"),
    ))
}

fn after_append(error: PortError) -> PortError {
    retry_handoff(&error).unwrap_or(error)
}

pub(super) fn unknown_commit(error: &PortError) -> bool {
    matches!(error,
        PortError::Cancelled(failure) | PortError::DeadlineExceeded(failure)
        | PortError::Unavailable(failure) | PortError::Internal(failure)
        if failure.effect() == CommitEffect::Unknown)
}

pub(super) fn retry_cleanup(error: &PortError) -> bool {
    unknown_commit(error)
        || matches!(
            error,
            PortError::Unavailable(_) | PortError::DeadlineExceeded(_) | PortError::Internal(_)
        )
}

pub(super) fn concurrency_retry_delay(error: &PortError) -> Option<Duration> {
    match error {
        PortError::Domain(DomainError::RateLimited {
            budget: notarium_core::error::BudgetKind::Concurrency,
            retry_after_ms,
        }) => Some(Duration::from_millis(*retry_after_ms)),
        _ => None,
    }
}
