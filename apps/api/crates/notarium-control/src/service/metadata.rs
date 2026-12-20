//! Current, bounded canonical metadata. References never grant content access.
use super::ControlService;
use crate::{error::invalid, store::lease::OperationBudget};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use notarium_core::{
    DomainError,
    auth::{EngineAuthContext, SpaceKind, SpaceLifecycle},
    classes::DocClass,
    error::{CommitEffect, PortError, ValidationReason},
    ids::*,
    model::{FolderRef, Lifecycle, NoteRef},
    ports::{control::*, *},
};
use serde::{Deserialize, Serialize};

pub(super) fn hidden(error: &PortError) -> bool {
    matches!(
        error,
        PortError::Domain(DomainError::ResourceNotFound | DomainError::AccessDenied)
    )
}
pub(super) fn digest(
    auth: &EngineAuthContext,
    extra: impl Serialize,
) -> Result<ContentDigest, PortError> {
    let grants: Vec<_> = auth
        .spaces()
        .iter()
        .map(|(space, grant)| {
            (
                space,
                grant.role,
                &grant.read_classes,
                &grant.write_classes,
                &grant.project_root,
            )
        })
        .collect();
    let provider = auth.in_app_provider().map(|scope| {
        (
            &scope.provider,
            &scope.model,
            &scope.primary_space,
            &scope.primary_project,
            &scope.primary_classes,
        )
    });
    let bytes = serde_json::to_vec(&(1, auth.principal(), auth.grant(), grants, provider, extra))
        .map_err(|_| invalid(ValidationReason::InvalidState))?;
    Ok(ContentDigest::from_bytes(*blake3::hash(&bytes).as_bytes()))
}
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ProjectCursor {
    version: u8,
    scope: ContentDigest,
    space: SpaceId,
    inner: Option<String>,
}
impl ControlService {
    pub(super) async fn catalog_folder(
        &self,
        ctx: &AccountContext,
        folder: &FolderRef,
    ) -> Result<CatalogFolder, PortError> {
        if !ctx.auth().spaces().contains_key(&folder.space_id) {
            return Err(DomainError::ResourceNotFound.into());
        }
        let value = self.catalog.folder(ctx.clone(), folder.clone()).await?;
        if value.reference != *folder
            || value.space.id != folder.space_id
            || value.ancestor_folders.len() > 4096
        {
            return Err(invalid(ValidationReason::InvalidState));
        }
        if value.lifecycle != Lifecycle::Active {
            return Err(DomainError::ResourceNotFound.into());
        }
        ctx.auth()
            .can_view_folder(&value.space, value.project.as_ref())?;
        Ok(value)
    }
    pub async fn resolve_memory_target(
        &self,
        ctx: AccountContext,
        target: MemoryTarget,
        category: String,
    ) -> Result<ResolvedMemoryTarget, PortError> {
        let budget = OperationBudget::new(ctx.budget.clone());
        let (current, space) = self
            .memory_authority(&ctx, &budget, &target, &category)
            .await?;
        budget
            .run(
                async {
                    let value = self
                        .catalog
                        .resolve_or_ensure_memory_target(
                            current.clone(),
                            target.clone(),
                            category.clone(),
                        )
                        .await?;
                    if value.target != target
                        || value.category != category
                        || value.note.space_id != space.space.id
                    {
                        return Err(invalid(ValidationReason::InvalidState));
                    }
                    let note = self.catalog_note(&current, &value.note).await?;
                    let valid_slot = match &target {
                        MemoryTarget::User { .. } => note.facts.project.is_none(),
                        MemoryTarget::Project { folder } => {
                            note.facts.project.as_ref() == Some(&folder.folder_id)
                                && note.facts.ancestor_folders.first() == Some(&folder.folder_id)
                        }
                    };
                    if note.facts.class != DocClass::AgentMemory || !valid_slot {
                        return Err(invalid(ValidationReason::InvalidState));
                    }
                    current
                        .auth()
                        .authorize_direct_write(&note.facts, &note.facts)?;
                    Ok(value)
                },
                // The canonical owner may create the missing slot before response loss.
                CommitEffect::Unknown,
            )
            .await
    }

