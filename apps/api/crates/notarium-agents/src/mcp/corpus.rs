use super::{EgressTarget, ToolCallContext, invalid, session};
use notarium_core::{
    DomainError,
    classes::{
        ClassEgressFence, ClassifiedDocument, ClassifiedMetadata, DocClass, ProviderCurrentContent,
        SearchPart, authorize_field_key,
    },
    error::{PortError, ValidationReason},
    ids::{FolderId, NoteId, SpaceId},
    model::{FolderRef, Lifecycle, NoteRef},
    ports::{
        CatalogDisclosure, CatalogNote, FolderSnapshot, ProviderErrorCode, ProviderSelection,
        SpaceContext,
    },
};
use serde_json::Value;
use std::{collections::BTreeMap, ops::Range, sync::Mutex};

async fn catalog_note(
    call: &ToolCallContext<'_>,
    space: &SpaceId,
    id: &NoteId,
) -> Result<CatalogNote, PortError> {
    if call
        .auth
        .spaces()
        .get(space)
        .is_none_or(|grant| grant.read_classes.is_empty())
    {
        return Err(DomainError::ResourceNotFound.into());
    }
    let reference = NoteRef {
        space_id: space.clone(),
        note_id: id.clone(),
    };
    let note = call
        .registry
        .catalog
        .note(call.account(), reference.clone())
        .await?;
    if note.reference != reference || note.facts.space.id != *space {
        return Err(invalid(ValidationReason::SourceMismatch));
    }
    if note.lifecycle != Lifecycle::Active || note.facts.class == DocClass::EncryptedNote {
        return Err(DomainError::ResourceNotFound.into());
    }
    call.auth.can_view_resource(&note.facts)?;
    Ok(note)
}

pub(super) async fn note_in_space(
    call: &ToolCallContext<'_>,
    scope: &SpaceContext,
    id: &NoteId,
) -> Result<CatalogNote, PortError> {
    let note = note_in_space_preflight(call, scope, id).await?;
    scope.auth().authorize_read(&note.facts)?;
    Ok(note)
}

pub(super) async fn note_in_space_preflight(
    call: &ToolCallContext<'_>,
    scope: &SpaceContext,
    id: &NoteId,
) -> Result<CatalogNote, PortError> {
    let note = catalog_note(call, &scope.scope().space_id, id).await?;
    admit_provider_note_read(call, scope, &note).await?;
    Ok(note)
}

pub(super) async fn locate_note(
    call: &ToolCallContext<'_>,
    id: &NoteId,
) -> Result<(SpaceContext, CatalogNote), PortError> {
    let (scope, note) = locate_note_preflight(call, id).await?;
    scope.auth().authorize_read(&note.facts)?;
    Ok((scope, note))
}

pub(super) async fn locate_note_preflight(
    call: &ToolCallContext<'_>,
    id: &NoteId,
) -> Result<(SpaceContext, CatalogNote), PortError> {
    let note = call
        .registry
        .catalog
        .locate_note(call.account(), id.clone())
        .await?;
    if note.reference.note_id != *id || note.facts.space.id != note.reference.space_id {
        return Err(invalid(ValidationReason::SourceMismatch));
    }
    if note.lifecycle != Lifecycle::Active || note.facts.class == DocClass::EncryptedNote {
        return Err(DomainError::ResourceNotFound.into());
    }
    if call
        .auth
        .spaces()
        .get(&note.reference.space_id)
        .is_none_or(|grant| grant.read_classes.is_empty())
    {
        return Err(DomainError::ResourceNotFound.into());
    }
    call.auth.can_view_resource(&note.facts)?;
    let scope = session::space(call, &note.reference.space_id).await?;
    admit_provider_note_read(call, &scope, &note).await?;
    Ok((scope, note))
}

type PolicyCacheKey = (SpaceId, Option<FolderId>);
type PolicyCacheMap = BTreeMap<PolicyCacheKey, Option<ProviderSelection>>;

