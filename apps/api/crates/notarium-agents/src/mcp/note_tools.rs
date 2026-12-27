use notarium_core::{
    DomainError,
    auth::ResourceFacts,
    classes::DocClass,
    error::{PortError, ValidationReason},
    ids::{ContentDigest, FolderId, NoteId, RevisionId},
    model::{FolderRef, HistoryScope, Lifecycle, NoteRef},
    ports::{
        Committed, DeleteDisposition, DeleteNote, FolderSnapshot, GetNote, Mutation,
        NoteMetadataSnapshot, NoteRevision, NoteSnapshot, Preconditions, ProjectInfo, RenameNote,
        SpaceContext,
    },
    receipt::{CausalBasis, ReceiptSet},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::{
    CachedFolderWitness, EgressTarget, ToolCallContext, ToolName, corpus, decode, invalid, session,
};

mod create;
mod edit;
mod proposal;

pub(super) use create::{batch_operational_error, post_commit_error};
pub(super) use proposal::{
    PreparedNoteAction, apply_proposal, describe_proposal, plan_proposal, preflight_move,
    preview_proposal, validate_proposal_input,
};

/// Resolve a project once under the grant that supplied the path. Store only
/// the stable reference, history, prefix digest and Space probe requirement.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct ProjectRoute {
    pub(super) reference: FolderRef,
    pub(super) scope: HistoryScope,
    pub(super) project_prefix_digest: (u16, notarium_core::ids::ContentDigest),
    pub(super) leaf_prefix_digest: notarium_core::ids::ContentDigest,
    pub(super) space_metadata_probed: bool,
}

