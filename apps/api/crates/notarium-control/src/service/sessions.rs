use super::{AuthenticationMode, ControlService, authority::*};
use crate::{
    auth::token::{self, TokenKind},
    error::invalid,
    store::{
        Transaction,
        lease::OperationBudget,
        statements::{execute, read_rows, rows},
        target::*,
    },
};
use notarium_core::{
    auth::*,
    error::{CommitEffect, PortError, ValidationReason},
    ids::*,
    ports::*,
};
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
};

const TOUCH_WINDOW_MS: i64 = 60 * 60 * 1000;

pub(super) fn selected(
    value: Option<&str>,
    max: u16,
) -> Result<Option<BTreeSet<SpaceId>>, PortError> {
    value
        .map(|value| {
            if value.len() > usize::from(max) * 48 + 2 {
                return Err(denied());
            }
            let ids: Vec<SpaceId> = serde_json::from_str(value).map_err(|_| denied())?;
            if ids.len() > usize::from(max) {
                return Err(denied());
            }
            Ok(ids.into_iter().collect())
        })
        .transpose()
}
fn restrict(
    context: &EngineAuthContext,
    scope: &str,
    selected: Option<BTreeSet<SpaceId>>,
) -> Result<BTreeMap<SpaceId, SpaceGrant>, PortError> {
    if !matches!(scope, "read" | "write") {
        return Err(denied());
    }
    Ok(context
        .spaces()
        .iter()
        .filter(|(id, _)| selected.as_ref().is_none_or(|ids| ids.contains(*id)))
        .map(|(id, grant)| {
            let mut grant = grant.clone();
            if scope == "read" {
                grant.write_classes.clear();
            }
            (id.clone(), grant)
        })
        .collect())
}
fn is_search_indexing(auth: &EngineAuthContext) -> bool {
    auth.kind() == &PrincipalKind::SearchIndexing
        || matches!(
            auth.credential(),
            Some(AuthenticatedCredential::SearchIndexing { .. })
        )
}

pub(super) async fn credential_registration(
    tx: &mut Transaction,
    credential: &AuthenticatedCredential,
    selectors: &mut Vec<RevocationSelector>,
) -> Result<Option<i64>, PortError> {
    let expires = match credential {
        AuthenticatedCredential::Session(id) => {
            selectors.push(RevocationSelector::Session(id.clone()));
            Some(
                rows!(tx, (i64,), fetch_one,
                "SELECT expires_at FROM sessions WHERE session_id=$1",
                "SELECT expires_at FROM v1_control.sessions WHERE session_id=$1"; id.as_str())?
                .0,
            )
        }
        AuthenticatedCredential::Pat(id) => {
            rows!(tx, (Option<i64>,), fetch_one,
            "SELECT expires_at FROM pats WHERE token_id=$1",
            "SELECT expires_at FROM v1_control.pats WHERE token_id=$1"; id.as_str())?
            .0
        }
        AuthenticatedCredential::OAuth {
            token,
            grant,
            family,
        } => {
            selectors.push(RevocationSelector::OAuthAccess(token.clone()));
            selectors.push(RevocationSelector::OAuthGrant(grant.clone()));
            selectors.extend(family.clone().map(RevocationSelector::OAuthFamily));
            Some(rows!(tx, (i64,), fetch_one,
                "SELECT expires_at FROM oauth_access_tokens WHERE token_id=$1",
                "SELECT expires_at FROM v1_control.oauth_access_tokens WHERE token_id=$1"; token.as_str())?.0)
        }
        AuthenticatedCredential::TrustedNone | AuthenticatedCredential::SearchIndexing { .. } => {
            None
        }
        AuthenticatedCredential::ScheduledRun { schedule, run, .. } => {
            selectors.push(RevocationSelector::Schedule(schedule.clone()));
            selectors.push(RevocationSelector::ScheduledRun(run.clone()));
            Some(rows!(tx, (i64,), fetch_one,
                "SELECT expires_at FROM agent_schedule_runs WHERE run_id=$1",
                "SELECT expires_at FROM v1_control.agent_schedule_runs WHERE run_id=$1"; run.as_str())?.0)
        }
    };
    Ok(expires)
}

/// Natural credential expiry does not emit a registry event. Check it at
/// the same effect boundary as explicit revocation using Control's clock.
struct ExpiringArchiveLease {
    registry: Box<dyn RevocationLease>,
    clock: Arc<dyn super::ControlClock>,
    expires_at_ms: i64,
}

