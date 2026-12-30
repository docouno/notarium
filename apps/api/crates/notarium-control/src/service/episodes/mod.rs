//! Lightweight owner-bound agent sessions.
use super::{
    ControlService,
    authority::*,
    commands::{Command, SavedResult},
    metadata::hidden,
};
use crate::{
    error::invalid,
    store::{
        Transaction,
        lease::OperationBudget,
        statements::{execute, rows},
        target::*,
    },
};
use notarium_core::{
    DomainError,
    auth::{ChatAudience, PrincipalKind},
    error::{CommitEffect, PortError, ValidationReason},
    ids::*,
    model::FolderRef,
    ports::{control::*, *},
};
use serde::{Deserialize, Serialize};

pub(crate) const SESSION_BY_OWNER_NAME_SQLITE_SQL: &str =
    "SELECT * FROM agent_sessions WHERE owner_id=$1 AND name=$2";
pub(crate) const SESSION_BY_OWNER_NAME_POSTGRES_SQL: &str =
    "SELECT * FROM v1_control.agent_sessions WHERE owner_id=$1 AND name=$2";

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) enum Started {
    New(EpisodeId),
    Resumed(EpisodeId),
}

pub(super) fn stored_project_ref(row: &AgentSessionsRow) -> Result<Option<FolderRef>, PortError> {
    row.project_id
        .as_deref()
        .map(|raw| {
            serde_json::from_str::<FolderRef>(raw)
                .map_err(|_| invalid(ValidationReason::InvalidState))
        })
        .transpose()
}

fn encode_project_ref(project: Option<&FolderRef>) -> Result<Option<String>, PortError> {
    project
        .map(|reference| {
            serde_json::to_string(reference).map_err(|_| invalid(ValidationReason::InvalidQuery))
        })
        .transpose()
}

pub(super) fn episode_project_admitted(
    auth: &notarium_core::auth::EngineAuthContext,
    personal_space: Option<&str>,
    project: Option<&FolderRef>,
    episode_name: Option<&str>,
    shared_chat_episode: Option<&EpisodeId>,
) -> bool {
    if matches!(auth.kind(), PrincipalKind::Keeper(_)) {
        return false;
    }
    if matches!(auth.kind(), PrincipalKind::AgentRun(_))
        && auth.in_app_provider().is_some()
        && !(shared_chat_episode.is_some() && auth.chat_episode() == shared_chat_episode)
    {
        return false;
    }
    if matches!(auth.kind(), PrincipalKind::AgentRun(_))
        && auth.chat_audience() == Some(ChatAudience::Shared)
    {
        return shared_chat_episode.is_some()
            && auth.chat_episode() == shared_chat_episode
            && match project {
                Some(reference) => {
                    auth.can_access_project(&reference.space_id, &reference.folder_id)
                }
                None => {
                    !auth.is_explicitly_project_pinned()
                        && auth
                            .spaces()
                            .keys()
                            .all(|id| auth.is_instance_space(id) || auth.can_access_space_wide(id))
                        && auth
                            .spaces()
                            .keys()
                            .any(|id| !auth.is_instance_space(id) && auth.can_access_space_wide(id))
                        && auth
                            .pinned_write_space()
                            .is_some_and(|ws| auth.can_access_space_wide(ws))
                        && auth.in_app_provider().is_none_or(|iap| {
                            iap.primary_project.is_none()
                                && auth.can_access_space_wide(&iap.primary_space)
                        })
                        && episode_name.is_none()
                }
            };
    }
    match project {
        Some(reference) => auth.can_access_project(&reference.space_id, &reference.folder_id),
        None => {
            if !auth
                .spaces()
                .iter()
                .any(|(id, grant)| !auth.is_instance_space(id) && !grant.read_classes.is_empty())
            {
                return false;
            }
            let explicit_pin = auth.is_explicitly_project_pinned()
                || auth
                    .pinned_write_space()
                    .is_some_and(|ws| !auth.can_access_space_wide(ws));
            let provider_pin = auth.in_app_provider().is_some_and(|iap| {
                iap.primary_project.is_some() || !auth.can_access_space_wide(&iap.primary_space)
            });
            let project_restricted = explicit_pin || provider_pin;
            if project_restricted {
                return false;
            }
            if matches!(auth.kind(), PrincipalKind::AgentRun(_))
                && shared_chat_episode.is_some()
                && auth.chat_episode() == shared_chat_episode
                && episode_name.is_none()
                && auth
                    .pinned_write_space()
                    .is_some_and(|ws| auth.can_access_space_wide(ws))
            {
                return true;
            }
            if !auth.is_space_narrowed() {
                return true;
            }
            if let Some(ps) = personal_space
                && let Ok(ps_id) = SpaceId::parse(ps)
                && auth.can_access_space_wide(&ps_id)
            {
                return true;
            }
            false
        }
    }
}

fn is_episode_scope_narrowed(auth: &notarium_core::auth::EngineAuthContext) -> bool {
    auth.is_space_narrowed()
        || auth.is_explicitly_project_pinned()
        || auth.in_app_provider().is_some()
        || auth
            .spaces()
            .iter()
            .any(|(id, grant)| !auth.is_instance_space(id) && grant.project_root.is_some())
        || (matches!(auth.kind(), PrincipalKind::AgentRun(_))
            && auth.chat_audience() == Some(ChatAudience::Shared))
}

/// Named sessions share a unique `(owner_id, name)` namespace across the whole
/// account; restrict lookup/creation by name to account-wide (unnarrowed)
/// credentials so narrowed callers cannot probe session names outside their
/// granted Spaces or projects.
fn named_episode_admitted(auth: &notarium_core::auth::EngineAuthContext) -> bool {
    !matches!(auth.kind(), PrincipalKind::Keeper(_))
        && auth
            .spaces()
            .iter()
            .any(|(id, grant)| !auth.is_instance_space(id) && !grant.read_classes.is_empty())
        && !is_episode_scope_narrowed(auth)
}

