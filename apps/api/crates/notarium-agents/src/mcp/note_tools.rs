use notarium_core::{
    DomainError,
    auth::ResourceFacts,
    classes::DocClass,
    error::{PortError, ValidationReason},
    ids::{ContentDigest, FolderId, NoteId, RevisionId},
    model::{FolderRef, HistoryScope, Lifecycle, NoteRef},
    ports::{
        ClassEgressScope, Committed, DeleteDisposition, DeleteNote, FolderEgressScope,
        FolderSnapshot, GetNote, Mutation, NoteMetadataSnapshot, NoteRevision, NoteSnapshot,
        Preconditions, ProjectInfo, RenameNote, SpaceContext,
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

/// Resolve a fresh mutation target using live facts.
async fn observe_note_with_class(
    call: &ToolCallContext<'_>,
    note: &NoteId,
    expected: Option<&RevisionId>,
    record_note_egress: bool,
) -> Result<(NoteRoute, SpaceContext, NoteMetadataSnapshot), PortError> {
    let (scope, catalog) = if let Some(pin) = call.auth.pinned_write_space() {
        let scope = session::space(call, pin).await?;
        scope.auth().authorize_space_write_static(pin)?;
        let catalog = corpus::note_in_space_preflight(call, &scope, note).await?;
        (scope, catalog)
    } else {
        corpus::locate_note_preflight(call, note).await?
    };
    corpus::admit_note_write(call, &scope, &catalog).await?;
    call.record_class_scope(ClassEgressScope {
        space_id: scope.scope().space_id.clone(),
        project: catalog.facts.project.clone(),
        class: catalog.facts.class,
    })?;
    authorize_note_write(&scope, &catalog.facts)?;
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
    if call.is_in_app() && !route_allowed_in_scope(&scope, &route) {
        return Err(DomainError::ResourceNotFound.into());
    }
    if record_note_egress {
        call.record_note_metadata(&current.metadata)?;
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
        call.record_note_metadata(&observed.metadata)?;
    }
    if proposal_only {
        authorize_proposal_note_class(observed.metadata.class())?;
        authorize_proposal_note_class(observed.metadata.current_class())?;
    }
    authorize_metadata_note_write(scope, &observed.metadata)?;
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
    trashed_replay: bool,
    fresh_data: Option<Box<FreshEditPrecheck>>,
}

pub(super) struct RoutedEdit {
    pub(super) route: NoteRoute,
    pub(super) digest: ContentDigest,
    pub(super) trashed_replay: bool,
    pub(super) fresh_data: Option<Box<FreshEditPrecheck>>,
}

pub(super) async fn route_for_edit(
    call: &ToolCallContext<'_>,
    input: &edit::EditInput,
) -> Result<RoutedEdit, PortError> {
    let RoutedDirectNote {
        saved,
        trashed_replay,
        fresh_data,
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
    })
}

async fn route_for_rename(
    call: &ToolCallContext<'_>,
    note: &NoteId,
    title: &str,
) -> Result<(NoteRoute, bool), PortError> {
    let routed = route_inner(call, note, None, RoutePrecheck::Rename { title }).await?;
    let DirectProof::Rename { folder_page } = routed.saved.proof else {
        return Err(invalid(ValidationReason::SourceMismatch));
    };
    Ok((routed.saved.route, folder_page))
}

async fn route_for_delete(
    call: &ToolCallContext<'_>,
    note: &NoteId,
) -> Result<NoteRoute, PortError> {
    let routed = route_inner(call, note, None, RoutePrecheck::None).await?;
    if !matches!(routed.saved.proof, DirectProof::None) {
        return Err(invalid(ValidationReason::SourceMismatch));
    }
    Ok(routed.saved.route)
}

async fn route_inner(
    call: &ToolCallContext<'_>,
    note: &NoteId,
    expected: Option<&RevisionId>,
    precheck: RoutePrecheck<'_>,
) -> Result<RoutedDirectNote, PortError> {
    let mut fresh_data: Option<Box<FreshEditPrecheck>> = None;
    let fresh_slot = &mut fresh_data;
    let (saved, replayed): (DirectNoteRoute, bool) = call
        .journal_plan("note_route", || async move {
            let record_note_egress = !matches!(precheck, RoutePrecheck::None);
            let (route, scope, current) =
                observe_note_with_class(call, note, expected, record_note_egress).await?;
            let proof = match precheck {
                RoutePrecheck::None => DirectProof::None,
                RoutePrecheck::Move { destination } => {
                    if current.fixed_memory {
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
                    let (anchor, tail, anchor_drifted) = corpus::authorize_nearest_folder_write(
                        call,
                        &scope,
                        &scope,
                        base.clone(),
                        &suffix,
                        class,
                    )
                    .await?;
                    let dest_project = note_destination_project(&scope, &anchor, &tail, class)?;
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
                    if space_metadata_probed {
                        corpus::witness_space_metadata(call, &scope)?;
                    }
                    if call.is_in_app() {
                        call.record_class_scope(ClassEgressScope {
                            space_id: route.scope.space_id.clone(),
                            project: dest_project.cloned(),
                            class,
                        })?;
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
                    let plan = input.plan(&source, observed.document.class(), &route, fields)?;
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
    let mut trashed_replay = false;
    if call.is_in_app() {
        call.invalidate_provider_selection(&saved.route.scope.space_id);
    }
    let scope = call.confined_space(saved.route.scope.clone()).await?;
    call.authorize_space_write(&scope)?;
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
    let space_metadata_probed = matches!(
        saved.proof,
        DirectProof::Move {
            space_metadata_probed: true,
            ..
        }
    );
    if space_metadata_probed
        && !scope
            .auth()
            .can_access_space_wide(&saved.route.scope.space_id)
    {
        return Err(DomainError::ResourceNotFound.into());
    }
    let in_app = call.is_in_app();
    if in_app || replayed {
        match corpus::note_in_space(call, &scope, &saved.route.note).await {
            Ok(catalog) => {
                if in_app {
                    if !replayed
                        && matches!(saved.proof, DirectProof::Edit(_))
                        && catalog.facts.project != saved.route.project
                    {
                        fresh_data = None;
                    }
                    corpus::admit_note_write(call, &scope, &catalog).await?;
                    call.record_class_scope(ClassEgressScope {
                        space_id: scope.scope().space_id.clone(),
                        project: catalog.facts.project.clone(),
                        class: catalog.facts.class,
                    })?;
                    if matches!(saved.proof, DirectProof::None) {
                        call.record_folder_scope(FolderEgressScope {
                            space_id: scope.scope().space_id.clone(),
                            project: catalog.facts.project.clone(),
                        })?;
                    }
                }
                authorize_note_write(&scope, &catalog.facts)?;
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
                    call.record_note_metadata(&observed.metadata)?;
                    if matches!(saved.proof, DirectProof::None) {
                        call.record_folder_scope(FolderEgressScope {
                            space_id: scope.scope().space_id.clone(),
                            project: observed
                                .metadata
                                .current_project()
                                .map(|folder| folder.folder_id),
                        })?;
                    }
                }
                authorize_metadata_note_write(&scope, &observed.metadata)?;
            }
            Err(error) => return Err(error),
        }
    }
    if space_metadata_probed {
        corpus::witness_space_metadata(call, &scope)?;
    }
    Ok(RoutedDirectNote {
        saved,
        trashed_replay,
        fresh_data,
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
    let route = route_for_delete(call, &input.note).await?;
    let scope = call.confined_space(route.scope.clone()).await?;
    let command = Mutation {
        identity: call.command_identity(&route.scope, "trash_note", 0),
        preconditions: preconditions(&route),
        input: DeleteNote {
            note: route.note.clone(),
            disposition: DeleteDisposition::Trash,
        },
    };
    let writer = call.corpus_writer(scope).await?;
    let post_scope = call.post_write_scope(&writer)?;
    let committed = call.registry.engine.delete_note(writer, command).await?;
    call.mark_write_outcome(committed.replayed);
    receipt_result(call, post_scope, &route, committed, "trashed").await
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
    let project = note_destination_project(scope, &anchor, &tail, class)?;
    corpus::admit_folder_write(call, scope, &anchor.reference, project, class).await?;
    call.record_folder_scope(FolderEgressScope {
        space_id: scope.scope().space_id.clone(),
        project: project.cloned(),
    })?;
    call.record_class_scope(ClassEgressScope {
        space_id: scope.scope().space_id.clone(),
        project: project.cloned(),
        class,
    })?;
    Ok(())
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
                .await?;
            call.record_folder_scope(FolderEgressScope {
                space_id: scope.scope().space_id.clone(),
                project: trashed.project.clone(),
            })?;
            call.record_class_scope(ClassEgressScope {
                space_id: scope.scope().space_id.clone(),
                project: trashed.project,
                class,
            })?;
            Ok(())
        }
        Err(error) => Err(error),
    }
}

async fn move_note(call: &mut ToolCallContext<'_>, input: MoveInput) -> Result<Value, PortError> {
    let folder = clean_path(&input.to_folder)?;
    let RoutedDirectNote {
        saved,
        trashed_replay,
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
    if !changed_base {
        admit_destination_anchor_for_replay(
            call,
            &scope,
            &base,
            &suffix,
            class,
            base.is_some() || trashed_replay,
        )
        .await?;
    }
    let destination = if suffix.is_empty() {
        notarium_core::ports::NoteDestination::Existing(base.clone())
    } else {
        notarium_core::ports::NoteDestination::EnsureSuffix {
            base: base.clone(),
            suffix: suffix.clone(),
        }
    };
    if changed_base || before.metadata.revision() != &route.revision {
        let writer = call.corpus_writer(scope.clone()).await?;
        let post_scope = call.post_write_scope(&writer)?;
        if let Some(committed) = call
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
            .await?
        {
            call.mark_write_outcome(committed.replayed);
            return receipt_result(call, post_scope, &route, committed, "moved").await;
        }
        if changed_base {
            return Err(DomainError::ResourceNotFound.into());
        }
    }
    let writer = call.corpus_writer(scope).await?;
    let post_scope = call.post_write_scope(&writer)?;
    let slug = note_slug(before.provenance.as_ref())?;
    let committed = call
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
        .await?;
    call.mark_write_outcome(committed.replayed);
    let committed = Committed {
        value: committed.value.note_revision(),
        receipt: committed.receipt,
        replayed: committed.replayed,
    };
    receipt_result(call, post_scope, &route, committed, "moved").await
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
    let writer = call.corpus_writer(scope).await?;
    let post_scope = call.post_write_scope(&writer)?;
    let committed = call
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
        .await?;
    call.mark_write_outcome(committed.replayed);
    receipt_result(call, post_scope, &route, committed, "renamed").await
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
) -> Result<Value, PortError> {
    read_note_receipt(call, &scope, route, &committed, outcome)
        .await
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

pub(super) async fn read_confined_note_receipt(
    call: &ToolCallContext<'_>,
    confined: &SpaceContext,
    note: &NoteId,
    committed: &Committed<NoteRevision>,
    outcome: &'static str,
) -> Result<Value, PortError> {
    const LABEL: &str = "notarium.mcp.note-receipt.v1";
    check_note_receipt(
        LABEL,
        confined.scope(),
        note,
        committed.receipt.scope(),
        &committed.value.note,
    )?;
    if call.is_in_app() {
        if outcome == "trashed" {
            return Ok(json!({ "outcome": outcome }));
        }
        let read: Result<(), PortError> = async {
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
            Ok(())
        }
        .await;
        match read {
            Ok(()) => {}
            Err(error) if corpus::hidden(&error) => {
                return Ok(json!({ "outcome": outcome }));
            }
            Err(error) => return Err(error),
        }
    }
    Ok(json!({
        "noteId": committed.value.note,
        "versionToken": committed.value.revision,
        "outcome": outcome,
    }))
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
    call: &mut ToolCallContext<'_>,
    scope: &SpaceContext,
    route: &NoteRoute,
    committed: &Committed<NoteRevision>,
    outcome: &'static str,
) -> Result<Value, PortError> {
    const LABEL: &str = "notarium.mcp.note-receipt.v1";
    check_note_receipt(
        LABEL,
        scope.scope(),
        &route.note,
        committed.receipt.scope(),
        &committed.value.note,
    )?;
    let confined = call.confine_post_write_scope(scope.clone()).await?;
    if call.is_in_app() && !route_allowed_in_scope(&confined, route) {
        return Err(DomainError::ResourceNotFound.into());
    }
    read_confined_note_receipt(call, &confined, &route.note, committed, outcome).await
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