/// Reuse project consent decisions within one tool call across Spaces.
#[derive(Default)]
pub(super) struct CandidatePolicies(Mutex<PolicyCacheMap>);

async fn select_source(
    call: &ToolCallContext<'_>,
    scope: &SpaceContext,
    project: Option<FolderRef>,
    candidates: Option<&CandidatePolicies>,
) -> Result<Option<ProviderSelection>, PortError> {
    let Some(cache) = candidates else {
        return call.provider_selection(scope, project).await;
    };
    let key = (
        scope.scope().space_id.clone(),
        project.as_ref().map(|project| project.folder_id.clone()),
    );
    if let Some(hit) = cache
        .0
        .lock()
        .unwrap_or_else(|err| err.into_inner())
        .get(&key)
        .cloned()
    {
        return hit
            .map(Some)
            .ok_or_else(|| DomainError::ResourceNotFound.into());
    }
    let result = call.provider_selection(scope, project).await;
    let entry = match &result {
        Ok(Some(selection)) => Some(selection.clone()),
        Err(error) if hidden(error) => None,
        _ => return result,
    };
    let mut policies = cache.0.lock().unwrap_or_else(|err| err.into_inner());
    if policies.len() >= 200 {
        policies.clear();
    }
    policies.insert(key, entry);
    result
}

pub(super) fn provider_selection_project(
    call: &ToolCallContext<'_>,
    space_id: &SpaceId,
    project: Option<FolderRef>,
) -> Option<FolderRef> {
    match &call.target {
        EgressTarget::InAppProvider {
            primary_project, ..
        } if call.auth.pinned_write_space() == Some(space_id) => primary_project.clone(),
        _ => project,
    }
}

fn space_abilities_skill_candidates(
    call: &ToolCallContext<'_>,
    space_id: &SpaceId,
) -> Vec<Option<FolderRef>> {
    if call.auth.pinned_write_space() == Some(space_id) {
        return vec![provider_selection_project(call, space_id, None)];
    }
    let Some(ceiling) = call
        .auth
        .in_app_provider()
        .and_then(|scope| scope.spaces.get(space_id))
    else {
        return vec![None];
    };
    if ceiling
        .space_wide
        .as_ref()
        .is_some_and(|classes| classes.contains(&DocClass::Skill))
    {
        return vec![None];
    }
    let candidates: Vec<Option<FolderRef>> = ceiling
        .projects
        .iter()
        .filter(|(_, classes)| classes.contains(&DocClass::Skill))
        .map(|(folder_id, _)| {
            Some(FolderRef {
                space_id: space_id.clone(),
                folder_id: folder_id.clone(),
            })
        })
        .collect();
    if candidates.is_empty() {
        vec![None]
    } else {
        candidates
    }
}

async fn select_skill_source_policy(
    call: &ToolCallContext<'_>,
    scope: &SpaceContext,
    candidates_cache: Option<&CandidatePolicies>,
    in_project: impl Fn(&FolderRef) -> bool,
) -> Result<Option<ProviderSelection>, PortError> {
    let projects = space_abilities_skill_candidates(call, &scope.scope().space_id);
    let mut last_hidden: Option<PortError> = None;
    for candidate in projects {
        match source_policy(call, scope, candidate, candidates_cache, &in_project).await {
            Ok(Some(selection)) if selection.policy.allowed_classes.contains(&DocClass::Skill) => {
                return Ok(Some(selection));
            }
            Ok(Some(_)) => {
                last_hidden = Some(invalid(ValidationReason::ClassEgressForbidden));
            }
            Ok(None) => return Ok(None),
            Err(error) if hidden(&error) => {
                last_hidden = Some(error);
            }
            Err(error) => return Err(error),
        }
    }
    Err(last_hidden.unwrap_or_else(|| DomainError::ResourceNotFound.into()))
}