pub(super) fn episode_visible_to_narrowed(
    auth: &notarium_core::auth::EngineAuthContext,
    personal_space: Option<&str>,
    project: Option<&FolderRef>,
    episode_name: Option<&str>,
    shared_chat_episode: Option<&EpisodeId>,
) -> bool {
    if matches!(auth.kind(), PrincipalKind::Keeper(_))
        || !auth
            .spaces()
            .iter()
            .any(|(id, grant)| !auth.is_instance_space(id) && !grant.read_classes.is_empty())
    {
        return false;
    }
    if is_episode_scope_narrowed(auth) {
        episode_project_admitted(
            auth,
            personal_space,
            project,
            episode_name,
            shared_chat_episode,
        )
    } else {
        true
    }
}

fn validate_name(value: Option<&str>) -> Result<(), PortError> {
    if value.is_some_and(|value| {
        value.is_empty() || value.chars().count() > 128 || value.contains('\0')
    }) {
        return Err(invalid(ValidationReason::InvalidQuery));
    }
    Ok(())
}

pub(super) async fn episode(
    tx: &mut Transaction,
    owner: &PrincipalId,
    id: &EpisodeId,
) -> Result<AgentSessionsRow, PortError> {
    rows!(
        tx,
        AgentSessionsRow,
        fetch_optional,
        "SELECT * FROM agent_sessions WHERE owner_id=$1 AND session_id=$2",
        "SELECT * FROM v1_control.agent_sessions WHERE owner_id=$1 AND session_id=$2";
        owner.as_str(),
        id.as_str()
    )?
    .ok_or_else(|| DomainError::ResourceNotFound.into())
}

async fn session_by_name(
    tx: &mut Transaction,
    owner: &str,
    name: &str,
) -> Result<Option<AgentSessionsRow>, PortError> {
    rows!(
        tx,
        AgentSessionsRow,
        fetch_optional,
        SESSION_BY_OWNER_NAME_SQLITE_SQL,
        SESSION_BY_OWNER_NAME_POSTGRES_SQL;
        owner,
        name
    )
}

async fn bump_owner(tx: &mut Transaction, owner: &UsersRow) -> Result<ControlRevision, PortError> {
    let revision = next(owner.revision)?;
    execute!(
        tx,
        "UPDATE users SET revision=$1 WHERE user_id=$2",
        "UPDATE v1_control.users SET revision=$1 WHERE user_id=$2";
        revision,
        &owner.user_id
    )?;
    Ok(ControlRevision::new(revision as u64)?)
}

pub(in super::super) struct LoadedEpisodeDb {
    pub(in super::super) row: AgentSessionsRow,
    active_role: Option<AbilityRef>,
}

enum LoadedStartedDb {
    New(LoadedEpisodeDb),
    Resumed(LoadedEpisodeDb),
}

enum PrecheckedOldProject {
    Live(FolderRef),
    Unavailable(FolderRef),
    Error(PortError),
}

fn check_expected_episode_project(
    expected: &ExpectedEpisodeProject,
    old_project: Option<&FolderRef>,
    prechecked: Option<&PrecheckedOldProject>,
) -> Result<(), PortError> {
    match expected {
        ExpectedEpisodeProject::Unavailable => {
            let Some(stored) = old_project else {
                return Err(invalid(ValidationReason::ScopeMismatch));
            };
            match prechecked {
                Some(PrecheckedOldProject::Unavailable(checked)) if checked == stored => Ok(()),
                Some(PrecheckedOldProject::Error(err)) => Err(err.clone()),
                _ => Err(invalid(ValidationReason::ScopeMismatch)),
            }
        }
        other => {
            if !other.matches(old_project) {
                return Err(invalid(ValidationReason::ScopeMismatch));
            }
            Ok(())
        }
    }
}

impl ControlService {
    pub(in super::super) async fn load_episode_db(
        &self,
        tx: &mut Transaction,
        ctx: &AccountContext,
        id: &EpisodeId,
    ) -> Result<LoadedEpisodeDb, PortError> {
        self.load_episode_db_with_mode(tx, ctx, id, true).await
    }

    pub(in super::super) async fn load_episode_db_strict(
        &self,
        tx: &mut Transaction,
        ctx: &AccountContext,
        id: &EpisodeId,
    ) -> Result<LoadedEpisodeDb, PortError> {
        self.load_episode_db_with_mode(tx, ctx, id, false).await
    }

    async fn load_episode_db_with_mode(
        &self,
        tx: &mut Transaction,
        ctx: &AccountContext,
        id: &EpisodeId,
        allow_shared_unnamed_chat: bool,
    ) -> Result<LoadedEpisodeDb, PortError> {
        let row = episode(tx, ctx.auth().principal(), id).await?;
        let owner = user_read(tx, ctx.auth().principal().as_str()).await?;
        self.finish_loaded_row(ctx, &owner, row, allow_shared_unnamed_chat.then_some(id))
    }

    fn finish_loaded_row(
        &self,
        ctx: &AccountContext,
        owner: &UsersRow,
        row: AgentSessionsRow,
        shared_chat_episode: Option<&EpisodeId>,
    ) -> Result<LoadedEpisodeDb, PortError> {
        if row.owner_id != ctx.auth().principal().as_str() {
            return Err(DomainError::ResourceNotFound.into());
        }
        if !episode_visible_to_narrowed(
            ctx.auth(),
            owner.personal_space_id.as_deref(),
            stored_project_ref(&row)?.as_ref(),
            row.name.as_deref(),
            shared_chat_episode,
        ) {
            return Err(DomainError::ResourceNotFound.into());
        }
        let active_role = row
            .active_role_id
            .as_deref()
            .map(|value| {
                serde_json::from_str::<AbilityRef>(value)
                    .map_err(|_| invalid(ValidationReason::InvalidState))
            })
            .transpose()?;
        Ok(LoadedEpisodeDb { row, active_role })
    }

