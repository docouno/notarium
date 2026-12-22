use super::super::{commands::Command, spaces::require_owner};
use super::{
    ProviderService,
    attachments::{check_member, credential_for_selection, epochs},
    records::*,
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
    auth::{
        ChatAudience, EngineAuthContext, InAppProviderScope, PrincipalKind, ProviderSpaceGrant,
        Space, SpaceKind, SpaceLifecycle,
    },
    classes::{DocClass, ProviderAudience, ProviderPolicy},
    error::{CommitEffect, PortError, ValidationReason},
    ids::*,
    model::{FolderRef, HistoryScope},
    ports::{control::*, *},
};
use std::collections::{BTreeMap, BTreeSet};

pub(in crate::service) fn unavailable() -> PortError {
    DomainError::Provider {
        error: ProviderErrorCode::Unavailable,
    }
    .into()
}
pub(super) fn preference_scope(
    scope: &ProviderPreferenceScope,
    owner: &PrincipalId,
) -> (&'static str, String) {
    match scope {
        ProviderPreferenceScope::Personal => ("personal", owner.to_string()),
        ProviderPreferenceScope::Space(space) => ("space", space.to_string()),
        ProviderPreferenceScope::Project(project) => (
            "project",
            format!("{}:{}", project.space_id, project.folder_id),
        ),
    }
}
fn active(
    row: &ProviderAttachmentsRow,
    resource: &ProviderResourcesRow,
    credential_epoch: Option<i64>,
    now: i64,
) -> bool {
    row.state == "approved"
        && row.resource_epoch == resource.consent_epoch
        && row.credential_epoch == credential_epoch
        && row.expires_at.is_none_or(|time| time > now)
}
fn model_kind_name(kind: PreferenceModelKind) -> &'static str {
    match kind {
        PreferenceModelKind::Completion => "completion",
        PreferenceModelKind::Embedding => "embedding",
    }
}
fn matches_preference_kind(actual: &ProviderModelKind, wanted: PreferenceModelKind) -> bool {
    matches!(
        (actual, wanted),
        (
            ProviderModelKind::Completion,
            PreferenceModelKind::Completion
        ) | (
            ProviderModelKind::Embedding { .. },
            PreferenceModelKind::Embedding
        )
    )
}
pub(super) struct PolicyAdmission {
    pub policy: ProviderPolicy,
    pub project_only: Option<FolderRef>,
    pub expires_at_ms: Option<i64>,
}

/// Controls which Spaces `revalidate_in_app_provider_tx` evaluates against live
/// `provider_attachments`. Defaults to `All` for full fail-closed revalidation;
/// single-Space and control-housekeeping paths narrow to `PrimaryOnly` or
/// `Spaces(&[..])` to keep SQL work O(1) without relaxing primary-Space admission.
#[derive(Clone, Copy, Debug)]
pub(in crate::service) enum ProviderRevalidationScope<'a> {
    All,
    PrimaryOnly,
    Spaces(&'a [SpaceId]),
}

/// Per-Space live consent summary captured during `revalidate_in_app_provider_tx`
/// so callers like `fence_canonical_effect` and `select_provider` reuse the
/// already-fetched provider/model/attachment facts within the same transaction.
#[derive(Clone, Debug)]
pub(in crate::service) struct RevalidatedSpacePolicy {
    pub allowed_classes: BTreeSet<DocClass>,
    pub audience: ProviderAudience,
    pub project_only: Option<FolderRef>,
    pub expires_at_ms: Option<i64>,
}

/// Live provider metadata and per-Space consent facts returned by
/// `revalidate_in_app_provider_tx` inside the revalidation transaction.
#[derive(Clone, Debug)]
pub(in crate::service) struct RevalidatedProviderFacts {
    pub runtime_epochs: ProviderRuntimeEpochs,
    pub completion: CompletionModelLimits,
    pub revocation_scope: ProviderRevocationScope,
    pub spaces: BTreeMap<SpaceId, RevalidatedSpacePolicy>,
}

enum ProviderNarrowMode<'a> {
    Initial {
        resource_id: &'a ProviderResourceId,
        model_id: &'a ModelProfileId,
        primary_space: &'a SpaceId,
        primary_project: Option<&'a FolderRef>,
    },
    Revalidate {
        iap: &'a InAppProviderScope,
        full_primary_grant: Option<&'a notarium_core::auth::SpaceGrant>,
        scope: ProviderRevalidationScope<'a>,
    },
}

/// Live `InAppProviderScope` revalidation inside `ControlService::revalidate_inner`.
/// Re-checks provider resource status, active owner, credential consent epoch,
/// completion model kind, and live non-expired attachments across the requested
/// `ProviderRevalidationScope`, failing closed on revocation, expiry, or empty
/// consent intersection.
pub(in crate::service) async fn revalidate_in_app_provider_tx(
    tx: &mut Transaction,
    owner: &UsersRow,
    full_current: &EngineAuthContext,
    intersected: &EngineAuthContext,
    iap: &InAppProviderScope,
    scope: ProviderRevalidationScope<'_>,
    now: i64,
) -> Result<(EngineAuthContext, RevalidatedProviderFacts), PortError> {
    narrow_auth_for_provider_tx(
        tx,
        owner,
        intersected,
        ProviderNarrowMode::Revalidate {
            iap,
            full_primary_grant: full_current.spaces().get(&iap.primary_space),
            scope,
        },
        now,
    )
    .await
}

fn map_revalidation_consent_err(err: DomainError) -> PortError {
    if matches!(
        err,
        DomainError::ValidationFailed { ref diagnostic }
            if diagnostic.reason == ValidationReason::ProviderConsentRequired
    ) {
        unavailable()
    } else {
        PortError::from(err)
    }
}

