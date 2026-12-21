use notarium_core::{
    DomainError,
    error::{PortError, ValidationReason},
    ids::{EpisodeId, FolderId, RevisionId},
    model::{FolderRef, HistoryScope, PathTarget},
    ports::{
        FolderSnapshot, FolderWriteCheck, MoveFolder, Mutation, Preconditions, RenameFolder,
        RenameProject, SpaceContext,
    },
};
use notarium_syntax::ability::{project_slug_key, validate_root_project_display_name};
use notarium_syntax::unicode::{PortableFilename, lookup_key};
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
    RenameProject(RenameProjectArgs, Option<String>),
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
            let key = args.slug.as_deref().map(project_slug_key).transpose()?;
            if let Some(display_name) = &args.display_name {
                notarium_syntax::ability::validate_project_display_name(display_name)?;
            }
            Ok(ParsedFolderArgs::RenameProject(args, key))
        }
        _ => Err(DomainError::ResourceNotFound.into()),
    }
}

impl FolderRoute {
    fn new(
        source: FolderSnapshot,
        operation: FolderOperation,
        destination: Option<&FolderSnapshot>,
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
}

impl FolderAddress {
    async fn open(
        call: &ToolCallContext<'_>,
        project: Option<&str>,
        episode: Option<&EpisodeId>,
    ) -> Result<Self, PortError> {
        let selected = session::selected_project_for_direct_write(call, project, episode).await?;
        let space = match &selected {
            Some(project) => project.space_id.clone(),
            None => match call.auth.pinned_write_space() {
                Some(space) => space.clone(),
                None => call
                    .registry
                    .control
                    .whoami(call.account())
                    .await?
                    .personal_space
                    .ok_or(DomainError::ResourceNotFound)?,
            },
        };
        if call
            .auth
            .pinned_write_space()
            .is_some_and(|pin| pin != &space)
        {
            return Err(DomainError::SpaceReadOnly.into());
        }
        let scope = call
            .narrow_project_scope(session::space(call, &space).await?)
            .await?;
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
        Ok(Self { scope, project })
    }

