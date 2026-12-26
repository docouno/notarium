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
struct FolderRoute {
    scope: HistoryScope,
    folder: FolderId,
    revision: RevisionId,
    mutation_class: DocClass,
    is_project: bool,
    contains_project: bool,
    addressed_project: Option<FolderId>,
    planned_project: Option<FolderId>,
    space_metadata_probed: bool,
    operation: FolderOperation,
    ancestor_revisions: Vec<(FolderId, RevisionId)>,
}

struct ObservedFolderScope {
    history: HistoryScope,
    mutation_class: DocClass,
    addressed_project: Option<FolderId>,
    requires_space_wide: bool,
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
        _ => Err(invalid(ValidationReason::InvalidQuery)),
    }
}

async fn confine_folder_scope(
    call: &ToolCallContext<'_>,
    post_scope: SpaceContext,
    mutation_class: DocClass,
    addressed_project: Option<&FolderId>,
    requires_space_wide: bool,
    record_space_metadata: bool,
) -> Result<SpaceContext, PortError> {
    let confined = call.confine_post_write_scope(post_scope).await?;
    if call.is_in_app() {
        let space_id = &confined.scope().space_id;
        if !confined
            .auth()
            .spaces()
            .get(space_id)
            .is_some_and(|grant| grant.read_classes.contains(&mutation_class))
        {
            return Err(DomainError::ResourceNotFound.into());
        }
        if let Some(addressed) = addressed_project
            && !confined.auth().can_access_project(space_id, addressed)
        {
            return Err(DomainError::ResourceNotFound.into());
        }
        if requires_space_wide {
            authorize_space_wide_project_folder_op(call, &confined).await?;
            if record_space_metadata {
                call.record_space_metadata_witness(space_id)?;
            }
        }
    }
    Ok(confined)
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
        let requires_space_wide = self.requires_space_wide_post_write(name);
        confine_folder_scope(
            call,
            post_scope,
            self.mutation_class,
            self.addressed_project.as_ref(),
            requires_space_wide,
            requires_space_wide,
        )
        .await
    }

    async fn witness_project_drift(
        &mut self,
        call: &ToolCallContext<'_>,
        scope: &SpaceContext,
        live_project: Option<&FolderId>,
    ) -> Result<(), PortError> {
        if live_project != self.planned_project.as_ref() {
            authorize_space_wide_project_folder_op(call, scope).await?;
            call.record_space_metadata_witness(&scope.scope().space_id)?;
            self.space_metadata_probed = true;
        }
        Ok(())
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
        scope.auth().folder_mutation_class(&space)?;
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
    corpus::authorize_active_folder_direct_write(call, scope, &snapshot.reference, class).await?;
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
    executed_space_wide: bool,
) -> Result<(), PortError> {
    let id = &scope.scope().space_id;
    if call.is_in_app() && executed_space_wide {
        authorize_space_wide_project_folder_op(call, scope).await?;
        call.record_space_projects_witness(id)?;
    }
    Ok(())
}

async fn witness_folder_pair(
    call: &ToolCallContext<'_>,
    scope: &SpaceContext,
    folder: &FolderRef,
    dest_folder: Option<&FolderRef>,
    planned_project: Option<&FolderId>,
) -> Result<(), PortError> {
    for target in std::iter::once(folder).chain(dest_folder.filter(|dest| *dest != folder)) {
        if let Some(origin) = corpus::record_folder_origin_info(call, scope, target).await?
            && origin.project.as_ref() != planned_project
        {
            authorize_space_wide_project_folder_op(call, scope).await?;
            call.record_space_metadata_witness(&scope.scope().space_id)?;
        }
    }
    Ok(())
}

enum FolderErrorContext<'a> {
    Preflight {
        mutation_class: DocClass,
        addressed_project: Option<&'a FolderId>,
        planned_project: Option<&'a FolderId>,
        requires_space_wide: bool,
        pre_commit: &'a notarium_core::ports::BranchEgressScope,
    },
    PostWrite(&'a FolderRoute, &'a notarium_core::ports::BranchEgressScope),
}

