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
    model::{Lifecycle, LifecycleMask},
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
    let has_previous = previous.is_some();
    if let Some(previous) = &previous {
        scope.scope().check(&previous.scope)?;
    }
    let space_id = scope.scope().space_id.clone();
    let is_wide = scope.auth().can_access_space_wide(&space_id);
    if !external && (foreign_space || targeted_project) {
        if is_wide {
            call.record_space_metadata(&space_id)?;
        } else if let Some(project) = &target.project {
            call.record_folder_scope(notarium_core::ports::FolderEgressScope {
                space_id: space_id.clone(),
                project: Some(project.folder_id.clone()),
            })?;
        }
    }
    if !external
        && targeted_project
        && let Some(project) = &target.project
        && let Err(error) = corpus::record_folder_origin(call, &scope, project).await
    {
        if !corpus::hidden(&error) {
            return Err(error);
        }
        if has_previous {
            return Err(DomainError::ResourceNotFound.into());
        }
        return Ok(empty(external));
    }
    let (folder, space_probed) = match directory(call, &target, &scope, &cleaned_path).await {
        Ok((Some(folder), probed)) if target.project.is_none() || folder.project.is_some() => {
            (folder, probed)
        }
        Ok((_, _)) => {
            if has_previous {
                return Err(invalid(ValidationReason::CursorStale));
            }
            return Ok(empty(external));
        }
        Err(error) if corpus::hidden(&error) => {
            if has_previous {
                return Err(error);
            }
            return Ok(empty(external));
        }
        Err(error) => return Err(error),
    };
    let needs_space_wide = space_probed
        || notarium_core::classes::project_path_requires_space_wide(
            &space_id,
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
                return Err(invalid(ValidationReason::CursorStale));
            }
            return Ok(empty(external));
        }
        return Err(error);
    }
    if !external {
        call.record_folder_scope(notarium_core::ports::FolderEgressScope {
            space_id: space_id.clone(),
            project: folder.project.clone(),
        })?;
        if needs_space_wide && is_wide {
            call.record_space_metadata(&space_id)?;
        }
        if allow_user_doc {
            call.record_class_scope(notarium_core::ports::ClassEgressScope {
                space_id: space_id.clone(),
                project: (!is_wide).then(|| folder.project.clone()).flatten(),
                class: DocClass::UserDoc,
            })?;
        }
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
    let placement_revisions = corpus::visible_placement_revisions(
        &space_id,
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
    if let Some(previous) = &previous {
        let mismatch = previous.folder != folder.reference || previous.fingerprint != fingerprint;
        if mismatch || previous.placement != placement {
            return Err(invalid(if mismatch {
                ValidationReason::CursorScopeMismatch
            } else {
                ValidationReason::CursorStale
            }));
        }
    }
    let folder_info = match corpus::folder_metadata(call, &scope, &folder).await {
        Ok(info) => info,
        Err(error) if corpus::hidden(&error) => {
            if has_previous {
                return Err(invalid(ValidationReason::CursorStale));
            }
            return Ok(empty(external));
        }
        Err(error) => return Err(error),
    };

    let page: Result<Value, PortError> = Box::pin(async {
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
                .await?;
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
                        .await?;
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
                        match corpus::admit_metadata(call, &scope, metadata).await {
                            Ok(()) => {
                                call.record_class_scope(notarium_core::ports::ClassEgressScope {
                                    space_id: metadata.reference().space_id.clone(),
                                    project: metadata
                                        .current_project()
                                        .map(|folder| folder.folder_id),
                                    class: metadata.class(),
                                })?;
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
                .await?;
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
                check_child(&scope, &folder, child)?;
            }
            folders = corpus::folder_metadata_batch(call, &scope, &page.items).await?;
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
                    .await?;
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
                    check_child(&scope, &folder, child)?;
                    if child.reference.folder_id <= prev_cursor.after {
                        return Err(invalid(ValidationReason::InvalidState));
                    }
                    if !corpus::folder_metadata_batch(call, &scope, std::slice::from_ref(child))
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
    match page {
        Ok(output) => Ok(output),
        Err(error) if corpus::hidden(&error) => {
            if has_previous {
                Err(invalid(ValidationReason::CursorStale))
            } else {
                Ok(empty(external))
            }
        }
        Err(error) => Err(error),
    }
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

async fn folder_page(
    call: &mut ToolCallContext<'_>,
    scope: &SpaceContext,
    allow_user_doc: bool,
    folder: &FolderSnapshot,
    folder_info: &Value,
    cover: Option<notarium_core::ports::NoteSnapshot>,
    offer_creation: bool,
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
                            return Err(invalid(ValidationReason::CursorStale));
                        }
                        Ok(()) => {
                            let mut page = marker("present");
                            page["noteId"] = json!(id);
                            page["versionToken"] = json!(metadata.revision());
                            page["title"] = json!(provenance.as_ref().map(|facts| &facts.title));
                            let version = Some((id.clone(), metadata.revision().clone()));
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
