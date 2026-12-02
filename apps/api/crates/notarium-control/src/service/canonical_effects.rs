use super::ControlService;
use crate::store::lease::OperationBudget;
use notarium_core::{
    DomainError,
    auth::{EngineAuthContext, PrincipalKind, SpaceRole},
    classes::DocClass,
    error::{CommitEffect, PortError, ValidationReason},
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
        if ctx.canonical_effect().is_some()
            || (effect == CanonicalEffect::ConfirmedProposal) != source.is_some()
        {
            return Err(DomainError::validation(ValidationReason::InvalidAuthority).into());
        }
        if authority.authorize_proposal_read().is_ok()
            || ctx.auth().authorize_proposal_read().is_ok()
        {
            return Err(DomainError::AccessDenied.into());
        }
        let non_provider =
            authority.in_app_provider().is_none() && ctx.auth().in_app_provider().is_none();
        match effect {
            CanonicalEffect::ExternalCorpusWrite | CanonicalEffect::ChatStop
                if non_provider
                    && authority.kind() == ctx.auth().kind()
                    && matches!(
                        authority.kind(),
                        PrincipalKind::DirectHuman
                            | PrincipalKind::Pat
                            | PrincipalKind::OAuth { .. }
                    ) => {}
            CanonicalEffect::AgentRuntimeWrite
                if authority.kind() == ctx.auth().kind()
                    && matches!(
                        authority.kind(),
                        PrincipalKind::Keeper(_) | PrincipalKind::AgentRun(_)
                    ) => {}
            CanonicalEffect::AbilityAuthoring => authority.authorize_ability_mutation()?,
            CanonicalEffect::ConfirmedProposal => authority.authorize_proposal_confirmation()?,
            CanonicalEffect::ChatRollback => authority.authorize_human_management()?,
            CanonicalEffect::ChatInput
                if non_provider
                    && authority.kind() == &PrincipalKind::DirectHuman
                    && ctx.auth().kind() == &PrincipalKind::DirectHuman => {}
            CanonicalEffect::ChatRedaction
                if non_provider
                    && (authority.kind() == &PrincipalKind::DirectHuman
                        || (matches!(
                            authority.kind(),
                            PrincipalKind::Pat | PrincipalKind::OAuth { .. }
                        ) && authority.bearer_scope() == Some(BearerScope::Write)))
                    && ctx.auth().kind() == authority.kind() => {}
            CanonicalEffect::ChatClaim
                if non_provider
                    && authority.kind() == &PrincipalKind::DirectHuman
                    && matches!(ctx.auth().kind(), PrincipalKind::AgentRun(_)) => {}
            CanonicalEffect::ExternalCorpusWrite
            | CanonicalEffect::AgentRuntimeWrite
            | CanonicalEffect::ChatInput
            | CanonicalEffect::ChatStop
            | CanonicalEffect::ChatRedaction
            | CanonicalEffect::ChatClaim => {
                return Err(DomainError::AccessDenied.into());
            }
        }
        let target = &ctx.scope().space_id;
        let spaces: Vec<_> = std::iter::once(target)
            .chain(source.map(|scope| &scope.space_id))
            .collect();
        // Verify pre-existing scope before touching Control SQL.
        let _ = authority.selectors_for_revocation(spaces.iter().copied())?;
        let budget = OperationBudget::new(ctx.budget.clone());
        let request = ctx.budget.request.clone();
        // Revalidate live SQL authority first to capture exact per-selector
        // monotonic versions, then register with the cancellation registry so
        // any concurrent or subsequent revocation cancels this guard.
        let (auth, expires_at) = self
            .current_auth_with_expiry(&budget, &request, &authority)
            .await?;
        if source.is_some_and(|scope| !auth.spaces().contains_key(&scope.space_id)) {
            return Err(DomainError::ResourceNotFound.into());
        }
        let mut selectors = auth.selectors_for_revocation(spaces)?;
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
