//! Project scope at the structural cut and at delivery, on both SQL backends.

use super::*;
use notarium_core::{
    model::{DenseNodeSet, FolderRef, LifecycleMask},
    ports::{GraphNodeId, GraphQuery, GraphTier, MarkProject, MoveFolder, NoteQuery, NoteReadPort},
    query::SortSpec,
    receipt::ReceiptSet,
};

const COVER: &str = "---\ntags: [cover-only]\n---\n# Loose";

fn all() -> FieldFilterAstV1 {
    FieldFilterAstV1 {
        version: 1,
        predicate: Predicate::All(Vec::new()),
    }
}

fn listing(folder: &FolderId) -> NoteQuery {
    NoteQuery {
        folder: Some(folder.clone()),
        recursive: true,
        classes: DocClass::all(),
        tag: None,
        lifecycle: LifecycleMask::Active,
        filter: all(),
        sort: SortSpec::default(),
        limit: PageLimit::new(10).unwrap(),
    }
}

async fn lens(
    engine: &ProjectionEngine,
    ctx: &SpaceContext,
    project: &FolderId,
) -> BTreeSet<NoteId> {
    let result = engine
        .query_graph(
            ctx.clone(),
            GraphQuery {
                tier: GraphTier::Lens {
                    cluster: None,
                    project: Some(project.clone()),
                    tags: Vec::new(),
                },
                filter: all(),
                causal: None,
            },
        )
        .await
        .unwrap();
    assert!(!result.truncated);
    result
        .nodes
        .into_iter()
        .map(|node| match node.id {
            GraphNodeId::Note(note) => note,
            GraphNodeId::Cluster(_) => panic!("a project lens returned a cluster"),
        })
        .collect()
}

pub(super) async fn exercise(store: &CanonicalStore, runtime: &ProjectorRuntime) {
    Box::pin(hydration_during_project_move(store, runtime)).await;
    Box::pin(folder_page_during_move(store, runtime)).await;
    Box::pin(rank_and_view_revisions(store, runtime)).await;
    Box::pin(lagging_cut_moved_ancestor(store, runtime)).await;
    Box::pin(recursive_project_trash_listing_preserves_trashed_covers(
        store, runtime,
    ))
    .await;
    Box::pin(lagged_read_survives_revision_journal_gap_and_enforces_origins(store, runtime)).await;
    Box::pin(project_listings(store, runtime)).await;
}

async fn hydration_during_project_move(store: &CanonicalStore, runtime: &ProjectorRuntime) {
    let (scope, owner) = open_space(store).await;
    let team = folder(store, &owner, None, "team", true).await.unwrap();
    let other = folder(store, &owner, None, "other", true).await.unwrap();
    let reader = project_pat(&owner, &team);
    let first = create_note(store, &owner, Some(team.clone()), "first", "# First".into()).await;
    let second = create_note(store, &owner, Some(team), "second", "# Second".into()).await;
    let engine = runtime.engine();
    for move_out in [true, false] {
        sync(store, runtime, &scope).await;
        let snapshot = engine
            .acquire_snapshot(reader.clone(), causal())
            .await
            .unwrap();
        // A head change between the two fast pages forces canonical fallback.
        let mut ids = vec![second.note.clone(); 201];
        if move_out {
            ids[0] = first.note.clone();
        }
        let mut pause = engine.pause_after_read_payload_for_test(&scope).unwrap();
        let hydrate = engine.hydrate(reader.clone(), snapshot.cut().clone(), ids);
        let (result, ()) = tokio::join!(hydrate, async {
            tokio::time::timeout(
                Duration::from_secs(5),
                pause.reached_feed_boundary_for_test(),
            )
            .await
            .unwrap()
            .unwrap();
            if move_out {
                let mut request = mutation(
                    &owner,
                    MoveNote {
                        note: first.note.clone(),
                        parent: Some(other.clone()),
                        slug: "first".into(),
                    },
                );
                request.preconditions.revision = Some(first.revision.clone());
                store.move_note(owner.clone(), request).await.unwrap();
            } else {
                rename(store, &owner, &second, "renamed").await;
            }
            pause.resume_for_test().await.unwrap();
        });
        if move_out {
            let cards = result.unwrap();
            assert_eq!(cards.len(), 201);
            assert!(cards[0].is_none());
            assert!(cards[1..].iter().all(Option::is_some));
        } else {
            assert_eq!(
                result.unwrap_err(),
                PortError::Domain(DomainError::validation(ValidationReason::CursorStale))
            );
        }
    }
}