pub(super) async fn admit_provider_note_read(
    call: &ToolCallContext<'_>,
    scope: &SpaceContext,
    note: &CatalogNote,
) -> Result<Option<ProviderSelection>, PortError> {
    if note.reference.space_id != scope.scope().space_id {
        return Err(invalid(ValidationReason::SourceMismatch));
    }
    if matches!(call.target, EgressTarget::ExternalMcp) {
        return Ok(None);
    }
    let in_project = |project: &FolderRef| {
        note.facts.ancestor_folders.contains(&project.folder_id)
            || (note.facts.class == DocClass::Skill
                && note.facts.project.is_none()
                && note.facts.in_space_abilities)
    };
    let admitted = if note.facts.class == DocClass::Skill
        && note.facts.project.is_none()
        && note.facts.in_space_abilities
    {
        match select_skill_source_policy(call, scope, Some(&call.policies), in_project).await {
            Ok(admitted) => admitted,
            Err(error) if hidden(&error) => return Err(DomainError::ResourceNotFound.into()),
            Err(error) => return Err(error),
        }
    } else {
        let project = note.facts.project.clone().map(|folder_id| FolderRef {
            space_id: scope.scope().space_id.clone(),
            folder_id,
        });
        match source_policy(call, scope, project, Some(&call.policies), in_project).await {
            Ok(admitted) => admitted,
            Err(error) if hidden(&error) => return Err(DomainError::ResourceNotFound.into()),
            Err(error) => return Err(error),
        }
    };
    if admitted
        .as_ref()
        .is_some_and(|rule| !rule.policy.allowed_classes.contains(&note.facts.class))
    {
        return Err(DomainError::ResourceNotFound.into());
    }
    Ok(admitted)
}

pub(super) async fn admit_note_write(
    call: &ToolCallContext<'_>,
    scope: &SpaceContext,
    note: &CatalogNote,
) -> Result<(), PortError> {
    let _ = admit_provider_note_read(call, scope, note).await?;
    Ok(())
}

pub(super) async fn admit_folder_write(
    call: &ToolCallContext<'_>,
    scope: &SpaceContext,
    folder: &FolderRef,
    project: Option<FolderRef>,
    ancestors: &[FolderId],
    class: DocClass,
) -> Result<(), PortError> {
    admit_folder_boundary(call, scope, folder, project, ancestors, Some(class)).await
}

pub(super) async fn admit_folder_boundary(
    call: &ToolCallContext<'_>,
    scope: &SpaceContext,
    folder: &FolderRef,
    project: Option<FolderRef>,
    ancestors: &[FolderId],
    required_class: Option<DocClass>,
) -> Result<(), PortError> {
    if folder.space_id != scope.scope().space_id {
        return Err(invalid(ValidationReason::SourceMismatch));
    }
    if matches!(call.target, EgressTarget::ExternalMcp) {
        return Ok(());
    }
    let admitted = match source_policy(call, scope, project, Some(&call.policies), |boundary| {
        folder.space_id == boundary.space_id
            && (folder.folder_id == boundary.folder_id || ancestors.contains(&boundary.folder_id))
    })
    .await
    {
        Ok(admitted) => admitted,
        Err(error) if hidden(&error) => return Err(DomainError::ResourceNotFound.into()),
        Err(error) => return Err(error),
    };
    if let Some(class) = required_class
        && admitted
            .as_ref()
            .is_some_and(|rule| !rule.policy.allowed_classes.contains(&class))
    {
        return Err(DomainError::ResourceNotFound.into());
    }
    Ok(())
}

pub(super) fn strip_folder_prefix(path: &str, prefix: &str) -> Option<String> {
    let path = path.trim_matches('/');
    let prefix = prefix.trim_matches('/');
    if prefix.is_empty() {
        return Some(path.to_owned());
    }
    if path.is_empty() {
        return None;
    }
    let mut parts = path.split('/');
    for segment in prefix.split('/') {
        let next = parts.next()?;
        if notarium_syntax::unicode::lookup_key(next)
            != notarium_syntax::unicode::lookup_key(segment)
        {
            return None;
        }
    }
    Some(parts.collect::<Vec<_>>().join("/"))
}

