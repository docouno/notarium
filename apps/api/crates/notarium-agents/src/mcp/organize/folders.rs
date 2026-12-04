use notarium_core::{
    DomainError,
    error::{PortError, ValidationReason},
    ids::{EpisodeId, FolderId, RevisionId},
    model::{FolderRef, HistoryScope, PathTarget},
    ports::{
        FolderSnapshot, MoveFolder, Mutation, Preconditions, RenameFolder, RenameProject,
        SpaceContext,
    },
};
use notarium_syntax::unicode::{lookup_key, validate_component};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::super::{ToolCallContext, ToolName, corpus, decode, invalid, session};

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
    slug: String,
    display_name: Option<String>,
}

#[derive(Deserialize, Serialize)]
struct FolderRoute {
    scope: HistoryScope,
    folder: FolderId,
    revision: RevisionId,
    operation: FolderOperation,
    #[serde(default)]
    ancestor_revisions: Vec<(FolderId, RevisionId)>,
}

#[derive(Deserialize, Serialize)]
enum FolderOperation {
    Unchanged,
    Move { parent: FolderId },
    Rename,
    RenameProject,
}

enum ParsedFolderArgs {
    Move(MoveArgs),
    Rename(RenameArgs),
    RenameProject(RenameProjectArgs),
}

fn validate_folder_path(raw: &str, allow_empty: bool) -> Result<(), PortError> {
    let trimmed = raw.trim_matches('/');
    if trimmed.is_empty() {
        return if allow_empty {
            Ok(())
        } else {
            Err(invalid(ValidationReason::InvalidPathComponent))
        };
    }
    let mut depth = 0usize;
    for segment in trimmed.split('/') {
        depth += 1;
        if depth > 256 {
            return Err(invalid(ValidationReason::InvalidPathComponent));
        }
        validate_component(segment)?;
    }
    Ok(())
}

fn parse_args(name: ToolName, args: Value) -> Result<ParsedFolderArgs, PortError> {
    match name {
        ToolName::MoveFolder => {
            let args: MoveArgs = decode(args)?;
            validate_folder_path(&args.folder, false)?;
            validate_folder_path(&args.to_folder, true)?;
            Ok(ParsedFolderArgs::Move(args))
        }
        ToolName::RenameFolder => {
            let args: RenameArgs = decode(args)?;
            validate_folder_path(&args.folder, false)?;
            validate_component(&args.name)?;
            Ok(ParsedFolderArgs::Rename(args))
        }
        ToolName::RenameProject => {
            let args: RenameProjectArgs = decode(args)?;
            validate_component(&args.slug)?;
            if lookup_key(&args.slug) == notarium_syntax::ability::ABILITIES_FOLDER_SLUG {
                return Err(invalid(ValidationReason::InvalidPathComponent));
            }
            if let Some(display_name) = &args.display_name
                && (display_name.trim().is_empty() || display_name.chars().any(char::is_control))
            {
                return Err(invalid(ValidationReason::InvalidPathComponent));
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
        ancestor_revisions: Vec<(FolderId, RevisionId)>,
    ) -> Result<Self, PortError> {
        if source.parent.is_none() {
            return Err(invalid(ValidationReason::InvalidPathComponent));
        }
        Ok(Self {
            scope: source.history,
            folder: source.reference.folder_id,
            revision: source.revision,
            operation,
            ancestor_revisions,
        })
    }
}

fn visible_ancestors<'a>(
    scope: &SpaceContext,
    ancestors: &'a [FolderId],
    self_id: &FolderId,
) -> Vec<&'a FolderId> {
    let project_root = scope
        .auth()
        .spaces()
        .get(&scope.scope().space_id)
        .and_then(|grant| grant.project_root.as_ref());
    let mut out = Vec::new();
    for ancestor in ancestors {
        if ancestor != self_id {
            out.push(ancestor);
        }
        if project_root == Some(ancestor) {
            break;
        }
    }
    out
}

