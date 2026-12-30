use std::collections::BTreeSet;

use notarium_core::{
    DomainError,
    auth::{Cap, EngineAuthContext, Space, SpaceKind, SpaceLifecycle},
    classes::DocClass,
    error::{PortError, ValidationReason},
    ids::{FolderId, NoteId, RevisionId, SpaceId, SpaceSeq},
    model::{FolderRef, Lifecycle, PathTarget},
    ports::{
        Committed, FolderChangeEffects, FolderRevision, FolderWriteOutcome, MarkProject,
        MoveFolder, Mutation, PortFuture, RenameFolder, RenameProject, SetProjectArchived,
        SpaceContext,
    },
    receipt::MutationReceiptToken,
    value::Timestamp,
};
use notarium_syntax::{
    ability::{
        FolderName, is_reserved_folder, project_abilities_folder_slug, project_slug_key,
        validate_project_display_name, validate_root_project_display_name,
    },
    unicode::lookup_key,
};
use sqlx::Row;

#[cfg(any(test, feature = "test-support"))]
use crate::codec::normalize_title_key;
#[cfg(any(test, feature = "test-support"))]
use notarium_core::model::NoteRef;

use crate::{
    CanonicalStore, SpaceRecord,
    changes::{EffectBodyV1, StoredAwaitReasonV1, build_effect_payload_draft},
    codec::{
        FolderRevisionMetadata, RevisionMetadataEnvelope, RevisionMetadataPayload, encode_msgpack,
        encode_timestamp_parts, internal_not_committed, new_prefixed_hex_id, new_revision_id,
        normalize_slug_key, now_utc_timestamp,
    },
    domain::common::{
        FolderAncestryCache, FolderAncestryFacts, MAX_FOLDER_DEPTH, StoredCommittedFolderRevV1,
        StoredFolderWriteOutcomeV1, build_resource_facts_tx, count_active_skill_notes_capped_tx,
        derive_command_identity_spec, extract_agent_run_from_auth, insert_folder_alias_tx,
        is_abilities_container_tx, load_note_head_row_opt_tx, upsert_agent_run_head_tx,
        validate_mutation_identity,
    },
    runtime::{
        FolderHeadRow, active_folder_sibling_info, active_project_slug_exists, insert_revision_row,
        is_note_purge_fenced_tx, load_folder_head_row, load_space_record,
    },
    sql_exec::{BackendConn, on_backend},
    writer::{
        BatchEventDraft, ItemCommitArtifacts, PreparedWriteIntent,
        replay::{ReplayPolicy, ReplayResource},
    },
};

pub(super) enum FolderChange {
    Move(MoveFolder),
    Rename(RenameFolder),
    RenameProject(RenameProject),
    Mark(MarkProject),
    Archive(SetProjectArchived),
}

pub(crate) struct VaultFolderRenameGuard {
    pub(crate) binding: crate::vault::VaultBinding,
    pub(crate) note: NoteId,
    pub(crate) expected_note_revision: RevisionId,
    pub(crate) expected_ancestors: Vec<FolderId>,
    pub(crate) expected_folder_path: String,
    pub(crate) watch_fence: std::sync::Arc<dyn Fn() -> bool + Send + Sync>,
}

pub(super) fn write_outcome<T>(
    store: &CanonicalStore,
    ctx: SpaceContext,
    request: Mutation<T>,
    change: fn(T) -> FolderChange,
) -> PortFuture<'_, FolderWriteOutcome> {
    Box::pin(submit_outcome(
        store,
        ctx,
        Mutation {
            identity: request.identity,
            preconditions: request.preconditions,
            input: change(request.input),
        },
        None,
    ))
}

pub(super) fn write_committed<T>(
    store: &CanonicalStore,
    ctx: SpaceContext,
    request: Mutation<T>,
    change: fn(T) -> FolderChange,
) -> PortFuture<'_, Committed<FolderRevision>> {
    Box::pin(submit_committed(
        store,
        ctx,
        Mutation {
            identity: request.identity,
            preconditions: request.preconditions,
            input: change(request.input),
        },
    ))
}

pub(crate) async fn rename_for_vault_note(
    store: &CanonicalStore,
    ctx: SpaceContext,
    request: Mutation<RenameFolder>,
    mut guard: VaultFolderRenameGuard,
) -> Result<FolderWriteOutcome, PortError> {
    ctx.scope().check(&guard.binding.scope)?;
    if guard.expected_ancestors.last() != Some(&request.input.folder) || !(guard.watch_fence)() {
        return Err(crate::vault::observation_changed());
    }
    guard.expected_folder_path = notarium_syntax::unicode::lookup_key(&guard.expected_folder_path);
    submit_outcome(
        store,
        ctx,
        Mutation {
            identity: request.identity,
            preconditions: request.preconditions,
            input: FolderChange::Rename(request.input),
        },
        Some(guard),
    )
    .await
}

async fn submit_outcome(
    store: &CanonicalStore,
    ctx: SpaceContext,
    request: Mutation<FolderChange>,
    vault_guard: Option<VaultFolderRenameGuard>,
) -> Result<FolderWriteOutcome, PortError> {
    let replay_contains_project = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let (deadline, intent) = prepare_folder_intent(
        store,
        &ctx,
        request,
        vault_guard,
        std::sync::Arc::clone(&replay_contains_project),
        true,
    )
    .await?;
    let (mut stored, replayed) = deadline
        .submit_with_replay::<StoredFolderWriteOutcomeV1>(store, &ctx.budget, intent)
        .await?;
    if replayed && replay_contains_project.load(std::sync::atomic::Ordering::Acquire) {
        stored.value_mut().contains_project = true;
    }
    Ok(stored.into_outcome(replayed))
}

async fn submit_committed(
    store: &CanonicalStore,
    ctx: SpaceContext,
    request: Mutation<FolderChange>,
) -> Result<Committed<FolderRevision>, PortError> {
    let replay_contains_project = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let (deadline, intent) = prepare_folder_intent(
        store,
        &ctx,
        request,
        None,
        std::sync::Arc::clone(&replay_contains_project),
        false,
    )
    .await?;
    let (mut stored, replayed) = deadline
        .submit_with_replay::<StoredCommittedFolderRevV1>(store, &ctx.budget, intent)
        .await?;
    if replayed && replay_contains_project.load(std::sync::atomic::Ordering::Acquire) {
        stored.value.contains_project = true;
    }
    Ok(stored.into_committed(replayed))
}

async fn prepare_folder_intent(
    store: &CanonicalStore,
    ctx: &SpaceContext,
    request: Mutation<FolderChange>,
    vault_guard: Option<VaultFolderRenameGuard>,
    replay_contains_project: std::sync::Arc<std::sync::atomic::AtomicBool>,
    encode_outcome: bool,
) -> Result<(crate::domain::common::CommandDeadline, PreparedWriteIntent), PortError> {
    validate_mutation_identity(ctx, &request.identity)?;
    crate::domain::common::require_revision_only(&request.preconditions)?;
    let expected = request.preconditions.revision.clone();
    if expected.is_none()
        && matches!(
            request.input,
            FolderChange::Mark(_) | FolderChange::Archive(_)
        )
    {
        return Err(DomainError::validation(ValidationReason::InvalidState).into());
    }
    let (kind, op, folder, fingerprint, policy) = match &request.input {
        FolderChange::Move(m) => (
            "move_folder",
            "move",
            &m.folder,
            encode_msgpack(&(&m.folder, &m.new_parent))?,
            ReplayPolicy::Documents(vec![
                ReplayResource::WriteFolderSubtree(
                    m.folder.clone(),
                    std::sync::Arc::clone(&replay_contains_project),
                ),
                ReplayResource::WriteFolder(m.new_parent.clone()),
            ]),
        ),
        FolderChange::Rename(r) => (
            "rename_folder",
            "rename",
            &r.folder,
            encode_msgpack(&(&r.folder, &r.name))?,
            ReplayPolicy::Documents(vec![ReplayResource::WriteFolderSubtree(
                r.folder.clone(),
                std::sync::Arc::clone(&replay_contains_project),
            )]),
        ),
        FolderChange::RenameProject(r) => (
            "rename_project",
            "rename",
            &r.folder,
            encode_msgpack(&(&r.folder, &r.project_slug, &r.display_name))?,
            ReplayPolicy::Documents(vec![
                ReplayResource::SpaceWideWrite,
                ReplayResource::WriteFolderSubtree(
                    r.folder.clone(),
                    std::sync::Arc::clone(&replay_contains_project),
                ),
            ]),
        ),
        FolderChange::Mark(m) => (
            "mark_project",
            "edit",
            &m.folder,
            encode_msgpack(&(&m.folder, &m.project_slug, &m.display_name))?,
            ReplayPolicy::ManageProject(m.folder.clone()),
        ),
        FolderChange::Archive(a) => (
            "set_project_archived",
            "edit",
            &a.folder,
            encode_msgpack(&(&a.folder, a.archived))?,
            ReplayPolicy::ManageProject(a.folder.clone()),
        ),
    };
    let deadline = crate::domain::common::CommandDeadline::start(&ctx.budget, kind);
    let auth = ctx.auth().clone();
    let space = deadline
        .prepare(&ctx.budget, || {
            store.read_space_fast_or_pool(&ctx.scope().space_id, Some(&ctx.budget))
        })
        .await?;
    space.scope.check(ctx.scope())?;
    let mut identity = derive_command_identity_spec(ctx, &request.identity, kind, &fingerprint)
        .with_preconditions(&request.preconditions)
        .with_policy(&auth, policy);
    if let Some(guard) = &vault_guard {
        let witness = CanonicalStore::encode_command_outcome(&(
            guard.binding.generation,
            guard.binding.root_identity,
            &guard.note,
            &guard.expected_note_revision,
            &guard.expected_ancestors,
            &guard.expected_folder_path,
        ))?;
        let mut hash = blake3::Hasher::new();
        hash.update(b"vault-folder-rename-v1");
        hash.update(identity.command_hash.as_bytes());
        hash.update(&witness);
        identity.command_hash =
            notarium_core::ids::ContentDigest::from_bytes(*hash.finalize().as_bytes());
        identity.require_vault_binding(&guard.binding)?;
    }
    let folder = folder.clone();
    let check_ctx = ctx.clone();
    let intent = PreparedWriteIntent {
        scope: space.scope,
        active_epoch: space.active_epoch,
        idempotency: Some(identity),
        source_note_ids: Vec::new(),
        staged_bytes: 0,
        required_semantic_cut: None,
        execute: Box::new(move |tx, item| {
            Box::pin(async move {
                let live = load_space_record(tx, &item.scope.space_id).await?;
                if let Some(guard) = &vault_guard {
                    if !(guard.watch_fence)() {
                        return Err(crate::vault::observation_changed());
                    }
                    crate::vault::require_active_binding_tx(
                        tx,
                        &live.scope,
                        check_ctx.auth(),
                        guard.binding.generation,
                        guard.binding.root_identity,
                    )
                    .await?;
                    crate::vault::require_vault_note_ancestors_tx(
                        tx,
                        &live,
                        &check_ctx,
                        &guard.note,
                        &guard.expected_note_revision,
                        &guard.expected_ancestors,
                        &guard.expected_folder_path,
                    )
                    .await?;
                }
                let applied =
                    apply_change(tx, &live, &auth, &folder, expected, request.input).await?;
                if let Some(guard) = &vault_guard {
                    if !(guard.watch_fence)() {
                        return Err(crate::vault::observation_changed());
                    }
                    let fence = std::sync::Arc::clone(&guard.watch_fence);
                    item.require_before_commit(move || {
                        fence()
                            .then_some(())
                            .ok_or_else(crate::vault::observation_changed)
                    });
                }
                if encode_outcome && applied.unchanged {
                    let stored = StoredFolderWriteOutcomeV1::Unchanged(FolderRevision {
                        folder: FolderRef {
                            space_id: live.scope.space_id.clone(),
                            folder_id: applied.after.folder_id.clone(),
                        },
                        revision: applied.after.head_rev_id.clone(),
                        contains_project: applied.contains_project,
                    });
                    let response_bytes = CanonicalStore::encode_command_outcome(&stored)?;
                    return Ok(ItemCommitArtifacts::no_op_receipt(
                        response_bytes.clone(),
                        response_bytes,
                    ));
                }
                let seq = item.alloc_next_seq()?;
                commit_change(
                    tx,
                    &live,
                    &auth,
                    applied.before,
                    applied.after,
                    applied.contains_project,
                    applied.effects,
                    seq,
                    kind,
                    op,
                    encode_outcome,
                )
                .await
            })
        }),
    };
    Ok((deadline, intent))
}