    pub(in super::super) async fn resolve_episode_catalog(
        &self,
        ctx: &AccountContext,
        loaded: LoadedEpisodeDb,
    ) -> Result<(AgentEpisode, Option<AbilityRef>), PortError> {
        let LoadedEpisodeDb { row, active_role } = loaded;
        if row.owner_id != ctx.auth().principal().as_str() {
            return Err(DomainError::ResourceNotFound.into());
        }
        let mut diagnostics = Vec::new();
        let mut unavailable_project_space = None;
        let project_hint = match stored_project_ref(&row)? {
            Some(reference) => match self.catalog_project(ctx, &reference).await {
                Ok(_) => Some(reference),
                Err(error) if hidden(&error) => {
                    diagnostics.push(EpisodeDiagnostic::ProjectUnavailable);
                    unavailable_project_space = ctx
                        .auth()
                        .spaces()
                        .contains_key(&reference.space_id)
                        .then_some(reference.space_id);
                    None
                }
                Err(error) => return Err(error),
            },
            None => None,
        };
        let role_to_check_mute = if let Some(reference) = active_role {
            match self
                .check_active_role_catalog(ctx, &reference, project_hint.as_ref())
                .await?
            {
                Some(summary) => Some(summary.reference),
                None => {
                    diagnostics.push(EpisodeDiagnostic::RoleUnavailable);
                    None
                }
            }
        } else {
            None
        };
        let id = EpisodeId::parse(&row.session_id)?;
        Ok((
            AgentEpisode {
                id,
                owner: ctx.auth().principal().clone(),
                name: row.name,
                active_role: None,
                project_hint,
                unavailable_project_space,
                updated_at_ms: row.updated_at,
                diagnostics,
            },
            role_to_check_mute,
        ))
    }

    async fn finish_episode_projection(
        &self,
        budget: &OperationBudget,
        effect: CommitEffect,
        ctx: &AccountContext,
        loaded: LoadedEpisodeDb,
    ) -> Result<AgentEpisode, PortError> {
        let (mut episode, role_to_check_mute) = budget
            .run(self.resolve_episode_catalog(ctx, loaded), effect)
            .await?;
        if let Some(reference) = role_to_check_mute {
            let mut rtx = self.store.read(budget.clone()).await?;
            let muted = budget
                .run(
                    super::abilities::is_ability_muted_db(
                        rtx.inner_mut(),
                        ctx.auth().principal(),
                        &reference.identity,
                    ),
                    effect,
                )
                .await;
            budget.run(rtx.finish(), effect).await?;
            if !muted? {
                episode.active_role = Some(reference);
            } else {
                episode.diagnostics.push(EpisodeDiagnostic::RoleUnavailable);
            }
        }
        Ok(episode)
    }

    async fn load_started_db(
        &self,
        tx: &mut Transaction,
        ctx: &AccountContext,
        result: Started,
    ) -> Result<LoadedStartedDb, PortError> {
        Ok(match result {
            Started::New(id) => {
                LoadedStartedDb::New(self.load_episode_db_strict(tx, ctx, &id).await?)
            }
            Started::Resumed(id) => {
                LoadedStartedDb::Resumed(self.load_episode_db_strict(tx, ctx, &id).await?)
            }
        })
    }

    pub async fn get_episode(
        &self,
        ctx: AccountContext,
        id: EpisodeId,
    ) -> Result<AgentEpisode, PortError> {
        let budget = OperationBudget::new(ctx.budget.clone());
        let (mut rtx, auth) = self
            .open_revalidated_read(&budget, &ctx.budget.request, ctx.auth())
            .await?;
        let current = AccountContext::new(auth, budget.context(ctx.budget.request.clone()));
        let loaded = budget
            .run(
                self.load_episode_db(rtx.inner_mut(), &current, &id),
                CommitEffect::NotCommitted,
            )
            .await;
        budget.run(rtx.finish(), CommitEffect::NotCommitted).await?;
        self.finish_episode_projection(&budget, CommitEffect::NotCommitted, &current, loaded?)
            .await
    }

    pub async fn episode_project_hint(
        &self,
        ctx: AccountContext,
        id: EpisodeId,
    ) -> Result<Option<FolderRef>, PortError> {
        let budget = OperationBudget::new(ctx.budget.clone());
        if matches!(
            ctx.auth().kind(),
            notarium_core::auth::PrincipalKind::Keeper(_)
        ) {
            let map_keeper_err = |err: PortError| match err {
                PortError::Domain(DomainError::Provider {
                    error: ProviderErrorCode::Unavailable,
                }) => denied(),
                other => other,
            };
            if matches!(
                ctx.auth().credential(),
                Some(notarium_core::auth::AuthenticatedCredential::ScheduledRun { .. })
            ) {
                self.revalidate_keeper_control_only(ctx.auth(), &budget)
                    .await
                    .map_err(map_keeper_err)?;
            } else {
                let (rtx, _) = self
                    .open_revalidated_read(&budget, &ctx.budget.request, ctx.auth())
                    .await
                    .map_err(map_keeper_err)?;
                budget.run(rtx.finish(), CommitEffect::NotCommitted).await?;
            }
            return Err(DomainError::ResourceNotFound.into());
        }
        let (mut rtx, auth) = self
            .open_revalidated_read(&budget, &ctx.budget.request, ctx.auth())
            .await?;
        let current = AccountContext::new(auth, budget.context(ctx.budget.request.clone()));
        let loaded = budget
            .run(
                self.load_episode_db(rtx.inner_mut(), &current, &id),
                CommitEffect::NotCommitted,
            )
            .await;
        budget.run(rtx.finish(), CommitEffect::NotCommitted).await?;
        let loaded = loaded?;
        if loaded.row.owner_id != current.auth().principal().as_str() {
            return Err(DomainError::ResourceNotFound.into());
        }
        stored_project_ref(&loaded.row)
    }

    pub async fn get_episode_by_name(
        &self,
        ctx: AccountContext,
        episode_name: String,
    ) -> Result<Option<AgentEpisode>, PortError> {
        validate_name(Some(&episode_name))?;
        let budget = OperationBudget::new(ctx.budget.clone());
        let (mut rtx, auth) = self
            .open_revalidated_read(&budget, &ctx.budget.request, ctx.auth())
            .await?;
        let current = AccountContext::new(auth, budget.context(ctx.budget.request.clone()));
        let loaded = budget
            .run(
                async {
                    let auth = current.auth();
                    if !named_episode_admitted(auth) {
                        return Err(DomainError::ResourceNotFound.into());
                    }
                    let owner =
                        user_read(rtx.inner_mut(), current.auth().principal().as_str()).await?;
                    let Some(row) =
                        session_by_name(rtx.inner_mut(), &owner.user_id, &episode_name).await?
                    else {
                        return Ok(None);
                    };
                    self.finish_loaded_row(&current, &owner, row, None)
                        .map(Some)
                },
                CommitEffect::NotCommitted,
            )
            .await;
        budget.run(rtx.finish(), CommitEffect::NotCommitted).await?;
        match loaded? {
            Some(loaded) => self
                .finish_episode_projection(&budget, CommitEffect::NotCommitted, &current, loaded)
                .await
                .map(Some),
            None => Ok(None),
        }
    }

