//! Bounded MCP tool idempotency deduplication journal.
use super::ControlService;
use crate::{
    error::invalid,
    store::{
        lease::OperationBudget,
        statements::{execute, rows},
        target::*,
    },
};
use notarium_core::{
    DomainError,
    auth::PrincipalKind,
    error::{CommitEffect, PortError, ValidationReason},
    ports::{control::*, *},
};

impl ControlService {
    pub async fn lookup_mcp_dedup(
        &self,
        ctx: AccountContext,
        key: McpDedupKey,
    ) -> Result<Option<McpDedupHit>, PortError> {
        validate_dedup_key(&key)?;
        let caller = key.caller.as_ref().map(|id| id.as_str());
        let budget = OperationBudget::new(ctx.budget.clone());
        let (mut rtx, auth, _) = self
            .open_revalidated_read_with_provider_scope(
                &budget,
                &ctx.budget.request,
                ctx.auth(),
                super::provider::selection::ProviderRevalidationScope::PrimaryOnly,
            )
            .await?;
        let fast = budget
            .run(
                async {
                    if !dedup_actor_allowed(&auth, &key.actor) {
                        return Err(DomainError::AccessDenied.into());
                    }
                    if auth.principal().as_str().len()
                        + key.actor.len()
                        + key.request_key.as_str().len()
                        > 2048
                    {
                        return Err(invalid(ValidationReason::InvalidLimit));
                    }
                    let row = rows!(
                        rtx.inner_mut(),
                        McpDedupRow,
                        fetch_optional,
                        "SELECT * FROM mcp_dedup WHERE owner=$1 AND actor=$2 AND request_key=$3",
                        "SELECT * FROM v1_control.mcp_dedup WHERE owner=$1 AND actor=$2 AND request_key=$3";
                        auth.principal().as_str(),
                        &key.actor,
                        key.request_key.as_str()
                    )?;
                    let Some(row) = row else {
                        return Ok(None);
                    };
                    if row.expires_at <= self.clock.now_ms()? {
                        return Ok(None);
                    }
                    if row.request_hash != key.request_hash.as_bytes()
                        || row.operation != key.operation
                    {
                        return Err(DomainError::IdempotencyKeyReused.into());
                    }
                    let needs_share =
                        row.state == "tentative" && row.owner_call.as_deref() != caller;
                    let effect: AgentEffect = serde_json::from_value(serde_json::Value::String(
                        row.effect,
                    ))
                    .map_err(|_| invalid(ValidationReason::InvalidState))?;
                    Ok(Some((
                        needs_share,
                        McpDedupHit {
                            operation: row.operation,
                            safe_result: row.safe_result,
                            effect,
                            replayed: true,
                        },
                    )))
                },
                CommitEffect::NotCommitted,
            )
            .await?;
        budget
            .run(rtx.rollback(), CommitEffect::NotCommitted)
            .await?;
        let Some((needs_share, hit)) = fast else {
            return Ok(None);
        };
        if !needs_share {
            return Ok(Some(hit));
        }
        // Promoting another caller's `tentative` plan to `shared` is a durable
        // Control mutation that disables abort cleanup; enforce BranchTaint write fence.
        if auth.taint().is_tainted() {
            return Err(DomainError::CrossSpaceTainted.into());
        }
        // Promote another caller's tentative plan to `shared` before returning it,
        // so the original creator cannot abort a plan that a concurrent caller adopted.
        let keeper = self
            .precheck_keeper_catalog(ctx.auth(), &budget, &ctx.budget.request)
            .await?;
        let mut tx = self.store.write(budget.clone()).await?;
        let mut mutated = false;
        let shared = match budget
            .run(
                async {
                    let auth = self
                        .revalidate_with_keeper_scope(
                            tx.inner_mut(),
                            ctx.auth(),
                            keeper.as_ref(),
                            super::provider::selection::ProviderRevalidationScope::PrimaryOnly,
                        )
                        .await?;
                    if !dedup_actor_allowed(&auth, &key.actor) {
                        return Err(DomainError::AccessDenied.into());
                    }
                    let owner = auth.principal().as_str();
                    let row = rows!(
                        tx.inner_mut(),
                        McpDedupRow,
                        fetch_optional,
                        "SELECT * FROM mcp_dedup WHERE owner=$1 AND actor=$2 AND request_key=$3",
                        "SELECT * FROM v1_control.mcp_dedup WHERE owner=$1 AND actor=$2 AND request_key=$3 FOR UPDATE";
                        owner,
                        &key.actor,
                        key.request_key.as_str()
                    )?;
                    let Some(row) = row else {
                        return Ok(None);
                    };
                    if row.expires_at <= self.clock.now_ms()? {
                        return Ok(None);
                    }
                    if row.request_hash != key.request_hash.as_bytes()
                        || row.operation != key.operation
                    {
                        return Err(DomainError::IdempotencyKeyReused.into());
                    }
                    if row.state == "tentative" && row.owner_call.as_deref() != caller {
                        if auth.taint().is_tainted() {
                            return Err(DomainError::CrossSpaceTainted.into());
                        }
                        execute!(
                            tx.inner_mut(),
                            "UPDATE mcp_dedup SET state='shared', owner_call=NULL WHERE owner=$1 AND actor=$2 AND request_key=$3 AND state='tentative'",
                            "UPDATE v1_control.mcp_dedup SET state='shared', owner_call=NULL WHERE owner=$1 AND actor=$2 AND request_key=$3 AND state='tentative'";
                            owner,
                            &key.actor,
                            key.request_key.as_str()
                        )?;
                        mutated = true;
                    }
                    let effect: AgentEffect = serde_json::from_value(serde_json::Value::String(
                        row.effect,
                    ))
                    .map_err(|_| invalid(ValidationReason::InvalidState))?;
                    Ok(Some(McpDedupHit {
                        operation: row.operation,
                        safe_result: row.safe_result,
                        effect,
                        replayed: true,
                    }))
                },
                CommitEffect::NotCommitted,
            )
            .await
        {
            Ok(shared) => shared,
            Err(err) => {
                budget.rollback_tx(tx).await;
                return Err(err);
            }
        };
        if mutated {
            budget.commit_tx(tx).await?;
        } else {
            budget.rollback_tx(tx).await;
        }
        Ok(shared)
    }