pub(crate) fn authorize_project_space_write(
    auth: &EngineAuthContext,
    space: &Space,
) -> Result<(), PortError> {
    auth.authorize_space_write(space)?;
    if !auth.can_access_space_wide(&space.id) {
        return Err(DomainError::ResourceNotFound.into());
    }
    if space.kind == SpaceKind::Instance {
        return Err(DomainError::validation(ValidationReason::InvalidState).into());
    }
    Ok(())
}

pub(crate) fn authorize_project_management(
    auth: &EngineAuthContext,
    space: &Space,
) -> Result<(), PortError> {
    auth.authorize_space_owner(space)?;
    auth.authorize_space_write(space)?;
    Ok(())
}

/// The previous address is enough to check collisions and write aliases.
/// Keep a single copy of the full head, including any large description.
struct PreviousAddress {
    parent_folder_id: Option<FolderId>,
    slug: String,
    slug_fold: String,
    project_slug_fold: Option<String>,
}

struct AppliedFolderChange {
    before: PreviousAddress,
    after: FolderHeadRow,
    unchanged: bool,
    contains_project: bool,
    effects: FolderChangeEffects,
}

#[derive(Clone, Copy)]
enum ChangeTag {
    Move,
    Rename,
    RenameProject,
    Mark,
    Archive,
}

/// Authorize both sides, deterministic single-level invariants, and then the
/// subtree under writer serialization.
async fn apply_change(
    tx: &mut BackendConn<'_>,
    live: &SpaceRecord,
    auth: &EngineAuthContext,
    folder: &FolderId,
    expected: Option<RevisionId>,
    change: FolderChange,
) -> Result<AppliedFolderChange, PortError> {
    let space = &live.space;
    // P1: Static caller authority before loading target rows.
    let class = match change {
        FolderChange::Mark(_) | FolderChange::Archive(_) => {
            authorize_project_management(auth, space)?;
            auth.folder_mutation_class(&space.id)?
        }
        FolderChange::RenameProject(_) => {
            auth.authorize_space_write(space)?;
            let class = auth.folder_mutation_class(&space.id)?;
            authorize_project_space_write(auth, space)?;
            class
        }
        _ => {
            auth.authorize_space_write(space)?;
            auth.folder_mutation_class(&space.id)?
        }
    };
    // P2: Direct target & destination visibility and write authority.
    let before = load_folder_head_row(tx, &space.id, folder).await?;
    let mut cache = FolderAncestryCache::default();
    cache.insert_preloaded_row(space.id.clone(), &before);
    let source = cache.load_ancestry_tx(tx, &space.id, folder, true).await?;
    auth.can_view_folder(space, source.project.as_ref())?;
    if before.is_project && matches!(change, FolderChange::Move(_) | FolderChange::Rename(_)) {
        authorize_project_space_write(auth, space)?;
    }
    let facts = source.for_folder(space, class);
    let destination = if let FolderChange::Move(m) = &change {
        let parent = m.new_parent.as_ref().unwrap_or(&live.root_folder_id);
        let dest = cache.load_ancestry_tx(tx, &space.id, parent, true).await?;
        auth.can_view_folder(space, dest.project.as_ref())?;
        let mut next = facts.clone();
        if !before.is_project {
            next.project = dest.project.clone();
        }
        next.folder_write_locked = before.write_locked || dest.write_locked;
        next.ancestor_folders.clear();
        next.ancestor_folders.push(folder.clone());
        next.ancestor_folders.extend_from_slice(&dest.ancestors);
        auth.authorize_direct_write(&facts, &next)?;
        Some(dest)
    } else {
        let mut next = facts.clone();
        if matches!(change, FolderChange::Mark(_)) {
            next.project = Some(folder.clone());
        }
        auth.authorize_direct_write(&facts, &next)?;
        None
    };
    // P3 (pre-revision): Pure argument syntax and direct root/cycle checks.
    if let FolderChange::Rename(r) = &change {
        normalize_slug_key(&r.name)?;
        validate_project_display_name(&r.name)?;
    }
    if let Some(dest) = &destination
        && (before.is_root || dest.ancestors.contains(&before.folder_id))
    {
        return Err(DomainError::validation(ValidationReason::InvalidState).into());
    }
    if let Some(revision) = expected
        && revision != before.head_rev_id
    {
        return Err(DomainError::RevisionConflict {
            current: before.head_rev_id,
            lineage: None,
        }
        .into());
    }
    // P3 (post-revision): Subtree-independent structural & argument validation.
    let was_project = before.is_project;
    let change_tag = match &change {
        FolderChange::Move(_) => ChangeTag::Move,
        FolderChange::Rename(_) => ChangeTag::Rename,
        FolderChange::RenameProject(_) => ChangeTag::RenameProject,
        FolderChange::Mark(_) => ChangeTag::Mark,
        FolderChange::Archive(_) => ChangeTag::Archive,
    };
    let is_mark = matches!(change_tag, ChangeTag::Mark);
    let is_rename = matches!(change_tag, ChangeTag::Rename);
    let mut after = before;
    let prev = PreviousAddress {
        parent_folder_id: after.parent_folder_id.clone(),
        slug: after.slug.clone(),
        slug_fold: after.slug_fold.clone(),
        project_slug_fold: after.project_slug_fold.clone(),
    };
    let prev_display_name = after.display_name.clone();
    let prev_project_slug = after.project_slug.clone();
    let prev_root_name = after
        .root_project_display_name
        .as_deref()
        .unwrap_or(&live.slug)
        .to_owned();
    match change {
        FolderChange::Move(m) => {
            let dest = destination.as_ref().expect("authorized destination");
            check_move_before_subtree(live, &after, &source, dest)?;
            after.parent_folder_id =
                Some(m.new_parent.unwrap_or_else(|| live.root_folder_id.clone()));
        }
        FolderChange::Rename(r) => {
            if after.is_root {
                return Err(DomainError::validation(ValidationReason::InvalidState).into());
            }
            let key = normalize_slug_key(&r.name)?;
            validate_project_display_name(&r.name)?;
            if after.is_project {
                // Non-root projects only allow physical spelling updates via
                // RenameFolder (for example case/NFC changes in a local vault);
                // changing the folded folder key still goes through rename_project.
                if key != after.slug_fold {
                    return Err(DomainError::validation(ValidationReason::InvalidState).into());
                }
                if after.project_slug_fold.as_deref() == Some(after.slug_fold.as_str())
                    && after.project_slug.as_deref() == Some(prev.slug.as_str())
                {
                    after.project_slug = Some(r.name.clone());
                }
                if after.display_name == prev.slug {
                    after.display_name = r.name.clone();
                }
                after.slug = r.name;
            } else {
                if key != after.slug_fold
                    && after.parent_folder_id.as_ref() == Some(&live.root_folder_id)
                    && (is_reserved_folder(&after.slug_fold) || is_reserved_folder(&key))
                {
                    return Err(DomainError::validation(ValidationReason::InvalidState).into());
                }
                after.slug_fold = key;
                after.slug = r.name.clone();
                after.display_name = r.name;
            }
        }
        FolderChange::RenameProject(r) => rename_project(&mut after, r)?,
        FolderChange::Mark(m) => {
            if after.is_project
                || (!after.is_root && m.display_name.is_some())
                || contains_reserved_folder(&source.folder_path)
            {
                return Err(DomainError::validation(ValidationReason::InvalidState).into());
            }
            if let Some(name) = &m.display_name {
                validate_root_project_display_name(name)?;
            }
            if !after.is_root {
                validate_project_display_name(&after.display_name)?;
            }
            after.project_slug_fold = Some(project_slug_key(&m.project_slug)?);
            after.is_project = true;
            after.project_slug = Some(m.project_slug);
            after.root_project_display_name = m.display_name;
        }
        FolderChange::Archive(a) => {
            if !after.is_project || after.project_archived == a.archived {
                return Err(DomainError::validation(ValidationReason::InvalidState).into());
            }
            after.project_archived = a.archived;
        }
    }

    // P3.5: Single-level deterministic conflict checks before subtree probing.
    let conflict = |parent: Option<FolderId>, component: String| DomainError::PathConflict {
        target: PathTarget {
            space_id: space.id.clone(),
            parent: parent.filter(|id| id != &live.root_folder_id),
            component,
        },
    };
    if after.project_slug_fold != prev.project_slug_fold
        && let (Some(key), Some(name)) = (&after.project_slug_fold, &after.project_slug)
        && active_project_slug_exists(tx, &space.id, key).await?
    {
        return Err(conflict(None, name.clone()).into());
    }
    let parent_or_slug_changed =
        after.slug_fold != prev.slug_fold || after.parent_folder_id != prev.parent_folder_id;
    let mut hidden_sibling_collision = false;
    if parent_or_slug_changed && let Some(parent) = &after.parent_folder_id {
        if let Some((sibling, is_project)) =
            active_folder_sibling_info(tx, &space.id, parent, &after.slug_fold).await?
        {
            if !is_project || auth.can_view_folder(space, Some(&sibling)).is_ok() {
                return Err(conflict(Some(parent.clone()), after.slug.clone()).into());
            }
            // A hidden project must not change the error for an inadmissible source.
            hidden_sibling_collision = true;
        }
        match crate::domain::common::check_folder_portable_note_collision_tx(
            tx,
            space,
            &live.root_folder_id,
            Some(auth),
            parent,
            &after.slug,
            &after.slug_fold,
            true,
        )
        .await
        {
            Ok(()) => {}
            Err(PortError::Domain(DomainError::ResourceNotFound)) => {
                // A hidden note must not change the error for an inadmissible source.
                hidden_sibling_collision = true;
            }
            Err(err) => return Err(err),
        }
    }

    // P4: Subtree authority (nested projects, locks, classes, ability cap).
    let subtree = authorize_folder_subtree_tx(tx, live, folder, auth, true).await?;

    // P5: Subtree-dependent structural & cap checks.
    if let Some(dest) = &destination {
        check_move_subtree(dest, subtree)?;
    }
    if is_rename
        && !was_project
        && after.slug_fold != prev.slug_fold
        && subtree.contains_project
        && is_reserved_folder(&after.slug_fold)
    {
        return Err(DomainError::validation(ValidationReason::InvalidState).into());
    }
    if is_mark {
        check_mark_ability_directory(tx, live, &after).await?;
    }
    if parent_or_slug_changed
        && let Some(parent) = &after.parent_folder_id
        && is_abilities_container_tx(tx, live, parent, &after.slug_fold).await?
    {
        let cap = notarium_core::ports::MAX_ABILITIES_PER_FOLDER;
        if count_active_skill_notes_capped_tx(tx, &space.id, folder, None, cap + 1).await? > cap {
            return Err(DomainError::validation(ValidationReason::BudgetExceeded).into());
        }
    }
    if hidden_sibling_collision {
        return Err(DomainError::ResourceNotFound.into());
    }
    let after_root_name = after
        .root_project_display_name
        .as_deref()
        .unwrap_or(&live.slug);
    let unchanged = matches!(
        change_tag,
        ChangeTag::Move | ChangeTag::Rename | ChangeTag::RenameProject
    ) && after.parent_folder_id == prev.parent_folder_id
        && after.slug == prev.slug
        && after.display_name == prev_display_name
        && after.project_slug == prev_project_slug
        && (!after.is_root || after_root_name == prev_root_name);
    let effects = if unchanged {
        FolderChangeEffects::none()
    } else {
        match change_tag {
            ChangeTag::Move => {
                let dest = destination.as_ref().expect("authorized destination");
                FolderChangeEffects {
                    physical_path_changed: true,
                    project_boundary_changed: !was_project && source.project != dest.project,
                    project_metadata_changed: false,
                }
            }
            ChangeTag::Rename => FolderChangeEffects {
                physical_path_changed: after.slug != prev.slug,
                project_boundary_changed: false,
                project_metadata_changed: after.is_project
                    && (after.display_name != prev_display_name
                        || after.project_slug != prev_project_slug),
            },
            ChangeTag::RenameProject => FolderChangeEffects {
                physical_path_changed: !after.is_root && after.slug != prev.slug,
                project_boundary_changed: false,
                project_metadata_changed: true,
            },
            ChangeTag::Mark => FolderChangeEffects {
                physical_path_changed: false,
                project_boundary_changed: true,
                project_metadata_changed: false,
            },
            ChangeTag::Archive => FolderChangeEffects {
                physical_path_changed: false,
                project_boundary_changed: false,
                project_metadata_changed: true,
            },
        }
    };
    let contains_project = after.is_project || subtree.contains_project;
    Ok(AppliedFolderChange {
        before: prev,
        after,
        unchanged,
        contains_project,
        effects,
    })
}