async fn map_folder_error(
    call: &ToolCallContext<'_>,
    scope: &SpaceContext,
    folder: &FolderRef,
    dest_folder: Option<&FolderRef>,
    context: FolderErrorContext<'_>,
    error: PortError,
) -> PortError {
    if !call.is_in_app() {
        return error;
    }
    let pre_commit = match context {
        FolderErrorContext::Preflight { pre_commit, .. } => pre_commit,
        FolderErrorContext::PostWrite(_, checkpoint) => checkpoint,
    };
    if corpus::provider_hidden(&error) {
        let collapsed = call.collapse_hidden(error);
        call.rollback_uncommitted_hidden(pre_commit.clone(), &collapsed);
        return collapsed;
    }
    if !notarium_core::auth::PendingTaint::commits_on_error(&error) {
        if !call.has_real_commit() {
            call.rollback_egress(pre_commit.clone());
        }
        return error;
    }
    let confined = || async {
        let pair = match &context {
            FolderErrorContext::Preflight {
                mutation_class,
                addressed_project,
                planned_project,
                requires_space_wide,
                ..
            } => (
                confine_folder_scope(
                    call,
                    scope.clone(),
                    *mutation_class,
                    *addressed_project,
                    *requires_space_wide,
                    false,
                )
                .await?,
                *planned_project,
            ),
            FolderErrorContext::PostWrite(route, _) => (
                route
                    .confine_post_write(call, scope.clone(), call.tool)
                    .await?,
                route.planned_project.as_ref(),
            ),
        };
        Ok::<_, PortError>(pair)
    };
    let executed_space_wide = scope.auth().can_access_space_wide(&scope.scope().space_id);
    // Keep the witness future out of each folder planning and write branch.
    let witness = super::super::box_future(|| async {
        match &error {
            PortError::Domain(DomainError::AbilityWriteForbidden) => {
                let (scope, project) = confined().await?;
                if executed_space_wide {
                    authorize_space_wide_project_folder_op(call, &scope).await?;
                }
                let result = witness_ability_write_forbidden(call, &scope, folder).await;
                if !matches!(
                    result,
                    PortError::Domain(DomainError::AbilityWriteForbidden)
                ) {
                    return Err(result);
                }
                witness_folder_pair(call, &scope, folder, dest_folder, project).await?;
            }
            PortError::Domain(DomainError::RevisionConflict { .. }) => {
                let (scope, project) = confined().await?;
                if call.tool == ToolName::RenameProject {
                    witness_space_wide_folder_projects(call, &scope, executed_space_wide).await?;
                }
                witness_folder_pair(call, &scope, folder, dest_folder, project).await?;
            }
            PortError::Domain(DomainError::SpaceReadOnly) => {
                let (scope, project) = confined().await?;
                let space = call
                    .registry
                    .catalog
                    .space(call.budget(), scope.scope().space_id.clone())
                    .await?;
                let writable = match scope.auth().authorize_space_write(&space.space) {
                    Ok(()) => match scope.auth().folder_mutation_class(&space.space.id) {
                        Ok(_) => true,
                        Err(DomainError::SpaceReadOnly) => false,
                        Err(err) => return Err(err.into()),
                    },
                    Err(DomainError::SpaceReadOnly) => false,
                    Err(err) => return Err(err.into()),
                };
                if writable {
                    for target in
                        std::iter::once(folder).chain(dest_folder.filter(|dest| *dest != folder))
                    {
                        corpus::witness_readonly_folder_or_trashed_ancestry(
                            call, &scope, target, project,
                        )
                        .await?;
                    }
                    witness_space_wide_folder_projects(call, &scope, executed_space_wide).await?;
                }
            }
            PortError::Domain(DomainError::PathConflict { target }) => {
                let (scope, project) = confined().await?;
                // A conflicting sibling may itself be a nested project.
                witness_space_wide_folder_projects(call, &scope, executed_space_wide).await?;
                let parent = target.parent.as_ref().map(|id| FolderRef {
                    space_id: target.space_id.clone(),
                    folder_id: id.clone(),
                });
                let destination = dest_folder.or(parent.as_ref());
                witness_folder_pair(call, &scope, folder, destination, project).await?;
                if destination.is_none() && call.tool != ToolName::RenameProject {
                    corpus::record_nearest_live_folder_origin(call, &scope, None, "").await?;
                }
            }
            PortError::Domain(DomainError::ValidationFailed { diagnostic })
                if matches!(
                    diagnostic.reason,
                    ValidationReason::InvalidState
                        | ValidationReason::BudgetExceeded
                        | ValidationReason::InvalidRange
                        | ValidationReason::InvalidPathComponent
                ) =>
            {
                let (scope, project) = confined().await?;
                witness_folder_pair(call, &scope, folder, dest_folder, project).await?;
                if diagnostic.reason == ValidationReason::InvalidState {
                    witness_space_wide_folder_projects(call, &scope, executed_space_wide).await?;
                }
            }
            _ => {}
        }
        if notarium_core::auth::PendingTaint::commits_on_error(&error) {
            let (post_scope, _) = confined().await?;
            if !crate::mcp::egress_allowed_under_scope(
                &post_scope,
                &call.egress_delta_since(pre_commit),
            ) {
                return Err(DomainError::ResourceNotFound.into());
            }
        }
        Ok(())
    })
    .await;
    match witness {
        Ok(()) => error,
        Err(err) => {
            if !call.has_real_commit() {
                call.rollback_egress(pre_commit.clone());
            }
            call.collapse_hidden(err)
        }
    }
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

#[allow(clippy::too_many_arguments)]
async fn authorize_source_write(
    call: &ToolCallContext<'_>,
    scope: &SpaceContext,
    source: &FolderSnapshot,
    mutation_class: DocClass,
    addressed_project: Option<&FolderId>,
    planned_project: Option<&FolderId>,
    requires_space_wide: bool,
    pre_commit: &notarium_core::ports::BranchEgressScope,
) -> Result<(), PortError> {
    if let Err(error) = authorize_folder_direct_write(call, scope, source).await {
        return Err(map_folder_error(
            call,
            scope,
            &source.reference,
            None,
            FolderErrorContext::Preflight {
                mutation_class,
                addressed_project,
                planned_project,
                requires_space_wide,
                pre_commit,
            },
            error,
        )
        .await);
    }
    Ok(())
}

async fn plan(
    call: &ToolCallContext<'_>,
    parsed: &ParsedFolderArgs,
    pre_commit: &notarium_core::ports::BranchEgressScope,
    observed_scope: &mut Option<ObservedFolderScope>,
) -> Result<FolderRoute, PortError> {
    match parsed {
        ParsedFolderArgs::Move(args) => {
            let mut address =
                FolderAddress::open(call, args.project.as_deref(), args.session.as_ref()).await?;
            let mutation_class = address
                .scope
                .auth()
                .folder_mutation_class(&address.scope.scope().space_id)?;
            let addressed_project = address
                .project
                .as_ref()
                .map(|p| p.reference.folder_id.clone());
            *observed_scope = Some(ObservedFolderScope {
                history: address.scope.scope().clone(),
                mutation_class,
                addressed_project: addressed_project.clone(),
                requires_space_wide: addressed_project.is_none(),
            });
            let source = address.resolve(call, &args.folder).await?;
            if let Some(obs) = observed_scope.as_mut() {
                obs.requires_space_wide |=
                    address.space_metadata_probed || source.project_meta.is_some();
            }
            admit_folder_snapshot(call, &address.scope, &source).await?;
            if source.project_meta.is_some() {
                authorize_space_wide_project_folder_op(call, &address.scope)
                    .await
                    .inspect_err(|err| call.rollback_uncommitted_hidden(pre_commit.clone(), err))?;
            }
            let planned_project = addressed_project.as_ref().or(source.project.as_ref());
            let source_wide = addressed_project.is_none()
                || address.space_metadata_probed
                || source.project_meta.is_some();
            authorize_source_write(
                call,
                &address.scope,
                &source,
                mutation_class,
                addressed_project.as_ref(),
                planned_project,
                source_wide,
                pre_commit,
            )
            .await?;
            if source.is_root {
                return Err(map_folder_error(
                    call,
                    &address.scope,
                    &source.reference,
                    None,
                    FolderErrorContext::Preflight {
                        mutation_class,
                        addressed_project: addressed_project.as_ref(),
                        planned_project,
                        requires_space_wide: source_wide,
                        pre_commit,
                    },
                    invalid(ValidationReason::InvalidState),
                )
                .await);
            }
            let dest = address.resolve(call, &args.to_folder).await?;
            if let Some(obs) = observed_scope.as_mut() {
                obs.requires_space_wide |= address.space_metadata_probed;
            }
            admit_folder_snapshot(call, &address.scope, &dest).await?;
            let requires_space_wide = source_wide || address.space_metadata_probed;
            if let Err(error) = authorize_folder_direct_write(call, &address.scope, &dest).await {
                return Err(map_folder_error(
                    call,
                    &address.scope,
                    &source.reference,
                    Some(&dest.reference),
                    FolderErrorContext::Preflight {
                        mutation_class,
                        addressed_project: addressed_project.as_ref(),
                        planned_project,
                        requires_space_wide,
                        pre_commit,
                    },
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
                        FolderErrorContext::Preflight {
                            mutation_class,
                            addressed_project: addressed_project.as_ref(),
                            planned_project,
                            requires_space_wide,
                            pre_commit,
                        },
                        error,
                    )
                    .await);
                }
            };
            match outcome {
                FolderPreflightOutcome::Unchanged { contains_project } => FolderRoute::new(
                    source,
                    mutation_class,
                    FolderOperation::Unchanged {
                        move_parent: Some(parent),
                    },
                    None,
                    addressed_project,
                    address.space_metadata_probed,
                    contains_project,
                ),
                FolderPreflightOutcome::WouldApply { contains_project } => FolderRoute::new(
                    source,
                    mutation_class,
                    FolderOperation::Move { parent },
                    Some(&dest),
                    addressed_project,
                    address.space_metadata_probed,
                    contains_project,
                ),
            }
        }
        ParsedFolderArgs::Rename(args) => {
            let mut address =
                FolderAddress::open(call, args.project.as_deref(), args.session.as_ref()).await?;
            let mutation_class = address
                .scope
                .auth()
                .folder_mutation_class(&address.scope.scope().space_id)?;
            let addressed_project = address
                .project
                .as_ref()
                .map(|p| p.reference.folder_id.clone());
            *observed_scope = Some(ObservedFolderScope {
                history: address.scope.scope().clone(),
                mutation_class,
                addressed_project: addressed_project.clone(),
                requires_space_wide: addressed_project.is_none(),
            });
            let source = address.resolve(call, &args.folder).await?;
            if let Some(obs) = observed_scope.as_mut() {
                obs.requires_space_wide |=
                    address.space_metadata_probed || source.project_meta.is_some();
            }
            admit_folder_snapshot(call, &address.scope, &source).await?;
            if source.project_meta.is_some() {
                authorize_space_wide_project_folder_op(call, &address.scope)
                    .await
                    .inspect_err(|err| call.rollback_uncommitted_hidden(pre_commit.clone(), err))?;
            }
            let planned_project = addressed_project.as_ref().or(source.project.as_ref());
            let requires_space_wide = addressed_project.is_none()
                || address.space_metadata_probed
                || source.project_meta.is_some();
            authorize_source_write(
                call,
                &address.scope,
                &source,
                mutation_class,
                addressed_project.as_ref(),
                planned_project,
                requires_space_wide,
                pre_commit,
            )
            .await?;
            if source.is_root {
                return Err(map_folder_error(
                    call,
                    &address.scope,
                    &source.reference,
                    None,
                    FolderErrorContext::Preflight {
                        mutation_class,
                        addressed_project: addressed_project.as_ref(),
                        planned_project,
                        requires_space_wide,
                        pre_commit,
                    },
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
                        FolderErrorContext::Preflight {
                            mutation_class,
                            addressed_project: addressed_project.as_ref(),
                            planned_project,
                            requires_space_wide,
                            pre_commit,
                        },
                        error,
                    )
                    .await);
                }
            };
            let (operation, contains_project) = match outcome {
                FolderPreflightOutcome::Unchanged { contains_project } => (
                    FolderOperation::Unchanged { move_parent: None },
                    contains_project,
                ),
                FolderPreflightOutcome::WouldApply { contains_project } => {
                    (FolderOperation::Rename, contains_project)
                }
            };
            FolderRoute::new(
                source,
                mutation_class,
                operation,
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
            *observed_scope = Some(ObservedFolderScope {
                history: scope.scope().clone(),
                mutation_class,
                addressed_project: Some(project.folder.folder_id.clone()),
                requires_space_wide: true,
            });
            authorize_space_wide_project_folder_op(call, &scope)
                .await
                .inspect_err(|err| call.rollback_uncommitted_hidden(pre_commit.clone(), err))?;
            let source = snapshot_by_id(call, &scope, &project.folder.folder_id).await?;
            let planned_project = Some(&project.folder.folder_id);
            if source.revision != project.revision {
                return Err(map_folder_error(
                    call,
                    &scope,
                    &source.reference,
                    None,
                    FolderErrorContext::Preflight {
                        mutation_class,
                        addressed_project: planned_project,
                        planned_project,
                        requires_space_wide: true,
                        pre_commit,
                    },
                    DomainError::RevisionConflict {
                        current: source.revision,
                        lineage: None,
                    }
                    .into(),
                )
                .await);
            }
            admit_folder_snapshot(call, &scope, &source).await?;
            authorize_source_write(
                call,
                &scope,
                &source,
                mutation_class,
                planned_project,
                planned_project,
                true,
                pre_commit,
            )
            .await?;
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
                    return Err(map_folder_error(
                        call,
                        &scope,
                        &source.reference,
                        None,
                        FolderErrorContext::Preflight {
                            mutation_class,
                            addressed_project: planned_project,
                            planned_project,
                            requires_space_wide: true,
                            pre_commit,
                        },
                        error,
                    )
                    .await);
                }
            };
            let (operation, contains_project) = match outcome {
                FolderPreflightOutcome::Unchanged { contains_project } => (
                    FolderOperation::Unchanged { move_parent: None },
                    contains_project,
                ),
                FolderPreflightOutcome::WouldApply { contains_project } => {
                    (FolderOperation::RenameProject, contains_project)
                }
            };
            let addressed_project = Some(source.reference.folder_id.clone());
            FolderRoute::new(
                source,
                mutation_class,
                operation,
                None,
                addressed_project,
                false,
                contains_project,
            )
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
        return Err(invalid(ValidationReason::SourceMismatch));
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
) -> Result<(Option<FolderId>, SpaceContext), PortError> {
    let cp = call.egress_checkpoint();
    let outcome: Result<(Option<FolderId>, SpaceContext), PortError> = async {
        let scope = call.confine_post_write_scope(scope.clone()).await?;
        let space_id = scope.scope().space_id.clone();
        let reference = FolderRef {
            space_id: space_id.clone(),
            folder_id: folder_id.clone(),
        };
        match corpus::record_folder_origin_info(call, &scope, &reference).await {
            Ok(origin) => {
                let post = call.confine_post_write_scope(scope).await?;
                if !crate::mcp::egress_allowed_under_scope(&post, &call.egress_delta_since(&cp)) {
                    return Err(DomainError::ResourceNotFound.into());
                }
                return Ok((origin.and_then(|origin| origin.project), post));
            }
            Err(error) if corpus::hidden(&error) => {}
            Err(error) => return Err(error),
        }
        let live = admit_trashed_replay_folder(call, &scope, folder_id).await?;
        let mut scope = call.confine_post_write_scope(scope).await?;
        if let Some(project_id) = live.project.clone() {
            let project = FolderRef {
                space_id: space_id.clone(),
                folder_id: project_id,
            };
            match corpus::record_folder_origin_info(call, &scope, &project).await {
                Ok(origin) => {
                    let post = call.confine_post_write_scope(scope).await?;
                    if !crate::mcp::egress_allowed_under_scope(&post, &call.egress_delta_since(&cp))
                    {
                        return Err(DomainError::ResourceNotFound.into());
                    }
                    return Ok((origin.and_then(|origin| origin.project), post));
                }
                Err(error) if corpus::hidden(&error) => {
                    scope = call.confine_post_write_scope(scope).await?;
                }
                Err(error) => return Err(error),
            }
        }
        if scope.auth().can_access_space_wide(&space_id) {
            corpus::admit_space_root_boundary(call, &scope, None).await?;
            call.record_space_metadata_witness(&space_id)?;
            if !crate::mcp::egress_allowed_under_scope(&scope, &call.egress_delta_since(&cp)) {
                return Err(DomainError::ResourceNotFound.into());
            }
            return Ok((live.project, scope));
        }
        Err(DomainError::ResourceNotFound.into())
    }
    .await;
    if outcome.is_err() {
        call.restore_egress(cp);
    }
    outcome
}

