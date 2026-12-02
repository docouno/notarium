//! Reusable pre-send checks. These helpers never perform a provider request.
pub(crate) const CALL_RUN_EPOCHS_SQLITE_SQL: &str = "SELECT policy_epochs FROM provider_call_log WHERE run_id=$1 AND (delivery_state<>'settled' OR outcome IS NULL OR outcome<>'not_sent') ORDER BY call_id LIMIT 65";
pub(crate) const CALL_RUN_EPOCHS_POSTGRES_SQL: &str = "SELECT policy_epochs FROM v1_control.provider_call_log WHERE run_id=$1 AND (delivery_state<>'settled' OR outcome IS NULL OR outcome<>'not_sent') ORDER BY call_id LIMIT 65";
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
    let fail_closed = || RunQuerySourceDisclosure {
        classes: BTreeSet::new(),
        confined_project: Some(None),
        fail_closed: true,
    };
    let prior_calls = rows!(
        tx,
        (String,),
        fetch_all,
        CALL_RUN_EPOCHS_SQLITE_SQL,
        CALL_RUN_EPOCHS_POSTGRES_SQL;
        run.as_str()
    )?;
    if prior_calls.is_empty() {
        return Ok(RunQuerySourceDisclosure {
            classes: BTreeSet::new(),
            confined_project: None,
            fail_closed: false,
        });
    }
    if prior_calls.len() > 64 {
        return Ok(fail_closed());
    }
    let mut required = BTreeSet::new();
    let mut confined_project: Option<Option<FolderRef>> = None;
    for (raw_epochs,) in prior_calls {
        let Some((classes, call_project_only)) = parse_logged_disclosure(&raw_epochs) else {
            return Ok(fail_closed());
        };
        let classes: BTreeSet<DocClass> = classes
            .into_iter()
            .filter(|class| *class != DocClass::EncryptedNote)
            .collect();
        if classes.is_empty() {
            // Query-only embedding calls record empty classes and disclose no
            // new corpus scope to the model.
            continue;
        }
        required.extend(classes);
        confined_project = match (confined_project, call_project_only) {
            (None, next) => Some(next),
            (Some(Some(prev)), Some(next)) if prev == next => Some(Some(prev)),
            _ => Some(None),
        };
    }
    Ok(RunQuerySourceDisclosure {
        classes: required,
        confined_project,
        fail_closed: false,
    })
}