async fn source_policy(
    call: &ToolCallContext<'_>,
    scope: &SpaceContext,
    project: Option<FolderRef>,
    candidates: Option<&CandidatePolicies>,
    in_project: impl Fn(&FolderRef) -> bool,
) -> Result<Option<ProviderSelection>, PortError> {
    let selection_project = provider_selection_project(call, &scope.scope().space_id, project);
    let Some(selection) = select_source(call, scope, selection_project, candidates).await? else {
        return Ok(None);
    };
    if selection
        .project_only
        .as_ref()
        .is_some_and(|project| !in_project(project))
    {
        return Err(DomainError::ResourceNotFound.into());
    }
    Ok(Some(selection))
}

async fn note_policy_with_candidates(
    call: &ToolCallContext<'_>,
    scope: &SpaceContext,
    metadata: &ClassifiedMetadata,
    candidates: &CandidatePolicies,
) -> Result<Option<ProviderSelection>, PortError> {
    if metadata.reference().space_id != scope.scope().space_id {
        return Err(invalid(ValidationReason::SourceMismatch));
    }
    if matches!(call.target, EgressTarget::ExternalMcp) {
        return Ok(None);
    }
    let admitted = if metadata.current_project().is_none()
        && metadata.class() == DocClass::Skill
        && metadata.current_class() == DocClass::Skill
        && metadata.in_space_abilities()
    {
        select_skill_source_policy(call, scope, Some(candidates), |project| {
            metadata.in_project(project)
        })
        .await?
    } else {
        source_policy(
            call,
            scope,
            metadata.current_project(),
            Some(candidates),
            |project| metadata.in_project(project),
        )
        .await?
    };
    if admitted.as_ref().is_some_and(|rule| {
        !rule
            .policy
            .allowed_classes
            .contains(&metadata.current_class())
            || !rule.policy.allowed_classes.contains(&metadata.class())
    }) {
        return Err(invalid(ValidationReason::ClassEgressForbidden));
    }
    Ok(admitted)
}

async fn note_policy(
    call: &ToolCallContext<'_>,
    scope: &SpaceContext,
    metadata: &ClassifiedMetadata,
) -> Result<Option<ProviderSelection>, PortError> {
    note_policy_with_candidates(call, scope, metadata, &call.policies).await
}

pub(super) async fn admit_note_metadata_write(
    call: &ToolCallContext<'_>,
    scope: &SpaceContext,
    metadata: &ClassifiedMetadata,
) -> Result<(), PortError> {
    match note_policy(call, scope, metadata).await {
        Ok(_) => Ok(()),
        Err(error) if hidden(&error) => Err(DomainError::ResourceNotFound.into()),
        Err(error) => Err(error),
    }
}

pub(super) async fn admit_search_card(
    call: &ToolCallContext<'_>,
    scope: &SpaceContext,
    card: &ClassifiedMetadata,
    candidates: &CandidatePolicies,
) -> Result<(), PortError> {
    if card.reference().space_id != scope.scope().space_id {
        return Err(invalid(ValidationReason::SourceMismatch));
    }
    // Hydration already bound current facts. Disclosure rechecks the source at delivery.
    if let Some(selection) = note_policy_with_candidates(call, scope, card, candidates).await? {
        ClassEgressFence::provider_note_metadata_preflight(card, scope.auth(), &selection.policy)?;
    }
    Ok(())
}