    async fn precheck_episode_role(
        &self,
        current: &AccountContext,
        budget: &OperationBudget,
        role: &AbilityRef,
    ) -> Result<AbilitySummary, PortError> {
        if !super::abilities::role_admitted_by_auth(current.auth(), role) {
            return Err(DomainError::ResourceNotFound.into());
        }
        match budget
            .run(
                self.catalog
                    .ability_summary(current.clone(), role.identity.clone()),
                CommitEffect::NotCommitted,
            )
            .await
        {
            Ok(summary)
                if summary.reference == *role
                    && summary.kind == notarium_core::classes::AbilityKind::Role
                    && summary.lifecycle == notarium_core::model::Lifecycle::Active
                    && summary.healthy =>
            {
                Ok(summary)
            }
            Ok(_) => Err(DomainError::ResourceNotFound.into()),
            Err(error) if hidden(&error) => Err(DomainError::ResourceNotFound.into()),
            Err(error) => Err(error),
        }
    }

    pub async fn start_or_resume_episode(
        &self,
        ctx: AccountContext,
        request: AccountMutation<StartEpisode>,
    ) -> Result<ControlCommit<EpisodeStartResult>, PortError> {
        Box::pin(self.start_or_resume_episode_inner(ctx, request)).await
    }

    async fn start_or_resume_episode_inner(
        &self,
        ctx: AccountContext,
        request: AccountMutation<StartEpisode>,
    ) -> Result<ControlCommit<EpisodeStartResult>, PortError> {
        if !ctx.auth().is_external_principal() {
            return Err(DomainError::AccessDenied.into());
        }
        if request.input.active_role.is_some()
            && (ctx.auth().bearer_scope() == Some(BearerScope::Read)
                || ctx.auth().chat_audience() == Some(ChatAudience::Shared))
        {
            return Err(DomainError::AccessDenied.into());
        }
        if ctx.auth().taint().is_tainted() {
            return Err(DomainError::CrossSpaceTainted.into());
        }
        match &request.input.selector {
            EpisodeSelector::New { name: value, .. } => validate_name(value.as_deref())?,
            EpisodeSelector::Name(value) => validate_name(Some(value))?,
            EpisodeSelector::Id(_) => (),
        }
        let command = Command::new(request.identity, "start-episode", &request.input)?;
        command.require(ctx.auth().principal(), ctx.auth().principal())?;
        let budget = OperationBudget::new(ctx.budget.clone());
        let needs_project_precheck = request.input.project_hint.is_some();
        let needs_preserved_precheck = request.input.active_role.is_some()
            || matches!(
                request.input.expected_project_hint,
                ExpectedEpisodeProject::Unavailable
            );
        let (prechecked_project, prechecked_role, prechecked_preserved) =
            if needs_project_precheck || needs_preserved_precheck {
                let current_pre = self.current_account(&ctx, &budget).await?;
                let project_check =
                    if needs_project_precheck && let Some(project) = &request.input.project_hint {
                        budget
                            .run(
                                self.catalog_project(&current_pre, project),
                                CommitEffect::NotCommitted,
                            )
                            .await
                            .map(|_| ())
                    } else {
                        Ok(())
                    };
                let preserved = if needs_preserved_precheck {
                    let existing_row = match &request.input.selector {
                        EpisodeSelector::Id(id) => {
                            let mut rtx = self.store.read(budget.clone()).await?;
                            let res = budget
                                .run(
                                    episode(rtx.inner_mut(), current_pre.auth().principal(), id),
                                    CommitEffect::NotCommitted,
                                )
                                .await;
                            budget.run(rtx.finish(), CommitEffect::NotCommitted).await?;
                            match res {
                                Ok(row) => Some(row),
                                Err(PortError::Domain(DomainError::ResourceNotFound)) => None,
                                Err(error) => return Err(error),
                            }
                        }
                        EpisodeSelector::Name(name) => {
                            if !named_episode_admitted(current_pre.auth()) {
                                None
                            } else {
                                let mut rtx = self.store.read(budget.clone()).await?;
                                let res = budget
                                    .run(
                                        session_by_name(
                                            rtx.inner_mut(),
                                            current_pre.auth().principal().as_str(),
                                            name,
                                        ),
                                        CommitEffect::NotCommitted,
                                    )
                                    .await;
                                budget.run(rtx.finish(), CommitEffect::NotCommitted).await?;
                                res?
                            }
                        }
                        EpisodeSelector::New { .. } => None,
                    };
                    match existing_row {
                        Some(row) => match stored_project_ref(&row) {
                            Ok(Some(reference)) => {
                                let checked = if needs_project_precheck
                                    && request.input.project_hint.as_ref() == Some(&reference)
                                {
                                    match &project_check {
                                        Ok(()) => PrecheckedOldProject::Live(reference),
                                        Err(error) if hidden(error) => {
                                            PrecheckedOldProject::Unavailable(reference)
                                        }
                                        Err(error) => PrecheckedOldProject::Error(error.clone()),
                                    }
                                } else {
                                    match budget
                                        .run(
                                            self.catalog_project(&current_pre, &reference),
                                            CommitEffect::NotCommitted,
                                        )
                                        .await
                                    {
                                        Ok(_) => PrecheckedOldProject::Live(reference),
                                        Err(error) if hidden(&error) => {
                                            PrecheckedOldProject::Unavailable(reference)
                                        }
                                        Err(error) => PrecheckedOldProject::Error(error),
                                    }
                                };
                                Some(checked)
                            }
                            Ok(None) => None,
                            Err(error) => Some(PrecheckedOldProject::Error(error)),
                        },
                        None => None,
                    }
                } else {
                    None
                };
                let role_check = if let Some(role) = &request.input.active_role {
                    self.precheck_episode_role(&current_pre, &budget, role)
                        .await
                        .map(Some)
                } else {
                    Ok(None)
                };
                (project_check, role_check, preserved)
            } else {
                (Ok(()), Ok(None), None)
            };
        let keeper = self
            .precheck_keeper_catalog(ctx.auth(), &budget, &ctx.budget.request)
            .await?;
        let mut tx = self.store.write(budget.clone()).await?;
        let outcome = budget
            .run(
                async {
                    let auth = self
                        .revalidate_with_keeper(tx.inner_mut(), ctx.auth(), keeper.as_ref())
                        .await?;
                    if !auth.is_external_principal() {
                        return Err(DomainError::AccessDenied.into());
                    }
                    if request.input.active_role.is_some()
                        && (auth.bearer_scope() == Some(BearerScope::Read)
                            || auth.chat_audience() == Some(ChatAudience::Shared))
                    {
                        return Err(DomainError::AccessDenied.into());
                    }
                    if auth.taint().is_tainted() {
                        return Err(DomainError::CrossSpaceTainted.into());
                    }
                    let current =
                        AccountContext::new(auth, budget.context(ctx.budget.request.clone()));
                    let owner = user(tx.inner_mut(), current.auth().principal().as_str()).await?;
                    if let Some((revision, saved)) =
                        command.replay::<Started>(tx.inner_mut()).await?
                    {
                        let matches_selector = match (&request.input.selector, &saved.value) {
                            (
                                EpisodeSelector::New { requested, .. },
                                Started::New(actual),
                            ) => actual == requested,
                            (EpisodeSelector::Id(expected), Started::Resumed(actual)) => {
                                actual == expected
                            }
                            (EpisodeSelector::Name(_), Started::New(_) | Started::Resumed(_)) => {
                                true
                            }
                            _ => false,
                        };
                        if !matches_selector {
                            return Err(invalid(ValidationReason::InvalidState));
                        }
                        let loaded = self
                            .load_started_db(tx.inner_mut(), &current, saved.value)
                            .await?;
                        return Ok((revision, current, None, Some(loaded)));
                    }
                    if matches!(
                        request.input.selector,
                        EpisodeSelector::Name(_) | EpisodeSelector::New { name: Some(_), .. }
                    ) && !named_episode_admitted(current.auth())
                    {
                        return Err(DomainError::ResourceNotFound.into());
                    }
                    let now = self.clock.now_ms()?;
                    let validate_create_preconditions = async |tx: &mut Transaction,
                                                               chosen_name: Option<&str>,
                                                               prechecked_project: Result<(), PortError>,
                                                               prechecked_role: Result<Option<AbilitySummary>, PortError>|
                           -> Result<Option<String>, PortError> {
                        if !request
                            .input
                            .expected_project_hint
                            .matches(request.input.project_hint.as_ref())
                        {
                            return Err(invalid(ValidationReason::ScopeMismatch));
                        }
                        prechecked_project?;
                        if !episode_project_admitted(
                            current.auth(),
                            owner.personal_space_id.as_deref(),
                            request.input.project_hint.as_ref(),
                            chosen_name,
                            None,
                        ) {
                            return Err(DomainError::ResourceNotFound.into());
                        }
                        if let Some(summary) = prechecked_role? {
                            if !super::abilities::role_admitted_by_auth(
                                current.auth(),
                                &summary.reference,
                            ) || !super::abilities::role_scope_matches_project(
                                &summary.reference.scope,
                                request.input.project_hint.as_ref(),
                            ) || super::abilities::is_ability_muted_db(
                                tx,
                                current.auth().principal(),
                                &summary.reference.identity,
                            )
                            .await?
                            {
                                return Err(DomainError::ResourceNotFound.into());
                            }
                            Ok(Some(
                                serde_json::to_string(&summary.reference)
                                    .map_err(|_| invalid(ValidationReason::InvalidQuery))?,
                            ))
                        } else {
                            Ok(None)
                        }
                    };
                    let mut validated_create_role: Option<Option<String>> = None;
                    let mut prechecked_project = Some(prechecked_project);
                    let mut prechecked_role = Some(prechecked_role);
                    let (existing, requested, chosen_name) = match &request.input.selector {
                        EpisodeSelector::New { requested, name } => {
                            let active_role_id = validate_create_preconditions(
                                tx.inner_mut(),
                                name.as_deref(),
                                prechecked_project.take().expect("project precheck"),
                                prechecked_role.take().expect("role precheck"),
                            )
                            .await?;
                            validated_create_role = Some(active_role_id);
                            if let Some(name_str) = name.as_deref()
                                && session_by_name(tx.inner_mut(), &owner.user_id, name_str)
                                    .await?
                                    .is_some()
                            {
                                return Err(invalid(ValidationReason::DuplicateKey));
                            }
                            (None, requested.clone(), name.clone())
                        }
                        EpisodeSelector::Id(id) => (
                            Some(episode(tx.inner_mut(), current.auth().principal(), id).await?),
                            id.clone(),
                            None,
                        ),
                        EpisodeSelector::Name(name) => {
                            let existing =
                                session_by_name(tx.inner_mut(), &owner.user_id, name).await?;
                            let requested = EpisodeId::from_bytes(crate::auth::token::random()?);
                            (existing, requested, Some(name.clone()))
                        }
                    };
                    let started = if let Some(old) = existing {
                        let old_project = stored_project_ref(&old)?;
                        if !episode_visible_to_narrowed(
                            current.auth(),
                            owner.personal_space_id.as_deref(),
                            old_project.as_ref(),
                            old.name.as_deref(),
                            None,
                        ) {
                            return Err(DomainError::ResourceNotFound.into());
                        }
                        if let Some(project) = &request.input.project_hint
                            && old_project.as_ref() != Some(project)
                        {
                            return Err(invalid(ValidationReason::ScopeMismatch));
                        }
                        check_expected_episode_project(
                            &request.input.expected_project_hint,
                            old_project.as_ref(),
                            prechecked_preserved.as_ref(),
                        )?;
                        if let Some(summary) = prechecked_role.take().expect("role precheck")? {
                            if let Some(preserved) = &old_project {
                                if needs_project_precheck
                                    && request.input.project_hint.as_ref() == Some(preserved)
                                {
                                    prechecked_project.take().expect("project precheck")?;
                                } else {
                                    match prechecked_preserved {
                                        Some(PrecheckedOldProject::Live(checked))
                                            if checked == *preserved => {}
                                        Some(PrecheckedOldProject::Error(error)) => {
                                            return Err(error);
                                        }
                                        _ => {
                                            return Err(DomainError::ResourceNotFound.into());
                                        }
                                    }
                                }
                            }
                            if !super::abilities::role_admitted_by_auth(
                                current.auth(),
                                &summary.reference,
                            ) || !super::abilities::role_scope_matches_project(
                                &summary.reference.scope,
                                old_project.as_ref(),
                            ) || super::abilities::is_ability_muted_db(
                                tx.inner_mut(),
                                current.auth().principal(),
                                &summary.reference.identity,
                            )
                            .await?
                            {
                                return Err(DomainError::ResourceNotFound.into());
                            }
                            let active_role_id = serde_json::to_string(&summary.reference)
                                .map_err(|_| invalid(ValidationReason::InvalidQuery))?;
                            TargetRecord::from(AgentSessionsRow {
                                session_id: old.session_id.clone(),
                                owner_id: old.owner_id.clone(),
                                name: old.name.clone(),
                                project_id: old.project_id.clone(),
                                active_role_id: Some(active_role_id.clone()),
                                updated_at: now,
                            })
                            .validate()?;
                            execute!(
                                tx.inner_mut(),
                                "UPDATE agent_sessions SET active_role_id=$1,updated_at=$2 WHERE session_id=$3",
                                "UPDATE v1_control.agent_sessions SET active_role_id=$1,updated_at=$2 WHERE session_id=$3";
                                &active_role_id,
                                now,
                                &old.session_id
                            )?;
                        } else {
                            execute!(
                                tx.inner_mut(),
                                "UPDATE agent_sessions SET updated_at=$1 WHERE session_id=$2",
                                "UPDATE v1_control.agent_sessions SET updated_at=$1 WHERE session_id=$2";
                                now,
                                &old.session_id
                            )?;
                        }
                        Started::Resumed(EpisodeId::parse(&old.session_id)?)
                    } else {
                        let active_role_id = match validated_create_role {
                            Some(role_id) => role_id,
                            None => {
                                validate_create_preconditions(
                                    tx.inner_mut(),
                                    chosen_name.as_deref(),
                                    prechecked_project.take().expect("project precheck"),
                                    prechecked_role.take().expect("role precheck"),
                                )
                                .await?
                            }
                        };
                        let collision = rows!(
                            tx.inner_mut(),
                            AgentSessionsRow,
                            fetch_optional,
                            "SELECT * FROM agent_sessions WHERE session_id=$1",
                            "SELECT * FROM v1_control.agent_sessions WHERE session_id=$1";
                            requested.as_str()
                        )?;
                        if collision.is_some() {
                            return Err(DomainError::ResourceNotFound.into());
                        }
                        let row = AgentSessionsRow {
                            session_id: requested.to_string(),
                            owner_id: owner.user_id.clone(),
                            name: chosen_name,
                            project_id: encode_project_ref(request.input.project_hint.as_ref())?,
                            active_role_id,
                            updated_at: now,
                        };
                        let record = TargetRecord::from(row);
                        record.validate()?;
                        record.insert_or_conflict(tx.inner_mut()).await?;
                        Started::New(requested)
                    };
                    let revision = bump_owner(tx.inner_mut(), &owner).await?;
                    let saved = SavedResult {
                        value: started,
                        events: vec![],
                    };
                    command.save(tx.inner_mut(), revision, &saved, now).await?;
                    Ok((revision, current, Some(saved.value), None))
                },
                CommitEffect::NotCommitted,
            )
            .await;
        let (revision, current, started_value, replayed_loaded) = match outcome {
            Ok(outcome) => outcome,
            Err(err) => {
                budget.rollback_tx(tx).await;
                return Err(err);
            }
        };
        let replayed = replayed_loaded.is_some();
        if replayed {
            budget.rollback_tx(tx).await;
        } else {
            budget.commit_tx(tx).await?;
        }
        let read_effect = if replayed {
            CommitEffect::NotCommitted
        } else {
            CommitEffect::Unknown
        };
        let value = async {
            let loaded = match replayed_loaded {
                Some(loaded) => loaded,
                None => {
                    let started_value =
                        started_value.ok_or_else(|| invalid(ValidationReason::InvalidState))?;
                    let mut rtx = self.store.read(budget.clone()).await?;
                    let loaded = budget
                        .run(
                            self.load_started_db(rtx.inner_mut(), &current, started_value),
                            read_effect,
                        )
                        .await;
                    budget.run(rtx.finish(), read_effect).await?;
                    loaded?
                }
            };
            let value = match loaded {
                LoadedStartedDb::New(ep) => EpisodeStartResult::New(
                    self.finish_episode_projection(&budget, read_effect, &current, ep)
                        .await?,
                ),
                LoadedStartedDb::Resumed(ep) => EpisodeStartResult::Resumed(
                    self.finish_episode_projection(&budget, read_effect, &current, ep)
                        .await?,
                ),
            };
            Ok(value)
        }
        .await
        .map_err(|err| {
            if replayed {
                err
            } else {
                post_commit_episode_read_error(err)
            }
        })?;
        Ok(ControlCommit {
            value,
            revision,
            replayed,
        })
    }

