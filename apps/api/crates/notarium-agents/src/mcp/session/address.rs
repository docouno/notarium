use super::super::{ToolCallContext, invalid};
use notarium_core::{
    DomainError,
    auth::SpaceLifecycle,
    classes::DocClass,
    error::{PortError, ValidationReason},
    ids::SpaceId,
    model::{FolderRef, HistoryScope},
    ports::{
        AccessibleSpace, CatalogSpace, ControlPageRequest, ProjectInfo, ProjectVisibility,
        SpaceContext,
    },
};
use notarium_syntax::{ability::project_slug_key, unicode::lookup_key};
use std::collections::BTreeMap;

const MAX_SPACES: usize = 4096;
const CONTROL_PAGE: u16 = 128;
const MAX_PROJECTS: usize = 4096;

pub(in super::super) async fn readable_spaces(
    call: &ToolCallContext<'_>,
) -> Result<BTreeMap<SpaceId, AccessibleSpace>, PortError> {
    let mut spaces = BTreeMap::new();
    let mut next = None;
    let account = call.account();
    for _ in 0..=MAX_SPACES {
        let page = call
            .registry
            .control
            .list_spaces(
                call.account(),
                ControlPageRequest::new(CONTROL_PAGE, next.clone())?,
            )
            .await?;
        if page.items.len() > usize::from(CONTROL_PAGE) {
            return Err(invalid(ValidationReason::InvalidState));
        }
        for item in page.items {
            let id = &item.space.id;
            if item.history.space_id != *id || item.space.lifecycle != SpaceLifecycle::Active {
                return Err(invalid(ValidationReason::InvalidState));
            }
            if !account.auth().spaces().contains_key(id) {
                continue;
            }
            let space_id = id.clone();
            if spaces.insert(space_id, item).is_some() {
                return Err(invalid(ValidationReason::InvalidState));
            }
        }
        if spaces.len() > MAX_SPACES {
            return Err(invalid(ValidationReason::BudgetExceeded));
        }
        let Some(cursor) = page.continuation else {
            return Ok(spaces);
        };
        if next.as_ref() == Some(&cursor) {
            return Err(invalid(ValidationReason::InvalidState));
        }
        next = Some(cursor);
    }
    Err(invalid(ValidationReason::BudgetExceeded))
}

pub(super) async fn visible_projects(
    call: &ToolCallContext<'_>,
) -> Result<Vec<ProjectInfo>, PortError> {
    let mut projects = Vec::new();
    let mut next = None;
    for _ in 0..=MAX_SPACES + MAX_PROJECTS {
        let page = call
            .registry
            .control
            .list_projects(
                call.account(),
                ProjectVisibility::ActiveOnly,
                ControlPageRequest::new(CONTROL_PAGE, next.clone())?,
            )
            .await?;
        if page.items.len() > usize::from(CONTROL_PAGE) {
            return Err(invalid(ValidationReason::InvalidState));
        }
        projects.extend(page.items);
        if projects.len() > MAX_PROJECTS {
            return Err(invalid(ValidationReason::BudgetExceeded));
        }
        let Some(cursor) = page.continuation else {
            return Ok(projects);
        };
        if next.as_ref() == Some(&cursor) {
            return Err(invalid(ValidationReason::InvalidState));
        }
        next = Some(cursor);
    }
    Err(invalid(ValidationReason::BudgetExceeded))
}

pub(in super::super) async fn space(
    call: &ToolCallContext<'_>,
    id: &SpaceId,
) -> Result<SpaceContext, PortError> {
    call.confined_space(readable_space(call, id).await?.history)
        .await
}

pub(in super::super) async fn readable_space(
    call: &ToolCallContext<'_>,
    id: &SpaceId,
) -> Result<CatalogSpace, PortError> {
    let account = call.account();
    if !account.auth().spaces().contains_key(id) {
        return Err(DomainError::ResourceNotFound.into());
    }
    let space = call
        .registry
        .catalog
        .space(call.budget(), id.clone())
        .await?;
    if space.space.id != *id || space.history.space_id != *id {
        return Err(invalid(ValidationReason::InvalidState));
    }
    if space.space.lifecycle != SpaceLifecycle::Active {
        return Err(DomainError::ResourceNotFound.into());
    }
    Ok(space)
}