    pub async fn record_mcp_dedup(
        &self,
        ctx: AccountContext,
        record: McpDedupRecord,
    ) -> Result<McpDedupHit, PortError> {
        validate_dedup_key(&record.key)?;
        if record.tentative && record.key.caller.is_none() {
            return Err(invalid(ValidationReason::InvalidState));
        }
        if record.safe_result.len() > 65536
            || record.safe_result.contains('\0')
            || record.ttl_ms == 0
            || record.ttl_ms > 7 * 86_400_000
        {
            return Err(invalid(ValidationReason::InvalidLimit));
        }
        notarium_core::ports::mcp_journal::validate_mcp_journal_for_owner(
            ctx.auth().principal().as_str(),
            &record.key.operation,
            &record.safe_result,
        )?;
        let effect = match serde_json::to_value(record.effect)
            .map_err(|_| invalid(ValidationReason::InvalidState))?
        {
            serde_json::Value::String(s) => s,
            _ => return Err(invalid(ValidationReason::InvalidState)),
        };
        let budget = OperationBudget::new(ctx.budget.clone());
        let keeper = self
            .precheck_keeper_catalog(ctx.auth(), &budget, &ctx.budget.request)
            .await?;
        let mut tx = self.store.write(budget.clone()).await?;
        let caller = record.key.caller.as_ref().map(|id| id.as_str());
        let mut mutated = false;
        let hit = budget
            .run(
                async {
                    let auth = self
                        .revalidate_with_keeper_scope(
                            tx.inner_mut(),
                            ctx.auth(),
                            keeper.as_ref(),
                            super::provider::selection::ProviderRevalidationScope::PrimaryOnly,
                        )
                        .await?;
                    if !dedup_actor_allowed(&auth, &record.key.actor) {
                        return Err(DomainError::AccessDenied.into());
                    }
                    if auth.taint().is_tainted() {
                        return Err(DomainError::CrossSpaceTainted.into());
                    }
                    if auth.bearer_scope() == Some(BearerScope::Read)
                        && record.effect == AgentEffect::Write
                    {
                        return Err(DomainError::SpaceReadOnly.into());
                    }
                    let owner = auth.principal().as_str();
                    if owner.len()
                        + record.key.actor.len()
                        + record.key.request_key.as_str().len()
                        > 2048
                    {
                        return Err(invalid(ValidationReason::InvalidLimit));
                    }
                    let now = self.clock.now_ms()?;
                    let expires_at = now
                        .checked_add(record.ttl_ms as i64)
                        .ok_or_else(|| invalid(ValidationReason::InvalidTimestamp))?;
                    let state = if record.tentative {
                        "tentative"
                    } else {
                        "committed"
                    };
                    let owner_call = if record.tentative {
                        record.key.caller.as_ref().map(|id| id.to_string())
                    } else {
                        None
                    };
                    let raw_row = McpDedupRow {
                        owner: owner.to_owned(),
                        actor: record.key.actor.clone(),
                        request_key: record.key.request_key.to_string(),
                        request_hash: record.key.request_hash.as_bytes().to_vec(),
                        operation: record.key.operation.clone(),
                        safe_result: record.safe_result.clone(),
                        effect: effect.clone(),
                        expires_at,
                        state: state.to_owned(),
                        owner_call,
                    };
                    TargetRecord::from(raw_row.clone()).validate()?;
                    for _ in 0..3 {
                        let existing = rows!(
                            tx.inner_mut(),
                            McpDedupRow,
                            fetch_optional,
                            "SELECT * FROM mcp_dedup WHERE owner=$1 AND actor=$2 AND request_key=$3",
                            "SELECT * FROM v1_control.mcp_dedup WHERE owner=$1 AND actor=$2 AND request_key=$3 FOR UPDATE";
                            owner,
                            &record.key.actor,
                            record.key.request_key.as_str()
                        )?;
                        if let Some(existing) = existing {
                            if existing.expires_at > now {
                                if existing.request_hash != record.key.request_hash.as_bytes()
                                    || existing.operation != record.key.operation
                                {
                                    return Err(DomainError::IdempotencyKeyReused.into());
                                }
                                if !record.tentative && existing.state != "committed" {
                                    execute!(
                                        tx.inner_mut(),
                                        "UPDATE mcp_dedup SET state='committed', owner_call=NULL WHERE owner=$1 AND actor=$2 AND request_key=$3 AND state IN ('tentative','shared')",
                                        "UPDATE v1_control.mcp_dedup SET state='committed', owner_call=NULL WHERE owner=$1 AND actor=$2 AND request_key=$3 AND state IN ('tentative','shared')";
                                        owner,
                                        &record.key.actor,
                                        record.key.request_key.as_str()
                                    )?;
                                    mutated = true;
                                } else if existing.state == "tentative"
                                    && existing.owner_call.as_deref() != caller
                                {
                                    execute!(
                                        tx.inner_mut(),
                                        "UPDATE mcp_dedup SET state='shared', owner_call=NULL WHERE owner=$1 AND actor=$2 AND request_key=$3 AND state='tentative'",
                                        "UPDATE v1_control.mcp_dedup SET state='shared', owner_call=NULL WHERE owner=$1 AND actor=$2 AND request_key=$3 AND state='tentative'";
                                        owner,
                                        &record.key.actor,
                                        record.key.request_key.as_str()
                                    )?;
                                    mutated = true;
                                }
                                let effect: AgentEffect = serde_json::from_value(
                                    serde_json::Value::String(existing.effect),
                                )
                                .map_err(|_| invalid(ValidationReason::InvalidState))?;
                                return Ok(McpDedupHit {
                                    operation: existing.operation,
                                    safe_result: existing.safe_result,
                                    effect,
                                    replayed: true,
                                });
                            }
                            execute!(
                                tx.inner_mut(),
                                "DELETE FROM mcp_dedup WHERE owner=$1 AND actor=$2 AND request_key=$3",
                                "DELETE FROM v1_control.mcp_dedup WHERE owner=$1 AND actor=$2 AND request_key=$3";
                                owner,
                                &record.key.actor,
                                record.key.request_key.as_str()
                            )?;
                            mutated = true;
                        }
                        let inserted = execute!(
                            tx.inner_mut(),
                            "INSERT INTO mcp_dedup(owner,actor,request_key,request_hash,operation,safe_result,effect,expires_at,state,owner_call) VALUES($1,$2,$3,$4,$5,$6,$7,$8,$9,$10) ON CONFLICT(owner,actor,request_key) DO NOTHING",
                            "INSERT INTO v1_control.mcp_dedup(owner,actor,request_key,request_hash,operation,safe_result,effect,expires_at,state,owner_call) VALUES($1,$2,$3,$4,$5,$6,$7,$8,$9,$10) ON CONFLICT(owner,actor,request_key) DO NOTHING";
                            &raw_row.owner,
                            &raw_row.actor,
                            &raw_row.request_key,
                            &raw_row.request_hash,
                            &raw_row.operation,
                            &raw_row.safe_result,
                            &raw_row.effect,
                            raw_row.expires_at,
                            &raw_row.state,
                            raw_row.owner_call.as_deref()
                        )?;
                        if inserted > 0 {
                            mutated = true;
                            return Ok(McpDedupHit {
                                operation: raw_row.operation,
                                safe_result: raw_row.safe_result,
                                effect: record.effect,
                                replayed: false,
                            });
                        }
                    }
                    let digest = notarium_core::ids::ContentDigest::from_bytes(
                        *blake3::hash(b"mcp_dedup concurrent write contention").as_bytes(),
                    );
                    Err(PortError::Unavailable(
                        notarium_core::error::OperationalFailure::new(
                            digest,
                            CommitEffect::NotCommitted,
                            notarium_core::error::RetryAdvice::RetrySameCommand,
                            true,
                        )
                        .expect("retryable operational failure is valid"),
                    ))
                },
                CommitEffect::NotCommitted,
            )
            .await;
        let hit = match hit {
            Ok(hit) => hit,
            Err(err) => {
                budget.rollback_tx(tx).await;
                return Err(err);
            }
        };
        if mutated {
            budget.commit_tx(tx).await?;
        } else {
            budget.rollback_tx(tx).await;
        }
        Ok(hit)
    }

