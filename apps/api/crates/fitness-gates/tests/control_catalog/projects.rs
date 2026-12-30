//! Shared SQLite and PostgreSQL assertions on real catalog reads.
use super::*;
use notarium_canonical::SpaceRecord;
use notarium_core::{
    classes::ClassEgressFence,
    error::ValidationReason,
    model::{FolderRef, Lifecycle, NoteRef},
};

fn id(tag: u8) -> FolderId {
    FolderId::from_bytes([tag; 16])
}

fn folder(
    space: &SpaceRecord,
    tag: u8,
    parent: &FolderId,
    name: &str,
    slug: Option<&str>,
) -> CreateFolderSpec {
    CreateFolderSpec {
        scope: space.scope.clone(),
        active_epoch: space.active_epoch,
        folder_id: id(tag),
        parent: Some(parent.clone()),
        slug: name.into(),
        display_name: name.into(),
        is_project: slug.is_some(),
        project_slug: slug.map(str::to_owned),
        actor: space.owner.clone(),
        timestamp: None,
    }
}

fn pinned(ctx: &SpaceContext, project: &FolderId) -> SpaceContext {
    let grant = SpaceGrant {
        role: SpaceRole::Viewer,
        read_classes: DocClass::all(),
        write_classes: Default::default(),
        project_root: Some(project.clone()),
    };
    let auth = ctx
        .auth()
        .for_pat(std::collections::BTreeMap::from([(
            ctx.scope().space_id.clone(),
            grant,
        )]))
        .unwrap();
    SpaceContext::new(auth, ctx.scope().clone(), budget()).unwrap()
}

fn account(ctx: &SpaceContext) -> AccountContext {
    AccountContext::new(ctx.auth().clone(), budget())
}

#[track_caller]
fn stale<T: std::fmt::Debug>(result: Result<T, PortError>) {
    assert_eq!(
        result.unwrap_err(),
        PortError::Domain(DomainError::validation(ValidationReason::CursorStale))
    );
}

#[track_caller]
fn hidden<T: std::fmt::Debug>(result: Result<T, PortError>) {
    assert_eq!(
        result.unwrap_err(),
        PortError::Domain(DomainError::ResourceNotFound)
    );
}