impl RevocationLease for ExpiringArchiveLease {
    fn check(&self) -> Result<(), PortError> {
        self.registry.check()?;
        if self.clock.now_ms()? >= self.expires_at_ms {
            return Err(denied());
        }
        Ok(())
    }
}

impl ControlService {
    pub(super) fn reject_search_indexing(&self, auth: &EngineAuthContext) -> Result<(), PortError> {
        if is_search_indexing(auth) {
            return Err(access_denied());
        }
        Ok(())
    }

    /// Acquire active revocation registration under the same authority locks
    /// used for synchronous effects. A runner drops it after stopping work.
    pub async fn register_archive_job(
        &self,
        budget: CallBudget,
        delegation: &JobDelegation,
    ) -> Result<(SpaceContext, Box<dyn RevocationLease>), PortError> {
        let (ctx, _, registration) = self
            .register_archive_readers(budget, delegation, delegation)
            .await?;
        Ok((ctx, registration))
    }

    /// Register all selectors before releasing either credential's authority
    /// locks. Both ceilings share one revocation lease and one expiry check.
    pub async fn register_archive_readers(
        &self,
        budget: CallBudget,
        caller: &JobDelegation,
        origin: &JobDelegation,
    ) -> Result<(SpaceContext, Option<SpaceContext>, Box<dyn RevocationLease>), PortError> {
        if origin.principal() != caller.principal() || origin.scope() != caller.scope() {
            return Err(denied());
        }
        let operation = OperationBudget::new(budget.clone());
        let mut tx = self.store.write(operation.clone()).await?;
        let (caller_auth, origin_auth, lease) = operation
            .run(
                async {
                    let current_user = user(tx.inner_mut(), caller.principal().as_str()).await?;
                    let scope = caller.scope();
                    let mut selectors = vec![
                        RevocationSelector::Principal(caller.principal().clone()),
                        RevocationSelector::Space(scope.space_id.clone()),
                        RevocationSelector::Membership {
                            space: scope.space_id.clone(),
                            principal: caller.principal().clone(),
                        },
                    ];
                    let credential = caller.credential_reference();
                    let (current, mut expires) = self
                        .archive_credential(
                            tx.inner_mut(),
                            &current_user,
                            &credential,
                            &mut selectors,
                        )
                        .await?;
                    let caller_auth = caller.limit(&current)?;
                    let origin_auth = if origin == caller {
                        None
                    } else {
                        let other = origin.credential_reference();
                        if other == credential {
                            Some(origin.limit(&current)?)
                        } else {
                            let (current, other_expires) = self
                                .archive_credential(
                                    tx.inner_mut(),
                                    &current_user,
                                    &other,
                                    &mut selectors,
                                )
                                .await?;
                            expires = expires.into_iter().chain(other_expires).min();
                            Some(origin.limit(&current)?)
                        }
                    };
                    let registry = self
                        .revoker
                        .register_content_job(
                            MaintenanceContext {
                                authority: ServiceAuthority::admit(ServicePurpose::Revocation),
                                budget: operation.context(budget.request.clone()),
                            },
                            selectors,
                            budget.cancellation.clone(),
                        )
                        .await?;
                    let lease: Box<dyn RevocationLease> = match expires {
                        Some(expires_at_ms) => Box::new(ExpiringArchiveLease {
                            registry,
                            clock: self.clock.clone(),
                            expires_at_ms,
                        }),
                        None => registry,
                    };
                    lease.check()?;
                    Ok((caller_auth, origin_auth, lease))
                },
                CommitEffect::NotCommitted,
            )
            .await?;
        operation.run(tx.commit(), CommitEffect::Unknown).await?;
        let budget = operation.context(budget.request);
        let scope = caller.scope();
        let origin_ctx = origin_auth
            .map(|auth| SpaceContext::new(auth, scope.clone(), budget.clone()))
            .transpose()?;
        Ok((
            SpaceContext::new(caller_auth, scope.clone(), budget)?,
            origin_ctx,
            lease,
        ))
    }

    async fn archive_credential(
        &self,
        tx: &mut Transaction,
        user: &UsersRow,
        credential: &AuthenticatedCredential,
        selectors: &mut Vec<RevocationSelector>,
    ) -> Result<(EngineAuthContext, Option<i64>), PortError> {
        let current = self
            .credential_context(
                tx,
                user,
                credential.clone(),
                false,
                false,
                true,
                None,
                false,
            )
            .await?;
        let mut credential_selectors = vec![RevocationSelector::Grant(current.grant().clone())];
        let expires = credential_registration(tx, credential, &mut credential_selectors).await?;
        for selector in credential_selectors {
            if !selectors.contains(&selector) {
                selectors.push(selector);
            }
        }
        Ok((current, expires))
    }

