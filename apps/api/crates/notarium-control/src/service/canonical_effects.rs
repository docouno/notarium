use super::ControlService;
use crate::store::lease::OperationBudget;
use notarium_core::{
    DomainError,
    auth::{EngineAuthContext, PrincipalKind, SpaceRole},
    classes::DocClass,
    error::{CommitEffect, PortError, ValidationReason},
    ids::SpaceId,
    ports::{
        AccountContext, AuthorityGuard, BearerScope, CanonicalEffect, MaintenanceContext,
        RevocationSelector, ServiceAuthority, ServicePurpose, SpaceContext, VersionedSelector,
    },
};
use std::sync::Arc;

impl ControlService {
    pub(super) async fn fence_canonical_effect(
        &self,
        authority: EngineAuthContext,
        ctx: SpaceContext,
        effect: CanonicalEffect,
    ) -> Result<SpaceContext, PortError> {
        let source = ctx
            .confirmed_chat_step()
            .map(|step| step.witness().source());
        let is_confirmed_proposal = matches!(effect, CanonicalEffect::ConfirmedProposal);
        let is_agent_runtime_write = matches!(effect, CanonicalEffect::AgentRuntimeWrite);
        if ctx.canonical_effect().is_some() || is_confirmed_proposal != source.is_some() {
            return Err(DomainError::validation(ValidationReason::InvalidAuthority).into());
        }
        if authority.is_proposal_read() || ctx.auth().is_proposal_read() {
            return Err(DomainError::AccessDenied.into());
        }
        let non_provider =
            authority.in_app_provider().is_none() && ctx.auth().in_app_provider().is_none();
        if !is_agent_runtime_write && !non_provider {
            return Err(DomainError::AccessDenied.into());
        }
        match &effect {
            CanonicalEffect::ExternalCorpusWrite | CanonicalEffect::ChatStop
                if authority.is_external_principal()
                    && ctx.auth().is_external_principal()
                    && authority.kind() == ctx.auth().kind() => {}
            CanonicalEffect::AgentRuntimeWrite
                if authority.kind() == ctx.auth().kind()
                    && authority.in_app_provider().is_some()
                        == ctx.auth().in_app_provider().is_some()
                    && matches!(
                        authority.kind(),
                        PrincipalKind::Keeper(_) | PrincipalKind::AgentRun(_)
                    ) => {}
            CanonicalEffect::AbilityAuthoring => authority.authorize_ability_mutation()?,
            CanonicalEffect::ConfirmedProposal => authority.authorize_proposal_confirmation()?,
            CanonicalEffect::ChatRollback => authority.authorize_human_management()?,
            CanonicalEffect::ChatInput | CanonicalEffect::ChatInputWithSpaces(_)
                if authority.is_interactive_direct_human()
                    && ctx.auth().is_interactive_direct_human() => {}
            CanonicalEffect::ChatRedaction
                if authority.is_external_principal()
                    && ctx.auth().is_external_principal()
                    && (authority.kind() == &PrincipalKind::DirectHuman
                        || authority.bearer_scope() == Some(BearerScope::Write))
                    && ctx.auth().kind() == authority.kind() => {}
            CanonicalEffect::ChatClaim
                if authority.is_interactive_direct_human()
                    && matches!(ctx.auth().kind(), PrincipalKind::AgentRun(_)) => {}
            CanonicalEffect::ExternalCorpusWrite
            | CanonicalEffect::AgentRuntimeWrite
            | CanonicalEffect::ChatInput
            | CanonicalEffect::ChatInputWithSpaces(_)
            | CanonicalEffect::ChatStop
            | CanonicalEffect::ChatRedaction
            | CanonicalEffect::ChatClaim => {
                return Err(DomainError::AccessDenied.into());
            }
        }
        let target = &ctx.scope().space_id;
        let mut reval_set: std::collections::BTreeSet<SpaceId> = std::collections::BTreeSet::new();
        reval_set.insert(target.clone());
        if let Some(scope) = source {
            reval_set.insert(scope.space_id.clone());
        }
        if let CanonicalEffect::ChatInputWithSpaces(extra) = &effect {
            for space in extra {
                reval_set.insert(space.clone());
            }
            if reval_set.len() > notarium_core::ports::MAX_PROVIDER_SOURCE_SPACES {
                return Err(DomainError::validation(ValidationReason::InvalidLimit).into());
            }
        }
        let reval_spaces: Vec<SpaceId> = reval_set.into_iter().collect();
        // Verify pre-existing scope before touching Control SQL.
        let _ = authority.selectors_for_revocation(reval_spaces.iter())?;
        let budget = OperationBudget::new(ctx.budget.clone());
        let request = ctx.budget.request.clone();
        // Revalidate live SQL authority (and live InAppProvider consent when
        // writing from an in-app provider run) inside ONE read snapshot so
        // Space membership, credential expiry, provider consent, and revocation
        // selector versions come from the same commit point without duplicate
        // provider/attachment queries.
        let reval_all = matches!(effect, CanonicalEffect::ChatClaim)
            || (is_agent_runtime_write && authority.in_app_provider().is_none());
        let reval_scope = if reval_all {
            // `ChatClaim` and non-provider `AgentRuntimeWrite`
            // (`AgentRunSupervisor::append`) may authorize cross-Space
            // `referenced_notes` or `egress_delta` checks inside Canonical,
            // so they must preserve all live Space grants.
            super::provider::selection::ProviderRevalidationScope::All
        } else {
            super::provider::selection::ProviderRevalidationScope::Spaces(&reval_spaces)
        };
        let (mut tx, mut auth, reval_facts) = self
            .open_revalidated_read_with_provider_scope(&budget, &request, &authority, reval_scope)
            .await?;
        let cred_expiry = budget
            .run(
                async {
                    super::sessions::credential_expiry(
                        tx.inner_mut(),
                        auth.credential().ok_or(DomainError::AuthenticationFailed)?,
                    )
                    .await
                },
                CommitEffect::NotCommitted,
            )
            .await?;
        budget
            .run(tx.rollback(), CommitEffect::NotCommitted)
            .await?;
        let mut provider_selectors = Vec::new();
        let mut live_expiry_ms = None;
        if is_agent_runtime_write
            && let (Some(auth_iap), Some(ctx_iap)) =
                (auth.in_app_provider(), ctx.auth().in_app_provider())
        {
            let iap = auth_iap.intersect(ctx_iap)?;
            if auth.is_instance_space(target) {
                return Err(DomainError::AccessDenied.into());
            }
            let facts = reval_facts.ok_or_else(super::provider::selection::unavailable)?;
            let (allowed_classes, space_policy) =
                facts.admit_in_app_space(&auth, &iap, target, None)?;
            // Narrow read_classes (which also narrows non-AgentMemory write_classes
            // via reconcile_in_app_provider_infallible while keeping blind AgentMemory
            // writes where already granted) and enforce any live project_only boundary.
            let required_project = space_policy.project_only.clone();
            live_expiry_ms = space_policy.expires_at_ms;
            provider_selectors = facts.revocation_scope.selectors(&iap.provider);
            auth = auth.restrict_read_classes(target, &allowed_classes)?;
            if let Some(required_project) = &required_project {
                auth = auth.restrict_to_project(required_project)?;
            }
        }
        let now_ms = self.clock.now_ms()?;
        let start = std::time::Instant::now();
        let expiry_ms = [cred_expiry, live_expiry_ms].into_iter().flatten().min();
        let expires_at = if let Some(exp) = expiry_ms {
            if exp <= now_ms {
                return Err(DomainError::AuthenticationFailed.into());
            }
            Some(
                start
                    .checked_add(std::time::Duration::from_millis(exp.abs_diff(now_ms)))
                    .ok_or(DomainError::AuthenticationFailed)?,
            )
        } else {
            None
        };
        if reval_spaces
            .iter()
            .any(|space| !auth.spaces().contains_key(space))
        {
            return Err(DomainError::ResourceNotFound.into());
        }
        let mut selectors = if reval_all {
            auth.selectors_for_revocation(auth.spaces().keys())?
        } else {
            auth.selectors_for_revocation(reval_spaces.iter())?
        };
        selectors.extend(provider_selectors);
        if let PrincipalKind::AgentRun(run) | PrincipalKind::Keeper(run) = ctx.auth().kind()
            && let Some(space) = ctx.auth().pinned_write_space()
        {
            selectors.push(VersionedSelector::terminal(RevocationSelector::AgentRun {
                space: space.clone(),
                run: run.clone(),
            }));
        }
        let caller_cancel = budget.cancellation().clone();
        let lease = budget
            .run(
                self.revoker.register(
                    MaintenanceContext {
                        authority: ServiceAuthority::admit(ServicePurpose::Revocation),
                        budget: budget.context(request.clone()),
                    },
                    selectors,
                    caller_cancel.clone(),
                ),
                CommitEffect::NotCommitted,
            )
            .await?;
        let mut remaining = budget.context(request);
        let budget_deadline = std::time::Instant::now().checked_add(remaining.remaining);
        let effective_deadline = match (budget_deadline, expires_at) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (Some(a), None) => Some(a),
            (None, Some(b)) => Some(b),
            (None, None) => None,
        };
        if let Some(deadline) = expires_at {
            remaining.remaining = remaining
                .remaining
                .min(deadline.saturating_duration_since(std::time::Instant::now()));
        }
        let guard = AuthorityGuard::new(caller_cancel, effective_deadline, Arc::from(lease));
        guard.check()?;
        let current = AccountContext::new(auth, remaining);
        let ctx = ctx.with_canonical_effect(&current, guard)?;
        let grant = &ctx.auth().spaces()[&ctx.scope().space_id];
        if (effect != CanonicalEffect::ChatStop && grant.role == SpaceRole::Viewer)
            || (matches!(
                ctx.auth().kind(),
                PrincipalKind::Pat | PrincipalKind::OAuth { .. }
            ) && ctx.auth().bearer_scope() != Some(BearerScope::Write))
        {
            return Err(DomainError::SpaceReadOnly.into());
        }
        if effect == CanonicalEffect::AbilityAuthoring {
            ctx.auth().authorize_ability_mutation()?;
            if !grant.write_classes.contains(&DocClass::Skill) {
                return Err(DomainError::SpaceReadOnly.into());
            }
        }
        if effect == CanonicalEffect::ChatRollback {
            ctx.auth().authorize_human_management()?;
        }
        if let Some(step) = ctx.confirmed_chat_step() {
            step.witness().authorize_writer(ctx.auth())?;
        }
        Ok(ctx)
    }
}
