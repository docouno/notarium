use super::{
    super::{
        EgressTarget, ToolCallContext, command_actor, corpus, decode, invalid, note_tools, session,
    },
    cursor::{CoverVersion, NoteContinuation},
    predicates::Filters,
    scope::{ReadTarget, targets_with_episode},
};
use notarium_core::{
    DomainError,
    auth::{ChatAudience, ResourceFacts},
    classes::DocClass,
    error::{PortError, ValidationReason},
    ids::{ContentDigest, EpisodeId, SpaceId},
    model::{FolderRef, Lifecycle, LifecycleMask},
    ports::{
        ChildFolderContent, ChildFoldersRequest, FolderSnapshot, GetNote, NoteQuery, PageLimit,
        SpaceContext,
    },
    query::{ReadRequest, SortSpec},
    receipt::CausalBasis,
};
use notarium_syntax::unicode::lookup_key;
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::BTreeMap;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Args {
    project: Option<String>,
    path: Option<String>,
    tag: Option<String>,
    cursor: Option<String>,
    limit: Option<u16>,
    session: Option<EpisodeId>,
    #[serde(flatten)]
    fields: Filters,
}

fn note_static_fingerprint(
    call: &ToolCallContext<'_>,
    space_id: &SpaceId,
    filter_key: &impl serde::Serialize,
    tag: Option<&str>,
    limit: PageLimit,
) -> Result<ContentDigest, PortError> {
    let auth = &call.auth;
    let receiver = match &call.target {
        EgressTarget::ExternalMcp => None,
        EgressTarget::InAppProvider {
            provider,
            model,
            primary_project,
        } => Some((provider, model, primary_project)),
    };
    let audience_tag = match auth.chat_audience() {
        None => 0u8,
        Some(ChatAudience::Personal) => 1u8,
        Some(ChatAudience::Shared) => 2u8,
    };
    let grant = auth.spaces().get(space_id).map(|grant| {
        (
            grant.role,
            &grant.read_classes,
            &grant.write_classes,
            &grant.project_root,
        )
    });
    let encoded = serde_json::to_vec(&(
        "notarium.mcp.list_notes.cursor.v3",
        auth.principal(),
        command_actor(auth),
        auth.bearer_scope(),
        auth.pinned_write_space(),
        audience_tag,
        space_id,
        grant,
        receiver,
        filter_key,
        tag,
        limit.get(),
    ))
    .map_err(|_| invalid(ValidationReason::InvalidState))?;
    Ok(ContentDigest::from_bytes(
        *blake3::hash(&encoded).as_bytes(),
    ))
}