async fn narrow_auth_for_provider_tx(
    tx: &mut Transaction,
    owner: &UsersRow,
    auth: &EngineAuthContext,
    mode: ProviderNarrowMode<'_>,
    now: i64,
) -> Result<(EngineAuthContext, RevalidatedProviderFacts), PortError> {
    if !matches!(
        auth.kind(),
        PrincipalKind::AgentRun(_) | PrincipalKind::Keeper(_)
    ) || auth.is_proposal_read()
    {
        return Err(DomainError::AccessDenied.into());
    }
    let (
        resource_id,
        model_id,
        primary_space,
        primary_project,
        primary_grant_fallback,
        existing_primary_classes,
        reval_scope,
        is_revalidation,
    ) = match mode {
        ProviderNarrowMode::Initial {
            resource_id,
            model_id,
            primary_space,
            primary_project,
        } => (
            resource_id,
            model_id,
            primary_space,
            primary_project,
            None,
            auth.in_app_provider().map(|iap| &iap.primary_classes),
            ProviderRevalidationScope::All,
            false,
        ),
        ProviderNarrowMode::Revalidate {
            iap,
            full_primary_grant,
            scope,
        } => (
            &iap.provider,
            &iap.model,
            &iap.primary_space,
            iap.primary_project.as_ref(),
            full_primary_grant,
            Some(&iap.primary_classes),
            scope,
            true,
        ),
    };
    if auth.is_instance_space(primary_space) {
        return Err(unavailable());
    }
    let has_primary_in_auth = auth.spaces().contains_key(primary_space);
    let primary_grant = auth
        .spaces()
        .get(primary_space)
        .or(primary_grant_fallback)
        .ok_or_else(unavailable)?;
    if let Some(project) = primary_project
        && primary_grant
            .project_root
            .as_ref()
            .is_some_and(|root| root != &project.folder_id)
    {
        return Err(DomainError::ResourceNotFound.into());
    }
    let resource = resource_read(tx, resource_id.as_str())
        .await
        .map_err(unavailable_if_missing)?;
    if resource.disabled_at.is_some() {
        return Err(unavailable());
    }
    let owner_auth_version = if resource.owner_id == owner.user_id {
        if owner.disabled_at.is_some() {
            return Err(unavailable());
        }
        owner.auth_version
    } else {
        rows!(
            tx,
            (i64,),
            fetch_optional,
            "SELECT auth_version FROM users WHERE user_id=$1 AND disabled_at IS NULL",
            "SELECT auth_version FROM v1_control.users WHERE user_id=$1 AND disabled_at IS NULL";
            &resource.owner_id
        )?
        .ok_or_else(unavailable)?
        .0
    };
    let credential = credential_for_selection(tx, &resource)
        .await
        .map_err(unavailable_if_missing)?;
    let credential_epoch = credential.as_ref().map(|row| row.consent_epoch);
    let loaded = model_info(
        &model_read(tx, &resource.id, model_id.as_str())
            .await
            .map_err(unavailable_if_missing)?,
    )?;
    if loaded.model.kind != ProviderModelKind::Completion {
        return Err(unavailable());
    }
    let effective_primary_project = primary_project
        .map(|project| &project.folder_id)
        .or(primary_grant.project_root.as_ref());
    let include_space = |space_id: &SpaceId| -> bool {
        if space_id == primary_space {
            return true;
        }
        match reval_scope {
            ProviderRevalidationScope::All => true,
            ProviderRevalidationScope::PrimaryOnly => false,
            ProviderRevalidationScope::Spaces(targets) => targets.iter().any(|t| t == space_id),
        }
    };
    let mut candidate_spaces: Vec<String> = auth
        .spaces()
        .iter()
        .filter(|(id, grant)| {
            !auth.is_instance_space(id)
                && include_space(id)
                && (**id == *primary_space || grant.project_root.is_none() || !has_primary_in_auth)
        })
        .map(|(id, _)| id.as_str().to_owned())
        .collect();
    if !has_primary_in_auth {
        candidate_spaces.push(primary_space.as_str().to_owned());
    }
    let attachment_rows: Vec<ProviderAttachmentsRow> = if candidate_spaces.is_empty() {
        Vec::new()
    } else {
        let max_rows = i64::try_from(candidate_spaces.len())
            .unwrap_or(i64::MAX)
            .saturating_mul(2)
            .saturating_add(2)
            .clamp(1, 65_536);
        let primary_project_str = effective_primary_project.map(FolderId::as_str);
        match tx {
            Transaction::Sqlite(conn) => {
                let encoded = serde_json::to_string(&candidate_spaces)
                    .map_err(|_| invalid(ValidationReason::InvalidState))?;
                sqlx::query_as::<_, ProviderAttachmentsRow>(NARROW_AUTH_ATTACHMENTS_SQLITE)
                    .bind(&resource.id)
                    .bind(&encoded)
                    .bind(resource.consent_epoch)
                    .bind(credential_epoch)
                    .bind(now)
                    .bind(auth.principal().as_str())
                    .bind(primary_space.as_str())
                    .bind(primary_project_str)
                    .bind(max_rows)
                    .fetch_all(&mut **conn)
                    .await
                    .map_err(crate::error::database_not_committed)?
            }
            Transaction::Postgres(conn) => {
                sqlx::query_as::<_, ProviderAttachmentsRow>(NARROW_AUTH_ATTACHMENTS_PG)
                    .bind(&resource.id)
                    .bind(&candidate_spaces)
                    .bind(resource.consent_epoch)
                    .bind(credential_epoch)
                    .bind(now)
                    .bind(auth.principal().as_str())
                    .bind(primary_space.as_str())
                    .bind(primary_project_str)
                    .bind(max_rows)
                    .fetch_all(&mut **conn)
                    .await
                    .map_err(crate::error::database_not_committed)?
            }
        }
    };
    let mut personal_by_space: BTreeMap<SpaceId, (BTreeSet<DocClass>, Option<i64>)> =
        BTreeMap::new();
    let mut space_by_space: BTreeMap<SpaceId, (BTreeSet<DocClass>, Option<i64>)> = BTreeMap::new();
    let mut primary_project_classes: Option<(BTreeSet<DocClass>, Option<i64>)> = None;
    for row in attachment_rows {
        let space_id = SpaceId::parse(&row.target_space)?;
        let mut classes = parse_closed::<ProviderDisclosure>(&row.disclosure)?.classes;
        classes.remove(&DocClass::EncryptedNote);
        if classes.is_empty() {
            continue;
        }
        match row.target_kind.as_str() {
            "personal" => {
                personal_by_space.insert(space_id, (classes, row.expires_at));
            }
            "space" => {
                space_by_space.insert(space_id, (classes, row.expires_at));
            }
            "project"
                if space_id == *primary_space
                    && row.target_project.as_deref()
                        == effective_primary_project.map(FolderId::as_str) =>
            {
                primary_project_classes = Some((classes, row.expires_at));
            }
            _ => {}
        }
    }
    let primary_attached = personal_by_space.contains_key(primary_space)
        || space_by_space.contains_key(primary_space)
        || primary_project_classes.is_some();
    let shared_audience = auth.chat_audience() == Some(ChatAudience::Shared);
    let mut spaces_to_evaluate: Vec<(&SpaceId, &notarium_core::auth::SpaceGrant)> = auth
        .spaces()
        .iter()
        .filter(|(id, _)| include_space(id))
        .collect();
    if !has_primary_in_auth {
        spaces_to_evaluate.push((primary_space, primary_grant));
    }
    let mut consented_spaces: BTreeMap<SpaceId, ProviderSpaceGrant> = BTreeMap::new();
    let mut space_policies: BTreeMap<SpaceId, RevalidatedSpacePolicy> = BTreeMap::new();
    for (space_id, grant) in spaces_to_evaluate {
        if auth.is_instance_space(space_id)
            || (*space_id != *primary_space && grant.project_root.is_some() && has_primary_in_auth)
        {
            continue;
        }
        let Some((mut personal_classes, personal_exp)) = personal_by_space.remove(space_id) else {
            continue;
        };
        if shared_audience {
            personal_classes.remove(&DocClass::Profile);
        }
        if personal_classes.is_empty() {
            continue;
        }
        if owner.personal_space_id.as_deref() == Some(space_id.as_str()) {
            consented_spaces.insert(
                space_id.clone(),
                ProviderSpaceGrant {
                    read_classes: personal_classes.clone(),
                    project_root: None,
                },
            );
            space_policies.insert(
                space_id.clone(),
                RevalidatedSpacePolicy {
                    allowed_classes: personal_classes,
                    audience: ProviderAudience::Personal { consented: true },
                    project_only: None,
                    expires_at_ms: personal_exp,
                },
            );
        } else {
            personal_classes.remove(&DocClass::Profile);
            if personal_classes.is_empty() {
                continue;
            }
            let space_entry = space_by_space.remove(space_id);
            let project_entry = if *space_id == *primary_space {
                primary_project_classes.take()
            } else {
                None
            };
            let (shared_classes, shared_exp, project_root) = match (space_entry, project_entry) {
                (Some((shared, exp)), None) => (shared, exp, None),
                (None, Some((shared, exp))) => (shared, exp, effective_primary_project.cloned()),
                // Space-wide and project-scoped attachments are mutually exclusive;
                // secondary Shared Spaces require Space-wide consent.
                (Some(_), Some(_)) | (None, None) => continue,
            };
            let mut inter: BTreeSet<DocClass> = personal_classes
                .intersection(&shared_classes)
                .copied()
                .collect();
            inter.remove(&DocClass::EncryptedNote);
            inter.remove(&DocClass::Profile);
            if !inter.is_empty() {
                let project_only = project_root.as_ref().map(|folder_id| FolderRef {
                    space_id: space_id.clone(),
                    folder_id: folder_id.clone(),
                });
                consented_spaces.insert(
                    space_id.clone(),
                    ProviderSpaceGrant {
                        read_classes: inter.clone(),
                        project_root,
                    },
                );
                space_policies.insert(
                    space_id.clone(),
                    RevalidatedSpacePolicy {
                        allowed_classes: inter,
                        audience: ProviderAudience::Shared {
                            space: space_id.clone(),
                            attached: true,
                            space_consented: true,
                            sender_consented: true,
                        },
                        project_only,
                        expires_at_ms: [personal_exp, shared_exp].into_iter().flatten().min(),
                    },
                );
            }
        }
    }
    let primary_consent = consented_spaces.get(primary_space).ok_or_else(|| {
        if !is_revalidation && (resource.owner_id == owner.user_id || primary_attached) {
            PortError::from(DomainError::validation(
                ValidationReason::ProviderConsentRequired,
            ))
        } else {
            unavailable()
        }
    })?;
    let primary_classes: BTreeSet<DocClass> = primary_consent
        .read_classes
        .intersection(&primary_grant.read_classes)
        .copied()
        .filter(|class| {
            *class != DocClass::EncryptedNote
                && (!shared_audience || *class != DocClass::Profile)
                && existing_primary_classes.is_none_or(|existing| existing.contains(class))
        })
        .collect();
    if primary_classes.is_empty() {
        return Err(if is_revalidation {
            unavailable()
        } else {
            DomainError::validation(ValidationReason::ProviderConsentRequired).into()
        });
    }
    let facts = RevalidatedProviderFacts {
        runtime_epochs: runtime_epochs(&resource, credential.as_ref())?,
        completion: CompletionModelLimits {
            max_input_tokens: loaded.model.max_input_tokens,
            max_output_tokens: loaded.model.max_output_tokens,
            supports_tools: loaded.model.tools,
        },
        revocation_scope: ProviderRevocationScope {
            owner: PrincipalId::parse(&resource.owner_id)?,
            owner_version: owner_auth_version as u64,
            resource_version: resource.revision as u64,
            credential: resource
                .credential_id
                .as_deref()
                .map(CredentialId::parse)
                .transpose()?,
            credential_version: credential.as_ref().map_or(0, |row| row.revision as u64),
        },
        spaces: space_policies,
    };
    if !has_primary_in_auth {
        // Locally narrowed secondary-Space InAppProvider context: monotonically
        // narrow `in_app_provider.primary_classes` and retained secondary Spaces
        // via the core SSOT, failing closed with `Provider(Unavailable)`.
        let narrowed = auth
            .revalidate_secondary_in_app_provider(
                &primary_classes,
                primary_consent.project_root.is_some(),
                &consented_spaces,
            )
            .map_err(map_revalidation_consent_err)?;
        return Ok((narrowed, facts));
    }
    let primary_project = effective_primary_project.map(|folder_id| FolderRef {
        space_id: primary_space.clone(),
        folder_id: folder_id.clone(),
    });
    let scope = InAppProviderScope {
        provider: resource_id.clone(),
        model: model_id.clone(),
        primary_space: primary_space.clone(),
        primary_project,
        primary_classes,
    };
    let narrowed = auth
        .for_in_app_provider(scope, consented_spaces)
        .map_err(|err| {
            if is_revalidation {
                map_revalidation_consent_err(err)
            } else {
                PortError::from(err)
            }
        })?;
    Ok((narrowed, facts))
}

/// Deterministic embedding target resolved for background search indexing.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ResolvedSearchEmbeddingModel {
    pub provider: ProviderResourceId,
    pub model: ModelProfileId,
    pub dimension: u32,
    pub max_input_tokens: u32,
    pub runtime_epochs: ProviderRuntimeEpochs,
    pub project: Option<FolderRef>,
}

#[derive(sqlx::FromRow)]
struct SearchCandidateRow {
    resource_id: String,
    resource_runtime_epoch: i64,
    credential_runtime_epoch: Option<i64>,
    model_id: String,
    wire_model_name: String,
    kind: String,
    dimension: Option<i64>,
    tokenizer_profile: String,
    max_input: i64,
    max_output: i64,
    capabilities: String,
    model_revision: i64,
    disclosure: String,
    target_project: Option<String>,
}

fn finish_search_candidate(
    row: SearchCandidateRow,
    space: &Space,
    project: Option<FolderRef>,
) -> Result<Option<ResolvedSearchEmbeddingModel>, PortError> {
    let model_row = ProviderModelsRow {
        resource_id: row.resource_id.clone(),
        model_id: row.model_id,
        wire_model_name: row.wire_model_name,
        kind: row.kind,
        dimension: row.dimension,
        tokenizer_profile: row.tokenizer_profile,
        max_input: row.max_input,
        max_output: row.max_output,
        capabilities: row.capabilities,
        revision: row.model_revision,
    };
    let loaded = model_info(&model_row)?;
    let ProviderModelKind::Embedding { dimension } = loaded.model.kind else {
        return Ok(None);
    };
    let mut disclosure_classes = parse_closed::<ProviderDisclosure>(&row.disclosure)?.classes;
    disclosure_classes.remove(&notarium_core::classes::DocClass::EncryptedNote);
    if space.kind == SpaceKind::Shared {
        disclosure_classes.remove(&notarium_core::classes::DocClass::Profile);
    }
    if disclosure_classes.is_empty() {
        return Ok(None);
    }
    let epoch = |value| {
        u64::try_from(value)
            .ok()
            .and_then(std::num::NonZeroU64::new)
            .ok_or_else(unavailable)
    };
    let runtime_epochs = ProviderRuntimeEpochs {
        resource: epoch(row.resource_runtime_epoch)?,
        credential: row.credential_runtime_epoch.map(epoch).transpose()?,
    };
    Ok(Some(ResolvedSearchEmbeddingModel {
        provider: ProviderResourceId::parse(&row.resource_id)?,
        model: loaded.model.id,
        dimension,
        max_input_tokens: loaded.model.max_input_tokens,
        runtime_epochs,
        project,
    }))
}