pub(in super::super) async fn admit_in_app_address(
    call: &ToolCallContext<'_>,
    scope: &SpaceContext,
    project: Option<&FolderRef>,
) -> Result<(), PortError> {
    if !matches!(
        call.target,
        super::super::EgressTarget::InAppProvider { .. }
    ) {
        return Ok(());
    }
    let selection = match call.provider_selection(scope).await {
        Ok(Some(selection)) => selection,
        Ok(None) => return Ok(()),
        Err(error) if super::super::corpus::hidden(&error) => {
            return Err(DomainError::ResourceNotFound.into());
        }
        Err(error) => return Err(error),
    };
    if let Some(required) = &selection.project_only
        && project != Some(required)
    {
        return Err(DomainError::ResourceNotFound.into());
    }
    Ok(())
}

pub(in super::super) async fn resolve_space(
    call: &ToolCallContext<'_>,
    value: &str,
) -> Result<SpaceContext, PortError> {
    resolve_space_for_project(call, value, None).await
}

pub(in super::super) async fn resolve_space_raw(
    call: &ToolCallContext<'_>,
    value: &str,
) -> Result<SpaceContext, PortError> {
    if let Ok(id) = SpaceId::parse(value)
        && call.account().auth().spaces().contains_key(&id)
    {
        space(call, &id).await
    } else {
        space_by_slug(call, value).await
    }
}

pub(in super::super) async fn resolve_space_for_project(
    call: &ToolCallContext<'_>,
    value: &str,
    project: Option<&FolderRef>,
) -> Result<SpaceContext, PortError> {
    let scope = resolve_space_raw(call, value).await?;
    let matching_project = project.filter(|proj| proj.space_id == scope.scope().space_id);
    admit_in_app_address(call, &scope, matching_project).await?;
    Ok(scope)
}

fn resolve_space_slug(
    slug: &str,
    spaces: impl IntoIterator<Item = (String, HistoryScope)>,
) -> Result<HistoryScope, PortError> {
    let key = lookup_key(slug);
    let mut candidates = spaces
        .into_iter()
        .filter(|(candidate, _)| lookup_key(candidate) == key);
    let (_, found) = candidates.next().ok_or(DomainError::ResourceNotFound)?;
    if candidates.next().is_some() {
        return Err(invalid(ValidationReason::InvalidState));
    }
    Ok(found)
}

pub(in super::super) async fn space_history_by_slug(
    call: &ToolCallContext<'_>,
    slug: &str,
) -> Result<HistoryScope, PortError> {
    let spaces = readable_spaces(call)
        .await?
        .into_values()
        .map(|entry| (entry.slug, entry.history));
    resolve_space_slug(slug, spaces)
}

pub(in super::super) async fn space_by_slug(
    call: &ToolCallContext<'_>,
    slug: &str,
) -> Result<SpaceContext, PortError> {
    let history = space_history_by_slug(call, slug).await?;
    call.confined_space(history).await
}

pub(in super::super) enum DirectWriteKind {
    Memory { conditional: bool },
    FolderMutation,
    Class(DocClass),
}

pub(in super::super) async fn resolve_project_for_direct_write(
    call: &ToolCallContext<'_>,
    handle: &str,
    kind: DirectWriteKind,
) -> Result<(SpaceContext, ProjectInfo), PortError> {
    let (space, slug) = project_handle(handle)?;
    let authorize = |scope: &SpaceContext| -> Result<(), PortError> {
        let space_id = &scope.scope().space_id;
        match kind {
            DirectWriteKind::Memory { conditional } => {
                scope
                    .auth()
                    .authorize_memory_write_static(space_id, conditional)?;
            }
            DirectWriteKind::FolderMutation => {
                scope.auth().folder_mutation_class(space_id)?;
            }
            DirectWriteKind::Class(class) => {
                scope
                    .auth()
                    .authorize_direct_class_write_static(space_id, class, false)?;
            }
        }
        Ok(())
    };
    let scope = if let Some(pin) = call.auth.pinned_write_space() {
        let entry = readable_space(call, pin).await?;
        let scope = call.confined_space(entry.history.clone()).await?;
        if scope.auth().is_instance_space(&scope.scope().space_id) {
            return Err(DomainError::ResourceNotFound.into());
        }
        authorize(&scope)?;
        resolve_space_slug(space, [(entry.slug, entry.history)])?;
        scope
    } else {
        let scope = space_by_slug(call, space).await?;
        if scope.auth().is_instance_space(&scope.scope().space_id) {
            return Err(DomainError::ResourceNotFound.into());
        }
        authorize(&scope)?;
        scope
    };
    let project = resolve_project_in(call, &scope, slug).await?;
    let mut scope = call.confine_scope(scope).await?;
    // The writer must keep the history that resolved this address.
    scope.budget = call.budget();
    Ok((scope, project))
}

