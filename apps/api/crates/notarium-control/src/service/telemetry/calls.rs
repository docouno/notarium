use super::*;

impl ControlService {
    pub async fn begin_agent_call(
        &self,
        ctx: AccountContext,
        request: BeginAgentCall,
    ) -> Result<(), PortError> {
        signed(request.input_bytes)?;
        let fingerprint = hash(&(1, ctx.auth().principal(), ctx.auth().grant(), &request))?;
        let budget = OperationBudget::new(ctx.budget.clone());
        let keeper = self
            .precheck_keeper_catalog(ctx.auth(), &budget, &ctx.budget.request)
            .await?;
        let mut tx = self.store.write(budget.clone()).await?;
        let wrote = match budget.run(async{
            let provider_scope = if request.episode.is_some() {
                super::super::provider::selection::ProviderRevalidationScope::All
            } else {
                super::super::provider::selection::ProviderRevalidationScope::PrimaryOnly
            };
            let auth=self.revalidate_with_keeper_scope(tx.inner_mut(),ctx.auth(),keeper.as_ref(),provider_scope).await?;
            let existing=rows!(tx.inner_mut(),AgentCallsRow,fetch_optional,"SELECT * FROM agent_calls WHERE call_id=$1","SELECT * FROM v1_control.agent_calls WHERE call_id=$1 FOR UPDATE";request.call.as_str())?;
            if let Some(existing)=existing {
                if existing.owner_id!=auth.principal().as_str() || existing.fingerprint!=fingerprint.as_bytes(){return Err(DomainError::IdempotencyKeyReused.into());}return Ok(false);
            }
            if let Some(id) = &request.episode {
                let owner_row = user_read(tx.inner_mut(), auth.principal().as_str()).await?;
                let row =
                    super::super::episodes::episode(tx.inner_mut(), auth.principal(), id).await?;
                let project = super::super::episodes::stored_project_ref(&row)?;
                if !super::super::episodes::episode_visible_to_narrowed(
                    &auth,
                    owner_row.personal_space_id.as_deref(),
                    project.as_ref(),
                    row.name.as_deref(),
                    Some(id),
                ) {
                    return Err(DomainError::ResourceNotFound.into());
                }
            }
            let agent=match auth.kind(){PrincipalKind::AgentRun(run)|PrincipalKind::Keeper(run)=>Some(run.to_string()),_=>None};
            let raw_row = AgentCallsRow {
                call_id: request.call.to_string(),
                owner_id: auth.principal().to_string(),
                principal: auth.principal().to_string(),
                agent,
                transport: label(&request.transport)?,
                request_id: request.request.to_string(),
                episode_id: request.episode.as_ref().map(ToString::to_string),
                tool: label(&request.operation)?,
                effect: label(&request.effect)?,
                domain: "control".into(),
                started_at: self.clock.now_ms()?,
                finished_at: None,
                duration_ms: None,
                outcome: None,
                reason: None,
                input_bytes: signed(request.input_bytes)?,
                output_bytes: None,
                summaries: "null".into(),
                fingerprint: fingerprint.as_bytes().to_vec(),
                projection_version: 1,
                redacted: 1,
                truncated: 0,
                detail_capture_failed: 0,
            };
            TargetRecord::from(raw_row.clone()).validate()?;
            let inserted = execute!(
                tx.inner_mut(),
                "INSERT INTO agent_calls(call_id,owner_id,principal,agent,transport,request_id,episode_id,tool,effect,domain,started_at,finished_at,duration_ms,outcome,reason,input_bytes,output_bytes,summaries,fingerprint,projection_version,redacted,truncated,detail_capture_failed) VALUES($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12,$13,$14,$15,$16,$17,$18,$19,$20,$21,$22,$23) ON CONFLICT(call_id) DO NOTHING",
                "INSERT INTO v1_control.agent_calls(call_id,owner_id,principal,agent,transport,request_id,episode_id,tool,effect,domain,started_at,finished_at,duration_ms,outcome,reason,input_bytes,output_bytes,summaries,fingerprint,projection_version,redacted,truncated,detail_capture_failed) VALUES($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12,$13,$14,$15,$16,$17,$18,$19,$20,$21,$22,$23) ON CONFLICT(call_id) DO NOTHING";
                &raw_row.call_id,
                &raw_row.owner_id,
                &raw_row.principal,
                &raw_row.agent,
                &raw_row.transport,
                &raw_row.request_id,
                &raw_row.episode_id,
                &raw_row.tool,
                &raw_row.effect,
                &raw_row.domain,
                raw_row.started_at,
                raw_row.finished_at,
                raw_row.duration_ms,
                &raw_row.outcome,
                &raw_row.reason,
                raw_row.input_bytes,
                raw_row.output_bytes,
                &raw_row.summaries,
                &raw_row.fingerprint,
                raw_row.projection_version,
                raw_row.redacted,
                raw_row.truncated,
                raw_row.detail_capture_failed
            )?;
            if inserted == 0 {
                let raced = rows!(
                    tx.inner_mut(),
                    AgentCallsRow,
                    fetch_optional,
                    "SELECT * FROM agent_calls WHERE call_id=$1",
                    "SELECT * FROM v1_control.agent_calls WHERE call_id=$1";
                    request.call.as_str()
                )?
                .ok_or_else(|| invalid(ValidationReason::InvalidState))?;
                if raced.owner_id != auth.principal().as_str()
                    || raced.fingerprint != fingerprint.as_bytes()
                {
                    return Err(DomainError::IdempotencyKeyReused.into());
                }
                return Ok(false);
            }
            Ok(true)
        },CommitEffect::NotCommitted).await {
            Ok(wrote) => wrote,
            Err(err) => {
                budget.rollback_tx(tx).await;
                return Err(err);
            }
        };
        if wrote {
            budget.commit_tx(tx).await
        } else {
            budget.rollback_tx(tx).await;
            Ok(())
        }
    }
    async fn finish_agent_call_tx(
        &self,
        tx: &mut Transaction,
        request: &FinishAgentCall,
    ) -> Result<bool, PortError> {
        signed(request.output_bytes)?;
        if request.outcome == AgentOutcome::Succeeded && request.failure.is_some() {
            return Err(invalid(ValidationReason::InvalidState));
        }
        let encoded = request.detail.as_ref().map(detail).transpose()?;
        let fingerprint = hash(&(1, request))?;
        let config = configuration(tx, false).await?;
        let row = rows!(
            tx,
            AgentCallsRow,
            fetch_optional,
            "SELECT * FROM agent_calls WHERE call_id=$1",
            "SELECT * FROM v1_control.agent_calls WHERE call_id=$1 FOR UPDATE";
            request.call.as_str()
        )?
        .ok_or(DomainError::ResourceNotFound)?;
        if row.finished_at.is_some() {
            if parse::<Option<ContentDigest>>(&row.summaries)? != Some(fingerprint) {
                return Err(DomainError::IdempotencyKeyReused.into());
            }
            return Ok(false);
        }
        let raw_now = self.clock.now_ms()?;
        let finished_at = raw_now.max(row.started_at);
        let duration = finished_at - row.started_at;
        let reason = request.failure.as_ref().map(label).transpose()?;
        let outcome = label(&request.outcome)?;
        let summary = json(&fingerprint)?;
        execute!(
            tx,
            "UPDATE agent_calls SET finished_at=$1,duration_ms=$2,outcome=$3,reason=$4,output_bytes=$5,summaries=$6 WHERE call_id=$7",
            "UPDATE v1_control.agent_calls SET finished_at=$1,duration_ms=$2,outcome=$3,reason=$4,output_bytes=$5,summaries=$6 WHERE call_id=$7";
            finished_at,
            duration,
            outcome,
            reason,
            signed(request.output_bytes)?,
            summary,
            request.call.as_str()
        )?;
        if config.detailed_enabled == 1
            && let Some(payload) = encoded
        {
            let expires = raw_now
                .checked_add(config.detailed_retention_days * DAY)
                .ok_or_else(|| invalid(ValidationReason::InvalidTimestamp))?;
            let record = TargetRecord::from(AgentCallDetailsRow {
                call_id: request.call.to_string(),
                payload,
                created_at: raw_now,
                expires_at: expires,
            });
            record.validate()?;
            record.insert(tx).await?;
        }
        Ok(true)
    }