async fn witness_destination_project(
    call: &ToolCallContext<'_>,
    scope: &SpaceContext,
    route: &mut FolderRoute,
    parent: &FolderId,
    replayed: bool,
) -> Result<SpaceContext, PortError> {
    let (project, post_scope) = if replayed {
        witness_hidden_folder_receipt(call, scope, parent).await?
    } else {
        match snapshot_by_id(call, scope, parent).await {
            Ok(snapshot) => (snapshot.project, scope.clone()),
            Err(error) if corpus::hidden(&error) => {
                witness_hidden_folder_receipt(call, scope, parent).await?
            }
            Err(error) => return Err(error),
        }
    };
    let post_scope = route
        .confine_post_write(call, post_scope, call.tool)
        .await?;
    route
        .witness_project_drift(call, &post_scope, project.as_ref())
        .await?;
    Ok(post_scope)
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

async fn acquire_folder_writer(
    call: &ToolCallContext<'_>,
    scope: &SpaceContext,
    route: &FolderRoute,
    pre_commit: &notarium_core::ports::BranchEgressScope,
) -> Result<SpaceContext, PortError> {
    let required_project = if route.requires_space_wide_post_write(call.tool) {
        super::super::RequiredProjectScope::SpaceWide
    } else {
        super::super::RequiredProjectScope::from_option(route.addressed_project.as_ref())
    };
    call.settled_corpus_writer(
        scope.clone(),
        pre_commit.clone(),
        Some(route.mutation_class),
        Some(required_project),
    )
    .await
}

pub(super) async fn handle(
    call: &mut ToolCallContext<'_>,
    name: ToolName,
    args: Value,
) -> Result<Value, PortError> {
    let pre_commit = call.egress_checkpoint();
    let parsed = parse_args(name, args)?;
    let mut observed_scope: Option<ObservedFolderScope> = None;
    let observed_slot = &mut observed_scope;
    let (mut route, replayed) = match call
        .journal_plan("folder-route", || {
            super::super::box_future(|| plan(call, &parsed, &pre_commit, observed_slot))
        })
        .await
    {
        Ok(planned) => planned,
        Err(err) => {
            let required = observed_scope.as_ref().map(|obs| {
                let req_proj = if obs.requires_space_wide {
                    super::super::RequiredProjectScope::SpaceWide
                } else {
                    super::super::RequiredProjectScope::from_option(obs.addressed_project.as_ref())
                };
                (&obs.history, Some(obs.mutation_class), Some(req_proj))
            });
            return Err(call
                .settle_pre_commit_error_delta(pre_commit.clone(), required, err)
                .await);
        }
    };
    let scope = match call.confined_space(route.scope.clone()).await {
        Ok(scope) => scope,
        Err(err) => {
            let required_project = if route.requires_space_wide_post_write(name) {
                super::super::RequiredProjectScope::SpaceWide
            } else {
                super::super::RequiredProjectScope::from_option(route.addressed_project.as_ref())
            };
            return Err(call
                .settle_pre_commit_error_delta(
                    pre_commit.clone(),
                    Some((
                        &route.scope,
                        Some(route.mutation_class),
                        Some(required_project),
                    )),
                    err,
                )
                .await);
        }
    };
    let space_id = &scope.scope().space_id;
    let mut static_space_readonly = false;
    let pre_write: Result<Option<FolderId>, PortError> = super::super::box_future(|| async {
        static_space_readonly = true;
        call.authorize_space_write(&scope)?;
        scope.auth().folder_mutation_class(space_id)?;
        static_space_readonly = false;
        if call.is_in_app()
            && !scope
                .auth()
                .spaces()
                .get(space_id)
                .is_some_and(|grant| grant.read_classes.contains(&route.mutation_class))
        {
            return Err(DomainError::ResourceNotFound.into());
        }
        if replayed {
            if let Some(addressed) = &route.addressed_project
                && !scope.auth().can_access_project(space_id, addressed)
            {
                return Err(DomainError::ResourceNotFound.into());
            }
            if route.addressed_project.is_none()
                || route.space_metadata_probed
                || route.contains_project
            {
                authorize_space_wide_project_folder_op(call, &scope).await?;
                call.record_space_metadata_witness(space_id)?;
            }
        }
        let target_is_project = route.is_project;
        let is_project_folder_op = matches!(name, ToolName::RenameFolder | ToolName::MoveFolder);
        if name == ToolName::RenameProject
            || (is_project_folder_op && (target_is_project || route.contains_project))
        {
            authorize_space_wide_project_folder_op(call, &scope).await?;
            if name == ToolName::RenameProject || route.contains_project {
                witness_space_wide_folder_projects(
                    call,
                    &scope,
                    scope.auth().can_access_space_wide(space_id),
                )
                .await?;
            }
        }
        let dest_parent = match &route.operation {
            FolderOperation::Move { parent } => Some(parent.clone()),
            FolderOperation::Unchanged { move_parent } => move_parent.clone(),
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
            route
                .witness_project_drift(call, &scope, live_project.as_ref())
                .await?;
            if (in_app || replayed)
                && let Some(parent) = &dest_parent
            {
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
                route
                    .witness_project_drift(call, &scope, live_dest_project.as_ref())
                    .await?;
            }
        }
        Ok(dest_parent)
    })
    .await;
    let dest_parent = match pre_write {
        Ok(dest_parent) => dest_parent,
        Err(err) => {
            let required_project = if route.requires_space_wide_post_write(name) {
                super::super::RequiredProjectScope::SpaceWide
            } else {
                super::super::RequiredProjectScope::from_option(route.addressed_project.as_ref())
            };
            let required_scope = if static_space_readonly
                && matches!(err, PortError::Domain(DomainError::SpaceReadOnly))
            {
                (&route.scope, None, None)
            } else {
                (
                    &route.scope,
                    Some(route.mutation_class),
                    Some(required_project),
                )
            };
            return Err(call
                .settle_pre_commit_error_delta(pre_commit.clone(), Some(required_scope), err)
                .await);
        }
    };
    let in_app = call.is_in_app();
    let identity = call.command_identity(&route.scope, name.name(), 0);
    let preconditions = Preconditions {
        revision: Some(route.revision.clone()),
        ..Preconditions::default()
    };
    let folder = route.folder.clone();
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
            let fenced = acquire_folder_writer(call, &scope, &route, &pre_commit).await?;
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
                        FolderErrorContext::PostWrite(&route, &pre_commit),
                        error,
                    )
                    .await);
                }
            };
            Some((committed, post_scope))
        }
        (FolderOperation::Rename, ParsedFolderArgs::Rename(args)) => {
            let fenced = acquire_folder_writer(call, &scope, &route, &pre_commit).await?;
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
                    return Err(map_folder_error(
                        call,
                        &post_scope,
                        &folder_ref,
                        None,
                        FolderErrorContext::PostWrite(&route, &pre_commit),
                        error,
                    )
                    .await);
                }
            };
            Some((committed, post_scope))
        }
        (FolderOperation::RenameProject, ParsedFolderArgs::RenameProject(args)) => {
            let fenced = acquire_folder_writer(call, &scope, &route, &pre_commit).await?;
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
                    return Err(map_folder_error(
                        call,
                        &post_scope,
                        &folder_ref,
                        None,
                        FolderErrorContext::PostWrite(&route, &pre_commit),
                        error,
                    )
                    .await);
                }
            };
            Some((committed, post_scope))
        }
        (FolderOperation::Unchanged { .. }, _) => None,
        _ => return Err(invalid(ValidationReason::SourceMismatch)),
    };
    const LABEL: &str = "notarium.mcp.folder-receipt.v1";
    if let Some((committed, post_scope)) = committed {
        call.mark_write_outcome(committed.replayed);
        let map_err = |call: &ToolCallContext<'_>, error| {
            let mapped =
                finish_commit_receipt_error(LABEL, committed.replayed, call.collapse_hidden(error));
            if !call.has_real_commit() {
                call.rollback_egress(pre_commit.clone());
            }
            mapped
        };
        route
            .scope
            .check(committed.receipt.scope())
            .map_err(|error| post_commit_error(LABEL, error.into()))?;
        if committed.value.folder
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
        if committed.value.contains_project {
            route.contains_project = true;
        }
        let mut post_scope = route
            .confine_post_write(call, post_scope, name)
            .await
            .map_err(|err| map_err(call, err))?;
        if in_app
            && route.contains_project
            && matches!(name, ToolName::RenameFolder | ToolName::MoveFolder)
        {
            witness_space_wide_folder_projects(call, &post_scope, true)
                .await
                .map_err(|err| map_err(call, err))?;
        }
        if in_app && let Some(parent) = dest_parent.as_ref() {
            post_scope = witness_destination_project(
                call,
                &post_scope,
                &mut route,
                parent,
                replayed || committed.replayed,
            )
            .await
            .map_err(|err| map_err(call, err))?;
        }
        let current = snapshot_by_id(call, &post_scope, &folder).await;
        return folder_receipt(
            call,
            &post_scope,
            &mut route,
            current,
            &committed.value.revision,
            "applied",
            &pre_commit,
        )
        .await
        .map_err(|err| map_err(call, err));
    }
    let unchanged_required_project = if route.requires_space_wide_post_write(name) {
        super::super::RequiredProjectScope::SpaceWide
    } else {
        super::super::RequiredProjectScope::from_option(route.addressed_project.as_ref())
    };
    let unchanged_required_scope = (
        &route.scope,
        Some(route.mutation_class),
        Some(unchanged_required_project),
    );
    let unchanged_settled = match call
        .lookup_journal::<bool>("folder-unchanged-settled")
        .await
    {
        Ok(value) => value,
        Err(err) => {
            return Err(call
                .settle_pre_commit_error_delta(
                    pre_commit.clone(),
                    Some(unchanged_required_scope),
                    err,
                )
                .await);
        }
    };
    if let Some(settled_contains_project) = unchanged_settled {
        route.contains_project |= settled_contains_project;
        call.mark_replayed();
        return replay_folder_unchanged(
            call,
            &scope,
            &mut route,
            dest_parent.as_ref(),
            in_app,
            &pre_commit,
        )
        .await;
    }
    let fenced = acquire_folder_writer(call, &scope, &route, &pre_commit).await?;
    let post_scope = call.post_write_scope(&fenced)?;
    let dest_ref = dest_parent.as_ref().map(|parent| FolderRef {
        space_id: route.scope.space_id.clone(),
        folder_id: parent.clone(),
    });
    let live_attempt = async {
        let contains_project = call
            .registry
            .catalog
            .authorize_folder_subtree_write(
                fenced.clone(),
                folder.clone(),
                FolderWriteCheck::Live(route.revision.clone()),
            )
            .await?;
        if let Some(parent) = dest_parent.as_ref() {
            authorize_move_parent_direct_write(call, &post_scope, parent, false).await?;
        }
        if let Some(effect) = fenced.canonical_effect() {
            effect.check()?;
        }
        Ok::<_, PortError>(contains_project)
    }
    .await;
    drop(fenced);
    let live_attempt = match live_attempt {
        Ok(contains_project) => {
            if contains_project {
                route.contains_project = true;
            }
            match route
                .confine_post_write(call, post_scope.clone(), name)
                .await
            {
                Ok(confined) => match snapshot_by_id(call, &confined, &folder).await {
                    Ok(current) if current.revision != route.revision => {
                        Err(DomainError::RevisionConflict {
                            current: current.revision,
                            lineage: None,
                        }
                        .into())
                    }
                    other => other,
                },
                Err(err) => Err(call.collapse_hidden(err)),
            }
        }
        Err(error) => Err(error),
    };
    let current = match live_attempt {
        Ok(current) => current,
        Err(error) => {
            if matches!(
                error,
                PortError::Domain(
                    DomainError::ResourceNotFound
                        | DomainError::RevisionConflict { .. }
                        | DomainError::PathConflict { .. }
                        | DomainError::ValidationFailed { .. }
                )
            ) {
                let settled_before = match call
                    .lookup_journal::<bool>("folder-unchanged-settled")
                    .await
                {
                    Ok(value) => value,
                    Err(err) => {
                        return Err(call
                            .settle_pre_commit_error_delta(
                                pre_commit.clone(),
                                Some(unchanged_required_scope),
                                err,
                            )
                            .await);
                    }
                };
                if let Some(settled_contains_project) = settled_before {
                    route.contains_project |= settled_contains_project;
                    call.mark_replayed();
                    return replay_folder_unchanged(
                        call,
                        &post_scope,
                        &mut route,
                        dest_parent.as_ref(),
                        in_app,
                        &pre_commit,
                    )
                    .await;
                }
            }
            return Err(map_folder_error(
                call,
                &post_scope,
                &folder_ref,
                dest_ref.as_ref(),
                FolderErrorContext::PostWrite(&route, &pre_commit),
                error,
            )
            .await);
        }
    };
    let (settled_contains_project, settled_replayed) = match call
        .journal_plan("folder-unchanged-settled", || async {
            Ok(route.contains_project)
        })
        .await
    {
        Ok(ok) => ok,
        Err(err) => {
            return Err(call
                .settle_pre_commit_error_delta(
                    pre_commit.clone(),
                    Some(unchanged_required_scope),
                    err,
                )
                .await);
        }
    };
    route.contains_project |= settled_contains_project;
    call.mark_write_outcome(settled_replayed);
    let map_err = |call: &ToolCallContext<'_>, error| {
        let mapped =
            finish_commit_receipt_error(LABEL, settled_replayed, call.collapse_hidden(error));
        if !call.has_real_commit() {
            call.rollback_egress(pre_commit.clone());
        }
        mapped
    };
    let mut post_scope = route
        .confine_post_write(call, post_scope, name)
        .await
        .map_err(|err| map_err(call, err))?;
    if in_app
        && route.contains_project
        && matches!(name, ToolName::RenameFolder | ToolName::MoveFolder)
    {
        witness_space_wide_folder_projects(call, &post_scope, true)
            .await
            .map_err(|err| map_err(call, err))?;
    }
    if in_app && let Some(parent) = dest_parent.as_ref() {
        post_scope = witness_destination_project(
            call,
            &post_scope,
            &mut route,
            parent,
            replayed || settled_replayed,
        )
        .await
        .map_err(|err| map_err(call, err))?;
    }
    let revision = route.revision.clone();
    folder_receipt(
        call,
        &post_scope,
        &mut route,
        Ok(current),
        &revision,
        "unchanged",
        &pre_commit,
    )
    .await
    .map_err(|err| map_err(call, err))
}

