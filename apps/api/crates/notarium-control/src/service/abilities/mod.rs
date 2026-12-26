//! Per-owner ability mutes and live role validation against canonical skill notes.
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
    auth::{Cap, PrincipalKind},
    classes::{AbilityKind, DocClass},
    error::{CommitEffect, PortError, ValidationReason},
    ids::*,
    model::{FolderRef, Lifecycle, NoteRef},
    ports::{control::*, *},
};
use std::collections::BTreeSet;

pub(crate) const ABILITY_MUTES_BY_OWNER_SQLITE_SQL: &str =
    "SELECT ability_id FROM ability_mutes WHERE owner_id=$1 ORDER BY ability_id LIMIT 4097";
pub(crate) const ABILITY_MUTES_BY_OWNER_POSTGRES_SQL: &str = "SELECT ability_id FROM v1_control.ability_mutes WHERE owner_id=$1 ORDER BY ability_id LIMIT 4097";

pub(super) fn role_scope_matches_project(
    scope: &AbilityScope,
    project: Option<&FolderRef>,
) -> bool {
    match scope {
        AbilityScope::Project(role_project) => project == Some(role_project),
        AbilityScope::Space(role_space) => {
            project.is_none_or(|active| &active.space_id == role_space)
        }
        AbilityScope::Instance | AbilityScope::System => true,
    }
}

pub(super) fn role_admitted_by_auth(
    auth: &notarium_core::auth::EngineAuthContext,
    reference: &AbilityRef,
) -> bool {
    match (&reference.scope, &reference.identity) {
        (AbilityScope::System, AbilityIdentity::System { name }) => {
            auth.can_view_system_ability(name)
        }
        (AbilityScope::Instance, AbilityIdentity::Note { note }) => {
            auth.is_instance_space(&note.space_id)
                && auth
                    .in_app_provider()
                    .is_none_or(|iap| iap.primary_classes.contains(&DocClass::Skill))
                && auth.spaces().get(&note.space_id).is_some_and(|grant| {
                    grant.read_classes.contains(&DocClass::Skill) && grant.project_root.is_none()
                })
        }
        (AbilityScope::Space(space), AbilityIdentity::Note { note }) => {
            &note.space_id == space
                && !auth.is_instance_space(space)
                && auth.spaces().get(space).is_some_and(|grant| {
                    grant.read_classes.contains(&DocClass::Skill) && grant.project_root.is_none()
                })
        }
        (AbilityScope::Project(project), AbilityIdentity::Note { note }) => {
            note.space_id == project.space_id
                && !auth.is_instance_space(&project.space_id)
                && auth.spaces().get(&project.space_id).is_some_and(|grant| {
                    grant.read_classes.contains(&DocClass::Skill)
                        && grant
                            .project_root
                            .as_ref()
                            .is_none_or(|root| root == &project.folder_id)
                })
        }
        _ => false,
    }
}

pub(super) async fn is_ability_muted_db(
    tx: &mut Transaction,
    owner: &PrincipalId,
    identity: &AbilityIdentity,
) -> Result<bool, PortError> {
    let key = identity.mute_key();
    let row = rows!(
        tx,
        (i64,),
        fetch_optional,
        "SELECT CAST(1 AS BIGINT) FROM ability_mutes WHERE owner_id=$1 AND ability_id=$2",
        "SELECT CAST(1 AS BIGINT) FROM v1_control.ability_mutes WHERE owner_id=$1 AND ability_id=$2";
        owner.as_str(),
        &key
    )?;
    Ok(row.is_some())
}