    async fn insert_agent_retrieval_tx(
        &self,
        tx: &mut Transaction,
        auth: &notarium_core::auth::EngineAuthContext,
        request: &AgentRetrieval,
        fingerprint: ContentDigest,
    ) -> Result<bool, PortError> {
        if let Some(row) = rows!(
            tx,
            AgentRetrievalsRow,
            fetch_optional,
            "SELECT * FROM agent_retrievals WHERE retrieval_id=$1",
            "SELECT * FROM v1_control.agent_retrievals WHERE retrieval_id=$1 FOR UPDATE";
            request.id.as_str()
        )? {
            if row.owner_id != auth.principal().as_str()
                || parse::<ContentDigest>(&row.filters)? != fingerprint
            {
                return Err(DomainError::IdempotencyKeyReused.into());
            }
            return Ok(false);
        }
        if let Some(call) = &request.call {
            let owner = rows!(
                tx,
                (String,),
                fetch_optional,
                "SELECT owner_id FROM agent_calls WHERE call_id=$1",
                "SELECT owner_id FROM v1_control.agent_calls WHERE call_id=$1 FOR SHARE";
                call.as_str()
            )?
            .ok_or(DomainError::ResourceNotFound)?;
            if owner.0 != auth.principal().as_str() {
                return Err(DomainError::ResourceNotFound.into());
            }
        }
        let agent = match auth.kind() {
            PrincipalKind::AgentRun(run) | PrincipalKind::Keeper(run) => Some(run.to_string()),
            _ => None,
        };
        let raw_row = AgentRetrievalsRow {
            retrieval_id: request.id.to_string(),
            owner_id: auth.principal().to_string(),
            principal: auth.principal().to_string(),
            agent,
            call_id: request.call.as_ref().map(ToString::to_string),
            tool: "search".into(),
            query_summary: json(&request.kind)?,
            filters: json(&fingerprint)?,
            hit_refs: json(&request.hits)?,
            result_count: i64::from(request.result_count),
            top_score: request.top_score,
            created_at: self.clock.now_ms()?,
        };
        TargetRecord::from(raw_row.clone()).validate()?;
        let inserted = execute!(
            tx,
            "INSERT INTO agent_retrievals(retrieval_id,owner_id,principal,agent,call_id,tool,query_summary,filters,hit_refs,result_count,top_score,created_at) VALUES($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12) ON CONFLICT(retrieval_id) DO NOTHING",
            "INSERT INTO v1_control.agent_retrievals(retrieval_id,owner_id,principal,agent,call_id,tool,query_summary,filters,hit_refs,result_count,top_score,created_at) VALUES($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12) ON CONFLICT(retrieval_id) DO NOTHING";
            &raw_row.retrieval_id,
            &raw_row.owner_id,
            &raw_row.principal,
            &raw_row.agent,
            &raw_row.call_id,
            &raw_row.tool,
            &raw_row.query_summary,
            &raw_row.filters,
            &raw_row.hit_refs,
            raw_row.result_count,
            raw_row.top_score,
            raw_row.created_at
        )?;
        if inserted == 0 {
            let raced = rows!(
                tx,
                AgentRetrievalsRow,
                fetch_optional,
                "SELECT * FROM agent_retrievals WHERE retrieval_id=$1",
                "SELECT * FROM v1_control.agent_retrievals WHERE retrieval_id=$1";
                request.id.as_str()
            )?
            .ok_or_else(|| invalid(ValidationReason::InvalidState))?;
            if raced.owner_id != auth.principal().as_str()
                || parse::<ContentDigest>(&raced.filters)? != fingerprint
            {
                return Err(DomainError::IdempotencyKeyReused.into());
            }
            return Ok(false);
        }
        Ok(true)
    }

