use super::{AuthenticationMode, ControlService};
use crate::{
    auth::token,
    error::invalid,
    store::{
        Transaction,
        statements::{execute, rows},
        target::*,
    },
};
use notarium_core::{
    DomainError,
    auth::*,
    classes::DocClass,
    error::{PortError, ValidationReason},
    ids::*,
    ports::*,
};
use std::collections::BTreeMap;

pub(super) enum InstanceSpaceState {
    Active {
        space_id: SpaceId,
        admission_epoch: AuthorityVersion,
        revision: AuthorityVersion,
    },
    Pending,
    None,
}

pub(super) fn denied() -> PortError {
    DomainError::AuthenticationFailed.into()
}
pub(super) fn access_denied() -> PortError {
    DomainError::AccessDenied.into()
}
pub(super) fn require_unpinned_project(auth: &EngineAuthContext) -> Result<(), PortError> {
    if auth.is_explicitly_project_pinned()
        || auth.pinned_write_space().is_some()
        || auth
            .spaces()
            .values()
            .any(|grant| grant.project_root.is_some())
    {
        return Err(access_denied());
    }
    Ok(())
}
pub(super) fn require_unpinned_human(auth: &EngineAuthContext) -> Result<(), PortError> {
    if auth.is_space_narrowed() {
        return Err(access_denied());
    }
    require_unpinned_project(auth)
}
pub(super) fn account_info(row: &UsersRow) -> Result<AccountInfo, PortError> {
    Ok(AccountInfo {
        id: PrincipalId::parse(&row.user_id)?,
        username: row.username.clone(),
        email: row.email.clone(),
        display_name: row.display_name.clone(),
        is_admin: row.is_admin == 1,
        disabled: row.disabled_at.is_some(),
        personal_space: row
            .personal_space_id
            .as_deref()
            .map(SpaceId::parse)
            .transpose()?,
        revision: ControlRevision::new(row.revision as u64)?,
    })
}
pub(super) fn expect_revision(row: &UsersRow, expected: ControlRevision) -> Result<(), PortError> {
    if row.revision as u64 != expected.get() {
        return Err(DomainError::ControlRevisionConflict {
            current: ControlRevision::new(row.revision as u64)?,
        }
        .into());
    }
    Ok(())
}
pub(super) fn next(value: i64) -> Result<i64, PortError> {
    value
        .checked_add(1)
        .ok_or_else(|| invalid(ValidationReason::InvalidState))
}
pub(super) fn grant(kind: &str, id: &str) -> GrantId {
    let bytes = token::digest(format!("notarium:credential-grant:v1:{kind}:{id}").as_bytes());
    GrantId::from_bytes(bytes[..16].try_into().expect("digest prefix"))
}
pub(super) fn check_digest(stored: &[u8], actual: &[u8; 32]) -> Result<(), PortError> {
    let expected = stored.try_into().map_err(|_| denied())?;
    if !token::verify(expected, actual) {
        return Err(denied());
    }
    Ok(())
}
pub(super) async fn user(tx: &mut Transaction, id: &str) -> Result<UsersRow, PortError> {
    rows!(tx,UsersRow,fetch_optional,"SELECT * FROM users WHERE user_id=$1","SELECT * FROM v1_control.users WHERE user_id=$1 FOR UPDATE";id)?.ok_or_else(denied)
}
pub(super) async fn user_read(tx: &mut Transaction, id: &str) -> Result<UsersRow, PortError> {
    rows!(tx,UsersRow,fetch_optional,"SELECT * FROM users WHERE user_id=$1","SELECT * FROM v1_control.users WHERE user_id=$1";id)?.ok_or_else(denied)
}
pub(super) async fn session(tx: &mut Transaction, id: &str) -> Result<SessionsRow, PortError> {
    rows!(tx,SessionsRow,fetch_optional,"SELECT * FROM sessions WHERE session_id=$1","SELECT * FROM v1_control.sessions WHERE session_id=$1";id)?.ok_or_else(denied)
}
pub(super) fn live_session(row: &SessionsRow, user: &UsersRow, now: i64) -> Result<(), PortError> {
    if row.user_id != user.user_id
        || row.revoked_at.is_some()
        || row.expires_at <= now
        || row.auth_version != user.auth_version
        || user.disabled_at.is_some()
    {
        return Err(denied());
    }
    Ok(())
}
pub(super) async fn mint_session(
    tx: &mut Transaction,
    user: &UsersRow,
    now: i64,
) -> Result<IssuedSession, PortError> {
    let minted = token::mint(token::TokenKind::Session)?;
    let id = AuthSessionId::from_bytes(token::random()?);
    let expires_at = now
        .checked_add(30 * 24 * 60 * 60 * 1000)
        .ok_or_else(|| invalid(ValidationReason::InvalidTimestamp))?;
    let record = TargetRecord::from(SessionsRow {
        session_id: id.to_string(),
        token_hash: minted.digest.to_vec(),
        user_id: user.user_id.clone(),
        created_at: now,
        expires_at,
        last_used_at: now,
        revoked_at: None,
        auth_version: user.auth_version,
    });
    record.validate()?;
    record.insert(tx).await?;
    Ok(IssuedSession {
        account: account_info(user)?,
        id,
        token: minted.secret,
        expires_at_ms: expires_at,
    })
}
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum ManagerScope {
    Full,
    AllowSpaceNarrowed,
    TargetScoped,
}
pub(super) fn membership_grant(role: &str) -> Result<SpaceGrant, PortError> {
    let role = match role {
        "owner" => SpaceRole::Owner,
        "editor" => SpaceRole::Editor,
        "viewer" => SpaceRole::Viewer,
        _ => return Err(denied()),
    };
    Ok(SpaceGrant {
        role,
        read_classes: DocClass::all(),
        write_classes: if role == SpaceRole::Viewer {
            Default::default()
        } else {
            DocClass::all()
        },
        project_root: None,
    })
}

