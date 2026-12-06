use super::{
    super::{
        EgressTarget, ToolCallContext, command_actor, corpus, decode, invalid, note_tools, session,
    },
    cursor::NoteContinuation,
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
    ports::{FolderSnapshot, GetNote, NoteQuery, PageLimit, SpaceContext},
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
            let resolved_space = session::space_by_slug(call, space_slug).await?;
            if prev.scope.space_id != resolved_space.scope().space_id {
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
                .is_some_and(|hint| prev.scope.space_id != hint.space_id)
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
        false,
    )
    .await?;
    let targeted_project = resolved.targeted_project;
    let Some(target) = resolved.targets.into_iter().next() else {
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
    let mut scope = call.space(target.scope.clone())?;
    let foreign_space = !external
        && !scope.auth().is_instance_space(&scope.scope().space_id)
        && scope
            .auth()
            .pinned_write_space()
            .is_some_and(|pin| pin != &scope.scope().space_id);
    let mut allow_user_doc = true;
    if !external {
        let selection = match call.provider_selection(&scope).await {
            Ok(selection) => selection,
            Err(error) if corpus::hidden(&error) => {
                if previous.is_some() {
                    if foreign_space && targeted_project {
                        call.commit_external_read();
                    }
                    return Err(invalid(ValidationReason::CursorStale));
                }
                return Ok(empty(external));
            }
            Err(error) => return Err(error),
        };
        if let Some(sel) = selection {
            allow_user_doc = sel.policy.allowed_classes.contains(&DocClass::UserDoc);
            if let Some(required) = &sel.project_only {
                if target
                    .project
                    .as_ref()
                    .is_some_and(|existing| existing != required)
                {
                    if previous.is_some() {
                        if foreign_space && targeted_project {
                            call.commit_external_read();
                        }
                        return Err(invalid(ValidationReason::CursorStale));
                    }
                    return Ok(empty(external));
                }
                scope = match scope.restrict_to_project(required) {
                    Ok(narrowed) => narrowed,
                    Err(_) => {
                        if previous.is_some() {
                            if foreign_space && targeted_project {
                                call.commit_external_read();
                            }
                            return Err(invalid(ValidationReason::CursorStale));
                        }
                        return Ok(empty(external));
                    }
                };
            }
        }
    }
    let alias_base_scope = scope.clone();
    if let Some(project) = &target.project {
        scope = match scope.restrict_to_project(project) {
            Ok(narrowed) => narrowed,
            Err(_) => {
                if previous.is_some() {
                    if foreign_space && targeted_project {
                        call.commit_external_read();
                    }
                    return Err(invalid(ValidationReason::CursorStale));
                }
                return Ok(empty(external));
            }
        };
    }
    let preflight_scope = if external {
        scope.clone()
    } else {
        scope.with_preflight_taint()
    };
    let alias_preflight_scope = if external {
        alias_base_scope
    } else {
        alias_base_scope.with_preflight_taint()
    };
    if let Some(previous) = &previous
        && let Err(error) = scope.scope().check(&previous.scope)
    {
        if foreign_space && targeted_project && !matches!(error, DomainError::ResourceNotFound) {
            call.commit_external_read();
        }
        return Err(error.into());
    }
    if foreign_space && targeted_project {
        // Targeting a consented foreign project (explicitly or via episode
        // project_hint) observes that Space even when the resulting listing is empty.
        call.auth.taint().mark_external_read();
        if !external && let Some(project) = &target.project {
            match corpus::record_folder_origin(call, &scope, project).await {
                Ok(()) => {}
                Err(error) if corpus::hidden(&error) => {
                    if previous.is_some() {
                        call.commit_external_read();
                        return Err(invalid(ValidationReason::CursorStale));
                    }
                    return Ok(empty(external));
                }
                Err(error) => {
                    call.commit_external_read();
                    return Err(error);
                }
            }
        }
    }
    let has_previous = previous.is_some();
    let folder = match directory(
        call,
        &target,
        &preflight_scope,
        &alias_preflight_scope,
        &cleaned_path,
    )
    .await
    {
        Ok(Some(folder)) => folder,
        Ok(None) => {
            if foreign_space && (args.path.is_some() || (targeted_project && has_previous)) {
                call.commit_external_read();
            }
            if has_previous {
                return Err(invalid(ValidationReason::CursorStale));
            }
            return Ok(empty(external));
        }
        Err(error) => {
            commit_post_target_err(call, foreign_space, targeted_project, has_previous, &error);
            return Err(error);
        }
    };
    if let Err(error) = corpus::admit_folder_boundary(
        call,
        &scope,
        &folder.reference,
        &folder.ancestor_folders,
        None,
    )
    .await
    {
        if corpus::hidden(&error) {
            if has_previous {
                if foreign_space && targeted_project {
                    call.commit_external_read();
                }
                return Err(invalid(ValidationReason::CursorStale));
            }
            return Ok(empty(external));
        }
        commit_post_target_err(call, foreign_space, targeted_project, has_previous, &error);
        return Err(error);
    }
    if foreign_space && (!args.fields.is_empty() || args.path.is_some()) {
        call.commit_external_read();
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
    if let Some(previous) = &previous
        && (previous.folder != folder.reference || previous.fingerprint != fingerprint)
    {
        if foreign_space && targeted_project {
            call.commit_external_read();
        }
        return Err(invalid(ValidationReason::CursorScopeMismatch));
    }
    let folder_info = match corpus::folder_metadata(call, &scope, &folder).await {
        Ok(info) => info,
        Err(error) if corpus::hidden(&error) => {
            if args.cursor.is_some() {
                if foreign_space && targeted_project {
                    call.commit_external_read();
                }
                return Err(invalid(ValidationReason::CursorStale));
            }
            return Ok(empty(external));
        }
        Err(error) => {
            commit_post_target_err(call, foreign_space, targeted_project, has_previous, &error);
            return Err(error);
        }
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
                .space_schema(call.refresh_space(&preflight_scope)?)
                .await?;
            args.fields.compile(&schema)?
        };
        Some(ReadRequest::Open {
            query: NoteQuery {
                folder: Some(folder.reference.folder_id.clone()),
                recursive: false,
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
    if allow_user_doc && let Some(request) = request {
        let refreshed_scope = match call.refresh_space(&preflight_scope) {
            Ok(s) => s,
            Err(error) => {
                commit_post_target_err(call, foreign_space, targeted_project, has_previous, &error);
                return Err(error);
            }
        };
        let page = match call
            .registry
            .engine
            .list_notes(refreshed_scope, request)
            .await
        {
            Ok(page) => page,
            Err(error) => {
                commit_post_target_err(call, foreign_space, targeted_project, has_previous, &error);
                return Err(error);
            }
        };
        if let Err(error) = scope.scope().check(&page.children.scope) {
            let error: PortError = error.into();
            commit_post_target_err(call, foreign_space, targeted_project, has_previous, &error);
            return Err(error);
        }
        if page.folder != folder.reference || page.children.items.len() > usize::from(limit.get()) {
            let error = invalid(ValidationReason::InvalidState);
            commit_post_target_err(call, foreign_space, targeted_project, has_previous, &error);
            return Err(error);
        }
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
                Ok(()) => items.push(json!({
                    "noteId": metadata.reference().note_id,
                    "versionToken": metadata.revision(),
                    "title": card.title,
                    "path": card.path,
                    "tags": card.tags,
                    "viewType": card.view_type,
                })),
                Err(error) if corpus::hidden(&error) => (),
                Err(error) => {
                    commit_post_target_err(
                        call,
                        foreign_space,
                        targeted_project,
                        has_previous,
                        &error,
                    );
                    return Err(error);
                }
            }
        }
        if !external && let Some(mut peek_cursor) = next_notes.clone() {
            const MAX_OVERFLOW_PEEK_PAGES: usize = 16;
            let mut admitted_next = None;
            let mut reached_end = false;
            for _ in 0..MAX_OVERFLOW_PEEK_PAGES {
                let refreshed_scope = match call.refresh_space(&preflight_scope) {
                    Ok(s) => s,
                    Err(error) => {
                        commit_post_target_err(
                            call,
                            foreign_space,
                            targeted_project,
                            has_previous,
                            &error,
                        );
                        return Err(error);
                    }
                };
                let peek = match call
                    .registry
                    .engine
                    .list_notes(
                        refreshed_scope,
                        ReadRequest::Continue {
                            cursor: peek_cursor.clone(),
                        },
                    )
                    .await
                {
                    Ok(page) => page,
                    Err(error) => {
                        commit_post_target_err(
                            call,
                            foreign_space,
                            targeted_project,
                            has_previous,
                            &error,
                        );
                        return Err(error);
                    }
                };
                if let Err(error) = scope.scope().check(&peek.children.scope) {
                    let error: PortError = error.into();
                    commit_post_target_err(
                        call,
                        foreign_space,
                        targeted_project,
                        has_previous,
                        &error,
                    );
                    return Err(error);
                }
                if peek.folder != folder.reference
                    || peek.children.items.len() > usize::from(limit.get())
                {
                    let error = invalid(ValidationReason::InvalidState);
                    commit_post_target_err(
                        call,
                        foreign_space,
                        targeted_project,
                        has_previous,
                        &error,
                    );
                    return Err(error);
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
                        Err(error) => {
                            commit_post_target_err(
                                call,
                                foreign_space,
                                targeted_project,
                                has_previous,
                                &error,
                            );
                            return Err(error);
                        }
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
                let error = invalid(ValidationReason::BudgetExceeded);
                commit_post_target_err(call, foreign_space, targeted_project, has_previous, &error);
                return Err(error);
            }
            next_notes = admitted_next;
        }
    }

    let mut folders = Vec::new();
    let mut next_folders = None;
    let mut folders_cut = None;
    if previous
        .as_ref()
        .is_none_or(|cursor| cursor.folders.is_some())
    {
        let (after, at_seq) = match previous {
            Some(cursor) => (cursor.folders, cursor.folders_cut),
            None => (None, None),
        };
        let refreshed_scope = match call.refresh_space(&preflight_scope) {
            Ok(s) => s,
            Err(error) => {
                commit_post_target_err(call, foreign_space, targeted_project, has_previous, &error);
                return Err(error);
            }
        };
        let page = match call
            .registry
            .engine
            .list_child_folders(
                refreshed_scope,
                Some(folder.reference.folder_id.clone()),
                after.clone(),
                at_seq,
                limit,
            )
            .await
        {
            Ok(page) => page,
            Err(error) => {
                commit_post_target_err(call, foreign_space, targeted_project, has_previous, &error);
                return Err(error);
            }
        };
        if page.items.len() > usize::from(limit.get())
            || page
                .next
                .as_ref()
                .is_some_and(|next| after.as_ref().is_some_and(|after| next <= after))
        {
            let error = invalid(ValidationReason::InvalidState);
            commit_post_target_err(call, foreign_space, targeted_project, has_previous, &error);
            return Err(error);
        }
        next_folders = page.next;
        folders_cut = next_folders.as_ref().map(|_| page.cut_seq);
        for child in &page.items {
            if child.history != folder.history
                || child.parent.as_ref() != Some(&folder.reference.folder_id)
            {
                let error = invalid(ValidationReason::InvalidState);
                commit_post_target_err(call, foreign_space, targeted_project, has_previous, &error);
                return Err(error);
            }
        }
        folders = match corpus::folder_metadata_batch(call, &scope, &page.items).await {
            Ok(folders) => folders,
            Err(error) => {
                commit_post_target_err(call, foreign_space, targeted_project, has_previous, &error);
                return Err(error);
            }
        };
        if !external && let Some(peek_after) = next_folders.clone() {
            const MAX_OVERFLOW_PEEK_FOLDERS: usize = 64;
            let peek_limit = PageLimit::new(MAX_OVERFLOW_PEEK_FOLDERS as u16)?;
            let refreshed_scope = match call.refresh_space(&preflight_scope) {
                Ok(s) => s,
                Err(error) => {
                    commit_post_target_err(
                        call,
                        foreign_space,
                        targeted_project,
                        has_previous,
                        &error,
                    );
                    return Err(error);
                }
            };
            let peek = match call
                .registry
                .engine
                .list_child_folders(
                    refreshed_scope,
                    Some(folder.reference.folder_id.clone()),
                    Some(peek_after.clone()),
                    folders_cut,
                    peek_limit,
                )
                .await
            {
                Ok(page) => page,
                Err(error) => {
                    commit_post_target_err(
                        call,
                        foreign_space,
                        targeted_project,
                        has_previous,
                        &error,
                    );
                    return Err(error);
                }
            };
            if peek.items.len() > MAX_OVERFLOW_PEEK_FOLDERS
                || peek.next.as_ref().is_some_and(|next| next <= &peek_after)
            {
                let error = invalid(ValidationReason::InvalidState);
                commit_post_target_err(call, foreign_space, targeted_project, has_previous, &error);
                return Err(error);
            }
            let mut admitted_after = None;
            let mut prev_cursor = peek_after;
            for child in &peek.items {
                if child.history != folder.history
                    || child.parent.as_ref() != Some(&folder.reference.folder_id)
                    || child.reference.folder_id <= prev_cursor
                {
                    let error = invalid(ValidationReason::InvalidState);
                    commit_post_target_err(
                        call,
                        foreign_space,
                        targeted_project,
                        has_previous,
                        &error,
                    );
                    return Err(error);
                }
                match corpus::folder_metadata(call, &scope, child).await {
                    Ok(_) => {
                        admitted_after = Some(prev_cursor);
                        break;
                    }
                    Err(error) if corpus::hidden(&error) => {
                        prev_cursor = child.reference.folder_id.clone();
                    }
                    Err(error) => {
                        commit_post_target_err(
                            call,
                            foreign_space,
                            targeted_project,
                            has_previous,
                            &error,
                        );
                        return Err(error);
                    }
                }
            }
            if admitted_after.is_none() && peek.next.is_some() {
                let error = invalid(ValidationReason::BudgetExceeded);
                commit_post_target_err(call, foreign_space, targeted_project, has_previous, &error);
                return Err(error);
            }
            next_folders = admitted_after;
            if next_folders.is_none() {
                folders_cut = None;
            }
        }
    }
    let mut output = json!({ "items": items, "folders": folders });
    if incomplete {
        output["incomplete"] = json!(true);
    }
    if let Some(total) = total {
        output["total"] = json!(total);
    }
    if next_notes.is_some() || next_folders.is_some() {
        let static_fingerprint = match note_static_fingerprint(
            call,
            &folder.reference.space_id,
            &filter_key,
            tag.as_deref(),
            limit,
        ) {
            Ok(fp) => fp,
            Err(error) => {
                commit_post_target_err(call, foreign_space, targeted_project, has_previous, &error);
                return Err(error);
            }
        };
        let token = match call.registry.note_cursors.insert(
            call.auth.principal().clone(),
            NoteContinuation {
                folder: folder.reference.clone(),
                scope: folder.history.clone(),
                static_fingerprint,
                fingerprint,
                notes: next_notes,
                folders: next_folders,
                folders_cut,
                total,
            },
        ) {
            Ok(token) => token,
            Err(error) => {
                commit_post_target_err(call, foreign_space, targeted_project, has_previous, &error);
                return Err(error);
            }
        };
        output["nextCursor"] = json!(token);
    }
    let handle = if let Some(handle) = args.project {
        Some(handle)
    } else if external && folder.cover_note.is_none() {
        if let Some(project) = &target.project {
            let source = match session::project_for_folder(call, project).await {
                Ok(source) => source,
                Err(error) => {
                    commit_post_target_err(
                        call,
                        foreign_space,
                        targeted_project,
                        has_previous,
                        &error,
                    );
                    return Err(error);
                }
            };
            Some(format!("{}/{}", target.slug, source.project_slug))
        } else {
            None
        }
    } else {
        None
    };
    let page = match folder_page(
        call,
        &scope,
        &preflight_scope,
        allow_user_doc,
        &folder,
        &folder_info,
        handle.as_deref(),
    )
    .await
    {
        Ok(page) => page,
        Err(error) => {
            commit_post_target_err(call, foreign_space, targeted_project, has_previous, &error);
            return Err(error);
        }
    };
    if let Some(page) = page {
        output["folderPage"] = page;
    }
    Ok(output)
}

fn commit_post_target_err(
    call: &ToolCallContext<'_>,
    foreign_space: bool,
    targeted_project: bool,
    has_previous: bool,
    error: &PortError,
) {
    if foreign_space
        && targeted_project
        && !matches!(error, PortError::Domain(DomainError::ResourceNotFound))
        && !(has_previous
            && matches!(
                error,
                PortError::Domain(DomainError::ValidationFailed { diagnostic })
                    if diagnostic.reason == ValidationReason::CursorStale
            ))
    {
        call.commit_external_read();
    }
}

async fn directory(
    call: &ToolCallContext<'_>,
    target: &ReadTarget,
    scope: &SpaceContext,
    alias_scope: &SpaceContext,
    path: &str,
) -> Result<Option<FolderSnapshot>, PortError> {
    let engine = &call.registry.engine;
    let Some(project) = &target.project else {
        return engine
            .resolve_folder_path(call.refresh_space(scope)?, None, path.to_owned())
            .await;
    };
    let base = Some(project.folder_id.clone());
    let Some(home) = engine
        .resolve_folder_path(call.refresh_space(scope)?, base.clone(), String::new())
        .await?
    else {
        return Ok(None);
    };
    scope.scope().check(&home.history)?;
    if home.reference != *project {
        return Err(invalid(ValidationReason::SourceMismatch));
    }
    if path.is_empty() {
        return Ok(Some(home));
    }
    if let Some(relative) = corpus::strip_folder_prefix(path, &home.path)
        && let Some(folder) = engine
            .resolve_folder_path(call.refresh_space(scope)?, base.clone(), relative)
            .await?
    {
        return Ok(Some(folder));
    }

    // Resolve project-relative paths first so live subfolders inside the
    // selected project are never shadowed by an older Space-relative alias.
    if let Some(folder) = engine
        .resolve_folder_path(call.refresh_space(scope)?, base, path.to_owned())
        .await?
    {
        return Ok(Some(folder));
    }

    // A whole-Space credential can fall back to an older Space-relative alias
    // (e.g. a renamed project's former slug), provided the resolved folder
    // belongs to the selected project and all subsequent reads stay narrowed.
    if alias_scope
        .auth()
        .spaces()
        .get(&project.space_id)
        .is_some_and(|grant| grant.project_root.is_none())
        && let Some(folder) = engine
            .resolve_folder_path(call.refresh_space(alias_scope)?, None, path.to_owned())
            .await?
        && folder.project.as_ref() == Some(&project.folder_id)
    {
        return Ok(Some(folder));
    }
    Ok(None)
}

async fn folder_page(
    call: &mut ToolCallContext<'_>,
    scope: &SpaceContext,
    preflight_scope: &SpaceContext,
    allow_user_doc: bool,
    folder: &FolderSnapshot,
    folder_info: &Value,
    handle: Option<&str>,
) -> Result<Option<Value>, PortError> {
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
        let note = call
            .registry
            .engine
            .get_note_metadata(
                call.refresh_space(preflight_scope)?,
                GetNote {
                    note: id.clone(),
                    revision: None,
                    causal: CausalBasis::Await(Default::default()),
                },
            )
            .await;
        match note {
            Ok(note) => {
                let metadata = &note.metadata;
                if metadata.class() == DocClass::UserDoc {
                    if metadata.reference().note_id != *id
                        || (note.parent.as_ref() != Some(&folder.reference.folder_id)
                            && (note.parent.is_some() || folder.parent.is_some()))
                    {
                        return Err(invalid(ValidationReason::InvalidState));
                    }
                    match corpus::note_metadata(call, scope, metadata).await {
                        Ok(()) => {
                            let mut page = marker("present");
                            page["noteId"] = json!(id);
                            page["versionToken"] = json!(metadata.revision());
                            page["title"] =
                                json!(note.provenance.as_ref().map(|facts| &facts.title));
                            return Ok(Some(page));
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
    if let Some(handle) = handle {
        let facts = match call
            .registry
            .catalog
            .folder(
                call.account().with_preflight_taint(),
                folder.reference.clone(),
            )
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
            Err(error) if corpus::hidden(&error) => return Ok(Some(page)),
            Err(error) => return Err(error),
        };
        let resource = ResourceFacts {
            space: facts.space,
            class: DocClass::UserDoc,
            project: None,
            ancestor_folders: facts.ancestor_folders,
            folder_write_locked: facts.write_locked,
            note: None,
        };
        if scope
            .auth()
            .authorize_direct_write(&resource, &resource)
            .is_ok()
        {
            call.mark_disclosed_write_capability();
            page["createWith"] =
                json!({ "project": handle, "path": folder_info["path"], "folderPage": true });
        }
    }
    Ok(Some(page))
}

fn empty(external: bool) -> Value {
    if external {
        json!({ "items": [], "folders": [], "total": 0 })
    } else {
        json!({ "items": [], "folders": [] })
    }
}
