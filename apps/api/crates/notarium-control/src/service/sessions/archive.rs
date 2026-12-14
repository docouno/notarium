//! Deferred archive admissions. A download checks both credentials against
//! one locked membership, even when they have different delegated ceilings.

use super::*;
use std::{collections::BTreeMap, sync::Arc};

/// The registry cancels ongoing work. The final effect also checks natural
/// expiry and, on PostgreSQL, authority changes not yet delivered by NOTIFY.
struct ArchiveLease {
    registry: Box<dyn RevocationLease>,
    clock: Arc<dyn super::super::ControlClock>,
    expires_at_ms: Option<i64>,
    caller_cancel: Cancellation,
    postgres: Option<PgArchiveAuthority>,
}

struct PgArchiveAuthority {
    readers: sqlx::PgPool,
    principal: PrincipalId,
    principal_version: i64,
    space: SpaceId,
    admission_epoch: i64,
    sessions: Vec<String>,
    revocation_cancel: Cancellation,
    caller_cancel: Cancellation,
}

impl PgArchiveAuthority {
    /// One fresh statement via the dedicated read pool. No Control writer
    /// gates or row locks may be acquired under the canonical settlement lock.
    async fn revalidate(&self, now: i64, registry: &dyn RevocationLease) -> Result<(), PortError> {
        let read = sqlx::query_scalar::<_, bool>(
            "SELECT EXISTS (
                SELECT 1 FROM v1_control.users u
                JOIN v1_control.space_members m ON m.user_id=u.user_id
                JOIN v1_control.space_admission a ON a.space_id=m.space_id
                WHERE u.user_id=$1 AND u.auth_version=$2 AND u.disabled_at IS NULL
                  AND m.space_id=$3 AND m.admission='active'
                  AND a.admission_epoch=$4 AND a.state='active'
                  AND (SELECT count(*) FROM v1_control.sessions s
                       WHERE s.session_id=ANY($5::text[]) AND s.user_id=u.user_id
                         AND s.auth_version=u.auth_version AND s.revoked_at IS NULL
                         AND s.expires_at>$6) = cardinality($5::text[])
            )",
        )
        .bind(self.principal.as_str())
        .bind(self.principal_version)
        .bind(self.space.as_str())
        .bind(self.admission_epoch)
        .bind(&self.sessions)
        .bind(now)
        .fetch_one(&self.readers);
        let valid = tokio::select! {
            biased;
            () = self.revocation_cancel.cancelled() => {
                // Distinguish transient authority loss (`Unavailable`) from real revocation.
                if let Err(err) = registry.check()
                    && !matches!(err, PortError::Cancelled(_))
                {
                    return Err(err);
                }
                return Err(denied());
            }
            () = self.caller_cancel.cancelled() => {
                return Err(crate::error::cancelled(
                    "archive authority revalidation",
                    CommitEffect::NotCommitted,
                ));
            }
            result = tokio::time::timeout(std::time::Duration::from_millis(100), read) => {
                result.map_err(|_| crate::error::unavailable(
                    "archive authority read", CommitEffect::NotCommitted,
                ))?.map_err(crate::error::database_not_committed)?
            }
        };
        if !valid {
            return Err(denied());
        }
        Ok(())
    }
}

impl RevocationLease for ArchiveLease {
    fn check(&self) -> Result<(), PortError> {
        self.registry.check()?;
        if self.caller_cancel.is_cancelled() {
            return Err(crate::error::cancelled(
                "archive authority lease",
                CommitEffect::NotCommitted,
            ));
        }
        if let Some(expires_at_ms) = self.expires_at_ms
            && self.clock.now_ms()? >= expires_at_ms
        {
            return Err(denied());
        }
        Ok(())
    }
}

impl ArchiveRevocationLease for ArchiveLease {
    fn revalidate_archive(&self) -> PortFuture<'_, ()> {
        Box::pin(async move {
            if let Err(err) = self.registry.check() {
                if matches!(err, PortError::Cancelled(_)) {
                    return Err(denied());
                }
                return Err(err);
            }
            if self.caller_cancel.is_cancelled() {
                return Err(crate::error::cancelled(
                    "archive authority revalidation",
                    CommitEffect::NotCommitted,
                ));
            }
            if let Some(postgres) = &self.postgres {
                postgres
                    .revalidate(self.clock.now_ms()?, self.registry.as_ref())
                    .await?;
            }
            Ok(())
        })
    }
}

