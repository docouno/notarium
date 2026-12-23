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

use super::{EgressTarget, ToolCallContext, ToolName, corpus, decode, invalid, session};

mod create;
mod edit;
mod proposal;

pub(super) use create::{batch_operational_error, post_commit_error};
pub(super) use proposal::{
    PreparedNoteAction, apply_proposal, describe_proposal, plan_proposal, preflight_move,
    preview_proposal, validate_proposal_input,
};

/// Resolve a project once under the grant that supplied the path. Store only
/// the stable reference, history and a digest of the displayed path prefix.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub(super) struct ProjectRoute {
    pub(super) reference: FolderRef,
    pub(super) scope: HistoryScope,
    project_prefix_digest: (u16, notarium_core::ids::ContentDigest),
}

impl ProjectRoute {
    pub(super) fn new(scope: &SpaceContext, project: ProjectInfo) -> Result<Self, PortError> {
        if project.folder.space_id != scope.scope().space_id {
            return Err(invalid(ValidationReason::ScopeMismatch));
        }
        Ok(Self {
            reference: project.folder,
            scope: scope.scope().clone(),
            project_prefix_digest: project_prefix_digest(&project.path)?,
        })
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub(in crate::mcp) struct NoteRoute {
    pub(super) scope: HistoryScope,
    pub(super) note: NoteId,
    pub(super) revision: RevisionId,
    pub(super) project: Option<FolderId>,
}

#[derive(Clone, Deserialize, Serialize)]
struct DirectNoteRoute {
    route: NoteRoute,
    // Rooted in the first admitted revision. No user text in the journal.
    proof: DirectProof,
}

#[derive(Clone, Deserialize, Serialize)]
enum DirectProof {
    None,
    Edit(ContentDigest),
    Rename {
        folder_page: bool,
    },
    Move {
        slug_digest: ContentDigest,
        base: Option<FolderId>,
        stripped_segments: u16,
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

/// Resolve a fresh mutation target using live facts.
async fn observe_note_with_class(
    call: &ToolCallContext<'_>,
    note: &NoteId,
    expected: Option<&RevisionId>,
) -> Result<(NoteRoute, SpaceContext, NoteMetadataSnapshot), PortError> {
    let (scope, catalog) = if let Some(pin) = call.auth.pinned_write_space() {
        let scope = session::space(call, pin).await?;
        let catalog = corpus::note_in_space_preflight(call, &scope, note).await?;
        (scope, catalog)
    } else {
        corpus::locate_note_preflight(call, note).await?
    };
    corpus::admit_note_write(call, &scope, &catalog).await?;
    authorize_note_write_with_witness(&scope, &catalog.facts, false, call, &scope, note, None)
        .await?;
    let current = metadata_snapshot(
        call,
        &scope,
        note,
        None,
        CausalBasis::Await(Default::default()),
    )
    .await?;
    if current.metadata.lifecycle() != Lifecycle::Active {
        return Err(DomainError::ResourceNotFound.into());
    }
    let revision = current.metadata.revision().clone();
    if expected.is_some_and(|expected| expected != &revision) {
        corpus::note_metadata(call, &scope, &current.metadata).await?;
        return Err(DomainError::RevisionConflict {
            current: revision,
            lineage: None,
        }
        .into());
    }
    Ok((
        NoteRoute {
            scope: scope.scope().clone(),
            note: note.clone(),
            revision,
            project: current.metadata.current_project().map(|p| p.folder_id),
        },
        scope,
        current,
    ))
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
pub(in crate::mcp) async fn authorize_note_write_with_witness(
    write_scope: &SpaceContext,
    facts: &ResourceFacts,
    proposal_class_check: bool,
    provider: &ToolCallContext<'_>,
    provider_scope: &SpaceContext,
    note: &NoteId,
    known_metadata: Option<&notarium_core::classes::ClassifiedMetadata>,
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
    witness_note_write_rejection(
        provider,
        provider_scope,
        note,
        known_metadata,
        write_scope
            .auth()
            .authorize_space_write(&facts.space)
            .is_ok(),
        &error,
    )
    .await?;
    Err(error)
}

pub(in crate::mcp) async fn witness_note_write_rejection(
    provider: &ToolCallContext<'_>,
    provider_scope: &SpaceContext,
    note: &NoteId,
    known_metadata: Option<&notarium_core::classes::ClassifiedMetadata>,
    space_writable: bool,
    error: &PortError,
) -> Result<(), PortError> {
    if !provider.is_in_app() {
        return Ok(());
    }
    let is_primary = provider.auth.pinned_write_space() == Some(&provider_scope.scope().space_id);
    match error {
        PortError::Domain(DomainError::AbilityWriteForbidden) => {
            if is_primary {
                record_known_or_id_note_witness(provider, provider_scope, note, known_metadata)
                    .await?;
            } else {
                provider.record_skill_space_witness(&provider_scope.scope().space_id)?;
            }
        }
        PortError::Domain(DomainError::SpaceReadOnly) if space_writable => {
            record_known_or_id_note_witness(provider, provider_scope, note, known_metadata).await?;
        }
        _ => {}
    }
    Ok(())
}

async fn record_known_or_id_note_witness(
    provider: &ToolCallContext<'_>,
    provider_scope: &SpaceContext,
    note: &NoteId,
    known_metadata: Option<&notarium_core::classes::ClassifiedMetadata>,
) -> Result<(), PortError> {
    if let Some(meta) = known_metadata {
        corpus::note_metadata(provider, provider_scope, meta)
            .await
            .map_err(|err| provider.collapse_hidden(err))
    } else {
        corpus::record_note_origin_by_id(provider, provider_scope, note)
            .await
            .map_err(|err| provider.collapse_hidden(err))
    }
}

/// Record an exact `InAppProvider` source-note (or locked/conflicting
/// destination folder) egress witness when a canonical commit or replay fails
/// with a note/folder-discriminating domain error (`RevisionConflict`,
/// `AbilityWriteForbidden`, `PathConflict`, per-note/per-folder `SpaceReadOnly`
/// in a writable Space, or authored-wikilink self-claim `InvalidQuery`).
///
/// Callers should pass the post-write scope returned by `call.post_write_scope`
/// so authorization checks reflect post-fencing role/project/class narrowing
/// without retaining `RevocationLease`.
pub(in crate::mcp) async fn witness_commit_note_error(
    call: &ToolCallContext<'_>,
    fenced_scope: &SpaceContext,
    note: &NoteId,
    error: &PortError,
    authored_link_self_claim: bool,
    destination: Option<(&Option<FolderId>, &str)>,
) -> Result<(), PortError> {
    if !call.is_in_app() {
        return Ok(());
    }
    let post_scope = call
        .post_write_scope(fenced_scope)
        .map_err(|err| call.collapse_hidden(err))?;
    match error {
        PortError::Domain(DomainError::RevisionConflict { .. })
        | PortError::Domain(DomainError::AbilityWriteForbidden) => {
            corpus::record_note_origin_by_id(call, &post_scope, note)
                .await
                .map_err(|err| call.collapse_hidden(err))?;
        }
        PortError::Domain(DomainError::PathConflict { target }) => {
            corpus::record_note_origin_by_id(call, &post_scope, note)
                .await
                .map_err(|err| call.collapse_hidden(err))?;
            if let Some((base, suffix)) = destination {
                corpus::record_nearest_live_folder_origin(call, &post_scope, base.clone(), suffix)
                    .await?;
            } else if let Some(parent_id) = &target.parent {
                let parent_ref = FolderRef {
                    space_id: target.space_id.clone(),
                    folder_id: parent_id.clone(),
                };
                corpus::record_folder_origin(call, &post_scope, &parent_ref)
                    .await
                    .map_err(|err| call.collapse_hidden(err))?;
            } else {
                corpus::record_nearest_live_folder_origin(call, &post_scope, None, "").await?;
            }
        }
        PortError::Domain(DomainError::ValidationFailed { diagnostic })
            if authored_link_self_claim && diagnostic.reason == ValidationReason::InvalidQuery =>
        {
            corpus::record_note_origin_by_id(call, &post_scope, note)
                .await
                .map_err(|err| call.collapse_hidden(err))?;
        }
        PortError::Domain(DomainError::ValidationFailed { diagnostic })
            if matches!(
                diagnostic.reason,
                ValidationReason::InvalidPathComponent | ValidationReason::InvalidAuthority
            ) =>
        {
            corpus::record_note_origin_by_id(call, &post_scope, note)
                .await
                .map_err(|err| call.collapse_hidden(err))?;
            if let Some((base, suffix)) = destination {
                corpus::record_nearest_live_folder_origin(call, &post_scope, base.clone(), suffix)
                    .await?;
            }
        }
        PortError::Domain(DomainError::SpaceReadOnly) => {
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
            let space_writable = observed
                .metadata
                .authorize_current_space_write(post_scope.auth())
                .is_ok();
            if !space_writable {
                return Ok(());
            }
            corpus::note_metadata(call, &post_scope, &observed.metadata)
                .await
                .map_err(|err| call.collapse_hidden(err))?;
            if let Some((base, suffix)) = destination
                && !matches!(
                    authorize_metadata_note_write(&post_scope, &observed.metadata),
                    Err(PortError::Domain(DomainError::SpaceReadOnly))
                )
            {
                corpus::record_nearest_live_folder_origin(call, &post_scope, base.clone(), suffix)
                    .await?;
            }
        }
        _ => {}
    }
    Ok(())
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

pub(in crate::mcp) async fn authorize_metadata_note_write_with_witness(
    call: &ToolCallContext<'_>,
    scope: &SpaceContext,
    note: &NoteId,
    metadata: &notarium_core::classes::ClassifiedMetadata,
) -> Result<(), PortError> {
    if let Err(error) = authorize_metadata_note_write(scope, metadata) {
        let space_writable = metadata.authorize_current_space_write(scope.auth()).is_ok();
        witness_note_write_rejection(call, scope, note, Some(metadata), space_writable, &error)
            .await?;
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
) -> Result<bool, PortError> {
    verify_note_replay_write_inner(call, scope, note, allow_absent, causal, false).await
}

pub(super) async fn verify_proposal_note_replay_write(
    call: &ToolCallContext<'_>,
    scope: &SpaceContext,
    note: &NoteId,
    allow_absent: bool,
    causal: CausalBasis,
) -> Result<bool, PortError> {
    verify_note_replay_write_inner(call, scope, note, allow_absent, causal, true).await
}

async fn verify_note_replay_write_inner(
    call: &ToolCallContext<'_>,
    scope: &SpaceContext,
    note: &NoteId,
    allow_absent: bool,
    causal: CausalBasis,
    proposal_only: bool,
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
    if matches!(call.target, EgressTarget::InAppProvider { .. }) {
        corpus::admit_note_metadata_write(call, scope, &observed.metadata).await?;
    }
    if proposal_only {
        authorize_proposal_note_class(observed.metadata.class())?;
        authorize_proposal_note_class(observed.metadata.current_class())?;
    }
    authorize_metadata_note_write_with_witness(call, scope, note, &observed.metadata).await?;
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

pub(super) async fn route_for_edit(
    call: &ToolCallContext<'_>,
    input: &edit::EditInput,
) -> Result<
    (
        NoteRoute,
        ContentDigest,
        bool,
        Option<Box<FreshEditPrecheck>>,
    ),
    PortError,
> {
    let (route, trashed_replay, fresh) = route_inner(
        call,
        &input.note,
        input.version_token.as_ref(),
        RoutePrecheck::Edit { input },
    )
    .await?;
    let DirectProof::Edit(digest) = route.proof else {
        return Err(invalid(ValidationReason::SourceMismatch));
    };
    Ok((route.route, digest, trashed_replay, fresh))
}

async fn route_for_rename(
    call: &ToolCallContext<'_>,
    note: &NoteId,
    title: &str,
) -> Result<(NoteRoute, bool), PortError> {
    let (route, _, _) = route_inner(call, note, None, RoutePrecheck::Rename { title }).await?;
    let DirectProof::Rename { folder_page } = route.proof else {
        return Err(invalid(ValidationReason::SourceMismatch));
    };
    Ok((route.route, folder_page))
}

async fn route_for_delete(
    call: &ToolCallContext<'_>,
    note: &NoteId,
) -> Result<NoteRoute, PortError> {
    route_inner(call, note, None, RoutePrecheck::None)
        .await
        .map(|(route, _, _)| route.route)
}

async fn route_inner(
    call: &ToolCallContext<'_>,
    note: &NoteId,
    expected: Option<&RevisionId>,
    precheck: RoutePrecheck<'_>,
) -> Result<(DirectNoteRoute, bool, Option<Box<FreshEditPrecheck>>), PortError> {
    let mut fresh_data: Option<Box<FreshEditPrecheck>> = None;
    let fresh_slot = &mut fresh_data;
    let (saved, replayed): (DirectNoteRoute, bool) = call
        .journal_plan("note_route", || async move {
            let (route, scope, current) = observe_note_with_class(call, note, expected).await?;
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
                    let (anchor, tail) = match corpus::authorize_nearest_folder_write(
                        call,
                        &scope,
                        &scope,
                        base.clone(),
                        &suffix,
                        class,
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
                                PortError::Domain(DomainError::ValidationFailed { diagnostic }) => {
                                    matches!(
                                        diagnostic.reason,
                                        ValidationReason::InvalidPathComponent
                                            | ValidationReason::InvalidAuthority
                                    )
                                }
                                _ => false,
                            };
                            if witness_source {
                                corpus::note_metadata(call, &scope, &current.metadata)
                                    .await
                                    .map_err(|err| call.collapse_hidden(err))?;
                            }
                            return Err(error);
                        }
                    };
                    if let Err(error) = note_destination_project(&scope, &anchor, &tail, class) {
                        if matches!(
                            error,
                            PortError::Domain(DomainError::ValidationFailed { ref diagnostic })
                                if matches!(
                                    diagnostic.reason,
                                    ValidationReason::InvalidPathComponent
                                        | ValidationReason::InvalidAuthority
                                )
                        ) {
                            corpus::note_metadata(call, &scope, &current.metadata)
                                .await
                                .map_err(|err| call.collapse_hidden(err))?;
                            corpus::record_folder_origin(call, &scope, &anchor.reference)
                                .await
                                .map_err(|err| call.collapse_hidden(err))?;
                        }
                        return Err(error);
                    }
                    let stripped_segments = segment_count(destination)?
                        .checked_sub(segment_count(&suffix)?)
                        .ok_or_else(|| invalid(ValidationReason::InvalidPathComponent))?;
                    DirectProof::Move {
                        slug_digest,
                        base,
                        stripped_segments,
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
                    let source =
                        corpus::note_document(call, &read_scope, &observed.document).await?;
                    let (plan, schema_revision) = if input.edits_view() {
                        let schema = call
                            .registry
                            .engine
                            .space_schema_snapshot(call.refresh_space(&read_scope)?, None)
                            .await?;
                        let plan = input.plan(
                            &source,
                            observed.document.class(),
                            &route,
                            &schema.fields,
                        )?;
                        (plan, schema.revision)
                    } else {
                        let plan = input.plan(
                            &source,
                            observed.document.class(),
                            &route,
                            &std::collections::BTreeMap::new(),
                        )?;
                        (plan, None)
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
        .await?;
    let route = &saved.route;
    if replayed {
        fresh_data = None;
    }
    if &route.note != note || expected.is_some_and(|revision| revision != &route.revision) {
        return Err(invalid(ValidationReason::SourceMismatch));
    }
    let mut trashed_replay = false;
    if matches!(call.target, EgressTarget::InAppProvider { .. }) {
        if call
            .auth
            .pinned_write_space()
            .is_some_and(|pin| pin != &route.scope.space_id)
        {
            return Err(DomainError::SpaceReadOnly.into());
        }
        let scope = call.confined_space(route.scope.clone()).await?;
        match corpus::note_in_space(call, &scope, &route.note).await {
            Ok(catalog) => {
                corpus::admit_note_write(call, &scope, &catalog).await?;
                authorize_note_write_with_witness(
                    &scope,
                    &catalog.facts,
                    false,
                    call,
                    &scope,
                    &route.note,
                    None,
                )
                .await?;
            }
            Err(PortError::Domain(DomainError::ResourceNotFound)) if replayed => {
                let observed = metadata_snapshot(
                    call,
                    &scope,
                    &route.note,
                    None,
                    CausalBasis::Await(Default::default()),
                )
                .await?;
                if observed.metadata.lifecycle() != Lifecycle::Trashed {
                    return Err(DomainError::ResourceNotFound.into());
                }
                corpus::admit_note_metadata_write(call, &scope, &observed.metadata).await?;
                authorize_metadata_note_write_with_witness(
                    call,
                    &scope,
                    &route.note,
                    &observed.metadata,
                )
                .await?;
                trashed_replay = true;
            }
            Err(error) => return Err(error),
        }
    } else if replayed {
        let scope = call.confined_space(route.scope.clone()).await?;
        match corpus::note_in_space(call, &scope, &route.note).await {
            Ok(catalog) => {
                authorize_note_write(&scope, &catalog.facts)?;
            }
            Err(PortError::Domain(DomainError::ResourceNotFound)) => {
                let observed = metadata_snapshot(
                    call,
                    &scope,
                    &route.note,
                    None,
                    CausalBasis::Await(Default::default()),
                )
                .await?;
                authorize_metadata_note_write(&scope, &observed.metadata)?;
                if observed.metadata.lifecycle() == Lifecycle::Trashed {
                    trashed_replay = true;
                }
            }
            Err(error) => return Err(error),
        }
    }
    Ok((saved, trashed_replay, fresh_data))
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
    let route = route_for_delete(call, &input.note).await?;
    let scope = call.confined_space(route.scope.clone()).await?;
    let parent_id = if matches!(call.target, EgressTarget::InAppProvider { .. }) {
        match metadata_snapshot(
            call,
            &scope,
            &route.note,
            None,
            CausalBasis::Await(Default::default()),
        )
        .await
        {
            Ok(observed) => observed.parent,
            Err(error) if corpus::hidden(&error) => None,
            Err(error) => return Err(error),
        }
    } else {
        None
    };
    let command = Mutation {
        identity: call.command_identity(&route.scope, "trash_note", 0),
        preconditions: preconditions(&route),
        input: DeleteNote {
            note: route.note.clone(),
            disposition: DeleteDisposition::Trash,
        },
    };
    let writer = call.corpus_writer(scope.clone()).await?;
    let post_scope = call.post_write_scope(&writer)?;
    let committed = match call.registry.engine.delete_note(writer, command).await {
        Ok(committed) => committed,
        Err(error) => {
            witness_commit_note_error(call, &post_scope, &route.note, &error, false, None).await?;
            return Err(error);
        }
    };
    call.mark_committed();
    if call.is_in_app() {
        let mut emit_parent = true;
        if route.project.is_none() {
            match corpus::admit_space_root_boundary(call, &post_scope, None).await {
                Ok(()) => {
                    if let Err(error) =
                        call.record_space_metadata_witness(&post_scope.scope().space_id)
                    {
                        return Err(post_commit_error("notarium.mcp.note-receipt.v1", error));
                    }
                }
                Err(error) if corpus::hidden(&error) => {
                    emit_parent = false;
                }
                Err(error) => {
                    return Err(post_commit_error("notarium.mcp.note-receipt.v1", error));
                }
            }
        }
        if emit_parent && let Some(parent_id) = parent_id {
            let parent_ref = FolderRef {
                space_id: post_scope.scope().space_id.clone(),
                folder_id: parent_id,
            };
            if let Err(error) = corpus::record_folder_origin(call, &post_scope, &parent_ref).await
                && !corpus::hidden(&error)
            {
                return Err(post_commit_error("notarium.mcp.note-receipt.v1", error));
            }
        }
    }
    receipt_result(call, post_scope, &route.note, committed, "trashed").await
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
            if matches!(
                error,
                PortError::Domain(DomainError::ValidationFailed { ref diagnostic })
                    if matches!(
                        diagnostic.reason,
                        ValidationReason::InvalidPathComponent | ValidationReason::InvalidAuthority
                    )
            ) {
                corpus::record_folder_origin(call, scope, &anchor.reference)
                    .await
                    .map_err(|err| call.collapse_hidden(err))?;
            }
            return Err(error);
        }
    };
    corpus::admit_folder_write(call, scope, &anchor.reference, project, class).await
}

fn normalized_prefix_digest(segments: &[&str]) -> notarium_core::ids::ContentDigest {
    let mut hasher = blake3::Hasher::new();
    hasher.update(b"notarium.mcp.project-prefix.v1\0");
    hasher.update(&(segments.len() as u64).to_le_bytes());
    for seg in segments {
        let key = notarium_syntax::unicode::lookup_key(seg);
        hasher.update(&(key.len() as u64).to_le_bytes());
        hasher.update(key.as_bytes());
    }
    notarium_core::ids::ContentDigest::from_bytes(*hasher.finalize().as_bytes())
}

fn project_prefix_digest(
    path: &str,
) -> Result<(u16, notarium_core::ids::ContentDigest), PortError> {
    let segments: Vec<&str> = path.split('/').filter(|seg| !seg.is_empty()).collect();
    let count = u16::try_from(segments.len())
        .map_err(|_| invalid(ValidationReason::InvalidPathComponent))?;
    Ok((count, normalized_prefix_digest(&segments)))
}

/// Prefer a live relative folder over stripping an optional pasted prefix.
/// Resolve ambiguity with the original reader's visibility. A narrower
/// writer grant can hide a live nested project and redirect a write.
async fn resolve_create_path_suffix(
    call: &ToolCallContext<'_>,
    project: &ProjectRoute,
    raw_path: &str,
) -> Result<String, PortError> {
    let (count, expected) = project.project_prefix_digest;
    if count == 0 || raw_path.is_empty() {
        return Ok(raw_path.to_owned());
    }
    let parts: Vec<_> = raw_path.split('/').collect();
    let count = usize::from(count);
    let Some((prefix, suffix)) = parts.split_at_checked(count) else {
        return Ok(raw_path.to_owned());
    };
    if normalized_prefix_digest(prefix) != expected {
        return Ok(raw_path.to_owned());
    }
    // A historical alias is not a live child. Verify both the depth below
    // this project and the actual component names in one lookup.
    let scope = &call.confined_space(project.scope.clone()).await?;
    let project_id = &project.reference.folder_id;
    let prefix_live = call
        .registry
        .engine
        .resolve_folder_path(
            call.refresh_space(scope)?,
            Some(project_id.clone()),
            prefix.join("/"),
        )
        .await?
        .is_some_and(|folder| {
            use notarium_syntax::unicode::lookup_key;
            folder.ancestor_folders.get(count) == Some(project_id)
                && folder
                    .path
                    .rsplit('/')
                    .take(count)
                    .map(lookup_key)
                    .eq(prefix.iter().rev().map(|part| lookup_key(part)))
        });
    let stripped = suffix.join("/");
    if !prefix_live {
        return Ok(stripped);
    }
    if stripped.is_empty() {
        return Ok(raw_path.to_owned());
    }
    let (_, raw_tail) =
        corpus::resolve_nearest_live_folder(call, scope, Some(project_id.clone()), raw_path)
            .await?;
    let raw_missing = segment_count(&raw_tail)?;
    if raw_missing == 0 {
        return Ok(raw_path.to_owned());
    }
    if usize::from(raw_missing) > suffix.len() {
        return Ok(stripped);
    }
    let (_, stripped_tail) =
        corpus::resolve_nearest_live_folder(call, scope, Some(project_id.clone()), &stripped)
            .await?;
    let stripped_missing = segment_count(&stripped_tail)?;
    if raw_missing <= stripped_missing {
        Ok(raw_path.to_owned())
    } else {
        Ok(stripped)
    }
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
            let trashed_account =
                notarium_core::ports::AccountContext::new(scope.auth().clone(), call.budget());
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
    const LABEL: &str = "notarium.mcp.move-note.v1";
    let folder = clean_path(&input.to_folder)?;
    let (route, trashed_replay, _) = route_inner(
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
            },
    } = route
    else {
        return Err(invalid(ValidationReason::SourceMismatch));
    };
    let (scope, before) = route_metadata_snapshot(call, &route).await?;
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
        if matches!(
            error,
            PortError::Domain(DomainError::ValidationFailed { ref diagnostic })
                if matches!(
                    diagnostic.reason,
                    ValidationReason::InvalidPathComponent | ValidationReason::InvalidAuthority
                )
        ) {
            corpus::note_metadata(call, &scope, &before.metadata)
                .await
                .map_err(|err| call.collapse_hidden(err))?;
        }
        return Err(error);
    }
    let destination = if suffix.is_empty() {
        notarium_core::ports::NoteDestination::Existing(base.clone())
    } else {
        notarium_core::ports::NoteDestination::EnsureSuffix {
            base: base.clone(),
            suffix: suffix.clone(),
        }
    };
    let writer = call.corpus_writer(scope.clone()).await?;
    let post_scope = call.post_write_scope(&writer)?;
    if changed_base || before.metadata.revision() != &route.revision {
        let replayed = match call
            .registry
            .engine
            .replay_note_write(
                writer.clone(),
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
                drop(writer);
                witness_commit_note_error(
                    call,
                    &post_scope,
                    &route.note,
                    &error,
                    false,
                    Some((&base, &suffix)),
                )
                .await?;
                return Err(error);
            }
        };
        if let Some(committed) = replayed {
            drop(writer);
            call.mark_committed();
            return receipt_result(call, post_scope, &route.note, committed, "moved")
                .await
                .map_err(|error| post_commit_error(LABEL, error));
        }
    }
    if changed_base {
        drop(writer);
        return Err(DomainError::ResourceNotFound.into());
    }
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
            witness_commit_note_error(
                call,
                &post_scope,
                &route.note,
                &error,
                false,
                Some((&base, &suffix)),
            )
            .await?;
            return Err(error);
        }
    };
    call.mark_committed();
    let committed = Committed {
        value: committed.value.note_revision(),
        receipt: committed.receipt,
        replayed: committed.replayed,
    };
    receipt_result(call, post_scope, &route.note, committed, "moved")
        .await
        .map_err(|error| post_commit_error(LABEL, error))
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
    let title = validated_title(&input.title)?;
    let (route, folder_page) = route_for_rename(call, &input.target.note, &title).await?;
    let scope = call.confined_space(route.scope.clone()).await?;
    // Trashing a cover clears the live binding. Replay the original command
    // after authorizing the current note, including when it is in the trash.
    let slug = if folder_page {
        "index".to_owned()
    } else {
        generated_slug(&title, &route.note)
    };
    let writer = call.corpus_writer(scope.clone()).await?;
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
            witness_commit_note_error(call, &post_scope, &route.note, &error, false, None).await?;
            return Err(error);
        }
    };
    call.mark_committed();
    receipt_result(call, post_scope, &route.note, committed, "renamed").await
}

async fn receipt_result(
    call: &mut ToolCallContext<'_>,
    scope: SpaceContext,
    note: &NoteId,
    committed: Committed<NoteRevision>,
    outcome: &'static str,
) -> Result<Value, PortError> {
    const LABEL: &str = "notarium.mcp.note-receipt.v1";
    scope
        .scope()
        .check(committed.receipt.scope())
        .map_err(|error| post_commit_error(LABEL, error.into()))?;
    if &committed.value.note != note {
        return Err(post_commit_error(
            LABEL,
            invalid(ValidationReason::SourceMismatch),
        ));
    }
    if matches!(call.target, EgressTarget::InAppProvider { .. }) {
        if outcome == "trashed" {
            return Ok(json!({ "outcome": outcome }));
        }
        let read = async {
            let observed = metadata_snapshot(
                call,
                &scope,
                note,
                Some(committed.value.revision.clone()),
                CausalBasis::Exact(ReceiptSet::new([committed.receipt])?),
            )
            .await?;
            corpus::note_metadata(call, &scope, &observed.metadata).await
        }
        .await;
        if let Err(error) = read {
            if corpus::hidden(&error) {
                tracing::debug!(code = error.code(), "note receipt metadata unavailable");
                return Ok(json!({ "outcome": outcome }));
            }
            return Err(post_commit_error(LABEL, error));
        }
    }
    Ok(json!({
        "noteId": committed.value.note,
        "versionToken": committed.value.revision,
        "outcome": outcome,
    }))
}
