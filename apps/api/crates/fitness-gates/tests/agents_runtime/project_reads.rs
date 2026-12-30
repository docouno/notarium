//! The same notes exercise subtree selection and exact project grants.
use super::{
    project_tree::{ProjectTree, change, issue_reader, owner, shared_history},
    real_reads::ProjectorHarness,
    *,
};
use notarium_core::{classes::DocClass, model::FolderRef, receipt::AwaitWatermarks};

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn sqlite_nested_project_reads() {
    let _guard = support::AUTH_TEST_LOCK.lock().await;
    Box::pin(exercise(false)).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn postgres_nested_project_reads() {
    let _guard = support::AUTH_TEST_LOCK.lock().await;
    Box::pin(exercise(true)).await;
}

fn pinned(account: &AccountContext, project: &FolderRef) -> AccountContext {
    AccountContext::new(
        account.auth().restrict_to_project(project).unwrap(),
        budget(),
    )
}

async fn check_counts(
    fixture: &RuntimeFixture,
    space: &SpaceContext,
    tree: &ProjectTree,
    subtree: [u64; 5],
    exact: [u64; 5],
    loose_project: &FolderRef,
) {
    let store = &fixture.canonical;
    let context = fixture.projections.real.get().unwrap();
    let head = store.read_space(&space.scope().space_id).await.unwrap();
    let cut = context
        .projection
        .wait_for_projected(space.scope(), head.last_seq, &budget())
        .await
        .unwrap();
    for (i, project) in tree.projects().into_iter().enumerate() {
        for (reader, expected) in [
            (space.clone(), subtree[i]),
            (
                space.clone().restrict_to_project(project).unwrap(),
                exact[i],
            ),
        ] {
            let counts = context
                .notes
                .project_note_counts(
                    reader.clone(),
                    project.clone(),
                    CausalBasis::Await(AwaitWatermarks::at(space.scope().clone(), head.last_seq)),
                    Some(head.last_seq),
                )
                .await
                .unwrap();
            assert_eq!(counts.project, *project);
            assert_eq!(counts.cut.projected_seq, cut.projected_seq);
            assert_eq!(counts.counts[&DocClass::UserDoc], expected, "{project:?}");
            assert_eq!(counts.known_tags.len() as u64, expected);
            assert!(
                counts
                    .known_tags
                    .iter()
                    .all(|tag| tag.starts_with("topic-"))
            );
            let snapshot = context
                .notes
                .project_bootstrap_snapshot(reader, project.clone(), PageLimit::new(20).unwrap())
                .await
                .unwrap();
            assert_eq!(snapshot.cut_seq, head.last_seq);
            assert_eq!(snapshot.folder.revision, snapshot.project.revision);
            assert_eq!(
                snapshot.cover.unwrap().metadata.reference().note_id,
                tree.covers[i]
            );
        }
    }

    let loose = store
        .get_note(
            space.clone(),
            GetNote {
                note: tree.notes[5].clone(),
                revision: None,
                causal: CausalBasis::Await(AwaitWatermarks::default()),
            },
        )
        .await
        .unwrap();
    assert_eq!(
        loose.provenance.unwrap().project.as_ref(),
        Some(&loose_project.folder_id)
    );
}

async fn check_mcp(
    fixture: &RuntimeFixture,
    reader: &AccountContext,
    project: &str,
    expected: &[&NoteId],
    key: u8,
) {
    for (offset, (tool, field)) in [
        ("list_notes", "items"),
        ("search", "results"),
        ("recall", "sources"),
    ]
    .into_iter()
    .enumerate()
    {
        let mut input = json!({"project": project});
        if tool != "list_notes" {
            input["query"] = json!("Unicornword");
        }
        let output = call(fixture, reader, key + offset as u8, tool, input)
            .await
            .unwrap()
            .structured_content;
        let ids = output[field]
            .as_array()
            .unwrap()
            .iter()
            .map(|item| item["noteId"].as_str().unwrap())
            .collect::<BTreeSet<_>>();
        assert_eq!(
            ids,
            expected.iter().map(|id| id.as_str()).collect(),
            "{tool}: {output}"
        );
        assert_eq!(output[field].as_array().unwrap().len(), expected.len());
        if tool == "list_notes" {
            assert_eq!(output["total"], expected.len(), "{output}");
        }
    }
}

async fn exercise(pg: bool) {
    let fixture = RuntimeFixture::open_named(pg, "nested_project_reads").await;
    let space = fixture.personal_scope().await;
    let store = &fixture.canonical;
    let (harness, projection, search) =
        ProjectorHarness::bind_reads(&fixture, "nested_project_reads_derived", space.scope()).await;
    let home = store.read_space(&space.scope().space_id).await.unwrap();
    let reader = fixture.pat(BearerScope::Read, false).await;
    let tree = ProjectTree::create(store, &space).await;
    let team_handle = format!("{}/team", home.slug);
    let docs_handle = format!("{}/team-docs", home.slug);
    let other_handle = format!("{}/other", home.slug);
    let root_only = pinned(&reader, &tree.root);
    let team_only = pinned(&reader, &tree.team);
    let docs_only = pinned(&reader, &tree.docs);
    let other_only = pinned(&reader, &tree.other);
    let [root, team, docs, other, duplicate, loose] = &tree.notes;

    let initial = [6, 3, 1, 2, 1];
    let direct = [1, 2, 1, 1, 1];
    check_counts(&fixture, &space, &tree, initial, direct, &tree.team).await;
    check_mcp(&fixture, &reader, &team_handle, &[team, docs, loose], 10).await;
    check_mcp(&fixture, &team_only, &team_handle, &[team, loose], 20).await;
    check_mcp(&fixture, &root_only, &home.slug, &[root], 30).await;
    check_mcp(&fixture, &docs_only, &docs_handle, &[docs], 40).await;

    let pinned_docs = space.clone().restrict_to_project(&tree.docs).unwrap();
    let nested = store
        .project(pinned_docs.clone(), tree.docs.clone())
        .await
        .unwrap();
    assert_eq!(nested.path, "Docs");
    assert_eq!(nested.parent_folder_id, None);
    assert!(!nested.is_root);
    let note = store
        .get_note(
            pinned_docs.clone(),
            GetNote {
                note: docs.clone(),
                revision: None,
                causal: CausalBasis::Await(AwaitWatermarks::default()),
            },
        )
        .await
        .unwrap();
    assert_eq!(note.provenance.unwrap().path, "Docs/guide.md");
    let conflict = change(
        store,
        &space,
        &tree.docs,
        MoveFolder {
            folder: tree.docs.folder_id.clone(),
            new_parent: Some(tree.other.folder_id.clone()),
        },
    )
    .await;
    assert!(matches!(
        store.move_folder(space.clone(), conflict).await,
        Err(PortError::Domain(DomainError::PathConflict { .. }))
    ));
    assert_eq!(
        store
            .project(space.clone(), tree.docs.clone())
            .await
            .unwrap()
            .path,
        "Team/Docs"
    );

    tree.archive_team(store, &space, true).await;
    check_counts(&fixture, &space, &tree, initial, direct, &tree.team).await;
    check_mcp(&fixture, &reader, &team_handle, &[team, docs, loose], 50).await;
    store
        .ensure_folder_path(
            space.clone(),
            super::project_tree::mutation(
                &space,
                EnsureFolderPath {
                    base: Some(tree.docs.folder_id.clone()),
                    path: "API".into(),
                },
            ),
        )
        .await
        .unwrap();
    super::real_reads::wait_projected(&fixture, &space).await;
    let (entered, resume) = fixture.projections.pause_child_folders();
    let opening = call(
        &fixture,
        &reader,
        59,
        "list_notes",
        json!({"project":docs_handle}),
    );
    let relocate = async {
        tokio::time::timeout(budget().remaining, entered)
            .await
            .unwrap()
            .unwrap();
        tree.move_docs(store, &space).await;
        resume.send(()).unwrap();
    };
    let (page, ()) = tokio::join!(opening, relocate);
    assert_eq!(
        page.map(|response| response.structured_content),
        Err(PortError::Domain(DomainError::validation(
            notarium_core::error::ValidationReason::CursorStale
        )))
    );
    check_counts(&fixture, &space, &tree, [6, 2, 1, 3, 1], direct, &tree.team).await;
    let moved = store
        .project(space.clone(), tree.docs.clone())
        .await
        .unwrap();
    assert_eq!(moved.path, "Other/Box/Docs");
    assert_eq!(moved.handle(&home.slug), docs_handle);
    assert!(!moved.archived);
    assert_eq!(
        store
            .project(pinned_docs.clone(), tree.docs.clone())
            .await
            .unwrap()
            .path,
        nested.path
    );
    check_mcp(&fixture, &docs_only, &docs_handle, &[docs], 60).await;
    check_mcp(
        &fixture,
        &reader,
        &other_handle,
        &[other, duplicate, docs],
        70,
    )
    .await;

    super::real_reads::wait_projected(&fixture, &space).await;
    let (entered, resume) = fixture.projections.pause_after_child_folders();
    let opening = call(
        &fixture,
        &reader,
        79,
        "list_notes",
        json!({"project":team_handle}),
    );
    let relocate = async {
        tokio::time::timeout(budget().remaining, entered)
            .await
            .unwrap()
            .unwrap();
        tree.move_loose(store, &space).await;
        resume.send(()).unwrap();
    };
    let (page, ()) = tokio::join!(opening, relocate);
    assert_eq!(
        page.map(|response| response.structured_content),
        Err(PortError::Domain(DomainError::validation(
            notarium_core::error::ValidationReason::CursorStale
        )))
    );
    check_counts(
        &fixture,
        &space,
        &tree,
        [6, 1, 1, 4, 1],
        [1, 1, 1, 2, 1],
        &tree.other,
    )
    .await;
    check_mcp(&fixture, &team_only, &team_handle, &[team], 80).await;
    check_mcp(&fixture, &other_only, &other_handle, &[other, loose], 90).await;
    check_mcp(
        &fixture,
        &reader,
        &other_handle,
        &[other, docs, duplicate, loose],
        100,
    )
    .await;
    tree.archive_team(store, &space, false).await;

    let mark = change(
        store,
        &space,
        &tree.loose,
        MarkProject {
            folder: tree.loose.folder_id.clone(),
            project_slug: "now-independent".to_owned(),
            display_name: None,
        },
    )
    .await;
    store.mark_project(space.clone(), mark).await.unwrap();
    check_counts(
        &fixture,
        &space,
        &tree,
        [6, 1, 1, 4, 1],
        [1; 5],
        &tree.loose,
    )
    .await;
    check_mcp(&fixture, &other_only, &other_handle, &[other], 110).await;
    check_mcp(
        &fixture,
        &pinned(&reader, &tree.loose),
        &format!("{}/now-independent", home.slug),
        &[loose],
        120,
    )
    .await;

    Box::pin(check_shared_twin(&fixture, &search, &docs_handle, &tree)).await;

    // Continue a notes-only page while the projector still shows the
    // old parent. The cover and rows must never show different paths.
    store
        .create_note(
            space.clone(),
            super::project_tree::mutation(
                &space,
                notarium_core::ports::CreateNote {
                    note: NoteId::from_bytes([210; 16]),
                    parent: Some(tree.docs.folder_id.clone()),
                    slug: "second".into(),
                    class: DocClass::UserDoc,
                    carrier: "Second".into(),
                    folder_page: false,
                },
            ),
        )
        .await
        .unwrap();
    super::real_reads::wait_projected(&fixture, &space).await;
    let args = json!({"project":docs_handle, "limit":1});
    let first = call(&fixture, &reader, 141, "list_notes", args.clone())
        .await
        .unwrap()
        .structured_content;
    let mut args = args;
    args["cursor"] = first["nextCursor"].clone();
    assert!(args["cursor"].is_string(), "{first}");
    let mut pause = projection
        .pause_before_projection_for_test(space.scope(), 1)
        .unwrap();
    let request = change(
        store,
        &space,
        &tree.docs,
        MoveFolder {
            folder: tree.docs.folder_id.clone(),
            new_parent: Some(tree.team.folder_id.clone()),
        },
    )
    .await;
    store.move_folder(space.clone(), request).await.unwrap();
    tokio::time::timeout(budget().remaining, pause.reached())
        .await
        .unwrap()
        .unwrap();
    let continued = call(&fixture, &reader, 142, "list_notes", args).await;
    pause.resume_for_test().await.unwrap();
    assert_eq!(
        continued.map(|response| response.structured_content),
        Err(PortError::Domain(DomainError::validation(
            notarium_core::error::ValidationReason::CursorStale
        )))
    );
    search.shutdown().await;
    harness.shutdown().await;
    fixture.close().await;
}

// Only the space slug distinguishes these project addresses.
async fn check_shared_twin(
    fixture: &RuntimeFixture,
    search: &notarium_search::SearchEngine,
    private_docs: &str,
    private: &ProjectTree,
) {
    let store = &fixture.canonical;
    let history = shared_history(fixture).await;
    search.start_space(history.clone()).unwrap();
    let space = owner(&fixture.control, history.clone()).await;
    let shared = ProjectTree::create(store, &space).await;
    let issued = issue_reader(fixture, &shared).await;
    let guest = fixture
        .control
        .resolve(support::evidence(
            AuthEvidenceKind::Pat,
            issued.token.expose(),
        ))
        .await
        .unwrap();
    assert!(matches!(
        guest.restrict_to_project(&private.docs),
        Err(DomainError::ResourceNotFound)
    ));
    let viewer = SpaceContext::new(guest.clone(), history.clone(), budget()).unwrap();
    let reader = AccountContext::new(guest, budget());
    let slug = store.read_space(&history.space_id).await.unwrap().slug;
    let team_handle = format!("{slug}/team");
    let docs_handle = format!("{slug}/team-docs");
    let [root, team, docs, _, _, loose] = &shared.notes;
    check_counts(
        fixture,
        &viewer,
        &shared,
        [6, 3, 1, 2, 1],
        [1, 2, 1, 1, 1],
        &shared.team,
    )
    .await;
    check_mcp(fixture, &reader, &team_handle, &[team, docs, loose], 130).await;
    check_mcp(
        fixture,
        &pinned(&reader, &shared.team),
        &team_handle,
        &[team, loose],
        140,
    )
    .await;
    check_mcp(fixture, &pinned(&reader, &shared.root), &slug, &[root], 150).await;
    let pinned_docs = pinned(&reader, &shared.docs);
    check_mcp(fixture, &pinned_docs, &docs_handle, &[docs], 160).await;
    for (key, reader, project) in [
        (170, &reader, private_docs),
        (171, &pinned_docs, team_handle.as_str()),
    ] {
        assert!(matches!(
            call(
                fixture,
                reader,
                key,
                "list_notes",
                json!({"project":project})
            )
            .await,
            Err(PortError::Domain(DomainError::ResourceNotFound))
        ));
    }
}
