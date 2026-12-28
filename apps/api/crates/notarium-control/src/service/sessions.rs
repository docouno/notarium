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
use std::collections::BTreeSet;

mod archive;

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
fn bearer_scope(value: &str) -> Result<BearerScope, PortError> {
    match value {
        "read" => Ok(BearerScope::Read),
        "write" => Ok(BearerScope::Write),
        _ => Err(denied()),
    }
}
fn is_search_indexing(auth: &EngineAuthContext) -> bool {
    auth.kind() == &PrincipalKind::SearchIndexing
        || matches!(
            auth.credential(),
            Some(AuthenticatedCredential::SearchIndexing { .. })
        )
}

/// Credential validation precedes membership queries. Write callers hold the
/// owner lock; authoring can then take exclusive Space locks in stable order.
pub(super) enum CredentialAuthority {
    Human {
        credential: AuthenticatedCredential,
        source: GrantId,
        expires_at_ms: Option<i64>,
    },
    Bearer {
        credential: BearerCredential,
        source: GrantId,
        scope: BearerScope,
        ability_write: bool,
        selected_spaces: Option<BTreeSet<SpaceId>>,
    },
}

pub(super) async fn credential_expiry(
    tx: &mut Transaction,
    credential: &AuthenticatedCredential,
) -> Result<Option<i64>, PortError> {
    match credential {
        AuthenticatedCredential::Session(id) => Ok(Some(rows!(
            tx, (i64,), fetch_one,
            "SELECT expires_at FROM sessions WHERE session_id=$1",
            "SELECT expires_at FROM v1_control.sessions WHERE session_id=$1"; id.as_str()
        )?.0)),
        AuthenticatedCredential::Pat(id) => Ok(rows!(
            tx, (Option<i64>,), fetch_one,
            "SELECT expires_at FROM pats WHERE token_id=$1",
            "SELECT expires_at FROM v1_control.pats WHERE token_id=$1"; id.as_str()
        )?.0),
        AuthenticatedCredential::OAuth { token, .. } => Ok(Some(rows!(
            tx, (i64,), fetch_one,
            "SELECT expires_at FROM oauth_access_tokens WHERE token_id=$1",
            "SELECT expires_at FROM v1_control.oauth_access_tokens WHERE token_id=$1"; token.as_str()
        )?.0)),
        AuthenticatedCredential::ScheduledRun { run, .. } => Ok(Some(rows!(
            tx, (i64,), fetch_one,
            "SELECT expires_at FROM agent_schedule_runs WHERE run_id=$1",
            "SELECT expires_at FROM v1_control.agent_schedule_runs WHERE run_id=$1"; run.as_str()
        )?.0)),
        AuthenticatedCredential::TrustedNone | AuthenticatedCredential::SearchIndexing { .. } => Ok(None),
    }
}

impl ControlService {
    pub(super) async fn revalidate_chat_viewer(
        &self,
        ctx: AccountContext,
    ) -> Result<(EngineAuthContext, Option<std::time::Instant>), PortError> {
        if !matches!(
            ctx.auth().kind(),
            PrincipalKind::DirectHuman | PrincipalKind::Pat | PrincipalKind::OAuth { .. }
        ) {
            return Err(denied());
        }
        if ctx.auth().in_app_provider().is_some() || ctx.auth().is_proposal_read() {
            return Err(access_denied());
        }
        let budget = OperationBudget::new(ctx.budget.clone());
        self.current_auth_with_expiry(&budget, &ctx.budget.request, ctx.auth())
            .await
    }

    pub(super) async fn current_auth_with_expiry(
        &self,
        budget: &OperationBudget,
        request: &RequestId,
        authority: &EngineAuthContext,
    ) -> Result<(EngineAuthContext, Option<std::time::Instant>), PortError> {
        let (mut tx, auth) = self
            .open_revalidated_read(budget, request, authority)
            .await?;
        let expiry = budget
            .run(
                credential_expiry(tx.inner_mut(), auth.credential().ok_or_else(denied)?),
                CommitEffect::NotCommitted,
            )
            .await?;
        budget
            .run(tx.rollback(), CommitEffect::NotCommitted)
            .await?;
        let deadline = if let Some(expiry) = expiry {
            let start = std::time::Instant::now();
            let now = self.clock.now_ms()?;
            if expiry <= now {
                return Err(denied());
            }
            Some(
                start
                    .checked_add(std::time::Duration::from_millis(expiry.abs_diff(now)))
                    .ok_or_else(denied)?,
            )
        } else {
            None
        };
        Ok((auth, deadline))
    }