    async fn resolve(
        &self,
        call: &ToolCallContext<'_>,
        path: &str,
    ) -> Result<FolderSnapshot, PortError> {
        let path = path.trim_matches('/');
        let Some(project) = &self.project else {
            return resolve_snapshot(call, &self.scope, None, path).await;
        };
        if path.is_empty() {
            return Ok(project.clone());
        }
        let base = Some(project.reference.folder_id.clone());
        if project.is_root {
            let folder = resolve_snapshot(call, &self.scope, base, path).await?;
            if folder.project.is_none() {
                return Err(DomainError::ResourceNotFound.into());
            }
            return Ok(folder);
        }
        let expected_rel = corpus::join_folder_path(&project.path, path);
        let mut project_alias: Option<FolderSnapshot> = None;
        match resolve_snapshot(call, &self.scope, base.clone(), path).await {
            Ok(folder) => {
                if corpus::same_folder_path(&folder.path, &expected_rel) {
                    return Ok(folder);
                }
                project_alias = Some(folder);
            }
            Err(PortError::Domain(DomainError::ResourceNotFound)) => {}
            Err(error) => return Err(error),
        }
        let mut stripped_alias: Option<FolderSnapshot> = None;
        if let Some(suffix) = corpus::strip_folder_prefix(path, &project.path) {
            let expected_stripped = corpus::join_folder_path(&project.path, &suffix);
            match resolve_snapshot(call, &self.scope, base, &suffix).await {
                Ok(folder) => {
                    if corpus::same_folder_path(&folder.path, &expected_stripped) {
                        return Ok(folder);
                    }
                    stripped_alias = Some(folder);
                }
                Err(PortError::Domain(DomainError::ResourceNotFound)) => {}
                Err(error) => return Err(error),
            }
        }
        if let Some(folder) = project_alias.or(stripped_alias) {
            return Ok(folder);
        }
        // A Space-wide caller can paste an older physical path, including
        // one to a nested project in the selected subtree.
        if self
            .scope
            .auth()
            .can_access_space_wide(&project.reference.space_id)
        {
            let folder = resolve_snapshot(call, &self.scope, None, path).await?;
            if folder
                .ancestor_folders
                .contains(&project.reference.folder_id)
            {
                return Ok(folder);
            }
        }
        Err(DomainError::ResourceNotFound.into())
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

async fn resolve_snapshot(
    call: &ToolCallContext<'_>,
    scope: &SpaceContext,
    base: Option<FolderId>,
    path: &str,
) -> Result<FolderSnapshot, PortError> {
    let resolved = call
        .registry
        .engine
        .resolve_folder_path(scope.with_preflight_taint(), base, path.to_owned())
        .await?
        .ok_or(DomainError::ResourceNotFound)?;
    scope.scope().check(&resolved.history)?;
    if resolved.reference.space_id != scope.scope().space_id {
        return Err(invalid(ValidationReason::SourceMismatch));
    }
    Ok(resolved)
}

async fn snapshot_by_id(
    call: &ToolCallContext<'_>,
    scope: &SpaceContext,
    id: &FolderId,
) -> Result<FolderSnapshot, PortError> {
    let resolved = resolve_snapshot(call, scope, Some(id.clone()), "").await?;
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
    let _ = corpus::authorize_folder_direct_write(call, scope, &snapshot.reference, class).await?;
    Ok(())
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
    match corpus::authorize_folder_direct_write(call, scope, &target, class).await {
        Ok(_) => Ok(()),
        Err(PortError::Domain(DomainError::ResourceNotFound)) if allow_trashed => {
            let live = call
                .registry
                .catalog
                .trashed_folder_ancestry(call.account(), target.clone())
                .await?;
            if live.reference != target {
                return Err(DomainError::ResourceNotFound.into());
            }
            let space = call
                .registry
                .catalog
                .space(scope.budget.clone(), scope.scope().space_id.clone())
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

async fn check_rename_sibling(
    call: &ToolCallContext<'_>,
    scope: &SpaceContext,
    source: &FolderSnapshot,
    leaf: &str,
) -> Result<(), PortError> {
    let parent = source
        .parent
        .as_ref()
        .ok_or(DomainError::ResourceNotFound)?;
    let parent_path = source
        .path
        .rsplit_once('/')
        .map_or("", |(prefix, _)| prefix);
    if let Some(existing) = call
        .registry
        .engine
        .resolve_folder_path(
            scope.with_preflight_taint(),
            Some(parent.clone()),
            leaf.to_owned(),
        )
        .await?
        && existing.reference != source.reference
        && corpus::same_folder_path(&existing.path, &corpus::join_folder_path(parent_path, leaf))
    {
        return Err(DomainError::PathConflict {
            target: PathTarget {
                space_id: scope.scope().space_id.clone(),
                parent: (source.depth > 1).then(|| parent.clone()),
                component: leaf.to_owned(),
            },
        }
        .into());
    }
    Ok(())
}

async fn plan(
    call: &ToolCallContext<'_>,
    parsed: &ParsedFolderArgs,
) -> Result<FolderRoute, PortError> {
    match parsed {
        ParsedFolderArgs::Move(args) => {
            let address =
                FolderAddress::open(call, args.project.as_deref(), args.session.as_ref()).await?;
            let source = address.resolve(call, &args.folder).await?;
            if source.is_root {
                return Err(invalid(ValidationReason::InvalidState));
            }
            admit_folder_snapshot(call, &address.scope, &source).await?;
            if source.project_meta.is_some() {
                authorize_space_wide_project_folder_op(call, &address.scope).await?;
            }
            authorize_folder_direct_write(call, &address.scope, &source).await?;
            let dest = address.resolve(call, &args.to_folder).await?;
            admit_folder_snapshot(call, &address.scope, &dest).await?;
            authorize_folder_direct_write(call, &address.scope, &dest).await?;
            if dest.reference.folder_id == source.reference.folder_id
                || dest.ancestor_folders.contains(&source.reference.folder_id)
                || usize::from(dest.depth) >= notarium_core::model::MAX_FOLDER_DEPTH
            {
                return Err(invalid(ValidationReason::InvalidState));
            }
            call.registry
                .catalog
                .authorize_folder_subtree_write(
                    address.scope.clone(),
                    source.reference.folder_id.clone(),
                    FolderWriteCheck::Live(source.revision.clone()),
                )
                .await?;
            let parent = dest.reference.folder_id.clone();
            if source.parent.as_ref() != Some(&parent) {
                let source_leaf = source.path.rsplit('/').next().unwrap_or("");
                if !source_leaf.is_empty()
                    && let Some(existing) = call
                        .registry
                        .engine
                        .resolve_folder_path(
                            address.scope.with_preflight_taint(),
                            Some(parent.clone()),
                            source_leaf.to_owned(),
                        )
                        .await?
                    && corpus::same_folder_path(
                        &existing.path,
                        &corpus::join_folder_path(&dest.path, source_leaf),
                    )
                {
                    return Err(DomainError::PathConflict {
                        target: PathTarget {
                            space_id: address.scope.scope().space_id.clone(),
                            parent: (!dest.is_root).then(|| parent.clone()),
                            component: source_leaf.to_owned(),
                        },
                    }
                    .into());
                }
            }
            if source.parent.as_ref() == Some(&parent) {
                FolderRoute::new(
                    source,
                    FolderOperation::Unchanged {
                        move_parent: Some(parent),
                    },
                    None,
                )
            } else {
                FolderRoute::new(source, FolderOperation::Move { parent }, Some(&dest))
            }
        }
        ParsedFolderArgs::Rename(args) => {
            let address =
                FolderAddress::open(call, args.project.as_deref(), args.session.as_ref()).await?;
            let source = address.resolve(call, &args.folder).await?;
            if source.is_root {
                return Err(invalid(ValidationReason::InvalidState));
            }
            admit_folder_snapshot(call, &address.scope, &source).await?;
            let source_leaf = source.path.rsplit('/').next().unwrap_or("");
            let key_changed = lookup_key(source_leaf) != lookup_key(&args.name);
            if source.project_meta.is_some() {
                authorize_space_wide_project_folder_op(call, &address.scope).await?;
                if key_changed {
                    return Err(invalid(ValidationReason::InvalidState));
                }
            }
            authorize_folder_direct_write(call, &address.scope, &source).await?;
            call.registry
                .catalog
                .authorize_folder_subtree_write(
                    address.scope.clone(),
                    source.reference.folder_id.clone(),
                    FolderWriteCheck::Live(source.revision.clone()),
                )
                .await?;
            if key_changed {
                check_rename_sibling(call, &address.scope, &source, &args.name).await?;
            }
            let unchanged = if source.project_meta.is_some() {
                source_leaf == args.name
            } else {
                same_name(&source, &args.name, &args.name)
            };
            let operation = if unchanged {
                FolderOperation::Unchanged { move_parent: None }
            } else {
                FolderOperation::Rename
            };
            FolderRoute::new(source, operation, None)
        }
        ParsedFolderArgs::RenameProject(args, new_key) => {
            let (scope, project) =
                session::resolve_project_for_direct_write(call, &args.project).await?;
            authorize_space_wide_project_folder_op(call, &scope).await?;
            let source = snapshot_by_id(call, &scope, &project.folder.folder_id).await?;
            if source.revision != project.revision {
                return Err(DomainError::RevisionConflict {
                    current: source.revision,
                    lineage: None,
                }
                .into());
            }
            admit_folder_snapshot(call, &scope, &source).await?;
            authorize_folder_direct_write(call, &scope, &source).await?;
            call.registry
                .catalog
                .authorize_folder_subtree_write(
                    scope.clone(),
                    source.reference.folder_id.clone(),
                    FolderWriteCheck::Live(source.revision.clone()),
                )
                .await?;
            let display_name = args.display_name.as_deref().unwrap_or(&project.name);
            if source.is_root && args.display_name.is_some() {
                validate_root_project_display_name(display_name)?;
            }
            let old_key = lookup_key(&project.project_slug);
            let source_leaf = source.path.rsplit('/').next().unwrap_or("");
            let slug_changed = if let (Some(slug), Some(new_key)) = (&args.slug, new_key) {
                if old_key != *new_key {
                    match call
                        .registry
                        .catalog
                        .project_by_slug(scope.clone(), slug.clone())
                        .await
                    {
                        Ok(existing)
                            if existing.folder != project.folder
                                && lookup_key(&existing.project_slug) == *new_key =>
                        {
                            return Err(DomainError::PathConflict {
                                target: PathTarget {
                                    space_id: scope.scope().space_id.clone(),
                                    parent: None,
                                    component: slug.clone(),
                                },
                            }
                            .into());
                        }
                        Ok(_) | Err(PortError::Domain(DomainError::ResourceNotFound)) => {}
                        Err(error) => return Err(error),
                    }
                }
                // Only projects whose physical leaf still tracks their handle
                // rename a file-system component when their logical address changes.
                let coupled = !source.is_root && lookup_key(source_leaf) == old_key;
                let changed = project.project_slug != *slug || (coupled && source_leaf != slug);
                if coupled && changed {
                    PortableFilename::parse(slug)?;
                    if old_key != *new_key {
                        check_rename_sibling(call, &scope, &source, slug).await?;
                    }
                }
                changed
            } else {
                false
            };
            let operation = if !slug_changed && project.name == display_name {
                FolderOperation::Unchanged { move_parent: None }
            } else {
                FolderOperation::RenameProject
            };
            FolderRoute::new(source, operation, None)
        }
    }
}

fn same_name(source: &FolderSnapshot, leaf: &str, display_name: &str) -> bool {
    source.path.rsplit('/').next() == Some(leaf) && source.name == display_name
}

async fn admit_trashed_replay_folder(
    call: &ToolCallContext<'_>,
    scope: &SpaceContext,
    folder_id: &FolderId,
) -> Result<(), PortError> {
    let reference = FolderRef {
        space_id: scope.scope().space_id.clone(),
        folder_id: folder_id.clone(),
    };
    let live = call
        .registry
        .catalog
        .trashed_folder_ancestry(call.account(), reference.clone())
        .await?;
    if live.reference != reference {
        return Err(DomainError::ResourceNotFound.into());
    }
    corpus::admit_folder_boundary(call, scope, &reference, live.project.as_ref(), None).await?;
    let class = scope
        .auth()
        .folder_mutation_class(&scope.scope().space_id)?;
    corpus::admit_folder_write(call, scope, &reference, live.project.as_ref(), class).await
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
    let scope = call
        .narrow_project_scope(call.space(route.scope.clone())?)
        .await?;
    let target_is_project = route.is_project;
    let is_project_folder_op = matches!(name, ToolName::RenameFolder | ToolName::MoveFolder);
    if name == ToolName::RenameProject || (is_project_folder_op && target_is_project) {
        authorize_space_wide_project_folder_op(call, &scope).await?;
    }
    let in_app = matches!(
        call.target,
        super::super::EgressTarget::InAppProvider { .. }
    );
    if in_app || (is_project_folder_op && !target_is_project) {
        match snapshot_by_id(call, &scope, &route.folder).await {
            Ok(source) => {
                if source.project_meta.is_some() && is_project_folder_op {
                    authorize_space_wide_project_folder_op(call, &scope).await?;
                }
                if in_app {
                    admit_folder_snapshot(call, &scope, &source).await?;
                }
            }
            Err(PortError::Domain(DomainError::ResourceNotFound)) if replayed => {
                if in_app {
                    admit_trashed_replay_folder(call, &scope, &route.folder).await?;
                }
                if is_project_folder_op && !target_is_project {
                    let live = call
                        .registry
                        .catalog
                        .trashed_folder_ancestry(
                            call.account(),
                            FolderRef {
                                space_id: scope.scope().space_id.clone(),
                                folder_id: route.folder.clone(),
                            },
                        )
                        .await?;
                    if live.project.as_ref() == Some(&route.folder) {
                        authorize_space_wide_project_folder_op(call, &scope).await?;
                    }
                }
            }
            Err(error) => return Err(error),
        }
        let dest_parent = match &route.operation {
            FolderOperation::Move { parent } => Some(parent),
            FolderOperation::Unchanged { move_parent } => move_parent.as_ref(),
            _ => None,
        };
        if in_app && let Some(parent) = dest_parent {
            match snapshot_by_id(call, &scope, parent).await {
                Ok(live_dest) => admit_folder_snapshot(call, &scope, &live_dest).await?,
                Err(PortError::Domain(DomainError::ResourceNotFound)) if replayed => {
                    admit_trashed_replay_folder(call, &scope, parent).await?;
                }
                Err(error) => return Err(error),
            }
        }
    }
    let identity = call.command_identity(&route.scope, name.name(), 0);
    let preconditions = Preconditions {
        revision: Some(route.revision.clone()),
        ..Preconditions::default()
    };
    let folder = route.folder;
    let unchanged_move_parent = match &route.operation {
        FolderOperation::Unchanged { move_parent } => move_parent.clone(),
        _ => None,
    };
    let committed = match (route.operation, parsed) {
        (FolderOperation::Move { parent, .. }, ParsedFolderArgs::Move(_)) => Some(
            call.registry
                .engine
                .move_folder(
                    call.corpus_writer(scope.clone()).await?,
                    Mutation {
                        identity,
                        preconditions,
                        input: MoveFolder {
                            folder: folder.clone(),
                            new_parent: Some(parent),
                        },
                    },
                )
                .await?,
        ),
        (FolderOperation::Rename, ParsedFolderArgs::Rename(args)) => Some(
            call.registry
                .engine
                .rename_folder(
                    call.corpus_writer(scope.clone()).await?,
                    Mutation {
                        identity,
                        preconditions,
                        input: RenameFolder {
                            folder: folder.clone(),
                            name: args.name,
                        },
                    },
                )
                .await?,
        ),
        (FolderOperation::RenameProject, ParsedFolderArgs::RenameProject(args, _)) => Some(
            call.registry
                .engine
                .rename_project(
                    call.corpus_writer(scope.clone()).await?,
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
                .await?,
        ),
        (FolderOperation::Unchanged { .. }, _) => None,
        _ => return Err(invalid(ValidationReason::SourceMismatch)),
    };
    const LABEL: &str = "notarium.mcp.folder-receipt.v1";
    if let Some(committed) = committed {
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
        let exact_rev = committed.value.revision;
        let snapshot = match snapshot_by_id(call, &scope, &folder).await {
            Ok(current) => Some(current),
            Err(error) if in_app && corpus::hidden(&error) => {
                tracing::debug!(code = error.code(), "folder receipt metadata unavailable");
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
            let proof = match corpus::folder_metadata_proof(call, &scope, &current).await {
                Ok(proof) => Some(proof),
                Err(error) if in_app && corpus::hidden(&error) => {
                    tracing::debug!(code = error.code(), "folder receipt metadata unavailable");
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
            unchanged_move_parent.as_ref(),
            in_app,
        )
        .await;
    }
    let live_attempt = async {
        let fenced = call.corpus_writer(scope.clone()).await?;
        call.registry
            .catalog
            .authorize_folder_subtree_write(
                fenced,
                folder.clone(),
                FolderWriteCheck::Live(route.revision.clone()),
            )
            .await?;
        if let Some(parent) = unchanged_move_parent.as_ref() {
            authorize_move_parent_direct_write(call, &scope, parent, false).await?;
        }
        let current = snapshot_by_id(call, &scope, &folder).await?;
        if current.revision != route.revision {
            return Err(DomainError::RevisionConflict {
                current: current.revision,
                lineage: None,
            }
            .into());
        }
        Ok::<_, PortError>(current)
    }
    .await;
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
                    &scope,
                    &route.revision,
                    &route.ancestor_revisions,
                    &folder,
                    unchanged_move_parent.as_ref(),
                    in_app,
                )
                .await;
            }
            return Err(error);
        }
        Err(error) => return Err(error),
    };
    let (_, settled_replayed) = call
        .journal_plan("folder-unchanged-settled", || async { Ok(true) })
        .await?;
    if settled_replayed {
        call.mark_replayed();
    } else {
        call.mark_committed();
    }
    let proof = match corpus::folder_metadata_proof(call, &scope, &current).await {
        Ok(proof) => Some(proof),
        Err(error) if in_app && corpus::hidden(&error) => {
            tracing::debug!(code = error.code(), "folder unchanged metadata unavailable");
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
    let mut result = json!({
        "outcome": "unchanged",
        "folderId": folder,
        "versionToken": route_revision,
    });
    let current = match snapshot_by_id(call, scope, folder).await {
        Ok(current) => current,
        Err(error)
            if matches!(error, PortError::Domain(DomainError::ResourceNotFound))
                || (in_app && corpus::hidden(&error)) =>
        {
            // A settled no-op survives trash, but it never bypasses the
            // current project's subtree checks or destination write authority.
            call.registry
                .catalog
                .authorize_folder_subtree_write(fenced, folder.clone(), FolderWriteCheck::Replay)
                .await?;
            if let Some(parent) = move_parent {
                authorize_move_parent_direct_write(call, scope, parent, true).await?;
            }
            return if in_app {
                Ok(json!({"outcome":"unchanged"}))
            } else {
                Ok(result)
            };
        }
        Err(error) => return Err(error),
    };
    call.registry
        .catalog
        .authorize_folder_subtree_write(fenced, folder.clone(), FolderWriteCheck::Replay)
        .await?;
    if let Some(parent) = move_parent {
        authorize_move_parent_direct_write(call, scope, parent, true).await?;
    }
    let proof = match corpus::folder_metadata_proof(call, scope, &current).await {
        Ok(proof) => Some(proof),
        Err(error) if in_app && corpus::hidden(&error) => {
            tracing::debug!(code = error.code(), "folder unchanged replay unavailable");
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