/// A logical address follows the physical leaf only while their normalized
/// keys match. A display-only edit omits `project_slug` and never needs a
/// portable filename.
fn rename_project(row: &mut FolderHeadRow, request: RenameProject) -> Result<(), PortError> {
    if !row.is_project || (request.project_slug.is_none() && request.display_name.is_none()) {
        return Err(DomainError::validation(ValidationReason::InvalidState).into());
    }
    if let Some(slug) = request.project_slug {
        let key = project_slug_key(&slug)?;
        if !row.is_root
            && row.project_slug_fold.as_ref() == Some(&row.slug_fold)
            && row.project_slug.as_deref() != Some(slug.as_str())
        {
            row.slug_fold = normalize_slug_key(&slug)?;
            row.slug = slug.clone();
        }
        row.project_slug = Some(slug);
        row.project_slug_fold = Some(key);
    }
    if row.is_root {
        if let Some(name) = request.display_name {
            validate_root_project_display_name(&name)?;
            row.root_project_display_name = Some(name);
        }
    } else {
        if let Some(name) = request.display_name {
            row.display_name = name;
        }
        validate_project_display_name(&row.display_name)?;
    }
    Ok(())
}

pub(crate) fn contains_reserved_folder(path: &str) -> bool {
    path.split('/')
        .any(|name| is_reserved_folder(&lookup_key(name)))
}

fn root_directory(path: &str) -> FolderName {
    FolderName::classify(&lookup_key(path.split('/').next().unwrap_or_default()))
}

fn check_move_before_subtree(
    live: &SpaceRecord,
    row: &FolderHeadRow,
    source: &FolderAncestryFacts,
    destination: &FolderAncestryFacts,
) -> Result<(), PortError> {
    // A folder move must not reassign the Space and root-project ability
    // directories or turn a branch of ordinary notes into Space services.
    if row.is_root
        || destination.ancestors.contains(&row.folder_id)
        || (destination.is_root_child
            && is_reserved_folder(&row.slug_fold)
            && row.parent_folder_id.as_ref() != Some(&live.root_folder_id))
        || (row.parent_folder_id.as_ref() != destination.ancestors.first()
            && root_directory(&source.folder_path) != root_directory(&destination.folder_path))
        || destination.ancestors.len() > MAX_FOLDER_DEPTH
    {
        return Err(DomainError::validation(ValidationReason::InvalidState).into());
    }
    Ok(())
}

fn check_move_subtree(
    destination: &FolderAncestryFacts,
    subtree: SubtreeFacts,
) -> Result<(), PortError> {
    if subtree.contains_project && contains_reserved_folder(&destination.folder_path) {
        return Err(DomainError::validation(ValidationReason::InvalidState).into());
    }
    // The destination path includes the root, so its length equals the
    // new depth of the moved folder. Height includes trashed descendants.
    if destination.ancestors.len() + subtree.height > MAX_FOLDER_DEPTH {
        return Err(DomainError::validation(ValidationReason::InvalidState).into());
    }
    Ok(())
}

// Keep the full partial-index predicate explicit. After ANALYZE SQLite
// can otherwise scan every unrelated document for an empty directory.
fn mark_skill_query(postgres: bool) -> &'static str {
    macro_rules! query {
        ($index:literal) => {
            concat!(
                "SELECT EXISTS(SELECT 1 FROM folder_heads AS f
                 WHERE f.space_id=$1 AND f.parent_folder_id=$2 AND f.slug_fold=$3
                   AND f.slug_fold IN ('.abilities', '.project-abilities')
                   AND f.lifecycle_state <> 'purged'
                   AND EXISTS(SELECT 1 FROM note_heads AS n ",
                $index,
                " WHERE n.space_id=$1 AND n.parent_folder_id=f.folder_id
                    AND n.doc_class='skill' AND n.doc_class <> 'user-doc'
                    AND n.lifecycle_state <> 'purged'))"
            )
        };
    }
    if postgres {
        query!("")
    } else {
        query!("INDEXED BY idx_note_heads_non_user_docs")
    }
}