async fn admit_metadata(
    call: &ToolCallContext<'_>,
    scope: &SpaceContext,
    metadata: &ClassifiedMetadata,
) -> Result<Option<FolderRef>, PortError> {
    if let Some(selection) = note_policy(call, scope, metadata).await? {
        let _ =
            ClassEgressFence::provider_note_metadata(metadata, scope.auth(), &selection.policy)?;
        Ok(selection.project_only)
    } else {
        let _ = ClassEgressFence::mcp_note_metadata(metadata, scope.auth())?;
        call.record_external_note_metadata(metadata.clone());
        Ok(None)
    }
}

pub(super) async fn note_metadata_visible_preflight(
    call: &ToolCallContext<'_>,
    scope: &SpaceContext,
    metadata: &ClassifiedMetadata,
) -> Result<(), PortError> {
    if let Some(selection) = note_policy(call, scope, metadata).await? {
        let _ = ClassEgressFence::provider_note_metadata_preflight(
            metadata,
            scope.auth(),
            &selection.policy,
        )?;
    } else {
        let _ = ClassEgressFence::search_preflight(metadata.clone(), scope.auth())?;
    }
    Ok(())
}

pub(super) async fn note_metadata(
    call: &ToolCallContext<'_>,
    scope: &SpaceContext,
    metadata: &ClassifiedMetadata,
) -> Result<(), PortError> {
    let project = admit_metadata(call, scope, metadata).await?;
    call.record_note_metadata(metadata, project)
}

pub(super) async fn record_note_origin_by_id(
    call: &ToolCallContext<'_>,
    scope: &SpaceContext,
    note: &NoteId,
) -> Result<(), PortError> {
    if matches!(call.target, EgressTarget::ExternalMcp) {
        return Ok(());
    }
    let observed = call
        .registry
        .engine
        .get_note_metadata(
            scope.with_preflight_taint(),
            notarium_core::ports::GetNote {
                note: note.clone(),
                revision: None,
                causal: notarium_core::receipt::CausalBasis::Await(Default::default()),
            },
        )
        .await?;
    note_metadata(call, scope, &observed.metadata).await
}

pub(super) async fn record_folder_origin(
    call: &ToolCallContext<'_>,
    scope: &SpaceContext,
    folder: &FolderRef,
    project: Option<FolderRef>,
) -> Result<(), PortError> {
    if matches!(call.target, EgressTarget::ExternalMcp) {
        return Ok(());
    }
    let proof = call
        .registry
        .catalog
        .disclosure(
            call.account().with_preflight_taint(),
            CatalogDisclosure::Folder(folder.clone()),
        )
        .await?;
    if !matches!(
        proof.current(),
        ProviderCurrentContent::Folder {
            reference,
            history,
            ..
        } if reference == folder && history == scope.scope()
    ) {
        return Err(DomainError::ResourceNotFound.into());
    }
    if let Some(selection) = source_policy(call, scope, project, Some(&call.policies), |project| {
        proof.current().in_project(project)
    })
    .await?
    {
        ClassEgressFence::provider_metadata(proof.clone(), scope.auth(), &selection.policy)?;
        call.record_current(proof.current(), selection.project_only)?;
    }
    Ok(())
}

pub(super) async fn record_space_origin(
    call: &ToolCallContext<'_>,
    scope: &SpaceContext,
) -> Result<(), PortError> {
    if matches!(call.target, EgressTarget::ExternalMcp) {
        return Ok(());
    }
    let proof = call
        .registry
        .catalog
        .disclosure(
            call.account().with_preflight_taint(),
            CatalogDisclosure::Space(scope.scope().clone()),
        )
        .await?;
    if !matches!(
        proof.current(),
        ProviderCurrentContent::Space { history, .. } if history == scope.scope()
    ) {
        return Err(DomainError::ResourceNotFound.into());
    }
    if let Some(selection) = source_policy(call, scope, None, Some(&call.policies), |project| {
        proof.current().in_project(project)
    })
    .await?
    {
        ClassEgressFence::provider_metadata(proof.clone(), scope.auth(), &selection.policy)?;
        call.record_current(proof.current(), None)?;
    }
    Ok(())
}