impl ProjectRoute {
    pub(super) fn new(scope: &SpaceContext, project: ProjectInfo) -> Result<Self, PortError> {
        if project.folder.space_id != scope.scope().space_id {
            return Err(invalid(ValidationReason::ScopeMismatch));
        }
        Ok(Self {
            reference: project.folder,
            scope: scope.scope().clone(),
            project_prefix_digest: corpus::project_prefix_digest(&project.path)?,
            leaf_prefix_digest: corpus::project_leaf_prefix_digest(&project.path),
            space_metadata_probed: false,
        })
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(in crate::mcp) struct NoteRoute {
    pub(super) scope: HistoryScope,
    pub(super) note: NoteId,
    pub(super) revision: RevisionId,
    pub(super) class: DocClass,
    #[serde(deserialize_with = "notarium_core::ports::control::deserialize_required_option")]
    pub(super) project: Option<FolderId>,
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct DirectNoteRoute {
    route: NoteRoute,
    // Rooted in the first admitted revision. No user text in the journal.
    proof: DirectProof,
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
enum DirectProof {
    None,
    Edit(ContentDigest),
    Rename {
        folder_page: bool,
    },
    Move {
        slug_digest: ContentDigest,
        #[serde(deserialize_with = "notarium_core::ports::control::deserialize_required_option")]
        base: Option<FolderId>,
        stripped_segments: u16,
        space_metadata_probed: bool,
    },
}

pub(super) async fn has_journaled_direct_note_for_space(
    call: &ToolCallContext<'_>,
    space: &notarium_core::ids::SpaceId,
    note: &NoteId,
) -> Result<bool, PortError> {
    Ok(call
        .lookup_journal::<DirectNoteRoute>("note_route")
        .await?
        .is_some_and(|saved| saved.route.scope.space_id == *space && saved.route.note == *note))
}

pub(super) async fn handle(
    call: &mut ToolCallContext<'_>,
    tool: ToolName,
    arguments: Value,
) -> Result<Value, PortError> {
    match tool {
        ToolName::CreateNote => Box::pin(create::create_one(call, arguments)).await,
        ToolName::CreateNotes => Box::pin(create::create_many(call, arguments)).await,
        ToolName::EditNote => Box::pin(edit::edit_note(call, arguments)).await,
        ToolName::DeleteNote => Box::pin(delete(call, decode(arguments)?)).await,
        ToolName::MoveNote => Box::pin(move_note(call, decode(arguments)?)).await,
        ToolName::RenameNote => Box::pin(rename(call, decode(arguments)?)).await,
        _ => Err(invalid(ValidationReason::InvalidQuery)),
    }
}

#[derive(Deserialize)]
struct NoteInput {
    #[serde(rename = "ref")]
    note: NoteId,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct MoveInput {
    #[serde(flatten)]
    target: NoteInput,
    to_folder: String,
}

#[derive(Deserialize)]
struct RenameInput {
    #[serde(flatten)]
    target: NoteInput,
    title: String,
}

struct ObservedRouteScope {
    history: HistoryScope,
    class: DocClass,
    project: Option<FolderId>,
}

/// Resolve a fresh mutation target using live facts.
async fn observe_note_with_class(
    call: &ToolCallContext<'_>,
    note: &NoteId,
    expected: Option<&RevisionId>,
    observed_scope: &mut Option<ObservedRouteScope>,
) -> Result<(NoteRoute, SpaceContext, NoteMetadataSnapshot), PortError> {
    let (scope, catalog) = if let Some(pin) = call.auth.pinned_write_space() {
        let scope = session::space(call, pin).await?;
        scope.auth().authorize_space_write_static(pin)?;
        let catalog = corpus::note_in_space_preflight(call, &scope, note).await?;
        (scope, catalog)
    } else {
        corpus::locate_note_preflight(call, note).await?
    };
    *observed_scope = Some(ObservedRouteScope {
        history: scope.scope().clone(),
        class: catalog.facts.class,
        project: catalog.facts.project.clone(),
    });
    corpus::admit_note_write(call, &scope, &catalog).await?;
    authorize_note_write_with_witness(
        &scope,
        &catalog.facts,
        false,
        call,
        &scope,
        note,
        None,
        corpus::ReadOnlyReconfinement::Immediate,
    )
    .await?;
    let current = metadata_snapshot(
        call,
        &scope,
        note,
        None,
        CausalBasis::Await(Default::default()),
    )
    .await?;
    let scope = if call.is_in_app() {
        call.confine_post_write_scope(scope).await?
    } else {
        scope
    };
    if current.metadata.lifecycle() != Lifecycle::Active {
        return Err(DomainError::ResourceNotFound.into());
    }
    let revision = current.metadata.revision().clone();
    if expected.is_some_and(|expected| expected != &revision) {
        corpus::note_metadata(call, &scope, &current.metadata).await?;
        if current.metadata.current_project().map(|p| p.folder_id) != catalog.facts.project {
            corpus::witness_folder_project_change(call, &scope)?;
        }
        return Err(DomainError::RevisionConflict {
            current: revision,
            lineage: None,
        }
        .into());
    }
    let route = NoteRoute {
        scope: scope.scope().clone(),
        note: note.clone(),
        revision,
        class: current.metadata.current_class(),
        project: current.metadata.current_project().map(|p| p.folder_id),
    };
    *observed_scope = Some(ObservedRouteScope {
        history: route.scope.clone(),
        class: route.class,
        project: route.project.clone(),
    });
    if call.is_in_app() && !route_allowed_in_scope(&scope, &route) {
        return Err(DomainError::ResourceNotFound.into());
    }
    Ok((route, scope, current))
}

pub(in crate::mcp) fn authorize_proposal_note_class(class: DocClass) -> Result<(), PortError> {
    match class {
        DocClass::EncryptedNote => Err(DomainError::ResourceNotFound.into()),
        DocClass::Skill => Err(DomainError::AbilityWriteForbidden.into()),
        DocClass::UserDoc | DocClass::AgentMemory => Ok(()),
        DocClass::Profile => Err(DomainError::SpaceReadOnly.into()),
    }
}

pub(in crate::mcp) fn authorize_note_write(
    scope: &SpaceContext,
    facts: &ResourceFacts,
) -> Result<(), PortError> {
    if facts.class == DocClass::Skill {
        return Err(DomainError::AbilityWriteForbidden.into());
    }
    scope.auth().authorize_direct_write(facts, facts)?;
    Ok(())
}

/// Authorize a note write and, when it fails with a note-discriminating error
/// (`AbilityWriteForbidden`, or `SpaceReadOnly` inside a Space the caller can
/// otherwise write to), record the corresponding `InAppProvider` egress
/// witness before returning the error.
#[allow(clippy::too_many_arguments)]
pub(in crate::mcp) async fn authorize_note_write_with_witness(
    write_scope: &SpaceContext,
    facts: &ResourceFacts,
    proposal_class_check: bool,
    provider: &ToolCallContext<'_>,
    provider_scope: &SpaceContext,
    note: &NoteId,
    known_metadata: Option<&notarium_core::classes::ClassifiedMetadata>,
    reconfinement: corpus::ReadOnlyReconfinement,
) -> Result<(), PortError> {
    let check = || -> Result<(), PortError> {
        if proposal_class_check {
            authorize_proposal_note_class(facts.class)?;
        }
        authorize_note_write(write_scope, facts)?;
        if let Some(meta) = known_metadata {
            if proposal_class_check {
                authorize_proposal_note_class(meta.class())?;
                authorize_proposal_note_class(meta.current_class())?;
            }
            authorize_metadata_note_write(write_scope, meta)?;
        }
        Ok(())
    };
    let Err(error) = check() else {
        return Ok(());
    };
    let ro_cp = provider.egress_checkpoint();
    if let Err(err) = witness_note_write_rejection(
        provider,
        provider_scope,
        note,
        facts.project.as_ref(),
        known_metadata,
        write_scope
            .auth()
            .authorize_space_write(&facts.space)
            .is_ok(),
        &error,
    )
    .await
    {
        provider.rollback_egress(ro_cp);
        return Err(err);
    }
    if reconfinement == corpus::ReadOnlyReconfinement::Immediate
        && provider.is_in_app()
        && matches!(error, PortError::Domain(DomainError::SpaceReadOnly))
    {
        reconfine_note_readonly_witness(
            provider,
            provider_scope,
            ro_cp,
            Some(facts),
            known_metadata,
        )
        .await?;
    }
    Err(error)
}

async fn reconfine_note_readonly_witness(
    call: &ToolCallContext<'_>,
    scope: &SpaceContext,
    ro_cp: notarium_core::ports::BranchEgressScope,
    facts: Option<&ResourceFacts>,
    known_metadata: Option<&notarium_core::classes::ClassifiedMetadata>,
) -> Result<(), PortError> {
    call.invalidate_provider_selection(&scope.scope().space_id);
    let post_check: Result<(), PortError> = async {
        let fresh = call
            .confine_scope(scope.clone())
            .await
            .map_err(|e| call.collapse_hidden(e))?;
        if let Some(facts) = facts {
            fresh
                .auth()
                .can_view_resource(facts)
                .map_err(|e| call.collapse_hidden(e.into()))?;
        }
        if let Some(meta) = known_metadata {
            meta.can_view(fresh.auth())
                .map_err(|e| call.collapse_hidden(e.into()))?;
        }
        if let Some(selection) = call
            .provider_selection(&fresh)
            .await
            .map_err(|e| call.collapse_hidden(e))?
        {
            if let Some(facts) = facts {
                if !selection.policy.allowed_classes.contains(&facts.class) {
                    return Err(DomainError::ResourceNotFound.into());
                }
                if let Some(confined) = &selection.project_only
                    && facts.project.as_ref() != Some(&confined.folder_id)
                {
                    return Err(DomainError::ResourceNotFound.into());
                }
            }
            if let Some(meta) = known_metadata {
                if !selection
                    .policy
                    .allowed_classes
                    .contains(&meta.current_class())
                    || !selection.policy.allowed_classes.contains(&meta.class())
                {
                    return Err(DomainError::ResourceNotFound.into());
                }
                if let Some(confined) = &selection.project_only
                    && !meta.in_project(confined)
                {
                    return Err(DomainError::ResourceNotFound.into());
                }
            }
        }
        if !crate::mcp::egress_allowed_under_scope(&fresh, &call.egress_delta_since(&ro_cp)) {
            return Err(DomainError::ResourceNotFound.into());
        }
        Ok(())
    }
    .await;
    if let Err(post_err) = post_check {
        call.rollback_egress(ro_cp);
        return Err(post_err);
    }
    Ok(())
}

pub(in crate::mcp) async fn witness_note_write_rejection(
    provider: &ToolCallContext<'_>,
    provider_scope: &SpaceContext,
    note: &NoteId,
    expected_project: Option<&FolderId>,
    known_metadata: Option<&notarium_core::classes::ClassifiedMetadata>,
    space_writable: bool,
    error: &PortError,
) -> Result<(), PortError> {
    if !provider.is_in_app() {
        return Ok(());
    }
    let space_id = &provider_scope.scope().space_id;
    let is_primary = provider.auth.pinned_write_space() == Some(space_id);
    match error {
        PortError::Domain(DomainError::AbilityWriteForbidden) => {
            if is_primary || !provider_scope.auth().can_access_space_wide(space_id) {
                record_known_or_id_note_witness(
                    provider,
                    provider_scope,
                    note,
                    expected_project,
                    known_metadata,
                )
                .await?;
            } else {
                provider.record_skill_space_witness(space_id)?;
            }
        }
        PortError::Domain(DomainError::SpaceReadOnly) if space_writable => {
            record_known_or_id_note_witness(
                provider,
                provider_scope,
                note,
                expected_project,
                known_metadata,
            )
            .await?;
        }
        _ => {}
    }
    Ok(())
}

async fn record_known_or_id_note_witness(
    provider: &ToolCallContext<'_>,
    provider_scope: &SpaceContext,
    note: &NoteId,
    expected_project: Option<&FolderId>,
    known_metadata: Option<&notarium_core::classes::ClassifiedMetadata>,
) -> Result<(), PortError> {
    if let Some(meta) = known_metadata {
        corpus::note_metadata(provider, provider_scope, meta)
            .await
            .map_err(|err| provider.collapse_hidden(err))?;
        if meta
            .current_project()
            .map(|project| project.folder_id)
            .as_ref()
            != expected_project
        {
            corpus::witness_folder_project_change(provider, provider_scope)
                .map_err(|err| provider.collapse_hidden(err))?;
        }
        Ok(())
    } else {
        let live_project = corpus::record_note_origin_scope_by_id(provider, provider_scope, note)
            .await
            .map_err(|err| provider.collapse_hidden(err))?
            .and_then(|(project, _)| project);
        if live_project.as_ref() != expected_project {
            corpus::witness_folder_project_change(provider, provider_scope)
                .map_err(|err| provider.collapse_hidden(err))?;
        }
        Ok(())
    }
}

fn can_write_note_class(
    scope: &SpaceContext,
    metadata: &notarium_core::classes::ClassifiedMetadata,
) -> bool {
    metadata.authorize_current_space_write(scope.auth()).is_ok()
        && scope
            .auth()
            .authorize_direct_class_write_static(&scope.scope().space_id, metadata.class(), true)
            .is_ok()
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(in crate::mcp) enum SpaceWitness {
    #[default]
    None,
    Metadata,
    ProjectDrift,
}

impl SpaceWitness {
    pub(in crate::mcp) const fn from_metadata(probed: bool) -> Self {
        if probed { Self::Metadata } else { Self::None }
    }

    pub(in crate::mcp) const fn requires_space_wide(self) -> bool {
        !matches!(self, Self::None)
    }

    pub(in crate::mcp) const fn has_project_drift(self) -> bool {
        matches!(self, Self::ProjectDrift)
    }
}

pub(in crate::mcp) struct MoveDestination<'a> {
    base: &'a Option<FolderId>,
    suffix: &'a str,
    route: &'a NoteRoute,
    slug_digest: ContentDigest,
    pub(super) space_witness: SpaceWitness,
}

impl MoveDestination<'_> {
    fn destination(&self) -> notarium_core::ports::NoteDestination {
        if self.suffix.is_empty() {
            notarium_core::ports::NoteDestination::Existing(self.base.clone())
        } else {
            notarium_core::ports::NoteDestination::EnsureSuffix {
                base: self.base.clone(),
                suffix: self.suffix.to_owned(),
            }
        }
    }
}

pub(in crate::mcp) fn requires_note_origin_only(error: &DomainError) -> bool {
    matches!(
        error,
        DomainError::RevisionConflict { .. } | DomainError::AbilityWriteForbidden
    ) || matches!(
        error,
        DomainError::ValidationFailed { diagnostic }
            if !matches!(
                diagnostic.reason,
                ValidationReason::InvalidPathComponent | ValidationReason::InvalidAuthority
            )
            && notarium_core::auth::PendingTaint::commits_on_error(&PortError::Domain(
                error.clone(),
            ))
    )
}

pub(in crate::mcp) enum CommitErrorTarget<'a> {
    Note(SpaceWitness),
    Move(&'a MoveDestination<'a>),
}

/// Record an exact `InAppProvider` source-note (or locked/conflicting
/// destination folder) egress witness when a canonical commit or replay fails
/// with a note/folder-discriminating domain error (`RevisionConflict`,
/// `AbilityWriteForbidden`, `PathConflict`, per-note/per-folder `SpaceReadOnly`
/// in a writable Space, or note-state validation failures).
///
/// Callers should pass the post-write scope returned by `call.post_write_scope`
/// so authorization checks reflect post-fencing role/project/class narrowing
/// without retaining `RevocationLease`.
pub(in crate::mcp) async fn witness_commit_note_error(
    call: &ToolCallContext<'_>,
    fenced_scope: &SpaceContext,
    note: &NoteId,
    note_class: DocClass,
    note_project: Option<&FolderId>,
    error: &PortError,
    target: CommitErrorTarget<'_>,
) -> Result<(), PortError> {
    if !call.is_in_app() {
        return Ok(());
    }
    if corpus::provider_hidden(error) {
        return Err(call.collapse_hidden(error.clone()));
    }
    if !notarium_core::auth::PendingTaint::commits_on_error(error) {
        return Ok(());
    }
    let (destination, space_witness) = match target {
        CommitErrorTarget::Note(space_witness) => (None, space_witness),
        CommitErrorTarget::Move(dest) => (Some(dest), dest.space_witness),
    };
    Box::pin(async move {
        let confined = async || {
            let post_scope = call
                .confine_post_write_scope(fenced_scope.clone())
                .await
                .map_err(|err| call.collapse_hidden(err))?;
            let space_id = &post_scope.scope().space_id;
            let class_allowed = post_scope
                .auth()
                .spaces()
                .get(space_id)
                .is_some_and(|grant| grant.read_classes.contains(&note_class));
            let project_allowed = match note_project {
                Some(project) => post_scope.auth().can_access_project(space_id, project),
                None => post_scope.auth().can_access_space_wide(space_id),
            };
            let base_allowed = match destination.and_then(|dest| dest.base.as_ref()) {
                Some(base) => post_scope.auth().can_access_project(space_id, base),
                None if destination.is_some()
                    && fenced_scope.auth().can_access_space_wide(space_id) =>
                {
                    post_scope.auth().can_access_space_wide(space_id)
                }
                None => true,
            };
            if !class_allowed || !project_allowed || !base_allowed {
                return Err(DomainError::ResourceNotFound.into());
            }
            match space_witness {
                SpaceWitness::ProjectDrift => {
                    corpus::witness_folder_project_change(call, &post_scope)
                        .map_err(|err| call.collapse_hidden(err))?;
                }
                SpaceWitness::Metadata => {
                    corpus::witness_space_metadata(call, &post_scope)
                        .map_err(|err| call.collapse_hidden(err))?;
                }
                SpaceWitness::None => {}
            }
            Ok::<_, PortError>(post_scope)
        };
        let witness_project_drift = |scope: &SpaceContext, project: Option<FolderId>| {
            if project.as_ref() != note_project {
                return corpus::witness_folder_project_change(call, scope)
                    .map_err(|err| call.collapse_hidden(err));
            }
            Ok(())
        };
        let err_cp = call.egress_checkpoint();
        match error {
            PortError::Domain(domain) if requires_note_origin_only(domain) => {
                let post_scope = confined().await?;
                let project = corpus::record_note_origin_scope_by_id(call, &post_scope, note)
                    .await
                    .map_err(|err| call.collapse_hidden(err))?
                    .and_then(|(project, _)| project);
                // Re-confine after the async metadata read so consent narrowing
                // in flight cannot retain a revoked origin witness.
                let post_scope = confined().await?;
                if !crate::mcp::egress_allowed_under_scope(
                    &post_scope,
                    &call.egress_delta_since(&err_cp),
                ) {
                    return Err(DomainError::ResourceNotFound.into());
                }
                witness_project_drift(&post_scope, project)?;
            }
            error
                if matches!(error, PortError::Domain(DomainError::PathConflict { .. }))
                    || crate::mcp::is_destination_validation_error(error) =>
            {
                let post_scope = confined().await?;
                let project = corpus::record_note_origin_scope_by_id(call, &post_scope, note)
                    .await
                    .map_err(|err| call.collapse_hidden(err))?
                    .and_then(|(project, _)| project);
                let expected_dest_project = destination
                    .and_then(|dest| dest.base.as_ref())
                    .or(note_project);
                let mut dest_project_drifted = false;
                if let Some(dest) = destination
                    && let Some(origin) = corpus::record_nearest_live_folder_origin(
                        call,
                        &post_scope,
                        dest.base.clone(),
                        dest.suffix,
                    )
                    .await?
                    && origin.project.as_ref() != expected_dest_project
                {
                    dest_project_drifted = true;
                }
                if let PortError::Domain(DomainError::PathConflict { target }) = error {
                    if let Some(parent_id) = &target.parent {
                        let parent_ref = FolderRef {
                            space_id: target.space_id.clone(),
                            folder_id: parent_id.clone(),
                        };
                        if let Some(origin) =
                            corpus::record_folder_origin_info(call, &post_scope, &parent_ref)
                                .await
                                .map_err(|err| call.collapse_hidden(err))?
                            && origin.project.as_ref() != expected_dest_project
                        {
                            dest_project_drifted = true;
                        }
                    } else if destination.is_none()
                        && let Some(origin) =
                            corpus::record_nearest_live_folder_origin(call, &post_scope, None, "")
                                .await?
                        && origin.project.as_ref() != expected_dest_project
                    {
                        dest_project_drifted = true;
                    }
                }
                let post_scope = confined().await?;
                if !crate::mcp::egress_allowed_under_scope(
                    &post_scope,
                    &call.egress_delta_since(&err_cp),
                ) {
                    return Err(DomainError::ResourceNotFound.into());
                }
                if dest_project_drifted {
                    corpus::witness_folder_project_change(call, &post_scope)
                        .map_err(|err| call.collapse_hidden(err))?;
                }
                witness_project_drift(&post_scope, project)?;
            }
            PortError::Domain(DomainError::SpaceReadOnly) => {
                let post_scope = confined().await?;
                let observed = call
                    .registry
                    .engine
                    .get_note_metadata(
                        post_scope.with_preflight_taint(),
                        GetNote {
                            note: note.clone(),
                            revision: None,
                            causal: CausalBasis::Await(Default::default()),
                        },
                    )
                    .await
                    .map_err(|err| call.collapse_hidden(err))?;
                // Consent can change while the rejected write's metadata read is in flight.
                let post_scope = confined().await?;
                if observed
                    .metadata
                    .authorize_current_space_write(post_scope.auth())
                    .is_err()
                {
                    corpus::admit_note_metadata_write(call, &post_scope, &observed.metadata)
                        .await
                        .map_err(|err| call.collapse_hidden(err))?;
                    return Ok(());
                }
                witness_readonly_note(
                    call,
                    &post_scope,
                    &observed,
                    corpus::ReadOnlyReconfinement::Immediate,
                )
                .await?;
                witness_project_drift(
                    &post_scope,
                    observed.metadata.current_project().map(|p| p.folder_id),
                )?;
                if let Some(dest) = destination
                    && !matches!(
                        authorize_metadata_note_write(&post_scope, &observed.metadata),
                        Err(PortError::Domain(DomainError::SpaceReadOnly))
                    )
                {
                    let replayed_parent = call
                        .registry
                        .engine
                        .replay_note_placement_parent(
                            call.refresh_space(&post_scope)?.with_staged_taint(),
                            Mutation {
                                identity: call.command_identity(&dest.route.scope, "move_note", 0),
                                preconditions: preconditions(dest.route),
                                input: notarium_core::ports::NotePlacementReplayProof::Move {
                                    note: note.clone(),
                                    destination: dest.destination(),
                                    slug_digest: dest.slug_digest,
                                },
                            },
                        )
                        .await
                        .map_err(|error| call.collapse_hidden(error))?;
                    let executed_wide = fenced_scope
                        .auth()
                        .can_access_space_wide(&fenced_scope.scope().space_id);
                    corpus::witness_destination_readonly_on_writable_space(
                        call,
                        &post_scope,
                        dest.base.clone(),
                        dest.suffix,
                        replayed_parent,
                        dest.route.project.as_ref(),
                        executed_wide,
                    )
                    .await?;
                }
                let post_scope = confined().await?;
                if !crate::mcp::egress_allowed_under_scope(
                    &post_scope,
                    &call.egress_delta_since(&err_cp),
                ) {
                    return Err(DomainError::ResourceNotFound.into());
                }
            }
            _ if notarium_core::auth::PendingTaint::commits_on_error(error) => {
                let _ = confined().await?;
            }
            _ => {}
        }
        Ok(())
    })
    .await
}

pub(in crate::mcp) struct PreviewEndpoint<'a> {
    pub note: &'a NoteId,
    pub project: &'a Option<FolderId>,
    pub source_revision: Option<&'a RevisionId>,
}

/// All ready steps in a Space must describe a placement that existed
/// together. Larger proposals fence successive batches with the Space cut.
pub(in crate::mcp) async fn verify_preview_endpoints(
    call: &ToolCallContext<'_>,
    scope: &SpaceContext,
    endpoints: &[PreviewEndpoint<'_>],
) -> Result<(), PortError> {
    const PAGE: usize = 512;
    let history = scope.scope();
    for chunk in endpoints.chunks(PAGE) {
        let requests = chunk
            .iter()
            .map(|endpoint| GetNote {
                note: endpoint.note.clone(),
                revision: None,
                causal: CausalBasis::Exact(ReceiptSet::default()),
            })
            .collect();
        let snapshots = call
            .registry
            .engine
            .get_note_metadata_batch(call.refresh_space(scope)?, requests)
            .await?;
        if snapshots.len() != chunk.len() {
            return Err(invalid(ValidationReason::SourceMismatch));
        }
        for (endpoint, metadata) in chunk.iter().zip(snapshots) {
            let metadata = metadata.ok_or(DomainError::ResourceNotFound)?;
            if metadata.reference().space_id != history.space_id
                || metadata.reference().note_id != *endpoint.note
                || metadata.current_project().as_ref().map(|p| &p.folder_id)
                    != endpoint.project.as_ref()
                || is_note_metadata_hidden(&metadata, false)
            {
                return Err(DomainError::ResourceNotFound.into());
            }
            if endpoint
                .source_revision
                .is_some_and(|expected| expected != metadata.revision())
            {
                return Err(DomainError::RevisionConflict {
                    current: metadata.revision().clone(),
                    lineage: None,
                }
                .into());
            }
        }
    }
    Ok(())
}

pub(in crate::mcp) fn is_note_metadata_hidden(
    metadata: &notarium_core::classes::ClassifiedMetadata,
    allow_trashed: bool,
) -> bool {
    let lifecycle_hidden = if allow_trashed {
        metadata.lifecycle() == Lifecycle::Purged
            || metadata.current_lifecycle() == Lifecycle::Purged
    } else {
        metadata.lifecycle() != Lifecycle::Active
            || metadata.current_lifecycle() != Lifecycle::Active
    };
    lifecycle_hidden
        || metadata.class() == DocClass::EncryptedNote
        || metadata.current_class() == DocClass::EncryptedNote
}

pub(in crate::mcp) fn authorize_metadata_note_write(
    scope: &SpaceContext,
    metadata: &notarium_core::classes::ClassifiedMetadata,
) -> Result<(), PortError> {
    if is_note_metadata_hidden(metadata, true) {
        return Err(DomainError::ResourceNotFound.into());
    }
    if metadata.class() == DocClass::Skill || metadata.current_class() == DocClass::Skill {
        return Err(DomainError::AbilityWriteForbidden.into());
    }
    metadata.authorize_current_write(scope.auth())?;
    Ok(())
}

async fn witness_readonly_note(
    call: &ToolCallContext<'_>,
    scope: &SpaceContext,
    observed: &NoteMetadataSnapshot,
    reconfinement: corpus::ReadOnlyReconfinement,
) -> Result<(), PortError> {
    match corpus::note_metadata(call, scope, &observed.metadata).await {
        Err(error)
            if corpus::hidden(&error)
                && (observed.metadata.lifecycle() == Lifecycle::Trashed
                    || observed.metadata.current_lifecycle() == Lifecycle::Trashed) =>
        {
            corpus::admit_note_metadata_write(call, scope, &observed.metadata)
                .await
                .map_err(|err| call.collapse_hidden(err))?;
            let (container_project, next_scope) =
                witness_hidden_note_container(call, scope, &observed.metadata, reconfinement)
                    .await?;
            if container_project != observed.metadata.current_project().map(|p| p.folder_id) {
                corpus::witness_folder_project_change(call, &next_scope)
                    .map_err(|err| call.collapse_hidden(err))?;
            }
            Ok(())
        }
        Err(error) => Err(call.collapse_hidden(error)),
        Ok(()) => Ok(()),
    }
}

pub(in crate::mcp) async fn authorize_metadata_note_write_with_witness(
    call: &ToolCallContext<'_>,
    scope: &SpaceContext,
    note: &NoteId,
    observed: &NoteMetadataSnapshot,
    reconfinement: corpus::ReadOnlyReconfinement,
) -> Result<(), PortError> {
    let metadata = &observed.metadata;
    if let Err(error) = authorize_metadata_note_write(scope, metadata) {
        let ro_cp = call.egress_checkpoint();
        let space_writable = metadata.authorize_current_space_write(scope.auth()).is_ok();
        let expected_project = metadata.current_project().map(|p| p.folder_id);
        let witness_res = if call.is_in_app()
            && space_writable
            && matches!(error, PortError::Domain(DomainError::SpaceReadOnly))
        {
            witness_readonly_note(call, scope, observed, reconfinement).await
        } else {
            witness_note_write_rejection(
                call,
                scope,
                note,
                expected_project.as_ref(),
                Some(metadata),
                space_writable,
                &error,
            )
            .await
        };
        if let Err(err) = witness_res {
            call.rollback_egress(ro_cp);
            return Err(err);
        }
        if reconfinement == corpus::ReadOnlyReconfinement::Immediate
            && call.is_in_app()
            && matches!(error, PortError::Domain(DomainError::SpaceReadOnly))
        {
            reconfine_note_readonly_witness(call, scope, ro_cp, None, Some(metadata)).await?;
        }
        return Err(error);
    }
    Ok(())
}

pub(super) async fn verify_note_replay_write(
    call: &ToolCallContext<'_>,
    scope: &SpaceContext,
    note: &NoteId,
    allow_absent: bool,
    causal: CausalBasis,
    reconfinement: corpus::ReadOnlyReconfinement,
    observed_scopes: Option<&mut std::collections::BTreeSet<(Option<FolderId>, DocClass)>>,
) -> Result<bool, PortError> {
    verify_note_replay_write_inner(
        call,
        scope,
        note,
        allow_absent,
        causal,
        false,
        reconfinement,
        observed_scopes,
    )
    .await
}

pub(super) async fn verify_proposal_note_replay_write(
    call: &ToolCallContext<'_>,
    scope: &SpaceContext,
    note: &NoteId,
    allow_absent: bool,
    causal: CausalBasis,
) -> Result<bool, PortError> {
    verify_note_replay_write_inner(
        call,
        scope,
        note,
        allow_absent,
        causal,
        true,
        corpus::ReadOnlyReconfinement::Immediate,
        None,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn verify_note_replay_write_inner(
    call: &ToolCallContext<'_>,
    scope: &SpaceContext,
    note: &NoteId,
    allow_absent: bool,
    causal: CausalBasis,
    proposal_only: bool,
    reconfinement: corpus::ReadOnlyReconfinement,
    observed_scopes: Option<&mut std::collections::BTreeSet<(Option<FolderId>, DocClass)>>,
) -> Result<bool, PortError> {
    let observed = match call
        .registry
        .engine
        .get_note_metadata(
            scope.clone(),
            GetNote {
                note: note.clone(),
                revision: None,
                causal,
            },
        )
        .await
    {
        Ok(observed) => observed,
        Err(PortError::Domain(DomainError::ResourceNotFound)) if allow_absent => return Ok(false),
        Err(error) => return Err(error),
    };
    let reference = NoteRef {
        space_id: scope.scope().space_id.clone(),
        note_id: note.clone(),
    };
    if observed.metadata.reference() != &reference {
        return Err(invalid(ValidationReason::SourceMismatch));
    }
    if let Some(scopes) = observed_scopes {
        scopes.insert((
            observed.metadata.project().map(|p| p.folder_id),
            observed.metadata.class(),
        ));
        scopes.insert((
            observed.metadata.current_project().map(|p| p.folder_id),
            observed.metadata.current_class(),
        ));
    }
    if matches!(call.target, EgressTarget::InAppProvider { .. }) {
        corpus::admit_note_metadata_write(call, scope, &observed.metadata).await?;
    }
    if proposal_only {
        authorize_proposal_note_class(observed.metadata.class())?;
        authorize_proposal_note_class(observed.metadata.current_class())?;
    }
    authorize_metadata_note_write_with_witness(call, scope, note, &observed, reconfinement).await?;
    Ok(true)
}

enum RoutePrecheck<'a> {
    None,
    Move { destination: &'a str },
    Rename { title: &'a str },
    Edit { input: &'a edit::EditInput },
}

pub(super) struct FreshEditPrecheck {
    pub(super) scope: SpaceContext,
    pub(super) observed: NoteSnapshot,
    pub(super) source: String,
    pub(super) plan: notarium_core::patch::CarrierPatchPlan,
    pub(super) schema_revision: Option<RevisionId>,
}

struct RoutedDirectNote {
    saved: DirectNoteRoute,
    route_replayed: bool,
    trashed_replay: bool,
    fresh_data: Option<Box<FreshEditPrecheck>>,
    space_witness: SpaceWitness,
}

pub(super) struct RoutedEdit {
    pub(super) route: NoteRoute,
    pub(super) digest: ContentDigest,
    pub(super) trashed_replay: bool,
    pub(super) fresh_data: Option<Box<FreshEditPrecheck>>,
    pub(super) space_witness: SpaceWitness,
}

pub(super) async fn route_for_edit(
    call: &ToolCallContext<'_>,
    input: &edit::EditInput,
) -> Result<RoutedEdit, PortError> {
    let RoutedDirectNote {
        saved,
        trashed_replay,
        fresh_data,
        space_witness,
        ..
    } = route_inner(
        call,
        &input.note,
        input.version_token.as_ref(),
        RoutePrecheck::Edit { input },
    )
    .await?;
    let DirectProof::Edit(digest) = saved.proof else {
        return Err(invalid(ValidationReason::SourceMismatch));
    };
    Ok(RoutedEdit {
        route: saved.route,
        digest,
        trashed_replay,
        fresh_data,
        space_witness,
    })
}

async fn route_for_rename(
    call: &ToolCallContext<'_>,
    note: &NoteId,
    title: &str,
) -> Result<(NoteRoute, bool, SpaceWitness), PortError> {
    let routed = route_inner(call, note, None, RoutePrecheck::Rename { title }).await?;
    let DirectProof::Rename { folder_page } = routed.saved.proof else {
        return Err(invalid(ValidationReason::SourceMismatch));
    };
    Ok((routed.saved.route, folder_page, routed.space_witness))
}

async fn route_for_delete(
    call: &ToolCallContext<'_>,
    note: &NoteId,
) -> Result<(NoteRoute, SpaceWitness), PortError> {
    let routed = route_inner(call, note, None, RoutePrecheck::None).await?;
    if !matches!(routed.saved.proof, DirectProof::None) {
        return Err(invalid(ValidationReason::SourceMismatch));
    }
    Ok((routed.saved.route, routed.space_witness))
}

async fn route_inner(
    call: &ToolCallContext<'_>,
    note: &NoteId,
    expected: Option<&RevisionId>,
    precheck: RoutePrecheck<'_>,
) -> Result<RoutedDirectNote, PortError> {
    let route_checkpoint = call.egress_checkpoint();
    let mut fresh_data: Option<Box<FreshEditPrecheck>> = None;
    let fresh_slot = &mut fresh_data;
    let mut keep_content_witness = false;
    let keep_slot = &mut keep_content_witness;
    let mut observed_scope: Option<ObservedRouteScope> = None;
    let observed_slot = &mut observed_scope;
    let (saved, replayed): (DirectNoteRoute, bool) = match call
        .journal_plan("note_route", || async move {
            let (route, scope, current) =
                observe_note_with_class(call, note, expected, observed_slot).await?;
            let proof = match precheck {
                RoutePrecheck::None => DirectProof::None,
                RoutePrecheck::Move { destination } => {
                    if current.fixed_memory {
                        corpus::note_metadata(call, &scope, &current.metadata).await?;
                        return Err(invalid(ValidationReason::InvalidState));
                    }
                    let slug_digest =
                        notarium_syntax::content_digest(&note_slug(current.provenance.as_ref())?);
                    let class = current.metadata.class();
                    let base = scope
                        .auth()
                        .spaces()
                        .get(&route.scope.space_id)
                        .and_then(|grant| grant.project_root.clone());
                    let suffix = if let Some(root_id) = &base {
                        let root = folder_base(call, &scope, root_id).await?;
                        corpus::strip_folder_prefix(destination, &root.path).ok_or_else(|| {
                            if matches!(call.target, EgressTarget::ExternalMcp) {
                                PortError::from(DomainError::SpaceReadOnly)
                            } else {
                                PortError::from(DomainError::ResourceNotFound)
                            }
                        })?
                    } else {
                        destination.to_owned()
                    };
                    let (anchor, tail, anchor_drifted) =
                        match corpus::authorize_nearest_folder_write(
                            call,
                            &scope,
                            &scope,
                            base.clone(),
                            &suffix,
                            class,
                            corpus::ReadOnlyReconfinement::Immediate,
                        )
                        .await
                        {
                            Ok(resolved) => resolved,
                            Err(error) => {
                                let witness_source = match &error {
                                    PortError::Domain(DomainError::SpaceReadOnly) => current
                                        .metadata
                                        .authorize_current_space_write(scope.auth())
                                        .is_ok(),
                                    _ => crate::mcp::is_destination_validation_error(&error),
                                };
                                if witness_source {
                                    corpus::note_metadata(call, &scope, &current.metadata)
                                        .await
                                        .map_err(|err| call.collapse_hidden(err))?;
                                }
                                return Err(error);
                            }
                        };
                    let dest = note_destination_project(&scope, &anchor, &tail, class);
                    let dest_project = match dest {
                        Ok(project) => project,
                        Err(error) => {
                            if crate::mcp::is_destination_validation_error(&error) {
                                corpus::note_metadata(call, &scope, &current.metadata)
                                    .await
                                    .map_err(|err| call.collapse_hidden(err))?;
                                corpus::record_folder_origin_checking_drift(
                                    call,
                                    &scope,
                                    &anchor.reference,
                                    anchor.project.as_ref(),
                                )
                                .await?;
                            }
                            return Err(error);
                        }
                    };
                    let space_metadata_probed = anchor_drifted
                        || (base.is_none()
                            && (dest_project != route.project.as_ref()
                                || dest_project.is_none()
                                || notarium_core::classes::project_path_requires_space_wide(
                                    &route.scope.space_id,
                                    dest_project,
                                    &anchor.ancestor_folders,
                                    scope.auth(),
                                )));
                    if space_metadata_probed && let Some(obs) = observed_slot.as_mut() {
                        obs.project = None;
                    }
                    let stripped_segments = segment_count(destination)?
                        .checked_sub(segment_count(&suffix)?)
                        .ok_or_else(|| invalid(ValidationReason::InvalidPathComponent))?;
                    DirectProof::Move {
                        slug_digest,
                        base,
                        stripped_segments,
                        space_metadata_probed,
                    }
                }
                RoutePrecheck::Rename { title } => {
                    let metadata = current
                        .provenance
                        .as_ref()
                        .ok_or_else(|| invalid(ValidationReason::NotReady))?;
                    let slug = if metadata.folder_page {
                        "index".to_owned()
                    } else {
                        generated_slug(title, &route.note)
                    };
                    if !metadata.folder_page
                        && notarium_syntax::unicode::lookup_key(&slug) == "index"
                    {
                        corpus::note_metadata(call, &scope, &current.metadata).await?;
                        return Err(invalid(ValidationReason::InvalidPathComponent));
                    }
                    DirectProof::Rename {
                        folder_page: metadata.folder_page,
                    }
                }
                RoutePrecheck::Edit { input } => {
                    let read_scope = call.refresh_space(&scope)?;
                    let observed = snapshot(
                        call,
                        &read_scope,
                        &route.note,
                        Some(route.revision.clone()),
                        CausalBasis::Await(Default::default()),
                    )
                    .await?;
                    // Load view schema before recording note-body egress so an
                    // auth/visibility failure during schema load leaves no
                    // stale note witness and content-match misses synchronously
                    // preserve the freshly admitted note-body witness.
                    let schema = if input.edits_view() {
                        Some(
                            call.registry
                                .engine
                                .space_schema_snapshot(call.refresh_space(&read_scope)?, None)
                                .await?,
                        )
                    } else {
                        None
                    };
                    let read_scope = if call.is_in_app() {
                        call.confine_post_write_scope(read_scope).await?
                    } else {
                        call.refresh_space(&read_scope)?
                    };
                    let source =
                        corpus::note_document(call, &read_scope, &observed.document).await?;
                    let empty_fields = std::collections::BTreeMap::new();
                    let (fields, schema_revision) = match &schema {
                        Some(schema) => (&schema.fields, schema.revision.clone()),
                        None => (&empty_fields, None),
                    };
                    let plan = match input.plan(&source, observed.document.class(), &route, fields)
                    {
                        Ok(plan) => plan,
                        Err(error) => {
                            *keep_slot = true;
                            return Err(error);
                        }
                    };
                    let digest = notarium_syntax::patch::plan_digest(&plan);
                    *fresh_slot = Some(Box::new(FreshEditPrecheck {
                        scope: read_scope,
                        observed,
                        source,
                        plan,
                        schema_revision,
                    }));
                    DirectProof::Edit(digest)
                }
            };
            Ok(DirectNoteRoute { route, proof })
        })
        .await
    {
        Ok(ok) => ok,
        Err(err) => {
            if call.is_in_app() && !keep_content_witness && corpus::provider_hidden(&err) {
                call.rollback_egress(route_checkpoint);
                return Err(call.collapse_hidden(err));
            }
            let required = observed_scope.as_ref().map(|obs| {
                (
                    &obs.history,
                    Some(obs.class),
                    Some(super::RequiredProjectScope::from_option(
                        obs.project.as_ref(),
                    )),
                )
            });
            return Err(call
                .settle_pre_commit_error_delta(route_checkpoint, required, err)
                .await);
        }
    };
    if replayed {
        fresh_data = None;
    }
    if &saved.route.note != note
        || expected.is_some_and(|revision| revision != &saved.route.revision)
    {
        return Err(invalid(ValidationReason::SourceMismatch));
    }
    if matches!(
        saved.proof,
        DirectProof::Move {
            base: None,
            stripped_segments,
            ..
        } if stripped_segments > 0
    ) {
        return Err(invalid(ValidationReason::InvalidState));
    }
    let mut static_space_readonly = false;
    let trashed_replay = async {
        let mut trashed_replay = false;
        if call.is_in_app() {
            call.invalidate_provider_selection(&saved.route.scope.space_id);
        }
        let scope = call.confined_space(saved.route.scope.clone()).await?;
        static_space_readonly = true;
        call.authorize_space_write(&scope)?;
        static_space_readonly = false;
        if call.is_in_app() && !route_allowed_in_scope(&scope, &saved.route) {
            return Err(DomainError::ResourceNotFound.into());
        }
        if replayed
            && let DirectProof::Move { base, .. } = &saved.proof
            && let Some(addressed) = base.as_ref().or(saved.route.project.as_ref())
            && !scope
                .auth()
                .can_access_project(&saved.route.scope.space_id, addressed)
        {
            return Err(DomainError::ResourceNotFound.into());
        }
        let mut space_witness = SpaceWitness::from_metadata(matches!(
            saved.proof,
            DirectProof::Move {
                space_metadata_probed: true,
                ..
            }
        ));
        if space_witness.requires_space_wide()
            && !scope
                .auth()
                .can_access_space_wide(&saved.route.scope.space_id)
        {
            return Err(DomainError::ResourceNotFound.into());
        }
        let in_app = call.is_in_app();
        if in_app || replayed {
            let is_delete = matches!(saved.proof, DirectProof::None);
            let witness_rejected_probe = |live_project: Option<&FolderId>, error: PortError| {
                if matches!(
                    error,
                    PortError::Domain(
                        DomainError::SpaceReadOnly | DomainError::AbilityWriteForbidden
                    )
                ) {
                    if live_project != saved.route.project.as_ref() {
                        corpus::witness_folder_project_change(call, &scope)?;
                    } else if space_witness.requires_space_wide() {
                        corpus::witness_space_metadata(call, &scope)?;
                    }
                }
                Err(error)
            };
            let live_project = match corpus::note_in_space(call, &scope, &saved.route.note).await {
                Ok(catalog) => {
                    if in_app {
                        let edit_moved = !replayed
                            && matches!(saved.proof, DirectProof::Edit(_))
                            && catalog.facts.project != saved.route.project;
                        if edit_moved {
                            // Drop stale pre-move body witness before witnessing a
                            // moved note so a SpaceReadOnly/AbilityWriteForbidden error
                            // cannot leave contradictory witnesses across two projects.
                            call.rollback_egress(route_checkpoint.clone());
                            fresh_data = None;
                        }
                        corpus::admit_note_write(call, &scope, &catalog).await?;
                        if edit_moved {
                            // Preserve the plaintext body-read witness at the live
                            // post-move project so Space-level `SpaceReadOnly` or
                            // `IdempotencyKeyReused` cannot drop it.
                            let _ = corpus::record_note_origin_scope_by_id(
                                call,
                                &scope,
                                &saved.route.note,
                            )
                            .await
                            .map_err(|err| call.collapse_hidden(err))?;
                        }
                        authorize_note_write_with_witness(
                            &scope,
                            &catalog.facts,
                            false,
                            call,
                            &scope,
                            &saved.route.note,
                            None,
                            corpus::ReadOnlyReconfinement::Immediate,
                        )
                        .await
                        .or_else(|err| {
                            witness_rejected_probe(catalog.facts.project.as_ref(), err)
                        })?;
                    } else {
                        authorize_note_write(&scope, &catalog.facts)?;
                    }
                    catalog.facts.project
                }
                Err(PortError::Domain(DomainError::ResourceNotFound)) if replayed => {
                    let observed = metadata_snapshot(
                        call,
                        &scope,
                        &saved.route.note,
                        None,
                        CausalBasis::Await(Default::default()),
                    )
                    .await?;
                    trashed_replay = observed.metadata.lifecycle() == Lifecycle::Trashed;
                    if in_app {
                        if !trashed_replay {
                            return Err(DomainError::ResourceNotFound.into());
                        }
                        corpus::admit_note_metadata_write(call, &scope, &observed.metadata).await?;
                        authorize_metadata_note_write_with_witness(
                            call,
                            &scope,
                            &saved.route.note,
                            &observed,
                            corpus::ReadOnlyReconfinement::Immediate,
                        )
                        .await
                        .or_else(|err| {
                            witness_rejected_probe(
                                observed
                                    .metadata
                                    .current_project()
                                    .as_ref()
                                    .map(|p| &p.folder_id),
                                err,
                            )
                        })?;
                    } else {
                        authorize_metadata_note_write(&scope, &observed.metadata)?;
                    }
                    observed.metadata.current_project().map(|p| p.folder_id)
                }
                Err(error) => return Err(error),
            };
            if live_project != saved.route.project && (!is_delete || saved.route.project.is_some())
            {
                corpus::witness_folder_project_change(call, &scope)?;
                space_witness = SpaceWitness::ProjectDrift;
            }
        }
        if space_witness == SpaceWitness::Metadata {
            corpus::witness_space_metadata(call, &scope)?;
        }
        Ok::<_, PortError>((trashed_replay, space_witness))
    }
    .await;
    let (trashed_replay, space_witness) = match trashed_replay {
        Ok(ok) => ok,
        Err(err) => {
            if call.is_in_app() && corpus::provider_hidden(&err) {
                call.rollback_egress(route_checkpoint);
                return Err(call.collapse_hidden(err));
            }
            let required_project = if matches!(
                saved.proof,
                DirectProof::Move {
                    space_metadata_probed: true,
                    ..
                }
            ) {
                super::RequiredProjectScope::SpaceWide
            } else {
                super::RequiredProjectScope::from_option(saved.route.project.as_ref())
            };
            let required_scope = if static_space_readonly
                && matches!(err, PortError::Domain(DomainError::SpaceReadOnly))
            {
                (&saved.route.scope, None, None)
            } else {
                (
                    &saved.route.scope,
                    Some(saved.route.class),
                    Some(required_project),
                )
            };
            return Err(call
                .settle_pre_commit_error_delta(route_checkpoint, Some(required_scope), err)
                .await);
        }
    };
    Ok(RoutedDirectNote {
        saved,
        route_replayed: replayed,
        trashed_replay,
        fresh_data,
        space_witness,
    })
}

async fn snapshot(
    call: &ToolCallContext<'_>,
    scope: &SpaceContext,
    note: &NoteId,
    revision: Option<RevisionId>,
    causal: CausalBasis,
) -> Result<NoteSnapshot, PortError> {
    let read = call
        .registry
        .engine
        .get_note(
            scope.clone(),
            GetNote {
                note: note.clone(),
                revision: revision.clone(),
                causal,
            },
        )
        .await?;
    let reference = NoteRef {
        space_id: scope.scope().space_id.clone(),
        note_id: note.clone(),
    };
    if read.document.reference() != &reference
        || revision
            .as_ref()
            .is_some_and(|revision| revision != read.document.revision())
    {
        return Err(invalid(ValidationReason::SourceMismatch));
    }
    if is_note_metadata_hidden(&read.document.metadata(), true) {
        return Err(DomainError::ResourceNotFound.into());
    }
    Ok(read)
}

async fn metadata_snapshot(
    call: &ToolCallContext<'_>,
    scope: &SpaceContext,
    note: &NoteId,
    revision: Option<RevisionId>,
    causal: CausalBasis,
) -> Result<NoteMetadataSnapshot, PortError> {
    let read = call
        .registry
        .engine
        .get_note_metadata(
            scope.clone(),
            GetNote {
                note: note.clone(),
                revision: revision.clone(),
                causal,
            },
        )
        .await?;
    let reference = NoteRef {
        space_id: scope.scope().space_id.clone(),
        note_id: note.clone(),
    };
    if read.metadata.reference() != &reference
        || revision
            .as_ref()
            .is_some_and(|revision| revision != read.metadata.revision())
    {
        return Err(invalid(ValidationReason::SourceMismatch));
    }
    if is_note_metadata_hidden(&read.metadata, true) {
        return Err(DomainError::ResourceNotFound.into());
    }
    Ok(read)
}

async fn route_metadata_snapshot(
    call: &ToolCallContext<'_>,
    route: &NoteRoute,
) -> Result<(SpaceContext, NoteMetadataSnapshot), PortError> {
    let scope = call.confined_space(route.scope.clone()).await?;
    let observed = metadata_snapshot(
        call,
        &scope,
        &route.note,
        None,
        CausalBasis::Await(Default::default()),
    )
    .await?;
    Ok((scope, observed))
}

async fn route_snapshot(
    call: &ToolCallContext<'_>,
    route: &NoteRoute,
) -> Result<(SpaceContext, NoteSnapshot), PortError> {
    let scope = call.confined_space(route.scope.clone()).await?;
    let observed = snapshot(
        call,
        &scope,
        &route.note,
        Some(route.revision.clone()),
        CausalBasis::Await(Default::default()),
    )
    .await?;
    Ok((scope, observed))
}

fn preconditions(route: &NoteRoute) -> Preconditions {
    Preconditions {
        revision: Some(route.revision.clone()),
        ..Preconditions::default()
    }
}

async fn delete(call: &mut ToolCallContext<'_>, input: NoteInput) -> Result<Value, PortError> {
    let pre_commit = call.egress_checkpoint();
    let (route, space_witness) = route_for_delete(call, &input.note).await?;
    let required_project = if space_witness.requires_space_wide() {
        super::RequiredProjectScope::SpaceWide
    } else {
        super::RequiredProjectScope::from_option(route.project.as_ref())
    };
    let scope = match call.confined_space(route.scope.clone()).await {
        Ok(scope) => scope,
        Err(err) => {
            return Err(call
                .settle_pre_commit_error_delta(
                    pre_commit,
                    Some((&route.scope, Some(route.class), Some(required_project))),
                    err,
                )
                .await);
        }
    };
    let command = Mutation {
        identity: call.command_identity(&route.scope, "trash_note", 0),
        preconditions: preconditions(&route),
        input: DeleteNote {
            note: route.note.clone(),
            disposition: DeleteDisposition::Trash,
        },
    };
    let writer = call
        .settled_corpus_writer(
            scope.clone(),
            pre_commit.clone(),
            Some(route.class),
            Some(required_project),
        )
        .await?;
    let post_scope = call.post_write_scope(&writer)?;
    let committed = match call.registry.engine.delete_note(writer, command).await {
        Ok(committed) => committed,
        Err(error) => {
            return Err(settle_commit_note_error(
                call,
                &post_scope,
                &route,
                CommitErrorTarget::Note(space_witness),
                pre_commit,
                error,
            )
            .await);
        }
    };
    call.mark_write_outcome(committed.replayed);
    receipt_result(
        call,
        post_scope,
        &route,
        committed,
        "trashed",
        space_witness,
        &pre_commit,
    )
    .await
    .inspect_err(|_| {
        if !call.has_real_commit() {
            call.rollback_egress(pre_commit);
        }
    })
}

/// Validate each component before resolving a folder or creating a missing suffix.
pub(super) fn validate_folder_path(input: &str, allow_empty: bool) -> Result<&str, PortError> {
    let path = input.trim_matches('/');
    if path.is_empty() && allow_empty {
        return Ok(path);
    }
    for (index, component) in path.split('/').enumerate() {
        if index >= notarium_core::model::MAX_FOLDER_DEPTH {
            return Err(invalid(ValidationReason::InvalidPathComponent));
        }
        notarium_syntax::unicode::PortableFilename::parse(component)?;
    }
    Ok(path)
}

/// The empty path names the base.
pub(super) fn clean_path(input: &str) -> Result<String, PortError> {
    Ok(validate_folder_path(input, true)?.to_owned())
}

fn separator_after(text: &str, eol: &str) -> &'static str {
    if text.is_empty() {
        return "";
    }
    let start = text.trim_end_matches(['\r', '\n']).len();
    let endings = notarium_syntax::lines::with_endings(&text[start..])
        .take(2)
        .count();
    match (endings, eol) {
        (2.., _) => "",
        (1, "\r\n") => "\r\n",
        (1, "\r") => "\r",
        // Keep a trailing CR and the blank line's LF from merging into one CRLF.
        (1, "\n") if text.ends_with('\r') => " \n",
        (1, _) => "\n",
        (0, "\r\n") => "\r\n\r\n",
        (0, "\r") => "\r\r",
        _ => "\n\n",
    }
}

async fn folder_base(
    call: &ToolCallContext<'_>,
    scope: &SpaceContext,
    folder: &FolderId,
) -> Result<FolderSnapshot, PortError> {
    let snapshot = call
        .registry
        .engine
        .resolve_folder_path(scope.clone(), Some(folder.clone()), String::new())
        .await?
        .ok_or(DomainError::ResourceNotFound)?;
    scope.scope().check(&snapshot.history)?;
    if snapshot.reference.space_id != scope.scope().space_id
        || &snapshot.reference.folder_id != folder
    {
        return Err(invalid(ValidationReason::SourceMismatch));
    }
    Ok(snapshot)
}

/// A Space-level memory note at the root and the Space ability tree have
/// no project, even when the root folder itself belongs to one.
fn note_destination_project<'a>(
    scope: &SpaceContext,
    anchor: &'a FolderSnapshot,
    tail: &str,
    class: DocClass,
) -> Result<Option<&'a FolderId>, PortError> {
    use notarium_syntax::ability::FolderName;
    let space_abilities = if anchor.is_root && !tail.is_empty() {
        let first = tail.split_once('/').map_or(tail, |(first, _)| first);
        match FolderName::classify(&notarium_syntax::unicode::lookup_key(first)) {
            FolderName::Notarium | FolderName::ProjectAbilities => {
                return Err(invalid(ValidationReason::InvalidPathComponent));
            }
            FolderName::Abilities => true,
            FolderName::Ordinary => false,
        }
    } else {
        false
    };
    if space_abilities || class.is_space_service(anchor.is_root && tail.is_empty(), false) {
        if !scope
            .auth()
            .can_access_space_wide(&anchor.reference.space_id)
        {
            return Err(DomainError::ResourceNotFound.into());
        }
        return Ok(None);
    }
    Ok(anchor.project.as_ref())
}

async fn admit_destination_anchor(
    call: &ToolCallContext<'_>,
    scope: &SpaceContext,
    base: &Option<FolderId>,
    path: &str,
    class: DocClass,
) -> Result<(), PortError> {
    if matches!(call.target, EgressTarget::ExternalMcp) {
        return Ok(());
    }
    let (anchor, tail) =
        corpus::resolve_nearest_live_folder(call, scope, base.clone(), path).await?;
    let project = match note_destination_project(scope, &anchor, &tail, class) {
        Ok(project) => project,
        Err(error) => {
            if crate::mcp::is_destination_validation_error(&error) {
                corpus::record_folder_origin_checking_drift(
                    call,
                    scope,
                    &anchor.reference,
                    anchor.project.as_ref(),
                )
                .await?;
            }
            return Err(error);
        }
    };
    corpus::admit_folder_write(call, scope, &anchor.reference, project, class).await
}

pub(super) fn segment_count(path: &str) -> Result<u16, PortError> {
    u16::try_from(path.split('/').filter(|seg| !seg.is_empty()).count())
        .map_err(|_| invalid(ValidationReason::InvalidPathComponent))
}

pub(super) fn strip_leading_segments(path: &str, count: u16) -> Result<String, PortError> {
    if count == 0 {
        return Ok(path.to_owned());
    }
    let segments: Vec<&str> = path.split('/').filter(|seg| !seg.is_empty()).collect();
    let skip = usize::from(count);
    if segments.len() < skip {
        return Err(invalid(ValidationReason::InvalidState));
    }
    Ok(segments[skip..].join("/"))
}

pub(super) async fn admit_destination_anchor_for_replay(
    call: &ToolCallContext<'_>,
    scope: &SpaceContext,
    base: &Option<FolderId>,
    path: &str,
    class: DocClass,
    allow_trashed_base: bool,
) -> Result<(), PortError> {
    match admit_destination_anchor(call, scope, base, path, class).await {
        Ok(()) => Ok(()),
        Err(PortError::Domain(DomainError::ResourceNotFound)) if allow_trashed_base => {
            if matches!(call.target, EgressTarget::ExternalMcp) {
                return Ok(());
            }
            let Some(base_id) = base else {
                return Err(DomainError::ResourceNotFound.into());
            };
            let base_ref = FolderRef {
                space_id: scope.scope().space_id.clone(),
                folder_id: base_id.clone(),
            };
            let trashed_account = corpus::metadata_account(call, scope);
            let trashed = call
                .registry
                .catalog
                .trashed_folder_ancestry(trashed_account, base_ref.clone())
                .await?;
            if trashed.reference != base_ref {
                return Err(DomainError::ResourceNotFound.into());
            }
            corpus::admit_folder_write(call, scope, &base_ref, trashed.project.as_ref(), class)
                .await
        }
        Err(error) => Err(error),
    }
}

async fn move_note(call: &mut ToolCallContext<'_>, input: MoveInput) -> Result<Value, PortError> {
    let pre_commit = call.egress_checkpoint();
    let folder = clean_path(&input.to_folder)?;
    let RoutedDirectNote {
        saved,
        route_replayed,
        trashed_replay,
        space_witness,
        ..
    } = route_inner(
        call,
        &input.target.note,
        None,
        RoutePrecheck::Move {
            destination: &folder,
        },
    )
    .await?;
    let DirectNoteRoute {
        route,
        proof:
            DirectProof::Move {
                slug_digest,
                base,
                stripped_segments,
                ..
            },
    } = saved
    else {
        return Err(invalid(ValidationReason::SourceMismatch));
    };
    let move_required_project = if space_witness.requires_space_wide() {
        super::RequiredProjectScope::SpaceWide
    } else {
        super::RequiredProjectScope::from_option(route.project.as_ref())
    };
    let (scope, before) = match route_metadata_snapshot(call, &route).await {
        Ok(ok) => ok,
        Err(err) => {
            return Err(call
                .settle_pre_commit_error_delta(
                    pre_commit,
                    Some((&route.scope, Some(route.class), Some(move_required_project))),
                    err,
                )
                .await);
        }
    };
    let class = before.metadata.class();
    let identity = call.command_identity(&route.scope, "move_note", 0);
    let suffix = strip_leading_segments(&folder, stripped_segments)?;
    let current_base = scope
        .auth()
        .spaces()
        .get(&route.scope.space_id)
        .and_then(|grant| grant.project_root.as_ref());
    let changed_base = current_base != base.as_ref();
    // A changed grant may replay an admitted write to the current note. It
    // must never execute a fresh move relative to a different project.
    if !changed_base
        && let Err(error) = admit_destination_anchor_for_replay(
            call,
            &scope,
            &base,
            &suffix,
            class,
            base.is_some() || trashed_replay,
        )
        .await
    {
        if call.is_in_app() && corpus::provider_hidden(&error) {
            let collapsed = call.collapse_hidden(error);
            call.rollback_egress(pre_commit);
            return Err(collapsed);
        }
        if !notarium_core::auth::PendingTaint::commits_on_error(&error) {
            call.rollback_egress(pre_commit);
            return Err(error);
        }
        let witness_res: Result<(), PortError> = async {
            if crate::mcp::is_destination_validation_error(&error) {
                corpus::note_metadata(call, &scope, &before.metadata)
                    .await
                    .map_err(|err| call.collapse_hidden(err))?;
            }
            if call.is_in_app()
                && before.metadata.current_project().map(|p| p.folder_id) != route.project
            {
                corpus::witness_folder_project_change(call, &scope)?;
            }
            Ok(())
        }
        .await;
        if let Err(err) = witness_res {
            call.rollback_egress(pre_commit);
            return Err(call.collapse_hidden(err));
        }
        return Err(call
            .settle_pre_commit_error_delta(
                pre_commit,
                Some((&route.scope, Some(route.class), Some(move_required_project))),
                error,
            )
            .await);
    }
    let dest = MoveDestination {
        base: &base,
        suffix: &suffix,
        route: &route,
        slug_digest,
        space_witness,
    };
    let destination = dest.destination();
    if changed_base || before.metadata.revision() != &route.revision {
        let writer = call
            .settled_corpus_writer(
                scope.clone(),
                pre_commit.clone(),
                Some(route.class),
                Some(move_required_project),
            )
            .await?;
        let post_scope = call.post_write_scope(&writer)?;
        let replayed = match call
            .registry
            .engine
            .replay_note_write(
                writer,
                Mutation {
                    identity: identity.clone(),
                    preconditions: preconditions(&route),
                    input: notarium_core::ports::NoteWriteProof::Move {
                        note: route.note.clone(),
                        destination: destination.clone(),
                        slug_digest,
                    },
                },
            )
            .await
        {
            Ok(replayed) => replayed,
            Err(error) => {
                return Err(settle_commit_note_error(
                    call,
                    &post_scope,
                    &route,
                    CommitErrorTarget::Move(&dest),
                    pre_commit,
                    error,
                )
                .await);
            }
        };
        if let Some(committed) = replayed {
            return move_receipt(
                call,
                post_scope,
                &route,
                committed,
                base.is_none(),
                route_replayed,
                space_witness,
                pre_commit,
            )
            .await;
        }
        if changed_base {
            if !call.has_real_commit() {
                call.rollback_egress(pre_commit);
            }
            return Err(DomainError::ResourceNotFound.into());
        }
    }
    let writer = call
        .settled_corpus_writer(
            scope.clone(),
            pre_commit.clone(),
            Some(route.class),
            Some(move_required_project),
        )
        .await?;
    let post_scope = call.post_write_scope(&writer)?;
    let slug = note_slug(before.provenance.as_ref())?;
    let committed = match call
        .registry
        .engine
        .move_note_to(
            writer,
            Mutation {
                identity,
                preconditions: preconditions(&route),
                input: notarium_core::ports::MoveNoteTo {
                    note: route.note.clone(),
                    destination,
                    slug,
                },
            },
        )
        .await
    {
        Ok(committed) => committed,
        Err(error) => {
            return Err(settle_commit_note_error(
                call,
                &post_scope,
                &route,
                CommitErrorTarget::Move(&dest),
                pre_commit,
                error,
            )
            .await);
        }
    };
    let committed = Committed {
        value: committed.value.note_revision(),
        receipt: committed.receipt,
        replayed: committed.replayed,
    };
    move_receipt(
        call,
        post_scope,
        &route,
        committed,
        base.is_none(),
        route_replayed,
        space_witness,
        pre_commit,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn move_receipt(
    call: &mut ToolCallContext<'_>,
    post_scope: SpaceContext,
    route: &NoteRoute,
    committed: Committed<NoteRevision>,
    base_is_none: bool,
    route_replayed: bool,
    space_witness: SpaceWitness,
    pre_commit: notarium_core::ports::BranchEgressScope,
) -> Result<Value, PortError> {
    const LABEL: &str = "notarium.mcp.move-note.v1";
    let replayed = committed.replayed;
    call.mark_write_outcome(replayed);
    let receipt_error = |err| {
        let mapped = finish_commit_receipt_error(LABEL, replayed, call.collapse_hidden(err));
        if !call.has_real_commit() {
            call.rollback_egress(pre_commit.clone());
        }
        mapped
    };
    let (result, post_scope) = read_note_receipt(
        call,
        &post_scope,
        route,
        &committed,
        "moved",
        space_witness,
        &pre_commit,
    )
    .await
    .map_err(receipt_error)?;
    if call.is_in_app() {
        witness_move_destination(
            call,
            &post_scope,
            route,
            &committed,
            base_is_none,
            replayed || route_replayed,
            space_witness.requires_space_wide(),
            &pre_commit,
        )
        .await
        .map_err(receipt_error)?;
    }
    Ok(result)
}

#[allow(clippy::too_many_arguments)]
async fn witness_move_destination(
    call: &ToolCallContext<'_>,
    scope: &SpaceContext,
    route: &NoteRoute,
    committed: &Committed<NoteRevision>,
    base_is_none: bool,
    witness_dest_origin: bool,
    space_metadata_probed: bool,
    pre_commit: &notarium_core::ports::BranchEgressScope,
) -> Result<(), PortError> {
    // The note and its original destination can move independently.
    let observed = metadata_snapshot(
        call,
        scope,
        &route.note,
        Some(committed.value.revision.clone()),
        CausalBasis::Exact(ReceiptSet::new([committed.receipt.clone()])?),
    )
    .await?;
    let mut scope = call.confine_post_write_scope(scope.clone()).await?;
    let space_id = scope.scope().space_id.clone();
    let scope_allowed = |s: &SpaceContext| {
        route_allowed_in_scope(s, route)
            && (!space_metadata_probed || s.auth().can_access_space_wide(&space_id))
    };
    if !scope_allowed(&scope) {
        return Err(DomainError::ResourceNotFound.into());
    }
    let observed_project = observed.metadata.current_project().map(|p| p.folder_id);
    if let Some(live) =
        corpus::lookup_folder_path(call, &scope, observed.parent.clone(), "").await?
    {
        if observed
            .parent
            .as_ref()
            .map_or(!live.is_root, |id| id != &live.reference.folder_id)
        {
            return Err(invalid(ValidationReason::SourceMismatch));
        }
        let live_project = live.project.clone();
        let origin = if witness_dest_origin {
            corpus::record_folder_origin_info(call, &scope, &live.reference)
                .await?
                .ok_or(DomainError::ResourceNotFound)?
        } else {
            corpus::FolderOrigin {
                project: live.project,
                ancestor_folders: live.ancestor_folders,
                wide: false,
            }
        };
        scope = call.confine_post_write_scope(scope).await?;
        if !scope_allowed(&scope) {
            return Err(DomainError::ResourceNotFound.into());
        }
        if origin.project != route.project
            || live_project != route.project
            || observed_project != route.project
        {
            corpus::witness_folder_project_change(call, &scope)?;
        } else if origin.project.is_none()
            || (base_is_none
                && notarium_core::classes::project_path_requires_space_wide(
                    &space_id,
                    origin.project.as_ref(),
                    &origin.ancestor_folders,
                    scope.auth(),
                ))
        {
            corpus::witness_space_metadata(call, &scope)?;
        }
        if !crate::mcp::egress_allowed_under_scope(&scope, &call.egress_delta_since(pre_commit)) {
            return Err(DomainError::ResourceNotFound.into());
        }
        return Ok(());
    }
    if let Some(folder_id) = observed.parent {
        let dest = FolderRef {
            space_id: space_id.clone(),
            folder_id,
        };
        let trashed = call
            .registry
            .catalog
            .trashed_folder_ancestry(corpus::metadata_account(call, &scope), dest.clone())
            .await?;
        if trashed.reference != dest {
            return Err(invalid(ValidationReason::SourceMismatch));
        }
        scope = call.confine_post_write_scope(scope).await?;
        if !scope_allowed(&scope) {
            return Err(DomainError::ResourceNotFound.into());
        }
        let needs_space_meta = base_is_none
            && notarium_core::classes::project_path_requires_space_wide(
                &space_id,
                trashed.project.as_ref(),
                &trashed.ancestors,
                scope.auth(),
            );
        if let Some(project_id) = trashed.project {
            let project = FolderRef {
                space_id: space_id.clone(),
                folder_id: project_id,
            };
            let live_project = if witness_dest_origin {
                match corpus::record_folder_origin_info(call, &scope, &project).await {
                    Ok(Some(origin)) => {
                        scope = call.confine_post_write_scope(scope).await?;
                        if !scope_allowed(&scope) {
                            return Err(DomainError::ResourceNotFound.into());
                        }
                        origin.project
                    }
                    Ok(None) => return Err(DomainError::ResourceNotFound.into()),
                    Err(error)
                        if corpus::hidden(&error)
                            && scope.auth().can_access_space_wide(&space_id) =>
                    {
                        scope = call.confine_post_write_scope(scope).await?;
                        if !scope_allowed(&scope) {
                            return Err(DomainError::ResourceNotFound.into());
                        }
                        corpus::admit_space_root_boundary(call, &scope, None).await?;
                        corpus::witness_folder_project_change(call, &scope)?;
                        if !crate::mcp::egress_allowed_under_scope(
                            &scope,
                            &call.egress_delta_since(pre_commit),
                        ) {
                            return Err(DomainError::ResourceNotFound.into());
                        }
                        return Ok(());
                    }
                    Err(error) => return Err(error),
                }
            } else {
                Some(project.folder_id.clone())
            };
            if live_project.as_ref() != Some(&project.folder_id)
                || live_project != route.project
                || observed_project != route.project
            {
                corpus::witness_folder_project_change(call, &scope)?;
            } else if needs_space_meta {
                corpus::witness_space_metadata(call, &scope)?;
            }
            if !crate::mcp::egress_allowed_under_scope(&scope, &call.egress_delta_since(pre_commit))
            {
                return Err(DomainError::ResourceNotFound.into());
            }
            return Ok(());
        }
    } else {
        scope = call.confine_post_write_scope(scope).await?;
        if !scope_allowed(&scope) {
            return Err(DomainError::ResourceNotFound.into());
        }
    }
    corpus::admit_space_root_boundary(call, &scope, None).await?;
    if route.project.is_some() || observed_project.is_some() {
        corpus::witness_folder_project_change(call, &scope)?;
    } else {
        corpus::witness_space_metadata(call, &scope)?;
    }
    if !crate::mcp::egress_allowed_under_scope(&scope, &call.egress_delta_since(pre_commit)) {
        return Err(DomainError::ResourceNotFound.into());
    }
    Ok(())
}

fn note_slug(
    provenance: Option<&notarium_core::ports::NoteProvenance>,
) -> Result<String, PortError> {
    let provenance = provenance.ok_or_else(|| invalid(ValidationReason::NotReady))?;
    let basename = provenance
        .path
        .rsplit('/')
        .next()
        .ok_or_else(|| invalid(ValidationReason::SourceMismatch))?;
    let slug = basename
        .strip_suffix(".md")
        .ok_or_else(|| invalid(ValidationReason::SourceMismatch))?;
    notarium_syntax::unicode::PortableFilename::note_slug(slug)?;
    Ok(slug.to_owned())
}

pub(super) fn validated_title(value: &str) -> Result<String, PortError> {
    let title = value.trim();
    if title.is_empty() || title.chars().any(char::is_control) {
        return Err(invalid(ValidationReason::InvalidQuery));
    }
    if title.len() > notarium_core::document::MAX_NOTE_TITLE_BYTES {
        return Err(invalid(ValidationReason::TitleTooLong));
    }
    Ok(title.to_owned())
}

fn generated_slug(title: &str, note: &NoteId) -> String {
    const MAX_GENERATED_SLUG_BYTES: usize = 128;
    let mut output = String::new();
    let mut separator = false;
    for ch in notarium_syntax::unicode::lookup_key(title).chars() {
        if ch.is_alphanumeric() || ch == '_' {
            let sep_len = usize::from(separator && !output.is_empty());
            if output.len() + sep_len + ch.len_utf8() > MAX_GENERATED_SLUG_BYTES {
                break;
            }
            if sep_len == 1 {
                output.push('-');
            }
            output.push(ch);
            separator = false;
        } else {
            separator = true;
        }
    }
    let trimmed = output.trim_end_matches('-');
    if trimmed.is_empty() || notarium_syntax::unicode::validate_component(trimmed).is_err() {
        note.as_str().to_owned()
    } else if trimmed.len() == output.len() {
        output
    } else {
        trimmed.to_owned()
    }
}

async fn rename(call: &mut ToolCallContext<'_>, input: RenameInput) -> Result<Value, PortError> {
    let pre_commit = call.egress_checkpoint();
    let title = validated_title(&input.title)?;
    let (route, folder_page, space_witness) =
        route_for_rename(call, &input.target.note, &title).await?;
    let required_project = if space_witness.requires_space_wide() {
        super::RequiredProjectScope::SpaceWide
    } else {
        super::RequiredProjectScope::from_option(route.project.as_ref())
    };
    let scope = match call.confined_space(route.scope.clone()).await {
        Ok(scope) => scope,
        Err(err) => {
            return Err(call
                .settle_pre_commit_error_delta(
                    pre_commit,
                    Some((&route.scope, Some(route.class), Some(required_project))),
                    err,
                )
                .await);
        }
    };
    // Trashing a cover clears the live binding. Replay the original command
    // after authorizing the current note, including when it is in the trash.
    let slug = if folder_page {
        "index".to_owned()
    } else {
        generated_slug(&title, &route.note)
    };
    let writer = call
        .settled_corpus_writer(
            scope.clone(),
            pre_commit.clone(),
            Some(route.class),
            Some(required_project),
        )
        .await?;
    let post_scope = call.post_write_scope(&writer)?;
    let committed = match call
        .registry
        .engine
        .rename_note(
            writer,
            Mutation {
                identity: call.command_identity(&route.scope, "rename_note", 0),
                preconditions: preconditions(&route),
                input: RenameNote {
                    note: route.note.clone(),
                    slug,
                    title: Some(title),
                    plan: None,
                },
            },
        )
        .await
    {
        Ok(committed) => committed,
        Err(error) => {
            return Err(settle_commit_note_error(
                call,
                &post_scope,
                &route,
                CommitErrorTarget::Note(space_witness),
                pre_commit,
                error,
            )
            .await);
        }
    };
    call.mark_write_outcome(committed.replayed);
    receipt_result(
        call,
        post_scope,
        &route,
        committed,
        "renamed",
        space_witness,
        &pre_commit,
    )
    .await
    .inspect_err(|_| {
        if !call.has_real_commit() {
            call.rollback_egress(pre_commit);
        }
    })
}

async fn settle_commit_note_error(
    call: &ToolCallContext<'_>,
    post_scope: &SpaceContext,
    route: &NoteRoute,
    target: CommitErrorTarget<'_>,
    pre_commit: notarium_core::ports::BranchEgressScope,
    error: PortError,
) -> PortError {
    if call.is_in_app() && corpus::provider_hidden(&error) {
        if !call.has_real_commit() {
            call.rollback_egress(pre_commit);
        }
        return call.collapse_hidden(error);
    }
    if !notarium_core::auth::PendingTaint::commits_on_error(&error) {
        if !call.has_real_commit() {
            call.rollback_egress(pre_commit);
        }
        return error;
    }
    if let Err(err) = witness_commit_note_error(
        call,
        post_scope,
        &route.note,
        route.class,
        route.project.as_ref(),
        &error,
        target,
    )
    .await
    {
        if !call.has_real_commit() {
            call.rollback_egress(pre_commit);
        }
        return call.collapse_hidden(err);
    }
    error
}

pub(super) async fn witness_hidden_note_receipt(
    call: &ToolCallContext<'_>,
    scope: &SpaceContext,
    note: &NoteId,
    committed: &Committed<NoteRevision>,
) -> Result<(Option<FolderId>, Option<FolderId>, SpaceContext), PortError> {
    let scope = call
        .reconfine_post_write_keeping_caches(scope.clone())
        .await?;
    let observed = metadata_snapshot(
        call,
        &scope,
        note,
        None,
        CausalBasis::Exact(ReceiptSet::new([committed.receipt.clone()])?),
    )
    .await?;
    let meta_project = observed.metadata.current_project().map(|p| p.folder_id);
    let scope = call.reconfine_post_write_keeping_caches(scope).await?;
    let (container_project, post_scope) = witness_hidden_note_container(
        call,
        &scope,
        &observed.metadata,
        corpus::ReadOnlyReconfinement::Immediate,
    )
    .await?;
    Ok((meta_project, container_project, post_scope))
}

pub(super) async fn witness_cached_folder(
    call: &ToolCallContext<'_>,
    scope: &SpaceContext,
    project_pin: &Option<FolderId>,
    folder: &FolderRef,
) -> Result<Option<FolderId>, PortError> {
    let key = corpus::folder_witness_key(project_pin, folder);
    let cached = {
        let cache = call.hidden_folder_witnesses();
        cache.get(&key).map(|witness| match witness {
            CachedFolderWitness::Visible { project, wide } => Some((project.clone(), *wide)),
            CachedFolderWitness::Hidden => None,
        })
    };
    if let Some(cached) = cached {
        return match cached {
            Some((project, wide)) => {
                let id = &folder.space_id;
                call.record_egress_with(Some(id), |egress| {
                    egress.insert_folder_witness(notarium_core::ports::FolderEgressWitness {
                        reference: folder.clone(),
                        project: project.clone(),
                    });
                    if wide && !egress.skill_spaces.contains(id) {
                        egress.space_metadata.insert(id.clone());
                    }
                })?;
                Ok(project)
            }
            None => Err(DomainError::ResourceNotFound.into()),
        };
    }
    match corpus::record_folder_origin_info(call, scope, folder).await {
        Ok(origin) => {
            let (project, wide) = origin
                .map(|origin| (origin.project, origin.wide))
                .unwrap_or((None, false));
            call.hidden_folder_witnesses().insert(
                key,
                CachedFolderWitness::Visible {
                    project: project.clone(),
                    wide,
                },
            );
            Ok(project)
        }
        Err(error) if corpus::hidden(&error) => {
            call.hidden_folder_witnesses()
                .insert(key, CachedFolderWitness::Hidden);
            Err(error)
        }
        Err(error) => Err(error),
    }
}

pub(super) fn hidden_note_project_pin(
    scope: &SpaceContext,
    selection: Option<&notarium_core::ports::ProviderSelection>,
) -> Option<FolderId> {
    scope
        .auth()
        .spaces()
        .get(&scope.scope().space_id)
        .and_then(|grant| grant.project_root.clone())
        .or_else(|| {
            selection?
                .project_only
                .as_ref()
                .map(|p| p.folder_id.clone())
        })
}

async fn ensure_project_skill_container_cached(
    call: &ToolCallContext<'_>,
    scope: &SpaceContext,
    project_id: &FolderId,
) -> Result<(Option<notarium_core::classes::ClassifiedMetadata>, bool), PortError> {
    let key = (scope.scope().space_id.clone(), project_id.clone());
    if let Some(cached) = call
        .witnessed_project_skill_containers
        .lock()
        .unwrap_or_else(|err| err.into_inner())
        .get(&key)
        .cloned()
    {
        return Ok((cached, false));
    }
    let abilities = call
        .registry
        .catalog
        .list_project_abilities(call.refresh_space(scope)?, vec![project_id.clone()])
        .await?;
    let meta = abilities
        .iter()
        .filter_map(|item| item.metadata.as_ref())
        .find(|meta| {
            meta.lifecycle() == Lifecycle::Active
                && meta.current_lifecycle() == Lifecycle::Active
                && (meta.class() == DocClass::Skill || meta.current_class() == DocClass::Skill)
        })
        .cloned();
    call.witnessed_project_skill_containers
        .lock()
        .unwrap_or_else(|err| err.into_inner())
        .insert(key, meta.clone());
    Ok((meta, true))
}

pub(super) async fn preload_hidden_note_containers(
    call: &ToolCallContext<'_>,
    scope: &SpaceContext,
    sources: &[notarium_core::classes::ClassifiedMetadata],
) -> Result<(), PortError> {
    let selection = call.provider_selection(scope).await?;
    let project_pin = hidden_note_project_pin(scope, selection.as_ref());
    let mut first_wave = Vec::with_capacity(sources.len());
    let mut fallbacks = Vec::new();
    for current in sources {
        current.can_view(scope.auth())?;
        corpus::admit_note_metadata_write(call, scope, current).await?;
        let is_skill =
            current.class() == DocClass::Skill || current.current_class() == DocClass::Skill;
        if is_skill {
            if selection
                .as_ref()
                .is_none_or(|s| !s.policy.allowed_classes.contains(&DocClass::Skill))
            {
                continue;
            }
            if let Some(project_id) = &project_pin {
                let (skill_meta, _) =
                    ensure_project_skill_container_cached(call, scope, project_id).await?;
                if skill_meta.is_none() {
                    continue;
                }
            } else if matches!(
                call.auth.kind(),
                notarium_core::auth::PrincipalKind::Keeper(_)
            ) {
                continue;
            }
        }
        if let Some(folder_id) = current.current_visible_parent(scope.auth()) {
            let parent = FolderRef {
                space_id: scope.scope().space_id.clone(),
                folder_id,
            };
            if let Some(project) = current.current_project() {
                fallbacks.push((corpus::folder_witness_key(&project_pin, &parent), project));
            }
            first_wave.push(parent);
        } else if let Some(project) = current.current_project() {
            first_wave.push(project);
        }
    }
    corpus::preload_folder_origins(call, scope, &project_pin, &first_wave).await?;
    // A visible parent is sufficient. Admitting its project would add an unused witness.
    let second_wave: Vec<_> = {
        let cache = call.hidden_folder_witnesses();
        fallbacks
            .into_iter()
            .filter_map(|(key, project)| {
                matches!(cache.get(&key), Some(CachedFolderWitness::Hidden)).then_some(project)
            })
            .collect()
    };
    corpus::preload_folder_origins(call, scope, &project_pin, &second_wave).await
}

pub(super) async fn witness_hidden_note_container(
    call: &ToolCallContext<'_>,
    scope: &SpaceContext,
    metadata: &notarium_core::classes::ClassifiedMetadata,
    reconfinement: corpus::ReadOnlyReconfinement,
) -> Result<(Option<FolderId>, SpaceContext), PortError> {
    metadata.can_view(scope.auth())?;
    let cp = call.egress_checkpoint();
    let outcome: Result<(Option<FolderId>, SpaceContext), PortError> = async {
        let mut did_async_rpc = false;
        let parent = metadata.current_visible_parent(scope.auth());
        let space_id = &scope.scope().space_id;
        let is_skill =
            metadata.class() == DocClass::Skill || metadata.current_class() == DocClass::Skill;
        let selection = call.provider_selection(scope).await?;
        let project_pin = hidden_note_project_pin(scope, selection.as_ref());
        if is_skill {
            if selection
                .as_ref()
                .is_none_or(|s| !s.policy.allowed_classes.contains(&DocClass::Skill))
            {
                return Err(DomainError::ResourceNotFound.into());
            }
            if let Some(project_id) = &project_pin {
                let (meta, fetched) =
                    ensure_project_skill_container_cached(call, scope, project_id).await?;
                did_async_rpc |= fetched;
                if let Some(meta) = &meta {
                    corpus::note_metadata(call, scope, meta).await?;
                } else {
                    return Err(DomainError::ResourceNotFound.into());
                }
            } else if matches!(
                call.auth.kind(),
                notarium_core::auth::PrincipalKind::Keeper(_)
            ) {
                return Err(DomainError::ResourceNotFound.into());
            } else {
                call.record_skill_space_witness(space_id)?;
            }
        }
        let project = metadata.current_project();
        if project.is_none() {
            // Unbound memory remains a Space service even under a marked root.
            corpus::admit_space_root_boundary(call, scope, None).await?;
            call.record_space_metadata_witness(space_id)?;
        }
        let mut resolved = None;
        let mut found_container = false;
        if let Some(folder_id) = parent {
            let parent = FolderRef {
                space_id: space_id.clone(),
                folder_id,
            };
            if !call
                .hidden_folder_witnesses()
                .contains_key(&corpus::folder_witness_key(&project_pin, &parent))
            {
                did_async_rpc = true;
            }
            match witness_cached_folder(call, scope, &project_pin, &parent).await {
                Ok(project_id) => {
                    resolved = project_id;
                    found_container = true;
                }
                Err(error) if corpus::hidden(&error) => {}
                Err(error) => return Err(error),
            }
        }
        if !found_container && let Some(project) = project {
            // Root children omit the parent. Replay can also outlive a folder
            // or the entire project, so require a currently admissible container.
            if !call
                .hidden_folder_witnesses()
                .contains_key(&corpus::folder_witness_key(&project_pin, &project))
            {
                did_async_rpc = true;
            }
            match witness_cached_folder(call, scope, &project_pin, &project).await {
                Ok(project_id) => {
                    resolved = project_id;
                }
                Err(error)
                    if corpus::hidden(&error) && scope.auth().can_access_space_wide(space_id) =>
                {
                    corpus::admit_space_root_boundary(call, scope, None).await?;
                    call.record_space_metadata_witness(space_id)?;
                }
                Err(error) => return Err(error),
            }
        }
        let post_scope = if did_async_rpc
            && call.is_in_app()
            && reconfinement == corpus::ReadOnlyReconfinement::Immediate
        {
            let refreshed = call
                .reconfine_post_write_keeping_caches(scope.clone())
                .await?;
            if metadata.can_view(refreshed.auth()).is_err()
                || !crate::mcp::egress_allowed_under_scope(
                    &refreshed,
                    &call.egress_delta_since(&cp),
                )
            {
                return Err(DomainError::ResourceNotFound.into());
            }
            refreshed
        } else {
            scope.clone()
        };
        Ok((resolved, post_scope))
    }
    .await;
    if outcome.is_err() {
        call.restore_egress(cp);
    }
    outcome
}

pub(in crate::mcp) fn finish_commit_receipt_error(
    label: &'static str,
    replayed: bool,
    error: PortError,
) -> PortError {
    // A follow-up read can detect a mismatched receipt even on a pure replay.
    match &error {
        PortError::Domain(DomainError::ValidationFailed { diagnostic })
            if diagnostic.reason == ValidationReason::SourceMismatch =>
        {
            post_commit_error(label, error)
        }
        PortError::Domain(_) if replayed => error,
        _ => post_commit_error(label, error),
    }
}

async fn receipt_result(
    call: &mut ToolCallContext<'_>,
    scope: SpaceContext,
    route: &NoteRoute,
    committed: Committed<NoteRevision>,
    outcome: &'static str,
    space_witness: SpaceWitness,
    pre_commit: &notarium_core::ports::BranchEgressScope,
) -> Result<Value, PortError> {
    read_note_receipt(
        call,
        &scope,
        route,
        &committed,
        outcome,
        space_witness,
        pre_commit,
    )
    .await
    .map(|(value, _)| value)
    .map_err(|error| {
        finish_commit_receipt_error(
            "notarium.mcp.note-receipt.v1",
            !call.has_real_commit(),
            call.collapse_hidden(error),
        )
    })
}

pub(in crate::mcp) fn check_note_receipt(
    label: &str,
    expected_scope: &HistoryScope,
    expected_note: &NoteId,
    receipt_scope: &HistoryScope,
    actual_note: &NoteId,
) -> Result<(), PortError> {
    expected_scope
        .check(receipt_scope)
        .map_err(|error| post_commit_error(label, error.into()))?;
    if actual_note != expected_note {
        return Err(post_commit_error(
            label,
            invalid(ValidationReason::SourceMismatch),
        ));
    }
    Ok(())
}

// Use the same live selection for the writer, any unpinned path probe and the destination.
async fn confine_note_receipt(
    call: &ToolCallContext<'_>,
    scope: SpaceContext,
    witness_space_metadata: bool,
) -> Result<SpaceContext, PortError> {
    let confined = call.confine_post_write_scope(scope).await?;
    if call.is_in_app() && witness_space_metadata {
        corpus::witness_space_metadata(call, &confined)?;
    }
    Ok(confined)
}

pub(super) async fn read_confined_note_receipt(
    call: &ToolCallContext<'_>,
    confined: &SpaceContext,
    hidden_fallback: Option<&SpaceContext>,
    note: &NoteId,
    committed: &Committed<NoteRevision>,
    outcome: &'static str,
) -> Result<(Value, Option<FolderId>, Option<FolderId>, SpaceContext), PortError> {
    const LABEL: &str = "notarium.mcp.note-receipt.v1";
    check_note_receipt(
        LABEL,
        confined.scope(),
        note,
        committed.receipt.scope(),
        &committed.value.note,
    )?;
    let mut meta_project = None;
    let mut container_project = None;
    let mut fresh_scope = confined.clone();
    if call.is_in_app() {
        let hidden = || async {
            let fallback = hidden_fallback.unwrap_or(confined);
            let (meta_project, container_project, fresh) =
                witness_hidden_note_receipt(call, fallback, note, committed).await?;
            Ok((
                json!({ "outcome": outcome }),
                meta_project,
                container_project,
                fresh,
            ))
        };
        if outcome == "trashed" {
            return hidden().await;
        }
        let read: Result<_, PortError> = async {
            let observed = metadata_snapshot(
                call,
                confined,
                note,
                Some(committed.value.revision.clone()),
                CausalBasis::Exact(ReceiptSet::new([committed.receipt.clone()])?),
            )
            .await?;
            let refreshed = call.confine_post_write_scope(confined.clone()).await?;
            corpus::note_metadata(call, &refreshed, &observed.metadata).await?;
            Ok((
                observed
                    .metadata
                    .current_project()
                    .map(|project| project.folder_id),
                refreshed,
            ))
        }
        .await;
        match read {
            Ok((live_project, refreshed)) => {
                meta_project = live_project.clone();
                container_project = live_project;
                fresh_scope = refreshed;
            }
            Err(error) if corpus::hidden(&error) => return hidden().await,
            Err(error) => return Err(error),
        }
    }
    Ok((
        json!({
            "noteId": committed.value.note,
            "versionToken": committed.value.revision,
            "outcome": outcome,
        }),
        meta_project,
        container_project,
        fresh_scope,
    ))
}

pub(super) fn route_allowed_in_scope(scope: &SpaceContext, route: &NoteRoute) -> bool {
    let space_id = &scope.scope().space_id;
    let class_allowed = scope
        .auth()
        .spaces()
        .get(space_id)
        .is_some_and(|grant| grant.read_classes.contains(&route.class));
    let project_allowed = match &route.project {
        Some(project) => scope.auth().can_access_project(space_id, project),
        None => scope.auth().can_access_space_wide(space_id),
    };
    class_allowed && project_allowed
}

async fn read_note_receipt(
    call: &ToolCallContext<'_>,
    scope: &SpaceContext,
    route: &NoteRoute,
    committed: &Committed<NoteRevision>,
    outcome: &'static str,
    space_witness: SpaceWitness,
    pre_commit: &notarium_core::ports::BranchEgressScope,
) -> Result<(Value, SpaceContext), PortError> {
    const LABEL: &str = "notarium.mcp.note-receipt.v1";
    check_note_receipt(
        LABEL,
        scope.scope(),
        &route.note,
        committed.receipt.scope(),
        &committed.value.note,
    )?;
    let confined =
        confine_note_receipt(call, scope.clone(), space_witness.requires_space_wide()).await?;
    if call.is_in_app() && !route_allowed_in_scope(&confined, route) {
        return Err(DomainError::ResourceNotFound.into());
    }
    let (value, meta_project, container_project, confined) =
        read_confined_note_receipt(call, &confined, None, &route.note, committed, outcome).await?;
    if call.is_in_app() {
        if !route_allowed_in_scope(&confined, route)
            || (space_witness.requires_space_wide()
                && !confined
                    .auth()
                    .can_access_space_wide(&confined.scope().space_id))
        {
            return Err(DomainError::ResourceNotFound.into());
        }
        let project_drifted = (meta_project != route.project || container_project != route.project)
            && (outcome != "trashed"
                || route.project.is_some()
                || meta_project != container_project);
        if space_witness.has_project_drift() || project_drifted {
            corpus::witness_folder_project_change(call, &confined)?;
        }
        if !crate::mcp::egress_allowed_under_scope(&confined, &call.egress_delta_since(pre_commit))
        {
            return Err(DomainError::ResourceNotFound.into());
        }
    }
    Ok((value, confined))
}

#[cfg(test)]
mod route_tests {
    use super::ProjectRoute;
    use notarium_core::{
        ids::{ContentDigest, FolderId, HistoryIncarnation, SpaceId},
        model::{FolderRef, HistoryScope},
    };

    #[test]
    fn project_route_rejects_journal_record_missing_leaf_prefix_digest() {
        let route = ProjectRoute {
            reference: FolderRef {
                space_id: SpaceId::from_bytes([1; 16]),
                folder_id: FolderId::from_bytes([2; 16]),
            },
            scope: HistoryScope {
                space_id: SpaceId::from_bytes([1; 16]),
                incarnation: HistoryIncarnation::from_bytes([3; 16]),
            },
            project_prefix_digest: (2, ContentDigest::from_bytes([4; 32])),
            leaf_prefix_digest: ContentDigest::from_bytes([5; 32]),
            space_metadata_probed: false,
        };
        let mut encoded = serde_json::to_value(&route).unwrap();
        encoded
            .as_object_mut()
            .unwrap()
            .remove("leaf_prefix_digest")
            .unwrap();
        let err = serde_json::from_value::<ProjectRoute>(encoded)
            .expect_err("ProjectRoute must require leaf_prefix_digest without a default");
        assert!(
            err.to_string().contains("leaf_prefix_digest"),
            "unexpected serde error: {err}"
        );
    }
}