pub(super) async fn list(call: &mut ToolCallContext<'_>, args: Value) -> Result<Value, PortError> {
    let args: Args = decode(args)?;
    let external = matches!(call.target, EgressTarget::ExternalMcp);
    // Validate pure input syntax before resolving any target Space so invalid
    // limits, paths, or cursors cannot become zero-taint project-slug oracles.
    let limit = PageLimit::new(args.limit.unwrap_or(50))?;
    let cleaned_path = note_tools::clean_path(args.path.as_deref().unwrap_or_default())?;
    args.fields.validate_syntax()?;
    let filter_key = args.fields.canonical_key();
    let tag = args.tag.map(|tag| lookup_key(&tag));
    let previous = args
        .cursor
        .as_deref()
        .map(|raw| call.registry.note_cursors.open(call.auth.principal(), raw))
        .transpose()?;
    // Stage 1 (zero DB/catalog I/O, zero taint): verify caller authority,
    // credentials, cursor-Space grant (including write classes), chat audience,
    // egress target, limit, and pure filter arguments up front so mismatched
    // grants/filters/limits cannot probe the cursor's Space at Stage 2.
    let mut preloaded_episode: Option<notarium_core::ports::AgentEpisode> = None;
    if let Some(prev) = &previous {
        let static_fingerprint = note_static_fingerprint(
            call,
            &prev.scope.space_id,
            &filter_key,
            tag.as_deref(),
            limit,
        )?;
        if prev.static_fingerprint != static_fingerprint {
            return Err(invalid(ValidationReason::CursorScopeMismatch));
        }
        // Stage 2 (zero taint): reject cross-Space cursors before `targets(...)`
        // invokes `resolve_project` so mismatched foreign project slugs cannot
        // taint while valid ones stay untainted.
        if let Some(handle) = args.project.as_deref() {
            let (space_slug, _) = session::project_handle(handle)?;
            let resolved_space = session::space_history_by_slug(call, space_slug).await?;
            if prev.scope.space_id != resolved_space.space_id {
                return Err(DomainError::ResourceNotFound.into());
            }
        } else if let Some(ep_id) = args.session.as_ref() {
            let loaded = call
                .registry
                .control
                .get_episode(call.account(), ep_id.clone())
                .await?;
            if loaded
                .project_hint
                .as_ref()
                .map(|hint| &hint.space_id)
                .or(loaded.unavailable_project_space.as_ref())
                .is_some_and(|space_id| &prev.scope.space_id != space_id)
            {
                return Err(DomainError::ResourceNotFound.into());
            }
            preloaded_episode = Some(loaded);
        }
    }
    let resolved = targets_with_episode(
        call,
        args.project.as_deref(),
        args.session.as_ref(),
        preloaded_episode.as_ref(),
    )
    .await?;
    let targeted_project = resolved.targeted_project;
    let Some(target) = resolved.target else {
        if previous.is_some() {
            return Err(invalid(ValidationReason::CursorStale));
        }
        return Ok(empty(external));
    };
    if previous
        .as_ref()
        .is_some_and(|prev| prev.scope.space_id != target.scope.space_id)
    {
        return Err(DomainError::ResourceNotFound.into());
    }
    let foreign_space = !external
        && !call.auth.is_instance_space(&target.scope.space_id)
        && call
            .auth
            .pinned_write_space()
            .is_some_and(|pin| pin != &target.scope.space_id);
    let mut allow_user_doc = true;
    let scope = if !external {
        let Some(narrowed) = call.try_narrowed_space(target.scope.clone()).await? else {
            if previous.is_some() {
                return Err(invalid(ValidationReason::CursorStale));
            }
            return Ok(empty(external));
        };
        allow_user_doc = narrowed
            .allowed_classes
            .as_ref()
            .is_none_or(|allowed| allowed.contains(&DocClass::UserDoc));
        if let Some(required) = &narrowed.project_only
            && target
                .project
                .as_ref()
                .is_some_and(|existing| existing != required)
        {
            if previous.is_some() {
                return Err(invalid(ValidationReason::CursorStale));
            }
            return Ok(empty(external));
        }
        narrowed.scope
    } else {
        call.confined_space(target.scope.clone()).await?
    };
    // A project selector chooses a subtree. Only a grant or provider
    // restriction narrows authority to a single project.
    let err_checkpoint = call.egress_checkpoint();
    let has_previous = previous.is_some();
    let mut stale_child_cursor = false;
    let mut rollback_hidden_error = false;
    let outcome: Result<Value, PortError> = async {
        if let Some(previous) = &previous {
            scope.scope().check(&previous.scope)?;
        }
        if foreign_space && targeted_project {
            // Even an empty listing observes the selected foreign Space.
            call.auth.taint().mark_external_read();
        }
        let admit_space_root_witness = async |call: &ToolCallContext<'_>,
                                              target_scope: &SpaceContext,
                                              rollback_on_hidden: bool|
               -> Result<(), PortError> {
            corpus::admit_space_root_boundary(call, target_scope, None)
                .await
                .map_err(|error| {
                    if rollback_on_hidden && corpus::hidden(&error) {
                        call.rollback_egress(err_checkpoint.clone());
                    }
                    call.collapse_hidden(error)
                })?;
            call.record_space_metadata_witness(&target_scope.scope().space_id)
        };
        let try_witness_space_root = async |call: &ToolCallContext<'_>| -> Result<bool, PortError> {
            match corpus::admit_space_root_boundary(call, &scope, None).await {
                Ok(()) => {
                    call.record_space_metadata_witness(&scope.scope().space_id)?;
                    Ok(true)
                }
                Err(error) if corpus::hidden(&error) => Ok(false),
                Err(error) => Err(error),
            }
        };
        if !external
            && targeted_project
            && let Some(project) = &target.project
            && let Err(error) = corpus::record_folder_origin(call, &scope, project).await
        {
            if !corpus::hidden(&error) {
                return Err(error);
            }
            if has_previous {
                rollback_hidden_error = true;
                return Err(DomainError::ResourceNotFound.into());
            }
            if foreign_space {
                call.invalidate_provider_selection(&scope.scope().space_id);
                let _ = try_witness_space_root(call).await?;
            }
            return Ok(empty(external));
        }
        // A missing and an inaccessible child disclose the same visible project.
        let witness_stale_directory = async |call: &ToolCallContext<'_>,
                                             folder: Option<&FolderSnapshot>,
                                             hidden: Option<&FolderRef>,
                                             probed: bool|
               -> Result<(), PortError> {
            if external {
                return Ok(());
            }
            let space_id = &scope.scope().space_id;
            call.invalidate_provider_selection(space_id);
            let mut witnessed_space_root = false;
            if let Some(project) = &target.project {
                if Some(project) == hidden {
                    return Err(DomainError::ResourceNotFound.into());
                }
                corpus::record_folder_origin(call, &scope, project)
                    .await
                    .map_err(|error| call.collapse_hidden(error))?;
            } else {
                let mut project_witnessed = false;
                if let Some(project) = folder.and_then(|f| f.project.as_ref()) {
                    let project = FolderRef {
                        space_id: space_id.clone(),
                        folder_id: project.clone(),
                    };
                    if Some(&project) != hidden {
                        match corpus::record_folder_origin(call, &scope, &project).await {
                            Ok(()) => project_witnessed = true,
                            Err(error) if corpus::hidden(&error) => {}
                            Err(error) => return Err(error),
                        }
                    }
                }
                if !project_witnessed && (folder.is_some() || !cleaned_path.is_empty()) {
                    admit_space_root_witness(call, &scope, true).await?;
                    witnessed_space_root = true;
                }
            }
            if probed && !witnessed_space_root {
                admit_space_root_witness(call, &scope, true).await?;
            }
            Ok(())
        };
        let finish_hidden_page =
            async |call: &ToolCallContext<'_>, probed: bool| -> Result<Value, PortError> {
                call.rollback_egress(err_checkpoint.clone());
                if !external {
                    call.invalidate_provider_selection(&scope.scope().space_id);
                    let mut witnessed_root = false;
                    if targeted_project && let Some(project) = &target.project {
                        match corpus::record_folder_origin(call, &scope, project).await {
                            Ok(()) => {}
                            Err(err) if corpus::hidden(&err) => {
                                if foreign_space {
                                    witnessed_root = try_witness_space_root(call).await?;
                                }
                            }
                            Err(err) => return Err(err),
                        }
                    } else if foreign_space && (!args.fields.is_empty() || args.path.is_some()) {
                        witnessed_root = try_witness_space_root(call).await?;
                    }
                    if probed && !witnessed_root {
                        let _ = try_witness_space_root(call).await?;
                    }
                }
                Ok(empty(external))
            };
        let (folder, space_probed) = match directory(call, &target, &scope, &cleaned_path).await {
            Ok((Some(folder), probed)) if target.project.is_none() || folder.project.is_some() => {
                (folder, probed)
            }
            Ok((_, probed)) => {
                if has_previous {
                    rollback_hidden_error = true;
                    call.rollback_egress(err_checkpoint.clone());
                    witness_stale_directory(call, None, None, probed).await?;
                    return Err(invalid(ValidationReason::CursorStale));
                }
                if foreign_space && args.path.is_some() {
                    call.auth.taint().mark_external_read();
                }
                return finish_hidden_page(call, probed).await;
            }
            Err(error) if corpus::hidden(&error) => {
                if has_previous {
                    rollback_hidden_error = true;
                    return Err(error);
                }
                return finish_hidden_page(call, false).await;
            }
            Err(error) => return Err(error),
        };
        let needs_space_wide = space_probed
            || notarium_core::classes::project_path_requires_space_wide(
                &scope.scope().space_id,
                folder.project.as_ref(),
                &folder.ancestor_folders,
                scope.auth(),
            );
        if let Err(error) = corpus::admit_folder_boundary(
            call,
            &scope,
            &folder.reference,
            folder.project.as_ref(),
            None,
        )
        .await
        {
            if corpus::hidden(&error) {
                if has_previous {
                    rollback_hidden_error = true;
                    call.rollback_egress(err_checkpoint.clone());
                    witness_stale_directory(
                        call,
                        Some(&folder),
                        Some(&folder.reference),
                        needs_space_wide,
                    )
                    .await?;
                    return Err(invalid(ValidationReason::CursorStale));
                }
                if foreign_space && args.path.is_some() {
                    call.auth.taint().mark_external_read();
                }
                return finish_hidden_page(call, space_probed).await;
            }
            return Err(error);
        }
        if foreign_space && (!args.fields.is_empty() || args.path.is_some()) {
            call.auth.taint().mark_external_read();
        }
        let auth = scope.auth();
        let grant = auth
            .spaces()
            .get(&folder.reference.space_id)
            .ok_or(DomainError::ResourceNotFound)?;
        let receiver = match &call.target {
            EgressTarget::ExternalMcp => None,
            EgressTarget::InAppProvider {
                provider,
                model,
                primary_project,
            } => Some((provider, model, primary_project)),
        };
        let audience_tag = match auth.chat_audience() {
            None => 0u8,
            Some(ChatAudience::Personal) => 1u8,
            Some(ChatAudience::Shared) => 2u8,
        };
        let encoded = serde_json::to_vec(&(
            auth.principal(),
            command_actor(auth),
            auth.bearer_scope(),
            audience_tag,
            receiver,
            grant.role,
            &grant.read_classes,
            &grant.write_classes,
            &grant.project_root,
            &target.project,
            &folder.reference,
            &filter_key,
            &tag,
            limit.get(),
        ))
        .map_err(|_| invalid(ValidationReason::InvalidState))?;
        let fingerprint = ContentDigest::from_bytes(*blake3::hash(&encoded).as_bytes());
        // The folder cursor may already be exhausted while the retained
        // note cursor still points at the previous tree.
        let placement_revisions = corpus::visible_placement_revisions(
            &scope.scope().space_id,
            folder.project.as_ref(),
            &folder.ancestor_folders,
            &folder.ancestor_revisions,
            scope.auth(),
        );
        let placement = ContentDigest::from_bytes(
            *blake3::hash(
                &serde_json::to_vec(&(
                    &folder.revision,
                    &folder.ancestor_folders,
                    placement_revisions,
                ))
                .map_err(|_| invalid(ValidationReason::InvalidState))?,
            )
            .as_bytes(),
        );
        // A scope mismatch is only distinguishable while the folder remains visible.
        let witness_cursor_error = async |call: &ToolCallContext<'_>| -> Result<bool, PortError> {
            if external {
                return Ok(true);
            }
            call.invalidate_provider_selection(&scope.scope().space_id);
            let origin =
                match corpus::record_folder_origin_info(call, &scope, &folder.reference).await {
                    Ok(Some(origin)) => origin,
                    Err(err) if !corpus::hidden(&err) => return Err(err),
                    _ => {
                        witness_stale_directory(
                            call,
                            Some(&folder),
                            Some(&folder.reference),
                            needs_space_wide,
                        )
                        .await?;
                        return Ok(false);
                    }
                };
            if let Some(project) = &target.project {
                if origin.project.as_ref() != Some(&project.folder_id)
                    || (targeted_project && project != &folder.reference)
                {
                    corpus::record_folder_origin(call, &scope, project)
                        .await
                        .map_err(|err| call.collapse_hidden(err))?;
                }
            } else if folder.project.is_none() || origin.project != folder.project {
                witness_stale_directory(call, Some(&folder), None, needs_space_wide).await?;
            }
            if needs_space_wide {
                admit_space_root_witness(call, &scope, false).await?;
            }
            Ok(true)
        };
        if let Some(previous) = &previous {
            let mismatch =
                previous.folder != folder.reference || previous.fingerprint != fingerprint;
            if mismatch || previous.placement != placement {
                rollback_hidden_error = true;
                call.rollback_egress(err_checkpoint.clone());
                let folder_visible = witness_cursor_error(call).await?;
                if !folder_visible
                    && !external
                    && scope.auth().can_access_space_wide(&scope.scope().space_id)
                {
                    call.invalidate_provider_selection(&scope.scope().space_id);
                    admit_space_root_witness(call, &scope, false).await?;
                }
                return Err(invalid(if mismatch && folder_visible {
                    ValidationReason::CursorScopeMismatch
                } else {
                    ValidationReason::CursorStale
                }));
            }
        }
        let folder_info = match corpus::folder_metadata(call, &scope, &folder).await {
            Ok(info) => info,
            Err(error) if corpus::is_cursor_stale(&error) => {
                rollback_hidden_error = true;
                call.rollback_egress(err_checkpoint.clone());
                let folder_visible = witness_cursor_error(call).await?;
                if !folder_visible
                    && !external
                    && scope.auth().can_access_space_wide(&scope.scope().space_id)
                {
                    call.invalidate_provider_selection(&scope.scope().space_id);
                    admit_space_root_witness(call, &scope, false).await?;
                }
                return Err(error);
            }
            Err(error) if corpus::hidden(&error) => {
                if has_previous {
                    rollback_hidden_error = true;
                    call.rollback_egress(err_checkpoint.clone());
                    witness_stale_directory(
                        call,
                        Some(&folder),
                        Some(&folder.reference),
                        needs_space_wide,
                    )
                    .await?;
                    return Err(invalid(ValidationReason::CursorStale));
                }
                return finish_hidden_page(call, space_probed).await;
            }
            Err(error) => return Err(error),
        };

        let mut stale_child: Option<FolderSnapshot> = None;
        let mut stale_cover: Option<notarium_core::classes::ClassifiedMetadata> = None;
        let page: Result<Value, PortError> = Box::pin(async {
            let mut observe_cut_error = |error: &PortError| {
                stale_child_cursor = !external && corpus::is_cursor_stale(error);
            };
            let request = if let Some(previous) = &previous {
                previous
                    .notes
                    .clone()
                    .map(|cursor| ReadRequest::Continue { cursor })
            } else {
                let filter = if args.fields.is_empty() || (!external && !allow_user_doc) {
                    args.fields.compile(&BTreeMap::new())?
                } else {
                    let schema = call
                        .registry
                        .engine
                        .space_schema(call.refresh_space(&scope)?)
                        .await?;
                    args.fields.compile(&schema)?
                };
                Some(ReadRequest::Open {
                    query: NoteQuery {
                        folder: Some(folder.reference.folder_id.clone()),
                        recursive: target.project.as_ref() == Some(&folder.reference),
                        classes: [DocClass::UserDoc].into(),
                        lifecycle: LifecycleMask::Active,
                        filter,
                        tag: tag.clone(),
                        sort: SortSpec::default(),
                        limit,
                    },
                    causal: target.causal(),
                })
            };
            let mut items = Vec::new();
            let mut next_notes = None;
            let mut incomplete = false;
            let mut total = if external {
                previous.as_ref().and_then(|cursor| cursor.total)
            } else {
                None
            };
            let mut cover = None;
            let mut note_cut = None;
            if allow_user_doc && let Some(request) = request {
                let refreshed_scope = call.refresh_space(&scope)?;
                let page = call
                    .registry
                    .engine
                    .list_notes(refreshed_scope, request)
                    .await
                    .inspect_err(&mut observe_cut_error)?;
                scope.scope().check(&page.children.scope)?;
                if page.folder != folder.reference
                    || page.children.items.len() > usize::from(limit.get())
                {
                    return Err(invalid(ValidationReason::InvalidState));
                }
                // The projection can catch up after the folder was resolved.
                // Compare the actual placement even when the sequences agree.
                {
                    let prefix = if folder.path.is_empty() {
                        String::new()
                    } else {
                        format!("{}/", folder.path)
                    };
                    if page
                        .children
                        .items
                        .iter()
                        .any(|card| !card.path.starts_with(&prefix))
                        || page.page.as_ref().is_some_and(|note| {
                            Some(&note.document.reference().note_id) != folder.cover_note.as_ref()
                        })
                    {
                        stale_child_cursor = !external;
                        return Err(invalid(ValidationReason::CursorStale));
                    }
                }
                note_cut = Some(page.children.projected_seq);
                cover = page.page;
                if external {
                    total = Some(page.total);
                }
                incomplete = page.children.incomplete;
                next_notes = page.children.next;
                for card in page.children.items {
                    let metadata = card.document.provenance();
                    if metadata.class() != DocClass::UserDoc
                        || folder.cover_note.as_ref() == Some(&metadata.reference().note_id)
                    {
                        continue;
                    }
                    match corpus::note_metadata(call, &scope, metadata).await {
                        Ok(()) => {
                            corpus::record_note_path(call, &scope, metadata)?;
                            items.push(json!({
                                "noteId": metadata.reference().note_id,
                                "versionToken": metadata.revision(),
                                "title": card.title,
                                "path": card.path,
                                "tags": card.tags,
                                "viewType": card.view_type,
                            }));
                        }
                        Err(error) if corpus::hidden(&error) => (),
                        Err(error) => return Err(error),
                    }
                }
                if !external && let Some(mut peek_cursor) = next_notes.clone() {
                    const MAX_OVERFLOW_PEEK_PAGES: usize = 16;
                    let mut admitted_next = None;
                    let mut reached_end = false;
                    for _ in 0..MAX_OVERFLOW_PEEK_PAGES {
                        let refreshed_scope = call.refresh_space(&scope)?;
                        let peek = call
                            .registry
                            .engine
                            .list_notes(
                                refreshed_scope,
                                ReadRequest::Continue {
                                    cursor: peek_cursor.clone(),
                                },
                            )
                            .await
                            .inspect_err(&mut observe_cut_error)?;
                        scope.scope().check(&peek.children.scope)?;
                        if peek.folder != folder.reference
                            || peek.children.items.len() > usize::from(limit.get())
                        {
                            return Err(invalid(ValidationReason::InvalidState));
                        }
                        let mut found_visible = false;
                        for card in peek.children.items {
                            let metadata = card.document.provenance();
                            if metadata.class() != DocClass::UserDoc
                                || folder.cover_note.as_ref() == Some(&metadata.reference().note_id)
                            {
                                continue;
                            }
                            match corpus::note_metadata(call, &scope, metadata).await {
                                Ok(()) => {
                                    found_visible = true;
                                    break;
                                }
                                Err(error) if corpus::hidden(&error) => (),
                                Err(error) => return Err(error),
                            }
                        }
                        if found_visible {
                            admitted_next = Some(peek_cursor);
                            break;
                        }
                        let Some(next) = peek.children.next else {
                            reached_end = true;
                            break;
                        };
                        peek_cursor = next;
                    }
                    if admitted_next.is_none() && !reached_end {
                        return Err(invalid(ValidationReason::BudgetExceeded));
                    }
                    next_notes = admitted_next;
                }
            }

            let mut folders = Vec::new();
            let mut next_folders = None;
            if previous
                .as_ref()
                .is_none_or(|cursor| cursor.folders.is_some())
            {
                let after = previous.as_ref().and_then(|cursor| cursor.folders.clone());
                let request = match &after {
                    Some(cursor) => ChildFoldersRequest::Continue {
                        cursor: cursor.clone(),
                        limit,
                    },
                    None => ChildFoldersRequest::Open {
                        at_seq: note_cut,
                        folder: Some(folder.reference.folder_id.clone()),
                        content: if target.project.is_some() {
                            ChildFolderContent::Project
                        } else {
                            ChildFolderContent::All
                        },
                        limit,
                    },
                };
                let refreshed_scope = call.refresh_space(&scope)?;
                let page = call
                    .registry
                    .engine
                    .list_child_folders(refreshed_scope, request)
                    .await
                    .inspect_err(&mut observe_cut_error)?;
                if page.items.len() > usize::from(limit.get())
                    || page.next.as_ref().is_some_and(|next| {
                        after
                            .as_ref()
                            .is_some_and(|after| next.after <= after.after)
                    })
                {
                    return Err(invalid(ValidationReason::InvalidState));
                }
                next_folders = page.next;
                for child in &page.items {
                    check_child(&scope, &folder, child).inspect_err(&mut observe_cut_error)?;
                }
                folders =
                    corpus::folder_metadata_batch(call, &scope, &page.items, &mut stale_child)
                        .await?;
                if !external && let Some(peek_after) = next_folders.clone() {
                    const MAX_OVERFLOW_PEEK_FOLDERS: usize = 64;
                    let peek_limit = PageLimit::new(MAX_OVERFLOW_PEEK_FOLDERS as u16)?;
                    let refreshed_scope = call.refresh_space(&scope)?;
                    let peek = call
                        .registry
                        .engine
                        .list_child_folders(
                            refreshed_scope,
                            ChildFoldersRequest::Continue {
                                cursor: peek_after.clone(),
                                limit: peek_limit,
                            },
                        )
                        .await
                        .inspect_err(&mut observe_cut_error)?;
                    if peek.items.len() > MAX_OVERFLOW_PEEK_FOLDERS
                        || peek
                            .next
                            .as_ref()
                            .is_some_and(|next| next.after <= peek_after.after)
                    {
                        return Err(invalid(ValidationReason::InvalidState));
                    }
                    let mut admitted_after = None;
                    let mut prev_cursor = peek_after;
                    for child in &peek.items {
                        check_child(&scope, &folder, child).inspect_err(&mut observe_cut_error)?;
                        if child.reference.folder_id <= prev_cursor.after {
                            return Err(invalid(ValidationReason::InvalidState));
                        }
                        // Use the same live proof as the page itself. Losing an
                        // admitted child invalidates the cursor, even on lookahead.
                        if !corpus::folder_metadata_batch(
                            call,
                            &scope,
                            std::slice::from_ref(child),
                            &mut stale_child,
                        )
                        .await?
                        .is_empty()
                        {
                            admitted_after = Some(prev_cursor);
                            break;
                        }
                        prev_cursor.after = child.reference.folder_id.clone();
                    }
                    if admitted_after.is_none() && peek.next.is_some() {
                        return Err(invalid(ValidationReason::BudgetExceeded));
                    }
                    next_folders = admitted_after;
                }
            }
            let mut output = json!({ "items": items, "folders": folders });
            if incomplete {
                output["incomplete"] = json!(true);
            }
            if let Some(total) = total {
                output["total"] = json!(total);
            }
            let page = folder_page(
                call,
                &scope,
                allow_user_doc,
                &folder,
                &folder_info,
                cover,
                target.project.is_some() && (external || args.project.is_some()),
                &mut stale_cover,
            )
            .await?;
            let mut resolved_cover = None;
            if let Some((page, version)) = page {
                output["folderPage"] = page;
                resolved_cover = version;
            }
            if allow_user_doc
                && let Some(previous) = &previous
                && previous.cover != resolved_cover
            {
                return Err(invalid(ValidationReason::CursorStale));
            }
            if next_notes.is_some() || next_folders.is_some() {
                let static_fingerprint = note_static_fingerprint(
                    call,
                    &folder.reference.space_id,
                    &filter_key,
                    tag.as_deref(),
                    limit,
                )?;
                let token = call.registry.note_cursors.insert(
                    call.auth.principal().clone(),
                    NoteContinuation {
                        folder: folder.reference.clone(),
                        scope: folder.history.clone(),
                        static_fingerprint,
                        fingerprint,
                        placement,
                        notes: next_notes,
                        folders: next_folders,
                        cover: resolved_cover,
                        total,
                    },
                )?;
                output["nextCursor"] = json!(token);
            }
            Ok(output)
        })
        .await;
        if let Err(error) = &page {
            if corpus::is_cursor_stale(error) {
                rollback_hidden_error = true;
                // Discard partial page and pre-page witnesses, then retain only live
                // witnesses proving why the cursor went stale.
                call.rollback_egress(err_checkpoint.clone());
                let folder_visible = witness_cursor_error(call).await?;
                if !folder_visible
                    && !external
                    && scope.auth().can_access_space_wide(&scope.scope().space_id)
                {
                    call.invalidate_provider_selection(&scope.scope().space_id);
                    admit_space_root_witness(call, &scope, false).await?;
                }
                if !external && let Some(cover) = &stale_cover {
                    let mut live_scope = call.confine_post_write_scope(scope.clone()).await?;
                    let observed = call
                        .registry
                        .engine
                        .get_note_metadata(
                            live_scope.with_preflight_taint(),
                            notarium_core::ports::GetNote {
                                note: cover.reference().note_id.clone(),
                                revision: None,
                                causal: notarium_core::receipt::CausalBasis::Await(
                                    Default::default(),
                                ),
                            },
                        )
                        .await
                        .map_err(|err| call.collapse_hidden(err))?;
                    live_scope = call.confine_post_write_scope(live_scope).await?;
                    let current = observed.metadata;
                    if super::super::note_tools::is_note_metadata_hidden(&current, true) {
                        return Err(DomainError::ResourceNotFound.into());
                    }
                    let live_project =
                        match corpus::note_metadata(call, &live_scope, &current).await {
                            Ok(()) => current.current_project().map(|p| p.folder_id),
                            Err(err)
                                if corpus::hidden(&err)
                                    && (current.lifecycle()
                                        == notarium_core::model::Lifecycle::Trashed
                                        || current.current_lifecycle()
                                            == notarium_core::model::Lifecycle::Trashed) =>
                            {
                                super::super::note_tools::preload_hidden_note_containers(
                                    call,
                                    &live_scope,
                                    std::slice::from_ref(&current),
                                )
                                .await
                                .map_err(|err| call.collapse_hidden(err))?;
                                live_scope =
                                    call.reconfine_post_write_keeping_caches(live_scope).await?;
                                let (live_project, next_scope) =
                                    super::super::note_tools::witness_hidden_note_container(
                                        call,
                                        &live_scope,
                                        &current,
                                        corpus::ReadOnlyReconfinement::Immediate,
                                    )
                                    .await
                                    .map_err(|err| call.collapse_hidden(err))?;
                                live_scope = next_scope;
                                live_project
                            }
                            Err(err) => return Err(call.collapse_hidden(err)),
                        };
                    if current.can_view(live_scope.auth()).is_err()
                        || cover.can_view(live_scope.auth()).is_err()
                    {
                        return Err(DomainError::ResourceNotFound.into());
                    }
                    let current_project = current.current_project().map(|p| p.folder_id);
                    let cover_project = cover.current_project().map(|p| p.folder_id);
                    if cover.path_requires_space_wide(scope.auth())
                        || cover.path_requires_space_wide(live_scope.auth())
                        || current.path_requires_space_wide(live_scope.auth())
                        || current_project != cover_project
                        || current_project != folder.project
                        || live_project != cover_project
                        || live_project != folder.project
                    {
                        admit_space_root_witness(call, &live_scope, false).await?;
                    }
                    if !crate::mcp::egress_allowed_under_scope(
                        &live_scope,
                        &call.egress_delta_since(&err_checkpoint),
                    ) {
                        return Err(DomainError::ResourceNotFound.into());
                    }
                }
                if let Some(child) = &stale_child {
                    corpus::witness_stale_child(call, &scope, folder.project.as_ref(), child)
                        .await?;
                }
                // A child cursor can observe a nested project change even if the parent is unchanged.
                let space_id = &scope.scope().space_id;
                if stale_child_cursor && scope.auth().can_access_space_wide(space_id) {
                    call.invalidate_provider_selection(space_id);
                    admit_space_root_witness(call, &scope, false).await?;
                }
            } else if corpus::hidden(error) {
                if has_previous {
                    rollback_hidden_error = true;
                    call.rollback_egress(err_checkpoint.clone());
                    witness_stale_directory(
                        call,
                        Some(&folder),
                        Some(&folder.reference),
                        needs_space_wide,
                    )
                    .await?;
                    return Err(invalid(ValidationReason::CursorStale));
                }
                return finish_hidden_page(call, space_probed).await;
            }
        }
        page
    }
    .await;
    if let Err(error) = outcome {
        // Either live check can lose access. Discard the whole page before foreign error settlement.
        if (rollback_hidden_error && corpus::hidden(&error)) || corpus::provider_hidden(&error) {
            call.rollback_egress(err_checkpoint);
            if foreign_space && !external {
                let _ = call
                    .witness_foreign_space_error_if_live(
                        &scope.scope().space_id,
                        super::super::ForeignSpaceWitnessKind::Metadata,
                        Some(scope.scope()),
                    )
                    .await?;
            }
            return Err(call.collapse_hidden(error));
        }
        let foreign_cursor_incarnation = foreign_space
            && has_previous
            && matches!(
                &error,
                PortError::Domain(DomainError::ValidationFailed { diagnostic })
                    if diagnostic.reason == ValidationReason::HistoryIncarnationMismatch
            );
        if foreign_cursor_incarnation {
            call.rollback_egress(err_checkpoint);
            if call
                .witness_foreign_space_error_if_live(
                    &scope.scope().space_id,
                    super::super::ForeignSpaceWitnessKind::Metadata,
                    None,
                )
                .await?
            {
                call.preserve_egress_on_transient_error();
                return Err(error);
            }
            return Err(DomainError::ResourceNotFound.into());
        }
        let mut extra_foreign = std::collections::BTreeMap::new();
        let executed_space_wide = scope.auth().can_access_space_wide(&scope.scope().space_id);
        if foreign_space && executed_space_wide {
            extra_foreign.insert(
                scope.scope().space_id.clone(),
                super::super::ForeignSpaceWitnessKind::Metadata,
            );
        }
        let required_project = if target.project.is_none() || executed_space_wide {
            super::super::RequiredProjectScope::SpaceWide
        } else {
            super::super::RequiredProjectScope::from_option(
                target.project.as_ref().map(|p| &p.folder_id),
            )
        };
        let settled = call
            .settle_rejected_error_egress(
                err_checkpoint.clone(),
                err_checkpoint,
                &[super::super::RejectedKnownScope::Boundary {
                    history: scope.scope(),
                    class: allow_user_doc.then_some(DocClass::UserDoc),
                    project: Some(required_project),
                }],
                extra_foreign,
                error,
            )
            .await?;
        return Err(settled);
    }
    outcome
}