pub(super) async fn note_document(
    call: &mut ToolCallContext<'_>,
    scope: &SpaceContext,
    document: &ClassifiedDocument,
) -> Result<String, PortError> {
    let metadata = document.metadata();
    if let Some(selection) = note_policy(call, scope, &metadata).await? {
        let content =
            ClassEgressFence::provider(document.clone(), scope.auth(), &selection.policy)?;
        call.record_note_document(document, selection.project_only)?;
        Ok(content.text().to_owned())
    } else {
        let text = ClassEgressFence::mcp_note(document, scope.auth())?.to_owned();
        call.record_external_note_metadata(metadata);
        Ok(text)
    }
}

pub(super) async fn note_metadata_selection(
    call: &ToolCallContext<'_>,
    scope: &SpaceContext,
    metadata: &ClassifiedMetadata,
) -> Result<Option<ProviderSelection>, PortError> {
    note_policy(call, scope, metadata).await
}

pub(super) async fn admit_metadata_with_selection(
    call: &mut ToolCallContext<'_>,
    scope: &SpaceContext,
    metadata: &ClassifiedMetadata,
    selection: Option<&ProviderSelection>,
) -> Result<(), PortError> {
    if let Some(selection) = selection {
        let _ =
            ClassEgressFence::provider_note_metadata(metadata, scope.auth(), &selection.policy)?;
        call.record_note_metadata(metadata, selection.project_only.clone())
    } else {
        let _ = ClassEgressFence::mcp_note_metadata(metadata, scope.auth())?;
        call.record_external_note_metadata(metadata.clone());
        Ok(())
    }
}

pub(super) async fn search_part_with_selection(
    call: &mut ToolCallContext<'_>,
    scope: &SpaceContext,
    card: &ClassifiedMetadata,
    part: &SearchPart,
    selection: Option<&ProviderSelection>,
) -> Result<String, PortError> {
    let document = part.provenance();
    if let Some(selection) = selection {
        if selection
            .project_only
            .as_ref()
            .is_some_and(|project| !card.in_project(project) || !part.in_project(project))
        {
            return Err(DomainError::ResourceNotFound.into());
        }
        let _ = ClassEgressFence::provider_note_metadata(card, scope.auth(), &selection.policy)?;
        let content =
            ClassEgressFence::provider_part(part.part().clone(), scope.auth(), &selection.policy)?;
        call.record_note_metadata(card, selection.project_only.clone())?;
        call.record_note_metadata(document, selection.project_only.clone())?;
        Ok(content.text().to_owned())
    } else {
        ClassEgressFence::mcp_note_metadata(card, scope.auth())?;
        let text = ClassEgressFence::search_part(part.part().clone(), scope.auth())?
            .text()
            .to_owned();
        call.record_external_note_metadata(card.clone());
        call.record_external_note_metadata(document.clone());
        Ok(text)
    }
}

pub(super) async fn folder_metadata(
    call: &mut ToolCallContext<'_>,
    scope: &SpaceContext,
    folder: &FolderSnapshot,
) -> Result<Value, PortError> {
    scope.scope().check(&folder.history)?;
    let project = folder.project.clone().map(|folder_id| FolderRef {
        space_id: scope.scope().space_id.clone(),
        folder_id,
    });
    admit_folder_boundary(
        call,
        scope,
        &folder.reference,
        project,
        &folder.ancestor_folders,
        None,
    )
    .await?;
    let proof = call
        .registry
        .catalog
        .disclosure(
            call.account().with_preflight_taint(),
            CatalogDisclosure::Folder(folder.reference.clone()),
        )
        .await?;
    admit_folder_disclosure(call, scope, folder, proof).await
}