    pub async fn inspect_memory_target(
        &self,
        ctx: AccountContext,
        target: MemoryTarget,
        category: String,
    ) -> Result<MemoryTargetSnapshot, PortError> {
        let budget = OperationBudget::new(ctx.budget.clone());
        let (current, space) = self
            .memory_authority(&ctx, &budget, &target, &category)
            .await?;
        let value = budget
            .run(
                self.catalog
                    .inspect_memory_target(current, target.clone(), category.clone()),
                CommitEffect::NotCommitted,
            )
            .await?;
        space.history.check(&value.scope)?;
        if value.resolved.target != target
            || value.resolved.category != category
            || value.resolved.note.space_id != space.space.id
            || matches!(&target, MemoryTarget::Project { folder } if folder.folder_id != value.parent)
        {
            return Err(invalid(ValidationReason::InvalidState));
        }
        Ok(value)
    }

    async fn memory_authority(
        &self,
        ctx: &AccountContext,
        budget: &OperationBudget,
        target: &MemoryTarget,
        category: &str,
    ) -> Result<(AccountContext, CatalogSpace), PortError> {
        notarium_core::model::validate_memory_category(category)?;
        let (mut rtx, auth) = self
            .open_revalidated_read(budget, &ctx.budget.request, ctx.auth())
            .await?;
        let personal = budget
            .run(
                async {
                    let MemoryTarget::User { owner } = target else {
                        return Ok(None);
                    };
                    if owner != auth.principal() {
                        return Err(DomainError::ResourceNotFound.into());
                    }
                    let user = super::authority::user_read(rtx.inner_mut(), owner.as_str()).await?;
                    Ok(Some(SpaceId::parse(
                        user.personal_space_id
                            .as_deref()
                            .ok_or(DomainError::ResourceNotFound)?,
                    )?))
                },
                CommitEffect::NotCommitted,
            )
            .await;
        budget
            .run(rtx.rollback(), CommitEffect::NotCommitted)
            .await?;
        let personal = personal?;
        let current = AccountContext::new(auth, budget.context(ctx.budget.request.clone()));
        let space = match target {
            MemoryTarget::User { .. } => personal.ok_or(DomainError::ResourceNotFound)?,
            MemoryTarget::Project { folder } => folder.space_id.clone(),
        };
        current.auth().authorize_space_write_static(&space)?;
        let grant = current
            .auth()
            .spaces()
            .get(&space)
            .ok_or(DomainError::ResourceNotFound)?;
        if (matches!(target, MemoryTarget::User { .. }) && grant.project_root.is_some())
            || !grant
                .write_classes
                .contains(&notarium_core::classes::DocClass::AgentMemory)
        {
            return Err(DomainError::SpaceReadOnly.into());
        }
        let catalog = budget
            .run(
                self.catalog.space(current.budget.clone(), space.clone()),
                CommitEffect::NotCommitted,
            )
            .await?;
        if catalog.space.id != space || catalog.history.space_id != space {
            return Err(invalid(ValidationReason::InvalidState));
        }
        current.auth().authorize_space_write(&catalog.space)?;
        if catalog.space.kind == SpaceKind::Instance {
            return Err(DomainError::SpaceReadOnly.into());
        }
        if let MemoryTarget::Project { folder } = target {
            budget
                .run(
                    self.catalog_project_at_history(&current, &catalog.history, folder),
                    CommitEffect::NotCommitted,
                )
                .await?;
        }
        Ok((current, catalog))
    }