#[test]
fn empty_ability_directory_ignores_unrelated_documents() {
    use rusqlite::{Connection, StatementStatus, named_params};
    let db = Connection::open_in_memory().unwrap();
    db.execute_batch(crate::schema::SQLITE_BASELINE_DDL)
        .unwrap();
    db.execute_batch(
        "INSERT INTO spaces VALUES('s',zeroblob(16),'f0','s','s','shared','owner','active',1,10000,0,'{}',0,0);
         INSERT INTO folder_heads(space_id,folder_id,parent_folder_id,is_root,slug,slug_fold,display_name,
             is_project,lifecycle_state,rev_seq,head_rev_id,created_seq,updated_seq,updated_at_sec,updated_at_nsec)
         VALUES ('s','f0',NULL,1,'root','root','root',0,'active',1,'r',1,1,0,0),
                ('s','t','f0',0,'T','t','T',0,'active',1,'rt',1,1,0,0),
                ('s','dir','t',0,'.abilities','.abilities','.abilities',0,'active',1,'ra',1,1,0,0);
         WITH RECURSIVE n(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM n WHERE i<5000)
         INSERT INTO note_heads(space_id,note_id,parent_folder_id,slug,slug_fold,title,title_fold,doc_class,
             head_rev_id,content_blake3,byte_size,lifecycle_state,created_seq,updated_seq,created_at_sec,
             created_at_nsec,updated_at_sec,updated_at_nsec,last_actor_id)
         SELECT 's','n'||i,'f0','n'||i,'n'||i,'t','t','user-doc','r'||i,zeroblob(32),1,
             'active',1,1,0,0,0,0,'a' FROM n;"
    ).unwrap();
    for (setup, expected) in [
        ("", false),
        ("ANALYZE", false),
        (
            "UPDATE note_heads SET doc_class='skill', lifecycle_state='trashed', parent_folder_id='dir' WHERE note_id='n1'",
            true,
        ),
    ] {
        db.execute_batch(setup).unwrap();
        let mut query = db.prepare(mark_skill_query(false)).unwrap();
        let found: bool = query
            .query_row(
                named_params! {"$1":"s", "$2":"t", "$3":".abilities"},
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(found, expected);
        let steps = query.get_status(StatementStatus::VmStep);
        assert!(
            steps < 500,
            "ability probe took {steps} VM steps after {setup}"
        );
        let explain = format!("EXPLAIN QUERY PLAN {}", mark_skill_query(false));
        let mut plan_stmt = db.prepare(&explain).unwrap();
        let plan: Vec<String> = plan_stmt
            .query_map(
                named_params! {"$1":"s", "$2":"t", "$3":".abilities"},
                |row| row.get(3),
            )
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert!(
            plan.iter()
                .any(|line| line.contains("idx_folder_heads_reserved_ability_dirs")),
            "mark_skill_query must use idx_folder_heads_reserved_ability_dirs after {setup}: {plan:#?}"
        );
    }
}

#[test]
fn folder_classes_sql_uses_non_user_doc_index_and_detects_classes() {
    use rusqlite::{Connection, params};

    let db = Connection::open_in_memory().unwrap();
    db.execute_batch(crate::schema::SQLITE_BASELINE_DDL)
        .unwrap();
    db.execute_batch(
        "INSERT INTO spaces VALUES('s',zeroblob(16),'f0','s','s','shared','owner','active',1,10000,0,'{}',0,0);
         INSERT INTO folder_heads(space_id,folder_id,parent_folder_id,is_root,slug,slug_fold,display_name,
             is_project,lifecycle_state,rev_seq,head_rev_id,created_seq,updated_seq,updated_at_sec,updated_at_nsec)
         VALUES ('s','f0',NULL,1,'root','root','root',0,'active',1,'r',1,1,0,0),
                ('s','sub','f0',0,'sub','sub','sub',0,'active',1,'r2',2,2,0,0);
         WITH RECURSIVE n(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM n WHERE i<2000)
         INSERT INTO note_heads(space_id,note_id,parent_folder_id,slug,slug_fold,title,title_fold,doc_class,
             head_rev_id,content_blake3,byte_size,lifecycle_state,created_seq,updated_seq,created_at_sec,
             created_at_nsec,updated_at_sec,updated_at_nsec,last_actor_id)
         SELECT 's','u'||i,'sub','u'||i,'u'||i,'t','t','user-doc','r'||i,zeroblob(32),1,
             'active',1,1,0,0,0,0,'a' FROM n;
         INSERT INTO note_heads(space_id,note_id,parent_folder_id,slug,slug_fold,title,title_fold,doc_class,
             head_rev_id,content_blake3,byte_size,lifecycle_state,created_seq,updated_seq,created_at_sec,
             created_at_nsec,updated_at_sec,updated_at_nsec,last_actor_id)
         VALUES ('s','sk1','sub','sk1','sk1','s','s','skill','rsk',zeroblob(32),1,'trashed',1,1,0,0,0,0,'a'),
                ('s','pr1','sub','pr1','pr1','p','p','profile','rpr',zeroblob(32),1,'active',1,1,0,0,0,0,'a');",
    )
    .unwrap();
    let sql = include_str!("folder_classes.sqlite.sql");
    for analyze in [false, true] {
        if analyze {
            db.execute_batch("ANALYZE").unwrap();
        }
        let mut stmt = db.prepare(sql).unwrap();
        let mut classes: Vec<String> = stmt
            .query_map(params!["s", "sub", true], |r| r.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        classes.sort();
        assert_eq!(classes, vec!["profile", "skill"]);

        let mut all_classes: Vec<String> = stmt
            .query_map(params!["s", "sub", false], |r| r.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        all_classes.sort();
        assert_eq!(all_classes, vec!["profile", "skill", "user-doc"]);

        let explain = format!("EXPLAIN QUERY PLAN {sql}");
        let mut plan_stmt = db.prepare(&explain).unwrap();
        let plan: Vec<String> = plan_stmt
            .query_map(params!["s", "sub", true], |r| r.get(3))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert!(
            plan.iter()
                .any(|line| line.contains("idx_note_heads_non_user_docs")),
            "analyze={analyze}: expected idx_note_heads_non_user_docs in plan: {plan:#?}"
        );
        assert!(
            !plan
                .iter()
                .any(|line| line.contains("SCAN note_heads") || line.contains("SCAN n")),
            "analyze={analyze}: unexpected table or index scan of note_heads: {plan:#?}"
        );
    }

    // Completeness check: every `DocClass` variant must be represented in both
    // SQLite and PostgreSQL `folder_classes` queries so future classes cannot be
    // silently skipped by explicit EXISTS probes.
    let pg_sql = include_str!("folder_classes.postgres.sql");
    for class in DocClass::all() {
        let literal = format!("'{}'", crate::codec::doc_class_to_db(class));
        assert!(
            sql.contains(&literal),
            "folder_classes.sqlite.sql missing DocClass literal {literal}"
        );
        assert!(
            pg_sql.contains(&literal),
            "folder_classes.postgres.sql missing DocClass literal {literal}"
        );
    }

    // Single-bucket post-ANALYZE regression: when all non-user-doc notes sit in
    // one folder/class bucket (`stat1 = 'N N N N 1'`), SQLite must keep seeking
    // `(space_id, parent_folder_id, doc_class)` via the 4-column PK-tailed index
    // rather than degenerating to `SCAN n USING INDEX idx_note_heads_non_user_docs`.
    let skewed = Connection::open_in_memory().unwrap();
    skewed
        .execute_batch(crate::schema::SQLITE_BASELINE_DDL)
        .unwrap();
    skewed
        .execute_batch(
            "INSERT INTO spaces VALUES('s',zeroblob(16),'f0','s','s','shared','owner','active',1,10000,0,'{}',0,0);
             INSERT INTO folder_heads(space_id,folder_id,parent_folder_id,is_root,slug,slug_fold,display_name,
                 is_project,lifecycle_state,rev_seq,head_rev_id,created_seq,updated_seq,updated_at_sec,updated_at_nsec)
             VALUES ('s','f0',NULL,1,'root','root','root',0,'active',1,'r0',0,0,0,0),
                    ('s','work','f0',0,'work','work','work',0,'active',1,'rw',1,1,0,0),
                    ('s','mem','f0',0,'mem','mem','mem',0,'active',1,'rm',2,2,0,0);
             WITH RECURSIVE f(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM f WHERE i<100)
             INSERT INTO folder_heads(space_id,folder_id,parent_folder_id,is_root,slug,slug_fold,display_name,
                 is_project,lifecycle_state,rev_seq,head_rev_id,created_seq,updated_seq,updated_at_sec,updated_at_nsec)
             SELECT 's','w'||i,'work',0,'w'||i,'w'||i,'w'||i,0,'active',1,'rf'||i,10+i,10+i,0,0 FROM f;
             WITH RECURSIVE n(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM n WHERE i<500)
             INSERT INTO note_heads(space_id,note_id,parent_folder_id,slug,slug_fold,title,title_fold,doc_class,
                 head_rev_id,content_blake3,byte_size,lifecycle_state,created_seq,updated_seq,created_at_sec,
                 created_at_nsec,updated_at_sec,updated_at_nsec,last_actor_id)
             SELECT 's','m'||i,'mem','m'||i,'m'||i,'t','t','agent-memory','rm'||i,zeroblob(32),1,
                 'active',1,1,0,0,0,0,'a' FROM n;
             ANALYZE;",
        )
        .unwrap();
    let explain = format!("EXPLAIN QUERY PLAN {sql}");
    let mut plan_stmt = skewed.prepare(&explain).unwrap();
    let skewed_plan: Vec<String> = plan_stmt
        .query_map(params!["s", "work", true], |r| r.get(3))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert!(
        !skewed_plan
            .iter()
            .any(|line| line.contains("SCAN n") || line.contains("SCAN note_heads")),
        "single-bucket post-ANALYZE plan degenerated to full scan: {skewed_plan:#?}"
    );
    let mut stmt = skewed.prepare(sql).unwrap();
    let found: Vec<String> = stmt
        .query_map(params!["s", "work", true], |r| r.get(0))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert!(found.is_empty());

    // Depth 256 is legal. The next level must be reported, even if a
    // corrupt cycle would otherwise keep both authorization walks running.
    skewed.execute_batch(
        "WITH RECURSIVE f(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM f WHERE i<257)
         INSERT INTO folder_heads(space_id,folder_id,parent_folder_id,is_root,slug,slug_fold,display_name,
             is_project,lifecycle_state,rev_seq,head_rev_id,created_seq,updated_seq,updated_at_sec,updated_at_nsec)
         SELECT 's','d'||i,CASE WHEN i=1 THEN 'work' ELSE 'd'||(i-1) END,
                0,'d','d','d',0,'active',1,'r',1,1,0,0 FROM f;",
    ).unwrap();
    for (root, height) in [("d1", 256), ("work", 257), ("d2", 257)] {
        if root == "d2" {
            skewed
                .execute(
                    "UPDATE folder_heads SET parent_folder_id='d257' WHERE folder_id='d2'",
                    [],
                )
                .unwrap();
        }
        let depth: i32 = skewed
            .query_row(
                include_str!("folder_locks.sqlite.sql"),
                params!["s", root, true],
                |r| r.get(2),
            )
            .unwrap();
        assert_eq!(depth, height);
        let rows = stmt
            .query_map(params!["s", root, true], |r| r.get::<_, Option<String>>(0))
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        assert_eq!(rows, if height == 257 { vec![None] } else { vec![] });
    }
}

async fn check_mark_ability_directory(
    tx: &mut BackendConn<'_>,
    live: &SpaceRecord,
    row: &FolderHeadRow,
) -> Result<(), PortError> {
    let name = project_abilities_folder_slug(row.is_root);
    // Marking a folder must not silently activate pre-existing skills, even
    // ones in the trash that could later be restored under the new scope.
    let sql = if row.is_root {
        "SELECT EXISTS(SELECT 1 FROM folder_heads
            WHERE space_id=$1 AND parent_folder_id=$2 AND slug_fold=$3
              AND slug_fold IN ('.abilities', '.project-abilities')
              AND lifecycle_state <> 'purged')"
    } else {
        mark_skill_query(tx.is_postgres())
    };
    let conflict: bool = on_backend!(tx, |conn| sqlx::query_scalar(sql)
        .bind(live.space.id.as_str())
        .bind(row.folder_id.as_str())
        .bind(name)
        .fetch_one(&mut **conn)
        .await)
    .map_err(|err| crate::runtime::pg_read_error("mark_project_abilities", err))?;
    if conflict {
        if row.is_root {
            return Err(DomainError::PathConflict {
                target: PathTarget {
                    space_id: live.space.id.clone(),
                    parent: None,
                    component: name.into(),
                },
            }
            .into());
        }
        return Err(DomainError::validation(ValidationReason::InvalidState).into());
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn commit_change(
    tx: &mut BackendConn<'_>,
    live: &SpaceRecord,
    auth: &EngineAuthContext,
    before: PreviousAddress,
    after: FolderHeadRow,
    contains_project: bool,
    folder_effects: FolderChangeEffects,
    seq: SpaceSeq,
    kind: &'static str,
    op: &'static str,
    encode_outcome: bool,
) -> Result<ItemCommitArtifacts, PortError> {
    let scope = &live.scope;
    let revision = new_revision_id()?;
    let now = now_utc_timestamp()?;
    let folder = after.folder_id.clone();
    let previous_revision = after.head_rev_id.clone();
    update_head(tx, &scope.space_id, &before, &after, &revision, seq, now).await?;
    if (before.parent_folder_id != after.parent_folder_id || before.slug_fold != after.slug_fold)
        && let Some(parent) = &before.parent_folder_id
    {
        insert_folder_alias_tx(tx, &scope.space_id, parent, &before.slug_fold, &folder, seq)
            .await?;
    }
    if before.project_slug_fold != after.project_slug_fold
        && let Some(previous) = &before.project_slug_fold
    {
        on_backend!(tx, |conn| sqlx::query(
            "INSERT INTO project_aliases (space_id, old_project_slug_fold, target_folder_id, created_seq)
             VALUES ($1, $2, $3, $4)"
        )
        .bind(scope.space_id.as_str())
        .bind(previous)
        .bind(folder.as_str())
        .bind(seq.get() as i64)
        .execute(&mut **conn)
        .await
        .map(|_| ()))
        .map_err(|err| crate::codec::sql_not_committed("insert_project_alias", err))?;
    }
    let run = extract_agent_run_from_auth(auth);
    let meta =
        RevisionMetadataEnvelope::v1(RevisionMetadataPayload::Folder(after.into())).encode()?;
    insert_revision_row(
        tx,
        scope,
        &revision,
        "folder",
        folder.as_str(),
        seq,
        seq,
        Some(&previous_revision),
        None,
        None,
        &meta,
        auth.principal(),
        run.as_ref(),
        now,
    )
    .await?;
    if let Some(run) = &run {
        upsert_agent_run_head_tx(tx, scope, run, auth.principal(), seq, seq, now).await?;
    }
    let command_id = new_prefixed_hex_id("cmd_")?;
    let payload = build_effect_payload_draft(
        format!("eff:{command_id}"),
        scope.clone(),
        notarium_core::ports::CommandSeqRange::new(seq, seq)?,
        kind,
        EffectBodyV1::AwaitProjection {
            reason: StoredAwaitReasonV1::Structural,
        },
        Vec::new(),
    )?;
    let stored = StoredCommittedFolderRevV1 {
        value: FolderRevision {
            folder: FolderRef {
                space_id: scope.space_id.clone(),
                folder_id: folder.clone(),
            },
            revision: revision.clone(),
            contains_project,
        },
        receipt: MutationReceiptToken::new(scope.clone(), seq)?,
    };
    let response_bytes = if encode_outcome {
        CanonicalStore::encode_command_outcome(&StoredFolderWriteOutcomeV1::Applied(stored))?
    } else {
        CanonicalStore::encode_command_outcome(&stored)?
    };
    Ok(ItemCommitArtifacts {
        command_id,
        command_kind: kind.into(),
        events: vec![BatchEventDraft {
            space_seq: seq,
            entity_type: "folder".into(),
            entity_id: folder.as_str().into(),
            op_kind: op.into(),
            rev_id: revision,
            lifecycle: Lifecycle::Active,
            doc_class: None,
            folder_effects,
        }],
        change_payload: Some(payload),
        receipt_detail_blob: None,
        receipt_sanitized_blob: response_bytes.clone(),
        receipt_owner_note_ids: Vec::new(),
        response_bytes,
        receipt_only: false,
    })
}

/// Keep logical project edits out of path-only archive triggers. No edit
/// writes any descendant head, revision, or stored path.
async fn update_head(
    tx: &mut BackendConn<'_>,
    space: &SpaceId,
    before: &PreviousAddress,
    row: &FolderHeadRow,
    revision: &RevisionId,
    seq: SpaceSeq,
    now: Timestamp,
) -> Result<(), PortError> {
    let (sec, nsec) = encode_timestamp_parts(now);
    let affected = on_backend!(tx, |conn| {
        let query = if before.parent_folder_id != row.parent_folder_id {
            sqlx::query(
                "UPDATE folder_heads SET parent_folder_id=$1,
                    rev_seq=rev_seq+1, head_rev_id=$2, updated_seq=$3,
                    updated_at_sec=$4, updated_at_nsec=$5
                 WHERE space_id=$6 AND folder_id=$7",
            )
            .bind(row.parent_folder_id.as_ref().map(FolderId::as_str))
        } else if before.slug != row.slug {
            sqlx::query(
                "UPDATE folder_heads SET slug=$1, slug_fold=$2, display_name=$3,
                    project_slug=$4, project_slug_fold=$5,
                    rev_seq=rev_seq+1, head_rev_id=$6, updated_seq=$7,
                    updated_at_sec=$8, updated_at_nsec=$9
                 WHERE space_id=$10 AND folder_id=$11",
            )
            .bind(&row.slug)
            .bind(&row.slug_fold)
            .bind(&row.display_name)
            .bind(row.project_slug.as_deref())
            .bind(row.project_slug_fold.as_deref())
        } else {
            sqlx::query(
                "UPDATE folder_heads SET is_project=$1, project_archived=$2,
                    project_marked_seq=CASE WHEN $1=1 THEN COALESCE(project_marked_seq, $8) ELSE NULL END,
                    root_project_display_name=$3, display_name=$4,
                    project_slug=$5, project_slug_fold=$6,
                    rev_seq=rev_seq+1, head_rev_id=$7, updated_seq=$8,
                    updated_at_sec=$9, updated_at_nsec=$10
                 WHERE space_id=$11 AND folder_id=$12",
            )
            .bind(i32::from(row.is_project))
            .bind(i32::from(row.project_archived))
            .bind(row.root_project_display_name.as_deref())
            .bind(&row.display_name)
            .bind(row.project_slug.as_deref())
            .bind(row.project_slug_fold.as_deref())
        };
        query
            .bind(revision.as_str())
            .bind(seq.get() as i64)
            .bind(sec)
            .bind(nsec)
            .bind(space.as_str())
            .bind(row.folder_id.as_str())
            .execute(&mut **conn)
            .await
            .map(|result| result.rows_affected())
    })
    .map_err(|err| crate::codec::sql_not_committed("update_folder_head", err))?;
    if affected != 1 {
        return Err(internal_not_committed(
            "update_folder_head",
            "folder disappeared during write",
        ));
    }
    Ok(())
}

pub(crate) async fn resolve_folder_alias_impl(
    store: &CanonicalStore,
    ctx: SpaceContext,
    parent: Option<FolderId>,
    slug: &str,
) -> Result<Option<FolderRef>, PortError> {
    let slug_fold = normalize_slug_key(slug)?;
    let auth = ctx.auth().clone();
    let scope = ctx.scope().clone();

    let (tx_result, mut boundary) = store
        .with_read_tx_budget(Some(&ctx.budget), |tx| {
            Box::pin(async move {
                let space_rec = load_space_record(tx, &scope.space_id).await?;
                space_rec.scope.check(&scope)?;
                if space_rec.space.lifecycle != SpaceLifecycle::Active {
                    return Err(DomainError::ResourceNotFound.into());
                }
                let mut boundary = auth.check_space_boundary(&space_rec.space)?;
                let parent_id = parent.unwrap_or_else(|| space_rec.root_folder_id.clone());
                let mut cache = FolderAncestryCache::default();
                // Resolving a visible child must not confirm a private parent
                // or an old address above the caller's project boundary.
                match is_folder_readable_tx(tx, &space_rec.space, &auth, &parent_id, &mut cache)
                    .await
                {
                    Ok(Some(taint)) => boundary.merge(taint),
                    Ok(None) => return Ok((Ok(None), boundary)),
                    Err(err) => return Ok((Err(err), boundary)),
                }

                let inner = resolve_folder_component_tx(
                    tx, &space_rec, &auth, &parent_id, &slug_fold, true, &mut cache,
                )
                .await;
                Ok((inner, boundary))
            })
        })
        .await?;
    match tx_result {
        Ok(Some((folder, item_taint))) => {
            boundary.merge(item_taint);
            boundary.commit(ctx.auth());
            Ok(Some(folder))
        }
        Ok(None) => {
            boundary.commit(ctx.auth());
            Ok(None)
        }
        Err(err) => boundary.finish_boundary(ctx.auth(), Err(err)),
    }
}

pub(super) async fn resolve_folder_component_tx(
    tx: &mut BackendConn<'_>,
    space_rec: &crate::SpaceRecord,
    auth: &notarium_core::auth::EngineAuthContext,
    parent_id: &FolderId,
    slug_fold: &str,
    aliases: bool,
    cache: &mut FolderAncestryCache,
) -> Result<Option<(FolderRef, notarium_core::auth::PendingTaint)>, PortError> {
    let scope = &space_rec.scope;
    // 1. Exact active sibling takes priority over any historical alias!
    let active_sibling: Option<String> = match tx {
        BackendConn::Sqlite(conn) => sqlx::query_scalar(
            "SELECT folder_id FROM folder_heads
             WHERE space_id = ? AND parent_folder_id = ? AND slug_fold = ?
               AND lifecycle_state = 'active' AND is_root = 0
             LIMIT 1",
        )
        .bind(scope.space_id.as_str())
        .bind(parent_id.as_str())
        .bind(slug_fold)
        .fetch_optional(&mut **conn)
        .await
        .map_err(|err| internal_not_committed("sqlite_resolve_folder_exact", err.to_string()))?,
        BackendConn::Postgres(conn) => sqlx::query_scalar(
            "SELECT folder_id FROM folder_heads
             WHERE space_id = $1 AND parent_folder_id = $2 AND slug_fold = $3
               AND lifecycle_state = 'active' AND is_root = 0
             LIMIT 1",
        )
        .bind(scope.space_id.as_str())
        .bind(parent_id.as_str())
        .bind(slug_fold)
        .fetch_optional(&mut **conn)
        .await
        .map_err(|err| crate::runtime::pg_read_error("pg_resolve_folder_exact", err))?,
    };

    if let Some(fid_raw) = active_sibling {
        let fid = FolderId::parse(&fid_raw)
            .map_err(|_| internal_not_committed("corrupt_folder_id", "invalid folder_id"))?;
        if let Some(taint) = is_folder_readable_tx(tx, &space_rec.space, auth, &fid, cache).await? {
            return Ok(Some((
                FolderRef {
                    space_id: scope.space_id.clone(),
                    folder_id: fid,
                },
                taint,
            )));
        }
        // The write path must not plan a new suffix over a hidden sibling.
        if !aliases {
            return Err(DomainError::ResourceNotFound.into());
        }
        return Ok(None);
    }

    if !aliases {
        return Ok(None);
    }

    // 2. Newest valid active alias target (with cycle/depth guard via ancestry check).
    let candidates: Vec<String> = match tx {
        BackendConn::Sqlite(conn) => {
            let rows = sqlx::query(
                "SELECT target_folder_id FROM folder_aliases
                 WHERE space_id = ? AND old_parent_folder_id = ? AND old_slug_fold = ?
                 ORDER BY created_seq DESC
                 LIMIT ?",
            )
            .bind(scope.space_id.as_str())
            .bind(parent_id.as_str())
            .bind(slug_fold)
            .bind(MAX_FOLDER_DEPTH as i64)
            .fetch_all(&mut **conn)
            .await
            .map_err(|err| {
                internal_not_committed("sqlite_resolve_folder_alias", err.to_string())
            })?;
            rows.into_iter()
                .map(|r| r.get("target_folder_id"))
                .collect()
        }
        BackendConn::Postgres(conn) => {
            let rows = sqlx::query(
                "SELECT target_folder_id FROM folder_aliases
                 WHERE space_id = $1 AND old_parent_folder_id = $2 AND old_slug_fold = $3
                 ORDER BY created_seq DESC
                 LIMIT $4",
            )
            .bind(scope.space_id.as_str())
            .bind(parent_id.as_str())
            .bind(slug_fold)
            .bind(MAX_FOLDER_DEPTH as i64)
            .fetch_all(&mut **conn)
            .await
            .map_err(|err| crate::runtime::pg_read_error("pg_resolve_folder_alias", err))?;
            rows.into_iter()
                .map(|r| r.get("target_folder_id"))
                .collect()
        }
    };

    let mut seen = BTreeSet::new();
    for cand_raw in candidates {
        if !seen.insert(cand_raw.clone()) {
            continue;
        }
        let fid = FolderId::parse(&cand_raw).map_err(|_| {
            internal_not_committed("corrupt_alias_folder_id", "invalid target_folder_id")
        })?;
        if let Some(taint) = is_folder_readable_tx(tx, &space_rec.space, auth, &fid, cache).await? {
            return Ok(Some((
                FolderRef {
                    space_id: scope.space_id.clone(),
                    folder_id: fid,
                },
                taint,
            )));
        }
    }
    Ok(None)
}

#[cfg(any(test, feature = "test-support"))]
pub(crate) async fn resolve_note_alias_impl(
    store: &CanonicalStore,
    ctx: SpaceContext,
    parent: Option<FolderId>,
    slug_or_title: &str,
) -> Result<Option<NoteRef>, PortError> {
    let slug_or_title = slug_or_title.to_owned();
    let auth = ctx.auth().clone();
    let scope = ctx.scope().clone();
    let (inner_res, boundary) = store
        .with_read_tx_budget(Some(&ctx.budget), |tx| {
            Box::pin(async move {
                let space_rec = load_space_record(tx, &scope.space_id).await?;
                space_rec.scope.check(&scope)?;
                if space_rec.space.lifecycle != SpaceLifecycle::Active {
                    return Err(DomainError::ResourceNotFound.into());
                }
                let mut boundary = auth.check_space_boundary(&space_rec.space)?;
                let inner = match resolve_note_alias_tx(
                    tx,
                    &space_rec,
                    &auth,
                    parent,
                    &slug_or_title,
                    false,
                )
                .await
                {
                    Ok(Some((note_ref, read_taint))) => {
                        boundary.merge(read_taint);
                        Ok(Some(note_ref))
                    }
                    Ok(None) => Ok(None),
                    Err(err) => Err(err),
                };
                Ok((inner, boundary))
            })
        })
        .await?;
    boundary.finish_boundary(ctx.auth(), inner_res)
}

#[cfg(any(test, feature = "test-support"))]
pub(super) async fn resolve_note_alias_tx(
    tx: &mut BackendConn<'_>,
    space_rec: &crate::SpaceRecord,
    auth: &notarium_core::auth::EngineAuthContext,
    parent: Option<FolderId>,
    slug_or_title: &str,
    exclude_encrypted: bool,
) -> Result<Option<(NoteRef, notarium_core::auth::PendingTaint)>, PortError> {
    let slug_fold_opt = normalize_slug_key(slug_or_title).ok();
    let title_norm = normalize_title_key(slug_or_title);
    if slug_fold_opt.is_none() && title_norm.is_empty() {
        return Ok(None);
    }
    let scope = &space_rec.scope;
    let parent_id = parent.unwrap_or_else(|| space_rec.root_folder_id.clone());

    // 1. Exact active sibling by slug_fold in `parent_id`.
    if let Some(sf) = &slug_fold_opt {
        let exact_slug: Option<String> = match tx {
            BackendConn::Sqlite(conn) => sqlx::query_scalar(
                "SELECT note_id FROM note_heads
                 WHERE space_id = ? AND parent_folder_id = ? AND slug_fold = ?
                   AND lifecycle_state = 'active'
                 LIMIT 1",
            )
            .bind(scope.space_id.as_str())
            .bind(parent_id.as_str())
            .bind(sf)
            .fetch_optional(&mut **conn)
            .await
            .map_err(|err| internal_not_committed("sqlite_resolve_note_slug", err.to_string()))?,
            BackendConn::Postgres(conn) => sqlx::query_scalar(
                "SELECT note_id FROM note_heads
                 WHERE space_id = $1 AND parent_folder_id = $2 AND slug_fold = $3
                   AND lifecycle_state = 'active'
                 LIMIT 1",
            )
            .bind(scope.space_id.as_str())
            .bind(parent_id.as_str())
            .bind(sf)
            .fetch_optional(&mut **conn)
            .await
            .map_err(|err| crate::runtime::pg_read_error("pg_resolve_note_slug", err))?,
        };
        if let Some(nid_raw) = exact_slug {
            let nid = NoteId::parse(&nid_raw)
                .map_err(|_| internal_not_committed("corrupt_note_id", "invalid note_id"))?;
            if let Some(taint) = is_note_live_readable_filtered_tx(
                tx,
                &space_rec.space,
                auth,
                &nid,
                exclude_encrypted,
            )
            .await?
            {
                return Ok(Some((
                    NoteRef {
                        space_id: scope.space_id.clone(),
                        note_id: nid,
                    },
                    taint,
                )));
            }
        }
    }

    // 2. Exact active sibling by title_fold in `parent_id`.
    if !title_norm.is_empty() {
        let exact_title: Vec<String> = match tx {
            BackendConn::Sqlite(conn) => {
                let rows = sqlx::query(
                    "SELECT note_id FROM note_heads
                     WHERE space_id = ? AND parent_folder_id = ?
                       AND substr(title_fold, 1, 256) = substr(?, 1, 256)
                       AND title_fold = ?
                       AND lifecycle_state = 'active'
                     ORDER BY created_at_sec ASC, created_at_nsec ASC, note_id ASC
                     LIMIT 16",
                )
                .bind(scope.space_id.as_str())
                .bind(parent_id.as_str())
                .bind(&title_norm)
                .bind(&title_norm)
                .fetch_all(&mut **conn)
                .await
                .map_err(|err| {
                    internal_not_committed("sqlite_resolve_note_title", err.to_string())
                })?;
                rows.into_iter().map(|r| r.get("note_id")).collect()
            }
            BackendConn::Postgres(conn) => {
                let rows = sqlx::query(
                    "SELECT note_id FROM note_heads
                     WHERE space_id = $1 AND parent_folder_id = $2
                       AND (substr(title_fold, 1, 256) COLLATE \"C\") = (substr($3, 1, 256) COLLATE \"C\")
                       AND title_fold = $3
                       AND lifecycle_state = 'active'
                     ORDER BY created_at_sec ASC, created_at_nsec ASC, note_id COLLATE \"C\" ASC
                     LIMIT 16",
                )
                .bind(scope.space_id.as_str())
                .bind(parent_id.as_str())
                .bind(&title_norm)
                .fetch_all(&mut **conn)
                .await
                .map_err(|err| crate::runtime::pg_read_error("pg_resolve_note_title", err))?;
                rows.into_iter().map(|r| r.get("note_id")).collect()
            }
        };
        for nid_raw in exact_title {
            let nid = NoteId::parse(&nid_raw)
                .map_err(|_| internal_not_committed("corrupt_note_id", "invalid note_id"))?;
            if let Some(taint) = is_note_live_readable_filtered_tx(
                tx,
                &space_rec.space,
                auth,
                &nid,
                exclude_encrypted,
            )
            .await?
            {
                return Ok(Some((
                    NoteRef {
                        space_id: scope.space_id.clone(),
                        note_id: nid,
                    },
                    taint,
                )));
            }
        }
    }

    // 3. Historical slug alias in `parent_id` (newest first).
    let mut candidates: Vec<String> = Vec::new();
    if let Some(sf) = &slug_fold_opt {
        let slug_cands: Vec<String> = match tx {
            BackendConn::Sqlite(conn) => {
                let rows = sqlx::query(
                    "SELECT target_note_id FROM note_aliases
                     WHERE space_id = ? AND old_parent_folder_id = ? AND old_slug_fold = ?
                     ORDER BY created_seq DESC
                     LIMIT 32",
                )
                .bind(scope.space_id.as_str())
                .bind(parent_id.as_str())
                .bind(sf)
                .fetch_all(&mut **conn)
                .await
                .map_err(|err| {
                    internal_not_committed("sqlite_resolve_note_slug_alias", err.to_string())
                })?;
                rows.into_iter().map(|r| r.get("target_note_id")).collect()
            }
            BackendConn::Postgres(conn) => {
                let rows = sqlx::query(
                    "SELECT target_note_id FROM note_aliases
                     WHERE space_id = $1 AND old_parent_folder_id = $2 AND old_slug_fold = $3
                     ORDER BY created_seq DESC
                     LIMIT 32",
                )
                .bind(scope.space_id.as_str())
                .bind(parent_id.as_str())
                .bind(sf)
                .fetch_all(&mut **conn)
                .await
                .map_err(|err| crate::runtime::pg_read_error("pg_resolve_note_slug_alias", err))?;
                rows.into_iter().map(|r| r.get("target_note_id")).collect()
            }
        };
        candidates.extend(slug_cands);
    }

    // 4. Historical title alias across Space (newest first).
    if !title_norm.is_empty() {
        let title_cands: Vec<String> = match tx {
            BackendConn::Sqlite(conn) => {
                let rows = sqlx::query(
                    "SELECT target_note_id FROM note_aliases
                     WHERE space_id = ?
                       AND substr(old_title_norm, 1, 256) = substr(?, 1, 256)
                       AND old_title_norm = ?
                     ORDER BY created_seq DESC
                     LIMIT 32",
                )
                .bind(scope.space_id.as_str())
                .bind(&title_norm)
                .bind(&title_norm)
                .fetch_all(&mut **conn)
                .await
                .map_err(|err| {
                    internal_not_committed("sqlite_resolve_note_title_alias", err.to_string())
                })?;
                rows.into_iter().map(|r| r.get("target_note_id")).collect()
            }
            BackendConn::Postgres(conn) => {
                let rows = sqlx::query(
                    "SELECT target_note_id FROM note_aliases
                     WHERE space_id = $1
                       AND (substr(old_title_norm, 1, 256) COLLATE \"C\") = (substr($2, 1, 256) COLLATE \"C\")
                       AND old_title_norm = $2
                     ORDER BY created_seq DESC
                     LIMIT 32",
                )
                .bind(scope.space_id.as_str())
                .bind(&title_norm)
                .fetch_all(&mut **conn)
                .await
                .map_err(|err| {
                    crate::runtime::pg_read_error("pg_resolve_note_title_alias", err)
                })?;
                rows.into_iter().map(|r| r.get("target_note_id")).collect()
            }
        };
        candidates.extend(title_cands);
    }

    let mut visited = BTreeSet::new();
    for cand_raw in candidates {
        if !visited.insert(cand_raw.clone()) {
            continue;
        }
        let nid = NoteId::parse(&cand_raw).map_err(|_| {
            internal_not_committed("corrupt_alias_note_id", "invalid target_note_id")
        })?;
        if let Some(taint) =
            is_note_live_readable_filtered_tx(tx, &space_rec.space, auth, &nid, exclude_encrypted)
                .await?
        {
            return Ok(Some((
                NoteRef {
                    space_id: scope.space_id.clone(),
                    note_id: nid,
                },
                taint,
            )));
        }
    }
    Ok(None)
}

pub(crate) async fn set_folder_write_lock_impl(
    store: &CanonicalStore,
    ctx: SpaceContext,
    folder: FolderId,
    locked: bool,
) -> Result<FolderRef, PortError> {
    if ctx.confirmed_chat_step().is_some() {
        return Err(DomainError::validation(ValidationReason::InvalidAuthority).into());
    }
    let deadline =
        crate::domain::common::CommandDeadline::start(&ctx.budget, "set_folder_write_lock");
    let space_rec = deadline
        .prepare(&ctx.budget, || {
            store.read_space_fast_or_pool(&ctx.scope().space_id, Some(&ctx.budget))
        })
        .await?;
    space_rec.scope.check(ctx.scope())?;

    let auth = ctx.auth().clone();
    let scope = space_rec.scope.clone();
    let folder_cl = folder.clone();

    let intent = PreparedWriteIntent {
        scope: scope.clone(),
        active_epoch: space_rec.active_epoch,
        idempotency: None,
        source_note_ids: Vec::new(),
        staged_bytes: 0,
        required_semantic_cut: None,
        execute: Box::new(move |tx, item_ctx| {
            Box::pin(async move {
                let live_space = load_space_record(tx, &scope.space_id).await?;
                auth.authorize_space_write(&live_space.space)?;
                let target_write_class = auth.folder_mutation_class(&scope.space_id)?;
                let folder_row = load_folder_head_row(tx, &scope.space_id, &folder_cl).await?;
                if folder_row.lifecycle != Lifecycle::Active {
                    return Err(DomainError::ResourceNotFound.into());
                }
                let mut cache = FolderAncestryCache::default();
                cache.insert_preloaded_row(scope.space_id.clone(), &folder_row);
                let anc = cache
                    .load_ancestry_tx(tx, &scope.space_id, &folder_cl, true)
                    .await?;
                auth.can_view_folder(&live_space.space, anc.project.as_ref())?;
                if folder_row.is_project {
                    authorize_project_space_write(&auth, &live_space.space)?;
                }
                let strict_ancestor_locked = if let Some(parent_id) = &folder_row.parent_folder_id {
                    cache
                        .load_ancestry_tx(tx, &scope.space_id, parent_id, true)
                        .await?
                        .write_locked
                } else {
                    false
                };
                // Unlocking checks write permission against strict ancestors and strict descendants
                // without failing on the folder's own existing lock.
                let mut check_facts = anc.for_folder(&live_space.space, target_write_class);
                check_facts.folder_write_locked = strict_ancestor_locked;
                auth.authorize_direct_write(&check_facts, &check_facts)?;
                if !auth.is_external_principal() {
                    return Err(DomainError::SpaceReadOnly.into());
                }
                authorize_folder_subtree_tx(tx, &live_space, &folder_cl, &auth, false).await?;

                let lock_json: Option<&str> = if locked {
                    Some("{\"locked\":true}")
                } else {
                    None
                };
                let seq: SpaceSeq = item_ctx.alloc_next_seq()?;
                let new_rev = new_revision_id()?;
                let now_ts = now_utc_timestamp()?;
                let (sec, nsec) = encode_timestamp_parts(now_ts);
                let seq_i64 = seq.get() as i64;

                match tx {
                    BackendConn::Sqlite(conn) => {
                        sqlx::query(
                            "UPDATE folder_heads
                             SET write_lock_json = ?, rev_seq = rev_seq + 1, head_rev_id = ?,
                                 updated_seq = ?, updated_at_sec = ?, updated_at_nsec = ?
                             WHERE space_id = ? AND folder_id = ?",
                        )
                        .bind(lock_json)
                        .bind(new_rev.as_str())
                        .bind(seq_i64)
                        .bind(sec)
                        .bind(nsec)
                        .bind(scope.space_id.as_str())
                        .bind(folder_cl.as_str())
                        .execute(&mut **conn)
                        .await
                        .map_err(|err| {
                            internal_not_committed("sqlite_folder_lock", err.to_string())
                        })?;
                    }
                    BackendConn::Postgres(conn) => {
                        sqlx::query(
                            "UPDATE folder_heads
                             SET write_lock_json = $1, rev_seq = rev_seq + 1, head_rev_id = $2,
                                 updated_seq = $3, updated_at_sec = $4, updated_at_nsec = $5
                             WHERE space_id = $6 AND folder_id = $7",
                        )
                        .bind(lock_json)
                        .bind(new_rev.as_str())
                        .bind(seq_i64)
                        .bind(sec)
                        .bind(nsec)
                        .bind(scope.space_id.as_str())
                        .bind(folder_cl.as_str())
                        .execute(&mut **conn)
                        .await
                        .map_err(|err| internal_not_committed("pg_folder_lock", err.to_string()))?;
                    }
                }

                let previous = folder_row.head_rev_id.clone();
                let meta = RevisionMetadataEnvelope::v1(RevisionMetadataPayload::Folder(
                    FolderRevisionMetadata {
                        write_locked: locked,
                        ..folder_row.into()
                    },
                ))
                .encode()?;

                insert_revision_row(
                    tx,
                    &scope,
                    &new_rev,
                    "folder",
                    folder_cl.as_str(),
                    seq,
                    seq,
                    Some(&previous),
                    None,
                    None,
                    &meta,
                    auth.principal(),
                    None,
                    now_ts,
                )
                .await?;

                let fref = FolderRef {
                    space_id: scope.space_id.clone(),
                    folder_id: folder_cl.clone(),
                };
                let resp_bytes = CanonicalStore::encode_command_outcome(&fref)?;
                let cmd_id = new_prefixed_hex_id("cmd_")?;
                Ok(ItemCommitArtifacts {
                    command_id: cmd_id,
                    command_kind: "set_folder_write_lock".to_owned(),
                    events: vec![BatchEventDraft {
                        space_seq: seq,
                        entity_type: "folder".to_owned(),
                        entity_id: folder_cl.as_str().to_owned(),
                        op_kind: "edit".to_owned(),
                        rev_id: new_rev,
                        lifecycle: Lifecycle::Active,
                        doc_class: None,
                        folder_effects: FolderChangeEffects::none(),
                    }],
                    change_payload: None,
                    receipt_detail_blob: None,
                    receipt_sanitized_blob: resp_bytes.clone(),
                    receipt_owner_note_ids: Vec::new(),
                    response_bytes: resp_bytes,
                    receipt_only: false,
                })
            })
        }),
    };

    deadline
        .submit_with_effect(store, &ctx.budget, intent, ctx.canonical_effect().cloned())
        .await
}

async fn is_folder_readable_tx(
    tx: &mut BackendConn<'_>,
    space: &notarium_core::auth::Space,
    auth: &notarium_core::auth::EngineAuthContext,
    folder_id: &FolderId,
    cache: &mut FolderAncestryCache,
) -> Result<Option<notarium_core::auth::PendingTaint>, PortError> {
    let Some(anc) =
        super::common::optional_read(cache.load_ancestry_tx(tx, &space.id, folder_id, true).await)?
    else {
        return Ok(None);
    };
    Ok(auth.check_folder_read(space, anc.project.as_ref()).ok())
}

pub(crate) async fn is_note_live_readable_tx(
    tx: &mut BackendConn<'_>,
    space: &notarium_core::auth::Space,
    auth: &notarium_core::auth::EngineAuthContext,
    note_id: &NoteId,
) -> Result<Option<notarium_core::auth::PendingTaint>, PortError> {
    is_note_live_readable_filtered_tx(tx, space, auth, note_id, false).await
}

pub(super) async fn is_note_live_readable_filtered_tx(
    tx: &mut BackendConn<'_>,
    space: &notarium_core::auth::Space,
    auth: &notarium_core::auth::EngineAuthContext,
    note_id: &NoteId,
    exclude_encrypted: bool,
) -> Result<Option<notarium_core::auth::PendingTaint>, PortError> {
    if is_note_purge_fenced_tx(tx, &space.id, note_id.as_str()).await? {
        return Ok(None);
    }
    let Some(head) = load_note_head_row_opt_tx(tx, &space.id, note_id).await? else {
        return Ok(None);
    };
    if head.lifecycle != Lifecycle::Active {
        return Ok(None);
    }
    if exclude_encrypted && head.doc_class == DocClass::EncryptedNote {
        return Ok(None);
    }
    let Some((facts, _)) = super::common::optional_read(
        build_resource_facts_tx(
            tx,
            space,
            &head.parent_folder_id,
            head.doc_class,
            head.memory_slot.as_ref(),
            Some(head.note_id.clone()),
            true,
        )
        .await,
    )?
    else {
        return Ok(None);
    };
    Ok(auth.check_read(&facts).ok())
}

#[cfg(feature = "test-support")]
pub mod measurements;

#[derive(Clone, Copy)]
pub(crate) struct SubtreeFacts {
    pub(crate) contains_project: bool,
    /// Edges from the subtree root to its deepest non-purged descendant.
    height: usize,
}

/// Authorize the complete branch, including trashed descendants that can be
/// restored later. A project boundary matters even when it contains no notes.
/// Measure height in the same pass so a move never walks the branch twice for depth.
pub(crate) async fn authorize_folder_subtree_tx(
    tx: &mut BackendConn<'_>,
    space: &SpaceRecord,
    root_folder: &FolderId,
    auth: &EngineAuthContext,
    include_root_lock: bool,
) -> Result<SubtreeFacts, PortError> {
    let space_id = &space.space.id;
    let grant = auth
        .spaces()
        .get(space_id)
        .ok_or(DomainError::ResourceNotFound)?;
    // The physical root covers Space services even if no nested project exists.
    if root_folder == &space.root_folder_id && grant.project_root.is_some() {
        return Err(DomainError::ResourceNotFound.into());
    }
    let (locked, contains_project, height): (i32, i32, i32) = {
        #[cfg(feature = "test-support")]
        let _timer = measurements::Guard::Folders.start();
        // A wide, unrelated branch must not multiply the work at each depth.
        // Match the parent-key probes used by the depth check on each driver.
        let sql = match tx {
            BackendConn::Sqlite(_) => include_str!("folder_locks.sqlite.sql"),
            BackendConn::Postgres(_) => include_str!("folder_locks.postgres.sql"),
        };
        on_backend!(tx, |conn| sqlx::query_as(sql)
            .bind(space_id.as_str())
            .bind(root_folder.as_str())
            .bind(i32::from(include_root_lock))
            .fetch_one(&mut **conn)
            .await)
        .map_err(|err| crate::runtime::pg_read_error("folder_subtree_lock", err))?
    };
    if height as usize > MAX_FOLDER_DEPTH {
        return Err(DomainError::validation(ValidationReason::InvalidState).into());
    }
    if grant.project_root.is_some() && contains_project != 0 {
        return Err(DomainError::ResourceNotFound.into());
    }
    if locked != 0 {
        return Err(DomainError::SpaceReadOnly.into());
    }
    let subtree = SubtreeFacts {
        contains_project: contains_project != 0,
        height: height as usize,
    };
    // A Profile anywhere under a pinned project still belongs to the Space.
    // Other Space-only rows are at the root or in its protected .abilities
    // branch, where the folder authorization above already blocks the pin.
    let pinned = grant.project_root.is_some();
    let all_classes_writable =
        grant.write_classes == DocClass::all() && auth.in_app_provider().is_none();
    if all_classes_writable && auth.has_cap(Cap::AbilityWrite) && !pinned {
        return Ok(subtree);
    }
    let can_write_user_docs = auth
        .authorize_direct_class_write(&space.space, DocClass::UserDoc, false)
        .is_ok();
    let classes = subtree_classes_tx(tx, space_id, root_folder, can_write_user_docs).await?;
    if classes.iter().any(|&class| {
        matches!(
            auth.authorize_direct_class_write(&space.space, class, true),
            Err(DomainError::ResourceNotFound)
        ) || (auth.in_app_provider().is_some()
            && matches!(
                auth.authorize_direct_class_write(&space.space, class, true),
                Err(DomainError::SpaceReadOnly)
            ))
    }) {
        return Err(DomainError::ResourceNotFound.into());
    }
    if classes.iter().any(|&class| {
        matches!(
            auth.authorize_direct_class_write(&space.space, class, true),
            Err(DomainError::SpaceReadOnly)
        )
    }) {
        return Err(DomainError::SpaceReadOnly.into());
    }
    for &class in &classes {
        auth.authorize_direct_class_write(&space.space, class, true)?;
    }
    Ok(subtree)
}

async fn subtree_classes_tx(
    tx: &mut BackendConn<'_>,
    space_id: &SpaceId,
    root_folder: &FolderId,
    can_write_user_docs: bool,
) -> Result<Vec<DocClass>, PortError> {
    #[cfg(feature = "test-support")]
    let _timer = measurements::Guard::Classes.start();
    // A writable UserDoc can never block this operation. Otherwise the
    // first such note suffices. Probe remaining classes in the partial
    // index, including trash, even if a UserDoc would already block the
    // write. A Space profile must still hide the branch from a project pin.
    let sql = match tx {
        BackendConn::Sqlite(_) => include_str!("folder_classes.sqlite.sql"),
        BackendConn::Postgres(_) => include_str!("folder_classes.postgres.sql"),
    };
    // NULL is the overflow sentinel, never a document class.
    let rows: Vec<Option<String>> = on_backend!(tx, |conn| sqlx::query_scalar(sql)
        .bind(space_id.as_str())
        .bind(root_folder.as_str())
        .bind(can_write_user_docs)
        .fetch_all(&mut **conn)
        .await)
    .map_err(|err| crate::runtime::pg_read_error("folder_subtree_classes", err))?;
    rows.iter()
        .map(|value| {
            let class = value
                .as_deref()
                .ok_or_else(|| DomainError::validation(ValidationReason::InvalidState))?;
            crate::codec::doc_class_from_db(class)
        })
        .collect()
}

pub(crate) async fn subtree_reaches_depth_tx(
    tx: &mut BackendConn<'_>,
    space_id: &notarium_core::ids::SpaceId,
    root_of_move: &FolderId,
    forbidden_depth: usize,
) -> Result<bool, PortError> {
    #[cfg(feature = "test-support")]
    let _timer = measurements::Guard::Depth.start();
    let depth = forbidden_depth as i64;
    match tx {
        BackendConn::Sqlite(conn) => sqlx::query_scalar(include_str!("folder_subtree.sqlite.sql"))
            .bind(space_id.as_str())
            .bind(root_of_move.as_str())
            .bind(depth)
            .fetch_one(&mut **conn)
            .await
            .map_err(|err| crate::runtime::pg_read_error("sqlite_subtree_depth", err)),
        BackendConn::Postgres(conn) => {
            sqlx::query_scalar(include_str!("folder_subtree.postgres.sql"))
                .bind(space_id.as_str())
                .bind(root_of_move.as_str())
                .bind(depth)
                .fetch_one(&mut **conn)
                .await
                .map_err(|err| crate::runtime::pg_read_error("pg_subtree_depth", err))
        }
    }
}