async fn project_listings(store: &CanonicalStore, runtime: &ProjectorRuntime) {
    let (scope, owner) = open_space(store).await;
    let root_folder = store
        .resolve_folder_path(owner.clone(), None, String::new())
        .await
        .unwrap()
        .unwrap();
    let root = root_folder.reference.folder_id;
    let mut mark = mutation(
        &owner,
        MarkProject {
            folder: root.clone(),
            project_slug: "root-project".into(),
            display_name: None,
        },
    );
    mark.preconditions.revision = Some(root_folder.revision);

    let abilities = folder(store, &owner, None, ".abilities", false)
        .await
        .unwrap();
    let team = folder(store, &owner, None, "team", true).await.unwrap();
    let loose = folder(store, &owner, Some(team.clone()), "loose", false)
        .await
        .unwrap();
    let docs = folder(store, &owner, Some(team.clone()), "docs", true)
        .await
        .unwrap();
    let api = folder(store, &owner, Some(docs.clone()), "api", false)
        .await
        .unwrap();
    let ordinary = create_note(store, &owner, None, "before-mark", "# Ordinary".into()).await;
    let root_note = ordinary.note.clone();
    let team_note = create_note(store, &owner, Some(team.clone()), "news", "# News".into())
        .await
        .note;
    let nested = create_note(store, &owner, Some(api.clone()), "plan", "# Plan".into()).await;
    let nested_note = nested.note;
    let service = create_note(
        store,
        &owner,
        Some(abilities.clone()),
        "system",
        "# System".into(),
    )
    .await
    .note;
    let profile = super::super::note(
        store,
        &owner,
        "profile",
        DocClass::Profile,
        "# Profile".into(),
    )
    .await
    .note;
    let memory = super::super::note(
        store,
        &owner,
        "memory-private",
        DocClass::AgentMemory,
        "# Private".into(),
    )
    .await
    .note;
    let cover = store
        .create_note(
            owner.clone(),
            mutation(
                &owner,
                CreateNote {
                    note: NoteId::from_bytes(random_bytes()),
                    parent: Some(loose.clone()),
                    slug: "index".into(),
                    class: DocClass::UserDoc,
                    carrier: COVER.into(),
                    folder_page: true,
                },
            ),
        )
        .await
        .unwrap()
        .value;
    sync(store, runtime, &scope).await;
    let engine = runtime.engine();
    let reader = engine.note_reads();
    {
        let _hold = engine.pause_before_projection_for_test(&scope, 1).unwrap();
        let edited = rename(store, &owner, &ordinary, "ordinary").await;
        let mark = store.mark_project(owner.clone(), mark).await.unwrap();
        let mut query = listing(&root);
        query.classes = [DocClass::UserDoc].into();
        let watermarks = notarium_core::receipt::AwaitWatermarks::from_receipts([mark.receipt]);
        let page = reader
            .list_notes(
                owner.clone(),
                ReadRequest::Open {
                    query: query.clone(),
                    causal: CausalBasis::Await(watermarks),
                },
            )
            .await
            .unwrap();
        assert!(page.children.incomplete);
        assert_eq!(page.total, 3);
        assert_eq!(page.children.items.len(), 3);
        // The published partition is still ordinary, outside any project.
        let exact = reader
            .list_notes(
                owner.clone(),
                ReadRequest::Open {
                    query,
                    causal: CausalBasis::Exact(ReceiptSet::new(vec![edited.receipt]).unwrap()),
                },
            )
            .await
            .unwrap();
        assert_eq!(exact.total, 3);
        assert!(
            exact
                .children
                .items
                .iter()
                .any(|row| row.path == "ordinary.md")
        );
    }
    sync(store, runtime, &scope).await;
    let team_pat = project_pat(&owner, &team);
    let docs_pat = project_pat(&owner, &docs);
    let root_pat = project_pat(&owner, &root);
    // A project selection can span nested projects. A grant cannot.
    assert_eq!(
        lens(&engine, &owner, &root).await,
        BTreeSet::from([
            root_note.clone(),
            team_note.clone(),
            nested_note.clone(),
            cover.note.clone()
        ])
    );
    assert_eq!(
        lens(&engine, &root_pat, &root).await,
        BTreeSet::from([root_note.clone()])
    );
    assert_eq!(
        lens(&engine, &team_pat, &team).await,
        BTreeSet::from([team_note.clone(), cover.note.clone()])
    );
    let wide = engine
        .acquire_snapshot(owner.clone(), causal())
        .await
        .unwrap();
    let DenseNodeSet::PortableRoaring { generation, bytes } =
        wide.filter_note_set(&all(), true).await.unwrap().unwrap()
    else {
        panic!("project-filtered structural sets must remain compressed")
    };
    let mask = croaring::Bitmap::try_deserialize::<croaring::Portable>(&bytes).unwrap();
    for (id, included) in [
        (&root_note, true),
        (&nested_note, true),
        (&service, false),
        (&profile, false),
        (&memory, false),
    ] {
        assert_eq!(
            mask.contains(wide.lookup(id).unwrap().unwrap().index(generation).unwrap()),
            included
        );
    }
    let root_cut = engine.acquire_snapshot(root_pat, causal()).await.unwrap();
    assert_eq!(
        root_cut.folder_descendants(&root).await.unwrap(),
        std::slice::from_ref(&root)
    );
    assert!(matches!(
        root_cut.folder_descendants(&abilities).await,
        Err(PortError::Domain(DomainError::ResourceNotFound))
    ));
    let team_cut = engine
        .acquire_snapshot(team_pat.clone(), causal())
        .await
        .unwrap();
    let docs_cut = engine
        .acquire_snapshot(docs_pat.clone(), causal())
        .await
        .unwrap();
    let team_folders = vec![team.clone(), loose.clone()];
    assert_eq!(
        team_cut.folder_descendants(&team).await.unwrap(),
        team_folders
    );
    assert_eq!(
        docs_cut.folder_descendants(&docs).await.unwrap(),
        [docs.clone(), api.clone()]
    );
    assert_eq!(team_cut.lookup(&nested_note).unwrap(), None);
    let cards = engine
        .hydrate(
            docs_pat.clone(),
            docs_cut.cut().clone(),
            vec![nested_note.clone(), team_note.clone()],
        )
        .await
        .unwrap();
    assert_eq!(cards[0].as_ref().unwrap().path, "docs/api/plan.md");
    assert!(cards[1].is_none());
    for (actor, project, paths) in [
        (&owner, &team, vec!["team/docs/api/plan.md", "team/news.md"]),
        (&team_pat, &team, vec!["team/news.md"]),
        (&docs_pat, &docs, vec!["docs/api/plan.md"]),
    ] {
        let response = reader
            .list_notes(
                actor.clone(),
                ReadRequest::Open {
                    query: listing(project),
                    causal: causal(),
                },
            )
            .await
            .unwrap();
        let mut actual: Vec<_> = response
            .children
            .items
            .iter()
            .map(|row| row.path.as_str())
            .collect();
        actual.sort_unstable();
        assert_eq!(response.total, paths.len() as u64);
        assert_eq!(actual, paths);
    }

    let project = FolderRef {
        space_id: scope.space_id.clone(),
        folder_id: root,
    };
    let bootstrap = reader
        .project_bootstrap_snapshot(owner.clone(), project.clone(), PageLimit::new(10).unwrap())
        .await
        .unwrap();
    create_note(
        store,
        &owner,
        Some(loose.clone()),
        "update",
        "# Update".into(),
    )
    .await;
    sync(store, runtime, &scope).await;
    // An ordinary note write between the two calls leaves the folder cut valid.
    let counts = reader
        .project_note_counts(
            owner.clone(),
            project.clone(),
            causal(),
            Some(bootstrap.cut_seq),
        )
        .await
        .unwrap();
    assert_eq!(counts.counts, BTreeMap::from([(DocClass::UserDoc, 4)]));
    assert!(counts.known_categories.is_empty());
    assert!(counts.known_tags.is_empty());
    {
        let _hold = engine.pause_before_projection_for_test(&scope, 1).unwrap();
        let body = notarium_syntax::frontmatter::analyze(COVER, DocClass::UserDoc)
            .unwrap()
            .carrier
            .body;
        let mut edit = mutation(
            &owner,
            EditNote {
                note: cover.note,
                plan: notarium_syntax::patch::plan(
                    COVER,
                    body,
                    vec![(CarrierEditOrigin::Body, body, "# Edited cover".into())],
                )
                .unwrap(),
            },
        );
        edit.preconditions.revision = Some(cover.revision);
        let mut receipts = vec![store.edit_note(owner.clone(), edit).await.unwrap().receipt];
        for (slug, class) in [
            ("memory-service", DocClass::AgentMemory),
            ("new", DocClass::UserDoc),
        ] {
            let created = store
                .create_note(
                    owner.clone(),
                    mutation(
                        &owner,
                        CreateNote {
                            note: NoteId::from_bytes(random_bytes()),
                            parent: None,
                            slug: slug.into(),
                            class,
                            carrier: format!("# {slug}"),
                            folder_page: false,
                        },
                    ),
                )
                .await
                .unwrap();
            receipts.push(created.receipt);
        }
        let pending = reader
            .list_notes(
                owner.clone(),
                ReadRequest::Open {
                    query: listing(&project.folder_id),
                    causal: CausalBasis::Exact(ReceiptSet::new(receipts).unwrap()),
                },
            )
            .await
            .unwrap();
        let paths: BTreeSet<_> = pending
            .children
            .items
            .iter()
            .map(|row| row.path.as_str())
            .collect();
        assert_eq!(pending.total, 5);
        assert_eq!(
            paths,
            BTreeSet::from([
                "ordinary.md",
                "new.md",
                "team/news.md",
                "team/loose/update.md",
                "team/docs/api/plan.md",
            ])
        );
    }
    sync(store, runtime, &scope).await;
    let page = store
        .create_note(
            owner.clone(),
            mutation(
                &owner,
                CreateNote {
                    note: NoteId::from_bytes(random_bytes()),
                    parent: None,
                    slug: "index".into(),
                    class: DocClass::UserDoc,
                    carrier: COVER.into(),
                    folder_page: true,
                },
            ),
        )
        .await
        .unwrap()
        .value;
    sync(store, runtime, &scope).await;
    let snapshot = reader
        .project_bootstrap_snapshot(owner.clone(), project.clone(), PageLimit::new(10).unwrap())
        .await
        .unwrap();
    assert!(snapshot.cover.is_some());
    let body = notarium_syntax::frontmatter::analyze(COVER, DocClass::UserDoc)
        .unwrap()
        .carrier
        .body;
    let mut edit = mutation(
        &owner,
        EditNote {
            note: page.note,
            plan: notarium_syntax::patch::plan(
                COVER,
                body,
                vec![(CarrierEditOrigin::Body, body, "# A new title".into())],
            )
            .unwrap(),
        },
    );
    edit.preconditions.revision = Some(page.revision);
    store.edit_note(owner.clone(), edit).await.unwrap();
    create_note(store, &owner, None, "after-cover", "# After cover".into()).await;
    sync(store, runtime, &scope).await;
    // The cover ID did not change, but its previous title must not be
    // mixed with a newer count. No folder event is needed for either edit.
    assert!(matches!(
        reader.project_note_counts(owner.clone(),project.clone(),causal(),Some(snapshot.cut_seq)).await,
        Err(PortError::Domain(DomainError::ValidationFailed { diagnostic }))
            if diagnostic.reason==ValidationReason::CursorStale
    ));
    let before_move = store.read_space(&scope.space_id).await.unwrap().last_seq;
    let api_head = store
        .resolve_folder_path(owner.clone(), Some(api.clone()), String::new())
        .await
        .unwrap()
        .unwrap();
    let mut movement = mutation(
        &owner,
        MoveFolder {
            folder: api.clone(),
            new_parent: Some(team.clone()),
        },
    );
    movement.preconditions.revision = Some(api_head.revision);
    store.move_folder(owner.clone(), movement).await.unwrap();
    sync(store, runtime, &scope).await;
    assert!(matches!(
        reader.project_note_counts(owner.clone(), project, causal(), Some(before_move)).await,
        Err(PortError::Domain(DomainError::ValidationFailed { diagnostic }))
            if diagnostic.reason == ValidationReason::CursorStale
    ));
    // The old cut cannot reveal a newly acquired branch, and current access
    // revokes that branch even on the cut where it belonged to Docs.
    assert_eq!(
        team_cut.folder_descendants(&team).await.unwrap(),
        team_folders
    );
    assert_eq!(docs_cut.folder_descendants(&docs).await.unwrap(), [docs]);
    assert!(matches!(
        team_cut.folder_subtree_set(&api).await,
        Err(PortError::Domain(DomainError::ResourceNotFound))
    ));
    assert!(matches!(
        docs_cut.folder_subtree_set(&api).await,
        Err(PortError::Domain(DomainError::ResourceNotFound))
    ));
    let current = engine
        .acquire_snapshot(team_pat.clone(), causal())
        .await
        .unwrap();
    assert!(
        current
            .folder_descendants(&team)
            .await
            .unwrap()
            .contains(&api)
    );
    assert!(current.lookup(&nested_note).unwrap().is_some());
    {
        let _hold = engine.pause_before_projection_for_test(&scope, 1).unwrap();
        let mut rename = mutation(
            &owner,
            notarium_core::ports::RenameNote {
                note: nested_note.clone(),
                slug: "revised".into(),
                title: None,
                plan: None,
            },
        );
        rename.preconditions.revision = Some(nested.revision);
        store.rename_note(owner.clone(), rename).await.unwrap();
        // The published cut still shows the moved folder, but the selected
        // revision was written in Docs and is no longer the current head.
        assert!(current.lookup(&nested_note).unwrap().is_none());
        let cards = engine
            .hydrate(
                team_pat.clone(),
                current.cut().clone(),
                vec![nested_note.clone()],
            )
            .await
            .unwrap();
        assert!(cards[0].is_none());
        let rows = reader
            .list_notes(
                team_pat.clone(),
                ReadRequest::Open {
                    query: listing(&team),
                    causal: causal(),
                },
            )
            .await
            .unwrap();
        assert_eq!(rows.total, 2);
        assert!(
            rows.children
                .items
                .iter()
                .all(|row| row.document.reference().note_id != nested_note)
        );
        let broad = reader
            .list_notes(
                owner.clone(),
                ReadRequest::Open {
                    query: listing(&team),
                    causal: causal(),
                },
            )
            .await
            .unwrap();
        let old = broad
            .children
            .items
            .iter()
            .find(|row| row.document.reference().note_id == nested_note)
            .unwrap();
        assert!(old.document.provenance().can_view(team_pat.auth()).is_err());
    }
    sync(store, runtime, &scope).await;
    assert!(
        engine
            .acquire_snapshot(team_pat, causal())
            .await
            .unwrap()
            .lookup(&nested_note)
            .unwrap()
            .is_some()
    );
}

