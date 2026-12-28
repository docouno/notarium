//! Reusable pre-send checks. These helpers never perform a provider request.
pub(crate) const CALL_RUN_EPOCHS_SQLITE_SQL: &str = "SELECT policy_epochs, participating_spaces, credential_id FROM provider_call_log WHERE run_id=$1 AND (delivery_state<>'settled' OR outcome IS NULL OR outcome<>'not_sent') ORDER BY call_id LIMIT 65";
pub(crate) const CALL_RUN_EPOCHS_POSTGRES_SQL: &str = "SELECT policy_epochs, participating_spaces, credential_id FROM v1_control.provider_call_log WHERE run_id=$1 AND (delivery_state<>'settled' OR outcome IS NULL OR outcome<>'not_sent') ORDER BY call_id LIMIT 65";
use super::{
    ProviderService,
    accounting::BudgetLimit,
    records::*,
    selection::{self, PolicyAdmission},
};
use crate::{
    error::invalid,
    keyring::{EnvelopeAddress, KeyringWitness},
    store::{
        Transaction,
        lease::OperationBudget,
        statements::{read_rows, rows},
        target::*,
    },
};
use http::header::{HeaderMap, HeaderName, HeaderValue};
use notarium_core::{
    DomainError,
    auth::{AuthenticatedCredential, EngineAuthContext, PrincipalKind, Space, SpaceGrant},
    classes::{ClassEgressFence, DocClass, ProviderCurrentContent, ProviderMessage},
    error::{CommitEffect, PortError, ValidationReason},
    ids::*,
    model::FolderRef,
    ports::*,
};
use std::collections::{BTreeMap, BTreeSet};

/// Prior disclosure observed by an `AgentRun` or `Keeper` across its recorded
/// provider calls.
pub(super) struct RunQuerySourceDisclosure {
    pub classes: BTreeSet<DocClass>,
    /// `None` when the run has no prior non-query disclosure rows (clean unlogged run).
    /// `Some(Some(project))` when every prior non-query call was strictly confined to `project`.
    /// `Some(None)` when any prior non-query call had Space-wide, multi-project,
    /// legacy, unparseable, or overflow (>64 rows) disclosure.
    pub confined_project: Option<Option<FolderRef>>,
    /// When `true` (disclosure scan overflow >64 non-query calls or legacy/unparseable
    /// `policy_epochs`), remote query embedding fails closed unconditionally independent
    /// of caller-narrowed `grant.read_classes`.
    pub fail_closed: bool,
}

impl RunQuerySourceDisclosure {
    pub(super) fn allows_embedder(
        &self,
        allowed_classes: &BTreeSet<DocClass>,
        embedder_project_only: Option<&FolderRef>,
    ) -> bool {
        if self.fail_closed {
            return false;
        }
        if !self.classes.is_subset(allowed_classes) {
            return false;
        }
        if let (Some(required_project), Some(confined)) =
            (embedder_project_only, &self.confined_project)
        {
            return confined.as_ref() == Some(required_project);
        }
        true
    }
}

/// Model-authored search queries may reflect any non-encrypted class and scope
/// previously disclosed to the calling run across its recorded provider calls.
/// Require the remote embedding provider to cover every such class and respect
/// project confinement, failing closed unconditionally if any recorded call lacks
/// disclosure data, fails parsing, or exceeds the bounded scan limit. A clean run
/// with zero prior non-query provider calls has no recorded disclosure.
pub(super) async fn required_query_source_disclosure(
    tx: &mut Transaction,
    auth: &EngineAuthContext,
    _grant: &SpaceGrant,
) -> Result<RunQuerySourceDisclosure, PortError> {
    let run = match auth.kind() {
        PrincipalKind::AgentRun(run) | PrincipalKind::Keeper(run) => run,
        _ => {
            return Ok(RunQuerySourceDisclosure {
                classes: BTreeSet::new(),
                confined_project: None,
                fail_closed: false,
            });
        }
    };
    let prior_calls = rows!(
        tx,
        (String, String, Option<String>),
        fetch_all,
        CALL_RUN_EPOCHS_SQLITE_SQL,
        CALL_RUN_EPOCHS_POSTGRES_SQL;
        run.as_str()
    )?;
    Ok(aggregate_logged_disclosure_rows(&prior_calls))
}

fn aggregate_logged_disclosure_rows(
    prior_calls: &[(String, String, Option<String>)],
) -> RunQuerySourceDisclosure {
    let fail_closed = || RunQuerySourceDisclosure {
        classes: BTreeSet::new(),
        confined_project: Some(None),
        fail_closed: true,
    };
    if prior_calls.is_empty() {
        return RunQuerySourceDisclosure {
            classes: BTreeSet::new(),
            confined_project: None,
            fail_closed: false,
        };
    }
    if prior_calls.len() > 64 {
        return fail_closed();
    }
    let mut required = BTreeSet::new();
    let mut confined_project: Option<Option<FolderRef>> = None;
    for (raw_epochs, raw_spaces, credential_id) in prior_calls {
        let Some((classes, call_project_only)) =
            parse_logged_disclosure_row(raw_epochs, raw_spaces, credential_id.as_deref())
        else {
            return fail_closed();
        };
        required.extend(classes);
        confined_project = match (confined_project, call_project_only) {
            (None, next) => Some(next),
            (Some(Some(prev)), Some(next)) if prev == next => Some(Some(prev)),
            _ => Some(None),
        };
    }
    RunQuerySourceDisclosure {
        classes: required,
        confined_project,
        fail_closed: false,
    }
}

