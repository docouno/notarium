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
        EngineAuthContext, InAppProviderCeiling, InAppProviderScope, Space, SpaceKind,
        SpaceLifecycle,
    },
    classes::{DocClass, ProviderAudience, ProviderPolicy},
    error::{CommitEffect, PortError, ValidationReason},
    ids::*,
    model::{FolderRef, HistoryScope},
    ports::{control::*, *},
};
use std::collections::{BTreeMap, BTreeSet};

pub(super) fn unavailable() -> PortError {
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
    let Some(resource) = rows!(
        tx,
        ProviderResourcesRow,
        fetch_optional,
        "SELECT * FROM provider_resources WHERE id=$1",
        "SELECT * FROM v1_control.provider_resources WHERE id=$1";
        resource_id
    )?
    .filter(|row| row.disabled_at.is_none()) else {
        return Ok(None);
    };
    let owner_active = rows!(
        tx,
        (i64,),
        fetch_one,
        "SELECT count(*) FROM users WHERE user_id=$1 AND disabled_at IS NULL",
        "SELECT count(*) FROM v1_control.users WHERE user_id=$1 AND disabled_at IS NULL";
        &resource.owner_id
    )?
    .0;
    if owner_active != 1 {
        return Ok(None);
    }
    let credential = match credential_for_selection(tx, &resource).await {
        Ok(credential) => credential,
        Err(PortError::Domain(DomainError::AccessDenied | DomainError::ResourceNotFound)) => {
            return Ok(None);
        }
        Err(error) => return Err(error),
    };
    let credential_epoch = credential.as_ref().map(|row| row.consent_epoch);
    let Some(model_row) = rows!(
        tx,
        ProviderModelsRow,
        fetch_optional,
        "SELECT * FROM provider_models WHERE resource_id=$1 AND model_id=$2",
        "SELECT * FROM v1_control.provider_models WHERE resource_id=$1 AND model_id=$2";
        &resource.id,
        model_id
    )?
    else {
        return Ok(None);
    };
    let loaded = model_info(&model_row)?;
    let ProviderModelKind::Embedding { dimension } = loaded.model.kind else {
        return Ok(None);
    };
    let mut disclosure_classes: BTreeSet<DocClass> = if space.kind == SpaceKind::Personal {
        let Some(owner) = personal_owner else {
            return Ok(None);
        };
        let Some(attachment) = rows!(
            tx,
            ProviderAttachmentsRow,
            fetch_optional,
            "SELECT * FROM provider_attachments WHERE resource_id=$1 AND target_kind='personal' AND target_owner=$2 AND target_space=$3",
            "SELECT * FROM v1_control.provider_attachments WHERE resource_id=$1 AND target_kind='personal' AND target_owner=$2 AND target_space=$3";
            &resource.id,
            owner,
            space.id.as_str()
        )?
        .filter(|row| active(row, &resource, credential_epoch, now)) else {
            return Ok(None);
        };
        let disclosure: ProviderDisclosure = parse(&attachment.disclosure)?;
        disclosure.classes
    } else {
        let (space_row, project_row) = match shared_attachments(
            tx,
            &resource,
            credential_epoch,
            &space.id,
            project.as_ref(),
            now,
            false,
        )
        .await
        {
            Ok(pair) => pair,
            Err(PortError::Domain(DomainError::Provider {
                error: ProviderErrorCode::Unavailable,
            })) => return Ok(None),
            Err(error) => return Err(error),
        };
        let mut classes = BTreeSet::new();
        for row in space_row.into_iter().chain(project_row) {
            let disclosure: ProviderDisclosure = parse(&row.disclosure)?;
            classes.extend(disclosure.classes);
        }
        classes
    };
    disclosure_classes.remove(&notarium_core::classes::DocClass::EncryptedNote);
    if space.kind == SpaceKind::Shared {
        disclosure_classes.remove(&notarium_core::classes::DocClass::Profile);
    }
    if disclosure_classes.is_empty() {
        return Ok(None);
    }
    Ok(Some(ResolvedSearchEmbeddingModel {
        provider: ProviderResourceId::parse(&resource.id)?,
        model: loaded.model.id,
        dimension,
        max_input_tokens: loaded.model.max_input_tokens,
        runtime_epochs: runtime_epochs(&resource, credential.as_ref())?,
        project,
    }))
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
        let row = super::super::spaces::admission(tx, &self.space.id, true).await?;
        let revision = super::super::authority::next(row.revision)?;
        execute!(
            tx,
            "UPDATE space_admission SET revision=$1 WHERE space_id=$2",
            "UPDATE v1_control.space_admission SET revision=$1 WHERE space_id=$2";
            revision,
            self.space.id.as_str()
        )?;
        Ok(Some((
            RevocationSelector::SearchEmbeddingDefault(self.space.id),
            revision,
        )))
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

pub(crate) const LIST_PROVIDER_PROJECT_TARGETS_SQLITE_SQL: &str = "SELECT target_project FROM provider_attachments INDEXED BY attachment_project WHERE resource_id=$1 AND target_space=$2 AND target_kind='project' AND target_project>$3 AND state='approved' AND resource_epoch=$5 AND (($6 IS NULL AND credential_epoch IS NULL) OR credential_epoch=$6) AND (expires_at IS NULL OR expires_at>$4) ORDER BY target_project LIMIT $7";
pub(crate) const LIST_PROVIDER_PROJECT_TARGETS_POSTGRES_SQL: &str = "SELECT target_project FROM v1_control.provider_attachments WHERE resource_id=$1 AND target_space=$2 AND target_kind='project' AND target_project>$3 AND state='approved' AND resource_epoch=$5 AND (($6::BIGINT IS NULL AND credential_epoch IS NULL) OR credential_epoch=$6) AND (expires_at IS NULL OR expires_at>$4) ORDER BY target_project LIMIT $7";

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
        && project.is_some_and(|p| &p.folder_id != root)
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
    let mut personal_classes = parse::<ProviderDisclosure>(&personal.disclosure)?.classes;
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
        let (space_row, project_row) = shared_attachments(
            tx,
            resource,
            credential_epoch,
            &space.id,
            project,
            now,
            lock,
        )
        .await?;
        let intersect_row =
            |row: &ProviderAttachmentsRow| -> Result<(BTreeSet<DocClass>, Option<i64>), PortError> {
                let allowed: ProviderDisclosure = parse(&row.disclosure)?;
                let classes: BTreeSet<DocClass> = personal_classes
                    .intersection(&allowed.classes)
                    .copied()
                    .collect();
                Ok((classes, row.expires_at))
            };
        let space_part = match &space_row {
            Some(row) => {
                let (classes, exp) = intersect_row(row)?;
                (!classes.is_empty()).then_some((classes, exp))
            }
            None => None,
        };
        let project_part = match &project_row {
            Some(row) => {
                let (classes, exp) = intersect_row(row)?;
                (!classes.is_empty()).then_some((classes, exp))
            }
            None => None,
        };
        let combined = match (space_part, project_part) {
            (Some((mut space_classes, space_exp)), Some((proj_classes, proj_exp))) => {
                if proj_classes.is_subset(&space_classes) {
                    expires_at_ms = [expires_at_ms, space_exp].into_iter().flatten().min();
                    space_classes
                } else {
                    let space_contributes = !space_classes.is_subset(&proj_classes);
                    space_classes.extend(proj_classes);
                    project_only = project.cloned();
                    expires_at_ms = [
                        expires_at_ms,
                        proj_exp,
                        space_contributes.then_some(space_exp).flatten(),
                    ]
                    .into_iter()
                    .flatten()
                    .min();
                    space_classes
                }
            }
            (Some((space_classes, space_exp)), None) => {
                expires_at_ms = [expires_at_ms, space_exp].into_iter().flatten().min();
                space_classes
            }
            (None, Some((proj_classes, proj_exp))) => {
                project_only = project.cloned();
                expires_at_ms = [expires_at_ms, proj_exp].into_iter().flatten().min();
                proj_classes
            }
            (None, None) => return Err(unavailable()),
        };
        (
            combined,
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
async fn shared_attachments(
    tx: &mut Transaction,
    resource: &ProviderResourcesRow,
    credential_epoch: Option<i64>,
    space: &SpaceId,
    project: Option<&FolderRef>,
    now: i64,
    lock: bool,
) -> Result<
    (
        Option<ProviderAttachmentsRow>,
        Option<ProviderAttachmentsRow>,
    ),
    PortError,
> {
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
    } else {
        None
    };
    if global.is_none() && scoped.is_none() {
        return Err(unavailable());
    }
    Ok((global, scoped))
}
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
                    let personal_owner: Option<String> = if space.space.kind == SpaceKind::Personal
                    {
                        rows!(
                            tx.inner_mut(),
                            (String,),
                            fetch_optional,
                            "SELECT u.user_id FROM users u JOIN space_members m ON u.user_id=m.user_id WHERE u.personal_space_id=$1 AND m.space_id=$1 AND m.role='owner' AND m.admission='active' AND u.disabled_at IS NULL",
                            "SELECT u.user_id FROM v1_control.users u JOIN v1_control.space_members m ON u.user_id=m.user_id WHERE u.personal_space_id=$1 AND m.space_id=$1 AND m.role='owner' AND m.admission='active' AND u.disabled_at IS NULL";
                            space.space.id.as_str()
                        )?
                        .map(|(id,)| id)
                    } else {
                        None
                    };
                    if space.space.kind == SpaceKind::Personal && personal_owner.is_none() {
                        return Ok(None);
                    }
                    if let Some(model_id) = explicit {
                        if space.space.kind == SpaceKind::Personal {
                            let owner = personal_owner.as_deref().expect("checked personal owner");
                            let candidates = rows!(
                                tx.inner_mut(),
                                (String,),
                                fetch_all,
                                "SELECT r.id FROM provider_resources r JOIN users u ON u.user_id=r.owner_id LEFT JOIN credentials c ON c.id=r.credential_id JOIN provider_models m ON m.resource_id=r.id JOIN provider_attachments a ON a.resource_id=r.id WHERE m.model_id=$1 AND m.kind='embedding' AND m.dimension IS NOT NULL AND r.disabled_at IS NULL AND u.disabled_at IS NULL AND ((r.credential_id IS NULL AND a.credential_epoch IS NULL) OR (c.kind='provider-header-v1' AND c.owner_id=r.owner_id AND c.disabled_at IS NULL AND a.credential_epoch=c.consent_epoch)) AND a.target_kind='personal' AND a.target_owner=$2 AND a.target_space=$3 AND a.state='approved' AND a.resource_epoch=r.consent_epoch AND (a.expires_at IS NULL OR a.expires_at>$4) ORDER BY r.id LIMIT 2",
                                "SELECT r.id FROM v1_control.provider_resources r JOIN v1_control.users u ON u.user_id=r.owner_id LEFT JOIN v1_control.credentials c ON c.id=r.credential_id JOIN v1_control.provider_models m ON m.resource_id=r.id JOIN v1_control.provider_attachments a ON a.resource_id=r.id WHERE m.model_id=$1 AND m.kind='embedding' AND m.dimension IS NOT NULL AND r.disabled_at IS NULL AND u.disabled_at IS NULL AND ((r.credential_id IS NULL AND a.credential_epoch IS NULL) OR (c.kind='provider-header-v1' AND c.owner_id=r.owner_id AND c.disabled_at IS NULL AND a.credential_epoch=c.consent_epoch)) AND a.target_kind='personal' AND a.target_owner=$2 AND a.target_space=$3 AND a.state='approved' AND a.resource_epoch=r.consent_epoch AND (a.expires_at IS NULL OR a.expires_at>$4) ORDER BY r.id LIMIT 2";
                                model_id.as_str(),
                                owner,
                                space.space.id.as_str(),
                                now
                            )?;
                            if candidates.len() != 1 {
                                return Ok(None);
                            }
                            return resolve_search_candidate(
                                tx.inner_mut(),
                                &space.space,
                                personal_owner.as_deref(),
                                &candidates[0].0,
                                model_id.as_str(),
                                None,
                                now,
                            )
                            .await;
                        }
                        let space_candidates = rows!(
                            tx.inner_mut(),
                            (String,),
                            fetch_all,
                            "SELECT r.id FROM provider_resources r JOIN users u ON u.user_id=r.owner_id LEFT JOIN credentials c ON c.id=r.credential_id JOIN provider_models m ON m.resource_id=r.id JOIN provider_attachments a ON a.resource_id=r.id WHERE m.model_id=$1 AND m.kind='embedding' AND m.dimension IS NOT NULL AND r.disabled_at IS NULL AND u.disabled_at IS NULL AND ((r.credential_id IS NULL AND a.credential_epoch IS NULL) OR (c.kind='provider-header-v1' AND c.owner_id=r.owner_id AND c.disabled_at IS NULL AND a.credential_epoch=c.consent_epoch)) AND a.target_kind='space' AND a.target_space=$2 AND a.state='approved' AND a.resource_epoch=r.consent_epoch AND (a.expires_at IS NULL OR a.expires_at>$3) ORDER BY r.id LIMIT 2",
                            "SELECT r.id FROM v1_control.provider_resources r JOIN v1_control.users u ON u.user_id=r.owner_id LEFT JOIN v1_control.credentials c ON c.id=r.credential_id JOIN v1_control.provider_models m ON m.resource_id=r.id JOIN v1_control.provider_attachments a ON a.resource_id=r.id WHERE m.model_id=$1 AND m.kind='embedding' AND m.dimension IS NOT NULL AND r.disabled_at IS NULL AND u.disabled_at IS NULL AND ((r.credential_id IS NULL AND a.credential_epoch IS NULL) OR (c.kind='provider-header-v1' AND c.owner_id=r.owner_id AND c.disabled_at IS NULL AND a.credential_epoch=c.consent_epoch)) AND a.target_kind='space' AND a.target_space=$2 AND a.state='approved' AND a.resource_epoch=r.consent_epoch AND (a.expires_at IS NULL OR a.expires_at>$3) ORDER BY r.id LIMIT 2";
                            model_id.as_str(),
                            space.space.id.as_str(),
                            now
                        )?;
                        if space_candidates.len() > 1 {
                            return Ok(None);
                        }
                        if let Some((resource_id,)) = space_candidates.into_iter().next() {
                            return resolve_search_candidate(
                                tx.inner_mut(),
                                &space.space,
                                None,
                                &resource_id,
                                model_id.as_str(),
                                None,
                                now,
                            )
                            .await;
                        }
                        let project_candidates = rows!(
                            tx.inner_mut(),
                            (String, String),
                            fetch_all,
                            "SELECT r.id, a.target_project FROM provider_resources r JOIN users u ON u.user_id=r.owner_id LEFT JOIN credentials c ON c.id=r.credential_id JOIN provider_models m ON m.resource_id=r.id JOIN provider_attachments a ON a.resource_id=r.id WHERE m.model_id=$1 AND m.kind='embedding' AND m.dimension IS NOT NULL AND r.disabled_at IS NULL AND u.disabled_at IS NULL AND ((r.credential_id IS NULL AND a.credential_epoch IS NULL) OR (c.kind='provider-header-v1' AND c.owner_id=r.owner_id AND c.disabled_at IS NULL AND a.credential_epoch=c.consent_epoch)) AND a.target_kind='project' AND a.target_space=$2 AND a.target_project IS NOT NULL AND a.state='approved' AND a.resource_epoch=r.consent_epoch AND (a.expires_at IS NULL OR a.expires_at>$3) ORDER BY r.id, a.target_project LIMIT 2",
                            "SELECT r.id, a.target_project FROM v1_control.provider_resources r JOIN v1_control.users u ON u.user_id=r.owner_id LEFT JOIN v1_control.credentials c ON c.id=r.credential_id JOIN v1_control.provider_models m ON m.resource_id=r.id JOIN v1_control.provider_attachments a ON a.resource_id=r.id WHERE m.model_id=$1 AND m.kind='embedding' AND m.dimension IS NOT NULL AND r.disabled_at IS NULL AND u.disabled_at IS NULL AND ((r.credential_id IS NULL AND a.credential_epoch IS NULL) OR (c.kind='provider-header-v1' AND c.owner_id=r.owner_id AND c.disabled_at IS NULL AND a.credential_epoch=c.consent_epoch)) AND a.target_kind='project' AND a.target_space=$2 AND a.target_project IS NOT NULL AND a.state='approved' AND a.resource_epoch=r.consent_epoch AND (a.expires_at IS NULL OR a.expires_at>$3) ORDER BY r.id, a.target_project LIMIT 2";
                            model_id.as_str(),
                            space.space.id.as_str(),
                            now
                        )?;
                        if project_candidates.len() != 1 {
                            return Ok(None);
                        }
                        let (resource_id, folder_raw) = project_candidates.into_iter().next().expect("checked single candidate");
                        let project = FolderRef {
                            space_id: space.space.id.clone(),
                            folder_id: FolderId::parse(&folder_raw)?,
                        };
                        return resolve_search_candidate(
                            tx.inner_mut(),
                            &space.space,
                            None,
                            &resource_id,
                            model_id.as_str(),
                            Some(project),
                            now,
                        )
                        .await;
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
    pub async fn list_provider_project_targets(
        &self,
        ctx: SpaceContext,
        resource: ProviderResourceId,
        page: ControlPageRequest,
    ) -> Result<ControlPage<FolderRef>, PortError> {
        self.control.reject_search_indexing(ctx.auth())?;
        let budget = OperationBudget::new(ctx.budget.clone());
        let (mut tx, auth) = self
            .control
            .open_revalidated_read(&budget, &ctx.budget.request, ctx.auth())
            .await?;
        let result = budget
            .run(
                async {
                    if auth.is_instance_space(&ctx.scope().space_id) {
                        return Err(DomainError::ResourceNotFound.into());
                    }
                    let grant = auth
                        .spaces()
                        .get(&ctx.scope().space_id)
                        .ok_or(DomainError::ResourceNotFound)?;
                    if grant.read_classes.is_empty() {
                        return Err(DomainError::ResourceNotFound.into());
                    }
                    let after = page.continuation().unwrap_or("");
                    if after.len() > 2048 || after.contains('\0') {
                        return Err(invalid(ValidationReason::CursorStale));
                    }
                    let now = self.control.clock.now_ms()?;
                    let Ok(resource_row) = resource_read(tx.inner_mut(), resource.as_str()).await else {
                        return Ok(ControlPage {
                            items: Vec::new(),
                            continuation: None,
                        });
                    };
                    let owner_active = rows!(
                        tx.inner_mut(),
                        (i64,),
                        fetch_one,
                        "SELECT count(*) FROM users WHERE user_id=$1 AND disabled_at IS NULL",
                        "SELECT count(*) FROM v1_control.users WHERE user_id=$1 AND disabled_at IS NULL";
                        &resource_row.owner_id
                    )?
                    .0;
                    if owner_active != 1 {
                        return Ok(ControlPage {
                            items: Vec::new(),
                            continuation: None,
                        });
                    }
                    let Ok(credential) =
                        credential_for_selection(tx.inner_mut(), &resource_row).await
                    else {
                        return Ok(ControlPage {
                            items: Vec::new(),
                            continuation: None,
                        });
                    };
                    let credential_epoch = credential.as_ref().map(|row| row.consent_epoch);
                    let confined_projects = auth.confined_projects_in_space(&ctx.scope().space_id);
                    if let Some(confined) = confined_projects.as_deref() {
                        if confined.is_empty() {
                            return Ok(ControlPage {
                                items: Vec::new(),
                                continuation: None,
                            });
                        }
                        if confined.len() == 1 {
                            let root = &confined[0];
                            if root.as_str() <= after {
                                return Ok(ControlPage {
                                    items: Vec::new(),
                                    continuation: None,
                                });
                            }
                            let row = rows!(
                                tx.inner_mut(),
                                ProviderAttachmentsRow,
                                fetch_optional,
                                "SELECT * FROM provider_attachments WHERE resource_id=$1 AND target_kind='project' AND target_space=$2 AND target_project=$3",
                                "SELECT * FROM v1_control.provider_attachments WHERE resource_id=$1 AND target_kind='project' AND target_space=$2 AND target_project=$3";
                                resource.as_str(),
                                ctx.scope().space_id.as_str(),
                                root.as_str()
                            )?;
                            let items = if row
                                .as_ref()
                                .is_some_and(|r| active(r, &resource_row, credential_epoch, now))
                            {
                                vec![FolderRef {
                                    space_id: ctx.scope().space_id.clone(),
                                    folder_id: root.clone(),
                                }]
                            } else {
                                Vec::new()
                            };
                            return Ok(ControlPage {
                                items,
                                continuation: None,
                            });
                        }
                    }
                    let limit = i64::from(page.limit());
                    let fetched = if let Some(confined) = confined_projects.as_deref() {
                        let allowed_ids: Vec<&str> = confined
                            .iter()
                            .map(FolderId::as_str)
                            .filter(|id| *id > after)
                            .collect();
                        if allowed_ids.is_empty() {
                            Vec::new()
                        } else {
                            match tx.inner_mut() {
                                Transaction::Sqlite(conn) => {
                                    let encoded = serde_json::to_string(&allowed_ids)
                                        .map_err(|_| invalid(ValidationReason::InvalidState))?;
                                    sqlx::query_scalar::<_, String>(
                                        "SELECT a.target_project \
                                         FROM json_each(?7) j \
                                         CROSS JOIN provider_attachments a \
                                         WHERE a.resource_id=?1 \
                                           AND a.target_space=?2 \
                                           AND a.target_kind='project' \
                                           AND a.target_project=j.value \
                                           AND a.state='approved' \
                                           AND a.resource_epoch=?4 \
                                           AND ((?5 IS NULL AND a.credential_epoch IS NULL) OR a.credential_epoch=?5) \
                                           AND (a.expires_at IS NULL OR a.expires_at>?3) \
                                         ORDER BY a.target_project LIMIT ?6",
                                    )
                                    .bind(resource.as_str())
                                    .bind(ctx.scope().space_id.as_str())
                                    .bind(now)
                                    .bind(resource_row.consent_epoch)
                                    .bind(credential_epoch)
                                    .bind(limit + 1)
                                    .bind(&encoded)
                                    .fetch_all(&mut **conn)
                                    .await
                                    .map_err(crate::error::database_not_committed)?
                                }
                                Transaction::Postgres(conn) => {
                                    sqlx::query_scalar::<_, String>(
                                        "SELECT target_project \
                                         FROM v1_control.provider_attachments \
                                         WHERE resource_id=$1 \
                                           AND target_space=$2 \
                                           AND target_kind='project' \
                                           AND target_project=ANY($7::text[]) \
                                           AND state='approved' \
                                           AND resource_epoch=$4 \
                                           AND (($5::BIGINT IS NULL AND credential_epoch IS NULL) OR credential_epoch=$5) \
                                           AND (expires_at IS NULL OR expires_at>$3) \
                                         ORDER BY target_project LIMIT $6",
                                    )
                                    .bind(resource.as_str())
                                    .bind(ctx.scope().space_id.as_str())
                                    .bind(now)
                                    .bind(resource_row.consent_epoch)
                                    .bind(credential_epoch)
                                    .bind(limit + 1)
                                    .bind(&allowed_ids)
                                    .fetch_all(&mut **conn)
                                    .await
                                    .map_err(crate::error::database_not_committed)?
                                }
                            }
                            .into_iter()
                            .map(|proj| (proj,))
                            .collect()
                        }
                    } else {
                        rows!(
                            tx.inner_mut(),
                            (String,),
                            fetch_all,
                            LIST_PROVIDER_PROJECT_TARGETS_SQLITE_SQL,
                            LIST_PROVIDER_PROJECT_TARGETS_POSTGRES_SQL;
                            resource.as_str(),
                            ctx.scope().space_id.as_str(),
                            after,
                            now,
                            resource_row.consent_epoch,
                            credential_epoch,
                            limit + 1
                        )?
                    };
                    let has_more = fetched.len() > usize::from(page.limit());
                    let mut items = Vec::with_capacity(fetched.len().min(usize::from(page.limit())));
                    let mut last: Option<String> = None;
                    for (proj,) in fetched.into_iter().take(usize::from(page.limit())) {
                        let folder_id = FolderId::parse(&proj)?;
                        last = Some(proj);
                        items.push(FolderRef {
                            space_id: ctx.scope().space_id.clone(),
                            folder_id,
                        });
                    }
                    Ok::<_, PortError>(ControlPage {
                        items,
                        continuation: if has_more { last } else { None },
                    })
                },
                CommitEffect::NotCommitted,
            )
            .await;
        budget.run(tx.finish(), CommitEffect::NotCommitted).await?;
        result
    }
    pub async fn select_provider(
        &self,
        ctx: SpaceContext,
        request: SelectProvider,
    ) -> Result<ProviderSelection, PortError> {
        self.control.reject_search_indexing(ctx.auth())?;
        let budget = OperationBudget::new(ctx.budget.clone());
        // Revalidate caller membership and Space grant before probing live
        // canonical Space/project history.
        let (pre_tx, pre_auth) = self
            .control
            .open_revalidated_read(&budget, &ctx.budget.request, ctx.auth())
            .await?;
        budget
            .run(pre_tx.rollback(), CommitEffect::NotCommitted)
            .await?;
        let Some(pre_grant) = pre_auth.spaces().get(&ctx.scope().space_id) else {
            return Err(unavailable());
        };
        if let Some(project) = request.project.as_ref() {
            if project.space_id != ctx.scope().space_id {
                return Err(invalid(ValidationReason::ScopeMismatch));
            }
            if pre_grant
                .project_root
                .as_ref()
                .is_some_and(|root| root != &project.folder_id)
            {
                return Err(DomainError::ResourceNotFound.into());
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
        let (mut tx, auth) = self
            .control
            .open_revalidated_read(&budget, &ctx.budget.request, ctx.auth())
            .await?;
        let selected=budget.run(async {
            let now=self.control.clock.now_ms()?;
            let (id,model_id)=if let Some(id)=request.resource { (id,request.model) }
            else if let Some(model)=request.model {
                let project_id = request.project.as_ref().map(|p| p.folder_id.as_str());
                let is_shared = if space.space.kind == SpaceKind::Shared { 1_i64 } else { 0_i64 };
                let candidates=rows!(tx.inner_mut(),(String,),fetch_all,
                    "SELECT r.id FROM provider_resources r JOIN users u ON u.user_id=r.owner_id LEFT JOIN credentials c ON c.id=r.credential_id JOIN provider_models m ON m.resource_id=r.id JOIN provider_attachments a ON a.resource_id=r.id WHERE m.model_id=$1 AND m.kind=$2 AND r.disabled_at IS NULL AND u.disabled_at IS NULL AND ((r.credential_id IS NULL AND a.credential_epoch IS NULL) OR (c.kind='provider-header-v1' AND c.owner_id=r.owner_id AND c.disabled_at IS NULL AND a.credential_epoch=c.consent_epoch)) AND a.target_kind='personal' AND a.target_owner=$3 AND a.target_space=$4 AND a.state='approved' AND a.resource_epoch=r.consent_epoch AND (a.expires_at IS NULL OR a.expires_at>$5) AND ($6=0 OR EXISTS (SELECT 1 FROM provider_attachments sa WHERE sa.resource_id=r.id AND sa.target_space=$4 AND (sa.target_kind='space' OR (sa.target_kind='project' AND sa.target_project=$7)) AND sa.state='approved' AND sa.resource_epoch=r.consent_epoch AND ((r.credential_id IS NULL AND sa.credential_epoch IS NULL) OR sa.credential_epoch=c.consent_epoch) AND (sa.expires_at IS NULL OR sa.expires_at>$5))) ORDER BY r.id LIMIT 2",
                    "SELECT r.id FROM v1_control.provider_resources r JOIN v1_control.users u ON u.user_id=r.owner_id LEFT JOIN v1_control.credentials c ON c.id=r.credential_id JOIN v1_control.provider_models m ON m.resource_id=r.id JOIN v1_control.provider_attachments a ON a.resource_id=r.id WHERE m.model_id=$1 AND m.kind=$2 AND r.disabled_at IS NULL AND u.disabled_at IS NULL AND ((r.credential_id IS NULL AND a.credential_epoch IS NULL) OR (c.kind='provider-header-v1' AND c.owner_id=r.owner_id AND c.disabled_at IS NULL AND a.credential_epoch=c.consent_epoch)) AND a.target_kind='personal' AND a.target_owner=$3 AND a.target_space=$4 AND a.state='approved' AND a.resource_epoch=r.consent_epoch AND (a.expires_at IS NULL OR a.expires_at>$5) AND ($6=0 OR EXISTS (SELECT 1 FROM v1_control.provider_attachments sa WHERE sa.resource_id=r.id AND sa.target_space=$4 AND (sa.target_kind='space' OR (sa.target_kind='project' AND sa.target_project=$7)) AND sa.state='approved' AND sa.resource_epoch=r.consent_epoch AND ((r.credential_id IS NULL AND sa.credential_epoch IS NULL) OR sa.credential_epoch=c.consent_epoch) AND (sa.expires_at IS NULL OR sa.expires_at>$5))) ORDER BY r.id LIMIT 2";model.as_str(),wanted_kind,auth.principal().as_str(),space.space.id.as_str(),now,is_shared,project_id)?;
                if candidates.len()!=1 {return Err(unavailable());}
                (ProviderResourceId::parse(&candidates[0].0)?,Some(model))
            } else {
                let preferred=self.preference(tx.inner_mut(),&auth,&space.space.id,request.project.as_ref(),wanted_kind).await?;
                (ProviderResourceId::parse(&preferred.resource_id)?,Some(ModelProfileId::parse(&preferred.model_id)?))
            };
            let resource=resource_read(tx.inner_mut(),id.as_str()).await.map_err(|_| unavailable())?;
            let owner_auth_version = rows!(tx.inner_mut(),(i64,),fetch_optional,"SELECT auth_version FROM users WHERE user_id=$1 AND disabled_at IS NULL","SELECT auth_version FROM v1_control.users WHERE user_id=$1 AND disabled_at IS NULL";&resource.owner_id)?.ok_or_else(unavailable)?.0;
            let credential=credential_for_selection(tx.inner_mut(),&resource).await.map_err(|_| unavailable())?;
            let credential_epoch=credential.as_ref().map(|row| row.consent_epoch);
            let model_id=model_id.or_else(||resource.default_model.as_deref().and_then(|value|ModelProfileId::parse(value).ok())).ok_or_else(unavailable)?;
            let loaded=model_info(&model_read(tx.inner_mut(),&resource.id,model_id.as_str()).await.map_err(|_| unavailable())?)?;
            if !matches_preference_kind(&loaded.model.kind, request.kind) {
                return Err(unavailable());
            }
            let admission=policy(tx.inner_mut(),&auth,&resource,credential_epoch,&space.space,request.project.as_ref(),now,false).await?;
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
                project:request.project,
                project_only:admission.project_only,
                policy:admission.policy,
                completion,
                revocation_scope,
            })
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
        if request
            .primary_project
            .as_ref()
            .is_some_and(|project| project.space_id != request.primary_space)
        {
            return Err(invalid(ValidationReason::ScopeMismatch));
        }
        let budget = OperationBudget::new(ctx.budget.clone());
        let (mut tx, auth) = self
            .control
            .open_revalidated_read(&budget, &ctx.budget.request, ctx.auth())
            .await?;
        let narrowed = budget
            .run(
                async {
                    if auth.is_instance_space(&request.primary_space) {
                        return Err(unavailable());
                    }
                    let primary_grant = auth
                        .spaces()
                        .get(&request.primary_space)
                        .ok_or_else(unavailable)?;
                    if let Some(project) = &request.primary_project
                        && primary_grant
                            .project_root
                            .as_ref()
                            .is_some_and(|root| root != &project.folder_id)
                    {
                        return Err(DomainError::ResourceNotFound.into());
                    }
                    let now = self.control.clock.now_ms()?;
                    let owner = super::super::authority::user_read(
                        tx.inner_mut(),
                        auth.principal().as_str(),
                    )
                    .await?;
                    let resource = resource_read(tx.inner_mut(), request.resource.as_str())
                        .await
                        .map_err(|_| unavailable())?;
                    if resource.disabled_at.is_some() {
                        return Err(unavailable());
                    }
                    let owner_active = rows!(
                        tx.inner_mut(),
                        (i64,),
                        fetch_one,
                        "SELECT count(*) FROM users WHERE user_id=$1 AND disabled_at IS NULL",
                        "SELECT count(*) FROM v1_control.users WHERE user_id=$1 AND disabled_at IS NULL";
                        &resource.owner_id
                    )?
                    .0;
                    if owner_active != 1 {
                        return Err(unavailable());
                    }
                    let credential = credential_for_selection(tx.inner_mut(), &resource)
                        .await
                        .map_err(|_| unavailable())?;
                    let credential_epoch = credential.as_ref().map(|row| row.consent_epoch);
                    let loaded = model_info(
                        &model_read(tx.inner_mut(), &resource.id, request.model.as_str())
                            .await
                            .map_err(|_| unavailable())?,
                    )?;
                    if loaded.model.kind != ProviderModelKind::Completion {
                        return Err(unavailable());
                    }
                    let candidate_spaces: Vec<String> = auth
                        .spaces()
                        .keys()
                        .filter(|id| !auth.is_instance_space(id))
                        .map(|id| id.as_str().to_owned())
                        .collect();
                    let attachment_rows: Vec<ProviderAttachmentsRow> = if candidate_spaces.is_empty()
                    {
                        Vec::new()
                    } else {
                        let max_rows = i64::try_from(candidate_spaces.len())
                            .unwrap_or(i64::MAX)
                            .saturating_mul(MAX_PROVIDER_PROJECT_ATTACHMENTS_PER_SPACE + 2)
                            .clamp(1, 65_536);
                        match tx.inner_mut() {
                            Transaction::Sqlite(conn) => {
                                let encoded = serde_json::to_string(&candidate_spaces)
                                    .map_err(|_| invalid(ValidationReason::InvalidState))?;
                                sqlx::query_as::<_, ProviderAttachmentsRow>(
                                    "SELECT * FROM provider_attachments \
                                     WHERE resource_id=$1 \
                                       AND target_space IN (SELECT value FROM json_each($2)) \
                                       AND state='approved' \
                                       AND resource_epoch=$3 \
                                       AND (($4 IS NULL AND credential_epoch IS NULL) OR credential_epoch=$4) \
                                       AND (expires_at IS NULL OR expires_at>$5) \
                                       AND ((target_kind='personal' AND target_owner=$6) OR target_kind IN ('space','project')) \
                                     ORDER BY target_space, target_kind, target_project \
                                     LIMIT $7",
                                )
                                .bind(&resource.id)
                                .bind(&encoded)
                                .bind(resource.consent_epoch)
                                .bind(credential_epoch)
                                .bind(now)
                                .bind(auth.principal().as_str())
                                .bind(max_rows)
                                .fetch_all(&mut **conn)
                                .await
                                .map_err(crate::error::database_not_committed)?
                            }
                            Transaction::Postgres(conn) => {
                                sqlx::query_as::<_, ProviderAttachmentsRow>(
                                    "SELECT * FROM v1_control.provider_attachments \
                                     WHERE resource_id=$1 \
                                       AND target_space = ANY($2) \
                                       AND state='approved' \
                                       AND resource_epoch=$3 \
                                       AND (($4::BIGINT IS NULL AND credential_epoch IS NULL) OR credential_epoch=$4) \
                                       AND (expires_at IS NULL OR expires_at>$5) \
                                       AND ((target_kind='personal' AND target_owner=$6) OR target_kind IN ('space','project')) \
                                     ORDER BY target_space, target_kind, target_project \
                                     LIMIT $7",
                                )
                                .bind(&resource.id)
                                .bind(&candidate_spaces)
                                .bind(resource.consent_epoch)
                                .bind(credential_epoch)
                                .bind(now)
                                .bind(auth.principal().as_str())
                                .bind(max_rows)
                                .fetch_all(&mut **conn)
                                .await
                                .map_err(crate::error::database_not_committed)?
                            }
                        }
                    };
                    let mut personal_by_space: BTreeMap<SpaceId, BTreeSet<DocClass>> =
                        BTreeMap::new();
                    let mut space_by_space: BTreeMap<SpaceId, BTreeSet<DocClass>> = BTreeMap::new();
                    let mut projects_by_space: BTreeMap<
                        SpaceId,
                        BTreeMap<FolderId, BTreeSet<DocClass>>,
                    > = BTreeMap::new();
                    for row in attachment_rows {
                        let space_id = SpaceId::parse(&row.target_space)?;
                        let mut classes = parse::<ProviderDisclosure>(&row.disclosure)?.classes;
                        classes.remove(&DocClass::EncryptedNote);
                        if classes.is_empty() {
                            continue;
                        }
                        match row.target_kind.as_str() {
                            "personal" => {
                                personal_by_space.insert(space_id, classes);
                            }
                            "space" => {
                                space_by_space.insert(space_id, classes);
                            }
                            "project" => {
                                if let Some(proj) = row.target_project.as_deref() {
                                    projects_by_space
                                        .entry(space_id)
                                        .or_default()
                                        .insert(FolderId::parse(proj)?, classes);
                                }
                            }
                            _ => {}
                        }
                    }
                    let effective_primary_project = request
                        .primary_project
                        .as_ref()
                        .map(|project| &project.folder_id)
                        .or(primary_grant.project_root.as_ref());
                    let mut ceilings = BTreeMap::new();
                    for (space_id, grant) in auth.spaces() {
                        if auth.is_instance_space(space_id) {
                            continue;
                        }
                        let Some(mut personal_classes) = personal_by_space.remove(space_id) else {
                            continue;
                        };
                        if owner.personal_space_id.as_deref() == Some(space_id.as_str()) {
                            ceilings.insert(
                                space_id.clone(),
                                InAppProviderCeiling {
                                    space_wide: Some(personal_classes),
                                    projects: BTreeMap::new(),
                                },
                            );
                        } else {
                            personal_classes.remove(&DocClass::Profile);
                            if personal_classes.is_empty() {
                                continue;
                            }
                            let space_wide = space_by_space.remove(space_id).and_then(|shared| {
                                let mut inter: BTreeSet<DocClass> =
                                    personal_classes.intersection(&shared).copied().collect();
                                inter.remove(&DocClass::EncryptedNote);
                                inter.remove(&DocClass::Profile);
                                (!inter.is_empty()).then_some(inter)
                            });
                            let mut projects = BTreeMap::new();
                            if let Some(proj_map) = projects_by_space.remove(space_id) {
                                for (proj_id, shared) in proj_map {
                                    if grant
                                        .project_root
                                        .as_ref()
                                        .is_some_and(|root| root != &proj_id)
                                    {
                                        continue;
                                    }
                                    let mut inter: BTreeSet<DocClass> =
                                        personal_classes.intersection(&shared).copied().collect();
                                    inter.remove(&DocClass::EncryptedNote);
                                    inter.remove(&DocClass::Profile);
                                    if !inter.is_empty() {
                                        projects.insert(proj_id, inter);
                                    }
                                }
                            }
                            if *space_id == request.primary_space {
                                // Keep primary_space ceilings aligned with `validate_dispatch`,
                                // which admits only `(primary_space, primary_project)` (never
                                // sibling projects in `primary_space`).
                                if let Some(primary_proj) = effective_primary_project {
                                    projects.retain(|proj_id, _| proj_id == primary_proj);
                                } else {
                                    projects.clear();
                                }
                            }
                            let ceiling = InAppProviderCeiling {
                                space_wide,
                                projects,
                            };
                            if !ceiling.is_empty() {
                                ceilings.insert(space_id.clone(), ceiling);
                            }
                        }
                    }
                    let primary_ceiling = ceilings
                        .get(&request.primary_space)
                        .ok_or_else(|| {
                            DomainError::validation(ValidationReason::ProviderConsentRequired)
                        })?
                        .intersect_classes(&primary_grant.read_classes);
                    let primary_classes = if let Some(project) = effective_primary_project {
                        primary_ceiling.classes_for_project(Some(project))
                    } else if let Some(wide) = &primary_ceiling.space_wide {
                        wide.clone()
                    } else if primary_ceiling.projects.len() == 1 {
                        primary_ceiling
                            .projects
                            .values()
                            .next()
                            .cloned()
                            .unwrap_or_default()
                    } else {
                        BTreeSet::new()
                    };
                    if primary_classes.is_empty() {
                        return Err(
                            DomainError::validation(ValidationReason::ProviderConsentRequired)
                                .into(),
                        );
                    }
                    let scope = InAppProviderScope {
                        provider: request.resource,
                        model: request.model,
                        primary_space: request.primary_space,
                        primary_project: request.primary_project,
                        primary_classes,
                        spaces: ceilings,
                    };
                    auth.for_in_app_provider(scope).map_err(PortError::from)
                },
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
                shared_attachments(tx,&resource,credential_epoch,&catalog.space.id,project,now,true).await?;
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