#[allow(clippy::too_many_arguments)]
async fn resolve_search_candidate(
    tx: &mut Transaction,
    space: &Space,
    personal_owner: Option<&str>,
    resource_id: &str,
    model_id: &str,
    project: Option<FolderRef>,
    now: i64,
) -> Result<Option<ResolvedSearchEmbeddingModel>, PortError> {
    let candidates = if space.kind == SpaceKind::Personal {
        let Some(owner) = personal_owner else {
            return Ok(None);
        };
        rows!(
            tx,
            SearchCandidateRow,
            fetch_all,
            "SELECT r.id AS resource_id, r.runtime_epoch AS resource_runtime_epoch, c.runtime_epoch AS credential_runtime_epoch, m.model_id, m.wire_model_name, m.kind, m.dimension, m.tokenizer_profile, m.max_input, m.max_output, m.capabilities, m.revision AS model_revision, a.disclosure, CAST(NULL AS TEXT) AS target_project FROM provider_resources r JOIN users u ON u.user_id=r.owner_id LEFT JOIN credentials c ON c.id=r.credential_id JOIN provider_models m ON m.resource_id=r.id AND m.model_id=$2 JOIN provider_attachments a ON a.resource_id=r.id WHERE r.id=$1 AND r.disabled_at IS NULL AND u.disabled_at IS NULL AND ((r.credential_id IS NULL AND a.credential_epoch IS NULL) OR (c.kind='provider-header-v1' AND c.owner_id=r.owner_id AND c.disabled_at IS NULL AND a.credential_epoch=c.consent_epoch)) AND a.target_kind='personal' AND a.target_owner=$3 AND a.target_space=$4 AND a.state='approved' AND a.resource_epoch=r.consent_epoch AND (a.expires_at IS NULL OR a.expires_at>$5) LIMIT 2",
            "SELECT r.id AS resource_id, r.runtime_epoch AS resource_runtime_epoch, c.runtime_epoch AS credential_runtime_epoch, m.model_id, m.wire_model_name, m.kind, m.dimension, m.tokenizer_profile, m.max_input, m.max_output, m.capabilities, m.revision AS model_revision, a.disclosure, CAST(NULL AS TEXT) AS target_project FROM v1_control.provider_resources r JOIN v1_control.users u ON u.user_id=r.owner_id LEFT JOIN v1_control.credentials c ON c.id=r.credential_id JOIN v1_control.provider_models m ON m.resource_id=r.id AND m.model_id=$2 JOIN v1_control.provider_attachments a ON a.resource_id=r.id WHERE r.id=$1 AND r.disabled_at IS NULL AND u.disabled_at IS NULL AND ((r.credential_id IS NULL AND a.credential_epoch IS NULL) OR (c.kind='provider-header-v1' AND c.owner_id=r.owner_id AND c.disabled_at IS NULL AND a.credential_epoch=c.consent_epoch)) AND a.target_kind='personal' AND a.target_owner=$3 AND a.target_space=$4 AND a.state='approved' AND a.resource_epoch=r.consent_epoch AND (a.expires_at IS NULL OR a.expires_at>$5) LIMIT 2";
            resource_id,
            model_id,
            owner,
            space.id.as_str(),
            now
        )?
    } else {
        let project_id = project
            .as_ref()
            .filter(|p| p.space_id == space.id)
            .map(|p| p.folder_id.as_str());
        rows!(
            tx,
            SearchCandidateRow,
            fetch_all,
            "SELECT r.id AS resource_id, r.runtime_epoch AS resource_runtime_epoch, c.runtime_epoch AS credential_runtime_epoch, m.model_id, m.wire_model_name, m.kind, m.dimension, m.tokenizer_profile, m.max_input, m.max_output, m.capabilities, m.revision AS model_revision, a.disclosure, a.target_project FROM provider_resources r JOIN users u ON u.user_id=r.owner_id LEFT JOIN credentials c ON c.id=r.credential_id JOIN provider_models m ON m.resource_id=r.id AND m.model_id=$2 JOIN provider_attachments a ON a.resource_id=r.id WHERE r.id=$1 AND r.disabled_at IS NULL AND u.disabled_at IS NULL AND ((r.credential_id IS NULL AND a.credential_epoch IS NULL) OR (c.kind='provider-header-v1' AND c.owner_id=r.owner_id AND c.disabled_at IS NULL AND a.credential_epoch=c.consent_epoch)) AND a.target_space=$3 AND a.state='approved' AND a.resource_epoch=r.consent_epoch AND (a.expires_at IS NULL OR a.expires_at>$4) AND (a.target_kind='space' OR ($5 IS NOT NULL AND a.target_kind='project' AND a.target_project=$5)) LIMIT 2",
            "SELECT r.id AS resource_id, r.runtime_epoch AS resource_runtime_epoch, c.runtime_epoch AS credential_runtime_epoch, m.model_id, m.wire_model_name, m.kind, m.dimension, m.tokenizer_profile, m.max_input, m.max_output, m.capabilities, m.revision AS model_revision, a.disclosure, a.target_project FROM v1_control.provider_resources r JOIN v1_control.users u ON u.user_id=r.owner_id LEFT JOIN v1_control.credentials c ON c.id=r.credential_id JOIN v1_control.provider_models m ON m.resource_id=r.id AND m.model_id=$2 JOIN v1_control.provider_attachments a ON a.resource_id=r.id WHERE r.id=$1 AND r.disabled_at IS NULL AND u.disabled_at IS NULL AND ((r.credential_id IS NULL AND a.credential_epoch IS NULL) OR (c.kind='provider-header-v1' AND c.owner_id=r.owner_id AND c.disabled_at IS NULL AND a.credential_epoch=c.consent_epoch)) AND a.target_space=$3 AND a.state='approved' AND a.resource_epoch=r.consent_epoch AND (a.expires_at IS NULL OR a.expires_at>$4) AND (a.target_kind='space' OR ($5::TEXT IS NOT NULL AND a.target_kind='project' AND a.target_project=$5)) LIMIT 2";
            resource_id,
            model_id,
            space.id.as_str(),
            now,
            project_id
        )?
    };
    // Space-wide and project-scoped attachments are mutually exclusive; fail closed on 0 or >1.
    if candidates.len() != 1 {
        return Ok(None);
    }
    let row = candidates
        .into_iter()
        .next()
        .expect("checked single candidate");
    finish_search_candidate(row, space, project)
}
/// Snapshot under exclusive Space admission. Only a selected recipient can
/// have live implicit calls. Model fallback at that recipient remains valid.
pub(in crate::service) struct SearchDefaultWitness {
    space: Space,
    personal_owner: Option<String>,
    provider: ProviderResourceId,
    project: Option<FolderRef>,
}

impl SearchDefaultWitness {
    pub(super) async fn capture(
        tx: &mut Transaction,
        space: &Space,
        now: i64,
    ) -> Result<Option<Self>, PortError> {
        let personal_owner = if space.kind == SpaceKind::Personal {
            rows!(tx, (String,), fetch_optional,
                "SELECT user_id FROM users WHERE personal_space_id=$1",
                "SELECT user_id FROM v1_control.users WHERE personal_space_id=$1";
                space.id.as_str())?
            .map(|row| row.0)
        } else {
            None
        };
        Self::capture_for_owner(tx, space, personal_owner, now).await
    }

    async fn capture_for_owner(
        tx: &mut Transaction,
        space: &Space,
        personal_owner: Option<String>,
        now: i64,
    ) -> Result<Option<Self>, PortError> {
        Ok(search_default(tx, space, personal_owner.as_deref(), now)
            .await?
            .map(|selected| Self {
                space: space.clone(),
                personal_owner,
                provider: selected.provider,
                project: selected.project,
            }))
    }

    pub(in crate::service) async fn changed(
        self,
        tx: &mut Transaction,
        now: i64,
    ) -> Result<Option<(RevocationSelector, i64)>, PortError> {
        let current = search_default(tx, &self.space, self.personal_owner.as_deref(), now).await?;
        let changed = current.is_none_or(|current| {
            current.provider != self.provider || current.project != self.project
        });
        if !changed {
            return Ok(None);
        }
        let revision = super::super::spaces::invalidate_active_space(tx, &self.space.id).await?;
        Ok(revision.map(|revision| {
            (
                RevocationSelector::SearchEmbeddingDefault(self.space.id),
                revision,
            )
        }))
    }

    /// A disabled owner cannot introduce their resource into a new Space.
    /// Other principals can only attach it where that owner already offered it.
    /// Lock those Spaces in the same order as dispatch, before enabling the owner.
    pub(in crate::service) async fn before_owner_enable(
        tx: &mut Transaction,
        owner: &str,
        clock: &dyn super::super::ControlClock,
    ) -> Result<Vec<Self>, PortError> {
        let mut witnesses = Vec::new();
        let mut after = String::new();
        loop {
            let spaces = rows!(tx, (String, Option<String>), fetch_all,
                "SELECT s.space_id, u.user_id FROM space_admission s LEFT JOIN users u ON u.personal_space_id=s.space_id WHERE s.space_id>$1 AND s.state='active' AND EXISTS (SELECT 1 FROM provider_attachments a JOIN provider_resources r ON r.id=a.resource_id WHERE a.target_space=s.space_id AND r.owner_id=$2) ORDER BY s.space_id LIMIT 64",
                "SELECT s.space_id, u.user_id FROM v1_control.space_admission s LEFT JOIN v1_control.users u ON u.personal_space_id=s.space_id WHERE s.space_id>$1 AND s.state='active' AND EXISTS (SELECT 1 FROM v1_control.provider_attachments a JOIN v1_control.provider_resources r ON r.id=a.resource_id WHERE a.target_space=s.space_id AND r.owner_id=$2) ORDER BY s.space_id LIMIT 64 FOR UPDATE OF s";
                &after, owner)?;
            let count = spaces.len();
            let now = clock.now_ms()?;
            for (id, personal_owner) in spaces {
                let space = Space {
                    id: SpaceId::parse(&id)?,
                    kind: if personal_owner.is_some() {
                        SpaceKind::Personal
                    } else {
                        SpaceKind::Shared
                    },
                    lifecycle: SpaceLifecycle::Active,
                };
                if let Some(witness) =
                    Self::capture_for_owner(tx, &space, personal_owner, now).await?
                    && witness.project.is_some()
                {
                    witnesses.push(witness);
                }
                after = id;
            }
            if count < 64 {
                return Ok(witnesses);
            }
        }
    }
}

pub(super) const MAX_PROVIDER_PROJECT_ATTACHMENTS_PER_SPACE: i64 = 256;
pub(crate) const SEARCH_DEFAULT_PROJECT_SQLITE_SQL: &str = "SELECT p.* FROM provider_preferences p JOIN provider_resources r ON r.id=p.resource_id JOIN users u ON u.user_id=r.owner_id LEFT JOIN credentials c ON c.id=r.credential_id JOIN provider_models m ON m.resource_id=r.id AND m.model_id=p.model_id WHERE p.scope_kind='project' AND p.scope_id>=$1 AND p.scope_id<$2 AND p.model_kind='embedding' AND m.kind='embedding' AND m.dimension IS NOT NULL AND r.disabled_at IS NULL AND u.disabled_at IS NULL AND (r.credential_id IS NULL OR (c.kind='provider-header-v1' AND c.owner_id=r.owner_id AND c.disabled_at IS NULL)) AND EXISTS (SELECT 1 FROM provider_attachments a WHERE a.resource_id=r.id AND a.target_space=$3 AND a.state='approved' AND a.resource_epoch=r.consent_epoch AND ((r.credential_id IS NULL AND a.credential_epoch IS NULL) OR a.credential_epoch=c.consent_epoch) AND (a.expires_at IS NULL OR a.expires_at>$4) AND (($5=0 AND a.target_kind='personal' AND a.target_owner=$6) OR ($5=1 AND (a.target_kind='space' OR (a.target_kind='project' AND a.target_project=substr(p.scope_id, $7)))))) ORDER BY p.scope_id, p.owner_id LIMIT 2";
pub(crate) const SEARCH_DEFAULT_PROJECT_POSTGRES_SQL: &str = "SELECT p.* FROM v1_control.provider_preferences p JOIN v1_control.provider_resources r ON r.id=p.resource_id JOIN v1_control.users u ON u.user_id=r.owner_id LEFT JOIN v1_control.credentials c ON c.id=r.credential_id JOIN v1_control.provider_models m ON m.resource_id=r.id AND m.model_id=p.model_id WHERE p.scope_kind='project' AND p.scope_id>=$1 AND p.scope_id<$2 AND p.model_kind='embedding' AND m.kind='embedding' AND m.dimension IS NOT NULL AND r.disabled_at IS NULL AND u.disabled_at IS NULL AND (r.credential_id IS NULL OR (c.kind='provider-header-v1' AND c.owner_id=r.owner_id AND c.disabled_at IS NULL)) AND EXISTS (SELECT 1 FROM v1_control.provider_attachments a WHERE a.resource_id=r.id AND a.target_space=$3 AND a.state='approved' AND a.resource_epoch=r.consent_epoch AND ((r.credential_id IS NULL AND a.credential_epoch IS NULL) OR a.credential_epoch=c.consent_epoch) AND (a.expires_at IS NULL OR a.expires_at>$4) AND (($5=0 AND a.target_kind='personal' AND a.target_owner=$6) OR ($5=1 AND (a.target_kind='space' OR (a.target_kind='project' AND a.target_project=substr(p.scope_id, $7)))))) ORDER BY p.scope_id, p.owner_id LIMIT 2";