fn parse_logged_disclosure(raw: &str) -> Option<(BTreeSet<DocClass>, Option<FolderRef>)> {
    let value: serde_json::Value = serde_json::from_str(raw).ok()?;
    let array = value.as_array()?;
    if array.first()?.as_u64()? != 2 {
        return None;
    }
    let classes = serde_json::from_value(array.get(4)?.clone()).ok()?;
    let project_only = match array.get(5) {
        Some(value) => serde_json::from_value(value.clone()).ok()?,
        // Entries missing the project-confinement field fail closed as unconfined.
        None => None,
    };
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
    pub secondary_projects: &'a [FolderRef],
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
            secondary_projects,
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
                .revalidate_for_embedding(tx, ctx.auth(), keeper)
                .await?
        } else {
            self.control
                .revalidate_with_keeper(tx, ctx.auth(), keeper)
                .await?
        };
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
        let mut secondary_projects_by_space: BTreeMap<&SpaceId, Vec<&FolderRef>> = BTreeMap::new();
        for sec_project in secondary_projects {
            if !spaces.contains_key(&sec_project.space_id)
                || primary.is_some_and(|primary| primary.space.id == sec_project.space_id)
            {
                return Err(invalid(ValidationReason::SourceMismatch));
            }
            let entry = secondary_projects_by_space
                .entry(&sec_project.space_id)
                .or_default();
            if !entry.contains(&sec_project) {
                entry.push(sec_project);
            }
        }
        let mut space_policies: BTreeMap<SpaceId, PolicyAdmission> = BTreeMap::new();
        let mut project_policies: BTreeMap<(SpaceId, FolderId), PolicyAdmission> = BTreeMap::new();
        let now = self.control.clock.now_ms()?;
        for space in spaces.values() {
            let mut space_projects: Vec<&FolderRef> = Vec::new();
            if primary.is_some_and(|p| p.space.id == space.id)
                && let Some(prim_project) = project.filter(|p| p.space_id == space.id)
            {
                space_projects.push(prim_project);
            }
            if let Some(sec_projects) = secondary_projects_by_space.get(&space.id) {
                for &sec_project in sec_projects {
                    if !space_projects.contains(&sec_project) {
                        space_projects.push(sec_project);
                    }
                }
            }
            match selection::policy(
                tx,
                &auth,
                &resource,
                credential_epoch,
                space,
                None,
                now,
                true,
            )
            .await
            {
                Ok(wide) => {
                    space_policies.insert(space.id.clone(), wide);
                }
                Err(error)
                    if !space_projects.is_empty()
                        && matches!(
                            error,
                            PortError::Domain(
                                DomainError::ResourceNotFound
                                    | DomainError::AccessDenied
                                    | DomainError::Provider {
                                        error: ProviderErrorCode::Unavailable
                                    }
                            )
                        ) => {}
                Err(error) => return Err(error),
            }
            if space.kind != notarium_core::auth::SpaceKind::Personal {
                for &target_project in &space_projects {
                    let admitted = selection::policy(
                        tx,
                        &auth,
                        &resource,
                        credential_epoch,
                        space,
                        Some(target_project),
                        now,
                        true,
                    )
                    .await?;
                    project_policies.insert(
                        (
                            target_project.space_id.clone(),
                            target_project.folder_id.clone(),
                        ),
                        admitted,
                    );
                }
            }
        }
        let primary_policies =
            |primary_id: &SpaceId| -> Vec<(&PolicyAdmission, Option<&FolderRef>)> {
                let mut list = Vec::new();
                if let Some(prim_project) = project.filter(|p| &p.space_id == primary_id)
                    && let Some(admitted) = project_policies.get(&(
                        prim_project.space_id.clone(),
                        prim_project.folder_id.clone(),
                    ))
                {
                    list.push((admitted, Some(prim_project)));
                }
                if let Some(wide) = space_policies.get(primary_id) {
                    list.push((wide, None));
                }
                list
            };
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
            let mut query_candidates: Vec<&PolicyAdmission> = Vec::new();
            if let Some(req_proj) = &query.project_scope
                && req_proj.space_id == primary.space.id
                && let Some(admitted) =
                    project_policies.get(&(req_proj.space_id.clone(), req_proj.folder_id.clone()))
            {
                query_candidates.push(admitted);
            }
            if let Some(wide) = space_policies.get(&primary.space.id) {
                query_candidates.push(wide);
            }
            if query_candidates.is_empty() {
                if !primary_policies(&primary.space.id).is_empty() {
                    return Err(DomainError::AccessDenied.into());
                }
                return Err(selection::unavailable());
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
            let mut any_project_allowed = false;
            let mut admitted_query = false;
            for admitted in query_candidates {
                if admitted
                    .project_only
                    .as_ref()
                    .is_some_and(|required| query.project_scope.as_ref() != Some(required))
                {
                    continue;
                }
                any_project_allowed = true;
                if query.classes.iter().all(|class| {
                    admitted.policy.allowed_classes.contains(class)
                        && caller_query_classes.contains(class)
                }) && source_disclosure.allows_embedder(
                    &admitted.policy.allowed_classes,
                    admitted.project_only.as_ref(),
                ) {
                    admitted_query = true;
                    break;
                }
            }
            if !any_project_allowed {
                return Err(DomainError::AccessDenied.into());
            }
            if !admitted_query {
                return Err(invalid(ValidationReason::ClassEgressForbidden));
            }
        }
        let candidate_policies_for =
            |source: &ProviderCurrentContent,
             part_opt: Option<&ProviderMessage>|
             -> Result<Vec<(&PolicyAdmission, Option<&FolderRef>)>, PortError> {
                let is_instance_or_system = match source.space() {
                    Some(space) => space.kind == notarium_core::auth::SpaceKind::Instance,
                    None => true,
                };
                if is_instance_or_system {
                    let primary_space = &primary.ok_or_else(selection::unavailable)?.space;
                    let candidates = primary_policies(&primary_space.id);
                    if candidates.is_empty() {
                        return Err(selection::unavailable());
                    }
                    return Ok(candidates);
                }
                let space = source.space().expect("non-system space");
                let mut candidates = Vec::new();
                let mut had_project_policy = false;
                if !matches!(
                    source,
                    ProviderCurrentContent::Space { .. }
                        | ProviderCurrentContent::SpaceProjects { .. }
                ) {
                    if primary.is_some_and(|p| p.space.id == space.id)
                        && let Some(prim_proj) = project.filter(|p| p.space_id == space.id)
                        && let Some(admitted) = project_policies
                            .get(&(prim_proj.space_id.clone(), prim_proj.folder_id.clone()))
                    {
                        had_project_policy = true;
                        if admitted.project_only.is_none()
                            || (source.in_project(prim_proj)
                                && part_opt.is_none_or(|part| part.in_project(prim_proj)))
                        {
                            candidates.push((admitted, Some(prim_proj)));
                        }
                    }
                    if let Some(sec_projects) = secondary_projects_by_space.get(&space.id) {
                        for &proj in sec_projects {
                            if let Some(admitted) = project_policies
                                .get(&(proj.space_id.clone(), proj.folder_id.clone()))
                            {
                                had_project_policy = true;
                                if admitted.project_only.is_none()
                                    || (source.in_project(proj)
                                        && part_opt.is_none_or(|part| part.in_project(proj)))
                                {
                                    candidates.push((admitted, Some(proj)));
                                }
                            }
                        }
                    }
                } else {
                    had_project_policy = (primary.is_some_and(|p| p.space.id == space.id)
                        && project.is_some_and(|p| {
                            p.space_id == space.id
                                && project_policies
                                    .contains_key(&(p.space_id.clone(), p.folder_id.clone()))
                        }))
                        || secondary_projects_by_space.contains_key(&space.id);
                }
                if let Some(wide) = space_policies.get(&space.id) {
                    candidates.push((wide, None));
                }
                if candidates.is_empty() {
                    if had_project_policy || secondary_projects_by_space.contains_key(&space.id) {
                        return Err(DomainError::AccessDenied.into());
                    }
                    return Err(selection::unavailable());
                }
                Ok(candidates)
            };
        let mut used = BTreeSet::new();
        let mut seen_scope_ptrs = std::collections::HashSet::new();
        let mut verified_scope_pairs = std::collections::HashSet::new();
        let mut chat_scopes = Vec::new();
        for part in parts {
            let origin = json(&part.origin())?;
            used.insert(origin.clone());
            let metadata = metadata
                .get(&origin)
                .ok_or_else(|| invalid(ValidationReason::SourceMismatch))?;
            let candidates = candidate_policies_for(metadata, Some(part))?;
            let mut last_error: Option<PortError> = None;
            let mut admitted_ok = false;
            for (admitted, _matched_project) in candidates {
                if admitted
                    .project_only
                    .as_ref()
                    .or(indexing_project)
                    .is_some_and(|project| {
                        !part.in_project(project) || !metadata.in_project(project)
                    })
                {
                    last_error = Some(DomainError::AccessDenied.into());
                    continue;
                }
                match ClassEgressFence::revalidate_memoized(
                    part,
                    &auth,
                    &admitted.policy,
                    metadata,
                    &mut verified_scope_pairs,
                ) {
                    Ok(()) => {
                        admitted_ok = true;
                        break;
                    }
                    Err(err) => {
                        last_error = Some(err.into());
                    }
                }
            }
            if !admitted_ok {
                return Err(last_error.unwrap_or_else(selection::unavailable));
            }
            if let Some(scope) = metadata.egress_scope_arc()
                && seen_scope_ptrs.insert(std::sync::Arc::as_ptr(scope) as usize)
            {
                chat_scopes.push(scope.as_ref());
            }
        }
        if !chat_scopes.is_empty() {
            let primary_space = &primary.ok_or_else(selection::unavailable)?.space;
            let primary_candidates = primary_policies(&primary_space.id);
            if primary_candidates.is_empty() {
                return Err(selection::unavailable());
            }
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
            let check_scope_policies = |space: &Space,
                                        allow_project_only: bool,
                                        matches_project: &dyn Fn(&FolderRef) -> bool,
                                        validate: &dyn Fn(
                &PolicyAdmission,
            )
                -> notarium_core::DomainResult<()>|
             -> Result<(), PortError> {
                let mut candidates: Vec<&PolicyAdmission> = Vec::new();
                let mut had_project_policy = false;
                if space.kind == notarium_core::auth::SpaceKind::Instance {
                    candidates.extend(primary_candidates.iter().map(|(admitted, _)| *admitted));
                } else {
                    if space.id == primary_space.id
                        && let Some(prim_proj) = project.filter(|p| p.space_id == space.id)
                        && let Some(admitted) = project_policies
                            .get(&(prim_proj.space_id.clone(), prim_proj.folder_id.clone()))
                    {
                        had_project_policy = true;
                        if allow_project_only
                            && (admitted.project_only.is_none() || matches_project(prim_proj))
                        {
                            candidates.push(admitted);
                        }
                    }
                    if let Some(sec_projects) = secondary_projects_by_space.get(&space.id) {
                        for &proj in sec_projects {
                            if let Some(admitted) = project_policies
                                .get(&(proj.space_id.clone(), proj.folder_id.clone()))
                            {
                                had_project_policy = true;
                                if allow_project_only
                                    && (admitted.project_only.is_none() || matches_project(proj))
                                {
                                    candidates.push(admitted);
                                }
                            }
                        }
                    }
                    if let Some(wide) = space_policies.get(&space.id) {
                        candidates.push(wide);
                    }
                }
                if candidates.is_empty() {
                    if had_project_policy || secondary_projects_by_space.contains_key(&space.id) {
                        return Err(DomainError::AccessDenied.into());
                    }
                    return Err(selection::unavailable());
                }
                let mut last_error: Option<PortError> = None;
                for admitted in candidates {
                    match validate(admitted) {
                        Ok(()) => return Ok(()),
                        Err(err) => last_error = Some(err.into()),
                    }
                }
                Err(last_error.unwrap_or_else(selection::unavailable))
            };

            // Union witnesses across all distinct chat branch anchors so each
            // unique witness is policy-checked once (`O(W_unique)`) under the
            // Control write lock rather than `O(K * W)`.
            let mut any_system_ability = false;
            let mut union_secondary_projects = BTreeSet::new();
            let mut union_notes = BTreeSet::new();
            let mut union_note_buckets = BTreeSet::new();
            let mut union_folders = BTreeSet::new();
            let mut union_folder_buckets = BTreeSet::new();
            let mut union_space_wide = BTreeSet::new();
            let mut union_skill_spaces = BTreeSet::new();
            let mut union_skill_projects = BTreeSet::new();
            for scope in chat_scopes {
                any_system_ability |= scope.system_ability;
                union_secondary_projects.extend(scope.secondary_projects(&primary_space.id));
                union_notes.extend(scope.notes.iter());
                union_note_buckets.extend(scope.note_buckets.iter());
                union_folders.extend(scope.folders.iter());
                union_folder_buckets.extend(scope.folder_buckets.iter());
                union_space_wide.extend(scope.space_metadata.iter());
                union_space_wide.extend(scope.space_projects.iter());
                union_skill_spaces.extend(scope.skill_spaces.iter());
                union_skill_projects.extend(scope.skill_projects.iter());
            }
            for witnessed in union_secondary_projects {
                if !secondary_projects.contains(&witnessed) && Some(&witnessed) != project {
                    return Err(invalid(ValidationReason::SourceMismatch));
                }
            }
            if any_system_ability {
                let mut last_error: Option<PortError> = None;
                let mut ok = false;
                for (admitted, _) in &primary_candidates {
                    match ClassEgressFence::validate_system_ability(&admitted.policy) {
                        Ok(()) => {
                            ok = true;
                            break;
                        }
                        Err(err) => last_error = Some(err.into()),
                    }
                }
                if !ok {
                    return Err(last_error.unwrap_or_else(selection::unavailable));
                }
            }
            for witness in union_notes {
                let space = lookup_space(&witness.reference.space_id)?;
                if space.kind == notarium_core::auth::SpaceKind::Instance
                    && witness.class != DocClass::Skill
                {
                    return Err(DomainError::AccessDenied.into());
                }
                check_scope_policies(
                    space,
                    true,
                    &|proj| witness.matches_project(proj),
                    &|admitted| {
                        ClassEgressFence::validate_scope_class(
                            space,
                            witness.class,
                            &admitted.policy,
                        )
                    },
                )?;
            }
            for bucket in union_note_buckets {
                let space = lookup_space(&bucket.space_id)?;
                if space.kind == notarium_core::auth::SpaceKind::Instance
                    && bucket.class != DocClass::Skill
                {
                    return Err(DomainError::AccessDenied.into());
                }
                check_scope_policies(
                    space,
                    true,
                    &|proj| bucket.matches_project(proj),
                    &|admitted| {
                        ClassEgressFence::validate_scope_class(
                            space,
                            bucket.class,
                            &admitted.policy,
                        )
                    },
                )?;
            }
            for witness in union_folders {
                let space = lookup_space(&witness.reference.space_id)?;
                check_scope_policies(
                    space,
                    true,
                    &|proj| witness.matches_project(proj),
                    &|admitted| ClassEgressFence::validate_scope_metadata(space, &admitted.policy),
                )?;
            }
            for bucket in union_folder_buckets {
                let space = lookup_space(&bucket.space_id)?;
                check_scope_policies(
                    space,
                    true,
                    &|proj| bucket.matches_project(proj),
                    &|admitted| ClassEgressFence::validate_scope_metadata(space, &admitted.policy),
                )?;
            }
            for space_id in union_space_wide {
                let space = lookup_space(space_id)?;
                check_scope_policies(space, false, &|_| false, &|admitted| {
                    ClassEgressFence::validate_scope_metadata(space, &admitted.policy)
                })?;
            }
            for space_id in union_skill_spaces {
                let space = lookup_space(space_id)?;
                check_scope_policies(space, false, &|_| false, &|admitted| {
                    ClassEgressFence::validate_scope_class(space, DocClass::Skill, &admitted.policy)
                })?;
            }
            for skill_project in union_skill_projects {
                let space = lookup_space(&skill_project.space_id)?;
                check_scope_policies(space, true, &|proj| proj == skill_project, &|admitted| {
                    ClassEgressFence::validate_scope_class(space, DocClass::Skill, &admitted.policy)
                })?;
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
                if !parts.iter().any(|part| {
                    let Ok(key) = json(&part.origin()) else {
                        return false;
                    };
                    match (part, &approved.identity, metadata.get(&key).copied()) {
                        (
                            ProviderMessage::Document(_),
                            AbilityIdentity::Note { note },
                            Some(ProviderCurrentContent::Note(meta)),
                        ) => {
                            meta.reference() == note
                                && meta.revision() == &approved.revision
                                && meta.class() == DocClass::Skill
                        }
                        (
                            ProviderMessage::SystemAbility(_),
                            AbilityIdentity::System { name },
                            Some(ProviderCurrentContent::SystemAbility {
                                ability, revision, ..
                            }),
                        ) => ability == name && revision == &approved.revision,
                        _ => false,
                    }
                }) {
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
                .map(|row| CredentialId::parse(&row.id))
                .transpose()?,
            credential_version,
        };
        selectors.extend(revocation_scope.selectors(&ProviderResourceId::parse(&resource.id)?));
        let expires_at_ms = crate::service::sessions::credential_expiry(
            tx,
            auth.credential().ok_or(DomainError::AuthenticationFailed)?,
        )
        .await?;
        let all_policies = || space_policies.values().chain(project_policies.values());
        let (disclosed_classes, disclosed_project_only) = if query_only {
            (BTreeSet::new(), None)
        } else {
            let classes: BTreeSet<DocClass> = all_policies()
                .flat_map(|policy| policy.policy.allowed_classes.iter().copied())
                .filter(|class| *class != DocClass::EncryptedNote)
                .collect();
            let mut projects = all_policies().map(|policy| policy.project_only.as_ref());
            let project_only = match projects.next().flatten() {
                Some(first) if projects.all(|next| next == Some(first)) => Some(first.clone()),
                _ => None,
            };
            (classes, project_only)
        };
        let expires_at_ms = all_policies()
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
        let encrypted: BTreeMap<String, String> = parse(&snapshot.resource.headers)?;
        if encrypted.len() > 16 {
            return Err(invalid(ValidationReason::InvalidLimit));
        }
        let id = ProviderResourceId::parse(&snapshot.resource.id)?;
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
            let mut inject: CredentialInjection = parse(&credential.injection)?;
            injection(&mut inject)?;
            batch.push((
                EnvelopeAddress::credential(&CredentialId::parse(&credential.id)?),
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
}