type LoggedDisclosureTuple = (
    u8,
    i64,
    i64,
    Option<(String, i64, i64)>,
    BTreeSet<DocClass>,
    Option<FolderRef>,
);

fn parse_logged_disclosure_row(
    raw_epochs: &str,
    raw_spaces: &str,
    column_credential_id: Option<&str>,
) -> Option<(BTreeSet<DocClass>, Option<FolderRef>)> {
    let (version, res_consent, res_runtime, credential, classes, project_only): LoggedDisclosureTuple =
        serde_json::from_str(raw_epochs).ok()?;
    if version != 2 || res_consent <= 0 || res_runtime <= 0 {
        return None;
    }
    // Provider calls logged with a non-null `run_id` always disclose at least
    // one non-encrypted class; an empty set or `EncryptedNote` is corrupt.
    if classes.is_empty() || classes.contains(&DocClass::EncryptedNote) {
        return None;
    }
    let epochs_cred = match &credential {
        Some((cred_id, cred_consent, cred_runtime)) => {
            if notarium_core::ids::CredentialId::parse_v1(cred_id).is_err()
                || *cred_consent <= 0
                || *cred_runtime <= 0
            {
                return None;
            }
            Some(cred_id.as_str())
        }
        None => None,
    };
    if epochs_cred != column_credential_id {
        return None;
    }
    let spaces: Vec<SpaceId> = serde_json::from_str(raw_spaces).ok()?;
    if spaces.is_empty() || spaces.len() > notarium_core::ports::MAX_PROVIDER_SOURCE_SPACES {
        return None;
    }
    let mut seen_spaces = BTreeSet::new();
    if !spaces.iter().all(|id| seen_spaces.insert(id)) {
        return None;
    }
    if let Some(folder) = &project_only
        && (spaces.len() != 1 || spaces[0] != folder.space_id)
    {
        return None;
    }
    Some((classes, project_only))
}