fn visible_ancestor_pairs<'a>(
    scope: &SpaceContext,
    ancestors: &'a [FolderId],
    revisions: &'a [RevisionId],
    self_id: &FolderId,
) -> Option<Vec<(&'a FolderId, &'a RevisionId)>> {
    if ancestors.len() != revisions.len() {
        return None;
    }
    let project_root = scope
        .auth()
        .spaces()
        .get(&scope.scope().space_id)
        .and_then(|grant| grant.project_root.as_ref());
    let mut out = Vec::new();
    for (ancestor, rev) in ancestors.iter().zip(revisions.iter()) {
        if ancestor != self_id {
            out.push((ancestor, rev));
        }
        if project_root == Some(ancestor) {
            break;
        }
    }
    Some(out)
}

async fn capture_ancestor_revisions(
    call: &ToolCallContext<'_>,
    scope: &SpaceContext,
    snapshot: &FolderSnapshot,
    self_id: &FolderId,
    extra_parent: Option<&FolderSnapshot>,
) -> Result<Vec<(FolderId, RevisionId)>, PortError> {
    let mut revs = Vec::new();
    let mut seen = std::collections::BTreeSet::new();
    if let Some(parent) = extra_parent
        && parent.reference.folder_id != *self_id
        && seen.insert(parent.reference.folder_id.clone())
    {
        revs.push((parent.reference.folder_id.clone(), parent.revision.clone()));
    }
    if let Some(pairs) = visible_ancestor_pairs(
        scope,
        &snapshot.ancestor_folders,
        &snapshot.ancestor_revisions,
        self_id,
    ) {
        for (ancestor, rev) in pairs {
            if seen.insert(ancestor.clone()) {
                revs.push((ancestor.clone(), rev.clone()));
            }
        }
        return Ok(revs);
    }
    for ancestor in visible_ancestors(scope, &snapshot.ancestor_folders, self_id) {
        if !seen.insert(ancestor.clone()) {
            continue;
        }
        let snap = snapshot_by_id(call, scope, ancestor).await?;
        revs.push((ancestor.clone(), snap.revision));
    }
    Ok(revs)
}