pub(super) async fn any_ability_muted_db(
    tx: &mut Transaction,
    owner: &PrincipalId,
    identities: &[AbilityIdentity],
) -> Result<bool, PortError> {
    if identities.is_empty() {
        return Ok(false);
    }
    if identities.len() == 1 {
        return is_ability_muted_db(tx, owner, &identities[0]).await;
    }
    let mut keys: Vec<String> = identities.iter().map(AbilityIdentity::mute_key).collect();
    keys.sort();
    keys.dedup();
    let found: Option<i64> = match tx {
        Transaction::Sqlite(conn) => {
            let encoded = serde_json::to_string(&keys)
                .map_err(|_| invalid(ValidationReason::InvalidState))?;
            sqlx::query_scalar(
                "SELECT CAST(1 AS BIGINT) \
                 FROM json_each(?2) j \
                 CROSS JOIN ability_mutes m \
                 WHERE m.owner_id = ?1 AND m.ability_id = j.value \
                 LIMIT 1",
            )
            .bind(owner.as_str())
            .bind(&encoded)
            .fetch_optional(&mut **conn)
            .await
            .map_err(crate::error::database_not_committed)?
        }
        Transaction::Postgres(conn) => sqlx::query_scalar(
            "SELECT CAST(1 AS BIGINT) \
             FROM v1_control.ability_mutes \
             WHERE owner_id = $1 AND ability_id = ANY($2::text[]) \
             LIMIT 1",
        )
        .bind(owner.as_str())
        .bind(&keys)
        .fetch_optional(&mut **conn)
        .await
        .map_err(crate::error::database_not_committed)?,
    };
    Ok(found.is_some())
}

pub(super) async fn list_ability_mutes_db(
    tx: &mut Transaction,
    owner: &PrincipalId,
) -> Result<BTreeSet<AbilityIdentity>, PortError> {
    let fetched = rows!(
        tx,
        (String,),
        fetch_all,
        ABILITY_MUTES_BY_OWNER_SQLITE_SQL,
        ABILITY_MUTES_BY_OWNER_POSTGRES_SQL;
        owner.as_str()
    )?;
    if fetched.len() > 4096 {
        return Err(invalid(ValidationReason::BudgetExceeded));
    }
    let mut out = BTreeSet::new();
    for (raw,) in fetched {
        out.insert(AbilityIdentity::parse_mute_key(&raw)?);
    }
    Ok(out)
}

impl ControlService {
    pub(super) async fn check_active_role_catalog(
        &self,
        ctx: &AccountContext,
        reference: &AbilityRef,
        project: Option<&FolderRef>,
    ) -> Result<Option<AbilitySummary>, PortError> {
        if !role_admitted_by_auth(ctx.auth(), reference)
            || !role_scope_matches_project(&reference.scope, project)
        {
            return Ok(None);
        }
        let summary = match self
            .catalog
            .ability_summary(ctx.clone(), reference.identity.clone())
            .await
        {
            Ok(summary) => summary,
            Err(error) if hidden(&error) => return Ok(None),
            Err(error) => return Err(error),
        };
        if summary.reference == *reference
            && summary.kind == AbilityKind::Role
            && summary.lifecycle == Lifecycle::Active
            && summary.healthy
        {
            Ok(Some(summary))
        } else {
            Ok(None)
        }
    }
}

fn authorize_ability_mute_target(
    auth: &notarium_core::auth::EngineAuthContext,
    ability: &AbilityIdentity,
) -> Result<(), PortError> {
    Ok(auth.authorize_ability_mute(ability)?)
}

fn replay_post_check_error(error: PortError) -> PortError {
    use notarium_core::error::{OperationalFailure, RetryAdvice};
    let upgrade = |failure: OperationalFailure| {
        OperationalFailure::new(
            failure.diagnostic_ref(),
            CommitEffect::Unknown,
            RetryAdvice::RetrySameCommand,
            true,
        )
        .unwrap_or(failure)
    };
    match error {
        PortError::Unavailable(failure) => PortError::Unavailable(upgrade(failure)),
        PortError::DeadlineExceeded(failure) => PortError::DeadlineExceeded(upgrade(failure)),
        PortError::Cancelled(failure) => PortError::Cancelled(upgrade(failure)),
        PortError::Internal(failure) => PortError::Internal(upgrade(failure)),
        PortError::Domain(DomainError::RateLimited { .. }) => {
            let digest = ContentDigest::from_bytes(
                *blake3::hash(b"set-ability-mute replay recheck rate limited").as_bytes(),
            );
            PortError::Unavailable(
                OperationalFailure::new(
                    digest,
                    CommitEffect::Unknown,
                    RetryAdvice::RetrySameCommand,
                    true,
                )
                .expect("retryable operational failure is valid"),
            )
        }
        PortError::Domain(other) => PortError::Domain(other),
    }
}

