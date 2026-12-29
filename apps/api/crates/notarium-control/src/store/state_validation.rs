//! Typed account-state payloads have the same import and service invariants.
use super::values::{closed_json as parse, schedule_timestamp};
use super::{Transaction, target::TargetRecord};
use crate::{
    error::{database_not_committed, invalid},
    service::{schedule_log_id, validate_stored_calendar},
};
use futures_util::TryStreamExt;
use notarium_core::{
    error::{PortError, ValidationReason},
    ids::*,
    model::{FolderRef, HistoryScope, NoteRef},
    ports::{control::*, telemetry::*},
};
use serde::{Serialize, de::DeserializeOwned};

/// The bounded subset of a schedule needed to check retained runs.
#[derive(sqlx::FromRow)]
pub struct ScheduleRunGuard {
    owner_id: String,
    space_id: String,
    deleted_at: Option<i64>,
    revision: i64,
    config_revision: i64,
    updated_at: i64,
    next_slot_utc_ms: Option<i64>,
}

impl ScheduleRunGuard {
    /// Project a validated schedule without retaining its prompt or approvals.
    pub fn from_schedule(row: &TargetRecord) -> Result<Self, PortError> {
        let TargetRecord::AgentSchedules {
            owner_id,
            space_id,
            deleted_at,
            revision,
            config_revision,
            updated_at,
            next_slot_utc_ms,
            ..
        } = row
        else {
            return Err(invalid(ValidationReason::InvalidState));
        };
        Ok(Self {
            owner_id: owner_id.clone(),
            space_id: space_id.clone(),
            deleted_at: *deleted_at,
            revision: *revision,
            config_revision: *config_revision,
            updated_at: *updated_at,
            next_slot_utc_ms: *next_slot_utc_ms,
        })
    }

    /// A paused schedule may resume at its saved due. Every retained run must
    /// precede that due, and its slot must stay covered by the monotonic edit
    /// guard after retention removes the receipt. An exhausted calendar has no
    /// due, and an overdue catch-up may legitimately precede the last edit.
    pub fn check_run(
        &self,
        schedule_id: &str,
        slot_utc_ms: i64,
        history_scope: &str,
        keeper_log_id: &str,
        keeper_project_folder_id: Option<&str>,
    ) -> Result<(), PortError> {
        if self.deleted_at.is_none()
            && (self.revision == self.config_revision
                || slot_utc_ms > self.updated_at
                || self.next_slot_utc_ms.is_some_and(|due| slot_utc_ms >= due))
        {
            return Err(invalid(ValidationReason::InvalidState));
        }
        let schedule_space = SpaceId::parse(&self.space_id)?;
        let history: HistoryScope = parse(history_scope)?;
        if history.space_id != schedule_space {
            return Err(invalid(ValidationReason::InvalidState));
        }
        let project = keeper_project_folder_id.map(FolderId::parse).transpose()?;
        let expected = schedule_log_id(
            &ScheduleId::parse(schedule_id)?,
            &self.owner_id,
            &schedule_space,
            project.as_ref(),
        );
        if keeper_log_id != expected.as_str() {
            return Err(invalid(ValidationReason::InvalidState));
        }
        Ok(())
    }
}

pub(super) async fn validate_schedule_slots(tx: &mut Transaction) -> Result<(), PortError> {
    #[derive(sqlx::FromRow)]
    struct Run {
        schedule_id: String,
        #[sqlx(flatten)]
        schedule: ScheduleRunGuard,
        slot_utc_ms: i64,
        history_scope: String,
        keeper_log_id: String,
        keeper_project_folder_id: Option<String>,
    }

    // Stream one join, including tombstones whose audit is still readable.
    // The owner and Space are immutable. The project belongs to the run.
    let mut runs = match tx {
        Transaction::Sqlite(conn) => sqlx::query_as::<_, Run>(
            "SELECT s.schedule_id,s.owner_id,s.space_id,s.deleted_at,s.revision,s.config_revision,
                    s.updated_at,s.next_slot_utc_ms,r.slot_utc_ms,r.history_scope,r.keeper_log_id,r.keeper_project_folder_id
             FROM agent_schedules s JOIN agent_schedule_runs r ON r.schedule_id=s.schedule_id",
        )
        .fetch(&mut **conn),
        Transaction::Postgres(conn) => sqlx::query_as::<_, Run>(
            "SELECT s.schedule_id,s.owner_id,s.space_id,s.deleted_at,s.revision,s.config_revision,
                    s.updated_at,s.next_slot_utc_ms,r.slot_utc_ms,r.history_scope,r.keeper_log_id,r.keeper_project_folder_id
             FROM v1_control.agent_schedules s JOIN v1_control.agent_schedule_runs r ON r.schedule_id=s.schedule_id",
        )
        .fetch(&mut **conn),
    };
    while let Some(run) = runs.try_next().await.map_err(database_not_committed)? {
        tokio::task::consume_budget().await;
        run.schedule.check_run(
            &run.schedule_id,
            run.slot_utc_ms,
            &run.history_scope,
            &run.keeper_log_id,
            run.keeper_project_folder_id.as_deref(),
        )?;
    }
    Ok(())
}