async fn rename(
    store: &CanonicalStore,
    owner: &SpaceContext,
    note: &NoteRevision,
    slug: &str,
) -> notarium_core::ports::Committed<NoteRevision> {
    let mut request = mutation(
        owner,
        notarium_core::ports::RenameNote {
            note: note.note.clone(),
            slug: slug.into(),
            title: None,
            plan: None,
        },
    );
    request.preconditions.revision = Some(note.revision.clone());
    store.rename_note(owner.clone(), request).await.unwrap()
}

async fn folder_page_during_move(store: &CanonicalStore, runtime: &ProjectorRuntime) {
    let (scope, owner) = open_space(store).await;
    let team = folder(store, &owner, None, "team", true).await.unwrap();
    let docs = folder(store, &owner, None, "docs", true).await.unwrap();
    let api = folder(store, &owner, Some(docs.clone()), "api", false)
        .await
        .unwrap();
    let cover = store
        .create_note(
            owner.clone(),
            mutation(
                &owner,
                CreateNote {
                    note: NoteId::from_bytes(random_bytes()),
                    parent: Some(api.clone()),
                    slug: "index".into(),
                    class: DocClass::UserDoc,
                    carrier: COVER.into(),
                    folder_page: true,
                },
            ),
        )
        .await
        .unwrap()
        .value;
    let child = create_note(store, &owner, Some(api.clone()), "plan", "# Plan".into()).await;
    let (old_path, _) = create_view(
        store,
        &owner,
        &team,
        "old-path",
        "table",
        "{scope: folder, folder: /docs/api}",
        "",
    )
    .await;
    sync(store, runtime, &scope).await;
    let engine = runtime.engine();
    let pause = engine.pause_before_projection_for_test(&scope, 1).unwrap();
    let mut movement = mutation(
        &owner,
        MoveFolder {
            folder: api.clone(),
            new_parent: Some(team.clone()),
        },
    );
    movement.preconditions.revision = Some(
        store
            .resolve_folder_path(owner.clone(), Some(api.clone()), String::new())
            .await
            .unwrap()
            .unwrap()
            .revision,
    );
    let moved = store.move_folder(owner.clone(), movement).await.unwrap();
    let reader = engine.note_reads();
    let list = |ctx| {
        reader.list_notes(
            ctx,
            ReadRequest::Open {
                query: listing(&api),
                causal: causal(),
            },
        )
    };
    let broad = list(owner.clone()).await.unwrap();
    assert_eq!(broad.children.items[0].path, "docs/api/plan.md");
    let page = broad.page.unwrap();
    let provenance = page.provenance.unwrap();
    let pat = project_pat(&owner, &team);
    assert!(matches!(
        query(&engine, pat.clone(), old_path).await,
        Err(PortError::Domain(DomainError::ResourceNotFound))
    ));
    let narrow = list(pat.clone()).await.unwrap();
    assert!(narrow.children.items.is_empty());
    assert_eq!(provenance.path, "docs/api/index.md");
    assert_eq!(provenance.project, Some(docs));
    assert!(provenance.folder_page);
    assert!(page.document.metadata().can_view(pat.auth()).is_err());
    assert!(narrow.page.is_none());
    drop(pause);
    sync(store, runtime, &scope).await;
    assert_eq!(
        list(pat.clone())
            .await
            .unwrap()
            .page
            .unwrap()
            .provenance
            .unwrap()
            .path,
        "team/api/index.md"
    );

    // A coalesced journal window can include writes already in the cut.
    // Only a different head requires access to the original project.
    let projection = super::super::projection_context();
    let origins = || {
        store.read_projection_revision_origins(
            &projection,
            &scope,
            moved.receipt().unwrap().seq(),
            vec![child.note.clone()],
        )
    };
    assert!(origins().await.unwrap().is_empty());
    let mut pause = engine.pause_before_projection_for_test(&scope, 1).unwrap();
    rename(store, &owner, &child, "revised").await;
    tokio::time::timeout(Duration::from_secs(5), pause.reached())
        .await
        .unwrap()
        .unwrap();
    assert!(origins().await.unwrap().contains_key(&child.revision));
    // The edit to an unrelated child cannot affect the cover's outgoing links.
    store.reset_projection_read_metrics_for_test();
    let links = engine
        .note_links(
            owner,
            &cover.note,
            notarium_core::ports::NoteLinkDirection::Outgoing,
            None,
            PageLimit::new(1).unwrap(),
        )
        .await
        .unwrap();
    assert!(links.links.is_empty());
    assert_eq!(store.projection_read_metrics_for_test().transactions, 0);
}