async fn ancestors_unchanged(
    call: &ToolCallContext<'_>,
    scope: &SpaceContext,
    current: &FolderSnapshot,
    expected: &[(FolderId, RevisionId)],
) -> Result<bool, PortError> {
    if let Some(pairs) = visible_ancestor_pairs(
        scope,
        &current.ancestor_folders,
        &current.ancestor_revisions,
        &current.reference.folder_id,
    ) {
        if pairs.len() != expected.len() {
            return Ok(false);
        }
        let live_map: std::collections::BTreeMap<&FolderId, &RevisionId> =
            pairs.into_iter().collect();
        return Ok(expected
            .iter()
            .all(|(id, rev)| live_map.get(id) == Some(&rev)));
    }
    let live_ancestors: std::collections::BTreeSet<&FolderId> = visible_ancestors(
        scope,
        &current.ancestor_folders,
        &current.reference.folder_id,
    )
    .into_iter()
    .collect();
    if live_ancestors.len() != expected.len() {
        return Ok(false);
    }
    for (ancestor_id, expected_rev) in expected {
        if !live_ancestors.contains(ancestor_id) {
            return Ok(false);
        }
        match snapshot_by_id(call, scope, ancestor_id).await {
            Ok(snap) if &snap.revision == expected_rev => (),
            Ok(_) | Err(PortError::Domain(DomainError::ResourceNotFound)) => return Ok(false),
            Err(error) => return Err(error),
        }
    }
    Ok(true)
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
        let scope = session::space(call, &space).await?;
        let grant = call
            .auth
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
        let base = Some(project.reference.folder_id.clone());
        if let Some(suffix) = corpus::strip_folder_prefix(path, &project.path) {
            match resolve_snapshot(call, &self.scope, base.clone(), &suffix).await {
                Ok(folder) => return Ok(folder),
                Err(PortError::Domain(DomainError::ResourceNotFound)) => {}
                Err(error) => return Err(error),
            }
        }
        match resolve_snapshot(call, &self.scope, base, path).await {
            Ok(folder) => return Ok(folder),
            Err(PortError::Domain(DomainError::ResourceNotFound)) => {}
            Err(error) => return Err(error),
        }
        // A whole-Space credential can fall back to an older Space-relative alias
        // (e.g. a renamed project's former slug), provided the resolved folder
        // belongs to the selected project.
        if self
            .scope
            .auth()
            .spaces()
            .get(&project.reference.space_id)
            .is_some_and(|grant| grant.project_root.is_none())
        {
            let folder = resolve_snapshot(call, &self.scope, None, path).await?;
            if folder.project.as_ref() == Some(&project.reference.folder_id) {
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
    let class = scope
        .auth()
        .folder_mutation_class(&scope.scope().space_id)?;
    corpus::admit_folder_write(
        call,
        scope,
        &folder.reference,
        &folder.ancestor_folders,
        class,
    )
    .await?;
    corpus::record_folder_origin(call, scope, &folder.reference).await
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
    let _ = corpus::authorize_folder_direct_write(
        call,
        scope,
        &snapshot.reference,
        snapshot.project.clone(),
        class,
    )
    .await?;
    Ok(())
}

async fn authorize_space_wide_rename_project(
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

async fn plan(
    call: &ToolCallContext<'_>,
    parsed: &ParsedFolderArgs,
) -> Result<FolderRoute, PortError> {
    match parsed {
        ParsedFolderArgs::Move(args) => {
            let address =
                FolderAddress::open(call, args.project.as_deref(), args.session.as_ref()).await?;
            let source = address.resolve(call, &args.folder).await?;
            admit_folder_snapshot(call, &address.scope, &source).await?;
            authorize_folder_direct_write(call, &address.scope, &source).await?;
            call.registry
                .catalog
                .authorize_folder_subtree_write(
                    address.scope.clone(),
                    source.reference.folder_id.clone(),
                    source.revision.clone(),
                )
                .await?;
            let dest = address.resolve(call, &args.to_folder).await?;
            admit_folder_snapshot(call, &address.scope, &dest).await?;
            authorize_folder_direct_write(call, &address.scope, &dest).await?;
            if dest.reference.folder_id == source.reference.folder_id
                || dest.ancestor_folders.contains(&source.reference.folder_id)
                || dest.ancestor_folders.len() > 256
                || (source.project.as_ref() == Some(&source.reference.folder_id)
                    && dest.parent.is_some())
            {
                return Err(invalid(ValidationReason::InvalidState));
            }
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
                            parent: Some(parent.clone()),
                            component: source_leaf.to_owned(),
                        },
                    }
                    .into());
                }
            }
            let (operation, ancestor_revisions) = if source.parent.as_ref() == Some(&parent) {
                let revs = capture_ancestor_revisions(
                    call,
                    &address.scope,
                    &source,
                    &source.reference.folder_id,
                    None,
                )
                .await?;
                (FolderOperation::Unchanged, revs)
            } else {
                let revs = capture_ancestor_revisions(
                    call,
                    &address.scope,
                    &dest,
                    &source.reference.folder_id,
                    Some(&dest),
                )
                .await?;
                (FolderOperation::Move { parent }, revs)
            };
            FolderRoute::new(source, operation, ancestor_revisions)
        }
        ParsedFolderArgs::Rename(args) => {
            let address =
                FolderAddress::open(call, args.project.as_deref(), args.session.as_ref()).await?;
            let source = address.resolve(call, &args.folder).await?;
            admit_folder_snapshot(call, &address.scope, &source).await?;
            authorize_folder_direct_write(call, &address.scope, &source).await?;
            if source.project.as_ref() == Some(&source.reference.folder_id) {
                return Err(invalid(ValidationReason::InvalidState));
            }
            call.registry
                .catalog
                .authorize_folder_subtree_write(
                    address.scope.clone(),
                    source.reference.folder_id.clone(),
                    source.revision.clone(),
                )
                .await?;
            let source_leaf = source.path.rsplit('/').next().unwrap_or("");
            if lookup_key(source_leaf) != lookup_key(&args.name)
                && let Some(parent_id) = source.parent.as_ref()
                && let Some(existing) = call
                    .registry
                    .engine
                    .resolve_folder_path(
                        address.scope.with_preflight_taint(),
                        Some(parent_id.clone()),
                        args.name.clone(),
                    )
                    .await?
            {
                let parent_path = source
                    .path
                    .rsplit_once('/')
                    .map_or("", |(prefix, _)| prefix);
                if corpus::same_folder_path(
                    &existing.path,
                    &corpus::join_folder_path(parent_path, &args.name),
                ) {
                    return Err(DomainError::PathConflict {
                        target: PathTarget {
                            space_id: address.scope.scope().space_id.clone(),
                            parent: Some(parent_id.clone()),
                            component: args.name.clone(),
                        },
                    }
                    .into());
                }
            }
            let ancestor_revisions = capture_ancestor_revisions(
                call,
                &address.scope,
                &source,
                &source.reference.folder_id,
                None,
            )
            .await?;
            let operation = if same_name(&source, &args.name, &args.name) {
                FolderOperation::Unchanged
            } else {
                FolderOperation::Rename
            };
            FolderRoute::new(source, operation, ancestor_revisions)
        }
        ParsedFolderArgs::RenameProject(args) => {
            let project = session::resolve_project_for_direct_write(call, &args.project).await?;
            if call
                .auth
                .pinned_write_space()
                .is_some_and(|pin| pin != &project.folder.space_id)
            {
                return Err(DomainError::SpaceReadOnly.into());
            }
            let scope = session::space(call, &project.folder.space_id).await?;
            authorize_space_wide_rename_project(call, &scope).await?;
            let source = snapshot_by_id(call, &scope, &project.folder.folder_id).await?;
            admit_folder_snapshot(call, &scope, &source).await?;
            authorize_folder_direct_write(call, &scope, &source).await?;
            call.registry
                .catalog
                .authorize_folder_subtree_write(
                    scope.clone(),
                    source.reference.folder_id.clone(),
                    source.revision.clone(),
                )
                .await?;
            let display_name = args.display_name.as_deref().unwrap_or(&source.name);
            if display_name.trim().is_empty() || display_name.chars().any(char::is_control) {
                return Err(invalid(ValidationReason::InvalidPathComponent));
            }
            if lookup_key(&project.project_slug) != lookup_key(&args.slug) {
                match call
                    .registry
                    .catalog
                    .project_by_slug(scope.clone(), args.slug.clone())
                    .await
                {
                    Ok(existing) if existing.folder != project.folder => {
                        return Err(DomainError::PathConflict {
                            target: PathTarget {
                                space_id: scope.scope().space_id.clone(),
                                parent: None,
                                component: args.slug.clone(),
                            },
                        }
                        .into());
                    }
                    Ok(_) | Err(PortError::Domain(DomainError::ResourceNotFound)) => {}
                    Err(error) => return Err(error),
                }
            }
            let source_leaf = source.path.rsplit('/').next().unwrap_or("");
            if lookup_key(source_leaf) != lookup_key(&args.slug)
                && let Some(existing) = call
                    .registry
                    .engine
                    .resolve_folder_path(scope.with_preflight_taint(), None, args.slug.clone())
                    .await?
                && existing.reference != source.reference
                && corpus::same_folder_path(&existing.path, &args.slug)
            {
                return Err(DomainError::PathConflict {
                    target: PathTarget {
                        space_id: scope.scope().space_id.clone(),
                        parent: None,
                        component: args.slug.clone(),
                    },
                }
                .into());
            }
            let ancestor_revisions = capture_ancestor_revisions(
                call,
                &scope,
                &source,
                &source.reference.folder_id,
                None,
            )
            .await?;
            let operation = if project.project_slug == args.slug
                && same_name(&source, &args.slug, display_name)
            {
                FolderOperation::Unchanged
            } else {
                FolderOperation::RenameProject
            };
            FolderRoute::new(source, operation, ancestor_revisions)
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
        .trashed_folder_ancestry(call.account().with_preflight_taint(), reference.clone())
        .await?;
    if live.reference != reference {
        return Err(DomainError::ResourceNotFound.into());
    }
    let class = scope
        .auth()
        .folder_mutation_class(&scope.scope().space_id)?;
    corpus::admit_folder_write(call, scope, &reference, &live.ancestors, class).await
}