    pub async fn update_episode(
        &self,
        ctx: AccountContext,
        request: AccountMutation<EpisodeMutation>,
    ) -> Result<ControlCommit<AgentEpisode>, PortError> {
        Box::pin(self.update_episode_inner(ctx, request)).await
    }

    async fn update_episode_inner(
        &self,
        ctx: AccountContext,
        request: AccountMutation<EpisodeMutation>,
    ) -> Result<ControlCommit<AgentEpisode>, PortError> {
        let (
            episode_id,
            project_hint,
            clear_project_hint,
            expected_project_hint,
            active_role,
            full_name,
        ) = match &request.input {
            EpisodeMutation::Full(update) => {
                if ctx.auth().bearer_scope() == Some(BearerScope::Read) {
                    return Err(DomainError::SpaceReadOnly.into());
                }
                if !ctx.auth().is_external_principal() {
                    return Err(DomainError::AccessDenied.into());
                }
                if ctx.auth().taint().is_tainted() {
                    return Err(DomainError::CrossSpaceTainted.into());
                }
                validate_name(update.name.as_deref())?;
                (
                    update.episode.clone(),
                    update.project_hint.clone(),
                    false,
                    notarium_core::ports::ExpectedEpisodeProject::Any,
                    update.active_role.clone(),
                    Some(update.name.clone()),
                )
            }
            EpisodeMutation::BindRole(bind) => {
                if !ctx.auth().is_external_principal()
                    || ctx.auth().chat_audience() == Some(ChatAudience::Shared)
                    || ctx.auth().bearer_scope() == Some(BearerScope::Read)
                {
                    return Err(DomainError::AccessDenied.into());
                }
                if ctx.auth().taint().is_tainted() {
                    return Err(DomainError::CrossSpaceTainted.into());
                }
                (
                    bind.episode.clone(),
                    bind.project_hint.clone(),
                    bind.clear_project_hint,
                    bind.expected_project_hint.clone(),
                    Some(bind.active_role.clone()),
                    None,
                )
            }
        };
        let command = match &request.input {
            EpisodeMutation::Full(update) => {
                Command::new(request.identity, "update-episode", update)?
            }
            EpisodeMutation::BindRole(bind) => {
                Command::new(request.identity, "update-episode", ("bind-role", bind))?
            }
        };
        command.require(ctx.auth().principal(), ctx.auth().principal())?;
        let budget = OperationBudget::new(ctx.budget.clone());
        let (prechecked_project, prechecked_role, prechecked_preserved) = {
            let current = self.current_account(&ctx, &budget).await?;
            let project_check = if let Some(project) = &project_hint {
                budget
                    .run(
                        self.catalog_project(&current, project),
                        CommitEffect::NotCommitted,
                    )
                    .await
                    .map(|_| ())
            } else {
                Ok(())
            };
            let preserved =
                if (full_name.is_none() && project_hint.is_none() && !clear_project_hint)
                    || matches!(expected_project_hint, ExpectedEpisodeProject::Unavailable)
                {
                    let mut rtx = self.store.read(budget.clone()).await?;
                    let existing = budget
                        .run(
                            episode(rtx.inner_mut(), current.auth().principal(), &episode_id),
                            CommitEffect::NotCommitted,
                        )
                        .await;
                    budget.run(rtx.finish(), CommitEffect::NotCommitted).await?;
                    match existing {
                        Ok(row) => match stored_project_ref(&row) {
                            Ok(Some(reference)) => {
                                let checked = match budget
                                    .run(
                                        self.catalog_project(&current, &reference),
                                        CommitEffect::NotCommitted,
                                    )
                                    .await
                                {
                                    Ok(_) => PrecheckedOldProject::Live(reference),
                                    Err(error) if hidden(&error) => {
                                        PrecheckedOldProject::Unavailable(reference)
                                    }
                                    Err(error) => PrecheckedOldProject::Error(error),
                                };
                                Some(checked)
                            }
                            Ok(None) => None,
                            Err(error) => Some(PrecheckedOldProject::Error(error)),
                        },
                        Err(PortError::Domain(DomainError::ResourceNotFound)) => None,
                        Err(error) => return Err(error),
                    }
                } else {
                    None
                };
            let role = if project_check.is_ok()
                && let Some(role) = &active_role
            {
                self.precheck_episode_role(&current, &budget, role)
                    .await
                    .map(Some)
            } else {
                Ok(None)
            };
            (project_check, role, preserved)
        };
        let keeper = self
            .precheck_keeper_catalog(ctx.auth(), &budget, &ctx.budget.request)
            .await?;
        let mut tx = self.store.write(budget.clone()).await?;
        let (revision, current, saved_id, replayed) = match budget
            .run(
                async {
                    let auth = self
                        .revalidate_with_keeper(tx.inner_mut(), ctx.auth(), keeper.as_ref())
                        .await?;
                    if full_name.is_some() {
                        if auth.bearer_scope() == Some(BearerScope::Read) {
                            return Err(DomainError::SpaceReadOnly.into());
                        }
                        if !auth.is_external_principal() {
                            return Err(DomainError::AccessDenied.into());
                        }
                        if auth.taint().is_tainted() {
                            return Err(DomainError::CrossSpaceTainted.into());
                        }
                    } else {
                        if !auth.is_external_principal()
                            || auth.chat_audience() == Some(ChatAudience::Shared)
                            || auth.bearer_scope() == Some(BearerScope::Read)
                        {
                            return Err(DomainError::AccessDenied.into());
                        }
                        if auth.taint().is_tainted() {
                            return Err(DomainError::CrossSpaceTainted.into());
                        }
                    }
                    let current =
                        AccountContext::new(auth, budget.context(ctx.budget.request.clone()));
                    let owner = user(tx.inner_mut(), current.auth().principal().as_str()).await?;
                    if let Some((revision, saved)) =
                        command.replay::<EpisodeId>(tx.inner_mut()).await?
                    {
                        if saved.value != episode_id {
                            return Err(invalid(ValidationReason::InvalidState));
                        }
                        let replayed =
                            episode(tx.inner_mut(), current.auth().principal(), &saved.value)
                                .await?;
                        let replayed_project = stored_project_ref(&replayed)?;
                        if !episode_visible_to_narrowed(
                            current.auth(),
                            owner.personal_space_id.as_deref(),
                            replayed_project.as_ref(),
                            replayed.name.as_deref(),
                            None,
                        ) {
                            return Err(DomainError::ResourceNotFound.into());
                        }
                        return Ok((revision, current, saved.value, true));
                    }
                    if matches!(full_name, Some(Some(_))) && !named_episode_admitted(current.auth())
                    {
                        return Err(DomainError::ResourceNotFound.into());
                    }
                    prechecked_project?;
                    let prechecked_role = prechecked_role?;
                    if full_name.is_some() {
                        expect_revision(&owner, command.identity.expected)?;
                    }
                    let old =
                        episode(tx.inner_mut(), current.auth().principal(), &episode_id).await?;
                    let old_project = stored_project_ref(&old)?;
                    if !episode_visible_to_narrowed(
                        current.auth(),
                        owner.personal_space_id.as_deref(),
                        old_project.as_ref(),
                        old.name.as_deref(),
                        None,
                    ) {
                        return Err(DomainError::ResourceNotFound.into());
                    }
                    check_expected_episode_project(
                        &expected_project_hint,
                        old_project.as_ref(),
                        prechecked_preserved.as_ref(),
                    )?;
                    let is_full = full_name.is_some();
                    let effective_project = if !is_full
                        && project_hint.is_none()
                        && !clear_project_hint
                    {
                        match old_project {
                            Some(preserved) => match prechecked_preserved {
                                Some(PrecheckedOldProject::Live(checked))
                                    if checked == preserved =>
                                {
                                    Some(preserved)
                                }
                                Some(PrecheckedOldProject::Error(error)) => return Err(error),
                                _ => {
                                    return Err(DomainError::ResourceNotFound.into());
                                }
                            },
                            None => None,
                        }
                    } else {
                        project_hint.clone()
                    };
                    let next_name = match full_name {
                        Some(name) => name,
                        None => old.name.clone(),
                    };
                    if !episode_project_admitted(
                        current.auth(),
                        owner.personal_space_id.as_deref(),
                        effective_project.as_ref(),
                        next_name.as_deref(),
                        None,
                    ) {
                        return Err(DomainError::ResourceNotFound.into());
                    }
                    if let Some(new_name) = next_name.as_deref()
                        && old.name.as_deref() != Some(new_name)
                        && session_by_name(tx.inner_mut(), &owner.user_id, new_name)
                            .await?
                            .is_some()
                    {
                        return Err(invalid(ValidationReason::DuplicateKey));
                    }
                    if let Some(summary) = prechecked_role
                        && (!super::abilities::role_admitted_by_auth(
                            current.auth(),
                            &summary.reference,
                        ) || !super::abilities::role_scope_matches_project(
                            &summary.reference.scope,
                            effective_project.as_ref(),
                        ) || super::abilities::is_ability_muted_db(
                            tx.inner_mut(),
                            current.auth().principal(),
                            &summary.reference.identity,
                        )
                        .await?)
                    {
                        return Err(DomainError::ResourceNotFound.into());
                    }
                    let active_role_id = active_role
                        .as_ref()
                        .map(serde_json::to_string)
                        .transpose()
                        .map_err(|_| invalid(ValidationReason::InvalidQuery))?;
                    let project_id = encode_project_ref(effective_project.as_ref())?;
                    let now = self.clock.now_ms()?;
                    TargetRecord::from(AgentSessionsRow {
                        session_id: old.session_id.clone(),
                        owner_id: old.owner_id.clone(),
                        name: next_name.clone(),
                        project_id: project_id.clone(),
                        active_role_id: active_role_id.clone(),
                        updated_at: now,
                    })
                    .validate()?;
                    execute!(
                        tx.inner_mut(),
                        "UPDATE agent_sessions SET name=$1,project_id=$2,active_role_id=$3,updated_at=$4 WHERE session_id=$5",
                        "UPDATE v1_control.agent_sessions SET name=$1,project_id=$2,active_role_id=$3,updated_at=$4 WHERE session_id=$5";
                        &next_name,
                        &project_id,
                        &active_role_id,
                        now,
                        &old.session_id
                    )?;
                    let revision = bump_owner(tx.inner_mut(), &owner).await?;
                    let saved = SavedResult {
                        value: episode_id.clone(),
                        events: vec![],
                    };
                    command.save(tx.inner_mut(), revision, &saved, now).await?;
                    Ok((revision, current, saved.value, false))
                },
                CommitEffect::NotCommitted,
            )
            .await
        {
            Ok(outcome) => outcome,
            Err(err) => {
                budget.rollback_tx(tx).await;
                return Err(err);
            }
        };
        if replayed {
            budget.rollback_tx(tx).await;
        } else {
            budget.commit_tx(tx).await?;
        }
        let read_effect = if replayed {
            CommitEffect::NotCommitted
        } else {
            CommitEffect::Unknown
        };
        let value = async {
            let mut rtx = self.store.read(budget.clone()).await?;
            let loaded = budget
                .run(
                    self.load_episode_db(rtx.inner_mut(), &current, &saved_id),
                    read_effect,
                )
                .await;
            budget.run(rtx.finish(), read_effect).await?;
            self.finish_episode_projection(&budget, read_effect, &current, loaded?)
                .await
        }
        .await
        .map_err(|err| {
            if replayed {
                err
            } else {
                post_commit_episode_read_error(err)
            }
        })?;
        Ok(ControlCommit {
            revision,
            value,
            replayed,
        })
    }
}