    /// Refresh the delegation without acquiring a new registry lease. This is
    /// also used to observe natural credential expiration while a job runs.
    pub async fn refresh_archive_job(
        &self,
        budget: CallBudget,
        delegation: &JobDelegation,
    ) -> Result<SpaceContext, PortError> {
        let operation = OperationBudget::new(budget.clone());
        let mut tx = self.store.read(operation.clone()).await?;
        let auth = operation
            .run(
                async {
                    let current_user =
                        user_read(tx.inner_mut(), delegation.principal().as_str()).await?;
                    let current = self
                        .credential_context(
                            tx.inner_mut(),
                            &current_user,
                            delegation.credential_reference(),
                            false,
                            false,
                            false,
                            None,
                            false,
                        )
                        .await?;
                    delegation.limit(&current).map_err(Into::into)
                },
                CommitEffect::NotCommitted,
            )
            .await?;
        tx.finish_with_budget(&operation).await?;
        let budget = operation.context(budget.request);
        SpaceContext::new(auth, delegation.scope().clone(), budget).map_err(Into::into)
    }

    pub(super) async fn revalidate(
        &self,
        tx: &mut Transaction,
        auth: &EngineAuthContext,
    ) -> Result<EngineAuthContext, PortError> {
        self.revalidate_with_keeper(tx, auth, None).await
    }
    pub(super) async fn revalidate_with_keeper(
        &self,
        tx: &mut Transaction,
        auth: &EngineAuthContext,
        keeper: Option<&super::schedules::PrecheckedKeeper>,
    ) -> Result<EngineAuthContext, PortError> {
        self.revalidate_inner(tx, auth, keeper, true, false).await
    }
    pub(super) async fn revalidate_for_embedding(
        &self,
        tx: &mut Transaction,
        auth: &EngineAuthContext,
        keeper: Option<&super::schedules::PrecheckedKeeper>,
    ) -> Result<EngineAuthContext, PortError> {
        self.revalidate_inner(tx, auth, keeper, true, true).await
    }
    pub(super) async fn revalidate_read(
        &self,
        tx: &mut Transaction,
        auth: &EngineAuthContext,
    ) -> Result<EngineAuthContext, PortError> {
        self.revalidate_read_with_keeper(tx, auth, None).await
    }
    pub(super) async fn revalidate_read_with_keeper(
        &self,
        tx: &mut Transaction,
        auth: &EngineAuthContext,
        keeper: Option<&super::schedules::PrecheckedKeeper>,
    ) -> Result<EngineAuthContext, PortError> {
        self.revalidate_inner(tx, auth, keeper, false, false).await
    }
    async fn revalidate_inner(
        &self,
        tx: &mut Transaction,
        auth: &EngineAuthContext,
        keeper: Option<&super::schedules::PrecheckedKeeper>,
        lock: bool,
        allow_search_indexing: bool,
    ) -> Result<EngineAuthContext, PortError> {
        if !allow_search_indexing {
            self.reject_search_indexing(auth)?;
        }
        let current_user = if lock {
            user(tx, auth.principal().as_str()).await?
        } else {
            user_read(tx, auth.principal().as_str()).await?
        };
        let credential = auth.credential().cloned().ok_or_else(denied)?;
        let current = self
            .credential_context(
                tx,
                &current_user,
                credential,
                auth.human_management(),
                auth.has_cap(Cap::AbilityWrite),
                lock,
                keeper,
                allow_search_indexing,
            )
            .await?;
        auth.intersect_current(&current).map_err(Into::into)
    }
    pub(super) async fn open_revalidated_read(
        &self,
        budget: &OperationBudget,
        request: &RequestId,
        auth: &EngineAuthContext,
    ) -> Result<(crate::store::ReadTransaction, EngineAuthContext), PortError> {
        self.open_revalidated_read_inner(budget, request, auth, false)
            .await
    }
    pub(super) async fn open_revalidated_read_for_search_indexing(
        &self,
        budget: &OperationBudget,
        request: &RequestId,
        auth: &EngineAuthContext,
    ) -> Result<(crate::store::ReadTransaction, EngineAuthContext), PortError> {
        self.open_revalidated_read_inner(budget, request, auth, true)
            .await
    }
    async fn open_revalidated_read_inner(
        &self,
        budget: &OperationBudget,
        request: &RequestId,
        auth: &EngineAuthContext,
        allow_search_indexing: bool,
    ) -> Result<(crate::store::ReadTransaction, EngineAuthContext), PortError> {
        if !allow_search_indexing {
            self.reject_search_indexing(auth)?;
        }
        let keeper = self.precheck_keeper_catalog(auth, budget, request).await?;
        let mut rtx = self.store.read(budget.clone()).await?;
        match budget
            .run(
                self.revalidate_inner(
                    rtx.inner_mut(),
                    auth,
                    keeper.as_ref(),
                    false,
                    allow_search_indexing,
                ),
                CommitEffect::NotCommitted,
            )
            .await
        {
            Ok(revalidated) => Ok((rtx, revalidated)),
            Err(err) => {
                let _ = rtx.finish().await;
                Err(err)
            }
        }
    }
    #[allow(clippy::too_many_arguments)]
    async fn credential_context(
        &self,
        tx: &mut Transaction,
        current_user: &UsersRow,
        credential: AuthenticatedCredential,
        human_management: bool,
        ability_write: bool,
        lock: bool,
        keeper: Option<&super::schedules::PrecheckedKeeper>,
        allow_search_indexing: bool,
    ) -> Result<EngineAuthContext, PortError> {
        let now = self.clock.now_ms()?;
        match &credential {
            AuthenticatedCredential::SearchIndexing { space, provider } => {
                if !allow_search_indexing {
                    return Err(access_denied());
                }
                if current_user.disabled_at.is_some() {
                    return Err(denied());
                }
                let member = if lock {
                    rows!(
                        tx,
                        SpaceMembersRow,
                        fetch_optional,
                        "SELECT m.* FROM space_members m JOIN space_admission s ON s.space_id=m.space_id WHERE m.user_id=$1 AND m.space_id=$2 AND m.admission='active' AND s.state='active'",
                        "SELECT m.* FROM v1_control.space_members m JOIN v1_control.space_admission s ON s.space_id=m.space_id WHERE m.user_id=$1 AND m.space_id=$2 AND m.admission='active' AND s.state='active' FOR SHARE OF m,s";
                        &current_user.user_id,
                        space.as_str()
                    )?
                } else {
                    rows!(
                        tx,
                        SpaceMembersRow,
                        fetch_optional,
                        "SELECT m.* FROM space_members m JOIN space_admission s ON s.space_id=m.space_id WHERE m.user_id=$1 AND m.space_id=$2 AND m.admission='active' AND s.state='active'",
                        "SELECT m.* FROM v1_control.space_members m JOIN v1_control.space_admission s ON s.space_id=m.space_id WHERE m.user_id=$1 AND m.space_id=$2 AND m.admission='active' AND s.state='active'";
                        &current_user.user_id,
                        space.as_str()
                    )?
                }
                .ok_or_else(denied)?;
                if !matches!(member.role.as_str(), "owner" | "editor" | "viewer") {
                    return Err(denied());
                }
                let source = grant("search-indexing", &current_user.user_id);
                Ok(EngineAuthContext::for_search_indexing(
                    PrincipalId::parse(&current_user.user_id)?,
                    source,
                    space.clone(),
                    provider.clone(),
                ))
            }
            AuthenticatedCredential::ScheduledRun { .. } => {
                self.scheduled_context(tx, current_user, credential, lock, keeper)
                    .await
            }
            AuthenticatedCredential::Session(id) => {
                live_session(&session(tx, id.as_str()).await?, current_user, now)?;
                let source = grant("session", id.as_str());
                self.human_context(
                    tx,
                    current_user,
                    credential,
                    source,
                    human_management,
                    ability_write,
                    lock,
                )
                .await
            }
            AuthenticatedCredential::TrustedNone => {
                if !matches!(&self.config.authentication,AuthenticationMode::TrustedNone{owner} if owner.as_str()==current_user.user_id)
                {
                    return Err(denied());
                }
                self.human_context(
                    tx,
                    current_user,
                    credential,
                    grant("none", &current_user.user_id),
                    human_management,
                    ability_write,
                    lock,
                )
                .await
            }
            AuthenticatedCredential::Pat(id) => {
                let current = pat(tx, id.as_str()).await?;
                if current.user_id != current_user.user_id
                    || current.revoked_at.is_some()
                    || current.expires_at.is_some_and(|time| time <= now)
                {
                    return Err(denied());
                }
                let source = grant("pat", id.as_str());
                let human = self
                    .human_context(tx, current_user, credential, source, false, false, lock)
                    .await?;
                let wanted = restrict(
                    &human,
                    &current.scope,
                    selected(
                        current.selected_spaces.as_deref(),
                        self.config.max_auth_spaces,
                    )?,
                )?;
                human.for_pat(wanted).map_err(Into::into)
            }
            AuthenticatedCredential::OAuth {
                token,
                grant: grant_id,
                family,
            } => {
                let current = access(tx, token.as_str()).await?;
                let consent = oauth_grant(tx, &current.grant_id).await?;
                if current.grant_id != grant_id.as_str()
                    || current.family_id.as_deref() != family.as_ref().map(|id| id.as_str())
                    || consent.user_id != current_user.user_id
                    || current.revoked_at.is_some()
                    || current.expires_at <= now
                    || consent.revoked_at.is_some()
                    || current.resource_uri != self.config.resource_uri
                    || consent.resource_uri != self.config.resource_uri
                {
                    return Err(denied());
                }
                if let Some(id) = family {
                    let family = if lock {
                        rows!(tx,OauthRefreshFamiliesRow,fetch_optional,"SELECT * FROM oauth_refresh_families WHERE family_id=$1","SELECT * FROM v1_control.oauth_refresh_families WHERE family_id=$1 FOR SHARE";id.as_str())?.ok_or_else(denied)?
                    } else {
                        rows!(tx,OauthRefreshFamiliesRow,fetch_optional,"SELECT * FROM oauth_refresh_families WHERE family_id=$1","SELECT * FROM v1_control.oauth_refresh_families WHERE family_id=$1";id.as_str())?.ok_or_else(denied)?
                    };
                    if family.grant_id != consent.grant_id || family.revoked_at.is_some() {
                        return Err(denied());
                    }
                }
                let source = grant("oauth", &consent.grant_id);
                let human = self
                    .human_context(
                        tx,
                        current_user,
                        credential,
                        source.clone(),
                        false,
                        false,
                        lock,
                    )
                    .await?;
                let consent_context = human.for_oauth(
                    source.clone(),
                    restrict(
                        &human,
                        &consent.scope,
                        selected(
                            consent.selected_spaces.as_deref(),
                            self.config.max_auth_spaces,
                        )?,
                    )?,
                )?;
                let wanted = restrict(
                    &consent_context,
                    &current.scope,
                    selected(
                        current.selected_spaces.as_deref(),
                        self.config.max_auth_spaces,
                    )?,
                )?;
                consent_context
                    .for_oauth(source, wanted)
                    .map_err(Into::into)
            }
        }
    }
    pub(super) async fn admit_search_indexing(
        &self,
        authority: &ServiceAuthority,
        space: &CatalogSpace,
        revision_actor: &PrincipalId,
        provider: &ProviderResourceId,
        budget: CallBudget,
    ) -> Result<SpaceContext, PortError> {
        authority.require(ServicePurpose::Search)?;
        let budget_guard = OperationBudget::new(budget.clone());
        let mut tx = self.store.read(budget_guard.clone()).await?;
        let auth = budget_guard
            .run(
                async {
                    let user = match space.space.kind {
                        SpaceKind::Shared => user_read(tx.inner_mut(), revision_actor.as_str()).await?,
                        SpaceKind::Personal => rows!(
                            tx.inner_mut(), UsersRow, fetch_optional,
                            "SELECT u.* FROM users u JOIN space_members m ON u.user_id=m.user_id WHERE u.personal_space_id=$1 AND m.space_id=$1 AND m.role='owner' AND m.admission='active'",
                            "SELECT u.* FROM v1_control.users u JOIN v1_control.space_members m ON u.user_id=m.user_id WHERE u.personal_space_id=$1 AND m.space_id=$1 AND m.role='owner' AND m.admission='active'";
                            space.space.id.as_str()
                        )?.ok_or_else(denied)?,
                    };
                    self.credential_context(
                        tx.inner_mut(),
                        &user,
                        AuthenticatedCredential::SearchIndexing {
                            space: space.space.id.clone(),
                            provider: provider.clone(),
                        },
                        false,
                        false,
                        false,
                        None,
                        true,
                    )
                    .await
                },
                CommitEffect::NotCommitted,
            )
            .await?;
        budget_guard
            .run(tx.rollback(), CommitEffect::NotCommitted)
            .await?;
        let budget = budget_guard.context(budget.request);
        SpaceContext::new(auth, space.history.clone(), budget).map_err(Into::into)
    }
    pub async fn resolve(&self, ctx: PreAuthContext) -> Result<EngineAuthContext, PortError> {
        let budget = OperationBudget::new(ctx.budget);
        let kind = match ctx.evidence.kind() {
            AuthEvidenceKind::Session => TokenKind::Session,
            AuthEvidenceKind::Pat => TokenKind::Pat,
            AuthEvidenceKind::OAuth => TokenKind::Access,
            AuthEvidenceKind::Oidc => return Err(denied()),
        };
        let human_management = ctx.evidence.human_management();
        let ability_write = human_management && ctx.evidence.ability_write();
        let (id, digest) = token::parse(kind, ctx.evidence.secret()).map_err(|_| denied())?;

        // Fast path: consistent read-only resolution with zero writer contention
        // when the credential's hourly `last_used_at` window has not elapsed.
        let mut rtx = self.store.read(budget.clone()).await?;
        let (auth, needs_touch) = budget
            .run(
                self.resolve_evidence_read(
                    rtx.inner_mut(),
                    kind,
                    id,
                    digest,
                    human_management,
                    ability_write,
                ),
                CommitEffect::NotCommitted,
            )
            .await?;
        budget.run(rtx.finish(), CommitEffect::NotCommitted).await?;
        if !needs_touch {
            return Ok(auth);
        }

        let mut tx = self.store.write(budget.clone()).await?;
        let auth = budget
            .run(
                self.resolve_evidence_write(
                    tx.inner_mut(),
                    kind,
                    id,
                    digest,
                    human_management,
                    ability_write,
                ),
                CommitEffect::NotCommitted,
            )
            .await?;
        budget.run(tx.commit(), CommitEffect::Unknown).await?;
        Ok(auth)
    }
    async fn resolve_evidence_read(
        &self,
        tx: &mut Transaction,
        kind: TokenKind,
        id: Option<&str>,
        digest: [u8; 32],
        human_management: bool,
        ability_write: bool,
    ) -> Result<(EngineAuthContext, bool), PortError> {
        let now = self.clock.now_ms()?;
        match kind {
            TokenKind::Session => {
                let current = rows!(tx, SessionsRow, fetch_optional,
                    "SELECT * FROM sessions WHERE token_hash=$1",
                    "SELECT * FROM v1_control.sessions WHERE token_hash=$1"; digest.as_slice())?
                .ok_or_else(denied)?;
                check_digest(&current.token_hash, &digest)?;
                let current_user = user_read(tx, &current.user_id).await?;
                let credential =
                    AuthenticatedCredential::Session(AuthSessionId::parse(&current.session_id)?);
                let auth = self
                    .credential_context(
                        tx,
                        &current_user,
                        credential,
                        human_management,
                        ability_write,
                        false,
                        None,
                        false,
                    )
                    .await?;
                let needs_touch = current.last_used_at <= now.saturating_sub(TOUCH_WINDOW_MS);
                Ok((auth, needs_touch))
            }
            TokenKind::Pat => {
                let id = id.ok_or_else(denied)?;
                let current = pat(tx, id).await?;
                check_digest(&current.secret_hash, &digest)?;
                let current_user = user_read(tx, &current.user_id).await?;
                let auth = self
                    .credential_context(
                        tx,
                        &current_user,
                        AuthenticatedCredential::Pat(CredentialTokenId::parse(id)?),
                        false,
                        false,
                        false,
                        None,
                        false,
                    )
                    .await?;
                let needs_touch = current
                    .last_used_at
                    .is_none_or(|time| time <= now.saturating_sub(TOUCH_WINDOW_MS));
                Ok((auth, needs_touch))
            }
            TokenKind::Access => {
                let id = id.ok_or_else(denied)?;
                let current = access(tx, id).await?;
                check_digest(&current.token_hash, &digest)?;
                let observed_grant = oauth_grant(tx, &current.grant_id).await?;
                let current_user = user_read(tx, &observed_grant.user_id).await?;
                let credential = AuthenticatedCredential::OAuth {
                    token: CredentialTokenId::parse(id)?,
                    grant: OAuthGrantId::parse(&current.grant_id)?,
                    family: current
                        .family_id
                        .as_deref()
                        .map(OAuthFamilyId::parse)
                        .transpose()?,
                };
                let auth = self
                    .credential_context(
                        tx,
                        &current_user,
                        credential,
                        false,
                        false,
                        false,
                        None,
                        false,
                    )
                    .await?;
                let needs_touch = current
                    .last_used_at
                    .is_none_or(|time| time <= now.saturating_sub(TOUCH_WINDOW_MS));
                Ok((auth, needs_touch))
            }
            _ => Err(denied()),
        }
    }
    async fn resolve_evidence_write(
        &self,
        tx: &mut Transaction,
        kind: TokenKind,
        id: Option<&str>,
        digest: [u8; 32],
        human_management: bool,
        ability_write: bool,
    ) -> Result<EngineAuthContext, PortError> {
        match kind {
            TokenKind::Session => {
                let observed = rows!(tx, SessionsRow, fetch_optional,
                    "SELECT * FROM sessions WHERE token_hash=$1",
                    "SELECT * FROM v1_control.sessions WHERE token_hash=$1"; digest.as_slice())?
                .ok_or_else(denied)?;
                let current_user = user(tx, &observed.user_id).await?;
                let current = session(tx, &observed.session_id).await?;
                check_digest(&current.token_hash, &digest)?;
                let credential =
                    AuthenticatedCredential::Session(AuthSessionId::parse(&current.session_id)?);
                let auth = self
                    .credential_context(
                        tx,
                        &current_user,
                        credential,
                        human_management,
                        ability_write,
                        true,
                        None,
                        false,
                    )
                    .await?;
                let now = self.clock.now_ms()?;
                if current.last_used_at <= now.saturating_sub(TOUCH_WINDOW_MS) {
                    let expiry = now
                        .checked_add(30 * 24 * 60 * 60 * 1000)
                        .ok_or_else(|| invalid(ValidationReason::InvalidTimestamp))?;
                    execute!(tx,
                        "UPDATE sessions SET last_used_at=$1,expires_at=$2 WHERE session_id=$3 AND revoked_at IS NULL AND expires_at>$1",
                        "UPDATE v1_control.sessions SET last_used_at=$1,expires_at=$2 WHERE session_id=$3 AND revoked_at IS NULL AND expires_at>$1"; now, expiry, &current.session_id)?;
                }
                Ok(auth)
            }
            TokenKind::Pat => {
                let id = id.ok_or_else(denied)?;
                let observed = pat(tx, id).await?;
                let current_user = user(tx, &observed.user_id).await?;
                let current = pat(tx, id).await?;
                check_digest(&current.secret_hash, &digest)?;
                let auth = self
                    .credential_context(
                        tx,
                        &current_user,
                        AuthenticatedCredential::Pat(CredentialTokenId::parse(id)?),
                        false,
                        false,
                        true,
                        None,
                        false,
                    )
                    .await?;
                let now = self.clock.now_ms()?;
                if current
                    .last_used_at
                    .is_none_or(|time| time <= now.saturating_sub(TOUCH_WINDOW_MS))
                {
                    execute!(tx,"UPDATE pats SET last_used_at=$1 WHERE token_id=$2","UPDATE v1_control.pats SET last_used_at=$1 WHERE token_id=$2"; now, id)?;
                }
                Ok(auth)
            }
            TokenKind::Access => {
                let id = id.ok_or_else(denied)?;
                let observed = access(tx, id).await?;
                let observed_grant = oauth_grant(tx, &observed.grant_id).await?;
                let current_user = user(tx, &observed_grant.user_id).await?;
                let current = access(tx, id).await?;
                check_digest(&current.token_hash, &digest)?;
                let credential = AuthenticatedCredential::OAuth {
                    token: CredentialTokenId::parse(id)?,
                    grant: OAuthGrantId::parse(&current.grant_id)?,
                    family: current
                        .family_id
                        .as_deref()
                        .map(OAuthFamilyId::parse)
                        .transpose()?,
                };
                let auth = self
                    .credential_context(
                        tx,
                        &current_user,
                        credential,
                        false,
                        false,
                        true,
                        None,
                        false,
                    )
                    .await?;
                let now = self.clock.now_ms()?;
                if current
                    .last_used_at
                    .is_none_or(|time| time <= now.saturating_sub(TOUCH_WINDOW_MS))
                {
                    execute!(tx,"UPDATE oauth_access_tokens SET last_used_at=$1 WHERE token_id=$2","UPDATE v1_control.oauth_access_tokens SET last_used_at=$1 WHERE token_id=$2"; now, id)?;
                }
                Ok(auth)
            }
            _ => Err(denied()),
        }
    }
    pub async fn trusted_none(
        &self,
        perimeter: PerimeterAttestation,
        ctx: CallBudget,
    ) -> Result<EngineAuthContext, PortError> {
        let AuthenticationMode::TrustedNone { owner } = &self.config.authentication else {
            return Err(denied());
        };
        let budget = OperationBudget::new(ctx);
        let mut rtx = self.store.read(budget.clone()).await?;
        let auth = budget
            .run(
                async {
                    let current = user_read(rtx.inner_mut(), owner.as_str()).await?;
                    self.human_context(
                        rtx.inner_mut(),
                        &current,
                        AuthenticatedCredential::TrustedNone,
                        grant("none", owner.as_str()),
                        perimeter.human_management(),
                        perimeter.human_management() && perimeter.ability_write(),
                        false,
                    )
                    .await
                },
                CommitEffect::NotCommitted,
            )
            .await?;
        budget.run(rtx.finish(), CommitEffect::NotCommitted).await?;
        Ok(auth)
    }
    pub async fn logout(&self, ctx: PreAuthContext) -> Result<(), PortError> {
        if ctx.evidence.kind() != AuthEvidenceKind::Session {
            return Err(denied());
        }
        if !ctx.evidence.human_management() {
            return Err(notarium_core::DomainError::AccessDenied.into());
        }
        let (_, digest) =
            token::parse(TokenKind::Session, ctx.evidence.secret()).map_err(|_| denied())?;
        let budget = OperationBudget::new(ctx.budget);
        let observed=budget.run(async{read_rows!(&self.store.backend,SessionsRow,fetch_optional,"SELECT * FROM sessions WHERE token_hash=$1","SELECT * FROM v1_control.sessions WHERE token_hash=$1";digest.as_slice())?.ok_or_else(denied)},CommitEffect::NotCommitted).await?;
        let event_digest =
            token::digest(format!("notarium:logout-event:v1:{}", observed.session_id).as_bytes());
        let event = RequestId::from_bytes(event_digest[..16].try_into().expect("digest prefix"));
        let mut tx = self.store.write(budget.clone()).await?;
        budget.run(async {
            let current_user=user(tx.inner_mut(),&observed.user_id).await?;
            let current=session(tx.inner_mut(),&observed.session_id).await?;
            check_digest(&current.token_hash,&digest)?;
            if current.revoked_at.is_none() {
                let now=self.clock.now_ms()?;
                live_session(&current,&current_user,now)?;
                execute!(tx.inner_mut(),"UPDATE sessions SET revoked_at=$1 WHERE session_id=$2","UPDATE v1_control.sessions SET revoked_at=$1 WHERE session_id=$2";now,&current.session_id)?;
                super::outbox::enqueue_at(tx.inner_mut(),event.clone(),RevocationSelector::Session(AuthSessionId::parse(&current.session_id)?),RevocationReason::Logout,current.auth_version,now).await?;
            } else {
                // A revoked credential can resume only its own exact logout.
                rows!(tx.inner_mut(),RevocationEventsRow,fetch_optional,"SELECT * FROM revocation_events WHERE event_id=$1","SELECT * FROM v1_control.revocation_events WHERE event_id=$1";event.as_str())?.ok_or_else(denied)?;
            }
            Ok(())
        },CommitEffect::NotCommitted).await?;
        self.commit_revocations(tx, &budget, std::slice::from_ref(&event))
            .await?;
        self.flush_event(&budget, &event).await
    }
}
pub(super) async fn pat(tx: &mut Transaction, id: &str) -> Result<PatsRow, PortError> {
    rows!(tx,PatsRow,fetch_optional,"SELECT * FROM pats WHERE token_id=$1","SELECT * FROM v1_control.pats WHERE token_id=$1";id)?.ok_or_else(denied)
}
async fn access(tx: &mut Transaction, id: &str) -> Result<OauthAccessTokensRow, PortError> {
    rows!(tx,OauthAccessTokensRow,fetch_optional,"SELECT * FROM oauth_access_tokens WHERE token_id=$1","SELECT * FROM v1_control.oauth_access_tokens WHERE token_id=$1";id)?.ok_or_else(denied)
}
async fn oauth_grant(tx: &mut Transaction, id: &str) -> Result<OauthGrantsRow, PortError> {
    rows!(tx,OauthGrantsRow,fetch_optional,"SELECT * FROM oauth_grants WHERE grant_id=$1","SELECT * FROM v1_control.oauth_grants WHERE grant_id=$1";id)?.ok_or_else(denied)
}