pub(super) struct Snapshot {
    pub resource: ProviderResourcesRow,
    pub credential: Option<CredentialsRow>,
    pub model: Option<ProviderModelSpec>,
}
pub(super) struct HeaderMaterial {
    pub headers: HeaderMap,
    pub witnesses: Vec<KeyringWitness>,
}
pub(super) struct Validated {
    pub auth: EngineAuthContext,
    pub selectors: Vec<VersionedSelector>,
    pub spaces: Vec<SpaceId>,
    pub disclosed_classes: BTreeSet<DocClass>,
    pub disclosed_project_only: Option<FolderRef>,
    pub expires_at_ms: Option<i64>,
}
pub(super) struct DispatchAuthority<'a> {
    pub snapshot: &'a Snapshot,
    pub ctx: &'a AccountContext,
    pub primary: Option<&'a CatalogSpace>,
    pub project: Option<&'a FolderRef>,
    pub parts: &'a [ProviderMessage],
    pub embedding_inputs: &'a [EmbeddingInput],
    pub selection: Option<&'a EmbeddingSelection>,
    pub current: &'a [ProviderCurrentContent],
    pub verified_spaces: &'a [Space],
    pub keeper: Option<&'a crate::service::schedules::PrecheckedKeeper>,
    pub allow_search_indexing: bool,
}
impl Snapshot {
    pub fn budgets(
        &self,
        config: &super::ProviderConfig,
        spaces: &[SpaceId],
    ) -> Result<Vec<BudgetLimit>, PortError> {
        let mut budgets = vec![BudgetLimit {
            kind: "resource",
            owner: self.resource.id.clone(),
            limits: stored_limits(self.resource.rpm, self.resource.tpm)?,
        }];
        if let Some(credential) = &self.credential {
            budgets.push(BudgetLimit {
                kind: "credential",
                owner: credential.id.clone(),
                limits: stored_limits(credential.rpm, credential.tpm)?,
            });
        }
        for space in spaces {
            budgets.push(BudgetLimit {
                kind: "space",
                owner: space.to_string(),
                limits: config
                    .space_limits
                    .get(space)
                    .copied()
                    .unwrap_or(config.default_space_limits),
            });
        }
        Ok(budgets)
    }
    pub fn epochs(
        &self,
        disclosed_classes: &BTreeSet<DocClass>,
        disclosed_project_only: Option<&FolderRef>,
    ) -> Result<String, PortError> {
        json(&(
            2_u8,
            self.resource.consent_epoch,
            self.resource.runtime_epoch,
            self.credential
                .as_ref()
                .map(|value| (&value.id, value.consent_epoch, value.runtime_epoch)),
            disclosed_classes,
            disclosed_project_only,
        ))
    }
}
impl ProviderService {
    /// Reading ciphertext/configuration is internal preparation only. It grants
    /// no authority to decrypt, reserve or send; fresh validation follows.
    pub(super) async fn snapshot(
        &self,
        budget: &OperationBudget,
        id: &ProviderResourceId,
        model_id: Option<&ModelProfileId>,
    ) -> Result<Snapshot, PortError> {
        budget.run(async {
            let resource=read_rows!(&self.control.store.backend,ProviderResourcesRow,fetch_optional,"SELECT * FROM provider_resources WHERE id=$1","SELECT * FROM v1_control.provider_resources WHERE id=$1";id.as_str())?.ok_or_else(selection::unavailable)?;
            let credential=if let Some(id)=&resource.credential_id {Some(read_rows!(&self.control.store.backend,CredentialsRow,fetch_optional,"SELECT * FROM credentials WHERE id=$1 AND kind='provider-header-v1'","SELECT * FROM v1_control.credentials WHERE id=$1 AND kind='provider-header-v1'";id)?.ok_or_else(selection::unavailable)?)} else {None};
            let model=if let Some(id)=model_id {Some(model_info(&read_rows!(&self.control.store.backend,ProviderModelsRow,fetch_optional,"SELECT * FROM provider_models WHERE resource_id=$1 AND model_id=$2","SELECT * FROM v1_control.provider_models WHERE resource_id=$1 AND model_id=$2";&resource.id,id.as_str())?.ok_or_else(selection::unavailable)?)?.model)} else {None};
            timeout(&resource)?;wire(&resource.wire)?;
            Ok(Snapshot{resource,credential,model})
        },CommitEffect::NotCommitted).await
    }
    /// Lock every user first, then resource/credential, then ordered Space rows.
    /// Sender and credential owner disable/revocation must both fence this call.
    pub(super) async fn validate_dispatch(
        &self,
        tx: &mut Transaction,
        authority: DispatchAuthority<'_>,
    ) -> Result<Validated, PortError> {
        let DispatchAuthority {
            snapshot,
            ctx,
            primary,
            project,
            parts,
            embedding_inputs,
            selection,
            current,
            verified_spaces,
            keeper,
            allow_search_indexing,
        } = authority;
        let users = rows!(tx,UsersRow,fetch_all,"SELECT * FROM users WHERE user_id IN ($1,$2) ORDER BY user_id","SELECT * FROM v1_control.users WHERE user_id IN ($1,$2) ORDER BY user_id FOR UPDATE";ctx.auth().principal().as_str(),&snapshot.resource.owner_id)?;
        let owner_user = users
            .iter()
            .find(|user| user.user_id == snapshot.resource.owner_id && user.disabled_at.is_none())
            .ok_or_else(selection::unavailable)?;
        let auth = if allow_search_indexing {
            self.control
                .revalidate_for_search_indexing(tx, ctx.auth(), keeper)
                .await?
        } else {
            let mut target_spaces: Vec<SpaceId> = Vec::new();
            let mut push_space = |space: &notarium_core::auth::Space| {
                if space.kind != notarium_core::auth::SpaceKind::Instance
                    && !target_spaces.contains(&space.id)
                {
                    target_spaces.push(space.id.clone());
                }
            };
            if let Some(primary) = primary {
                push_space(&primary.space);
            }
            for item in current {
                if let Some(space) = item.space() {
                    push_space(space);
                }
            }
            for space in verified_spaces {
                push_space(space);
            }
            let scope = if target_spaces.is_empty() {
                selection::ProviderRevalidationScope::PrimaryOnly
            } else {
                selection::ProviderRevalidationScope::Spaces(&target_spaces)
            };
            self.control
                .revalidate_with_keeper_scope(tx, ctx.auth(), keeper, scope)
                .await?
        };
        if auth.is_proposal_read() {
            return Err(DomainError::AccessDenied.into());
        }
        if auth.in_app_provider().is_some() && (primary.is_none() || embedding_inputs.is_empty()) {
            return Err(DomainError::AccessDenied.into());
        }
        let indexing_project = match (auth.kind(), auth.credential()) {
            (
                PrincipalKind::SearchIndexing,
                Some(AuthenticatedCredential::SearchIndexing { space, provider }),
            ) => {
                if !allow_search_indexing
                    || provider.as_str() != snapshot.resource.id
                    || primary.is_none_or(|primary| &primary.space.id != space)
                    || embedding_inputs.is_empty()
                    || embedding_inputs
                        .iter()
                        .any(|input| !matches!(input, EmbeddingInput::Part(_)))
                {
                    return Err(DomainError::AccessDenied.into());
                }
                project
            }
            (PrincipalKind::SearchIndexing, _)
            | (_, Some(AuthenticatedCredential::SearchIndexing { .. })) => {
                return Err(DomainError::AccessDenied.into());
            }
            _ => None,
        };
        let resource = resource(tx, &snapshot.resource.id).await?;
        if resource.owner_id != snapshot.resource.owner_id
            || resource.runtime_epoch != snapshot.resource.runtime_epoch
            || resource.consent_epoch != snapshot.resource.consent_epoch
            || resource.credential_id != snapshot.resource.credential_id
            || resource.disabled_at.is_some()
        {
            return Err(selection::unavailable());
        }
        let (credential_epoch, credential_version) = if let Some(expected) = &snapshot.credential {
            let credential = credential(tx, &expected.id).await?;
            if credential.owner_id != resource.owner_id
                || credential.runtime_epoch != expected.runtime_epoch
                || credential.consent_epoch != expected.consent_epoch
                || credential.disabled_at.is_some()
            {
                return Err(selection::unavailable());
            }
            (Some(credential.consent_epoch), credential.revision as u64)
        } else {
            if resource.credential_id.is_some() {
                return Err(selection::unavailable());
            }
            (None, 0)
        };
        if let Some(expected) = &snapshot.model {
            let model = model_info(&model(tx, &resource.id, expected.id.as_str()).await?)?.model;
            if &model != expected {
                return Err(selection::unavailable());
            }
        }
        let mut spaces: BTreeMap<SpaceId, Space> = BTreeMap::new();
        let mut instance_space: Option<Space> = None;
        if let Some(primary) = primary {
            if primary.space.kind == notarium_core::auth::SpaceKind::Instance {
                return Err(DomainError::AccessDenied.into());
            }
            spaces.insert(primary.space.id.clone(), primary.space.clone());
        }
        if current.len() > MAX_PROVIDER_ORIGINS || parts.len() > MAX_PROVIDER_ORIGINS {
            return Err(invalid(ValidationReason::InvalidLimit));
        }
        let mut register_space = |space: &Space| -> Result<(), PortError> {
            if space.kind == notarium_core::auth::SpaceKind::Instance {
                if primary.is_none() || !auth.is_instance_space(&space.id) {
                    return Err(DomainError::AccessDenied.into());
                }
                if let Some(prev) = &instance_space
                    && prev != space
                {
                    return Err(invalid(ValidationReason::SourceMismatch));
                }
                instance_space = Some(space.clone());
            } else if let Some(old) = spaces.insert(space.id.clone(), space.clone())
                && old != *space
            {
                return Err(invalid(ValidationReason::SourceMismatch));
            }
            Ok(())
        };
        let mut metadata = BTreeMap::new();
        for item in current {
            let origin = json(&item.origin())?;
            if metadata.insert(origin, item).is_some() {
                return Err(invalid(ValidationReason::SourceMismatch));
            }
            if let Some(space) = item.space() {
                if space.kind == notarium_core::auth::SpaceKind::Instance
                    && (matches!(item, ProviderCurrentContent::Chat { .. })
                        || matches!(
                            item,
                            ProviderCurrentContent::Note(meta) if meta.class() != DocClass::Skill
                        ))
                {
                    return Err(DomainError::AccessDenied.into());
                }
                register_space(space)?;
            }
        }
        for space in verified_spaces {
            register_space(space)?;
        }
        if spaces.len() > MAX_PROVIDER_SOURCE_SPACES {
            return Err(invalid(ValidationReason::InvalidLimit));
        }
        if primary.is_none()
            && (!parts.is_empty()
                || !spaces.is_empty()
                || project.is_some()
                || snapshot.model.is_some())
        {
            return Err(invalid(ValidationReason::ScopeMismatch));
        }
        if primary.is_none() {
            auth.authorize_human_management()?;
            super::super::authority::require_unpinned_human(&auth)?;
            if auth.principal().as_str() != resource.owner_id {
                return Err(DomainError::ResourceNotFound.into());
            }
        }
        let mut policies: BTreeMap<SpaceId, PolicyAdmission> = BTreeMap::new();
        let now = self.control.clock.now_ms()?;
        for space in spaces.values() {
            let target_project = if primary.is_some_and(|p| p.space.id == space.id) {
                project.filter(|p| p.space_id == space.id)
            } else {
                None
            };
            let admitted = selection::policy(
                tx,
                &auth,
                &resource,
                credential_epoch,
                space,
                target_project,
                now,
                true,
            )
            .await?;
            policies.insert(space.id.clone(), admitted);
        }
        if auth.in_app_provider().is_some()
            && snapshot
                .model
                .as_ref()
                .is_some_and(|model| model.kind == ProviderModelKind::Completion)
        {
            return Err(DomainError::AccessDenied.into());
        }
        let mut cached_query_disclosure: Option<RunQuerySourceDisclosure> = None;
        for input in embedding_inputs {
            let EmbeddingInput::Query(query) = input else {
                continue;
            };
            let primary = primary.ok_or_else(selection::unavailable)?;
            auth.authorize_remote_embedding_query(&primary.space.id)?;
            let grant = auth
                .spaces()
                .get(&primary.space.id)
                .ok_or_else(selection::unavailable)?;
            let admitted = policies
                .get(&primary.space.id)
                .ok_or_else(selection::unavailable)?;
            if admitted
                .project_only
                .as_ref()
                .is_some_and(|required| query.project_scope.as_ref() != Some(required))
            {
                return Err(DomainError::AccessDenied.into());
            }
            let source_disclosure = match &cached_query_disclosure {
                Some(cached) => cached,
                None => {
                    let loaded = required_query_source_disclosure(tx, &auth, grant).await?;
                    cached_query_disclosure.insert(loaded)
                }
            };
            let caller_query_classes = auth.readable_classes_for_project(
                &primary.space.id,
                query.project_scope.as_ref().map(|p| &p.folder_id),
            );
            if !query.classes.iter().all(|class| {
                admitted.policy.allowed_classes.contains(class)
                    && caller_query_classes.contains(class)
            }) || !source_disclosure.allows_embedder(
                &admitted.policy.allowed_classes,
                admitted.project_only.as_ref(),
            ) {
                return Err(invalid(ValidationReason::ClassEgressForbidden));
            }
        }
        let policy_for_space = |space: Option<&Space>| -> Result<&PolicyAdmission, PortError> {
            let space_id = match space {
                Some(space) if space.kind != notarium_core::auth::SpaceKind::Instance => &space.id,
                _ => &primary.ok_or_else(selection::unavailable)?.space.id,
            };
            policies.get(space_id).ok_or_else(selection::unavailable)
        };
        let mut used = BTreeSet::new();
        let mut seen_scope_ptrs = std::collections::HashSet::new();
        let mut verified_scope_pairs = std::collections::HashSet::new();
        let mut chat_scopes = Vec::new();
        let mut present_skill_docs: std::collections::HashSet<(
            &notarium_core::model::NoteRef,
            &RevisionId,
        )> = std::collections::HashSet::new();
        let mut present_system_abilities: std::collections::HashSet<(&str, &RevisionId)> =
            std::collections::HashSet::new();
        for part in parts {
            let origin = json(&part.origin())?;
            used.insert(origin.clone());
            let metadata = metadata
                .get(&origin)
                .ok_or_else(|| invalid(ValidationReason::SourceMismatch))?;
            let admitted = policy_for_space(metadata.space())?;
            if admitted
                .project_only
                .as_ref()
                .or(indexing_project)
                .is_some_and(|proj| !part.in_project(proj) || !metadata.in_project(proj))
            {
                return Err(DomainError::AccessDenied.into());
            }
            ClassEgressFence::revalidate_memoized(
                part,
                &auth,
                &admitted.policy,
                metadata,
                &mut verified_scope_pairs,
            )?;
            match (part, metadata) {
                (ProviderMessage::Document(_), ProviderCurrentContent::Note(meta))
                    if meta.class() == DocClass::Skill =>
                {
                    present_skill_docs.insert((meta.reference(), meta.revision()));
                }
                (
                    ProviderMessage::SystemAbility(_),
                    ProviderCurrentContent::SystemAbility {
                        ability, revision, ..
                    },
                ) => {
                    present_system_abilities.insert((ability.as_str(), revision));
                }
                _ => {}
            }
            if let Some(scope) = metadata.egress_scope_arc()
                && seen_scope_ptrs.insert(std::sync::Arc::as_ptr(scope) as usize)
            {
                chat_scopes.push(scope.as_ref());
            }
        }
        if !chat_scopes.is_empty() {
            let primary_space = &primary.ok_or_else(selection::unavailable)?.space;
            let primary_policy = policies
                .get(&primary_space.id)
                .ok_or_else(selection::unavailable)?;
            let lookup_space = |space_id: &SpaceId| -> Result<&Space, PortError> {
                if let Some(inst) = &instance_space
                    && &inst.id == space_id
                {
                    return Ok(inst);
                }
                spaces
                    .get(space_id)
                    .ok_or_else(|| invalid(ValidationReason::SourceMismatch))
            };

            // Union witnesses across all distinct chat branch anchors so each
            // unique witness is policy-checked once (`O(W_unique)`) under the
            // Control write lock rather than `O(K * W)`.
            let mut any_system_ability = false;
            let mut union_notes = BTreeSet::new();
            let mut union_note_buckets = BTreeSet::new();
            let mut union_folders = BTreeSet::new();
            let mut union_folder_buckets = BTreeSet::new();
            let mut union_space_wide = BTreeSet::new();
            let mut union_skill_spaces = BTreeSet::new();
            for scope in chat_scopes {
                any_system_ability |= scope.system_ability;
                union_notes.extend(scope.notes.iter());
                union_note_buckets.extend(scope.note_buckets.iter());
                union_folders.extend(scope.folders.iter());
                union_folder_buckets.extend(scope.folder_buckets.iter());
                union_space_wide.extend(scope.space_metadata.iter());
                union_space_wide.extend(scope.space_projects.iter());
                union_skill_spaces.extend(scope.skill_spaces.iter());
            }
            if any_system_ability {
                ClassEgressFence::validate_system_ability(&auth, &primary_policy.policy)?;
            }
            for witness in union_notes {
                let space = lookup_space(&witness.reference.space_id)?;
                let admitted = policy_for_space(Some(space))?;
                if space.kind != notarium_core::auth::SpaceKind::Instance
                    && admitted
                        .project_only
                        .as_ref()
                        .is_some_and(|proj| !witness.matches_project(proj))
                {
                    return Err(DomainError::AccessDenied.into());
                }
                ClassEgressFence::validate_note_witness(&auth, space, witness, &admitted.policy)?;
            }
            for bucket in union_note_buckets {
                let space = lookup_space(&bucket.space_id)?;
                let admitted = policy_for_space(Some(space))?;
                if space.kind != notarium_core::auth::SpaceKind::Instance
                    && admitted
                        .project_only
                        .as_ref()
                        .is_some_and(|proj| !bucket.matches_project(proj))
                {
                    return Err(DomainError::AccessDenied.into());
                }
                ClassEgressFence::validate_note_bucket_witness(
                    &auth,
                    space,
                    bucket,
                    &admitted.policy,
                )?;
            }
            for witness in union_folders {
                let space = lookup_space(&witness.reference.space_id)?;
                let admitted = policy_for_space(Some(space))?;
                if space.kind != notarium_core::auth::SpaceKind::Instance
                    && admitted
                        .project_only
                        .as_ref()
                        .is_some_and(|proj| !witness.matches_project(proj))
                {
                    return Err(DomainError::AccessDenied.into());
                }
                ClassEgressFence::validate_folder_witness(&auth, space, witness, &admitted.policy)?;
            }
            for bucket in union_folder_buckets {
                let space = lookup_space(&bucket.space_id)?;
                let admitted = policy_for_space(Some(space))?;
                if space.kind != notarium_core::auth::SpaceKind::Instance
                    && admitted
                        .project_only
                        .as_ref()
                        .is_some_and(|proj| !bucket.matches_project(proj))
                {
                    return Err(DomainError::AccessDenied.into());
                }
                ClassEgressFence::validate_folder_bucket_witness(
                    &auth,
                    space,
                    bucket,
                    &admitted.policy,
                )?;
            }
            for space_id in union_space_wide {
                let space = lookup_space(space_id)?;
                let admitted = policy_for_space(Some(space))?;
                if space.kind != notarium_core::auth::SpaceKind::Instance
                    && admitted.project_only.is_some()
                {
                    return Err(DomainError::AccessDenied.into());
                }
                ClassEgressFence::validate_space_wide_witness(&auth, space, &admitted.policy)?;
            }
            for space_id in union_skill_spaces {
                let space = lookup_space(space_id)?;
                let admitted = policy_for_space(Some(space))?;
                if space.kind != notarium_core::auth::SpaceKind::Instance
                    && admitted.project_only.is_some()
                {
                    return Err(DomainError::AccessDenied.into());
                }
                ClassEgressFence::validate_skill_space_witness(&auth, space, &admitted.policy)?;
            }
        }
        if used.len() != metadata.len() {
            return Err(invalid(ValidationReason::SourceMismatch));
        }
        // Query-only embeddings carry no instructions. The credential recheck above
        // validates the approved packages under the primary Space's egress lease.
        let query_only = !embedding_inputs.is_empty()
            && embedding_inputs
                .iter()
                .all(|input| matches!(input, EmbeddingInput::Query(_)));
        if let Some(keeper) = keeper.filter(|_| !query_only) {
            for approved in keeper.approved() {
                let present = match &approved.identity {
                    AbilityIdentity::Note { note } => {
                        present_skill_docs.contains(&(note, &approved.revision))
                    }
                    AbilityIdentity::System { name } => {
                        present_system_abilities.contains(&(name.as_str(), &approved.revision))
                    }
                };
                if !present {
                    return Err(invalid(ValidationReason::SourceMismatch));
                }
            }
        }
        let mut selectors = auth.selectors_for_revocation(
            spaces
                .keys()
                .chain(instance_space.as_ref().map(|space| &space.id)),
        )?;
        if let Some(EmbeddingSelection::SearchDefault {
            project: selected_project,
        }) = selection
        {
            let space = &primary.ok_or_else(selection::unavailable)?.space;
            let personal_owner = (space.kind == notarium_core::auth::SpaceKind::Personal)
                .then(|| auth.principal().as_str());
            let selected = selection::search_default(tx, space, personal_owner, now).await?;
            if selected.as_ref().is_none_or(|model| {
                model.provider.as_str() != resource.id || &model.project != selected_project
            }) {
                return Err(invalid(ValidationReason::NotReady));
            }
            selectors.push(VersionedSelector::new(
                RevocationSelector::SearchEmbeddingDefault(space.id.clone()),
                auth.space_revision(&space.id),
            ));
        }
        let revocation_scope = ProviderRevocationScope {
            owner: PrincipalId::parse(&resource.owner_id)?,
            owner_version: owner_user.auth_version as u64,
            resource_version: resource.revision as u64,
            credential: snapshot
                .credential
                .as_ref()
                .map(|row| CredentialId::parse_v1(&row.id))
                .transpose()?,
            credential_version,
        };
        selectors.extend(revocation_scope.selectors(&ProviderResourceId::parse_v1(&resource.id)?));
        let expires_at_ms = crate::service::sessions::credential_expiry(
            tx,
            auth.credential().ok_or(DomainError::AuthenticationFailed)?,
        )
        .await?;
        let (disclosed_classes, disclosed_project_only) = if query_only {
            (BTreeSet::new(), None)
        } else {
            let classes: BTreeSet<DocClass> = policies
                .values()
                .flat_map(|policy| policy.policy.allowed_classes.iter().copied())
                .filter(|class| *class != DocClass::EncryptedNote)
                .collect();
            let mut projects = policies.values().map(|policy| policy.project_only.as_ref());
            let project_only = match projects.next().flatten() {
                Some(first) if projects.all(|next| next == Some(first)) => Some(first.clone()),
                _ => None,
            };
            (classes, project_only)
        };
        let expires_at_ms = policies
            .values()
            .filter_map(|policy| policy.expires_at_ms)
            .chain(expires_at_ms)
            .min();
        Ok(Validated {
            auth,
            selectors: selectors.into_iter().collect(),
            spaces: spaces.into_keys().collect(),
            disclosed_classes,
            disclosed_project_only,
            expires_at_ms,
        })
    }
    /// Called only after consent validation and durable intent reservation.
    pub(super) async fn headers(
        &self,
        budget: &OperationBudget,
        request: &RequestId,
        snapshot: &Snapshot,
    ) -> Result<HeaderMaterial, PortError> {
        let encrypted: BTreeMap<String, String> = parse_closed(&snapshot.resource.headers)?;
        if encrypted.len() > 16 {
            return Err(invalid(ValidationReason::InvalidLimit));
        }
        let id = ProviderResourceId::parse_v1(&snapshot.resource.id)?;
        let mut names = Vec::with_capacity(encrypted.len());
        let mut batch = Vec::with_capacity(encrypted.len() + 1);
        for (name, ciphertext) in encrypted {
            let normalized = header(&name)?;
            if normalized != name {
                return Err(invalid(ValidationReason::InvalidState));
            }
            batch.push((EnvelopeAddress::resource_header(&id, &name)?, ciphertext));
            names.push(name);
        }
        let credential_inject = if let Some(credential) = &snapshot.credential {
            let mut inject: CredentialInjection = parse_closed(&credential.injection)?;
            injection(&mut inject)?;
            batch.push((
                EnvelopeAddress::credential(&CredentialId::parse_v1(&credential.id)?),
                credential.secret.clone(),
            ));
            Some(inject)
        } else {
            None
        };
        let mut opened = self
            .keyring
            .open_verified_many(budget.context(request.clone()), batch)
            .await?
            .into_iter();
        let mut headers = HeaderMap::new();
        let mut witnesses = Vec::with_capacity(names.len() + 1);
        let mut bytes = 0usize;
        for name in names {
            let (value, witness) = opened
                .next()
                .ok_or_else(|| invalid(ValidationReason::InvalidState))?;
            put_header(&mut headers, &name, value.expose(), &mut bytes)?;
            witnesses.push(witness);
        }
        if let Some(inject) = credential_inject {
            let (value, witness) = opened
                .next()
                .ok_or_else(|| invalid(ValidationReason::InvalidState))?;
            let value = format!("{}{}", inject.prefix, value.expose());
            put_header(&mut headers, &inject.header, &value, &mut bytes)?;
            witnesses.push(witness);
        }
        Ok(HeaderMaterial { headers, witnesses })
    }
}
fn put_header(
    headers: &mut HeaderMap,
    name: &str,
    value: &str,
    bytes: &mut usize,
) -> Result<(), PortError> {
    if value.is_empty() || value.len() > 16 * 1024 || HeaderValue::from_str(value).is_err() {
        return Err(invalid(ValidationReason::InvalidQuery));
    }
    *bytes = bytes
        .checked_add(name.len() + value.len() + 4)
        .ok_or_else(|| invalid(ValidationReason::InvalidLimit))?;
    if *bytes > 15 * 1024 || headers.contains_key(name) {
        return Err(invalid(ValidationReason::InvalidLimit));
    }
    let name = HeaderName::from_bytes(name.as_bytes())
        .map_err(|_| invalid(ValidationReason::InvalidQuery))?;
    let mut value =
        HeaderValue::from_str(value).map_err(|_| invalid(ValidationReason::InvalidQuery))?;
    value.set_sensitive(true);
    headers.insert(name, value);
    Ok(())
}