async fn rank_and_view_revisions(store: &CanonicalStore, runtime: &ProjectorRuntime) {
    use notarium_core::ports::{NoteLinkDirection, RankNeighbor};
    let (scope, owner) = open_space(store).await;
    let team = folder(store, &owner, None, "team", true).await.unwrap();
    let docs = folder(store, &owner, None, "docs", true).await.unwrap();
    let api = folder(store, &owner, Some(docs), "api", false)
        .await
        .unwrap();
    let (view, definition) = create_view(
        store,
        &owner,
        &api,
        "board",
        "board",
        "{scope: project}",
        "group_by: status\nfilter: {exists: status}\n",
    )
    .await;
    let other = create_note(
        store,
        &owner,
        Some(team.clone()),
        "news",
        "---\nstatus: todo\n---\n# News".into(),
    )
    .await;
    let card = create_note(
        store,
        &owner,
        Some(api.clone()),
        "plan",
        format!("---\nstatus: todo\n---\n# Plan\n[[{}]]", other.note),
    )
    .await;
    let mut movement = mutation(
        &owner,
        MoveFolder {
            folder: api.clone(),
            new_parent: Some(team.clone()),
        },
    );
    movement.preconditions.revision = Some(
        store
            .resolve_folder_path(owner.clone(), Some(api), String::new())
            .await
            .unwrap()
            .unwrap()
            .revision,
    );
    store.move_folder(owner.clone(), movement).await.unwrap();
    sync(store, runtime, &scope).await;
    let engine = runtime.engine();
    let reader = engine.note_reads();
    let pat = project_pat(&owner, &team);
    let open = |causal| ReadRequest::Open {
        query: ViewQuery {
            view: view.clone(),
            filter: all(),
            sort: None,
            group_by: None,
            limit: PageLimit::new(1).unwrap(),
        },
        causal,
    };
    let limit = PageLimit::new(5).unwrap();
    let incoming = || {
        engine.note_links(
            pat.clone(),
            &other.note,
            NoteLinkDirection::Incoming,
            None,
            limit,
        )
    };
    assert_eq!(incoming().await.unwrap().links.len(), 1);
    let _hold = engine.pause_before_projection_for_test(&scope, 1).unwrap();
    let ranked = store
        .move_board_card(
            owner.clone(),
            mutation(
                &owner,
                MoveBoardCard {
                    view: view.clone(),
                    note: card.note.clone(),
                    group: group("todo"),
                    before: Some(RankNeighbor {
                        note: other.note.clone(),
                        expected_rank: RankExpectation::Absent,
                    }),
                    after: None,
                    fields: BTreeMap::new(),
                    expected_note: card.revision.clone(),
                    expected_view: definition.revision.clone(),
                    expected_rank: RankExpectation::Absent,
                },
            ),
        )
        .await
        .unwrap();
    let exact = CausalBasis::Exact(ReceiptSet::new(vec![ranked.receipt]).unwrap());
    // Changing only the rank leaves the card current in Team.
    let list = |causal| {
        reader.list_notes(
            pat.clone(),
            ReadRequest::Open {
                query: listing(&team),
                causal,
            },
        )
    };
    assert_eq!(list(causal()).await.unwrap().total, 3);
    assert_eq!(list(exact.clone()).await.unwrap().total, 3);
    assert!(
        engine
            .acquire_snapshot(pat.clone(), causal())
            .await
            .unwrap()
            .lookup(&card.note)
            .unwrap()
            .is_some()
    );
    let first = engine
        .query_view(pat.clone(), open(exact.clone()))
        .await
        .unwrap();
    let cursor = first.rows.next.unwrap();
    rename(store, &owner, &card, "revised").await;
    // The rank receipt still selects the old text, now historical in Docs.
    let rows = list(exact.clone()).await.unwrap();
    assert_eq!(rows.total, 2);
    assert!(
        rows.children
            .items
            .iter()
            .all(|row| row.document.reference().note_id != card.note)
    );
    let limited = engine
        .query_view(pat.clone(), open(exact.clone()))
        .await
        .unwrap();
    assert_eq!(
        limited.rows.items[0]
            .card
            .document
            .provenance()
            .reference()
            .note_id,
        other.note
    );
    assert!(limited.rows.next.is_none());
    assert!(incoming().await.unwrap().links.is_empty());
    assert!(matches!(
        engine
            .note_links(
                pat.clone(),
                &card.note,
                NoteLinkDirection::Outgoing,
                None,
                limit
            )
            .await,
        Err(PortError::Domain(DomainError::ResourceNotFound))
    ));
    assert_eq!(
        engine
            .note_links(
                owner.clone(),
                &card.note,
                NoteLinkDirection::Outgoing,
                None,
                limit
            )
            .await
            .unwrap()
            .links
            .len(),
        1
    );
    assert!(
        engine
            .query_view(owner.clone(), open(exact))
            .await
            .unwrap()
            .rows
            .next
            .is_some()
    );
    // A prepared plan cannot outlive access to its defining revision.
    let changed = rename(store, &owner, &definition, "revised-board").await;
    assert!(matches!(
        engine
            .query_view(pat.clone(), ReadRequest::Continue { cursor })
            .await,
        Err(PortError::Domain(DomainError::ResourceNotFound))
    ));
    let fresh = engine
        .query_view(
            pat,
            open(CausalBasis::Exact(
                ReceiptSet::new(vec![changed.receipt]).unwrap(),
            )),
        )
        .await
        .unwrap();
    assert_eq!(fresh.view_revision, changed.value.revision);
}