pub(in super::super) async fn resolve_project(
    call: &ToolCallContext<'_>,
    handle: &str,
) -> Result<ProjectInfo, PortError> {
    let (space, slug) = project_handle(handle)?;
    resolve_project_in(call, &space_by_slug(call, space).await?, slug).await
}

async fn settle_project_lookup_error(
    call: &ToolCallContext<'_>,
    scope: &SpaceContext,
    foreign_in_app: bool,
    was_wide: bool,
    initial_pin: Option<&notarium_core::ids::FolderId>,
    err: PortError,
) -> Result<PortError, PortError> {
    let err = if !was_wide
        && matches!(
            &err,
            PortError::Domain(DomainError::ValidationFailed { diagnostic })
                if diagnostic.reason == ValidationReason::CursorStale
        ) {
        DomainError::ResourceNotFound.into()
    } else {
        err
    };
    if notarium_core::auth::PendingTaint::commits_on_error(&err) {
        let space_id = &scope.scope().space_id;
        if foreign_in_app {
            if matches!(
                call.auth.kind(),
                notarium_core::auth::PrincipalKind::Keeper(_)
            ) || call.auth.pinned_write_space() == Some(space_id)
            {
                return Ok(DomainError::ResourceNotFound.into());
            }
            call.invalidate_provider_selection(space_id);
            let live_space = match readable_space(call, space_id).await {
                Ok(live_space) => live_space,
                Err(recheck_err) if super::super::corpus::hidden(&recheck_err) => {
                    return Ok(DomainError::ResourceNotFound.into());
                }
                Err(recheck_err) => return Err(recheck_err),
            };
            if live_space.history != *scope.scope() {
                return Ok(DomainError::ResourceNotFound.into());
            }
            let live = match call.confined_space(live_space.history).await {
                Ok(live) => live,
                Err(recheck_err)
                    if super::super::corpus::hidden(&recheck_err)
                        || super::super::is_history_incarnation_mismatch(&recheck_err) =>
                {
                    return Ok(DomainError::ResourceNotFound.into());
                }
                Err(recheck_err) => return Err(recheck_err),
            };
            if !super::super::foreign_space_error_allowed(
                &live,
                space_id,
                super::super::ForeignSpaceWitnessKind::Projects,
            ) {
                return Ok(DomainError::ResourceNotFound.into());
            }
            call.witness_foreign_space_error(
                space_id,
                super::super::ForeignSpaceWitnessKind::Projects,
            )?;
        } else if call.is_in_app() && !scope.auth().is_instance_space(space_id) {
            call.invalidate_provider_selection(space_id);
            let live_space = match readable_space(call, space_id).await {
                Ok(live_space) => live_space,
                Err(recheck_err) if super::super::corpus::hidden(&recheck_err) => {
                    return Ok(DomainError::ResourceNotFound.into());
                }
                Err(recheck_err) => return Err(recheck_err),
            };
            if live_space.history != *scope.scope() {
                return Ok(DomainError::ResourceNotFound.into());
            }
            let live = match call.confine_scope(call.refresh_space(scope)?).await {
                Ok(live) => live,
                Err(recheck_err)
                    if super::super::corpus::hidden(&recheck_err)
                        || super::super::is_history_incarnation_mismatch(&recheck_err) =>
                {
                    return Ok(DomainError::ResourceNotFound.into());
                }
                Err(recheck_err) => return Err(recheck_err),
            };
            let live_wide = live.auth().can_access_space_wide(space_id);
            if was_wide {
                if !live_wide {
                    return Ok(DomainError::ResourceNotFound.into());
                }
                call.record_space_projects_witness(space_id)?;
            } else if initial_pin.is_none_or(|pin| !live.auth().can_access_project(space_id, pin)) {
                return Ok(DomainError::ResourceNotFound.into());
            }
        }
    }
    Ok(err)
}