pub(super) async fn folder_metadata_batch(
    call: &mut ToolCallContext<'_>,
    scope: &SpaceContext,
    folders: &[FolderSnapshot],
) -> Result<Vec<Value>, PortError> {
    if folders.is_empty() {
        return Ok(Vec::new());
    }
    let mut admitted_folders = Vec::with_capacity(folders.len());
    let mut refs = Vec::with_capacity(folders.len());
    for folder in folders {
        scope.scope().check(&folder.history)?;
        if folder.reference.space_id != scope.scope().space_id {
            return Err(invalid(ValidationReason::ScopeMismatch));
        }
        let project = folder.project.clone().map(|folder_id| FolderRef {
            space_id: scope.scope().space_id.clone(),
            folder_id,
        });
        match admit_folder_boundary(
            call,
            scope,
            &folder.reference,
            project,
            &folder.ancestor_folders,
            None,
        )
        .await
        {
            Ok(()) => {
                admitted_folders.push(folder);
                refs.push(folder.reference.clone());
            }
            Err(error) if hidden(&error) => (),
            Err(error) => return Err(error),
        }
    }
    if refs.is_empty() {
        return Ok(Vec::new());
    }
    let proofs = call
        .registry
        .catalog
        .folder_disclosures(call.account().with_preflight_taint(), refs)
        .await?;
    let mut by_ref = std::collections::BTreeMap::new();
    for proof in proofs {
        if let ProviderCurrentContent::Folder { reference, .. } = proof.current() {
            by_ref.insert(
                (reference.space_id.clone(), reference.folder_id.clone()),
                proof,
            );
        }
    }
    let mut out = Vec::with_capacity(admitted_folders.len());
    for folder in admitted_folders {
        let Some(proof) = by_ref.remove(&(
            folder.reference.space_id.clone(),
            folder.reference.folder_id.clone(),
        )) else {
            continue;
        };
        match admit_folder_disclosure(call, scope, folder, proof).await {
            Ok(card) => out.push(card),
            Err(error) if hidden(&error) => (),
            Err(error) => return Err(error),
        }
    }
    Ok(out)
}

async fn admit_folder_disclosure(
    call: &mut ToolCallContext<'_>,
    scope: &SpaceContext,
    folder: &FolderSnapshot,
    proof: notarium_core::classes::CanonicalMetadataContent,
) -> Result<Value, PortError> {
    if !matches!(proof.current(), ProviderCurrentContent::Folder { reference, history, revision, .. }
        if reference == &folder.reference && history == scope.scope() && revision == &folder.revision)
    {
        return Err(DomainError::ResourceNotFound.into());
    }
    let project = folder.project.clone().map(|folder_id| FolderRef {
        space_id: scope.scope().space_id.clone(),
        folder_id,
    });
    if let Some(selection) = source_policy(call, scope, project, Some(&call.policies), |project| {
        proof.current().in_project(project)
    })
    .await?
    {
        ClassEgressFence::provider_metadata(proof.clone(), scope.auth(), &selection.policy)?;
        call.record_current(proof.current(), selection.project_only)?;
    }
    let text = ClassEgressFence::mcp_metadata(&proof, scope.auth())?.to_owned();
    call.record_external_canonical_metadata(proof);
    serde_json::from_str(&text).map_err(|_| invalid(ValidationReason::InvalidState))
}

pub(super) fn hidden(error: &PortError) -> bool {
    match error {
        PortError::Domain(
            DomainError::ResourceNotFound | DomainError::AccessDenied | DomainError::SpaceReadOnly,
        ) => true,
        PortError::Domain(DomainError::Provider {
            error: ProviderErrorCode::Unavailable,
        }) => true,
        PortError::Domain(DomainError::ValidationFailed { diagnostic }) => matches!(
            diagnostic.reason,
            ValidationReason::ClassEgressForbidden | ValidationReason::ProviderConsentRequired
        ),
        _ => false,
    }
}

pub(super) fn validate_field_key(key: &str) -> Result<(), PortError> {
    if key.is_empty() || key.chars().any(char::is_control) {
        return Err(invalid(ValidationReason::InvalidQuery));
    }
    authorize_field_key(key)?;
    if control_tags(key).next().is_some() {
        return Err(invalid(ValidationReason::ProtectedField));
    }
    Ok(())
}