async fn lagging_cut_moved_ancestor(store: &CanonicalStore, runtime: &ProjectorRuntime) {
    let (scope, owner) = open_space(store).await;
    // Tree at cut: root -> outer (ordinary) -> project (nested project) -> note.
    let outer = folder(store, &owner, None, "outer", false).await.unwrap();
    let project = folder(store, &owner, Some(outer.clone()), "nested-proj", true)
        .await
        .unwrap();
    let note = create_note(
        store,
        &owner,
        Some(project.clone()),
        "inside-proj",
        "# Inside\n".into(),
    )
    .await;
    sync(store, runtime, &scope).await;

    let engine = runtime.engine();
    let reader = engine.note_reads();
    let pat = project_pat(&owner, &project);

    // Pause projection so published cut stays at `root -> outer -> project -> note`.
    let _hold = engine.pause_before_projection_for_test(&scope, 1).unwrap();
    // Edit `note` BEFORE the folder moves so a `CausalBasis::Exact` read can construct
    // an overlay row whose recorded `location.ids` still contains `[project, outer, root]`.
    let inside_before = "# Inside\n";
    let inside_body = notarium_syntax::frontmatter::analyze(inside_before, DocClass::UserDoc)
        .unwrap()
        .carrier
        .body;
    let mut edit_req = mutation(
        &owner,
        EditNote {
            note: note.note,
            plan: notarium_syntax::patch::plan(
                inside_before,
                inside_body,
                vec![(
                    CarrierEditOrigin::Body,
                    inside_body,
                    "# Inside Updated\n".into(),
                )],
            )
            .unwrap(),
        },
    );
    edit_req.preconditions.revision = Some(note.revision);
    let edited = store.edit_note(owner.clone(), edit_req).await.unwrap();
    // Move `project` directly under root, then move empty `outer` inside `project` (`root/project/outer`).
    store
        .move_folder(
            owner.clone(),
            mutation(
                &owner,
                MoveFolder {
                    folder: project.clone(),
                    new_parent: None,
                },
            ),
        )
        .await
        .unwrap();
    store
        .move_folder(
            owner.clone(),
            mutation(
                &owner,
                MoveFolder {
                    folder: outer.clone(),
                    new_parent: Some(project.clone()),
                },
            ),
        )
        .await
        .unwrap();

    // Querying empty folder `outer` on the lagging cut must NOT return `note`
    // (which was only under `outer` when `outer` was a hidden ancestor above `project`),
    // under either `CausalBasis::Await` or `CausalBasis::Exact` with the pre-move edit overlay.
    let listed = reader
        .list_notes(
            pat.clone(),
            ReadRequest::Open {
                query: listing(&outer),
                causal: causal(),
            },
        )
        .await
        .unwrap();
    assert_eq!(listed.total, 0);
    assert!(listed.children.items.is_empty());

    let exact_listed = reader
        .list_notes(
            pat.clone(),
            ReadRequest::Open {
                query: listing(&outer),
                causal: CausalBasis::Exact(ReceiptSet::new(vec![edited.receipt]).unwrap()),
            },
        )
        .await
        .unwrap();
    assert_eq!(exact_listed.total, 0);
    assert!(exact_listed.children.items.is_empty());

    let graph_nodes = lens(&engine, &pat, &outer).await;
    assert!(graph_nodes.is_empty());
}