// These strings are SQL keys, so semantic JSON equality is insufficient. The
// importer accepts exactly the representation produced by ordinary mutations.
fn canonical<T: DeserializeOwned + Serialize>(s: &str) -> Result<T, PortError> {
    let value: T = parse(s)?;
    let encoded =
        serde_json::to_string(&value).map_err(|_| invalid(ValidationReason::InvalidState))?;
    if encoded != s {
        return Err(invalid(ValidationReason::InvalidState));
    }
    Ok(value)
}

fn validate_ability_ref(reference: &AbilityRef) -> Result<(), PortError> {
    reference.validate_structure().map_err(Into::into)
}

fn skill_pins(value: &str) -> Result<Vec<AbilityRef>, PortError> {
    if value.len() > 65_536 {
        return Err(invalid(ValidationReason::InvalidState));
    }
    let refs: Vec<AbilityRef> = parse(value)?;
    if refs.len() > MAX_ATTACHED_SKILLS
        || refs.iter().enumerate().any(|(index, reference)| {
            refs[..index]
                .iter()
                .any(|other| other.identity() == reference.identity())
        })
    {
        return Err(invalid(ValidationReason::InvalidState));
    }
    for reference in &refs {
        validate_ability_ref(reference)?;
    }
    Ok(refs)
}
fn scope(kind: &str, id: &str, space: &str, owner: &str) -> Result<(), PortError> {
    let valid = match kind {
        "personal" => id == owner,
        "space" => id == space,
        "project" => canonical::<FolderRef>(id)?.space_id.as_str() == space,
        _ => false,
    };
    if !valid {
        return Err(invalid(ValidationReason::ScopeMismatch));
    }
    Ok(())
}
pub(super) fn validate(record: &TargetRecord) -> Result<(), PortError> {
    match record {
        TargetRecord::OauthClients { redirect_uris, .. } => {
            let uris: Vec<String> = serde_json::from_str(redirect_uris)
                .map_err(|_| invalid(ValidationReason::InvalidState))?;
            if !(1..=10).contains(&uris.len()) {
                return Err(invalid(ValidationReason::InvalidState));
            }
            for uri in &uris {
                crate::service::oauth::validation::redirect(uri)
                    .map_err(|_| invalid(ValidationReason::InvalidState))?;
            }
        }
        TargetRecord::Pats {
            scope,
            selected_spaces,
            ability_write,
            ..
        }
        | TargetRecord::OauthGrants {
            scope,
            selected_spaces,
            ability_write,
            ..
        }
        | TargetRecord::OauthAccessTokens {
            scope,
            selected_spaces,
            ability_write,
            ..
        } => {
            if !matches!(scope.as_str(), "read" | "write")
                || !matches!(ability_write, 0 | 1)
                || (*ability_write == 1 && scope != "write")
            {
                return Err(invalid(ValidationReason::InvalidAuthority));
            }
            if let Some(raw) = selected_spaces {
                // Up to 4,096 native v1 `SpaceId`s can occupy ~156 KiB of JSON
                // (larger than `closed_json`'s 64 KiB cap), so enforce a bounded
                // byte cap and strict unique `Vec<SpaceId>` decoding directly.
                if raw.len() > 4096 * 48 + 2 {
                    return Err(invalid(ValidationReason::InvalidAuthority));
                }
                let spaces: Vec<SpaceId> = serde_json::from_str(raw)
                    .map_err(|_| invalid(ValidationReason::InvalidAuthority))?;
                if spaces.len() > 4096 {
                    return Err(invalid(ValidationReason::InvalidAuthority));
                }
                let mut seen = std::collections::BTreeSet::new();
                for space in spaces {
                    if !seen.insert(space) {
                        return Err(invalid(ValidationReason::InvalidAuthority));
                    }
                }
            }
        }
        TargetRecord::Credentials {
            id,
            owner_id,
            name,
            kind,
            secret,
            injection,
            disabled_at,
            rpm,
            tpm,
            consent_epoch,
            runtime_epoch,
            revision,
            created_at,
            updated_at,
        } => {
            crate::service::provider::records::validate_stored_credential(
                &super::target::CredentialsRow {
                    id: id.clone(),
                    owner_id: owner_id.clone(),
                    name: name.clone(),
                    kind: kind.clone(),
                    secret: secret.clone(),
                    injection: injection.clone(),
                    disabled_at: *disabled_at,
                    rpm: *rpm,
                    tpm: *tpm,
                    consent_epoch: *consent_epoch,
                    runtime_epoch: *runtime_epoch,
                    revision: *revision,
                    created_at: *created_at,
                    updated_at: *updated_at,
                },
            )?;
        }
        TargetRecord::ProviderResources {
            id,
            owner_id,
            name,
            wire,
            base_url,
            headers,
            credential_id,
            consent_epoch,
            runtime_epoch,
            default_model,
            timeouts,
            rpm,
            tpm,
            disabled_at,
            revision,
        } => {
            crate::service::provider::records::validate_stored_resource(
                &super::target::ProviderResourcesRow {
                    id: id.clone(),
                    owner_id: owner_id.clone(),
                    name: name.clone(),
                    wire: wire.clone(),
                    base_url: base_url.clone(),
                    headers: headers.clone(),
                    credential_id: credential_id.clone(),
                    consent_epoch: *consent_epoch,
                    runtime_epoch: *runtime_epoch,
                    default_model: default_model.clone(),
                    timeouts: timeouts.clone(),
                    rpm: *rpm,
                    tpm: *tpm,
                    disabled_at: *disabled_at,
                    revision: *revision,
                },
            )?;
        }
        TargetRecord::ProviderModels {
            resource_id,
            model_id,
            wire_model_name,
            kind,
            tokenizer_profile,
            max_input,
            max_output,
            dimension,
            capabilities,
            revision,
        } => {
            crate::service::provider::records::validate_stored_model(
                &super::target::ProviderModelsRow {
                    resource_id: resource_id.clone(),
                    model_id: model_id.clone(),
                    wire_model_name: wire_model_name.clone(),
                    kind: kind.clone(),
                    tokenizer_profile: tokenizer_profile.clone(),
                    max_input: *max_input,
                    max_output: *max_output,
                    dimension: *dimension,
                    capabilities: capabilities.clone(),
                    revision: *revision,
                },
            )?;
        }
        TargetRecord::ProviderAttachments {
            id,
            resource_id,
            target_kind,
            target_owner,
            target_space,
            target_project,
            resource_epoch,
            credential_epoch,
            state,
            disclosure,
            expires_at,
            revision,
        } => {
            crate::service::provider::records::validate_stored_attachment(
                &super::target::ProviderAttachmentsRow {
                    id: id.clone(),
                    resource_id: resource_id.clone(),
                    target_kind: target_kind.clone(),
                    target_owner: target_owner.clone(),
                    target_space: target_space.clone(),
                    target_project: target_project.clone(),
                    resource_epoch: *resource_epoch,
                    credential_epoch: *credential_epoch,
                    state: state.clone(),
                    disclosure: disclosure.clone(),
                    expires_at: *expires_at,
                    revision: *revision,
                },
            )?;
        }
        TargetRecord::ProviderBudgetBuckets {
            budget_kind,
            budget_owner,
            window_start_ms,
            window_end_ms,
            rpm_used,
            tpm_reserved,
            tpm_exact,
        } => {
            match budget_kind.as_str() {
                "resource" => {
                    ProviderResourceId::parse(budget_owner)?;
                }
                "credential" => {
                    CredentialId::parse(budget_owner)?;
                }
                "space" => {
                    SpaceId::parse(budget_owner)?;
                }
                _ => return Err(invalid(ValidationReason::InvalidState)),
            }
            if *window_start_ms < 0
                || *window_start_ms % 60_000 != 0
                || window_start_ms.checked_add(60_000) != Some(*window_end_ms)
                || *rpm_used < 0
                || *tpm_reserved < 0
                || *tpm_exact < 0
            {
                return Err(invalid(ValidationReason::InvalidState));
            }
        }
        TargetRecord::ProviderCallLog {
            call_id,
            owner_id,
            principal,
            run_id,
            scope_id,
            intent_key,
            request_hash,
            resource_id,
            credential_id,
            policy_epochs,
            participating_spaces,
            model_id,
            reserved_tokens,
            bucket_keys,
            delivery_state,
            outcome,
            usage_source,
            input_tokens,
            output_tokens,
            diagnostic,
            dispatch_owner,
            created_at,
            settled_at,
        } => {
            crate::service::provider::accounting::validate_stored_call_log(
                &super::target::ProviderCallLogRow {
                    call_id: call_id.clone(),
                    owner_id: owner_id.clone(),
                    principal: principal.clone(),
                    run_id: run_id.clone(),
                    scope_id: scope_id.clone(),
                    intent_key: intent_key.clone(),
                    request_hash: request_hash.clone(),
                    resource_id: resource_id.clone(),
                    credential_id: credential_id.clone(),
                    policy_epochs: policy_epochs.clone(),
                    participating_spaces: participating_spaces.clone(),
                    model_id: model_id.clone(),
                    reserved_tokens: *reserved_tokens,
                    bucket_keys: bucket_keys.clone(),
                    delivery_state: delivery_state.clone(),
                    outcome: outcome.clone(),
                    usage_source: usage_source.clone(),
                    input_tokens: *input_tokens,
                    output_tokens: *output_tokens,
                    diagnostic: diagnostic.clone(),
                    dispatch_owner: dispatch_owner.clone(),
                    created_at: *created_at,
                    settled_at: *settled_at,
                },
            )?;
        }
        TargetRecord::ProviderPreferences {
            owner_id,
            scope_kind,
            scope_id,
            model_kind,
            resource_id,
            model_id,
            revision,
        } => {
            PrincipalId::parse(owner_id)?;
            ProviderResourceId::parse(resource_id)?;
            notarium_core::ids::ModelProfileId::parse(model_id)?;
            if !matches!(model_kind.as_str(), "completion" | "embedding") || *revision < 0 {
                return Err(invalid(ValidationReason::InvalidState));
            }
            match scope_kind.as_str() {
                "personal" => {
                    if scope_id != owner_id {
                        return Err(invalid(ValidationReason::InvalidState));
                    }
                }
                "space" => {
                    SpaceId::parse(scope_id)?;
                }
                "project" => {
                    let (space, folder) = scope_id
                        .split_once(':')
                        .ok_or_else(|| invalid(ValidationReason::InvalidState))?;
                    SpaceId::parse(space)?;
                    FolderId::parse(folder)?;
                }
                _ => return Err(invalid(ValidationReason::InvalidState)),
            }
        }
        TargetRecord::AgentSessions {
            name,
            project_id,
            active_role_id,
            ..
        } => {
            let project: Option<FolderRef> = project_id.as_deref().map(parse).transpose()?;
            if let Some(role) = active_role_id {
                let reference: AbilityRef = parse(role)?;
                validate_ability_ref(&reference)?;
                if !reference.scope.matches_episode_project(project.as_ref()) {
                    return Err(invalid(ValidationReason::ScopeMismatch));
                }
            }
            if name
                .as_ref()
                .is_some_and(|name| name.is_empty() || name.chars().count() > 128)
            {
                return Err(invalid(ValidationReason::InvalidLimit));
            }
        }
        TargetRecord::InstanceSpace {
            singleton,
            space_id,
        } => {
            if *singleton != 1 {
                return Err(invalid(ValidationReason::InvalidState));
            }
            SpaceId::parse(space_id)?;
        }
        TargetRecord::AbilityMutes { ability_id, .. } => {
            AbilityIdentity::parse_mute_key(ability_id)?;
        }
        TargetRecord::AgentTelemetryConfig {
            compact_retention_days,
            detailed_retention_days,
            ..
        } => {
            if !(1..=3650).contains(compact_retention_days)
                || !(1..=*compact_retention_days).contains(detailed_retention_days)
            {
                return Err(invalid(ValidationReason::InvalidLimit));
            }
        }
        TargetRecord::AgentCalls {
            call_id,
            owner_id,
            principal,
            agent,
            transport,
            request_id,
            tool,
            effect,
            domain,
            started_at,
            finished_at,
            duration_ms,
            outcome: raw_outcome,
            reason,
            output_bytes,
            summaries,
            fingerprint,
            projection_version,
            redacted,
            ..
        } => {
            RequestId::parse(call_id)?;
            RequestId::parse(request_id)?;
            PrincipalId::parse(principal)?;
            if let Some(agent) = agent {
                AgentRunId::parse(agent)?;
            }
            parse::<AgentOperation>(&serde_json::to_string(tool).expect("string"))?;
            parse::<AgentTransport>(&serde_json::to_string(transport).expect("string"))?;
            parse::<AgentEffect>(&serde_json::to_string(effect).expect("string"))?;
            let summary: Option<ContentDigest> = parse(summaries)?;
            let outcome: Option<AgentOutcome> = raw_outcome
                .as_ref()
                .map(|s| parse(&serde_json::to_string(s).expect("string")))
                .transpose()?;
            if let Some(reason) = reason {
                parse::<AgentFailure>(&serde_json::to_string(reason).expect("string"))?;
            }
            if domain != "control"
                || *redacted != 1
                || *projection_version != 1
                || principal != owner_id
                || fingerprint.len() != 32
                || finished_at.is_some() != outcome.is_some()
                || finished_at.is_some() != duration_ms.is_some()
                || finished_at.is_some() != output_bytes.is_some()
                || finished_at.is_some() != summary.is_some()
                || finished_at.is_some_and(|at| {
                    at < *started_at || at.checked_sub(*started_at) != *duration_ms
                })
                || (outcome == Some(AgentOutcome::Succeeded) && reason.is_some())
            {
                return Err(invalid(ValidationReason::InvalidState));
            }
        }
        TargetRecord::AgentCallDetails {
            call_id,
            payload,
            created_at,
            expires_at,
        } => {
            RequestId::parse(call_id)?;
            let value: AgentCallDetail = parse(payload)?;
            if value.resources.len() > 200
                || value.counters.len() > 200
                || value.steps.len() > 200
                || *expires_at <= *created_at
            {
                return Err(invalid(ValidationReason::InvalidLimit));
            }
        }
        TargetRecord::AgentRetrievals {
            retrieval_id,
            owner_id,
            principal,
            agent,
            call_id,
            tool,
            query_summary,
            filters,
            hit_refs,
            result_count,
            top_score,
            ..
        } => {
            RequestId::parse(retrieval_id)?;
            PrincipalId::parse(principal)?;
            if let Some(agent) = agent {
                AgentRunId::parse(agent)?;
            }
            if let Some(call) = call_id {
                RequestId::parse(call)?;
            }
            parse::<RetrievalKind>(query_summary)?;
            parse::<ContentDigest>(filters)?;
            let hits: Vec<NoteRef> = parse(hit_refs)?;
            if tool != "search"
                || principal != owner_id
                || hits.len() > 200
                || *result_count < 0
                || hits.len() as i64 > *result_count
                || top_score.is_some_and(|score| !score.is_finite())
            {
                return Err(invalid(ValidationReason::InvalidState));
            }
        }
        TargetRecord::Favorites {
            entity_kind,
            entity_id,
            ..
        } => match entity_kind.as_str() {
            "note" => {
                NoteId::parse(entity_id)?;
            }
            "folder" => {
                FolderId::parse(entity_id)?;
            }
            _ => return Err(invalid(ValidationReason::InvalidState)),
        },
        TargetRecord::ContextSets {
            set_id,
            name,
            note_refs,
            ..
        } => {
            ContextSetId::parse(set_id)?;
            let notes: Vec<NoteRef> = parse(note_refs)?;
            if notes.len() > 200 || name.is_empty() || name.chars().count() > 128 {
                return Err(invalid(ValidationReason::InvalidLimit));
            }
        }
        TargetRecord::ContextSetAttachments {
            set_id,
            target_kind,
            target_id,
            target_space,
            owner_id,
            ..
        } => {
            ContextSetId::parse(set_id)?;
            scope(target_kind, target_id, target_space, owner_id)?;
        }
        TargetRecord::ContextScopePins {
            owner_id,
            target_kind,
            target_id,
            target_space,
            ..
        } => scope(target_kind, target_id, target_space, owner_id)?,
        TargetRecord::ContextOrder {
            owner_id,
            target_kind,
            target_id,
            target_space,
            entry_kind,
            entry_ref,
            ..
        } => {
            scope(target_kind, target_id, target_space, owner_id)?;
            match entry_kind.as_str() {
                "set" => {
                    ContextSetId::parse(entry_ref)?;
                }
                "note" => {
                    canonical::<NoteRef>(entry_ref)?;
                }
                _ => return Err(invalid(ValidationReason::InvalidState)),
            }
        }
        TargetRecord::AgentSchedules {
            space_id,
            project_folder_id,
            title,
            init_prompt,
            config_revision,
            cron_expr,
            timezone,
            approved_role,
            approved_skills,
            budgets,
            next_slot_utc_ms,
            deleted_at,
            revision,
            ..
        } => {
            let schedule_space = SpaceId::parse(space_id)?;
            let schedule_project = project_folder_id
                .as_deref()
                .map(FolderId::parse)
                .transpose()?
                .map(|folder_id| FolderRef {
                    space_id: schedule_space.clone(),
                    folder_id,
                });
            let role: AbilityRef = parse(approved_role)?;
            validate_ability_ref(&role)?;
            let role_in_scope = match &role.scope {
                AbilityScope::Project(folder) => schedule_project.as_ref() == Some(folder),
                AbilityScope::Space(space) => space == &schedule_space,
                AbilityScope::Instance | AbilityScope::System => true,
            };
            if !role_in_scope {
                return Err(invalid(ValidationReason::ScopeMismatch));
            }
            let skills = skill_pins(approved_skills)?;
            if skills.iter().any(|skill| {
                skill.identity == role.identity || !role.scope.can_attach(&skill.scope)
            }) {
                return Err(invalid(ValidationReason::ScopeMismatch));
            }
            let limits: RunLimits = parse(budgets)?;
            let title_invalid = if deleted_at.is_some() {
                !title.is_empty()
            } else {
                title.is_empty() || title.len() > 512 || title.chars().count() > 128
            };
            let prompt_invalid = if deleted_at.is_some() {
                !init_prompt.is_empty()
            } else {
                init_prompt.is_empty() || init_prompt.len() > 32768
            };
            if !limits.fits(RunLimits::HARD_CEILING)
                || title_invalid
                || prompt_invalid
                || cron_expr.len() > 256
                || timezone.len() > 128
                || *revision < 0
                || *config_revision < 0
                || *config_revision > *revision
            {
                return Err(invalid(ValidationReason::InvalidState));
            }
            next_slot_utc_ms.map(schedule_timestamp).transpose()?;
            validate_stored_calendar(cron_expr, timezone, *next_slot_utc_ms)?;
        }
        TargetRecord::McpDedup {
            owner,
            actor,
            request_key,
            request_hash,
            operation,
            safe_result,
            effect,
            state,
            owner_call,
            ..
        } => {
            notarium_core::ids::CommandKey::parse(request_key)?;
            let valid_actor = PrincipalId::parse(actor).is_ok()
                || GrantId::parse(actor).is_ok()
                || AgentRunId::parse(actor).is_ok();
            if !valid_actor
                || operation.is_empty()
                || operation.len() > 128
                || request_hash.len() != 32
                || safe_result.len() > 65_536
                || !matches!(effect.as_str(), "none" | "read" | "write" | "external")
                || !matches!(state.as_str(), "tentative" | "shared" | "committed")
            {
                return Err(invalid(ValidationReason::InvalidState));
            }
            match (state.as_str(), owner_call.as_deref()) {
                ("tentative", Some(call_id)) => {
                    if call_id.len() > 256 {
                        return Err(invalid(ValidationReason::InvalidState));
                    }
                    notarium_core::ids::RequestId::parse(call_id)?;
                }
                ("shared" | "committed", None) => {}
                _ => return Err(invalid(ValidationReason::InvalidState)),
            }
            notarium_core::ports::mcp_journal::validate_mcp_journal_for_owner(
                owner,
                operation,
                safe_result,
            )?;
        }
        TargetRecord::AgentScheduleRuns {
            slot_utc_ms,
            claim_request_hash,
            owner_auth_version,
            config_revision,
            admission_epoch,
            history_scope,
            expires_at,
            reserved_next_slot,
            approved_skills,
            status,
            finished_at,
            started_at,
            ..
        } => {
            schedule_timestamp(*slot_utc_ms)?;
            reserved_next_slot.map(schedule_timestamp).transpose()?;
            skill_pins(approved_skills)?;
            let _: HistoryScope = parse(history_scope)?;
            if history_scope.len() > 2048
                || claim_request_hash.len() != 32
                || *expires_at <= *started_at
                || expires_at.saturating_sub(*started_at)
                    > RunLimits::HARD_CEILING.timeout_ms as i64
                || *owner_auth_version < 0
                || *config_revision < 0
                || *admission_epoch < 0
                || reserved_next_slot.is_some_and(|slot| slot <= *slot_utc_ms)
                || matches!(status.as_str(), "succeeded" | "failed" | "unknown")
                    != finished_at.is_some()
            {
                return Err(invalid(ValidationReason::InvalidState));
            }
        }
        _ => (),
    };
    Ok(())
}