async fn authorize_settled_unchanged_replay(
    call: &ToolCallContext<'_>,
    fenced: &SpaceContext,
    scope: &HistoryScope,
    folder: &FolderRef,
) -> Result<(), PortError> {
    let class = fenced.auth().folder_mutation_class(&scope.space_id)?;
    let lookup_account = notarium_core::ports::AccountContext::new(
        fenced.auth().with_preflight_taint(),
        call.budget(),
    );
    match call
        .registry
        .catalog
        .folder(lookup_account.clone(), folder.clone())
        .await
    {
        Ok(live) => {
            if live.reference != *folder
                || live.space.id != scope.space_id
                || live.lifecycle == notarium_core::model::Lifecycle::Purged
            {
                return Err(DomainError::ResourceNotFound.into());
            }
            fenced.auth().can_view_folder(
                &live.space,
                &folder.folder_id,
                &live.ancestor_folders,
            )?;
            let facts = notarium_core::auth::ResourceFacts {
                space: live.space,
                class,
                project: None,
                ancestor_folders: live.ancestor_folders,
                folder_write_locked: live.write_locked,
                note: None,
            };
            fenced.auth().authorize_direct_write(&facts, &facts)?;
            return Ok(());
        }
        Err(PortError::Domain(DomainError::ResourceNotFound)) => {}
        Err(error) => return Err(error),
    }
    let trashed = call
        .registry
        .catalog
        .trashed_folder_ancestry(lookup_account, folder.clone())
        .await?;
    if trashed.reference != *folder {
        return Err(DomainError::ResourceNotFound.into());
    }
    let space = call
        .registry
        .catalog
        .space(call.budget(), scope.space_id.clone())
        .await?;
    scope.check(&space.history)?;
    fenced
        .auth()
        .can_view_folder(&space.space, &folder.folder_id, &trashed.ancestors)?;
    let facts = notarium_core::auth::ResourceFacts {
        space: space.space,
        class,
        project: trashed.project,
        ancestor_folders: trashed.ancestors,
        folder_write_locked: trashed.write_locked,
        note: None,
    };
    fenced.auth().authorize_direct_write(&facts, &facts)?;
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
    let scope = call.space(route.scope.clone())?;
    if name == ToolName::RenameProject {
        authorize_space_wide_rename_project(call, &scope).await?;
    }
    let in_app = matches!(
        call.target,
        super::super::EgressTarget::InAppProvider { .. }
    );
    if in_app {
        match snapshot_by_id(call, &scope, &route.folder).await {
            Ok(source) => admit_folder_snapshot(call, &scope, &source).await?,
            Err(PortError::Domain(DomainError::ResourceNotFound)) if replayed => {
                admit_trashed_replay_folder(call, &scope, &route.folder).await?;
            }
            Err(error) => return Err(error),
        }
        if let FolderOperation::Move { parent, .. } = &route.operation {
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
        (FolderOperation::RenameProject, ParsedFolderArgs::RenameProject(args)) => Some(
            call.registry
                .engine
                .rename_project(
                    call.corpus_writer(scope.clone()).await?,
                    Mutation {
                        identity,
                        preconditions,
                        input: RenameProject {
                            folder: folder.clone(),
                            name: args.slug,
                            display_name: args.display_name,
                        },
                    },
                )
                .await?,
        ),
        (FolderOperation::Unchanged, _) => None,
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
            let stable_ancestors = if current.revision == exact_rev {
                match ancestors_unchanged(call, &scope, &current, &route.ancestor_revisions).await {
                    Ok(unchanged) => unchanged,
                    Err(error) if in_app && corpus::hidden(&error) => {
                        tracing::debug!(code = error.code(), "folder receipt metadata unavailable");
                        return Ok(json!({"outcome": "applied"}));
                    }
                    Err(error) => {
                        return Err(super::super::note_tools::post_commit_error(LABEL, error));
                    }
                }
            } else {
                false
            };
            if current.revision == exact_rev && stable_ancestors {
                let proof = match corpus::folder_metadata(call, &scope, &current).await {
                    Ok(proof) => proof,
                    Err(error) if in_app && corpus::hidden(&error) => {
                        tracing::debug!(code = error.code(), "folder receipt metadata unavailable");
                        return Ok(json!({"outcome": "applied"}));
                    }
                    Err(error) => {
                        return Err(super::super::note_tools::post_commit_error(LABEL, error));
                    }
                };
                result["path"] = proof["path"].clone();
                if name == ToolName::RenameProject {
                    let space = proof["spaceSlug"].as_str().ok_or_else(|| {
                        super::super::note_tools::post_commit_error(
                            LABEL,
                            invalid(ValidationReason::InvalidState),
                        )
                    })?;
                    let slug = proof["projectSlug"].as_str().ok_or_else(|| {
                        super::super::note_tools::post_commit_error(
                            LABEL,
                            invalid(ValidationReason::InvalidState),
                        )
                    })?;
                    result["handle"] = Value::String(format!("{space}/{slug}"));
                    result["displayName"] = proof["name"].clone();
                }
            } else if in_app {
                // Verify live provider disclosure visibility without returning
                // a later manual edit's mutated path or display name.
                if let Err(error) = corpus::folder_metadata(call, &scope, &current).await {
                    if corpus::hidden(&error) {
                        tracing::debug!(code = error.code(), "folder receipt metadata unavailable");
                        return Ok(json!({"outcome": "applied"}));
                    }
                    return Err(super::super::note_tools::post_commit_error(LABEL, error));
                }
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
            in_app,
        )
        .await;
    }
    let live_attempt = async {
        let fenced = call.corpus_writer(scope.clone()).await?;
        call.registry
            .catalog
            .authorize_folder_subtree_write(fenced, folder.clone(), route.revision.clone())
            .await?;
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
    let stable_ancestors =
        match ancestors_unchanged(call, &scope, &current, &route.ancestor_revisions).await {
            Ok(stable) => stable,
            Err(error) if in_app && corpus::hidden(&error) => {
                tracing::debug!(code = error.code(), "folder unchanged metadata unavailable");
                return Ok(json!({"outcome": "unchanged"}));
            }
            Err(error) => {
                return Err(super::super::note_tools::post_commit_error(LABEL, error));
            }
        };
    let proof = match corpus::folder_metadata(call, &scope, &current).await {
        Ok(proof) => proof,
        Err(error) if in_app && corpus::hidden(&error) => {
            tracing::debug!(code = error.code(), "folder unchanged metadata unavailable");
            return Ok(json!({"outcome": "unchanged"}));
        }
        Err(error) => {
            return Err(super::super::note_tools::post_commit_error(LABEL, error));
        }
    };
    let mut result = json!({
        "outcome": "unchanged",
        "folderId": current.reference.folder_id,
        "versionToken": current.revision,
    });
    if stable_ancestors {
        result["path"] = proof["path"].clone();
        if name == ToolName::RenameProject {
            let space = proof["spaceSlug"].as_str().ok_or_else(|| {
                super::super::note_tools::post_commit_error(
                    LABEL,
                    invalid(ValidationReason::InvalidState),
                )
            })?;
            let slug = proof["projectSlug"].as_str().ok_or_else(|| {
                super::super::note_tools::post_commit_error(
                    LABEL,
                    invalid(ValidationReason::InvalidState),
                )
            })?;
            result["handle"] = Value::String(format!("{space}/{slug}"));
            result["displayName"] = proof["name"].clone();
        }
    }
    Ok(result)
}

async fn replay_folder_unchanged(
    call: &mut ToolCallContext<'_>,
    name: ToolName,
    scope: &SpaceContext,
    route_revision: &RevisionId,
    ancestor_revisions: &[(FolderId, RevisionId)],
    folder: &FolderId,
    in_app: bool,
) -> Result<Value, PortError> {
    const LABEL: &str = "notarium.mcp.folder-unchanged-replay.v1";
    let route_scope = scope.scope();
    let fenced = call.corpus_writer(scope.clone()).await?;
    let snapshot = match snapshot_by_id(call, scope, folder).await {
        Ok(current) => Some(current),
        Err(PortError::Domain(DomainError::ResourceNotFound)) => None,
        Err(error) if in_app && corpus::hidden(&error) => {
            // Verify live write authority even when provider disclosure is hidden.
            let folder_ref = FolderRef {
                space_id: route_scope.space_id.clone(),
                folder_id: folder.clone(),
            };
            authorize_settled_unchanged_replay(call, &fenced, route_scope, &folder_ref).await?;
            tracing::debug!(code = error.code(), "folder unchanged replay unavailable");
            return Ok(json!({"outcome": "unchanged"}));
        }
        Err(error) => return Err(error),
    };
    let mut result = json!({
        "outcome": "unchanged",
        "folderId": folder,
        "versionToken": route_revision,
    });
    if let Some(current) = snapshot {
        call.registry
            .catalog
            .authorize_folder_subtree_write(fenced, folder.clone(), current.revision.clone())
            .await?;
        let stable_ancestors = if &current.revision == route_revision {
            match ancestors_unchanged(call, scope, &current, ancestor_revisions).await {
                Ok(stable) => stable,
                Err(error) if in_app && corpus::hidden(&error) => {
                    tracing::debug!(code = error.code(), "folder unchanged replay unavailable");
                    return Ok(json!({"outcome": "unchanged"}));
                }
                Err(error) => {
                    return Err(super::super::note_tools::post_commit_error(LABEL, error));
                }
            }
        } else {
            false
        };
        if &current.revision == route_revision && stable_ancestors {
            let proof = match corpus::folder_metadata(call, scope, &current).await {
                Ok(proof) => proof,
                Err(error) if in_app && corpus::hidden(&error) => {
                    tracing::debug!(code = error.code(), "folder unchanged replay unavailable");
                    return Ok(json!({"outcome": "unchanged"}));
                }
                Err(error) => {
                    return Err(super::super::note_tools::post_commit_error(LABEL, error));
                }
            };
            result["path"] = proof["path"].clone();
            if name == ToolName::RenameProject {
                let space = proof["spaceSlug"].as_str().ok_or_else(|| {
                    super::super::note_tools::post_commit_error(
                        LABEL,
                        invalid(ValidationReason::InvalidState),
                    )
                })?;
                let slug = proof["projectSlug"].as_str().ok_or_else(|| {
                    super::super::note_tools::post_commit_error(
                        LABEL,
                        invalid(ValidationReason::InvalidState),
                    )
                })?;
                result["handle"] = Value::String(format!("{space}/{slug}"));
                result["displayName"] = proof["name"].clone();
            }
        } else if in_app && let Err(error) = corpus::folder_metadata(call, scope, &current).await {
            if corpus::hidden(&error) {
                tracing::debug!(code = error.code(), "folder unchanged replay unavailable");
                return Ok(json!({"outcome": "unchanged"}));
            }
            return Err(super::super::note_tools::post_commit_error(LABEL, error));
        }
    } else {
        let folder_ref = FolderRef {
            space_id: route_scope.space_id.clone(),
            folder_id: folder.clone(),
        };
        authorize_settled_unchanged_replay(call, &fenced, route_scope, &folder_ref).await?;
        if in_app && let Err(error) = admit_trashed_replay_folder(call, scope, folder).await {
            if corpus::hidden(&error) {
                tracing::debug!(code = error.code(), "folder unchanged replay unavailable");
                return Ok(json!({"outcome": "unchanged"}));
            }
            return Err(error);
        }
    }
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::corpus::strip_folder_prefix;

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