impl ControlService {
    /// Acquire active revocation registration under the same authority locks
    /// used for synchronous effects. A runner drops it after stopping work.
    pub async fn register_archive_job(
        &self,
        budget: CallBudget,
        delegation: &JobDelegation,
    ) -> Result<(SpaceContext, Box<dyn ArchiveRevocationLease>), PortError> {
        let (caller, _, lease) = self
            .register_archive_readers_boxed(budget, delegation, delegation)
            .await?;
        Ok((caller, lease))
    }

    /// Register all selectors before releasing either credential's authority
    /// locks. Both ceilings share one revocation lease and one expiry check.
    pub async fn register_archive_readers(
        &self,
        budget: CallBudget,
        caller: &JobDelegation,
        origin: &JobDelegation,
    ) -> Result<RegisteredArchiveReaders, PortError> {
        let (caller, origin, lease) = self
            .register_archive_readers_boxed(budget, caller, origin)
            .await?;
        Ok(RegisteredArchiveReaders {
            caller,
            origin,
            lease: Arc::from(lease),
        })
    }

    async fn register_archive_readers_boxed(
        &self,
        budget: CallBudget,
        caller: &JobDelegation,
        origin: &JobDelegation,
    ) -> Result<
        (
            SpaceContext,
            Option<SpaceContext>,
            Box<dyn ArchiveRevocationLease>,
        ),
        PortError,
    > {
        if origin.principal() != caller.principal() || origin.scope() != caller.scope() {
            return Err(denied());
        }
        let operation = OperationBudget::new(budget.clone());
        let mut tx = self.store.write(operation.clone()).await?;
        let (caller_auth, origin_auth, lease) = operation
            .run(
                async {
                    let (caller_auth, origin_auth, expires) = self
                        .archive_contexts(tx.inner_mut(), caller, origin, true)
                        .await?;
                    let scope = caller.scope();
                    let mut selectors = caller_auth.selectors_for_revocation([&scope.space_id])?;
                    if let Some(other) = &origin_auth {
                        for selector in other.selectors_for_revocation([&scope.space_id])? {
                            if !selectors.contains(&selector) {
                                selectors.push(selector);
                            }
                        }
                    }
                    // Keep a dedicated registry token linked as a parent of the
                    // caller's token: real revocation or authority loss still
                    // cancels the caller synchronously, while caller-initiated
                    // cancellation never trips `RegistryLease::check()` or turns
                    // `revalidate_archive()` into `AuthenticationFailed`.
                    let revocation_cancel = Cancellation::default();
                    revocation_cancel.link_child(&budget.cancellation);
                    let postgres = match &self.store.backend {
                        crate::store::Backend::Postgres { read_pool, .. } => {
                            Some(PgArchiveAuthority {
                                readers: read_pool.clone(),
                                principal: caller.principal().clone(),
                                principal_version: caller_auth.principal_version() as i64,
                                space: scope.space_id.clone(),
                                admission_epoch: caller_auth.space_admission_epoch(&scope.space_id)
                                    as i64,
                                sessions: selectors
                                    .iter()
                                    .filter_map(|s| match &s.selector {
                                        RevocationSelector::Session(id) => Some(id.to_string()),
                                        _ => None,
                                    })
                                    .collect(),
                                revocation_cancel: revocation_cancel.clone(),
                                caller_cancel: budget.cancellation.clone(),
                            })
                        }
                        crate::store::Backend::Sqlite { .. } => None,
                    };
                    let registry = self
                        .revoker
                        .register(
                            MaintenanceContext {
                                authority: ServiceAuthority::admit(ServicePurpose::Revocation),
                                budget: operation.context(budget.request.clone()),
                            },
                            selectors,
                            revocation_cancel,
                        )
                        .await?;
                    let lease: Box<dyn ArchiveRevocationLease> = Box::new(ArchiveLease {
                        registry,
                        clock: self.clock.clone(),
                        expires_at_ms: expires,
                        caller_cancel: budget.cancellation.clone(),
                        postgres,
                    });
                    Ok((caller_auth, origin_auth, lease))
                },
                CommitEffect::NotCommitted,
            )
            .await?;
        if let Err(err) = operation
            .run(tx.rollback(), CommitEffect::NotCommitted)
            .await
        {
            if matches!(err, PortError::Cancelled(_)) {
                lease.check()?;
            }
            return Err(err);
        }
        lease.check()?;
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

    /// Refresh the delegation without acquiring a new registry lease. This is
    /// also used to observe natural credential expiration while a job runs.
    pub async fn refresh_archive_job(
        &self,
        budget: CallBudget,
        delegation: &JobDelegation,
    ) -> Result<SpaceContext, PortError> {
        let operation = OperationBudget::new(budget.clone());
        let mut tx = self.store.read(operation.clone()).await?;
        let (auth, _, _) = operation
            .run(
                self.archive_contexts(tx.inner_mut(), delegation, delegation, false),
                CommitEffect::NotCommitted,
            )
            .await?;
        tx.finish_with_budget(&operation).await?;
        let budget = operation.context(budget.request);
        SpaceContext::new(auth, delegation.scope().clone(), budget).map_err(Into::into)
    }

    async fn archive_contexts(
        &self,
        tx: &mut Transaction,
        caller: &JobDelegation,
        origin: &JobDelegation,
        lock: bool,
    ) -> Result<(EngineAuthContext, Option<EngineAuthContext>, Option<i64>), PortError> {
        let principal = caller.principal();
        let account = if lock {
            user(tx, principal.as_str()).await?
        } else {
            user_read(tx, principal.as_str()).await?
        };
        let credential = caller.credential_reference();
        let other = origin.credential_reference();
        let different = credential != other;
        let first = self
            .credential_authority(tx, &account, credential, lock)
            .await?;
        let second = if different {
            Some(self.credential_authority(tx, &account, other, lock).await?)
        } else {
            None
        };
        // A Range request has exactly one Space. Do not fetch or lock all of
        // the account's unrelated memberships for each chunk.
        let space = &caller.scope().space_id;
        macro_rules! membership {
            ($schema:literal, $fence:literal) => {
                concat!(
                    "SELECT m.role, a.admission_epoch, a.revision FROM ", $schema, "space_members m
                     JOIN ", $schema, "space_admission a ON a.space_id=m.space_id
                     WHERE m.user_id=$1 AND m.space_id=$2 AND m.admission='active' AND a.state='active'
                     AND NOT EXISTS(SELECT 1 FROM ", $schema, "instance_space i WHERE i.space_id=m.space_id)",
                    $fence
                )
            };
        }
        let (role, epoch, revision) = if lock {
            rows!(tx, (String, i64, i64), fetch_optional,
                membership!("", ""), membership!("v1_control.", " FOR SHARE OF m,a");
                principal.as_str(), space.as_str())?
        } else {
            rows!(tx, (String, i64, i64), fetch_optional,
                membership!("", ""), membership!("v1_control.", "");
                principal.as_str(), space.as_str())?
        }
        .ok_or_else(denied)?;
        let grant = membership_grant(&role)?;
        let attest = |authority| {
            let CredentialAuthority::Human {
                credential,
                source,
                expires_at_ms,
            } = authority
            else {
                return Err(denied());
            };
            let verified = VerifiedHuman::attest(
                principal.clone(),
                source,
                BTreeMap::from([(space.clone(), grant.clone())]),
                false,
            )
            .with_credential(credential)
            .with_principal_version(account.auth_version as u64)
            .with_space_versions(BTreeMap::from([(
                space.clone(),
                (epoch as u64, revision as u64),
            )]));
            Ok((EngineAuthContext::for_human(verified), expires_at_ms))
        };
        let (fresh, mut expires) = attest(first)?;
        let original = if let Some(second) = second {
            let (other, other_expiry) = attest(second)?;
            expires = expires.into_iter().chain(other_expiry).min();
            Some(origin.limit(&other)?)
        } else if caller != origin {
            Some(origin.limit(&fresh)?)
        } else {
            None
        };
        Ok((caller.limit(&fresh)?, original, expires))
    }
}