    pub(super) async fn current_account(
        &self,
        ctx: &AccountContext,
        budget: &OperationBudget,
    ) -> Result<AccountContext, PortError> {
        let (rtx, auth) = self
            .open_revalidated_read(budget, &ctx.budget.request, ctx.auth())
            .await?;
        budget
            .run(rtx.rollback(), CommitEffect::NotCommitted)
            .await?;
        Ok(AccountContext::new(
            auth,
            budget.context(ctx.budget.request.clone()),
        ))
    }
    pub(super) async fn catalog_space(
        &self,
        ctx: &AccountContext,
        space: &SpaceId,
    ) -> Result<CatalogSpace, PortError> {
        let grant = ctx
            .auth()
            .spaces()
            .get(space)
            .ok_or(DomainError::ResourceNotFound)?;
        let value = self
            .catalog
            .space(ctx.budget.clone(), space.clone())
            .await?;
        if value.space.id != *space || value.history.space_id != *space {
            return Err(invalid(ValidationReason::InvalidState));
        }
        if value.space.lifecycle != SpaceLifecycle::Active
            || (value.space.kind == SpaceKind::Instance
                && !grant.read_classes.contains(&DocClass::Skill))
        {
            return Err(DomainError::ResourceNotFound.into());
        }
        Ok(value)
    }
    pub(super) async fn catalog_project(
        &self,
        ctx: &AccountContext,
        project: &FolderRef,
    ) -> Result<ProjectInfo, PortError> {
        self.check_project_grant(ctx, project)?;
        let space = self.catalog_space(ctx, &project.space_id).await?;
        self.catalog_project_at_history(ctx, &space.history, project)
            .await
    }
    pub(super) async fn catalog_project_at_history(
        &self,
        ctx: &AccountContext,
        history: &notarium_core::model::HistoryScope,
        project: &FolderRef,
    ) -> Result<ProjectInfo, PortError> {
        self.check_project_grant(ctx, project)?;
        let scoped = SpaceContext::new(ctx.auth().clone(), history.clone(), ctx.budget.clone())?;
        let value = self.catalog.project(scoped, project.clone()).await?;
        if value.folder != *project || value.name.len() > MAX_PROJECT_DISPLAY_NAME_BYTES {
            return Err(invalid(ValidationReason::InvalidState));
        }
        Ok(value)
    }
    fn check_project_grant(
        &self,
        ctx: &AccountContext,
        project: &FolderRef,
    ) -> Result<(), PortError> {
        if !ctx
            .auth()
            .can_access_project(&project.space_id, &project.folder_id)
        {
            return Err(DomainError::ResourceNotFound.into());
        }
        Ok(())
    }
    pub(super) async fn catalog_note(
        &self,
        ctx: &AccountContext,
        note: &NoteRef,
    ) -> Result<CatalogNote, PortError> {
        if !ctx.auth().spaces().contains_key(&note.space_id) {
            return Err(DomainError::ResourceNotFound.into());
        }
        let value = self.catalog.note(ctx.clone(), note.clone()).await?;
        if value.reference != *note || value.facts.space.id != note.space_id {
            return Err(invalid(ValidationReason::InvalidState));
        }
        if value.lifecycle != Lifecycle::Active {
            return Err(DomainError::ResourceNotFound.into());
        }
        ctx.auth().can_view_resource(&value.facts)?;
        Ok(value)
    }
    pub(super) async fn catalog_visible_notes_batch(
        &self,
        ctx: &AccountContext,
        mut notes: Vec<NoteRef>,
    ) -> Result<std::collections::BTreeSet<NoteRef>, PortError> {
        let budget = OperationBudget::new(ctx.budget.clone());
        notes.retain(|note| ctx.auth().spaces().contains_key(&note.space_id));
        notes.sort_unstable();
        notes.dedup();
        let mut visible = std::collections::BTreeSet::new();
        // One context set can straddle two catalog requests. Only Spaces
        // crossing a sorted batch boundary need a cross-request check.
        let cut = async |id: &SpaceId| {
            let current = AccountContext::new(
                ctx.auth().clone(),
                budget.context(ctx.budget.request.clone()),
            );
            match self.catalog_space(&current, id).await {
                Ok(v) => Ok(Some((v.history, v.space, v.last_seq))),
                Err(err) if hidden(&err) => Ok(None),
                Err(err) => Err(err),
            }
        };
        let mut spanning = std::collections::BTreeMap::new();
        for boundary in
            (MAX_CATALOG_VISIBILITY_BATCH..notes.len()).step_by(MAX_CATALOG_VISIBILITY_BATCH)
        {
            let id = &notes[boundary].space_id;
            if id == &notes[boundary - 1].space_id
                && let std::collections::btree_map::Entry::Vacant(slot) = spanning.entry(id)
            {
                slot.insert(cut(id).await?);
            }
        }
        for batch in notes.chunks(MAX_CATALOG_VISIBILITY_BATCH) {
            budget.check(CommitEffect::NotCommitted)?;
            let mut current = ctx.clone();
            current.budget.remaining = budget.remaining_now();
            let found = self
                .catalog
                .visible_notes_batch(current, batch.to_vec())
                .await?;
            if found.iter().any(|note| batch.binary_search(note).is_err()) {
                return Err(invalid(ValidationReason::InvalidState));
            }
            visible.extend(found);
        }
        for (id, at) in spanning {
            if cut(id).await? != at {
                return Err(invalid(ValidationReason::CursorStale));
            }
        }
        Ok(visible)
    }
    pub(super) async fn catalog_visible_folders_batch(
        &self,
        ctx: &AccountContext,
        folders: Vec<FolderRef>,
    ) -> Result<std::collections::BTreeSet<FolderRef>, PortError> {
        let requested: std::collections::BTreeSet<FolderRef> = folders
            .into_iter()
            .filter(|folder| ctx.auth().spaces().contains_key(&folder.space_id))
            .collect();
        if requested.is_empty() {
            return Ok(std::collections::BTreeSet::new());
        }
        let visible = self
            .catalog
            .visible_folders_batch(ctx.clone(), requested.iter().cloned().collect())
            .await?;
        if !visible.is_subset(&requested) {
            return Err(invalid(ValidationReason::InvalidState));
        }
        Ok(visible)
    }
    pub async fn list_projects(
        &self,
        ctx: AccountContext,
        visibility: ProjectVisibility,
        page: ControlPageRequest,
    ) -> Result<ControlPage<ProjectInfo>, PortError> {
        let budget = OperationBudget::new(ctx.budget.clone());
        let current = self.current_account(&ctx, &budget).await?;
        let scope = digest(current.auth(), ("projects", visibility))?;
        let cursor: Option<ProjectCursor> = page
            .continuation()
            .map(|value| {
                serde_json::from_str(value).map_err(|_| invalid(ValidationReason::InvalidQuery))
            })
            .transpose()?;
        if cursor.as_ref().is_some_and(|cursor| {
            cursor.version != 1
                || cursor.scope != scope
                || current.auth().is_instance_space(&cursor.space)
                || !current.auth().spaces().contains_key(&cursor.space)
        }) {
            return Err(invalid(ValidationReason::CursorStale));
        }
        // Coalesce empty Spaces within one bounded call so callers scanning many
        // accessible Spaces do not repeat account revalidation on every empty Space.
        const MAX_SPACES_PER_CALL: usize = 256;
        let spaces: Vec<SpaceId> = current
            .auth()
            .spaces()
            .keys()
            .filter(|space| !current.auth().is_instance_space(space))
            .cloned()
            .collect();
        let start_idx = match cursor.as_ref() {
            Some(cursor) => spaces
                .iter()
                .position(|space| space >= &cursor.space)
                .unwrap_or(spaces.len()),
            None => 0,
        };
        if start_idx >= spaces.len() {
            return Ok(ControlPage {
                items: vec![],
                continuation: None,
            });
        }
        let mut inner = cursor
            .as_ref()
            .and_then(|cursor| cursor.inner.as_ref())
            .map(|value| {
                let bytes = URL_SAFE_NO_PAD
                    .decode(value)
                    .map_err(|_| invalid(ValidationReason::InvalidQuery))?;
                if bytes.len() > 2048 {
                    return Err(invalid(ValidationReason::InvalidLimit));
                }
                String::from_utf8(bytes).map_err(|_| invalid(ValidationReason::InvalidQuery))
            })
            .transpose()?;
        let mut items = Vec::new();
        let mut next: Option<ProjectCursor> = None;
        let mut checked_spaces = 0usize;
        let target_limit = usize::from(page.limit());
        for idx in start_idx..spaces.len() {
            let remaining = target_limit.saturating_sub(items.len());
            if remaining == 0 {
                next = Some(ProjectCursor {
                    version: 1,
                    scope,
                    space: spaces[idx].clone(),
                    inner: None,
                });
                break;
            }
            let req_limit = u16::try_from(remaining).unwrap_or(page.limit());
            let space = &spaces[idx];
            let current_inner = inner.take();
            let catalog = match budget
                .run(
                    self.catalog_space(&current, space),
                    CommitEffect::NotCommitted,
                )
                .await
            {
                Ok(catalog) => catalog,
                Err(error) if hidden(&error) => {
                    if current_inner.is_some() {
                        return Err(invalid(ValidationReason::CursorStale));
                    }
                    checked_spaces += 1;
                    if checked_spaces >= MAX_SPACES_PER_CALL {
                        next = spaces.get(idx + 1).map(|next_space| ProjectCursor {
                            version: 1,
                            scope,
                            space: next_space.clone(),
                            inner: None,
                        });
                        break;
                    }
                    continue;
                }
                Err(error) => return Err(error),
            };
            let result = match budget
                .run(
                    self.catalog.projects(
                        SpaceContext::new(
                            current.auth().clone(),
                            catalog.history,
                            budget.context(ctx.budget.request.clone()),
                        )?,
                        visibility,
                        ControlPageRequest::new(req_limit, current_inner.clone())?,
                    ),
                    CommitEffect::NotCommitted,
                )
                .await
            {
                Ok(result) => result,
                Err(error) if hidden(&error) => {
                    if current_inner.is_some() {
                        return Err(invalid(ValidationReason::CursorStale));
                    }
                    checked_spaces += 1;
                    if checked_spaces >= MAX_SPACES_PER_CALL {
                        next = spaces.get(idx + 1).map(|next_space| ProjectCursor {
                            version: 1,
                            scope,
                            space: next_space.clone(),
                            inner: None,
                        });
                        break;
                    }
                    continue;
                }
                Err(error) => return Err(error),
            };
            if result.items.len() > usize::from(req_limit)
                || result.continuation.as_ref().is_some_and(|next_tok| {
                    next_tok.is_empty()
                        || next_tok.len() > 2048
                        || Some(next_tok) == current_inner.as_ref()
                })
            {
                return Err(invalid(ValidationReason::InvalidState));
            }
            for project in result.items {
                if project.folder.space_id != *space
                    || project.name.len() > MAX_PROJECT_DISPLAY_NAME_BYTES
                    || !visibility.includes(project.archived)
                {
                    return Err(invalid(ValidationReason::InvalidState));
                }
                match current
                    .auth()
                    .can_view_folder(&catalog.space, Some(&project.folder.folder_id))
                {
                    Ok(()) => items.push(project),
                    Err(DomainError::ResourceNotFound | DomainError::AccessDenied) => (),
                    Err(error) => return Err(error.into()),
                }
            }
            checked_spaces += 1;
            if let Some(next_inner) = result.continuation {
                next = Some(ProjectCursor {
                    version: 1,
                    scope,
                    space: space.clone(),
                    inner: Some(URL_SAFE_NO_PAD.encode(next_inner)),
                });
                break;
            }
            if items.len() >= target_limit || checked_spaces >= MAX_SPACES_PER_CALL {
                next = spaces.get(idx + 1).map(|next_space| ProjectCursor {
                    version: 1,
                    scope,
                    space: next_space.clone(),
                    inner: None,
                });
                break;
            }
        }
        let continuation = next
            .map(|next| {
                serde_json::to_string(&next).map_err(|_| invalid(ValidationReason::InvalidState))
            })
            .transpose()?;
        ControlPageRequest::new(page.limit(), continuation.clone())?;
        Ok(ControlPage {
            items,
            continuation,
        })
    }
}
