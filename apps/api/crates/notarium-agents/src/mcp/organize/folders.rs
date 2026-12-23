use notarium_core::{
    DomainError,
    classes::DocClass,
    error::{PortError, ValidationReason},
    ids::{EpisodeId, FolderId, RevisionId},
    model::{FolderRef, HistoryScope},
    ports::{
        FolderChangePreflight, FolderPreflightOutcome, FolderSnapshot, FolderWriteCheck,
        MoveFolder, Mutation, Preconditions, RenameFolder, RenameProject, SpaceContext,
        TrashedFolderAncestry,
    },
};
use notarium_syntax::ability::project_slug_key;
use notarium_syntax::unicode::PortableFilename;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::super::{
    ToolCallContext, ToolName, corpus, decode, invalid, note_tools::validate_folder_path, session,
};

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct MoveArgs {
    folder: String,
    to_folder: String,
    project: Option<String>,
    session: Option<EpisodeId>,
}

#[derive(Deserialize)]
struct RenameArgs {
    folder: String,
    name: String,
    project: Option<String>,
    session: Option<EpisodeId>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RenameProjectArgs {
    project: String,
    slug: Option<String>,
    display_name: Option<String>,
}

#[derive(Deserialize, Serialize)]
struct FolderRoute {
    scope: HistoryScope,
    folder: FolderId,
    revision: RevisionId,
    is_project: bool,
    addressed_project: Option<FolderId>,
    space_metadata_probed: bool,
    operation: FolderOperation,
    ancestor_revisions: Vec<(FolderId, RevisionId)>,
}

#[derive(Deserialize, Serialize)]
enum FolderOperation {
    Unchanged { move_parent: Option<FolderId> },
    Move { parent: FolderId },
    Rename,
    RenameProject,
}

enum ParsedFolderArgs {
    Move(MoveArgs),
    Rename(RenameArgs),
    RenameProject(RenameProjectArgs),
}

fn parse_args(name: ToolName, args: Value) -> Result<ParsedFolderArgs, PortError> {
    match name {
        ToolName::MoveFolder => {
            let args: MoveArgs = decode(args)?;
            validate_folder_path(&args.folder, true)?;
            validate_folder_path(&args.to_folder, true)?;
            Ok(ParsedFolderArgs::Move(args))
        }
        ToolName::RenameFolder => {
            let args: RenameArgs = decode(args)?;
            validate_folder_path(&args.folder, true)?;
            PortableFilename::parse(&args.name)?;
            Ok(ParsedFolderArgs::Rename(args))
        }
        ToolName::RenameProject => {
            let args: RenameProjectArgs = decode(args)?;
            if args.slug.is_none() && args.display_name.is_none() {
                return Err(invalid(ValidationReason::InvalidQuery));
            }
            let _ = args.slug.as_deref().map(project_slug_key).transpose()?;
            if let Some(display_name) = &args.display_name {
                notarium_syntax::ability::validate_project_display_name(display_name)?;
            }
            Ok(ParsedFolderArgs::RenameProject(args))
        }
        _ => Err(DomainError::ResourceNotFound.into()),
    }
}

impl FolderRoute {
    fn new(
        source: FolderSnapshot,
        operation: FolderOperation,
        destination: Option<&FolderSnapshot>,
        addressed_project: Option<FolderId>,
        space_metadata_probed: bool,
    ) -> Result<Self, PortError> {
        // Each read contains the folder itself followed by its visible parents.
        // For a move, the destination becomes the first parent on the receipt.
        let chain = destination.unwrap_or(&source);
        if chain.ancestor_folders.first() != Some(&chain.reference.folder_id)
            || chain.ancestor_revisions.first() != Some(&chain.revision)
            || chain.ancestor_folders.len() != chain.ancestor_revisions.len()
        {
            return Err(invalid(ValidationReason::SourceMismatch));
        }
        let ancestor_revisions = chain
            .ancestor_folders
            .iter()
            .zip(&chain.ancestor_revisions)
            .skip(usize::from(destination.is_none()))
            .map(|(folder, revision)| (folder.clone(), revision.clone()))
            .collect();
        Ok(Self {
            scope: source.history,
            folder: source.reference.folder_id,
            revision: source.revision,
            is_project: source.project_meta.is_some(),
            addressed_project,
            space_metadata_probed,
            operation,
            ancestor_revisions,
        })
    }
}

fn proof_ancestors_unchanged(
    proof: &corpus::FolderMetadataProof,
    self_id: &FolderId,
    expected: &[(FolderId, RevisionId)],
) -> bool {
    if proof.ancestor_folders.first() != Some(self_id)
        || proof.ancestor_revisions.first() != Some(&proof.revision)
        || proof.ancestor_folders.len() != proof.ancestor_revisions.len()
    {
        return false;
    }
    let expected_prefix = match proof.visible_project_pin.as_ref() {
        Some(pin) => match expected.iter().position(|(id, _)| id == pin) {
            Some(pos) => &expected[..=pos],
            None if self_id == pin => &[][..],
            None => return false,
        },
        None => expected,
    };
    proof
        .ancestor_folders
        .iter()
        .zip(&proof.ancestor_revisions)
        .skip(1)
        .eq(expected_prefix
            .iter()
            .map(|(folder, revision)| (folder, revision)))
}

struct FolderAddress {
    scope: SpaceContext,
    project: Option<FolderSnapshot>,
    space_metadata_probed: bool,
}

impl FolderAddress {
    async fn open(
        call: &ToolCallContext<'_>,
        project: Option<&str>,
        episode: Option<&EpisodeId>,
    ) -> Result<Self, PortError> {
        let selected = session::selected_project_for_direct_write(call, project, episode).await?;
        let (space, _) = match &selected {
            Some(project) => (project.space_id.clone(), None),
            None => session::default_space_and_project_pin(call)
                .await?
                .ok_or(DomainError::ResourceNotFound)?,
        };
        if call
            .auth
            .pinned_write_space()
            .is_some_and(|pin| pin != &space)
        {
            return Err(DomainError::SpaceReadOnly.into());
        }
        let scope = session::space(call, &space).await?;
        scope.auth().authorize_space_write_static(&space)?;
        let grant = scope
            .auth()
            .spaces()
            .get(&space)
            .ok_or(DomainError::ResourceNotFound)?;
        if let (Some(binding), Some(pin)) = (&selected, &grant.project_root)
            && &binding.folder_id != pin
        {
            return Err(DomainError::ResourceNotFound.into());
        }
        let base = selected
            .map(|p| p.folder_id)
            .or_else(|| grant.project_root.clone());
        let project = match base {
            Some(id) => Some(snapshot_by_id(call, &scope, &id).await?),
            None => None,
        };
        Ok(Self {
            scope,
            project,
            space_metadata_probed: false,
        })
    }