async fn folder_receipt(
    call: &mut ToolCallContext<'_>,
    scope: &SpaceContext,
    route: &mut FolderRoute,
    current: Result<FolderSnapshot, PortError>,
    revision: &RevisionId,
    outcome: &str,
    pre_commit: &notarium_core::ports::BranchEgressScope,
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
            if call.is_in_app() {
                let post_scope = route
                    .confine_post_write(call, scope.clone(), call.tool)
                    .await?;
                route
                    .witness_project_drift(call, &post_scope, proof.project.as_ref())
                    .await?;
                if !crate::mcp::egress_allowed_under_scope(
                    &post_scope,
                    &call.egress_delta_since(pre_commit),
                ) {
                    return Err(DomainError::ResourceNotFound.into());
                }
            }
            if &proof.revision == revision
                && proof_ancestors_unchanged(&proof, &route.folder, &route.ancestor_revisions)
            {
                include_folder_metadata(&mut result, call.tool, &proof.card)?;
            }
        }
        Err(error) if call.is_in_app() && corpus::hidden(&error) => {
            let (live_project, fresh_scope) =
                witness_hidden_folder_receipt(call, scope, &route.folder).await?;
            let post_scope = route
                .confine_post_write(call, fresh_scope, call.tool)
                .await?;
            route
                .witness_project_drift(call, &post_scope, live_project.as_ref())
                .await?;
            if !crate::mcp::egress_allowed_under_scope(
                &post_scope,
                &call.egress_delta_since(pre_commit),
            ) {
                return Err(DomainError::ResourceNotFound.into());
            }
            return Ok(json!({"outcome": outcome}));
        }
        Err(PortError::Domain(DomainError::ResourceNotFound)) if !call.is_in_app() => {}
        Err(error) => return Err(error),
    }
    Ok(result)
}

