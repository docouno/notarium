use super::ControlService;
use crate::store::{lease::OperationBudget, statements::rows};
use notarium_core::{
    DomainError,
    auth::{EngineAuthContext, PrincipalKind, Space, SpaceKind, SpaceLifecycle, SpaceRole},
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
        if authority.is_proposal_read() || ctx.auth().is_proposal_read() {
            return Err(DomainError::AccessDenied.into());
        }
        let non_provider =
            authority.in_app_provider().is_none() && ctx.auth().in_app_provider().is_none();
        if effect != CanonicalEffect::AgentRuntimeWrite && !non_provider {
            return Err(DomainError::AccessDenied.into());
        }
        match effect {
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
            CanonicalEffect::ChatInput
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
        // Revalidate live SQL authority (and live InAppProvider consent when
        // writing from an in-app provider run) inside ONE read snapshot so
        // Space membership, credential expiry, provider consent, and revocation
        // selector versions come from the same commit point.
        let (mut tx, mut auth) = self
            .open_revalidated_read(&budget, &request, &authority)
            .await?;
        let (now_ms, cred_expiry, live_provider) = budget
            .run(
                async {
                    let now_ms = self.clock.now_ms()?;
                    let cred_expiry = super::sessions::credential_expiry(
                        tx.inner_mut(),
                        auth.credential().ok_or(DomainError::AuthenticationFailed)?,
                    )
                    .await?;
                    if cred_expiry.is_some_and(|exp| exp <= now_ms) {
                        return Err(DomainError::AuthenticationFailed.into());
                    }
                    let live_provider = if effect == CanonicalEffect::AgentRuntimeWrite
                        && let (Some(auth_iap), Some(ctx_iap)) =
                            (auth.in_app_provider(), ctx.auth().in_app_provider())
                    {
                        let iap = auth_iap.intersect(ctx_iap)?;
                        let target_space = if auth.is_instance_space(target) {
                            Space {
                                id: target.clone(),
                                kind: SpaceKind::Instance,
                                lifecycle: SpaceLifecycle::Active,
                            }
                        } else {
                            let is_personal = rows!(
                                tx.inner_mut(),
                                (i64,),
                                fetch_one,
                                "SELECT count(*) FROM users WHERE personal_space_id=$1",
                                "SELECT count(*) FROM v1_control.users WHERE personal_space_id=$1";
                                target.as_str()
                            )?
                            .0 > 0;
                            Space {
                                id: target.clone(),
                                kind: if is_personal {
                                    SpaceKind::Personal
                                } else {
                                    SpaceKind::Shared
                                },
                                lifecycle: SpaceLifecycle::Active,
                            }
                        };
                        let admitted = super::provider::selection::admit_in_app_provider_tx(
                            tx.inner_mut(),
                            &auth,
                            &iap,
                            &target_space,
                            now_ms,
                        )
                        .await?;
                        Some((iap.provider, admitted))
                    } else {
                        None
                    };
                    Ok::<_, PortError>((now_ms, cred_expiry, live_provider))
                },
                CommitEffect::NotCommitted,
            )
            .await?;
        budget
            .run(tx.rollback(), CommitEffect::NotCommitted)
            .await?;
        let mut provider_selectors = Vec::new();
        let mut live_expiry_ms = None;
        if let Some((provider_id, live)) = live_provider {
            // Narrow read_classes (which also narrows non-AgentMemory write_classes
            // via reconcile_in_app_provider_infallible while keeping blind AgentMemory
            // writes where already granted) and enforce any live project_only boundary.
            auth = auth.restrict_read_classes(target, &live.allowed_classes)?;
            if let Some(required_project) = &live.project_only {
                auth = auth.restrict_to_project(required_project)?;
            }
            live_expiry_ms = live.expires_at_ms;
            provider_selectors = live.revocation_scope.selectors(&provider_id);
        }
        let expiry_ms = [cred_expiry, live_expiry_ms].into_iter().flatten().min();
        let expires_at = if let Some(exp) = expiry_ms {
            if exp <= now_ms {
                return Err(DomainError::AuthenticationFailed.into());
            }
            let start = std::time::Instant::now();
            Some(
                start
                    .checked_add(std::time::Duration::from_millis(exp.abs_diff(now_ms)))
                    .ok_or(DomainError::AuthenticationFailed)?,
            )
        } else {
            None
        };
        if source.is_some_and(|scope| !auth.spaces().contains_key(&scope.space_id)) {
            return Err(DomainError::ResourceNotFound.into());
        }
        let mut selectors = auth.selectors_for_revocation(spaces)?;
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