fn matches_mute_target(
    reference: &AbilityRef,
    ability: &AbilityIdentity,
    scope: &AbilityScope,
) -> bool {
    &reference.identity == ability && &reference.scope == scope
}

impl ControlService {
    async fn read_ability_mutes(
        &self,
        ctx: &AccountContext,
        budget: &OperationBudget,
    ) -> Result<
        (
            notarium_core::auth::EngineAuthContext,
            BTreeSet<AbilityIdentity>,
        ),
        PortError,
    > {
        let (mut rtx, auth) = self
            .open_revalidated_read(budget, &ctx.budget.request, ctx.auth())
            .await?;
        let result = budget
            .run(
                list_ability_mutes_db(rtx.inner_mut(), auth.principal()),
                CommitEffect::NotCommitted,
            )
            .await;
        budget.run(rtx.finish(), CommitEffect::NotCommitted).await?;
        let mut mutes = result?;
        let is_keeper = matches!(auth.kind(), PrincipalKind::Keeper(_));
        let provider_allows_instance_skill = auth
            .in_app_provider()
            .is_none_or(|iap| iap.primary_classes.contains(&DocClass::Skill));
        mutes.retain(|id| match id {
            AbilityIdentity::Note { note } => {
                auth.spaces()
                    .get(&note.space_id)
                    .is_some_and(|g| g.read_classes.contains(&DocClass::Skill))
                    && (!auth.is_instance_space(&note.space_id) || provider_allows_instance_skill)
                    && (!is_keeper || auth.readonly_abilities().contains(note))
            }
            AbilityIdentity::System { name } => auth.can_view_system_ability(name),
        });
        Ok((auth, mutes))
    }

    pub(super) async fn ability_mute_filter(
        &self,
        ctx: AccountContext,
    ) -> Result<AbilityMuteFilter, PortError> {
        // A directory move may make a skill visible after this read. Only
        // the catalog decides which references can enter the result.
        let budget = OperationBudget::new(ctx.budget.clone());
        let (_, mutes) = self.read_ability_mutes(&ctx, &budget).await?;
        Ok(AbilityMuteFilter::new(mutes))
    }

    pub async fn list_ability_mutes(
        &self,
        ctx: AccountContext,
    ) -> Result<BTreeSet<AbilityIdentity>, PortError> {
        let budget = OperationBudget::new(ctx.budget.clone());
        let (auth, mut mutes) = self.read_ability_mutes(&ctx, &budget).await?;
        let pinned_notes: Vec<NoteRef> = mutes
            .iter()
            .filter_map(|id| match id {
                AbilityIdentity::Note { note }
                    if auth
                        .spaces()
                        .get(&note.space_id)
                        .is_some_and(|g| g.project_root.is_some()) =>
                {
                    Some(note.clone())
                }
                _ => None,
            })
            .collect();
        if !pinned_notes.is_empty() {
            // The catalog checks the current nearest project, including the
            // Space-scope exception at the root. Revalidation already rejects
            // Keepers with a muted approved ability in this read snapshot.
            let current = AccountContext::new(auth.clone(), budget.context(ctx.budget.request));
            let visible = budget
                .run(
                    self.catalog_visible_notes_batch(&current, pinned_notes),
                    CommitEffect::NotCommitted,
                )
                .await?;
            mutes.retain(|id| match id {
                AbilityIdentity::Note { note }
                    if auth
                        .spaces()
                        .get(&note.space_id)
                        .is_some_and(|g| g.project_root.is_some()) =>
                {
                    visible.contains(note)
                }
                _ => true,
            });
        }
        Ok(mutes)
    }