async fn recursive_project_trash_listing_preserves_trashed_covers(
    store: &CanonicalStore,
    runtime: &ProjectorRuntime,
) {
    let (scope, owner) = open_space(store).await;
    let project = folder(store, &owner, None, "trash-cov-proj", true)
        .await
        .unwrap();
    let active_sub = folder(store, &owner, Some(project.clone()), "active-sub", false)
        .await
        .unwrap();
    let trashed_sub = folder(store, &owner, Some(project.clone()), "trashed-sub", false)
        .await
        .unwrap();

    let make_cover = |parent: FolderId| {
        let id = NoteId::from_bytes(random_bytes());
        let owner = owner.clone();
        async move {
            store
                .create_note(
                    owner.clone(),
                    mutation(
                        &owner,
                        CreateNote {
                            folder_page: true,
                            note: id.clone(),
                            parent: Some(parent),
                            slug: "index".into(),
                            class: DocClass::UserDoc,
                            carrier: COVER.into(),
                        },
                    ),
                )
                .await
                .unwrap();
            id
        }
    };
    let proj_cover = make_cover(project.clone()).await;
    let active_sub_cover = make_cover(active_sub).await;
    let trashed_sub_cover = make_cover(trashed_sub.clone()).await;

    let epoch = store
        .read_space(&scope.space_id)
        .await
        .unwrap()
        .active_epoch;
    let trashed_sub_rev = store
        .resolve_folder_path(owner.clone(), Some(trashed_sub.clone()), String::new())
        .await
        .unwrap()
        .unwrap()
        .revision;
    store
        .set_folder_lifecycle(
            &scope,
            epoch,
            &trashed_sub,
            &trashed_sub_rev,
            notarium_core::model::Lifecycle::Trashed,
            owner.auth().principal(),
            None,
        )
        .await
        .unwrap();
    sync(store, runtime, &scope).await;

    let reader = runtime.engine().note_reads();
    let list_with = |lifecycle: LifecycleMask| {
        let mut q = listing(&project);
        q.lifecycle = lifecycle;
        q
    };
    let active = reader
        .list_notes(
            owner.clone(),
            ReadRequest::Open {
                query: list_with(LifecycleMask::Active),
                causal: causal(),
            },
        )
        .await
        .unwrap();
    let active_ids: BTreeSet<_> = active
        .children
        .items
        .iter()
        .map(|c| c.document.provenance().reference().note_id.clone())
        .collect();
    assert!(!active_ids.contains(&proj_cover));
    assert!(!active_ids.contains(&active_sub_cover));
    assert!(!active_ids.contains(&trashed_sub_cover));

    for mask in [LifecycleMask::Trashed, LifecycleMask::ActiveAndTrashed] {
        let listed = reader
            .list_notes(
                owner.clone(),
                ReadRequest::Open {
                    query: list_with(mask),
                    causal: causal(),
                },
            )
            .await
            .unwrap();
        let ids: BTreeSet<_> = listed
            .children
            .items
            .iter()
            .map(|c| c.document.provenance().reference().note_id.clone())
            .collect();
        assert!(
            ids.contains(&trashed_sub_cover),
            "trashed subfolder cover must remain visible under recursive project listing ({mask:?})"
        );
        assert!(
            !ids.contains(&active_sub_cover),
            "active subfolder cover must stay excluded from recursive project listing ({mask:?})"
        );
        assert!(
            !ids.contains(&proj_cover),
            "active project cover must stay excluded from recursive project listing ({mask:?})"
        );
    }

    // Trashing the project folder itself must keep its cover visible under Trashed/ActiveAndTrashed.
    let proj_rev = store
        .resolve_folder_path(owner.clone(), Some(project.clone()), String::new())
        .await
        .unwrap()
        .unwrap()
        .revision;
    store
        .set_folder_lifecycle(
            &scope,
            epoch,
            &project,
            &proj_rev,
            notarium_core::model::Lifecycle::Trashed,
            owner.auth().principal(),
            None,
        )
        .await
        .unwrap();
    sync(store, runtime, &scope).await;
    for mask in [LifecycleMask::Trashed, LifecycleMask::ActiveAndTrashed] {
        let listed = reader
            .list_notes(
                owner.clone(),
                ReadRequest::Open {
                    query: list_with(mask),
                    causal: causal(),
                },
            )
            .await
            .unwrap();
        assert!(listed.page.is_none());
        let ids: BTreeSet<_> = listed
            .children
            .items
            .iter()
            .map(|c| c.document.provenance().reference().note_id.clone())
            .collect();
        assert!(
            ids.contains(&proj_cover) && ids.contains(&trashed_sub_cover),
            "trashed project cover and subfolder covers must appear in recursive trash listing ({mask:?}): {ids:?}"
        );
    }
}