/// Resolve the project segment of a parsed handle in its admitted Space.
pub(in super::super) async fn resolve_project_in(
    call: &ToolCallContext<'_>,
    scope: &SpaceContext,
    slug: Option<&str>,
) -> Result<ProjectInfo, PortError> {
    if scope.auth().is_instance_space(&scope.scope().space_id) {
        return Err(DomainError::ResourceNotFound.into());
    }
    let foreign_in_app = matches!(
        call.target,
        super::super::EgressTarget::InAppProvider { .. }
    ) && scope
        .auth()
        .pinned_write_space()
        .is_some_and(|pin| pin != &scope.scope().space_id);
    if foreign_in_app {
        admit_in_app_address(call, scope, None).await?;
    }
    let catalog = &call.registry.catalog;
    let ctx = call.confine_scope(call.refresh_space(scope)?).await?;
    let was_wide = ctx.auth().can_access_space_wide(&scope.scope().space_id);
    let initial_pin = ctx
        .auth()
        .spaces()
        .get(&scope.scope().space_id)
        .and_then(|grant| grant.project_root.clone());
    let lookup = match slug {
        Some(slug) => catalog.project_by_slug(ctx, slug.to_owned()),
        None => catalog.root_project(ctx),
    };
    let project = match lookup.await {
        Ok(project) => project,
        Err(err) => {
            return Err(settle_project_lookup_error(
                call,
                scope,
                foreign_in_app,
                was_wide,
                initial_pin.as_ref(),
                err,
            )
            .await?);
        }
    };
    if project.folder.space_id != scope.scope().space_id || (slug.is_none() && !project.is_root) {
        return Err(invalid(ValidationReason::InvalidState));
    }
    admit_in_app_address(call, scope, Some(&project.folder)).await?;
    Ok(project)
}

pub(in super::super) async fn project_for_folder(
    call: &ToolCallContext<'_>,
    project: &FolderRef,
) -> Result<ProjectInfo, PortError> {
    if call.auth.is_instance_space(&project.space_id) {
        return Err(DomainError::ResourceNotFound.into());
    }
    let live_space = readable_space(call, &project.space_id).await?;
    let scope = call.confined_space(live_space.history).await?;
    let foreign_in_app = matches!(
        call.target,
        super::super::EgressTarget::InAppProvider { .. }
    ) && scope
        .auth()
        .pinned_write_space()
        .is_some_and(|pin| pin != &scope.scope().space_id);
    if foreign_in_app {
        admit_in_app_address(call, &scope, None).await?;
    }
    admit_in_app_address(call, &scope, Some(project)).await?;
    let was_wide = scope.auth().can_access_space_wide(&scope.scope().space_id);
    let initial_pin = scope
        .auth()
        .spaces()
        .get(&scope.scope().space_id)
        .and_then(|grant| grant.project_root.clone());
    let item = match call
        .registry
        .catalog
        .project(scope.clone(), project.clone())
        .await
    {
        Ok(item) => item,
        Err(err) => {
            return Err(settle_project_lookup_error(
                call,
                &scope,
                foreign_in_app,
                was_wide,
                initial_pin.as_ref(),
                err,
            )
            .await?);
        }
    };
    if item.folder != *project {
        return Err(invalid(ValidationReason::InvalidState));
    }
    Ok(item)
}

/// A bare Space slug selects its explicitly marked root. An absent project
/// argument is handled separately by the session or chat selector.
pub(in super::super) fn project_handle(value: &str) -> Result<(&str, Option<&str>), PortError> {
    let (space, project) = match value.split_once('/') {
        Some((space, project)) => (space, Some(project)),
        None => (value, None),
    };
    if space.is_empty()
        || space.len() > 255
        || project.is_some_and(|slug| slug.is_empty() || slug.contains('/') || slug.len() > 255)
        || value.chars().any(char::is_control)
    {
        return Err(invalid(ValidationReason::InvalidQuery));
    }
    if let Some(slug) = project {
        project_slug_key(slug)?;
    }
    Ok((space, project))
}

#[test]
fn project_addresses_distinguish_root_and_logical_slug() {
    assert_eq!(project_handle("demo").unwrap(), ("demo", None));
    assert_eq!(project_handle("demo/con").unwrap(), ("demo", Some("con")));
    for bad in [
        "",
        "/",
        "/team",
        "demo/",
        "demo/n/a",
        "demo/..",
        "demo/.abilities",
        "demo/.project-abilities",
        "demo/.notarium",
        "demo/\n",
    ] {
        assert!(project_handle(bad).is_err(), "{bad:?}");
    }
    let long = "x".repeat(256);
    assert!(project_handle(&long).is_err());
    assert!(project_handle(&format!("demo/{long}")).is_err());
}