    // A receipt survives edits and deletion. An active note that has left the
    // ability directory or changed its scope cannot stand in for the old target.
    async fn check_mute_replay(
        &self,
        ctx: AccountContext,
        ability: &AbilityIdentity,
        scope: &AbilityScope,
    ) -> Result<(), PortError> {
        match self
            .catalog
            .ability_summary(ctx.clone(), ability.clone())
            .await
        {
            Ok(summary) if matches_mute_target(&summary.reference, ability, scope) => Ok(()),
            Ok(_) => Err(DomainError::ResourceNotFound.into()),
            Err(PortError::Domain(DomainError::ResourceNotFound)) => {
                let AbilityIdentity::Note { note } = ability else {
                    return Ok(());
                };
                match self.catalog_note(&ctx, note).await {
                    Ok(_) => Err(DomainError::ResourceNotFound.into()),
                    Err(PortError::Domain(DomainError::ResourceNotFound)) => Ok(()),
                    Err(err) => Err(err),
                }
            }
            Err(err) => Err(err),
        }
    }

    pub async fn set_ability_mute(
        &self,
        ctx: AccountContext,
        request: AccountMutation<SetAbilityMute>,
    ) -> Result<ControlCommit<SetAbilityMute>, PortError> {
        let input = request.input;
        if let AbilityIdentity::System { name } = &input.ability
            && !AbilityIdentity::validate_system_name(name)
        {
            return Err(invalid(ValidationReason::InvalidQuery));
        }
        if !(ctx.auth().human_management() || ctx.auth().has_cap(Cap::AbilityWrite)) {
            return Err(DomainError::AbilityWriteForbidden.into());
        }
        if ctx.auth().taint().is_tainted() {
            return Err(DomainError::CrossSpaceTainted.into());
        }
        let command = Command::new(request.identity, "set-ability-mute", &input)?;
        command.require(ctx.auth().principal(), ctx.auth().principal())?;
        let budget = OperationBudget::new(ctx.budget.clone());
        let mut ability_pin: Option<Box<dyn ScheduleAbilityLease>> = None;
        if let Some(AbilityVersion { revision, scope }) = &input.expected {
            let (mut rtx, auth) = self
                .open_revalidated_read(&budget, &ctx.budget.request, ctx.auth())
                .await?;
            let replayed = budget
                .run(
                    async {
                        authorize_ability_mute_target(&auth, &input.ability)?;
                        let _owner = user_read(rtx.inner_mut(), auth.principal().as_str()).await?;
                        command.replay::<SetAbilityMute>(rtx.inner_mut()).await
                    },
                    CommitEffect::NotCommitted,
                )
                .await;
            let finish = budget.run(rtx.finish(), CommitEffect::NotCommitted).await;
            let replayed = replayed?;
            finish?;
            let catalog_ctx = AccountContext::new(auth, budget.context(ctx.budget.request.clone()));
            if let Some((revision, saved)) = replayed {
                budget
                    .run(
                        self.check_mute_replay(catalog_ctx, &input.ability, scope),
                        CommitEffect::Unknown,
                    )
                    .await
                    .map_err(replay_post_check_error)?;
                return Ok(ControlCommit {
                    revision,
                    value: saved.value,
                    replayed: true,
                });
            }
            match &input.ability {
                AbilityIdentity::Note { note } => {
                    let mut pin = self
                        .catalog
                        .pin_ability_revision(catalog_ctx, note.clone(), revision.clone())
                        .await?;
                    if !matches!(pin.abilities(), [summary] if matches_mute_target(&summary.reference, &input.ability, scope))
                    {
                        let _ = pin.close().await;
                        return Err(DomainError::ResourceNotFound.into());
                    }
                    ability_pin = Some(pin);
                }
                AbilityIdentity::System { .. } => {
                    let summary = self
                        .catalog
                        .ability_summary(catalog_ctx, input.ability.clone())
                        .await?;
                    if !matches_mute_target(&summary.reference, &input.ability, scope) {
                        return Err(DomainError::ResourceNotFound.into());
                    }
                    if &summary.reference.revision != revision {
                        return Err(DomainError::RevisionConflict {
                            current: summary.reference.revision,
                            lineage: None,
                        }
                        .into());
                    }
                }
            }
        }
        let write_budget =
            budget.clamped_to_pin(ability_pin.as_deref().and_then(|pin| pin.pin_deadline()));
        let mut tx = match self.store.write(write_budget.clone()).await {
            Ok(tx) => tx,
            Err(err) => {
                if let Some(mut pin) = ability_pin {
                    let _ = pin.close().await;
                }
                return Err(err);
            }
        };
        if let Some(pin) = ability_pin {
            tx.hold_schedule_pin(pin);
        }
        let mute_res = write_budget
            .run(
                async {
                    let auth = self.revalidate(tx.inner_mut(), ctx.auth()).await?;
                    authorize_ability_mute_target(&auth, &input.ability)?;
                    let owner = user(tx.inner_mut(), auth.principal().as_str()).await?;
                    if let Some((revision, saved)) =
                        command.replay::<SetAbilityMute>(tx.inner_mut()).await?
                    {
                        return Ok((revision, saved, true));
                    }
                    if command.identity.expected != ControlRevision::ZERO {
                        expect_revision(&owner, command.identity.expected)?;
                    }
                    let now = self.clock.now_ms()?;
                    let key = input.ability.mute_key();
                    if input.muted {
                        let exists: Option<(i64,)> = rows!(
                            tx.inner_mut(),
                            (i64,),
                            fetch_optional,
                            "SELECT 1 FROM ability_mutes WHERE owner_id=$1 AND ability_id=$2",
                            "SELECT 1::BIGINT FROM v1_control.ability_mutes WHERE owner_id=$1 AND ability_id=$2";
                            &owner.user_id,
                            &key
                        )?;
                        if exists.is_none() {
                            let count: (i64,) = rows!(
                                tx.inner_mut(),
                                (i64,),
                                fetch_one,
                                "SELECT count(*) FROM (SELECT 1 FROM ability_mutes WHERE owner_id=$1 LIMIT 4096)",
                                "SELECT count(*)::BIGINT FROM (SELECT 1 FROM v1_control.ability_mutes WHERE owner_id=$1 LIMIT 4096) existing";
                                &owner.user_id
                            )?;
                            if count.0 >= 4096 {
                                return Err(invalid(ValidationReason::BudgetExceeded));
                            }
                        }
                        let record = TargetRecord::from(AbilityMutesRow {
                            owner_id: owner.user_id.clone(),
                            ability_id: key.clone(),
                            muted_at: now,
                        });
                        record.validate()?;
                        execute!(
                            tx.inner_mut(),
                            "INSERT INTO ability_mutes(owner_id,ability_id,muted_at) VALUES($1,$2,$3) ON CONFLICT(owner_id,ability_id) DO UPDATE SET muted_at=excluded.muted_at",
                            "INSERT INTO v1_control.ability_mutes(owner_id,ability_id,muted_at) VALUES($1,$2,$3) ON CONFLICT(owner_id,ability_id) DO UPDATE SET muted_at=excluded.muted_at";
                            &owner.user_id,
                            &key,
                            now
                        )?;
                    } else {
                        execute!(
                            tx.inner_mut(),
                            "DELETE FROM ability_mutes WHERE owner_id=$1 AND ability_id=$2",
                            "DELETE FROM v1_control.ability_mutes WHERE owner_id=$1 AND ability_id=$2";
                            &owner.user_id,
                            &key
                        )?;
                    }
                    let next_rev = next(owner.revision)?;
                    execute!(
                        tx.inner_mut(),
                        "UPDATE users SET revision=$1 WHERE user_id=$2",
                        "UPDATE v1_control.users SET revision=$1 WHERE user_id=$2";
                        next_rev,
                        &owner.user_id
                    )?;
                    let revision = ControlRevision::new(next_rev as u64)?;
                    let saved = SavedResult {
                        value: input,
                        events: vec![],
                    };
                    command.save(tx.inner_mut(), revision, &saved, now).await?;
                    Ok((revision, saved, false))
                },
                CommitEffect::NotCommitted,
            )
            .await;
        let (revision, saved, replayed) = match mute_res {
            Ok(values) => values,
            Err(err) => {
                write_budget.rollback_tx(tx).await;
                return Err(err);
            }
        };
        if replayed {
            write_budget.rollback_tx(tx).await;
        } else {
            write_budget.commit_tx(tx).await?;
        }
        Ok(ControlCommit {
            revision,
            value: saved.value,
            replayed,
        })
    }
}