    pub(super) fn reject_search_indexing(&self, auth: &EngineAuthContext) -> Result<(), PortError> {
        if is_search_indexing(auth) {
            return Err(access_denied());
        }
        Ok(())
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
        self.revalidate_with_keeper_scope(
            tx,
            auth,
            keeper,
            super::provider::selection::ProviderRevalidationScope::All,
        )
        .await
    }
    pub(super) async fn revalidate_with_keeper_scope(
        &self,
        tx: &mut Transaction,
        auth: &EngineAuthContext,
        keeper: Option<&super::schedules::PrecheckedKeeper>,
        provider_scope: super::provider::selection::ProviderRevalidationScope<'_>,
    ) -> Result<EngineAuthContext, PortError> {
        self.revalidate_inner(tx, auth, keeper, true, false, provider_scope)
            .await
            .map(|(auth, _, _)| auth)
    }
    pub(super) async fn revalidate_for_search_indexing(
        &self,
        tx: &mut Transaction,
        auth: &EngineAuthContext,
        keeper: Option<&super::schedules::PrecheckedKeeper>,
    ) -> Result<EngineAuthContext, PortError> {
        self.revalidate_inner(
            tx,
            auth,
            keeper,
            true,
            true,
            super::provider::selection::ProviderRevalidationScope::PrimaryOnly,
        )
        .await
        .map(|(auth, _, _)| auth)
    }
    pub(super) async fn revalidate_read(
        &self,
        tx: &mut Transaction,
        auth: &EngineAuthContext,
    ) -> Result<EngineAuthContext, PortError> {
        self.revalidate_inner(
            tx,
            auth,
            None,
            false,
            false,
            super::provider::selection::ProviderRevalidationScope::All,
        )
        .await
        .map(|(auth, _, _)| auth)
    }
    async fn revalidate_inner(
        &self,
        tx: &mut Transaction,
        auth: &EngineAuthContext,
        keeper: Option<&super::schedules::PrecheckedKeeper>,
        lock: bool,
        allow_search_indexing: bool,
        provider_scope: super::provider::selection::ProviderRevalidationScope<'_>,
    ) -> Result<
        (
            EngineAuthContext,
            UsersRow,
            Option<super::provider::selection::RevalidatedProviderFacts>,
        ),
        PortError,
    > {
        if !allow_search_indexing {
            self.reject_search_indexing(auth)?;
        }
        let current_user = if lock {
            user(tx, auth.principal().as_str()).await?
        } else {
            user_read(tx, auth.principal().as_str()).await?
        };
        let credential = auth.credential().cloned().ok_or_else(denied)?;
        let space_filter: Option<Vec<SpaceId>> = match provider_scope {
            super::provider::selection::ProviderRevalidationScope::All => None,
            super::provider::selection::ProviderRevalidationScope::PrimaryOnly => {
                let mut ids = Vec::new();
                if let Some(iap) = auth.in_app_provider() {
                    ids.push(iap.primary_space.clone());
                    if !auth.spaces().contains_key(&iap.primary_space) {
                        ids.extend(auth.spaces().keys().cloned());
                    }
                }
                Some(ids)
            }
            super::provider::selection::ProviderRevalidationScope::Spaces(targets) => {
                let mut ids: Vec<SpaceId> = targets.to_vec();
                if let Some(iap) = auth.in_app_provider() {
                    if !ids.contains(&iap.primary_space) {
                        ids.push(iap.primary_space.clone());
                    }
                    if !auth.spaces().contains_key(&iap.primary_space) {
                        for id in auth.spaces().keys() {
                            if !ids.contains(id) {
                                ids.push(id.clone());
                            }
                        }
                    }
                }
                Some(ids)
            }
        };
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
                space_filter.as_deref(),
            )
            .await?;
        let intersected = auth.intersect_current(&current)?;
        if let Some(iap) = intersected.in_app_provider().cloned() {
            let now = self.clock.now_ms()?;
            let (narrowed, facts) = super::provider::selection::revalidate_in_app_provider_tx(
                tx,
                &current_user,
                &current,
                &intersected,
                &iap,
                provider_scope,
                now,
            )
            .await?;
            return Ok((narrowed, current_user, Some(facts)));
        }
        Ok((intersected, current_user, None))
    }
    pub(super) async fn open_revalidated_read(
        &self,
        budget: &OperationBudget,
        request: &RequestId,
        auth: &EngineAuthContext,
    ) -> Result<(crate::store::ReadTransaction, EngineAuthContext), PortError> {
        let (rtx, revalidated, _, _, _) = self
            .open_revalidated_read_inner(
                budget,
                request,
                auth,
                false,
                super::provider::selection::ProviderRevalidationScope::All,
            )
            .await?;
        Ok((rtx, revalidated))
    }
    pub(super) async fn open_revalidated_read_with_provider_scope(
        &self,
        budget: &OperationBudget,
        request: &RequestId,
        auth: &EngineAuthContext,
        provider_scope: super::provider::selection::ProviderRevalidationScope<'_>,
    ) -> Result<
        (
            crate::store::ReadTransaction,
            EngineAuthContext,
            Option<super::provider::selection::RevalidatedProviderFacts>,
        ),
        PortError,
    > {
        let (rtx, revalidated, _, _, facts) = self
            .open_revalidated_read_inner(budget, request, auth, false, provider_scope)
            .await?;
        Ok((rtx, revalidated, facts))
    }
    pub(super) async fn open_revalidated_read_with_user(
        &self,
        budget: &OperationBudget,
        request: &RequestId,
        auth: &EngineAuthContext,
    ) -> Result<(crate::store::ReadTransaction, EngineAuthContext, UsersRow), PortError> {
        let (rtx, revalidated, _, user, _) = self
            .open_revalidated_read_inner(
                budget,
                request,
                auth,
                false,
                super::provider::selection::ProviderRevalidationScope::All,
            )
            .await?;
        Ok((rtx, revalidated, user))
    }
    pub(super) async fn open_revalidated_read_for_search_indexing(
        &self,
        budget: &OperationBudget,
        request: &RequestId,
        auth: &EngineAuthContext,
    ) -> Result<(crate::store::ReadTransaction, EngineAuthContext), PortError> {
        let (rtx, revalidated, _, _, _) = self
            .open_revalidated_read_inner(
                budget,
                request,
                auth,
                true,
                super::provider::selection::ProviderRevalidationScope::All,
            )
            .await?;
        Ok((rtx, revalidated))
    }
    pub(super) async fn open_revalidated_read_for_provider(
        &self,
        budget: &OperationBudget,
        request: &RequestId,
        auth: &EngineAuthContext,
        allow_search_indexing: bool,
        provider_scope: super::provider::selection::ProviderRevalidationScope<'_>,
    ) -> Result<
        (
            crate::store::ReadTransaction,
            EngineAuthContext,
            Option<super::schedules::PrecheckedKeeper>,
        ),
        PortError,
    > {
        let (rtx, revalidated, keeper, _, _) = self
            .open_revalidated_read_inner(
                budget,
                request,
                auth,
                allow_search_indexing,
                provider_scope,
            )
            .await?;
        Ok((rtx, revalidated, keeper))
    }
    async fn open_revalidated_read_inner(
        &self,
        budget: &OperationBudget,
        request: &RequestId,
        auth: &EngineAuthContext,
        allow_search_indexing: bool,
        provider_scope: super::provider::selection::ProviderRevalidationScope<'_>,
    ) -> Result<
        (
            crate::store::ReadTransaction,
            EngineAuthContext,
            Option<super::schedules::PrecheckedKeeper>,
            UsersRow,
            Option<super::provider::selection::RevalidatedProviderFacts>,
        ),
        PortError,
    > {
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
                    provider_scope,
                ),
                CommitEffect::NotCommitted,
            )
            .await
        {
            Ok((revalidated, current_user, facts)) => {
                Ok((rtx, revalidated, keeper, current_user, facts))
            }
            Err(err) => {
                let _ = rtx.finish().await;
                Err(err)
            }
        }
    }

    pub(super) async fn revalidate_proposal_human(
        &self,
        ctx: AccountContext,
        access: ProposalHumanAccess,
    ) -> Result<EngineAuthContext, PortError> {
        let prior = ctx.auth();
        prior.authorize_proposal_confirmation()?;
        let credential = prior.credential().cloned().ok_or_else(denied)?;
        let budget = OperationBudget::new(ctx.budget.clone());
        let mut rtx = self.store.read(budget.clone()).await?;
        let fresh = budget
            .run(
                async {
                    let tx = rtx.inner_mut();
                    let user = user_read(tx, prior.principal().as_str()).await?;
                    let CredentialAuthority::Human {
                        credential, source, ..
                    } = self
                        .credential_authority(tx, &user, credential, false)
                        .await?
                    else {
                        return Err(denied());
                    };
                    let grants = self.active_space_grants(tx, &user, false, None).await?;
                    let live = VerifiedHuman::attest(
                        PrincipalId::parse(&user.user_id)?,
                        source,
                        grants.spaces,
                        false,
                    )
                    .with_human_management(true)
                    .with_credential(credential)
                    .with_instance_space(grants.instance_space)
                    .with_principal_version(user.auth_version as u64)
                    .with_space_versions(grants.space_versions);
                    Ok(EngineAuthContext::for_proposal_human(prior, live, access)?)
                },
                CommitEffect::NotCommitted,
            )
            .await?;
        budget
            .run(rtx.rollback(), CommitEffect::NotCommitted)
            .await?;
        Ok(fresh)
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
        space_filter: Option<&[SpaceId]>,
    ) -> Result<EngineAuthContext, PortError> {
        if let AuthenticatedCredential::SearchIndexing { space, provider } = &credential {
            if !allow_search_indexing {
                return Err(access_denied());
            }
            if current_user.disabled_at.is_some() {
                return Err(denied());
            }
            let (role, admission_epoch, space_rev) = if lock {
                rows!(
                    tx,
                    (String, i64, i64),
                    fetch_optional,
                    "SELECT m.role, s.admission_epoch, s.revision FROM space_members m JOIN space_admission s ON s.space_id=m.space_id WHERE m.user_id=$1 AND m.space_id=$2 AND m.admission='active' AND s.state='active'",
                    "SELECT m.role, s.admission_epoch, s.revision FROM v1_control.space_members m JOIN v1_control.space_admission s ON s.space_id=m.space_id WHERE m.user_id=$1 AND m.space_id=$2 AND m.admission='active' AND s.state='active' FOR SHARE OF m,s";
                    &current_user.user_id,
                    space.as_str()
                )?
            } else {
                rows!(
                    tx,
                    (String, i64, i64),
                    fetch_optional,
                    "SELECT m.role, s.admission_epoch, s.revision FROM space_members m JOIN space_admission s ON s.space_id=m.space_id WHERE m.user_id=$1 AND m.space_id=$2 AND m.admission='active' AND s.state='active'",
                    "SELECT m.role, s.admission_epoch, s.revision FROM v1_control.space_members m JOIN v1_control.space_admission s ON s.space_id=m.space_id WHERE m.user_id=$1 AND m.space_id=$2 AND m.admission='active' AND s.state='active'";
                    &current_user.user_id,
                    space.as_str()
                )?
            }
            .ok_or_else(denied)?;
            if !matches!(role.as_str(), "owner" | "editor" | "viewer") {
                return Err(denied());
            }
            let source = grant("search-indexing", &current_user.user_id);
            return Ok(EngineAuthContext::for_search_indexing(
                PrincipalId::parse(&current_user.user_id)?,
                source,
                space.clone(),
                provider.clone(),
            )
            .with_principal_version(current_user.auth_version as u64)
            .with_space_versions(std::collections::BTreeMap::from([(
                space.clone(),
                (admission_epoch as u64, space_rev as u64),
            )])));
        }
        if matches!(credential, AuthenticatedCredential::ScheduledRun { .. }) {
            return self
                .scheduled_context(tx, current_user, credential, lock, keeper)
                .await;
        }
        match self
            .credential_authority(tx, current_user, credential, lock)
            .await?
        {
            CredentialAuthority::Human {
                credential, source, ..
            } => {
                self.human_context(
                    tx,
                    current_user,
                    credential,
                    source,
                    human_management,
                    ability_write,
                    lock,
                    space_filter,
                )
                .await
            }
            CredentialAuthority::Bearer {
                credential,
                source,
                scope,
                ability_write,
                selected_spaces,
            } => {
                let filtered_selected: Option<Vec<SpaceId>> = match (space_filter, &selected_spaces)
                {
                    (Some(filter), Some(selected)) => Some(
                        filter
                            .iter()
                            .filter(|id| selected.contains(*id))
                            .cloned()
                            .collect(),
                    ),
                    (Some(filter), None) => Some(filter.to_vec()),
                    (None, Some(selected)) => Some(selected.iter().cloned().collect()),
                    (None, None) => None,
                };
                let grants = self
                    .active_space_grants(tx, current_user, lock, filtered_selected.as_deref())
                    .await?;
                let mut spaces = grants.spaces;
                let instance_space = grants.instance_space;
                let narrowed = selected_spaces.is_some();
                if let Some(selected) = selected_spaces {
                    spaces.retain(|id, _| selected.contains(id));
                    if let Some(inst) = &instance_space
                        && !spaces.contains_key(inst)
                    {
                        let include_inst = !spaces.is_empty()
                            || (space_filter.is_some_and(|filter| filter.contains(inst))
                                && self
                                    .has_any_active_membership_in(tx, current_user, lock, &selected)
                                    .await?);
                        if include_inst {
                            spaces.insert(
                                inst.clone(),
                                SpaceGrant {
                                    role: SpaceRole::Viewer,
                                    read_classes: BTreeSet::from([
                                        notarium_core::classes::DocClass::Skill,
                                    ]),
                                    write_classes: BTreeSet::new(),
                                    project_root: None,
                                },
                            );
                        }
                    }
                }
                let auth = EngineAuthContext::for_bearer(
                    VerifiedBearer::attest(
                        PrincipalId::parse(&current_user.user_id)?,
                        source,
                        credential,
                        spaces,
                        scope,
                        ability_write,
                    )
                    .with_instance_space(instance_space)
                    .with_principal_version(current_user.auth_version as u64)
                    .with_space_versions(grants.space_versions),
                );
                Ok(if narrowed {
                    auth.mark_spaces_narrowed()
                } else {
                    auth
                })
            }
        }
    }
    pub(super) async fn credential_authority(
        &self,
        tx: &mut Transaction,
        current_user: &UsersRow,
        credential: AuthenticatedCredential,
        lock: bool,
    ) -> Result<CredentialAuthority, PortError> {
        if current_user.disabled_at.is_some() {
            return Err(denied());
        }
        let now = self.clock.now_ms()?;
        match credential {
            AuthenticatedCredential::ScheduledRun { .. }
            | AuthenticatedCredential::SearchIndexing { .. } => Err(denied()),
            AuthenticatedCredential::Session(id) => {
                let current = session(tx, id.as_str()).await?;
                live_session(&current, current_user, now)?;
                let source = grant("session", id.as_str());
                Ok(CredentialAuthority::Human {
                    credential: AuthenticatedCredential::Session(id),
                    source,
                    expires_at_ms: Some(current.expires_at),
                })
            }
            AuthenticatedCredential::TrustedNone => {
                if !matches!(&self.config.authentication,AuthenticationMode::TrustedNone{owner} if owner.as_str()==current_user.user_id)
                {
                    return Err(denied());
                }
                Ok(CredentialAuthority::Human {
                    credential: AuthenticatedCredential::TrustedNone,
                    source: grant("none", &current_user.user_id),
                    expires_at_ms: None,
                })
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
                Ok(CredentialAuthority::Bearer {
                    credential: BearerCredential::Pat(id),
                    source,
                    scope: bearer_scope(&current.scope)?,
                    ability_write: current.ability_write == 1,
                    selected_spaces: selected(
                        current.selected_spaces.as_deref(),
                        self.config.max_auth_spaces,
                    )?,
                })
            }
            AuthenticatedCredential::OAuth {
                token,
                grant: grant_id,
                family,
            } => {
                let current = access(tx, token.as_str()).await?;
                let consent = oauth_grant(tx, grant_id.as_str()).await?;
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
                if let Some(id) = &family {
                    let family = if lock {
                        rows!(tx,OauthRefreshFamiliesRow,fetch_optional,"SELECT * FROM oauth_refresh_families WHERE family_id=$1","SELECT * FROM v1_control.oauth_refresh_families WHERE family_id=$1 FOR SHARE";id.as_str())?.ok_or_else(denied)?
                    } else {
                        rows!(tx,OauthRefreshFamiliesRow,fetch_optional,"SELECT * FROM oauth_refresh_families WHERE family_id=$1","SELECT * FROM v1_control.oauth_refresh_families WHERE family_id=$1";id.as_str())?.ok_or_else(denied)?
                    };
                    if family.grant_id != consent.grant_id || family.revoked_at.is_some() {
                        return Err(denied());
                    }
                }
                let scope = match (bearer_scope(&current.scope)?, bearer_scope(&consent.scope)?) {
                    (BearerScope::Write, BearerScope::Write) => BearerScope::Write,
                    _ => BearerScope::Read,
                };
                let token_spaces = selected(
                    current.selected_spaces.as_deref(),
                    self.config.max_auth_spaces,
                )?;
                let consent_spaces = selected(
                    consent.selected_spaces.as_deref(),
                    self.config.max_auth_spaces,
                )?;
                let selected_spaces = match (token_spaces, consent_spaces) {
                    (Some(mut token), Some(consent)) => {
                        token.retain(|id| consent.contains(id));
                        Some(token)
                    }
                    (token, consent) => token.or(consent),
                };
                Ok(CredentialAuthority::Bearer {
                    credential: BearerCredential::OAuth {
                        token,
                        grant: grant_id,
                        family,
                    },
                    source: grant("oauth", &consent.grant_id),
                    scope,
                    ability_write: current.ability_write == 1 && consent.ability_write == 1,
                    selected_spaces,
                })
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
                        SpaceKind::Instance => return Err(access_denied()),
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
                        None,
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
        let resolved = budget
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
            .await;
        let (auth, wrote) = match resolved {
            Ok(ok) => ok,
            Err(err) => {
                budget.rollback_tx(tx).await;
                return Err(err);
            }
        };
        if wrote {
            budget.commit_tx(tx).await?;
        } else {
            budget.rollback_tx(tx).await;
        }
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
                    AuthenticatedCredential::Session(AuthSessionId::parse_v1(&current.session_id)?);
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
                        None,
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
                        None,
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
                    grant: OAuthGrantId::parse_v1(&current.grant_id)?,
                    family: current
                        .family_id
                        .as_deref()
                        .map(OAuthFamilyId::parse_v1)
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
                        None,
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
    ) -> Result<(EngineAuthContext, bool), PortError> {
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
                    AuthenticatedCredential::Session(AuthSessionId::parse_v1(&current.session_id)?);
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
                        None,
                    )
                    .await?;
                let now = self.clock.now_ms()?;
                let wrote = if current.last_used_at <= now.saturating_sub(TOUCH_WINDOW_MS) {
                    let expiry = now
                        .checked_add(30 * 24 * 60 * 60 * 1000)
                        .ok_or_else(|| invalid(ValidationReason::InvalidTimestamp))?;
                    let updated = execute!(tx,
                        "UPDATE sessions SET last_used_at=$1,expires_at=$2 WHERE session_id=$3 AND revoked_at IS NULL AND expires_at>$1",
                        "UPDATE v1_control.sessions SET last_used_at=$1,expires_at=$2 WHERE session_id=$3 AND revoked_at IS NULL AND expires_at>$1"; now, expiry, &current.session_id)?;
                    if updated != 1 {
                        return Err(denied());
                    }
                    true
                } else {
                    false
                };
                Ok((auth, wrote))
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
                        None,
                    )
                    .await?;
                let now = self.clock.now_ms()?;
                let wrote = if current
                    .last_used_at
                    .is_none_or(|time| time <= now.saturating_sub(TOUCH_WINDOW_MS))
                {
                    execute!(tx,"UPDATE pats SET last_used_at=$1 WHERE token_id=$2","UPDATE v1_control.pats SET last_used_at=$1 WHERE token_id=$2"; now, id)?;
                    true
                } else {
                    false
                };
                Ok((auth, wrote))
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
                    grant: OAuthGrantId::parse_v1(&current.grant_id)?,
                    family: current
                        .family_id
                        .as_deref()
                        .map(OAuthFamilyId::parse_v1)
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
                        None,
                    )
                    .await?;
                let now = self.clock.now_ms()?;
                let wrote = if current
                    .last_used_at
                    .is_none_or(|time| time <= now.saturating_sub(TOUCH_WINDOW_MS))
                {
                    execute!(tx,"UPDATE oauth_access_tokens SET last_used_at=$1 WHERE token_id=$2","UPDATE v1_control.oauth_access_tokens SET last_used_at=$1 WHERE token_id=$2"; now, id)?;
                    true
                } else {
                    false
                };
                Ok((auth, wrote))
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
                    self.credential_context(
                        rtx.inner_mut(),
                        &current,
                        AuthenticatedCredential::TrustedNone,
                        perimeter.human_management(),
                        perimeter.human_management() && perimeter.ability_write(),
                        false,
                        None,
                        false,
                        None,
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
        let enqueued = match budget
            .run(
                async {
                    let current_user = user(tx.inner_mut(), &observed.user_id).await?;
                    let current = session(tx.inner_mut(), &observed.session_id).await?;
                    check_digest(&current.token_hash, &digest)?;
                    if current.revoked_at.is_none() {
                        let now = self.clock.now_ms()?;
                        live_session(&current, &current_user, now)?;
                        execute!(
                            tx.inner_mut(),
                            "UPDATE sessions SET revoked_at=$1 WHERE session_id=$2",
                            "UPDATE v1_control.sessions SET revoked_at=$1 WHERE session_id=$2";
                            now,
                            &current.session_id
                        )?;
                        super::outbox::enqueue_at(
                            tx.inner_mut(),
                            event.clone(),
                            RevocationSelector::Session(AuthSessionId::parse_v1(
                                &current.session_id,
                            )?),
                            RevocationReason::Logout,
                            next(current.auth_version)?.max(1),
                            now,
                        )
                        .await?;
                        Ok(vec![event.clone()])
                    } else {
                        // A revoked credential can resume only its own exact logout.
                        rows!(
                            tx.inner_mut(),
                            RevocationEventsRow,
                            fetch_optional,
                            "SELECT * FROM revocation_events WHERE event_id=$1",
                            "SELECT * FROM v1_control.revocation_events WHERE event_id=$1";
                            event.as_str()
                        )?
                        .ok_or_else(denied)?;
                        Ok(Vec::new())
                    }
                },
                CommitEffect::NotCommitted,
            )
            .await
        {
            Ok(enqueued) => enqueued,
            Err(err) => {
                budget.rollback_tx(tx).await;
                return Err(err);
            }
        };
        if enqueued.is_empty() {
            budget.rollback_tx(tx).await;
            let _ = self.flush_event(&budget, &event).await?;
        } else {
            self.commit_revocations(tx, &budget, &enqueued).await?;
        }
        Ok(())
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