async fn mark_root(store: &CanonicalStore, space: &SpaceRecord, ctx: &SpaceContext) {
    hidden(store.root_project(ctx.clone()).await);
    let root = store
        .resolve_folder_path(ctx.clone(), None, String::new())
        .await
        .unwrap()
        .unwrap();
    assert!(root.is_root && root.project_meta.is_none() && root.project.is_none());
    let mut request = mutation(
        ctx,
        110,
        MarkProject {
            folder: root.reference.folder_id.clone(),
            project_slug: "home".into(),
            display_name: None,
        },
    );
    request.preconditions.revision = Some(root.revision);
    let marked = store.mark_project(ctx.clone(), request).await.unwrap();
    let info = store.root_project(ctx.clone()).await.unwrap();
    assert!(info.is_root && !info.archived && info.parent_folder_id.is_none());
    assert_eq!(info.revision, marked.value.revision);
    assert_eq!(info.name, space.slug);
    assert_eq!(info.handle(&space.slug), space.slug);
    assert_eq!(info.path, "");
    assert_eq!(
        info.folder,
        store
            .project_by_slug(ctx.clone(), "HOME".into())
            .await
            .unwrap()
            .folder
    );

    let limit = PageLimit::new(20).unwrap();
    let index = store
        .project_bootstrap_snapshot(ctx.clone(), info.folder.clone(), limit)
        .await
        .unwrap();
    assert!(index.folder.project_meta.is_some() && index.folder.is_root);
    assert_eq!(index.folder.name, "/");
    assert_eq!(index.folder.depth, 0);
    assert_eq!(
        index
            .folder
            .project_meta
            .as_ref()
            .map(|meta| meta.slug.as_str()),
        Some("home")
    );
    assert!(
        index
            .children
            .unwrap()
            .items
            .iter()
            .all(|f| f.path != ".abilities")
    );
    let all = store
        .list_child_folders(
            ctx.clone(),
            ChildFoldersRequest::Open {
                at_seq: None,
                folder: None,
                content: ChildFolderContent::All,
                limit,
            },
        )
        .await
        .unwrap();
    assert!(
        all.items
            .iter()
            .any(|f| f.path == ".abilities" && f.project.is_none())
    );

    let expected = all
        .items
        .iter()
        .filter(|folder| folder.path != ".abilities")
        .map(|folder| folder.reference.clone())
        .collect::<Vec<_>>();
    let mut page = store
        .project_bootstrap_snapshot(ctx.clone(), info.folder.clone(), PageLimit::new(1).unwrap())
        .await
        .unwrap()
        .children
        .unwrap();
    assert!(page.next.is_some());
    let mut actual = Vec::new();
    loop {
        actual.extend(page.items.into_iter().map(|folder| folder.reference));
        let Some(cursor) = page.next else { break };
        page = store
            .list_child_folders(
                ctx.clone(),
                ChildFoldersRequest::Continue {
                    cursor,
                    limit: PageLimit::new(2).unwrap(),
                },
            )
            .await
            .unwrap();
    }
    assert_eq!(actual, expected);
    let service = all
        .items
        .iter()
        .find(|folder| folder.path == ".abilities")
        .unwrap();
    hidden(
        store
            .list_child_folders(
                ctx.clone(),
                ChildFoldersRequest::Open {
                    at_seq: None,
                    folder: Some(service.reference.folder_id.clone()),
                    content: ChildFolderContent::Project,
                    limit,
                },
            )
            .await,
    );

    let limited = pinned(ctx, &space.root_folder_id);
    pages(
        store,
        &limited,
        ProjectVisibility::ActiveOnly,
        vec![space.root_folder_id.clone()],
    )
    .await;
    let children = store
        .list_child_folders(
            limited.clone(),
            ChildFoldersRequest::Open {
                at_seq: None,
                folder: None,
                content: ChildFolderContent::All,
                limit,
            },
        )
        .await
        .unwrap();
    assert!(
        children
            .items
            .iter()
            .all(|f| f.project.as_ref() == Some(&space.root_folder_id))
    );
    assert!(
        store
            .resolve_folder_path(limited.clone(), None, ".abilities".into())
            .await
            .unwrap()
            .is_none()
    );
    for source in [
        CatalogDisclosure::Space(space.scope.clone()),
        CatalogDisclosure::SpaceProjects(space.scope.clone()),
    ] {
        hidden(store.disclosure(account(&limited), source.clone()).await);
        let wide = store.disclosure(account(ctx), source).await.unwrap();
        assert!(ClassEgressFence::mcp_metadata(&wide, limited.auth()).is_err());
    }
    for (key, name) in [(111, ".PROJECT-ABILITIES"), (112, ".notarium")] {
        let request = mutation(
            ctx,
            key,
            EnsureFolderPath {
                base: None,
                path: name.into(),
            },
        );
        assert!(
            matches!(store.ensure_folder_path(ctx.clone(), request).await,
            Err(PortError::Domain(DomainError::ValidationFailed { diagnostic }))
            if diagnostic.reason == ValidationReason::InvalidPathComponent)
        );
    }
    assert_eq!(
        store.read_space(&space.space.id).await.unwrap().last_seq,
        index.cut_seq
    );
}