    async fn resolve(
        &mut self,
        call: &ToolCallContext<'_>,
        path: &str,
    ) -> Result<FolderSnapshot, PortError> {
        let (folder, probed) = corpus::resolve_existing_project_folder(
            call,
            &self.scope.with_preflight_taint(),
            self.project.as_ref(),
            path.trim_matches('/'),
        )
        .await?;
        self.space_metadata_probed |= probed;
        folder
            .filter(|folder| self.project.is_none() || folder.project.is_some())
            .ok_or_else(|| DomainError::ResourceNotFound.into())
    }
}

async fn admit_folder_snapshot(
    call: &ToolCallContext<'_>,
    scope: &SpaceContext,
    folder: &FolderSnapshot,
) -> Result<(), PortError> {
    Box::pin(corpus::admit_folder_boundary(
        call,
        scope,
        &folder.reference,
        folder.project.as_ref(),
        None,
    ))
    .await?;
    let class = scope
        .auth()
        .folder_mutation_class(&scope.scope().space_id)?;
    corpus::admit_folder_write(
        call,
        scope,
        &folder.reference,
        folder.project.as_ref(),
        class,
    )
    .await
}

async fn snapshot_by_id(
    call: &ToolCallContext<'_>,
    scope: &SpaceContext,
    id: &FolderId,
) -> Result<FolderSnapshot, PortError> {
    let resolved =
        corpus::lookup_folder_path(call, &scope.with_preflight_taint(), Some(id.clone()), "")
            .await?
            .ok_or(DomainError::ResourceNotFound)?;
    if resolved.reference.folder_id != *id {
        return Err(invalid(ValidationReason::SourceMismatch));
    }
    Ok(resolved)
}

async fn authorize_folder_direct_write(
    call: &ToolCallContext<'_>,
    scope: &SpaceContext,
    snapshot: &FolderSnapshot,
) -> Result<(), PortError> {
    let class = scope
        .auth()
        .folder_mutation_class(&scope.scope().space_id)?;
    if let Err(error) =
        corpus::authorize_folder_direct_write(call, scope, &snapshot.reference, class).await
    {
        if matches!(error, PortError::Domain(DomainError::AbilityWriteForbidden)) {
            return Err(witness_ability_write_forbidden(call, scope, &snapshot.reference).await);
        }
        return Err(error);
    }
    Ok(())
}

/// Record a `DocClass::Skill` witness whenever an `InAppProvider` folder
/// operation fails with `AbilityWriteForbidden` (revealing that a `Skill`
/// note exists in the target subtree).
///
/// Space-wide grants emit `skill_spaces` (covering both active and trashed
/// abilities). Project-pinned grants cannot emit `skill_spaces`, so they
/// witness an active project `Skill` note inside `folder`'s subtree via
/// `NoteEgressWitness`, collapsing to `ResourceNotFound` if no active `Skill`
/// exists in that subtree or live provider `DocClass::Skill` consent is absent.
async fn witness_ability_write_forbidden(
    call: &ToolCallContext<'_>,
    scope: &SpaceContext,
    folder: &FolderRef,
) -> PortError {
    if !call.is_in_app() {
        return DomainError::AbilityWriteForbidden.into();
    }
    let space_id = &scope.scope().space_id;
    let grant_pin = scope
        .auth()
        .spaces()
        .get(space_id)
        .and_then(|grant| grant.project_root.clone());
    let selection = match call.provider_selection(scope).await {
        Ok(selection) => selection,
        Err(err) => return call.collapse_hidden(err),
    };
    if selection
        .as_ref()
        .is_none_or(|s| !s.policy.allowed_classes.contains(&DocClass::Skill))
    {
        return DomainError::ResourceNotFound.into();
    }
    let project_pin = grant_pin.or_else(|| {
        selection
            .as_ref()
            .and_then(|s| s.project_only.as_ref().map(|p| p.folder_id.clone()))
    });
    if let Some(project_id) = project_pin {
        let narrowed =
            if let Some(confined) = selection.as_ref().and_then(|s| s.project_only.as_ref()) {
                match scope.clone().restrict_to_project(confined) {
                    Ok(narrowed) => narrowed,
                    Err(err) => return call.collapse_hidden(err.into()),
                }
            } else {
                scope.clone()
            };
        let refresh = match call.refresh_space(&narrowed) {
            Ok(refresh) => refresh,
            Err(err) => return err,
        };
        let abilities = match call
            .registry
            .catalog
            .list_project_abilities(refresh, vec![project_id])
            .await
        {
            Ok(items) => items,
            Err(err) => return call.collapse_hidden(err),
        };
        if let Some(meta) = abilities
            .iter()
            .filter_map(|item| item.metadata.as_ref())
            .find(|meta| meta.current_in_folder(folder, narrowed.auth()))
        {
            if let Err(err) = corpus::note_metadata(call, &narrowed, meta).await {
                return call.collapse_hidden(err);
            }
            return DomainError::AbilityWriteForbidden.into();
        }
        return DomainError::ResourceNotFound.into();
    }
    if matches!(
        call.auth.kind(),
        notarium_core::auth::PrincipalKind::Keeper(_)
    ) {
        return DomainError::ResourceNotFound.into();
    }
    if let Err(err) = call.record_skill_space_witness(space_id) {
        return err;
    }
    DomainError::AbilityWriteForbidden.into()
}

async fn witness_space_wide_folder_projects(
    call: &ToolCallContext<'_>,
    scope: &SpaceContext,
) -> Result<(), PortError> {
    let id = &scope.scope().space_id;
    if call.is_in_app() && scope.auth().can_access_space_wide(id) {
        if call
            .provider_selection(scope)
            .await?
            .is_none_or(|sel| sel.project_only.is_some())
        {
            return Err(DomainError::ResourceNotFound.into());
        }
        call.record_space_projects_witness(id)?;
    }
    Ok(())
}

async fn witness_folder_pair(
    call: &ToolCallContext<'_>,
    scope: &SpaceContext,
    folder: &FolderRef,
    dest_folder: Option<&FolderRef>,
) -> Result<(), PortError> {
    corpus::record_folder_origin(call, scope, folder).await?;
    if let Some(dest) = dest_folder
        && dest != folder
    {
        corpus::record_folder_origin(call, scope, dest).await?;
    }
    Ok(())
}

async fn map_folder_error(
    call: &ToolCallContext<'_>,
    scope: &SpaceContext,
    folder: &FolderRef,
    dest_folder: Option<&FolderRef>,
    error: PortError,
) -> PortError {
    if !call.is_in_app() {
        return error;
    }
    let scope = match call.post_write_scope(scope) {
        Ok(scope) => scope,
        Err(err) => return call.collapse_hidden(err),
    };
    let scope = &scope;
    match error {
        PortError::Domain(DomainError::AbilityWriteForbidden) => {
            let result = witness_ability_write_forbidden(call, scope, folder).await;
            if matches!(
                result,
                PortError::Domain(DomainError::AbilityWriteForbidden)
            ) && let Err(err) = witness_folder_pair(call, scope, folder, dest_folder).await
            {
                return call.collapse_hidden(err);
            }
            result
        }
        PortError::Domain(DomainError::RevisionConflict { .. }) => {
            if let Err(err) = witness_folder_pair(call, scope, folder, dest_folder).await {
                return call.collapse_hidden(err);
            }
            error
        }
        PortError::Domain(DomainError::SpaceReadOnly) => {
            let space = match call
                .registry
                .catalog
                .space(call.budget(), scope.scope().space_id.clone())
                .await
            {
                Ok(space) => space,
                Err(err) => return call.collapse_hidden(err),
            };
            if scope.auth().authorize_space_write(&space.space).is_ok() {
                if let Err(err) = witness_folder_pair(call, scope, folder, dest_folder).await {
                    return call.collapse_hidden(err);
                }
                if let Err(err) = witness_space_wide_folder_projects(call, scope).await {
                    return call.collapse_hidden(err);
                }
            }
            DomainError::SpaceReadOnly.into()
        }
        PortError::Domain(DomainError::PathConflict { ref target }) => {
            // A conflicting sibling may itself be a nested project.
            if let Err(err) = witness_space_wide_folder_projects(call, scope).await {
                return call.collapse_hidden(err);
            }
            let parent = target.parent.as_ref().map(|id| FolderRef {
                space_id: target.space_id.clone(),
                folder_id: id.clone(),
            });
            let destination = dest_folder.or(parent.as_ref());
            if let Err(err) = witness_folder_pair(call, scope, folder, destination).await {
                return call.collapse_hidden(err);
            }
            if destination.is_none()
                && call.tool != ToolName::RenameProject
                && let Err(err) =
                    corpus::record_nearest_live_folder_origin(call, scope, None, "").await
            {
                return call.collapse_hidden(err);
            }
            error
        }
        PortError::Domain(DomainError::ValidationFailed { ref diagnostic })
            if matches!(
                diagnostic.reason,
                ValidationReason::InvalidState
                    | ValidationReason::BudgetExceeded
                    | ValidationReason::InvalidRange
                    | ValidationReason::InvalidPathComponent
            ) =>
        {
            if let Err(err) = witness_folder_pair(call, scope, folder, dest_folder).await {
                return call.collapse_hidden(err);
            }
            if diagnostic.reason == ValidationReason::InvalidState
                && let Err(err) = witness_space_wide_folder_projects(call, scope).await
            {
                return call.collapse_hidden(err);
            }
            error
        }
        other => other,
    }
}

async fn authorize_space_wide_project_folder_op(
    call: &ToolCallContext<'_>,
    scope: &SpaceContext,
) -> Result<(), PortError> {
    if !call.auth.can_access_space_wide(&scope.scope().space_id) {
        return Err(DomainError::ResourceNotFound.into());
    }
    if matches!(
        call.target,
        super::super::EgressTarget::InAppProvider { .. }
    ) {
        let selection = match call.provider_selection(scope).await {
            Ok(Some(selection)) => selection,
            Ok(None) => return Err(DomainError::ResourceNotFound.into()),
            Err(error) if corpus::hidden(&error) => {
                return Err(DomainError::ResourceNotFound.into());
            }
            Err(error) => return Err(error),
        };
        if selection.project_only.is_some() {
            return Err(DomainError::ResourceNotFound.into());
        }
    }
    Ok(())
}

async fn authorize_move_parent_direct_write(
    call: &ToolCallContext<'_>,
    scope: &SpaceContext,
    parent: &FolderId,
    allow_trashed: bool,
) -> Result<(), PortError> {
    let target = FolderRef {
        space_id: scope.scope().space_id.clone(),
        folder_id: parent.clone(),
    };
    let class = scope
        .auth()
        .folder_mutation_class(&scope.scope().space_id)?;
    match corpus::authorize_active_folder_direct_write(call, scope, &target, class).await {
        Ok(_) => Ok(()),
        Err(PortError::Domain(DomainError::ResourceNotFound)) if allow_trashed => {
            let live = call
                .registry
                .catalog
                .trashed_folder_ancestry(corpus::metadata_account(call, scope), target.clone())
                .await?;
            if live.reference != target {
                return Err(DomainError::ResourceNotFound.into());
            }
            let space = call
                .registry
                .catalog
                .space(call.budget(), scope.scope().space_id.clone())
                .await?;
            if space.space.id != scope.scope().space_id {
                return Err(DomainError::ResourceNotFound.into());
            }
            let facts = notarium_core::auth::ResourceFacts {
                space: space.space,
                class,
                project: live.project,
                ancestor_folders: live.ancestors,
                space_ability: false,
                folder_write_locked: live.write_locked,
                note: None,
            };
            scope.auth().authorize_direct_write(&facts, &facts)?;
            Ok(())
        }
        Err(error) => Err(error),
    }
}

async fn authorize_source_write(
    call: &ToolCallContext<'_>,
    scope: &SpaceContext,
    source: &FolderSnapshot,
) -> Result<(), PortError> {
    if let Err(error) = authorize_folder_direct_write(call, scope, source).await {
        return Err(map_folder_error(call, scope, &source.reference, None, error).await);
    }
    Ok(())
}

async fn plan(
    call: &ToolCallContext<'_>,
    parsed: &ParsedFolderArgs,
) -> Result<FolderRoute, PortError> {
    match parsed {
        ParsedFolderArgs::Move(args) => {
            let mut address =
                FolderAddress::open(call, args.project.as_deref(), args.session.as_ref()).await?;
            let source = address.resolve(call, &args.folder).await?;
            admit_folder_snapshot(call, &address.scope, &source).await?;
            if source.project_meta.is_some() {
                authorize_space_wide_project_folder_op(call, &address.scope).await?;
            }
            authorize_source_write(call, &address.scope, &source).await?;
            if source.is_root {
                return Err(map_folder_error(
                    call,
                    &address.scope,
                    &source.reference,
                    None,
                    invalid(ValidationReason::InvalidState),
                )
                .await);
            }
            let dest = address.resolve(call, &args.to_folder).await?;
            admit_folder_snapshot(call, &address.scope, &dest).await?;
            if let Err(error) = authorize_folder_direct_write(call, &address.scope, &dest).await {
                return Err(map_folder_error(
                    call,
                    &address.scope,
                    &source.reference,
                    Some(&dest.reference),
                    error,
                )
                .await);
            }
            let parent = dest.reference.folder_id.clone();
            let outcome = match call
                .registry
                .catalog
                .preflight_folder_change(
                    address.scope.clone(),
                    source.reference.folder_id.clone(),
                    source.revision.clone(),
                    FolderChangePreflight::Move {
                        new_parent: Some(parent.clone()),
                    },
                )
                .await
            {
                Ok(outcome) => outcome,
                Err(error) => {
                    return Err(map_folder_error(
                        call,
                        &address.scope,
                        &source.reference,
                        Some(&dest.reference),
                        error,
                    )
                    .await);
                }
            };
            let addressed_project = address.project.map(|p| p.reference.folder_id);
            match outcome {
                FolderPreflightOutcome::Unchanged => FolderRoute::new(
                    source,
                    FolderOperation::Unchanged {
                        move_parent: Some(parent),
                    },
                    None,
                    addressed_project,
                    address.space_metadata_probed,
                ),
                FolderPreflightOutcome::WouldApply => FolderRoute::new(
                    source,
                    FolderOperation::Move { parent },
                    Some(&dest),
                    addressed_project,
                    address.space_metadata_probed,
                ),
            }
        }
        ParsedFolderArgs::Rename(args) => {
            let mut address =
                FolderAddress::open(call, args.project.as_deref(), args.session.as_ref()).await?;
            let source = address.resolve(call, &args.folder).await?;
            admit_folder_snapshot(call, &address.scope, &source).await?;
            if source.project_meta.is_some() {
                authorize_space_wide_project_folder_op(call, &address.scope).await?;
            }
            authorize_source_write(call, &address.scope, &source).await?;
            if source.is_root {
                return Err(map_folder_error(
                    call,
                    &address.scope,
                    &source.reference,
                    None,
                    invalid(ValidationReason::InvalidState),
                )
                .await);
            }
            let outcome = match call
                .registry
                .catalog
                .preflight_folder_change(
                    address.scope.clone(),
                    source.reference.folder_id.clone(),
                    source.revision.clone(),
                    FolderChangePreflight::Rename {
                        name: args.name.clone(),
                    },
                )
                .await
            {
                Ok(outcome) => outcome,
                Err(error) => {
                    return Err(map_folder_error(
                        call,
                        &address.scope,
                        &source.reference,
                        None,
                        error,
                    )
                    .await);
                }
            };
            let operation = match outcome {
                FolderPreflightOutcome::Unchanged => {
                    FolderOperation::Unchanged { move_parent: None }
                }
                FolderPreflightOutcome::WouldApply => FolderOperation::Rename,
            };
            FolderRoute::new(
                source,
                operation,
                None,
                address.project.map(|p| p.reference.folder_id),
                address.space_metadata_probed,
            )
        }
        ParsedFolderArgs::RenameProject(args) => {
            let (scope, project) =
                session::resolve_project_for_direct_write(call, &args.project).await?;
            authorize_space_wide_project_folder_op(call, &scope).await?;
            let source = snapshot_by_id(call, &scope, &project.folder.folder_id).await?;
            if source.revision != project.revision {
                return Err(map_folder_error(
                    call,
                    &scope,
                    &source.reference,
                    None,
                    DomainError::RevisionConflict {
                        current: source.revision,
                        lineage: None,
                    }
                    .into(),
                )
                .await);
            }
            admit_folder_snapshot(call, &scope, &source).await?;
            authorize_source_write(call, &scope, &source).await?;
            let outcome = match call
                .registry
                .catalog
                .preflight_folder_change(
                    scope.clone(),
                    source.reference.folder_id.clone(),
                    source.revision.clone(),
                    FolderChangePreflight::RenameProject {
                        project_slug: args.slug.clone(),
                        display_name: args.display_name.clone(),
                    },
                )
                .await
            {
                Ok(outcome) => outcome,
                Err(error) => {
                    return Err(
                        map_folder_error(call, &scope, &source.reference, None, error).await,
                    );
                }
            };
            let operation = match outcome {
                FolderPreflightOutcome::Unchanged => {
                    FolderOperation::Unchanged { move_parent: None }
                }
                FolderPreflightOutcome::WouldApply => FolderOperation::RenameProject,
            };
            let addressed_project = Some(source.reference.folder_id.clone());
            FolderRoute::new(source, operation, None, addressed_project, false)
        }
    }
}

async fn admit_trashed_replay_folder(
    call: &ToolCallContext<'_>,
    scope: &SpaceContext,
    folder_id: &FolderId,
) -> Result<TrashedFolderAncestry, PortError> {
    let reference = FolderRef {
        space_id: scope.scope().space_id.clone(),
        folder_id: folder_id.clone(),
    };
    let live = call
        .registry
        .catalog
        .trashed_folder_ancestry(corpus::metadata_account(call, scope), reference.clone())
        .await?;
    if live.reference != reference {
        return Err(DomainError::ResourceNotFound.into());
    }
    if call.is_in_app() {
        let class = scope
            .auth()
            .folder_mutation_class(&scope.scope().space_id)?;
        corpus::admit_folder_write(call, scope, &reference, live.project.as_ref(), class).await?;
    }
    Ok(live)
}

async fn witness_hidden_folder_receipt(
    call: &ToolCallContext<'_>,
    scope: &SpaceContext,
    folder_id: &FolderId,
) -> Result<(), PortError> {
    let scope = call.confined_space(scope.scope().clone()).await?;
    let space_id = &scope.scope().space_id;
    let reference = FolderRef {
        space_id: space_id.clone(),
        folder_id: folder_id.clone(),
    };
    match corpus::record_folder_origin(call, &scope, &reference).await {
        Ok(()) => return Ok(()),
        Err(error) if corpus::hidden(&error) => {}
        Err(error) => return Err(error),
    }
    let live = admit_trashed_replay_folder(call, &scope, folder_id).await?;
    if let Some(project_id) = live.project {
        let project = FolderRef {
            space_id: space_id.clone(),
            folder_id: project_id,
        };
        match corpus::record_folder_origin(call, &scope, &project).await {
            Ok(()) => return Ok(()),
            Err(error) if corpus::hidden(&error) => {}
            Err(error) => return Err(error),
        }
    }
    if scope.auth().can_access_space_wide(space_id) {
        corpus::admit_space_root_boundary(call, &scope, None).await?;
        call.record_space_metadata_witness(space_id)?;
        return Ok(());
    }
    Err(DomainError::ResourceNotFound.into())
}

fn include_folder_metadata(
    result: &mut Value,
    name: ToolName,
    card: &Value,
) -> Result<(), PortError> {
    result["path"] = card["path"].clone();
    if name == ToolName::RenameProject {
        let space = card["spaceSlug"]
            .as_str()
            .ok_or_else(|| invalid(ValidationReason::InvalidState))?;
        result["handle"] = Value::String(session::disclosed_project_handle(space, card)?);
        result["displayName"] = card["name"].clone();
    }
    Ok(())
}

pub(super) async fn handle(
    call: &mut ToolCallContext<'_>,
    name: ToolName,
    args: Value,
) -> Result<Value, PortError> {
    let parsed = parse_args(name, args)?;
    let (route, replayed) = call
        .journal_plan("folder-route", || async { plan(call, &parsed).await })
        .await?;
    let scope = call.confined_space(route.scope.clone()).await?;
    let space_id = &scope.scope().space_id;
    if call
        .auth
        .pinned_write_space()
        .is_some_and(|pin| pin != space_id)
    {
        return Err(DomainError::SpaceReadOnly.into());
    }
    scope.auth().authorize_space_write_static(space_id)?;
    if replayed {
        if let Some(addressed) = &route.addressed_project
            && !scope.auth().can_access_project(space_id, addressed)
        {
            return Err(DomainError::ResourceNotFound.into());
        }
        if route.addressed_project.is_none() || route.space_metadata_probed {
            authorize_space_wide_project_folder_op(call, &scope).await?;
            call.record_space_metadata_witness(space_id)?;
        }
    }
    let target_is_project = route.is_project;
    let is_project_folder_op = matches!(name, ToolName::RenameFolder | ToolName::MoveFolder);
    if name == ToolName::RenameProject || (is_project_folder_op && target_is_project) {
        authorize_space_wide_project_folder_op(call, &scope).await?;
        if name == ToolName::RenameProject {
            witness_space_wide_folder_projects(call, &scope).await?;
        }
    }
    let dest_parent = match &route.operation {
        FolderOperation::Move { parent } => Some(parent),
        FolderOperation::Unchanged { move_parent } => move_parent.as_ref(),
        _ => None,
    };
    let in_app = call.is_in_app();
    if in_app || (is_project_folder_op && !target_is_project) || replayed {
        let live_project = match snapshot_by_id(call, &scope, &route.folder).await {
            Ok(source) => {
                if source.project_meta.is_some() && is_project_folder_op {
                    authorize_space_wide_project_folder_op(call, &scope).await?;
                }
                if in_app {
                    admit_folder_snapshot(call, &scope, &source).await?;
                }
                source.project
            }
            Err(PortError::Domain(DomainError::ResourceNotFound)) if replayed => {
                let live = admit_trashed_replay_folder(call, &scope, &route.folder).await?;
                if is_project_folder_op
                    && !target_is_project
                    && live.project.as_ref() == Some(&route.folder)
                {
                    authorize_space_wide_project_folder_op(call, &scope).await?;
                }
                live.project
            }
            Err(error) => return Err(error),
        };
        if replayed
            && !route.space_metadata_probed
            && route.addressed_project.is_some()
            && live_project != route.addressed_project
        {
            authorize_space_wide_project_folder_op(call, &scope).await?;
            call.record_space_metadata_witness(space_id)?;
        }
        if let Some(parent) = dest_parent {
            let live_dest_project = match snapshot_by_id(call, &scope, parent).await {
                Ok(live_dest) => {
                    if in_app {
                        admit_folder_snapshot(call, &scope, &live_dest).await?;
                    }
                    live_dest.project
                }
                Err(PortError::Domain(DomainError::ResourceNotFound)) if replayed => {
                    admit_trashed_replay_folder(call, &scope, parent)
                        .await?
                        .project
                }
                Err(error) => return Err(error),
            };
            let dest_drifted = if route.addressed_project.is_some() {
                live_dest_project != route.addressed_project
            } else {
                live_dest_project != live_project
            };
            if replayed
                && dest_drifted
                && !route.space_metadata_probed
                && route.addressed_project.is_some()
            {
                authorize_space_wide_project_folder_op(call, &scope).await?;
                call.record_space_metadata_witness(space_id)?;
            }
        }
    }
    let identity = call.command_identity(&route.scope, name.name(), 0);
    let preconditions = Preconditions {
        revision: Some(route.revision.clone()),
        ..Preconditions::default()
    };
    let folder = route.folder;
    let folder_ref = FolderRef {
        space_id: route.scope.space_id.clone(),
        folder_id: folder.clone(),
    };
    let committed = match (&route.operation, parsed) {
        (FolderOperation::Move { parent, .. }, ParsedFolderArgs::Move(_)) => {
            let dest_ref = FolderRef {
                space_id: route.scope.space_id.clone(),
                folder_id: parent.clone(),
            };
            let fenced = call.corpus_writer(scope.clone()).await?;
            let post_scope = call.post_write_scope(&fenced)?;
            let committed = match call
                .registry
                .engine
                .move_folder(
                    fenced,
                    Mutation {
                        identity,
                        preconditions,
                        input: MoveFolder {
                            folder: folder.clone(),
                            new_parent: Some(parent.clone()),
                        },
                    },
                )
                .await
            {
                Ok(committed) => committed,
                Err(error) => {
                    return Err(map_folder_error(
                        call,
                        &post_scope,
                        &folder_ref,
                        Some(&dest_ref),
                        error,
                    )
                    .await);
                }
            };
            Some((committed, post_scope))
        }
        (FolderOperation::Rename, ParsedFolderArgs::Rename(args)) => {
            let fenced = call.corpus_writer(scope.clone()).await?;
            let post_scope = call.post_write_scope(&fenced)?;
            let committed = match call
                .registry
                .engine
                .rename_folder(
                    fenced,
                    Mutation {
                        identity,
                        preconditions,
                        input: RenameFolder {
                            folder: folder.clone(),
                            name: args.name,
                        },
                    },
                )
                .await
            {
                Ok(committed) => committed,
                Err(error) => {
                    return Err(
                        map_folder_error(call, &post_scope, &folder_ref, None, error).await,
                    );
                }
            };
            Some((committed, post_scope))
        }
        (FolderOperation::RenameProject, ParsedFolderArgs::RenameProject(args)) => {
            let fenced = call.corpus_writer(scope.clone()).await?;
            let post_scope = call.post_write_scope(&fenced)?;
            let committed = match call
                .registry
                .engine
                .rename_project(
                    fenced,
                    Mutation {
                        identity,
                        preconditions,
                        input: RenameProject {
                            folder: folder.clone(),
                            project_slug: args.slug,
                            display_name: args.display_name,
                        },
                    },
                )
                .await
            {
                Ok(committed) => committed,
                Err(error) => {
                    return Err(
                        map_folder_error(call, &post_scope, &folder_ref, None, error).await,
                    );
                }
            };
            Some((committed, post_scope))
        }
        (FolderOperation::Unchanged { .. }, _) => None,
        _ => return Err(invalid(ValidationReason::SourceMismatch)),
    };
    const LABEL: &str = "notarium.mcp.folder-receipt.v1";
    if let Some((committed, post_scope)) = committed {
        call.mark_committed();
        route
            .scope
            .check(committed.receipt.scope())
            .map_err(|error| super::super::note_tools::post_commit_error(LABEL, error.into()))?;
        if committed.value.folder
            != (FolderRef {
                space_id: route.scope.space_id.clone(),
                folder_id: folder.clone(),
            })
        {
            return Err(super::super::note_tools::post_commit_error(
                LABEL,
                invalid(ValidationReason::SourceMismatch),
            ));
        }
        if in_app
            && (replayed || committed.replayed)
            && let Some(parent) = dest_parent
        {
            witness_hidden_folder_receipt(call, &post_scope, parent)
                .await
                .map_err(|err| super::super::note_tools::post_commit_error(LABEL, err))?;
        }
        let exact_rev = committed.value.revision;
        let snapshot = match snapshot_by_id(call, &post_scope, &folder).await {
            Ok(current) => Some(current),
            Err(error) if in_app && corpus::hidden(&error) => {
                witness_hidden_folder_receipt(call, &post_scope, &folder)
                    .await
                    .map_err(|err| super::super::note_tools::post_commit_error(LABEL, err))?;
                return Ok(json!({"outcome": "applied"}));
            }
            Err(PortError::Domain(DomainError::ResourceNotFound)) if !in_app => None,
            Err(error) => return Err(super::super::note_tools::post_commit_error(LABEL, error)),
        };
        let mut result = json!({
            "outcome": "applied",
            "folderId": folder,
            "versionToken": exact_rev,
        });
        if let Some(current) = snapshot {
            let proof = match corpus::folder_metadata_proof(call, &post_scope, &current).await {
                Ok(proof) => Some(proof),
                Err(error) if in_app && corpus::hidden(&error) => {
                    witness_hidden_folder_receipt(call, &post_scope, &folder)
                        .await
                        .map_err(|err| super::super::note_tools::post_commit_error(LABEL, err))?;
                    return Ok(json!({"outcome": "applied"}));
                }
                Err(PortError::Domain(DomainError::ResourceNotFound)) if !in_app => None,
                Err(error) => {
                    return Err(super::super::note_tools::post_commit_error(LABEL, error));
                }
            };
            if let Some(proof) = proof
                && proof.revision == exact_rev
                && proof_ancestors_unchanged(&proof, &folder, &route.ancestor_revisions)
            {
                include_folder_metadata(&mut result, name, &proof.card)
                    .map_err(|error| super::super::note_tools::post_commit_error(LABEL, error))?;
            }
        }
        return Ok(result);
    }
    let unchanged_settled = call
        .lookup_journal::<bool>("folder-unchanged-settled")
        .await?
        .unwrap_or(false);
    if unchanged_settled {
        call.mark_replayed();
        return replay_folder_unchanged(
            call,
            name,
            &scope,
            &route.revision,
            &route.ancestor_revisions,
            &folder,
            dest_parent,
            in_app,
        )
        .await;
    }
    let fenced = call.corpus_writer(scope.clone()).await?;
    let post_scope = call.post_write_scope(&fenced)?;
    let dest_ref = dest_parent.map(|parent| FolderRef {
        space_id: route.scope.space_id.clone(),
        folder_id: parent.clone(),
    });
    let live_attempt = async {
        call.registry
            .catalog
            .authorize_folder_subtree_write(
                fenced.clone(),
                folder.clone(),
                FolderWriteCheck::Live(route.revision.clone()),
            )
            .await?;
        if let Some(parent) = dest_parent {
            authorize_move_parent_direct_write(call, &post_scope, parent, false).await?;
        }
        if let Some(effect) = fenced.canonical_effect() {
            effect.check()?;
        }
        Ok::<_, PortError>(())
    }
    .await;
    drop(fenced);
    let live_attempt = match live_attempt {
        Ok(()) => match snapshot_by_id(call, &post_scope, &folder).await {
            Ok(current) if current.revision != route.revision => {
                Err(DomainError::RevisionConflict {
                    current: current.revision,
                    lineage: None,
                }
                .into())
            }
            other => other,
        },
        Err(error) => Err(error),
    };
    let current = match live_attempt {
        Ok(current) => current,
        Err(error)
            if matches!(
                error,
                PortError::Domain(
                    DomainError::ResourceNotFound
                        | DomainError::RevisionConflict { .. }
                        | DomainError::PathConflict { .. }
                        | DomainError::ValidationFailed { .. }
                )
            ) =>
        {
            if call
                .lookup_journal::<bool>("folder-unchanged-settled")
                .await?
                .unwrap_or(false)
            {
                call.mark_replayed();
                return replay_folder_unchanged(
                    call,
                    name,
                    &post_scope,
                    &route.revision,
                    &route.ancestor_revisions,
                    &folder,
                    dest_parent,
                    in_app,
                )
                .await;
            }
            return Err(
                map_folder_error(call, &post_scope, &folder_ref, dest_ref.as_ref(), error).await,
            );
        }
        Err(error) => {
            return Err(
                map_folder_error(call, &post_scope, &folder_ref, dest_ref.as_ref(), error).await,
            );
        }
    };
    let (_, settled_replayed) = call
        .journal_plan("folder-unchanged-settled", || async { Ok(true) })
        .await?;
    if settled_replayed {
        call.mark_replayed();
        if in_app && let Some(parent) = dest_parent {
            witness_hidden_folder_receipt(call, &post_scope, parent)
                .await
                .map_err(|err| super::super::note_tools::post_commit_error(LABEL, err))?;
        }
    } else {
        call.mark_committed();
    }
    let proof = match corpus::folder_metadata_proof(call, &post_scope, &current).await {
        Ok(proof) => Some(proof),
        Err(error) if in_app && corpus::hidden(&error) => {
            tracing::debug!(code = error.code(), "folder unchanged metadata unavailable");
            witness_hidden_folder_receipt(call, &post_scope, &folder)
                .await
                .map_err(|err| super::super::note_tools::post_commit_error(LABEL, err))?;
            return Ok(json!({"outcome": "unchanged"}));
        }
        Err(PortError::Domain(DomainError::ResourceNotFound)) if !in_app => None,
        Err(error) => {
            return Err(super::super::note_tools::post_commit_error(LABEL, error));
        }
    };
    let mut result = json!({
        "outcome": "unchanged",
        "folderId": current.reference.folder_id,
        "versionToken": current.revision,
    });
    if let Some(proof) = proof
        && proof.revision == current.revision
        && proof_ancestors_unchanged(
            &proof,
            &current.reference.folder_id,
            &route.ancestor_revisions,
        )
    {
        include_folder_metadata(&mut result, name, &proof.card)
            .map_err(|error| super::super::note_tools::post_commit_error(LABEL, error))?;
    }
    Ok(result)
}

#[allow(clippy::too_many_arguments)]
async fn replay_folder_unchanged(
    call: &mut ToolCallContext<'_>,
    name: ToolName,
    scope: &SpaceContext,
    route_revision: &RevisionId,
    ancestor_revisions: &[(FolderId, RevisionId)],
    folder: &FolderId,
    move_parent: Option<&FolderId>,
    in_app: bool,
) -> Result<Value, PortError> {
    const LABEL: &str = "notarium.mcp.folder-unchanged-replay.v1";
    let fenced = call.corpus_writer(scope.clone()).await?;
    let post_scope = call.post_write_scope(&fenced)?;
    let folder_ref = FolderRef {
        space_id: post_scope.scope().space_id.clone(),
        folder_id: folder.clone(),
    };
    let mut result = json!({
        "outcome": "unchanged",
        "folderId": folder,
        "versionToken": route_revision,
    });
    let parent_ref = move_parent.map(|parent| FolderRef {
        space_id: post_scope.scope().space_id.clone(),
        folder_id: parent.clone(),
    });
    // A settled no-op survives trash, but it never bypasses the current
    // project's subtree checks or destination write authority.
    if let Err(error) = call
        .registry
        .catalog
        .authorize_folder_subtree_write(fenced.clone(), folder.clone(), FolderWriteCheck::Replay)
        .await
    {
        drop(fenced);
        return Err(
            map_folder_error(call, &post_scope, &folder_ref, parent_ref.as_ref(), error).await,
        );
    }
    if let Some(parent) = move_parent
        && let Err(error) =
            authorize_move_parent_direct_write(call, &post_scope, parent, true).await
    {
        drop(fenced);
        return Err(
            map_folder_error(call, &post_scope, &folder_ref, parent_ref.as_ref(), error).await,
        );
    }
    if let Some(effect) = fenced.canonical_effect()
        && let Err(error) = effect.check()
    {
        drop(fenced);
        return Err(
            map_folder_error(call, &post_scope, &folder_ref, parent_ref.as_ref(), error).await,
        );
    }
    drop(fenced);
    if in_app && let Some(parent) = move_parent {
        witness_hidden_folder_receipt(call, &post_scope, parent)
            .await
            .map_err(|err| super::super::note_tools::post_commit_error(LABEL, err))?;
    }
    let current = match snapshot_by_id(call, &post_scope, folder).await {
        Ok(current) => Some(current),
        Err(error)
            if matches!(error, PortError::Domain(DomainError::ResourceNotFound))
                || (in_app && corpus::hidden(&error)) =>
        {
            None
        }
        Err(error) => return Err(super::super::note_tools::post_commit_error(LABEL, error)),
    };
    let Some(current) = current else {
        return if in_app {
            witness_hidden_folder_receipt(call, &post_scope, folder)
                .await
                .map_err(|err| super::super::note_tools::post_commit_error(LABEL, err))?;
            Ok(json!({"outcome":"unchanged"}))
        } else {
            Ok(result)
        };
    };
    let proof = match corpus::folder_metadata_proof(call, &post_scope, &current).await {
        Ok(proof) => Some(proof),
        Err(error) if in_app && corpus::hidden(&error) => {
            tracing::debug!(code = error.code(), "folder unchanged replay unavailable");
            witness_hidden_folder_receipt(call, &post_scope, folder)
                .await
                .map_err(|err| super::super::note_tools::post_commit_error(LABEL, err))?;
            return Ok(json!({"outcome": "unchanged"}));
        }
        Err(PortError::Domain(DomainError::ResourceNotFound)) if !in_app => None,
        Err(error) => {
            return Err(super::super::note_tools::post_commit_error(LABEL, error));
        }
    };
    if let Some(proof) = proof
        && &proof.revision == route_revision
        && proof_ancestors_unchanged(&proof, folder, ancestor_revisions)
    {
        include_folder_metadata(&mut result, name, &proof.card)
            .map_err(|error| super::super::note_tools::post_commit_error(LABEL, error))?;
    }
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::corpus::strip_folder_prefix;

    #[test]
    fn folder_operations_reject_oversized_components_before_lookup() {
        use super::{DomainError, PortError, ToolName, ValidationReason, json, parse_args};

        let long = "é".repeat(128);
        for (tool, args) in [
            (
                ToolName::MoveFolder,
                json!({ "folder": "a", "toFolder": format!("b/{long}") }),
            ),
            (
                ToolName::RenameFolder,
                json!({ "folder": long, "name": "b" }),
            ),
            (
                ToolName::RenameFolder,
                json!({ "folder": "a", "name": long }),
            ),
            (
                ToolName::RenameProject,
                json!({ "project": "a/b", "slug": long }),
            ),
        ] {
            assert!(matches!(
                parse_args(tool, args),
                Err(PortError::Domain(DomainError::ValidationFailed { diagnostic }))
                    if diagnostic.reason == ValidationReason::FilenameTooLong
            ));
        }
    }

    #[test]
    fn pasted_space_relative_path_has_a_component_boundary() {
        assert_eq!(
            strip_folder_prefix("SHARED/notes/a", "Shared"),
            Some("notes/a".to_owned())
        );
        assert_eq!(strip_folder_prefix("shared", "Shared"), Some(String::new()));
        assert_eq!(strip_folder_prefix("shared-other/a", "Shared"), None);
        assert_eq!(strip_folder_prefix("", "Shared"), None);
    }
}