    pub async fn finish_agent_call(
        &self,
        ctx: MaintenanceContext,
        request: FinishAgentCall,
    ) -> Result<(), PortError> {
        ctx.authority.require(ServicePurpose::Telemetry)?;
        signed(request.output_bytes)?;
        if request.outcome == AgentOutcome::Succeeded && request.failure.is_some() {
            return Err(invalid(ValidationReason::InvalidState));
        }
        let budget = OperationBudget::new(ctx.budget);
        let mut tx = self.store.write(budget.clone()).await?;
        let wrote = match budget
            .run(
                self.finish_agent_call_tx(tx.inner_mut(), &request),
                CommitEffect::NotCommitted,
            )
            .await
        {
            Ok(wrote) => wrote,
            Err(err) => {
                budget.rollback_tx(tx).await;
                return Err(err);
            }
        };
        if wrote {
            budget.commit_tx(tx).await
        } else {
            budget.rollback_tx(tx).await;
            Ok(())
        }
    }

    pub async fn finish_external_agent_call(
        &self,
        account: AccountContext,
        maintenance: MaintenanceContext,
        request: FinishExternalAgentCall,
    ) -> Result<Result<(), PortError>, PortError> {
        maintenance.authority.require(ServicePurpose::Telemetry)?;
        let budget = OperationBudget::new(maintenance.budget);
        // Only a successful delivery needs the caller to stay live. The independent
        // audit budget also bounds admission and survives an existing rejection.
        let delivery =
            if request.finish.outcome == AgentOutcome::Succeeded || request.retrieval.is_some() {
                OperationBudget::new(account.budget.clone())
            } else {
                budget.clone()
            };
        signed(request.finish.output_bytes)?;
        if request.finish.outcome == AgentOutcome::Succeeded && request.finish.failure.is_some() {
            return Err(invalid(ValidationReason::InvalidState));
        }
        if let Some(retrieval) = &request.retrieval
            && (retrieval.hits.len() > 200
                || retrieval.hits.len() > retrieval.result_count as usize
                || retrieval.top_score.is_some_and(|v| !v.is_finite()))
        {
            return Err(invalid(ValidationReason::InvalidLimit));
        }
        let retrieval_fingerprint = request
            .retrieval
            .as_ref()
            .map(|r| hash(&(1, account.auth().principal(), account.auth().grant(), r)))
            .transpose()?;
        let mut tx = delivery
            .run(self.store.write(budget.clone()), CommitEffect::NotCommitted)
            .await?;
        let prepare = budget.run(
            async {
                let reval = match self
                    .revalidate_with_keeper(tx.inner_mut(), account.auth(), None)
                    .await
                {
                    Ok(fresh) => account
                        .auth()
                        .check_external_read_not_narrowed(&fresh)
                        .and_then(|()| {
                            account.auth().check_external_not_narrowed(
                                &fresh,
                                request.check_writes,
                                request.check_ability_writes,
                            )
                        })
                        .and_then(|()| {
                            if request.require_write_bearer
                                && matches!(
                                    fresh.kind(),
                                    PrincipalKind::Pat | PrincipalKind::OAuth { .. }
                                )
                                && fresh.bearer_scope() != Some(BearerScope::Write)
                            {
                                Err(DomainError::AccessDenied)
                            } else {
                                Ok(fresh)
                            }
                        })
                        .map_err(PortError::from),
                    Err(err) => Err(err),
                };
                match reval {
                    Ok(fresh) => {
                        let mut wrote = false;
                        if let (Some(retrieval), Some(fp)) =
                            (&request.retrieval, retrieval_fingerprint)
                        {
                            match self
                                .insert_agent_retrieval_tx(tx.inner_mut(), &fresh, retrieval, fp)
                                .await
                            {
                                Ok(inserted) => wrote |= inserted,
                                Err(err) => {
                                    if let PortError::Domain(domain) = &err {
                                        let failure = if matches!(
                                            domain,
                                            DomainError::IdempotencyKeyReused
                                                | DomainError::RevisionConflict { .. }
                                                | DomainError::ControlRevisionConflict { .. }
                                                | DomainError::PathConflict { .. }
                                        ) {
                                            AgentFailure::Conflict
                                        } else if matches!(
                                            domain,
                                            DomainError::ValidationFailed { .. }
                                        ) {
                                            AgentFailure::InvalidRequest
                                        } else {
                                            AgentFailure::Denied
                                        };
                                        let failed_finish = FinishAgentCall {
                                            call: request.finish.call.clone(),
                                            outcome: AgentOutcome::Failed,
                                            failure: Some(failure),
                                            output_bytes: 0,
                                            detail: None,
                                        };
                                        wrote |= self
                                            .finish_agent_call_tx(tx.inner_mut(), &failed_finish)
                                            .await?;
                                        return Ok((Err(err), wrote));
                                    }
                                    return Err(err);
                                }
                            }
                        }
                        wrote |= self
                            .finish_agent_call_tx(tx.inner_mut(), &request.finish)
                            .await?;
                        Ok((Ok(()), wrote))
                    }
                    Err(rev_err @ PortError::Domain(_)) => {
                        let rejected_finish = FinishAgentCall {
                            call: request.finish.call.clone(),
                            outcome: request.rejected_outcome.0,
                            failure: request.rejected_outcome.1,
                            output_bytes: 0,
                            detail: None,
                        };
                        let wrote = self
                            .finish_agent_call_tx(tx.inner_mut(), &rejected_finish)
                            .await?;
                        Ok((Err(rev_err), wrote))
                    }
                    Err(op_err) => Err(op_err),
                }
            },
            CommitEffect::NotCommitted,
        );
        match delivery.run(prepare, CommitEffect::NotCommitted).await {
            Ok((outcome, wrote)) => {
                // This is the delivery decision. No caller cancellation after this
                // point can separate a committed retrieval from its success audit.
                if outcome.is_ok()
                    && let Err(error) = delivery.check(CommitEffect::NotCommitted)
                {
                    budget.rollback_tx(tx).await;
                    return Err(error);
                }
                if wrote {
                    budget.commit_tx(tx).await?;
                } else {
                    budget.rollback_tx(tx).await;
                }
                Ok(outcome)
            }
            Err(err) => {
                budget.rollback_tx(tx).await;
                Err(err)
            }
        }
    }