pub(super) struct ActiveSpaceGrants {
    pub spaces: BTreeMap<SpaceId, SpaceGrant>,
    pub space_versions: BTreeMap<SpaceId, (AuthorityVersion, AuthorityVersion)>,
    pub instance_space: Option<SpaceId>,
}
impl ControlService {
    /// Account-wide management mutations require an untainted, unpinned
    /// interactive human with checked perimeter/CSRF attestation
    /// (`human_management`) and lock involved user rows in lexical order.
    pub(super) fn manager<'a>(
        &'a self,
        tx: &'a mut Transaction,
        auth: &'a EngineAuthContext,
        target: &'a PrincipalId,
    ) -> impl std::future::Future<Output = Result<(UsersRow, UsersRow), PortError>> + Send + 'a
    {
        self.manager_impl(tx, auth, target, ManagerScope::Full)
    }
    /// Credential-issuance management mutations (`create_pat`, OAuth approval)
    /// that explicitly enforce `selected_spaces` against `is_space_narrowed()`.
    pub(super) fn manager_allow_space_narrowed<'a>(
        &'a self,
        tx: &'a mut Transaction,
        auth: &'a EngineAuthContext,
        target: &'a PrincipalId,
    ) -> impl std::future::Future<Output = Result<(UsersRow, UsersRow), PortError>> + Send + 'a
    {
        self.manager_impl(tx, auth, target, ManagerScope::AllowSpaceNarrowed)
    }
    /// Target-scoped management mutations where the caller explicitly enforces
    /// `grant.project_root` against the target project/space.
    pub(super) fn scoped_manager<'a>(
        &'a self,
        tx: &'a mut Transaction,
        auth: &'a EngineAuthContext,
        target: &'a PrincipalId,
    ) -> impl std::future::Future<Output = Result<(UsersRow, UsersRow), PortError>> + Send + 'a
    {
        self.manager_impl(tx, auth, target, ManagerScope::TargetScoped)
    }
    pub(super) async fn manager_impl(
        &self,
        tx: &mut Transaction,
        auth: &EngineAuthContext,
        target: &PrincipalId,
        scope: ManagerScope,
    ) -> Result<(UsersRow, UsersRow), PortError> {
        auth.authorize_human_management()?;
        match scope {
            ManagerScope::Full => require_unpinned_human(auth)?,
            ManagerScope::AllowSpaceNarrowed => require_unpinned_project(auth)?,
            ManagerScope::TargetScoped => {}
        }
        let actor_id = auth.principal().as_str();
        let target_id = target.as_str();
        let users = rows!(tx,UsersRow,fetch_all,
            "SELECT * FROM users WHERE user_id IN ($1,$2) ORDER BY user_id",
            "SELECT * FROM v1_control.users WHERE user_id IN ($1,$2) ORDER BY user_id FOR UPDATE";actor_id,target_id)?;
        let actor = users
            .iter()
            .find(|u| u.user_id == actor_id)
            .ok_or_else(denied)?;
        self.live_human(tx, auth, actor).await?;
        if actor_id != target_id && actor.is_admin != 1 {
            return Err(access_denied());
        }
        let target = users
            .iter()
            .find(|u| u.user_id == target_id)
            .ok_or(DomainError::ResourceNotFound)?;
        Ok((actor.clone(), target.clone()))
    }
    /// Read-only inspection for an unpinned interactive human (`DirectHuman`)
    /// without requiring mutation CSRF attestation or acquiring row write locks.
    pub(super) fn manager_read<'a>(
        &'a self,
        tx: &'a mut Transaction,
        auth: &'a EngineAuthContext,
        target: &'a PrincipalId,
    ) -> impl std::future::Future<Output = Result<(UsersRow, UsersRow), PortError>> + Send + 'a
    {
        self.manager_read_impl(tx, auth, target, ManagerScope::Full)
    }
    /// Read-only credential-issuance inspection (`oauth::prepare`/`approve`)
    /// where the caller explicitly enforces `selected_spaces` against
    /// `is_space_narrowed()`.
    pub(super) fn manager_read_allow_space_narrowed<'a>(
        &'a self,
        tx: &'a mut Transaction,
        auth: &'a EngineAuthContext,
        target: &'a PrincipalId,
    ) -> impl std::future::Future<Output = Result<(UsersRow, UsersRow), PortError>> + Send + 'a
    {
        self.manager_read_impl(tx, auth, target, ManagerScope::AllowSpaceNarrowed)
    }
    /// Target-scoped read-only inspection for an interactive human where the
    /// caller explicitly enforces `grant.project_root` against the target.
    pub(super) fn scoped_manager_read<'a>(
        &'a self,
        tx: &'a mut Transaction,
        auth: &'a EngineAuthContext,
        target: &'a PrincipalId,
    ) -> impl std::future::Future<Output = Result<(UsersRow, UsersRow), PortError>> + Send + 'a
    {
        self.manager_read_impl(tx, auth, target, ManagerScope::TargetScoped)
    }
    pub(super) async fn manager_read_impl(
        &self,
        tx: &mut Transaction,
        auth: &EngineAuthContext,
        target: &PrincipalId,
        scope: ManagerScope,
    ) -> Result<(UsersRow, UsersRow), PortError> {
        if !auth.is_interactive_direct_human() || auth.taint().is_tainted() {
            return Err(access_denied());
        }
        match scope {
            ManagerScope::Full => require_unpinned_human(auth)?,
            ManagerScope::AllowSpaceNarrowed => require_unpinned_project(auth)?,
            ManagerScope::TargetScoped => {}
        }
        let actor_id = auth.principal().as_str();
        let target_id = target.as_str();
        let users = rows!(tx,UsersRow,fetch_all,
            "SELECT * FROM users WHERE user_id IN ($1,$2) ORDER BY user_id",
            "SELECT * FROM v1_control.users WHERE user_id IN ($1,$2) ORDER BY user_id";actor_id,target_id)?;
        let actor = users
            .iter()
            .find(|u| u.user_id == actor_id)
            .ok_or_else(denied)?;
        self.live_human(tx, auth, actor).await?;
        if actor_id != target_id && actor.is_admin != 1 {
            return Err(access_denied());
        }
        let target = users
            .iter()
            .find(|u| u.user_id == target_id)
            .ok_or(DomainError::ResourceNotFound)?;
        Ok((actor.clone(), target.clone()))
    }
    pub(super) async fn live_human(
        &self,
        tx: &mut Transaction,
        auth: &EngineAuthContext,
        user: &UsersRow,
    ) -> Result<(), PortError> {
        if user.disabled_at.is_some() || user.user_id != auth.principal().as_str() {
            return Err(denied());
        }
        match auth.credential() {
            Some(AuthenticatedCredential::Session(id)) => {
                live_session(&session(tx, id.as_str()).await?, user, self.clock.now_ms()?)
            }
            Some(AuthenticatedCredential::TrustedNone) if matches!(&self.config.authentication,AuthenticationMode::TrustedNone{owner} if owner==auth.principal()) => {
                Ok(())
            }
            _ => Err(denied()),
        }
    }
    #[allow(clippy::too_many_arguments)]
    pub(super) async fn human_context(
        &self,
        tx: &mut Transaction,
        user: &UsersRow,
        credential: AuthenticatedCredential,
        source: GrantId,
        human_management: bool,
        ability_write: bool,
        lock: bool,
        space_filter: Option<&[SpaceId]>,
    ) -> Result<EngineAuthContext, PortError> {
        let grants = self
            .active_space_grants(tx, user, lock, space_filter)
            .await?;
        Ok(EngineAuthContext::for_human(
            VerifiedHuman::attest(
                PrincipalId::parse(&user.user_id)?,
                source,
                grants.spaces,
                ability_write,
            )
            .with_human_management(human_management)
            .with_credential(credential)
            .with_instance_space(grants.instance_space)
            .with_principal_version(user.auth_version as u64)
            .with_space_versions(grants.space_versions),
        ))
    }
    pub(super) async fn instance_space_state(
        tx: &mut Transaction,
        lock: bool,
    ) -> Result<InstanceSpaceState, PortError> {
        let row = if lock {
            rows!(
                tx,
                (String, String, i64, i64),
                fetch_optional,
                "SELECT i.space_id, s.state, s.admission_epoch, s.revision FROM instance_space i JOIN space_admission s ON s.space_id=i.space_id WHERE i.singleton=1",
                "SELECT i.space_id, s.state, s.admission_epoch, s.revision FROM v1_control.instance_space i JOIN v1_control.space_admission s ON s.space_id=i.space_id WHERE i.singleton=1 FOR SHARE OF i,s";
            )?
        } else {
            rows!(
                tx,
                (String, String, i64, i64),
                fetch_optional,
                "SELECT i.space_id, s.state, s.admission_epoch, s.revision FROM instance_space i JOIN space_admission s ON s.space_id=i.space_id WHERE i.singleton=1",
                "SELECT i.space_id, s.state, s.admission_epoch, s.revision FROM v1_control.instance_space i JOIN v1_control.space_admission s ON s.space_id=i.space_id WHERE i.singleton=1";
            )?
        };
        match row {
            Some((id, state, epoch, rev)) if state == "active" => Ok(InstanceSpaceState::Active {
                space_id: SpaceId::parse(&id)?,
                admission_epoch: epoch as u64,
                revision: rev as u64,
            }),
            Some((_id, state, _, _)) if state == "pending" => Ok(InstanceSpaceState::Pending),
            _ => Ok(InstanceSpaceState::None),
        }
    }
    pub(super) async fn active_instance_space(
        tx: &mut Transaction,
        lock: bool,
    ) -> Result<Option<(SpaceId, AuthorityVersion, AuthorityVersion)>, PortError> {
        match Self::instance_space_state(tx, lock).await? {
            InstanceSpaceState::Active {
                space_id,
                admission_epoch,
                revision,
            } => Ok(Some((space_id, admission_epoch, revision))),
            InstanceSpaceState::Pending | InstanceSpaceState::None => Ok(None),
        }
    }
    pub(super) async fn has_any_active_membership_in(
        &self,
        tx: &mut Transaction,
        user: &UsersRow,
        lock: bool,
        selected: &std::collections::BTreeSet<SpaceId>,
    ) -> Result<bool, PortError> {
        if selected.is_empty() {
            return Ok(false);
        }
        let ids: Vec<&str> = selected.iter().map(SpaceId::as_str).collect();
        let row: Option<(i64,)> = match tx {
            Transaction::Sqlite(conn) => {
                let encoded = serde_json::to_string(&ids)
                    .map_err(|_| invalid(ValidationReason::InvalidState))?;
                sqlx::query_as(
                    "SELECT 1 FROM space_members m JOIN space_admission s ON s.space_id=m.space_id \
                     WHERE m.user_id=$1 AND m.space_id IN (SELECT value FROM json_each($2)) \
                     AND m.admission='active' AND s.state='active' ORDER BY m.space_id LIMIT 1",
                )
                .bind(&user.user_id)
                .bind(&encoded)
                .fetch_optional(&mut **conn)
                .await
                .map_err(crate::error::database_not_committed)?
            }
            Transaction::Postgres(conn) => {
                let sql = if lock {
                    "SELECT CAST(1 AS BIGINT) FROM v1_control.space_members m JOIN v1_control.space_admission s ON s.space_id=m.space_id \
                     WHERE m.user_id=$1 AND m.space_id = ANY($2::TEXT[]) \
                     AND m.admission='active' AND s.state='active' ORDER BY m.space_id LIMIT 1 FOR SHARE OF m,s"
                } else {
                    "SELECT CAST(1 AS BIGINT) FROM v1_control.space_members m JOIN v1_control.space_admission s ON s.space_id=m.space_id \
                     WHERE m.user_id=$1 AND m.space_id = ANY($2::TEXT[]) \
                     AND m.admission='active' AND s.state='active' ORDER BY m.space_id LIMIT 1"
                };
                sqlx::query_as(sql)
                    .bind(&user.user_id)
                    .bind(&ids)
                    .fetch_optional(&mut **conn)
                    .await
                    .map_err(crate::error::database_not_committed)?
            }
        };
        Ok(row.is_some())
    }
    pub(super) async fn active_space_grants(
        &self,
        tx: &mut Transaction,
        user: &UsersRow,
        lock: bool,
        space_filter: Option<&[SpaceId]>,
    ) -> Result<ActiveSpaceGrants, PortError> {
        if user.disabled_at.is_some() {
            return Err(denied());
        }
        let mut spaces = BTreeMap::new();
        let mut space_versions = BTreeMap::new();
        if let Some(filter_ids) = space_filter {
            // Preserve the finite `max_auth_spaces` bound without materializing
            // every unrelated membership row into Rust memory.
            let overflow = rows!(
                tx,
                (i64,),
                fetch_optional,
                "SELECT 1 FROM space_members m JOIN space_admission s ON s.space_id=m.space_id WHERE m.user_id=$1 AND m.admission='active' AND s.state='active' ORDER BY m.space_id LIMIT 1 OFFSET $2",
                "SELECT CAST(1 AS BIGINT) FROM v1_control.space_members m JOIN v1_control.space_admission s ON s.space_id=m.space_id WHERE m.user_id=$1 AND m.admission='active' AND s.state='active' ORDER BY m.space_id LIMIT 1 OFFSET $2";
                &user.user_id,
                i64::from(self.config.max_auth_spaces)
            )?;
            if overflow.is_some() {
                return Err(invalid(ValidationReason::BudgetExceeded));
            }
            if !filter_ids.is_empty() {
                let mut ids: Vec<&str> = filter_ids.iter().map(SpaceId::as_str).collect();
                ids.sort_unstable();
                ids.dedup();
                let memberships: Vec<(String, String, i64, i64)> = match tx {
                    Transaction::Sqlite(conn) => {
                        let encoded = serde_json::to_string(&ids)
                            .map_err(|_| invalid(ValidationReason::InvalidState))?;
                        sqlx::query_as(
                            "SELECT m.space_id, m.role, s.admission_epoch, s.revision \
                             FROM space_members m JOIN space_admission s ON s.space_id=m.space_id \
                             WHERE m.user_id=$1 AND m.space_id IN (SELECT value FROM json_each($2)) \
                             AND m.admission='active' AND s.state='active' ORDER BY m.space_id",
                        )
                        .bind(&user.user_id)
                        .bind(&encoded)
                        .fetch_all(&mut **conn)
                        .await
                        .map_err(crate::error::database_not_committed)?
                    }
                    Transaction::Postgres(conn) => {
                        let sql = if lock {
                            "SELECT m.space_id, m.role, s.admission_epoch, s.revision \
                             FROM v1_control.space_members m JOIN v1_control.space_admission s ON s.space_id=m.space_id \
                             WHERE m.user_id=$1 AND m.space_id = ANY($2::TEXT[]) \
                             AND m.admission='active' AND s.state='active' ORDER BY m.space_id FOR SHARE OF m,s"
                        } else {
                            "SELECT m.space_id, m.role, s.admission_epoch, s.revision \
                             FROM v1_control.space_members m JOIN v1_control.space_admission s ON s.space_id=m.space_id \
                             WHERE m.user_id=$1 AND m.space_id = ANY($2::TEXT[]) \
                             AND m.admission='active' AND s.state='active' ORDER BY m.space_id"
                        };
                        sqlx::query_as(sql)
                            .bind(&user.user_id)
                            .bind(&ids)
                            .fetch_all(&mut **conn)
                            .await
                            .map_err(crate::error::database_not_committed)?
                    }
                };
                for (space_id, role_str, admission_epoch, revision) in memberships {
                    let space_id = SpaceId::parse(&space_id)?;
                    spaces.insert(space_id.clone(), membership_grant(&role_str)?);
                    space_versions.insert(space_id, (admission_epoch as u64, revision as u64));
                }
            }
        } else {
            // EngineAuthContext is intentionally finite. Exceeding the configured
            // bound fails the whole admission instead of silently dropping Spaces.
            let limit = i64::from(self.config.max_auth_spaces) + 1;
            let memberships = if lock {
                rows!(tx,(String, String, i64, i64),fetch_all,
                    "SELECT m.space_id, m.role, s.admission_epoch, s.revision FROM space_members m JOIN space_admission s ON s.space_id=m.space_id WHERE m.user_id=$1 AND m.admission='active' AND s.state='active' ORDER BY m.space_id LIMIT $2",
                    "SELECT m.space_id, m.role, s.admission_epoch, s.revision FROM v1_control.space_members m JOIN v1_control.space_admission s ON s.space_id=m.space_id WHERE m.user_id=$1 AND m.admission='active' AND s.state='active' ORDER BY m.space_id LIMIT $2 FOR SHARE OF m,s";&user.user_id,limit)?
            } else {
                rows!(tx,(String, String, i64, i64),fetch_all,
                    "SELECT m.space_id, m.role, s.admission_epoch, s.revision FROM space_members m JOIN space_admission s ON s.space_id=m.space_id WHERE m.user_id=$1 AND m.admission='active' AND s.state='active' ORDER BY m.space_id LIMIT $2",
                    "SELECT m.space_id, m.role, s.admission_epoch, s.revision FROM v1_control.space_members m JOIN v1_control.space_admission s ON s.space_id=m.space_id WHERE m.user_id=$1 AND m.admission='active' AND s.state='active' ORDER BY m.space_id LIMIT $2";&user.user_id,limit)?
            };
            if memberships.len() > usize::from(self.config.max_auth_spaces) {
                return Err(invalid(ValidationReason::BudgetExceeded));
            }
            for (space_id, role_str, admission_epoch, revision) in memberships {
                let space_id = SpaceId::parse(&space_id)?;
                spaces.insert(space_id.clone(), membership_grant(&role_str)?);
                space_versions.insert(space_id, (admission_epoch as u64, revision as u64));
            }
        }
        let instance_row = Self::active_instance_space(tx, lock).await?;
        let instance_space = if let Some((inst, epoch, rev)) = instance_row {
            let skill_only = std::collections::BTreeSet::from([DocClass::Skill]);
            let grant = if user.is_admin == 1 {
                SpaceGrant {
                    role: SpaceRole::Editor,
                    read_classes: skill_only.clone(),
                    write_classes: skill_only,
                    project_root: None,
                }
            } else {
                SpaceGrant {
                    role: SpaceRole::Viewer,
                    read_classes: skill_only,
                    write_classes: Default::default(),
                    project_root: None,
                }
            };
            spaces.insert(inst.clone(), grant);
            space_versions.insert(inst.clone(), (epoch, rev));
            Some(inst)
        } else {
            None
        };
        Ok(ActiveSpaceGrants {
            spaces,
            space_versions,
            instance_space,
        })
    }
    pub(super) async fn revoke_principal(
        &self,
        tx: &mut Transaction,
        user: &UsersRow,
        event_id: Option<RequestId>,
        now: i64,
    ) -> Result<RequestId, PortError> {
        execute!(tx,"UPDATE sessions SET revoked_at=$1 WHERE user_id=$2 AND revoked_at IS NULL","UPDATE v1_control.sessions SET revoked_at=$1 WHERE user_id=$2 AND revoked_at IS NULL";now,&user.user_id)?;
        execute!(tx,"UPDATE pats SET revoked_at=$1 WHERE user_id=$2 AND revoked_at IS NULL","UPDATE v1_control.pats SET revoked_at=$1 WHERE user_id=$2 AND revoked_at IS NULL";now,&user.user_id)?;
        execute!(tx,"UPDATE oauth_grants SET revoked_at=$1 WHERE user_id=$2 AND revoked_at IS NULL","UPDATE v1_control.oauth_grants SET revoked_at=$1 WHERE user_id=$2 AND revoked_at IS NULL";now,&user.user_id)?;
        execute!(tx,"UPDATE one_time_tokens SET used_at=$1 WHERE user_id=$2 AND used_at IS NULL","UPDATE v1_control.one_time_tokens SET used_at=$1 WHERE user_id=$2 AND used_at IS NULL";now,&user.user_id)?;
        let selector = RevocationSelector::Principal(PrincipalId::parse(&user.user_id)?);
        let version = next(user.auth_version)?;
        match event_id {
            Some(id) => {
                super::outbox::enqueue_at(
                    tx,
                    id,
                    selector,
                    RevocationReason::PermissionChanged,
                    version,
                    now,
                )
                .await
            }
            None => {
                super::outbox::enqueue(
                    tx,
                    selector,
                    RevocationReason::PermissionChanged,
                    version,
                    now,
                )
                .await
            }
        }
    }
}