#[cfg(test)]
mod disclosure_tests {
    use super::*;

    #[test]
    fn fail_closed_disclosure_never_admits_embedder_even_for_all_classes() {
        let disclosure = RunQuerySourceDisclosure {
            classes: BTreeSet::new(),
            confined_project: Some(None),
            fail_closed: true,
        };
        assert!(
            !disclosure.allows_embedder(&DocClass::all(), None),
            "overflow/unparseable disclosure must fail closed unconditionally"
        );
    }

    #[test]
    fn parse_logged_disclosure_requires_exact_v2_six_element_envelope() {
        let space_a = SpaceId::from_bytes([0x11; 16]);
        let space_b = SpaceId::from_bytes([0x33; 16]);
        let spaces_a = serde_json::json!([space_a]).to_string();
        let spaces_ab = serde_json::json!([space_a, space_b]).to_string();
        let cred_v1 = "crd_01010101010101010101010101010101";
        let project = FolderRef {
            space_id: space_a.clone(),
            folder_id: FolderId::from_bytes([0x22; 16]),
        };
        let valid_unconfined = serde_json::json!([2, 1, 2, null, ["user-doc"], null]).to_string();
        let parsed = parse_logged_disclosure_row(&valid_unconfined, &spaces_a, None)
            .expect("valid v2 6-element unconfined envelope must parse");
        assert_eq!(parsed.0, BTreeSet::from([DocClass::UserDoc]));
        assert_eq!(parsed.1, None);

        let valid_confined = serde_json::json!([
            2,
            1,
            2,
            [cred_v1, 3, 4],
            ["user-doc", "agent-memory"],
            project
        ])
        .to_string();
        let parsed = parse_logged_disclosure_row(&valid_confined, &spaces_a, Some(cred_v1))
            .expect("valid v2 6-element confined envelope must parse");
        assert_eq!(
            parsed.0,
            BTreeSet::from([DocClass::UserDoc, DocClass::AgentMemory])
        );
        assert_eq!(parsed.1, Some(project.clone()));
        let ok_disclosure = aggregate_logged_disclosure_rows(&[(
            valid_confined.clone(),
            spaces_a.clone(),
            Some(cred_v1.to_owned()),
        )]);
        assert!(!ok_disclosure.fail_closed);
        assert!(ok_disclosure.allows_embedder(
            &BTreeSet::from([DocClass::UserDoc, DocClass::AgentMemory]),
            Some(&project)
        ));

        // Empty classes and EncryptedNote rows with a run_id must fail closed
        // through aggregation (refusing even all-classes embedders).
        for bad_classes_epochs in [
            serde_json::json!([2, 1, 2, null, [], null]).to_string(),
            serde_json::json!([2, 1, 2, null, ["user-doc", "encrypted-note"], null]).to_string(),
        ] {
            let dis = aggregate_logged_disclosure_rows(&[(
                bad_classes_epochs.clone(),
                spaces_a.clone(),
                None,
            )]);
            assert!(
                dis.fail_closed && !dis.allows_embedder(&DocClass::all(), None),
                "corrupt classes row must fail closed: {bad_classes_epochs}"
            );
        }

        // Cross-column contradictions must fail closed:
        // - multi-space participating_spaces with single-project project_only
        // - single-space mismatch ([space_b]) for project in space_a
        // - duplicate spaces ([space_a, space_a])
        // - participating_spaces exceeding MAX_PROVIDER_SOURCE_SPACES (65 distinct spaces)
        // - empty participating_spaces
        // - credential_id column disagreeing with policy_epochs
        let spaces_b = serde_json::json!([space_b]).to_string();
        let spaces_dup = serde_json::json!([space_a, space_a]).to_string();
        let spaces_too_many = serde_json::json!(
            (0..=MAX_PROVIDER_SOURCE_SPACES)
                .map(|i| SpaceId::from_bytes([u8::try_from(i + 1).unwrap(); 16]))
                .collect::<Vec<_>>()
        )
        .to_string();
        for (epochs, spaces, cred_col) in [
            (valid_confined.clone(), spaces_ab.clone(), Some(cred_v1)),
            (valid_confined.clone(), spaces_b, Some(cred_v1)),
            (valid_unconfined.clone(), spaces_dup, None),
            (valid_unconfined.clone(), spaces_too_many, None),
            (valid_unconfined.clone(), "[]".to_owned(), None),
            (valid_confined.clone(), spaces_a.clone(), None),
            (valid_unconfined.clone(), spaces_a.clone(), Some(cred_v1)),
            (
                valid_confined.clone(),
                spaces_a.clone(),
                Some("crd_02020202020202020202020202020202"),
            ),
        ] {
            let dis = aggregate_logged_disclosure_rows(&[(
                epochs.clone(),
                spaces.clone(),
                cred_col.map(str::to_owned),
            )]);
            assert!(
                dis.fail_closed && !dis.allows_embedder(&DocClass::all(), Some(&project)),
                "contradictory call log row must fail closed: epochs={epochs} spaces={spaces} cred={cred_col:?}"
            );
        }

        for (malformed, cred_col) in [
            (
                serde_json::json!([2, 1, 2, null, ["user-doc"]]).to_string(),
                None,
            ),
            (
                serde_json::json!([2, 1, 2, null, ["user-doc"], null, "extra"]).to_string(),
                None,
            ),
            (
                serde_json::json!([2, 1, 2, 3, ["user-doc"], null]).to_string(),
                None,
            ),
            (
                serde_json::json!([2, 0, 2, null, ["user-doc"], null]).to_string(),
                None,
            ),
            (
                serde_json::json!([2, -1, 2, null, ["user-doc"], null]).to_string(),
                None,
            ),
            (
                serde_json::json!([2, 1, 0, null, ["user-doc"], null]).to_string(),
                None,
            ),
            (
                serde_json::json!([2, 1, -2, null, ["user-doc"], null]).to_string(),
                None,
            ),
            (
                serde_json::json!([2, 1, 2, ["", 3, 4], ["user-doc"], null]).to_string(),
                Some(""),
            ),
            (
                serde_json::json!([2, 1, 2, ["not-a-cred-id", 3, 4], ["user-doc"], null])
                    .to_string(),
                Some("not-a-cred-id"),
            ),
            // Legacy 12-char and 16-hex credential IDs are rejected (strict v1 only).
            (
                serde_json::json!([2, 1, 2, ["abcdefghijkl", 3, 4], ["user-doc"], null])
                    .to_string(),
                Some("abcdefghijkl"),
            ),
            (
                serde_json::json!([2, 1, 2, ["0123456789abcdef", 3, 4], ["user-doc"], null])
                    .to_string(),
                Some("0123456789abcdef"),
            ),
            (
                serde_json::json!([2, 1, 2, [cred_v1, 0, 4], ["user-doc"], null]).to_string(),
                Some(cred_v1),
            ),
            (
                serde_json::json!([2, 1, 2, [cred_v1, -1, 4], ["user-doc"], null]).to_string(),
                Some(cred_v1),
            ),
            (
                serde_json::json!([2, 1, 2, [cred_v1, 3, 0], ["user-doc"], null]).to_string(),
                Some(cred_v1),
            ),
            (
                serde_json::json!([2, 1, 2, [cred_v1, 3, -4], ["user-doc"], null]).to_string(),
                Some(cred_v1),
            ),
            (
                serde_json::json!([1, 1, 2, null, ["user-doc"], null]).to_string(),
                None,
            ),
            (
                serde_json::json!([3, 1, 2, null, ["user-doc"], null]).to_string(),
                None,
            ),
            (serde_json::json!({"version": 2}).to_string(), None),
            ("not-json".to_owned(), None),
        ] {
            assert!(
                parse_logged_disclosure_row(&malformed, &spaces_a, cred_col).is_none(),
                "malformed policy_epochs must fail closed: {malformed}"
            );
        }
    }
}