fn post_commit_episode_read_error(error: PortError) -> PortError {
    let diagnostic = ContentDigest::from_bytes(
        *blake3::hash(format!("episode-post-commit-read:{}", error.code()).as_bytes()).as_bytes(),
    );
    let make = || {
        notarium_core::error::OperationalFailure::new(
            diagnostic,
            CommitEffect::Unknown,
            notarium_core::error::RetryAdvice::RetrySameCommand,
            true,
        )
        .expect("same-command retry has durable identity")
    };
    match error {
        PortError::Cancelled(f)
            if f.effect() == CommitEffect::Unknown
                && f.retry() == notarium_core::error::RetryAdvice::RetrySameCommand =>
        {
            PortError::Cancelled(f)
        }
        PortError::DeadlineExceeded(f)
            if f.effect() == CommitEffect::Unknown
                && f.retry() == notarium_core::error::RetryAdvice::RetrySameCommand =>
        {
            PortError::DeadlineExceeded(f)
        }
        PortError::Unavailable(f)
            if f.effect() == CommitEffect::Unknown
                && f.retry() == notarium_core::error::RetryAdvice::RetrySameCommand =>
        {
            PortError::Unavailable(f)
        }
        PortError::Internal(f)
            if f.effect() == CommitEffect::Unknown
                && f.retry() == notarium_core::error::RetryAdvice::RetrySameCommand =>
        {
            PortError::Internal(f)
        }
        PortError::Cancelled(_) => PortError::Cancelled(make()),
        PortError::DeadlineExceeded(_) => PortError::DeadlineExceeded(make()),
        PortError::Unavailable(_) => PortError::Unavailable(make()),
        PortError::Internal(_) => PortError::Internal(make()),
        PortError::Domain(_) => PortError::Unavailable(make()),
    }
}