    pub async fn abort_tentative_mcp_dedup(
        &self,
        ctx: MaintenanceContext,
        owner: notarium_core::ids::PrincipalId,
        actor: String,
        keys: Vec<notarium_core::ids::CommandKey>,
        owner_call: notarium_core::ids::RequestId,
    ) -> Result<(), PortError> {
        ctx.authority.require(ServicePurpose::Telemetry)?;
        if keys.is_empty() {
            return Ok(());
        }
        if actor.is_empty() || actor.len() > 512 || actor.contains('\0') || keys.len() > 256 {
            return Err(invalid(ValidationReason::InvalidLimit));
        }
        let budget = OperationBudget::new(ctx.budget);
        let mut tx = self.store.write(budget.clone()).await?;
        let deleted = match budget
            .run(
                async {
                    let mut deleted = 0u64;
                    for key in &keys {
                        deleted += execute!(
                            tx.inner_mut(),
                            "DELETE FROM mcp_dedup WHERE owner=$1 AND actor=$2 AND request_key=$3 AND state='tentative' AND owner_call=$4",
                            "DELETE FROM v1_control.mcp_dedup WHERE owner=$1 AND actor=$2 AND request_key=$3 AND state='tentative' AND owner_call=$4";
                            owner.as_str(),
                            &actor,
                            key.as_str(),
                            owner_call.as_str()
                        )?;
                    }
                    Ok::<_, PortError>(deleted)
                },
                CommitEffect::NotCommitted,
            )
            .await
        {
            Ok(deleted) => deleted,
            Err(err) => {
                budget.rollback_tx(tx).await;
                return Err(err);
            }
        };
        if deleted > 0 {
            budget.commit_tx(tx).await?;
        } else {
            budget.rollback_tx(tx).await;
        }
        Ok(())
    }
}

fn expected_dedup_actor(auth: &notarium_core::auth::EngineAuthContext) -> &str {
    match auth.kind() {
        PrincipalKind::AgentRun(run) | PrincipalKind::Keeper(run) => run.as_str(),
        _ => auth.grant().as_str(),
    }
}

fn dedup_actor_allowed(auth: &notarium_core::auth::EngineAuthContext, actor: &str) -> bool {
    actor == expected_dedup_actor(auth)
        || (matches!(auth.kind(), PrincipalKind::DirectHuman)
            && auth.human_management()
            && actor == auth.principal().as_str())
}

fn validate_dedup_key(key: &McpDedupKey) -> Result<(), PortError> {
    if key.actor.is_empty()
        || key.actor.len() > 512
        || key.actor.contains('\0')
        || key.operation.is_empty()
        || key.operation.len() > 128
        || key.operation.contains('\0')
    {
        return Err(invalid(ValidationReason::InvalidQuery));
    }
    Ok(())
}