async fn private_paths(
    store: &CanonicalStore,
    space: &SpaceRecord,
    ctx: &SpaceContext,
    docs: &FolderRef,
) {
    let team = pinned(ctx, &id(1));
    let limit = PageLimit::new(1).unwrap();
    // Two ordinary children interleaved with three separate nested projects.
    let first = store
        .list_child_folders(
            team.clone(),
            ChildFoldersRequest::Open {
                at_seq: None,
                folder: Some(id(1)),
                content: ChildFolderContent::All,
                limit,
            },
        )
        .await
        .unwrap();
    assert_eq!(first.items.len(), 1);
    assert_eq!(first.items[0].reference.folder_id, id(31));
    assert_eq!(
        first.next.as_ref().map(|cursor| &cursor.after),
        Some(&id(31))
    );
    let second = store
        .list_child_folders(
            team.clone(),
            ChildFoldersRequest::Continue {
                cursor: first.next.clone().unwrap(),
                limit,
            },
        )
        .await
        .unwrap();
    assert_eq!(second.items.len(), 1);
    assert_eq!(second.items[0].reference.folder_id, id(33));
    assert!(second.next.is_none());
    hidden(store.project(team.clone(), docs.clone()).await);
    assert!(
        store
            .resolve_folder_path(team.clone(), Some(id(1)), "Docs/api".into())
            .await
            .unwrap()
            .is_none()
    );
    let editor = ctx
        .clone()
        .restrict_to_project(&FolderRef {
            space_id: space.space.id.clone(),
            folder_id: id(1),
        })
        .unwrap();
    for (key, path) in [(120, "Docs"), (121, "Docs/api/new")] {
        let request = mutation(
            &editor,
            key,
            EnsureFolderPath {
                base: Some(id(1)),
                path: path.into(),
            },
        );
        hidden(store.ensure_folder_path(editor.clone(), request).await);
    }
    let existing = store
        .ensure_folder_path(
            ctx.clone(),
            mutation(
                ctx,
                122,
                EnsureFolderPath {
                    base: Some(id(1)),
                    path: "Docs/api".into(),
                },
            ),
        )
        .await
        .unwrap();
    assert!(!existing.created);
    assert_eq!(existing.folder.folder_id, id(35));
    assert_eq!(
        store.read_space(&space.space.id).await.unwrap().last_seq,
        first.cut_seq
    );

    let wide_first = store
        .list_child_folders(
            ctx.clone(),
            ChildFoldersRequest::Open {
                at_seq: None,
                folder: Some(id(1)),
                content: ChildFolderContent::All,
                limit,
            },
        )
        .await
        .unwrap();
    let pinned_docs = pinned(ctx, &docs.folder_id);
    let cover_id = NoteId::from_bytes([110; 16]);
    store
        .create_note(
            ctx.clone(),
            mutation(
                ctx,
                113,
                CreateNote {
                    note: cover_id.clone(),
                    parent: Some(docs.folder_id.clone()),
                    slug: "index".into(),
                    class: DocClass::UserDoc,
                    carrier: "# Cover\n".into(),
                    folder_page: true,
                },
            ),
        )
        .await
        .unwrap();
    // Updating a pre-existing hidden nested project (`Docs`) must not leak
    // `CursorStale` to a reader pinned to `Team`, while a Space-wide reader
    // who can see `Docs` must observe `CursorStale`.
    let continued = store
        .list_child_folders(
            team,
            ChildFoldersRequest::Continue {
                cursor: first.next.clone().unwrap(),
                limit,
            },
        )
        .await
        .unwrap();
    assert_eq!(continued.items.len(), 1);
    assert_eq!(continued.items[0].reference.folder_id, id(33));
    stale(
        store
            .list_child_folders(
                ctx.clone(),
                ChildFoldersRequest::Continue {
                    cursor: wide_first.next.unwrap(),
                    limit,
                },
            )
            .await,
    );
    let snapshot = store
        .project_bootstrap_snapshot(pinned_docs.clone(), docs.clone(), limit)
        .await
        .unwrap();
    assert_eq!(snapshot.project.path, "Docs");
    assert_eq!(snapshot.project.parent_folder_id, None);
    assert_eq!(snapshot.folder.path, "Docs");
    assert_eq!(snapshot.folder.parent, None);
    assert_eq!(snapshot.folder.depth, 2);
    assert_eq!(snapshot.folder.ancestor_folders, [id(30)]);
    assert_eq!(
        snapshot.folder.ancestor_revisions,
        [snapshot.project.revision]
    );
    assert_eq!(snapshot.folder.cover_note.as_ref(), Some(&cover_id));
    let cover = snapshot.cover.unwrap().provenance.unwrap();
    assert_eq!(cover.path, "Docs/index.md");
    assert_eq!(cover.project, Some(id(30)));
    let children = snapshot.children.unwrap();
    assert_eq!(snapshot.cut_seq, children.cut_seq);
    let api = &children.items[0];
    assert_eq!(api.path, "Docs/api");
    assert_eq!(api.depth, 3);
    assert_eq!(api.ancestor_folders, [id(35), id(30)]);
    let catalog = store
        .folder(account(&pinned_docs), api.reference.clone())
        .await
        .unwrap();
    assert_eq!(catalog.ancestor_folders, api.ancestor_folders);
    let source = CatalogDisclosure::Folder(docs.clone());
    let wide = store
        .disclosure(account(ctx), source.clone())
        .await
        .unwrap();
    let clipped = store
        .disclosure(account(&pinned_docs), source)
        .await
        .unwrap();
    assert_eq!(wide.current().origin(), clipped.current().origin());
    assert!(ClassEgressFence::mcp_metadata(&wide, pinned_docs.auth()).is_err());
    let text = ClassEgressFence::mcp_metadata(&clipped, pinned_docs.auth()).unwrap();
    let record: serde_json::Value = serde_json::from_str(text).unwrap();
    assert_eq!(record["path"], "Docs");
    assert!(record["parent"].is_null());
    assert!(!text.contains(id(1).as_str()));
    let note = store
        .note(
            account(&pinned_docs),
            NoteRef {
                space_id: space.space.id.clone(),
                note_id: cover_id,
            },
        )
        .await
        .unwrap();
    assert_eq!(note.facts.ancestor_folders, [id(30)]);

    store
        .create_note(
            ctx.clone(),
            mutation(
                ctx,
                114,
                CreateNote {
                    note: NoteId::from_bytes([111; 16]),
                    parent: Some(id(2)),
                    slug: "other".into(),
                    class: DocClass::UserDoc,
                    carrier: "# Other\n".into(),
                    folder_page: false,
                },
            ),
        )
        .await
        .unwrap();
    let through = store.read_space(&space.space.id).await.unwrap().last_seq;
    store
        .check_project_folder_cut(
            ctx.clone(),
            docs.folder_id.clone(),
            snapshot.cut_seq,
            through,
        )
        .await
        .unwrap();
    stale(
        store
            .check_project_folder_cut(
                ctx.clone(),
                docs.folder_id.clone(),
                through,
                snapshot.cut_seq,
            )
            .await,
    );
    let (_, _, changed) = store
        .create_folder(folder(space, 36, &id(2), "Docs", Some("other-docs")))
        .await
        .unwrap();
    stale(
        store
            .check_project_folder_cut(
                ctx.clone(),
                docs.folder_id.clone(),
                snapshot.cut_seq,
                changed,
            )
            .await,
    );
}