async fn directory(
    call: &ToolCallContext<'_>,
    target: &ReadTarget,
    scope: &SpaceContext,
    path: &str,
) -> Result<(Option<FolderSnapshot>, bool), PortError> {
    let home = if let Some(project) = &target.project {
        let Some(home) =
            corpus::lookup_folder_path(call, scope, Some(project.folder_id.clone()), "").await?
        else {
            return Ok((None, false));
        };
        if home.reference != *project {
            return Err(invalid(ValidationReason::SourceMismatch));
        }
        Some(home)
    } else {
        None
    };
    corpus::resolve_existing_project_folder(call, scope, home.as_ref(), path).await
}

fn check_child(
    scope: &SpaceContext,
    parent: &FolderSnapshot,
    child: &FolderSnapshot,
) -> Result<(), PortError> {
    if child.history != parent.history || child.parent.as_ref() != Some(&parent.reference.folder_id)
    {
        return Err(invalid(ValidationReason::InvalidState));
    }
    let parent_revisions = corpus::visible_placement_revisions(
        &scope.scope().space_id,
        parent.project.as_ref(),
        &parent.ancestor_folders,
        &parent.ancestor_revisions,
        scope.auth(),
    );
    if child.ancestor_folders.get(1..) != Some(parent.ancestor_folders.as_slice())
        || child.ancestor_revisions.get(1..1 + parent_revisions.len()) != Some(parent_revisions)
    {
        return Err(invalid(ValidationReason::CursorStale));
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn folder_page(
    call: &mut ToolCallContext<'_>,
    scope: &SpaceContext,
    allow_user_doc: bool,
    folder: &FolderSnapshot,
    folder_info: &Value,
    cover: Option<notarium_core::ports::NoteSnapshot>,
    offer_creation: bool,
    stale_cover: &mut Option<notarium_core::classes::ClassifiedMetadata>,
) -> Result<Option<(Value, Option<CoverVersion>)>, PortError> {
    if !allow_user_doc {
        return Ok(None);
    }
    let marker = |status: &str| {
        json!({
            "status": status,
            "folderId": folder.reference.folder_id,
            "folderPath": folder_info["path"],
        })
    };
    if let Some(id) = &folder.cover_note {
        let from_live = cover.is_none();
        let note = if let Some(cover) = cover {
            Ok((cover.document.metadata(), cover.parent, cover.provenance))
        } else {
            call.registry
                .engine
                .get_note_metadata(
                    call.refresh_space(scope)?,
                    GetNote {
                        note: id.clone(),
                        revision: None,
                        causal: CausalBasis::Await(Default::default()),
                    },
                )
                .await
                .map(|note| (note.metadata, note.parent, note.provenance))
        };
        match note {
            Ok((metadata, parent, provenance)) => {
                if metadata.class() == DocClass::UserDoc {
                    if metadata.reference().note_id != *id {
                        return Err(invalid(ValidationReason::InvalidState));
                    }
                    let parent_mismatch = parent.as_ref() != Some(&folder.reference.folder_id)
                        && (parent.is_some() || !folder.is_root);
                    let moved = provenance.as_ref().is_some_and(|p| {
                        p.path.rsplit_once('/').map_or("", |(dir, _)| dir) != folder.path
                    }) || (from_live && parent_mismatch);
                    if moved {
                        if !call.is_in_app() {
                            return Err(invalid(ValidationReason::CursorStale));
                        }
                    } else if parent_mismatch {
                        return Err(invalid(ValidationReason::InvalidState));
                    }
                    match corpus::note_metadata(call, scope, &metadata).await {
                        Ok(()) if moved => {
                            *stale_cover = Some(metadata);
                            return Err(invalid(ValidationReason::CursorStale));
                        }
                        Ok(()) => {
                            let mut page = marker("present");
                            page["noteId"] = json!(id);
                            page["versionToken"] = json!(metadata.revision());
                            page["title"] = json!(provenance.as_ref().map(|facts| &facts.title));
                            let version = Some((id.clone(), metadata.revision().clone()));
                            *stale_cover = Some(metadata);
                            return Ok(Some((page, version)));
                        }
                        Err(error) if corpus::hidden(&error) => (),
                        Err(error) => return Err(error),
                    }
                }
            }
            Err(error) if corpus::hidden(&error) => (),
            Err(error) => return Err(error),
        }
    }
    let mut page = marker("missing");
    if offer_creation && let Some(project) = &folder.project {
        let facts = match call
            .registry
            .catalog
            .folder(call.account(), folder.reference.clone())
            .await
        {
            Ok(facts)
                if facts.reference == folder.reference
                    && facts.lifecycle == Lifecycle::Active
                    && facts.space.id == folder.reference.space_id =>
            {
                facts
            }
            Ok(_) => return Err(invalid(ValidationReason::SourceMismatch)),
            Err(error) if corpus::hidden(&error) => return Ok(Some((page, None))),
            Err(error) => return Err(error),
        };
        if facts.project.as_ref() != Some(project) {
            return Ok(Some((page, None)));
        }
        let resource = ResourceFacts {
            space: facts.space,
            class: DocClass::UserDoc,
            project: facts.project,
            ancestor_folders: facts.ancestor_folders,
            space_ability: false,
            folder_write_locked: facts.write_locked,
            note: None,
        };
        if scope
            .auth()
            .authorize_direct_write(&resource, &resource)
            .is_ok()
        {
            // The folder may belong to a nested project, and the request
            // may have used an alias. Creation always targets the exact live
            // project using its canonical address and project-relative path.
            let proof;
            let home = if &folder.reference.folder_id == project {
                folder_info
            } else {
                proof = corpus::folder_project_metadata(call, scope, folder).await?;
                &proof
            };
            let handle = session::disclosed_project_handle(
                home["spaceSlug"]
                    .as_str()
                    .ok_or_else(|| invalid(ValidationReason::InvalidState))?,
                home,
            )?;
            let base_path = home["path"]
                .as_str()
                .ok_or_else(|| invalid(ValidationReason::InvalidState))?;
            let Some(create_path) = corpus::strip_folder_prefix(&folder.path, base_path) else {
                return Ok(Some((page, None)));
            };
            if create_path.len() > super::super::schema::MAX_PATH_BYTES {
                return Ok(Some((page, None)));
            }
            call.mark_disclosed_write_capability();
            page["createWith"] =
                json!({ "project": handle, "path": create_path, "folderPage": true });
        }
    }
    Ok(Some((page, None)))
}

fn empty(external: bool) -> Value {
    if external {
        json!({ "items": [], "folders": [], "total": 0 })
    } else {
        json!({ "items": [], "folders": [] })
    }
}
