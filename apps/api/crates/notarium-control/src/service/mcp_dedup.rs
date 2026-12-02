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
        let budget = OperationBudget::new(ctx.budget.clone());
        let (mut rtx, auth) = self
            .open_revalidated_read(&budget, &ctx.budget.request, ctx.auth())
            .await?;
        let hit = budget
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
            .await?;
        budget
            .run(rtx.rollback(), CommitEffect::NotCommitted)
            .await?;
        Ok(hit)
    }

    pub async fn record_mcp_dedup(
        &self,
        ctx: AccountContext,
        record: McpDedupRecord,
    ) -> Result<McpDedupHit, PortError> {
        validate_dedup_key(&record.key)?;
        if ctx.auth().taint().is_tainted() {
            return Err(DomainError::CrossSpaceTainted.into());
        }
        if record.safe_result.len() > 65536
            || record.safe_result.contains('\0')
            || record.ttl_ms == 0
            || record.ttl_ms > 7 * 86_400_000
        {
            return Err(invalid(ValidationReason::InvalidLimit));
        }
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
        let hit = budget
            .run(
                async {
                    let auth = self
                        .revalidate_with_keeper(tx.inner_mut(), ctx.auth(), keeper.as_ref())
                        .await?;
                    if auth.taint().is_tainted() {
                        return Err(DomainError::CrossSpaceTainted.into());
                    }
                    if !dedup_actor_allowed(&auth, &record.key.actor) {
                        return Err(DomainError::AccessDenied.into());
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
                    }
                    let raw_row = McpDedupRow {
                        owner: owner.to_owned(),
                        actor: record.key.actor.clone(),
                        request_key: record.key.request_key.to_string(),
                        request_hash: record.key.request_hash.as_bytes().to_vec(),
                        operation: record.key.operation.clone(),
                        safe_result: record.safe_result,
                        effect,
                        expires_at,
                    };
                    TargetRecord::from(raw_row.clone()).validate()?;
                    let inserted = execute!(
                        tx.inner_mut(),
                        "INSERT INTO mcp_dedup(owner,actor,request_key,request_hash,operation,safe_result,effect,expires_at) VALUES($1,$2,$3,$4,$5,$6,$7,$8) ON CONFLICT(owner,actor,request_key) DO NOTHING",
                        "INSERT INTO v1_control.mcp_dedup(owner,actor,request_key,request_hash,operation,safe_result,effect,expires_at) VALUES($1,$2,$3,$4,$5,$6,$7,$8) ON CONFLICT(owner,actor,request_key) DO NOTHING";
                        &raw_row.owner,
                        &raw_row.actor,
                        &raw_row.request_key,
                        &raw_row.request_hash,
                        &raw_row.operation,
                        &raw_row.safe_result,
                        &raw_row.effect,
                        raw_row.expires_at
                    )?;
                    if inserted == 0 {
                        let raced = rows!(
                            tx.inner_mut(),
                            McpDedupRow,
                            fetch_optional,
                            "SELECT * FROM mcp_dedup WHERE owner=$1 AND actor=$2 AND request_key=$3",
                            "SELECT * FROM v1_control.mcp_dedup WHERE owner=$1 AND actor=$2 AND request_key=$3";
                            owner,
                            &record.key.actor,
                            record.key.request_key.as_str()
                        )?
                        .ok_or_else(|| invalid(ValidationReason::InvalidState))?;
                        if raced.request_hash != record.key.request_hash.as_bytes()
                            || raced.operation != record.key.operation
                        {
                            return Err(DomainError::IdempotencyKeyReused.into());
                        }
                        let effect: AgentEffect =
                            serde_json::from_value(serde_json::Value::String(raced.effect))
                                .map_err(|_| invalid(ValidationReason::InvalidState))?;
                        return Ok(McpDedupHit {
                            operation: raced.operation,
                            safe_result: raced.safe_result,
                            effect,
                            replayed: true,
                        });
                    }
                    Ok(McpDedupHit {
                        operation: raw_row.operation,
                        safe_result: raw_row.safe_result,
                        effect: record.effect,
                        replayed: false,
                    })
                },
                CommitEffect::NotCommitted,
            )
            .await?;
        budget.commit_tx(tx).await?;
        Ok(hit)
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
            && auth.authorize_human_management().is_ok()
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