async fn pages(
    store: &CanonicalStore,
    ctx: &SpaceContext,
    visibility: ProjectVisibility,
    mut expected: Vec<FolderId>,
) {
    expected.sort();
    let mut next = None;
    for id in expected {
        let page = store
            .projects(
                ctx.clone(),
                visibility,
                ControlPageRequest::new(1, next).unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(page.items.len(), 1);
        assert_eq!(page.items[0].folder.folder_id, id);
        assert!(visibility.includes(page.items[0].archived));
        next = page.continuation;
    }
    assert!(next.is_none());
}

pub(super) async fn exercise(store: &CanonicalStore, space: &SpaceRecord, ctx: &SpaceContext) {
    mark_root(store, space, ctx).await;
    let (docs, _, _) = store
        .create_folder(folder(space, 30, &id(1), "Docs", Some("con")))
        .await
        .unwrap();
    for (tag, name, key) in [
        (31, "Loose", None),
        (32, "Restricted", Some("hidden")),
        (33, "More", None),
        (34, "Last", Some("last")),
    ] {
        store
            .create_folder(folder(space, tag, &id(1), name, key))
            .await
            .unwrap();
    }
    store
        .create_folder(folder(space, 35, &id(30), "api", None))
        .await
        .unwrap();
    private_paths(store, space, ctx, &docs).await;
    let wide = store
        .project_by_slug(ctx.clone(), "CON".into())
        .await
        .unwrap();
    assert_eq!(wide.folder, docs);
    assert_eq!(wide.path, "physical-folder-one/Docs");
    assert_eq!(wide.parent_folder_id, Some(id(1)));
    let mut request = mutation(
        ctx,
        115,
        SetProjectArchived {
            folder: id(30),
            archived: true,
        },
    );
    request.preconditions.revision = Some(wide.revision);
    store
        .set_project_archived(ctx.clone(), request)
        .await
        .unwrap();
    let limited = pinned(ctx, &id(30));
    assert!(
        store
            .project_by_slug(limited.clone(), "con".into())
            .await
            .unwrap()
            .archived
    );
    let empty = store
        .projects(
            limited.clone(),
            ProjectVisibility::ActiveOnly,
            ControlPageRequest::new(1, None).unwrap(),
        )
        .await
        .unwrap();
    assert!(empty.items.is_empty() && empty.continuation.is_none());
    pages(
        store,
        &limited,
        ProjectVisibility::IncludeArchived,
        vec![id(30)],
    )
    .await;
    pages(
        store,
        &pinned(ctx, &id(1)),
        ProjectVisibility::ActiveOnly,
        vec![id(1)],
    )
    .await;
    aliases(store, space, ctx, docs).await;

    // A visible key follows both hidden siblings and the eventless Space root.
    store
        .create_folder(folder(
            space,
            255,
            &space.root_folder_id,
            "End",
            Some("end"),
        ))
        .await
        .unwrap();
    let mut active = vec![
        id(1),
        id(2),
        id(32),
        id(34),
        id(36),
        id(255),
        space.root_folder_id.clone(),
    ];
    pages(store, ctx, ProjectVisibility::ActiveOnly, active.clone()).await;
    active.sort();
    let proof = store
        .disclosure(
            account(ctx),
            CatalogDisclosure::SpaceProjects(space.scope.clone()),
        )
        .await
        .unwrap();
    let text = ClassEgressFence::mcp_metadata(&proof, ctx.auth()).unwrap();
    let catalog: serde_json::Value = serde_json::from_str(text).unwrap();
    let rows = catalog["projects"].as_array().unwrap();
    assert_eq!(rows.len(), active.len());
    for (row, id) in rows.iter().zip(&active) {
        assert_eq!(row["folderId"], id.as_str());
        assert_eq!(row["projectArchived"], false);
        assert_eq!(row["isRoot"], id == &space.root_folder_id);
        if id == &space.root_folder_id {
            assert_eq!(row["name"], space.slug);
        }
    }
    active.push(id(30));
    pages(store, ctx, ProjectVisibility::IncludeArchived, active).await;
    pages(store, ctx, ProjectVisibility::ArchivedOnly, vec![id(30)]).await;
    let first = store
        .projects(
            ctx.clone(),
            ProjectVisibility::IncludeArchived,
            ControlPageRequest::new(1, None).unwrap(),
        )
        .await
        .unwrap();
    stale(
        store
            .projects(
                ctx.clone(),
                ProjectVisibility::ActiveOnly,
                ControlPageRequest::new(1, first.continuation).unwrap(),
            )
            .await,
    );
}

async fn aliases(store: &CanonicalStore, space: &SpaceRecord, ctx: &SpaceContext, docs: FolderRef) {
    let limited = pinned(ctx, &docs.folder_id);
    // Repeated retirements of one handle have one logical target.
    for (key, next) in [(116, "manual"), (117, "con"), (118, "manual")] {
        rename(store, ctx, key, 30, next).await;
    }
    let old = store
        .project_by_slug(limited.clone(), "con".into())
        .await
        .unwrap();
    assert_eq!(old.folder, docs);
    assert_eq!(old.path, "Docs");
    assert!(
        store
            .resolve_folder_path(ctx.clone(), Some(id(1)), "manual".into())
            .await
            .unwrap()
            .is_none()
    );
    let (parent, rev, _) = store
        .create_folder(folder(space, 37, &id(2), "Hidden", None))
        .await
        .unwrap();
    let (holder, _, _) = store
        .create_folder(folder(space, 3, &id(37), "Owner", Some("con")))
        .await
        .unwrap();
    store
        .create_folder(folder(space, 4, &id(37), "Sibling", Some("sibling")))
        .await
        .unwrap();
    assert_eq!(
        store
            .project_by_slug(ctx.clone(), "con".into())
            .await
            .unwrap()
            .folder,
        holder
    );
    hidden(store.project_by_slug(limited.clone(), "con".into()).await);
    // A currently occupied slug cannot fall back to an alias through trash.
    let (trashed, _) = store
        .set_folder_lifecycle(
            &space.scope,
            space.active_epoch,
            &parent.folder_id,
            &rev,
            Lifecycle::Trashed,
            &space.owner,
            None,
        )
        .await
        .unwrap();
    hidden(store.project_by_slug(ctx.clone(), "con".into()).await);
    let trash = store
        .trashed_folder_ancestry(account(&pinned(ctx, &id(3))), holder.clone())
        .await
        .unwrap();
    assert_eq!(trash.ancestors, [id(3)]);
    let (rev, _) = store
        .set_folder_lifecycle(
            &space.scope,
            space.active_epoch,
            &parent.folder_id,
            &trashed,
            Lifecycle::Active,
            &space.owner,
            None,
        )
        .await
        .unwrap();
    rename(store, ctx, 119, 3, "new-owner").await;
    // Ambiguous before authorization, even though only one target is visible.
    hidden(store.project_by_slug(limited.clone(), "con".into()).await);
    store
        .set_folder_lifecycle(
            &space.scope,
            space.active_epoch,
            &parent.folder_id,
            &rev,
            Lifecycle::Trashed,
            &space.owner,
            None,
        )
        .await
        .unwrap();
    assert_eq!(
        store
            .project_by_slug(limited.clone(), "con".into())
            .await
            .unwrap()
            .folder,
        docs
    );
    hidden(store.project_by_slug(ctx.clone(), "new-owner".into()).await);
    let present = store
        .existing_projects(account(ctx), vec![holder, docs.clone(), docs.clone()])
        .await
        .unwrap();
    assert_eq!(present, vec![docs.clone(), docs]);
}

async fn rename(store: &CanonicalStore, ctx: &SpaceContext, key: u8, tag: u8, name: &str) {
    store
        .rename_project(
            ctx.clone(),
            mutation(
                ctx,
                key,
                RenameProject {
                    folder: id(tag),
                    project_slug: Some(name.into()),
                    display_name: None,
                },
            ),
        )
        .await
        .unwrap();
}

pub(super) async fn display_names(
    store: &CanonicalStore,
    control: &ControlService,
    space: &SpaceRecord,
    ctx: &SpaceContext,
) {
    for (key, folder, max_bytes) in [(210, id(1), 4096), (220, space.root_folder_id.clone(), 256)] {
        let reference = FolderRef {
            space_id: space.space.id.clone(),
            folder_id: folder.clone(),
        };
        let before = store.project(ctx.clone(), reference.clone()).await.unwrap();
        // Unicode names are bounded by encoded bytes, independently of the slug.
        let name = "🗂".repeat(max_bytes / 4);
        let mut request = mutation(
            ctx,
            key,
            RenameProject {
                folder: folder.clone(),
                project_slug: None,
                display_name: Some(name.clone()),
            },
        );
        request.preconditions.revision = Some(before.revision);
        let committed = store.rename_project(ctx.clone(), request).await.unwrap();
        let current = store.project(ctx.clone(), reference.clone()).await.unwrap();
        assert_eq!(current.name, name);
        assert_eq!(current.path, before.path);
        assert_eq!(current.project_slug, before.project_slug);
        assert_eq!(current.revision, committed.value().revision);
        let listed = control
            .list_projects(
                account(ctx),
                ProjectVisibility::IncludeArchived,
                ControlPageRequest::new(100, None).unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(
            listed
                .items
                .iter()
                .find(|p| p.folder == reference)
                .unwrap()
                .name,
            name
        );
        let seq = store.read_space(&space.space.id).await.unwrap().last_seq;
        for (invalid, reason) in [
            (format!("{name}x"), ValidationReason::InvalidRange),
            ("x".repeat(max_bytes + 1), ValidationReason::InvalidRange),
            (" \t ".into(), ValidationReason::InvalidPathComponent),
        ] {
            let mut request = mutation(
                ctx,
                key + 1,
                RenameProject {
                    folder: folder.clone(),
                    project_slug: None,
                    display_name: Some(invalid),
                },
            );
            request.preconditions.revision = Some(current.revision.clone());
            assert_eq!(
                store
                    .rename_project(ctx.clone(), request)
                    .await
                    .unwrap_err(),
                PortError::Domain(DomainError::validation(reason))
            );
            let unchanged = store.project(ctx.clone(), reference.clone()).await.unwrap();
            assert_eq!(unchanged.name, name);
            assert_eq!(unchanged.revision, current.revision);
            assert_eq!(
                store.read_space(&space.space.id).await.unwrap().last_seq,
                seq
            );
        }
    }
    for project_slug in [None, Some("named")] {
        let mut spec = folder(space, 240, &space.root_folder_id, "Named", project_slug);
        spec.display_name = "x".repeat(4097);
        let seq = store.read_space(&space.space.id).await.unwrap().last_seq;
        assert_eq!(
            store.create_folder(spec).await.unwrap_err(),
            PortError::Domain(DomainError::validation(ValidationReason::InvalidRange))
        );
        assert_eq!(
            store.read_space(&space.space.id).await.unwrap().last_seq,
            seq
        );
    }

    // Following an inner project cursor after losing access to that Space must
    // fail with CursorStale rather than silently resetting inner=None and jumping Spaces.
    let first_page = control
        .list_projects(
            account(ctx),
            ProjectVisibility::IncludeArchived,
            ControlPageRequest::new(1, None).unwrap(),
        )
        .await
        .unwrap();
    let cursor = first_page
        .continuation
        .expect("space with multiple projects must return an inner cursor");
    let no_space_auth = ctx
        .auth()
        .restrict_to_spaces(&std::collections::BTreeSet::new());
    let stale_err = control
        .list_projects(
            AccountContext::new(no_space_auth, ctx.budget.clone()),
            ProjectVisibility::IncludeArchived,
            ControlPageRequest::new(1, Some(cursor)).unwrap(),
        )
        .await
        .unwrap_err();
    assert_eq!(
        stale_err,
        PortError::Domain(DomainError::validation(ValidationReason::CursorStale))
    );

    // Preserving `cursor.scope == scope` while a Shared Space becomes hidden (Archived)
    // between pages must fail `CursorStale` when `inner` is `Some(_)`, and skip the
    // hidden Space cleanly when `inner` is `None`.
    let owner = ctx.auth().principal().clone();
    let s_a = SpaceId::from_bytes([0xfd; 16]);
    let s_b = SpaceId::from_bytes([0xfe; 16]);
    let s_c = SpaceId::from_bytes([0xff; 16]);
    for (idx, (sid, name)) in [
        (s_a.clone(), "Cursor Hidden A"),
        (s_b.clone(), "Cursor Hidden B"),
        (s_c.clone(), "Cursor Hidden C"),
    ]
    .into_iter()
    .enumerate()
    {
        let current_acc = AccountContext::new(
            control
                .trusted_none(
                    PerimeterAttestation::attest_checked()
                        .with_human_management()
                        .with_ability_write(),
                    budget(),
                )
                .await
                .unwrap(),
            budget(),
        );
        let rev = control
            .account(current_acc.clone(), owner.clone())
            .await
            .unwrap()
            .revision;
        control
            .create_space(
                current_acc,
                AccountMutation {
                    identity: support::command(&owner, &owner, 245 + idx as u8, rev),
                    input: CreateSpace {
                        id: sid,
                        kind: SpaceKind::Shared,
                        name: name.into(),
                    },
                },
            )
            .await
            .unwrap();
    }
    let rec_a = store.read_space(&s_a).await.unwrap();
    let rec_b = store.read_space(&s_b).await.unwrap();
    let rec_c = store.read_space(&s_c).await.unwrap();
    store
        .create_folder(folder(&rec_a, 241, &rec_a.root_folder_id, "PA", Some("pa")))
        .await
        .unwrap();
    store
        .create_folder(folder(
            &rec_b,
            242,
            &rec_b.root_folder_id,
            "PB1",
            Some("pb1"),
        ))
        .await
        .unwrap();
    store
        .create_folder(folder(
            &rec_b,
            243,
            &rec_b.root_folder_id,
            "PB2",
            Some("pb2"),
        ))
        .await
        .unwrap();
    let (pc_ref, _, _) = store
        .create_folder(folder(&rec_c, 244, &rec_c.root_folder_id, "PC", Some("pc")))
        .await
        .unwrap();

    let three_spaces_auth = control
        .trusted_none(
            PerimeterAttestation::attest_checked()
                .with_human_management()
                .with_ability_write(),
            budget(),
        )
        .await
        .unwrap()
        .restrict_to_spaces(&std::collections::BTreeSet::from([
            s_a.clone(),
            s_b.clone(),
            s_c.clone(),
        ]));
    let three_acc = || AccountContext::new(three_spaces_auth.clone(), budget());

    let p1 = control
        .list_projects(
            three_acc(),
            ProjectVisibility::IncludeArchived,
            ControlPageRequest::new(1, None).unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(p1.items.len(), 1);
    assert_eq!(p1.items[0].folder.space_id, s_a);
    let cursor_b_none = p1
        .continuation
        .expect("finishing space A must emit cursor to space B with inner=None");
    let p2 = control
        .list_projects(
            three_acc(),
            ProjectVisibility::IncludeArchived,
            ControlPageRequest::new(1, Some(cursor_b_none.clone())).unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(p2.items.len(), 1);
    assert_eq!(p2.items[0].folder.space_id, s_b);
    let cursor_b_inner = p2
        .continuation
        .expect("mid-way through space B must emit cursor with inner=Some");

    // Archive space B in canonical while keeping `three_spaces_auth` (and `cursor.scope`) identical.
    store
        .change_lifecycle(
            budget(),
            support::command(&owner, &owner, 249, ControlRevision::new(1).unwrap()),
            rec_b.scope.clone(),
            SpaceLifecycle::Archived,
        )
        .await
        .unwrap();

    // `inner: Some(_)` against a hidden Space with matching `cursor.scope` must return CursorStale.
    stale(
        control
            .list_projects(
                three_acc(),
                ProjectVisibility::IncludeArchived,
                ControlPageRequest::new(1, Some(cursor_b_inner)).unwrap(),
            )
            .await,
    );

    // `inner: None` against a hidden Space with matching `cursor.scope` must skip space B cleanly
    // and deliver space C's project.
    let p3 = control
        .list_projects(
            three_acc(),
            ProjectVisibility::IncludeArchived,
            ControlPageRequest::new(10, Some(cursor_b_none)).unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(p3.items.len(), 1);
    assert_eq!(p3.items[0].folder, pc_ref);
    assert!(p3.continuation.is_none());
}