async fn lagged_read_survives_revision_journal_gap_and_enforces_origins(
    store: &CanonicalStore,
    runtime: &ProjectorRuntime,
) {
    let (scope, owner) = open_space(store).await;
    let team = folder(store, &owner, None, "team", true).await.unwrap();
    let docs = folder(store, &owner, None, "docs", true).await.unwrap();
    let api = folder(store, &owner, Some(docs), "api", false)
        .await
        .unwrap();
    let secret = create_note(
        store,
        &owner,
        Some(api.clone()),
        "secret",
        "# Secret".into(),
    )
    .await;
    // Populate > 200 notes under `team` so the lagged fallback exercises
    // `read_projection_superseded_notes_page` rather than the <= 200 shortcut.
    for i in 0..205 {
        create_note(
            store,
            &owner,
            Some(team.clone()),
            &format!("note-{i:03}"),
            format!("# Note {i}"),
        )
        .await;
    }
    let api_rev = store
        .resolve_folder_path(owner.clone(), Some(api.clone()), String::new())
        .await
        .unwrap()
        .unwrap()
        .revision;
    let mut move_req = mutation(
        &owner,
        MoveFolder {
            folder: api.clone(),
            new_parent: Some(team.clone()),
        },
    );
    move_req.preconditions.revision = Some(api_rev);
    store.move_folder(owner.clone(), move_req).await.unwrap();
    sync(store, runtime, &scope).await;

    let engine = runtime.engine();
    let mut pause = engine.pause_before_projection_for_test(&scope, 1).unwrap();
    // Editing `secret` after its folder moved into `team` makes the projected
    // revision historical with write-time origin in `docs`.
    rename(store, &owner, &secret, "secret-v2").await;
    tokio::time::timeout(Duration::from_secs(5), pause.reached())
        .await
        .unwrap()
        .unwrap();

    // Force a live change-journal gap (as on cold restart or journal overflow)
    // so `permit.revisions_since(projected_seq)` returns `None`.
    store.clear_revision_journal_for_test(&scope).await;

    let pat = project_pat(&owner, &team);

    // Large bitmap (> 200): scans superseded notes via Canonical without
    // returning `CursorStale` and filters out `secret` by write-time origin.
    let mut team_query = listing(&team);
    team_query.limit = PageLimit::new(200).unwrap();
    let page1 = engine
        .list_notes(
            pat.clone(),
            ReadRequest::Open {
                query: team_query,
                causal: causal(),
            },
        )
        .await
        .expect("large lagged read must survive live revision journal gap");
    let mut seen: BTreeSet<NoteId> = page1
        .children
        .items
        .iter()
        .map(|c| c.document.provenance().reference().note_id.clone())
        .collect();
    if let Some(next) = page1.children.next {
        let page2 = engine
            .list_notes(pat.clone(), ReadRequest::Continue { cursor: next })
            .await
            .expect("second page of lagged read must succeed");
        seen.extend(
            page2
                .children
                .items
                .iter()
                .map(|c| c.document.provenance().reference().note_id.clone()),
        );
    }
    assert_eq!(seen.len(), 205);
    assert!(
        !seen.contains(&secret.note),
        "historical revision written in `docs` must stay hidden from `team` PAT across journal gap"
    );

    // Small bitmap (<= 200): direct origin check preserves write-time binding
    // for owner cards and hides `secret` from the narrower `team` PAT.
    let owner_api = engine
        .list_notes(
            owner.clone(),
            ReadRequest::Open {
                query: listing(&api),
                causal: causal(),
            },
        )
        .await
        .expect("small lagged owner read must survive live revision journal gap");
    assert_eq!(owner_api.children.items.len(), 1);
    assert!(
        owner_api.children.items[0]
            .document
            .provenance()
            .can_view(pat.auth())
            .is_err(),
        "owner card must retain write-time origin binding across journal gap"
    );
    let pat_api = engine
        .list_notes(
            pat.clone(),
            ReadRequest::Open {
                query: listing(&api),
                causal: causal(),
            },
        )
        .await
        .expect("small lagged PAT read must survive live revision journal gap");
    assert!(pat_api.children.items.is_empty());

    drop(pause);
    sync(store, runtime, &scope).await;
    let pat_after = engine
        .list_notes(
            pat,
            ReadRequest::Open {
                query: listing(&api),
                causal: causal(),
            },
        )
        .await
        .unwrap();
    assert_eq!(pat_after.children.items.len(), 1);
    assert_eq!(
        pat_after.children.items[0]
            .document
            .provenance()
            .reference()
            .note_id,
        secret.note
    );
}