pub(super) async fn search_default(
    tx: &mut Transaction,
    space: &Space,
    personal_owner: Option<&str>,
    now: i64,
) -> Result<Option<ResolvedSearchEmbeddingModel>, PortError> {
    if space.kind == SpaceKind::Instance {
        return Ok(None);
    }
    // Step 1: Space-level preference, or Personal Space owner preference fallback.
    let space_prefs = rows!(
        tx,
        ProviderPreferencesRow,
        fetch_all,
        "SELECT * FROM provider_preferences WHERE scope_kind='space' AND scope_id=$1 AND model_kind='embedding' ORDER BY owner_id LIMIT 2",
        "SELECT * FROM v1_control.provider_preferences WHERE scope_kind='space' AND scope_id=$1 AND model_kind='embedding' ORDER BY owner_id LIMIT 2";
        space.id.as_str()
    )?;
    if space_prefs.len() > 1 {
        return Ok(None);
    }
    if let Some(pref) = space_prefs.into_iter().next() {
        return resolve_search_candidate(
            tx,
            space,
            personal_owner,
            &pref.resource_id,
            &pref.model_id,
            None,
            now,
        )
        .await;
    }
    if let Some(owner) = personal_owner
        && let Some(pref) = rows!(
            tx,
            ProviderPreferencesRow,
            fetch_optional,
            "SELECT * FROM provider_preferences WHERE owner_id=$1 AND scope_kind='personal' AND scope_id=$1 AND model_kind='embedding'",
            "SELECT * FROM v1_control.provider_preferences WHERE owner_id=$1 AND scope_kind='personal' AND scope_id=$1 AND model_kind='embedding'";
            owner
        )?
    {
        return resolve_search_candidate(
            tx,
            space,
            Some(owner),
            &pref.resource_id,
            &pref.model_id,
            None,
            now,
        )
        .await;
    }

    // Step 2: Unique active project preference within this Space.
    // Bytewise prefix range `[space_id:, space_id;)` (`b';' == b':' + 1`) is
    // sargable on `preference_scope(scope_kind, scope_id, ...)` in both SQLite
    // binary collation and PostgreSQL `COLLATE "C"`.
    let lower = format!("{}:", space.id);
    let upper = format!("{};", space.id);
    let suffix_start =
        i32::try_from(lower.len()).map_err(|_| invalid(ValidationReason::InvalidState))? + 1;
    let is_shared = if space.kind == SpaceKind::Shared {
        1_i64
    } else {
        0_i64
    };
    let project_prefs = rows!(
        tx,
        ProviderPreferencesRow,
        fetch_all,
        SEARCH_DEFAULT_PROJECT_SQLITE_SQL,
        SEARCH_DEFAULT_PROJECT_POSTGRES_SQL;
        &lower,
        &upper,
        space.id.as_str(),
        now,
        is_shared,
        personal_owner,
        suffix_start
    )?;
    if project_prefs.len() != 1 {
        return Ok(None);
    }
    let pref = project_prefs
        .into_iter()
        .next()
        .expect("checked single project preference");
    let Some(folder_raw) = pref.scope_id.strip_prefix(&lower) else {
        return Ok(None);
    };
    let project = FolderRef {
        space_id: space.id.clone(),
        folder_id: FolderId::parse(folder_raw)?,
    };
    resolve_search_candidate(
        tx,
        space,
        personal_owner,
        &pref.resource_id,
        &pref.model_id,
        Some(project),
        now,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn policy(
    tx: &mut Transaction,
    auth: &EngineAuthContext,
    resource: &ProviderResourcesRow,
    credential_epoch: Option<i64>,
    space: &Space,
    project: Option<&FolderRef>,
    now: i64,
    lock: bool,
) -> Result<PolicyAdmission, PortError> {
    // Current-auth revalidation already holds shared Space admission. Policy
    // checks must not upgrade it after taking resource/credential locks.
    check_member(tx, auth, &space.id).await?;
    if let Some(root) = auth
        .spaces()
        .get(&space.id)
        .and_then(|grant| grant.project_root.as_ref())
        && project.map(|p| &p.folder_id) != Some(root)
    {
        return Err(DomainError::AccessDenied.into());
    }
    if space.lifecycle != SpaceLifecycle::Active || space.kind == SpaceKind::Instance {
        return Err(unavailable());
    }
    let personal = if lock {
        rows!(tx,ProviderAttachmentsRow,fetch_optional,
            "SELECT * FROM provider_attachments WHERE resource_id=$1 AND target_kind='personal' AND target_owner=$2 AND target_space=$3",
            "SELECT * FROM v1_control.provider_attachments WHERE resource_id=$1 AND target_kind='personal' AND target_owner=$2 AND target_space=$3 FOR SHARE";&resource.id,auth.principal().as_str(),space.id.as_str())?
    } else {
        rows!(tx,ProviderAttachmentsRow,fetch_optional,
            "SELECT * FROM provider_attachments WHERE resource_id=$1 AND target_kind='personal' AND target_owner=$2 AND target_space=$3",
            "SELECT * FROM v1_control.provider_attachments WHERE resource_id=$1 AND target_kind='personal' AND target_owner=$2 AND target_space=$3";&resource.id,auth.principal().as_str(),space.id.as_str())?
    }
    .filter(|row| active(row, resource, credential_epoch, now))
    .ok_or_else(unavailable)?;
    let mut personal_classes = parse_closed::<ProviderDisclosure>(&personal.disclosure)?.classes;
    personal_classes.remove(&notarium_core::classes::DocClass::EncryptedNote);
    if space.kind == SpaceKind::Shared {
        personal_classes.remove(&notarium_core::classes::DocClass::Profile);
    }
    let mut project_only = None;
    let mut expires_at_ms = personal.expires_at;
    let (allowed_classes, audience) = if space.kind == SpaceKind::Personal {
        (
            personal_classes,
            ProviderAudience::Personal { consented: true },
        )
    } else {
        let (row, row_project_only) = shared_attachment(
            tx,
            resource,
            credential_epoch,
            &space.id,
            project,
            now,
            lock,
        )
        .await?;
        let allowed: ProviderDisclosure = parse_closed(&row.disclosure)?;
        let classes: BTreeSet<DocClass> = personal_classes
            .intersection(&allowed.classes)
            .copied()
            .collect();
        if classes.is_empty() {
            return Err(unavailable());
        }
        project_only = row_project_only;
        expires_at_ms = [expires_at_ms, row.expires_at].into_iter().flatten().min();
        (
            classes,
            ProviderAudience::Shared {
                space: space.id.clone(),
                attached: true,
                space_consented: true,
                sender_consented: true,
            },
        )
    };
    if allowed_classes.is_empty() {
        return Err(unavailable());
    }
    Ok(PolicyAdmission {
        policy: ProviderPolicy {
            provider: ProviderResourceId::parse(&resource.id)?,
            audience,
            allowed_classes,
        },
        project_only,
        expires_at_ms,
    })
}
async fn shared_attachment(
    tx: &mut Transaction,
    resource: &ProviderResourcesRow,
    credential_epoch: Option<i64>,
    space: &SpaceId,
    project: Option<&FolderRef>,
    now: i64,
    lock: bool,
) -> Result<(ProviderAttachmentsRow, Option<FolderRef>), PortError> {
    let global = if lock {
        rows!(tx,ProviderAttachmentsRow,fetch_optional,"SELECT * FROM provider_attachments WHERE resource_id=$1 AND target_kind='space' AND target_space=$2","SELECT * FROM v1_control.provider_attachments WHERE resource_id=$1 AND target_kind='space' AND target_space=$2 FOR SHARE";&resource.id,space.as_str())?
    } else {
        rows!(tx,ProviderAttachmentsRow,fetch_optional,"SELECT * FROM provider_attachments WHERE resource_id=$1 AND target_kind='space' AND target_space=$2","SELECT * FROM v1_control.provider_attachments WHERE resource_id=$1 AND target_kind='space' AND target_space=$2";&resource.id,space.as_str())?
    }
    .filter(|row| active(row, resource, credential_epoch, now));
    let scoped = if let Some(project) = project.filter(|project| project.space_id == *space) {
        if lock {
            rows!(tx,ProviderAttachmentsRow,fetch_optional,"SELECT * FROM provider_attachments WHERE resource_id=$1 AND target_kind='project' AND target_space=$2 AND target_project=$3","SELECT * FROM v1_control.provider_attachments WHERE resource_id=$1 AND target_kind='project' AND target_space=$2 AND target_project=$3 FOR SHARE";&resource.id,space.as_str(),project.folder_id.as_str())?
        } else {
            rows!(tx,ProviderAttachmentsRow,fetch_optional,"SELECT * FROM provider_attachments WHERE resource_id=$1 AND target_kind='project' AND target_space=$2 AND target_project=$3","SELECT * FROM v1_control.provider_attachments WHERE resource_id=$1 AND target_kind='project' AND target_space=$2 AND target_project=$3";&resource.id,space.as_str(),project.folder_id.as_str())?
        }
        .filter(|row| active(row, resource, credential_epoch, now))
        .map(|row| (row, Some(project.clone())))
    } else {
        None
    };
    match (global, scoped) {
        (Some(row), None) => Ok((row, None)),
        (None, Some((row, proj))) => Ok((row, proj)),
        // Space-wide and project-scoped attachments are mutually exclusive; fail closed.
        (Some(_), Some(_)) | (None, None) => Err(unavailable()),
    }
}
pub(crate) const NARROW_AUTH_ATTACHMENTS_SQLITE: &str = "SELECT pa.* FROM json_each($2) s \
 CROSS JOIN provider_attachments pa INDEXED BY attachment_personal \
 WHERE pa.target_kind='personal' \
   AND pa.resource_id=$1 AND pa.target_owner=$6 AND pa.target_space=s.value \
   AND pa.state='approved' AND pa.resource_epoch=$3 \
   AND (($4 IS NULL AND pa.credential_epoch IS NULL) OR pa.credential_epoch=$4) \
   AND (pa.expires_at IS NULL OR pa.expires_at>$5) \
 UNION ALL \
 SELECT pa.* FROM json_each($2) s \
 CROSS JOIN provider_attachments pa INDEXED BY attachment_space \
 WHERE pa.target_kind='space' \
   AND pa.resource_id=$1 AND pa.target_space=s.value \
   AND pa.state='approved' AND pa.resource_epoch=$3 \
   AND (($4 IS NULL AND pa.credential_epoch IS NULL) OR pa.credential_epoch=$4) \
   AND (pa.expires_at IS NULL OR pa.expires_at>$5) \
 UNION ALL \
 SELECT pa.* FROM provider_attachments pa INDEXED BY attachment_project \
 WHERE $8 IS NOT NULL \
   AND pa.target_kind='project' \
   AND pa.resource_id=$1 AND pa.target_space=$7 AND pa.target_project=$8 \
   AND pa.state='approved' AND pa.resource_epoch=$3 \
   AND (($4 IS NULL AND pa.credential_epoch IS NULL) OR pa.credential_epoch=$4) \
   AND (pa.expires_at IS NULL OR pa.expires_at>$5) \
 LIMIT $9";

pub(crate) const NARROW_AUTH_ATTACHMENTS_PG: &str = "SELECT pa.* FROM v1_control.provider_attachments pa \
 WHERE pa.target_kind='personal' \
   AND pa.resource_id=$1 AND pa.target_owner=$6 AND pa.target_space = ANY($2::TEXT[]) \
   AND pa.state='approved' AND pa.resource_epoch=$3 \
   AND (($4::BIGINT IS NULL AND pa.credential_epoch IS NULL) OR pa.credential_epoch=$4) \
   AND (pa.expires_at IS NULL OR pa.expires_at>$5) \
 UNION ALL \
 SELECT pa.* FROM v1_control.provider_attachments pa \
 WHERE pa.target_kind='space' \
   AND pa.resource_id=$1 AND pa.target_space = ANY($2::TEXT[]) \
   AND pa.state='approved' AND pa.resource_epoch=$3 \
   AND (($4::BIGINT IS NULL AND pa.credential_epoch IS NULL) OR pa.credential_epoch=$4) \
   AND (pa.expires_at IS NULL OR pa.expires_at>$5) \
 UNION ALL \
 SELECT pa.* FROM v1_control.provider_attachments pa \
 WHERE $8::TEXT IS NOT NULL \
   AND pa.target_kind='project' \
   AND pa.resource_id=$1 AND pa.target_space=$7 AND pa.target_project=$8 \
   AND pa.state='approved' AND pa.resource_epoch=$3 \
   AND (($4::BIGINT IS NULL AND pa.credential_epoch IS NULL) OR pa.credential_epoch=$4) \
   AND (pa.expires_at IS NULL OR pa.expires_at>$5) \
 LIMIT $9";

impl ProviderService {
    /// Scope-wide change witness for background search repair. Membership and Space
    /// changes advance admission_epoch. Disabling or enabling a member advances
    /// their auth_version even if no canonical document or provider row changes.
    pub async fn search_indexing_revision(
        &self,
        authority: &ServiceAuthority,
        space: &SpaceId,
        call: CallBudget,
    ) -> Result<ContentDigest, PortError> {
        authority.require(ServicePurpose::Search)?;
        let budget = OperationBudget::new(call);
        let mut tx = self.control.store.read(budget.clone()).await?;
        let row = budget.run(async {
            // One snapshot in both dialects. Sum 16-bit limbs so large restored
            // versions never overflow SQLite SUM; PostgreSQL SUM(integer) is bigint.
            rows!(tx.inner_mut(), (i64, i64, i64, i64, i64), fetch_optional,
                "SELECT s.admission_epoch,
                    COALESCE(SUM(CAST(u.auth_version & 65535 AS INTEGER)),0),
                    COALESCE(SUM(CAST((u.auth_version >> 16) & 65535 AS INTEGER)),0),
                    COALESCE(SUM(CAST((u.auth_version >> 32) & 65535 AS INTEGER)),0),
                    COALESCE(SUM(CAST(u.auth_version >> 48 AS INTEGER)),0)
                 FROM space_admission s LEFT JOIN space_members m ON m.space_id=s.space_id AND m.admission='active'
                 LEFT JOIN users u ON u.user_id=m.user_id
                 WHERE s.space_id=$1 AND s.state='active' GROUP BY s.admission_epoch",
                "SELECT s.admission_epoch,
                    COALESCE(SUM(CAST(u.auth_version & 65535 AS INTEGER)),0),
                    COALESCE(SUM(CAST((u.auth_version >> 16) & 65535 AS INTEGER)),0),
                    COALESCE(SUM(CAST((u.auth_version >> 32) & 65535 AS INTEGER)),0),
                    COALESCE(SUM(CAST(u.auth_version >> 48 AS INTEGER)),0)
                 FROM v1_control.space_admission s LEFT JOIN v1_control.space_members m ON m.space_id=s.space_id AND m.admission='active'
                 LEFT JOIN v1_control.users u ON u.user_id=m.user_id
                 WHERE s.space_id=$1 AND s.state='active' GROUP BY s.admission_epoch";
                space.as_str())?.ok_or_else(|| PortError::from(DomainError::ResourceNotFound))
        }, CommitEffect::NotCommitted).await?;
        budget.run(tx.finish(), CommitEffect::NotCommitted).await?;
        let mut hash =
            blake3::Hasher::new_derive_key("notarium/search/remote-indexing-admission/v1");
        for part in [row.0, row.1, row.2, row.3, row.4] {
            hash.update(&part.to_le_bytes());
        }
        Ok(ContentDigest::from_bytes(*hash.finalize().as_bytes()))
    }

    /// Admit the revision author in a Shared Space or the owner of a Personal
    /// Space. An ineligible author or unavailable disclosure returns no grant
    /// for this note. Storage and budget failures propagate to the caller.
    pub async fn admit_search_indexing(
        &self,
        authority: &ServiceAuthority,
        scope: HistoryScope,
        revision_actor: &PrincipalId,
        provider: &ProviderResourceId,
        project: Option<&FolderRef>,
        call: CallBudget,
    ) -> Result<Option<(SpaceContext, ProviderPolicy)>, PortError> {
        authority.require(ServicePurpose::Search)?;
        match self
            .search_indexing_policy(authority, scope, revision_actor, provider, project, call)
            .await
        {
            Ok(grant) => Ok(Some(grant)),
            Err(PortError::Domain(
                DomainError::AccessDenied
                | DomainError::AuthenticationFailed
                | DomainError::ResourceNotFound
                | DomainError::Provider {
                    error: ProviderErrorCode::Unavailable,
                },
            )) => Ok(None),
            Err(error) => Err(error),
        }
    }

    async fn search_indexing_policy(
        &self,
        authority: &ServiceAuthority,
        scope: HistoryScope,
        revision_actor: &PrincipalId,
        provider: &ProviderResourceId,
        project: Option<&FolderRef>,
        call: CallBudget,
    ) -> Result<(SpaceContext, ProviderPolicy), PortError> {
        let budget = OperationBudget::new(call.clone());
        let space = budget
            .run(
                self.control
                    .catalog
                    .space(budget.context(call.request.clone()), scope.space_id.clone()),
                CommitEffect::NotCommitted,
            )
            .await?;
        scope.check(&space.history)?;
        let mut ctx = self
            .control
            .admit_search_indexing(
                authority,
                &space,
                revision_actor,
                provider,
                budget.context(call.request.clone()),
            )
            .await?;
        let space = self.selection_catalog(&ctx, project).await?;
        let (mut tx, auth) = self
            .control
            .open_revalidated_read_for_search_indexing(&budget, &call.request, ctx.auth())
            .await?;
        let admitted = budget
            .run(
                async {
                    let resource = resource_read(tx.inner_mut(), provider.as_str()).await?;
                    let epoch = credential_for_selection(tx.inner_mut(), &resource)
                        .await?
                        .map(|credential| credential.consent_epoch);
                    policy(
                        tx.inner_mut(),
                        &auth,
                        &resource,
                        epoch,
                        &space.space,
                        project,
                        self.control.clock.now_ms()?,
                        false,
                    )
                    .await
                },
                CommitEffect::NotCommitted,
            )
            .await;
        budget
            .run(tx.rollback(), CommitEffect::NotCommitted)
            .await?;
        ctx.budget = budget.context(call.request);
        Ok((ctx, admitted?.policy))
    }

    /// Deterministically resolve the remote embedding model for a Space:
    /// 1. Space preference (or personal owner fallback for Personal Spaces) -> `project: None`.
    /// 2. Otherwise, a unique (`LIMIT 2`) active project preference in this Space -> `project: Some(folder_ref)`.
    ///    Zero or two-or-more candidates return `Ok(None)`.
    ///
    /// When `explicit` is `Some(model)`, apply the same 2-step lookup across active
    /// Space/personal attachments first, then unique project attachments.
    pub async fn resolve_search_embedding_model(
        &self,
        authority: &ServiceAuthority,
        scope: HistoryScope,
        explicit: Option<ModelProfileId>,
        call: CallBudget,
    ) -> Result<Option<ResolvedSearchEmbeddingModel>, PortError> {
        authority.require(ServicePurpose::Search)?;
        let budget = OperationBudget::new(call.clone());
        let space = budget
            .run(
                self.control
                    .catalog
                    .space(budget.context(call.request.clone()), scope.space_id.clone()),
                CommitEffect::NotCommitted,
            )
            .await?;
        scope.check(&space.history)?;
        if space.space.id != scope.space_id
            || space.space.lifecycle != SpaceLifecycle::Active
            || space.space.kind == SpaceKind::Instance
        {
            return Ok(None);
        }
        let mut tx = self.control.store.read(budget.clone()).await?;
        let resolved = budget
            .run(
                async {
                    let now = self.control.clock.now_ms()?;
                    let personal_owner: Option<String> = if space.space.kind == SpaceKind::Personal
                    {
                        let Some((state, owner)) = rows!(
                            tx.inner_mut(),
                            (String, Option<String>),
                            fetch_optional,
                            "SELECT sa.state, (SELECT u.user_id FROM users u JOIN space_members m ON u.user_id=m.user_id WHERE u.personal_space_id=sa.space_id AND m.space_id=sa.space_id AND m.role='owner' AND m.admission='active' AND u.disabled_at IS NULL LIMIT 1) FROM space_admission sa WHERE sa.space_id=$1",
                            "SELECT sa.state, (SELECT u.user_id FROM v1_control.users u JOIN v1_control.space_members m ON u.user_id=m.user_id WHERE u.personal_space_id=sa.space_id AND m.space_id=sa.space_id AND m.role='owner' AND m.admission='active' AND u.disabled_at IS NULL LIMIT 1) FROM v1_control.space_admission sa WHERE sa.space_id=$1";
                            space.space.id.as_str()
                        )? else {
                            return Ok(None);
                        };
                        if state != "active" || owner.is_none() {
                            return Ok(None);
                        }
                        owner
                    } else {
                        let state = rows!(
                            tx.inner_mut(),
                            (String,),
                            fetch_optional,
                            "SELECT state FROM space_admission WHERE space_id=$1",
                            "SELECT state FROM v1_control.space_admission WHERE space_id=$1";
                            space.space.id.as_str()
                        )?;
                        if state.as_ref().map(|(s,)| s.as_str()) != Some("active") {
                            return Ok(None);
                        }
                        None
                    };
                    if let Some(model_id) = explicit {
                        if space.space.kind == SpaceKind::Personal {
                            let owner = personal_owner.as_deref().expect("checked personal owner");
                            let candidates = rows!(
                                tx.inner_mut(),
                                SearchCandidateRow,
                                fetch_all,
                                "SELECT r.id AS resource_id, r.runtime_epoch AS resource_runtime_epoch, c.runtime_epoch AS credential_runtime_epoch, m.model_id, m.wire_model_name, m.kind, m.dimension, m.tokenizer_profile, m.max_input, m.max_output, m.capabilities, m.revision AS model_revision, a.disclosure, CAST(NULL AS TEXT) AS target_project FROM provider_resources r JOIN users u ON u.user_id=r.owner_id LEFT JOIN credentials c ON c.id=r.credential_id JOIN provider_models m ON m.resource_id=r.id JOIN provider_attachments a ON a.resource_id=r.id WHERE m.model_id=$1 AND m.kind='embedding' AND m.dimension IS NOT NULL AND r.disabled_at IS NULL AND u.disabled_at IS NULL AND ((r.credential_id IS NULL AND a.credential_epoch IS NULL) OR (c.kind='provider-header-v1' AND c.owner_id=r.owner_id AND c.disabled_at IS NULL AND a.credential_epoch=c.consent_epoch)) AND a.target_kind='personal' AND a.target_owner=$2 AND a.target_space=$3 AND a.state='approved' AND a.resource_epoch=r.consent_epoch AND (a.expires_at IS NULL OR a.expires_at>$4) ORDER BY r.id LIMIT 2",
                                "SELECT r.id AS resource_id, r.runtime_epoch AS resource_runtime_epoch, c.runtime_epoch AS credential_runtime_epoch, m.model_id, m.wire_model_name, m.kind, m.dimension, m.tokenizer_profile, m.max_input, m.max_output, m.capabilities, m.revision AS model_revision, a.disclosure, CAST(NULL AS TEXT) AS target_project FROM v1_control.provider_resources r JOIN v1_control.users u ON u.user_id=r.owner_id LEFT JOIN v1_control.credentials c ON c.id=r.credential_id JOIN v1_control.provider_models m ON m.resource_id=r.id JOIN v1_control.provider_attachments a ON a.resource_id=r.id WHERE m.model_id=$1 AND m.kind='embedding' AND m.dimension IS NOT NULL AND r.disabled_at IS NULL AND u.disabled_at IS NULL AND ((r.credential_id IS NULL AND a.credential_epoch IS NULL) OR (c.kind='provider-header-v1' AND c.owner_id=r.owner_id AND c.disabled_at IS NULL AND a.credential_epoch=c.consent_epoch)) AND a.target_kind='personal' AND a.target_owner=$2 AND a.target_space=$3 AND a.state='approved' AND a.resource_epoch=r.consent_epoch AND (a.expires_at IS NULL OR a.expires_at>$4) ORDER BY r.id LIMIT 2";
                                model_id.as_str(),
                                owner,
                                space.space.id.as_str(),
                                now
                            )?;
                            if candidates.len() != 1 {
                                return Ok(None);
                            }
                            let row = candidates
                                .into_iter()
                                .next()
                                .expect("checked single candidate");
                            return finish_search_candidate(row, &space.space, None);
                        }
                        let space_candidates = rows!(
                            tx.inner_mut(),
                            SearchCandidateRow,
                            fetch_all,
                            "SELECT r.id AS resource_id, r.runtime_epoch AS resource_runtime_epoch, c.runtime_epoch AS credential_runtime_epoch, m.model_id, m.wire_model_name, m.kind, m.dimension, m.tokenizer_profile, m.max_input, m.max_output, m.capabilities, m.revision AS model_revision, a.disclosure, CAST(NULL AS TEXT) AS target_project FROM provider_resources r JOIN users u ON u.user_id=r.owner_id LEFT JOIN credentials c ON c.id=r.credential_id JOIN provider_models m ON m.resource_id=r.id JOIN provider_attachments a ON a.resource_id=r.id WHERE m.model_id=$1 AND m.kind='embedding' AND m.dimension IS NOT NULL AND r.disabled_at IS NULL AND u.disabled_at IS NULL AND ((r.credential_id IS NULL AND a.credential_epoch IS NULL) OR (c.kind='provider-header-v1' AND c.owner_id=r.owner_id AND c.disabled_at IS NULL AND a.credential_epoch=c.consent_epoch)) AND a.target_kind='space' AND a.target_space=$2 AND a.state='approved' AND a.resource_epoch=r.consent_epoch AND (a.expires_at IS NULL OR a.expires_at>$3) ORDER BY r.id LIMIT 2",
                            "SELECT r.id AS resource_id, r.runtime_epoch AS resource_runtime_epoch, c.runtime_epoch AS credential_runtime_epoch, m.model_id, m.wire_model_name, m.kind, m.dimension, m.tokenizer_profile, m.max_input, m.max_output, m.capabilities, m.revision AS model_revision, a.disclosure, CAST(NULL AS TEXT) AS target_project FROM v1_control.provider_resources r JOIN v1_control.users u ON u.user_id=r.owner_id LEFT JOIN v1_control.credentials c ON c.id=r.credential_id JOIN v1_control.provider_models m ON m.resource_id=r.id JOIN v1_control.provider_attachments a ON a.resource_id=r.id WHERE m.model_id=$1 AND m.kind='embedding' AND m.dimension IS NOT NULL AND r.disabled_at IS NULL AND u.disabled_at IS NULL AND ((r.credential_id IS NULL AND a.credential_epoch IS NULL) OR (c.kind='provider-header-v1' AND c.owner_id=r.owner_id AND c.disabled_at IS NULL AND a.credential_epoch=c.consent_epoch)) AND a.target_kind='space' AND a.target_space=$2 AND a.state='approved' AND a.resource_epoch=r.consent_epoch AND (a.expires_at IS NULL OR a.expires_at>$3) ORDER BY r.id LIMIT 2";
                            model_id.as_str(),
                            space.space.id.as_str(),
                            now
                        )?;
                        if space_candidates.len() > 1 {
                            return Ok(None);
                        }
                        if let Some(row) = space_candidates.into_iter().next() {
                            return finish_search_candidate(row, &space.space, None);
                        }
                        let project_candidates = rows!(
                            tx.inner_mut(),
                            SearchCandidateRow,
                            fetch_all,
                            "SELECT r.id AS resource_id, r.runtime_epoch AS resource_runtime_epoch, c.runtime_epoch AS credential_runtime_epoch, m.model_id, m.wire_model_name, m.kind, m.dimension, m.tokenizer_profile, m.max_input, m.max_output, m.capabilities, m.revision AS model_revision, a.disclosure, a.target_project FROM provider_resources r JOIN users u ON u.user_id=r.owner_id LEFT JOIN credentials c ON c.id=r.credential_id JOIN provider_models m ON m.resource_id=r.id JOIN provider_attachments a ON a.resource_id=r.id WHERE m.model_id=$1 AND m.kind='embedding' AND m.dimension IS NOT NULL AND r.disabled_at IS NULL AND u.disabled_at IS NULL AND ((r.credential_id IS NULL AND a.credential_epoch IS NULL) OR (c.kind='provider-header-v1' AND c.owner_id=r.owner_id AND c.disabled_at IS NULL AND a.credential_epoch=c.consent_epoch)) AND a.target_kind='project' AND a.target_space=$2 AND a.target_project IS NOT NULL AND a.state='approved' AND a.resource_epoch=r.consent_epoch AND (a.expires_at IS NULL OR a.expires_at>$3) ORDER BY r.id, a.target_project LIMIT 2",
                            "SELECT r.id AS resource_id, r.runtime_epoch AS resource_runtime_epoch, c.runtime_epoch AS credential_runtime_epoch, m.model_id, m.wire_model_name, m.kind, m.dimension, m.tokenizer_profile, m.max_input, m.max_output, m.capabilities, m.revision AS model_revision, a.disclosure, a.target_project FROM v1_control.provider_resources r JOIN v1_control.users u ON u.user_id=r.owner_id LEFT JOIN v1_control.credentials c ON c.id=r.credential_id JOIN v1_control.provider_models m ON m.resource_id=r.id JOIN v1_control.provider_attachments a ON a.resource_id=r.id WHERE m.model_id=$1 AND m.kind='embedding' AND m.dimension IS NOT NULL AND r.disabled_at IS NULL AND u.disabled_at IS NULL AND ((r.credential_id IS NULL AND a.credential_epoch IS NULL) OR (c.kind='provider-header-v1' AND c.owner_id=r.owner_id AND c.disabled_at IS NULL AND a.credential_epoch=c.consent_epoch)) AND a.target_kind='project' AND a.target_space=$2 AND a.target_project IS NOT NULL AND a.state='approved' AND a.resource_epoch=r.consent_epoch AND (a.expires_at IS NULL OR a.expires_at>$3) ORDER BY r.id, a.target_project LIMIT 2";
                            model_id.as_str(),
                            space.space.id.as_str(),
                            now
                        )?;
                        if project_candidates.len() != 1 {
                            return Ok(None);
                        }
                        let row = project_candidates
                            .into_iter()
                            .next()
                            .expect("checked single candidate");
                        let folder_raw = row
                            .target_project
                            .as_deref()
                            .ok_or_else(unavailable)?;
                        let project = FolderRef {
                            space_id: space.space.id.clone(),
                            folder_id: FolderId::parse(folder_raw)?,
                        };
                        return finish_search_candidate(row, &space.space, Some(project));
                    }

                    search_default(tx.inner_mut(), &space.space, personal_owner.as_deref(), now).await
                },
                CommitEffect::NotCommitted,
            )
            .await;
        budget
            .run(tx.rollback(), CommitEffect::NotCommitted)
            .await?;
        resolved
    }

    pub(super) async fn selection_catalog(
        &self,
        ctx: &SpaceContext,
        project: Option<&FolderRef>,
    ) -> Result<CatalogSpace, PortError> {
        let budget = OperationBudget::new(ctx.budget.clone());
        let space = budget
            .run(
                self.control.catalog.space(
                    budget.context(ctx.budget.request.clone()),
                    ctx.scope().space_id.clone(),
                ),
                CommitEffect::NotCommitted,
            )
            .await?;
        ctx.check_current(&space.history)?;
        if space.space.id != ctx.scope().space_id
            || space.space.lifecycle != SpaceLifecycle::Active
            || space.space.kind == SpaceKind::Instance
        {
            return Err(unavailable());
        }
        if let Some(project) = project {
            if project.space_id != space.space.id {
                return Err(invalid(ValidationReason::ScopeMismatch));
            }
            let actual = budget
                .run(
                    self.control.catalog.project(ctx.clone(), project.clone()),
                    CommitEffect::NotCommitted,
                )
                .await?;
            if actual.folder != *project {
                return Err(DomainError::ResourceNotFound.into());
            }
        }
        Ok(space)
    }
    pub async fn select_provider(
        &self,
        ctx: SpaceContext,
        request: SelectProvider,
    ) -> Result<ProviderSelection, PortError> {
        self.control.reject_search_indexing(ctx.auth())?;
        if ctx.auth().is_proposal_read() {
            return Err(DomainError::AccessDenied.into());
        }
        let budget = OperationBudget::new(ctx.budget.clone());
        let target_scope = [ctx.scope().space_id.clone()];
        // Revalidate caller membership and Space grant before probing live
        // canonical Space/project history.
        let (pre_tx, pre_auth, _) = self
            .control
            .open_revalidated_read_with_provider_scope(
                &budget,
                &ctx.budget.request,
                ctx.auth(),
                ProviderRevalidationScope::Spaces(&target_scope),
            )
            .await?;
        budget
            .run(pre_tx.rollback(), CommitEffect::NotCommitted)
            .await?;
        if pre_auth.is_proposal_read() {
            return Err(DomainError::AccessDenied.into());
        }
        let Some(pre_grant) = pre_auth.spaces().get(&ctx.scope().space_id) else {
            return Err(unavailable());
        };
        if let Some(project) = request.project.as_ref()
            && project.space_id != ctx.scope().space_id
        {
            return Err(invalid(ValidationReason::ScopeMismatch));
        }
        if pre_grant
            .project_root
            .as_ref()
            .is_some_and(|root| request.project.as_ref().map(|p| &p.folder_id) != Some(root))
        {
            return Err(DomainError::ResourceNotFound.into());
        }
        if request.kind == PreferenceModelKind::Completion
            && let Some(iap) = pre_auth.in_app_provider()
        {
            if request
                .resource
                .as_ref()
                .is_some_and(|resource| resource != &iap.provider)
                || request
                    .model
                    .as_ref()
                    .is_some_and(|model| model != &iap.model)
            {
                return Err(DomainError::AccessDenied.into());
            }
            if ctx.scope().space_id == iap.primary_space {
                if request.project != iap.primary_project {
                    return Err(DomainError::AccessDenied.into());
                }
            } else if request.project.is_some() || pre_grant.project_root.is_some() {
                return Err(DomainError::AccessDenied.into());
            }
        }
        let pre_ctx = SpaceContext::new(
            pre_auth,
            ctx.scope().clone(),
            budget.context(ctx.budget.request.clone()),
        )?;
        let space = self
            .selection_catalog(&pre_ctx, request.project.as_ref())
            .await?;
        let wanted_kind = model_kind_name(request.kind);
        let (mut tx, auth, reval_facts) = self
            .control
            .open_revalidated_read_with_provider_scope(
                &budget,
                &ctx.budget.request,
                ctx.auth(),
                ProviderRevalidationScope::Spaces(&target_scope),
            )
            .await?;
        let selected=budget.run(async {
            if auth.is_proposal_read() {
                return Err(DomainError::AccessDenied.into());
            }
            let now=self.control.clock.now_ms()?;
            let admit_candidate = async |tx: &mut Transaction, id: ProviderResourceId, model_id: Option<ModelProfileId>| -> Result<ProviderSelection, PortError> {
                if request.kind == PreferenceModelKind::Completion
                    && let Some(iap) = auth.in_app_provider()
                    && let Some(facts) = &reval_facts
                {
                    let resolved_model = model_id.as_ref().unwrap_or(&iap.model);
                    if id != iap.provider || resolved_model != &iap.model {
                        return Err(DomainError::AccessDenied.into());
                    }
                    if space.space.kind == SpaceKind::Instance {
                        return Err(DomainError::AccessDenied.into());
                    }
                    let space_policy = facts
                        .spaces
                        .get(&space.space.id)
                        .ok_or_else(unavailable)?;
                    let Some(grant) = auth.spaces().get(&space.space.id) else {
                        return Err(DomainError::ResourceNotFound.into());
                    };
                    let mut allowed_classes = space_policy.allowed_classes.clone();
                    if space.space.id == iap.primary_space {
                        if request.project != iap.primary_project {
                            return Err(DomainError::AccessDenied.into());
                        }
                        allowed_classes.retain(|class| {
                            iap.primary_classes.contains(class)
                                && grant.read_classes.contains(class)
                        });
                    } else {
                        if request.project.is_some()
                            || space_policy.project_only.is_some()
                            || grant.project_root.is_some()
                        {
                            return Err(DomainError::AccessDenied.into());
                        }
                        allowed_classes.retain(|class| grant.read_classes.contains(class));
                    }
                    if allowed_classes.is_empty() {
                        return Err(invalid(ValidationReason::ProviderConsentRequired));
                    }
                    return Ok(ProviderSelection {
                        provider: id,
                        model: resolved_model.clone(),
                        runtime_epochs: facts.runtime_epochs,
                        project: request.project.clone(),
                        project_only: space_policy.project_only.clone(),
                        policy: ProviderPolicy {
                            provider: iap.provider.clone(),
                            allowed_classes,
                            audience: space_policy.audience.clone(),
                        },
                        completion: Some(facts.completion),
                        revocation_scope: facts.revocation_scope.clone(),
                    });
                }
                let resource=resource_read(tx,id.as_str()).await.map_err(unavailable_if_missing)?;
                let owner_auth_version = rows!(tx,(i64,),fetch_optional,"SELECT auth_version FROM users WHERE user_id=$1 AND disabled_at IS NULL","SELECT auth_version FROM v1_control.users WHERE user_id=$1 AND disabled_at IS NULL";&resource.owner_id)?.ok_or_else(unavailable)?.0;
                let credential=credential_for_selection(tx,&resource).await.map_err(unavailable_if_missing)?;
                let credential_epoch=credential.as_ref().map(|row| row.consent_epoch);
                let model_id=model_id.or_else(||resource.default_model.as_deref().and_then(|value|ModelProfileId::parse(value).ok())).ok_or_else(unavailable)?;
                if request.kind == PreferenceModelKind::Completion
                    && let Some(iap) = auth.in_app_provider()
                    && (id != iap.provider || model_id != iap.model)
                {
                    return Err(DomainError::AccessDenied.into());
                }
                let loaded=model_info(&model_read(tx,&resource.id,model_id.as_str()).await.map_err(unavailable_if_missing)?)?;
                if !matches_preference_kind(&loaded.model.kind, request.kind) {
                    return Err(unavailable());
                }
                let mut admission=policy(tx,&auth,&resource,credential_epoch,&space.space,request.project.as_ref(),now,false).await?;
                if request.kind == PreferenceModelKind::Completion {
                    let Some(grant) = auth.spaces().get(&space.space.id) else {
                        return Err(DomainError::ResourceNotFound.into());
                    };
                    if let Some(iap) = auth.in_app_provider() {
                        if space.space.id == iap.primary_space {
                            if request.project != iap.primary_project {
                                return Err(DomainError::AccessDenied.into());
                            }
                            admission
                                .policy
                                .allowed_classes
                                .retain(|class| {
                                    iap.primary_classes.contains(class)
                                        && grant.read_classes.contains(class)
                                });
                            if admission.policy.allowed_classes.is_empty() {
                                return Err(invalid(ValidationReason::ProviderConsentRequired));
                            }
                        } else {
                            if request.project.is_some()
                                || admission.project_only.is_some()
                                || grant.project_root.is_some()
                            {
                                return Err(DomainError::AccessDenied.into());
                            }
                            admission
                                .policy
                                .allowed_classes
                                .retain(|class| grant.read_classes.contains(class));
                            if admission.policy.allowed_classes.is_empty() {
                                return Err(invalid(ValidationReason::ProviderConsentRequired));
                            }
                        }
                    } else {
                        admission
                            .policy
                            .allowed_classes
                            .retain(|class| grant.read_classes.contains(class));
                        if admission.policy.allowed_classes.is_empty() {
                            return Err(invalid(ValidationReason::ProviderConsentRequired));
                        }
                    }
                }
                let completion = (loaded.model.kind == ProviderModelKind::Completion).then_some(CompletionModelLimits {
                    max_input_tokens: loaded.model.max_input_tokens,
                    max_output_tokens: loaded.model.max_output_tokens,
                    supports_tools: loaded.model.tools,
                });
                let revocation_scope = ProviderRevocationScope {
                    owner: PrincipalId::parse(&resource.owner_id)?,
                    owner_version: owner_auth_version as u64,
                    resource_version: resource.revision as u64,
                    credential: resource.credential_id.as_deref().map(CredentialId::parse).transpose()?,
                    credential_version: credential.as_ref().map_or(0, |row| row.revision as u64),
                };
                Ok(ProviderSelection{
                    provider:id,
                    model:model_id,
                    runtime_epochs: runtime_epochs(&resource, credential.as_ref())?,
                    project:request.project.clone(),
                    project_only:admission.project_only,
                    policy:admission.policy,
                    completion,
                    revocation_scope,
                })
            };
            if let Some(id)=request.resource {
                admit_candidate(tx.inner_mut(), id, request.model).await
            } else if let Some(model)=request.model {
                if request.kind == PreferenceModelKind::Completion
                    && let Some(iap) = auth.in_app_provider()
                {
                    return admit_candidate(tx.inner_mut(), iap.provider.clone(), Some(model)).await;
                }
                const MAX_MODEL_SELECTION_CANDIDATES: usize = 256;
                let project_id = request.project.as_ref().map(|p| p.folder_id.as_str());
                let is_shared = if space.space.kind == SpaceKind::Shared { 1_i64 } else { 0_i64 };
                let candidates=rows!(tx.inner_mut(),(String,),fetch_all,
                    "SELECT DISTINCT r.id FROM provider_resources r JOIN users u ON u.user_id=r.owner_id LEFT JOIN credentials c ON c.id=r.credential_id JOIN provider_models m ON m.resource_id=r.id JOIN provider_attachments a ON a.resource_id=r.id WHERE m.model_id=$1 AND m.kind=$2 AND r.disabled_at IS NULL AND u.disabled_at IS NULL AND ((r.credential_id IS NULL AND a.credential_epoch IS NULL) OR (c.kind='provider-header-v1' AND c.owner_id=r.owner_id AND c.disabled_at IS NULL AND a.credential_epoch=c.consent_epoch)) AND a.target_kind='personal' AND a.target_owner=$3 AND a.target_space=$4 AND a.state='approved' AND a.resource_epoch=r.consent_epoch AND (a.expires_at IS NULL OR a.expires_at>$5) AND ($6=0 OR EXISTS (SELECT 1 FROM provider_attachments sa WHERE sa.resource_id=r.id AND sa.target_space=$4 AND (sa.target_kind='space' OR (sa.target_kind='project' AND sa.target_project=$7)) AND sa.state='approved' AND sa.resource_epoch=r.consent_epoch AND ((r.credential_id IS NULL AND sa.credential_epoch IS NULL) OR sa.credential_epoch=c.consent_epoch) AND (sa.expires_at IS NULL OR sa.expires_at>$5))) ORDER BY r.id LIMIT 257",
                    "SELECT DISTINCT r.id FROM v1_control.provider_resources r JOIN v1_control.users u ON u.user_id=r.owner_id LEFT JOIN v1_control.credentials c ON c.id=r.credential_id JOIN v1_control.provider_models m ON m.resource_id=r.id JOIN v1_control.provider_attachments a ON a.resource_id=r.id WHERE m.model_id=$1 AND m.kind=$2 AND r.disabled_at IS NULL AND u.disabled_at IS NULL AND ((r.credential_id IS NULL AND a.credential_epoch IS NULL) OR (c.kind='provider-header-v1' AND c.owner_id=r.owner_id AND c.disabled_at IS NULL AND a.credential_epoch=c.consent_epoch)) AND a.target_kind='personal' AND a.target_owner=$3 AND a.target_space=$4 AND a.state='approved' AND a.resource_epoch=r.consent_epoch AND (a.expires_at IS NULL OR a.expires_at>$5) AND ($6=0 OR EXISTS (SELECT 1 FROM v1_control.provider_attachments sa WHERE sa.resource_id=r.id AND sa.target_space=$4 AND (sa.target_kind='space' OR (sa.target_kind='project' AND sa.target_project=$7)) AND sa.state='approved' AND sa.resource_epoch=r.consent_epoch AND ((r.credential_id IS NULL AND sa.credential_epoch IS NULL) OR sa.credential_epoch=c.consent_epoch) AND (sa.expires_at IS NULL OR sa.expires_at>$5))) ORDER BY r.id LIMIT 257";model.as_str(),wanted_kind,auth.principal().as_str(),space.space.id.as_str(),now,is_shared,project_id)?;
                if candidates.is_empty() {
                    return Err(unavailable());
                }
                if candidates.len() > MAX_MODEL_SELECTION_CANDIDATES {
                    return Err(invalid(ValidationReason::BudgetExceeded));
                }
                if candidates.len() == 1 {
                    let id = ProviderResourceId::parse(&candidates[0].0)?;
                    return admit_candidate(tx.inner_mut(), id, Some(model)).await;
                }
                let mut admitted: Option<ProviderSelection> = None;
                let mut saw_consent_required = false;
                for (raw_id,) in candidates {
                    let id = ProviderResourceId::parse(&raw_id)?;
                    match admit_candidate(tx.inner_mut(), id, Some(model.clone())).await {
                        Ok(selection) => {
                            if admitted.is_some() {
                                return Err(unavailable());
                            }
                            admitted = Some(selection);
                        }
                        Err(PortError::Domain(DomainError::Provider {
                            error: ProviderErrorCode::Unavailable,
                        })) => continue,
                        Err(PortError::Domain(DomainError::ValidationFailed { diagnostic }))
                            if diagnostic.reason == ValidationReason::ProviderConsentRequired =>
                        {
                            saw_consent_required = true;
                            continue;
                        }
                        Err(err) => return Err(err),
                    }
                }
                if let Some(selection) = admitted {
                    Ok(selection)
                } else if saw_consent_required {
                    Err(invalid(ValidationReason::ProviderConsentRequired))
                } else {
                    Err(unavailable())
                }
            } else {
                let preferred=self.preference(tx.inner_mut(),&auth,&space.space.id,request.project.as_ref(),wanted_kind).await?;
                let id = ProviderResourceId::parse(&preferred.resource_id)?;
                let model_id = ModelProfileId::parse(&preferred.model_id)?;
                admit_candidate(tx.inner_mut(), id, Some(model_id)).await
            }
        },CommitEffect::NotCommitted).await?;
        budget
            .run(tx.rollback(), CommitEffect::NotCommitted)
            .await?;
        Ok(selected)
    }

    pub async fn narrow_auth_for_provider(
        &self,
        ctx: AccountContext,
        request: NarrowProviderAuth,
    ) -> Result<EngineAuthContext, PortError> {
        self.control.reject_search_indexing(ctx.auth())?;
        if !matches!(
            ctx.auth().kind(),
            PrincipalKind::AgentRun(_) | PrincipalKind::Keeper(_)
        ) || ctx.auth().is_proposal_read()
        {
            return Err(DomainError::AccessDenied.into());
        }
        if request
            .primary_project
            .as_ref()
            .is_some_and(|project| project.space_id != request.primary_space)
        {
            return Err(invalid(ValidationReason::ScopeMismatch));
        }
        let budget = OperationBudget::new(ctx.budget.clone());
        let (mut tx, auth, owner) = self
            .control
            .open_revalidated_read_with_user(&budget, &ctx.budget.request, ctx.auth())
            .await?;
        let narrowed = budget
            .run(
                Box::pin(async {
                    let now = self.control.clock.now_ms()?;
                    narrow_auth_for_provider_tx(
                        tx.inner_mut(),
                        &owner,
                        &auth,
                        ProviderNarrowMode::Initial {
                            resource_id: &request.resource,
                            model_id: &request.model,
                            primary_space: &request.primary_space,
                            primary_project: request.primary_project.as_ref(),
                        },
                        now,
                    )
                    .await
                    .map(|(auth, _)| auth)
                }),
                CommitEffect::NotCommitted,
            )
            .await;
        budget.run(tx.finish(), CommitEffect::NotCommitted).await?;
        narrowed
    }
    async fn preference(
        &self,
        tx: &mut Transaction,
        auth: &EngineAuthContext,
        space: &SpaceId,
        project: Option<&FolderRef>,
        model_kind: &str,
    ) -> Result<ProviderPreferencesRow, PortError> {
        let personal = rows!(tx,ProviderPreferencesRow,fetch_optional,"SELECT * FROM provider_preferences WHERE owner_id=$1 AND scope_kind='personal' AND scope_id=$1 AND model_kind=$2","SELECT * FROM v1_control.provider_preferences WHERE owner_id=$1 AND scope_kind='personal' AND scope_id=$1 AND model_kind=$2";auth.principal().as_str(),model_kind)?;
        if let Some(row) = personal {
            return Ok(row);
        }
        let mut scopes = Vec::new();
        if let Some(project) = project {
            scopes.push(preference_scope(
                &ProviderPreferenceScope::Project(project.clone()),
                auth.principal(),
            ));
        }
        scopes.push(("space", space.to_string()));
        for (kind, id) in scopes {
            let rows = rows!(tx,ProviderPreferencesRow,fetch_all,"SELECT * FROM provider_preferences WHERE scope_kind=$1 AND scope_id=$2 AND model_kind=$3 ORDER BY owner_id LIMIT 2","SELECT * FROM v1_control.provider_preferences WHERE scope_kind=$1 AND scope_id=$2 AND model_kind=$3 ORDER BY owner_id LIMIT 2";kind,&id,model_kind)?;
            if rows.len() > 1 {
                return Err(unavailable());
            }
            if let Some(row) = rows.into_iter().next() {
                return Ok(row);
            }
        }
        Err(unavailable())
    }
    pub async fn set_preference(
        &self,
        mut ctx: AccountContext,
        request: AccountMutation<SetProviderPreference>,
    ) -> Result<ControlCommit<SetProviderPreference>, PortError> {
        let budget = OperationBudget::new(ctx.budget.clone());
        self.management(&ctx).await?;
        let input = request.input;
        let target_space = match &input.scope {
            ProviderPreferenceScope::Personal => None,
            ProviderPreferenceScope::Space(space) => Some(space.clone()),
            ProviderPreferenceScope::Project(project) => Some(project.space_id.clone()),
        };
        let catalog_precheck = match &input.scope {
            ProviderPreferenceScope::Personal => None,
            ProviderPreferenceScope::Space(space) => Some(
                self.target_catalog(&ctx, &ProviderAttachmentTarget::Space(space.clone()))
                    .await,
            ),
            ProviderPreferenceScope::Project(project) => Some(
                self.target_catalog(&ctx, &ProviderAttachmentTarget::Project(project.clone()))
                    .await,
            ),
        };
        let command = Command::new(request.identity, "set-provider-preference", &input)?;
        let auth = ctx.auth().clone();
        let auth_check = auth.clone();
        let clock = self.control.clock.clone();
        ctx.budget = budget.context(ctx.budget.request.clone());
        self.mutate_authorized(
            ctx,
            command,
            move |tx, _| {
                Box::pin(async move {
                    if let Some(space_id) = &target_space {
                        super::super::spaces::admission(tx, space_id, true).await?;
                        check_member(tx, &auth_check, space_id).await?;
                        require_owner(tx, &auth_check, space_id).await?;
                    }
                    Ok(())
                })
            },
            move |tx,owner,now|Box::pin(async move {
            let catalog = catalog_precheck.transpose()?;
            // A shared default is replaced across resource owners. Serialize
            // that scope before taking any provider configuration row locks.
            if let Some(catalog)=&catalog {
                super::super::spaces::admission(tx,&catalog.space.id,true).await?;
                check_member(tx,&auth,&catalog.space.id).await?;require_owner(tx,&auth,&catalog.space.id).await?;
            }
            let selection_space = match (&input.kind, &catalog, &owner.personal_space_id) {
                (PreferenceModelKind::Embedding, Some(catalog), _) => Some(catalog.space.clone()),
                (PreferenceModelKind::Embedding, None, Some(id)) => {
                    let id = SpaceId::parse(id)?;
                    super::super::spaces::admission(tx, &id, true).await?;
                    Some(Space { id, kind: SpaceKind::Personal, lifecycle: SpaceLifecycle::Active })
                }
                _ => None,
            };
            let previous = match selection_space {
                Some(space) => SearchDefaultWitness::capture(tx, &space, clock.now_ms()?).await?,
                None => None,
            };
            let resource=resource(tx,input.resource.as_str()).await?;
            super::inventory::resource_visible(tx,&auth,&owner.user_id,&resource).await?;
            let credential_epoch=epochs(tx,&resource).await?;
            let loaded=model_info(&model(tx,&resource.id,input.model.as_str()).await?)?;
            if let Some(catalog)=&catalog {
                let project=match &input.scope{ProviderPreferenceScope::Project(project)=>Some(project),_=>None};
                shared_attachment(tx,&resource,credential_epoch,&catalog.space.id,project,now,true).await?;
            }
            if !matches_preference_kind(&loaded.model.kind, input.kind) {
                return Err(invalid(ValidationReason::InvalidQuery));
            }
            let (kind,id)=preference_scope(&input.scope,auth.principal());
            let wanted_kind = model_kind_name(input.kind);
            // Space/project preferences belong to that scope and model_kind. The
            // row owner is its last authorized editor; a second owner replaces it.
            if kind=="personal" {execute!(tx,"DELETE FROM provider_preferences WHERE owner_id=$1 AND scope_kind=$2 AND scope_id=$3 AND model_kind=$4","DELETE FROM v1_control.provider_preferences WHERE owner_id=$1 AND scope_kind=$2 AND scope_id=$3 AND model_kind=$4";&owner.user_id,kind,&id,wanted_kind)?;}
            else {execute!(tx,"DELETE FROM provider_preferences WHERE scope_kind=$1 AND scope_id=$2 AND model_kind=$3","DELETE FROM v1_control.provider_preferences WHERE scope_kind=$1 AND scope_id=$2 AND model_kind=$3";kind,&id,wanted_kind)?;}
            let row=TargetRecord::from(ProviderPreferencesRow{owner_id:owner.user_id.clone(),scope_kind:kind.into(),scope_id:id,model_kind:wanted_kind.into(),resource_id:resource.id,model_id:input.model.to_string(),revision:super::super::authority::next(owner.revision)?});row.validate()?;row.insert(tx).await?;
            let mut selectors = Vec::new();
            if let Some(previous) = previous {
                selectors.extend(previous.changed(tx, clock.now_ms()?).await?);
            }
            Ok((input,selectors))
        })).await
    }
}

fn unavailable_if_missing(error: PortError) -> PortError {
    match error {
        PortError::Domain(DomainError::ResourceNotFound | DomainError::AccessDenied) => {
            unavailable()
        }
        other => other,
    }
}