async fn replay_folder_unchanged(
    call: &mut ToolCallContext<'_>,
    scope: &SpaceContext,
    route: &mut FolderRoute,
    move_parent: Option<&FolderId>,
    in_app: bool,
    pre_commit: &notarium_core::ports::BranchEgressScope,
) -> Result<Value, PortError> {
    const LABEL: &str = "notarium.mcp.folder-unchanged-replay.v1";
    let fenced = acquire_folder_writer(call, scope, route, pre_commit).await?;
    let post_scope = call.post_write_scope(&fenced)?;
    let folder = route.folder.clone();
    let folder_ref = FolderRef {
        space_id: post_scope.scope().space_id.clone(),
        folder_id: folder.clone(),
    };
    let parent_ref = move_parent.map(|parent| FolderRef {
        space_id: post_scope.scope().space_id.clone(),
        folder_id: parent.clone(),
    });
    let map_error = |error| {
        map_folder_error(
            call,
            &post_scope,
            &folder_ref,
            parent_ref.as_ref(),
            FolderErrorContext::PostWrite(route, pre_commit),
            error,
        )
    };
    // A settled no-op survives trash, but it never bypasses the current
    // project's subtree checks or destination write authority.
    let contains_project = match call
        .registry
        .catalog
        .authorize_folder_subtree_write(fenced.clone(), folder.clone(), FolderWriteCheck::Replay)
        .await
    {
        Ok(contains_project) => contains_project,
        Err(error) => {
            drop(fenced);
            return Err(map_error(error).await);
        }
    };
    if let Some(parent) = move_parent
        && let Err(error) =
            authorize_move_parent_direct_write(call, &post_scope, parent, true).await
    {
        drop(fenced);
        return Err(map_error(error).await);
    }
    if let Some(effect) = fenced.canonical_effect()
        && let Err(error) = effect.check()
    {
        drop(fenced);
        return Err(map_error(error).await);
    }
    drop(fenced);
    if contains_project {
        route.contains_project = true;
    }
    let map_err = |call: &ToolCallContext<'_>, error| {
        let mapped = finish_commit_receipt_error(LABEL, true, call.collapse_hidden(error));
        if !call.has_real_commit() {
            call.rollback_egress(pre_commit.clone());
        }
        mapped
    };
    let mut post_scope = route
        .confine_post_write(call, post_scope, call.tool)
        .await
        .map_err(|err| map_err(call, err))?;
    if in_app
        && route.contains_project
        && matches!(call.tool, ToolName::RenameFolder | ToolName::MoveFolder)
    {
        witness_space_wide_folder_projects(call, &post_scope, true)
            .await
            .map_err(|err| map_err(call, err))?;
    }
    if in_app && let Some(parent) = move_parent {
        post_scope = witness_destination_project(call, &post_scope, route, parent, true)
            .await
            .map_err(|err| map_err(call, err))?;
    }
    let current = snapshot_by_id(call, &post_scope, &folder).await;
    let revision = route.revision.clone();
    folder_receipt(
        call,
        &post_scope,
        route,
        current,
        &revision,
        "unchanged",
        pre_commit,
    )
    .await
    .map_err(|err| map_err(call, err))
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