    pub async fn record_agent_retrieval(
        &self,
        ctx: AccountContext,
        request: AgentRetrieval,
    ) -> Result<(), PortError> {
        if request.hits.len() > 200
            || request.hits.len() > request.result_count as usize
            || request.top_score.is_some_and(|v| !v.is_finite())
        {
            return Err(invalid(ValidationReason::InvalidLimit));
        }
        let fingerprint = hash(&(1, ctx.auth().principal(), ctx.auth().grant(), &request))?;
        let budget = OperationBudget::new(ctx.budget.clone());
        let keeper = self
            .precheck_keeper_catalog(ctx.auth(), &budget, &ctx.budget.request)
            .await?;
        let mut tx = self.store.write(budget.clone()).await?;
        let wrote = match budget
            .run(
                async {
                    let provider_scope = if ctx.auth().is_external_principal() {
                        super::super::provider::selection::ProviderRevalidationScope::All
                    } else {
                        super::super::provider::selection::ProviderRevalidationScope::PrimaryOnly
                    };
                    let auth = self
                        .revalidate_with_keeper_scope(
                            tx.inner_mut(),
                            ctx.auth(),
                            keeper.as_ref(),
                            provider_scope,
                        )
                        .await?;
                    if ctx.auth().is_external_principal() {
                        ctx.auth().check_external_read_not_narrowed(&auth)?;
                    }
                    self.insert_agent_retrieval_tx(tx.inner_mut(), &auth, &request, fingerprint)
                        .await
                },
                CommitEffect::NotCommitted,
            )
            .await
        {
            Ok(wrote) => wrote,
            Err(err) => {
                budget.rollback_tx(tx).await;
                return Err(err);
            }
        };
        if wrote {
            budget.commit_tx(tx).await
        } else {
            budget.rollback_tx(tx).await;
            Ok(())
        }
    }
}
