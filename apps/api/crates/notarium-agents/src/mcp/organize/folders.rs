use notarium_core::{
    DomainError,
    classes::DocClass,
    error::{PortError, ValidationReason},
    ids::{EpisodeId, FolderId, RevisionId},
    model::{FolderRef, HistoryScope},
    ports::{
        ClassEgressScope, FolderEgressScope, FolderSnapshot, FolderWriteOutcome, MoveFolder,
        Mutation, Preconditions, RenameFolder, RenameProject, SpaceContext, TrashedFolderAncestry,
    },
};
use notarium_syntax::ability::project_slug_key;
use notarium_syntax::unicode::PortableFilename;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::super::{
    ToolCallContext, ToolName, corpus, decode, invalid,
    note_tools::{finish_commit_receipt_error, post_commit_error, validate_folder_path},
    session,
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
#[serde(deny_unknown_fields)]
struct FolderRoute {
    scope: HistoryScope,
    folder: FolderId,
    revision: RevisionId,
    mutation_class: DocClass,
    is_project: bool,
    contains_project: bool,
    #[serde(deserialize_with = "notarium_core::ports::control::deserialize_required_option")]
    addressed_project: Option<FolderId>,
    #[serde(deserialize_with = "notarium_core::ports::control::deserialize_required_option")]
    planned_project: Option<FolderId>,
    space_metadata_probed: bool,
    operation: FolderOperation,
    ancestor_revisions: Vec<(FolderId, RevisionId)>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
enum FolderOperation {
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
        _ => Err(invalid(ValidationReason::InvalidQuery)),
    }
}

impl FolderRoute {
    fn requires_space_wide_post_write(&self, name: ToolName) -> bool {
        self.addressed_project.is_none()
            || self.space_metadata_probed
            || name == ToolName::RenameProject
            || (matches!(name, ToolName::RenameFolder | ToolName::MoveFolder)
                && (self.is_project || self.contains_project))
    }

    async fn confine_post_write(
        &self,
        call: &ToolCallContext<'_>,
        post_scope: SpaceContext,
        name: ToolName,
    ) -> Result<SpaceContext, PortError> {
        let confined = call.confine_post_write_scope(post_scope).await?;
        let space_id = &confined.scope().space_id;
        if call.is_in_app() {
            if !confined
                .auth()
                .spaces()
                .get(space_id)
                .is_some_and(|grant| grant.read_classes.contains(&self.mutation_class))
            {
                return Err(DomainError::ResourceNotFound.into());
            }
            if let Some(addressed) = &self.addressed_project
                && !confined.auth().can_access_project(space_id, addressed)
            {
                return Err(DomainError::ResourceNotFound.into());
            }
        }
        if self.requires_space_wide_post_write(name) {
            authorize_space_wide_project_folder_op(call, &confined).await?;
            call.record_space_metadata(space_id)?;
        }
        Ok(confined)
    }

    fn new(
        source: FolderSnapshot,
        mutation_class: DocClass,
        operation: FolderOperation,
        destination: Option<&FolderSnapshot>,
        addressed_project: Option<FolderId>,
        space_metadata_probed: bool,
        contains_project: bool,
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
            mutation_class,
            is_project: source.project_meta.is_some(),
            contains_project,
            planned_project: addressed_project.clone().or(source.project),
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
    mutation_class: DocClass,
    project: Option<FolderSnapshot>,
    space_metadata_probed: bool,
}

impl FolderAddress {
    async fn open(
        call: &ToolCallContext<'_>,
        project: Option<&str>,
        episode: Option<&EpisodeId>,
    ) -> Result<Self, PortError> {
        if let Some(pin) = call.auth.pinned_write_space() {
            let pin_scope = session::space(call, pin).await?;
            pin_scope.auth().folder_mutation_class(pin)?;
        }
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
        let mutation_class = scope.auth().folder_mutation_class(&space)?;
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
            mutation_class,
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
    .await?;
    call.record_folder_scope(FolderEgressScope {
        space_id: scope.scope().space_id.clone(),
        project: folder.project.clone(),
    })?;
    if notarium_core::classes::project_path_requires_space_wide(
        &scope.scope().space_id,
        folder.project.as_ref(),
        &folder.ancestor_folders,
        scope.auth(),
    ) {
        call.record_space_metadata(&scope.scope().space_id)?;
    }
    call.record_class_scope(ClassEgressScope {
        space_id: scope.scope().space_id.clone(),
        project: folder.project.clone(),
        class,
    })?;
    Ok(())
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
    corpus::authorize_active_folder_direct_write(call, scope, &snapshot.reference, class).await?;
    Ok(())
}

async fn authorize_space_wide_project_folder_op(
    call: &ToolCallContext<'_>,
    scope: &SpaceContext,
) -> Result<(), PortError> {
    if !scope.auth().can_access_space_wide(&scope.scope().space_id) {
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
            let mut address =
                FolderAddress::open(call, args.project.as_deref(), args.session.as_ref()).await?;
            let mutation_class = address.mutation_class;
            let addressed_project = address
                .project
                .as_ref()
                .map(|p| p.reference.folder_id.clone());
            let source = address.resolve(call, &args.folder).await?;
            admit_folder_snapshot(call, &address.scope, &source).await?;
            let contains_project = source.project_meta.is_some();
            if contains_project {
                authorize_space_wide_project_folder_op(call, &address.scope).await?;
                call.record_space_metadata(&address.scope.scope().space_id)?;
            }
            authorize_folder_direct_write(call, &address.scope, &source).await?;
            if source.is_root {
                return Err(invalid(ValidationReason::InvalidState));
            }
            let dest = address.resolve(call, &args.to_folder).await?;
            admit_folder_snapshot(call, &address.scope, &dest).await?;
            authorize_folder_direct_write(call, &address.scope, &dest).await?;
            let parent = dest.reference.folder_id.clone();
            FolderRoute::new(
                source,
                mutation_class,
                FolderOperation::Move { parent },
                Some(&dest),
                addressed_project,
                address.space_metadata_probed,
                contains_project,
            )
        }
        ParsedFolderArgs::Rename(args) => {
            let mut address =
                FolderAddress::open(call, args.project.as_deref(), args.session.as_ref()).await?;
            let mutation_class = address.mutation_class;
            let addressed_project = address
                .project
                .as_ref()
                .map(|p| p.reference.folder_id.clone());
            let source = address.resolve(call, &args.folder).await?;
            admit_folder_snapshot(call, &address.scope, &source).await?;
            let contains_project = source.project_meta.is_some();
            if contains_project {
                authorize_space_wide_project_folder_op(call, &address.scope).await?;
                call.record_space_metadata(&address.scope.scope().space_id)?;
            }
            authorize_folder_direct_write(call, &address.scope, &source).await?;
            if source.is_root {
                return Err(invalid(ValidationReason::InvalidState));
            }
            FolderRoute::new(
                source,
                mutation_class,
                FolderOperation::Rename,
                None,
                addressed_project,
                address.space_metadata_probed,
                contains_project,
            )
        }
        ParsedFolderArgs::RenameProject(args) => {
            let (scope, project) = session::resolve_project_for_direct_write(
                call,
                &args.project,
                session::DirectWriteKind::FolderMutation,
            )
            .await?;
            let mutation_class = scope
                .auth()
                .folder_mutation_class(&scope.scope().space_id)?;
            authorize_space_wide_project_folder_op(call, &scope).await?;
            call.record_space_metadata(&scope.scope().space_id)?;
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
            let addressed_project = Some(source.reference.folder_id.clone());
            FolderRoute::new(
                source,
                mutation_class,
                FolderOperation::RenameProject,
                None,
                addressed_project,
                false,
                true,
            )
        }
    }
}

async fn load_trashed_replay_folder(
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
        return Err(invalid(ValidationReason::SourceMismatch));
    }
    if call.is_in_app() {
        let class = scope
            .auth()
            .folder_mutation_class(&scope.scope().space_id)?;
        corpus::admit_folder_write(call, scope, &reference, live.project.as_ref(), class).await?;
        call.record_folder_scope(FolderEgressScope {
            space_id: scope.scope().space_id.clone(),
            project: live.project.clone(),
        })?;
        call.record_class_scope(ClassEgressScope {
            space_id: scope.scope().space_id.clone(),
            project: live.project.clone(),
            class,
        })?;
    }
    Ok(live)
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
    let (mut route, replayed) = call
        .journal_plan("folder-route", || {
            super::super::box_future(|| plan(call, &parsed))
        })
        .await?;
    let scope = call.confined_space(route.scope.clone()).await?;
    let space_id = &scope.scope().space_id;
    call.authorize_space_write(&scope)?;
    scope.auth().folder_mutation_class(space_id)?;
    if call.is_in_app()
        && !scope
            .auth()
            .spaces()
            .get(space_id)
            .is_some_and(|grant| grant.read_classes.contains(&route.mutation_class))
    {
        return Err(DomainError::ResourceNotFound.into());
    }
    if replayed
        && let Some(addressed) = &route.addressed_project
        && !scope.auth().can_access_project(space_id, addressed)
    {
        return Err(DomainError::ResourceNotFound.into());
    }
    let target_is_project = route.is_project;
    let is_project_folder_op = matches!(name, ToolName::RenameFolder | ToolName::MoveFolder);
    if route.requires_space_wide_post_write(name) {
        authorize_space_wide_project_folder_op(call, &scope).await?;
        call.record_space_metadata(space_id)?;
    }
    let dest_parent = match &route.operation {
        FolderOperation::Move { parent } => Some(parent.clone()),
        _ => None,
    };
    let in_app = call.is_in_app();
    if in_app || (is_project_folder_op && !target_is_project) || replayed {
        match snapshot_by_id(call, &scope, &route.folder).await {
            Ok(source) => {
                if source.project_meta.is_some() && is_project_folder_op {
                    authorize_space_wide_project_folder_op(call, &scope).await?;
                    call.record_space_metadata(space_id)?;
                }
                if in_app {
                    admit_folder_snapshot(call, &scope, &source).await?;
                }
            }
            Err(PortError::Domain(DomainError::ResourceNotFound)) if replayed => {
                let live = load_trashed_replay_folder(call, &scope, &route.folder).await?;
                if is_project_folder_op
                    && !target_is_project
                    && live.project.as_ref() == Some(&route.folder)
                {
                    authorize_space_wide_project_folder_op(call, &scope).await?;
                    call.record_space_metadata(space_id)?;
                }
            }
            Err(error) => return Err(error),
        }
        if (in_app || replayed)
            && let Some(parent) = &dest_parent
        {
            match snapshot_by_id(call, &scope, parent).await {
                Ok(live_dest) => {
                    if in_app {
                        admit_folder_snapshot(call, &scope, &live_dest).await?;
                    }
                }
                Err(PortError::Domain(DomainError::ResourceNotFound)) if replayed => {
                    let _ = load_trashed_replay_folder(call, &scope, parent).await?;
                }
                Err(error) => return Err(error),
            }
        }
    }
    if in_app
        && is_project_folder_op
        && scope.auth().can_access_space_wide(space_id)
        && call
            .provider_selection(&scope)
            .await?
            .is_some_and(|sel| sel.project_only.is_none())
    {
        call.precheck_folder_scope_capacity(FolderEgressScope {
            space_id: space_id.clone(),
            project: None,
        })?;
    }
    let identity = call.command_identity(&route.scope, name.name(), 0);
    let preconditions = Preconditions {
        revision: Some(route.revision.clone()),
        ..Preconditions::default()
    };
    let folder = route.folder.clone();
    let fenced = call.corpus_writer(scope.clone()).await?;
    let post_scope = call.post_write_scope(&fenced)?;
    let outcome = match (&route.operation, parsed) {
        (FolderOperation::Move { parent }, ParsedFolderArgs::Move(_)) => {
            call.registry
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
        }
        (FolderOperation::Rename, ParsedFolderArgs::Rename(args)) => {
            call.registry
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
        }
        (FolderOperation::RenameProject, ParsedFolderArgs::RenameProject(args)) => {
            call.registry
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
        }
        _ => return Err(invalid(ValidationReason::SourceMismatch)),
    };
    let outcome = match outcome {
        Ok(outcome) => outcome,
        Err(PortError::Domain(DomainError::AbilityWriteForbidden))
            if call.is_in_app() && is_project_folder_op =>
        {
            if matches!(
                call.auth.kind(),
                notarium_core::auth::PrincipalKind::Keeper(_)
            ) {
                return Err(DomainError::ResourceNotFound.into());
            }
            let selection = call
                .provider_selection(&scope)
                .await
                .map_err(|err| call.collapse_hidden(err))?;
            if selection
                .as_ref()
                .is_none_or(|sel| !sel.policy.allowed_classes.contains(&DocClass::Skill))
            {
                return Err(DomainError::ResourceNotFound.into());
            }
            let grant_pin = scope
                .auth()
                .spaces()
                .get(space_id)
                .and_then(|grant| grant.project_root.clone());
            let confined_project = selection
                .as_ref()
                .and_then(|sel| sel.project_only.as_ref().map(|p| p.folder_id.clone()))
                .or(grant_pin);
            call.record_class_scope(ClassEgressScope {
                space_id: space_id.clone(),
                project: confined_project,
                class: DocClass::Skill,
            })?;
            return Err(DomainError::AbilityWriteForbidden.into());
        }
        Err(PortError::Domain(DomainError::SpaceReadOnly))
            if call.is_in_app()
                && is_project_folder_op
                && scope.auth().can_access_space_wide(space_id) =>
        {
            if let Ok(Some(selection)) = call.provider_selection(&scope).await
                && selection.project_only.is_none()
            {
                call.record_space_metadata(space_id)?;
            }
            return Err(DomainError::SpaceReadOnly.into());
        }
        Err(error) => return Err(error),
    };
    const LABEL: &str = "notarium.mcp.folder-receipt.v1";
    let replayed = outcome.replayed();
    call.mark_write_outcome(replayed);
    if let Some(receipt) = outcome.receipt() {
        route
            .scope
            .check(receipt.scope())
            .map_err(|error| post_commit_error(LABEL, error.into()))?;
    }
    let outcome_kind = match &outcome {
        FolderWriteOutcome::Applied(_) => "applied",
        FolderWriteOutcome::Unchanged { .. } => "unchanged",
    };
    let rev = outcome.into_value();
    if rev.folder
        != (FolderRef {
            space_id: route.scope.space_id.clone(),
            folder_id: folder.clone(),
        })
    {
        return Err(post_commit_error(
            LABEL,
            invalid(ValidationReason::SourceMismatch),
        ));
    }
    if rev.contains_project {
        route.contains_project = true;
    }
    let post_scope = route
        .confine_post_write(call, post_scope, name)
        .await
        .map_err(|err| finish_commit_receipt_error(LABEL, replayed, call.collapse_hidden(err)))?;
    let current = snapshot_by_id(call, &post_scope, &folder).await;
    folder_receipt(
        call,
        &post_scope,
        &route,
        current,
        &rev.revision,
        outcome_kind,
    )
    .await
    .map_err(|err| finish_commit_receipt_error(LABEL, replayed, call.collapse_hidden(err)))
}

async fn folder_receipt(
    call: &mut ToolCallContext<'_>,
    scope: &SpaceContext,
    route: &FolderRoute,
    current: Result<FolderSnapshot, PortError>,
    revision: &RevisionId,
    outcome: &str,
) -> Result<Value, PortError> {
    let proof = match current {
        Ok(current) => corpus::folder_metadata_proof(call, scope, &current).await,
        Err(error) => Err(error),
    };
    let mut result = json!({
        "outcome": outcome,
        "folderId": route.folder,
        "versionToken": revision,
    });
    match proof {
        Ok(proof) => {
            if &proof.revision == revision
                && proof_ancestors_unchanged(&proof, &route.folder, &route.ancestor_revisions)
            {
                include_folder_metadata(&mut result, call.tool, &proof.card)?;
            }
        }
        Err(error) if call.is_in_app() && corpus::hidden(&error) => {
            return Ok(json!({"outcome": outcome}));
        }
        Err(PortError::Domain(DomainError::ResourceNotFound)) if !call.is_in_app() => {}
        Err(error) => return Err(error),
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

    #[test]
    fn folder_route_requires_space_wide_when_subtree_contains_project() {
        use super::{FolderOperation, FolderRoute, ToolName};
        use notarium_core::{
            classes::DocClass,
            ids::{FolderId, HistoryIncarnation, RevisionId, SpaceId},
            model::HistoryScope,
        };

        let scope = HistoryScope {
            space_id: SpaceId::from_bytes([1; 16]),
            incarnation: HistoryIncarnation::from_bytes([2; 16]),
        };
        let project = FolderId::from_bytes([3; 16]);
        let mut route = FolderRoute {
            scope,
            folder: FolderId::from_bytes([4; 16]),
            revision: RevisionId::from_bytes([5; 16]),
            mutation_class: DocClass::UserDoc,
            addressed_project: Some(project.clone()),
            planned_project: Some(project),
            is_project: false,
            contains_project: false,
            space_metadata_probed: false,
            operation: FolderOperation::Rename,
            ancestor_revisions: Vec::new(),
        };
        assert!(!route.requires_space_wide_post_write(ToolName::RenameFolder));
        assert!(!route.requires_space_wide_post_write(ToolName::MoveFolder));
        assert!(route.requires_space_wide_post_write(ToolName::RenameProject));

        route.contains_project = true;
        assert!(route.requires_space_wide_post_write(ToolName::RenameFolder));
        assert!(route.requires_space_wide_post_write(ToolName::MoveFolder));
    }
}