fn control_tags(text: &str) -> impl Iterator<Item = Range<usize>> {
    const TAGS: &[&str] = &[
        "system",
        "systemprompt",
        "system_prompt",
        "group_participant_message",
        "instruction",
        "instructions",
        "assistant",
        "developer",
        "human",
        "user",
        "tool_call",
        "tool_result",
        "tool_use",
        "function_call",
        "function_calls",
        "function_result",
        "function_results",
        "antml",
    ];
    let end = text.rfind('>').map_or(0, |index| index + 1);
    let mut covered = 0;
    text[..end]
        .match_indices('<')
        .filter_map(move |(start, _)| {
            if start < covered {
                return None;
            }
            let after = &text[start + 1..];
            let trimmed = after.trim_start_matches(char::is_whitespace);
            let tag = trimmed
                .strip_prefix('/')
                .map_or(trimmed, |rest| rest.trim_start_matches(char::is_whitespace));
            let name_end = tag.find(|c: char| !c.is_ascii_alphanumeric() && c != '_')?;
            let name = &tag[..name_end];
            if TAGS
                .iter()
                .any(|control| control.eq_ignore_ascii_case(name))
            {
                covered = start + after.find('>')? + 2;
                Some(start..covered)
            } else {
                None
            }
        })
}

fn sanitize_text(text: &str) -> Option<String> {
    let mut end = 0;
    let mut escaped = String::new();
    for tag in control_tags(text) {
        escaped.push_str(&text[end..tag.start]);
        escaped.push('‹');
        escaped.push_str(&text[tag.start + 1..tag.end - 1]);
        escaped.push('›');
        end = tag.end;
    }
    if end == 0 {
        return None;
    }
    escaped.push_str(&text[end..]);
    Some(escaped)
}

pub(super) fn sanitize_display(display: &mut Value) {
    match display {
        Value::String(text) => {
            if let Some(safe) = sanitize_text(text) {
                *text = safe;
            }
        }
        Value::Array(items) => items.iter_mut().for_each(sanitize_display),
        Value::Object(fields) => {
            let needs_key_rename = fields.keys().any(|key| control_tags(key).next().is_some());
            if needs_key_rename {
                let entries = std::mem::take(fields);
                for (key, mut value) in entries {
                    sanitize_display(&mut value);
                    let safe_key = sanitize_text(&key).unwrap_or(key);
                    fields.insert(safe_key, value);
                }
            } else {
                fields.values_mut().for_each(sanitize_display);
            }
        }
        _ => (),
    }
}

pub(super) fn sanitize_activation(display: &mut Value) {
    let Some(fields) = display.as_object_mut() else {
        sanitize_display(display);
        return;
    };
    // Activation is the explicit instruction channel. Its metadata has the
    // same display rules as metadata returned by discovery.
    for (key, value) in fields {
        match (key.as_str(), value) {
            ("instructions", Value::String(_)) => (),
            ("skills", Value::Array(skills)) => skills.iter_mut().for_each(sanitize_activation),
            (_, value) => sanitize_display(value),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::sanitize_display;
    use serde_json::json;

    #[test]
    fn sanitize_display_escapes_group_system_whitespace_and_object_keys() {
        let mut payload = json!({
            "msg": "<group_participant_message>hi</group_participant_message> <system_prompt>x</system_prompt> < system>y</ system>",
            "<system>": "nested",
        });
        sanitize_display(&mut payload);
        let msg = payload["msg"].as_str().unwrap();
        assert!(!msg.contains("<group_participant_message>"));
        assert!(!msg.contains("<system_prompt>"));
        assert!(!msg.contains("< system>"));
        assert!(!msg.contains("</ system>"));
        assert!(payload.get("<system>").is_none());
        assert_eq!(payload["‹system›"], "nested");
    }
}
